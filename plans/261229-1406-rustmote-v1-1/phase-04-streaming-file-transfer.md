# Phase 4: Streaming File Transfer over QUIC Bi-Streams

## Context Links

- [plan.md](./plan.md)
- [phase-01-protocol-acl-and-unattended-relay.md](./phase-01-protocol-acl-and-unattended-relay.md)
- [crates/rustmote-transport/src/session.rs](../../crates/rustmote-transport/src/session.rs)
- [crates/rustmote-transport/src/acl.rs](../../crates/rustmote-transport/src/acl.rs)
- [crates/rustmote-ui-nsh/src/app.rs](../../crates/rustmote-ui-nsh/src/app.rs)
- [android/app/src/main/java/dev/rustmote/ui/ViewerScreen.kt](../../android/app/src/main/java/dev/rustmote/ui/ViewerScreen.kt)

## Overview

Add clean-room streaming file transfer over dedicated QUIC bidirectional streams on the already-authenticated `rustmote/session/1` connection, gated by live `PERM_FILE_TRANSFER`, with 64 KB chunks, incremental `blake3` integrity verification, `.rmpart` atomic resume, strict path sanitization, and native drag-and-drop / SAF UI on Windows and Android.

## Requirements

### Functional
<!-- Updated: Red-Team + Validation Session 1 - Symmetric host+viewer aux bi-stream acceptor, per-EndpointId Semaphore(2), strict total_bytes + prefix_blake3 resume + mid-transfer PERM_FILE_TRANSFER check + >100 MB manual confirm, Windows NTFS ADS/reserved-stem/TOCTOU hardening, framework ACTION_OPEN_DOCUMENT + FileSink trait for Android MediaStore -->
- **Symmetric QUIC Bi-Stream Demux (`crates/rustmote-transport/src/file_transfer.rs`):**
  - Control stream remains the first bi-stream (`SessionIo::accept_host` / `open_client`).
  - Provide a symmetric `spawn_aux_bi_acceptor(conn, gate, per_peer_semaphore, handler)` helper in `rustmote-transport` invoked by **both** `run_host_session` and primary `run_viewer_session` (explicitly rejecting auxiliary bi-streams on secondary monitor windows `run_monitor_session`).
  - Every auxiliary bi-stream starts with a 1-byte stream tag (`STREAM_TAG_FILE_TRANSFER: u8 = 0x01`); unknown tags are immediately reset/stopped (`STOP_SENDING`).
  - Per-peer concurrency cap: `Arc<Semaphore>` (`permits = 2`) stored per `EndpointId` in `SessionServer` / shared registry (NOT per-connection, so multi-monitor connections cannot multiply concurrency).
  - Receiver checks live `SessionPermissionGuard::has_permission(PeerPermissions::FILE_TRANSFER)` before reading metadata **and** re-checks every 16 chunks (1 MiB) during streaming; revoking `PERM_FILE_TRANSFER` via `set_permissions` aborts active transfers cleanly.
- **File Transfer Wire Protocol (clean-room):**
  1. Sender writes length-prefixed `FileOffer { file_name: String, total_bytes: u64, blake3_hex: [u8; 32] }` (max `file_name` 255 bytes; hard cap `total_bytes <= 4 GiB`).
  2. **Acceptance Policy:** Files `<= 100 MB` auto-accept when `PERM_FILE_TRANSFER` is granted; files `> 100 MB` require explicit user confirmation (Approve/Decline banner) before replying `FileAccept`.
  3. **Safe `.rmpart` Resume:** Key partial files strictly by `(peer_id, blake3_hex)` (never attacker-supplied `transfer_id`). If a matching `.rmpart` exists (`len < total_bytes`), receiver computes `prefix_blake3` over `.rmpart[0..resume_offset]` (simultaneously seeding its incremental `blake3::Hasher`) and replies `FileAccept { resume_offset, prefix_blake3 }`. Sender verifies `prefix_blake3` against its own `0..resume_offset` bytes before seeking; on mismatch, sender restarts from offset `0` (notifying receiver to truncate).
  4. **Strict Byte-Count Enforcement:** Sender streams 64 KB chunks (`CHUNK_BYTES = 65_536`) until `finish()`. Receiver enforces `received_bytes <= offer.total_bytes` on **every** chunk (immediately `STOP_SENDING` + delete `.rmpart` on excess) and rejects EOF if `received_bytes != offer.total_bytes`.
  5. Receiver verifies final 32-byte `blake3` digest against `FileOffer.blake3_hex`, finalizes via a platform `FileTransferSink` trait (Windows: atomic rename `<dest>.rmpart` → `<dest>` with collision suffix `(1)`, `(2)`; Android: `MediaStore.Downloads` `IS_PENDING = 1 → 0` or `context.cacheDir` staging with 2× free-space check), and replies `FileComplete { ok: true }` or `FileComplete { ok: false, error }`.
- **Path & Security Hardening:**
  - Reject empty names, `.` / `..`, path separators (`/`, `\`), **any `:` anywhere** (blocks drive letters AND NTFS Alternate Data Streams like `notes.txt:hidden`), NUL and ASCII control chars `< 0x20`, trailing `.` or `' '`, and Windows reserved device names checked against the case-insensitive stem before the first `.` (`CON`, `PRN`, `AUX`, `NUL`, `COM1`–`COM9`, `LPT1`–`LPT9`, catching `CON.txt`).
  - Open Windows destination files with `OpenOptions::create_new(true)` + post-open `GetFinalPathNameByHandleW` prefix verification to defeat symlink/junction TOCTOU.
  - Default save directory: Windows `%USERPROFILE%\Downloads\Rustmote\`, Android `Downloads/Rustmote` via `MediaStore.Downloads`.
- **UI & UX:**
  - **Windows (`nsh`):** Drag-and-drop file(s) onto viewport window (`DragAcceptFiles` + `WM_DROPFILES` in `win_ime_bridge.rs`) + "Send File" button in `crates/rustmote-ui-nsh/src/lib.rs` (`IFileOpenDialog`) + compact progress/cancel + `> 100 MB` confirmation banner.
  - **Android:** "Send File" button launching standard framework `Intent(Intent.ACTION_OPEN_DOCUMENT)` with `startActivityForResult` / `onActivityResult` in `MainActivity.kt` (zero AndroidX dependencies, matching `REQUEST_SCAN_QR` at `MainActivity.kt:26,670-677`), passing detached `ParcelFileDescriptor` or 64 KB chunks over JNI + progress/cancel/`> 100 MB` confirm banner in `ViewerScreen.kt` & `HostScreen.kt`.

### Non-Functional
- Zero head-of-line blocking on video/audio datagrams or input control stream (guaranteed by QUIC independent streams + 64 KB bounded read buffer).
- Cancellation drops the QUIC stream immediately (`reset`), leaving `.rmpart` intact for resume (or deleted if user cancels explicitly).

## Related Code Files

- Modify: `crates/rustmote-transport/Cargo.toml` (add `blake3 = "1"`)
- Create: `crates/rustmote-transport/src/file_transfer.rs` (stream tag demux, `FileOffer`/`FileAccept`/`FileComplete`, chunked streamer, BLAKE3 verifier, path sanitizer, `.rmpart` resume)
- Modify: `crates/rustmote-transport/src/session.rs`, `crates/rustmote-transport/src/lib.rs` (expose auxiliary bi-stream accept helper bound to live `AclStore`)
- Modify: `crates/rustmote-ui-nsh/src/win_ime_bridge.rs` (`DragAcceptFiles` + `WM_DROPFILES` forwarding to app)
- Modify: `crates/rustmote-ui-nsh/src/app.rs`, `crates/rustmote-ui-nsh/src/lib.rs` ("Send File" trigger + transfer progress/cancel/`> 100 MB` confirm UI)
- Modify: `crates/rustmote-android-bridge/src/bridge.rs`, `crates/rustmote-android-bridge/src/jni_api.rs` (`sendFile` / `cancelTransfer` / transfer progress events)
- Modify: `android/app/src/main/java/dev/rustmote/bridge/RustmoteBridge.kt`, `android/app/src/main/java/dev/rustmote/ui/ViewerScreen.kt`, `android/app/src/main/java/dev/rustmote/ui/HostScreen.kt` (SAF picker + Downloads writer + progress UI)

## Implementation Steps

1. Add `blake3 = "1"` to `crates/rustmote-transport/Cargo.toml` and implement `file_transfer.rs` with strict filename sanitization, `FileOffer`/`FileAccept`/`FileComplete` framing, 64 KB streaming, BLAKE3 hashing, and `.rmpart` resume + atomic rename.
2. Add an auxiliary bi-stream acceptor loop in `crates/rustmote-transport/src/session.rs` that reads the 1-byte stream tag, enforces live `PERM_FILE_TRANSFER` + max-2 concurrency semaphore, and dispatches to `file_transfer.rs`.
3. Write comprehensive transport tests: 10 MB transfer over real loopback QUIC, mid-transfer drop + resume from `resume_offset`, corrupted byte detection (BLAKE3 mismatch rejects & deletes corrupt file), path-traversal/reserved-name fuzz tests, and mid-transfer `revoke_peer` abort.
4. Wire Windows `WM_DROPFILES` + "Send File" picker and transfer progress/cancel overlay in `rustmote-ui-nsh`.
5. Wire Android SAF file picker (`OpenDocument` → temp/fd stream to JNI) + `Downloads/Rustmote` save path + transfer progress/cancel banner in `rustmote-android-bridge` and Kotlin UI.

## Success Criteria

- `cargo test -p rustmote-transport` passes all file-transfer, resume, BLAKE3 corruption, path-sanitization, and ACL-revocation tests.
- Dragging a 100 MB file onto Windows `nsh` viewport transfers it to Android `Downloads/Rustmote` with matching SHA-256/BLAKE3 while 60 fps video and cursor remain smooth.
- Dropping Wi-Fi mid-transfer and reconnecting resumes from the `.rmpart` offset rather than restarting from byte 0.

## Risk Assessment

- **Android SAF URI vs Rust `std::fs::File`:** Android `content://` URIs cannot be opened by path in Rust. **Mitigation:** Open `ParcelFileDescriptor` in Kotlin (`contentResolver.openFileDescriptor(uri, "r")`) and pass detached `fd` (`detachFd()`) or stream 64 KB chunks across JNI into `rustmote-android-bridge`.
- **Disk exhaustion from malicious/runaway offer:** A peer could claim a huge file size. **Mitigation:** Check available free space before accepting `FileOffer`, enforce per-peer concurrency cap (2), and require `PERM_FILE_TRANSFER` + optional user confirmation for files above a threshold (e.g., >50 MB) or save-only-to-sandboxed `Downloads/Rustmote`.
