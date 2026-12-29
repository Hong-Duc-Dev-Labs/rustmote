//! Persistent paired-peer ACL, permission flags and OS-keystore secret abstraction.

use std::collections::HashMap;
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use iroh::{EndpointId, PublicKey, SecretKey};
use rustmote_core::PeerPermissions;
use serde::{Deserialize, Serialize, Serializer, Deserializer};

use crate::TransportError;

pub use rustmote_core::PeerPermissions as Permissions;

pub const PERM_VIEW_SCREEN: PeerPermissions = PeerPermissions::VIEW_SCREEN;
pub const PERM_CONTROL_INPUT: PeerPermissions = PeerPermissions::CONTROL_INPUT;
pub const PERM_EXTENDED_DISPLAY: PeerPermissions = PeerPermissions::EXTENDED_DISPLAY;
pub const PERM_CLIPBOARD: PeerPermissions = PeerPermissions::CLIPBOARD;

pub const PERM_AUDIO: PeerPermissions = PeerPermissions::AUDIO;
pub const PERM_FILE_TRANSFER: PeerPermissions = PeerPermissions::FILE_TRANSFER;
pub const PERM_UNATTENDED: PeerPermissions = PeerPermissions::UNATTENDED;

pub const DEVICE_SECRET_KEY_NAME: &str = "rustmote/device-ed25519";
const ACL_FILE_VERSION: u8 = 1;

mod permission_bits {
    use super::*;

    pub fn serialize<S: Serializer>(
        permissions: &PeerPermissions,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        serializer.serialize_u8(permissions.bits())
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<PeerPermissions, D::Error> {
        let bits = u8::deserialize(deserializer)?;
        Ok(PeerPermissions::from_bits(bits))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedPeer {
    pub endpoint_id: [u8; 32],
    pub display_name: String,
    #[serde(with = "permission_bits")]
    pub permissions: PeerPermissions,
    pub paired_at_us: u64,
    pub last_seen_us: u64,
}

impl PairedPeer {
    #[must_use]
    pub fn peer_id(&self) -> Option<EndpointId> {
        PublicKey::from_bytes(&self.endpoint_id).ok()
    }

    #[must_use]
    pub fn matches(&self, id: &EndpointId) -> bool {
        self.endpoint_id == *id.as_bytes()
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct AclFile {
    version: u8,
    peers: Vec<PairedPeer>,
}

/// Shared secret store with a `Debug` impl so `AclStore` stays debuggable.
struct SharedSecretStore(Arc<dyn SecretStore>);

impl std::fmt::Debug for SharedSecretStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretStore")
    }
}

/// A grant cannot become valid again after revocation. A fresh local decision
/// creates a new lease, even if watch notifications were coalesced.
#[derive(Debug, Clone)]
pub struct PermissionLease(tokio_util::sync::CancellationToken);

impl PermissionLease {
    pub fn active(&self) -> bool { !self.0.is_cancelled() }
    pub async fn revoked(&self) { self.0.cancelled().await }
}

type Grants = HashMap<([u8; 32], PeerPermissions), PermissionLease>;

/// Local allowlist of paired peers, optionally persisted atomically to disk
/// or through an OS-backed [`SecretStore`] (Android Keystore on mobile).
#[derive(Debug)]
pub struct AclStore {
    path: Option<PathBuf>,
    secret: Option<(SharedSecretStore, &'static str)>,
    peers: HashMap<[u8; 32], PairedPeer>,
    // Only permission changes wake active sessions, never last-seen updates.
    changes: tokio::sync::watch::Sender<()>,
    grants: Mutex<Grants>,
}

impl AclStore {
    #[must_use]
    pub fn in_memory() -> Self {
        Self {
            path: None,
            secret: None,
            changes: tokio::sync::watch::channel(()).0,
            grants: Mutex::default(),
            peers: HashMap::new(),
        }
    }

    /// Load the ACL from `path` (empty when the file does not exist yet).
    pub fn open(path: impl Into<PathBuf>) -> Result<Self, TransportError> {
        let path = path.into();
        let peers = match fs::read(&path) {
            Ok(bytes) => decode_acl(&bytes)?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => HashMap::new(),
            Err(err) => return Err(TransportError::Acl(err.to_string())),
        };
        Ok(Self {
            path: Some(path),
            secret: None,
            changes: tokio::sync::watch::channel(()).0,
            grants: Mutex::default(),
            peers,
        })
    }

    /// Load the ACL from `store[name]` (empty when absent) and persist every
    /// mutation back through the same secret store. Used by `rustmote-android-bridge`
    /// so the paired-peer list lives in Android Keystore-encrypted storage.
    pub fn with_secret_store(
        store: Arc<dyn SecretStore>,
        name: &'static str,
    ) -> Result<Self, TransportError> {
        let peers = match store.load(name)? {
            Some(bytes) => decode_acl(&bytes)?,
            None => HashMap::new(),
        };
        Ok(Self {
            path: None,
            secret: Some((SharedSecretStore(store), name)),
            changes: tokio::sync::watch::channel(()).0,
            grants: Mutex::default(),
            peers,
        })
    }

    #[must_use]
    pub fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Persist `peers` durably: secret store or temp file + fsync + atomic rename.
    /// The in-memory map is only updated after this succeeds.
    fn persist(
        path: &Option<PathBuf>,
        secret: &Option<(SharedSecretStore, &'static str)>,
        peers: &HashMap<[u8; 32], PairedPeer>,
    ) -> Result<(), TransportError> {
        if let Some((store, name)) = secret {
            let bytes = encode_acl(peers)?;
            return store.0.store(name, &bytes);
        }
        let Some(path) = path else {
            return Ok(());
        };
        let bytes = encode_acl(peers)?;
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent).map_err(|e| TransportError::Acl(e.to_string()))?;
        }
        let tmp = path.with_extension("tmp");
        {
            let mut handle =
                fs::File::create(&tmp).map_err(|e| TransportError::Acl(e.to_string()))?;
            handle
                .write_all(&bytes)
                .map_err(|e| TransportError::Acl(e.to_string()))?;
            handle
                .sync_all()
                .map_err(|e| TransportError::Acl(e.to_string()))?;
        }
        fs::rename(&tmp, path).map_err(|e| TransportError::Acl(e.to_string()))?;
        Ok(())
    }

    fn commit(&mut self, next: HashMap<[u8; 32], PairedPeer>) -> Result<(), TransportError> {
        Self::persist(&self.path, &self.secret, &next)?;
        let notify = next.len() != self.peers.len() || next.iter().any(|(id, peer)| {
            self.peers.get(id).is_none_or(|old| old.permissions != peer.permissions)
        });
        self.peers = next;
        if notify {
            self.grants.get_mut().unwrap_or_else(|e| e.into_inner()).retain(|(id, perm), lease| {
                let keep = self.peers.get(id).is_some_and(|p| p.permissions.contains(*perm));
                if !keep { lease.0.cancel(); }
                keep
            });
            self.changes.send_replace(());
        }
        Ok(())
    }

    pub fn lease(&self, id: &EndpointId, permission: PeerPermissions) -> Option<PermissionLease> {
        if !self.get(id)?.permissions.contains(permission) { return None; }
        let mut grants = self.grants.lock().unwrap_or_else(|p| p.into_inner());
        Some(grants.entry((peer_key(id), permission))
            .or_insert_with(|| PermissionLease(tokio_util::sync::CancellationToken::new())).clone())
    }

    pub fn subscribe(&self) -> tokio::sync::watch::Receiver<()> {
        self.changes.subscribe()
    }

    pub fn allow(&mut self, peer: PairedPeer) -> Result<(), TransportError> {
        let mut next = self.peers.clone();
        next.insert(peer.endpoint_id, peer);
        self.commit(next)
    }

    pub fn revoke(&mut self, id: &EndpointId) -> Result<Option<PairedPeer>, TransportError> {
        let mut next = self.peers.clone();
        let Some(removed) = next.remove(id.as_bytes()) else {
            return Ok(None);
        };
        self.commit(next)?;
        Ok(Some(removed))
    }

    pub fn set_permissions(
        &mut self,
        id: &EndpointId,
        permissions: PeerPermissions,
    ) -> Result<bool, TransportError> {
        let mut next = self.peers.clone();
        let Some(peer) = next.get_mut(id.as_bytes()) else {
            return Ok(false);
        };
        peer.permissions = permissions;
        self.commit(next)?;
        Ok(true)
    }

    pub fn touch(&mut self, id: &EndpointId, now_us: u64) -> Result<bool, TransportError> {
        let mut next = self.peers.clone();
        let Some(peer) = next.get_mut(id.as_bytes()) else {
            return Ok(false);
        };
        peer.last_seen_us = now_us;
        self.commit(next)?;
        Ok(true)
    }

    #[must_use]
    pub fn get(&self, id: &EndpointId) -> Option<&PairedPeer> {
        self.peers.get(id.as_bytes())
    }

    #[must_use]
    pub fn contains(&self, id: &EndpointId) -> bool {
        self.peers.contains_key(id.as_bytes())
    }

    pub fn peers(&self) -> impl Iterator<Item = &PairedPeer> {
        self.peers.values()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.peers.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.peers.is_empty()
    }
}

/// Key of a peer in ACL and limiter maps.
#[must_use]
pub fn peer_key(id: &EndpointId) -> [u8; 32] {
    *id.as_bytes()
}

fn decode_acl(bytes: &[u8]) -> Result<HashMap<[u8; 32], PairedPeer>, TransportError> {
    let file: AclFile = postcard::from_bytes(bytes)
        .map_err(|e| TransportError::Acl(format!("corrupt ACL payload: {e}")))?;
    if file.version != ACL_FILE_VERSION {
        return Err(TransportError::Acl(format!(
            "unsupported ACL version {}",
            file.version
        )));
    }
    Ok(file
        .peers
        .into_iter()
        .map(|peer| (peer.endpoint_id, peer))
        .collect())
}

fn encode_acl(peers: &HashMap<[u8; 32], PairedPeer>) -> Result<Vec<u8>, TransportError> {
    let mut sorted: Vec<PairedPeer> = peers.values().cloned().collect();
    sorted.sort_by(|a, b| a.endpoint_id.cmp(&b.endpoint_id));
    let file = AclFile {
        version: ACL_FILE_VERSION,
        peers: sorted,
    };
    postcard::to_allocvec(&file).map_err(|e| TransportError::Acl(format!("encode ACL: {e}")))
}

/// OS-backed secret storage (DPAPI on Windows in `rustmote-win-host`,
/// Android Keystore in `rustmote-android-bridge`, in-memory for tests).
pub trait SecretStore: Send + Sync {
    fn load(&self, name: &str) -> Result<Option<Vec<u8>>, TransportError>;
    fn store(&self, name: &str, secret: &[u8]) -> Result<(), TransportError>;
    fn delete(&self, name: &str) -> Result<(), TransportError>;
}

#[derive(Debug, Default)]
pub struct MemorySecretStore {
    entries: Mutex<HashMap<String, Vec<u8>>>,
}

impl MemorySecretStore {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }
}

impl SecretStore for MemorySecretStore {
    fn load(&self, name: &str) -> Result<Option<Vec<u8>>, TransportError> {
        let guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Ok(guard.get(name).cloned())
    }

    fn store(&self, name: &str, secret: &[u8]) -> Result<(), TransportError> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.insert(name.to_string(), secret.to_vec());
        Ok(())
    }

    fn delete(&self, name: &str) -> Result<(), TransportError> {
        let mut guard = self
            .entries
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        guard.remove(name);
        Ok(())
    }
}

/// Load the persistent device Ed25519 key from `store`, generating and storing
/// one on first launch.
pub fn load_or_create_device_secret(store: &dyn SecretStore) -> Result<SecretKey, TransportError> {
    if let Some(mut bytes) = store.load(DEVICE_SECRET_KEY_NAME)? {
        let mut key_bytes: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
            TransportError::SecretStore("stored device key has invalid length".to_string())
        })?;
        bytes.fill(0);
        let secret = SecretKey::from_bytes(&key_bytes);
        key_bytes.fill(0);
        return Ok(secret);
    }
    let secret = SecretKey::generate();
    let mut raw = secret.to_bytes();
    let stored = store.store(DEVICE_SECRET_KEY_NAME, &raw);
    raw.fill(0);
    stored?;
    Ok(secret)
}

#[cfg(test)]
mod acl_secret_store_tests {
    use super::*;
    use rustmote_core::PeerPermissions;

    #[test]
    fn v1_acl_and_default_pairing_never_enable_new_permissions() {
        // Frozen postcard v1 record: version, count, id, name, bits, timestamps.
        let mut bytes = vec![1, 1];
        bytes.extend_from_slice(&[42; 32]);
        bytes.extend_from_slice(&[1, b'x', 0x0f, 0, 0]);
        let old = decode_acl(&bytes).unwrap();
        let bits = old[&[42; 32]].permissions;
        assert_eq!(bits, PeerPermissions::DEFAULT_PAIRED);
        assert_eq!(bits.bits(), 15);
        for perm in [PERM_AUDIO, PERM_FILE_TRANSFER, PERM_UNATTENDED] {
            assert!(!bits.contains(perm));
            assert!(PeerPermissions::ALL.contains(perm));
        }
        assert_eq!(PeerPermissions::from_bits(0xff).bits(), 0x7f);
    }

    #[test]
    fn secret_store_backed_acl_roundtrips_mutations() {
        let shared: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let id = SecretKey::generate().public();
        let mut acl = AclStore::with_secret_store(shared.clone(), "rustmote/acl").unwrap();
        assert!(acl.is_empty());

        let peer = PairedPeer {
            endpoint_id: *id.as_bytes(),
            display_name: "Phone".to_string(),
            permissions: PeerPermissions::VIEW_SCREEN | PeerPermissions::CONTROL_INPUT,
            paired_at_us: 1,
            last_seen_us: 2,
        };
        acl.allow(peer.clone()).unwrap();
        acl.set_permissions(&id, PeerPermissions::ALL).unwrap();
        acl.touch(&id, 99).unwrap();

        // Reload through a fresh store handle: every mutation was persisted.
        drop(acl);
        let reloaded = AclStore::with_secret_store(shared.clone(), "rustmote/acl").unwrap();
        let got = reloaded.get(&id).expect("peer persisted");
        assert_eq!(got.display_name, "Phone");
        assert_eq!(got.permissions, PeerPermissions::ALL);
        assert_eq!(got.last_seen_us, 99);

        let mut reloaded = reloaded;
        reloaded.revoke(&id).unwrap();
        let empty = AclStore::with_secret_store(shared, "rustmote/acl").unwrap();
        assert!(empty.is_empty());
    }
}
