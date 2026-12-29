//! QUIC (`iroh` 1.x) transport for Rustmote: endpoint setup with mDNS + relay
//! fallback, datagram/stream separation, QR/SPAKE2 pairing, persistent ACL and
//! the `rustmote/session/1` accept gate.

pub mod acl;
pub mod session_audio;
pub mod discovery;
pub mod file_transfer;
pub mod endpoint;
pub mod pairing;
pub mod session;

pub use acl::{
    AclStore, MemorySecretStore, PairedPeer, Permissions, SecretStore, load_or_create_device_secret,
    peer_key,
};
pub use endpoint::{RelayConfig, RustmoteEndpoint, TransportConfig, quic_transport_config};
pub use pairing::{
    PairApprovalRequest, PairModeKind, PairOutcome, PairRequest, PairingHost, PairingWindowInfo,
    QrPairingPayload, SasCode, pair_with_pin, pair_with_qr,
};
pub use session::{
    AcceptedSession, SessionControlRx, SessionControlTx, SessionDatagrams, SessionIo, SessionServer,
    SessionConsentRequest, SessionPermissionGuard,
};

/// Pairing ALPN (opt-in, time-boxed out-of-band pairing channel).
pub const ALPN_PAIR: &[u8] = b"rustmote/pair/1";
/// Runtime session ALPN (ACL-gated before any stream is read).
pub const ALPN_SESSION: &[u8] = b"rustmote/session/1";

use thiserror::Error;

#[derive(Debug, Error)]
pub enum TransportError {
    #[error("iroh transport error: {0}")]
    Iroh(String),
    #[error("protocol error: {0}")]
    Proto(#[from] rustmote_proto::ProtoError),
    #[error("session error: {0}")]
    Session(#[from] rustmote_core::SessionError),
    #[error("pairing rejected: {0}")]
    Pairing(String),
    #[error("pairing locked out, retry after {retry_after_ms} ms")]
    LockedOut { retry_after_ms: u64 },
    #[error("peer is not paired")]
    NotPaired,
    #[error("datagram too large: {size} bytes > connection limit {max} bytes")]
    DatagramTooLarge { size: usize, max: usize },
    #[error("datagram transport unavailable or buffer blocked")]
    DatagramsUnavailable,
    #[error("stream closed")]
    StreamClosed,
    #[error("io error: {0}")]
    Io(String),
    #[error("secret store error: {0}")]
    SecretStore(String),
    #[error("operation timed out: {0}")]
    Timeout(&'static str),
    #[error("invalid input: {0}")]
    InvalidInput(&'static str),
    #[error("acl persistence error: {0}")]
    Acl(String),
}

impl TransportError {
    /// Convert any displayable iroh error into a transport error without leaking types.
    pub(crate) fn from_display(err: impl std::fmt::Display) -> Self {
        Self::Iroh(err.to_string())
    }
}
