//! Runs the Rustmote NSH Phase 0 spike interactively or in automated `--spike` mode.

#![cfg_attr(
    all(target_os = "windows", not(debug_assertions)),
    windows_subsystem = "windows"
)]

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    env_logger::init();
    if std::env::args().any(|a| a == "--spike") {
        return run_windows_spike();
    }
    run_gui(rustmote_ui_nsh::autostart::is_autostart_arg())
}

#[cfg(target_os = "windows")]
struct TrayCloseHook {
    controller: std::sync::Arc<rustmote_ui_nsh::app::DesktopController>,
    removed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

/// Main window `WM_CLOSE` subclass: while Host mode runs with "close to tray"
/// enabled the window hides to the notification area instead of quitting.
#[cfg(target_os = "windows")]
struct TrayCloseGuard {
    hwnd: windows::Win32::Foundation::HWND,
    hook: *mut TrayCloseHook,
    removed: std::sync::Arc<std::sync::atomic::AtomicBool>,
}

#[cfg(target_os = "windows")]
impl TrayCloseGuard {
    fn attach(
        hwnd: windows::Win32::Foundation::HWND,
        controller: std::sync::Arc<rustmote_ui_nsh::app::DesktopController>,
    ) -> Option<Self> {
        let removed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let hook = Box::into_raw(Box::new(TrayCloseHook {
            controller,
            removed: std::sync::Arc::clone(&removed),
        }));
        // SAFETY: `hook` is reclaimed exactly once in WM_NCDESTROY or Drop.
        let ok = unsafe {
            windows::Win32::UI::Shell::SetWindowSubclass(
                hwnd,
                Some(tray_close_proc),
                0x5254_5259,
                hook as usize,
            )
        };
        if !ok.as_bool() {
            // SAFETY: install failed; reclaim Box.
            unsafe {
                drop(Box::from_raw(hook));
            }
            return None;
        }
        Some(Self {
            hwnd,
            hook,
            removed,
        })
    }
}

#[cfg(target_os = "windows")]
impl Drop for TrayCloseGuard {
    fn drop(&mut self) {
        // SAFETY: remove if window alive; reclaim hook at most once.
        unsafe {
            let _ = windows::Win32::UI::Shell::RemoveWindowSubclass(
                self.hwnd,
                Some(tray_close_proc),
                0x5254_5259,
            );
            if !self.hook.is_null()
                && !self.removed.swap(true, std::sync::atomic::Ordering::AcqRel)
            {
                drop(Box::from_raw(self.hook));
            }
        }
    }
}

#[cfg(target_os = "windows")]
unsafe extern "system" fn tray_close_proc(
    hwnd: windows::Win32::Foundation::HWND,
    msg: u32,
    wparam: windows::Win32::Foundation::WPARAM,
    lparam: windows::Win32::Foundation::LPARAM,
    _uid_subclass: usize,
    ref_data: usize,
) -> windows::Win32::Foundation::LRESULT {
    const WM_CLOSE: u32 = 0x0010;
    const WM_NCDESTROY: u32 = 0x0082;
    // SAFETY: `ref_data` is the Box<TrayCloseHook> installed by TrayCloseGuard.
    let hook = unsafe { &*(ref_data as *const TrayCloseHook) };
    if msg == WM_NCDESTROY {
        // SAFETY: remove subclass before HWND destruction completes, chain, then reclaim once.
        let removed = std::sync::Arc::clone(&hook.removed);
        unsafe {
            let _ = windows::Win32::UI::Shell::RemoveWindowSubclass(
                hwnd,
                Some(tray_close_proc),
                0x5254_5259,
            );
            let result = windows::Win32::UI::Shell::DefSubclassProc(hwnd, msg, wparam, lparam);
            if !removed.swap(true, std::sync::atomic::Ordering::AcqRel) {
                drop(Box::from_raw(ref_data as *mut TrayCloseHook));
            }
            return result;
        }
    }
    if msg == WM_CLOSE && hook.controller.handle_window_close(hwnd.0 as isize) {
        return windows::Win32::Foundation::LRESULT(0);
    }
    // SAFETY: forwards unhandled messages to the next subclass/window proc.
    unsafe { windows::Win32::UI::Shell::DefSubclassProc(hwnd, msg, wparam, lparam) }
}

/// Runs the Rustmote Windows desktop app: unified Host + Viewer UI, Win32
/// input bridge, tray icon, 8 ms input pump and the `nsh` message loop.
///
/// `autostart` is true when the process was launched with `--autostart` (the
/// HKCU Run value): the Host starts immediately and the main window stays
/// hidden in the notification area so a paired phone can reach the PC right
/// after login.
#[cfg(target_os = "windows")]
fn run_gui(autostart: bool) -> std::process::ExitCode {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use rustmote_ui_nsh::win_ime_bridge::{BridgeState, RemoteInputBridge};
    use windows::Win32::System::Ole::{OleInitialize, OleUninitialize};
    use windows::Win32::UI::HiDpi::{
        DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
    };
    use windows::Win32::UI::WindowsAndMessaging::{
        DispatchMessageW, GetMessageW, MSG, SW_HIDE, ShowWindow, TranslateMessage,
    };

    // SAFETY: process setup before any window exists (per-monitor DPI and OLE
    // apartment for clipboard/drag-drop, matching `nsh-platform-windows`).
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        let _ = OleInitialize(None);
    }

    // Remote capture stays inactive until a viewer session connects.
    let bridge = BridgeState::new(false);
    let controller = match rustmote_ui_nsh::init_desktop(bridge.clone()) {
        Ok(controller) => controller,
        Err(err) => {
            eprintln!("Rustmote init failed: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };

    let options = nsh_platform_windows::AppOptions {
        title: "Rustmote".to_owned(),
        app_id: "dev.rustmote.desktop".to_owned(),
        size: (1440, 900),
        notifications: true,
        ..Default::default()
    };
    let view = match nsh_platform_windows::AppView::new(None, options) {
        Ok(view) => view,
        Err(err) => {
            eprintln!("Rustmote window failed: {err}");
            return std::process::ExitCode::FAILURE;
        }
    };
    // Embed and register Vercel Geist (Sans for UI text, Mono for telemetry)
    // and point the nsh font tokens at them before the first render.
    let mut root = nsh_platform_windows::Root::of::<rustmote_ui_nsh::App>()
        .tokens(rustmote_ui_nsh::fonts::tokens());
    for font in rustmote_ui_nsh::fonts::FONT_FILES {
        root = root.font(font);
    }
    view.load(nsh_platform_windows::App::Rust(root));
    rustmote_ui_nsh::set_main_hwnd(view.hwnd().0 as isize);
    let input_bridge = match RemoteInputBridge::attach(view.hwnd(), bridge.clone()) {
        Ok(bridge) => bridge,
        Err(err) => {
            eprintln!("Rustmote input bridge failed: {err}");
            view.stop();
            return std::process::ExitCode::FAILURE;
        }
    };
    let close_guard = TrayCloseGuard::attach(view.hwnd(), controller.clone());
    view.show();

    if autostart {
        // Start the Host immediately so a paired phone can reach the PC right
        // after login, and keep the main window hidden in the notification
        // area. A failure is logged, never fatal: the tray icon stays usable.
        if let Err(err) = controller.start_host() {
            eprintln!("Rustmote autostart host failed: {err}");
        }
        // SAFETY: valid top-level window handle; SW_HIDE boots straight to the
        // notification area without a visible main window.
        unsafe {
            let _ = ShowWindow(view.hwnd(), SW_HIDE);
        }
    }

    // 8 ms input pump: drains EVKey/IMM32/raw keys/pointer events from the
    // subclass and forwards coalesced InputBatch/control updates.
    let pump_stop = Arc::new(AtomicBool::new(false));
    let pump = {
        let pump_stop = pump_stop.clone();
        let pump_bridge = bridge.clone();
        let pump_controller = controller.clone();
        std::thread::Builder::new()
            .name("rustmote-input-pump".to_owned())
            .spawn(move || {
                while !pump_stop.load(Ordering::Acquire) {
                    std::thread::sleep(Duration::from_millis(8));
                    let events = pump_bridge.drain_events();
                    if !events.is_empty() {
                        pump_controller.pump_input(&events);
                    }
                    pump_controller.tick();
                }
            })
    };

    let mut msg = MSG::default();
    // SAFETY: standard Win32 message loop for the main UI thread. Tray "Quit"
    // posts `WM_APP_QUIT` to this HWND so it exits on the UI thread instead of
    // calling PostQuitMessage from a foreign thread.
    loop {
        // SAFETY: valid MSG pointer on the owning UI thread.
        let result = unsafe { GetMessageW(&mut msg, None, 0, 0) };
        if result.0 <= 0 {
            break;
        }
        if msg.message == rustmote_ui_nsh::WM_APP_QUIT {
            break;
        }
        // SAFETY: message belongs to this thread's queue.
        unsafe {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }

    pump_stop.store(true, Ordering::Release);
    // Remove subclasses while the HWND still exists, then stop the view.
    drop(close_guard);
    drop(input_bridge);
    controller.shutdown();
    view.stop();
    if let Ok(pump) = pump {
        let _ = pump.join();
    }
    drop(view);
    // SAFETY: pairs the OleInitialize above.
    unsafe {
        OleUninitialize();
    }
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
        DecodedFrame, FrameMeta, FrameRotation, MonitorId, NativeFrameHandle,
        SharedTextureHandle, VideoSink,
    };
    use rustmote_ui_nsh::gpu_spike::{
        D3d11SharedProducer, FRAME_HEIGHT, FRAME_WIDTH, NshVideoSink,
    };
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
    view.load(App::Rust(Root::of::<rustmote_ui_nsh::SpikeApp>()));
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
            handle: NativeFrameHandle::D3d11SharedHandle(SharedTextureHandle::borrowed(
                producer.shared_nt_handle_usize(),
                1,
            )),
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
    println!(
        "  D3D11 Adapter:       {} (LUID={:?})",
        metrics.d3d11_adapter, metrics.d3d11_luid
    );
    println!(
        "  D3D12 nsh-gpu LUID:  {:?} (match={})",
        metrics.d3d12_luid, metrics.adapter_luid_match
    );
    println!(
        "  Zero-copy imported:  {} (err={:?})",
        metrics.zero_copy_imported, metrics.zero_copy_error
    );
    println!(
        "  Surface size:        {}x{}",
        metrics.last_surface_dims.0, metrics.last_surface_dims.1
    );
    println!(
        "  Frames submitted:    {target_frames} | rendered: {} | on_gpu_done: {gpu_done}",
        metrics.frames_rendered
    );
    println!(
        "  Effective FPS:       {achieved_fps:.1} fps over {:.2}s",
        wall_us as f64 / 1_000_000.0
    );
    println!(
        "  Encode time (ms):    p50={p50_encode_ms:.3}  p95={p95_encode_ms:.3}  p99={p99_encode_ms:.3}"
    );
    println!("  Frame interval (ms): p50={p50_interval_ms:.2}  p99={p99_interval_ms:.2}");
    println!(
        "  Process CPU usage:   {cpu_pct_total:.2}% total ({cpu_pct_single_core:.2}% of 1 core across {logical_cpus:.0} threads)"
    );

    println!("[Gate B — Windows EVKey + IMM32 + Raw Shortcuts]");
    println!(
        "  Unmodified gpu_view: drops WM_CHAR/WM_IME_* (verified in nsh-platform-windows text_input.rs:2749,3334)"
    );
    println!("  With SetWindowSubclass bridge on AppView::hwnd():");
    println!(
        "    EVKey reconstructed: \"{}\" (exact_match={})",
        gate_b.evkey_reconstructed, gate_b.evkey_exact_match
    );
    println!(
        "    IMM32 messages seen: {} (WM_IME_SETCONTEXT/START/COMPOSITION/END)",
        gate_b.imm32_messages_intercepted
    );
    println!(
        "    Shortcuts captured:  {:?} (all_pass={})",
        gate_b.raw_shortcuts_captured, gate_b.all_shortcuts_captured
    );

    let gate_a_pass = metrics.zero_copy_imported
        && metrics.adapter_luid_match
        && metrics.frames_rendered >= 120
        && p99_encode_ms < 16.7
        && cpu_pct_total < 5.0;
    let gate_b_pass = gate_b.evkey_exact_match
        && gate_b.imm32_messages_intercepted == 4
        && gate_b.all_shortcuts_captured;

    println!(
        "=== VERDICT: Gate A={} | Gate B={} ===",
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
