---
phase: 5
title: "Phase 5: Android Pure-App Host & Viewer (No ADB, No Root) + Vietnamese Virtual IME"
status: pending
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
- [ ] Implement `rustmote-android-bridge` JNI crate + Keystore-backed `SecretStore` + `cargo-ndk` build
- [ ] Implement `HardwareDecoder.kt` + Android Viewer UI (cursor overlay, monitor switcher, touch/trackpad, Vietnamese IME forwarder)
- [ ] Implement `ScreenCaptureService.kt` (Android 14–16 `MediaProjection` FGS + `MediaCodec` `createInputSurface()` encoder)
- [ ] Implement `RustmoteAccessibilityService.kt` (`dispatchGesture` + global actions + Restricted Settings onboarding)
- [ ] Implement `RustmoteImeService.kt` (`InputMethodService` UTF-8 `commitText` + auto-restore previous IME on disconnect)
- [ ] Verify bidirectional control and Vietnamese typing on `SM-G977N` (Android 16) across Zalo, Chrome, and editors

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
