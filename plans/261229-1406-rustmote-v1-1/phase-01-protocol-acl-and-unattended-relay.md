# Phase 1: Protocol, ACL Extensions, Session Consent & Custom Relay UI

<!-- Updated: Red-Team + Validation Session 1 - Added Windows pre-activation session consent gate, exhaustive SessionPermissionGuard, peer_capabilities storage, pairing.rs/lib.rs/RustmoteNative.kt callers, and transport-layer RelayConfig validation + async rebind -->

## Context Links

- [plan.md](./plan.md)
- [crates/rustmote-core/src/session.rs](../../crates/rustmote-core/src/session.rs)
- [crates/rustmote-proto/src/capabilities.rs](../../crates/rustmote-proto/src/capabilities.rs)
- [crates/rustmote-proto/src/control.rs](../../crates/rustmote-proto/src/control.rs)
- [crates/rustmote-proto/src/datagram.rs](../../crates/rustmote-proto/src/datagram.rs)
- [crates/rustmote-transport/src/acl.rs](../../crates/rustmote-transport/src/acl.rs)
- [crates/rustmote-transport/src/pairing.rs](../../crates/rustmote-transport/src/pairing.rs)
- [crates/rustmote-transport/src/endpoint.rs](../../crates/rustmote-transport/src/endpoint.rs)
- [crates/rustmote-transport/src/session.rs](../../crates/rustmote-transport/src/session.rs)
- [crates/rustmote-ui-nsh/src/lib.rs](../../crates/rustmote-ui-nsh/src/lib.rs)

## Overview

Extend the wire protocol, capability bitflags, and per-peer ACL bitmask in a strictly backwards-compatible way (`PROTO_VERSION = 1`), harden `SessionPermissionGuard` to exhaustive matching across Windows and Android, build a real pre-activation interactive session-consent gate on Windows for `!PERM_UNATTENDED`, and expose `RelayConfig::Custom` (with transport-layer `https://` validation and clean async endpoint rebind) + per-peer permission toggles in Windows (`nsh`) and Android (`Kotlin`) settings UI.

## Requirements

### Functional
- Add `PeerPermissions` bits in `crates/rustmote-core/src/session.rs:28-38`:
  - `AUDIO = 1 << 4`
  - `FILE_TRANSFER = 1 << 5`
  - `UNATTENDED = 1 << 6`
  - Update `PeerPermissions::ALL = Self(0x7F)` and introduce `PeerPermissions::DEFAULT_PAIRED = Self(0x0F)` so newly paired peers never receive `UNATTENDED`, `AUDIO`, or `FILE_TRANSFER` by default.
  - Switch `crates/rustmote-transport/src/pairing.rs:1063`, `crates/rustmote-ui-nsh/src/lib.rs:1223`, and `android/app/src/main/java/dev/rustmote/ui/MainActivity.kt:27` to `DEFAULT_PAIRED` (`0x0F`).
- Re-export `PERM_AUDIO`, `PERM_FILE_TRANSFER`, `PERM_UNATTENDED` in `crates/rustmote-transport/src/acl.rs:17-20`.
- Add `HostCapabilities` bits in `crates/rustmote-proto/src/capabilities.rs:11-16`:
  - `AUDIO_SYSTEM = 1 << 5`
  - `AUDIO_MIC = 1 << 6`
  - `FILE_TRANSFER = 1 << 7`
  - Update `KNOWN_BITS = 0xFF`.
  - Store `pub peer_capabilities: HostCapabilities` on `AcceptedSession` (`crates/rustmote-transport/src/session.rs:437-443,546-554`) so host sessions know peer capabilities. Have only the **primary** viewer advertise `AUDIO_SYSTEM | AUDIO_MIC | FILE_TRANSFER` (keeping secondary monitor connections `run_monitor_session` at `HostCapabilities::empty()`).
- Promote `DatagramKind::AudioReserved = 5` in `crates/rustmote-proto/src/datagram.rs:18-45` to `DatagramKind::Audio = 5` (keeping `pub const AUDIO_RESERVED_KIND: u8 = 5`), tighten `DatagramHeader::validate` for `DatagramKind::Audio` (`monitor_id <= 1`, `chunk_idx == 0`, `chunk_count == 1`), and update existing tests (`crates/rustmote-proto/tests/wire.rs:351-365`, `crates/rustmote-media/tests/media.rs:711`).
- Add `ControlMsg` variants at the **end** of `ControlMsg` in `crates/rustmote-proto/src/control.rs` for audio control (`AudioStart { channel: AudioChannel, sample_rate_hz: u32, channels: u8 }`, `AudioStop { channel: AudioChannel }`, `AudioState { channel: AudioChannel, active: bool }`) with strict bounds validation (`sample_rate_hz == 48_000`, `channels in 1..=2`).
- **Exhaustive Live ACL Guard:**
  - Add `SessionPermissionGuard::has_permission(&self, perm: PeerPermissions) -> bool` (usable after `session.io.into_split()`) and delegate from `AcceptedSession`.
  - Replace `_ => None` in `SessionPermissionGuard::check_control_permission` (`session.rs:358-387`) with an **exhaustive** `match` gating `AudioStart`/`AudioStop`/`AudioState` on `PeerPermissions::AUDIO`.
  - Delete Android's duplicated `required_permission` in `crates/rustmote-android-bridge/src/bridge.rs:1289-1313`, store `Arc<SessionServer>` in `HostRuntime`, and use `SessionPermissionGuard` directly in Android `run_host_session`.
- **Pre-Activation Session Consent & `PERM_UNATTENDED`:**
  - Add an optional pre-activation session-consent hook in `SessionServer::accept_connection` (with a 30 s approval timeout separate from the 3 s `Hello` timeout) that runs **before** emitting `AcceptedSession` or allowing auxiliary bi-streams:
    - On **Windows Host**: paired peer **with** `PERM_UNATTENDED` auto-approves immediately; paired peer **without** `PERM_UNATTENDED` triggers an interactive Approve/Deny modal in `crates/rustmote-ui-nsh/src/lib.rs` (30 s timeout → reject cleanly).
    - On **Android Host**: Android 14–16 OS `MediaProjection` consent (`HostConsentActivity`) remains mandatory and non-bypassable for screen capture; `PERM_UNATTENDED` applies only to non-screen features (e.g., file transfer) while screen capture still requires OS consent.
- **Custom Relay & Per-Peer Settings UI:**
  - Enforce non-empty `urls` and `scheme() == "https"` inside `RustmoteEndpoint::bind` (`endpoint.rs:89-97`) and `QrPairingPayload::relay` (`pairing.rs:138-145`) — trust boundary, not UI-only.
  - Use `presets::Minimal` (plus mDNS / direct hints) for `RelayConfig::Custom` so private self-hosted relays do **not** leak `EndpointId` or internal relay URLs to public n0 DNS.
  - Implement async `rebind_endpoint(relay_config)` on both `DesktopController` (`app.rs`) and `AppBridge` (`bridge.rs`, executed off the Android UI thread): stop active viewers, await `router.shutdown().await` + `old_endpoint.close().await`, bind with new `RelayConfig`, and restart host if previously hosting.
  - Add `nativeListPeers` and `nativeSetPeerPermissions` JNI contracts in `rustmote-android-bridge` (`bridge.rs`, `jni_api.rs`, `RustmoteNative.kt`, `RustmoteBridge.kt`) and expose per-peer toggles (`Audio`, `File Transfer`, `Unattended`) + Relay settings in Windows (`crates/rustmote-ui-nsh/src/lib.rs`) and Android (`MainActivity.kt` / `HostScreen.kt`).

### Non-Functional
- `ACL_FILE_VERSION = 1` files created by v1 must deserialize cleanly with new bits defaulting to `0` (fail-closed).
- `ControlMsg` postcard/serde serialization must remain backwards-compatible for existing v1 enum variants (append new variants at the end of `ControlMsg` only).

## Related Code Files

- Modify: `crates/rustmote-core/src/session.rs` (`PeerPermissions`, `DEFAULT_PAIRED`)
- Modify: `crates/rustmote-proto/src/capabilities.rs` (`HostCapabilities`)
- Modify: `crates/rustmote-proto/src/datagram.rs` (`DatagramKind::Audio`, header validation)
- Modify: `crates/rustmote-proto/src/control.rs` (`AudioChannel`, `ControlMsg` audio variants + validation)
- Modify: `crates/rustmote-proto/tests/wire.rs`, `crates/rustmote-media/tests/media.rs` (update `AudioReserved` references)
- Modify: `crates/rustmote-transport/src/acl.rs` (re-export new perms, `DEFAULT_PAIRED`)
- Modify: `crates/rustmote-transport/src/pairing.rs` (`DEFAULT_PAIRED` at line 1063, `https://` check at `QrPairingPayload::relay`)
- Modify: `crates/rustmote-transport/src/endpoint.rs` (`https://` + non-empty `Custom` validation, `presets::Minimal` for private custom relay)
- Modify: `crates/rustmote-transport/src/session.rs` (`peer_capabilities` on `AcceptedSession`, exhaustive `SessionPermissionGuard::check_control_permission`, `has_permission`, pre-activation session-consent hook)
- Modify: `crates/rustmote-ui-nsh/src/app.rs`, `crates/rustmote-ui-nsh/src/lib.rs` (`DEFAULT_PAIRED` at `lib.rs:1223`, Windows session-consent modal, per-peer permission checkboxes, Relay settings + `rebind_endpoint`)
- Modify: `crates/rustmote-android-bridge/src/bridge.rs`, `crates/rustmote-android-bridge/src/jni_api.rs` (`SessionPermissionGuard` migration, `HostRuntime` stores `SessionServer`, `nativeListPeers`/`nativeSetPeerPermissions`, async `rebind_endpoint`)
- Modify: `android/app/src/main/java/dev/rustmote/bridge/RustmoteNative.kt`, `android/app/src/main/java/dev/rustmote/bridge/RustmoteBridge.kt`, `android/app/src/main/java/dev/rustmote/ui/HostScreen.kt`, `android/app/src/main/java/dev/rustmote/ui/MainActivity.kt` (`DEFAULT_PAIRED`, Settings UI for Custom Relay URL + per-peer toggles)

## Implementation Steps

1. Update `PeerPermissions` (`ALL = 0x7F`, `DEFAULT_PAIRED = 0x0F`) in `crates/rustmote-core/src/session.rs` and update all pairing callers (`pairing.rs:1063`, `lib.rs:1223`, `MainActivity.kt:27`) to `DEFAULT_PAIRED`.
2. Update `HostCapabilities`, `DatagramKind::Audio` (+ strict `DatagramHeader::validate`), `ControlMsg` (appended at end), and existing tests (`wire.rs`, `media.rs`) with unit tests pinning v1 variant indices.
3. Add `peer_capabilities` to `AcceptedSession`, make `SessionPermissionGuard::check_control_permission` exhaustive with `has_permission()`, migrate Android `bridge.rs` off duplicated `required_permission`, and add the pre-activation 30 s session-consent hook in `SessionServer`.
4. Harden `RelayConfig::Custom` inside `endpoint.rs` (`https://`, non-empty, `presets::Minimal`) and `pairing.rs`, and implement async `rebind_endpoint` (full `router.shutdown().await` + `endpoint.close().await`) on Windows and Android.
5. Wire Windows session-consent modal + per-peer permission toggles + Relay UI in `crates/rustmote-ui-nsh/src/lib.rs`, and add `nativeListPeers`/`nativeSetPeerPermissions` + Relay/permission UI on Android.

## Success Criteria

- `cargo test -p rustmote-core -p rustmote-proto -p rustmote-transport -p rustmote-media` passes, including tests for v1 ACL deserialization, `DEFAULT_PAIRED` excluding `UNATTENDED`/`AUDIO`/`FILE_TRANSFER`, exhaustive `check_control_permission`, and `ControlMsg` variant index stability.
- On Windows Host, a paired peer **with** `PERM_UNATTENDED` connects without a prompt; revoking `PERM_UNATTENDED` shows the 30 s interactive consent modal on next connect and denies on timeout/reject.
- `RustmoteEndpoint::bind` rejects `http://` and empty `RelayConfig::Custom`, and rebinding RelayConfig cleanly shuts down the previous `Router` + `Endpoint` without split-brain connections or Android UI ANR.

## Risk Assessment

- **Enum discriminant drift:** Inserting new `ControlMsg` variants in the middle of the enum would break v1 peers (postcard encodes variant index). **Mitigation:** Append strictly at the end of `ControlMsg` and pin existing variant indices in a unit test.
- **Session consent timeout vs viewer `HANDSHAKE_TIMEOUT`:** Viewer `Handshake` currently times out at 3 s (`HANDSHAKE_TIMEOUT`). **Mitigation:** Send `Hello` within 3 s and hold post-Hello authorization / `SessionAccepted` or keep viewer heartbeat tolerance during the 30 s consent window (tested in `rustmote-transport`).
