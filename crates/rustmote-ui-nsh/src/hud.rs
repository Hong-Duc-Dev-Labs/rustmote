//! Live telemetry HUD model: connection path, RTT, stage latencies, FPS,
//! bitrate, packet loss, active codec/encoder, cursor mode and input mode.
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

/// Cursor presentation mode (always a decoupled GPU overlay in Phase 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CursorMode {
    #[default]
    Overlay,
    Hidden,
}

impl CursorMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Overlay => "Overlay",
            Self::Hidden => "Hidden",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
struct RateSample {
    at: Instant,
    bytes: u64,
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
    pub cursor_mode: CursorMode,
    pub input_mode: InputModeLabel,
    pub resolution: (u32, u32),
    pub frames_decoded: u64,
    pub frames_rendered: u64,
    pub frames_lost: u64,
    rtt_samples: VecDeque<f32>,
    samples: VecDeque<RateSample>,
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
            cursor_mode: CursorMode::Overlay,
            input_mode: InputModeLabel::UnicodeIme,
            resolution: (0, 0),
            frames_decoded: 0,
            frames_rendered: 0,
            frames_lost: 0,
            rtt_samples: VecDeque::with_capacity(RTT_SAMPLES),
            samples: VecDeque::with_capacity(256),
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
        self.frames_decoded += 1;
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
        self.frames_lost = self.frames_lost.saturating_add(lost);
        let total = self.frames_decoded.saturating_add(self.frames_lost).max(1);
        self.packet_loss_pct = (self.frames_lost as f32 / total as f32) * 100.0;
    }

    /// Recompute FPS and bitrate over the trailing [`RATE_WINDOW`].
    pub fn refresh_rates(&mut self, now: Instant) {
        self.prune_and_rate(now);
    }

    fn prune_and_rate(&mut self, now: Instant) {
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

    /// Always-visible compact status line (also shown when the HUD is hidden).
    #[must_use]
    pub fn status_line(&self) -> String {
        format!(
            "{} | {}x{} | {:.1} fps",
            self.path.as_str(),
            self.resolution.0,
            self.resolution.1,
            self.fps
        )
    }

    /// Full telemetry HUD lines (toggle with `Ctrl+Alt+Shift+D`).
    #[must_use]
    pub fn hud_lines(&self) -> Vec<String> {
        let fmt_ms = |value: Option<f32>| {
            value.map_or_else(|| "n/a".to_string(), |ms| format!("{ms:.1} ms"))
        };
        vec![
            format!("Path: {}", self.path.as_str()),
            format!(
                "RTT: {}",
                self.rtt_ms
                    .map_or_else(|| "n/a".to_string(), |ms| format!("{ms:.1} ms"))
            ),
            format!(
                "Latency: capture {} | encode {} | decode {} | render {}",
                fmt_ms(self.capture_ms),
                fmt_ms(self.encode_ms),
                fmt_ms(self.decode_ms),
                fmt_ms(self.render_ms)
            ),
            format!(
                "Performance: FPS {:.1} | Bitrate {:.2} Mbps",
                self.fps, self.bitrate_mbps
            ),
            format!("Packet loss: {:.2}%", self.packet_loss_pct),
            format!("Codec: {}", self.codec),
            format!(
                "Cursor: {} | Input: {}",
                self.cursor_mode.as_str(),
                self.input_mode.as_str()
            ),
            format!(
                "Resolution: {}x{} | Frames: {} decoded / {} lost",
                self.resolution.0, self.resolution.1, self.frames_decoded, self.frames_lost
            ),
        ]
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
    fn hud_lines_cover_every_required_telemetry_field() {
        let mut telemetry = Telemetry::new();
        telemetry.set_path(ConnectionPath::UsbRndis);
        telemetry.set_codec("MF DXVA HW");
        telemetry.set_input_mode(InputModeLabel::RawScancode);
        telemetry.on_rtt(7.5);
        telemetry.on_frame_decoded(Some(3.2), (1080, 2400));
        telemetry.on_frame_rendered(Some(0.4));
        telemetry.on_frames_lost(1);
        telemetry.capture_ms = Some(2.0);
        telemetry.encode_ms = Some(4.0);
        telemetry.refresh_rates(Instant::now());
        let text = telemetry.hud_lines().join("\n");
        for needle in [
            "Path: USB RNDIS",
            "RTT: 7.5 ms",
            "capture 2.0 ms",
            "encode 4.0 ms",
            "decode 3.2 ms",
            "render 0.4 ms",
            "FPS",
            "Mbps",
            "Packet loss:",
            "Codec: MF DXVA HW",
            "Cursor: Overlay",
            "Input: Raw Scancode",
            "Resolution: 1080x2400",
        ] {
            assert!(text.contains(needle), "HUD missing {needle:?} in:\n{text}");
        }
        assert!(telemetry.status_line().contains("USB RNDIS"));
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
