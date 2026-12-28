//! Out-of-band pairing over the `rustmote/pair/1` ALPN:
//!
//! - Mode A (QR + ephemeral single-use 128-bit nonce, 60 s TTL): host displays a
//!   QR payload; the nonce and both `EndpointId`s are bound into the transcript
//!   and shared key. Host still requires explicit one-tap approval with SAS.
//! - Mode B (6-digit PIN + SPAKE2): client and host run SPAKE2 over the stream
//!   with both `EndpointId`s as identities, derive a 4-digit SAS, verify key
//!   confirmation, then require explicit host approval.
//!
//! Both modes are opt-in and time-boxed (120 s pairing window). Every failed
//! attempt records against the peer in the pairing rate limiter and rotates
//! PIN + QR nonce; 3 failures trigger a 60 s lockout.

use std::fmt;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use iroh::endpoint::{Connection, ReadExactError, RecvStream, SendStream};
use iroh::protocol::AcceptError;
use iroh::{EndpointAddr, EndpointId, RelayUrl};
use rustmote_core::{
    MAX_DEVICE_NAME_BYTES, PairingFailureOutcome, PairingRateLimiter, PeerPermissions,
};
use rustmote_proto::OsKind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::sync::{mpsc, oneshot};
use tokio::time::timeout;

use crate::acl::{AclStore, PairedPeer, peer_key};
use crate::TransportError;
use crate::discovery::endpoint_addr_with_hints;

pub const PAIR_PROTO_VERSION: u8 = 1;
pub const QR_TICKET_TTL: Duration = Duration::from_secs(60);
pub const PAIRING_WINDOW: Duration = Duration::from_secs(120);
pub const PAIR_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(30);
pub const PAIR_FRAME_MAX: usize = 16 * 1024;
pub const MAX_PAIR_DEVICE_NAME_BYTES: usize = MAX_DEVICE_NAME_BYTES;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairModeKind {
    Qr,
    Pin,
}

/// 4-digit Short Authentication String displayed on both peers before approval.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct SasCode(pub u16);

impl SasCode {
    #[must_use]
    pub fn derive(
        shared_key: &[u8],
        client_id: &EndpointId,
        host_id: &EndpointId,
        transcript: &[u8],
    ) -> Self {
        let digest = domain_hash(b"rustmote-sas-v1", shared_key, client_id, host_id, transcript);
        Self(u16::from_be_bytes([digest[0], digest[1]]) % 10_000)
    }
}

impl fmt::Display for SasCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{:04}", self.0)
    }
}

/// QR pairing payload encoded as JSON text for display/scanning.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QrPairingPayload {
    pub version: u8,
    pub endpoint_id: String,
    pub relay_url: Option<String>,
    pub lan_addrs: Vec<String>,
    /// 128-bit single-use nonce as 32 lowercase hex characters.
    pub pairing_nonce: String,
    /// Unix timestamp (seconds) after which the ticket is rejected.
    pub expires_at: u64,
}

impl QrPairingPayload {
    pub fn new(
        host_id: EndpointId,
        relay_url: Option<RelayUrl>,
        lan_addrs: &[SocketAddr],
        nonce: [u8; 16],
        expires_at: u64,
    ) -> Self {
        Self {
            version: PAIR_PROTO_VERSION,
            endpoint_id: host_id.to_string(),
            relay_url: relay_url.map(|url| url.to_string()),
            lan_addrs: lan_addrs.iter().map(ToString::to_string).collect(),
            pairing_nonce: hex_encode(&nonce),
            expires_at,
        }
    }

    pub fn validate(&self) -> Result<(), TransportError> {
        if self.version != PAIR_PROTO_VERSION {
            return Err(TransportError::Pairing(
                "unsupported QR payload version".to_string(),
            ));
        }
        self.host_id()?;
        self.nonce()?;
        self.relay()?;
        self.direct_addrs()?;
        Ok(())
    }

    pub fn host_id(&self) -> Result<EndpointId, TransportError> {
        self.endpoint_id
            .parse()
            .map_err(|_| TransportError::Pairing("invalid endpoint_id in QR payload".to_string()))
    }

    pub fn nonce(&self) -> Result<[u8; 16], TransportError> {
        let bytes = rustmote_proto::datagram::hex_bytes::decode_hex(&self.pairing_nonce)
            .map_err(|_| TransportError::Pairing("invalid pairing_nonce hex".to_string()))?;
        let nonce: [u8; 16] = bytes.as_slice().try_into().map_err(|_| {
            TransportError::Pairing("pairing_nonce must be 128 bits".to_string())
        })?;
        Ok(nonce)
    }

    pub fn relay(&self) -> Result<Option<RelayUrl>, TransportError> {
        match &self.relay_url {
            None => Ok(None),
            Some(raw) => raw
                .parse()
                .map(Some)
                .map_err(|_| TransportError::Pairing("invalid relay_url in QR payload".to_string())),
        }
    }

    pub fn direct_addrs(&self) -> Result<Vec<SocketAddr>, TransportError> {
        let mut addrs = Vec::with_capacity(self.lan_addrs.len());
        for raw in &self.lan_addrs {
            let addr: SocketAddr = raw
                .parse()
                .map_err(|_| TransportError::Pairing("invalid lan_addrs entry".to_string()))?;
            addrs.push(addr);
        }
        Ok(addrs)
    }

    /// Build the dialable [`EndpointAddr`] encoded by this QR payload.
    pub fn to_endpoint_addr(&self) -> Result<EndpointAddr, TransportError> {
        let id = self.host_id()?;
        let relay = self.relay()?;
        let addrs = self.direct_addrs()?;
        Ok(endpoint_addr_with_hints(id, relay, &addrs))
    }

    pub fn encode(&self) -> Result<String, TransportError> {
        self.validate()?;
        serde_json::to_string(self)
            .map_err(|e| TransportError::Pairing(format!("encode QR payload: {e}")))
    }

    pub fn decode(text: &str) -> Result<Self, TransportError> {
        let payload: Self = serde_json::from_str(text)
            .map_err(|e| TransportError::Pairing(format!("decode QR payload: {e}")))?;
        payload.validate()?;
        Ok(payload)
    }

    #[must_use]
    pub fn is_expired(&self, now_unix_s: u64) -> bool {
        now_unix_s >= self.expires_at
    }
}

#[derive(Debug, Clone)]
pub struct PairingWindowInfo {
    pub payload: QrPairingPayload,
    pub qr_text: String,
    pub pin: String,
}

/// Request sent to the host UI for one-tap consent; `Some(perms)` approves.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairRequest {
    pub endpoint_id: EndpointId,
    pub device_name: String,
    pub sas: SasCode,
    pub mode: PairModeKind,
}

#[derive(Debug)]
pub struct PairApprovalRequest {
    pub request: PairRequest,
    pub respond: oneshot::Sender<Option<PeerPermissions>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairOutcome {
    pub peer: PairedPeer,
    pub sas: SasCode,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum PairAuth {
    Qr { nonce: [u8; 16] },
    Pin { msg_a: Vec<u8> },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
enum PairMsg {
    Hello {
        proto_version: u8,
        device_name: String,
        os_kind: OsKind,
        auth: PairAuth,
    },
    Challenge {
        host_name: String,
        msg_b: Option<Vec<u8>>,
        confirm: [u8; 16],
        sas: u16,
    },
    Confirm {
        mac: [u8; 16],
    },
    Result {
        accepted: bool,
        reason: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct QrTicket {
    nonce: [u8; 16],
    expires_at_unix_s: u64,
    issued_at: Instant,
    consumed: bool,
}

#[derive(Debug)]
struct PairingWindowState {
    opened_at: Instant,
    pin: String,
    ticket: QrTicket,
}

#[derive(Debug, Default)]
struct PairingHostState {
    window: Option<PairingWindowState>,
    rate_limiter: PairingRateLimiter,
}

/// Host-side pairing handler for the `rustmote/pair/1` ALPN.
pub struct PairingHost {
    endpoint_id: EndpointId,
    host_name: String,
    acl: Arc<RwLock<AclStore>>,
    approvals: Option<mpsc::Sender<PairApprovalRequest>>,
    state: Mutex<PairingHostState>,
}

impl fmt::Debug for PairingHost {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PairingHost")
            .field("endpoint_id", &self.endpoint_id)
            .field("host_name", &self.host_name)
            .field("has_approvals", &self.approvals.is_some())
            .finish()
    }
}

impl PairingHost {
    #[must_use]
    pub fn new(
        endpoint_id: EndpointId,
        host_name: impl Into<String>,
        acl: Arc<RwLock<AclStore>>,
        approvals: Option<mpsc::Sender<PairApprovalRequest>>,
    ) -> Self {
        Self {
            endpoint_id,
            host_name: host_name.into(),
            acl,
            approvals,
            state: Mutex::new(PairingHostState::default()),
        }
    }

    /// Open an opt-in pairing window (120 s) with a fresh 6-digit PIN and a
    /// single-use 60 s QR ticket.
    pub fn open_window(
        &self,
        now: Instant,
        now_unix_s: u64,
        relay_url: Option<RelayUrl>,
        lan_addrs: &[SocketAddr],
    ) -> Result<PairingWindowInfo, TransportError> {
        let pin = generate_pin()?;
        let nonce = random_nonce()?;
        let expires_at = now_unix_s.saturating_add(QR_TICKET_TTL.as_secs());
        let payload = QrPairingPayload::new(
            self.endpoint_id,
            relay_url.clone(),
            lan_addrs,
            nonce,
            expires_at,
        );
        let qr_text = payload.encode()?;
        let mut state = self.lock_state();
        state.window = Some(PairingWindowState {
            opened_at: now,
            pin: pin.clone(),
            ticket: QrTicket {
                nonce,
                expires_at_unix_s: expires_at,
                issued_at: now,
                consumed: false,
            },
        });
        Ok(PairingWindowInfo {
            payload,
            qr_text,
            pin,
        })
    }

    pub fn close_window(&self) {
        self.lock_state().window = None;
    }

    #[must_use]
    pub fn is_window_open(&self, now: Instant) -> bool {
        let state = self.lock_state();
        state
            .window
            .as_ref()
            .is_some_and(|window| now.saturating_duration_since(window.opened_at) < PAIRING_WINDOW)
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PairingHostState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn rotate_credentials_locked(
        state: &mut PairingHostState,
        now: Instant,
        now_unix_s: u64,
    ) {
        let Some(window) = state.window.as_mut() else {
            return;
        };
        if let Ok(pin) = generate_pin() {
            window.pin = pin;
        }
        if let Ok(nonce) = random_nonce() {
            window.ticket = QrTicket {
                nonce,
                expires_at_unix_s: now_unix_s.saturating_add(QR_TICKET_TTL.as_secs()),
                issued_at: now,
                consumed: false,
            };
        } else {
            window.ticket.consumed = true;
        }
    }

    fn record_failure_locked(
        state: &mut PairingHostState,
        peer: &EndpointId,
        now: Instant,
        now_unix_s: u64,
    ) -> PairingFailureOutcome {
        let outcome = state.rate_limiter.record_failure(&peer_key(peer), now);
        Self::rotate_credentials_locked(state, now, now_unix_s);
        outcome
    }

    fn record_failure(
        &self,
        peer: &EndpointId,
        now: Instant,
        now_unix_s: u64,
    ) -> PairingFailureOutcome {
        let mut state = self.lock_state();
        Self::record_failure_locked(&mut state, peer, now, now_unix_s)
    }

    fn prepare_challenge(
        &self,
        peer: &EndpointId,
        auth: &PairAuth,
        now: Instant,
        now_unix_s: u64,
    ) -> Result<ChallengePlan, TransportError> {
        let mut state = self.lock_state();
        {
            let window = state.window.as_ref().ok_or_else(|| {
                TransportError::Pairing("pairing mode is not active on host".to_string())
            })?;
            if now.saturating_duration_since(window.opened_at) >= PAIRING_WINDOW {
                return Err(TransportError::Pairing(
                    "pairing window expired".to_string(),
                ));
            }
        }
        if let Err(retry_after_ms) = state.rate_limiter.check(&peer_key(peer), now) {
            return Err(TransportError::LockedOut { retry_after_ms });
        }
        match auth {
            PairAuth::Qr { nonce } => {
                let window = state.window.as_mut().ok_or_else(|| {
                    TransportError::Pairing("pairing mode is not active on host".to_string())
                })?;
                let ticket = &mut window.ticket;
                if ticket.consumed {
                    return Err(TransportError::Pairing("QR ticket already used".to_string()));
                }
                if ticket.nonce != *nonce {
                    return Err(TransportError::Pairing("invalid QR nonce".to_string()));
                }
                if now_unix_s >= ticket.expires_at_unix_s
                    || now.saturating_duration_since(ticket.issued_at) >= QR_TICKET_TTL
                {
                    return Err(TransportError::Pairing("QR ticket expired".to_string()));
                }
                // Single-use: invalidated before authentication completes, so
                // neither a completed nor a failed attempt can reuse it.
                ticket.consumed = true;
                let key = qr_shared_key(nonce, peer, &self.endpoint_id);
                let transcript = nonce.to_vec();
                let (host_mac, client_mac) =
                    confirmation_macs(&key, peer, &self.endpoint_id, &transcript);
                let sas = SasCode::derive(&key, peer, &self.endpoint_id, &transcript);
                Ok(ChallengePlan {
                    challenge: PairMsg::Challenge {
                        host_name: self.host_name.clone(),
                        msg_b: None,
                        confirm: host_mac,
                        sas: sas.0,
                    },
                    expected_client_mac: client_mac,
                    sas,
                    mode: PairModeKind::Qr,
                })
            }
            PairAuth::Pin { msg_a } => {
                let pin = state
                    .window
                    .as_ref()
                    .ok_or_else(|| {
                        TransportError::Pairing("pairing mode is not active on host".to_string())
                    })?
                    .pin
                    .clone();
                drop(state);
                let (spake, msg_b) = Spake2::<Ed25519Group>::start_b(
                    &Password::new(pin.as_bytes()),
                    &Identity::new(peer.as_bytes()),
                    &Identity::new(self.endpoint_id.as_bytes()),
                );
                let key = spake.finish(msg_a).map_err(|_| {
                    TransportError::Pairing("invalid SPAKE2 message".to_string())
                })?;
                let mut transcript = Vec::with_capacity(msg_a.len() + msg_b.len() + 64);
                transcript.extend_from_slice(msg_a);
                transcript.extend_from_slice(&msg_b);
                transcript.extend_from_slice(peer.as_bytes());
                transcript.extend_from_slice(self.endpoint_id.as_bytes());
                let (host_mac, client_mac) =
                    confirmation_macs(&key, peer, &self.endpoint_id, &transcript);
                let sas = SasCode::derive(&key, peer, &self.endpoint_id, &transcript);
                Ok(ChallengePlan {
                    challenge: PairMsg::Challenge {
                        host_name: self.host_name.clone(),
                        msg_b: Some(msg_b),
                        confirm: host_mac,
                        sas: sas.0,
                    },
                    expected_client_mac: client_mac,
                    sas,
                    mode: PairModeKind::Pin,
                })
            }
        }
    }

    /// Handle one incoming `rustmote/pair/1` connection.
    pub async fn handle_connection(&self, conn: Connection) -> Result<(), TransportError> {
        let peer_id = conn.remote_id();
        let now = Instant::now();
        let now_unix_s = unix_now_secs();

        let (mut send, mut recv) = timeout(PAIR_HANDSHAKE_TIMEOUT, conn.accept_bi())
            .await
            .map_err(|_| TransportError::Timeout("pair accept_bi"))?
            .map_err(TransportError::from_display)?;

        let hello = match read_msg_timeout(&mut recv).await {
            Ok(msg) => msg,
            Err(err) => {
                let _ =
                    send_result_and_wait(&mut send, &mut recv, false, Some("malformed pairing hello"))
                        .await;
                return Err(err);
            }
        };
        let PairMsg::Hello {
            proto_version,
            device_name,
            os_kind: _,
            auth,
        } = hello
        else {
            let _ =
                send_result_and_wait(&mut send, &mut recv, false, Some("expected hello")).await;
            return Err(TransportError::Pairing(
                "first pairing message must be Hello".to_string(),
            ));
        };
        if proto_version != PAIR_PROTO_VERSION {
            let _ = send_result_and_wait(
                &mut send,
                &mut recv,
                false,
                Some("unsupported pairing version"),
            )
            .await;
            return Err(TransportError::Pairing(
                "unsupported pairing protocol version".to_string(),
            ));
        }
        if device_name.len() > MAX_PAIR_DEVICE_NAME_BYTES {
            let _ = send_result_and_wait(
                &mut send,
                &mut recv,
                false,
                Some("device name too long"),
            )
            .await;
            return Err(TransportError::Pairing(
                "device name too long".to_string(),
            ));
        }

        let plan = match self.prepare_challenge(&peer_id, &auth, now, now_unix_s) {
            Ok(plan) => plan,
            Err(TransportError::LockedOut { retry_after_ms }) => {
                let _ = send_result_and_wait(
                    &mut send,
                    &mut recv,
                    false,
                    Some("pairing locked out"),
                )
                .await;
                return Err(TransportError::LockedOut { retry_after_ms });
            }
            Err(err) => {
                let _ = self.record_failure(&peer_id, now, now_unix_s);
                let _ = send_result_and_wait(
                    &mut send,
                    &mut recv,
                    false,
                    Some("authentication failed"),
                )
                .await;
                return Err(err);
            }
        };

        write_msg_timeout(&mut send, &plan.challenge).await?;
        let confirm = match read_msg_timeout(&mut recv).await {
            Ok(msg) => msg,
            Err(err) => {
                let _ = self.record_failure(&peer_id, now, now_unix_s);
                let _ = send_result_and_wait(
                    &mut send,
                    &mut recv,
                    false,
                    Some("authentication failed"),
                )
                .await;
                return Err(err);
            }
        };
        let PairMsg::Confirm { mac } = confirm else {
            let _ = self.record_failure(&peer_id, now, now_unix_s);
            let _ = send_result_and_wait(&mut send, &mut recv, false, Some("expected confirm"))
                .await;
            return Err(TransportError::Pairing(
                "expected pairing confirm".to_string(),
            ));
        };
        if !ct_eq(&mac, &plan.expected_client_mac) {
            let outcome = self.record_failure(&peer_id, now, now_unix_s);
            let reason = if outcome.locked_out {
                "authentication failed; locked out for 60s"
            } else {
                "authentication failed"
            };
            let _ =
                send_result_and_wait(&mut send, &mut recv, false, Some(reason)).await;
            return Err(TransportError::Pairing("key confirmation failed".to_string()));
        }

        let approved = self
            .request_approval(PairRequest {
                endpoint_id: peer_id,
                device_name: device_name.clone(),
                sas: plan.sas,
                mode: plan.mode,
            })
            .await;
        let Some(permissions) = approved else {
            let _ =
                send_result_and_wait(&mut send, &mut recv, false, Some("rejected by host")).await;
            return Ok(());
        };

        let now_us = now_unix_s.saturating_mul(1_000_000);
        let peer = PairedPeer {
            endpoint_id: peer_key(&peer_id),
            display_name: device_name,
            permissions,
            paired_at_us: now_us,
            last_seen_us: now_us,
        };
        {
            let mut acl = self
                .acl
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            acl.allow(peer)?;
        }
        {
            let mut state = self.lock_state();
            state.rate_limiter.record_success(&peer_key(&peer_id));
            state.window = None;
        }
        send_result_and_wait(&mut send, &mut recv, true, None).await?;
        Ok(())
    }

    async fn request_approval(&self, request: PairRequest) -> Option<PeerPermissions> {
        let sender = self.approvals.as_ref()?;
        let (respond, rx) = oneshot::channel();
        if sender
            .send(PairApprovalRequest { request, respond })
            .await
            .is_err()
        {
            return None;
        }
        match timeout(APPROVAL_TIMEOUT, rx).await {
            Ok(Ok(permissions)) => permissions,
            _ => None,
        }
    }
}

impl iroh::protocol::ProtocolHandler for PairingHost {
    async fn accept(&self, connection: Connection) -> Result<(), AcceptError> {
        self.handle_connection(connection)
            .await
            .map_err(AcceptError::from_err)
    }
}

struct ChallengePlan {
    challenge: PairMsg,
    expected_client_mac: [u8; 16],
    sas: SasCode,
    mode: PairModeKind,
}

/// Client-side handshake using a 6-digit PIN + SPAKE2.
pub async fn pair_with_pin(
    conn: &Connection,
    local_id: EndpointId,
    device_name: &str,
    os_kind: OsKind,
    pin: &str,
) -> Result<PairOutcome, TransportError> {
    validate_client_hello(device_name, pin)?;
    let host_id = conn.remote_id();
    let (mut send, mut recv) = open_pair_stream(conn).await?;

    let (spake, msg_a) = Spake2::<Ed25519Group>::start_a(
        &Password::new(pin.as_bytes()),
        &Identity::new(local_id.as_bytes()),
        &Identity::new(host_id.as_bytes()),
    );
    write_msg_timeout(
        &mut send,
        &PairMsg::Hello {
            proto_version: PAIR_PROTO_VERSION,
            device_name: device_name.to_string(),
            os_kind,
            auth: PairAuth::Pin {
                msg_a: msg_a.clone(),
            },
        },
    )
    .await?;

    let (host_name, msg_b, confirm, sas_wire) =
        match expect_challenge(read_msg_timeout(&mut recv).await?) {
            Ok(parsed) => parsed,
            Err(err) => {
                let _ = send.finish();
                return Err(err);
            }
        };
    let msg_b = msg_b.ok_or_else(|| {
        TransportError::Pairing("host omitted SPAKE2 challenge".to_string())
    })?;
    let key = spake
        .finish(&msg_b)
        .map_err(|_| TransportError::Pairing("invalid SPAKE2 challenge".to_string()))?;
    let mut transcript = Vec::with_capacity(msg_a.len() + msg_b.len() + 64);
    transcript.extend_from_slice(&msg_a);
    transcript.extend_from_slice(&msg_b);
    transcript.extend_from_slice(local_id.as_bytes());
    transcript.extend_from_slice(host_id.as_bytes());
    finish_client_handshake(
        &mut send,
        &mut recv,
        &local_id,
        &host_id,
        &host_name,
        &key,
        &transcript,
        confirm,
        sas_wire,
    )
    .await
}

/// Client-side handshake using a scanned QR payload (ephemeral nonce).
pub async fn pair_with_qr(
    conn: &Connection,
    local_id: EndpointId,
    device_name: &str,
    os_kind: OsKind,
    qr: &QrPairingPayload,
) -> Result<PairOutcome, TransportError> {
    validate_client_hello(device_name, "qr-pairing")?;
    qr.validate()?;
    let host_id = conn.remote_id();
    if qr.host_id()? != host_id {
        return Err(TransportError::Pairing(
            "QR endpoint_id does not match connected peer".to_string(),
        ));
    }
    let nonce = qr.nonce()?;
    let (mut send, mut recv) = open_pair_stream(conn).await?;
    write_msg_timeout(
        &mut send,
        &PairMsg::Hello {
            proto_version: PAIR_PROTO_VERSION,
            device_name: device_name.to_string(),
            os_kind,
            auth: PairAuth::Qr { nonce },
        },
    )
    .await?;

    let (host_name, msg_b, confirm, sas_wire) =
        match expect_challenge(read_msg_timeout(&mut recv).await?) {
            Ok(parsed) => parsed,
            Err(err) => {
                let _ = send.finish();
                return Err(err);
            }
        };
    if msg_b.is_some() {
        let _ = send.finish();
        return Err(TransportError::Pairing(
            "unexpected SPAKE2 challenge for QR pairing".to_string(),
        ));
    }
    let key = qr_shared_key(&nonce, &local_id, &host_id);
    let transcript = nonce.to_vec();
    finish_client_handshake(
        &mut send,
        &mut recv,
        &local_id,
        &host_id,
        &host_name,
        &key,
        &transcript,
        confirm,
        sas_wire,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn finish_client_handshake(
    send: &mut SendStream,
    recv: &mut RecvStream,
    local_id: &EndpointId,
    host_id: &EndpointId,
    host_name: &str,
    key: &[u8],
    transcript: &[u8],
    host_confirm: [u8; 16],
    sas_wire: u16,
) -> Result<PairOutcome, TransportError> {
    let (expected_host_mac, client_mac) =
        confirmation_macs(key, local_id, host_id, transcript);
    let sas = SasCode::derive(key, local_id, host_id, transcript);
    if !ct_eq(&host_confirm, &expected_host_mac) || sas.0 != sas_wire {
        // Best-effort confirm so the host can verify, record the failure and
        // rotate its PIN/nonce before reporting rejection.
        let _ = write_msg_timeout(send, &PairMsg::Confirm { mac: client_mac }).await;
        let _ = read_msg_timeout(recv).await;
        let _ = send.finish();
        return Err(TransportError::Pairing(
            "host key confirmation or SAS mismatch (wrong PIN or tampered handshake)"
                .to_string(),
        ));
    }
    write_msg_timeout(send, &PairMsg::Confirm { mac: client_mac }).await?;
    let result = read_msg_timeout(recv).await?;
    let _ = send.finish();
    let PairMsg::Result { accepted, reason } = result else {
        return Err(TransportError::Pairing(
            "expected pairing result".to_string(),
        ));
    };
    if !accepted {
        return Err(TransportError::Pairing(
            reason.unwrap_or_else(|| "host rejected pairing".to_string()),
        ));
    }
    let now_us = unix_now_secs().saturating_mul(1_000_000);
    Ok(PairOutcome {
        peer: PairedPeer {
            endpoint_id: peer_key(host_id),
            display_name: host_name.to_string(),
            permissions: PeerPermissions::ALL,
            paired_at_us: now_us,
            last_seen_us: now_us,
        },
        sas,
    })
}

fn expect_challenge(
    msg: PairMsg,
) -> Result<(String, Option<Vec<u8>>, [u8; 16], u16), TransportError> {
    match msg {
        PairMsg::Challenge {
            host_name,
            msg_b,
            confirm,
            sas,
        } => Ok((host_name, msg_b, confirm, sas)),
        PairMsg::Result {
            accepted: false,
            reason,
        } => Err(TransportError::Pairing(
            reason.unwrap_or_else(|| "host rejected pairing".to_string()),
        )),
        PairMsg::Result { accepted: true, .. } => Err(TransportError::Pairing(
            "unexpected pairing result before challenge".to_string(),
        )),
        other => Err(TransportError::Pairing(format!(
            "expected pairing challenge, got {other:?}"
        ))),
    }
}

fn validate_client_hello(device_name: &str, _pin: &str) -> Result<(), TransportError> {
    if device_name.len() > MAX_PAIR_DEVICE_NAME_BYTES {
        return Err(TransportError::InvalidInput("device name too long"));
    }
    Ok(())
}

async fn open_pair_stream(
    conn: &Connection,
) -> Result<(SendStream, RecvStream), TransportError> {
    timeout(PAIR_HANDSHAKE_TIMEOUT, conn.open_bi())
        .await
        .map_err(|_| TransportError::Timeout("pair open_bi"))?
        .map_err(TransportError::from_display)
}

async fn read_msg_timeout(recv: &mut RecvStream) -> Result<PairMsg, TransportError> {
    timeout(PAIR_HANDSHAKE_TIMEOUT, read_pair_msg(recv))
        .await
        .map_err(|_| TransportError::Timeout("pair read"))?
}

async fn write_msg_timeout(send: &mut SendStream, msg: &PairMsg) -> Result<(), TransportError> {
    let payload = postcard::to_allocvec(msg)
        .map_err(|e| TransportError::Pairing(format!("encode pair message: {e}")))?;
    if payload.is_empty() || payload.len() > PAIR_FRAME_MAX {
        return Err(TransportError::Pairing(
            "pair message size out of range".to_string(),
        ));
    }
    let mut frame = Vec::with_capacity(4 + payload.len());
    frame.extend_from_slice(&(payload.len() as u32).to_le_bytes());
    frame.extend_from_slice(&payload);
    timeout(PAIR_HANDSHAKE_TIMEOUT, send.write_all(&frame))
        .await
        .map_err(|_| TransportError::Timeout("pair write"))?
        .map_err(|e| TransportError::Io(e.to_string()))
}

async fn read_pair_msg(recv: &mut RecvStream) -> Result<PairMsg, TransportError> {
    let mut len_buf = [0u8; 4];
    recv.read_exact(&mut len_buf).await.map_err(|e| match e {
        ReadExactError::FinishedEarly(_) => TransportError::StreamClosed,
        ReadExactError::ReadError(err) => TransportError::Io(err.to_string()),
    })?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > PAIR_FRAME_MAX {
        return Err(TransportError::Pairing(
            "pair frame length out of range".to_string(),
        ));
    }
    let mut buf = vec![0u8; len];
    recv.read_exact(&mut buf).await.map_err(|e| match e {
        ReadExactError::FinishedEarly(_) => TransportError::StreamClosed,
        ReadExactError::ReadError(err) => TransportError::Io(err.to_string()),
    })?;
    let (msg, rest): (PairMsg, &[u8]) = postcard::take_from_bytes(&buf)
        .map_err(|e| TransportError::Pairing(format!("decode pair message: {e}")))?;
    if !rest.is_empty() {
        return Err(TransportError::Pairing(
            "trailing bytes in pair frame".to_string(),
        ));
    }
    Ok(msg)
}

async fn send_result_and_wait(
    send: &mut SendStream,
    recv: &mut RecvStream,
    accepted: bool,
    reason: Option<&str>,
) -> Result<(), TransportError> {
    write_msg_timeout(
        send,
        &PairMsg::Result {
            accepted,
            reason: reason.map(ToString::to_string),
        },
    )
    .await?;
    let _ = send.finish();
    // Wait for the peer to read the Result and finish its send side before the
    // connection handle is dropped, otherwise the final frame can be aborted.
    let mut scratch = [0u8; 1];
    let _ = timeout(PAIR_HANDSHAKE_TIMEOUT, recv.read(&mut scratch)).await;
    Ok(())
}

fn domain_hash(
    label: &[u8],
    key: &[u8],
    client_id: &EndpointId,
    host_id: &EndpointId,
    transcript: &[u8],
) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(label);
    hasher.update((key.len() as u32).to_le_bytes());
    hasher.update(key);
    hasher.update(client_id.as_bytes());
    hasher.update(host_id.as_bytes());
    hasher.update((transcript.len() as u32).to_le_bytes());
    hasher.update(transcript);
    hasher.finalize().into()
}

fn qr_shared_key(nonce: &[u8; 16], client_id: &EndpointId, host_id: &EndpointId) -> [u8; 32] {
    let mut hasher = Sha256::new();
    hasher.update(b"rustmote-qr-shared-v1");
    hasher.update(nonce);
    hasher.update(client_id.as_bytes());
    hasher.update(host_id.as_bytes());
    hasher.finalize().into()
}

fn confirmation_macs(
    key: &[u8],
    client_id: &EndpointId,
    host_id: &EndpointId,
    transcript: &[u8],
) -> ([u8; 16], [u8; 16]) {
    let host_digest = domain_hash(b"rustmote-pair-host-confirm-v1", key, client_id, host_id, transcript);
    let client_digest =
        domain_hash(b"rustmote-pair-client-confirm-v1", key, client_id, host_id, transcript);
    let mut host_mac = [0u8; 16];
    host_mac.copy_from_slice(&host_digest[..16]);
    let mut client_mac = [0u8; 16];
    client_mac.copy_from_slice(&client_digest[..16]);
    (host_mac, client_mac)
}

fn ct_eq(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn random_nonce() -> Result<[u8; 16], TransportError> {
    let mut nonce = [0u8; 16];
    getrandom::fill(&mut nonce)
        .map_err(|e| TransportError::Pairing(format!("CSPRNG failure: {e}")))?;
    Ok(nonce)
}

fn generate_pin() -> Result<String, TransportError> {
    let mut buf = [0u8; 4];
    getrandom::fill(&mut buf)
        .map_err(|e| TransportError::Pairing(format!("CSPRNG failure: {e}")))?;
    let value = u32::from_le_bytes(buf) % 900_000 + 100_000;
    Ok(format!("{value:06}"))
}

fn hex_encode(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        let _ = write!(out, "{byte:02x}");
    }
    out
}

pub(crate) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}
