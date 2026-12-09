use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::os::windows::io::AsRawSocket;

use socket2::{Domain, Protocol, SockAddr, Socket, Type};
use tracing::{debug, warn};
use windows::Win32::Foundation::HANDLE;
use windows::Win32::NetworkManagement::QoS::{
    QOSAddSocketToFlow, QOSCloseHandle, QOSCreateHandle, QOSRemoveSocketFromFlow,
    QOSTrafficTypeAudioVideo, QOS_NON_ADAPTIVE_FLOW, QOS_VERSION,
};
use windows::Win32::Networking::WinSock::{
    setsockopt, WSAIoctl, AF_INET, AF_INET6, IN6_ADDR, IN6_ADDR_0, IN_ADDR, IN_ADDR_0, IPPROTO_IP,
    IPPROTO_IPV6, IPV6_TCLASS, IP_TOS, SIO_UDP_CONNRESET, SOCKADDR, SOCKADDR_IN, SOCKADDR_IN6,
    SOCKADDR_IN6_0, SOCKADDR_STORAGE, SOCKET,
};

use crate::{NetError, MEDIA_DSCP_AC_VI};

/// Returns the IPv4 `IP_TOS` / IPv6 `IPV6_TCLASS` byte corresponding to DSCP 34 (`AF41`, `AC_VI`).
#[inline]
pub const fn dscp34_tos_value() -> i32 {
    (MEDIA_DSCP_AC_VI as i32) << 2
}

/// Disables `WSAECONNRESET` (10054) ICMP Port-Unreachable poisoning on Windows UDP sockets.
pub fn disable_udp_connreset(raw_socket: SOCKET) -> bool {
    let enable: u32 = 0; // FALSE
    let mut bytes_returned: u32 = 0;
    let ret = unsafe {
        WSAIoctl(
            raw_socket,
            SIO_UDP_CONNRESET,
            Some((&enable as *const u32).cast()),
            std::mem::size_of::<u32>() as u32,
            None,
            0,
            &mut bytes_returned,
            None,
            None,
        )
    };
    ret == 0
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QosStatus {
    pub qwave_handle_created: bool,
    pub qwave_flow_active: bool,
    pub flow_id: u32,
    pub dscp_sockopt_applied: bool,
    pub note: String,
}

/// RAII guard for Windows qWave (`QOSCreateHandle` + `QOSAddSocketToFlow`).
pub struct QosFlowGuard {
    qos_handle: HANDLE,
    socket: SOCKET,
    flow_id: Option<u32>,
    status: QosStatus,
}

unsafe impl Send for QosFlowGuard {}
unsafe impl Sync for QosFlowGuard {}

impl QosFlowGuard {
    pub fn status(&self) -> &QosStatus {
        &self.status
    }

    pub fn flow_id(&self) -> Option<u32> {
        self.flow_id
    }

    /// Attaches a flow for `peer_addr` on an already-bound socket.
    pub fn attach_peer(&mut self, peer_addr: SocketAddr) -> &QosStatus {
        if self.qos_handle.is_invalid() {
            return &self.status;
        }
        if let Some(prev_flow) = self.flow_id.take() {
            unsafe {
                let _ = QOSRemoveSocketFromFlow(self.qos_handle, self.socket, prev_flow, 0);
            }
        }

        let (storage, _len) = socket_addr_to_storage(peer_addr);
        let mut flow_id = 0u32;
        let ok = unsafe {
            QOSAddSocketToFlow(
                self.qos_handle,
                self.socket,
                Some((&storage as *const SOCKADDR_STORAGE).cast::<SOCKADDR>()),
                QOSTrafficTypeAudioVideo,
                QOS_NON_ADAPTIVE_FLOW,
                &mut flow_id,
            )
        };

        if ok.as_bool() {
            self.flow_id = Some(flow_id);
            self.status.qwave_flow_active = true;
            self.status.flow_id = flow_id;
            self.status.note = format!(
                "qWave QOSTrafficTypeAudioVideo active (flow_id={flow_id}, peer={peer_addr})"
            );
            debug!("{}", self.status.note);
        } else {
            let err = windows::core::Error::from_win32();
            self.status.qwave_flow_active = false;
            self.status.flow_id = 0;
            self.status.note = format!(
                "QOSAddSocketToFlow failed ({err}); IP_TOS/IPV6_TCLASS DSCP=34 fallback active={}",
                self.status.dscp_sockopt_applied
            );
            warn!("{}", self.status.note);
        }
        &self.status
    }
}

impl Drop for QosFlowGuard {
    fn drop(&mut self) {
        if !self.qos_handle.is_invalid() {
            if let Some(flow_id) = self.flow_id.take() {
                unsafe {
                    let _ = QOSRemoveSocketFromFlow(self.qos_handle, self.socket, flow_id, 0);
                }
            }
            unsafe {
                let _ = QOSCloseHandle(self.qos_handle);
            }
        }
    }
}

/// A bound UDP:47772 media socket paired with its Windows qWave `QosFlowGuard`.
///
/// Field declaration order ensures `qos_guard` is dropped before `socket` so
/// `QOSRemoveSocketFromFlow` runs while the underlying `SOCKET` handle is still valid.
pub struct BoundMediaSocket {
    qos_guard: QosFlowGuard,
    socket: StdUdpSocket,
    bound_addr: SocketAddr,
}

impl BoundMediaSocket {
    pub fn bind(bind_addr: SocketAddr, peer_addr: Option<SocketAddr>) -> Result<Self, NetError> {
        bind_media_udp_with_qwave(bind_addr, peer_addr)
    }

    /// Attempts to bind `bind_addr`, falling back to an ephemeral port (`0`) if `WSAEADDRINUSE` occurs.
    pub fn bind_with_fallback(
        bind_addr: SocketAddr,
        peer_addr: Option<SocketAddr>,
    ) -> Result<Self, NetError> {
        match Self::bind(bind_addr, peer_addr) {
            Ok(sock) => Ok(sock),
            Err(err) if err.is_port_in_use() && bind_addr.port() != 0 => {
                warn!("Media UDP port {} in use on {}; falling back to ephemeral port", bind_addr.port(), bind_addr.ip());
                let ephemeral = SocketAddr::new(bind_addr.ip(), 0);
                Self::bind(ephemeral, peer_addr)
            }
            Err(err) => Err(err),
        }
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        self.socket
            .local_addr()
            .map_err(|e| NetError::classify_io_error(e, "BoundMediaSocket::local_addr", Some(self.bound_addr)))
    }

    pub fn bound_addr(&self) -> SocketAddr {
        self.bound_addr
    }

    pub fn qos_status(&self) -> &QosStatus {
        self.qos_guard.status()
    }

    pub fn attach_peer_qos(&mut self, peer_addr: SocketAddr) -> &QosStatus {
        self.qos_guard.attach_peer(peer_addr)
    }

    pub fn std_socket(&self) -> &StdUdpSocket {
        &self.socket
    }

    pub fn into_tokio_socket(self) -> Result<(tokio::net::UdpSocket, QosFlowGuard), NetError> {
        self.socket.set_nonblocking(true)?;
        let tokio_sock = tokio::net::UdpSocket::from_std(self.socket)?;
        Ok((tokio_sock, self.qos_guard))
    }
}

/// Creates, configures, and **binds** a UDP socket FIRST, then initializes Windows qWave
/// (`QOSCreateHandle` + `QOSAddSocketToFlow(..., QOSTrafficTypeAudioVideo)`).
///
/// Binding strictly before `QOSAddSocketToFlow` prevents `ERROR_NOT_FOUND` on Windows 10.
pub fn bind_media_udp_with_qwave(
    bind_addr: SocketAddr,
    peer_addr: Option<SocketAddr>,
) -> Result<BoundMediaSocket, NetError> {
    let domain = if bind_addr.is_ipv4() {
        Domain::IPV4
    } else {
        Domain::IPV6
    };

    let sock2 = Socket::new(domain, Type::DGRAM, Some(Protocol::UDP))?;
    // Do NOT set SO_REUSEADDR on fixed media port bind so WSAEADDRINUSE conflicts are detected cleanly
    // when another instance already owns the port, unless ephemeral (port 0) is requested.
    if bind_addr.port() == 0 {
        sock2.set_reuse_address(true)?;
    }
    let _ = sock2.set_recv_buffer_size(4 * 1024 * 1024);
    let _ = sock2.set_send_buffer_size(4 * 1024 * 1024);

    // Step 1: Bind strictly BEFORE calling QOSAddSocketToFlow.
    sock2
        .bind(&SockAddr::from(bind_addr))
        .map_err(|e| NetError::classify_io_error(e, "BoundMediaSocket::bind", Some(bind_addr)))?;
    let std_udp: StdUdpSocket = sock2.into();
    let actual_local = std_udp.local_addr()?;

    let raw_socket = SOCKET(std_udp.as_raw_socket() as usize);
    let _ = disable_udp_connreset(raw_socket);

    // Step 2: Best-effort DSCP 34 (AF41 -> WMM AC_VI) socket option alongside qWave.
    let dscp_sockopt_applied = apply_dscp34_sockopt(raw_socket, actual_local.is_ipv4());

    // Step 3: QOSCreateHandle after bind().
    let version = QOS_VERSION {
        MajorVersion: 1,
        MinorVersion: 0,
    };
    let mut qos_handle = HANDLE::default();
    let handle_ok = unsafe { QOSCreateHandle(&version, &mut qos_handle) };

    let (qwave_handle_created, initial_note) = if handle_ok.as_bool() && !qos_handle.is_invalid() {
        (
            true,
            "qWave handle created post-bind; awaiting peer flow attachment".to_string(),
        )
    } else {
        let err = windows::core::Error::from_win32();
        warn!("QOSCreateHandle failed ({err}); continuing with DSCP sockopt fallback");
        (
            false,
            format!("QOSCreateHandle unavailable ({err}); DSCP sockopt={dscp_sockopt_applied}"),
        )
    };

    let mut qos_guard = QosFlowGuard {
        qos_handle,
        socket: raw_socket,
        flow_id: None,
        status: QosStatus {
            qwave_handle_created,
            qwave_flow_active: false,
            flow_id: 0,
            dscp_sockopt_applied,
            note: initial_note,
        },
    };

    // Step 4: Attach flow immediately if peer address is known.
    if qwave_handle_created {
        if let Some(peer) = peer_addr {
            qos_guard.attach_peer(peer);
        }
    }

    Ok(BoundMediaSocket {
        qos_guard,
        socket: std_udp,
        bound_addr: actual_local,
    })
}

fn apply_dscp34_sockopt(raw_socket: SOCKET, is_ipv4: bool) -> bool {
    let tos = dscp34_tos_value();
    let (level, optname) = if is_ipv4 {
        (IPPROTO_IP.0, IP_TOS)
    } else {
        (IPPROTO_IPV6.0, IPV6_TCLASS)
    };
    let ret = unsafe {
        setsockopt(
            raw_socket,
            level,
            optname,
            Some(std::slice::from_raw_parts(
                (&tos as *const i32).cast::<u8>(),
                std::mem::size_of::<i32>(),
            )),
        )
    };
    ret == 0
}

fn socket_addr_to_storage(addr: SocketAddr) -> (SOCKADDR_STORAGE, usize) {
    let mut storage = SOCKADDR_STORAGE::default();
    match addr {
        SocketAddr::V4(v4) => {
            let sin = SOCKADDR_IN {
                sin_family: AF_INET,
                sin_port: v4.port().to_be(),
                sin_addr: IN_ADDR {
                    S_un: IN_ADDR_0 {
                        S_addr: u32::from_ne_bytes(v4.ip().octets()),
                    },
                },
                sin_zero: [0; 8],
            };
            unsafe {
                std::ptr::write(
                    (&mut storage as *mut SOCKADDR_STORAGE).cast::<SOCKADDR_IN>(),
                    sin,
                );
            }
            (storage, std::mem::size_of::<SOCKADDR_IN>())
        }
        SocketAddr::V6(v6) => {
            let sin6 = SOCKADDR_IN6 {
                sin6_family: AF_INET6,
                sin6_port: v6.port().to_be(),
                sin6_flowinfo: v6.flowinfo(),
                sin6_addr: IN6_ADDR {
                    u: IN6_ADDR_0 {
                        Byte: v6.ip().octets(),
                    },
                },
                Anonymous: SOCKADDR_IN6_0 {
                    sin6_scope_id: v6.scope_id(),
                },
            };
            unsafe {
                std::ptr::write(
                    (&mut storage as *mut SOCKADDR_STORAGE).cast::<SOCKADDR_IN6>(),
                    sin6,
                );
            }
            (storage, std::mem::size_of::<SOCKADDR_IN6>())
        }
    }
}
