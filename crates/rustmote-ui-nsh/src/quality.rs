//! Viewer stream-quality presets.
//!
//! Presets map onto the existing [`ControlMsg::SelectMonitor`] (resolution cap
//! + target FPS) and [`ControlMsg::BitrateHint`] control messages, so v1 hosts
//! stay wire-compatible and no protocol version bump is needed.

use rustmote_proto::ControlMsg;

const MAX_DIMENSION: u32 = 16_384;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum StreamQuality {
    /// Native monitor resolution, 60 fps, 8 Mbps (the v1.1 default).
    #[default]
    Full,
    /// Long edge capped at 1920, 30 fps, 4 Mbps.
    Balanced,
    /// Long edge capped at 1280, 15 fps, 1.5 Mbps.
    Saver,
}

/// Resolved stream caps for one preset and one monitor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct QualitySelection {
    pub max_width: u16,
    pub max_height: u16,
    pub target_fps: u16,
    pub target_kbps: u32,
}

impl StreamQuality {
    #[must_use]
    pub const fn label(self) -> &'static str {
        match self {
            Self::Full => "Full",
            Self::Balanced => "Balanced",
            Self::Saver => "Data saver",
        }
    }

    #[must_use]
    pub const fn detail(self) -> &'static str {
        match self {
            Self::Full => "Native · 60 fps · 8 Mbps",
            Self::Balanced => "≤1920 · 30 fps · 4 Mbps",
            Self::Saver => "≤1280 · 15 fps · 1.5 Mbps",
        }
    }

    #[must_use]
    pub const fn long_edge_cap(self) -> Option<u32> {
        match self {
            Self::Full => None,
            Self::Balanced => Some(1920),
            Self::Saver => Some(1280),
        }
    }

    #[must_use]
    pub const fn target_fps(self) -> u16 {
        match self {
            Self::Full => 60,
            Self::Balanced => 30,
            Self::Saver => 15,
        }
    }

    #[must_use]
    pub const fn target_kbps(self) -> u32 {
        match self {
            Self::Full => 8_000,
            Self::Balanced => 4_000,
            Self::Saver => 1_500,
        }
    }

    /// Resolve `SelectMonitor` caps for a monitor of `native_width × native_height`.
    /// Never upscales: presets only lower the stream when the monitor exceeds the cap.
    #[must_use]
    pub fn selection(self, native_width: u32, native_height: u32) -> QualitySelection {
        let src_w = native_width.clamp(2, MAX_DIMENSION);
        let src_h = native_height.clamp(2, MAX_DIMENSION);
        let long_edge = src_w.max(src_h);
        let scale = self.long_edge_cap().map_or(1.0, |cap| {
            (f64::from(cap) / f64::from(long_edge)).min(1.0)
        });
        let width = even_dimension(src_w, scale);
        let height = even_dimension(src_h, scale);
        QualitySelection {
            max_width: width,
            max_height: height,
            target_fps: self.target_fps(),
            target_kbps: self.target_kbps(),
        }
    }

    /// Control messages for selecting a monitor at this quality.
    #[must_use]
    pub fn control_messages(
        self,
        monitor_id: u8,
        native_width: u32,
        native_height: u32,
    ) -> [ControlMsg; 2] {
        let selection = self.selection(native_width, native_height);
        [
            ControlMsg::SelectMonitor {
                monitor_id,
                max_width: selection.max_width,
                max_height: selection.max_height,
                target_fps: selection.target_fps,
            },
            ControlMsg::BitrateHint {
                monitor_id,
                target_kbps: selection.target_kbps,
                rtt_us: 0,
                loss_ppm: 0,
            },
        ]
    }
}

fn even_dimension(source: u32, scale: f64) -> u16 {
    let scaled = (f64::from(source) * scale).floor() as u32;
    let even = scaled.clamp(2, MAX_DIMENSION) & !1;
    u16::try_from(even.max(2)).unwrap_or(u16::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_keeps_native_resolution_and_v1_1_bitrate() {
        let sel = StreamQuality::Full.selection(3840, 2160);
        assert_eq!((sel.max_width, sel.max_height), (3840, 2160));
        assert_eq!(sel.target_fps, 60);
        assert_eq!(sel.target_kbps, 8_000);
    }

    #[test]
    fn balanced_and_saver_cap_long_edge_without_upscaling() {
        let balanced = StreamQuality::Balanced.selection(3840, 2160);
        assert_eq!((balanced.max_width, balanced.max_height), (1920, 1080));
        assert_eq!(balanced.target_fps, 30);
        assert_eq!(balanced.target_kbps, 4_000);

        let saver = StreamQuality::Saver.selection(3840, 2160);
        assert_eq!((saver.max_width, saver.max_height), (1280, 720));
        assert_eq!(saver.target_fps, 15);
        assert_eq!(saver.target_kbps, 1_500);

        let native_small = StreamQuality::Balanced.selection(1280, 720);
        assert_eq!((native_small.max_width, native_small.max_height), (1280, 720));
        let tiny = StreamQuality::Saver.selection(1024, 768);
        assert_eq!((tiny.max_width, tiny.max_height), (1024, 768));
    }

    #[test]
    fn portrait_monitors_keep_aspect_ratio_when_capped() {
        let sel = StreamQuality::Saver.selection(1080, 2400);
        assert_eq!((sel.max_width, sel.max_height), (576, 1280));
        assert_eq!(sel.target_fps, 15);
    }

    #[test]
    fn odd_and_tiny_dimensions_round_to_even_bounds() {
        let odd = StreamQuality::Saver.selection(1921, 1081);
        assert_eq!(odd.max_width % 2, 0);
        assert_eq!(odd.max_height % 2, 0);
        assert!(odd.max_width <= 1280);
        assert!(odd.max_height <= 1280);
        assert!(odd.max_width >= 2 && odd.max_height >= 2);

        let tiny = StreamQuality::Full.selection(0, 0);
        assert_eq!((tiny.max_width, tiny.max_height), (2, 2));
    }

    #[test]
    fn control_messages_pair_select_monitor_with_bitrate_hint() {
        let [select, hint] = StreamQuality::Balanced.control_messages(3, 3840, 2160);
        assert!(matches!(
            select,
            ControlMsg::SelectMonitor {
                monitor_id: 3,
                max_width: 1920,
                max_height: 1080,
                target_fps: 30,
            }
        ));
        assert!(matches!(
            hint,
            ControlMsg::BitrateHint {
                monitor_id: 3,
                target_kbps: 4_000,
                rtt_us: 0,
                loss_ppm: 0,
            }
        ));
    }
}
