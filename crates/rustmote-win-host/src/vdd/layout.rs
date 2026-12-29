//! Virtual monitor placement (`QueryDisplayConfig` / `SetDisplayConfig`), pure
//! layout math, and per-device side/DPI preference persistence.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use rustmote_core::{DisplayPositionHint, RectPx};
use windows::Win32::Devices::Display::{
    DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE, DISPLAYCONFIG_PATH_INFO,
    QDC_ONLY_ACTIVE_PATHS, QueryDisplayConfig, SDC_APPLY, SDC_USE_SUPPLIED_DISPLAY_CONFIG,
    SetDisplayConfig,
};
use windows::Win32::Foundation::{ERROR_SUCCESS, POINTL};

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

/// Persisted per-peer side and DPI preference.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutPreference {
    pub side: VirtualDisplaySide,
    pub dpi_scale: f32,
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
        let snapshot = {
            let mut map = self.lock.lock().unwrap_or_else(|e| e.into_inner());
            map.insert(peer, pref);
            map.clone()
        };
        if let Some(parent) = self.path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        let _ = fs::write(&self.path, format_prefs(&snapshot));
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
        out.push(' ');
        out.push_str(&format!("{:.2}\n", pref.dpi_scale));
    }
    out
}

fn parse_prefs(text: &str) -> HashMap<[u8; 32], LayoutPreference> {
    let mut map = HashMap::new();
    for line in text.lines() {
        let mut parts = line.split_whitespace();
        let (Some(hex), Some(side), Some(dpi)) = (parts.next(), parts.next(), parts.next()) else {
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
        let (Some(side), Ok(dpi)) = (VirtualDisplaySide::parse(side), dpi.parse::<f32>()) else {
            continue;
        };
        if ok && dpi.is_finite() {
            map.insert(
                peer,
                LayoutPreference {
                    side,
                    dpi_scale: dpi.clamp(0.5, 4.0),
                },
            );
        }
    }
    map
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

    let mut primary_rect: Option<RectPx> = None;
    let mut virtual_path_idx: Option<usize> = None;
    let mut fallback_path_idx: Option<usize> = None;

    for (idx, path) in paths.iter().enumerate() {
        let source_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
        let Some(source_mode) = modes.get(source_idx) else {
            continue;
        };
        if source_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
            continue;
        }
        let source = unsafe { source_mode.Anonymous.sourceMode };
        if primary_rect.is_none() && source.position.x == 0 && source.position.y == 0 {
            primary_rect = Some(RectPx {
                x: 0,
                y: 0,
                width: source.width,
                height: source.height,
            });
        }
        let target_luid = ((path.targetInfo.adapterId.HighPart as u32 as u64) << 32)
            | u64::from(path.targetInfo.adapterId.LowPart);
        if target_luid == adapter_luid && path.targetInfo.id == target_id {
            virtual_path_idx = Some(idx);
        } else if target_luid == adapter_luid && fallback_path_idx.is_none() {
            fallback_path_idx = Some(idx);
        }
    }

    let primary = primary_rect
        .or_else(|| {
            paths.iter().find_map(|path| {
                let source_idx = unsafe { path.sourceInfo.Anonymous.modeInfoIdx } as usize;
                let source_mode = modes.get(source_idx)?;
                if source_mode.infoType != DISPLAYCONFIG_MODE_INFO_TYPE_SOURCE {
                    return None;
                }
                let source = unsafe { source_mode.Anonymous.sourceMode };
                Some(RectPx {
                    x: source.position.x,
                    y: source.position.y,
                    width: source.width,
                    height: source.height,
                })
            })
        })
        .ok_or_else(|| HostError::Pipeline("primary display mode unavailable".into()))?;

    let target_idx = virtual_path_idx
        .or(fallback_path_idx)
        .ok_or_else(|| HostError::Pipeline("virtual display path not active yet".into()))?;
    let target_source_idx = unsafe { paths[target_idx].sourceInfo.Anonymous.modeInfoIdx } as usize;
    let target_mode = modes.get(target_source_idx).ok_or_else(|| {
        HostError::Pipeline("virtual display source mode unavailable".into())
    })?;
    let target_source = unsafe { target_mode.Anonymous.sourceMode };
    let rect = layout_rect(
        primary,
        (target_source.width, target_source.height),
        side,
    );
    if let Some(mode) = modes.get_mut(target_source_idx) {
        mode.Anonymous.sourceMode.position = POINTL {
            x: rect.x,
            y: rect.y,
        };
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
    let mut path_count = 0u32;
    let mut mode_count = 0u32;
    let status = unsafe {
        QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            std::ptr::null_mut(),
            &mut mode_count,
            std::ptr::null_mut(),
            None,
        )
    };
    if status != ERROR_SUCCESS {
        return Err(HostError::Pipeline(format!(
            "QueryDisplayConfig size query failed: {status:?}"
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
    if status != ERROR_SUCCESS {
        return Err(HostError::Pipeline(format!(
            "QueryDisplayConfig failed: {status:?}"
        )));
    }
    paths.truncate(path_count as usize);
    modes.truncate(mode_count as usize);
    Ok((paths, modes))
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
    fn layout_store_roundtrips_per_peer_side_and_dpi() {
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
                dpi_scale: 1.5,
            },
        );
        store.set(
            peer_b,
            LayoutPreference {
                side: VirtualDisplaySide::Below,
                dpi_scale: 2.0,
            },
        );
        let reloaded = LayoutStore::new(&dir);
        assert_eq!(
            reloaded.get(&peer_a),
            Some(LayoutPreference {
                side: VirtualDisplaySide::Left,
                dpi_scale: 1.5
            })
        );
        assert_eq!(
            reloaded.get(&peer_b),
            Some(LayoutPreference {
                side: VirtualDisplaySide::Below,
                dpi_scale: 2.0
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
        let _ = fs::remove_dir_all(&dir);
    }
}
