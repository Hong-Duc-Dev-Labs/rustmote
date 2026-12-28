---
phase: 2
title: "Phase 2: Wire Protocol, QUIC (iroh) Transport, Packetization & Device Pairing"
status: pending
priority: P1
effort: "4-5d"
dependencies: [1]
---

# Phase 2: Wire Protocol, QUIC (iroh) Transport, Packetization & Device Pairing

## Goal
Build the versioned binary protocol (`rustmote-proto`), automatic LAN/WAN/USB-tether QUIC transport (`rustmote-transport` on `iroh` 1.x), MTU-aware video packetizer/FEC/bitrate controller (`rustmote-media`), and mutually authenticated device pairing & ACL system so Windows and Android peers can securely discover, pair, and stream over unreliable datagrams + reliable streams.

## Requirements
- **Transport**: `iroh` 1.x (`Endpoint::builder(presets::N0)` + `QuicTransportConfig` datagram buffers + local mDNS discovery for LAN & USB RNDIS tethering + automatic DERP relay fallback).
- **Channel Split (Zero Head-of-Line Blocking)**:
  - **Unreliable QUIC datagrams** (`send_datagram` / `read_datagram`, dynamically bounded by `conn.max_datagram_size()`): video NAL chunks, hardware cursor updates, optional Opus audio frames.
  - **Reliable QUIC bidirectional streams** (`open_bi`): handshake/capabilities, display topology, monitor selection, virtual display negotiation, keyboard/mouse/touch/Unicode IME input events, clipboard sync, PLI/keyframe requests, telemetry/bitrate feedback.
- **Packetization, FEC & Recovery**:
  - Fragment large H.264 frames (especially 30–120 KB IDR keyframes) into MTU-safe QUIC datagrams (`<= max_datagram_size - header_len`, typically ~1150 B).
  - Apply lightweight **XOR / Reed-Solomon parity FEC** to IDR keyframes and SPS/PPS packets (e.g., 10–20% parity overhead on keyframes only) so isolated 1–2 packet WAN drops recover in 0 RTT without stalling for a PLI round-trip.
  - Reassembly ring buffer with bounded max frame age (e.g., 80 ms on LAN, 150 ms on WAN) that drops stale partial frames and emits rate-limited `PliRequest` (max 1 per 250 ms) on unrecoverable loss.
  - Receiver-driven congestion & bitrate feedback loop (loss rate + smoothed RTT + queue depth → target encoder bitrate & FPS clamp).
- **Security, Identity & Pairing Model**:
  - Persistent Ed25519 keypair per device (`iroh::SecretKey` → public `EndpointId`), stored encrypted via OS keystore (Windows DPAPI / Credential Manager; Android Keystore-wrapped file).
  - **Out-of-band pairing ALPN (`rustmote/pair/1`)** *(Red-Team Finding #1)*:
    - Mode A (QR + ephemeral token): Host displays QR encoding `{ endpoint_id, relay_url, lan_addrs, pairing_nonce_128bit, expires_at }` (60s TTL, single-use — invalidated immediately on first completed OR failed attempt). `pairing_nonce_128bit` + both peers' `EndpointId`s are bound into the handshake transcript, and host STILL requires an explicit 1-tap "Accept `<DeviceName>` (SAS: `XXXX`)?" confirmation before persisting to ACL (prevents shoulder-surfing auto-pair).
    - Mode B (Manual `EndpointId` / LAN discovery + 6-digit PIN): Runs **SPAKE2** (`spake2` crate) over the `rustmote/pair/1` stream (binding both `EndpointId`s in transcript) to derive a high-entropy confirmation key without exposing the PIN to passive or active MitM attackers, followed by a 4-digit/emoji **SAS** confirmation + explicit host-side "Allow Device?" dialog.
    - Rate limiting: max 3 failed pairing attempts per peer/session → 60s lockout + automatic PIN/nonce rotation.
  - **Runtime session ALPN (`rustmote/session/1`)**:
    - `accept()` immediately checks `conn.remote_id()` against the persisted local ACL allowlist (`PairedPeer { endpoint_id, display_name, permissions, paired_at, last_seen }`). Unknown peers are closed immediately before opening any application stream.
    - Per-peer permission bitflags: `PERM_VIEW_SCREEN`, `PERM_CONTROL_INPUT`, `PERM_EXTENDED_DISPLAY`, `PERM_CLIPBOARD`.
    - Instant one-tap peer revocation (removes from ACL and terminates active connection).

## Architecture & Wire Schema (`crates/rustmote-proto`)
Use `postcard` (compact, `no_std`-friendly, fast) for reliable control messages (length-prefixed `u32` frame with max-size guard <= 1 MiB to prevent OOM DoS) and a fixed-layout binary header for datagrams:

```text
Control Message Envelope:
  [u32 len <= 1_048_576][u8 proto_version = 1][postcard(ControlMsg)]

ControlMsg variants:
  - Hello { proto_version, device_name, os_kind, capabilities: HostCapabilities }
      HostCapabilities bitflags:
        CAP_SCREEN_HOST | CAP_INPUT_HOST | CAP_VIRTUAL_DISPLAY | CAP_UNICODE_IME | CAP_RAW_SCANCODE
        (Extension Trace: future iOS sets CAP_SCREEN_HOST/CAP_INPUT_HOST appropriately — CAP_INPUT_HOST = false)
  - DisplayTopology { monitors: Vec<MonitorInfo>, active_monitor_id }
  - SelectMonitor { monitor_id, max_width, max_height, target_fps }
  - VirtualDisplayRequest { width, height, refresh_mhz, dpi_scale, orientation, position_hint }
  - VirtualDisplayAck { monitor_id, actual_width, actual_height, actual_refresh_mhz, error: Option<String> }
  - InputBatch { seq: u64, events: Vec<InputEvent> }
  - ClipboardText { seq: u64, utf8: String } // capped at 256 KiB
  - PliRequest { monitor_id, last_good_frame_id: u32 }
  - BitrateHint { monitor_id, target_kbps: u32, rtt_us: u32, loss_ppm: u32 }
  - Heartbeat { ts_us: u64 } / HeartbeatAck { echo_ts_us: u64 }

Datagram Binary Header (fixed 20 bytes, little-endian):
  [u8 kind: 1=VideoChunk, 2=VideoFec, 3=CursorPos, 4=CursorShape, 5=AudioReserved(v1.1)]
  [u8 monitor_id]
  [u8 flags: bit0=IDR, bit1=HAS_SPS_PPS, bit2=END_OF_FRAME]
  [u8 stream_gen]        // monotonic epoch incremented on resolution/rotation/monitor switch (Red-Team Finding #5)
  [u32 frame_id]
  [u16 chunk_idx]
  [u16 chunk_count]      // for FEC: parity_idx / data_count
  [u64 capture_ts_us]    // monotonic sender timestamp for latency telemetry
```

## Files to Create / Modify
- Create: `crates/rustmote-proto/Cargo.toml`, `src/lib.rs`, `src/control.rs`, `src/datagram.rs`, `src/capabilities.rs`
- Create: `crates/rustmote-transport/Cargo.toml`, `src/lib.rs`, `src/endpoint.rs`, `src/pairing.rs`, `src/acl.rs`, `src/discovery.rs`
- Create: `crates/rustmote-media/Cargo.toml`, `src/lib.rs`, `src/packetizer.rs`, `src/reassembler.rs`, `src/fec.rs`, `src/bitrate.rs`, `src/h264_nal.rs`
- Modify: `Cargo.toml` (add new workspace members)
- Modify: `crates/rustmote-core/src/session.rs` (integrate transport + ACL + heartbeat state machine)

## Implementation Steps
1. **Implement `rustmote-proto`**:
   - Define `ControlMsg`, `HostCapabilities`, `MonitorInfo`, `InputEvent`, `ImeEvent`, and fixed 20-byte `DatagramHeader` with zero-copy `Bytes` slicing and strict bounds/max-length validation.
   - Add round-trip unit tests + fuzz-style malformed-input rejection tests (oversized frames, truncated headers, invalid `chunk_idx >= chunk_count`, unknown `proto_version`).
2. **Implement `rustmote-media` packetizer, FEC & reassembler**:
   - Build Annex-B H.264 NAL splitter and SPS/PPS cache (prepend SPS/PPS before every IDR frame).
   - Build MTU-aware `VideoPacketizer` + Reed-Solomon (`reed-solomon-erasure` or `reed-solomon-simd`) FEC for IDR frames (toggleable parity ratio based on packet loss).
   - Build `FrameReassembler` ring buffer with out-of-order assembly, `stream_gen` epoch filtering (immediately drop stale pre-resize/pre-rotation datagrams and trigger decoder flush on epoch increment — Red-Team Finding #5), FEC recovery, stale-frame eviction, and rate-limited PLI trigger.
   - Build `BitrateController` (AIMD/GCC-lite: ramp up smoothly on 0% loss + low RTT jitter, cut 25–40% rapidly on >2% loss or rising queue delay, floor 800 kbps, ceiling 40 Mbps LAN / 15 Mbps WAN).
3. **Implement `rustmote-transport` (`iroh` 1.x)**:
   - Configure `Endpoint::builder(presets::N0)` with `QuicTransportConfig` (`datagram_send_buffer_size = 512 KiB`, `datagram_receive_buffer_size = Some(1 MiB)`, keepalive 2s, idle timeout 10s).
   - Enable local mDNS discovery (`iroh` local address lookup) plus explicit direct-addr hinting for USB RNDIS subnets (when mDNS multicast is blocked by Windows Firewall on RNDIS adapters).
   - Implement `Router` accepting `rustmote/pair/1` and `rustmote/session/1`.
4. **Implement Pairing (`spake2`) & Persistent ACL**:
   - Implement QR pairing payload encoder/decoder (128-bit single-use nonce, 60s expiry) and 6-digit PIN SPAKE2 handshake with SAS digest + rate-limiting (3 failures → 60s lockout).
   - Implement OS-backed secret storage abstraction (`SecretStore` trait: Windows DPAPI implementation in `rustmote-win-host`, Android Keystore bridge in `rustmote-android-bridge`, in-memory mock for unit tests).
   - Enforce strict ACL lookup on every `rustmote/session/1` accept and expose live revocation hook.
5. **Write loopback & simulated-loss integration tests**:
   - Spin up two local `iroh` endpoints in `cargo test`, pair via SPAKE2 + QR token, reject an unpaired third endpoint, stream 600 synthetic H.264 frames (including 60 KB IDRs) under simulated 5% random datagram drop, and assert FEC recovers IDRs and reassembler emits valid frames without deadlock.

## Todo
- [ ] Implement `rustmote-proto` control + datagram codecs with strict bounds validation
- [ ] Implement `rustmote-media` H.264 NAL splitter, MTU packetizer, IDR FEC, reassembler & bitrate controller
- [ ] Implement `rustmote-transport` on `iroh` 1.x with `QuicTransportConfig`, mDNS LAN/USB discovery, and relay fallback
- [ ] Implement `rustmote/pair/1` (QR ephemeral nonce + 6-digit PIN SPAKE2 + SAS + rate limit) and `rustmote/session/1` ACL gate
- [ ] Add loopback integration tests (pairing, ACL rejection, 5% loss FEC recovery, PLI throttle, bitrate ramp)

## Verification
- `cargo test -p rustmote-proto -p rustmote-media -p rustmote-transport` passes locally (plain `cargo`).
- Verify `conn.max_datagram_size()` dynamically constrains emitted datagram lengths on both direct UDP and relay paths.
- Verify unpaired `EndpointId` is rejected before any control stream read completes.

## Success Criteria
- Two endpoints pair securely via QR or 6-digit PIN (SPAKE2), persist ACL, and reject unauthorized peers.
- 60 KB IDR keyframes fragment across QUIC datagrams, survive 5% simulated packet loss via FEC without PLI stalls, and recover cleanly via rate-limited PLI on 20% burst loss.
- Control messages (topology, input, IME) never block on video datagram congestion, and cursor datagrams stay under 1 ms serialization overhead.

## Risk Assessment
- **High — QUIC datagram MTU shrinkage on relay / mobile LTE paths**: Some cellular carriers clamp UDP MTU to ~1200 bytes (effective QUIC datagram payload ~1100 bytes). *Signal*: `send_datagram` returns `SendDatagramError::TooLarge`. *Mitigation*: Query `conn.max_datagram_size()` dynamically per frame and clamp chunk payload to `min(max_datagram_size, 1150) - 20`.
- **Medium — `iroh` 1.x relay throttling or public relay outage**: `presets::N0` uses n0's public relays by default. *Mitigation*: Keep `RelayMap` configurable so self-hosted `iroh-relay` URLs can be supplied in settings without protocol changes, and prioritize direct LAN/RNDIS paths first.
- **Medium — SPAKE2 brute-force on public relay**: Exposing a 6-digit PIN over a globally reachable `EndpointId` invites online guessing if unthrottled. *Mitigation*: Pairing mode is **opt-in & time-boxed (120s window)** only while the Pairing modal is open, enforces max 3 attempts with 60s lockout, and always requires host user click-to-approve with SAS match.
