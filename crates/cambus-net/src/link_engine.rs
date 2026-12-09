use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::process::Command;

use cambus_proto::FecProfile;
use windows::Win32::Foundation::{ERROR_BUFFER_OVERFLOW, ERROR_SUCCESS, HANDLE, NO_ERROR};
use windows::Win32::NetworkManagement::IpHelper::{
    GetAdaptersAddresses, GAA_FLAG_INCLUDE_GATEWAYS, GAA_FLAG_INCLUDE_PREFIX,
    IF_TYPE_ETHERNET_CSMACD, IF_TYPE_IEEE80211, IP_ADAPTER_ADDRESSES_LH,
};
use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows::Win32::NetworkManagement::WiFi::{
    wlan_interface_state_connected, wlan_intf_opcode_channel_number,
    wlan_intf_opcode_current_connection, WlanCloseHandle, WlanEnumInterfaces, WlanFreeMemory,
    WlanOpenHandle, WlanQueryInterface, WLAN_CONNECTION_ATTRIBUTES, WLAN_INTERFACE_INFO_LIST,
};
use windows::Win32::Networking::WinSock::{AF_INET, AF_INET6, AF_UNSPEC, SOCKADDR_IN, SOCKADDR_IN6};

use crate::discovery::DiscoveredPeer;
use crate::NetError;

/// Tri-Plane transport priority ordered strictly from lowest latency to fallback:
/// 1. DirectGbE (`fe80::` / `169.254.x.x` on Ethernet)
/// 2. LanWifi (existing 5 GHz / LAN without disturbing active internet)
/// 3. WifiDirectP2p (headless WinRT P2P gated by WLAN concurrency check)
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum LinkPlane {
    DirectGbE = 1,
    LanWifi = 2,
    WifiDirectP2p = 3,
}

#[derive(Debug, Clone)]
pub struct AdapterInfo {
    pub friendly_name: String,
    pub description: String,
    pub if_type: u32,
    pub if_index: u32,
    pub ipv6_if_index: u32,
    pub is_up: bool,
    pub transmit_bps: u64,
    pub has_gateway: bool,
    pub ipv4_addrs: Vec<Ipv4Addr>,
    pub ipv6_addrs: Vec<Ipv6Addr>,
}

impl AdapterInfo {
    pub fn is_ethernet(&self) -> bool {
        self.if_type == IF_TYPE_ETHERNET_CSMACD
    }

    pub fn is_wifi(&self) -> bool {
        self.if_type == IF_TYPE_IEEE80211
    }

    /// True if this is an active Ethernet interface with APIPA (`169.254.x.x`) or IPv6 link-local (`fe80::/10`).
    pub fn has_direct_gbe_link_local(&self) -> bool {
        if !self.is_up || !self.is_ethernet() {
            return false;
        }
        let has_apipa = self.ipv4_addrs.iter().any(|ip| is_apipa_v4(*ip));
        let has_ll_v6 = self.ipv6_addrs.iter().any(|ip| is_link_local_v6(*ip));
        has_apipa || has_ll_v6
    }
}

#[inline]
pub fn is_apipa_v4(ip: Ipv4Addr) -> bool {
    let o = ip.octets();
    o[0] == 169 && o[1] == 254
}

#[inline]
pub fn is_link_local_v6(ip: Ipv6Addr) -> bool {
    (ip.segments()[0] & 0xffc0) == 0xfe80
}

#[inline]
pub fn is_direct_gbe_addr(addr: IpAddr) -> bool {
    match addr {
        IpAddr::V4(v4) => is_apipa_v4(v4),
        IpAddr::V6(v6) => is_link_local_v6(v6),
    }
}

/// Enumerates Windows network adapters via `GetAdaptersAddresses`.
pub fn enumerate_adapters() -> Result<Vec<AdapterInfo>, NetError> {
    let flags = GAA_FLAG_INCLUDE_PREFIX | GAA_FLAG_INCLUDE_GATEWAYS;
    let mut buf_len: u32 = 32 * 1024;
    let mut buf: Vec<u8> = vec![0u8; buf_len as usize];

    for _ in 0..4 {
        let ptr = buf.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        let ret = unsafe { GetAdaptersAddresses(AF_UNSPEC.0 as u32, flags, None, Some(ptr), &mut buf_len) };
        if ret == NO_ERROR.0 || ret == ERROR_SUCCESS.0 {
            return Ok(unsafe { parse_adapter_list(ptr) });
        }
        if ret == ERROR_BUFFER_OVERFLOW.0 {
            buf.resize(buf_len as usize, 0);
            continue;
        }
        return Err(NetError::Windows {
            context: "GetAdaptersAddresses",
            source: windows::core::Error::from_win32(),
        });
    }

    Err(NetError::InvalidState(
        "GetAdaptersAddresses exceeded resize retries".into(),
    ))
}

unsafe fn parse_adapter_list(head: *const IP_ADAPTER_ADDRESSES_LH) -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    let mut cur = head;
    while !cur.is_null() {
        let adapter = &*cur;
        let friendly_name = if adapter.FriendlyName.is_null() {
            String::new()
        } else {
            adapter.FriendlyName.to_string().unwrap_or_default()
        };
        let description = if adapter.Description.is_null() {
            String::new()
        } else {
            adapter.Description.to_string().unwrap_or_default()
        };

        let mut ipv4_addrs = Vec::new();
        let mut ipv6_addrs = Vec::new();
        let mut ua = adapter.FirstUnicastAddress;
        while !ua.is_null() {
            let entry = &*ua;
            let sa = entry.Address.lpSockaddr;
            if !sa.is_null() {
                let family = (*sa).sa_family;
                if family == AF_INET {
                    let sin = &*(sa.cast::<SOCKADDR_IN>());
                    ipv4_addrs.push(Ipv4Addr::from(sin.sin_addr.S_un.S_addr.to_ne_bytes()));
                } else if family == AF_INET6 {
                    let sin6 = &*(sa.cast::<SOCKADDR_IN6>());
                    ipv6_addrs.push(Ipv6Addr::from(sin6.sin6_addr.u.Byte));
                }
            }
            ua = entry.Next;
        }

        let if_index = unsafe { adapter.Anonymous1.Anonymous.IfIndex };
        out.push(AdapterInfo {
            friendly_name,
            description,
            if_type: adapter.IfType,
            if_index,
            ipv6_if_index: adapter.Ipv6IfIndex,
            is_up: adapter.OperStatus == IfOperStatusUp,
            transmit_bps: adapter.TransmitLinkSpeed,
            has_gateway: !adapter.FirstGatewayAddress.is_null(),
            ipv4_addrs,
            ipv6_addrs,
        });

        cur = adapter.Next;
    }
    out
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WlanCapabilitiesParsed {
    pub wifi_direct_device: bool,
    pub wifi_direct_go: bool,
    pub wifi_direct_client: bool,
    pub p2p_go_5ghz: bool,
    pub concurrent_channels: u32,
    pub coexistence_maintained: bool,
    pub raw_coexistence: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WlanInterfaceStateParsed {
    pub connected: bool,
    pub ssid: Option<String>,
    pub channel: Option<u32>,
    pub radio_type: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum WfdConcurrencyDecision {
    AllowedConcurrent {
        sta_channel: Option<u32>,
        preferred_p2p_band: &'static str,
        note: String,
    },
    BlockedWouldDropSta {
        reason: String,
    },
}

impl WfdConcurrencyDecision {
    pub fn is_allowed(&self) -> bool {
        matches!(self, Self::AllowedConcurrent { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WlanConcurrencyReport {
    pub capabilities: WlanCapabilitiesParsed,
    pub sta_state: WlanInterfaceStateParsed,
    pub decision: WfdConcurrencyDecision,
}

/// Parses `netsh wlan show wirelesscapabilities` output across Windows 10 locales/drivers.
pub fn parse_netsh_wireless_capabilities(text: &str) -> WlanCapabilitiesParsed {
    let mut caps = WlanCapabilitiesParsed {
        wifi_direct_device: false,
        wifi_direct_go: false,
        wifi_direct_client: false,
        p2p_go_5ghz: false,
        concurrent_channels: 0,
        coexistence_maintained: false,
        raw_coexistence: "Unknown".to_string(),
    };

    for raw_line in text.lines() {
        let Some((k, v)) = raw_line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        let val_lower = val.to_ascii_lowercase();

        if key == "wi-fi direct device" {
            caps.wifi_direct_device = val_lower == "supported";
        } else if key == "wi-fi direct go" {
            caps.wifi_direct_go = val_lower == "supported";
        } else if key == "wi-fi direct client" {
            caps.wifi_direct_client = val_lower == "supported";
        } else if key == "p2p go on 5 ghz" {
            caps.p2p_go_5ghz = val_lower == "supported";
        } else if key == "number of concurrent channels supported" {
            if let Ok(n) = val.parse::<u32>() {
                caps.concurrent_channels = n;
            }
        } else if key == "co-existence support" {
            caps.raw_coexistence = val.to_string();
            if val_lower.contains("maintained") || val_lower == "supported" {
                caps.coexistence_maintained = true;
            }
        }
    }

    caps
}

/// Parses `netsh wlan show interfaces` output for STA connection state, SSID, and channel.
pub fn parse_netsh_wlan_interfaces(text: &str) -> WlanInterfaceStateParsed {
    let mut state = WlanInterfaceStateParsed {
        connected: false,
        ssid: None,
        channel: None,
        radio_type: None,
    };

    for raw_line in text.lines() {
        let Some((k, v)) = raw_line.split_once(':') else {
            continue;
        };
        let key = k.trim().to_ascii_lowercase();
        let val = v.trim();
        if key == "state" && val.eq_ignore_ascii_case("connected") {
            state.connected = true;
        } else if key == "ssid" && !val.is_empty() {
            state.ssid = Some(val.to_string());
        } else if key == "channel" {
            if let Ok(ch) = val.parse::<u32>() {
                state.channel = Some(ch);
            }
        } else if key == "radio type" && !val.is_empty() {
            state.radio_type = Some(val.to_string());
        }
    }

    state
}

/// Evaluates whether enabling WinRT Wi-Fi Direct is safe without dropping active STA internet.
pub fn evaluate_wfd_concurrency(
    caps: &WlanCapabilitiesParsed,
    sta: &WlanInterfaceStateParsed,
) -> WfdConcurrencyDecision {
    if !caps.wifi_direct_device || (!caps.wifi_direct_go && !caps.wifi_direct_client) {
        return WfdConcurrencyDecision::BlockedWouldDropSta {
            reason: "WLAN hardware does not support Wi-Fi Direct Device/GO/Client".into(),
        };
    }

    if !sta.connected {
        let band = if caps.p2p_go_5ghz { "5GHz" } else { "2.4GHz" };
        return WfdConcurrencyDecision::AllowedConcurrent {
            sta_channel: None,
            preferred_p2p_band: band,
            note: "STA Wi-Fi is idle/disconnected; Wi-Fi Direct P2P can operate freely".into(),
        };
    }

    // Active STA connection exists: verify concurrent operation or co-existence support.
    if caps.concurrent_channels >= 1 || caps.coexistence_maintained {
        let band = match sta.channel {
            Some(ch) if ch >= 36 => "5GHz",
            Some(_) => "2.4GHz",
            None if caps.p2p_go_5ghz => "5GHz",
            None => "2.4GHz",
        };
        let note = if caps.concurrent_channels >= 1 {
            format!(
                "Concurrent channels={} with STA channel {:?}; matching P2P band {}",
                caps.concurrent_channels, sta.channel, band
            )
        } else {
            format!(
                "Single-channel co-existence='{}' with STA channel {:?}; matching P2P band {} to avoid MCC stalls",
                caps.raw_coexistence, sta.channel, band
            )
        };
        return WfdConcurrencyDecision::AllowedConcurrent {
            sta_channel: sta.channel,
            preferred_p2p_band: band,
            note,
        };
    }

    WfdConcurrencyDecision::BlockedWouldDropSta {
        reason: format!(
            "Active STA Wi-Fi ({:?}, ch={:?}) with concurrent_channels=0 and coexistence='{}'; enabling P2P risks dropping internet. Offer Direct GbE or USB tether.",
            sta.ssid, sta.channel, caps.raw_coexistence
        ),
    }
}

/// Probes WLAN concurrency using native Win32 `WlanOpenHandle`/`WlanQueryInterface`
/// combined with `netsh wlan show wirelesscapabilities` and `netsh wlan show interfaces`.
pub fn check_wlan_concurrency() -> WlanConcurrencyReport {
    let caps_out = Command::new("netsh")
        .args(["wlan", "show", "wirelesscapabilities"])
        .output();
    let caps_text = caps_out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let caps = parse_netsh_wireless_capabilities(&caps_text);

    let if_out = Command::new("netsh")
        .args(["wlan", "show", "interfaces"])
        .output();
    let if_text = if_out
        .map(|o| String::from_utf8_lossy(&o.stdout).into_owned())
        .unwrap_or_default();
    let mut sta_state = parse_netsh_wlan_interfaces(&if_text);

    // Augment/verify live STA state and channel using native Win32 WlanQueryInterface.
    if let Some((connected, ssid, channel)) = query_wlan_api_state() {
        sta_state.connected = connected;
        if ssid.is_some() {
            sta_state.ssid = ssid;
        }
        if channel.is_some() {
            sta_state.channel = channel;
        }
    }

    let decision = evaluate_wfd_concurrency(&caps, &sta_state);
    WlanConcurrencyReport {
        capabilities: caps,
        sta_state,
        decision,
    }
}

fn query_wlan_api_state() -> Option<(bool, Option<String>, Option<u32>)> {
    unsafe {
        let mut negotiated_version = 0u32;
        let mut client_handle = HANDLE::default();
        if WlanOpenHandle(2, None, &mut negotiated_version, &mut client_handle) != 0 {
            return None;
        }

        let mut list_ptr: *mut WLAN_INTERFACE_INFO_LIST = std::ptr::null_mut();
        if WlanEnumInterfaces(client_handle, None, &mut list_ptr) != 0 || list_ptr.is_null() {
            let _ = WlanCloseHandle(client_handle, None);
            return None;
        }

        let count = (*list_ptr).dwNumberOfItems as usize;
        let infos = std::slice::from_raw_parts((*list_ptr).InterfaceInfo.as_ptr(), count);

        let mut result = None;
        for info in infos {
            if info.isState == wlan_interface_state_connected {
                let mut data_size = 0u32;
                let mut conn_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
                let mut ssid = None;
                if WlanQueryInterface(
                    client_handle,
                    &info.InterfaceGuid,
                    wlan_intf_opcode_current_connection,
                    None,
                    &mut data_size,
                    &mut conn_ptr,
                    None,
                ) == 0
                    && !conn_ptr.is_null()
                {
                    let attrs = &*(conn_ptr.cast::<WLAN_CONNECTION_ATTRIBUTES>());
                    let raw_ssid = &attrs.wlanAssociationAttributes.dot11Ssid;
                    let len = (raw_ssid.uSSIDLength as usize).min(raw_ssid.ucSSID.len());
                    ssid = Some(String::from_utf8_lossy(&raw_ssid.ucSSID[..len]).into_owned());
                    WlanFreeMemory(conn_ptr);
                }

                let mut ch_size = 0u32;
                let mut ch_ptr: *mut core::ffi::c_void = std::ptr::null_mut();
                let mut channel = None;
                if WlanQueryInterface(
                    client_handle,
                    &info.InterfaceGuid,
                    wlan_intf_opcode_channel_number,
                    None,
                    &mut ch_size,
                    &mut ch_ptr,
                    None,
                ) == 0
                    && !ch_ptr.is_null()
                {
                    if ch_size >= 4 {
                        channel = Some(*(ch_ptr.cast::<u32>()));
                    }
                    WlanFreeMemory(ch_ptr);
                }

                result = Some((true, ssid, channel));
                break;
            }
        }

        WlanFreeMemory(list_ptr.cast());
        let _ = WlanCloseHandle(client_handle, None);
        result.or(Some((false, None, None)))
    }
}

#[derive(Debug, Clone)]
pub struct LinkCandidate {
    pub plane: LinkPlane,
    pub control_addr: SocketAddr,
    pub media_addr: SocketAddr,
    pub recommended_fec: FecProfile,
    pub max_bitrate_kbps: u32,
    pub peer_display_name: String,
    pub trusted: bool,
}

#[derive(Debug, Clone)]
pub struct TriPlaneLinkEngine {
    adapters: Vec<AdapterInfo>,
}

impl TriPlaneLinkEngine {
    pub fn probe() -> Result<Self, NetError> {
        let adapters = enumerate_adapters()?;
        Ok(Self { adapters })
    }

    pub fn from_adapters(adapters: Vec<AdapterInfo>) -> Self {
        Self { adapters }
    }

    pub fn adapters(&self) -> &[AdapterInfo] {
        &self.adapters
    }

    pub fn has_direct_gbe_interface(&self) -> bool {
        self.adapters.iter().any(|a| a.has_direct_gbe_link_local())
    }

    /// Classifies and ranks discovered peers across Plane 1 (Direct GbE) -> Plane 2 (LAN/Wi-Fi) -> Plane 3 (Wi-Fi Direct).
    pub fn rank_candidates(&self, peers: &[DiscoveredPeer]) -> Vec<LinkCandidate> {
        let mut candidates: Vec<LinkCandidate> = peers
            .iter()
            .map(|p| {
                let ip = p.source_addr.ip();
                let plane = if is_direct_gbe_addr(ip)
                    || (self.has_direct_gbe_interface() && is_same_apipa_or_linklocal(ip))
                {
                    LinkPlane::DirectGbE
                } else {
                    LinkPlane::LanWifi
                };

                let (recommended_fec, max_bitrate_kbps) = match plane {
                    LinkPlane::DirectGbE => (FecProfile::GbE, 25_000),
                    LinkPlane::LanWifi => (FecProfile::NormalWifi, 10_000),
                    LinkPlane::WifiDirectP2p => (FecProfile::NormalWifi, 12_000),
                };

                LinkCandidate {
                    plane,
                    control_addr: SocketAddr::new(ip, p.beacon.control_port),
                    media_addr: SocketAddr::new(ip, p.beacon.media_port),
                    recommended_fec,
                    max_bitrate_kbps,
                    peer_display_name: p.beacon.display_name.clone(),
                    trusted: p.verified_trusted,
                }
            })
            .collect();

        candidates.sort_by_key(|c| (c.plane, !c.trusted));
        candidates
    }

    /// Returns whether Plane 3 Wi-Fi Direct P2P should be activated when Plane 1 & 2 find no peers.
    pub fn should_activate_wifi_direct(
        &self,
        existing_candidates: &[LinkCandidate],
        allow_sta_disruption: bool,
    ) -> WlanConcurrencyReport {
        let report = check_wlan_concurrency();
        if !existing_candidates.is_empty() {
            return report;
        }
        if allow_sta_disruption && report.capabilities.wifi_direct_device {
            return WlanConcurrencyReport {
                decision: WfdConcurrencyDecision::AllowedConcurrent {
                    sta_channel: report.sta_state.channel,
                    preferred_p2p_band: if report.capabilities.p2p_go_5ghz {
                        "5GHz"
                    } else {
                        "2.4GHz"
                    },
                    note: "User explicitly allowed Wi-Fi Direct override".into(),
                },
                ..report
            };
        }
        report
    }
}

fn is_same_apipa_or_linklocal(ip: IpAddr) -> bool {
    is_direct_gbe_addr(ip)
}
