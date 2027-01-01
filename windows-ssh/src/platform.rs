//! What the engine needs from the operating system.

use socket2::SockRef;
use std::{io, net::Ipv4Addr, net::SocketAddrV4, sync::Arc};
use tokio::sync::mpsc;

/// Address of this computer inside the tunnel.
pub const TUNNEL_ADDRESS: Ipv4Addr = Ipv4Addr::new(172, 19, 0, 1);
/// DNS server address inside the tunnel; the app answers it itself.
pub const TUNNEL_DNS: Ipv4Addr = Ipv4Addr::new(172, 19, 0, 2);
pub const TUNNEL_PREFIX: u8 = 30;
pub const MTU: u16 = 9000;

pub type PacketWriter = Arc<dyn Fn(&[u8]) + Send + Sync>;

/// The real network connection the tunnel runs over.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Uplink {
    pub index: u32,
    pub address: Ipv4Addr,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Transport {
    Tcp,
    Udp,
}

pub trait Platform: Send + Sync + 'static {
    fn uplink(&self) -> Option<Uplink>;
    /// Makes a socket of this app use the real network, never the tunnel.
    fn bind_outside(&self, socket: SockRef<'_>, to: Ipv4Addr) -> io::Result<()>;
    /// Full path of the program that owns a local port.
    fn program(&self, transport: Transport, local: SocketAddrV4) -> Option<String>;
    /// Creates the virtual adapter and sends all traffic into it. Anything
    /// that does not fit into the tunnel is blocked while it is open, and
    /// dropping the tunnel undoes every change.
    fn open_tunnel(&self) -> Result<Box<dyn Tunnel>, String>;
}

pub trait Tunnel: Send + Sync {
    /// Packets programs send. Yields once.
    fn packets(&mut self) -> mpsc::Receiver<Vec<u8>>;
    fn writer(&self) -> PacketWriter;
    /// `false` lets traffic use the normal network again.
    fn capture(&self, on: bool) -> Result<(), String>;
}
