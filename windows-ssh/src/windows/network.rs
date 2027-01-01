//! Addresses, routes, DNS and sockets.

use super::{check, wide};
use crate::platform::{MTU, TUNNEL_ADDRESS, TUNNEL_DNS, TUNNEL_PREFIX, Transport, Uplink};
use socket2::SockRef;
use std::{
    io, mem,
    net::{Ipv4Addr, SocketAddrV4},
    os::windows::io::AsRawSocket,
    ptr::null_mut,
};
use windows_sys::Win32::{
    Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_NOT_FOUND, ERROR_OBJECT_ALREADY_EXISTS},
    NetworkManagement::{
        IpHelper::*,
        Ndis::{IfOperStatusUp, NET_LUID_LH},
    },
    Networking::WinSock::{
        AF_INET, AF_INET6, IN_ADDR, IP_UNICAST_IF, IPPROTO_IP, IpDadStatePreferred, MIB_IPPROTO_NETMGMT, SOCKADDR_IN,
        SOCKADDR_INET, setsockopt,
    },
    System::{
        LibraryLoader::{GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW},
        Threading::{OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION, QueryFullProcessImageNameW},
    },
};

fn luid(value: u64) -> NET_LUID_LH {
    NET_LUID_LH { Value: value }
}

fn sockaddr(ip: Ipv4Addr) -> SOCKADDR_INET {
    let mut address = SOCKADDR_INET::default();
    address.Ipv4 = SOCKADDR_IN { sin_family: AF_INET, sin_port: 0, sin_addr: in_addr(ip), sin_zero: [0; 8] };
    address
}

fn in_addr(ip: Ipv4Addr) -> IN_ADDR {
    let mut address = IN_ADDR::default();
    address.S_un.S_addr = u32::from_ne_bytes(ip.octets());
    address
}

fn ip_of(address: &SOCKADDR_INET) -> Ipv4Addr {
    Ipv4Addr::from(unsafe { address.Ipv4.sin_addr.S_un.S_addr }.to_ne_bytes())
}

/// The connected network card Windows would use without the tunnel.
pub fn uplink(tunnel: u64) -> Option<Uplink> {
    unsafe {
        let mut table = null_mut();
        if GetIpForwardTable2(AF_INET, &mut table) != 0 {
            return None;
        }
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        let best = rows
            .iter()
            .filter(|row| row.DestinationPrefix.PrefixLength == 0 && row.InterfaceLuid.Value != tunnel)
            .filter_map(|row| {
                let mut card = MIB_IF_ROW2 { InterfaceIndex: row.InterfaceIndex, ..Default::default() };
                let mut ip =
                    MIB_IPINTERFACE_ROW { Family: AF_INET, InterfaceIndex: row.InterfaceIndex, ..Default::default() };
                let up = GetIfEntry2(&mut card) == 0
                    && card.OperStatus == IfOperStatusUp
                    && GetIpInterfaceEntry(&mut ip) == 0
                    && ip.Connected;
                up.then(|| (row.Metric.saturating_add(ip.Metric), row.InterfaceIndex))
            })
            .min()
            .map(|(_, index)| index);
        FreeMibTable(table.cast());
        let index = best?;
        Some(Uplink { index, address: interface_address(index)? })
    }
}

unsafe fn interface_address(index: u32) -> Option<Ipv4Addr> {
    unsafe {
        let mut table = null_mut();
        if GetUnicastIpAddressTable(AF_INET, &mut table) != 0 {
            return None;
        }
        let rows = std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize);
        let address = rows.iter().find(|row| row.InterfaceIndex == index).map(|row| ip_of(&row.Address));
        FreeMibTable(table.cast());
        address
    }
}

pub fn bind_to_interface(socket: &SockRef<'_>, index: u32) -> io::Result<()> {
    // For IPv4 the index is expected in network byte order.
    let value = index.to_be_bytes();
    let result = unsafe {
        setsockopt(socket.as_raw_socket() as usize, IPPROTO_IP, IP_UNICAST_IF, value.as_ptr(), value.len() as i32)
    };
    if result == 0 { Ok(()) } else { Err(io::Error::last_os_error()) }
}

/// Gives the adapter its address, MTU, metric and DNS server.
pub fn configure(adapter: u64) -> Result<(), String> {
    unsafe {
        let mut address = MIB_UNICASTIPADDRESS_ROW::default();
        InitializeUnicastIpAddressEntry(&mut address);
        address.InterfaceLuid = luid(adapter);
        address.Address = sockaddr(TUNNEL_ADDRESS);
        address.OnLinkPrefixLength = TUNNEL_PREFIX;
        address.DadState = IpDadStatePreferred;
        let code = CreateUnicastIpAddressEntry(&address);
        check(if code == ERROR_OBJECT_ALREADY_EXISTS { 0 } else { code }, "Setting the tunnel address")?;

        for family in [AF_INET, AF_INET6] {
            let mut ip = MIB_IPINTERFACE_ROW::default();
            InitializeIpInterfaceEntry(&mut ip);
            ip.Family = family;
            ip.InterfaceLuid = luid(adapter);
            if GetIpInterfaceEntry(&mut ip) != 0 {
                if family == AF_INET6 {
                    continue; // IPv6 is turned off in Windows.
                }
                return Err("The tunnel adapter did not start.".into());
            }
            ip.SitePrefixLength = 0;
            ip.UseAutomaticMetric = false;
            ip.Metric = 0;
            ip.NlMtu = MTU.into();
            check(SetIpInterfaceEntry(&mut ip), "Configuring the tunnel")?;
        }
    }
    set_dns(adapter, true)
}

pub fn set_dns(adapter: u64, on: bool) -> Result<(), String> {
    unsafe {
        let mut guid = mem::zeroed();
        check(ConvertInterfaceLuidToGuid(&luid(adapter), &mut guid), "Finding the tunnel adapter")?;
        let mut server = wide(&if on { TUNNEL_DNS.to_string() } else { String::new() });
        let settings = DNS_INTERFACE_SETTINGS {
            Version: DNS_INTERFACE_SETTINGS_VERSION1,
            Flags: DNS_SETTING_NAMESERVER.into(),
            NameServer: server.as_mut_ptr(),
            ..Default::default()
        };
        check(SetInterfaceDnsSettings(guid, &settings), "Setting the DNS server")
    }
}

/// Two halves of the internet, which win over the default route without
/// touching it. Local networks have narrower routes and stay reachable.
pub fn set_routes(adapter: u64, on: bool) -> Result<(), String> {
    for half in [Ipv4Addr::UNSPECIFIED, Ipv4Addr::new(128, 0, 0, 0)] {
        unsafe {
            let mut route = MIB_IPFORWARD_ROW2::default();
            InitializeIpForwardEntry(&mut route);
            route.InterfaceLuid = luid(adapter);
            route.DestinationPrefix.Prefix = sockaddr(half);
            route.DestinationPrefix.PrefixLength = 1;
            route.NextHop = sockaddr(Ipv4Addr::UNSPECIFIED);
            route.Metric = 0;
            route.Protocol = MIB_IPPROTO_NETMGMT;
            let code = if on { CreateIpForwardEntry2(&route) } else { DeleteIpForwardEntry2(&route) };
            let done = matches!(code, ERROR_OBJECT_ALREADY_EXISTS | ERROR_NOT_FOUND);
            check(if done { 0 } else { code }, "Setting the routes")?;
        }
    }
    Ok(())
}

/// Forgets names looked up on the other network.
pub fn flush_dns() {
    unsafe {
        let library = LoadLibraryExW(wide("dnsapi.dll").as_ptr(), null_mut(), LOAD_LIBRARY_SEARCH_SYSTEM32);
        if library.is_null() {
            return;
        }
        if let Some(flush) = GetProcAddress(library, c"DnsFlushResolverCache".as_ptr().cast()) {
            let flush: unsafe extern "system" fn() -> i32 = mem::transmute(flush);
            flush();
        }
    }
}

fn table(read: impl Fn(*mut u8, *mut u32) -> u32) -> Option<Vec<u32>> {
    let mut size = 64 * 1024u32;
    for _ in 0..6 {
        let mut buffer = vec![0u32; size as usize / 4 + 1];
        size = buffer.len() as u32 * 4;
        match read(buffer.as_mut_ptr().cast(), &mut size) {
            0 => return Some(buffer),
            ERROR_INSUFFICIENT_BUFFER => size += 16 * 1024,
            _ => return None,
        }
    }
    None
}

pub fn program(transport: Transport, local: SocketAddrV4) -> Option<String> {
    let port = u32::from(local.port().to_be());
    let address = u32::from_ne_bytes(local.ip().octets());
    let pid = match transport {
        Transport::Tcp => {
            let data = table(|buffer, size| unsafe {
                GetExtendedTcpTable(buffer.cast(), size, 0, AF_INET.into(), TCP_TABLE_OWNER_PID_ALL, 0)
            })?;
            let rows = data[1..].as_chunks::<{ mem::size_of::<MIB_TCPROW_OWNER_PID>() / 4 }>().0.iter();
            rows.take(data[0] as usize).find(|row| row[1] == address && row[2] & 0xffff == port).map(|row| row[5])?
        }
        Transport::Udp => {
            let data = table(|buffer, size| unsafe {
                GetExtendedUdpTable(buffer.cast(), size, 0, AF_INET.into(), UDP_TABLE_OWNER_PID, 0)
            })?;
            let rows = data[1..].as_chunks::<{ mem::size_of::<MIB_UDPROW_OWNER_PID>() / 4 }>().0.iter();
            rows.take(data[0] as usize)
                .find(|row| (row[0] == address || row[0] == 0) && row[1] & 0xffff == port)
                .map(|row| row[2])?
        }
    };
    unsafe {
        let process = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, pid);
        if process.is_null() {
            return None;
        }
        let mut name = [0u16; 1024];
        let mut length = name.len() as u32;
        let found = QueryFullProcessImageNameW(process, 0, name.as_mut_ptr(), &mut length) != 0;
        CloseHandle(process);
        found.then(|| String::from_utf16_lossy(&name[..length as usize]))
    }
}
