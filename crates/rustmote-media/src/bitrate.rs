//! AIMD / GCC-lite bitrate controller driven by loss, RTT and queue delay.

pub const MIN_KBPS: u32 = 800;
pub const LAN_MAX_KBPS: u32 = 40_000;
pub const WAN_MAX_KBPS: u32 = 15_000;
pub const LOSS_CUT_THRESHOLD_PPM: u32 = 20_000;
pub const SEVERE_LOSS_PPM: u32 = 50_000;
pub const QUEUE_DELAY_THRESHOLD_US: u32 = 40_000;
pub const SEVERE_QUEUE_DELAY_US: u32 = 80_000;
pub const QUIET_QUEUE_DELAY_US: u32 = 20_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkProfile {
    Lan,
    Wan,
}

impl LinkProfile {
    #[must_use]
    pub const fn max_kbps(self) -> u32 {
        match self {
            Self::Lan => LAN_MAX_KBPS,
            Self::Wan => WAN_MAX_KBPS,
        }
    }

    #[must_use]
    pub const fn initial_kbps(self) -> u32 {
        8_000
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct BitrateFeedback {
    pub rtt_us: u32,
    /// Loss rate in parts per million (`0..=1_000_000`).
    pub loss_ppm: u32,
    pub queue_delay_us: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BitrateDecision {
    pub target_kbps: u32,
    pub target_fps: u16,
}

#[derive(Debug, Clone)]
pub struct BitrateController {
    link: LinkProfile,
    min_kbps: u32,
    max_kbps: u32,
    min_fps: u16,
    max_fps: u16,
    target_kbps: u32,
    target_fps: u16,
    smoothed_rtt_us: u32,
}

impl BitrateController {
    #[must_use]
    pub fn new(link: LinkProfile, max_fps: u16) -> Self {
        Self::with_bounds(link, MIN_KBPS, link.max_kbps(), max_fps)
    }

    /// Full control over the operating envelope: the target stays within
    /// `[min_kbps, max_kbps]` (with `max_kbps` never exceeding the link's own
    /// ceiling) and FPS stays within `[15, max_fps]`. The viewer uses this to
    /// cap AIMD at the active `StreamQuality` preset instead of the raw link
    /// maximum.
    #[must_use]
    pub fn with_bounds(
        link: LinkProfile,
        min_kbps: u32,
        max_kbps: u32,
        max_fps: u16,
    ) -> Self {
        let max_fps = max_fps.max(1);
        let max_kbps = max_kbps.clamp(MIN_KBPS, link.max_kbps());
        let min_kbps = min_kbps.clamp(MIN_KBPS, max_kbps);
        let initial = link.initial_kbps().clamp(min_kbps, max_kbps);
        Self {
            link,
            min_kbps,
            max_kbps,
            min_fps: 15.min(max_fps),
            max_fps,
            target_kbps: initial,
            target_fps: max_fps,
            smoothed_rtt_us: 0,
        }
    }

    #[must_use]
    pub fn link(&self) -> LinkProfile {
        self.link
    }

    #[must_use]
    pub fn max_kbps(&self) -> u32 {
        self.max_kbps
    }

    #[must_use]
    pub fn min_kbps(&self) -> u32 {
        self.min_kbps
    }

    #[must_use]
    pub fn target_kbps(&self) -> u32 {
        self.target_kbps
    }

    #[must_use]
    pub fn target_fps(&self) -> u16 {
        self.target_fps
    }

    #[must_use]
    pub fn smoothed_rtt_us(&self) -> u32 {
        self.smoothed_rtt_us
    }

    #[must_use]
    pub fn decision(&self) -> BitrateDecision {
        BitrateDecision {
            target_kbps: self.target_kbps,
            target_fps: self.target_fps,
        }
    }

    pub fn on_feedback(&mut self, feedback: BitrateFeedback) -> BitrateDecision {
        self.smoothed_rtt_us = if self.smoothed_rtt_us == 0 {
            feedback.rtt_us
        } else {
            ((u64::from(self.smoothed_rtt_us) * 7 + u64::from(feedback.rtt_us)) / 8) as u32
        };

        let loss = feedback.loss_ppm;
        let delay = feedback.queue_delay_us;
        let congested = loss > LOSS_CUT_THRESHOLD_PPM || delay > QUEUE_DELAY_THRESHOLD_US;
        if congested {
            let severe = loss > SEVERE_LOSS_PPM || delay > SEVERE_QUEUE_DELAY_US;
            let cut_bps = if severe {
                u64::from(self.target_kbps) * 60 / 100
            } else {
                u64::from(self.target_kbps) * 75 / 100
            };
            let cut = (cut_bps as u32).max(self.min_kbps);
            self.target_kbps = cut.min(self.max_kbps);

            let fps = if severe {
                (self.max_fps / 2).max(self.min_fps)
            } else {
                ((u32::from(self.max_fps) * 3 / 4).min(u32::from(u16::MAX)) as u16)
                    .max(self.min_fps)
            };
            self.target_fps = fps.min(self.target_fps).max(self.min_fps);
            return self.decision();
        }

        let quiet = loss == 0 && delay <= QUIET_QUEUE_DELAY_US;
        if quiet {
            let inc = (self.target_kbps / 16).max(256);
            self.target_kbps = self.target_kbps.saturating_add(inc).min(self.max_kbps);
            self.target_fps = self.target_fps.saturating_add(5).min(self.max_fps);
        }
        self.decision()
    }
}
