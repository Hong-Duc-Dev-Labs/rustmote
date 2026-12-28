use rustmote_core::{CoreError, MonitorId};
use thiserror::Error;

/// Errors surfaced by the Windows host capture/encode pipeline.
#[derive(Debug, Error)]
pub enum HostError {
    #[error("win32 error: {0}")]
    Windows(#[from] windows::core::Error),
    #[error("capture error: {0}")]
    Capture(String),
    #[error("encode error: {0}")]
    Encode(String),
    #[error("monitor not found: {0:?}")]
    MonitorNotFound(MonitorId),
    #[error("no hardware or software H.264 encoder available: {0}")]
    NoEncoder(String),
    #[error("pipeline error: {0}")]
    Pipeline(String),
    #[error("core error: {0}")]
    Core(#[from] CoreError),
    #[error("input error: {0}")]
    Input(String),
    #[error("permission denied: {0}")]
    PermissionDenied(&'static str),
    #[error("clipboard error: {0}")]
    Clipboard(String),
    #[error("media error: {0}")]
    Media(#[from] rustmote_media::MediaError),
    #[error("transport error: {0}")]
    Transport(#[from] rustmote_transport::TransportError),
    #[error("protocol error: {0}")]
    Proto(#[from] rustmote_proto::ProtoError),
}
