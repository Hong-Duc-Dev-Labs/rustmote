//! Windows.Graphics.Capture fallback used when DXGI Desktop Duplication cannot
//! be opened (hybrid adapter edge cases, remote sessions, protected desktop
//! quirks). Cursor capture is disabled; pointer position/visibility is polled
//! with `GetCursorInfo` and sent on the separate cursor stream (no bitmap shape
//! is available through WGC, so clients render their default pointer until the
//! DXGI path returns).

use std::ffi::c_void;
use std::thread;
use std::time::{Duration, Instant};

use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::IDXGIDevice;
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSORINFO, CURSOR_SHOWING, GetCursorInfo,
};
use windows::core::{HSTRING, Interface};

use crate::capture::{
    CaptureBackendKind, CaptureError, CapturedFrame, FrameSource, PointerUpdate,
};
use crate::gpu::GpuDevice;
use crate::monitors::MonitorBinding;
use crate::monotonic_us;

/// WGC frame source for one monitor.
pub struct WgcCapture {
    gpu: GpuDevice,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    current_frame: Option<Direct3D11CaptureFrame>,
    current_texture: Option<ID3D11Texture2D>,
    width: u32,
    height: u32,
}

impl WgcCapture {
    pub fn new(binding: &MonitorBinding) -> Result<Self, CaptureError> {
        let gpu = GpuDevice::create_default().map_err(|e| CaptureError::Unavailable(e.to_string()))?;
        let dxgi_device: IDXGIDevice = gpu.device.cast()?;
        let inspectable = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi_device)? };
        let winrt_device: IDirect3DDevice = inspectable.cast()?;
        let interop: IGraphicsCaptureItemInterop = unsafe {
            RoGetActivationFactory(&HSTRING::from(
                "Windows.Graphics.Capture.GraphicsCaptureItem",
            ))?
        };
        let hmonitor = HMONITOR(binding.hmonitor as *mut c_void);
        let item: GraphicsCaptureItem = unsafe { interop.CreateForMonitor(hmonitor)? };
        let width = binding.monitor.bounds_px.width.max(2);
        let height = binding.monitor.bounds_px.height.max(2);
        let frame_pool = Direct3D11CaptureFramePool::CreateFreeThreaded(
            &winrt_device,
            DirectXPixelFormat::B8G8R8A8UIntNormalized,
            2,
            SizeInt32 {
                Width: width as i32,
                Height: height as i32,
            },
        )?;
        let session = frame_pool.CreateCaptureSession(&item)?;
        let _ = session.SetIsCursorCaptureEnabled(false);
        let _ = session.SetIsBorderRequired(false);
        session.StartCapture()?;
        Ok(Self {
            gpu,
            frame_pool,
            session,
            current_frame: None,
            current_texture: None,
            width,
            height,
        })
    }
}

impl FrameSource for WgcCapture {
    fn backend(&self) -> CaptureBackendKind {
        CaptureBackendKind::Wgc
    }

    fn device(&self) -> &ID3D11Device {
        &self.gpu.device
    }

    fn context(&self) -> &ID3D11DeviceContext {
        &self.gpu.context
    }

    fn adapter_luid(&self) -> u64 {
        self.gpu.adapter_luid
    }

    fn dimensions(&self) -> (u32, u32) {
        (self.width, self.height)
    }

    fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CaptureError> {
        if self.current_frame.is_some() {
            return Err(CaptureError::Unavailable(
                "previous WGC frame not released".into(),
            ));
        }
        let deadline = Instant::now() + Duration::from_millis(u64::from(timeout_ms));
        loop {
            match self.frame_pool.TryGetNextFrame() {
                Ok(frame) => {
                    let surface = frame.Surface()?;
                    let access: IDirect3DDxgiInterfaceAccess = surface.cast()?;
                    let texture: ID3D11Texture2D = unsafe { access.GetInterface()? };
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { texture.GetDesc(&mut desc) };
                    self.width = desc.Width;
                    self.height = desc.Height;
                    let pointer = poll_cursor();
                    self.current_frame = Some(frame);
                    self.current_texture = Some(texture.clone());
                    return Ok(Some(CapturedFrame {
                        texture,
                        width: desc.Width,
                        height: desc.Height,
                        new_desktop: true,
                        dirty_rects: 0,
                        moved_rects: 0,
                        capture_ts_us: monotonic_us(),
                        pointer,
                    }));
                }
                Err(_) => {
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    thread::sleep(Duration::from_millis(2));
                }
            }
        }
    }

    fn release(&mut self) -> Result<(), CaptureError> {
        self.current_texture = None;
        if let Some(frame) = self.current_frame.take() {
            let _ = frame.Close();
        }
        Ok(())
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.release();
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn poll_cursor() -> Option<PointerUpdate> {
    let mut info = CURSORINFO {
        cbSize: u32::try_from(std::mem::size_of::<CURSORINFO>()).unwrap_or(0),
        ..Default::default()
    };
    unsafe { GetCursorInfo(&mut info).ok()? };
    let visible = (info.flags.0 & CURSOR_SHOWING.0) != 0;
    Some(PointerUpdate {
        position_x: info.ptScreenPos.x,
        position_y: info.ptScreenPos.y,
        visible,
        shape: None,
    })
}
