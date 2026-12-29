//! Virtual monitor placement (`QueryDisplayConfig` / `SetDisplayConfig`), pure
//! layout math, and per-device side/DPI preference persistence.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rustmote_core::{DisplayPositionHint, RectPx};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
    GetDisplayConfigBufferSizes, QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig, SDC_APPLY,
    SDC_USE_SUPPLIED_DISPLAY_CONFIG, SDC_VALIDATE, SetDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, POINTL};

use crate::error::HostError;

pub const LAYOUT_PREFS_FILE: &str = "vdd-layout.txt";

/// Side of the primary display where the virtual monitor is placed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub enum VirtualDisplaySide {
    Left,
    #[default]
    Right,
    Above,
    Below,
}

impl VirtualDisplaySide {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Left => "Left",
            Self::Right => "Right",
            Self::Above => "Above",
            Self::Below => "Below",
        }
    }

    #[must_use]
    pub fn parse(text: &str) -> Option<Self> {
        match text.trim().to_ascii_lowercase().as_str() {
            "left" => Some(Self::Left),
            "right" => Some(Self::Right),
            "above" | "top" => Some(Self::Above),
            "below" | "bottom" => Some(Self::Below),
            _ => None,
        }
    }

    #[must_use]
    pub fn next(self) -> Self {
        match self {
            Self::Right => Self::Left,
            Self::Left => Self::Above,
            Self::Above => Self::Below,
            Self::Below => Self::Right,
        }
    }
}

/// Interpret the wire `PositionHint` (negative x = left, positive x = right,
/// negative y = above, positive y = below).
#[must_use]
pub fn side_from_hint(hint: DisplayPositionHint) -> VirtualDisplaySide {
    if hint.x < 0 {
        VirtualDisplaySide::Left
    } else if hint.x > 0 {
        VirtualDisplaySide::Right
    } else if hint.y < 0 {
        VirtualDisplaySide::Above
    } else if hint.y > 0 {
        VirtualDisplaySide::Below
    } else {
        VirtualDisplaySide::Right
    }
}

/// Place a virtual display of `virtual_size` adjacent to `primary`, centered
/// along the shared edge. Pure integer math (saturating on extreme sizes).
#[must_use]
pub fn layout_rect(primary: RectPx, virtual_size: (u32, u32), side: VirtualDisplaySide) -> RectPx {
    let vw = virtual_size.0 as i32;
    let vh = virtual_size.1 as i32;
    let pw = primary.width as i32;
    let ph = primary.height as i32;
    let (x, y) = match side {
        VirtualDisplaySide::Right => (
            primary.x.saturating_add(pw),
            primary.y.saturating_add((ph - vh) / 2),
        ),
        VirtualDisplaySide::Left => (
            primary.x.saturating_sub(vw),
            primary.y.saturating_add((ph - vh) / 2),
        ),
        VirtualDisplaySide::Above => (
            primary.x.saturating_add((pw - vw) / 2),
            primary.y.saturating_sub(vh),
        ),
        VirtualDisplaySide::Below => (
            primary.x.saturating_add((pw - vw) / 2),
            primary.y.saturating_add(ph),
        ),
    };
    RectPx {
        x,
        y,
        width: virtual_size.0,
        height: virtual_size.1,
    }
}

/// Persisted per-peer side preference.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LayoutPreference {
    pub side: VirtualDisplaySide,
}

/// Per-peer layout preferences stored as a tiny line-oriented text file.
pub struct LayoutStore {
    path: PathBuf,
    lock: Mutex<HashMap<[u8; 32], LayoutPreference>>,
}

impl LayoutStore {
    #[must_use]
    pub fn new(data_dir: &Path) -> Self {
        let path = data_dir.join(LAYOUT_PREFS_FILE);
        let map = fs::read_to_string(&path)
            .map(|text| parse_prefs(&text))
            .unwrap_or_default();
        Self {
            path,
            lock: Mutex::new(map),
        }
    }

    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    #[must_use]
    pub fn get(&self, peer: &[u8; 32]) -> Option<LayoutPreference> {
        self.lock
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .get(peer)
            .copied()
    }

    pub fn set(&self, peer: [u8; 32], pref: LayoutPreference) {
        let mut map = self.lock.lock().unwrap_or_else(|e| e.into_inner());
        map.insert(peer, pref);
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let tmp = self.path.with_extension("tmp");
        if fs::write(&tmp, format_prefs(&map)).is_ok() {
            let _ = fs::rename(&tmp, &self.path);
        } else {
            let _ = fs::remove_file(&tmp);
        }
    }

    /// Resolve the side for a request: explicit hint wins, then persisted pref,
    /// then the host default.
    pub fn resolve_side(
        &self,
        peer: &[u8; 32],
        hint: Option<DisplayPositionHint>,
        default_side: VirtualDisplaySide,
    ) -> VirtualDisplaySide {
        hint.map(side_from_hint)
            .or_else(|| self.get(peer).map(|pref| pref.side))
            .unwrap_or(default_side)
    }
}

fn format_prefs(map: &HashMap<[u8; 32], LayoutPreference>) -> String {
    let mut peers: Vec<_> = map.iter().collect();
    peers.sort_by_key(|(peer, _)| **peer);
    let mut out = String::new();
    for (peer, pref) in peers {
        for byte in peer {
            out.push_str(&format!("{byte:02x}"));
        }
        out.push(' ');
        out.push_str(pref.side.as_str());
        out.push('\n');
    }
    out
}

fn parse_prefs(text: &str) -> HashMap<[u8; 32], LayoutPreference> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hex), Some(side)) = (parts.next(), parts.next()) else {
            continue;
        };
        if hex.len() != 64 {
            continue;
        }
        let mut peer = [0u8; 32];
        let mut ok = true;
        for (i, byte) in peer.iter_mut().enumerate() {
            match u8::from_str_radix(&hex[i * 2..i * 2 + 2], 16) {
                Ok(value) => *byte = value,
                Err(_) => {
                    ok = false;
                    break;
                }
            }
        }
        let Some(side) = VirtualDisplaySide::parse(side) else {
            continue;
        };
        if ok {
            map.insert(peer, LayoutPreference { side });
        }
    }
    map
}

/// Geometry of one active DisplayConfig path, used for pure selection tests.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ActivePathGeometry {
    pub adapter_luid: u64,
    pub target_id: u32,
    pub position: (i32, i32),
    pub width: u32,
    pub height: u32,
}

impl ActivePathGeometry {
    #[must_use]
    pub fn rect(&self) -> RectPx {
        RectPx {
            x: self.position.0,
            y: self.position.1,
            width: self.width,
            height: self.height,
        }
    }
}

/// True when two physical rectangles share at least one pixel.
#[must_use]
pub fn rects_overlap(a: RectPx, b: RectPx) -> bool {
    let a_right = a.x.saturating_add(a.width as i32);
    let a_bottom = a.y.saturating_add(a.height as i32);
    let b_right = b.x.saturating_add(b.width as i32);
    let b_bottom = b.y.saturating_add(b.height as i32);
    a.x < b_right && b.x < a_right && a.y < b_bottom && b.y < a_bottom
}

/// Find the requested virtual path strictly by `(adapter_luid, target_id)`.
/// Never falls back to another monitor and refuses to move the primary source
/// at `(0, 0)`.
pub fn select_virtual_path_index(
    paths: &[ActivePathGeometry],
    adapter_luid: u64,
    target_id: u32,
) -> Result<usize, HostError> {
    let index = paths
        .iter()
        .position(|path| path.adapter_luid == adapter_luid && path.target_id == target_id)
        .ok_or_else(|| {
            HostError::Pipeline(format!(
                "virtual display path ({adapter_luid:#x}, target {target_id}) not active"
            ))
        })?;
    if paths[index].position == (0, 0) {
        return Err(HostError::Pipeline(
            "refusing to move the primary display at (0, 0)".into(),
        ));
    }
    Ok(index)
}

/// Compute a non-overlapping placement on `side` of `primary`, shifting along
/// the shared edge when another monitor already occupies the first slot.
#[must_use]
pub fn choose_non_overlapping_rect(
    primary: RectPx,
    virtual_size: (u32, u32),
    side: VirtualDisplaySide,
    occupied: &[RectPx],
) -> Option<RectPx> {
    let base = layout_rect(primary, virtual_size, side);
    let w = virtual_size.0 as i32;
    let h = virtual_size.1 as i32;
    let mut candidates = vec![base];
    for step in 1..=8 {
        let shift = step as i32;
        match side {
            VirtualDisplaySide::Right | VirtualDisplaySide::Left => {
                candidates.push(RectPx {
                    y: base.y.saturating_add(shift.saturating_mul(h)),
                    ..base
                });
                candidates.push(RectPx {
                    y: base.y.saturating_sub(shift.saturating_mul(h)),
                    ..base
                });
            }
            VirtualDisplaySide::Above | VirtualDisplaySide::Below => {
                candidates.push(RectPx {
                    x: base.x.saturating_add(shift.saturating_mul(w)),
                    ..base
                });
                candidates.push(RectPx {
                    x: base.x.saturating_sub(shift.saturating_mul(w)),
                    ..base
                });
            }
        }
    }
    candidates.into_iter().find(|candidate| {
        !rects_overlap(*candidate, primary)
            && !occupied
                .iter()
                .any(|rect| rects_overlap(*candidate, *rect))
    })
}

/// Reposition the virtual display identified by `(adapter_luid, target_id)` next
/// to the primary source using `QueryDisplayConfig`/`SetDisplayConfig`.
///
/// Returns the physical desktop rect applied. SetDisplayConfig failures are
/// reported so callers can log them without tearing down the stream.
pub fn position_virtual_display(
    adapter_luid: u64,
    target_id: u32,
    side: VirtualDisplaySide,
) -> Result<RectPx, HostError> {
    let (paths, mut modes) = query_active()?;
    if paths.is_empty() {
        return Err(HostError::Pipeline("no active display paths".into()));
    }

    let mut geometries = Vec::with_capacity(paths.len());
    for path in &paths {
        let source_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let source_mode = modes.get(source_idx).ok_or_else(|| {
            HostError::Pipeline("display source mode unavailable".into())
        })?;
        if source_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            return Err(HostError::Pipeline(
                "display path does not reference a source mode".into(),
            ));
        }
        let source = unsafe { source_mode.Anonymous.sourceMode };
        let luid = ((path.targetInfo.adapterId.HighPart as u32 as u64) << 32)
            | u64::from(path.targetInfo.adapterId.LowPart);
        geometries.push(ActivePathGeometry {
            adapter_luid: luid,
            target_id: path.targetInfo.id,
            position: (source.position.x, source.position.y),
            width: source.width,
            height: source.height,
        });
    }

    let target_idx = select_virtual_path_index(&geometries, adapter_luid, target_id)?;
    let primary = geometries
        .iter()
        .find(|path| path.position == (0, 0))
        .map(ActivePathGeometry::rect)
        .ok_or_else(|| HostError::Pipeline("primary display at (0, 0) not found".into()))?;
    let occupied: Vec<RectPx> = geometries
        .iter()
        .enumerate()
        .filter(|(idx, _)| *idx != target_idx)
        .map(|(_, path)| path.rect())
        .collect();
    let target = geometries[target_idx];
    let rect = choose_non_overlapping_rect(
        primary,
        (target.width, target.height),
        side,
        &occupied,
    )
    .ok_or_else(|| {
        HostError::Pipeline(format!(
            "no non-overlapping position for virtual display {}x{} on side {}",
            target.width,
            target.height,
            side.as_str()
        ))
    })?;
    let target_source_idx = unsafe { paths[target_idx].sourceInfo.Anonymous.modeInfoIdx } as usize;
    modes[target_source_idx].Anonymous.sourceMode.position = POINTL {
        x: rect.x,
        y: rect.y,
    };
    let validate = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(&modes),
            SDC_VALIDATE | SDC_USE_SUPPLIED_DISPLAY_CONFIG,
        )
    };
    if validate != 0 {
        return Err(HostError::Pipeline(format!(
            "SetDisplayConfig validation failed with status {validate}"
        )));
    }
    let result = unsafe {
        SetDisplayConfig(
            Some(&paths),
            Some(&modes),
            SDC_APPLY | SDC_USE_SUPPLIED_DISPLAY_CONFIG,
        )
    };
    if result != 0 {
        return Err(HostError::Pipeline(format!(
            "SetDisplayConfig failed with status {result}"
        )));
    }
    Ok(rect)
}

fn query_active() -> Result<(Vec<DISPLAYCONFIG_PATH_INFO>, Vec<DISPLAYCONFIG_MODE_INFO>), HostError> {
    for _attempt in 0..4 {
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        let status = unsafe {
            GetDisplayConfigBufferSizes(QDC_ONLY_ACTIVE_PATHS, &mut path_count, &mut mode_count)
        };
        if status != ERROR_SUCCESS {
            return Err(HostError::Pipeline(format!(
                "GetDisplayConfigBufferSizes failed: {status:?}"
            )));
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
        if status == ERROR_INSUFFICIENT_BUFFER {
            // Topology changed between size query and fill; retry with fresh sizes.
            continue;
        }
        if status != ERROR_SUCCESS {
            return Err(HostError::Pipeline(format!(
                "QueryDisplayConfig failed: {status:?}"
            )));
        }
        paths.truncate(path_count as usize);
        modes.truncate(mode_count as usize);
        return Ok((paths, modes));
    }
    Err(HostError::Pipeline(
        "QueryDisplayConfig buffer sizes changed repeatedly".into(),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(x: i32, y: i32, width: u32, height: u32) -> RectPx {
        RectPx {
            x,
            y,
            width,
            height,
        }
    }

    #[test]
    fn layout_places_virtual_monitor_on_all_four_sides() {
        let primary = rect(0, 0, 2560, 1440);
        let phone = (2400u32, 1080u32);
        assert_eq!(layout_rect(primary, phone, VirtualDisplaySide::Right), rect(2560, 180, 2400, 1080));
        assert_eq!(layout_rect(primary, phone, VirtualDisplaySide::Left), rect(-2400, 180, 2400, 1080));
        assert_eq!(layout_rect(primary, phone, VirtualDisplaySide::Above), rect(80, -1080, 2400, 1080));
        assert_eq!(layout_rect(primary, phone, VirtualDisplaySide::Below), rect(80, 1440, 2400, 1080));
    }

    #[test]
    fn layout_handles_negative_primary_origin_and_tablet() {
        let primary = rect(-1920, 0, 1920, 1080);
        let tablet = (2560u32, 1600u32);
        let placed = layout_rect(primary, tablet, VirtualDisplaySide::Right);
        assert_eq!(placed, rect(0, -260, 2560, 1600));
        let placed = layout_rect(primary, tablet, VirtualDisplaySide::Left);
        assert_eq!(placed, rect(-4480, -260, 2560, 1600));
    }

    #[test]
    fn position_hint_maps_negative_x_left_positive_x_right_and_y_vertical() {
        assert_eq!(side_from_hint(DisplayPositionHint { x: -1, y: 0 }), VirtualDisplaySide::Left);
        assert_eq!(side_from_hint(DisplayPositionHint { x: 1, y: 0 }), VirtualDisplaySide::Right);
        assert_eq!(side_from_hint(DisplayPositionHint { x: 0, y: -1 }), VirtualDisplaySide::Above);
        assert_eq!(side_from_hint(DisplayPositionHint { x: 0, y: 1 }), VirtualDisplaySide::Below);
        assert_eq!(VirtualDisplaySide::Right.next(), VirtualDisplaySide::Left);
        assert_eq!(VirtualDisplaySide::Below.next(), VirtualDisplaySide::Right);
    }

    #[test]
    fn layout_store_roundtrips_per_peer_side_and_tolerates_legacy_dpi_column() {
        let dir = std::env::temp_dir().join(format!("rustmote-vdd-layout-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let store = LayoutStore::new(&dir);
        let peer_a = [1u8; 32];
        let peer_b = [2u8; 32];
        assert_eq!(store.get(&peer_a), None);
        store.set(
            peer_a,
            LayoutPreference {
                side: VirtualDisplaySide::Left,
            },
        );
        store.set(
            peer_b,
            LayoutPreference {
                side: VirtualDisplaySide::Below,
            },
        );
        let reloaded = LayoutStore::new(&dir);
        assert_eq!(
            reloaded.get(&peer_a),
            Some(LayoutPreference {
                side: VirtualDisplaySide::Left,
            })
        );
        assert_eq!(
            reloaded.get(&peer_b),
            Some(LayoutPreference {
                side: VirtualDisplaySide::Below,
            })
        );
        // Legacy 3-column line (peer side dpi) still parses the side.
        let legacy = format!("{} Right 1.50\n", "ab".repeat(32));
        assert_eq!(
            parse_prefs(&legacy).get(&[0xAB; 32]).copied(),
            Some(LayoutPreference {
                side: VirtualDisplaySide::Right
            })
        );
        // Hint wins; otherwise persisted side; otherwise default.
        assert_eq!(
            reloaded.resolve_side(
                &peer_a,
                Some(DisplayPositionHint { x: 1, y: 0 }),
                VirtualDisplaySide::Right
            ),
            VirtualDisplaySide::Right
        );
        assert_eq!(
            reloaded.resolve_side(&peer_a, None, VirtualDisplaySide::Right),
            VirtualDisplaySide::Left
        );
        assert_eq!(
            reloaded.resolve_side(&[3u8; 32], None, VirtualDisplaySide::Above),
            VirtualDisplaySide::Above
        );
        assert!(!dir.join("vdd-layout.tmp").exists(), "atomic tmp cleaned up");
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn second_concurrent_virtual_display_matches_exact_target_id_and_rejects_primary() {
        let paths = [
            ActivePathGeometry {
                adapter_luid: 0x100,
                target_id: 7,
                position: (0, 0),
                width: 1920,
                height: 1080,
            },
            ActivePathGeometry {
                adapter_luid: 0xAAA,
                target_id: 1,
                position: (1920, 0),
                width: 2400,
                height: 1080,
            },
            ActivePathGeometry {
                adapter_luid: 0xAAA,
                target_id: 2,
                position: (1920, 1080),
                width: 2400,
                height: 1080,
            },
        ];
        assert_eq!(select_virtual_path_index(&paths, 0xAAA, 1).unwrap(), 1);
        assert_eq!(select_virtual_path_index(&paths, 0xAAA, 2).unwrap(), 2);
        assert!(
            select_virtual_path_index(&paths, 0xAAA, 3).is_err(),
            "must not fall back to another monitor on the same adapter"
        );
        // A luid/target that resolves to the source at (0,0) must never be moved.
        assert!(select_virtual_path_index(&paths, 0x100, 7).is_err());
    }

    #[test]
    fn overlap_guard_shifts_second_virtual_monitor_away_from_existing() {
        let primary = rect(0, 0, 1920, 1080);
        let first = rect(1920, 0, 1920, 1080);
        assert!(rects_overlap(first, rect(1920, 0, 1920, 1080)));
        let placed = choose_non_overlapping_rect(
            primary,
            (1920, 1080),
            VirtualDisplaySide::Right,
            &[primary, first],
        )
        .expect("second slot exists");
        assert_eq!(placed, rect(1920, 1080, 1920, 1080));
        assert!(!rects_overlap(placed, primary));
        assert!(!rects_overlap(placed, first));
    }

    #[test]
    fn query_active_uses_buffer_sizes_and_validates_source_modes() {
        let (paths, modes) = query_active().expect("active display config");
        assert!(!paths.is_empty(), "test host must have an active display");
        for path in &paths {
            let idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
            assert!(idx < modes.len(), "source mode index in range");
            assert_eq!(modes[idx].infoType, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE);
        }
    }
}
