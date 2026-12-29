//! `rustmote/session/1` transport: ACL gate, handshake, reliable control
//! stream and unreliable datagram send/receive with dynamic MTU checks.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::endpoint::{Connection, RecvStream, SendDatagramError, SendStream, VarInt};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::EndpointId;
use rustmote_core::{
    PeerPermissions, SessionError, SessionEvent, SessionRole, SessionState,
};
use rustmote_proto::{
    ControlMsg, DATAGRAM_HEADER_LEN, Datagram, DatagramHeader, HostCapabilities, MAX_CONTROL_FRAME,
    OsKind, PROTO_VERSION, ProtoError, decode_control, encode_control,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

use crate::TransportError;
use crate::acl::{AclStore, PairedPeer, PermissionLease, peer_key};
use crate::pairing::unix_now_secs;

pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
/// Close reason codes sent on the QUIC connection.
pub const CLOSE_NOT_PAIRED: u32 = 1;
pub const CLOSE_HANDSHAKE_FAILED: u32 = 2;
pub const CLOSE_HANDSHAKE_TIMEOUT: u32 = 3;
pub const CLOSE_NO_CONSUMER: u32 = 4;
pub const CLOSE_REVOKED: u32 = 5;
pub const CLOSE_DECLINED: u32 = 6;
pub const SESSION_CONSENT_TIMEOUT: Duration = Duration::from_secs(30);

/// One authenticated request. Dropping the response fails closed.
#[derive(Debug)]
pub struct SessionConsentRequest {
    pub peer: PairedPeer,
    pub respond: oneshot::Sender<bool>,
    pub expires_at: Instant,
}

/// Bidirectional session channel: one reliable control stream plus the
/// connection's unreliable datagram plane (no head-of-line blocking).
///
/// Use [`SessionIo::into_split`] for concurrent full-duplex control and
/// datagram I/O; the receive half's [`SessionControlRx::recv_control`] is
/// cancel-safe.
pub struct SessionIo {
    conn: Connection,
    tx: SessionControlTx,
    rx: SessionControlRx,
}

impl fmt::Debug for SessionIo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionIo")
            .field("remote", &self.conn.remote_id())
            .field("max_datagram_size", &self.conn.max_datagram_size())
            .finish()
    }
}

impl SessionIo {
    /// Client side: open a bidirectional control stream.
    pub async fn open_client(conn: Connection) -> Result<Self, TransportError> {
        let (send, recv) = conn
            .open_bi()
            .await
            .map_err(TransportError::from_display)?;
        Ok(Self::from_streams(conn, send, recv))
    }

    /// Host side: accept the client's bidirectional control stream.
    pub async fn accept_host(conn: Connection) -> Result<Self, TransportError> {
        let (send, recv) = conn
            .accept_bi()
            .await
            .map_err(TransportError::from_display)?;
        Ok(Self::from_streams(conn, send, recv))
    }

    /// Build from an already-opened bidirectional stream pair.
    #[must_use]
    pub fn from_streams(conn: Connection, send: SendStream, recv: RecvStream) -> Self {
        let tx = SessionControlTx {
            conn: conn.clone(),
            send,
        };
        let rx = SessionControlRx {
            conn: conn.clone(),
            recv,
            buf: Vec::new(),
            setup: VecDeque::new(),
        };
        Self { conn, tx, rx }
    }

    /// Split into independent send/receive/datagram handles for full-duplex I/O.
    #[must_use]
    pub fn into_split(self) -> (SessionControlTx, SessionControlRx, SessionDatagrams) {
        let Self { conn, tx, rx } = self;
        (tx, rx, SessionDatagrams { conn })
    }

    #[must_use]
    pub fn remote_id(&self) -> EndpointId {
        self.conn.remote_id()
    }

    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Send a length-prefixed control message on the reliable stream.
    pub async fn send_control(&mut self, msg: &ControlMsg) -> Result<(), TransportError> {
        self.tx.send_control(msg).await
    }

    /// Receive one length-prefixed, bounds-checked control message.
    /// Cancel-safe: partial frames are retained in the receiver across drops.
    pub async fn recv_control(&mut self) -> Result<ControlMsg, TransportError> {
        self.rx.recv_control().await
    }

    /// Connection's current maximum datagram size (direct or relay path).
    #[must_use]
    pub fn max_datagram_size(&self) -> Option<usize> {
        self.conn.max_datagram_size()
    }

    /// Maximum payload bytes that fit after the 20-byte datagram header.
    pub fn datagram_payload_budget(&self) -> Result<usize, TransportError> {
        datagram_payload_budget(&self.conn)
    }

    /// Non-blocking datagram send; oversized or buffer-blocked sends fail fast.
    pub fn try_send_datagram(
        &self,
        header: &DatagramHeader,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        send_datagram_nonblocking(&self.conn, header, payload)
    }

    /// Async datagram send that waits for send-buffer space.
    pub async fn send_datagram_wait(
        &self,
        header: &DatagramHeader,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        send_datagram_async(&self.conn, header, payload).await
    }

    /// Receive one video/cursor/audio datagram (zero-copy parse).
    pub async fn recv_datagram(&self) -> Result<Datagram, TransportError> {
        recv_datagram(&self.conn).await
    }

    pub fn close(&self, code: u32, reason: &str) {
        self.conn.close(VarInt::from_u32(code), reason.as_bytes());
    }
}

/// Reliable control-stream writer (half of a split [`SessionIo`]).
pub struct SessionControlTx {
    conn: Connection,
    send: SendStream,
}

impl SessionControlTx {
    /// Send a length-prefixed control message on the reliable stream.
    pub async fn send_control(&mut self, msg: &ControlMsg) -> Result<(), TransportError> {
        let frame = encode_control(msg)?;
        self.send
            .write_all(&frame)
            .await
            .map_err(|e| TransportError::Io(e.to_string()))
    }

    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Reliable control-stream reader (half of a split [`SessionIo`]).
pub struct SessionControlRx {
    conn: Connection,
    recv: RecvStream,
    /// Accumulated stream bytes retained across cancelled `recv_control` calls.
    buf: Vec<u8>,
    setup: VecDeque<ControlMsg>,
}

impl SessionControlRx {
    /// Receive one length-prefixed, bounds-checked control message.
    ///
    /// Cancel-safe: every byte read is stored in `self.buf` before the next
    /// await, so dropping the future in a `tokio::select!` never loses framing.
    pub async fn recv_control(&mut self) -> Result<ControlMsg, TransportError> {
        if let Some(msg) = self.setup.pop_front() {
            return Ok(msg);
        }
        loop {
            if self.buf.len() >= 4 {
                let len = u32::from_le_bytes([
                    self.buf[0], self.buf[1], self.buf[2], self.buf[3],
                ]) as usize;
                if len == 0 {
                    self.buf.clear();
                    return Err(TransportError::Proto(ProtoError::Malformed(
                        "zero-length control frame",
                    )));
                }
                if len > MAX_CONTROL_FRAME {
                    self.buf.clear();
                    return Err(TransportError::Proto(ProtoError::FrameTooLarge(len)));
                }
                let total = 4 + len;
                if self.buf.len() >= total {
                    let frame: Vec<u8> = self.buf.drain(..total).collect();
                    return Ok(decode_control(&frame)?);
                }
            }
            let mut chunk = [0u8; 4096];
            match self.recv.read(&mut chunk).await {
                Ok(Some(n)) => self.buf.extend_from_slice(&chunk[..n]),
                Ok(None) => {
                    if self.buf.is_empty() {
                        return Err(TransportError::StreamClosed);
                    }
                    self.buf.clear();
                    return Err(TransportError::Proto(ProtoError::Truncated));
                }
                Err(err) => return Err(TransportError::Io(err.to_string())),
            }
        }
    }

    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }
}

/// Unreliable datagram handle (half of a split [`SessionIo`]).
///
/// `Clone` shares the same connection, letting a host pipeline hold a sink
/// while the session loop keeps receiving inbound datagrams.
#[derive(Clone)]
pub struct SessionDatagrams {
    conn: Connection,
}

impl SessionDatagrams {
    #[must_use]
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Connection's current maximum datagram size (direct or relay path).
    #[must_use]
    pub fn max_datagram_size(&self) -> Option<usize> {
        self.conn.max_datagram_size()
    }

    /// Maximum payload bytes that fit after the 20-byte datagram header.
    pub fn datagram_payload_budget(&self) -> Result<usize, TransportError> {
        datagram_payload_budget(&self.conn)
    }

    /// Non-blocking datagram send; oversized or buffer-blocked sends fail fast.
    pub fn try_send_datagram(
        &self,
        header: &DatagramHeader,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        send_datagram_nonblocking(&self.conn, header, payload)
    }

    /// Async datagram send that waits for send-buffer space.
    pub async fn send_datagram_wait(
        &self,
        header: &DatagramHeader,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        send_datagram_async(&self.conn, header, payload).await
    }

    /// Receive one video/cursor/audio datagram (zero-copy parse).
    pub async fn recv_datagram(&self) -> Result<Datagram, TransportError> {
        recv_datagram(&self.conn).await
    }

    pub fn close(&self, code: u32, reason: &str) {
        self.conn.close(VarInt::from_u32(code), reason.as_bytes());
    }
}

fn datagram_payload_budget(conn: &Connection) -> Result<usize, TransportError> {
    let max = conn
        .max_datagram_size()
        .ok_or(TransportError::DatagramsUnavailable)?;
    max.checked_sub(DATAGRAM_HEADER_LEN)
        .filter(|budget| *budget > 0)
        .ok_or(TransportError::DatagramsUnavailable)
}

fn encode_datagram_checked(
    conn: &Connection,
    header: &DatagramHeader,
    payload: &[u8],
) -> Result<Bytes, TransportError> {
    let max = conn
        .max_datagram_size()
        .ok_or(TransportError::DatagramsUnavailable)?;
    let total = DATAGRAM_HEADER_LEN + payload.len();
    if total > max {
        return Err(TransportError::DatagramTooLarge { size: total, max });
    }
    Ok(Datagram::encode(header, payload)?)
}

fn send_datagram_nonblocking(
    conn: &Connection,
    header: &DatagramHeader,
    payload: &[u8],
) -> Result<(), TransportError> {
    let bytes = encode_datagram_checked(conn, header, payload)?;
    conn.send_datagram(bytes).map_err(map_send_datagram)
}

async fn send_datagram_async(
    conn: &Connection,
    header: &DatagramHeader,
    payload: &[u8],
) -> Result<(), TransportError> {
    let bytes = encode_datagram_checked(conn, header, payload)?;
    conn.send_datagram_wait(bytes)
        .await
        .map_err(map_send_datagram)
}

async fn recv_datagram(conn: &Connection) -> Result<Datagram, TransportError> {
    let bytes = conn
        .read_datagram()
        .await
        .map_err(TransportError::from_display)?;
    Ok(Datagram::parse(bytes)?)
}

fn map_send_datagram(err: SendDatagramError) -> TransportError {
    match err {
        SendDatagramError::TooLarge => TransportError::DatagramsUnavailable,
        SendDatagramError::UnsupportedByPeer | SendDatagramError::Disabled => {
            TransportError::DatagramsUnavailable
        }
        other => TransportError::Iroh(other.to_string()),
    }
}

/// Owned permission checker detached from the session I/O so a host loop can
/// split the streams yet still evaluate the live ACL with the single transport
/// policy implementation.
#[derive(Debug, Clone)]
pub struct SessionPermissionGuard {
    id: EndpointId,
    pairing: Option<PermissionLease>,
    acl: Arc<RwLock<AclStore>>,
}

impl SessionPermissionGuard {
    /// For the authenticated remote ID of a primary outgoing connection.
    /// The local ACL is authoritative in both directions.
    pub fn for_peer(acl: Arc<RwLock<AclStore>>, id: EndpointId) -> Self {
        let pairing = acl.read().unwrap_or_else(|p| p.into_inner()).lease(&id, PeerPermissions::NONE);
        Self { acl, id, pairing }
    }

    pub fn lease(&self, permission: PeerPermissions) -> Option<PermissionLease> {
        let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
        if !self.pairing.as_ref()?.active() { return None; }
        acl.lease(&self.id, permission)
    }

    pub fn peer_id(&self) -> EndpointId {
        self.id
    }

    pub fn changes(&self) -> watch::Receiver<()> {
        self.acl.read().unwrap_or_else(|p| p.into_inner()).subscribe()
    }

    #[must_use]
    pub fn has_permission(&self, permission: PeerPermissions) -> bool {
        self.current_permissions().is_some_and(|bits| bits.contains(permission))
    }

    /// Current permission bits from the live ACL.
    #[must_use]
    pub fn current_permissions(&self) -> Option<PeerPermissions> {
        let acl = self
            .acl
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !self.pairing.as_ref()?.active() { return None; }
        acl.get(&self.id).map(|paired| paired.permissions)
    }

    /// Permission-gated check for an inbound control message.
    pub fn check_control_permission(&self, msg: &ControlMsg) -> Result<(), SessionError> {
        let required = match msg {
            ControlMsg::SelectMonitor { .. }
            | ControlMsg::PliRequest { .. }
            | ControlMsg::BitrateHint { .. } => Some(PeerPermissions::VIEW_SCREEN),
            ControlMsg::InputBatch { .. } | ControlMsg::InputMode { .. } => {
                Some(PeerPermissions::CONTROL_INPUT)
            }
            ControlMsg::ClipboardText { .. } => Some(PeerPermissions::CLIPBOARD),
            ControlMsg::VirtualDisplayRequest { .. } | ControlMsg::VirtualDisplayStop => {
                Some(PeerPermissions::EXTENDED_DISPLAY)
            }
            ControlMsg::AudioStart { .. }
            | ControlMsg::AudioStop { .. }
            | ControlMsg::AudioState { .. } => Some(PeerPermissions::AUDIO),
            ControlMsg::Hello { .. } => return Err(SessionError::WrongPhase("duplicate hello")),
            ControlMsg::DisplayTopology { .. }
            | ControlMsg::VirtualDisplayAck { .. }
            | ControlMsg::Heartbeat { .. }
            | ControlMsg::HeartbeatAck { .. }
            | ControlMsg::HostMetrics { .. } => None,
        };
        let Some(required) = required else {
            return Ok(());
        };
        let Some(permissions) = self.current_permissions() else {
            return Err(SessionError::PermissionDenied("peer is no longer paired"));
        };
        if !permissions.contains(required) {
            return Err(SessionError::PermissionDenied("permission bit not granted"));
        }
        Ok(())
    }
}

/// An authenticated session handed to the application after ACL + Hello.
#[derive(Debug)]
pub struct AcceptedSession {
    pub io: SessionIo,
    pub peer: PairedPeer,
    pub state: SessionState,
    pub peer_capabilities: HostCapabilities,
    acl: Arc<RwLock<AclStore>>,
}

impl AcceptedSession {
    /// Permission checker usable after [`SessionIo::into_split`] consumes the I/O.
    #[must_use]
    pub fn permission_guard(&self) -> SessionPermissionGuard {
        SessionPermissionGuard::for_peer(self.acl.clone(), self.io.remote_id())
    }

    #[must_use]
    pub fn has_permission(&self, permission: PeerPermissions) -> bool {
        self.state.is_active() && self.permission_guard().has_permission(permission)
    }

    /// Current permission bits from the live ACL (reflects `SessionServer::set_permissions`).
    #[must_use]
    pub fn current_permissions(&self) -> Option<PeerPermissions> {
        self.permission_guard().current_permissions()
    }

    /// Permission-gated check for an inbound control message, evaluated
    /// against the live ACL so revocation and permission edits apply immediately.
    pub fn check_control_permission(&self, msg: &ControlMsg) -> Result<(), SessionError> {
        self.permission_guard().check_control_permission(msg)
    }
}

/// Host-side `rustmote/session/1` handler: ACL gate before reading any stream,
/// Hello handshake via [`SessionState`], active connection registry and live
/// revocation.
pub struct SessionServer {
    device_name: String,
    os_kind: OsKind,
    capabilities: HostCapabilities,
    acl: Arc<RwLock<AclStore>>,
    active: Arc<Mutex<HashMap<[u8; 32], Vec<Connection>>>>,
    accepted_tx: mpsc::Sender<AcceptedSession>,
    handshake_timeout: Duration,
    consent: Option<mpsc::Sender<SessionConsentRequest>>,
}

impl fmt::Debug for SessionServer {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionServer")
            .field("device_name", &self.device_name)
            .field("os_kind", &self.os_kind)
            .field("handshake_timeout", &self.handshake_timeout)
            .finish()
    }
}

fn prune_closed_locked(map: &mut HashMap<[u8; 32], Vec<Connection>>) {
    map.retain(|_, conns| {
        conns.retain(|conn| conn.close_reason().is_none());
        !conns.is_empty()
    });
}

impl SessionServer {
    pub fn new(
        device_name: impl Into<String>,
        os_kind: OsKind,
        capabilities: HostCapabilities,
        acl: Arc<RwLock<AclStore>>,
    ) -> (Self, mpsc::Receiver<AcceptedSession>) {
        let (tx, rx) = mpsc::channel(16);
        (
            Self {
                device_name: device_name.into(),
                os_kind,
                capabilities,
                acl,
                active: Arc::new(Mutex::new(HashMap::new())),
                accepted_tx: tx,
                handshake_timeout: DEFAULT_HANDSHAKE_TIMEOUT,
                consent: None,
            },
            rx,
        )
    }

    /// Hosts using interactive session approval install this before routing.
    #[must_use]
    pub fn with_consent(mut self, consent: mpsc::Sender<SessionConsentRequest>) -> Self {
        self.consent = Some(consent);
        self
    }

    async fn request_consent(
        &self,
        channel: &mpsc::Sender<SessionConsentRequest>,
        peer: &PairedPeer,
        io: &mut SessionIo,
    ) -> bool {
        let (respond, mut decision) = oneshot::channel();
        let request = SessionConsentRequest {
            peer: peer.clone(),
            respond,
            expires_at: Instant::now() + SESSION_CONSENT_TIMEOUT,
        };
        let mut changes = {
            let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
            if !acl.contains(&io.remote_id()) || channel.try_send(request).is_err() {
                return false;
            }
            acl.subscribe()
        };
        // v1 starts heartbeats immediately after Hello. Acknowledge those while
        // waiting and retain only bounded setup messages. Never replay input,
        // clipboard contents or microphone state collected before consent.
        let mut setup = VecDeque::new();
        let approved = timeout(SESSION_CONSENT_TIMEOUT, async {
            loop {
                tokio::select! {
                    biased;
                    result = &mut decision => return result.unwrap_or(false),
                    _ = changes.changed() => {
                        let acl = self.acl.read().unwrap_or_else(|p| p.into_inner());
                        if !acl.contains(&io.remote_id()) { return false; }
                    }
                    msg = io.recv_control() => match msg {
                        Ok(ControlMsg::Heartbeat { ts_us }) => {
                            if io.send_control(&ControlMsg::HeartbeatAck { echo_ts_us: ts_us }).await.is_err() {
                                return false;
                            }
                        }
                        Ok(msg @ (ControlMsg::SelectMonitor { .. } | ControlMsg::InputMode { .. }
                            | ControlMsg::VirtualDisplayRequest { .. } | ControlMsg::VirtualDisplayStop
                            | ControlMsg::AudioStart { .. } | ControlMsg::AudioStop { .. })) => {
                            if setup.len() >= 8 { return false; }
                            setup.push_back(msg);
                        }
                        Err(_) | Ok(ControlMsg::Hello { .. }) => return false,
                        Ok(_) => {}
                    },
                }
            }
        }).await.unwrap_or(false);
        if approved {
            io.rx.setup = setup;
        }
        approved
    }

    #[must_use]
    pub fn acl(&self) -> &Arc<RwLock<AclStore>> {
        &self.acl
    }

    #[must_use]
    pub fn active_connection_count(&self, id: &EndpointId) -> usize {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_closed_locked(&mut active);
        active.get(id.as_bytes()).map_or(0, Vec::len)
    }

    fn remove_connection(&self, id: &EndpointId, stable_id: usize) {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(conns) = active.get_mut(id.as_bytes()) {
            conns.retain(|conn| conn.stable_id() != stable_id);
            if conns.is_empty() {
                active.remove(id.as_bytes());
            }
        }
    }

    /// Accept one incoming session connection.
    pub async fn accept_connection(&self, conn: Connection) -> Result<(), TransportError> {
        let remote = conn.remote_id();
        let (peer, pairing, unattended) = {
            let acl = self
                .acl
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            (acl.get(&remote).cloned(), acl.lease(&remote, PeerPermissions::NONE),
             acl.lease(&remote, PeerPermissions::UNATTENDED))
        };
        let Some(mut peer) = peer else {
            // Reject before accepting any stream or reading any control bytes.
            conn.close(VarInt::from_u32(CLOSE_NOT_PAIRED), b"rustmote: not paired");
            return Ok(());
        };

        let now = Instant::now();
        let handshake = async {
            let mut io = SessionIo::accept_host(conn.clone()).await?;
            let mut state = SessionState::new(SessionRole::Host, now);
            state.step(SessionEvent::HelloSent, Instant::now())?;
            io.send_control(&ControlMsg::Hello {
                proto_version: PROTO_VERSION,
                device_name: self.device_name.clone(),
                os_kind: self.os_kind,
                capabilities: self.capabilities,
            })
            .await?;
            let msg = io.recv_control().await?;
            let ControlMsg::Hello {
                proto_version,
                device_name,
                capabilities,
                ..
            } = msg
            else {
                return Err(TransportError::Session(SessionError::InvalidHello(
                    "first control message must be Hello",
                )));
            };
            state.step(
                SessionEvent::HelloReceived {
                    proto_version,
                    device_name_len: device_name.len(),
                },
                Instant::now(),
            )?;
            Ok::<_, TransportError>((io, state, capabilities))
        };

        let (mut io, mut state, peer_capabilities) = match timeout(self.handshake_timeout, handshake).await {
            Ok(Ok(value)) => value,
            Ok(Err(err)) => {
                conn.close(
                    VarInt::from_u32(CLOSE_HANDSHAKE_FAILED),
                    b"rustmote: handshake failed",
                );
                return Err(err);
            }
            Err(_) => {
                conn.close(
                    VarInt::from_u32(CLOSE_HANDSHAKE_TIMEOUT),
                    b"rustmote: handshake timeout",
                );
                return Err(TransportError::Timeout("session handshake"));
            }
        };

        let mut auto_approved = false;
        if let Some(channel) = &self.consent {
            auto_approved = peer.permissions.contains(PeerPermissions::UNATTENDED);
            if !auto_approved && !self.request_consent(channel, &peer, &mut io).await {
                conn.close(VarInt::from_u32(CLOSE_DECLINED), b"rustmote: session declined");
                return Ok(());
            }
        }

        // Atomically re-check ACL, update last_seen (persisted off the async
        // worker), and register the connection under the same lock ordering
        // as `revoke_peer` (ACL write -> active mutex). A peer revoked during
        // the handshake is rejected here before any `AcceptedSession` is sent.
        let acl = Arc::clone(&self.acl);
        let active = Arc::clone(&self.active);
        let conn_register = conn.clone();
        let now_us = unix_now_secs().saturating_mul(1_000_000);
        let registration = tokio::task::spawn_blocking(
            move || -> Result<Option<PairedPeer>, TransportError> {
                let mut acl_guard = acl
                    .write()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if !pairing.is_some_and(|p| p.active())
                    || (auto_approved && !unattended.is_some_and(|p| p.active()))
                {
                    return Ok(None);
                }
                if !acl_guard.touch(&remote, now_us)? {
                    return Ok(None);
                }
                let Some(updated) = acl_guard.get(&remote).cloned() else {
                    return Ok(None);
                };
                {
                    let mut active_guard = active
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    prune_closed_locked(&mut active_guard);
                    active_guard
                        .entry(peer_key(&remote))
                        .or_default()
                        .push(conn_register);
                }
                Ok(Some(updated))
            },
        )
        .await;
        let updated = match registration {
            Ok(Ok(Some(updated))) => updated,
            Ok(Ok(None)) => {
                conn.close(
                    VarInt::from_u32(CLOSE_REVOKED),
                    b"rustmote: peer revoked",
                );
                return Err(TransportError::NotPaired);
            }
            Ok(Err(err)) => {
                conn.close(
                    VarInt::from_u32(CLOSE_HANDSHAKE_FAILED),
                    b"rustmote: acl failure",
                );
                return Err(err);
            }
            Err(join_err) => {
                conn.close(
                    VarInt::from_u32(CLOSE_HANDSHAKE_FAILED),
                    b"rustmote: acl failure",
                );
                return Err(TransportError::Io(join_err.to_string()));
            }
        };
        peer = updated;

        // Close the revoke-after-register window: if the peer was removed after
        // registration but before we emit the session, drop it now.
        let still_paired = {
            let acl_guard = self
                .acl
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            acl_guard.contains(&remote)
        };
        if !still_paired {
            self.remove_connection(&remote, conn.stable_id());
            conn.close(
                VarInt::from_u32(CLOSE_REVOKED),
                b"rustmote: peer revoked",
            );
            return Err(TransportError::NotPaired);
        }

        // Prune the registry as soon as this connection closes (normal
        // disconnect, idle timeout, or revocation).
        {
            let active_watch = Arc::clone(&self.active);
            let conn_watch = conn.clone();
            tokio::spawn(async move {
                let _ = conn_watch.closed().await;
                let mut guard = active_watch
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                prune_closed_locked(&mut guard);
            });
        }

        state.step(SessionEvent::Authorized { permissions: peer.permissions }, Instant::now())?;
        let accepted = AcceptedSession {
            io,
            peer,
            peer_capabilities,
            state,
            acl: Arc::clone(&self.acl),
        };
        if self.accepted_tx.send(accepted).await.is_err() {
            self.remove_connection(&remote, conn.stable_id());
            conn.close(
                VarInt::from_u32(CLOSE_NO_CONSUMER),
                b"rustmote: no session consumer",
            );
            return Err(TransportError::InvalidInput("no session consumer"));
        }
        Ok(())
    }

    /// Close every active connection for `id` (used on revocation/disconnect).
    pub fn close_peer_connections(&self, id: &EndpointId) -> usize {
        let mut active = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        prune_closed_locked(&mut active);
        let conns = active.remove(id.as_bytes()).unwrap_or_default();
        let count = conns.len();
        for conn in conns {
            conn.close(VarInt::from_u32(CLOSE_REVOKED), b"rustmote: revoked");
        }
        count
    }

    /// Instant revocation: remove from ACL and terminate active connections.
    pub fn revoke_peer(&self, id: &EndpointId) -> Result<bool, TransportError> {
        let mut acl = self
            .acl
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let removed = acl.revoke(id)?.is_some();
        self.close_peer_connections(id);
        Ok(removed)
    }

    /// Update a paired peer's permissions live; active sessions read the ACL
    /// on every permission check.
    pub fn set_permissions(
        &self,
        id: &EndpointId,
        permissions: PeerPermissions,
    ) -> Result<bool, TransportError> {
        let mut acl = self
            .acl
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        acl.set_permissions(id, permissions)
    }
}

impl ProtocolHandler for SessionServer {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.accept_connection(connection)
            .await
            .map_err(AcceptError::from_err)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn active_guard(permissions: PeerPermissions) -> (SessionPermissionGuard, EndpointId) {
        let id = iroh::SecretKey::generate().public();
        let peer = PairedPeer {
            endpoint_id: *id.as_bytes(),
            display_name: "viewer".to_string(),
            permissions,
            paired_at_us: 0,
            last_seen_us: 0,
        };
        let mut acl = AclStore::in_memory();
        acl.allow(peer.clone()).unwrap();
        (SessionPermissionGuard::for_peer(Arc::new(RwLock::new(acl)), id), id)
    }

    #[test]
    fn audio_grant_is_live_and_revoke_is_fail_closed() {
        use rustmote_proto::AudioChannel::Mic;
        let (guard, id) = active_guard(PeerPermissions::DEFAULT_PAIRED);
        let mut changes = guard.changes();
        let messages = [
            ControlMsg::AudioStart { channel: Mic, sample_rate_hz: 48_000, channels: 1 },
            ControlMsg::AudioStop { channel: Mic },
            ControlMsg::AudioState { channel: Mic, active: true },
        ];
        assert!(messages.iter().all(|m| guard.check_control_permission(m).is_err()));
        guard.acl.write().unwrap().set_permissions(&id, PeerPermissions::AUDIO).unwrap();
        assert!(changes.has_changed().unwrap());
        changes.borrow_and_update();
        assert!(messages.iter().all(|m| guard.check_control_permission(m).is_ok()));
        guard.acl.write().unwrap().revoke(&id).unwrap();
        assert!(changes.has_changed().unwrap());
        assert!(!guard.has_permission(PeerPermissions::AUDIO));
        assert!(messages.iter().all(|m| guard.check_control_permission(m).is_err()));
    }

    #[test]
    fn input_mode_is_permission_gated_by_live_acl() {
        let (guard, id) = active_guard(PeerPermissions::VIEW_SCREEN);
        assert!(
            guard
                .check_control_permission(&ControlMsg::InputMode {
                    raw_scancode: true
                })
                .is_err(),
            "InputMode must require CONTROL_INPUT"
        );
        assert!(
            guard
                .check_control_permission(&ControlMsg::SelectMonitor {
                    monitor_id: 0,
                    max_width: 1280,
                    max_height: 720,
                    target_fps: 60,
                })
                .is_ok()
        );
        guard
            .acl
            .write()
            .unwrap()
            .set_permissions(&id, PeerPermissions::CONTROL_INPUT)
            .unwrap();
        assert!(
            guard
                .check_control_permission(&ControlMsg::InputMode {
                    raw_scancode: true
                })
                .is_ok()
        );
    }
}
