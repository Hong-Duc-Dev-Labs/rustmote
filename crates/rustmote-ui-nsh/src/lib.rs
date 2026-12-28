//! Rustmote Phase 0 NSH validation spike:
//! - Gate A: 1080p60 zero-copy D3D11 -> nsh-gpu (D3D12 wgpu) -> Direct2D presentation
//! - Gate B: Parallel Windows EVKey (VK_BACK + WM_CHAR), IMM32 IME, and raw shortcuts

pub mod gpu_spike;
#[cfg(windows)]
pub mod win_ime_bridge;

use std::sync::{Arc, OnceLock};

use nsh_base::theme;
use nsh_core::element::desktop::window as app_window;
use nsh_core::prelude::*;
use nsh_gpu::GpuViewExt;

static SPIKE_SHARED: OnceLock<Arc<gpu_spike::SpikeShared>> = OnceLock::new();

pub fn spike_shared() -> Arc<gpu_spike::SpikeShared> {
    SPIKE_SHARED
        .get_or_init(|| Arc::new(gpu_spike::SpikeShared::new()))
        .clone()
}

#[native_module("rustmote-spike/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
}

#[component]
pub fn App() -> impl IntoElement {
    let shared = spike_shared();
    let content = move || {
        let shared = shared.clone();
        view()
            .flex_1()
            .bg(move || theme().background)
            .child(
                gpu_view()
                    .flex_1()
                    .focusable(true)
                    .renderer(move || gpu_spike::RemoteViewportRenderer::new(shared.clone())),
            )
    };
    app_window().id("main").content(content)
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmote_core::{
        DecodedFrame, FrameMeta, FrameRotation, MonitorId, NativeFrameHandle, VideoSink,
    };

    #[test]
    fn nsh_video_sink_validates_shared_handle() {
        let shared = Arc::new(gpu_spike::SpikeShared::new());
        let mut sink = gpu_spike::NshVideoSink::new(shared.clone());
        let meta = FrameMeta {
            monitor_id: MonitorId(0),
            stream_gen: 1,
            capture_ts_us: 100,
            width: 1920,
            height: 1080,
            rotation: FrameRotation::Deg0,
        };

        assert!(
            sink.submit_frame(DecodedFrame {
                meta,
                handle: NativeFrameHandle::D3d11SharedHandle(0),
            })
            .is_err()
        );
        assert!(
            sink.submit_frame(DecodedFrame {
                meta,
                handle: NativeFrameHandle::D3d11SharedHandle(0x1234),
            })
            .is_ok()
        );
        assert_eq!(
            shared
                .shared_nt_handle
                .load(std::sync::atomic::Ordering::Acquire),
            0x1234
        );
    }
}
