//! The few IPv4 packets the app reads and writes itself.

use std::net::{Ipv4Addr, SocketAddrV4};

pub const TCP: u8 = 6;
pub const UDP: u8 = 17;
const ICMP: u8 = 1;

pub struct Udp<'a> {
    pub src: SocketAddrV4,
    pub dst: SocketAddrV4,
    pub payload: &'a [u8],
}

fn checksum(parts: &[&[u8]]) -> [u8; 2] {
    let mut sum = 0u32;
    // Every part but the last has an even length.
    for part in parts {
        for pair in part.chunks(2) {
            sum += u32::from(u16::from_be_bytes([pair[0], *pair.get(1).unwrap_or(&0)]));
        }
    }
    while sum >> 16 != 0 {
        sum = (sum & 0xffff) + (sum >> 16);
    }
    (!(sum as u16)).to_be_bytes()
}

/// Header length and the packet cut to its stated size.
fn ipv4(packet: &[u8]) -> Option<(usize, &[u8])> {
    if packet.len() < 20 || packet[0] >> 4 != 4 {
        return None;
    }
    let header = usize::from(packet[0] & 15) * 4;
    let total = usize::from(u16::from_be_bytes([packet[2], packet[3]]));
    (header >= 20 && total >= header).then_some(())?;
    Some((header, packet.get(..total)?))
}

pub fn protocol(packet: &[u8]) -> Option<u8> {
    ipv4(packet).map(|(_, packet)| packet[9])
}

pub fn destination(packet: &[u8]) -> Option<Ipv4Addr> {
    ipv4(packet).map(|(_, p)| Ipv4Addr::new(p[16], p[17], p[18], p[19]))
}

pub fn parse_udp(packet: &[u8]) -> Option<Udp<'_>> {
    let (header, packet) = ipv4(packet)?;
    let fragment = u16::from_be_bytes([packet[6], packet[7]]) & 0x3fff != 0;
    if packet[9] != UDP || fragment {
        return None;
    }
    let udp = packet.get(header..)?;
    let length = usize::from(u16::from_be_bytes([*udp.get(4)?, *udp.get(5)?]));
    let payload = udp.get(8..length)?;
    let end = |ip: usize, port: usize| {
        let a = &packet[ip..ip + 4];
        let port = u16::from_be_bytes([udp[port], udp[port + 1]]);
        SocketAddrV4::new(Ipv4Addr::new(a[0], a[1], a[2], a[3]), port)
    };
    Some(Udp { src: end(12, 0), dst: end(16, 2), payload })
}

fn ipv4_header(protocol: u8, src: Ipv4Addr, dst: Ipv4Addr, payload: usize) -> Vec<u8> {
    let total = (20 + payload) as u16;
    let mut out = Vec::with_capacity(usize::from(total));
    out.extend([0x45, 0]);
    out.extend(total.to_be_bytes());
    out.extend([0, 0, 0x40, 0, 64, protocol, 0, 0]);
    out.extend(src.octets());
    out.extend(dst.octets());
    let sum = checksum(&[&out]);
    out[10..12].copy_from_slice(&sum);
    out
}

/// `payload` must fit an IPv4 packet; longer data is cut off.
pub fn build_udp(src: SocketAddrV4, dst: SocketAddrV4, payload: &[u8]) -> Vec<u8> {
    let payload = &payload[..payload.len().min(65_507)];
    let length = (8 + payload.len()) as u16;
    let mut out = ipv4_header(UDP, *src.ip(), *dst.ip(), usize::from(length));
    out.extend(src.port().to_be_bytes());
    out.extend(dst.port().to_be_bytes());
    out.extend(length.to_be_bytes());
    out.extend([0, 0]);
    out.extend(payload);
    let mut sum = checksum(&[&out[12..20], &[0, UDP], &length.to_be_bytes(), &out[20..]]);
    if sum == [0, 0] {
        sum = [0xff, 0xff];
    }
    out[26..28].copy_from_slice(&sum);
    out
}

/// Tells the sender of `original` that its destination port is closed, so
/// programs fall back to TCP at once instead of waiting for a timeout.
pub fn build_port_unreachable(original: &[u8]) -> Option<Vec<u8>> {
    let (header, packet) = ipv4(original)?;
    let quoted = &packet[..packet.len().min(header + 8)];
    let address = |at: usize| Ipv4Addr::from(<[u8; 4]>::try_from(&packet[at..at + 4]).unwrap());
    let mut out = ipv4_header(ICMP, address(16), address(12), 8 + quoted.len());
    let sum = checksum(&[&[3, 3], quoted]);
    out.extend([3, 3, sum[0], sum[1], 0, 0, 0, 0]);
    out.extend(quoted);
    Some(out)
}
