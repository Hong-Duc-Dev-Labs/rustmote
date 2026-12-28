//! Minimal H.264 SPS dimension parser used by the viewer to configure the
//! Android `MediaCodec` decoder before feeding the first access unit of a stream.

use rustmote_media::{nal_unit_type, split_annex_b};

/// Extract the display width/height from an Annex-B access unit carrying an SPS.
pub fn access_unit_dimensions(access_unit: &[u8]) -> Option<(u16, u16)> {
    for nal in split_annex_b(access_unit) {
        if nal_unit_type(nal) == Some(7) {
            if let Some((w, h)) = parse_sps_dimensions(nal) {
                return Some((u16::try_from(w).ok()?, u16::try_from(h).ok()?));
            }
        }
    }
    None
}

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
            next_scale = (last_scale + delta_scale).rem_euclid(256);
        }
        last_scale = if next_scale == 0 {
            last_scale
        } else {
            next_scale
        };
    }
    Some(())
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

    /// H.264 Table 9-3 signed Exp-Golomb: codeNum 0,1,2,3,4,5 -> 0,+1,-1,+2,-2,+3.
    fn se(&mut self) -> Option<i32> {
        let code = self.ue()?;
        let positive = (i64::from(code) + 1) / 2;
        if code % 2 == 1 {
            Some(positive as i32)
        } else {
            Some(-(i64::from(code) / 2) as i32)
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
        fn se(&mut self, value: i32) {
            let code = if value > 0 {
                (value as u32) * 2 - 1
            } else {
                (-value as u32) * 2
            };
            self.ue(code);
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
        w.bits(66, 8);
        w.bits(0, 8);
        w.bits(31, 8);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(0);
        w.ue(1);
        w.bit(0);
        w.ue(width.div_ceil(16) - 1);
        w.ue(height.div_ceil(16) - 1);
        w.bit(1);
        w.bit(1);
        if crop_right != 0 || crop_bottom != 0 {
            w.bit(1);
            w.ue(0);
            w.ue(crop_right);
            w.ue(0);
            w.ue(crop_bottom);
        } else {
            w.bit(0);
        }
        let _ = w.ue(0);
        let mut out = vec![0x67];
        out.extend_from_slice(&w.bytes());
        out
    }

    #[test]
    fn parses_cropped_and_odd_aspect_sps_within_annex_b() {
        let mut au = vec![0, 0, 0, 1];
        au.extend_from_slice(&sps_nal(1080, 2400, 4, 0));
        au.extend_from_slice(&[0, 0, 0, 1, 0x65, 0x88]);
        assert_eq!(access_unit_dimensions(&au), Some((1080, 2400)));
        assert_eq!(parse_sps_dimensions(&sps_nal(1920, 1088, 0, 4)), Some((1920, 1080)));
    }

    #[test]
    fn rejects_non_sps_and_truncated_input() {
        assert_eq!(parse_sps_dimensions(&[0x68, 0xCE, 0x3C, 0x80]), None);
        assert_eq!(parse_sps_dimensions(&[0x67]), None);
        assert_eq!(access_unit_dimensions(&[0, 0, 0, 1, 0x65, 1, 2]), None);
    }

    #[test]
    fn signed_exp_golomb_matches_h264_table_9_3() {
        let mut w = BitWriter::new();
        for value in [0i32, 1, -1, 2, -2, 3, -3, 7, -7] {
            w.se(value);
        }
        let bytes = w.bytes();
        let mut reader = BitReader::new(&bytes);
        for expected in [0i32, 1, -1, 2, -2, 3, -3, 7, -7] {
            assert_eq!(reader.se(), Some(expected));
        }
    }

    /// High Profile (idc 100) SPS with chroma_format_idc=1 and a present
    /// scaling list encoded with signed Exp-Golomb deltas (the path that used
    /// to desynchronize on `se()` and `% 256`).
    fn high_profile_sps_with_scaling_list(width: u32, height: u32) -> Vec<u8> {
        let mut w = BitWriter::new();
        w.bits(100, 8);
        w.bits(0, 8);
        w.bits(40, 8);
        w.ue(0);
        w.ue(1); // chroma_format_idc = 1
        w.ue(0); // bit_depth_luma_minus8
        w.ue(0); // bit_depth_chroma_minus8
        w.bit(0); // qpprime_y_zero_transform_bypass_flag
        w.bit(1); // seq_scaling_matrix_present_flag
        for index in 0..8 {
            if index == 0 {
                w.bit(1);
                let mut last_scale = 8i32;
                let deltas: [i32; 16] = [
                    -2, 1, -1, 2, -2, 1, 0, 1, -1, 2, -1, 1, 2, -2, 1, -1,
                ];
                for delta in deltas {
                    let next_scale = (last_scale + delta).rem_euclid(256);
                    if next_scale != 0 {
                        w.se(delta);
                    }
                    last_scale = if next_scale == 0 { last_scale } else { next_scale };
                }
            } else {
                w.bit(0);
            }
        }
        w.ue(0); // log2_max_frame_num_minus4
        w.ue(2); // pic_order_cnt_type (skip POC parsing)
        w.ue(0); // max_num_ref_frames
        w.bit(0); // gaps_in_frame_num_value_allowed_flag
        w.ue(width.div_ceil(16) - 1);
        w.ue(height.div_ceil(16) - 1);
        w.bit(1); // frame_mbs_only_flag
        w.bit(1); // direct_8x8_inference_flag
        w.bit(0); // frame_cropping_flag
        w.bit(0); // vui_parameters_present_flag
        let mut out = vec![0x67];
        out.extend_from_slice(&w.bytes());
        out
    }

    #[test]
    fn parses_high_profile_sps_with_scaling_lists() {
        let sps = high_profile_sps_with_scaling_list(1920, 1088);
        assert_eq!(parse_sps_dimensions(&sps), Some((1920, 1088)));
    }
}
