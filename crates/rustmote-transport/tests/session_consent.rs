//! Local-only QUIC checks for interactive authorization and v1 compatibility.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use iroh::endpoint::{ConnectionError, VarInt};
use iroh::protocol::Router;
use iroh::{SecretKey, TransportAddr};
use rustmote_core::PeerPermissions as Perm;
use rustmote_proto::{AudioChannel, ControlMsg, HostCapabilities as Caps, InputEvent, OsKind};
use rustmote_transport::session::{CLOSE_DECLINED, CLOSE_REVOKED, SESSION_CONSENT_TIMEOUT};
use rustmote_transport::{
    ALPN_SESSION, AcceptedSession, AclStore, MemorySecretStore, PairedPeer, QrPairingPayload,
    RelayConfig, RustmoteEndpoint, SessionConsentRequest, SessionIo, SessionServer,
    TransportConfig, TransportError,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_secs(8);
const V1: Caps = Caps::from_bits(0x1f);

struct Pair {
    host: RustmoteEndpoint,
    viewer: RustmoteEndpoint,
    server: Arc<SessionServer>,
    requests: mpsc::Receiver<SessionConsentRequest>,
    accepted: mpsc::Receiver<AcceptedSession>,
    router: Router,
}

async fn local_endpoint() -> RustmoteEndpoint {
    RustmoteEndpoint::bind(TransportConfig::lan_only(None))
        .await
        .unwrap()
}

async fn next<T>(rx: &mut mpsc::Receiver<T>) -> T {
    timeout(WAIT, rx.recv()).await.unwrap().unwrap()
}

impl Pair {
    async fn new(permissions: Perm, host_caps: Caps) -> Self {
        let host = local_endpoint().await;
        let viewer = local_endpoint().await;
        let mut acl = AclStore::in_memory();
        acl.allow(PairedPeer {
            endpoint_id: *viewer.id().as_bytes(),
            display_name: "Trusted name".into(),
            permissions,
            paired_at_us: 1,
            last_seen_us: 0,
        })
        .unwrap();
        let (server, accepted) = SessionServer::new(
            "Host",
            OsKind::Windows,
            host_caps,
            Arc::new(RwLock::new(acl)),
        );
        let (tx, requests) = mpsc::channel(4);
        let server = Arc::new(server.with_consent(tx));
        let router = Router::builder(host.endpoint().clone())
            .accept(ALPN_SESSION, server.clone())
            .spawn();
        Self {
            host,
            viewer,
            server,
            requests,
            accepted,
            router,
        }
    }

    async fn connect(&self, capabilities: Caps) -> (SessionIo, Caps) {
        let sockets: Vec<SocketAddr> = self
            .host
            .endpoint()
            .bound_sockets()
            .into_iter()
            .filter(SocketAddr::is_ipv4)
            .map(|addr| (Ipv4Addr::LOCALHOST, addr.port()).into())
            .collect();
        assert!(!sockets.is_empty());
        let conn = timeout(
            WAIT,
            self.viewer
                .connect_with_hints(self.host.id(), None, &sockets, ALPN_SESSION),
        )
        .await
        .unwrap()
        .unwrap();
        let mut io = SessionIo::open_client(conn).await.unwrap();
        io.send_control(&ControlMsg::Hello {
            proto_version: 1,
            device_name: "Untrusted name from Hello".into(),
            os_kind: OsKind::Android,
            capabilities,
        })
        .await
        .unwrap();
        let ControlMsg::Hello {
            proto_version: 1,
            capabilities,
            ..
        } = timeout(WAIT, io.recv_control()).await.unwrap().unwrap()
        else {
            panic!("expected a v1 Hello before consent");
        };
        (io, capabilities)
    }

    fn assert_inactive(&mut self) {
        assert_eq!(self.server.active_connection_count(&self.viewer.id()), 0);
        assert!(matches!(
            self.accepted.try_recv(),
            Err(mpsc::error::TryRecvError::Empty)
        ));
    }

    async fn shutdown(self) {
        self.router.shutdown().await.unwrap();
        self.host.close().await;
        self.viewer.close().await;
    }
}

async fn close_code(io: &SessionIo) -> VarInt {
    match io.connection().closed().await {
        ConnectionError::ApplicationClosed(reason) => reason.error_code,
        other => panic!("expected an application close, got {other:?}"),
    }
}

#[tokio::test]
async fn v1_viewer_can_wait_for_consent_without_replaying_input_or_clipboard() {
    let mut pair = Pair::new(Perm::DEFAULT_PAIRED, V1.union(Caps::PRIMARY)).await;
    let (mut io, host_caps) = pair.connect(V1).await;
    assert_eq!(host_caps.bits() & 0x1f, V1.bits());
    let prompt = next(&mut pair.requests).await;
    assert!(prompt.peer.matches(&pair.viewer.id()));
    assert_eq!(prompt.peer.display_name, "Trusted name");
    let select = ControlMsg::SelectMonitor {
        monitor_id: 1,
        max_width: 1920,
        max_height: 1080,
        target_fps: 60,
    };
    for msg in [
        ControlMsg::InputBatch {
            seq: 1,
            events: vec![InputEvent::Scroll { dx: 0., dy: 1. }],
        },
        select.clone(),
        ControlMsg::ClipboardText {
            seq: 2,
            utf8: "must not be delivered".into(),
        },
        ControlMsg::Heartbeat { ts_us: 3 },
    ] {
        io.send_control(&msg).await.unwrap();
    }
    // The ack is an ordering barrier: the host processed all earlier frames.
    assert_eq!(
        timeout(WAIT, io.recv_control()).await.unwrap().unwrap(),
        ControlMsg::HeartbeatAck { echo_ts_us: 3 }
    );
    pair.assert_inactive();
    prompt.respond.send(true).unwrap();
    let mut session = next(&mut pair.accepted).await;
    assert!(session.state.is_active());
    assert_eq!(session.peer_capabilities, V1);
    assert_eq!(session.peer_capabilities.bits() & Caps::PRIMARY.bits(), 0);
    assert!(!session.has_permission(Perm::AUDIO));
    assert!(!session.has_permission(Perm::FILE_TRANSFER));
    let after = ControlMsg::Heartbeat { ts_us: 4 };
    io.send_control(&after).await.unwrap();
    for expected in [select, after] {
        assert_eq!(
            timeout(WAIT, session.io.recv_control())
                .await
                .unwrap()
                .unwrap(),
            expected
        );
    }
    pair.shutdown().await;
}

#[tokio::test]
async fn unanswered_and_declined_sessions_never_activate() {
    let mut pair = Pair::new(Perm::DEFAULT_PAIRED, V1).await;
    for decline in [true, false] {
        let (io, _) = pair.connect(Caps::PRIMARY).await;
        let prompt = next(&mut pair.requests).await;
        if decline {
            prompt.respond.send(false).unwrap();
        } else {
            drop(prompt);
        }
        assert_eq!(
            timeout(WAIT, close_code(&io)).await.unwrap(),
            VarInt::from_u32(CLOSE_DECLINED)
        );
        pair.assert_inactive();
    }
    pair.shutdown().await;
}

#[tokio::test]
async fn consent_expires_independently_of_the_hello_deadline() {
    let mut pair = Pair::new(Perm::DEFAULT_PAIRED, V1).await;
    let (io, _) = pair.connect(V1).await;
    let prompt = next(&mut pair.requests).await;
    assert_eq!(SESSION_CONSENT_TIMEOUT, Duration::from_secs(30));
    let code = timeout(SESSION_CONSENT_TIMEOUT + WAIT, close_code(&io))
        .await
        .unwrap();
    assert_eq!(code, VarInt::from_u32(CLOSE_DECLINED));
    assert!(Instant::now() >= prompt.expires_at);
    assert!(prompt.respond.send(true).is_err());
    pair.assert_inactive();
    pair.shutdown().await;
}

#[tokio::test]
async fn revocation_dismisses_a_pending_prompt() {
    let mut pair = Pair::new(Perm::DEFAULT_PAIRED, V1).await;
    let (io, _) = pair.connect(Caps::PRIMARY).await;
    let prompt = next(&mut pair.requests).await;
    assert!(pair.server.revoke_peer(&pair.viewer.id()).unwrap());
    timeout(WAIT, close_code(&io)).await.unwrap();
    assert!(prompt.respond.send(true).is_err());
    pair.assert_inactive();
    pair.shutdown().await;
}

#[tokio::test]
async fn unattended_does_not_grant_media_and_permission_edits_apply_to_live_sessions() {
    let mut pair = Pair::new(Perm::DEFAULT_PAIRED | Perm::UNATTENDED, V1).await;
    let peer = pair.viewer.id();
    let (io, host_caps) = pair.connect(Caps::PRIMARY).await;
    assert_eq!(host_caps, V1);
    let session = next(&mut pair.accepted).await;
    assert_eq!(session.peer_capabilities.bits(), 0xe0);
    assert!(pair.requests.try_recv().is_err());
    let guard = session.permission_guard();
    let _streams = session.io.into_split();
    let mut changed = guard.changes();
    let audio = ControlMsg::AudioStart {
        channel: AudioChannel::System,
        sample_rate_hz: 48_000,
        channels: 2,
    };
    assert!(guard.check_control_permission(&audio).is_err());
    assert!(!guard.has_permission(Perm::FILE_TRANSFER));
    let grant = Perm::DEFAULT_PAIRED | Perm::AUDIO | Perm::FILE_TRANSFER;
    assert!(pair.server.set_permissions(&peer, grant).unwrap());
    timeout(WAIT, changed.changed()).await.unwrap().unwrap();
    assert!(guard.check_control_permission(&audio).is_ok());
    assert!(guard.has_permission(Perm::FILE_TRANSFER));

    // Removing UNATTENDED affects the next connection, not the existing one.
    let (next_io, _) = pair.connect(Caps::PRIMARY).await;
    let prompt = next(&mut pair.requests).await;
    assert_eq!(pair.server.active_connection_count(&peer), 1);
    assert!(
        pair.server
            .set_permissions(&peer, Perm::DEFAULT_PAIRED)
            .unwrap()
    );
    prompt.respond.send(true).unwrap();
    let second = next(&mut pair.accepted).await;
    assert_eq!(second.state.permissions(), Perm::DEFAULT_PAIRED);
    assert!(!guard.has_permission(Perm::FILE_TRANSFER));
    assert!(guard.check_control_permission(&audio).is_err());

    assert!(pair.server.revoke_peer(&peer).unwrap());
    for connection in [&io, &next_io] {
        assert_eq!(
            timeout(WAIT, close_code(connection)).await.unwrap(),
            VarInt::from_u32(CLOSE_REVOKED)
        );
    }
    assert!(guard.current_permissions().is_none());
    pair.assert_inactive();
    pair.shutdown().await;
}

#[tokio::test]
async fn both_qr_and_bind_reject_invalid_or_insecure_relays() {
    let mut qr = QrPairingPayload::new(SecretKey::generate().public(), None, &[], [0; 16], 0);
    for raw in [
        "",
        "http://127.0.0.1:1",
        "https://",
        "https://user:pass@127.0.0.1:1",
        "https://127.0.0.1:1/?token=value",
        "https://127.0.0.1:1/#fragment",
    ] {
        qr.relay_url = Some(raw.into());
        assert!(qr.validate().is_err(), "QR accepted {raw:?}");
        let mut config = TransportConfig::lan_only(None);
        config.relay = RelayConfig::Custom(vec![raw.into()]);
        assert!(matches!(
            RustmoteEndpoint::bind(config).await,
            Err(TransportError::InvalidInput(_))
        ));
    }
    let mut config = TransportConfig::lan_only(None);
    config.relay = RelayConfig::Custom(vec![]);
    assert!(RustmoteEndpoint::bind(config).await.is_err());
    qr.relay_url = Some("https://127.0.0.1:1".into());
    assert!(qr.relay().unwrap().is_some());
}

#[tokio::test]
async fn private_and_lan_settings_survive_reload_and_ignore_external_hints() {
    let store = MemorySecretStore::new();
    assert_eq!(RelayConfig::load(&store).unwrap(), RelayConfig::Default);
    let peer = SecretKey::generate().public();
    let direct = SocketAddr::from((Ipv4Addr::LOCALHOST, 1234));
    let custom = "https://127.0.0.1:1";
    for setting in [custom, "lan"] {
        let relay = RelayConfig::from_setting(setting).unwrap();
        relay.save(&store).unwrap();
        let mut config = TransportConfig::lan_only(None);
        config.relay = RelayConfig::load(&store).unwrap();
        assert_eq!(config.relay.setting(), setting);
        let endpoint = RustmoteEndpoint::bind(config).await.unwrap();
        let hint = "https://127.0.0.1:2".parse().unwrap();
        let addr = endpoint.peer_addr(peer, Some(hint), &[direct]);
        assert!(addr.addrs.contains(&TransportAddr::Ip(direct)));
        assert_eq!(addr.addrs.len(), if setting == custom { 2 } else { 1 });
        if setting == custom {
            assert!(
                addr.addrs
                    .contains(&TransportAddr::Relay(custom.parse().unwrap()))
            );
        }
        endpoint.close().await;
    }
    RelayConfig::Default.save(&store).unwrap();
    assert_eq!(RelayConfig::load(&store).unwrap(), RelayConfig::Default);
}
