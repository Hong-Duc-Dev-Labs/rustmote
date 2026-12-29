//! Windows host capture, hardware encoding, cursor separation and the lazy
//! per-monitor streaming pipeline.
//!
//! Builds on `rustmote-core` topology traits and `rustmote-media`/`rustmote-proto`
//! wire framing. Windows-only; the crate is empty on other targets.

#![cfg(windows)]

pub mod capture;
pub mod clipboard;
pub mod cursor;
pub mod encode;
pub mod error;
pub mod gpu;
pub mod input;
pub mod monitors;
pub mod pipeline;
pub mod secret_store;
pub mod vdd;

pub use capture::{CaptureBackendKind, CaptureError, CapturedFrame, FrameSource, PointerUpdate};
pub use clipboard::{ClipboardSync, ClipboardWatcher, EchoGuard, hash_clipboard_text};
pub use input::coords::{PointerTarget, VirtualDesktop, map_normalized_point};
pub use input::scancode::{PressedKeyGuard, Scancode, hid_to_scancode};
pub use input::{
    InputController, InputMode, InputSink, RUSTMOTE_INJECT_TAG, WindowsInputSink,
};
pub use cursor::{CursorDatagram, CursorShape, CursorTracker};
pub use encode::{
    EncodedAccessUnit, EncoderKind, EncoderSettings, MfH264Encoder, SwH264Encoder,
    access_unit_has_vcl, contains_b_slice, h264_slice_types, normalize_access_unit,
    parse_sps_dimensions,
};
pub use error::HostError;
pub use gpu::{CrossAdapterBridge, GpuDevice, Nv12Converter, scaled_even_dimensions};
pub use monitors::{
    MonitorBinding, WinMonitorProvider, is_virtual_adapter_description, stable_monitor_id,
    wire_monitor_id,
};
pub use pipeline::{
    CaptureState, DatagramSink, LatencySummary, PauseReason, PipelineConfig, PipelineEvent,
    PipelineManager, PipelineStatsSnapshot, StreamSelection, SubscriptionTable, ViewerId,
};
pub use secret_store::{DATA_DIR_NAME, DpapiSecretStore, default_data_dir};
pub use vdd::{
    ActiveVirtualDisplay, HEARTBEAT_INTERVAL, LayoutPreference, LayoutStore, SudoVdaBackend,
    WATCHDOG_TIMEOUT, VirtualDisplayManager, VirtualDisplaySide, WatchdogClock,
};

use std::sync::LazyLock;
use std::time::Instant;

static START: LazyLock<Instant> = LazyLock::new(Instant::now);

/// Process-wide monotonic microsecond clock used for capture timestamps and telemetry.
pub(crate) fn monotonic_us() -> u64 {
    START.elapsed().as_micros() as u64
}
