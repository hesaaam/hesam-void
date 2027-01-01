//! Runs the engine without a window, for the end-to-end tests.
//!
//! `cli store.json` connects the selected profile and prints one line per
//! event. Lines on stdin: `stop`, `wake`.
//!
//! On Windows also `cli save store.json`, which stores the servers for the
//! real app, and `cli autostart on|off|status`.

#[cfg(target_os = "linux")]
mod linux;

use hvssh::{
    config::Store,
    session::{Phase, Session, Ui},
};
use std::{
    io::BufRead,
    sync::{Arc, mpsc},
    time::Duration,
};

struct Console(mpsc::Sender<()>);

impl Ui for Console {
    fn changed(&self) {
        let _ = self.0.send(());
    }
    fn trust(&self, fingerprint: String) -> tokio::sync::oneshot::Receiver<bool> {
        println!("TRUST {fingerprint}");
        let (tx, rx) = tokio::sync::oneshot::channel();
        let _ = tx.send(std::env::var_os("HV_REFUSE").is_none());
        rx
    }
    fn trusted(&self, host_key: String) {
        println!("KEY {host_key}");
    }
}

fn read_store(path: &str) -> Store {
    serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    #[cfg(windows)]
    {
        use hvssh::windows::{autostart, storage};
        match args[0].as_str() {
            "save" => return storage::save(&read_store(&args[1])).unwrap(),
            "autostart" => {
                match args[1].as_str() {
                    "on" => autostart::turn_on().unwrap(),
                    "off" => autostart::turn_off().unwrap(),
                    _ => {}
                }
                return println!("{}", autostart::is_on());
            }
            _ => {}
        }
    }
    let mut store = read_store(&args[0]);
    let profile = store.profiles.remove(store.selected);
    #[cfg(target_os = "linux")]
    let platform = Arc::new(linux::Linux);
    #[cfg(windows)]
    let platform = Arc::new(hvssh::windows::Windows::new().expect("platform"));

    let (tx, changes) = mpsc::channel();
    let patient = std::env::var_os("HV_PATIENT").is_some();
    let session = Session::start(platform, profile, store.settings, patient, Arc::new(Console(tx)));
    std::thread::scope(|scope| {
        let commands = &session;
        scope.spawn(move || {
            for line in std::io::stdin().lock().lines().map_while(Result::ok) {
                match line.trim() {
                    "stop" => commands.stop(),
                    "wake" => commands.wake(),
                    _ => {}
                }
            }
        });
        loop {
            let _ = changes.recv_timeout(Duration::from_secs(1));
            let status = session.status();
            let (up, down) = session.totals();
            println!(
                "{:?} blocked={} udp={} up={up} down={down} {}",
                status.phase,
                status.blocked,
                status.udp,
                status.problem.unwrap_or_default().replace('\n', " "),
            );
            if status.phase == Phase::Disconnected {
                std::process::exit(0);
            }
        }
    });
}
