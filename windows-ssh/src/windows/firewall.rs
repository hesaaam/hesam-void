//! Blocks everything that would bypass the tunnel, with the Windows
//! Filtering Platform. The rules belong to a dynamic session: Windows drops
//! them as soon as this process ends for any reason.

use super::{check, wide};
use std::{
    mem,
    ptr::{null, null_mut},
};
use windows_sys::{
    Win32::{Foundation::HANDLE, NetworkManagement::WindowsFilteringPlatform::*, System::Rpc::RPC_C_AUTHN_WINNT},
    core::GUID,
};

const SUBLAYER: GUID = GUID::from_u128(0x5b1f6c0e_3d57_4a86_8f0e_90c1e7a2b46d);
const TCP: u8 = 6;
const UDP: u8 = 17;
const ICMPV6: u8 = 58;

pub struct Firewall(HANDLE);

// The engine handle may be used and closed from any thread.
unsafe impl Send for Firewall {}

/// One condition, owning the data Windows reads through pointers.
enum Match {
    App(*mut FWP_BYTE_BLOB),
    Interface(Box<u64>),
    Loopback,
    Protocol(u8),
    RemotePort(u16),
    V4(Box<FWP_V4_ADDR_AND_MASK>),
    V6(Box<FWP_V6_ADDR_AND_MASK>),
}

impl Match {
    fn condition(&mut self) -> FWPM_FILTER_CONDITION0 {
        let mut value = FWP_CONDITION_VALUE0::default();
        let (key, kind) = match self {
            Self::App(id) => {
                value.Anonymous.byteBlob = *id;
                (FWPM_CONDITION_ALE_APP_ID, FWP_BYTE_BLOB_TYPE)
            }
            Self::Interface(luid) => {
                value.Anonymous.uint64 = &mut **luid;
                (FWPM_CONDITION_IP_LOCAL_INTERFACE, FWP_UINT64)
            }
            Self::Loopback => {
                value.Anonymous.uint32 = FWP_CONDITION_FLAG_IS_LOOPBACK;
                (FWPM_CONDITION_FLAGS, FWP_UINT32)
            }
            Self::Protocol(protocol) => {
                value.Anonymous.uint8 = *protocol;
                (FWPM_CONDITION_IP_PROTOCOL, FWP_UINT8)
            }
            Self::RemotePort(port) => {
                value.Anonymous.uint16 = *port;
                (FWPM_CONDITION_IP_REMOTE_PORT, FWP_UINT16)
            }
            Self::V4(net) => {
                value.Anonymous.v4AddrMask = &mut **net;
                (FWPM_CONDITION_IP_REMOTE_ADDRESS, FWP_V4_ADDR_MASK)
            }
            Self::V6(net) => {
                value.Anonymous.v6AddrMask = &mut **net;
                (FWPM_CONDITION_IP_REMOTE_ADDRESS, FWP_V6_ADDR_MASK)
            }
        };
        value.r#type = kind;
        let matches = if matches!(self, Self::Loopback) { FWP_MATCH_FLAGS_ALL_SET } else { FWP_MATCH_EQUAL };
        FWPM_FILTER_CONDITION0 { fieldKey: key, matchType: matches, conditionValue: value }
    }
}

fn v4(net: [u8; 4], bits: u32) -> Match {
    Match::V4(Box::new(FWP_V4_ADDR_AND_MASK { addr: u32::from_be_bytes(net), mask: u32::MAX << (32 - bits) }))
}

fn v6(start: u16, bits: u8) -> Match {
    let mut addr = [0; 16];
    addr[..2].copy_from_slice(&start.to_be_bytes());
    Match::V6(Box::new(FWP_V6_ADDR_AND_MASK { addr, prefixLength: bits }))
}

#[derive(Clone, Copy, PartialEq)]
enum Action {
    /// No other security software can lift it.
    Block,
    /// Other security software may still block it.
    Permit,
    /// Also holds against blocks of Windows' own firewall.
    Insist,
}
use Action::{Block, Insist, Permit};

const V4: [GUID; 2] = [FWPM_LAYER_ALE_AUTH_CONNECT_V4, FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V4];
const V6: [GUID; 2] = [FWPM_LAYER_ALE_AUTH_CONNECT_V6, FWPM_LAYER_ALE_AUTH_RECV_ACCEPT_V6];

impl Firewall {
    pub fn block_outside(tunnel: u64) -> Result<Self, String> {
        let mut name = wide("Hesam Void SSH");
        let firewall = unsafe {
            let mut session = FWPM_SESSION0 { flags: FWPM_SESSION_FLAG_DYNAMIC, ..Default::default() };
            session.displayData.name = name.as_mut_ptr();
            let mut engine = null_mut();
            let code = FwpmEngineOpen0(null(), RPC_C_AUTHN_WINNT, null(), &session, &mut engine);
            check(code, "Opening the Windows firewall")?;
            Self(engine)
        };
        let engine = firewall.0;
        unsafe {
            check(FwpmTransactionBegin0(engine, 0), "Preparing the firewall")?;
            let mut sublayer = FWPM_SUBLAYER0 { subLayerKey: SUBLAYER, weight: u16::MAX, ..Default::default() };
            sublayer.displayData.name = name.as_mut_ptr();
            check(FwpmSubLayerAdd0(engine, &sublayer, null_mut()), "Preparing the firewall")?;

            let program = std::env::current_exe().map_err(|e| e.to_string())?;
            let mut app = null_mut();
            let path = wide(&program.to_string_lossy());
            check(FwpmGetAppIdFromFileName0(path.as_ptr(), &mut app), "Preparing the firewall")?;
            let result = firewall.add_rules(tunnel, app, &mut name);
            FwpmFreeMemory0((&raw mut app).cast());
            result?;
            check(FwpmTransactionCommit0(engine), "Turning on the firewall")?;
        }
        Ok(firewall)
    }

    /// Higher weights win.
    fn add_rules(&self, tunnel: u64, app: *mut FWP_BYTE_BLOB, name: &mut [u16]) -> Result<(), String> {
        let mut add = |layers: &[GUID], weight: u8, action: Action, mut matches: Vec<Match>| {
            let mut conditions: Vec<_> = matches.iter_mut().map(Match::condition).collect();
            for layer in layers {
                let mut filter: FWPM_FILTER0 = unsafe { mem::zeroed() };
                filter.displayData.name = name.as_mut_ptr();
                filter.layerKey = *layer;
                filter.subLayerKey = SUBLAYER;
                filter.weight.r#type = FWP_UINT8;
                filter.weight.Anonymous.uint8 = weight;
                filter.numFilterConditions = conditions.len() as u32;
                filter.filterCondition = conditions.as_mut_ptr();
                filter.action.r#type = if action == Block { FWP_ACTION_BLOCK } else { FWP_ACTION_PERMIT };
                filter.flags = if action == Permit { 0 } else { FWPM_FILTER_FLAG_CLEAR_ACTION_RIGHT };
                let code = unsafe { FwpmFilterAdd0(self.0, &filter, null_mut(), null_mut()) };
                check(code, "Adding a firewall rule")?;
            }
            Ok::<_, String>(())
        };

        // The app's own "port unreachable" answers, which Windows' firewall
        // would drop. Only this app can write to the tunnel adapter.
        add(&[FWPM_LAYER_INBOUND_ICMP_ERROR_V4], 15, Insist, vec![Match::Interface(Box::new(tunnel))])?;

        let all = [V4[0], V4[1], V6[0], V6[1]];
        add(&all, 15, Permit, vec![Match::Loopback])?;
        add(&V4, 14, Permit, vec![Match::App(app)])?;
        add(&V4, 13, Permit, vec![Match::Interface(Box::new(tunnel))])?;
        // Windows asks every network card's DNS server at once; only the
        // tunnel's may be asked. 853 is DNS over TLS.
        for port in [53, 853] {
            for protocol in [UDP, TCP] {
                add(&all, 12, Block, vec![Match::Protocol(protocol), Match::RemotePort(port)])?;
            }
        }
        // Keeping the real network alive: DHCP, and IPv6 neighbour discovery.
        add(&V4, 11, Permit, vec![Match::Protocol(UDP), Match::RemotePort(67)])?;
        add(&V6, 11, Permit, vec![Match::Protocol(UDP), Match::RemotePort(547)])?;
        for net in [v6(0xfe80, 10), v6(0xff02, 16)] {
            add(&V6, 11, Permit, vec![Match::Protocol(ICMPV6), net])?;
        }
        // Printers, the router and other computers in the house.
        let mut local = vec![
            v4([10, 0, 0, 0], 8),
            v4([172, 16, 0, 0], 12),
            v4([192, 168, 0, 0], 16),
            v4([169, 254, 0, 0], 16),
            v4([224, 0, 0, 0], 4),
            v4([255, 255, 255, 255], 32),
        ];
        for net in local.drain(..) {
            add(&V4, 10, Permit, vec![net])?;
        }
        for net in [v6(0xfe80, 10), v6(0xff02, 16)] {
            add(&V6, 10, Permit, vec![net])?;
        }
        add(&all, 0, Block, vec![])
    }
}

impl Drop for Firewall {
    fn drop(&mut self) {
        unsafe { FwpmEngineClose0(self.0) };
    }
}
