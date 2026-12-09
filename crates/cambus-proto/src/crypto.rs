use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Mutex;

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use rand::rngs::OsRng;
use rand::RngCore;
use sha2::Sha256;
use snow::{Builder, HandshakeState, TransportState};
use zeroize::{Zeroize, ZeroizeOnDrop};

use crate::{ProtoError, RtmHeader, AEAD_TAG_BYTES, MAX_UDP_PACKET_BYTES, RTM_HEADER_BYTES};

const NOISE_PATTERN: &str = "Noise_IK_25519_ChaChaPoly_SHA256";
const DEFAULT_REPLAY_WINDOW_FRAMES: u32 = 64;
const MAX_TRACKED_REPLAY_FRAMES: usize = 128;
/// Maximum monotonic `frame_id` allowed under a single session key before requiring rotation.
pub const MAX_FRAMES_PER_SESSION_KEY: u32 = 1 << 24;

type HmacSha256 = Hmac<Sha256>;

/// Node cryptographic identity (Ed25519 for beacons/control signatures + X25519 for Noise_IK).
#[derive(Clone)]
pub struct NodeIdentity {
    pub device_id: [u8; 16],
    pub ed25519_signing: SigningKey,
    pub x25519_secret: [u8; 32],
    pub x25519_public: [u8; 32],
}

impl NodeIdentity {
    pub fn generate() -> Self {
        let mut device_id = [0u8; 16];
        OsRng.fill_bytes(&mut device_id);
        let ed25519_signing = SigningKey::generate(&mut OsRng);
        let mut x25519_secret = [0u8; 32];
        OsRng.fill_bytes(&mut x25519_secret);
        let x25519_static = x25519_dalek::StaticSecret::from(x25519_secret);
        let x25519_public = x25519_dalek::PublicKey::from(&x25519_static).to_bytes();

        Self {
            device_id,
            ed25519_signing,
            x25519_secret,
            x25519_public,
        }
    }

    pub fn from_secrets(
        device_id: [u8; 16],
        ed25519_secret: [u8; 32],
        x25519_secret: [u8; 32],
    ) -> Self {
        let ed25519_signing = SigningKey::from_bytes(&ed25519_secret);
        let x25519_static = x25519_dalek::StaticSecret::from(x25519_secret);
        let x25519_public = x25519_dalek::PublicKey::from(&x25519_static).to_bytes();
        Self {
            device_id,
            ed25519_signing,
            x25519_secret,
            x25519_public,
        }
    }

    pub fn ed25519_public(&self) -> [u8; 32] {
        self.ed25519_signing.verifying_key().to_bytes()
    }

    pub fn sign(&self, message: &[u8]) -> [u8; 64] {
        self.ed25519_signing.sign(message).to_bytes()
    }

    pub fn verify(public_key: &[u8; 32], message: &[u8], signature: &[u8; 64]) -> bool {
        let Ok(vk) = VerifyingKey::from_bytes(public_key) else {
            return false;
        };
        let sig = Signature::from_bytes(signature);
        vk.verify(message, &sig).is_ok()
    }
}

impl Drop for NodeIdentity {
    fn drop(&mut self) {
        self.device_id.zeroize();
        self.x25519_secret.zeroize();
        self.x25519_public.zeroize();
    }
}

impl ZeroizeOnDrop for NodeIdentity {}

/// Computes the 6-digit Short Authentication String (SAS) PIN from a shared secret.
pub fn compute_sas_pin(shared_secret: &[u8]) -> String {
    let mut mac = <HmacSha256 as Mac>::new_from_slice(shared_secret)
        .expect("HMAC-SHA256 accepts any key size");
    mac.update(b"CamBus-SAS");
    let tag = mac.finalize().into_bytes();
    let val = u32::from_be_bytes([tag[0], tag[1], tag[2], tag[3]]) % 1_000_000;
    format!("{val:06}")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Direction {
    ClientToServer = 1,
    ServerToClient = 2,
}

#[derive(Clone, Debug, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct SessionMediaKeys {
    pub client_to_server_key: [u8; 32],
    pub server_to_client_key: [u8; 32],
    pub client_to_server_iv: [u8; 12],
    pub server_to_client_iv: [u8; 12],
    pub session_salt: [u8; 4],
    pub key_epoch: u32,
}

impl SessionMediaKeys {
    pub fn derive_from_secret(secret: &[u8], key_epoch: u32) -> Self {
        let salt = key_epoch.to_be_bytes();
        let hk = Hkdf::<Sha256>::new(Some(&salt), secret);

        let mut c2s_key = [0u8; 32];
        let mut s2c_key = [0u8; 32];
        let mut c2s_iv = [0u8; 12];
        let mut s2c_iv = [0u8; 12];
        let mut session_salt = [0u8; 4];

        hk.expand(b"cambus-media-c2s-key", &mut c2s_key)
            .expect("32 bytes is valid HKDF length");
        hk.expand(b"cambus-media-s2c-key", &mut s2c_key)
            .expect("32 bytes is valid HKDF length");
        hk.expand(b"cambus-media-c2s-iv", &mut c2s_iv)
            .expect("12 bytes is valid HKDF length");
        hk.expand(b"cambus-media-s2c-iv", &mut s2c_iv)
            .expect("12 bytes is valid HKDF length");
        hk.expand(b"cambus-media-session-salt", &mut session_salt)
            .expect("4 bytes is valid HKDF length");

        Self {
            client_to_server_key: c2s_key,
            server_to_client_key: s2c_key,
            client_to_server_iv: c2s_iv,
            server_to_client_iv: s2c_iv,
            session_salt,
            key_epoch,
        }
    }

    pub fn with_session_salt(mut self, session_salt: [u8; 4]) -> Self {
        self.session_salt = session_salt;
        self
    }

    pub fn rotate(&self) -> Self {
        let mut material = [0u8; 68];
        material[..32].copy_from_slice(&self.client_to_server_key);
        material[32..64].copy_from_slice(&self.server_to_client_key);
        material[64..68].copy_from_slice(&self.session_salt);
        let next = Self::derive_from_secret(&material, self.key_epoch.wrapping_add(1));
        material.zeroize();
        next
    }
}

/// Noise_IK handshake wrapper (`Noise_IK_25519_ChaChaPoly_SHA256`).
pub struct NoiseHandshake {
    state: Option<HandshakeState>,
}

impl NoiseHandshake {
    pub fn new_initiator(
        local_static_priv: &[u8; 32],
        remote_static_pub: &[u8; 32],
    ) -> Result<Self, ProtoError> {
        let state = Builder::new(
            NOISE_PATTERN
                .parse()
                .map_err(|e| ProtoError::NoiseError(format!("{e:?}")))?,
        )
        .local_private_key(local_static_priv)
        .map_err(|e| ProtoError::NoiseError(e.to_string()))?
        .remote_public_key(remote_static_pub)
        .map_err(|e| ProtoError::NoiseError(e.to_string()))?
        .build_initiator()
        .map_err(|e| ProtoError::NoiseError(e.to_string()))?;

        Ok(Self { state: Some(state) })
    }

    pub fn new_responder(local_static_priv: &[u8; 32]) -> Result<Self, ProtoError> {
        let state = Builder::new(
            NOISE_PATTERN
                .parse()
                .map_err(|e| ProtoError::NoiseError(format!("{e:?}")))?,
        )
        .local_private_key(local_static_priv)
        .map_err(|e| ProtoError::NoiseError(e.to_string()))?
        .build_responder()
        .map_err(|e| ProtoError::NoiseError(e.to_string()))?;

        Ok(Self { state: Some(state) })
    }

    pub fn write_message(&mut self, payload: &[u8], out: &mut [u8]) -> Result<usize, ProtoError> {
        self.state
            .as_mut()
            .ok_or_else(|| ProtoError::NoiseError("handshake already consumed".into()))?
            .write_message(payload, out)
            .map_err(|e| ProtoError::NoiseError(e.to_string()))
    }

    pub fn read_message(&mut self, input: &[u8], out: &mut [u8]) -> Result<usize, ProtoError> {
        self.state
            .as_mut()
            .ok_or_else(|| ProtoError::NoiseError("handshake already consumed".into()))?
            .read_message(input, out)
            .map_err(|e| ProtoError::NoiseError(e.to_string()))
    }

    pub fn is_finished(&self) -> bool {
        self.state
            .as_ref()
            .map(|s| s.is_handshake_finished())
            .unwrap_or(false)
    }

    pub fn remote_static_pub(&self) -> Option<[u8; 32]> {
        self.state
            .as_ref()
            .and_then(|s| s.get_remote_static())
            .and_then(|s| s.try_into().ok())
    }

    pub fn into_transport(mut self) -> Result<(NoiseChannel, SessionMediaKeys, [u8; 32]), ProtoError> {
        let state = self
            .state
            .take()
            .ok_or_else(|| ProtoError::NoiseError("handshake already consumed".into()))?;
        let mut hash = [0u8; 32];
        let hh = state.get_handshake_hash();
        let copy_len = hh.len().min(32);
        hash[..copy_len].copy_from_slice(&hh[..copy_len]);

        let transport = state
            .into_transport_mode()
            .map_err(|e| ProtoError::NoiseError(e.to_string()))?;

        let keys = SessionMediaKeys::derive_from_secret(&hash, 0);
        Ok((NoiseChannel { state: transport }, keys, hash))
    }
}

impl Drop for NoiseHandshake {
    fn drop(&mut self) {
        self.state = None;
    }
}

impl ZeroizeOnDrop for NoiseHandshake {}

/// Authenticated Noise transport channel for TCP:47771 control messages.
pub struct NoiseChannel {
    state: TransportState,
}

impl NoiseChannel {
    pub fn encrypt(&mut self, plaintext: &[u8]) -> Result<Vec<u8>, ProtoError> {
        let mut out = vec![0u8; plaintext.len() + 64];
        let len = self
            .state
            .write_message(plaintext, &mut out)
            .map_err(|e| ProtoError::NoiseError(e.to_string()))?;
        out.truncate(len);
        Ok(out)
    }

    pub fn decrypt(&mut self, ciphertext: &[u8]) -> Result<Vec<u8>, ProtoError> {
        let mut out = vec![0u8; ciphertext.len()];
        let len = self
            .state
            .read_message(ciphertext, &mut out)
            .map_err(|e| ProtoError::NoiseError(e.to_string()))?;
        out.truncate(len);
        Ok(out)
    }
}

#[derive(Default)]
struct TxNonceTracker {
    last_frame_id: Option<u32>,
    seen_slices: HashSet<u16>,
}

/// ChaCha20-Poly1305 AEAD cipher for `CamBus-RTM` UDP media packets.
/// Uses the 28-byte wire header as AAD and derives the 96-bit nonce from
/// `[session_salt(4) | direction(1) | epoch_low(1) | frame_id(4) | slice_idx(2)] ^ base_iv`.
/// Enforces monotonic `frame_id` progression and `max_frame_id` rotation ceiling (`NonceExhausted`).
pub struct MediaCipher {
    cipher: ChaCha20Poly1305,
    base_iv: [u8; 12],
    session_salt: [u8; 4],
    key_epoch: u32,
    direction: Direction,
    max_frame_id: u32,
    tx_tracker: Mutex<TxNonceTracker>,
}

impl MediaCipher {
    pub fn from_session_keys(keys: &SessionMediaKeys, direction: Direction) -> Self {
        let (key, base_iv) = match direction {
            Direction::ClientToServer => (&keys.client_to_server_key, keys.client_to_server_iv),
            Direction::ServerToClient => (&keys.server_to_client_key, keys.server_to_client_iv),
        };
        Self {
            cipher: ChaCha20Poly1305::new(key.into()),
            base_iv,
            session_salt: keys.session_salt,
            key_epoch: keys.key_epoch,
            direction,
            max_frame_id: MAX_FRAMES_PER_SESSION_KEY,
            tx_tracker: Mutex::new(TxNonceTracker::default()),
        }
    }

    pub fn with_max_frame_id(mut self, max_frame_id: u32) -> Self {
        self.max_frame_id = max_frame_id;
        self
    }

    pub fn session_salt(&self) -> [u8; 4] {
        self.session_salt
    }

    pub fn needs_key_rotation(&self) -> bool {
        let Ok(tracker) = self.tx_tracker.lock() else {
            return true;
        };
        tracker
            .last_frame_id
            .map(|id| id >= self.max_frame_id.saturating_sub(1024))
            .unwrap_or(false)
    }

    /// Derives the 12-byte ChaCha20-Poly1305 nonce:
    /// `[session_salt(4) | direction(1) | reserved(1) | frame_id(4) | slice_idx(2)] ^ base_iv`.
    pub fn derive_nonce_bytes(&self, frame_id: u32, slice_idx: u16) -> [u8; 12] {
        let mut n = [0u8; 12];
        n[0..4].copy_from_slice(&self.session_salt);
        n[4] = self.direction as u8;
        n[5] = (self.key_epoch & 0xFF) as u8;
        n[6..10].copy_from_slice(&frame_id.to_be_bytes());
        n[10..12].copy_from_slice(&slice_idx.to_be_bytes());
        for (dst, &iv) in n.iter_mut().zip(self.base_iv.iter()) {
            *dst ^= iv;
        }
        n
    }

    fn derive_nonce(&self, frame_id: u32, slice_idx: u16) -> Nonce {
        Nonce::from(self.derive_nonce_bytes(frame_id, slice_idx))
    }

    pub fn encrypt_packet(
        &self,
        header: &RtmHeader,
        plaintext: &[u8],
    ) -> Result<Vec<u8>, ProtoError> {
        let total = RTM_HEADER_BYTES + plaintext.len() + AEAD_TAG_BYTES;
        if total > MAX_UDP_PACKET_BYTES {
            return Err(ProtoError::PacketTooLarge(total));
        }

        {
            let mut tracker = self
                .tx_tracker
                .lock()
                .map_err(|_| ProtoError::NonceExhausted)?;
            if header.frame_id >= self.max_frame_id {
                return Err(ProtoError::NonceExhausted);
            }
            match tracker.last_frame_id {
                None => {
                    tracker.last_frame_id = Some(header.frame_id);
                    tracker.seen_slices.insert(header.slice_idx);
                }
                Some(last) if header.frame_id < last => {
                    return Err(ProtoError::NonceExhausted);
                }
                Some(last) if header.frame_id == last => {
                    if !tracker.seen_slices.insert(header.slice_idx) {
                        return Err(ProtoError::NonceExhausted);
                    }
                }
                Some(_) => {
                    tracker.last_frame_id = Some(header.frame_id);
                    tracker.seen_slices.clear();
                    tracker.seen_slices.insert(header.slice_idx);
                }
            }
        }

        let hdr_bytes = header.encode();
        let nonce = self.derive_nonce(header.frame_id, header.slice_idx);
        let ct = self
            .cipher
            .encrypt(
                &nonce,
                Payload {
                    msg: plaintext,
                    aad: &hdr_bytes,
                },
            )
            .map_err(|_| ProtoError::CryptoAuthFailed)?;

        let mut out = Vec::with_capacity(RTM_HEADER_BYTES + ct.len());
        out.extend_from_slice(&hdr_bytes);
        out.extend_from_slice(&ct);
        Ok(out)
    }

    pub fn decrypt_packet(&self, packet: &[u8]) -> Result<(RtmHeader, Vec<u8>), ProtoError> {
        if packet.len() > MAX_UDP_PACKET_BYTES {
            return Err(ProtoError::PacketTooLarge(packet.len()));
        }
        if packet.len() < RTM_HEADER_BYTES + AEAD_TAG_BYTES {
            return Err(ProtoError::InvalidHeader);
        }
        let header = RtmHeader::decode(&packet[..RTM_HEADER_BYTES])?;
        let nonce = self.derive_nonce(header.frame_id, header.slice_idx);
        let plaintext = self
            .cipher
            .decrypt(
                &nonce,
                Payload {
                    msg: &packet[RTM_HEADER_BYTES..],
                    aad: &packet[..RTM_HEADER_BYTES],
                },
            )
            .map_err(|_| ProtoError::CryptoAuthFailed)?;

        Ok((header, plaintext))
    }
}

impl Drop for MediaCipher {
    fn drop(&mut self) {
        self.base_iv.zeroize();
        self.session_salt.zeroize();
        self.key_epoch.zeroize();
        self.max_frame_id.zeroize();
        if let Ok(mut tracker) = self.tx_tracker.lock() {
            tracker.last_frame_id = None;
            tracker.seen_slices.clear();
        }
    }
}

impl ZeroizeOnDrop for MediaCipher {}

/// Bounded anti-replay window rejecting stale frames (`frame_id + 64 < highest_completed_frame_id`)
/// and duplicate `(frame_id, slice_idx)` packets.
#[derive(Debug)]
pub struct ReplayWindow {
    max_lag: u32,
    highest_completed_frame_id: Option<u32>,
    seen_order: VecDeque<u32>,
    seen_slices: HashMap<u32, HashSet<u16>>,
}

impl Default for ReplayWindow {
    fn default() -> Self {
        Self::new(DEFAULT_REPLAY_WINDOW_FRAMES)
    }
}

impl ReplayWindow {
    pub fn new(max_lag: u32) -> Self {
        Self {
            max_lag,
            highest_completed_frame_id: None,
            seen_order: VecDeque::with_capacity(MAX_TRACKED_REPLAY_FRAMES),
            seen_slices: HashMap::with_capacity(MAX_TRACKED_REPLAY_FRAMES),
        }
    }

    pub fn highest_completed_frame_id(&self) -> Option<u32> {
        self.highest_completed_frame_id
    }

    /// Read-only replay pre-check (does not mutate state).
    pub fn check(&self, frame_id: u32, slice_idx: u16) -> Result<(), ProtoError> {
        if let Some(high) = self.highest_completed_frame_id {
            if frame_id.saturating_add(self.max_lag) < high {
                return Err(ProtoError::ReplayRejected {
                    frame_id,
                    slice_idx,
                });
            }
        }
        if let Some(slices) = self.seen_slices.get(&frame_id) {
            if slices.contains(&slice_idx) {
                return Err(ProtoError::ReplayRejected {
                    frame_id,
                    slice_idx,
                });
            }
        }
        Ok(())
    }

    /// Records `(frame_id, slice_idx)` AFTER AEAD verification succeeds.
    pub fn accept(&mut self, frame_id: u32, slice_idx: u16) -> Result<(), ProtoError> {
        self.check(frame_id, slice_idx)?;
        if !self.seen_slices.contains_key(&frame_id) {
            if self.seen_order.len() >= MAX_TRACKED_REPLAY_FRAMES {
                if let Some(evicted) = self.seen_order.pop_front() {
                    self.seen_slices.remove(&evicted);
                }
            }
            self.seen_order.push_back(frame_id);
            self.seen_slices.insert(frame_id, HashSet::new());
        }
        self.seen_slices
            .get_mut(&frame_id)
            .expect("inserted above")
            .insert(slice_idx);
        Ok(())
    }

    pub fn mark_frame_completed(&mut self, frame_id: u32) {
        self.highest_completed_frame_id = Some(match self.highest_completed_frame_id {
            Some(prev) => prev.max(frame_id),
            None => frame_id,
        });
    }
}
