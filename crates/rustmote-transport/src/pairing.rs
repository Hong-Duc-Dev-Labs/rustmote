//! Out-of-band pairing over the `rustmote/pair/1` ALPN:
//!
//! - Mode A (QR + ephemeral single-use 128-bit nonce, 60 s TTL): host displays a
//!   QR payload; the nonce and both `EndpointId`s are bound into the transcript
//!   and shared key. Host still requires explicit one-tap approval with SAS.
//! - Mode B (6-digit PIN + SPAKE2): client and host run SPAKE2 over the stream
//!   with both `EndpointId`s as identities, derive a 4-digit SAS, verify key
//!   confirmation, then require explicit host approval.
//!
//! Security properties:
//! - Client-first confirmation: the host never sends its key-confirmation MAC
//!   or SAS until the client has proven knowledge of the PIN/nonce, so an
//!   attacker gets no local oracle without committing a guess that is counted
//!   as a failure.
//! - PIN handshakes are strictly serialized (one in flight on the host) and
//!   every failure counts against both a per-peer limiter (3 failures → 60 s
//!   lockout) and a per-window global budget (`MAX_WINDOW_FAILURES`), so
//!   ephemeral `EndpointId` Sybils cannot brute-force in parallel.
//! - Every failed attempt (including host rejection) rotates the PIN and QR
//!   nonce; the rotated `PairingWindowInfo` is published to the host UI via a
//!   `tokio::sync::watch` channel and readable through `current_window_info`.
//!
//! Both modes are opt-in and time-boxed (120 s pairing window).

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
use rustmote_proto::datagram::hex::{decode_hex, encode_hex};
use rustmote_proto::OsKind;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use spake2::{Ed25519Group, Identity, Password, Spake2};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::timeout;

use crate::TransportError;
use crate::acl::{AclStore, PairedPeer, peer_key};
use crate::discovery::endpoint_addr_with_hints;

pub const PAIR_PROTO_VERSION: u8 = 1;
pub const QR_TICKET_TTL: Duration = Duration::from_secs(60);
pub const PAIRING_WINDOW: Duration = Duration::from_secs(120);
pub const PAIR_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
pub const APPROVAL_TIMEOUT: Duration = Duration::from_secs(30);
/// Client wait for the final `Result` (includes the 30 s host approval window).
pub const PAIR_RESULT_TIMEOUT: Duration =
    APPROVAL_TIMEOUT.saturating_add(PAIR_HANDSHAKE_TIMEOUT);
pub const PAIR_FRAME_MAX: usize = 16 * 1024;
pub const MAX_PAIR_DEVICE_NAME_BYTES: usize = MAX_DEVICE_NAME_BYTES;
/// Global failed-attempt budget per pairing window (anti-Sybil), independent
/// of the per-peer limiter.
pub const MAX_WINDOW_FAILURES: u32 = 3;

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
            pairing_nonce: encode_hex(&nonce),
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
        let bytes = decode_hex(&self.pairing_nonce)
            .map_err(|_| TransportError::Pairing("invalid pairing_nonce hex".to_string()))?;
        let nonce: [u8; 16] = bytes.as_slice().try_into().map_err(|_| {
            TransportError::Pairing("pairing_nonce must be 128 bits".to_string())
        })?;
        Ok(nonce)
    }

    pub fn relay(&self) -> Result<Option<RelayUrl>, TransportError> {
        match &self.relay_url {
            None => Ok(None),
            Some(raw) => crate::endpoint::parse_relay_url(raw)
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
    /// Host challenge. Deliberately carries no key-confirmation MAC or SAS:
    /// those are only sent after the client proves knowledge of the secret.
    Challenge {
        host_name: String,
        msg_b: Option<Vec<u8>>,
    },
    /// Client key-confirmation MAC (sent before the host reveals anything).
    Confirm {
        mac: [u8; 16],
    },
    /// Host key-confirmation MAC + SAS, sent only after `Confirm` verified.
    HostConfirm {
        confirm: [u8; 16],
        sas: u16,
    },
    /// Client verified the host's confirmation MAC and SAS.
    ConfirmAck,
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
    relay_url: Option<RelayUrl>,
    lan_addrs: Vec<SocketAddr>,
    failures: u32,
    /// Bumped on every credential rotation; in-flight handshakes are invalidated.
    epoch: u64,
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
    /// At most one PIN handshake in flight per host.
    pin_gate: tokio::sync::Mutex<()>,
    /// Latest pairing window credentials (None when no window is open).
    window_tx: watch::Sender<Option<PairingWindowInfo>>,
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
        let (window_tx, _) = watch::channel(None);
        Self {
            endpoint_id,
            host_name: host_name.into(),
            acl,
            approvals,
            state: Mutex::new(PairingHostState::default()),
            pin_gate: tokio::sync::Mutex::new(()),
            window_tx,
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
        let info = PairingWindowInfo {
            payload,
            qr_text,
            pin: pin.clone(),
        };
        let mut state = self.lock_state();
        state.window = Some(PairingWindowState {
            opened_at: now,
            pin,
            ticket: QrTicket {
                nonce,
                expires_at_unix_s: expires_at,
                issued_at: now,
                consumed: false,
            },
            relay_url,
            lan_addrs: lan_addrs.to_vec(),
            failures: 0,
            epoch: 0,
        });
        drop(state);
        self.window_tx.send_replace(Some(info.clone()));
        Ok(info)
    }

    pub fn close_window(&self) {
        self.lock_state().window = None;
        self.window_tx.send_replace(None);
    }

    #[must_use]
    pub fn is_window_open(&self, now: Instant) -> bool {
        let state = self.lock_state();
        state
            .window
            .as_ref()
            .is_some_and(|window| now.saturating_duration_since(window.opened_at) < PAIRING_WINDOW)
    }

    /// Current pairing credentials (PIN + QR payload), reflecting rotations
    /// after failed attempts.
    #[must_use]
    pub fn current_window_info(&self) -> Option<PairingWindowInfo> {
        let state = self.lock_state();
        state
            .window
            .as_ref()
            .and_then(|window| self.build_window_info(window))
    }

    /// Subscribe to pairing-window updates (opened, rotated after failure, closed).
    #[must_use]
    pub fn window_watch(&self) -> watch::Receiver<Option<PairingWindowInfo>> {
        self.window_tx.subscribe()
    }

    fn build_window_info(&self, window: &PairingWindowState) -> Option<PairingWindowInfo> {
        let payload = QrPairingPayload::new(
            self.endpoint_id,
            window.relay_url.clone(),
            &window.lan_addrs,
            window.ticket.nonce,
            window.ticket.expires_at_unix_s,
        );
        let qr_text = payload.encode().ok()?;
        Some(PairingWindowInfo {
            payload,
            qr_text,
            pin: window.pin.clone(),
        })
    }

    fn lock_state(&self) -> std::sync::MutexGuard<'_, PairingHostState> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn publish_window_locked(state: &PairingHostState, host: &Self) {
        let info = state
            .window
            .as_ref()
            .and_then(|window| host.build_window_info(window));
        host.window_tx.send_replace(info);
    }

    fn rotate_credentials_locked(
        state: &mut PairingHostState,
        now: Instant,
        now_unix_s: u64,
    ) {
        let Some(window) = state.window.as_mut() else {
            return;
        };
        window.epoch = window.epoch.wrapping_add(1);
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
        if let Some(window) = state.window.as_mut() {
            window.failures = window.failures.saturating_add(1);
        }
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
        let outcome = Self::record_failure_locked(&mut state, peer, now, now_unix_s);
        Self::publish_window_locked(&state, self);
        outcome
    }

    fn credential_epoch_valid(&self, expected_epoch: u64, now: Instant) -> bool {
        let state = self.lock_state();
        state.window.as_ref().is_some_and(|window| {
            now.saturating_duration_since(window.opened_at) < PAIRING_WINDOW
                && window.epoch == expected_epoch
        })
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
            let elapsed = now.saturating_duration_since(window.opened_at);
            if elapsed >= PAIRING_WINDOW {
                return Err(TransportError::Pairing(
                    "pairing window expired".to_string(),
                ));
            }
            if window.failures >= MAX_WINDOW_FAILURES {
                let remaining = PAIRING_WINDOW.saturating_sub(elapsed);
                return Err(TransportError::LockedOut {
                    retry_after_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
                });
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
                if !ct_eq(&ticket.nonce, nonce) {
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
                let epoch = window.epoch;
                let key = qr_shared_key(nonce, peer, &self.endpoint_id);
                let transcript = nonce.to_vec();
                let (host_mac, client_mac) =
                    confirmation_macs(&key, peer, &self.endpoint_id, &transcript);
                let sas = SasCode::derive(&key, peer, &self.endpoint_id, &transcript);
                Ok(ChallengePlan {
                    challenge: PairMsg::Challenge {
                        host_name: self.host_name.clone(),
                        msg_b: None,
                    },
                    expected_client_mac: client_mac,
                    host_mac,
                    sas,
                    mode: PairModeKind::Qr,
                    epoch,
                })
            }
            PairAuth::Pin { msg_a } => {
                let (pin, epoch) = {
                    let window = state.window.as_ref().ok_or_else(|| {
                        TransportError::Pairing("pairing mode is not active on host".to_string())
                    })?;
                    (window.pin.clone(), window.epoch)
                };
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
                    },
                    expected_client_mac: client_mac,
                    host_mac,
                    sas,
                    mode: PairModeKind::Pin,
                    epoch,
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

        // Strictly serialize PIN handshakes: at most one in-flight attempt can
        // hold the SPAKE2 secret-exchange/confirmation phase at a time.
        let _pin_guard = if matches!(auth, PairAuth::Pin { .. }) {
            match self.pin_gate.try_lock() {
                Ok(guard) => Some(guard),
                Err(_) => {
                    let _ = send_result_and_wait(
                        &mut send,
                        &mut recv,
                        false,
                        Some("pairing busy: another attempt is in progress"),
                    )
                    .await;
                    return Err(TransportError::Pairing("pairing busy".to_string()));
                }
            }
        } else {
            None
        };

        let plan = match self.prepare_challenge(&peer_id, &auth, now, now_unix_s) {
            Ok(plan) => plan,
            Err(TransportError::LockedOut { retry_after_ms }) => {
                let reason = if self.has_window() {
                    "pairing window locked after too many failures"
                } else {
                    "pairing locked out"
                };
                let _ = send_result_and_wait(&mut send, &mut recv, false, Some(reason)).await;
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
                let _ = self.record_failure(&peer_id, Instant::now(), unix_now_secs());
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
            let _ = self.record_failure(&peer_id, Instant::now(), unix_now_secs());
            let _ = send_result_and_wait(&mut send, &mut recv, false, Some("expected confirm"))
                .await;
            return Err(TransportError::Pairing(
                "expected pairing confirm".to_string(),
            ));
        };
        let epoch_ok = self.credential_epoch_valid(plan.epoch, Instant::now());
        if !ct_eq(&mac, &plan.expected_client_mac) || !epoch_ok {
            let outcome = self.record_failure(&peer_id, Instant::now(), unix_now_secs());
            let reason = if outcome.locked_out {
                "authentication failed; locked out for 60s"
            } else {
                "authentication failed"
            };
            let _ = send_result_and_wait(&mut send, &mut recv, false, Some(reason)).await;
            return Err(TransportError::Pairing("key confirmation failed".to_string()));
        }

        // Only after the client has proven the shared secret do we reveal the
        // host confirmation MAC and SAS.
        write_msg_timeout(
            &mut send,
            &PairMsg::HostConfirm {
                confirm: plan.host_mac,
                sas: plan.sas.0,
            },
        )
        .await?;
        match read_msg_timeout(&mut recv).await {
            Ok(PairMsg::ConfirmAck) => {}
            Ok(_) => {
                let _ = self.record_failure(&peer_id, Instant::now(), unix_now_secs());
                let _ =
                    send_result_and_wait(&mut send, &mut recv, false, Some("expected confirm ack"))
                        .await;
                return Err(TransportError::Pairing(
                    "expected confirmation ack".to_string(),
                ));
            }
            Err(err) => {
                let _ = self.record_failure(&peer_id, Instant::now(), unix_now_secs());
                let _ = send_result_and_wait(
                    &mut send,
                    &mut recv,
                    false,
                    Some("authentication failed"),
                )
                .await;
                return Err(err);
            }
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
            // Host rejection rotates credentials and counts as a failure so
            // repeated approval-dialog spam is not free.
            let _ = self.record_failure(&peer_id, Instant::now(), unix_now_secs());
            let _ =
                send_result_and_wait(&mut send, &mut recv, false, Some("rejected by host")).await;
            return Ok(());
        };

        let now_us = unix_now_secs().saturating_mul(1_000_000);
        let peer = PairedPeer {
            endpoint_id: peer_key(&peer_id),
            display_name: device_name,
            permissions,
            paired_at_us: now_us,
            last_seen_us: now_us,
        };
        // Persisting the ACL may hit a slow OS keystore (Android Keystore
        // Binder IPC + SharedPreferences commit); keep it off async workers.
        let acl = Arc::clone(&self.acl);
        let persist_result = tokio::task::spawn_blocking(move || {
            let mut acl = acl.write().unwrap_or_else(|poisoned| poisoned.into_inner());
            acl.allow(peer)
        })
        .await
        .map_err(|err| TransportError::SecretStore(format!("join: {err}")))
        .and_then(|result| result);
        if let Err(err) = persist_result {
            let _ = self.record_failure(&peer_id, Instant::now(), unix_now_secs());
            let _ = send_result_and_wait(&mut send, &mut recv, false, Some("host error")).await;
            return Err(err);
        }
        {
            let mut state = self.lock_state();
            state.rate_limiter.record_success(&peer_key(&peer_id));
            state.window = None;
            self.window_tx.send_replace(None);
        }
        send_result_and_wait(&mut send, &mut recv, true, None).await?;
        Ok(())
    }

    fn has_window(&self) -> bool {
        self.lock_state().window.is_some()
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
    host_mac: [u8; 16],
    sas: SasCode,
    mode: PairModeKind,
    epoch: u64,
}

/// Client-side handshake using a 6-digit PIN + SPAKE2.
///
/// `on_sas` is invoked as soon as the client can derive the 4-digit SAS, before
/// the host user is asked to approve, so the UI can display it immediately.
pub async fn pair_with_pin(
    conn: &Connection,
    local_id: EndpointId,
    device_name: &str,
    os_kind: OsKind,
    pin: &str,
    on_sas: impl FnOnce(SasCode),
) -> Result<PairOutcome, TransportError> {
    validate_client_hello(device_name)?;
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

    let (host_name, msg_b) = match expect_challenge(read_msg_timeout(&mut recv).await?) {
        Ok(parsed) => parsed,
        Err(err) => {
            let _ = send.finish();
            return Err(err);
        }
    };
    let msg_b = msg_b.ok_or_else(|| {
        let _ = send.finish();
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
        on_sas,
    )
    .await
}

/// Client-side handshake using a scanned QR payload (ephemeral nonce).
///
/// `on_sas` is invoked before the host approval wait, as in [`pair_with_pin`].
pub async fn pair_with_qr(
    conn: &Connection,
    local_id: EndpointId,
    device_name: &str,
    os_kind: OsKind,
    qr: &QrPairingPayload,
    on_sas: impl FnOnce(SasCode),
) -> Result<PairOutcome, TransportError> {
    validate_client_hello(device_name)?;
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

    let (host_name, msg_b) = match expect_challenge(read_msg_timeout(&mut recv).await?) {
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
        on_sas,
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
    on_sas: impl FnOnce(SasCode),
) -> Result<PairOutcome, TransportError> {
    let (expected_host_mac, client_mac) =
        confirmation_macs(key, local_id, host_id, transcript);
    let sas = SasCode::derive(key, local_id, host_id, transcript);
    // Surface the SAS to the client UI immediately, before the host user has
    // to verify and approve.
    on_sas(sas);

    // Client-first confirmation: send our MAC before the host reveals its own.
    write_msg_timeout(send, &PairMsg::Confirm { mac: client_mac }).await?;
    let reply = match read_msg_timeout(recv).await {
        Ok(msg) => msg,
        Err(err) => {
            let _ = send.finish();
            return Err(err);
        }
    };
    let (host_confirm, sas_wire) = match reply {
        PairMsg::HostConfirm { confirm, sas } => (confirm, sas),
        PairMsg::Result { accepted: false, reason } => {
            let _ = send.finish();
            return Err(TransportError::Pairing(
                reason.unwrap_or_else(|| "host rejected pairing".to_string()),
            ));
        }
        other => {
            let _ = send.finish();
            return Err(TransportError::Pairing(format!(
                "expected host confirmation, got {other:?}"
            )));
        }
    };
    if !ct_eq(&host_confirm, &expected_host_mac) || sas_wire != sas.0 {
        // Host did not prove the shared secret: abort so the host does not
        // enter the human-approval step.
        let _ = write_msg_timeout(
            send,
            &PairMsg::Result {
                accepted: false,
                reason: Some("host key confirmation mismatch".to_string()),
            },
        )
        .await;
        let _ = send.finish();
        return Err(TransportError::Pairing(
            "host key confirmation or SAS mismatch (tampered handshake)".to_string(),
        ));
    }
    write_msg_timeout(send, &PairMsg::ConfirmAck).await?;

    // Host approval can take up to APPROVAL_TIMEOUT; wait longer than the
    // handshake timeout so a human clicking Accept does not desync host ACL.
    let result = match read_msg_timeout_with(recv, PAIR_RESULT_TIMEOUT).await {
        Ok(msg) => msg,
        Err(err) => {
            let _ = send.finish();
            return Err(err);
        }
    };
    let _ = send.finish();
    match result {
        PairMsg::Result { accepted: true, .. } => {
            let now_us = unix_now_secs().saturating_mul(1_000_000);
            Ok(PairOutcome {
                peer: PairedPeer {
                    endpoint_id: peer_key(host_id),
                    display_name: host_name.to_string(),
                    permissions: PeerPermissions::DEFAULT_PAIRED,
                    paired_at_us: now_us,
                    last_seen_us: now_us,
                },
                sas,
            })
        }
        PairMsg::Result {
            accepted: false,
            reason,
        } => Err(TransportError::Pairing(
            reason.unwrap_or_else(|| "host rejected pairing".to_string()),
        )),
        other => Err(TransportError::Pairing(format!(
            "expected pairing result, got {other:?}"
        ))),
    }
}

fn expect_challenge(
    msg: PairMsg,
) -> Result<(String, Option<Vec<u8>>), TransportError> {
    match msg {
        PairMsg::Challenge { host_name, msg_b } => Ok((host_name, msg_b)),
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

fn validate_client_hello(device_name: &str) -> Result<(), TransportError> {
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

async fn read_msg_timeout_with(
    recv: &mut RecvStream,
    limit: Duration,
) -> Result<PairMsg, TransportError> {
    timeout(limit, read_pair_msg(recv))
        .await
        .map_err(|_| TransportError::Timeout("pair read"))?
}

async fn read_msg_timeout(recv: &mut RecvStream) -> Result<PairMsg, TransportError> {
    read_msg_timeout_with(recv, PAIR_HANDSHAKE_TIMEOUT).await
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
    let host_digest = domain_hash(
        b"rustmote-pair-host-confirm-v1",
        key,
        client_id,
        host_id,
        transcript,
    );
    let client_digest = domain_hash(
        b"rustmote-pair-client-confirm-v1",
        key,
        client_id,
        host_id,
        transcript,
    );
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

pub(crate) fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::endpoint::{RustmoteEndpoint, TransportConfig};
    use crate::ALPN_PAIR;
    use iroh::protocol::Router;
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

    fn dial_hints(ep: &iroh::Endpoint) -> Vec<SocketAddr> {
        ep.bound_sockets()
            .into_iter()
            .map(|socket| match socket {
                SocketAddr::V4(v4) => {
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), v4.port())
                }
                SocketAddr::V6(v6) => {
                    SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), v6.port())
                }
            })
            .collect()
    }

    #[tokio::test]
    async fn client_first_confirmation_and_serialized_pin_attempts() {
        let host_ep = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .unwrap();
        let acl = Arc::new(RwLock::new(AclStore::in_memory()));
        let host = Arc::new(PairingHost::new(host_ep.id(), "Host", acl.clone(), None));
        let info = host.open_window(Instant::now(), unix_now_secs(), None, &[]).unwrap();
        let router = Router::builder(host_ep.endpoint().clone())
            .accept(ALPN_PAIR, host.clone())
            .spawn();

        // Client A starts a PIN handshake and stalls after reading Challenge.
        let client_a = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .unwrap();
        let conn_a = client_a
            .connect_with_hints(
                host_ep.id(),
                None,
                &dial_hints(host_ep.endpoint()),
                ALPN_PAIR,
            )
            .await
            .unwrap();
        let (mut send_a, mut recv_a) = conn_a.open_bi().await.unwrap();
        let (_spake, msg_a) = Spake2::<Ed25519Group>::start_a(
            &Password::new(info.pin.as_bytes()),
            &Identity::new(client_a.id().as_bytes()),
            &Identity::new(host_ep.id().as_bytes()),
        );
        write_msg_timeout(
            &mut send_a,
            &PairMsg::Hello {
                proto_version: PAIR_PROTO_VERSION,
                device_name: "Staller".to_string(),
                os_kind: OsKind::Android,
                auth: PairAuth::Pin { msg_a },
            },
        )
        .await
        .unwrap();
        // Challenge must contain only host_name + SPAKE2 message (no MAC/SAS).
        match read_msg_timeout(&mut recv_a).await.unwrap() {
            PairMsg::Challenge { msg_b, .. } => assert!(msg_b.is_some()),
            other => panic!("expected Challenge, got {other:?}"),
        }
        // Host must send nothing further until client proves the PIN.
        let stalled = timeout(Duration::from_millis(150), read_pair_msg(&mut recv_a)).await;
        assert!(stalled.is_err(), "host leaked data before client Confirm");

        // Client B starts a second PIN attempt while A holds the PIN gate:
        // it must be rejected as busy instead of running concurrently.
        let client_b = RustmoteEndpoint::bind(TransportConfig::lan_only(None))
            .await
            .unwrap();
        let conn_b = client_b
            .connect_with_hints(
                host_ep.id(),
                None,
                &dial_hints(host_ep.endpoint()),
                ALPN_PAIR,
            )
            .await
            .unwrap();
        let busy = timeout(
            Duration::from_secs(3),
            pair_with_pin(
                &conn_b,
                client_b.id(),
                "Second",
                OsKind::Android,
                &info.pin,
                |_| {},
            ),
        )
        .await
        .expect("busy check timed out")
        .expect_err("concurrent PIN attempt must be rejected");
        assert!(
            format!("{busy}").contains("busy"),
            "unexpected error: {busy}"
        );
        assert!(acl.read().unwrap().is_empty());

        // Abort client A so the host records the failure and rotates credentials.
        let _ = send_a.finish();
        drop(conn_a);
        drop(conn_b);
        drop(client_a);
        drop(client_b);
        let _ = timeout(Duration::from_secs(3), async {
            loop {
                if let Some(current) = host.current_window_info() {
                    if current.pin != info.pin {
                        break;
                    }
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;

        let _ = router.shutdown().await;
        host_ep.close().await;
    }
}
