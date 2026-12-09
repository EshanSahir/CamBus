pub mod control;
pub mod discovery;
pub mod dpapi;
pub mod link_engine;
pub mod media_socket;
pub mod power;
pub mod updater;
pub mod wifi_direct;

use std::io;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use thiserror::Error;

pub use control::{
    connect_control, connect_control_with_timeout, generate_ephemeral_ed25519_cert_der,
    AutoAcceptPairing, ControlListener, ControlReceiver, ControlSender, ControlSession,
    ControlTransportConfig, PairingRateLimiter, PairingVerifier, RateLimiterConfig,
    RejectNewPairing, DEFAULT_HANDSHAKE_TIMEOUT, DEFAULT_KEY_ROTATION_INTERVAL,
    DEFAULT_KEY_ROTATION_PACKET_THRESHOLD, MAX_CONTROL_FRAME_BYTES,
};
pub use discovery::{
    build_signed_beacon, validate_beacon_display_name, validate_beacon_timestamp,
    verify_beacon_for_peer, DiscoveredPeer, DiscoveryService, DiscoveryWirePacket,
    MAX_BEACON_DISPLAY_NAME_BYTES, MAX_BEACON_SKEW_SECS,
};
pub use dpapi::{
    protect_bytes, unprotect_bytes, AuditEventKind, ConnectionAuditEvent, DpapiStore,
    PersistedIdentity, TrustStore, TrustedPeer,
};
pub use link_engine::{
    check_wlan_concurrency, enumerate_adapters, parse_netsh_wireless_capabilities,
    parse_netsh_wlan_interfaces, AdapterInfo, LinkCandidate, LinkPlane, TriPlaneLinkEngine,
    WfdConcurrencyDecision, WlanConcurrencyReport,
};
pub use media_socket::{
    bind_media_udp_with_qwave, disable_udp_connreset, dscp34_tos_value, BoundMediaSocket,
    QosFlowGuard, QosStatus,
};
pub use power::{
    boost_distribution_thread, boost_mmcss_thread, disable_process_power_throttling,
    keep_system_awake, ExecutionGuard, MmcssThreadGuard, ProcessPowerThrottlingGuard,
};
pub use updater::{
    check_for_update, default_updates_dir, download_and_verify_update, is_newer_version,
    launch_silent_installer, parse_checksum_for_file, parse_semver, validate_allowed_https_url,
    verify_sha256_bytes, ReleaseUpdateInfo, SemverTriple, GITHUB_LATEST_RELEASE_URL,
};
pub use wifi_direct::{
    register_headless_custom_pairing, WifiDirectConfig, WifiDirectInboundEvent,
    WifiDirectPublisher,
};

pub const DISCOVERY_PORT: u16 = 47770;
pub const CONTROL_PORT: u16 = 47771;
pub const MEDIA_PORT: u16 = 47772;
pub const MEDIA_DSCP_AC_VI: u8 = 34;

pub const MULTICAST_V4: Ipv4Addr = Ipv4Addr::new(239, 255, 47, 70);
pub const MULTICAST_V6_LINK_LOCAL: Ipv6Addr =
    Ipv6Addr::new(0xff02, 0, 0, 0, 0, 0, 0xcb52, 0x4770);

#[derive(Debug, Error)]
pub enum NetError {
    #[error("I/O error: {0}")]
    Io(#[from] io::Error),

    #[error("port {port} already in use on {addr}: {source}")]
    PortInUse {
        port: u16,
        addr: SocketAddr,
        #[source]
        source: io::Error,
    },

    #[error("network link reset/flap ({context}, os_err={raw_os_error:?}): {source}")]
    LinkReset {
        context: &'static str,
        raw_os_error: Option<i32>,
        #[source]
        source: io::Error,
    },

    #[error("operation timed out: {0}")]
    Timeout(String),

    #[error("rate limited for {ip}; retry after {retry_after_ms} ms ({reason})")]
    RateLimited {
        ip: IpAddr,
        retry_after_ms: u64,
        reason: String,
    },

    #[error("control frame too large ({len} bytes > {max} bytes)")]
    FrameTooLarge { len: usize, max: usize },

    #[error("protocol error: {0}")]
    Proto(#[from] cambus_proto::ProtoError),

    #[error("Windows API error ({context}): {source}")]
    Windows {
        context: &'static str,
        #[source]
        source: windows::core::Error,
    },

    #[error("TLS error: {0}")]
    Tls(String),

    #[error("TLS-to-Noise channel binding mismatch (possible MitM): {0}")]
    ChannelBindingMismatch(String),

    #[error("pairing failed or rejected: {0}")]
    PairingRejected(String),

    #[error("peer not trusted: {0}")]
    UntrustedPeer(String),

    #[error("Wi-Fi Direct blocked to protect active STA internet: {0}")]
    WfdStaConflict(String),

    #[error("serialization error: {0}")]
    Serialization(String),

    #[error("invalid state: {0}")]
    InvalidState(String),
}

impl NetError {
    /// Classifies Winsock/OS I/O errors (`WSAEADDRINUSE`, `WSAENETRESET`, `WSAECONNRESET`, etc.)
    /// into explicit recoverable `NetError` variants.
    pub fn classify_io_error(
        err: io::Error,
        context: &'static str,
        bind_addr: Option<SocketAddr>,
    ) -> Self {
        let raw = err.raw_os_error();
        if err.kind() == io::ErrorKind::AddrInUse || raw == Some(10048) {
            let addr = bind_addr.unwrap_or_else(|| SocketAddr::from(([0, 0, 0, 0], 0)));
            return Self::PortInUse {
                port: addr.port(),
                addr,
                source: err,
            };
        }
        if err.kind() == io::ErrorKind::TimedOut {
            return Self::Timeout(format!("{context}: {err}"));
        }
        if matches!(
            raw,
            Some(10051 | 10052 | 10053 | 10054 | 10065)
        ) || matches!(
            err.kind(),
            io::ErrorKind::ConnectionReset
                | io::ErrorKind::ConnectionAborted
                | io::ErrorKind::NotConnected
        ) {
            return Self::LinkReset {
                context,
                raw_os_error: raw,
                source: err,
            };
        }
        Self::Io(err)
    }

    /// Returns `true` if this error represents a transient link flap / sleep-wake / cable-unplug
    /// that callers should recover from via reconnect backoff.
    pub fn is_transient_link_flap(&self) -> bool {
        match self {
            Self::LinkReset { .. } | Self::Timeout(_) => true,
            Self::Io(err) => matches!(
                err.raw_os_error(),
                Some(10051 | 10052 | 10053 | 10054 | 10065)
            ) || matches!(
                err.kind(),
                io::ErrorKind::ConnectionReset
                    | io::ErrorKind::ConnectionAborted
                    | io::ErrorKind::UnexpectedEof
                    | io::ErrorKind::TimedOut
            ),
            _ => false,
        }
    }

    pub fn is_port_in_use(&self) -> bool {
        match self {
            Self::PortInUse { .. } => true,
            Self::Io(err) => {
                err.kind() == io::ErrorKind::AddrInUse || err.raw_os_error() == Some(10048)
            }
            _ => false,
        }
    }
}
