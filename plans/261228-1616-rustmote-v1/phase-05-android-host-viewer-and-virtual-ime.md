---
phase: 5
title: "Phase 5: Android Pure-App Host & Viewer (No ADB, No Root) + Vietnamese Virtual IME"
status: completed
priority: P1
effort: "6-7d"
dependencies: [1, 2]
---

# Phase 5: Android Pure-App Host & Viewer (No ADB, No Root) + Vietnamese Virtual IME

## Goal
Implement the complete Android side (`rustmote-android-bridge` JNI library + `android/` Kotlin services and viewer UI honoring the Phase 0 `nsh`/fallback decision) enabling both **Android Viewer → Windows** and **PC → Android Host Control (pure app, zero ADB, zero root)** with reliable Vietnamese text input via the Rustmote Virtual IME (`InputMethodService`).

## Requirements
- **Zero ADB / Zero Root Policy & Strict Process/IPC Isolation** *(Red-Team Finding #3)*: Everything works purely via official Android SDK APIs (`MediaProjection`, `MediaCodec`, `AccessibilityService`, `InputMethodService`, `SurfaceView` / `NshView`). All Rustmote Android services run in-process communicating via internal Kotlin channels/Flows (ZERO unprotected broadcast receivers; `ScreenCaptureService` strictly `android:exported="false"`; `RustmoteAccessibilityService` and `RustmoteImeService` guarded strictly by OS-enforced `BIND_ACCESSIBILITY_SERVICE` / `BIND_INPUT_METHOD` permissions).
- **Shared Decoder Surface Abstraction** *(Red-Team Finding #10)*: Encapsulate `HardwareDecoder.kt` + `RemoteViewportSurface` as a single reusable component shared by both Phase 5 Viewer and Phase 7 `ExtendedDisplayActivity` (honoring Phase 0 Branch 1 vs Branch 2 cleanly with zero decoder duplication), resetting cleanly whenever `stream_gen` increments.
- **JNI Bridge (`crates/rustmote-android-bridge`)**:
  - Compiled as `cdylib` (`librustmote_android.so`) via `cargo ndk -t arm64-v8a -t x86_64` (plain `cargo` underneath, no `CARGO_TARGET_DIR`).
  - Bridges `rustmote-core`, `rustmote-transport` (`iroh` 1.x), and `rustmote-media` to Kotlin cleanly via direct `ByteBuffer` zero-copy slices for encoded NAL packets and compact JNI structs for control/input/IME events.
  - Uses Android Keystore (`EncryptedSharedPreferences` / AES-GCM KeyStore cipher) to persist the `iroh::SecretKey` and paired ACL safely.
- **Android Viewer (Controlling Windows)**:
  - **HW H.264 Decode**: `MediaCodec` configured with `KEY_LOW_LATENCY = 1` (API 30+), `KEY_OPERATING_RATE = Short.MAX_VALUE` (or 120), zero-copy output directly to the active display `Surface` (either `NshView`/`nsh-gpu` if Phase 0 Branch 1 passed, or thin Kotlin `SurfaceView` if Branch 2 fallback was selected).
  - **Hardware Cursor Overlay**: transparent overlay view rendering remote cursor bitmap at received `CursorPos` coordinates immediately without waiting for video decode.
  - **Multi-Monitor Switcher**: compact 1-tap monitor switcher pill showing active Windows monitors (including Phase 7 extended display when applicable) and triggering `SelectMonitor` + IDR.
  - **Input Modes**: Direct Touch-to-Mouse, Trackpad mode (1-finger move, tap=left-click, 2-finger tap=right-click, 2-finger scroll, pinch-to-zoom viewport), and floating modifier toolbar (`Ctrl`, `Alt`, `Win`, `Esc`, `Tab`, `Raw Scancode` toggle).
  - **Vietnamese Soft-Keyboard Capture**: dedicated invisible/accessory `EditText` or `InputConnection` wrapper capturing committed UTF-8 strings (`commitText`) and `deleteSurroundingText` from Gboard / Labankey / Samsung Keyboard and forwarding `ImeEvent::Commit` + `DeleteBackward` over the reliable QUIC stream.
- **Android Host (PC Controlling Android — Pure App)**:
  - **Screen Capture (`MediaProjection` + Android 14/15/16 Lifecycle)**:
    - Manifest declares `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_MEDIA_PROJECTION`, `POST_NOTIFICATIONS`, and `<service android:foregroundServiceType="mediaProjection" android:exported="false" />`.
    - Strictly obeys Android 14+ (API 34–36, verified on `SM-G977N` Android 16) single-use token & foreground-launch rules *(Red-Team Finding #7)*: an incoming PC→Android control request while app is backgrounded posts a high-priority notification ("PC wants to view/control this phone — Tap to Accept") opening a foreground consent Activity (avoiding `ForegroundServiceStartNotAllowedException`), prompts `MediaProjectionManager.createScreenCaptureIntent()` on every new host session, calls `startForeground(..., ServiceInfo.FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)` **before** `getMediaProjection()`, and registers `MediaProjection.Callback` **before** `createVirtualDisplay()`.
    - On `Callback.onStop()`, immediately tears down `VirtualDisplay`, stops `MediaCodec`, stops ForegroundService, and notifies remote peer cleanly (`SessionPaused/Ended`).
    - Handles screen rotation (`onCapturedContentResize` / `Configuration` change) by recreating/reconfiguring the `VirtualDisplay` + `MediaCodec` surface cleanly with even dimensions and emitting an IDR frame.
  - **Zero-Copy HW H.264 Encoding**:
    - `VirtualDisplay` renders directly into `MediaCodec.createInputSurface()` (0 CPU copies).
    - Configured with `MIME_TYPE_VIDEO_AVC`, `KEY_MAX_B_FRAMES = 0`, `KEY_LATENCY = 0`, `KEY_LOW_LATENCY = 1` (where supported), `KEY_I_FRAME_INTERVAL = 2`, `KEY_REPEAT_PREVIOUS_FRAME_AFTER = 100_000` (100 ms), dynamic bitrate via `PARAMETER_KEY_VIDEO_BITRATE`, and instant IDR on `PliRequest` via `PARAMETER_KEY_REQUEST_SYNC_FRAME`.
  - **Touch & Navigation (`AccessibilityService`)**:
    - `RustmoteAccessibilityService` (`canPerformGestures="true"`) translates normalized `(u, v)` pointer/touch events to device display pixels and injects via `dispatchGesture(GestureDescription, ...)`: tap, long-press, smooth multi-segment drag/swipe (`willContinue` strokes on API 26+), pinch-zoom, and scroll.
    - Maps global actions (`GLOBAL_ACTION_BACK`, `GLOBAL_ACTION_HOME`, `GLOBAL_ACTION_RECENTS`, `GLOBAL_ACTION_NOTIFICATIONS`, `GLOBAL_ACTION_QUICK_SETTINGS`).
    - **Android 13–16 Restricted Settings Onboarding**: interactive setup wizard guiding sideloaded users through App Info → 3-dot menu → "Allow restricted settings" → Enable AccessibilityService (with live status check).
    - **Sensitive / `FLAG_SECURE` Handling**: gracefully handles black frames from banking/DRM screens (`FLAG_SECURE`) and masked views (`isAccessibilityDataSensitive`) without crashing, showing a non-intrusive status badge to the viewer.
  - **Rustmote Virtual IME (`InputMethodService`)**:
    - Custom `RustmoteImeService` declared with `android:supportsSwitchingToNextInputMethod="true"` and minimal zero-height / slim banner UI ("Rustmote Remote Keyboard Active — Tap to switch back").
    - Receives `ImeEvent::Commit(utf8)`, `DeleteBackward(count)`, and `EditorAction` from Rust core and invokes `currentInputConnection.commitText(text, 1)`, `deleteSurroundingText(count, 0)`, and `performEditorAction(...)`.
    - Because `InputMethodService` cannot be force-activated by non-system apps without ADB, the host onboarding & session start guide the user with a 1-tap `InputMethodManager.showInputMethodPicker()` sheet when Rustmote IME is not yet selected, and automatically calls `switchToLastInputMethod(token)` when the remote session ends so the user's normal keyboard (Gboard/Labankey) returns seamlessly!

## Files to Create / Modify
- Create: `crates/rustmote-android-bridge/Cargo.toml`, `src/lib.rs`, `src/jni_session.rs`, `src/keystore.rs`
- Create: `android/app/src/main/AndroidManifest.xml`
- Create: `android/app/src/main/res/xml/accessibility_service_config.xml`
- Create: `android/app/src/main/res/xml/rustmote_ime_method.xml`
- Create: `android/app/src/main/java/dev/rustmote/bridge/RustmoteNative.kt`
- Create: `android/app/src/main/java/dev/rustmote/media/HardwareDecoder.kt`
- Create: `android/app/src/main/java/dev/rustmote/host/ScreenCaptureService.kt` (`MediaProjection` FGS + `MediaCodec` encoder)
- Create: `android/app/src/main/java/dev/rustmote/host/RustmoteAccessibilityService.kt` (`dispatchGesture` + global actions)
- Create: `android/app/src/main/java/dev/rustmote/host/RustmoteImeService.kt` (`InputMethodService` Vietnamese UTF-8 commit)
- Create: `android/app/src/main/java/dev/rustmote/ui/` (Viewer screen, Host permissions/pairing wizard, QR scanner via CameraX/MLKit or ZXing pure-Kotlin, monitor switcher, cursor overlay — embedding `NshView` or thin Kotlin + `SurfaceView` per Phase 0 decision)
- Modify: `Cargo.toml` (add `crates/rustmote-android-bridge`)

## Implementation Steps
1. **Build `rustmote-android-bridge` (`cdylib` + JNI)**:
   - Expose async Tokio runtime handle + `RustmoteNative` JNI entrypoints (init with Android Keystore secret bytes, start pairing, accept/connect session, feed encoded Annex-B bytes from `MediaCodec`, receive decoded Annex-B bytes for `HardwareDecoder`, send/receive `InputEvent`/`ImeEvent`/`CursorPos`/`DisplayTopology`).
   - Verify `cargo ndk -t arm64-v8a build -p rustmote-android-bridge` produces `android/app/src/main/jniLibs/arm64-v8a/librustmote_android.so`.
2. **Implement Android Viewer (`HardwareDecoder.kt` + Viewer UI)**:
   - Wire low-latency `MediaCodec` H.264 decoder to `Surface`, handle SPS/PPS `BUFFER_FLAG_CODEC_CONFIG`, decode-drop recovery via `PliRequest`, hardware cursor overlay, monitor switcher, touch/trackpad gestures, and local Vietnamese IME capture.
   - Verify live streaming from Phase 3/4 Windows Host → `SM-G977N` on LAN.
3. **Implement Android Host Capture (`ScreenCaptureService.kt`)**:
   - Implement Android 14–16 compliant `MediaProjection` ForegroundService + `registerCallback` + `VirtualDisplay` → `MediaCodec` `createInputSurface()` encoder + rotation reconfiguration + `PARAMETER_KEY_REQUEST_SYNC_FRAME` + dynamic bitrate.
4. **Implement Touch & Vietnamese Virtual IME (`RustmoteAccessibilityService.kt` + `RustmoteImeService.kt`)**:
   - Implement gesture dispatcher (`tap`, `longPress`, `drag` using continuous `StrokeDescription` with `willContinue`, `scroll`, `back`/`home`/`recents`).
   - Implement `RustmoteImeService` (`commitText`, `deleteSurroundingText`, `performEditorAction`, automatic `switchToLastInputMethod` on session teardown) + guided Restricted Settings & IME picker onboarding UI.
5. **On-Device Bidirectional Test (`SM-G977N`, Android 16 / API 36)**:
   - Test Android Viewer → Windows 11 (monitor switch, mixed-DPI cursor, Vietnamese `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` with EVKey active).
   - Test PC → `SM-G977N` (MediaProjection start/revoke/restart, drag/scroll/back/home gestures, and typing `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` via `RustmoteImeService` into **Zalo**, **Chrome**, and **Samsung Notes / Editor**).

## Todo
- [x] Implement `rustmote-android-bridge` JNI crate + Keystore-backed `SecretStore` + `cargo-ndk` build
- [x] Implement `HardwareDecoder.kt` + Android Viewer UI (cursor overlay, monitor switcher, touch/trackpad, Vietnamese IME forwarder)
- [x] Implement `ScreenCaptureService.kt` (Android 14–16 `MediaProjection` FGS + `MediaCodec` `createInputSurface()` encoder)
- [x] Implement `RustmoteAccessibilityService.kt` (`dispatchGesture` + global actions + Restricted Settings onboarding)
- [x] Implement `RustmoteImeService.kt` (`InputMethodService` UTF-8 `commitText` + auto-restore previous IME on disconnect)
- [ ] Verify bidirectional control and Vietnamese typing on `SM-G977N` (Android 16) across Zalo, Chrome, and editors — deferred to the Phase 6/8 live matrix (PC viewer UI lands in Phase 6; Phase 5 on-device checks covered Keystore, host start, QR/PIN pairing window, MediaCodec loopback and service registration)

## Verification
- `cargo ndk -t arm64-v8a build -p rustmote-android-bridge` succeeds cleanly (plain `cargo`).
- `.\gradlew.bat :app:assembleDebug` builds APK cleanly and installs via `adb -s R3CM60952ED install -r`.
- Manual + instrumented checks on `SM-G977N` (Android 16 / API 36):
  - `MediaProjection` start → stop via system status-bar chip → clean teardown → restart without crash or `SecurityException`.
  - Vietnamese `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` commits cleanly in Zalo, Chrome address/search bar, and text editors without ADB.

## Success Criteria
- Android Viewer renders Windows 1080p60 stream smoothly (`decode_ms` p95 < 10 ms on `SM-G977N`) with decoupled cursor overlay and 1-tap monitor switch.
- Android Host streams 1080p60 cleanly on Android 16 (API 36), handles projection revocation gracefully, dispatches smooth touch drags/taps via `AccessibilityService`, and types Vietnamese cleanly via `RustmoteImeService` with zero ADB/root.
- Ending a PC→Android session automatically restores the user's previous Android keyboard (`switchToLastInputMethod`).

## Risk Assessment
- **High — Android 14/15/16 `MediaProjection` single-use token & OEM background kill (Samsung One UI)**: Samsung battery optimization can throttle foreground services or kill background Accessibility/IME processes. *Mitigation*: Run capture strictly inside a visible `mediaProjection` ForegroundService with persistent notification, request battery optimization exemption (`ACTION_REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`) during onboarding, and always re-request projection intent on new sessions.
- **High — Android 13–16 "Restricted Settings" blocks sideloaded `AccessibilityService`**: Users installing an APK outside Google Play see Accessibility grayed out. *Mitigation*: Built-in step-by-step visual guide in the onboarding screen linking straight to App Info (`ACTION_APPLICATION_DETAILS_SETTINGS`) so users unlock Restricted Settings in 2 taps.
- **Medium — Continuous drag latency via `AccessibilityService.dispatchGesture`**: `dispatchGesture` cannot mutate an in-flight stroke arbitrarily; chaining `willContinue = true` segments (every ~20–30ms) has slight gesture-dispatcher latency on Android 15+. *Mitigation*: Coalesce high-frequency PC mouse-drag deltas into 25ms `StrokeDescription(..., willContinue=true)` segments and test smooth scrolling/dragging on `SM-G977N` (Android 16).
- **Medium — Apps with custom WebViews/Canvas (e.g., Zalo, Chrome) rejecting partial `setComposingText`**: `RustmoteImeService` uses `commitText(utf8, 1)` directly for completed Vietnamese syllables/words (rather than relying on target-app composing spans), which is the most compatible path across Zalo, Chrome, and Compose/View editors.

## Completion Notes (2026-12-29)

**Status**: Completed (Branch 2: native Kotlin `SurfaceView` + `MediaCodec` + Rust JNI `arm64-v8a`; no `nsh` on Android).

### Implemented
- **`crates/rustmote-android-bridge`** (`cdylib` + `rlib`, `librustmote_android.so`):
  - `events.rs` — compact little-endian event records (`[kind u8][len u16][payload]`) and input-batch codec shared with Kotlin, pinned by byte-exact tests on both sides.
  - `sps.rs` — SPS dimension parser (cropping, odd aspects) used to configure the viewer decoder before the first frame.
  - `keystore.rs` — `JniSecretStore` implementing `rustmote_transport::SecretStore` by calling Kotlin `AndroidSecretStore` (`load`/`store`/`delete`).
  - `bridge.rs` — `AppBridge`: Tokio runtime, iroh endpoint (N0 relay + mDNS), `PairingHost` (120 s window with 6-digit PIN + single-use QR), approval → `PairApproval` event / `approve_pairing` oneshot, `SessionServer` ACL gate, host session loop (heartbeat ack, `SelectMonitor`→`CaptureRequest`, `PliRequest`→`Pli`, `BitrateHint`→`Bitrate`, permission-gated `InputBatch`/`ClipboardText`, `VideoPacketizer` with IDR FEC, `HostStreamState` bumping `stream_gen` on resize/rotation), viewer session loop (`Hello`, `FrameReassembler`, `VideoConfig` from SPS dims, `CursorPos`, rate-limited `PliRequest`, direct `ByteBuffer` frame slot), `Shared` control/outgoing plumbing. 12 unit tests.
  - `jni_api.rs` — 25 `Java_dev_rustmote_bridge_RustmoteNative_*` entrypoints with `catch_unwind` + `nativeGetLastError`; direct `ByteBuffer` views for encoder access units and reassembled frames; compact JNI args for control/input/IME.
- **`crates/rustmote-transport/src/acl.rs`** — added `AclStore::with_secret_store` so the paired-peer ACL persists through Android Keystore (encrypted SharedPreferences AES-256-GCM) alongside the Ed25519 device key; new unit test.
- **Android app (`android/app/src/main/java/dev/rustmote/…`, packages `dev.rustmote.{bridge,media,host,ui}`)**:
  - Bridge: `RustmoteNative.kt`, `BridgeProtocol.kt`, `AndroidSecretStore.kt` (AndroidKeyStore AES-256-GCM + SharedPreferences), `RustmoteBridge.kt` (event pump thread, direct-buffer polling, paired-host prefs, JNI error capture), `HidUsage.kt`.
  - Media: `HardwareDecoder.kt` (`KEY_LOW_LATENCY=1`, `KEY_OPERATING_RATE`, `stream_gen` flush + keyframe wait, bounded queue → PLI request, decode-ms stats), `RemoteViewportSurface.kt` (shared SurfaceView abstraction for Phase 7), `DecoderConfig` helpers.
  - Host: `ScreenCaptureService.kt` (`startForeground(FOREGROUND_SERVICE_TYPE_MEDIA_PROJECTION)` before `getMediaProjection`, `MediaProjection.Callback` registered before `createVirtualDisplay`, `VirtualDisplay` → `MediaCodec.createInputSurface()` zero-copy, `KEY_MAX_B_FRAMES=0`/`KEY_LATENCY=0`/`KEY_LOW_LATENCY=1`/`KEY_REPEAT_PREVIOUS_FRAME_AFTER=100ms`/`KEY_I_FRAME_INTERVAL=2`, dynamic `PARAMETER_KEY_VIDEO_BITRATE`, sync frame on PLI, rotation/resize via single `VirtualDisplay.setSurface()+resize()` with 180 ms debounce and `onCapturedContentResize`, `onStop` teardown + session close, FLAG_SECURE visibility notification), `HostConsentActivity.kt` (foreground MediaProjection consent), `HostRequestNotifier.kt` (high-priority background FGS notification), `HostEventBus.kt` (in-process routing, zero exported receivers), `RustmoteAccessibilityService.kt` (`dispatchGesture` tap/drag/scroll with `continueStroke`, right-click/middle-click nav + Alt+Left/H/R/N/Q global actions, Restricted Settings/App-info onboarding helpers), `RustmoteImeService.kt` (`commitText`, UTF-16-aware `deleteSurroundingText`, `performEditorAction`, slim banner, `switchToLastInputMethod` on disconnect; `ImeSetup` picker/settings helpers), `CaptureGeometry.kt`, `GesturePlanner.kt`, `ImeTextOps.kt`.
  - UI: `MainActivity.kt` (pairing home, host panel, viewer screen, diagnostic extras `--ez loopback true` / `--ez selfcheck true` on the launcher activity), `ViewerScreen.kt` + `ViewerViewportSurface` (monitor switcher, cursor overlay, Direct Touch / Trackpad, two-finger scroll / pinch zoom, modifier toolbar Ctrl/Alt/Win/Esc/Tab/Raw, soft-keyboard `InputConnection` → `ImeEvent`), `HostScreen.kt` (start/stop, QR + PIN display, SAS approval dialog, permission statuses + onboarding buttons), `CursorOverlayView.kt`, `ViewerTouchMapper.kt`, `QrUtil.kt` (ZXing core), `QrScannerActivity.kt` (Camera1 preview → ZXing QR decode), `LoopbackCheck.kt`.
  - Manifest: `ScreenCaptureService` exported=false + `foregroundServiceType="mediaProjection"`; `RustmoteAccessibilityService` exported=false + `BIND_ACCESSIBILITY_SERVICE`; `RustmoteImeService` exported=true + `BIND_INPUT_METHOD` + `rustmote_ime_method.xml` (`supportsSwitchingToNextInputMethod`); `HostConsentActivity`/`QrScannerActivity` exported=false; permissions `FOREGROUND_SERVICE`, `FOREGROUND_SERVICE_MEDIA_PROJECTION`, `POST_NOTIFICATIONS`, `CAMERA`, `REQUEST_IGNORE_BATTERY_OPTIMIZATIONS`.
- **Kotlin unit tests** (`android/app/src/test/java/dev/rustmote/…`): `BridgeProtocolTest` (event decode + input byte layout + HID table), `CaptureGeometryTest`, `GesturePlannerTest`, `ImeTextOpsTest`, `ViewerTouchMapperTest`, plus existing `AndroidImeBridgeTest` — 21 tests.

### Verification evidence
- `cargo test --workspace` (plain `cargo`, Windows MSVC): **183 passed, 0 failed, 5 ignored** (bridge 12; transport 2 lib + 17 integration; core 13; media 24; proto 12; ui-nsh 1; win-host 102 + 5 pre-existing ignored live/hw tests).
- `cargo check --workspace --all-targets`: clean exit 0.
- `cargo ndk -t arm64-v8a build -p rustmote-android-bridge` (with `ANDROID_NDK_HOME=D:\Android\Sdk\ndk\28.2.13676358`, plain cargo, no `CARGO_TARGET_DIR`): **succeeded**, `target/aarch64-linux-android/debug/librustmote_android.so`; copied with `-o android/app/src/main/jniLibs` (gitignored, artifact only).
- `./gradlew :app:testDebugUnitTest :app:assembleDebug`: **BUILD SUCCESSFUL** — 21 tests, 0 failures; debug APK **68,182,468 bytes** (unstripped debug `.so`).
- On-device **SM-G977N (Android 16 / API 36, `arm64-v8a`, wireless adb)**:
  - Installed debug APK; normal launch `MainActivity` resumed in ~0.8–1.0 s with no crash; home + host panel verified via `uiautomator dump` and screenshots.
  - Self-check (`--ez selfcheck true`): `INIT OK` (Android Keystore AES-GCM + persisted Ed25519 key; endpoint id stable across launches), `START_HOST OK`, `OPEN_WINDOW OK`, `PAIRING_WINDOW pin=6d qr=221B`, `STATE HOSTING/IDLE`, `SELFCHECK_OK`; Host UI displayed the QR bitmap + 6-digit PIN; Stop Host returned to idle.
  - MediaCodec loopback (`--ez loopback true`): `LOOPBACK_OK enc=OMX.Exynos.AVC.Encoder dec=OMX.Exynos.avc.dec rendered=59/60 elapsed=557.8ms decode_p50=4.17ms p95=7.15ms` (decode p95 < 10 ms criterion met).
  - Service registration: `ime list -s -a` lists `dev.rustmote.android/dev.rustmote.host.RustmoteImeService`; `dumpsys accessibility` lists the app as an installed accessibility provider; `aapt2 dump xmltree` on the APK confirms FGS type `0x20` (mediaProjection) and exported/permission flags for all services/activities.
- On-device issue fixed during verification: Android 14+ blocks `Settings.Secure.ENABLED_INPUT_METHODS` for targetSdk 35 (`SecurityException`); `ImeSetup.isEnabledInSettings` now uses `InputMethodManager.enabledInputMethodList`, and all `Settings.Secure` reads are wrapped defensively.

### Known limitations / deferred live checks
- Not exercised on-device because they require manual user consent taps or the Phase 6 PC desktop viewer UI: MediaProjection consent → VirtualDisplay capture start/revoke/restart (implemented per Android 14–16 contract; service/consent manifest verified), AccessibilityService gesture injection (requires enabling the service), IME selection + live typing `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` into Zalo/Chrome/editors, and full PC ↔ Android bidirectional sessions. Protocol/session/pairing logic is covered by the Phase 2 transport integration tests and the bridge unit tests; the live counterpart is handed to the Phase 6/8 live matrix.
- `dispatchGesture` continuation (`StrokeDescription.continueStroke`) coalesces deltas every 20 ms as planned; smoothness on real PC drags remains to be tuned during Phase 6 live testing.
- `FLAG_SECURE` windows produce black frames by design; the host posts a "protected content may appear black" notification text and never crashes. No wire-level status message exists in the Phase 2 schema for a remote-side badge.

## Code Review Fixes (2026-12-29)

Gemini code review (`phase5-code-review.md`) returned CHANGES REQUESTED with 4 Blockers, 10 Majors and 5 Minors. All were addressed:

### Blockers
- **B1 (video frame UAF):** `Shared::video` now holds only the pending `AssembledFrame`; `nativePollVideoFrame(meta, buffer)` copies the frame directly into the caller-owned reusable direct `ByteBuffer` under the lock and consumes the slot. `nativeReleaseVideoFrame` and the per-frame `Event::VideoFrame` traffic were deleted; newer frames arriving after the copy cannot free the buffer Kotlin already owns. Regression: `copy_pending_frame_is_snapshot_safe_against_newer_frames`.
- **B2 (MediaCodec flags):** `DecoderConfig.mediaCodecFlags(wireFlags)` maps only wire `FLAG_IDR` to `BUFFER_FLAG_KEY_FRAME`; `FLAG_HAS_SPS_PPS` no longer becomes `BUFFER_FLAG_CODEC_CONFIG` on an IDR access unit and `FLAG_END_OF_FRAME` never becomes EOS. `ViewerScreen` translates before `submit`/`queueInputBuffer`. Regression: `DecoderConfigTest.wireFlagsMapOnlyIdrToKeyFrame`.
- **B3 (decoder race/oversize):** `RustmoteBridge.videoConfigConsumer` configures `HardwareDecoder` synchronously on the pump thread before any frame of the epoch is submitted. Access units carry `streamGen`; reconfigure/reset retain the new epoch's queued IDR and drop only stale epochs (`DecoderAdmission.retainEpoch/accepts`); `decodeLoop` waits for a real input buffer, checks `input.remaining()` against the unit size (oversized units request a keyframe instead of throwing) and catches `Exception` to rebuild the codec rather than dying. Regressions: `admissionRejectsStaleEpochAndNonKeyframeWhileResyncing`, `reconfigureRetainsNewEpochIdrAndDropsStaleUnits`, `oversizedAccessUnitIsRejectedBeforeInputBufferPut`.
- **B4 (`JniSecretStore`):** every call runs inside `JNIEnv::with_local_frame(16, …)` (no LocalRef leak on permanently attached Tokio workers); `checked()` clears the pending Java exception on `Error::JavaException` before returning `TransportError::SecretStore`. Regression: host-JVM integration test `tests/keystore_jni.rs` (`-Xcheck:jni`, throwing fixture, 3000 calls under a tiny outer local frame).

### Majors
- **M1:** `SecretVault` (pure, JVM-tested) adds versioned `base64(version || iv || ciphertext)` envelopes, per-entry-name AAD, IV/envelope validation, `.commit()` failure propagation and caller-buffer zeroization; decryption failures throw instead of returning `null` (never silently regenerating the device key/ACL). `AndroidSecretStore` is a thin AndroidKeyStore + SharedPreferences adapter; `acl.rs` zeroizes raw device-key buffers. Regressions: `SecretVaultTest` (5 tests).
- **M2:** `AppBridge::revoke_peer` / `Shared::revoke_peer` / JNI `nativeRevokePeer` revoke from the persisted `AclStore` and close a matching active session; "Forget paired host" revokes off-main-thread before clearing UI prefs. Regressions: `revoke_peer_removes_acl_entry_and_persists_it`, `app_bridge_revoke_peer_and_pending_csd_session_scoping`.
- **M3:** `Shared::clear_outgoing(id) -> bool`; session loops emit `Session(Disconnected)`/state only when their id was still active, so replaced-session teardown no longer kills the new session. `AppBridge` tracks the viewer `JoinHandle` and aborts an in-flight dial on `disconnect()`/reconnect. Regressions: `clear_outgoing_reports_only_the_active_session`, `disconnect_aborts_inflight_viewer_dial`.
- **M4:** `EventQueue::drain_into` pops an oversized head record (when nothing was written) instead of head-of-line deadlock; Kotlin poll buffer raised to `RustmoteBridge.POLL_BUFFER_BYTES = 128 KiB` (> `BridgeProtocol.MAX_EVENT_RECORD_BYTES = 65_538`). Regressions: `event_queue_skips_oversized_head_record_without_head_of_line_deadlock`, `pollBufferCanHoldTheLargestPossibleEventRecord`.
- **M5:** `ScreenCaptureService`: FGS entered before `stopSelf` on invalid extras; `HostConsentActivity` aborts when `pendingCapture` vanished; reconfigure attaches the new surface via `VirtualDisplay.setSurface` before releasing the old encoder surface and tears down on failure; teardown detaches the display before releasing the encoder surface; `contentWidth/Height` stay unscaled source dimensions and `encodedFps` tracks FPS-only changes; `setParameters` runs on the main thread; CSD samples are cached Rust-side (`Shared::pending_csd`, session-scoped) instead of dropping when the frame channel is full, and `encodeLoop` retries them once; encoder fallback order fixed. Regressions: `app_bridge_revoke_peer_and_pending_csd_session_scoping`.
- **M6:** `ImeController` fixes empty `PREEDIT` (`setComposingText("")` then `finishComposingText`), `ENTER` (explicit editor action or `KEYCODE_ENTER` DOWN+UP), `DONE` fallback DOWN+UP; `HostEventBus` gates `InputBatch` with `SessionGate` and drops/restores IME on disconnect on the main thread; `restorePreviousInputMethod` hops to main thread. Regressions: `ImeControllerTest` (7), `HostThreadingTest` (2), `AndroidImeBridgeTest.drainEvents…`.
- **M7:** `GesturePlanner.scrollPath` rejects zero/non-finite deltas; `TouchStateMachine` (pure, JVM-tested) guards stale callbacks with tokens, always lifts cancelled/in-flight or disconnected touches, and queues a replacement touch until the lift finishes; `HostEventBus` calls `accessibility.onSessionDisconnected()`; API < 30 `screenSize()` uses `getRealMetrics`. Regression: `TouchStateMachineTest` (7).
- **M8:** `QrScannerActivity` re-adds the preview callback buffer in `finally` so live scanning continues past the first frame.
- **M9:** `ViewerScreen` `InputConnection` overrides `sendKeyEvent`/`performEditorAction` via `ViewerImeMapper` (Backspace → Delete, Enter → EditorAction) and drains `AndroidImeBridge` per event. Regressions: `ViewerImeMapperTest` (2).
- **M10:** `sps.rs` implements H.264 Table 9-3 `se(v)` and `rem_euclid(256)` in scaling lists. Regressions: `signed_exp_golomb_matches_h264_table_9_3`, `parses_high_profile_sps_with_scaling_lists`.

### Minors / Ponytail
- All remaining JNI exports wrapped in `jni_try!`; ACL persistence moved off Tokio workers via `spawn_blocking` in `finish_pairing` and `PairingHost`; `AndroidImeBridge` drains events (and caps committed text), approvals pruned/cleared on `stop_host`; `@Volatile`/atomics for viewport decoder and viewer stats; raw-scancode uppercase sends Shift; `sendInput` grows its direct buffer; viewer `VideoConfig` flush uses the datagram monitor id.
- Removed dead code: 60 fps `Event::VideoFrame`, `nativeReleaseVideoFrame`, `nativeShutdown`, `nativeSendBitrateHint`, `nativeSendClipboard`/`sendClipboard`, `memory_store`, `STATE_ERROR`, unused `EventQueue` helpers, `HostEventBus` UI listeners, `GesturePlanner` tap/long-press helpers, `RemoteViewportSurface.onDecoderError`, unused `HardwareDecoder` stats, `HostConsentActivity.EXTRA_SOURCE`; `--ez loopback/selfcheck` diagnostics gated behind `BuildConfig.DEBUG`.

### Re-verification evidence
- `cargo test --workspace`: 193 passed, 0 failed, 5 ignored (bridge 21 + JNI 1, transport 19, core 13, media 24, proto 12, ui-nsh 1, win-host 102).
- `cargo check --workspace --all-targets`: clean.
- `cargo ndk -t arm64-v8a build -p rustmote-android-bridge`: succeeded; `librustmote_android.so` (67,189,080 bytes) packaged in debug APK (68,454,100 bytes).
- `./gradlew :app:testDebugUnitTest :app:assembleDebug`: BUILD SUCCESSFUL, 51 JUnit tests, 0 failures.
- On-device SM-G977N (Android 16): cold launch `Status: ok` (790 ms); selfcheck `INIT OK / START_HOST OK / OPEN_WINDOW OK / PAIRING_WINDOW pin=6d qr=221B / SELFCHECK_OK`; MediaCodec loopback `LOOPBACK_OK enc=OMX.Exynos.AVC.Encoder dec=OMX.Exynos.avc.dec rendered=59/60 decode_p50=3.75 ms p95=6.03 ms`; `ime list -s -a` and `dumpsys accessibility` register the services.
