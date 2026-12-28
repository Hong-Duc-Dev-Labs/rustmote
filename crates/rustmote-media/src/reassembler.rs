//! Epoch-aware, bounded video frame reassembler with FEC recovery and
//! rate-limited PLI requests.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use bytes::Bytes;
use rustmote_proto::{Datagram, DatagramFlags, DatagramKind};

use crate::fec::{FEC_META_LEN, FecMeta, MAX_FEC_DATA_SHARDS, recover_shards};

pub const DEFAULT_MAX_FRAME_AGE_LAN: Duration = Duration::from_millis(80);
pub const DEFAULT_MAX_FRAME_AGE_WAN: Duration = Duration::from_millis(150);
pub const DEFAULT_PLI_MIN_INTERVAL: Duration = Duration::from_millis(250);
pub const DEFAULT_MAX_PENDING_FRAMES: usize = 4;
pub const DEFAULT_MAX_CHUNKS_PER_FRAME: usize = 4096;
pub const DEFAULT_MAX_FRAME_BYTES: usize = 8 * 1024 * 1024;

#[derive(Debug, Clone)]
pub struct ReassemblerConfig {
    pub max_frame_age: Duration,
    pub pli_min_interval: Duration,
    pub max_pending_frames: usize,
    pub max_chunks_per_frame: usize,
    /// Cap on total buffered bytes per frame (data chunks + FEC parity shards),
    /// and on shard-storage allocation during FEC recovery.
    pub max_frame_bytes: usize,
}

impl Default for ReassemblerConfig {
    fn default() -> Self {
        Self::wan()
    }
}

impl ReassemblerConfig {
    #[must_use]
    pub fn lan() -> Self {
        Self {
            max_frame_age: DEFAULT_MAX_FRAME_AGE_LAN,
            ..Self::defaults()
        }
    }

    #[must_use]
    pub fn wan() -> Self {
        Self {
            max_frame_age: DEFAULT_MAX_FRAME_AGE_WAN,
            ..Self::defaults()
        }
    }

    fn defaults() -> Self {
        Self {
            max_frame_age: DEFAULT_MAX_FRAME_AGE_WAN,
            pli_min_interval: DEFAULT_PLI_MIN_INTERVAL,
            max_pending_frames: DEFAULT_MAX_PENDING_FRAMES,
            max_chunks_per_frame: DEFAULT_MAX_CHUNKS_PER_FRAME,
            max_frame_bytes: DEFAULT_MAX_FRAME_BYTES,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AssembledFrame {
    pub monitor_id: u8,
    pub stream_gen: u8,
    pub frame_id: u32,
    pub flags: DatagramFlags,
    pub capture_ts_us: u64,
    pub data: Vec<u8>,
}

impl AssembledFrame {
    #[must_use]
    pub fn is_keyframe(&self) -> bool {
        self.flags.is_idr()
    }

    #[must_use]
    pub fn has_sps_pps(&self) -> bool {
        self.flags.has_sps_pps()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PliEvent {
    pub monitor_id: u8,
    pub last_good_frame_id: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReason {
    StaleStreamGen { got: u8, active: u8 },
    StaleFrameId { got: u32, last_good: u32 },
    InconsistentChunk(&'static str),
    TooManyChunks,
    FrameTooLarge,
    UnrecoverableFec,
}

#[derive(Debug, Clone, Default, PartialEq)]
pub struct PushOutcome {
    /// A fully reassembled (or FEC-recovered) frame, ready for the decoder.
    pub frame: Option<AssembledFrame>,
    /// `stream_gen` advanced: pending state was cleared; flush the decoder.
    pub flush_decoder: bool,
    /// Rate-limited PLI request on unrecoverable loss or stale partial frames.
    pub pli: Option<PliEvent>,
    /// Datagram dropped without affecting decoder state.
    pub dropped: Option<DropReason>,
}

#[derive(Debug)]
struct PendingFrame {
    monitor_id: u8,
    stream_gen: u8,
    frame_id: u32,
    flags: DatagramFlags,
    capture_ts_us: u64,
    first_seen: Instant,
    data_count: Option<u16>,
    data: BTreeMap<u16, Bytes>,
    /// Total buffered bytes across `data` and `parity`.
    bytes: usize,
    end_of_frame: bool,
    fec_meta: Option<FecMeta>,
    parity: BTreeMap<u16, Bytes>,
}

impl PendingFrame {
    fn assembled_flags(&self) -> DatagramFlags {
        let mut flags = self.flags;
        if self.end_of_frame {
            flags.insert(DatagramFlags::END_OF_FRAME);
        }
        flags
    }
}

enum EmitPlan {
    Wait,
    DataReady,
    FecRecover {
        data_count: usize,
        parity_count: usize,
        shard_len: usize,
        frame_len: usize,
    },
    Fail(DropReason),
}

/// Reassembles `VideoChunk` / `VideoFec` datagrams into H.264 access units.
pub struct FrameReassembler {
    config: ReassemblerConfig,
    active_gen: Option<u8>,
    pending: BTreeMap<u32, PendingFrame>,
    last_good_frame_id: Option<u32>,
    last_pli_at: Option<Instant>,
}

impl FrameReassembler {
    #[must_use]
    pub fn new(config: ReassemblerConfig) -> Self {
        Self {
            config,
            active_gen: None,
            pending: BTreeMap::new(),
            last_good_frame_id: None,
            last_pli_at: None,
        }
    }

    #[must_use]
    pub fn config(&self) -> &ReassemblerConfig {
        &self.config
    }

    #[must_use]
    pub fn active_stream_gen(&self) -> Option<u8> {
        self.active_gen
    }

    #[must_use]
    pub fn last_good_frame_id(&self) -> Option<u32> {
        self.last_good_frame_id
    }

    #[must_use]
    pub fn pending_frames(&self) -> usize {
        self.pending.len()
    }

    /// Expire stale partial frames, emit a rate-limited PLI if needed, and
    /// drain the next ready in-order frame.
    pub fn poll(&mut self, now: Instant) -> PushOutcome {
        let mut outcome = PushOutcome::default();
        self.expire(now, &mut outcome);
        self.try_emit_next_ready(now, &mut outcome);
        outcome
    }

    /// Process one received video datagram.
    pub fn push(&mut self, datagram: Datagram, now: Instant) -> PushOutcome {
        let mut outcome = PushOutcome::default();
        self.expire(now, &mut outcome);

        let header = datagram.header;
        if !matches!(
            header.kind,
            DatagramKind::VideoChunk | DatagramKind::VideoFec
        ) {
            outcome.dropped = Some(DropReason::InconsistentChunk("not a video datagram"));
            return outcome;
        }

        // Epoch gate: a newer stream_gen flushes decoder and pending state;
        // stale pre-resize/pre-rotation datagrams are dropped immediately.
        match self.active_gen {
            None => self.active_gen = Some(header.stream_gen),
            Some(active) if header.stream_gen != active => {
                let diff = header.stream_gen.wrapping_sub(active) as i8;
                if diff > 0 {
                    self.active_gen = Some(header.stream_gen);
                    self.pending.clear();
                    self.last_good_frame_id = None;
                    outcome.flush_decoder = true;
                } else {
                    outcome.dropped = Some(DropReason::StaleStreamGen {
                        got: header.stream_gen,
                        active,
                    });
                    return outcome;
                }
            }
            Some(_) => {}
        }

        if let Some(last_good) = self.last_good_frame_id {
            if header.frame_id <= last_good {
                outcome.dropped = Some(DropReason::StaleFrameId {
                    got: header.frame_id,
                    last_good,
                });
                return outcome;
            }
        }

        let chunk_count = header.chunk_count as usize;
        if chunk_count > self.config.max_chunks_per_frame {
            outcome.dropped = Some(DropReason::TooManyChunks);
            return outcome;
        }

        if !self.pending.contains_key(&header.frame_id)
            && self.pending.len() >= self.config.max_pending_frames
            && let Some((&oldest, _)) = self.pending.iter().next()
            && let Some(evicted) = self.pending.remove(&oldest)
        {
            self.note_loss(evicted.monitor_id, now, &mut outcome);
        }

        let existing_mismatch = self.pending.get(&header.frame_id).is_some_and(|p| {
            p.monitor_id != header.monitor_id || p.stream_gen != header.stream_gen
        });
        if existing_mismatch {
            self.pending.remove(&header.frame_id);
            outcome.dropped = Some(DropReason::InconsistentChunk("monitor/epoch mismatch"));
            return outcome;
        }

        let mut fatal: Option<DropReason> = None;
        {
            let pending = self
                .pending
                .entry(header.frame_id)
                .or_insert_with(|| PendingFrame {
                    monitor_id: header.monitor_id,
                    stream_gen: header.stream_gen,
                    frame_id: header.frame_id,
                    flags: DatagramFlags::EMPTY,
                    capture_ts_us: header.capture_ts_us,
                    first_seen: now,
                    data_count: None,
                    data: BTreeMap::new(),
                    bytes: 0,
                    end_of_frame: false,
                    fec_meta: None,
                    parity: BTreeMap::new(),
                });

            match header.kind {
                DatagramKind::VideoChunk => {
                    if let Some(existing) = pending.data_count {
                        if existing != header.chunk_count {
                            fatal = Some(DropReason::InconsistentChunk("chunk_count mismatch"));
                        }
                    } else if let Some(meta) = pending.fec_meta {
                        if meta.data_count != header.chunk_count {
                            fatal = Some(DropReason::InconsistentChunk("chunk_count vs FEC meta"));
                        } else {
                            pending.data_count = Some(header.chunk_count);
                        }
                    } else {
                        pending.data_count = Some(header.chunk_count);
                    }
                    if fatal.is_none() {
                        if header.flags.is_idr() {
                            pending.flags.insert(DatagramFlags::IDR);
                        }
                        if header.flags.has_sps_pps() {
                            pending.flags.insert(DatagramFlags::HAS_SPS_PPS);
                        }
                        if header.flags.is_end_of_frame() {
                            pending.end_of_frame = true;
                        }
                        let payload_len = datagram.payload.len();
                        if pending.data.contains_key(&header.chunk_idx) {
                            // Duplicate chunk: keep the first copy and do not
                            // alter byte accounting or fail near the cap.
                        } else if pending.bytes + payload_len > self.config.max_frame_bytes {
                            fatal = Some(DropReason::FrameTooLarge);
                        } else {
                            pending.data.insert(header.chunk_idx, datagram.payload);
                            pending.bytes += payload_len;
                        }
                    }
                }
                DatagramKind::VideoFec => {
                    match FecMeta::decode(&datagram.payload) {
                        Err(_) => {
                            fatal = Some(DropReason::InconsistentChunk("invalid FEC meta"));
                        }
                        Ok(meta) => {
                            if meta.data_count as usize + meta.parity_count as usize != chunk_count
                            {
                                fatal = Some(DropReason::InconsistentChunk(
                                    "FEC chunk_count mismatch",
                                ));
                            } else if header.chunk_idx >= meta.parity_count {
                                fatal = Some(DropReason::InconsistentChunk(
                                    "parity_idx out of range",
                                ));
                            } else if pending
                                .data_count
                                .is_some_and(|existing| existing != meta.data_count)
                            {
                                fatal = Some(DropReason::InconsistentChunk("data_count mismatch"));
                            } else if pending.fec_meta.is_some_and(|existing| existing != meta) {
                                fatal = Some(DropReason::InconsistentChunk("FEC meta mismatch"));
                            } else if meta.frame_len as usize > self.config.max_frame_bytes {
                                fatal = Some(DropReason::FrameTooLarge);
                            } else {
                                if header.flags.is_idr() {
                                    pending.flags.insert(DatagramFlags::IDR);
                                }
                                if header.flags.has_sps_pps() {
                                    pending.flags.insert(DatagramFlags::HAS_SPS_PPS);
                                }
                                pending.data_count = Some(meta.data_count);
                                pending.fec_meta = Some(meta);
                                let parity_shard = datagram.payload.slice(FEC_META_LEN..);
                                if parity_shard.is_empty() {
                                    fatal = Some(DropReason::InconsistentChunk(
                                        "empty parity shard",
                                    ));
                                } else if pending.parity.contains_key(&header.chunk_idx) {
                                    // Duplicate parity shard: keep the first copy.
                                } else if pending.bytes + parity_shard.len()
                                    > self.config.max_frame_bytes
                                {
                                    fatal = Some(DropReason::FrameTooLarge);
                                } else {
                                    pending.bytes += parity_shard.len();
                                    pending.parity.insert(header.chunk_idx, parity_shard);
                                }
                            }
                        }
                    }
                }
                _ => {}
            }
        }

        if let Some(reason) = fatal {
            self.pending.remove(&header.frame_id);
            self.note_loss(header.monitor_id, now, &mut outcome);
            if outcome.dropped.is_none() {
                outcome.dropped = Some(reason);
            }
            return outcome;
        }

        if let Err(reason) = self.try_emit(header.frame_id, &mut outcome) {
            self.pending.remove(&header.frame_id);
            self.note_loss(header.monitor_id, now, &mut outcome);
            if outcome.dropped.is_none() {
                outcome.dropped = Some(reason);
            }
        }
        // If the current datagram did not emit, an older frame may now be the
        // oldest ready frame (e.g. after eviction/expiry of a blocker).
        if outcome.frame.is_none() {
            self.try_emit_next_ready(now, &mut outcome);
        }
        outcome
    }

    fn expire(&mut self, now: Instant, outcome: &mut PushOutcome) {
        let max_age = self.config.max_frame_age;
        let stale: Vec<u32> = self
            .pending
            .iter()
            .filter(|(_, frame)| now.saturating_duration_since(frame.first_seen) > max_age)
            .map(|(&frame_id, _)| frame_id)
            .collect();
        for frame_id in stale {
            if let Some(frame) = self.pending.remove(&frame_id) {
                self.note_loss(frame.monitor_id, now, outcome);
            }
        }
    }

    /// Attempt to emit the oldest pending frame if it is complete and in order.
    fn try_emit_next_ready(&mut self, now: Instant, outcome: &mut PushOutcome) {
        if outcome.frame.is_some() {
            return;
        }
        let Some((&oldest, first)) = self.pending.iter().next() else {
            return;
        };
        let monitor_id = first.monitor_id;
        if let Err(reason) = self.try_emit(oldest, outcome) {
            self.pending.remove(&oldest);
            self.note_loss(monitor_id, now, outcome);
            if outcome.dropped.is_none() {
                outcome.dropped = Some(reason);
            }
        }
    }

    fn note_loss(&mut self, monitor_id: u8, now: Instant, outcome: &mut PushOutcome) {
        if outcome.pli.is_some() {
            return;
        }
        let allowed = match self.last_pli_at {
            None => true,
            Some(last) => now.saturating_duration_since(last) >= self.config.pli_min_interval,
        };
        if allowed {
            self.last_pli_at = Some(now);
            outcome.pli = Some(PliEvent {
                monitor_id,
                last_good_frame_id: self.last_good_frame_id.unwrap_or(0),
            });
        }
    }

    fn plan_emit(&self, frame_id: u32) -> EmitPlan {
        let Some(pending) = self.pending.get(&frame_id) else {
            return EmitPlan::Wait;
        };
        let Some(data_count) = pending.data_count else {
            return EmitPlan::Wait;
        };
        // Gate P-frame emission on in-order frame_id delivery: a completed frame
        // must not jump ahead of an older in-flight frame (H.264 reference order).
        let blocked_by_older =
            !pending.flags.is_idr() && self.pending.range(..frame_id).next().is_some();
        let n = data_count as usize;
        if pending.data.len() == n && pending.end_of_frame {
            return if blocked_by_older {
                EmitPlan::Wait
            } else {
                EmitPlan::DataReady
            };
        }
        let Some(meta) = pending.fec_meta else {
            return EmitPlan::Wait;
        };
        if pending.data.len() == n {
            // All data present but END_OF_FRAME missing: wait for expiry.
            return EmitPlan::Wait;
        }
        let parity_count = meta.parity_count as usize;
        if parity_count == 0 || n + parity_count > 255 || n > MAX_FEC_DATA_SHARDS {
            return EmitPlan::Wait;
        }
        let missing_data = n - pending.data.len();
        if pending.parity.len() < missing_data || pending.parity.is_empty() {
            return EmitPlan::Wait;
        }

        let mut shard_len: Option<usize> = None;
        for shard in pending.parity.values() {
            match shard_len {
                None => shard_len = Some(shard.len()),
                Some(len) if len == shard.len() => {}
                Some(_) => {
                    return EmitPlan::Fail(DropReason::InconsistentChunk(
                        "parity shard length mismatch",
                    ));
                }
            }
        }
        let shard_len = shard_len.unwrap_or(0);
        if shard_len == 0 {
            return EmitPlan::Fail(DropReason::InconsistentChunk("empty parity shard"));
        }
        for (&idx, chunk) in &pending.data {
            if (idx as usize) + 1 < n && chunk.len() != shard_len {
                return EmitPlan::Fail(DropReason::InconsistentChunk(
                    "data shard length mismatch",
                ));
            }
            if chunk.len() > shard_len {
                return EmitPlan::Fail(DropReason::InconsistentChunk(
                    "data shard exceeds parity length",
                ));
            }
        }
        let frame_len = meta.frame_len as usize;
        if frame_len == 0 || frame_len > self.config.max_frame_bytes {
            return EmitPlan::Fail(DropReason::FrameTooLarge);
        }
        if frame_len > n * shard_len {
            return EmitPlan::Fail(DropReason::InconsistentChunk(
                "frame_len exceeds shard capacity",
            ));
        }
        // Reject recovery plans whose padded shard workspace would exceed the
        // per-frame memory budget before allocating it.
        let Some(shard_workspace) = (n + parity_count).checked_mul(shard_len) else {
            return EmitPlan::Fail(DropReason::FrameTooLarge);
        };
        if shard_workspace > self.config.max_frame_bytes {
            return EmitPlan::Fail(DropReason::FrameTooLarge);
        }
        if blocked_by_older {
            return EmitPlan::Wait;
        }
        EmitPlan::FecRecover {
            data_count: n,
            parity_count,
            shard_len,
            frame_len,
        }
    }

    fn try_emit(&mut self, frame_id: u32, outcome: &mut PushOutcome) -> Result<(), DropReason> {
        match self.plan_emit(frame_id) {
            EmitPlan::Wait => Ok(()),
            EmitPlan::Fail(reason) => Err(reason),
            EmitPlan::DataReady => {
                let Some(pending) = self.pending.remove(&frame_id) else {
                    return Ok(());
                };
                let Some(data_count) = pending.data_count else {
                    return Ok(());
                };
                let n = data_count as usize;
                let mut data = Vec::with_capacity(pending.bytes);
                for idx in 0..n {
                    let Some(chunk) = pending.data.get(&(idx as u16)) else {
                        return Err(DropReason::InconsistentChunk("missing data chunk"));
                    };
                    data.extend_from_slice(chunk);
                }
                if data.len() > self.config.max_frame_bytes {
                    return Err(DropReason::FrameTooLarge);
                }
                let frame = AssembledFrame {
                    monitor_id: pending.monitor_id,
                    stream_gen: pending.stream_gen,
                    frame_id: pending.frame_id,
                    flags: pending.assembled_flags(),
                    capture_ts_us: pending.capture_ts_us,
                    data,
                };
                self.finish_frame(frame, outcome);
                Ok(())
            }
            EmitPlan::FecRecover {
                data_count,
                parity_count,
                shard_len,
                frame_len,
            } => {
                let Some(pending) = self.pending.remove(&frame_id) else {
                    return Ok(());
                };
                let mut shards: Vec<Option<Vec<u8>>> = vec![None; data_count + parity_count];
                for idx in 0..data_count {
                    if let Some(chunk) = pending.data.get(&(idx as u16)) {
                        let mut padded = Vec::with_capacity(shard_len);
                        padded.extend_from_slice(chunk);
                        padded.resize(shard_len, 0);
                        shards[idx] = Some(padded);
                    }
                }
                for (&parity_idx, shard) in &pending.parity {
                    let slot = data_count + parity_idx as usize;
                    if slot < shards.len() {
                        shards[slot] = Some(shard.to_vec());
                    }
                }
                recover_shards(data_count, parity_count, &mut shards)
                    .map_err(|_| DropReason::UnrecoverableFec)?;
                let mut data = Vec::with_capacity(frame_len);
                for shard in shards.iter().take(data_count) {
                    let Some(shard) = shard else {
                        return Err(DropReason::UnrecoverableFec);
                    };
                    data.extend_from_slice(shard);
                }
                data.truncate(frame_len);
                let frame = AssembledFrame {
                    monitor_id: pending.monitor_id,
                    stream_gen: pending.stream_gen,
                    frame_id: pending.frame_id,
                    flags: pending.assembled_flags(),
                    capture_ts_us: pending.capture_ts_us,
                    data,
                };
                self.finish_frame(frame, outcome);
                Ok(())
            }
        }
    }

    fn finish_frame(&mut self, frame: AssembledFrame, outcome: &mut PushOutcome) {
        self.last_good_frame_id = Some(frame.frame_id);
        // A delivered keyframe resets decoder state, so older partial frames
        // are obsolete. Without a keyframe, keep them pending so expiry emits
        // a rate-limited PLI instead of silently corrupting the reference chain.
        if frame.is_keyframe() {
            self.pending.retain(|&id, _| id > frame.frame_id);
        }
        outcome.frame = Some(frame);
    }
}
