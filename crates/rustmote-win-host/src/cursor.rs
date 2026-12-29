//! Hardware cursor separation: shape hashing/dedup and tiny position datagrams.
//!
//! `CursorShape` packets carry the raw DXGI pointer shape (`MONOCHROME`,
//! `COLOR`, or `MASKED_COLOR`) in a versioned payload and are sent only when
//! the BLAKE3 shape hash changes. `CursorPos` packets carry normalized `(u, v)`
//! in the 8-byte `CursorPosPayload`; the header carries `monitor_id`,
//! `stream_gen`, `frame_id = shape_hash`, and `chunk_idx = visible as u16`
//! (`chunk_count` is fixed to 1 for cursor datagrams).

use bytes::Bytes;
use rustmote_core::RectPx;
use rustmote_proto::{
    CursorPosPayload, DATAGRAM_HEADER_LEN, DatagramFlags, DatagramHeader, DatagramKind, Datagram,
};

use crate::error::HostError;

/// Version byte for the `CursorShape` payload.
pub const CURSOR_SHAPE_PAYLOAD_VERSION: u8 = 1;
/// Fixed header length of the `CursorShape` payload (bitmap follows).
pub const CURSOR_SHAPE_HEADER_LEN: usize = 16;
/// Maximum raw pointer bitmap accepted from the capture path (256 KiB).
pub const MAX_CURSOR_BITMAP_BYTES: usize = 256 * 1024;
/// Maximum cursor width/height accepted from the wire (defends the viewer
/// against giant allocations and wgpu texture-dimension panics).
pub const MAX_CURSOR_DIMENSION: u32 = 512;

/// Raw hardware cursor bitmap plus metadata, matching `DXGI_OUTDUPL_POINTER_SHAPE_INFO`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorShape {
    /// DXGI pointer shape type: 1 = monochrome, 2 = color, 4 = masked color.
    pub shape_type: u32,
    pub width: u32,
    pub height: u32,
    pub pitch: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub bitmap: Vec<u8>,
    /// 32-bit BLAKE3 shape hash (never zero).
    pub hash: u32,
}

/// Compute the BLAKE3-derived 32-bit cursor shape hash (never zero).
#[must_use]
pub fn hash_cursor_shape(
    shape_type: u32,
    width: u32,
    height: u32,
    pitch: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    bitmap: &[u8],
) -> u32 {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rustmote-cursor-shape-v1");
    hasher.update(&shape_type.to_le_bytes());
    hasher.update(&width.to_le_bytes());
    hasher.update(&height.to_le_bytes());
    hasher.update(&pitch.to_le_bytes());
    hasher.update(&hotspot_x.to_le_bytes());
    hasher.update(&hotspot_y.to_le_bytes());
    hasher.update(&(bitmap.len() as u64).to_le_bytes());
    hasher.update(bitmap);
    let hash = hasher.finalize();
    let value = u32::from_le_bytes([hash.as_bytes()[0], hash.as_bytes()[1], hash.as_bytes()[2], hash.as_bytes()[3]]);
    if value == 0 { 1 } else { value }
}

impl CursorShape {
    pub fn new(
        shape_type: u32,
        width: u32,
        height: u32,
        pitch: u32,
        hotspot_x: i32,
        hotspot_y: i32,
        bitmap: Vec<u8>,
    ) -> Result<Self, HostError> {
        if !matches!(shape_type, 1 | 2 | 4) {
            return Err(HostError::Capture(format!(
                "unsupported cursor shape type {shape_type}"
            )));
        }
        if width == 0
            || height == 0
            || width > MAX_CURSOR_DIMENSION
            || height > MAX_CURSOR_DIMENSION
            || pitch == 0
            || pitch > u32::from(u16::MAX)
        {
            return Err(HostError::Capture(format!(
                "invalid cursor shape dimensions {width}x{height} pitch {pitch}"
            )));
        }
        let required_row_bytes = match shape_type {
            // 1bpp masks: ceil(width / 8) bytes per row.
            1 => width.div_ceil(8),
            // 32bpp BGRA / masked color.
            _ => width
                .checked_mul(4)
                .ok_or_else(|| HostError::Capture("cursor row size overflow".into()))?,
        };
        if pitch < required_row_bytes {
            return Err(HostError::Capture(format!(
                "cursor pitch {pitch} smaller than required {required_row_bytes} bytes for width {width}"
            )));
        }
        if i16::try_from(hotspot_x).is_err() || i16::try_from(hotspot_y).is_err() {
            return Err(HostError::Capture(format!(
                "cursor hotspot out of range: ({hotspot_x}, {hotspot_y})"
            )));
        }
        // Monochrome shapes carry an AND mask followed by an XOR mask, each
        // `pitch * height` bytes (height is the actual cursor height).
        let masks = if shape_type == 1 { 2usize } else { 1usize };
        let minimum_bytes = (pitch as usize)
            .checked_mul(height as usize)
            .and_then(|bytes| bytes.checked_mul(masks))
            .ok_or_else(|| HostError::Capture("cursor bitmap size overflow".into()))?;
        if bitmap.len() < minimum_bytes {
            return Err(HostError::Capture(format!(
                "cursor bitmap truncated: {} < {minimum_bytes}",
                bitmap.len()
            )));
        }
        if bitmap.len() > MAX_CURSOR_BITMAP_BYTES {
            return Err(HostError::Capture(format!(
                "cursor bitmap too large: {} bytes",
                bitmap.len()
            )));
        }
        let hash = hash_cursor_shape(shape_type, width, height, pitch, hotspot_x, hotspot_y, &bitmap);
        Ok(Self {
            shape_type,
            width,
            height,
            pitch,
            hotspot_x,
            hotspot_y,
            bitmap,
            hash,
        })
    }

    /// Encode the versioned `CursorShape` payload (header + raw bitmap).
    pub fn encode_payload(&self) -> Result<Bytes, HostError> {
        let mut out = Vec::with_capacity(CURSOR_SHAPE_HEADER_LEN + self.bitmap.len());
        out.push(CURSOR_SHAPE_PAYLOAD_VERSION);
        out.push(u8::try_from(self.shape_type).map_err(|_| {
            HostError::Capture(format!("cursor shape type out of range: {}", self.shape_type))
        })?);
        out.extend_from_slice(&[0, 0]);
        let hotspot_x = i16::try_from(self.hotspot_x)
            .map_err(|_| HostError::Capture(format!("cursor hotspot x out of range: {}", self.hotspot_x)))?;
        let hotspot_y = i16::try_from(self.hotspot_y)
            .map_err(|_| HostError::Capture(format!("cursor hotspot y out of range: {}", self.hotspot_y)))?;
        out.extend_from_slice(&hotspot_x.to_le_bytes());
        out.extend_from_slice(&hotspot_y.to_le_bytes());
        out.extend_from_slice(
            &u16::try_from(self.width)
                .map_err(|_| HostError::Capture("cursor width out of range".into()))?
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u16::try_from(self.height)
                .map_err(|_| HostError::Capture("cursor height out of range".into()))?
                .to_le_bytes(),
        );
        out.extend_from_slice(
            &u16::try_from(self.pitch)
                .map_err(|_| HostError::Capture("cursor pitch out of range".into()))?
                .to_le_bytes(),
        );
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&self.bitmap);
        Ok(Bytes::from(out))
    }

    /// Decode a `CursorShape` payload and verify its recomputed hash.
    pub fn decode_payload(payload: &[u8]) -> Result<Self, HostError> {
        if payload.len() < CURSOR_SHAPE_HEADER_LEN {
            return Err(HostError::Capture("truncated cursor shape payload".into()));
        }
        if payload[0] != CURSOR_SHAPE_PAYLOAD_VERSION {
            return Err(HostError::Capture(format!(
                "unsupported cursor shape payload version {}",
                payload[0]
            )));
        }
        let shape_type = u32::from(payload[1]);
        let hotspot_x = i32::from(i16::from_le_bytes([payload[4], payload[5]]));
        let hotspot_y = i32::from(i16::from_le_bytes([payload[6], payload[7]]));
        let width = u32::from(u16::from_le_bytes([payload[8], payload[9]]));
        let height = u32::from(u16::from_le_bytes([payload[10], payload[11]]));
        let pitch = u32::from(u16::from_le_bytes([payload[12], payload[13]]));
        let bitmap = payload[CURSOR_SHAPE_HEADER_LEN..].to_vec();
        Self::new(shape_type, width, height, pitch, hotspot_x, hotspot_y, bitmap)
    }
}

/// One cursor datagram ready to be sent through a [`crate::DatagramSink`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorDatagram {
    pub header: DatagramHeader,
    pub payload: Bytes,
}

impl CursorDatagram {
    /// Encode the fixed 20-byte header plus payload for the wire.
    pub fn encode(&self) -> Result<Bytes, HostError> {
        Ok(Datagram::encode(&self.header, &self.payload)?)
    }
}

/// Per-monitor cursor state machine: shape dedup, position dedup, shape-hash
/// propagation, and stream-generation resets.
pub struct CursorTracker {
    monitor_id: u8,
    bounds: RectPx,
    stream_gen: u8,
    last_shape: Option<CursorShape>,
    last_pos: Option<(bool, u32, u32)>,
}

impl CursorTracker {
    #[must_use]
    pub fn new(monitor_id: u8, bounds: RectPx, stream_gen: u8) -> Self {
        Self {
            monitor_id,
            bounds,
            stream_gen,
            last_shape: None,
            last_pos: None,
        }
    }

    /// Update monitor geometry (e.g. after a topology change).
    pub fn set_bounds(&mut self, bounds: RectPx) {
        self.bounds = bounds;
        self.last_pos = None;
    }

    #[must_use]
    pub fn shape_hash(&self) -> u32 {
        self.last_shape.as_ref().map_or(0, |s| s.hash)
    }

    fn shape_datagrams(
        &self,
        shape: &CursorShape,
        stream_gen: u8,
        capture_ts_us: u64,
        mtu_bytes: usize,
    ) -> Vec<CursorDatagram> {
        let payload = match shape.encode_payload() {
            Ok(payload) => payload,
            Err(err) => {
                tracing::warn!(error = %err, "cursor shape encode failed");
                return Vec::new();
            }
        };
        let max_payload = mtu_bytes
            .max(DATAGRAM_HEADER_LEN)
            .saturating_sub(DATAGRAM_HEADER_LEN)
            .max(1);
        let chunk_count = payload.len().div_ceil(max_payload).max(1);
        let Ok(chunk_count_u16) = u16::try_from(chunk_count) else {
            tracing::warn!(chunk_count, "cursor shape requires too many chunks");
            return Vec::new();
        };
        let mut out = Vec::with_capacity(chunk_count);
        for index in 0..chunk_count {
            let start = index * max_payload;
            let end = (start + max_payload).min(payload.len());
            out.push(CursorDatagram {
                header: DatagramHeader {
                    kind: DatagramKind::CursorShape,
                    monitor_id: self.monitor_id,
                    flags: DatagramFlags::EMPTY,
                    stream_gen,
                    frame_id: shape.hash,
                    chunk_idx: index as u16,
                    chunk_count: chunk_count_u16,
                    capture_ts_us,
                },
                payload: payload.slice(start..end),
            });
        }
        out
    }

    fn pos_datagram(
        &self,
        stream_gen: u8,
        capture_ts_us: u64,
        visible: bool,
        u: f32,
        v: f32,
    ) -> CursorDatagram {
        let payload = CursorPosPayload {
            x_norm: u,
            y_norm: v,
        }
        .encode()
        .map(|arr| Bytes::copy_from_slice(&arr))
        .unwrap_or_default();
        CursorDatagram {
            header: DatagramHeader {
                kind: DatagramKind::CursorPos,
                monitor_id: self.monitor_id,
                flags: DatagramFlags::EMPTY,
                stream_gen,
                frame_id: self.shape_hash(),
                chunk_idx: u16::from(visible),
                chunk_count: 1,
                capture_ts_us,
            },
            payload,
        }
    }

    /// Re-emit cached shape and position datagrams (e.g. for a new subscriber)
    /// chunked to the current MTU.
    #[must_use]
    pub fn resend_current(
        &self,
        stream_gen: u8,
        capture_ts_us: u64,
        mtu_bytes: usize,
    ) -> Vec<CursorDatagram> {
        let mut out = Vec::new();
        if let Some(shape) = &self.last_shape {
            out.extend(self.shape_datagrams(shape, stream_gen, capture_ts_us, mtu_bytes));
        }
        if let Some((visible, u_bits, v_bits)) = self.last_pos {
            out.push(self.pos_datagram(
                stream_gen,
                capture_ts_us,
                visible,
                f32::from_bits(u_bits),
                f32::from_bits(v_bits),
            ));
        }
        out
    }

    /// Feed one pointer update from the capture layer.
    ///
    /// `shape` is `Some` only when the compositor delivered a new pointer shape.
    /// `position` is in virtual-desktop physical pixels and is normalized against
    /// the monitor bounds stored in the tracker.
    pub fn on_pointer_update(
        &mut self,
        stream_gen: u8,
        capture_ts_us: u64,
        shape: Option<&CursorShape>,
        position: (i32, i32),
        visible: bool,
        mtu_bytes: usize,
    ) -> Vec<CursorDatagram> {
        let mut out = Vec::new();
        let mut epoch_changed = false;
        if self.stream_gen != stream_gen {
            self.stream_gen = stream_gen;
            self.last_pos = None;
            epoch_changed = true;
        }

        let mut shape_changed = false;
        if let Some(new_shape) = shape {
            let differs = self
                .last_shape
                .as_ref()
                .is_none_or(|old| old.hash != new_shape.hash || old.bitmap != new_shape.bitmap);
            if differs {
                self.last_shape = Some(new_shape.clone());
                shape_changed = true;
            }
        }
        let resend_shape = shape_changed || (epoch_changed && self.last_shape.is_some());
        if resend_shape && let Some(shape) = &self.last_shape {
            out.extend(self.shape_datagrams(shape, self.stream_gen, capture_ts_us, mtu_bytes));
        }

        let (u, v) = self.bounds.normalize(position.0, position.1).unwrap_or((0.0, 0.0));
        let pos_state = (visible, u.to_bits(), v.to_bits());
        if self.last_pos != Some(pos_state) || resend_shape {
            self.last_pos = Some(pos_state);
            out.push(self.pos_datagram(self.stream_gen, capture_ts_us, visible, u, v));
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bounds() -> RectPx {
        RectPx {
            x: 0,
            y: 0,
            width: 1920,
            height: 1080,
        }
    }

    fn shape(bitmap: &[u8]) -> CursorShape {
        let mut padded = bitmap.to_vec();
        padded.resize(16, 0);
        CursorShape::new(2, 2, 2, 8, 1, 1, padded).unwrap()
    }

    #[test]
    fn shape_hash_is_stable_and_content_sensitive() {
        let a = hash_cursor_shape(2, 32, 32, 128, 1, 1, &[1, 2, 3, 4]);
        let b = hash_cursor_shape(2, 32, 32, 128, 1, 1, &[1, 2, 3, 4]);
        let c = hash_cursor_shape(2, 32, 32, 128, 1, 1, &[1, 2, 3, 5]);
        let d = hash_cursor_shape(1, 32, 64, 4, 1, 1, &[1, 2, 3, 4]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(a, d);
        assert_ne!(a, 0);
    }

    #[test]
    fn payload_round_trip() {
        let s = CursorShape::new(1, 32, 32, 4, 3, 7, vec![0xAA; 256]).unwrap();
        let payload = s.encode_payload().unwrap();
        let decoded = CursorShape::decode_payload(&payload).unwrap();
        assert_eq!(decoded, s);
        assert_eq!(decoded.hash, s.hash);
    }

    #[test]
    fn tracker_dedups_shape_and_position() {
        let mut tracker = CursorTracker::new(1, bounds(), 3);
        let s = shape(&[9, 8, 7, 6]);
        let first = tracker.on_pointer_update(3, 100, Some(&s), (960, 540), true, 1150);
        assert_eq!(first.len(), 2);
        assert_eq!(first[0].header.kind, DatagramKind::CursorShape);
        assert_eq!(first[0].header.frame_id, s.hash);
        assert_eq!(first[1].header.kind, DatagramKind::CursorPos);
        assert_eq!(first[1].header.frame_id, s.hash);
        assert_eq!(first[1].header.chunk_idx, 1);
        assert_eq!(first[1].header.monitor_id, 1);
        assert_eq!(first[1].header.stream_gen, 3);
        let pos = CursorPosPayload::decode(&first[1].payload).unwrap();
        assert!((pos.x_norm - 0.5).abs() < 0.001);
        assert!((pos.y_norm - 0.5).abs() < 0.001);

        // Same frame data again: nothing emitted.
        let repeat = tracker.on_pointer_update(3, 200, None, (960, 540), true, 1150);
        assert!(repeat.is_empty());

        // Cursor move without a shape change emits only CursorPos.
        let moved = tracker.on_pointer_update(3, 300, None, (0, 1079), true, 1150);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].header.kind, DatagramKind::CursorPos);
        assert_eq!(
            CursorPosPayload::decode(&moved[0].payload).unwrap().x_norm,
            0.0
        );

        // New shape emits shape + pos.
        let s2 = shape(&[1, 1, 2, 2]);
        let changed = tracker.on_pointer_update(3, 400, Some(&s2), (0, 1079), true, 1150);
        assert_eq!(changed.len(), 2);
        assert_eq!(changed[0].header.frame_id, s2.hash);
        assert_eq!(changed[1].header.frame_id, s2.hash);

        // Hidden flag travels in chunk_idx.
        let hidden = tracker.on_pointer_update(3, 500, None, (100, 100), false, 1150);
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].header.chunk_idx, 0);
    }

    #[test]
    fn tracker_resends_state_on_new_stream_gen() {
        let mut tracker = CursorTracker::new(0, bounds(), 1);
        let s = shape(&[4, 4, 4, 4]);
        let _ = tracker.on_pointer_update(1, 10, Some(&s), (10, 10), true, 1150);
        let reset = tracker.on_pointer_update(2, 20, None, (10, 10), true, 1150);
        assert_eq!(reset.len(), 2);
        assert!(reset.iter().all(|d| d.header.stream_gen == 2));
        assert_eq!(reset[0].header.kind, DatagramKind::CursorShape);
    }

    #[test]
    fn bounds_change_forces_position_refresh() {
        let mut tracker = CursorTracker::new(2, bounds(), 1);
        let _ = tracker.on_pointer_update(1, 10, None, (1920, 0), true, 1150);
        tracker.set_bounds(RectPx {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        });
        let updates = tracker.on_pointer_update(1, 20, None, (1920, 0), true, 1150);
        assert_eq!(updates.len(), 1);
        let pos = CursorPosPayload::decode(&updates[0].payload).unwrap();
        assert_eq!(pos.x_norm, 0.0);
    }

    #[test]
    fn color_cursor_shape_is_chunked_to_mtu_and_reassembles() {
        let mut tracker = CursorTracker::new(0, bounds(), 1);
        let s = CursorShape::new(2, 32, 32, 128, 2, 3, vec![0xAB; 32 * 32 * 4]).unwrap();
        let mtu = 600usize;
        let updates =
            tracker.on_pointer_update(1, 100, Some(&s), (960, 540), true, mtu);
        let chunks: Vec<&CursorDatagram> = updates
            .iter()
            .filter(|d| d.header.kind == DatagramKind::CursorShape)
            .collect();
        assert!(chunks.len() > 1, "large cursor shape must be fragmented");
        let expected_chunks = chunks.len() as u16;
        let mut reassembled = Vec::new();
        for (index, chunk) in chunks.iter().enumerate() {
            assert_eq!(chunk.header.chunk_idx, index as u16);
            assert_eq!(chunk.header.chunk_count, expected_chunks);
            assert_eq!(chunk.header.frame_id, s.hash);
            let encoded = chunk.encode().unwrap();
            assert!(
                encoded.len() <= mtu,
                "cursor datagram {} bytes exceeds MTU {mtu}",
                encoded.len()
            );
            reassembled.extend_from_slice(&chunk.payload);
        }
        let decoded = CursorShape::decode_payload(&reassembled).unwrap();
        assert_eq!(decoded, s);

        // A small monochrome cursor still fits in a single chunk (AND + XOR masks).
        let small = CursorShape::new(1, 8, 4, 4, 0, 0, vec![0u8; 32]).unwrap();
        let single = tracker.on_pointer_update(1, 200, Some(&small), (960, 540), true, mtu);
        let shape_chunks: Vec<&CursorDatagram> = single
            .iter()
            .filter(|d| d.header.kind == DatagramKind::CursorShape)
            .collect();
        assert_eq!(shape_chunks.len(), 1);
        assert_eq!(shape_chunks[0].header.chunk_count, 1);
    }

    #[test]
    fn resend_current_emits_shape_and_position_at_live_mtu() {
        let mut tracker = CursorTracker::new(1, bounds(), 4);
        let s = CursorShape::new(2, 48, 48, 192, 1, 1, vec![7u8; 48 * 48 * 4]).unwrap();
        let _ = tracker.on_pointer_update(4, 10, Some(&s), (960, 540), true, 1150);
        let resent = tracker.resend_current(4, 20, 1150);
        assert!(
            resent
                .iter()
                .filter(|d| d.header.kind == DatagramKind::CursorShape)
                .count()
                > 1
        );
        assert!(
            resent
                .iter()
                .any(|d| d.header.kind == DatagramKind::CursorPos && d.header.chunk_idx == 1)
        );
        for datagram in &resent {
            assert!(DATAGRAM_HEADER_LEN + datagram.payload.len() <= 1150);
            assert!(datagram.encode().is_ok());
        }
    }

    #[test]
    fn cursor_shape_rejects_bad_hotspot_and_truncated_bitmap() {
        assert!(CursorShape::new(2, 4, 4, 16, 40_000, 0, vec![0; 64]).is_err());
        assert!(CursorShape::new(2, 4, 4, 16, 0, 0, vec![0; 63]).is_err());
    }

    #[test]
    fn cursor_shape_caps_dimensions_and_validates_pitch_and_masks() {
        // 65535x65535 with a tiny bitmap must never allocate ~17 GiB downstream.
        assert!(CursorShape::new(2, 65_535, 65_535, 1, 0, 0, vec![0u8; 1024]).is_err());
        assert!(CursorShape::new(2, 513, 4, 2052, 0, 0, vec![0u8; 513 * 4 * 4]).is_err());
        // Monochrome width 32 needs at least 4 pitch bytes per row.
        assert!(CursorShape::new(1, 32, 32, 1, 0, 0, vec![0u8; 64]).is_err());
        // Color width 32 needs at least 128 bytes per row.
        assert!(CursorShape::new(2, 32, 32, 64, 0, 0, vec![0u8; 32 * 64]).is_err());
        // Monochrome requires both AND and XOR masks (2 * pitch * height).
        assert!(CursorShape::new(1, 8, 4, 1, 0, 0, vec![0u8; 7]).is_err());
        assert!(CursorShape::new(1, 8, 4, 1, 0, 0, vec![0u8; 8]).is_ok());
        // 256x256 color at 1024 pitch fills the 256 KiB bitmap cap exactly.
        assert!(CursorShape::new(2, 256, 256, 1024, 0, 0, vec![0u8; 256 * 1024]).is_ok());
        // 512x512 color exceeds the bitmap cap and is rejected.
        assert!(CursorShape::new(2, 512, 512, 2048, 0, 0, vec![0u8; 512 * 2048]).is_err());
    }
}
