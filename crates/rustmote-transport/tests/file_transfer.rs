//! File streams on real local QUIC connections. All writes stay under the workspace.

use std::fs;
use std::net::{Ipv4Addr, SocketAddr};
use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use iroh::endpoint::{ReadError, RecvStream, SendStream};
use iroh::protocol::Router;
use iroh::EndpointId;
use rustmote_core::PeerPermissions as Perm;
use rustmote_proto::{ControlMsg, HostCapabilities as Caps, OsKind, PROTO_VERSION};
use rustmote_transport::file_transfer::{
    CHUNK_BYTES, CONFIRM_ABOVE_BYTES, DirectorySink, FileAccept, FileComplete, FileOffer, FileStart,
    MAX_FILE_BYTES, ReceivePolicy, STREAM_TAG_FILE_TRANSFER, TransferHub, TransferInfo, TransferSession,
    TransferState as State, validate_file_name,
};
use rustmote_transport::{
    ALPN_SESSION, AcceptedSession, AclStore, PairedPeer, RustmoteEndpoint, SessionIo, SessionPermissionGuard,
    SessionServer, TransportConfig,
};
use serde::{Serialize, de::DeserializeOwned};
use tokio::sync::mpsc;
use tokio::time::{sleep, timeout};

const WAIT: Duration = Duration::from_secs(20);

struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let root = Path::new(env!("CARGO_MANIFEST_DIR")).ancestors().nth(2).unwrap().join("target");
        fs::create_dir_all(&root).unwrap();
        let unique = getrandom::u64().unwrap();
        let path = root.canonicalize().unwrap().join(format!("file-transfer-test-{unique:016x}"));
        fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        // Never follow a replacement junction outside this test's directory.
        if self.0.canonicalize().as_ref().ok() == Some(&self.0) {
            fs::remove_dir_all(&self.0).unwrap();
        }
    }
}

fn acl(peer: EndpointId, permissions: Perm) -> Arc<RwLock<AclStore>> {
    let mut acl = AclStore::in_memory();
    acl.allow(PairedPeer {
        endpoint_id: *peer.as_bytes(),
        display_name: "paired".into(),
        permissions,
        paired_at_us: 1,
        last_seen_us: 0,
    }).unwrap();
    Arc::new(RwLock::new(acl))
}

struct Pair {
    host: RustmoteEndpoint,
    viewer: RustmoteEndpoint,
    server: Arc<SessionServer>,
    accepted: mpsc::Receiver<AcceptedSession>,
    router: Router,
    host_files: TransferHub,
    viewer_files: TransferHub,
    dir: Scratch,
}

struct Link {
    viewer: SessionIo,
    host: SessionIo,
    _host_files: TransferSession,
    _viewer_files: TransferSession,
}

impl Pair {
    async fn new() -> Self {
        let dir = Scratch::new();
        let host = RustmoteEndpoint::bind(TransportConfig::lan_only(None)).await.unwrap();
        let viewer = RustmoteEndpoint::bind(TransportConfig::lan_only(None)).await.unwrap();
        let (server, accepted) = SessionServer::new(
            "host", OsKind::Windows, Caps::PRIMARY, acl(viewer.id(), Perm::FILE_TRANSFER)
        );
        let server = Arc::new(server);
        let router = Router::builder(host.endpoint().clone()).accept(ALPN_SESSION, server.clone()).spawn();
        Self {
            host, viewer, server, accepted, router,
            host_files: TransferHub::new(Arc::new(DirectorySink::new(dir.0.join("host")))),
            viewer_files: TransferHub::new(Arc::new(DirectorySink::new(dir.0.join("viewer")))),
            dir,
        }
    }

    async fn link(&mut self, id: u64, caps: Caps, policy: ReceivePolicy) -> Link {
        let local: Vec<_> = self.host.endpoint().bound_sockets().into_iter()
            .filter(SocketAddr::is_ipv4)
            .map(|addr| SocketAddr::from((Ipv4Addr::LOCALHOST, addr.port())))
            .collect();
        assert!(!local.is_empty());
        let conn = timeout(WAIT, self.viewer.connect_with_hints(self.host.id(), None, &local, ALPN_SESSION))
            .await.unwrap().unwrap();
        let mut viewer = SessionIo::open_client(conn).await.unwrap();
        viewer.send_control(&ControlMsg::Hello {
            proto_version: PROTO_VERSION,
            device_name: "viewer".into(),
            os_kind: OsKind::Android,
            capabilities: caps,
        }).await.unwrap();
        let ControlMsg::Hello {capabilities, ..} = timeout(WAIT, viewer.recv_control()).await.unwrap().unwrap() else {
            panic!("host didn't reply with Hello")
        };
        let session = timeout(WAIT, self.accepted.recv()).await.unwrap().unwrap();
        let host_files = self.host_files.attach(id, session.io.connection().clone(), session.permission_guard(),
            session.peer_capabilities, policy);
        let guard = SessionPermissionGuard::for_peer(acl(self.host.id(), Perm::FILE_TRANSFER), self.host.id());
        let viewer_files = self.viewer_files.attach(id, viewer.connection().clone(), guard, capabilities, ReceivePolicy::Viewer);
        Link {viewer, host: session.io, _host_files: host_files, _viewer_files: viewer_files}
    }

    async fn primary(&mut self) -> Link {
        self.link(1, Caps::PRIMARY, ReceivePolicy::ApprovedHost).await
    }

    fn grant(&self, permissions: Perm) {
        assert!(self.server.set_permissions(&self.viewer.id(), permissions).unwrap());
    }

    fn downloads(&self) -> PathBuf {
        self.dir.0.join("host")
    }

    async fn close(self) {
        self.router.shutdown().await.unwrap();
        self.host.close().await;
        self.viewer.close().await;
    }
}

async fn wait_for(hub: &TransferHub, predicate: impl Fn(&TransferInfo) -> bool) -> TransferInfo {
    timeout(WAIT, async {
        loop {
            if let Some(info) = hub.transfers().into_iter().find(&predicate) { return info; }
            sleep(Duration::from_millis(5)).await;
        }
    }).await.unwrap_or_else(|_| panic!("transfer timed out: {:?}", hub.transfers()))
}

async fn finished(hub: &TransferHub, id: u64) -> TransferInfo {
    wait_for(hub, |t| t.id == id && t.state.finished()).await
}

async fn sent(hub: &TransferHub, id: u64) -> TransferInfo {
    let result = finished(hub, id).await;
    assert_eq!(result.state, State::Complete, "{result:?}");
    assert_eq!(result.bytes, result.total);
    result
}

fn file_offer(name: &str, data: &[u8]) -> FileOffer {
    FileOffer {
        file_name: name.into(),
        total_bytes: data.len() as u64,
        blake3_hex: *blake3::hash(data).as_bytes(),
    }
}

fn record(value: &impl Serialize) -> Vec<u8> {
    let payload = postcard::to_allocvec(value).unwrap();
    let mut frame = (payload.len() as u16).to_be_bytes().to_vec();
    frame.extend_from_slice(&payload);
    frame
}

/// A peer that can pause before FIN, interrupt a transfer or send a malformed record.
struct Wire {
    send: SendStream,
    recv: RecvStream,
}

impl Wire {
    async fn raw(link: &Link, data: &[u8]) -> Self {
        let (mut send, recv) = timeout(WAIT, link.viewer.connection().open_bi()).await.unwrap().unwrap();
        timeout(WAIT, send.write_all(data)).await.unwrap().unwrap();
        Self {send, recv}
    }

    async fn offer(link: &Link, offer: &FileOffer) -> Self {
        let mut frame = vec![STREAM_TAG_FILE_TRANSFER];
        frame.extend(record(offer));
        Self::raw(link, &frame).await
    }

    async fn read<T: DeserializeOwned>(&mut self) -> T {
        timeout(WAIT, async {
            let mut size = [0;2];
            self.recv.read_exact(&mut size).await.unwrap();
            let len = u16::from_be_bytes(size) as usize;
            assert!((1..=512).contains(&len));
            let mut data = vec![0; len];
            self.recv.read_exact(&mut data).await.unwrap();
            postcard::from_bytes(&data).unwrap()
        }).await.expect("timed out waiting for file record")
    }

    async fn begin(&mut self) {
        let accept: FileAccept = self.read().await;
        assert_eq!(accept.resume_offset, 0);
        timeout(WAIT, self.send.write_all(&record(&FileStart {offset:0}))).await.unwrap().unwrap();
    }

    async fn rejected(mut self) {
        let result = timeout(WAIT, self.recv.read(&mut [0;1])).await.unwrap();
        assert!(matches!(result, Err(ReadError::Reset(_))), "expected RESET_STREAM: {result:?}");
        assert!(timeout(WAIT, self.send.stopped()).await.unwrap().unwrap().is_some(), "expected STOP_SENDING");
    }
}

#[test]
fn file_limits_and_cross_platform_name_rules() {
    assert_eq!(CHUNK_BYTES, 65_536);
    assert_eq!(CONFIRM_ABOVE_BYTES, 100_000_000);
    assert_eq!(MAX_FILE_BYTES, 4_294_967_296);
    let mut offer = file_offer("ok.bin", &[]);
    offer.total_bytes = MAX_FILE_BYTES;
    offer.validate().unwrap();
    offer.total_bytes += 1;
    assert!(offer.validate().is_err());

    for name in ["", ".", "..", "../x", "a/b", r"a\b", "c:win", "a:b", "notes.txt:hidden", "report.",
        "trailing ", "a?", "a*", "a<b", "a>b", "x|y", "a\"b", "pending.RMPART", "a\u{202e}exe"] {
        assert!(validate_file_name(name).is_err(), "{name:?}");
    }
    for control in 0u8..=31 {
        assert!(validate_file_name(&format!("a{}b", char::from(control))).is_err());
    }
    for stem in ["cOn", "NUL", "AUX", "Prn", "com¹", "Lpt²", "COM³", "CONIN$", "CONOUT$"] {
        for suffix in ["", ".txt", " .bin", ".doc.pdf"] {
            assert!(validate_file_name(&format!("{stem}{suffix}")).is_err(), "{stem}{suffix}");
        }
    }
    for n in 1..=9 {
        for stem in ["com", "Lpt"] {
            assert!(validate_file_name(&format!("{stem}{n}.bin")).is_err());
        }
    }
    validate_file_name(&"x".repeat(255)).unwrap();
    assert!(validate_file_name(&"á".repeat(128)).is_err());
    for name in ["COM10.txt", "computer", "LPT0", ".config", "Tài liệu 2026.pdf", "CONTEXT.bin"] {
        validate_file_name(name).unwrap();
    }
}

#[tokio::test]
async fn ten_megabytes_both_directions_no_overwrite_and_empty_file() {
    let mut pair = Pair::new().await;
    let _link = pair.primary().await;
    let data: Vec<_> = (0..10_000_000).map(|i| (i * 17 + i / 89) as u8).collect();
    let name = "Tài liệu.bin";
    let source = pair.dir.0.join(name);
    let destination = pair.downloads().join(name);
    fs::write(&source, &data).unwrap();
    fs::create_dir(pair.downloads()).unwrap();
    fs::write(&destination, b"keep me").unwrap();
    let id = pair.viewer_files.send_path(1, &source).unwrap();
    let tx = sent(&pair.viewer_files, id).await;
    assert_eq!(tx.total, 10_000_000);
    assert_eq!(fs::read(&destination).unwrap(), b"keep me");
    let renamed = pair.downloads().join("Tài liệu (1).bin");
    assert_eq!(fs::read(&renamed).unwrap(), data);
    let reply = pair.host_files.send_file(1, "copy.bin", fs::File::open(&renamed).unwrap()).unwrap();
    sent(&pair.host_files, reply).await;
    assert_eq!(fs::read(pair.dir.0.join("viewer/copy.bin")).unwrap(), data);
    let empty = pair.dir.0.join("empty");
    fs::write(&empty, []).unwrap();
    let id = pair.viewer_files.send_path(1, &empty).unwrap();
    sent(&pair.viewer_files, id).await;
    assert_eq!(fs::metadata(pair.downloads().join("empty")).unwrap().len(), 0);
    pair.close().await;
}

#[tokio::test]
async fn interrupted_connection_resumes_by_digest_and_restarts_after_bad_prefix() {
    let mut pair = Pair::new().await;
    for corrupt in [false, true] {
        let first = pair.primary().await;
        let data = vec![if corrupt {13} else {7}; 20 * CHUNK_BYTES + 13];
        let original = file_offer("early.bin", &data);
        let mut wire = Wire::offer(&first, &original).await;
        wire.begin().await;
        let mut prefix = data[..3 * CHUNK_BYTES + 117].to_owned();
        if corrupt { prefix[1234] ^= 1; }
        timeout(WAIT, wire.send.write_all(&prefix)).await.unwrap().unwrap();
        let partial = wait_for(&pair.host_files, |t| !t.state.finished() && t.bytes == prefix.len() as u64).await;
        assert!(!pair.downloads().join("early.bin").exists());
        first.viewer.close(0, "connection interrupted before FIN");
        assert_ne!(finished(&pair.host_files,partial.id).await.state, State::Complete);
        drop(wire);
        drop(first);

        // A new connection, session ID and name must still find the peer's partial by content.
        let _second = pair.link(2, Caps::PRIMARY, ReceivePolicy::ApprovedHost).await;
        let name = if corrupt { "restart.bin" } else { "resume.bin" };
        let source = pair.dir.0.join(name);
        fs::write(&source, &data).unwrap();
        let id = pair.viewer_files.send_path(2, &source).unwrap();
        let transfer = sent(&pair.viewer_files, id).await;
        assert_eq!(transfer.resumed, if corrupt {0} else {prefix.len() as u64});
        assert_eq!(fs::read(pair.downloads().join(name)).unwrap(), data);
        assert!(!pair.downloads().join("early.bin").exists());
    }
    pair.close().await;
}

#[tokio::test]
async fn wrong_digest_excess_and_short_eof_are_never_published() {
    let mut pair = Pair::new().await;
    let link = pair.primary().await;
    let bytes = vec![72u8; CHUNK_BYTES + 3];
    for (name, delta) in [("bad-hash.bin", 0), ("excess.bin", 1), ("short.bin", -1)] {
        let mut wire = Wire::offer(&link, &file_offer(name, &bytes)).await;
        wire.begin().await;
        let mut payload = bytes.clone();
        match delta {
            0 => payload[CHUNK_BYTES] ^= 1,
            1 => payload.push(0),
            _ => { payload.pop(); }
        }
        timeout(WAIT, wire.send.write_all(&payload)).await.unwrap().unwrap();
        if delta <= 0 { wire.send.finish().unwrap(); }
        let reply: FileComplete = wire.read().await;
        assert!(!reply.ok && reply.error.is_some());
        if delta == 1 {
            assert!(timeout(WAIT, wire.send.stopped()).await.unwrap().unwrap().is_some());
        }
        let result = wait_for(&pair.host_files, |t| t.name == name && t.state.finished()).await;
        assert_eq!(result.state, State::Failed);
        assert!(!pair.downloads().join(name).exists());
        let files = fs::read_dir(pair.downloads()).unwrap().map(|e| e.unwrap().path()).collect::<Vec<_>>();
        if delta < 0 {
            assert_eq!(files.len(),1);
            assert_eq!(files[0].extension().unwrap(), "rmpart");
            assert_eq!(fs::read(&files[0]).unwrap(), payload);
        } else {
            assert!(files.is_empty(), "corrupt or oversized partial retained: {files:?}");
        }
    }
    pair.close().await;
}

#[tokio::test]
async fn no_access_for_legacy_secondary_denied_or_malformed_streams() {
    let mut pair = Pair::new().await;
    let offer = file_offer("blocked.txt", b"private");
    for caps in [Caps::from_bits(0x1f), Caps::empty()] {
        let link = pair.link(1, caps, ReceivePolicy::ApprovedHost).await;
        assert!(pair.host_files.sessions().is_empty());
        Wire::offer(&link, &offer).await.rejected().await;
    }
    let link = pair.primary().await;
    pair.grant(Perm::DEFAULT_PAIRED);
    assert!(pair.host_files.sessions().is_empty());
    assert!(pair.host_files.send_path(1, "not-opened.txt").is_err());
    Wire::raw(&link, &[STREAM_TAG_FILE_TRANSFER]).await.rejected().await;
    pair.grant(Perm::FILE_TRANSFER);
    assert_eq!(pair.host_files.sessions().len(), 1);
    for frame in [vec![0xff], vec![STREAM_TAG_FILE_TRANSFER, 0xff, 0xff], vec![STREAM_TAG_FILE_TRANSFER, 0, 0]] {
        Wire::raw(&link, &frame).await.rejected().await;
    }
    let mut huge = file_offer("big.bin", b"x");
    huge.total_bytes = MAX_FILE_BYTES + 1;
    Wire::offer(&link, &huge).await.rejected().await;
    Wire::offer(&link, &file_offer("../bad.bin", b"x")).await.rejected().await;
    assert!(pair.host_files.transfers().is_empty());
    assert!(!pair.downloads().exists());
    // The rejection affects only the auxiliary stream.
    assert!(link.host.connection().close_reason().is_none());
    let mut valid = Wire::offer(&link, &offer).await;
    valid.begin().await;
    let id = wait_for(&pair.host_files, |t| t.state == State::Transferring).await.id;
    assert!(pair.host_files.cancel(id));
    assert_eq!(finished(&pair.host_files, id).await.state, State::Cancelled);
    valid.rejected().await;
    pair.close().await;
}
