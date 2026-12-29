//! Borrowed TX headers and bounded zero-copy RX packets.

use bytes::Bytes;
use rustmote_proto::{AudioChannel, Datagram, DatagramFlags, DatagramHeader, DatagramKind};

/// A little receive headroom for other Opus encoders. Our sender caps at 600.
pub const MAX_PAYLOAD_BYTES: usize = 1000;

#[derive(Debug)]
pub struct AudioPacket {
    pub channel: AudioChannel,
    pub epoch: u8,
    pub sequence: u32,
    pub payload: Bytes,
}

impl AudioPacket {
    pub fn parse(datagram: Datagram) -> Option<Self> {
        let h = datagram.header;
        if h.kind != DatagramKind::Audio || h.validate().is_err()
            || !(1..=MAX_PAYLOAD_BYTES).contains(&datagram.payload.len())
        {
            return None;
        }
        let channel = match h.monitor_id {
            0 => AudioChannel::System,
            1 => AudioChannel::Mic,
            _ => return None,
        };
        Some(Self { channel, epoch: h.stream_gen, sequence: h.frame_id, payload: datagram.payload })
    }

    pub fn header(channel: AudioChannel, epoch: u8, sequence: u32, capture_ts_us: u64) -> DatagramHeader {
        DatagramHeader {
            kind: DatagramKind::Audio,
            monitor_id: channel as u8,
            flags: DatagramFlags::EMPTY,
            stream_gen: epoch,
            frame_id: sequence,
            chunk_idx: 0,
            chunk_count: 1,
            capture_ts_us,
        }
    }
}
