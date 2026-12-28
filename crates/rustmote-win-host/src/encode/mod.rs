//! Hardware and software H.264 encoders plus Annex-B access-unit assembly.

pub mod mf_h264;
pub mod sw_fallback;

use rustmote_media::{is_keyframe, join_annex_b, nal_unit_type, split_annex_b};

pub use mf_h264::MfH264Encoder;
pub use sw_fallback::SwH264Encoder;

/// Encoder implementation backing a stream (reported in telemetry).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EncoderKind {
    HardwareMft,
    SoftwareOpenH264,
}

impl std::fmt::Display for EncoderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::HardwareMft => f.write_str("hardware-mft"),
            Self::SoftwareOpenH264 => f.write_str("software-openh264"),
        }
    }
}

/// Validated encoder configuration (all dimensions even).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncoderSettings {
    pub width: u32,
    pub height: u32,
    pub fps: u32,
    pub bitrate_kbps: u32,
    pub gop_frames: u32,
}

impl EncoderSettings {
    #[must_use]
    pub fn new(width: u32, height: u32, fps: u32, bitrate_kbps: u32) -> Self {
        Self {
            width: (width.max(2)) & !1,
            height: (height.max(2)) & !1,
            fps: fps.clamp(1, 120),
            bitrate_kbps: bitrate_kbps.clamp(200, 50_000),
            gop_frames: 180,
        }
    }

    #[must_use]
    pub const fn bitrate_bps(&self) -> u32 {
        self.bitrate_kbps.saturating_mul(1000)
    }
}

/// One Annex-B H.264 access unit emitted by an encoder.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EncodedAccessUnit {
    pub data: Vec<u8>,
    pub is_keyframe: bool,
}

/// Normalize an encoder output buffer to 4-byte Annex-B start codes.
///
/// Accepts either already-Annex-B data (`00 00 01` / `00 00 00 01`) or a
/// sequence of 4-byte big-endian length-prefixed NAL units (some Media
/// Foundation encoders emit AVCC-style length prefixes).
#[must_use]
pub fn normalize_access_unit(data: &[u8]) -> Vec<u8> {
    if data.len() >= 3 && data[0] == 0 && data[1] == 0 && data[2] == 1 {
        return data.to_vec();
    }
    if data.len() >= 4 && data[0] == 0 && data[1] == 0 && data[2] == 0 && data[3] == 1 {
        return data.to_vec();
    }
    let mut out = Vec::with_capacity(data.len() + 16);
    let mut pos = 0usize;
    while pos + 4 <= data.len() {
        let len = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]) as usize;
        pos += 4;
        if len == 0 || pos + len > data.len() {
            return data.to_vec();
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[pos..pos + len]);
        pos += len;
    }
    if pos != data.len() || out.is_empty() {
        return data.to_vec();
    }
    out
}

/// Assemble encoder output samples into IDR-self-contained access units.
///
/// Some Media Foundation encoders emit SPS/PPS in a separate sample before the
/// first IDR. This caches the latest SPS/PPS prefix and prepends it to any IDR
/// that lacks in-band parameter sets, dropping parameter-set-only samples.
#[derive(Debug, Default)]
pub struct AccessUnitAssembler {
    sps_pps_prefix: Option<Vec<u8>>,
}

impl AccessUnitAssembler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn cached_sps_pps(&self) -> Option<&[u8]> {
        self.sps_pps_prefix.as_deref()
    }

    pub fn push(&mut self, sample: &[u8]) -> Option<EncodedAccessUnit> {
        let normalized = normalize_access_unit(sample);
        let nals = split_annex_b(&normalized);
        if nals.is_empty() {
            return None;
        }
        let has_sps = nals.iter().any(|n| nal_unit_type(n) == Some(7));
        let has_pps = nals.iter().any(|n| nal_unit_type(n) == Some(8));
        let has_vcl = nals
            .iter()
            .any(|n| matches!(nal_unit_type(n), Some(1..=5)));
        let keyframe = is_keyframe(&nals);

        if has_sps && has_pps {
            let prefix = join_annex_b(
                nals.iter()
                    .filter(|n| matches!(nal_unit_type(n), Some(7 | 8)))
                    .copied(),
            );
            if !prefix.is_empty() {
                self.sps_pps_prefix = Some(prefix);
            }
        }
        if !has_vcl {
            return None;
        }
        let mut data = normalized;
        if keyframe && !(has_sps && has_pps)
            && let Some(prefix) = &self.sps_pps_prefix
        {
            let mut combined = Vec::with_capacity(prefix.len() + data.len());
            combined.extend_from_slice(prefix);
            combined.extend_from_slice(&data);
            data = combined;
        }
        Some(EncodedAccessUnit {
            data,
            is_keyframe: keyframe,
        })
    }
}

/// Extract the raw `slice_type` values of every VCL slice in an Annex-B access unit.
#[must_use]
pub fn h264_slice_types(access_unit: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for nal in split_annex_b(access_unit) {
        let Some(nal_type) = nal_unit_type(nal) else {
            continue;
        };
        if nal_type != 1 && nal_type != 5 {
            continue;
        }
        if nal.len() < 2 {
            continue;
        }
        let rbsp = rbsp_from_nal(&nal[1..]);
        let mut reader = BitReader::new(&rbsp);
        if reader.ue().is_none() {
            continue;
        }
        if let Some(slice_type) = reader.ue()
            && slice_type < 10
        {
            out.push(slice_type as u8);
        }
    }
    out
}

/// True when any slice in the access unit is a B-slice (`slice_type % 5 == 1`).
#[must_use]
pub fn contains_b_slice(access_unit: &[u8]) -> bool {
    h264_slice_types(access_unit)
        .into_iter()
        .any(|t| t % 5 == 1)
}

fn rbsp_from_nal(payload: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(payload.len());
    let mut zeros = 0u8;
    for &byte in payload {
        if zeros >= 2 && byte == 0x03 {
            zeros = 0;
            continue;
        }
        out.push(byte);
        if byte == 0 {
            zeros = zeros.saturating_add(1);
        } else {
            zeros = 0;
        }
    }
    out
}

struct BitReader<'a> {
    data: &'a [u8],
    bit: usize,
}

impl<'a> BitReader<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, bit: 0 }
    }

    fn read_bit(&mut self) -> Option<u8> {
        let byte = self.data.get(self.bit / 8)?;
        let value = (byte >> (7 - (self.bit % 8))) & 1;
        self.bit += 1;
        Some(value)
    }

    fn ue(&mut self) -> Option<u32> {
        let mut leading_zeros = 0u32;
        loop {
            match self.read_bit()? {
                0 => {
                    leading_zeros += 1;
                    if leading_zeros > 31 {
                        return None;
                    }
                }
                _ => break,
            }
        }
        let mut value = 1u32;
        for _ in 0..leading_zeros {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Some(value - 1)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nal(nal_type: u8, payload: &[u8]) -> Vec<u8> {
        let mut out = vec![nal_type & 0x1f];
        out.extend_from_slice(payload);
        out
    }

    #[test]
    fn normalize_passes_annex_b_through() {
        let data = [0, 0, 0, 1, 0x67, 0x42, 0, 0, 1, 0x68, 0xCE];
        assert_eq!(normalize_access_unit(&data), data);
    }

    #[test]
    fn normalize_converts_length_prefixed_nals() {
        let a = [0x67, 0x42, 0x00, 0x1F];
        let b = [0x65, 0x88, 0x84];
        let mut avcc = Vec::new();
        avcc.extend_from_slice(&(a.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&a);
        avcc.extend_from_slice(&(b.len() as u32).to_be_bytes());
        avcc.extend_from_slice(&b);
        let annex_b = normalize_access_unit(&avcc);
        assert_eq!(
            annex_b,
            vec![0, 0, 0, 1, 0x67, 0x42, 0x00, 0x1F, 0, 0, 0, 1, 0x65, 0x88, 0x84]
        );
    }

    #[test]
    fn assembler_prepends_cached_sps_pps_to_idr() {
        let mut assembler = AccessUnitAssembler::new();
        let sps = nal(7, &[0x42, 0x00, 0x1F]);
        let pps = nal(8, &[0xCE, 0x3C, 0x80]);
        let config = join_annex_b([sps.as_slice(), pps.as_slice()]);
        assert!(assembler.push(&config).is_none());
        assert!(assembler.cached_sps_pps().is_some());

        let idr = join_annex_b([nal(5, &[0x88, 0x84]).as_slice()]);
        let unit = assembler.push(&idr).expect("IDR unit");
        assert!(unit.is_keyframe);
        let types: Vec<u8> = split_annex_b(&unit.data)
            .iter()
            .filter_map(|n| nal_unit_type(n))
            .collect();
        assert_eq!(types, vec![7, 8, 5]);

        let p = join_annex_b([nal(1, &[0x9A, 0x00]).as_slice()]);
        let unit = assembler.push(&p).expect("P unit");
        assert!(!unit.is_keyframe);
        assert_eq!(split_annex_b(&unit.data).len(), 1);
    }

    #[test]
    fn assembler_keeps_in_band_sps_pps_without_duplicating() {
        let mut assembler = AccessUnitAssembler::new();
        let mixed = join_annex_b([
            nal(7, &[1, 2]).as_slice(),
            nal(8, &[3, 4]).as_slice(),
            nal(5, &[5, 6]).as_slice(),
        ]);
        let unit = assembler.push(&mixed).expect("IDR unit");
        let types: Vec<u8> = split_annex_b(&unit.data)
            .iter()
            .filter_map(|n| nal_unit_type(n))
            .collect();
        assert_eq!(types, vec![7, 8, 5]);
    }

    #[test]
    fn slice_header_detects_b_slices() {
        // first_mb_in_slice=0 (ue '1'), slice_type=1 (B, ue '010') -> 0b1010_0000.
        let b_au = [0, 0, 0, 1, 0x41, 0b1010_0000, 0, 0];
        let p_au = [0, 0, 0, 1, 0x41, 0b1100_0000, 0, 0];
        assert!(contains_b_slice(&b_au));
        assert!(!contains_b_slice(&p_au));
        assert_eq!(h264_slice_types(&b_au), vec![1]);
        assert_eq!(h264_slice_types(&p_au), vec![0]);
    }
}
