---
phase: 8
title: "Phase 8: End-to-End Verification, Performance Hardening & Release Packaging"
status: pending
priority: P1
effort: "3-4d"
dependencies: [1, 2, 3, 4, 5, 6, 7]
---

# Phase 8: End-to-End Verification, Performance Hardening & Release Packaging

## Goal
Prove every v1 acceptance criterion with quantitative benchmarks and real-device tests (latency, multi-monitor mixed-DPI, bidirectional Vietnamese typing, Extended Display crash-teardown safety, security/ACL audit), and set up clean local testing + **build-and-release-only** CI packaging workflows honoring all local disk and Rust build rules.

## Requirements
- **Quantitative Latency Verification**:
  - Build `tools/bench-latency` emitting a high-contrast monotonic frame counter + QR/barcode timestamp bar on the host display and logging internal pipeline stage breakdown (`capture_ms`, `encode_ms`, `net_rtt_ms / 2`, `reassembly_ms`, `decode_ms`, `present_ms`).
  - Measure glass-to-glass latency (high-speed smartphone camera / 240fps capture of side-by-side host & viewer screens + internal telemetry):
    - **LAN 1080p60 target**: glass-to-glass **< 40 ms** (p95).
    - **Regional WAN 1080p60 target** (simulated 30–50ms RTT + 1–2% jitter/loss via clumsy/netem or live mobile 4G/5G): glass-to-glass **< 100 ms** (p95), with smooth bitrate adaptation and zero permanent freeze on 5% packet loss.
    - **Hardware cursor separation**: verify cursor update latency tracks ~RTT/2 + render (< 15 ms LAN) independently of 60fps video encode.
- **Multi-Monitor & Mixed-DPI Verification Matrix**:
  - Test Primary 150% DPI + Secondary 100% DPI (+ Phase 7 Extended Mobile 200% DPI):
    - Verify normalized `[0..1]` click targets hit within ±1 physical pixel on all 4 corners and center of every monitor.
    - Verify lazy per-monitor capture/encode spawns 0 idle encoders when unviewed and tears down within < 100 ms on monitor switch/disconnect.
    - Verify 1-tap mobile monitor switch and desktop 1-window-per-monitor mode.
- **Bidirectional Vietnamese Typing Matrix**:
  - Exact test string: `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` + backspace corrections + uppercase `"Ă Â Đ Ê Ô Ơ Ư"` + emoji surrogate pair `"🚀"`.
  - **Android → Windows** (Local IME + Unicode Commit): test with **EVKey** active (Telex ON) and **UniKey** active into Notepad, Chrome, VS Code, and Zalo PC.
  - **Android → Windows** (Raw Scancode Mode): test `Ctrl+C`, `Ctrl+V`, `Alt+Tab`, `Win+D`, `Esc`, Arrows, plus forced disconnect while holding `Ctrl+Shift` (verify 0 stuck keys).
  - **Windows → Android** (Pure App, No ADB, via `RustmoteImeService`): test from Windows with EVKey active into **Zalo**, **Chrome**, and **Samsung Notes / Editor** on `SM-G977N` (Android 16), plus verifying previous Android keyboard auto-restores on disconnect.
- **Extended Display Safety & Edge-Case Verification**:
  - Hard-kill Windows host PID (`Stop-Process -Id <pid> -Force` — NEVER kill `cargo` by name!) while windows sit on the extended mobile monitor → verify SudoVDA watchdog removes virtual monitor within <= 5s and Windows reclaims all windows onto physical display.
  - Rotate phone 10× portrait↔landscape; verify odd 20:9 aspect ratio renders sharply without crashes.
  - Verify USB tethering (RNDIS) fast path & graceful fallback when SudoVDA is absent.
- **Security & Pairing Audit**:
  - Verify unpaired peer cannot reach control or media streams on `rustmote/session/1`.
  - Verify 3 wrong SPAKE2 PIN guesses trigger 60s lockout and PIN expires after 120s.
  - Verify `PERM_VIEW_SCREEN`-only peer cannot inject input, touch, clipboard, or attach a virtual display.
  - Verify peer revocation immediately kills active session and blocks reconnection.
  - Verify secret keys are DPAPI-encrypted on Windows and Keystore-encrypted on Android, with zero secrets printed in logs.
- **CI/CD & Local Build Rules (STRICT)**:
  - **GitHub Actions (`.github/workflows/release.yml`)**: triggered ONLY on version tags (`v*`) or manual `workflow_dispatch`; **strictly build & release artifacts ONLY** (Windows x64 zip/installer + signed Android arm64-v8a APK/AAB). **ZERO unit/integration/E2E test jobs in CI** (GitHub Free quota preservation).
  - **Local Test Script (`scripts/verify-local.ps1`)**: runs plain `cargo test --workspace` and `cargo clippy --workspace` locally (NEVER sets `CARGO_TARGET_DIR` / `--target-dir`).
  - **Disk Space & Cleanup Hygiene**: verify `Get-PSDrive` free space before/after builds; remove temporary APKs, debug captures, and scratch artifacts, keeping only the latest verified release artifacts.

## Files to Create / Modify
- Create: `tools/bench-latency/Cargo.toml`, `src/main.rs` (high-contrast timestamp/frame-counter generator + pipeline telemetry aggregator)
- Create: `scripts/verify-local.ps1` (local-only `cargo test`, `cargo clippy`, `cargo ndk` check, disk-space guard — NO `CARGO_TARGET_DIR`)
- Create: `.github/workflows/release.yml` (tag-triggered **build & release artifacts ONLY** — NO test steps!)
- Create: `docs/v1-verification-report.md` (recorded latency numbers, Vietnamese matrix results, Extended Display crash-test evidence, security checklist)

## Implementation Steps
1. **Build `tools/bench-latency` & Measure Glass-to-Glass Latency**:
   - Run 60-second 1080p60 sessions over Wi-Fi LAN, USB RNDIS tethering, and simulated/live WAN (40ms RTT + 2% loss).
   - Record p50/p95/p99 breakdown (`capture + encode + net + decode + present`) and high-speed camera glass-to-glass verification into `docs/v1-verification-report.md`.
   - Profile and eliminate any bottleneck pushing LAN p95 >= 40 ms or WAN p95 >= 100 ms.
2. **Execute Bidirectional Vietnamese, Multi-Monitor & Extended Display Test Suites**:
   - Run full Vietnamese typing matrix (both directions, EVKey/UniKey active, Zalo/Chrome/editors).
   - Run mixed-DPI cursor precision, lazy encoder teardown, and Extended Display crash-kill reclamation tests.
3. **Run Security & Permission Boundary Checklist**:
   - Execute automated + manual checks for unpaired ACL rejection, SPAKE2 lockout, `View-Only` input/VDD enforcement, revocation, and log secret scrubbing.
4. **Configure Local Verification Script & Build-Only Release CI**:
   - Create `scripts/verify-local.ps1` enforcing plain `cargo` (explicit assertion that `CARGO_TARGET_DIR` is unset).
   - Create `.github/workflows/release.yml` producing Windows x64 + Android arm64-v8a release artifacts ONLY (zero test jobs).
5. **Final Cleanup & Disk Hygiene Check**:
   - Run `scripts/verify-local.ps1`, inspect `git status` for untracked build artifacts, clean stale debug APKs/logs, check `Get-PSDrive`.

## Todo
- [ ] Implement `tools/bench-latency` and record LAN (<40ms), USB RNDIS, and WAN (<100ms) glass-to-glass benchmarks
- [ ] Complete bidirectional Vietnamese typing verification matrix (EVKey/UniKey + Android Zalo/Chrome/editors)
- [ ] Complete mixed-DPI multi-monitor & Extended Display hard-kill teardown verification
- [ ] Complete security & permission-boundary audit (ACL, SPAKE2 lockout, View-Only guard, revocation, secret storage)
- [ ] Add `scripts/verify-local.ps1` (local tests only, plain `cargo`) and `.github/workflows/release.yml` (build & release only, NO CI tests)
- [ ] Write `docs/v1-verification-report.md` and run final artifact/disk cleanup

## Verification
- `.\scripts\verify-local.ps1` exits 0 with all workspace unit/integration tests passing locally.
- `.github/workflows/release.yml` inspected to confirm zero `cargo test` / Gradle test steps (build & release artifacts only).
- `docs/v1-verification-report.md` shows all v1 acceptance criteria PASS with measured evidence.

## Success Criteria
- Measured glass-to-glass latency: LAN 1080p60 p95 < 40 ms; regional WAN p95 < 100 ms; hardware cursor decoupled from video stream.
- Mixed-DPI multi-monitor cursor accuracy within ±1 px, lazy per-monitor encode verified, smooth switching.
- `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` verified clean in both directions (Android→Windows with EVKey active; Windows→Android in Zalo/Chrome/editors without ADB).
- Extended Display hard-kill teardown reclaims windows onto physical displays in <= 5s with zero stranded windows.
- Release pipeline builds clean Windows + Android artifacts with zero CI test minutes spent.

## Risk Assessment
- **Medium — WAN relay latency exceeding 100 ms on distant public n0 relays**: If the nearest n0 public relay adds >60 ms RTT in Vietnam/SEA, WAN P2P hole-punching may be needed or a closer regional relay. *Signal*: Direct WAN P2P succeeds (<50ms RTT) vs relay-only (>100ms RTT). *Mitigation*: Verify STUN/QAD direct hole-punching rate on real mobile 4G/5G and expose configurable `iroh-relay` URL in settings for self-hosting a Singapore/Vietnam relay if needed.
- **Low — Android release APK signing & Restricted Settings**: Play Store / session-based distribution avoids Android 13–16 Restricted Settings friction; sideloaded GitHub Release APKs retain the guided 2-tap unlock flow built in Phase 5.
