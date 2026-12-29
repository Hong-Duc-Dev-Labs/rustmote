//! Media Foundation asynchronous hardware H.264 MFT encoder.
//!
//! The MFT is enumerated with `MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT`
//! and bound to the caller's D3D11 device through `IMFDXGIDeviceManager`.
//! Callers choose the device explicitly so the encoder always runs on the
//! capture adapter's GPU (or a cross-adapter GPU with shared NV12 textures).

use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr;
use std::sync::LazyLock;

use rustmote_media::{is_keyframe, split_annex_b};
use windows::Win32::Foundation::{VARIANT_BOOL, VARIANT_TRUE};
use windows::Win32::Graphics::Direct3D11::ID3D11Texture2D;
use windows::Win32::Media::MediaFoundation::{
    CODECAPI_AVEncCommonLowLatency, CODECAPI_AVEncCommonMaxBitRate,
    CODECAPI_AVEncCommonMeanBitRate, CODECAPI_AVEncCommonQualityVsSpeed,
    CODECAPI_AVEncCommonRateControlMode, CODECAPI_AVEncCommonRealTime,
    CODECAPI_AVEncMPVDefaultBPictureCount,
    CODECAPI_AVEncMPVGOPSize, CODECAPI_AVEncVideoForceKeyFrame, CODECAPI_AVLowLatencyMode,
    ICodecAPI, IMFActivate, IMFDXGIDeviceManager, IMFMediaBuffer, IMFMediaEventGenerator,
    IMF2DBuffer, IMFMediaType, IMFSample, IMFTransform, MFCreateDXGIDeviceManager,
    MFCreateDXGISurfaceBuffer, MFCreateMediaType, MFCreateMemoryBuffer, MFCreateSample,
    MFStartup, MF_LOW_LATENCY, MF_MT_DEFAULT_STRIDE, MF_MT_VIDEO_NOMINAL_RANGE,
    MFNominalRange_16_235,
    MFTEnumEx, MFT_CATEGORY_VIDEO_ENCODER, MFT_ENUM_FLAG, MFT_ENUM_FLAG_ASYNCMFT,
    MFT_ENUM_FLAG_HARDWARE, MFT_ENUM_FLAG_SORTANDFILTER, MFT_FRIENDLY_NAME_Attribute,
    MFT_MESSAGE_COMMAND_FLUSH, MFT_MESSAGE_NOTIFY_BEGIN_STREAMING,
    MFT_MESSAGE_NOTIFY_END_OF_STREAM, MFT_MESSAGE_NOTIFY_END_STREAMING,
    MFT_MESSAGE_NOTIFY_START_OF_STREAM, MFT_MESSAGE_SET_D3D_MANAGER,
    MFT_OUTPUT_DATA_BUFFER,
    MFT_OUTPUT_STREAM_PROVIDES_SAMPLES, MFT_REGISTER_TYPE_INFO, MFMediaType_Video,
    MFVideoFormat_H264, MFVideoFormat_NV12, MF_MT_AVG_BITRATE, MF_MT_FRAME_RATE, MF_MT_FRAME_SIZE,
    MF_MT_INTERLACE_MODE, MF_MT_MAJOR_TYPE, MF_MT_MPEG2_PROFILE, MF_MT_PIXEL_ASPECT_RATIO,
    MF_MT_SUBTYPE, MFVideoInterlace_Progressive, MF_E_NOTACCEPTING, MF_E_NO_EVENTS_AVAILABLE,
    MF_E_NO_MORE_TYPES, MF_E_TRANSFORM_NEED_MORE_INPUT, MF_E_TRANSFORM_STREAM_CHANGE,
    MF_EVENT_FLAG_NO_WAIT, MF_VERSION, MFSTARTUP_LITE, METransformHaveOutput,
    METransformNeedInput, eAVEncCommonRateControlMode_CBR, eAVEncCommonRateControlMode_LowDelayVBR,
    eAVEncH264VProfile_High, MF_TRANSFORM_ASYNC_UNLOCK,
};
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::Variant::{VARIANT, VT_BOOL, VT_UI4};
use windows::core::{GUID, Interface};

use crate::encode::{
    EncodedAccessUnit, EncoderKind, EncoderSettings, normalize_access_unit,
};
use crate::error::HostError;
use crate::gpu::GpuDevice;
use crate::monitors::wide_to_string;

static MF_STARTUP: LazyLock<Result<(), String>> = LazyLock::new(|| {
    // SAFETY: `MFStartup` is called once process-wide; MFStartup is refcounted.
    unsafe { MFStartup(MF_VERSION, MFSTARTUP_LITE) }.map_err(|e| e.to_string())
});

fn ensure_mf_startup() -> Result<(), HostError> {
    MF_STARTUP
        .as_ref()
        .map_err(|e| HostError::Encode(format!("MFStartup failed: {e}")))?;
    Ok(())
}

/// `MFT_ENUM_ADAPTER_LUID`: blob attribute set by `MFTEnumEx` on Windows 10+
/// identifying the GPU adapter a hardware MFT belongs to.
const MF_MFT_ENUM_ADAPTER_LUID: GUID =
    GUID::from_u128(0x1d39518c_e220_4da8_a07f_ba172552d6b1);

fn mft_adapter_luid(activate: &IMFActivate) -> Option<u64> {
    let mut bytes = [0u8; 16];
    let mut length = 0u32;
    let result = unsafe { activate.GetBlob(&MF_MFT_ENUM_ADAPTER_LUID, &mut bytes, Some(&mut length)) };
    if result.is_err() || length < 8 {
        return None;
    }
    let low = u32::from_ne_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let high = u32::from_ne_bytes([bytes[4], bytes[5], bytes[6], bytes[7]]);
    Some(((u64::from(high)) << 32) | u64::from(low))
}

const fn pack_ratio(hi: u32, lo: u32) -> u64 {
    ((hi as u64) << 32) | (lo as u64)
}

fn variant_bool(value: bool) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: Initialize the union payload for VT_BOOL.
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_BOOL;
        inner.Anonymous.boolVal = if value { VARIANT_TRUE } else { VARIANT_BOOL(0) };
    }
    var
}

fn variant_u32(value: u32) -> VARIANT {
    let mut var = VARIANT::default();
    // SAFETY: Initialize the union payload for VT_UI4.
    unsafe {
        let inner = &mut *var.Anonymous.Anonymous;
        inner.vt = VT_UI4;
        inner.Anonymous.ulVal = value;
    }
    var
}

fn codec_set(codec: &ICodecAPI, api: &GUID, value: &VARIANT) -> bool {
    if unsafe { codec.IsSupported(api) }.is_err() {
        return false;
    }
    unsafe { codec.SetValue(api, value) }.is_ok()
}

fn configure_codec(codec: &ICodecAPI, settings: &EncoderSettings) {
    let low_latency = variant_bool(true);
    if !codec_set(codec, &CODECAPI_AVLowLatencyMode, &low_latency) {
        tracing::debug!("encoder does not support CODECAPI_AVLowLatencyMode");
    }
    let _ = codec_set(codec, &CODECAPI_AVEncCommonLowLatency, &low_latency);
    let _ = codec_set(codec, &CODECAPI_AVEncCommonRealTime, &low_latency);
    let zero_b = variant_u32(0);
    if !codec_set(codec, &CODECAPI_AVEncMPVDefaultBPictureCount, &zero_b) {
        tracing::debug!("encoder does not support CODECAPI_AVEncMPVDefaultBPictureCount");
    }
    let low_delay_vbr = variant_u32(eAVEncCommonRateControlMode_LowDelayVBR.0 as u32);
    if !codec_set(codec, &CODECAPI_AVEncCommonRateControlMode, &low_delay_vbr) {
        let cbr = variant_u32(eAVEncCommonRateControlMode_CBR.0 as u32);
        if !codec_set(codec, &CODECAPI_AVEncCommonRateControlMode, &cbr) {
            tracing::debug!("encoder does not support rate control mode selection");
        }
    }
    let fastest = variant_u32(0);
    let _ = codec_set(codec, &CODECAPI_AVEncCommonQualityVsSpeed, &fastest);
    let bps = variant_u32(settings.bitrate_bps());
    let _ = codec_set(codec, &CODECAPI_AVEncCommonMeanBitRate, &bps);
    let _ = codec_set(codec, &CODECAPI_AVEncCommonMaxBitRate, &bps);
    let gop = variant_u32(settings.gop_frames.max(1));
    let _ = codec_set(codec, &CODECAPI_AVEncMPVGOPSize, &gop);
}

fn enumerate_h264_hw_mfts() -> Result<Vec<IMFActivate>, HostError> {
    let input_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_NV12,
    };
    let output_type = MFT_REGISTER_TYPE_INFO {
        guidMajorType: MFMediaType_Video,
        guidSubtype: MFVideoFormat_H264,
    };
    let flags: MFT_ENUM_FLAG =
        MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT | MFT_ENUM_FLAG_SORTANDFILTER;
    let mut activates_ptr: *mut Option<IMFActivate> = ptr::null_mut();
    let mut count = 0u32;
    unsafe {
        MFTEnumEx(
            MFT_CATEGORY_VIDEO_ENCODER,
            flags,
            Some(&input_type),
            Some(&output_type),
            &mut activates_ptr,
            &mut count,
        )?;
    }
    let mut out = Vec::new();
    if !activates_ptr.is_null() && count > 0 {
        // SAFETY: MFTEnumEx allocated `count` owned `Option<IMFActivate>` slots
        // via CoTaskMemAlloc. Move each interface out with `take` so the
        // original array does not leak one COM reference per entry when freed.
        let slice = unsafe { std::slice::from_raw_parts_mut(activates_ptr, count as usize) };
        for item in slice {
            if let Some(activate) = item.take() {
                out.push(activate);
            }
        }
        unsafe {
            CoTaskMemFree(Some(activates_ptr as *const c_void));
        }
    }
    Ok(out)
}

fn set_common_attributes(media_type: &IMFMediaType, settings: &EncoderSettings) {
    // MF_MT_FRAME_SIZE packs width in the high 32 bits and height in the low 32 bits.
    let _ = unsafe { media_type.SetUINT64(&MF_MT_FRAME_SIZE, pack_ratio(settings.width, settings.height)) };
    let _ = unsafe { media_type.SetUINT64(&MF_MT_FRAME_RATE, pack_ratio(settings.fps, 1)) };
    let _ = unsafe { media_type.SetUINT64(&MF_MT_PIXEL_ASPECT_RATIO, pack_ratio(1, 1)) };
    let _ = unsafe {
        media_type.SetUINT32(&MF_MT_INTERLACE_MODE, MFVideoInterlace_Progressive.0 as u32)
    };
}

fn set_output_type(transform: &IMFTransform, settings: &EncoderSettings) -> Result<(), HostError> {
    let mut last_error = String::new();
    for index in 0..16u32 {
        let base = match unsafe { transform.GetOutputAvailableType(0, index) } {
            Ok(t) => t,
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(_) => break,
        };
        // Attempt 0: High profile + studio range. Attempt 1: no profile.
        // Attempt 2: no profile and no nominal range (some MFTs reject it).
        for attempt in 0..3 {
            let candidate = base.clone();
            let _ = unsafe { candidate.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) };
            let _ = unsafe { candidate.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_H264) };
            let _ = unsafe { candidate.SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate_bps()) };
            set_common_attributes(&candidate, settings);
            if attempt < 2 {
                let _ = unsafe {
                    candidate.SetUINT32(
                        &MF_MT_VIDEO_NOMINAL_RANGE,
                        MFNominalRange_16_235.0 as u32,
                    )
                };
            }
            if attempt == 0 {
                let _ = unsafe {
                    candidate.SetUINT32(&MF_MT_MPEG2_PROFILE, eAVEncH264VProfile_High.0 as u32)
                };
            }
            match unsafe { transform.SetOutputType(0, &candidate, 0) } {
                Ok(()) => return Ok(()),
                Err(err) => last_error = err.to_string(),
            }
        }
    }
    Err(HostError::Encode(format!(
        "no usable H.264 output type: {last_error}"
    )))
}

fn set_input_type(transform: &IMFTransform, settings: &EncoderSettings) -> Result<(), HostError> {
    for index in 0..16u32 {
        let media_type = match unsafe { transform.GetInputAvailableType(0, index) } {
            Ok(t) => t,
            Err(err) if err.code() == MF_E_NO_MORE_TYPES => break,
            Err(_) => break,
        };
        let subtype = unsafe { media_type.GetGUID(&MF_MT_SUBTYPE) }.ok();
        if subtype != Some(MFVideoFormat_NV12) {
            continue;
        }
        let _ = unsafe { media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) };
        let _ = unsafe { media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) };
        set_common_attributes(&media_type, settings);
        let _ = unsafe { media_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, settings.width) };
        let _ = unsafe {
            media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
        };
        if unsafe { transform.SetInputType(0, &media_type, 0) }.is_ok() {
            return Ok(());
        }
        if unsafe { media_type.DeleteItem(&MF_MT_VIDEO_NOMINAL_RANGE) }.is_ok()
            && unsafe { transform.SetInputType(0, &media_type, 0) }.is_ok()
        {
            return Ok(());
        }
    }
    // Fall back to an explicit NV12 media type.
    let media_type = unsafe { MFCreateMediaType()? };
    let _ = unsafe { media_type.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video) };
    let _ = unsafe { media_type.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_NV12) };
    set_common_attributes(&media_type, settings);
    let _ = unsafe { media_type.SetUINT32(&MF_MT_DEFAULT_STRIDE, settings.width) };
    let _ = unsafe { media_type.SetUINT32(&MF_MT_AVG_BITRATE, settings.bitrate_bps()) };
    let _ = unsafe {
        media_type.SetUINT32(&MF_MT_VIDEO_NOMINAL_RANGE, MFNominalRange_16_235.0 as u32)
    };
    if unsafe { transform.SetInputType(0, &media_type, 0) }.is_err() {
        let _ = unsafe { media_type.DeleteItem(&MF_MT_VIDEO_NOMINAL_RANGE) };
        unsafe { transform.SetInputType(0, &media_type, 0)? };
    }
    Ok(())
}

fn friendly_name(activate: &IMFActivate) -> String {
    let mut buffer = [0u16; 256];
    let result = unsafe { activate.GetString(&MFT_FRIENDLY_NAME_Attribute, &mut buffer, None) };
    match result {
        Ok(()) => {
            let name = wide_to_string(&buffer);
            if name.is_empty() {
                "Media Foundation H.264 HW MFT".into()
            } else {
                name
            }
        }
        Err(_) => "Media Foundation H.264 HW MFT".into(),
    }
}

fn create_output_sample(size: u32) -> Result<IMFSample, HostError> {
    let buffer: IMFMediaBuffer = unsafe { MFCreateMemoryBuffer(size.max(1 << 20))? };
    let sample: IMFSample = unsafe { MFCreateSample()? };
    unsafe { sample.AddBuffer(&buffer)? };
    Ok(sample)
}

fn copy_sample_bytes(sample: &IMFSample) -> Result<Vec<u8>, HostError> {
    let contiguous: IMFMediaBuffer = unsafe { sample.ConvertToContiguousBuffer()? };
    let mut ptr: *mut u8 = ptr::null_mut();
    let mut len = 0u32;
    unsafe { contiguous.Lock(&mut ptr, None, Some(&mut len))? };
    let data = if ptr.is_null() || len == 0 {
        Vec::new()
    } else {
        // SAFETY: Lock guarantees `len` valid bytes at `ptr` until Unlock.
        unsafe { std::slice::from_raw_parts(ptr, len as usize) }.to_vec()
    };
    unsafe {
        let _ = contiguous.Unlock();
    }
    Ok(data)
}

fn activate_mft(
    activate: &IMFActivate,
    gpu: &GpuDevice,
    settings: &EncoderSettings,
) -> Result<MfH264Encoder, HostError> {
    let transform: IMFTransform = unsafe { activate.ActivateObject()? };
    let configured = (|| -> Result<MfH264Encoder, HostError> {
        if let Ok(attributes) = unsafe { transform.GetAttributes() } {
            let _ = unsafe { attributes.SetUINT32(&MF_TRANSFORM_ASYNC_UNLOCK, 1) };
            let _ = unsafe { attributes.SetUINT32(&MF_LOW_LATENCY, 1) };
        }

        let mut token = 0u32;
        let mut manager: Option<IMFDXGIDeviceManager> = None;
        unsafe { MFCreateDXGIDeviceManager(&mut token, &mut manager)? };
        let manager = manager.ok_or_else(|| HostError::Encode("no DXGI device manager".into()))?;
        unsafe { manager.ResetDevice(&gpu.device, token)? };
        let manager_raw = windows::core::Interface::as_raw(&manager) as usize;
        unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, manager_raw)? };

        let codec: Option<ICodecAPI> = transform.cast().ok();
        if let Some(codec) = &codec {
            configure_codec(codec, settings);
        }
        set_output_type(&transform, settings)?;
        set_input_type(&transform, settings)?;
        if let Some(codec) = &codec {
            configure_codec(codec, settings);
        }
        let events: IMFMediaEventGenerator = transform.cast()?;

        let output_info = unsafe { transform.GetOutputStreamInfo(0)? };
        let provides_samples =
            (output_info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32) != 0;
        let output_buffer_size = output_info.cbSize;
        tracing::debug!(
            encoder = %friendly_name(activate),
            provides_samples,
            output_buffer_size,
            output_flags = format!("{:#x}", output_info.dwFlags),
            "MFT configured"
        );

        unsafe {
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0)?;
            transform.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0)?;
        }

        Ok(MfH264Encoder {
            transform: transform.clone(),
            events,
            codec,
            // `activate` is dropped last: the MFT must outlive its activation
            // wrapper so `ShutdownObject` never races with a dangling reference.
            activate: activate.clone(),
            settings: settings.clone(),
            encoder_name: friendly_name(activate),
            provides_samples,
            output_buffer_size,
            need_input: 0,
            force_keyframe_pending: false,
            first_frame_sent: false,
            shutdown_called: false,
        })
    })();
    if configured.is_err() {
        shutdown_mft(&transform, activate);
    }
    configured
}

/// Quiesce an asynchronous MFT and shut it down.
///
/// `ShutdownObject` must not race with queued work on the MFT's internal
/// worker thread: end streaming, flush pending samples, detach the D3D11
/// device manager, then shut the activation object down. Errors are ignored
/// during teardown because partially configured MFTs may reject messages.
fn shutdown_mft(transform: &IMFTransform, activate: &IMFActivate) {
    let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_OF_STREAM, 0) };
    let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_NOTIFY_END_STREAMING, 0) };
    let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_COMMAND_FLUSH, 0) };
    let _ = unsafe { transform.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, 0) };
    let _ = unsafe { activate.ShutdownObject() };
}

/// Media Foundation asynchronous hardware H.264 encoder bound to a D3D11 device.
pub struct MfH264Encoder {
    transform: IMFTransform,
    events: IMFMediaEventGenerator,
    codec: Option<ICodecAPI>,
    // Declared last so it is released after the transform/event/codec
    // references during drop, following `ShutdownObject`.
    activate: IMFActivate,
    settings: EncoderSettings,
    encoder_name: String,
    provides_samples: bool,
    output_buffer_size: u32,
    need_input: u32,
    force_keyframe_pending: bool,
    first_frame_sent: bool,
    shutdown_called: bool,
}

impl MfH264Encoder {
    /// Initialize the first hardware MFT that accepts `gpu`'s device manager.
    pub fn new(gpu: GpuDevice, settings: &EncoderSettings) -> Result<Self, HostError> {
        ensure_mf_startup()?;
        let activates = enumerate_h264_hw_mfts()?;
        if activates.is_empty() {
            return Err(HostError::NoEncoder(format!(
                "no hardware H.264 MFT enumerated (bitrate {} kbps, {}x{})",
                settings.bitrate_kbps, settings.width, settings.height
            )));
        }
    let mut failures = Vec::new();
    for activate in &activates {
        if let Some(luid) = mft_adapter_luid(activate)
            && luid != gpu.adapter_luid
        {
            failures.push(format!(
                "MFT '{}' belongs to adapter {luid:#x}, not capture adapter {:#x}",
                friendly_name(activate),
                gpu.adapter_luid
            ));
            continue;
        }
        match activate_mft(activate, &gpu, settings) {
                Ok(encoder) => {
                    tracing::info!(
                        encoder = %encoder.encoder_name,
                        luid = format!("{:#x}", gpu.adapter_luid),
                        "selected hardware H.264 MFT"
                    );
                    return Ok(encoder);
                }
                Err(err) => failures.push(err.to_string()),
            }
        }
        Err(HostError::NoEncoder(format!(
            "no hardware H.264 MFT accepted adapter {:#x}: {}",
            gpu.adapter_luid,
            failures.join("; ")
        )))
    }

    #[must_use]
    pub fn kind(&self) -> EncoderKind {
        EncoderKind::HardwareMft
    }

    #[must_use]
    pub fn name(&self) -> &str {
        &self.encoder_name
    }

    #[must_use]
    pub fn can_input(&self) -> bool {
        self.need_input > 0
    }

    /// Request an IDR on the next submitted frame.
    pub fn force_keyframe(&mut self) {
        self.force_keyframe_pending = true;
    }

    /// Update the target bitrate on the running MFT via `ICodecAPI`.
    pub fn set_bitrate_kbps(&mut self, kbps: u32) -> Result<(), HostError> {
        let kbps = kbps.clamp(200, 50_000);
        self.settings.bitrate_kbps = kbps;
        if let Some(codec) = &self.codec {
            let bps = variant_u32(self.settings.bitrate_bps());
            let mean = codec_set(codec, &CODECAPI_AVEncCommonMeanBitRate, &bps);
            let max = codec_set(codec, &CODECAPI_AVEncCommonMaxBitRate, &bps);
            if !mean && !max {
                tracing::warn!("encoder rejected dynamic bitrate update");
            }
        }
        Ok(())
    }

    /// Submit an NV12 texture as the next input sample.
    ///
    /// Returns `Ok(true)` when the MFT accepted the sample, `Ok(false)` when it
    /// was temporarily not accepting (caller should retry with a later frame).
    pub fn submit_texture(
        &mut self,
        texture: &ID3D11Texture2D,
        timestamp_100ns: i64,
    ) -> Result<bool, HostError> {
        if self.need_input == 0 {
            return Ok(false);
        }
        let force = self.force_keyframe_pending || !self.first_frame_sent;
        if force && let Some(codec) = &self.codec {
            let value = variant_u32(1);
            let _ = codec_set(codec, &CODECAPI_AVEncVideoForceKeyFrame, &value);
        }
        // Wrap the NV12 texture with MFCreateDXGISurfaceBuffer (Media Foundation's
        // DXGI-aware input path), set its contiguous length, then attach it to a
        // sample. `MFCreateVideoSampleFromSurface` is accepted by Intel QSV but
        // never produces output.
        let buffer: IMFMediaBuffer = unsafe {
            MFCreateDXGISurfaceBuffer(&<ID3D11Texture2D as Interface>::IID, texture, 0, false)?
        };
        if let Ok(buffer2d) = buffer.cast::<IMF2DBuffer>()
            && let Ok(length) = unsafe { buffer2d.GetContiguousLength() }
        {
            let _ = unsafe { buffer.SetCurrentLength(length) };
        }
        let sample: IMFSample = unsafe { MFCreateSample()? };
        unsafe { sample.AddBuffer(&buffer)? };
        let _ = unsafe { sample.SetSampleTime(timestamp_100ns) };
        let duration = i64::from(10_000_000u32 / self.settings.fps.max(1));
        let _ = unsafe { sample.SetSampleDuration(duration) };
        let input_result = unsafe { self.transform.ProcessInput(0, &sample, 0) };
        tracing::trace!(result = ?input_result, "ProcessInput result");
        match input_result {
            Ok(()) => {
                self.need_input = self.need_input.saturating_sub(1);
                self.force_keyframe_pending = false;
                self.first_frame_sent = true;
                Ok(true)
            }
            Err(err) if err.code() == MF_E_NOTACCEPTING => {
                // Wait for a fresh METransformNeedInput credit.
                self.need_input = 0;
                Ok(false)
            }
            Err(err) => Err(HostError::Windows(err)),
        }
    }

    /// Drain pending MFT events and return any completed access units.
    pub fn poll_events(&mut self) -> Result<Vec<EncodedAccessUnit>, HostError> {
        let mut out = Vec::new();
        loop {
            match unsafe { self.events.GetEvent(MF_EVENT_FLAG_NO_WAIT) } {
                Ok(event) => {
                    let event_type = unsafe { event.GetType()? };
                    tracing::trace!(event_type, "MFT event");
                    if event_type == METransformNeedInput.0 as u32 {
                        // Count credits: an event delivered while we are busy
                        // must not be dropped or the MFT can stall waiting for
                        // an input it already invited.
                        self.need_input = self.need_input.saturating_add(1);
                    } else if event_type == METransformHaveOutput.0 as u32 {
                        // One ProcessOutput per HaveOutput event: Intel QSV returns
                        // E_FAIL (not NEED_MORE_INPUT) to an extra speculative call.
                        if let Some(unit) = self.process_one_output()? {
                            out.push(unit);
                        }
                    }
                }
                Err(err) if err.code() == MF_E_NO_EVENTS_AVAILABLE => break,
                Err(err) => return Err(HostError::Windows(err)),
            }
        }
        Ok(out)
    }

    fn process_one_output(&mut self) -> Result<Option<EncodedAccessUnit>, HostError> {
        let mut buffer = MFT_OUTPUT_DATA_BUFFER {
            dwStreamID: 0,
            pSample: ManuallyDrop::new(None),
            dwStatus: 0,
            pEvents: ManuallyDrop::new(None),
        };
        let provided_sample = if self.provides_samples {
            None
        } else {
            Some(create_output_sample(self.output_buffer_size)?)
        };
        if let Some(sample) = &provided_sample {
            buffer.pSample = ManuallyDrop::new(Some(sample.clone()));
        }
        let mut status = 0u32;
        let result = unsafe {
            self.transform
                .ProcessOutput(0, std::slice::from_mut(&mut buffer), &mut status)
        };
        tracing::trace!(result = ?result, provides_samples = self.provides_samples, "ProcessOutput result");
        match result {
            Ok(()) => {
                let sample = unsafe { ManuallyDrop::take(&mut buffer.pSample) }.or(provided_sample);
                unsafe {
                    let _ = ManuallyDrop::take(&mut buffer.pEvents);
                }
                let Some(sample) = sample else {
                    return Ok(None);
                };
                let data = copy_sample_bytes(&sample)?;
                let normalized = normalize_access_unit(&data);
                let nals = split_annex_b(&normalized);
                let keyframe = is_keyframe(&nals);
                Ok(Some(EncodedAccessUnit {
                    data: normalized,
                    is_keyframe: keyframe,
                }))
            }
            Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => {
                unsafe {
                    let _ = ManuallyDrop::take(&mut buffer.pSample);
                    let _ = ManuallyDrop::take(&mut buffer.pEvents);
                }
                Ok(None)
            }
            Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                unsafe {
                    let _ = ManuallyDrop::take(&mut buffer.pSample);
                    let _ = ManuallyDrop::take(&mut buffer.pEvents);
                }
                // Intel QSV publishes its SPS/PPS only after the first input
                // and signals a stream change. Renegotiate the output type,
                // then return to the event loop: an asynchronous MFT posts a
                // new METransformHaveOutput for the pending input, while an
                // immediate ProcessOutput call fails with E_UNEXPECTED.
                set_output_type(&self.transform, &self.settings)?;
                Ok(None)
            }
            Err(err) => {
                unsafe {
                    let _ = ManuallyDrop::take(&mut buffer.pSample);
                    let _ = ManuallyDrop::take(&mut buffer.pEvents);
                }
                Err(HostError::Windows(err))
            }
        }
    }

    /// Release streaming resources; the activation object must let go of the
    /// MFT so hardware encoders release their D3D11 device reference.
    pub fn shutdown(&mut self) {
        if !self.shutdown_called {
            self.shutdown_called = true;
            shutdown_mft(&self.transform, &self.activate);
        }
    }
}

impl Drop for MfH264Encoder {
    fn drop(&mut self) {
        self.shutdown();
    }
}

// The MFT and D3D11 device are used from one pipeline thread at a time, but
// `Send` is required to move the encoder into the monitor thread on creation.
unsafe impl Send for MfH264Encoder {}

