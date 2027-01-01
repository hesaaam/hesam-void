//! Address ranges assigned to Iran, from the public RIR delegation data.

use std::{net::Ipv4Addr, sync::LazyLock};

static RANGES: LazyLock<Vec<(u32, u32)>> = LazyLock::new(|| {
    let mut ranges: Vec<_> = include_str!("../assets/iran-ipv4.txt")
        .lines()
        .filter_map(|line| {
            let (net, bits) = line.trim().split_once('/')?;
            let net = u32::from(net.parse::<Ipv4Addr>().ok()?);
            let size = u32::MAX.checked_shr(bits.parse().ok()?).unwrap_or(0);
            Some((net, net | size))
        })
        .collect();
    ranges.sort_unstable();
    ranges
});

pub fn is_iran(address: Ipv4Addr) -> bool {
    let address = u32::from(address);
    let after = RANGES.partition_point(|&(start, _)| start <= address);
    after > 0 && address <= RANGES[after - 1].1
}
