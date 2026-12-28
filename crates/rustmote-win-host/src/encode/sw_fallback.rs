//! OpenH264 CPU fallback encoder (last resort when no hardware MFT initializes).
//!
//! Frames are read back through a D3D11 staging texture and converted BGRA→I420
//! on the CPU. This path is intentionally simple and only used when neither the
//! capture adapter nor a cross-adapter hardware MFT can provide H.264.

use openh264::OpenH264API;
use openh264::encoder::{
    BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, Profile,
    RateControlMode, UsageType,
};
use openh264::formats::YUVSource;
use rustmote_media::{is_keyframe, split_annex_b};

use crate::encode::{EncoderKind, EncoderSettings, EncodedAccessUnit, normalize_access_unit};
use crate::error::HostError;

/// Encode one tightly packed BGRA image as I420, optionally scaling to `dst_w × dst_h`.
#[must_use]
pub fn bgra_to_i420_scaled(
    src: &[u8],
    src_pitch: usize,
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
) -> Vec<u8> {
    let src_w = src_w.max(1) as usize;
    let src_h = src_h.max(1) as usize;
    let dst_w = (dst_w.max(2) & !1) as usize;
    let dst_h = (dst_h.max(2) & !1) as usize;
    let y_len = dst_w * dst_h;
    let uv_len = y_len / 4;
    let mut out = vec![0u8; y_len + uv_len * 2];
    let (y_plane, uv_plane) = out.split_at_mut(y_len);
    let (u_plane, v_plane) = uv_plane.split_at_mut(uv_len);
    let pitch = src_pitch.max(src_w * 4);

    for dy in 0..dst_h {
        let sy = (dy * src_h / dst_h).min(src_h - 1);
        let row = &src[sy * pitch..sy * pitch + src_w * 4];
        for dx in 0..dst_w {
            let sx = (dx * src_w / dst_w).min(src_w - 1);
            let px = &row[sx * 4..sx * 4 + 4];
            let b = f32::from(px[0]);
            let g = f32::from(px[1]);
            let r = f32::from(px[2]);
            let y = 16.0 + (65.738 * r + 129.057 * g + 25.064 * b) / 256.0;
            y_plane[dy * dst_w + dx] = y.round().clamp(16.0, 235.0) as u8;
        }
    }

    for cy in 0..dst_h / 2 {
        for cx in 0..dst_w / 2 {
            let mut u_sum = 0.0f32;
            let mut v_sum = 0.0f32;
            for oy in 0..2 {
                let dy = cy * 2 + oy;
                let sy = (dy * src_h / dst_h).min(src_h - 1);
                let row = &src[sy * pitch..sy * pitch + src_w * 4];
                for ox in 0..2 {
                    let dx = cx * 2 + ox;
                    let sx = (dx * src_w / dst_w).min(src_w - 1);
                    let px = &row[sx * 4..sx * 4 + 4];
                    let b = f32::from(px[0]);
                    let g = f32::from(px[1]);
                    let r = f32::from(px[2]);
                    u_sum += 128.0 + (-37.945 * r - 74.494 * g + 112.439 * b) / 256.0;
                    v_sum += 128.0 + (112.439 * r - 94.154 * g - 18.285 * b) / 256.0;
                }
            }
            let idx = cy * (dst_w / 2) + cx;
            u_plane[idx] = (u_sum / 4.0).round().clamp(16.0, 240.0) as u8;
            v_plane[idx] = (v_sum / 4.0).round().clamp(16.0, 240.0) as u8;
        }
    }
    out
}

struct I420View<'a> {
    width: usize,
    height: usize,
    data: &'a [u8],
}

impl<'a> I420View<'a> {
    fn y_len(&self) -> usize {
        self.width * self.height
    }

    fn uv_len(&self) -> usize {
        self.y_len() / 4
    }
}

impl YUVSource for I420View<'_> {
    fn dimensions(&self) -> (usize, usize) {
        (self.width, self.height)
    }

    fn strides(&self) -> (usize, usize, usize) {
        (self.width, self.width / 2, self.width / 2)
    }

    fn y(&self) -> &[u8] {
        &self.data[..self.y_len()]
    }

    fn u(&self) -> &[u8] {
        let start = self.y_len();
        &self.data[start..start + self.uv_len()]
    }

    fn v(&self) -> &[u8] {
        let start = self.y_len() + self.uv_len();
        &self.data[start..start + self.uv_len()]
    }
}

fn build_encoder(settings: &EncoderSettings) -> Result<Encoder, HostError> {
    let config = EncoderConfig::new()
        .bitrate(BitRate::from_bps(settings.bitrate_bps()))
        .max_frame_rate(FrameRate::from_hz(settings.fps as f32))
        .rate_control_mode(RateControlMode::Bitrate)
        .usage_type(UsageType::ScreenContentRealTime)
        .complexity(Complexity::Low)
        .profile(Profile::High)
        .skip_frames(true)
        .scene_change_detect(true)
        .adaptive_quantization(false)
        .background_detection(false)
        .intra_frame_period(IntraFramePeriod::from_num_frames(settings.gop_frames.max(1)));
    Encoder::with_api_config(OpenH264API::from_source(), config)
        .map_err(|e| HostError::Encode(format!("OpenH264 init failed: {e}")))
}

/// CPU OpenH264 H.264 encoder with forced-IDR and bitrate reconfiguration.
pub struct SwH264Encoder {
    encoder: Encoder,
    settings: EncoderSettings,
    force_intra: bool,
    initialized: bool,
}

impl SwH264Encoder {
    pub fn new(settings: EncoderSettings) -> Result<Self, HostError> {
        let encoder = build_encoder(&settings)?;
        Ok(Self {
            encoder,
            settings,
            force_intra: true,
            initialized: false,
        })
    }

    #[must_use]
    pub fn kind(&self) -> EncoderKind {
        EncoderKind::SoftwareOpenH264
    }

    #[must_use]
    pub fn name(&self) -> &'static str {
        "OpenH264 (software)"
    }

    #[must_use]
    pub fn settings(&self) -> &EncoderSettings {
        &self.settings
    }

    /// Request an IDR on the next encoded frame.
    pub fn force_keyframe(&mut self) {
        self.force_intra = true;
    }

    /// Update the target bitrate, rebuilding the OpenH264 instance when changed.
    pub fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), HostError> {
        let kbps = kbps.clamp(200, 50_000);
        if kbps == self.settings.bitrate_kbps {
            return Ok(());
        }
        self.settings.bitrate_kbps = kbps;
        self.encoder = build_encoder(&self.settings)?;
        self.force_intra = true;
        self.initialized = false;
        Ok(())
    }

    /// Encode one full I420 frame (`width * height * 3 / 2` bytes).
    pub fn encode_i420(&mut self, i420: &[u8]) -> Result<EncodedAccessUnit, HostError> {
        let width = self.settings.width as usize;
        let height = self.settings.height as usize;
        let needed = width * height * 3 / 2;
        if i420.len() < needed {
            return Err(HostError::Encode(format!(
                "I420 frame too small: {} < {needed}",
                i420.len()
            )));
        }
        if self.force_intra && self.initialized {
            self.encoder.force_intra_frame();
        }
        self.force_intra = false;
        let view = I420View {
            width,
            height,
            data: &i420[..needed],
        };
        let bitstream = self
            .encoder
            .encode(&view)
            .map_err(|e| HostError::Encode(format!("OpenH264 encode failed: {e}")))?;
        let frame_type = bitstream.frame_type();
        let raw = bitstream.to_vec();
        self.initialized = true;
        let data = normalize_access_unit(&raw);
        let nals = split_annex_b(&data);
        let is_keyframe = matches!(frame_type, FrameType::IDR | FrameType::I)
            || (!nals.is_empty() && is_keyframe(&nals));
        Ok(EncodedAccessUnit { data, is_keyframe })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmote_media::{nal_unit_type, split_annex_b};

    #[test]
    fn bgra_to_i420_black_and_white_ranges() {
        let black = vec![0u8; 2 * 2 * 4];
        let yuv = bgra_to_i420_scaled(&black, 2 * 4, 2, 2, 2, 2);
        assert_eq!(yuv.len(), 6);
        assert_eq!(yuv[0], 16);
        assert_eq!(yuv[4], 128);
        assert_eq!(yuv[5], 128);

        let white = vec![255u8; 2 * 2 * 4];
        let yuv = bgra_to_i420_scaled(&white, 2 * 4, 2, 2, 2, 2);
        assert_eq!(yuv[0], 235);
        assert!((yuv[4] as i32 - 128).abs() <= 2);
        assert!((yuv[5] as i32 - 128).abs() <= 2);
    }

    #[test]
    fn bgra_to_i420_scales_to_even_dims() {
        let src = vec![64u8; 3 * 2 * 4];
        let yuv = bgra_to_i420_scaled(&src, 3 * 4, 3, 2, 4, 4);
        assert_eq!(yuv.len(), 4 * 4 * 3 / 2);
    }

    #[test]
    fn openh264_fallback_encodes_annex_b_keyframe() {
        let settings = EncoderSettings::new(64, 64, 60, 800);
        let mut encoder = SwH264Encoder::new(settings).expect("openh264 init");
        let bgra = vec![40u8; 64 * 64 * 4];
        let i420 = bgra_to_i420_scaled(&bgra, 64 * 4, 64, 64, 64, 64);
        let unit = encoder.encode_i420(&i420).expect("encode");
        assert!(unit.is_keyframe);
        let nals = split_annex_b(&unit.data);
        let types: Vec<u8> = nals.iter().filter_map(|n| nal_unit_type(n)).collect();
        assert!(types.contains(&7), "missing SPS: {types:?}");
        assert!(types.contains(&8), "missing PPS: {types:?}");
        assert!(types.contains(&5), "missing IDR: {types:?}");
    }
}
