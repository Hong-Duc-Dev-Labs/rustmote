#![cfg(windows)]
//! Ignored local hardware smoke test: captures the primary display for ~10 s
//! while a small animation window and moving cursor force real desktop frames,
//! then verifies zero-copy hardware H.264 output, latency, cursor datagrams,
//! forced IDR, selection/stream_gen bump, and lazy teardown.
//!
//! Run with:
//! `cargo test -p rustmote-win-host --test hw_smoke -- --ignored --nocapture`

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use bytes::Bytes;
use rustmote_core::MonitorProvider;
use rustmote_media::{nal_unit_type, split_annex_b};
use rustmote_proto::{DatagramFlags, DatagramHeader, DatagramKind};
use rustmote_win_host::{
    CaptureBackendKind, CaptureState, CursorShape, DatagramSink, EncoderKind, HostError,
    PipelineConfig, PipelineEvent, PipelineManager, PipelineStatsSnapshot, StreamSelection,
    WinMonitorProvider, contains_b_slice, h264_slice_types, parse_sps_dimensions, wire_monitor_id,
};
use windows::Win32::Foundation::{
    COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{
    BeginPaint, CreateSolidBrush, DeleteObject, EndPaint, FillRect, HGDIOBJ, PAINTSTRUCT,
    UpdateWindow,
};
use windows::Win32::Media::{timeBeginPeriod, timeEndPeriod};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::{
    CS_HREDRAW, CS_VREDRAW, CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW,
    GetClientRect, GetCursorPos, MSG, PM_REMOVE, PeekMessageW, RegisterClassExW, SetCursorPos,
    TranslateMessage, UnregisterClassW, WM_PAINT, WNDCLASSEXW, WS_EX_NOACTIVATE,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_POPUP, WS_VISIBLE,
};
use windows::core::{PCWSTR, w};

const ANIM_CLASS_NAME: PCWSTR = w!("RustmoteSmokeAnimation");
const BENCHMARK_SECONDS: u64 = 10;
static ANIM_COLOR: AtomicU32 = AtomicU32::new(0x102030);

#[derive(Clone)]
struct Recorded {
    header: DatagramHeader,
    payload: Bytes,
    received_at: Instant,
}

struct SinkState {
    packets: Mutex<Vec<Recorded>>,
    cv: Condvar,
    rejected: AtomicU64,
}

impl SinkState {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            packets: Mutex::new(Vec::new()),
            cv: Condvar::new(),
            rejected: AtomicU64::new(0),
        })
    }

    fn snapshot(&self) -> Vec<Recorded> {
        self.packets.lock().unwrap().clone()
    }

    fn wait_until<F>(&self, timeout: Duration, predicate: F) -> bool
    where
        F: Fn(&[Recorded]) -> bool,
    {
        let deadline = Instant::now() + timeout;
        let mut guard = self.packets.lock().unwrap();
        loop {
            if predicate(&guard) {
                return true;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            let (next, _) = self.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = next;
        }
    }
}

struct MemorySink {
    state: Arc<SinkState>,
    max_datagram_size: usize,
}

impl MemorySink {
    fn new(state: Arc<SinkState>) -> Self {
        Self {
            state,
            max_datagram_size: 1150,
        }
    }
}

impl DatagramSink for MemorySink {
    fn max_datagram_size(&self) -> Option<usize> {
        Some(self.max_datagram_size)
    }

    fn send_datagram(&self, header: &DatagramHeader, payload: &[u8]) -> Result<(), HostError> {
        let total = rustmote_proto::DATAGRAM_HEADER_LEN + payload.len();
        if total > self.max_datagram_size {
            self.state.rejected.fetch_add(1, Ordering::Relaxed);
            return Err(HostError::Capture(format!(
                "datagram {total} bytes exceeds MTU {}",
                self.max_datagram_size
            )));
        }
        self.state
            .packets
            .lock()
            .unwrap()
            .push(Recorded {
                header: *header,
                payload: Bytes::copy_from_slice(payload),
                received_at: Instant::now(),
            });
        self.state.cv.notify_all();
        Ok(())
    }
}

struct CompletedFrame {
    stream_gen: u8,
    monitor_id: u8,
    frame_id: u32,
    flags: DatagramFlags,
    data: Vec<u8>,
    received_at: Instant,
}

struct PartialFrame {
    flags: DatagramFlags,
    chunks: Vec<Option<Bytes>>,
    received: usize,
    received_at: Instant,
}

fn reassemble_cursor_shapes(packets: &[Recorded]) -> Vec<(u8, u8, u32, CursorShape)> {
    let mut partials: HashMap<(u8, u8, u32), (u16, Vec<Option<Bytes>>)> = HashMap::new();
    for packet in packets {
        if packet.header.kind != DatagramKind::CursorShape {
            continue;
        }
        let count = packet.header.chunk_count as usize;
        assert!(count > 0, "cursor shape chunk_count must be non-zero");
        assert!(
            (packet.header.chunk_idx as usize) < count,
            "cursor shape chunk_idx out of range"
        );
        assert!(
            rustmote_proto::DATAGRAM_HEADER_LEN + packet.payload.len() <= 1150,
            "cursor shape chunk exceeds MemorySink MTU"
        );
        let key = (
            packet.header.monitor_id,
            packet.header.stream_gen,
            packet.header.frame_id,
        );
        let entry = partials.entry(key).or_insert_with(|| {
            (
                packet.header.chunk_count,
                vec![None; count],
            )
        });
        assert_eq!(entry.0, packet.header.chunk_count);
        entry.1[packet.header.chunk_idx as usize] = Some(packet.payload.clone());
    }
    let mut completed = Vec::new();
    for ((monitor_id, stream_gen, frame_id), (_, chunks)) in partials {
        if chunks.iter().any(Option::is_none) {
            continue;
        }
        let mut payload = Vec::new();
        for chunk in chunks.into_iter().flatten() {
            payload.extend_from_slice(&chunk);
        }
        let shape = CursorShape::decode_payload(&payload).expect("decode reassembled cursor shape");
        assert_eq!(shape.hash, frame_id);
        completed.push((monitor_id, stream_gen, frame_id, shape));
    }
    completed
}

fn assemble_frames(packets: &[Recorded]) -> Vec<CompletedFrame> {
    let mut partials: HashMap<(u8, u8, u32), PartialFrame> = HashMap::new();
    let mut completed = Vec::new();
    for packet in packets {
        let header = packet.header;
        if header.kind != DatagramKind::VideoChunk {
            continue;
        }
        let count = header.chunk_count as usize;
        if count == 0 || header.chunk_idx as usize >= count {
            continue;
        }
        let key = (header.monitor_id, header.stream_gen, header.frame_id);
        let partial = partials.entry(key).or_insert_with(|| PartialFrame {
            flags: header.flags,
            chunks: vec![None; count],
            received: 0,
            received_at: packet.received_at,
        });
        let idx = header.chunk_idx as usize;
        if partial.chunks[idx].is_none() {
            partial.chunks[idx] = Some(packet.payload.clone());
            partial.received += 1;
        }
        if partial.received == partial.chunks.len() {
            let partial = partials.remove(&key).expect("partial present");
            let mut data = Vec::new();
            for chunk in partial.chunks.into_iter().flatten() {
                data.extend_from_slice(&chunk);
            }
            completed.push(CompletedFrame {
                stream_gen: header.stream_gen,
                monitor_id: header.monitor_id,
                frame_id: header.frame_id,
                flags: partial.flags,
                data,
                received_at: partial.received_at,
            });
        }
    }
    completed
}

fn wait_for_stats<F>(
    manager: &PipelineManager,
    monitor: rustmote_core::MonitorId,
    timeout: Duration,
    predicate: F,
) -> Option<PipelineStatsSnapshot>
where
    F: Fn(&PipelineStatsSnapshot) -> bool,
{
    let deadline = Instant::now() + timeout;
    loop {
        if let Some(stats) = manager.stats(monitor)
            && predicate(&stats)
        {
            return Some(stats);
        }
        if Instant::now() >= deadline {
            return manager.stats(monitor);
        }
        thread::sleep(Duration::from_millis(20));
    }
}

struct AnimationWindow {
    stop: Arc<AtomicBool>,
    paints: Arc<AtomicU64>,
    join: Option<JoinHandle<()>>,
}

impl AnimationWindow {
    fn spawn(x: i32, y: i32) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let paints = Arc::new(AtomicU64::new(0));
        let stop_thread = stop.clone();
        let paints_thread = paints.clone();
        let join = thread::Builder::new()
            .name("rustmote-smoke-anim".into())
            .spawn(move || run_animation_window(stop_thread, paints_thread, x, y))
            .expect("spawn animation window");
        Self {
            stop,
            paints,
            join: Some(join),
        }
    }

    fn paint_count(&self) -> u64 {
        self.paints.load(Ordering::Relaxed)
    }
}

impl Drop for AnimationWindow {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn run_animation_window(stop: Arc<AtomicBool>, paints: Arc<AtomicU64>, x: i32, y: i32) {
    unsafe {
        timeBeginPeriod(1);
    }
    let instance = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
    let class = WNDCLASSEXW {
        cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(anim_wndproc),
        hInstance: HINSTANCE(instance.0),
        lpszClassName: ANIM_CLASS_NAME,
        ..Default::default()
    };
    let _ = unsafe { RegisterClassExW(&class) };
    let hwnd = match unsafe {
        CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
            ANIM_CLASS_NAME,
            w!("Rustmote smoke capture animation"),
            WS_POPUP | WS_VISIBLE,
            x,
            y,
            640,
            360,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            None,
        )
    } {
        Ok(hwnd) => hwnd,
        Err(err) => {
            eprintln!("smoke animation window creation failed: {err}");
            unsafe {
                timeEndPeriod(1);
            }
            return;
        }
    };
    let mut msg = MSG::default();
    let mut color = 0x102030u32;
    let mut next_frame = Instant::now();
    while !stop.load(Ordering::Relaxed) {
        ANIM_COLOR.store(color, Ordering::Relaxed);
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = windows::Win32::Graphics::Gdi::InvalidateRect(Some(hwnd), None, false);
            let _ = UpdateWindow(hwnd);
        }
        paints.fetch_add(1, Ordering::Relaxed);
        color = color.wrapping_add(0x00131F37);
        next_frame += Duration::from_micros(16_667);
        let now = Instant::now();
        if next_frame > now {
            thread::sleep(next_frame - now);
        } else if now.saturating_duration_since(next_frame) > Duration::from_millis(50) {
            next_frame = now;
        }
    }
    unsafe {
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(ANIM_CLASS_NAME, Some(HINSTANCE(instance.0)));
        timeEndPeriod(1);
    }
}

unsafe extern "system" fn anim_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if msg == WM_PAINT {
        unsafe {
            let mut paint = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut paint);
            let mut rect = RECT::default();
            let _ = GetClientRect(hwnd, &mut rect);
            let brush = CreateSolidBrush(COLORREF(ANIM_COLOR.load(Ordering::Relaxed)));
            FillRect(hdc, &rect, brush);
            let _ = DeleteObject(HGDIOBJ(brush.0));
            let _ = EndPaint(hwnd, &paint);
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

struct CursorMover {
    stop: Arc<AtomicBool>,
    join: Option<JoinHandle<()>>,
    original: POINT,
}

impl CursorMover {
    fn spawn(bounds: rustmote_core::RectPx) -> Option<Self> {
        let mut original = POINT::default();
        if unsafe { GetCursorPos(&mut original) }.is_err() {
            return None;
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let center_x = bounds.x + bounds.width as i32 / 2;
        let center_y = bounds.y + bounds.height as i32 / 2;
        let join = thread::Builder::new()
            .name("rustmote-smoke-cursor".into())
            .spawn(move || {
                let mut toggle = false;
                while !stop_thread.load(Ordering::Relaxed) {
                    let dx = if toggle { -120 } else { 120 };
                    let dy = if toggle { 60 } else { -60 };
                    let _ = unsafe { SetCursorPos(center_x + dx, center_y + dy) };
                    toggle = !toggle;
                    thread::sleep(Duration::from_millis(30));
                }
            })
            .ok()?;
        Some(Self {
            stop,
            join: Some(join),
            original,
        })
    }
}

impl Drop for CursorMover {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
        let _ = unsafe { SetCursorPos(self.original.x, self.original.y) };
    }
}

#[test]
#[ignore = "requires an interactive Windows desktop and GPU; run with --ignored --nocapture"]
fn optimus_hardware_capture_encode_smoke() {
    unsafe {
        timeBeginPeriod(1);
    }
    let provider = Arc::new(WinMonitorProvider::new().expect("monitor provider"));
    let topology = provider.topology().expect("display topology");
    println!(
        "topology generation={} monitors={}",
        topology.generation,
        topology.monitors.len()
    );
    for monitor in &topology.monitors {
        println!(
            "  monitor {:?} '{}' bounds={}x{}@({},{}) dpi={} refresh_mhz={} primary={} virtual={}",
            monitor.id,
            monitor.name,
            monitor.bounds_px.width,
            monitor.bounds_px.height,
            monitor.bounds_px.x,
            monitor.bounds_px.y,
            monitor.dpi_scale,
            monitor.refresh_mhz,
            monitor.is_primary,
            monitor.is_virtual
        );
    }
    let primary = topology.primary().expect("primary monitor").clone();
    let monitor = primary.id;
    let binding = provider.binding(monitor).expect("monitor binding");
    println!(
        "primary binding device_name='{}' adapter_luid={:#x}",
        binding.device_name, binding.adapter_luid
    );

    let manager = PipelineManager::new(
        provider.clone(),
        PipelineConfig {
            default_bitrate_kbps: 8000,
            idle_refresh_interval_ms: 1000,
            allow_cross_adapter: true,
            allow_software_fallback: true,
            ..Default::default()
        },
    )
    .expect("pipeline manager");

    let sink_state = SinkState::new();
    let sink = Arc::new(MemorySink::new(sink_state.clone()));
    let events: Arc<Mutex<Vec<PipelineEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let events_sink = events.clone();
    manager.subscribe_events(Arc::new(move |event| {
        events_sink.lock().unwrap().push(event);
    }));
    let selection = StreamSelection::new(1920, 1080, 60);
    let (expected_w, expected_h) = selection.target_dims(
        primary.bounds_px.width.max(2),
        primary.bounds_px.height.max(2),
    );
    manager
        .subscribe("smoke-viewer".into(), monitor, selection, sink)
        .expect("subscribe");
    assert_eq!(manager.active_monitors(), vec![monitor]);

    let ready = sink_state.wait_until(Duration::from_secs(15), |packets| {
        packets
            .iter()
            .any(|p| p.header.kind == DatagramKind::VideoChunk && p.header.flags.is_idr())
    });
    if !ready {
        if let Some(stats) = manager.stats(monitor) {
            println!("pipeline did not emit an IDR; stats={stats:#?}");
        }
        panic!(
            "no IDR within 15s; state={:?}",
            manager.state(monitor)
        );
    }
    if let Some(stats) = manager.stats(monitor) {
        println!(
            "streaming: state={:?} backend={:?} encoder={:?} '{}' {}x{} stream_gen={}",
            stats.state,
            stats.backend,
            stats.encoder_kind,
            stats.encoder_name,
            stats.width,
            stats.height,
            stats.stream_gen
        );
    }

    let animation = AnimationWindow::spawn(primary.bounds_px.x + 80, primary.bounds_px.y + 80);
    let cursor_mover = CursorMover::spawn(primary.bounds_px);
    thread::sleep(Duration::from_millis(400));
    let benchmark_start = Instant::now();
    thread::sleep(Duration::from_secs(BENCHMARK_SECONDS));
    let benchmark_elapsed = benchmark_start.elapsed();
    let stats = manager.stats(monitor).expect("pipeline stats");
    println!(
        "after {:?}: frames_captured={} frames_encoded={} idr={} p={} skipped_static={} cursor_datagrams={}",
        benchmark_elapsed,
        stats.frames_captured,
        stats.frames_encoded,
        stats.idr_frames,
        stats.p_frames,
        stats.frames_skipped_static,
        stats.cursor_datagrams
    );
    println!(
        "capture_ms p50={:.3} p95={:.3} p99={:.3} (n={}); encode_ms p50={:.3} p95={:.3} p99={:.3} (n={})",
        stats.capture_ms.p50_ms,
        stats.capture_ms.p95_ms,
        stats.capture_ms.p99_ms,
        stats.capture_ms.samples,
        stats.encode_ms.p50_ms,
        stats.encode_ms.p95_ms,
        stats.encode_ms.p99_ms,
        stats.encode_ms.samples
    );
    if let Some(err) = &stats.last_error {
        println!("last_error: {err}");
    }

    let packets = sink_state.snapshot();
    let frames = assemble_frames(&packets);
    assert!(
        frames.iter().all(|f| f.monitor_id == wire_monitor_id(monitor)),
        "frame monitor_id mismatch"
    );
    let benchmark_frames: Vec<&CompletedFrame> = frames
        .iter()
        .filter(|f| f.received_at >= benchmark_start)
        .collect();
    let measured_fps = benchmark_frames.len() as f64 / benchmark_elapsed.as_secs_f64();
    println!(
        "animation window painted {} frames during benchmark ({:.1} fps target 60)",
        animation.paint_count(),
        animation.paint_count() as f64 / benchmark_elapsed.as_secs_f64()
    );
    println!(
        "reassembled {} frames total, {} during benchmark ({:.1} fps), bytes_packets={} video_packets={} fec_packets={}",
        frames.len(),
        benchmark_frames.len(),
        measured_fps,
        packets.len(),
        packets
            .iter()
            .filter(|p| p.header.kind == DatagramKind::VideoChunk)
            .count(),
        packets
            .iter()
            .filter(|p| p.header.kind == DatagramKind::VideoFec)
            .count()
    );

    // --- encoder/backend expectations on the Optimus dev machine ----------
    assert_eq!(stats.state, CaptureState::Active);
    assert_eq!(stats.backend, Some(CaptureBackendKind::Dxgi));
    assert_eq!(
        stats.encoder_kind,
        Some(EncoderKind::HardwareMft),
        "expected a hardware H.264 MFT; last_error={:?}",
        stats.last_error
    );
    assert_eq!(stats.width, expected_w);
    assert_eq!(stats.height, expected_h);
    assert_eq!(stats.width % 2, 0);
    assert_eq!(stats.height % 2, 0);
    assert!(benchmark_frames.len() >= 60, "only {} frames in 10 s", benchmark_frames.len());
    assert!(
        stats.idr_frames >= 2,
        "periodic GOP refresh did not emit a second IDR (idr_frames={})",
        stats.idr_frames
    );
    assert!(stats.encode_ms.samples > 0);
    assert!(
        stats.encode_ms.p95_ms < 8.0,
        "encode p95 {:.3} ms >= 8 ms",
        stats.encode_ms.p95_ms
    );
    let total_p95 = stats.capture_ms.p95_ms + stats.encode_ms.p95_ms;
    assert!(
        total_p95 <= 10.0,
        "capture+encode p95 {:.3} ms > 10 ms",
        total_p95
    );

    // --- Annex-B / SPS / PPS / IDR / no B-frames ---------------------------
    let idr_frames: Vec<&CompletedFrame> = frames.iter().filter(|f| f.flags.is_idr()).collect();
    assert!(!idr_frames.is_empty(), "no IDR frame reassembled");
    let first_idr = idr_frames[0];
    let nals = split_annex_b(&first_idr.data);
    let types: Vec<u8> = nals.iter().filter_map(|n| nal_unit_type(n)).collect();
    assert!(
        types.contains(&7) && types.contains(&8) && types.contains(&5),
        "first IDR missing SPS/PPS/IDR: {types:?}"
    );
    assert!(first_idr.flags.has_sps_pps());
    let sps_nal = nals
        .iter()
        .find(|nal| nal_unit_type(nal) == Some(7))
        .expect("first IDR missing SPS");
    let (sps_w, sps_h) = parse_sps_dimensions(sps_nal).expect("parse SPS dimensions");
    println!(
        "first IDR NAL types: {types:?} bytes={} SPS={}x{}",
        first_idr.data.len(),
        sps_w,
        sps_h
    );
    assert_eq!(
        (sps_w, sps_h),
        (expected_w, expected_h),
        "SPS coded dimensions must match encoded frame size"
    );
    assert_ne!(sps_w, sps_h, "expected a non-square landscape stream");

    let mut b_slice_frames = 0usize;
    let mut slice_type_histogram: HashMap<u8, usize> = HashMap::new();
    for frame in &frames {
        for slice_type in h264_slice_types(&frame.data) {
            *slice_type_histogram.entry(slice_type).or_default() += 1;
        }
        if contains_b_slice(&frame.data) {
            b_slice_frames += 1;
        }
    }
    println!("slice_type histogram: {slice_type_histogram:?}");
    assert_eq!(b_slice_frames, 0, "found B-frames in encoder output");

    // --- Cursor stream ------------------------------------------------------
    let cursor_pos_count = packets
        .iter()
        .filter(|p| p.header.kind == DatagramKind::CursorPos)
        .count();
    let cursor_shapes: Vec<&Recorded> = packets
        .iter()
        .filter(|p| p.header.kind == DatagramKind::CursorShape)
        .collect();
    println!(
        "cursor datagrams: pos={} shape={}",
        cursor_pos_count,
        cursor_shapes.len()
    );
    assert!(cursor_pos_count > 0, "no CursorPos datagrams emitted");
    assert!(!cursor_shapes.is_empty(), "no CursorShape datagrams emitted");
    let reassembled_shapes = reassemble_cursor_shapes(&packets);
    assert_eq!(
        reassembled_shapes.len(),
        {
            let mut keys: Vec<(u8, u8, u32)> = cursor_shapes
                .iter()
                .map(|p| (p.header.monitor_id, p.header.stream_gen, p.header.frame_id))
                .collect();
            keys.sort_unstable();
            keys.dedup();
            keys.len()
        },
        "every CursorShape chunk group must reassemble and decode"
    );
    let mut last_shape_by_stream: HashMap<(u8, u8), u32> = HashMap::new();
    for (monitor_id, stream_gen, frame_id, shape) in &reassembled_shapes {
        assert_eq!(shape.hash, *frame_id);
        let key = (*monitor_id, *stream_gen);
        if let Some(previous) = last_shape_by_stream.insert(key, shape.hash) {
            assert_ne!(
                previous, shape.hash,
                "duplicate CursorShape sent for unchanged hash"
            );
        }
    }
    assert_eq!(
        sink_state.rejected.load(Ordering::Relaxed),
        0,
        "pipeline emitted datagrams larger than the negotiated MTU"
    );

    // --- Forced IDR latency -------------------------------------------------
    let latest_frame_id = sink_state
        .snapshot()
        .iter()
        .filter(|p| p.header.kind == DatagramKind::VideoChunk)
        .map(|p| (p.header.stream_gen, p.header.frame_id))
        .max()
        .unwrap_or((1, 0));
    let current_gen = latest_frame_id.0;
    let trigger = Instant::now();
    assert!(manager.force_keyframe(monitor));
    let forced_received = {
        let deadline = Instant::now() + Duration::from_secs(1);
        let mut guard = sink_state.packets.lock().unwrap();
        loop {
            if let Some(packet) = guard.iter().find(|p| {
                p.received_at >= trigger
                    && p.header.kind == DatagramKind::VideoChunk
                    && p.header.stream_gen == current_gen
                    && p.header.frame_id > latest_frame_id.1
                    && p.header.flags.is_idr()
            }) {
                break Some(packet.received_at);
            }
            let now = Instant::now();
            if now >= deadline {
                break None;
            }
            let (next, _) = sink_state.cv.wait_timeout(guard, deadline - now).unwrap();
            guard = next;
        }
    };
    let forced_latency = forced_received.expect("no forced IDR received") - trigger;
    println!("forced IDR latency: {forced_latency:?}");
    assert!(
        forced_latency < Duration::from_millis(50),
        "forced IDR took {forced_latency:?}"
    );

    // --- Dynamic bitrate hint ----------------------------------------------
    assert!(manager.set_bitrate_kbps(monitor, 6000));
    thread::sleep(Duration::from_millis(250));

    // --- Selection change / stream_gen bump ---------------------------------
    let old_gen = manager.stats(monitor).expect("stats before resize").stream_gen;
    let new_selection = StreamSelection::new(1280, 720, 60);
    manager
        .set_selection(monitor, new_selection)
        .expect("set_selection");
    let resized_stats = wait_for_stats(&manager, monitor, Duration::from_secs(3), |s| {
        s.stream_gen != old_gen && s.width == 1280 && s.height == 720 && s.frames_encoded > 0
    })
    .expect("stats after resize");
    assert_ne!(resized_stats.stream_gen, old_gen);
    assert_eq!(resized_stats.width, 1280);
    assert_eq!(resized_stats.height, 720);
    assert_eq!(resized_stats.encoder_kind, Some(EncoderKind::HardwareMft));
    let new_gen = resized_stats.stream_gen;
    {
        let events = events.lock().unwrap();
        let restarted = events
            .iter()
            .rev()
            .find_map(|event| match event {
                PipelineEvent::Restarted {
                    stream_gen,
                    width,
                    height,
                    ..
                } if *stream_gen == new_gen => Some((*width, *height)),
                _ => None,
            })
            .expect("missing Restarted event for resized stream");
        assert_eq!(restarted, (1280, 720), "Restarted must report encoded dimensions");
    }
    let first_new_frame = {
        let deadline = Instant::now() + Duration::from_secs(2);
        loop {
            let packets = sink_state.snapshot();
            if let Some(frame) = assemble_frames(&packets)
                .into_iter()
                .find(|f| f.stream_gen == new_gen)
            {
                break Some(frame);
            }
            if Instant::now() >= deadline {
                break None;
            }
            thread::sleep(Duration::from_millis(20));
        }
    };
    let first_new_frame = first_new_frame.expect("no frame after stream_gen bump");
    assert!(
        first_new_frame.flags.is_idr(),
        "first frame after resize was not an IDR"
    );
    println!(
        "resize restart: stream_gen {} -> {}, first frame IDR={} frame_id={}",
        old_gen, new_gen, first_new_frame.flags.is_idr(), first_new_frame.frame_id
    );

    // --- Lazy refcount: second viewer reuses pipeline, last unsubscribe stops ---
    let second_state = SinkState::new();
    let second_sink = Arc::new(MemorySink::new(second_state.clone()));
    manager
        .subscribe(
            "smoke-viewer-2".into(),
            monitor,
            new_selection,
            second_sink,
        )
        .expect("second subscribe");
    let second_got_idr = second_state.wait_until(Duration::from_secs(2), |packets| {
        packets
            .iter()
            .any(|p| p.header.kind == DatagramKind::VideoChunk && p.header.flags.is_idr())
    });
    assert!(second_got_idr, "second viewer did not receive an IDR");
    assert_eq!(
        manager.stats(monitor).expect("stats with 2 viewers").stream_gen,
        new_gen
    );
    assert_eq!(manager.active_monitors(), vec![monitor]);
    assert!(manager.unsubscribe("smoke-viewer-2", monitor));
    assert_eq!(
        manager.active_monitors(),
        vec![monitor],
        "pipeline stopped while first viewer remained"
    );

    // --- Lazy teardown ------------------------------------------------------
    let teardown_start = Instant::now();
    assert!(manager.unsubscribe("smoke-viewer", monitor));
    let teardown = teardown_start.elapsed();
    println!("lazy teardown: {teardown:?}");
    assert!(
        teardown < Duration::from_millis(100),
        "pipeline teardown took {teardown:?}"
    );
    assert!(manager.active_monitors().is_empty());
    assert!(manager.stats(monitor).is_none());

    drop(cursor_mover);
    drop(animation);
    manager.shutdown();
    unsafe {
        timeEndPeriod(1);
    }
    println!("smoke test completed successfully");
}

#[test]
#[ignore = "requires an Optimus/multi-GPU Windows machine; run with --ignored --nocapture"]
fn optimus_cross_adapter_nvenc_smoke() {
    use rustmote_win_host::gpu::{GpuDevice, create_texture2d, list_adapters};
    use rustmote_win_host::{CrossAdapterBridge, EncoderSettings, MfH264Encoder, Nv12Converter};
    use std::collections::VecDeque;

    let adapters = list_adapters();
    println!(
        "adapters: {:?}",
        adapters
            .iter()
            .map(|a| (a.description.clone(), a.luid, a.is_software))
            .collect::<Vec<_>>()
    );
    let capture_gpu = GpuDevice::create_default().expect("capture device");
    let Some(other) = adapters
        .iter()
        .find(|a| !a.is_software && a.luid != capture_gpu.adapter_luid)
    else {
        println!("single-adapter machine; skipping cross-adapter test");
        return;
    };
    let encoder_gpu = match GpuDevice::create_for_adapter(&other.adapter) {
        Ok(gpu) => gpu,
        Err(err) => {
            println!("cannot create device on '{}': {err}; skipping", other.description);
            return;
        }
    };
    let settings = EncoderSettings::new(1280, 720, 60, 6000);
    let mut encoder = match MfH264Encoder::new(encoder_gpu.clone(), &settings) {
        Ok(encoder) => encoder,
        Err(err) => {
            println!(
                "no HW H.264 MFT on '{}': {err}; skipping",
                other.description
            );
            return;
        }
    };
    println!(
        "cross-adapter encoder '{}' on luid={:#x}; capture luid={:#x}",
        encoder.name(),
        other.luid,
        capture_gpu.adapter_luid
    );
    let converter = Nv12Converter::new(capture_gpu.clone(), 1280, 720, 1280, 720, 60, 3, true)
        .expect("shared NV12 converter");
    let handles = converter.shared_handles();
    let mut bridge = match CrossAdapterBridge::new(encoder_gpu.clone(), &handles, 1280, 720) {
        Ok(bridge) => bridge,
        Err(err) => {
            println!(
                "cross-adapter shared textures are unsupported on this machine/driver ({err}); skipping"
            );
            return;
        }
    };
    let source = create_texture2d(
        &capture_gpu.device,
        1280,
        720,
        windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM,
        0,
        0,
        windows::Win32::Graphics::Direct3D11::D3D11_USAGE_DEFAULT,
        0,
    )
    .expect("bgra source");
    let rect = RECT {
        left: 0,
        top: 0,
        right: 1280,
        bottom: 720,
    };
    let mut slots = [false; 3];
    let mut queue: VecDeque<usize> = VecDeque::new();
    let start = Instant::now();
    let mut submits = 0u64;
    let mut outputs = 0u64;
    let mut frame_id = 0u64;
    while start.elapsed() < Duration::from_secs(2) {
        if let Ok(units) = encoder.poll_events() {
            for _ in units {
                if let Some(slot) = queue.pop_front() {
                    slots[slot] = false;
                }
                outputs += 1;
            }
        }
        if encoder.can_input()
            && let Some(slot) = slots.iter().position(|used| !used)
        {
            converter.blit(&source, slot, rect, rect).expect("blit");
            let local = bridge.copy_to_local(slot).expect("bridge copy");
            frame_id += 1;
            if encoder
                .submit_texture(&local, (frame_id as i64) * 166_667)
                .expect("submit")
            {
                slots[slot] = true;
                queue.push_back(slot);
                submits += 1;
            }
        } else {
            thread::sleep(Duration::from_micros(200));
        }
    }
    println!(
        "cross-adapter: submits={submits} outputs={outputs} transfers={}",
        bridge.transfers()
    );
    assert!(submits > 30, "too few cross-adapter submits: {submits}");
    assert!(outputs > 30, "too few cross-adapter outputs: {outputs}");
}

#[test]
#[ignore = "requires an interactive Windows desktop; run with --ignored --nocapture"]
fn wgc_fallback_captures_frame() {
    use rustmote_win_host::capture::wgc::WgcCapture;
    use rustmote_win_host::FrameSource;

    let provider = WinMonitorProvider::new().expect("monitor provider");
    let topology = provider.topology().expect("display topology");
    let primary = topology.primary().expect("primary monitor");
    let binding = provider.binding(primary.id).expect("monitor binding");
    let mut capture = WgcCapture::new(&binding).expect("WGC capture init");
    assert_eq!(
        capture.adapter_luid(),
        binding.adapter_luid,
        "WGC must use the monitor binding's adapter"
    );
    let frame = capture
        .acquire(3000)
        .expect("WGC acquire")
        .expect("WGC frame within timeout");
    assert!(frame.width > 0 && frame.height > 0);
    println!(
        "WGC fallback frame: {}x{} backend={} pointer={}",
        frame.width,
        frame.height,
        capture.backend(),
        frame.pointer.is_some()
    );
    capture.release().expect("WGC release");
}
