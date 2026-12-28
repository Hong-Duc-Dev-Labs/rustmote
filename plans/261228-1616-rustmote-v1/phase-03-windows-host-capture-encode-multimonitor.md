---
phase: 3
title: "Phase 3: Windows Host — Multi-Monitor Capture, Zero-Copy HW Encode & Cursor Separation"
status: pending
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
- [ ] Implement `MonitorProvider` with per-monitor DPI, exact bounds, refresh rate, and hotplug watcher
- [ ] Implement multi-adapter DXGI Desktop Duplication + hardware cursor extraction + `DXGI_ERROR_ACCESS_LOST` recovery
- [ ] Implement WGC fallback capture module
- [ ] Implement GPU `ID3D11VideoProcessor` BGRA→NV12 + Media Foundation Async HW H.264 MFT (0 B-frames, low-latency, dynamic bitrate, forced IDR) + `openh264` fallback
- [ ] Implement lazy per-monitor `PipelineManager` with subscriber refcounting
- [ ] Run local Windows 11 hardware capture/encode benchmark & leak check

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
