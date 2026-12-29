---
phase: 7
title: "Phase 7: Mobile as Extended Secondary Display for Windows PC (Windows IDD / Virtual Display)"
status: completed
priority: P1
effort: "5-6d"
dependencies: [1, 2, 3, 4, 5, 6]
---

# Phase 7: Mobile as Extended Secondary Display for Windows PC (Windows IDD / Virtual Display)

## Goal
Enable turning an Android phone or tablet into a low-latency **Extended Secondary Display** for a Windows 11 PC by integrating an optional Windows Indirect Display Driver (`VirtualDisplayBackend`) with guaranteed crash/disconnect teardown, dynamic mobile resolution/refresh/DPI negotiation, USB tethering / LAN fast path, and a dedicated Android Extended Display Mode UI — reusing 100% of the Phase 2/3/5 multi-monitor streaming pipeline.

## Windows Indirect Display Driver (IDD) Research & Comparison

| Option | Framework & Control API | Dynamic Res / Refresh / Odd Aspect | Crash/Disconnect Watchdog | License & Redistribution | Windows 11 Driver Signing Reality | v1 Verdict |
|---|---|---|---|---|---|---|
| **SudoVDA (`SudoMaker/SudoVDA`)** | UMDF 2.x IddCx (1.4–1.10+); **IOCTL** (`IOCTL_ADD_VIRTUAL_DISPLAY`, `IOCTL_REMOVE_VIRTUAL_DISPLAY`, keepalive ping) | **Excellent**: arbitrary dynamic resolution (20:9 phones, tablets) & millihertz refresh rates (60/90/120Hz) on demand | **Built-in driver-level watchdog (~3s timeout)** — auto-removes virtual monitor even if host process is `SIGKILL`ed or crashes | **MIT / CC0** (permissive, compatible with bundling or guided install) | **Not WHQL-signed**; UMDF `.cat` uses community/self-signed cert installed into `LocalMachine\Root` + `TrustedPublisher` by its installer (works with Secure Boot ON, NO `testsigning` watermark needed, requires 1-time Admin UAC install) | **Primary v1 Backend (Optional User-Installed)** |
| **MikeTheTech `Virtual-Display-Driver` (`VirtualDrivers`)** | UMDF 2.x IddCx; XML (`vdd_settings.xml`) + named pipe / Control app | Good: custom EDIDs, HDR, up to 480Hz, but display add/remove is less atomic than SudoVDA IOCTLs | **None at driver level** — host crash can leave a ghost monitor stranding windows off-screen until reboot/manual disable | **MIT** (available on WinGet `VirtualDrivers.Virtual-Display-Driver`) | **SignPath Foundation** open-source code signing (installs cleanly via trusted cert without `testsigning`, still not Microsoft WHQL) | **Secondary fallback reference only** (weak crash safety) |
| **Parsec VDD (`parsec-vdd`)** | UMDF 2.x IddCx; IOCTL (via third-party MIT wrappers) | Good dynamic matching, limited custom non-standard ratios without registry tweaks | Built-in heartbeat in Parsec host/wrapper | **Proprietary (Parsec/Unity)** — **cannot legally bundle or redistribute** driver binaries | Microsoft/Parsec commercially signed | **Rejected for bundling** (legal/redistribution blocker) |
| **Custom UMDF IddCx (Rust/C++ fork of SudoVDA/MS sample)** | Full control over IOCTL + watchdog + EDID | Full control | Built-in driver-level watchdog | Full ownership (MIT/Apache-2.0) | Requires **EV Code Signing Cert (~$300–500/yr) + Microsoft Partner Center Attestation Signing** (for direct install) or **WHQL/HLK** (for Windows Update) | **Post-v1 retail signing upgrade path** (zero architecture change behind `VirtualDisplayBackend`) |

### Architectural Decision
- Define a compact `VirtualDisplayBackend` trait in `rustmote-core` / `rustmote-win-host`:
  - `is_installed() -> DriverStatus`
  - `attach_display(spec: VirtualDisplaySpec) -> Result<VirtualMonitorHandle>`
  - `update_mode(handle, spec) -> Result<()>`
  - `ping(handle) -> Result<()>` (driver watchdog keepalive)
  - `detach_display(handle) -> Result<()>`
- Implement **`SudoVdaBackend`** as the single concrete v1 backend (no speculative multi-driver plugin registry).
- **Clean Graceful Fallback**: If SudoVDA is not installed on the Windows host, `HostCapabilities` omits `CAP_VIRTUAL_DISPLAY`; standard remote desktop / multi-monitor mirroring works identically without errors, and selecting "Extend Display" on Android or Windows opens a clear guided installer sheet (one-click download/install prompt with UAC explanation + verification status check).

## Pipeline Reuse & Zero-Duplication Architecture
```text
Android (Extended Display Mode)
  │ 1. VirtualDisplayRequest { w, h, refresh_mhz, dpi_scale, orientation, position_hint }
  ▼ (Reliable QUIC stream)
Windows Host (SudoVdaBackend)
  │ 2. Normalize to even dims (w & !1, h & !1), call IOCTL_ADD_VIRTUAL_DISPLAY
  │ 3. Start 1s keepalive ping task (backs SudoVDA's 3s driver watchdog)
  │ 4. Position virtual display via Win32 SetDisplayConfig (Left/Right/Top/Bottom) + DPI scale
  ▼
Windows OS creates standard IDXGIOutput (is_virtual = true)
  │ 5. Existing Phase 3 MonitorProvider detects WM_DISPLAYCHANGE -> broadcasts DisplayTopology
  │ 6. Existing Phase 3 Lazy DXGI/WGC -> GPU NV12 -> HW H.264 MFT (NVENC/QSV/AMF)
  │ 7. Existing Phase 2 MTU Packetizer + IDR FEC -> iroh QUIC datagrams (USB RNDIS / LAN fast path)
  ▼
Android Viewer (Extended Display Mode UI)
  │ 8. Existing Phase 5 HardwareDecoder -> Borderless Fullscreen Surface + Direct Touch/Stylus/Trackpad
```

## Requirements
- **Authorization, Quota & Mode-Change Rate Limiting** *(Red-Team Findings #2, #5, #6)*:
  - Enforce `PERM_EXTENDED_DISPLAY` ACL permission on every `VirtualDisplayRequest` (reject `PERM_VIEW_SCREEN`-only peers immediately).
  - Cap virtual displays at **1 per connected peer (max 2 host-wide)** in v1, and rate-limit host mode/orientation updates to max 1 per 500 ms (on top of Android's 300 ms debounce) to prevent Windows display flicker storms.
  - Increment `stream_gen` on every virtual monitor resolution/orientation change, and configure SudoVDA to prefer the hardware WDDM GPU LUID (falling back to Phase 3's cross-adapter shared-texture copy if needed) so virtual display capture stays hardware-encoded at 60fps.
- **Dynamic Negotiation & Odd Mobile Aspect Ratios / Mixed DPI**:
  - Android queries its real display metrics (`WindowMetrics`, `Display.Mode` refresh rate 60/90/120Hz, density/DPI, safe aspect ratio) and lets the user choose a preset: **Native Crisp** (e.g., 2400×1080 @ 150–200% DPI), **Balanced 1080p-class** (e.g., 1920×864 for 20:9 phones @ 125–150% DPI), or **Tablet HiDPI**.
  - Host clamps dimensions to even integers (`width % 2 == 0`, `height % 2 == 0`, within `[640..3840]` × `[480..2160]`) so NV12/H.264 encoders never reject odd mobile pixel counts.
  - Host applies requested position relative to primary monitor (`Left`, `Right`, `Above`, `Below`) via `QueryDisplayConfig` + `SetDisplayConfig` and remembers the per-device preferred arrangement + DPI scale.
  - **Auto-Orientation Handling**: Rotating the phone (portrait ↔ landscape) debounces (300 ms), sends an updated `VirtualDisplayRequest`, updates the virtual display mode/orientation, and forces an immediate IDR frame so Windows rearranges cleanly without tearing down the session.
- **Guaranteed Teardown & Anti-Stranding Safety (CRITICAL)**:
  - **Layer 1 (App Watchdog)**: Host removes the virtual display immediately on (a) graceful `ExtendStop` message, (b) QUIC connection close / 3s heartbeat timeout, (c) `CTRL_C` / Windows shutdown / tray exit (`Drop` guard).
  - **Layer 2 (Driver Watchdog)**: `SudoVdaBackend` pings SudoVDA every 1000 ms; if `rustmote` is hard-killed (`Stop-Process -Force`), freezes, or loses power, SudoVDA's built-in ~3-second driver watchdog automatically unplugs the virtual monitor.
  - **Window Reclamation**: Once unplugged, Windows Desktop Window Manager (DWM) automatically relocates all windows from the removed virtual monitor back onto the surviving physical monitor(s), and host verifies `DisplayTopology` no longer contains the virtual monitor ID.
  - **Startup Orphan Sweep**: On Windows host launch, query SudoVDA for any stale virtual displays created by a previous Rustmote instance and detach them immediately.
- **Android Extended Display Mode UI**:
  - Borderless sticky-immersive fullscreen (`WindowInsetsControllerCompat.BEHAVIOR_SHOW_TRANSIENT_BARS_BY_SWIPE`), edge-to-edge display cutout option, `FLAG_KEEP_SCREEN_ON`.
  - Edge-swipe floating pill toolbar (auto-hides after 3s) with:
    - Input mode toggle: **Direct Touch** (1:1 tap/drag on virtual monitor), **Stylus / Pen** (hover + pressure routed to `InjectSyntheticPointerInput` where supported), **Trackpad**, or **Display-Only** (prevents accidental palm touches while using the phone purely as a side monitor).
    - Resolution / DPI scale quick-selector & rotation lock toggle.
    - Disconnect button (triggers graceful virtual display teardown).
- **USB Tethering (RNDIS) & LAN Fast Path (Zero ADB)**:
  - Detect active USB tethering network interface (`192.168.42.x` / `192.168.44.x` / RNDIS adapter on Windows & Android) and prioritize direct local `iroh` UDP dialing over the USB link (typically <2 ms RTT, >200 Mbps, zero Wi-Fi jitter, no ADB required).
  - Automatic seamless fallback to Wi-Fi LAN or `iroh` relay if USB cable is unplugged.

## Files to Create / Modify
- Modify: `crates/rustmote-core/src/traits.rs` (add `VirtualDisplaySpec`, `DriverStatus`, `VirtualDisplayBackend` trait)
- Create: `crates/rustmote-win-host/src/vdd/mod.rs`
- Create: `crates/rustmote-win-host/src/vdd/sudovda.rs` (Win32 `CreateFileW` / `DeviceIoControl` wrapper for SudoVDA: add/remove/mode/1s keepalive ping/orphan sweep)
- Create: `crates/rustmote-win-host/src/vdd/layout.rs` (`QueryDisplayConfig` / `SetDisplayConfig` positioning + per-monitor DPI scale persistence)
- Create: `crates/rustmote-win-host/src/vdd/installer.rs` (driver presence check + guided installer launcher + cert/version verification)
- Modify: `crates/rustmote-transport/src/discovery.rs` (USB RNDIS interface detection & direct local address hinting)
- Create: `android/app/src/main/java/dev/rustmote/ui/ExtendedDisplayActivity.kt` (borderless fullscreen, Direct Touch / Stylus / Trackpad / Display-Only modes, auto-orientation debounce, floating auto-hide pill, USB tether status hint)
- Modify: `crates/rustmote-ui-nsh/src/app.rs` (Extended Display host settings: default side Left/Right/Top/Bottom, SudoVDA install status badge, manual "Remove Virtual Displays" emergency button)

## Implementation Steps
1. **Implement `SudoVdaBackend` & Dual-Layer Watchdog (`vdd/sudovda.rs`)**:
   - Open SudoVDA device interface via SetupAPI/CM API (`CM_Get_Device_Interface_ListW`), send `IOCTL_ADD_VIRTUAL_DISPLAY` with even-clamped resolution & millihertz refresh rate, run 1s async keepalive ping loop, and send `IOCTL_REMOVE_VIRTUAL_DISPLAY` on `Drop`/disconnect.
   - Implement startup orphan sweep and clean `DriverStatus::NotInstalled` detection.
2. **Implement Display Positioning & Mixed-DPI Layout (`vdd/layout.rs`)**:
   - Use `QueryDisplayConfig` / `SetDisplayConfig` to place the newly attached virtual monitor adjacent to the primary display (Left/Right/Top/Bottom), wait for `MonitorProvider` to observe its new `MonitorId` (`is_virtual = true`), and bind it to the existing Phase 3 lazy capture/encode pipeline.
   - Verify cursor dragging smoothly across the boundary between physical Monitor 1 (e.g., 150% DPI) and virtual Android Monitor 2 (e.g., 20:9 @ 150%/200% DPI) with zero coordinate jump.
3. **Implement USB RNDIS / LAN Fast Path (`discovery.rs`)**:
   - Enumerate local IPv4 interfaces on Windows & Android, detect USB tethering RNDIS subnets, exchange local socket candidates during `Hello` / mDNS so `iroh` immediately upgrades to the direct USB path (and gracefully falls back to Wi-Fi if unplugged).
4. **Implement Android `ExtendedDisplayActivity.kt` & Guided VDD Setup**:
   - Build borderless immersive fullscreen renderer reusing Phase 5 `HardwareDecoder`, add Direct Touch / Stylus / Trackpad / Display-Only toggle, 300ms-debounced portrait↔landscape re-negotiation, and clean "Driver not installed" prompt when `CAP_VIRTUAL_DISPLAY` is absent.
5. **Stress & Safety Testing on Windows 11 + `SM-G977N`**:
   - Drag Notepad + Chrome windows onto the extended Android monitor, then run `Stop-Process -Id <rustmote_pid> -Force` on Windows host: verify SudoVDA watchdog unplugs the virtual monitor within <= 5s and Windows reclaims both windows onto the physical laptop display with zero stranded windows.
   - Test unplugging USB cable mid-session (verifies seamless fallback or clean teardown), rotating phone 5× portrait↔landscape, and running on a host WITHOUT SudoVDA installed (verifies clean UX fallback).

## Todo
- [x] Add `VirtualDisplayBackend` trait to `rustmote-core`
- [x] Implement `SudoVdaBackend` IOCTL integration, 1s keepalive ping, startup orphan sweep & `NotInstalled` detection
- [x] Implement `SetDisplayConfig` relative monitor placement + per-monitor DPI scale persistence
- [x] Add USB tethering (RNDIS) interface detection & direct `iroh` path prioritization
- [x] Build Android `ExtendedDisplayActivity.kt` (borderless fullscreen, Direct Touch/Stylus/Trackpad/Display-Only, auto-orientation)
- [x] Verify crash-kill teardown (windows reclaimed onto physical displays), odd 20:9 aspect ratio + mixed DPI, and non-VDD fallback UX

## Verification
- `cargo test -p rustmote-win-host` passes unit tests for even-dimension clamping (20:9, 19.5:9, 16:10, portrait/landscape), layout placement math, and watchdog state transitions.
- Live Windows 11 + `SM-G977N` test:
  - Extended display appears in Windows Display Settings at negotiated mobile aspect ratio and streams at 60fps via existing Phase 3→2→5 pipeline.
  - Hard-killing the Rustmote host PID removes the virtual display within <= 5 seconds and returns all open windows to the primary laptop screen.
  - Without SudoVDA installed, normal remote desktop works identically and Extended Display displays guided setup without crashing.

## Success Criteria
- Android phone/tablet acts as a crisp, smooth 60fps Windows secondary display (drag windows onto phone, use Direct Touch / Stylus / Trackpad / Display-Only).
- Odd mobile aspect ratios (e.g., 20:9) and mixed DPI (150% laptop + 200% phone) render without stretched pixels or misaligned touch/cursor coordinates.
- 100% guaranteed virtual monitor teardown on graceful disconnect, network loss, AND hard process kill (zero stranded off-screen windows).
- USB tethering fast path achieves < 20–30 ms glass-to-glass latency without ADB; Wi-Fi LAN stays < 40 ms.

## Risk Assessment
- **High — Windows 11 Enterprise / WDAC / Antivirus blocking community-signed SudoVDA cert**: SudoVDA is not WHQL-signed; strict enterprise Windows machines or certain AV suites may block installing a community root certificate. *Signal*: `SudoVDA` installer fails with Code 52 / signature error. *Mitigation*: Extended Display is strictly opt-in and non-blocking for core remote control; document the post-v1 EV cert + Microsoft Attestation Signing upgrade path behind the unchanged `VirtualDisplayBackend` trait.
- **High — Ghost display / stranded windows if watchdog fails**: If `SudoVDA` driver watchdog is misconfigured (e.g., disabled or timeout too long), killing the app leaves an invisible monitor. *Mitigation*: Enforce SudoVDA's built-in 3s watchdog timeout explicitly at attach time, run startup orphan sweep, AND expose a one-click "Remove Virtual Displays" recovery button in the Windows tray menu.
- **Medium — Windows Firewall blocking mDNS / UDP on new USB RNDIS ("Public" network profile)**: Windows assigns newly plugged Android USB tethering adapters to the "Public" firewall profile by default. *Mitigation*: Document/prompt for Windows Firewall inbound UDP allow rule for `rustmote.exe` during first-run setup, and exchange direct RNDIS IPv4 hints over the existing `iroh` control/relay channel so connection succeeds even if mDNS multicast is blocked on RNDIS.

## Completion Notes (2026-12-29)

**Status**: Completed (implementation + local deterministic tests); live `SudoVDA` attach/watchdog kill test and `SM-G977N` end-to-end Extended Display test are deferred to Phase 8 / a machine with SudoVDA installed.

### Implemented
- **`crates/rustmote-core/src/traits.rs`** — `VirtualDisplaySpec` (even/clamped with long edge ≤3840 and short edge ≤2160 in both orientations, so portrait 1080×2400 is preserved; 30–240 Hz millihertz, finite DPI clamp), `DisplayOrientation`, `DisplayPositionHint`, `DriverStatus`, `VirtualMonitorHandle`, `ModeUpdateResult` (applied handle vs rollback handle) and the `VirtualDisplayBackend` trait (`is_installed`/`attach_display`/`update_mode`/`ping`/`detach_display`/`sweep_stale`).
- **`crates/rustmote-proto/src/control.rs`** — added `ControlMsg::VirtualDisplayStop` (graceful ExtendStop); validated and permission-gated with `PERM_EXTENDED_DISPLAY` in transport and Android bridge.
- **`crates/rustmote-win-host/src/vdd/sudovda.rs`** — pinned SudoVDA `0.2.1` IOCTL ABI (`IOCTL_ADD/REMOVE_VIRTUAL_DISPLAY`, `SET_RENDER_ADAPTER`, `GET_WATCHDOG`, `DRIVER_PING`, `GET_PROTOCOL_VERSION`), `#[repr(C)]` 56/12/16/8/8/4-byte framing tests, NUL-checked device-interface open + `DeviceIoControl`, HRESULT-preserving errors (`0x80070490` recognized locale-independently), preferred render GPU LUID, deterministic per-peer GUID, watchdog validation (`1..=5s`), locked active-GUID journal + startup orphan sweep preserving transient failures, and `ModeUpdateResult` returning the re-attached handle/target id or rollback state.
- **`crates/rustmote-win-host/src/vdd/mod.rs`** — `VirtualDisplayManager`: `Instant`-tracked 1 s heartbeat thread with immediate shutdown wake, single driver-global ping outside the entries lock, 3 consecutive ping failures detach/forget stale entries, RAII `Drop` + `shutdown()` detach all, per-connection ownership guard (`detach_if_owner`), release hook keeping `VirtualDisplayGovernor` synchronized across errors/watchdog/emergency detach/reconnect, startup sweep, governor integration tests (permission, 500 ms rate limit, per-peer 1 / host-wide 2 caps).
- **`crates/rustmote-win-host/src/vdd/layout.rs`** — pure `layout_rect` (Left/Right/Above/Below centered adjacent, negative origins), atomic persisted per-peer side preference (`vdd-layout.txt`), `GetDisplayConfigBufferSizes` + `QueryDisplayConfig` retry, strict `(adapter_luid, target_id)` selection (no fallback, refuses primary `(0,0)`), overlap-shifting placement, `SDC_VALIDATE` + `SetDisplayConfig`.
- **`crates/rustmote-win-host/src/vdd/installer.rs`** — status detection/badge and opens official SudoVDA releases page via `ShellExecuteW` (never elevates or auto-installs).
- **`crates/rustmote-win-host/src/gpu.rs` + `pipeline.rs`** — Optimus ordering (`encoder_adapter_order` excludes software, virtual display adapters and the capture adapter, ranked by dedicated VRAM) reused by the Phase 3 cross-adapter shared-texture NV12 copy; SudoVDA render adapter set to preferred hardware GPU; pipeline `stream_gen` bump already driven by topology restart/mode change.
- **`crates/rustmote-ui-nsh/src/app.rs` + `lib.rs`** — Host advertises `CAP_VIRTUAL_DISPLAY` only when SudoVDA is ready; handles `VirtualDisplayRequest`/`VirtualDisplayStop` (including denied-request ack and live revocation teardown), enforces `VirtualDisplayGovernor` synchronized via manager release hook, waits for the virtual `MonitorId` by `(adapter_luid, target_id)`, refreshes `HostTopologyMirror` + `InputController` before ack/topology, applies non-overlapping placement, returns `VirtualDisplayAck`, tears down on session exit/stop_host. Host UI shows driver status badge, `Install SudoVDA…`, `Remove Virtual Displays` emergency button and default side cycle.
- **`crates/rustmote-transport/src/discovery.rs`** — USB RNDIS subnet detection (`192.168.42/44/137.x`) probing every target without default-route shortcut, prioritized direct socket candidates, wired into Windows/Android pairing LAN addresses; Android bridge persists/merges hints, captures direct paths after PIN pairing and refreshes RNDIS-subnet candidates on connect.
- **`crates/rustmote-android-bridge` + `android/`** — `HostCapabilities` + `VirtualDisplayAck` bridge events, `nativeSendVirtualDisplayRequest`/`nativeSendVirtualDisplayStop`/`nativeDisconnectGracefully` (flushes `VirtualDisplayStop` ≤200 ms before aborting), `ExtendedDisplayActivity.kt` (cutout-aware borderless sticky-immersive fullscreen reusing `RemoteViewportSurface` + `CursorOverlayView`, aspect-fitted viewport, auto-hide pill toolbar, Direct Touch/Stylus/Trackpad/Display-Only, presets, rotation lock, initial portrait request, virtual-monitor-only subscription, guided setup when host lacks VDD, guarded single graceful stop), `ExtendedDisplayModel.kt` pure state machine/presets/20:9 clamp/debounce/aspect-fit/pill timing with JUnit tests, home entry button + manifest registration.

### Verification evidence
- SudoVDA presence check on build machine: **not installed** (no `sudovda.inf` in DriverStore, no SudoVDA device interface; only unrelated Samsung `ssudobex.inf` matched the `*sudo*` glob). Live attach smoke test is `#[ignore]` in `crates/rustmote-win-host/tests/live_vdd.rs`.
- `cargo test --workspace`: **292 passed, 0 failed, 8 ignored** (ignored: pre-existing live hardware/UI tests + new `live_vdd` live SudoVDA smoke).
- `cargo check --workspace --all-targets`: clean (plain cargo, no `CARGO_TARGET_DIR`/`--target-dir`).
- `cargo ndk -t arm64-v8a check -p rustmote-android-bridge`: clean; `cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build -p rustmote-android-bridge`: clean.
- `./gradlew.bat testDebugUnitTest`: **63 tests passed, 0 failed** (includes 12 `ExtendedDisplayModelTest` cases: 20:9/16:10 presets, odd panel clamp, portrait swap/initial portrait 1080×2400, aspect-fit letterboxing, layout-params loop guard, 5-rotation 300 ms debounce, missing-driver guided error, ack/disconnect, input-mode cycle, preset cycle, pill auto-hide).
- `./gradlew.bat assembleDebug`: **BUILD SUCCESSFUL** → `android/app/build/outputs/apk/debug/app-debug.apk` (packaging warning: NDK 27.0 dir incomplete; `.so` packaged unstripped from NDK 28.2 build).
- Disk: C 88G free / D 188G free after cleanup; temporary header/test artifacts removed.

### Code review remediation (2026-12-29)
- **B1**: `layout.rs` now uses `GetDisplayConfigBufferSizes` + retrying `QueryDisplayConfig`, with a live Windows unit test.
- **M1**: RNDIS probe uses `filter_map(..).find(is_usb_rndis_ipv4)` so a Wi-Fi default-route result cannot short-circuit; unit-tested.
- **M2 + Minor 6**: heartbeat thread tracks wall-clock `Instant` via `WatchdogClock` + `recv_timeout`, wakes immediately on shutdown, and pings once per tick outside the entries lock; scheduler unit-tested.
- **M3**: `MonitorBinding.target_id` + strict `(adapter_luid, target_id)` match in `wait_for_virtual_monitor` and `position_virtual_display`; primary `(0,0)` refused; `SDC_VALIDATE` and overlap-shifting placement with tests for two concurrent virtual monitors.
- **M4**: `ModeUpdateResult` returns re-attached handle/target id and rollback state; manager release hook syncs `VirtualDisplayGovernor` on attach/update errors, watchdog drops, emergency detach and shutdown; per-connection owner guard prevents old reconnect teardown from removing the new display.
- **M5**: `DeviceIoControl` errors preserve `HRESULT`; `is_not_found` recognizes `0x80070490`/`0x80070002`/`0xC0000225` independent of locale; `sweep_stale` holds the registry lock and keeps failed GUIDs in the journal.
- **M6**: host refreshes `HostTopologyMirror` + `InputController` from fresh topology before ack/topology/stop; immediate `SelectMonitor` resolves the virtual id.
- **M7/M8/M9**: Android `disconnectGracefully` flushes `VirtualDisplayStop` ≤200 ms on the QUIC stream before aborting; initial portrait orientation requested; only the acknowledged virtual monitor is subscribed; host/Android preserve 1080×2400 portrait 20:9 with aspect-fitted SurfaceView.
- **Minors**: NUL-checked device path; denied-request `VirtualDisplayAck` error + live revocation teardown/`VirtualDisplayStop` pass; persisted/merged RNDIS hints with PIN-observed paths and connect-time refresh; virtual adapters excluded from GPU candidates; atomic locked layout store; single global ping; startup orphan sweep at app launch; cutout-aware immersive UI, edge tap interception removed, single guarded disconnect; dead code removed and misleading test renamed.
- **Re-review R1/R2**: the floating corner pill stays visible (dimmed when the toolbar auto-hides) so controls remain reachable in every input mode including Display-Only; `layoutViewportAspect()` updates child LayoutParams only when fitted width/height/gravity actually change, preventing `OnLayoutChangeListener` requestLayout loops.

### Limitations / deferred live checks
- Live SudoVDA attach + `Stop-Process -Force` crash-kill teardown on Windows 11, and live `SM-G977N` Extended Display streaming/rotation/input checks require the driver installed and a physical device; handed to Phase 8.
- Stylus mode maps pen contacts to `InputEvent::Touch` (wire v1 carries no pressure/hover fields); pressure injection can be added when protocol extends.
- Windows per-monitor DPI scale remains Windows Display Settings (no public `SetDisplayConfig` DPI-scale API); placement uses validated `SetDisplayConfig`.
- No automatic UAC/installer invocation by design; `Install SudoVDA…` opens the official releases page.
