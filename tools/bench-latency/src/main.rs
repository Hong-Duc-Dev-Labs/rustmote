//! Rustmote end-to-end latency benchmark harness (Windows).
//!
//! Measures the real local pipeline:
//!   primary display capture (DXGI) -> NV12 GPU conversion -> hardware H.264
//!   MFT encode -> Rustmote MTU packetizer -> iroh QUIC loopback datagrams ->
//!   frame reassembler -> Media Foundation hardware H.264 decode -> zero-copy
//!   `nsh-gpu` (D3D12) presentation.
//!
//! It also opens a high-contrast, top-most frame-counter + timestamp barcode
//! window that is captured by the pipeline. Point a high-speed camera at the
//! host screen and the Android viewer for a manual glass-to-glass measurement;
//! this tool records the internal stage telemetry (`--report <path>` writes
//! JSON). `--wan-rtt-ms` adds a modeled one-way WAN delay to the internal
//! estimate only; it is not a live WAN measurement.

#[cfg(target_os = "windows")]
mod win {
    use std::collections::HashMap;
    use std::io::Read;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
    use std::path::PathBuf;
    use std::process::{Command, ExitCode, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
    use std::sync::{Arc, LazyLock, Mutex};
    use std::thread::{self, JoinHandle};
    use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

    use bytes::Bytes;
    use iroh::endpoint::Connection;
    use iroh::protocol::{AcceptError, ProtocolHandler, Router};
    use nsh_platform_windows::{App, AppOptions, AppView, Root};
    use rustmote_core::{
        FrameMeta, FrameRotation, MonitorId, MonitorProvider, VirtualDisplayBackend,
    };
    use rustmote_media::{DecodeConfig, DecoderKind, FrameReassembler, ReassemblerConfig, WinH264Decoder};
    use rustmote_proto::{Datagram, DatagramFlags, DatagramHeader, DatagramKind};
    use rustmote_transport::{RustmoteEndpoint, TransportConfig};
    use rustmote_ui_nsh::viewport::ViewportShared;
    use rustmote_win_host::gpu::list_adapters;
    use rustmote_win_host::{
        DatagramSink, EncoderKind, HostError, LatencySummary, PipelineConfig, PipelineManager,
        PipelineStatsSnapshot, StreamSelection, SudoVdaBackend, WinMonitorProvider,
    };
    use serde::Serialize;
    use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
    use windows::Win32::Graphics::Gdi::{
        BeginPaint, CLEARTYPE_QUALITY, CLIP_DEFAULT_PRECIS, CreateFontW, CreateSolidBrush,
        DEFAULT_CHARSET, DeleteObject, EndPaint, FF_DONTCARE, FW_BOLD, FillRect, HGDIOBJ,
        InvalidateRect, OUT_DEFAULT_PRECIS, PAINTSTRUCT, SelectObject, SetBkMode, SetTextColor,
        TRANSPARENT, TextOutW, UpdateWindow,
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

    const ALPN_BENCH: &[u8] = b"rustmote/bench/1";
    const PROBE_MARKER: &[u8] = b"RUSTMOTE_BENCH_PING";
    const PROBE_MONITOR_ID: u8 = 0xFE;
    const LAN_TARGET_P95_MS: f64 = 40.0;
    const WAN_TARGET_P95_MS: f64 = 100.0;
    const PATTERN_W: i32 = 880;
    const PATTERN_H: i32 = 300;

    /// Balanced `timeBeginPeriod(1)`/`timeEndPeriod(1)` guard for 1 ms timers.
    struct HighResTimer;

    impl HighResTimer {
        fn new() -> Self {
            // SAFETY: every begin has a matching end in `Drop`.
            unsafe {
                timeBeginPeriod(1);
            }
            Self
        }
    }

    impl Drop for HighResTimer {
        fn drop(&mut self) {
            // SAFETY: matches `timeBeginPeriod(1)` in `HighResTimer::new`.
            unsafe {
                timeEndPeriod(1);
            }
        }
    }

    // ------------------------------------------------------------------ CLI

    #[derive(Debug, Clone)]
    struct Args {
        seconds: u64,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        wan_rtt_ms: f64,
        report: Option<PathBuf>,
    }

    impl Default for Args {
        fn default() -> Self {
            Self {
                seconds: 10,
                width: 1920,
                height: 1080,
                fps: 60,
                bitrate_kbps: 8000,
                wan_rtt_ms: 40.0,
                report: None,
            }
        }
    }

    fn print_help() {
        println!(
            "rustmote-bench - Rustmote v1 latency benchmark\n\n\
             USAGE: rustmote-bench [OPTIONS]\n\n\
             OPTIONS:\n\
               --seconds <N>       Benchmark window in seconds (default 10, min 3)\n\
               --width <W>         Stream max width (default 1920)\n\
               --height <H>        Stream max height (default 1080)\n\
               --fps <F>           Target capture/encode fps (default 60)\n\
               --bitrate <KBPS>    Encoder target bitrate in kbps (default 8000)\n\
               --wan-rtt-ms <MS>   Modeled WAN RTT added to the internal estimate (default 40)\n\
               --report <PATH>     Write the JSON report to PATH\n\
               -h, --help          Show this help\n\n\
             The harness opens a top-most high-contrast frame counter + timestamp\n\
             barcode window, moves the cursor to exercise the cursor datagram plane,\n\
             and runs a real QUIC loopback between two iroh endpoints."
        );
    }

    fn next_value<I: Iterator<Item = String>>(it: &mut I, flag: &str) -> Result<String, String> {
        it.next()
            .ok_or_else(|| format!("missing value for {flag}"))
    }

    fn parse_args() -> Result<Args, String> {
        let mut args = Args::default();
        let mut it = std::env::args().skip(1);
        while let Some(flag) = it.next() {
            match flag.as_str() {
                "--seconds" => {
                    args.seconds = next_value(&mut it, &flag)?
                        .parse()
                        .map_err(|_| "--seconds must be a positive integer".to_owned())?;
                }
                "--width" => {
                    args.width = next_value(&mut it, &flag)?
                        .parse()
                        .map_err(|_| "--width must be a positive integer".to_owned())?;
                }
                "--height" => {
                    args.height = next_value(&mut it, &flag)?
                        .parse()
                        .map_err(|_| "--height must be a positive integer".to_owned())?;
                }
                "--fps" => {
                    args.fps = next_value(&mut it, &flag)?
                        .parse()
                        .map_err(|_| "--fps must be a positive integer".to_owned())?;
                }
                "--bitrate" => {
                    args.bitrate_kbps = next_value(&mut it, &flag)?
                        .parse()
                        .map_err(|_| "--bitrate must be a positive integer".to_owned())?;
                }
                "--wan-rtt-ms" => {
                    args.wan_rtt_ms = next_value(&mut it, &flag)?
                        .parse()
                        .map_err(|_| "--wan-rtt-ms must be a number".to_owned())?;
                }
                "--report" => args.report = Some(PathBuf::from(next_value(&mut it, &flag)?)),
                "-h" | "--help" => {
                    print_help();
                    std::process::exit(0);
                }
                other => return Err(format!("unknown argument '{other}' (use --help)")),
            }
        }
        if args.seconds < 3 {
            return Err("--seconds must be >= 3".to_owned());
        }
        if args.width < 64 || args.height < 64 || args.width > 4096 || args.height > 4096 {
            return Err("--width/--height must be within 64..=4096".to_owned());
        }
        if args.fps == 0 || args.fps > 120 {
            return Err("--fps must be within 1..=120".to_owned());
        }
        if args.bitrate_kbps < 200 || args.bitrate_kbps > 50_000 {
            return Err("--bitrate must be within 200..=50000 kbps".to_owned());
        }
        if !args.wan_rtt_ms.is_finite() || args.wan_rtt_ms < 0.0 {
            return Err("--wan-rtt-ms must be a finite non-negative number".to_owned());
        }
        Ok(args)
    }

    // ---------------------------------------------------------------- report

    #[derive(Debug, Clone, Serialize, Default)]
    struct Stats {
        samples: usize,
        mean_ms: f64,
        p50_ms: f64,
        p95_ms: f64,
        p99_ms: f64,
        max_ms: f64,
    }

    #[derive(Debug, Clone, Serialize)]
    struct Pct {
        samples: usize,
        p50_ms: f64,
        p95_ms: f64,
        p99_ms: f64,
    }

    impl Pct {
        fn from_latency(summary: &LatencySummary) -> Self {
            Self {
                samples: summary.samples,
                p50_ms: f64::from(summary.p50_ms),
                p95_ms: f64::from(summary.p95_ms),
                p99_ms: f64::from(summary.p99_ms),
            }
        }
    }

    fn stats_from_ms(values: &[f64]) -> Stats {
        if values.is_empty() {
            return Stats::default();
        }
        let mut sorted = values.to_vec();
        sorted.sort_by(|a, b| a.total_cmp(b));
        let idx = |p: f64| -> usize {
            (((sorted.len() - 1) as f64) * p).round().clamp(0.0, (sorted.len() - 1) as f64) as usize
        };
        Stats {
            samples: sorted.len(),
            mean_ms: sorted.iter().sum::<f64>() / sorted.len() as f64,
            p50_ms: sorted[idx(0.50)],
            p95_ms: sorted[idx(0.95)],
            p99_ms: sorted[idx(0.99)],
            max_ms: *sorted.last().unwrap_or(&0.0),
        }
    }

    #[derive(Debug, Clone, Serialize, Default)]
    struct AdbDevice {
        serial: String,
        model: String,
        android_release: String,
        sdk: String,
        size: String,
    }

    #[derive(Debug, Clone, Serialize, Default)]
    struct AndroidCheck {
        adb_status: String,
        devices: Vec<AdbDevice>,
        note: String,
    }

    #[derive(Debug, Clone, Serialize)]
    struct PipelineReport {
        state: String,
        backend: String,
        encoder_kind: String,
        encoder_name: String,
        width: u32,
        height: u32,
        source_width: u32,
        source_height: u32,
        frames_captured: u64,
        frames_encoded: u64,
        idr_frames: u64,
        p_frames: u64,
        frames_skipped_static: u64,
        cursor_datagrams: u64,
        capture_ms: Pct,
        encode_ms: Pct,
        last_error: Option<String>,
    }

    #[derive(Debug, Clone, Serialize)]
    struct HostInfo {
        os: String,
        gpu_adapters: Vec<String>,
        primary_monitor: String,
        sudovda_status: String,
        encoder: String,
        decoder: String,
    }

    #[derive(Debug, Clone, Serialize)]
    struct Config {
        seconds: u64,
        width: u32,
        height: u32,
        fps: u32,
        bitrate_kbps: u32,
        wan_rtt_ms: f64,
    }

    #[derive(Debug, Clone, Serialize)]
    struct WindowReport {
        seconds: f64,
        frames_decoded: u64,
        frames_rendered: u64,
        present_timeouts: u64,
        decode_errors: u64,
        submit_errors: u64,
        empty_decode_calls: u64,
        flushes: u64,
        video_datagrams: u64,
        cursor_pos_datagrams: u64,
        cursor_shape_datagrams: u64,
        fps: f64,
        reassembly_ms: Stats,
        decode_ms: Stats,
        present_gpu_ms: Stats,
        quic_one_way_ms: Stats,
        quic_rtt_ms: Stats,
        quic_half_rtt_ms: Stats,
    }

    #[derive(Debug, Clone, Serialize)]
    struct EndToEnd {
        internal_composite_p50_ms: f64,
        internal_composite_p95_ms: f64,
        modeled_wan_p95_ms: f64,
        modeled_wan_note: String,
        forced_idr_ms: Option<f64>,
        lazy_teardown_ms: f64,
        lan_target_p95_ms: f64,
        wan_target_p95_ms: f64,
    }

    #[derive(Debug, Clone, Serialize)]
    struct Checks {
        hardware_encode: bool,
        hardware_decode: bool,
        zero_copy_nsh_gpu: bool,
        frames_rendered: bool,
        quic_loopback: bool,
        cursor_separated: bool,
        lan_p95_under_target: bool,
        modeled_wan_p95_under_target: bool,
        forced_idr_under_100ms: bool,
        lazy_teardown_under_100ms: bool,
        all_pass: bool,
    }

    #[derive(Debug, Clone, Serialize)]
    struct Report {
        tool: String,
        generated_at_unix_s: u64,
        host: HostInfo,
        config: Config,
        pipeline: PipelineReport,
        window: WindowReport,
        end_to_end: EndToEnd,
        checks: Checks,
        android_device: AndroidCheck,
        notes: Vec<String>,
    }

    // ------------------------------------------------------------ QUIC loop

    type MediaKey = (u8, u8, u8, u32, u16, u64);

    fn media_key(header: &DatagramHeader) -> MediaKey {
        (
            header.kind.as_u8(),
            header.monitor_id,
            header.stream_gen,
            header.frame_id,
            header.chunk_idx,
            header.capture_ts_us,
        )
    }

    struct ReceivedMedia {
        datagram: Datagram,
        one_way_ms: Option<f64>,
    }

    #[derive(Default)]
    struct ProbeState {
        in_flight: Mutex<Option<Instant>>,
        samples_ms: Mutex<Vec<f64>>,
    }

    #[derive(Debug)]
    struct BenchAccept {
        tx: tokio::sync::mpsc::UnboundedSender<Connection>,
    }

    impl ProtocolHandler for BenchAccept {
        async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
            let _ = self.tx.send(connection);
            Ok(())
        }
    }

    struct BenchSink {
        tx: tokio::sync::mpsc::UnboundedSender<Bytes>,
        sent_at: Arc<Mutex<HashMap<MediaKey, Instant>>>,
        max_datagram: usize,
    }

    impl DatagramSink for BenchSink {
        fn max_datagram_size(&self) -> Option<usize> {
            Some(self.max_datagram)
        }

        fn send_datagram(&self, header: &DatagramHeader, payload: &[u8]) -> Result<(), HostError> {
            let bytes = Datagram::encode(header, payload)
                .map_err(|err| HostError::Capture(format!("bench datagram encode: {err}")))?;
            self.sent_at
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(media_key(header), Instant::now());
            self.tx
                .send(bytes)
                .map_err(|_| HostError::Capture("bench QUIC sender closed".to_owned()))?;
            Ok(())
        }
    }

    fn local_hints(endpoint: &iroh::Endpoint) -> Vec<SocketAddr> {
        endpoint
            .bound_sockets()
            .into_iter()
            .map(|socket| match socket {
                SocketAddr::V4(v4) => SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port()),
                SocketAddr::V6(v6) => SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port()),
            })
            .collect()
    }

    fn probe_bytes(seq: u32) -> Bytes {
        let header = DatagramHeader {
            kind: DatagramKind::CursorPos,
            monitor_id: PROBE_MONITOR_ID,
            flags: DatagramFlags::EMPTY,
            stream_gen: 0,
            frame_id: seq,
            chunk_idx: 0,
            chunk_count: 1,
            capture_ts_us: 0,
        };
        Datagram::encode(&header, PROBE_MARKER).expect("probe datagram encode")
    }

    fn is_probe(dg: &Datagram) -> bool {
        dg.header.kind == DatagramKind::CursorPos
            && dg.header.monitor_id == PROBE_MONITOR_ID
            && dg.header.capture_ts_us == 0
            && dg.payload.as_ref() == PROBE_MARKER
    }

    async fn send_loop(
        conn: Connection,
        mut rx: tokio::sync::mpsc::UnboundedReceiver<Bytes>,
        errors: Arc<AtomicU64>,
    ) {
        while let Some(bytes) = rx.recv().await {
            if conn.send_datagram_wait(bytes).await.is_err() {
                errors.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    async fn host_read_loop(conn: Connection) {
        while let Ok(bytes) = conn.read_datagram().await {
            if let Ok(dg) = Datagram::parse(bytes.clone())
                && is_probe(&dg)
            {
                let _ = conn.send_datagram_wait(bytes).await;
            }
        }
    }

    async fn viewer_read_loop(
        conn: Connection,
        media_tx: std::sync::mpsc::Sender<ReceivedMedia>,
        sent_at: Arc<Mutex<HashMap<MediaKey, Instant>>>,
        probes: Arc<ProbeState>,
    ) {
        while let Ok(bytes) = conn.read_datagram().await {
            let recv_at = Instant::now();
            let Ok(dg) = Datagram::parse(bytes) else {
                continue;
            };
            if is_probe(&dg) {
                let taken = probes
                    .in_flight
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .take();
                if let Some(start) = taken {
                    probes
                        .samples_ms
                        .lock()
                        .unwrap_or_else(|p| p.into_inner())
                        .push(recv_at.duration_since(start).as_secs_f64() * 1000.0);
                }
                continue;
            }
            let one_way_ms = sent_at
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .remove(&media_key(&dg.header))
                .map(|sent| recv_at.duration_since(sent).as_secs_f64() * 1000.0);
            if media_tx
                .send(ReceivedMedia {
                    datagram: dg,
                    one_way_ms,
                })
                .is_err()
            {
                break;
            }
        }
    }

    async fn probe_loop(conn: Connection, probes: Arc<ProbeState>, stop: Arc<AtomicBool>) {
        let mut seq = 0u32;
        while !stop.load(Ordering::Relaxed) {
            *probes.in_flight.lock().unwrap_or_else(|p| p.into_inner()) = Some(Instant::now());
            if conn.send_datagram_wait(probe_bytes(seq)).await.is_err() {
                *probes.in_flight.lock().unwrap_or_else(|p| p.into_inner()) = None;
                break;
            }
            let deadline = Instant::now() + Duration::from_millis(250);
            let mut echoed = false;
            while Instant::now() < deadline {
                if probes
                    .in_flight
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .is_none()
                {
                    echoed = true;
                    break;
                }
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            if !echoed {
                *probes.in_flight.lock().unwrap_or_else(|p| p.into_inner()) = None;
            }
            seq = seq.wrapping_add(1);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }

    struct QuicLoop {
        router: Router,
        host_ep: RustmoteEndpoint,
        viewer_ep: RustmoteEndpoint,
        host_conn: Connection,
        viewer_conn: Connection,
        sender: tokio::sync::mpsc::UnboundedSender<Bytes>,
        media_rx: std::sync::mpsc::Receiver<ReceivedMedia>,
        sent_at: Arc<Mutex<HashMap<MediaKey, Instant>>>,
        probes: Arc<ProbeState>,
        stop: Arc<AtomicBool>,
        send_errors: Arc<AtomicU64>,
        tasks: Vec<tokio::task::JoinHandle<()>>,
        max_datagram: usize,
    }

    async fn setup_quic() -> Result<QuicLoop, String> {
        let host_ep = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .map_err(|e| format!("bind QUIC host endpoint: {e}"))?;
        let viewer_ep = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .map_err(|e| format!("bind QUIC viewer endpoint: {e}"))?;
        let (accept_tx, mut accept_rx) = tokio::sync::mpsc::unbounded_channel::<Connection>();
        let router = Router::builder(host_ep.endpoint().clone())
            .accept(ALPN_BENCH, BenchAccept { tx: accept_tx })
            .spawn();
        let hints = local_hints(host_ep.endpoint());
        let viewer_conn = viewer_ep
            .connect_with_hints(host_ep.id(), None, &hints, ALPN_BENCH)
            .await
            .map_err(|e| format!("dial QUIC loopback: {e}"))?;
        let host_conn = tokio::time::timeout(Duration::from_secs(5), accept_rx.recv())
            .await
            .map_err(|_| "QUIC loopback accept timed out".to_owned())?
            .ok_or_else(|| "QUIC loopback accept channel closed".to_owned())?;
        let max_datagram = host_conn
            .max_datagram_size()
            .unwrap_or(1150)
            .clamp(64, 1150);
        let (sender, sender_rx) = tokio::sync::mpsc::unbounded_channel::<Bytes>();
        let (media_tx, media_rx) = std::sync::mpsc::channel::<ReceivedMedia>();
        let sent_at = Arc::new(Mutex::new(HashMap::new()));
        let probes = Arc::new(ProbeState::default());
        let stop = Arc::new(AtomicBool::new(false));
        let send_errors = Arc::new(AtomicU64::new(0));
        let tasks = vec![
            tokio::spawn(send_loop(host_conn.clone(), sender_rx, send_errors.clone())),
            tokio::spawn(host_read_loop(host_conn.clone())),
            tokio::spawn(viewer_read_loop(
                viewer_conn.clone(),
                media_tx,
                sent_at.clone(),
                probes.clone(),
            )),
            tokio::spawn(probe_loop(viewer_conn.clone(), probes.clone(), stop.clone())),
        ];
        Ok(QuicLoop {
            router,
            host_ep,
            viewer_ep,
            host_conn,
            viewer_conn,
            sender,
            media_rx,
            sent_at,
            probes,
            stop,
            send_errors,
            tasks,
            max_datagram,
        })
    }

    impl QuicLoop {
        fn sink(&self) -> Arc<BenchSink> {
            Arc::new(BenchSink {
                tx: self.sender.clone(),
                sent_at: self.sent_at.clone(),
                max_datagram: self.max_datagram,
            })
        }

        async fn shutdown(self) {
            self.stop.store(true, Ordering::Relaxed);
            for task in &self.tasks {
                task.abort();
            }
            drop(self.host_conn);
            drop(self.viewer_conn);
            let _ = tokio::time::timeout(Duration::from_secs(2), self.router.shutdown()).await;
            self.host_ep.close().await;
            self.viewer_ep.close().await;
        }
    }

    // ----------------------------------------------------------- main runner

    struct Runner {
        viewport: Arc<ViewportShared>,
        decoder: WinH264Decoder,
        reassembler: FrameReassembler,
        decode_ms: Vec<f64>,
        present_ms: Vec<f64>,
        reassembly_ms: Vec<f64>,
        one_way_ms: Vec<f64>,
        frames_decoded: u64,
        frames_rendered: u64,
        present_timeouts: u64,
        decode_errors: u64,
        submit_errors: u64,
        empty_decode_calls: u64,
        flushes: u64,
        video_datagrams: u64,
        cursor_pos_datagrams: u64,
        cursor_shape_datagrams: u64,
        last_frame_id: u32,
        last_decode_error: Option<String>,
        force_after_frame: Option<u32>,
        force_trigger: Option<Instant>,
        forced_idr_ms: Option<f64>,
    }

    impl Runner {
        fn new(viewport: Arc<ViewportShared>, decoder: WinH264Decoder) -> Self {
            Self {
                viewport,
                decoder,
                reassembler: FrameReassembler::new(ReassemblerConfig::lan()),
                decode_ms: Vec::new(),
                present_ms: Vec::new(),
                reassembly_ms: Vec::new(),
                one_way_ms: Vec::new(),
                frames_decoded: 0,
                frames_rendered: 0,
                present_timeouts: 0,
                decode_errors: 0,
                submit_errors: 0,
                empty_decode_calls: 0,
                flushes: 0,
                video_datagrams: 0,
                cursor_pos_datagrams: 0,
                cursor_shape_datagrams: 0,
                last_frame_id: 0,
                last_decode_error: None,
                force_after_frame: None,
                force_trigger: None,
                forced_idr_ms: None,
            }
        }

        fn reset_window(&mut self) {
            self.decode_ms.clear();
            self.present_ms.clear();
            self.reassembly_ms.clear();
            self.one_way_ms.clear();
            self.frames_decoded = 0;
            self.frames_rendered = 0;
            self.present_timeouts = 0;
            self.decode_errors = 0;
            self.submit_errors = 0;
            self.empty_decode_calls = 0;
            self.flushes = 0;
            self.video_datagrams = 0;
            self.cursor_pos_datagrams = 0;
            self.cursor_shape_datagrams = 0;
        }

        fn begin_forced_idr(&mut self, after_frame: u32, trigger: Instant) {
            self.force_after_frame = Some(after_frame);
            self.force_trigger = Some(trigger);
            self.forced_idr_ms = None;
        }

        fn push_media<F: FnMut()>(&mut self, media: ReceivedMedia, pump: &mut F) {
            if let Some(one_way) = media.one_way_ms {
                self.one_way_ms.push(one_way);
            }
            let dg = media.datagram;
            match dg.header.kind {
                DatagramKind::VideoChunk | DatagramKind::VideoFec => {
                    self.video_datagrams += 1;
                    let push_started = Instant::now();
                    let outcome = self.reassembler.push(dg, Instant::now());
                    let push_ms = push_started.elapsed().as_secs_f64() * 1000.0;
                    if outcome.flush_decoder {
                        self.flushes += 1;
                        let _ = self.decoder.flush();
                    }
                    if let Some(frame) = outcome.frame {
                        self.reassembly_ms.push(push_ms);
                        self.last_frame_id = frame.frame_id;
                        let frame_id = frame.frame_id;
                        let is_keyframe = frame.is_keyframe();
                        self.decode_and_present(frame, pump);
                        if let (Some(after), Some(trigger)) = (self.force_after_frame, self.force_trigger)
                            && frame_id > after
                            && is_keyframe
                            && self.forced_idr_ms.is_none()
                        {
                            self.forced_idr_ms =
                                Some(trigger.elapsed().as_secs_f64() * 1000.0);
                        }
                    }
                }
                DatagramKind::CursorPos => self.cursor_pos_datagrams += 1,
                DatagramKind::CursorShape => self.cursor_shape_datagrams += 1,
                DatagramKind::AudioReserved => {}
            }
        }

        fn decode_and_present<F: FnMut()>(
            &mut self,
            frame: rustmote_media::AssembledFrame,
            pump: &mut F,
        ) {
            let meta = FrameMeta {
                monitor_id: MonitorId(u32::from(frame.monitor_id)),
                stream_gen: frame.stream_gen,
                capture_ts_us: frame.capture_ts_us,
                width: 0,
                height: 0,
                rotation: FrameRotation::Deg0,
            };
            let started = Instant::now();
            match self.decoder.decode(&frame.data, meta) {
                Ok(decoded) => {
                    let elapsed_ms = started.elapsed().as_secs_f64() * 1000.0;
                    if decoded.is_empty() {
                        self.empty_decode_calls += 1;
                        return;
                    }
                    self.decode_ms.push(elapsed_ms);
                    let before = self.viewport.metrics().frames_rendered;
                    for df in decoded {
                        if self.viewport.submit_decoded(df).is_err() {
                            self.submit_errors += 1;
                        }
                    }
                    let deadline = Instant::now() + Duration::from_millis(60);
                    loop {
                        pump();
                        let metrics = self.viewport.metrics();
                        if metrics.frames_rendered > before {
                            if metrics.last_render_us > 0 {
                                self.present_ms
                                    .push(metrics.last_render_us as f64 / 1000.0);
                            }
                            self.frames_rendered += 1;
                            break;
                        }
                        if Instant::now() >= deadline {
                            self.present_timeouts += 1;
                            break;
                        }
                        thread::sleep(Duration::from_millis(1));
                    }
                    self.frames_decoded += 1;
                }
                Err(err) => {
                    self.decode_errors += 1;
                    self.last_decode_error = Some(err.to_string());
                }
            }
        }

        fn snapshot(&self, seconds: f64) -> WindowReport {
            WindowReport {
                seconds,
                frames_decoded: self.frames_decoded,
                frames_rendered: self.frames_rendered,
                present_timeouts: self.present_timeouts,
                decode_errors: self.decode_errors,
                submit_errors: self.submit_errors,
                empty_decode_calls: self.empty_decode_calls,
                flushes: self.flushes,
                video_datagrams: self.video_datagrams,
                cursor_pos_datagrams: self.cursor_pos_datagrams,
                cursor_shape_datagrams: self.cursor_shape_datagrams,
                fps: if seconds > 0.0 {
                    self.frames_decoded as f64 / seconds
                } else {
                    0.0
                },
                reassembly_ms: stats_from_ms(&self.reassembly_ms),
                decode_ms: stats_from_ms(&self.decode_ms),
                present_gpu_ms: stats_from_ms(&self.present_ms),
                quic_one_way_ms: stats_from_ms(&self.one_way_ms),
                quic_rtt_ms: Stats::default(),
                quic_half_rtt_ms: Stats::default(),
            }
        }
    }

    // ------------------------------------------------------- pattern window

    static PATTERN_FRAME: AtomicU64 = AtomicU64::new(0);
    static PATTERN_START: LazyLock<Instant> = LazyLock::new(Instant::now);
    const PATTERN_CLASS: PCWSTR = w!("RustmoteBenchPattern");

    struct PatternWindow {
        stop: Arc<AtomicBool>,
        join: Option<JoinHandle<()>>,
    }

    impl PatternWindow {
        fn spawn(x: i32, y: i32) -> Self {
            let stop = Arc::new(AtomicBool::new(false));
            let stop_thread = stop.clone();
            let join = thread::Builder::new()
                .name("rustmote-bench-pattern".to_owned())
                .spawn(move || run_pattern_window(stop_thread, x, y))
                .ok();
            Self { stop, join }
        }
    }

    impl Drop for PatternWindow {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(join) = self.join.take() {
                let _ = join.join();
            }
        }
    }

    fn run_pattern_window(stop: Arc<AtomicBool>, x: i32, y: i32) {
        let _ = PATTERN_START.elapsed();
        let _timer = HighResTimer::new();
        let Some(instance) = (unsafe { GetModuleHandleW(None) }).ok() else {
            eprintln!("pattern window: GetModuleHandleW failed");
            return;
        };
        let class = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_HREDRAW | CS_VREDRAW,
            lpfnWndProc: Some(pattern_wndproc),
            hInstance: HINSTANCE(instance.0),
            lpszClassName: PATTERN_CLASS,
            ..Default::default()
        };
        let _ = unsafe { RegisterClassExW(&class) };
        let hwnd = match unsafe {
            CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TOPMOST,
                PATTERN_CLASS,
                w!("Rustmote latency benchmark pattern"),
                WS_POPUP | WS_VISIBLE,
                x,
                y,
                PATTERN_W,
                PATTERN_H,
                None,
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )
        } {
            Ok(hwnd) => hwnd,
            Err(err) => {
                eprintln!("pattern window creation failed: {err}");
                return;
            }
        };
        let mut msg = MSG::default();
        let mut next = Instant::now();
        while !stop.load(Ordering::Relaxed) {
            PATTERN_FRAME.fetch_add(1, Ordering::Relaxed);
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
                let _ = InvalidateRect(Some(hwnd), None, false);
                let _ = UpdateWindow(hwnd);
            }
            next += Duration::from_micros(16_667);
            let now = Instant::now();
            if next > now {
                thread::sleep(next - now);
            } else if now.saturating_duration_since(next) > Duration::from_millis(50) {
                next = now;
            }
        }
        unsafe {
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(PATTERN_CLASS, Some(HINSTANCE(instance.0)));
        }
    }

    unsafe extern "system" fn pattern_wndproc(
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
                let black = CreateSolidBrush(COLORREF(0x0000_0000));
                FillRect(hdc, &rect, black);
                let _ = DeleteObject(HGDIOBJ(black.0));

                let frame = PATTERN_FRAME.load(Ordering::Relaxed);
                let ms = PATTERN_START.elapsed().as_millis() as u64;
                let mix = ms ^ frame.wrapping_mul(0x9E37_79B9_7F4A_7C15);
                let cells = 88u32;
                let cell_w = ((rect.right - rect.left) / cells as i32).max(1);
                let bar_top = rect.bottom - 88;
                let white = CreateSolidBrush(COLORREF(0x00FF_FFFF));
                let grey = CreateSolidBrush(COLORREF(0x009C_A3AF));
                for cell in 0..cells {
                    if (mix >> (cell % 64)) & 1 == 1 {
                        let cell_rect = RECT {
                            left: rect.left + (cell as i32 * cell_w),
                            top: bar_top,
                            right: rect.left + ((cell as i32 + 1) * cell_w),
                            bottom: rect.bottom - 4,
                        };
                        FillRect(
                            hdc,
                            &cell_rect,
                            if cell % 8 == 0 { grey } else { white },
                        );
                    }
                }
                let _ = DeleteObject(HGDIOBJ(white.0));
                let _ = DeleteObject(HGDIOBJ(grey.0));

                let font = CreateFontW(
                    64,
                    0,
                    0,
                    0,
                    FW_BOLD.0 as i32,
                    0,
                    0,
                    0,
                    DEFAULT_CHARSET,
                    OUT_DEFAULT_PRECIS,
                    CLIP_DEFAULT_PRECIS,
                    CLEARTYPE_QUALITY,
                    u32::from(FF_DONTCARE.0),
                    w!("Consolas"),
                );
                let old = SelectObject(hdc, HGDIOBJ(font.0));
                SetBkMode(hdc, TRANSPARENT);
                SetTextColor(hdc, COLORREF(0x00FF_FFFF));
                let line1: Vec<u16> = format!("FRAME {frame:06}").encode_utf16().collect();
                let line2: Vec<u16> = format!("T+{ms:06} ms").encode_utf16().collect();
                let _ = TextOutW(hdc, rect.left + 24, rect.top + 20, &line1);
                let _ = TextOutW(hdc, rect.left + 24, rect.top + 110, &line2);
                SelectObject(hdc, old);
                let _ = DeleteObject(HGDIOBJ(font.0));
                let _ = EndPaint(hwnd, &paint);
            }
            return LRESULT(0);
        }
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    // --------------------------------------------------------- cursor mover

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
                .name("rustmote-bench-cursor".to_owned())
                .spawn(move || {
                    let mut toggle = false;
                    while !stop_thread.load(Ordering::Relaxed) {
                        let (dx, dy) = if toggle { (-160, 80) } else { (160, -80) };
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

    // ----------------------------------------------------------- ADB check

    enum CmdOutcome {
        Ok(String),
        NotFound,
        TimedOut,
        Failed(String),
    }

    fn run_command_timeout(program: &str, args: &[&str], timeout: Duration) -> CmdOutcome {
        let mut command = Command::new(program);
        command
            .args(args)
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
        }
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return CmdOutcome::NotFound,
            Err(err) => return CmdOutcome::Failed(err.to_string()),
        };
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => {
                    let mut stdout = String::new();
                    let mut stderr = String::new();
                    if let Some(mut pipe) = child.stdout.take() {
                        let _ = pipe.read_to_string(&mut stdout);
                    }
                    if let Some(mut pipe) = child.stderr.take() {
                        let _ = pipe.read_to_string(&mut stderr);
                    }
                    if status.success() {
                        return CmdOutcome::Ok(stdout);
                    }
                    return CmdOutcome::Failed(format!(
                        "exit {:?}: {}",
                        status.code(),
                        stderr.trim()
                    ));
                }
                Ok(None) => {
                    if Instant::now() >= deadline {
                        let _ = child.kill();
                        let _ = child.wait();
                        return CmdOutcome::TimedOut;
                    }
                    thread::sleep(Duration::from_millis(25));
                }
                Err(err) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    return CmdOutcome::Failed(err.to_string());
                }
            }
        }
    }

    fn adb_shell(serial: &str, args: &[&str]) -> String {
        let mut full = vec!["-s", serial, "shell"];
        full.extend_from_slice(args);
        match run_command_timeout("adb", &full, Duration::from_secs(3)) {
            CmdOutcome::Ok(out) => out.trim().to_owned(),
            _ => String::new(),
        }
    }

    /// Best-effort, bounded probe. Never waits for manual consent taps and
    /// never starts activities on the device.
    fn check_android() -> AndroidCheck {
        let mut check = AndroidCheck::default();
        let list = match run_command_timeout("adb", &["devices"], Duration::from_secs(6)) {
            CmdOutcome::Ok(out) => out,
            CmdOutcome::NotFound => {
                check.adb_status = "adb_not_found".to_owned();
                check.note = "adb executable not found on PATH; skipped device probe".to_owned();
                return check;
            }
            CmdOutcome::TimedOut => {
                check.adb_status = "timeout".to_owned();
                check.note = "adb devices timed out after 6s; skipped device probe".to_owned();
                return check;
            }
            CmdOutcome::Failed(err) => {
                check.adb_status = "error".to_owned();
                check.note = format!("adb devices failed: {err}");
                return check;
            }
        };
        for line in list.lines().skip(1) {
            let mut parts = line.split_whitespace();
            let Some(serial) = parts.next() else {
                continue;
            };
            let Some(state) = parts.next() else {
                continue;
            };
            if state != "device" {
                continue;
            }
            let model = adb_shell(serial, &["getprop", "ro.product.model"]);
            let release = adb_shell(serial, &["getprop", "ro.build.version.release"]);
            let sdk = adb_shell(serial, &["getprop", "ro.build.version.sdk"]);
            let size = adb_shell(serial, &["wm", "size"]);
            check.devices.push(AdbDevice {
                serial: serial.to_owned(),
                model,
                android_release: release,
                sdk,
                size,
            });
        }
        if check.devices.is_empty() {
            check.adb_status = "no_device_connected".to_owned();
            check.note = "No ADB device in 'device' state; manual Android QA remains for the owner"
                .to_owned();
        } else {
            check.adb_status = "connected".to_owned();
            check.note =
                "Device information collected read-only; consent taps and live tests are manual"
                    .to_owned();
        }
        check
    }

    // --------------------------------------------------------------- runner

    fn unix_now_s() -> u64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    pub fn main() -> ExitCode {
        match run() {
            Ok(code) => code,
            Err(err) => {
                eprintln!("rustmote-bench: {err}");
                ExitCode::FAILURE
            }
        }
    }

    fn run() -> Result<ExitCode, String> {
        let args = parse_args()?;

        let provider = Arc::new(
            WinMonitorProvider::new().map_err(|e| format!("monitor provider: {e}"))?,
        );
        let topology = provider
            .topology()
            .map_err(|e| format!("display topology: {e}"))?;
        let primary = topology
            .primary()
            .cloned()
            .ok_or_else(|| "no primary monitor".to_owned())?;
        let gpu_adapters: Vec<String> = list_adapters()
            .into_iter()
            .map(|adapter| {
                format!(
                    "{} (luid={:#x}, software={})",
                    adapter.description.trim_end_matches('\0'),
                    adapter.luid,
                    adapter.is_software
                )
            })
            .collect();
        let vdd_dir = std::env::temp_dir().join(format!("rustmote-bench-vdd-{}", std::process::id()));
        let vdd_status = format!("{:?}", SudoVdaBackend::new(vdd_dir).is_installed());
        let android_device = check_android();

        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .worker_threads(2)
            .thread_name("rustmote-bench-quic")
            .build()
            .map_err(|e| format!("tokio runtime: {e}"))?;
        let quic = rt
            .block_on(setup_quic())
            .map_err(|e| format!("QUIC loopback: {e}"))?;

        let manager = PipelineManager::new(
            provider.clone(),
            PipelineConfig {
                default_bitrate_kbps: args.bitrate_kbps,
                ..Default::default()
            },
        )
        .map_err(|e| format!("pipeline manager: {e}"))?;
        let selection = StreamSelection::new(args.width as u16, args.height as u16, args.fps as u16);
        let sink = quic.sink();
        manager
            .subscribe(
                "rustmote-bench-viewer".to_owned(),
                primary.id,
                selection,
                sink,
            )
            .map_err(|e| format!("subscribe pipeline: {e}"))?;

        let viewport = Arc::new(ViewportShared::new());
        rustmote_ui_nsh::set_smoke_viewport(viewport.clone());
        let view = AppView::new(
            None,
            AppOptions {
                title: "Rustmote Latency Benchmark".to_owned(),
                app_id: "dev.rustmote.bench".to_owned(),
                size: (1280, 720),
                headless: true,
                background: true,
                ..Default::default()
            },
        )
        .map_err(|e| format!("nsh AppView: {e}"))?;
        view.load(App::Rust(Root::of::<rustmote_ui_nsh::SmokeViewportRoot>()));
        view.show();

        let mut msg = MSG::default();
        let mut pump = move || {
            // SAFETY: drains the main thread's Win32 message queue.
            unsafe {
                while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                    let _ = TranslateMessage(&msg);
                    DispatchMessageW(&msg);
                }
            }
        };

        let pattern = PatternWindow::spawn(primary.bounds_px.x + 80, primary.bounds_px.y + 80);
        let cursor = CursorMover::spawn(primary.bounds_px);

        let decoder = WinH264Decoder::new(DecodeConfig::default())
            .map_err(|e| format!("create H.264 decoder: {e}"))?;
        let decoder_name = decoder.decoder_name().to_owned();
        let decoder_kind = decoder.kind();
        let mut runner = Runner::new(viewport.clone(), decoder);

        // Drops even on the warmup-timeout early return below.
        let _timer = HighResTimer::new();

        // Warm up until the first decoded + rendered frame (IDR + GPU import).
        let warmup_deadline = Instant::now() + Duration::from_secs(20);
        loop {
            pump();
            while let Ok(media) = quic.media_rx.try_recv() {
                runner.push_media(media, &mut pump);
            }
            if runner.frames_decoded > 0 && viewport.metrics().frames_rendered > 0 {
                break;
            }
            if Instant::now() >= warmup_deadline {
                let stats = manager.stats(primary.id);
                manager.shutdown();
                drop(pattern);
                drop(cursor);
                view.stop();
                rt.block_on(quic.shutdown());
                return Err(format!(
                    "warmup timed out: frames_decoded={} frames_rendered={} state={:?} stats={:?}",
                    runner.frames_decoded,
                    viewport.metrics().frames_rendered,
                    manager.state(primary.id),
                    stats
                ));
            }
            thread::sleep(Duration::from_millis(1));
        }
        runner.reset_window();
        quic.probes
            .samples_ms
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clear();

        let bench_start = Instant::now();
        let bench_deadline = bench_start + Duration::from_secs(args.seconds);
        while Instant::now() < bench_deadline {
            pump();
            while let Ok(media) = quic.media_rx.try_recv() {
                runner.push_media(media, &mut pump);
            }
            thread::sleep(Duration::from_millis(1));
        }
        let elapsed = bench_start.elapsed();
        let window = runner.snapshot(elapsed.as_secs_f64());
        let latest_frame_id = runner.last_frame_id;
        let quic_rtt_samples = quic
            .probes
            .samples_ms
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .clone();

        // Force an IDR and measure the time to receive + reassemble it.
        runner.reset_window();
        runner.begin_forced_idr(latest_frame_id, Instant::now());
        assert!(manager.force_keyframe(primary.id));
        let idr_deadline = Instant::now() + Duration::from_millis(1500);
        while runner.forced_idr_ms.is_none() && Instant::now() < idr_deadline {
            pump();
            while let Ok(media) = quic.media_rx.try_recv() {
                runner.push_media(media, &mut pump);
            }
            thread::sleep(Duration::from_millis(1));
        }
        let forced_idr_ms = runner.forced_idr_ms;

        let pipeline_stats = manager.stats(primary.id);
        let teardown_start = Instant::now();
        let unsubscribed = manager.unsubscribe("rustmote-bench-viewer", primary.id);
        let teardown_ms = teardown_start.elapsed().as_secs_f64() * 1000.0;
        let active_after = manager.active_monitors();
        let send_errors = quic.send_errors.load(Ordering::Relaxed);
        manager.shutdown();

        drop(pattern);
        drop(cursor);
        view.stop();
        pump();
        rt.block_on(quic.shutdown());

        let stats = pipeline_stats
            .ok_or_else(|| "pipeline produced no telemetry snapshot".to_owned())?;
        let viewport_final = viewport.metrics();

        // Fill the QUIC RTT stats from real probe samples for the window.
        let mut window = window;
        let mut quic_rtt_stats = stats_from_ms(&quic_rtt_samples);
        if quic_rtt_stats.samples == 0 {
            quic_rtt_stats = stats_from_ms(&[]);
        }
        let half_samples: Vec<f64> = quic_rtt_samples.iter().map(|v| v / 2.0).collect();
        window.quic_rtt_ms = quic_rtt_stats;
        window.quic_half_rtt_ms = stats_from_ms(&half_samples);

        let pipeline_report = pipeline_report(&stats);
        let composite_p50 = pipeline_report.capture_ms.p50_ms
            + pipeline_report.encode_ms.p50_ms
            + window.quic_half_rtt_ms.p50_ms
            + window.reassembly_ms.p50_ms
            + window.decode_ms.p50_ms
            + window.present_gpu_ms.p50_ms;
        let composite_p95 = pipeline_report.capture_ms.p95_ms
            + pipeline_report.encode_ms.p95_ms
            + window.quic_half_rtt_ms.p95_ms
            + window.reassembly_ms.p95_ms
            + window.decode_ms.p95_ms
            + window.present_gpu_ms.p95_ms;
        let modeled_wan_p95 = composite_p95 + args.wan_rtt_ms / 2.0;

        let hardware_encode = stats.encoder_kind == Some(EncoderKind::HardwareMft);
        let hardware_decode = decoder_kind == DecoderKind::MediaFoundationHw;
        let zero_copy_nsh_gpu = viewport_final.zero_copy_imported;
        let frames_rendered = window.frames_rendered > 0 && window.frames_decoded > 0;
        let quic_loopback = window.quic_rtt_ms.samples > 0
            && window.quic_one_way_ms.samples > 0
            && window.video_datagrams > 0
            && send_errors == 0;
        let cursor_separated = window.cursor_pos_datagrams > 0
            && window.video_datagrams > 0
            && stats.cursor_datagrams > 0;
        let lan_pass = composite_p95 < LAN_TARGET_P95_MS;
        let wan_pass = modeled_wan_p95 < WAN_TARGET_P95_MS;
        let idr_pass = forced_idr_ms.is_some_and(|ms| ms < 100.0);
        let teardown_pass = unsubscribed && active_after.is_empty() && teardown_ms < 100.0;
        let all_pass = hardware_encode
            && hardware_decode
            && zero_copy_nsh_gpu
            && frames_rendered
            && quic_loopback
            && cursor_separated
            && lan_pass
            && wan_pass
            && idr_pass
            && teardown_pass;

        let checks = Checks {
            hardware_encode,
            hardware_decode,
            zero_copy_nsh_gpu,
            frames_rendered,
            quic_loopback,
            cursor_separated,
            lan_p95_under_target: lan_pass,
            modeled_wan_p95_under_target: wan_pass,
            forced_idr_under_100ms: idr_pass,
            lazy_teardown_under_100ms: teardown_pass,
            all_pass,
        };
        let host = HostInfo {
            os: format!("{} {}", std::env::consts::OS, std::env::consts::ARCH),
            gpu_adapters,
            primary_monitor: format!(
                "{:?} '{}' {}x{}@({},{}) dpi={} refresh_mhz={}",
                primary.id,
                primary.name,
                primary.bounds_px.width,
                primary.bounds_px.height,
                primary.bounds_px.x,
                primary.bounds_px.y,
                primary.dpi_scale,
                primary.refresh_mhz
            ),
            sudovda_status: vdd_status,
            encoder: format!(
                "{} ({})",
                stats.encoder_name,
                stats
                    .encoder_kind
                    .map(|k| k.to_string())
                    .unwrap_or_else(|| "unknown".to_owned())
            ),
            decoder: format!("{} ({decoder_kind})", decoder_name),
        };
        let end_to_end = EndToEnd {
            internal_composite_p50_ms: composite_p50,
            internal_composite_p95_ms: composite_p95,
            modeled_wan_p95_ms: modeled_wan_p95,
            modeled_wan_note: format!(
                "Local loopback composite p95 + configured {:.1} ms one-way WAN delay; not a live WAN measurement",
                args.wan_rtt_ms / 2.0
            ),
            forced_idr_ms,
            lazy_teardown_ms: teardown_ms,
            lan_target_p95_ms: LAN_TARGET_P95_MS,
            wan_target_p95_ms: WAN_TARGET_P95_MS,
        };

        let report = Report {
            tool: format!("rustmote-bench {}", env!("CARGO_PKG_VERSION")),
            generated_at_unix_s: unix_now_s(),
            host,
            config: Config {
                seconds: args.seconds,
                width: args.width,
                height: args.height,
                fps: args.fps,
                bitrate_kbps: args.bitrate_kbps,
                wan_rtt_ms: args.wan_rtt_ms,
            },
            pipeline: pipeline_report,
            window: window.clone(),
            end_to_end,
            checks,
            android_device,
            notes: vec![
                "Internal pipeline telemetry only: capture/encode come from the host pipeline; QUIC RTT is measured on a real local iroh loopback; decode/present are measured on the viewer path.".to_owned(),
                "Composite latency sums per-stage percentiles (capture + encode + RTT/2 + reassembly + decode + GPU present) and excludes camera/display scanout; use a high-speed camera at the pattern window for glass-to-glass.".to_owned(),
                format!("send_errors={send_errors} present_timeouts={} decode_errors={} submit_errors={} empty_decode_calls={} flushes={}", window.present_timeouts, window.decode_errors, window.submit_errors, window.empty_decode_calls, window.flushes),
            ],
        };

        if let Some(path) = &args.report {
            if let Some(parent) = path.parent()
                && !parent.as_os_str().is_empty()
            {
                std::fs::create_dir_all(parent)
                    .map_err(|e| format!("create report directory: {e}"))?;
            }
            let json = serde_json::to_string_pretty(&report)
                .map_err(|e| format!("serialize report: {e}"))?;
            std::fs::write(path, json).map_err(|e| format!("write report: {e}"))?;
        }

        print_summary(&report);
        Ok(if report.checks.all_pass {
            ExitCode::SUCCESS
        } else {
            ExitCode::FAILURE
        })
    }

    fn pipeline_report(stats: &PipelineStatsSnapshot) -> PipelineReport {
        PipelineReport {
            state: format!("{:?}", stats.state),
            backend: stats
                .backend
                .map(|b| format!("{b:?}"))
                .unwrap_or_else(|| "none".to_owned()),
            encoder_kind: stats
                .encoder_kind
                .map(|k| k.to_string())
                .unwrap_or_else(|| "none".to_owned()),
            encoder_name: stats.encoder_name.clone(),
            width: stats.width,
            height: stats.height,
            source_width: stats.source_width,
            source_height: stats.source_height,
            frames_captured: stats.frames_captured,
            frames_encoded: stats.frames_encoded,
            idr_frames: stats.idr_frames,
            p_frames: stats.p_frames,
            frames_skipped_static: stats.frames_skipped_static,
            cursor_datagrams: stats.cursor_datagrams,
            capture_ms: Pct::from_latency(&stats.capture_ms),
            encode_ms: Pct::from_latency(&stats.encode_ms),
            last_error: stats.last_error.clone(),
        }
    }

    fn print_stats(label: &str, stats: &Stats) {
        println!(
            "  {label:<22} n={:<5} p50={:.3} p95={:.3} p99={:.3} max={:.3} ms",
            stats.samples, stats.p50_ms, stats.p95_ms, stats.p99_ms, stats.max_ms
        );
    }

    fn print_summary(report: &Report) {
        println!("=== RUSTMOTE LATENCY BENCHMARK ===");
        println!("host: {} | {}", report.host.os, report.host.primary_monitor);
        for adapter in &report.host.gpu_adapters {
            println!("  gpu: {adapter}");
        }
        println!(
            "encoder: {} | decoder: {} | SudoVDA: {}",
            report.host.encoder, report.host.decoder, report.host.sudovda_status
        );
        println!(
            "pipeline: state={} backend={} {}x{} (source {}x{}) captured={} encoded={} idr={} p={} static_skipped={} cursor_dgrams={}",
            report.pipeline.state,
            report.pipeline.backend,
            report.pipeline.width,
            report.pipeline.height,
            report.pipeline.source_width,
            report.pipeline.source_height,
            report.pipeline.frames_captured,
            report.pipeline.frames_encoded,
            report.pipeline.idr_frames,
            report.pipeline.p_frames,
            report.pipeline.frames_skipped_static,
            report.pipeline.cursor_datagrams
        );
        println!(
            "window: {:.2}s decoded={} rendered={} fps={:.1} video_dgrams={} cursor_pos={} cursor_shape={}",
            report.window.seconds,
            report.window.frames_decoded,
            report.window.frames_rendered,
            report.window.fps,
            report.window.video_datagrams,
            report.window.cursor_pos_datagrams,
            report.window.cursor_shape_datagrams
        );
        println!(
            "capture (pipeline):     n={} p50={:.3} p95={:.3} p99={:.3} ms",
            report.pipeline.capture_ms.samples,
            report.pipeline.capture_ms.p50_ms,
            report.pipeline.capture_ms.p95_ms,
            report.pipeline.capture_ms.p99_ms
        );
        println!(
            "encode  (pipeline):     n={} p50={:.3} p95={:.3} p99={:.3} ms",
            report.pipeline.encode_ms.samples,
            report.pipeline.encode_ms.p50_ms,
            report.pipeline.encode_ms.p95_ms,
            report.pipeline.encode_ms.p99_ms
        );
        print_stats("quic_rtt", &report.window.quic_rtt_ms);
        print_stats("quic_half_rtt", &report.window.quic_half_rtt_ms);
        print_stats("quic_media_one_way", &report.window.quic_one_way_ms);
        print_stats("reassembly_cpu", &report.window.reassembly_ms);
        print_stats("decode", &report.window.decode_ms);
        print_stats("present_gpu", &report.window.present_gpu_ms);
        println!(
            "composite internal: p50={:.3} ms p95={:.3} ms | modeled WAN p95={:.3} ms",
            report.end_to_end.internal_composite_p50_ms,
            report.end_to_end.internal_composite_p95_ms,
            report.end_to_end.modeled_wan_p95_ms
        );
        println!(
            "forced_idr={:?} ms | lazy_teardown={:.3} ms",
            report.end_to_end.forced_idr_ms.map(|v| (v * 1000.0).round() / 1000.0),
            report.end_to_end.lazy_teardown_ms
        );
        println!(
            "android: {} ({})",
            report.android_device.adb_status, report.android_device.note
        );
        for device in &report.android_device.devices {
            println!(
                "  device: {} {} (Android {} / API {}) {}",
                device.serial, device.model, device.android_release, device.sdk, device.size
            );
        }
        let c = &report.checks;
        println!(
            "checks: hw_encode={} hw_decode={} zero_copy={} frames={} quic={} cursor={} lan_p95={} wan_model_p95={} forced_idr={} teardown={} => {}",
            c.hardware_encode,
            c.hardware_decode,
            c.zero_copy_nsh_gpu,
            c.frames_rendered,
            c.quic_loopback,
            c.cursor_separated,
            c.lan_p95_under_target,
            c.modeled_wan_p95_under_target,
            c.forced_idr_under_100ms,
            c.lazy_teardown_under_100ms,
            if c.all_pass { "PASS" } else { "FAIL" }
        );
        if let Some(err) = &report.pipeline.last_error {
            println!("pipeline last_error: {err}");
        }
    }
}

#[cfg(target_os = "windows")]
fn main() -> std::process::ExitCode {
    win::main()
}

#[cfg(not(target_os = "windows"))]
fn main() {
    eprintln!("rustmote-bench only runs on Windows");
}
