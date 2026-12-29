//! Receiver storage is keyed only by authenticated peer ID and content hash.
//! The offered name is used exclusively for the last, no-replace publication.
use std::fs::{self, File};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

#[cfg(windows)]
use super::windows as platform;
use super::{FileOffer, TransferHub, interrupted, invalid, validate_file_name};

/// Runs on a blocking worker. A copying backend must check authorization
/// immediately before publishing, and remove an unpublished item on failure.
pub trait FileTransferSink: Send + Sync {
    fn staging_dir(&self) -> &Path;
    fn needs_copy(&self) -> bool {
        false
    }
    fn publish(
        &self,
        id: u64,
        file: &File,
        partial: &Path,
        name: &str,
        authorized: &dyn Fn() -> bool,
    ) -> io::Result<String>;
}

pub struct DirectorySink(PathBuf);

impl DirectorySink {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }
}

impl FileTransferSink for DirectorySink {
    fn staging_dir(&self) -> &Path {
        &self.0
    }

    fn publish(
        &self,
        _id: u64,
        file: &File,
        partial: &Path,
        name: &str,
        authorized: &dyn Fn() -> bool,
    ) -> io::Result<String> {
        validate_file_name(name)?;
        let parent = partial
            .parent()
            .ok_or_else(|| invalid("invalid staging directory"))?;
        for i in 0..=9999 {
            let target = collision_name(name, i);
            if !authorized() {
                return Err(interrupted());
            }
            match platform::publish(file, partial, &parent.join(&target)) {
                Ok(()) => return Ok(target),
                Err(e) if e.kind() == io::ErrorKind::AlreadyExists => continue,
                Err(e) => return Err(e),
            }
        }
        Err(io::Error::other("too many files with the same name"))
    }
}

fn collision_name(name: &str, index: usize) -> String {
    if index == 0 {
        return name.to_owned();
    }
    let (mut stem, mut ext) = match name.rfind('.') {
        Some(i) if i > 0 => name.split_at(i),
        _ => (name, ""),
    };
    let suffix = format!(" ({index})");
    if ext.len() + suffix.len() > 250 {
        stem = name;
        ext = "";
    }
    while stem.len() + ext.len() + suffix.len() > 255 {
        stem = &stem[..stem.char_indices().next_back().expect("nonempty").0];
    }
    format!("{stem}{suffix}{ext}")
}

pub(super) struct Reservation {
    pub path: PathBuf,
    pub sink: Arc<dyn FileTransferSink>,
    hub: TransferHub,
    // On Windows this pins the verified directory against rename/replacement.
    _directory: File,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.hub.lock().reserved.remove(&self.path);
    }
}

pub(super) struct Staging {
    pub file: tokio::fs::File,
    pub offset: u64,
    pub reservation: Reservation,
}

impl Staging {
    pub async fn open(
        hub: &TransferHub,
        peer: iroh::EndpointId,
        offer: &FileOffer,
    ) -> io::Result<Self> {
        let sink = hub
            .lock()
            .sink
            .clone()
            .ok_or_else(|| io::Error::other("download storage not configured"))?;
        let hub = hub.clone();
        let total = offer.total_bytes;
        let key = format!(
            "{}-{}.rmpart",
            peer,
            blake3::Hash::from_bytes(offer.blake3_hex).to_hex()
        );
        tokio::task::spawn_blocking(move || {
            let dir = sink.staging_dir();
            fs::create_dir_all(dir)?;
            if fs::symlink_metadata(dir)?.file_type().is_symlink() {
                return Err(invalid("unsafe download directory"));
            }
            let (directory, base) = platform::open_dir(dir)?;
            let path = base.join(key);
            let available = platform::available(&base)?;
            {
                let mut registry = hub.lock();
                if registry.reserved.contains_key(&path) {
                    return Err(io::Error::other("this file is already being received"));
                }
                // Reserve under the same lock as the duplicate check. Leave
                // room for the OS and concurrent receivers on the same volume.
                let pending = registry.reserved.values().copied().sum::<u64>();
                let required = if sink.needs_copy() { total * 2 } else { total };
                if available.saturating_sub(pending) < required + 16 * 1024 * 1024 {
                    return Err(io::Error::other("not enough free space for this file"));
                }
                registry.reserved.insert(path.clone(), required);
            }
            let reservation = Reservation {
                hub,
                path,
                sink,
                _directory: directory,
            };
            let file = platform::open_part(&reservation.path)?;
            let mut offset = file.metadata()?.len();
            if offset >= total {
                file.set_len(0)?;
                offset = 0;
            }
            Ok(Self {
                file: tokio::fs::File::from_std(file),
                offset,
                reservation,
            })
        })
        .await?
    }

    pub async fn discard(self) -> io::Result<()> {
        let file = self.file.into_std().await;
        let reservation = self.reservation;
        tokio::task::spawn_blocking(move || platform::discard(&file, &reservation.path)).await?
    }

    pub async fn publish(self, id: u64, name: String) -> io::Result<String> {
        let mut file = self.file.into_std().await;
        let reservation = self.reservation;
        tokio::task::spawn_blocking(move || {
            use std::io::Seek;
            file.rewind()?;
            let active = || reservation.hub.active(id);
            if !active() {
                return Err(interrupted());
            }
            let result = reservation
                .sink
                .publish(id, &file, &reservation.path, &name, &active)?;
            if reservation.sink.needs_copy() {
                let _ = platform::discard(&file, &reservation.path);
            }
            Ok(result)
        })
        .await?
    }
}

#[cfg(unix)]
mod platform {
    use super::*;
    use std::os::unix::{
        ffi::OsStrExt,
        fs::{MetadataExt, OpenOptionsExt},
    };

    pub(super) fn open_dir(path: &Path) -> io::Result<(File, PathBuf)> {
        let directory = File::options()
            .read(true)
            .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW)
            .open(path)?;
        Ok((directory, path.canonicalize()?))
    }

    pub(super) fn available(dir: &Path) -> io::Result<u64> {
        let path = std::ffi::CString::new(dir.as_os_str().as_bytes())
            .map_err(|_| invalid("invalid directory"))?;
        let mut stats = std::mem::MaybeUninit::<libc::statvfs>::uninit();
        // SAFETY: path is NUL-terminated and stats is initialized on success.
        if unsafe { libc::statvfs(path.as_ptr(), stats.as_mut_ptr()) } != 0 {
            return Err(io::Error::last_os_error());
        }
        let stats = unsafe { stats.assume_init() };
        #[allow(clippy::unnecessary_cast)]
        Ok((stats.f_bavail as u64).saturating_mul(stats.f_frsize as u64))
    }

    pub(super) fn open_part(path: &Path) -> io::Result<File> {
        let file = File::options()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(path)?;
        let meta = file.metadata()?;
        if !meta.is_file() || meta.nlink() != 1 {
            return Err(invalid("unsafe partial file"));
        }
        Ok(file)
    }

    pub(super) fn publish(_file: &File, source: &Path, target: &Path) -> io::Result<()> {
        fs::hard_link(source, target)?;
        fs::remove_file(source)
    }

    pub(super) fn discard(_file: &File, path: &Path) -> io::Result<()> {
        fs::remove_file(path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn collision_names_stay_inside_component_limit() {
        assert_eq!(collision_name("readme.md", 1), "readme (1).md");
        assert_eq!(collision_name(".profile", 2), ".profile (2)");
        let filename = format!("{}.bin", "đ".repeat(125));
        let next = collision_name(&filename, 123);
        assert!(next.len() <= 255 && next.ends_with(" (123).bin"));
    }
}
