//! Zero-copy `nsh-gpu` viewport for the Rustmote Windows client.
//!
//! - Hardware H.264 decoded frames arrive as D3D11 NT shared handles from
//!   [`rustmote_media::WinH264Decoder`]; the renderer imports them straight
//!   into `nsh-gpu`'s D3D12 device (`OpenSharedHandle` + `create_texture_from_hal`,
//!   the exact Gate A path) with no CPU readback.
//! - OpenH264 fallback frames (`NV12Buffer`) are converted to RGBA on the CPU
//!   once and uploaded (`queue.write_texture`) into a wgpu texture.
//! - Hardware cursor overlay: chunked `CursorShape` datagrams are reassembled,
//!   converted to RGBA once per shape change, and drawn at native refresh at
//!   the latest normalized `CursorPos` (letterboxed/rotated with the video).
//! - Aspect-preserving letterboxing for Android portrait ↔ landscape changes.
//! - 1-window-per-monitor mode: one independent `nsh` OS window per remote
//!   `MonitorId`, each with its own [`ViewportShared`] frame/cursor slot and
//!   lazy host subscription (unsubscribed when that window closes).

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use bytes::Bytes;
use nsh_gpu::{GpuContext, GpuFrame, GpuRenderer, GpuWaker, wgpu};
use rustmote_core::{DecodedFrame, FrameRotation, NativeFrameHandle, SharedTextureHandle};
use rustmote_media::win_decode::WinFrameSync;
use rustmote_proto::{DatagramHeader, DatagramKind};
use rustmote_win_host::CursorShape;
use windows::Win32::Graphics::Direct3D12::ID3D12Fence;

// ---------------------------------------------------------------------------
// Layout math
// ---------------------------------------------------------------------------

/// Aspect-preserving destination rectangle (viewport pixels) for a video.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct VideoRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl VideoRect {
    #[must_use]
    pub fn center(&self) -> (f32, f32) {
        (self.x + self.width * 0.5, self.y + self.height * 0.5)
    }
}

/// Source dimensions after applying display rotation (90/270 swap width and
/// height).
#[must_use]
pub fn displayed_dimensions(src_w: u32, src_h: u32, rotation: FrameRotation) -> (u32, u32) {
    match rotation {
        FrameRotation::Deg90 | FrameRotation::Deg270 => (src_h, src_w),
        FrameRotation::Deg0 | FrameRotation::Deg180 => (src_w, src_h),
    }
}

/// Letterbox `src` (displayed dimensions) inside `view_w × view_h`.
/// Returns `None` for degenerate sizes.
#[must_use]
pub fn compute_video_rect(
    view_w: f32,
    view_h: f32,
    src_w: u32,
    src_h: u32,
    rotation: FrameRotation,
) -> Option<VideoRect> {
    if !view_w.is_finite() || !view_h.is_finite() || view_w <= 0.0 || view_h <= 0.0 {
        return None;
    }
    let (disp_w, disp_h) = displayed_dimensions(src_w, src_h, rotation);
    if disp_w == 0 || disp_h == 0 {
        return None;
    }
    let src_aspect = f64::from(disp_w) / f64::from(disp_h);
    let view_aspect = f64::from(view_w) / f64::from(view_h);
    let (width, height) = if src_aspect >= view_aspect {
        (f64::from(view_w), f64::from(view_w) / src_aspect)
    } else {
        (f64::from(view_h) * src_aspect, f64::from(view_h))
    };
    let width = width as f32;
    let height = height as f32;
    Some(VideoRect {
        x: (view_w - width) * 0.5,
        y: (view_h - height) * 0.5,
        width,
        height,
    })
}

/// Rotation index passed to the WGSL shader (0/90/180/270).
#[must_use]
pub fn rotation_index(rotation: FrameRotation) -> f32 {
    match rotation {
        FrameRotation::Deg0 => 0.0,
        FrameRotation::Deg90 => 1.0,
        FrameRotation::Deg180 => 2.0,
        FrameRotation::Deg270 => 3.0,
    }
}

/// NDC transform for the video quad: `[scale_x, scale_y, offset_x, offset_y, rot, 0, 0, 0]`.
#[must_use]
pub fn video_shader_params(
    view_w: f32,
    view_h: f32,
    src_w: u32,
    src_h: u32,
    rotation: FrameRotation,
) -> Option<[f32; 8]> {
    let rect = compute_video_rect(view_w, view_h, src_w, src_h, rotation)?;
    let (cx, cy) = rect.center();
    Some([
        rect.width / view_w,
        rect.height / view_h,
        (cx / view_w) * 2.0 - 1.0,
        1.0 - (cy / view_h) * 2.0,
        rotation_index(rotation),
        0.0,
        0.0,
        0.0,
    ])
}

/// Where the cursor overlay quad lands in NDC: `[center_x, center_y, half_w, half_h, rot, 0, 0, 0]`.
#[allow(clippy::too_many_arguments)]
#[must_use]
pub fn cursor_shader_params(
    rect: VideoRect,
    view_w: f32,
    view_h: f32,
    src_w: u32,
    src_h: u32,
    x_norm: f32,
    y_norm: f32,
    cursor_w: u32,
    cursor_h: u32,
    hotspot_x: i32,
    hotspot_y: i32,
    rotation: FrameRotation,
) -> [f32; 8] {
    let (disp_cursor_w, disp_cursor_h) = displayed_dimensions(cursor_w, cursor_h, rotation);
    let (disp_src_w, _disp_src_h) = displayed_dimensions(src_w, src_h, rotation);
    // Source video pixels → viewport pixels.
    let scale = if disp_src_w > 0 {
        rect.width / disp_src_w as f32
    } else {
        1.0
    };
    // Hotspot in the rotated cursor bitmap (display orientation).
    let (hx, hy) = match rotation {
        FrameRotation::Deg0 => (hotspot_x as f32, hotspot_y as f32),
        FrameRotation::Deg90 => (cursor_h as f32 - hotspot_y as f32, hotspot_x as f32),
        FrameRotation::Deg180 => (
            cursor_w as f32 - hotspot_x as f32,
            cursor_h as f32 - hotspot_y as f32,
        ),
        FrameRotation::Deg270 => (hotspot_y as f32, cursor_w as f32 - hotspot_x as f32),
    };
    let left = rect.x + x_norm.clamp(0.0, 1.0) * rect.width - hx * scale;
    let top = rect.y + y_norm.clamp(0.0, 1.0) * rect.height - hy * scale;
    let width_px = disp_cursor_w as f32 * scale;
    let height_px = disp_cursor_h as f32 * scale;
    let center_x = ((left + width_px * 0.5) / view_w) * 2.0 - 1.0;
    let center_y = 1.0 - ((top + height_px * 0.5) / view_h) * 2.0;
    [
        center_x,
        center_y,
        width_px / view_w,
        height_px / view_h,
        rotation_index(rotation),
        0.0,
        0.0,
        0.0,
    ]
}

// ---------------------------------------------------------------------------
// Cursor overlay conversion + chunk reassembly
// ---------------------------------------------------------------------------

/// Decoded cursor bitmap ready for GPU upload (straight-alpha RGBA).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CursorRgba {
    pub width: u32,
    pub height: u32,
    pub hotspot_x: i32,
    pub hotspot_y: i32,
    pub hash: u32,
    pub rgba: Arc<Vec<u8>>,
}

/// Convert a raw DXGI pointer shape (monochrome, color, or masked color) into
/// straight-alpha RGBA pixels. Never panics on malformed short bitmaps.
#[must_use]
pub fn cursor_shape_rgba(shape: &CursorShape) -> CursorRgba {
    let width = shape.width;
    let height = shape.height;
    let w = width as usize;
    let h = height as usize;
    let pitch = shape.pitch as usize;
    let max_dimension = rustmote_win_host::cursor::MAX_CURSOR_DIMENSION;
    // Validate before allocating: untrusted wire dimensions must never
    // trigger a giant allocation / OOM abort.
    if width == 0
        || height == 0
        || width > max_dimension
        || height > max_dimension
        || pitch == 0
    {
        return CursorRgba {
            width,
            height,
            hotspot_x: shape.hotspot_x,
            hotspot_y: shape.hotspot_y,
            hash: shape.hash,
            rgba: Arc::new(Vec::new()),
        };
    }
    let required_row_bytes = match shape.shape_type {
        1 => w.div_ceil(8),
        _ => w.saturating_mul(4),
    };
    if pitch < required_row_bytes {
        return CursorRgba {
            width,
            height,
            hotspot_x: shape.hotspot_x,
            hotspot_y: shape.hotspot_y,
            hash: shape.hash,
            rgba: Arc::new(Vec::new()),
        };
    }
    let mut rgba = vec![0u8; w * h * 4];
    match shape.shape_type {
        // COLOR: 32bpp BGRA. Keep anti-aliased alpha when the bitmap uses it;
        // legacy cursors with an all-zero alpha channel are opaque.
        2 => {
            let has_alpha = (0..h).any(|y| {
                (0..w).any(|x| {
                    let idx = y * pitch + x * 4;
                    idx + 3 < shape.bitmap.len() && shape.bitmap[idx + 3] != 0
                })
            });
            for y in 0..h {
                for x in 0..w {
                    let idx = y * pitch + x * 4;
                    if idx + 3 >= shape.bitmap.len() {
                        continue;
                    }
                    let b = shape.bitmap[idx];
                    let g = shape.bitmap[idx + 1];
                    let r = shape.bitmap[idx + 2];
                    let a = shape.bitmap[idx + 3];
                    let alpha = if has_alpha { a } else { 255 };
                    if alpha == 0 {
                        continue;
                    }
                    let out = (y * w + x) * 4;
                    rgba[out] = r;
                    rgba[out + 1] = g;
                    rgba[out + 2] = b;
                    rgba[out + 3] = alpha;
                }
            }
        }
        // MASKED_COLOR: 32bpp where the fourth byte is a mask (0 = screen,
        // non-zero = paint the RGB color).
        4 => {
            for y in 0..h {
                for x in 0..w {
                    let idx = y * pitch + x * 4;
                    if idx + 3 >= shape.bitmap.len() {
                        continue;
                    }
                    let mask = shape.bitmap[idx + 3];
                    if mask == 0 {
                        continue;
                    }
                    let out = (y * w + x) * 4;
                    rgba[out] = shape.bitmap[idx + 2];
                    rgba[out + 1] = shape.bitmap[idx + 1];
                    rgba[out + 2] = shape.bitmap[idx];
                    rgba[out + 3] = 255;
                }
            }
        }
        // MONOCHROME: 1bpp AND mask followed by 1bpp XOR mask, each
        // `pitch * height` bytes (height is the actual cursor height).
        1 => {
            let Some(mask_len) = pitch.checked_mul(h) else {
                return CursorRgba {
                    width,
                    height,
                    hotspot_x: shape.hotspot_x,
                    hotspot_y: shape.hotspot_y,
                    hash: shape.hash,
                    rgba: Arc::new(Vec::new()),
                };
            };
            if shape.bitmap.len() < mask_len.saturating_mul(2) {
                return CursorRgba {
                    width,
                    height,
                    hotspot_x: shape.hotspot_x,
                    hotspot_y: shape.hotspot_y,
                    hash: shape.hash,
                    rgba: Arc::new(rgba),
                };
            }
            let and_mask = &shape.bitmap[..mask_len];
            let xor_mask = &shape.bitmap[mask_len..mask_len * 2];
            for y in 0..h {
                for x in 0..w {
                    let byte = y * pitch + x / 8;
                    if byte >= and_mask.len() {
                        continue;
                    }
                    let bit = 0x80u8 >> (x % 8);
                    let and = and_mask[byte] & bit != 0;
                    let xor = xor_mask[byte] & bit != 0;
                    if and && !xor {
                        continue; // transparent
                    }
                    let color = if !and && !xor {
                        [0, 0, 0]
                    } else {
                        [255, 255, 255]
                    };
                    let out = (y * w + x) * 4;
                    rgba[out] = color[0];
                    rgba[out + 1] = color[1];
                    rgba[out + 2] = color[2];
                    rgba[out + 3] = 255;
                }
            }
        }
        _ => {}
    }
    CursorRgba {
        width,
        height,
        hotspot_x: shape.hotspot_x,
        hotspot_y: shape.hotspot_y,
        hash: shape.hash,
        rgba: Arc::new(rgba),
    }
}

/// Reassembles chunked `CursorShape` datagrams (header `frame_id` = shape
/// hash, `chunk_idx`/`chunk_count` split the encoded payload) into a
/// [`CursorShape`]. Bounded by [`MAX_CURSOR_SHAPE_BYTES`] and chunk count.
#[derive(Debug, Default)]
pub struct CursorShapeAssembler {
    pending: Option<PendingCursorShape>,
}

#[derive(Debug)]
struct PendingCursorShape {
    monitor_id: u8,
    stream_gen: u8,
    shape_hash: u32,
    chunk_count: u16,
    parts: Vec<Option<Bytes>>,
    received: u16,
    total_bytes: usize,
}

/// Maximum encoded `CursorShape` payload assembled from chunks.
pub const MAX_CURSOR_SHAPE_BYTES: usize = 300 * 1024;
/// Maximum chunks accepted for one cursor shape.
pub const MAX_CURSOR_SHAPE_CHUNKS: u16 = 256;

impl CursorShapeAssembler {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Drop a partially received shape (disconnect / monitor switch).
    pub fn reset(&mut self) {
        self.pending = None;
    }

    /// Feed one `CursorShape` datagram; returns the decoded shape when the
    /// final chunk completes it. Non-shape datagrams are ignored.
    pub fn push(&mut self, header: DatagramHeader, payload: Bytes) -> Option<CursorShape> {
        if header.kind != DatagramKind::CursorShape {
            return None;
        }
        if header.chunk_count == 0
            || header.chunk_count > MAX_CURSOR_SHAPE_CHUNKS
            || header.chunk_idx >= header.chunk_count
        {
            return None;
        }
        let restart = match &self.pending {
            Some(pending) => {
                pending.shape_hash != header.frame_id
                    || pending.monitor_id != header.monitor_id
                    || pending.stream_gen != header.stream_gen
                    || pending.chunk_count != header.chunk_count
            }
            None => true,
        };
        if restart {
            let count = header.chunk_count as usize;
            self.pending = Some(PendingCursorShape {
                monitor_id: header.monitor_id,
                stream_gen: header.stream_gen,
                shape_hash: header.frame_id,
                chunk_count: header.chunk_count,
                parts: vec![None; count],
                received: 0,
                total_bytes: 0,
            });
        }
        let pending = self.pending.as_mut()?;
        let slot = pending.parts.get_mut(header.chunk_idx as usize)?;
        if slot.is_none() {
            pending.total_bytes = pending.total_bytes.saturating_add(payload.len());
            if pending.total_bytes > MAX_CURSOR_SHAPE_BYTES {
                self.pending = None;
                return None;
            }
            *slot = Some(payload);
            pending.received += 1;
        }
        if pending.received < pending.chunk_count {
            return None;
        }
        let pending = self.pending.take()?;
        if pending.shape_hash == 0 {
            return None;
        }
        let mut encoded = Vec::with_capacity(pending.total_bytes);
        for part in pending.parts.into_iter() {
            encoded.extend_from_slice(&part?);
        }
        match CursorShape::decode_payload(&encoded) {
            Ok(shape) if shape.hash == pending.shape_hash => Some(shape),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// Shared viewport frame/cursor slot
// ---------------------------------------------------------------------------

/// Incoming decoded frame, either a zero-copy D3D11 NT handle or CPU planes.
#[derive(Debug, Clone)]
pub enum FrameUpload {
    SharedHandle {
        handle: SharedTextureHandle,
        width: u32,
        height: u32,
        rotation: FrameRotation,
    },
    Nv12 {
        y_plane: Arc<Vec<u8>>,
        uv_plane: Arc<Vec<u8>>,
        y_stride: u32,
        uv_stride: u32,
        width: u32,
        height: u32,
        rotation: FrameRotation,
        serial: u64,
    },
}

impl FrameUpload {
    #[must_use]
    pub fn width(&self) -> u32 {
        match self {
            Self::SharedHandle { width, .. } | Self::Nv12 { width, .. } => *width,
        }
    }

    #[must_use]
    pub fn height(&self) -> u32 {
        match self {
            Self::SharedHandle { height, .. } | Self::Nv12 { height, .. } => *height,
        }
    }

    #[must_use]
    pub fn rotation(&self) -> FrameRotation {
        match self {
            Self::SharedHandle { rotation, .. } | Self::Nv12 { rotation, .. } => *rotation,
        }
    }

    /// Shared-texture import identity; generation disambiguates recycled handle values.
    #[must_use]
    pub fn shared_key(&self) -> Option<SharedSourceKey> {
        match self {
            Self::SharedHandle {
                handle,
                width,
                height,
                ..
            } => Some(SharedSourceKey {
                raw: handle.raw(),
                generation: handle.generation(),
                width: *width,
                height: *height,
            }),
            Self::Nv12 { .. } => None,
        }
    }
}

/// Identity of the currently imported zero-copy source texture.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SharedSourceKey {
    pub raw: usize,
    pub generation: u64,
    pub width: u32,
    pub height: u32,
}

#[derive(Debug, Clone, Default)]
pub struct CursorOverlayState {
    pub shape: Option<CursorRgba>,
    pub x_norm: f32,
    pub y_norm: f32,
    pub visible: bool,
}

/// Renderer-side telemetry for one viewport.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ViewportMetrics {
    pub frames_submitted: u64,
    pub frames_rendered: u64,
    pub zero_copy_imported: bool,
    pub last_import_error: Option<String>,
    pub last_source_size: (u32, u32),
    pub last_render_us: u64,
    pub max_render_us: u64,
    pub gpu_done_callbacks: u64,
}

struct ViewportInner {
    frame: Option<FrameUpload>,
    frame_serial: u64,
    cursor: CursorOverlayState,
    metrics: ViewportMetrics,
    last_upload_at: Option<Instant>,
    /// Consecutive frames arriving fast enough to need vsync-paced rendering.
    fast_frames: u32,
}

/// A frame interval at or below this is treated as active video (≥25 Hz).
/// Slower streams render once per decoded frame instead of waking every
/// display refresh.
const FAST_FRAME_INTERVAL: Duration = Duration::from_millis(40);
const FAST_FRAME_THRESHOLD: u32 = 2;
const FAST_FRAME_CAP: u32 = 4;

fn note_upload_timing(now: Instant, last: &mut Option<Instant>, fast: &mut u32) {
    if let Some(prev) = *last {
        if now.saturating_duration_since(prev) <= FAST_FRAME_INTERVAL {
            *fast = (*fast + 1).min(FAST_FRAME_CAP);
        } else {
            *fast = fast.saturating_sub(2);
        }
    }
    *last = Some(now);
}

/// Shared frame/cursor slot between the viewer decode thread and one or more
/// `nsh-gpu` renderers (one per OS window).
pub struct ViewportShared {
    inner: Mutex<ViewportInner>,
    waker: Mutex<Option<GpuWaker>>,
    gpu_done: Arc<AtomicU64>,
}

impl Default for ViewportShared {
    fn default() -> Self {
        Self::new()
    }
}

impl ViewportShared {
    #[must_use]
    pub fn new() -> Self {
        Self {
            inner: Mutex::new(ViewportInner {
                frame: None,
                frame_serial: 0,
                cursor: CursorOverlayState::default(),
                metrics: ViewportMetrics::default(),
                last_upload_at: None,
                fast_frames: 0,
            }),
            waker: Mutex::new(None),
            gpu_done: Arc::new(AtomicU64::new(0)),
        }
    }

    /// Accept a decoded frame from the H.264 decoder.
    pub fn submit_decoded(&self, frame: DecodedFrame) -> Result<(), &'static str> {
        let rotation = frame.meta.rotation;
        let upload = match frame.handle {
            NativeFrameHandle::D3d11SharedHandle(handle) if handle.raw() != 0 => {
                FrameUpload::SharedHandle {
                    handle,
                    width: frame.meta.width,
                    height: frame.meta.height,
                    rotation,
                }
            }
            NativeFrameHandle::Nv12Buffer {
                y_plane,
                uv_plane,
                y_stride,
                uv_stride,
            } if frame.meta.width > 0 && frame.meta.height > 0 => {
                let serial = {
                    let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
                    inner.frame_serial = inner.frame_serial.wrapping_add(1);
                    inner.frame_serial
                };
                FrameUpload::Nv12 {
                    y_plane: Arc::new(y_plane),
                    uv_plane: Arc::new(uv_plane),
                    y_stride,
                    uv_stride,
                    width: frame.meta.width,
                    height: frame.meta.height,
                    rotation,
                    serial,
                }
            }
            _ => return Err("unsupported decoded frame handle"),
        };
        self.submit_upload(upload);
        Ok(())
    }

    /// Install a frame slot directly (tests / synthetic sources).
    pub fn submit_upload(&self, upload: FrameUpload) {
        {
            let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.metrics.frames_submitted += 1;
            inner.metrics.last_source_size = (upload.width(), upload.height());
            inner.frame = Some(upload);
            let ViewportInner {
                last_upload_at,
                fast_frames,
                ..
            } = &mut *inner;
            note_upload_timing(Instant::now(), last_upload_at, fast_frames);
        }
        self.wake();
    }

    /// Whether frames are arriving fast enough that the renderer should keep
    /// the display clock ticking instead of waiting for each per-frame wake.
    #[must_use]
    pub fn is_animating(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .fast_frames
            >= FAST_FRAME_THRESHOLD
    }

    pub fn set_cursor_shape(&self, shape: CursorShape) -> CursorRgba {
        let rgba = cursor_shape_rgba(&shape);
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.cursor.visible = true;
        inner.cursor.shape = Some(rgba.clone());
        drop(inner);
        self.wake();
        rgba
    }

    pub fn set_cursor_position(&self, x_norm: f32, y_norm: f32) {
        if !x_norm.is_finite() || !y_norm.is_finite() {
            return;
        }
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.cursor.x_norm = x_norm.clamp(0.0, 1.0);
        inner.cursor.y_norm = y_norm.clamp(0.0, 1.0);
        drop(inner);
        self.wake();
    }

    pub fn set_cursor_visible(&self, visible: bool) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.cursor.visible = visible;
        drop(inner);
        self.wake();
    }

    pub fn clear(&self) {
        let mut inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        inner.frame = None;
        inner.cursor = CursorOverlayState::default();
        inner.last_upload_at = None;
        inner.fast_frames = 0;
        drop(inner);
        self.wake();
    }

    #[must_use]
    pub fn metrics(&self) -> ViewportMetrics {
        let mut metrics = self
            .inner
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .metrics
            .clone();
        metrics.gpu_done_callbacks = self.gpu_done.load(Ordering::Relaxed);
        metrics
    }

    fn wake(&self) {
        if let Ok(guard) = self.waker.lock()
            && let Some(waker) = guard.as_ref()
        {
            waker.wake();
        }
    }

    fn snapshot(&self) -> (Option<FrameUpload>, CursorOverlayState) {
        let inner = self.inner.lock().unwrap_or_else(|p| p.into_inner());
        (inner.frame.clone(), inner.cursor.clone())
    }
}

/// Convert NV12 planes into straight RGBA bytes (BT.709 limited range).
/// Returns an all-zero (black) buffer if the input is too short.
#[must_use]
pub fn nv12_to_rgba(
    y_plane: &[u8],
    uv_plane: &[u8],
    width: u32,
    height: u32,
    y_stride: u32,
    uv_stride: u32,
) -> Vec<u8> {
    let w = width as usize;
    let h = height as usize;
    let mut out = vec![0u8; w.saturating_mul(h).saturating_mul(4)];
    if w == 0 || h == 0 {
        return out;
    }
    let ys = y_stride as usize;
    let uvs = uv_stride as usize;
    if y_plane.len() < (h - 1).saturating_mul(ys) + w
        || uv_plane.len() < (h / 2).saturating_mul(uvs)
    {
        // Try a tight-stride interpretation if the declared stride is larger.
        if y_plane.len() < w * h || uv_plane.len() < w * (h / 2) {
            return out;
        }
    }
    let y_stride_eff = if y_plane.len() >= (h.saturating_sub(1)) * ys + w && ys >= w {
        ys
    } else {
        w
    };
    let uv_stride_eff = if uv_plane.len() >= (h / 2).saturating_mul(uvs) && uvs >= w {
        uvs
    } else {
        w
    };
    for row in 0..h {
        for col in 0..w {
            let y = y_plane.get(row * y_stride_eff + col).copied().unwrap_or(16);
            let uv_row = row / 2;
            let uv_col = (col / 2) * 2;
            let uv_idx = uv_row * uv_stride_eff + uv_col;
            let u = uv_plane.get(uv_idx).copied().unwrap_or(128);
            let v = uv_plane.get(uv_idx + 1).copied().unwrap_or(128);
            let yf = (f32::from(y) - 16.0).max(0.0) * 1.164;
            let uf = f32::from(u) - 128.0;
            let vf = f32::from(v) - 128.0;
            let r = (yf + 1.793 * vf).clamp(0.0, 255.0) as u8;
            let g = (yf - 0.213 * uf - 0.533 * vf).clamp(0.0, 255.0) as u8;
            let b = (yf + 2.112 * uf).clamp(0.0, 255.0) as u8;
            let out_idx = (row * w + col) * 4;
            out[out_idx] = r;
            out[out_idx + 1] = g;
            out[out_idx + 2] = b;
            out[out_idx + 3] = 255;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// wgpu renderer
// ---------------------------------------------------------------------------

const VIDEO_WGSL: &str = r#"
struct Params {
    rect: vec4<f32>,
    rot: vec4<f32>,
};
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;
@group(0) @binding(2) var<uniform> params: Params;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
    );
    var uvs = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
    );
    let c = corners[idx];
    var t = uvs[idx];
    let r = params.rot.x;
    if (r > 0.5 && r < 1.5) {
        t = vec2<f32>(t.y, 1.0 - t.x);
    } else if (r > 1.5 && r < 2.5) {
        t = vec2<f32>(1.0 - t.x, 1.0 - t.y);
    } else if (r > 2.5) {
        t = vec2<f32>(1.0 - t.y, t.x);
    }
    var out: VsOut;
    out.pos = vec4<f32>(c.x * params.rect.x + params.rect.z, c.y * params.rect.y + params.rect.w, 0.0, 1.0);
    out.uv = t;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_samp, in.uv);
}
"#;

const CURSOR_WGSL: &str = r#"
struct Params {
    rect: vec4<f32>,
    rot: vec4<f32>,
};
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;
@group(0) @binding(2) var<uniform> params: Params;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var corners = array<vec2<f32>, 4>(
        vec2<f32>(-1.0, -1.0),
        vec2<f32>( 1.0, -1.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 1.0,  1.0),
    );
    var uvs = array<vec2<f32>, 4>(
        vec2<f32>(0.0, 1.0),
        vec2<f32>(1.0, 1.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(1.0, 0.0),
    );
    let c = corners[idx];
    var t = uvs[idx];
    let r = params.rot.x;
    if (r > 0.5 && r < 1.5) {
        t = vec2<f32>(t.y, 1.0 - t.x);
    } else if (r > 1.5 && r < 2.5) {
        t = vec2<f32>(1.0 - t.x, 1.0 - t.y);
    } else if (r > 2.5) {
        t = vec2<f32>(1.0 - t.y, t.x);
    }
    var out: VsOut;
    out.pos = vec4<f32>(c.x * params.rect.z + params.rect.x, c.y * params.rect.w + params.rect.y, 0.0, 1.0);
    out.uv = t;
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_samp, in.uv);
}
"#;

fn f32x8_bytes(values: [f32; 8]) -> [u8; 32] {
    let mut out = [0u8; 32];
    for (index, value) in values.iter().enumerate() {
        out[index * 4..index * 4 + 4].copy_from_slice(&value.to_le_bytes());
    }
    out
}

/// `nsh-gpu` renderer bound to one [`ViewportShared`].
pub struct ViewportRenderer {
    shared: Arc<ViewportShared>,
    pipeline: Option<wgpu::RenderPipeline>,
    cursor_pipeline: Option<wgpu::RenderPipeline>,
    pipeline_format: Option<wgpu::TextureFormat>,
    bind_group_layout: Option<wgpu::BindGroupLayout>,
    sampler: Option<wgpu::Sampler>,
    uniform: Option<wgpu::Buffer>,
    cursor_uniform: Option<wgpu::Buffer>,
    source_bind_group: Option<wgpu::BindGroup>,
    imported: Option<wgpu::Texture>,
    source_key: Option<SharedSourceKey>,
    active_sync: Option<ActiveSharedSync>,
    cpu_serial: u64,
    cpu_texture: Option<wgpu::Texture>,
    cursor_bind_group: Option<wgpu::BindGroup>,
    cursor_texture: Option<wgpu::Texture>,
    cursor_hash: u32,
}

/// D3D12 fence state for the currently displayed shared texture; when the
/// upload is replaced we stage `Signal(consumed_value)` after the next GPU submit.
struct ActiveSharedSync {
    fence: ID3D12Fence,
    consumed_value: u64,
}

impl ViewportRenderer {
    #[must_use]
    pub fn new(shared: Arc<ViewportShared>) -> Self {
        Self {
            shared,
            pipeline: None,
            cursor_pipeline: None,
            pipeline_format: None,
            bind_group_layout: None,
            sampler: None,
            uniform: None,
            cursor_uniform: None,
            source_bind_group: None,
            imported: None,
            source_key: None,
            active_sync: None,
            cpu_serial: 0,
            cpu_texture: None,
            cursor_bind_group: None,
            cursor_texture: None,
            cursor_hash: 0,
        }
    }

    fn ensure_resources(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        if self.pipeline_format == Some(format) && self.pipeline.is_some() {
            return;
        }
        let bgl = self.bind_group_layout.get_or_insert_with(|| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("rustmote-viewport-bgl"),
                entries: &[
                    wgpu::BindGroupLayoutEntry {
                        binding: 0,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Texture {
                            sample_type: wgpu::TextureSampleType::Float { filterable: true },
                            view_dimension: wgpu::TextureViewDimension::D2,
                            multisampled: false,
                        },
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 1,
                        visibility: wgpu::ShaderStages::FRAGMENT,
                        ty: wgpu::BindingType::Sampler(wgpu::SamplerBindingType::Filtering),
                        count: None,
                    },
                    wgpu::BindGroupLayoutEntry {
                        binding: 2,
                        visibility: wgpu::ShaderStages::VERTEX,
                        ty: wgpu::BindingType::Buffer {
                            ty: wgpu::BufferBindingType::Uniform,
                            has_dynamic_offset: false,
                            min_binding_size: wgpu::BufferSize::new(32),
                        },
                        count: None,
                    },
                ],
            })
        });
        self.sampler.get_or_insert_with(|| {
            device.create_sampler(&wgpu::SamplerDescriptor {
                label: Some("rustmote-viewport-sampler"),
                mag_filter: wgpu::FilterMode::Linear,
                min_filter: wgpu::FilterMode::Linear,
                ..Default::default()
            })
        });
        self.uniform.get_or_insert_with(|| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rustmote-video-uniform"),
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        self.cursor_uniform.get_or_insert_with(|| {
            device.create_buffer(&wgpu::BufferDescriptor {
                label: Some("rustmote-cursor-uniform"),
                size: 32,
                usage: wgpu::BufferUsages::UNIFORM | wgpu::BufferUsages::COPY_DST,
                mapped_at_creation: false,
            })
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rustmote-viewport-layout"),
            bind_group_layouts: &[Some(bgl)],
            immediate_size: 0,
        });
        let make_pipeline = |label: &str, shader_src: &str, blend: Option<wgpu::BlendState>| {
            let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
                label: Some(label),
                source: wgpu::ShaderSource::Wgsl(shader_src.into()),
            });
            device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
                label: Some(label),
                layout: Some(&layout),
                vertex: wgpu::VertexState {
                    module: &shader,
                    entry_point: Some("vs_main"),
                    buffers: &[],
                    compilation_options: Default::default(),
                },
                fragment: Some(wgpu::FragmentState {
                    module: &shader,
                    entry_point: Some("fs_main"),
                    targets: &[Some(wgpu::ColorTargetState {
                        format,
                        blend,
                        write_mask: wgpu::ColorWrites::ALL,
                    })],
                    compilation_options: Default::default(),
                }),
                // Both WGSL shaders emit one 4-vertex quad; TriangleList would
                // draw only the first half-rectangle triangle of the video/cursor.
                primitive: wgpu::PrimitiveState {
                    topology: wgpu::PrimitiveTopology::TriangleStrip,
                    ..Default::default()
                },
                depth_stencil: None,
                multisample: wgpu::MultisampleState::default(),
                multiview_mask: None,
                cache: None,
            })
        };
        self.pipeline = Some(make_pipeline("rustmote-video-pipeline", VIDEO_WGSL, None));
        self.cursor_pipeline = Some(make_pipeline(
            "rustmote-cursor-pipeline",
            CURSOR_WGSL,
            Some(wgpu::BlendState::ALPHA_BLENDING),
        ));
        self.pipeline_format = Some(format);
    }

    fn make_bind_group(
        &self,
        device: &wgpu::Device,
        view: &wgpu::TextureView,
        buffer: &wgpu::Buffer,
        label: &str,
    ) -> Option<wgpu::BindGroup> {
        let layout = self.bind_group_layout.as_ref()?;
        let sampler = self.sampler.as_ref()?;
        Some(device.create_bind_group(&wgpu::BindGroupDescriptor {
            label: Some(label),
            layout,
            entries: &[
                wgpu::BindGroupEntry {
                    binding: 0,
                    resource: wgpu::BindingResource::TextureView(view),
                },
                wgpu::BindGroupEntry {
                    binding: 1,
                    resource: wgpu::BindingResource::Sampler(sampler),
                },
                wgpu::BindGroupEntry {
                    binding: 2,
                    resource: wgpu::BindingResource::Buffer(wgpu::BufferBinding {
                        buffer,
                        offset: 0,
                        size: wgpu::BufferSize::new(32),
                    }),
                },
            ],
        }))
    }

    /// Stage `Signal(consumed)` for the previously displayed shared texture so
    /// the D3D11 producer may safely reuse/close its slot after this frame.
    fn retire_active_sync(&mut self, queue: &wgpu::Queue) {
        if let Some(active) = self.active_sync.take()
            && let Some(hal_queue) = unsafe { queue.as_hal::<wgpu::hal::api::Dx12>() }
        {
            hal_queue.add_signal_fence(active.fence, active.consumed_value);
        }
    }

    /// Clear the imported source (upload removed) including stale cache keys.
    fn clear_source(&mut self, queue: &wgpu::Queue) {
        self.retire_active_sync(queue);
        self.source_key = None;
        self.source_bind_group = None;
        self.imported = None;
        self.cpu_texture = None;
        self.cpu_serial = 0;
    }

    /// Import a D3D11 NT shared BGRA texture into the wgpu DX12 device via
    /// `OpenSharedHandle` (zero-copy, Gate A path), and enqueue the shared
    /// fence wait for the producing D3D11 blit.
    fn import_shared_texture(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        handle: &SharedTextureHandle,
        width: u32,
        height: u32,
        sync: Option<&WinFrameSync>,
    ) -> Result<wgpu::Texture, String> {
        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

        let raw_handle = handle.raw();
        // SAFETY: opens a live NT shared D3D11 texture handle on the wgpu DX12 device.
        let outcome = (|| unsafe {
            let Some(hal_dev) = device.as_hal::<wgpu::hal::api::Dx12>() else {
                return Err("nsh-gpu device is not on the DX12 backend".to_string());
            };
            let raw_d3d12 = hal_dev.raw_device();
            let mut resource: Option<ID3D12Resource> = None;
            raw_d3d12
                .OpenSharedHandle(HANDLE(raw_handle as *mut core::ffi::c_void), &mut resource)
                .map_err(|err| format!("ID3D12Device::OpenSharedHandle: {err}"))?;
            let resource = resource.ok_or_else(|| "OpenSharedHandle returned None".to_string())?;
            let mut active_sync = None;
            if let Some(sync) = sync {
                let mut fence: Option<ID3D12Fence> = None;
                raw_d3d12
                    .OpenSharedHandle(
                        HANDLE(sync.fence_handle() as *mut core::ffi::c_void),
                        &mut fence,
                    )
                    .map_err(|err| format!("ID3D12Device::OpenSharedHandle(fence): {err}"))?;
                let fence = fence.ok_or_else(|| "OpenSharedHandle(fence) returned None".to_string())?;
                let hal_queue = queue
                    .as_hal::<wgpu::hal::api::Dx12>()
                    .ok_or_else(|| "wgpu queue is not on the DX12 backend".to_string())?;
                hal_queue.add_wait_fence(fence.clone(), sync.produced_value());
                active_sync = Some(ActiveSharedSync {
                    fence,
                    consumed_value: sync.consumed_value(),
                });
            }
            let size = wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            };
            let hal_tex = wgpu::hal::dx12::Device::texture_from_raw(
                resource,
                wgpu::TextureFormat::Bgra8Unorm,
                wgpu::TextureDimension::D2,
                size,
                1,
                1,
            );
            let texture = device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                hal_tex,
                &wgpu::TextureDescriptor {
                    label: Some("rustmote-remote-frame"),
                    size,
                    mip_level_count: 1,
                    sample_count: 1,
                    dimension: wgpu::TextureDimension::D2,
                    format: wgpu::TextureFormat::Bgra8Unorm,
                    usage: wgpu::TextureUsages::TEXTURE_BINDING,
                    view_formats: &[],
                },
                wgpu::TextureUses::RESOURCE,
            );
            Ok((texture, active_sync))
        })();
        match outcome {
            Ok((texture, active_sync)) => {
                self.active_sync = active_sync;
                let mut inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
                inner.metrics.zero_copy_imported = true;
                inner.metrics.last_import_error = None;
                Ok(texture)
            }
            Err(err) => {
                self.active_sync = None;
                let mut inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
                inner.metrics.zero_copy_imported = false;
                inner.metrics.last_import_error = Some(err.clone());
                Err(err)
            }
        }
    }

    fn upload_rgba_texture(
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        label: &str,
        width: u32,
        height: u32,
        rgba: &[u8],
    ) -> Option<wgpu::Texture> {
        if width == 0 || height == 0 || rgba.len() < (width as usize) * (height as usize) * 4 {
            return None;
        }
        let texture = device.create_texture(&wgpu::TextureDescriptor {
            label: Some(label),
            size: wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
            mip_level_count: 1,
            sample_count: 1,
            dimension: wgpu::TextureDimension::D2,
            format: wgpu::TextureFormat::Rgba8Unorm,
            usage: wgpu::TextureUsages::TEXTURE_BINDING | wgpu::TextureUsages::COPY_DST,
            view_formats: &[],
        });
        queue.write_texture(
            wgpu::TexelCopyTextureInfo {
                texture: &texture,
                mip_level: 0,
                origin: wgpu::Origin3d::ZERO,
                aspect: wgpu::TextureAspect::All,
            },
            &rgba[..(width as usize) * (height as usize) * 4],
            wgpu::TexelCopyBufferLayout {
                offset: 0,
                bytes_per_row: Some(width * 4),
                rows_per_image: Some(height),
            },
            wgpu::Extent3d {
                width,
                height,
                depth_or_array_layers: 1,
            },
        );
        Some(texture)
    }

    fn ensure_source(&mut self, device: &wgpu::Device, queue: &wgpu::Queue, upload: &FrameUpload) {
        match upload {
            FrameUpload::SharedHandle {
                handle,
                width,
                height,
                ..
            } => {
                let key = upload.shared_key();
                if self.source_bind_group.is_some() && self.source_key == key {
                    return;
                }
                // Old shared source is no longer used by the upcoming draw;
                // queue its consumed signal for this submit.
                self.retire_active_sync(queue);
                self.source_key = None;
                let sync = handle
                    .sync()
                    .and_then(|sync| sync.as_any().downcast_ref::<WinFrameSync>());
                match self.import_shared_texture(device, queue, handle, *width, *height, sync) {
                    Ok(texture) => {
                        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                        if let Some(buffer) = self.uniform.clone() {
                            self.source_bind_group =
                                self.make_bind_group(device, &view, &buffer, "rustmote-source-bg");
                        }
                        self.imported = Some(texture);
                        self.source_key = key;
                        self.cpu_texture = None;
                        self.cpu_serial = 0;
                    }
                    Err(_) => {
                        self.source_bind_group = None;
                        self.imported = None;
                        self.cpu_texture = None;
                        self.source_key = None;
                    }
                }
            }
            FrameUpload::Nv12 {
                y_plane,
                uv_plane,
                y_stride,
                uv_stride,
                width,
                height,
                serial,
                ..
            } => {
                if self.source_bind_group.is_some() && self.cpu_serial == *serial {
                    return;
                }
                // Switching from zero-copy to CPU uploads retires the shared source.
                self.retire_active_sync(queue);
                self.source_key = None;
                self.cpu_serial = *serial;
                let rgba = nv12_to_rgba(y_plane, uv_plane, *width, *height, *y_stride, *uv_stride);
                if let Some(texture) = Self::upload_rgba_texture(
                    device,
                    queue,
                    "rustmote-nv12-rgba",
                    *width,
                    *height,
                    &rgba,
                ) {
                    let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
                    if let Some(buffer) = self.uniform.clone() {
                        self.source_bind_group =
                            self.make_bind_group(device, &view, &buffer, "rustmote-source-bg");
                    }
                    self.imported = None;
                    self.cpu_texture = Some(texture);
                }
            }
        }
    }

    fn ensure_cursor(
        &mut self,
        device: &wgpu::Device,
        queue: &wgpu::Queue,
        cursor: &CursorOverlayState,
    ) {
        let Some(shape) = cursor.shape.as_ref() else {
            self.cursor_bind_group = None;
            return;
        };
        if self.cursor_bind_group.is_some() && self.cursor_hash == shape.hash {
            return;
        }
        let Some(texture) = Self::upload_rgba_texture(
            device,
            queue,
            "rustmote-cursor-rgba",
            shape.width,
            shape.height,
            &shape.rgba,
        ) else {
            self.cursor_bind_group = None;
            return;
        };
        let view = texture.create_view(&wgpu::TextureViewDescriptor::default());
        if let Some(buffer) = self.cursor_uniform.clone() {
            self.cursor_bind_group =
                self.make_bind_group(device, &view, &buffer, "rustmote-cursor-bg");
        }
        self.cursor_texture = Some(texture);
        self.cursor_hash = shape.hash;
    }
}

impl GpuRenderer for ViewportRenderer {
    fn animating(&self) -> bool {
        self.shared.is_animating()
    }

    fn prepare(&mut self, cx: &GpuContext<'_>) {
        if let Ok(mut waker) = self.shared.waker.lock() {
            *waker = Some(cx.waker());
        }
        self.ensure_resources(cx.device(), wgpu::TextureFormat::Bgra8Unorm);
    }

    fn render(&mut self, frame: &mut GpuFrame<'_>) {
        let started = Instant::now();
        let device = frame.device();
        let queue = frame.queue();
        let format = frame.format();
        self.ensure_resources(device, format);

        let view_w = frame.width() as f32;
        let view_h = frame.height() as f32;
        let (upload, cursor) = self.shared.snapshot();

        // Source texture + bind group.
        if let Some(upload) = upload.as_ref() {
            self.ensure_source(device, queue, upload);
        } else {
            self.clear_source(queue);
        }
        self.ensure_cursor(device, queue, &cursor);

        // Uniforms.
        if let (Some(upload), Some(uniform)) = (upload.as_ref(), self.uniform.as_ref())
            && let Some(params) = video_shader_params(
                view_w,
                view_h,
                upload.width(),
                upload.height(),
                upload.rotation(),
            )
        {
            queue.write_buffer(uniform, 0, &f32x8_bytes(params));
        }
        if let (Some(upload), Some(shape), Some(uniform)) = (
            upload.as_ref(),
            cursor.shape.as_ref(),
            self.cursor_uniform.as_ref(),
        ) && cursor.visible
            && let Some(rect) = compute_video_rect(
                view_w,
                view_h,
                upload.width(),
                upload.height(),
                upload.rotation(),
            )
        {
            let params = cursor_shader_params(
                rect,
                view_w,
                view_h,
                upload.width(),
                upload.height(),
                cursor.x_norm,
                cursor.y_norm,
                shape.width,
                shape.height,
                shape.hotspot_x,
                shape.hotspot_y,
                upload.rotation(),
            );
            queue.write_buffer(uniform, 0, &f32x8_bytes(params));
        }

        {
            let target = frame.target().clone();
            let mut pass = frame
                .encoder()
                .begin_render_pass(&wgpu::RenderPassDescriptor {
                    label: Some("rustmote-viewport-pass"),
                    color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                        view: &target,
                        resolve_target: None,
                        depth_slice: None,
                        ops: wgpu::Operations {
                            // MHK Studio stage (#16171B): neutral letterbox canvas.
                            load: wgpu::LoadOp::Clear(wgpu::Color {
                                r: 0.086_274_51,
                                g: 0.090_196_08,
                                b: 0.105_882_35,
                                a: 1.0,
                            }),
                            store: wgpu::StoreOp::Store,
                        },
                    })],
                    depth_stencil_attachment: None,
                    timestamp_writes: None,
                    occlusion_query_set: None,
                    multiview_mask: None,
                });
            if let (Some(pipeline), Some(bg)) =
                (self.pipeline.as_ref(), self.source_bind_group.as_ref())
                && upload.is_some()
            {
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..4, 0..1);
            }
            if cursor.visible
                && upload.is_some()
                && let (Some(pipeline), Some(bg)) = (
                    self.cursor_pipeline.as_ref(),
                    self.cursor_bind_group.as_ref(),
                )
            {
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..4, 0..1);
            }
        }

        let gpu_done = Arc::clone(&self.shared.gpu_done);
        frame.on_gpu_done(move || {
            gpu_done.fetch_add(1, Ordering::Relaxed);
        });

        let render_us = started.elapsed().as_micros() as u64;
        {
            let mut inner = self.shared.inner.lock().unwrap_or_else(|p| p.into_inner());
            inner.metrics.frames_rendered += 1;
            inner.metrics.last_render_us = render_us;
            inner.metrics.max_render_us = inner.metrics.max_render_us.max(render_us);
        }
    }
}

// ---------------------------------------------------------------------------
// 1-window-per-monitor planning + spawning
// ---------------------------------------------------------------------------

/// Window descriptor for one remote monitor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MonitorWindowSpec {
    pub monitor_id: u8,
    pub title: String,
    pub size: (i32, i32),
}

/// Pure plan of the windows the 1-window-per-monitor mode opens: one per
/// known monitor, deduplicated by monitor id, ordered by id.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiWindowPlan {
    windows: BTreeMap<u8, MonitorWindowSpec>,
}

impl MultiWindowPlan {
    /// Build a plan for `monitors` (`(wire_id, name)` pairs). If `only` is
    /// given, only those monitor ids are opened.
    #[must_use]
    pub fn for_monitors(monitors: &[(u8, String)], only: Option<&[u8]>, size: (i32, i32)) -> Self {
        let mut windows = BTreeMap::new();
        for (id, name) in monitors {
            if let Some(only) = only
                && !only.contains(id)
            {
                continue;
            }
            windows.entry(*id).or_insert_with(|| MonitorWindowSpec {
                monitor_id: *id,
                title: format!("Rustmote — Monitor {id} ({name})"),
                size,
            });
        }
        Self { windows }
    }

    pub fn windows(&self) -> impl Iterator<Item = &MonitorWindowSpec> {
        self.windows.values()
    }

    #[must_use]
    pub fn len(&self) -> usize {
        self.windows.len()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.windows.is_empty()
    }

    #[must_use]
    pub fn contains(&self, monitor_id: u8) -> bool {
        self.windows.contains_key(&monitor_id)
    }

    /// Close one window (the caller unsubscribes that monitor's lazy host
    /// stream). Returns true when a window was removed.
    pub fn close(&mut self, monitor_id: u8) -> bool {
        self.windows.remove(&monitor_id).is_some()
    }

    /// Monitor ids in display order.
    #[must_use]
    pub fn monitor_ids(&self) -> Vec<u8> {
        self.windows.keys().copied().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use bytes::Bytes;
    use rustmote_proto::DatagramFlags;

    fn shape_header(
        monitor: u8,
        stream_gen: u8,
        hash: u32,
        idx: u16,
        count: u16,
    ) -> DatagramHeader {
        DatagramHeader {
            kind: DatagramKind::CursorShape,
            monitor_id: monitor,
            flags: DatagramFlags::EMPTY,
            stream_gen,
            frame_id: hash,
            chunk_idx: idx,
            chunk_count: count,
            capture_ts_us: 0,
        }
    }

    fn color_shape(w: u32, h: u32) -> CursorShape {
        // 2x2 BGRA cursor: top-left opaque red, top-right transparent green,
        // bottom-left opaque blue, bottom-right opaque white.
        let mut px = vec![
            0, 0, 255, 255, // BGRA red opaque
            0, 255, 0, 0, // green with alpha 0 -> transparent
            255, 0, 0, 128, // BGRA blue, nonzero alpha -> opaque
            255, 255, 255, 255, // white
        ];
        px.resize((w * h * 4) as usize, 0);
        CursorShape::new(2, w, h, w * 4, 1, 1, px).unwrap()
    }

    #[test]
    fn fast_frame_cadence_enables_vsync_animation_and_idle_disables_it() {
        let start = Instant::now();
        let mut last = None;
        let mut fast = 0u32;
        note_upload_timing(start, &mut last, &mut fast);
        assert_eq!(fast, 0);

        // Three 60 Hz frames are enough to keep the display clock ticking.
        for i in 1..=3u32 {
            note_upload_timing(
                start + Duration::from_millis(u64::from(i) * 16),
                &mut last,
                &mut fast,
            );
        }
        assert!(fast >= FAST_FRAME_THRESHOLD);

        // A static screen only sends repeat frames at ~10 Hz: stop animating.
        for i in 4..=6u32 {
            note_upload_timing(
                start + Duration::from_millis(u64::from(i) * 100),
                &mut last,
                &mut fast,
            );
        }
        assert!(fast < FAST_FRAME_THRESHOLD);
    }

    #[test]
    fn color_cursor_converts_to_straight_rgba_with_transparency() {
        let shape = color_shape(2, 2);
        let rgba = cursor_shape_rgba(&shape);
        assert_eq!((rgba.width, rgba.height), (2, 2));
        assert_eq!(rgba.hotspot_x, 1);
        assert_eq!(&rgba.rgba[0..4], &[255, 0, 0, 255]); // red
        assert_eq!(&rgba.rgba[4..8], &[0, 0, 0, 0]); // transparent
        assert_eq!(&rgba.rgba[8..12], &[0, 0, 255, 128]); // blue, AA alpha preserved
        assert_eq!(&rgba.rgba[12..16], &[255, 255, 255, 255]); // white
    }

    #[test]
    fn legacy_cursor_with_zero_alpha_is_opaque() {
        let bitmap = vec![10, 20, 30, 0, 40, 50, 60, 0];
        let shape = CursorShape::new(2, 2, 1, 8, 0, 0, bitmap).unwrap();
        let rgba = cursor_shape_rgba(&shape);
        for pixel in rgba.rgba.chunks_exact(4) {
            assert_eq!(pixel[3], 255, "legacy color cursor must be opaque");
        }
        assert_eq!(&rgba.rgba[0..4], &[30, 20, 10, 255]);
    }

    #[test]
    fn monochrome_cursor_combines_and_xor_masks() {
        // 2x2, pitch = 1 byte/row: AND row0 = 0b0000_0000 (all 0), row1 = 0b1000_0000;
        // XOR row0 = 0b0100_0000, row1 = 0b0000_0000.
        // Pixel (0,0): and=0 xor=0 -> black; (1,0): and=0 xor=1 -> white.
        // Pixel (0,1): and=1 xor=0 -> transparent; (1,1): and=0 xor=0 -> black.
        let bitmap = vec![0x00, 0x80, 0x40, 0x00];
        let shape = CursorShape::new(1, 2, 2, 1, 0, 0, bitmap).unwrap();
        let rgba = cursor_shape_rgba(&shape);
        assert_eq!(&rgba.rgba[0..4], &[0, 0, 0, 255]);
        assert_eq!(&rgba.rgba[4..8], &[255, 255, 255, 255]);
        assert_eq!(&rgba.rgba[8..12], &[0, 0, 0, 0]);
        assert_eq!(&rgba.rgba[12..16], &[0, 0, 0, 255]);
    }

    #[test]
    fn masked_color_cursor_uses_fourth_byte_as_mask() {
        let bitmap = vec![
            1, 2, 3, 0xFF, // paint RGB (3,2,1)
            4, 5, 6, 0x00, // masked out
        ];
        let shape = CursorShape::new(4, 2, 1, 8, 0, 0, bitmap).unwrap();
        let rgba = cursor_shape_rgba(&shape);
        assert_eq!(&rgba.rgba[0..4], &[3, 2, 1, 255]);
        assert_eq!(&rgba.rgba[4..8], &[0, 0, 0, 0]);
    }

    #[test]
    fn cursor_shape_assembler_reassembles_chunks_and_verifies_hash() {
        let shape = color_shape(64, 64);
        let payload = shape.encode_payload().unwrap();
        let chunk_size = 200usize;
        let chunks: Vec<Bytes> = payload
            .chunks(chunk_size)
            .map(Bytes::copy_from_slice)
            .collect();
        let count = chunks.len() as u16;
        assert!(count > 1);
        let mut assembler = CursorShapeAssembler::new();
        let mut out = None;
        // Deliver out of order around a duplicate chunk.
        let order: Vec<usize> = (0..chunks.len()).rev().collect();
        for idx in order {
            let header = shape_header(1, 3, shape.hash, idx as u16, count);
            if let Some(done) = assembler.push(header, chunks[idx].clone()) {
                out = Some(done);
            }
        }
        let decoded = out.expect("shape completed");
        assert_eq!(decoded, shape);
    }

    #[test]
    fn cursor_shape_assembler_drops_partial_on_new_hash_and_bad_chunks() {
        let shape = color_shape(64, 64);
        let payload = shape.encode_payload().unwrap();
        let chunks: Vec<Bytes> = payload.chunks(100).map(Bytes::copy_from_slice).collect();
        let count = chunks.len() as u16;
        let mut assembler = CursorShapeAssembler::new();
        assert!(
            assembler
                .push(shape_header(1, 1, shape.hash, 0, count), chunks[0].clone())
                .is_none()
        );
        // New hash resets the partial state; a different shape completes cleanly.
        let other = color_shape(32, 32);
        let other_payload = other.encode_payload().unwrap();
        let other_chunks: Vec<Bytes> = other_payload
            .chunks(100)
            .map(Bytes::copy_from_slice)
            .collect();
        let mut it = other_chunks.len() as u16;
        for (idx, chunk) in other_chunks.into_iter().enumerate() {
            let header = shape_header(1, 1, other.hash, idx as u16, it);
            it = header.chunk_count;
            if let Some(done) = assembler.push(header, chunk) {
                assert_eq!(done, other);
                it = 999; // mark completion
            }
        }
        assert_eq!(it, 999, "second shape should have completed");
        // Out-of-range chunk indices are ignored.
        let bad = DatagramHeader {
            chunk_count: 2,
            chunk_idx: 5,
            ..shape_header(1, 1, 7, 0, 2)
        };
        assert!(assembler.push(bad, Bytes::from_static(&[1])).is_none());
        // Hash mismatch between header and encoded payload is rejected.
        let tampered = shape_header(1, 1, 0xDEAD_BEEF, 0, 1);
        assert!(assembler.push(tampered, Bytes::from(payload)).is_none());
    }

    #[test]
    fn letterbox_layout_preserves_aspect_for_landscape_and_portrait() {
        let landscape = compute_video_rect(1600.0, 900.0, 1920, 1080, FrameRotation::Deg0).unwrap();
        assert!((landscape.width - 1600.0).abs() < 0.01);
        assert!((landscape.height - 900.0).abs() < 0.01);
        assert!(landscape.x.abs() < 0.01 && landscape.y.abs() < 0.01);

        // Portrait Android phone (1080x2400) in a landscape viewport.
        let portrait = compute_video_rect(1600.0, 900.0, 1080, 2400, FrameRotation::Deg0).unwrap();
        assert!((portrait.height - 900.0).abs() < 0.01);
        assert!((portrait.width - 900.0 * 1080.0 / 2400.0).abs() < 0.01);
        assert!((portrait.x - (1600.0 - portrait.width) * 0.5).abs() < 0.01);
        assert!(portrait.y.abs() < 0.01);

        // Rotation swaps displayed dimensions: 1080x2400 rotated 90° displays
        // as 2400x1080 (20:9), so it letterboxes vertically in 1600x900.
        let rotated = compute_video_rect(1600.0, 900.0, 1080, 2400, FrameRotation::Deg90).unwrap();
        assert!((rotated.width - 1600.0).abs() < 0.01);
        assert!((rotated.height - 720.0).abs() < 0.01);
        assert!((rotated.y - 90.0).abs() < 0.01);
        assert!(compute_video_rect(0.0, 900.0, 1920, 1080, FrameRotation::Deg0).is_none());
        assert!(compute_video_rect(1600.0, 900.0, 0, 1080, FrameRotation::Deg0).is_none());
    }

    #[test]
    fn video_shader_params_center_letterboxed_quad() {
        let params = video_shader_params(1600.0, 900.0, 1080, 2400, FrameRotation::Deg0).unwrap();
        assert!(
            (params[0] - 0.253_125).abs() < 1e-5,
            "scale_x={}",
            params[0]
        );
        assert!((params[1] - 1.0).abs() < 1e-5);
        assert!(params[2].abs() < 1e-5, "offset_x={}", params[2]);
        assert!(params[3].abs() < 1e-5, "offset_y={}", params[3]);
        assert_eq!(params[4], 0.0);
    }

    #[test]
    fn cursor_placement_tracks_normalized_position_and_rotation() {
        // Full-viewport 1920x1080 video; 32x32 cursor with 16,16 hotspot (center)
        // placed at normalized (0.5, 0.5) lands at NDC (0, 0) with half-size
        // 32/1920 and 32/1080.
        let rect = VideoRect {
            x: 0.0,
            y: 0.0,
            width: 1920.0,
            height: 1080.0,
        };
        let p = cursor_shader_params(
            rect,
            1920.0,
            1080.0,
            1920,
            1080,
            0.5,
            0.5,
            32,
            32,
            16,
            16,
            FrameRotation::Deg0,
        );
        assert!(p[0].abs() < 1e-5, "center_x={}", p[0]);
        assert!(p[1].abs() < 1e-5, "center_y={}", p[1]);
        assert!((p[2] - 32.0 / 1920.0).abs() < 1e-6);
        assert!((p[3] - 32.0 / 1080.0).abs() < 1e-6);
        assert_eq!(p[4], 0.0);

        // Placement in the top-left corner with zero hotspot: cursor center is
        // at +(half width) from the left/top edges in NDC.
        let p = cursor_shader_params(
            rect,
            1920.0,
            1080.0,
            1920,
            1080,
            0.0,
            0.0,
            32,
            32,
            0,
            0,
            FrameRotation::Deg0,
        );
        assert!(
            (p[0] - (-1.0 + 32.0 / 1920.0)).abs() < 1e-6,
            "center_x={}",
            p[0]
        );
        assert!(
            (p[1] - (1.0 - 32.0 / 1080.0)).abs() < 1e-6,
            "center_y={}",
            p[1]
        );

        // Under 90° rotation a 32x16 cursor displays as 16x32; the source
        // hotspot (0,0) maps to the top-right corner in display orientation.
        let p_rot = cursor_shader_params(
            rect,
            1920.0,
            1080.0,
            1080,
            1920,
            0.5,
            0.5,
            32,
            16,
            0,
            0,
            FrameRotation::Deg90,
        );
        assert!(
            (p_rot[2] - 16.0 / 1920.0).abs() < 1e-6,
            "half_w={}",
            p_rot[2]
        );
        assert!(
            (p_rot[3] - 32.0 / 1080.0).abs() < 1e-6,
            "half_h={}",
            p_rot[3]
        );
        assert_eq!(p_rot[4], 1.0);
    }

    #[test]
    fn nv12_converts_known_values_and_handles_short_buffers() {
        // 2x2 all-black limited-range Y=16, UV=128 => black pixels.
        let y = vec![16u8; 4];
        let uv = vec![128u8; 2];
        let rgba = nv12_to_rgba(&y, &uv, 2, 2, 2, 2);
        assert_eq!(rgba.len(), 16);
        for pixel in rgba.chunks_exact(4) {
            assert_eq!(pixel[0..3], [0, 0, 0]);
            assert_eq!(pixel[3], 255);
        }
        // Pure white (Y=235, UV=128) converts near white.
        let y = vec![235u8; 4];
        let rgba = nv12_to_rgba(&y, &uv, 2, 2, 2, 2);
        assert!(rgba[0] >= 250 && rgba[1] >= 250 && rgba[2] >= 250);
        // Short buffers are safe (black output).
        let rgba = nv12_to_rgba(&[], &[], 2, 2, 2, 2);
        assert_eq!(rgba, vec![0u8; 16]);
    }

    #[test]
    fn viewport_shared_tracks_cursor_pos_and_shape() {
        let shared = ViewportShared::new();
        let shape = color_shape(2, 2);
        shared.set_cursor_shape(shape.clone());
        shared.set_cursor_position(0.25, 0.75);
        shared.set_cursor_position(f32::NAN, 0.5);
        let (_, cursor) = shared.snapshot();
        assert_eq!(cursor.x_norm, 0.25);
        assert_eq!(cursor.y_norm, 0.75);
        assert!(cursor.visible);
        assert_eq!(cursor.shape.as_ref().unwrap().hash, shape.hash);
        shared.set_cursor_visible(false);
        let (_, cursor) = shared.snapshot();
        assert!(!cursor.visible);
        shared.clear();
        let (frame, cursor) = shared.snapshot();
        assert!(frame.is_none());
        assert!(cursor.shape.is_none());
    }

    #[test]
    fn viewport_shared_accepts_decoded_handles_and_rejects_unknown() {
        use rustmote_core::{FrameMeta, MonitorId};
        let shared = ViewportShared::new();
        let meta = FrameMeta {
            monitor_id: MonitorId(1),
            stream_gen: 2,
            capture_ts_us: 5,
            width: 1280,
            height: 720,
            rotation: FrameRotation::Deg0,
        };
        shared
            .submit_decoded(DecodedFrame {
                meta,
                handle: NativeFrameHandle::D3d11SharedHandle(
                    SharedTextureHandle::borrowed(0x1234, 1),
                ),
            })
            .unwrap();
        let (upload, _) = shared.snapshot();
        match upload.expect("frame") {
            FrameUpload::SharedHandle { handle, width, .. } => {
                assert_eq!(handle.raw(), 0x1234);
                assert_eq!(handle.generation(), 1);
                assert_eq!(width, 1280);
            }
            other => panic!("unexpected upload: {other:?}"),
        }
        assert!(
            shared
                .submit_decoded(DecodedFrame {
                    meta,
                    handle: NativeFrameHandle::D3d11SharedHandle(
                        SharedTextureHandle::borrowed(0, 1),
                    ),
                })
                .is_err()
        );
        assert_eq!(shared.metrics().frames_submitted, 1);
    }

    #[test]
    fn recycled_shared_handle_generation_changes_import_key() {
        let first = FrameUpload::SharedHandle {
            handle: SharedTextureHandle::borrowed(0x1234, 1),
            width: 1280,
            height: 720,
            rotation: FrameRotation::Deg0,
        };
        // Windows reuses the same NT handle integer after close; a new
        // generation with a different size must force a D3D12 re-import.
        let recycled = FrameUpload::SharedHandle {
            handle: SharedTextureHandle::borrowed(0x1234, 2),
            width: 720,
            height: 1280,
            rotation: FrameRotation::Deg0,
        };
        assert_ne!(first.shared_key(), recycled.shared_key());
        assert_eq!(first.shared_key().unwrap().raw, 0x1234);
        assert_eq!(recycled.shared_key().unwrap().generation, 2);
    }

    #[test]
    fn cursor_shape_rgba_rejects_oversized_and_malformed_masks() {
        let oversized = CursorShape {
            shape_type: 2,
            width: 65_535,
            height: 65_535,
            pitch: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bitmap: vec![0xFF; 64],
            hash: 1,
        };
        let rgba = cursor_shape_rgba(&oversized);
        assert!(rgba.rgba.is_empty(), "must not allocate ~17 GiB");

        let malformed_mono = CursorShape {
            shape_type: 1,
            width: 32,
            height: 32,
            pitch: 1,
            hotspot_x: 0,
            hotspot_y: 0,
            bitmap: vec![0xFF; 64],
            hash: 2,
        };
        let rgba = cursor_shape_rgba(&malformed_mono);
        assert!(rgba.rgba.is_empty(), "pitch smaller than width/8 rejected");
    }

    #[test]
    fn monochrome_cursor_with_dxgi_normalized_height_renders_opaque_pixels() {
        // DXGI monochrome shapes normalize height to the real cursor height
        // and carry AND + XOR masks (`2 * pitch * height` bytes).
        let bitmap = vec![0x00; 256];
        let shape = CursorShape::new(1, 32, 32, 4, 0, 0, bitmap).unwrap();
        let rgba = cursor_shape_rgba(&shape);
        assert_eq!((rgba.width, rgba.height), (32, 32));
        assert_eq!(rgba.rgba.len(), 32 * 32 * 4);
        assert_eq!(&rgba.rgba[0..4], &[0, 0, 0, 255]);
    }

    #[test]
    fn color_cursor_preserves_anti_aliased_alpha() {
        let bitmap = vec![10, 20, 30, 128, 40, 50, 60, 0];
        let shape = CursorShape::new(2, 2, 1, 8, 0, 0, bitmap).unwrap();
        let rgba = cursor_shape_rgba(&shape);
        assert_eq!(&rgba.rgba[0..4], &[30, 20, 10, 128]);
        assert_eq!(&rgba.rgba[4..8], &[0, 0, 0, 0]);
    }

    #[test]
    fn multi_window_plan_is_lazy_per_monitor_and_closable() {
        let monitors = vec![
            (1u8, "Laptop 150%".to_string()),
            (2u8, "DELL 100%".to_string()),
            (2u8, "duplicate".to_string()),
        ];
        let mut plan = MultiWindowPlan::for_monitors(&monitors, None, (1280, 800));
        assert_eq!(plan.len(), 2);
        assert_eq!(plan.monitor_ids(), vec![1, 2]);
        assert!(plan.windows().all(|spec| spec.title.contains("Monitor")));
        assert!(plan.close(1));
        assert!(!plan.close(1));
        assert_eq!(plan.monitor_ids(), vec![2]);
        assert!(plan.close(2));
        assert!(plan.is_empty());

        let only = MultiWindowPlan::for_monitors(&monitors, Some(&[2]), (1280, 800));
        assert_eq!(only.monitor_ids(), vec![2]);
    }
}
