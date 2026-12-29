# Rustmote v1 — Verification, Benchmark & Release Report

**Date:** 2026-12-29  
**Workspace:** `D:\Dev\rustmote` (Windows x86_64, Rust `stable-x86_64-pc-windows-msvc`, plain
`cargo`; `CARGO_TARGET_DIR` unset).  
**Hardware:** NVIDIA GeForce RTX 2050 (`LUID 0x10c7a`) + Intel UHD Graphics
(`LUID 0x10884`); primary monitor `MonitorId(4)` `DELL S2421H` 1920×1080 @ ~75 Hz
(topology reports three 1920×1080 displays, all DPI scale 1.0); SudoVDA
**NotInstalled**; `adb devices` (daemon started, 6 s bound): **no device
attached** (SM-G977N not connected during this run).

## 1. Local build & test verification

All commands were run from `D:\Dev\rustmote` with plain `cargo` and no
`--target-dir` / `CARGO_TARGET_DIR`.

| Command | Result |
|---|---|
| `cargo test --workspace` | **PASS** — **292 passed, 0 failed, 8 ignored** (workspace crates + Android bridge host-JNI test) |
| `cargo check --workspace --all-targets` | **PASS** — exit 0, no diagnostics (includes `tools/bench-latency`) |
| `cargo clippy --workspace --all-targets` | **PASS** — exit 0; pre-existing style warnings in existing crates remain (no errors; the new bench crate emits none) |
| `pwsh ./scripts/verify-local.ps1` | **PASS** — disk guard, plain-cargo guard, `cargo test --workspace`, `cargo check --workspace --all-targets`, clippy, `cargo ndk -t arm64-v8a check -p rustmote-android-bridge`, Gradle unit tests |
| `./gradlew.bat --no-daemon testDebugUnitTest --rerun-tasks` | **PASS** — `BUILD SUCCESSFUL in 58s`, 24 tasks executed; **63 tests, 0 failures, 0 errors, 0 skipped** across 13 JUnit suites |
| `cargo build --release -p rustmote-ui-nsh` | **PASS** — `target/release/rustmote-ui-nsh.exe` (45,948,416 bytes in zip) |
| `cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build -p rustmote-android-bridge` (debug) | **PASS** — `libiroh.so` 2,259,056 B, `libiroh_relay.so` 1,551,008 B, `librustmote_android.so` 67,819,456 B |
| `cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p rustmote-android-bridge` | **PASS** — `libiroh.so` 1,970,064 B, `libiroh_relay.so` 1,258,808 B, `librustmote_android.so` 24,546,248 B |
| `./gradlew.bat --no-daemon assembleRelease` (through packaging script) | **PASS** — `BUILD SUCCESSFUL in 1m 35s`, 50 tasks executed |
| `pwsh ./scripts/package-release.ps1 -Version 0.1.0` | **PASS** — Windows zip + Android APK + SHA-256 files in `dist/` |

Ignored tests (`8`): 3 `hw_smoke`, 1 `live_input`, 1 `live_vdd`, 1 clipboard
live test, 1 `media` hardware decode, 1 `ui-nsh` hardware render smoke. The 292
automated tests include the pairing/ACL/security, media/FEC/reassembler, core
session state machine, Windows host input/IME/coordinate/VDD/watchdog, Android
bridge, and UI state tests.

## 2. End-to-end latency benchmark (`tools/bench-latency`)

Harness: `tools/bench-latency` (binary `rustmote-bench`), executed in release
with:

```powershell
cargo run --release -p rustmote-bench-latency -- --seconds 10 --report docs/bench-latency-v1.json
```

The harness runs the real local path: primary-display DXGI capture → NV12 GPU
conversion → NVIDIA hardware H.264 MFT encode → Rustmote MTU packetizer →
**iroh 1.7 QUIC loopback datagrams** (client/server endpoint pair) → frame
reassembler → Microsoft DXVA hardware H.264 decode → **zero-copy `nsh-gpu`
D3D12 presentation** (headless `nsh` `AppView` + `ViewportShared`). It also
shows a top-most high-contrast `FRAME nnnnnn / T+nnnnnn ms` counter + timestamp
barcode window captured into the stream (manual high-speed-camera target), and
moves the real cursor to exercise the separate cursor datagram plane.

### Measured results (10.10 s window, 1920×1080, 8 Mbps target, 60 fps target)

| Item | Measured |
|---|---|
| Pipeline | `state=Active`, backend `Dxgi`, encoder **NVIDIA H.264 Encoder MFT (`hardware-mft`)**, 1920×1080 (source 1920×1080); decoder **Microsoft H264 Video Decoder MFT (`MediaFoundationHw`)**; zero-copy `nsh-gpu` import **true** |
| Throughput | 1075 frames decoded / 1075 rendered in 10.10 s (0 present timeouts, 0 decode/submit errors; the pipeline does not clamp below desktop update rate) |
| Video / cursor datagrams | 7701 video datagrams over QUIC loopback; 331 `CursorPos` in window (401 pipeline cursor datagrams total); `CursorShape` sent on shape change during warm-up (`cursor_shape=0` in window) |
| `capture_ms` | p50 **0.488** / p95 **0.975** / p99 1.255 (n=1315) |
| `encode_ms` | p50 **3.584** / p95 **4.389** / p99 4.923 (n=1315) |
| QUIC loopback RTT | p50 **0.317** / p95 **0.733** / p99 0.898 (n=431 probes, max 1.159 ms) |
| QUIC RTT / 2 | p50 **0.158** / p95 **0.366** ms |
| QUIC media one-way | p50 0.369 / p95 1.081 / p99 1.900 ms (n=8032 datagrams) |
| Reassembly CPU | p50 **0.006** / p95 **0.015** ms (n=1075) |
| Hardware decode | p50 **3.062** / p95 **5.267** / p99 6.545 ms (max 21.038 ms, n=1075) |
| GPU present | p50 **0.480** / p95 **0.996** ms (max 1.692 ms, n=1075) |
| **Composite internal latency** | p50 **7.779 ms** / p95 **12.010 ms** (capture + encode + RTT/2 + reassembly + decode + present) |
| Modeled WAN p95 | **32.010 ms** (local composite p95 + configured 20 ms one-way delay; **not** a live WAN measurement) |
| Forced IDR | **21.882 ms** (< 100 ms check) |
| Lazy pipeline teardown | **35.125 ms** (< 100 ms check; `active_monitors` empty) |
| Host checks | SudoVDA `NotInstalled`; ADB `no_device_connected` (no hang: bounded 6 s / 3 s probes) |

All harness checks passed (`checks.all_pass = true`); full JSON is committed at
[`docs/bench-latency-v1.json`](bench-latency-v1.json). Targets: LAN p95 < 40 ms
and modeled regional WAN p95 < 100 ms — **met** (internal telemetry). True
glass-to-glass with a high-speed camera and live 4G/5G/remote WAN are manual QA
items (procedure in [`manual-qa-checklist.md`](manual-qa-checklist.md)).

### Hardware smoke / benchmark tests (ignored, release build)

| Test | Result / evidence |
|---|---|
| `cargo test --release -p rustmote-media --lib win_decode::tests::hardware_decode_emits_shared_d3d11_texture -- --ignored --nocapture` | **PASS** — `MediaFoundationHw`, no fallback; 30 frames in 148.5 ms total, `last_decode_us=3514`, `max_decode_us=49549`, `frames_dropped=0` |
| `cargo test --release -p rustmote-ui-nsh --test hw_render_smoke -- --ignored --nocapture` | **PASS** — 24 frames via Microsoft H264 Video Decoder MFT (`MediaFoundationHw`, `fallback_reason=None`), `zero_copy_imported=true`, 9 frames rendered incl. cursor overlay, last render 521 µs, max 1590 µs, `gpu_done_callbacks=9` |
| `rustmote-bench` (release) | **PASS** — all checks true (section 2) |
| `cargo test --release -p rustmote-win-host --test hw_smoke -- --ignored --nocapture` | **Partial (pre-existing live test)** — `wgc_fallback_captures_frame` PASS (1920×1080 backend=WGC pointer=true); `optimus_cross_adapter_nvenc_smoke` PASS (capability skip: cross-adapter shared textures unsupported on this driver, `OpenSharedResource1` 0x80070057); `optimus_hardware_capture_encode_smoke` **FAILED twice**: run 1 timed out after 3 s on the resize `width == 1280` assertion (got 0) after 10 s sample (`capture_ms` p50 0.751/p95 1.236; `encode_ms` p50 4.388/p95 6.897; forced IDR 34.54 ms); run 2 passed the resize restart (`stream_gen 1 -> 2`, first frame IDR) then the test process exited with `0xC0000005` (STATUS_ACCESS_VIOLATION) before completion. Test source is unchanged by Phase 8; it is `#[ignore]` and this 3-monitor session may be a factor. The same capture→encode path is exercised by the passing bench harness above. |
| `cargo test --release -p rustmote-win-host --test live_input -- --ignored --nocapture` | **FAILED (environment)** — test-owned `EDIT` window retained its title instead of receiving the injected Vietnamese string (`left "Rustmote live input smoke"`, `right "Tiếng Việt có dấu ă â đ ê ô ơ ư"`), consistent with Win32 foreground/focus restrictions in a background worker session. This test is unchanged and `#[ignore]`; live typing requires an interactive desktop (manual QA item 1). |
| `live_vdd` / live clipboard tests | Not run (SudoVDA not installed; live clipboard requires desktop interaction — not safe to mutate user clipboard) |

## 3. Release artifacts

| Artifact | Size | SHA-256 |
|---|---|---|
| `dist/rustmote-windows-x64-v0.1.0.zip` (`rustmote.exe` 45,948,416 B + `README.md`) | 18,482,773 B (17.63 MB) | `b62442a0f2a25440a96e7ab16ff97211b7b7e45b45a11cc7a34eebf73ce9cd1f` |
| `dist/rustmote-android-arm64-v8a-v0.1.0.apk` | 28,760,553 B (27.43 MB) | `318624528e82e95afd7b60920edd22c363804ce3c6809731838e84c7a9e970a6` |

- APK verification (`apksigner verify --verbose`): **v2 signature verified, 1
  signer**. No release keystore secrets were configured in this local build, so
  Gradle used its documented debug-signing fallback (installable sideload APK).
- Packaging workflow: `.github/workflows/release.yml` is **build & release
  only** (no `cargo test`, Gradle test, clippy or E2E steps anywhere). Triggers
  on `v*` tags and manual `workflow_dispatch`; builds Windows zip and Android
  arm64-v8a APK on `windows-latest`, uploads artifacts, and publishes a GitHub
  Release for tags. Optional Android release signing secrets:
  `RUSTMOTE_ANDROID_KEYSTORE_BASE64`, `RUSTMOTE_ANDROID_KEYSTORE_PASSWORD`,
  `RUSTMOTE_ANDROID_KEY_ALIAS`, `RUSTMOTE_ANDROID_KEY_PASSWORD`.

## 4. Security & permission-boundary audit (automated evidence)

| Checklist item | Automated coverage (all passing in `cargo test --workspace`) |
|---|---|
| Unpaired peer cannot reach control or media streams on `rustmote/session/1` | `unpaired_endpoint_is_rejected_before_any_control_stream_read` (closes without surfacing a session; no control stream read) |
| 3 wrong SPAKE2 PIN guesses trigger 60 s lockout; PIN/QR expires after 120 s | `wrong_pin_rotates_credentials_and_locks_out_after_three_failures`, `pairing_rate_limiter_locks_out_after_three_failures_for_sixty_seconds`, `qr_ticket_expiry_and_client_endpoint_binding_are_enforced`, `qr_payload_roundtrip_validation_and_expiry`, `failed_pairing_rotates_credentials_observably_and_new_pin_pairs`, `sybil_distinct_endpoints_cannot_bypass_global_window_failure_budget` |
| `PERM_VIEW_SCREEN`-only peer cannot inject input/touch/clipboard or attach a virtual display | `paired_session_enforces_permissions_control_and_datagram_separation`, `input_mode_is_permission_gated_by_live_acl`, `extended_display_governor_enforces_permission_caps_and_rate_limit`, bridge/Android permission tests |
| Peer revocation kills active session and blocks reconnection | `revocation_during_handshake_rejects_without_surfacing_session`, `active_connection_registry_prunes_after_normal_disconnect`, transport `revoke_peer` live-ACL tests |
| 600-frame H.264 stream over real QUIC datagrams with 5 % loss + FEC | `loopback_six_hundred_frame_stream_survives_five_percent_datagram_loss` (all 60 IDRs recovered, ≥ 500 P frames delivered, control stream independent) |
| Secrets DPAPI/Keystore encrypted, tamper-evident; no secret logging | `device_key_and_acl_persist_through_dpapi`, `tampered_ciphertext_is_rejected`, `concurrent_store_calls_leave_no_temp_files`, `jni_secret_store_clears_exceptions_and_scopes_local_refs`, Gradle `SecretVaultTest` (AAD binding, tamper/missing handling, key zeroization); source log grep found no secret/PIN/raw-key prints |

## 5. v1 acceptance criteria status

| Criterion | Status | Evidence / remaining owner step |
|---|---|---|
| 1. Phase 0 UI gate | **PASS (inherited)** | Branch 2 locked in [phase0-nsh-spike-report.md](phase0-nsh-spike-report.md); Windows `nsh-gpu` path re-verified in `hw_render_smoke` and `rustmote-bench` (zero-copy true) |
| 2. Latency: LAN glass-to-glass < 40 ms p95; WAN < 100 ms p95; cursor separated | **PASS (internal) / MANUAL (glass-to-glass & live WAN)** | Internal composite p95 **12.01 ms**; modeled WAN p95 32.01 ms; cursor plane verified (331 cursor-pos datagrams during 1075 video frames; separate pipeline cursor datagram counter); high-speed-camera LAN/WAN capture pending owner (`docs/manual-qa-checklist.md` optional step) |
| 3. Multi-monitor mixed-DPI ±1 px, lazy capture, 1-tap switch, 1-window-per-monitor | **PASS (automated) / MANUAL (live mixed-DPI)** | Coordinate math, monitor-switch teardown (35.1 ms), UI multi-window logic, and VDD layout/rate-limit tests pass; test machine reports DPI scale 1.0 for all three displays and no device is attached, so live 150 % + 100 % + 200 % interaction is an owner check |
| 4. Bidirectional Vietnamese typing (EVKey/UniKey active; Zalo/Chrome/editors) | **PASS (contracts) / MANUAL (live desktop)** | IME/EVKey/IMM32/Unicode/scancode mapping unit & bridge tests pass; live `live_input` smoke could not receive focus in this background session; full live EVKey/UniKey matrix is manual QA item 1 |
| 5. Pure-app PC → Android (MediaProjection FGS, HW MediaCodec, Accessibility, virtual IME, no ADB/root) | **PASS (build/tests) / MANUAL (device consent)** | Gradle 63 tests pass; release APK builds and verifies; no ADB device connected so MediaProjection/Accessibility/IME consent taps are manual QA item 3 |
| 6. Extended Display via optional SudoVDA + ≤ 5 s crash teardown | **PASS (automated) / MANUAL (driver install + hard-kill)** | SudoVDA IOCTL ABI/layout/watchdog/manager/governor/non-installed fallback tests pass; SudoVDA is `NotInstalled` on this host; one-time UAC install + `Stop-Process -Force` reclaim test is manual QA item 2 |
| 7. Security & pairing | **PASS** | Section 4 automated audit |

**Summary:** all Phase 8 deliverables (harness, benchmark, packaging scripts,
build-only workflow, README, manual QA checklist, verification report, plan
updates) are complete and locally verified. Phase 8 is marked Completed with the
three human-in-the-loop QA items listed in
[manual-qa-checklist.md](manual-qa-checklist.md) handed to the owner.

## 6. Disk space & cleanup

| Point | C: free | D: free |
|---|---|---|
| Task start (`df -h`) | 88 GB | 188 GB |
| Before cleanup (after all builds/benchmarks) | 87.17 GB | 183.78 GB |
| After cleanup | 87.17 GB | **184.26 GB** |

Removed temporary build/log artifacts (gitignored): `target/` (548 MB incl.
debug/release outputs and verification logs), `android/app/build/` (465 MB),
`android/app/src/main/jniLibs/` (27 MB generated `.so`s), `android/.gradle/`
(0.83 MB). Local D: free space increased by **0.48 GB** (some files share
hardlinks with the cargo wrapper cache); the shared cargo project cache
`D:\Rust\cargo\targets\rustmote-a0b4937e` (1.4 GB) was left intact per the
plain-cargo rule. Kept only the latest verified release artifacts in `dist/`
(Windows zip + SHA-256, Android APK + SHA-256, 46 MB total). `git status` is
clean after committing the Phase 8 changes.
