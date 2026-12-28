//! Annex-B H.264 NAL unit splitting and SPS/PPS caching.

pub const NAL_TYPE_IDR: u8 = 5;
pub const NAL_TYPE_SPS: u8 = 7;
pub const NAL_TYPE_PPS: u8 = 8;

const START_CODE: &[u8] = &[0x00, 0x00, 0x00, 0x01];

/// Split an Annex-B byte stream into NAL units without their start codes.
///
/// Handles both 3-byte (`00 00 01`) and 4-byte (`00 00 00 01`) start codes.
/// Leading/trailing zero bytes and empty NAL units are skipped.
pub fn split_annex_b(data: &[u8]) -> Vec<&[u8]> {
    let mut out = Vec::new();
    let mut nal_start: Option<usize> = None;
    let mut i = 0;
    while i + 2 < data.len() {
        if data[i] == 0 && data[i + 1] == 0 && data[i + 2] == 1 {
            // A zero byte immediately before 00 00 01 belongs to a 4-byte
            // start code (and must not leak into the previous NAL).
            let sc_start = if i > 0 && data[i - 1] == 0 { i - 1 } else { i };
            if let Some(start) = nal_start
                && sc_start > start
            {
                out.push(&data[start..sc_start]);
            }
            nal_start = Some(i + 3);
            i += 3;
        } else {
            i += 1;
        }
    }
    if let Some(start) = nal_start
        && start < data.len()
    {
        out.push(&data[start..]);
    }
    out
}

/// Return the H.264 NAL unit type (low 5 bits of the NAL header byte).
#[must_use]
pub fn nal_unit_type(nal: &[u8]) -> Option<u8> {
    nal.first().map(|header| header & 0x1F)
}

/// True if the access unit contains an IDR slice (NAL type 5).
#[must_use]
pub fn is_keyframe(nals: &[&[u8]]) -> bool {
    nals.iter().any(|nal| nal_unit_type(nal) == Some(NAL_TYPE_IDR))
}

/// Join raw NAL units with 4-byte Annex-B start codes.
#[must_use]
pub fn join_annex_b<'a>(nals: impl IntoIterator<Item = &'a [u8]>) -> Vec<u8> {
    let nals: Vec<&[u8]> = nals.into_iter().collect();
    let total: usize = nals.iter().map(|nal| START_CODE.len() + nal.len()).sum();
    let mut out = Vec::with_capacity(total);
    for nal in nals {
        out.extend_from_slice(START_CODE);
        out.extend_from_slice(nal);
    }
    out
}

/// Last-seen SPS/PPS parameter sets so every IDR can be prefixed out-of-band.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SpsPpsCache {
    sps: Option<Vec<u8>>,
    pps: Option<Vec<u8>>,
}

impl SpsPpsCache {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Update the cache from any SPS/PPS NAL units present in an access unit.
    pub fn observe(&mut self, nals: &[&[u8]]) {
        for nal in nals {
            match nal_unit_type(nal) {
                Some(NAL_TYPE_SPS) => self.sps = Some(nal.to_vec()),
                Some(NAL_TYPE_PPS) => self.pps = Some(nal.to_vec()),
                _ => {}
            }
        }
    }

    #[must_use]
    pub fn is_complete(&self) -> bool {
        self.sps.is_some() && self.pps.is_some()
    }

    /// Annex-B encoding of cached SPS followed by PPS, or empty if incomplete.
    #[must_use]
    pub fn annex_b(&self) -> Vec<u8> {
        let (Some(sps), Some(pps)) = (&self.sps, &self.pps) else {
            return Vec::new();
        };
        join_annex_b([sps.as_slice(), pps.as_slice()])
    }
}
