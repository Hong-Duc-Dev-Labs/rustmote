//! Versioned binary wire protocol for Rustmote: control messages and datagram headers.

pub mod capabilities;
pub mod control;
pub mod datagram;

pub use capabilities::HostCapabilities;
pub use control::{
    AudioChannel, ControlMsg, EditorAction, ImeEvent, InputEvent, MAX_CLIPBOARD_BYTES, MAX_CONTROL_FRAME,
    MAX_DIMENSION, MAX_IME_TEXT_BYTES, MAX_MONITORS, Modifiers, MonitorInfo, Orientation, OsKind,
    PROTO_VERSION, PointerButton, PositionHint, TouchPhase, decode_control, encode_control,
};
pub use datagram::{
    AUDIO_RESERVED_KIND, CursorPosPayload, DATAGRAM_HEADER_LEN, Datagram, DatagramFlags,
    DatagramHeader, DatagramKind,
};

use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum ProtoError {
    #[error("truncated frame or datagram")]
    Truncated,
    #[error("frame too large: {0} bytes")]
    FrameTooLarge(usize),
    #[error("unsupported protocol version: {0}")]
    UnsupportedVersion(u8),
    #[error("malformed message: {0}")]
    Malformed(&'static str),
    #[error("decode failed: {0}")]
    Decode(String),
    #[error("encode failed: {0}")]
    Encode(String),
    #[error("unknown datagram kind: {0}")]
    UnknownKind(u8),
    #[error("invalid datagram: {0}")]
    InvalidDatagram(&'static str),
}
