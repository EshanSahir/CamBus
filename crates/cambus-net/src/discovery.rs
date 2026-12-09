use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::os::windows::io::AsRawSocket;
use std::time::{SystemTime, UNIX_EPOCH};

use cambus_proto::{DiscoveryBeacon, NodeIdentity, NodeRole, DISCOVERY_MAGIC};
use serde::{Deserialize, Serialize};
use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tokio::net::UdpSocket;
use tracing::{debug, warn};
use windows::Win32::Networking::WinSock::SOCKET;

use crate::dpapi::TrustStore;
use crate::media_socket::disable_udp_connreset;
use crate::{NetError, DISCOVERY_PORT, MULTICAST_V4};

pub const MAX_BEACON_SKEW_SECS: u64 = 30;
pub const MAX_BEACON_DISPLAY_NAME_BYTES: usize = 64;
pub const DISCOVERY_ENVELOPE_MAGIC: [u8; 4] = *b"CBSE";

#[derive(Debug, Clone)]
pub struct DiscoveredPeer {
    pub beacon: DiscoveryBeacon,
    pub source_addr: SocketAddr,
    pub verified_trusted: bool,
    pub sent_at_unix_secs: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DiscoveryWirePacket {
    pub magic: [u8; 4],
    pub sent_at_unix_secs: u64,
    pub beacon: DiscoveryBeacon,
    #[serde(default)]
    pub envelope_sig: Vec<u8>,
}

impl DiscoveryWirePacket {
    pub fn signable_bytes(&self) -> Vec<u8> {
        let inner = self.beacon.signable_bytes();
        let mut out = Vec::with_capacity(12 + inner.len());
        out.extend_from_slice(&self.magic);
        out.extend_from_slice(&self.sent_at_unix_secs.to_be_bytes());
        out.extend_from_slice(&inner);
        out
    }
}

/// Checks that `sent_at_unix_secs` is within `MAX_BEACON_SKEW_SECS` (30s) of `now_unix_secs`.
#[inline]
pub fn validate_beacon_timestamp(sent_at_unix_secs: u64, now_unix_secs: u64) -> bool {
    sent_at_unix_secs.abs_diff(now_unix_secs) <= MAX_BEACON_SKEW_SECS
}

/// Validates that a beacon's `display_name` is non-empty, <= 64 bytes, valid UTF-8,
/// and free of ASCII/Unicode control characters and ANSI escape sequences.
pub fn validate_beacon_display_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= MAX_BEACON_DISPLAY_NAME_BYTES
        && !name.trim().is_empty()
        && !name.chars().any(|c| c.is_control() || c == '\x1b')
}

fn current_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Builds and signs a lightweight UDP:47770 discovery beacon.
pub fn build_signed_beacon(
    identity: &NodeIdentity,
    display_name: impl Into<String>,
    control_port: u16,
    media_port: u16,
    role: NodeRole,
) -> DiscoveryBeacon {
    let ed_pub = identity.ed25519_public();
    let mut ed25519_pub_prefix = [0u8; 8];
    ed25519_pub_prefix.copy_from_slice(&ed_pub[..8]);

    let raw_name = display_name.into();
    let clean_name: String = raw_name
        .chars()
        .filter(|c| !c.is_control() && *c != '\x1b')
        .take(MAX_BEACON_DISPLAY_NAME_BYTES)
        .collect();
    let final_name = if clean_name.trim().is_empty() {
        "CamBus-Node".to_string()
    } else {
        clean_name
    };

    let mut beacon = DiscoveryBeacon {
        magic: DISCOVERY_MAGIC,
        device_id: identity.device_id,
        display_name: final_name,
        ed25519_pub_prefix,
        x25519_pub: identity.x25519_public,
        control_port,
        media_port,
        role,
        signature: Vec::new(),
    };
    let sig = identity.sign(&beacon.signable_bytes());
    beacon.signature = sig.to_vec();
    beacon
}

/// Verifies a received beacon's Ed25519 signature against a known 32-byte public key.
pub fn verify_beacon_for_peer(beacon: &DiscoveryBeacon, ed25519_pub: &[u8; 32]) -> bool {
    if beacon.magic != DISCOVERY_MAGIC {
        return false;
    }
    if !validate_beacon_display_name(&beacon.display_name) {
        return false;
    }
    if ed25519_pub[..8] != beacon.ed25519_pub_prefix[..] {
        return false;
    }
    let Ok(sig): Result<[u8; 64], _> = beacon.signature.as_slice().try_into() else {
        return false;
    };
    NodeIdentity::verify(ed25519_pub, &beacon.signable_bytes(), &sig)
}

/// UDP:47770 discovery beacon broadcaster and listener with 30s replay-window protection.
pub struct DiscoveryService {
    socket: UdpSocket,
    local_port: u16,
    signing_identity: Option<NodeIdentity>,
}

impl DiscoveryService {
    pub fn bind(port: u16) -> Result<Self, NetError> {
        let sock2 = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
        sock2.set_reuse_address(true)?;
        sock2.set_broadcast(true)?;
        sock2.set_nonblocking(true)?;

        let bind_addr = SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, port);
        sock2.bind(&SockAddr::from(bind_addr)).map_err(|e| {
            NetError::classify_io_error(e, "DiscoveryService::bind", Some(SocketAddr::V4(bind_addr)))
        })?;

        let std_sock: std::net::UdpSocket = sock2.into();
        let _ = disable_udp_connreset(SOCKET(std_sock.as_raw_socket() as usize));
        let actual_port = std_sock.local_addr()?.port();
        let socket = UdpSocket::from_std(std_sock)?;

        // Best-effort multicast join on 239.255.47.70 so LAN routers/APs pass discovery cleanly.
        if let Err(err) = socket.join_multicast_v4(MULTICAST_V4, Ipv4Addr::UNSPECIFIED) {
            debug!("join_multicast_v4({MULTICAST_V4}) skipped: {err}");
        }

        Ok(Self {
            socket,
            local_port: actual_port,
            signing_identity: None,
        })
    }

    /// Binds `port`, falling back cleanly to an ephemeral port (`0`) if `WSAEADDRINUSE` occurs.
    pub fn bind_with_fallback(port: u16) -> Result<Self, NetError> {
        match Self::bind(port) {
            Ok(svc) => Ok(svc),
            Err(err) if err.is_port_in_use() && port != 0 => {
                warn!("Discovery port {port} in use; falling back to ephemeral port");
                Self::bind(0)
            }
            Err(err) => Err(err),
        }
    }

    pub fn with_signing_identity(mut self, identity: NodeIdentity) -> Self {
        self.signing_identity = Some(identity);
        self
    }

    pub fn bind_default() -> Result<Self, NetError> {
        Self::bind(DISCOVERY_PORT)
    }

    pub fn local_port(&self) -> u16 {
        self.local_port
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.socket.local_addr()?)
    }

    /// Broadcasts and multicasts a signed `DiscoveryBeacon` inside a timestamped
    /// `DiscoveryWirePacket` (`<= 30s` freshness window) to `target_port` and `extra_targets`.
    pub async fn send_beacon(
        &self,
        beacon: &DiscoveryBeacon,
        target_port: u16,
        extra_targets: &[SocketAddr],
    ) -> Result<usize, NetError> {
        let mut pkt = DiscoveryWirePacket {
            magic: DISCOVERY_ENVELOPE_MAGIC,
            sent_at_unix_secs: current_unix_secs(),
            beacon: beacon.clone(),
            envelope_sig: Vec::new(),
        };
        if let Some(ref id) = self.signing_identity {
            pkt.envelope_sig = id.sign(&pkt.signable_bytes()).to_vec();
        }
        let payload =
            serde_json::to_vec(&pkt).map_err(|e| NetError::Serialization(e.to_string()))?;

        let mut sent_count = 0usize;
        let broadcast_target = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), target_port);
        if self.socket.send_to(&payload, broadcast_target).await.is_ok() {
            sent_count += 1;
        }

        let multicast_target = SocketAddr::new(IpAddr::V4(MULTICAST_V4), target_port);
        if self.socket.send_to(&payload, multicast_target).await.is_ok() {
            sent_count += 1;
        }

        for addr in extra_targets {
            if self.socket.send_to(&payload, addr).await.is_ok() {
                sent_count += 1;
            }
        }

        Ok(sent_count)
    }

    /// Sends a pre-built `DiscoveryWirePacket` to `target` (useful for tests).
    pub async fn send_wire_packet(
        &self,
        pkt: &DiscoveryWirePacket,
        target: SocketAddr,
    ) -> Result<usize, NetError> {
        let payload =
            serde_json::to_vec(pkt).map_err(|e| NetError::Serialization(e.to_string()))?;
        Ok(self.socket.send_to(&payload, target).await?)
    }

    /// Receives and parses the next valid `DiscoveryWirePacket`, enforcing:
    /// - `DISCOVERY_ENVELOPE_MAGIC` + `DISCOVERY_MAGIC`
    /// - `<= 30s` timestamp freshness (`validate_beacon_timestamp`)
    /// - strict UTF-8 / control-char / ANSI-escape validation on `display_name`
    /// - Ed25519 signature verification against `TrustStore` when peer is known
    pub async fn recv_beacon(
        &self,
        trust_store: Option<&TrustStore>,
        ignore_device_id: Option<&[u8; 16]>,
    ) -> Result<DiscoveredPeer, NetError> {
        let mut buf = [0u8; 2048];
        loop {
            let (n, src) = match self.socket.recv_from(&mut buf).await {
                Ok(pair) => pair,
                Err(e) if e.raw_os_error() == Some(10054) => {
                    // WSAECONNRESET from prior ICMP unreachable; ignore and keep listening.
                    continue;
                }
                Err(e) => {
                    return Err(NetError::classify_io_error(
                        e,
                        "DiscoveryService::recv_from",
                        None,
                    ));
                }
            };

            let Ok(pkt) = serde_json::from_slice::<DiscoveryWirePacket>(&buf[..n]) else {
                continue;
            };
            if pkt.magic != DISCOVERY_ENVELOPE_MAGIC {
                continue;
            }
            if !validate_beacon_timestamp(pkt.sent_at_unix_secs, current_unix_secs()) {
                debug!(
                    "Rejected stale/future discovery beacon from {src} (ts={})",
                    pkt.sent_at_unix_secs
                );
                continue;
            }

            let beacon = pkt.beacon;
            if beacon.magic != DISCOVERY_MAGIC
                || beacon.signature.len() != 64
                || beacon.control_port == 0
                || !validate_beacon_display_name(&beacon.display_name)
            {
                continue;
            }
            if let Some(ignore_id) = ignore_device_id {
                if &beacon.device_id == ignore_id {
                    continue;
                }
            }

            let verified_trusted = if let Some(store) = trust_store {
                let matched_peer = store
                    .find_by_device_id(&beacon.device_id)
                    .or_else(|| store.find_by_ed25519_prefix(&beacon.ed25519_pub_prefix));
                if let Some(peer) = matched_peer {
                    if !verify_beacon_for_peer(&beacon, &peer.ed25519_pub) {
                        continue;
                    }
                    if !pkt.envelope_sig.is_empty() {
                        let Ok(esig): Result<[u8; 64], _> = pkt.envelope_sig.as_slice().try_into()
                        else {
                            continue;
                        };
                        let env_packet = DiscoveryWirePacket {
                            magic: pkt.magic,
                            sent_at_unix_secs: pkt.sent_at_unix_secs,
                            beacon: beacon.clone(),
                            envelope_sig: Vec::new(),
                        };
                        if !NodeIdentity::verify(
                            &peer.ed25519_pub,
                            &env_packet.signable_bytes(),
                            &esig,
                        ) {
                            continue;
                        }
                    }
                    true
                } else {
                    false
                }
            } else {
                false
            };

            return Ok(DiscoveredPeer {
                beacon,
                source_addr: src,
                verified_trusted,
                sent_at_unix_secs: pkt.sent_at_unix_secs,
            });
        }
    }
}
