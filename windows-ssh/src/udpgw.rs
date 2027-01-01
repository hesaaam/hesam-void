//! Client side of badvpn's udpgw protocol, which carries UDP inside SSH.

use std::net::{Ipv4Addr, SocketAddrV4};

pub const KEEPALIVE: [u8; 5] = [3, 0, 1, 0, 0];
const REBIND: u8 = 2;
const IPV6: u8 = 8;

/// One frame, with its length prefix. `rebind` gives a reused id a new socket.
pub fn encode(id: u16, rebind: bool, to: SocketAddrV4, payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(11 + payload.len());
    out.extend(((9 + payload.len()) as u16).to_le_bytes());
    out.push(if rebind { REBIND } else { 0 });
    out.extend(id.to_le_bytes());
    out.extend(to.ip().octets());
    out.extend(to.port().to_be_bytes());
    out.extend(payload);
    out
}

/// Reads a frame without its length prefix.
pub fn decode(frame: &[u8]) -> Option<(u16, SocketAddrV4, &[u8])> {
    let head = frame.get(..9)?;
    if head[0] & IPV6 != 0 {
        return None;
    }
    let ip = Ipv4Addr::new(head[3], head[4], head[5], head[6]);
    let from = SocketAddrV4::new(ip, u16::from_be_bytes([head[7], head[8]]));
    Some((u16::from_le_bytes([head[1], head[2]]), from, &frame[9..]))
}
