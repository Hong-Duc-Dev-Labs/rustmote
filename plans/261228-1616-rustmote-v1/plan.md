---
title: "Rustmote v1 — Bidirectional Windows ↔ Android Remote Control & Extended Secondary Display"
description: "Complete phased implementation plan for Rustmote v1: ultra-low-latency Rust remote desktop (Windows ↔ Android, pure Android app without ADB/root), mixed-DPI multi-monitor, first-class bidirectional Vietnamese IME, QUIC/iroh P2P+relay transport, and Mobile as Extended Secondary Display for Windows PC."
status: completed
priority: P1
effort: "32-39d"
branch: main
tags: [feature, desktop, mobile, rust, quic, video, ime, vdd]
blockedBy: []
blocks: []
created: 2026-12-28
---

# Rustmote v1 Implementation Plan

## Overview

Build **Rustmote v1** in `D:\Dev\rustmote`: a native, ultra-low-latency Rust remote control and display extension suite supporting **Windows ↔ Android bidirectional control** (pure Android app with zero ADB/root), **mixed-DPI multi-monitor lazy streaming**, **first-class bidirectional Vietnamese typing** (EVKey/UniKey safe on Windows; `InputMethodService` Virtual IME on Android), **automatic P2P LAN/USB/WAN QUIC transport (`iroh` 1.x + relay fallback)**, and **Mobile as Extended Secondary Display for Windows PC** via an optional Windows Indirect Display Driver (`SudoVDA` with guaranteed crash-teardown watchdog).

## Scope Challenge (HOLD SCOPE)

- **Existing code**: `D:\Dev\rustmote` is currently an empty directory (not yet a Git repository). No reusable project code exists yet; the plan leverages battle-tested Rust/OS primitives (`iroh` 1.x, `spake2`, `windows` crate DXGI/WGC/Media Foundation, Android `MediaProjection`/`MediaCodec`/`AccessibilityService`/`InputMethodService`, `longbridge/nsh` 0.10.0, `SudoVDA`).
- **Requested scope**: Full locked Item 505 contract + owner scope addition (Mobile as Extended Secondary Display for Windows PC). Every requested item is delivered in full; system audio streaming is kept wire-reserved (`kind = 5`) and deferred to v1.1 unless requested.
- **Complexity justification**: 7 focused workspace crates + 1 Android Gradle host across 8 sequential phases (starting with a 2–3 day Phase 0 `nsh` validation spike) — justified by hard cross-platform media/input/driver boundaries and zero-copy GPU constraints.
- **Selected mode**: **HOLD SCOPE** (`--hard` depth with 4-lens Red-Team Review & Full-tier Verification).

## Local Machine Readiness (Grounded 2026-12-28)

| Check | Observed Local State | Phase 0 Action |
|---|---|---|
| Repo (`D:\Dev\rustmote`) | Empty dir, no `.git` | `git init`, `.gitignore`, workspace skeleton |
| Disk Free Space | `C:` 88.77 GB free (72.7% used); `D:` 154.42 GB free (66.8% used) | Healthy; obey Build & Disk Space hygiene |
| Rust & Cargo | `rustc 1.101.0`, `cargo 1.102.0` (`huacnlee/cargo` sharing `D:\Rust\cargo\targets`). Default host is `stable-x86_64-pc-windows-gnu`; `stable-x86_64-pc-windows-msvc` + VS Build Tools 2022 installed | Pin `stable-x86_64-pc-windows-msvc` via `rust-toolchain.toml` + add `aarch64-linux-android` & `x86_64-linux-android` targets. **Plain `cargo` only — NEVER set `CARGO_TARGET_DIR` / `--target-dir`** |
| GPUs (Optimus Laptop) | `Intel(R) UHD Graphics` (QSV) + `NVIDIA GeForce RTX 2050` (Ampere GA107, 7th-gen NVENC) | Capture/encode multi-adapter safe (default to capture adapter's own HW MFT + cross-adapter copy fallback) |
| Native Shell (`nsh`) | `nsh 0.10.0 (138a434)` installed; components `android` & `windows-linker` are `not installed` | Run `nsh component add android windows-linker` |
| Android SDK / NDK / Device | `ANDROID_HOME=D:\Android\Sdk`, NDK `27.2`/`28.2`, Platforms `34–37.2`, JDK 17, `cargo-ndk`, `adb`. `ANDROID_NDK_HOME` unset. Connected phone: **`SM-G977N` (Android 16 / API 36, `arm64-v8a`)** | Set `ANDROID_NDK_HOME`; generate Gradle wrapper in `android/`; test directly on `SM-G977N` |
| CI/CD Policy | GitHub Free quota | `.github/workflows/release.yml` is strictly **Build & Release artifacts ONLY — ZERO test jobs in CI** |

## Goals & Acceptance Criteria (v1)

| # | Acceptance Criterion | Priority | Verified In |
|---|---|---|---|
| 1 | **Phase 0 UI Gate**: `longbridge/nsh` validated on Windows & Android (60fps zero-copy GPU surface + parallel Vietnamese IME/EVKey & shortcuts + Android services coexistence), with clean fallback to thin Kotlin + `SurfaceView` on Android if any Android gate fails | P1 | Phase 1 |
| 2 | **Latency**: Glass-to-glass **< 40 ms** on LAN (1080p60) and **< 100 ms** on regional WAN; hardware cursor separated from video stream via dedicated QUIC datagrams | P1 | Phases 2, 3, 5, 6, 8 |
| 3 | **Multi-Monitor**: Mixed-DPI (`150% + 100%`) normalized `[0..1]` cursor accuracy within ±1 px, lazy per-monitor capture/encode, 1-tap mobile switch, 1-window-per-monitor desktop mode | P1 | Phases 3, 4, 5, 6, 8 |
| 4 | **Bidirectional Vietnamese Typing**: `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` typed cleanly in both directions (Android → Windows with EVKey/UniKey active; Windows → Android in Zalo, Chrome, and editors via `RustmoteImeService` without ADB) + Raw Scancode toggle | P1 | Phases 4, 5, 6, 8 |
| 5 | **Pure-App PC → Android (No ADB, No Root)**: Compliant Android 14–16 `MediaProjection` FGS + HW `MediaCodec` + `AccessibilityService` touch/nav + `InputMethodService` Vietnamese IME | P1 | Phase 5 |
| 6 | **Extended Secondary Display (Mobile as PC 2nd Monitor)**: Optional `SudoVDA` backend reusing the multi-monitor streaming pipeline, odd mobile aspect ratios (20:9) & mixed DPI, USB RNDIS/LAN fast path, and **guaranteed teardown on disconnect/crash** (zero stranded windows) | P1 | Phase 7, 8 |
| 7 | **Security & Pairing**: Persistent Ed25519 `EndpointId` (DPAPI / Android Keystore), QR/6-digit PIN SPAKE2 + SAS host consent, strict ACL at `rustmote/session/1`, per-peer permissions & instant revocation | P1 | Phase 2, 8 |

## Non-Goals (v1)
- macOS / Linux / iOS implementations (traced below for boundary safety only; no speculative scaffolding)
- Bulk file transfer
- Voice / video calls (system audio datagram kind `5` reserved for optional v1.1)
- Non-ADB Android lock-screen unlock
- ADB / Shizuku elevated control mode

## Phases

| # | Phase | Effort | Status |
|---|---|---|---|
| 1 | [Phase 1 (Phase 0 Spike): Environment Readiness, Workspace Foundation & NSH Validation Spike](./phase-01-phase0-spike-and-workspace.md) | 2-3d | Completed (Branch 2 Locked) |
| 2 | [Phase 2: Wire Protocol, QUIC (iroh) Transport, Packetization & Device Pairing](./phase-02-protocol-transport-and-pairing.md) | 4-5d | Completed |
| 3 | [Phase 3: Windows Host — Multi-Monitor Capture, Zero-Copy HW Encode & Cursor Separation](./phase-03-windows-host-capture-encode-multimonitor.md) | 5-6d | Completed |
| 4 | [Phase 4: Windows Input Injection, Mixed-DPI Coordinate Mapping & Vietnamese IME](./phase-04-windows-input-vietnamese-ime-mapping.md) | 3-4d | Completed |
| 5 | [Phase 5: Android Pure-App Host & Viewer (No ADB, No Root) + Vietnamese Virtual IME](./phase-05-android-host-viewer-and-virtual-ime.md) | 6-7d | Completed |
| 6 | [Phase 6: Windows Desktop Client UI, Multi-Window Multi-Monitor & Bidirectional Orchestration](./phase-06-windows-client-and-bidirectional-ui.md) | 4-5d | Completed |
| 7 | [Phase 7: Mobile as Extended Secondary Display for Windows PC (Windows IDD / Virtual Display)](./phase-07-extended-display-virtual-monitor.md) | 5-6d | Completed |
| 8 | [Phase 8: End-to-End Verification, Performance Hardening & Release Packaging](./phase-08-verification-hardening-and-packaging.md) | 3-4d | Completed |

## Extension Trace (Credible Next Variant: macOS Desktop + iOS Viewer-Only)

Tracing one realistic post-v1 variant verifies our core boundaries without adding speculative Apple scaffolding in v1:
- **Contracts that stay 100% stable**:
  - `rustmote-proto` wire schema (`ControlMsg`, `HostCapabilities` bitflags, 20-byte `DatagramHeader` with `stream_gen`, `InputEvent`, `ImeEvent`, `DisplayTopology`).
  - `rustmote-transport` (`iroh` 1.x QUIC, mDNS/WAN/relay, SPAKE2 + QR pairing, `EndpointId` ACL).
  - `rustmote-media` (H.264 NAL framing, MTU packetizer, IDR FEC, reassembler, bitrate controller).
  - `rustmote-core` traits (`VideoSink`, `InputSource`, `ImeEvent`, `MonitorProvider`, `VirtualDisplayBackend`).
- **Pieces that change when adding macOS + iOS**:
  - Add `rustmote-macos-host` implementing `MonitorProvider` + capture/encode (`ScreenCaptureKit` + `VideoToolbox` zero-copy `CVPixelBuffer`), input injection (`CGEventPost` + Unicode keyboard events), and optional `CGVirtualDisplay` implementing `VirtualDisplayBackend`.
  - Add `rustmote-ios-viewer` decoding via `VideoToolbox` → `AVSampleBufferDisplayLayer` / Metal and emitting `InputSource` / `ImeEvent`. Crucially, because **Apple's iOS prohibits non-jailbreak PC→iOS synthetic touch injection**, iOS advertises `CAP_INPUT_HOST = false` in `Hello.capabilities` (viewer-only, or view-only `ReplayKit` broadcast without remote touch), and the remote UI disables input controls cleanly using the exact capability bitflags already built in Phase 2.
- **How this plan proves the claim**: `rustmote-core` and `rustmote-proto` carry zero Windows/Win32 or Android/JNI types, verified in Phase 1 by compiling `rustmote-core` for both `x86_64-pc-windows-msvc` and `aarch64-linux-android` with no UI/OS crates, and gating host features strictly via `HostCapabilities` bitflags in Phase 2.

## Red Team Review

### Session — 2026-12-28 (4-Lens Adversarial Review: Security Adversary, Failure Mode Analyst, Assumption Destroyer, Scope & Complexity Critic)
**Findings:** 10 (10 accepted, 0 rejected)
**Severity breakdown:** 2 Critical, 5 High, 3 Medium

| # | Finding | Lens | Severity | Disposition | Applied To |
|---|---|---|---|---|---|
| 1 | QR pairing token could allow shoulder-surfing auto-pair without host consent or nonce invalidation on failure | Security Adversary | Critical | Accept | Phase 2 |
| 2 | `VirtualDisplayRequest` lacked explicit `PERM_EXTENDED_DISPLAY` guard, display-count cap, and mode-flap rate limit | Security Adversary | High | Accept | Phase 7 |
| 3 | Android services (`AccessibilityService`, `ImeService`, `ScreenCaptureService`) must stay strictly in-process with zero exported internal receivers/IPC | Security Adversary | High | Accept | Phase 5 |
| 4 | Windows EVKey/UniKey are `WH_KEYBOARD_LL` injectors (`VK_BACK` + `WM_CHAR`), NOT IMM32/TSF (`WM_IME_COMPOSITION`); Gate B & Phase 6 must verify both paths | Failure Mode Analyst | Critical | Accept | Phase 1, Phase 6 |
| 5 | Pre-resize / pre-rotation QUIC datagrams can interleave with new SPS/PPS+IDR and corrupt decoders; added `stream_gen: u8` epoch to 20-byte `DatagramHeader` | Failure Mode Analyst | High | Accept | Phase 2, Phase 3, Phase 5, Phase 7 |
| 6 | SudoVDA virtual monitor may bind to an adapter lacking a HW H.264 MFT; enforce preferred GPU LUID + cross-adapter shared-texture copy before CPU fallback | Failure Mode Analyst | High | Accept | Phase 3, Phase 7 |
| 7 | Android 14–16 blocks background `mediaProjection` FGS start (`ForegroundServiceStartNotAllowedException`); incoming host request must trigger foreground consent notification/Activity | Assumption Destroyer | High | Accept | Phase 5 |
| 8 | Leftover `phase-01-start.md` CLI stub conflicted with renamed Phase 1 file | Assumption Destroyer | Medium | Accept | Plan Directory (`plan.md`) |
| 9 | Optional audio datagrams underspecified for v1; reserve `kind = 5` in wire header and scope system audio cleanly as v1.1 stretch | Scope & Complexity Critic | Medium | Accept | Phase 2, `plan.md` |
| 10 | Share `HardwareDecoder.kt` + `RemoteViewportSurface` across Android Viewer (Phase 5) and Extended Display (Phase 7) regardless of Phase 0 `nsh`/Kotlin branch | Scope & Complexity Critic | Medium | Accept | Phase 5 |

## Validation Log

### Session 1 — 2026-12-28 (Pre-Handoff Verification & Consistency Sweep)

#### Verification Results
- **Tier:** Full (8 phases — Fact Checker, Flow Tracer, Scope Auditor, Contract Verifier)
- **Claims checked:** 24 (local repo/toolchain/disk/GPU/device checks, `nsh 0.10.0`, `iroh` 1.x datagrams/mDNS/relay, `windows` v0.62+ DXGI/MF, Android API 34–36 `MediaProjection`/`AccessibilityService`/`InputMethodService`, `SudoVDA` vs `MTT VDD` vs `Parsec VDD` signing/licensing/watchdog)
- **Verified:** 21 | **Failed:** 0 | **Unverified (Gated to Phase 0/Implementation):** 3
  1. `[UNVERIFIED -> Phase 0 Gate A]` Exact zero-copy `MediaCodec` → `nsh-gpu` (`wgpu`) texture import path on Android API 36 (`SM-G977N`) — gated mechanically in Phase 1 with pre-decided thin Kotlin + `SurfaceView` fallback.
  2. `[UNVERIFIED -> Phase 0 Gate B]` `nsh 0.10.0` Win32 handling of live EVKey `VK_BACK` + `WM_CHAR` on custom focused `gpuView` — gated mechanically in Phase 1.
  3. `[UNVERIFIED -> Phase 7 Step 1]` Exact `SudoVDA` IOCTL struct ABI version and preferred GPU LUID selection on current Windows 11 build — pinned from upstream `SudoMaker/SudoVDA` headers during Phase 7 Step 1.

#### Whole-Plan Consistency Sweep
- Files reread: `plan.md`, `phase-01-phase0-spike-and-workspace.md`, `phase-02-protocol-transport-and-pairing.md`, `phase-03-windows-host-capture-encode-multimonitor.md`, `phase-04-windows-input-vietnamese-ime-mapping.md`, `phase-05-android-host-viewer-and-virtual-ime.md`, `phase-06-windows-client-and-bidirectional-ui.md`, `phase-07-extended-display-virtual-monitor.md`, `phase-08-verification-hardening-and-packaging.md`
- Decision deltas checked: 10 (all Red-Team findings + Extended Display scope update)
- Reconciled stale references: 6 (removed Virtual Display from Non-Goals; aligned `stream_gen` across Phases 2/3/5/7; aligned EVKey `VK_BACK`+`WM_CHAR` across Phases 1/6; removed `phase-01-start.md` stub)
- Unresolved contradictions: 0

### Session 2 — 2026-12-29 (Phase 8 Local Verification & Release Evidence)

- **Workspace tests:** `cargo test --workspace` **292 passed, 0 failed, 8 ignored**; `cargo check --workspace --all-targets` clean; `cargo clippy --workspace --all-targets` exit 0; `scripts/verify-local.ps1` PASS.
- **Release benchmark (`tools/bench-latency`, 10 s, 1920×1080):** hardware NVIDIA H.264 MFT encode + Microsoft H264 DXVA decode + zero-copy `nsh-gpu` + real iroh QUIC loopback; 1075/1075 frames decoded & rendered; internal composite p50 **7.779 ms** / p95 **12.010 ms** (LAN target < 40 ms), modeled WAN p95 32.010 ms (target < 100 ms); forced IDR 21.882 ms; lazy teardown 35.125 ms; cursor plane separate (331 cursor-pos datagrams during benchmark); all harness checks PASS (`docs/bench-latency-v1.json`).
- **Android:** fresh Gradle `testDebugUnitTest --rerun-tasks` **63 tests, 0 failures**; debug + release `cargo ndk -t arm64-v8a` builds succeeded; `assembleRelease` produced v2-signed APK (28,760,553 B).
- **Release packaging:** `scripts/package-release.ps1 -Version 0.1.0` produced `dist/rustmote-windows-x64-v0.1.0.zip` (18,482,773 B) and `dist/rustmote-android-arm64-v8a-v0.1.0.apk` with `.sha256`; `.github/workflows/release.yml` is tag/manual-dispatch build & release only (zero test jobs).
- **Limitations / owner QA:** SudoVDA `NotInstalled` and no ADB device connected; three human-in-the-loop checks (live EVKey/UniKey typing matrix, UAC SudoVDA install + crash-kill, Android MediaProjection/Accessibility/IME consent) are in `docs/manual-qa-checklist.md`; `live_input` remains interactive-desktop-only. Full evidence: `docs/v1-verification-report.md`.

### Session 3 — 2026-12-29 (Phase 8 Review Fixes: M1–M5 + Minors)

- **M1/M2 workflow hardening:** `.github/workflows/release.yml` passes version via `env`; workflow `contents: read` with `contents: write` only on the publish job; third-party actions pinned to full commit SHAs; signing secrets scoped to the single Android package step with `if: always()` keystore cleanup; `v*` tag builds fail clearly when Android signing secrets are missing (debug signing only for non-tag/local builds); zero test/clippy jobs retained.
- **M3 async teardown fix:** `MfH264Encoder` now quiesces the async MFT (END_OF_STREAM → END_STREAMING → FLUSH → SET_D3D_MANAGER null → `ShutdownObject`) and releases `activate` last; `verify-local.ps1` runs `hw_smoke --ignored --test-threads=1`; serialized `hw_smoke` **3 passed / 0 failed** in 13.45 s, exit 0 (no crash, resize restart + lazy teardown 37.74 ms).
- **M4/M5 + minors:** LF-only `.sha256` files verified with `sha256sum -c` OK; manual QA checklist corrected for manual `RustmoteImeService` selection; bench `HighResTimer` RAII guard; `Assert-PlainCargo` checks `CARGO_BUILD_BUILD_DIR` and repo `target-dir`/`build-dir`; numeric NDK version sort; `cargo-ndk` pinned `4.1.2`; `jniLibs` cleaned by packaging script.
- **Re-verification:** `cargo test --workspace` **292 passed, 0 failed, 8 ignored**; `cargo check --workspace --all-targets` exit 0; `verify-local.ps1` PASS (Gradle **63 tests, 0 failures**); release bench **1069/1069 decoded & rendered**, internal composite p50 **8.344 ms** / p95 **13.201 ms**, modeled WAN p95 33.201 ms; package-release verified (Windows zip 18,482,817 B sha256 `e2da4145…34f84`; APK 28,760,553 B sha256 `73d7b993…61c`); tag signing guard exits 1 clearly without secrets.

### Approved Owner Decisions (Locked 2026-12-29)
1. **Extended Display Driver Choice (Phase 7)**: **Approved — SudoVDA** (MIT, built-in 3s crash watchdog, optional 1-time Admin install of community UMDF cert — NO `testsigning` watermark) is locked as the v1 optional Extended Display driver.
2. **System Audio Streaming**: **Approved — Deferred to v1.1** (wire header `kind = 5` remains reserved; v1 stays focused on video, hardware cursor, bidirectional Vietnamese IME, and Extended Display).
3. **Windows Elevated / UAC Windows**: **Approved — Standard User in v1** (Windows Host runs as standard user with graceful UAC pause + alert when targeting elevated windows; optional Windows Service `uiAccess`/LocalSystem helper deferred to v1.1).

> **Phase 2+ Reference**: [xia-blooddesk-compare.md](../reports/xia-blooddesk-compare.md) is noted as a reference for Phase 2+ (bounded session invariants, held-input release on disconnect, output-switch invalidation, bounded frame queues, and conditional idle refresh benchmarking) without expanding Phase 1 scope.

## Post-Plan Handoff

### Plan Summary
- **Plan Path**: `plans/261228-1616-rustmote-v1/plan.md`
- **Status**: All 8 phases completed — Phase 8 verification, benchmark and release packaging evidence recorded in [docs/v1-verification-report.md](../../docs/v1-verification-report.md); three human-in-the-loop QA items remain for the owner in [docs/manual-qa-checklist.md](../../docs/manual-qa-checklist.md)
- **Total Phases**: 8 (starting with Phase 0 `nsh` validation spike)

### Next Recommended Step
Complete the three owner manual QA items in [docs/manual-qa-checklist.md](../../docs/manual-qa-checklist.md), then publish by tagging a release (`git tag v0.1.0 && git push origin v0.1.0`), which triggers the build-and-release-only `.github/workflows/release.yml`.

<!-- slug: rustmote-v1 -->
