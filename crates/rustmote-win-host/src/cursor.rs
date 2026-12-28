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
    CursorPosPayload, DatagramFlags, DatagramHeader, DatagramKind, Datagram,
};

use crate::error::HostError;

/// Version byte for the `CursorShape` payload.
pub const CURSOR_SHAPE_PAYLOAD_VERSION: u8 = 1;
/// Fixed header length of the `CursorShape` payload (bitmap follows).
pub const CURSOR_SHAPE_HEADER_LEN: usize = 16;
/// Maximum raw pointer bitmap accepted from the capture path (256 KiB).
pub const MAX_CURSOR_BITMAP_BYTES: usize = 256 * 1024;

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
            || width > u32::from(u16::MAX)
            || height > u32::from(u16::MAX)
            || pitch > u32::from(u16::MAX)
        {
            return Err(HostError::Capture(format!(
                "invalid cursor shape dimensions {width}x{height} pitch {pitch}"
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
        out.push(u8::try_from(self.shape_type).unwrap_or(0));
        out.extend_from_slice(&[0, 0]);
        out.extend_from_slice(&i16::try_from(self.hotspot_x).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&i16::try_from(self.hotspot_y).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&u16::try_from(self.width).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&u16::try_from(self.height).unwrap_or(0).to_le_bytes());
        out.extend_from_slice(&u16::try_from(self.pitch).unwrap_or(0).to_le_bytes());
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
    updates_emitted: u64,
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
            updates_emitted: 0,
        }
    }

    /// Update monitor geometry (e.g. after a topology change).
    pub fn set_bounds(&mut self, bounds: RectPx) {
        self.bounds = bounds;
        self.last_pos = None;
    }

    /// Invalidate cached shape/position state when the stream epoch changes.
    pub fn set_stream_gen(&mut self, stream_gen: u8) {
        if self.stream_gen != stream_gen {
            self.stream_gen = stream_gen;
            self.last_pos = None;
        }
    }

    #[must_use]
    pub fn stream_gen(&self) -> u8 {
        self.stream_gen
    }

    #[must_use]
    pub fn shape_hash(&self) -> u32 {
        self.last_shape.as_ref().map_or(0, |s| s.hash)
    }

    #[must_use]
    pub fn updates_emitted(&self) -> u64 {
        self.updates_emitted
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
            let payload = shape.encode_payload().unwrap_or_default();
            out.push(CursorDatagram {
                header: DatagramHeader {
                    kind: DatagramKind::CursorShape,
                    monitor_id: self.monitor_id,
                    flags: DatagramFlags::EMPTY,
                    stream_gen: self.stream_gen,
                    frame_id: shape.hash,
                    chunk_idx: 0,
                    chunk_count: 1,
                    capture_ts_us,
                },
                payload,
            });
        }

        let (u, v) = self.bounds.normalize(position.0, position.1).unwrap_or((0.0, 0.0));
        let pos_state = (visible, u.to_bits(), v.to_bits());
        if self.last_pos != Some(pos_state) || resend_shape {
            self.last_pos = Some(pos_state);
            let payload = CursorPosPayload {
                x_norm: u,
                y_norm: v,
            }
            .encode()
            .map(|arr| Bytes::copy_from_slice(&arr))
            .unwrap_or_default();
            out.push(CursorDatagram {
                header: DatagramHeader {
                    kind: DatagramKind::CursorPos,
                    monitor_id: self.monitor_id,
                    flags: DatagramFlags::EMPTY,
                    stream_gen: self.stream_gen,
                    frame_id: self.shape_hash(),
                    chunk_idx: u16::from(visible),
                    chunk_count: 1,
                    capture_ts_us,
                },
                payload,
            });
        }

        self.updates_emitted += out.len() as u64;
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
        CursorShape::new(2, 2, 2, 8, 1, 1, bitmap.to_vec()).unwrap()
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
        let s = CursorShape::new(1, 32, 64, 4, 3, 7, vec![0xAA; 256]).unwrap();
        let payload = s.encode_payload().unwrap();
        let decoded = CursorShape::decode_payload(&payload).unwrap();
        assert_eq!(decoded, s);
        assert_eq!(decoded.hash, s.hash);
    }

    #[test]
    fn tracker_dedups_shape_and_position() {
        let mut tracker = CursorTracker::new(1, bounds(), 3);
        let s = shape(&[9, 8, 7, 6]);
        let first = tracker.on_pointer_update(3, 100, Some(&s), (960, 540), true);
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
        let repeat = tracker.on_pointer_update(3, 200, None, (960, 540), true);
        assert!(repeat.is_empty());

        // Cursor move without a shape change emits only CursorPos.
        let moved = tracker.on_pointer_update(3, 300, None, (0, 1079), true);
        assert_eq!(moved.len(), 1);
        assert_eq!(moved[0].header.kind, DatagramKind::CursorPos);
        assert_eq!(
            CursorPosPayload::decode(&moved[0].payload).unwrap().x_norm,
            0.0
        );

        // New shape emits shape + pos.
        let s2 = shape(&[1, 1, 2, 2]);
        let changed = tracker.on_pointer_update(3, 400, Some(&s2), (0, 1079), true);
        assert_eq!(changed.len(), 2);
        assert_eq!(changed[0].header.frame_id, s2.hash);
        assert_eq!(changed[1].header.frame_id, s2.hash);

        // Hidden flag travels in chunk_idx.
        let hidden = tracker.on_pointer_update(3, 500, None, (100, 100), false);
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].header.chunk_idx, 0);
    }

    #[test]
    fn tracker_resends_state_on_new_stream_gen() {
        let mut tracker = CursorTracker::new(0, bounds(), 1);
        let s = shape(&[4, 4, 4, 4]);
        let _ = tracker.on_pointer_update(1, 10, Some(&s), (10, 10), true);
        let reset = tracker.on_pointer_update(2, 20, None, (10, 10), true);
        assert_eq!(reset.len(), 2);
        assert!(reset.iter().all(|d| d.header.stream_gen == 2));
        assert_eq!(reset[0].header.kind, DatagramKind::CursorShape);
    }

    #[test]
    fn bounds_change_forces_position_refresh() {
        let mut tracker = CursorTracker::new(2, bounds(), 1);
        let _ = tracker.on_pointer_update(1, 10, None, (1920, 0), true);
        tracker.set_bounds(RectPx {
            x: 1920,
            y: 0,
            width: 1920,
            height: 1080,
        });
        let updates = tracker.on_pointer_update(1, 20, None, (1920, 0), true);
        assert_eq!(updates.len(), 1);
        let pos = CursorPosPayload::decode(&updates[0].payload).unwrap();
        assert_eq!(pos.x_norm, 0.0);
    }
}
