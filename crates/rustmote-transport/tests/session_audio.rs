//! Hardware-independent negotiation, Opus and live ACL checks over local QUIC.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use bytes::Bytes;
use iroh::EndpointId;
use iroh::protocol::Router;
use rustmote_core::{PeerPermissions as Perm, SessionRole};
use rustmote_media::audio_codec::{
    AudioEncoder, FRAME_MS, FRAME_SAMPLES, SAMPLE_RATE, STEREO_SAMPLES,
};
use rustmote_media::audio_packet::AudioPacket;
use rustmote_proto::{
    AudioChannel,
    AudioChannel::{Mic, System},
    ControlMsg, DatagramFlags, DatagramHeader, DatagramKind, HostCapabilities as Caps, OsKind,
    PROTO_VERSION,
};
use rustmote_transport::session_audio::{
    AVAILABLE, CAPTURE_SYSTEM, DatagramPump, HOST, MICROPHONE, PLAYBACK, REMOTE_MIC, SPEAKER,
};
use rustmote_transport::{
    ALPN_SESSION, AclStore, PairedPeer, RustmoteEndpoint, SessionControlRx, SessionControlTx,
    SessionDatagrams, SessionIo, SessionPermissionGuard, SessionServer, TransportConfig,
};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(8);
const FRAME: Duration = Duration::from_millis(FRAME_MS as u64);
const START: ControlMsg = ControlMsg::AudioStart {
    channel: System,
    sample_rate_hz: SAMPLE_RATE,
    channels: 2,
};

fn state(channel: AudioChannel, active: bool) -> ControlMsg {
    ControlMsg::AudioState { channel, active }
}

fn acl(id: EndpointId, permissions: Perm) -> Arc<RwLock<AclStore>> {
    let mut acl = AclStore::in_memory();
    acl.allow(PairedPeer {
        endpoint_id: *id.as_bytes(),
        display_name: "peer".into(),
        permissions,
        paired_at_us: 1,
        last_seen_us: 0,
    })
    .unwrap();
    Arc::new(RwLock::new(acl))
}

struct Side {
    endpoint: RustmoteEndpoint,
    tx: SessionControlTx,
    rx: SessionControlRx,
    wire: SessionDatagrams,
    pending: mpsc::UnboundedReceiver<ControlMsg>,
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
            wire,
            pending,
            pump,
        }
    }

    async fn deliver(&mut self, to: &mut Self, msg: ControlMsg) {
        self.tx.send_control(&msg).await.unwrap();
        let received = timeout(WAIT, to.rx.recv_control()).await.unwrap().unwrap();
        assert_eq!(received, msg);
        assert!(to.pump.audio.handle_control(&received));
    }

    async fn forward(&mut self, to: &mut Self, expected: ControlMsg) {
        let message = timeout(WAIT, self.pending.recv()).await.unwrap().unwrap();
        assert_eq!(message, expected);
        self.deliver(to, message).await;
    }

    fn assert_blocked(&self) {
        let audio = &self.pump.audio;
        assert_eq!(audio.flags() & !HOST, 0);
        assert!(!audio.set_mic(true));
        assert!(!audio.set_speaker(true));
        assert!(!audio.capture(Mic, &[1; FRAME_SAMPLES]));
        assert!(!audio.capture(System, &[1; STEREO_SAMPLES]));
        let mut out = [1; STEREO_SAMPLES];
        audio.render(&mut out);
        assert!(out.iter().all(|&s| s == 0));
    }
}

struct Pair {
    server: Arc<SessionServer>,
    router: Router,
    host: Side,
    viewer: Side,
}

impl Pair {
    async fn new(caps: Caps, host_grant: Perm, viewer_grant: Perm) -> Self {
        let host = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .unwrap();
        let viewer = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .unwrap();
        let (server, mut accepted) =
            SessionServer::new("host", OsKind::Windows, caps, acl(viewer.id(), host_grant));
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
            device_name: "viewer".into(),
            os_kind: OsKind::Android,
            capabilities: caps,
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
            SessionPermissionGuard::for_peer(acl(host.id(), viewer_grant), host.id());
        Self {
            server,
            router,
            host: Side::new(
                host,
                session.io,
                SessionRole::Host,
                session.peer_capabilities,
                host_guard,
            ),
            viewer: Side::new(viewer, io, SessionRole::Viewer, capabilities, viewer_guard),
        }
    }

    async fn start(&mut self) {
        assert_eq!(self.host.pump.audio.flags(), HOST | AVAILABLE | SPEAKER);
        assert_eq!(self.viewer.pump.audio.flags() & MICROPHONE, 0);
        self.viewer.forward(&mut self.host, START).await;
        assert_ne!(self.host.pump.audio.flags() & CAPTURE_SYSTEM, 0);
        assert_ne!(self.viewer.pump.audio.flags() & PLAYBACK, 0);
        assert!(self.host.pending.is_empty());
        assert!(self.viewer.pending.is_empty());
    }

    async fn close(self) {
        self.router.shutdown().await.unwrap();
        self.host.endpoint.close().await;
        self.viewer.endpoint.close().await;
    }
}

#[tokio::test]
async fn old_and_secondary_connections_emit_no_audio_controls() {
    for caps in [Caps::from_bits(0x1f), Caps::empty()] {
        let mut pair = Pair::new(caps, Perm::ALL, Perm::ALL).await;
        for side in [&mut pair.host, &mut pair.viewer] {
            assert!(!side.pump.audio.supported());
            side.pump.audio.handle_control(&START);
            side.assert_blocked();
            assert!(matches!(
                side.pending.try_recv(),
                Err(mpsc::error::TryRecvError::Empty)
            ));
        }
        pair.close().await;
    }
}

#[tokio::test]
async fn either_peer_can_withhold_audio_despite_remote_capabilities() {
    for host_denied in [true, false] {
        let (left, right) = if host_denied {
            (Perm::DEFAULT_PAIRED, Perm::ALL)
        } else {
            (Perm::ALL, Perm::DEFAULT_PAIRED)
        };
        let mut pair = Pair::new(Caps::PRIMARY, left, right).await;
        let (blocked, remote) = if host_denied {
            (&mut pair.host, &mut pair.viewer)
        } else {
            (&mut pair.viewer, &mut pair.host)
        };
        remote.deliver(blocked, START).await;
        remote.deliver(blocked, state(Mic, true)).await;
        blocked.assert_blocked();
        assert!(blocked.pending.try_recv().is_err());
        pair.close().await;
    }
}

#[tokio::test]
async fn malformed_datagrams_do_not_kill_video_or_the_control_stream() {
    let mut pair = Pair::new(Caps::PRIMARY, Perm::ALL, Perm::ALL).await;
    let wire = &pair.host.wire;
    wire.connection()
        .send_datagram(Bytes::from_static(&[5, 0]))
        .unwrap();
    let mut bad_flags = [0u8; 21];
    bad_flags[0] = 5;
    bad_flags[2] = 0x80;
    bad_flags[10] = 1;
    wire.connection()
        .send_datagram(Bytes::copy_from_slice(&bad_flags))
        .unwrap();
    let video = DatagramHeader {
        kind: DatagramKind::VideoChunk,
        flags: DatagramFlags::EMPTY,
        monitor_id: 1,
        stream_gen: 1,
        frame_id: 42,
        chunk_idx: 0,
        chunk_count: 1,
        capture_ts_us: 1,
    };
    wire.try_send_datagram(&video, b"video").unwrap();
    let received = timeout(WAIT, pair.viewer.pump.recv())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(received.header, video);
    assert_eq!(received.payload.as_ref(), b"video");
    pair.start().await;
    pair.close().await;
}

fn tone<const SIZE: usize>(hz: f32) -> [i16; SIZE] {
    std::array::from_fn(|i| {
        let index = i / (SIZE / FRAME_SAMPLES);
        let phase = std::f32::consts::TAU * hz * index as f32 / SAMPLE_RATE as f32;
        (phase.sin() * 7000.) as i16
    })
}

/// Single-bin amplitude, insensitive to the Opus algorithmic delay.
fn amplitude(stereo: &[i16; STEREO_SAMPLES], hz: f32) -> f32 {
    let (mut re, mut im) = (0., 0.);
    for (index, &s) in stereo.iter().step_by(2).enumerate() {
        let phase = std::f32::consts::TAU * hz * index as f32 / SAMPLE_RATE as f32;
        re += f32::from(s) * phase.cos();
        im += f32::from(s) * phase.sin();
    }
    2. * re.hypot(im) / FRAME_SAMPLES as f32
}

#[tokio::test]
async fn only_local_unmute_transmits_voice_and_live_revocation_stops_both_channels() {
    let mut pair = Pair::new(Caps::PRIMARY, Perm::ALL, Perm::ALL).await;
    pair.start().await;
    let host = &mut pair.host;
    let viewer = &mut pair.viewer;
    for msg in [
        ControlMsg::AudioStart {
            channel: Mic,
            sample_rate_hz: SAMPLE_RATE,
            channels: 1,
        },
        state(Mic, true),
        ControlMsg::AudioStop { channel: Mic },
        state(Mic, false),
    ] {
        host.deliver(viewer, msg.clone()).await;
        viewer.deliver(host, msg).await;
        for audio in [&host.pump.audio, &viewer.pump.audio] {
            assert_eq!(audio.flags() & MICROPHONE, 0);
            assert!(!audio.capture(Mic, &[1; FRAME_SAMPLES]));
        }
    }
    assert!(host.pump.audio.set_mic(true));
    host.forward(viewer, state(Mic, true)).await;
    assert!(viewer.pump.audio.set_mic(true));
    viewer.forward(host, state(Mic, true)).await;
    let stereo = tone::<STEREO_SAMPLES>(500.);
    let host_voice = tone::<FRAME_SAMPLES>(1200.);
    let viewer_voice = tone::<FRAME_SAMPLES>(850.);
    assert!(!viewer.pump.audio.capture(System, &stereo));
    // Real device cadence, without relying on a fixed scheduler delay or
    // expecting the very first packet to survive jitter-buffer prefill.
    timeout(WAIT, async {
        loop {
            assert!(host.pump.audio.capture(System, &stereo));
            assert!(host.pump.audio.capture(Mic, &host_voice));
            assert!(viewer.pump.audio.capture(Mic, &viewer_voice));
            sleep(FRAME).await;
            let mut host_out = [0; STEREO_SAMPLES];
            let mut viewer_out = [0; STEREO_SAMPLES];
            host.pump.audio.render(&mut host_out);
            viewer.pump.audio.render(&mut viewer_out);
            if amplitude(&host_out, 850.) > 1000.
                && amplitude(&viewer_out, 500.) > 1000.
                && amplitude(&viewer_out, 1200.) > 1000.
            {
                break;
            }
        }
    })
    .await
    .expect("both peers must hear each other and the viewer must also hear system audio");

    assert!(viewer.pump.audio.set_speaker(false));
    viewer
        .forward(host, ControlMsg::AudioStop { channel: System })
        .await;
    assert!(!host.pump.audio.capture(System, &stereo));
    assert_eq!(viewer.pump.audio.flags() & PLAYBACK, 0);
    host.deliver(viewer, state(System, true)).await;
    assert_eq!(viewer.pump.audio.flags() & PLAYBACK, 0);
    assert!(viewer.pending.is_empty());
    assert!(viewer.pump.audio.set_speaker(true));
    viewer.forward(host, START).await;
    assert!(host.pump.audio.capture(System, &stereo));
    assert!(
        pair.server
            .set_permissions(&viewer.endpoint.id(), Perm::DEFAULT_PAIRED)
            .unwrap()
    );
    host.assert_blocked();
    host.forward(viewer, state(Mic, false)).await;
    host.forward(viewer, state(System, false)).await;
    assert_eq!(viewer.pump.audio.flags() & (REMOTE_MIC | PLAYBACK), 0);
    assert!(
        pair.server
            .set_permissions(&viewer.endpoint.id(), Perm::ALL)
            .unwrap()
    );
    host.forward(viewer, state(System, true)).await;
    viewer.forward(host, START).await;
    assert_eq!(host.pump.audio.flags() & MICROPHONE, 0);
    pair.close().await;
}

#[tokio::test(flavor = "current_thread")]
async fn coalesced_revoke_and_regrant_require_a_fresh_local_unmute() {
    let mut pair = Pair::new(Caps::PRIMARY, Perm::ALL, Perm::ALL).await;
    pair.start().await;
    let host = &mut pair.host;
    let viewer = &mut pair.viewer;
    let id = viewer.endpoint.id();
    assert!(host.pump.audio.set_mic(true));
    host.forward(viewer, state(Mic, true)).await;
    assert!(host.pump.audio.capture(Mic, &[1; FRAME_SAMPLES]));

    // No await on this single-threaded runtime until after both changes.
    // The pump sees only the final grant, but the old lease must be dead.
    assert!(
        pair.server
            .set_permissions(&id, Perm::DEFAULT_PAIRED)
            .unwrap()
    );
    assert!(pair.server.set_permissions(&id, Perm::ALL).unwrap());
    host.assert_blocked();
    for (channel, active) in [(Mic, false), (System, false), (System, true)] {
        host.forward(viewer, state(channel, active)).await;
    }
    viewer.forward(host, START).await;
    assert_ne!(host.pump.audio.flags() & CAPTURE_SYSTEM, 0);
    assert_eq!(host.pump.audio.flags() & MICROPHONE, 0);
    assert!(!host.pump.audio.capture(Mic, &[1; FRAME_SAMPLES]));
    assert!(host.pump.audio.set_mic(true));
    host.forward(viewer, state(Mic, true)).await;
    assert!(host.pump.audio.capture(Mic, &[1; FRAME_SAMPLES]));
    assert!(host.pump.audio.set_mic(false));
    host.forward(viewer, state(Mic, false)).await;
    assert!(!host.pump.audio.capture(Mic, &[1; FRAME_SAMPLES]));
    assert_eq!(viewer.pump.audio.flags() & REMOTE_MIC, 0);
    pair.close().await;
}

#[tokio::test]
async fn microphone_playback_does_not_admit_unnegotiated_system_frames() {
    for caps in [Caps::AUDIO_MIC, Caps::PRIMARY] {
        let mut pair = Pair::new(caps, Perm::ALL, Perm::ALL).await;
        if caps == Caps::PRIMARY {
            pair.start().await;
            pair.host
                .deliver(&mut pair.viewer, state(System, false))
                .await;
        } else {
            assert!(pair.viewer.pending.is_empty());
            pair.viewer.deliver(&mut pair.host, START).await;
            assert_eq!(pair.host.pump.audio.flags() & CAPTURE_SYSTEM, 0);
        }
        assert!(pair.host.pump.audio.set_mic(true));
        pair.host.forward(&mut pair.viewer, state(Mic, true)).await;
        assert_ne!(pair.viewer.pump.audio.flags() & PLAYBACK, 0);

        // Deliver valid Opus datagrams as if a packet had arrived late after
        // System(false), or the sender had ignored mic-only negotiation.
        let mut encoder = AudioEncoder::new(System).unwrap();
        let system = tone::<STEREO_SAMPLES>(500.);
        let voice = tone::<FRAME_SAMPLES>(1200.);
        timeout(WAIT, async {
            let mut heard = 0;
            for seq in 0.. {
                let header =
                    AudioPacket::header(System, 0, seq, u64::from(seq) * FRAME.as_micros() as u64);
                pair.host
                    .wire
                    .try_send_datagram(&header, encoder.encode(&system).unwrap())
                    .unwrap();
                assert!(pair.host.pump.audio.capture(Mic, &voice));
                sleep(FRAME).await;
                let mut out = [0; STEREO_SAMPLES];
                pair.viewer.pump.audio.render(&mut out);
                assert!(
                    amplitude(&out, 500.) < 1000.,
                    "system audio leaked with {caps:?}"
                );
                if amplitude(&out, 1200.) > 1000. {
                    heard += 1;
                    if heard == 3 {
                        break;
                    }
                }
            }
        })
        .await
        .expect("viewer should still hear microphone audio");
        pair.close().await;
    }
}
