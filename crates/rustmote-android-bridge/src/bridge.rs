//! Platform-independent Android bridge runtime: endpoint lifecycle, QR/PIN
//! pairing (host + viewer), session loops for both roles, video packetization
//! (Android host) and datagram reassembly (Android viewer).
//!
//! The JNI layer (`jni_api.rs`) only marshals values into this runtime; all
//! protocol/session logic is testable on the host via plain `cargo test`.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iroh::endpoint::{Connection, ConnectionError, VarInt};
use iroh::protocol::Router;
use iroh::{EndpointId, SecretKey, TransportAddr};
use rustmote_core::{PeerPermissions, SessionRole};
use rustmote_transport::file_transfer::{DirectorySink, ReceivePolicy, TransferHub};
use rustmote_transport::session::{CLOSE_DECLINED, CLOSE_NOT_PAIRED, CLOSE_REVOKED};
use rustmote_transport::session_audio::{DatagramPump, SessionAudio};
use rustmote_media::{
    FrameReassembler, PushOutcome, ReassemblerConfig, VideoPacketizer, nal_unit_type, split_annex_b,
};
use rustmote_proto::{
    ControlMsg, CursorPosPayload, Datagram, DatagramKind, HostCapabilities, MAX_CLIPBOARD_BYTES,
    Orientation, OsKind, PositionHint, PROTO_VERSION,
};
use rustmote_transport::{
    ALPN_PAIR, ALPN_SESSION, AcceptedSession, AclStore, PairApprovalRequest, PairModeKind,
    PairingHost, QrPairingPayload, RustmoteEndpoint, SecretStore, SessionIo, SessionServer,
    RelayConfig, SessionPermissionGuard, TransportConfig, load_or_create_device_secret, pair_with_pin, pair_with_qr,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

use crate::events::{
    Event, SESSION_CONNECTED, SESSION_DISCONNECTED, STATE_CONNECTED, STATE_CONNECTING,
    STATE_DISCONNECTED, STATE_HOSTING, STATE_IDLE,
};
use crate::keystore::ACL_SECRET_NAME;
use crate::sps;

/// Android host exposes a single logical display (the mirrored device screen).
pub const ANDROID_HOST_MONITOR_ID: u8 = 1;
pub const PAIR_DIAL_TIMEOUT: Duration = Duration::from_secs(10);
pub const SESSION_DIAL_TIMEOUT: Duration = Duration::from_secs(10);
pub const HANDSHAKE_READ_TIMEOUT: Duration = Duration::from_secs(5);
const HINTS_SECRET_NAME: &str = "rustmote-viewer-direct-hints";

// ---------------------------------------------------------------------------
// Event queue
// ---------------------------------------------------------------------------

#[derive(Default)]
pub struct EventQueue {
    inner: Mutex<std::collections::VecDeque<Vec<u8>>>,
}

impl EventQueue {
    pub const MAX_EVENTS: usize = 1024;
    pub const MAX_BYTES: usize = 512 * 1024;

    pub fn push(&self, event: &Event) {
        let Ok(bytes) = event.encode() else {
            return;
        };
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut total: usize = guard.iter().map(Vec::len).sum();
        while guard.len() >= Self::MAX_EVENTS
            || (total + bytes.len() > Self::MAX_BYTES && !guard.is_empty())
        {
            if let Some(old) = guard.pop_front() {
                total = total.saturating_sub(old.len());
            } else {
                break;
            }
        }
        guard.push_back(bytes);
    }

    /// Drain whole records into `out` (never splits a record) and return bytes written.
    ///
    /// A record larger than `out` at the head of the queue is dropped instead of
    /// wedging every later event behind an undeliverable head-of-line record.
    pub fn drain_into(&self, out: &mut [u8]) -> usize {
        let mut guard = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        let mut written = 0;
        while let Some(front) = guard.front() {
            if front.len() > out.len() {
                if written > 0 {
                    break;
                }
                guard.pop_front();
                continue;
            }
            if written + front.len() > out.len() {
                break;
            }
            out[written..written + front.len()].copy_from_slice(front);
            written += front.len();
            guard.pop_front();
        }
        written
    }
}

// ---------------------------------------------------------------------------
// Shared runtime state
// ---------------------------------------------------------------------------

pub struct EncodedFrame {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    pub rotation_deg: u16,
    pub capture_ts_us: u64,
    /// `MediaCodec.BufferInfo.flags` from the Android encoder.
    pub flags: u8,
}

/// `MediaCodec.BUFFER_FLAG_CODEC_CONFIG` (SPS/PPS-only output sample).
pub const MEDIA_CODEC_FLAG_CODEC_CONFIG: u8 = 2;

/// Metadata copied alongside a reassembled viewer frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VideoFrameMeta {
    pub monitor_id: u8,
    pub stream_gen: u8,
    pub frame_id: u32,
    pub flags: u8,
    pub capture_ts_us: u64,
}

struct Outgoing {
    id: u64,
    peer_id: Option<EndpointId>,
    control_tx: mpsc::UnboundedSender<ControlMsg>,
    frame_tx: Option<mpsc::Sender<EncodedFrame>>,
    close_tx: watch::Sender<bool>,
    conn: Option<Connection>,
}

impl Outgoing {
    fn close(self, reason: &str) {
        self.close_with_code(0, reason);
    }

    fn close_with_code(mut self, code: u32, reason: &str) {
        let _ = self.close_tx.send(true);
        if let Some(conn) = self.conn.take() {
            conn.close(VarInt::from_u32(code), reason.as_bytes());
        }
    }
}

#[derive(Debug, Clone)]
pub struct HostDisplay {
    pub width: u32,
    pub height: u32,
    pub dpi_scale: f32,
    pub refresh_mhz: u32,
    pub rotation_deg: u16,
}

pub struct Shared {
    pub events: EventQueue,
    /// Latest reassembled viewer frame; copied out under the lock by
    /// `copy_pending_frame`, so no raw pointer ever outlives the lock.
    video: Mutex<Option<rustmote_media::AssembledFrame>>,
    outgoing: Mutex<Option<Outgoing>>,
    audio: Mutex<std::sync::Weak<SessionAudio>>,
    /// Codec-config access units that could not enter a full frame channel;
    /// keyed by session id and applied by the host session before the next IDR.
    pending_csd: Mutex<Option<(u64, EncodedFrame)>>,
    host_display: Mutex<Option<HostDisplay>>,
    /// Direct socket hints learned from QR pairing or observed direct paths.
    viewer_hints: Mutex<HashMap<EndpointId, Vec<SocketAddr>>>,
    hint_store: Mutex<Option<Arc<dyn SecretStore>>>,
    stop_ack: Mutex<Option<std::sync::mpsc::SyncSender<()>>>,
    pub approvals: Mutex<HashMap<u64, oneshot::Sender<Option<PeerPermissions>>>>,
    next_request_id: AtomicU64,
    next_batch_seq: AtomicU64,
    clipboard_seq: AtomicU64,
    pub acl: Arc<RwLock<AclStore>>,
    /// Auxiliary QUIC file streams for the single active session.
    transfers: TransferHub,
    transfer_session: Mutex<Option<u64>>,
}

impl Shared {
    #[must_use]
    pub fn new(acl: Arc<RwLock<AclStore>>) -> Self {
        Self {
            events: EventQueue::default(),
            video: Mutex::new(None),
            outgoing: Mutex::new(None),
            audio: Mutex::new(std::sync::Weak::new()),
            pending_csd: Mutex::new(None),
            host_display: Mutex::new(None),
            viewer_hints: Mutex::new(HashMap::new()),
            hint_store: Mutex::new(None),
            stop_ack: Mutex::new(None),
            approvals: Mutex::new(HashMap::new()),
            next_request_id: AtomicU64::new(0),
            next_batch_seq: AtomicU64::new(0),
            clipboard_seq: AtomicU64::new(0),
            acl,
            transfers: TransferHub::default(),
            transfer_session: Mutex::new(None),
        }
    }

    /// App-private external directory Kotlin passes in once at startup; files
    /// land there so no storage permission is required.
    pub fn set_download_dir(&self, dir: impl Into<PathBuf>) {
        self.transfers.set_sink(Arc::new(DirectorySink::new(dir)));
    }

    fn attach_transfers(
        &self,
        id: u64,
        conn: Connection,
        guard: SessionPermissionGuard,
        capabilities: HostCapabilities,
        policy: ReceivePolicy,
    ) -> rustmote_transport::file_transfer::TransferSession {
        let session = self.transfers.attach(id, conn, guard, capabilities, policy);
        *self
            .transfer_session
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(id);
        session
    }

    /// Android host auto-accepts small files only while the screen is shared.
    pub fn set_transfer_projection(&self, active: bool) {
        let id = *self
            .transfer_session
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        if let Some(id) = id {
            self.transfers.set_projection(id, active);
        }
    }

    fn active_transfer_session(&self) -> Option<u64> {
        self.transfers.sessions().into_iter().map(|s| s.id).next()
    }

    /// Tab-separated rows: `id session incoming state bytes total name`.
    pub fn transfers_snapshot(&self) -> String {
        self.transfers
            .transfers()
            .into_iter()
            .map(|t| {
                format!(
                    "{}\t{}\t{}\t{}\t{}\t{}\t{}",
                    t.id,
                    t.session,
                    u8::from(t.incoming),
                    transfer_state_code(t.state),
                    t.bytes,
                    t.total,
                    t.name,
                )
            })
            .collect::<Vec<_>>()
            .join("\n")
    }

    pub fn transfer_decide(&self, id: u64, accept: bool) -> bool {
        self.transfers.decide(id, accept)
    }

    pub fn transfer_cancel(&self, id: u64) -> bool {
        self.transfers.cancel(id)
    }

    pub fn send_file_path(&self, path: &Path) -> Result<u64, String> {
        let session = self
            .active_transfer_session()
            .ok_or_else(|| "no active session".to_string())?;
        self.transfers
            .send_path(session, path)
            .map_err(|err| err.to_string())
    }

    /// SAF documents arrive as detached file descriptors (no temp copy).
    #[cfg(unix)]
    pub fn send_file_descriptor(&self, fd: i32, name: &str) -> Result<u64, String> {
        use std::os::unix::io::FromRawFd;
        let session = self
            .active_transfer_session()
            .ok_or_else(|| "no active session".to_string())?;
        // SAFETY: Kotlin detaches the descriptor and transfers ownership here.
        let file = unsafe { std::fs::File::from_raw_fd(fd) };
        self.transfers
            .send_file(session, name, file)
            .map_err(|err| err.to_string())
    }

    #[cfg(not(unix))]
    pub fn send_file_descriptor(&self, _fd: i32, _name: &str) -> Result<u64, String> {
        Err("file descriptors are only supported on Android".to_string())
    }

    pub fn current_audio(&self) -> Option<Arc<SessionAudio>> {
        let id = self.outgoing.lock().unwrap_or_else(|p| p.into_inner()).as_ref()?.id;
        self.audio.lock().unwrap_or_else(|p| p.into_inner())
            .upgrade().filter(|audio| audio.id() == id && !audio.closed())
    }

    pub fn audio_for(&self, id: u64) -> Option<Arc<SessionAudio>> {
        self.current_audio().filter(|audio| audio.id() == id)
    }

    pub fn push(&self, event: Event) {
        self.events.push(&event);
    }

    /// Attach the Keystore/SharedPreferences store used to persist direct
    /// socket hints across Android process restarts.
    pub fn attach_hint_store(self: &Arc<Self>, store: Arc<dyn SecretStore>) {
        let loaded = store
            .load(HINTS_SECRET_NAME)
            .ok()
            .flatten()
            .map(|bytes| parse_hints(&String::from_utf8_lossy(&bytes)))
            .unwrap_or_default();
        {
            let mut guard = self.viewer_hints.lock().unwrap_or_else(|p| p.into_inner());
            for (peer, addrs) in loaded {
                guard.entry(peer).or_default().extend(addrs);
            }
        }
        *self.hint_store.lock().unwrap_or_else(|p| p.into_inner()) = Some(store);
    }

    /// Replace hints for `peer` (merged with existing, RNDIS-prioritized,
    /// deduplicated and persisted).
    pub fn set_viewer_hints(&self, peer: EndpointId, addrs: Vec<SocketAddr>) {
        let mut merged = {
            let guard = self.viewer_hints.lock().unwrap_or_else(|p| p.into_inner());
            guard.get(&peer).cloned().unwrap_or_default()
        };
        for addr in addrs {
            if !merged.contains(&addr) {
                merged.push(addr);
            }
        }
        rustmote_transport::discovery::prioritize_direct_addrs(&mut merged);
        merged.dedup();
        if merged.is_empty() {
            return;
        }
        let snapshot = {
            let mut guard = self.viewer_hints.lock().unwrap_or_else(|p| p.into_inner());
            guard.insert(peer, merged);
            guard.clone()
        };
        let store = self
            .hint_store
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        if let Some(store) = store {
            let _ = store.store(HINTS_SECRET_NAME, format_hints(&snapshot).as_bytes());
        }
    }

    /// Add any currently reachable USB RNDIS direct candidates (e.g. USB
    /// tethering plugged in after pairing) using the known host port.
    pub fn refresh_rndis_hints(&self, peer: &EndpointId) {
        let existing = self.viewer_hints(peer);
        let local = rustmote_transport::discovery::detect_usb_rndis_ipv4();
        let refreshed = refresh_rndis_candidates(&existing, local);
        if refreshed != existing {
            self.set_viewer_hints(*peer, refreshed);
        }
    }

    pub fn viewer_hints(&self, peer: &EndpointId) -> Vec<SocketAddr> {
        self.viewer_hints
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .get(peer)
            .cloned()
            .unwrap_or_default()
    }

    /// Gracefully send `VirtualDisplayStop`, waiting for the session loop to
    /// flush it to the QUIC stream (bounded by `timeout`).
    pub fn send_virtual_display_stop_flushed(&self, timeout: Duration) -> bool {
        let (ack_tx, ack_rx) = std::sync::mpsc::sync_channel(1);
        *self.stop_ack.lock().unwrap_or_else(|p| p.into_inner()) = Some(ack_tx);
        if !self.send_control(ControlMsg::VirtualDisplayStop) {
            self.stop_ack.lock().unwrap_or_else(|p| p.into_inner()).take();
            return false;
        }
        let flushed = ack_rx.recv_timeout(timeout).is_ok();
        self.stop_ack.lock().unwrap_or_else(|p| p.into_inner()).take();
        flushed
    }

    pub fn ack_virtual_display_stop(&self) {
        if let Some(ack) = self
            .stop_ack
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = ack.send(());
        }
    }

    pub fn send_control(&self, msg: ControlMsg) -> bool {
        let guard = self.outgoing.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .is_some_and(|out| out.control_tx.send(msg).is_ok())
    }

    /// Queue one clipboard payload on the active session (viewer or host).
    /// Empty/oversized payloads are rejected before touching the control stream.
    pub fn send_clipboard_text(&self, text: &str) -> Result<(), String> {
        if text.is_empty() {
            return Err("clipboard is empty".to_string());
        }
        if text.len() > MAX_CLIPBOARD_BYTES {
            return Err(format!(
                "clipboard too large: {} bytes (limit {MAX_CLIPBOARD_BYTES})",
                text.len()
            ));
        }
        let guard = self.outgoing.lock().unwrap_or_else(|p| p.into_inner());
        let Some(out) = guard.as_ref() else {
            return Err("no active session".to_string());
        };
        let seq = self.clipboard_seq.fetch_add(1, Ordering::Relaxed) + 1;
        out.control_tx
            .send(ControlMsg::ClipboardText {
                seq,
                utf8: text.to_string(),
            })
            .map_err(|_| "session closed".to_string())
    }

    pub fn next_request_id(&self) -> u64 {
        self.next_request_id.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub fn next_batch_seq(&self) -> u64 {
        self.next_batch_seq.fetch_add(1, Ordering::Relaxed) + 1
    }

    fn outgoing_frame_sender(&self) -> Option<(u64, mpsc::Sender<EncodedFrame>)> {
        let guard = self.outgoing.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .as_ref()
            .and_then(|out| out.frame_tx.clone().map(|tx| (out.id, tx)))
    }

    /// Claim the single projection and audio slot atomically. Two concurrent
    /// handshakes must never replace a projection that another peer owns.
    fn claim_session(&self, outgoing: Outgoing, audio: &Arc<SessionAudio>) -> bool {
        let mut slot = self.outgoing.lock().unwrap_or_else(|p| p.into_inner());
        if slot.is_some() {
            outgoing.close("Android session busy");
            return false;
        }
        *self.audio.lock().unwrap_or_else(|p| p.into_inner()) = Arc::downgrade(audio);
        *slot = Some(outgoing);
        true
    }

    #[cfg(test)]
    fn set_outgoing(&self, outgoing: Outgoing) {
        let previous = self
            .outgoing
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .replace(outgoing);
        if let Some(old) = previous {
            old.close("replaced");
        }
    }

    /// Clear the outgoing session only when `id` is still the active one.
    ///
    /// Returns whether `id` was active; callers emit `Session::Disconnected`
    /// only on `true` so a replaced session's teardown cannot kill the new one.
    pub fn clear_outgoing(&self, id: u64) -> bool {
        let mut guard = self.outgoing.lock().unwrap_or_else(|p| p.into_inner());
        let was_active = guard.as_ref().is_some_and(|out| out.id == id);
        if was_active {
            guard.take();
        }
        if was_active {
            let mut csd = self.pending_csd.lock().unwrap_or_else(|p| p.into_inner());
            if csd.as_ref().is_some_and(|(sid, _)| *sid == id) {
                *csd = None;
            }
        }
        was_active
    }

    pub fn close_session(&self, reason: &str) {
        self.close_matching(|_| true, reason);
    }

    /// End the active Android-host session with a deliberate rejection code so
    /// a PC viewer's auto-reconnect stops instead of dialing again.
    pub fn close_host_session(&self, reason: &str) -> bool {
        self.close_matching_with_code(|out| out.frame_tx.is_some(), CLOSE_DECLINED, reason)
    }

    fn close_matching(&self, matches: impl FnOnce(&Outgoing) -> bool, reason: &str) -> bool {
        self.close_matching_with_code(matches, 0, reason)
    }

    fn close_matching_with_code(
        &self,
        matches: impl FnOnce(&Outgoing) -> bool,
        code: u32,
        reason: &str,
    ) -> bool {
        let mut guard = self.outgoing.lock().unwrap_or_else(|p| p.into_inner());
        if !guard.as_ref().is_some_and(matches) { return false; }
        if let Some(old) = guard.take() {
            old.close_with_code(code, reason);
            self.push(Event::Session { kind: SESSION_DISCONNECTED, detail: String::new() });
        }
        true
    }

    /// Close the active session only if it belongs to `peer_id`.
    fn close_session_for_peer(&self, peer_id: &EndpointId) -> bool {
        self.close_matching(|out| out.peer_id.as_ref() == Some(peer_id), "revoked")
    }

    /// Replace the pending viewer frame. Any previously pending frame simply
    /// drops here; a frame already copied into the caller's buffer is owned by
    /// the caller and can never be freed underneath it.
    pub fn set_video_frame(&self, frame: rustmote_media::AssembledFrame) {
        *self.video.lock().unwrap_or_else(|p| p.into_inner()) = Some(frame);
    }

    /// Copy the pending viewer frame into `out`.
    ///
    /// Returns `Ok(None)` when no frame is pending, `Ok(Some((meta, len)))`
    /// after copying (the pending slot is consumed), or `Err(required)` when
    /// `out` is too small (the frame stays pending for a retry).
    pub fn copy_pending_frame(
        &self,
        out: &mut [u8],
    ) -> Result<Option<(VideoFrameMeta, usize)>, usize> {
        let mut guard = self.video.lock().unwrap_or_else(|p| p.into_inner());
        let Some(frame) = guard.as_ref() else {
            return Ok(None);
        };
        let len = frame.data.len();
        if out.len() < len {
            return Err(len);
        }
        out[..len].copy_from_slice(&frame.data);
        let meta = VideoFrameMeta {
            monitor_id: frame.monitor_id,
            stream_gen: frame.stream_gen,
            frame_id: frame.frame_id,
            flags: frame.flags.bits(),
            capture_ts_us: frame.capture_ts_us,
        };
        *guard = None;
        Ok(Some((meta, len)))
    }

    fn store_pending_csd(&self, session_id: u64, frame: EncodedFrame) {
        *self.pending_csd.lock().unwrap_or_else(|p| p.into_inner()) = Some((session_id, frame));
    }

    fn take_pending_csd(&self, session_id: u64) -> Option<EncodedFrame> {
        let mut guard = self.pending_csd.lock().unwrap_or_else(|p| p.into_inner());
        if guard.as_ref().is_some_and(|(sid, _)| *sid == session_id) {
            guard.take().map(|(_, frame)| frame)
        } else {
            None
        }
    }

    /// Revoke a paired peer from the persisted ACL and close its active session.
    pub fn revoke_peer(&self, peer_id: &EndpointId) -> Result<bool, rustmote_transport::TransportError> {
        let removed = {
            let mut acl = self.acl.write().unwrap_or_else(|p| p.into_inner());
            acl.revoke(peer_id)?.is_some()
        };
        self.close_session_for_peer(peer_id);
        Ok(removed)
    }

    /// Drop approval waiters whose pairing request already timed out.
    fn prune_approvals(&self) {
        self.approvals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .retain(|_, sender| !sender.is_closed());
    }

    fn clear_approvals(&self) {
        self.approvals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
    }

    pub fn set_host_display(&self, display: HostDisplay) -> Option<ControlMsg> {
        *self
            .host_display
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(display);
        self.host_display_msg()
    }

    pub fn host_display_msg(&self) -> Option<ControlMsg> {
        let guard = self
            .host_display
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let display = guard.as_ref()?;
        Some(display_topology_msg(display))
    }
}

pub fn display_topology_msg(display: &HostDisplay) -> ControlMsg {
    let width = display.width.clamp(2, 16_384);
    let height = display.height.clamp(2, 16_384);
    ControlMsg::DisplayTopology {
        monitors: vec![rustmote_proto::MonitorInfo {
            monitor_id: ANDROID_HOST_MONITOR_ID,
            name: "Android Screen".to_string(),
            x: 0,
            y: 0,
            width,
            height,
            dpi_scale: if display.dpi_scale.is_finite() {
                display.dpi_scale.clamp(0.5, 8.0)
            } else {
                1.0
            },
            refresh_mhz: display.refresh_mhz.clamp(1, 240_000),
            is_primary: true,
            is_virtual: false,
        }],
        active_monitor_id: ANDROID_HOST_MONITOR_ID,
    }
}

/// Tracks `stream_gen` and frame ids for the Android host encoder.
///
/// `stream_gen` increments on every resolution or rotation change so stale
/// pre-resize/pre-rotation datagrams are dropped by the reassembler.
#[derive(Debug, Default)]
pub struct HostStreamState {
    last: Option<(u32, u32, u16)>,
    stream_gen: u8,
    frame_id: u32,
}

impl HostStreamState {
    /// Observe encoder dimensions/rotation; returns true when the epoch advanced.
    pub fn observe(&mut self, width: u32, height: u32, rotation_deg: u16) -> bool {
        let next = (width, height, rotation_deg);
        if self.last == Some(next) {
            return false;
        }
        self.last = Some(next);
        self.stream_gen = self.stream_gen.wrapping_add(1);
        if self.stream_gen == 0 {
            self.stream_gen = 1;
        }
        true
    }

    #[must_use]
    pub fn stream_gen(&self) -> u8 {
        self.stream_gen
    }

    pub fn next_frame_id(&mut self) -> u32 {
        self.frame_id = self.frame_id.wrapping_add(1);
        self.frame_id
    }
}

/// Viewer-side SPS dimension tracking keyed by `stream_gen`.
#[derive(Debug, Default)]
pub struct ViewerVideoState {
    dims: Option<(u8, u16, u16)>,
}

impl ViewerVideoState {
    pub fn reset(&mut self) {
        self.dims = None;
    }

    /// Returns the new dimensions when the SPS reports a change worth notifying.
    pub fn observe(&mut self, stream_gen: u8, access_unit: &[u8]) -> Option<(u16, u16)> {
        let (width, height) = sps::access_unit_dimensions(access_unit)?;
        if self.dims == Some((stream_gen, width, height)) {
            return None;
        }
        self.dims = Some((stream_gen, width, height));
        Some((width, height))
    }
}

// ---------------------------------------------------------------------------
// App bridge
// ---------------------------------------------------------------------------

struct HostRuntime {
    router: Arc<Router>,
    pairing: Arc<PairingHost>,
    server: Arc<SessionServer>,
}

pub struct AppBridge {
    runtime: tokio::runtime::Runtime,
    shared: Arc<Shared>,
    device_name: String,
    secret: SecretKey,
    store: Arc<dyn SecretStore>,
    relay: Mutex<RelayConfig>,
    network_change: Mutex<()>,
    endpoint: Mutex<Option<Arc<RustmoteEndpoint>>>,
    host: Mutex<Option<HostRuntime>>,
    viewer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
}

impl AppBridge {
    pub fn new(device_name: String, store: Arc<dyn SecretStore>) -> Result<Self, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("rustmote-bridge")
            .enable_all()
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;
        let secret = load_or_create_device_secret(store.as_ref())
            .map_err(|e| format!("load device key: {e}"))?;
        let acl = AclStore::with_secret_store(store.clone(), ACL_SECRET_NAME)
            .map_err(|e| format!("load ACL: {e}"))?;
        let shared = Arc::new(Shared::new(Arc::new(RwLock::new(acl))));
        shared.attach_hint_store(store.clone());
        let relay = RelayConfig::load(store.as_ref()).map_err(|e| e.to_string())?;
        Ok(Self {
            runtime,
            shared,
            device_name,
            secret,
            store,
            relay: Mutex::new(relay),
            network_change: Mutex::new(()),
            endpoint: Mutex::new(None),
            host: Mutex::new(None),
            viewer_task: Mutex::new(None),
        })
    }

    #[must_use]
    pub fn shared(&self) -> &Arc<Shared> {
        &self.shared
    }

    #[must_use]
    pub fn endpoint_id(&self) -> String {
        self.secret.public().to_string()
    }

    pub fn list_peers(&self) -> String {
        let acl = self.shared.acl.read().unwrap_or_else(|p| p.into_inner());
        let mut peers: Vec<_> = acl.peers().filter_map(|peer| {
            let id = peer.peer_id()?;
            let name = peer.display_name.replace(char::is_control, " ");
            Some(format!("{id}\t{}\t{name}", peer.permissions.bits()))
        }).collect();
        peers.sort();
        peers.join("\n")
    }

    pub fn set_peer_permissions(&self, endpoint_id: &str, bits: u8) -> Result<(), String> {
        let id = endpoint_id.parse().map_err(|_| "invalid peer endpoint id")?;
        let perms = PeerPermissions::from_bits(bits);
        let server = self.host.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|h| h.server.clone());
        let changed = if let Some(server) = server {
            server.set_permissions(&id, perms)
        } else {
            self.shared.acl.write().unwrap_or_else(|p| p.into_inner()).set_permissions(&id, perms)
        }.map_err(|e| e.to_string())?;
        changed.then_some(()).ok_or_else(|| "peer no longer paired".to_string())
    }

    pub fn relay_setting(&self) -> String {
        self.relay.lock().unwrap_or_else(|p| p.into_inner()).setting()
    }

    /// JNI calls this on the settings worker, never on the Activity thread.
    pub fn rebind_endpoint(&self, setting: &str) -> Result<(), String> {
        let relay = RelayConfig::from_setting(setting).map_err(|e| e.to_string())?;
        let _change = self.network_change.try_lock().map_err(|_| "network settings busy")?;
        relay.save(self.store.as_ref()).map_err(|e| e.to_string())?;
        self.disconnect();
        let host = self.host.lock().unwrap_or_else(|p| p.into_inner()).take();
        let restart = host.is_some();
        self.shared.clear_approvals();
        let old = self.endpoint.lock().unwrap_or_else(|p| p.into_inner()).take();
        *self.relay.lock().unwrap_or_else(|p| p.into_inner()) = relay;
        self.runtime.block_on(async {
            if let Some(host) = host {
                host.pairing.close_window();
                let _ = host.router.shutdown().await;
            }
            if let Some(old) = old {
                old.endpoint().close().await;
            }
        });
        let endpoint = self.bind_endpoint()?;
        if restart { self.start_host_on(endpoint)?; }
        Ok(())
    }

    fn ensure_endpoint(&self) -> Result<Arc<RustmoteEndpoint>, String> {
        let _change = self.network_change.try_lock().map_err(|_| "network settings busy")?;
        self.bind_endpoint()
    }

    fn bind_endpoint(&self) -> Result<Arc<RustmoteEndpoint>, String> {
        let mut slot = self.endpoint.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(endpoint) = slot.as_ref().filter(|ep| !ep.endpoint().is_closed()) {
            return Ok(endpoint.clone());
        }
        let config = TransportConfig {
            secret_key: Some(self.secret.clone()),
            relay: self.relay.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            ..Default::default()
        };
        let endpoint = self.runtime.block_on(RustmoteEndpoint::bind(config))
            .map_err(|e| format!("bind endpoint: {e}"))?;
        let endpoint = Arc::new(endpoint);
        *slot = Some(endpoint.clone());
        Ok(endpoint)
    }

    pub fn start_host(&self) -> Result<(), String> {
        let _change = self.network_change.try_lock().map_err(|_| "network settings busy")?;
        self.start_host_on(self.bind_endpoint()?)
    }

    fn start_host_on(&self, endpoint: Arc<RustmoteEndpoint>) -> Result<(), String> {
        if self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let (approval_tx, mut approval_rx) = mpsc::channel::<PairApprovalRequest>(8);
        let pairing = Arc::new(PairingHost::new(
            endpoint.id(),
            self.device_name.clone(),
            self.shared.acl.clone(),
            Some(approval_tx),
        ));
        let capabilities = HostCapabilities::SCREEN_HOST
            .union(HostCapabilities::INPUT_HOST)
            .union(HostCapabilities::UNICODE_IME)
            .union(HostCapabilities::RAW_SCANCODE)
            .union(HostCapabilities::PRIMARY);
        let (server, mut accepted_rx) = SessionServer::new(
            self.device_name.clone(),
            OsKind::Android,
            capabilities,
            self.shared.acl.clone(),
        );
        let server = Arc::new(server);
        // `Router::spawn` uses `tokio::spawn`, which needs a runtime context
        // even when called from a non-runtime JNI thread.
        let router = {
            let _runtime_ctx = self.runtime.enter();
            Arc::new(
                Router::builder(endpoint.endpoint().clone())
                    .accept(ALPN_PAIR, pairing.clone())
                    .accept(ALPN_SESSION, server.clone())
                    .spawn(),
            )
        };
        *self.host.lock().unwrap_or_else(|p| p.into_inner()) = Some(HostRuntime {
            router,
            pairing,
            server,
        });

        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            while let Some(PairApprovalRequest { request, respond }) = approval_rx.recv().await {
                let request_id = shared.next_request_id();
                let mode = match request.mode {
                    PairModeKind::Qr => 1,
                    PairModeKind::Pin => 0,
                };
                shared.prune_approvals();
                shared
                    .approvals
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(request_id, respond);
                shared.push(Event::PairApproval {
                    request_id,
                    endpoint_id: request.endpoint_id.to_string(),
                    device_name: request.device_name,
                    sas: request.sas.0,
                    mode,
                });
            }
        });

        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            while let Some(session) = accepted_rx.recv().await {
                let shared = shared.clone();
                tokio::spawn(run_host_session(shared, session));
            }
        });

        self.shared.push(Event::State {
            state: STATE_HOSTING,
            detail: endpoint.id().to_string(),
        });
        Ok(())
    }

    pub fn stop_host(&self) {
        let host = self.host.lock().unwrap_or_else(|p| p.into_inner()).take();
        if let Some(host) = host {
            self.endpoint.lock().unwrap_or_else(|p| p.into_inner()).take();
            self.shared.clear_approvals();
            self.shared.close_session("host stopped");
            self.runtime.spawn(async move {
                host.pairing.close_window();
                let _ = host.router.shutdown().await;
            });
        }
        self.shared.push(Event::State {
            state: STATE_IDLE,
            detail: String::new(),
        });
    }

    pub fn open_pairing_window(&self) -> Result<(), String> {
        let pairing = {
            let guard = self.host.lock().unwrap_or_else(|p| p.into_inner());
            guard
                .as_ref()
                .map(|host| host.pairing.clone())
                .ok_or_else(|| "host not started".to_string())?
        };
        let endpoint = self.ensure_endpoint()?;
        let relay_url = endpoint.addr().addrs.iter().find_map(|addr| match addr {
            TransportAddr::Relay(url) => Some(url.clone()),
            _ => None,
        });
        let lan_addrs = lan_addrs(&endpoint);
        let info = pairing
            .open_window(Instant::now(), now_unix_secs(), relay_url, &lan_addrs)
            .map_err(|e| format!("open pairing window: {e}"))?;
        self.shared.push(Event::PairingWindow {
            endpoint_id: endpoint.id().to_string(),
            qr_text: info.qr_text,
            pin: info.pin,
        });
        Ok(())
    }

    pub fn close_pairing_window(&self) {
        if let Some(host) = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
        {
            host.pairing.close_window();
        }
    }

    pub fn approve_pairing(&self, request_id: u64, permissions_bits: u8) -> bool {
        let sender = self
            .shared
            .approvals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&request_id);
        let Some(sender) = sender else {
            return false;
        };
        let accepted = permissions_bits != 0;
        let decision = if accepted {
            Some(PeerPermissions::from_bits(permissions_bits))
        } else {
            None
        };
        let sent = sender.send(decision).is_ok();
        self.shared.push(Event::PairResult {
            accepted: accepted && sent,
            detail: "pairing approval".to_string(),
        });
        sent
    }

    pub fn start_pairing_pin(
        &self,
        host_endpoint_id: &str,
        pin: &str,
        device_name: &str,
    ) -> Result<(), String> {
        let host_id: EndpointId = host_endpoint_id
            .trim()
            .parse()
            .map_err(|_| "invalid host endpoint id".to_string())?;
        if pin.len() != 6 || !pin.bytes().all(|b| b.is_ascii_digit()) {
            return Err("PIN must be 6 digits".to_string());
        }
        let endpoint = self.ensure_endpoint()?;
        let device_name = self.resolve_device_name(device_name);
        self.shared.push(Event::State {
            state: STATE_CONNECTING,
            detail: host_id.to_string(),
        });
        let shared = self.shared.clone();
        let pin = pin.to_string();
        self.runtime.spawn(async move {
            let result = async {
                let addr = endpoint.peer_addr(host_id, None, &[]);
                let conn = timeout(
                    PAIR_DIAL_TIMEOUT,
                    endpoint.endpoint().connect(addr, ALPN_PAIR),
                )
                .await
                .map_err(|_| "pairing connect timed out".to_string())?
                .map_err(|e| format!("pairing connect: {e}"))?;
                let notify = shared.clone();
                let outcome = pair_with_pin(
                    &conn,
                    endpoint.id(),
                    &device_name,
                    OsKind::Android,
                    &pin,
                    move |sas| {
                        notify.push(Event::PairSas {
                            sas: sas.0,
                            mode: 0,
                        });
                    },
                )
                .await
                .map_err(|e| format!("pairing failed: {e}"))?;
                let observed: Vec<SocketAddr> = conn
                    .paths()
                    .iter()
                    .filter_map(|path| match path.remote_addr() {
                        TransportAddr::Ip(addr) if addr.is_ipv4() => Some(*addr),
                        _ => None,
                    })
                    .collect();
                if !observed.is_empty() {
                    shared.set_viewer_hints(host_id, observed);
                }
                Ok::<_, String>((outcome, host_id))
            }
            .await;
            finish_pairing(&shared, result).await;
        });
        Ok(())
    }

    pub fn start_pairing_qr(&self, qr_json: &str, device_name: &str) -> Result<(), String> {
        let payload = QrPairingPayload::decode(qr_json.trim())
            .map_err(|e| format!("invalid QR payload: {e}"))?;
        if payload.is_expired(now_unix_secs()) {
            return Err("QR pairing ticket expired; regenerate on the host".to_string());
        }
        let host_id = payload
            .host_id()
            .map_err(|e| format!("invalid QR host id: {e}"))?;
        let hints = payload.direct_addrs().map_err(|e| e.to_string())?;
        let endpoint = self.ensure_endpoint()?;
        let addr = endpoint.peer_addr(host_id, payload.relay().map_err(|e| e.to_string())?, &hints);
        self.shared.set_viewer_hints(host_id, hints);
        let device_name = self.resolve_device_name(device_name);
        self.shared.push(Event::State {
            state: STATE_CONNECTING,
            detail: host_id.to_string(),
        });
        let shared = self.shared.clone();
        self.runtime.spawn(async move {
            let result = async {
                let conn = timeout(
                    PAIR_DIAL_TIMEOUT,
                    endpoint.endpoint().connect(addr, ALPN_PAIR),
                )
                .await
                .map_err(|_| "pairing connect timed out".to_string())?
                .map_err(|e| format!("pairing connect: {e}"))?;
                let notify = shared.clone();
                let outcome = pair_with_qr(
                    &conn,
                    endpoint.id(),
                    &device_name,
                    OsKind::Android,
                    &payload,
                    move |sas| {
                        notify.push(Event::PairSas {
                            sas: sas.0,
                            mode: 1,
                        });
                    },
                )
                .await
                .map_err(|e| format!("pairing failed: {e}"))?;
                Ok::<_, String>((outcome, host_id))
            }
            .await;
            finish_pairing(&shared, result).await;
        });
        Ok(())
    }

    pub fn connect(&self, peer_endpoint_id: &str, device_name: &str) -> Result<(), String> {
        let peer_id: EndpointId = peer_endpoint_id
            .trim()
            .parse()
            .map_err(|_| "invalid peer endpoint id".to_string())?;
        // USB tethering may have been plugged in after pairing; enrich hints
        // with RNDIS-subnet candidates using the known host port.
        self.shared.refresh_rndis_hints(&peer_id);
        let paired = {
            let acl = self.shared.acl.read().unwrap_or_else(|p| p.into_inner());
            acl.contains(&peer_id)
        };
        if !paired {
            return Err("peer is not paired".to_string());
        }
        let endpoint = self.ensure_endpoint()?;
        let device_name = self.resolve_device_name(device_name);
        self.shared.push(Event::State {
            state: STATE_CONNECTING,
            detail: peer_id.to_string(),
        });
        // Cancel any previous in-flight dial before starting a new one.
        self.abort_viewer_task();
        let shared = self.shared.clone();
        let handle = self.runtime.spawn(async move {
            run_viewer_session(shared, endpoint, peer_id, device_name).await;
        });
        *self
            .viewer_task
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    fn abort_viewer_task(&self) {
        let handle = self
            .viewer_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if let Some(handle) = handle {
            handle.abort();
        }
    }

    pub fn disconnect(&self) {
        // Cancel a dial/handshake still in progress, not just an established session.
        self.abort_viewer_task();
        self.shared.close_session("disconnect");
        self.shared.push(Event::State {
            state: STATE_DISCONNECTED,
            detail: "disconnect".to_string(),
        });
    }

    /// Graceful ExtendStop path: flush `VirtualDisplayStop` on the QUIC stream
    /// (bounded 200 ms) before aborting the session task.
    pub fn disconnect_gracefully(&self) {
        let _ = self
            .shared
            .send_virtual_display_stop_flushed(Duration::from_millis(200));
        self.disconnect();
    }

    /// Revoke a paired peer from the persisted ACL and drop any active session.
    pub fn revoke_peer(&self, endpoint_id: &str) -> Result<(), String> {
        let peer_id: EndpointId = endpoint_id
            .trim()
            .parse()
            .map_err(|_| "invalid peer endpoint id".to_string())?;
        let server = self.host.lock().unwrap_or_else(|p| p.into_inner()).as_ref().map(|h| h.server.clone());
        if let Some(server) = server {
            server.revoke_peer(&peer_id).map_err(|err| format!("revoke peer: {err}"))?;
            self.shared.close_session_for_peer(&peer_id);
        } else {
            self.shared.revoke_peer(&peer_id).map_err(|err| format!("revoke peer: {err}"))?;
        }
        Ok(())
    }

    pub fn report_display(
        &self,
        width: u32,
        height: u32,
        dpi_scale: f32,
        refresh_mhz: u32,
        rotation_deg: u16,
    ) {
        let msg = self.shared.set_host_display(HostDisplay {
            width,
            height,
            dpi_scale,
            refresh_mhz,
            rotation_deg,
        });
        let projecting = self.shared.host_display_msg().is_some();
        self.shared.set_transfer_projection(projecting);
        if let Some(msg) = msg {
            self.shared.send_control(msg);
        }
    }

    pub fn host_capture_stopped(&self, session_id: u64) {
        self.shared.set_transfer_projection(false);
        self.shared.close_matching(|out| out.id == session_id && out.frame_tx.is_some(), "capture stopped");
    }

    pub fn disconnect_host_session(&self) -> bool {
        self.shared.close_host_session("disconnected by host")
    }

    pub fn send_clipboard_text(&self, text: &str) -> Result<(), String> {
        self.shared.send_clipboard_text(text)
    }

    /// Queue one Annex-B access unit from the Android `MediaCodec` encoder.
    ///
    /// Full-frame channels drop non-config frames (the viewer's PLI recovers),
    /// but a codec-config (SPS/PPS) sample is cached for the session instead of
    /// being silently lost, so the next IDR never carries stale parameter sets.
    #[allow(clippy::too_many_arguments)]
    pub fn send_access_unit(
        &self,
        projection_session: u64,
        data: Vec<u8>,
        width: u32,
        height: u32,
        rotation_deg: u16,
        capture_ts_us: u64,
        flags: u8,
    ) -> Result<(), String> {
        let Some((session_id, sender)) = self.shared.outgoing_frame_sender() else {
            return Err("no active host session".to_string());
        };
        if session_id != projection_session {
            return Err("stale screen projection".to_string());
        }
        let is_config = flags & MEDIA_CODEC_FLAG_CODEC_CONFIG != 0
            || !split_annex_b(&data)
                .iter()
                .any(|nal| matches!(nal_unit_type(nal), Some(1..=5)));
        let frame = EncodedFrame {
            data,
            width,
            height,
            rotation_deg,
            capture_ts_us,
            flags,
        };
        match sender.try_send(frame) {
            Ok(()) => Ok(()),
            Err(mpsc::error::TrySendError::Full(frame)) if is_config => {
                self.shared.store_pending_csd(session_id, frame);
                Ok(())
            }
            Err(_) => Err("video frame queue full or closed".to_string()),
        }
    }

    pub fn send_select_monitor(
        &self,
        monitor_id: u8,
        max_width: u16,
        max_height: u16,
        target_fps: u16,
    ) -> bool {
        self.shared.send_control(ControlMsg::SelectMonitor {
            monitor_id,
            max_width,
            max_height,
            target_fps,
        })
    }

    pub fn send_bitrate_hint(
        &self,
        monitor_id: u8,
        target_kbps: u32,
        rtt_us: u32,
        loss_ppm: u32,
    ) -> bool {
        self.shared.send_control(ControlMsg::BitrateHint {
            monitor_id,
            target_kbps,
            rtt_us,
            loss_ppm,
        })
    }

    /// Request (or renegotiate) the host's virtual display for Extended Display.
    #[allow(clippy::too_many_arguments)]
    pub fn send_virtual_display_request(
        &self,
        width: u16,
        height: u16,
        refresh_mhz: u32,
        dpi_scale: f32,
        orientation: u8,
        position_hint: Option<PositionHint>,
    ) -> bool {
        let orientation = match orientation {
            0 => Orientation::Landscape,
            1 => Orientation::Portrait,
            2 => Orientation::LandscapeFlipped,
            _ => Orientation::PortraitFlipped,
        };
        self.shared
            .send_control(ControlMsg::VirtualDisplayRequest {
                width,
                height,
                refresh_mhz,
                dpi_scale,
                orientation,
                position_hint,
            })
    }

    /// Graceful ExtendStop: the host removes the virtual display immediately.
    pub fn send_virtual_display_stop(&self) -> bool {
        self.shared.send_control(ControlMsg::VirtualDisplayStop)
    }

    pub fn send_pli(&self, monitor_id: u8, last_good_frame_id: u32) -> bool {
        self.shared.send_control(ControlMsg::PliRequest {
            monitor_id,
            last_good_frame_id,
        })
    }

    pub fn send_input_events(&self, events: Vec<rustmote_proto::InputEvent>) -> bool {
        if events.is_empty() {
            return true;
        }
        self.shared.send_control(ControlMsg::InputBatch {
            seq: self.shared.next_batch_seq(),
            events,
        })
    }

    fn resolve_device_name(&self, requested: &str) -> String {
        if requested.trim().is_empty() {
            self.device_name.clone()
        } else {
            requested.trim().to_string()
        }
    }
}

async fn finish_pairing(
    shared: &Shared,
    result: Result<(rustmote_transport::PairOutcome, EndpointId), String>,
) {
    match result {
        Ok((outcome, host_id)) => {
            // Keystore/SharedPreferences persistence must not run on a Tokio worker.
            let acl = shared.acl.clone();
            let peer = outcome.peer;
            let stored = tokio::task::spawn_blocking(move || {
                let mut acl = acl.write().unwrap_or_else(|p| p.into_inner());
                acl.allow(peer)
            })
            .await
            .map_err(|err| rustmote_transport::TransportError::SecretStore(format!("join: {err}")))
            .and_then(|result| result);
            match stored {
                Ok(()) => {
                    shared.push(Event::PairResult {
                        accepted: true,
                        detail: host_id.to_string(),
                    });
                    shared.push(Event::State {
                        state: STATE_IDLE,
                        detail: host_id.to_string(),
                    });
                }
                Err(err) => {
                    shared.push(Event::PairResult {
                        accepted: false,
                        detail: format!("persist ACL: {err}"),
                    });
                    shared.push(Event::Error {
                        code: 10,
                        detail: format!("persist ACL: {err}"),
                    });
                }
            }
        }
        Err(err) => {
            shared.push(Event::PairResult {
                accepted: false,
                detail: err.clone(),
            });
            shared.push(Event::Error {
                code: 11,
                detail: err,
            });
        }
    }
}

fn lan_addrs(endpoint: &RustmoteEndpoint) -> Vec<SocketAddr> {
    let local_ip = detect_local_ipv4();
    let mut out = Vec::new();
    for addr in endpoint.endpoint().bound_sockets() {
        if let SocketAddr::V4(v4) = addr {
            let ip = if v4.ip().is_unspecified() {
                local_ip
            } else {
                Some(*v4.ip())
            };
            out.extend(rustmote_transport::discovery::local_direct_candidates(
                v4.port(),
                ip,
            ));
        }
    }
    rustmote_transport::discovery::prioritize_direct_addrs(&mut out);
    out.dedup();
    out
}

fn format_hints(map: &HashMap<EndpointId, Vec<SocketAddr>>) -> String {
    let mut peers: Vec<_> = map.iter().collect();
    peers.sort_by_key(|(peer, _)| peer.to_string());
    let mut out = String::new();
    for (peer, addrs) in peers {
        out.push_str(&peer.to_string());
        for addr in addrs {
            out.push(' ');
            out.push_str(&addr.to_string());
        }
        out.push('\n');
    }
    out
}

fn parse_hints(text: &str) -> HashMap<EndpointId, Vec<SocketAddr>> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let Some(peer) = parts.next().and_then(|raw| raw.parse::<EndpointId>().ok()) else {
            continue;
        };
        let addrs: Vec<SocketAddr> = parts.filter_map(|raw| raw.parse().ok()).collect();
        if !addrs.is_empty() {
            map.insert(peer, addrs);
        }
    }
    map
}

fn refresh_rndis_candidates(
    existing: &[SocketAddr],
    local_rndis: Option<Ipv4Addr>,
) -> Vec<SocketAddr> {
    let Some(local) = local_rndis else {
        return existing.to_vec();
    };
    let o = local.octets();
    if !(o[0] == 192 && o[1] == 168 && matches!(o[2], 42 | 44 | 137)) {
        return existing.to_vec();
    }
    let Some(port) = existing.iter().find_map(|addr| match addr {
        SocketAddr::V4(v4) => Some(v4.port()),
        _ => None,
    }) else {
        return existing.to_vec();
    };
    let mut out = existing.to_vec();
    for host in [1u8, 2u8, 129u8] {
        let candidate = SocketAddr::from(([192, 168, o[2], host], port));
        if !out.contains(&candidate) {
            out.push(candidate);
        }
    }
    rustmote_transport::discovery::prioritize_direct_addrs(&mut out);
    out
}

fn detect_local_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

pub(crate) fn now_unix_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

// ---------------------------------------------------------------------------
// Host session loop (PC viewer -> Android host)
// ---------------------------------------------------------------------------

/// Translate one inbound host-side control message into bridge events (and an
/// optional immediate reply such as `HeartbeatAck`).
pub fn handle_host_control(
    shared: &Shared,
    guard: &SessionPermissionGuard,
    msg: ControlMsg,
) -> Option<ControlMsg> {
    if let ControlMsg::Heartbeat { ts_us } = msg {
        return Some(ControlMsg::HeartbeatAck { echo_ts_us: ts_us });
    }
    if guard.check_control_permission(&msg).is_err() {
        shared.push(Event::Error {
            code: 1,
            detail: "permission denied".to_string(),
        });
        return None;
    }
    match msg {
        ControlMsg::SelectMonitor {
            monitor_id,
            max_width,
            max_height,
            target_fps,
        } => {
            shared.push(Event::CaptureRequest {
                monitor_id,
                max_width,
                max_height,
                target_fps,
            });
        }
        ControlMsg::PliRequest {
            monitor_id,
            last_good_frame_id,
        } => {
            shared.push(Event::Pli {
                monitor_id,
                last_good_frame_id,
            });
        }
        ControlMsg::BitrateHint {
            monitor_id,
            target_kbps,
            rtt_us,
            loss_ppm,
        } => {
            shared.push(Event::Bitrate {
                monitor_id,
                target_kbps,
                rtt_us,
                loss_ppm,
            });
        }
        ControlMsg::InputBatch { seq, events } => {
            shared.push(Event::InputBatch { seq, events });
        }
        ControlMsg::ClipboardText { seq, utf8 } => {
            shared.push(Event::Clipboard { seq, text: utf8 });
        }
        _ => {}
    }
    None
}

/// Stable wire code for `TransferState`, decoded by Kotlin `TransferRow`.
fn transfer_state_code(state: rustmote_transport::file_transfer::TransferState) -> u8 {
    use rustmote_transport::file_transfer::TransferState as State;
    match state {
        State::Hashing => 0,
        State::Confirm => 1,
        State::Waiting => 2,
        State::Transferring => 3,
        State::Saving => 4,
        State::Complete => 5,
        State::Failed => 6,
        State::Cancelled => 7,
    }
}

async fn run_host_session(shared: Arc<Shared>, session: AcceptedSession) {
    let peer_name = session.peer.display_name.clone();
    let peer_id = session.peer.peer_id();
    let guard = session.permission_guard();
    let io = session.io;
    let (mut tx, mut rx, dgrams) = io.into_split();
    let conn = tx.connection().clone();
    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let mut pump = DatagramPump::start(SessionRole::Host, session.peer_capabilities, guard.clone(),
        dgrams.clone(), control_tx.clone());
    let (frame_tx, mut frame_rx) = mpsc::channel::<EncodedFrame>(2);
    let (close_tx, mut close_rx) = watch::channel(false);
    let session_id = pump.audio.id();
    if !shared.claim_session(Outgoing {
        id: session_id,
        peer_id,
        control_tx,
        frame_tx: Some(frame_tx),
        close_tx,
        conn: Some(conn.clone()),
    }, &pump.audio) { return; }
    let _transfer = shared.attach_transfers(
        session_id,
        conn.clone(),
        guard.clone(),
        session.peer_capabilities,
        ReceivePolicy::AndroidHost,
    );
    shared.set_transfer_projection(shared.host_display_msg().is_some());
    shared.push(Event::Session {
        kind: SESSION_CONNECTED,
        detail: peer_name.clone(),
    });
    shared.push(Event::State {
        state: STATE_CONNECTED,
        detail: peer_name,
    });
    if let Some(msg) = shared.host_display_msg() {
        let _ = tx.send_control(&msg).await;
    }

    let mut packetizer = VideoPacketizer::new();
    if let Some(max) = dgrams.max_datagram_size() {
        packetizer.set_max_datagram_size(max);
    }
    let mut stream = HostStreamState::default();
    let mut send_error_reported = false;

    loop {
        // Apply cached codec-config (SPS/PPS) that arrived while the frame
        // channel was full, before the next IDR access unit is packetized.
        if let Some(csd) = shared.take_pending_csd(session_id) {
            if stream.observe(csd.width, csd.height, csd.rotation_deg) {
                shared.push(Event::VideoConfig {
                    monitor_id: ANDROID_HOST_MONITOR_ID,
                    stream_gen: stream.stream_gen(),
                    width: u16::try_from(csd.width).unwrap_or(u16::MAX),
                    height: u16::try_from(csd.height).unwrap_or(u16::MAX),
                });
            }
            packetizer.observe_access_unit(&csd.data);
        }
        tokio::select! {
            biased;
            _ = close_rx.changed() => break,
            Some(msg) = control_rx.recv() => {
                let is_stop = matches!(msg, ControlMsg::VirtualDisplayStop);
                if tx.send_control(&msg).await.is_err() {
                    if is_stop {
                        shared.ack_virtual_display_stop();
                    }
                    break;
                }
                if is_stop {
                    shared.ack_virtual_display_stop();
                }
            }
            ctrl = rx.recv_control() => {
                match ctrl {
                    Ok(msg) => {
                        if pump.audio.handle_control(&msg) { continue; }
                        if let Some(reply) = handle_host_control(&shared, &guard, msg) {
                            if tx.send_control(&reply).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            Some(frame) = frame_rx.recv() => {
                if frame.data.is_empty() || !guard.has_permission(PeerPermissions::VIEW_SCREEN) {
                    continue;
                }
                if stream.observe(frame.width, frame.height, frame.rotation_deg) {
                    shared.push(Event::VideoConfig {
                        monitor_id: ANDROID_HOST_MONITOR_ID,
                        stream_gen: stream.stream_gen(),
                        width: u16::try_from(frame.width).unwrap_or(u16::MAX),
                        height: u16::try_from(frame.height).unwrap_or(u16::MAX),
                    });
                }
                let has_vcl = split_annex_b(&frame.data)
                    .iter()
                    .any(|nal| matches!(nal_unit_type(nal), Some(1..=5)));
                if !has_vcl {
                    // Parameter-set-only sample: cache SPS/PPS for the next IDR.
                    packetizer.observe_access_unit(&frame.data);
                    continue;
                }
                if let Some(max) = dgrams.max_datagram_size() {
                    if max != packetizer.max_datagram_size() {
                        packetizer.set_max_datagram_size(max);
                    }
                }
                let frame_id = stream.next_frame_id();
                match packetizer.packetize_access_unit(
                    &frame.data,
                    ANDROID_HOST_MONITOR_ID,
                    stream.stream_gen(),
                    frame_id,
                    frame.capture_ts_us,
                ) {
                    Ok(datagrams) => {
                        for d in datagrams {
                            if let Err(err) = dgrams.try_send_datagram(&d.header, &d.payload) {
                                if !send_error_reported {
                                    send_error_reported = true;
                                    shared.push(Event::Error {
                                        code: 3,
                                        detail: format!("video datagram send: {err}"),
                                    });
                                }
                                break;
                            }
                        }
                    }
                    Err(err) => {
                        shared.push(Event::Error {
                            code: 4,
                            detail: format!("packetize: {err}"),
                        });
                    }
                }
            }
            _ = pump.recv() => break,
        }
    }

    let was_active = shared.clear_outgoing(session_id);
    if !*close_rx.borrow() {
        conn.close(VarInt::from_u32(0), b"closed");
    }
    if was_active {
        shared.push(Event::Session {
            kind: SESSION_DISCONNECTED,
            detail: String::new(),
        });
        shared.push(Event::State {
            state: STATE_IDLE,
            detail: String::new(),
        });
    }
}

// ---------------------------------------------------------------------------
// Viewer session loop (Android viewer -> PC host)
// ---------------------------------------------------------------------------

fn handle_viewer_control(shared: &Shared, msg: ControlMsg) -> Option<ControlMsg> {
    match msg {
        ControlMsg::DisplayTopology {
            monitors,
            active_monitor_id,
        } => {
            shared.push(Event::Topology {
                generation: 0,
                active_monitor_id,
                monitors,
            });
            None
        }
        ControlMsg::Heartbeat { ts_us } => Some(ControlMsg::HeartbeatAck { echo_ts_us: ts_us }),
        ControlMsg::ClipboardText { seq, utf8 } => {
            shared.push(Event::Clipboard { seq, text: utf8 });
            None
        }
        ControlMsg::VirtualDisplayAck {
            monitor_id,
            actual_width,
            actual_height,
            actual_refresh_mhz,
            error,
        } => {
            shared.push(Event::VirtualDisplayAck {
                monitor_id,
                actual_width,
                actual_height,
                actual_refresh_mhz,
                error,
            });
            None
        }
        _ => None,
    }
}

/// Reassemble one inbound video/cursor datagram into events / the video slot.
pub fn handle_viewer_datagram(
    shared: &Shared,
    reassembler: &mut FrameReassembler,
    state: &mut ViewerVideoState,
    control_tx: &mpsc::UnboundedSender<ControlMsg>,
    datagram: Datagram,
    now: Instant,
) -> PushOutcome {
    let header = datagram.header;
    match header.kind {
        DatagramKind::VideoChunk | DatagramKind::VideoFec => {
            let mut outcome = reassembler.push(datagram, now);
            if outcome.flush_decoder {
                state.reset();
                let stream_gen = reassembler.active_stream_gen().unwrap_or(0);
                shared.push(Event::VideoConfig {
                    monitor_id: header.monitor_id,
                    stream_gen,
                    width: 0,
                    height: 0,
                });
            }
            if let Some(pli) = &outcome.pli {
                let _ = control_tx.send(ControlMsg::PliRequest {
                    monitor_id: pli.monitor_id,
                    last_good_frame_id: pli.last_good_frame_id,
                });
            }
            if let Some(frame) = outcome.frame.take() {
                if let Some((width, height)) = state.observe(frame.stream_gen, &frame.data) {
                    shared.push(Event::VideoConfig {
                        monitor_id: frame.monitor_id,
                        stream_gen: frame.stream_gen,
                        width,
                        height,
                    });
                }
                shared.set_video_frame(frame);
            }
            outcome
        }
        DatagramKind::CursorPos => {
            if let Ok(pos) = CursorPosPayload::decode(&datagram.payload) {
                shared.push(Event::CursorPos {
                    monitor_id: header.monitor_id,
                    x_norm: pos.x_norm,
                    y_norm: pos.y_norm,
                });
            }
            PushOutcome::default()
        }
        _ => PushOutcome::default(),
    }
}

/// Human-readable reason for a permanent auth/permission close code.
///
/// Only permanent codes are mapped to a non-empty session-disconnect detail;
/// transient transport losses keep the empty detail so the Android viewer
/// retries them with backoff.
fn permanent_close_detail(code: VarInt) -> Option<&'static str> {
    if code == VarInt::from_u32(CLOSE_NOT_PAIRED) {
        Some("Host rejected the session: this device is not paired")
    } else if code == VarInt::from_u32(CLOSE_REVOKED) {
        Some("Host revoked access for this device")
    } else if code == VarInt::from_u32(CLOSE_DECLINED) {
        Some("Host declined or ended the session")
    } else {
        None
    }
}

fn permanent_close_reason(conn: &Connection) -> Option<&'static str> {
    match conn.close_reason() {
        Some(ConnectionError::ApplicationClosed(reason)) => {
            permanent_close_detail(reason.error_code)
        }
        _ => None,
    }
}

async fn run_viewer_session(
    shared: Arc<Shared>,
    endpoint: Arc<RustmoteEndpoint>,
    peer_id: EndpointId,
    device_name: String,
) {
    let fail = |shared: &Shared, detail: String| {
        shared.push(Event::Error {
            code: 20,
            detail: detail.clone(),
        });
        shared.push(Event::State {
            state: STATE_DISCONNECTED,
            detail,
        });
    };
    let reject = |shared: &Shared, detail: &str| {
        // A non-empty Session detail tells the Android viewer this close is a
        // permanent rejection, so ReconnectPolicy stops instead of retrying.
        shared.push(Event::Session {
            kind: SESSION_DISCONNECTED,
            detail: detail.to_string(),
        });
        fail(shared, detail.to_string());
    };

    let addr = endpoint.peer_addr(peer_id, None, &shared.viewer_hints(&peer_id));
    let conn = match timeout(
        SESSION_DIAL_TIMEOUT,
        endpoint.endpoint().connect(addr, ALPN_SESSION),
    )
    .await
    {
        Ok(Ok(conn)) => conn,
        Ok(Err(err)) => {
            fail(&shared, format!("session connect: {err}"));
            return;
        }
        Err(_) => {
            fail(&shared, "session connect timed out".to_string());
            return;
        }
    };
    let mut io = match SessionIo::open_client(conn.clone()).await {
        Ok(io) => io,
        Err(err) => {
            if let Some(reason) = permanent_close_reason(&conn) {
                reject(&shared, reason);
            } else {
                fail(&shared, format!("open control stream: {err}"));
            }
            return;
        }
    };
    let hello = ControlMsg::Hello {
        proto_version: PROTO_VERSION,
        device_name,
        os_kind: OsKind::Android,
        capabilities: HostCapabilities::PRIMARY,
    };
    if let Err(err) = io.send_control(&hello).await {
        if let Some(reason) = permanent_close_reason(&conn) {
            reject(&shared, reason);
        } else {
            fail(&shared, format!("send hello: {err}"));
        }
        return;
    }
    let (peer_name, host_caps) = match timeout(HANDSHAKE_READ_TIMEOUT, io.recv_control()).await {
        Ok(Ok(ControlMsg::Hello {
            device_name: host_name,
            capabilities,
            ..
        })) => (host_name, capabilities),
        Ok(Ok(_)) => {
            fail(&shared, "host did not send Hello".to_string());
            return;
        }
        Ok(Err(err)) => {
            if let Some(reason) = permanent_close_reason(&conn) {
                reject(&shared, reason);
            } else {
                fail(&shared, format!("session handshake: {err}"));
            }
            return;
        }
        Err(_) => {
            if let Some(reason) = permanent_close_reason(&conn) {
                reject(&shared, reason);
            } else {
                fail(&shared, "session handshake timed out".to_string());
            }
            return;
        }
    };

    let (mut tx, mut rx, dgrams) = io.into_split();
    let conn_tx = tx.connection().clone();
    let (control_tx, mut control_rx) = mpsc::unbounded_channel::<ControlMsg>();
    let guard = SessionPermissionGuard::for_peer(shared.acl.clone(), peer_id);
    let mut pump = DatagramPump::start(SessionRole::Viewer, host_caps, guard.clone(),
        dgrams.clone(), control_tx.clone());
    let (close_tx, mut close_rx) = watch::channel(false);
    let session_id = pump.audio.id();
    if !shared.claim_session(Outgoing {
        id: session_id,
        peer_id: Some(peer_id),
        control_tx: control_tx.clone(),
        frame_tx: None,
        close_tx,
        conn: Some(conn_tx.clone()),
    }, &pump.audio) {
        fail(&shared, "Another session is already active".into());
        return;
    }
    let _transfer = shared.attach_transfers(
        session_id,
        conn_tx.clone(),
        guard,
        host_caps,
        ReceivePolicy::Viewer,
    );
    shared.push(Event::HostCapabilities {
        bits: host_caps.bits(),
    });
    shared.push(Event::Session {
        kind: SESSION_CONNECTED,
        detail: peer_name.clone(),
    });
    shared.push(Event::State {
        state: STATE_CONNECTED,
        detail: peer_name,
    });

    let mut reassembler = FrameReassembler::new(ReassemblerConfig::lan());
    let mut video_state = ViewerVideoState::default();

    loop {
        tokio::select! {
            biased;
            _ = close_rx.changed() => break,
            Some(msg) = control_rx.recv() => {
                let is_stop = matches!(msg, ControlMsg::VirtualDisplayStop);
                if tx.send_control(&msg).await.is_err() {
                    if is_stop {
                        shared.ack_virtual_display_stop();
                    }
                    break;
                }
                if is_stop {
                    shared.ack_virtual_display_stop();
                }
            }
            ctrl = rx.recv_control() => {
                match ctrl {
                    Ok(msg) => {
                        if pump.audio.handle_control(&msg) { continue; }
                        if let Some(reply) = handle_viewer_control(&shared, msg) {
                            if tx.send_control(&reply).await.is_err() {
                                break;
                            }
                        }
                    }
                    Err(_) => break,
                }
            }
            dg = pump.recv() => {
                match dg {
                    Some(datagram) => {
                        handle_viewer_datagram(
                            &shared,
                            &mut reassembler,
                            &mut video_state,
                            &control_tx,
                            datagram,
                            Instant::now(),
                        );
                    }
                    None => break,
                }
            }
        }
    }

    // Classify BEFORE closing: our own close would overwrite the remote
    // application close code that suppresses auto-reconnect.
    let permanent = permanent_close_reason(&conn);
    let was_active = shared.clear_outgoing(session_id);
    conn_tx.close(VarInt::from_u32(0), b"closed");
    if was_active {
        shared.push(Event::Session {
            kind: SESSION_DISCONNECTED,
            detail: permanent.unwrap_or_default().to_string(),
        });
        shared.push(Event::State {
            state: STATE_DISCONNECTED,
            detail: String::new(),
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::{
        EV_BITRATE, EV_CAPTURE_REQUEST, EV_CURSOR_POS, EV_ERROR, EV_INPUT_BATCH, EV_PLI,
        EV_VIDEO_CONFIG, EVENT_RECORD_OVERHEAD,
    };
    use rustmote_proto::{DatagramFlags, DatagramHeader, InputEvent};
    use rustmote_transport::MemorySecretStore;

    fn test_shared_with_peer(permissions: PeerPermissions) -> (Arc<Shared>, EndpointId) {
        let acl = AclStore::in_memory();
        let acl = Arc::new(RwLock::new(acl));
        let id = SecretKey::generate().public();
        {
            let mut guard = acl.write().unwrap();
            guard
                .allow(rustmote_transport::PairedPeer {
                    endpoint_id: *id.as_bytes(),
                    display_name: "PC".into(),
                    permissions,
                    paired_at_us: 1,
                    last_seen_us: 1,
                })
                .unwrap();
        }
        (Arc::new(Shared::new(acl)), id)
    }

    fn drain_events(shared: &Shared) -> Vec<u8> {
        let mut buf = vec![0u8; 64 * 1024];
        let n = shared.events.drain_into(&mut buf);
        buf.truncate(n);
        buf
    }

    fn contains_kind(bytes: &[u8], kind: u8) -> bool {
        let mut pos = 0;
        while pos + EVENT_RECORD_OVERHEAD <= bytes.len() {
            let k = bytes[pos];
            let len = usize::from(u16::from_le_bytes([bytes[pos + 1], bytes[pos + 2]]));
            if k == kind {
                return true;
            }
            pos += EVENT_RECORD_OVERHEAD + len;
        }
        false
    }

    #[test]
    fn permanent_close_codes_map_to_stable_reconnect_stop_reasons() {
        for (code, expected) in [
            (
                CLOSE_NOT_PAIRED,
                "Host rejected the session: this device is not paired",
            ),
            (CLOSE_REVOKED, "Host revoked access for this device"),
            (CLOSE_DECLINED, "Host declined or ended the session"),
        ] {
            assert_eq!(
                permanent_close_detail(VarInt::from_u32(code)),
                Some(expected)
            );
        }
        assert_eq!(permanent_close_detail(VarInt::from_u32(0)), None);
    }

    #[test]
    fn host_stream_state_advances_epoch_on_resize_and_rotation() {
        let mut state = HostStreamState::default();
        assert!(state.observe(1080, 2400, 0));
        assert_eq!(state.stream_gen(), 1);
        assert!(!state.observe(1080, 2400, 0));
        assert!(state.observe(1080, 2400, 90));
        assert_eq!(state.stream_gen(), 2);
        assert!(state.observe(2400, 1080, 90));
        assert_eq!(state.stream_gen(), 3);
        assert_eq!(state.next_frame_id(), 1);
        assert_eq!(state.next_frame_id(), 2);
        // Wraps without ever emitting epoch 0.
        state.stream_gen = 255;
        assert!(state.observe(1920, 1080, 0));
        assert_eq!(state.stream_gen(), 1);
    }

    #[test]
    fn host_control_enforces_permissions_and_maps_events() {
        let (shared, peer) = test_shared_with_peer(PeerPermissions::VIEW_SCREEN);
        let guard = SessionPermissionGuard::for_peer(shared.acl.clone(), peer);
        // Heartbeat always gets an ack.
        assert!(matches!(
            handle_host_control(&shared, &guard, ControlMsg::Heartbeat { ts_us: 5 }),
            Some(ControlMsg::HeartbeatAck { echo_ts_us: 5 })
        ));
        // SelectMonitor allowed with VIEW_SCREEN -> CAPTURE_REQUEST event.
        assert!(handle_host_control(
            &shared,
            &guard,
            ControlMsg::SelectMonitor {
                monitor_id: 1,
                max_width: 1080,
                max_height: 2400,
                target_fps: 60
            }
        )
        .is_none());
        let events = drain_events(&shared);
        assert!(contains_kind(&events, EV_CAPTURE_REQUEST));

        // InputBatch denied without CONTROL_INPUT.
        handle_host_control(
            &shared,
            &guard,
            ControlMsg::InputBatch {
                seq: 1,
                events: vec![InputEvent::PointerButton {
                    button: rustmote_proto::PointerButton::Left,
                    pressed: true,
                }],
            },
        );
        let events = drain_events(&shared);
        assert!(!contains_kind(&events, EV_INPUT_BATCH));
        assert!(contains_kind(&events, EV_ERROR));

        // Grant CONTROL_INPUT -> InputBatch event delivered.
        {
            let mut acl = shared.acl.write().unwrap();
            acl.set_permissions(&peer, PeerPermissions::ALL).unwrap();
        }
        handle_host_control(
            &shared,
            &guard,
            ControlMsg::InputBatch {
                seq: 2,
                events: vec![InputEvent::Ime(rustmote_proto::ImeEvent::Commit {
                    text: "Tiếng Việt".into(),
                })],
            },
        );
        let events = drain_events(&shared);
        assert!(contains_kind(&events, EV_INPUT_BATCH));

        // PliRequest and BitrateHint map to encoder control events.
        handle_host_control(
            &shared,
            &guard,
            ControlMsg::PliRequest {
                monitor_id: 1,
                last_good_frame_id: 7,
            },
        );
        handle_host_control(
            &shared,
            &guard,
            ControlMsg::BitrateHint {
                monitor_id: 1,
                target_kbps: 4000,
                rtt_us: 12_000,
                loss_ppm: 1000,
            },
        );
        let events = drain_events(&shared);
        assert!(contains_kind(&events, EV_PLI));
        assert!(contains_kind(&events, EV_BITRATE));
    }

    #[test]
    fn viewer_datagram_flow_emits_frames_cursor_and_epoch_flush() {
        let (shared, _) = test_shared_with_peer(PeerPermissions::ALL);
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let mut reassembler = FrameReassembler::new(ReassemblerConfig::lan());
        let mut state = ViewerVideoState::default();
        let mut packetizer = VideoPacketizer::new();

        // Minimal Annex-B IDR access unit (no SPS/PPS).
        let access_unit = vec![0, 0, 0, 1, 0x65, 0x88, 0x84, 0x21, 0xAA, 0xBB];
        let datagrams = packetizer
            .packetize_access_unit(&access_unit, 1, 1, 10, 1234)
            .unwrap();
        let now = Instant::now();
        for d in datagrams {
            let dg = Datagram::parse(d.encode().unwrap()).unwrap();
            handle_viewer_datagram(
                &shared,
                &mut reassembler,
                &mut state,
                &control_tx,
                dg,
                now,
            );
        }
        let events = drain_events(&shared);
        // Video metadata travels with the polled frame, not as a 60 fps event.
        assert!(!contains_kind(&events, EV_VIDEO_CONFIG));
        assert!(events.is_empty());
        {
            let slot = shared.video.lock().unwrap();
            let pending = slot.as_ref().expect("frame stored");
            assert_eq!(pending.frame_id, 10);
            assert_eq!(pending.stream_gen, 1);
            assert_eq!(pending.data, access_unit);
        }

        // Cursor datagram maps to a CURSOR_POS event.
        let cursor = CursorPosPayload {
            x_norm: 0.25,
            y_norm: 0.75,
        }
        .encode()
        .unwrap();
        let header = DatagramHeader {
            kind: DatagramKind::CursorPos,
            monitor_id: 1,
            flags: DatagramFlags::EMPTY,
            stream_gen: 1,
            frame_id: 0,
            chunk_idx: 0,
            chunk_count: 1,
            capture_ts_us: 1,
        };
        let dg = Datagram::parse(Datagram::encode(&header, &cursor).unwrap()).unwrap();
        handle_viewer_datagram(&shared, &mut reassembler, &mut state, &control_tx, dg, now);
        let events = drain_events(&shared);
        assert!(contains_kind(&events, EV_CURSOR_POS));

        // Newer stream_gen flushes decoder via VideoConfig(width = 0).
        let mut stale_or_new = packetizer
            .packetize_access_unit(&access_unit, 1, 2, 20, 5678)
            .unwrap();
        let first = stale_or_new.remove(0);
        let dg = Datagram::parse(first.encode().unwrap()).unwrap();
        handle_viewer_datagram(&shared, &mut reassembler, &mut state, &control_tx, dg, now);
        let events = drain_events(&shared);
        assert!(contains_kind(&events, EV_VIDEO_CONFIG));
        assert!(control_rx.try_recv().is_err());
    }

    #[test]
    fn missing_partial_frame_triggers_rate_limited_pli_request() {
        let (shared, _) = test_shared_with_peer(PeerPermissions::ALL);
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let mut reassembler = FrameReassembler::new(ReassemblerConfig::lan());
        let mut state = ViewerVideoState::default();

        // Two-chunk frame missing chunk 1 -> times out on next push after max age.
        let header0 = DatagramHeader {
            kind: DatagramKind::VideoChunk,
            monitor_id: 1,
            flags: DatagramFlags::IDR,
            stream_gen: 1,
            frame_id: 1,
            chunk_idx: 0,
            chunk_count: 2,
            capture_ts_us: 1,
        };
        let dg = Datagram::parse(Datagram::encode(&header0, &[1, 2, 3]).unwrap()).unwrap();
        let t0 = Instant::now();
        handle_viewer_datagram(&shared, &mut reassembler, &mut state, &control_tx, dg, t0);

        // Advance past DEFAULT_MAX_FRAME_AGE_LAN (80 ms) with a newer frame id.
        let mut flags = DatagramFlags::IDR;
        flags.insert(DatagramFlags::END_OF_FRAME);
        let header1 = DatagramHeader {
            kind: DatagramKind::VideoChunk,
            monitor_id: 1,
            flags,
            stream_gen: 1,
            frame_id: 2,
            chunk_idx: 0,
            chunk_count: 1,
            capture_ts_us: 2,
        };
        let dg = Datagram::parse(Datagram::encode(&header1, &[4, 5, 6]).unwrap()).unwrap();
        handle_viewer_datagram(
            &shared,
            &mut reassembler,
            &mut state,
            &control_tx,
            dg,
            t0 + Duration::from_millis(200),
        );
        match control_rx.try_recv() {
            Ok(ControlMsg::PliRequest {
                monitor_id,
                last_good_frame_id,
            }) => {
                assert_eq!(monitor_id, 1);
                assert_eq!(last_good_frame_id, 0);
            }
            other => panic!("expected PLI request, got {other:?}"),
        }
    }

    #[test]
    fn bridge_persists_device_key_and_acl_through_secret_store() {
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let bridge = AppBridge::new("SM-G977N".into(), store.clone()).unwrap();
        let id = bridge.endpoint_id();
        assert!(!id.is_empty());
        let reloaded = AppBridge::new("SM-G977N".into(), store).unwrap();
        assert_eq!(reloaded.endpoint_id(), id, "device secret persisted");
    }

    #[test]
    fn event_queue_skips_oversized_head_record_without_head_of_line_deadlock() {
        let queue = EventQueue::default();
        // Payload limit u16::MAX => record size 3 + 65535 = 65_538 bytes.
        let big_text = "x".repeat(65_535 - 10);
        queue.push(&Event::Clipboard {
            seq: 1,
            text: big_text,
        });
        queue.push(&Event::State {
            state: STATE_IDLE,
            detail: "after".into(),
        });
        // 64 KiB poll buffer cannot hold the 65_538-byte record: drop it.
        let mut small = vec![0u8; 64 * 1024];
        let written = queue.drain_into(&mut small);
        assert!(written > 0, "small record behind oversized one must drain");
        assert_eq!(small[0], crate::events::EV_STATE);
        assert_eq!(queue.drain_into(&mut small), 0);

        // With a >= 65_538-byte buffer the large record drains instead.
        queue.push(&Event::Clipboard {
            seq: 2,
            text: "x".repeat(65_535 - 10),
        });
        let mut large = vec![0u8; 128 * 1024];
        let written = queue.drain_into(&mut large);
        assert_eq!(written, 3 + 65_535);
    }

    #[test]
    fn clipboard_send_uses_active_outgoing_and_rejects_oversized() {
        let (shared, peer) = test_shared_with_peer(PeerPermissions::ALL);
        assert!(shared.send_clipboard_text("").is_err());
        assert!(shared.send_clipboard_text("no session").is_err());

        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = watch::channel(false);
        shared.set_outgoing(Outgoing {
            id: 101,
            peer_id: Some(peer),
            control_tx,
            frame_tx: None,
            close_tx,
            conn: None,
        });

        let text = "Tiếng Việt có dấu";
        shared.send_clipboard_text(text).unwrap();
        match control_rx.try_recv().unwrap() {
            ControlMsg::ClipboardText { seq, utf8 } => {
                assert_eq!(seq, 1);
                assert_eq!(utf8, text);
            }
            other => panic!("expected clipboard message, got {other:?}"),
        }

        let oversized = "x".repeat(MAX_CLIPBOARD_BYTES + 1);
        let error = shared.send_clipboard_text(&oversized).unwrap_err();
        assert!(error.contains("too large"), "{error}");
        assert!(control_rx.try_recv().is_err(), "oversized payload must not reach the wire");

        shared.send_clipboard_text("second").unwrap();
        match control_rx.try_recv().unwrap() {
            ControlMsg::ClipboardText { seq, utf8 } => {
                assert_eq!(seq, 2);
                assert_eq!(utf8, "second");
            }
            other => panic!("expected clipboard message, got {other:?}"),
        }
    }

    #[test]
    fn close_host_session_ignores_viewer_and_closes_host_outgoing() {
        let (shared, peer) = test_shared_with_peer(PeerPermissions::ALL);

        // Viewer outgoing (frame_tx = None) must not be closed by host kick.
        let (viewer_close_tx, viewer_close_rx) = watch::channel(false);
        let (viewer_control_tx, _viewer_control_rx) = mpsc::unbounded_channel();
        shared.set_outgoing(Outgoing {
            id: 201,
            peer_id: Some(peer),
            control_tx: viewer_control_tx,
            frame_tx: None,
            close_tx: viewer_close_tx,
            conn: None,
        });
        assert!(!shared.close_host_session("disconnected by host"));
        assert!(!*viewer_close_rx.borrow());
        assert!(shared.clear_outgoing(201));

        // Host outgoing (frame_tx = Some) is closed and emits Session::Disconnected.
        let (host_close_tx, host_close_rx) = watch::channel(false);
        let (host_control_tx, _host_control_rx) = mpsc::unbounded_channel();
        let (frame_tx, _frame_rx) = mpsc::channel::<EncodedFrame>(1);
        shared.set_outgoing(Outgoing {
            id: 202,
            peer_id: Some(peer),
            control_tx: host_control_tx,
            frame_tx: Some(frame_tx),
            close_tx: host_close_tx,
            conn: None,
        });
        let _ = drain_events(&shared);
        assert!(shared.close_host_session("disconnected by host"));
        assert!(*host_close_rx.borrow());
        assert!(shared.outgoing.lock().unwrap().is_none());
        let events = drain_events(&shared);
        assert!(events.len() >= EVENT_RECORD_OVERHEAD);
    }

    fn sample_frame(frame_id: u32, data: Vec<u8>) -> rustmote_media::AssembledFrame {
        rustmote_media::AssembledFrame {
            monitor_id: 1,
            stream_gen: 2,
            frame_id,
            flags: DatagramFlags::from_bits(3).unwrap(),
            capture_ts_us: 1234 + u64::from(frame_id),
            data,
        }
    }

    #[test]
    fn copy_pending_frame_is_snapshot_safe_against_newer_frames() {
        let (shared, _) = test_shared_with_peer(PeerPermissions::ALL);
        shared.set_video_frame(sample_frame(1, vec![0xAA; 64]));

        // Too-small destination leaves the frame pending and reports its size.
        let mut tiny = [0u8; 8];
        assert_eq!(shared.copy_pending_frame(&mut tiny), Err(64));

        let mut out = [0u8; 64];
        let (meta, len) = shared
            .copy_pending_frame(&mut out)
            .unwrap()
            .expect("frame copied");
        assert_eq!(len, 64);
        assert_eq!(meta.frame_id, 1);
        assert_eq!(meta.stream_gen, 2);
        assert_eq!(meta.monitor_id, 1);
        assert_eq!(meta.flags, 3);

        // A newer frame arriving after the copy cannot free or alter `out`:
        // the caller owns a full copy of the earlier access unit.
        shared.set_video_frame(sample_frame(2, vec![0xBB; 96]));
        assert!(out.iter().all(|byte| *byte == 0xAA));
        // The newer frame is preserved in the slot (old release logic used to
        // discard it when releasing the earlier delivered frame).
        let mut next = [0u8; 128];
        let (next_meta, next_len) = shared
            .copy_pending_frame(&mut next)
            .unwrap()
            .expect("second frame copied");
        assert_eq!(next_len, 96);
        assert_eq!(next_meta.frame_id, 2);
        assert!(next[..96].iter().all(|byte| *byte == 0xBB));
        // Consumed slot yields None.
        assert_eq!(shared.copy_pending_frame(&mut next), Ok(None));
    }

    fn test_outgoing(
        id: u64,
        peer_id: EndpointId,
        frame_tx: Option<mpsc::Sender<EncodedFrame>>,
    ) -> (Outgoing, watch::Receiver<bool>) {
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let (close_tx, close_rx) = watch::channel(false);
        (
            Outgoing {
                id,
                peer_id: Some(peer_id),
                control_tx,
                frame_tx,
                close_tx,
                conn: None,
            },
            close_rx,
        )
    }

    #[test]
    fn clear_outgoing_reports_only_the_active_session() {
        let (shared, peer) = test_shared_with_peer(PeerPermissions::ALL);
        let (first, mut first_close) = test_outgoing(1, peer, None);
        shared.set_outgoing(first);
        // Replaced session id no longer matches: must not report active.
        assert!(!shared.clear_outgoing(999));
        assert!(shared.outgoing.lock().unwrap().is_some());
        assert!(!*first_close.borrow_and_update());

        // A replacement session signals the old session's close channel.
        let (second, second_close) = test_outgoing(2, peer, None);
        let second_close_check = second.close_tx.subscribe();
        shared.set_outgoing(second);
        assert!(*first_close.borrow_and_update(), "replaced session closed");
        assert!(!*second_close_check.borrow());

        assert!(shared.clear_outgoing(2));
        assert!(shared.outgoing.lock().unwrap().is_none());
        assert!(!*second_close.borrow());
    }

    #[test]
    fn revoke_peer_removes_acl_entry_and_persists_it() {
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let acl = AclStore::with_secret_store(store.clone(), ACL_SECRET_NAME).unwrap();
        let shared = Arc::new(Shared::new(Arc::new(RwLock::new(acl))));
        let peer = SecretKey::generate().public();
        {
            let mut acl = shared.acl.write().unwrap();
            acl.allow(rustmote_transport::PairedPeer {
                endpoint_id: *peer.as_bytes(),
                display_name: "PC".into(),
                permissions: PeerPermissions::ALL,
                paired_at_us: 1,
                last_seen_us: 1,
            })
            .unwrap();
        }
        assert!(shared.acl.read().unwrap().contains(&peer));

        // Revoking also closes an active session with that peer.
        let (outgoing, mut close_rx) = test_outgoing(7, peer, None);
        shared.set_outgoing(outgoing);
        assert!(shared.revoke_peer(&peer).unwrap());
        assert!(!shared.acl.read().unwrap().contains(&peer));
        assert!(shared.outgoing.lock().unwrap().is_none());
        assert!(*close_rx.borrow_and_update());
        let reloaded = AclStore::with_secret_store(store, ACL_SECRET_NAME).unwrap();
        assert!(!reloaded.contains(&peer), "revocation persisted");
    }

    #[test]
    fn app_bridge_revoke_peer_and_pending_csd_session_scoping() {
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let bridge = AppBridge::new("SM-G977N".into(), store).unwrap();
        let peer = SecretKey::generate().public();
        {
            let mut acl = bridge.shared().acl.write().unwrap();
            acl.allow(rustmote_transport::PairedPeer {
                endpoint_id: *peer.as_bytes(),
                display_name: "PC".into(),
                permissions: PeerPermissions::ALL,
                paired_at_us: 1,
                last_seen_us: 1,
            })
            .unwrap();
        }
        bridge.revoke_peer(&peer.to_string()).unwrap();
        assert!(!bridge.shared().acl.read().unwrap().contains(&peer));
        assert!(bridge.revoke_peer("not-an-endpoint").is_err());

        // Full frame channel: non-config units are rejected, CSD is cached.
        let (frame_tx, _frame_rx) = mpsc::channel::<EncodedFrame>(1);
        let (outgoing, _close_rx) = test_outgoing(42, peer, Some(frame_tx));
        bridge.shared().set_outgoing(outgoing);
        let vcl = vec![0, 0, 0, 1, 0x65, 0x88, 0x84];
        bridge.host_capture_stopped(41);
        assert!(bridge.send_access_unit(41, vcl.clone(), 1080, 2400, 0, 1, 1).is_err());
        bridge
            .send_access_unit(42, vcl.clone(), 1080, 2400, 0, 1, 1)
            .unwrap();
        assert!(
            bridge
                .send_access_unit(42, vcl, 1080, 2400, 0, 2, 1)
                .is_err(),
            "second VCL frame dropped when channel is full"
        );
        // SPS+PPS only (no VCL) must not be lost.
        let csd = vec![0, 0, 0, 1, 0x67, 0x64, 0x00, 0x1F, 0, 0, 0, 1, 0x68, 0xEE];
        bridge
            .send_access_unit(42, csd.clone(), 1080, 2400, 0, 3, 2)
            .unwrap();
        assert!(bridge.shared().take_pending_csd(999).is_none());
        let cached = bridge
            .shared()
            .take_pending_csd(42)
            .expect("CSD cached for active session");
        assert_eq!(cached.data, csd);
        assert_eq!(cached.flags, 2);
        assert!(bridge.shared().take_pending_csd(42).is_none());
    }

    #[test]
    fn virtual_display_request_stop_framing_and_viewer_ack_hints() {
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let bridge = AppBridge::new("SM-G977N".into(), store).unwrap();
        let peer = SecretKey::generate().public();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = watch::channel(false);
        bridge.shared().set_outgoing(Outgoing {
            id: 99,
            peer_id: Some(peer),
            control_tx,
            frame_tx: None,
            close_tx,
            conn: None,
        });
        assert!(bridge.send_virtual_display_request(2400, 1080, 60_000, 2.0, 0, None));
        match control_rx.try_recv().unwrap() {
            ControlMsg::VirtualDisplayRequest {
                width,
                height,
                refresh_mhz,
                dpi_scale,
                orientation,
                position_hint,
            } => {
                assert_eq!((width, height, refresh_mhz), (2400, 1080, 60_000));
                assert_eq!(dpi_scale, 2.0);
                assert_eq!(orientation, rustmote_proto::Orientation::Landscape);
                assert_eq!(position_hint, None);
            }
            other => panic!("unexpected message {other:?}"),
        }
        assert!(bridge.send_virtual_display_request(
            1080,
            2400,
            90_000,
            1.5,
            1,
            Some(PositionHint { x: -1, y: 0 }),
        ));
        match control_rx.try_recv().unwrap() {
            ControlMsg::VirtualDisplayRequest {
                orientation,
                position_hint,
                ..
            } => {
                assert_eq!(orientation, rustmote_proto::Orientation::Portrait);
                assert_eq!(position_hint, Some(PositionHint { x: -1, y: 0 }));
            }
            other => panic!("unexpected message {other:?}"),
        }
        assert!(bridge.send_virtual_display_stop());
        assert!(matches!(
            control_rx.try_recv().unwrap(),
            ControlMsg::VirtualDisplayStop
        ));

        let (shared, peer) = test_shared_with_peer(PeerPermissions::ALL);
        handle_viewer_control(
            &shared,
            ControlMsg::VirtualDisplayAck {
                monitor_id: 3,
                actual_width: 2400,
                actual_height: 1080,
                actual_refresh_mhz: 60_000,
                error: None,
            },
        );
        handle_viewer_control(
            &shared,
            ControlMsg::VirtualDisplayAck {
                monitor_id: 0,
                actual_width: 0,
                actual_height: 0,
                actual_refresh_mhz: 0,
                error: Some("PERM_EXTENDED_DISPLAY not granted".into()),
            },
        );
        let events = drain_events(&shared);
        assert!(contains_kind(&events, crate::events::EV_VIRTUAL_DISPLAY_ACK));

        let rndis = "192.168.42.2:4242".parse().unwrap();
        let lan = "192.168.1.20:4242".parse().unwrap();
        shared.set_viewer_hints(peer, vec![rndis, lan]);
        assert_eq!(shared.viewer_hints(&peer), vec![rndis, lan]);
        assert!(shared
            .viewer_hints(&SecretKey::generate().public())
            .is_empty());
        assert!(!shared.send_control(ControlMsg::VirtualDisplayStop));
    }

    #[test]
    fn approvals_prune_timed_out_waiters_and_clear_on_stop() {
        let (shared, _) = test_shared_with_peer(PeerPermissions::ALL);
        let (dead_tx, dead_rx) = oneshot::channel::<Option<PeerPermissions>>();
        drop(dead_rx);
        shared.approvals.lock().unwrap().insert(1, dead_tx);
        let (live_tx, _live_rx) = oneshot::channel::<Option<PeerPermissions>>();
        shared.approvals.lock().unwrap().insert(2, live_tx);
        assert_eq!(shared.approvals.lock().unwrap().len(), 2);

        shared.prune_approvals();
        {
            let guard = shared.approvals.lock().unwrap();
            assert_eq!(guard.len(), 1);
            assert!(guard.contains_key(&2));
        }
        shared.clear_approvals();
        assert!(shared.approvals.lock().unwrap().is_empty());
    }

    #[test]
    fn disconnect_aborts_inflight_viewer_dial() {
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let bridge = AppBridge::new("SM-G977N".into(), store).unwrap();
        let peer = SecretKey::generate().public();
        {
            let mut acl = bridge.shared().acl.write().unwrap();
            acl.allow(rustmote_transport::PairedPeer {
                endpoint_id: *peer.as_bytes(),
                display_name: "PC".into(),
                permissions: PeerPermissions::ALL,
                paired_at_us: 1,
                last_seen_us: 1,
            })
            .unwrap();
        }
        bridge.connect(&peer.to_string(), "SM-G977N").unwrap();
        drop(drain_events(bridge.shared()));
        bridge.disconnect();
        // Give the aborted dial task time to be dropped by the runtime.
        std::thread::sleep(Duration::from_millis(150));
        let events = drain_events(bridge.shared());
        assert!(
            !contains_kind(&events, EV_ERROR),
            "aborted dial must not emit a connect timeout error"
        );
        assert!(contains_kind(&events, crate::events::EV_STATE));
    }

    #[test]
    fn host_display_topology_is_valid_and_clamped() {
        let msg = display_topology_msg(&HostDisplay {
            width: 2400,
            height: 1080,
            dpi_scale: 2.5,
            refresh_mhz: 120_000,
            rotation_deg: 0,
        });
        assert!(msg.validate().is_ok());
        let bad = display_topology_msg(&HostDisplay {
            width: 0,
            height: 0,
            dpi_scale: f32::NAN,
            refresh_mhz: 0,
            rotation_deg: 0,
        });
        assert!(bad.validate().is_ok());
    }

    #[test]
    fn graceful_stop_waits_for_stream_flush_and_times_out_when_stalled() {
        let (shared, peer) = test_shared_with_peer(PeerPermissions::ALL);
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = watch::channel(false);
        shared.set_outgoing(Outgoing {
            id: 77,
            peer_id: Some(peer),
            control_tx,
            frame_tx: None,
            close_tx,
            conn: None,
        });
        let ack_shared = shared.clone();
        let writer = std::thread::spawn(move || {
            if let Some(ControlMsg::VirtualDisplayStop) = control_rx.blocking_recv() {
                ack_shared.ack_virtual_display_stop();
            }
        });
        let started = Instant::now();
        assert!(shared.send_virtual_display_stop_flushed(Duration::from_millis(500)));
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "flush returns as soon as the session task confirms stream write"
        );
        writer.join().unwrap();

        // No ack (stalled task): bounded timeout instead of hanging disconnect.
        let (control_tx, _control_rx) = mpsc::unbounded_channel();
        let (close_tx, _close_rx) = watch::channel(false);
        shared.set_outgoing(Outgoing {
            id: 78,
            peer_id: Some(peer),
            control_tx,
            frame_tx: None,
            close_tx,
            conn: None,
        });
        let started = Instant::now();
        assert!(!shared.send_virtual_display_stop_flushed(Duration::from_millis(30)));
        assert!(started.elapsed() < Duration::from_millis(300));

        shared.clear_outgoing(78);
        assert!(!shared.send_virtual_display_stop_flushed(Duration::from_millis(30)));
    }

    #[test]
    fn disconnect_gracefully_flushes_virtual_display_stop_before_closing_session() {
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let bridge = AppBridge::new("SM-G977N".into(), store).unwrap();
        let peer = SecretKey::generate().public();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let (close_tx, close_rx) = watch::channel(false);
        bridge.shared().set_outgoing(Outgoing {
            id: 91,
            peer_id: Some(peer),
            control_tx,
            frame_tx: None,
            close_tx,
            conn: None,
        });
        let shared = bridge.shared().clone();
        let writer = std::thread::spawn(move || {
            if let Some(ControlMsg::VirtualDisplayStop) = control_rx.blocking_recv() {
                shared.ack_virtual_display_stop();
            }
        });
        let started = Instant::now();
        bridge.disconnect_gracefully();
        assert!(
            started.elapsed() < Duration::from_millis(400),
            "bounded flush must not hang disconnect"
        );
        writer.join().unwrap();
        assert!(*close_rx.borrow(), "close signal sent");
        // Outgoing was cleared only after the stop flush completed.
        assert!(bridge.shared().outgoing.lock().unwrap().is_none());
        drop(drain_events(bridge.shared()));
    }

    #[test]
    fn direct_hints_merge_prioritize_persist_and_refresh_rndis_subnet() {
        let acl = AclStore::in_memory();
        let store: Arc<dyn SecretStore> = Arc::new(MemorySecretStore::new());
        let shared = Arc::new(Shared::new(Arc::new(RwLock::new(acl))));
        shared.attach_hint_store(store.clone());
        let peer = SecretKey::generate().public();
        let wifi: SocketAddr = "192.168.1.20:4433".parse().unwrap();
        let rndis: SocketAddr = "192.168.137.2:4433".parse().unwrap();
        shared.set_viewer_hints(peer, vec![wifi, rndis]);
        shared.set_viewer_hints(peer, vec![rndis]);
        let hints = shared.viewer_hints(&peer);
        assert_eq!(hints, vec![rndis, wifi], "RNDIS first, merged without duplicates");

        // Persisted across process restart.
        let acl2 = AclStore::in_memory();
        let reloaded = Arc::new(Shared::new(Arc::new(RwLock::new(acl2))));
        reloaded.attach_hint_store(store);
        assert_eq!(reloaded.viewer_hints(&peer), vec![rndis, wifi]);

        // Tethering plugged in after pairing adds gateway candidates for the
        // same known port when local IP is on an RNDIS subnet.
        let refreshed = refresh_rndis_candidates(
            &[SocketAddr::from(([192, 168, 1, 20], 4433))],
            Some(Ipv4Addr::new(192, 168, 137, 5)),
        );
        assert_eq!(
            refreshed[0],
            SocketAddr::from(([192, 168, 137, 1], 4433)),
            "RNDIS candidate prioritized ahead of Wi-Fi"
        );
        assert!(refreshed.contains(&SocketAddr::from(([192, 168, 1, 20], 4433))));
        assert_eq!(
            refresh_rndis_candidates(
                &[SocketAddr::from(([192, 168, 1, 20], 4433))],
                Some(Ipv4Addr::new(10, 0, 0, 5))
            ),
            vec![SocketAddr::from(([192, 168, 1, 20], 4433))]
        );
    }
}
