---
phase: 3
title: "Phase 3: Windows Host — Multi-Monitor Capture, Zero-Copy HW Encode & Cursor Separation"
status: completed
priority: P1
effort: "5-6d"
dependencies: [1, 2]
---

# Phase 3: Windows Host — Multi-Monitor Capture, Zero-Copy HW Encode & Cursor Separation

## Goal
Implement the Windows host capture and hardware encoding pipeline in `rustmote-win-host`: multi-monitor topology discovery (including mixed-DPI and hybrid-GPU Optimus laptops), lazy per-monitor zero-copy DXGI/WGC capture, separated hardware cursor datagrams, and low-latency zero-B-frame Media Foundation HW H.264 encoding (NVENC/QSV/AMF + software fallback).

## Requirements
- **Multi-Monitor Topology (`MonitorProvider`)**:
  - Enumerate all active displays with stable `MonitorId`, physical pixel `bounds` (`RECT` in virtual desktop space, supporting negative coordinates), per-monitor DPI scale (`GetDpiForMonitor` under `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`), exact refresh rate (`QueryDisplayConfig`), `is_primary`, and `is_virtual` (detected via adapter/driver description for Phase 7 VDD seamless integration).
  - Watch `WM_DISPLAYCHANGE` / `DXGI` factory staleness to broadcast updated `DisplayTopology` immediately on monitor plug/unplug, DPI change, or virtual monitor mount.
- **Zero-Copy Capture (Optimus / Multi-Adapter Safe)**:
  - Primary capture: **DXGI Desktop Duplication (`IDXGIOutput1::DuplicateOutput`)** creating an `ID3D11Device` on the **exact `IDXGIAdapter1` that owns the target `IDXGIOutput`** (essential on dual-GPU laptops like Intel UHD + RTX 2050 where the internal panel is owned by Intel and external HDMI/USB-C outputs may be owned by NVIDIA).
  - Fallback capture: **Windows.Graphics.Capture (`WGC`)** when DXGI duplication fails (e.g., hybrid adapter edge cases, remote sessions, or elevated secure-desktop quirks).
  - Keep frames strictly on GPU (`ID3D11Texture2D`), reading DXGI dirty/moved rects when available and skipping redundant encodes on completely static frames (while sending periodic refresh frames if needed).
- **Lazy Per-Monitor Capture/Encode**:
  - Maintain a `HashMap<MonitorId, MonitorPipelineHandle>`.
  - Spawn capture + encoder threads **only** for monitors currently subscribed by >=1 authenticated viewer.
  - When a mobile client switches from Monitor 1 to Monitor 2 (or disconnects), immediately tear down the unviewed monitor's capture/encode pipeline (<100 ms) to keep GPU/power idle.
- **Hardware Cursor Separation**:
  - Extract pointer state from `DXGI_OUTDUPL_FRAME_INFO` (`PointerPosition`, `PointerShapeBufferSize`) and `IDXGIOutputDuplication::GetFramePointerShape`.
  - Hash cursor RGBA/monochrome/masked bitmaps (BLAKE3); send `CursorShape` only on shape-hash change (cached on client) and send tiny `CursorPos` datagrams (`monitor_id`, normalized `u`, `v`, `visible`, `shape_hash`) immediately at native display refresh rate, decoupled from video encode latency.
- **Zero-Copy Hardware H.264 Encoding**:
  - Color conversion: `ID3D11VideoProcessor` converts captured `BGRA8` → `NV12` directly on the GPU (zero CPU pixel copy).
  - Encoder: **Windows Media Foundation Async Hardware MFT** (`MFTEnumEx` with `MFT_ENUM_FLAG_HARDWARE | MFT_ENUM_FLAG_ASYNCMFT`), automatically selecting the GPU-native H.264 encoder (NVENC on RTX 2050, Intel QSV on UHD Graphics, AMD AMF on Radeon) bound to the D3D11 device via `IMFDXGIDeviceManager` (`MFT_MESSAGE_SET_D3D_MANAGER`).
  - Low-latency tuning:
    - H.264 High/Baseline profile, `CODECAPI_AVLowLatencyMode = VARIANT_TRUE`, `CODECAPI_AVEncMPVDefaultBPictureCount = 0` (strictly **0 B-frames**), `CODECAPI_AVEncCommonRateControlMode = eAVEncCommonRateControlMode_LowDelayVBR` (or CBR fallback), `CODECAPI_AVEncCommonMaxBitRate` & `AVEncCommonMeanBitRate` dynamically updated from Phase 2 `BitrateHint`.
    - Instant IDR on demand via `CODECAPI_AVEncVideoForceKeyFrame = 1` when `PliRequest` arrives or a new viewer subscribes.
  - **Software fallback**: `openh264` (CPU NV12 readback only as last resort when no HW MFT initializes, e.g., headless VM or broken driver), logging a clear telemetry flag (`encoder_kind = Software`).
- **Desktop Switch & Resilience**:
  - Handle `DXGI_ERROR_ACCESS_LOST` (UAC prompt, `Ctrl+Alt+Del`, resolution/DPI change, monitor sleep) by cleanly releasing and re-acquiring `IDXGIOutputDuplication` with exponential backoff (50ms → 500ms) while keeping the QUIC session alive and notifying viewers of temporary secure-desktop state.

## Files to Create / Modify
- Create: `crates/rustmote-win-host/Cargo.toml` (dependencies: `windows` v0.62+ with `Win32_Graphics_Direct3D11`, `Win32_Graphics_Dxgi`, `Win32_Media_MediaFoundation`, `Win32_UI_HiDpi`, `Win32_Graphics_Gdi`, `Win32_System_Com`, `Graphics_Capture`; `rustmote-core`, `rustmote-proto`, `rustmote-media`, `blake3`, `tracing`)
- Create: `crates/rustmote-win-host/src/lib.rs`
- Create: `crates/rustmote-win-host/src/monitors.rs` (`MonitorProvider` + `DisplayTopology` + DPI/refresh query + hotplug watcher)
- Create: `crates/rustmote-win-host/src/capture/dxgi.rs` (multi-adapter DXGI Desktop Duplication + cursor extraction)
- Create: `crates/rustmote-win-host/src/capture/wgc.rs` (Windows.Graphics.Capture fallback)
- Create: `crates/rustmote-win-host/src/encode/mf_h264.rs` (D3D11 VideoProcessor BGRA→NV12 + Media Foundation Async HW MFT + dynamic bitrate + forced IDR)
- Create: `crates/rustmote-win-host/src/encode/sw_fallback.rs` (`openh264` fallback)
- Create: `crates/rustmote-win-host/src/pipeline.rs` (lazy per-monitor pipeline manager bridging capture → encode → `rustmote-media` packetizer → `rustmote-transport`)
- Modify: `Cargo.toml` (add `crates/rustmote-win-host` under Windows target)

## Implementation Steps
1. **Implement `monitors.rs` (`MonitorProvider`)**:
   - Call `SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2)` once at host init.
   - Combine `EnumDisplayMonitors`, `GetMonitorInfoW`, `GetDpiForMonitor`, and `QueryDisplayConfig` to build accurate `Vec<MonitorInfo>` (including mixed-DPI e.g. 150% + 100% and negative-offset left monitors).
   - Map each `HMONITOR` / device name (`\\.\DISPLAYn`) to its owning `(IDXGIAdapter1, IDXGIOutput1)`.
2. **Implement DXGI Desktop Duplication + Hardware Cursor Extraction (`capture/dxgi.rs`)**:
   - Create D3D11 device on the monitor's owning adapter with `D3D11_CREATE_DEVICE_BGRA_SUPPORT | D3D11_CREATE_DEVICE_VIDEO_SUPPORT` and enable multithread protection (`ID3D11Multithread::SetMultithreadProtected(true)`).
   - Acquire frames via `AcquireNextFrame(16ms)`, extract cursor position/shape independently of desktop pixel updates (so cursor moves even when desktop pixels are idle), and emit `CursorPos` / `CursorShape` immediately.
   - Implement clean `DXGI_ERROR_ACCESS_LOST` recovery loop and WGC fallback (`capture/wgc.rs`).
3. **Implement Zero-Copy GPU NV12 + Media Foundation Async HW H.264 MFT (`encode/mf_h264.rs`)**:
   - Configure `ID3D11VideoContext` + `ID3D11VideoProcessor` to convert `DXGI_FORMAT_B8G8R8A8_UNORM` → `DXGI_FORMAT_NV12` on the same D3D11 device (handling optional downscaling if viewer requests `max_width`/`max_height`).
   - Bind `IMFDXGIDeviceManager` to the HW H.264 Async MFT (`MF_TRANSFORM_ASYNC_UNLOCK = 1`), configure 0 B-frames + `AVLowLatencyMode`, and drive `METransformNeedInput` / `METransformHaveOutput` event loop on a dedicated high-priority thread (`AvSetMmThreadCharacteristicsW("Pro Audio")` or `"Games"`).
   - Wire `force_keyframe()` (on `PliRequest` / monitor switch) and `set_bitrate_kbps()` (on `BitrateHint`).
   - Add `openh264` fallback (`encode/sw_fallback.rs`) for systems without a working HW MFT.
4. **Implement Lazy Per-Monitor Pipeline Manager (`pipeline.rs`)**:
   - Track viewer subscriptions per `MonitorId`; start pipeline lazily on first subscriber, stop & drop D3D11/MFT resources when subscriber count hits 0.
   - Attach monotonic `capture_ts_us` to every frame and log p50/p95/p99 `capture_ms` and `encode_ms`.
5. **Local Hardware Verification on Dev Machine**:
   - Run local test binary/harness on this Windows 11 laptop (Intel UHD + RTX 2050) capturing primary display at 1080p60 for 10 seconds, verifying zero-copy NV12→HW MFT encode (`encode_ms < 8ms` p95, Annex-B SPS/PPS+IDR valid, 0 B-frames, forced IDR within 1 frame of trigger, clean lazy teardown with 0 leaked D3D11/COM objects).

## Todo
- [x] Implement `MonitorProvider` with per-monitor DPI, exact bounds, refresh rate, and hotplug watcher
- [x] Implement multi-adapter DXGI Desktop Duplication + hardware cursor extraction + `DXGI_ERROR_ACCESS_LOST` recovery
- [x] Implement WGC fallback capture module
- [x] Implement GPU `ID3D11VideoProcessor` BGRA→NV12 + Media Foundation Async HW H.264 MFT (0 B-frames, low-latency, dynamic bitrate, forced IDR) + `openh264` fallback
- [x] Implement lazy per-monitor `PipelineManager` with subscriber refcounting
- [x] Run local Windows 11 hardware capture/encode benchmark & leak check

## Verification
- `cargo test -p rustmote-win-host` passes unit tests (topology sorting, mixed-DPI bounds math, cursor hash dedup, lazy refcount lifecycle).
- Local hardware smoke test on Intel UHD / RTX 2050 verifies 1080p60 HW H.264 output with `encode_ms` p95 < 8 ms, 0 B-frames (verified via Annex-B slice header / `ffprobe`), and immediate pipeline teardown on unsubscribe.

## Success Criteria
- Capture + HW encode latency (`capture_ms + encode_ms`) p95 <= 10 ms at 1080p60 on the local Intel UHD / RTX 2050 machine.
- Multi-monitor lazy capture runs zero idle encoders for unviewed monitors and switches monitors cleanly with an immediate IDR keyframe (< 50 ms switch time).
- Hardware cursor updates flow independently via datagrams with shape-hash caching.
- `DXGI_ERROR_ACCESS_LOST` (resolution change / UAC) recovers automatically without terminating the QUIC session.

## Risk Assessment
- **High — Cross-adapter Optimus mismatch (Intel DXGI capture + NVIDIA NVENC / SudoVDA virtual adapter)** *(Red-Team Finding #6)*: On laptops where the built-in display is wired to Intel UHD, DXGI duplication runs on Intel's `ID3D11Device`, while an IddCx virtual display (Phase 7) may bind to Intel, NVIDIA, or a non-HW-MFT adapter. *Design rule*: Default to the **capture adapter's own HW MFT** (QSV on Intel-owned monitors, NVENC on NVIDIA-owned monitors); if the capture adapter lacks a HW H.264 MFT, perform a GPU-side cross-adapter shared texture copy (`D3D11_RESOURCE_MISC_SHARED_NTHANDLE`) onto a hardware-MFT adapter before ever falling back to CPU `openh264`. Increment `stream_gen` on every resolution/mode reconfiguration so clients discard stale pre-resize datagrams cleanly.
- **High — Odd-width/height monitors or DPI scaling**: H.264 NV12 requires even dimensions (`width % 2 == 0`, `height % 2 == 0`). *Mitigation*: Crop/pad 1px in `ID3D11VideoProcessor` output rect so encoder input is always even while keeping logical `MonitorInfo.bounds_px` exact for cursor math.
- **Medium — UAC / Secure Desktop elevation**: A non-elevated host process cannot capture the UAC Secure Desktop (Winlogon desktop) or inject input into elevated windows (UIPI). *Mitigation*: Document clearly in v1 that normal user-mode launch handles non-elevated apps and gracefully pauses during UAC prompts; optional elevated Windows Service (`uiAccess` / LocalSystem helper) is scoped cleanly as a documented v1.1 enhancement or opt-in admin launch.

## Completion Notes (2026-12-29)

**Status**: Completed.

### Implemented (`crates/rustmote-win-host`, new Windows-only workspace crate)
- **`monitors.rs`**: `WinMonitorProvider` (`MonitorProvider`) combining `EnumDisplayMonitors`/`GetMonitorInfoW`, `GetDpiForMonitor` under `PER_MONITOR_AWARE_V2`, and `QueryDisplayConfig` (friendly name, exact refresh mHz, adapter LUID, indirect-display output technology). Stable `MonitorId` from `\\.\DISPLAYn`, deterministic primary/origin sort, `is_virtual` via adapter description + indirect output, 500 ms hotplug watcher that bumps `DisplayTopology.generation` and calls subscribers, `MonitorBinding` for DXGI/WGC, plus `proto_monitors()` / `control_topology()` wire helpers.
- **`capture/dxgi.rs`**: adapter-matched D3D11 device (`BGRA_SUPPORT|VIDEO_SUPPORT`, `SetMultithreadProtected`), `IDXGIOutput1::DuplicateOutput`, `AcquireNextFrame` desktop-change detection, BLAKE3 hardware cursor shape extraction (`GetFramePointerShape`), rotation-safe upright size, `ACCESS_LOST`/device-lost → `AccessLost`, frame release/Drop. DXGI output-relative pointer positions are converted to virtual-desktop hotspot coordinates (desktop origin + bitmap top-left + active hotspot); `LastMouseUpdateTime == 0` shape-only frames preserve last position/visibility and never jump to `(0, 0)`.
- **`capture/wgc.rs`**: Windows.Graphics.Capture fallback (`IGraphicsCaptureItemInterop::CreateForMonitor` + `Direct3D11CaptureFramePool::CreateFreeThreaded`) on the monitor binding's adapter LUID, DXGI surface extraction, item `Closed` event, `ContentSize` change → frame-pool `Recreate` + `ModeChanged`, propagated access-lost errors, cursor capture disabled with `GetCursorInfo` pointer stream including pointer-only frames on a static desktop. Verified live by `wgc_fallback_captures_frame`.
- **`gpu.rs`**: `GpuDevice` per adapter/LUID, `Nv12Converter` (`ID3D11VideoProcessor` BGRA→NV12, `BIND_RENDER_TARGET|BIND_VIDEO_ENCODER` fallback, 3-slot pool, keyed-mutex shared textures owned/closed by `Nv12Output::Drop`), raw keyed-mutex acquire checking `WAIT_TIMEOUT`/`WAIT_ABANDONED`, `CrossAdapterBridge` (`OpenSharedResource1`, local NV12 reuse for idle/PLI), `BgraReadback` (validated map, RAII unmap, caller buffer reuse), `scaled_even_dimensions()`.
- **`encode/mf_h264.rs`**: async HW H.264 MFT enumeration with owned `IMFActivate` transfer (no COM ref leak), LUID-safe selection via `MFT_ENUM_ADAPTER_LUID`, `MF_TRANSFORM_ASYNC_UNLOCK` + `MF_LOW_LATENCY`, `IMFDXGIDeviceManager`, `MF_MT_FRAME_SIZE` packed as `(width << 32) | height`, input/output negotiation, `ICodecAPI` low-latency/0-B-frames/bitrate/GOP tuning, `MFCreateDXGISurfaceBuffer` NV12 input (QSV), NeedInput credits + one `ProcessOutput` per HaveOutput event, async Intel QSV stream-change renegotiation (wait for the next output event), forced IDR, dynamic bitrate, `ShutdownObject` on teardown and configure-failure paths, Annex-B/AVCC normalization.
- **`encode/sw_fallback.rs`**: OpenH264 CPU encoder (`ScreenContentRealTime`, bitrate mode, skip frames) from GPU BGRA staging readback + CPU BGRA→I420 scaling; forced IDR and bitrate rebuild; unit test verifies SPS/PPS+IDR.
- **`encode/mod.rs`**: `normalize_access_unit`, `access_unit_has_vcl`, H.264 `parse_sps_dimensions` (profile/chroma/scaling-list/cropping aware), `h264_slice_types`/`contains_b_slice`; SPS/PPS injection is delegated to `rustmote-media::VideoPacketizer` (`observe_access_unit` for parameter-set-only samples).
- **`cursor.rs`**: versioned `CursorShape` payload codec (validated hotspot/dimensions/bitmap length), BLAKE3 32-bit shape hash dedup, MTU-sized `CursorShape` chunking (`chunk_idx`/`chunk_count`), `CursorShape` only on hash change, 8-byte `CursorPosPayload` datagrams, epoch resend, `resend_current` for late-joining viewers.
- **`pipeline.rs`**: `PipelineCoordinator` state machine + `PipelineHost` trait (testable lifecycle), `PipelineManager` with lazy `SubscriptionTable` refcounts, join-before-epoch bump for `set_selection`/topology/unsubscribe, binding resolved before teardown, shutdown clears subscriptions under the lifecycle lock (no topology orphan), `ACCESS_LOST` retries DXGI (never permanently degrades to WGC), VCL-only in-flight slot release with stale-slot expiry, frame dropped before `ReleaseFrame`, live MTU refresh per send, cursor resend on new subscriber, `Restarted` encoded dimensions, `SessionDatagrams` bridge, exponential backoff 50→500 ms, events and latency telemetry.

### Optimus findings on local machine (Intel UHD + RTX 2050)
- Primary `\\.\DISPLAY1` (1920x1080@144 Hz) resolves to Intel adapter LUID `0x10884`; the pipeline selects the same-adapter MFT `Intel® Quick Sync Video H.264 Encoder MFT`.
- Cross-adapter shared-handle probing (even plain BGRA/NV12 `SHARED_NTHANDLE`) from Intel to RTX 2050 fails with `E_INVALIDARG` (`OpenSharedResource1`) while same-device open succeeds; this laptop/driver does not expose cross-adapter sharing. `CrossAdapterBridge` is feature-detected and skipped gracefully, so the host uses the capture adapter's own HW MFT or OpenH264 fallback. Cross-adapter GPU copy could not be validated end-to-end here.
- `MFTEnumEx` exposes `Microsoft AVC DX12 Encoder` on the RTX 2050 LUID (in addition to QSV on Intel).

### Code review fixes (Gemini review, 2026-12-29)
- All 3 Blockers, 5 Majors and 4 Minors addressed: `MF_MT_FRAME_SIZE` width/height order + SPS dimension check; MTU-chunked `CursorShape` datagrams with sink MTU enforcement; DXGI virtual-desktop hotspot coordinates + shape-only update guard; COM activation ownership/shutdown on failure; cross-adapter local-texture reuse, keyed-mutex `WAIT_*` checks and NT handle ownership; VCL-only in-flight metadata release with stale-slot expiry; lifecycle join/epoch/shutdown races; DXGI retry on `ACCESS_LOST` + adapter-matched WGC with closed/content-size/static-cursor handling; frame drop before `ReleaseFrame`; validated RAII BGRA readback with buffer reuse; live MTU refresh, late-joiner cursor resend and encoded `Restarted` dimensions; dead COM hash-path code, duplicate SPS/PPS cache and unreferenced APIs removed.
- Regression coverage added: SPS 1920x1080/cropped/portrait parsing; 32×32 ARGB cursor fragmentation/reassembly and single-chunk monochrome; secondary/negative-coordinate DXGI pointer mapping and `LastMouseUpdateTime == 0`; deterministic epoch-race tests for `set_selection`/unsubscribe/topology; shutdown vs topology callback; missing-binding `set_selection`; live sink MTU refresh; `ACCESS_LOST` source policy; parameter-set-only output not consuming metadata; stale in-flight expiry; WGC error mapping.

### Verification evidence
- `cargo test --workspace` (Windows MSVC, plain `cargo`): **113 passed, 0 failed, 3 ignored** (hardware smoke tests).
  - `rustmote-win-host` lib: **45 tests** (topology sort/mixed-DPI/refresh, virtual detection, cursor hash/dedup/epoch/chunking/validation, SPS dimension parser, Annex-B normalization, VCL classification, B-slice parser, DXGI pointer mapping/shape-only guard, WGC error mapping, IdleGate, SubscriptionTable lifecycle, coordinator race/lifecycle tests, stale in-flight expiry, live MTU refresh, OPEN_SOURCE AccessLost policy, scaled dims, OpenH264 keyframe, oriented DXGI size).
  - Existing: core 13, proto 12, media 24, transport 18, ui-nsh 1.
- `cargo check --workspace --all-targets`: clean (0 warnings).
- Hardware smoke (release, `cargo test --release -p rustmote-win-host --test hw_smoke -- --ignored --nocapture`):
  - DXGI + Intel QSV, 1920x1080, 10 s animation + moving cursor: **687 captured / 686 encoded**, 4 IDR + 682 P, **587 pointer-only frames skipped**, 2038 cursor datagrams (674 pos / 1364 shape chunks; every datagram ≤ 1150 B, MemorySink rejected 0, chunk reassembly + BLAKE3 dedup verified).
  - **capture_ms p50 0.934 / p95 1.446 / p99 1.725 ms; encode_ms p50 6.204 / p95 7.468 / p99 9.338 ms**; capture+encode p95 8.91 ms ≤ 10 ms; encode p95 7.47 ms < 8 ms.
  - First IDR NAL types `[AUD(9), SPS(7), PPS(8), SEI(6), IDR(5)]`, 116,569 bytes, **parsed SPS dimensions 1920×1080**; slice_type histogram `{I:4, P:682}` → **0 B-slices**.
  - Forced IDR latency **10.45 ms**; `set_selection` 1280x720 bumped `stream_gen` 1→2 with IDR as first new-stream frame and `Restarted` reporting encoded 1280×720; second-viewer refcount test kept the pipeline alive; lazy teardown **31.91 ms** (< 100 ms), 0 active pipelines.
  - `wgc_fallback_captures_frame`: WGC frame 1920x1080 on the binding's Intel adapter, pointer state reported.
  - `optimus_cross_adapter_nvenc_smoke`: capability-checked skip on this driver (see Optimus findings).
- Note: debug-profile benchmark is slower because Reed-Solomon FEC packetization of the ~116 KB IDR is unoptimized and runs on the pipeline thread; release meets all latency targets. Debug `cargo test --workspace` (non-ignored tests) is green.

### BloodDesk-grounded scope
- Kept: bounded in-flight frame slots, dirty-frame gating via `LastPresentTime`/`AccumulatedFrames` (pointer-only frames skipped), periodic refresh IDR / idle gate, forced IDR on PLI/new viewer/GOP, `stream_gen` invalidating stale datagrams, topology-driven restart.
- Not adopted: tile/lossless refresh, custom relay/codec stack, browser viewer.

### Known limitations / not exercised live
- UAC/secure-desktop `ACCESS_LOST` pause/resume is implemented (state event, 50→500 ms backoff, QUIC untouched) but not triggered in the smoke run.
- Cross-adapter shared-texture copy is implemented but unsupported on this laptop/driver (`E_INVALIDARG`); branch skipped with graceful fallback.
- WGC fallback cursor stream carries position/visibility only (no bitmap shape; default pointer) since the DXGI pointer-shape API is unavailable to WGC.
- Live idle-refresh could not be isolated when the background desktop kept updating (~14 fps); covered by `IdleGate` unit test and periodic GOP IDR assertion in the hardware smoke.
- H.264 only (v1 wire/media contract); HEVC is not part of this phase.
- D3D11/COM leak check: teardown joins the pipeline thread and drops duplication/converter/MFT/host resources (including `IMFActivate::ShutdownObject`); no D3D11 debug-layer live-object report was available in this environment.
