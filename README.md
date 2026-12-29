# Rustmote v1

Low-latency, bidirectional **Windows ↔ Android** remote control and **mobile as
extended secondary display**, written in Rust and Kotlin.

The Windows desktop app uses `longbridge/nsh` (`nsh-gpu` D3D12 zero-copy video
surface + Win32 IME/shortcut bridge). The Android app is a pure app (no ADB, no
root) using `MediaProjection`, hardware `MediaCodec`, `AccessibilityService`
touch/navigation and an `InputMethodService` virtual Vietnamese IME.

**Status:** v1 implementation complete (Phases 1–8). Automated local
verification is green: 292 Rust workspace tests, 63 Android JVM unit tests,
release Windows/Android builds, serialized `hw_smoke` (3/3 passing) and a 10 s
1080p hardware pipeline benchmark (internal p95 **13.2 ms**). Three interactive
checks remain for the owner by design — see
[docs/manual-qa-checklist.md](docs/manual-qa-checklist.md).

## Features

- **Mixed-DPI multi-monitor** capture with lazy per-monitor DXGI/WGC pipelines,
  GPU NV12 conversion, hardware H.264 MFT encode (NVENC/QSV, cross-adapter copy
  fallback, OpenH264 fallback), 20-byte datagram header with `stream_gen` epoch.
- **Bidirectional Vietnamese typing**: EVKey/UniKey-safe Unicode commit +
  raw scancode mode on Windows; `RustmoteImeService` virtual IME on Android.
- **QUIC transport** (`iroh` 1.7): LAN/USB RNDIS direct path, relay fallback,
  mDNS, MTU-aware packetizer, IDR Reed-Solomon FEC, AIMD bitrate control.
- **Security**: persistent Ed25519 `EndpointId`, QR/6-digit PIN SPAKE2 pairing
  with host SAS consent and 3-failure lockout, strict ACL at
  `rustmote/session/1`, live revocation, DPAPI/Keystore secret storage.
- **Extended display**: optional SudoVDA virtual monitor with 1 s keepalive,
  3 s driver watchdog, orphan sweep and crash-safe teardown; guided setup when
  the driver is absent.
- **Hardware cursor separation** from the 60 fps video stream via dedicated
  datagrams.

## Repository layout

| Path | Purpose |
|---|---|
| `crates/rustmote-core` | UI-agnostic traits, topology math, session state, IME contracts |
| `crates/rustmote-proto` | Versioned control + datagram wire schema |
| `crates/rustmote-media` | Annex-B framing, packetizer, FEC, reassembler, bitrate, MF HW decoder |
| `crates/rustmote-transport` | iroh QUIC endpoint, SPAKE2 pairing, ACL, session gate, RNDIS hints |
| `crates/rustmote-win-host` | Capture, GPU convert, HW H.264 encode, cursor, input, DPAPI, SudoVDA |
| `crates/rustmote-ui-nsh` | Windows desktop UI (`nsh`), tray, EVKey/IMM32 bridge, multi-window |
| `crates/rustmote-android-bridge` | JNI bridge + Keystore persistence for the Android app |
| `android/` | Kotlin Android app (viewer, host, virtual IME, accessibility, extended display) |
| `tools/bench-latency` | Automated pipeline benchmark harness (`rustmote-bench`) |
| `scripts/` | `verify-local.ps1`, `package-release.ps1` |
| `docs/` | [v1-verification-report.md](docs/v1-verification-report.md), [manual-qa-checklist.md](docs/manual-qa-checklist.md), [phase0-nsh-spike-report.md](docs/phase0-nsh-spike-report.md) |
| `plans/` | Implementation plan and phase notes |

## Prerequisites

- **Windows 10/11 x64** with MSVC Build Tools 2022 / Windows SDK, a GPU with a
  hardware H.264 MFT (tested Intel UHD + NVIDIA RTX 2050), and `rustup`.
  `rust-toolchain.toml` pins `stable-x86_64-pc-windows-msvc` and the Android
  Rust targets.
- **Android**: JDK 17, Android SDK (`compileSdk = 36`), NDK (28.2.13676358
  tested), `cargo-ndk`, a phone on Android 14–16 `arm64-v8a` (tested SM-G977N,
  Android 16).
- **Build rule:** always run plain `cargo` from the repo root. Never set
  `CARGO_TARGET_DIR`, `--target-dir` or `build.target-dir`.

## Build & run

Windows desktop:

```powershell
cargo build --release -p rustmote-ui-nsh
./target/release/rustmote-ui-nsh.exe
```

Android (build the JNI library first, then Gradle):

```powershell
$env:ANDROID_NDK_HOME = "$env:ANDROID_HOME\ndk\28.2.13676358"
cargo ndk -t arm64-v8a -o android/app/src/main/jniLibs build --release -p rustmote-android-bridge
cd android; ./gradlew.bat assembleRelease   # -> app/build/outputs/apk/release/app-release.apk
```

## Verification & benchmark

All tests run locally; GitHub Actions is build/release only.

```powershell
pwsh ./scripts/verify-local.ps1          # cargo test/check/clippy + ndk check + Gradle JVM tests
pwsh ./scripts/verify-local.ps1 -Hardware # + ignored HW smoke tests and benchmark (needs desktop/GPU)

# End-to-end 1080p latency benchmark (capture -> HW encode -> QUIC loopback -> reassembly -> HW decode -> nsh-gpu present)
cargo run --release -p rustmote-bench-latency -- --seconds 10 --report docs/bench-latency-v1.json
```

Measured on the dev machine (10.03 s window, 1920×1080, 1069 frames decoded and
rendered, NVIDIA H.264 MFT encode + Microsoft H264 DXVA decode, zero-copy
`nsh-gpu` import true):

| Stage | p50 | p95 |
|---|---|---|
| Capture (`capture_ms`) | 0.573 ms | 1.092 ms |
| Hardware encode (`encode_ms`) | 3.681 ms | 4.446 ms |
| QUIC loopback RTT / 2 | 0.190 ms | 0.396 ms |
| Reassembly CPU | 0.007 ms | 0.018 ms |
| Hardware decode | 3.379 ms | 6.269 ms |
| GPU present | 0.515 ms | 0.979 ms |
| **Composite internal estimate** | **8.34 ms** | **13.20 ms** |

Forced IDR 36.8 ms, lazy pipeline teardown 37.5 ms, LAN target (< 40 ms p95)
and modeled WAN target (< 100 ms p95, loopback + 40 ms RTT: 33.2 ms) both pass.
See [v1-verification-report.md](docs/v1-verification-report.md) for the full
test/benchmark/build evidence, including the manual glass-to-glass camera
procedure and live WAN checks that cannot run automatically.

## Release packaging & CI

```powershell
pwsh ./scripts/package-release.ps1 -Version 0.1.0
```

Produces in `dist/`: `rustmote-windows-x64-v0.1.0.zip` (`rustmote.exe` +
`README.md`) and `rustmote-android-arm64-v8a-v0.1.0.apk`, each with an LF-only
`.sha256` file (`sha256sum -c` compatible). Android release signing uses
`RUSTMOTE_KEYSTORE_PATH`, `RUSTMOTE_KEYSTORE_PASSWORD`, `RUSTMOTE_KEY_ALIAS`,
`RUSTMOTE_KEY_PASSWORD` when set. **`v*` tag releases require all four signing
variables (or the matching `RUSTMOTE_ANDROID_KEYSTORE_*` repository secrets) and
fail clearly if they are missing**; only manual/local non-tag builds fall back
to the debug key for sideload testing. The generated `jniLibs` staging
directory is removed after packaging.

`.github/workflows/release.yml` runs on `v*` tags or manual `workflow_dispatch`:
it builds the Windows zip on `windows-latest`, the Android arm64-v8a APK on
`windows-latest` (JDK 17 + SDK/NDK 28.2.13676358 + pinned cargo-ndk 4.1.2),
uploads both as artifacts, and on tags publishes a GitHub Release. Workflow
permissions default to `contents: read`, with `contents: write` granted only to
the publish job; third-party actions are pinned to full commit SHAs. It
contains **no test, clippy or other verification steps** — all checks are
local. Tag builds require the repository secrets
`RUSTMOTE_ANDROID_KEYSTORE_BASE64`, `RUSTMOTE_ANDROID_KEYSTORE_PASSWORD`,
`RUSTMOTE_ANDROID_KEY_ALIAS`, `RUSTMOTE_ANDROID_KEY_PASSWORD`; the decoded
keystore is scoped to the single package step and removed in an `if: always()`
cleanup step.

## Manual QA pending for the owner

Automated coverage cannot perform human consent or third-party desktop IME
verification. Follow [docs/manual-qa-checklist.md](docs/manual-qa-checklist.md):

1. Live EVKey/UniKey desktop typing matrix (Android → Windows and Windows →
   Android into Zalo/Chrome/editors, raw scancodes, stuck-key release).
2. One-time UAC SudoVDA driver install + hard-kill watchdog test
   (`Stop-Process -Id <pid> -Force`; virtual monitor removed in ≤ 5 s).
3. Manual Android MediaProjection / Accessibility / IME consent taps on
   `SM-G977N`.

## Known limitations

- Glass-to-glass latency and live 4G/5G WAN measurements need a high-speed
  camera / real network and are checklist items; the benchmark measures internal
  telemetry and a modeled WAN delay.
- System audio is deferred to v1.1 (wire kind `5` reserved).
- SudoVDA is community-signed and opt-in; standard-user Windows sessions only
  (no elevated UI automation in v1).
- `hw_smoke` is an `#[ignore]` live-desktop/GPU test and must run serialized
  (`--test-threads=1`); `live_input` requires an interactive foreground desktop
  (it cannot focus its test window in a background worker session).
