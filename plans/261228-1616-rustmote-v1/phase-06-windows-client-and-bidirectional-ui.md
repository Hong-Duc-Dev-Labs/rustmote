---
phase: 6
title: "Phase 6: Windows Desktop Client UI, Multi-Window Multi-Monitor & Bidirectional Orchestration"
status: pending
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
- [ ] Implement DPAPI-backed `SecretStore` and Windows Host tray lifecycle
- [ ] Implement Media Foundation HW H.264 decoder (`win_decode.rs`) integrated into `nsh-gpu` `VideoSink`
- [ ] Build Pairing UI (QR + 6-digit PIN SPAKE2 + SAS confirmation) and Paired Devices / ACL permissions view
- [ ] Build Multi-Monitor Viewer controls (hotkey switch + 1-window-per-monitor spawning)
- [ ] Wire Windows-side Vietnamese IME + shortcut capture and live telemetry HUD
- [ ] Verify end-to-end PC → Android and Android → PC workflows on Windows 11 + `SM-G977N`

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
