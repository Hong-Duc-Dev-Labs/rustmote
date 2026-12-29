//! Bounded session/handshake/heartbeat state machine, permission flags,
//! extended-display governor and pairing attempt limiter.
//!
//! Pure, clock-injected (`Instant` passed into every step) so invariants can be
//! checked without network I/O or sleeps.

use std::collections::{HashMap, VecDeque};
use std::fmt;
use std::time::{Duration, Instant};

pub const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(1);
pub const HEARTBEAT_TIMEOUT: Duration = Duration::from_secs(3);
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(3);
pub const MAX_PAIRING_ATTEMPTS: u32 = 3;
pub const PAIRING_LOCKOUT: Duration = Duration::from_secs(60);
pub const MAX_VIRTUAL_DISPLAYS_PER_PEER: u8 = 1;
pub const MAX_VIRTUAL_DISPLAYS_HOST_WIDE: u8 = 2;
pub const VIRTUAL_DISPLAY_MIN_UPDATE_INTERVAL: Duration = Duration::from_millis(500);
pub const MAX_DEVICE_NAME_BYTES: usize = 128;
pub const SUPPORTED_PROTO_VERSION: u8 = 1;
/// Bound on unacknowledged outbound heartbeats kept for ack matching.
pub const MAX_PENDING_HEARTBEATS: usize = 8;

/// Per-peer permission bitflags mirrored on the wire ACL.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Hash)]
pub struct PeerPermissions(u8);

impl PeerPermissions {
    pub const NONE: Self = Self(0);
    pub const VIEW_SCREEN: Self = Self(1 << 0);
    pub const CONTROL_INPUT: Self = Self(1 << 1);
    pub const EXTENDED_DISPLAY: Self = Self(1 << 2);
    pub const CLIPBOARD: Self = Self(1 << 3);
    pub const AUDIO: Self = Self(1 << 4);
    pub const FILE_TRANSFER: Self = Self(1 << 5);
    pub const UNATTENDED: Self = Self(1 << 6);
    /// The historical grant. New features always require a local opt-in.
    pub const DEFAULT_PAIRED: Self = Self(0x0F);
    pub const ALL: Self = Self(0x7F);

    #[must_use]
    pub const fn from_bits(bits: u8) -> Self {
        Self(bits & Self::ALL.0)
    }

    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    #[must_use]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) == other.0
    }

    pub const fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    pub const fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }
}

impl std::ops::BitOr for PeerPermissions {
    type Output = Self;

    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl std::ops::BitOrAssign for PeerPermissions {
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl fmt::Display for PeerPermissions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "0x{:02x}", self.0)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionRole {
    Host,
    Viewer,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SessionPhase {
    Handshake,
    Active,
    Closed,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionEvent {
    HelloSent,
    HelloReceived { proto_version: u8, device_name_len: usize },
    /// Host grants permissions after ACL + user consent; moves handshake → active.
    Authorized { permissions: PeerPermissions },
    /// Any post-handshake application control message received.
    ControlReceived,
    HeartbeatReceived { ts_us: u64 },
    HeartbeatAckReceived { echo_ts_us: u64 },
    /// Periodic timer.
    Tick,
    Close,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionAction {
    SendHeartbeat { ts_us: u64 },
    SendHeartbeatAck { echo_ts_us: u64 },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionError {
    WrongPhase(&'static str),
    InvalidHello(&'static str),
    UnsupportedVersion(u8),
    HandshakeTimeout,
    HeartbeatTimeout,
    NonMonotonicHeartbeat { previous: u64, got: u64 },
    UnexpectedHeartbeatAck { expected: Option<u64>, got: u64 },
    PermissionDenied(&'static str),
}

impl fmt::Display for SessionError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongPhase(msg) => write!(f, "invalid session phase: {msg}"),
            Self::InvalidHello(msg) => write!(f, "invalid hello: {msg}"),
            Self::UnsupportedVersion(v) => write!(f, "unsupported protocol version {v}"),
            Self::HandshakeTimeout => write!(f, "handshake timed out"),
            Self::HeartbeatTimeout => write!(f, "heartbeat timed out"),
            Self::NonMonotonicHeartbeat { previous, got } => {
                write!(f, "heartbeat timestamp went backwards: {got} < {previous}")
            }
            Self::UnexpectedHeartbeatAck { expected, got } => {
                write!(f, "heartbeat ack mismatch: expected {expected:?}, got {got}")
            }
            Self::PermissionDenied(msg) => write!(f, "permission denied: {msg}"),
        }
    }
}

impl std::error::Error for SessionError {}

#[derive(Debug, Clone)]
pub struct SessionState {
    role: SessionRole,
    phase: SessionPhase,
    hello_sent: bool,
    hello_received: bool,
    permissions: PeerPermissions,
    created_at: Instant,
    last_rx_at: Instant,
    last_tx_at: Instant,
    last_heartbeat_ts_us: Option<u64>,
    pending_heartbeats: VecDeque<u64>,
    last_peer_ts_us: Option<u64>,
}

impl SessionState {
    #[must_use]
    pub fn new(role: SessionRole, now: Instant) -> Self {
        Self {
            role,
            phase: SessionPhase::Handshake,
            hello_sent: false,
            hello_received: false,
            permissions: PeerPermissions::NONE,
            created_at: now,
            last_rx_at: now,
            last_tx_at: now,
            last_heartbeat_ts_us: None,
            pending_heartbeats: VecDeque::new(),
            last_peer_ts_us: None,
        }
    }

    #[must_use]
    pub fn role(&self) -> SessionRole {
        self.role
    }

    #[must_use]
    pub fn phase(&self) -> SessionPhase {
        self.phase
    }

    #[must_use]
    pub fn is_active(&self) -> bool {
        self.phase == SessionPhase::Active
    }

    #[must_use]
    pub fn permissions(&self) -> PeerPermissions {
        self.permissions
    }

    #[must_use]
    pub fn last_heartbeat_ts_us(&self) -> Option<u64> {
        self.last_heartbeat_ts_us
    }

    #[must_use]
    pub fn last_rx_at(&self) -> Instant {
        self.last_rx_at
    }

    /// Permission gate: requires an active session carrying the permission bit.
    pub fn require_permission(&self, perm: PeerPermissions) -> Result<(), SessionError> {
        if self.phase != SessionPhase::Active {
            return Err(SessionError::WrongPhase("session not active"));
        }
        if !self.permissions.contains(perm) {
            return Err(SessionError::PermissionDenied("permission bit not granted"));
        }
        Ok(())
    }

    /// Advance the state machine. Events are validated against the current phase;
    /// pre-handshake application activity is rejected.
    pub fn step(
        &mut self,
        event: SessionEvent,
        now: Instant,
    ) -> Result<Vec<SessionAction>, SessionError> {
        match self.phase {
            SessionPhase::Closed => match event {
                SessionEvent::Close | SessionEvent::Tick => Ok(Vec::new()),
                _ => Err(SessionError::WrongPhase("session closed")),
            },
            SessionPhase::Handshake => self.step_handshake(event, now),
            SessionPhase::Active => self.step_active(event, now),
        }
    }

    fn step_handshake(
        &mut self,
        event: SessionEvent,
        now: Instant,
    ) -> Result<Vec<SessionAction>, SessionError> {
        match event {
            SessionEvent::HelloSent => {
                if self.hello_sent {
                    return Err(SessionError::WrongPhase("duplicate hello sent"));
                }
                self.hello_sent = true;
                self.last_tx_at = now;
                self.maybe_activate_viewer();
                Ok(Vec::new())
            }
            SessionEvent::HelloReceived {
                proto_version,
                device_name_len,
            } => {
                if self.hello_received {
                    return Err(SessionError::WrongPhase("duplicate hello received"));
                }
                if proto_version != SUPPORTED_PROTO_VERSION {
                    return Err(SessionError::UnsupportedVersion(proto_version));
                }
                if device_name_len > MAX_DEVICE_NAME_BYTES {
                    return Err(SessionError::InvalidHello("device_name too long"));
                }
                self.hello_received = true;
                self.last_rx_at = now;
                self.maybe_activate_viewer();
                Ok(Vec::new())
            }
            SessionEvent::Authorized { permissions } => {
                if self.role != SessionRole::Host {
                    return Err(SessionError::WrongPhase(
                        "only host authorizes peer permissions",
                    ));
                }
                if !(self.hello_sent && self.hello_received) {
                    return Err(SessionError::WrongPhase("handshake incomplete"));
                }
                self.permissions = permissions;
                // Local approval may legitimately outlive the heartbeat timeout.
                self.last_rx_at = now;
                self.last_tx_at = now;
                self.phase = SessionPhase::Active;
                Ok(Vec::new())
            }
            SessionEvent::Tick => {
                if now.saturating_duration_since(self.created_at) >= HANDSHAKE_TIMEOUT {
                    self.phase = SessionPhase::Closed;
                    return Err(SessionError::HandshakeTimeout);
                }
                Ok(Vec::new())
            }
            SessionEvent::Close => {
                self.phase = SessionPhase::Closed;
                Ok(Vec::new())
            }
            SessionEvent::ControlReceived
            | SessionEvent::HeartbeatReceived { .. }
            | SessionEvent::HeartbeatAckReceived { .. } => {
                Err(SessionError::WrongPhase("no application traffic before auth"))
            }
        }
    }

    fn maybe_activate_viewer(&mut self) {
        if self.role == SessionRole::Viewer && self.hello_sent && self.hello_received {
            self.phase = SessionPhase::Active;
            self.permissions = PeerPermissions::DEFAULT_PAIRED;
        }
    }

    fn step_active(
        &mut self,
        event: SessionEvent,
        now: Instant,
    ) -> Result<Vec<SessionAction>, SessionError> {
        match event {
            SessionEvent::HelloSent | SessionEvent::HelloReceived { .. } => {
                Err(SessionError::WrongPhase("hello after active"))
            }
            SessionEvent::Authorized { permissions } => {
                if self.role != SessionRole::Host {
                    return Err(SessionError::WrongPhase("not host"));
                }
                // Re-authorization updates permission bits (e.g. ACL edit) without
                // changing phase, but only on an active host session.
                self.permissions = permissions;
                Ok(Vec::new())
            }
            SessionEvent::ControlReceived => {
                self.last_rx_at = now;
                Ok(Vec::new())
            }
            SessionEvent::HeartbeatReceived { ts_us } => {
                if let Some(previous) = self.last_peer_ts_us
                    && ts_us < previous
                {
                    return Err(SessionError::NonMonotonicHeartbeat { previous, got: ts_us });
                }
                self.last_peer_ts_us = Some(ts_us);
                self.last_rx_at = now;
                // Receiving peer heartbeats must not suppress our own outbound
                // heartbeat cadence (`last_tx_at` only tracks real sends).
                Ok(vec![SessionAction::SendHeartbeatAck { echo_ts_us: ts_us }])
            }
            SessionEvent::HeartbeatAckReceived { echo_ts_us } => {
                // Multiple heartbeats may be in flight when RTT > HEARTBEAT_INTERVAL;
                // accept an ack matching any pending outbound heartbeat.
                if let Some(pos) = self
                    .pending_heartbeats
                    .iter()
                    .position(|ts| *ts == echo_ts_us)
                {
                    for _ in 0..=pos {
                        self.pending_heartbeats.pop_front();
                    }
                    self.last_rx_at = now;
                    Ok(Vec::new())
                } else {
                    Err(SessionError::UnexpectedHeartbeatAck {
                        expected: self.pending_heartbeats.front().copied(),
                        got: echo_ts_us,
                    })
                }
            }
            SessionEvent::Tick => {
                if now.saturating_duration_since(self.last_rx_at) >= HEARTBEAT_TIMEOUT {
                    self.phase = SessionPhase::Closed;
                    return Err(SessionError::HeartbeatTimeout);
                }
                if now.saturating_duration_since(self.last_tx_at) >= HEARTBEAT_INTERVAL {
                    let ts_us = u64::try_from(
                        now.saturating_duration_since(self.created_at).as_micros(),
                    )
                    .unwrap_or(u64::MAX);
                    self.last_heartbeat_ts_us = Some(ts_us);
                    self.last_tx_at = now;
                    if self.pending_heartbeats.len() >= MAX_PENDING_HEARTBEATS {
                        self.pending_heartbeats.pop_front();
                    }
                    self.pending_heartbeats.push_back(ts_us);
                    return Ok(vec![SessionAction::SendHeartbeat { ts_us }]);
                }
                Ok(Vec::new())
            }
            SessionEvent::Close => {
                self.phase = SessionPhase::Closed;
                Ok(Vec::new())
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayError {
    PermissionDenied,
    HostCapExceeded,
    RateLimited { retry_after_ms: u64 },
}

impl fmt::Display for DisplayError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PermissionDenied => write!(f, "PERM_EXTENDED_DISPLAY not granted"),
            Self::HostCapExceeded => write!(f, "host-wide extended display cap reached"),
            Self::RateLimited { retry_after_ms } => {
                write!(f, "virtual display rate limited, retry in {retry_after_ms} ms")
            }
        }
    }
}

impl std::error::Error for DisplayError {}

#[derive(Debug, Clone, Copy, Default)]
struct PeerDisplaySlot {
    active: u8,
    last_request: Option<Instant>,
}

/// Enforces `PERM_EXTENDED_DISPLAY`, per-peer cap (1), host-wide cap (2) and
/// a 500 ms minimum interval between mode/orientation updates.
#[derive(Debug, Clone, Default)]
pub struct VirtualDisplayGovernor {
    active_host_wide: u8,
    peers: HashMap<[u8; 32], PeerDisplaySlot>,
}

impl VirtualDisplayGovernor {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn active_host_wide(&self) -> u8 {
        self.active_host_wide
    }

    #[must_use]
    pub fn active_for(&self, peer: &[u8; 32]) -> u8 {
        self.peers.get(peer).map_or(0, |slot| slot.active)
    }

    /// Authorize a `VirtualDisplayRequest` (create or update) for `peer`.
    pub fn authorize_request(
        &mut self,
        peer: [u8; 32],
        permissions: PeerPermissions,
        now: Instant,
    ) -> Result<(), DisplayError> {
        if !permissions.contains(PeerPermissions::EXTENDED_DISPLAY) {
            return Err(DisplayError::PermissionDenied);
        }
        let slot = self.peers.entry(peer).or_default();
        if let Some(last) = slot.last_request {
            let elapsed = now.saturating_duration_since(last);
            if elapsed < VIRTUAL_DISPLAY_MIN_UPDATE_INTERVAL {
                let remaining = VIRTUAL_DISPLAY_MIN_UPDATE_INTERVAL - elapsed;
                return Err(DisplayError::RateLimited {
                    retry_after_ms: u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX),
                });
            }
        }
        if slot.active > 0 {
            // Repeat request updates the peer's existing display (one per peer);
            // rate limit was already checked above.
            slot.last_request = Some(now);
            return Ok(());
        }
        if self.active_host_wide >= MAX_VIRTUAL_DISPLAYS_HOST_WIDE {
            return Err(DisplayError::HostCapExceeded);
        }
        slot.active += 1;
        slot.last_request = Some(now);
        self.active_host_wide += 1;
        Ok(())
    }

    /// Release a peer's displays (e.g. on disconnect), keeping the rate-limit
    /// timestamp to prevent immediate mode flaps after reconnects.
    pub fn release_peer(&mut self, peer: &[u8; 32]) {
        if let Some(slot) = self.peers.get_mut(peer)
            && slot.active > 0
        {
            self.active_host_wide = self.active_host_wide.saturating_sub(slot.active);
            slot.active = 0;
        }
    }

    /// Clear every active display slot (emergency removal / host stop) while
    /// keeping rate-limit timestamps so a reconnecting peer cannot flap modes.
    pub fn clear_active(&mut self) {
        self.active_host_wide = 0;
        for slot in self.peers.values_mut() {
            slot.active = 0;
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PairingFailureOutcome {
    pub attempts_remaining: u32,
    pub locked_out: bool,
    /// True when the host must rotate the PIN/nonce after this failure.
    pub rotate_credentials: bool,
}

#[derive(Debug, Clone, Copy, Default)]
struct PairingAttempts {
    failures: u32,
    locked_until: Option<Instant>,
}

/// Per-peer pairing brute-force limiter: 3 failed attempts → 60 s lockout.
#[derive(Debug, Clone, Default)]
pub struct PairingRateLimiter {
    peers: HashMap<[u8; 32], PairingAttempts>,
}

impl PairingRateLimiter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `Err(retry_after_ms)` while the peer is locked out.
    pub fn check(&mut self, peer: &[u8; 32], now: Instant) -> Result<(), u64> {
        let Some(entry) = self.peers.get_mut(peer) else {
            return Ok(());
        };
        if let Some(until) = entry.locked_until {
            if now < until {
                let remaining = until.saturating_duration_since(now);
                return Err(u64::try_from(remaining.as_millis()).unwrap_or(u64::MAX));
            }
            entry.locked_until = None;
            entry.failures = 0;
        }
        Ok(())
    }

    pub fn record_failure(&mut self, peer: &[u8; 32], now: Instant) -> PairingFailureOutcome {
        let entry = self.peers.entry(*peer).or_default();
        if let Some(until) = entry.locked_until {
            if now < until {
                return PairingFailureOutcome {
                    attempts_remaining: 0,
                    locked_out: true,
                    rotate_credentials: true,
                };
            }
            entry.locked_until = None;
            entry.failures = 0;
        }
        entry.failures = entry.failures.saturating_add(1);
        if entry.failures >= MAX_PAIRING_ATTEMPTS {
            entry.locked_until = Some(now + PAIRING_LOCKOUT);
            PairingFailureOutcome {
                attempts_remaining: 0,
                locked_out: true,
                rotate_credentials: true,
            }
        } else {
            PairingFailureOutcome {
                attempts_remaining: MAX_PAIRING_ATTEMPTS - entry.failures,
                locked_out: false,
                rotate_credentials: false,
            }
        }
    }

    pub fn record_success(&mut self, peer: &[u8; 32]) {
        self.peers.remove(peer);
    }
}
