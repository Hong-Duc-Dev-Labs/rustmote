use bytes::Bytes;

use crate::ProtoError;

/// Fixed little-endian datagram header length.
pub const DATAGRAM_HEADER_LEN: usize = 20;
/// Wire-reserved audio datagram kind (v1.1 system audio; rejected/ignored by v1 sessions).
pub const AUDIO_RESERVED_KIND: u8 = 5;
pub const FLAG_IDR: u8 = 1 << 0;
pub const FLAG_HAS_SPS_PPS: u8 = 1 << 1;
pub const FLAG_END_OF_FRAME: u8 = 1 << 2;
const FLAG_KNOWN_MASK: u8 = FLAG_IDR | FLAG_HAS_SPS_PPS | FLAG_END_OF_FRAME;
const MAX_DATAGRAM_BYTES: usize = u16::MAX as usize;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum DatagramKind {
    VideoChunk = 1,
    VideoFec = 2,
    CursorPos = 3,
    CursorShape = 4,
    AudioReserved = 5,
}

impl DatagramKind {
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    pub fn from_u8(value: u8) -> Result<Self, ProtoError> {
        match value {
            1 => Ok(Self::VideoChunk),
            2 => Ok(Self::VideoFec),
            3 => Ok(Self::CursorPos),
            4 => Ok(Self::CursorShape),
            5 => Ok(Self::AudioReserved),
            other => Err(ProtoError::UnknownKind(other)),
        }
    }

    /// Reserved wire kind that v1 receivers must not treat as media.
    #[must_use]
    pub const fn is_reserved_v1(self) -> bool {
        matches!(self, Self::AudioReserved)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DatagramFlags(u8);

impl DatagramFlags {
    pub const EMPTY: Self = Self(0);
    pub const IDR: Self = Self(FLAG_IDR);
    pub const HAS_SPS_PPS: Self = Self(FLAG_HAS_SPS_PPS);
    pub const END_OF_FRAME: Self = Self(FLAG_END_OF_FRAME);

    #[must_use]
    pub const fn from_bits(bits: u8) -> Result<Self, ProtoError> {
        if bits & !FLAG_KNOWN_MASK != 0 {
            Err(ProtoError::InvalidDatagram("unknown datagram flag bits"))
        } else {
            Ok(Self(bits))
        }
    }

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[must_use]
    pub const fn is_idr(self) -> bool {
        self.0 & FLAG_IDR != 0
    }

    #[must_use]
    pub const fn has_sps_pps(self) -> bool {
        self.0 & FLAG_HAS_SPS_PPS != 0
    }

    #[must_use]
    pub const fn is_end_of_frame(self) -> bool {
        self.0 & FLAG_END_OF_FRAME != 0
    }
}

/// 20-byte fixed wire header for unreliable QUIC datagrams.
///
/// Layout (little-endian):
/// `[0] kind | [1] monitor_id | [2] flags | [3] stream_gen | [4..8] frame_id |
///  [8..10] chunk_idx | [10..12] chunk_count | [12..20] capture_ts_us`
///
/// Chunk semantics:
/// - `VideoChunk`: `chunk_idx` in `0..data_count`, `chunk_count == data_count`.
/// - `VideoFec`: `chunk_idx` is the parity index in `0..parity_count`,
///   `chunk_count == data_count + parity_count`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct DatagramHeader {
    pub kind: DatagramKind,
    pub monitor_id: u8,
    pub flags: DatagramFlags,
    /// Monotonic encode epoch; incremented on resolution/rotation/monitor switch.
    pub stream_gen: u8,
    pub frame_id: u32,
    pub chunk_idx: u16,
    pub chunk_count: u16,
    pub capture_ts_us: u64,
}

impl DatagramHeader {
    pub const LEN: usize = DATAGRAM_HEADER_LEN;

    pub fn validate(&self) -> Result<(), ProtoError> {
        if self.chunk_count == 0 {
            return Err(ProtoError::InvalidDatagram("chunk_count must be non-zero"));
        }
        match self.kind {
            DatagramKind::VideoChunk | DatagramKind::VideoFec => {
                if self.chunk_idx >= self.chunk_count {
                    return Err(ProtoError::InvalidDatagram("chunk_idx >= chunk_count"));
                }
            }
            DatagramKind::CursorPos
            | DatagramKind::CursorShape
            | DatagramKind::AudioReserved => {}
        }
        Ok(())
    }

    pub fn encode_into(&self, out: &mut [u8; DATAGRAM_HEADER_LEN]) -> Result<(), ProtoError> {
        self.validate()?;
        out[0] = self.kind.as_u8();
        out[1] = self.monitor_id;
        out[2] = self.flags.bits();
        out[3] = self.stream_gen;
        out[4..8].copy_from_slice(&self.frame_id.to_le_bytes());
        out[8..10].copy_from_slice(&self.chunk_idx.to_le_bytes());
        out[10..12].copy_from_slice(&self.chunk_count.to_le_bytes());
        out[12..20].copy_from_slice(&self.capture_ts_us.to_le_bytes());
        Ok(())
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() < DATAGRAM_HEADER_LEN {
            return Err(ProtoError::Truncated);
        }
        let kind = DatagramKind::from_u8(bytes[0])?;
        let flags = DatagramFlags::from_bits(bytes[2])?;
        let header = Self {
            kind,
            monitor_id: bytes[1],
            flags,
            stream_gen: bytes[3],
            frame_id: u32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]),
            chunk_idx: u16::from_le_bytes([bytes[8], bytes[9]]),
            chunk_count: u16::from_le_bytes([bytes[10], bytes[11]]),
            capture_ts_us: u64::from_le_bytes([
                bytes[12], bytes[13], bytes[14], bytes[15], bytes[16], bytes[17], bytes[18],
                bytes[19],
            ]),
        };
        header.validate()?;
        Ok(header)
    }
}

/// Zero-copy view of a received datagram: fixed header plus `Bytes` payload slice.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Datagram {
    pub header: DatagramHeader,
    pub payload: Bytes,
}

impl Datagram {
    /// Parse without copying the payload; the returned slice shares `bytes`'s allocation.
    pub fn parse(bytes: Bytes) -> Result<Self, ProtoError> {
        if bytes.len() < DATAGRAM_HEADER_LEN {
            return Err(ProtoError::Truncated);
        }
        if bytes.len() > MAX_DATAGRAM_BYTES {
            return Err(ProtoError::InvalidDatagram("datagram exceeds 65535 bytes"));
        }
        let header = DatagramHeader::decode(&bytes[..DATAGRAM_HEADER_LEN])?;
        let payload = bytes.slice(DATAGRAM_HEADER_LEN..);
        Ok(Self { header, payload })
    }

    pub fn encode(header: &DatagramHeader, payload: &[u8]) -> Result<Bytes, ProtoError> {
        let total = DATAGRAM_HEADER_LEN + payload.len();
        if total > MAX_DATAGRAM_BYTES {
            return Err(ProtoError::InvalidDatagram("datagram exceeds 65535 bytes"));
        }
        let mut header_bytes = [0u8; DATAGRAM_HEADER_LEN];
        header.encode_into(&mut header_bytes)?;
        let mut out = vec![0u8; total];
        out[..DATAGRAM_HEADER_LEN].copy_from_slice(&header_bytes);
        out[DATAGRAM_HEADER_LEN..].copy_from_slice(payload);
        Ok(Bytes::from(out))
    }

    pub fn into_encoded(self) -> Result<Bytes, ProtoError> {
        let Self { header, payload } = self;
        Self::encode(&header, &payload)
    }
}

/// 8-byte payload for `DatagramKind::CursorPos` (normalized `[0..1]` coordinates).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CursorPosPayload {
    pub x_norm: f32,
    pub y_norm: f32,
}

impl CursorPosPayload {
    pub const LEN: usize = 8;

    pub fn encode(&self) -> Result<[u8; Self::LEN], ProtoError> {
        if !self.x_norm.is_finite() || !self.y_norm.is_finite() {
            return Err(ProtoError::InvalidDatagram("cursor coordinates must be finite"));
        }
        let mut out = [0u8; Self::LEN];
        out[..4].copy_from_slice(&self.x_norm.to_le_bytes());
        out[4..].copy_from_slice(&self.y_norm.to_le_bytes());
        Ok(out)
    }

    pub fn decode(bytes: &[u8]) -> Result<Self, ProtoError> {
        if bytes.len() != Self::LEN {
            return Err(ProtoError::InvalidDatagram("cursor pos payload must be 8 bytes"));
        }
        let x_norm = f32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
        let y_norm = f32::from_le_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
        if !x_norm.is_finite() || !y_norm.is_finite() {
            return Err(ProtoError::InvalidDatagram("cursor coordinates must be finite"));
        }
        Ok(Self { x_norm, y_norm })
    }
}

/// Serde helpers for byte arrays used by pairing payloads (hex text in JSON).
pub mod hex_bytes {
    use serde::{Deserialize, Deserializer, Serializer};

    pub fn serialize<S: Serializer>(bytes: &[u8], serializer: S) -> Result<S::Ok, S::Error> {
        let mut out = String::with_capacity(bytes.len() * 2);
        for byte in bytes {
            use std::fmt::Write;
            let _ = write!(out, "{byte:02x}");
        }
        serializer.serialize_str(&out)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Vec<u8>, D::Error> {
        let text = String::deserialize(deserializer)?;
        decode_hex(&text).map_err(serde::de::Error::custom)
    }

    pub fn decode_hex(text: &str) -> Result<Vec<u8>, &'static str> {
        if text.len() % 2 != 0 {
            return Err("hex string must have even length");
        }
        let bytes = text.as_bytes();
        let mut out = Vec::with_capacity(bytes.len() / 2);
        for pair in bytes.chunks_exact(2) {
            let hi = hex_nibble(pair[0]).ok_or("invalid hex digit")?;
            let lo = hex_nibble(pair[1]).ok_or("invalid hex digit")?;
            out.push((hi << 4) | lo);
        }
        Ok(out)
    }

    fn hex_nibble(byte: u8) -> Option<u8> {
        match byte {
            b'0'..=b'9' => Some(byte - b'0'),
            b'a'..=b'f' => Some(byte - b'a' + 10),
            b'A'..=b'F' => Some(byte - b'A' + 10),
            _ => None,
        }
    }
}
