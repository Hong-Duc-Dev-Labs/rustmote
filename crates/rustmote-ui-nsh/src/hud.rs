//! Live telemetry HUD model: connection path, RTT, stage latencies, FPS,
//! bitrate, packet loss, active codec/encoder and input mode.
//!
//! Pure and clock-injected so formatting and rate calculations are testable
//! without a live session. The overlay is toggled with `Ctrl+Alt+Shift+D`.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

/// Window over which FPS/bitrate are averaged.
pub const RATE_WINDOW: Duration = Duration::from_secs(1);
/// Longest RTT sample kept for smoothing.
const RTT_SAMPLES: usize = 8;

/// How the session traffic reaches the peer.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ConnectionPath {
    #[default]
    Detecting,
    LanDirect,
    UsbRndis,
    WanP2p,
    Relay,
}

impl ConnectionPath {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Detecting => "Detecting",
            Self::LanDirect => "LAN Direct",
            Self::UsbRndis => "USB RNDIS",
            Self::WanP2p => "WAN P2P",
            Self::Relay => "Relay",
        }
    }
}

/// Estimate the path label from the address the QUIC connection uses.
///
/// - Relay transport (`via_relay`) wins: `Relay`.
/// - Link-local or Android USB-tethering private subnets → `USB RNDIS`.
/// - RFC1918 / ULA / CGNAT addresses → `LAN Direct`.
/// - Public direct addresses → `WAN P2P`.
#[must_use]
pub fn estimate_path(remote: Option<SocketAddr>, via_relay: bool) -> ConnectionPath {
    if via_relay {
        return ConnectionPath::Relay;
    }
    let Some(addr) = remote else {
        return ConnectionPath::Detecting;
    };
    let ip = addr.ip();
    if is_usb_rndis(ip) {
        return ConnectionPath::UsbRndis;
    }
    if ip.is_loopback() || is_private(ip) {
        return ConnectionPath::LanDirect;
    }
    ConnectionPath::WanP2p
}

fn is_usb_rndis(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            // 169.254.0.0/16 link-local (ICS) or 192.168.42.0/24 (RNDIS phone).
            v4.is_link_local() || v4.octets()[..3] == [192, 168, 42]
        }
        IpAddr::V6(v6) => v6.is_unicast_link_local(),
    }
}

fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => {
            let o = v4.octets();
            v4.is_private() || (o[0] == 100 && (64..=127).contains(&o[1]))
        }
        IpAddr::V6(v6) => {
            let first = v6.segments()[0];
            (first & 0xFE00) == 0xFC00
        }
    }
}

/// Input mode shown in the HUD.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputModeLabel {
    #[default]
    UnicodeIme,
    RawScancode,
}

impl InputModeLabel {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::UnicodeIme => "Unicode IME",
            Self::RawScancode => "Raw Scancode",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RateSample {
    at: Instant,
    bytes: u64,
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct LossSample {
    at: Instant,
    decoded: u32,
    lost: u32,
}

/// Live viewer telemetry accumulated from control/datagram/decode paths.
#[derive(Debug, Clone, PartialEq)]
pub struct Telemetry {
    pub path: ConnectionPath,
    pub rtt_ms: Option<f32>,
    pub capture_ms: Option<f32>,
    pub encode_ms: Option<f32>,
    pub decode_ms: Option<f32>,
    pub render_ms: Option<f32>,
    pub fps: f32,
    pub bitrate_mbps: f32,
    pub packet_loss_pct: f32,
    pub codec: String,
    pub input_mode: InputModeLabel,
    pub resolution: (u32, u32),
    pub frames_decoded: u64,
    pub frames_rendered: u64,
    pub frames_lost: u64,
    rtt_samples: VecDeque<f32>,
    samples: VecDeque<RateSample>,
    loss_samples: VecDeque<LossSample>,
}

impl Default for Telemetry {
    fn default() -> Self {
        Self::new()
    }
}

impl Telemetry {
    #[must_use]
    pub fn new() -> Self {
        Self {
            path: ConnectionPath::Detecting,
            rtt_ms: None,
            capture_ms: None,
            encode_ms: None,
            decode_ms: None,
            render_ms: None,
            fps: 0.0,
            bitrate_mbps: 0.0,
            packet_loss_pct: 0.0,
            codec: "unknown".to_string(),
            input_mode: InputModeLabel::UnicodeIme,
            resolution: (0, 0),
            frames_decoded: 0,
            frames_rendered: 0,
            frames_lost: 0,
            rtt_samples: VecDeque::with_capacity(RTT_SAMPLES),
            samples: VecDeque::with_capacity(256),
            loss_samples: VecDeque::with_capacity(128),
        }
    }

    /// Reset per-session measurements (keeps the input mode preference).
    pub fn reset_session(&mut self) {
        let input_mode = self.input_mode;
        *self = Self::new();
        self.input_mode = input_mode;
    }

    pub fn set_input_mode(&mut self, mode: InputModeLabel) {
        self.input_mode = mode;
    }

    pub fn set_path(&mut self, path: ConnectionPath) {
        self.path = path;
    }

    pub fn set_codec(&mut self, codec: impl Into<String>) {
        self.codec = codec.into();
    }

    /// Record one heartbeat round trip.
    pub fn on_rtt(&mut self, rtt_ms: f32) {
        if !rtt_ms.is_finite() || rtt_ms < 0.0 {
            return;
        }
        if self.rtt_samples.len() == RTT_SAMPLES {
            self.rtt_samples.pop_front();
        }
        self.rtt_samples.push_back(rtt_ms);
        let sum: f32 = self.rtt_samples.iter().sum();
        self.rtt_ms = Some(sum / self.rtt_samples.len() as f32);
    }

    /// Record one received access unit (for bitrate). `bytes` is the Annex-B
    /// access-unit length; `now` is a monotonic instant.
    pub fn on_access_unit(&mut self, bytes: usize, now: Instant) {
        self.samples.push_back(RateSample {
            at: now,
            bytes: bytes as u64,
        });
        self.prune_and_rate(now);
    }

    /// Record a decoded frame and its decode time.
    pub fn on_frame_decoded(&mut self, decode_ms: Option<f32>, resolution: (u32, u32)) {
        self.on_frame_decoded_at(Instant::now(), decode_ms, resolution);
    }

    /// Clock-injected [`Self::on_frame_decoded`] for deterministic tests.
    pub fn on_frame_decoded_at(
        &mut self,
        now: Instant,
        decode_ms: Option<f32>,
        resolution: (u32, u32),
    ) {
        self.frames_decoded += 1;
        self.record_loss_sample(now, 1, 0);
        if let Some(ms) = decode_ms.filter(|ms| ms.is_finite() && *ms >= 0.0) {
            self.decode_ms = Some(ms);
        }
        if resolution.0 > 0 && resolution.1 > 0 {
            self.resolution = resolution;
        }
    }

    /// Sync render-side counters and GPU timing from [`ViewportShared`] metrics.
    pub fn apply_viewport(&mut self, frames_rendered: u64, last_render_us: u64) {
        self.frames_rendered = frames_rendered;
        if last_render_us > 0 {
            self.render_ms = Some(last_render_us as f32 / 1000.0);
        }
    }

    /// Record a rendered/presented frame and its GPU encode time.
    pub fn on_frame_rendered(&mut self, render_ms: Option<f32>) {
        self.frames_rendered += 1;
        if let Some(ms) = render_ms.filter(|ms| ms.is_finite() && *ms >= 0.0) {
            self.render_ms = Some(ms);
        }
    }

    /// Record frames lost to unrecoverable loss / stale epoch drops.
    pub fn on_frames_lost(&mut self, lost: u64) {
        self.on_frames_lost_at(Instant::now(), lost);
    }

    /// Clock-injected [`Self::on_frames_lost`] for deterministic tests.
    pub fn on_frames_lost_at(&mut self, now: Instant, lost: u64) {
        if lost == 0 {
            return;
        }
        self.frames_lost = self.frames_lost.saturating_add(lost);
        let lost = u32::try_from(lost).unwrap_or(u32::MAX);
        self.record_loss_sample(now, 0, lost);
    }

    fn record_loss_sample(&mut self, now: Instant, decoded: u32, lost: u32) {
        self.loss_samples.push_back(LossSample {
            at: now,
            decoded,
            lost,
        });
        if self.loss_samples.len() > 600 {
            self.loss_samples.pop_front();
        }
        self.update_packet_loss(now);
    }

    fn update_packet_loss(&mut self, now: Instant) {
        while self
            .loss_samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) > RATE_WINDOW)
        {
            self.loss_samples.pop_front();
        }
        let decoded: u64 = self.loss_samples.iter().map(|s| u64::from(s.decoded)).sum();
        let lost: u64 = self.loss_samples.iter().map(|s| u64::from(s.lost)).sum();
        let total = decoded.saturating_add(lost);
        self.packet_loss_pct = if total == 0 {
            0.0
        } else {
            (lost as f32 / total as f32) * 100.0
        };
    }

    /// Recompute FPS and bitrate over the trailing [`RATE_WINDOW`].
    pub fn refresh_rates(&mut self, now: Instant) {
        self.prune_and_rate(now);
    }

    fn prune_and_rate(&mut self, now: Instant) {
        self.update_packet_loss(now);
        while self
            .samples
            .front()
            .is_some_and(|sample| now.saturating_duration_since(sample.at) > RATE_WINDOW)
        {
            self.samples.pop_front();
        }
        if self.samples.len() > 300 {
            let drop = self.samples.len() - 300;
            self.samples.drain(..drop);
        }
        let bytes: u64 = self.samples.iter().map(|sample| sample.bytes).sum();
        self.bitrate_mbps = bytes as f32 * 8.0 / 1_000_000.0;
        // Frames per second: samples in the last 1.0 s window.
        let frame_count = self.samples.len() as f32;
        let span = self
            .samples
            .front()
            .zip(self.samples.back())
            .map(|(first, last)| {
                last.at
                    .saturating_duration_since(first.at)
                    .as_secs_f32()
                    .max(RATE_WINDOW.as_secs_f32())
            })
            .unwrap_or(RATE_WINDOW.as_secs_f32());
        self.fps = frame_count / span;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn path_estimation_covers_lan_usb_wan_and_relay() {
        let lan: SocketAddr = "192.168.1.20:1234".parse().unwrap();
        let rndis: SocketAddr = "192.168.42.129:5555".parse().unwrap();
        let lla: SocketAddr = "169.254.10.2:4433".parse().unwrap();
        let wan: SocketAddr = "8.8.4.4:4433".parse().unwrap();
        assert_eq!(estimate_path(Some(lan), false), ConnectionPath::LanDirect);
        assert_eq!(estimate_path(Some(rndis), false), ConnectionPath::UsbRndis);
        assert_eq!(estimate_path(Some(lla), false), ConnectionPath::UsbRndis);
        assert_eq!(estimate_path(Some(wan), false), ConnectionPath::WanP2p);
        assert_eq!(estimate_path(Some(lan), true), ConnectionPath::Relay);
        assert_eq!(estimate_path(None, false), ConnectionPath::Detecting);
    }

    #[test]
    fn rtt_is_smoothed_and_rejects_invalid_samples() {
        let mut telemetry = Telemetry::new();
        telemetry.on_rtt(10.0);
        telemetry.on_rtt(20.0);
        assert_eq!(telemetry.rtt_ms, Some(15.0));
        telemetry.on_rtt(f32::NAN);
        telemetry.on_rtt(-1.0);
        assert_eq!(telemetry.rtt_ms, Some(15.0));
    }

    #[test]
    fn rates_use_trailing_one_second_window() {
        let mut telemetry = Telemetry::new();
        let start = Instant::now();
        // 60 frames over 1 second, 100_000 bytes each => 48 Mbps.
        for i in 0..60 {
            telemetry.on_access_unit(100_000, start + Duration::from_millis(i * 16));
        }
        telemetry.refresh_rates(start + Duration::from_millis(960));
        assert!(telemetry.fps > 55.0, "fps={}", telemetry.fps);
        assert!(
            telemetry.bitrate_mbps > 40.0,
            "mbps={}",
            telemetry.bitrate_mbps
        );

        // After 3 seconds without traffic, both rates collapse to zero.
        telemetry.refresh_rates(start + Duration::from_secs(4));
        assert_eq!(telemetry.fps, 0.0);
        assert_eq!(telemetry.bitrate_mbps, 0.0);
    }

    #[test]
    fn apply_viewport_surfaces_render_metrics() {
        let mut telemetry = Telemetry::new();
        telemetry.apply_viewport(42, 1_500);
        assert_eq!(telemetry.frames_rendered, 42);
        assert_eq!(telemetry.render_ms, Some(1.5));
        telemetry.apply_viewport(43, 0);
        assert_eq!(telemetry.frames_rendered, 43);
        assert_eq!(telemetry.render_ms, Some(1.5));
    }

    #[test]
    fn packet_loss_is_windowed_and_recovers_when_loss_stops() {
        let mut telemetry = Telemetry::new();
        let start = Instant::now();
        // Initial burst: 1 decoded, 4 lost in the first second.
        telemetry.on_frame_decoded_at(start, Some(1.0), (1440, 3040));
        telemetry.on_frames_lost_at(start, 4);
        assert!((telemetry.packet_loss_pct - 80.0).abs() < 0.01);
        // Steady decoding grows the denominator; the ratio is not frozen.
        for i in 1..=5u32 {
            telemetry.on_frame_decoded_at(
                start + Duration::from_millis(u64::from(i) * 20),
                Some(1.0),
                (1440, 3040),
            );
        }
        assert!(telemetry.packet_loss_pct < 41.0, "loss={}", telemetry.packet_loss_pct);
        // After one loss-free window the loss rate returns to zero.
        telemetry.refresh_rates(start + Duration::from_millis(1500));
        assert_eq!(telemetry.packet_loss_pct, 0.0);
    }

    #[test]
    fn reset_session_keeps_input_mode_preference() {
        let mut telemetry = Telemetry::new();
        telemetry.set_input_mode(InputModeLabel::RawScancode);
        telemetry.on_rtt(12.0);
        telemetry.on_frame_decoded(Some(2.0), (1920, 1080));
        telemetry.reset_session();
        assert_eq!(telemetry.input_mode, InputModeLabel::RawScancode);
        assert_eq!(telemetry.rtt_ms, None);
        assert_eq!(telemetry.frames_decoded, 0);
        assert_eq!(telemetry.resolution, (0, 0));
    }
}
