//! Media pipeline primitives for Rustmote: Annex-B H.264 framing, MTU-aware
//! packetization with systematic Reed-Solomon / single-parity (XOR) FEC for IDR
//! keyframes, epoch-aware frame reassembly with rate-limited PLI, and AIMD
//! bitrate control.

pub mod audio_codec;
pub mod audio_jitter;
pub mod audio_packet;
pub mod bitrate;
pub mod fec;
pub mod h264_nal;
pub mod packetizer;
pub mod reassembler;
#[cfg(target_os = "windows")]
pub mod win_decode;

pub use bitrate::{BitrateController, BitrateDecision, BitrateFeedback, LinkProfile};
pub use fec::{FecMeta, FecMode};
pub use h264_nal::{SpsPpsCache, is_keyframe, join_annex_b, nal_unit_type, split_annex_b};
pub use packetizer::{PacketizedDatagram, VideoPacketizer};
pub use reassembler::{
    AssembledFrame, DropReason, FrameReassembler, PliEvent, PushOutcome, ReassemblerConfig,
};
#[cfg(target_os = "windows")]
pub use win_decode::{DecodeConfig, DecodeStats, DecoderKind, WinH264Decoder};

use thiserror::Error;

#[derive(Debug, Error)]
pub enum MediaError {
    #[error("empty H.264 access unit")]
    EmptyAccessUnit,
    #[error("frame too large for the datagram protocol")]
    FrameTooLarge,
    #[error("MTU too small for datagram header plus payload")]
    MtuTooSmall,
    #[error("invalid FEC parameters: {0}")]
    InvalidFec(&'static str),
    #[error("FEC coding failed: {0}")]
    Fec(String),
    #[error("invalid datagram: {0}")]
    InvalidDatagram(&'static str),
    #[error("wire protocol error: {0}")]
    Proto(#[from] rustmote_proto::ProtoError),
    #[error("decode failed: {0}")]
    Decode(String),
}
