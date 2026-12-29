# Feature & Architecture Comparison: RustDesk v1.5.5 vs Rustmote v1

**Verdict: Keep Rustmote v1's core architecture.** Rustmote v1 already beats RustDesk on binary/codebase simplicity (~4.7× smaller), end-to-end zero-copy video latency architecture (especially on Android decode and QUIC datagram non-HoL framing), bidirectional Vietnamese IME engineering, cryptographic pairing/OS-keystore security defaults, and crash-safe mobile Extended Display ergonomics. RustDesk v1.5.5 is substantially ahead on mature production breadth: bidirectional audio, file transfer, Windows Service / UAC / lock-screen / privacy mode, 5-OS coverage, unattended access + self-hosted rendezvous infrastructure, and codec/QoS maturity (VP8/VP9/AV1/H.265/I444, HDR, `VideoQoS`, `StaticRefresh`).

> **License & Clean-Room Notice (AGPL-3.0):** `rustdesk/rustdesk` is licensed under the **GNU Affero General Public License v3.0 (AGPL-3.0)** (`LICENCE:1-661`), whereas Rustmote is **MIT** (`Cargo.toml:16`). This report is strictly an architectural and technical gap analysis from read-only static inspection. **Zero code, algorithms, wire formats, or assets were copied or ported** from RustDesk; all v1.1/v2 recommendations are clean-room designs.

---

## 1. Source Manifest & Codebase Scale

### Source: `rustdesk/rustdesk`
- **Repository:** `https://github.com/rustdesk/rustdesk` (shallow clone `--depth 1`, inspected read-only and deleted after analysis)
- **Version / Commit:** `1.5.5` (`Cargo.toml:3`), commit `c3ba6f9b8e82266c839e86d104966ec568eb5f5f` (2026-12-28)
- **Submodule inspected:** `libs/hbb_common` at commit `78120dc3807bb380eac24f28ead5f836768a7e95`
- **License:** AGPL-3.0 (`LICENCE:1-661`; `libs/scrap` sub-crate carries MIT origin header in `libs/scrap/Cargo.toml:8`, root binary/workspace is AGPL-3.0)
- **Safety boundary:** No upstream build scripts, binaries, or tests were executed.

### Local Project: `Rustmote v1`
- **Workspace:** `D:\Dev\rustmote` (branch `main`, HEAD `8a49c59`, clean working tree)
- **Version / License:** `0.1.0`, Rust edition `2024`, MIT (`Cargo.toml:14-16`)
- **Verified baseline:** 292 passing Rust workspace tests, 63 passing Android JUnit tests, release Windows zip (`17.63 MB`, `rustmote.exe` `45.95 MB`) + Android arm64-v8a APK (`27.43 MB`), internal loopback composite latency p50 **8.34 ms** / p95 **13.20 ms** (`docs/v1-verification-report.md:17-63`, `docs/bench-latency-v1.json:112-120`).

### Measured Footprint (Physical Lines, ReadAllLines)

| Codebase / Tree | Files | Lines | Notes |
|---|---:|---:|---|
| **RustDesk** — Rust `src/` + `libs/` (excl. `src/lang/`) | 305 | 156,746 | 360 files / 202,508 lines incl. 55 i18n files |
| **RustDesk** — Flutter Dart (`flutter/`) | 208 | 92,010 | Desktop + Mobile UI |
| **RustDesk** — Android Kotlin/Java (`flutter/android/`) | 18 | 5,054 | `MainService`, `InputService`, SAF, audio |
| **RustDesk** — C/C++ native libs (`libs/`) | 8 | 5,919 | `IddController.c`, virtual display, helpers |
| **RustDesk Total (excl. i18n)** | **539** | **259,729** | Multi-platform (Win/Linux/macOS/Android/iOS) |
| **Rustmote v1** — Rust `crates/` + `tools/` | 69 | 46,146 | 59 files / 38,822 lines excl. integration tests |
| **Rustmote v1** — Android Kotlin (`android/`) | 45 | 9,292 | 33 files / 7,924 lines excl. JVM unit tests |
| **Rustmote v1 Total** | **114** | **55,438** | Windows + Android bidirectional + Extended Display |

---

## 2. Executive Head-to-Head Matrix

| Dimension | RustDesk v1.5.5 (AGPL-3.0) | Rustmote v1 (MIT) | Edge |
|---|---|---|---|
| **1. Architecture & UI Stack** | Rust core (`cdylib`/`staticlib`) + Flutter (`flutter_rust_bridge = 1.80`, Dart multi-window) + legacy Sciter `.tis`/HTML | Pure Rust workspace + `longbridge/nsh` 0.10 native Windows (`nsh-gpu` D3D12) + native Kotlin Android `SurfaceView` + thin JNI | **Rustmote** (footprint/simplicity); **RustDesk** (5-OS reach) |
| **2. Video Pipeline & Zero-Copy** | DXGI/GDI/Mag/PipeWire/DRM/Quartz; VP8/VP9/AV1/H.264/H.265/I444; `hwcodec` RAM+VRAM; Win GPU texture plugin; **Android decode copies YUV→CPU→RGBA** | DXGI/WGC + D3D11 GPU NV12 + MF HW H.264 MFT (0 B-frames); **zero-copy D3D11→D3D12 `OpenSharedHandle` + `nsh-gpu`**; **zero-copy Android `MediaCodec`→`SurfaceView`**; H.264 4:2:0 only | **Rustmote** (latency/zero-copy); **RustDesk** (codecs/HDR/QoS) |
| **3. Networking & NAT Traversal** | `hbbs`/`hbbr` rendezvous+relay; races WebRTC (custom no-CC SCTP DataChannel) vs TCP/KCP (`nc=1`) vs relay; SOCKS5/WS; single framed stream | `iroh` 1.7 QUIC (mDNS + n0/custom relay, zero-server P2P); **separate reliable control stream + unreliable video/cursor datagrams**; MTU-clamped IDR GF(256) RS/XOR FEC + `stream_gen` | **Rustmote** (zero-HoL, zero-server); **RustDesk** (corporate TCP/WS/proxy fallback) |
| **4. Input & Vietnamese IME** | 4 modes (`Legacy`/`Map`/`Translate`/`Auto`); global `rdev` hook + `Enigo` VK/Unicode mix; Android `AccessibilityService` text hacks (no `InputMethodService`) | Windows `SetWindowSubclass` preserving local EVKey/IMM32 + pure `KEYEVENTF_UNICODE` (`wVk=0`, tagged) + USB HID scancodes + real Android `RustmoteImeService` (`InputMethodService`) | **Rustmote** (decisive win for Vietnamese IME) |
| **5. Multi-Monitor & Virtual Display** | Multi-display sync + multi-window Flutter; `Amyuni` (default) & `RustDeskIddDriver` IDD (requires Windows Service; no driver watchdog) | Lazy per-monitor capture (37.5 ms teardown) + 1-window-per-monitor `nsh` + mixed-DPI half-pixel math + optional SudoVDA (**3 s kernel watchdog**, no Service) + 20:9 Android Extended Display UX | **Rustmote** (mobile Extended Display + crash safety); **RustDesk** (headless/privacy mode) |
| **6. Security & Pairing** | 9-digit ID + temp/permanent password + click-approve + TOTP 2FA; `sodiumoxide` Curve25519 + XSalsa20-Poly1305 (v1 split keys) / WebRTC DTLS FP binding; config-file secret storage | Cryptographic Ed25519 `EndpointId` + QUIC TLS 1.3; pre-stream ACL gate; QR 128-bit nonce + **SPAKE2** 6-digit PIN + 4-digit **SAS** + anti-Sybil lockout + live revocation + **DPAPI / Android Keystore** | **Rustmote** (zero-trust pairing & vaults); **RustDesk** (unattended/2FA/enterprise) |
| **7. Ecosystem Features** | Audio (Opus), file transfer, clipboard files, Windows Service/UAC/SAS, privacy mode, remote terminal, TCP tunnel, remote print, 5 OSes | Text clipboard (256 KB), bidirectional Win↔Android control, Extended Display; audio wire kind reserved (`5`); no file transfer, no Windows Service/UAC | **RustDesk** (major maturity lead) |

---

## 3. Deep-Dive Technical Comparison (Exact Code Citations)

### 3.1 Architecture & UI Stack

**RustDesk (`Cargo.toml:1-145`, `src/flutter.rs:1-190`, `src/flutter_ffi.rs:1-200`, `src/ui/remote.rs:1-50`):**
- Ships a monolithic Rust crate (`librustdesk` built as `cdylib`/`staticlib`/`rlib`, `Cargo.toml:11-13`) bridged into a 92K-LOC Flutter frontend via `flutter_rust_bridge = "=1.80"` (`Cargo.toml:78`, `flutter/pubspec.yaml:48`).
- Still carries legacy Sciter UI code (`sciter-rs` in `Cargo.toml:98`, `src/ui/remote.rs:1-50` + `.tis`/`.html`/`.css` assets), creating dual-UI maintenance overhead (`#[cfg(feature = "flutter")]` guards throughout `src/keyboard.rs`, `src/flutter.rs`, `src/server/connection.rs`).
- Desktop multi-window relies on `desktop_multi_window` (`flutter/pubspec.yaml:55-57`), where each session window runs its own Dart isolate requiring cross-isolate keyboard-grab serialization (`src/keyboard.rs:84-108`).
- Video frames cross FFI into Flutter via dynamically loaded native plugins: `texture_rgba_renderer_plugin.dll` (CPU RGBA) or `flutter_gpu_texture_renderer_plugin.dll` (Windows GPU texture, `src/flutter.rs:60-76, 532-552`).

**Rustmote v1 (`Cargo.toml:1-17`, `crates/rustmote-ui-nsh/Cargo.toml:1-47`, `crates/rustmote-ui-nsh/src/app.rs:409, 1584-1625`, `android/app/src/main/java/dev/rustmote/media/HardwareDecoder.kt:99-130`):**
- Cleanly factored 7-crate Rust workspace (`rustmote-core`, `rustmote-proto`, `rustmote-media`, `rustmote-transport`, `rustmote-ui-nsh`, `rustmote-win-host`, `rustmote-android-bridge`) plus `tools/bench-latency` (`Cargo.toml:3-12`).
- Windows UI uses `longbridge/nsh` (`nsh-core`/`nsh-base`/`nsh-gpu`/`nsh-platform-windows` 0.10.0, `crates/rustmote-ui-nsh/Cargo.toml:17-24`), compiling to a single native `rustmote.exe` with direct D3D12/wgpu access and Win32 `HWND` subclassing — zero Flutter engine DLLs, zero Dart VM, zero cross-isolate FFI glue.
- Android UI is pure native Kotlin (`Activity` + `SurfaceView` + `CursorOverlayView`, `android/app/src/main/java/dev/rustmote/ui/ExtendedDisplayActivity.kt:40-65`) calling into `librustmote_android_bridge.so` over a narrow JNI boundary (`crates/rustmote-android-bridge/src/jni_api.rs`).

**Trade-off:** Rustmote's stack is dramatically leaner and eliminates FFI/pixel-copy impedance mismatches on Windows and Android, at the cost of writing native UI per future OS (Linux/macOS/iOS) rather than sharing one Flutter tree.

---

### 3.2 Video Capture, Hardware Encode/Decode & Zero-Copy Pipeline

**RustDesk (`libs/scrap/src/dxgi/mod.rs:51-165`, `libs/scrap/src/common/codec.rs:50-165`, `libs/scrap/src/common/vram.rs:50-170`, `libs/scrap/src/common/hwcodec.rs:61-130`, `libs/scrap/src/common/mediacodec.rs:40-145`, `src/server/video_service/static_refresh.rs:34-120`, `src/server/video_qos.rs:1-120`):**
- **Capture:** DXGI Desktop Duplication with automatic GDI fallback (`libs/scrap/src/dxgi/mod.rs:106-125`, `src/server/video_service.rs:68-115`), Magnification API (`libs/scrap/src/dxgi/mag.rs`), HDR→SDR tone mapping (`libs/scrap/src/dxgi/hdr.rs`), plus Wayland/PipeWire, runtime-`dlopen` `libdrmtap` (`libs/scrap/Cargo.toml:14-21`), X11, macOS Quartz, and Android `MediaProjection` (`MainService.kt:52, 709-737`, VP9 or raw ImageReader).
- **Codecs:** Full multi-codec negotiation (`libs/scrap/src/common/codec.rs:50-195`): VP8, VP9 (`libvpx`), AV1 (`libaom`), H.264 & H.265 via `hwcodec` (both FFmpeg RAM `HwRamEncoder` in `hwcodec.rs:61-130` and GPU-texture `VRamEncoder` for NVENC/QSV/AMF in `vram.rs:50-170`), plus I444 chroma support.
- **Windows Decode/Render:** Supports GPU VRAM decode (`VRamDecoder`) handed directly to `flutter_gpu_texture_renderer_plugin.dll` (`src/flutter.rs:75, 533-552`) when `--features vram` is active and GPU matches; otherwise decodes to CPU and pushes RGBA via `texture_rgba_renderer_plugin.dll`.
- **Android Decode Bottleneck:** `libs/scrap/src/common/mediacodec.rs:51-145` configures Android NDK `MediaCodec` with **no `Surface`** (`codec.configure(&media_format, None, direction)` at line 141, `color-format = 19` YUV420Planar), reads decoded YUV buffers back to CPU, runs `I420ToARGB`/`I420ToABGR` (lines 90-120), and passes an RGBA `Vec<u8>` up to Flutter — incurring two full-frame memory copies and CPU color conversion per frame.
- **Quality & Adaptation:** Mature `VideoQoS` (`src/server/video_qos.rs:1-120`) separating RTT baseline from queueing delay via `TestDelay`, reducing bitrate before FPS, plus `StaticRefresh` (`src/server/video_service/static_refresh.rs:34-120`) which re-encodes static frames up to backend-tuned limits so text sharpens after motion stops.

**Rustmote v1 (`crates/rustmote-win-host/src/capture/dxgi.rs:28-115`, `wgc.rs:1-60`, `gpu.rs:317, 561`, `encode/mf_h264.rs:1-150`, `pipeline.rs:1-140`, `crates/rustmote-media/src/win_decode.rs:1-135`, `crates/rustmote-ui-nsh/src/viewport.rs:1081-1140`, `android/.../HardwareDecoder.kt:49-125`, `ScreenCaptureService.kt:34-43`):**
- **Windows Host Capture + Encode:** Exact-adapter DXGI Desktop Duplication (`dxgi.rs:88-115`) with WGC fallback (`wgc.rs:1-60`) → D3D11 GPU `Nv12Converter` (and optional `CrossAdapterBridge` for Optimus, `gpu.rs:317, 561`) → Media Foundation async hardware H.264 MFT (`mf_h264.rs:1-150`) bound via `IMFDXGIDeviceManager` with `CODECAPI_AVLowLatencyMode`, `BPictureCount = 0`, `LowDelayVBR`/`CBR`, and clean quiesce teardown (`docs/v1-verification-report.md:97-109`); OpenH264 CPU fallback (`encode/sw_fallback.rs:138`).
- **Windows Viewer Zero-Copy Decode + Present:** Media Foundation DXVA hardware H.264 MFT (`win_decode.rs:1-135`) converts NV12→BGRA on GPU via `ID3D11VideoProcessor` into a `D3D11_RESOURCE_MISC_SHARED_NTHANDLE` texture with a shared cross-API fence (`WinFrameSync`, `win_decode.rs:115-135`), imported straight into `nsh-gpu`'s D3D12 `wgpu::Device` via `ID3D12Device::OpenSharedHandle` + `create_texture_from_hal` (`viewport.rs:1081-1140`). Measured on RTX 2050 + Intel UHD 1080p60: capture p50 **0.57 ms**, encode p50 **3.68 ms**, HW decode p50 **3.38 ms**, GPU present p50 **0.52 ms** → composite internal p50 **8.34 ms** / p95 **13.20 ms** (`docs/bench-latency-v1.json:38-115`).
- **Android Bidirectional Zero-Copy:** Android viewer decodes H.264 straight into a `SurfaceView` via `MediaCodec.configure(format, surface, null, 0)` with `KEY_LOW_LATENCY = 1` and `KEY_OPERATING_RATE = Short.MAX_VALUE` (`HardwareDecoder.kt:49-78`) — zero CPU readback. Android host captures via Android 14–16 compliant `MediaProjection` FGS rendering `VirtualDisplay` directly into `MediaCodec.createInputSurface()` (`ScreenCaptureService.kt:34-43`).
- **Cursor Plane Separation:** Both Windows DXGI (`dxgi.rs:41-85`) and viewer (`viewport.rs:10-15, 130-160`) carry cursor position/shape on dedicated unreliable datagrams (`CursorPos`/`CursorShape`), keeping pointer feedback decoupled from video frame latency.

**Honest Gap in Rustmote:** H.264 4:2:0 only (no H.265/HEVC, AV1, VP9, or 4:4:4 text mode), no HDR→SDR tone-mapping, no progressive static-frame crispness ramp (only fixed 1 s `idle_refresh_interval_ms` IDR in `pipeline.rs:114`), and a simpler AIMD `BitrateController` (`crates/rustmote-media/src/bitrate.rs:1-80`).

---

### 3.3 Networking, NAT Traversal & Loss Recovery

**RustDesk (`src/rendezvous_mediator.rs:1-180`, `src/client.rs:217-315`, `src/kcp_stream.rs:1-60`, `libs/hbb_common/src/webrtc.rs:1-190`, `libs/hbb_common/src/config.rs:116-122`, `Cargo.toml:236-277`):**
- **Infrastructure:** Relies on `hbbs` (rendezvous, UDP/TCP 21116, WS 21118) and `hbbr` (relay, TCP 21117, WS 21119; `libs/hbb_common/src/config.rs:116-122`), either public (`rs-ny.rustdesk.com`) or self-hosted.
- **Transport Race (`src/client.rs:217-315`):** `race_transports_prefer_webrtc` concurrently attempts WebRTC (ICE/STUN/TURN + DTLS + SCTP DataChannel, `libs/hbb_common/src/webrtc.rs:1-190`), UDP/KCP hole punch (`src/kcp_stream.rs:1-60`), TCP hole punch, and relay — holding any early relay win for `window_ms` so direct P2P wins whenever reachable.
- **Custom Fork Burden:** RustDesk maintains heavily patched forks of `webrtc`/`webrtc-sctp`/`webrtc-util` (`Cargo.toml:236-277`) and `kcp-sys` (`Cargo.toml:87`) — notably disabling SCTP and KCP congestion windows by default (`nc=1` turbo profile, `src/kcp_stream.rs:29-39`) to avoid AIMD collapse over lossy WANs, and fragmenting >60 KB protobuf messages over SCTP (`webrtc.rs:133-145`).
- **Stream Multiplexing:** All session messages (video frames, audio, input, clipboard, file chunks) ride the same logical framed stream (`Stream::Tcp` / `Stream::WebRTC`), meaning packet loss on video frames can cause head-of-line delay for interactive input on that transport.
- **Enterprise Reachability:** Supports SOCKS5 proxy (`libs/hbb_common/src/tcp.rs:155-163`), WebSocket fallback (`use_ws`), direct IP LAN access, and Wake-on-LAN (`wol-rs`).

**Rustmote v1 (`crates/rustmote-transport/src/endpoint.rs:1-161`, `session.rs:36-155`, `crates/rustmote-proto/src/datagram.rs:6-115`, `crates/rustmote-media/src/packetizer.rs:15-135`, `fec.rs:1-75`, `reassembler.rs:1-90`):**
- **Zero-Server P2P:** Built on `iroh` 1.7 QUIC (`endpoint.rs:76-120`) with automatic mDNS LAN discovery (`iroh_mdns_address_lookup`), direct UDP hole-punching, and seamless fallback to n0 relays — with `RelayConfig::Disabled` (pure offline LAN) and `RelayConfig::Custom(Vec<String>)` (self-hosted `iroh-relay`) already supported in config (`endpoint.rs:32-41`).
- **True Control / Media Plane Separation:** One reliable bidirectional QUIC stream (`SessionControlTx`/`SessionControlRx`, `session.rs:54-110`) carries control, input, IME, and clipboard; **unreliable QUIC datagrams** (`SessionDatagrams`, `512 KB` send / `1 MB` receive buffers, `endpoint.rs:15-28`) carry `VideoChunk`, `VideoFec`, `CursorPos`, and `CursorShape` with a fixed 20-byte header (`datagram.rs:6-115`). Lost video chunks never head-of-line block input, cursor movement, or newer frames.
- **Loss Recovery & Epoch Hygiene:** MTU-clamped packetizer (`HARD_MAX_DATAGRAM_SIZE = 1150`, `packetizer.rs:15-65`) injects in-band SPS/PPS on IDRs and emits adaptive **GF(256) Reed-Solomon / XOR parity shards** on IDR keyframes (10% baseline → 15% at 1–3% loss → 20% at ≥3% loss, `fec.rs:20-62`). Reassembler (`reassembler.rs:1-90`) enforces bounded frame age (`80 ms` LAN / `150 ms` WAN), rate-limited PLI (`250 ms`), and monotonic `stream_gen` epochs so stale packets after resize/rotation/monitor switch are dropped instantly. Verified in automated test: 600-frame stream over real QUIC datagrams at 5% loss recovers 60/60 IDRs with control stream unaffected (`docs/v1-verification-report.md:133`).

**Honest Gap in Rustmote:** No explicit SOCKS5/HTTP proxy configuration UI, no Wake-on-LAN, and reliance on `iroh`'s QUIC/HTTP-relay stack without a dedicated corporate WebSocket fallback option surfaced in the UI.

---

### 3.4 Input & Vietnamese IME (EVKey / UniKey / IMM32 / Android)

**RustDesk (`src/keyboard.rs:80-220`, `src/server/input_service.rs:2233-2435`, `libs/enigo/src/win/win_impl.rs:48-95, 388-399`, `flutter/android/app/src/main/kotlin/com/carriez/flutter_hbb/InputService.kt:445-520`):**
- **Windows Client Capture:** Uses a global `rdev` keyboard hook (`src/keyboard.rs:80-220`) to intercept keys before the OS window procedure. Because `rdev` hooks raw keystrokes (with ad-hoc `set_get_key_unicode` toggles, `src/keyboard.rs:299`), local Vietnamese hook-based IMEs (EVKey, UniKey) and IMM32 composition windows conflict with the hook.
- **Windows Server Injection:** Supports 4 modes (`Legacy`, `Map`, `Translate`, `Auto`, `src/common.rs:2091-2105`). `Legacy` routes through `Enigo` (`input_service.rs:2233-2276`), mixing virtual-key scans (`MapVirtualKeyExW`, `win_impl.rs:50-68`) with `KEYEVENTF_UNICODE` (`win_impl.rs:388-399`). `Translate` uses `rdev::simulate_unicode` on `Seq` with heuristic Shift-release (`input_service.rs:2355-2385`) and explicitly ignores `Union::Unicode` (`// Do not handle unicode for now.`, line 2401). Mixing raw VK ASCII and Unicode triggers double-conversion when EVKey/UniKey is active on the remote Windows machine.
- **Android Host Input (`InputService.kt:445-520`):** Has **no `InputMethodService`**. On Android 13+ (API 33+), `InputService` (`AccessibilityService`) calls `getInputMethod()?.getCurrentInputConnection()?.commitText()` only for `Seq` or `Legacy Chr` (lines 456-492; `KeyboardMode.Translate` and `Map` are empty branches at lines 466-468). On Android <13, it falls back to searching `AccessibilityNodeInfo` trees and mutating text nodes directly (lines 500-520), which breaks cursor position, composing spans, and Vietnamese diacritic edits across many apps.

**Rustmote v1 (`crates/rustmote-ui-nsh/src/win_ime_bridge.rs:1-175, 565-690`, `crates/rustmote-win-host/src/input/unicode_ime.rs:1-60`, `scancode.rs:1-70`, `android/app/src/main/java/dev/rustmote/host/RustmoteImeService.kt:1-130`):**
- **Windows Viewer Capture (`win_ime_bridge.rs:565-690`):** Installs a per-window `SetWindowSubclass` on `AppView::hwnd()` instead of a global keyboard hook. Local EVKey/UniKey (`VK_BACK` → `ImeEvent::DeleteBackward`, `WM_CHAR` with surrogate-pair stitching → `ImeEvent::Commit`) and Windows IMM32 (`WM_IME_SETCONTEXT`, `WM_IME_COMPOSITION` `GCS_COMPSTR`/`GCS_RESULTSTR` → `Preedit`/`Commit`) compose cleanly before transmission. Shortcuts (`Ctrl+C`, `Alt+F4`, `Win+D`) and navigation keys forward as USB HID `RawKey`, and focus loss / sidebar click / disconnect immediately releases all held keys & buttons (`win_ime_bridge.rs:144-175, 520-555`). An explicit per-session `ControlMsg::InputMode { raw_scancode }` toggle switches cleanly to raw gaming/VM scancodes (`control.rs:175-182`).
- **Windows Host Injection (`unicode_ime.rs:1-60`):** Injects **every** code unit of `ImeEvent::Commit` — including plain ASCII letters and spaces — as a single atomic `SendInput` batch with `wVk = 0`, `KEYEVENTF_UNICODE`, and `dwExtraInfo = RUSTMOTE_INJECT_TAG` (`unicode_ime.rs:23-35`). Because `wVk` is zero, remote EVKey/UniKey Telex/VNI hooks never see a VK stream to corrupt, preserving NFC/NFD diacritics and emoji surrogate pairs verbatim (`unicode_ime.rs:85-150`). Physical shortcuts use canonical USB HID → PS/2 Set-1 scancodes with `KEYEVENTF_EXTENDEDKEY` (`scancode.rs:1-70`).
- **Android Host Input (`RustmoteImeService.kt:69-130`):** Ships a real Android `InputMethodService` backed by `ImeController`, applying `setComposingText`, `finishComposingText`, `commitText`, `deleteSurroundingText`, `performEditorAction`, and `sendKeyEvent` directly through the focused app's `InputConnection` — zero ADB, zero root, works down below API 33. (Known OS constraint: non-system apps cannot force-switch the active IME, so the user taps Rustmote's 1-tap keyboard picker once per session, documented in `docs/v1-verification-report.md:145`.)

---

### 3.5 Multi-Monitor & Extended Secondary Display

**RustDesk (`src/server/display_service.rs:518-1060`, `src/virtual_display_manager.rs:6-125, 201-355`, `src/flutter.rs:533-550`, `libs/enigo/src/win/win_impl.rs:40-46, 137-160`):**
- Enumerates and syncs displays (`display_service.rs:518-955`), supports per-monitor windows (`is_support_multi_ui_session`, `flutter.rs:535`), and integrates two Windows virtual display drivers: **Amyuni USB Mobile Monitor** (now the compile-time default `IDD_IMPL = IDD_IMPL_AMYUNI`, `virtual_display_manager.rs:6-12`) and **RustDeskIddDriver** (`libs/virtual_display`, up to 5 peer displays + headless index 0, `virtual_display_manager.rs:133-135`).
- Virtual display creation is gated on the installed **Windows Service** (`is_self_service_running()`, `virtual_display_manager.rs:45`, `display_service.rs:1022`) and relies on process/service lifecycle cleanup rather than a kernel driver heartbeat watchdog.
- Pointer mapping (`libs/enigo/src/win/win_impl.rs:40-46`) maps `(v - origin) * 65535 / extent` without half-pixel rounding (prone to `-1 px` floor bias on mixed-DPI virtual desktops).
- No dedicated mobile-as-extended-monitor UX (aspect presets, portrait↔landscape debounced mode negotiation, stylus/trackpad/display-only pill).

**Rustmote v1 (`crates/rustmote-win-host/src/pipeline.rs:1-145`, `crates/rustmote-win-host/src/input/coords.rs:1-60`, `crates/rustmote-win-host/src/vdd/sudovda.rs:1-155`, `vdd/mod.rs:25-150`, `crates/rustmote-ui-nsh/src/app.rs:1584-1625`, `android/.../ExtendedDisplayActivity.kt:34-120`, `ExtendedDisplayModel.kt:5-190`):**
- **Lazy Per-Monitor Pipelines:** Capture/encode threads exist only while subscribed and tear down in **37.5 ms** on unsubscribe (`pipeline.rs:1-15`, `docs/bench-latency-v1.json:118`). Windows client opens independent 1-window-per-monitor `nsh` OS windows (`app.rs:1584-1625`).
- **Mixed-DPI Precision:** Clients send monitor-relative normalized `(monitor_id, u, v)`; host resolves physical `bounds_px` under `PER_MONITOR_AWARE_V2` and applies half-pixel inverse rounding into Win32 `[0..65535]` virtual-desktop coordinates (`coords.rs:1-60`).
- **Crash-Safe Virtual Display (SudoVDA):** Direct `DeviceIoControl` client pinned to SudoVDA ABI 0.2.1 (`sudovda.rs:1-155`) with **1 s host heartbeat (`HEARTBEAT_INTERVAL`) against SudoVDA's 3 s driver watchdog (`WATCHDOG_TIMEOUT`)** (`vdd/mod.rs:25-145`). No Windows Service is required, and a hard host kill (`Stop-Process -Force`) automatically detaches the virtual monitor within ≤ 5 s so the user's desktop never gets stuck with a ghost display.
- **20:9 Mobile Extended Display Workflow:** `ExtendedDisplayActivity` (`ExtendedDisplayActivity.kt:34-120`) + `ExtendedDisplayMachine` (`ExtendedDisplayModel.kt:5-190`) provide sticky-immersive borderless rendering, auto-derived `Native Crisp` / `Balanced 1080p` / `Tablet HiDPI` presets matching the phone's real aspect ratio, 300 ms debounced portrait↔landscape renegotiation, and a 3 s auto-hide floating pill cycling `Direct Touch`, `Stylus`, `Trackpad`, and `Display Only`.

---

### 3.6 Security, Identity & Pairing

**RustDesk (`libs/hbb_common/src/tcp.rs:27-57, 342-380`, `src/common.rs:2470-2485`, `libs/hbb_common/src/password_security.rs:1-90`, `libs/hbb_common/src/config.rs:1496-1505`, `src/server/connection.rs:3095-3200`, `src/rendezvous_mediator.rs:104-149`):**
- **Identity & Auth:** 9-digit numeric peer ID + temporary OTP (6/8/10 chars) and/or permanent password + click-to-approve (`password_security.rs:1-90`), plus optional TOTP 2FA (`src/auth_2fa.rs`), trusted devices (`src/server/connection/trusted_devices.rs`), and ID/IP whitelists.
- **Crypto:** `sodiumoxide` (`Curve25519` `box_::seal` + `XSalsa20-Poly1305` `secretbox`). Recent v1 key exchange (`KX_VERSION_LATEST = 1`, `tcp.rs:31, 342-380`) cleanly splits directional send/receive subkeys bound to the handshake transcript; WebRTC enforces `dtls_fingerprint_bound` (`src/common.rs:2473-2475`).
- **Secret Storage & Surface:** Permanent password hash is encrypted with `secretbox` in RustDesk's config file (`config.rs:1496-1505`, `password_security.rs:100-115`) rather than hardware-backed OS keystores/DPAPI. Any remote party knowing the 9-digit ID can trigger rendezvous punch / WebRTC answerer setup prior to authentication (mitigated by `MAX_WEBRTC_ANSWERERS = 16`, `UDP_PUNCHES = 32`, `TCP_PUNCHES = 32` in `rendezvous_mediator.rs:104-149`).

**Rustmote v1 (`crates/rustmote-transport/src/pairing.rs:1-180`, `acl.rs:1-140`, `session.rs:29-34, 529, 592-715`, `crates/rustmote-win-host/src/secret_store.rs:1-120`, `android/app/src/main/java/dev/rustmote/bridge/SecretVault.kt:1-91`):**
- **Zero-Trust Session Gate:** Every peer has a cryptographic Ed25519 `EndpointId` authenticated by QUIC TLS 1.3. On `rustmote/session/1`, unpaired endpoints are immediately closed with `CLOSE_NOT_PAIRED` **before any control stream read** (`session.rs:29, 529`).
- **Out-of-Band Pairing (`rustmote/pair/1`, `pairing.rs:1-180`):** Opt-in 120 s pairing window supporting:
  - **Mode A (QR):** Ephemeral single-use 128-bit nonce (60 s TTL) bound to both `EndpointId`s.
  - **Mode B (6-digit PIN):** **SPAKE2** over `Ed25519Group` with client-first key confirmation (eliminating offline/local password oracles), 4-digit transcript-bound **SAS** (`SasCode::derive`, `pairing.rs:73-84`), serialized handshakes, anti-Sybil global failure budget (`MAX_WINDOW_FAILURES = 3` → 60 s lockout + immediate PIN/nonce rotation), and explicit one-tap host approval.
- **Live ACL & Revocation:** Per-peer capability bitmask (`PERM_VIEW_SCREEN`, `PERM_CONTROL_INPUT`, `PERM_EXTENDED_DISPLAY`, `PERM_CLIPBOARD` in `acl.rs:17-20`) checked live on every privileged action; `revoke_peer` immediately terminates active sessions with `CLOSE_REVOKED` (`session.rs:592-715`).
- **OS-Native Secret Vaults:** Windows uses `CryptProtectData` **DPAPI** with `CRYPTPROTECT_UI_FORBIDDEN`, domain entropy `rustmote-dpapi-v1`, hex-encoded paths, and atomic temp-rename (`secret_store.rs:22-120`). Android uses **Android Keystore** AES-256-GCM with AAD name binding (`rustmote:v2:<name>`), fail-closed decrypt errors, and plaintext zeroization (`SecretVault.kt:19-91`).

---

### 3.7 Feature Gap Summary: RustDesk Ahead vs Rustmote Ahead

#### Where RustDesk v1.5.5 Is Clearly Ahead
1. **Bidirectional Audio & Voice Call:** System loopback audio + microphone capture (`cpal` WASAPI/CoreAudio, PulseAudio, Android `AudioRecordHandle`) encoded with Opus 48 kHz stereo (`src/server/audio_service.rs:1-140`, `src/client/audio_playback.rs`). Rustmote v1 only reserves wire kind `DatagramKind::AudioReserved = 5` (`crates/rustmote-proto/src/datagram.rs:8, 22`).
2. **File Transfer, Clipboard Files, Terminal, Tunneling & Print:** Full remote file manager (`src/client/file_trait.rs`, `src/server/connection.rs:3725`), clipboard file copy-paste (`src/clipboard_file.rs`), remote PTY terminal (`src/server/terminal_service.rs`), TCP port forwarding (`src/server/port_forward_mux.rs`), remote printer (`libs/remote_printer`), chat, and local session recording (`libs/scrap/src/common/record.rs`). Rustmote v1 supports UTF-8 text clipboard (`ControlMsg::ClipboardText`, 256 KB max) only.
3. **Windows Service, UAC, Lock Screen & Privacy Mode:** Installs as a SYSTEM Windows Service (`windows-service`, `src/platform/windows.rs:543-845`) that spawns `--server` into the active WTS session, switches to the secure desktop (`try_change_desktop()`, `windows.rs:1034`), injects `Ctrl+Alt+Del` via `SendSAS` (`windows.rs:944-995`), and offers 4 Windows privacy-mode implementations (`src/privacy_mode/win_*.rs`). Rustmote runs user-mode only: UAC prompts trigger `DXGI_ERROR_ACCESS_LOST` → `CaptureState::Paused(AccessLost)` (`pipeline.rs:125-133`) and lock-screen logon is unavailable.
4. **Cross-Platform Coverage:** Full desktop & mobile matrix — Windows, Linux (X11, Wayland/PipeWire, DRM/libdrmtap, uinput), macOS (Quartz/ScreenCaptureKit), Android, iOS, plus Web client. Rustmote v1 supports Windows + Android only (`OsKind::Linux`/`MacOs` are protocol placeholders in `control.rs:20-26`).
5. **Unattended Access & Self-Hosted Infrastructure:** Permanent password + TOTP 2FA + address book + self-hosted `hbbs`/`hbbr` + Wake-on-LAN + SOCKS5/WS corporate firewall traversal.
6. **Codec Breadth, HDR & Mature QoS:** VP8/VP9/AV1/H.264/H.265 + I444 chroma + HDR→SDR tone-mapping + `StaticRefresh` progressive sharpening + battle-tested multi-viewer `VideoQoS`.

#### Where Rustmote v1 Is Already Ahead or Cleaner
1. **Lean Native Footprint (~4.7× Smaller):** 55.4K LOC vs 259.7K non-i18n LOC; single native `rustmote.exe` (`nsh-gpu` D3D12) + native Kotlin Android app with zero Flutter engine, zero Dart isolates, and zero legacy Sciter code.
2. **True End-to-End Zero-Copy Latency Architecture:** GPU-to-GPU D3D11→D3D12 `OpenSharedHandle` on Windows (`viewport.rs:1081-1140`) AND zero-copy `MediaCodec`→`SurfaceView` on Android (`HardwareDecoder.kt:49-78`) — avoiding RustDesk's Android CPU YUV→RGBA bottleneck (`mediacodec.rs:90-125`). Unreliable QUIC datagrams + separate cursor plane + IDR RS/XOR FEC eliminate TCP/SCTP head-of-line blocking (p50 8.34 ms / p95 13.20 ms local composite).
3. **First-Class Bidirectional Vietnamese IME:** `SetWindowSubclass` EVKey/IMM32 preservation + pure tagged `KEYEVENTF_UNICODE` injection (`wVk = 0`) + real Android `RustmoteImeService` (`InputMethodService`), avoiding RustDesk's `rdev` hook conflicts and Accessibility text hacks.
4. **Modern Zero-Server P2P & Zero-Trust Security:** `iroh` 1.7 QUIC + mDNS + optional custom relay (no mandatory `hbbs`/`hbbr`); Ed25519 identity + SPAKE2 + SAS + anti-Sybil lockout + pre-stream ACL rejection + live revocation + OS DPAPI / Android Keystore vaults.
5. **Crash-Safe Mobile Extended Secondary Display:** SudoVDA 3 s kernel watchdog (no Windows Service required, ≤ 5 s crash recovery), lazy per-monitor capture, 1-window-per-monitor desktop UX, and sticky-immersive 20:9 Android presets with Direct Touch / Stylus / Trackpad / Display Only modes.

---

## 4. Dependency, Overlap & Challenge Matrices (`ak-xia`)

### Dependency & Overlap Matrix

| Source Capability (RustDesk) | Local Surface (Rustmote v1) | Status | Clean-Room Cost / Ownership |
|---|---|---|---|
| DXGI capture + HW H.264 encode/decode | `rustmote-win-host`, `rustmote-media`, `HardwareDecoder.kt` | **EXISTS** | Rustmote path is already cleaner/zero-copy |
| `VideoQoS` + `StaticRefresh` + H.265/AV1 | `rustmote-media/src/bitrate.rs`, `mf_h264.rs` | **PARTIAL** | Extend `BitrateController` + add HEVC MFT/MediaCodec |
| `hbbs`/`hbbr` + WebRTC/KCP/TCP race | `rustmote-transport` (`iroh` 1.7 QUIC) | **CONFLICT** | Keep `iroh`; add custom relay UI + proxy support only |
| `enigo` + `rdev` + Android `AccessibilityService` text | `win_ime_bridge.rs`, `unicode_ime.rs`, `RustmoteImeService.kt` | **CONFLICT** | Keep Rustmote IME stack (strictly superior for Vietnamese) |
| Amyuni / `RustDeskIddDriver` (service-gated) | `rustmote-win-host/src/vdd/sudovda.rs` | **CONFLICT** | Keep SudoVDA 3 s watchdog; no service dependency needed |
| `sodiumoxide` ID/password + config secrets | `pairing.rs` (SPAKE2/SAS) + `secret_store.rs` / `SecretVault.kt` | **CONFLICT** | Keep Rustmote trust model; add opt-in unattended ACL bit |
| System Audio (Opus / WASAPI / AudioRecord) | `DatagramKind::AudioReserved = 5` | **NEW** | Clean-room WASAPI + Android playback capture + Opus |
| File Transfer + Windows Service/UAC/SAS | Not yet implemented | **NEW** | Clean-room QUIC file stream + opt-in elevation service |

### Challenge & Decision Matrix

| # | Decision | RustDesk's Way | Rustmote v1's Way | Clean-Room Recommendation | Risk if Wrong | Choice |
|---|---|---|---|---|---|---|
| 1 | UI Framework | Flutter + Sciter + FFI plugins | `nsh` (Windows) + native Kotlin (Android) | Keep native stack; revisit only if Linux/macOS/iOS parity becomes #1 priority | High rework / loses zero-copy `nsh-gpu` | **Keep local** |
| 2 | Transport | `hbbs`/`hbbr` + patched WebRTC/KCP/TCP | `iroh` 1.7 QUIC + unreliable datagrams + IDR FEC | Keep `iroh`; expose custom `iroh-relay` & proxy settings in UI | Duplicate NAT/relay stack & HoL regressions | **Keep local + harden** |
| 3 | Input & IME | `rdev` grab + `Enigo` + Android Accessibility | `SetWindowSubclass` + `KEYEVENTF_UNICODE` + `RustmoteImeService` | Keep Rustmote IME architecture verbatim | Breaks EVKey/UniKey Vietnamese typing | **Keep local** |
| 4 | Virtual Display | Amyuni/IddDriver via Windows Service | SudoVDA IOCTL + 3 s driver watchdog | Keep SudoVDA; consider headless preset later | Ghost displays on crash if watchdog lost | **Keep local** |
| 5 | Audio | Opus 48 kHz over main framed stream | Reserved datagram kind `5` | Clean-room Opus over unreliable QUIC datagrams + 20–40 ms jitter buffer | HoL blocking if put on control stream | **Build clean-room (v1.1)** |
| 6 | UAC / Lock Screen | Mandatory SYSTEM service + `SendSAS` | User-mode only (`PauseReason::AccessLost`) | Opt-in lightweight elevation helper service keeping portable mode default | Privilege-escalation / IPC spoofing if ACLs sloppy | **Build clean-room (v1.1/v2)** |
| 7 | File Transfer | Multiplexed protobuf `FileAction` on main stream | None (text clipboard only) | Clean-room dedicated QUIC bi-stream (`rustmote/file/1`) + BLAKE3 + ACL bit | Video stutter if sharing media buffers | **Build clean-room (v1.1)** |
| 8 | Codec & QoS | VP8/VP9/AV1/H.265/I444 + `VideoQoS` + `StaticRefresh` | H.264 4:2:0 + simple AIMD + 1 s static IDR | Add HEVC (H.265) + delay-baseline QoS + idle crisp-frame refresh | Decoder fallback / latency spikes if B-frames enabled | **Build clean-room (v1.1/v2)** |

**Risk Score:** **High (6 critical architectural/license boundaries)** — wholesale porting is both legally prohibited (AGPL-3.0 → MIT) and technically counterproductive given Rustmote's superior latency, IME, and security primitives. **Strategy: Compare-only + clean-room incremental evolution.**

---

## 5. Top 5 Highest-ROI Improvements for Rustmote v1.1 / v2 (Clean-Room, AGPL-Safe)

1. **Bidirectional System Audio over Reserved `DatagramKind::AudioReserved` (v1.1 — Highest UX ROI)**
   - **Why:** Audio is the #1 missing daily-driver feature for watching video, calls, or using an Android tablet as a secondary monitor, and Rustmote already reserved wire kind `5` (`crates/rustmote-proto/src/datagram.rs:8, 22`).
   - **Clean-room design:** Capture Windows system audio via WASAPI loopback (`IAudioClient` `AUDCLNT_STREAMFLAGS_LOOPBACK`) and Android via `AudioPlaybackCaptureConfiguration` (API 29+, inside the existing `MediaProjection` FGS). Encode 20 ms 48 kHz stereo frames with `opus` (MIT/BSD `audiopus`/`opusic-sys` or `libopus`) and transmit on unreliable QUIC datagrams with a bounded 20–40 ms adaptive jitter buffer + explicit `PERM_AUDIO` ACL bit. Never reuse the reliable control stream so audio loss never stalls input.

2. **Opt-In Windows Elevation Helper Service for UAC, Lock Screen & `Ctrl+Alt+Del` (v1.1/v2 — Highest Reliability ROI)**
   - **Why:** Today any Windows UAC prompt or lock screen causes `DXGI_ERROR_ACCESS_LOST` → `PauseReason::AccessLost` (`pipeline.rs:125-133`), stranding remote users whenever they install software or wake a locked PC.
   - **Clean-room design:** Keep portable user-mode `rustmote.exe` as the zero-install default, and offer an optional one-click installed helper service (`rustmote-svc`) that runs under `LocalSystem` strictly to (a) broker `OpenInputDesktop`/`SetThreadDesktop` capture & input across Winlogon/UAC desktops, (b) invoke Win32 `SendSAS(FALSE)` for `Ctrl+Alt+Del`, and (c) enforce strict Named Pipe ACLs verifying the peer executable path & Authenticode/session ID so local non-admin processes cannot hijack it.

3. **Streaming File Transfer over Dedicated QUIC Bidirectional Streams (v1.1 — Highest Productivity ROI)**
   - **Why:** Users moving screenshots, APKs, or documents between PC and Android currently have only 256 KB UTF-8 text clipboard (`control.rs:7`). Unlike RustDesk's single-stream framing, QUIC natively supports concurrent independent streams with zero head-of-line impact on video datagrams or input.
   - **Clean-room design:** Add `rustmote/file/1` (or a tagged QUIC bi-stream on the authenticated `rustmote/session/1` connection) gated by a new `PERM_FILE_TRANSFER` live-ACL flag. Stream 64 KB chunks with incremental BLAKE3 verification, resume offsets, path-traversal sanitization (`..`/symlink rejection), and drag-and-drop onto the `nsh` viewport / Android SAF `DocumentsContract`.

4. **HEVC (H.265) Hardware Pipeline + Idle Quality Sharpening & Queue-Delay QoS (v1.2 — Highest WAN & HiDPI ROI)**
   - **Why:** On 20:9 high-DPI phones (`Native Crisp` Extended Display) and cellular WAN links, H.264 4:2:0 either burns excess bitrate or blurs small UI text.
   - **Clean-room design:** Add codec capability negotiation in `HostCapabilities` (`H264` + `H265`) using existing Windows Media Foundation `MFVideoFormat_HEVC` HW MFT and Android `MIMETYPE_VIDEO_HEVC` `MediaCodec` (same zero-copy D3D11→D3D12 and `SurfaceView` paths, 0 B-frames). Pair this with (a) an improved `BitrateController` that tracks a sliding minimum RTT baseline and separates queueing delay from path RTT (throttling bitrate first before FPS), and (b) a bounded idle crisp-refresh (2–4 high-quality/low-QP frames after 150 ms of desktop stillness, cancelling immediately on motion).

5. **Enterprise Network Hardening & Per-Peer Unattended Auto-Accept (v1.2 — Highest Everyday Convenience ROI)**
   - **Why:** Corporate/university Wi-Fi often blocks direct UDP or requires proxies, and power users want to reconnect to their own home PC from their paired phone without walking over to click approve.
   - **Clean-room design:** Expose `RelayConfig::Custom` (self-hosted `iroh-relay` URL, already plumbed in `endpoint.rs:38-40`) and system/manual proxy configuration in both Windows and Android settings UI. Add an opt-in per-peer `PERM_UNATTENDED` bit inside the existing DPAPI/Android Keystore-backed `AclStore` (default `false`, revocable anytime, still requiring cryptographic Ed25519 TLS 1.3 authentication — strictly stronger than static passwords).
