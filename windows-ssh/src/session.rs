//! The life of one connection: connect, watch, restore, disconnect.

use crate::{
    config::{Profile, Settings},
    platform::{Platform, Tunnel, Uplink},
    ssh::{SshError, SshLink},
    stack::{Counters, Stack},
};
use std::{
    net::SocketAddr,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{
    sync::{Notify, oneshot, watch},
    time::{MissedTickBehavior, interval, sleep, timeout},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Connecting,
    Connected,
    Reconnecting,
    /// Ended for good.
    Disconnected,
}

#[derive(Clone, Debug)]
pub struct Status {
    pub phase: Phase,
    pub since: Instant,
    /// Why the connection is not up, in words for the user.
    pub problem: Option<String>,
    /// The internet is blocked until the connection is back.
    pub blocked: bool,
    /// UDP works through the server.
    pub udp: bool,
}

/// What the session asks of the user interface.
pub trait Ui: Send + Sync + 'static {
    /// The status changed.
    fn changed(&self);
    /// Should this server be trusted? Shown once per server.
    fn trust(&self, fingerprint: String) -> oneshot::Receiver<bool>;
    /// The user trusted the server; store its key with the profile.
    fn trusted(&self, host_key: String);
}

pub struct Session {
    shared: Arc<Shared>,
    counters: Arc<Counters>,
    thread: Option<std::thread::JoinHandle<()>>,
}

struct Shared {
    status: Mutex<Status>,
    stop: watch::Sender<bool>,
    wake: Notify,
    ui: Arc<dyn Ui>,
}

impl Shared {
    fn update(&self, change: impl FnOnce(&mut Status)) {
        {
            let mut status = self.status.lock().unwrap();
            let before = status.phase;
            change(&mut status);
            if status.phase != before {
                status.since = Instant::now();
            }
        }
        self.ui.changed();
    }

    async fn stopped(&self) {
        let _ = self.stop.subscribe().wait_for(|stop| *stop).await;
    }
}

impl Session {
    /// A `patient` session keeps trying when the server cannot be reached at
    /// first, for starting together with the computer.
    pub fn start(
        platform: Arc<dyn Platform>,
        profile: Profile,
        settings: Settings,
        patient: bool,
        ui: Arc<dyn Ui>,
    ) -> Self {
        let shared = Arc::new(Shared {
            status: Mutex::new(Status {
                phase: Phase::Connecting,
                since: Instant::now(),
                problem: None,
                blocked: false,
                udp: false,
            }),
            stop: watch::channel(false).0,
            wake: Notify::new(),
            ui,
        });
        let counters = Arc::new(Counters::default());
        let run = Run { platform, profile, settings, patient, shared: shared.clone(), counters: counters.clone() };
        let thread = std::thread::spawn(move || {
            let shared = run.shared.clone();
            let problem = match tokio::runtime::Builder::new_multi_thread().enable_all().build() {
                Ok(runtime) => {
                    let result = runtime.block_on(run.run());
                    runtime.shutdown_timeout(Duration::from_secs(2));
                    result.err()
                }
                Err(error) => Some(error.to_string()),
            };
            shared.update(|s| {
                s.phase = Phase::Disconnected;
                s.problem = problem;
                s.blocked = false;
                s.udp = false;
            });
        });
        Self { shared, counters, thread: Some(thread) }
    }

    pub fn status(&self) -> Status {
        self.shared.status.lock().unwrap().clone()
    }

    /// Bytes sent and received through the server.
    pub fn totals(&self) -> (u64, u64) {
        self.counters.totals()
    }

    /// The computer woke up; check the connection now.
    pub fn wake(&self) {
        self.shared.wake.notify_one();
    }

    /// Starts disconnecting; the status turns to `Disconnected` when done.
    pub fn stop(&self) {
        self.shared.stop.send_replace(true);
    }
}

impl Drop for Session {
    fn drop(&mut self) {
        self.stop();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Run {
    platform: Arc<dyn Platform>,
    profile: Profile,
    settings: Settings,
    patient: bool,
    shared: Arc<Shared>,
    counters: Arc<Counters>,
}

enum Event {
    Stopped,
    Lost,
}

impl Run {
    async fn run(mut self) -> Result<(), String> {
        let shared = self.shared.clone();
        let (servers, link) = tokio::select! {
            () = shared.stopped() => return Ok(()),
            first = self.first_connection() => match first? {
                Some(connection) => connection,
                None => return Ok(()),
            },
        };
        let platform = self.platform.clone();
        let mut tunnel =
            tokio::task::spawn_blocking(move || platform.open_tunnel()).await.map_err(|e| e.to_string())??;
        let (links, watched) = watch::channel(Some(link));
        let stack = Stack::start(
            self.platform.clone(),
            &mut *tunnel,
            &self.settings,
            self.profile.udpgw_port,
            watched,
            self.counters.clone(),
        )?;
        let result = self.keep_up(&servers, &links, &*tunnel, &stack).await;
        // Close the tunnel first, so nothing waits on a dying connection.
        drop(stack);
        let _ = tokio::task::spawn_blocking(move || drop(tunnel)).await;
        let link = links.borrow().clone();
        if let Some(link) = link {
            link.disconnect().await;
        }
        result
    }

    async fn first_connection(&mut self) -> Result<Option<(Vec<SocketAddr>, Arc<SshLink>)>, String> {
        let mut servers = Vec::new();
        loop {
            if servers.is_empty() {
                servers = resolve(&self.profile).await.unwrap_or_default();
            }
            let result = match servers.is_empty() {
                true => Err(SshError::Network(format!("the address \"{}\" was not found", self.profile.host))),
                false => self.connect(&servers).await,
            };
            match result {
                Ok(link) => return Ok(Some((servers, Arc::new(link)))),
                Err(SshError::UnknownServer { key, fingerprint }) => {
                    if !self.shared.ui.trust(fingerprint).await.unwrap_or(false) {
                        return Ok(None);
                    }
                    self.shared.ui.trusted(key.clone());
                    self.profile.host_key = Some(key);
                }
                Err(error @ SshError::Network(_)) if self.patient => {
                    self.shared.update(|s| s.problem = Some(error.to_string()));
                    sleep(Duration::from_secs(5)).await;
                }
                Err(error) => return Err(error.to_string()),
            }
        }
    }

    async fn connect(&self, servers: &[SocketAddr]) -> Result<SshLink, SshError> {
        let mut last = SshError::Network("no address".into());
        for &server in servers {
            match SshLink::connect(&self.profile, server, &*self.platform).await {
                Err(SshError::Network(why)) => last = SshError::Network(why),
                other => return other,
            }
        }
        Err(last)
    }

    async fn keep_up(
        &self,
        servers: &[SocketAddr],
        links: &watch::Sender<Option<Arc<SshLink>>>,
        tunnel: &dyn Tunnel,
        stack: &Stack,
    ) -> Result<(), String> {
        loop {
            let Some(link) = links.borrow().clone() else {
                return Ok(());
            };
            self.shared.update(|s| {
                s.phase = Phase::Connected;
                s.problem = None;
                s.blocked = false;
            });
            if let Event::Stopped = self.watch(&link, stack).await {
                return Ok(());
            }
            links.send_replace(None);
            link.disconnect().await;
            let kill_switch = self.settings.kill_switch;
            if !kill_switch {
                tunnel.capture(false)?;
            }
            self.shared.update(|s| {
                s.phase = Phase::Reconnecting;
                s.blocked = kill_switch;
                s.udp = false;
            });
            let restored = tokio::select! {
                () = self.shared.stopped() => return Ok(()),
                restored = self.restore(servers) => restored,
            };
            match restored {
                Ok(link) => {
                    if !kill_switch {
                        tunnel.capture(true)?;
                    }
                    links.send_replace(Some(Arc::new(link)));
                }
                Err(error) => {
                    self.shared.update(|s| s.problem = Some(error.to_string()));
                    if kill_switch {
                        // Stay closed until the user decides.
                        self.shared.stopped().await;
                    }
                    return Err(error.to_string());
                }
            }
        }
    }

    async fn watch(&self, link: &SshLink, stack: &Stack) -> Event {
        let uplink = self.platform.uplink();
        let mut tick = interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut last_tick = std::time::SystemTime::now();
        loop {
            let check = tokio::select! {
                () = self.shared.stopped() => return Event::Stopped,
                () = link.closed() => return Event::Lost,
                () = self.shared.wake.notified() => true,
                _ = tick.tick() => {
                    // A jump of the clock means the computer was asleep.
                    let now = std::time::SystemTime::now();
                    let slept = now.duration_since(last_tick).is_ok_and(|gap| gap > Duration::from_secs(20));
                    last_tick = now;
                    slept
                }
            };
            if self.platform.uplink() != uplink || (check && !link.answers().await) {
                return Event::Lost;
            }
            let udp = stack.gateway.is_ready();
            if self.shared.status.lock().unwrap().udp != udp {
                self.shared.update(|s| s.udp = udp);
            }
        }
    }

    /// Tries until the server is back. Fails only when trying again is useless.
    async fn restore(&self, servers: &[SocketAddr]) -> Result<SshLink, SshError> {
        let mut refusals = 0;
        let mut pause = 1;
        loop {
            let uplink = self.platform.uplink();
            let error = match uplink {
                None => SshError::Network("no internet connection".into()),
                Some(_) => match self.connect(servers).await {
                    Ok(link) => return Ok(link),
                    Err(error) => error,
                },
            };
            match &error {
                SshError::Network(_) => {}
                // A busy server can refuse a valid sign-in once.
                SshError::SignIn { .. } if refusals < 2 => refusals += 1,
                _ => return Err(error),
            }
            self.shared.update(|s| s.problem = Some(error.to_string()));
            tokio::select! {
                () = sleep(Duration::from_secs(pause)) => pause = (pause * 2).min(20),
                () = self.shared.wake.notified() => pause = 1,
                () = self.uplink_change(uplink) => pause = 1,
            }
        }
    }

    async fn uplink_change(&self, from: Option<Uplink>) {
        loop {
            sleep(Duration::from_millis(500)).await;
            let now = self.platform.uplink();
            if now != from && now.is_some() {
                return;
            }
        }
    }
}

/// Looks the server up before the tunnel exists. The addresses are kept for
/// reconnecting, because DNS is not available while the tunnel is down.
async fn resolve(profile: &Profile) -> Option<Vec<SocketAddr>> {
    let lookup = tokio::net::lookup_host((profile.host.as_str(), profile.port));
    let found = timeout(Duration::from_secs(15), lookup).await.ok()?.ok()?;
    Some(found.filter(SocketAddr::is_ipv4).collect())
}
