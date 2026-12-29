# Phase 5: Verification, Latency Regression & Release Packaging

## Context Links

- [plan.md](./plan.md)
- [phase-01-protocol-acl-and-unattended-relay.md](./phase-01-protocol-acl-and-unattended-relay.md)
- [phase-02-audio-codec-and-jitter-buffer.md](./phase-02-audio-codec-and-jitter-buffer.md)
- [phase-03-bidirectional-audio-win-and-android.md](./phase-03-bidirectional-audio-win-and-android.md)
- [phase-04-streaming-file-transfer.md](./phase-04-streaming-file-transfer.md)
- [docs/v1-verification-report.md](../../docs/v1-verification-report.md)

## Overview

Run end-to-end verification across Windows and Android for all v1.1 deliverables, confirm zero video/input latency regression under concurrent audio + file transfer load, bump version to `0.2.0` (v1.1), and produce verified release artifacts (Windows portable zip + Android `arm64-v8a` APK).

## Requirements

### Functional
- Full automated test suites pass:
  - `cargo test --workspace` (all 292+ existing tests + new v1.1 unit/integration tests).
  - `./gradlew testDebugUnitTest` (all 63+ Android JUnit tests + new audio/file-transfer/relay UI state tests).
- Interop & compatibility verification:
  - Simulated v1 peer (`HostCapabilities = 0x1F`, `PeerPermissions = 0x0F`) connects to v1.1 host/viewer without handshake failure, with audio & file transfer gracefully disabled.
  - `PERM_UNATTENDED` auto-accept + immediate live revocation (`CLOSE_REVOKED`) verified on real QUIC connection.
- Concurrent load & latency regression check:
  <!-- Updated: Red-Team Session 1 - Explicit concurrent audio + file-transfer soak harness instead of assuming video-only tools/bench-latency supports it -->
  - Add a concurrent loopback soak test (`crates/rustmote-transport/tests/v1_1_soak.rs` or a `--with-audio-file` mode in `tools/bench-latency/src/main.rs`) running **60 fps video datagrams + 2-way Opus audio datagrams + 100 MB QUIC bi-stream file transfer** simultaneously; verify composite internal video latency stays within budget (p50 ≤ 10 ms, p95 ≤ 15 ms) and control/cursor datagrams experience zero HoL stalls.
- Real-device manual QA checklist:
  - Windows ↔ Android bidirectional audio (verify zero echo with Windows PID-excluded loopback + Android `VOICE_COMMUNICATION` AEC + background Android Host mic via `FOREGROUND_SERVICE_MICROPHONE`).
  - Drag-and-drop Windows → Android and `ACTION_OPEN_DOCUMENT` Android → Windows file transfer, `> 100 MB` confirmation prompt, mid-transfer disconnect/resume, and mid-transfer `set_permissions` revocation.
  - Windows `!PERM_UNATTENDED` 30 s session-consent modal + Custom `iroh-relay` `https://` validation + LAN-only mode toggle.
- Release packaging & disk hygiene:
  - Bump workspace version to `0.2.0` and Android `versionCode = 3`, `versionName = "0.2.0"` (if releasing v1.1).
  - Build release Windows portable zip and Android `arm64-v8a` release APK; verify binary sizes and clean up intermediate/old release artifacts per disk-space rules.
  - Write `docs/v1.1-verification-report.md` summarizing test counts, latency measurements, and manual QA sign-off.

### Non-Functional
- Check free disk space (`Get-PSDrive`) before release builds; never set `CARGO_TARGET_DIR` (follow shared `D:\Rust\cargo\targets` rule).

## Related Code Files

- Create: `crates/rustmote-transport/tests/v1_1_soak.rs` (concurrent video + 2-way audio + file-transfer + v1 interop soak test)
- Modify: `Cargo.toml` (version bump when ready for release)
- Modify: `android/app/build.gradle.kts` (`versionCode`, `versionName`)
- Create: `docs/v1.1-verification-report.md`

## Implementation Steps

1. Run full Rust workspace tests (`cargo test --workspace`) and Android JVM unit tests (`./gradlew testDebugUnitTest`).
2. Run concurrent video + 2-way audio + file-transfer QUIC loopback soak test and record latency metrics against v1 baseline (`p50 8.34 ms / p95 13.20 ms`).
3. Execute real-device Windows ↔ Android QA checklist (echo test, file resume test, unattended connect/revoke test, custom relay URL test).
4. Check disk space, build Windows release binary + portable zip and Android `arm64-v8a` APK (`cargo ndk` + `./gradlew assembleRelease`).
5. Record all evidence in `docs/v1.1-verification-report.md` and prune stale build/release outputs.

## Success Criteria

- 100% pass on `cargo test --workspace` and `./gradlew testDebugUnitTest`.
- Zero video/input latency regression under concurrent audio + file transfer (p95 ≤ 15 ms internal composite).
- Verified Windows portable zip and Android `arm64-v8a` APK install and run cleanly on real hardware.
- `docs/v1.1-verification-report.md` committed with measured numbers.

## Risk Assessment

- **Release binary size growth:** Adding `libopus` + WASAPI/file-transfer code may increase `rustmote.exe` and `librustmote_android.so`. **Mitigation:** Measure and compare against v1 baseline (`rustmote.exe` 45.95 MB / zip 17.63 MB, APK 27.43 MB) in `v1.1-verification-report.md`; strip debug symbols in release profile.
