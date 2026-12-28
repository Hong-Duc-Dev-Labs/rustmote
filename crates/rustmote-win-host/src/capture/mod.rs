//! Per-monitor capture sources: DXGI Desktop Duplication (primary) and
//! Windows.Graphics.Capture (WGC fallback).

pub mod dxgi;
pub mod wgc;

use thiserror::Error;
use windows::Win32::Graphics::Direct3D11::{ID3D11Device, ID3D11DeviceContext, ID3D11Texture2D};

use crate::cursor::CursorShape;

/// Which capture backend produced a frame.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CaptureBackendKind {
    Dxgi,
    Wgc,
}

impl std::fmt::Display for CaptureBackendKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Dxgi => f.write_str("DXGI"),
            Self::Wgc => f.write_str("WGC"),
        }
    }
}

#[derive(Debug, Error)]
pub enum CaptureError {
    #[error("no desktop frame before timeout")]
    Timeout,
    #[error("desktop duplication access lost (UAC / secure desktop / mode change)")]
    AccessLost,
    #[error("display mode changed to {width}x{height}")]
    ModeChanged { width: u32, height: u32 },
    #[error("capture unavailable: {0}")]
    Unavailable(String),
    #[error("win32 error: {0}")]
    Windows(#[from] windows::core::Error),
}

/// Pointer state extracted from the compositor for one acquired frame.
#[derive(Debug, Clone)]
pub struct PointerUpdate {
    /// Virtual-desktop physical pixel position of the pointer hotspot.
    pub position_x: i32,
    pub position_y: i32,
    pub visible: bool,
    /// Present only when the frame carries a pointer shape update (DXGI).
    pub shape: Option<CursorShape>,
}

/// One acquired desktop frame. The texture stays valid until `release()`.
pub struct CapturedFrame {
    pub texture: ID3D11Texture2D,
    pub width: u32,
    pub height: u32,
    /// True when desktop pixels changed; false for pointer-only updates.
    pub new_desktop: bool,
    pub dirty_rects: u32,
    pub moved_rects: u32,
    pub capture_ts_us: u64,
    pub pointer: Option<PointerUpdate>,
}

/// Per-monitor frame source. Not `Send`: created and owned inside the
/// monitor's pipeline thread.
pub trait FrameSource {
    fn backend(&self) -> CaptureBackendKind;
    fn device(&self) -> &ID3D11Device;
    fn context(&self) -> &ID3D11DeviceContext;
    fn adapter_luid(&self) -> u64;
    /// Current source dimensions in pixels (updated when the mode changes).
    fn dimensions(&self) -> (u32, u32);
    /// Acquire the next frame. `Ok(None)` means the timeout elapsed with no
    /// desktop or pointer update. Access-lost/mode-change are reported as errors.
    fn acquire(&mut self, timeout_ms: u32) -> Result<Option<CapturedFrame>, CaptureError>;
    /// Release the currently acquired duplication frame (DXGI) or close the
    /// current WGC frame.
    fn release(&mut self) -> Result<(), CaptureError>;
}

impl From<CaptureError> for crate::HostError {
    fn from(value: CaptureError) -> Self {
        Self::Capture(value.to_string())
    }
}
