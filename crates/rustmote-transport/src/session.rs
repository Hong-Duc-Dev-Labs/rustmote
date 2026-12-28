//! `rustmote/session/1` transport: ACL gate, handshake, reliable control
//! stream and unreliable datagram send/receive with dynamic MTU checks.

use std::collections::HashMap;
use std::fmt;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use bytes::Bytes;
use iroh::endpoint::{
    Connection, ReadExactError, RecvStream, SendDatagramError, SendStream, VarInt,
};
use iroh::protocol::{AcceptError, ProtocolHandler};
use iroh::EndpointId;
use rustmote_core::{
    PeerPermissions, SessionError, SessionEvent, SessionRole, SessionState,
};
use rustmote_proto::{
    ControlMsg, DATAGRAM_HEADER_LEN, Datagram, DatagramHeader, HostCapabilities, MAX_CONTROL_FRAME,
    OsKind, PROTO_VERSION, decode_control, encode_control,
};
use tokio::sync::mpsc;
use tokio::time::timeout;

use crate::TransportError;
use crate::acl::{AclStore, PairedPeer, peer_key};
use crate::pairing::unix_now_secs;

pub const DEFAULT_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
/// Close reason codes sent on the QUIC connection.
pub const CLOSE_NOT_PAIRED: u32 = 1;
pub const CLOSE_HANDSHAKE_FAILED: u32 = 2;
pub const CLOSE_HANDSHAKE_TIMEOUT: u32 = 3;
pub const CLOSE_NO_CONSUMER: u32 = 4;
pub const CLOSE_REVOKED: u32 = 5;

/// Bidirectional session channel: one reliable control stream plus the
/// connection's unreliable datagram plane (no head-of-line blocking).
pub struct SessionIo {
    conn: Connection,
    send: SendStream,
    recv: RecvStream,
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
        Ok(Self { conn, send, recv })
    }

    /// Host side: accept the client's bidirectional control stream.
    pub async fn accept_host(conn: Connection) -> Result<Self, TransportError> {
        let (send, recv) = conn
            .accept_bi()
            .await
            .map_err(TransportError::from_display)?;
        Ok(Self { conn, send, recv })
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
        let frame = encode_control(msg)?;
        self.send
            .write_all(&frame)
            .await
            .map_err(|e| TransportError::Io(e.to_string()))
    }

    /// Receive one length-prefixed, bounds-checked control message.
    pub async fn recv_control(&mut self) -> Result<ControlMsg, TransportError> {
        let mut len_buf = [0u8; 4];
        self.recv
            .read_exact(&mut len_buf)
            .await
            .map_err(map_read_exact)?;
        let len = u32::from_le_bytes(len_buf) as usize;
        if len == 0 || len > MAX_CONTROL_FRAME {
            return Err(TransportError::Proto(rustmote_proto::ProtoError::FrameTooLarge(len)));
        }
        let mut frame = vec![0u8; 4 + len];
        frame[..4].copy_from_slice(&len_buf);
        self.recv
            .read_exact(&mut frame[4..])
            .await
            .map_err(map_read_exact)?;
        Ok(decode_control(&frame)?)
    }

    /// Connection's current maximum datagram size (direct or relay path).
    #[must_use]
    pub fn max_datagram_size(&self) -> Option<usize> {
        self.conn.max_datagram_size()
    }

    /// Maximum payload bytes that fit after the 20-byte datagram header.
    pub fn datagram_payload_budget(&self) -> Result<usize, TransportError> {
        let max = self
            .conn
            .max_datagram_size()
            .ok_or(TransportError::DatagramsUnavailable)?;
        max.checked_sub(DATAGRAM_HEADER_LEN)
            .filter(|budget| *budget > 0)
            .ok_or(TransportError::DatagramsUnavailable)
    }

    fn encode_datagram_checked(
        &self,
        header: &DatagramHeader,
        payload: &[u8],
    ) -> Result<Bytes, TransportError> {
        let max = self
            .conn
            .max_datagram_size()
            .ok_or(TransportError::DatagramsUnavailable)?;
        let total = DATAGRAM_HEADER_LEN + payload.len();
        if total > max {
            return Err(TransportError::DatagramTooLarge { size: total, max });
        }
        Ok(Datagram::encode(header, payload)?)
    }

    /// Non-blocking datagram send; oversized or buffer-blocked sends fail fast.
    pub fn try_send_datagram(
        &self,
        header: &DatagramHeader,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        let bytes = self.encode_datagram_checked(header, payload)?;
        self.conn
            .send_datagram(bytes)
            .map_err(map_send_datagram)
    }

    /// Async datagram send that waits for send-buffer space.
    pub async fn send_datagram_wait(
        &self,
        header: &DatagramHeader,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        let bytes = self.encode_datagram_checked(header, payload)?;
        self.conn
            .send_datagram_wait(bytes)
            .await
            .map_err(map_send_datagram)
    }

    /// Receive one video/cursor/audio datagram (zero-copy parse).
    pub async fn recv_datagram(&self) -> Result<Datagram, TransportError> {
        let bytes = self
            .conn
            .read_datagram()
            .await
            .map_err(TransportError::from_display)?;
        Ok(Datagram::parse(bytes)?)
    }

    pub fn close(&self, code: u32, reason: &str) {
        self.conn.close(VarInt::from_u32(code), reason.as_bytes());
    }
}

fn map_read_exact(err: ReadExactError) -> TransportError {
    match err {
        ReadExactError::FinishedEarly(0) => TransportError::StreamClosed,
        ReadExactError::FinishedEarly(_) => {
            TransportError::Proto(rustmote_proto::ProtoError::Truncated)
        }
        ReadExactError::ReadError(read) => TransportError::Io(read.to_string()),
    }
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

/// An authenticated session handed to the application after ACL + Hello.
#[derive(Debug)]
pub struct AcceptedSession {
    pub io: SessionIo,
    pub peer: PairedPeer,
    pub state: SessionState,
}

impl AcceptedSession {
    /// Permission-gated check for an inbound control message.
    pub fn check_control_permission(&self, msg: &ControlMsg) -> Result<(), SessionError> {
        match msg {
            ControlMsg::InputBatch { .. } => self.state.require_permission(PeerPermissions::CONTROL_INPUT),
            ControlMsg::ClipboardText { .. } => self.state.require_permission(PeerPermissions::CLIPBOARD),
            ControlMsg::VirtualDisplayRequest { .. } => {
                self.state.require_permission(PeerPermissions::EXTENDED_DISPLAY)
            }
            _ => Ok(()),
        }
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
            },
            rx,
        )
    }

    #[must_use]
    pub fn acl(&self) -> &Arc<RwLock<AclStore>> {
        &self.acl
    }

    #[must_use]
    pub fn active_connection_count(&self, id: &EndpointId) -> usize {
        self.active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id.as_bytes())
            .map_or(0, Vec::len)
    }

    /// Accept one incoming session connection.
    pub async fn accept_connection(&self, conn: Connection) -> Result<(), TransportError> {
        let remote = conn.remote_id();
        let peer = {
            let acl = self
                .acl
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            acl.get(&remote).cloned()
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
            state.step(
                SessionEvent::Authorized {
                    permissions: peer.permissions,
                },
                Instant::now(),
            )?;
            Ok::<_, TransportError>((io, state))
        };

        let (io, state) = match timeout(self.handshake_timeout, handshake).await {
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

        {
            let mut active = self
                .active
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            active.entry(peer_key(&remote)).or_default().push(conn.clone());
        }
        {
            let now_us = unix_now_secs().saturating_mul(1_000_000);
            let mut acl = self
                .acl
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if acl.touch(&remote, now_us)? {
                if let Some(updated) = acl.get(&remote) {
                    peer = updated.clone();
                }
            }
        }

        let accepted = AcceptedSession { io, peer, state };
        if self.accepted_tx.send(accepted).await.is_err() {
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
        let conns = self
            .active
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id.as_bytes())
            .unwrap_or_default();
        let count = conns.len();
        for conn in conns {
            conn.close(VarInt::from_u32(CLOSE_REVOKED), b"rustmote: revoked");
        }
        count
    }

    /// Instant revocation: remove from ACL and terminate active connections.
    pub fn revoke_peer(&self, id: &EndpointId) -> bool {
        let removed = {
            let mut acl = self
                .acl
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            acl.revoke(id)
                .map(|removed| removed.is_some())
                .unwrap_or(false)
        };
        self.close_peer_connections(id);
        removed
    }

    /// Update a paired peer's permissions live (applies to next inbound check).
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
