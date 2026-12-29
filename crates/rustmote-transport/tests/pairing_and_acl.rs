//! Loopback integration tests for pairing (QR + SPAKE2 PIN), ACL persistence,
//! unpaired rejection, live revocation, datagram/stream separation, and a
//! simulated-loss 600-frame H.264 stream over real iroh QUIC datagrams.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::{Arc, RwLock};
use std::time::{Duration, Instant};

use iroh::endpoint::Connection;
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::Endpoint;
use rustmote_core::{PeerPermissions, SessionAction, SessionEvent, SessionRole};
use rustmote_media::{FecMode, FrameReassembler, ReassemblerConfig, VideoPacketizer, join_annex_b};
use rustmote_proto::{
    ControlMsg, DATAGRAM_HEADER_LEN, DatagramFlags, DatagramHeader, DatagramKind, HostCapabilities,
    OsKind, ProtoError, decode_control, encode_control,
};
use rustmote_transport::pairing::{APPROVAL_TIMEOUT, MAX_WINDOW_FAILURES};
use rustmote_transport::acl::{
    DEVICE_SECRET_KEY_NAME, load_or_create_device_secret, peer_key,
};
use rustmote_transport::{
    ALPN_PAIR, ALPN_SESSION, AclStore, MemorySecretStore, PairApprovalRequest, PairModeKind,
    PairOutcome, PairRequest, PairedPeer, PairingHost, QrPairingPayload, RustmoteEndpoint,
    SecretStore, SessionIo, SessionServer, TransportConfig, TransportError, pair_with_pin,
    pair_with_qr,
};
use tokio::sync::mpsc;

const TEST_TIMEOUT: Duration = Duration::from_secs(20);

fn dial_hints(ep: &Endpoint) -> Vec<SocketAddr> {
    let sockets = ep.bound_sockets();
    assert!(!sockets.is_empty(), "endpoint has bound sockets");
    let mut hints = Vec::new();
    for socket in sockets {
        match socket {
            SocketAddr::V4(v4) => hints.push(SocketAddr::new(
                IpAddr::V4(Ipv4Addr::LOCALHOST),
                v4.port(),
            )),
            SocketAddr::V6(v6) => hints.push(SocketAddr::new(
                IpAddr::V6(Ipv6Addr::LOCALHOST),
                v6.port(),
            )),
        }
    }
    hints
}

fn unix_now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

#[derive(Debug, Clone, Copy)]
enum ApprovalMode {
    All,
    Permissions(PeerPermissions),
    Reject,
    /// Approval is decided manually by the test through `next_manual_approval`.
    Manual,
    /// Host user takes `delay` before approving with `PeerPermissions`.
    Delayed(Duration, PeerPermissions),
}

struct HostHarness {
    ep: RustmoteEndpoint,
    acl: Arc<RwLock<AclStore>>,
    pairing: Arc<PairingHost>,
    server: Arc<SessionServer>,
    router: Router,
    accepted_rx: mpsc::Receiver<rustmote_transport::AcceptedSession>,
    approval_log_rx: mpsc::UnboundedReceiver<PairRequest>,
    manual_approvals_rx: Option<mpsc::Receiver<PairApprovalRequest>>,
    approvals_seen: usize,
}

impl HostHarness {
    async fn spawn(mode: ApprovalMode) -> Self {
        let ep = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .expect("host bind");
        let acl = Arc::new(RwLock::new(AclStore::in_memory()));
        let (approvals_tx, mut approvals_rx) = mpsc::channel::<PairApprovalRequest>(8);
        let (approval_log_tx, approval_log_rx) = mpsc::unbounded_channel::<PairRequest>();
        let pairing = Arc::new(PairingHost::new(
            ep.id(),
            "WinHost",
            acl.clone(),
            Some(approvals_tx),
        ));
        let (server, accepted_rx) = SessionServer::new(
            "WinHost",
            OsKind::Windows,
            HostCapabilities::SCREEN_HOST
                .union(HostCapabilities::INPUT_HOST)
                .union(HostCapabilities::VIRTUAL_DISPLAY),
            acl.clone(),
        );
        let server = Arc::new(server);
        let router = Router::builder(ep.endpoint().clone())
            .accept(ALPN_PAIR, pairing.clone())
            .accept(ALPN_SESSION, server.clone())
            .spawn();
        let manual_approvals_rx = if matches!(mode, ApprovalMode::Manual) {
            Some(approvals_rx)
        } else {
            tokio::spawn(async move {
                while let Some(req) = approvals_rx.recv().await {
                    let _ = approval_log_tx.send(req.request.clone());
                    let decision = match mode {
                        ApprovalMode::All => Some(PeerPermissions::ALL),
                        ApprovalMode::Permissions(perms) => Some(perms),
                        ApprovalMode::Reject => None,
                        ApprovalMode::Delayed(delay, perms) => {
                            tokio::time::sleep(delay).await;
                            Some(perms)
                        }
                        ApprovalMode::Manual => unreachable!(),
                    };
                    let _ = req.respond.send(decision);
                }
            });
            None
        };
        Self {
            ep,
            acl,
            pairing,
            server,
            router,
            accepted_rx,
            approval_log_rx,
            manual_approvals_rx,
            approvals_seen: 0,
        }
    }

    fn open_window(&self) -> rustmote_transport::PairingWindowInfo {
        self.pairing
            .open_window(Instant::now(), unix_now_secs(), None, &[])
            .expect("open pairing window")
    }

    async fn next_approval(&mut self) -> PairRequest {
        self.approvals_seen += 1;
        tokio::time::timeout(TEST_TIMEOUT, self.approval_log_rx.recv())
            .await
            .expect("approval timeout")
            .expect("approval log closed")
    }

    async fn next_manual_approval(&mut self) -> PairApprovalRequest {
        self.approvals_seen += 1;
        let rx = self
            .manual_approvals_rx
            .as_mut()
            .expect("host harness not in Manual mode");
        tokio::time::timeout(TEST_TIMEOUT, rx.recv())
            .await
            .expect("manual approval timeout")
            .expect("manual approval channel closed")
    }

    async fn shutdown(self) {
        let _ = self.router.shutdown().await;
        self.ep.close().await;
    }
}

async fn spawn_client() -> RustmoteEndpoint {
    RustmoteEndpoint::bind(TransportConfig::lan_only(None))
        .await
        .expect("client bind")
}

async fn dial_pair(
    client: &RustmoteEndpoint,
    host: &RustmoteEndpoint,
) -> Result<Connection, TransportError> {
    client
        .connect_with_hints(host.id(), None, &dial_hints(host.endpoint()), ALPN_PAIR)
        .await
}

async fn try_pair_pin(
    client: &RustmoteEndpoint,
    host: &RustmoteEndpoint,
    pin: &str,
) -> Result<PairOutcome, TransportError> {
    let conn = dial_pair(client, host).await?;
    pair_with_pin(&conn, client.id(), "TestPhone", OsKind::Android, pin, |_| {}).await
}

#[test]
fn qr_payload_roundtrip_validation_and_expiry() {
    let host_id = iroh::SecretKey::generate().public();
    let nonce = [0xABu8; 16];
    let payload = QrPairingPayload::new(
        host_id,
        None,
        &["192.168.42.129:49152".parse().unwrap()],
        nonce,
        1_700_000_060,
    );
    let text = payload.encode().unwrap();
    assert!(text.contains("\"endpoint_id\""));
    assert!(text.contains("\"pairing_nonce\""));
    assert!(text.contains("\"expires_at\":1700000060"));
    let decoded = QrPairingPayload::decode(&text).unwrap();
    assert_eq!(decoded, payload);
    assert_eq!(decoded.host_id().unwrap(), host_id);
    assert_eq!(decoded.nonce().unwrap(), nonce);
    assert_eq!(decoded.direct_addrs().unwrap().len(), 1);
    assert_eq!(decoded.relay().unwrap(), None);
    // 128-bit nonce = 32 hex chars.
    assert_eq!(payload.pairing_nonce.len(), 32);
    assert!(!payload.is_expired(1_700_000_059));
    assert!(payload.is_expired(1_700_000_060));

    let addr = decoded.to_endpoint_addr().unwrap();
    assert_eq!(addr.id, host_id);
    assert_eq!(addr.ip_addrs().count(), 1);

    // Wrong nonce length rejected.
    let mut bad = payload.clone();
    bad.pairing_nonce = "abcd".to_string();
    assert!(bad.validate().is_err());
    bad.pairing_nonce = "zzzzzzzzzzzzzzzzzzzzzzzzzzzzzzzz".to_string();
    assert!(bad.validate().is_err());
    // Invalid endpoint id / version rejected.
    let mut bad = payload.clone();
    bad.endpoint_id = "not-a-key".to_string();
    assert!(bad.validate().is_err());
    let mut bad = payload.clone();
    bad.version = 2;
    assert!(bad.validate().is_err());
    // Invalid relay and lan address rejected.
    let mut bad = payload.clone();
    bad.relay_url = Some("not a url".to_string());
    assert!(bad.validate().is_err());
    let mut bad = payload.clone();
    bad.lan_addrs = vec!["definitely-not-a-socket".to_string()];
    assert!(bad.validate().is_err());
    assert!(QrPairingPayload::decode("{not json").is_err());
}

#[test]
fn acl_store_persists_atomically_and_secret_store_roundtrips() {
    let dir = std::env::temp_dir().join(format!(
        "rustmote-transport-test-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("acl.bin");

    let peer_id = iroh::SecretKey::generate().public();
    let peer = PairedPeer {
        endpoint_id: peer_key(&peer_id),
        display_name: "Pixel-Phở".to_string(),
        permissions: PeerPermissions::VIEW_SCREEN
            | PeerPermissions::CONTROL_INPUT
            | PeerPermissions::EXTENDED_DISPLAY
            | PeerPermissions::CLIPBOARD,
        paired_at_us: 10,
        last_seen_us: 20,
    };

    {
        let mut store = AclStore::open(&path).unwrap();
        assert!(store.is_empty());
        store.allow(peer.clone()).unwrap();
        assert!(store.contains(&peer_id));
        assert_eq!(store.get(&peer_id), Some(&peer));
    }
    {
        let mut store = AclStore::open(&path).unwrap();
        assert_eq!(store.len(), 1);
        assert_eq!(store.get(&peer_id), Some(&peer));
        assert!(store.touch(&peer_id, 99).unwrap());
        assert!(store
            .set_permissions(&peer_id, PeerPermissions::VIEW_SCREEN)
            .unwrap());
    }
    {
        let mut store = AclStore::open(&path).unwrap();
        let loaded = store.get(&peer_id).unwrap();
        assert_eq!(loaded.last_seen_us, 99);
        assert_eq!(loaded.permissions, PeerPermissions::VIEW_SCREEN);
        let removed = store.revoke(&peer_id).unwrap();
        assert_eq!(removed.unwrap().endpoint_id, peer.endpoint_id);
        assert!(store.is_empty());
        assert!(store.revoke(&peer_id).unwrap().is_none());
    }
    {
        let store = AclStore::open(&path).unwrap();
        assert!(store.is_empty());
    }
    // Corrupt ACL file is rejected, not silently dropped.
    std::fs::write(&path, [0xFFu8; 8]).unwrap();
    assert!(AclStore::open(&path).is_err());
    let _ = std::fs::remove_dir_all(&dir);

    // Device key persistence through the SecretStore abstraction.
    let store = MemorySecretStore::new();
    assert!(store.load(DEVICE_SECRET_KEY_NAME).unwrap().is_none());
    let key1 = load_or_create_device_secret(&store).unwrap();
    let key2 = load_or_create_device_secret(&store).unwrap();
    assert_eq!(key1.public(), key2.public());
    assert_eq!(store.load(DEVICE_SECRET_KEY_NAME).unwrap().unwrap().len(), 32);
    store.delete(DEVICE_SECRET_KEY_NAME).unwrap();
    let key3 = load_or_create_device_secret(&store).unwrap();
    assert_ne!(key1.public(), key3.public());
}

#[tokio::test]
async fn qr_pairing_persists_acl_and_nonce_is_single_use() {
    let mut host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;
    let info = host.open_window();
    assert_eq!(info.pin.len(), 6);
    assert!(info.pin.chars().all(|c| c.is_ascii_digit()));
    let payload = QrPairingPayload::decode(&info.qr_text).unwrap();
    assert_eq!(payload.host_id().unwrap(), host.ep.id());

    let hints = dial_hints(host.ep.endpoint());
    let conn = client
        .connect_with_hints(payload.host_id().unwrap(), None, &hints, ALPN_PAIR)
        .await
        .expect("dial pair");

    let outcome = tokio::time::timeout(
        TEST_TIMEOUT,
        pair_with_qr(&conn, client.id(), "TestPhone", OsKind::Android, &payload, |_| {}),
    )
    .await
    .expect("qr pairing timeout")
    .expect("qr pairing succeeds");

    let approval = host.next_approval().await;
    let approvals_after_success = host.approvals_seen;
    assert_eq!(approval.endpoint_id, client.id());
    assert_eq!(approval.device_name, "TestPhone");
    assert_eq!(approval.mode, PairModeKind::Qr);
    assert_eq!(approval.sas, outcome.sas);
    assert_eq!(format!("{:04}", outcome.sas.0).len(), 4);
    assert_eq!(outcome.peer.endpoint_id, peer_key(&host.ep.id()));
    assert_eq!(outcome.peer.display_name, "WinHost");
    assert_eq!(outcome.peer.permissions, PeerPermissions::DEFAULT_PAIRED);

    // Host persisted the peer with granted permissions.
    {
        let acl = host.acl.read().unwrap();
        let paired = acl.get(&client.id()).expect("client in ACL");
        assert_eq!(paired.display_name, "TestPhone");
        assert_eq!(paired.permissions, PeerPermissions::ALL);
        assert_eq!(acl.len(), 1);
    }
    // Pairing window closes after success.
    assert!(!host.pairing.is_window_open(Instant::now()));

    // Replaying the same QR payload (same nonce) must fail and not add a peer.
    let conn2 = client
        .connect_with_hints(payload.host_id().unwrap(), None, &hints, ALPN_PAIR)
        .await
        .expect("dial pair replay");
    let replay = tokio::time::timeout(
        TEST_TIMEOUT,
        pair_with_qr(&conn2, client.id(), "TestPhone", OsKind::Android, &payload, |_| {}),
    )
    .await
    .expect("replay timeout");
    assert!(replay.is_err(), "single-use QR nonce must be rejected on replay");
    assert_eq!(host.acl.read().unwrap().len(), 1);
    assert_eq!(
        host.approvals_seen, approvals_after_success,
        "replay must not reach the approval dialog"
    );

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn qr_ticket_expiry_and_client_endpoint_binding_are_enforced() {
    let host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;

    // Open a window whose 60s QR ticket is already expired on the host clock.
    let expired_info = host
        .pairing
        .open_window(
            Instant::now(),
            unix_now_secs().saturating_sub(120),
            None,
            &[],
        )
        .expect("open window");
    let expired_payload = QrPairingPayload::decode(&expired_info.qr_text).unwrap();
    assert!(expired_payload.is_expired(unix_now_secs()));
    let hints = dial_hints(host.ep.endpoint());
    let conn = client
        .connect_with_hints(expired_payload.host_id().unwrap(), None, &hints, ALPN_PAIR)
        .await
        .expect("dial pair");
    let result = tokio::time::timeout(
        TEST_TIMEOUT,
        pair_with_qr(
            &conn,
            client.id(),
            "TestPhone",
            OsKind::Android,
            &expired_payload,
            |_| {},
        ),
    )
    .await
    .expect("expiry timeout");
    assert!(result.is_err(), "expired QR ticket must be rejected");
    assert!(host.acl.read().unwrap().is_empty());

    // Fresh window, but QR payload claims a different host endpoint.
    let info = host.open_window();
    let payload = QrPairingPayload::decode(&info.qr_text).unwrap();
    let mut forged = payload.clone();
    forged.endpoint_id = iroh::SecretKey::generate().public().to_string();
    let conn = client
        .connect_with_hints(host.ep.id(), None, &hints, ALPN_PAIR)
        .await
        .expect("dial pair");
    let err = pair_with_qr(
        &conn,
        client.id(),
        "TestPhone",
        OsKind::Android,
        &forged,
        |_| {},
    )
    .await
    .expect_err("endpoint mismatch must fail");
    assert!(
        format!("{err}").contains("does not match"),
        "unexpected error: {err}"
    );
    assert!(host.acl.read().unwrap().is_empty());

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn pin_spake2_pairing_succeeds_with_matching_sas() {
    let mut host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;
    let info = host.open_window();

    let outcome = tokio::time::timeout(
        TEST_TIMEOUT,
        try_pair_pin(&client, &host.ep, &info.pin),
    )
    .await
    .expect("pin pairing timeout")
    .expect("pin pairing succeeds");

    let approval = host.next_approval().await;
    assert_eq!(approval.endpoint_id, client.id());
    assert_eq!(approval.device_name, "TestPhone");
    assert_eq!(approval.mode, PairModeKind::Pin);
    assert_eq!(approval.sas, outcome.sas);
    assert_eq!(outcome.peer.endpoint_id, peer_key(&host.ep.id()));
    assert_eq!(outcome.peer.display_name, "WinHost");
    assert_eq!(outcome.peer.permissions, PeerPermissions::DEFAULT_PAIRED);

    let acl = host.acl.read().unwrap();
    let paired = acl.get(&client.id()).expect("host persisted client");
    assert_eq!(paired.permissions, PeerPermissions::ALL);
    assert_eq!(paired.display_name, "TestPhone");
    drop(acl);

    // Host-initiated re-check: window is closed after success.
    assert!(!host.pairing.is_window_open(Instant::now()));

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn wrong_pin_rotates_credentials_and_locks_out_after_three_failures() {
    let host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;
    let info = host.open_window();
    let wrong = if info.pin == "000000" { "111111" } else { "000000" };

    // Failure 1 with wrong PIN.
    let e1 = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, wrong))
        .await
        .expect("timeout")
        .expect_err("wrong PIN rejected");
    assert!(
        format!("{e1}").contains("authentication failed"),
        "unexpected: {e1}"
    );

    // The original PIN was rotated on the failed attempt, so it no longer works.
    let e2 = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &info.pin))
        .await
        .expect("timeout")
        .expect_err("rotated PIN rejected");
    assert!(
        format!("{e2}").contains("authentication failed"),
        "unexpected: {e2}"
    );

    // Failure 3 triggers the 60 s lockout.
    let e3 = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, wrong))
        .await
        .expect("timeout")
        .expect_err("third failure rejected");
    assert!(
        format!("{e3}").contains("authentication failed"),
        "unexpected: {e3}"
    );

    // Even a freshly opened window with a fresh PIN is rejected while locked out.
    let fresh = host.open_window();
    let e4 = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &fresh.pin))
        .await
        .expect("timeout")
        .expect_err("locked-out peer rejected");
    assert!(
        format!("{e4}").contains("locked out") || format!("{e4}").contains("locked"),
        "unexpected lockout error: {e4}"
    );

    assert!(host.acl.read().unwrap().is_empty());
    assert_eq!(host.approvals_seen, 0, "no approval dialog for failed auth");

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn host_rejection_keeps_acl_empty() {
    let mut host = HostHarness::spawn(ApprovalMode::Reject).await;
    let client = spawn_client().await;
    let info = host.open_window();

    let err = tokio::time::timeout(
        TEST_TIMEOUT,
        try_pair_pin(&client, &host.ep, &info.pin),
    )
    .await
    .expect("timeout")
    .expect_err("rejected pairing must fail");
    assert!(
        format!("{err}").contains("rejected"),
        "unexpected rejection error: {err}"
    );
    let approval = host.next_approval().await;
    assert_eq!(approval.endpoint_id, client.id());
    assert!(host.acl.read().unwrap().is_empty());
    // Host rejection rotated credentials so the old PIN/QR cannot be reused.
    let rotated = host
        .pairing
        .current_window_info()
        .expect("window stays open after rejection");
    assert_ne!(rotated.pin, info.pin);
    assert_ne!(rotated.qr_text, info.qr_text);

    host.shutdown().await;
    client.close().await;
}

async fn connect_paired_session(
    client: &RustmoteEndpoint,
    host: &mut HostHarness,
    client_name: &str,
) -> (SessionIo, rustmote_transport::AcceptedSession) {
    let conn = client
        .connect_with_hints(
            host.ep.id(),
            None,
            &dial_hints(host.ep.endpoint()),
            ALPN_SESSION,
        )
        .await
        .expect("dial session");
    let mut io = SessionIo::open_client(conn).await.expect("open bi");
    io.send_control(&ControlMsg::Hello {
        proto_version: 1,
        device_name: client_name.to_string(),
        os_kind: OsKind::Android,
        capabilities: HostCapabilities::INPUT_HOST
            .union(HostCapabilities::UNICODE_IME)
            .union(HostCapabilities::RAW_SCANCODE),
    })
    .await
    .expect("send hello");
    let host_hello = tokio::time::timeout(TEST_TIMEOUT, io.recv_control())
        .await
        .expect("hello timeout")
        .expect("recv host hello");
    assert!(matches!(
        host_hello,
        ControlMsg::Hello { proto_version: 1, .. }
    ));
    let accepted = tokio::time::timeout(TEST_TIMEOUT, host.accepted_rx.recv())
        .await
        .expect("accepted timeout")
        .expect("accepted channel open");
    (io, accepted)
}

#[tokio::test]
async fn unpaired_endpoint_is_rejected_before_any_control_stream_read() {
    let host = HostHarness::spawn(ApprovalMode::All).await;
    let stranger = spawn_client().await;

    let conn = stranger
        .connect_with_hints(
            host.ep.id(),
            None,
            &dial_hints(host.ep.endpoint()),
            ALPN_SESSION,
        )
        .await
        .expect("dial session");

    // The host must close the connection without accepting any stream.
    let closed = tokio::time::timeout(Duration::from_secs(5), conn.closed()).await;
    assert!(closed.is_ok(), "unpaired connection was not closed promptly");

    // Even if the client raced an open_bi before close, no control read succeeds.
    match tokio::time::timeout(Duration::from_secs(2), SessionIo::open_client(conn.clone())).await
    {
        Ok(Ok(mut io)) => {
            let sent = io
                .send_control(&ControlMsg::Heartbeat { ts_us: 1 })
                .await;
            let recv = tokio::time::timeout(Duration::from_secs(2), io.recv_control()).await;
            assert!(
                sent.is_err() || matches!(recv, Ok(Err(_)) | Err(_)),
                "unpaired peer must not complete a control exchange"
            );
        }
        Ok(Err(_)) | Err(_) => {}
    }

    assert!(host.acl.read().unwrap().is_empty());
    let mut host = host;
    assert!(
        host.accepted_rx.try_recv().is_err(),
        "no session may be surfaced to the application"
    );

    host.shutdown().await;
    stranger.close().await;
}

#[tokio::test]
async fn paired_session_enforces_permissions_control_and_datagram_separation() {
    let mut host = HostHarness::spawn(ApprovalMode::Permissions(PeerPermissions::VIEW_SCREEN)).await;
    let client = spawn_client().await;
    let info = host.open_window();
    tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &info.pin))
        .await
        .expect("timeout")
        .expect("pair");
    let _ = host.next_approval().await;

    assert_eq!(
        host.acl.read().unwrap().get(&client.id()).unwrap().permissions,
        PeerPermissions::VIEW_SCREEN
    );

    let (mut client_io, mut accepted) =
        connect_paired_session(&client, &mut host, "TestPhone").await;
    assert_eq!(accepted.state.role(), SessionRole::Host);
    assert_eq!(accepted.state.permissions(), PeerPermissions::VIEW_SCREEN);
    assert_eq!(accepted.peer.endpoint_id, peer_key(&client.id()));

    // Permission gate on the accepted session.
    let input = ControlMsg::InputBatch {
        seq: 1,
        events: vec![],
    };
    let clipboard = ControlMsg::ClipboardText {
        seq: 1,
        utf8: "Tiếng Việt".to_string(),
    };
    let vdd = ControlMsg::VirtualDisplayRequest {
        width: 2400,
        height: 1080,
        refresh_mhz: 60_000,
        dpi_scale: 2.0,
        orientation: rustmote_proto::Orientation::Landscape,
        position_hint: None,
    };
    let vdd_stop = ControlMsg::VirtualDisplayStop;
    let select_monitor = ControlMsg::SelectMonitor {
        monitor_id: 1,
        max_width: 2560,
        max_height: 1600,
        target_fps: 60,
    };
    let pli = ControlMsg::PliRequest {
        monitor_id: 0,
        last_good_frame_id: 0,
    };
    let bitrate = ControlMsg::BitrateHint {
        monitor_id: 1,
        target_kbps: 8000,
        rtt_us: 5000,
        loss_ppm: 0,
    };
    assert!(accepted.check_control_permission(&input).is_err());
    assert!(accepted.check_control_permission(&clipboard).is_err());
    assert!(accepted.check_control_permission(&vdd).is_err());
    assert!(accepted.check_control_permission(&vdd_stop).is_err());
    // VIEW_SCREEN gates monitor selection, PLI and bitrate hints.
    assert!(accepted.check_control_permission(&select_monitor).is_ok());
    assert!(accepted.check_control_permission(&pli).is_ok());
    assert!(accepted.check_control_permission(&bitrate).is_ok());

    // Live permission update applies immediately to the active session (no
    // manual SessionState re-authorization required).
    assert!(host
        .server
        .set_permissions(&client.id(), PeerPermissions::CONTROL_INPUT)
        .unwrap());
    assert!(accepted.check_control_permission(&input).is_ok());
    assert!(accepted.check_control_permission(&clipboard).is_err());
    assert!(accepted.check_control_permission(&vdd).is_err());
    assert!(
        accepted.check_control_permission(&select_monitor).is_err(),
        "removing VIEW_SCREEN must immediately deny SelectMonitor"
    );
    assert!(accepted.check_control_permission(&pli).is_err());
    assert!(accepted.check_control_permission(&bitrate).is_err());

    let updated = PeerPermissions::VIEW_SCREEN
        | PeerPermissions::CONTROL_INPUT
        | PeerPermissions::EXTENDED_DISPLAY
        | PeerPermissions::CLIPBOARD;
    assert!(host.server.set_permissions(&client.id(), updated).unwrap());
    assert!(accepted.check_control_permission(&input).is_ok());
    assert!(accepted.check_control_permission(&clipboard).is_ok());
    assert!(accepted.check_control_permission(&vdd).is_ok());
    assert!(accepted.check_control_permission(&vdd_stop).is_ok());
    assert!(accepted.check_control_permission(&select_monitor).is_ok());
    assert!(accepted.check_control_permission(&pli).is_ok());
    assert!(accepted.check_control_permission(&bitrate).is_ok());
    // Heartbeat override keeps the state machine exercised over a live session.
    let actions = accepted
        .state
        .step(
            SessionEvent::HeartbeatReceived { ts_us: 42 },
            Instant::now(),
        )
        .unwrap();
    assert_eq!(
        actions,
        vec![SessionAction::SendHeartbeatAck { echo_ts_us: 42 }]
    );

    // Control stream: client -> host reliable message.
    let mut host_io = accepted.io;
    client_io
        .send_control(&ControlMsg::SelectMonitor {
            monitor_id: 1,
            max_width: 2560,
            max_height: 1600,
            target_fps: 60,
        })
        .await
        .unwrap();
    let received = tokio::time::timeout(TEST_TIMEOUT, host_io.recv_control())
        .await
        .expect("control timeout")
        .unwrap();
    assert!(matches!(received, ControlMsg::SelectMonitor { monitor_id: 1, .. }));

    // Datagram plane: max_datagram_size dynamically constrains sends.
    let max = client_io.max_datagram_size().expect("datagrams supported");
    let budget = client_io.datagram_payload_budget().unwrap();
    assert_eq!(budget, max - DATAGRAM_HEADER_LEN);
    assert!(budget > 500);
    let header = DatagramHeader {
        kind: DatagramKind::VideoChunk,
        monitor_id: 1,
        flags: DatagramFlags::IDR,
        stream_gen: 3,
        frame_id: 77,
        chunk_idx: 0,
        chunk_count: 1,
        capture_ts_us: 55,
    };
    // Oversized datagram fails fast instead of being sent truncated.
    let too_large = vec![0x5Au8; budget + 1];
    assert!(matches!(
        client_io.try_send_datagram(&header, &too_large),
        Err(TransportError::DatagramTooLarge { .. })
    ));
    let payload = vec![0xA5u8; budget.min(1000)];
    client_io
        .send_datagram_wait(&header, &payload)
        .await
        .unwrap();
    let received = tokio::time::timeout(TEST_TIMEOUT, host_io.recv_datagram())
        .await
        .expect("datagram timeout")
        .unwrap();
    assert_eq!(received.header, header);
    assert_eq!(&received.payload[..], &payload[..]);

    // Control traffic still flows independently after datagram traffic.
    client_io
        .send_control(&ControlMsg::Heartbeat { ts_us: 7 })
        .await
        .unwrap();
    let received = tokio::time::timeout(TEST_TIMEOUT, host_io.recv_control())
        .await
        .expect("heartbeat timeout")
        .unwrap();
    assert_eq!(received, ControlMsg::Heartbeat { ts_us: 7 });

    // Live revocation removes the ACL entry and closes the active connection.
    assert_eq!(host.server.active_connection_count(&client.id()), 1);
    assert!(host.server.revoke_peer(&client.id()).unwrap());
    assert!(!host.acl.read().unwrap().contains(&client.id()));
    assert_eq!(host.server.active_connection_count(&client.id()), 0);
    assert!(!host.server.revoke_peer(&client.id()).unwrap());
    let closed = tokio::time::timeout(
        Duration::from_secs(4),
        client_io.connection().closed(),
    )
    .await;
    assert!(closed.is_ok(), "revoked connection must be terminated");

    host.shutdown().await;
    client.close().await;
}

// --- 600-frame H.264 stream over real QUIC datagrams under simulated loss ---

fn h264_filler(len: usize, seed: u8) -> Vec<u8> {
    (0..len)
        .map(|i| {
            let v = ((i as u32 * 73 + u32::from(seed) * 19) % 239) as u8;
            v + 1
        })
        .collect()
}

fn h264_idr_au(payload_len: usize, seed: u8) -> Vec<u8> {
    let sps = vec![0x67, 0x42, 0x00, 0x1F, 0xAA];
    let pps = vec![0x68, 0xCE, 0x3C, 0x80];
    let mut idr = vec![0x65];
    idr.extend_from_slice(&h264_filler(payload_len, seed));
    join_annex_b([sps.as_slice(), pps.as_slice(), idr.as_slice()])
}

fn h264_p_au(payload_len: usize, seed: u8) -> Vec<u8> {
    let mut p = vec![0x41];
    p.extend_from_slice(&h264_filler(payload_len, seed));
    join_annex_b([p.as_slice()])
}

fn expected_h264_frame(frame_id: u32) -> Vec<u8> {
    if frame_id % 10 == 0 {
        h264_idr_au(60 * 1024, frame_id as u8)
    } else {
        h264_p_au(2048, frame_id as u8)
    }
}

#[tokio::test]
async fn loopback_six_hundred_frame_stream_survives_five_percent_datagram_loss() {
    let mut host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;
    let info = host.open_window();
    tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &info.pin))
        .await
        .expect("timeout")
        .expect("pair");
    let _ = host.next_approval().await;

    let (mut client_io, accepted) = connect_paired_session(&client, &mut host, "TestPhone").await;
    let mut host_io = accepted.io;
    assert_eq!(host_io.max_datagram_size().is_some(), true);

    // Host pipeline: packetizer with 20% IDR parity (5% measured loss policy).
    let sender = tokio::spawn(async move {
        let mut packetizer = VideoPacketizer::new();
        if let Some(max) = host_io.max_datagram_size() {
            packetizer.set_max_datagram_size(max);
        }
        packetizer.set_fec_mode(FecMode::from_loss_ppm(50_000));
        for frame_id in 1..=600u32 {
            let au = expected_h264_frame(frame_id);
            let dgs = packetizer
                .packetize_access_unit(&au, 1, 2, frame_id, u64::from(frame_id) * 16_667)
                .expect("packetize");
            for dg in dgs {
                host_io
                    .send_datagram_wait(&dg.header, &dg.payload)
                    .await
                    .expect("send datagram");
            }
            // Pace the burst by one scheduler tick: without it the receiver
            // thread can fall behind the sender on a busy machine, QUIC datagram
            // reordering grows, and the 4-frame pending cap evicts a recoverable
            // IDR before its FEC parity arrives — a test-environment artifact
            // rather than a stream property. 600 ticks keep the run < 1 s.
            tokio::task::yield_now().await;
        }
        tokio::time::sleep(Duration::from_millis(150)).await;
        // Control-plane marker after the video burst proves stream independence.
        host_io
            .send_control(&ControlMsg::Heartbeat { ts_us: 4242 })
            .await
            .expect("send marker control");
        let marker = DatagramHeader {
            kind: DatagramKind::CursorShape,
            monitor_id: 1,
            flags: DatagramFlags::EMPTY,
            stream_gen: 2,
            frame_id: 0,
            chunk_idx: 0,
            chunk_count: 1,
            capture_ts_us: 0,
        };
        host_io
            .send_datagram_wait(&marker, b"RUSTMOTE_STREAM_END")
            .await
            .expect("send sentinel");
        host_io
    });

    let mut reassembler = FrameReassembler::new(ReassemblerConfig {
        max_frame_age: Duration::from_millis(500),
        ..ReassemblerConfig::wan()
    });
    let mut received_counter = 0usize;
    let mut dropped = 0usize;
    let mut delivered = 0usize;
    let mut idr_delivered = 0usize;
    let mut sentinel_seen = false;

    let result = tokio::time::timeout(Duration::from_secs(60), async {
        loop {
            let dg = client_io.recv_datagram().await.expect("recv datagram");
            if dg.header.kind == DatagramKind::CursorShape
                && &dg.payload[..] == b"RUSTMOTE_STREAM_END"
            {
                sentinel_seen = true;
                break;
            }
            if !matches!(
                dg.header.kind,
                DatagramKind::VideoChunk | DatagramKind::VideoFec
            ) {
                continue;
            }
            received_counter += 1;
            if received_counter % 20 == 7 {
                // Simulated 5% random datagram drop.
                dropped += 1;
                continue;
            }
            let outcome = reassembler.push(dg, Instant::now());
            if let Some(frame) = outcome.frame {
                assert_eq!(frame.monitor_id, 1);
                assert_eq!(frame.stream_gen, 2);
                assert_eq!(frame.data, expected_h264_frame(frame.frame_id));
                delivered += 1;
                if frame.is_keyframe() {
                    idr_delivered += 1;
                }
            }
        }
    })
    .await;
    assert!(result.is_ok(), "600-frame stream deadlocked or timed out");

    // Control marker arrives on the reliable stream after the datagram burst.
    let control = tokio::time::timeout(TEST_TIMEOUT, client_io.recv_control())
        .await
        .expect("control marker timeout")
        .expect("control marker");
    assert_eq!(control, ControlMsg::Heartbeat { ts_us: 4242 });

    let _host_io = sender.await.expect("sender task");

    assert!(sentinel_seen);
    assert!(dropped > 100, "expected >100 simulated drops, got {dropped}");
    assert_eq!(idr_delivered, 60, "FEC must recover every 60 KB IDR keyframe");
    assert!(delivered >= 500, "P frames loss must stay bounded, got {delivered}");
    // Expire any leftover partial P frames so pending state is asserted empty.
    let _ = reassembler.poll(Instant::now() + Duration::from_millis(600));
    assert_eq!(reassembler.pending_frames(), 0);

    host.shutdown().await;
    client.close().await;
}

// --- Review-fix regression tests (Blockers B1-B3, Majors M1-M3) ---

#[tokio::test]
async fn failed_pairing_rotates_credentials_observably_and_new_pin_pairs() {
    let mut host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;
    let info1 = host.open_window();
    let mut watch = host.pairing.window_watch();
    assert_eq!(watch.borrow().as_ref().expect("open window").pin, info1.pin);

    let wrong = if info1.pin == "000000" { "111111" } else { "000000" };
    let err = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, wrong))
        .await
        .expect("timeout")
        .expect_err("wrong PIN rejected");
    assert!(
        format!("{err}").contains("authentication failed"),
        "unexpected: {err}"
    );

    // UI can observe the rotated credentials via both the watch channel and getter.
    tokio::time::timeout(TEST_TIMEOUT, watch.changed())
        .await
        .expect("watch update timeout")
        .expect("watch channel closed");
    let info2 = host
        .pairing
        .current_window_info()
        .expect("window stays open after failed attempt");
    assert_ne!(info2.pin, info1.pin, "PIN must rotate after failure");
    assert_ne!(info2.qr_text, info1.qr_text, "QR ticket must rotate");
    assert_ne!(
        info2.payload.pairing_nonce, info1.payload.pairing_nonce,
        "QR nonce must rotate"
    );
    assert_eq!(watch.borrow().as_ref().unwrap().pin, info2.pin);

    // The rotated PIN works (failed attempt counted toward per-peer limiter but
    // one failure leaves budget for a legitimate retry from the same peer).
    let outcome = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &info2.pin))
        .await
        .expect("timeout")
        .expect("rotated PIN pairs");
    let approval = host.next_approval().await;
    assert_eq!(approval.sas, outcome.sas);
    assert!(host.acl.read().unwrap().contains(&client.id()));
    assert!(host.pairing.current_window_info().is_none());

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn sybil_distinct_endpoints_cannot_bypass_global_window_failure_budget() {
    assert_eq!(MAX_WINDOW_FAILURES, 3);
    let host = HostHarness::spawn(ApprovalMode::All).await;
    let info = host.open_window();
    let wrong = if info.pin == "000000" { "111111" } else { "000000" };

    // Three failures from three distinct EndpointIds exhaust the window budget.
    for attempt in 0..MAX_WINDOW_FAILURES {
        let attacker = spawn_client().await;
        assert_ne!(attacker.id(), info.payload.host_id().unwrap());
        let err = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&attacker, &host.ep, wrong))
            .await
            .expect("timeout")
            .expect_err("wrong PIN rejected");
        assert!(
            format!("{err}").contains("authentication failed"),
            "attempt {attempt} unexpected error: {err}"
        );
        attacker.close().await;
    }
    assert!(host.acl.read().unwrap().is_empty());
    assert_eq!(host.approvals_seen, 0);

    // A fourth fresh EndpointId with the current pin is rejected at the window
    // level (global budget), even though its per-peer counter is untouched.
    let attacker4 = spawn_client().await;
    let current_pin = host
        .pairing
        .current_window_info()
        .expect("window still open")
        .pin;
    let err = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&attacker4, &host.ep, &current_pin))
        .await
        .expect("timeout")
        .expect_err("window-level lockout must reject");
    assert!(
        format!("{err}").contains("locked"),
        "unexpected window lock error: {err}"
    );
    assert_eq!(host.approvals_seen, 0);
    assert!(host.acl.read().unwrap().is_empty());

    attacker4.close().await;
    host.shutdown().await;
}

#[tokio::test]
async fn client_waits_for_host_approval_beyond_handshake_timeout() {
    let approval_delay = Duration::from_millis(3_600);
    assert!(approval_delay > Duration::from_secs(3));
    assert!(approval_delay < APPROVAL_TIMEOUT);
    let mut host = HostHarness::spawn(ApprovalMode::Delayed(
        approval_delay,
        PeerPermissions::VIEW_SCREEN,
    ))
    .await;
    let client = spawn_client().await;
    let info = host.open_window();

    let started = Instant::now();
    let outcome = tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &info.pin))
        .await
        .expect("pair timeout")
        .expect("slow human approval must succeed on client");
    assert!(
        started.elapsed() >= Duration::from_millis(3_500),
        "approval delay was not exercised: {:?}",
        started.elapsed()
    );
    let approval = host.next_approval().await;
    assert_eq!(approval.sas, outcome.sas);
    let acl = host.acl.read().unwrap();
    let paired = acl.get(&client.id()).expect("host persisted peer");
    assert_eq!(paired.permissions, PeerPermissions::VIEW_SCREEN);
    drop(acl);
    assert_eq!(outcome.peer.endpoint_id, peer_key(&host.ep.id()));

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn sas_callback_fires_before_host_approval_and_matches_host_dialog() {
    let mut host = HostHarness::spawn(ApprovalMode::Manual).await;
    let client = spawn_client().await;
    let info = host.open_window();
    let conn = dial_pair(&client, &host.ep).await.expect("dial pair");
    let client_id = client.id();
    let pin = info.pin.clone();
    let (sas_tx, sas_rx) = tokio::sync::oneshot::channel();
    let pair_task = tokio::spawn(async move {
        pair_with_pin(
            &conn,
            client_id,
            "TestPhone",
            OsKind::Android,
            &pin,
            move |sas| {
                let _ = sas_tx.send(sas);
            },
        )
        .await
    });

    // Client UI gets the SAS while the host approval prompt is still pending.
    let sas = tokio::time::timeout(TEST_TIMEOUT, sas_rx)
        .await
        .expect("SAS callback timeout")
        .expect("SAS callback channel");
    let approval = host.next_manual_approval().await;
    assert_eq!(approval.request.sas, sas);
    assert!(
        !approval.respond.is_closed(),
        "host must still be waiting for approval when client got SAS"
    );
    approval.respond.send(Some(PeerPermissions::ALL)).unwrap();

    let outcome = tokio::time::timeout(TEST_TIMEOUT, pair_task)
        .await
        .expect("pair task timeout")
        .expect("pair task join")
        .expect("pair succeeds");
    assert_eq!(outcome.sas, sas);
    assert!(host.acl.read().unwrap().contains(&client_id));

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn revocation_during_handshake_rejects_without_surfacing_session() {
    let mut host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;
    let info = host.open_window();
    tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &info.pin))
        .await
        .expect("timeout")
        .expect("pair");
    let _ = host.next_approval().await;

    let conn = client
        .connect_with_hints(
            host.ep.id(),
            None,
            &dial_hints(host.ep.endpoint()),
            ALPN_SESSION,
        )
        .await
        .expect("dial session");

    // Open the control stream with a partial Hello frame: this makes the stream
    // visible to the host (so it sends its Hello and enters the handshake wait)
    // while keeping the host handshake incomplete.
    let (mut send, mut recv) = conn.open_bi().await.expect("open bi");
    let hello_frame = encode_control(&ControlMsg::Hello {
        proto_version: 1,
        device_name: "RaceClient".to_string(),
        os_kind: OsKind::Android,
        capabilities: HostCapabilities::INPUT_HOST,
    })
    .unwrap();
    send.write_all(&hello_frame[..2]).await.unwrap();

    // Read the host Hello off the raw control stream.
    let mut len_buf = [0u8; 4];
    tokio::time::timeout(TEST_TIMEOUT, recv.read_exact(&mut len_buf))
        .await
        .expect("host hello timeout")
        .expect("host hello length");
    let len = u32::from_le_bytes(len_buf) as usize;
    let mut frame = vec![0u8; 4 + len];
    frame[..4].copy_from_slice(&len_buf);
    tokio::time::timeout(TEST_TIMEOUT, recv.read_exact(&mut frame[4..]))
        .await
        .expect("host hello body timeout")
        .expect("host hello body");
    let host_hello = decode_control(&frame).expect("decode host hello");
    assert!(matches!(host_hello, ControlMsg::Hello { .. }));

    // Revoke while the handshake is in flight (connection not yet registered).
    assert!(host.server.revoke_peer(&client.id()).unwrap());
    assert!(!host.acl.read().unwrap().contains(&client.id()));
    assert_eq!(host.server.active_connection_count(&client.id()), 0);

    // Complete the Hello: server must re-check ACL, reject, and not surface a session.
    let _ = send.write_all(&hello_frame[2..]).await;
    let closed = tokio::time::timeout(TEST_TIMEOUT, conn.closed()).await;
    assert!(
        closed.is_ok(),
        "revoked handshake connection must be closed by host"
    );
    let reason = format!("{:?}", conn.close_reason());
    assert!(
        reason.contains("peer revoked"),
        "expected CLOSE_REVOKED, got {reason}"
    );
    assert!(
        host.accepted_rx.try_recv().is_err(),
        "revoked peer must not surface an AcceptedSession"
    );
    assert_eq!(host.server.active_connection_count(&client.id()), 0);

    host.shutdown().await;
    client.close().await;
}

#[tokio::test]
async fn active_connection_registry_prunes_after_normal_disconnect() {
    let mut host = HostHarness::spawn(ApprovalMode::All).await;
    let client = spawn_client().await;
    let info = host.open_window();
    tokio::time::timeout(TEST_TIMEOUT, try_pair_pin(&client, &host.ep, &info.pin))
        .await
        .expect("timeout")
        .expect("pair");
    let _ = host.next_approval().await;

    let (client_io, accepted) = connect_paired_session(&client, &mut host, "TestPhone").await;
    assert_eq!(host.server.active_connection_count(&client.id()), 1);

    // Normal client-initiated close (not revocation): registry must prune it.
    client_io.close(0, "normal-disconnect");
    let pruned = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if host.server.active_connection_count(&client.id()) == 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await;
    assert!(
        pruned.is_ok(),
        "closed Connection leaked in active registry"
    );
    drop(accepted);

    host.shutdown().await;
    client.close().await;
}

#[derive(Clone, Debug)]
struct CaptureConn {
    tx: mpsc::UnboundedSender<Connection>,
}

impl ProtocolHandler for CaptureConn {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let _ = self.tx.send(conn.clone());
        let _ = conn.closed().await;
        Ok(())
    }
}

#[tokio::test]
async fn split_session_io_full_duplex_and_cancel_safe_control_framing() {
    let host_ep = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
        .await
        .expect("host bind");
    let client_ep = spawn_client().await;
    let (conn_tx, mut conn_rx) = mpsc::unbounded_channel();
    let router = Router::builder(host_ep.endpoint().clone())
        .accept(&b"rustmote/test/1"[..], CaptureConn { tx: conn_tx })
        .spawn();

    let client_conn = client_ep
        .connect_with_hints(
            host_ep.id(),
            None,
            &dial_hints(host_ep.endpoint()),
            b"rustmote/test/1",
        )
        .await
        .expect("dial test alpn");
    let host_conn = tokio::time::timeout(TEST_TIMEOUT, conn_rx.recv())
        .await
        .expect("accept timeout")
        .expect("capture channel");
    let frame1 = encode_control(&ControlMsg::Heartbeat { ts_us: 7 }).unwrap();
    let (mut c_send, c_recv) = client_conn.open_bi().await.expect("open bi");
    // QUIC makes a locally opened bidirectional stream visible to the peer
    // once data is written; send a complete prelude frame (consumed by the
    // host before the full-duplex phase) to trigger `accept_bi`.
    let prelude = encode_control(&ControlMsg::Heartbeat { ts_us: 555 }).unwrap();
    c_send.write_all(&prelude).await.unwrap();
    let (mut h_send, h_recv) = tokio::time::timeout(TEST_TIMEOUT, host_conn.accept_bi())
        .await
        .expect("accept bi timeout")
        .expect("accept bi");

    let (mut c_tx, mut c_rx, c_dgrams) =
        SessionIo::from_streams(client_conn.clone(), c_send, c_recv).into_split();

    // 1. Cancel while only half of the length prefix has arrived from the host.
    h_send.write_all(&frame1[..2]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let cancelled = tokio::time::timeout(Duration::from_millis(100), c_rx.recv_control()).await;
    assert!(cancelled.is_err(), "partial length prefix must not yield a frame");
    h_send.write_all(&frame1[2..]).await.unwrap();
    let msg = tokio::time::timeout(TEST_TIMEOUT, c_rx.recv_control())
        .await
        .expect("recv timeout")
        .expect("frame after length-prefix cancel");
    assert_eq!(msg, ControlMsg::Heartbeat { ts_us: 7 });

    // 2. Cancel while only part of the payload has arrived.
    let frame2 = encode_control(&ControlMsg::ClipboardText {
        seq: 9,
        utf8: "xin chào".to_string(),
    })
    .unwrap();
    let half = frame2.len() / 2;
    h_send.write_all(&frame2[..half]).await.unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    let cancelled = tokio::time::timeout(Duration::from_millis(100), c_rx.recv_control()).await;
    assert!(cancelled.is_err(), "partial payload must not yield a frame");
    h_send.write_all(&frame2[half..]).await.unwrap();
    let msg = tokio::time::timeout(TEST_TIMEOUT, c_rx.recv_control())
        .await
        .expect("recv timeout")
        .expect("frame after payload cancel");
    assert_eq!(
        msg,
        ControlMsg::ClipboardText {
            seq: 9,
            utf8: "xin chào".to_string()
        }
    );

    // 3. Zero-length control frame reports Malformed (not FrameTooLarge(0)).
    h_send.write_all(&[0, 0, 0, 0]).await.unwrap();
    let err = tokio::time::timeout(TEST_TIMEOUT, c_rx.recv_control())
        .await
        .expect("recv timeout")
        .expect_err("zero-length frame must fail");
    assert!(
        matches!(err, TransportError::Proto(ProtoError::Malformed(_))),
        "unexpected error: {err}"
    );

    // 4. Full duplex: send and receive controls + datagrams concurrently using
    // the independent split halves.
    let host_task = tokio::spawn(async move {
        let (mut h_tx, mut h_rx, h_dgrams) =
            SessionIo::from_streams(host_conn.clone(), h_send, h_recv).into_split();
        let prelude_msg = tokio::time::timeout(TEST_TIMEOUT, h_rx.recv_control())
            .await
            .expect("prelude recv timeout")
            .expect("prelude recv");
        assert_eq!(prelude_msg, ControlMsg::Heartbeat { ts_us: 555 });
        for i in 0..10u64 {
            h_tx.send_control(&ControlMsg::Heartbeat { ts_us: 100 + i })
                .await
                .expect("host send");
        }
        for i in 0..10u64 {
            let msg = tokio::time::timeout(TEST_TIMEOUT, h_rx.recv_control())
                .await
                .expect("host recv timeout")
                .expect("host recv");
            assert_eq!(msg, ControlMsg::Heartbeat { ts_us: i });
        }
        let dg = tokio::time::timeout(TEST_TIMEOUT, h_dgrams.recv_datagram())
            .await
            .expect("host datagram timeout")
            .expect("host datagram");
        assert_eq!(dg.header.frame_id, 9);
    });
    let send_task = tokio::spawn(async move {
        for i in 0..10u64 {
            c_tx.send_control(&ControlMsg::Heartbeat { ts_us: i })
                .await
                .expect("client send");
        }
        c_tx
    });
    for i in 0..10u64 {
        let msg = tokio::time::timeout(TEST_TIMEOUT, c_rx.recv_control())
            .await
            .expect("client recv timeout")
            .expect("client recv");
        assert_eq!(msg, ControlMsg::Heartbeat { ts_us: 100 + i });
    }
    assert!(c_dgrams.max_datagram_size().is_some());
    let header = DatagramHeader {
        kind: DatagramKind::CursorPos,
        monitor_id: 0,
        flags: DatagramFlags::EMPTY,
        stream_gen: 0,
        frame_id: 9,
        chunk_idx: 0,
        chunk_count: 1,
        capture_ts_us: 0,
    };
    c_dgrams
        .try_send_datagram(&header, &[0u8; 8])
        .expect("send datagram via split half");
    let _c_tx = send_task.await.expect("send task");
    host_task.await.expect("host task");

    let _ = router.shutdown().await;
    host_ep.close().await;
    client_ep.close().await;
}
