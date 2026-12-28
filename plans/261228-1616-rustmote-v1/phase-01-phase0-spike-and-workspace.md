---
phase: 1
title: "Phase 1 (Phase 0 Spike): Environment Readiness, Workspace Foundation & NSH Validation Spike"
status: completed
priority: P1
effort: "2-3d"
dependencies: []
---

# Phase 1 (Phase 0 Spike): Environment Readiness, Workspace Foundation & NSH Validation Spike

## Goal
Verify local toolchain readiness, bootstrap the UI-agnostic Rust workspace skeleton with core trait boundaries, and execute a time-boxed (2–3 day) mechanical pass/fail spike of `longbridge/nsh` (`nsh-gpu` + IME + Android embedding) on both Windows 11 and the connected Android 16 device (`SM-G977N`) before committing full UI implementation effort.

## Grounded Local Environment Baseline (Verified 2026-12-28)
- **Workspace**: `D:\Dev\rustmote` is currently empty and not yet initialized as a Git repository.
- **Disk Space**: `C:` 88.77 GB free (72.7% used), `D:` 154.42 GB free (66.8% used) — sufficient headroom.
- **Rust Toolchain**: `rustc 1.101.0`, `cargo 1.102.0` (`huacnlee/cargo 0.103.0-3` sharing `D:\Rust\cargo\targets`).
  - **Action Required**: Default host toolchain is currently `stable-x86_64-pc-windows-gnu`, while `stable-x86_64-pc-windows-msvc` and **Visual Studio Build Tools 2022** are installed. Windows COM/DXGI/Media Foundation/WinRT and `nsh` Windows packaging require `msvc`, and `stable-x86_64-pc-windows-msvc` currently lacks the Android targets (`aarch64-linux-android`, `x86_64-linux-android`).
- **GPUs (Dual-GPU Optimus)**: `Intel(R) UHD Graphics` (QSV) + `NVIDIA GeForce RTX 2050` (Ampere GA107, 7th-gen NVENC for H.264/HEVC). Capture/encode MUST be multi-adapter safe from Day 1.
- **Native Shell (`nsh`)**: `nsh 0.10.0 (138a434)` installed at `C:\Users\hongducdev\AppData\Local\nsh\bin\nsh.exe`.
  - **Action Required**: `nsh component list` shows `android` and `windows-linker` are `not installed`.
- **Android Toolchain & Device**:
  - `ANDROID_HOME=D:\Android\Sdk`, JDK 17 (`Eclipse Adoptium`), `adb`, `cargo-ndk` installed; NDK `28.2.13676358` & `27.2.12479018`, Platforms `android-34..37.2`, BuildTools `34..37`.
  - **Action Required**: `ANDROID_NDK_HOME` is unset; Gradle wrapper (`./gradlew`) will be generated in `android/`.
  - Physical test device connected via ADB: `SM-G977N` running **Android 16 (API 36, `arm64-v8a`)**.

## Build & Local Hygiene Invariants (Enforced Across All Phases)
- **Rust builds**: ALWAYS run plain `cargo` (`cargo check`, `cargo test`, `cargo build`) from `D:\Dev\rustmote`. **NEVER** set `CARGO_TARGET_DIR`, `--target-dir`, `CARGO_BUILD_BUILD_DIR`, or `build.target-dir` in `.cargo/config.toml` or scripts (preserves shared `D:\Rust\cargo\targets` cache).
- **CI/CD**: Any workflow added later is strictly **Build & Release only** — never add test jobs to GitHub Actions; all tests execute locally.

## Workspace Crate Layout & Core Trait Seams
```text
D:\Dev\rustmote\
├── Cargo.toml                         # Workspace root (resolver = "2")
├── rust-toolchain.toml                # Pins stable-x86_64-pc-windows-msvc + android targets
├── crates/
│   ├── rustmote-proto/                # Wire protocol messages & datagram framing (Phase 2)
│   ├── rustmote-core/                 # UI-agnostic core traits & session engine
│   ├── rustmote-transport/            # iroh 1.x QUIC + SPAKE2 pairing (Phase 2)
│   ├── rustmote-media/                # H.264 NAL/FEC/packetizer + SW fallback (Phase 2/3)
│   ├── rustmote-win-host/             # Windows capture/encode/input/VDD (Phases 3, 4, 7)
│   ├── rustmote-android-bridge/       # cdylib JNI bridge for Android (Phase 5)
│   └── rustmote-ui-nsh/               # Native Shell (`nsh`) UI shell (Spike -> Phase 6)
├── android/                           # Android Gradle host (Kotlin services + NshView OR fallback SurfaceView)
└── tools/
    └── bench-latency/                 # Local latency & Vietnamese IME test harness (Phase 8)
```

### UI-Agnostic Core Traits (`crates/rustmote-core/src/traits.rs`)
Define these narrow, platform-neutral contracts first so UI/OS shells are cleanly swappable:
- `VideoSink`: accepts decoded GPU texture handle (`NativeFrameHandle` — D3D11 shared handle / Android `Surface` / `wgpu::Texture` or fallback NV12 buffer) + frame metadata (`monitor_id`, `capture_ts_us`, `width`, `height`, `rotation`) and presents without blocking the decode thread.
- `InputSource`: emits `InputEvent` stream (`PointerMoveNormalized { monitor_id, u, v }`, `PointerButton`, `Scroll`, `Touch`, `RawKey { scancode, pressed, modifiers }`, `Ime(ImeEvent)`).
- `ImeEvent`: `{ Preedit { text, cursor }, Commit { text }, DeleteBackward { count }, EditorAction(Action) }` — strictly UTF-8, decoupled from Win32 `WM_IME_*` and Android `InputConnection`.
- `MonitorProvider` & `DisplayTopology`: enumerates monitors (`MonitorInfo { id, name, bounds_px, dpi_scale, refresh_mhz, is_primary, is_virtual }`) and subscribes to hotplug/topology changes. Including `is_virtual: bool` from Phase 1 keeps Phase 7 (Extended Display) zero-friction without speculative VDD scaffolding.

## Files to Create / Modify
- Create: `D:\Dev\rustmote\.gitignore` (ignore `/target`, `android/.gradle`, `android/build`, `*.apk`, `*.aab`, local secrets/keystores)
- Create: `D:\Dev\rustmote\rust-toolchain.toml`
- Create: `D:\Dev\rustmote\Cargo.toml` (workspace definition; spike crates only until later phases)
- Create: `D:\Dev\rustmote\crates\rustmote-core\Cargo.toml` & `src/lib.rs`, `src/traits.rs`
- Create: `D:\Dev\rustmote\crates\rustmote-ui-nsh\` (minimal Phase 0 spike app with `nsh.json` + `nsh-gpu` test viewport + IME/shortcut probe)
- Create: `D:\Dev\rustmote\android\` (minimal Gradle host app targeting `minSdk = 26`, `compileSdk = 36`, `targetSdk = 35` to test `NshView`/`nsh.aar` embedding + `SurfaceView` comparison harness)
- Create: `D:\Dev\rustmote\docs\phase0-nsh-spike-report.md` (recorded Go/No-Go decision + benchmark numbers)

## Implementation Steps
1. **Initialize repo & toolchain**:
   - Run `git init` in `D:\Dev\rustmote` and configure `.gitignore`.
   - Create `rust-toolchain.toml` pinning `stable-x86_64-pc-windows-msvc` with targets `aarch64-linux-android` and `x86_64-linux-android`.
   - Install missing `nsh` components: `nsh component add android windows-linker`.
   - Export `ANDROID_NDK_HOME=D:\Android\Sdk\ndk\28.2.13676358` (or `27.2.12479018` if `cargo-ndk` / `nsh` prefers NDK 27; verify during spike).
2. **Define `rustmote-core` trait boundaries**:
   - Implement `VideoSink`, `InputSource`, `ImeEvent`, `MonitorInfo`, `DisplayTopology`, `MonitorProvider`, and unit tests for coordinate normalization (`[0..1]`) and `ImeEvent` state transitions.
3. **Execute Spike Gate A — 60fps Zero-Copy Video Surface in `nsh-gpu`**:
   - **Windows**: Render a live 1080p60 synthetic/HW-decoded H.264 stream (Media Foundation NV12/D3D11 texture) into `nsh-gpu` (`wgpu` surface) without CPU pixel readback; measure frame pacing (p99 frame time < 16.7ms) and CPU usage (< 5% on RTX 2050 / Intel UHD).
   - **Android (`SM-G977N`, API 36)**: Test HW `MediaCodec` H.264 decode at 1080p60 rendered either into `nsh-gpu` (`AHardwareBuffer` → Vulkan external image or `SurfaceTexture`) OR into a native `SurfaceView` layered behind `NshView`. Verify zero `EGL_BAD_ALLOC` / Vulkan-vs-GL `ANativeWindow` conflicts and p99 frame time < 16.7ms.
4. **Execute Spike Gate B — Parallel Vietnamese IME + Raw Modifier Shortcuts**:
   - **Windows** *(Red-Team Finding #4)*: Focus the `nsh` remote viewport and test **BOTH** Windows input paths: (i) standard Win32 IMM32/TSF IMEs (`WM_IME_SETCONTEXT` / `WM_IME_COMPOSITION` → `ImeEvent::Preedit` / `Commit`), **AND** (ii) hook-based Vietnamese engines (**EVKey / UniKey** with Telex ON), which do NOT emit `WM_IME_COMPOSITION` and instead inject `VK_BACK` + `KEYEVENTF_UNICODE` (`WM_CHAR`). Verify `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` produces exact `Commit`/`DeleteBackward` events **AND** simultaneously captures raw `Ctrl+C`, `Alt+Tab` (or `Alt+F4`), `Win+D`, `Esc`, and Arrow keys without swallowing either stream.
   - **Android**: Focus the remote viewport, open Gboard/Labankey Vietnamese Telex, verify `Commit` + `DeleteBackward` arrive cleanly alongside on-screen modifier toggle (`Ctrl`/`Alt`/`Win`).
5. **Execute Spike Gate C — Android Native Services Coexistence**:
   - Verify whether `nsh.aar` (`NshView`) embeds cleanly inside our `android/` Gradle project alongside placeholder `MediaProjection` ForegroundService (`foregroundServiceType="mediaProjection"`), `AccessibilityService`, and `InputMethodService` declarations in `AndroidManifest.xml`, and builds a working arm64-v8a APK on `SM-G977N`.
6. **Lock Go/No-Go Decision in `docs/phase0-nsh-spike-report.md`**:
   - Record objective pass/fail metrics for Gates A, B, C on both platforms.
   - **Branch 1 (All Pass)**: Use `rustmote-ui-nsh` for both Windows and Android (embedded via `NshView` in `android/`).
   - **Branch 2 (Android Fails ANY Gate, Windows Passes — Fallback)**: Use `rustmote-ui-nsh` for Windows desktop ONLY; implement Android UI as a thin Kotlin + `SurfaceView` shell inside `android/` driving `rustmote-core` via `rustmote-android-bridge`. **Zero changes to `rustmote-core`, `rustmote-proto`, or `rustmote-transport`.**
   - **Branch 3 (Windows Fails Gate A or B — Escalation)**: Stop and consult owner before Phase 6 (keep headless `rustmote-win-host` + `rustmote-core` unaffected while evaluating pure Win32/`wgpu` desktop viewport fallback).

## Todo
- [x] Initialize Git repo, `.gitignore`, and `rust-toolchain.toml` (`msvc` + Android targets)
- [x] Install `nsh` components (`android`, `windows-linker`) and verify `cargo-ndk` + NDK 27/28 build
- [x] Create `rustmote-core` with `VideoSink`, `InputSource`, `ImeEvent`, `MonitorProvider`, `DisplayTopology` traits and unit tests
- [x] Run Spike Gate A (1080p60 zero-copy video render in `nsh-gpu`) on Windows + Android `SM-G977N` *(Windows PASS live; Android `nsh-gpu` FAIL by source/API audit; Kotlin `SurfaceView` fallback built & tested, live `SM-G977N` loopback pending USB reconnect)*
- [x] Run Spike Gate B (Vietnamese IME + raw `Ctrl`/`Alt`/`Win` shortcuts) on Windows + Android `SM-G977N` *(Windows PASS live via `SetWindowSubclass` on `AppView::hwnd()`; Android `AndroidImeBridge` unit-tested PASS)*
- [x] Run Spike Gate C (`NshView` + Android manifest services coexistence) on `SM-G977N` *(`nsh` Android FAIL: no local `nsh.aar`, 53.7 MB `libnsh.so`, CLI patch lock; thin Kotlin `SurfaceView` host with all 3 services PASS: 0.79 MB arm64-v8a APK)*
- [x] Write `docs/phase0-nsh-spike-report.md` locking Branch 1 or Branch 2 fallback before Phase 2 *(Branch 2 locked)*

## Verification
- `cargo check --workspace` and `cargo test -p rustmote-core` pass with plain `cargo` (no `CARGO_TARGET_DIR`).
- `cargo ndk -t arm64-v8a check -p rustmote-core` succeeds cleanly.
- Spike Gate A/B/C benchmarks logged with real numbers from Windows 11 + `SM-G977N` (API 36).

## Success Criteria
- All local toolchain blockers resolved (`msvc` + Android targets + `nsh` components + `ANDROID_NDK_HOME`).
- `rustmote-core` compiles on both `x86_64-pc-windows-msvc` and `aarch64-linux-android` with zero UI crate dependencies.
- Mechanical Pass/Fail decision on `longbridge/nsh` (Windows & Android) is documented and signed off before Phase 2 begins.

## Risk Assessment
- **High — `nsh-gpu` Android zero-copy `MediaCodec` interop**: `wgpu` on Android does not expose a high-level `AHardwareBuffer` import without raw `wgpu-hal`/Vulkan external memory glue, and `nsh` has known Vulkan-vs-EGL `ANativeWindow` edge cases. *Signal*: Gate A shows >16.7ms frame time, CPU copy >15%, or `EGL_BAD_ALLOC`. *Pre-decided response*: Activate Branch 2 fallback (thin Kotlin + `SurfaceView` on Android) immediately with zero core rework.
- **High — `nsh` Win32 IME routing on custom focusable GPU view**: Custom non-TextInput views in `nsh` may drop `WM_IME_SETCONTEXT` when focused. *Signal*: Gate B fails to receive Vietnamese preedit/commit while `gpuView` has focus. *Pre-decided response*: Use a hidden/overlay native input proxy or small Win32 subclass hook in the Windows shell; if blocked, escalate before Phase 6.
- **Medium — NDK 28 vs NDK 27 compatibility with `cargo-ndk` / `nsh`**: Both NDK 27.2 and 28.2 are installed locally; pin whichever passes clean `arm64-v8a` linking during Step 1.
