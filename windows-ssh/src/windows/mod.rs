//! The Windows system layer. Everything it changes belongs to the virtual
//! adapter or to this process, so Windows itself undoes it when the app
//! ends, even after a crash.

pub mod autostart;
mod firewall;
mod network;
pub mod storage;
mod wintun;

use crate::platform::{PacketWriter, Platform, Transport, Tunnel, Uplink};
use firewall::Firewall;
use socket2::SockRef;
use std::{
    io,
    net::{Ipv4Addr, SocketAddrV4},
    path::Path,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
};
use tokio::sync::mpsc;
use wintun::{Adapter, Wintun};

pub(crate) fn wide(text: &str) -> Vec<u16> {
    text.encode_utf16().chain([0]).collect()
}

fn check(code: u32, what: &str) -> Result<(), String> {
    match code {
        0 => Ok(()),
        code => Err(format!("{what} failed: {}", io::Error::from_raw_os_error(code as i32))),
    }
}

pub struct Windows {
    wintun: Arc<Wintun>,
    /// Identifies our own adapter, which is never the uplink.
    tunnel: Arc<AtomicU64>,
}

impl Windows {
    /// Loads `wintun.dll`, which must lie next to the app.
    pub fn new() -> Result<Self, String> {
        let program = std::env::current_exe().map_err(|e| e.to_string())?;
        let folder = program.parent().unwrap_or(Path::new("."));
        let wintun = Arc::new(Wintun::load(&folder.join("wintun.dll"))?);
        Ok(Self { wintun, tunnel: Arc::default() })
    }
}

impl Platform for Windows {
    fn uplink(&self) -> Option<Uplink> {
        network::uplink(self.tunnel.load(Ordering::Relaxed))
    }

    fn bind_outside(&self, socket: SockRef<'_>, to: Ipv4Addr) -> io::Result<()> {
        if to.is_loopback() {
            return Ok(());
        }
        let uplink = self.uplink().ok_or(io::ErrorKind::NetworkUnreachable)?;
        network::bind_to_interface(&socket, uplink.index)
    }

    fn program(&self, transport: Transport, local: SocketAddrV4) -> Option<String> {
        network::program(transport, local)
    }

    fn open_tunnel(&self) -> Result<Box<dyn Tunnel>, String> {
        let adapter = Arc::new(Adapter::create(self.wintun.clone())?);
        self.tunnel.store(adapter.luid(), Ordering::Relaxed);
        let tunnel = WindowsTunnel {
            firewall: Mutex::new(Some(Firewall::block_outside(adapter.luid())?)),
            own: self.tunnel.clone(),
            adapter,
        };
        // From here on nothing can slip past the tunnel.
        network::configure(tunnel.adapter.luid())?;
        network::set_routes(tunnel.adapter.luid(), true)?;
        network::flush_dns();
        Ok(Box::new(tunnel))
    }
}

struct WindowsTunnel {
    firewall: Mutex<Option<Firewall>>,
    own: Arc<AtomicU64>,
    adapter: Arc<Adapter>,
}

impl Tunnel for WindowsTunnel {
    fn packets(&mut self) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(4096);
        let adapter = self.adapter.clone();
        std::thread::spawn(move || adapter.read_packets(|packet| tx.blocking_send(packet).is_ok()));
        rx
    }

    fn writer(&self) -> PacketWriter {
        let adapter = self.adapter.clone();
        Arc::new(move |packet| adapter.write_packet(packet))
    }

    fn capture(&self, on: bool) -> Result<(), String> {
        let mut firewall = self.firewall.lock().unwrap();
        if on && firewall.is_none() {
            *firewall = Some(Firewall::block_outside(self.adapter.luid())?);
        }
        network::set_routes(self.adapter.luid(), on)?;
        network::set_dns(self.adapter.luid(), on)?;
        if !on {
            *firewall = None;
        }
        network::flush_dns();
        Ok(())
    }
}

impl Drop for WindowsTunnel {
    fn drop(&mut self) {
        // Routes, addresses and DNS settings vanish with the adapter.
        self.adapter.close();
        *self.firewall.lock().unwrap() = None;
        self.own.store(0, Ordering::Relaxed);
        network::flush_dns();
    }
}
