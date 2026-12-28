//! Mixed-DPI multi-monitor coordinate mapping for pointer injection.
//!
//! Clients send `(monitor_id, u, v)` relative to one monitor's physical pixel
//! bounds. The host resolves the wire monitor against the current topology,
//! denormalizes to physical pixels (origins may be negative), then converts to
//! Win32 virtual-desktop `[0..65535]` space for
//! `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
//!
//! DPI scale is deliberately not applied here: under
//! `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` the topology `bounds_px` are
//! already physical pixels for each monitor, which is the space Win32 input
//! injection consumes.

use rustmote_core::{DisplayTopology, MonitorId, MonitorInfo};
use windows::Win32::UI::WindowsAndMessaging::{
    GetSystemMetrics, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN, SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN,
};

use crate::error::HostError;
use crate::monitors::wire_monitor_id;

/// Win32 virtual desktop rectangle in physical pixels
/// (`SM_XVIRTUALSCREEN`, `SM_YVIRTUALSCREEN`, `SM_CXVIRTUALSCREEN`, `SM_CYVIRTUALSCREEN`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VirtualDesktop {
    pub left: i32,
    pub top: i32,
    pub width: i32,
    pub height: i32,
}

impl VirtualDesktop {
    /// Query the live virtual desktop rectangle.
    pub fn current() -> Result<Self, HostError> {
        let (left, top, width, height) = unsafe {
            (
                GetSystemMetrics(SM_XVIRTUALSCREEN),
                GetSystemMetrics(SM_YVIRTUALSCREEN),
                GetSystemMetrics(SM_CXVIRTUALSCREEN),
                GetSystemMetrics(SM_CYVIRTUALSCREEN),
            )
        };
        if width <= 0 || height <= 0 {
            return Err(HostError::Input(format!(
                "virtual desktop has invalid size {width}x{height}"
            )));
        }
        Ok(Self {
            left,
            top,
            width,
            height,
        })
    }

    /// Convert virtual-desktop physical pixels to Win32 absolute `[0..65535]` units.
    ///
    /// Uses the inverse of Windows' `floor(normalized * span / 65536)` mapping
    /// with a half-pixel offset, avoiding `-1 px` floor bias and overflowing
    /// `i32` subtraction for far-away origins.
    #[must_use]
    pub fn to_absolute(&self, pixel_x: i32, pixel_y: i32) -> (i32, i32) {
        let axis = |pixel: i32, origin: i32, span: i32| -> i32 {
            if span <= 1 {
                return 0;
            }
            let normalized =
                ((f64::from(pixel) - f64::from(origin) + 0.5) * 65_536.0 / f64::from(span)).floor();
            normalized.clamp(0.0, 65_535.0) as i32
        };
        (
            axis(pixel_x, self.left, self.width),
            axis(pixel_y, self.top, self.height),
        )
    }

    /// Inverse of [`Self::to_absolute`] for verification and tests.
    #[cfg(test)]
    fn to_pixel(self, abs_x: i32, abs_y: i32) -> (i32, i32) {
        let axis = |absolute: i32, origin: i32, span: i32| -> i32 {
            if span <= 1 {
                return origin;
            }
            let offset = (i64::from(absolute.clamp(0, 65_535)) * i64::from(span)) / 65_536;
            origin.saturating_add(offset as i32)
        };
        (
            axis(abs_x, self.left, self.width),
            axis(abs_y, self.top, self.height),
        )
    }
}

/// Resolved physical pixel and Win32 absolute pointer target.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PointerTarget {
    pub monitor_id: MonitorId,
    pub pixel_x: i32,
    pub pixel_y: i32,
    pub abs_x: i32,
    pub abs_y: i32,
}

/// Resolve a wire monitor id (low byte of the stable `MonitorId`) in the topology.
#[must_use]
pub fn resolve_monitor(topology: &DisplayTopology, wire_id: u8) -> Option<&MonitorInfo> {
    topology
        .monitors
        .iter()
        .find(|monitor| wire_monitor_id(monitor.id) == wire_id)
}

/// Map normalized monitor `(u, v)` onto virtual-desktop physical pixels and
/// Win32 absolute coordinates. Non-finite or out-of-range inputs are clamped.
pub fn map_normalized_point(
    topology: &DisplayTopology,
    wire_id: u8,
    u: f32,
    v: f32,
    desktop: &VirtualDesktop,
) -> Result<PointerTarget, HostError> {
    let monitor = resolve_monitor(topology, wire_id).ok_or_else(|| {
        HostError::Input(format!(
            "monitor id {wire_id} is not in the current topology"
        ))
    })?;
    let (pixel_x, pixel_y) = monitor.bounds_px.denormalize(u, v).ok_or_else(|| {
        HostError::Input(format!(
            "monitor id {wire_id} has degenerate bounds {}x{}",
            monitor.bounds_px.width, monitor.bounds_px.height
        ))
    })?;
    let (abs_x, abs_y) = desktop.to_absolute(pixel_x, pixel_y);
    Ok(PointerTarget {
        monitor_id: monitor.id,
        pixel_x,
        pixel_y,
        abs_x,
        abs_y,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmote_core::RectPx;

    fn monitor(id: u32, x: i32, y: i32, width: u32, height: u32, dpi: f32) -> MonitorInfo {
        MonitorInfo {
            id: MonitorId(id),
            name: format!("monitor-{id}"),
            bounds_px: RectPx {
                x,
                y,
                width,
                height,
            },
            dpi_scale: dpi,
            refresh_mhz: 60_000,
            is_primary: id == 0,
            is_virtual: false,
        }
    }

    fn topology(monitors: Vec<MonitorInfo>) -> DisplayTopology {
        DisplayTopology {
            generation: 1,
            monitors,
        }
    }

    fn assert_point(
        topo: &DisplayTopology,
        desktop: &VirtualDesktop,
        wire_id: u8,
        u: f32,
        v: f32,
        expected_px: (i32, i32),
    ) {
        let target = map_normalized_point(topo, wire_id, u, v, desktop).unwrap();
        assert_eq!(
            (target.pixel_x, target.pixel_y),
            expected_px,
            "monitor {wire_id} ({u}, {v})"
        );
        assert!((0..=65_535).contains(&target.abs_x));
        assert!((0..=65_535).contains(&target.abs_y));
        let roundtrip = desktop.to_pixel(target.abs_x, target.abs_y);
        assert_eq!(
            roundtrip, expected_px,
            "roundtrip mismatch for monitor {wire_id} ({u}, {v})"
        );
    }

    #[test]
    fn single_1080p_topology_maps_corners_and_center() {
        let topo = topology(vec![monitor(0, 0, 0, 1920, 1080, 1.0)]);
        let desktop = VirtualDesktop {
            left: 0,
            top: 0,
            width: 1920,
            height: 1080,
        };
        assert_point(&topo, &desktop, 0, 0.0, 0.0, (0, 0));
        assert_point(&topo, &desktop, 0, 0.5, 0.5, (960, 540));
        assert_point(&topo, &desktop, 0, 1.0, 1.0, (1919, 1079));
    }

    #[test]
    fn dual_1080p_side_by_side_maps_second_monitor() {
        let topo = topology(vec![
            monitor(0, 0, 0, 1920, 1080, 1.0),
            monitor(1, 1920, 0, 1920, 1080, 1.0),
        ]);
        let desktop = VirtualDesktop {
            left: 0,
            top: 0,
            width: 3840,
            height: 1080,
        };
        assert_point(&topo, &desktop, 0, 1.0, 0.5, (1919, 540));
        assert_point(&topo, &desktop, 1, 0.0, 0.0, (1920, 0));
        assert_point(&topo, &desktop, 1, 0.5, 0.5, (2880, 540));
        assert_point(&topo, &desktop, 1, 1.0, 1.0, (3839, 1079));
    }

    #[test]
    fn negative_left_secondary_monitor_handles_negative_origin() {
        let topo = topology(vec![
            monitor(0, 0, 0, 2560, 1440, 1.5),
            monitor(1, -1920, -200, 1920, 1080, 1.0),
        ]);
        let desktop = VirtualDesktop {
            left: -1920,
            top: -200,
            width: 4480,
            height: 1640,
        };
        assert_point(&topo, &desktop, 1, 0.0, 0.0, (-1920, -200));
        assert_point(&topo, &desktop, 1, 0.5, 0.5, (-960, 340));
        assert_point(&topo, &desktop, 1, 1.0, 1.0, (-1, 879));
        assert_point(&topo, &desktop, 0, 0.0, 0.0, (0, 0));
        let (abs_x, abs_y) = desktop.to_absolute(-1920, -200);
        assert_eq!(desktop.to_pixel(abs_x, abs_y), (-1920, -200));
        let (abs_x, abs_y) = desktop.to_absolute(2559, 1439);
        assert_eq!(desktop.to_pixel(abs_x, abs_y), (2559, 1439));
    }

    #[test]
    fn mixed_4k_150_percent_and_1080p_100_percent_uses_physical_bounds() {
        let topo = topology(vec![
            monitor(0, 0, 0, 3840, 2160, 1.5),
            monitor(1, -1920, 0, 1920, 1080, 1.0),
            monitor(2, 3840, 540, 2400, 1080, 2.0),
        ]);
        let desktop = VirtualDesktop {
            left: -1920,
            top: 0,
            width: 8160,
            height: 2160,
        };
        assert_point(&topo, &desktop, 1, 1.0, 1.0, (-1, 1079));
        assert_point(&topo, &desktop, 0, 0.0, 0.0, (0, 0));
        assert_point(&topo, &desktop, 0, 0.5, 0.5, (1920, 1080));
        assert_point(&topo, &desktop, 0, 1.0, 1.0, (3839, 2159));
        assert_point(&topo, &desktop, 2, 0.5, 0.5, (5040, 1080));
        assert_point(&topo, &desktop, 2, 1.0, 1.0, (6239, 1619));
    }

    #[test]
    fn portrait_20_9_mobile_right_of_1440p_primary_handles_negative_y() {
        let topo = topology(vec![
            monitor(0, 0, 0, 2560, 1440, 1.25),
            monitor(1, 2560, -480, 1080, 2400, 2.0),
        ]);
        let desktop = VirtualDesktop {
            left: 0,
            top: -480,
            width: 3640,
            height: 2400,
        };
        assert_point(&topo, &desktop, 0, 0.0, 0.0, (0, 0));
        assert_point(&topo, &desktop, 0, 1.0, 1.0, (2559, 1439));
        assert_point(&topo, &desktop, 1, 0.0, 0.0, (2560, -480));
        assert_point(&topo, &desktop, 1, 0.5, 0.5, (3100, 720));
        assert_point(&topo, &desktop, 1, 1.0, 1.0, (3639, 1919));
        let (abs_x, abs_y) = desktop.to_absolute(0, -480);
        assert_eq!(desktop.to_pixel(abs_x, abs_y), (0, -480));
    }

    #[test]
    fn low_offsets_have_no_floor_bias_and_extreme_origins_do_not_overflow() {
        let desktop = VirtualDesktop {
            left: -100,
            top: -50,
            width: 1920,
            height: 1080,
        };
        for delta in 0..32 {
            let pixel = (-100 + delta, -50 + delta);
            let (abs_x, abs_y) = desktop.to_absolute(pixel.0, pixel.1);
            assert_eq!(desktop.to_pixel(abs_x, abs_y), pixel, "delta {delta}");
        }

        // Difference pixel - origin exceeds i32::MAX; f64 math must not overflow.
        let wide = VirtualDesktop {
            left: -1_500_000_000,
            top: -1_500_000_000,
            width: 1_000_000_000,
            height: 1_000_000_000,
        };
        let (abs_x, abs_y) = wide.to_absolute(900_000_000, 900_000_000);
        assert_eq!((abs_x, abs_y), (65_535, 65_535));
        let (abs_x, abs_y) = wide.to_absolute(-1_500_000_000, -1_500_000_000);
        assert_eq!((abs_x, abs_y), (0, 0));
        let (abs_x, abs_y) = wide.to_absolute(0, 0);
        assert!((0..=65_535).contains(&abs_x));
        assert!((0..=65_535).contains(&abs_y));
    }

    #[test]
    fn boundary_values_clamp_and_unknown_monitor_errors() {
        let topo = topology(vec![
            monitor(0, 0, 0, 2560, 1440, 1.5),
            monitor(1, -1920, 0, 1920, 1080, 1.0),
        ]);
        let desktop = VirtualDesktop {
            left: -1920,
            top: 0,
            width: 4480,
            height: 1440,
        };
        // u=-0.1 clamps to the left edge, u=1.0/v=1.0 lands on the last pixel.
        assert_point(&topo, &desktop, 1, -0.1, -0.1, (-1920, 0));
        assert_point(&topo, &desktop, 1, 1.0, 1.0, (-1, 1079));
        assert_point(&topo, &desktop, 0, 2.5, 3.0, (2559, 1439));
        // Non-finite values clamp to the monitor origin rather than panicking.
        assert_point(&topo, &desktop, 0, f32::NAN, f32::INFINITY, (0, 0));
        assert!(matches!(
            map_normalized_point(&topo, 9, 0.5, 0.5, &desktop),
            Err(HostError::Input(_))
        ));
        assert_eq!(resolve_monitor(&topo, 1).map(|m| m.id), Some(MonitorId(1)));
    }
}
