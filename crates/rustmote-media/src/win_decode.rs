//! Windows H.264 decoder: Media Foundation hardware decoder MFT (DXVA /
//! D3D11 zero-copy) with an OpenH264 software fallback.
//!
//! Hardware path:
//! - Decodes Annex-B access units through the first usable hardware H.264
//!   decoder MFT (`MFT_CATEGORY_VIDEO_DECODER`, `MFVideoFormat_H264` →
//!   `MFVideoFormat_NV12`) bound to a D3D11 device via `IMFDXGIDeviceManager`.
//! - The decoded NV12 texture never leaves the GPU: `ID3D11VideoProcessor`
//!   converts it to a BGRA texture created with `D3D11_RESOURCE_MISC_SHARED |
//!   D3D11_RESOURCE_MISC_SHARED_NTHANDLE`, and each decoded frame is emitted as
//!   [`NativeFrameHandle::D3d11SharedHandle`] for `nsh-gpu`'s D3D12 import
//!   (`OpenSharedHandle`, as validated in Gate A).
//!
//! Any failure while creating the hardware decoder (no hardware MFT, device
//! creation, type negotiation) transparently falls back to OpenH264, which
//! emits CPU NV12 planes (`NativeFrameHandle::Nv12Buffer`) for the same
//! renderer.

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, LazyLock};

use rustmote_core::{
    DecodedFrame, FrameMeta, NativeFrameHandle, SharedTextureHandle, SharedTextureSync,
};

/// Marker guard for a thread that joined COM as multithreaded apartment
/// (required before Media Foundation MFT enumeration/activation).
pub struct ComMtaGuard {
    initialized: bool,
}

impl ComMtaGuard {
    #[must_use]
    pub fn init() -> Self {
        // SAFETY: COM init on the calling worker thread; paired in Drop when S_OK/S_FALSE.
        let hr = unsafe {
            windows::Win32::System::Com::CoInitializeEx(
                None,
                windows::Win32::System::Com::COINIT_MULTITHREADED,
            )
        };
        Self {
            initialized: hr.0 >= 0,
        }
    }
}

impl Drop for ComMtaGuard {
    fn drop(&mut self) {
        if self.initialized {
            // SAFETY: pairs successful CoInitializeEx on this thread.
            unsafe { windows::Win32::System::Com::CoUninitialize() };
        }
    }
}

use crate::MediaError;

/// Upper bound on decoded frame dimensions (matches the wire protocol cap).
pub const MAX_DECODED_DIMENSION: u32 = 16_384;
/// `MFCreateDXGIDeviceManager`/`MFStartup` is process-wide and refcounted.
static MF_STARTUP: LazyLock<Result<(), String>> = LazyLock::new(|| {
    // SAFETY: called once process-wide; MFStartup is refcounted.
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|err| err.to_string())
});

/// Decoder creation preferences.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodeConfig {
    /// Try the Media Foundation hardware decoder before OpenH264.
    pub prefer_hardware: bool,
    /// Ask the MFT for low-latency output (`CODECAPI_AVLowLatencyMode`).
    pub low_latency: bool,
}

impl Default for DecodeConfig {
    fn default() -> Self {
        Self {
            prefer_hardware: true,
            low_latency: true,
        }
    }
}

/// Which decoder implementation is active.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecoderKind {
    /// Media Foundation hardware H.264 decoder MFT with D3D11 NV12→BGRA output.
    MediaFoundationHw,
    /// OpenH264 CPU decoder producing NV12 planes.
    OpenH264Sw,
}

impl DecoderKind {
    /// Short label for the telemetry HUD.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::MediaFoundationHw => "MF DXVA HW",
            Self::OpenH264Sw => "OpenH264 SW",
        }
    }
}

impl std::fmt::Display for DecoderKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Per-frame cross-API synchronization metadata for a shared BGRA texture.
///
/// The D3D11 producer signals `produced_value` on the shared fence after the
/// blit; the D3D12 consumer enqueues `Wait(fence, produced_value)` before
/// sampling and `Signal(fence, consumed_value)` once the imported texture is no
/// longer displayed.
pub struct WinFrameSync {
    fence_handle: usize,
    produced_value: u64,
    consumed_value: u64,
    _fence_owner: Arc<FenceHandleOwner>,
}

impl WinFrameSync {
    #[must_use]
    pub fn fence_handle(&self) -> usize {
        self.fence_handle
    }

    #[must_use]
    pub fn produced_value(&self) -> u64 {
        self.produced_value
    }

    #[must_use]
    pub fn consumed_value(&self) -> u64 {
        self.consumed_value
    }
}

impl SharedTextureSync for WinFrameSync {
    fn as_any(&self) -> &dyn std::any::Any {
        self
    }
}

struct FenceHandleOwner {
    handle: usize,
}

unsafe impl Send for FenceHandleOwner {}
unsafe impl Sync for FenceHandleOwner {}

impl Drop for FenceHandleOwner {
    fn drop(&mut self) {
        if self.handle != 0 {
            // SAFETY: created by ID3D11Fence::CreateSharedHandle.
            unsafe {
                let _ = CloseHandle(HANDLE(self.handle as *mut c_void));
            }
        }
    }
}

/// Cumulative decoder telemetry (surfaced in the viewer HUD).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DecodeStats {
    pub frames_decoded: u64,
    pub frames_dropped: u64,
    /// Output format renegotiations (resolution change / first frame).
    pub stream_changes: u32,
    /// Decode + GPU-conversion time of the most recent frame.
    pub last_decode_us: u64,
    /// Worst observed decode time since creation.
    pub max_decode_us: u64,
    pub last_width: u32,
    pub last_height: u32,
    /// Why the hardware path was skipped, when it was.
    pub fallback_reason: Option<String>,
}

/// Windows H.264 decoder facade: one active backend, stable API for the viewer.
pub struct WinH264Decoder {
    inner: DecoderInner,
    stats: DecodeStats,
}

enum DecoderInner {
    MediaFoundation(MfDecoder),
    OpenH264(SwDecoder),
}

impl WinH264Decoder {
    /// Create a decoder: Media Foundation hardware first when enabled, then
    /// OpenH264. Fails only when both backends are unavailable.
    pub fn new(config: DecodeConfig) -> Result<Self, MediaError> {
        let mut fallback_reason = None;
        if config.prefer_hardware {
            match MfDecoder::new(config.low_latency) {
                Ok(decoder) => {
                    return Ok(Self {
                        inner: DecoderInner::MediaFoundation(decoder),
                        stats: DecodeStats::default(),
                    });
                }
                Err(reason) => {
                    log::debug!("Media Foundation H.264 decoder unavailable: {reason}");
                    fallback_reason = Some(reason);
                }
            }
        }
        let decoder = SwDecoder::new().map_err(|sw_reason| {
            MediaError::Decode(format!(
                "no H.264 decoder available (hardware: {}; openh264: {sw_reason})",
                fallback_reason.as_deref().unwrap_or("disabled")
            ))
        })?;
        Ok(Self {
            inner: DecoderInner::OpenH264(decoder),
            stats: DecodeStats {
                fallback_reason,
                ..DecodeStats::default()
            },
        })
    }

    /// Friendly name of the active backend (hardware MFT name or `OpenH264`).
    #[must_use]
    pub fn decoder_name(&self) -> &str {
        match &self.inner {
            DecoderInner::MediaFoundation(decoder) => &decoder.name,
            DecoderInner::OpenH264(_) => "OpenH264",
        }
    }

    #[must_use]
    pub fn kind(&self) -> DecoderKind {
        match self.inner {
            DecoderInner::MediaFoundation(_) => DecoderKind::MediaFoundationHw,
            DecoderInner::OpenH264(_) => DecoderKind::OpenH264Sw,
        }
    }

    #[must_use]
    pub fn stats(&self) -> &DecodeStats {
        &self.stats
    }

    /// Decode one Annex-B H.264 access unit.
    ///
    /// Returns zero or more frames (a sync MFT may buffer input until enough
    /// data arrives). `meta` supplies monitor/epoch/timestamp; pixel dimensions
    /// in the returned frames are the decoder's actual output dimensions.
    pub fn decode(
        &mut self,
        access_unit: &[u8],
        meta: FrameMeta,
    ) -> Result<Vec<DecodedFrame>, MediaError> {
        if access_unit.is_empty() {
            self.stats.frames_dropped += 1;
            return Ok(Vec::new());
        }
        let started = std::time::Instant::now();
        let frames = match &mut self.inner {
            DecoderInner::MediaFoundation(decoder) => match decoder.decode(access_unit, meta) {
                Ok(frames) => {
                    self.stats.stream_changes = decoder.stream_changes;
                    frames
                }
                Err(err) => {
                    // Runtime hardware failure: switch permanently to OpenH264
                    // and retry this access unit once on the software backend.
                    let reason = err.to_string();
                    log::warn!("Media Foundation hardware decode failed ({reason}); falling back to OpenH264");
                    self.force_software_fallback(reason)?;
                    match &mut self.inner {
                        DecoderInner::OpenH264(decoder) => decoder.decode(access_unit, meta)?,
                        DecoderInner::MediaFoundation(_) => unreachable!("fallback installs software"),
                    }
                }
            },
            DecoderInner::OpenH264(decoder) => decoder.decode(access_unit, meta)?,
        };
        let elapsed_us = started.elapsed().as_micros() as u64;
        self.stats.last_decode_us = elapsed_us;
        self.stats.max_decode_us = self.stats.max_decode_us.max(elapsed_us);
        if frames.is_empty() {
            self.stats.frames_dropped += 1;
        } else {
            self.stats.frames_decoded += frames.len() as u64;
            if let Some(last) = frames.last() {
                self.stats.last_width = last.meta.width;
                self.stats.last_height = last.meta.height;
            }
        }
        Ok(frames)
    }

    /// Flush the decoder; call on `stream_gen` changes and disconnects.
    pub fn flush(&mut self) -> Result<(), MediaError> {
        match &mut self.inner {
            DecoderInner::MediaFoundation(decoder) => decoder.flush(),
            DecoderInner::OpenH264(decoder) => decoder.flush(),
        }
    }

    /// Switch to the OpenH264 software backend immediately (runtime fallback
    /// after a hardware decode or shared-texture import failure). The new
    /// backend decodes from the next IDR; `fallback_reason` is surfaced in telemetry.
    pub fn force_software_fallback(&mut self, reason: impl Into<String>) -> Result<(), MediaError> {
        if matches!(self.inner, DecoderInner::OpenH264(_)) {
            return Ok(());
        }
        let reason = reason.into();
        let decoder = SwDecoder::new().map_err(|err| {
            MediaError::Decode(format!(
                "OpenH264 fallback after {reason} failed: {err}"
            ))
        })?;
        self.inner = DecoderInner::OpenH264(decoder);
        self.stats.fallback_reason = Some(reason);
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// OpenH264 software fallback
// ---------------------------------------------------------------------------

struct SwDecoder {
    decoder: openh264::decoder::Decoder,
}

impl SwDecoder {
    fn new() -> Result<Self, String> {
        let decoder = openh264::decoder::Decoder::new().map_err(|err| err.to_string())?;
        Ok(Self { decoder })
    }

    fn decode(
        &mut self,
        access_unit: &[u8],
        meta: FrameMeta,
    ) -> Result<Vec<DecodedFrame>, MediaError> {
        use openh264::formats::YUVSource as _;

        let Some(yuv) = self
            .decoder
            .decode(access_unit)
            .map_err(|err| MediaError::Decode(format!("openh264 decode: {err}")))?
        else {
            return Ok(Vec::new());
        };
        let (src_w, src_h) = yuv.dimensions();
        let (y_stride, uv_stride, _) = yuv.strides();
        let width = (src_w as u32) & !1;
        let height = (src_h as u32) & !1;
        if width == 0
            || height == 0
            || width > MAX_DECODED_DIMENSION
            || height > MAX_DECODED_DIMENSION
        {
            return Err(MediaError::Decode(format!(
                "decoded dimensions out of range: {src_w}x{src_h}"
            )));
        }
        let w = width as usize;
        let h = height as usize;
        let y_src = yuv.y();
        let u_src = yuv.u();
        let v_src = yuv.v();
        if y_src.len() < (h - 1) * y_stride + w {
            return Err(MediaError::Decode("decoded Y plane truncated".to_string()));
        }
        let uv_rows = h / 2;
        let uv_half = w / 2;
        if u_src.len() < (uv_rows - 1) * uv_stride + uv_half
            || v_src.len() < (uv_rows - 1) * uv_stride + uv_half
        {
            return Err(MediaError::Decode(
                "decoded UV planes truncated".to_string(),
            ));
        }

        let mut y_plane = vec![0u8; w * h];
        for row in 0..h {
            y_plane[row * w..(row + 1) * w]
                .copy_from_slice(&y_src[row * y_stride..row * y_stride + w]);
        }
        let mut uv_plane = vec![0u8; w * uv_rows];
        for row in 0..uv_rows {
            let u_row = &u_src[row * uv_stride..row * uv_stride + uv_half];
            let v_row = &v_src[row * uv_stride..row * uv_stride + uv_half];
            let dst = &mut uv_plane[row * w..(row + 1) * w];
            for col in 0..uv_half {
                dst[col * 2] = u_row[col];
                dst[col * 2 + 1] = v_row[col];
            }
        }

        let mut out_meta = meta;
        out_meta.width = width;
        out_meta.height = height;
        Ok(vec![DecodedFrame {
            meta: out_meta,
            handle: NativeFrameHandle::Nv12Buffer {
                y_plane,
                uv_plane,
                y_stride: width,
                uv_stride: width,
            },
        }])
    }

    fn flush(&mut self) -> Result<(), MediaError> {
        let _ = self.decoder.flush_remaining();
        Ok(())
    }
}

// ---------------------------------------------------------------------------
// Media Foundation hardware decoder
// ---------------------------------------------------------------------------

use std::ptr;

use windows::Win32::Foundation::{
    CloseHandle, GENERIC_ALL, HANDLE, HMODULE, RECT, VARIANT_BOOL, VARIANT_TRUE,
};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE, D3D11_CREATE_DEVICE_BGRA_SUPPORT,
    D3D11_CREATE_DEVICE_VIDEO_SUPPORT, D3D11_FENCE_FLAG_SHARED, D3D11_RESOURCE_MISC_SHARED,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
    ID3D11DeviceContext4, ID3D11Device5, ID3D11Fence, ID3D11Multithread, ID3D11Texture2D,
    ID3D11VideoContext, ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_RATIONAL, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, IDXGIFactory1, IDXGIResource1,
};
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVLowLatencyMode, ICodecAPI, IMF2DBuffer, IMFActivate, IMFDXGIBuffer,
    IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaType, IMFSample, IMFTransform,
    MF_E_NO_MORE_TYPES, MF_E_NOTACCEPTING, MF_E_TRANSFORM_NEED_MORE_INPUT,
    MF_E_TRANSFORM_STREAM_CHANGE, MF_LOW_LATENCY, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE,
    MF_MT_SUBTYPE, MF_VERSION, MFCreateDXGIDeviceManager, MFCreateDXGISurfaceBuffer,
    MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample, MFMediaType_Video, MFSTARTUP_LITE,
    MFStartup, MFT_CATEGORY_VIDEO_DECODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_HARDWARE,
    MFT_ENUM_FLAG_SORTANDFILTER, MFT_ENUM_FLAG_SYNCMFT, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, MFT_MESSAGE_NOTIFY_END_OF_STREAM,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER, MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_INFO, MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFTEnumEx,
    MFVideoFormat_H264, MFVideoFormat_NV12,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL};
use windows::core::{BOOL, Interface, PCWSTR};

fn ensure_mf_startup() -> Result<(), String> {
    MF_STARTUP
        .as_ref()
        .map_err(|err| format!("MFStartup failed: {err}"))?;
    Ok(())
}

/// D3D11 device used by the hardware decoder and the NV12→BGRA video processor.
/// Created on DXGI adapter 0 so the shared BGRA texture is importable by
/// `nsh-gpu`'s D3D12 device (same adapter as Gate A / `nsh-platform-windows`).
fn create_decoder_device() -> Result<(ID3D11Device, ID3D11DeviceContext), String> {
    let levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let flags = D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let try_create = |adapter: Option<&windows::Win32::Graphics::Dxgi::IDXGIAdapter>| {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        let mut level = D3D_FEATURE_LEVEL_11_0;
        let driver = if adapter.is_some() {
            D3D_DRIVER_TYPE_UNKNOWN
        } else {
            D3D_DRIVER_TYPE_HARDWARE
        };
        // SAFETY: standard D3D11 device creation with valid out pointers.
        let result = unsafe {
            D3D11CreateDevice(
                adapter,
                driver,
                HMODULE::default(),
                flags,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                Some(&mut level),
                Some(&mut context),
            )
        };
        result.map_err(|err| err.to_string())?;
        let Some(device) = device else {
            return Err("D3D11CreateDevice returned no device".to_string());
        };
        let Some(context) = context else {
            return Err("D3D11CreateDevice returned no context".to_string());
        };
        Ok((device, context))
    };

    let adapter0 = {
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(|e| e.to_string())?;
        unsafe { factory.EnumAdapters1(0) }.ok()
    };
    let adapter0_base = adapter0.as_ref().and_then(|adapter| {
        adapter
            .cast::<windows::Win32::Graphics::Dxgi::IDXGIAdapter>()
            .ok()
    });
    let (device, context) = match adapter0_base.as_ref() {
        Some(adapter) => try_create(Some(adapter)).or_else(|_| try_create(None))?,
        None => try_create(None)?,
    };
    if let Ok(multithread) = device.cast::<ID3D11Multithread>() {
        // SAFETY: toggles the multithread protection on the device just created.
        let _ = unsafe { multithread.SetMultithreadProtected(true) };
    }
    Ok((device, context))
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 256];
    match unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buffer, None) } {
        Ok(()) => {
            let end = buffer.iter().position(|&c| c == 0).unwrap_or(buffer.len());
            let name = String::from_utf16_lossy(&buffer[..end]);
            if name.is_empty() {
                "Media Foundation H.264 HW Decoder".to_string()
            } else {
                name
            }
        }
        Err(_) => "Media Foundation H.264 HW Decoder".to_string(),
    }
}

fn variant_bool(value: bool) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: initializes the VT_BOOL union arm.
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value { VARIANT_TRUE } else { VARIANT_BOOL(0) };
    }
    var
}

fn enumerate_hw_decoders() -> Result<Vec<IMFActivate>, String> {
    let input = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let output = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let flags: MFT_ENUM_FLAG =
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    // SAFETY: MFTEnumEx allocates the array via CoTaskMemAlloc.
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_DECODER,
            flags,
            Some(&input),
            Some(&output),
            &mut activates_ptr,
            &mut count,
        )
    }
    .map_err(|err| format!("MFTEnumEx(H.264 decoder): {err}"))?;
    let mut out = Vec::new();
    if !activates_ptr.is_null() {
        if count > 0 {
            // SAFETY: `count` initialized slots allocated by MFTEnumEx.
            let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
            for item in slice {
                if let Some(activate) = item.take() {
                    out.push(activate);
                }
            }
        }
        // SAFETY: frees the array allocated by MFTEnumEx even when count == 0.
        unsafe { CoTaskMemFree(Some(activates_ptr as *const c_void)) };
    }
    Ok(out)
}

/// NV12 decoded texture → shared BGRA NT-handle texture through
/// `ID3D11VideoProcessor` on the decoder's D3D11 device, with a shared
/// `ID3D11Fence` for producer/consumer ordering across D3D11 and D3D12.
struct BgraBlit {
    context: ID3D11DeviceContext,
    context4: ID3D11DeviceContext4,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    _output_texture: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
    shared_texture: SharedTextureHandle,
    fence: ID3D11Fence,
    fence_owner: Arc<FenceHandleOwner>,
    fence_seq: u64,
    last_produced: u64,
    last_consumed: u64,
    /// Coded NV12 texture size (includes codec alignment padding).
    src_w: u32,
    src_h: u32,
    /// Visible aperture within the coded texture `(x, y, width, height)`.
    src_rect: RECT,
    /// Visible output size (BGRA shared texture).
    out_w: u32,
    out_h: u32,
}

impl BgraBlit {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        visible: (u32, u32, u32, u32),
        generation: u64,
    ) -> Result<Self, String> {
        let (vx, vy, vis_w, vis_h) = visible;
        let src_w = src_w.max(2) & !1;
        let src_h = src_h.max(2) & !1;
        let out_w = (vis_w.min(src_w)).max(2) & !1;
        let out_h = (vis_h.min(src_h)).max(2) & !1;
        if out_w == 0 || out_h == 0 || src_w == 0 || src_h == 0 {
            return Err(format!("invalid decode dimensions {src_w}x{src_h}"));
        }
        let src_rect = RECT {
            left: vx.min(src_w.saturating_sub(out_w)) as i32,
            top: vy.min(src_h.saturating_sub(out_h)) as i32,
            right: (vx.min(src_w.saturating_sub(out_w)) + out_w) as i32,
            bottom: (vy.min(src_h.saturating_sub(out_h)) + out_h) as i32,
        };
        let video_device: ID3D11VideoDevice = device.cast().map_err(|e| e.to_string())?;
        let video_context: ID3D11VideoContext = context.cast().map_err(|e| e.to_string())?;
        let context4: ID3D11DeviceContext4 = context.cast().map_err(|e| e.to_string())?;
        let device5: ID3D11Device5 = device.cast().map_err(|e| e.to_string())?;
        let mut fence: Option<ID3D11Fence> = None;
        // SAFETY: valid D3D11 device; creates a shared fence for interop.
        unsafe {
            device5.CreateFence(0, D3D11_FENCE_FLAG_SHARED, std::ptr::from_mut(&mut fence))
        }
        .map_err(|e| format!("CreateFence(shared): {e}"))?;
        let fence = fence.ok_or_else(|| "CreateFence returned no fence".to_string())?;
        // SAFETY: fence was created with D3D11_FENCE_FLAG_SHARED.
        // ID3D11Fence::CreateSharedHandle only accepts GENERIC_ALL; narrower
        // DXGI flags can open a handle the D3D12 consumer cannot signal.
        let fence_raw = unsafe {
            fence.CreateSharedHandle(None, GENERIC_ALL.0, PCWSTR::null())
        }
        .map_err(|e| format!("fence CreateSharedHandle: {e}"))?;
        let fence_owner = Arc::new(FenceHandleOwner {
            handle: fence_raw.0 as usize,
        });
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            InputWidth: src_w,
            InputHeight: src_h,
            OutputFrameRate: DXGI_RATIONAL {
                Numerator: 60,
                Denominator: 1,
            },
            OutputWidth: out_w,
            OutputHeight: out_h,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        // SAFETY: valid device and content description.
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content) }
            .map_err(|e| format!("CreateVideoProcessorEnumerator: {e}"))?;
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0) }
            .map_err(|e| format!("CreateVideoProcessor: {e}"))?;

        let texture_desc = D3D11_TEXTURE2D_DESC {
            Width: out_w,
            Height: out_h,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: (D3D11_BIND_RENDER_TARGET.0 | D3D11_BIND_SHADER_RESOURCE.0) as u32,
            CPUAccessFlags: 0,
            MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                as u32,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: valid descriptor and out pointer.
        unsafe { device.CreateTexture2D(&texture_desc, None, Some(&mut texture)) }
            .map_err(|e| format!("CreateTexture2D(BGRA): {e}"))?;
        let output_texture =
            texture.ok_or_else(|| "CreateTexture2D returned no texture".to_string())?;

        let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
            ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
            },
        };
        let mut view: Option<ID3D11VideoProcessorOutputView> = None;
        // SAFETY: valid texture, enumerator and descriptor.
        unsafe {
            video_device.CreateVideoProcessorOutputView(
                &output_texture,
                &enumerator,
                &view_desc,
                Some(&mut view),
            )
        }
        .map_err(|e| format!("CreateVideoProcessorOutputView: {e}"))?;
        let output_view =
            view.ok_or_else(|| "CreateVideoProcessorOutputView returned no view".to_string())?;

        let resource: IDXGIResource1 = output_texture.cast().map_err(|e| e.to_string())?;
        // SAFETY: creates an NT handle to the shared BGRA texture.
        let shared_handle = unsafe {
            resource.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0 as u32, PCWSTR::null())
        }
        .map_err(|e| format!("CreateSharedHandle: {e}"))?;

        Ok(Self {
            context: context.clone(),
            context4,
            video_device,
            video_context,
            enumerator,
            processor,
            _output_texture: output_texture,
            output_view,
            shared_texture: SharedTextureHandle::new(
                shared_handle.0 as usize,
                generation,
                close_nt_handle,
            ),
            fence,
            fence_owner,
            fence_seq: 0,
            last_produced: 0,
            last_consumed: 0,
            src_w,
            src_h,
            src_rect,
            out_w,
            out_h,
        })
    }

    /// True when the D3D12 consumer already signalled that the previous frame
    /// written into this slot is no longer displayed, so the slot can be
    /// reused without any cross-API overwrite race.
    fn is_reusable(&self) -> bool {
        if self.fence_seq == 0 {
            return true;
        }
        let needed = self.fence_seq * 2 + 1;
        // SAFETY: valid shared fence; non-blocking completed-value query.
        unsafe { self.fence.GetCompletedValue() >= needed }
    }

    /// Convert the NV12 `source` texture into the shared BGRA texture on the
    /// GPU, signal the shared fence, and flush the immediate context.
    ///
    /// Caller guarantees the slot is reusable ([`Self::is_reusable`]); a slot
    /// that was never imported or not yet released is replaced instead.
    fn convert(
        &mut self,
        source: &ID3D11Texture2D,
        array_slice: u32,
    ) -> Result<(), String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid texture.
        unsafe { source.GetDesc(&mut desc) };
        if desc.Width != self.src_w || desc.Height != self.src_h {
            return Err(format!(
                "decoded NV12 {}x{} does not match converter {}x{}",
                desc.Width, desc.Height, self.src_w, self.src_h
            ));
        }
        if self.fence_seq > 0 {
            // SAFETY: is_reusable() observed the consumer's release value;
            // enqueue the same dependency before overwriting the texture.
            let _ = unsafe { self.context4.Wait(&self.fence, self.fence_seq * 2 + 1) };
        }
        let input_desc = video_input_view_desc(0, array_slice);
        let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
        // SAFETY: valid NV12 texture and descriptor.
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )
        }
        .map_err(|e| format!("CreateVideoProcessorInputView: {e}"))?;
        let input_view = input_view
            .ok_or_else(|| "CreateVideoProcessorInputView returned no view".to_string())?;

        let dest_rect = RECT {
            left: 0,
            top: 0,
            right: self.out_w as i32,
            bottom: self.out_h as i32,
        };
        // SAFETY: all interfaces belong to the same device; the input view is
        // kept alive for the duration of the blit.
        unsafe {
            self.video_context.VideoProcessorSetStreamFrameFormat(
                &self.processor,
                0,
                D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            );
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&self.src_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&dest_rect),
            );
            self.video_context.VideoProcessorSetOutputTargetRect(
                &self.processor,
                true,
                Some(&dest_rect),
            );
            let input_holder = ManuallyDrop::new(Some(input_view));
            let mut stream: D3D11_VIDEO_PROCESSOR_STREAM = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                OutputIndex: 0,
                InputFrameOrField: 0,
                ..Default::default()
            };
            stream.pInputSurface = input_holder;
            let mut streams = [stream];
            let result = self.video_context.VideoProcessorBlt(
                &self.processor,
                &self.output_view,
                0,
                &streams,
            );
            // SAFETY: `streams` still holds the duplicated interface pointer.
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            result.map_err(|e| format!("VideoProcessorBlt: {e}"))?;
            let produced = self.fence_seq + 1;
            let produced_value = produced * 2;
            // SAFETY: fence belongs to the same device as the context.
            self.context4
                .Signal(&self.fence, produced_value)
                .map_err(|e| format!("fence Signal: {e}"))?;
            self.context.Flush();
            self.fence_seq = produced;
            self.last_produced = produced_value;
            self.last_consumed = produced_value + 1;
        }
        Ok(())
    }

    fn frame_sync(&self) -> Arc<dyn SharedTextureSync> {
        Arc::new(WinFrameSync {
            fence_handle: self.fence_owner.handle,
            produced_value: self.last_produced,
            consumed_value: self.last_consumed,
            _fence_owner: self.fence_owner.clone(),
        })
    }

    fn frame_handle(&self) -> SharedTextureHandle {
        self.shared_texture.clone().with_sync(self.frame_sync())
    }

    fn matches(&self, src_w: u32, src_h: u32, src_rect: RECT, out_w: u32, out_h: u32) -> bool {
        self.src_w == src_w
            && self.src_h == src_h
            && self.src_rect == src_rect
            && self.out_w == out_w
            && self.out_h == out_h
    }
}

/// Process-wide monotonic generation: reused NT handle values and fresh
/// decoder instances can never collide with a previous import generation.
static NEXT_TEXTURE_GENERATION: AtomicU64 = AtomicU64::new(1);

fn next_texture_generation() -> u64 {
    NEXT_TEXTURE_GENERATION.fetch_add(1, Ordering::Relaxed)
}

/// SAFETY: called by `SharedTextureHandle` when the last clone is dropped.
unsafe fn close_nt_handle(raw: usize) {
    if raw != 0 {
        // SAFETY: raw was produced by `IDXGIResource1::CreateSharedHandle`.
        unsafe {
            let _ = CloseHandle(HANDLE(raw as *mut c_void));
        }
    }
}

struct MfDecoder {
    activate: IMFActivate,
    transform: IMFTransform,
    _device: ID3D11Device,
    context: ID3D11DeviceContext,
    name: String,
    provides_samples: bool,
    output_width: u32,
    output_height: u32,
    /// Visible aperture `(x, y, w, h)` reported by the decoder output type.
    output_visible: (u32, u32, u32, u32),
    /// Small ring of shared BGRA outputs for D3D11→D3D12 pipelining.
    blits: Vec<BgraBlit>,
    next_blit: usize,
    free_nv12: Vec<ID3D11Texture2D>,
    stream_changes: u32,
    streaming: bool,
}

/// One `ProcessOutput` step; distinguishes "need more input" from a stream
/// renegotiation (after which another `ProcessOutput` may immediately yield
/// the newly negotiated frame).
enum OutputStep {
    Frame {
        texture: ID3D11Texture2D,
        array_slice: u32,
        width: u32,
        height: u32,
    },
    NeedMoreInput,
    StreamChanged,
}

impl MfDecoder {
    fn new(low_latency: bool) -> Result<Self, String> {
        ensure_mf_startup()?;
        let (device, context) = create_decoder_device()?;
        let activates = enumerate_hw_decoders()?;
        if activates.is_empty() {
            return Err("no hardware H.264 decoder MFT".to_string());
        }
        let mut last_error = String::new();
        for activate in activates {
            match Self::try_activate(&activate, &device, &context, low_latency) {
                Ok(decoder) => return Ok(decoder),
                Err(err) => {
                    last_error = err;
                }
            }
        }
        Err(format!(
            "no usable hardware H.264 decoder MFT: {last_error}"
        ))
    }

    fn try_activate(
        activate: &IMFActivate,
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        low_latency: bool,
    ) -> Result<Self, String> {
        // SAFETY: `activate` comes from MFTEnumEx with the hardware flag.
        let transform: IMFTransform =
            unsafe { activate.ActivateObject() }.map_err(|e| format!("ActivateObject: {e}"))?;
        let configured = (|| -> Result<Self, String> {
            if let Ok(attributes) = unsafe { transform.GetAttributes() } {
                let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
            }
            let mut token = 0u32;
            let mut manager: Option<IMFDXGIDeviceManager> = None;
            // SAFETY: valid out pointers.
            unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager) }
                .map_err(|e| format!("MFCreateDXGIDeviceManager: {e}"))?;
            let manager =
                manager.ok_or_else(|| "MFCreateDXGIDeviceManager returned None".to_string())?;
            // SAFETY: resets the device manager to the decoder device.
            unsafe { manager.ResetDevice(device, token) }
                .map_err(|e| format!("IMFDXGIDeviceManager::ResetDevice: {e}"))?;
            let manager_raw = Interface::as_raw(&manager) as usize;
            // SAFETY: passes the live device manager to the MFT.
            unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager_raw) }
                .map_err(|e| format!("ProcessMessage(SET_D3D_MANAGER): {e}"))?;

            if let Ok(codec) = transform.cast::<ICodecAPI>() {
                let value = variant_bool(low_latency);
                // SAFETY: valid codec API pointer and VARIANT_BOOL payload.
                let _ = unsafe { codec.SetValue(&CODECAPI_AVLowLatencyMode, &value) };
            }

            set_h264_input_type(&transform)?;
            let (width, height, visible) =
                negotiate_output_type(&transform).map_err(|e| e.to_string())?;

            let info: MFT_OUTPUT_STREAM_INFO =
                unsafe { transform.GetOutputStreamInfo(0) }.map_err(|e| e.to_string())?;
            let provides_samples =
                (info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;

            // Streaming starts lazily on the first decode call.
            Ok(Self {
                activate: activate.clone(),
                transform,
                _device: device.clone(),
                context: context.clone(),
                name: friendly_name(activate),
                provides_samples,
                output_width: width,
                output_height: height,
                output_visible: visible,
                blits: Vec::with_capacity(3),
                next_blit: 0,
                free_nv12: Vec::new(),
                stream_changes: 0,
                streaming: false,
            })
        })();
        if configured.is_err() {
            // SAFETY: release MFT resources on a failed configuration.
            let _ = unsafe { activate.ShutdownObject() };
        }
        configured
    }

    fn ensure_streaming(&mut self) -> Result<(), MediaError> {
        if self.streaming {
            return Ok(());
        }
        // SAFETY: configured MFT accepts the streaming start messages.
        unsafe {
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)
                .map_err(|e| MediaError::Decode(format!("BEGIN_STREAMING: {e}")))?;
            self.transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)
                .map_err(|e| MediaError::Decode(format!("START_OF_STREAM: {e}")))?;
        }
        self.streaming = true;
        Ok(())
    }

    fn new_input_sample(
        &self,
        access_unit: &[u8],
        capture_ts_us: u64,
    ) -> Result<IMFSample, MediaError> {
        // SAFETY: valid MF factory calls.
        let buffer: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(access_unit.len() as u32) }
            .map_err(|e| MediaError::Decode(format!("MFCreateMemoryBuffer: {e}")))?;
        let mut ptr: *mut u8 = ptr::null_mut();
        // SAFETY: buffer created above, lock grants a writable region.
        unsafe { buffer.Lock(&mut ptr, None, None) }
            .map_err(|e| MediaError::Decode(format!("input Lock: {e}")))?;
        if !ptr.is_null() {
            // SAFETY: MF guarantees `access_unit.len()` writable bytes.
            unsafe { ptr::copy_nonoverlapping(access_unit.as_ptr(), ptr, access_unit.len()) };
        }
        // SAFETY: valid locked buffer.
        unsafe {
            buffer
                .Unlock()
                .map_err(|e| MediaError::Decode(format!("input Unlock: {e}")))?;
        }
        // SAFETY: sets the bytes written.
        unsafe { buffer.SetCurrentLength(access_unit.len() as u32) }
            .map_err(|e| MediaError::Decode(format!("input SetCurrentLength: {e}")))?;
        let sample: IMFSample = unsafe { MFCreateSample() }
            .map_err(|e| MediaError::Decode(format!("MFCreateSample: {e}")))?;
        // SAFETY: sample and buffer are valid.
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|e| MediaError::Decode(format!("input AddBuffer: {e}")))?;
        // 100 ns units from microseconds.
        let ts_100ns = (capture_ts_us as i64).saturating_mul(10);
        let _ = unsafe { sample.SetSampleTime(ts_100ns) };
        let _ = unsafe { sample.SetSampleDuration(166_667) };
        Ok(sample)
    }

    fn take_free_nv12(&mut self) -> Result<ID3D11Texture2D, MediaError> {
        if let Some(texture) = self.free_nv12.pop() {
            return Ok(texture);
        }
        self.create_nv12_texture()
    }

    fn create_nv12_texture(&self) -> Result<ID3D11Texture2D, MediaError> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: self.output_width,
            Height: self.output_height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_NV12,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_DEFAULT,
            BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
            CPUAccessFlags: 0,
            MiscFlags: 0,
        };
        let mut texture: Option<ID3D11Texture2D> = None;
        // SAFETY: valid device and NV12 descriptor.
        unsafe {
            self._device
                .CreateTexture2D(&desc, None, Some(&mut texture))
        }
        .map_err(|e| MediaError::Decode(format!("decoder NV12 CreateTexture2D: {e}")))?;
        texture.ok_or_else(|| MediaError::Decode("decoder NV12 texture allocation failed".into()))
    }

    /// Wrap an NV12 texture into an MFT output sample (MFTs that do not
    /// provide their own samples).
    fn wrap_output_texture(&self, texture: &ID3D11Texture2D) -> Result<IMFSample, MediaError> {
        // SAFETY: valid NV12 texture on the decoder's D3D11 device.
        let buffer: IMFMediaBuffer = unsafe {
            MFCreateDXGISurfaceBuffer(&<ID3D11Texture2D as Interface>::IID, texture, 0, false)
        }
        .map_err(|e| MediaError::Decode(format!("MFCreateDXGISurfaceBuffer(out): {e}")))?;
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>()
            && let Ok(length) = unsafe { buffer2d.GetContiguousLength() }
        {
            let _ = unsafe { buffer.SetCurrentLength(length) };
        }
        let sample: IMFSample = unsafe { MFCreateSample() }
            .map_err(|e| MediaError::Decode(format!("MFCreateSample(out): {e}")))?;
        // SAFETY: sample and buffer are valid.
        unsafe { sample.AddBuffer(&buffer) }
            .map_err(|e| MediaError::Decode(format!("output AddBuffer: {e}")))?;
        Ok(sample)
    }

    fn process_input(&mut self, sample: &IMFSample) -> Result<bool, MediaError> {
        // SAFETY: valid transform and sample.
        match unsafe { self.transform.ProcessInput(0, sample, 0) } {
            Ok(()) => Ok(true),
            Err(err) if err.code() == MF_E_NOTACCEPTING => Ok(false),
            Err(err) => Err(MediaError::Decode(format!("ProcessInput: {err}"))),
        }
    }

    /// Process one output sample, returning its NV12 texture, array slice and dimensions.
    fn process_one_output(&mut self) -> Result<OutputStep, MediaError> {
        let provided_sample = if self.provides_samples {
            None
        } else {
            let texture = self.take_free_nv12()?;
            let sample = self.wrap_output_texture(&texture)?;
            Some((texture, sample))
        };
        let mut buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(provided_sample.as_ref().map(|(_, s)| s.clone())),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let mut status = 0u32;
        // SAFETY: single output stream buffer as required by IMFTransform.
        let result = unsafe {
            self.transform
                .ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status)
        };
        let cleanup_buffer = |buffer: &mut MFT_OUTPUT_DATA_BUFFER| {
            // SAFETY: reclaim our references without double-freeing.
            unsafe {
                let _ = ManuallyDrop::take(&mut buffer.pSample);
                let _ = ManuallyDrop::take(&mut buffer.pEvents);
            }
        };
        match result {
            Ok(()) => {
                let sample = unsafe { ManuallyDrop::take(&mut buffer.pSample) }
                    .or_else(|| provided_sample.as_ref().map(|(_, s)| s.clone()));
                unsafe {
                    let _ = ManuallyDrop::take(&mut buffer.pEvents);
                }
                let Some(sample) = sample else {
                    if let Some((texture, _)) = provided_sample {
                        self.free_nv12.push(texture);
                    }
                    return Ok(OutputStep::NeedMoreInput);
                };
                let (texture, array_slice) = match decode_sample_texture(&sample) {
                    Ok(texture) => texture,
                    Err(err) => {
                        if let Some((texture, _)) = provided_sample {
                            self.free_nv12.push(texture);
                        }
                        return Err(err);
                    }
                };
                let mut desc = D3D11_TEXTURE2D_DESC::default();
                // SAFETY: valid decoded texture.
                unsafe { texture.GetDesc(&mut desc) };
                // Return our provided texture to the pool; if the MFT handed
                // back its own texture, nothing to recycle.
                if let Some((pooled, _)) = provided_sample {
                    self.free_nv12.push(pooled);
                }
                Ok(OutputStep::Frame {
                    texture,
                    array_slice,
                    width: desc.Width,
                    height: desc.Height,
                })
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                cleanup_buffer(&mut buffer);
                if let Some((texture, _)) = provided_sample {
                    self.free_nv12.push(texture);
                }
                Ok(OutputStep::NeedMoreInput)
            }
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                cleanup_buffer(&mut buffer);
                if let Some((texture, _)) = provided_sample {
                    self.free_nv12.push(texture);
                }
                let (width, height, visible) = negotiate_output_type(&self.transform)?;
                self.output_width = width;
                self.output_height = height;
                self.output_visible = visible;
                self.free_nv12.clear();
                self.blits.clear();
                self.next_blit = 0;
                self.stream_changes = self.stream_changes.saturating_add(1);
                Ok(OutputStep::StreamChanged)
            }
            Err(err) => {
                cleanup_buffer(&mut buffer);
                if let Some((texture, _)) = provided_sample {
                    self.free_nv12.push(texture);
                }
                Err(MediaError::Decode(format!("ProcessOutput: {err}")))
            }
        }
    }

    fn decode(
        &mut self,
        access_unit: &[u8],
        meta: FrameMeta,
    ) -> Result<Vec<DecodedFrame>, MediaError> {
        self.ensure_streaming()?;
        let sample = self.new_input_sample(access_unit, meta.capture_ts_us)?;
        let mut out = Vec::new();
        if !self.process_input(&sample)? {
            // Drain pending outputs (keeping their frames) and retry once.
            let mut guard = 0u32;
            while guard < 32 {
                guard += 1;
                match self.process_one_output()? {
                    OutputStep::Frame {
                        texture,
                        array_slice,
                        width,
                        height,
                    } => self.emit_frame(texture, array_slice, width, height, meta, &mut out)?,
                    OutputStep::StreamChanged => continue,
                    OutputStep::NeedMoreInput => break,
                }
            }
            if !self.process_input(&sample)? {
                return Err(MediaError::Decode(
                    "decoder MFT still not accepting input after drain".to_string(),
                ));
            }
        }

        let mut iterations = 0u32;
        loop {
            iterations += 1;
            if iterations > 64 {
                break;
            }
            match self.process_one_output()? {
                OutputStep::Frame {
                    texture,
                    array_slice,
                    width,
                    height,
                } => self.emit_frame(texture, array_slice, width, height, meta, &mut out)?,
                OutputStep::StreamChanged => continue,
                OutputStep::NeedMoreInput => break,
            }
        }
        Ok(out)
    }

    #[allow(clippy::too_many_arguments)]
    fn emit_frame(
        &mut self,
        texture: ID3D11Texture2D,
        array_slice: u32,
        width: u32,
        height: u32,
        meta: FrameMeta,
        out: &mut Vec<DecodedFrame>,
    ) -> Result<(), MediaError> {
        if width == 0
            || height == 0
            || width > MAX_DECODED_DIMENSION
            || height > MAX_DECODED_DIMENSION
        {
            return Ok(());
        }
        let (vx, vy, vis_w, vis_h) = self.output_visible;
        let visible = if vis_w == 0 || vis_h == 0 || vis_w > width || vis_h > height {
            (0, 0, width, height)
        } else {
            (vx, vy, vis_w, vis_h)
        };
        let src_w = width.max(2) & !1;
        let src_h = height.max(2) & !1;
        let out_w = (visible.2.min(src_w)).max(2) & !1;
        let out_h = (visible.3.min(src_h)).max(2) & !1;
        let vx_clamped = visible.0.min(src_w.saturating_sub(out_w)) as i32;
        let vy_clamped = visible.1.min(src_h.saturating_sub(out_h)) as i32;
        let src_rect = RECT {
            left: vx_clamped,
            top: vy_clamped,
            right: vx_clamped + out_w as i32,
            bottom: vy_clamped + out_h as i32,
        };

        const RING_CAPACITY: usize = 3;
        let reusable: Vec<bool> = self
            .blits
            .iter()
            .map(|blit| {
                blit.matches(src_w, src_h, src_rect, out_w, out_h) && blit.is_reusable()
            })
            .collect();
        let chosen = pick_reusable_slot(&reusable, self.next_blit);
        let slot = match chosen {
            Some(index) => index,
            None if self.blits.len() < RING_CAPACITY => self.blits.len(),
            None => self.next_blit % self.blits.len().max(1),
        };
        if slot >= self.blits.len() {
            let generation = next_texture_generation();
            self.blits.push(
                BgraBlit::new(&self._device, &self.context, width, height, visible, generation)
                    .map_err(MediaError::Decode)?,
            );
        } else if chosen.is_none() {
            // Ring full and every slot is busy, never imported, or a different
            // geometry: swap in a fresh texture/handle/fence so the decoder
            // never overwrites a texture D3D12 may still read.
            let generation = next_texture_generation();
            let fresh = BgraBlit::new(
                &self._device,
                &self.context,
                width,
                height,
                visible,
                generation,
            )
            .map_err(MediaError::Decode)?;
            self.blits[slot] = fresh;
        }
        self.next_blit = (slot + 1) % self.blits.len().max(1);
        let blit = &mut self.blits[slot];
        blit.convert(&texture, array_slice)
            .map_err(MediaError::Decode)?;
        let mut out_meta = meta;
        out_meta.width = blit.out_w;
        out_meta.height = blit.out_h;
        let handle = blit.frame_handle();
        out.push(DecodedFrame {
            meta: out_meta,
            handle: NativeFrameHandle::D3d11SharedHandle(handle),
        });
        Ok(())
    }

    fn flush(&mut self) -> Result<(), MediaError> {
        if !self.streaming {
            return Ok(());
        }
        // SAFETY: MFT accepts end-of-stream/flush messages while streaming.
        unsafe {
            let _ = self
                .transform
                .ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0);
            let _ = self.transform.ProcessMessage(
                windows::Win32::Media::MediaFoundation::MFT_MESSAGE_COMMAND_FLUSH,
                0,
            );
        }
        self.streaming = false;
        self.free_nv12.clear();
        self.blits.clear();
        self.next_blit = 0;
        Ok(())
    }
}

impl Drop for MfDecoder {
    fn drop(&mut self) {
        let _ = self.flush();
        // SAFETY: lets hardware decoders release their D3D11 device references.
        unsafe {
            let _ = self.activate.ShutdownObject();
        }
    }
}

/// Configure the H.264 decode input type (Annex-B bitstream, no container).
fn set_h264_input_type(transform: &IMFTransform) -> Result<(), String> {
    // SAFETY: valid MF factory call.
    let media_type: IMFMediaType =
        unsafe { MFCreateMediaType() }.map_err(|e| format!("MFCreateMediaType(in): {e}"))?;
    // SAFETY: valid media type attributes.
    unsafe {
        media_type
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(|e| format!("in major type: {e}"))?;
        media_type
            .SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264)
            .map_err(|e| format!("in subtype: {e}"))?;
        transform
            .SetInputType(0, &media_type, 0)
            .map_err(|e| format!("SetInputType(H264): {e}"))?;
    }
    Ok(())
}

/// Pick and set the NV12 output type; returns coded `(width, height)` and the
/// visible aperture `(x, y, width, height)` (codec alignment padding removed).
fn negotiate_output_type(
    transform: &IMFTransform,
) -> Result<(u32, u32, (u32, u32, u32, u32)), MediaError> {
    let mut last_error = String::new();
    for index in 0..32u32 {
        let candidate = match unsafe { transform.GetOutputAvailableType(0, index) } {
            Ok(ty) => ty,
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(_) => break,
        };
        let subtype = unsafe { candidate.GetGUID(&MF_MT_SUBTYPE) }.ok();
        if subtype != Some(MFVideoFormat_NV12) {
            continue;
        }
        match unsafe { transform.SetOutputType(0, &candidate, 0) } {
            Ok(()) => return output_type_dimensions(transform, &candidate),
            Err(err) => last_error = err.to_string(),
        }
    }
    // Fall back to an explicit NV12 media type (some drivers only expose it
    // after the first SPS/PPS input).
    let media_type: IMFMediaType = unsafe { MFCreateMediaType() }
        .map_err(|e| MediaError::Decode(format!("MFCreateMediaType(out): {e}")))?;
    unsafe {
        let _ = media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video);
        let _ = media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12);
    }
    match unsafe { transform.SetOutputType(0, &media_type, 0) } {
        Ok(()) => output_type_dimensions(transform, &media_type),
        Err(err) => Err(MediaError::Decode(format!(
            "no NV12 output type accepted ({err}; earlier: {last_error})"
        ))),
    }
}

fn output_type_dimensions(
    transform: &IMFTransform,
    media_type: &IMFMediaType,
) -> Result<(u32, u32, (u32, u32, u32, u32)), MediaError> {
    // Re-read the negotiated type so driver-chosen defaults are honored.
    let actual =
        unsafe { transform.GetOutputCurrentType(0) }.unwrap_or_else(|_| media_type.clone());
    let packed = unsafe { actual.GetUINT64(&MF_MT_FRAME_SIZE) }.unwrap_or(0);
    let width = (packed >> 32) as u32;
    let height = (packed & 0xFFFF_FFFF) as u32;
    if width == 0 || height == 0 {
        // Unknown until the stream change on the first SPS/PPS; use a
        // placeholder that will be replaced by the real dimensions.
        return Ok((1920, 1080, (0, 0, 1920, 1080)));
    }
    if width > MAX_DECODED_DIMENSION || height > MAX_DECODED_DIMENSION {
        return Err(MediaError::Decode(format!(
            "decoder output dimensions out of range: {width}x{height}"
        )));
    }
    let visible = read_visible_aperture(&actual, width, height);
    Ok((width, height, visible))
}

/// Read `MF_MT_MINIMUM_DISPLAY_APERTURE` (SPS crop rectangle) from the decoder
/// output type; falls back to the full coded frame when absent/invalid.
fn read_visible_aperture(
    media_type: &IMFMediaType,
    width: u32,
    height: u32,
) -> (u32, u32, u32, u32) {
    use windows::Win32::Media::MediaFoundation::{MF_MT_MINIMUM_DISPLAY_APERTURE, MFVideoArea};

    let mut bytes = [0u8; 64];
    let mut size = 0u32;
    if unsafe { media_type.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut bytes, Some(&mut size)) }
        .is_err()
    {
        return (0, 0, width, height);
    }
    let area_size = std::mem::size_of::<MFVideoArea>();
    if size as usize != area_size {
        return (0, 0, width, height);
    }
    // SAFETY: the blob is exactly `MFVideoArea` bytes; read unaligned from the buffer.
    let area: MFVideoArea =
        unsafe { std::ptr::read_unaligned(bytes.as_ptr().cast::<MFVideoArea>()) };
    let x = i32::from(area.OffsetX.value).max(0) as u32;
    let y = i32::from(area.OffsetY.value).max(0) as u32;
    let vis_w = area.Area.cx.max(0) as u32;
    let vis_h = area.Area.cy.max(0) as u32;
    if vis_w == 0 || vis_h == 0 || vis_w > width || vis_h > height || x >= width || y >= height {
        return (0, 0, width, height);
    }
    // Clamp to the coded surface if the offset pushes the aperture past the edge.
    let vis_w = vis_w.min(width - x);
    let vis_h = vis_h.min(height - y);
    (x, y, vis_w, vis_h)
}

/// Extract the decoded `ID3D11Texture2D` and its `Texture2DArray` subresource
/// slice (`IMFDXGIBuffer::GetSubresourceIndex`) from an MFT output sample.
fn decode_sample_texture(sample: &IMFSample) -> Result<(ID3D11Texture2D, u32), MediaError> {
    let buffer = unsafe { sample.GetBufferByIndex(0) }
        .map_err(|e| MediaError::Decode(format!("GetBufferByIndex: {e}")))?;
    let dxgi_buffer: IMFDXGIBuffer = buffer
        .cast()
        .map_err(|e| MediaError::Decode(format!("decoder output is not a DXGI buffer: {e}")))?;
    let mut raw: *mut c_void = ptr::null_mut();
    // SAFETY: asks the DXGI buffer for the ID3D11Texture2D resource.
    unsafe { dxgi_buffer.GetResource(&ID3D11Texture2D::IID, &mut raw) }
        .map_err(|e| MediaError::Decode(format!("IMFDXGIBuffer::GetResource: {e}")))?;
    if raw.is_null() {
        return Err(MediaError::Decode(
            "IMFDXGIBuffer::GetResource returned null".to_string(),
        ));
    }
    // SAFETY: `raw` is an owned ID3D11Texture2D reference from GetResource.
    let texture: ID3D11Texture2D = unsafe {
        <ID3D11Texture2D as windows::core::Type<ID3D11Texture2D>>::from_abi(raw)
            .map_err(|e| MediaError::Decode(format!("texture from_abi: {e}")))?
    };
    let mut array_slice = 0u32;
    // SAFETY: DXVA MFT pools are Texture2DArray; the subresource index is the
    // array slice that receives this frame's NV12 output.
    if let Ok(index) = unsafe { dxgi_buffer.GetSubresourceIndex() } {
        array_slice = index;
    }
    Ok((texture, array_slice))
}

/// Pick the next reusable ring slot (starting at `next`): matching geometry
/// and already released by the D3D12 consumer.
fn pick_reusable_slot(reusable: &[bool], next: usize) -> Option<usize> {
    let len = reusable.len();
    if len == 0 {
        return None;
    }
    (0..len)
        .map(|offset| (next + offset) % len)
        .find(|&index| reusable[index])
}

fn video_input_view_desc(fourcc: u32, array_slice: u32) -> D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
        FourCC: fourcc,
        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
            Texture2D: D3D11_TEX2D_VPIV {
                MipSlice: 0,
                ArraySlice: array_slice,
            },
        },
    }
}

#[cfg(test)]
mod tests {
    use rustmote_core::{FrameRotation, MonitorId};

    use super::*;

    fn meta() -> FrameMeta {
        FrameMeta {
            monitor_id: MonitorId(1),
            stream_gen: 1,
            capture_ts_us: 123_456,
            width: 0,
            height: 0,
            rotation: FrameRotation::Deg0,
        }
    }

    /// Encode `frames` synthetic 64x48 I420 frames with OpenH264 and return
    /// Annex-B access units.
    fn encode_test_stream(frames: usize) -> Vec<Vec<u8>> {
        use openh264::encoder::{Encoder, EncoderConfig};
        use openh264::formats::{YUVBuffer, YUVSource as _};

        let width = 64usize;
        let height = 48usize;
        let config = EncoderConfig::new()
            .bitrate(openh264::encoder::BitRate::from_bps(500_000))
            .max_frame_rate(openh264::encoder::FrameRate::from_hz(30.0));
        let mut encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)
            .expect("encoder");
        let mut out = Vec::new();
        for index in 0..frames {
            let chroma = (width / 2) * (height / 2);
            let mut yuv = vec![128u8; width * height + 2 * chroma];
            for row in 0..height {
                for col in 0..width {
                    yuv[row * width + col] = (40 + (row + col + index * 8) % 180) as u8;
                }
            }
            let buffer = YUVBuffer::from_vec(yuv, width, height);
            let (w, h) = buffer.dimensions();
            assert_eq!((w, h), (width, height));
            let bitstream = encoder.encode(&buffer).expect("encode");
            out.push(bitstream.to_vec());
        }
        out
    }

    #[test]
    fn openh264_fallback_decodes_real_bitstream_to_nv12() {
        let access_units = encode_test_stream(3);
        let mut decoder = WinH264Decoder::new(DecodeConfig {
            prefer_hardware: false,
            low_latency: true,
        })
        .expect("software decoder");
        assert_eq!(decoder.kind(), DecoderKind::OpenH264Sw);

        let mut decoded = 0usize;
        for au in &access_units {
            for frame in decoder.decode(au, meta()).expect("decode") {
                decoded += 1;
                assert_eq!(frame.meta.width, 64);
                assert_eq!(frame.meta.height, 48);
                assert_eq!(frame.meta.capture_ts_us, 123_456);
                match frame.handle {
                    NativeFrameHandle::Nv12Buffer {
                        y_plane,
                        uv_plane,
                        y_stride,
                        uv_stride,
                    } => {
                        assert_eq!(y_stride, 64);
                        assert_eq!(uv_stride, 64);
                        assert_eq!(y_plane.len(), 64 * 48);
                        assert_eq!(uv_plane.len(), 64 * 24);
                        assert!(y_plane.iter().any(|&sample| sample != 16));
                    }
                    other => panic!("unexpected handle: {other:?}"),
                }
            }
        }
        assert!(decoded >= 1, "decoder must emit at least one frame");
        assert!(decoder.stats().frames_decoded >= 1);
    }

    #[test]
    fn decode_rejects_empty_access_unit() {
        let mut decoder = WinH264Decoder::new(DecodeConfig {
            prefer_hardware: false,
            low_latency: true,
        })
        .expect("software decoder");
        assert!(decoder.decode(&[], meta()).unwrap().is_empty());
        assert_eq!(decoder.stats().frames_dropped, 1);
    }

    #[test]
    fn default_config_prefers_hardware_low_latency() {
        let config = DecodeConfig::default();
        assert!(config.prefer_hardware);
        assert!(config.low_latency);
    }

    #[test]
    fn texture_generation_is_process_wide_monotonic() {
        let first = next_texture_generation();
        let second = next_texture_generation();
        assert!(second > first);
    }

    #[test]
    fn video_input_view_desc_uses_subresource_array_slice() {
        let desc = video_input_view_desc(0, 5);
        assert_eq!(desc.ViewDimension, D3D11_VPIV_DIMENSION_TEXTURE2D);
        // SAFETY: the union is initialized for Texture2D in the helper.
        let tex2d = unsafe { desc.Anonymous.Texture2D };
        assert_eq!(tex2d.MipSlice, 0);
        assert_eq!(tex2d.ArraySlice, 5);
    }

    #[test]
    fn ring_slot_selection_round_robins_reusable_slots() {
        assert_eq!(pick_reusable_slot(&[], 0), None);
        assert_eq!(pick_reusable_slot(&[true, true, true], 0), Some(0));
        assert_eq!(pick_reusable_slot(&[true, true, true], 1), Some(1));
        assert_eq!(pick_reusable_slot(&[true, true, true], 2), Some(2));
        assert_eq!(pick_reusable_slot(&[false, true, false], 0), Some(1));
        assert_eq!(pick_reusable_slot(&[false, false, true], 2), Some(2));
        assert_eq!(pick_reusable_slot(&[false, false, false], 1), None);
    }

    /// Local hardware smoke test: decodes a real H.264 stream through the
    /// Media Foundation hardware MFT, converts to a shared BGRA texture, and
    /// verifies a non-zero NT handle plus plausible decode timing.
    ///
    /// Run with:
    /// `cargo test -p rustmote-media --test win_decode_hw -- --ignored --nocapture`
    #[test]
    #[ignore = "requires a DX11/DXVA hardware MFT and GPU"]
    fn hardware_decode_emits_shared_d3d11_texture() {
        let access_units = encode_test_stream(30);
        let config = DecodeConfig::default();
        let mut decoder = WinH264Decoder::new(config).expect("decoder");
        println!("active decoder: {:?} ({})", decoder.kind(), decoder.kind());
        assert_eq!(
            decoder.kind(),
            DecoderKind::MediaFoundationHw,
            "hardware MFT unavailable: {:?}",
            decoder.stats().fallback_reason
        );
        let mut frames = 0usize;
        let started = std::time::Instant::now();
        for au in &access_units {
            for frame in decoder.decode(au, meta()).expect("hardware decode") {
                frames += 1;
                match frame.handle {
                    NativeFrameHandle::D3d11SharedHandle(handle) => assert_ne!(handle.raw(), 0),
                    other => panic!("hardware decoder returned {other:?}"),
                }
                assert!(frame.meta.width >= 64 && frame.meta.height >= 48);
            }
        }
        let elapsed = started.elapsed();
        println!(
            "HW decoded {frames} frames in {elapsed:?}, stats={:?}",
            decoder.stats()
        );
        assert!(frames >= 1, "hardware decoder produced no frames");
        assert!(decoder.stats().max_decode_us > 0);

        // Runtime fallback: requesting software switches permanently and
        // records the reason in telemetry.
        decoder
            .force_software_fallback("hardware smoke requested fallback")
            .expect("software fallback");
        assert_eq!(decoder.kind(), DecoderKind::OpenH264Sw);
        assert_eq!(
            decoder.stats().fallback_reason.as_deref(),
            Some("hardware smoke requested fallback")
        );
    }
}
