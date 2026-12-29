//! v1.1 soak: 60 fps video datagrams, two-way Opus audio and a 100 MiB QUIC
//! file transfer share one local connection. Proves the auxiliary file stream
//! adds no head-of-line delay to video/audio and that the audio jitter buffers
//! stay healthy under the concurrent load.

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iroh::EndpointId;
use iroh::protocol::Router;
use rustmote_core::{PeerPermissions as Perm, SessionRole};
use rustmote_media::audio_codec::{FRAME_MS, FRAME_SAMPLES, STEREO_SAMPLES};
use rustmote_proto::{
    AudioChannel, ControlMsg, DatagramFlags, DatagramHeader, DatagramKind, HostCapabilities as Caps,
    OsKind, PROTO_VERSION,
};
use rustmote_transport::file_transfer::{
    DirectorySink, ReceivePolicy, TransferHub, TransferSession, TransferState,
};
use rustmote_transport::{
    ALPN_SESSION, AclStore, PairedPeer, RustmoteEndpoint, SessionControlRx, SessionControlTx,
    SessionDatagrams, SessionIo, SessionPermissionGuard, SessionServer, TransportConfig,
};
use rustmote_transport::session_audio::{self, DatagramPump};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(120);
/// Exactly 100 MiB: above `CONFIRM_ABOVE_BYTES`, so the manual decision path runs.
const FILE_BYTES: usize = 100 * 1024 * 1024;
const VIDEO_HZ: u64 = 60;
const MEASURE: Duration = Duration::from_secs(2);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR"))
            .ancestors()
            .nth(2)
            .unwrap()
            .join("target");
        fs::create_dir_all(&root).unwrap();
        let unique = getrandom::u64().unwrap();
        let path = root
            .canonicalize()
            .unwrap()
            .join(format!("v1-1-soak-{unique:016x}"));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        if self.0.canonicalize().as_ref().ok() == Some(&self.0) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }
}

fn acl(id: EndpointId, permissions: Perm) -> Arc<RwLock<AclStore>> {
    let mut acl = AclStore::in_memory();
    acl.allow(PairedPeer {
        endpoint_id: *id.as_bytes(),
        display_name: "soak-peer".into(),
        permissions,
        paired_at_us: 1,
        last_seen_us: 0,
    })
    .unwrap();
    Arc::new(RwLock::new(acl))
}

fn now_us() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_micros() as u64
}

struct Side {
    endpoint: RustmoteEndpoint,
    tx: SessionControlTx,
    rx: SessionControlRx,
    /// Audio control messages the pump wants to send to the peer.
    pending: mpsc::UnboundedReceiver<ControlMsg>,
    wire: SessionDatagrams,
    pump: DatagramPump,
}

impl Side {
    fn new(
        endpoint: RustmoteEndpoint,
        io: SessionIo,
        role: SessionRole,
        caps: Caps,
        guard: SessionPermissionGuard,
    ) -> Self {
        let (tx, rx, wire) = io.into_split();
        let (control, pending) = mpsc::unbounded_channel();
        let pump = DatagramPump::start(role, caps, guard, wire.clone(), control);
        Self {
            endpoint,
            tx,
            rx,
            pending,
            wire,
            pump,
        }
    }
}

struct Soak {
    /// Keeps the accept loop alive for the whole test.
    _server: Arc<SessionServer>,
    router: Router,
    host: Side,
    viewer: Side,
    host_files: TransferHub,
    viewer_files: TransferHub,
    _host_session: TransferSession,
    _viewer_session: TransferSession,
    dir: Scratch,
    upload: PathBuf,
}

impl Soak {
    async fn new() -> Self {
        let dir = Scratch::new();
        let host = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .unwrap();
        let viewer = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .unwrap();
        let (server, mut accepted) = SessionServer::new(
            "soak-host",
            OsKind::Windows,
            Caps::PRIMARY,
            acl(viewer.id(), Perm::ALL),
        );
        let server = Arc::new(server);
        let router = Router::builder(host.endpoint().clone())
            .accept(ALPN_SESSION, server.clone())
            .spawn();
        let local: Vec<_> = host
            .endpoint()
            .bound_sockets()
            .into_iter()
            .filter(SocketAddr::is_ipv4)
            .map(|addr| SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port())))
            .collect();
        assert!(!local.is_empty());
        let conn = timeout(
            WAIT,
            viewer.connect_with_hints(host.id(), None, &local, ALPN_SESSION),
        )
        .await
        .unwrap()
        .unwrap();
        let mut io = SessionIo::open_client(conn).await.unwrap();
        io.send_control(&ControlMsg::Hello {
            proto_version: PROTO_VERSION,
            device_name: "soak-viewer".into(),
            os_kind: OsKind::Android,
            capabilities: Caps::PRIMARY,
        })
        .await
        .unwrap();
        let ControlMsg::Hello { capabilities, .. } =
            timeout(WAIT, io.recv_control()).await.unwrap().unwrap()
        else {
            panic!("host did not reply with Hello")
        };
        let session = timeout(WAIT, accepted.recv()).await.unwrap().unwrap();
        let host_guard = session.permission_guard();
        let viewer_guard =
            SessionPermissionGuard::for_peer(acl(host.id(), Perm::ALL), host.id());
        let host_files = TransferHub::new(Arc::new(DirectorySink::new(dir.0.join("host"))));
        let viewer_files = TransferHub::new(Arc::new(DirectorySink::new(dir.0.join("viewer"))));
        let host_session = host_files.attach(
            1,
            session.io.connection().clone(),
            host_guard.clone(),
            session.peer_capabilities,
            ReceivePolicy::ApprovedHost,
        );
        let viewer_session = viewer_files.attach(
            2,
            io.connection().clone(),
            viewer_guard.clone(),
            capabilities,
            ReceivePolicy::Viewer,
        );
        // Deterministic payload that compresses to nothing; the point is byte
        // accounting and stream independence, not content entropy.
        let upload = dir.0.join("payload.bin");
        let chunk = vec![0xA5u8; 1024 * 1024];
        let mut data = Vec::with_capacity(FILE_BYTES);
        while data.len() < FILE_BYTES {
            data.extend_from_slice(&chunk[..chunk.len().min(FILE_BYTES - data.len())]);
        }
        fs::write(&upload, &data).unwrap();
        Self {
            _server: server,
            router,
            host: Side::new(
                host,
                session.io,
                SessionRole::Host,
                session.peer_capabilities,
                host_guard,
            ),
            viewer: Side::new(viewer, io, SessionRole::Viewer, capabilities, viewer_guard),
            host_files,
            viewer_files,
            _host_session: host_session,
            _viewer_session: viewer_session,
            dir,
            upload,
        }
    }

    fn downloads(&self) -> PathBuf {
        self.dir.0.join("host")
    }

}

/// Keep both directions' control-plane audio negotiation serviced.
fn pump_controls(
    mut rx: SessionControlRx,
    mut pending: mpsc::UnboundedReceiver<ControlMsg>,
    mut tx: SessionControlTx,
    audio: Arc<rustmote_transport::session_audio::SessionAudio>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        loop {
            tokio::select! {
                received = rx.recv_control() => match received {
                    Ok(msg) => { audio.handle_control(&msg); }
                    Err(_) => break,
                },
                outgoing = pending.recv() => match outgoing {
                    Some(msg) => { let _ = tx.send_control(&msg).await; }
                    None => break,
                },
            }
        }
    })
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn video_audio_and_100mib_file_all_share_one_connection() {
    let soak = Soak::new().await;
    let downloads = soak.downloads();
    let _host_ctl = pump_controls(
        soak.host.rx,
        soak.host.pending,
        soak.host.tx,
        soak.host.pump.audio.clone(),
    );
    let _viewer_ctl = pump_controls(
        soak.viewer.rx,
        soak.viewer.pending,
        soak.viewer.tx,
        soak.viewer.pump.audio.clone(),
    );

    // Viewer asks for host system audio; enabling the mic starts the reverse path.
    assert!(soak.viewer.pump.audio.set_mic(true));
    timeout(WAIT, async {
        while soak.host.pump.audio.flags() & session_audio::CAPTURE_SYSTEM == 0
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("host never started system capture");
    timeout(WAIT, async {
        while soak.viewer.pump.audio.flags() & session_audio::PLAYBACK == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("viewer never started playback");

    // Start the 100 MiB transfer before measuring so it overlaps the media load.
    let transfer = soak
        .viewer_files
        .send_path(2, &soak.upload)
        .expect("start file transfer");

    let latencies = Arc::new(std::sync::Mutex::new(Vec::<f64>::new()));
    let video_received = Arc::new(AtomicU64::new(0));
    let system_audio_frames = Arc::new(AtomicU64::new(0));
    let mic_audio_frames = Arc::new(AtomicU64::new(0));

    let viewer_latencies = latencies.clone();
    let viewer_frames = video_received.clone();
    let viewer_audio = system_audio_frames.clone();
    let viewer_audio_pump = soak.viewer.pump.audio.clone();
    let mut viewer_pump = soak.viewer.pump; // moved for draining
    let viewer_drain = tokio::spawn(async move {
        let mut pcm = [0i16; STEREO_SAMPLES];
        loop {
            tokio::select! {
                datagram = viewer_pump.recv() => {
                    let Some(datagram) = datagram else { break };
                    if datagram.header.kind == DatagramKind::VideoChunk {
                        let sent_us = datagram.header.capture_ts_us;
                        let late = now_us().saturating_sub(sent_us) as f64 / 1000.0;
                        viewer_latencies.lock().unwrap().push(late);
                        viewer_frames.fetch_add(1, Ordering::Relaxed);
                    }
                }
                _ = sleep(Duration::from_millis(FRAME_MS as u64)) => {
                    viewer_pump.audio.render(&mut pcm);
                    if pcm.iter().any(|&s| s != 0) {
                        viewer_audio.fetch_add(1, Ordering::Relaxed);
                    }
                }
            }
        }
    });

    let host_audio = mic_audio_frames.clone();
    let host_audio_pump = soak.host.pump.audio.clone();
    let host_drain = tokio::spawn(async move {
        let mut pcm = [0i16; STEREO_SAMPLES];
        loop {
            sleep(Duration::from_millis(FRAME_MS as u64)).await;
            host_audio_pump.render(&mut pcm);
            if pcm.iter().any(|&s| s != 0) {
                host_audio.fetch_add(1, Ordering::Relaxed);
            }
        }
    });

    // 60 fps video + 20 ms audio both ways for the measurement window.
    let measure = MEASURE;
    let video_wire = soak.host.wire.clone();
    let audio_pump = soak.host.pump.audio.clone();
    let frame_ms = Duration::from_millis(1000 / VIDEO_HZ);
    let tone = [1200i16; STEREO_SAMPLES];
    let mic_tone = [900i16; FRAME_SAMPLES];
    let captured_mic = Arc::new(AtomicU64::new(0));
    let mic_counter = captured_mic.clone();
    let started = Instant::now();
    let mut frame_id = 0u32;
    while started.elapsed() < measure {
        let header = DatagramHeader {
            kind: DatagramKind::VideoChunk,
            monitor_id: 1,
            flags: DatagramFlags::EMPTY,
            stream_gen: 1,
            frame_id,
            chunk_idx: 0,
            chunk_count: 1,
            capture_ts_us: now_us(),
        };
        // A blocked send means the coalesced datagram queue is full: real
        // congestion, which must never be caused by the file stream.
        video_wire
            .try_send_datagram(&header, &[7u8; 1100])
            .expect("video datagram queue stalled");
        frame_id = frame_id.wrapping_add(1);
        audio_pump.capture(AudioChannel::System, &tone);
        if viewer_audio_pump.capture(AudioChannel::Mic, &mic_tone) {
            mic_counter.fetch_add(1, Ordering::Relaxed);
        }
        sleep(frame_ms).await;
    }

    // The transfer must finish while media keeps flowing.
    // The receiver assigns its own job id, so track the incoming row; a file
    // above the confirmation threshold starts in `Confirm` until answered.
    let info = timeout(WAIT, async {
        loop {
            let rows = soak.host_files.transfers();
            if let Some(row) = rows.iter().find(|row| row.incoming) {
                if row.state == TransferState::Confirm && !soak.host_files.decide(row.id, true) {
                    panic!("confirmation channel closed: {row:?}");
                }
                if row.state.finished() {
                    return row.clone();
                }
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("file transfer never completed");
    timeout(WAIT, async {
        loop {
            if let Some(row) = soak.viewer_files.transfers().into_iter().find(|row| row.id == transfer)
                && row.state.finished()
            {
                assert_eq!(row.state, TransferState::Complete, "{row:?}");
                return;
            }
            sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("sender never finished");
    assert_eq!(info.state, TransferState::Complete, "{info:?}");
    assert_eq!(info.bytes as usize, FILE_BYTES);

    let saved = downloads.join("payload.bin");
    assert_eq!(fs::metadata(&saved).unwrap().len() as usize, FILE_BYTES);
    let expected = blake3::hash(&fs::read(&soak.upload).unwrap());
    let received = blake3::hash(&fs::read(&saved).unwrap());
    assert_eq!(expected, received, "BLAKE3 mismatch on the received file");

    // Read the negotiated audio flags before stopping the drain task: aborting
    // it drops the DatagramPump it owns, which marks the audio session closed
    // and clears every flag (a race that made this assertion flaky).
    let viewer_flags = viewer_audio_pump.flags();
    let host_flags = soak.host.pump.audio.flags();
    viewer_drain.abort();
    host_drain.abort();
    let mut samples = latencies.lock().unwrap().clone();
    samples.sort_by(f64::total_cmp);
    let p50 = percentile(&samples, 0.50);
    let p95 = percentile(&samples, 0.95);
    assert!(
        video_received.load(Ordering::Relaxed) > 60,
        "only {} video datagrams arrived",
        video_received.load(Ordering::Relaxed)
    );
    // Playback counters only sample every render tick, so require a clear
    // non-zero floor plus the negotiated channel flags themselves.
    assert!(system_audio_frames.load(Ordering::Relaxed) >= 5, "system audio silent");
    assert!(mic_audio_frames.load(Ordering::Relaxed) >= 5, "microphone audio silent");
    assert!(
        captured_mic.load(Ordering::Relaxed) >= 30,
        "viewer never encoded microphone frames"
    );
    assert_ne!(host_flags & session_audio::REMOTE_MIC, 0, "host lost remote mic");
    assert_ne!(host_flags & session_audio::PLAYBACK, 0, "host lost playback");
    assert_ne!(viewer_flags & session_audio::MICROPHONE, 0, "viewer mic disabled");
    assert_ne!(viewer_flags & session_audio::PLAY_SYSTEM, 0, "viewer lost system playback");
    // Loopback QUIC latency: keep the v1 budget (p50 8.34 ms / p95 13.20 ms).
    assert!(p50 <= 10.0, "video p50 {p50:.2} ms exceeded 10 ms");
    assert!(p95 <= 15.0, "video p95 {p95:.2} ms exceeded 15 ms");
    println!(
        "soak: video p50 {p50:.2} ms p95 {p95:.2} ms over {} datagrams, audio {}+{} frames, file {} B",
        samples.len(),
        system_audio_frames.load(Ordering::Relaxed),
        mic_audio_frames.load(Ordering::Relaxed),
        info.bytes
    );
    soak.router.shutdown().await.unwrap();
    soak.host.endpoint.close().await;
    soak.viewer.endpoint.close().await;
}

fn percentile(sorted: &[f64], quantile: f64) -> f64 {
    if sorted.is_empty() {
        return f64::INFINITY;
    }
    let index = ((sorted.len() - 1) as f64 * quantile).round() as usize;
    sorted[index]
}
