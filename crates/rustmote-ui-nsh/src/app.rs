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
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iroh::endpoint::{Connection, VarInt};
use iroh::protocol::Router;
use iroh::{EndpointAddr, EndpointId, SecretKey, TransportAddr};
use rustmote_core::{
    DisplayTopology, FrameMeta, FrameRotation, InputEvent as CoreInputEvent, MonitorId,
    PeerPermissions,
};
use rustmote_media::{DecodeConfig, FrameReassembler, ReassemblerConfig, WinH264Decoder};
use rustmote_proto::{
    ControlMsg, CursorPosPayload, DatagramKind, HostCapabilities, OsKind, PROTO_VERSION,
};
use rustmote_transport::pairing::APPROVAL_TIMEOUT;
use rustmote_transport::{
    ALPN_PAIR, ALPN_SESSION, AcceptedSession, AclStore, PairApprovalRequest, PairModeKind,
    PairedPeer, PairingHost, RustmoteEndpoint, SessionDatagrams, SessionIo, SessionServer,
    TransportConfig, TransportError, load_or_create_device_secret, pair_with_pin, pair_with_qr,
};
use rustmote_win_host::{
    ClipboardSync, DatagramSink, DpapiSecretStore, HostError, InputMode, PipelineConfig,
    PipelineManager, StreamSelection, WinMonitorProvider, wire_monitor_id,
};
use tokio::sync::{mpsc, oneshot};

use crate::hud::{ConnectionPath, InputModeLabel, Telemetry, estimate_path};
use crate::input_capture::{InputRouter, LocalCommand};
use crate::pairing_view::{PairingCountdown, qr_svg, validate_pin};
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
    pub peer_id: String,
    pub peer_name: String,
    pub status: String,
    pub sas: Option<u16>,
    pub monitors: Vec<MonitorUi>,
    pub active_monitor: u8,
    pub selected_monitor: u8,
    pub raw_scancode: bool,
    pub hud_visible: bool,
    pub multi_window: bool,
    pub pointer_capture: bool,
    pub host_capabilities: u8,
    pub clipboard_events: u64,
    pub open_monitor_windows: Vec<u8>,
    pub hud: Telemetry,
    pub viewport: ViewportMetrics,
}

impl Default for ViewerUi {
    fn default() -> Self {
        Self {
            connecting: false,
            connected: false,
            peer_id: String::new(),
            peer_name: String::new(),
            status: "Idle".to_string(),
            sas: None,
            monitors: Vec::new(),
            active_monitor: 0,
            selected_monitor: 0,
            raw_scancode: false,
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
    pub host_status: String,
    pub pairing: Option<PairingUi>,
    pub pending_approvals: Vec<PendingApprovalUi>,
    pub peers: Vec<PeerUi>,
    pub viewer: ViewerUi,
    pub logs: Vec<String>,
    pub minimize_to_tray: bool,
    pub input_mode_label: &'static str,
    pub sas: Option<u16>,
}

impl AppSnapshot {
    /// Current host pairing card rendered with a fresh countdown, when open.
    #[must_use]
    pub fn pairing_card(
        &self,
        now: Instant,
    ) -> Option<(String, String, String, bool, bool, u64, u64)> {
        let pairing = self.pairing.as_ref()?;
        let countdown = PairingCountdown::start(pairing.opened_at);
        Some((
            pairing.qr_svg.clone(),
            pairing.qr_text.clone(),
            pairing.pin.clone(),
            countdown.qr_expired(now),
            countdown.window_expired(now),
            countdown.window_remaining_secs(now),
            countdown.qr_remaining_secs(now),
        ))
    }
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
    sas: Option<u16>,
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

struct HostRuntime {
    router: Arc<Router>,
    pairing: Arc<PairingHost>,
    server: Arc<SessionServer>,
    pipelines: Arc<PipelineManager>,
    provider: Arc<WinMonitorProvider>,
    tasks: Mutex<Vec<tokio::task::JoinHandle<()>>>,
}

struct ViewerIo {
    control_tx: mpsc::UnboundedSender<ControlMsg>,
}

struct MonitorStreamHandle {
    stream_task: tokio::task::JoinHandle<()>,
    stop: Arc<AtomicBool>,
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

/// Central desktop controller shared by the UI, input pump and session tasks.
pub struct DesktopController {
    runtime: tokio::runtime::Runtime,
    secret: SecretKey,
    acl: Arc<RwLock<AclStore>>,
    endpoint: tokio::sync::Mutex<Option<Arc<RustmoteEndpoint>>>,
    state: Mutex<UiState>,
    host: Mutex<Option<HostRuntime>>,
    viewer_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    viewer_io: Mutex<Option<ViewerIo>>,
    approvals: Mutex<Vec<PendingApproval>>,
    online: Mutex<HashMap<String, u32>>,
    registry: Arc<ViewportRegistry>,
    telemetry: Arc<Mutex<Telemetry>>,
    codec_name: Mutex<String>,
    router: Mutex<InputRouter>,
    bridge: Arc<BridgeState>,
    video_size: Arc<Mutex<(u32, u32)>>,
    input_seq: AtomicU64,
    monitor_windows: Mutex<BTreeMap<u8, MonitorStreamHandle>>,
}

// ---------------------------------------------------------------------------
// Monitor-window component handoff
// ---------------------------------------------------------------------------

struct PendingMonitorWindow {
    monitor_id: u8,
    shared: Arc<ViewportShared>,
    controller: Arc<DesktopController>,
    ready: Option<Arc<AtomicBool>>,
}

static MONITOR_WINDOW_SLOT: Mutex<Option<PendingMonitorWindow>> = Mutex::new(None);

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
    if let Some(ready) = pending.ready {
        ready.store(true, Ordering::Release);
    }
    Some(MonitorWindowContext {
        monitor_id: pending.monitor_id,
        shared: pending.shared,
        controller: pending.controller,
    })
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
        let endpoint_id = secret.public().to_string();
        let mut state = UiState {
            hosting: false,
            host_sessions: 0,
            host_status: "Host idle".to_string(),
            pairing: None,
            viewer: ViewerUi::default(),
            logs: Vec::new(),
            minimize_to_tray: false,
            sas: None,
        };
        state.log(format!("Device endpoint: {}", short_id(&endpoint_id)));
        Ok(Arc::new(Self {
            runtime,
            secret,
            acl: Arc::new(RwLock::new(acl)),
            endpoint: tokio::sync::Mutex::new(None),
            state: Mutex::new(state),
            host: Mutex::new(None),
            viewer_task: Mutex::new(None),
            viewer_io: Mutex::new(None),
            approvals: Mutex::new(Vec::new()),
            online: Mutex::new(HashMap::new()),
            registry: Arc::new(ViewportRegistry::new()),
            telemetry: Arc::new(Mutex::new(Telemetry::new())),
            codec_name: Mutex::new("unknown".to_string()),
            router: Mutex::new(InputRouter::new()),
            bridge,
            video_size: Arc::new(Mutex::new((0, 0))),
            input_seq: AtomicU64::new(0),
            monitor_windows: Mutex::new(BTreeMap::new()),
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
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let mut viewer = state.viewer.clone();
        viewer.open_monitor_windows = self.registry.monitor_ids();
        viewer.hud = self
            .telemetry
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();
        viewer.viewport = self.registry.main.metrics();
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
        AppSnapshot {
            endpoint_id: self.secret.public().to_string(),
            device_name: DEFAULT_DEVICE_NAME.to_string(),
            hosting: state.hosting,
            host_sessions: state.host_sessions,
            host_status: state.host_status.clone(),
            pairing: state.pairing.clone(),
            pending_approvals,
            peers,
            viewer,
            logs: state.logs.clone(),
            minimize_to_tray: state.minimize_to_tray,
            input_mode_label,
            sas: state.sas,
        }
    }

    fn log(&self, message: impl Into<String>) {
        self.state
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .log(message);
    }

    fn prune_expired_approvals(&self) {
        let mut approvals = self.approvals.lock().unwrap_or_else(|p| p.into_inner());
        approvals.retain(|pending| pending.created_at.elapsed() < APPROVAL_TIMEOUT);
    }

    async fn ensure_endpoint_async(&self) -> Result<Arc<RustmoteEndpoint>, TransportError> {
        let mut guard = self.endpoint.lock().await;
        if let Some(endpoint) = guard.as_ref() {
            return Ok(endpoint.clone());
        }
        let endpoint = Arc::new(
            RustmoteEndpoint::bind(TransportConfig {
                secret_key: Some(self.secret.clone()),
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

    // -- Host mode ---------------------------------------------------------

    pub fn start_host(self: &Arc<Self>) -> Result<(), String> {
        if self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_some()
        {
            return Ok(());
        }
        let endpoint = self.ensure_endpoint()?;
        let provider =
            Arc::new(WinMonitorProvider::new().map_err(|err| format!("monitor provider: {err}"))?);
        let pipelines = Arc::new(
            PipelineManager::new(provider.clone(), PipelineConfig::default())
                .map_err(|err| format!("pipeline manager: {err}"))?,
        );
        let (approval_tx, mut approval_rx) = mpsc::channel::<PairApprovalRequest>(8);
        let pairing = Arc::new(PairingHost::new(
            endpoint.id(),
            DEFAULT_DEVICE_NAME,
            self.acl.clone(),
            Some(approval_tx),
        ));
        let capabilities = HostCapabilities::SCREEN_HOST
            .union(HostCapabilities::INPUT_HOST)
            .union(HostCapabilities::UNICODE_IME)
            .union(HostCapabilities::RAW_SCANCODE);
        let (server, mut accepted_rx) = SessionServer::new(
            DEFAULT_DEVICE_NAME,
            OsKind::Windows,
            capabilities,
            self.acl.clone(),
        );
        let server = Arc::new(server);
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
            tasks: Mutex::new(Vec::new()),
        };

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
            .extend([approvals_task, sessions_task, window_task]);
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
        let host = self.host.lock().unwrap_or_else(|p| p.into_inner()).take();
        let Some(host) = host else {
            return;
        };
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
        host.pipelines.shutdown();
        let router = host.router.clone();
        self.runtime.spawn(async move {
            let _ = router.shutdown().await;
        });
        self.approvals
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        self.online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.hosting = false;
            state.host_sessions = 0;
            state.pairing = None;
            state.host_status = "Host stopped".to_string();
            state.log("Host mode stopped; active sessions closed");
        }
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
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = true;
            state.viewer.connected = false;
            state.viewer.status = "Pairing with PIN…".to_string();
            state.viewer.sas = None;
            state.sas = None;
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
                    controller.viewer_failed(format!("bind endpoint: {err}"));
                    return;
                }
            };
            let local_id = endpoint.id();
            let dial = tokio::time::timeout(
                DIAL_TIMEOUT,
                endpoint
                    .endpoint()
                    .connect(EndpointAddr::new(host_id), ALPN_PAIR),
            )
            .await;
            let conn = match dial {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    controller.viewer_failed(format!("pairing connect: {err}"));
                    return;
                }
                Err(_) => {
                    controller.viewer_failed("pairing connect timed out".to_string());
                    return;
                }
            };
            let notify = controller.clone();
            let outcome = pair_with_pin(
                &conn,
                local_id,
                DEFAULT_DEVICE_NAME,
                OsKind::Windows,
                &pin,
                move |sas| notify.on_viewer_sas(sas.0),
            )
            .await;
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    controller.viewer_failed(format!("pairing failed: {err}"));
                    return;
                }
            };
            if let Err(err) = controller.store_paired_peer(outcome.peer) {
                controller.viewer_failed(format!("persist ACL: {err}"));
                return;
            }
            let host_name = controller.peer_name(&host_id);
            controller.log(format!(
                "Paired with {} (SAS {:04}); connecting session",
                host_name, outcome.sas.0
            ));
            controller
                .run_viewer_connection(host_id, host_name, SurfaceRoute::Main)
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
        let addr = payload
            .to_endpoint_addr()
            .map_err(|err| format!("invalid QR address: {err}"))?;
        self.abort_viewer();
        self.begin_viewer_teardown_state(Some(host_id.to_string()));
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
                    controller.viewer_failed(format!("bind endpoint: {err}"));
                    return;
                }
            };
            let local_id = endpoint.id();
            let dial =
                tokio::time::timeout(DIAL_TIMEOUT, endpoint.endpoint().connect(addr, ALPN_PAIR))
                    .await;
            let conn = match dial {
                Ok(Ok(conn)) => conn,
                Ok(Err(err)) => {
                    controller.viewer_failed(format!("pairing connect: {err}"));
                    return;
                }
                Err(_) => {
                    controller.viewer_failed("pairing connect timed out".to_string());
                    return;
                }
            };
            let notify = controller.clone();
            let outcome = pair_with_qr(
                &conn,
                local_id,
                DEFAULT_DEVICE_NAME,
                OsKind::Windows,
                &payload,
                move |sas| notify.on_viewer_sas(sas.0),
            )
            .await;
            let outcome = match outcome {
                Ok(outcome) => outcome,
                Err(err) => {
                    controller.viewer_failed(format!("pairing failed: {err}"));
                    return;
                }
            };
            let host_name = outcome.peer.display_name.clone();
            if let Err(err) = controller.store_paired_peer(outcome.peer) {
                controller.viewer_failed(format!("persist ACL: {err}"));
                return;
            }
            controller
                .run_viewer_connection(host_id, host_name, SurfaceRoute::Main)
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
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = true;
            state.viewer.connected = false;
            state.viewer.status = "Connecting…".to_string();
        }
        let controller = self.clone();
        let handle = self.runtime.spawn(async move {
            controller
                .run_viewer_connection(peer_id, name, SurfaceRoute::Main)
                .await;
        });
        *self.viewer_task.lock().unwrap_or_else(|p| p.into_inner()) = Some(handle);
        Ok(())
    }

    fn on_viewer_sas(&self, sas: u16) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.sas = Some(sas);
            state.sas = Some(sas);
            state.viewer.status = format!("Verify SAS {:04} on the host", sas);
        }
    }

    fn viewer_failed(&self, reason: String) {
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = false;
            state.viewer.connected = false;
            state.viewer.status = reason.clone();
            state.log(reason);
        }
        self.bridge.active.store(false, Ordering::Release);
        self.bridge.set_pointer_capture(false, 0, (0, 0));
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
        state.viewer = ViewerUi::default();
        state.viewer.raw_scancode = raw;
        state.viewer.peer_id = peer_id.unwrap_or_default();
        state.sas = None;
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
        self.bridge.active.store(false, Ordering::Release);
        self.bridge.set_pointer_capture(false, 0, (0, 0));
    }

    fn abort_viewer(&self) {
        if let Some(handle) = self
            .viewer_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            handle.abort();
        }
        *self.viewer_io.lock().unwrap_or_else(|p| p.into_inner()) = None;
        let monitor_ids = self.close_all_monitor_windows();
        for id in monitor_ids {
            self.registry.unregister_monitor(id);
        }
        self.bridge.active.store(false, Ordering::Release);
        self.bridge.set_pointer_capture(false, 0, (0, 0));
    }

    pub fn disconnect_viewer(&self) {
        self.abort_viewer();
        let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let raw = state.viewer.raw_scancode;
        state.viewer = ViewerUi::default();
        state.viewer.raw_scancode = raw;
        state.viewer.status = "Disconnected".to_string();
        state.sas = None;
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

    pub fn select_monitor(&self, wire_id: u8) {
        if wire_id == 0 {
            return;
        }
        let (max_w, max_h) = {
            let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state
                .viewer
                .monitors
                .iter()
                .find(|monitor| monitor.id == wire_id)
                .map(|monitor| {
                    (
                        monitor.width.clamp(2, 16_384) as u16,
                        monitor.height.clamp(2, 16_384) as u16,
                    )
                })
                .unwrap_or((1920, 1080))
        };
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.selected_monitor = wire_id;
            state.viewer.status = format!("Switching to monitor {wire_id}");
        }
        self.registry.set_selected(wire_id);
        self.registry.main.clear();
        let _ = self.send_viewer_control(ControlMsg::SelectMonitor {
            monitor_id: wire_id,
            max_width: max_w,
            max_height: max_h,
            target_fps: 60,
        });
        self.refresh_pointer_capture();
    }

    pub fn cycle_monitor(&self, delta: i32) {
        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
        let monitors = &state.viewer.monitors;
        if monitors.is_empty() {
            return;
        }
        let current = state.viewer.selected_monitor;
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
        let stream_task = self.runtime.spawn(async move {
            controller
                .run_monitor_session(peer_id, target, monitor_id, (max_w, max_h))
                .await;
        });

        let stop = Arc::new(AtomicBool::new(false));
        let ready = Arc::new(AtomicBool::new(false));
        {
            let mut slot = MONITOR_WINDOW_SLOT
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            *slot = Some(PendingMonitorWindow {
                monitor_id,
                shared: shared.clone(),
                controller: self.clone(),
                ready: Some(ready.clone()),
            });
        }
        let controller = self.clone();
        let thread_stop = stop.clone();
        let thread_ready = ready.clone();
        let title_owned = title.to_string();
        let join = std::thread::Builder::new()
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
                        // Let the opener publish its map entry first.
                        std::thread::sleep(Duration::from_millis(60));
                        controller.on_monitor_window_closed(monitor_id);
                        return;
                    }
                };
                view.load(nsh_platform_windows::App::Rust(
                    nsh_platform_windows::Root::of::<crate::MonitorWindowRoot>(),
                ));
                for _ in 0..500 {
                    if thread_ready.load(Ordering::Acquire) {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(10));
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
            })
            .map_err(|err| format!("spawn monitor window thread: {err}"))?;

        // Wait until the new window's component consumed its context so the
        // next window in a multi-monitor loop sees a fresh handoff slot.
        for _ in 0..500 {
            if ready.load(Ordering::Acquire) {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        self.monitor_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(
                monitor_id,
                MonitorStreamHandle {
                    stream_task,
                    stop,
                    join: Some(join),
                },
            );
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
            handle.stream_task.abort();
            if let Some(join) = handle.join.take()
                && join.thread().id() != std::thread::current().id()
            {
                let _ = join.join();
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
        handle.stream_task.abort();
        if let Some(join) = handle.join.take() {
            let _ = join.join();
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

    async fn run_viewer_connection(
        self: Arc<Self>,
        peer_id: EndpointId,
        host_name: String,
        route: SurfaceRoute,
    ) {
        let endpoint = match self.ensure_endpoint_async().await {
            Ok(endpoint) => endpoint,
            Err(err) => {
                self.viewer_failed(format!("bind endpoint: {err}"));
                return;
            }
        };
        let dial = tokio::time::timeout(
            DIAL_TIMEOUT,
            endpoint
                .endpoint()
                .connect(EndpointAddr::new(peer_id), ALPN_SESSION),
        )
        .await;
        let conn = match dial {
            Ok(Ok(conn)) => conn,
            Ok(Err(err)) => {
                self.viewer_failed(format!("session connect: {err}"));
                return;
            }
            Err(_) => {
                self.viewer_failed("session connect timed out".to_string());
                return;
            }
        };
        let mut io = match SessionIo::open_client(conn.clone()).await {
            Ok(io) => io,
            Err(err) => {
                self.viewer_failed(format!("open control stream: {err}"));
                return;
            }
        };
        let hello = ControlMsg::Hello {
            proto_version: PROTO_VERSION,
            device_name: DEFAULT_DEVICE_NAME.to_string(),
            os_kind: OsKind::Windows,
            capabilities: HostCapabilities::empty(),
        };
        if let Err(err) = io.send_control(&hello).await {
            self.viewer_failed(format!("send hello: {err}"));
            return;
        }
        let host_capabilities =
            match tokio::time::timeout(HANDSHAKE_TIMEOUT, io.recv_control()).await {
                Ok(Ok(ControlMsg::Hello {
                    device_name,
                    capabilities,
                    ..
                })) => (device_name, capabilities),
                Ok(Ok(_)) => {
                    self.viewer_failed("host did not send Hello".to_string());
                    return;
                }
                Ok(Err(err)) => {
                    self.viewer_failed(format!("session handshake: {err}"));
                    return;
                }
                Err(_) => {
                    self.viewer_failed("session handshake timed out".to_string());
                    return;
                }
            };
        let (remote_name, capabilities) = host_capabilities;
        let final_name = if remote_name.trim().is_empty() {
            host_name
        } else {
            remote_name
        };

        let (mut tx, mut rx, dgrams) = io.into_split();
        let (control_tx, mut control_rx) = mpsc::unbounded_channel::<ControlMsg>();
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.viewer.connecting = false;
            state.viewer.connected = true;
            state.viewer.peer_id = peer_id.to_string();
            state.viewer.peer_name = final_name.clone();
            state.viewer.host_capabilities = capabilities.bits();
            state.viewer.status = format!("Connected to {final_name}");
            state.viewer.sas = None;
            state.sas = None;
            state.log(format!("Session established with {final_name}"));
        }
        *self.viewer_io.lock().unwrap_or_else(|p| p.into_inner()) = Some(ViewerIo {
            control_tx: control_tx.clone(),
        });
        self.bridge.active.store(true, Ordering::Release);
        {
            let mut telemetry = self.telemetry.lock().unwrap_or_else(|p| p.into_inner());
            telemetry.reset_session();
            let raw = self
                .router
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .raw_scancode();
            telemetry.set_input_mode(if raw {
                InputModeLabel::RawScancode
            } else {
                InputModeLabel::UnicodeIme
            });
            telemetry.set_path(initial_path(&conn));
        }

        // Decode worker thread owns the Media Foundation MFT / D3D11 device.
        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<DecodeJob>(4);
        let decode_route = route.clone();
        let decode_controller = self.clone();
        let registry = self.registry.clone();
        let bridge = self.bridge.clone();
        let video_size = self.video_size.clone();
        let is_main = matches!(route, SurfaceRoute::Main);
        let decode_thread = std::thread::Builder::new()
            .name("rustmote-decode".to_string())
            .spawn(move || {
                let mut decoder = match WinH264Decoder::new(DecodeConfig::default()) {
                    Ok(decoder) => {
                        decode_controller
                            .codec_name
                            .lock()
                            .unwrap_or_else(|p| p.into_inner())
                            .clone_from(&format!(
                                "{} ({})",
                                decoder.decoder_name(),
                                decoder.kind()
                            ));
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
                                        let width = decoded.meta.width;
                                        let height = decoded.meta.height;
                                        let shared = match &decode_route {
                                            SurfaceRoute::Main => registry.main.clone(),
                                            SurfaceRoute::Monitor { shared, .. } => shared.clone(),
                                        };
                                        let _ = shared.submit_decoded(decoded);
                                        if let Ok(mut size) = video_size.lock() {
                                            *size = (width, height);
                                        }
                                        bridge.update_video_size((width, height));
                                        if is_main {
                                            let decode_ms =
                                                started.elapsed().as_secs_f32() * 1000.0;
                                            decode_controller
                                                .telemetry
                                                .lock()
                                                .unwrap_or_else(|p| p.into_inner())
                                                .on_frame_decoded(Some(decode_ms), (width, height));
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
        let mut selected_sent = false;
        let mut last_rx = Instant::now();
        let mut tick = tokio::time::interval(Duration::from_secs(1));
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

        loop {
            tokio::select! {
                biased;
                Some(msg) = control_rx.recv() => {
                    if tx.send_control(&msg).await.is_err() {
                        break;
                    }
                }
                ctrl = rx.recv_control() => {
                    match ctrl {
                        Ok(msg) => {
                            last_rx = Instant::now();
                            let reply = self.handle_viewer_control(
                                &route,
                                is_main,
                                &mut selected_sent,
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
                dg = dgrams.recv_datagram() => {
                    let datagram = match dg {
                        Ok(datagram) => datagram,
                        Err(_) => break,
                    };
                    last_rx = Instant::now();
                    let header = datagram.header;
                    match header.kind {
                        DatagramKind::VideoChunk | DatagramKind::VideoFec => {
                            let outcome = reassembler.push(datagram, Instant::now());
                            if outcome.flush_decoder {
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
                    }
                }
            }
        }

        drop(control_tx);
        drop(decode_tx);
        conn.close(VarInt::from_u32(0), b"closed");
        if let Some(join) = decode_thread {
            let _ = join.join();
        }
        if is_main {
            *self.viewer_io.lock().unwrap_or_else(|p| p.into_inner()) = None;
            self.bridge.active.store(false, Ordering::Release);
            self.bridge.set_pointer_capture(false, 0, (0, 0));
            {
                let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                state.viewer.connected = false;
                state.viewer.connecting = false;
                state.viewer.status = "Disconnected".to_string();
                state.log("Viewer session ended");
            }
            let closed = self.close_all_monitor_windows();
            for id in closed {
                self.registry.unregister_monitor(id);
            }
            self.registry.main.clear();
        } else if let SurfaceRoute::Monitor { shared, .. } = &route {
            shared.clear();
        }
    }

    /// Secondary connection for one monitor's dedicated window: subscribes
    /// lazily to that monitor only and routes its frames to `shared`.
    async fn run_monitor_session(
        self: Arc<Self>,
        peer_id: EndpointId,
        route: SurfaceRoute,
        monitor_id: u8,
        max: (u16, u16),
    ) {
        let endpoint = match self.ensure_endpoint_async().await {
            Ok(endpoint) => endpoint,
            Err(err) => {
                self.log(format!("Monitor {monitor_id} stream: {err}"));
                return;
            }
        };
        let dial = tokio::time::timeout(
            DIAL_TIMEOUT,
            endpoint
                .endpoint()
                .connect(EndpointAddr::new(peer_id), ALPN_SESSION),
        )
        .await;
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
        let mut io = match SessionIo::open_client(conn.clone()).await {
            Ok(io) => io,
            Err(err) => {
                self.log(format!("Monitor {monitor_id} stream: {err}"));
                return;
            }
        };
        let hello = ControlMsg::Hello {
            proto_version: PROTO_VERSION,
            device_name: format!("{DEFAULT_DEVICE_NAME} (monitor {monitor_id})"),
            os_kind: OsKind::Windows,
            capabilities: HostCapabilities::empty(),
        };
        if io.send_control(&hello).await.is_err() {
            return;
        }
        match tokio::time::timeout(HANDSHAKE_TIMEOUT, io.recv_control()).await {
            Ok(Ok(ControlMsg::Hello { .. })) => {}
            _ => {
                conn.close(VarInt::from_u32(2), b"handshake failed");
                return;
            }
        }
        let (mut tx, mut rx, dgrams) = io.into_split();
        let select = ControlMsg::SelectMonitor {
            monitor_id,
            max_width: max.0.max(2),
            max_height: max.1.max(2),
            target_fps: 60,
        };
        if tx.send_control(&select).await.is_err() {
            return;
        }
        let (decode_tx, decode_rx) = std::sync::mpsc::sync_channel::<DecodeJob>(4);
        let decode_route = route.clone();
        let registry_for_decode = self.registry.clone();
        let bridge = self.bridge.clone();
        let decode_thread = std::thread::Builder::new()
            .name(format!("rustmote-mon-decode-{monitor_id}"))
            .spawn(move || {
                let Ok(mut decoder) = WinH264Decoder::new(DecodeConfig::default()) else {
                    return;
                };
                let shared = decode_route.shared(&registry_for_decode);
                while let Ok(job) = decode_rx.recv() {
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
                                    let size = (decoded.meta.width, decoded.meta.height);
                                    let _ = shared.submit_decoded(decoded);
                                    bridge.update_video_size(size);
                                }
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
                ctrl = rx.recv_control() => match ctrl {
                    Ok(ControlMsg::Heartbeat { ts_us }) => {
                        if tx.send_control(&ControlMsg::HeartbeatAck { echo_ts_us: ts_us }).await.is_err() {
                            break;
                        }
                    }
                    Ok(ControlMsg::DisplayTopology { monitors, .. }) => {
                        // Verify this monitor still exists; close lazily if removed.
                        if !monitors.iter().any(|m| m.monitor_id == monitor_id) {
                            break;
                        }
                    }
                    Ok(_) => {}
                    Err(_) => break,
                },
                dg = dgrams.recv_datagram() => {
                    let datagram = match dg {
                        Ok(datagram) => datagram,
                        Err(_) => break,
                    };
                    let header = datagram.header;
                    match header.kind {
                        DatagramKind::VideoChunk | DatagramKind::VideoFec => {
                            let outcome = reassembler.push(datagram, Instant::now());
                            if outcome.flush_decoder {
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
            let _ = join.join();
        }
        shared.clear();
        // The connection close above unsubscribes this viewer on the host,
        // lazily tearing down that monitor's encoder when it was the last one.
    }

    fn handle_viewer_control(
        &self,
        route: &SurfaceRoute,
        is_main: bool,
        selected_sent: &mut bool,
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
                let send_select = {
                    let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                    state.viewer.active_monitor = active_monitor_id;
                    state.viewer.monitors = monitor_uis;
                    if !*selected_sent
                        && state
                            .viewer
                            .monitors
                            .iter()
                            .any(|monitor| monitor.id == active_monitor_id)
                    {
                        state.viewer.selected_monitor = active_monitor_id;
                        *selected_sent = true;
                        true
                    } else {
                        false
                    }
                };
                let _ = route;
                if send_select {
                    self.registry.set_selected(active_monitor_id);
                    let (width, height) = {
                        let state = self.state.lock().unwrap_or_else(|p| p.into_inner());
                        state
                            .viewer
                            .monitors
                            .iter()
                            .find(|monitor| monitor.id == active_monitor_id)
                            .map(|monitor| {
                                (
                                    monitor.width.clamp(2, 16_384) as u16,
                                    monitor.height.clamp(2, 16_384) as u16,
                                )
                            })
                            .unwrap_or((1920, 1080))
                    };
                    let _ = self.send_viewer_control(ControlMsg::SelectMonitor {
                        monitor_id: active_monitor_id,
                        max_width: width,
                        max_height: height,
                        target_fps: 60,
                    });
                    self.refresh_pointer_capture();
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
        let peer_id = session.peer.peer_id();
        let initial_permissions = session.peer.permissions;
        let peer_key = peer_id
            .map(|id| id.to_string())
            .unwrap_or_else(|| "unknown".to_string());
        let Ok(host_pipelines) = self
            .host
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .as_ref()
            .map(|host| (host.pipelines.clone(), host.provider.clone()))
            .ok_or(())
        else {
            return;
        };
        let (pipelines, provider) = host_pipelines;
        let topology = match provider.topology_now() {
            Ok(topology) => topology,
            Err(err) => {
                self.log(format!("Host topology failed: {err}"));
                return;
            }
        };
        let mut input = rustmote_win_host::input::InputController::new(topology.clone());
        let _ = input.set_permissions(initial_permissions);
        if initial_permissions.contains(PeerPermissions::CLIPBOARD) {
            let _ = input.start_clipboard_watcher();
        }
        let (mut tx, mut rx, dgrams) = session.io.into_split();
        *self
            .online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(peer_key.clone())
            .or_insert(0) += 1;
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.host_sessions += 1;
            state.host_status = format!("Streaming to {peer_name}");
            state.log(format!("Viewer connected: {peer_name}"));
        }
        let viewer_key = peer_key.clone();
        let sink: Arc<dyn DatagramSink> = Arc::new(SessionDatagramsSink(dgrams.clone()));
        let mut current_monitor: Option<MonitorId> = None;
        let mut last_topology_generation = topology.generation;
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
                            let current_perms = {
                                let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
                                peer_id.and_then(|id| acl.get(&id).map(|peer| peer.permissions))
                            };
                            if let Some(required) = control_required_permission(&msg) {
                                if !current_perms.is_some_and(|perms| perms.contains(required)) {
                                    self.log(format!("Host denied {peer_name}: permission not granted"));
                                    continue;
                                }
                            }
                            if let Some(perms) = current_perms {
                                let _ = input.set_permissions(perms);
                                let _ = input.set_mode(match self.router.lock().unwrap_or_else(|p| p.into_inner()).raw_scancode() {
                                    true => InputMode::RawScancode,
                                    false => InputMode::UnicodeIme,
                                });
                                if perms.contains(PeerPermissions::CLIPBOARD) {
                                    let _ = input.start_clipboard_watcher();
                                }
                            }
                            match msg {
                                ControlMsg::SelectMonitor { monitor_id, max_width, max_height, target_fps } => {
                                    let target = resolve_wire_monitor(&topology, monitor_id);
                                    match target {
                                        Some(monitor) => {
                                            let selection = StreamSelection::new(max_width, max_height, target_fps);
                                            let result = pipelines.switch_monitor(
                                                &viewer_key,
                                                current_monitor.take(),
                                                monitor,
                                                selection,
                                                sink.clone(),
                                            );
                                            match result {
                                                Ok(()) => {
                                                    current_monitor = Some(monitor);
                                                }
                                                Err(err) => self.log(format!("Host stream start failed: {err}")),
                                            }
                                        }
                                        None => self.log(format!("Host: monitor {monitor_id} not found in topology")),
                                    }
                                }
                                ControlMsg::PliRequest { monitor_id, last_good_frame_id } => {
                                    let _ = last_good_frame_id;
                                    if let Some(monitor) = resolve_wire_monitor(&topology, monitor_id) {
                                        pipelines.force_keyframe(monitor);
                                    }
                                }
                                ControlMsg::BitrateHint { monitor_id, target_kbps, rtt_us, loss_ppm } => {
                                    let _ = (rtt_us, loss_ppm);
                                    if let Some(monitor) = resolve_wire_monitor(&topology, monitor_id) {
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
                                _ => {}
                            }
                        }
                        Err(_) => break,
                    }
                }
                dg = dgrams.recv_datagram() => {
                    match dg {
                        Ok(_) => { last_rx = Instant::now(); }
                        Err(_) => break,
                    }
                }
                _ = tick.tick() => {
                    if last_rx.elapsed() > HEARTBEAT_DEAD {
                        break;
                    }
                    if tx.send_control(&ControlMsg::Heartbeat { ts_us: unix_now_secs() }).await.is_err() {
                        break;
                    }
                    if let Ok(latest) = provider.topology_now()
                        && latest.generation != last_topology_generation
                    {
                        last_topology_generation = latest.generation;
                        let _ = input.set_topology(latest.clone());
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
        let _ = input.disconnect();
        pipelines.unsubscribe(&viewer_key, current_monitor.unwrap_or_else(|| MonitorId(0)));
        for monitor in pipelines.active_monitors() {
            pipelines.unsubscribe(&viewer_key, monitor);
        }
        *self
            .online
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .entry(peer_key.clone())
            .or_insert(0) -= 1;
        {
            let mut state = self.state.lock().unwrap_or_else(|p| p.into_inner());
            state.host_sessions = state.host_sessions.saturating_sub(1);
            if state.host_sessions == 0 {
                state.host_status = "Hosting (no active viewers)".to_string();
            }
            state.log(format!("Viewer disconnected: {peer_name}"));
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
        if let Some(handle) = self
            .viewer_task
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take()
        {
            handle.abort();
        }
        let ids: Vec<u8> = self
            .monitor_windows
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .keys()
            .copied()
            .collect();
        for id in ids {
            let _ = self.close_monitor_window(id);
        }
        if let Some(host) = self.host.lock().unwrap_or_else(|p| p.into_inner()).take() {
            host.pairing.close_window();
            host.pipelines.shutdown();
            for task in host
                .tasks
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .drain(..)
            {
                task.abort();
            }
            let router = host.router.clone();
            self.runtime.spawn(async move {
                let _ = router.shutdown().await;
            });
        }
    }
}

fn control_required_permission(msg: &ControlMsg) -> Option<PeerPermissions> {
    match msg {
        ControlMsg::SelectMonitor { .. }
        | ControlMsg::PliRequest { .. }
        | ControlMsg::BitrateHint { .. } => Some(PeerPermissions::VIEW_SCREEN),
        ControlMsg::InputBatch { .. } => Some(PeerPermissions::CONTROL_INPUT),
        ControlMsg::ClipboardText { .. } => Some(PeerPermissions::CLIPBOARD),
        ControlMsg::VirtualDisplayRequest { .. } => Some(PeerPermissions::EXTENDED_DISPLAY),
        _ => None,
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

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or(0)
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

fn resolve_wire_monitor(topology: &DisplayTopology, wire_id: u8) -> Option<MonitorId> {
    topology
        .monitors
        .iter()
        .find(|monitor| wire_monitor_id(monitor.id) == wire_id)
        .map(|monitor| monitor.id)
}

fn detect_local_ipv4() -> Option<Ipv4Addr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    socket.connect("8.8.8.8:80").ok()?;
    match socket.local_addr().ok()?.ip() {
        IpAddr::V4(v4) if !v4.is_unspecified() => Some(v4),
        _ => None,
    }
}

fn local_lan_addrs(endpoint: &RustmoteEndpoint) -> Vec<SocketAddr> {
    let local_ip = detect_local_ipv4();
    endpoint
        .endpoint()
        .bound_sockets()
        .into_iter()
        .filter_map(|addr| match addr {
            SocketAddr::V4(v4) => {
                let ip = if v4.ip().is_unspecified() {
                    local_ip?
                } else {
                    *v4.ip()
                };
                Some(SocketAddr::new(IpAddr::V4(ip), v4.port()))
            }
            SocketAddr::V6(_) => None,
        })
        .collect()
}
