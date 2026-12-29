use std::fmt;

/// Opaque stable identifier for a physical or virtual display output.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct MonitorId(pub u32);

/// Core contract error returned by UI-agnostic trait implementations.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CoreError {
    NotReady(&'static str),
    MonitorNotFound(MonitorId),
    InvalidFrame(&'static str),
    Disconnected,
    Backend(String),
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::NotReady(msg) => write!(f, "not ready: {msg}"),
            Self::MonitorNotFound(id) => write!(f, "monitor {} not found", id.0),
            Self::InvalidFrame(msg) => write!(f, "invalid frame: {msg}"),
            Self::Disconnected => write!(f, "disconnected"),
            Self::Backend(msg) => write!(f, "backend error: {msg}"),
        }
    }
}

impl std::error::Error for CoreError {}

/// Physical pixel rectangle in virtual desktop space (origins may be negative).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RectPx {
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
}

impl RectPx {
    #[must_use]
    pub const fn contains(&self, px_x: i32, px_y: i32) -> bool {
        let right = self.x.saturating_add(self.width as i32);
        let bottom = self.y.saturating_add(self.height as i32);
        px_x >= self.x && px_x < right && px_y >= self.y && px_y < bottom
    }

    /// Normalize a physical pixel coordinate on this monitor to `[0.0, 1.0]`.
    /// Returns `None` if the monitor has zero width or height.
    #[must_use]
    pub fn normalize(&self, px_x: i32, px_y: i32) -> Option<(f32, f32)> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let max_x = (self.width - 1).max(1) as f64;
        let max_y = (self.height - 1).max(1) as f64;
        let rel_x = (f64::from(px_x) - f64::from(self.x)).clamp(0.0, max_x);
        let rel_y = (f64::from(px_y) - f64::from(self.y)).clamp(0.0, max_y);
        Some(((rel_x / max_x) as f32, (rel_y / max_y) as f32))
    }

    /// Map normalized `[0.0, 1.0]` coordinates back to physical pixels within this monitor.
    /// Non-finite inputs are clamped to `0.0`.
    #[must_use]
    pub fn denormalize(&self, u: f32, v: f32) -> Option<(i32, i32)> {
        if self.width == 0 || self.height == 0 {
            return None;
        }
        let u = if u.is_finite() { u.clamp(0.0, 1.0) } else { 0.0 };
        let v = if v.is_finite() { v.clamp(0.0, 1.0) } else { 0.0 };
        let max_x = (self.width - 1) as f64;
        let max_y = (self.height - 1) as f64;
        let dx = (f64::from(u) * max_x).round() as i32;
        let dy = (f64::from(v) * max_y).round() as i32;
        Some((self.x.saturating_add(dx), self.y.saturating_add(dy)))
    }
}

/// Describes one physical or virtual display in the host topology.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorInfo {
    pub id: MonitorId,
    pub name: String,
    pub bounds_px: RectPx,
    pub dpi_scale: f32,
    pub refresh_mhz: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
}

/// Immutable snapshot of all monitors at a monotonic topology generation.
#[derive(Debug, Clone, PartialEq)]
pub struct DisplayTopology {
    pub generation: u64,
    pub monitors: Vec<MonitorInfo>,
}

impl DisplayTopology {
    #[must_use]
    pub fn monitor(&self, id: MonitorId) -> Option<&MonitorInfo> {
        self.monitors.iter().find(|m| m.id == id)
    }

    #[must_use]
    pub fn primary(&self) -> Option<&MonitorInfo> {
        self.monitors
            .iter()
            .find(|m| m.is_primary)
            .or_else(|| self.monitors.first())
    }

    /// Normalize a desktop physical pixel coordinate against a specific monitor.
    #[must_use]
    pub fn normalize_point(&self, id: MonitorId, px_x: i32, px_y: i32) -> Option<(f32, f32)> {
        self.monitor(id)?.bounds_px.normalize(px_x, px_y)
    }

    /// Denormalize `[0.0, 1.0]` coordinates for a specific monitor to physical desktop pixels.
    #[must_use]
    pub fn denormalize_point(&self, id: MonitorId, u: f32, v: f32) -> Option<(i32, i32)> {
        self.monitor(id)?.bounds_px.denormalize(u, v)
    }

    /// Locate which monitor contains a physical desktop coordinate and return its normalized `(u, v)`.
    #[must_use]
    pub fn locate_normalized(&self, px_x: i32, px_y: i32) -> Option<(MonitorId, f32, f32)> {
        let mon = self
            .monitors
            .iter()
            .find(|m| m.bounds_px.contains(px_x, px_y))?;
        let (u, v) = mon.bounds_px.normalize(px_x, px_y)?;
        Some((mon.id, u, v))
    }
}

/// Host-side provider for display topology enumeration and hotplug notifications.
pub trait MonitorProvider: Send + Sync {
    fn topology(&self) -> Result<DisplayTopology, CoreError>;

    /// Subscribe to topology changes (hotplug, DPI/mode changes, virtual display attach/detach).
    fn subscribe(
        &self,
        listener: Box<dyn Fn(DisplayTopology) + Send + Sync>,
    ) -> Result<(), CoreError>;
}

/// Clockwise rotation of the encoded video surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum FrameRotation {
    #[default]
    Deg0,
    Deg90,
    Deg180,
    Deg270,
}

/// Per-frame timing and topology metadata passed alongside the native handle.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FrameMeta {
    pub monitor_id: MonitorId,
    /// Monotonic epoch incremented on resize/rotation/monitor switch so stale frames are dropped.
    pub stream_gen: u8,
    pub capture_ts_us: u64,
    pub width: u32,
    pub height: u32,
    pub rotation: FrameRotation,
}

/// Platform-specific GPU synchronization payload attached to a shared texture.
pub trait SharedTextureSync: Send + Sync {
    fn as_any(&self) -> &dyn std::any::Any;
}

/// Cloneable, generation-tagged owner of a native shared texture handle.
///
/// The underlying OS handle is closed once the last clone is dropped, so a
/// decoder may replace its texture without racing a consumer that is still
/// importing the previous handle. `generation` disambiguates recycled handle
/// values after a close/reopen.
pub struct SharedTextureHandle {
    raw: usize,
    generation: u64,
    owner: std::sync::Arc<SharedTextureHandleOwner>,
    sync: Option<std::sync::Arc<dyn SharedTextureSync>>,
}

struct SharedTextureHandleOwner {
    raw: usize,
    close: Option<unsafe fn(usize)>,
}

impl SharedTextureHandle {
    /// Owned handle closed through `close` when the last clone drops.
    #[must_use]
    pub fn new(raw: usize, generation: u64, close: unsafe fn(usize)) -> Self {
        Self {
            raw,
            generation,
            owner: std::sync::Arc::new(SharedTextureHandleOwner {
                raw,
                close: Some(close),
            }),
            sync: None,
        }
    }

    /// Borrowed handle whose owner closes it (synthetic Gate A producer/tests).
    #[must_use]
    pub fn borrowed(raw: usize, generation: u64) -> Self {
        Self {
            raw,
            generation,
            owner: std::sync::Arc::new(SharedTextureHandleOwner { raw, close: None }),
            sync: None,
        }
    }

    /// Attach a per-frame synchronization payload while sharing handle ownership.
    #[must_use]
    pub fn with_sync(mut self, sync: std::sync::Arc<dyn SharedTextureSync>) -> Self {
        self.sync = Some(sync);
        self
    }

    #[must_use]
    pub fn raw(&self) -> usize {
        self.raw
    }

    #[must_use]
    pub fn generation(&self) -> u64 {
        self.generation
    }

    #[must_use]
    pub fn sync(&self) -> Option<&std::sync::Arc<dyn SharedTextureSync>> {
        self.sync.as_ref()
    }
}

impl Clone for SharedTextureHandle {
    fn clone(&self) -> Self {
        Self {
            raw: self.raw,
            generation: self.generation,
            owner: self.owner.clone(),
            sync: self.sync.clone(),
        }
    }
}

impl PartialEq for SharedTextureHandle {
    fn eq(&self, other: &Self) -> bool {
        self.raw == other.raw && self.generation == other.generation
    }
}

impl Eq for SharedTextureHandle {}

impl std::fmt::Debug for SharedTextureHandle {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SharedTextureHandle")
            .field("raw", &self.raw)
            .field("generation", &self.generation)
            .field("sync", &self.sync.is_some())
            .finish()
    }
}

impl Drop for SharedTextureHandleOwner {
    fn drop(&mut self) {
        if let Some(close) = self.close {
            // SAFETY: `close` is the platform destructor paired with `raw`.
            unsafe { close(self.raw) };
        }
    }
}

/// Platform-neutral handle to a decoded video frame (zero-copy GPU handle or software fallback).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NativeFrameHandle {
    /// Windows DXGI / D3D11 NT shared texture handle with RAII ownership + generation.
    D3d11SharedHandle(SharedTextureHandle),
    /// Android `AHardwareBuffer*` pointer (opaque `usize` across FFI).
    AndroidHardwareBuffer(usize),
    /// Android `Surface` / `SurfaceView` direct-decode presentation token (frame rendered by `MediaCodec`).
    AndroidSurfacePresent { surface_id: u64, presentation_ts_ns: i64 },
    /// Software/low-copy fallback NV12 buffer.
    Nv12Buffer {
        y_plane: Vec<u8>,
        uv_plane: Vec<u8>,
        y_stride: u32,
        uv_stride: u32,
    },
}

/// A decoded video frame handed to a `VideoSink` without blocking the decoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedFrame {
    pub meta: FrameMeta,
    pub handle: NativeFrameHandle,
}

/// Presentation target implemented by UI shells (`nsh-gpu`, Android `SurfaceView`, Win32 `wgpu`).
pub trait VideoSink: Send {
    fn submit_frame(&mut self, frame: DecodedFrame) -> Result<(), CoreError>;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

/// Platform-neutral keyboard modifier flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

impl Modifiers {
    #[must_use]
    pub const fn any_shortcut(self) -> bool {
        self.ctrl || self.alt || self.meta
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EditorAction {
    Enter,
    Tab,
    Done,
    Next,
    Search,
    Send,
}

/// Strictly UTF-8 IME event decoupled from Win32 `WM_IME_*`, EVKey `VK_BACK`+`WM_CHAR`,
/// and Android `InputConnection`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ImeEvent {
    Preedit { text: String, cursor: usize },
    Commit { text: String },
    DeleteBackward { count: u32 },
    EditorAction(EditorAction),
}

/// Unified input stream produced by any UI shell (`InputSource`).
#[derive(Debug, Clone, PartialEq)]
pub enum InputEvent {
    PointerMoveNormalized {
        monitor_id: MonitorId,
        u: f32,
        v: f32,
    },
    PointerButton {
        button: PointerButton,
        pressed: bool,
    },
    Scroll {
        dx: f32,
        dy: f32,
    },
    Touch {
        id: u32,
        phase: TouchPhase,
        monitor_id: MonitorId,
        u: f32,
        v: f32,
    },
    RawKey {
        scancode: u32,
        pressed: bool,
        modifiers: Modifiers,
    },
    Ime(ImeEvent),
}

/// Input emitter implemented by UI viewports (Win32/`nsh`, Android `NshView` or `SurfaceView`).
pub trait InputSource: Send {
    fn poll_event(&mut self) -> Option<InputEvent>;
}

/// Orientation of a virtual display's active pixel surface.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DisplayOrientation {
    #[default]
    Landscape,
    Portrait,
    LandscapeFlipped,
    PortraitFlipped,
}

impl DisplayOrientation {
    /// True when width and height are swapped relative to landscape.
    #[must_use]
    pub const fn is_portrait(self) -> bool {
        matches!(self, Self::Portrait | Self::PortraitFlipped)
    }
}

/// Requested placement relative to the primary display.
///
/// Mirrors the wire `PositionHint`: negative `x` places the display left,
/// positive `x` right, negative `y` above and positive `y` below.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DisplayPositionHint {
    pub x: i32,
    pub y: i32,
}

/// Normalized request to attach or resize a virtual display.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VirtualDisplaySpec {
    pub width: u32,
    pub height: u32,
    pub refresh_mhz: u32,
    pub dpi_scale: f32,
    pub orientation: DisplayOrientation,
    pub position_hint: Option<DisplayPositionHint>,
    /// Stable caller key (e.g. peer identity); backends derive the monitor GUID from it.
    pub display_key: u64,
}

impl VirtualDisplaySpec {
    pub const MIN_WIDTH: u32 = 640;
    pub const MAX_WIDTH: u32 = 3840;
    pub const MIN_HEIGHT: u32 = 480;
    pub const MAX_HEIGHT: u32 = 2160;
    pub const MAX_LONG_EDGE: u32 = 3840;
    pub const MAX_SHORT_EDGE: u32 = 2160;
    pub const MIN_REFRESH_MHZ: u32 = 30_000;
    pub const MAX_REFRESH_MHZ: u32 = 240_000;

    #[must_use]
    pub fn new(width: u32, height: u32, refresh_mhz: u32, dpi_scale: f32) -> Self {
        Self {
            width,
            height,
            refresh_mhz,
            dpi_scale,
            orientation: DisplayOrientation::Landscape,
            position_hint: None,
            display_key: 0,
        }
    }

    /// Clamp to even dimensions within the encoder-safe host bounds and a
    /// finite, reasonable DPI scale.
    #[must_use]
    pub fn clamped(mut self) -> Self {
        // Bound the long edge and short edge independently so portrait 20:9
        // requests (1080x2400) survive without being squashed to 16:9.
        if self.width >= self.height {
            self.width = even_in_range(self.width, Self::MIN_WIDTH, Self::MAX_LONG_EDGE);
            self.height = even_in_range(self.height, Self::MIN_HEIGHT, Self::MAX_SHORT_EDGE);
        } else {
            self.width = even_in_range(self.width, Self::MIN_HEIGHT, Self::MAX_SHORT_EDGE);
            self.height = even_in_range(self.height, Self::MIN_WIDTH, Self::MAX_LONG_EDGE);
        }
        if self.refresh_mhz == 0 {
            self.refresh_mhz = 60_000;
        }
        self.refresh_mhz = self
            .refresh_mhz
            .clamp(Self::MIN_REFRESH_MHZ, Self::MAX_REFRESH_MHZ);
        self.dpi_scale = if self.dpi_scale.is_finite() {
            self.dpi_scale.clamp(0.5, 4.0)
        } else {
            1.0
        };
        self
    }
}

fn even_in_range(value: u32, min: u32, max: u32) -> u32 {
    let clamped = value.clamp(min, max);
    (clamped & !1).max(min)
}

/// Availability of the host's optional virtual display driver.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DriverStatus {
    NotInstalled,
    Ready {
        version: String,
        watchdog_timeout_secs: u32,
    },
    Unavailable(String),
}

impl DriverStatus {
    #[must_use]
    pub const fn is_ready(&self) -> bool {
        matches!(self, Self::Ready { .. })
    }
}

/// Result of changing an existing virtual display's mode.
#[derive(Debug, Clone, PartialEq)]
pub enum ModeUpdateResult {
    /// New mode applied; the handle may carry a new `target_id` after re-attach.
    Applied(VirtualMonitorHandle),
    /// New mode failed, but the previous mode was restored; the monitor is
    /// still attached with the (possibly updated) handle.
    RolledBack {
        handle: VirtualMonitorHandle,
        error: String,
    },
}

/// Opaque handle to one attached virtual display.
#[derive(Debug, Clone, PartialEq)]
pub struct VirtualMonitorHandle {
    pub monitor_guid: [u8; 16],
    pub adapter_luid: u64,
    pub target_id: u32,
    pub spec: VirtualDisplaySpec,
}

/// Optional Indirect Display Driver backend (v1: SudoVDA).
pub trait VirtualDisplayBackend: Send + Sync {
    fn is_installed(&self) -> DriverStatus;

    fn attach_display(&self, spec: VirtualDisplaySpec) -> Result<VirtualMonitorHandle, CoreError>;

    fn update_mode(
        &self,
        handle: &VirtualMonitorHandle,
        spec: VirtualDisplaySpec,
    ) -> Result<ModeUpdateResult, CoreError>;

    /// Driver watchdog keepalive; must be sent at least once per 3 s.
    fn ping(&self, handle: &VirtualMonitorHandle) -> Result<(), CoreError>;

    fn detach_display(&self, handle: &VirtualMonitorHandle) -> Result<(), CoreError>;

    /// Remove stale displays recorded by a previous process at startup.
    fn sweep_stale(&self) -> Result<usize, CoreError> {
        Ok(0)
    }
}

/// Pure UTF-8 text buffer state machine modeling both IMM32/TSF preedit+commit
/// and hook-based Vietnamese IMEs (EVKey/UniKey `DeleteBackward` + `Commit`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImeCompositionState {
    committed: String,
    preedit: String,
    preedit_cursor: usize,
}

impl ImeCompositionState {
    #[must_use]
    pub fn committed(&self) -> &str {
        &self.committed
    }

    #[must_use]
    pub fn preedit(&self) -> &str {
        &self.preedit
    }

    #[must_use]
    pub fn preedit_cursor(&self) -> usize {
        self.preedit_cursor
    }

    /// Full visible text combining committed text and active preedit.
    #[must_use]
    pub fn visible_text(&self) -> String {
        let mut out = String::with_capacity(self.committed.len() + self.preedit.len());
        out.push_str(&self.committed);
        out.push_str(&self.preedit);
        out
    }

    pub fn apply(&mut self, event: &ImeEvent) {
        match event {
            ImeEvent::Preedit { text, cursor } => {
                self.preedit.clear();
                self.preedit.push_str(text);
                let char_len = self.preedit.chars().count();
                self.preedit_cursor = (*cursor).min(char_len);
            }
            ImeEvent::Commit { text } => {
                self.preedit.clear();
                self.preedit_cursor = 0;
                self.committed.push_str(text);
            }
            ImeEvent::DeleteBackward { count } => {
                let mut remaining = *count as usize;
                while remaining > 0 && self.preedit.pop().is_some() {
                    remaining -= 1;
                }
                self.preedit_cursor = self.preedit_cursor.min(self.preedit.chars().count());
                while remaining > 0 && self.committed.pop().is_some() {
                    remaining -= 1;
                }
            }
            ImeEvent::EditorAction(EditorAction::Enter) => {
                self.preedit.clear();
                self.preedit_cursor = 0;
                self.committed.push('\n');
            }
            ImeEvent::EditorAction(EditorAction::Tab) => {
                self.preedit.clear();
                self.preedit_cursor = 0;
                self.committed.push('\t');
            }
            ImeEvent::EditorAction(_) => {
                if !self.preedit.is_empty() {
                    self.committed.push_str(&self.preedit);
                    self.preedit.clear();
                    self.preedit_cursor = 0;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mixed_dpi_topology() -> DisplayTopology {
        DisplayTopology {
            generation: 1,
            monitors: vec![
                // Left monitor at negative X origin, 100% DPI (1920x1080)
                MonitorInfo {
                    id: MonitorId(1),
                    name: "DELL-100".to_string(),
                    bounds_px: RectPx {
                        x: -1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    dpi_scale: 1.0,
                    refresh_mhz: 60_000,
                    is_primary: false,
                    is_virtual: false,
                },
                // Primary laptop monitor at origin (0,0), 150% DPI (2560x1440)
                MonitorInfo {
                    id: MonitorId(2),
                    name: "LAPTOP-150".to_string(),
                    bounds_px: RectPx {
                        x: 0,
                        y: 0,
                        width: 2560,
                        height: 1440,
                    },
                    dpi_scale: 1.5,
                    refresh_mhz: 144_000,
                    is_primary: true,
                    is_virtual: false,
                },
                // Extended virtual mobile monitor on the right (2400x1080, 20:9)
                MonitorInfo {
                    id: MonitorId(3),
                    name: "SM-G977N-VDD".to_string(),
                    bounds_px: RectPx {
                        x: 2560,
                        y: 180,
                        width: 2400,
                        height: 1080,
                    },
                    dpi_scale: 2.0,
                    refresh_mhz: 60_000,
                    is_primary: false,
                    is_virtual: true,
                },
            ],
        }
    }

    #[test]
    fn mixed_dpi_and_negative_origin_roundtrip_within_1px() {
        let topo = mixed_dpi_topology();
        let samples = [
            (MonitorId(1), -1920, 0),
            (MonitorId(1), -960, 540),
            (MonitorId(1), -1, 1079),
            (MonitorId(2), 0, 0),
            (MonitorId(2), 1280, 720),
            (MonitorId(2), 2559, 1439),
            (MonitorId(3), 2560, 180),
            (MonitorId(3), 3760, 720),
            (MonitorId(3), 4959, 1259),
        ];

        for (id, x, y) in samples {
            let (found_id, u, v) = topo.locate_normalized(x, y).expect("point inside monitor");
            assert_eq!(found_id, id);
            assert!((0.0..=1.0).contains(&u));
            assert!((0.0..=1.0).contains(&v));

            let (rx, ry) = topo.denormalize_point(id, u, v).expect("denormalize");
            assert!((rx - x).abs() <= 1, "x drift > 1px: got {rx}, expected {x}");
            assert!((ry - y).abs() <= 1, "y drift > 1px: got {ry}, expected {y}");
        }
    }

    #[test]
    fn coordinate_clamps_out_of_bounds_and_non_finite() {
        let rect = RectPx {
            x: 100,
            y: -50,
            width: 1920,
            height: 1080,
        };
        assert_eq!(rect.denormalize(-0.5, 2.0), Some((100, 1029)));
        assert_eq!(rect.denormalize(f32::NAN, f32::INFINITY), Some((100, -50)));

        let degenerate = RectPx {
            x: 0,
            y: 0,
            width: 0,
            height: 1080,
        };
        assert_eq!(degenerate.normalize(0, 0), None);
        assert_eq!(degenerate.denormalize(0.5, 0.5), None);
    }

    #[test]
    fn ime_state_handles_evkey_telex_delete_backward_and_commit() {
        let mut state = ImeCompositionState::default();
        // Simulate EVKey typing "Tiếng Việt có dấu ă â đ ê ô ơ ư" via VK_BACK + WM_CHAR bursts:
        // "Tieng" -> EVKey replaces "eng" with "ếng" via DeleteBackward(3) + Commit("ếng")
        state.apply(&ImeEvent::Commit {
            text: "Tieng".to_string(),
        });
        state.apply(&ImeEvent::DeleteBackward { count: 3 });
        state.apply(&ImeEvent::Commit {
            text: "ếng ".to_string(),
        });
        // "Viet" -> DeleteBackward(3) + Commit("iệt ")
        state.apply(&ImeEvent::Commit {
            text: "Viet".to_string(),
        });
        state.apply(&ImeEvent::DeleteBackward { count: 3 });
        state.apply(&ImeEvent::Commit {
            text: "iệt ".to_string(),
        });
        // Remaining accented characters committed directly
        state.apply(&ImeEvent::Commit {
            text: "có dấu ă â đ ê ô ơ ư".to_string(),
        });

        assert_eq!(state.committed(), "Tiếng Việt có dấu ă â đ ê ô ơ ư");
        assert_eq!(state.preedit(), "");
    }

    #[test]
    fn ime_state_handles_imm32_preedit_and_multibyte_backspace() {
        let mut state = ImeCompositionState::default();
        state.apply(&ImeEvent::Preedit {
            text: "Tiế".to_string(),
            cursor: 99,
        });
        assert_eq!(state.preedit_cursor(), 3);
        assert_eq!(state.visible_text(), "Tiế");

        // Backspace removes whole UTF-8 scalar values, never corrupts bytes
        state.apply(&ImeEvent::DeleteBackward { count: 1 });
        assert_eq!(state.preedit(), "Ti");
        assert_eq!(state.preedit_cursor(), 2);

        state.apply(&ImeEvent::Commit {
            text: "Tiếng Việt".to_string(),
        });
        assert_eq!(state.committed(), "Tiếng Việt");
        assert_eq!(state.preedit(), "");

        // Delete beyond committed length is safe (no panic)
        state.apply(&ImeEvent::DeleteBackward { count: 100 });
        assert_eq!(state.committed(), "");
    }

    #[test]
    fn virtual_display_spec_clamps_odd_and_out_of_range_dimensions() {
        let clamp = |w, h, refresh, dpi| {
            let spec = VirtualDisplaySpec::new(w, h, refresh, dpi).clamped();
            (spec.width, spec.height, spec.refresh_mhz, spec.dpi_scale)
        };
        // 20:9 mobile and 19.5:9 mobile stay crisp and even.
        assert_eq!(clamp(2400, 1080, 60_000, 2.0), (2400, 1080, 60_000, 2.0));
        assert_eq!(clamp(2340, 1080, 90_000, 1.5), (2340, 1080, 90_000, 1.5));
        // 16:10 tablet and portrait phone: portrait keeps 20:9 without
        // squashing height to 2160 (long edge <= 3840, short edge <= 2160).
        assert_eq!(clamp(2560, 1600, 120_000, 2.0), (2560, 1600, 120_000, 2.0));
        assert_eq!(clamp(1080, 2400, 60_000, 2.0), (1080, 2400, 60_000, 2.0));
        assert_eq!(clamp(2400, 1080, 60_000, 2.0), (2400, 1080, 60_000, 2.0));
        // Odd pixels round down to even; tiny/big clamp to host bounds.
        assert_eq!(clamp(1919, 1079, 60_000, 1.0), (1918, 1078, 60_000, 1.0));
        assert_eq!(clamp(100, 100, 10, f32::NAN), (640, 480, 30_000, 1.0));
        assert_eq!(clamp(5000, 4000, 999_999, 99.0), (3840, 2160, 240_000, 4.0));
    }

    #[test]
    fn shared_texture_handle_closes_once_after_last_clone() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        static CLOSED: AtomicUsize = AtomicUsize::new(0);
        unsafe fn close_counter(_raw: usize) {
            CLOSED.fetch_add(1, Ordering::SeqCst);
        }

        CLOSED.store(7, Ordering::SeqCst);
        let handle = SharedTextureHandle::new(0x55, 3, close_counter);
        let clone = handle.clone();
        assert_eq!(handle.raw(), 0x55);
        assert_eq!(clone.generation(), 3);
        assert_eq!(handle, clone);
        drop(handle);
        assert_eq!(CLOSED.load(Ordering::SeqCst), 7, "owner still alive");
        drop(clone);
        assert_eq!(CLOSED.load(Ordering::SeqCst), 8, "last clone closes handle");

        // Borrowed handles never release someone else's OS handle.
        let borrowed = SharedTextureHandle::borrowed(0x99, 1);
        drop(borrowed);
        assert_eq!(CLOSED.load(Ordering::SeqCst), 8);
    }
}
