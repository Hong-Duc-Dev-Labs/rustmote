//! DXGI Desktop Duplication capture on the exact adapter that owns the monitor.

use std::ffi::c_void;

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
    DXGI_OUTDUPL_POINTER_SHAPE_INFO, IDXGIAdapter1, IDXGIFactory1, IDXGIOutput1,
    IDXGIOutputDuplication, IDXGIResource,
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
    pointer: DxgiPointerState,
    width: u32,
    height: u32,
    acquired: bool,
}

/// Converts DXGI's output-relative cursor bitmap position into virtual-desktop
/// hotspot coordinates, preserving state on shape-only updates.
#[derive(Debug, Clone)]
struct DxgiPointerState {
    desktop_left: i32,
    desktop_top: i32,
    hotspot: (i32, i32),
    last_position: Option<(i32, i32)>,
    last_visible: bool,
}

impl DxgiPointerState {
    fn new(binding: &MonitorBinding) -> Self {
        Self {
            desktop_left: binding.monitor.bounds_px.x,
            desktop_top: binding.monitor.bounds_px.y,
            hotspot: (0, 0),
            last_position: None,
            last_visible: false,
        }
    }

    fn apply(
        &mut self,
        last_mouse_update_time: i64,
        raw_position: (i32, i32),
        raw_visible: bool,
        shape: Option<CursorShape>,
    ) -> Option<PointerUpdate> {
        if let Some(shape) = &shape {
            self.hotspot = (shape.hotspot_x, shape.hotspot_y);
        }
        // DXGI zeroes PointerPosition when no mouse update occurred in this
        // frame (e.g. pointer-shape-only frames). Only trust it with a timestamp.
        if last_mouse_update_time != 0 {
            self.last_position = Some((
                self.desktop_left.saturating_add(raw_position.0).saturating_add(self.hotspot.0),
                self.desktop_top.saturating_add(raw_position.1).saturating_add(self.hotspot.1),
            ));
            self.last_visible = raw_visible;
        }
        if shape.is_none() && last_mouse_update_time == 0 {
            return None;
        }
        let (position_x, position_y) = self.last_position?;
        Some(PointerUpdate {
            position_x,
            position_y,
            visible: self.last_visible,
            shape,
        })
    }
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
            pointer: DxgiPointerState::new(binding),
            width,
            height,
            acquired: false,
        })
    }

    fn extract_pointer(&mut self, frame_info: &DXGI_OUTDUPL_FRAME_INFO) -> Option<PointerUpdate> {
        if frame_info.LastMouseUpdateTime == 0 && frame_info.PointerShapeBufferSize == 0 {
            return None;
        }
        let shape = if frame_info.PointerShapeBufferSize > 0 {
            query_pointer_shape(&self.duplication, frame_info.PointerShapeBufferSize)
        } else {
            None
        };
        self.pointer.apply(
            frame_info.LastMouseUpdateTime,
            (
                frame_info.PointerPosition.Position.x,
                frame_info.PointerPosition.Position.y,
            ),
            frame_info.PointerPosition.Visible.as_bool(),
            shape,
        )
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
        let pointer = self.extract_pointer(&frame_info);
        let capture_ts_us = monotonic_us();
        Ok(Some(CapturedFrame {
            texture,
            width: tex_w,
            height: tex_h,
            new_desktop,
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
        dxgi_cursor_height(shape_info.Type, shape_info.Height),
        shape_info.Pitch,
        shape_info.HotSpot.x,
        shape_info.HotSpot.y,
        buf,
    )
    .ok()
}

/// `DXGI_OUTDUPL_POINTER_SHAPE_INFO::Height` for `MONOCHROME` cursors is twice
/// the actual cursor height (AND mask rows followed by XOR mask rows);
/// normalize to the real height before constructing a wire `CursorShape`.
pub(crate) fn dxgi_cursor_height(shape_type: u32, raw_height: u32) -> u32 {
    if shape_type == 1 {
        raw_height / 2
    } else {
        raw_height
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Graphics::Dxgi::Common::DXGI_MODE_ROTATION_IDENTITY;

    #[test]
    fn monochrome_dxgi_height_is_halved_for_actual_cursor() {
        assert_eq!(dxgi_cursor_height(1, 32), 16);
        assert_eq!(dxgi_cursor_height(1, 64), 32);
        assert_eq!(dxgi_cursor_height(2, 32), 32);
        assert_eq!(dxgi_cursor_height(4, 48), 48);
        // Real monochrome shape: 32x16 cursor -> DXGI reports height 32,
        // bitmap carries two 1bpp masks (2 * 4 * 16 = 128 bytes).
        let shape = CursorShape::new(1, 32, dxgi_cursor_height(1, 32), 4, 0, 0, vec![0u8; 128])
            .expect("normalized mono cursor");
        assert_eq!(shape.height, 16);
    }

    fn pointer_binding(x: i32, y: i32, width: u32, height: u32) -> MonitorBinding {
        MonitorBinding {
            monitor: rustmote_core::MonitorInfo {
                id: rustmote_core::MonitorId(0),
                name: "test".into(),
                bounds_px: rustmote_core::RectPx {
                    x,
                    y,
                    width,
                    height,
                },
                dpi_scale: 1.0,
                refresh_mhz: 60_000,
                is_primary: false,
                is_virtual: false,
            },
            device_name: r"\\.\DISPLAY2".into(),
            hmonitor: 0,
            adapter_luid: 0,
            target_id: 0,
        }
    }

    fn cursor(hotspot_x: i32, hotspot_y: i32) -> CursorShape {
        CursorShape::new(2, 2, 2, 8, hotspot_x, hotspot_y, vec![0u8; 16]).unwrap()
    }

    #[test]
    fn pointer_converts_output_relative_position_and_hotspot_for_secondary_monitor() {
        let mut state = DxgiPointerState::new(&pointer_binding(1920, 0, 1920, 1080));
        // Output-relative top-left (100, 50) plus hotspot (3, 4) -> desktop hotspot (2023, 54).
        let update = state
            .apply(1234, (100, 50), true, Some(cursor(3, 4)))
            .expect("pointer update");
        assert_eq!(update.position_x, 2023);
        assert_eq!(update.position_y, 54);
        assert!(update.visible);
        assert!(update.shape.is_some());

        // Negative-coordinate secondary monitor: (-1920, 0).
        let mut left = DxgiPointerState::new(&pointer_binding(-1920, 0, 1920, 1080));
        let update = left
            .apply(10, (1920 - 10, 20), true, Some(cursor(2, 2)))
            .expect("left monitor pointer");
        assert_eq!(update.position_x, -1920 + (1920 - 10) + 2);
        assert_eq!(update.position_y, 22);
    }

    #[test]
    fn shape_only_pointer_update_preserves_last_position_and_visibility() {
        let mut state = DxgiPointerState::new(&pointer_binding(0, 0, 1920, 1080));
        // First update establishes position/visibility and hotspot.
        let first = state
            .apply(100, (400, 300), true, Some(cursor(1, 1)))
            .expect("initial pointer");
        assert_eq!((first.position_x, first.position_y), (401, 301));

        // Shape-only update: LastMouseUpdateTime == 0, Position is zeroed/invalid.
        // It must not jump to (0, 0) or hide the cursor; the new hotspot applies
        // only to future position updates.
        let shape_only = state
            .apply(0, (0, 0), false, Some(cursor(5, 6)))
            .expect("shape-only pointer");
        assert_eq!((shape_only.position_x, shape_only.position_y), (401, 301));
        assert!(shape_only.visible);
        assert!(shape_only.shape.is_some());

        // Next real movement uses the updated hotspot.
        let moved = state
            .apply(200, (410, 310), true, None)
            .expect("moved pointer");
        assert_eq!((moved.position_x, moved.position_y), (415, 316));
        assert!(moved.shape.is_none());
    }

    #[test]
    fn shape_only_update_without_known_position_is_skipped() {
        let mut state = DxgiPointerState::new(&pointer_binding(0, 0, 1920, 1080));
        assert!(state.apply(0, (0, 0), false, Some(cursor(1, 1))).is_none());
        // No activity at all.
        assert!(state.apply(0, (0, 0), false, None).is_none());
    }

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
