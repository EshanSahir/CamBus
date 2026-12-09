use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::{Duration, Instant};

use cambus_proto::{
    compute_sas_pin, decode_control_frame, encode_control_frame, ControlMsg, NodeIdentity,
    NoiseChannel, NoiseHandshake, PairingMsg, SessionMediaKeys,
};
use ring::digest::{Context as Sha256Context, SHA256};
use ring::signature::Ed25519KeyPair;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
#[allow(deprecated)]
use rustls::crypto::ring::default_provider;
use rustls::pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer, ServerName, UnixTime};
use rustls::{ClientConfig, DigitallySignedStruct, ServerConfig, SignatureScheme};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Mutex as TokioMutex;
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tracing::warn;
use zeroize::Zeroize;

use crate::dpapi::{
    AuditEventKind, ConnectionAuditEvent, DpapiStore, TrustStore, TrustedPeer,
};
use crate::{NetError, CONTROL_PORT};

const FRAME_PRE_AUTH_PAIRING: u8 = 0x01;
const FRAME_NOISE_HANDSHAKE: u8 = 0x02;
const FRAME_NOISE_TRANSPORT: u8 = 0x03;

/// Strict upper bound (64 KiB) enforced on control wire frame lengths BEFORE buffer allocation.
pub const MAX_CONTROL_FRAME_BYTES: usize = 64 * 1024;

/// Default timeout for TCP + TLS 1.3 + Noise_IK handshake completion (known peers).
pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);

/// Default timeout for first-time interactive 6-digit SAS pairing confirmation.
pub const DEFAULT_PAIRING_TIMEOUT: Duration = Duration::from_secs(90);

/// Automatic media key rotation thresholds (10 minutes or 2^20 packets).
pub const DEFAULT_KEY_ROTATION_INTERVAL: Duration = Duration::from_secs(600);
pub const DEFAULT_KEY_ROTATION_PACKET_THRESHOLD: u64 = 1 << 20;

const NO_TLS_BINDING: [u8; 32] = [0u8; 32];

fn compute_tls_channel_binding(cert_der: &[u8]) -> [u8; 32] {
    let mut ctx = Sha256Context::new(&SHA256);
    ctx.update(b"cambus-tls-server-end-point-v1:");
    ctx.update(cert_der);
    let digest = ctx.finish();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_ref());
    out
}

#[inline]
fn constant_time_eq_bytes(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= std::hint::black_box(x ^ y);
    }
    std::hint::black_box(diff) == 0
}

pub trait PairingVerifier: Send + Sync {
    fn confirm_sas(&self, peer_name: &str, peer_device_id: &[u8; 16], sas_pin: &str) -> bool;
}

/// Pairing verifier that accepts any SAS PIN.
///
/// **TEST-ONLY:** Production binaries MUST prompt the user to confirm the 6-digit SAS PIN
/// rather than using `AutoAcceptPairing`.
#[derive(Debug, Default, Clone, Copy)]
pub struct AutoAcceptPairing;

impl PairingVerifier for AutoAcceptPairing {
    fn confirm_sas(&self, _peer_name: &str, _peer_device_id: &[u8; 16], _sas_pin: &str) -> bool {
        true
    }
}

/// Pairing verifier that rejects all new pairing requests (only pre-pinned peers allowed).
#[derive(Debug, Default, Clone, Copy)]
pub struct RejectNewPairing;

impl PairingVerifier for RejectNewPairing {
    fn confirm_sas(&self, _peer_name: &str, _peer_device_id: &[u8; 16], _sas_pin: &str) -> bool {
        false
    }
}

#[derive(Debug, Clone)]
pub struct RateLimiterConfig {
    pub max_strikes: u32,
    pub base_backoff: Duration,
    pub max_backoff: Duration,
    pub lockout_duration: Duration,
    pub stale_entry_ttl: Duration,
}

impl Default for RateLimiterConfig {
    fn default() -> Self {
        Self {
            max_strikes: 5,
            base_backoff: Duration::from_millis(500),
            max_backoff: Duration::from_secs(16),
            lockout_duration: Duration::from_secs(60),
            stale_entry_ttl: Duration::from_secs(300),
        }
    }
}

#[derive(Debug, Clone)]
struct IpAttemptState {
    failures: u32,
    last_failure: Instant,
    next_allowed_at: Instant,
    locked_until: Option<Instant>,
}

/// Per-IP brute-force & flood limiter enforcing exponential backoff and 5-strike temporary lockout
/// on failed `Noise_IK` / SAS pairing attempts.
#[derive(Debug)]
pub struct PairingRateLimiter {
    config: RateLimiterConfig,
    entries: HashMap<IpAddr, IpAttemptState>,
}

impl Default for PairingRateLimiter {
    fn default() -> Self {
        Self::new(RateLimiterConfig::default())
    }
}

impl PairingRateLimiter {
    pub fn new(config: RateLimiterConfig) -> Self {
        Self {
            config,
            entries: HashMap::new(),
        }
    }

    pub fn config(&self) -> &RateLimiterConfig {
        &self.config
    }

    /// Checks whether `ip` is currently permitted to attempt a handshake/pairing.
    pub fn check_allowed(&mut self, ip: IpAddr) -> Result<(), NetError> {
        let now = Instant::now();
        self.prune_if_needed(now);

        if let Some(state) = self.entries.get(&ip).cloned() {
            if let Some(locked_until) = state.locked_until {
                if now < locked_until {
                    let rem = locked_until.duration_since(now);
                    return Err(NetError::RateLimited {
                        ip,
                        retry_after_ms: rem.as_millis().max(1) as u64,
                        reason: format!(
                            "temporary lockout after {} failed auth/pairing strikes",
                            state.failures
                        ),
                    });
                }
                // Lockout expired: reset entry cleanly.
                self.entries.remove(&ip);
                return Ok(());
            }

            if now < state.next_allowed_at {
                let rem = state.next_allowed_at.duration_since(now);
                return Err(NetError::RateLimited {
                    ip,
                    retry_after_ms: rem.as_millis().max(1) as u64,
                    reason: format!("exponential backoff (strike {})", state.failures),
                });
            }
        }
        Ok(())
    }

    /// Records a failed `Noise_IK`, SAS, or malformed handshake attempt for `ip`.
    pub fn record_failure(&mut self, ip: IpAddr) -> u32 {
        let now = Instant::now();
        self.prune_if_needed(now);

        let entry = self.entries.entry(ip).or_insert_with(|| IpAttemptState {
            failures: 0,
            last_failure: now,
            next_allowed_at: now,
            locked_until: None,
        });

        entry.failures = entry.failures.saturating_add(1);
        entry.last_failure = now;

        if entry.failures >= self.config.max_strikes.max(1) {
            entry.locked_until = Some(now + self.config.lockout_duration);
            entry.next_allowed_at = now + self.config.lockout_duration;
        } else {
            let shift = (entry.failures - 1).min(10);
            let mult = 1u32 << shift;
            let backoff = self
                .config
                .base_backoff
                .saturating_mul(mult)
                .min(self.config.max_backoff);
            entry.next_allowed_at = now + backoff;
        }

        entry.failures
    }

    pub fn record_success(&mut self, ip: IpAddr) {
        self.entries.remove(&ip);
    }

    pub fn failure_count(&self, ip: IpAddr) -> u32 {
        self.entries.get(&ip).map(|s| s.failures).unwrap_or(0)
    }

    pub fn is_locked_out(&self, ip: IpAddr) -> bool {
        let now = Instant::now();
        self.entries
            .get(&ip)
            .and_then(|s| s.locked_until)
            .is_some_and(|until| now < until)
    }

    fn prune_if_needed(&mut self, now: Instant) {
        let ttl = self.config.stale_entry_ttl;
        if self.entries.len() > 256 {
            self.entries.retain(|_, s| {
                if let Some(until) = s.locked_until {
                    now < until
                } else {
                    now.duration_since(s.last_failure) < ttl
                }
            });
        }
    }
}

#[derive(Debug, Clone)]
pub struct ControlTransportConfig {
    pub use_tls13: bool,
    pub display_name: String,
}

impl Default for ControlTransportConfig {
    fn default() -> Self {
        Self {
            use_tls13: true,
            display_name: "CamBus-Node".to_string(),
        }
    }
}

/// Generates a self-signed Ed25519 X.509 v3 DER certificate and PKCS#8 v1 private key
/// bound to `identity.ed25519_signing` for TLS 1.3 outer transport encryption.
pub fn generate_ephemeral_ed25519_cert_der(
    identity: &NodeIdentity,
) -> Result<(CertificateDer<'static>, PrivateKeyDer<'static>), NetError> {
    let mut seed = identity.ed25519_signing.to_bytes();
    let pub_bytes = identity.ed25519_public();

    // PKCS#8 v1 PrivateKeyInfo for Ed25519 (OID 1.3.101.112)
    let mut pkcs8 = Vec::with_capacity(48);
    pkcs8.extend_from_slice(&[
        0x30, 0x2e, // SEQUENCE (46)
        0x02, 0x01, 0x00, // INTEGER 0
        0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, // AlgId Ed25519
        0x04, 0x22, 0x04, 0x20, // OCTET STRING { OCTET STRING(32) }
    ]);
    pkcs8.extend_from_slice(&seed);

    let key_pair_res = Ed25519KeyPair::from_seed_and_public_key(&seed, &pub_bytes);
    seed.zeroize();
    let key_pair = key_pair_res
        .map_err(|e| {
            pkcs8.zeroize();
            NetError::Tls(format!("Ed25519KeyPair init failed: {e}"))
        })?;

    // Minimal X.509 v3 TBSCertificate
    let alg_ed25519: &[u8] = &[0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70];
    let mut serial = [0u8; 8];
    serial.copy_from_slice(&identity.device_id[..8]);
    serial[0] &= 0x7f;
    if serial.iter().all(|&b| b == 0) {
        serial[7] = 1;
    }

    let cn_name = der_seq(&[
        &der_set(&[&der_seq(&[
            &[0x06, 0x03, 0x55, 0x04, 0x03], // OID 2.5.4.3 (CN)
            &der_utf8("CamBus"),
        ])]),
    ]);
    let validity = der_seq(&[
        &der_generalized_time(b"20240101000000Z"),
        &der_generalized_time(b"20491231235959Z"),
    ]);
    let mut spki_pub = Vec::with_capacity(33);
    spki_pub.push(0x00); // unused bits = 0
    spki_pub.extend_from_slice(&pub_bytes);
    let spki = der_seq(&[alg_ed25519, &der_tlv(0x03, &spki_pub)]);

    let version_v3 = der_tlv(0xa0, &[0x02, 0x01, 0x02]);
    let serial_der = der_tlv(0x02, &serial);

    let tbs = der_seq(&[
        &version_v3,
        &serial_der,
        alg_ed25519,
        &cn_name,
        &validity,
        &cn_name,
        &spki,
    ]);

    let sig = key_pair.sign(&tbs);
    let mut sig_bits = Vec::with_capacity(1 + sig.as_ref().len());
    sig_bits.push(0x00);
    sig_bits.extend_from_slice(sig.as_ref());
    let cert_der = der_seq(&[&tbs, alg_ed25519, &der_tlv(0x03, &sig_bits)]);

    Ok((
        CertificateDer::from(cert_der),
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(pkcs8)),
    ))
}

fn der_len(len: usize) -> Vec<u8> {
    if len < 0x80 {
        vec![len as u8]
    } else if len <= 0xff {
        vec![0x81, len as u8]
    } else {
        vec![0x82, (len >> 8) as u8, len as u8]
    }
}

fn der_tlv(tag: u8, body: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(4 + body.len());
    out.push(tag);
    out.extend_from_slice(&der_len(body.len()));
    out.extend_from_slice(body);
    out
}

fn der_seq(items: &[&[u8]]) -> Vec<u8> {
    let body: Vec<u8> = items.iter().flat_map(|s| s.iter().copied()).collect();
    der_tlv(0x30, &body)
}

fn der_set(items: &[&[u8]]) -> Vec<u8> {
    let body: Vec<u8> = items.iter().flat_map(|s| s.iter().copied()).collect();
    der_tlv(0x31, &body)
}

fn der_utf8(s: &str) -> Vec<u8> {
    der_tlv(0x0c, s.as_bytes())
}

fn der_generalized_time(ts: &[u8]) -> Vec<u8> {
    der_tlv(0x18, ts)
}

/// TLS 1.3 verifier that checks the TLS CertificateVerify signature cryptographically
/// while delegating peer trust and MITM prevention to inner `Noise_IK` + 6-digit SAS + DPAPI pinning.
#[derive(Debug)]
struct CamBusTlsCertVerifier;

impl ServerCertVerifier for CamBusTlsCertVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        if end_entity.as_ref().is_empty() {
            return Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::BadEncoding,
            ));
        }
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &CertificateDer<'_>,
        _dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        Err(rustls::Error::PeerIncompatible(
            rustls::PeerIncompatible::Tls12NotOffered,
        ))
    }

    #[allow(deprecated)]
    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &default_provider().signature_verification_algorithms,
        )
    }

    #[allow(deprecated)]
    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

trait AsyncStream: AsyncRead + AsyncWrite + Unpin + Send {}
impl<T: AsyncRead + AsyncWrite + Unpin + Send> AsyncStream for T {}

type BoxedRead = Box<dyn AsyncRead + Unpin + Send>;
type BoxedWrite = Box<dyn AsyncWrite + Unpin + Send>;

pub struct ControlSender {
    writer: TokioMutex<BoxedWrite>,
    noise: Arc<StdMutex<NoiseChannel>>,
    remote_addr: SocketAddr,
}

pub struct ControlReceiver {
    reader: TokioMutex<BoxedRead>,
    noise: Arc<StdMutex<NoiseChannel>>,
    remote_addr: SocketAddr,
    default_read_timeout: Option<Duration>,
}

impl ControlSender {
    pub async fn send(&self, msg: &ControlMsg) -> Result<(), NetError> {
        let mut plain = encode_control_frame(msg)?;
        if plain.len() > MAX_CONTROL_FRAME_BYTES - 32 {
            plain.zeroize();
            return Err(NetError::FrameTooLarge {
                len: plain.len(),
                max: MAX_CONTROL_FRAME_BYTES,
            });
        }
        let ciphertext_res = {
            let mut guard = self
                .noise
                .lock()
                .map_err(|_| NetError::InvalidState("noise mutex poisoned".into()))?;
            guard.encrypt(&plain)
        };
        plain.zeroize();
        let ciphertext = ciphertext_res?;
        let mut writer = self.writer.lock().await;
        write_wire_frame(&mut *writer, FRAME_NOISE_TRANSPORT, &ciphertext)
            .await
            .map_err(|e| classify_stream_error(e, "ControlSender::send", self.remote_addr))
    }
}

impl ControlReceiver {
    pub async fn recv(&self) -> Result<ControlMsg, NetError> {
        if let Some(timeout) = self.default_read_timeout {
            self.recv_timeout(timeout).await
        } else {
            self.recv_unbounded().await
        }
    }

    pub async fn recv_timeout(&self, timeout: Duration) -> Result<ControlMsg, NetError> {
        tokio::time::timeout(timeout, self.recv_unbounded())
            .await
            .map_err(|_| NetError::Timeout(format!("control read timed out after {timeout:?}")))?
    }

    async fn recv_unbounded(&self) -> Result<ControlMsg, NetError> {
        let mut reader = self.reader.lock().await;
        let (kind, ciphertext) = read_wire_frame(&mut *reader)
            .await
            .map_err(|e| classify_stream_error(e, "ControlReceiver::recv", self.remote_addr))?;
        if kind != FRAME_NOISE_TRANSPORT {
            return Err(NetError::InvalidState(format!(
                "expected NoiseTransport frame (0x03), got 0x{kind:02x}"
            )));
        }
        let mut plain = {
            let mut guard = self
                .noise
                .lock()
                .map_err(|_| NetError::InvalidState("noise mutex poisoned".into()))?;
            guard.decrypt(&ciphertext)?
        };
        let decoded = decode_control_frame(&plain);
        let plain_len = plain.len();
        plain.zeroize();
        let (msg, consumed) = decoded?;
        if consumed != plain_len {
            return Err(NetError::InvalidState(
                "trailing bytes inside decrypted ControlMsg".into(),
            ));
        }
        Ok(msg)
    }
}

/// Authenticated `TCP_NODELAY` + TLS 1.3 + `Noise_IK` control channel session.
pub struct ControlSession {
    sender: ControlSender,
    receiver: ControlReceiver,
    peer: TrustedPeer,
    media_keys: SessionMediaKeys,
    handshake_hash: [u8; 32],
    tls_channel_binding: Option<[u8; 32]>,
    was_fresh_pairing: bool,
    sas_pin: String,
    remote_addr: SocketAddr,
    last_key_rotation: Instant,
    packets_under_current_key: u64,
}

impl ControlSession {
    pub fn peer(&self) -> &TrustedPeer {
        &self.peer
    }

    pub fn media_keys(&self) -> &SessionMediaKeys {
        &self.media_keys
    }

    pub fn tls_channel_binding(&self) -> Option<[u8; 32]> {
        self.tls_channel_binding
    }

    pub fn record_media_packets(&mut self, count: u64) {
        self.packets_under_current_key = self.packets_under_current_key.saturating_add(count);
    }

    pub fn should_rotate_media_keys(&self) -> bool {
        self.last_key_rotation.elapsed() >= DEFAULT_KEY_ROTATION_INTERVAL
            || self.packets_under_current_key >= DEFAULT_KEY_ROTATION_PACKET_THRESHOLD
    }

    pub fn maybe_rotate_media_keys(&mut self) -> Option<SessionMediaKeys> {
        if self.should_rotate_media_keys() {
            Some(self.rotate_media_keys().clone())
        } else {
            None
        }
    }

    pub fn rotate_media_keys(&mut self) -> &SessionMediaKeys {
        self.media_keys = self.media_keys.rotate();
        self.last_key_rotation = Instant::now();
        self.packets_under_current_key = 0;
        &self.media_keys
    }

    pub fn handshake_hash(&self) -> &[u8; 32] {
        &self.handshake_hash
    }

    pub fn was_fresh_pairing(&self) -> bool {
        self.was_fresh_pairing
    }

    pub fn sas_pin(&self) -> &str {
        &self.sas_pin
    }

    pub fn remote_addr(&self) -> SocketAddr {
        self.remote_addr
    }

    pub fn audit_metadata(&self) -> ConnectionAuditEvent {
        let kind = if self.was_fresh_pairing {
            AuditEventKind::Paired
        } else {
            AuditEventKind::ConnectedTrusted
        };
        let mut evt = ConnectionAuditEvent::new(kind, "TLS 1.3 + Noise_IK session established");
        evt.peer_device_id_hex = Some(self.peer.device_id_hex());
        evt.peer_display_name = Some(self.peer.display_name.clone());
        evt.peer_ed25519_fingerprint = Some(self.peer.ed25519_fingerprint());
        evt.remote_addr = Some(self.remote_addr.to_string());
        evt.was_fresh_pairing = self.was_fresh_pairing;
        evt
    }

    pub async fn send(&self, msg: &ControlMsg) -> Result<(), NetError> {
        self.sender.send(msg).await
    }

    pub async fn recv(&self) -> Result<ControlMsg, NetError> {
        self.receiver.recv().await
    }

    pub async fn recv_timeout(&self, timeout: Duration) -> Result<ControlMsg, NetError> {
        self.receiver.recv_timeout(timeout).await
    }

    pub fn split(self) -> (ControlSender, ControlReceiver) {
        (self.sender, self.receiver)
    }
}

/// TCP:47771 control listener implementing `TCP_NODELAY`, TLS 1.3, `Noise_IK`,
/// 6-digit SAS pairing, handshake timeouts, 64 KiB OOM frame bounds, and per-IP brute-force protection.
pub struct ControlListener {
    listener: TcpListener,
    identity: NodeIdentity,
    config: ControlTransportConfig,
    tls_acceptor: Option<TlsAcceptor>,
    tls_channel_binding: Option<[u8; 32]>,
    rate_limiter: Arc<StdMutex<PairingRateLimiter>>,
    handshake_timeout: Duration,
    read_timeout: Option<Duration>,
}

impl ControlListener {
    pub async fn bind(
        bind_addr: SocketAddr,
        identity: NodeIdentity,
        config: ControlTransportConfig,
    ) -> Result<Self, NetError> {
        let listener = TcpListener::bind(bind_addr).await.map_err(|e| {
            NetError::classify_io_error(e, "ControlListener::bind", Some(bind_addr))
        })?;
        let (tls_acceptor, tls_channel_binding) = if config.use_tls13 {
            let (acc, binding) = build_tls_acceptor(&identity)?;
            (Some(acc), Some(binding))
        } else {
            (None, None)
        };
        Ok(Self {
            listener,
            identity,
            config,
            tls_acceptor,
            tls_channel_binding,
            rate_limiter: Arc::new(StdMutex::new(PairingRateLimiter::default())),
            handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
            read_timeout: None,
        })
    }

    /// Binds `bind_addr`, falling back cleanly to an ephemeral port (`0`) if `WSAEADDRINUSE` occurs.
    pub async fn bind_with_fallback(
        bind_addr: SocketAddr,
        identity: NodeIdentity,
        config: ControlTransportConfig,
    ) -> Result<Self, NetError> {
        match Self::bind(bind_addr, identity.clone(), config.clone()).await {
            Ok(l) => Ok(l),
            Err(err) if err.is_port_in_use() && bind_addr.port() != 0 => {
                warn!(
                    "Control TCP port {} in use on {}; falling back to ephemeral port",
                    bind_addr.port(),
                    bind_addr.ip()
                );
                Self::bind(SocketAddr::new(bind_addr.ip(), 0), identity, config).await
            }
            Err(err) => Err(err),
        }
    }

    pub async fn bind_default(
        identity: NodeIdentity,
        config: ControlTransportConfig,
    ) -> Result<Self, NetError> {
        let addr = SocketAddr::from(([0, 0, 0, 0], CONTROL_PORT));
        Self::bind(addr, identity, config).await
    }

    pub fn with_handshake_timeout(mut self, timeout: Duration) -> Self {
        self.handshake_timeout = timeout;
        self
    }

    pub fn with_rate_limiter_config(mut self, cfg: RateLimiterConfig) -> Self {
        self.rate_limiter = Arc::new(StdMutex::new(PairingRateLimiter::new(cfg)));
        self
    }

    pub fn with_read_timeout(mut self, timeout: Option<Duration>) -> Self {
        self.read_timeout = timeout;
        self
    }

    pub fn rate_limiter(&self) -> Arc<StdMutex<PairingRateLimiter>> {
        Arc::clone(&self.rate_limiter)
    }

    pub fn local_addr(&self) -> Result<SocketAddr, NetError> {
        Ok(self.listener.local_addr()?)
    }

    pub fn config(&self) -> &ControlTransportConfig {
        &self.config
    }

    /// Accepts an incoming TCP:47771 connection, sets `TCP_NODELAY`, enforces per-IP brute-force
    /// limits and `handshake_timeout`, performs TLS 1.3 + `Noise_IK` authentication (or first-time
    /// 6-digit SAS pairing), and pins newly paired peers via DPAPI.
    pub async fn accept(
        &self,
        dpapi_store: Option<&DpapiStore>,
        trust_store: &mut TrustStore,
        pairing_verifier: &dyn PairingVerifier,
    ) -> Result<ControlSession, NetError> {
        let (tcp_stream, remote_addr) = self
            .listener
            .accept()
            .await
            .map_err(|e| NetError::classify_io_error(e, "ControlListener::accept", None))?;
        let peer_ip = remote_addr.ip();

        // Check per-IP rate limit / 5-strike lockout BEFORE spending CPU/TLS on attacker.
        {
            let mut limiter = self
                .rate_limiter
                .lock()
                .map_err(|_| NetError::InvalidState("rate limiter mutex poisoned".into()))?;
            limiter.check_allowed(peer_ip)?;
        }

        let pre_auth_timeout = if self.handshake_timeout < DEFAULT_HANDSHAKE_TIMEOUT {
            self.handshake_timeout
        } else {
            DEFAULT_PAIRING_TIMEOUT
        };

        let handshake_res = self
            .accept_handshake_timed(
                tcp_stream,
                remote_addr,
                dpapi_store,
                trust_store,
                pairing_verifier,
                self.handshake_timeout,
                pre_auth_timeout,
            )
            .await;

        match handshake_res {
            Ok(session) => {
                if let Ok(mut limiter) = self.rate_limiter.lock() {
                    limiter.record_success(peer_ip);
                }
                Ok(session)
            }
            Err(err) => {
                if is_auth_or_malformed_failure(&err) {
                    if let Ok(mut limiter) = self.rate_limiter.lock() {
                        limiter.record_failure(peer_ip);
                    }
                }
                Err(err)
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn accept_handshake_timed(
        &self,
        tcp_stream: TcpStream,
        remote_addr: SocketAddr,
        dpapi_store: Option<&DpapiStore>,
        trust_store: &mut TrustStore,
        pairing_verifier: &dyn PairingVerifier,
        handshake_timeout: Duration,
        pairing_timeout: Duration,
    ) -> Result<ControlSession, NetError> {
        let (mut stream, first_kind, first_payload) = tokio::time::timeout(handshake_timeout, async {
            tcp_stream.set_nodelay(true)?;
            let mut stream: Box<dyn AsyncStream> = if let Some(acceptor) = &self.tls_acceptor {
                let tls_stream = acceptor
                    .accept(tcp_stream)
                    .await
                    .map_err(|e| NetError::Tls(e.to_string()))?;
                Box::new(tls_stream)
            } else {
                Box::new(tcp_stream)
            };
            let (first_kind, first_payload) = read_wire_frame(&mut stream).await?;
            Ok::<_, NetError>((stream, first_kind, first_payload))
        })
        .await
        .map_err(|_| {
            NetError::Timeout(format!(
                "control handshake from {remote_addr} timed out after {handshake_timeout:?}"
            ))
        })??;

        let active_timeout = if first_kind == FRAME_PRE_AUTH_PAIRING {
            pairing_timeout
        } else {
            handshake_timeout
        };

        tokio::time::timeout(
            active_timeout,
            self.finish_accept_handshake(
                stream,
                first_kind,
                first_payload,
                remote_addr,
                dpapi_store,
                trust_store,
                pairing_verifier,
            ),
        )
        .await
        .map_err(|_| {
            NetError::Timeout(format!(
                "control handshake from {remote_addr} timed out after {active_timeout:?}"
            ))
        })?
    }

    #[allow(clippy::too_many_arguments)]
    async fn finish_accept_handshake(
        &self,
        mut stream: Box<dyn AsyncStream>,
        first_kind: u8,
        first_payload: Vec<u8>,
        remote_addr: SocketAddr,
        dpapi_store: Option<&DpapiStore>,
        trust_store: &mut TrustStore,
        pairing_verifier: &dyn PairingVerifier,
    ) -> Result<ControlSession, NetError> {
        let expected_binding = self.tls_channel_binding.unwrap_or(NO_TLS_BINDING);
        match first_kind {
            FRAME_NOISE_HANDSHAKE => {
                let mut hs = NoiseHandshake::new_responder(&self.identity.x25519_secret)?;
                let mut tmp = vec![0u8; 512];
                let n = hs.read_message(&first_payload, &mut tmp)?;
                let binding_ok = n == 32
                    && constant_time_eq_bytes(&tmp[..32], &expected_binding);
                tmp.zeroize();
                if !binding_ok {
                    return Err(NetError::ChannelBindingMismatch(
                        "TLS 1.3 channel binding mismatch on Noise_IK msg1".into(),
                    ));
                }

                let remote_x25519 = hs.remote_static_pub().ok_or_else(|| {
                    NetError::UntrustedPeer("Noise_IK missing initiator static key".into())
                })?;

                let trusted = trust_store
                    .find_by_x25519(&remote_x25519)
                    .cloned()
                    .ok_or_else(|| {
                        NetError::UntrustedPeer(
                            "unpaired peer attempted direct Noise_IK without SAS pairing".into(),
                        )
                    })?;

                let mut out = vec![0u8; 256];
                let out_len = hs.write_message(&expected_binding, &mut out)?;
                write_wire_frame(&mut stream, FRAME_NOISE_HANDSHAKE, &out[..out_len]).await?;
                out.zeroize();

                let (noise, media_keys, hh) = hs.into_transport()?;
                let sas_pin = compute_sas_pin(&hh);
                Ok(build_session(
                    stream,
                    noise,
                    trusted,
                    media_keys,
                    hh,
                    self.tls_channel_binding,
                    false,
                    sas_pin,
                    remote_addr,
                    self.read_timeout,
                ))
            }
            FRAME_PRE_AUTH_PAIRING => {
                let (msg, _) = decode_control_frame(&first_payload)?;
                let (peer_device_id, raw_peer_name, peer_ed, peer_x25519) = match msg {
                    ControlMsg::Pairing(PairingMsg::Request {
                        device_id,
                        display_name,
                        ed25519_pub,
                        x25519_pub,
                    }) => (device_id, display_name, ed25519_pub, x25519_pub),
                    other => {
                        return Err(NetError::PairingRejected(format!(
                            "expected PairingMsg::Request, got {other:?}"
                        )));
                    }
                };
                let peer_name = sanitize_peer_display_name(&raw_peer_name);

                let challenge = ControlMsg::Pairing(PairingMsg::Challenge {
                    sas_pin: String::new(),
                    ed25519_pub: self.identity.ed25519_public(),
                    x25519_pub: self.identity.x25519_public,
                });
                let challenge_bytes = encode_control_frame(&challenge)?;
                write_wire_frame(&mut stream, FRAME_PRE_AUTH_PAIRING, &challenge_bytes).await?;

                let mut hs = NoiseHandshake::new_responder(&self.identity.x25519_secret)?;
                let (kind1, mut m1) = read_wire_frame(&mut stream).await?;
                if kind1 != FRAME_NOISE_HANDSHAKE {
                    m1.zeroize();
                    return Err(NetError::PairingRejected(
                        "expected Noise_IK message 1 during pairing".into(),
                    ));
                }
                let mut tmp = vec![0u8; 512];
                let n = hs.read_message(&m1, &mut tmp)?;
                m1.zeroize();
                let binding_ok = n == 32
                    && constant_time_eq_bytes(&tmp[..32], &expected_binding);
                tmp.zeroize();
                if !binding_ok {
                    return Err(NetError::ChannelBindingMismatch(
                        "TLS 1.3 channel binding mismatch during pairing".into(),
                    ));
                }
                if hs.remote_static_pub() != Some(peer_x25519) {
                    return Err(NetError::PairingRejected(
                        "Noise_IK static key mismatch against PairingMsg::Request".into(),
                    ));
                }

                let mut m2 = vec![0u8; 256];
                let m2_len = hs.write_message(&expected_binding, &mut m2)?;
                write_wire_frame(&mut stream, FRAME_NOISE_HANDSHAKE, &m2[..m2_len]).await?;
                m2.zeroize();

                let (mut noise, media_keys, hh) = hs.into_transport()?;
                let expected_sas = compute_sas_pin(&hh);

                let (kind_confirm, ct_confirm) = read_wire_frame(&mut stream).await?;
                if kind_confirm != FRAME_NOISE_TRANSPORT {
                    return Err(NetError::PairingRejected(
                        "expected encrypted PairingMsg::Confirm".into(),
                    ));
                }
                let mut pt_confirm = noise.decrypt(&ct_confirm)?;
                let confirm_res = decode_control_frame(&pt_confirm);
                pt_confirm.zeroize();
                let (confirm_msg, _) = confirm_res?;
                match confirm_msg {
                    ControlMsg::Pairing(PairingMsg::Confirm { sas_pin })
                        if sas_pin == expected_sas => {}
                    ControlMsg::Pairing(PairingMsg::Rejected { reason }) => {
                        return Err(NetError::PairingRejected(reason));
                    }
                    _ => {
                        let rej = encode_control_frame(&ControlMsg::Pairing(
                            PairingMsg::Rejected {
                                reason: "SAS PIN mismatch".into(),
                            },
                        ))?;
                        let ct = noise.encrypt(&rej)?;
                        let _ = write_wire_frame(&mut stream, FRAME_NOISE_TRANSPORT, &ct).await;
                        return Err(NetError::PairingRejected("SAS PIN mismatch".into()));
                    }
                }

                if !pairing_verifier.confirm_sas(&peer_name, &peer_device_id, &expected_sas) {
                    let rej = encode_control_frame(&ControlMsg::Pairing(PairingMsg::Rejected {
                        reason: "rejected by local user".into(),
                    }))?;
                    let ct = noise.encrypt(&rej)?;
                    let _ = write_wire_frame(&mut stream, FRAME_NOISE_TRANSPORT, &ct).await;
                    return Err(NetError::PairingRejected("rejected by local user".into()));
                }

                let acc = encode_control_frame(&ControlMsg::Pairing(PairingMsg::Accepted))?;
                let ct_acc = noise.encrypt(&acc)?;
                write_wire_frame(&mut stream, FRAME_NOISE_TRANSPORT, &ct_acc).await?;

                let peer = TrustedPeer::new(peer_device_id, peer_name, peer_ed, peer_x25519);
                trust_store.upsert(peer.clone());
                if let Some(store) = dpapi_store {
                    store.save_trust_store(trust_store)?;
                }

                Ok(build_session(
                    stream,
                    noise,
                    peer,
                    media_keys,
                    hh,
                    self.tls_channel_binding,
                    true,
                    expected_sas,
                    remote_addr,
                    self.read_timeout,
                ))
            }
            other => Err(NetError::InvalidState(format!(
                "unexpected initial control frame type: 0x{other:02x}"
            ))),
        }
    }
}

/// Connects to a peer on TCP:47771 with `TCP_NODELAY`, wraps in TLS 1.3, and authenticates
/// via `Noise_IK` (or performs first-time 6-digit SAS pairing) within `DEFAULT_HANDSHAKE_TIMEOUT`.
pub async fn connect_control(
    remote_addr: SocketAddr,
    identity: &NodeIdentity,
    config: &ControlTransportConfig,
    known_peer: Option<&TrustedPeer>,
    dpapi_store: Option<&DpapiStore>,
    trust_store: Option<&mut TrustStore>,
    pairing_verifier: &dyn PairingVerifier,
) -> Result<ControlSession, NetError> {
    let timeout = if known_peer.is_some() {
        DEFAULT_HANDSHAKE_TIMEOUT
    } else {
        DEFAULT_PAIRING_TIMEOUT
    };
    connect_control_with_timeout(
        remote_addr,
        identity,
        config,
        known_peer,
        dpapi_store,
        trust_store,
        pairing_verifier,
        timeout,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
pub async fn connect_control_with_timeout(
    remote_addr: SocketAddr,
    identity: &NodeIdentity,
    config: &ControlTransportConfig,
    known_peer: Option<&TrustedPeer>,
    dpapi_store: Option<&DpapiStore>,
    trust_store: Option<&mut TrustStore>,
    pairing_verifier: &dyn PairingVerifier,
    handshake_timeout: Duration,
) -> Result<ControlSession, NetError> {
    tokio::time::timeout(
        handshake_timeout,
        connect_control_inner(
            remote_addr,
            identity,
            config,
            known_peer,
            dpapi_store,
            trust_store,
            pairing_verifier,
        ),
    )
    .await
    .map_err(|_| {
        NetError::Timeout(format!(
            "connect_control to {remote_addr} timed out after {handshake_timeout:?}"
        ))
    })?
}

async fn connect_control_inner(
    remote_addr: SocketAddr,
    identity: &NodeIdentity,
    config: &ControlTransportConfig,
    known_peer: Option<&TrustedPeer>,
    dpapi_store: Option<&DpapiStore>,
    trust_store: Option<&mut TrustStore>,
    pairing_verifier: &dyn PairingVerifier,
) -> Result<ControlSession, NetError> {
    let tcp_stream = TcpStream::connect(remote_addr)
        .await
        .map_err(|e| NetError::classify_io_error(e, "connect_control", Some(remote_addr)))?;
    tcp_stream.set_nodelay(true)?;

    let (mut stream, tls_channel_binding): (Box<dyn AsyncStream>, Option<[u8; 32]>) =
        if config.use_tls13 {
            let connector = build_tls_connector()?;
            let server_name = ServerName::try_from("cambus.local".to_string())
                .map_err(|e| NetError::Tls(e.to_string()))?;
            let tls_stream = connector
                .connect(server_name, tcp_stream)
                .await
                .map_err(|e| NetError::Tls(e.to_string()))?;
            let peer_cert = tls_stream
                .get_ref()
                .1
                .peer_certificates()
                .and_then(|certs| certs.first())
                .ok_or_else(|| NetError::Tls("server presented no TLS 1.3 certificate".into()))?;
            let binding = compute_tls_channel_binding(peer_cert.as_ref());
            (Box::new(tls_stream), Some(binding))
        } else {
            (Box::new(tcp_stream), None)
        };
    let expected_binding = tls_channel_binding.unwrap_or(NO_TLS_BINDING);

    if let Some(peer) = known_peer {
        let mut hs =
            NoiseHandshake::new_initiator(&identity.x25519_secret, &peer.x25519_pub)?;
        let mut m1 = vec![0u8; 256];
        let m1_len = hs.write_message(&expected_binding, &mut m1)?;
        write_wire_frame(&mut stream, FRAME_NOISE_HANDSHAKE, &m1[..m1_len]).await?;
        m1.zeroize();

        let (kind, mut m2) = read_wire_frame(&mut stream).await?;
        if kind != FRAME_NOISE_HANDSHAKE {
            m2.zeroize();
            return Err(NetError::UntrustedPeer(
                "expected Noise_IK response from peer".into(),
            ));
        }
        let mut tmp = vec![0u8; 256];
        let n = hs.read_message(&m2, &mut tmp)?;
        m2.zeroize();
        let binding_ok = n == 32 && constant_time_eq_bytes(&tmp[..32], &expected_binding);
        tmp.zeroize();
        if !binding_ok {
            return Err(NetError::ChannelBindingMismatch(
                "TLS 1.3 channel binding mismatch on Noise_IK msg2".into(),
            ));
        }
        let (noise, media_keys, hh) = hs.into_transport()?;
        let sas_pin = compute_sas_pin(&hh);
        return Ok(build_session(
            stream,
            noise,
            peer.clone(),
            media_keys,
            hh,
            tls_channel_binding,
            false,
            sas_pin,
            remote_addr,
            None,
        ));
    }

    // First-time 6-digit SAS pairing ceremony.
    let req = ControlMsg::Pairing(PairingMsg::Request {
        device_id: identity.device_id,
        display_name: config.display_name.clone(),
        ed25519_pub: identity.ed25519_public(),
        x25519_pub: identity.x25519_public,
    });
    let req_bytes = encode_control_frame(&req)?;
    write_wire_frame(&mut stream, FRAME_PRE_AUTH_PAIRING, &req_bytes).await?;

    let (kind_ch, ch_bytes) = read_wire_frame(&mut stream).await?;
    if kind_ch != FRAME_PRE_AUTH_PAIRING {
        return Err(NetError::PairingRejected(
            "expected PairingMsg::Challenge".into(),
        ));
    }
    let (ch_msg, _) = decode_control_frame(&ch_bytes)?;
    let (peer_ed, peer_x25519) = match ch_msg {
        ControlMsg::Pairing(PairingMsg::Challenge {
            ed25519_pub,
            x25519_pub,
            ..
        }) => (ed25519_pub, x25519_pub),
        ControlMsg::Pairing(PairingMsg::Rejected { reason }) => {
            return Err(NetError::PairingRejected(reason));
        }
        other => {
            return Err(NetError::PairingRejected(format!(
                "expected PairingMsg::Challenge, got {other:?}"
            )));
        }
    };

    let mut hs = NoiseHandshake::new_initiator(&identity.x25519_secret, &peer_x25519)?;
    let mut m1 = vec![0u8; 256];
    let m1_len = hs.write_message(&expected_binding, &mut m1)?;
    write_wire_frame(&mut stream, FRAME_NOISE_HANDSHAKE, &m1[..m1_len]).await?;
    m1.zeroize();

    let (kind2, mut m2) = read_wire_frame(&mut stream).await?;
    if kind2 != FRAME_NOISE_HANDSHAKE {
        m2.zeroize();
        return Err(NetError::PairingRejected(
            "expected Noise_IK response during pairing".into(),
        ));
    }
    let mut tmp = vec![0u8; 256];
    let n = hs.read_message(&m2, &mut tmp)?;
    m2.zeroize();
    let binding_ok = n == 32 && constant_time_eq_bytes(&tmp[..32], &expected_binding);
    tmp.zeroize();
    if !binding_ok {
        return Err(NetError::ChannelBindingMismatch(
            "TLS 1.3 channel binding mismatch during pairing".into(),
        ));
    }

    let (mut noise, media_keys, hh) = hs.into_transport()?;
    let sas_pin = compute_sas_pin(&hh);
    let temp_peer_id = [0u8; 16];

    if !pairing_verifier.confirm_sas(&remote_addr.to_string(), &temp_peer_id, &sas_pin) {
        let rej = encode_control_frame(&ControlMsg::Pairing(PairingMsg::Rejected {
            reason: "SAS rejected by initiator".into(),
        }))?;
        let ct = noise.encrypt(&rej)?;
        let _ = write_wire_frame(&mut stream, FRAME_NOISE_TRANSPORT, &ct).await;
        return Err(NetError::PairingRejected("SAS rejected by initiator".into()));
    }

    let mut confirm = encode_control_frame(&ControlMsg::Pairing(PairingMsg::Confirm {
        sas_pin: sas_pin.clone(),
    }))?;
    let ct_confirm = noise.encrypt(&confirm)?;
    confirm.zeroize();
    write_wire_frame(&mut stream, FRAME_NOISE_TRANSPORT, &ct_confirm).await?;

    let (kind_acc, ct_acc) = read_wire_frame(&mut stream).await?;
    if kind_acc != FRAME_NOISE_TRANSPORT {
        return Err(NetError::PairingRejected(
            "expected encrypted PairingMsg::Accepted".into(),
        ));
    }
    let mut pt_acc = noise.decrypt(&ct_acc)?;
    let acc_res = decode_control_frame(&pt_acc);
    pt_acc.zeroize();
    let (acc_msg, _) = acc_res?;
    match acc_msg {
        ControlMsg::Pairing(PairingMsg::Accepted) => {}
        ControlMsg::Pairing(PairingMsg::Rejected { reason }) => {
            return Err(NetError::PairingRejected(reason));
        }
        other => {
            return Err(NetError::PairingRejected(format!(
                "unexpected pairing response: {other:?}"
            )));
        }
    }

    let mut derived_device_id = [0u8; 16];
    derived_device_id.copy_from_slice(&peer_ed[..16]);
    let peer = TrustedPeer::new(
        derived_device_id,
        format!("Peer-{}", remote_addr.ip()),
        peer_ed,
        peer_x25519,
    );

    if let Some(store) = trust_store {
        store.upsert(peer.clone());
        if let Some(dpapi) = dpapi_store {
            dpapi.save_trust_store(store)?;
        }
    } else if let Some(dpapi) = dpapi_store {
        dpapi.pin_peer(peer.clone())?;
    }

    Ok(build_session(
        stream,
        noise,
        peer,
        media_keys,
        hh,
        tls_channel_binding,
        true,
        sas_pin,
        remote_addr,
        None,
    ))
}

#[allow(clippy::too_many_arguments)]
fn build_session(
    stream: Box<dyn AsyncStream>,
    noise: NoiseChannel,
    peer: TrustedPeer,
    media_keys: SessionMediaKeys,
    handshake_hash: [u8; 32],
    tls_channel_binding: Option<[u8; 32]>,
    was_fresh_pairing: bool,
    sas_pin: String,
    remote_addr: SocketAddr,
    default_read_timeout: Option<Duration>,
) -> ControlSession {
    let (rh, wh) = tokio::io::split(stream);
    let shared_noise = Arc::new(StdMutex::new(noise));
    ControlSession {
        sender: ControlSender {
            writer: TokioMutex::new(Box::new(wh)),
            noise: Arc::clone(&shared_noise),
            remote_addr,
        },
        receiver: ControlReceiver {
            reader: TokioMutex::new(Box::new(rh)),
            noise: shared_noise,
            remote_addr,
            default_read_timeout,
        },
        peer,
        media_keys,
        handshake_hash,
        tls_channel_binding,
        was_fresh_pairing,
        sas_pin,
        remote_addr,
        last_key_rotation: Instant::now(),
        packets_under_current_key: 0,
    }
}

fn sanitize_peer_display_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .filter(|c| !c.is_control() && *c != '\x1b')
        .take(64)
        .collect();
    if cleaned.trim().is_empty() {
        "CamBus-Peer".to_string()
    } else {
        cleaned
    }
}

fn is_auth_or_malformed_failure(err: &NetError) -> bool {
    matches!(
        err,
        NetError::PairingRejected(_)
            | NetError::UntrustedPeer(_)
            | NetError::ChannelBindingMismatch(_)
            | NetError::Proto(_)
            | NetError::Tls(_)
            | NetError::FrameTooLarge { .. }
            | NetError::InvalidState(_)
    )
}

fn classify_stream_error(err: NetError, context: &'static str, remote_addr: SocketAddr) -> NetError {
    match err {
        NetError::Io(io_err) => NetError::classify_io_error(io_err, context, Some(remote_addr)),
        other => other,
    }
}

#[allow(deprecated)]
fn build_tls_acceptor(identity: &NodeIdentity) -> Result<(TlsAcceptor, [u8; 32]), NetError> {
    let (cert, key) = generate_ephemeral_ed25519_cert_der(identity)?;
    let binding = compute_tls_channel_binding(cert.as_ref());
    let cfg = ServerConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| NetError::Tls(e.to_string()))?
        .with_no_client_auth()
        .with_single_cert(vec![cert], key)
        .map_err(|e| NetError::Tls(e.to_string()))?;
    Ok((TlsAcceptor::from(Arc::new(cfg)), binding))
}

#[allow(deprecated)]
fn build_tls_connector() -> Result<TlsConnector, NetError> {
    let cfg = ClientConfig::builder_with_provider(Arc::new(default_provider()))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| NetError::Tls(e.to_string()))?
        .dangerous()
        .with_custom_certificate_verifier(Arc::new(CamBusTlsCertVerifier))
        .with_no_client_auth();
    Ok(TlsConnector::from(Arc::new(cfg)))
}

async fn write_wire_frame<W: AsyncWrite + Unpin>(
    writer: &mut W,
    kind: u8,
    payload: &[u8],
) -> Result<(), NetError> {
    if payload.len() > MAX_CONTROL_FRAME_BYTES {
        return Err(NetError::FrameTooLarge {
            len: payload.len(),
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }
    let len = payload.len() as u32;
    let mut header = [0u8; 5];
    header[0] = kind;
    header[1..5].copy_from_slice(&len.to_be_bytes());
    writer.write_all(&header).await?;
    writer.write_all(payload).await?;
    writer.flush().await?;
    Ok(())
}

/// Reads a control frame header `[kind:1][len:4 BE]` and validates `len <= MAX_CONTROL_FRAME_BYTES`
/// (64 KiB) strictly BEFORE allocating `payload` to prevent OOM DoS.
async fn read_wire_frame<R: AsyncRead + Unpin>(reader: &mut R) -> Result<(u8, Vec<u8>), NetError> {
    let mut header = [0u8; 5];
    reader.read_exact(&mut header).await?;
    let kind = header[0];
    let len = u32::from_be_bytes([header[1], header[2], header[3], header[4]]) as usize;
    if len > MAX_CONTROL_FRAME_BYTES {
        return Err(NetError::FrameTooLarge {
            len,
            max: MAX_CONTROL_FRAME_BYTES,
        });
    }
    let mut payload = vec![0u8; len];
    reader.read_exact(&mut payload).await?;
    Ok((kind, payload))
}
