//! Compact little-endian event and input-batch codec shared between the Rust
//! bridge and `android/.../bridge/BridgeProtocol.kt`.
//!
//! Every record in the polled event buffer is `[kind u8][len u16 LE][payload]`.
//! Strings are `[len u16 LE][UTF-8 bytes]`; all integers are little-endian.
//! Keep this layout in lockstep with `BridgeProtocol.kt` (unit tests on both
//! sides pin the wire bytes).

use rustmote_proto as proto;

/// `[kind u8][len u16 LE]` prefix length of every polled event record.
pub const EVENT_RECORD_OVERHEAD: usize = 3;

pub const EV_STATE: u8 = 1;
pub const EV_PAIRING_WINDOW: u8 = 2;
pub const EV_PAIR_SAS: u8 = 3;
pub const EV_PAIR_APPROVAL: u8 = 4;
pub const EV_PAIR_RESULT: u8 = 5;
pub const EV_TOPOLOGY: u8 = 6;
pub const EV_CAPTURE_REQUEST: u8 = 7;
pub const EV_INPUT_BATCH: u8 = 8;
pub const EV_CURSOR_POS: u8 = 9;
pub const EV_PLI: u8 = 10;
pub const EV_BITRATE: u8 = 11;
pub const EV_CLIPBOARD: u8 = 12;
pub const EV_VIDEO_CONFIG: u8 = 13;
pub const EV_ERROR: u8 = 15;
pub const EV_SESSION: u8 = 16;
pub const EV_HOST_CAPABILITIES: u8 = 17;
pub const EV_VIRTUAL_DISPLAY_ACK: u8 = 18;

/// `Event::State` lifecycle values.
pub const STATE_IDLE: u8 = 0;
pub const STATE_HOSTING: u8 = 1;
pub const STATE_CONNECTING: u8 = 2;
pub const STATE_CONNECTED: u8 = 3;
pub const STATE_DISCONNECTED: u8 = 4;

/// `Event::Session` kinds.
pub const SESSION_CONNECTED: u8 = 0;
pub const SESSION_DISCONNECTED: u8 = 1;

/// Compact input event tags (shared by outbound `InputBatch` and `EV_INPUT_BATCH`).
pub const IN_POINTER_MOVE: u8 = 0;
pub const IN_POINTER_BUTTON: u8 = 1;
pub const IN_SCROLL: u8 = 2;
pub const IN_TOUCH: u8 = 3;
pub const IN_RAW_KEY: u8 = 4;
pub const IN_IME: u8 = 5;

/// Maximum input events in one batch (matches `rustmote_proto`'s `MAX_BATCH_EVENTS`).
pub const MAX_INPUT_EVENTS: usize = 256;

/// IME operation tags inside `IN_IME`.
pub const IME_PREEDIT: u8 = 0;
pub const IME_COMMIT: u8 = 1;
pub const IME_DELETE: u8 = 2;
pub const IME_EDITOR_ACTION: u8 = 3;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CodecError {
    Truncated,
    InvalidUtf8,
    InvalidTag(u8),
    StringTooLong,
}

impl std::fmt::Display for CodecError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Truncated => f.write_str("truncated codec input"),
            Self::InvalidUtf8 => f.write_str("invalid UTF-8 string"),
            Self::InvalidTag(tag) => write!(f, "invalid codec tag {tag}"),
            Self::StringTooLong => f.write_str("string exceeds 65535 bytes"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Outbound/decoded control-plane event delivered to Kotlin.
#[derive(Debug, Clone, PartialEq)]
pub enum Event {
    State {
        state: u8,
        detail: String,
    },
    PairingWindow {
        endpoint_id: String,
        qr_text: String,
        pin: String,
    },
    PairSas {
        sas: u16,
        mode: u8,
    },
    PairApproval {
        request_id: u64,
        endpoint_id: String,
        device_name: String,
        sas: u16,
        mode: u8,
    },
    PairResult {
        accepted: bool,
        detail: String,
    },
    Topology {
        generation: u64,
        active_monitor_id: u8,
        monitors: Vec<proto::MonitorInfo>,
    },
    CaptureRequest {
        monitor_id: u8,
        max_width: u16,
        max_height: u16,
        target_fps: u16,
    },
    InputBatch {
        seq: u64,
        events: Vec<proto::InputEvent>,
    },
    CursorPos {
        monitor_id: u8,
        x_norm: f32,
        y_norm: f32,
    },
    Pli {
        monitor_id: u8,
        last_good_frame_id: u32,
    },
    Bitrate {
        monitor_id: u8,
        target_kbps: u32,
        rtt_us: u32,
        loss_ppm: u32,
    },
    Clipboard {
        seq: u64,
        text: String,
    },
    /// Decoder configuration. `width == 0` means "flush and await the next keyframe".
    VideoConfig {
        monitor_id: u8,
        stream_gen: u8,
        width: u16,
        height: u16,
    },
    Error {
        code: u32,
        detail: String,
    },
    Session {
        kind: u8,
        detail: String,
    },
    /// Host `HostCapabilities` bitflags advertised in `Hello`.
    HostCapabilities {
        bits: u8,
    },
    /// Response to `VirtualDisplayRequest`; `error` is `None` on success.
    VirtualDisplayAck {
        monitor_id: u8,
        actual_width: u16,
        actual_height: u16,
        actual_refresh_mhz: u32,
        error: Option<String>,
    },
}

impl Event {
    pub fn kind(&self) -> u8 {
        match self {
            Self::State { .. } => EV_STATE,
            Self::PairingWindow { .. } => EV_PAIRING_WINDOW,
            Self::PairSas { .. } => EV_PAIR_SAS,
            Self::PairApproval { .. } => EV_PAIR_APPROVAL,
            Self::PairResult { .. } => EV_PAIR_RESULT,
            Self::Topology { .. } => EV_TOPOLOGY,
            Self::CaptureRequest { .. } => EV_CAPTURE_REQUEST,
            Self::InputBatch { .. } => EV_INPUT_BATCH,
            Self::CursorPos { .. } => EV_CURSOR_POS,
            Self::Pli { .. } => EV_PLI,
            Self::Bitrate { .. } => EV_BITRATE,
            Self::Clipboard { .. } => EV_CLIPBOARD,
            Self::VideoConfig { .. } => EV_VIDEO_CONFIG,
            Self::Error { .. } => EV_ERROR,
            Self::Session { .. } => EV_SESSION,
            Self::HostCapabilities { .. } => EV_HOST_CAPABILITIES,
            Self::VirtualDisplayAck { .. } => EV_VIRTUAL_DISPLAY_ACK,
        }
    }

    pub fn encode(&self) -> Result<Vec<u8>, CodecError> {
        let mut payload = Vec::new();
        match self {
            Self::State { state, detail } => {
                payload.push(*state);
                put_str(&mut payload, detail)?;
            }
            Self::PairingWindow {
                endpoint_id,
                qr_text,
                pin,
            } => {
                put_str(&mut payload, endpoint_id)?;
                put_str(&mut payload, qr_text)?;
                put_str(&mut payload, pin)?;
            }
            Self::PairSas { sas, mode } => {
                put_u16(&mut payload, *sas);
                payload.push(*mode);
            }
            Self::PairApproval {
                request_id,
                endpoint_id,
                device_name,
                sas,
                mode,
            } => {
                put_u64(&mut payload, *request_id);
                put_str(&mut payload, endpoint_id)?;
                put_str(&mut payload, device_name)?;
                put_u16(&mut payload, *sas);
                payload.push(*mode);
            }
            Self::PairResult { accepted, detail } => {
                payload.push(u8::from(*accepted));
                put_str(&mut payload, detail)?;
            }
            Self::Topology {
                generation,
                active_monitor_id,
                monitors,
            } => {
                put_u64(&mut payload, *generation);
                payload.push(*active_monitor_id);
                put_u16(&mut payload, monitors.len() as u16);
                for mon in monitors {
                    payload.push(mon.monitor_id);
                    put_str(&mut payload, &mon.name)?;
                    payload.extend_from_slice(&mon.x.to_le_bytes());
                    payload.extend_from_slice(&mon.y.to_le_bytes());
                    payload.extend_from_slice(&mon.width.to_le_bytes());
                    payload.extend_from_slice(&mon.height.to_le_bytes());
                    payload.extend_from_slice(&mon.dpi_scale.to_le_bytes());
                    payload.extend_from_slice(&mon.refresh_mhz.to_le_bytes());
                    payload.push(u8::from(mon.is_primary));
                    payload.push(u8::from(mon.is_virtual));
                }
            }
            Self::CaptureRequest {
                monitor_id,
                max_width,
                max_height,
                target_fps,
            } => {
                payload.push(*monitor_id);
                put_u16(&mut payload, *max_width);
                put_u16(&mut payload, *max_height);
                put_u16(&mut payload, *target_fps);
            }
            Self::InputBatch { seq, events } => {
                put_u64(&mut payload, *seq);
                put_u16(&mut payload, events.len() as u16);
                encode_input_events(events, &mut payload)?;
            }
            Self::CursorPos {
                monitor_id,
                x_norm,
                y_norm,
            } => {
                payload.push(*monitor_id);
                payload.extend_from_slice(&x_norm.to_le_bytes());
                payload.extend_from_slice(&y_norm.to_le_bytes());
            }
            Self::Pli {
                monitor_id,
                last_good_frame_id,
            } => {
                payload.push(*monitor_id);
                payload.extend_from_slice(&last_good_frame_id.to_le_bytes());
            }
            Self::Bitrate {
                monitor_id,
                target_kbps,
                rtt_us,
                loss_ppm,
            } => {
                payload.push(*monitor_id);
                payload.extend_from_slice(&target_kbps.to_le_bytes());
                payload.extend_from_slice(&rtt_us.to_le_bytes());
                payload.extend_from_slice(&loss_ppm.to_le_bytes());
            }
            Self::Clipboard { seq, text } => {
                put_u64(&mut payload, *seq);
                put_str(&mut payload, text)?;
            }
            Self::VideoConfig {
                monitor_id,
                stream_gen,
                width,
                height,
            } => {
                payload.push(*monitor_id);
                payload.push(*stream_gen);
                put_u16(&mut payload, *width);
                put_u16(&mut payload, *height);
            }
            Self::Error { code, detail } => {
                payload.extend_from_slice(&code.to_le_bytes());
                put_str(&mut payload, detail)?;
            }
            Self::Session { kind, detail } => {
                payload.push(*kind);
                put_str(&mut payload, detail)?;
            }
            Self::HostCapabilities { bits } => {
                payload.push(*bits);
            }
            Self::VirtualDisplayAck {
                monitor_id,
                actual_width,
                actual_height,
                actual_refresh_mhz,
                error,
            } => {
                payload.push(*monitor_id);
                put_u16(&mut payload, *actual_width);
                put_u16(&mut payload, *actual_height);
                payload.extend_from_slice(&actual_refresh_mhz.to_le_bytes());
                put_str(&mut payload, error.as_deref().unwrap_or(""))?;
            }
        }
        let len = u16::try_from(payload.len()).map_err(|_| CodecError::StringTooLong)?;
        let mut out = Vec::with_capacity(3 + payload.len());
        out.push(self.kind());
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&payload);
        Ok(out)
    }
}

/// Encode a list of compact input events (without a kind/len envelope).
pub fn encode_input_events(
    events: &[proto::InputEvent],
    out: &mut Vec<u8>,
) -> Result<(), CodecError> {
    for event in events {
        match event {
            proto::InputEvent::PointerMoveNormalized { monitor_id, u, v } => {
                out.push(IN_POINTER_MOVE);
                out.push(*monitor_id);
                out.extend_from_slice(&u.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
            proto::InputEvent::PointerButton { button, pressed } => {
                out.push(IN_POINTER_BUTTON);
                out.push(button_tag(*button));
                out.push(u8::from(*pressed));
            }
            proto::InputEvent::Scroll { dx, dy } => {
                out.push(IN_SCROLL);
                out.extend_from_slice(&dx.to_le_bytes());
                out.extend_from_slice(&dy.to_le_bytes());
            }
            proto::InputEvent::Touch {
                id,
                phase,
                monitor_id,
                u,
                v,
            } => {
                out.push(IN_TOUCH);
                out.extend_from_slice(&id.to_le_bytes());
                out.push(phase_tag(*phase));
                out.push(*monitor_id);
                out.extend_from_slice(&u.to_le_bytes());
                out.extend_from_slice(&v.to_le_bytes());
            }
            proto::InputEvent::RawKey {
                scancode,
                pressed,
                modifiers,
            } => {
                out.push(IN_RAW_KEY);
                out.extend_from_slice(&scancode.to_le_bytes());
                out.push(u8::from(*pressed));
                let mut bits = 0u8;
                if modifiers.ctrl {
                    bits |= 1;
                }
                if modifiers.alt {
                    bits |= 2;
                }
                if modifiers.shift {
                    bits |= 4;
                }
                if modifiers.meta {
                    bits |= 8;
                }
                out.push(bits);
            }
            proto::InputEvent::Ime(ime) => {
                out.push(IN_IME);
                match ime {
                    proto::ImeEvent::Preedit { text, cursor } => {
                        out.push(IME_PREEDIT);
                        put_str(out, text)?;
                        out.extend_from_slice(&cursor.to_le_bytes());
                    }
                    proto::ImeEvent::Commit { text } => {
                        out.push(IME_COMMIT);
                        put_str(out, text)?;
                    }
                    proto::ImeEvent::DeleteBackward { count } => {
                        out.push(IME_DELETE);
                        out.extend_from_slice(&count.to_le_bytes());
                    }
                    proto::ImeEvent::EditorAction(action) => {
                        out.push(IME_EDITOR_ACTION);
                        out.push(editor_action_tag(*action));
                    }
                }
            }
        }
    }
    Ok(())
}

pub fn decode_input_events(mut data: &[u8]) -> Result<Vec<proto::InputEvent>, CodecError> {
    let mut events = Vec::new();
    while !data.is_empty() {
        let tag = data[0];
        data = &data[1..];
        let event = match tag {
            IN_POINTER_MOVE => {
                let (monitor_id, rest) = take_u8(data)?;
                let (u, rest) = take_f32(rest)?;
                let (v, rest) = take_f32(rest)?;
                data = rest;
                proto::InputEvent::PointerMoveNormalized { monitor_id, u, v }
            }
            IN_POINTER_BUTTON => {
                let (button, rest) = take_u8(data)?;
                let (pressed, rest) = take_u8(rest)?;
                data = rest;
                proto::InputEvent::PointerButton {
                    button: button_from_tag(button)?,
                    pressed: pressed != 0,
                }
            }
            IN_SCROLL => {
                let (dx, rest) = take_f32(data)?;
                let (dy, rest) = take_f32(rest)?;
                data = rest;
                proto::InputEvent::Scroll { dx, dy }
            }
            IN_TOUCH => {
                let (id, rest) = take_u32(data)?;
                let (phase, rest) = take_u8(rest)?;
                let (monitor_id, rest) = take_u8(rest)?;
                let (u, rest) = take_f32(rest)?;
                let (v, rest) = take_f32(rest)?;
                data = rest;
                proto::InputEvent::Touch {
                    id,
                    phase: phase_from_tag(phase)?,
                    monitor_id,
                    u,
                    v,
                }
            }
            IN_RAW_KEY => {
                let (scancode, rest) = take_u32(data)?;
                let (pressed, rest) = take_u8(rest)?;
                let (bits, rest) = take_u8(rest)?;
                data = rest;
                proto::InputEvent::RawKey {
                    scancode,
                    pressed: pressed != 0,
                    modifiers: proto::Modifiers {
                        ctrl: bits & 1 != 0,
                        alt: bits & 2 != 0,
                        shift: bits & 4 != 0,
                        meta: bits & 8 != 0,
                    },
                }
            }
            IN_IME => {
                let (op, rest) = take_u8(data)?;
                let (ime, rest) = match op {
                    IME_PREEDIT => {
                        let (text, rest) = take_str(rest)?;
                        let (cursor, rest) = take_u32(rest)?;
                        (proto::ImeEvent::Preedit { text, cursor }, rest)
                    }
                    IME_COMMIT => {
                        let (text, rest) = take_str(rest)?;
                        (proto::ImeEvent::Commit { text }, rest)
                    }
                    IME_DELETE => {
                        let (count, rest) = take_u32(rest)?;
                        (proto::ImeEvent::DeleteBackward { count }, rest)
                    }
                    IME_EDITOR_ACTION => {
                        let (action, rest) = take_u8(rest)?;
                        (
                            proto::ImeEvent::EditorAction(editor_action_from_tag(action)?),
                            rest,
                        )
                    }
                    other => return Err(CodecError::InvalidTag(other)),
                };
                data = rest;
                proto::InputEvent::Ime(ime)
            }
            other => return Err(CodecError::InvalidTag(other)),
        };
        if events.len() >= MAX_INPUT_EVENTS {
            return Err(CodecError::Truncated);
        }
        events.push(event);
    }
    Ok(events)
}

fn button_tag(button: proto::PointerButton) -> u8 {
    match button {
        proto::PointerButton::Left => 0,
        proto::PointerButton::Right => 1,
        proto::PointerButton::Middle => 2,
        proto::PointerButton::Back => 3,
        proto::PointerButton::Forward => 4,
    }
}

fn button_from_tag(tag: u8) -> Result<proto::PointerButton, CodecError> {
    Ok(match tag {
        0 => proto::PointerButton::Left,
        1 => proto::PointerButton::Right,
        2 => proto::PointerButton::Middle,
        3 => proto::PointerButton::Back,
        4 => proto::PointerButton::Forward,
        other => return Err(CodecError::InvalidTag(other)),
    })
}

fn phase_tag(phase: proto::TouchPhase) -> u8 {
    match phase {
        proto::TouchPhase::Down => 0,
        proto::TouchPhase::Move => 1,
        proto::TouchPhase::Up => 2,
        proto::TouchPhase::Cancel => 3,
    }
}

fn phase_from_tag(tag: u8) -> Result<proto::TouchPhase, CodecError> {
    Ok(match tag {
        0 => proto::TouchPhase::Down,
        1 => proto::TouchPhase::Move,
        2 => proto::TouchPhase::Up,
        3 => proto::TouchPhase::Cancel,
        other => return Err(CodecError::InvalidTag(other)),
    })
}

fn editor_action_tag(action: proto::EditorAction) -> u8 {
    match action {
        proto::EditorAction::Enter => 0,
        proto::EditorAction::Tab => 1,
        proto::EditorAction::Done => 2,
        proto::EditorAction::Next => 3,
        proto::EditorAction::Search => 4,
        proto::EditorAction::Send => 5,
    }
}

fn editor_action_from_tag(tag: u8) -> Result<proto::EditorAction, CodecError> {
    Ok(match tag {
        0 => proto::EditorAction::Enter,
        1 => proto::EditorAction::Tab,
        2 => proto::EditorAction::Done,
        3 => proto::EditorAction::Next,
        4 => proto::EditorAction::Search,
        5 => proto::EditorAction::Send,
        other => return Err(CodecError::InvalidTag(other)),
    })
}

fn put_u16(out: &mut Vec<u8>, value: u16) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_u64(out: &mut Vec<u8>, value: u64) {
    out.extend_from_slice(&value.to_le_bytes());
}

fn put_str(out: &mut Vec<u8>, value: &str) -> Result<(), CodecError> {
    let len = u16::try_from(value.len()).map_err(|_| CodecError::StringTooLong)?;
    out.extend_from_slice(&len.to_le_bytes());
    out.extend_from_slice(value.as_bytes());
    Ok(())
}

fn take_u8(data: &[u8]) -> Result<(u8, &[u8]), CodecError> {
    let (&first, rest) = data.split_first().ok_or(CodecError::Truncated)?;
    Ok((first, rest))
}

fn take_u32(data: &[u8]) -> Result<(u32, &[u8]), CodecError> {
    if data.len() < 4 {
        return Err(CodecError::Truncated);
    }
    Ok((
        u32::from_le_bytes([data[0], data[1], data[2], data[3]]),
        &data[4..],
    ))
}

fn take_f32(data: &[u8]) -> Result<(f32, &[u8]), CodecError> {
    let (raw, rest) = take_u32(data)?;
    Ok((f32::from_bits(raw), rest))
}

fn take_str(data: &[u8]) -> Result<(String, &[u8]), CodecError> {
    if data.len() < 2 {
        return Err(CodecError::Truncated);
    }
    let len = usize::from(u16::from_le_bytes([data[0], data[1]]));
    if data.len() < 2 + len {
        return Err(CodecError::Truncated);
    }
    let text = std::str::from_utf8(&data[2..2 + len])
        .map_err(|_| CodecError::InvalidUtf8)?
        .to_string();
    Ok((text, &data[2 + len..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_monitor() -> proto::MonitorInfo {
        proto::MonitorInfo {
            monitor_id: 1,
            name: "DISPLAY1".into(),
            x: -1920,
            y: 0,
            width: 1920,
            height: 1080,
            dpi_scale: 1.5,
            refresh_mhz: 60_000,
            is_primary: true,
            is_virtual: false,
        }
    }

    #[test]
    fn event_records_roundtrip_framing_and_utf8() {
        let events = vec![
            Event::State {
                state: STATE_HOSTING,
                detail: "hosting".into(),
            },
            Event::PairingWindow {
                endpoint_id: "abc".into(),
                qr_text: "{\"q\":1}".into(),
                pin: "123456".into(),
            },
            Event::PairSas { sas: 42, mode: 0 },
            Event::PairApproval {
                request_id: 7,
                endpoint_id: "peer".into(),
                device_name: "PC".into(),
                sas: 1234,
                mode: 1,
            },
            Event::PairResult {
                accepted: true,
                detail: "ok".into(),
            },
            Event::Topology {
                generation: 3,
                active_monitor_id: 1,
                monitors: vec![sample_monitor()],
            },
            Event::CursorPos {
                monitor_id: 1,
                x_norm: 0.25,
                y_norm: 0.75,
            },
            Event::VideoConfig {
                monitor_id: 1,
                stream_gen: 2,
                width: 1920,
                height: 1080,
            },
            Event::Clipboard {
                seq: 5,
                text: "Tiếng Việt".into(),
            },
            Event::Error {
                code: 9,
                detail: "boom".into(),
            },
            Event::HostCapabilities { bits: 0x1f },
            Event::VirtualDisplayAck {
                monitor_id: 2,
                actual_width: 2400,
                actual_height: 1080,
                actual_refresh_mhz: 60_000,
                error: None,
            },
            Event::VirtualDisplayAck {
                monitor_id: 0,
                actual_width: 0,
                actual_height: 0,
                actual_refresh_mhz: 0,
                error: Some("PERM_EXTENDED_DISPLAY not granted".into()),
            },
        ];
        let mut buf = Vec::new();
        for ev in &events {
            let rec = ev.encode().unwrap();
            assert_eq!(usize::from(rec[0]), usize::from(ev.kind()));
            let declared = usize::from(u16::from_le_bytes([rec[1], rec[2]]));
            assert_eq!(declared, rec.len() - 3);
            buf.extend_from_slice(&rec);
        }
        // Framing parser (mirrored in Kotlin) walks records without losing bytes.
        let mut pos = 0;
        let mut count = 0;
        while pos < buf.len() {
            let len = usize::from(u16::from_le_bytes([buf[pos + 1], buf[pos + 2]]));
            pos += 3 + len;
            count += 1;
        }
        assert_eq!(pos, buf.len());
        assert_eq!(count, events.len());
        // UTF-8 string payload of the Clipboard event is present verbatim.
        let needle = "Tiếng Việt".as_bytes();
        assert!(buf.windows(needle.len()).any(|w| w == needle));
    }

    #[test]
    fn compact_input_events_match_kotlin_layout_and_roundtrip() {
        let events = vec![
            proto::InputEvent::PointerMoveNormalized {
                monitor_id: 2,
                u: 0.5,
                v: 0.25,
            },
            proto::InputEvent::PointerButton {
                button: proto::PointerButton::Right,
                pressed: true,
            },
            proto::InputEvent::Scroll { dx: 0.0, dy: -1.5 },
            proto::InputEvent::Touch {
                id: 3,
                phase: proto::TouchPhase::Move,
                monitor_id: 1,
                u: 0.1,
                v: 0.9,
            },
            proto::InputEvent::RawKey {
                scancode: 0x06,
                pressed: true,
                modifiers: proto::Modifiers {
                    ctrl: true,
                    alt: false,
                    shift: true,
                    meta: false,
                },
            },
            proto::InputEvent::Ime(proto::ImeEvent::Preedit {
                text: "Tiế".into(),
                cursor: 3,
            }),
            proto::InputEvent::Ime(proto::ImeEvent::Commit {
                text: "ếng Việt".into(),
            }),
            proto::InputEvent::Ime(proto::ImeEvent::DeleteBackward { count: 2 }),
            proto::InputEvent::Ime(proto::ImeEvent::EditorAction(proto::EditorAction::Enter)),
        ];
        let mut encoded = Vec::new();
        encode_input_events(&events, &mut encoded).unwrap();
        assert_eq!(decode_input_events(&encoded).unwrap(), events);

        // Byte-exact layout pin (Kotlin InputEventEncoder must produce this).
        let single = vec![proto::InputEvent::PointerButton {
            button: proto::PointerButton::Left,
            pressed: true,
        }];
        let mut bytes = Vec::new();
        encode_input_events(&single, &mut bytes).unwrap();
        assert_eq!(bytes, vec![IN_POINTER_BUTTON, 0, 1]);
    }

    #[test]
    fn input_batch_event_roundtrips_through_envelope() {
        let ev = Event::InputBatch {
            seq: 11,
            events: vec![
                proto::InputEvent::Touch {
                    id: 1,
                    phase: proto::TouchPhase::Down,
                    monitor_id: 1,
                    u: 0.5,
                    v: 0.5,
                },
                proto::InputEvent::Ime(proto::ImeEvent::Commit {
                    text: "Tiếng Việt có dấu ă â đ ê ô ơ ư".into(),
                }),
            ],
        };
        let rec = ev.encode().unwrap();
        assert_eq!(rec[0], EV_INPUT_BATCH);
        let payload = &rec[3..];
        let seq = u64::from_le_bytes(payload[..8].try_into().unwrap());
        let count = u16::from_le_bytes(payload[8..10].try_into().unwrap());
        assert_eq!(seq, 11);
        assert_eq!(count, 2);
        let decoded = decode_input_events(&payload[10..]).unwrap();
        assert_eq!(decoded.len(), 2);
    }

    #[test]
    fn malformed_input_bytes_are_rejected_not_panicking() {
        assert_eq!(decode_input_events(&[]).unwrap(), Vec::new());
        assert_eq!(decode_input_events(&[99]), Err(CodecError::InvalidTag(99)));
        assert_eq!(decode_input_events(&[IN_POINTER_MOVE, 1]), Err(CodecError::Truncated));
    }
}
