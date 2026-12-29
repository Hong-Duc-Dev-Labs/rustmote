//! Multi-monitor topology provider for Windows.
//!
//! Combines `EnumDisplayMonitors`/`GetMonitorInfoW` (bounds, primary flag,
//! `HMONITOR`), `GetDpiForMonitor` (per-monitor DPI under
//! `PER_MONITOR_AWARE_V2`), and `QueryDisplayConfig` (exact refresh rate,
//! friendly name, adapter LUID and indirect/virtual output detection).

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustmote_core::{CoreError, DisplayTopology, MonitorId, MonitorInfo, MonitorProvider, RectPx};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME, DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
    DISPLAYCONFIG_DEVICE_INFO_HEADER, DISPLAYCONFIG_MODE_INFO,
    DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL, DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED,
    DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SOURCE_DEVICE_NAME, DISPLAYCONFIG_TARGET_DEVICE_NAME,
    DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY, DisplayConfigGetDeviceInfo,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, LPARAM, LUID, RECT};
use windows::core::BOOL;
use windows::Win32::Graphics::Dxgi::{CreateDXGIFactory1, IDXGIFactory1};
use windows::Win32::Graphics::Gdi::{
    EnumDisplayMonitors, GetMonitorInfoW, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, GetDpiForMonitor, MDT_EFFECTIVE_DPI,
    SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::MONITORINFOF_PRIMARY;
use crate::error::HostError;

/// Default polling cadence for display topology changes (500 ms).
pub const DEFAULT_TOPOLOGY_POLL: Duration = Duration::from_millis(500);

/// Windows-specific metadata required to open a DXGI duplication on the exact
/// adapter/output that owns a monitor.
#[derive(Debug, Clone, PartialEq)]
pub struct MonitorBinding {
    pub monitor: MonitorInfo,
    pub device_name: String,
    /// `HMONITOR` value (opaque pointer) for WGC fallback.
    pub hmonitor: isize,
    /// Packed `LUID` (`HighPart << 32 | LowPart`) of the owning DXGI adapter.
    pub adapter_luid: u64,
    /// `DISPLAYCONFIG_PATH_TARGET_INFO.id` (distinguishes multiple virtual
    /// monitors exposed by SudoVDA on one adapter LUID).
    pub target_id: u32,
}

/// Pack a Win32 `LUID` into a stable `u64`.
#[must_use]
pub fn luid_to_u64(luid: LUID) -> u64 {
    ((u64::from(luid.HighPart as u32)) << 32) | u64::from(luid.LowPart)
}

/// Convert a NUL-terminated UTF-16 buffer into a trimmed `String`.
pub(crate) fn wide_to_string(wide: &[u16]) -> String {
    let len = wide.iter().position(|&c| c == 0).unwrap_or(wide.len());
    String::from_utf16_lossy(&wide[..len])
}

/// Stable `MonitorId` derived from the GDI device name (`\\.\DISPLAYn`) so the
/// id survives enumeration order changes. Non-standard names fall back to a
/// BLAKE3-derived id.
#[must_use]
pub fn stable_monitor_id(device_name: &str) -> MonitorId {
    const PREFIX: &str = r"\\.\DISPLAY";
    if let Some(rest) = device_name.strip_prefix(PREFIX)
        && let Ok(index) = rest.parse::<u32>()
        && index >= 1
    {
        return MonitorId(index - 1);
    }
    let hash = blake3::hash(device_name.as_bytes());
    let bytes = hash.as_bytes();
    let id = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    MonitorId(id)
}

/// Wire `monitor_id` byte used in datagrams and `ControlMsg::DisplayTopology`.
#[must_use]
pub fn wire_monitor_id(id: MonitorId) -> u8 {
    (id.0 & 0xff) as u8
}

/// True when a DXGI adapter description identifies a virtual / indirect display
/// adapter (SudoVDA, IddSampleDriver, Parsec VDD, spacedesk, etc.).
#[must_use]
pub fn is_virtual_adapter_description(description: &str) -> bool {
    let lower = description.to_ascii_lowercase();
    [
        "indirect display",
        "indirectdisplay",
        "sudo",
        "iddsample",
        "virtual display",
        "virtualdisplay",
        "parsec",
        "spacedesk",
        "mtt virtual",
        "roviod",
    ]
    .iter()
    .any(|needle| lower.contains(needle))
}

/// True when a DisplayConfig output technology denotes an indirect/virtual display.
#[must_use]
pub fn is_virtual_output_technology(technology: DISPLAYCONFIG_VIDEO_OUTPUT_TECHNOLOGY) -> bool {
    technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_VIRTUAL
        || technology == DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED
}

/// Sort monitors deterministically: primary first, then top-left origin, then
/// name and id.
pub fn sort_monitors(monitors: &mut [MonitorInfo]) {
    monitors.sort_by(|a, b| {
        b.is_primary
            .cmp(&a.is_primary)
            .then_with(|| a.bounds_px.x.cmp(&b.bounds_px.x))
            .then_with(|| a.bounds_px.y.cmp(&b.bounds_px.y))
            .then_with(|| a.name.cmp(&b.name))
            .then_with(|| a.id.cmp(&b.id))
    });
}

/// Convert a DisplayConfig refresh rational (Hz) into millihertz.
#[must_use]
pub fn compute_refresh_mhz(numerator: u32, denominator: u32) -> u32 {
    if numerator == 0 || denominator == 0 {
        return 60_000;
    }
    let mhz = (u64::from(numerator) * 1000) / u64::from(denominator);
    mhz.clamp(1_000, 1_000_000) as u32
}

/// Convert a DPI value to a scale factor relative to 96 DPI.
#[must_use]
pub fn dpi_to_scale(dpi: u32) -> f32 {
    if dpi == 0 {
        1.0
    } else {
        dpi as f32 / 96.0
    }
}

/// Convert a core topology into the wire `DisplayTopology` monitor list.
#[must_use]
pub fn proto_monitors(topology: &DisplayTopology) -> Vec<rustmote_proto::MonitorInfo> {
    topology
        .monitors
        .iter()
        .map(|m| rustmote_proto::MonitorInfo {
            monitor_id: wire_monitor_id(m.id),
            name: m.name.clone(),
            x: m.bounds_px.x,
            y: m.bounds_px.y,
            width: m.bounds_px.width,
            height: m.bounds_px.height,
            dpi_scale: m.dpi_scale,
            refresh_mhz: m.refresh_mhz,
            is_primary: m.is_primary,
            is_virtual: m.is_virtual,
        })
        .collect()
}

/// Build a `ControlMsg::DisplayTopology` from a core topology.
#[must_use]
pub fn control_topology(topology: &DisplayTopology) -> rustmote_proto::ControlMsg {
    let monitors = proto_monitors(topology);
    let active_monitor_id = topology
        .primary()
        .map(|m| wire_monitor_id(m.id))
        .unwrap_or(0);
    rustmote_proto::ControlMsg::DisplayTopology {
        monitors,
        active_monitor_id,
    }
}

struct DisplayConfigRow {
    device_name: String,
    friendly_name: String,
    refresh_mhz: u32,
    is_virtual: bool,
    adapter_luid: u64,
    target_id: u32,
}

fn query_display_config_rows() -> Vec<DisplayConfigRow> {
    let mut rows = Vec::new();
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let status =
        unsafe { GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count) };
    if status != ERROR_SUCCESS || path_count == 0 {
        return rows;
    }
    let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
    let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
    let status = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return rows;
    }
    paths.truncate(path_count as usize);
    for path in &paths {
        if !path.targetInfo.targetAvailable.as_bool() {
            continue;
        }
        let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
        source.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
            size: u32::try_from(std::mem::size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>()).unwrap_or(0),
            adapterId: path.sourceInfo.adapterId,
            id: path.sourceInfo.id,
        };
        let source_ok = unsafe {
            DisplayConfigGetDeviceInfo(
                &mut source.header as *mut DISPLAYCONFIG_DEVICE_INFO_HEADER,
            ) == 0
        };
        if !source_ok {
            continue;
        }
        let device_name = wide_to_string(&source.viewGdiDeviceName);
        if device_name.is_empty() {
            continue;
        }
        let mut target = DISPLAYCONFIG_TARGET_DEVICE_NAME::default();
        target.header = DISPLAYCONFIG_DEVICE_INFO_HEADER {
            r#type: DISPLAYCONFIG_DEVICE_INFO_GET_TARGET_NAME,
            size: u32::try_from(std::mem::size_of::<DISPLAYCONFIG_TARGET_DEVICE_NAME>()).unwrap_or(0),
            adapterId: path.targetInfo.adapterId,
            id: path.targetInfo.id,
        };
        let target_ok = unsafe {
            DisplayConfigGetDeviceInfo(
                &mut target.header as *mut DISPLAYCONFIG_DEVICE_INFO_HEADER,
            ) == 0
        };
        let friendly_name = if target_ok {
            wide_to_string(&target.monitorFriendlyDeviceName)
        } else {
            String::new()
        };
        let is_virtual = target_ok && is_virtual_output_technology(target.outputTechnology);
        rows.push(DisplayConfigRow {
            device_name,
            friendly_name,
            refresh_mhz: compute_refresh_mhz(
                path.targetInfo.refreshRate.Numerator,
                path.targetInfo.refreshRate.Denominator,
            ),
            is_virtual,
            adapter_luid: luid_to_u64(path.sourceInfo.adapterId),
            target_id: path.targetInfo.id,
        });
    }
    rows
}

fn dxgi_adapter_descriptions() -> HashMap<u64, String> {
    let mut map = HashMap::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return map;
    };
    let mut index = 0u32;
    loop {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        if let Ok(desc) = unsafe { adapter.GetDesc() } {
            map.insert(luid_to_u64(desc.AdapterLuid), wide_to_string(&desc.Description));
        }
        index += 1;
        if index > 64 {
            break;
        }
    }
    map
}

unsafe extern "system" fn enum_monitor_callback(
    hmonitor: HMONITOR,
    _hdc: HDC,
    _rect: *mut RECT,
    lparam: LPARAM,
) -> BOOL {
    // SAFETY: `lparam` is the `Vec<HMONITOR>` pointer supplied by `enumerate_monitors`.
    let monitors = unsafe { &mut *(lparam.0 as *mut Vec<HMONITOR>) };
    monitors.push(hmonitor);
    BOOL(1)
}

fn enumerate_monitors() -> Result<(Vec<MonitorInfo>, HashMap<MonitorId, MonitorBinding>), HostError> {
    let mut hmonitors: Vec<HMONITOR> = Vec::new();
    let ok = unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(enum_monitor_callback),
            LPARAM((&mut hmonitors as *mut Vec<HMONITOR>) as isize),
        )
    };
    if !ok.as_bool() {
        return Err(HostError::Capture("EnumDisplayMonitors failed".into()));
    }

    let config_rows = query_display_config_rows();
    let adapter_descriptions = dxgi_adapter_descriptions();

    let mut monitors = Vec::with_capacity(hmonitors.len());
    let mut bindings = HashMap::with_capacity(hmonitors.len());

    for hmonitor in hmonitors {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize =
            u32::try_from(std::mem::size_of::<MONITORINFOEXW>()).unwrap_or(0);
        let ok = unsafe {
            GetMonitorInfoW(hmonitor, &mut info.monitorInfo as *mut MONITORINFO)
        };
        if !ok.as_bool() {
            continue;
        }
        let device_name = wide_to_string(&info.szDevice);
        let rc = info.monitorInfo.rcMonitor;
        let bounds = RectPx {
            x: rc.left,
            y: rc.top,
            width: u32::try_from(rc.right.saturating_sub(rc.left)).unwrap_or(0),
            height: u32::try_from(rc.bottom.saturating_sub(rc.top)).unwrap_or(0),
        };
        if bounds.width == 0 || bounds.height == 0 {
            continue;
        }
        let mut dpi_x = 96u32;
        let mut dpi_y = 96u32;
        let dpi_ok = unsafe { GetDpiForMonitor(hmonitor, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) };
        let dpi_scale = if dpi_ok.is_ok() {
            dpi_to_scale(dpi_x)
        } else {
            1.0
        };
        let row = config_rows
            .iter()
            .find(|row| row.device_name.eq_ignore_ascii_case(&device_name));
        let id = stable_monitor_id(&device_name);
        let name = row
            .map(|r| r.friendly_name.clone())
            .filter(|name| !name.is_empty())
            .unwrap_or_else(|| device_name.clone());
        let refresh_mhz = row.map_or(60_000, |r| r.refresh_mhz);
        let adapter_luid = row.map_or(0, |r| r.adapter_luid);
        let target_id = row.map_or(0, |r| r.target_id);
        let is_virtual = row.is_some_and(|r| r.is_virtual)
            || adapter_descriptions
                .get(&adapter_luid)
                .is_some_and(|desc| is_virtual_adapter_description(desc));
        let monitor = MonitorInfo {
            id,
            name,
            bounds_px: bounds,
            dpi_scale,
            refresh_mhz,
            is_primary: (info.monitorInfo.dwFlags & MONITORINFOF_PRIMARY) != 0,
            is_virtual,
        };
        bindings.insert(
            id,
            MonitorBinding {
                monitor: monitor.clone(),
                device_name,
                hmonitor: hmonitor.0 as isize,
                adapter_luid,
                target_id,
            },
        );
        monitors.push(monitor);
    }
    sort_monitors(&mut monitors);
    Ok((monitors, bindings))
}

struct ProviderState {
    generation: u64,
    last: Option<Vec<MonitorInfo>>,
    bindings: HashMap<MonitorId, MonitorBinding>,
    listeners: Vec<Arc<dyn Fn(DisplayTopology) + Send + Sync>>,
}

struct ProviderInner {
    state: Mutex<ProviderState>,
}

fn refresh_inner(inner: &ProviderInner, notify: bool) -> Result<DisplayTopology, HostError> {
    let (monitors, bindings) = enumerate_monitors()?;
    let mut state = inner.state.lock().unwrap_or_else(|e| e.into_inner());
    let changed = state.last.as_ref().is_none_or(|last| last != &monitors);
    if changed {
        state.generation = state.generation.wrapping_add(1);
        if state.generation == 0 {
            state.generation = 1;
        }
        state.last = Some(monitors.clone());
    }
    state.bindings = bindings;
    let topology = DisplayTopology {
        generation: state.generation,
        monitors,
    };
    let listeners = if changed && notify {
        state.listeners.clone()
    } else {
        Vec::new()
    };
    drop(state);
    for listener in listeners {
        listener(topology.clone());
    }
    Ok(topology)
}

/// Windows multi-monitor provider with a background topology-change watcher.
pub struct WinMonitorProvider {
    inner: Arc<ProviderInner>,
    stop: Arc<AtomicBool>,
    watcher: Mutex<Option<JoinHandle<()>>>,
}

impl WinMonitorProvider {
    /// Initialize DPI awareness, enumerate monitors and start the hotplug watcher.
    pub fn new() -> Result<Self, HostError> {
        Self::with_poll_interval(DEFAULT_TOPOLOGY_POLL)
    }

    /// Same as [`Self::new`] with an explicit hotplug polling interval.
    pub fn with_poll_interval(poll: Duration) -> Result<Self, HostError> {
        // May already be set by the host process; ignore failure in that case.
        let _ = unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let inner = Arc::new(ProviderInner {
            state: Mutex::new(ProviderState {
                generation: 0,
                last: None,
                bindings: HashMap::new(),
                listeners: Vec::new(),
            }),
        });
        refresh_inner(&inner, false)?;

        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let weak = Arc::downgrade(&inner);
        let poll = poll.max(Duration::from_millis(50));
        let handle = thread::Builder::new()
            .name("rustmote-topology".into())
            .spawn(move || {
                while !stop_thread.load(Ordering::Relaxed) {
                    let mut remaining = poll;
                    while !remaining.is_zero() && !stop_thread.load(Ordering::Relaxed) {
                        let slice = remaining.min(Duration::from_millis(25));
                        thread::sleep(slice);
                        remaining = remaining.saturating_sub(slice);
                    }
                    if stop_thread.load(Ordering::Relaxed) {
                        break;
                    }
                    if let Some(inner) = weak.upgrade() {
                        let _ = refresh_inner(&inner, true);
                    } else {
                        break;
                    }
                }
            })
            .map_err(|e| HostError::Pipeline(format!("topology watcher spawn failed: {e}")))?;

        Ok(Self {
            inner,
            stop,
            watcher: Mutex::new(Some(handle)),
        })
    }

    /// Re-enumerate monitors immediately, updating the topology generation if
    /// anything changed, and return the current topology.
    pub fn refresh(&self) -> Result<DisplayTopology, HostError> {
        refresh_inner(&self.inner, true)
    }

    /// Return the current topology without notifying listeners.
    pub fn topology_now(&self) -> Result<DisplayTopology, HostError> {
        refresh_inner(&self.inner, false)
    }

    /// Look up the Windows-specific binding for a monitor id.
    #[must_use]
    pub fn binding(&self, id: MonitorId) -> Option<MonitorBinding> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .bindings
            .get(&id)
            .cloned()
    }
}

impl MonitorProvider for WinMonitorProvider {
    fn topology(&self) -> Result<DisplayTopology, CoreError> {
        self.topology_now().map_err(|e| CoreError::Backend(e.to_string()))
    }

    fn subscribe(
        &self,
        listener: Box<dyn Fn(DisplayTopology) + Send + Sync>,
    ) -> Result<(), CoreError> {
        self.inner
            .state
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .listeners
            .push(Arc::from(listener));
        Ok(())
    }
}

impl Drop for WinMonitorProvider {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self
            .watcher
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = handle.join();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mon(id: u32, x: i32, y: i32, primary: bool) -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(id),
            name: format!("mon-{id}"),
            bounds_px: RectPx {
                x,
                y,
                width: 1920,
                height: 1080,
            },
            dpi_scale: 1.0,
            refresh_mhz: 60_000,
            is_primary: primary,
            is_virtual: false,
        }
    }

    #[test]
    fn sorting_puts_primary_first_then_negative_origin_left_to_right() {
        let mut monitors = vec![
            mon(1, 1920, 0, false),
            mon(2, -1920, 0, false),
            mon(3, 0, 0, true),
        ];
        sort_monitors(&mut monitors);
        let ids: Vec<u32> = monitors.iter().map(|m| m.id.0).collect();
        assert_eq!(ids, vec![3, 2, 1]);
    }

    #[test]
    fn refresh_rate_rational_conversion() {
        assert_eq!(compute_refresh_mhz(60, 1), 60_000);
        assert_eq!(compute_refresh_mhz(60000, 1001), 59_940);
        assert_eq!(compute_refresh_mhz(144, 1), 144_000);
        assert_eq!(compute_refresh_mhz(0, 0), 60_000);
        assert_eq!(compute_refresh_mhz(1, 0), 60_000);
    }

    #[test]
    fn mixed_dpi_bounds_normalization_stays_in_bounds() {
        let mut topo = DisplayTopology {
            generation: 7,
            monitors: vec![
                MonitorInfo {
                    id: MonitorId(0),
                    name: "internal".into(),
                    bounds_px: RectPx {
                        x: 0,
                        y: 0,
                        width: 2880,
                        height: 1800,
                    },
                    dpi_scale: 1.5,
                    refresh_mhz: 60_000,
                    is_primary: true,
                    is_virtual: false,
                },
                MonitorInfo {
                    id: MonitorId(1),
                    name: "external".into(),
                    bounds_px: RectPx {
                        x: -1920,
                        y: 0,
                        width: 1920,
                        height: 1080,
                    },
                    dpi_scale: 1.0,
                    refresh_mhz: 59_940,
                    is_primary: false,
                    is_virtual: false,
                },
            ],
        };
        sort_monitors(&mut topo.monitors);
        assert_eq!(topo.monitors[0].id, MonitorId(0));
        let (u, v) = topo.normalize_point(MonitorId(1), -1920, 0).unwrap();
        assert!((u - 0.0).abs() < f32::EPSILON && (v - 0.0).abs() < f32::EPSILON);
        let (x, y) = topo.denormalize_point(MonitorId(1), 1.0, 1.0).unwrap();
        assert_eq!((x, y), (-1, 1079));
        let (found, u, v) = topo.locate_normalized(-1, 500).unwrap();
        assert_eq!(found, MonitorId(1));
        assert!((u - 1.0).abs() < f32::EPSILON);
        assert!(v > 0.0 && v < 1.0);
    }

    #[test]
    fn stable_ids_and_wire_ids_follow_display_number() {
        assert_eq!(stable_monitor_id(r"\\.\DISPLAY1"), MonitorId(0));
        assert_eq!(stable_monitor_id(r"\\.\DISPLAY2"), MonitorId(1));
        assert_eq!(wire_monitor_id(MonitorId(1)), 1);
        let custom = stable_monitor_id(r"\\.\CUSTOM");
        assert_ne!(wire_monitor_id(custom), u8::MAX.wrapping_add(1));
    }

    #[test]
    fn virtual_adapter_detection() {
        assert!(is_virtual_adapter_description("SudoVDA Virtual Display"));
        assert!(is_virtual_adapter_description("Parsec Virtual Display Adapter"));
        assert!(is_virtual_adapter_description("IddSampleDriver Device"));
        assert!(!is_virtual_adapter_description("Intel(R) UHD Graphics"));
        assert!(!is_virtual_adapter_description("NVIDIA GeForce RTX 2050"));
        assert!(is_virtual_output_technology(
            windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INDIRECT_WIRED
        ));
        assert!(!is_virtual_output_technology(
            windows::Win32::Devices::Display::DISPLAYCONFIG_OUTPUT_TECHNOLOGY_INTERNAL
        ));
    }

    #[test]
    fn proto_conversion_keeps_geometry_and_active_monitor() {
        let topo = DisplayTopology {
            generation: 1,
            monitors: vec![MonitorInfo {
                id: MonitorId(2),
                name: "Left".into(),
                bounds_px: RectPx {
                    x: -2560,
                    y: -200,
                    width: 2560,
                    height: 1440,
                },
                dpi_scale: 1.25,
                refresh_mhz: 165_000,
                is_primary: true,
                is_virtual: true,
            }],
        };
        let msg = control_topology(&topo);
        match msg {
            rustmote_proto::ControlMsg::DisplayTopology {
                monitors,
                active_monitor_id,
            } => {
                assert_eq!(active_monitor_id, 2);
                assert_eq!(monitors.len(), 1);
                assert_eq!(monitors[0].x, -2560);
                assert_eq!(monitors[0].y, -200);
                assert_eq!(monitors[0].dpi_scale, 1.25);
                assert!(monitors[0].is_virtual);
            }
            other => panic!("unexpected message: {other:?}"),
        }
    }
}
