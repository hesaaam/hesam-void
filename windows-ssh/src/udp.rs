//! UDP: through the server's gateway when it has one, or straight out for
//! programs and addresses the user keeps outside the tunnel.

use crate::{
    dns::current_link,
    packet,
    platform::{PacketWriter, Platform},
    ssh::{SshLink, Stream},
    stack::Counters,
    udpgw,
};
use std::{
    collections::HashMap,
    io,
    net::{Ipv4Addr, SocketAddr, SocketAddrV4},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::UdpSocket,
    sync::{mpsc, watch},
    time::{sleep, timeout},
};

const IDLE: Duration = Duration::from_secs(120);
/// badvpn-udpgw's default number of connections per client.
const GATEWAY_FLOWS: usize = 256;

type Flow = (SocketAddrV4, SocketAddrV4);

// ---------------------------------------------------------------------------
// Outside the tunnel
// ---------------------------------------------------------------------------

/// One real socket per program socket, so replies from any peer arrive.
pub struct DirectUdp {
    platform: Arc<dyn Platform>,
    writer: PacketWriter,
    sockets: Arc<Mutex<HashMap<SocketAddrV4, Arc<UdpSocket>>>>,
}

impl DirectUdp {
    pub fn new(platform: Arc<dyn Platform>, writer: PacketWriter) -> Self {
        Self { platform, writer, sockets: Arc::default() }
    }

    pub fn send(&self, src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) -> io::Result<()> {
        let socket = self.socket(src, dst)?;
        match socket.try_send_to(payload, dst.into()) {
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => Ok(()),
            other => other.map(drop),
        }
    }

    fn socket(&self, src: SocketAddrV4, dst: SocketAddrV4) -> io::Result<Arc<UdpSocket>> {
        let mut sockets = self.sockets.lock().unwrap();
        if let Some(socket) = sockets.get(&src) {
            return Ok(socket.clone());
        }
        let socket = std::net::UdpSocket::bind((Ipv4Addr::UNSPECIFIED, 0))?;
        socket.set_nonblocking(true)?;
        self.platform.bind_outside((&socket).into(), *dst.ip())?;
        let socket = Arc::new(UdpSocket::from_std(socket)?);
        sockets.insert(src, socket.clone());
        let (all, writer, receiver) = (self.sockets.clone(), self.writer.clone(), socket.clone());
        tokio::spawn(async move {
            let mut buffer = vec![0; 65_535];
            loop {
                match timeout(IDLE, receiver.recv_from(&mut buffer)).await {
                    Ok(Ok((n, SocketAddr::V4(from)))) => {
                        writer(&packet::build_udp(from, src, &buffer[..n]));
                    }
                    Ok(Ok(_)) => {}
                    // Windows reports an earlier ICMP error this way.
                    Ok(Err(e)) if e.kind() == io::ErrorKind::ConnectionReset => {}
                    Ok(Err(_)) | Err(_) => break,
                }
            }
            all.lock().unwrap().remove(&src);
        });
        Ok(socket)
    }
}

// ---------------------------------------------------------------------------
// Through the server
// ---------------------------------------------------------------------------

#[derive(Default)]
struct Flows {
    ids: HashMap<Flow, u16>,
    slots: Vec<(Flow, Instant)>,
}

impl Flows {
    /// The id for a flow, and whether it was used for another one before.
    fn id(&mut self, flow: Flow) -> (u16, bool) {
        let now = Instant::now();
        if let Some(&id) = self.ids.get(&flow) {
            self.slots[usize::from(id)].1 = now;
            return (id, false);
        }
        if self.slots.len() < GATEWAY_FLOWS {
            let id = self.slots.len() as u16;
            self.slots.push((flow, now));
            self.ids.insert(flow, id);
            return (id, false);
        }
        let oldest = (0..self.slots.len()).min_by_key(|&i| self.slots[i].1).unwrap_or(0);
        self.ids.remove(&self.slots[oldest].0);
        self.slots[oldest] = (flow, now);
        self.ids.insert(flow, oldest as u16);
        (oldest as u16, true)
    }
}

pub struct Gateway {
    ready: AtomicBool,
    frames: Mutex<Option<mpsc::Sender<Vec<u8>>>>,
    flows: Mutex<Flows>,
    writer: PacketWriter,
    counters: Arc<Counters>,
}

impl Gateway {
    pub fn new(writer: PacketWriter, counters: Arc<Counters>) -> Self {
        Self { ready: AtomicBool::new(false), frames: Mutex::new(None), flows: Mutex::default(), writer, counters }
    }

    pub fn is_ready(&self) -> bool {
        self.ready.load(Ordering::Relaxed)
    }

    pub fn send(&self, src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) {
        let Some(frames) = self.frames.lock().unwrap().clone() else {
            return;
        };
        let (id, rebind) = self.flows.lock().unwrap().id((src, dst));
        // Like a real network, drop packets when the line is full.
        if frames.try_send(udpgw::encode(id, rebind, dst, payload)).is_ok() {
            self.counters.add_up(payload.len());
        }
    }

    /// Keeps the gateway connected for as long as the tunnel lives.
    pub async fn run(&self, port: u16, links: watch::Receiver<Option<Arc<SshLink>>>) {
        loop {
            let Some(link) = current_link(&links, Duration::from_secs(3600)).await else {
                sleep(Duration::from_secs(1)).await;
                continue;
            };
            let opened = link.open(Ipv4Addr::LOCALHOST.into(), port).await;
            if let Ok(stream) = opened {
                let (tx, rx) = mpsc::channel(512);
                *self.flows.lock().unwrap() = Flows::default();
                *self.frames.lock().unwrap() = Some(tx);
                self.ready.store(true, Ordering::Relaxed);
                let _ = self.serve(stream, rx).await;
                self.ready.store(false, Ordering::Relaxed);
                *self.frames.lock().unwrap() = None;
            }
            // Missing on this server, or just restarted: look again later.
            tokio::select! {
                () = link.closed() => {}
                () = sleep(Duration::from_secs(30)) => {}
            }
        }
    }

    async fn serve(&self, stream: Stream, mut frames: mpsc::Receiver<Vec<u8>>) -> io::Result<()> {
        let (mut read, mut write) = tokio::io::split(stream);
        let reader = async {
            loop {
                let length = read.read_u16_le().await?;
                let mut frame = vec![0; length.into()];
                read.read_exact(&mut frame).await?;
                let Some((id, from, payload)) = udpgw::decode(&frame) else {
                    continue;
                };
                let flow = self.flows.lock().unwrap().slots.get(usize::from(id)).map(|slot| slot.0);
                if let Some((src, dst)) = flow.filter(|(_, dst)| *dst == from) {
                    self.counters.add_down(payload.len());
                    (self.writer)(&packet::build_udp(dst, src, payload));
                }
            }
        };
        let sender = async {
            loop {
                match timeout(Duration::from_secs(8), frames.recv()).await {
                    Ok(Some(frame)) => write.write_all(&frame).await?,
                    Ok(None) => return Ok(()),
                    Err(_) => write.write_all(&udpgw::KEEPALIVE).await?,
                }
                write.flush().await?;
            }
        };
        tokio::select! {
            done = reader => done,
            done = sender => done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flow(n: u16) -> Flow {
        (SocketAddrV4::new(Ipv4Addr::LOCALHOST, n), SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9))
    }

    #[test]
    fn a_full_flow_table_reuses_the_oldest_id() {
        let mut flows = Flows::default();
        for n in 0..GATEWAY_FLOWS as u16 {
            assert_eq!(flows.id(flow(n)), (n, false));
        }
        assert_eq!(flows.id(flow(0)), (0, false));
        assert_eq!(flows.id(flow(9999)), (1, true));
        assert_eq!(flows.id(flow(9999)), (1, false));
        assert_eq!(flows.ids.len(), GATEWAY_FLOWS);
    }
}
