# Phase 2: Opus Codec, Audio Packetizer & Adaptive Jitter Buffer

## Context Links

- [plan.md](./plan.md)
- [phase-01-protocol-acl-and-unattended-relay.md](./phase-01-protocol-acl-and-unattended-relay.md)
- [crates/rustmote-media/Cargo.toml](../../crates/rustmote-media/Cargo.toml)
- [crates/rustmote-proto/src/datagram.rs](../../crates/rustmote-proto/src/datagram.rs)

## Overview

Implement the platform-independent audio pipeline inside `rustmote-media`: verify a clean-room MIT/BSD Opus codec build for both Windows MSVC and Android `arm64-v8a`, wrap 20 ms 48 kHz Opus encoding/decoding with Packet Loss Concealment (PLC), frame packets over `DatagramKind::Audio = 5`, and build a bounded 20–40 ms adaptive jitter buffer that never blocks video or input.

## Requirements

### Functional
- **Spike Gate (Task 1):** Verify Opus crate compilation for both `x86_64-pc-windows-msvc` and `aarch64-linux-android` (`cargo ndk -t arm64-v8a`).
  - Primary candidate: pure-C vendored `libopus` (BSD-3-Clause) via `audiopus_sys` / `opus2` (or `libopus_sys` with `cc` crate, avoiding CMake if unavailable) `[UNVERIFIED]`.
  - Fallback if Android NDK C-build fails: Windows uses vendored `libopus`, Android uses platform `MediaCodec` (`MIMETYPE_AUDIO_OPUS`, API 29+) via Kotlin with raw Opus frames crossing JNI.
- **Audio Codec Config:**
  - Sample rate: `48_000 Hz` fixed.
  - Frame duration: `20 ms` (`960` samples/channel).
  - System Audio (`channel = 0`): Stereo (`2 ch`), `OPUS_APPLICATION_AUDIO`, 96 kbps VBR (constrained), DTX enabled for silence savings.
  - Microphone (`channel = 1`): Mono (`1 ch`), `OPUS_APPLICATION_VOIP`, 32 kbps VBR, in-band FEC enabled (`OPUS_SET_INBAND_FEC(1)`), DTX enabled.
- **Audio Datagram Framing (`DatagramKind::Audio = 5`):**
  - Header `monitor_id` = `channel_id` (`0` = System, `1` = Mic).
  - Header `stream_gen` = monotonic audio epoch (incremented on start/restart/mute-unmute).
  - Header `frame_id` = monotonic `u32` Opus sequence number.
  - Header `chunk_idx = 0`, `chunk_count = 1`.
  - Payload = raw Opus packet (`<= 600` bytes, well under `HARD_MAX_DATAGRAM_SIZE = 1150`).
- **Adaptive Jitter Buffer (`crates/rustmote-media/src/audio_jitter.rs`):**
  <!-- Updated: Red-Team Session 1 - Fixed packet-count cap, payload size bound, and u8 wrapping stream_gen cooldown -->
  - Per-channel (`System` and `Mic` isolated) fixed-capacity ring buffer (`MAX_BUFFERED_PACKETS = 8`, zero heap growth) keyed by `(stream_gen, frame_id)`; reject payloads `> 1000` bytes before queueing.
  - Target playout delay: `20 ms` LAN baseline, adapting smoothly up to `40 ms` under measured inter-arrival jitter, hard cap `80 ms` (excess oldest packets dropped to bound latency).
  - Missing packet handling: if next packet `seq + 1` is already buffered and has Opus in-band FEC (mic channel), decode FEC recovery frame; otherwise invoke Opus PLC (`decode(None, ...)`), capping consecutive PLC frames at 5 (100 ms) before fading smoothly to silence.
  - `stream_gen` epoch handling: use `u8` serial-number arithmetic (`wrapping_sub`) with a minimum epoch-switch cooldown (e.g., 100 ms) so oscillating/spoofed `stream_gen` packets cannot continuously flush the buffer.

### Non-Functional
- Zero heap allocation on the hot audio encode/decode path (pre-allocated PCM and Opus scratch buffers).
- Audio datagrams strictly obey `SessionDatagrams` budget and drop silently on `SendDatagramError` without affecting control stream or video queues.
- Fix `recv_datagram()` error handling in `crates/rustmote-ui-nsh/src/app.rs` and `crates/rustmote-android-bridge/src/bridge.rs` so `TransportError::Proto(_)` (malformed/unknown-flag single datagram) logs and continues instead of terminating the QUIC session (`Err(_) => break`).

## Related Code Files

- Modify: `crates/rustmote-media/Cargo.toml`, `crates/rustmote-media/src/lib.rs`
- Create: `crates/rustmote-media/src/audio_codec.rs` (Opus encoder/decoder wrapper, PLC + in-band FEC)
- Create: `crates/rustmote-media/src/audio_packet.rs` (Datagram encode/decode helpers for `DatagramKind::Audio`)
- Create: `crates/rustmote-media/src/audio_jitter.rs` (Adaptive 20–40 ms jitter buffer with clock-injected tests)

## Implementation Steps

1. Run build spike for the chosen Opus crate on both Windows (`cargo check -p rustmote-media`) and Android (`cargo ndk -t arm64-v8a check -p rustmote-android-bridge`); lock the codec backend decision.
2. Implement `audio_codec.rs` with `AudioEncoder` and `AudioDecoder` for both `System` (48 kHz stereo, 96 kbps) and `Mic` (48 kHz mono, 32 kbps VOIP + in-band FEC + DTX).
3. Implement `audio_packet.rs` mapping `AudioPacket` ↔ `Datagram` (`DatagramKind::Audio`, `chunk_idx = 0`, `chunk_count = 1`, payload size guard `<= 1000` bytes).
4. Implement `audio_jitter.rs` with pure, clock-injected `AudioJitterBuffer` (matching `rustmote-core` testable style): handles out-of-order arrival, duplicates, jitter expansion (20→40 ms), burst drop (>80 ms), epoch reset (`stream_gen`), and PLC/FEC signals.
5. Write unit tests covering: Opus encode/decode round-trip (440 Hz sine wave SNR check), 5% random packet loss with PLC/FEC recovery, out-of-order reordering, `stream_gen` epoch switch, and burst-overflow latency clamping.

## Success Criteria

- `cargo test -p rustmote-media` passes all new audio codec, packetizer, and jitter buffer tests.
- `cargo ndk -t arm64-v8a check -p rustmote-android-bridge` succeeds cleanly without manual CMake intervention.
- Simulated 5% loss + 15 ms jitter stream maintains playout latency ≤ 40 ms with zero panics or unbounded memory growth.

## Risk Assessment

- **Windows MSVC / Android NDK C-toolchain friction:** Some Rust Opus crates require `cmake` or `autotools` on Windows. **Mitigation:** Spike in Step 1 before building Phase 3; prefer a `cc`-based vendored crate or platform `MediaCodec` fallback on Android.
- **Audio/video datagram contention:** High-bitrate video bursts could starve audio datagrams in QUIC send buffer. **Mitigation:** Keep Opus packets small (~80–240 bytes) and enforce 20 ms pacing; verify under Phase 5 soak test.
