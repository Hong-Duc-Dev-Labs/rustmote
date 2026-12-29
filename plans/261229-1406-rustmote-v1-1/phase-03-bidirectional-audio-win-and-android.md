# Phase 3: Bidirectional Audio I/O (Windows WASAPI & Android)

## Context Links

- [plan.md](./plan.md)
- [phase-02-audio-codec-and-jitter-buffer.md](./phase-02-audio-codec-and-jitter-buffer.md)
- [crates/rustmote-win-host/Cargo.toml](../../crates/rustmote-win-host/Cargo.toml)
- [crates/rustmote-ui-nsh/src/app.rs](../../crates/rustmote-ui-nsh/src/app.rs)
- [crates/rustmote-android-bridge/src/jni_api.rs](../../crates/rustmote-android-bridge/src/jni_api.rs)
- [android/app/src/main/java/dev/rustmote/host/ScreenCaptureService.kt](../../android/app/src/main/java/dev/rustmote/host/ScreenCaptureService.kt)
- [android/app/src/main/AndroidManifest.xml](../../android/app/src/main/AndroidManifest.xml)

## Overview

Connect the Phase 2 Opus/jitter pipeline to real OS audio devices on both Windows and Android for full bidirectional audio (Host → Viewer system audio + Viewer ↔ Host microphone), with OS-native echo prevention so simultaneous loopback + mic does not howl.

## Requirements

### Functional
<!-- Updated: Red-Team + Validation Session 1 - Viewer-driven AudioStart (no multi-monitor duplication), dedicated datagram recv task, Android FOREGROUND_SERVICE_MICROPHONE + teardown ordering, lib.rs UI target -->
- **ACL & UX Safety Defaults:**
  - All audio streaming requires live `PERM_AUDIO` via `SessionPermissionGuard::has_permission(PeerPermissions::AUDIO)` on both Windows and Android (checked on `AudioStart`, on live audio send/recv, and notified immediately when `set_permissions` revokes `PERM_AUDIO`).
  - **Microphone defaults to MUTED** at session start on both Windows and Android; user explicitly toggles mic on via toolbar/floating pill button.
  - **Viewer-Driven System Audio Start:** Only the **primary** viewer (never secondary monitor windows `run_monitor_session`) sends `ControlMsg::AudioStart { channel: System, sample_rate_hz: 48_000, channels: 2 }` after seeing `HostCapabilities::AUDIO_SYSTEM` in the host's `Hello`, preventing duplicate WASAPI captures across multi-monitor windows and avoiding sending audio to v1 peers.
  - **Dedicated Datagram Receive Task:** Move `dgrams.recv_datagram()` into its own `tokio::spawn` task per session so inline control-plane awaits (`VirtualDisplayRequest` 1.5 s `wait_for_virtual_monitor` in `app.rs:3097-3103`) never stall inbound audio or video datagrams.
- **Windows Audio (`crates/rustmote-win-host/src/audio/`):**
  - Enable `Win32_Media_Audio` in `crates/rustmote-win-host/Cargo.toml` (`windows = "0.62"`).
  - **System Loopback Capture (Echo-Safe):** Use Windows 10 2004+ / 11 `ActivateAudioInterfaceAsync` with `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` (`PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE` targeting `GetCurrentProcessId()`) so remote microphone audio rendered by `rustmote.exe` is **never** re-captured into the loopback stream! Fall back to standard endpoint `AUDCLNT_STREAMFLAGS_LOOPBACK` only if process-loopback is unsupported (and auto-mute loopback during active remote-mic playback on fallback).
  - **Microphone Capture:** WASAPI shared-mode capture on default communications device (`eCommunications`), resampled to 48 kHz mono `f32`/`i16` if device mix format differs.
  - **Audio Playback (Viewer & Host-side remote mic):** WASAPI shared-mode render (`IAudioRenderClient`) driven by event-driven `AUDCLNT_STREAMFLAGS_EVENTCALLBACK` pulling 20 ms frames from `AudioJitterBuffer` (mixing `System` and `Mic` channels cleanly with soft-clipping).
  - Handle default audio device change (`AUDCLNT_E_DEVICE_INVALIDATED`) by re-opening the stream and bumping `stream_gen`.
- **Android Audio (`android/app/src/main/java/dev/rustmote/media/` & `host/`):**
  - Add `<uses-permission android:name="android.permission.RECORD_AUDIO" />` and `<uses-permission android:name="android.permission.FOREGROUND_SERVICE_MICROPHONE" />` to `AndroidManifest.xml`, and add `microphone` to `ScreenCaptureService`'s `foregroundServiceType` (`mediaProjection|microphone`), attaching `FOREGROUND_SERVICE_TYPE_MICROPHONE` conditionally only when `RECORD_AUDIO` is granted and mic capture is active (so Android Host mic works even when Rustmote is in the background while PC controls another app).
  - **System Audio Capture (Android Host, API 29+):** Check `RECORD_AUDIO` permission before initializing `AudioPlaybackCaptureConfiguration` inside `ScreenCaptureService.kt` (degrading cleanly to video-only if denied, and guarding `Build.VERSION.SDK_INT >= 29`). In `ScreenCaptureService.teardownInternal`, **stop and join the audio capture thread before `projection.stop()`** to prevent `AudioRecord` deadlock/exception.
  - **Microphone Capture (Android Viewer/Host):** `AudioRecord` with `MediaRecorder.AudioSource.VOICE_COMMUNICATION` (48 kHz mono) + attach `android.media.audiofx.AcousticEchoCanceler` and `NoiseSuppressor` when `isAvailable()`.
  - **Audio Playback:** `AudioTrack` in `PERFORMANCE_MODE_LOW_LATENCY`, `USAGE_MEDIA` (or `USAGE_VOICE_COMMUNICATION` when mic is active so Android hardware AEC engages automatically), 48 kHz stereo.
  - **JNI Bridge:** Add narrow byte-array/direct-buffer JNI hooks in `rustmote-android-bridge` (`pushAudioPcm` / `onAudioPcm` or `pushAudioOpus` / `onAudioOpus` depending on Phase 2 spike outcome) keeping audio off the UI thread.
- **UI Controls:**
  - Windows `nsh` viewport toolbar (`crates/rustmote-ui-nsh/src/lib.rs` + state in `app.rs` — note `hud.rs` is headless telemetry only): speaker mute toggle + mic toggle button with active indicator.
  - Android `ViewerScreen.kt` & `ExtendedDisplayActivity.kt` floating pill: speaker mute toggle + mic toggle button.

### Non-Functional
- Dedicated high-priority audio threads (Windows `AvSetMmThreadCharacteristicsW("Pro Audio")` or normal-high thread; Android `Process.THREAD_PRIORITY_AUDIO`).
- Clean teardown on session disconnect / `Activity.onDestroy` with zero leaked COM/WASAPI or `AudioRecord`/`AudioTrack` handles.

## Related Code Files

- Modify: `crates/rustmote-win-host/Cargo.toml`, `crates/rustmote-win-host/src/lib.rs`
- Create: `crates/rustmote-win-host/src/audio/mod.rs` (resampler helper + channel manager)
- Create: `crates/rustmote-win-host/src/audio/wasapi_capture.rs` (PID-excluded process loopback + mic capture)
- Create: `crates/rustmote-win-host/src/audio/wasapi_render.rs` (event-driven WASAPI playback)
- Modify: `crates/rustmote-ui-nsh/src/app.rs`, `crates/rustmote-ui-nsh/src/lib.rs` (session audio wiring + mute/mic buttons)
- Modify: `crates/rustmote-android-bridge/src/bridge.rs`, `crates/rustmote-android-bridge/src/jni_api.rs` (audio datagram send/recv + JNI callbacks)
- Modify: `android/app/src/main/AndroidManifest.xml` (`RECORD_AUDIO` permission)
- Modify: `android/app/src/main/java/dev/rustmote/host/ScreenCaptureService.kt` (`AudioPlaybackCaptureConfiguration` hook)
- Create: `android/app/src/main/java/dev/rustmote/media/AudioEngine.kt` (`AudioTrack` + `AudioRecord` + `AcousticEchoCanceler`)
- Modify: `android/app/src/main/java/dev/rustmote/ui/ViewerScreen.kt`, `android/app/src/main/java/dev/rustmote/ui/ExtendedDisplayActivity.kt` (audio controls)

## Implementation Steps

1. Add `Win32_Media_Audio` to `rustmote-win-host/Cargo.toml` and verify `AUDIOCLIENT_PROCESS_LOOPBACK_PARAMS` + `ActivateAudioInterfaceAsync` bindings compile cleanly.
2. Implement `wasapi_capture.rs` (process-excluded loopback + mic capture + linear/sinc 44.1→48 kHz resampler for non-48 kHz devices) and `wasapi_render.rs` (event-driven render + mixer + device-invalidated recovery).
3. Wire Windows audio session lifecycle in `rustmote-ui-nsh/src/app.rs` and add speaker/mic controls to `crates/rustmote-ui-nsh/src/lib.rs` (respecting live `PERM_AUDIO` and defaulting mic to muted).
4. Implement Android `AudioEngine.kt` (`AudioTrack` low-latency playback, `AudioRecord` with `VOICE_COMMUNICATION` + `AcousticEchoCanceler`, and `AudioPlaybackCapture` hook in `ScreenCaptureService.kt`) plus JNI bindings in `rustmote-android-bridge`.
5. Add speaker/mic toggles to Android `ViewerScreen.kt` and `ExtendedDisplayActivity.kt` with runtime `RECORD_AUDIO` permission prompt when mic is toggled on.
6. Write unit tests for sample-rate resampling, mixer soft-clipping, permission gating, and Android JVM state machine tests for mute/unmute/device-switch.

## Success Criteria

- Windows Host → Android Viewer plays YouTube/system audio smoothly at 48 kHz stereo with no crackling and no video latency spike.
- Enabling Mic on Android Viewer while Windows Host plays system audio produces **zero acoustic loopback/howling** (verified via PID-excluded WASAPI loopback).
- Unplugging/switching default Windows headset recovers audio automatically within 1 s without dropping the session.
- Revoking `PERM_AUDIO` silences and stops audio capture/playback immediately.

## Risk Assessment

- **44.1 kHz Windows audio devices:** Many consumer headsets run at 44.1 kHz shared mix format while Opus expects 48 kHz. **Mitigation:** Include a lightweight resampler (`rubato` or fixed-ratio linear/cubic resampler) in `audio/mod.rs` and test 44.1→48 kHz conversion.
- **Android 14+ FGS type enforcement:** Capturing microphone inside a foreground service requires `foregroundServiceType="mediaProjection|microphone"` only if mic runs in FGS; viewer-side mic runs in active foreground `Activity`, and host-side `AudioPlaybackCapture` is already permitted under `mediaProjection`. **Mitigation:** Keep mic capture scoped to active session/foreground and declare `microphone` FGS type only if needed for background Android host mic.
