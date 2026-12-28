//! Hardware and software H.264 encoders plus Annex-B access-unit assembly.

pub mod mf_h264;
pub mod sw_fallback;

use rustmote_media::{nal_unit_type, split_annex_b};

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

/// True when an Annex-B access unit contains a VCL NAL (IDR or non-IDR slice).
///
/// Encoders sometimes emit a parameter-set-only sample (SPS/PPS) before the
/// first IDR; callers must observe those without consuming frame metadata.
#[must_use]
pub fn access_unit_has_vcl(access_unit: &[u8]) -> bool {
    split_annex_b(access_unit)
        .iter()
        .any(|nal| matches!(nal_unit_type(nal), Some(1..=5)))
}

/// Parse the coded width/height from an H.264 SPS NAL (including its 1-byte
/// NAL header), applying cropping offsets from the RBSP.
#[must_use]
pub fn parse_sps_dimensions(sps_nal: &[u8]) -> Option<(u32, u32)> {
    if nal_unit_type(sps_nal) != Some(7) || sps_nal.len() < 2 {
        return None;
    }
    let rbsp = rbsp_from_nal(&sps_nal[1..]);
    let mut reader = BitReader::new(&rbsp);
    let profile_idc = reader.bits(8)?;
    let _constraint_flags = reader.bits(8)?;
    let _level_idc = reader.bits(8)?;
    let _seq_parameter_set_id = reader.ue()?;

    let mut chroma_format_idc = 1u32;
    let mut separate_colour_plane_flag = 0u32;
    if matches!(
        profile_idc,
        100 | 110 | 122 | 244 | 44 | 83 | 86 | 118 | 128 | 138 | 139 | 134 | 135
    ) {
        chroma_format_idc = reader.ue()?;
        if chroma_format_idc == 3 {
            separate_colour_plane_flag = reader.bit()?;
        }
        let _bit_depth_luma_minus8 = reader.ue()?;
        let _bit_depth_chroma_minus8 = reader.ue()?;
        let _qpprime_y_zero_transform_bypass_flag = reader.bit()?;
        if reader.bit()? == 1 {
            let scaling_list_count = if chroma_format_idc == 3 { 12 } else { 8 };
            for index in 0..scaling_list_count {
                if reader.bit()? == 1 {
                    skip_scaling_list(&mut reader, if index < 6 { 16 } else { 64 })?;
                }
            }
        }
    }

    let _log2_max_frame_num_minus4 = reader.ue()?;
    let pic_order_cnt_type = reader.ue()?;
    match pic_order_cnt_type {
        0 => {
            let _log2_max_pic_order_cnt_lsb_minus4 = reader.ue()?;
        }
        1 => {
            let _delta_pic_order_always_zero_flag = reader.bit()?;
            let _offset_for_non_ref_pic = reader.se()?;
            let _offset_for_top_to_bottom_field = reader.se()?;
            let num_ref_frames_in_poc_cycle = reader.ue()?;
            for _ in 0..num_ref_frames_in_poc_cycle {
                let _offset_for_ref_frame = reader.se()?;
            }
        }
        _ => {}
    }
    let _max_num_ref_frames = reader.ue()?;
    let _gaps_in_frame_num_value_allowed_flag = reader.bit()?;
    let pic_width_in_mbs_minus1 = reader.ue()?;
    let pic_height_in_map_units_minus1 = reader.ue()?;
    let frame_mbs_only_flag = reader.bit()?;
    if frame_mbs_only_flag == 0 {
        let _mb_adaptive_frame_field_flag = reader.bit()?;
    }
    let _direct_8x8_inference_flag = reader.bit()?;
    let (crop_left, crop_right, crop_top, crop_bottom) = if reader.bit()? == 1 {
        (reader.ue()?, reader.ue()?, reader.ue()?, reader.ue()?)
    } else {
        (0, 0, 0, 0)
    };

    let (sub_width_c, sub_height_c) = match chroma_format_idc {
        0 => (1u32, 1u32),
        1 => (2, 2),
        2 => (2, 1),
        _ => (1, 1),
    };
    let (crop_unit_x, crop_unit_y) = if chroma_format_idc == 0 || separate_colour_plane_flag == 1 {
        (1u32, u32::from(2 - frame_mbs_only_flag))
    } else {
        (
            sub_width_c,
            sub_height_c * u32::from(2 - frame_mbs_only_flag),
        )
    };
    let width_mbs = pic_width_in_mbs_minus1.checked_add(1)?;
    let frame_height_mbs = (pic_height_in_map_units_minus1.checked_add(1)?)
        .checked_mul(u32::from(2 - frame_mbs_only_flag))?;
    let coded_w = width_mbs.checked_mul(16)?;
    let coded_h = frame_height_mbs.checked_mul(16)?;
    let crop_w = crop_left.checked_add(crop_right)?.checked_mul(crop_unit_x)?;
    let crop_h = crop_top.checked_add(crop_bottom)?.checked_mul(crop_unit_y)?;
    let width = coded_w.checked_sub(crop_w)?;
    let height = coded_h.checked_sub(crop_h)?;
    if width == 0 || height == 0 {
        return None;
    }
    Some((width, height))
}

fn skip_scaling_list(reader: &mut BitReader<'_>, size: usize) -> Option<()> {
    let mut last_scale = 8i32;
    let mut next_scale = 8i32;
    for _ in 0..size {
        if next_scale != 0 {
            let delta_scale = reader.se()?;
            next_scale = (last_scale + delta_scale + 256) % 256;
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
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

    fn bit(&mut self) -> Option<u32> {
        Some(u32::from(self.read_bit()?))
    }

    fn bits(&mut self, count: u32) -> Option<u32> {
        let mut value = 0u32;
        for _ in 0..count {
            value = (value << 1) | u32::from(self.read_bit()?);
        }
        Some(value)
    }

    fn se(&mut self) -> Option<i32> {
        let code = self.ue()?;
        let magnitude = (code / 2) as i32;
        if code % 2 == 0 {
            Some(magnitude)
        } else {
            Some(1 - magnitude)
        }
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
    use rustmote_media::join_annex_b;

    struct BitWriter {
        bits: Vec<u8>,
    }

    impl BitWriter {
        fn new() -> Self {
            Self { bits: Vec::new() }
        }

        fn bit(&mut self, value: u32) {
            self.bits.push((value & 1) as u8);
        }

        fn bits(&mut self, value: u32, count: u32) {
            for shift in (0..count).rev() {
                self.bit(value >> shift);
            }
        }

        fn ue(&mut self, value: u32) {
            let code = value + 1;
            let len = 32 - code.leading_zeros();
            for _ in 0..len - 1 {
                self.bit(0);
            }
            self.bits(code, len);
        }

        fn bytes(&self) -> Vec<u8> {
            let mut out = vec![0u8; self.bits.len().div_ceil(8)];
            for (index, bit) in self.bits.iter().enumerate() {
                if *bit != 0 {
                    out[index / 8] |= 1 << (7 - (index % 8));
                }
            }
            out
        }
    }

    fn sps_nal(width: u32, height: u32, crop_right: u32, crop_bottom: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(66, 8); // profile_idc (baseline)
        w.bits(0, 8); // constraint flags
        w.bits(31, 8); // level_idc
        w.ue(0); // seq_parameter_set_id
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(0); // pic_order_cnt_type
        w.ue(0); // log2_max_pic_order_cnt_lsb_minus4
        w.ue(1); // max_num_ref_frames
        w.bit(0); // gaps_in_frame_num_value_allowed_flag
        w.ue(width.div_ceil(16) - 1);
        w.ue(height.div_ceil(16) - 1);
        w.bit(1); // frame_mbs_only_flag
        w.bit(1); // direct_8x8_inference_flag
        if crop_right != 0 || crop_bottom != 0 {
            w.bit(1);
            w.ue(0); // crop_left
            w.ue(crop_right);
            w.ue(0); // crop_top
            w.ue(crop_bottom);
        } else {
            w.bit(0);
        }
        let _ = w.ue(0); // vui_parameters_present_flag (not read by parser)
        let mut out = vec![0x67];
        out.extend_from_slice(&w.bytes());
        out
    }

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
    fn sps_dimensions_parse_non_square_and_cropped_streams() {
        assert_eq!(
            parse_sps_dimensions(&sps_nal(1920, 1080, 0, 4)),
            Some((1920, 1080))
        );
        assert_eq!(
            parse_sps_dimensions(&sps_nal(1280, 720, 0, 0)),
            Some((1280, 720))
        );
        assert_eq!(
            parse_sps_dimensions(&sps_nal(1080, 1920, 4, 0)),
            Some((1080, 1920))
        );
        assert_eq!(parse_sps_dimensions(&nal(8, &[1, 2, 3])), None);
    }

    #[test]
    fn access_unit_contains_vcl_only_when_slice_present() {
        let param_sets = join_annex_b([
            nal(7, &[1, 2]).as_slice(),
            nal(8, &[3, 4]).as_slice(),
        ]);
        assert!(!access_unit_has_vcl(&param_sets));
        let with_idr = join_annex_b([
            nal(7, &[1, 2]).as_slice(),
            nal(8, &[3, 4]).as_slice(),
            nal(5, &[5, 6]).as_slice(),
        ]);
        assert!(access_unit_has_vcl(&with_idr));
        assert!(access_unit_has_vcl(&join_annex_b([nal(1, &[1]).as_slice()])));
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
