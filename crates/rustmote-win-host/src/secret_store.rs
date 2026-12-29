//! Windows DPAPI-backed [`SecretStore`]: the persistent Ed25519 device key and
//! the paired-peer ACL are encrypted with `CryptProtectData` under the current
//! user's credentials (`CRYPTPROTECT_UI_FORBIDDEN`, never prompting).
//!
//! Files live under `%LOCALAPPDATA%\Rustmote\` with hex-encoded names so a
//! store key can never escape the data directory. Every write goes through a
//! synced temporary file followed by an atomic rename.

use std::ffi::c_void;
use std::fs;
use std::path::{Path, PathBuf};
use std::ptr;

use rustmote_transport::{SecretStore, TransportError};
use windows::Win32::Foundation::{HLOCAL, LocalFree};
use windows::Win32::Security::Cryptography::{
    CRYPT_INTEGER_BLOB, CRYPTPROTECT_UI_FORBIDDEN, CryptProtectData, CryptUnprotectData,
};

/// `%LOCALAPPDATA%\Rustmote`, the per-user directory shared by the device key
/// and ACL.
pub const DATA_DIR_NAME: &str = "Rustmote";
/// Additional entropy bound into every DPAPI blob (domain separation).
const DPAPI_ENTROPY: &[u8] = b"rustmote-dpapi-v1";
const MAX_SECRET_NAME_BYTES: usize = 128;
const MAX_SECRET_BYTES: usize = 1024 * 1024;
/// DPAPI envelope overhead allowance (ciphertext may exceed plaintext limit).
const MAX_ENCRYPTED_BYTES: usize = MAX_SECRET_BYTES + 64 * 1024;

/// Default data directory for the current user (`%LOCALAPPDATA%\Rustmote`).
#[must_use]
pub fn default_data_dir() -> Option<PathBuf> {
    std::env::var_os("LOCALAPPDATA")
        .filter(|value| !value.is_empty())
        .map(PathBuf::from)
        .map(|local| local.join(DATA_DIR_NAME))
}

/// DPAPI-encrypted file store keyed by a logical name such as
/// `rustmote/device-ed25519` or `rustmote/acl`.
#[derive(Debug, Clone)]
pub struct DpapiSecretStore {
    dir: PathBuf,
}

impl DpapiSecretStore {
    #[must_use]
    pub fn new(dir: impl Into<PathBuf>) -> Self {
        Self { dir: dir.into() }
    }

    /// Store rooted at `%LOCALAPPDATA%\Rustmote`.
    pub fn for_current_user() -> Result<Self, TransportError> {
        let dir = default_data_dir()
            .ok_or_else(|| TransportError::SecretStore("LOCALAPPDATA is not set".to_string()))?;
        Ok(Self::new(dir))
    }

    #[must_use]
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// Resolve `name` to an encrypted file inside `self.dir`. Names are hex
    /// encoded, so `/`, `\` and `..` cannot traverse outside the directory.
    fn path_for(&self, name: &str) -> Result<PathBuf, TransportError> {
        validate_name(name)?;
        let mut encoded = String::with_capacity(name.len() * 2 + 6);
        for byte in name.as_bytes() {
            use std::fmt::Write as _;
            let _ = write!(encoded, "{byte:02x}");
        }
        encoded.push_str(".dpapi");
        Ok(self.dir.join(encoded))
    }
}

impl SecretStore for DpapiSecretStore {
    fn load(&self, name: &str) -> Result<Option<Vec<u8>>, TransportError> {
        let path = self.path_for(name)?;
        let blob = match fs::read(&path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
            Err(err) => return Err(TransportError::SecretStore(format!("read secret: {err}"))),
        };
        if blob.is_empty() || blob.len() > MAX_ENCRYPTED_BYTES {
            return Err(TransportError::SecretStore(
                "stored secret has an invalid size".to_string(),
            ));
        }
        let secret = dpapi_unprotect(&blob)
            .map_err(|err| TransportError::SecretStore(format!("decrypt secret: {err}")))?;
        if secret.len() > MAX_SECRET_BYTES {
            return Err(TransportError::SecretStore(
                "decrypted secret has an invalid size".to_string(),
            ));
        }
        Ok(Some(secret))
    }

    fn store(&self, name: &str, secret: &[u8]) -> Result<(), TransportError> {
        if secret.is_empty() || secret.len() > MAX_SECRET_BYTES {
            return Err(TransportError::SecretStore(
                "secret has an invalid size".to_string(),
            ));
        }
        let path = self.path_for(name)?;
        fs::create_dir_all(&self.dir)
            .map_err(|err| TransportError::SecretStore(format!("create data dir: {err}")))?;
        let encrypted = dpapi_protect(secret)
            .map_err(|err| TransportError::SecretStore(format!("encrypt secret: {err}")))?;
        // Unique temp name prevents concurrent `store()` calls for the same key
        // from truncating each other's in-flight file.
        static TMP_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(1);
        let seq = TMP_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let name = path
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("secret");
        let tmp = self.dir.join(format!(
            "{name}.{}.{seq}.tmp",
            std::process::id()
        ));
        let write_result = (|| -> Result<(), TransportError> {
            use std::io::Write as _;
            let mut file = fs::File::create(&tmp)
                .map_err(|err| TransportError::SecretStore(format!("create secret: {err}")))?;
            file.write_all(&encrypted)
                .map_err(|err| TransportError::SecretStore(format!("write secret: {err}")))?;
            file.sync_all()
                .map_err(|err| TransportError::SecretStore(format!("sync secret: {err}")))?;
            fs::rename(&tmp, &path)
                .map_err(|err| TransportError::SecretStore(format!("commit secret: {err}")))
        })();
        if write_result.is_err() {
            let _ = fs::remove_file(&tmp);
        }
        write_result
    }

    fn delete(&self, name: &str) -> Result<(), TransportError> {
        let path = self.path_for(name)?;
        match fs::remove_file(&path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(TransportError::SecretStore(format!("delete secret: {err}"))),
        }
    }
}

fn validate_name(name: &str) -> Result<(), TransportError> {
    if name.is_empty() || name.len() > MAX_SECRET_NAME_BYTES {
        return Err(TransportError::SecretStore(
            "secret name length out of range".to_string(),
        ));
    }
    if !name
        .bytes()
        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'/' | b'-' | b'_' | b'.'))
    {
        return Err(TransportError::SecretStore(
            "secret name contains unsupported characters".to_string(),
        ));
    }
    if name
        .split('/')
        .any(|segment| segment == "." || segment == "..")
    {
        return Err(TransportError::SecretStore(
            "secret name contains a relative path segment".to_string(),
        ));
    }
    Ok(())
}

fn entropy_blob() -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: DPAPI_ENTROPY.len() as u32,
        pbData: DPAPI_ENTROPY.as_ptr().cast_mut(),
    }
}

/// Fill a blob describing `bytes` for `CryptProtectData`.
fn input_blob(bytes: &[u8]) -> CRYPT_INTEGER_BLOB {
    CRYPT_INTEGER_BLOB {
        cbData: bytes.len() as u32,
        pbData: bytes.as_ptr().cast_mut(),
    }
}

/// Copy a DPAPI output blob into a `Vec` and free the OS allocation.
///
/// # Safety
/// `blob` must be the output of a successful `CryptProtectData` /
/// `CryptUnprotectData` call and not freed elsewhere.
unsafe fn take_dpapi_blob(blob: &mut CRYPT_INTEGER_BLOB) -> Vec<u8> {
    let out = if blob.pbData.is_null() || blob.cbData == 0 {
        Vec::new()
    } else {
        // SAFETY: the API allocates `cbData` initialized bytes.
        unsafe { std::slice::from_raw_parts(blob.pbData, blob.cbData as usize) }.to_vec()
    };
    if !blob.pbData.is_null() {
        // Wipe the OS heap allocation (plaintext key after CryptUnprotectData)
        // with volatile writes before freeing it. Wiping protect output is harmless.
        // SAFETY: `pbData` points to `cbData` writable bytes owned by DPAPI.
        unsafe {
            for index in 0..blob.cbData as usize {
                std::ptr::write_volatile(blob.pbData.add(index), 0u8);
            }
            let _ = LocalFree(Some(HLOCAL(blob.pbData.cast::<c_void>())));
        }
        blob.pbData = ptr::null_mut();
        blob.cbData = 0;
    }
    out
}

fn dpapi_protect(plaintext: &[u8]) -> Result<Vec<u8>, String> {
    let input = input_blob(plaintext);
    let entropy = entropy_blob();
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: valid input/entropy blobs and an owned output blob.
    unsafe {
        CryptProtectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(|err| err.to_string())?;
    // SAFETY: `output` came from the successful call above.
    Ok(unsafe { take_dpapi_blob(&mut output) })
}

fn dpapi_unprotect(ciphertext: &[u8]) -> Result<Vec<u8>, String> {
    let input = input_blob(ciphertext);
    let entropy = entropy_blob();
    let mut output = CRYPT_INTEGER_BLOB::default();
    // SAFETY: valid input/entropy blobs and an owned output blob.
    unsafe {
        CryptUnprotectData(
            &input,
            None,
            Some(&entropy),
            None,
            None,
            CRYPTPROTECT_UI_FORBIDDEN,
            &mut output,
        )
    }
    .map_err(|err| err.to_string())?;
    // SAFETY: `output` came from the successful call above.
    Ok(unsafe { take_dpapi_blob(&mut output) })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmote_core::PeerPermissions;
    use rustmote_transport::{AclStore, PairedPeer, load_or_create_device_secret};

    fn temp_store(tag: &str) -> (DpapiSecretStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!(
            "rustmote-dpapi-test-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        (DpapiSecretStore::new(&dir), dir)
    }

    fn cleanup(dir: &Path) {
        let _ = fs::remove_dir_all(dir);
    }

    #[test]
    fn store_load_delete_roundtrip() {
        let (store, dir) = temp_store("roundtrip");
        assert_eq!(store.load("rustmote/device-ed25519").unwrap(), None);
        let secret = b"super-secret-ed25519-key-bytes";
        store.store("rustmote/device-ed25519", secret).unwrap();
        assert_eq!(
            store.load("rustmote/device-ed25519").unwrap().as_deref(),
            Some(secret.as_slice())
        );
        // Ciphertext at rest must not contain the plaintext.
        let raw = fs::read(store.path_for("rustmote/device-ed25519").unwrap()).unwrap();
        assert!(!raw.windows(secret.len()).any(|w| w == secret));
        store.delete("rustmote/device-ed25519").unwrap();
        assert_eq!(store.load("rustmote/device-ed25519").unwrap(), None);
        // Deleting a missing entry succeeds.
        store.delete("rustmote/device-ed25519").unwrap();
        cleanup(&dir);
    }

    #[test]
    fn rejects_unsafe_names() {
        let store = DpapiSecretStore::new(std::env::temp_dir());
        for bad in ["", "../escape", "rustmote/..", "a\\b", "a\0b", "a b", "x:y"] {
            assert!(store.load(bad).is_err(), "name {bad:?} should be rejected");
            assert!(store.store(bad, b"x").is_err());
        }
        let too_long = "a".repeat(MAX_SECRET_NAME_BYTES + 1);
        assert!(store.store(&too_long, b"x").is_err());
        // Path resolution never escapes the store directory.
        let dir = PathBuf::from("root");
        let store = DpapiSecretStore::new(&dir);
        let path = store.path_for("rustmote/device-ed25519").unwrap();
        assert_eq!(path.parent(), Some(dir.as_path()));
    }

    #[test]
    fn maximum_size_secret_roundtrips_with_dpapi_envelope() {
        let (store, dir) = temp_store("max-size");
        let secret = vec![0x5A; MAX_SECRET_BYTES];
        store.store("rustmote/max", &secret).unwrap();
        let loaded = store.load("rustmote/max").unwrap().expect("stored secret");
        assert_eq!(loaded.len(), MAX_SECRET_BYTES);
        assert_eq!(loaded, secret);
        cleanup(&dir);
    }

    #[test]
    fn concurrent_store_calls_leave_no_temp_files() {
        let (store, dir) = temp_store("concurrent");
        let a = vec![0x11; 64 * 1024];
        let b = vec![0x22; 64 * 1024];
        let store_a = store.clone();
        let store_b = store.clone();
        let a2 = a.clone();
        let b2 = b.clone();
        let first = std::thread::spawn(move || store_a.store("rustmote/race", &a2));
        let second = std::thread::spawn(move || store_b.store("rustmote/race", &b2));
        first.join().unwrap().unwrap();
        second.join().unwrap().unwrap();
        let loaded = store.load("rustmote/race").unwrap().unwrap();
        assert!(loaded == a || loaded == b, "final value must be one complete write");
        let mut entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert!(
            entries.iter().all(|name| name.ends_with(".dpapi")),
            "temp files leaked: {entries:?}"
        );
        cleanup(&dir);
    }

    #[test]
    fn tampered_ciphertext_is_rejected() {
        let (store, dir) = temp_store("tamper");
        store.store("rustmote/acl", b"acl-bytes").unwrap();
        let path = store.path_for("rustmote/acl").unwrap();
        let mut raw = fs::read(&path).unwrap();
        let middle = raw.len() / 2;
        raw[middle] ^= 0xFF;
        fs::write(&path, raw).unwrap();
        assert!(
            store.load("rustmote/acl").is_err(),
            "modified DPAPI blob must fail authentication"
        );
        cleanup(&dir);
    }

    #[test]
    fn device_key_and_acl_persist_through_dpapi() {
        let (store, dir) = temp_store("persist");
        let secret = load_or_create_device_secret(&store).unwrap();
        let again = load_or_create_device_secret(&store).unwrap();
        assert_eq!(secret.public(), again.public());

        let peer_id = rustmote_transport::load_or_create_device_secret(&DpapiSecretStore::new(
            dir.join("other"),
        ))
        .unwrap()
        .public();
        {
            let mut acl =
                AclStore::with_secret_store(std::sync::Arc::new(store.clone()), "rustmote/acl")
                    .unwrap();
            acl.allow(PairedPeer {
                endpoint_id: *peer_id.as_bytes(),
                display_name: "SM-G977N".to_string(),
                permissions: PeerPermissions::ALL,
                paired_at_us: 1,
                last_seen_us: 2,
            })
            .unwrap();
        }
        let reloaded =
            AclStore::with_secret_store(std::sync::Arc::new(store), "rustmote/acl").unwrap();
        let peer = reloaded.get(&peer_id).expect("peer persisted");
        assert_eq!(peer.display_name, "SM-G977N");
        assert_eq!(peer.permissions, PeerPermissions::ALL);
        cleanup(&dir);
    }
}
