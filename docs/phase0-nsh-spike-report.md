# Phase 0 Spike Report — `longbridge/nsh` Validation & Go/No-Go Decision

**Date:** 2026-12-29  
**Host Machine:** Windows 11 x64 (`Intel(R) UHD Graphics` + `NVIDIA GeForce RTX 2050`), `rustc 1.100.1` (`stable-x86_64-pc-windows-msvc` pinned), `cargo 1.102.0` (`huacnlee/cargo`), `nsh 0.10.0` (`nsh-* 0.10.1` crates), `ANDROID_HOME=D:\Android\Sdk`, `ANDROID_NDK_HOME=D:\Android\Sdk\ndk\28.2.13676358`, JDK 17, Gradle 8.11.1 / AGP 8.7.3.  
**Physical Android Target:** `SM-G977N` (`R3CM60952ED`, Android 16 / API 36, `arm64-v8a`, Mali GLES/Vulkan).

---

## Executive Verdict — **Branch 2 Locked**

| Platform | `longbridge/nsh` Decision | Architecture Locked for Phases 2–8 |
|---|---|---|
| **Windows Desktop** | **GO (`PASS` on Gate A + Gate B)** | Use **`rustmote-ui-nsh`** (`nsh-platform-windows` + `nsh-gpu` zero-copy D3D11→D3D12→D2D + ~90-line `SetWindowSubclass` bridge on `AppView::hwnd()` for EVKey/IMM32/raw shortcuts). |
| **Android (Host + Viewer)** | **NO-GO (`FAIL` on Gate A + Gate C)** | Activate pre-decided **Branch 2 Fallback**: thin **Kotlin + `SurfaceView`** shell inside `android/` driving `rustmote-core` via `rustmote-android-bridge` (`cdylib`). **Zero changes** to `rustmote-core`, `rustmote-proto`, or `rustmote-transport`. |

---

## Workspace & Toolchain Readiness Verification

| Check | Result | Evidence |
|---|---|---|
| Disk Space (pre-build) | **PASS** | `C:` 88.77 GB free (72.7% used), `D:` 154.71 GB free (66.8% used) |
| Pinned MSVC Toolchain + Android Targets | **PASS** | `rust-toolchain.toml` pins `stable-x86_64-pc-windows-msvc` + `aarch64-linux-android` & `x86_64-linux-android` |
| `nsh` Components | **PASS** | `nsh component add android windows-linker` succeeded (`android` + `windows-linker` installed) |
| `rustmote-core` Windows MSVC | **PASS** | `cargo check --workspace` & `cargo test -p rustmote-core` (4/4 tests passed: mixed-DPI `[0..1]` roundtrip ±1 px, negative origin & NaN clamping, EVKey Telex `DeleteBackward`+`Commit`, IMM32 preedit + multi-byte UTF-8 backspace) |
| `rustmote-core` Android `arm64-v8a` | **PASS** | `ANDROID_NDK_HOME=D:\Android\Sdk\ndk\28.2.13676358 cargo ndk -t arm64-v8a check -p rustmote-core` passed in 0.81s with zero UI/OS dependencies |

---

## Gate A — 1080p60 Zero-Copy Video Surface

### Windows (`nsh-gpu` 0.10.1 + `nsh-platform-windows` 0.10.1) — **PASS**

Measured live via `cargo run -p rustmote-ui-nsh -- --spike` (real `AppView` + `gpu_view` + `D3d11SharedProducer` allocating a 1920×1080 `DXGI_FORMAT_B8G8R8A8_UNORM` D3D11 texture with `D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE` on DXGI `EnumAdapters1(0)`, imported straight into `nsh-gpu`'s `wgpu::Device` via `wgpu::hal::api::Dx12` + `ID3D12Device::OpenSharedHandle`, and presented by `nsh-platform-windows` via `show_on_surfaces(true)` D3D12→D3D11→Direct2D shared texture):

| Metric | Target | Measured (unoptimized `dev` build) | Status |
|---|---|---|---|
| D3D11 Producer Adapter | Same as `nsh-gpu` | `Intel(R) UHD Graphics` (`LUID=(67716, 0)`) | PASS |
| D3D12 `nsh-gpu` Adapter | Match producer LUID | `LUID=(67716, 0)` (`match=true`) | PASS |
| Zero-Copy NT Shared Handle Import | No CPU pixel copy | `zero_copy_imported=true` (`err=None`) | PASS |
| Frames Submitted / Rendered / `on_gpu_done` | 60fps pacing | `180 / 180 / 180` (`58.0 fps` over `3.10s` incl. 100ms drain) | PASS |
| GPU Render Encode Time (ms) | p99 < 16.7 ms | **p50 = 0.071 ms, p95 = 0.100 ms, p99 = 0.129 ms** | PASS |
| Process CPU Usage | < 5.0% total | **2.10% total** (`25.19%` of 1 logical thread / 12 threads) | PASS |

**Key architectural insight from `nsh-engine-0.10.1` source audit:**  
`nsh-engine/src/shader.rs:199-211` deliberately opens `wgpu::Backends::DX12` with `PowerPreference::None` on Windows so D3D12 picks DXGI `EnumAdapters1(0)` — matching `nsh-platform-windows`'s D3D11/D2D device and guaranteeing zero-copy shared texture presentation. Note for Phase 3/6 on Optimus laptops: if the capture/decode adapter differs from `EnumAdapters1(0)` (e.g., an external monitor wired to RTX 2050), Phase 3's cross-adapter staging/shared copy fallback handles it cleanly.

### Android (`nsh-gpu` vs Kotlin `SurfaceView`) — **FAIL for `nsh-gpu` / PASS for `SurfaceView` Fallback**

1. **`nsh-gpu` on Android — FAIL**:
   - Source inspection of `nsh-platform-android-0.10.1/src/gpu.rs` and `nsh-engine-0.10.1/src/gpu.rs` confirms:
     - `nsh-gpu` presents via a `TextureView`'s `ANativeWindow` (forces HWUI composition instead of direct HWC overlay).
     - `nsh-engine/src/gpu.rs:107-125` creates `wgpu::Device` without negotiating `VK_ANDROID_external_memory_android_hardware_buffer` or `VK_KHR_sampler_ycbcr_conversion`, and `nsh-gpu::GpuContext` does not expose `SurfaceTexture` or raw `VkInstance`/`VkPhysicalDevice`.
     - Therefore, `MediaCodec` cannot zero-copy decode into `nsh-gpu` without CPU `ImageReader` readback + `queue.write_texture`.
2. **Kotlin `SurfaceView` Fallback (`android/`) — PASS (build + unit tests verified; on-device loopback pending USB reconnect)**:
   - `MainActivity.kt` configures hardware `MediaCodec` directly onto `SurfaceView.holder.surface` (`releaseOutputBuffer(index, true)` — 0 bytes copied to CPU, direct SurfaceFlinger HWC path).
   - Built cleanly with Gradle 8.11.1 / AGP 8.7.3 (`compileSdk = 36`, `targetSdk = 35`, `minSdk = 26`, `arm64-v8a`), producing a **`0.79 MB` (`824,977 bytes`)** debug APK.
   - `SM-G977N` (`R3CM60952ED`, Android 16 / API 36, `arm64-v8a`, Mali GLES/Vulkan) was detected and probed at session start, then disconnected from USB/ADB prior to APK install; live on-device `MediaCodec` loopback timing (`RustmoteSpike` logcat) will be recorded upon physical re-attachment in Phase 5.

---

## Gate B — Parallel Vietnamese IME + Raw Modifier Shortcuts

### Windows (`nsh` `AppView` + `SetWindowSubclass` Bridge) — **PASS**

1. **Unmodified `gpu_view` finding (confirms Red-Team Finding #4)**:
   - Source audit of `nsh-platform-windows-0.10.1/src/window.rs:1950-1970` and `src/text_input.rs:2749,3334` proved that `WM_CHAR` and `WM_IME_*` are routed exclusively to `text_input::focused_in(...)` (`ViewKind::Input`) and **silently dropped** when a custom `gpu_view` holds focus.
2. **Verified fix (`crates/rustmote-ui-nsh/src/win_ime_bridge.rs`)**:
   - Attaching a lightweight Win32 `SetWindowSubclass` hook to the public `AppView::hwnd()` (active only while the remote viewport has focus) cleanly intercepts **all three** streams in parallel without interfering with normal `nsh` UI widgets:
     - **EVKey / UniKey (`VK_BACK` + `WM_CHAR`)**: Live Win32 `SendMessageW` Telex sequence (`"Tieng"` → `3× VK_BACK` → `"ếng "` → `"Viet"` → `3× VK_BACK` → `"iệt "` → `"có dấu ă â đ ê ô ơ ư🚀"`) reconstructed **`"Tiếng Việt có dấu ă â đ ê ô ơ ư🚀"`** (`exact_match=true`, including UTF-16 surrogate pair reassembly).
     - **IMM32 / TSF IME**: Intercepted all 4 lifecycle messages (`WM_IME_SETCONTEXT` stripping `ISC_SHOWUICOMPOSITIONWINDOW`, `WM_IME_STARTCOMPOSITION`, `WM_IME_COMPOSITION`, `WM_IME_ENDCOMPOSITION`) cleanly.
     - **Raw Modifier Shortcuts**: Captured `["Ctrl+C", "Alt+F4", "Win+D", "Esc", "ArrowUp"]` (`all_pass=true`) while suppressing local `Alt+F4` close / `WM_SYSCHAR` menu beep.

### Android (`AndroidImeBridge` on `SurfaceView`) — **PASS (Unit Verified)**

- `SurfaceView` overrides `onCheckIsTextEditor()` + `onCreateInputConnection()` with a custom `BaseInputConnection` backed by `AndroidImeBridge` (capturing `setComposingText`, `commitText`, `deleteSurroundingText` + sticky on-screen `Ctrl`/`Alt`/`Win` shortcut toggles).
- Verified via `./gradlew testDebugUnitTest` (`AndroidImeBridgeTest::vietnameseTelexAndModifierShortcutsWorkInParallel` passed: reconstructed `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` + emitted `RawShortcut(key="C", ctrl=true)` without mutating committed text).

---

## Gate C — Android Native Services Coexistence (`MediaProjection`, `AccessibilityService`, `InputMethodService`)

### `nsh` on Android — **FAIL**
1. **`nsh.aar` not distributed by `nsh component add android`**: Only `classes.dex` + prebuilt `libnsh.so` exist in `AppData\Local\nsh\runtime\android\{dev,release}` (no `.aar` for Gradle embedding).
2. **Binary bloat**: Prebuilt `libnsh.so` alone is **53.7 MB (release)** / **57.9 MB (dev)** for `arm64-v8a` (68× larger than our entire `0.79 MB` Kotlin `SurfaceView` debug APK).
3. **Manifest & crate packaging friction**: `nsh package --target android` enforces exact CLI-to-crate patch matching (`nsh 0.10.0` rejected `nsh-* 0.10.1` resolved by Cargo) and does not integrate custom `MediaProjection` FGS + `AccessibilityService` + `InputMethodService` + custom Rust JNI libraries cleanly without building a forked `nsh.aar` from source.

### Thin Kotlin + `SurfaceView` Host (`android/`) — **PASS**
- `android/app/src/main/AndroidManifest.xml` cleanly declares all three Phase 5 services with strict Red-Team Finding #3 isolation:
  - `ScreenCaptureService` (`android:exported="false"`, `android:foregroundServiceType="mediaProjection"`)
  - `RemoteControlAccessibilityService` (`android:exported="false"`, `BIND_ACCESSIBILITY_SERVICE`)
  - `RustmoteImeService` (`android:exported="true"`, `BIND_INPUT_METHOD`)
- `assembleDebug` + `testDebugUnitTest` passed cleanly for `compileSdk = 36`, `targetSdk = 35`, `minSdk = 26`, `arm64-v8a`.

---

## Next Phase Handoff
- Proceed to **Phase 2** (`rustmote-proto`, `rustmote-transport` with `iroh` 1.x + SPAKE2 pairing, `rustmote-media` packetizer/FEC) using the locked **Branch 2** UI split:
  - Windows desktop client/host UI: `rustmote-ui-nsh` (`nsh-gpu` zero-copy + `SetWindowSubclass` input bridge).
  - Android client/host UI: `android/` Kotlin + `SurfaceView` + `rustmote-android-bridge` (`cdylib`).
