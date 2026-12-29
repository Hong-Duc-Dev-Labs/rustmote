//! Auxiliary file streams on the authenticated session connection. Neither
//! file I/O nor a pending user decision runs on the control or media task.

mod storage;
mod stream;
#[cfg(windows)]
mod windows;
mod wire;

use std::collections::{HashMap, VecDeque};
use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{
    Arc, Mutex, MutexGuard, Weak,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Duration;

use iroh::{EndpointId, endpoint::Connection};
use rustmote_core::PeerPermissions as Perm;
use rustmote_proto::HostCapabilities;
use serde::Serialize;
use tokio::sync::{OwnedSemaphorePermit, Semaphore, oneshot};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::{SessionPermissionGuard, acl::PermissionLease};
pub use storage::{DirectorySink, FileTransferSink};
pub use wire::{
    CHUNK_BYTES, CONFIRM_ABOVE_BYTES, FileAccept, FileComplete, FileOffer, FileStart,
    MAX_FILE_BYTES, STREAM_TAG_FILE_TRANSFER, validate_file_name,
};
use wire::{Streams, interrupted, invalid};

const PER_PEER: usize = 2;
const KEEP_FINISHED: usize = 16;
static NEXT_TRANSFER: AtomicU64 = AtomicU64::new(1);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReceivePolicy {
    Viewer,
    ApprovedHost,
    /// Without an active projection require UNATTENDED or a local decision.
    AndroidHost,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct FileSession {
    pub id: u64,
    pub peer: String,
    pub host: bool,
}

#[derive(Clone, Copy, Debug, Serialize, Eq, PartialEq)]
pub enum TransferState {
    Hashing,
    Confirm,
    Waiting,
    Transferring,
    Saving,
    Complete,
    Failed,
    Cancelled,
}

impl TransferState {
    pub fn finished(self) -> bool {
        matches!(self, Self::Complete | Self::Failed | Self::Cancelled)
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct TransferInfo {
    pub id: u64,
    pub session: u64,
    pub peer: String,
    pub host: bool,
    pub incoming: bool,
    pub name: String,
    pub bytes: u64,
    pub total: u64,
    pub resumed: u64,
    pub state: TransferState,
    pub error: Option<String>,
}

struct Session {
    id: u64,
    conn: Connection,
    guard: SessionPermissionGuard,
    negotiated: bool,
    policy: ReceivePolicy,
    projection: AtomicBool,
    slots: Arc<Semaphore>,
    end: CancellationToken,
}

impl Session {
    fn allowed(&self) -> bool {
        self.negotiated
            && !self.end.is_cancelled()
            && self.conn.close_reason().is_none()
            && self.guard.has_permission(Perm::FILE_TRANSFER)
    }

    fn reserve(&self) -> io::Result<(OwnedSemaphorePermit, PermissionLease)> {
        if !self.allowed() {
            return Err(interrupted());
        }
        let permit = self
            .slots
            .clone()
            .try_acquire_owned()
            .map_err(|_| io::Error::other("two file transfers already active for this peer"))?;
        let lease = self
            .guard
            .lease(Perm::FILE_TRANSFER)
            .ok_or_else(interrupted)?;
        Ok((permit, lease))
    }
}

#[derive(Default)]
struct Registry {
    sessions: HashMap<u64, Arc<Session>>,
    slots: HashMap<EndpointId, Weak<Semaphore>>,
    jobs: VecDeque<Arc<Job>>,
    sink: Option<Arc<dyn FileTransferSink>>,
    reserved: HashMap<PathBuf, u64>,
}

#[derive(Clone, Default)]
pub struct TransferHub(Arc<Mutex<Registry>>);

/// Hold this object for exactly the lifetime of the primary/secondary session loop.
pub struct TransferSession {
    hub: TransferHub,
    session: Arc<Session>,
    acceptor: JoinHandle<()>,
}

impl Drop for TransferSession {
    fn drop(&mut self) {
        self.session.end.cancel();
        self.acceptor.abort();
        self.hub.lock().sessions.remove(&self.session.id);
    }
}

impl TransferHub {
    fn lock(&self) -> MutexGuard<'_, Registry> {
        self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn new(sink: Arc<dyn FileTransferSink>) -> Self {
        let hub = Self::default();
        hub.set_sink(sink);
        hub
    }

    pub fn set_sink(&self, sink: Arc<dyn FileTransferSink>) {
        self.lock().sink = Some(sink);
    }

    /// Call after the first (control) bi-stream and Hello have been consumed.
    /// Passing empty capabilities drains and explicitly rejects every extra stream.
    pub fn attach(
        &self,
        id: u64,
        conn: Connection,
        guard: SessionPermissionGuard,
        capabilities: HostCapabilities,
        policy: ReceivePolicy,
    ) -> TransferSession {
        let mut registry = self.lock();
        registry.slots.retain(|_, weak| weak.strong_count() != 0);
        let peer = guard.peer_id();
        let entry = registry.slots.entry(peer).or_default();
        let slots = entry.upgrade().unwrap_or_else(|| {
            let slots = Arc::new(Semaphore::new(PER_PEER));
            *entry = Arc::downgrade(&slots);
            slots
        });
        let session = Arc::new(Session {
            id,
            negotiated: capabilities.contains(HostCapabilities::FILE_TRANSFER)
                && conn.remote_id() == peer,
            conn,
            guard,
            policy,
            slots,
            projection: AtomicBool::new(false),
            end: CancellationToken::new(),
        });
        registry.sessions.insert(id, session.clone());
        drop(registry);
        let acceptor = spawn_aux_bi_acceptor(self.clone(), session.clone());
        TransferSession {
            hub: self.clone(),
            session,
            acceptor,
        }
    }

    pub fn set_projection(&self, session: u64, active: bool) {
        if let Some(s) = self.lock().sessions.get(&session) {
            s.projection.store(active, Ordering::Release);
        }
    }

    pub fn sessions(&self) -> Vec<FileSession> {
        self.lock()
            .sessions
            .values()
            .filter(|s| s.allowed())
            .map(|s| FileSession {
                id: s.id,
                peer: s.guard.peer_id().to_string(),
                host: s.policy != ReceivePolicy::Viewer,
            })
            .collect()
    }

    pub fn transfers(&self) -> Vec<TransferInfo> {
        self.lock()
            .jobs
            .iter()
            .map(|job| job.view().clone())
            .collect()
    }

    pub fn decide(&self, id: u64, accept: bool) -> bool {
        self.job(id)
            .and_then(|job| {
                job.decision
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take()
            })
            .is_some_and(|tx| tx.send(accept).is_ok())
    }

    pub fn cancel(&self, id: u64) -> bool {
        let Some(job) = self.job(id) else {
            return false;
        };
        if job.view().state.finished() {
            return false;
        }
        job.cancel.cancel();
        true
    }

    /// Used during a platform-managed copy (e.g. pending MediaStore item).
    pub fn active(&self, id: u64) -> bool {
        self.job(id)
            .is_some_and(|job| !job.view().state.finished() && job.active())
    }

    fn job(&self, id: u64) -> Option<Arc<Job>> {
        self.lock().jobs.iter().find(|j| j.id == id).cloned()
    }

    /// The caller enters the session runtime. File open and hashing happen off the UI thread.
    pub fn send_path(&self, session: u64, path: impl AsRef<Path>) -> io::Result<u64> {
        let path = path.as_ref();
        let name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or_else(|| invalid("invalid file name"))?;
        self.send(session, name, Source::Path(path.to_owned()))
    }

    pub fn send_file(&self, session: u64, name: &str, file: File) -> io::Result<u64> {
        self.send(session, name, Source::Open(file))
    }

    fn send(&self, session: u64, name: &str, source: Source) -> io::Result<u64> {
        validate_file_name(name)?;
        let session = self
            .lock()
            .sessions
            .get(&session)
            .cloned()
            .ok_or_else(interrupted)?;
        let (slot, lease) = session.reserve()?;
        let job = self.track(session, name.to_owned(), 0, false, lease);
        let id = job.id;
        tokio::spawn(async move {
            let _slot = slot;
            job.run(stream::send(&job, source)).await;
        });
        Ok(id)
    }

    fn track(
        &self,
        session: Arc<Session>,
        name: String,
        total: u64,
        incoming: bool,
        lease: PermissionLease,
    ) -> Arc<Job> {
        let id = NEXT_TRANSFER.fetch_add(1, Ordering::Relaxed);
        let info = TransferInfo {
            id,
            session: session.id,
            peer: session.guard.peer_id().to_string(),
            host: session.policy != ReceivePolicy::Viewer,
            name,
            total,
            incoming,
            bytes: 0,
            resumed: 0,
            error: None,
            state: TransferState::Hashing,
        };
        let job = Arc::new(Job {
            id,
            session,
            lease,
            cancel: CancellationToken::new(),
            decision: Mutex::new(None),
            extra: Mutex::new(None),
            info: Mutex::new(info),
        });
        let mut registry = self.lock();
        let mut count = 0;
        registry.jobs.retain(|other| {
            if !other.view().state.finished() {
                return true;
            }
            count += 1;
            count <= KEEP_FINISHED
        });
        registry.jobs.push_front(job.clone());
        job
    }
}

enum Source {
    Path(PathBuf),
    Open(File),
}

struct Job {
    id: u64,
    session: Arc<Session>,
    lease: PermissionLease,
    extra: Mutex<Option<PermissionLease>>,
    cancel: CancellationToken,
    decision: Mutex<Option<oneshot::Sender<bool>>>,
    info: Mutex<TransferInfo>,
}

impl Job {
    fn view(&self) -> MutexGuard<'_, TransferInfo> {
        self.info.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn active(&self) -> bool {
        self.lease.active()
            && !self.cancel.is_cancelled()
            && !self.session.end.is_cancelled()
            && self.session.conn.close_reason().is_none()
            && self
                .extra
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .as_ref()
                .is_none_or(PermissionLease::active)
    }

    fn check(&self) -> io::Result<()> {
        if self.active() && self.session.guard.has_permission(Perm::FILE_TRANSFER) {
            Ok(())
        } else {
            Err(interrupted())
        }
    }

    async fn run(&self, operation: impl Future<Output = io::Result<()>>) {
        let result = tokio::select! {
            biased;
            _ = self.lease.revoked() => Err(interrupted()),
            _ = self.cancel.cancelled() => Err(interrupted()),
            _ = self.session.end.cancelled() => Err(interrupted()),
            _ = self.session.conn.closed() => Err(interrupted()),
            result = operation => result,
        };
        let mut info = self.view();
        info.state = match result {
            Ok(()) => TransferState::Complete,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => TransferState::Cancelled,
            Err(e) => {
                info.error = Some(e.to_string());
                TransferState::Failed
            }
        };
    }

    async fn approval(&self, streams: &mut Streams) -> io::Result<()> {
        let s = &self.session;
        if self.view().total <= CONFIRM_ABOVE_BYTES {
            if s.policy != ReceivePolicy::AndroidHost || s.projection.load(Ordering::Acquire) {
                return Ok(());
            }
            if let Some(lease) = s.guard.lease(Perm::UNATTENDED) {
                *self.extra.lock().unwrap_or_else(|p| p.into_inner()) = Some(lease);
                return Ok(());
            }
        }
        let (tx, rx) = oneshot::channel();
        *self.decision.lock().unwrap_or_else(|p| p.into_inner()) = Some(tx);
        self.view().state = TransferState::Confirm;
        let mut early = [0u8; 1];
        let approved = tokio::select! {
            decision = rx => decision.unwrap_or(false),
            _ = streams.recv.read(&mut early) => false,
            _ = tokio::time::sleep(Duration::from_secs(60)) => false,
        };
        if !approved {
            return Err(interrupted());
        }
        self.check()
    }
}

fn spawn_aux_bi_acceptor(hub: TransferHub, session: Arc<Session>) -> JoinHandle<()> {
    tokio::spawn(async move {
        while let Ok(pair) = session.conn.accept_bi().await {
            let mut streams = Streams::new(pair);
            let Ok((slot, lease)) = session.reserve() else {
                continue;
            };
            let session = session.clone();
            let hub = hub.clone();
            tokio::spawn(async move {
                let _slot = slot;
                let offer = tokio::select! {
                    _ = lease.revoked() => return,
                    _ = session.end.cancelled() => return,
                    result = stream::offer(&mut streams) => match result {
                        Ok(offer) => offer,
                        Err(_) => return,
                    }
                };
                let job = hub.track(
                    session,
                    offer.file_name.clone(),
                    offer.total_bytes,
                    true,
                    lease,
                );
                job.run(stream::receive(&job, &hub, streams, offer)).await;
            });
        }
    })
}
