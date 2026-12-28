//! Windows.Graphics.Capture fallback used when DXGI Desktop Duplication cannot
//! be opened (hybrid adapter edge cases, remote sessions, protected desktop
//! quirks). Cursor capture is disabled; pointer position/visibility is polled
//! with `GetCursorInfo` and sent on the separate cursor stream (no bitmap shape
//! is available through WGC, so clients render their default pointer until the
//! DXGI path returns).

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread;
use std::time::{Duration, Instant};

use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::Win32::Graphics::Dxgi::{DXGI_ERROR_ACCESS_LOST, IDXGIDevice};
use windows::Win32::Graphics::Gdi::HMONITOR;
use windows::Win32::System::WinRT::Direct3D11::{
    CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess,
};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::System::WinRT::RoGetActivationFactory;
use windows::Win32::UI::WindowsAndMessaging::{
    CURSORINFO, CURSOR_SHOWING, GetCursorInfo,
};
use windows::core::{HSTRING, IInspectable, Interface};

use crate::capture::{
    CaptureBackendKind, CaptureError, CapturedFrame, FrameSource, PointerUpdate,
};
use crate::gpu::GpuDevice;
use crate::monitors::MonitorBinding;
use crate::monotonic_us;

/// WGC frame source for one monitor.
pub struct WgcCapture {
    gpu: GpuDevice,
    winrt_device: IDirect3DDevice,
    frame_pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    closed_token: i64,
    item_closed: Arc<AtomicBool>,
    current_frame: Option<Direct3D11CaptureFrame>,
    last_texture: Option<ID3D11Texture2D>,
    last_cursor: Option<(i32, i32, bool)>,
    width: u32,
    height: u32,
}

impl WgcCapture {
    pub fn new(binding: &MonitorBinding) -> Result<Self, CaptureError> {
        let gpu = GpuDevice::create_for_luid(binding.adapter_luid)
            .map_err(|e| CaptureError::Unavailable(e.to_string()))?;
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
        let item_closed = Arc::new(AtomicBool::new(false));
        let closed_flag = item_closed.clone();
        let handler = TypedEventHandler::<GraphicsCaptureItem, IInspectable>::new(
            move |_sender, _args| {
                closed_flag.store(true, Ordering::SeqCst);
                Ok(())
            },
        );
        let closed_token = item.Closed(&handler)?;
        session.StartCapture()?;
        Ok(Self {
            gpu,
            winrt_device,
            frame_pool,
            session,
            item,
            closed_token,
            item_closed,
            current_frame: None,
            last_texture: None,
            last_cursor: None,
            width,
            height,
        })
    }

    fn next_cursor_update(&mut self) -> Option<PointerUpdate> {
        let pointer = poll_cursor()?;
        let state = (pointer.position_x, pointer.position_y, pointer.visible);
        if self.last_cursor == Some(state) {
            return None;
        }
        self.last_cursor = Some(state);
        Some(pointer)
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
            if self.item_closed.load(Ordering::SeqCst) {
                return Err(CaptureError::AccessLost);
            }
            match self.frame_pool.TryGetNextFrame() {
                Ok(frame) => {
                    let content = frame.ContentSize().map_err(map_wgc_error)?;
                    if content.Width <= 0 || content.Height <= 0 {
                        let _ = frame.Close();
                        return Err(CaptureError::Unavailable(
                            "WGC frame has empty content size".into(),
                        ));
                    }
                    let content_w = content.Width as u32;
                    let content_h = content.Height as u32;
                    if (content_w, content_h) != (self.width, self.height) {
                        self.frame_pool
                            .Recreate(
                                &self.winrt_device,
                                DirectXPixelFormat::B8G8R8A8UIntNormalized,
                                2,
                                SizeInt32 {
                                    Width: content.Width,
                                    Height: content.Height,
                                },
                            )
                            .map_err(map_wgc_error)?;
                        self.width = content_w;
                        self.height = content_h;
                        let _ = frame.Close();
                        return Err(CaptureError::ModeChanged {
                            width: content_w,
                            height: content_h,
                        });
                    }
                    let surface = frame.Surface().map_err(map_wgc_error)?;
                    let access: IDirect3DDxgiInterfaceAccess =
                        surface.cast().map_err(map_wgc_error)?;
                    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }
                        .map_err(map_wgc_error)?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    unsafe { texture.GetDesc(&mut desc) };
                    let pointer = self.next_cursor_update();
                    self.last_texture = Some(texture.clone());
                    self.current_frame = Some(frame);
                    return Ok(Some(CapturedFrame {
                        texture,
                        width: desc.Width,
                        height: desc.Height,
                        new_desktop: true,
                        capture_ts_us: monotonic_us(),
                        pointer,
                    }));
                }
                Err(err) if is_no_frame_error(&err) => {
                    // Desktop pixels are static, but the pointer can still move:
                    // emit a pointer-only frame using the last captured texture.
                    if let Some(texture) = self.last_texture.clone()
                        && let Some(pointer) = self.next_cursor_update()
                    {
                        return Ok(Some(CapturedFrame {
                            texture,
                            width: self.width,
                            height: self.height,
                            new_desktop: false,
                            capture_ts_us: monotonic_us(),
                            pointer: Some(pointer),
                        }));
                    }
                    if Instant::now() >= deadline {
                        return Ok(None);
                    }
                    thread::sleep(Duration::from_millis(2));
                }
                Err(err) => return Err(map_wgc_error(err)),
            }
        }
    }

    fn release(&mut self) -> Result<(), CaptureError> {
        if let Some(frame) = self.current_frame.take() {
            let _ = frame.Close();
        }
        Ok(())
    }
}

impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.release();
        let _ = self.item.RemoveClosed(self.closed_token);
        let _ = self.session.Close();
        let _ = self.frame_pool.Close();
    }
}

fn is_no_frame_error(err: &windows::core::Error) -> bool {
    err.code() == windows::core::Error::empty().code()
}

fn map_wgc_error(err: windows::core::Error) -> CaptureError {
    let code = err.code();
    if code == DXGI_ERROR_ACCESS_LOST
        || code == windows::Win32::Foundation::E_ACCESSDENIED
        || code == windows::Win32::Foundation::RO_E_CLOSED
    {
        CaptureError::AccessLost
    } else {
        CaptureError::Windows(err)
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wgc_error_mapping_distinguishes_no_frame_from_access_lost() {
        assert!(is_no_frame_error(&windows::core::Error::empty()));
        assert!(matches!(
            map_wgc_error(windows::core::Error::from_hresult(DXGI_ERROR_ACCESS_LOST)),
            CaptureError::AccessLost
        ));
        assert!(matches!(
            map_wgc_error(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_ACCESSDENIED
            )),
            CaptureError::AccessLost
        ));
        assert!(matches!(
            map_wgc_error(windows::core::Error::from_hresult(
                windows::Win32::Foundation::RO_E_CLOSED
            )),
            CaptureError::AccessLost
        ));
        assert!(matches!(
            map_wgc_error(windows::core::Error::from_hresult(
                windows::Win32::Foundation::E_INVALIDARG
            )),
            CaptureError::Windows(_)
        ));
    }
}
