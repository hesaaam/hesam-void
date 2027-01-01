//! A Linux stand-in for the Windows system layer, for tests in a network
//! namespace. The real network card is named in `HV_UPLINK`.

use hvssh::platform::*;
use socket2::SockRef;
use std::{
    fs::{File, OpenOptions},
    io::{self, Read, Write},
    net::{Ipv4Addr, SocketAddrV4},
    os::fd::AsRawFd,
    process::Command,
    sync::Arc,
};
use tokio::sync::mpsc;

pub struct Linux;

fn card() -> String {
    std::env::var("HV_UPLINK").unwrap()
}
fn ip(args: &str) -> Result<(), String> {
    let done = Command::new("ip").args(args.split(' ')).status().map_err(|e| e.to_string())?;
    done.success().then_some(()).ok_or(format!("ip {args}"))
}

impl Platform for Linux {
    fn uplink(&self) -> Option<Uplink> {
        // Not /sys, which shows the network namespace it was mounted in.
        let out = Command::new("ip").args(["link", "show", &card()]).output().ok()?;
        let up = String::from_utf8_lossy(&out.stdout).contains("LOWER_UP");
        up.then_some(Uplink { index: 1, address: Ipv4Addr::UNSPECIFIED })
    }
    fn bind_outside(&self, socket: SockRef<'_>, _: Ipv4Addr) -> io::Result<()> {
        socket.bind_device(Some(card().as_bytes()))
    }
    fn program(&self, _: Transport, local: SocketAddrV4) -> Option<String> {
        // Tests mark "direct" programs by their local port.
        (local.port() == 45454).then(|| "/Test/Direct.exe".into())
    }
    fn open_tunnel(&self) -> Result<Box<dyn Tunnel>, String> {
        let file = OpenOptions::new().read(true).write(true).open("/dev/net/tun").map_err(|e| e.to_string())?;
        let mut request = [0u8; 40];
        request[..3].copy_from_slice(b"hv0");
        request[16..18].copy_from_slice(&0x1001u16.to_ne_bytes());
        unsafe extern "C" {
            fn ioctl(fd: i32, request: u64, ...) -> i32;
        }
        if unsafe { ioctl(file.as_raw_fd(), 0x4004_54ca, request.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error().to_string());
        }
        ip(&format!("addr add {TUNNEL_ADDRESS}/{TUNNEL_PREFIX} dev hv0"))?;
        ip(&format!("link set hv0 mtu {MTU} up"))?;
        let tunnel = LinuxTunnel(Arc::new(file));
        tunnel.capture(true)?;
        Ok(Box::new(tunnel))
    }
}

struct LinuxTunnel(Arc<File>);

impl Tunnel for LinuxTunnel {
    fn packets(&mut self) -> mpsc::Receiver<Vec<u8>> {
        let (tx, rx) = mpsc::channel(1024);
        let file = self.0.clone();
        std::thread::spawn(move || {
            let mut buffer = vec![0; 65_535];
            while let Ok(n) = (&*file).read(&mut buffer) {
                if tx.blocking_send(buffer[..n].to_vec()).is_err() {
                    break;
                }
            }
        });
        rx
    }
    fn writer(&self) -> PacketWriter {
        let file = self.0.clone();
        Arc::new(move |packet| drop((&*file).write(packet)))
    }
    fn capture(&self, on: bool) -> Result<(), String> {
        let action = if on { "add" } else { "del" };
        ip(&format!("route {action} 0.0.0.0/1 dev hv0"))?;
        ip(&format!("route {action} 128.0.0.0/1 dev hv0"))
    }
}

impl Drop for LinuxTunnel {
    fn drop(&mut self) {
        let _ = ip("link del hv0");
    }
}
