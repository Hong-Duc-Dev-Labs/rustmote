//! DXGI Desktop Duplication capture on the exact adapter that owns the monitor.

use std::ffi::c_void;

use windows::Win32::Foundation::RECT;
use windows::Win32::Graphics::Direct3D11::{
    D3D11_TEXTURE2D_DESC, ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D,
};
use windows::core::Interface;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_MODE_ROTATION, DXGI_MODE_ROTATION_ROTATE270, DXGI_MODE_ROTATION_ROTATE90,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_DEVICE_REMOVED, DXGI_ERROR_DEVICE_RESET,
    DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_MORE_DATA, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    DXGI_OUTDUPL_MOVE_RECT, DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIAdapter1, IDXGIFactory1,
    IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};

use crate::capture::{
    CaptureBackendKind, CaptureError, CapturedFrame, FrameSource, PointerUpdate,
};
use crate::cursor::CursorShape;
use crate::error::HostError;
use crate::gpu::GpuDevice;
use crate::monitors::{wide_to_string, MonitorBinding};
use crate::monotonic_us;

/// DXGI Desktop Duplication source bound to one output and its owning adapter.
pub struct DxgiCapture {
    gpu: GpuDevice,
    duplication: IDXGIOutputDuplication,
    width: u32,
    height: u32,
    acquired: bool,
    dirty_scratch: Vec<RECT>,
    move_scratch: Vec<DXGI_OUTDUPL_MOVE_RECT>,
}

impl DxgiCapture {
    /// Open desktop duplication for the adapter/output owning `binding.device_name`.
    pub fn new(binding: &MonitorBinding) -> Result<Self, CaptureError> {
        let (adapter, output) = find_output(&binding.device_name, binding.adapter_luid)?;
        let gpu = GpuDevice::create_for_adapter(&adapter)
            .map_err(|e| CaptureError::Unavailable(e.to_string()))?;
        let output1: IDXGIOutput1 = output.cast()?;
        let duplication = unsafe { output1.DuplicateOutput(&gpu.device) };
        let duplication = match duplication {
            Ok(dup) => dup,
            Err(err) => return Err(map_duplicate_error(err)),
        };
        let desc = unsafe { duplication.GetDesc() };
        let desktop = binding.monitor.bounds_px;
        let (mut width, mut height) = oriented_duplication_size(
            desc.ModeDesc.Width,
            desc.ModeDesc.Height,
            desc.Rotation,
            desktop.width,
            desktop.height,
        );
        if width == 0 || height == 0 {
            width = desktop.width;
            height = desktop.height;
        }
        Ok(Self {
            gpu,
            duplication,
            width,
            height,
            acquired: false,
            dirty_scratch: Vec::new(),
            move_scratch: Vec::new(),
        })
    }

    fn extract_pointer(
        &self,
        frame_info: &DXGI_OUTDUPL_FRAME_INFO,
    ) -> Option<PointerUpdate> {
        if frame_info.LastMouseUpdateTime == 0 && frame_info.PointerShapeBufferSize == 0 {
            return None;
        }
        let position_x = frame_info.PointerPosition.Position.x;
        let position_y = frame_info.PointerPosition.Position.y;
        let visible = frame_info.PointerPosition.Visible.as_bool();
        let shape = if frame_info.PointerShapeBufferSize > 0 {
            query_pointer_shape(&self.duplication, frame_info.PointerShapeBufferSize)
        } else {
            None
        };
        Some(PointerUpdate {
            position_x,
            position_y,
            visible,
            shape,
        })
    }

    fn query_dirty_rects(&mut self) -> u32 {
        let mut required = 0u32;
        let first = unsafe {
            self.duplication
                .GetFrameDirtyRects(0, std::ptr::null_mut(), &mut required)
        };
        if first.is_ok() && required == 0 {
            return 0;
        }
        let count = required as usize / std::mem::size_of::<RECT>();
        if count == 0 {
            return 0;
        }
        if self.dirty_scratch.len() < count {
            self.dirty_scratch.resize(count, RECT::default());
        }
        let mut buf_size = (self.dirty_scratch.len() * std::mem::size_of::<RECT>()) as u32;
        match unsafe {
            self.duplication.GetFrameDirtyRects(
                buf_size,
                self.dirty_scratch.as_mut_ptr(),
                &mut buf_size,
            )
        } {
            Ok(()) => (buf_size as usize / std::mem::size_of::<RECT>()) as u32,
            Err(_) => 0,
        }
    }

    fn query_moved_rects(&mut self) -> u32 {
        let mut required = 0u32;
        let first = unsafe {
            self.duplication
                .GetFrameMoveRects(0, std::ptr::null_mut(), &mut required)
        };
        if first.is_ok() && required == 0 {
            return 0;
        }
        let count = required as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>();
        if count == 0 {
            return 0;
        }
        if self.move_scratch.len() < count {
            self.move_scratch
                .resize(count, DXGI_OUTDUPL_MOVE_RECT::default());
        }
        let mut buf_size =
            (self.move_scratch.len() * std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32;
        match unsafe {
            self.duplication.GetFrameMoveRects(
                buf_size,
                self.move_scratch.as_mut_ptr(),
                &mut buf_size,
            )
        } {
            Ok(()) => (buf_size as usize / std::mem::size_of::<DXGI_OUTDUPL_MOVE_RECT>()) as u32,
            Err(_) => 0,
        }
    }
}

impl FrameSource for DxgiCapture {
    fn backend(&self) -> CaptureBackendKind {
        CaptureBackendKind::Dxgi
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
        if self.acquired {
            return Err(CaptureError::Unavailable(
                "previous duplication frame not released".into(),
            ));
        }
        let mut frame_info = DXGI_OUTDUPL_FRAME_INFO::default();
        let mut resource: Option<IDXGIResource> = None;
        let acquired = unsafe {
            self.duplication.AcquireNextFrame(timeout_ms, &mut frame_info, &mut resource)
        };
        match acquired {
            Ok(()) => {}
            Err(err) if err.code() == DXGI_ERROR_WAIT_TIMEOUT => return Ok(None),
            Err(err)
                if err.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST
                    || err.code() == DXGI_ERROR_DEVICE_REMOVED
                    || err.code() == DXGI_ERROR_DEVICE_RESET
                    || err.code() == windows::Win32::Foundation::E_ACCESSDENIED =>
            {
                return Err(CaptureError::AccessLost);
            }
            Err(err) => return Err(CaptureError::Windows(err)),
        }
        let Some(resource) = resource else {
            let _ = unsafe { self.duplication.ReleaseFrame() };
            return Err(CaptureError::Unavailable(
                "desktop duplication returned no resource".into(),
            ));
        };
        let texture: ID3D11Texture2D = match resource.cast() {
            Ok(texture) => texture,
            Err(err) => {
                let _ = unsafe { self.duplication.ReleaseFrame() };
                return Err(CaptureError::Windows(err));
            }
        };
        self.acquired = true;

        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        let (tex_w, tex_h) = (desc.Width, desc.Height);
        if tex_w != self.width || tex_h != self.height {
            self.width = tex_w;
            self.height = tex_h;
            let _ = self.release();
            return Err(CaptureError::ModeChanged {
                width: tex_w,
                height: tex_h,
            });
        }

        let new_desktop =
            frame_info.LastPresentTime != 0 || frame_info.AccumulatedFrames > 0;
        let (dirty_rects, moved_rects) = if new_desktop && frame_info.TotalMetadataBufferSize > 0 {
            (self.query_dirty_rects(), self.query_moved_rects())
        } else {
            (0, 0)
        };
        let pointer = self.extract_pointer(&frame_info);
        let capture_ts_us = monotonic_us();
        Ok(Some(CapturedFrame {
            texture,
            width: tex_w,
            height: tex_h,
            new_desktop,
            dirty_rects,
            moved_rects,
            capture_ts_us,
            pointer,
        }))
    }

    fn release(&mut self) -> Result<(), CaptureError> {
        if self.acquired {
            self.acquired = false;
            let result = unsafe { self.duplication.ReleaseFrame() };
            if let Err(err) = result
                && err.code() != DXGI_ERROR_ACCESS_LOST
            {
                return Err(CaptureError::Windows(err));
            }
        }
        Ok(())
    }
}

impl Drop for DxgiCapture {
    fn drop(&mut self) {
        let _ = self.release();
    }
}

/// Determine the upright desktop surface size for a duplicated output.
///
/// `DXGI_OUTDUPL_DESC::ModeDesc` is the panel mode on some drivers and the
/// upright desktop mode on others; for quarter turns the desktop rectangle's
/// orientation disambiguates it.
fn oriented_duplication_size(
    mode_w: u32,
    mode_h: u32,
    rotation: DXGI_MODE_ROTATION,
    desktop_w: u32,
    desktop_h: u32,
) -> (u32, u32) {
    let quarter_turn =
        rotation == DXGI_MODE_ROTATION_ROTATE90 || rotation == DXGI_MODE_ROTATION_ROTATE270;
    if !quarter_turn
        || mode_w == 0
        || mode_h == 0
        || mode_w == mode_h
        || desktop_w == 0
        || desktop_h == 0
        || desktop_w == desktop_h
    {
        return (mode_w, mode_h);
    }
    if (mode_w > mode_h) != (desktop_w > desktop_h) {
        (mode_h, mode_w)
    } else {
        (mode_w, mode_h)
    }
}

fn map_duplicate_error(err: windows::core::Error) -> CaptureError {
    if err.code() == windows::Win32::Graphics::Dxgi::DXGI_ERROR_ACCESS_LOST
        || err.code() == windows::Win32::Foundation::E_ACCESSDENIED
    {
        CaptureError::AccessLost
    } else {
        CaptureError::Windows(err)
    }
}

fn find_output(
    device_name: &str,
    preferred_luid: u64,
) -> Result<(IDXGIAdapter1, windows::Win32::Graphics::Dxgi::IDXGIOutput), CaptureError> {
    let factory = unsafe { CreateDXGIFactory1::<IDXGIFactory1>()? };
    let mut fallback = None;
    for adapter_index in 0..64u32 {
        let Ok(adapter) = (unsafe { factory.EnumAdapters1(adapter_index) }) else {
            break;
        };
        let adapter_luid = unsafe { adapter.GetDesc1() }.ok().map(|d| {
            crate::monitors::luid_to_u64(d.AdapterLuid)
        });
        for output_index in 0..16u32 {
            let Ok(output) = (unsafe { adapter.EnumOutputs(output_index) }) else {
                break;
            };
            let Ok(desc) = (unsafe { output.GetDesc() }) else {
                continue;
            };
            let name = wide_to_string(&desc.DeviceName);
            if name.eq_ignore_ascii_case(device_name) {
                if preferred_luid != 0 && adapter_luid == Some(preferred_luid) {
                    return Ok((adapter, output));
                }
                if fallback.is_none() {
                    fallback = Some((adapter.clone(), output));
                }
            }
        }
    }
    fallback.ok_or_else(|| {
        CaptureError::Unavailable(format!(
            "DXGI output {device_name} not found on any adapter"
        ))
    })
}

fn query_pointer_shape(
    duplication: &IDXGIOutputDuplication,
    buffer_size: u32,
) -> Option<CursorShape> {
    let mut shape_info = DXGI_OUTDUPL_POINTER_SHAPE_INFO::default();
    let mut buf = vec![0u8; buffer_size as usize];
    let mut required = buffer_size;
    let first = unsafe {
        duplication.GetFramePointerShape(
            buf.len() as u32,
            buf.as_mut_ptr() as *mut c_void,
            &mut required,
            &mut shape_info,
        )
    };
    if let Err(err) = first {
        if err.code() != DXGI_ERROR_MORE_DATA || required == 0 {
            return None;
        }
        buf.resize(required as usize, 0);
        let mut retry_required = required;
        unsafe {
            duplication
                .GetFramePointerShape(
                    buf.len() as u32,
                    buf.as_mut_ptr() as *mut c_void,
                    &mut retry_required,
                    &mut shape_info,
                )
                .ok()?;
        }
        required = retry_required;
    }
    if (required as usize) < buf.len() {
        buf.truncate(required as usize);
    }
    CursorShape::new(
        shape_info.Type,
        shape_info.Width,
        shape_info.Height,
        shape_info.Pitch,
        shape_info.HotSpot.x,
        shape_info.HotSpot.y,
        buf,
    )
    .ok()
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;

    #[test]
    fn oriented_size_matches_upright_desktop_rectangle() {
        // Panel mode (landscape) rotated 90 degrees onto a portrait desktop.
        assert_eq!(
            oriented_duplication_size(1920, 1080, DXGI_MODE_ROTATION_ROTATE90, 1080, 1920),
            (1080, 1920)
        );
        // Driver already reports the upright desktop mode: do not swap twice.
        assert_eq!(
            oriented_duplication_size(1080, 1920, DXGI_MODE_ROTATION_ROTATE90, 1080, 1920),
            (1080, 1920)
        );
        // No rotation or square panel: keep mode dimensions.
        assert_eq!(
            oriented_duplication_size(1920, 1080, DXGI_MODE_ROTATION_IDENTITY, 1920, 1080),
            (1920, 1080)
        );
        assert_eq!(
            oriented_duplication_size(1080, 1080, DXGI_MODE_ROTATION_ROTATE270, 1080, 1080),
            (1080, 1080)
        );
    }
}

impl From<HostError> for CaptureError {
    fn from(value: HostError) -> Self {
        match value {
            HostError::Windows(e) => Self::Windows(e),
            other => Self::Unavailable(other.to_string()),
        }
    }
}
