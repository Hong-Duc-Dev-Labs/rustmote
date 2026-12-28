//! Runs the Rustmote NSH Phase 0 spike interactively or in automated `--spike` mode.

#![cfg_attr(all(target_os = "windows", not(debug_assertions)), windows_subsystem = "windows")]

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    env_logger::init();
    if std::env::args().any(|a| a == "--spike") {
        return run_windows_spike();
    }

    let _ = nsh_platform_windows::run_app(
        nsh_platform_windows::AppSource::Rust(nsh_platform_windows::Root::of::<
            rustmote_ui_nsh::App,
        >()),
        nsh_platform_windows::AppOptions {
            title: "Rustmote Phase 0 Spike".to_owned(),
            app_id: "dev.rustmote.spike".to_owned(),
            size: (1280, 720),
            fps: true,
            ..Default::default()
        },
    );
    std::process::ExitCode::SUCCESS
}

#[cfg(target_os = "windows")]
fn process_cpu_us() -> u64 {
    use windows::Win32::Foundation::FILETIME;
    use windows::Win32::System::Threading::{GetCurrentProcess, GetProcessTimes};

    let mut creation = FILETIME::default();
    let mut exit = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    // SAFETY: valid process handle and output pointers.
    let ok = unsafe {
        GetProcessTimes(
            GetCurrentProcess(),
            &mut creation,
            &mut exit,
            &mut kernel,
            &mut user,
        )
    };
    if ok.is_err() {
        return 0;
    }
    let to_u64 = |ft: FILETIME| ((ft.dwHighDateTime as u64) << 32) | (ft.dwLowDateTime as u64);
    // FILETIME is in 100-nanosecond intervals -> divide by 10 for microseconds.
    (to_u64(kernel) + to_u64(user)) / 10
}

#[cfg(target_os = "windows")]
fn percentile(sorted: &[u64], pct: f64) -> f64 {
    if sorted.is_empty() {
        return 0.0;
    }
    let idx = (((sorted.len() - 1) as f64) * pct).round() as usize;
    sorted[idx.min(sorted.len() - 1)] as f64 / 1000.0
}

#[cfg(target_os = "windows")]
fn run_windows_spike() -> std::process::ExitCode {
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};

    use nsh_platform_windows::{App, AppOptions, AppView, Root};
    use rustmote_core::{
        DecodedFrame, FrameMeta, FrameRotation, MonitorId, NativeFrameHandle, VideoSink,
    };
    use rustmote_ui_nsh::gpu_spike::{D3d11SharedProducer, FRAME_HEIGHT, FRAME_WIDTH, NshVideoSink};
    use rustmote_ui_nsh::win_ime_bridge::run_gate_b_probe;
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, TranslateMessage,
    };

    let shared = rustmote_ui_nsh::spike_shared();

    // 1. Create D3D11 1080p shared texture producer on DXGI adapter 0.
    let producer = match D3d11SharedProducer::new(FRAME_WIDTH, FRAME_HEIGHT) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("GATE_A_ERROR: D3D11SharedProducer failed: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    {
        let mut m = shared.metrics.lock().expect("lock");
        m.d3d11_adapter = producer.adapter_name.clone();
        m.d3d11_luid = producer.adapter_luid;
    }
    let mut sink = NshVideoSink::new(shared.clone());

    // 2. Create real headless nsh AppView (renders via real D3D11/D2D + D3D12 nsh-gpu).
    let options = AppOptions {
        title: "Rustmote Phase 0 Spike".to_owned(),
        app_id: "dev.rustmote.spike".to_owned(),
        size: (1920, 1080),
        headless: true,
        background: true,
        ..Default::default()
    };
    let view = match AppView::new(None, options) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("APPVIEW_ERROR: {e}");
            return std::process::ExitCode::FAILURE;
        }
    };
    view.load(App::Rust(Root::of::<rustmote_ui_nsh::App>()));
    view.show();

    let pump_messages = || {
        let mut msg = MSG::default();
        // SAFETY: draining thread message queue for the active AppView.
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
    };

    // Wait up to 8s for nsh-gpu render thread to initialize D3D12 device and prepare renderer.
    let wait_start = Instant::now();
    while !shared.prepared.load(Ordering::Acquire) && wait_start.elapsed() < Duration::from_secs(8)
    {
        pump_messages();
        std::thread::sleep(Duration::from_millis(5));
    }

    if !shared.prepared.load(Ordering::Acquire) {
        eprintln!("GATE_A_ERROR: nsh-gpu RemoteViewportRenderer did not prepare within 8s");
        view.stop();
        return std::process::ExitCode::FAILURE;
    }

    // 3. Drive 180 frames at 60 Hz (3.0 seconds) via zero-copy D3D11 -> nsh-gpu (D3D12).
    let target_frames = 180u64;
    let frame_period = Duration::from_nanos(16_666_667);
    let cpu_before = process_cpu_us();
    let bench_start = Instant::now();

    for i in 0..target_frames {
        let deadline = bench_start + frame_period * (i as u32 + 1);
        producer.produce_frame(i);
        let _ = sink.submit_frame(DecodedFrame {
            meta: FrameMeta {
                monitor_id: MonitorId(0),
                stream_gen: 1,
                capture_ts_us: bench_start.elapsed().as_micros() as u64,
                width: FRAME_WIDTH,
                height: FRAME_HEIGHT,
                rotation: FrameRotation::Deg0,
            },
            handle: NativeFrameHandle::D3d11SharedHandle(producer.shared_nt_handle_usize()),
        });
        while Instant::now() < deadline {
            pump_messages();
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    // Brief drain for final GPU completion callbacks.
    let drain_end = Instant::now() + Duration::from_millis(100);
    while Instant::now() < drain_end {
        pump_messages();
        std::thread::sleep(Duration::from_millis(2));
    }

    let wall_us = bench_start.elapsed().as_micros().max(1) as u64;
    let cpu_after = process_cpu_us();
    let cpu_delta_us = cpu_after.saturating_sub(cpu_before);
    let logical_cpus = std::thread::available_parallelism()
        .map(|n| n.get() as f64)
        .unwrap_or(1.0);
    let cpu_pct_single_core = (cpu_delta_us as f64 / wall_us as f64) * 100.0;
    let cpu_pct_total = cpu_pct_single_core / logical_cpus;

    // 4. Run Gate B live Win32 EVKey + IMM32 + raw shortcuts probe on AppView::hwnd().
    let gate_b = match run_gate_b_probe(view.hwnd()) {
        Ok(r) => r,
        Err(e) => {
            eprintln!("GATE_B_ERROR: {e}");
            view.stop();
            return std::process::ExitCode::FAILURE;
        }
    };

    view.stop();

    let metrics = shared.metrics.lock().expect("lock").clone();
    let gpu_done = shared.gpu_done_count.load(Ordering::Relaxed);
    let mut render_sorted = metrics.render_times_us.clone();
    render_sorted.sort_unstable();
    let mut interval_sorted = metrics.frame_intervals_us.clone();
    interval_sorted.sort_unstable();

    let p50_encode_ms = percentile(&render_sorted, 0.50);
    let p95_encode_ms = percentile(&render_sorted, 0.95);
    let p99_encode_ms = percentile(&render_sorted, 0.99);
    let p50_interval_ms = percentile(&interval_sorted, 0.50);
    let p99_interval_ms = percentile(&interval_sorted, 0.99);
    let achieved_fps = (metrics.frames_rendered as f64) / (wall_us as f64 / 1_000_000.0);

    println!("=== WINDOWS PHASE 0 SPIKE RESULTS ===");
    println!("[Gate A — nsh-gpu 1080p60 Zero-Copy]");
    println!("  D3D11 Adapter:       {} (LUID={:?})", metrics.d3d11_adapter, metrics.d3d11_luid);
    println!("  D3D12 nsh-gpu LUID:  {:?} (match={})", metrics.d3d12_luid, metrics.adapter_luid_match);
    println!("  Zero-copy imported:  {} (err={:?})", metrics.zero_copy_imported, metrics.zero_copy_error);
    println!("  Surface size:        {}x{}", metrics.last_surface_dims.0, metrics.last_surface_dims.1);
    println!("  Frames submitted:    {target_frames} | rendered: {} | on_gpu_done: {gpu_done}", metrics.frames_rendered);
    println!("  Effective FPS:       {achieved_fps:.1} fps over {:.2}s", wall_us as f64 / 1_000_000.0);
    println!("  Encode time (ms):    p50={p50_encode_ms:.3}  p95={p95_encode_ms:.3}  p99={p99_encode_ms:.3}");
    println!("  Frame interval (ms): p50={p50_interval_ms:.2}  p99={p99_interval_ms:.2}");
    println!("  Process CPU usage:   {cpu_pct_total:.2}% total ({cpu_pct_single_core:.2}% of 1 core across {logical_cpus:.0} threads)");

    println!("[Gate B — Windows EVKey + IMM32 + Raw Shortcuts]");
    println!("  Unmodified gpu_view: drops WM_CHAR/WM_IME_* (verified in nsh-platform-windows text_input.rs:2749,3334)");
    println!("  With SetWindowSubclass bridge on AppView::hwnd():");
    println!("    EVKey reconstructed: \"{}\" (exact_match={})", gate_b.evkey_reconstructed, gate_b.evkey_exact_match);
    println!("    IMM32 messages seen: {} (WM_IME_SETCONTEXT/START/COMPOSITION/END)", gate_b.imm32_messages_intercepted);
    println!("    Shortcuts captured:  {:?} (all_pass={})", gate_b.raw_shortcuts_captured, gate_b.all_shortcuts_captured);

    let gate_a_pass = metrics.zero_copy_imported
        && metrics.adapter_luid_match
        && metrics.frames_rendered >= 120
        && p99_encode_ms < 16.7
        && cpu_pct_total < 5.0;
    let gate_b_pass =
        gate_b.evkey_exact_match && gate_b.imm32_messages_intercepted == 4 && gate_b.all_shortcuts_captured;

    println!("=== VERDICT: Gate A={} | Gate B={} ===",
        if gate_a_pass { "PASS" } else { "FAIL" },
        if gate_b_pass { "PASS" } else { "FAIL" }
    );

    if gate_a_pass && gate_b_pass {
        std::process::ExitCode::SUCCESS
    } else {
        std::process::ExitCode::FAILURE
    }
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("Windows spike binary only runs on Windows.");
}
