use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use cambus_proto::NodeIdentity;
use serde::{Deserialize, Serialize};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{LocalFree, HLOCAL};
use windows::Win32::Security::Cryptography::{
    CryptProtectData, CryptUnprotectData, CRYPTPROTECT_UI_FORBIDDEN, CRYPT_INTEGER_BLOB,
};
use zeroize::Zeroize;

use crate::NetError;

const DEFAULT_ENTROPY: &[u8] = b"CamBus-DPAPI-v1";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct PersistedIdentity {
    pub device_id: [u8; 16],
    pub ed25519_secret: [u8; 32],
    pub x25519_secret: [u8; 32],
    pub display_name: String,
}

impl Drop for PersistedIdentity {
    fn drop(&mut self) {
        self.ed25519_secret.zeroize();
        self.x25519_secret.zeroize();
    }
}

impl PersistedIdentity {
    pub fn generate(display_name: impl Into<String>) -> Self {
        let id = NodeIdentity::generate();
        Self {
            device_id: id.device_id,
            ed25519_secret: id.ed25519_signing.to_bytes(),
            x25519_secret: id.x25519_secret,
            display_name: display_name.into(),
        }
    }

    pub fn to_node_identity(&self) -> NodeIdentity {
        NodeIdentity::from_secrets(self.device_id, self.ed25519_secret, self.x25519_secret)
    }
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustedPeer {
    pub device_id: [u8; 16],
    pub display_name: String,
    pub ed25519_pub: [u8; 32],
    pub x25519_pub: [u8; 32],
    pub paired_at_unix: u64,
}

impl TrustedPeer {
    pub fn new(
        device_id: [u8; 16],
        display_name: impl Into<String>,
        ed25519_pub: [u8; 32],
        x25519_pub: [u8; 32],
    ) -> Self {
        let paired_at_unix = now_unix_secs();
        Self {
            device_id,
            display_name: display_name.into(),
            ed25519_pub,
            x25519_pub,
            paired_at_unix,
        }
    }

    pub fn device_id_hex(&self) -> String {
        encode_hex(&self.device_id)
    }

    pub fn ed25519_fingerprint(&self) -> String {
        encode_hex(&self.ed25519_pub[..8])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum AuditEventKind {
    Paired,
    PairingRejected,
    ConnectedTrusted,
    RateLimited,
    RevokedPeer,
    RevokedAll,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ConnectionAuditEvent {
    pub timestamp_unix: u64,
    pub kind: AuditEventKind,
    pub peer_device_id_hex: Option<String>,
    pub peer_display_name: Option<String>,
    pub peer_ed25519_fingerprint: Option<String>,
    pub remote_addr: Option<String>,
    pub was_fresh_pairing: bool,
    pub note: String,
}

impl ConnectionAuditEvent {
    pub fn new(kind: AuditEventKind, note: impl Into<String>) -> Self {
        Self {
            timestamp_unix: now_unix_secs(),
            kind,
            peer_device_id_hex: None,
            peer_display_name: None,
            peer_ed25519_fingerprint: None,
            remote_addr: None,
            was_fresh_pairing: false,
            note: note.into(),
        }
    }

    pub fn to_log_line(&self) -> String {
        format!(
            "ts={} kind={:?} peer_id={} peer_name={:?} fp={} remote={} fresh_pair={} note={:?}",
            self.timestamp_unix,
            self.kind,
            self.peer_device_id_hex.as_deref().unwrap_or("-"),
            self.peer_display_name.as_deref().unwrap_or("-"),
            self.peer_ed25519_fingerprint.as_deref().unwrap_or("-"),
            self.remote_addr.as_deref().unwrap_or("-"),
            self.was_fresh_pairing,
            self.note
        )
    }
}

#[derive(Debug, Default, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrustStore {
    pub peers: Vec<TrustedPeer>,
}

impl TrustStore {
    pub fn upsert(&mut self, peer: TrustedPeer) {
        if let Some(existing) = self
            .peers
            .iter_mut()
            .find(|p| p.device_id == peer.device_id || p.x25519_pub == peer.x25519_pub)
        {
            *existing = peer;
        } else {
            self.peers.push(peer);
        }
    }

    pub fn find_by_x25519(&self, x25519_pub: &[u8; 32]) -> Option<&TrustedPeer> {
        self.peers.iter().find(|p| &p.x25519_pub == x25519_pub)
    }

    pub fn find_by_ed25519_prefix(&self, prefix: &[u8; 8]) -> Option<&TrustedPeer> {
        self.peers
            .iter()
            .find(|p| p.ed25519_pub[..8] == prefix[..])
    }

    pub fn find_by_device_id(&self, device_id: &[u8; 16]) -> Option<&TrustedPeer> {
        self.peers.iter().find(|p| &p.device_id == device_id)
    }

    pub fn remove_by_device_id(&mut self, device_id: &[u8; 16]) -> bool {
        self.revoke_peer(device_id).is_some()
    }

    /// Revokes trust for a specific peer by `device_id`, returning the removed record if present.
    pub fn revoke_peer(&mut self, device_id: &[u8; 16]) -> Option<TrustedPeer> {
        if let Some(idx) = self.peers.iter().position(|p| &p.device_id == device_id) {
            Some(self.peers.remove(idx))
        } else {
            None
        }
    }

    /// Revokes all pinned peers and returns the number of revoked entries.
    pub fn revoke_all(&mut self) -> usize {
        let count = self.peers.len();
        self.peers.clear();
        count
    }
}

/// Encrypts `plaintext` with Windows DPAPI (`CryptProtectData`) under the current user/service context.
pub fn protect_bytes(
    plaintext: &[u8],
    description: &str,
    entropy: Option<&[u8]>,
) -> Result<Vec<u8>, NetError> {
    let mut in_buf = plaintext.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(in_buf.len())
            .map_err(|_| NetError::InvalidState("plaintext exceeds u32 length".into()))?,
        pbData: if in_buf.is_empty() {
            std::ptr::null_mut()
        } else {
            in_buf.as_mut_ptr()
        },
    };

    let mut entropy_buf = entropy.unwrap_or(DEFAULT_ENTROPY).to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(entropy_buf.len())
            .map_err(|_| NetError::InvalidState("entropy exceeds u32 length".into()))?,
        pbData: if entropy_buf.is_empty() {
            std::ptr::null_mut()
        } else {
            entropy_buf.as_mut_ptr()
        },
    };

    let desc_wide: Vec<u16> = description.encode_utf16().chain(std::iter::once(0)).collect();
    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    unsafe {
        CryptProtectData(
            &in_blob,
            PCWSTR(desc_wide.as_ptr()),
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| NetError::Windows {
            context: "CryptProtectData",
            source: e,
        })?;

        let protected = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
        };

        if !out_blob.pbData.is_null() {
            let _ = LocalFree(HLOCAL(out_blob.pbData as _));
        }
        in_buf.zeroize();
        entropy_buf.zeroize();

        Ok(protected)
    }
}

/// Decrypts DPAPI-sealed `ciphertext` via `CryptUnprotectData`.
pub fn unprotect_bytes(ciphertext: &[u8], entropy: Option<&[u8]>) -> Result<Vec<u8>, NetError> {
    let mut in_buf = ciphertext.to_vec();
    let in_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(in_buf.len())
            .map_err(|_| NetError::InvalidState("ciphertext exceeds u32 length".into()))?,
        pbData: if in_buf.is_empty() {
            std::ptr::null_mut()
        } else {
            in_buf.as_mut_ptr()
        },
    };

    let mut entropy_buf = entropy.unwrap_or(DEFAULT_ENTROPY).to_vec();
    let entropy_blob = CRYPT_INTEGER_BLOB {
        cbData: u32::try_from(entropy_buf.len())
            .map_err(|_| NetError::InvalidState("entropy exceeds u32 length".into()))?,
        pbData: if entropy_buf.is_empty() {
            std::ptr::null_mut()
        } else {
            entropy_buf.as_mut_ptr()
        },
    };

    let mut out_blob = CRYPT_INTEGER_BLOB::default();

    unsafe {
        CryptUnprotectData(
            &in_blob,
            None,
            Some(&entropy_blob),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut out_blob,
        )
        .map_err(|e| NetError::Windows {
            context: "CryptUnprotectData",
            source: e,
        })?;

        let plain = if out_blob.pbData.is_null() || out_blob.cbData == 0 {
            Vec::new()
        } else {
            std::slice::from_raw_parts(out_blob.pbData, out_blob.cbData as usize).to_vec()
        };

        if !out_blob.pbData.is_null() {
            let _ = LocalFree(HLOCAL(out_blob.pbData as _));
        }
        in_buf.zeroize();
        entropy_buf.zeroize();

        Ok(plain)
    }
}

/// DPAPI-backed persistence store for local identity keys and pinned peers.
#[derive(Debug, Clone)]
pub struct DpapiStore {
    base_dir: PathBuf,
}

impl DpapiStore {
    pub fn new(base_dir: impl Into<PathBuf>) -> Self {
        Self {
            base_dir: base_dir.into(),
        }
    }

    pub fn default_user_dir() -> PathBuf {
        let root = std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(std::env::temp_dir);
        root.join("CamBus")
    }

    pub fn with_default_dir() -> Self {
        Self::new(Self::default_user_dir())
    }

    pub fn base_dir(&self) -> &Path {
        &self.base_dir
    }

    pub fn identity_path(&self) -> PathBuf {
        self.base_dir.join("identity.dpapi")
    }

    pub fn peers_path(&self) -> PathBuf {
        self.base_dir.join("peers.dpapi")
    }

    pub fn load_or_create_identity(
        &self,
        default_display_name: &str,
    ) -> Result<PersistedIdentity, NetError> {
        let path = self.identity_path();
        if path.exists() {
            let sealed = fs::read(&path)?;
            let mut plain = unprotect_bytes(&sealed, None)?;
            let res = serde_json::from_slice::<PersistedIdentity>(&plain)
                .map_err(|e| NetError::Serialization(e.to_string()));
            plain.zeroize();
            return res;
        }

        let created = PersistedIdentity::generate(default_display_name);
        self.save_identity(&created)?;
        Ok(created)
    }

    pub fn save_identity(&self, identity: &PersistedIdentity) -> Result<(), NetError> {
        let mut plain =
            serde_json::to_vec(identity).map_err(|e| NetError::Serialization(e.to_string()))?;
        let sealed = protect_bytes(&plain, "CamBus Node Identity", None);
        plain.zeroize();
        atomic_write(&self.identity_path(), &sealed?)
    }

    pub fn load_trust_store(&self) -> Result<TrustStore, NetError> {
        let path = self.peers_path();
        if !path.exists() {
            return Ok(TrustStore::default());
        }
        let sealed = fs::read(&path)?;
        let mut plain = unprotect_bytes(&sealed, None)?;
        let res = serde_json::from_slice(&plain).map_err(|e| NetError::Serialization(e.to_string()));
        plain.zeroize();
        res
    }

    pub fn save_trust_store(&self, store: &TrustStore) -> Result<(), NetError> {
        let mut plain =
            serde_json::to_vec(store).map_err(|e| NetError::Serialization(e.to_string()))?;
        let sealed = protect_bytes(&plain, "CamBus Trusted Peers", None);
        plain.zeroize();
        atomic_write(&self.peers_path(), &sealed?)
    }

    pub fn pin_peer(&self, peer: TrustedPeer) -> Result<TrustStore, NetError> {
        let mut store = self.load_trust_store()?;
        store.upsert(peer);
        self.save_trust_store(&store)?;
        Ok(store)
    }

    /// Revokes a single peer by `device_id` and persists the updated DPAPI store.
    pub fn revoke_peer(&self, device_id: &[u8; 16]) -> Result<Option<TrustedPeer>, NetError> {
        let mut store = self.load_trust_store()?;
        let removed = store.revoke_peer(device_id);
        if removed.is_some() {
            self.save_trust_store(&store)?;
        }
        Ok(removed)
    }

    /// Revokes all trusted peers and persists the empty DPAPI store.
    pub fn revoke_all(&self) -> Result<usize, NetError> {
        let mut store = self.load_trust_store()?;
        let count = store.revoke_all();
        if count > 0 || self.peers_path().exists() {
            self.save_trust_store(&store)?;
        }
        Ok(count)
    }
}

fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn encode_hex(bytes: &[u8]) -> String {
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut s, "{b:02x}");
    }
    s
}

fn atomic_write(path: &Path, data: &[u8]) -> Result<(), NetError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let tmp = path.with_extension("dpapi.tmp");
    fs::write(&tmp, data)?;
    if path.exists() {
        fs::remove_file(path)?;
    }
    fs::rename(&tmp, path)?;
    Ok(())
}
