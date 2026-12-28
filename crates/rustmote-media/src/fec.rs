//! Systematic Reed-Solomon FEC over GF(256) for IDR keyframe shards.
//!
//! With a single parity shard the generator row is all ones, i.e. the parity
//! shard is the plain XOR of every data shard, recovering any single lost
//! shard at zero extra CPU cost. Higher parity ratios (10-20% of data shards,
//! loss-dependent) recover multiple losses per keyframe without a PLI round
//! trip.

use reed_solomon_erasure::galois_8::ReedSolomon;

use crate::MediaError;

pub const MAX_TOTAL_SHARDS: usize = 255;
/// Frames needing more than this many data shards skip FEC to bound RS tables.
pub const MAX_FEC_DATA_SHARDS: usize = 200;
pub const FEC_META_LEN: usize = 8;

/// Loss-dependent FEC policy for keyframes.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FecMode {
    Disabled,
    /// Parity shards = `ceil(data_count * ratio)`, clamped to at least one.
    Ratio(f32),
}

impl FecMode {
    pub const DEFAULT_IDR_RATIO: f32 = 0.10;
    pub const MAX_RATIO: f32 = 0.20;

    /// Pick parity overhead from measured loss (ppm): 10% clean, 15% under
    /// 1-3%, 20% at >= 3%.
    #[must_use]
    pub fn from_loss_ppm(loss_ppm: u32) -> Self {
        if loss_ppm < 10_000 {
            Self::Ratio(Self::DEFAULT_IDR_RATIO)
        } else if loss_ppm < 30_000 {
            Self::Ratio(0.15)
        } else {
            Self::Ratio(Self::MAX_RATIO)
        }
    }

    #[must_use]
    pub fn ratio(self) -> f32 {
        match self {
            Self::Disabled => 0.0,
            Self::Ratio(ratio) if ratio.is_finite() => ratio.clamp(0.0, Self::MAX_RATIO),
            Self::Ratio(_) => 0.0,
        }
    }

    /// Number of parity shards to emit for `data_count` data shards.
    #[must_use]
    pub fn parity_count(self, data_count: usize) -> usize {
        let ratio = self.ratio();
        if ratio <= 0.0 || data_count == 0 || data_count > MAX_FEC_DATA_SHARDS {
            return 0;
        }
        let wanted = ((data_count as f32) * ratio).ceil() as usize;
        wanted.clamp(1, max_parity_for(data_count))
    }
}

/// Maximum parity shards allowed so `data + parity <= 255`.
#[must_use]
pub const fn max_parity_for(data_count: usize) -> usize {
    if data_count >= MAX_TOTAL_SHARDS {
        0
    } else {
        MAX_TOTAL_SHARDS - data_count
    }
}

/// Metadata carried at the start of every `VideoFec` payload.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FecMeta {
    pub frame_len: u32,
    pub data_count: u16,
    pub parity_count: u16,
}

impl FecMeta {
    #[must_use]
    pub fn encode(&self) -> [u8; FEC_META_LEN] {
        let mut out = [0u8; FEC_META_LEN];
        out[..4].copy_from_slice(&self.frame_len.to_le_bytes());
        out[4..6].copy_from_slice(&self.data_count.to_le_bytes());
        out[6..8].copy_from_slice(&self.parity_count.to_le_bytes());
        out
    }

    pub fn decode(buf: &[u8]) -> Result<Self, MediaError> {
        if buf.len() < FEC_META_LEN {
            return Err(MediaError::InvalidFec("parity payload shorter than metadata"));
        }
        let frame_len = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        let data_count = u16::from_le_bytes([buf[4], buf[5]]);
        let parity_count = u16::from_le_bytes([buf[6], buf[7]]);
        let meta = Self {
            frame_len,
            data_count,
            parity_count,
        };
        if frame_len == 0 {
            return Err(MediaError::InvalidFec("frame_len must be non-zero"));
        }
        if data_count == 0 || parity_count == 0 {
            return Err(MediaError::InvalidFec("FEC shard counts must be non-zero"));
        }
        if(data_count as usize) > MAX_FEC_DATA_SHARDS
            || (data_count as usize) + (parity_count as usize) > MAX_TOTAL_SHARDS
        {
            return Err(MediaError::InvalidFec("FEC shard counts out of range"));
        }
        Ok(meta)
    }
}

/// Compute `parity_count` parity shards for equal-length (zero-padded) data
/// shards. Returns the parity shards, each `max(data chunk len)` bytes long.
pub fn compute_parity(
    data_chunks: &[&[u8]],
    parity_count: usize,
) -> Result<Vec<Vec<u8>>, MediaError> {
    if data_chunks.is_empty() {
        return Err(MediaError::InvalidFec("no data shards"));
    }
    if parity_count == 0 {
        return Err(MediaError::InvalidFec("parity_count must be non-zero"));
    }
    let data_count = data_chunks.len();
    if data_count > MAX_FEC_DATA_SHARDS || data_count + parity_count > MAX_TOTAL_SHARDS {
        return Err(MediaError::InvalidFec("too many shards"));
    }
    let shard_len = data_chunks.iter().map(|chunk| chunk.len()).max().unwrap_or(0);
    if shard_len == 0 {
        return Err(MediaError::InvalidFec("empty data shard"));
    }
    let mut padded: Vec<Vec<u8>> = Vec::with_capacity(data_count);
    for chunk in data_chunks {
        let mut shard = Vec::with_capacity(shard_len);
        shard.extend_from_slice(chunk);
        shard.resize(shard_len, 0);
        padded.push(shard);
    }
    if parity_count == 1 {
        // Lightweight XOR fast path (BloodDesk-inspired): a single parity
        // shard is the plain XOR of all data shards.
        let mut parity = vec![0u8; shard_len];
        for shard in &padded {
            for (dst, src) in parity.iter_mut().zip(shard.iter()) {
                *dst ^= *src;
            }
        }
        return Ok(vec![parity]);
    }
    let mut parity = vec![vec![0u8; shard_len]; parity_count];
    let rs = ReedSolomon::new(data_count, parity_count)
        .map_err(|e| MediaError::Fec(e.to_string()))?;
    rs.encode_sep(&padded, &mut parity)
        .map_err(|e| MediaError::Fec(e.to_string()))?;
    Ok(parity)
}

/// Recover missing shards in place. `shards` has `data_count + parity_count`
/// slots; all `Some` entries must already be padded to the same length.
/// Returns the number of recovered slots.
pub fn recover_shards(
    data_count: usize,
    parity_count: usize,
    shards: &mut [Option<Vec<u8>>],
) -> Result<usize, MediaError> {
    if data_count == 0 || parity_count == 0 {
        return Err(MediaError::InvalidFec("FEC shard counts must be non-zero"));
    }
    if shards.len() != data_count + parity_count {
        return Err(MediaError::InvalidFec("shard slice length mismatch"));
    }
    let missing = shards.iter().filter(|shard| shard.is_none()).count();
    if missing == 0 {
        return Ok(0);
    }
    if missing > parity_count {
        return Err(MediaError::InvalidFec("more erasures than parity shards"));
    }
    if parity_count == 1 {
        // Single-parity XOR fast path: missing parity needs no work; a single
        // missing data shard is parity XOR every other data shard.
        let Some(parity) = shards[data_count].as_ref() else {
            return Ok(0);
        };
        let shard_len = parity.len();
        if shard_len == 0 {
            return Err(MediaError::InvalidFec("empty shard"));
        }
        let mut recovered = parity.clone();
        let mut missing_slot = None;
        for (idx, slot) in shards.iter().enumerate().take(data_count) {
            match slot {
                Some(data) => {
                    if data.len() != shard_len {
                        return Err(MediaError::InvalidFec("shard length mismatch"));
                    }
                    for (dst, src) in recovered.iter_mut().zip(data.iter()) {
                        *dst ^= *src;
                    }
                }
                None => missing_slot = Some(idx),
            }
        }
        if let Some(idx) = missing_slot {
            shards[idx] = Some(recovered);
            return Ok(1);
        }
        return Ok(0);
    }
    let rs = ReedSolomon::new(data_count, parity_count)
        .map_err(|e| MediaError::Fec(e.to_string()))?;
    rs.reconstruct_data(shards)
        .map_err(|e| MediaError::Fec(e.to_string()))?;
    Ok(missing)
}
