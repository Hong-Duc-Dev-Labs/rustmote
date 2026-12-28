//! MTU-aware H.264 access unit packetizer with IDR Reed-Solomon / XOR parity.

use bytes::Bytes;
use rustmote_proto::{
    DATAGRAM_HEADER_LEN, Datagram, DatagramFlags, DatagramHeader, DatagramKind, ProtoError,
};

use crate::MediaError;
use crate::fec::{FEC_META_LEN, FecMeta, FecMode, MAX_FEC_DATA_SHARDS, compute_parity};
use crate::h264_nal::{
    NAL_TYPE_PPS, NAL_TYPE_SPS, SpsPpsCache, is_keyframe, nal_unit_type, split_annex_b,
};

/// Default assumed QUIC datagram size before the connection reports its own.
pub const DEFAULT_MAX_DATAGRAM_SIZE: usize = 1150;
/// Hard upper clamp for chunk payload + header (cellular / relay MTU safety).
pub const HARD_MAX_DATAGRAM_SIZE: usize = 1150;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PacketizedDatagram {
    pub header: DatagramHeader,
    pub payload: Bytes,
}

impl PacketizedDatagram {
    pub fn encode(&self) -> Result<Bytes, ProtoError> {
        Datagram::encode(&self.header, &self.payload)
    }
}

/// Splits Annex-B H.264 access units into MTU-safe QUIC datagrams.
pub struct VideoPacketizer {
    max_datagram_size: usize,
    fec_mode: FecMode,
    sps_pps: SpsPpsCache,
}

impl Default for VideoPacketizer {
    fn default() -> Self {
        Self::new()
    }
}

impl VideoPacketizer {
    #[must_use]
    pub fn new() -> Self {
        Self {
            max_datagram_size: DEFAULT_MAX_DATAGRAM_SIZE,
            fec_mode: FecMode::Ratio(FecMode::DEFAULT_IDR_RATIO),
            sps_pps: SpsPpsCache::new(),
        }
    }

    /// Update the datagram budget from `conn.max_datagram_size()`.
    pub fn set_max_datagram_size(&mut self, max_datagram_size: usize) {
        self.max_datagram_size = max_datagram_size;
    }

    #[must_use]
    pub fn max_datagram_size(&self) -> usize {
        self.max_datagram_size
    }

    /// Effective chunk payload cap: `min(max_datagram_size, 1150) - 20`.
    #[must_use]
    pub fn payload_cap(&self) -> usize {
        self.max_datagram_size
            .min(HARD_MAX_DATAGRAM_SIZE)
            .saturating_sub(DATAGRAM_HEADER_LEN)
    }

    pub fn set_fec_mode(&mut self, mode: FecMode) {
        self.fec_mode = mode;
    }

    #[must_use]
    pub fn fec_mode(&self) -> FecMode {
        self.fec_mode
    }

    #[must_use]
    pub fn sps_pps_cache(&self) -> &SpsPpsCache {
        &self.sps_pps
    }

    /// Observe SPS/PPS NALs in an access unit that will not itself be
    /// packetized (for example a parameter-set-only encoder sample emitted
    /// before the first IDR). The cached parameter sets are prepended to later
    /// IDR access units that lack them in-band.
    pub fn observe_access_unit(&mut self, access_unit: &[u8]) {
        let nals = split_annex_b(access_unit);
        self.sps_pps.observe(&nals);
    }

    /// Packetize one Annex-B access unit.
    ///
    /// IDR access units are prefixed with cached SPS/PPS when the access unit
    /// does not carry them in-band, and get loss-dependent parity shards when
    /// `fec_mode` is enabled and the shard count fits GF(256).
    pub fn packetize_access_unit(
        &mut self,
        access_unit: &[u8],
        monitor_id: u8,
        stream_gen: u8,
        frame_id: u32,
        capture_ts_us: u64,
    ) -> Result<Vec<PacketizedDatagram>, MediaError> {
        let payload_cap = self.payload_cap();
        if payload_cap == 0 {
            return Err(MediaError::MtuTooSmall);
        }
        let nals = split_annex_b(access_unit);
        if nals.is_empty() {
            return Err(MediaError::EmptyAccessUnit);
        }
        self.sps_pps.observe(&nals);

        let idr = is_keyframe(&nals);
        let has_sps = nals
            .iter()
            .any(|nal| nal_unit_type(nal) == Some(NAL_TYPE_SPS));
        let has_pps = nals
            .iter()
            .any(|nal| nal_unit_type(nal) == Some(NAL_TYPE_PPS));
        let in_band_sps_pps = has_sps && has_pps;

        let mut flags = if idr {
            DatagramFlags::IDR
        } else {
            DatagramFlags::EMPTY
        };

        let frame_bytes: Vec<u8> = if idr && !in_band_sps_pps && self.sps_pps.is_complete() {
            let mut prefixed = self.sps_pps.annex_b();
            prefixed.extend_from_slice(access_unit);
            flags.insert(DatagramFlags::HAS_SPS_PPS);
            prefixed
        } else {
            if in_band_sps_pps {
                flags.insert(DatagramFlags::HAS_SPS_PPS);
            }
            access_unit.to_vec()
        };

        let frame_len = frame_bytes.len();
        if frame_len == 0 || frame_len > u32::MAX as usize {
            return Err(MediaError::FrameTooLarge);
        }

        // FEC parity payloads carry `FEC_META_LEN` extra bytes, so an IDR
        // frame using FEC sizes its data shards 8 bytes smaller to keep the
        // parity datagram within the same MTU budget.
        let mut cap = payload_cap;
        let mut parity_count = 0usize;
        if idr
            && let Some(fec_cap) = payload_cap
                .checked_sub(FEC_META_LEN)
                .filter(|cap| *cap > 0)
        {
            let count = frame_len.div_ceil(fec_cap);
            if count <= MAX_FEC_DATA_SHARDS {
                let parity = self.fec_mode.parity_count(count);
                if parity > 0 {
                    cap = fec_cap;
                    parity_count = parity;
                }
            }
        }
        let data_count = frame_len.div_ceil(cap);
        if data_count > u16::MAX as usize {
            return Err(MediaError::FrameTooLarge);
        }
        let chunk_count = u16::try_from(data_count).map_err(|_| MediaError::FrameTooLarge)?;

        let mut datagrams = Vec::with_capacity(data_count + parity_count);

        let mut data_refs: Vec<&[u8]> = Vec::with_capacity(data_count);
        for idx in 0..data_count {
            let start = idx * cap;
            let end = (start + cap).min(frame_len);
            let payload = &frame_bytes[start..end];
            data_refs.push(payload);
            let mut chunk_flags = flags;
            if idx + 1 == data_count {
                chunk_flags.insert(DatagramFlags::END_OF_FRAME);
            }
            let header = DatagramHeader {
                kind: DatagramKind::VideoChunk,
                monitor_id,
                flags: chunk_flags,
                stream_gen,
                frame_id,
                chunk_idx: idx as u16,
                chunk_count,
                capture_ts_us,
            };
            datagrams.push(PacketizedDatagram {
                header,
                payload: Bytes::copy_from_slice(payload),
            });
        }

        if parity_count > 0 {
            let meta = FecMeta {
                frame_len: frame_len as u32,
                data_count: chunk_count,
                parity_count: parity_count as u16,
            };
            let total = (data_count + parity_count) as u16;
            let parity = compute_parity(&data_refs, parity_count)?;
            let meta_bytes = meta.encode();
            for (parity_idx, parity_shard) in parity.into_iter().enumerate() {
                let mut payload = Vec::with_capacity(FEC_META_LEN + parity_shard.len());
                payload.extend_from_slice(&meta_bytes);
                payload.extend_from_slice(&parity_shard);
                let header = DatagramHeader {
                    kind: DatagramKind::VideoFec,
                    monitor_id,
                    flags,
                    stream_gen,
                    frame_id,
                    chunk_idx: parity_idx as u16,
                    chunk_count: total,
                    capture_ts_us,
                };
                datagrams.push(PacketizedDatagram {
                    header,
                    payload: Bytes::from(payload),
                });
            }
        }

        Ok(datagrams)
    }
}
