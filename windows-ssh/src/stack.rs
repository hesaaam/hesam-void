//! Turns the packets programs send into connections, and decides for each
//! one whether it goes through the server or stays outside.

use crate::{
    config::Settings,
    dns::{self, Resolver, current_link},
    iran::is_iran,
    packet,
    platform::{MTU, PacketWriter, Platform, TUNNEL_DNS, Transport, Tunnel},
    ssh::{SshLink, connect_outside},
    udp::{DirectUdp, Gateway},
};
use ipstack::{IpStack, IpStackConfig, IpStackStream, IpStackTcpStream, TcpConfig, TcpOptions};
use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4},
    pin::Pin,
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    task::{Context, Poll, ready},
    time::Duration,
};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf, copy_bidirectional_with_sizes},
    sync::{mpsc, watch},
    task::JoinSet,
    time::timeout,
};

const COPY_BUFFER: usize = 64 * 1024;

#[derive(Default)]
pub struct Counters {
    up: AtomicU64,
    down: AtomicU64,
}

impl Counters {
    pub fn add_up(&self, bytes: usize) {
        self.up.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    pub fn add_down(&self, bytes: usize) {
        self.down.fetch_add(bytes as u64, Ordering::Relaxed);
    }
    /// Bytes sent and received through the server.
    pub fn totals(&self) -> (u64, u64) {
        (self.up.load(Ordering::Relaxed), self.down.load(Ordering::Relaxed))
    }
}

/// The packet side of the userspace TCP stack.
struct Device {
    packets: mpsc::Receiver<Vec<u8>>,
    writer: PacketWriter,
}

impl AsyncRead for Device {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if let Some(packet) = ready!(self.packets.poll_recv(cx)) {
            buf.put_slice(&packet[..packet.len().min(buf.remaining())]);
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Device {
    fn poll_write(self: Pin<&mut Self>, _: &mut Context<'_>, packet: &[u8]) -> Poll<io::Result<usize>> {
        (self.writer)(packet);
        Poll::Ready(Ok(packet.len()))
    }
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
    fn poll_shutdown(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }
}

/// Counts what a program reads and writes.
struct Counted {
    inner: IpStackTcpStream,
    counters: Arc<Counters>,
}

impl AsyncRead for Counted {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.inner).poll_read(cx, buf))?;
        self.counters.add_up(buf.filled().len() - before);
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Counted {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let written = ready!(Pin::new(&mut self.inner).poll_write(cx, data))?;
        self.counters.add_down(written);
        Poll::Ready(Ok(written))
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Addresses that only mean something inside a local network. They are never
/// sent to the server.
fn is_local(ip: Ipv4Addr) -> bool {
    ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_multicast()
        || ip.is_broadcast()
        || ip.octets()[0] == 0
}

struct Rules {
    platform: Arc<dyn Platform>,
    iran_direct: bool,
    direct_apps: Vec<String>,
}

impl Rules {
    fn is_direct(&self, transport: Transport, src: SocketAddrV4, dst: Ipv4Addr) -> bool {
        if self.iran_direct && is_iran(dst) {
            return true;
        }
        !self.direct_apps.is_empty()
            && self
                .platform
                .program(transport, src)
                .is_some_and(|program| self.direct_apps.contains(&program.to_lowercase()))
    }
}

/// Runs until dropped.
pub struct Stack {
    _tasks: JoinSet<()>,
    pub gateway: Arc<Gateway>,
}

impl Stack {
    pub fn start(
        platform: Arc<dyn Platform>,
        tunnel: &mut dyn Tunnel,
        settings: &Settings,
        udpgw_port: u16,
        links: watch::Receiver<Option<Arc<SshLink>>>,
        counters: Arc<Counters>,
    ) -> Result<Self, String> {
        let writer = tunnel.writer();
        let rules = Arc::new(Rules {
            platform: platform.clone(),
            iran_direct: settings.iran_direct,
            direct_apps: settings.direct_apps.iter().map(|p| p.to_lowercase()).collect(),
        });
        let gateway = Arc::new(Gateway::new(writer.clone(), counters.clone()));
        let mut tasks = JoinSet::new();
        if udpgw_port != 0 {
            let (gateway, links) = (gateway.clone(), links.clone());
            tasks.spawn(async move { gateway.run(udpgw_port, links).await });
        }

        let (tcp_tx, packets) = mpsc::channel(1024);
        tasks.spawn(dispatch(Dispatcher {
            packets: tunnel.packets(),
            tcp: tcp_tx,
            resolver: Arc::new(Resolver::new(links.clone())),
            direct: DirectUdp::new(platform, writer.clone()),
            direct_flows: std::collections::HashMap::new(),
            gateway: gateway.clone(),
            rules: rules.clone(),
            writer: writer.clone(),
        }));

        let mut tcp = TcpConfig::default();
        tcp.timeout = Duration::from_secs(3 * 3600);
        tcp.max_unacked_bytes = 512 * 1024;
        tcp.read_buffer_size = 512 * 1024;
        tcp.options = Some(vec![TcpOptions::MaximumSegmentSize(MTU - 40)]);
        let mut config = IpStackConfig::default();
        config.with_tcp_config(tcp);
        config.mtu(MTU).map_err(|e| e.to_string())?;
        let mut stack = IpStack::new(config, Device { packets, writer });
        tasks.spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    stream = stack.accept() => match stream {
                        Ok(IpStackStream::Tcp(stream)) => {
                            let (rules, links, counters) = (rules.clone(), links.clone(), counters.clone());
                            connections.spawn(async move {
                                if let Err(error) = forward(stream, &rules, &links, counters).await {
                                    log::debug!("connection ended: {error}");
                                }
                            });
                        }
                        Ok(_) => {}
                        Err(_) => break,
                    },
                    Some(_) = connections.join_next() => {}
                }
            }
        });
        Ok(Self { _tasks: tasks, gateway })
    }
}

async fn forward(
    mut program: IpStackTcpStream,
    rules: &Arc<Rules>,
    links: &watch::Receiver<Option<Arc<SshLink>>>,
    counters: Arc<Counters>,
) -> io::Result<()> {
    let (SocketAddr::V4(src), SocketAddr::V4(dst)) = (program.local_addr(), program.peer_addr()) else {
        return Ok(());
    };
    let host = if (*dst.ip(), dst.port()) == (TUNNEL_DNS, 53) { dns::UPSTREAMS[0] } else { *dst.ip() };
    if is_local(host) {
        return Ok(());
    }
    let lookup = rules.clone();
    let direct = tokio::task::spawn_blocking(move || lookup.is_direct(Transport::Tcp, src, host));
    if direct.await.unwrap_or(false) {
        let connect = connect_outside(dst.into(), &*rules.platform);
        let mut server = timeout(Duration::from_secs(20), connect).await??;
        copy_bidirectional_with_sizes(&mut program, &mut server, COPY_BUFFER, COPY_BUFFER).await?;
        return Ok(());
    }
    let link = current_link(links, Duration::from_secs(20)).await.ok_or(io::ErrorKind::NotConnected)?;
    let mut server = link.open(IpAddr::V4(host), dst.port()).await?;
    let mut program = Counted { inner: program, counters };
    copy_bidirectional_with_sizes(&mut program, &mut server, COPY_BUFFER, COPY_BUFFER).await?;
    Ok(())
}

struct Dispatcher {
    packets: mpsc::Receiver<Vec<u8>>,
    tcp: mpsc::Sender<Vec<u8>>,
    resolver: Arc<Resolver>,
    direct: DirectUdp,
    /// Remembered decisions, so programs are looked up once per flow.
    direct_flows: std::collections::HashMap<(SocketAddrV4, SocketAddrV4), bool>,
    gateway: Arc<Gateway>,
    rules: Arc<Rules>,
    writer: PacketWriter,
}

async fn dispatch(mut d: Dispatcher) {
    while let Some(packet) = d.packets.recv().await {
        match packet::protocol(&packet) {
            Some(packet::TCP) => {
                if d.tcp.send(packet).await.is_err() {
                    return;
                }
            }
            Some(packet::UDP) => d.udp(&packet),
            _ => {}
        }
    }
}

impl Dispatcher {
    fn udp(&mut self, packet: &[u8]) {
        let Some(udp) = packet::parse_udp(packet) else {
            return;
        };
        let (src, dst) = (udp.src, udp.dst);
        if dst.port() == 53 {
            let (resolver, writer, query) = (self.resolver.clone(), self.writer.clone(), udp.payload.to_vec());
            tokio::spawn(async move {
                if let Some(answer) = resolver.answer(&query).await {
                    writer(&packet::build_udp(dst, src, &dns::fit_udp(&query, answer)));
                }
            });
            return;
        }
        if is_local(*dst.ip()) {
            return;
        }
        if self.direct_flows.len() > 4096 {
            self.direct_flows.clear();
        }
        let rules = &self.rules;
        let direct =
            *self.direct_flows.entry((src, dst)).or_insert_with(|| rules.is_direct(Transport::Udp, src, *dst.ip()));
        if direct {
            if let Err(error) = self.direct.send(src, dst, udp.payload) {
                log::debug!("direct UDP failed: {error}");
            }
        } else if self.gateway.is_ready() {
            self.gateway.send(src, dst, udp.payload);
        } else if let Some(refusal) = packet::build_port_unreachable(packet) {
            (self.writer)(&refusal);
        }
    }
}
