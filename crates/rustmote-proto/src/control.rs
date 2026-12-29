use serde::{Deserialize, Serialize};

use crate::ProtoError;
use crate::capabilities::HostCapabilities;

pub const PROTO_VERSION: u8 = 1;
pub const MAX_CONTROL_FRAME: usize = 1_048_576;
pub const MAX_CLIPBOARD_BYTES: usize = 256 * 1024;
pub const MAX_DEVICE_NAME_BYTES: usize = 128;
pub const MAX_MONITOR_NAME_BYTES: usize = 128;
pub const MAX_MONITORS: usize = 16;
pub const MAX_BATCH_EVENTS: usize = 256;
pub const MAX_IME_TEXT_BYTES: usize = 4096;
pub const MAX_ERROR_BYTES: usize = 512;
pub const MAX_IME_DELETE: u32 = 4096;
pub const MAX_DIMENSION: u32 = 16_384;
pub const MAX_REFRESH_MHZ: u32 = 240_000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum OsKind {
    Windows,
    Android,
    Linux,
    MacOs,
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Orientation {
    Landscape,
    Portrait,
    LandscapeFlipped,
    PortraitFlipped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct PositionHint {
    pub x: i32,
    pub y: i32,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct MonitorInfo {
    pub monitor_id: u8,
    pub name: String,
    pub x: i32,
    pub y: i32,
    pub width: u32,
    pub height: u32,
    pub dpi_scale: f32,
    pub refresh_mhz: u32,
    pub is_primary: bool,
    pub is_virtual: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PointerButton {
    Left,
    Right,
    Middle,
    Back,
    Forward,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TouchPhase {
    Down,
    Move,
    Up,
    Cancel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct Modifiers {
    pub ctrl: bool,
    pub alt: bool,
    pub shift: bool,
    pub meta: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum EditorAction {
    Enter,
    Tab,
    Done,
    Next,
    Search,
    Send,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImeEvent {
    Preedit { text: String, cursor: u32 },
    Commit { text: String },
    DeleteBackward { count: u32 },
    EditorAction(EditorAction),
}

/// Wire-level input event mirroring `rustmote_core::InputEvent`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum InputEvent {
    PointerMoveNormalized { monitor_id: u8, u: f32, v: f32 },
    PointerButton { button: PointerButton, pressed: bool },
    Scroll { dx: f32, dy: f32 },
    Touch { id: u32, phase: TouchPhase, monitor_id: u8, u: f32, v: f32 },
    RawKey { scancode: u32, pressed: bool, modifiers: Modifiers },
    Ime(ImeEvent),
}

/// IDs also occupy the monitor byte of an audio datagram.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[repr(u8)]
pub enum AudioChannel {
    System = 0,
    Mic = 1,
}

impl AudioChannel {
    pub const fn channels(self) -> u8 {
        match self {
            Self::System => 2,
            Self::Mic => 1,
        }
    }
}

/// Reliable control-plane message carried over a length-prefixed bidirectional QUIC stream.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum ControlMsg {
    Hello {
        proto_version: u8,
        device_name: String,
        os_kind: OsKind,
        capabilities: HostCapabilities,
    },
    DisplayTopology {
        monitors: Vec<MonitorInfo>,
        active_monitor_id: u8,
    },
    SelectMonitor {
        monitor_id: u8,
        max_width: u16,
        max_height: u16,
        target_fps: u16,
    },
    VirtualDisplayRequest {
        width: u16,
        height: u16,
        refresh_mhz: u32,
        dpi_scale: f32,
        orientation: Orientation,
        position_hint: Option<PositionHint>,
    },
    VirtualDisplayAck {
        monitor_id: u8,
        actual_width: u16,
        actual_height: u16,
        actual_refresh_mhz: u32,
        error: Option<String>,
    },
    /// Graceful extended-display teardown sent by the viewer (ExtendStop).
    VirtualDisplayStop,
    InputBatch {
        seq: u64,
        events: Vec<InputEvent>,
    },
    ClipboardText {
        seq: u64,
        utf8: String,
    },
    PliRequest {
        monitor_id: u8,
        last_good_frame_id: u32,
    },
    BitrateHint {
        monitor_id: u8,
        target_kbps: u32,
        rtt_us: u32,
        loss_ppm: u32,
    },
    Heartbeat {
        ts_us: u64,
    },
    HeartbeatAck {
        echo_ts_us: u64,
    },
    /// Host-side capture/encode latency reported to the viewer HUD.
    HostMetrics {
        capture_ms: Option<f32>,
        encode_ms: Option<f32>,
    },
    /// Viewer input interpretation preference (`false` = Unicode IME text,
    /// `true` = raw USB HID scancodes). Sent per session so a host never
    /// couples an incoming viewer to its own local toggle.
    InputMode {
        raw_scancode: bool,
    },
    // Append only. Postcard encodes the ordinal on the v1 control stream.
    AudioStart {
        channel: AudioChannel,
        sample_rate_hz: u32,
        channels: u8,
    },
    AudioStop { channel: AudioChannel },
    AudioState { channel: AudioChannel, active: bool },
}

fn check_len(name: &'static str, len: usize, max: usize) -> Result<(), ProtoError> {
    if len > max {
        Err(ProtoError::Malformed(name))
    } else {
        Ok(())
    }
}

fn check_finite(name: &'static str, value: f32) -> Result<(), ProtoError> {
    if value.is_finite() {
        Ok(())
    } else {
        Err(ProtoError::Malformed(name))
    }
}

fn check_dpi(value: f32) -> Result<(), ProtoError> {
    check_finite("dpi_scale must be finite", value)?;
    if (0.5..=8.0).contains(&value) {
        Ok(())
    } else {
        Err(ProtoError::Malformed("dpi_scale out of range"))
    }
}

fn validate_ime(event: &ImeEvent) -> Result<(), ProtoError> {
    match event {
        ImeEvent::Preedit { text, cursor } => {
            check_len("ime preedit text too long", text.len(), MAX_IME_TEXT_BYTES)?;
            let chars = text.chars().count();
            if (*cursor as usize) > chars {
                Err(ProtoError::Malformed("ime preedit cursor out of range"))
            } else {
                Ok(())
            }
        }
        ImeEvent::Commit { text } => {
            check_len("ime commit text too long", text.len(), MAX_IME_TEXT_BYTES)
        }
        ImeEvent::DeleteBackward { count } => {
            if *count > MAX_IME_DELETE {
                Err(ProtoError::Malformed("ime delete count too large"))
            } else {
                Ok(())
            }
        }
        ImeEvent::EditorAction(_) => Ok(()),
    }
}

fn validate_input_event(event: &InputEvent) -> Result<(), ProtoError> {
    match event {
        InputEvent::PointerMoveNormalized { u, v, .. } => {
            check_finite("cursor u must be finite", *u)?;
            check_finite("cursor v must be finite", *v)
        }
        InputEvent::PointerButton { .. } => Ok(()),
        InputEvent::Scroll { dx, dy } => {
            check_finite("scroll dx must be finite", *dx)?;
            check_finite("scroll dy must be finite", *dy)
        }
        InputEvent::Touch { u, v, .. } => {
            check_finite("touch u must be finite", *u)?;
            check_finite("touch v must be finite", *v)
        }
        InputEvent::RawKey { .. } => Ok(()),
        InputEvent::Ime(ime) => validate_ime(ime),
    }
}

impl ControlMsg {
    /// Validate semantic bounds before encoding or after decoding.
    pub fn validate(&self) -> Result<(), ProtoError> {
        match self {
            Self::Hello {
                proto_version,
                device_name,
                ..
            } => {
                if *proto_version != PROTO_VERSION {
                    return Err(ProtoError::UnsupportedVersion(*proto_version));
                }
                check_len(
                    "device_name too long",
                    device_name.len(),
                    MAX_DEVICE_NAME_BYTES,
                )
            }
            Self::DisplayTopology {
                monitors,
                active_monitor_id,
            } => {
                if monitors.is_empty() {
                    return Err(ProtoError::Malformed("display topology has no monitors"));
                }
                check_len("too many monitors", monitors.len(), MAX_MONITORS)?;
                for mon in monitors {
                    check_len(
                        "monitor name too long",
                        mon.name.len(),
                        MAX_MONITOR_NAME_BYTES,
                    )?;
                    if mon.width == 0
                        || mon.height == 0
                        || mon.width > MAX_DIMENSION
                        || mon.height > MAX_DIMENSION
                    {
                        return Err(ProtoError::Malformed("monitor dimensions out of range"));
                    }
                    check_dpi(mon.dpi_scale)?;
                    if mon.refresh_mhz > MAX_REFRESH_MHZ {
                        return Err(ProtoError::Malformed("monitor refresh_mhz out of range"));
                    }
                }
                if !monitors
                    .iter()
                    .any(|m| m.monitor_id == *active_monitor_id)
                {
                    return Err(ProtoError::Malformed("active_monitor_id not in topology"));
                }
                Ok(())
            }
            Self::SelectMonitor {
                max_width,
                max_height,
                target_fps,
                ..
            } => {
                if *max_width == 0
                    || *max_height == 0
                    || u32::from(*max_width) > MAX_DIMENSION
                    || u32::from(*max_height) > MAX_DIMENSION
                {
                    return Err(ProtoError::Malformed("select monitor size out of range"));
                }
                if !(1..=240).contains(target_fps) {
                    return Err(ProtoError::Malformed("target_fps out of range"));
                }
                Ok(())
            }
            Self::VirtualDisplayRequest {
                width,
                height,
                refresh_mhz,
                dpi_scale,
                ..
            } => {
                if *width == 0
                    || *height == 0
                    || u32::from(*width) > MAX_DIMENSION
                    || u32::from(*height) > MAX_DIMENSION
                {
                    return Err(ProtoError::Malformed("virtual display size out of range"));
                }
                if *refresh_mhz == 0 || *refresh_mhz > MAX_REFRESH_MHZ {
                    return Err(ProtoError::Malformed("virtual display refresh out of range"));
                }
                check_dpi(*dpi_scale)
            }
            Self::VirtualDisplayAck {
                actual_width,
                actual_height,
                actual_refresh_mhz,
                error,
                ..
            } => {
                if let Some(error) = error {
                    check_len("virtual display error too long", error.len(), MAX_ERROR_BYTES)?;
                } else if *actual_width == 0
                    || *actual_height == 0
                    || u32::from(*actual_width) > MAX_DIMENSION
                    || u32::from(*actual_height) > MAX_DIMENSION
                    || *actual_refresh_mhz == 0
                    || *actual_refresh_mhz > MAX_REFRESH_MHZ
                {
                    return Err(ProtoError::Malformed("virtual display ack out of range"));
                }
                Ok(())
            }
            Self::InputBatch { events, .. } => {
                check_len("too many input events", events.len(), MAX_BATCH_EVENTS)?;
                for event in events {
                    validate_input_event(event)?;
                }
                Ok(())
            }
            Self::ClipboardText { utf8, .. } => {
                check_len("clipboard too large", utf8.len(), MAX_CLIPBOARD_BYTES)
            }
            Self::HostMetrics {
                capture_ms,
                encode_ms,
            } => {
                for value in [capture_ms, encode_ms].into_iter().flatten() {
                    if !value.is_finite() || *value < 0.0 {
                        return Err(ProtoError::Malformed("host metrics out of range"));
                    }
                }
                Ok(())
            }
            Self::AudioStart { channel, sample_rate_hz, channels } => {
                if *sample_rate_hz != 48_000 || *channels != channel.channels() {
                    return Err(ProtoError::Malformed("unsupported audio format"));
                }
                Ok(())
            }
            Self::AudioStop { .. }
            | Self::AudioState { .. }
            | Self::PliRequest { .. }
            | Self::Heartbeat { .. }
            | Self::HeartbeatAck { .. }
            | Self::InputMode { .. }
            | Self::VirtualDisplayStop => Ok(()),
            Self::BitrateHint {
                target_kbps,
                rtt_us,
                loss_ppm,
                ..
            } => {
                if *target_kbps > 1_000_000 {
                    return Err(ProtoError::Malformed("target_kbps out of range"));
                }
                if *rtt_us > 60_000_000 {
                    return Err(ProtoError::Malformed("rtt_us out of range"));
                }
                if *loss_ppm > 1_000_000 {
                    return Err(ProtoError::Malformed("loss_ppm out of range"));
                }
                Ok(())
            }
        }
    }
}

/// Encode a control message as `[u32 len][u8 proto_version][postcard payload]`.
///
/// `len` counts the version byte plus the postcard payload.
pub fn encode_control(msg: &ControlMsg) -> Result<Vec<u8>, ProtoError> {
    msg.validate()?;
    let payload = postcard::to_allocvec(msg).map_err(|e| ProtoError::Encode(e.to_string()))?;
    let len = 1 + payload.len();
    if len > MAX_CONTROL_FRAME {
        return Err(ProtoError::FrameTooLarge(len));
    }
    let mut out = Vec::with_capacity(4 + len);
    out.extend_from_slice(&(len as u32).to_le_bytes());
    out.push(PROTO_VERSION);
    out.extend_from_slice(&payload);
    Ok(out)
}

/// Decode and validate a complete length-prefixed control frame.
pub fn decode_control(frame: &[u8]) -> Result<ControlMsg, ProtoError> {
    if frame.len() < 5 {
        return Err(ProtoError::Truncated);
    }
    let len = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
    if len > MAX_CONTROL_FRAME {
        return Err(ProtoError::FrameTooLarge(len));
    }
    if len < 1 {
        return Err(ProtoError::Malformed("empty control payload"));
    }
    if frame.len() != 4 + len {
        return Err(ProtoError::Malformed("control frame length mismatch"));
    }
    let version = frame[4];
    if version != PROTO_VERSION {
        return Err(ProtoError::UnsupportedVersion(version));
    }
    let (msg, rest): (ControlMsg, &[u8]) =
        postcard::take_from_bytes(&frame[5..]).map_err(|e| ProtoError::Decode(e.to_string()))?;
    if !rest.is_empty() {
        return Err(ProtoError::Malformed("trailing bytes after control message"));
    }
    msg.validate()?;
    Ok(msg)
}
