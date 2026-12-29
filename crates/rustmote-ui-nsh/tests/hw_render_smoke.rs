#![cfg(windows)]
//! Local Windows hardware decode + zero-copy `nsh-gpu` render smoke test.
//!
//! Encodes a real H.264 stream with OpenH264, decodes it through Media
//! Foundation's hardware H.264 MFT into D3D11 shared textures, imports those
//! textures into `nsh-gpu`'s D3D12 device (`OpenSharedHandle`), and renders
//! frames (plus a cursor shape overlay) through a headless `nsh` `AppView`.
//!
//! Run with:
//! `cargo test -p rustmote-ui-nsh --test hw_render_smoke -- --ignored --nocapture`

use std::sync::Arc;
use std::time::{Duration, Instant};

use nsh_platform_windows::{App, AppOptions, AppView, Root};
use rustmote_core::{DecodedFrame, FrameMeta, FrameRotation, MonitorId, NativeFrameHandle};
use rustmote_media::{DecodeConfig, DecoderKind, WinH264Decoder};
use rustmote_ui_nsh::viewport::ViewportShared;
use rustmote_win_host::encode::sw_fallback::bgra_to_i420_scaled;
use rustmote_win_host::{CursorShape, EncoderSettings, SwH264Encoder};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
};

const WIDTH: u32 = 320;
const HEIGHT: u32 = 180;
const FRAMES: u32 = 24;

fn encode_bgra_stream() -> Vec<Vec<u8>> {
    let mut encoder = SwH264Encoder::new(EncoderSettings::new(WIDTH, HEIGHT, 60, 1500))
        .expect("OpenH264 software encoder");
    let mut access_units = Vec::new();
    let mut bgra = vec![0u8; (WIDTH * HEIGHT * 4) as usize];
    for index in 0..FRAMES {
        for y in 0..HEIGHT {
            for x in 0..WIDTH {
                let offset = ((y * WIDTH + x) * 4) as usize;
                let phase = (index * 8) % 255;
                bgra[offset] = ((x + phase) % 255) as u8; // B
                bgra[offset + 1] = ((y + index * 4) % 255) as u8; // G
                bgra[offset + 2] = (255 - ((x + y + phase) % 255)) as u8; // R
                bgra[offset + 3] = 255;
            }
        }
        let i420 = bgra_to_i420_scaled(&bgra, (WIDTH * 4) as usize, WIDTH, HEIGHT, WIDTH, HEIGHT);
        let unit = encoder.encode_i420(&i420).expect("encode I420");
        access_units.push(unit.data);
    }
    access_units
}

#[test]
#[ignore = "requires a DX11/DXVA hardware MFT and a desktop GPU for nsh-gpu D3D12"]
fn hw_decode_to_nsh_gpu_zero_copy_render_smoke() {
    let access_units = encode_bgra_stream();

    let mut decoder = WinH264Decoder::new(DecodeConfig::default()).expect("create decoder");
    println!(
        "decoder: {} ({:?}), fallback_reason={:?}",
        decoder.decoder_name(),
        decoder.kind(),
        decoder.stats().fallback_reason
    );
    assert_eq!(
        decoder.kind(),
        DecoderKind::MediaFoundationHw,
        "hardware MFT unavailable: {:?}",
        decoder.stats().fallback_reason
    );

    let shared = Arc::new(ViewportShared::new());
    rustmote_ui_nsh::set_smoke_viewport(shared.clone());

    // Real headless nsh AppView with the real nsh-gpu D3D12 renderer.
    let view = AppView::new(
        None,
        AppOptions {
            title: "Rustmote Render Smoke".to_owned(),
            app_id: "dev.rustmote.smoke".to_owned(),
            size: (640, 360),
            headless: true,
            background: true,
            ..Default::default()
        },
    )
    .expect("AppView");
    view.load(App::Rust(Root::of::<rustmote_ui_nsh::SmokeViewportRoot>()));
    view.show();

    let pump = || {
        let mut msg = MSG::default();
        // SAFETY: drains the calling thread's message queue.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    };

    // Decode every access unit through the hardware MFT and submit each
    // zero-copy D3D11 shared texture to the viewport.
    let mut frames: Vec<DecodedFrame> = Vec::new();
    for (index, unit) in access_units.iter().enumerate() {
        let meta = FrameMeta {
            monitor_id: MonitorId(1),
            stream_gen: 1,
            capture_ts_us: (index as u64) * 16_667,
            width: 0,
            height: 0,
            rotation: FrameRotation::Deg0,
        };
        let decoded = decoder.decode(unit, meta).expect("hardware decode");
        for frame in decoded {
            match &frame.handle {
                NativeFrameHandle::D3d11SharedHandle(handle) => assert_ne!(handle.raw(), 0),
                other => panic!("hardware decoder emitted {other:?}"),
            }
            shared.submit_decoded(frame.clone()).expect("submit frame");
            frames.push(frame);
        }
        pump();
    }
    assert!(!frames.is_empty(), "decoder produced no frames");
    println!(
        "decoded {} frames via {} (max {} us)",
        frames.len(),
        decoder.decoder_name(),
        decoder.stats().max_decode_us
    );

    // Wait for the nsh-gpu render thread to import the shared texture and
    // present frames while feeding it like a 60 fps stream.
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut feed = 0usize;
    while Instant::now() < deadline {
        if let Some(frame) = frames.get(feed % frames.len()) {
            shared.submit_decoded(frame.clone()).expect("feed frame");
        }
        feed += 1;
        pump();
        let metrics = shared.metrics();
        if metrics.frames_rendered >= 5 && metrics.zero_copy_imported {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let metrics = shared.metrics();
    println!("viewport metrics after first frames: {metrics:?}");
    assert!(
        metrics.zero_copy_imported,
        "nsh-gpu did not import the D3D11 shared texture: {:?}",
        metrics.last_import_error
    );
    assert!(
        metrics.frames_rendered >= 5,
        "nsh-gpu rendered {} frames",
        metrics.frames_rendered
    );

    // Cursor overlay: push a 16x16 color cursor shape + position, re-submit
    // frames, and verify rendering continues and the GPU completes callbacks.
    let mut bitmap = vec![0u8; 16 * 16 * 4];
    for y in 0..16usize {
        for x in 0..16usize {
            let offset = (y * 16 + x) * 4;
            bitmap[offset] = 0xFF; // B
            bitmap[offset + 1] = 0x80; // G
            bitmap[offset + 2] = 0x20; // R
            bitmap[offset + 3] = 0xFF;
        }
    }
    let shape = CursorShape::new(2, 16, 16, 64, 0, 0, bitmap).expect("cursor shape");
    shared.set_cursor_shape(shape);
    shared.set_cursor_position(0.5, 0.5);
    let before = shared.metrics().frames_rendered;
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut feed = 0usize;
    while Instant::now() < deadline {
        if let Some(frame) = frames.get(feed % frames.len()) {
            shared.submit_decoded(frame.clone()).expect("resubmit");
        }
        feed += 1;
        pump();
        if shared.metrics().frames_rendered >= before + 3 {
            break;
        }
        std::thread::sleep(Duration::from_millis(8));
    }
    let final_metrics = shared.metrics();
    println!("viewport metrics after cursor overlay: {final_metrics:?}");
    assert!(
        final_metrics.frames_rendered >= before + 2,
        "renderer stalled with cursor overlay"
    );
    assert!(
        final_metrics.gpu_done_callbacks >= 1,
        "GPU completion callbacks did not fire"
    );
    println!(
        "HW decode/render smoke OK: {} frames rendered, last render {} us, max {} us",
        final_metrics.frames_rendered, final_metrics.last_render_us, final_metrics.max_render_us
    );

    view.stop();
}
