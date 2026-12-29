# Rustmote v1 — Verification, Benchmark & Release Report

**Date:** 2026-12-29  
**Workspace:** `D:\Dev\rustmote` (Windows x86_64, Rust `stable-x86_64-pc-windows-msvc`, plain
`cargo`; `CARGO_TARGET_DIR` unset).  
**Hardware:** NVIDIA GeForce RTX 2050 (`LUID 0x10c7a`) + Intel UHD Graphics
(`LUID 0x10884`); primary monitor `MonitorId(4)` `DELL S2421H` 1920×1080 @ ~75 Hz
(topology reports three 1920×1080 displays, all DPI scale 1.0); SudoVDA
**NotInstalled**; `adb devices` (bounded 6 s probe): **no device attached**
(SM-G977N not connected during this run).

## 1. Local build & test verification

All commands were run from `D:\Dev\rustmote` with plain `cargo` and no
`--target-dir` / `CARGO_TARGET_DIR` / `CARGO_BUILD_BUILD_DIR`.

| Command | Result |
|---|---|
| `cargo test --workspace` | **PASS** — **292 passed, 0 failed, 8 ignored** (workspace crates + Android bridge host-JNI test) |
| `cargo check --workspace --all-targets` | **PASS** — exit 0 (includes `tools/bench-latency`) |
| `cargo clippy --workspace --all-targets` | **PASS** — exit 0; warnings remain in existing crates/tests (no failures) |
| `pwsh ./scripts/verify-local.ps1` | **PASS** — disk guard, plain-cargo guard, `cargo test --workspace`, `cargo check --workspace --all-targets`, clippy, `cargo ndk -t arm64-v8a check -p rustmote-android-bridge`, Gradle unit tests |
| `./gradlew.bat --no-daemon testDebugUnitTest` (via `verify-local.ps1`) | **PASS** — `BUILD SUCCESSFUL in 1m 2s`; **63 tests, 0 failures, 0 errors, 0 skipped** across 13 JUnit suites |
| `cargo build --release -p rustmote-ui-nsh` | **PASS** — `rustmote.exe` 45,948,416 B in the release zip |
| `cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build -p rustmote-android-bridge` (debug) | **PASS** (build verified; staged libs cleaned up after packaging) |
| `cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p rustmote-android-bridge` | **PASS** — used by `package-release.ps1`; `jniLibs/` removed afterwards |
| `./gradlew.bat --no-daemon assembleRelease` (through packaging script) | **PASS** — `BUILD SUCCESSFUL in 1m 31s`, 50 tasks executed |
| `pwsh ./scripts/package-release.ps1 -Version 0.1.0` (then `-SkipAndroid` after final README edits) | **PASS** — Windows zip + Android APK + LF-only `.sha256` files in `dist/`; `sha256sum -c` OK for both |
| Tag-signing guard: `GITHUB_REF_TYPE=tag GITHUB_REF=refs/tags/v0.1.0 pwsh ./scripts/package-release.ps1 -SkipWindows -Version 0.1.0` | **Correctly rejected** — exit 1 before building: *"Release signing is required for tag releases / -RequireReleaseSigning; missing RUSTMOTE_KEYSTORE_PATH, RUSTMOTE_KEYSTORE_PASSWORD, RUSTMOTE_KEY_ALIAS, RUSTMOTE_KEY_PASSWORD. Refusing to publish a debug-signed APK."* |

Ignored tests (`8`): 3 `hw_smoke`, 1 `live_input`, 1 `live_vdd`, 1 clipboard
live test, 1 `media` hardware decode, 1 `ui-nsh` hardware render smoke. The 292
automated tests include the pairing/ACL/security, media/FEC/reassembler, core
session state machine, Windows host input/IME/coordinate/VDD/watchdog, Android
bridge, and UI state tests.

## 2. End-to-end latency benchmark (`tools/bench-latency`)

Harness: `tools/bench-latency` (binary `rustmote-bench`), re-run after the
review fixes in release with:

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

### Measured results (10.03 s window, 1920×1080, 8 Mbps target, 60 fps target)

| Item | Measured |
|---|---|
| Pipeline | `state=Active`, backend `Dxgi`, encoder **NVIDIA H.264 Encoder MFT (`hardware-mft`)**, 1920×1080 (source 1920×1080); decoder **Microsoft H264 Video Decoder MFT (`MediaFoundationHw`)**; zero-copy `nsh-gpu` import **true** |
| Pipeline counters | captured 1439 / encoded 1439, IDR 9, P 1430, static skipped 379, pipeline cursor datagrams 438 |
| Throughput | 1069 frames decoded / 1069 rendered in 10.03 s (0 present timeouts, 0 decode/submit errors) |
| Video / cursor datagrams | 6991 video datagrams over QUIC loopback; 330 `CursorPos` in window; `CursorShape` sent on shape change during warm-up (`cursor_shape=0` in window) |
| `capture_ms` | p50 **0.573** / p95 **1.092** / p99 1.384 (n=1439) |
| `encode_ms` | p50 **3.681** / p95 **4.446** / p99 5.130 (n=1439) |
| QUIC loopback RTT | p50 **0.379** / p95 **0.792** / p99 1.114 (n=429 probes, max 1.325 ms) |
| QUIC RTT / 2 | p50 **0.190** / p95 **0.396** ms |
| QUIC media one-way | p50 0.423 / p95 1.293 / p99 2.136 ms (n=7321 datagrams) |
| Reassembly CPU | p50 **0.007** / p95 **0.018** ms (n=1069) |
| Hardware decode | p50 **3.379** / p95 **6.269** / p99 7.150 ms (max 20.578 ms, n=1069) |
| GPU present | p50 **0.515** / p95 **0.979** ms (max 1.833 ms, n=1069) |
| **Composite internal latency** | p50 **8.344 ms** / p95 **13.201 ms** (capture + encode + RTT/2 + reassembly + decode + present) |
| Modeled WAN p95 | **33.201 ms** (local composite p95 + configured 20 ms one-way delay; **not** a live WAN measurement) |
| Forced IDR | **36.832 ms** (< 100 ms check) |
| Lazy pipeline teardown | **37.463 ms** (< 100 ms check; `active_monitors` empty) |
| Host checks | SudoVDA `NotInstalled`; ADB `no_device_connected` (bounded probe, no hang) |

All harness checks passed (`checks.all_pass = true`); full JSON is committed at
[`docs/bench-latency-v1.json`](bench-latency-v1.json). Targets: LAN p95 < 40 ms
and modeled regional WAN p95 < 100 ms — **met** (internal telemetry). True
glass-to-glass with a high-speed camera and live 4G/5G/remote WAN are manual QA
items (procedure in [`manual-qa-checklist.md`](manual-qa-checklist.md)).

### Hardware smoke / benchmark tests (ignored, release build)

| Test | Result / evidence |
|---|---|
| `cargo test -p rustmote-win-host --release --test hw_smoke -- --ignored --test-threads=1 --nocapture` | **PASS** — **3 tests passed, 0 failed** in 13.45 s, exit 0 (serialized, no crash): `optimus_cross_adapter_nvenc_smoke` capability skip (shared textures unsupported on this driver, `OpenSharedResource1` 0x80070057); `optimus_hardware_capture_encode_smoke` PASS — `NVIDIA H.264 Encoder MFT`, 1005 captured / 1004 encoded, IDR 6 / P 998, `capture_ms` p50 0.682 / p95 1.360, `encode_ms` p50 3.960 / p95 5.218, forced IDR 16.18 ms, resize restart `stream_gen 1 -> 2` first frame IDR, lazy teardown 37.74 ms, SPS 1920×1080; `wgc_fallback_captures_frame` PASS (1920×1080 backend WGC pointer=true) |
| `cargo test --release -p rustmote-media --lib win_decode::tests::hardware_decode_emits_shared_d3d11_texture -- --ignored --nocapture` | **PASS** (Phase 8 baseline) — `MediaFoundationHw`, no fallback; 30 frames, `last_decode_us=3514`, `max_decode_us=49549`, `frames_dropped=0` |
| `cargo test --release -p rustmote-ui-nsh --test hw_render_smoke -- --ignored --nocapture` | **PASS** (Phase 8 baseline) — 24 frames via Microsoft H264 Video Decoder MFT (`MediaFoundationHw`, `fallback_reason=None`), `zero_copy_imported=true`, 9 frames rendered incl. cursor overlay, last render 521 µs, max 1590 µs, `gpu_done_callbacks=9` |
| `rustmote-bench` (release) | **PASS** — all checks true (section 2) |
| `cargo test --release -p rustmote-win-host --test live_input -- --ignored --nocapture` | **FAILED (environment; unchanged)** — test-owned `EDIT` window retained its title instead of receiving the injected Vietnamese string (`left "Rustmote live input smoke"`, `right "Tiếng Việt có dấu ă â đ ê ô ơ ư"`), consistent with Win32 foreground/focus restrictions in a background worker session. This test is `#[ignore]`; live typing requires an interactive desktop (manual QA item 1). |
| `live_vdd` / live clipboard tests | Not run (SudoVDA not installed; live clipboard requires desktop interaction — not safe to mutate user clipboard) |

### MfH264Encoder async teardown fix (M3)

The earlier `hw_smoke` resize stall / `0xC0000005` access violation came from
calling `IMFActivate::ShutdownObject` on the asynchronous hardware MFT while
queued work/samples were still pending. `crates/rustmote-win-host/src/encode/mf_h264.rs`
now quiesces the MFT in `shutdown_mft()` before `ShutdownObject`:
`MFT_MESSAGE_NOTIFY_END_OF_STREAM` → `MFT_MESSAGE_NOTIFY_END_STREAMING` →
`MFT_MESSAGE_COMMAND_FLUSH` → `MFT_MESSAGE_SET_D3D_MANAGER` (null, detaches the
D3D11 device manager), then `ShutdownObject`. The configuration-failure path
uses the same helper. `activate` is declared as the last field in
`MfH264Encoder` so the activation object is released after the transform/event/
codec references. `scripts/verify-local.ps1 -Hardware` now runs `hw_smoke` with
`--test-threads=1` so live desktop/GPU scenarios never contend for the same
DXGI/MFT resources.

## 3. Release artifacts

| Artifact | Size | SHA-256 |
|---|---|---|
| `dist/rustmote-windows-x64-v0.1.0.zip` (`rustmote.exe` 45,948,416 B + `README.md`) | 18,482,817 B (17.63 MB) | `e2da4145f1febb447097917dfc729d7f8d915f362f95cece1d630b0eaf934f84` |
| `dist/rustmote-android-arm64-v8a-v0.1.0.apk` | 28,760,553 B (27.43 MB) | `73d7b993183dd048163ceb35bd616ff3190180b8f9de8f1f959e76531f73f61c` |

- APK verification (`apksigner verify --verbose`): **v2 signature verified, 1
  signer**. This local build was non-tag with no release keystore configured, so
  Gradle used the documented debug-signing fallback (installable sideload APK).
- Both `.sha256` files are LF-only (UTF-8 without BOM; verified with `od -c`) and
  `sha256sum -c` reports **OK** for both artifacts.
- Tag-release signing rule: on `v*` tags (or explicitly with
  `-RequireReleaseSigning`) `package-release.ps1` and `.github/workflows/release.yml`
  require all four keystore values and fail clearly if any are missing; debug
  signing is allowed only for manual/local non-tag builds.
- Packaging workflow: `.github/workflows/release.yml` is **build & release only**
  (no `cargo test`, Gradle test, clippy or E2E steps anywhere). Triggers on `v*`
  tags and manual `workflow_dispatch`; builds Windows zip and Android arm64-v8a
  APK on `windows-latest`, uploads artifacts, and publishes a GitHub Release for
  tags.
  - Workflow-level `permissions: contents: read`; only the `release` publish job
    gets `contents: write`.
  - All third-party actions are pinned to full commit SHAs with version
    comments (`actions/checkout` v4.4.0, `setup-rust-toolchain` v1.17.0,
    `setup-java` v4.9.1, `setup-android` v3.2.2, `upload-artifact` v4.6.2,
    `download-artifact` v4.3.0, `action-gh-release` v2.6.2).
  - Versions flow via `env: VERSION` (no `${{ steps.version.outputs.version }}`
    shell interpolation); signing secrets are scoped to the single "Package
    Android release" step (never written to `GITHUB_ENV`), and an `if: always()`
    step deletes the decoded keystore from `RUNNER_TEMP`.
  - `cargo-ndk` is pinned to `4.1.2 --locked`. Tag builds also require the
    repository secrets `RUSTMOTE_ANDROID_KEYSTORE_BASE64`,
    `RUSTMOTE_ANDROID_KEYSTORE_PASSWORD`, `RUSTMOTE_ANDROID_KEY_ALIAS`,
    `RUSTMOTE_ANDROID_KEY_PASSWORD`.

## 4. Security & permission-boundary audit (automated evidence)

| Checklist item | Automated coverage (all passing in `cargo test --workspace`) |
|---|---|
| Unpaired peer cannot reach control or media streams on `rustmote/session/1` | `unpaired_endpoint_is_rejected_before_any_control_stream_read` (closes without surfacing a session; no control stream read) |
| 3 wrong SPAKE2 PIN guesses trigger 60 s lockout; PIN/QR expires after 120 s | `wrong_pin_rotates_credentials_and_locks_out_after_three_failures`, `pairing_rate_limiter_locks_out_after_three_failures_for_sixty_seconds`, `qr_ticket_expiry_and_client_endpoint_binding_are_enforced`, `qr_payload_roundtrip_validation_and_expiry`, `failed_pairing_rotates_credentials_observably_and_new_pin_pairs`, `sybil_distinct_endpoints_cannot_bypass_global_window_failure_budget` |
| `PERM_VIEW_SCREEN`-only peer cannot inject input/touch/clipboard or attach a virtual display | `paired_session_enforces_permissions_control_and_datagram_separation`, `input_mode_is_permission_gated_by_live_acl`, `extended_display_governor_enforces_permission_caps_and_rate_limit`, bridge/Android permission tests |
| Peer revocation kills active session and blocks reconnection | `revocation_during_handshake_rejects_without_surfacing_session`, `active_connection_registry_prunes_after_normal_disconnect`, transport `revoke_peer` live-ACL tests |
| 600-frame H.264 stream over real QUIC datagrams with 5 % loss + FEC | `loopback_six_hundred_frame_stream_survives_five_percent_datagram_loss` (all 60 IDRs recovered, ≥ 500 P frames delivered, control stream independent) |
| Secrets DPAPI/Keystore encrypted, tamper-evident; no secret logging | `device_key_and_acl_persist_through_dpapi`, `tampered_ciphertext_is_rejected`, `concurrent_store_calls_leave_no_temp_files`, `jni_secret_store_clears_exceptions_and_scopes_local_refs`, Gradle `SecretVaultTest` (AAD binding, tamper/missing handling, key zeroization); source log grep found no secret/PIN/raw-key prints |

## 5. Phase 8 review fixes (M1–M5 + minors)

| Finding | Resolution / verification |
|---|---|
| **M1** workflow hardening (version interpolation, permissions, secret scope, SHA pins) | Version passed through `env: VERSION`; workflow-level `contents: read`, release job `contents: write`; signing secrets only on the single Android package step, no `GITHUB_ENV` propagation, decoded keystore removed by `if: always()`; all 10 third-party `uses:` references (7 actions) pinned to full commit SHAs with version comments; still zero test/clippy jobs. YAML parsed and inspected after edit. |
| **M2** tag releases must not publish debug-signed APK | `release.yml` fails before building when any `RUSTMOTE_ANDROID_KEYSTORE_*` secret is missing on a `v*` tag, decoding only inside the package step; `package-release.ps1` enforces all-or-none signing and `-RequireReleaseSigning` / `GITHUB_REF_TYPE=tag` requirement. Verified by tag-guard test (exit 1, clear error); local non-tag run still falls back to debug signing. |
| **M3** MfH264Encoder async teardown race / hw_smoke crash | `shutdown_mft()` quiesces via END_OF_STREAM → END_STREAMING → FLUSH → SET_D3D_MANAGER(null) before `ShutdownObject`; failure path reuses it; `activate` drops last; `verify-local.ps1` adds `--test-threads=1` for `hw_smoke`. Verified: serialized `hw_smoke` **3 passed / 0 failed**, exit 0, no crash. |
| **M4** `.sha256` CRLF | `Write-Checksum` writes LF-only UTF-8 (no BOM); verified byte tail `\n` with `od -c` and `sha256sum -c` **OK** for both artifacts. |
| **M5** `RustmoteImeService` manual activation docs | Updated `docs/manual-qa-checklist.md` items 1 and 3: non-system apps cannot force-activate an IME; the user must manually select **Rustmote Virtual Keyboard** via **Choose keyboard (1-tap picker)** / Android keyboard switcher; banner confirms activation; disconnect calls `switchToLastInputMethod` (tap banner if the OEM does not switch back). |
| **Minor** `timeBeginPeriod` RAII | Added `HighResTimer` guard in `tools/bench-latency/src/main.rs`; balanced begin/end on every early-return path. Release bench re-run PASS. |
| **Minor** `Assert-PlainCargo` build-dir check | Both scripts reject `CARGO_BUILD_BUILD_DIR` and `target-dir`/`build-dir` entries in repo `.cargo/config.toml` (checked before every local verification/build). |
| **Minor** numeric NDK version sort | Added `ConvertTo-NdkSortKey` in both scripts; NDK directory names are sorted by numeric version components instead of lexicographically. |
| **Minor** pinned `cargo-ndk` | Workflow installs `cargo-ndk --version 4.1.2 --locked` (matches locally tested version). |
| **Minor** `jniLibs` cleanup | `package-release.ps1` deletes stale/generated `android/app/src/main/jniLibs` before staging and in a `finally` block after APK copy; verified directory absent after packaging. |

## 6. v1 acceptance criteria status

| Criterion | Status | Evidence / remaining owner step |
|---|---|---|
| 1. Phase 0 UI gate | **PASS (inherited)** | Branch 2 locked in [phase0-nsh-spike-report.md](phase0-nsh-spike-report.md); Windows `nsh-gpu` path re-verified in `hw_render_smoke` and `rustmote-bench` (zero-copy true) |
| 2. Latency: LAN glass-to-glass < 40 ms p95; WAN < 100 ms p95; cursor separated | **PASS (internal) / MANUAL (glass-to-glass & live WAN)** | Internal composite p95 **13.20 ms**; modeled WAN p95 33.20 ms; cursor plane verified (330 cursor-pos datagrams during 1069 video frames, separate pipeline cursor datagram counter 438); high-speed-camera LAN/WAN capture pending owner (`docs/manual-qa-checklist.md` optional step) |
| 3. Multi-monitor mixed-DPI ±1 px, lazy capture, 1-tap switch, 1-window-per-monitor | **PASS (automated) / MANUAL (live mixed-DPI)** | Coordinate math, monitor-switch teardown (37.5 ms), UI multi-window logic, and VDD layout/rate-limit tests pass; test machine reports DPI scale 1.0 for all three displays and no device is attached, so live 150 % + 100 % + 200 % interaction is an owner check |
| 4. Bidirectional Vietnamese typing (EVKey/UniKey active; Zalo/Chrome/editors) | **PASS (contracts) / MANUAL (live desktop)** | IME/EVKey/IMM32/Unicode/scancode mapping unit & bridge tests pass; live `live_input` smoke could not receive focus in this background session; full live EVKey/UniKey matrix is manual QA item 1 |
| 5. Pure-app PC → Android (MediaProjection FGS, HW MediaCodec, Accessibility, virtual IME, no ADB/root) | **PASS (build/tests) / MANUAL (device consent)** | Gradle 63 tests pass; release APK builds/verifies; no ADB device connected so MediaProjection/Accessibility/IME selection taps are manual QA item 3 |
| 6. Extended Display via optional SudoVDA + ≤ 5 s crash teardown | **PASS (automated) / MANUAL (driver install + hard-kill)** | SudoVDA IOCTL ABI/layout/watchdog/manager/governor/non-installed fallback tests pass; SudoVDA is `NotInstalled` on this host; one-time UAC install + `Stop-Process -Force` reclaim test is manual QA item 2 |
| 7. Security & pairing | **PASS** | Section 4 automated audit |

**Summary:** all Phase 8 deliverables and review fixes are implemented and
locally verified. Phase 8 and the v1 plan are marked Completed with the three
human-in-the-loop QA items listed in
[manual-qa-checklist.md](manual-qa-checklist.md) handed to the owner.

## 7. Disk space & cleanup

| Point | C: free | D: free |
|---|---|---|
| Task start | 87.11 GB | 188.09 GB |
| Before cleanup (after all builds/benchmarks) | 87.10 GB | 187.97 GB |
| After cleanup | **87.10 GB** | **188.09 GB** |

Removed temporary build/log artifacts: `target/` (321 MB), `android/app/build/`
(121 MB), `android/.gradle/` (635 KB), generated `android/app/src/main/jniLibs/`
(removed automatically by `package-release.ps1`) and all temporary `target-*.log`
captures. Kept only the latest verified release artifacts in `dist/` (Windows zip
+ SHA-256, Android APK + SHA-256, 46 MB total). Shared cargo cache left intact;
`git status` clean after committing the review fixes.
