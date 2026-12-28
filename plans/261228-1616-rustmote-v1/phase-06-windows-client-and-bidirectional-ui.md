---
phase: 6
title: "Phase 6: Windows Desktop Client UI, Multi-Window Multi-Monitor & Bidirectional Orchestration"
status: completed
priority: P1
effort: "4-5d"
dependencies: [1, 2, 3, 4, 5]
---

# Phase 6: Windows Desktop Client UI, Multi-Window Multi-Monitor & Bidirectional Orchestration

## Goal
Build the full Windows Desktop application (`rustmote-ui-nsh`, built on the Phase 0-validated `longbridge/nsh` + `nsh-gpu` stack) integrating Host tray/daemon mode, Viewer mode (controlling Android or another Windows PC), 1-window-per-monitor multi-monitor viewing, Windows-side Vietnamese IME + shortcut forwarding, pairing/ACL management, and a live telemetry HUD.

## Requirements
- **Unified Windows App (Host + Viewer)**:
  - Single desktop executable with system-tray support (minimizes to tray while acting as Windows Host; opens main window for device discovery, pairing, and Viewer sessions).
  - Paired Devices dashboard showing online/offline status (LAN mDNS + `iroh` direct/relay reachability), device role capabilities (`HostCapabilities`), and per-device permission toggles (`View`, `Control`, `Extended Display`, `Clipboard`, `Revoke`).
  - **Pairing Flow UI**:
    - Host mode: displays scannable QR code (`qrcode` crate rendered crisply) + 6-digit SPAKE2 PIN with 120s countdown timer + incoming-peer consent modal displaying the 4-digit/emoji **SAS** code.
    - Viewer mode: enter peer `EndpointId` / pick LAN-discovered device + enter 6-digit PIN + verify SAS code.
- **Zero-Copy Windows Video Decode & Rendering (`nsh-gpu`)**:
  - Decode incoming H.264 stream using **Media Foundation Hardware H.264 Decoder MFT** (`IMFDXGIDeviceManager` → D3D11 NV12 texture → GPU NV12-to-BGRA shader / `ID3D11VideoProcessor` → `nsh-gpu` `wgpu` surface) with `openh264` CPU fallback.
  - Render separated hardware cursor overlay at native mouse refresh rate.
  - Handle Android portrait ↔ landscape aspect-ratio changes smoothly with letterboxing/auto-resize.
- **Multi-Monitor Desktop Viewer Options**:
  - **Single-Window Switch Mode**: monitor switcher toolbar + hotkeys (`Ctrl+Alt+1..9`, `Ctrl+Alt+Left/Right`) sending `SelectMonitor` cleanly.
  - **1-Window-Per-Monitor Mode**: spawn independent `nsh` OS windows, each bound to a distinct remote `MonitorId` (each subscribing its own lazy stream from the remote Windows host so users with dual monitors can view dual remote monitors 1:1).
- **Windows → Android Vietnamese Input & Shortcuts** *(Red-Team Finding #4)*:
  - Support **both** Windows Vietnamese input mechanisms concurrently: (a) standard Win32 TSF/IMM32 IME events (`WM_IME_COMPOSITION` → `Preedit`/`Commit`), and (b) hook-based Vietnamese engines (**EVKey / UniKey**), which inject `VK_BACK` + `WM_CHAR` (`KEYEVENTF_UNICODE`) directly rather than `WM_IME_COMPOSITION`. Map both cleanly into `ImeEvent::DeleteBackward` + `ImeEvent::Commit(utf8)` while concurrently intercepting raw shortcuts (`Ctrl+C`, `Ctrl+V`, `Esc`, `Enter`, `Backspace`, Arrows, `Alt+Left` → Android Back, `Alt+H` → Home, `Alt+R` → Recents).
  - Forward `ImeEvent::Commit(utf8)` / `DeleteBackward` cleanly to Android's `RustmoteImeService` so typing `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` on Windows with EVKey/UniKey active commits directly into Android Zalo/Chrome/editors.
  - Toggleable **Raw Scancode Mode** toolbar button / hotkey (`ScrollLock` or `Ctrl+Alt+Shift+R`) when controlling another Windows host for gaming or remote-IME workflows.
- **Live Telemetry HUD (Toggleable `Ctrl+Alt+Shift+D`)**:
  - Displays connection path (`LAN Direct` / `USB RNDIS` / `WAN P2P` / `Relay`), RTT (ms), stage latency (`capture`, `encode`, `decode`, `render`), FPS, bitrate (Mbps), packet loss %, active codec/encoder (`NVENC`/`QSV`/`AMF`/`SW`), cursor mode, and input mode (`Unicode IME` / `Raw Scancode`).

## Files to Create / Modify
- Create: `crates/rustmote-media/src/win_decode.rs` (Windows Media Foundation HW H.264 decoder → D3D11 texture + `openh264` fallback)
- Modify/Expand: `crates/rustmote-ui-nsh/`
  - `src/app.rs` (main app state, tray/background host toggle, paired devices list, ACL management)
  - `src/pairing_view.rs` (QR generator, 6-digit PIN SPAKE2 flow, SAS verification dialog)
  - `src/viewport.rs` (`nsh-gpu` zero-copy video renderer, hardware cursor overlay, multi-window manager for 1-window-per-monitor)
  - `src/input_capture.rs` (parallel Vietnamese IME commit + raw modifier shortcut router + Android nav shortcuts)
  - `src/hud.rs` (optional latency/network/mode telemetry overlay)
- Modify: `crates/rustmote-win-host/src/secret_store.rs` (Windows DPAPI `CryptProtectData`/`CryptUnprotectData` persistence for `iroh::SecretKey` and ACL JSON)

## Implementation Steps
1. **Implement Windows DPAPI Secret Store & Tray/Daemon Lifecycle**:
   - Persist `iroh::SecretKey` encrypted with DPAPI (`CRYPTPROTECT_UI_FORBIDDEN`) under `%LOCALAPPDATA%\Rustmote\`.
   - Wire clean startup/shutdown so closing the main window optionally keeps Host mode running in the Windows system tray and cleanly tears down active sessions on exit.
2. **Implement Windows HW H.264 Decoder (`win_decode.rs`) + `nsh-gpu` Viewport**:
   - Connect `rustmote-media` reassembler output → Media Foundation HW H.264 Decoder MFT (`CODECAPI_AVLowLatencyMode = true`) → `nsh-gpu` `VideoSink`.
   - Render hardware cursor overlay and portrait/landscape aspect handling (essential for viewing Android phones).
3. **Implement Pairing UI, Devices List & Multi-Window Multi-Monitor Controls**:
   - Build QR + PIN SPAKE2 pairing screens with explicit SAS confirmation and per-peer permission management.
   - Implement `1-Window-Per-Monitor` spawning + `Ctrl+Alt+1..9` quick monitor switch.
4. **Implement Windows Input Capture (Vietnamese IME + Shortcuts)**:
   - Wire Phase 0 Gate B validated IME capture so local Windows EVKey/UniKey typing sends `ImeEvent::Commit(utf8)` while shortcuts (`Ctrl+C/V`, Back/Home/Recents hotkeys, Raw Scancode mode) route without collision.
5. **End-to-End PC ↔ Android Interactive Verification**:
   - Pair Windows 11 laptop and `SM-G977N` via QR and via 6-digit PIN.
   - Control `SM-G977N` from Windows desktop: navigate Home/Back/Recents, drag/scroll, and type `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` into Zalo & Chrome.
   - Control Windows 11 from `SM-G977N` (including multi-monitor switching) and verify live HUD telemetry.

## Todo
- [x] Implement DPAPI-backed `SecretStore` and Windows Host tray lifecycle
- [x] Implement Media Foundation HW H.264 decoder (`win_decode.rs`) integrated into `nsh-gpu` `VideoSink`
- [x] Build Pairing UI (QR + 6-digit PIN SPAKE2 + SAS confirmation) and Paired Devices / ACL permissions view
- [x] Build Multi-Monitor Viewer controls (hotkey switch + 1-window-per-monitor spawning)
- [x] Wire Windows-side Vietnamese IME + shortcut capture and live telemetry HUD
- [ ] Verify end-to-end PC → Android and Android → PC workflows on Windows 11 + `SM-G977N` (deferred to the Phase 8 live device matrix; desktop viewer UI and protocol paths are implemented and locally verified)

## Verification
- `cargo check --workspace` and `cargo test -p rustmote-ui-nsh -p rustmote-media` pass locally (plain `cargo`).
- `nsh check` passes cleanly in `crates/rustmote-ui-nsh/`.
- Live Windows 11 → `SM-G977N` test types `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` cleanly from Windows EVKey into Android Zalo and Chrome.
- Live Windows ↔ Windows (or dual-monitor) test opens 2 independent monitor windows cleanly and closes one to verify lazy encoder teardown on the host.

## Success Criteria
- Windows Desktop Client decodes and presents 1080p60 Android/Windows streams at p95 `decode_ms + render_ms < 10 ms`.
- Pairing via QR and 6-digit PIN (with SAS match) works reliably across LAN and WAN relay.
- Vietnamese typing from Windows (with EVKey active) → Android Zalo/Chrome/editors succeeds with 0 mangled characters while `Ctrl+C/V`, `Enter`, `Backspace`, and nav hotkeys work simultaneously.
- 1-window-per-monitor mode cleanly subscribes/unsubscribes individual host monitors lazily.

## Risk Assessment
- **Medium — `nsh` multi-window GPU context sharing on Windows**: Creating a second `nsh` OS window with its own `nsh-gpu` surface must not contend on a single D3D11/wgpu queue lock. *Mitigation*: Give each monitor window its own lightweight `VideoSink` channel and test dual-window frame pacing early in Step 3.
- **Medium — Windows EVKey double-backspace when capturing local IME inside `nsh`**: EVKey injects backspaces + replacement Unicode chars when composing Telex (`aw` → `ă`). *Mitigation*: Capture the **final committed text** or replicate exact `(DeleteBackward, Commit)` deltas cleanly from the Windows input proxy widget (`WM_CHAR` + `VK_BACK` from EVKey) so Android's `InputConnection` receives exact `deleteSurroundingText` + `commitText` operations (verified on live EVKey in Step 5!).

## Completion Notes (2026-12-29)

**Status**: Completed (implementation + local verification); the live `SM-G977N` end-to-end matrix is deferred to Phase 8 (same handoff as Phase 5).

### Implemented
- **`crates/rustmote-win-host/src/secret_store.rs`** (new) — `DpapiSecretStore` implementing `rustmote_transport::SecretStore`: `CryptProtectData`/`CryptUnprotectData` with `CRYPTPROTECT_UI_FORBIDDEN`, fixed domain entropy, hex-encoded keys under `%LOCALAPPDATA%\Rustmote`, synced temp file + atomic rename, size/name validation (no traversal), and `default_data_dir()`. Unit tests: roundtrip/no-plaintext-at-rest/delete, unsafe-name rejection, tamper rejection, device-key + ACL persistence.
- **`crates/rustmote-media/src/win_decode.rs`** (new) — `WinH264Decoder` (`DecodeConfig`, `DecoderKind`, `DecodeStats`):
  - Media Foundation hardware H.264 decoder MFT (`MFT_ENUM_FLAG_HARDWARE | SYNCMFT`), bound to a D3D11 device on DXGI adapter 0 via `IMFDXGIDeviceManager`, `CODECAPI_AVLowLatencyMode`, NV12→BGRA through `ID3D11VideoProcessor` into a `D3D11_RESOURCE_MISC_SHARED_NTHANDLE` texture (`NativeFrameHandle::D3d11SharedHandle`), SPS aperture cropping from `MF_MT_MINIMUM_DISPLAY_APERTURE` (320×192 coded → 320×180 visible), stream-change renegotiation, flush.
  - OpenH264 fallback (`NativeFrameHandle::Nv12Buffer`, tight strides) when hardware setup fails or is disabled; `MediaError::Decode` added; module/deps Windows-gated.
- **`crates/rustmote-transport/src/session.rs`** — `SessionDatagrams` is now `Clone` so a host pipeline datagram sink shares the session connection while the loop keeps reading inbound datagrams.
- **`crates/rustmote-ui-nsh`**:
  - `src/app.rs` — `DesktopController`: Tokio runtime, iroh endpoint, DPAPI device key + ACL, Host runtime (`PairingHost`, `SessionServer`, `iroh::protocol::Router` on `ALPN_PAIR`/`ALPN_SESSION`, `WinMonitorProvider` + `PipelineManager` lazy per-monitor capture/encode, `InputController` injection + clipboard watcher), approval/SAS queue, pairing-window watch, viewer pair-with-PIN / pair-with-QR / connect / disconnect, Hello + topology, `FrameReassembler` → dedicated decode thread → viewport, chunked `CursorShape`/`CursorPos`, heartbeat RTT, clipboard sync with echo guard, monitor select/cycle + hotkeys, 1-window-per-monitor spawning (independent `nsh` OS window + independent viewer connection subscribing a single `MonitorId`, closed window aborts its stream), input pump, close-to-tray interception, clean shutdown.
  - `src/pairing_view.rs` — `qrcode`-backed QR matrix + crisp SVG (`svg()` element), 6-digit PIN validation, 4-digit SAS formatting, 120 s window / 60 s QR countdown card.
  - `src/viewport.rs` — `ViewportShared` + `ViewportRenderer` (`GpuRenderer`): D3D12 `OpenSharedHandle` import of decoded D3D11 NT handles (zero CPU copy), letterbox/rotation WGSL shader, CPU NV12→RGBA fallback upload, decoupled cursor overlay pipeline (alpha blend, hotspot + rotation aware), `CursorShapeAssembler` (bounded chunk reassembly + hash verification), DXGI color/monochrome/masked-color cursor decoders, `MultiWindowPlan`.
  - `src/input_capture.rs` — Win32 Set-1 (+E0) scan code → USB HID usage map, `InputRouter` (parallel IME commits + raw shortcuts, Raw Scancode mode suppressing IME, local hotkeys `Ctrl+Alt+1..9`, `Ctrl+Alt+←/→`, `Ctrl+Alt+Shift+D/R`, `ScrollLock`), Android nav mapping (`Alt+Left/H/R/N/Q`), viewport pointer normalization matching the letterboxed layout.
  - `src/hud.rs` — `Telemetry` (path classification LAN Direct / USB RNDIS / WAN P2P / Relay, smoothed RTT, capture/encode/decode/render latencies, trailing-1s FPS + bitrate, packet loss %, codec, cursor/input mode) + HUD/status line formatting.
  - `src/lib.rs` — `nsh` root `App` (Host controls, QR+pin pairing card with countdown, SAS approval modal list, paired devices with per-permission toggles/connect/revoke, viewer connect/pair form, monitor switcher, Raw Scancode/HUD/multi-window/mouse-capture toggles, activity log, `gpu_view` viewport + HUD footer, tray icon with Show/Quit), `MonitorWindowRoot`, `SmokeViewportRoot`, and `SpikeApp` (Phase 0 spike kept working under `--spike`).
  - `src/win_ime_bridge.rs` — extended `SetWindowSubclass` bridge: extended-bit scan codes, Raw Scancode toggle (suppresses `WM_CHAR`/IME), viewport mouse move/buttons/wheel capture with letterbox-aware normalization, `drain_events`, video-size/capture state; Gate B probe unchanged.
  - `src/main.rs` — GUI entry: per-monitor DPI + OLE init, `AppView`, RemoteInputBridge + tray-close subclass, 8 ms input pump thread, Win32 message loop, shutdown; `--spike` still runs Gate A/B.
  - `tests/hw_render_smoke.rs` — ignored hardware decode + `nsh-gpu` zero-copy render + cursor overlay smoke test.

### Verification evidence
- `cargo check --workspace --all-targets` (plain cargo, no `CARGO_TARGET_DIR`): clean exit 0.
- `cargo test --workspace`: **232 passed, 0 failed, 7 ignored** (android-bridge 21+1; core 4+9; media 3+24; proto 12; transport 2+17; ui-nsh 33; win-host 106; ignored: media HW decode 1, ui-nsh HW render 1, win-host 1 lib + 3 `hw_smoke` + 1 `live_input` pre-existing live tests).
- `cargo test -p rustmote-media --lib win_decode::tests::hardware_decode_emits_shared_d3d11_texture -- --ignored --nocapture`: **PASS** — `MediaFoundationHw` (`Microsoft H264 Video Decoder MFT`, no fallback), 30/30 frames decoded, 320×180 visible; 128–132 ms total incl. first-call MFT init (max ~112 ms), steady ~0.4–0.7 ms.
- `cargo test -p rustmote-ui-nsh --test hw_render_smoke -- --ignored --nocapture`: **PASS** — OpenH264-encoded stream → MF HW decode (24 frames, `MediaFoundationHw`, 320×180 aperture) → `ViewportMetrics { zero_copy_imported: true, frames_rendered: 9, last_render_us: 224, max_render_us: 1989, gpu_done_callbacks: 8 }` including a 16×16 cursor overlay frame; steady render ~193–224 µs on Intel UHD (headless `nsh` AppView, real D3D12 `nsh-gpu`).
- `cargo run -p rustmote-ui-nsh -- --spike` (Phase 0 regression): **Gate A PASS** (D3D11/D3D12 LUID match, zero-copy imported, 181 rendered / 180 submitted, p99 0.141 ms, CPU 1.68%); **Gate B PASS** (EVKey `"Tiếng Việt có dấu ă â đ ê ô ơ ư🚀"` exact, 4 IMM32 messages, 5/5 shortcuts).
- GUI launch smoke (`target\debug\rustmote-ui-nsh.exe`): process alive, top-level window handle created, responding, empty stderr; stopped by PID; no residual process.
- `nsh check` in `crates/rustmote-ui-nsh/`: **fails pre-existing environment mismatch** — installed CLI `nsh 0.10.0` vs locked `nsh-* 0.10.1` crates; downgrading all nsh crates to 0.10.0 breaks the pre-existing Phase 0 spike (`AppOptions::headless` is absent in `nsh-platform-windows 0.10.0`), so 0.10.1 was retained.
- Disk: start C 94.9 GB free / D 201.0 GB free; end C 94.89 GB / D 197.69 GB; temp smoke outputs removed; `target` ≈ 241 MB.

### Known limitations / deferred live checks
- Not exercised on-device: live `SM-G977N` pairing (QR + PIN), Android → Windows touch/keyboard, Windows → Android Vietnamese typing into Zalo/Chrome/editors, and dual-monitor live streaming against a physical Windows↔Android pair. These require physical device interaction and are handed to the Phase 8 live matrix; desktop UI, protocol, input routing and hardware decode/render paths are implemented and locally verified.
- 1-window-per-monitor windows are display surfaces with their own viewer sessions; mouse/keyboard control stays in the main viewer session.
- Tray icon uses the app default icon (no `.ico` asset added); close-to-tray only intercepts while Host mode is running.
- `VirtualDisplayRequest` / extended display remains Phase 7 (Host does not advertise `VIRTUAL_DISPLAY`).
