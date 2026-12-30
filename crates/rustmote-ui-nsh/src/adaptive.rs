//! Adaptive stream bitrate for the Windows viewer.
//!
//! Wraps [`rustmote_media::BitrateController`] so the AIMD target is clamped
//! to the active [`StreamQuality`] preset (never below
//! [`rustmote_media::bitrate::MIN_KBPS`, never above the preset kbps/fps) and
//! rate-limits `BitrateHint` emissions so AIMD noise does not flood the v1
//! control stream.
//!
//! FPS adaptation is tracked internally and clamped, but **never emitted**:
//! changing FPS requires a `SelectMonitor` message, which restarts host
//! capture. Keeping FPS inside the controller (while the preset's
//! `SelectMonitor` target still governs the host) avoids pipeline churn.

use std::time::{Duration, Instant};

use rustmote_media::bitrate::{BitrateController, BitrateFeedback, LinkProfile, MIN_KBPS};

use crate::hud::ConnectionPath;
use crate::quality::StreamQuality;

/// Minimum interval between adaptive `BitrateHint`s. A genuinely large change
/// (see [`MEANINGFUL_DELTA_KBPS`]) is still sent immediately, inside the window.
pub const MIN_HINT_INTERVAL: Duration = Duration::from_secs(1);

/// A kbps move at least this large is treated as a real congestion cut or
/// recovery and sent without waiting out [`MIN_HINT_INTERVAL`].
pub const MEANINGFUL_DELTA_KBPS: u32 = 512;

/// Map the viewer's connection-path estimate to a link profile. `Detecting`
/// (no signal yet) defaults to [`LinkProfile::Lan`], the least aggressive
/// starting point for a desktop viewer.
#[must_use]
pub fn link_profile(path: ConnectionPath) -> LinkProfile {
    match path {
        ConnectionPath::Relay | ConnectionPath::WanP2p => LinkProfile::Wan,
        ConnectionPath::LanDirect | ConnectionPath::UsbRndis | ConnectionPath::Detecting => {
            LinkProfile::Lan
        }
    }
}

/// A throttled decision ready to be sent as `ControlMsg::BitrateHint`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdaptiveHint {
    pub monitor_id: u8,
    pub target_kbps: u32,
    pub rtt_us: u32,
    pub loss_ppm: u32,
}

/// Preset-aware adaptive bitrate state for one viewer session.
#[derive(Debug, Clone)]
pub struct AdaptiveBitrate {
    controller: BitrateController,
    preset_kbps: u32,
    preset_fps: u16,
    monitor_id: u8,
    last_hint_kbps: u32,
    last_hint_at: Option<Instant>,
}

/// Whether a candidate target should be emitted, given the time since the last
/// hint and its kbps delta from the last hint. Pure and clock-free so it can be
/// tested directly.
#[must_use]
fn should_emit(elapsed: Option<Duration>, delta_kbps: u32) -> bool {
    // `None` means we have never emitted: the first change always goes out so
    // the host gets a fresh baseline. Callers only invoke this with a non-zero
    // delta (the unchanged-target case is filtered before reaching here).
    let elapsed_ok = match elapsed {
        None => true,
        Some(d) => d >= MIN_HINT_INTERVAL,
    };
    elapsed_ok || delta_kbps >= MEANINGFUL_DELTA_KBPS
}

impl AdaptiveBitrate {
    /// Create the controller anchored at `quality`'s preset ceiling.
    #[must_use]
    pub fn new(link: LinkProfile, quality: StreamQuality, monitor_id: u8) -> Self {
        let (preset_kbps, preset_fps) = (quality.target_kbps(), quality.target_fps());
        Self {
            controller: BitrateController::with_bounds(
                link,
                MIN_KBPS,
                preset_kbps,
                preset_fps,
            ),
            preset_kbps,
            preset_fps,
            monitor_id,
            last_hint_kbps: preset_kbps,
            last_hint_at: None,
        }
    }

    /// Re-anchor to a new preset / monitor after the user changes quality or
    /// switches monitors. Resets throttle state so a later change emits
    /// promptly; the immediate `SelectMonitor` + `BitrateHint` pair is still
    /// sent by the caller (`send_quality_selection_and_reset`).
    pub fn reset(&mut self, link: LinkProfile, quality: StreamQuality, monitor_id: u8) {
        *self = Self::new(link, quality, monitor_id);
    }

    #[must_use]
    pub fn monitor_id(&self) -> u8 {
        self.monitor_id
    }

    /// The last hint we emitted (or the preset ceiling before the first).
    #[must_use]
    pub fn target_kbps(&self) -> u32 {
        self.last_hint_kbps
    }

    /// FPS bound tracked internally; never sent (see module docs).
    #[must_use]
    pub fn target_fps(&self) -> u16 {
        self.controller.target_fps().min(self.preset_fps).max(1)
    }

    /// Feed one measurement tick; return the throttled hint to send, if any.
    ///
    /// `queue_delay_us` has no producer in the current viewer and is passed as
    /// `0` by the session loop.
    pub fn on_feedback(
        &mut self,
        now: Instant,
        rtt_us: u32,
        loss_ppm: u32,
        queue_delay_us: u32,
    ) -> Option<AdaptiveHint> {
        let decision = self.controller.on_feedback(BitrateFeedback {
            rtt_us,
            loss_ppm,
            queue_delay_us,
        });
        let target_kbps = decision.target_kbps.clamp(MIN_KBPS, self.preset_kbps);

        if target_kbps == self.last_hint_kbps {
            return None;
        }
        let elapsed = self.last_hint_at.map(|at| now.saturating_duration_since(at));
        let delta_kbps = target_kbps.abs_diff(self.last_hint_kbps);
        if !should_emit(elapsed, delta_kbps) {
            return None;
        }

        self.last_hint_kbps = target_kbps;
        self.last_hint_at = Some(now);
        Some(AdaptiveHint {
            monitor_id: self.monitor_id,
            target_kbps,
            rtt_us,
            loss_ppm,
        })
    }
}

impl Default for AdaptiveBitrate {
    fn default() -> Self {
        Self::new(LinkProfile::Lan, StreamQuality::default(), 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_policy_emits_on_interval_or_meaningful_delta() {
        let interval = MIN_HINT_INTERVAL;
        // First hint (no prior timestamp) always emits.
        assert!(should_emit(None, 0));
        // A tiny delta inside the window is suppressed.
        assert!(!should_emit(Some(Duration::from_millis(500)), 100));
        // A meaningful delta inside the window emits immediately.
        assert!(should_emit(
            Some(Duration::from_millis(500)),
            MEANINGFUL_DELTA_KBPS
        ));
        // A tiny delta after the window emits on the 1 Hz cadence.
        assert!(should_emit(Some(interval + Duration::from_millis(1)), 100));
    }

    #[test]
    fn clamps_to_preset_ceiling_and_never_below_min() {
        let base = Instant::now();
        let mut full = AdaptiveBitrate::new(LinkProfile::Lan, StreamQuality::Full, 0);
        for i in 0..50u64 {
            let hint = full.on_feedback(
                base + Duration::from_millis(i * 1000),
                20_000,
                200_000, // severe loss every tick
                0,
            );
            if let Some(h) = hint {
                assert!(h.target_kbps >= MIN_KBPS);
                assert!(h.target_kbps <= 8_000);
            }
            assert!(full.target_kbps() >= MIN_KBPS);
            assert!(full.target_kbps() <= 8_000);
            assert!(full.target_fps() <= 60);
        }

        let mut saver = AdaptiveBitrate::new(LinkProfile::Lan, StreamQuality::Saver, 1);
        for i in 0..10u64 {
            saver.on_feedback(
                base + Duration::from_millis(i * 1000),
                5_000,
                0,
                0,
            );
            assert!(saver.target_kbps() <= 1_500);
            assert!(saver.target_kbps() >= MIN_KBPS);
        }
    }

    #[test]
    fn quiet_at_ceiling_emits_nothing() {
        let mut a = AdaptiveBitrate::new(LinkProfile::Lan, StreamQuality::Balanced, 0);
        // Already at the 4000 kbps ceiling; a quiet tick cannot raise it.
        assert_eq!(a.on_feedback(Instant::now(), 5_000, 0, 0), None);
        assert_eq!(a.target_kbps(), 4_000);
    }

    #[test]
    fn congestion_cut_emits_immediately() {
        let base = Instant::now();
        let mut a = AdaptiveBitrate::new(LinkProfile::Lan, StreamQuality::Balanced, 0);
        // 3% loss -> 25% cut: 4000 -> 3000, a meaningful delta.
        let hint = a
            .on_feedback(base, 10_000, 30_000, 0)
            .expect("congestion cut must emit");
        assert_eq!(hint.target_kbps, 3_000);
        assert_eq!(hint.monitor_id, 0);
    }

    #[test]
    fn sub_meaningful_recovery_is_throttled_to_cadence() {
        let base = Instant::now();
        let mut a = AdaptiveBitrate::new(LinkProfile::Lan, StreamQuality::Balanced, 0);
        // Cut to 3000 first.
        a.on_feedback(base, 10_000, 30_000, 0);
        // A single quiet recovery step (+256) 100ms later is below the
        // meaningful-delta threshold and inside the interval -> suppressed.
        assert_eq!(
            a.on_feedback(base + Duration::from_millis(100), 10_000, 0, 0),
            None
        );
        assert_eq!(a.target_kbps(), 3_000);
        // After the interval elapses the accumulated recovery emits.
        let hint = a
            .on_feedback(base + Duration::from_millis(1100), 10_000, 0, 0)
            .expect("recovery after cadence must emit");
        assert!(hint.target_kbps > 3_000);
        assert!(hint.target_kbps <= 4_000);
    }

    #[test]
    fn preset_change_resets_controller_and_throttle() {
        let base = Instant::now();
        let mut a = AdaptiveBitrate::new(LinkProfile::Lan, StreamQuality::Full, 0);
        // Drive it to a congested state.
        a.on_feedback(base, 10_000, 200_000, 0);
        assert!(a.target_kbps() < 8_000);

        // Reset to Saver: ceiling becomes 1500 kbps / 15 fps, throttle cleared.
        a.reset(LinkProfile::Wan, StreamQuality::Saver, 2);
        assert_eq!(a.monitor_id(), 2);
        assert_eq!(a.target_kbps(), 1_500);
        assert_eq!(a.target_fps(), 15);
        // No carry-over congestion: a quiet tick stays at the Saver ceiling.
        assert_eq!(a.on_feedback(base, 5_000, 0, 0), None);
        assert_eq!(a.target_kbps(), 1_500);
    }

    #[test]
    fn link_profile_maps_paths_to_wan_or_lan() {
        assert_eq!(link_profile(ConnectionPath::Relay), LinkProfile::Wan);
        assert_eq!(link_profile(ConnectionPath::WanP2p), LinkProfile::Wan);
        assert_eq!(link_profile(ConnectionPath::LanDirect), LinkProfile::Lan);
        assert_eq!(link_profile(ConnectionPath::UsbRndis), LinkProfile::Lan);
        assert_eq!(link_profile(ConnectionPath::Detecting), LinkProfile::Lan);
    }
}
