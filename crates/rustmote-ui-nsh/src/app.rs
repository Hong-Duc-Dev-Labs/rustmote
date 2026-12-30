//! Desktop application controller: Windows Host tray/daemon lifecycle,
//! pairing approvals, paired-device ACL management, viewer session
//! orchestration (Windows ↔ Android / Windows), multi-monitor switching,
//! 1-window-per-monitor streams, clipboard sync, input pump and telemetry.
//!
//! The UI (`lib.rs`) polls [`DesktopController::snapshot`] through an `nsh`
//! signal and calls the methods here from button handlers. All protocol and
//! media work runs on a Tokio runtime owned by the controller plus dedicated
//! decode/window threads; no blocking I/O touches the `nsh` engine thread.

use std::collections::{BTreeMap, HashMap};
use std::net::{Ipv4Addr, SocketAddr};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iroh::endpoint::{Connection, ConnectionError, VarInt};
use iroh::protocol::Router;
use iroh::{EndpointId, SecretKey, TransportAddr};
use rustmote_core::{
    DisplayOrientation, DisplayPositionHint, DisplayTopology, FrameMeta, FrameRotation,
    InputEvent as CoreInputEvent, MonitorId, PeerPermissions, SessionRole, VirtualDisplayBackend,
    VirtualDisplayGovernor, VirtualDisplaySpec,
};
use rustmote_media::{DecodeConfig, FrameReassembler, ReassemblerConfig, WinH264Decoder};
use rustmote_proto::{
    ControlMsg, CursorPosPayload, DatagramKind, HostCapabilities, OsKind, PROTO_VERSION,
};
use rustmote_transport::pairing::APPROVAL_TIMEOUT;
use rustmote_transport::{
    ALPN_PAIR, ALPN_SESSION, AcceptedSession, AclStore, PairApprovalRequest, PairModeKind,
    PairedPeer, PairingHost, RustmoteEndpoint, SessionDatagrams, SessionIo, SessionServer,
    RelayConfig, SessionConsentRequest, SessionPermissionGuard, TransportConfig, TransportError, load_or_create_device_secret, pair_with_pin, pair_with_qr,
};
use rustmote_transport::file_transfer::{
    DirectorySink, FileSession, ReceivePolicy, TransferHub, TransferInfo,
};
use rustmote_transport::session::{CLOSE_DECLINED, CLOSE_NOT_PAIRED, CLOSE_REVOKED};
use rustmote_transport::session_audio::{self, DatagramPump, SessionAudio};
use rustmote_win_host::audio::WindowsAudio;
use rustmote_win_host::{
    ClipboardSync, DatagramSink, DpapiSecretStore, HostError, InputMode, LayoutPreference,
    LayoutStore, PipelineConfig, PipelineManager, StreamSelection, SudoVdaBackend,
    VirtualDisplayManager, VirtualDisplaySide, WinMonitorProvider, default_data_dir,
    wire_monitor_id,
};
use tokio::sync::{mpsc, oneshot};

use crate::adaptive::{AdaptiveBitrate, link_profile};
use crate::autostart;
use crate::hud::{ConnectionPath, InputModeLabel, Telemetry, estimate_path};
use crate::input_capture::{InputRouter, LocalCommand, viewport_footer_height};
use crate::pairing_view::{qr_svg, validate_pin};
use crate::quality::StreamQuality;
use crate::reconnect::{ReconnectPolicy, reconnect_status};
use crate::viewport::{CursorShapeAssembler, MultiWindowPlan, ViewportMetrics, ViewportShared};
use crate::win_ime_bridge::BridgeState;

pub const APP_ID: &str = "dev.rustmote.desktop";
pub const APP_TITLE: &str = "Rustmote";
pub const ACL_SECRET_NAME: &str = "rustmote/acl";
const DEFAULT_DEVICE_NAME: &str = "Windows Desktop";
const DIAL_TIMEOUT: Duration = Duration::from_secs(10);
const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(5);
const HEARTBEAT_DEAD: Duration = Duration::from_secs(7);
const MAX_LOG_LINES: usize = 80;

// ---------------------------------------------------------------------------
// UI-facing state
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerUi {
    pub endpoint_id: String,
    pub display_name: String,
    pub permissions: u8,
    pub online: bool,
    pub last_seen_us: u64,
}

/// One live inbound host connection (viewer main or secondary monitor window).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HostSessionUi {
    pub id: u64,
    pub peer_id: String,
    pub peer_name: String,
    pub monitor_id: Option<u8>,
    pub has_control: bool,
    pub input_blocked: bool,
    pub connected_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AudioUi {
    pub id: u64,
    pub host: bool,
    pub peer: String,
    pub mic: bool,
    pub speaker: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SessionPrompt {
    pub id: u64,
    pub device_name: String,
    pub endpoint_id: String,
    pub seconds_left: u64,
}

/// Peer awaiting an explicit revoke confirmation (destructive, no undo).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RevokeUi {
    pub endpoint_id: String,
    pub display_name: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PendingApprovalUi {
    pub id: u64,
    pub endpoint_id: String,
    pub device_name: String,
    pub sas: u16,
    pub mode: PairModeKind,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PairingUi {
    pub qr_text: String,
    pub qr_svg: String,
    pub pin: String,
    pub opened_at: Instant,
    pub rotated: bool,
    pub qr_error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorUi {
    pub id: u8,
    pub name: String,
    pub width: u32,
    pub height: u32,
    pub is_primary: bool,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ViewerUi {
    pub connecting: bool,
    pub connected: bool,
    pub reconnecting: bool,
    pub reconnect_attempt: u32,
    pub peer_id: String,
    pub peer_name: String,
    pub status: String,
    pub sas: Option<u16>,
    pub monitors: Vec<MonitorUi>,
    pub active_monitor: u8,
    /// User-selected monitor wire id. `None` means no selection has been made
    /// or the selection is no longer present in the current topology. Wire id
    /// `0` is valid (e.g. `\\.\DISPLAY1`), so it cannot be a sentinel.
    pub selected_monitor: Option<u8>,
    pub raw_scancode: bool,
    pub quality: StreamQuality,
    pub hud_visible: bool,
    pub multi_window: bool,
    pub pointer_capture: bool,
    pub host_capabilities: u8,
    pub clipboard_events: u64,
    pub open_monitor_windows: Vec<u8>,
    pub hud: Telemetry,
    pub viewport: ViewportMetrics,
}

impl ViewerUi {
    /// The monitor the viewer is currently driving, if a topology is known.
    /// Prefers the user's selection when it still exists; otherwise falls back
    /// to the host's active monitor. Never treats wire id `0` as "unset".
    #[must_use]
    pub fn current_monitor(&self) -> Option<u8> {
        self.selected_monitor
            .filter(|id| self.monitors.iter().any(|monitor| monitor.id == *id))
            .or_else(|| {
                self.monitors
                    .iter()
                    .find(|monitor| monitor.id == self.active_monitor)
                    .map(|monitor| monitor.id)
            })
    }
}

impl Default for ViewerUi {
    fn default() -> Self {
        Self {
            connecting: false,
            connected: false,
            reconnecting: false,
            reconnect_attempt: 0,
            peer_id: String::new(),
            peer_name: String::new(),
            status: "Idle".to_string(),
            sas: None,
            monitors: Vec::new(),
            active_monitor: 0,
            selected_monitor: None,
            raw_scancode: false,
            quality: StreamQuality::Full,
            hud_visible: false,
            multi_window: false,
            pointer_capture: false,
            host_capabilities: 0,
            clipboard_events: 0,
            open_monitor_windows: Vec::new(),
            hud: Telemetry::new(),
            viewport: ViewportMetrics::default(),
        }
    }
}

/// Immutable UI snapshot refreshed on the `nsh` engine thread.
#[derive(Debug, Clone, PartialEq)]
pub struct AppSnapshot {
    pub endpoint_id: String,
    pub device_name: String,
    pub hosting: bool,
    pub host_sessions: u32,
    pub host_session_list: Vec<HostSessionUi>,
    pub host_status: String,
    pub pairing: Option<PairingUi>,
    pub pending_approvals: Vec<PendingApprovalUi>,
    pub session_prompt: Option<SessionPrompt>,
    pub revoke_prompt: Option<RevokeUi>,
    pub audio: Vec<AudioUi>,
    pub transfers: Vec<TransferInfo>,
    pub transfer_sessions: Vec<FileSession>,
    pub relay_status: String,
    pub peers: Vec<PeerUi>,
    pub viewer: ViewerUi,
    pub logs: Vec<String>,
    pub minimize_to_tray: bool,
    pub autostart_enabled: bool,
    pub input_mode_label: &'static str,
    pub vdd_status: String,
    pub vdd_side: &'static str,
    pub vdd_active: u32,
}

struct PendingApproval {
    id: u64,
    ui: PendingApprovalUi,
    sender: Option<oneshot::Sender<Option<PeerPermissions>>>,
    created_at: Instant,
}

struct UiState {
    hosting: bool,
    host_sessions: u32,
    host_status: String,
    pairing: Option<PairingUi>,
    viewer: ViewerUi,
    logs: Vec<String>,
    minimize_to_tray: bool,
}

impl UiState {
    fn log(&mut self, message: impl Into<String>) {
        let message = message.into();
        log::info!("{message}");
        if self.logs.len() >= MAX_LOG_LINES {
            self.logs.remove(0);
        }
        self.logs.push(message);
    }
}

struct ActiveHostSession {
    peer_id: String,
    peer_name: String,
    connected_at: Instant,
    monitor_id: Arc<Mutex<Option<u8>>>,
    /// Signals the session loop to close this connection (kick).
    cancel: tokio::sync::watch::Sender<bool>,
    /// Set by `disconnect_host_session` so the kicked connection closes with a
    /// permanent rejection code instead of looking like a transient loss.
    kicked: Arc<AtomicBool>,
    /// Session-local input gate; pauses input without changing the peer ACL.
    input_blocked: tokio::sync::watch::Sender<bool>,
}

struct HostRuntime {
    router: Arc<Router>,
    pairing: Arc<PairingHost>,
    server: Arc<SessionServer>,
    pipelines: Arc<PipelineManager>,
    provider: Arc<WinMonitorProvider>,
    vdd: Arc<VirtualDisplayManager>,
    governor: Arc<Mutex<VirtualDisplayGovernor>>,
    layout: Arc<LayoutStore>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

struct ViewerIo {
    control_tx: mpsc::UnboundedSender<ControlMsg>,
}

/// RAII accounting for one accepted host connection: guarantees online count,
/// host session count and status/log cleanup on every exit path (including
/// early returns and `stop_host()` clearing the shared maps).
struct HostSessionGuard<'a> {
    controller: &'a DesktopController,
    session_id: u64,
    peer_key: String,
    peer_name: String,
}

impl Drop for HostSessionGuard<'_> {
    fn drop(&mut self) {
        {
            let mut online = self
                .controller
                .online
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            unregister_host_session_online(&mut online, &self.peer_key);
        }
        self.controller
            .active_host_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&self.session_id);
        let mut state = self.controller.state.lock().unwrap_or_else(|p| p.into_inner());
        state.host_sessions = state.host_sessions.saturating_sub(1);
        if state.host_sessions == 0 && state.hosting {
            state.host_status = "Hosting (no active viewers)".to_string();
        }
        state.log(format!("Viewer disconnected: {}", self.peer_name));
    }
}

/// Host-side topology mirror updated on hotplug events so monitor resolution
/// and `DisplayTopology` pushes never use the stale session-start topology.
struct HostTopologyMirror {
    current: DisplayTopology,
    generation: u64,
}

impl HostTopologyMirror {
    fn new(topology: DisplayTopology) -> Self {
        Self {
            generation: topology.generation,
            current: topology,
        }
    }

    fn update(&mut self, latest: DisplayTopology) -> bool {
        if latest.generation == self.generation {
            return false;
        }
        self.generation = latest.generation;
        self.current = latest;
        true
    }

    fn resolve(&self, wire_id: u8) -> Option<MonitorId> {
        resolve_wire_monitor(&self.current, wire_id)
    }
}

struct MonitorStreamHandle {
    stop: Arc<AtomicBool>,
    cancel: tokio::sync::watch::Sender<bool>,
    join: Option<std::thread::JoinHandle<()>>,
}

/// Route for decoded frames/cursor of one session.
#[derive(Clone)]
pub enum SurfaceRoute {
    Main,
    Monitor {
        monitor_id: u8,
        shared: Arc<ViewportShared>,
    },
}

impl SurfaceRoute {
    fn shared(&self, registry: &ViewportRegistry) -> Arc<ViewportShared> {
        match self {
            Self::Main => registry.main.clone(),
            Self::Monitor { shared, .. } => shared.clone(),
        }
    }

    fn is_main(&self) -> bool {
        matches!(self, Self::Main)
    }
}

/// Update pointer-normalization video geometry only for the main viewer
/// window; secondary monitor windows must never overwrite the main window's
/// aspect ratio / letterbox size.
fn apply_video_size(route: &SurfaceRoute, bridge: &BridgeState, size: (u32, u32)) {
    if route.is_main() {
        bridge.update_video_size(size);
    }
}

/// Unique host pipeline subscription key per accepted connection. Multiple
/// connections from the same peer (main + one per monitor window) must not
/// overwrite each other's sinks.
fn viewer_key_for_connection(peer_key: &str, connection_stable_id: usize) -> String {
    format!("{peer_key}#{connection_stable_id}")
}

fn register_host_session_online(online: &mut HashMap<String, u32>, peer_key: &str) {
    *online.entry(peer_key.to_string()).or_insert(0) =
        online.get(peer_key).copied().unwrap_or(0).saturating_add(1);
}

/// Saturating decrement that removes zero entries; safe even if `stop_host()`
/// already cleared the online map while the session was active.
fn unregister_host_session_online(online: &mut HashMap<String, u32>, peer_key: &str) {
    if let Some(count) = online.get_mut(peer_key) {
        *count = count.saturating_sub(1);
        if *count == 0 {
            online.remove(peer_key);
        }
    }
}

struct ViewportRegistry {
    main: Arc<ViewportShared>,
    selected: std::sync::atomic::AtomicU8,
    monitors: Mutex<HashMap<u8, Arc<ViewportShared>>>,
}

impl ViewportRegistry {
    fn new() -> Self {
        Self {
            main: Arc::new(ViewportShared::new()),
            selected: std::sync::atomic::AtomicU8::new(0),
            monitors: Mutex::new(HashMap::new()),
        }
    }

    fn selected(&self) -> u8 {
        self.selected.load(Ordering::Acquire)
    }

    fn set_selected(&self, monitor_id: u8) {
        self.selected.store(monitor_id, Ordering::Release);
    }

    fn register_monitor(&self, monitor_id: u8) -> Arc<ViewportShared> {
        let mut map = self.monitors.lock().unwrap_or_else(|p| p.into_inner());
        Arc::clone(
            map.entry(monitor_id)
                .or_insert_with(|| Arc::new(ViewportShared::new())),
        )
    }

    fn unregister_monitor(&self, monitor_id: u8) {
        self.monitors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&monitor_id);
    }

    fn monitor_ids(&self) -> Vec<u8> {
        let mut ids: Vec<u8> = self
            .monitors
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        ids.sort_unstable();
        ids
    }
}

enum DecodeJob {
    Frame(rustmote_media::AssembledFrame),
    Flush,
}

/// Outcome of one viewer connection attempt, driving auto-reconnect.
enum ViewerAttemptOutcome {
    /// Deliberately cancelled (watch fired) or superseded by a newer attempt.
    Stopped,
    /// Failed in a way that must not be retried (auth/permission rejection).
    Permanent(String),
    /// Failed transiently or the session ended unexpectedly; retry with backoff.
    Transient(String),
}

/// Central desktop controller shared by the UI, input pump and session tasks.
pub struct DesktopController {
    runtime: tokio::runtime::Runtime,
    secret: SecretKey,
    store: Arc<DpapiSecretStore>,
    relay: Mutex<RelayConfig>,
    relay_status: Mutex<String>,
    rebinding: AtomicBool,
    session_requests: Mutex<BTreeMap<u64, SessionConsentRequest>>,
    revoke_request: Mutex<Option<RevokeUi>>,
    audio: Mutex<Vec<std::sync::Weak<SessionAudio>>>,
    transfers: TransferHub,
    transfer_seq: AtomicU64,
    acl: Arc<RwLock<AclStore>>,
    endpoint: tokio::sync::Mutex<Option<Arc<RustmoteEndpoint>>>,
    state: Mutex<UiState>,
    autostart: Mutex<bool>,
    host: Mutex<Option<HostRuntime>>,
    viewer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    viewer_io: Mutex<Option<ViewerIo>>,
    approvals: Mutex<Vec<PendingApproval>>,
    online: Mutex<HashMap<String, u32>>,
    active_host_sessions: Mutex<BTreeMap<u64, ActiveHostSession>>,
    registry: Arc<ViewportRegistry>,
    telemetry: Arc<Mutex<Telemetry>>,
    adaptive: Mutex<AdaptiveBitrate>,
    /// Broadcasts quality-preset changes to secondary monitor-window sessions.
    quality_tx: tokio::sync::watch::Sender<StreamQuality>,
    viewer_generation: AtomicU64,
    viewer_cancel: Mutex<Option<tokio::sync::watch::Sender<bool>>>,
    router: Mutex<InputRouter>,
    bridge: Arc<BridgeState>,
    video_size: Arc<Mutex<(u32, u32)>>,
    input_seq: AtomicU64,
    monitor_windows: Mutex<BTreeMap<u8, MonitorStreamHandle>>,
    data_dir: PathBuf,
    layout: Arc<LayoutStore>,
    vdd_status: Mutex<String>,
    vdd_default_side: AtomicU8,
}

// ---------------------------------------------------------------------------
// Monitor-window component handoff
// ---------------------------------------------------------------------------

struct PendingMonitorWindow {
    monitor_id: u8,
    shared: Arc<ViewportShared>,
    controller: Arc<DesktopController>,
    /// 0 = pending, 1 = component took context, 2 = window creation failed.
    status: Arc<std::sync::atomic::AtomicU8>,
}

static MONITOR_WINDOW_SLOT: Mutex<Option<PendingMonitorWindow>> = Mutex::new(None);
static MONITOR_WINDOW_READY: std::sync::Condvar = std::sync::Condvar::new();

/// Non-blocking join: hand the thread handle to a tiny reaper so neither the
/// UI thread nor a Tokio worker waits on window teardown.
fn reap_join(join: std::thread::JoinHandle<()>) {
    let _ = std::thread::Builder::new()
        .name("rustmote-reap".to_string())
        .spawn(move || {
            let _ = join.join();
        });
}

/// Context consumed by the `MonitorWindowRoot` component when its window loads.
pub struct MonitorWindowContext {
    pub monitor_id: u8,
    pub shared: Arc<ViewportShared>,
    pub controller: Arc<DesktopController>,
}

/// Take the pending monitor-window context on the engine thread (called once
/// per spawned window by [`crate::MonitorWindowRoot`]).
#[must_use]
pub fn take_monitor_window_context() -> Option<MonitorWindowContext> {
    let mut guard = MONITOR_WINDOW_SLOT
        .lock()
        .unwrap_or_else(|p| p.into_inner());
    let pending = guard.take()?;
    pending.status.store(1, Ordering::Release);
    MONITOR_WINDOW_READY.notify_all();
    Some(MonitorWindowContext {
        monitor_id: pending.monitor_id,
        shared: pending.shared,
        controller: pending.controller,
    })
}

fn core_orientation(orientation: rustmote_proto::Orientation) -> DisplayOrientation {
    match orientation {
        rustmote_proto::Orientation::Landscape => DisplayOrientation::Landscape,
        rustmote_proto::Orientation::Portrait => DisplayOrientation::Portrait,
        rustmote_proto::Orientation::LandscapeFlipped => DisplayOrientation::LandscapeFlipped,
        rustmote_proto::Orientation::PortraitFlipped => DisplayOrientation::PortraitFlipped,
    }
}

/// Match a virtual monitor strictly by `(adapter_luid, target_id)`. SudoVDA
/// exposes every virtual monitor on the same adapter LUID, so matching only
/// the LUID would hand Peer 2 Peer 1's monitor.
fn match_virtual_monitor(
    topology: &DisplayTopology,
    binding_for: impl Fn(MonitorId) -> Option<rustmote_win_host::MonitorBinding>,
    adapter_luid: u64,
    target_id: u32,
) -> Option<(MonitorId, rustmote_core::MonitorInfo)> {
    topology.monitors.iter().find_map(|monitor| {
        if !monitor.is_virtual {
            return None;
        }
        let binding = binding_for(monitor.id)?;
        (binding.adapter_luid == adapter_luid && binding.target_id == target_id)
            .then(|| (monitor.id, monitor.clone()))
    })
}

/// Wait until the freshly attached virtual monitor is enumerated by the
/// topology provider (matching adapter LUID + target id), then return its
/// stable `MonitorId`. Never falls back to another monitor.
async fn wait_for_virtual_monitor(
    provider: &WinMonitorProvider,
    adapter_luid: u64,
    target_id: u32,
    timeout: Duration,
) -> Option<(MonitorId, rustmote_core::MonitorInfo)> {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if let Ok(topology) = provider.topology_now()
            && let Some(found) = match_virtual_monitor(
                &topology,
                |id| provider.binding(id),
                adapter_luid,
                target_id,
            )
        {
            return Some(found);
        }
        if tokio::time::Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn apply_host_topology(
    mirror: &mut HostTopologyMirror,
    input: &mut rustmote_win_host::InputController,
    latest: DisplayTopology,
) -> bool {
    let changed = mirror.update(latest.clone());
    input.set_topology(latest);
    changed
}

// ---------------------------------------------------------------------------
// Controller
// ---------------------------------------------------------------------------

impl DesktopController {
    pub fn new(bridge: Arc<BridgeState>) -> Result<Arc<Self>, String> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("rustmote-runtime")
            .enable_all()
            .build()
            .map_err(|err| format!("tokio runtime: {err}"))?;
        let store = Arc::new(
            DpapiSecretStore::for_current_user().map_err(|err| format!("DPAPI store: {err}"))?,
        );
        let secret = load_or_create_device_secret(store.as_ref())
            .map_err(|err| format!("load device secret: {err}"))?;
        let acl = AclStore::with_secret_store(store.clone(), ACL_SECRET_NAME)
            .map_err(|err| format!("load ACL: {err}"))?;
        let relay = RelayConfig::load(store.as_ref()).map_err(|e| format!("load relay: {e}"))?;
        let endpoint_id = secret.public().to_string();
        let data_dir = default_data_dir().unwrap_or_else(|| std::env::temp_dir().join("Rustmote"));
        let layout = Arc::new(LayoutStore::new(&data_dir));
        let probe_backend = SudoVdaBackend::new(data_dir.clone());
        let probe_status = rustmote_win_host::vdd::installer::detect_status(&probe_backend);
        let vdd_status = rustmote_win_host::vdd::installer::status_badge(&probe_status);
        let startup_sweep = probe_status.is_ready().then(|| probe_backend.sweep_stale());
        let autostart_enabled = autostart::is_enabled();
        let (quality_tx, _) = tokio::sync::watch::channel(StreamQuality::Full);
        let mut state = UiState {
            hosting: false,
            host_sessions: 0,
            host_status: "Host idle".to_string(),
            pairing: None,
            viewer: ViewerUi::default(),
            logs: Vec::new(),
            minimize_to_tray: false,
        };
        state.log(format!("Device endpoint: {}", short_id(&endpoint_id)));
        state.log(if autostart_enabled {
            "Start at Windows login is enabled (HKCU Run value present)"
        } else {
            "Start at Windows login is disabled"
        });
        if let Some(Ok(count)) = startup_sweep
            && count > 0
        {
            state.log(format!("Cleaned {count} stale virtual display(s) from a previous run"));
        } else if let Some(Err(err)) = startup_sweep {
            state.log(format!("Startup virtual display sweep failed: {err}"));
        }
        Ok(Arc::new(Self {
            runtime,
            secret,
            store,
            relay_status: Mutex::new(relay_label(&relay)),
            relay: Mutex::new(relay),
            rebinding: AtomicBool::new(false),
            session_requests: Mutex::new(BTreeMap::new()),
            revoke_request: Mutex::new(None),
            audio: Mutex::new(Vec::new()),
            transfers: TransferHub::new(Arc::new(DirectorySink::new(download_dir()))),
            transfer_seq: AtomicU64::new(1),
            acl: Arc::new(RwLock::new(acl)),
            endpoint: tokio::sync::Mutex::new(None),
            state: Mutex::new(state),
            autostart: Mutex::new(autostart_enabled),
            host: Mutex::new(None),
            viewer_task: Mutex::new(None),
            viewer_io: Mutex::new(None),
            approvals: Mutex::new(Vec::new()),
            online: Mutex::new(HashMap::new()),
            active_host_sessions: Mutex::new(BTreeMap::new()),
            registry: Arc::new(ViewportRegistry::new()),
            telemetry: Arc::new(Mutex::new(Telemetry::new())),
            adaptive: Mutex::new(AdaptiveBitrate::default()),
            quality_tx,
            viewer_generation: AtomicU64::new(0),
            viewer_cancel: Mutex::new(None),
            router: Mutex::new(InputRouter::new()),
            bridge,
            video_size: Arc::new(Mutex::new((0, 0))),
            input_seq: AtomicU64::new(0),
            monitor_windows: Mutex::new(BTreeMap::new()),
            data_dir,
            layout,
            vdd_status: Mutex::new(vdd_status),
            vdd_default_side: AtomicU8::new(0),
        }))
    }

    #[must_use]
    pub fn endpoint_id(&self) -> String {
        self.secret.public().to_string()
    }

    #[must_use]
    pub fn bridge_state(&self) -> Arc<BridgeState> {
        self.bridge.clone()
    }

    #[must_use]
    pub fn main_viewport(&self) -> Arc<ViewportShared> {
        self.registry.main.clone()
    }

    #[must_use]
    pub fn snapshot(&self) -> AppSnapshot {
        self.prune_expired_approvals();
        let peers = {
            let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
            let online = self.online.lock().unwrap_or_else(|p| p.into_inner());
            let mut peers: Vec<PeerUi> = acl
                .peers()
                .map(|peer| {
                    let id = peer.peer_id().map(|id| id.to_string()).unwrap_or_default();
                    PeerUi {
                        endpoint_id: id.clone(),
                        display_name: peer.display_name.clone(),
                        permissions: peer.permissions.bits(),
                        online: online.get(&id).copied().unwrap_or(0) > 0,
                        last_seen_us: peer.last_seen_us,
                    }
                })
                .collect();
            peers.sort_by(|a, b| a.display_name.cmp(&b.display_name));
            peers
        };
        let pending_approvals: Vec<PendingApprovalUi> = self
            .approvals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .iter()
            .map(|pending| pending.ui.clone())
            .collect();
        let session_prompt = {
            let mut requests = self.session_requests.lock().unwrap_or_else(|p| p.into_inner());
            let now = Instant::now();
            requests.retain(|_, req| req.expires_at > now && !req.respond.is_closed());
            requests.first_key_value().map(|(&id, req)| SessionPrompt {
                id,
                device_name: req.peer.display_name.clone(),
                endpoint_id: req.peer.peer_id().map(|id| id.to_string()).unwrap_or_default(),
                seconds_left: req.expires_at.saturating_duration_since(now).as_secs() + 1,
            })
        };
        let host_session_list = {
            let sessions = self
                .active_host_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            sessions
                .iter()
                .map(|(&id, session)| {
                    let has_control = peers
                        .iter()
                        .any(|peer| {
                            peer.endpoint_id == session.peer_id
                                && peer.permissions & PeerPermissions::CONTROL_INPUT.bits() != 0
                        });
                    HostSessionUi {
                        id,
                        peer_id: session.peer_id.clone(),
                        peer_name: session.peer_name.clone(),
                        monitor_id: *session
                            .monitor_id
                            .lock()
                            .unwrap_or_else(|p| p.into_inner()),
                        has_control,
                        input_blocked: *session.input_blocked.borrow(),
                        connected_secs: session.connected_at.elapsed().as_secs(),
                    }
                })
                .collect()
        };
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut viewer = state.viewer.clone();
        viewer.open_monitor_windows = self.registry.monitor_ids();
        viewer.viewport = self.registry.main.metrics();
        {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|p| p.into_inner());
            telemetry.apply_viewport(
                viewer.viewport.frames_rendered,
                viewer.viewport.last_render_us,
            );
            viewer.hud = telemetry.clone();
        }
        viewer.raw_scancode = self
            .router
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .raw_scancode();
        let input_mode_label = if viewer.raw_scancode {
            InputModeLabel::RawScancode.as_str()
        } else {
            InputModeLabel::UnicodeIme.as_str()
        };
        let vdd_active = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map_or(0, |host| host.vdd.active_count() as u32);
        let vdd_status = self
            .vdd_status
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        let vdd_side = self.vdd_default_side().as_str();
        AppSnapshot {
            endpoint_id: self.secret.public().to_string(),
            device_name: DEFAULT_DEVICE_NAME.to_string(),
            hosting: state.hosting,
            host_sessions: state.host_sessions,
            host_session_list,
            host_status: state.host_status.clone(),
            pairing: state.pairing.clone(),
            pending_approvals,
            session_prompt,
            revoke_prompt: self
                .revoke_request
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone(),
            audio: self.audio_snapshot(),
            transfers: self.transfers.transfers(),
            transfer_sessions: self.transfers.sessions(),
            relay_status: self.relay_status.lock().unwrap_or_else(|p| p.into_inner()).clone(),
            peers,
            viewer,
            logs: state.logs.clone(),
            minimize_to_tray: state.minimize_to_tray,
            autostart_enabled: *self.autostart.lock().unwrap_or_else(|p| p.into_inner()),
            input_mode_label,
            vdd_status,
            vdd_side,
            vdd_active,
        }
    }

    fn log(&self, message: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .log(message);
    }

    /// Public sink for UI-originated failures so they land in the activity log
    /// instead of only in `env_logger` output.
    pub fn record(&self, message: impl Into<String>) {
        self.log(message);
    }

    #[must_use]
    pub fn vdd_default_side(&self) -> VirtualDisplaySide {
        match self.vdd_default_side.load(Ordering::Relaxed) {
            1 => VirtualDisplaySide::Left,
            2 => VirtualDisplaySide::Above,
            3 => VirtualDisplaySide::Below,
            _ => VirtualDisplaySide::Right,
        }
    }

    pub fn cycle_vdd_default_side(&self) {
        let next = self.vdd_default_side().next();
        let code = match next {
            VirtualDisplaySide::Right => 0,
            VirtualDisplaySide::Left => 1,
            VirtualDisplaySide::Above => 2,
            VirtualDisplaySide::Below => 3,
        };
        self.vdd_default_side.store(code, Ordering::Relaxed);
    }

    fn refresh_vdd_status(&self, vdd: &VirtualDisplayManager) {
        let status = vdd.driver_status();
        *self.vdd_status.lock().unwrap_or_else(|p| p.into_inner()) =
            rustmote_win_host::vdd::installer::status_badge(&status);
    }

    /// Open the official SudoVDA releases page (never elevates or auto-installs).
    pub fn open_vdd_install_page(&self) {
        match rustmote_win_host::vdd::installer::open_install_page() {
            Ok(()) => self.log("Opened SudoVDA releases page in browser"),
            Err(err) => self.log(format!("Open SudoVDA install page failed: {err}")),
        }
    }

    /// Emergency "Remove Virtual Displays" recovery: detach every managed
    /// monitor and sweep any stale GUIDs recorded by a previous instance.
    pub fn remove_virtual_displays(&self) {
        let mut removed = 0usize;
        let mut last_err = None;
        let host_guard = self.host.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(host) = host_guard.as_ref() {
            removed += host.vdd.detach_all();
            host.governor
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clear_active();
            match host.vdd.sweep_stale() {
                Ok(count) => removed += count,
                Err(err) => last_err = Some(err.to_string()),
            }
            self.refresh_vdd_status(&host.vdd);
        } else {
            let backend = SudoVdaBackend::new(self.data_dir.clone());
            match backend.sweep_stale() {
                Ok(count) => removed += count,
                Err(err) => last_err = Some(err.to_string()),
            }
        }
        drop(host_guard);
        match last_err {
            Some(err) => self.log(format!(
                "Remove virtual displays: detached {removed}, sweep error: {err}"
            )),
            None => self.log(format!(
                "Remove virtual displays: detached {removed} virtual display(s)"
            )),
        }
    }

    fn prune_expired_approvals(&self) {
        let mut approvals = self.approvals.lock().unwrap_or_else(|p| p.into_inner());
        approvals.retain(|pending| pending.created_at.elapsed() < APPROVAL_TIMEOUT);
    }

    async fn ensure_endpoint_async(&self) -> Result<Arc<RustmoteEndpoint>, TransportError> {
        let mut guard = self.endpoint.lock().await;
        if let Some(endpoint) = guard.as_ref().filter(|ep| !ep.endpoint().is_closed()) {
            return Ok(endpoint.clone());
        }
        let relay = self.relay.lock().unwrap_or_else(|p| p.into_inner()).clone();
        let endpoint = Arc::new(
            RustmoteEndpoint::bind(TransportConfig {
                secret_key: Some(self.secret.clone()),
                relay,
                ..Default::default()
            })
            .await?,
        );
        *guard = Some(endpoint.clone());
        Ok(endpoint)
    }

    fn ensure_endpoint(self: &Arc<Self>) -> Result<Arc<RustmoteEndpoint>, String> {
        self.runtime
            .block_on(self.ensure_endpoint_async())
            .map_err(|err| format!("bind endpoint: {err}"))
    }

    fn attach_audio(&self, audio: &Arc<SessionAudio>) -> WindowsAudio {
        let mut sessions = self.audio.lock().unwrap_or_else(|p| p.into_inner());
        sessions.retain(|slot| slot.strong_count() > 0);
        sessions.push(Arc::downgrade(audio));
        WindowsAudio::start(audio)
    }

    fn audio_snapshot(&self) -> Vec<AudioUi> {
        self.audio.lock().unwrap_or_else(|p| p.into_inner()).iter()
            .filter_map(std::sync::Weak::upgrade)
            .filter_map(|audio| {
                let flags = audio.flags();
                (flags & session_audio::AVAILABLE != 0).then(|| AudioUi {
                    id: audio.id(),
                    host: audio.is_host(),
                    peer: audio.peer_id().to_string(),
                    mic: flags & session_audio::MICROPHONE != 0,
                    speaker: flags & session_audio::SPEAKER != 0,
                })
            }).collect()
    }

    pub fn toggle_audio(&self, id: u64, microphone: bool) {
        let session = self.audio.lock().unwrap_or_else(|p| p.into_inner()).iter()
            .filter_map(std::sync::Weak::upgrade).find(|audio| audio.id() == id);
        if let Some(audio) = session {
            let flags = audio.flags();
            if microphone {
                audio.set_mic(flags & session_audio::MICROPHONE == 0);
            } else {
                audio.set_speaker(flags & session_audio::SPEAKER == 0);
            }
        }
    }

    pub fn relay_setting(&self) -> String {
        self.relay.lock().unwrap_or_else(|p| p.into_inner()).setting()
    }

    fn next_transfer_session(&self) -> u64 {
        self.transfer_seq.fetch_add(1, Ordering::Relaxed)
    }

    /// Primary viewer session allowed to send files right now (secondary
    /// monitor windows never register a transfer session).
    #[must_use]
    pub fn viewer_transfer_session(&self) -> Option<u64> {
        self.transfers
            .sessions()
            .into_iter()
            .find(|session| !session.host)
            .map(|session| session.id)
    }

    /// Host-side session streaming to one peer, if that peer is connected.
    #[must_use]
    pub fn host_transfer_session(&self, peer: &str) -> Option<u64> {
        self.transfers
            .sessions()
            .into_iter()
            .find(|session| session.host && session.peer == peer)
            .map(|session| session.id)
    }

    pub fn send_file(&self, session: u64, path: &std::path::Path) -> Result<u64, String> {
        self.transfers
            .send_path(session, path)
            .map_err(|err| err.to_string())
    }

    pub fn answer_transfer(&self, id: u64, accept: bool) {
        self.transfers.decide(id, accept);
    }

    pub fn cancel_transfer(&self, id: u64) {
        self.transfers.cancel(id);
    }

    /// Files dropped on the window go to the peer of the live viewer session.
    fn send_dropped_files(&self) {
        let dropped = self.bridge.take_dropped_files();
        if dropped.is_empty() {
            return;
        }
        let Some(session) = self.viewer_transfer_session() else {
            self.log("Drag and drop needs an active session".to_string());
            return;
        };
        for path in dropped {
            match self.send_file(session, &path) {
                Ok(_) => self.log(format!("Offering {}", path.display())),
                Err(err) => self.log(format!("Cannot send {}: {err}", path.display())),
            }
        }
    }

    pub fn apply_relay(self: &Arc<Self>, setting: &str) {
        if self.rebinding.swap(true, Ordering::AcqRel) { return; }
        let controller = self.clone();
        let setting_copy = setting.to_owned();
        *self.relay_status.lock().unwrap_or_else(|p| p.into_inner()) = "Switching relay…".into();
        self.runtime.spawn_blocking(move || {
            let result = RelayConfig::from_setting(setting_copy.as_str())
                .map_err(|e| e.to_string())
                .and_then(|relay| {
                    let label = relay_label(&relay);
                    controller.rebind_endpoint(relay)?;
                    Ok(label)
                });
            let status = result.unwrap_or_else(|err| format!("Relay error · {err}"));
            controller.log(status.clone());
            *controller.relay_status.lock().unwrap_or_else(|p| p.into_inner()) = status;
            controller.rebinding.store(false, Ordering::Release);
        });
    }

    /// Called only on the blocking pool. The endpoint lock serializes dials
    /// with shutdown, so a new router cannot inherit the previous identity binding.
    fn rebind_endpoint(self: &Arc<Self>, relay: RelayConfig) -> Result<(), String> {
        relay.save(self.store.as_ref()).map_err(|e| e.to_string())?;
        self.disconnect_viewer();
        let router = self.take_host();
        let restart = router.is_some();
        self.runtime.block_on(async {
            let mut slot = self.endpoint.lock().await;
            if let Some(router) = router {
                let _ = router.shutdown().await;
            }
            if let Some(old) = slot.take() {
                old.endpoint().close().await;
            }
            *self.relay.lock().unwrap_or_else(|p| p.into_inner()) = relay;
        });
        let endpoint = self.ensure_endpoint()?;
        if restart { self.start_host_on(endpoint)?; }
        Ok(())
    }

    pub fn answer_session(&self, id: u64, allow: bool) {
        let pending = self.session_requests.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
        if let Some(request) = pending {
            let _ = request.respond.send(allow && Instant::now() < request.expires_at);
        }
    }

    /// "Always allow": admit this session and grant the peer `PERM_UNATTENDED`,
    /// so its future connections skip the 30 s consent prompt until the
    /// permission is turned off again in Paired devices.
    pub fn answer_session_always(&self, id: u64) {
        let pending = self.session_requests.lock().unwrap_or_else(|p| p.into_inner()).remove(&id);
        let Some(request) = pending else {
            return;
        };
        let allowed = Instant::now() < request.expires_at;
        let _ = request.respond.send(allowed);
        if !allowed {
            return;
        }
        let Some(peer_id) = request.peer.peer_id() else {
            return;
        };
        let current = {
            let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
            acl.get(&peer_id)
                .map_or(PeerPermissions::NONE, |peer| peer.permissions)
        };
        let next = always_allow_permissions(current);
        match self.set_peer_permissions(&peer_id.to_string(), next) {
            Ok(()) => self.log(format!(
                "Always allowing {} — future connections skip the approval prompt",
                request.peer.display_name
            )),
            Err(err) => self.log(format!(
                "Could not save auto-approve for {}: {err}",
                request.peer.display_name
            )),
        }
    }

    // -- Host mode ---------------------------------------------------------

    pub fn start_host(self: &Arc<Self>) -> Result<(), String> {
        if self.rebinding.load(Ordering::Acquire) {
            return Err("Relay switch in progress".into());
        }
        self.start_host_on(self.ensure_endpoint()?)
    }

    fn start_host_on(self: &Arc<Self>, endpoint: Arc<RustmoteEndpoint>) -> Result<(), String> {
        if self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let provider =
            Arc::new(WinMonitorProvider::new().map_err(|err| format!("monitor provider: {err}"))?);
        let pipelines = Arc::new(
            PipelineManager::new(provider.clone(), PipelineConfig::default())
                .map_err(|err| format!("pipeline manager: {err}"))?,
        );
        let backend = Arc::new(SudoVdaBackend::new(self.data_dir.clone()));
        let vdd = Arc::new(VirtualDisplayManager::new(backend));
        let vdd_driver = vdd.driver_status();
        *self.vdd_status.lock().unwrap_or_else(|p| p.into_inner()) =
            rustmote_win_host::vdd::installer::status_badge(&vdd_driver);
        let governor = Arc::new(Mutex::new(VirtualDisplayGovernor::new()));
        {
            let governor_hook = governor.clone();
            vdd.set_release_hook(move |peer| {
                governor_hook
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .release_peer(peer);
            });
        }
        let layout = self.layout.clone();
        let (approval_tx, mut approval_rx) = mpsc::channel::<PairApprovalRequest>(8);
        let pairing = Arc::new(PairingHost::new(
            endpoint.id(),
            DEFAULT_DEVICE_NAME,
            self.acl.clone(),
            Some(approval_tx),
        ));
        let mut capabilities = HostCapabilities::SCREEN_HOST
            .union(HostCapabilities::INPUT_HOST)
            .union(HostCapabilities::UNICODE_IME)
            .union(HostCapabilities::RAW_SCANCODE)
            .union(HostCapabilities::PRIMARY);
        if vdd_driver.is_ready() {
            capabilities.insert(HostCapabilities::VIRTUAL_DISPLAY);
        }
        let (server, mut accepted_rx) = SessionServer::new(
            DEFAULT_DEVICE_NAME,
            OsKind::Windows,
            capabilities,
            self.acl.clone(),
        );
        let (consent_tx, mut consent_rx) = mpsc::channel(8);
        let server = Arc::new(server.with_consent(consent_tx));
        let controller = self.clone();
        let consent_task = self.runtime.spawn(async move {
            while let Some(request) = consent_rx.recv().await {
                let mut pending = controller.session_requests.lock().unwrap_or_else(|p| p.into_inner());
                pending.retain(|_, r| !r.respond.is_closed());
                if pending.len() < 8 && !request.respond.is_closed() {
                    pending.insert(controller.next_request_id(), request);
                }
            }
        });
        let router = {
            let _enter = self.runtime.enter();
            Arc::new(
                Router::builder(endpoint.endpoint().clone())
                    .accept(ALPN_PAIR, pairing.clone())
                    .accept(ALPN_SESSION, server.clone())
                    .spawn(),
            )
        };
        let host = HostRuntime {
            router,
            pairing: pairing.clone(),
            server,
            pipelines,
            provider,
            vdd,
            governor,
            layout,
            tasks: Mutex::new(Vec::new()),
        };
        if vdd_driver.is_ready() {
            self.log(format!(
                "Extended Display backend ready: {}",
                rustmote_win_host::vdd::installer::status_badge(&vdd_driver)
            ));
        } else {
            self.log("Extended Display optional backend unavailable; standard remote desktop still works");
        }

        // Approval requests → pending approval modal.
        let controller = self.clone();
        let approvals_task = self.runtime.spawn(async move {
            while let Some(PairApprovalRequest { request, respond }) = approval_rx.recv().await {
                let id = controller.next_request_id();
                controller
                    .approvals
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .push(PendingApproval {
                        id,
                        ui: PendingApprovalUi {
                            id,
                            endpoint_id: request.endpoint_id.to_string(),
                            device_name: request.device_name,
                            sas: request.sas.0,
                            mode: request.mode,
                        },
                        sender: Some(respond),
                        created_at: Instant::now(),
                    });
                controller.log("Incoming pairing request awaiting SAS approval");
            }
        });
        // Accepted sessions → host session loops.
        let controller = self.clone();
        let sessions_task = self.runtime.spawn(async move {
            while let Some(session) = accepted_rx.recv().await {
                let controller = controller.clone();
                tokio::spawn(async move {
                    controller.run_host_session(session).await;
                });
            }
        });
        // Pairing window watch (rotations after failed attempts).
        let mut watch = pairing.window_watch();
        let controller = self.clone();
        let window_task = self.runtime.spawn(async move {
            while watch.changed().await.is_ok() {
                let info = watch.borrow().clone();
                controller.on_pairing_window_changed(info);
            }
        });
        host.tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .extend([approvals_task, sessions_task, window_task, consent_task]);
        *self.host.lock().unwrap_or_else(|p| p.into_inner()) = Some(host);
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.hosting = true;
            state.host_status = format!("Hosting on {}", short_id(&endpoint.id().to_string()));
            state.log("Host mode started (pairing + session ALPNs active)");
        }
        Ok(())
    }

    pub fn stop_host(&self) {
        if let Some(router) = self.take_host() {
            // Router::shutdown also closes its endpoint, so remove it first.
            self.runtime.block_on(self.endpoint.lock()).take();
            self.runtime.spawn(async move { let _ = router.shutdown().await; });
        }
    }

    fn take_host(&self) -> Option<Arc<Router>> {
        let host = self.host.lock().unwrap_or_else(|p| p.into_inner()).take()?;
        host.pairing.close_window();
        {
            let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
            let ids: Vec<EndpointId> = acl.peers().filter_map(|peer| peer.peer_id()).collect();
            for id in ids {
                host.server.close_peer_connections(&id);
            }
        }
        for task in host
            .tasks
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .drain(..)
        {
            task.abort();
        }
        host.vdd.shutdown();
        host.pipelines.shutdown();
        self.session_requests.lock().unwrap_or_else(|p| p.into_inner()).clear();
        self.approvals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        {
            let mut sessions = self
                .active_host_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            for session in sessions.values() {
                let _ = session.cancel.send(true);
            }
            sessions.clear();
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.hosting = false;
            state.host_sessions = 0;
            state.pairing = None;
            state.host_status = "Host stopped".to_string();
            state.log("Host mode stopped; active sessions closed");
        }
        Some(host.router)
    }

    /// Close one active inbound viewer connection. The session loop observes
    /// its cancel watch and tears down the transport, pipeline subscription and
    /// input state; the row disappears from the snapshot when the guard drops.
    /// The connection is closed with `CLOSE_DECLINED` so the kicked viewer's
    /// auto-reconnect treats it as a deliberate rejection and stays stopped.
    pub fn disconnect_host_session(&self, id: u64) {
        let peer_name = {
            let sessions = self
                .active_host_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(session) = sessions.get(&id) else {
                return;
            };
            session.kicked.store(true, Ordering::Release);
            let _ = session.cancel.send(true);
            session.peer_name.clone()
        };
        self.log(format!("Disconnecting viewer: {peer_name}"));
    }

    /// Pause or resume input injection for one live host connection. Pausing
    /// releases held keys/buttons immediately and keeps the peer ACL intact;
    /// clipboard and video keep flowing.
    pub fn set_host_session_input_blocked(&self, id: u64, blocked: bool) {
        let peer_name = {
            let sessions = self
                .active_host_sessions
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            let Some(session) = sessions.get(&id) else {
                return;
            };
            let _ = session.input_blocked.send_replace(blocked);
            session.peer_name.clone()
        };
        self.log(format!(
            "Input {} for viewer {peer_name}",
            if blocked { "paused" } else { "resumed" }
        ));
    }

    pub fn toggle_host(self: &Arc<Self>) {
        if self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            self.stop_host();
        } else if let Err(err) = self.start_host() {
            self.log(format!("Start host failed: {err}"));
        }
    }

    fn next_request_id(&self) -> u64 {
        static NEXT: AtomicU64 = AtomicU64::new(1);
        NEXT.fetch_add(1, Ordering::Relaxed)
    }

    fn on_pairing_window_changed(&self, info: Option<rustmote_transport::PairingWindowInfo>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        match info {
            Some(info) => {
                if let Some(existing) = state.pairing.as_ref()
                    && existing.pin == info.pin
                    && existing.qr_text == info.qr_text
                {
                    return;
                }
                let rotated = state.pairing.is_some();
                let (qr_svg_markup, qr_error) = match qr_svg(&info.qr_text) {
                    Ok(svg) => (svg, None),
                    Err(err) => (String::new(), Some(err)),
                };
                state.pairing = Some(PairingUi {
                    qr_text: info.qr_text,
                    qr_svg: qr_svg_markup,
                    pin: info.pin,
                    opened_at: Instant::now(),
                    rotated,
                    qr_error,
                });
            }
            None => state.pairing = None,
        }
    }

    pub fn open_pairing_window(self: &Arc<Self>) -> Result<(), String> {
        let endpoint = self.ensure_endpoint()?;
        let pairing = {
            let host = self.host.lock().unwrap_or_else(|p| p.into_inner());
            host.as_ref()
                .map(|host| host.pairing.clone())
                .ok_or_else(|| "Start host mode before opening a pairing window".to_string())?
        };
        let relay_url = endpoint.addr().addrs.iter().find_map(|addr| match addr {
            TransportAddr::Relay(url) => Some(url.clone()),
            _ => None,
        });
        let lan_addrs = local_lan_addrs(&endpoint);
        let info = pairing
            .open_window(Instant::now(), unix_now_secs(), relay_url, &lan_addrs)
            .map_err(|err| format!("open pairing window: {err}"))?;
        let (qr_svg_markup, qr_error) = match qr_svg(&info.qr_text) {
            Ok(svg) => (svg, None),
            Err(err) => (String::new(), Some(err)),
        };
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        state.pairing = Some(PairingUi {
            qr_text: info.qr_text,
            qr_svg: qr_svg_markup,
            pin: info.pin,
            opened_at: Instant::now(),
            rotated: false,
            qr_error,
        });
        state.log("Pairing window open for 120 s (QR ticket valid 60 s)");
        Ok(())
    }

    pub fn close_pairing_window(&self) {
        if let Some(host) = self.host.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            host.pairing.close_window();
        }
        self.state.lock().unwrap_or_else(|p| p.into_inner()).pairing = None;
    }

    pub fn approve_pairing(&self, id: u64, permissions: u8) {
        let removed = {
            let mut approvals = self.approvals.lock().unwrap_or_else(|p| p.into_inner());
            approvals
                .iter()
                .position(|pending| pending.id == id)
                .map(|index| approvals.remove(index))
        };
        let Some(mut pending) = removed else {
            return;
        };
        let perms = (permissions != 0).then(|| PeerPermissions::from_bits(permissions));
        if let Some(sender) = pending.sender.take() {
            let _ = sender.send(perms);
        }
        self.log(if perms.is_some() {
            format!(
                "Approved {} (SAS {:04})",
                pending.ui.device_name, pending.ui.sas
            )
        } else {
            format!(
                "Rejected {} (SAS {:04})",
                pending.ui.device_name, pending.ui.sas
            )
        });
    }

    /// Ask before revoking: the ACL entry is deleted and the peer must pair
    /// again with QR/PIN, so a single misclick must not do it.
    pub fn request_revoke(&self, endpoint_id: &str) {
        let display_name = {
            let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
            acl.peers()
                .find(|peer| peer.peer_id().is_some_and(|id| id.to_string() == endpoint_id))
                .map(|peer| peer.display_name.clone())
                .unwrap_or_else(|| short_id(endpoint_id))
        };
        *self
            .revoke_request
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(RevokeUi {
            endpoint_id: endpoint_id.to_string(),
            display_name,
        });
    }

    pub fn answer_revoke(&self, endpoint_id: &str, confirm: bool) {
        let pending = self
            .revoke_request
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take();
        if !confirm || pending.as_ref().is_none_or(|ui| ui.endpoint_id != endpoint_id) {
            return;
        }
        match self.revoke_peer(endpoint_id) {
            Ok(()) => self.log(format!("Revoked {}", short_id(endpoint_id))),
            Err(err) => self.log(format!("Revoke failed: {err}")),
        }
    }

    pub fn revoke_peer(&self, endpoint_id: &str) -> Result<(), String> {
        let id: EndpointId = endpoint_id
            .trim()
            .parse()
            .map_err(|_| "invalid endpoint id".to_string())?;
        if let Some(host) = self.host.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            host.server
                .revoke_peer(&id)
                .map_err(|err| err.to_string())?;
        } else {
            self.acl
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .revoke(&id)
                .map_err(|err| err.to_string())?;
        }
        let outgoing = self.state.lock().unwrap_or_else(|p| p.into_inner()).viewer.peer_id.clone();
        if outgoing == id.to_string() {
            self.disconnect_viewer();
        }
        self.log(format!("Revoked {}", short_id(endpoint_id)));
        Ok(())
    }

    pub fn set_peer_permissions(&self, endpoint_id: &str, permissions: u8) -> Result<(), String> {
        let id: EndpointId = endpoint_id
            .trim()
            .parse()
            .map_err(|_| "invalid endpoint id".to_string())?;
        let perms = PeerPermissions::from_bits(permissions);
        if let Some(host) = self.host.lock().unwrap_or_else(|p| p.into_inner()).as_ref() {
            host.server
                .set_permissions(&id, perms)
                .map_err(|err| err.to_string())?;
        } else {
            self.acl
                .write()
                .unwrap_or_else(|p| p.into_inner())
                .set_permissions(&id, perms)
                .map_err(|err| err.to_string())?;
        }
        self.log(format!(
            "Permissions for {} set to 0x{:02x}",
            short_id(endpoint_id),
            perms.bits()
        ));
        Ok(())
    }

    // -- Viewer pairing + sessions ----------------------------------------

    pub fn pair_with_pin(self: &Arc<Self>, endpoint_id: &str, pin: &str) -> Result<(), String> {
        let host_id: EndpointId = endpoint_id
            .trim()
            .parse()
            .map_err(|_| "invalid host EndpointId".to_string())?;
        validate_pin(pin.trim())?;
        let pin = pin.trim().to_string();
        self.abort_viewer();
        self.begin_viewer_teardown_state(Some(host_id.to_string()));
        let (generation, mut cancel_rx) = self.new_viewer_attempt();
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = true;
            state.viewer.connected = false;
            state.viewer.status = "Pairing with PIN…".to_string();
            state.viewer.sas = None;
            state.log(format!(
                "Pairing with {} via 6-digit PIN",
                short_id(&host_id.to_string())
            ));
        }
        let controller = self.clone();
        let handle = self.runtime.spawn(async move {
            let endpoint = match controller.ensure_endpoint_async().await {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    controller.viewer_failed_if_current(generation, format!("bind endpoint: {err}"));
                    return;
                }
            };
            let local_id = endpoint.id();
            let dial = tokio::select! {
                _ = wait_viewer_cancel(&mut cancel_rx) => return,
                result = tokio::time::timeout(
                    DIAL_TIMEOUT,
                    endpoint
                        .endpoint()
                        .connect(endpoint.peer_addr(host_id, None, &[]), ALPN_PAIR),
                ) => result,
            };
            let conn = match dial {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    controller.viewer_failed_if_current(generation, format!("pairing connect: {err}"));
                    return;
                }
                Err(_) => {
                    controller.viewer_failed_if_current(
                        generation,
                        "pairing connect timed out".to_string(),
                    );
                    return;
                }
            };
            let notify = controller.clone();
            let outcome = tokio::select! {
                _ = wait_viewer_cancel(&mut cancel_rx) => {
                    conn.close(VarInt::from_u32(0), b"cancelled");
                    return;
                }
                outcome = pair_with_pin(
                    &conn,
                    local_id,
                    DEFAULT_DEVICE_NAME,
                    OsKind::Windows,
                    &pin,
                    move |sas| notify.on_viewer_sas(sas.0),
                ) => outcome,
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    controller.viewer_failed_if_current(generation, format!("pairing failed: {err}"));
                    return;
                }
            };
            if let Err(err) = controller.store_paired_peer(outcome.peer) {
                controller.viewer_failed_if_current(generation, format!("persist ACL: {err}"));
                return;
            }
            let host_name = controller.peer_name(&host_id);
            controller.log(format!(
                "Paired with {} (SAS {:04}); connecting session",
                host_name, outcome.sas.0
            ));
            controller
                .run_viewer_connection(
                    host_id,
                    host_name,
                    SurfaceRoute::Main,
                    generation,
                    cancel_rx,
                )
                .await;
        });
        *self.viewer_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    pub fn pair_with_qr_text(self: &Arc<Self>, qr_text: &str) -> Result<(), String> {
        let payload = rustmote_transport::QrPairingPayload::decode(qr_text.trim())
            .map_err(|err| format!("invalid QR payload: {err}"))?;
        if payload.is_expired(unix_now_secs()) {
            return Err("QR ticket expired; regenerate it on the host".to_string());
        }
        let host_id = payload
            .host_id()
            .map_err(|err| format!("invalid QR host id: {err}"))?;
        let direct = payload.direct_addrs().map_err(|e| e.to_string())?;
        let relay_hint = payload.relay().map_err(|e| e.to_string())?;
        self.abort_viewer();
        self.begin_viewer_teardown_state(Some(host_id.to_string()));
        let (generation, mut cancel_rx) = self.new_viewer_attempt();
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = true;
            state.viewer.connected = false;
            state.viewer.status = "Pairing with QR ticket…".to_string();
            state.viewer.sas = None;
            state.log(format!(
                "Pairing with {} via QR ticket",
                short_id(&host_id.to_string())
            ));
        }
        let controller = self.clone();
        let handle = self.runtime.spawn(async move {
            let endpoint = match controller.ensure_endpoint_async().await {
                Ok(endpoint) => endpoint,
                Err(err) => {
                    controller.viewer_failed_if_current(generation, format!("bind endpoint: {err}"));
                    return;
                }
            };
            let local_id = endpoint.id();
            let dial = tokio::select! {
                _ = wait_viewer_cancel(&mut cancel_rx) => return,
                result = tokio::time::timeout(
                    DIAL_TIMEOUT,
                    endpoint.endpoint().connect(endpoint.peer_addr(host_id, relay_hint, &direct), ALPN_PAIR),
                ) => result,
            };
            let conn = match dial {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    controller.viewer_failed_if_current(generation, format!("pairing connect: {err}"));
                    return;
                }
                Err(_) => {
                    controller.viewer_failed_if_current(
                        generation,
                        "pairing connect timed out".to_string(),
                    );
                    return;
                }
            };
            let notify = controller.clone();
            let outcome = tokio::select! {
                _ = wait_viewer_cancel(&mut cancel_rx) => {
                    conn.close(VarInt::from_u32(0), b"cancelled");
                    return;
                }
                outcome = pair_with_qr(
                    &conn,
                    local_id,
                    DEFAULT_DEVICE_NAME,
                    OsKind::Windows,
                    &payload,
                    move |sas| notify.on_viewer_sas(sas.0),
                ) => outcome,
            };
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    controller.viewer_failed_if_current(generation, format!("pairing failed: {err}"));
                    return;
                }
            };
            let host_name = outcome.peer.display_name.clone();
            if let Err(err) = controller.store_paired_peer(outcome.peer) {
                controller.viewer_failed_if_current(generation, format!("persist ACL: {err}"));
                return;
            }
            controller
                .run_viewer_connection(
                    host_id,
                    host_name,
                    SurfaceRoute::Main,
                    generation,
                    cancel_rx,
                )
                .await;
        });
        *self.viewer_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    pub fn connect_peer(self: &Arc<Self>, endpoint_id: &str) -> Result<(), String> {
        let peer_id: EndpointId = endpoint_id
            .trim()
            .parse()
            .map_err(|_| "invalid peer EndpointId".to_string())?;
        let paired = {
            let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
            acl.get(&peer_id).map(|peer| peer.display_name.clone())
        };
        let Some(name) = paired else {
            return Err("Peer is not paired yet".to_string());
        };
        self.abort_viewer();
        self.begin_viewer_teardown_state(Some(peer_id.to_string()));
        let (generation, cancel_rx) = self.new_viewer_attempt();
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = true;
            state.viewer.connected = false;
            state.viewer.status = "Connecting…".to_string();
        }
        let controller = self.clone();
        let handle = self.runtime.spawn(async move {
            controller
                .run_viewer_connection(
                    peer_id,
                    name,
                    SurfaceRoute::Main,
                    generation,
                    cancel_rx,
                )
                .await;
        });
        *self.viewer_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    /// Start a new viewer attempt generation; previous attempts are cancelled
    /// and their cleanup cannot touch the new session's state.
    fn new_viewer_attempt(&self) -> (u64, tokio::sync::watch::Receiver<bool>) {
        let generation = self.viewer_generation.fetch_add(1, Ordering::AcqRel) + 1;
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        *self
            .viewer_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner()) = Some(cancel_tx);
        (generation, cancel_rx)
    }

    fn is_current_viewer(&self, generation: u64) -> bool {
        self.viewer_generation.load(Ordering::Acquire) == generation
    }

    fn cancel_viewer_attempt(&self) {
        self.viewer_generation.fetch_add(1, Ordering::AcqRel);
        if let Some(tx) = self
            .viewer_cancel
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            let _ = tx.send(true);
        }
    }

    fn on_viewer_sas(&self, sas: u16) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.sas = Some(sas);
            state.viewer.status = format!("Verify SAS {:04} on the host", sas);
        }
    }

    fn viewer_failed_if_current(&self, generation: u64, reason: String) {
        if self.is_current_viewer(generation) {
            self.viewer_failed(reason);
        }
    }

    fn viewer_failed(&self, reason: String) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = false;
            state.viewer.connected = false;
            state.viewer.reconnecting = false;
            state.viewer.reconnect_attempt = 0;
            state.viewer.status = reason.clone();
            state.log(reason);
        }
        self.bridge.set_active(false);
        self.bridge.set_pointer_capture(false, 0, (0, 0));
        self.bridge
            .set_footer_logical_height(viewport_footer_height(false));
    }

    /// Surface the pending reconnect in the UI (status + attempt/delay) and
    /// deactivate input capture while waiting. A stale generation is ignored so
    /// a superseding attempt's state is never overwritten by the old task.
    fn set_reconnecting_state(&self, generation: u64, attempt: u32, delay: Duration, reason: &str) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !self.is_current_viewer(generation) {
                return;
            }
            state.viewer.connecting = false;
            state.viewer.connected = false;
            state.viewer.reconnecting = true;
            state.viewer.reconnect_attempt = attempt;
            state.viewer.status = reconnect_status(attempt, delay);
            state.log(reason);
        }
        self.bridge.set_active(false);
        self.bridge.set_pointer_capture(false, 0, (0, 0));
        self.bridge
            .set_footer_logical_height(viewport_footer_height(false));
    }

    /// Classify a failed dial/handshake: a superseded attempt is `Stopped`; a
    /// connection the host closed with a permanent auth/permission code is
    /// `Permanent`; everything else is `Transient` and should retry.
    fn fail_outcome(
        &self,
        generation: u64,
        conn: Option<&Connection>,
        reason: String,
    ) -> ViewerAttemptOutcome {
        if !self.is_current_viewer(generation) {
            return ViewerAttemptOutcome::Stopped;
        }
        if conn.is_some_and(is_permanent_rejection) {
            ViewerAttemptOutcome::Permanent(reason)
        } else {
            ViewerAttemptOutcome::Transient(reason)
        }
    }

    fn store_paired_peer(&self, peer: PairedPeer) -> Result<(), String> {
        self.acl
            .write()
            .unwrap_or_else(|p| p.into_inner())
            .allow(peer)
            .map_err(|err| err.to_string())
    }

    fn peer_name(&self, id: &EndpointId) -> String {
        let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
        acl.get(id)
            .map(|peer| peer.display_name.clone())
            .unwrap_or_else(|| "Remote Host".to_string())
    }

    fn begin_viewer_teardown_state(&self, peer_id: Option<String>) {
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let raw = state.viewer.raw_scancode;
        let quality = state.viewer.quality;
        state.viewer = ViewerUi::default();
        state.viewer.raw_scancode = raw;
        state.viewer.quality = quality;
        state.viewer.peer_id = peer_id.unwrap_or_default();
        self.telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset_session();
        self.telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_input_mode(if raw {
                InputModeLabel::RawScancode
            } else {
                InputModeLabel::UnicodeIme
            });
        self.registry.main.clear();
        self.bridge.set_active(false);
        self.bridge.set_pointer_capture(false, 0, (0, 0));
        self.bridge
            .set_footer_logical_height(viewport_footer_height(false));
    }

    fn abort_viewer(&self) {
        // Cooperative cancel: the active task closes its connection and joins
        // its decode thread off the async worker; the generation bump stops
        // any late cleanup from touching the next session.
        self.cancel_viewer_attempt();
        *self.viewer_io.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let monitor_ids = self.close_all_monitor_windows();
        for id in monitor_ids {
            self.registry.unregister_monitor(id);
        }
        self.bridge.set_active(false);
        self.bridge.set_pointer_capture(false, 0, (0, 0));
        self.bridge
            .set_footer_logical_height(viewport_footer_height(false));
    }

    pub fn disconnect_viewer(&self) {
        self.abort_viewer();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let raw = state.viewer.raw_scancode;
        let quality = state.viewer.quality;
        state.viewer = ViewerUi::default();
        state.viewer.raw_scancode = raw;
        state.viewer.quality = quality;
        state.viewer.status = "Disconnected".to_string();
        state.log("Viewer disconnected");
    }

    fn send_viewer_control(&self, msg: ControlMsg) -> bool {
        let guard = self.viewer_io.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(io) = guard.as_ref() {
            return io.control_tx.send(msg).is_ok();
        }
        false
    }

    // -- Monitor switching & multi-window --------------------------------

    /// Send a preset `SelectMonitor` + `BitrateHint` pair and re-anchor adaptive
    /// state in one critical section. Adaptive ticks emit while holding the same
    /// lock, so an old-ceiling hint can never be queued after the new preset.
    fn send_quality_selection_and_reset(
        &self,
        monitor_id: u8,
        native_width: u32,
        native_height: u32,
        quality: StreamQuality,
    ) {
        let path = self
            .telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .path;
        let mut adaptive = self.adaptive.lock().unwrap_or_else(|p| p.into_inner());
        adaptive.reset(link_profile(path), quality, monitor_id);
        for msg in quality.control_messages(monitor_id, native_width, native_height) {
            let _ = self.send_viewer_control(msg);
        }
    }

    /// Re-anchor the adaptive controller to the current link profile, preset
    /// and monitor. Used when a session starts or its topology changes.
    fn reset_adaptive(&self) {
        let (quality, monitor_id) = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let viewer = &state.viewer;
            let monitor_id = viewer.current_monitor().unwrap_or(viewer.active_monitor);
            (viewer.quality, monitor_id)
        };
        let path = self
            .telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .path;
        self.adaptive
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .reset(link_profile(path), quality, monitor_id);
    }

    /// Feed the adaptive bitrate controller one tick from live telemetry and
    /// emit a throttled `BitrateHint` when the controller asks for one.
    ///
    /// RTT comes from the smoothed heartbeat round-trip (`Telemetry::rtt_ms`,
    /// milliseconds, converted to µs). Loss uses the frame-loss ratio the
    /// reassembler/decode path accumulates (`Telemetry::packet_loss_pct`,
    /// converted to ppm). There is no queue-delay producer in the current
    /// viewer, so `queue_delay_us` is passed as `0`.
    fn tick_adaptive(&self, control_tx: &mpsc::UnboundedSender<ControlMsg>) {
        let (rtt_us, loss_ppm) = {
            let telemetry = self.telemetry.lock().unwrap_or_else(|p| p.into_inner());
            let rtt_us = telemetry.rtt_ms.map_or(0u32, |ms| {
                let us = ms * 1_000.0;
                if us.is_finite() && us >= 0.0 {
                    us.round() as u32
                } else {
                    0
                }
            });
            let loss_ppm = ((telemetry.packet_loss_pct.clamp(0.0, 100.0) / 100.0)
                * 1_000_000.0)
                .round() as u32;
            (rtt_us, loss_ppm)
        };
        let mut adaptive = self.adaptive.lock().unwrap_or_else(|p| p.into_inner());
        let Some(hint) = adaptive.on_feedback(Instant::now(), rtt_us, loss_ppm, 0) else {
            return;
        };
        let _ = control_tx.send(ControlMsg::BitrateHint {
            monitor_id: hint.monitor_id,
            target_kbps: hint.target_kbps,
            rtt_us: hint.rtt_us,
            loss_ppm: hint.loss_ppm,
        });
    }

    /// Change the stream quality preset for the active viewer and renegotiate
    /// the active monitor immediately when connected.
    pub fn set_quality(&self, quality: StreamQuality) {
        let (connected, monitor_id, width, height) = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if state.viewer.quality == quality {
                return;
            }
            state.viewer.quality = quality;
            let viewer = &state.viewer;
            let monitor_id = viewer.current_monitor();
            let (width, height) = monitor_id
                .and_then(|id| {
                    viewer
                        .monitors
                        .iter()
                        .find(|monitor| monitor.id == id)
                        .map(|monitor| (monitor.width, monitor.height))
                })
                .unwrap_or((1920, 1080));
            (viewer.connected, monitor_id, width, height)
        };
        self.log(format!(
            "Stream quality: {} ({})",
            quality.label(),
            quality.detail()
        ));
        // Update every secondary monitor-window session; send_replace keeps
        // the current value for sessions that subscribe later.
        let _ = self.quality_tx.send_replace(quality);
        if connected
            && let Some(monitor_id) = monitor_id
        {
            self.send_quality_selection_and_reset(monitor_id, width, height, quality);
        }
    }

    pub fn select_monitor(&self, wire_id: u8) {
        let (native_w, native_h, quality, already_selected, connected) = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let (width, height) = state
                .viewer
                .monitors
                .iter()
                .find(|monitor| monitor.id == wire_id)
                .map(|monitor| (monitor.width, monitor.height))
                .unwrap_or((1920, 1080));
            (
                width,
                height,
                state.viewer.quality,
                state.viewer.current_monitor() == Some(wire_id),
                state.viewer.connected,
            )
        };
        if already_selected {
            // Do not clear the viewport for an unchanged selection: the host
            // treats it as a no-op and would not send a fresh IDR. Ask for one.
            if connected {
                let _ = self.send_viewer_control(ControlMsg::PliRequest {
                    monitor_id: wire_id,
                    last_good_frame_id: 0,
                });
            }
            return;
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.selected_monitor = Some(wire_id);
            state.viewer.status = format!("Switching to monitor {wire_id}");
        }
        self.registry.set_selected(wire_id);
        self.registry.main.clear();
        self.send_quality_selection_and_reset(wire_id, native_w, native_h, quality);
        self.refresh_pointer_capture();
    }

    pub fn cycle_monitor(&self, delta: i32) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let monitors = &state.viewer.monitors;
        if monitors.is_empty() {
            return;
        }
        let current = state
            .viewer
            .current_monitor()
            .unwrap_or_else(|| monitors[0].id);
        let index = monitors
            .iter()
            .position(|monitor| monitor.id == current)
            .unwrap_or(0) as i32;
        let len = monitors.len() as i32;
        let next = ((index + delta).rem_euclid(len)) as usize;
        let id = monitors[next].id;
        drop(state);
        self.select_monitor(id);
    }

    pub fn toggle_multi_window(self: &Arc<Self>) {
        let enable = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.multi_window = !state.viewer.multi_window;
            state.viewer.multi_window
        };
        if enable {
            self.open_monitor_windows();
        } else {
            let closed = self.close_all_monitor_windows();
            for id in closed {
                self.registry.unregister_monitor(id);
            }
            self.log("1-window-per-monitor mode disabled");
        }
    }

    /// Spawn one independent `nsh` OS window per remote monitor, each with its
    /// own session subscribing lazily to that monitor's stream.
    pub fn open_monitor_windows(self: &Arc<Self>) {
        let (peer_id, monitors, connected) = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            (
                state.viewer.peer_id.clone(),
                state.viewer.monitors.clone(),
                state.viewer.connected,
            )
        };
        if !connected || peer_id.is_empty() {
            self.log("Connect to a viewer session before opening monitor windows");
            return;
        }
        let Ok(peer) = peer_id.parse::<EndpointId>() else {
            return;
        };
        let monitors: Vec<(u8, String)> = monitors.iter().map(|m| (m.id, m.name.clone())).collect();
        let plan = MultiWindowPlan::for_monitors(&monitors, None, (1280, 800));
        for spec in plan.windows() {
            if self
                .monitor_windows
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .contains_key(&spec.monitor_id)
            {
                continue;
            }
            if let Err(err) =
                self.open_monitor_window(peer, spec.monitor_id, &spec.title, spec.size)
            {
                self.log(format!(
                    "Open monitor window {} failed: {err}",
                    spec.monitor_id
                ));
            }
        }
    }

    fn open_monitor_window(
        self: &Arc<Self>,
        peer_id: EndpointId,
        monitor_id: u8,
        title: &str,
        size: (i32, i32),
    ) -> Result<(), String> {
        let shared = self.registry.register_monitor(monitor_id);
        // Secondary session subscribes lazily to this monitor only.
        let controller = self.clone();
        let target = SurfaceRoute::Monitor {
            monitor_id,
            shared: shared.clone(),
        };
        let (max_w, max_h) = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state
                .viewer
                .monitors
                .iter()
                .find(|m| m.id == monitor_id)
                .map(|m| {
                    (
                        m.width.clamp(2, 16_384) as u16,
                        m.height.clamp(2, 16_384) as u16,
                    )
                })
                .unwrap_or((1920, 1080))
        };
        let (cancel_tx, cancel_rx) = tokio::sync::watch::channel(false);
        self.runtime.spawn(async move {
            controller
                .run_monitor_session(peer_id, target, monitor_id, (max_w, max_h), cancel_rx)
                .await;
        });

        let stop = Arc::new(AtomicBool::new(false));
        let status = Arc::new(std::sync::atomic::AtomicU8::new(0));
        let armed = Arc::new(AtomicBool::new(false));
        {
            let mut slot = MONITOR_WINDOW_SLOT
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *slot = Some(PendingMonitorWindow {
                monitor_id,
                shared: shared.clone(),
                controller: self.clone(),
                status: status.clone(),
            });
        }
        let controller = self.clone();
        let thread_stop = stop.clone();
        let thread_status = status.clone();
        let thread_armed = armed.clone();
        let title_owned = title.to_string();
        let join = match std::thread::Builder::new()
            .name(format!("rustmote-mon-{monitor_id}"))
            .spawn(move || {
                let options = nsh_platform_windows::AppOptions {
                    title: title_owned,
                    app_id: APP_ID.to_owned(),
                    size,
                    ..Default::default()
                };
                let view = match nsh_platform_windows::AppView::new(None, options) {
                    Ok(view) => view,
                    Err(err) => {
                        controller.log(format!("Monitor window create failed: {err}"));
                        thread_status.store(2, Ordering::Release);
                        MONITOR_WINDOW_READY.notify_all();
                        return;
                    }
                };
                view.load(nsh_platform_windows::App::Rust(
                    nsh_platform_windows::Root::of::<crate::MonitorWindowRoot>()
                        .tokens(crate::fonts::tokens()),
                ));
                // Wait (bounded) for the opener to publish `monitor_windows`;
                // an aborted/armed window exits before ever showing.
                for _ in 0..250 {
                    if thread_armed.load(Ordering::Acquire) {
                        break;
                    }
                    if thread_status.load(Ordering::Acquire) == 2 {
                        return;
                    }
                    std::thread::sleep(Duration::from_millis(2));
                }
                if thread_status.load(Ordering::Acquire) == 2 {
                    return;
                }
                view.show();
                use windows::Win32::UI::WindowsAndMessaging::{
                    DispatchMessageW, IsWindow, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
                };
                let mut msg = MSG::default();
                'pump: loop {
                    if thread_stop.load(Ordering::Acquire) {
                        break;
                    }
                    // SAFETY: standard thread message pump for this window.
                    unsafe {
                        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                                break 'pump;
                            }
                            let _ = TranslateMessage(&msg);
                            DispatchMessageW(&msg);
                        }
                        if !IsWindow(Some(view.hwnd())).as_bool() {
                            break;
                        }
                    }
                    std::thread::sleep(Duration::from_millis(4));
                }
                view.stop();
                controller.on_monitor_window_closed(monitor_id);
            }) {
            Ok(join) => join,
            Err(err) => {
                *MONITOR_WINDOW_SLOT
                    .lock()
                    .unwrap_or_else(|p| p.into_inner()) = None;
                status.store(2, Ordering::Release);
                let _ = cancel_tx.send(true);
                self.registry.unregister_monitor(monitor_id);
                return Err(format!("spawn monitor window thread: {err}"));
            }
        };

        // Wait until the new window's component consumed its context (or
        // creation failed) so the next window in a multi-monitor loop sees a
        // fresh handoff slot. Condvar wakeups keep this near-instant.
        let mut slot = MONITOR_WINDOW_SLOT
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        while status.load(Ordering::Acquire) == 0 {
            let (guard, wait) = MONITOR_WINDOW_READY
                .wait_timeout(slot, Duration::from_millis(250))
                .unwrap_or_else(|p| p.into_inner());
            slot = guard;
            if wait.timed_out() {
                break;
            }
        }
        drop(slot);
        let state = status.load(Ordering::Acquire);
        if state == 0 {
            // Timeout: reclaim the pending slot, stop the stream and let the
            // window thread exit as soon as it observes status 2.
            *MONITOR_WINDOW_SLOT
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            status.store(2, Ordering::Release);
            MONITOR_WINDOW_READY.notify_all();
            let _ = cancel_tx.send(true);
            self.registry.unregister_monitor(monitor_id);
            reap_join(join);
            return Err("monitor window did not initialise in time".to_string());
        }
        if state == 2 {
            *MONITOR_WINDOW_SLOT
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = None;
            let _ = cancel_tx.send(true);
            self.registry.unregister_monitor(monitor_id);
            reap_join(join);
            return Err("monitor window creation failed".to_string());
        }
        self.monitor_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                monitor_id,
                MonitorStreamHandle {
                    stop,
                    cancel: cancel_tx,
                    join: Some(join),
                },
            );
        armed.store(true, Ordering::Release);
        self.log(format!("Opened monitor window for monitor {monitor_id}"));
        Ok(())
    }

    fn on_monitor_window_closed(&self, monitor_id: u8) {
        let removed = self
            .monitor_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&monitor_id);
        if let Some(mut handle) = removed {
            handle.stop.store(true, Ordering::Release);
            let _ = handle.cancel.send(true);
            if let Some(join) = handle.join.take()
                && join.thread().id() != std::thread::current().id()
            {
                reap_join(join);
            }
        }
        self.registry.unregister_monitor(monitor_id);
    }

    fn close_monitor_window(&self, monitor_id: u8) -> bool {
        let removed = self
            .monitor_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&monitor_id);
        let Some(mut handle) = removed else {
            return false;
        };
        handle.stop.store(true, Ordering::Release);
        let _ = handle.cancel.send(true);
        if let Some(join) = handle.join.take() {
            reap_join(join);
        }
        self.registry.unregister_monitor(monitor_id);
        true
    }
    fn close_all_monitor_windows(&self) -> Vec<u8> {
        let ids: Vec<u8> = self
            .monitor_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        let mut closed = Vec::new();
        for id in ids {
            if self.close_monitor_window(id) {
                closed.push(id);
            }
        }
        closed
    }

    // -- UI toggles --------------------------------------------------------

    pub fn toggle_raw_scancode(&self) {
        let enabled = {
            let mut router = self.router.lock().unwrap_or_else(|p| p.into_inner());
            let next = !router.raw_scancode();
            router.set_raw_scancode(next);
            next
        };
        self.bridge.set_raw_scancode(enabled);
        if self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .viewer
            .connected
        {
            let _ = self.send_viewer_control(ControlMsg::InputMode {
                raw_scancode: enabled,
            });
        }
        self.telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .set_input_mode(if enabled {
                InputModeLabel::RawScancode
            } else {
                InputModeLabel::UnicodeIme
            });
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.raw_scancode = enabled;
            state.log(if enabled {
                "Raw Scancode mode ON (HID keys, IME text suppressed)"
            } else {
                "Unicode IME mode ON (EVKey/IMM32 text + shortcuts)"
            });
        }
    }

    pub fn toggle_hud(&self) {
        let visible = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.hud_visible = !state.viewer.hud_visible;
            state.viewer.hud_visible
        };
        self.bridge
            .set_footer_logical_height(viewport_footer_height(visible));
        self.log(if visible {
            "Telemetry HUD shown (Ctrl+Alt+Shift+D)"
        } else {
            "Telemetry HUD hidden"
        });
    }

    pub fn toggle_pointer_capture(&self) {
        let enabled = {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if !state.viewer.connected {
                return;
            }
            state.viewer.pointer_capture = !state.viewer.pointer_capture;
            state.viewer.pointer_capture
        };
        self.refresh_pointer_capture_with(enabled);
        self.log(if enabled {
            "Remote mouse capture ON (pointer over viewport)"
        } else {
            "Remote mouse capture OFF"
        });
    }

    pub fn set_minimize_to_tray(&self, enabled: bool) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .minimize_to_tray = enabled;
    }

    /// Current "start at login" state, reflecting the real HKCU Run value.
    #[must_use]
    pub fn autostart_enabled(&self) -> bool {
        *self.autostart.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Enable or disable the HKCU Run entry. The in-memory flag only moves on
    /// a successful registry write/delete, so the UI never claims a state the
    /// registry does not have; failures are logged, never panicking.
    pub fn set_autostart(&self, enabled: bool) {
        match autostart::set_enabled(enabled) {
            Ok(()) => {
                *self.autostart.lock().unwrap_or_else(|p| p.into_inner()) = enabled;
                self.log(if enabled {
                    "Start at Windows login enabled"
                } else {
                    "Start at Windows login disabled"
                });
            }
            Err(err) => self.log(format!("Start at login failed: {err}")),
        }
    }

    fn refresh_pointer_capture(&self) {
        let enabled = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .viewer
            .pointer_capture;
        self.refresh_pointer_capture_with(enabled);
    }

    fn refresh_pointer_capture_with(&self, enabled: bool) {
        let selected = self.registry.selected();
        let size = *self.video_size.lock().unwrap_or_else(|p| p.into_inner());
        self.bridge.set_pointer_capture(enabled, selected, size);
    }

    // -- Input pump --------------------------------------------------------

    /// Route captured input from the Win32 subclass bridge: local hotkeys are
    /// applied here; everything else is batched into an `InputBatch` sent on
    /// the reliable control stream.
    pub fn pump_input(&self, events: &[CoreInputEvent]) {
        let mut commands = Vec::new();
        let batch = {
            let mut router = self.router.lock().unwrap_or_else(|p| p.into_inner());
            for event in events {
                commands.extend(router.route(event.clone()));
            }
            router.take_batch()
        };
        for command in commands {
            self.apply_local_command(command);
        }
        if batch.is_empty() {
            return;
        }
        let connected = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .viewer
            .connected;
        if !connected {
            return;
        }
        let seq = self.input_seq.fetch_add(1, Ordering::Relaxed);
        let _ = self.send_viewer_control(ControlMsg::InputBatch { seq, events: batch });
    }

    /// Periodic UI-side work: refresh FPS/bitrate and pointer capture geometry.
    pub fn tick(&self) {
        self.send_dropped_files();
        let connected = self
            .state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .viewer
            .connected;
        if connected {
            self.telemetry
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .refresh_rates(Instant::now());
            let enabled = self
                .state
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .viewer
                .pointer_capture;
            if enabled {
                self.refresh_pointer_capture();
            }
        }
    }

    pub fn apply_local_command(&self, command: LocalCommand) {
        match command {
            LocalCommand::SelectMonitorIndex(index) => {
                let id = {
                    let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    state
                        .viewer
                        .monitors
                        .get(usize::from(index.saturating_sub(1)))
                        .map(|monitor| monitor.id)
                };
                if let Some(id) = id {
                    self.select_monitor(id);
                }
            }
            LocalCommand::MonitorPrev => self.cycle_monitor(-1),
            LocalCommand::MonitorNext => self.cycle_monitor(1),
            LocalCommand::ToggleHud => self.toggle_hud(),
            LocalCommand::ToggleRawScancode => self.toggle_raw_scancode(),
        }
    }

    // -- Viewer connection -------------------------------------------------

    /// Drive viewer auto-reconnect: retry a failed dial/handshake or an
    /// unexpectedly-ended session against the same paired host with exponential
    /// backoff, until the attempt is cancelled, superseded, or permanently
    /// rejected (not paired / revoked / declined).
    async fn run_viewer_connection(
        self: Arc<Self>,
        peer_id: EndpointId,
        host_name: String,
        route: SurfaceRoute,
        generation: u64,
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut policy = ReconnectPolicy::new();
        loop {
            // Bail before dialling if this attempt was cancelled or superseded
            // while the previous one unwound.
            if !self.is_current_viewer(generation) || *cancel.borrow() {
                return;
            }
            let outcome = self
                .attempt_viewer_connection(
                    peer_id,
                    host_name.clone(),
                    route.clone(),
                    generation,
                    &mut cancel,
                    &mut policy,
                )
                .await;
            match outcome {
                ViewerAttemptOutcome::Stopped => return,
                ViewerAttemptOutcome::Permanent(reason) => {
                    self.viewer_failed_if_current(generation, reason);
                    return;
                }
                ViewerAttemptOutcome::Transient(reason) => {
                    if !self.is_current_viewer(generation) || *cancel.borrow() {
                        return;
                    }
                    let delay = policy.next_delay();
                    let attempt = policy.attempt();
                    self.set_reconnecting_state(generation, attempt, delay, &reason);
                    // Interruptible backoff: a manual disconnect/cancel or a
                    // superseding attempt wakes this immediately.
                    tokio::select! {
                        _ = wait_viewer_cancel(&mut cancel) => return,
                        _ = tokio::time::sleep(delay) => {}
                    }
                }
            }
        }
    }

    /// One viewer connection attempt: dial → handshake → session loop. Returns
    /// an outcome for the reconnect driver above.
    #[allow(clippy::too_many_lines)]
    async fn attempt_viewer_connection(
        self: &Arc<Self>,
        peer_id: EndpointId,
        host_name: String,
        route: SurfaceRoute,
        generation: u64,
        cancel: &mut tokio::sync::watch::Receiver<bool>,
        policy: &mut ReconnectPolicy,
    ) -> ViewerAttemptOutcome {
        let endpoint = match self.ensure_endpoint_async().await {
            Ok(endpoint) => endpoint,
            Err(err) => {
                return self.fail_outcome(generation, None, format!("bind endpoint: {err}"));
            }
        };
        let dial = tokio::select! {
            _ = wait_viewer_cancel(&mut *cancel) => return ViewerAttemptOutcome::Stopped,
            result = tokio::time::timeout(
                DIAL_TIMEOUT,
                endpoint
                    .endpoint()
                    .connect(endpoint.peer_addr(peer_id, None, &[]), ALPN_SESSION),
            ) => result,
        };
        let conn = match dial {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                return self.fail_outcome(generation, None, format!("session connect: {err}"));
            }
            Err(_) => {
                return self.fail_outcome(
                    generation,
                    None,
                    "session connect timed out".to_string(),
                );
            }
        };
        let mut io = tokio::select! {
            _ = wait_viewer_cancel(&mut *cancel) => {
                conn.close(VarInt::from_u32(0), b"cancelled");
                return ViewerAttemptOutcome::Stopped;
            }
            result = SessionIo::open_client(conn.clone()) => match result {
                Ok(io) => io,
                Err(err) => {
                    let outcome = self.fail_outcome(
                        generation,
                        Some(&conn),
                        format!("open control stream: {err}"),
                    );
                    conn.close(VarInt::from_u32(0), b"open failed");
                    return outcome;
                }
            },
        };
        let hello = ControlMsg::Hello {
            proto_version: PROTO_VERSION,
            device_name: DEFAULT_DEVICE_NAME.to_string(),
            os_kind: OsKind::Windows,
            capabilities: HostCapabilities::PRIMARY,
        };
        if let Err(err) = io.send_control(&hello).await {
            let outcome =
                self.fail_outcome(generation, Some(&conn), format!("send hello: {err}"));
            conn.close(VarInt::from_u32(0), b"hello failed");
            return outcome;
        }
        let host_capabilities = tokio::select! {
            _ = wait_viewer_cancel(&mut *cancel) => {
                conn.close(VarInt::from_u32(0), b"cancelled");
                return ViewerAttemptOutcome::Stopped;
            }
            result = tokio::time::timeout(HANDSHAKE_TIMEOUT, io.recv_control()) => match result {
                Ok(Ok(ControlMsg::Hello { device_name, capabilities, .. })) => {
                    (device_name, capabilities)
                }
                Ok(Ok(_)) => {
                    let outcome = self.fail_outcome(
                        generation,
                        Some(&conn),
                        "host did not send Hello".to_string(),
                    );
                    conn.close(VarInt::from_u32(0), b"bad hello");
                    return outcome;
                }
                Ok(Err(err)) => {
                    let outcome = self.fail_outcome(
                        generation,
                        Some(&conn),
                        format!("session handshake: {err}"),
                    );
                    conn.close(VarInt::from_u32(0), b"handshake failed");
                    return outcome;
                }
                Err(_) => {
                    let outcome = self.fail_outcome(
                        generation,
                        Some(&conn),
                        "session handshake timed out".to_string(),
                    );
                    conn.close(VarInt::from_u32(0), b"handshake timeout");
                    return outcome;
                }
            },
        };
        if !self.is_current_viewer(generation) {
            conn.close(VarInt::from_u32(0), b"superseded");
            return ViewerAttemptOutcome::Stopped;
        }
        let (remote_name, capabilities) = host_capabilities;
        let final_name = if remote_name.trim().is_empty() {
            host_name
        } else {
            remote_name
        };

        let (mut tx, mut rx, dgrams) = io.into_split();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel::<ControlMsg>();
        let guard = SessionPermissionGuard::for_peer(self.acl.clone(), peer_id);
        // Only this primary viewer accepts auxiliary file streams; monitor
        // windows below register a capped session that rejects every stream.
        let _transfer = self.transfers.attach(
            self.next_transfer_session(),
            conn.clone(),
            guard.clone(),
            capabilities,
            ReceivePolicy::Viewer,
        );
        let mut pump = DatagramPump::start(SessionRole::Viewer, capabilities, guard,
            dgrams.clone(), control_tx.clone());
        let _devices = self.attach_audio(&pump.audio);
        let raw_scancode = self
            .router
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .raw_scancode();
        if tx
            .send_control(&ControlMsg::InputMode {
                raw_scancode,
            })
            .await
            .is_err()
        {
            let outcome = self.fail_outcome(
                generation,
                Some(&conn),
                "send input mode failed".to_string(),
            );
            conn.close(VarInt::from_u32(0), b"input mode failed");
            return outcome;
        }
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = false;
            state.viewer.connected = true;
            state.viewer.reconnecting = false;
            state.viewer.reconnect_attempt = 0;
            state.viewer.peer_id = peer_id.to_string();
            state.viewer.peer_name = final_name.clone();
            state.viewer.host_capabilities = capabilities.bits();
            state.viewer.status = format!("Connected to {final_name}");
            state.viewer.sas = None;
            state.log(format!("Session established with {final_name}"));
        }
        // A successful connection resets the backoff so the next loss starts
        // over at the base delay rather than resuming a stale sequence.
        policy.reset();
        *self.viewer_io.lock().unwrap_or_else(|p| p.into_inner()) = Some(ViewerIo {
            control_tx: control_tx.clone(),
        });
        self.bridge.set_active(true);
        {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|p| p.into_inner());
            telemetry.reset_session();
            telemetry.set_input_mode(if raw_scancode {
                InputModeLabel::RawScancode
            } else {
                InputModeLabel::UnicodeIme
            });
            telemetry.set_path(initial_path(&conn));
        }
        self.reset_adaptive();

        // Decode worker thread owns the Media Foundation MFT / D3D11 device.
        // Room for an initial IDR burst so startup never drops reference
        // frames while the decoder negotiates its first output format.
        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<DecodeJob>(32);
        let flush_pending = Arc::new(AtomicBool::new(false));
        let decode_flush = flush_pending.clone();
        let decode_route = route.clone();
        let decode_controller = self.clone();
        let registry = self.registry.clone();
        let bridge = self.bridge.clone();
        let video_size = self.video_size.clone();
        let is_main = matches!(route, SurfaceRoute::Main);
        let decode_thread = std::thread::Builder::new()
            .name("rustmote-decode".to_string())
            .spawn(move || {
                let _com = rustmote_media::win_decode::ComMtaGuard::init();
                let mut decoder = match WinH264Decoder::new(DecodeConfig::default()) {
                    Ok(decoder) => {
                        decode_controller
                            .telemetry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .set_codec(format!("{} ({})", decoder.decoder_name(), decoder.kind()));
                        decoder
                    }
                    Err(err) => {
                        decode_controller
                            .telemetry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .set_codec("decoder unavailable");
                        decode_controller.log(format!("No H.264 decoder available: {err}"));
                        return;
                    }
                };
                while let Ok(job) = decode_rx.recv() {
                    if decode_flush.swap(false, Ordering::AcqRel) {
                        let _ = decoder.flush();
                    }
                    match job {
                        DecodeJob::Flush => {
                            let _ = decoder.flush();
                        }
                        DecodeJob::Frame(frame) => {
                            let meta = FrameMeta {
                                monitor_id: MonitorId(u32::from(frame.monitor_id)),
                                stream_gen: frame.stream_gen,
                                capture_ts_us: frame.capture_ts_us,
                                width: 0,
                                height: 0,
                                rotation: FrameRotation::Deg0,
                            };
                            let started = Instant::now();
                            match decoder.decode(&frame.data, meta) {
                                Ok(frames) => {
                                    for decoded in frames {
                                        // A superseded session's decode thread
                                        // must never publish stale frames into the
                                        // next session's viewport.
                                        if decode_route.is_main()
                                            && !decode_controller.is_current_viewer(generation)
                                        {
                                            continue;
                                        }
                                        let width = decoded.meta.width;
                                        let height = decoded.meta.height;
                                        let shared = match &decode_route {
                                            SurfaceRoute::Main => registry.main.clone(),
                                            SurfaceRoute::Monitor { shared, .. } => shared.clone(),
                                        };
                                        let _ = shared.submit_decoded(decoded);
                                        if decode_route.is_main() {
                                            if let Ok(mut size) = video_size.lock() {
                                                *size = (width, height);
                                            }
                                            apply_video_size(
                                                &decode_route,
                                                &bridge,
                                                (width, height),
                                            );
                                            let decode_ms =
                                                started.elapsed().as_secs_f32() * 1000.0;
                                            decode_controller
                                                .telemetry
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .on_frame_decoded(Some(decode_ms), (width, height));
                                        }
                                        // If D3D12 import fails at runtime, switch
                                        // permanently to CPU NV12 so the viewer never
                                        // stays black.
                                        if decoder.kind()
                                            == rustmote_media::DecoderKind::MediaFoundationHw
                                            && let Some(err) =
                                                shared.metrics().last_import_error.clone()
                                        {
                                            let _ = decoder.force_software_fallback(format!(
                                                "shared texture import failed: {err}"
                                            ));
                                            decode_controller
                                                .telemetry
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .set_codec(format!(
                                                    "{} ({})",
                                                    decoder.decoder_name(),
                                                    decoder.kind()
                                                ));
                                            decode_controller.log(format!(
                                                "Hardware shared texture import failed; fell back to OpenH264 ({err})"
                                            ));
                                        }
                                    }
                                }
                                Err(err) => {
                                    if is_main {
                                        decode_controller
                                            .telemetry
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .on_frames_lost(1);
                                    }
                                    log::debug!("H.264 decode error: {err}");
                                }
                            }
                        }
                    }
                }
            })
            .ok();

        let mut reassembler = FrameReassembler::new(ReassemblerConfig::lan());
        let mut cursor_assembler = CursorShapeAssembler::new();
        let clipboard = Arc::new(Mutex::new(ClipboardSync::new()));
        if is_main {
            let _ = clipboard
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .start_watcher();
        }
        let mut pending_heartbeat: Option<(u64, Instant)> = None;
        let mut hb_seq = 0u64;
        let mut clip_seq = 0u64;
        let mut last_rx = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        // `ended_by_cancel` marks a deliberate disconnect (watch fired) so the
        // cleanup can distinguish it from an unexpected loss that should retry.
        let mut ended_by_cancel = false;
        let mut loss_reason: Option<String> = None;

        loop {
            tokio::select! {
                biased;
                _ = wait_viewer_cancel(&mut *cancel) => {
                    ended_by_cancel = true;
                    break;
                }
                Some(msg) = control_rx.recv() => {
                    if tx.send_control(&msg).await.is_err() {
                        break;
                    }
                }
                ctrl = rx.recv_control() => {
                    match ctrl {
                        Ok(msg) => {
                            last_rx = Instant::now();
                            if pump.audio.handle_control(&msg) { continue; }
                            let reply = self.handle_viewer_control(
                                &route,
                                is_main,
                                &mut pending_heartbeat,
                                &clipboard,
                                msg,
                            );
                            if let Some(reply) = reply
                                && tx.send_control(&reply).await.is_err()
                            {
                                break;
                            }
                        }
                        Err(_) => break,
                    }
                }
                dg = pump.recv() => {
                    let Some(datagram) = dg else { break };
                    last_rx = Instant::now();
                    let header = datagram.header;
                    match header.kind {
                        DatagramKind::VideoChunk | DatagramKind::VideoFec => {
                            let outcome = reassembler.push(datagram, Instant::now());
                            if outcome.flush_decoder {
                                // Guaranteed flush: a flag checked before the next
                                // decode job even if the bounded channel is full.
                                flush_pending.store(true, Ordering::Release);
                                let _ = decode_tx.try_send(DecodeJob::Flush);
                                cursor_assembler.reset();
                            }
                            if let Some(pli) = outcome.pli {
                                let _ = control_tx.send(ControlMsg::PliRequest {
                                    monitor_id: pli.monitor_id,
                                    last_good_frame_id: pli.last_good_frame_id,
                                });
                            }
                            if let Some(frame) = outcome.frame {
                                if is_main {
                                    self.telemetry
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .on_access_unit(frame.data.len(), Instant::now());
                                }
                                match decode_tx.try_send(DecodeJob::Frame(frame)) {
                                    Ok(()) => {}
                                    Err(std::sync::mpsc::TrySendError::Full(_)) => {
                                        if is_main {
                                            self.telemetry
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .on_frames_lost(1);
                                        }
                                    }
                                    Err(std::sync::mpsc::TrySendError::Disconnected(_)) => break,
                                }
                            }
                        }
                        DatagramKind::CursorPos => {
                            if let Ok(pos) = CursorPosPayload::decode(&datagram.payload) {
                                let shared = route.shared(&self.registry);
                                shared.set_cursor_position(pos.x_norm, pos.y_norm);
                                shared.set_cursor_visible(header.chunk_idx != 0);
                            }
                        }
                        DatagramKind::CursorShape => {
                            if let Some(shape) = cursor_assembler.push(header, datagram.payload) {
                                route.shared(&self.registry).set_cursor_shape(shape);
                            }
                        }
                        _ => {}
                    }
                }
                _ = tick.tick() => {
                    if last_rx.elapsed() > HEARTBEAT_DEAD {
                        if is_main {
                            self.log("Session heartbeat timed out");
                            loss_reason = Some("Session heartbeat timed out".to_string());
                        }
                        break;
                    }
                    hb_seq = hb_seq.wrapping_add(1);
                    pending_heartbeat = Some((hb_seq, Instant::now()));
                    let _ = control_tx.send(ControlMsg::Heartbeat { ts_us: hb_seq });
                    if is_main {
                        let local = clipboard
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .poll_local();
                        if let Some(text) = local {
                            clip_seq += 1;
                            let _ = control_tx.send(ControlMsg::ClipboardText {
                                seq: clip_seq,
                                utf8: text,
                            });
                        }
                        self.telemetry
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .refresh_rates(Instant::now());
                        self.tick_adaptive(&control_tx);
                    }
                }
            }
        }

        drop(control_tx);
        drop(decode_tx);
        // Classify BEFORE closing: a deliberate local close would overwrite the
        // remote's application close code, losing the "not paired/revoked/
        // declined" signal that suppresses reconnects.
        let permanent = is_permanent_rejection(&conn);
        conn.close(VarInt::from_u32(0), b"closed");
        if let Some(join) = decode_thread {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = join.join();
            })
            .await;
        }
        // A superseded or deliberately-cancelled session must never clear the
        // next session's UI state or schedule a reconnect.
        if !self.is_current_viewer(generation) {
            return ViewerAttemptOutcome::Stopped;
        }
        if ended_by_cancel {
            return ViewerAttemptOutcome::Stopped;
        }
        if is_main {
            *self.viewer_io.lock().unwrap_or_else(|p| p.into_inner()) = None;
            self.bridge.set_active(false);
            self.bridge.set_pointer_capture(false, 0, (0, 0));
            self.bridge
                .set_footer_logical_height(viewport_footer_height(false));
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.viewer.connected = false;
                state.viewer.connecting = false;
                // The reconnect driver sets the reconnecting status next; do not
                // overwrite it with a plain "Disconnected" here.
            }
            let closed = self.close_all_monitor_windows();
            for id in closed {
                self.registry.unregister_monitor(id);
            }
            // The reconnect loop only restores the main surface; per-monitor
            // windows do not survive a lost session. Reflect that in the toggle
            // instead of leaving the UI claiming multi-window is still active.
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.viewer.multi_window = false;
            }
            self.registry.main.clear();
        } else if let SurfaceRoute::Monitor { shared, .. } = &route {
            shared.clear();
        }
        if permanent {
            ViewerAttemptOutcome::Permanent(
                "Host rejected the session (not paired, revoked, or declined)".to_string(),
            )
        } else {
            ViewerAttemptOutcome::Transient(
                loss_reason.unwrap_or_else(|| "Viewer connection lost".to_string()),
            )
        }
    }

    /// Secondary connection for one monitor's dedicated window: subscribes
    /// lazily to that monitor only and routes its frames to `shared`.
    async fn run_monitor_session(
        self: Arc<Self>,
        peer_id: EndpointId,
        route: SurfaceRoute,
        monitor_id: u8,
        mut max: (u16, u16),
        mut cancel: tokio::sync::watch::Receiver<bool>,
    ) {
        let endpoint = match self.ensure_endpoint_async().await {
            Ok(endpoint) => endpoint,
            Err(err) => {
                self.log(format!("Monitor {monitor_id} stream: {err}"));
                return;
            }
        };
        let dial = tokio::select! {
            _ = wait_viewer_cancel(&mut cancel) => return,
            result = tokio::time::timeout(
                DIAL_TIMEOUT,
                endpoint
                    .endpoint()
                    .connect(endpoint.peer_addr(peer_id, None, &[]), ALPN_SESSION),
            ) => result,
        };
        let conn = match dial {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                self.log(format!("Monitor {monitor_id} connect: {err}"));
                return;
            }
            Err(_) => {
                self.log(format!("Monitor {monitor_id} connect timed out"));
                return;
            }
        };
        let mut io = tokio::select! {
            _ = wait_viewer_cancel(&mut cancel) => {
                conn.close(VarInt::from_u32(0), b"cancelled");
                return;
            }
            result = SessionIo::open_client(conn.clone()) => match result {
                Ok(io) => io,
                Err(err) => {
                    self.log(format!("Monitor {monitor_id} stream: {err}"));
                    conn.close(VarInt::from_u32(0), b"open failed");
                    return;
                }
            },
        };
        let hello = ControlMsg::Hello {
            proto_version: PROTO_VERSION,
            device_name: format!("{DEFAULT_DEVICE_NAME} (monitor {monitor_id})"),
            os_kind: OsKind::Windows,
            capabilities: HostCapabilities::empty(),
        };
        let hello_sent = tokio::select! {
            _ = wait_viewer_cancel(&mut cancel) => false,
            result = io.send_control(&hello) => result.is_ok(),
        };
        if !hello_sent {
            conn.close(VarInt::from_u32(0), b"hello failed");
            return;
        }
        let hello_ack = tokio::select! {
            _ = wait_viewer_cancel(&mut cancel) => None,
            result = tokio::time::timeout(HANDSHAKE_TIMEOUT, io.recv_control()) => match result {
                Ok(Ok(ControlMsg::Hello { .. })) => Some(true),
                _ => Some(false),
            },
        };
        if hello_ack != Some(true) {
            conn.close(VarInt::from_u32(2), b"handshake failed");
            return;
        }
        let (mut tx, mut rx, dgrams) = io.into_split();
        let guard = SessionPermissionGuard::for_peer(self.acl.clone(), peer_id);
        let _transfer = self.transfers.attach(
            self.next_transfer_session(),
            conn.clone(),
            guard.clone(),
            HostCapabilities::empty(),
            ReceivePolicy::Viewer,
        );
        let mut pump = DatagramPump::start(SessionRole::Viewer, HostCapabilities::empty(), guard,
            dgrams.clone(), mpsc::unbounded_channel().0);
        let mut quality_rx = self.quality_tx.subscribe();
        let quality = *quality_rx.borrow_and_update();
        let [select, bitrate] = quality.control_messages(
            monitor_id,
            u32::from(max.0.max(2)),
            u32::from(max.1.max(2)),
        );
        let select_sent = tokio::select! {
            _ = wait_viewer_cancel(&mut cancel) => false,
            result = tx.send_control(&select) => result.is_ok(),
        };
        if !select_sent {
            conn.close(VarInt::from_u32(0), b"cancelled");
            return;
        }
        if tx.send_control(&bitrate).await.is_err() {
            conn.close(VarInt::from_u32(0), b"bitrate hint failed");
            return;
        }
        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<DecodeJob>(32);
        let flush_pending = Arc::new(AtomicBool::new(false));
        let decode_flush = flush_pending.clone();
        let decode_route = route.clone();
        let registry_for_decode = self.registry.clone();
        let decode_thread = std::thread::Builder::new()
            .name(format!("rustmote-mon-decode-{monitor_id}"))
            .spawn(move || {
                let _com = rustmote_media::win_decode::ComMtaGuard::init();
                let Ok(mut decoder) = WinH264Decoder::new(DecodeConfig::default()) else {
                    return;
                };
                let shared = decode_route.shared(&registry_for_decode);
                while let Ok(job) = decode_rx.recv() {
                    if decode_flush.swap(false, Ordering::AcqRel) {
                        let _ = decoder.flush();
                    }
                    match job {
                        DecodeJob::Flush => {
                            let _ = decoder.flush();
                        }
                        DecodeJob::Frame(frame) => {
                            let meta = FrameMeta {
                                monitor_id: MonitorId(u32::from(frame.monitor_id)),
                                stream_gen: frame.stream_gen,
                                capture_ts_us: frame.capture_ts_us,
                                width: 0,
                                height: 0,
                                rotation: FrameRotation::Deg0,
                            };
                            if let Ok(frames) = decoder.decode(&frame.data, meta) {
                                for decoded in frames {
                                    let _ = shared.submit_decoded(decoded);
                                }
                            }
                            // Hardware import failure: fall back permanently to
                            // software NV12 so a secondary monitor is never black.
                            if decoder.kind()
                                == rustmote_media::DecoderKind::MediaFoundationHw
                                && let Some(err) = shared.metrics().last_import_error.clone()
                            {
                                let _ = decoder.force_software_fallback(format!(
                                    "shared texture import failed: {err}"
                                ));
                                log::warn!(
                                    "Monitor {monitor_id} hardware texture import failed ({err}); fell back to OpenH264"
                                );
                            }
                        }
                    }
                }
            })
            .ok();
        let mut reassembler = FrameReassembler::new(ReassemblerConfig::lan());
        let mut cursor_assembler = CursorShapeAssembler::new();
        let shared = route.shared(&self.registry);
        let mut tick = tokio::time::interval(Duration::from_secs(2));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = wait_viewer_cancel(&mut cancel) => break,
                Ok(()) = quality_rx.changed() => {
                    let quality = *quality_rx.borrow_and_update();
                    let mut send_failed = false;
                    for msg in quality.control_messages(
                        monitor_id,
                        u32::from(max.0.max(2)),
                        u32::from(max.1.max(2)),
                    ) {
                        if tx.send_control(&msg).await.is_err() {
                            send_failed = true;
                            break;
                        }
                    }
                    if send_failed {
                        break;
                    }
                }
                ctrl = rx.recv_control() => match ctrl {
                    Ok(ControlMsg::Heartbeat { ts_us }) => {
                        if tx.send_control(&ControlMsg::HeartbeatAck { echo_ts_us: ts_us }).await.is_err() {
                            break;
                        }
                    }
                    Ok(ControlMsg::DisplayTopology { monitors, .. }) => {
                        // Verify this monitor still exists; close lazily if removed.
                        let Some(monitor) =
                            monitors.iter().find(|m| m.monitor_id == monitor_id)
                        else {
                            break;
                        };
                        max = (
                            u16::try_from(monitor.width.clamp(2, 16_384)).unwrap_or(16_384),
                            u16::try_from(monitor.height.clamp(2, 16_384)).unwrap_or(16_384),
                        );
                        // A host topology change restarts the monitor pipeline
                        // at its default bitrate; re-apply this window's preset.
                        let quality = *quality_rx.borrow();
                        let mut send_failed = false;
                        for msg in quality.control_messages(
                            monitor_id,
                            u32::from(max.0.max(2)),
                            u32::from(max.1.max(2)),
                        ) {
                            if tx.send_control(&msg).await.is_err() {
                                send_failed = true;
                                break;
                            }
                        }
                        if send_failed {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                dg = pump.recv() => {
                    let Some(datagram) = dg else { break };
                    let header = datagram.header;
                    match header.kind {
                        DatagramKind::VideoChunk | DatagramKind::VideoFec => {
                            let outcome = reassembler.push(datagram, Instant::now());
                            if outcome.flush_decoder {
                                flush_pending.store(true, Ordering::Release);
                                let _ = decode_tx.try_send(DecodeJob::Flush);
                                cursor_assembler.reset();
                            }
                            if let Some(pli) = outcome.pli {
                                let _ = tx.send_control(&ControlMsg::PliRequest {
                                    monitor_id: pli.monitor_id,
                                    last_good_frame_id: pli.last_good_frame_id,
                                }).await;
                            }
                            if let Some(frame) = outcome.frame {
                                let _ = decode_tx.try_send(DecodeJob::Frame(frame));
                            }
                        }
                        DatagramKind::CursorPos => {
                            if let Ok(pos) = CursorPosPayload::decode(&datagram.payload) {
                                shared.set_cursor_position(pos.x_norm, pos.y_norm);
                                shared.set_cursor_visible(header.chunk_idx != 0);
                            }
                        }
                        DatagramKind::CursorShape => {
                            if let Some(shape) = cursor_assembler.push(header, datagram.payload) {
                                shared.set_cursor_shape(shape);
                            }
                        }
                        _ => {}
                    }
                }
                _ = tick.tick() => {
                    let ts = unix_now_secs();
                    if tx.send_control(&ControlMsg::Heartbeat { ts_us: ts }).await.is_err() {
                        break;
                    }
                }
            }
        }
        drop(decode_tx);
        conn.close(VarInt::from_u32(0), b"monitor window closed");
        if let Some(join) = decode_thread {
            let _ = tokio::task::spawn_blocking(move || {
                let _ = join.join();
            })
            .await;
        }
        shared.clear();
        // The connection close above unsubscribes this viewer on the host,
        // lazily tearing down that monitor's encoder when it was the last one.
    }

    fn handle_viewer_control(
        &self,
        route: &SurfaceRoute,
        is_main: bool,
        pending_heartbeat: &mut Option<(u64, Instant)>,
        clipboard: &Arc<Mutex<ClipboardSync>>,
        msg: ControlMsg,
    ) -> Option<ControlMsg> {
        match msg {
            ControlMsg::Heartbeat { ts_us } => Some(ControlMsg::HeartbeatAck { echo_ts_us: ts_us }),
            ControlMsg::HeartbeatAck { echo_ts_us } => {
                if let Some((seq, sent_at)) = pending_heartbeat.take()
                    && seq == echo_ts_us
                {
                    self.telemetry
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .on_rtt(sent_at.elapsed().as_secs_f32() * 1000.0);
                }
                None
            }
            ControlMsg::DisplayTopology {
                monitors,
                active_monitor_id,
            } => {
                if !is_main {
                    return None;
                }
                let monitor_uis: Vec<MonitorUi> = monitors
                    .iter()
                    .map(|monitor| MonitorUi {
                        id: monitor.monitor_id,
                        name: monitor.name.clone(),
                        width: monitor.width,
                        height: monitor.height,
                        is_primary: monitor.is_primary,
                    })
                    .collect();
                // Preserve the user's monitor selection across reconnects and
                // topology changes when that monitor still exists; otherwise
                // follow the host's active monitor. Wire id 0 is valid, so the
                // decision uses `Option<u8>` rather than a zero sentinel.
                let target_monitor = {
                    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.viewer.active_monitor = active_monitor_id;
                    state.viewer.monitors = monitor_uis;
                    let target = preferred_monitor(
                        &state.viewer.monitors,
                        active_monitor_id,
                        state.viewer.selected_monitor,
                    );
                    if target.is_some() {
                        state.viewer.selected_monitor = target;
                    }
                    target
                };
                let _ = route;
                if let Some(target_monitor) = target_monitor {
                    self.registry.set_selected(target_monitor);
                    let (width, height, quality) = {
                        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        let (width, height) = state
                            .viewer
                            .monitors
                            .iter()
                            .find(|monitor| monitor.id == target_monitor)
                            .map(|monitor| (monitor.width, monitor.height))
                            .unwrap_or((1920, 1080));
                        (width, height, state.viewer.quality)
                    };
                    // Re-apply on every topology: a host-side monitor hotplug
                    // restarts its pipeline (losing bitrate and AIMD state), so
                    // the preset selection/hint must be resent.
                    self.send_quality_selection_and_reset(
                        target_monitor,
                        width,
                        height,
                        quality,
                    );
                    self.refresh_pointer_capture();
                }
                None
            }
            ControlMsg::HostMetrics {
                capture_ms,
                encode_ms,
            } => {
                if is_main {
                    let mut telemetry = self.telemetry.lock().unwrap_or_else(|p| p.into_inner());
                    if let Some(ms) = capture_ms {
                        telemetry.capture_ms = Some(ms);
                    }
                    if let Some(ms) = encode_ms {
                        telemetry.encode_ms = Some(ms);
                    }
                }
                None
            }
            ControlMsg::ClipboardText { utf8, .. } => {
                if is_main {
                    let result = clipboard
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .receive_remote(&utf8);
                    match result {
                        Ok(()) => {
                            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                            state.viewer.clipboard_events += 1;
                        }
                        Err(err) => self.log(format!("Clipboard receive failed: {err}")),
                    }
                }
                None
            }
            _ => None,
        }
    }

    // -- Host session ------------------------------------------------------

    async fn run_host_session(&self, session: AcceptedSession) {
        let peer_name = session.peer.display_name.clone();
        let peer_bytes = session.peer.endpoint_id;
        let initial_permissions = session.peer.permissions;
        let permission_guard = session.permission_guard();
        let connection_id = session.io.connection().stable_id();
        let session_id = connection_id as u64;
        let peer_key = session
            .peer
            .peer_id()
            .map(|id| id.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let Ok(host_runtime) = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|host| {
                (
                    host.pipelines.clone(),
                    host.provider.clone(),
                    host.vdd.clone(),
                    host.governor.clone(),
                    host.layout.clone(),
                )
            })
            .ok_or(())
        else {
            return;
        };
        let (pipelines, provider, vdd, governor, layout_store) = host_runtime;
        let owner_connection = connection_id as u64;
        let mut owns_virtual_display: Option<u64> = None;
        let initial_topology = match provider.topology_now() {
            Ok(topology) => topology,
            Err(err) => {
                self.log(format!("Host topology failed: {err}"));
                return;
            }
        };
        let mut topology = HostTopologyMirror::new(initial_topology.clone());
        let mut input = rustmote_win_host::input::InputController::new(initial_topology);
        let _ = input.set_permissions(initial_permissions);
        if initial_permissions.contains(PeerPermissions::CLIPBOARD) {
            let _ = input.start_clipboard_watcher();
        }
        let connection = session.io.connection().clone();
        let (mut tx, mut rx, dgrams) = session.io.into_split();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel();
        let _transfer = self.transfers.attach(
            self.next_transfer_session(),
            dgrams.connection().clone(),
            permission_guard.clone(),
            session.peer_capabilities,
            ReceivePolicy::ApprovedHost,
        );
        let mut pump = DatagramPump::start(SessionRole::Host, session.peer_capabilities,
            permission_guard.clone(), dgrams.clone(), control_tx);
        let _devices = self.attach_audio(&pump.audio);
        let (session_cancel_tx, mut session_cancel_rx) = tokio::sync::watch::channel(false);
        let (session_block_tx, mut session_block_rx) = tokio::sync::watch::channel(false);
        let session_monitor = Arc::new(Mutex::new(None));
        let session_kicked = Arc::new(AtomicBool::new(false));
        register_host_session_online(
            &mut self.online.lock().unwrap_or_else(|p| p.into_inner()),
            &peer_key,
        );
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.host_sessions = state.host_sessions.saturating_add(1);
            state.host_status = format!("Streaming to {peer_name}");
            state.log(format!("Viewer connected: {peer_name}"));
        }
        let _session_guard = HostSessionGuard {
            controller: self,
            session_id,
            peer_key: peer_key.clone(),
            peer_name: peer_name.clone(),
        };
        self.active_host_sessions
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                session_id,
                ActiveHostSession {
                    peer_id: peer_key.clone(),
                    peer_name: peer_name.clone(),
                    connected_at: Instant::now(),
                    monitor_id: Arc::clone(&session_monitor),
                    cancel: session_cancel_tx,
                    kicked: Arc::clone(&session_kicked),
                    input_blocked: session_block_tx,
                },
            );
        // Each accepted connection (main window or one per monitor window)
        // owns its own subscriptions; closing one never tears down another.
        let viewer_key = viewer_key_for_connection(&peer_key, connection_id);
        let sink: Arc<dyn DatagramSink> = Arc::new(SessionDatagramsSink(dgrams.clone()));
        let mut current_monitor: Option<MonitorId> = None;
        if let Ok(topology_msg) = pipelines.control_topology()
            && tx.send_control(&topology_msg).await.is_err()
        {
            return;
        }
        let mut clipboard_seq = 0u64;
        let mut last_rx = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                biased;
                _ = wait_viewer_cancel(&mut session_cancel_rx) => break,
                Ok(()) = session_block_rx.changed() => {
                    let blocked = { *session_block_rx.borrow_and_update() };
                    let perms = permission_guard
                        .current_permissions()
                        .unwrap_or(PeerPermissions::NONE);
                    let _ = input.set_permissions(effective_input_permissions(perms, blocked));
                }
                ctrl = rx.recv_control() => {
                    match ctrl {
                        Ok(msg) => {
                            last_rx = Instant::now();
                            if let ControlMsg::Heartbeat { ts_us } = msg {
                                if tx.send_control(&ControlMsg::HeartbeatAck { echo_ts_us: ts_us }).await.is_err() {
                                    break;
                                }
                                continue;
                            }
                            if pump.audio.handle_control(&msg) { continue; }
                            if matches!(msg, ControlMsg::InputBatch { .. })
                                && *session_block_rx.borrow()
                            {
                                continue;
                            }
                            if let Err(err) = permission_guard.check_control_permission(&msg) {
                                self.log(format!("Host denied {peer_name}: {err}"));
                                match &msg {
                                    ControlMsg::VirtualDisplayRequest { .. } => {
                                        let ack = ControlMsg::VirtualDisplayAck {
                                            monitor_id: 0,
                                            actual_width: 0,
                                            actual_height: 0,
                                            actual_refresh_mhz: 0,
                                            error: Some(err.to_string()),
                                        };
                                        let _ = tx.send_control(&ack).await;
                                    }
                                    ControlMsg::VirtualDisplayStop => {
                                        let detached = vdd.detach_if_owner(&peer_bytes, owner_connection);
                                        if !vdd.has_peer(&peer_bytes) {
                                            governor
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .release_peer(&peer_bytes);
                                        }
                                        owns_virtual_display = None;
                                        if detached {
                                            self.log(format!("Extended display stopped for {peer_name}"));
                                        }
                                        if let Ok(latest) = provider.topology_now() {
                                            apply_host_topology(&mut topology, &mut input, latest.clone());
                                            let _ = tx
                                                .send_control(&rustmote_win_host::monitors::control_topology(&latest))
                                                .await;
                                        }
                                    }
                                    _ => {}
                                }
                                continue;
                            }
                            if let Some(perms) = permission_guard.current_permissions() {
                                let blocked = *session_block_rx.borrow();
                                let _ = input.set_permissions(effective_input_permissions(perms, blocked));
                                if perms.contains(PeerPermissions::CLIPBOARD) {
                                    let _ = input.start_clipboard_watcher();
                                }
                                if !perms.contains(PeerPermissions::EXTENDED_DISPLAY)
                                    && owns_virtual_display == Some(owner_connection)
                                {
                                    let detached = vdd.detach_if_owner(&peer_bytes, owner_connection);
                                    if !vdd.has_peer(&peer_bytes) {
                                        governor
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .release_peer(&peer_bytes);
                                    }
                                    owns_virtual_display = None;
                                    if detached {
                                        self.log(format!(
                                            "Extended display revoked for {peer_name}; virtual monitor removed"
                                        ));
                                    }
                                    if let Ok(latest) = provider.topology_now() {
                                        apply_host_topology(&mut topology, &mut input, latest.clone());
                                        let _ = tx
                                            .send_control(&rustmote_win_host::monitors::control_topology(&latest))
                                            .await;
                                    }
                                }
                            }
                            if let ControlMsg::InputMode { raw_scancode } = msg {
                                let _ = input.set_mode(if raw_scancode {
                                    InputMode::RawScancode
                                } else {
                                    InputMode::UnicodeIme
                                });
                                continue;
                            }
                            match msg {
                                ControlMsg::SelectMonitor { monitor_id, max_width, max_height, target_fps } => {
                                    let target = topology.resolve(monitor_id);
                                    match target {
                                        Some(monitor) => {
                                            let selection = StreamSelection::new(max_width, max_height, target_fps);
                                            // Same monitor means a selection change (quality preset):
                                            // update in place so an identical selection stays a no-op
                                            // instead of tearing down and restarting the pipeline.
                                            let result = if current_monitor == Some(monitor) {
                                                pipelines.set_selection(monitor, selection)
                                            } else {
                                                pipelines.switch_monitor(
                                                    &viewer_key,
                                                    current_monitor.take(),
                                                    monitor,
                                                    selection,
                                                    sink.clone(),
                                                )
                                            };
                                            match result {
                                                Ok(()) => {
                                                    current_monitor = Some(monitor);
                                                    *session_monitor
                                                        .lock()
                                                        .unwrap_or_else(|p| p.into_inner()) =
                                                        Some(monitor_id);
                                                }
                                                Err(err) => self.log(format!("Host stream start failed: {err}")),
                                            }
                                        }
                                        None => self.log(format!("Host: monitor {monitor_id} not found in topology")),
                                    }
                                }
                                ControlMsg::PliRequest { monitor_id, last_good_frame_id } => {
                                    let _ = last_good_frame_id;
                                    if let Some(monitor) = topology.resolve(monitor_id) {
                                        pipelines.force_keyframe(monitor);
                                    }
                                }
                                ControlMsg::BitrateHint { monitor_id, target_kbps, rtt_us, loss_ppm } => {
                                    let _ = (rtt_us, loss_ppm);
                                    if let Some(monitor) = topology.resolve(monitor_id) {
                                        pipelines.set_bitrate_kbps(monitor, target_kbps);
                                    }
                                }
                                ControlMsg::InputBatch { events, .. } => {
                                    if let Err(err) = input.inject_events(&events) {
                                        log::debug!("Host input inject: {err}");
                                    }
                                }
                                ControlMsg::ClipboardText { utf8, .. } => {
                                    if let Err(err) = input.handle_control(&ControlMsg::ClipboardText { seq: 0, utf8 }) {
                                        log::debug!("Host clipboard write: {err}");
                                    }
                                }
                                ControlMsg::VirtualDisplayRequest {
                                    width,
                                    height,
                                    refresh_mhz,
                                    dpi_scale,
                                    orientation,
                                    position_hint,
                                } => {
                                    let permissions = permission_guard
                                        .current_permissions()
                                        .unwrap_or(PeerPermissions::NONE);
                                    let authorized = governor
                                        .lock()
                                        .unwrap_or_else(|p| p.into_inner())
                                        .authorize_request(peer_bytes, permissions, Instant::now());
                                    if let Err(err) = authorized {
                                        self.log(format!("Extended display denied for {peer_name}: {err}"));
                                        let ack = ControlMsg::VirtualDisplayAck {
                                            monitor_id: 0,
                                            actual_width: 0,
                                            actual_height: 0,
                                            actual_refresh_mhz: 0,
                                            error: Some(err.to_string()),
                                        };
                                        let _ = tx.send_control(&ack).await;
                                        continue;
                                    }
                                    let mut spec = VirtualDisplaySpec::new(
                                        u32::from(width),
                                        u32::from(height),
                                        refresh_mhz,
                                        dpi_scale,
                                    )
                                    .clamped();
                                    spec.orientation = core_orientation(orientation);
                                    spec.position_hint = position_hint
                                        .map(|hint| DisplayPositionHint { x: hint.x, y: hint.y });
                                    spec.display_key = u64::from_le_bytes(
                                        peer_bytes[..8].try_into().unwrap_or([0u8; 8]),
                                    );
                                    let side = layout_store.resolve_side(
                                        &peer_bytes,
                                        spec.position_hint,
                                        self.vdd_default_side(),
                                    );
                                    match vdd.attach_or_update(peer_bytes, owner_connection, spec) {
                                        Ok(handle) => {
                                            owns_virtual_display = Some(owner_connection);
                                            layout_store.set(
                                                peer_bytes,
                                                LayoutPreference { side },
                                            );
                                            let monitor = wait_for_virtual_monitor(
                                                &provider,
                                                handle.adapter_luid,
                                                handle.target_id,
                                                Duration::from_millis(1500),
                                            )
                                            .await;
                                            let (monitor_id, error) = match monitor {
                                                Some((id, _)) => {
                                                    if let Err(err) = rustmote_win_host::vdd::layout::position_virtual_display(
                                                        handle.adapter_luid,
                                                        handle.target_id,
                                                        side,
                                                    ) {
                                                        self.log(format!("Virtual display layout: {err}"));
                                                    }
                                                    (wire_monitor_id(id), None)
                                                }
                                                None => (
                                                    0,
                                                    Some("virtual display attached but not yet visible".to_string()),
                                                ),
                                            };
                                            // Refresh topology mirrors BEFORE telling Android, so
                                            // an immediate SelectMonitor resolves the virtual id.
                                            let latest_topology = provider.topology_now().ok();
                                            if let Some(latest) = &latest_topology {
                                                apply_host_topology(&mut topology, &mut input, latest.clone());
                                            }
                                            let ack = ControlMsg::VirtualDisplayAck {
                                                monitor_id,
                                                actual_width: u16::try_from(handle.spec.width).unwrap_or(u16::MAX),
                                                actual_height: u16::try_from(handle.spec.height).unwrap_or(u16::MAX),
                                                actual_refresh_mhz: handle.spec.refresh_mhz,
                                                error,
                                            };
                                            if tx.send_control(&ack).await.is_err() {
                                                break;
                                            }
                                            if let Some(latest) = &latest_topology
                                                && tx
                                                    .send_control(&rustmote_win_host::monitors::control_topology(latest))
                                                    .await
                                                    .is_err()
                                            {
                                                break;
                                            }
                                            self.log(format!(
                                                "Extended display {:?} for {peer_name} ({}x{} @ {} mHz, side {})",
                                                monitor_id,
                                                handle.spec.width,
                                                handle.spec.height,
                                                handle.spec.refresh_mhz,
                                                side.as_str()
                                            ));
                                        }
                                        Err(err) => {
                                            if !vdd.has_peer(&peer_bytes) {
                                                governor
                                                    .lock()
                                                    .unwrap_or_else(|p| p.into_inner())
                                                    .release_peer(&peer_bytes);
                                            }
                                            self.log(format!("Extended display attach failed for {peer_name}: {err}"));
                                            let ack = ControlMsg::VirtualDisplayAck {
                                                monitor_id: 0,
                                                actual_width: 0,
                                                actual_height: 0,
                                                actual_refresh_mhz: 0,
                                                error: Some(err.to_string()),
                                            };
                                            let _ = tx.send_control(&ack).await;
                                        }
                                    }
                                }
                                ControlMsg::VirtualDisplayStop => {
                                    let detached = vdd.detach_if_owner(&peer_bytes, owner_connection);
                                    if !vdd.has_peer(&peer_bytes) {
                                        governor
                                            .lock()
                                            .unwrap_or_else(|p| p.into_inner())
                                            .release_peer(&peer_bytes);
                                    }
                                    owns_virtual_display = None;
                                    if detached {
                                        self.log(format!("Extended display stopped for {peer_name}"));
                                    }
                                    if let Ok(latest) = provider.topology_now() {
                                        apply_host_topology(&mut topology, &mut input, latest.clone());
                                        let _ = tx
                                            .send_control(&rustmote_win_host::monitors::control_topology(&latest))
                                            .await;
                                    }
                                }
                                _ => {}
                            }
                        }
                        Err(_) => break,
                    }
                }
                Some(msg) = control_rx.recv() => {
                    if tx.send_control(&msg).await.is_err() { break; }
                }
                _ = pump.recv() => break,
                _ = tick.tick() => {
                    if last_rx.elapsed() > HEARTBEAT_DEAD {
                        break;
                    }
                    if tx.send_control(&ControlMsg::Heartbeat { ts_us: unix_now_secs() }).await.is_err() {
                        break;
                    }
                    if let Some(perms) = permission_guard.current_permissions() {
                        let blocked = *session_block_rx.borrow();
                        let _ = input.set_permissions(effective_input_permissions(perms, blocked));
                        if !perms.contains(PeerPermissions::EXTENDED_DISPLAY)
                            && owns_virtual_display == Some(owner_connection)
                        {
                            let detached = vdd.detach_if_owner(&peer_bytes, owner_connection);
                            if !vdd.has_peer(&peer_bytes) {
                                governor
                                    .lock()
                                    .unwrap_or_else(|p| p.into_inner())
                                    .release_peer(&peer_bytes);
                            }
                            owns_virtual_display = None;
                            if detached {
                                self.log(format!(
                                    "Extended display revoked for {peer_name}; virtual monitor removed"
                                ));
                            }
                            if let Ok(latest) = provider.topology_now() {
                                apply_host_topology(&mut topology, &mut input, latest.clone());
                                if tx
                                    .send_control(&rustmote_win_host::monitors::control_topology(&latest))
                                    .await
                                    .is_err()
                                {
                                    break;
                                }
                            }
                        }
                    }
                    if let Some(monitor) = current_monitor
                        && let Some(stats) = pipelines.stats(monitor)
                    {
                        let capture_ms = (stats.capture_ms.samples > 0)
                            .then_some(stats.capture_ms.p50_ms);
                        let encode_ms = (stats.encode_ms.samples > 0)
                            .then_some(stats.encode_ms.p50_ms);
                        if (capture_ms.is_some() || encode_ms.is_some())
                            && tx
                                .send_control(&ControlMsg::HostMetrics {
                                    capture_ms,
                                    encode_ms,
                                })
                                .await
                                .is_err()
                        {
                            break;
                        }
                    }
                    if let Ok(latest) = provider.topology_now()
                        && apply_host_topology(&mut topology, &mut input, latest.clone())
                    {
                        if let Ok(msg) = pipelines.control_topology()
                            && tx.send_control(&msg).await.is_err()
                        {
                            break;
                        }
                    }
                    if let Some(text) = input.poll_clipboard() {
                        clipboard_seq += 1;
                        let msg = ControlMsg::ClipboardText { seq: clipboard_seq, utf8: text };
                        if tx.send_control(&msg).await.is_err() {
                            break;
                        }
                    }
                }
            }
        }
        if session_kicked.load(Ordering::Acquire) {
            connection.close(
                VarInt::from_u32(CLOSE_DECLINED),
                b"rustmote: disconnected by host",
            );
        }
        let _ = input.disconnect();
        if owns_virtual_display == Some(owner_connection) {
            vdd.detach_if_owner(&peer_bytes, owner_connection);
        }
        // Only release the governor slot when no newer connection owns the
        // peer's virtual display (reconnect replaces the owner).
        if !vdd.has_peer(&peer_bytes) {
            governor
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .release_peer(&peer_bytes);
        }
        // Unsubscribe only this connection's own monitor; other concurrent
        // connections from the same peer keep their streams.
        if let Some(monitor) = current_monitor.take() {
            pipelines.unsubscribe(&viewer_key, monitor);
        }
    }

    // -- Lifecycle ---------------------------------------------------------

    /// Stop all runtime work (called on window quit / Drop).
    pub fn shutdown(&self) {
        if let Some(handle) = self
            .viewer_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            handle.abort();
        }
        let _ = self.close_all_monitor_windows();
        self.stop_host();
    }

    // -- Window helpers used by main.rs -----------------------------------

    pub fn handle_window_close(&self, hwnd: isize) -> bool {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        if state.minimize_to_tray && state.hosting {
            drop(state);
            // SAFETY: valid top-level window handle; hides the main window.
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                    windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void),
                    windows::Win32::UI::WindowsAndMessaging::SW_HIDE,
                );
            }
            return true;
        }
        false
    }

    pub fn show_main_window(&self, hwnd: isize) {
        // SAFETY: valid top-level window handle; restores and focuses the window.
        unsafe {
            let hwnd = windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void);
            let _ = windows::Win32::UI::WindowsAndMessaging::ShowWindow(
                hwnd,
                windows::Win32::UI::WindowsAndMessaging::SW_SHOW,
            );
            let _ = windows::Win32::UI::WindowsAndMessaging::SetForegroundWindow(hwnd);
        }
    }
}

impl Drop for DesktopController {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// Sink wrapper letting the host pipeline send on the session's connection
/// while the session loop continues reading inbound datagrams.
struct SessionDatagramsSink(SessionDatagrams);

impl DatagramSink for SessionDatagramsSink {
    fn max_datagram_size(&self) -> Option<usize> {
        self.0.max_datagram_size()
    }

    fn send_datagram(
        &self,
        header: &rustmote_proto::DatagramHeader,
        payload: &[u8],
    ) -> Result<(), HostError> {
        self.0
            .try_send_datagram(header, payload)
            .map_err(|err| HostError::Capture(format!("datagram send: {err}")))
    }
}

// ---------------------------------------------------------------------------
// Helpers
// ---------------------------------------------------------------------------

/// Permissions used by the host input controller for one session. Pausing
/// input removes only `CONTROL_INPUT`, so revoking it releases held keys while
/// clipboard/video/audio permissions stay untouched.
fn effective_input_permissions(permissions: PeerPermissions, input_blocked: bool) -> PeerPermissions {
    let mut effective = permissions;
    if input_blocked {
        effective.remove(PeerPermissions::CONTROL_INPUT);
    }
    effective
}

/// Resolve once this viewer attempt is cancelled (cooperative teardown).
async fn wait_viewer_cancel(cancel: &mut tokio::sync::watch::Receiver<bool>) {
    loop {
        if *cancel.borrow_and_update() {
            return;
        }
        if cancel.changed().await.is_err() {
            return;
        }
    }
}

/// Whether a closed connection carries a permanent auth/permission rejection
/// code (`not paired`, `revoked`, `declined`). These must never auto-reconnect;
/// every other close reason — network loss, idle timeout, transport reset — is
/// transient and retryable.
fn is_permanent_rejection(conn: &Connection) -> bool {
    match conn.close_reason() {
        Some(ConnectionError::ApplicationClosed(reason)) => {
            let code = reason.error_code;
            code == VarInt::from_u32(CLOSE_NOT_PAIRED)
                || code == VarInt::from_u32(CLOSE_REVOKED)
                || code == VarInt::from_u32(CLOSE_DECLINED)
        }
        _ => false,
    }
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
}

fn relay_label(config: &RelayConfig) -> String {
    match config {
        RelayConfig::Default => "Default relay".into(),
        RelayConfig::Disabled => "LAN only".into(),
        RelayConfig::Custom(_) => "Custom HTTPS relay".into(),
    }
}

fn download_dir() -> PathBuf {
    std::env::var_os("USERPROFILE")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir)
        .join("Downloads")
        .join("Rustmote")
}

/// Permissions granted when the user picks "Always allow" in the consent
/// prompt: everything the peer already has, plus unattended connects.
#[must_use]
pub fn always_allow_permissions(current: PeerPermissions) -> u8 {
    (current | PeerPermissions::UNATTENDED).bits()
}

fn short_id(id: &str) -> String {
    if id.len() <= 16 {
        id.to_string()
    } else {
        format!("{}…{}", &id[..8], &id[id.len() - 6..])
    }
}

fn initial_path(conn: &Connection) -> ConnectionPath {
    let paths = conn.paths();
    for path in paths.iter() {
        if !path.is_selected() {
            continue;
        }
        return match path.remote_addr() {
            TransportAddr::Ip(addr) => estimate_path(Some(*addr), false),
            TransportAddr::Relay(_) => ConnectionPath::Relay,
            _ => ConnectionPath::Detecting,
        };
    }
    ConnectionPath::Detecting
}

/// Choose the monitor to drive for a topology update: keep the previous
/// selection when it still exists, else follow the host active monitor, else
/// the first monitor. Wire id `0` is a valid monitor, so never use zero as a
/// sentinel.
fn preferred_monitor(
    monitors: &[MonitorUi],
    active_monitor_id: u8,
    previous: Option<u8>,
) -> Option<u8> {
    previous
        .filter(|id| monitors.iter().any(|monitor| monitor.id == *id))
        .or_else(|| {
            monitors
                .iter()
                .find(|monitor| monitor.id == active_monitor_id)
                .map(|monitor| monitor.id)
        })
        .or_else(|| monitors.first().map(|monitor| monitor.id))
}

fn resolve_wire_monitor(topology: &DisplayTopology, wire_id: u8) -> Option<MonitorId> {
    topology
        .monitors
        .iter()
        .find(|monitor| wire_monitor_id(monitor.id) == wire_id)
        .map(|monitor| monitor.id)
}

fn detect_local_ipv4() -> Option<Ipv4Addr> {
    use windows::Win32::NetworkManagement::IpHelper::{
        GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST,
        GetAdaptersAddresses, IP_ADAPTER_ADDRESSES_LH,
    };
    use windows::Win32::NetworkManagement::Ndis::IfOperStatusUp;
    use windows::Win32::Networking::WinSock::{AF_INET, SOCKADDR_IN};

    const ERROR_SUCCESS: u32 = 0;
    const ERROR_BUFFER_OVERFLOW: u32 = 111;
    const IF_TYPE_SOFTWARE_LOOPBACK: u32 = 24;

    let flags = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut size = 16 * 1024u32;
    for _ in 0..4 {
        // u64 backing guarantees the alignment required by IP_ADAPTER_ADDRESSES.
        let mut buffer = vec![0u64; (size as usize).div_ceil(8)];
        let result = unsafe {
            GetAdaptersAddresses(
                2, // AF_INET
                flags,
                None,
                Some(buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>()),
                &mut size,
            )
        };
        if result == ERROR_BUFFER_OVERFLOW {
            continue;
        }
        if result != ERROR_SUCCESS {
            return None;
        }
        let mut preferred = None;
        let mut fallback = None;
        let mut adapter = buffer.as_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        while !adapter.is_null() {
            // SAFETY: adapter points into the GetAdaptersAddresses buffer.
            let info = unsafe { &*adapter };
            if info.OperStatus == IfOperStatusUp && info.IfType != IF_TYPE_SOFTWARE_LOOPBACK {
                let has_gateway = !info.FirstGatewayAddress.is_null();
                let mut unicast = info.FirstUnicastAddress;
                while !unicast.is_null() {
                    // SAFETY: unicast points into the same adapter buffer.
                    let entry = unsafe { &*unicast };
                    let sockaddr = entry.Address.lpSockaddr;
                    if !sockaddr.is_null() {
                        // SAFETY: AF_INET socket address for this adapter entry.
                        let sock = unsafe { *(sockaddr.cast::<SOCKADDR_IN>()) };
                        if sock.sin_family == AF_INET {
                            // SAFETY: sin_family == AF_INET initializes the S_addr field.
                            let raw = unsafe { sock.sin_addr.S_un.S_addr };
                            let ip = Ipv4Addr::from(raw.to_ne_bytes());
                            if !ip.is_unspecified() && !ip.is_loopback() {
                                if has_gateway && !ip.is_link_local() {
                                    preferred.get_or_insert(ip);
                                } else {
                                    fallback.get_or_insert(ip);
                                }
                            }
                        }
                    }
                    unicast = entry.Next;
                }
            }
            adapter = info.Next;
        }
        if preferred.is_some() || fallback.is_some() {
            return preferred.or(fallback);
        }
        return None;
    }
    None
}

fn local_lan_addrs(endpoint: &RustmoteEndpoint) -> Vec<SocketAddr> {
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

#[cfg(test)]
mod tests {
    use super::*;

    fn test_monitor(id: u32, name: &str) -> rustmote_core::MonitorInfo {
        rustmote_core::MonitorInfo {
            id: MonitorId(id),
            name: name.to_string(),
            bounds_px: rustmote_core::RectPx {
                x: 0,
                y: 0,
                width: 1920,
                height: 1080,
            },
            dpi_scale: 1.0,
            refresh_mhz: 60_000,
            is_primary: true,
            is_virtual: false,
        }
    }

    #[test]
    fn host_subscriptions_are_keyed_per_connection() {
        let first = viewer_key_for_connection("peer-a", 1);
        let second = viewer_key_for_connection("peer-a", 2);
        assert_ne!(first, second, "same peer monitor connections must not collide");
        assert_eq!(first, viewer_key_for_connection("peer-a", 1));
    }

    #[test]
    fn online_counter_saturates_and_removes_zero_entries() {
        let mut online = HashMap::new();
        register_host_session_online(&mut online, "peer-a");
        register_host_session_online(&mut online, "peer-a");
        assert_eq!(online.get("peer-a"), Some(&2));
        unregister_host_session_online(&mut online, "peer-a");
        assert_eq!(online.get("peer-a"), Some(&1));
        unregister_host_session_online(&mut online, "peer-a");
        assert!(!online.contains_key("peer-a"));

        // stop_host() clears the map while a session is active; late teardown
        // must neither panic nor recreate an entry.
        unregister_host_session_online(&mut online, "peer-a");
        assert!(online.is_empty());
    }

    #[test]
    fn input_pause_removes_only_control_permission() {
        let all = PeerPermissions::VIEW_SCREEN
            | PeerPermissions::CONTROL_INPUT
            | PeerPermissions::EXTENDED_DISPLAY
            | PeerPermissions::CLIPBOARD
            | PeerPermissions::AUDIO
            | PeerPermissions::FILE_TRANSFER;
        assert_eq!(effective_input_permissions(all, false), all);
        let paused = effective_input_permissions(all, true);
        assert!(!paused.contains(PeerPermissions::CONTROL_INPUT));
        assert!(paused.contains(PeerPermissions::VIEW_SCREEN));
        assert!(paused.contains(PeerPermissions::CLIPBOARD));
        assert!(paused.contains(PeerPermissions::EXTENDED_DISPLAY));
        assert!(paused.contains(PeerPermissions::AUDIO));
        assert!(paused.contains(PeerPermissions::FILE_TRANSFER));

        let view_only = PeerPermissions::VIEW_SCREEN;
        assert_eq!(effective_input_permissions(view_only, true), view_only);
    }

    #[test]
    fn preferred_monitor_accepts_wire_zero_and_preserves_selection() {
        let monitor = |id: u8| MonitorUi {
            id,
            name: format!("Monitor {id}"),
            width: 1920,
            height: 1080,
            is_primary: id == 0,
        };
        let monitors = vec![monitor(0), monitor(2)];

        // Wire id 0 is a real monitor, not an "unset" sentinel.
        assert_eq!(preferred_monitor(&monitors, 0, None), Some(0));
        assert_eq!(preferred_monitor(&monitors, 2, None), Some(2));
        // An existing user selection wins even over the host active monitor.
        assert_eq!(preferred_monitor(&monitors, 2, Some(0)), Some(0));
        // A stale selection falls back to the host active monitor.
        assert_eq!(preferred_monitor(&monitors, 2, Some(9)), Some(2));
        assert_eq!(preferred_monitor(&[], 0, Some(0)), None);
    }

    #[test]
    fn viewer_current_monitor_uses_option_not_zero_sentinel() {
        let mut viewer = ViewerUi::default();
        viewer.monitors = vec![MonitorUi {
            id: 0,
            name: "Main".to_string(),
            width: 1920,
            height: 1080,
            is_primary: true,
        }];
        viewer.active_monitor = 0;
        assert_eq!(viewer.current_monitor(), Some(0));

        viewer.monitors.push(MonitorUi {
            id: 2,
            name: "Side".to_string(),
            width: 2560,
            height: 1440,
            is_primary: false,
        });
        viewer.selected_monitor = Some(2);
        assert_eq!(viewer.current_monitor(), Some(2));

        // Missing selection falls back to the active monitor.
        viewer.selected_monitor = Some(9);
        assert_eq!(viewer.current_monitor(), Some(0));

        viewer.monitors.clear();
        assert_eq!(viewer.current_monitor(), None);
    }

    #[test]
    fn host_topology_mirror_tracks_hotplug_and_wire_zero() {
        let mut mirror = HostTopologyMirror::new(DisplayTopology {
            generation: 1,
            monitors: vec![test_monitor(0x10A, "Main")],
        });
        assert_eq!(mirror.resolve(0x0A), Some(MonitorId(0x10A)));

        let hotplugged = DisplayTopology {
            generation: 2,
            monitors: vec![test_monitor(0x100, "Hotplug")],
        };
        assert!(mirror.update(hotplugged.clone()));
        // wire_monitor_id 0 is a valid monitor (hash & 0xff may be zero).
        assert_eq!(mirror.resolve(0), Some(MonitorId(0x100)));
        assert!(!mirror.update(hotplugged));
    }

    #[test]
    fn secondary_monitor_never_clobbers_main_video_size() {
        let bridge = BridgeState::new(true);
        bridge.update_video_size((1920, 1080));
        apply_video_size(&SurfaceRoute::Main, &bridge, (1280, 720));
        let (w, h) = *bridge.video_size.lock().unwrap();
        assert_eq!((w, h), (1280, 720));

        let shared = Arc::new(ViewportShared::new());
        apply_video_size(
            &SurfaceRoute::Monitor {
                monitor_id: 2,
                shared,
            },
            &bridge,
            (800, 600),
        );
        let (w, h) = *bridge.video_size.lock().unwrap();
        assert_eq!((w, h), (1280, 720));
    }

    #[tokio::test]
    async fn viewer_cancel_wakes_on_signal_and_sender_drop() {
        let (tx, mut rx) = tokio::sync::watch::channel(false);
        let waiter = tokio::spawn(async move {
            wait_viewer_cancel(&mut rx).await;
        });
        tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_millis(500), waiter)
            .await
            .expect("signal wakes waiter")
            .unwrap();

        let (tx, mut rx) = tokio::sync::watch::channel(false);
        drop(tx);
        tokio::time::timeout(Duration::from_millis(500), async move {
            wait_viewer_cancel(&mut rx).await;
        })
        .await
        .expect("sender drop wakes waiter");
    }

    fn binding_for(
        monitor: rustmote_core::MonitorInfo,
        adapter_luid: u64,
        target_id: u32,
    ) -> rustmote_win_host::MonitorBinding {
        rustmote_win_host::MonitorBinding {
            monitor,
            device_name: r"\\.\DISPLAY9".into(),
            hmonitor: 0,
            adapter_luid,
            target_id,
        }
    }

    #[test]
    fn virtual_monitor_matching_requires_target_id_for_second_concurrent_display() {
        let physical = test_monitor(0x10A, "Main");
        let mut virtual_one = test_monitor(0x120, "Phone-1");
        virtual_one.is_primary = false;
        virtual_one.is_virtual = true;
        let mut virtual_two = test_monitor(0x130, "Phone-2");
        virtual_two.is_primary = false;
        virtual_two.is_virtual = true;
        // SudoVDA exposes both virtual monitors on the same adapter LUID.
        let mut bindings = HashMap::new();
        bindings.insert(physical.id, binding_for(physical.clone(), 0x100, 7));
        bindings.insert(virtual_one.id, binding_for(virtual_one.clone(), 0xAAA, 1));
        bindings.insert(virtual_two.id, binding_for(virtual_two.clone(), 0xAAA, 2));
        let topology = DisplayTopology {
            generation: 2,
            monitors: vec![physical, virtual_one, virtual_two],
        };
        let lookup = |id: MonitorId| bindings.get(&id).cloned();
        assert_eq!(
            match_virtual_monitor(&topology, lookup, 0xAAA, 1).map(|(id, _)| id),
            Some(MonitorId(0x120))
        );
        assert_eq!(
            match_virtual_monitor(&topology, lookup, 0xAAA, 2).map(|(id, _)| id),
            Some(MonitorId(0x130))
        );
        assert!(
            match_virtual_monitor(&topology, lookup, 0xAAA, 99).is_none(),
            "no fallback to another monitor on the same adapter"
        );
        assert!(
            match_virtual_monitor(&topology, lookup, 0x100, 7).is_none(),
            "physical primary is never matched as a virtual monitor"
        );
    }

    #[test]
    fn apply_host_topology_refreshes_mirror_and_input_controller_immediately() {
        let main = test_monitor(0x10A, "Main");
        let mut virtual_monitor = test_monitor(0x120, "Phone");
        virtual_monitor.is_primary = false;
        virtual_monitor.is_virtual = true;
        let initial = DisplayTopology {
            generation: 1,
            monitors: vec![main.clone()],
        };
        let mut mirror = HostTopologyMirror::new(initial.clone());
        let mut input = rustmote_win_host::InputController::new(initial);
        let latest = DisplayTopology {
            generation: 2,
            monitors: vec![main, virtual_monitor],
        };
        assert!(apply_host_topology(&mut mirror, &mut input, latest.clone()));
        assert_eq!(mirror.resolve(wire_monitor_id(MonitorId(0x120))), Some(MonitorId(0x120)));
        assert!(input
            .topology()
            .monitors
            .iter()
            .any(|monitor| monitor.id == MonitorId(0x120) && monitor.is_virtual));
        assert!(!mirror.update(latest));
    }
}
