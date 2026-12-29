//! D3D11 helpers: adapter-matched devices, GPU BGRA→NV12 conversion through
//! `ID3D11VideoProcessor`, and the cross-adapter shared-texture bridge used on
//! hybrid/Optimus laptops when the capture adapter lacks a hardware encoder.

use std::mem::ManuallyDrop;

use windows::Win32::Foundation::{CloseHandle, HANDLE, HMODULE, RECT};
use windows::Win32::Graphics::Direct3D::{
    D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_FEATURE_LEVEL_10_0,
    D3D_FEATURE_LEVEL_10_1, D3D_FEATURE_LEVEL_11_0, D3D_FEATURE_LEVEL_11_1,
};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_BIND_VIDEO_ENCODER,
    D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_CREATE_DEVICE_FLAG, D3D11_CREATE_DEVICE_VIDEO_SUPPORT,
    D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX,
    D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV,
    D3D11_TEXTURE2D_DESC, D3D11_USAGE, D3D11_USAGE_DEFAULT, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
    D3D11_VIDEO_PROCESSOR_CONTENT_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D,
    D3D11_VPOV_DIMENSION_TEXTURE2D, D3D11CreateDevice, ID3D11Device, ID3D11Device1,
    ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator,
    ID3D11VideoProcessorInputView, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_NV12, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ADAPTER_DESC1, DXGI_ADAPTER_FLAG_SOFTWARE, DXGI_SHARED_RESOURCE_READ,
    DXGI_SHARED_RESOURCE_WRITE, IDXGIAdapter, IDXGIAdapter1, IDXGIFactory1, IDXGIKeyedMutex,
    IDXGIResource1,
};
use windows::core::{BOOL, Interface, PCWSTR};

use crate::error::HostError;
use crate::monitors::{luid_to_u64, wide_to_string};

/// Create a D3D11 device bound to a specific DXGI adapter (or the default
/// hardware adapter when `adapter` is `None`) with video support and
/// multithread protection enabled.
pub fn create_d3d11_device(
    adapter: Option<&IDXGIAdapter>,
) -> Result<(ID3D11Device, ID3D11DeviceContext), HostError> {
    let flags: D3D11_CREATE_DEVICE_FLAG =
        D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT;
    let feature_levels = [
        D3D_FEATURE_LEVEL_11_1,
        D3D_FEATURE_LEVEL_11_0,
        D3D_FEATURE_LEVEL_10_1,
        D3D_FEATURE_LEVEL_10_0,
    ];
    let driver_type = if adapter.is_some() {
        D3D_DRIVER_TYPE_UNKNOWN
    } else {
        D3D_DRIVER_TYPE_HARDWARE
    };
    let mut device: Option<ID3D11Device> = None;
    let mut context: Option<ID3D11DeviceContext> = None;
    let mut feature_level = D3D_FEATURE_LEVEL_11_0;
    unsafe {
        D3D11CreateDevice(
            adapter,
            driver_type,
            HMODULE::default(),
            flags,
            Some(&feature_levels),
            D3D11_SDK_VERSION,
            Some(&mut device),
            Some(&mut feature_level),
            Some(&mut context),
        )?;
    }
    let device = device.ok_or_else(|| HostError::Capture("D3D11CreateDevice returned no device".into()))?;
    let context =
        context.ok_or_else(|| HostError::Capture("D3D11CreateDevice returned no context".into()))?;
    let multithread: ID3D11Multithread = device.cast()?;
    let _ = unsafe { multithread.SetMultithreadProtected(true) };
    Ok((device, context))
}

/// Adapter descriptor used when enumerating GPUs for capture/encode selection.
#[derive(Clone)]
pub struct AdapterInfo {
    pub adapter: IDXGIAdapter1,
    pub desc: DXGI_ADAPTER_DESC1,
    pub luid: u64,
    pub description: String,
    pub is_software: bool,
}

/// Owned D3D11 device + immediate context + the adapter LUID it was created on.
#[derive(Clone)]
pub struct GpuDevice {
    pub device: ID3D11Device,
    pub context: ID3D11DeviceContext,
    pub adapter_luid: u64,
}

impl GpuDevice {
    /// Create a device on the adapter with `luid`, or fall back to the default
    /// hardware adapter when `luid == 0`.
    pub fn create_for_luid(luid: u64) -> Result<Self, HostError> {
        if luid == 0 {
            return Self::create_default();
        }
        let adapters = list_adapters();
        let found = adapters.iter().find(|adapter| adapter.luid == luid);
        match found {
            Some(adapter) => Self::create_for_adapter(&adapter.adapter),
            None => Err(HostError::Capture(format!(
                "DXGI adapter LUID {luid:#x} not found"
            ))),
        }
    }

    pub fn create_for_adapter(adapter: &IDXGIAdapter1) -> Result<Self, HostError> {
        let desc = unsafe { adapter.GetDesc1()? };
        let luid = luid_to_u64(desc.AdapterLuid);
        let adapter_base: IDXGIAdapter = adapter.cast()?;
        let (device, context) = create_d3d11_device(Some(&adapter_base))?;
        Ok(Self {
            device,
            context,
            adapter_luid: luid,
        })
    }

    pub fn create_default() -> Result<Self, HostError> {
        let (device, context) = create_d3d11_device(None)?;
        // Resolve the actual LUID from the device's DXGI adapter.
        let dxgi_device: windows::Win32::Graphics::Dxgi::IDXGIDevice = device.cast()?;
        let adapter = unsafe { dxgi_device.GetAdapter()? };
        let desc = unsafe { adapter.GetDesc()? };
        Ok(Self {
            device,
            context,
            adapter_luid: luid_to_u64(desc.AdapterLuid),
        })
    }
}

/// Enumerate all DXGI adapters (skipping failures; bounded at 64).
pub fn list_adapters() -> Vec<AdapterInfo> {
    let mut out = Vec::new();
    let Ok(factory) = (unsafe { CreateDXGIFactory1::<IDXGIFactory1>() }) else {
        return out;
    };
    for index in 0..64u32 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(index) }) else {
            break;
        };
        let Ok(desc) = (unsafe { adapter.GetDesc1() }) else {
            continue;
        };
        let is_software = (desc.Flags & DXGI_ADAPTER_FLAG_SOFTWARE.0 as u32) != 0;
        out.push(AdapterInfo {
            luid: luid_to_u64(desc.AdapterLuid),
            description: wide_to_string(&desc.Description),
            is_software,
            adapter,
            desc,
        });
    }
    out
}

/// Order candidate encoder adapters for cross-adapter Optimus fallback:
/// exclude software, virtual display adapters and the capture adapter; prefer
/// the adapter with the most dedicated video memory (RTX/NVENC before UHD/QSV
/// when capturing on the iGPU).
/// Tuple fields: `(luid, is_software, dedicated_video_memory, is_virtual)`.
#[must_use]
pub fn encoder_adapter_order(candidates: &[(u64, bool, u64, bool)], capture_luid: u64) -> Vec<u64> {
    let mut filtered: Vec<(u64, bool, u64, bool)> = candidates
        .iter()
        .copied()
        .filter(|(luid, is_software, _, is_virtual)| {
            !*is_software && !*is_virtual && *luid != capture_luid
        })
        .collect();
    filtered.sort_by(|a, b| b.2.cmp(&a.2).then_with(|| a.0.cmp(&b.0)));
    filtered.into_iter().map(|(luid, _, _, _)| luid).collect()
}

/// Preferred render/encode GPU LUID (largest dedicated VRAM, non-software,
/// non-virtual adapter).
#[must_use]
pub fn preferred_render_gpu_luid() -> Option<u64> {
    let mut adapters: Vec<AdapterInfo> = list_adapters()
        .into_iter()
        .filter(|adapter| {
            !adapter.is_software && !crate::monitors::is_virtual_adapter_description(&adapter.description)
        })
        .collect();
    adapters.sort_by_key(|adapter| std::cmp::Reverse(adapter.desc.DedicatedVideoMemory));
    adapters.first().map(|adapter| adapter.luid)
}

/// Create a 2D texture with a single mip/array slice.
pub fn create_texture2d(
    device: &ID3D11Device,
    width: u32,
    height: u32,
    format: DXGI_FORMAT,
    bind_flags: u32,
    misc_flags: u32,
    usage: D3D11_USAGE,
    cpu_access: u32,
) -> Result<ID3D11Texture2D, HostError> {
    let desc = D3D11_TEXTURE2D_DESC {
        Width: width,
        Height: height,
        MipLevels: 1,
        ArraySize: 1,
        Format: format,
        SampleDesc: DXGI_SAMPLE_DESC {
            Count: 1,
            Quality: 0,
        },
        Usage: usage,
        BindFlags: bind_flags,
        CPUAccessFlags: cpu_access,
        MiscFlags: misc_flags,
    };
    let mut texture: Option<ID3D11Texture2D> = None;
    unsafe {
        device.CreateTexture2D(&desc, None, Some(&mut texture))?;
    }
    texture.ok_or_else(|| HostError::Capture("CreateTexture2D returned no texture".into()))
}

/// Round dimensions down to even values suitable for NV12/H.264, preserving an
/// aspect ratio while fitting inside optional `max_w`/`max_h` bounds.
#[must_use]
pub fn scaled_even_dimensions(
    src_w: u32,
    src_h: u32,
    max_w: u32,
    max_h: u32,
) -> (u32, u32) {
    let src_w = src_w.max(2);
    let src_h = src_h.max(2);
    let limit_w = if max_w == 0 { u32::MAX } else { max_w.max(2) };
    let limit_h = if max_h == 0 { u32::MAX } else { max_h.max(2) };
    let scale_w = limit_w.min(src_w) as f64 / src_w as f64;
    let scale_h = limit_h.min(src_h) as f64 / src_h as f64;
    let scale = scale_w.min(scale_h).min(1.0);
    let width = ((src_w as f64 * scale).floor() as u32).max(2) & !1;
    let height = ((src_h as f64 * scale).floor() as u32).max(2) & !1;
    (width.max(2), height.max(2))
}

struct Nv12Output {
    texture: ID3D11Texture2D,
    view: ID3D11VideoProcessorOutputView,
    keyed_mutex: Option<IDXGIKeyedMutex>,
    shared_handle: Option<HANDLE>,
}

impl Drop for Nv12Output {
    fn drop(&mut self) {
        if let Some(handle) = self.shared_handle
            && !handle.is_invalid()
        {
            let _ = unsafe { CloseHandle(handle) };
        }
    }
}

/// Acquire an `IDXGIKeyedMutex` and reject `WAIT_TIMEOUT` / `WAIT_ABANDONED`.
///
/// The generated `AcquireSync` wrapper maps any non-negative `HRESULT` to
/// `Ok(())`, silently accepting the two `WAIT_*` codes; this raw check keeps
/// timeouts from being treated as lock ownership.
fn acquire_keyed_mutex(
    mutex: &IDXGIKeyedMutex,
    key: u64,
    timeout_ms: u32,
) -> Result<(), HostError> {
    let hr = unsafe {
        (windows::core::Interface::vtable(mutex).AcquireSync)(
            windows::core::Interface::as_raw(mutex),
            key,
            timeout_ms,
        )
    };
    if hr.0 == 0 {
        return Ok(());
    }
    const WAIT_ABANDONED: i32 = 0x0000_0080;
    const WAIT_TIMEOUT: i32 = 0x0000_0102;
    if hr.0 == WAIT_TIMEOUT {
        return Err(HostError::Encode(format!(
            "keyed mutex acquire key {key} timed out after {timeout_ms} ms"
        )));
    }
    if hr.0 == WAIT_ABANDONED {
        // Ownership was granted despite the abandoned state; release it before
        // failing so the next attempt sees a consistent mutex.
        let _ = unsafe { mutex.ReleaseSync(0) };
        return Err(HostError::Encode(format!(
            "keyed mutex acquire key {key} reported WAIT_ABANDONED"
        )));
    }
    Err(HostError::Windows(windows::core::Error::from_hresult(hr)))
}

/// GPU-side BGRA→NV12 converter with a bounded pool of output textures.
///
/// When `shared_nthandle` is set, every output texture is created with
/// `D3D11_RESOURCE_MISC_SHARED_NTHANDLE | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX`
/// and exposes an NT handle for [`CrossAdapterBridge`]. The producer acquires
/// the keyed mutex with key 0, writes NV12, flushes, and releases with key 1;
/// the consumer acquires key 1 and releases key 0.
pub struct Nv12Converter {
    device: GpuDevice,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    outputs: Vec<Nv12Output>,
    dst_width: u32,
    dst_height: u32,
}

impl Nv12Converter {
    pub fn new(
        device: GpuDevice,
        src_width: u32,
        src_height: u32,
        dst_width: u32,
        dst_height: u32,
        fps: u32,
        pool_size: usize,
        shared_nthandle: bool,
    ) -> Result<Self, HostError> {
        let pool_size = pool_size.max(1);
        let dst_width = dst_width.max(2) & !1;
        let dst_height = dst_height.max(2) & !1;
        let src_width = src_width.max(2);
        let src_height = src_height.max(2);
        let fps = fps.max(1);

        let video_device: ID3D11VideoDevice = device.device.cast()?;
        let video_context: ID3D11VideoContext = device.context.cast()?;
        let content = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
            InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
            InputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            InputWidth: src_width,
            InputHeight: src_height,
            OutputFrameRate: windows::Win32::Graphics::Dxgi::Common::DXGI_RATIONAL {
                Numerator: fps,
                Denominator: 1,
            },
            OutputWidth: dst_width,
            OutputHeight: dst_height,
            Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
        };
        let enumerator = unsafe { video_device.CreateVideoProcessorEnumerator(&content)? };
        let processor = unsafe { video_device.CreateVideoProcessor(&enumerator, 0)? };

        // Render-target for the video processor, plus VIDEO_ENCODER for MFTs
        // that check it (older drivers reject the flag, hence the fallback).
        let preferred_bind =
            D3D11_BIND_RENDER_TARGET.0 as u32 | D3D11_BIND_VIDEO_ENCODER.0 as u32;
        let fallback_bind = D3D11_BIND_RENDER_TARGET.0 as u32;
        let misc_flags = if shared_nthandle {
            (D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0 | D3D11_RESOURCE_MISC_SHARED_KEYEDMUTEX.0) as u32
        } else {
            0
        };
        let mut outputs = Vec::with_capacity(pool_size);
        for _ in 0..pool_size {
            let texture = create_texture2d(
                &device.device,
                dst_width,
                dst_height,
                DXGI_FORMAT_NV12,
                preferred_bind,
                misc_flags,
                D3D11_USAGE_DEFAULT,
                0,
            )
            .or_else(|_| {
                create_texture2d(
                    &device.device,
                    dst_width,
                    dst_height,
                    DXGI_FORMAT_NV12,
                    fallback_bind,
                    misc_flags,
                    D3D11_USAGE_DEFAULT,
                    0,
                )
            })?;
            let view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut view: Option<ID3D11VideoProcessorOutputView> = None;
            unsafe {
                video_device.CreateVideoProcessorOutputView(
                    &texture,
                    &enumerator,
                    &view_desc,
                    Some(&mut view),
                )?;
            }
            let view = view.ok_or_else(|| {
                HostError::Capture("CreateVideoProcessorOutputView returned no view".into())
            })?;
            let (keyed_mutex, shared_handle) = if shared_nthandle {
                let keyed_mutex: IDXGIKeyedMutex = texture.cast()?;
                let resource: IDXGIResource1 = texture.cast()?;
                let access = DXGI_SHARED_RESOURCE_READ.0 | DXGI_SHARED_RESOURCE_WRITE.0;
                let handle = unsafe {
                    resource.CreateSharedHandle(None, access, PCWSTR::null())?
                };
                (Some(keyed_mutex), Some(handle))
            } else {
                (None, None)
            };
            outputs.push(Nv12Output {
                texture,
                view,
                keyed_mutex,
                shared_handle,
            });
        }

        Ok(Self {
            device,
            video_device,
            video_context,
            enumerator,
            processor,
            outputs,
            dst_width,
            dst_height,
        })
    }

    #[must_use]
    pub fn dst_dimensions(&self) -> (u32, u32) {
        (self.dst_width, self.dst_height)
    }

    /// NV12 texture at `pool_index` (valid on the capture device).
    pub fn output_texture(&self, pool_index: usize) -> Result<&ID3D11Texture2D, HostError> {
        self.outputs
            .get(pool_index)
            .map(|o| &o.texture)
            .ok_or_else(|| HostError::Capture("nv12 pool index out of range".into()))
    }

    /// Shared NT handles for cross-adapter consumption. The converter retains
    /// ownership and closes them on drop; consumers must not close them.
    pub fn shared_handles(&self) -> Vec<HANDLE> {
        self.outputs
            .iter()
            .filter_map(|o| o.shared_handle)
            .collect()
    }

    /// Convert `source` (BGRA8) into the NV12 pool texture at `pool_index` on
    /// the GPU. `source_rect`/`dest_rect` are in pixels; odd source sizes are
    /// handled by cropping one pixel in the caller-supplied rectangles.
    pub fn blit(
        &self,
        source: &ID3D11Texture2D,
        pool_index: usize,
        source_rect: RECT,
        dest_rect: RECT,
    ) -> Result<(), HostError> {
        let output = self
            .outputs
            .get(pool_index)
            .ok_or_else(|| HostError::Capture("nv12 pool index out of range".into()))?;
        let input_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
            FourCC: 0,
            ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
            Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                Texture2D: D3D11_TEX2D_VPIV {
                    MipSlice: 0,
                    ArraySlice: 0,
                },
            },
        };
        let mut input_view: Option<ID3D11VideoProcessorInputView> = None;
        unsafe {
            self.video_device.CreateVideoProcessorInputView(
                source,
                &self.enumerator,
                &input_desc,
                Some(&mut input_view),
            )?;
        }
        let input_view = input_view.ok_or_else(|| {
            HostError::Capture("CreateVideoProcessorInputView returned no view".into())
        })?;

        if let Some(mutex) = &output.keyed_mutex {
            acquire_keyed_mutex(mutex, 0, 1000)?;
        }

        let result = unsafe {
            self.video_context
                .VideoProcessorSetStreamFrameFormat(&self.processor, 0, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE);
            self.video_context.VideoProcessorSetStreamSourceRect(
                &self.processor,
                0,
                true,
                Some(&source_rect),
            );
            self.video_context.VideoProcessorSetStreamDestRect(
                &self.processor,
                0,
                true,
                Some(&dest_rect),
            );
            self.video_context
                .VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&dest_rect));
            let mut stream = D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                OutputIndex: 0,
                InputFrameOrField: 0,
                ..Default::default()
            };
            stream.pInputSurface = ManuallyDrop::new(Some(input_view));
            let mut streams = [stream];
            let blt = self
                .video_context
                .VideoProcessorBlt(&self.processor, &output.view, 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            blt
        };
        // Submit the VideoProcessor blit to the GPU before the MFT samples the
        // NV12 texture (the MFT may use its own context/queue for the encode).
        unsafe {
            self.device.context.Flush();
        }
        let release = if let Some(mutex) = &output.keyed_mutex {
            unsafe { mutex.ReleaseSync(1).map_err(HostError::from) }
        } else {
            Ok(())
        };
        result?;
        release
    }
}

/// Cross-adapter GPU bridge: opens capture-device shared NV12 textures on the
/// encoder device and copies them into local NV12 textures for the MFT.
pub struct CrossAdapterBridge {
    encoder_device: GpuDevice,
    opened: Vec<ID3D11Texture2D>,
    opened_mutex: Vec<IDXGIKeyedMutex>,
    local: Vec<ID3D11Texture2D>,
    transfers: u64,
}

impl CrossAdapterBridge {
    pub fn new(
        encoder_device: GpuDevice,
        shared_handles: &[HANDLE],
        width: u32,
        height: u32,
    ) -> Result<Self, HostError> {
        if shared_handles.is_empty() {
            return Err(HostError::Encode(
                "cross-adapter bridge requires at least one shared handle".into(),
            ));
        }
        let device1: ID3D11Device1 = encoder_device.device.cast()?;
        let mut opened = Vec::with_capacity(shared_handles.len());
        let mut opened_mutex = Vec::with_capacity(shared_handles.len());
        let mut local = Vec::with_capacity(shared_handles.len());
        let mut result: Result<(), HostError> = Ok(());
        for handle in shared_handles {
            let opened_result: Result<(), HostError> = (|| {
                let texture: ID3D11Texture2D = unsafe { device1.OpenSharedResource1(*handle) }
                    .map_err(|e| {
                        HostError::Encode(format!("OpenSharedResource1({handle:?}) failed: {e}"))
                    })?;
                let mutex: IDXGIKeyedMutex = texture.cast().map_err(|e| {
                    HostError::Encode(format!("shared texture has no keyed mutex: {e}"))
                })?;
                let local_texture = create_texture2d(
                    &encoder_device.device,
                    width.max(2) & !1,
                    height.max(2) & !1,
                    DXGI_FORMAT_NV12,
                    D3D11_BIND_RENDER_TARGET.0 as u32,
                    0,
                    D3D11_USAGE_DEFAULT,
                    0,
                )
                .map_err(|e| {
                    HostError::Encode(format!(
                        "encoder-device NV12 texture creation failed: {e}"
                    ))
                })?;
                opened.push(texture);
                opened_mutex.push(mutex);
                local.push(local_texture);
                Ok(())
            })();
            if let Err(err) = opened_result {
                result = Err(err);
                break;
            }
        }
        result?;
        Ok(Self {
            encoder_device,
            opened,
            opened_mutex,
            local,
            transfers: 0,
        })
    }

    #[must_use]
    pub fn transfers(&self) -> u64 {
        self.transfers
    }

    /// Encoder-device NV12 texture for `pool_index`, holding the last copied
    /// frame. Reused for static-desktop IDR refresh and PLI responses so the
    /// keyed mutex is not acquired without a producer blit.
    pub fn local_texture(&self, pool_index: usize) -> Result<ID3D11Texture2D, HostError> {
        self.local
            .get(pool_index)
            .cloned()
            .ok_or_else(|| HostError::Encode("cross-adapter pool index out of range".into()))
    }

    /// Copy the shared NV12 texture at `pool_index` into the encoder device's
    /// local NV12 texture and return a reference to the local texture.
    pub fn copy_to_local(&mut self, pool_index: usize) -> Result<ID3D11Texture2D, HostError> {
        let opened = self
            .opened
            .get(pool_index)
            .ok_or_else(|| HostError::Encode("cross-adapter pool index out of range".into()))?;
        let mutex = self
            .opened_mutex
            .get(pool_index)
            .ok_or_else(|| HostError::Encode("cross-adapter pool index out of range".into()))?;
        let local = self
            .local
            .get(pool_index)
            .ok_or_else(|| HostError::Encode("cross-adapter pool index out of range".into()))?
            .clone();
        acquire_keyed_mutex(mutex, 1, 1000)?;
        unsafe {
            self.encoder_device.context.CopyResource(&local, opened);
            self.encoder_device.context.Flush();
        }
        let release = unsafe { mutex.ReleaseSync(0).map_err(HostError::from) };
        release?;
        self.transfers = self.transfers.saturating_add(1);
        Ok(local)
    }
}

/// Allocate a BGRA staging texture and copy a captured GPU texture into a
/// tightly packed CPU buffer (software fallback only).
pub struct BgraReadback {
    staging: ID3D11Texture2D,
    width: u32,
    height: u32,
}

impl BgraReadback {
    pub fn new(device: &ID3D11Device, width: u32, height: u32) -> Result<Self, HostError> {
        let staging = create_texture2d(
            device,
            width,
            height,
            DXGI_FORMAT_B8G8R8A8_UNORM,
            0,
            0,
            windows::Win32::Graphics::Direct3D11::D3D11_USAGE_STAGING,
            windows::Win32::Graphics::Direct3D11::D3D11_CPU_ACCESS_READ.0 as u32,
        )?;
        Ok(Self {
            staging,
            width,
            height,
        })
    }

    pub fn read_bgra(
        &self,
        context: &ID3D11DeviceContext,
        source: &ID3D11Texture2D,
        out: &mut Vec<u8>,
    ) -> Result<(), HostError> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
        };
        struct UnmapGuard<'a> {
            context: &'a ID3D11DeviceContext,
            resource: &'a ID3D11Texture2D,
        }
        impl Drop for UnmapGuard<'_> {
            fn drop(&mut self) {
                unsafe { self.context.Unmap(self.resource, 0) };
            }
        }

        unsafe {
            context.CopyResource(&self.staging, source);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            context.Map(&self.staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))?;
            let _unmap = UnmapGuard {
                context,
                resource: &self.staging,
            };
            let row_bytes = self.width as usize * 4;
            if mapped.pData.is_null() || (mapped.RowPitch as usize) < row_bytes {
                return Err(HostError::Capture(format!(
                    "invalid BGRA staging map: null={} pitch={} row_bytes={row_bytes}",
                    mapped.pData.is_null(),
                    mapped.RowPitch
                )));
            }
            out.clear();
            let total = row_bytes
                .checked_mul(self.height as usize)
                .ok_or_else(|| HostError::Capture("BGRA buffer size overflow".into()))?;
            out.reserve(total);
            let base = mapped.pData as *const u8;
            let pitch = mapped.RowPitch as usize;
            for row in 0..self.height as usize {
                let src = base.add(row * pitch);
                let slice = std::slice::from_raw_parts(src, row_bytes);
                out.extend_from_slice(slice);
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::encoder_adapter_order;

    #[test]
    fn optimus_encoder_adapters_prefer_discrete_gpu_and_skip_virtual_and_software() {
        // (luid, is_software, dedicated_video_memory, is_virtual)
        let candidates = [
            (0x100, false, 128 * 1024 * 1024, false), // Intel UHD (capture adapter)
            (0x200, false, 4 * 1024 * 1024 * 1024, false), // RTX 2050
            (0x300, true, 64 * 1024 * 1024 * 1024, false), // WARP
            (0x400, false, 512 * 1024 * 1024, false), // AMD dGPU
            (0x500, false, 8 * 1024 * 1024 * 1024, true), // SudoVDA virtual adapter
        ];
        assert_eq!(encoder_adapter_order(&candidates, 0x100), vec![0x200, 0x400]);
        // Capture adapter is skipped even if it has the most VRAM; remaining
        // candidates stay ranked by dedicated VRAM.
        assert_eq!(encoder_adapter_order(&candidates, 0x200), vec![0x400, 0x100]);
        assert!(!encoder_adapter_order(&candidates, 0x100).contains(&0x500));
    }
    use super::*;

    #[test]
    fn scaled_dimensions_are_even_and_preserve_aspect() {
        assert_eq!(scaled_even_dimensions(1920, 1080, 0, 0), (1920, 1080));
        assert_eq!(scaled_even_dimensions(1920, 1080, 1280, 720), (1280, 720));
        assert_eq!(scaled_even_dimensions(1920, 1080, 1000, 1000), (1000, 562));
        assert_eq!(scaled_even_dimensions(1919, 1079, 0, 0), (1918, 1078));
        assert_eq!(scaled_even_dimensions(1080, 1920, 0, 1000), (562, 1000));
        assert_eq!(scaled_even_dimensions(1920, 1080, 1, 1), (2, 2));
        assert_eq!(scaled_even_dimensions(1, 1, 0, 0), (2, 2));
    }
}
