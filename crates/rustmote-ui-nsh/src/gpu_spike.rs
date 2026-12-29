//! Gate A Spike: 1080p60 zero-copy video surface in `nsh-gpu`.
//!
//! On Windows, a D3D11 producer allocates a 1920x1080 BGRA texture with
//! `D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE` on DXGI
//! `EnumAdapters1(0)` (the exact default adapter opened by `nsh-platform-windows`
//! and `nsh-gpu`). `RemoteViewportRenderer` imports that NT handle straight into
//! `nsh-gpu`'s D3D12 `wgpu::Device` via `ID3D12Device::OpenSharedHandle` +
//! `create_texture_from_hal` with zero CPU pixel readback, and `nsh-platform-windows`
//! presents the rendered output to Direct2D via its own zero-copy shared texture.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU64, Ordering},
};
use std::time::Instant;

use nsh_gpu::{GpuContext, GpuFrame, GpuRenderer, GpuWaker, wgpu};
use rustmote_core::{CoreError, DecodedFrame, NativeFrameHandle, VideoSink};

pub const FRAME_WIDTH: u32 = 1920;
pub const FRAME_HEIGHT: u32 = 1080;

const BLIT_WGSL: &str = r#"
@group(0) @binding(0) var src_tex: texture_2d<f32>;
@group(0) @binding(1) var src_samp: sampler;

struct VsOut {
    @builtin(position) pos: vec4<f32>,
    @location(0) uv: vec2<f32>,
};

@vertex
fn vs_main(@builtin(vertex_index) idx: u32) -> VsOut {
    var pos = array<vec2<f32>, 3>(
        vec2<f32>(-1.0, -3.0),
        vec2<f32>(-1.0,  1.0),
        vec2<f32>( 3.0,  1.0),
    );
    var uv = array<vec2<f32>, 3>(
        vec2<f32>(0.0, 2.0),
        vec2<f32>(0.0, 0.0),
        vec2<f32>(2.0, 0.0),
    );
    var out: VsOut;
    out.pos = vec4<f32>(pos[idx], 0.0, 1.0);
    out.uv = uv[idx];
    return out;
}

@fragment
fn fs_main(in: VsOut) -> @location(0) vec4<f32> {
    return textureSample(src_tex, src_samp, in.uv);
}
"#;

#[derive(Debug, Clone, Default)]
pub struct GateAMetrics {
    pub d3d11_adapter: String,
    pub d3d11_luid: (u32, i32),
    pub d3d12_luid: (u32, i32),
    pub adapter_luid_match: bool,
    pub zero_copy_imported: bool,
    pub zero_copy_error: Option<String>,
    pub frames_rendered: u64,
    pub gpu_done_callbacks: u64,
    pub last_surface_dims: (u32, u32),
    pub render_times_us: Vec<u64>,
    pub frame_intervals_us: Vec<u64>,
}

pub struct SpikeShared {
    pub prepared: AtomicBool,
    pub shared_nt_handle: AtomicU64,
    pub waker: Mutex<Option<GpuWaker>>,
    pub metrics: Mutex<GateAMetrics>,
    pub gpu_done_count: Arc<AtomicU64>,
}

impl SpikeShared {
    #[must_use]
    pub fn new() -> Self {
        Self {
            prepared: AtomicBool::new(false),
            shared_nt_handle: AtomicU64::new(0),
            waker: Mutex::new(None),
            metrics: Mutex::new(GateAMetrics::default()),
            gpu_done_count: Arc::new(AtomicU64::new(0)),
        }
    }

    pub fn wake(&self) {
        if let Ok(guard) = self.waker.lock()
            && let Some(waker) = guard.as_ref()
        {
            waker.wake();
        }
    }
}

impl Default for SpikeShared {
    fn default() -> Self {
        Self::new()
    }
}

/// Bridges UI-agnostic `rustmote_core::VideoSink` into `nsh-gpu`.
pub struct NshVideoSink {
    shared: Arc<SpikeShared>,
}

impl NshVideoSink {
    #[must_use]
    pub fn new(shared: Arc<SpikeShared>) -> Self {
        Self { shared }
    }
}

impl VideoSink for NshVideoSink {
    fn submit_frame(&mut self, frame: DecodedFrame) -> Result<(), CoreError> {
        match frame.handle {
            NativeFrameHandle::D3d11SharedHandle(raw) if raw.raw() != 0 => {
                self.shared
                    .shared_nt_handle
                    .store(raw.raw() as u64, Ordering::Release);
                self.shared.wake();
                Ok(())
            }
            _ => Err(CoreError::InvalidFrame(
                "Windows zero-copy spike expects a non-null D3d11SharedHandle",
            )),
        }
    }
}

/// D3D11 1080p60 synthetic video producer on the default DXGI adapter.
#[cfg(windows)]
pub struct D3d11SharedProducer {
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    rtv: windows::Win32::Graphics::Direct3D11::ID3D11RenderTargetView,
    _texture: windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    shared_handle: windows::Win32::Foundation::HANDLE,
    pub adapter_name: String,
    pub adapter_luid: (u32, i32),
}

#[cfg(windows)]
impl D3d11SharedProducer {
    pub fn new(width: u32, height: u32) -> windows::core::Result<Self> {
        use windows::Win32::Graphics::{
            Direct3D::D3D_DRIVER_TYPE_UNKNOWN,
            Direct3D11::{
                D3D11_BIND_RENDER_TARGET, D3D11_BIND_SHADER_RESOURCE,
                D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_RESOURCE_MISC_SHARED,
                D3D11_RESOURCE_MISC_SHARED_NTHANDLE, D3D11_SDK_VERSION, D3D11_TEXTURE2D_DESC,
                D3D11_USAGE_DEFAULT, D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext,
                ID3D11RenderTargetView, ID3D11Texture2D,
            },
            Dxgi::{
                Common::{DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC},
                CreateDXGIFactory1, DXGI_SHARED_RESOURCE_READ, IDXGIFactory1, IDXGIResource1,
            },
        };
        use windows::core::Interface;

        // SAFETY: standard COM/DXGI initialization on adapter 0.
        unsafe {
            let factory: IDXGIFactory1 = CreateDXGIFactory1()?;
            let adapter = factory.EnumAdapters1(0)?;
            let desc = adapter.GetDesc1()?;
            let end = desc
                .Description
                .iter()
                .position(|&c| c == 0)
                .unwrap_or(desc.Description.len());
            let adapter_name = String::from_utf16_lossy(&desc.Description[..end]);
            let adapter_luid = (desc.AdapterLuid.LowPart, desc.AdapterLuid.HighPart);

            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            D3D11CreateDevice(
                &adapter,
                D3D_DRIVER_TYPE_UNKNOWN,
                windows::Win32::Foundation::HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.expect("D3D11CreateDevice returned no device");
            let context = context.expect("D3D11CreateDevice returned no context");

            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: width,
                Height: height,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: (D3D11_BIND_SHADER_RESOURCE.0 | D3D11_BIND_RENDER_TARGET.0) as u32,
                CPUAccessFlags: 0,
                MiscFlags: (D3D11_RESOURCE_MISC_SHARED.0 | D3D11_RESOURCE_MISC_SHARED_NTHANDLE.0)
                    as u32,
            };
            let mut texture: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&tex_desc, None, Some(&mut texture))?;
            let texture = texture.expect("CreateTexture2D returned no texture");

            let mut rtv: Option<ID3D11RenderTargetView> = None;
            device.CreateRenderTargetView(&texture, None, Some(&mut rtv))?;
            let rtv = rtv.expect("CreateRenderTargetView returned no RTV");

            let dxgi_res: IDXGIResource1 = texture.cast()?;
            let shared_handle =
                dxgi_res.CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ.0, None)?;

            Ok(Self {
                context,
                rtv,
                _texture: texture,
                shared_handle,
                adapter_name,
                adapter_luid,
            })
        }
    }

    #[must_use]
    pub fn shared_nt_handle_usize(&self) -> usize {
        self.shared_handle.0 as usize
    }

    /// Simulates a new 1080p GPU frame directly on D3D11 (zero CPU buffer traffic).
    pub fn produce_frame(&self, frame_idx: u64) {
        let phase = (frame_idx % 120) as f32 / 120.0;
        let color = [0.08 + 0.5 * phase, 0.25, 0.65 - 0.4 * phase, 1.0];
        // SAFETY: valid RTV and immediate context on the same D3D11 device.
        unsafe {
            self.context.ClearRenderTargetView(&self.rtv, &color);
            self.context.Flush();
        }
    }
}

#[cfg(windows)]
impl Drop for D3d11SharedProducer {
    fn drop(&mut self) {
        if !self.shared_handle.is_invalid() {
            // SAFETY: owns the NT handle returned by CreateSharedHandle.
            unsafe {
                let _ = windows::Win32::Foundation::CloseHandle(self.shared_handle);
            }
        }
    }
}

pub struct RemoteViewportRenderer {
    shared: Arc<SpikeShared>,
    pipeline: Option<wgpu::RenderPipeline>,
    pipeline_format: Option<wgpu::TextureFormat>,
    bind_group_layout: Option<wgpu::BindGroupLayout>,
    sampler: Option<wgpu::Sampler>,
    imported_texture: Option<wgpu::Texture>,
    bind_group: Option<wgpu::BindGroup>,
    imported_handle: u64,
    last_frame_at: Option<Instant>,
}

impl RemoteViewportRenderer {
    #[must_use]
    pub fn new(shared: Arc<SpikeShared>) -> Self {
        Self {
            shared,
            pipeline: None,
            pipeline_format: None,
            bind_group_layout: None,
            sampler: None,
            imported_texture: None,
            bind_group: None,
            imported_handle: 0,
            last_frame_at: None,
        }
    }

    fn ensure_pipeline(&mut self, device: &wgpu::Device, format: wgpu::TextureFormat) {
        if self.pipeline_format == Some(format) && self.pipeline.is_some() {
            return;
        }
        let bgl = self.bind_group_layout.get_or_insert_with(|| {
            device.create_bind_group_layout(&wgpu::BindGroupLayoutDescriptor {
                label: Some("rustmote-blit-bgl"),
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
                ],
            })
        });
        let shader = device.create_shader_module(wgpu::ShaderModuleDescriptor {
            label: Some("rustmote-blit-shader"),
            source: wgpu::ShaderSource::Wgsl(BLIT_WGSL.into()),
        });
        let layout = device.create_pipeline_layout(&wgpu::PipelineLayoutDescriptor {
            label: Some("rustmote-blit-layout"),
            bind_group_layouts: &[Some(bgl)],
            immediate_size: 0,
        });
        let pipeline = device.create_render_pipeline(&wgpu::RenderPipelineDescriptor {
            label: Some("rustmote-blit-pipeline"),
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
                    blend: None,
                    write_mask: wgpu::ColorWrites::ALL,
                })],
                compilation_options: Default::default(),
            }),
            primitive: wgpu::PrimitiveState::default(),
            depth_stencil: None,
            multisample: wgpu::MultisampleState::default(),
            multiview_mask: None,
            cache: None,
        });
        self.pipeline = Some(pipeline);
        self.pipeline_format = Some(format);
    }

    #[cfg(windows)]
    fn try_import_shared_handle(&mut self, device: &wgpu::Device) {
        let raw_handle = self.shared.shared_nt_handle.load(Ordering::Acquire);
        if raw_handle == 0 || raw_handle == self.imported_handle {
            return;
        }
        self.imported_handle = raw_handle;

        use windows::Win32::Foundation::HANDLE;
        use windows::Win32::Graphics::Direct3D12::ID3D12Resource;

        // SAFETY: inspecting wgpu DX12 HAL device to open a live NT shared D3D11 texture handle.
        let import_result: Result<wgpu::Texture, String> = (|| unsafe {
            let Some(hal_dev) = device.as_hal::<wgpu::hal::api::Dx12>() else {
                return Err("nsh-gpu wgpu::Device is not running on Dx12 backend".to_string());
            };
            let raw_d3d12 = hal_dev.raw_device();
            let luid = raw_d3d12.GetAdapterLuid();
            if let Ok(mut m) = self.shared.metrics.lock() {
                m.d3d12_luid = (luid.LowPart, luid.HighPart);
                m.adapter_luid_match = m.d3d11_luid == m.d3d12_luid;
            }

            let mut resource: Option<ID3D12Resource> = None;
            raw_d3d12
                .OpenSharedHandle(HANDLE(raw_handle as *mut core::ffi::c_void), &mut resource)
                .map_err(|e| format!("ID3D12Device::OpenSharedHandle failed: {e}"))?;
            let resource = resource.ok_or_else(|| "OpenSharedHandle returned None".to_string())?;

            let size = wgpu::Extent3d {
                width: FRAME_WIDTH,
                height: FRAME_HEIGHT,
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
            let tex = device.create_texture_from_hal::<wgpu::hal::api::Dx12>(
                hal_tex,
                &wgpu::TextureDescriptor {
                    label: Some("rustmote-d3d11-zero-copy"),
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
            Ok(tex)
        })();

        match import_result {
            Ok(tex) => {
                let view = tex.create_view(&wgpu::TextureViewDescriptor::default());
                let sampler = self
                    .sampler
                    .get_or_insert_with(|| device.create_sampler(&wgpu::SamplerDescriptor::default()));
                if let Some(bgl) = self.bind_group_layout.as_ref() {
                    let bg = device.create_bind_group(&wgpu::BindGroupDescriptor {
                        label: Some("rustmote-blit-bg"),
                        layout: bgl,
                        entries: &[
                            wgpu::BindGroupEntry {
                                binding: 0,
                                resource: wgpu::BindingResource::TextureView(&view),
                            },
                            wgpu::BindGroupEntry {
                                binding: 1,
                                resource: wgpu::BindingResource::Sampler(sampler),
                            },
                        ],
                    });
                    self.bind_group = Some(bg);
                }
                self.imported_texture = Some(tex);
                if let Ok(mut m) = self.shared.metrics.lock() {
                    m.zero_copy_imported = true;
                    m.zero_copy_error = None;
                }
            }
            Err(err) => {
                if let Ok(mut m) = self.shared.metrics.lock() {
                    m.zero_copy_imported = false;
                    m.zero_copy_error = Some(err);
                }
            }
        }
    }
}

impl GpuRenderer for RemoteViewportRenderer {
    fn prepare(&mut self, cx: &GpuContext<'_>) {
        if let Ok(mut w) = self.shared.waker.lock() {
            *w = Some(cx.waker());
        }
        self.sampler = Some(
            cx.device()
                .create_sampler(&wgpu::SamplerDescriptor::default()),
        );
        self.ensure_pipeline(cx.device(), wgpu::TextureFormat::Bgra8Unorm);
        #[cfg(windows)]
        self.try_import_shared_handle(cx.device());
        self.shared.prepared.store(true, Ordering::Release);
    }

    fn render(&mut self, frame: &mut GpuFrame<'_>) {
        let start = Instant::now();
        self.ensure_pipeline(frame.device(), frame.format());
        #[cfg(windows)]
        self.try_import_shared_handle(frame.device());

        {
            let target = frame.target().clone();
            let mut pass = frame.encoder().begin_render_pass(&wgpu::RenderPassDescriptor {
                label: Some("rustmote-remote-viewport-pass"),
                color_attachments: &[Some(wgpu::RenderPassColorAttachment {
                    view: &target,
                    resolve_target: None,
                    depth_slice: None,
                    ops: wgpu::Operations {
                        load: wgpu::LoadOp::Clear(wgpu::Color {
                            r: 0.05,
                            g: 0.08,
                            b: 0.14,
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
            if let (Some(pipeline), Some(bg)) = (self.pipeline.as_ref(), self.bind_group.as_ref()) {
                pass.set_pipeline(pipeline);
                pass.set_bind_group(0, bg, &[]);
                pass.draw(0..3, 0..1);
            }
        }

        let gpu_done = Arc::clone(&self.shared.gpu_done_count);
        frame.on_gpu_done(move || {
            gpu_done.fetch_add(1, Ordering::Relaxed);
        });

        let encode_us = start.elapsed().as_micros() as u64;
        let now = Instant::now();
        let interval_us = self
            .last_frame_at
            .map(|prev| now.duration_since(prev).as_micros() as u64);
        self.last_frame_at = Some(now);

        if let Ok(mut m) = self.shared.metrics.lock() {
            m.frames_rendered += 1;
            m.last_surface_dims = (frame.width(), frame.height());
            m.render_times_us.push(encode_us);
            if let Some(dt) = interval_us {
                m.frame_intervals_us.push(dt);
            }
        }
    }
}
