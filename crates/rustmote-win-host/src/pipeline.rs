//! Lazy per-monitor capture/encode pipeline manager.
//!
//! A capture+encode thread exists only while at least one authenticated viewer
//! is subscribed to that monitor. The thread owns all D3D11/MFT resources and
//! tears them down on unsubscribe. Every monitor stream carries a monotonic
//! `stream_gen` epoch that increments on restart, selection change, mode change
//! or topology change so receivers drop stale datagrams.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustmote_core::{DisplayTopology, MonitorId, MonitorInfo, MonitorProvider, RectPx};
use rustmote_media::VideoPacketizer;
use rustmote_proto::{ControlMsg, DatagramHeader};
use rustmote_transport::SessionDatagrams;
use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoUninitialize};

use crate::capture::dxgi::DxgiCapture;
use crate::capture::wgc::WgcCapture;
use crate::capture::{
    CaptureBackendKind, CaptureError, CapturedFrame, FrameSource,
};
use crate::cursor::{CursorDatagram, CursorTracker};
use crate::encode::sw_fallback::bgra_to_i420_scaled;
use crate::encode::{
    AccessUnitAssembler, EncodedAccessUnit, EncoderKind, EncoderSettings, MfH264Encoder,
    SwH264Encoder,
};
use crate::error::HostError;
use crate::gpu::{
    BgraReadback, CrossAdapterBridge, GpuDevice, Nv12Converter, list_adapters,
    scaled_even_dimensions,
};
use crate::monitors::{MonitorBinding, WinMonitorProvider, wire_monitor_id};

/// Identifier of an authenticated viewer (e.g. a peer/session key).
pub type ViewerId = String;

const MAX_LATENCY_SAMPLES: usize = 4096;
const HW_POOL_SIZE: usize = 3;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct StreamSelection {
    /// 0 means native width (only even-rounded).
    pub max_width: u16,
    /// 0 means native height (only even-rounded).
    pub max_height: u16,
    /// Target frame rate, clamped to `1..=120` (0 defaults to 60).
    pub target_fps: u16,
}

impl Default for StreamSelection {
    fn default() -> Self {
        Self {
            max_width: 0,
            max_height: 0,
            target_fps: 60,
        }
    }
}

impl StreamSelection {
    #[must_use]
    pub fn new(max_width: u16, max_height: u16, target_fps: u16) -> Self {
        Self {
            max_width,
            max_height,
            target_fps,
        }
    }

    #[must_use]
    pub fn fps(&self) -> u32 {
        if self.target_fps == 0 {
            60
        } else {
            u32::from(self.target_fps.clamp(1, 120))
        }
    }

    #[must_use]
    pub fn target_dims(&self, src_w: u32, src_h: u32) -> (u32, u32) {
        scaled_even_dimensions(
            src_w,
            src_h,
            u32::from(self.max_width),
            u32::from(self.max_height),
        )
    }
}

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    /// Initial encoder bitrate before any `BitrateHint` arrives.
    pub default_bitrate_kbps: u32,
    /// Periodic IDR refresh interval while the desktop is static (0 disables).
    pub idle_refresh_interval_ms: u64,
    /// GOP length in frames (pipeline forces IDR at the boundary).
    pub keyframe_interval_frames: u32,
    /// Try a shared-texture GPU copy to another adapter's HW MFT before openh264.
    pub allow_cross_adapter: bool,
    /// Allow the CPU OpenH264 fallback when no hardware MFT is usable.
    pub allow_software_fallback: bool,
    /// DXGI `AcquireNextFrame` timeout when no frame is in flight.
    pub capture_timeout_ms: u32,
    /// Initial reconnect backoff after access-lost; doubles up to 500 ms.
    pub reconnect_backoff_ms: u64,
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            default_bitrate_kbps: 8000,
            idle_refresh_interval_ms: 1000,
            keyframe_interval_frames: 180,
            allow_cross_adapter: true,
            allow_software_fallback: true,
            capture_timeout_ms: 16,
            reconnect_backoff_ms: 50,
        }
    }
}

/// Why a monitor pipeline is currently paused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseReason {
    /// `DXGI_ERROR_ACCESS_LOST`: UAC secure desktop, Ctrl+Alt+Del, mode change.
    AccessLost,
    /// The monitor is no longer present in the topology.
    MonitorUnavailable,
    /// Neither DXGI duplication nor WGC could be opened (retrying).
    CaptureUnavailable,
    /// No hardware/cross-adapter/software encoder could be initialized.
    EncoderUnavailable,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CaptureState {
    Starting,
    Active,
    Paused(PauseReason),
    Stopped,
}

/// Asynchronous notifications for host integration (control-plane updates).
#[derive(Debug, Clone)]
pub enum PipelineEvent {
    TopologyChanged(DisplayTopology),
    CaptureState {
        monitor: MonitorId,
        state: CaptureState,
    },
    Restarted {
        monitor: MonitorId,
        stream_gen: u8,
        width: u32,
        height: u32,
        backend: CaptureBackendKind,
        encoder_kind: EncoderKind,
        encoder_name: String,
    },
}

/// Non-blocking datagram sink (implemented for `SessionDatagrams`).
pub trait DatagramSink: Send + Sync {
    fn max_datagram_size(&self) -> Option<usize>;
    fn send_datagram(&self, header: &DatagramHeader, payload: &[u8]) -> Result<(), HostError>;
}

impl DatagramSink for SessionDatagrams {
    fn max_datagram_size(&self) -> Option<usize> {
        SessionDatagrams::max_datagram_size(self)
    }

    fn send_datagram(&self, header: &DatagramHeader, payload: &[u8]) -> Result<(), HostError> {
        self.try_send_datagram(header, payload)?;
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, Default)]
pub struct LatencySummary {
    pub samples: usize,
    pub p50_ms: f32,
    pub p95_ms: f32,
    pub p99_ms: f32,
}

fn summarize(samples: &[f32]) -> LatencySummary {
    if samples.is_empty() {
        return LatencySummary::default();
    }
    let mut sorted = samples.to_vec();
    sorted.sort_by(|a, b| a.total_cmp(b));
    let percentile = |p: f32| -> f32 {
        let idx = ((p * sorted.len() as f32).ceil() as usize)
            .saturating_sub(1)
            .min(sorted.len() - 1);
        sorted[idx]
    };
    LatencySummary {
        samples: sorted.len(),
        p50_ms: percentile(0.50),
        p95_ms: percentile(0.95),
        p99_ms: percentile(0.99),
    }
}

/// Telemetry snapshot for one active monitor pipeline.
#[derive(Debug, Clone)]
pub struct PipelineStatsSnapshot {
    pub monitor: MonitorId,
    pub stream_gen: u8,
    pub state: CaptureState,
    pub backend: Option<CaptureBackendKind>,
    pub encoder_kind: Option<EncoderKind>,
    pub encoder_name: String,
    pub width: u32,
    pub height: u32,
    pub source_width: u32,
    pub source_height: u32,
    pub frames_captured: u64,
    pub frames_encoded: u64,
    pub idr_frames: u64,
    pub p_frames: u64,
    pub frames_skipped_static: u64,
    pub cursor_datagrams: u64,
    pub encode_ms: LatencySummary,
    pub capture_ms: LatencySummary,
    pub last_error: Option<String>,
}

/// Result of adding/removing a viewer subscription in [`SubscriptionTable`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LifecycleAction {
    StartPipeline,
    AddSubscriber,
    RemoveSubscriber,
    StopPipeline,
    None,
}

/// Pure subscription refcount table: the first subscriber starts a pipeline and
/// the last unsubscribe stops it.
pub struct SubscriptionTable<V> {
    monitors: HashMap<MonitorId, BTreeMap<ViewerId, V>>,
}

impl<V> Default for SubscriptionTable<V> {
    fn default() -> Self {
        Self::new()
    }
}

impl<V> SubscriptionTable<V> {
    #[must_use]
    pub fn new() -> Self {
        Self {
            monitors: HashMap::new(),
        }
    }

    pub fn add(&mut self, monitor: MonitorId, viewer: ViewerId, value: V) -> LifecycleAction {
        let map = self.monitors.entry(monitor).or_default();
        map.insert(viewer, value);
        if map.len() == 1 {
            LifecycleAction::StartPipeline
        } else {
            LifecycleAction::AddSubscriber
        }
    }

    pub fn remove(&mut self, monitor: MonitorId, viewer: &str) -> (LifecycleAction, Option<V>) {
        let Some(map) = self.monitors.get_mut(&monitor) else {
            return (LifecycleAction::None, None);
        };
        let Some(value) = map.remove(viewer) else {
            return (LifecycleAction::None, None);
        };
        if map.is_empty() {
            self.monitors.remove(&monitor);
            (LifecycleAction::StopPipeline, Some(value))
        } else {
            (LifecycleAction::RemoveSubscriber, Some(value))
        }
    }

    pub fn remove_monitor(&mut self, monitor: MonitorId) -> Vec<(ViewerId, V)> {
        self.monitors
            .remove(&monitor)
            .map(|map| map.into_iter().collect())
            .unwrap_or_default()
    }

    pub fn subscribers(&self, monitor: MonitorId) -> impl Iterator<Item = (&ViewerId, &V)> {
        self.monitors
            .get(&monitor)
            .into_iter()
            .flat_map(|map| map.iter())
    }

    #[must_use]
    pub fn subscriber_count(&self, monitor: MonitorId) -> usize {
        self.monitors.get(&monitor).map_or(0, BTreeMap::len)
    }

    #[must_use]
    pub fn is_active(&self, monitor: MonitorId) -> bool {
        self.subscriber_count(monitor) > 0
    }

    #[must_use]
    pub fn active_monitors(&self) -> Vec<MonitorId> {
        let mut monitors: Vec<MonitorId> = self.monitors.keys().copied().collect();
        monitors.sort();
        monitors
    }
}

#[derive(Clone)]
struct Subscriber {
    sink: Arc<dyn DatagramSink>,
}

struct ActivePipeline {
    shared: Arc<PipelineShared>,
    join: Option<JoinHandle<()>>,
    started_info: MonitorInfo,
    selection: StreamSelection,
}

struct ManagerState {
    table: SubscriptionTable<Subscriber>,
    pipelines: HashMap<MonitorId, ActivePipeline>,
    selections: HashMap<MonitorId, StreamSelection>,
    epochs: HashMap<MonitorId, u8>,
}

type EventListeners = Arc<Mutex<Vec<Arc<dyn Fn(PipelineEvent) + Send + Sync>>>>;

#[derive(Debug, Clone)]
struct RunningInfo {
    backend: CaptureBackendKind,
    encoder_kind: EncoderKind,
    encoder_name: String,
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
}

#[derive(Default)]
struct StatsAccum {
    frames_captured: u64,
    frames_encoded: u64,
    idr_frames: u64,
    p_frames: u64,
    frames_skipped_static: u64,
    cursor_datagrams: u64,
    capture_ms: Vec<f32>,
    encode_ms: Vec<f32>,
}

impl StatsAccum {
    fn push_bounded(values: &mut Vec<f32>, value: f32) {
        if values.len() >= MAX_LATENCY_SAMPLES {
            values.drain(0..MAX_LATENCY_SAMPLES / 4);
        }
        values.push(value);
    }
}

#[derive(Debug, Clone, Copy)]
enum Command {
    ForceKeyframe,
    SetBitrate(u32),
}

struct PipelineShared {
    monitor: MonitorId,
    stop: AtomicBool,
    epoch: AtomicU8,
    commands: Mutex<VecDeque<Command>>,
    sinks: Mutex<Vec<Arc<dyn DatagramSink>>>,
    mtu: AtomicUsize,
    stats: Mutex<StatsAccum>,
    state: Mutex<CaptureState>,
    running: Mutex<Option<RunningInfo>>,
    bitrate_kbps: AtomicU32,
    listeners: EventListeners,
    last_error: Mutex<Option<String>>,
}

fn next_epoch(current: u8) -> u8 {
    let next = current.wrapping_add(1);
    if next == 0 { 1 } else { next }
}

/// Idle-refresh gate: tracks when the last encoded content was produced and
/// reports when a periodic refresh IDR is due on a completely static desktop.
#[derive(Debug, Clone, Copy)]
struct IdleGate {
    interval: Duration,
    last_content_at: Option<Instant>,
}

impl IdleGate {
    fn new(interval_ms: u64) -> Self {
        Self {
            interval: Duration::from_millis(interval_ms),
            last_content_at: None,
        }
    }

    fn note_content(&mut self, now: Instant) {
        self.last_content_at = Some(now);
    }

    fn due(&self, now: Instant) -> bool {
        !self.interval.is_zero()
            && self
                .last_content_at
                .is_some_and(|last| now.saturating_duration_since(last) >= self.interval)
    }
}

impl PipelineShared {
    fn new(
        monitor: MonitorId,
        epoch: u8,
        initial_bitrate_kbps: u32,
        sinks: Vec<Arc<dyn DatagramSink>>,
        listeners: EventListeners,
    ) -> Self {
        let shared = Self {
            monitor,
            stop: AtomicBool::new(false),
            epoch: AtomicU8::new(epoch),
            commands: Mutex::new(VecDeque::new()),
            sinks: Mutex::new(Vec::new()),
            mtu: AtomicUsize::new(1150),
            stats: Mutex::new(StatsAccum::default()),
            state: Mutex::new(CaptureState::Starting),
            running: Mutex::new(None),
            bitrate_kbps: AtomicU32::new(initial_bitrate_kbps.clamp(200, 50_000)),
            listeners,
            last_error: Mutex::new(None),
        };
        shared.set_sinks(sinks);
        shared
    }

    fn stop(&self) {
        self.stop.store(true, Ordering::SeqCst);
    }

    fn bump_epoch(&self) -> u8 {
        let previous = self
            .epoch
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |cur| {
                Some(next_epoch(cur))
            })
            .unwrap_or(0);
        next_epoch(previous)
    }

    fn bitrate_kbps(&self) -> u32 {
        self.bitrate_kbps.load(Ordering::SeqCst)
    }

    fn set_bitrate(&self, kbps: u32) -> u32 {
        let kbps = kbps.clamp(200, 50_000);
        self.bitrate_kbps.store(kbps, Ordering::SeqCst);
        kbps
    }

    fn mtu_bytes(&self) -> usize {
        self.mtu.load(Ordering::SeqCst)
    }

    fn set_sinks(&self, sinks: Vec<Arc<dyn DatagramSink>>) {
        let min_mtu = sinks
            .iter()
            .filter_map(|s| s.max_datagram_size())
            .min()
            .map(|m| m.clamp(64, 1150))
            .unwrap_or(1150);
        self.mtu.store(min_mtu, Ordering::SeqCst);
        *self.sinks.lock().unwrap_or_else(|e| e.into_inner()) = sinks;
    }

    fn push_command(&self, command: Command) {
        self.commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push_back(command);
    }

    fn pop_command(&self) -> Option<Command> {
        self.commands
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .pop_front()
    }

    fn broadcast(&self, header: &DatagramHeader, payload: &[u8]) {
        let sinks = self
            .sinks
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for sink in sinks {
            if let Err(err) = sink.send_datagram(header, payload) {
                tracing::trace!(monitor = ?self.monitor, error = %err, "datagram send skipped");
            }
        }
    }

    fn emit(&self, event: PipelineEvent) {
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(event.clone());
        }
    }

    fn set_state(&self, new_state: CaptureState) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if *state == new_state {
            return;
        }
        *state = new_state.clone();
        drop(state);
        self.emit(PipelineEvent::CaptureState {
            monitor: self.monitor,
            state: new_state,
        });
    }

    fn state(&self) -> CaptureState {
        self.state.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn set_running(&self, info: RunningInfo) {
        *self.running.lock().unwrap_or_else(|e| e.into_inner()) = Some(info);
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
    }

    fn set_error(&self, message: impl Into<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(message.into());
    }

    fn record_captured(&self) {
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        stats.frames_captured = stats.frames_captured.saturating_add(1);
    }

    fn record_skipped_static(&self) {
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        stats.frames_skipped_static = stats.frames_skipped_static.saturating_add(1);
    }

    fn record_cursor_datagrams(&self, count: u64) {
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        stats.cursor_datagrams = stats.cursor_datagrams.saturating_add(count);
    }

    fn record_encoded(&self, keyframe: bool, capture_ms: f32, encode_ms: f32) {
        let mut stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        stats.frames_encoded = stats.frames_encoded.saturating_add(1);
        if keyframe {
            stats.idr_frames = stats.idr_frames.saturating_add(1);
        } else {
            stats.p_frames = stats.p_frames.saturating_add(1);
        }
        StatsAccum::push_bounded(&mut stats.capture_ms, capture_ms);
        StatsAccum::push_bounded(&mut stats.encode_ms, encode_ms);
    }

    fn snapshot(&self) -> PipelineStatsSnapshot {
        let stats = self.stats.lock().unwrap_or_else(|e| e.into_inner());
        let running = self.running.lock().unwrap_or_else(|e| e.into_inner()).clone();
        PipelineStatsSnapshot {
            monitor: self.monitor,
            stream_gen: self.epoch.load(Ordering::SeqCst),
            state: self.state(),
            backend: running.as_ref().map(|r| r.backend),
            encoder_kind: running.as_ref().map(|r| r.encoder_kind),
            encoder_name: running
                .as_ref()
                .map(|r| r.encoder_name.clone())
                .unwrap_or_default(),
            width: running.as_ref().map_or(0, |r| r.width),
            height: running.as_ref().map_or(0, |r| r.height),
            source_width: running.as_ref().map_or(0, |r| r.source_width),
            source_height: running.as_ref().map_or(0, |r| r.source_height),
            frames_captured: stats.frames_captured,
            frames_encoded: stats.frames_encoded,
            idr_frames: stats.idr_frames,
            p_frames: stats.p_frames,
            frames_skipped_static: stats.frames_skipped_static,
            cursor_datagrams: stats.cursor_datagrams,
            encode_ms: summarize(&stats.encode_ms),
            capture_ms: summarize(&stats.capture_ms),
            last_error: self
                .last_error
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone(),
        }
    }
}

struct ManagerInner {
    provider: Arc<WinMonitorProvider>,
    state: Mutex<ManagerState>,
    lifecycle: Mutex<()>,
    listeners: EventListeners,
    config: PipelineConfig,
}

fn collect_sinks(state: &ManagerState, monitor: MonitorId) -> Vec<Arc<dyn DatagramSink>> {
    state
        .table
        .subscribers(monitor)
        .map(|(_, sub)| sub.sink.clone())
        .collect()
}

fn stop_pipeline(pipeline: ActivePipeline) {
    pipeline.shared.stop();
    if let Some(join) = pipeline.join {
        let _ = join.join();
    }
}

fn sleep_interruptible(ctx: &PipelineShared, duration_ms: u64) {
    let mut remaining = Duration::from_millis(duration_ms);
    while !remaining.is_zero() && !ctx.stop.load(Ordering::SeqCst) {
        let slice = remaining.min(Duration::from_millis(5));
        thread::sleep(slice);
        remaining = remaining.saturating_sub(slice);
    }
}

/// Public facade for the lazy per-monitor pipeline manager.
pub struct PipelineManager {
    inner: Arc<ManagerInner>,
}

impl PipelineManager {
    /// Create a manager and subscribe it to topology updates from `provider`.
    pub fn new(
        provider: Arc<WinMonitorProvider>,
        config: PipelineConfig,
    ) -> Result<Self, HostError> {
        let inner = Arc::new(ManagerInner {
            provider: provider.clone(),
            state: Mutex::new(ManagerState {
                table: SubscriptionTable::new(),
                pipelines: HashMap::new(),
                selections: HashMap::new(),
                epochs: HashMap::new(),
            }),
            lifecycle: Mutex::new(()),
            listeners: Arc::new(Mutex::new(Vec::new())),
            config,
        });
        let weak = Arc::downgrade(&inner);
        provider.subscribe(Box::new(move |topology| {
            if let Some(inner) = weak.upgrade() {
                inner.handle_topology(&topology);
            }
        }))?;
        Ok(Self { inner })
    }

    /// Subscribe a viewer to a monitor; starts the capture/encode thread on the
    /// first subscriber. Subscribers on an existing pipeline get an immediate IDR.
    pub fn subscribe(
        &self,
        viewer: ViewerId,
        monitor: MonitorId,
        selection: StreamSelection,
        sink: Arc<dyn DatagramSink>,
    ) -> Result<(), HostError> {
        self.inner.subscribe_viewer(viewer, monitor, selection, sink)
    }

    /// Remove a viewer from a monitor. Stops and joins the pipeline thread when
    /// the last subscriber leaves.
    pub fn unsubscribe(&self, viewer: &str, monitor: MonitorId) -> bool {
        self.inner.unsubscribe_viewer(viewer, monitor)
    }

    /// Switch a viewer from one monitor to another (tears down the old pipeline
    /// if it was the last subscriber before starting the new one).
    pub fn switch_monitor(
        &self,
        viewer: &str,
        from: Option<MonitorId>,
        to: MonitorId,
        selection: StreamSelection,
        sink: Arc<dyn DatagramSink>,
    ) -> Result<(), HostError> {
        if let Some(from) = from {
            self.unsubscribe(viewer, from);
        }
        self.subscribe(viewer.to_string(), to, selection, sink)
    }

    /// Change the stream selection for a monitor (restarts its pipeline and bumps
    /// `stream_gen`).
    pub fn set_selection(
        &self,
        monitor: MonitorId,
        selection: StreamSelection,
    ) -> Result<(), HostError> {
        self.inner.set_selection(monitor, selection)
    }

    /// Request an immediate IDR on the next frame (PLI / new subscriber).
    pub fn force_keyframe(&self, monitor: MonitorId) -> bool {
        self.inner.force_keyframe(monitor)
    }

    /// Apply a `BitrateHint` target bitrate.
    pub fn set_bitrate_kbps(&self, monitor: MonitorId, kbps: u32) -> bool {
        self.inner.set_bitrate_kbps(monitor, kbps)
    }

    /// Telemetry snapshot for an active monitor pipeline.
    #[must_use]
    pub fn stats(&self, monitor: MonitorId) -> Option<PipelineStatsSnapshot> {
        self.inner.stats(monitor)
    }

    /// Current capture state of a monitor pipeline.
    #[must_use]
    pub fn state(&self, monitor: MonitorId) -> Option<CaptureState> {
        self.inner.state(monitor)
    }

    /// Active monitor ids (one lazy pipeline each).
    #[must_use]
    pub fn active_monitors(&self) -> Vec<MonitorId> {
        self.inner.active_monitors()
    }

    /// Register a listener for pipeline events. Listeners must be non-blocking
    /// and must not call back into the manager synchronously.
    pub fn subscribe_events(&self, listener: Arc<dyn Fn(PipelineEvent) + Send + Sync>) {
        self.inner
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(listener);
    }

    /// Build a wire `ControlMsg::DisplayTopology` from the provider's current view.
    pub fn control_topology(&self) -> Result<ControlMsg, HostError> {
        let topology = self.inner.provider.topology()?;
        Ok(crate::monitors::control_topology(&topology))
    }

    /// Stop all pipelines and join their threads (also called on drop).
    pub fn shutdown(&self) {
        self.inner.stop_all();
    }
}

impl Drop for ManagerInner {
    fn drop(&mut self) {
        self.stop_all();
    }
}

impl ManagerInner {
    fn emit(&self, event: PipelineEvent) {
        let listeners = self
            .listeners
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for listener in listeners {
            listener(event.clone());
        }
    }

    fn start_pipeline(
        &self,
        monitor: MonitorId,
        selection: StreamSelection,
        epoch: u8,
        binding: MonitorBinding,
        sinks: Vec<Arc<dyn DatagramSink>>,
    ) -> Result<ActivePipeline, HostError> {
        let shared = Arc::new(PipelineShared::new(
            monitor,
            epoch,
            self.config.default_bitrate_kbps,
            sinks,
            self.listeners.clone(),
        ));
        let ctx = shared.clone();
        let provider = self.provider.clone();
        let config = self.config.clone();
        let started_info = binding.monitor.clone();
        let join = thread::Builder::new()
            .name(format!("rustmote-pipe-{}", monitor.0))
            .spawn(move || {
                run_pipeline_thread(ctx, provider, monitor, binding, selection, config);
            })
            .map_err(|e| HostError::Pipeline(format!("failed to spawn pipeline thread: {e}")))?;
        Ok(ActivePipeline {
            shared,
            join: Some(join),
            started_info,
            selection,
        })
    }

    fn subscribe_viewer(
        &self,
        viewer: ViewerId,
        monitor: MonitorId,
        selection: StreamSelection,
        sink: Arc<dyn DatagramSink>,
    ) -> Result<(), HostError> {
        let _op = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let binding = self
            .provider
            .binding(monitor)
            .ok_or(HostError::MonitorNotFound(monitor))?;
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let action = state.table.add(
            monitor,
            viewer.clone(),
            Subscriber {
                sink: sink.clone(),
            },
        );
        let pipeline_exists = state.pipelines.contains_key(&monitor);
        match action {
            LifecycleAction::StartPipeline => {
                state.selections.insert(monitor, selection);
                let epoch = next_epoch(state.epochs.get(&monitor).copied().unwrap_or(0));
                state.epochs.insert(monitor, epoch);
                let sinks = collect_sinks(&state, monitor);
                match self.start_pipeline(monitor, selection, epoch, binding, sinks) {
                    Ok(pipeline) => {
                        state.pipelines.insert(monitor, pipeline);
                    }
                    Err(err) => {
                        state.table.remove(monitor, &viewer);
                        state.selections.remove(&monitor);
                        return Err(err);
                    }
                }
            }
            LifecycleAction::AddSubscriber => {
                if pipeline_exists {
                    let sinks = collect_sinks(&state, monitor);
                    if let Some(pipeline) = state.pipelines.get(&monitor) {
                        pipeline.shared.set_sinks(sinks);
                        pipeline.shared.push_command(Command::ForceKeyframe);
                    }
                } else {
                    // Defensive: subscribers existed without a live pipeline.
                    state.selections.insert(monitor, selection);
                    let epoch = next_epoch(state.epochs.get(&monitor).copied().unwrap_or(0));
                    state.epochs.insert(monitor, epoch);
                    let sinks = collect_sinks(&state, monitor);
                    match self.start_pipeline(monitor, selection, epoch, binding, sinks) {
                        Ok(pipeline) => {
                            state.pipelines.insert(monitor, pipeline);
                        }
                        Err(err) => {
                            state.table.remove(monitor, &viewer);
                            return Err(err);
                        }
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }

    fn unsubscribe_viewer(&self, viewer: &str, monitor: MonitorId) -> bool {
        let _op = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let (action, removed) = state.table.remove(monitor, viewer);
        if removed.is_none() {
            return false;
        }
        match action {
            LifecycleAction::StopPipeline => {
                state.selections.remove(&monitor);
                if let Some(pipeline) = state.pipelines.remove(&monitor) {
                    let epoch = pipeline.shared.epoch.load(Ordering::SeqCst);
                    state.epochs.insert(monitor, epoch);
                    drop(state);
                    stop_pipeline(pipeline);
                }
            }
            LifecycleAction::RemoveSubscriber => {
                if let Some(pipeline) = state.pipelines.get(&monitor) {
                    pipeline.shared.set_sinks(collect_sinks(&state, monitor));
                }
            }
            _ => {}
        }
        true
    }

    fn set_selection(
        &self,
        monitor: MonitorId,
        selection: StreamSelection,
    ) -> Result<(), HostError> {
        let _op = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(current) = state.pipelines.get(&monitor) else {
            state.selections.insert(monitor, selection);
            return Ok(());
        };
        if current.selection == selection {
            return Ok(());
        }
        let old = state.pipelines.remove(&monitor).unwrap_or_else(|| unreachable!());
        state
            .epochs
            .insert(monitor, old.shared.epoch.load(Ordering::SeqCst));
        state.selections.insert(monitor, selection);
        let binding = self
            .provider
            .binding(monitor)
            .ok_or(HostError::MonitorNotFound(monitor))?;
        drop(state);
        stop_pipeline(old);
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.table.is_active(monitor) {
            let epoch = next_epoch(state.epochs.get(&monitor).copied().unwrap_or(0));
            state.epochs.insert(monitor, epoch);
            let sinks = collect_sinks(&state, monitor);
            match self.start_pipeline(monitor, selection, epoch, binding, sinks) {
                Ok(pipeline) => {
                    state.pipelines.insert(monitor, pipeline);
                }
                Err(err) => {
                    self.emit(PipelineEvent::CaptureState {
                        monitor,
                        state: CaptureState::Paused(PauseReason::CaptureUnavailable),
                    });
                    return Err(err);
                }
            }
        }
        Ok(())
    }

    fn force_keyframe(&self, monitor: MonitorId) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pipeline) = state.pipelines.get(&monitor) else {
            return false;
        };
        pipeline.shared.push_command(Command::ForceKeyframe);
        true
    }

    fn set_bitrate_kbps(&self, monitor: MonitorId, kbps: u32) -> bool {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let Some(pipeline) = state.pipelines.get(&monitor) else {
            return false;
        };
        let kbps = pipeline.shared.set_bitrate(kbps);
        pipeline.shared.push_command(Command::SetBitrate(kbps));
        true
    }

    fn stats(&self, monitor: MonitorId) -> Option<PipelineStatsSnapshot> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pipelines.get(&monitor).map(|p| p.shared.snapshot())
    }

    fn state(&self, monitor: MonitorId) -> Option<CaptureState> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        state.pipelines.get(&monitor).map(|p| p.shared.state())
    }

    fn active_monitors(&self) -> Vec<MonitorId> {
        let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let mut monitors: Vec<MonitorId> = state.pipelines.keys().copied().collect();
        monitors.sort();
        monitors
    }

    fn handle_topology(&self, topology: &DisplayTopology) {
        let _op = self.lifecycle.lock().unwrap_or_else(|e| e.into_inner());
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        let active: Vec<MonitorId> = state.pipelines.keys().copied().collect();
        let mut to_stop = Vec::new();
        struct RestartPlan {
            monitor: MonitorId,
            selection: StreamSelection,
            epoch: u8,
            binding: MonitorBinding,
        }
        let mut restarts = Vec::new();
        for monitor in active {
            let Some(info) = topology.monitor(monitor) else {
                if let Some(pipeline) = state.pipelines.remove(&monitor) {
                    state
                        .epochs
                        .insert(monitor, pipeline.shared.epoch.load(Ordering::SeqCst));
                    to_stop.push(pipeline);
                }
                state.table.remove_monitor(monitor);
                state.selections.remove(&monitor);
                continue;
            };
            let changed = state
                .pipelines
                .get(&monitor)
                .is_some_and(|p| p.started_info != *info);
            if changed && let Some(old) = state.pipelines.remove(&monitor) {
                state
                    .epochs
                    .insert(monitor, old.shared.epoch.load(Ordering::SeqCst));
                to_stop.push(old);
                let selection = state.selections.get(&monitor).copied().unwrap_or_default();
                if state.table.is_active(monitor)
                    && let Some(binding) = self.provider.binding(monitor)
                {
                    let epoch = next_epoch(state.epochs.get(&monitor).copied().unwrap_or(0));
                    state.epochs.insert(monitor, epoch);
                    restarts.push(RestartPlan {
                        monitor,
                        selection,
                        epoch,
                        binding,
                    });
                }
            }
        }
        drop(state);
        for pipeline in to_stop {
            stop_pipeline(pipeline);
        }
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        for plan in restarts {
            if !state.table.is_active(plan.monitor) {
                continue;
            }
            let sinks = collect_sinks(&state, plan.monitor);
            match self.start_pipeline(
                plan.monitor,
                plan.selection,
                plan.epoch,
                plan.binding,
                sinks,
            ) {
                Ok(pipeline) => {
                    state.pipelines.insert(plan.monitor, pipeline);
                }
                Err(err) => {
                    tracing::warn!(monitor = ?plan.monitor, error = %err, "failed to restart pipeline");
                }
            }
        }
        drop(state);
        self.emit(PipelineEvent::TopologyChanged(topology.clone()));
    }

    fn stop_all(&self) {
        let mut state = match self.state.lock() {
            Ok(state) => state,
            Err(poisoned) => poisoned.into_inner(),
        };
        let pipelines: Vec<ActivePipeline> = state.pipelines.drain().map(|(_, p)| p).collect();
        drop(state);
        for pipeline in pipelines {
            stop_pipeline(pipeline);
        }
    }
}

// ---------------------------------------------------------------------------
// Pipeline thread
// ---------------------------------------------------------------------------

enum SessionOutcome {
    Stop,
    AccessLost,
    Reconfigure,
    Fatal(String),
}

struct InFlightMeta {
    slot: usize,
    frame_id: u32,
    capture_ts_us: u64,
    submit_instant: Instant,
    capture_ms: f32,
}

struct HwPath {
    encoder: MfH264Encoder,
    converter: Nv12Converter,
    bridge: Option<CrossAdapterBridge>,
    slots_in_use: Vec<bool>,
    in_flight: VecDeque<InFlightMeta>,
    assembler: AccessUnitAssembler,
    last_content_slot: Option<usize>,
}

struct SwPath {
    encoder: SwH264Encoder,
    reader: BgraReadback,
    assembler: AccessUnitAssembler,
    last_i420: Option<Vec<u8>>,
}

enum VideoPath {
    Hw(HwPath),
    Sw(SwPath),
}

impl VideoPath {
    fn kind(&self) -> EncoderKind {
        match self {
            Self::Hw(path) => path.encoder.kind(),
            Self::Sw(path) => path.encoder.kind(),
        }
    }

    fn name(&self) -> &str {
        match self {
            Self::Hw(path) => path.encoder.name(),
            Self::Sw(path) => path.encoder.name(),
        }
    }
}

fn build_video_path(
    source: &dyn FrameSource,
    settings: &EncoderSettings,
    config: &PipelineConfig,
) -> Result<VideoPath, HostError> {
    let (src_w, src_h) = source.dimensions();
    let luid = source.adapter_luid();
    let capture_gpu = GpuDevice {
        device: source.device().clone(),
        context: source.context().clone(),
        adapter_luid: luid,
    };

    // 1. Hardware MFT on the capture adapter (QSV on Intel, NVENC on NVIDIA).
    let local_attempt: Result<VideoPath, HostError> = (|| {
        let encoder = MfH264Encoder::new(capture_gpu.clone(), settings)?;
        let converter = Nv12Converter::new(
            capture_gpu.clone(),
            src_w,
            src_h,
            settings.width,
            settings.height,
            settings.fps,
            HW_POOL_SIZE,
            false,
        )?;
        Ok(VideoPath::Hw(HwPath {
            encoder,
            converter,
            bridge: None,
            slots_in_use: vec![false; HW_POOL_SIZE],
            in_flight: VecDeque::new(),
            assembler: AccessUnitAssembler::new(),
            last_content_slot: None,
        }))
    })();
    let local_err = match local_attempt {
        Ok(path) => return Ok(path),
        Err(err) => err,
    };
    tracing::warn!(
        luid = format!("{luid:#x}"),
        error = %local_err,
        "no hardware encoder usable on capture adapter"
    );

    // 2. Cross-adapter: GPU-side shared-texture copy to another adapter's HW MFT.
    if config.allow_cross_adapter {
        for adapter in list_adapters() {
            if adapter.is_software || adapter.luid == luid {
                continue;
            }
            let other_gpu = match GpuDevice::create_for_adapter(&adapter.adapter) {
                Ok(gpu) => gpu,
                Err(err) => {
                    tracing::debug!(adapter = %adapter.description, error = %err, "skip adapter");
                    continue;
                }
            };
            let encoder = match MfH264Encoder::new(other_gpu.clone(), settings) {
                Ok(encoder) => encoder,
                Err(err) => {
                    tracing::debug!(adapter = %adapter.description, error = %err, "no HW MFT on adapter");
                    continue;
                }
            };
            let converter = match Nv12Converter::new(
                capture_gpu.clone(),
                src_w,
                src_h,
                settings.width,
                settings.height,
                settings.fps,
                HW_POOL_SIZE,
                true,
            ) {
                Ok(converter) => converter,
                Err(err) => {
                    tracing::warn!(error = %err, "cross-adapter shared NV12 converter failed");
                    continue;
                }
            };
            let handles = converter.shared_handles();
            let bridge = match CrossAdapterBridge::new(
                other_gpu,
                &handles,
                settings.width,
                settings.height,
            ) {
                Ok(bridge) => bridge,
                Err(err) => {
                    tracing::warn!(error = %err, "cross-adapter bridge failed");
                    continue;
                }
            };
            tracing::info!(
                capture_luid = format!("{luid:#x}"),
                encoder_luid = format!("{:#x}", adapter.luid),
                encoder = %encoder.name(),
                "using cross-adapter GPU copy to hardware encoder"
            );
            return Ok(VideoPath::Hw(HwPath {
                encoder,
                converter,
                bridge: Some(bridge),
                slots_in_use: vec![false; HW_POOL_SIZE],
                in_flight: VecDeque::new(),
                assembler: AccessUnitAssembler::new(),
                last_content_slot: None,
            }));
        }
    }

    // 3. Software OpenH264 fallback.
    if !config.allow_software_fallback {
        return Err(local_err);
    }
    let encoder = SwH264Encoder::new(settings.clone())?;
    let reader = BgraReadback::new(&capture_gpu.device, src_w, src_h)?;
    tracing::warn!(error = %local_err, "falling back to OpenH264 software encoder");
    Ok(VideoPath::Sw(SwPath {
        encoder,
        reader,
        assembler: AccessUnitAssembler::new(),
        last_i420: None,
    }))
}

fn open_source(binding: &MonitorBinding) -> Result<Box<dyn FrameSource>, CaptureError> {
    match DxgiCapture::new(binding) {
        Ok(capture) => Ok(Box::new(capture)),
        Err(dxgi_err) => {
            tracing::debug!(?dxgi_err, "DXGI duplication unavailable, trying WGC fallback");
            match WgcCapture::new(binding) {
                Ok(capture) => Ok(Box::new(capture)),
                Err(wgc_err) => {
                    if matches!(dxgi_err, CaptureError::AccessLost)
                        || matches!(wgc_err, CaptureError::AccessLost)
                    {
                        Err(CaptureError::AccessLost)
                    } else {
                        Err(CaptureError::Unavailable(format!(
                            "DXGI: {dxgi_err}; WGC: {wgc_err}"
                        )))
                    }
                }
            }
        }
    }
}

fn run_pipeline_thread(
    ctx: Arc<PipelineShared>,
    provider: Arc<WinMonitorProvider>,
    monitor: MonitorId,
    initial_binding: MonitorBinding,
    selection: StreamSelection,
    config: PipelineConfig,
) {
    unsafe {
        timeBeginPeriod(1);
    }
    let com_result = unsafe { CoInitializeEx(None, COINIT_MULTITHREADED) };
    let com_initialized = com_result.is_ok();
    ctx.set_state(CaptureState::Starting);

    let mut binding = initial_binding;
    let mut backoff_ms = config.reconnect_backoff_ms.clamp(10, 500);
    let mut session_index = 0u32;

    while !ctx.stop.load(Ordering::SeqCst) {
        if let Some(updated) = provider.binding(monitor) {
            binding = updated;
        }
        let mut source = match open_source(&binding) {
            Ok(source) => source,
            Err(err) => {
                let reason = if matches!(err, CaptureError::AccessLost) {
                    PauseReason::AccessLost
                } else {
                    PauseReason::CaptureUnavailable
                };
                ctx.set_state(CaptureState::Paused(reason));
                ctx.set_error(format!("capture open: {err}"));
                tracing::warn!(monitor = ?monitor, error = %err, "capture open failed; retrying in {backoff_ms} ms");
                sleep_interruptible(&ctx, backoff_ms);
                backoff_ms = (backoff_ms * 2).min(500);
                continue;
            }
        };
        let (src_w, src_h) = source.dimensions();
        let (dst_w, dst_h) = selection.target_dims(src_w, src_h);
        let settings = EncoderSettings {
            width: dst_w,
            height: dst_h,
            fps: selection.fps(),
            bitrate_kbps: ctx.bitrate_kbps(),
            gop_frames: config.keyframe_interval_frames.max(1),
        };
        let mut path = match build_video_path(&*source, &settings, &config) {
            Ok(path) => path,
            Err(err) => {
                ctx.set_state(CaptureState::Paused(PauseReason::EncoderUnavailable));
                ctx.set_error(format!("encoder init: {err}"));
                tracing::warn!(monitor = ?monitor, error = %err, "encoder init failed; retrying in {backoff_ms} ms");
                sleep_interruptible(&ctx, backoff_ms);
                backoff_ms = (backoff_ms * 2).min(500);
                continue;
            }
        };
        if session_index > 0 {
            ctx.bump_epoch();
        }
        session_index += 1;
        let info = RunningInfo {
            backend: source.backend(),
            encoder_kind: path.kind(),
            encoder_name: path.name().to_string(),
            width: dst_w,
            height: dst_h,
            source_width: src_w,
            source_height: src_h,
        };
        ctx.set_running(info.clone());
        ctx.set_state(CaptureState::Active);
        let epoch = ctx.epoch.load(Ordering::SeqCst);
        tracing::info!(
            monitor = ?monitor,
            backend = %source.backend(),
            encoder = %info.encoder_name,
            encoder_kind = %info.encoder_kind,
            width = src_w,
            height = src_h,
            dst_width = dst_w,
            dst_height = dst_h,
            stream_gen = epoch,
            "pipeline session active"
        );
        ctx.emit(PipelineEvent::Restarted {
            monitor,
            stream_gen: epoch,
            width: src_w,
            height: src_h,
            backend: info.backend,
            encoder_kind: info.encoder_kind,
            encoder_name: info.encoder_name.clone(),
        });
        backoff_ms = config.reconnect_backoff_ms.clamp(10, 500);

        let bounds = binding.monitor.bounds_px;
        let outcome = match &mut path {
            VideoPath::Hw(hw) => run_hw_session(&ctx, &mut *source, hw, bounds, &config),
            VideoPath::Sw(sw) => run_sw_session(&ctx, &mut *source, sw, bounds, &settings, &config),
        };
        drop(path);
        drop(source);

        match outcome {
            SessionOutcome::Stop => break,
            SessionOutcome::AccessLost => {
                ctx.set_state(CaptureState::Paused(PauseReason::AccessLost));
                ctx.set_error("capture access lost (secure desktop / mode change)");
                // Keep the QUIC session alive; release and re-acquire with backoff.
                sleep_interruptible(&ctx, backoff_ms);
                backoff_ms = (backoff_ms * 2).min(500);
            }
            SessionOutcome::Reconfigure => {
                ctx.set_state(CaptureState::Starting);
            }
            SessionOutcome::Fatal(message) => {
                tracing::warn!(monitor = ?monitor, error = %message, "pipeline session failed; rebuilding");
                ctx.set_error(format!("session: {message}"));
                ctx.set_state(CaptureState::Paused(PauseReason::CaptureUnavailable));
                sleep_interruptible(&ctx, backoff_ms);
                backoff_ms = (backoff_ms * 2).min(500);
            }
        }
    }

    ctx.set_state(CaptureState::Stopped);
    if com_initialized {
        unsafe {
            CoUninitialize();
        }
    }
    unsafe {
        timeEndPeriod(1);
    }
}

fn next_frame_id(counter: &mut u32) -> u32 {
    *counter = counter.wrapping_add(1);
    if *counter == 0 {
        *counter = 1;
    }
    *counter
}

fn send_access_unit(
    ctx: &PipelineShared,
    packetizer: &mut VideoPacketizer,
    unit: &EncodedAccessUnit,
    frame_id: u32,
    capture_ts_us: u64,
) -> bool {
    let monitor_id = wire_monitor_id(ctx.monitor);
    let stream_gen = ctx.epoch.load(Ordering::SeqCst);
    packetizer.set_max_datagram_size(ctx.mtu_bytes());
    match packetizer.packetize_access_unit(
        &unit.data,
        monitor_id,
        stream_gen,
        frame_id,
        capture_ts_us,
    ) {
        Ok(packets) => {
            for packet in packets {
                ctx.broadcast(&packet.header, &packet.payload);
            }
            true
        }
        Err(err) => {
            tracing::warn!(monitor = ?ctx.monitor, error = %err, "failed to packetize access unit");
            false
        }
    }
}

fn handle_cursor(
    ctx: &PipelineShared,
    tracker: &mut CursorTracker,
    frame: &CapturedFrame,
) {
    let Some(pointer) = &frame.pointer else {
        return;
    };
    let epoch = ctx.epoch.load(Ordering::SeqCst);
    let events: Vec<CursorDatagram> = tracker.on_pointer_update(
        epoch,
        frame.capture_ts_us,
        pointer.shape.as_ref(),
        (pointer.position_x, pointer.position_y),
        pointer.visible,
    );
    if events.is_empty() {
        return;
    }
    let count = events.len() as u64;
    for event in events {
        ctx.broadcast(&event.header, &event.payload);
    }
    ctx.record_cursor_datagrams(count);
}

fn release_source(source: &mut dyn FrameSource) -> Result<(), CaptureError> {
    source.release()
}

/// Drain in-flight encoder outputs and forward assembled access units.
fn drain_hw_outputs(
    ctx: &PipelineShared,
    hw: &mut HwPath,
    packetizer: &mut VideoPacketizer,
    frames_since_idr: &mut u32,
    gop_frames: u32,
) -> Result<bool, HostError> {
    let units = hw.encoder.poll_events()?;
    let mut saw_keyframe_boundary = false;
    for unit in units {
        let Some(meta) = hw.in_flight.pop_front() else {
            tracing::warn!("hardware encoder output without in-flight metadata");
            continue;
        };
        if meta.slot < hw.slots_in_use.len() {
            hw.slots_in_use[meta.slot] = false;
        }
        let encode_ms = meta.submit_instant.elapsed().as_secs_f32() * 1000.0;
        if let Some(assembled) = hw.assembler.push(&unit.data) {
            let is_keyframe = assembled.is_keyframe;
            if is_keyframe {
                *frames_since_idr = 0;
            } else {
                *frames_since_idr = frames_since_idr.saturating_add(1);
            }
            ctx.record_encoded(is_keyframe, meta.capture_ms, encode_ms);
            send_access_unit(ctx, packetizer, &assembled, meta.frame_id, meta.capture_ts_us);
            if !is_keyframe && *frames_since_idr >= gop_frames.max(1) {
                saw_keyframe_boundary = true;
            }
        }
    }
    Ok(saw_keyframe_boundary)
}

fn submit_hw_existing(
    hw: &mut HwPath,
    slot: usize,
    frame_counter: &mut u32,
    in_flight_limit: usize,
) -> Result<bool, HostError> {
    if !hw.encoder.can_input() || hw.slots_in_use.get(slot).copied().unwrap_or(true) {
        return Ok(false);
    }
    if hw.in_flight.len() >= in_flight_limit {
        return Ok(false);
    }
    let capture_start = Instant::now();
    let input_texture: ID3D11Texture2D = if let Some(bridge) = &mut hw.bridge {
        bridge.copy_to_local(slot)?
    } else {
        hw.converter.output_texture(slot)?.clone()
    };
    hw.encoder.force_keyframe();
    let capture_ms = capture_start.elapsed().as_secs_f32() * 1000.0;
    let submit_instant = Instant::now();
    let frame_id = next_frame_id(frame_counter);
    let capture_ts_us = crate::monotonic_us();
    match hw.encoder.submit_texture(&input_texture, capture_ts_us as i64 * 10)? {
        true => {
            hw.slots_in_use[slot] = true;
            hw.in_flight.push_back(InFlightMeta {
                slot,
                frame_id,
                capture_ts_us,
                submit_instant,
                capture_ms,
            });
            Ok(true)
        }
        false => Ok(false),
    }
}

fn run_hw_session(
    ctx: &Arc<PipelineShared>,
    source: &mut dyn FrameSource,
    hw: &mut HwPath,
    bounds: RectPx,
    config: &PipelineConfig,
) -> SessionOutcome {
    let monitor_id = wire_monitor_id(ctx.monitor);
    let mut tracker = CursorTracker::new(monitor_id, bounds, ctx.epoch.load(Ordering::SeqCst));
    let mut packetizer = VideoPacketizer::new();
    let (source_w, source_h) = source.dimensions();
    let (src_even_w, src_even_h) = (source_w.max(2) & !1, source_h.max(2) & !1);
    let (dst_w, dst_h) = hw.converter.dst_dimensions();
    let source_rect = RECT {
        left: 0,
        top: 0,
        right: src_even_w as i32,
        bottom: src_even_h as i32,
    };
    let dest_rect = RECT {
        left: 0,
        top: 0,
        right: dst_w as i32,
        bottom: dst_h as i32,
    };
    let mut idle_gate = IdleGate::new(config.idle_refresh_interval_ms);
    let gop_frames = config.keyframe_interval_frames.max(1);
    let in_flight_limit = HW_POOL_SIZE;

    let mut frame_counter = 0u32;
    let mut forced_idr = true;
    let mut frames_since_idr = 0u32;
    let mut last_content_slot: Option<usize> = None;
    loop {
        if ctx.stop.load(Ordering::SeqCst) {
            return SessionOutcome::Stop;
        }

        while let Some(command) = ctx.pop_command() {
            match command {
                Command::ForceKeyframe => forced_idr = true,
                Command::SetBitrate(kbps) => {
                    if let Err(err) = hw.encoder.set_bitrate_kbps(kbps) {
                        tracing::warn!(error = %err, "set_bitrate failed");
                    }
                }
            }
        }

        match drain_hw_outputs(ctx, hw, &mut packetizer, &mut frames_since_idr, gop_frames) {
            Ok(boundary) => {
                if boundary {
                    forced_idr = true;
                }
            }
            Err(err) => {
                tracing::warn!(error = %err, "hardware encoder event failure");
                return SessionOutcome::Fatal(err.to_string());
            }
        }

        // Periodic IDR refresh / immediate PLI response without new desktop pixels.
        if hw.encoder.can_input()
            && let Some(slot) = last_content_slot
            && !hw.slots_in_use.get(slot).copied().unwrap_or(true)
        {
            let now = Instant::now();
            if forced_idr || idle_gate.due(now) {
                match submit_hw_existing(hw, slot, &mut frame_counter, in_flight_limit) {
                    Ok(true) => {
                        forced_idr = false;
                        idle_gate.note_content(Instant::now());
                    }
                    Ok(false) => {}
                    Err(err) => {
                        tracing::warn!(error = %err, "idle refresh submit failed");
                        return SessionOutcome::Fatal(err.to_string());
                    }
                }
            }
        }

        let free_slot = hw.slots_in_use.iter().position(|in_use| !in_use);
        if hw.encoder.can_input()
            && free_slot.is_some()
            && hw.in_flight.len() < in_flight_limit
        {
            let timeout = if hw.in_flight.is_empty() {
                config.capture_timeout_ms
            } else {
                0
            };
            match source.acquire(timeout) {
                Ok(Some(frame)) => {
                    let capture_start = Instant::now();
                    if (frame.width, frame.height) != (source_w, source_h) {
                        let _ = release_source(&mut *source);
                        return SessionOutcome::Reconfigure;
                    }
                    handle_cursor(ctx, &mut tracker, &frame);

                    let mut result: Result<(), SessionOutcome> = Ok(());
                    if frame.new_desktop {
                        ctx.record_captured();
                        let Some(slot) = hw.slots_in_use.iter().position(|in_use| !in_use) else {
                            let _ = release_source(&mut *source);
                            continue;
                        };
                        let blit = hw
                            .converter
                            .blit(&frame.texture, slot, source_rect, dest_rect);
                        if let Err(err) = blit {
                            tracing::warn!(error = %err, "NV12 conversion failed");
                            result = Err(SessionOutcome::Fatal(err.to_string()));
                        } else {
                            let input_texture: Result<ID3D11Texture2D, HostError> =
                                if let Some(bridge) = &mut hw.bridge {
                                    bridge.copy_to_local(slot)
                                } else {
                                    hw.converter
                                        .output_texture(slot)
                                        .map(ID3D11Texture2D::clone)
                                };
                            match input_texture {
                                Ok(input_texture) => {
                                    if forced_idr {
                                        hw.encoder.force_keyframe();
                                    }
                                    let capture_ms =
                                        capture_start.elapsed().as_secs_f32() * 1000.0;
                                    let submit_instant = Instant::now();
                                    let frame_id = next_frame_id(&mut frame_counter);
                                    let capture_ts_us = frame.capture_ts_us;
                                    match hw.encoder.submit_texture(
                                        &input_texture,
                                        capture_ts_us as i64 * 10,
                                    ) {
                                        Ok(true) => {
                                            hw.slots_in_use[slot] = true;
                                            hw.in_flight.push_back(InFlightMeta {
                                                slot,
                                                frame_id,
                                                capture_ts_us,
                                                submit_instant,
                                                capture_ms,
                                            });
                                            last_content_slot = Some(slot);
                                            hw.last_content_slot = Some(slot);
                                            idle_gate.note_content(Instant::now());
                                            forced_idr = false;
                                        }
                                        Ok(false) => {
                                            // MFT temporarily not accepting; drop this frame.
                                        }
                                        Err(err) => {
                                            tracing::warn!(error = %err, "encoder input failed");
                                            result = Err(SessionOutcome::Fatal(err.to_string()));
                                        }
                                    }
                                }
                                Err(err) => {
                                    tracing::warn!(error = %err, "GPU input texture unavailable");
                                    result = Err(SessionOutcome::Fatal(err.to_string()));
                                }
                            }
                        }
                    } else {
                        ctx.record_skipped_static();
                    }
                    if let Err(err) = release_source(&mut *source) {
                        return match err {
                            CaptureError::AccessLost => SessionOutcome::AccessLost,
                            CaptureError::ModeChanged { .. } => SessionOutcome::Reconfigure,
                            other => SessionOutcome::Fatal(other.to_string()),
                        };
                    }
                    if let Err(outcome) = result {
                        return outcome;
                    }
                }
                Ok(None) => {}
                Err(CaptureError::AccessLost) => return SessionOutcome::AccessLost,
                Err(CaptureError::ModeChanged { .. }) => return SessionOutcome::Reconfigure,
                Err(CaptureError::Timeout) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "capture acquire error");
                    return SessionOutcome::Fatal(err.to_string());
                }
            }
        } else {
            // Encoder is busy or all pool slots are in flight: give the MFT
            // worker thread a slice while polling events.
            thread::sleep(Duration::from_micros(200));
        }
    }
}

fn run_sw_session(
    ctx: &Arc<PipelineShared>,
    source: &mut dyn FrameSource,
    sw: &mut SwPath,
    bounds: RectPx,
    settings: &EncoderSettings,
    config: &PipelineConfig,
) -> SessionOutcome {
    let monitor_id = wire_monitor_id(ctx.monitor);
    let mut tracker = CursorTracker::new(monitor_id, bounds, ctx.epoch.load(Ordering::SeqCst));
    let mut packetizer = VideoPacketizer::new();
    let (source_w, source_h) = source.dimensions();
    let mut idle_gate = IdleGate::new(config.idle_refresh_interval_ms);
    let mut frame_counter = 0u32;
    let mut forced_idr = true;
    let mut frames_since_idr = 0u32;
    let gop_frames = config.keyframe_interval_frames.max(1);

    let encode_and_send = |ctx: &PipelineShared,
                               sw: &mut SwPath,
                               packetizer: &mut VideoPacketizer,
                               frame_counter: &mut u32,
                               capture_ms: f32,
                               capture_ts_us: u64,
                               forced: bool|
     -> Result<(), HostError> {
        let Some(i420) = sw.last_i420.as_deref() else {
            return Ok(());
        };
        if forced {
            sw.encoder.force_keyframe();
        }
        let encode_start = Instant::now();
        let unit = sw.encoder.encode_i420(i420)?;
        let encode_ms = encode_start.elapsed().as_secs_f32() * 1000.0;
        let Some(assembled) = sw.assembler.push(&unit.data) else {
            return Ok(());
        };
        let is_keyframe = assembled.is_keyframe;
        let frame_id = next_frame_id(frame_counter);
        ctx.record_encoded(is_keyframe, capture_ms, encode_ms);
        send_access_unit(ctx, packetizer, &assembled, frame_id, capture_ts_us);
        Ok(())
    };

    loop {
        if ctx.stop.load(Ordering::SeqCst) {
            return SessionOutcome::Stop;
        }
        while let Some(command) = ctx.pop_command() {
            match command {
                Command::ForceKeyframe => forced_idr = true,
                Command::SetBitrate(kbps) => {
                    if let Err(err) = sw.encoder.set_bitrate_kbps(kbps) {
                        tracing::warn!(error = %err, "software set_bitrate failed");
                    }
                }
            }
        }

        if sw.last_i420.is_some() && (forced_idr || idle_gate.due(Instant::now())) {
            match encode_and_send(
                ctx,
                sw,
                &mut packetizer,
                &mut frame_counter,
                0.0,
                crate::monotonic_us(),
                true,
            ) {
                Ok(()) => {
                    forced_idr = false;
                    idle_gate.note_content(Instant::now());
                    frames_since_idr = 0;
                }
                Err(err) => return SessionOutcome::Fatal(err.to_string()),
            }
        }

        match source.acquire(config.capture_timeout_ms) {
            Ok(Some(frame)) => {
                let capture_start = Instant::now();
                if (frame.width, frame.height) != (source_w, source_h) {
                    let _ = release_source(&mut *source);
                    return SessionOutcome::Reconfigure;
                }
                handle_cursor(ctx, &mut tracker, &frame);
                if frame.new_desktop {
                    ctx.record_captured();
                    let mut bgra = Vec::new();
                    if let Err(err) = sw.reader.read_bgra(
                        source.context(),
                        &frame.texture,
                        &mut bgra,
                    ) {
                        let _ = release_source(&mut *source);
                        return SessionOutcome::Fatal(err.to_string());
                    }
                    let pitch = frame.width as usize * 4;
                    let i420 = bgra_to_i420_scaled(
                        &bgra,
                        pitch,
                        frame.width,
                        frame.height,
                        settings.width,
                        settings.height,
                    );
                    sw.last_i420 = Some(i420);
                    let capture_ms = capture_start.elapsed().as_secs_f32() * 1000.0;
                    let force = forced_idr;
                    let capture_ts_us = frame.capture_ts_us;
                    let result = encode_and_send(
                        ctx,
                        sw,
                        &mut packetizer,
                        &mut frame_counter,
                        capture_ms,
                        capture_ts_us,
                        force,
                    );
                    if let Err(err) = release_source(&mut *source) {
                        return match err {
                            CaptureError::AccessLost => SessionOutcome::AccessLost,
                            CaptureError::ModeChanged { .. } => SessionOutcome::Reconfigure,
                            other => SessionOutcome::Fatal(other.to_string()),
                        };
                    }
                    match result {
                        Ok(()) => {
                            forced_idr = false;
                            idle_gate.note_content(Instant::now());
                            frames_since_idr = frames_since_idr.saturating_add(1);
                            if frames_since_idr >= gop_frames {
                                forced_idr = true;
                            }
                        }
                        Err(err) => return SessionOutcome::Fatal(err.to_string()),
                    }
                } else {
                    ctx.record_skipped_static();
                    if let Err(err) = release_source(&mut *source) {
                        return match err {
                            CaptureError::AccessLost => SessionOutcome::AccessLost,
                            CaptureError::ModeChanged { .. } => SessionOutcome::Reconfigure,
                            other => SessionOutcome::Fatal(other.to_string()),
                        };
                    }
                }
            }
            Ok(None) => {}
            Err(CaptureError::AccessLost) => return SessionOutcome::AccessLost,
            Err(CaptureError::ModeChanged { .. }) => return SessionOutcome::Reconfigure,
            Err(CaptureError::Timeout) => {}
            Err(err) => return SessionOutcome::Fatal(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lazy_lifecycle_refcounts_subscribers() {
        let mut table = SubscriptionTable::<u32>::new();
        let mon = MonitorId(0);
        assert_eq!(table.add(mon, "a".into(), 1), LifecycleAction::StartPipeline);
        assert_eq!(table.subscriber_count(mon), 1);
        assert_eq!(table.add(mon, "b".into(), 2), LifecycleAction::AddSubscriber);
        assert_eq!(table.subscriber_count(mon), 2);
        let (action, removed) = table.remove(mon, "a");
        assert_eq!(action, LifecycleAction::RemoveSubscriber);
        assert_eq!(removed, Some(1));
        assert_eq!(table.subscriber_count(mon), 1);
        let (action, _) = table.remove(mon, "missing");
        assert_eq!(action, LifecycleAction::None);
        let (action, removed) = table.remove(mon, "b");
        assert_eq!(action, LifecycleAction::StopPipeline);
        assert_eq!(removed, Some(2));
        assert!(table.active_monitors().is_empty());
        assert!(!table.is_active(mon));
    }

    #[test]
    fn switching_monitors_stops_old_and_starts_new() {
        let mut table = SubscriptionTable::<&str>::new();
        let a = MonitorId(0);
        let b = MonitorId(1);
        assert_eq!(table.add(a, "viewer".into(), "sink-a"), LifecycleAction::StartPipeline);
        // switch: unsubscribe first -> stop, then subscribe -> start
        let (action, _) = table.remove(a, "viewer");
        assert_eq!(action, LifecycleAction::StopPipeline);
        assert_eq!(table.add(b, "viewer".into(), "sink-b"), LifecycleAction::StartPipeline);
        assert_eq!(table.active_monitors(), vec![b]);
        let removed = table.remove_monitor(b);
        assert_eq!(removed.len(), 1);
        assert!(table.active_monitors().is_empty());
    }

    #[test]
    fn topology_snapshot_remove_drops_all_subscribers() {
        let mut table = SubscriptionTable::<u8>::new();
        let mon = MonitorId(3);
        table.add(mon, "a".into(), 1);
        table.add(mon, "b".into(), 2);
        let removed = table.remove_monitor(mon);
        assert_eq!(removed.len(), 2);
        assert_eq!(table.subscriber_count(mon), 0);
    }

    #[test]
    fn percentile_summary_matches_nearest_rank() {
        let samples: Vec<f32> = (1..=100).map(|v| v as f32).collect();
        let summary = summarize(&samples);
        assert_eq!(summary.samples, 100);
        assert_eq!(summary.p50_ms, 50.0);
        assert_eq!(summary.p95_ms, 95.0);
        assert_eq!(summary.p99_ms, 99.0);
        assert_eq!(summarize(&[]).samples, 0);
    }

    #[test]
    fn stream_selection_rounds_even_and_clamps_fps() {
        let selection = StreamSelection::new(1280, 720, 0);
        assert_eq!(selection.fps(), 60);
        assert_eq!(selection.target_dims(1920, 1080), (1280, 720));
        assert_eq!(selection.target_dims(1919, 1079), (1280, 718));
        let native = StreamSelection::new(0, 0, 500);
        assert_eq!(native.fps(), 120);
        assert_eq!(native.target_dims(1919, 1079), (1918, 1078));
        assert_eq!(scaled_even_dimensions(3840, 2160, 1920, 1080), (1920, 1080));
    }

    #[test]
    fn epoch_bumps_skip_zero() {
        assert_eq!(next_epoch(0), 1);
        assert_eq!(next_epoch(1), 2);
        assert_eq!(next_epoch(254), 255);
        assert_eq!(next_epoch(255), 1);
    }

    #[test]
    fn hw_pool_constants_are_bounded() {
        assert!(HW_POOL_SIZE >= 2 && HW_POOL_SIZE <= 4);
    }

    #[test]
    fn idle_gate_requires_content_and_elapsed_interval() {
        let start = Instant::now();
        let mut gate = IdleGate::new(50);
        assert!(!gate.due(start + Duration::from_secs(10)));
        gate.note_content(start);
        assert!(!gate.due(start + Duration::from_millis(49)));
        assert!(gate.due(start + Duration::from_millis(50)));
        let mut disabled = IdleGate::new(0);
        disabled.note_content(start);
        assert!(!disabled.due(start + Duration::from_secs(10)));
    }
}
