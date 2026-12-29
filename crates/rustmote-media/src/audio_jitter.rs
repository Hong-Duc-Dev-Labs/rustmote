//! Clock-injected per-channel playout. The device requests one 20 ms block
//! at a time. Sequence numbers and epochs use wrapping serial arithmetic.

use std::time::{Duration, Instant};

use bytes::Bytes;
use rustmote_proto::AudioChannel;

use super::audio_codec::{AudioDecoder, FRAME_MS};
use super::audio_packet::{AudioPacket, MAX_PAYLOAD_BYTES};

pub const MAX_BUFFERED_PACKETS: usize = 8;
const FRAME: Duration = Duration::from_millis(FRAME_MS as u64);
const MAX_AGE: Duration = Duration::from_millis(80);
const SWITCH_COOLDOWN: Duration = Duration::from_millis(100);
const MAX_PLC: u8 = 5;

#[derive(Debug, PartialEq, Eq)]
pub enum Playout {
    Packet(Bytes),
    Recover(Bytes),
    Conceal { fade: bool },
    Silence,
}

struct Slot {
    packet: AudioPacket,
    arrived: Instant,
}

pub struct AudioJitterBuffer {
    channel: AudioChannel,
    slots: [Option<Slot>; MAX_BUFFERED_PACKETS],
    epoch: Option<(u8, Instant)>,
    next: u32,
    due: Option<Instant>,
    last_arrival: Option<(u32, Instant)>,
    jitter_us: u64,
    delay: Duration,
    losses: u8,
    started: bool,
}

impl AudioJitterBuffer {
    pub fn new(channel: AudioChannel) -> Self {
        Self {
            channel,
            slots: std::array::from_fn(|_| None),
            epoch: None,
            next: 0,
            due: None,
            last_arrival: None,
            jitter_us: 0,
            delay: FRAME,
            losses: 0,
            started: false,
        }
    }

    pub fn target_delay(&self) -> Duration { self.delay }

    pub fn queued(&self) -> usize {
        self.slots.iter().flatten().count()
    }

    pub fn epoch(&self) -> Option<u8> { self.epoch.map(|(generation, _)| generation) }

    pub fn push(&mut self, packet: AudioPacket, now: Instant) -> bool {
        if packet.channel != self.channel || !(1..=MAX_PAYLOAD_BYTES).contains(&packet.payload.len()) {
            return false;
        }
        if let Some((epoch, switched)) = self.epoch {
            let change = packet.epoch.wrapping_sub(epoch);
            if change != 0 {
                if change >= 128 || now.saturating_duration_since(switched) < SWITCH_COOLDOWN {
                    return false;
                }
                *self = Self::new(self.channel);
            }
        }
        self.epoch.get_or_insert((packet.epoch, now));
        let seq = packet.sequence;
        if self.due.is_none() {
            self.next = seq;
            self.due = Some(now + self.delay);
        }
        let ahead = seq.wrapping_sub(self.next) as i32;
        if ahead < 0 {
            // Allow one reordered packet at initial prefill only.
            if self.started || ahead < -1 { return false; }
            self.next = seq;
        }
        let index = seq as usize % MAX_BUFFERED_PACKETS;
        if self.slots[index].as_ref().is_some_and(|s| s.packet.sequence == seq) {
            return false;
        }
        if ahead >= 4 {
            // A stalled audio device or a sequence jump must not turn into
            // seconds of queued speech or a long train of synthetic PLC.
            self.next = seq.wrapping_sub(if ahead > MAX_BUFFERED_PACKETS as i32 { 0 } else { 2 });
            self.slots.iter_mut().for_each(|slot| {
                if slot.as_ref().is_some_and(|s| s.packet.sequence.wrapping_sub(self.next) > 2) {
                    *slot = None;
                }
            });
            self.due = Some(now);
        }
        self.measure(seq, now);
        self.slots[index] = Some(Slot { packet, arrived: now });
        true
    }

    fn measure(&mut self, seq: u32, now: Instant) {
        if let Some((last_seq, last)) = self.last_arrival {
            let span = seq.wrapping_sub(last_seq) as i32;
            if span <= 0 { return; }
            if span <= 4 {
                let delta = now.saturating_duration_since(last).abs_diff(FRAME * span as u32);
                self.jitter_us = (self.jitter_us * 7 + delta.as_micros().min(80_000) as u64) / 8;
                // One-frame hysteresis avoids oscillating on every arrival.
                if self.jitter_us > 3_500 && self.delay == FRAME {
                    self.delay = FRAME * 2;
                    if let Some(due) = self.due.as_mut() { *due += FRAME; }
                } else if self.jitter_us < 1_000 && self.delay > FRAME {
                    self.delay = FRAME;
                    if self.started && self.queued() > 0 {
                        self.slots[self.next as usize % MAX_BUFFERED_PACKETS] = None;
                        self.next = self.next.wrapping_add(1);
                    }
                }
            }
        }
        self.last_arrival = Some((seq, now));
    }

    /// Call once per device frame. FEC borrows the next packet's Bytes
    /// allocation without consuming that packet's own playout slot.
    pub fn pop(&mut self, now: Instant) -> Playout {
        let Some(due) = self.due else { return Playout::Silence };
        if now < due { return Playout::Silence; }
        self.due = Some(if now.saturating_duration_since(due) >= FRAME {
            now + FRAME
        } else { due + FRAME });
        self.started = true;
        let seq = self.next;
        self.next = seq.wrapping_add(1);
        if let Some(slot) = self.slots[seq as usize % MAX_BUFFERED_PACKETS].take()
            && slot.packet.sequence == seq
            && now.saturating_duration_since(slot.arrived) <= MAX_AGE
        {
            self.losses = 0;
            return Playout::Packet(slot.packet.payload);
        }
        if self.channel == AudioChannel::Mic
            && let Some(next) = &self.slots[self.next as usize % MAX_BUFFERED_PACKETS]
            && next.packet.sequence == self.next
            && now.saturating_duration_since(next.arrived) <= MAX_AGE
        {
            self.losses = 0;
            return Playout::Recover(next.packet.payload.clone());
        }
        self.losses = self.losses.saturating_add(1);
        if self.losses > MAX_PLC {
            self.due = None;
            self.last_arrival = None;
            self.slots.fill_with(|| None);
            return Playout::Silence;
        }
        Playout::Conceal { fade: self.losses == MAX_PLC }
    }
}

/// Decoder history belongs to exactly one epoch of one channel.
pub struct AudioPlayout {
    jitter: AudioJitterBuffer,
    decoder: AudioDecoder,
}

impl AudioPlayout {
    pub fn new(channel: AudioChannel) -> Result<Self, opusic_c::ErrorCode> {
        Ok(Self { jitter: AudioJitterBuffer::new(channel), decoder: AudioDecoder::new(channel)? })
    }

    pub fn clear(&mut self) {
        self.jitter = AudioJitterBuffer::new(self.jitter.channel);
        let _ = self.decoder.reset();
    }

    pub fn push(&mut self, packet: AudioPacket, now: Instant) -> bool {
        let previous = self.jitter.epoch();
        let accepted = self.jitter.push(packet, now);
        if previous != self.jitter.epoch() { let _ = self.decoder.reset(); }
        accepted
    }

    pub fn render(&mut self, now: Instant, output: &mut [i16]) {
        let frame = self.jitter.pop(now);
        let decoded = match &frame {
            Playout::Packet(data) => self.decoder.decode(Some(data), false, output),
            Playout::Recover(data) => self.decoder.decode(Some(data), true, output),
            Playout::Conceal { .. } => self.decoder.decode(None, false, output),
            Playout::Silence => { output.fill(0); return; }
        };
        if decoded.is_err() {
            output.fill(0);
        } else if matches!(frame, Playout::Conceal { fade: true }) {
            let count = output.len() as i32;
            for (i, sample) in output.iter_mut().enumerate() {
                *sample = (i32::from(*sample) * (count - 1 - i as i32) / count) as i16;
            }
        }
    }
}
