use hvssh::{dns, iran::is_iran, packet, udpgw};
use std::net::{Ipv4Addr, SocketAddrV4};

fn sum(data: &[u8]) -> u16 {
    let mut s = 0u32;
    for c in data.chunks(2) {
        s += u32::from(u16::from_be_bytes([c[0], *c.get(1).unwrap_or(&0)]));
    }
    while s >> 16 != 0 {
        s = (s & 0xffff) + (s >> 16);
    }
    s as u16
}
fn addr(s: &str) -> SocketAddrV4 {
    s.parse().unwrap()
}
/// `example.com`, recursion desired.
fn query(id: u16, qtype: u16) -> Vec<u8> {
    let mut q = id.to_be_bytes().to_vec();
    q.extend([1, 0, 0, 1, 0, 0, 0, 0, 0, 0]);
    q.extend(b"\x07example\x03com\x00");
    q.extend(qtype.to_be_bytes());
    q.extend([0, 1]);
    q
}

#[test]
fn udp_packet_round_trip_has_valid_checksums() {
    for payload in [&b"hello"[..], b"", b"evenlen!"] {
        let p = packet::build_udp(addr("8.8.8.8:53"), addr("172.19.0.1:5000"), payload);
        assert_eq!(sum(&p[..20]), 0xffff);
        let mut pseudo = p[12..20].to_vec();
        pseudo.extend([0, 17]);
        pseudo.extend(((p.len() - 20) as u16).to_be_bytes());
        pseudo.extend(&p[20..]);
        assert_eq!(sum(&pseudo), 0xffff);
        let u = packet::parse_udp(&p).unwrap();
        assert_eq!((u.src, u.dst, u.payload), (addr("8.8.8.8:53"), addr("172.19.0.1:5000"), payload));
    }
}

#[test]
fn malformed_packets_are_ignored() {
    let good = packet::build_udp(addr("1.1.1.1:1"), addr("2.2.2.2:2"), b"data");
    for cut in 0..good.len() {
        assert!(packet::parse_udp(&good[..cut]).is_none(), "cut at {cut}");
    }
    let mut fragment = good.clone();
    fragment[6] = 0x20;
    assert!(packet::parse_udp(&fragment).is_none());
    let mut lying = good.clone();
    lying[24] = 0xff;
    assert!(packet::parse_udp(&lying).is_none());
}

#[test]
fn blocked_udp_gets_a_port_unreachable() {
    let original = packet::build_udp(addr("172.19.0.1:5000"), addr("9.9.9.9:443"), &[7; 100]);
    let icmp = packet::build_port_unreachable(&original).unwrap();
    assert_eq!(packet::protocol(&icmp), Some(1));
    assert_eq!(&icmp[12..16], &[9, 9, 9, 9]);
    assert_eq!(&icmp[16..20], &[172, 19, 0, 1]);
    assert_eq!(&icmp[20..22], &[3, 3]);
    assert_eq!(sum(&icmp[..20]), 0xffff);
    assert_eq!(sum(&icmp[20..]), 0xffff);
    assert_eq!(&icmp[28..56], &original[..28]);
}

#[test]
fn ipv6_questions_get_an_empty_answer() {
    let q = query(0x1234, 28);
    assert!(dns::is_ipv6_question(&q));
    assert!(!dns::is_ipv6_question(&query(1, 1)));
    let a = dns::empty_answer(&q).unwrap();
    assert_eq!(&a[..2], &[0x12, 0x34]);
    assert_eq!(a[2] & 0x80, 0x80);
    assert_eq!(a[3] & 0x0f, 0);
    assert_eq!(&a[6..12], &[0; 6]);
    assert_eq!(&a[12..], &q[12..]);
}

#[test]
fn failed_lookups_get_servfail() {
    let a = dns::servfail(&query(7, 1)).unwrap();
    assert_eq!(a[3] & 0x0f, 2);
    assert!(dns::servfail(&[0; 5]).is_none());
}

#[test]
fn answers_too_big_for_udp_are_truncated() {
    let q = query(9, 16);
    let mut big = q.clone();
    big[2] |= 0x80;
    big[7] = 1;
    big.extend([0; 900]);
    let small = dns::fit_udp(&q, big.clone());
    assert!(small.len() <= 512);
    assert_eq!(small[2] & 2, 2);
    // The same answer fits once the client announces a larger buffer.
    let mut edns = q.clone();
    edns[11] = 1;
    edns.extend([0, 0, 41, 0x10, 0, 0, 0, 0, 0, 0, 0]);
    assert_eq!(dns::fit_udp(&edns, big.clone()), big);
}

#[test]
fn hostile_dns_names_do_not_crash() {
    let mut q = query(1, 1);
    q[12] = 0xff;
    assert!(dns::empty_answer(&q).is_none());
    assert!(!dns::is_ipv6_question(&q));
}

#[test]
fn udpgw_frames_match_badvpn() {
    let f = udpgw::encode(5, false, addr("1.2.3.4:443"), b"hi");
    assert_eq!(f, [11, 0, 0, 5, 0, 1, 2, 3, 4, 1, 187, b'h', b'i']);
    assert_eq!(udpgw::encode(5, true, addr("1.2.3.4:443"), b"")[2], 2);
    let (id, from, data) = udpgw::decode(&f[2..]).unwrap();
    assert_eq!((id, from, data), (5, addr("1.2.3.4:443"), &b"hi"[..]));
    assert!(udpgw::decode(&f[2..8]).is_none());
    assert_eq!(udpgw::KEEPALIVE, [3, 0, 1, 0, 0]);
}

#[test]
fn knows_iranian_addresses() {
    let is = |s: &str| is_iran(s.parse::<Ipv4Addr>().unwrap());
    assert!(is("2.144.0.0") && is("2.147.255.255") && is("2.57.3.9"));
    assert!(!is("2.148.0.0") && !is("1.1.1.1") && !is("8.8.8.8") && !is("0.0.0.0") && !is("255.255.255.255"));
}
