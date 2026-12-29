---
title: "Rustmote v1.1 — Bidirectional Audio, Streaming File Transfer & Unattended/Relay UX"
description: "Clean-room MIT v1.1 release adding bidirectional Opus audio (system + mic), resumable BLAKE3 QUIC file transfer, per-peer unattended ACL, and Custom Relay UI."
status: completed
priority: P1
effort: 29h
branch: main
tags: [feature, audio, file-transfer, acl, transport, windows, android]
blockedBy: []
blocks: []
created: 2026-12-29
---

# Rustmote v1.1 Implementation Plan

## Overview

Clean-room MIT v1.1 release closing the highest-ROI daily-driver gaps identified in [xia-rustdesk-compare.md](../reports/xia-rustdesk-compare.md) while preserving Rustmote's native stack (`nsh` + Kotlin), zero-copy video latency (p50 8.34 ms / p95 13.20 ms), Vietnamese IME, and zero-trust security model.

Scope locked via `/ak-brainstorm`:
1. **Bidirectional Audio (System Audio + Microphone):** Opus 48 kHz over `DatagramKind::Audio = 5` (reserved in v1) with 20–40 ms adaptive jitter buffer, Windows PID-excluded WASAPI loopback, and Android `AudioPlaybackCapture` + `VOICE_COMMUNICATION` AEC.
2. **Streaming File Transfer:** Dedicated QUIC bidirectional streams on the authenticated `rustmote/session/1` connection (0 HoL impact on video/audio/input), 64 KB chunks, incremental `blake3` integrity, `.rmpart` resume, and path/symlink hardening.
3. **Unattended ACL & Custom Relay UI:** `PERM_AUDIO`, `PERM_FILE_TRANSFER`, `PERM_UNATTENDED` in existing `PeerPermissions(u8)` (fail-closed default `false`) plus Settings UI for `RelayConfig::Custom` on Windows and Android.

Deferred to v1.2 (non-goals): Windows Elevation Helper Service (`rustmote-svc` for UAC/Lock Screen/`SendSAS`), HEVC (H.265) + Queue-Delay QoS + Idle Crisp-Refresh, Linux/macOS/iOS, Remote Terminal, TCP Tunnel, Privacy Mode.

## Phases

| Phase | Name | Effort | Status |
|---|---|---|---|
| 1 | [Protocol, ACL Extensions, Session Consent & Custom Relay UI](./phase-01-protocol-acl-and-unattended-relay.md) | 6h | Completed |
| 2 | [Opus Codec, Audio Packetizer & Adaptive Jitter Buffer](./phase-02-audio-codec-and-jitter-buffer.md) | 5h | Completed |
| 3 | [Bidirectional Audio I/O (Windows WASAPI & Android)](./phase-03-bidirectional-audio-win-and-android.md) | 7h | Completed |
| 4 | [Streaming File Transfer over QUIC Bi-Streams](./phase-04-streaming-file-transfer.md) | 7h | Completed |
| 5 | [Verification, Latency Regression & Release Packaging](./phase-05-verification-soak-and-packaging.md) | 4h | Completed |

## Architecture & Extension Trace

- **Shared Transport Boundary (`rustmote/session/1`):** Control stream (bi-stream #0), unreliable datagrams (`VideoChunk`, `VideoFec`, `CursorPos`, `CursorShape`, `Audio = 5`), and symmetric auxiliary tagged bi-streams (starting with `FileTransfer = 0x01`, accepted by both host and primary viewer while rejected on secondary monitor windows) all share one Ed25519 TLS 1.3 connection, `SessionPermissionGuard`, and live `AclStore` revocation (`CLOSE_REVOKED`).
- **Extension trace (next credible variant — Clipboard File/Image Transfer or Remote Terminal in v1.2):** Adding a second bi-stream tag (`0x02`) reuses the exact symmetric `spawn_aux_bi_acceptor` demux loop and per-peer concurrency/ACL guard introduced in Phase 4; only the per-tag stream handler and a new permission bit (bit 7 is still free) change.
- **v1 ↔ v1.1 Compatibility:** `PROTO_VERSION` remains `1`. New features are gated by `HostCapabilities` bits 5–7 (unknown bits ignored by v1 receivers per `crates/rustmote-proto/src/capabilities.rs:3`) and `PeerPermissions` bits 4–6 (`from_bits` masks unknown bits on v1; `ACL_FILE_VERSION = 1` stays readable; newly paired peers use `DEFAULT_PAIRED = 0x0F` fail-closed).

## Implementation Log

### Session 1 — 2026-12-29
**Status:** All 5 phases implemented, verified and packaged as `0.2.0`.

- **Protocol/ACL (Phase 1):** `PeerPermissions` bits 4–6, `HostCapabilities`
  bits 5–7, `DatagramKind::Audio = 5`, exhaustive `SessionPermissionGuard`
  matching, 30 s host consent gate, `https://`-only custom relay with endpoint
  rebind, Windows consent modal + Android peer/relay settings UI.
- **Audio (Phases 2–3):** `opusic-c` static build verified on Windows MSVC and
  Android `arm64-v8a` (NDK 28.2); Opus 48 kHz 20 ms codec, per-channel jitter
  buffers, `DatagramPump` decoupled from the control loop, WASAPI
  loopback/capture/render with PID exclusion where supported, Android
  `AudioPlaybackCapture` + `VOICE_COMMUNICATION` AEC + conditional
  `FOREGROUND_SERVICE_MICROPHONE`.
- **File transfer (Phase 4):** symmetric `spawn_aux_bi_acceptor`, per-peer
  `Semaphore(2)`, prefix-BLAKE3 resume, NTFS ADS/reserved-name/TOCTOU
  hardening, `>100 MB` confirmation, Windows drag-and-drop + `IFileOpenDialog`,
  Android `ACTION_OPEN_DOCUMENT` with detached fd streaming. Android publishes
  into the app-private external `Rustmote` directory instead of
  `MediaStore.Downloads` (no double-write, no storage permission).
- **Verification (Phase 5):** `cargo test --workspace` and
  `./gradlew testDebugUnitTest` green; new `tests/v1_1_soak.rs` measured
  p50 0.81 ms / p95 1.15 ms video latency with 2-way audio and a 100 MiB file
  transfer in flight; release artifacts and numbers recorded in
  [docs/v1.1-verification-report.md](../../docs/v1.1-verification-report.md).

## Dependencies

- `blake3 = "1"` (already in `crates/rustmote-win-host/Cargo.toml:9`; add to `rustmote-transport`).
- `windows = "0.62"` (`Win32_Media_Audio`, `Win32_Media_Audio_Endpoints` features for WASAPI).
- Opus codec backend `[UNVERIFIED]`: verify `audiopus` / `opus2` static C build on Windows MSVC + Android `arm64-v8a` NDK in Phase 2 Task 1 before writing platform I/O (fallback: Android `MediaCodec` `audio/opus` on API 29+).

## Red Team Review

### Session — 2026-12-29
**Reviewers:** Security Adversary (Fact Checker), Assumption Destroyer (Scope Auditor & Contract Verifier), Failure Mode Analyst (Flow Tracer)
**Findings:** 12 deduplicated (12 accepted, 0 rejected)
**Severity breakdown:** 6 Critical, 5 High, 1 Medium

| # | Finding | Severity | Disposition | Applied To |
|---|---|---|---|---|
| 1 | `PERM_UNATTENDED` assumed nonexistent Windows session-consent gate and non-bypassable Android 14–16 `MediaProjection` OS consent | Critical | Accept | Phase 1 |
| 2 | `PeerPermissions::ALL` widened to `0x7F` silently granted new bits in unlisted callers (`pairing.rs:1063`, `lib.rs:1223`) + missing Android peer-list/set-perms JNI APIs | Critical | Accept | Phase 1 |
| 3 | Fail-open `_ => None` control-plane ACL matchers + Android duplicated `required_permission` & dropped `SessionPermissionGuard` | Critical | Accept | Phase 1, Phase 3 |
| 4 | System-audio auto-start broke on discarded client `Hello` capabilities, empty viewer capabilities, and multi-monitor duplicate connections | Critical | Accept | Phase 1, Phase 3 |
| 5 | Auxiliary QUIC bi-stream file acceptor missing on viewers + per-connection semaphore bypassed by multi-monitor connections | Critical | Accept | Phase 4 |
| 6 | File transfer lacked hard `total_bytes` check, impossible prefix-hash resume from full-file `blake3_hex`, `.rmpart` hijack, and mid-transfer `set_permissions` check | Critical | Accept | Phase 4 |
| 7 | `Datagram::parse` errors killed entire QUIC session (`Err(_) => break`) + `VirtualDisplayRequest` 1.5 s inline select stall | High | Accept | Phase 2, Phase 3 |
| 8 | `RelayConfig::Custom` lacked transport-layer `https://`/non-empty validation, leaked private relay to n0 public DNS (`presets::N0`), and lacked `Router`/`Endpoint` rebind teardown | High | Accept | Phase 1 |
| 9 | Android `AudioPlaybackCapture` & background Host mic violated Android 11–16 `RECORD_AUDIO` / `FOREGROUND_SERVICE_TYPE_MICROPHONE` rules + `teardownInternal` ordering | High | Accept | Phase 3 |
| 10 | Android SAF picker cited nonexistent `ActivityResultContracts.OpenDocument()` (zero AndroidX deps) + incompatible `.rmpart` POSIX rename on `MediaStore` | High | Accept | Phase 4 |
| 11 | Windows filename sanitization missed NTFS ADS (`:`), reserved stems (`CON.txt`), trailing dots/spaces, control chars, and symlink TOCTOU | High | Accept | Phase 4 |
| 12 | Audio jitter buffer & `DatagramHeader::validate` lacked packet-count/field bounds + unlisted callers (`wire.rs`, `media.rs`, `lib.rs` vs `hud.rs`, `tools/bench-latency`) | Medium | Accept | Phase 1, 2, 3, 4, 5 |

## Validation Log

### Session 1 — 2026-12-29
**Trigger:** `/ak-plan validate và redteam` post-drafting gate
**Questions asked:** 4

#### Verification Results
- **Tier:** Full (5 phases; Fact Checker, Flow Tracer, Scope Auditor, Contract Verifier)
- **Claims checked:** 42
- **Verified:** 30 | **Failed:** 0 (12 pre-edit failures resolved and propagated via Red-Team Session 2026-12-29) | **Unverified:** 1 (`libopus` Windows MSVC + Android NDK crate spike gated at Phase 2 Task 1)

#### Questions & Answers

1. **[Red-Team]** Bạn muốn xử lý 12 phát hiện (6 Critical, 5 High, 1 Medium) đã thẩm định như thế nào?
   - Options: Đồng ý, áp dụng toàn bộ 12 phát hiện Red-Team vào các file plan (Recommended) | Để tôi duyệt từng phát hiện một | Bỏ qua tất cả, giữ nguyên plan hiện tại
   - **Answer:** Đồng ý, áp dụng toàn bộ 12 phát hiện Red-Team vào các file plan
   - **Rationale:** All 12 findings are backed by exact codebase `file:line` citations and eliminate critical ACL bypasses, Android compile blockers, and QUIC hang/DoS bugs before coding.

2. **[Architecture]** Windows v1 chưa có màn hình duyệt từng phiên (mọi peer đã pair đều tự kết nối), còn Android 14–16 cấm bỏ qua hộp thoại OS MediaProjection. Bạn muốn xử lý `PERM_UNATTENDED` thế nào?
   - Options: Xây cổng duyệt phiên 30s + modal trên Windows khi `!PERM_UNATTENDED`; trên Android giữ nguyên OS MediaProjection consent và chỉ áp dụng `PERM_UNATTENDED` cho non-screen (file transfer) (Recommended) | Giữ nguyên auto-accept mọi peer đã ghép đôi như v1 trên Windows và đẩy `PERM_UNATTENDED` sang v1.2
   - **Answer:** Xây cổng duyệt phiên 30s + modal trên Windows khi `!PERM_UNATTENDED`; trên Android giữ nguyên OS MediaProjection consent và chỉ áp dụng `PERM_UNATTENDED` cho non-screen (file transfer)
   - **Rationale:** Delivers true per-peer unattended vs interactive consent on Windows while respecting Android 14–16 OS security boundaries.

3. **[Risks]** Khi PC điều khiển Android Host, app Rustmote thường chạy nền (user mở app khác trên điện thoại); Android 11+ sẽ trả về âm thanh 0 nếu thiếu FGS microphone. Bạn chọn hướng nào?
   - Options: Khai báo `FOREGROUND_SERVICE_MICROPHONE` (chỉ bật khi user mở mic) để Android Host vẫn thu được mic khi app chạy nền lúc PC đang điều khiển app khác (Recommended) | Giới hạn mic Android chỉ hoạt động khi Rustmote ở foreground (không thêm `FOREGROUND_SERVICE_MICROPHONE`)
   - **Answer:** Khai báo `FOREGROUND_SERVICE_MICROPHONE` (chỉ bật khi user mở mic) để Android Host vẫn thu được mic khi app chạy nền lúc PC đang điều khiển app khác
   - **Rationale:** Keeps bidirectional voice working smoothly when remotely controlling other Android apps.

4. **[Security]** Với File Transfer, bạn muốn chính sách chấp nhận file đến như thế nào để chống spam đầy ổ đĩa?
   - Options: Tự động nhận vào `Downloads/Rustmote` khi peer có `PERM_FILE_TRANSFER`, nhưng hiện hộp xác nhận tay cho file > 100 MB (trần cứng 4 GiB, tối đa 2 luồng/peer) (Recommended) | Tự động nhận mọi file <= 4 GiB khi peer có `PERM_FILE_TRANSFER` mà không cần hỏi xác nhận thêm
   - **Answer:** Tự động nhận vào `Downloads/Rustmote` khi peer có `PERM_FILE_TRANSFER`, nhưng hiện hộp xác nhận tay cho file > 100 MB (trần cứng 4 GiB, tối đa 2 luồng/peer)
   - **Rationale:** Balances frictionless daily file sharing with protection against silent multi-gigabyte storage exhaustion.

#### Confirmed Decisions
- **Windows Session Consent Gate:** Pre-activation 30 s approval gate in `SessionServer` + Windows modal in `crates/rustmote-ui-nsh/src/lib.rs` when `!PERM_UNATTENDED`.
- **Android `PERM_UNATTENDED` Scope:** OS `MediaProjection` consent remains mandatory; `PERM_UNATTENDED` applies only to non-screen session operations (e.g., file transfer).
- **Android Host Background Mic:** Declare `FOREGROUND_SERVICE_MICROPHONE` and attach `FOREGROUND_SERVICE_TYPE_MICROPHONE` conditionally only when mic is active.
- **File Transfer Acceptance Policy:** Auto-accept `<= 100 MB` into `Downloads/Rustmote` when `PERM_FILE_TRANSFER` is granted; require explicit manual confirmation for `> 100 MB` (hard cap `4 GiB`, max `2` concurrent streams per peer).

#### Whole-Plan Consistency Sweep
- Files reread: `plan.md`, `phase-01-protocol-acl-and-unattended-relay.md`, `phase-02-audio-codec-and-jitter-buffer.md`, `phase-03-bidirectional-audio-win-and-android.md`, `phase-04-streaming-file-transfer.md`, `phase-05-verification-soak-and-packaging.md`
- Decision deltas checked: 15 (12 Red-Team + 3 Validation)
- Reconciled stale references: 15
- Unresolved contradictions: 0
