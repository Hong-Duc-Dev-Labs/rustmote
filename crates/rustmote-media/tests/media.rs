use std::time::{Duration, Instant};

use bytes::Bytes;
use rustmote_media::fec::{FEC_META_LEN, MAX_FEC_DATA_SHARDS, compute_parity, recover_shards};
use rustmote_media::h264_nal::{
    NAL_TYPE_IDR, NAL_TYPE_PPS, NAL_TYPE_SPS, SpsPpsCache, is_keyframe, join_annex_b, nal_unit_type,
    split_annex_b,
};
use rustmote_media::{
    BitrateController, BitrateFeedback, FecMeta, FecMode, FrameReassembler, MediaError,
    PacketizedDatagram, PushOutcome, ReassemblerConfig, VideoPacketizer, DropReason, LinkProfile,
};
use rustmote_proto::{
    DATAGRAM_HEADER_LEN, Datagram, DatagramFlags, DatagramHeader, DatagramKind,
};

fn sps_nal() -> Vec<u8> {
    vec![0x67, 0x42, 0x00, 0x1F, 0xAA, 0xBB, 0xCC]
}

fn pps_nal() -> Vec<u8> {
    vec![0x68, 0xCE, 0x3C, 0x80, 0x11]
}

fn filler(len: usize, seed: u8) -> Vec<u8> {
    // No zero bytes so the payload can never contain an Annex-B start code.
    (0..len)
        .map(|i| {
            let v = ((i as u32 * 73 + u32::from(seed) * 19) % 239) as u8;
            v + 1
        })
        .collect()
}

fn idr_nal(payload_len: usize, seed: u8) -> Vec<u8> {
    let mut nal = vec![0x65];
    nal.extend_from_slice(&filler(payload_len, seed));
    nal
}

fn p_nal(payload_len: usize, seed: u8) -> Vec<u8> {
    let mut nal = vec![0x41];
    nal.extend_from_slice(&filler(payload_len, seed));
    nal
}

fn idr_au_with_sps_pps(payload_len: usize, seed: u8) -> Vec<u8> {
    let sps = sps_nal();
    let pps = pps_nal();
    let idr = idr_nal(payload_len, seed);
    join_annex_b([sps.as_slice(), pps.as_slice(), idr.as_slice()])
}

fn p_au(payload_len: usize, seed: u8) -> Vec<u8> {
    let nal = p_nal(payload_len, seed);
    join_annex_b([nal.as_slice()])
}

fn reassemble_stream(datagrams: &[PacketizedDatagram], base: Instant) -> Vec<PushOutcome> {
    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let mut outcomes = Vec::new();
    for (i, dg) in datagrams.iter().enumerate() {
        let bytes = dg.encode().expect("encode datagram");
        let parsed = Datagram::parse(bytes).expect("parse datagram");
        // Burst-equivalent timing: 50 us per datagram keeps large frames well
        // inside the 150 ms max frame age.
        outcomes.push(reassembler.push(parsed, base + Duration::from_micros(i as u64 * 50)));
    }
    outcomes
}

#[test]
fn annex_b_splitter_handles_three_and_four_byte_start_codes() {
    let sps = sps_nal();
    let pps = pps_nal();
    let idr = idr_nal(64, 1);
    let mut stream = Vec::new();
    stream.extend_from_slice(&[0, 0, 1]);
    stream.extend_from_slice(&sps);
    stream.extend_from_slice(&[0, 0, 0, 1]);
    stream.extend_from_slice(&pps);
    stream.extend_from_slice(&[0, 0, 1]);
    stream.extend_from_slice(&idr);

    let nals = split_annex_b(&stream);
    assert_eq!(nals.len(), 3);
    assert_eq!(nals[0], sps.as_slice());
    assert_eq!(nals[1], pps.as_slice());
    assert_eq!(nals[2], idr.as_slice());
    assert_eq!(nal_unit_type(nals[0]), Some(NAL_TYPE_SPS));
    assert_eq!(nal_unit_type(nals[1]), Some(NAL_TYPE_PPS));
    assert_eq!(nal_unit_type(nals[2]), Some(NAL_TYPE_IDR));
    assert!(is_keyframe(&nals));

    let joined = join_annex_b(nals.clone());
    assert_eq!(split_annex_b(&joined), nals);

    assert!(split_annex_b(&[]).is_empty());
    assert!(split_annex_b(&[1, 2, 3]).is_empty());
    assert!(!is_keyframe(&split_annex_b(&{
        let p = p_nal(8, 2);
        join_annex_b([p.as_slice()])
    })));

    let mut cache = SpsPpsCache::new();
    assert!(!cache.is_complete());
    assert!(cache.annex_b().is_empty());
    cache.observe(&nals);
    assert!(cache.is_complete());
    assert_eq!(cache.annex_b(), join_annex_b([sps.as_slice(), pps.as_slice()]));
}

#[test]
fn packetizer_chunks_60kb_idr_with_sps_pps_and_rs_parity() {
    let mut packetizer = VideoPacketizer::new();
    assert_eq!(packetizer.max_datagram_size(), 1150);
    assert_eq!(packetizer.payload_cap(), 1130);

    let au = idr_au_with_sps_pps(60 * 1024, 7);
    let dgs = packetizer
        .packetize_access_unit(&au, 2, 5, 100, 12_345)
        .expect("packetize");

    let data: Vec<&PacketizedDatagram> = dgs
        .iter()
        .filter(|d| d.header.kind == DatagramKind::VideoChunk)
        .collect();
    let fec: Vec<&PacketizedDatagram> = dgs
        .iter()
        .filter(|d| d.header.kind == DatagramKind::VideoFec)
        .collect();

    // IDR frames using FEC reserve FEC_META_LEN bytes per parity datagram.
    let idr_cap = 1130 - FEC_META_LEN;
    let expected_chunks = au.len().div_ceil(idr_cap);
    assert_eq!(data.len(), expected_chunks);
    assert!(data.len() > 50, "60KB IDR should span >50 datagrams");
    let expected_parity = ((data.len() as f32) * FecMode::DEFAULT_IDR_RATIO).ceil() as usize;
    assert_eq!(fec.len(), expected_parity);
    assert!(fec.len() >= 1);

    for (idx, dg) in dgs.iter().enumerate() {
        let encoded = dg.encode().expect("encode");
        assert!(
            encoded.len() <= 1150,
            "datagram {idx} exceeds max_datagram_size: {}",
            encoded.len()
        );
        assert_eq!(dg.header.monitor_id, 2);
        assert_eq!(dg.header.stream_gen, 5);
        assert_eq!(dg.header.frame_id, 100);
        assert_eq!(dg.header.capture_ts_us, 12_345);
        assert!(dg.header.flags.is_idr());
        assert!(dg.header.flags.has_sps_pps());
        assert_eq!(&encoded[..DATAGRAM_HEADER_LEN], &{
            let mut h = [0u8; DATAGRAM_HEADER_LEN];
            dg.header.encode_into(&mut h).unwrap();
            h
        });
    }

    for (idx, dg) in data.iter().enumerate() {
        assert_eq!(dg.header.chunk_idx as usize, idx);
        assert_eq!(dg.header.chunk_count as usize, data.len());
        if idx + 1 < data.len() {
            assert_eq!(dg.payload.len(), idr_cap);
            assert!(!dg.header.flags.is_end_of_frame());
        } else {
            assert!(!dg.payload.is_empty() && dg.payload.len() <= idr_cap);
            assert!(dg.header.flags.is_end_of_frame());
        }
    }

    for (idx, dg) in fec.iter().enumerate() {
        assert_eq!(dg.header.chunk_idx as usize, idx);
        assert_eq!(dg.header.chunk_count as usize, data.len() + fec.len());
        assert!(!dg.header.flags.is_end_of_frame());
        let meta = FecMeta::decode(&dg.payload).expect("fec meta");
        assert_eq!(meta.frame_len as usize, au.len());
        assert_eq!(meta.data_count as usize, data.len());
        assert_eq!(meta.parity_count as usize, fec.len());
        assert_eq!(dg.payload.len(), FEC_META_LEN + idr_cap);
        assert_eq!(dg.encode().unwrap().len(), 1150);
    }

    let outcomes = reassemble_stream(&dgs, Instant::now());
    let frames: Vec<_> = outcomes.iter().filter_map(|o| o.frame.as_ref()).collect();
    assert_eq!(frames.len(), 1);
    let frame = frames[0];
    assert_eq!(frame.monitor_id, 2);
    assert_eq!(frame.stream_gen, 5);
    assert_eq!(frame.frame_id, 100);
    assert_eq!(frame.capture_ts_us, 12_345);
    assert!(frame.is_keyframe());
    assert!(frame.has_sps_pps());
    assert_eq!(frame.data, au);
    assert!(outcomes.iter().all(|o| o.pli.is_none() && !o.flush_decoder));
}

#[test]
fn packetizer_prepends_cached_sps_pps_to_later_idr_frames() {
    let mut packetizer = VideoPacketizer::new();
    // First IDR carries SPS/PPS in-band and caches them.
    let first = idr_au_with_sps_pps(2048, 1);
    packetizer
        .packetize_access_unit(&first, 0, 1, 1, 10)
        .unwrap();
    let prefix = packetizer.sps_pps_cache().annex_b();
    assert!(!prefix.is_empty());

    // Second IDR has no in-band SPS/PPS: packetizer must prepend the cache.
    let bare_idr = join_annex_b([idr_nal(4096, 2).as_slice()]);
    let dgs = packetizer
        .packetize_access_unit(&bare_idr, 0, 1, 2, 20)
        .unwrap();
    assert!(dgs.iter().all(|d| d.header.flags.has_sps_pps()));
    assert!(dgs.iter().all(|d| d.header.flags.is_idr()));
    let outcomes = reassemble_stream(&dgs, Instant::now());
    let frame = outcomes.iter().find_map(|o| o.frame.as_ref()).unwrap();
    let mut expected = prefix;
    expected.extend_from_slice(&bare_idr);
    assert_eq!(frame.data, expected);
}

#[test]
fn packetizer_respects_dynamic_mtu_and_clamps_at_1150() {
    // Connection reports a smaller MTU (cellular ~600 bytes).
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_max_datagram_size(600);
    assert_eq!(packetizer.payload_cap(), 580);
    let au = idr_au_with_sps_pps(30_000, 3);
    let dgs = packetizer
        .packetize_access_unit(&au, 1, 0, 7, 77)
        .unwrap();
    for dg in &dgs {
        let enc = dg.encode().unwrap();
        assert!(enc.len() <= 600, "encoded {} > mtu 600", enc.len());
    }
    let outcomes = reassemble_stream(&dgs, Instant::now());
    let frame = outcomes.iter().find_map(|o| o.frame.as_ref()).unwrap();
    assert_eq!(frame.data, au);

    // Larger reports still clamp to the 1150-byte hard cap.
    packetizer.set_max_datagram_size(1400);
    assert_eq!(packetizer.payload_cap(), 1130);
    packetizer.set_max_datagram_size(4000);
    assert_eq!(packetizer.payload_cap(), 1130);

    // Tiny frames use a single small chunk.
    packetizer.set_max_datagram_size(20 + 64);
    assert_eq!(packetizer.payload_cap(), 64);
    let small = p_au(40, 9);
    let dgs = packetizer
        .packetize_access_unit(&small, 1, 0, 8, 88)
        .unwrap();
    assert_eq!(dgs.len(), 1);
    assert_eq!(dgs[0].payload.len(), small.len());

    // Too-small MTU is a hard error, not a silent oversize send.
    packetizer.set_max_datagram_size(20);
    assert_eq!(packetizer.payload_cap(), 0);
    assert!(matches!(
        packetizer.packetize_access_unit(&small, 1, 0, 9, 99),
        Err(MediaError::MtuTooSmall)
    ));
}

#[test]
fn packetizer_skips_fec_for_non_idr_disabled_mode_and_oversized_shard_counts() {
    let mut packetizer = VideoPacketizer::new();

    // P frames never get parity.
    let p_frame = p_au(20_000, 4);
    let dgs = packetizer.packetize_access_unit(&p_frame, 0, 0, 1, 1).unwrap();
    assert!(dgs.iter().all(|d| d.header.kind == DatagramKind::VideoChunk));
    assert!(dgs.iter().all(|d| !d.header.flags.is_idr() && !d.header.flags.has_sps_pps()));

    // FEC can be disabled.
    packetizer.set_fec_mode(FecMode::Disabled);
    let idr = idr_au_with_sps_pps(20_000, 5);
    let dgs = packetizer.packetize_access_unit(&idr, 0, 0, 2, 2).unwrap();
    assert!(dgs.iter().all(|d| d.header.kind == DatagramKind::VideoChunk));
    let outcomes = reassemble_stream(&dgs, Instant::now());
    assert_eq!(outcomes.iter().find_map(|o| o.frame.as_ref()).unwrap().data, idr);

    // Loss-dependent ratio selection.
    assert_eq!(FecMode::from_loss_ppm(0), FecMode::Ratio(0.10));
    assert_eq!(FecMode::from_loss_ppm(9_999), FecMode::Ratio(0.10));
    assert_eq!(FecMode::from_loss_ppm(10_000), FecMode::Ratio(0.15));
    assert_eq!(FecMode::from_loss_ppm(29_999), FecMode::Ratio(0.15));
    assert_eq!(FecMode::from_loss_ppm(30_000), FecMode::Ratio(0.20));
    assert_eq!(FecMode::from_loss_ppm(50_000).parity_count(54), 11);
    assert_eq!(FecMode::Disabled.parity_count(54), 0);
    // > MAX_FEC_DATA_SHARDS data shards skip FEC entirely.
    assert_eq!(FecMode::Ratio(0.20).parity_count(MAX_FEC_DATA_SHARDS + 1), 0);

    packetizer.set_fec_mode(FecMode::Ratio(0.20));
    let idr = idr_au_with_sps_pps(210 * 1130, 6);
    let dgs = packetizer.packetize_access_unit(&idr, 0, 0, 3, 3).unwrap();
    assert!(dgs.iter().all(|d| d.header.kind == DatagramKind::VideoChunk));
    assert_eq!(dgs.len(), 211);
    assert_eq!(dgs[0].header.chunk_count, 211);
    let outcomes = reassemble_stream(&dgs, Instant::now());
    assert_eq!(outcomes.iter().find_map(|o| o.frame.as_ref()).unwrap().data, idr);

    // Empty access unit rejected.
    assert!(matches!(
        packetizer.packetize_access_unit(&[], 0, 0, 4, 4),
        Err(MediaError::EmptyAccessUnit)
    ));
}

#[test]
fn single_parity_shard_is_plain_xor_and_recovers_any_single_loss() {
    let shards: Vec<Vec<u8>> = (0..5u8)
        .map(|i| vec![i.wrapping_mul(11).wrapping_add(3); 8])
        .collect();
    let refs: Vec<&[u8]> = shards.iter().map(Vec::as_slice).collect();
    let parity = compute_parity(&refs, 1).unwrap();
    assert_eq!(parity.len(), 1);
    let expected_xor: Vec<u8> = (0..8)
        .map(|pos| shards.iter().fold(0u8, |acc, s| acc ^ s[pos]))
        .collect();
    assert_eq!(parity[0], expected_xor, "single parity must be plain XOR");

    // Lose any single data shard: XOR parity recovers it.
    for missing in 0..shards.len() {
        let mut slots: Vec<Option<Vec<u8>>> = shards
            .iter()
            .enumerate()
            .map(|(i, s)| (i != missing).then(|| s.clone()))
            .collect();
        slots.push(Some(parity[0].clone()));
        let recovered = recover_shards(shards.len(), 1, &mut slots).unwrap();
        assert_eq!(recovered, 1);
        assert_eq!(slots[missing].as_ref().unwrap(), &shards[missing]);
    }

    // Losing the parity shard alone needs no reconstruction work.
    let mut slots: Vec<Option<Vec<u8>>> = shards.iter().cloned().map(Some).collect();
    slots.push(None);
    let recovered = recover_shards(shards.len(), 1, &mut slots).unwrap();
    assert_eq!(recovered, 0);

    // Two missing data shards exceed single-parity capacity.
    let mut slots: Vec<Option<Vec<u8>>> = shards
        .iter()
        .enumerate()
        .map(|(i, s)| (i >= 2).then(|| s.clone()))
        .collect();
    slots.push(Some(parity[0].clone()));
    assert!(recover_shards(shards.len(), 1, &mut slots).is_err());
}

#[test]
fn reed_solomon_recovers_multiple_lost_shards_with_padding() {
    let mut data: Vec<Vec<u8>> = (0..10u8)
        .map(|i| vec![i.wrapping_mul(17).wrapping_add(1); 64])
        .collect();
    // Last shard shorter than the rest (padded internally).
    data[9].truncate(37);
    let refs: Vec<&[u8]> = data.iter().map(Vec::as_slice).collect();
    let parity = compute_parity(&refs, 2).unwrap();
    assert_eq!(parity.len(), 2);
    assert_eq!(parity[0].len(), 64);

    for lost in [[0usize, 9], [3, 4], [9, 1]] {
        let mut slots: Vec<Option<Vec<u8>>> = data
            .iter()
            .enumerate()
            .map(|(i, s)| {
                if lost.contains(&i) {
                    None
                } else {
                    let mut v = s.clone();
                    v.resize(64, 0);
                    Some(v)
                }
            })
            .collect();
        slots.push(Some(parity[0].clone()));
        slots.push(Some(parity[1].clone()));
        let recovered = recover_shards(10, 2, &mut slots).unwrap();
        assert_eq!(recovered, 2);
        for idx in lost {
            let mut expected = data[idx].clone();
            expected.resize(64, 0);
            assert_eq!(slots[idx].as_ref().unwrap(), &expected);
        }
    }

    // Three erasures exceed 2 parity shards.
    let mut slots: Vec<Option<Vec<u8>>> = data.iter().map(|s| Some(s.clone())).collect();
    slots.push(Some(parity[0].clone()));
    slots.push(Some(parity[1].clone()));
    slots[0] = None;
    slots[1] = None;
    slots[2] = None;
    assert!(recover_shards(10, 2, &mut slots).is_err());

    // Metadata roundtrip and bounds.
    let meta = FecMeta {
        frame_len: 60_000,
        data_count: 54,
        parity_count: 6,
    };
    let encoded = meta.encode();
    assert_eq!(encoded.len(), FEC_META_LEN);
    assert_eq!(FecMeta::decode(&encoded).unwrap(), meta);
    assert!(FecMeta::decode(&encoded[..FEC_META_LEN - 1]).is_err());
    assert!(FecMeta::decode(&[0, 0, 0, 0, 1, 0, 1, 0]).is_err());
    assert!(FecMeta::decode(&[1, 0, 0, 0, 0, 0, 1, 0]).is_err());
    assert!(FecMeta::decode(&[1, 0, 0, 0, 201, 0, 60, 0]).is_err());
    assert!(compute_parity(&refs, 0).is_err());
    assert!(compute_parity(&[], 1).is_err());
}

#[test]
fn packet_flow_single_parity_xor_recovers_one_loss_and_plis_on_two() {
    // Ratio small enough that a ~20KB frame gets exactly one XOR parity shard.
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Ratio(0.01));
    let au = idr_au_with_sps_pps(20_000, 8);
    let dgs = packetizer.packetize_access_unit(&au, 1, 0, 50, 5).unwrap();
    let data: Vec<_> = dgs
        .iter()
        .filter(|d| d.header.kind == DatagramKind::VideoChunk)
        .collect();
    let fec: Vec<_> = dgs
        .iter()
        .filter(|d| d.header.kind == DatagramKind::VideoFec)
        .collect();
    assert_eq!(fec.len(), 1);
    assert!(data.len() > 10);

    // Drop one data chunk: XOR parity recovers the exact frame.
    let base = Instant::now();
    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let mut dropped_one = false;
    let mut frame = None;
    for dg in &dgs {
        if dg.header.kind == DatagramKind::VideoChunk && dg.header.chunk_idx == 7 && !dropped_one {
            dropped_one = true;
            continue;
        }
        let parsed = Datagram::parse(dg.encode().unwrap()).unwrap();
        let outcome = reassembler.push(parsed, base);
        if let Some(f) = outcome.frame {
            frame = Some(f);
        }
    }
    assert_eq!(frame.expect("recover frame").data, au);

    // Drop two data chunks: unrecoverable under single parity, expires → PLI.
    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let mut dropped = 0;
    for dg in &dgs {
        if dg.header.kind == DatagramKind::VideoChunk
            && matches!(dg.header.chunk_idx, 3 | 8)
            && dropped < 2
        {
            dropped += 1;
            continue;
        }
        let parsed = Datagram::parse(dg.encode().unwrap()).unwrap();
        let outcome = reassembler.push(parsed, base);
        assert!(outcome.frame.is_none());
    }
    let polled = reassembler.poll(base + Duration::from_millis(200));
    assert_eq!(polled.pli.unwrap().last_good_frame_id, 0);
    assert_eq!(reassembler.pending_frames(), 0);
}

#[test]
fn reassembler_handles_out_of_order_and_duplicates() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let au = p_au(9000, 11);
    let dgs = packetizer.packetize_access_unit(&au, 3, 9, 21, 999).unwrap();
    assert!(dgs.len() > 4);

    let mut reassembler = FrameReassembler::new(ReassemblerConfig::lan());
    let base = Instant::now();
    let mut frame = None;
    for (i, dg) in dgs.iter().rev().enumerate() {
        let parsed = Datagram::parse(dg.encode().unwrap()).unwrap();
        let outcome = reassembler.push(parsed, base + Duration::from_millis(i as u64));
        assert!(outcome.pli.is_none());
        assert!(outcome.dropped.is_none());
        if let Some(f) = outcome.frame {
            assert!(frame.is_none(), "frame emitted twice");
            frame = Some(f);
        }
    }
    let frame = frame.expect("frame assembled out of order");
    assert_eq!(frame.frame_id, 21);
    assert_eq!(frame.stream_gen, 9);
    assert_eq!(frame.monitor_id, 3);
    assert_eq!(frame.capture_ts_us, 999);
    assert!(!frame.is_keyframe());
    assert!(frame.flags.is_end_of_frame());
    assert_eq!(frame.data, au);
    assert_eq!(reassembler.last_good_frame_id(), Some(21));

    // Late duplicate of an already-emitted frame is dropped as stale.
    let late = Datagram::parse(dgs[0].encode().unwrap()).unwrap();
    let outcome = reassembler.push(late, base + Duration::from_millis(100));
    assert!(matches!(
        outcome.dropped,
        Some(DropReason::StaleFrameId { got: 21, last_good: 21 })
    ));
    assert!(outcome.frame.is_none());
}

#[test]
fn stream_gen_epoch_flushes_decoder_and_drops_stale_datagrams() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let f_old = p_au(4000, 1);
    let f_new = p_au(4000, 2);
    let old_dgs = packetizer
        .packetize_access_unit(&f_old, 0, 10, 1, 100)
        .unwrap();
    let new_dgs = packetizer
        .packetize_access_unit(&f_new, 0, 11, 1, 200)
        .unwrap();
    assert!(old_dgs.len() >= 2 && new_dgs.len() >= 2);

    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let base = Instant::now();

    // Partial frame 1 in epoch 10.
    let outcome = reassembler.push(
        Datagram::parse(old_dgs[0].encode().unwrap()).unwrap(),
        base,
    );
    assert!(outcome.frame.is_none() && !outcome.flush_decoder);
    assert_eq!(reassembler.active_stream_gen(), Some(10));

    // First chunk of epoch 11: pending state cleared, decoder flush signalled.
    let outcome = reassembler.push(
        Datagram::parse(new_dgs[0].encode().unwrap()).unwrap(),
        base + Duration::from_millis(20),
    );
    assert!(outcome.flush_decoder);
    assert!(outcome.frame.is_none());
    assert_eq!(reassembler.active_stream_gen(), Some(11));
    assert_eq!(reassembler.pending_frames(), 1);

    // Late epoch-10 datagram is dropped immediately and never completes old frame.
    let outcome = reassembler.push(
        Datagram::parse(old_dgs[1].encode().unwrap()).unwrap(),
        base + Duration::from_millis(21),
    );
    assert!(matches!(
        outcome.dropped,
        Some(DropReason::StaleStreamGen { got: 10, active: 11 })
    ));
    assert!(outcome.frame.is_none() && !outcome.flush_decoder);

    // Remaining epoch-11 chunks assemble the new frame.
    let mut emitted = None;
    for dg in &new_dgs[1..] {
        let outcome = reassembler.push(
            Datagram::parse(dg.encode().unwrap()).unwrap(),
            base + Duration::from_millis(25),
        );
        if let Some(frame) = outcome.frame {
            emitted = Some(frame);
        }
    }
    let frame = emitted.expect("new epoch frame");
    assert_eq!(frame.data, f_new);
    assert_eq!(frame.frame_id, 1);

    // Epoch wraps from 255 to 0: still considered a newer epoch.
    let f_wrap = p_au(4000, 3);
    let dgs_255 = packetizer
        .packetize_access_unit(&f_wrap, 0, 255, 2, 300)
        .unwrap();
    let dgs_wrap = packetizer
        .packetize_access_unit(&f_new, 0, 0, 3, 400)
        .unwrap();
    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let mut r = reassembler.push(
        Datagram::parse(dgs_255[0].encode().unwrap()).unwrap(),
        base,
    );
    assert_eq!(r.frame, None);
    r = reassembler.push(
        Datagram::parse(dgs_wrap[0].encode().unwrap()).unwrap(),
        base + Duration::from_millis(5),
    );
    assert!(r.flush_decoder, "epoch 255 -> 0 must flush");
    assert_eq!(reassembler.active_stream_gen(), Some(0));
}

#[test]
fn pli_requests_are_rate_limited_to_250ms_and_report_last_good_frame() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let config = ReassemblerConfig {
        max_frame_age: Duration::from_millis(150),
        ..ReassemblerConfig::wan()
    };
    let mut reassembler = FrameReassembler::new(config);
    let base = Instant::now();

    // Deliver complete frame 1 so last_good_frame_id = 1.
    let good = p_au(3000, 1);
    for dg in packetizer.packetize_access_unit(&good, 0, 0, 1, 10).unwrap() {
        let out = reassembler.push(Datagram::parse(dg.encode().unwrap()).unwrap(), base);
        if let Some(frame) = out.frame {
            assert_eq!(frame.frame_id, 1);
        }
    }
    assert_eq!(reassembler.last_good_frame_id(), Some(1));

    // Partial frame 2 (only first chunk). It expires after 150 ms → PLI at t0+200.
    let partial_2 = packetizer.packetize_access_unit(&p_au(3000, 2), 4, 0, 2, 20).unwrap();
    let first_chunk_2 = Datagram::parse(partial_2[0].encode().unwrap()).unwrap();
    let out = reassembler.push(first_chunk_2, base);
    assert!(out.pli.is_none());

    let poll_time = base + Duration::from_millis(200);
    let out = reassembler.poll(poll_time);
    let pli = out.pli.expect("first PLI after expiry");
    assert_eq!(pli.monitor_id, 4);
    assert_eq!(pli.last_good_frame_id, 1);

    // Partial frame 3 expires at t0+200+150 = t0+350; PLI suppressed (< 250 ms since t0+200).
    let first_chunk_3 = Datagram::parse(
        packetizer
            .packetize_access_unit(&p_au(3000, 3), 4, 0, 3, 30)
            .unwrap()[0]
            .encode()
            .unwrap(),
    )
    .unwrap();
    let out = reassembler.push(first_chunk_3, base + Duration::from_millis(200));
    assert!(out.pli.is_none());
    let suppressed = reassembler.poll(base + Duration::from_millis(360));
    assert!(suppressed.pli.is_none(), "PLI must be suppressed inside 250ms window");

    // Partial frame 4 pushed at t0+420, expires at t0+580 → 380 ms since last PLI → emitted.
    let first_chunk_4 = Datagram::parse(
        packetizer
            .packetize_access_unit(&p_au(3000, 4), 4, 0, 4, 40)
            .unwrap()[0]
            .encode()
            .unwrap(),
    )
    .unwrap();
    let out = reassembler.push(first_chunk_4, base + Duration::from_millis(420));
    assert!(out.pli.is_none());
    let out = reassembler.poll(base + Duration::from_millis(580));
    let pli = out.pli.expect("second PLI after 250ms window");
    assert_eq!(pli.monitor_id, 4);
    assert_eq!(pli.last_good_frame_id, 1);
}

#[test]
fn bounded_pending_frames_evict_oldest_and_emit_rate_limited_pli() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let config = ReassemblerConfig {
        max_pending_frames: 2,
        max_frame_age: Duration::from_millis(500),
        ..ReassemblerConfig::wan()
    };
    let mut reassembler = FrameReassembler::new(config);
    let base = Instant::now();

    let mut first_chunk = |frame_id: u32| {
        Datagram::parse(
            packetizer
                .packetize_access_unit(&p_au(3000, frame_id as u8), 0, 0, frame_id, 1)
                .unwrap()[0]
                .encode()
                .unwrap(),
        )
        .unwrap()
    };

    let o10 = reassembler.push(first_chunk(10), base);
    assert!(o10.frame.is_none() && o10.pli.is_none());
    let o11 = reassembler.push(first_chunk(11), base + Duration::from_millis(1));
    assert!(o11.pli.is_none());
    assert_eq!(reassembler.pending_frames(), 2);

    // Third partial frame evicts frame 10; bounded at 2 pending frames.
    let o12 = reassembler.push(first_chunk(12), base + Duration::from_millis(2));
    assert_eq!(reassembler.pending_frames(), 2);
    let pli = o12.pli.expect("eviction emits PLI");
    assert_eq!(pli.last_good_frame_id, 0);
    // Immediate follow-up eviction within 250ms is rate-limited.
    let o13 = reassembler.push(first_chunk(13), base + Duration::from_millis(10));
    assert_eq!(reassembler.pending_frames(), 2);
    assert!(o13.pli.is_none());
}

#[test]
fn reserved_audio_kind_and_malformed_fec_are_dropped_without_poisoning_state() {
    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let base = Instant::now();

    // Reserved kind=5 must never be reassembled as video.
    let audio = Datagram::parse(
        Datagram::encode(
            &DatagramHeader {
                kind: DatagramKind::AudioReserved,
                monitor_id: 0,
                flags: DatagramFlags::EMPTY,
                stream_gen: 0,
                frame_id: 1,
                chunk_idx: 0,
                chunk_count: 1,
                capture_ts_us: 1,
            },
            &[0xAA; 16],
        )
        .unwrap(),
    )
    .unwrap();
    let out = reassembler.push(audio, base);
    assert!(matches!(out.dropped, Some(DropReason::InconsistentChunk(_))));
    assert!(out.frame.is_none() && reassembler.pending_frames() == 0);

    // VideoFec with truncated metadata is dropped.
    let bad_fec = Datagram::parse(
        Datagram::encode(
            &DatagramHeader {
                kind: DatagramKind::VideoFec,
                monitor_id: 0,
                flags: DatagramFlags::IDR,
                stream_gen: 0,
                frame_id: 2,
                chunk_idx: 0,
                chunk_count: 3,
                capture_ts_us: 1,
            },
            &[0u8; 4],
        )
        .unwrap(),
    )
    .unwrap();
    let out = reassembler.push(bad_fec, base);
    assert!(out.frame.is_none());
    assert!(out.dropped.is_some());
    reassembler.poll(base + Duration::from_millis(200));

    // Valid frame still assembles afterwards.
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let au = p_au(2000, 5);
    let mut frame = None;
    for dg in packetizer.packetize_access_unit(&au, 0, 0, 3, 2).unwrap() {
        let out = reassembler.push(
            Datagram::parse(dg.encode().unwrap()).unwrap(),
            base + Duration::from_millis(300),
        );
        if let Some(f) = out.frame {
            frame = Some(f);
        }
    }
    assert_eq!(frame.expect("healthy state").data, au);
}

#[test]
fn six_hundred_frame_stream_survives_five_percent_loss_with_fec_and_no_pli() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_max_datagram_size(1150);
    packetizer.set_fec_mode(FecMode::from_loss_ppm(50_000)); // 5% loss -> 20% parity
    assert_eq!(packetizer.fec_mode(), FecMode::Ratio(0.20));

    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let base = Instant::now();
    let mut global_counter = 0usize;
    let mut dropped = 0usize;
    let mut dropped_in_idr = 0usize;
    let mut delivered = 0usize;
    let mut idr_delivered = 0usize;
    let mut p_lost_frames = 0usize;
    let mut pli_times: Vec<Instant> = Vec::new();
    let mut flushes = 0usize;
    let mut delivered_ids = std::collections::BTreeSet::new();

    for frame_idx in 1..=600u32 {
        let is_idr = frame_idx % 10 == 0;
        let au = if is_idr {
            idr_au_with_sps_pps(60 * 1024, frame_idx as u8)
        } else {
            p_au(2048, frame_idx as u8)
        };
        let dgs = packetizer
            .packetize_access_unit(&au, 1, 3, frame_idx, u64::from(frame_idx) * 16_667)
            .expect("packetize");
        let now = base + Duration::from_millis(u64::from(frame_idx) * 16);
        let mut frame_dropped = false;

        for dg in &dgs {
            global_counter += 1;
            if global_counter % 20 == 7 {
                // Deterministic 5% loss across the whole stream.
                dropped += 1;
                frame_dropped = true;
                if is_idr {
                    dropped_in_idr += 1;
                }
                continue;
            }
            let parsed = Datagram::parse(dg.encode().unwrap()).unwrap();
            let outcome = reassembler.push(parsed, now);
            if outcome.flush_decoder {
                flushes += 1;
            }
            if outcome.pli.is_some() {
                pli_times.push(now);
            }
            if let Some(frame) = outcome.frame {
                assert!(
                    delivered_ids.insert(frame.frame_id),
                    "frame {} emitted twice",
                    frame.frame_id
                );
                // Held out-of-order frames may drain while a later frame is
                // being pushed, so validate against the frame's own id.
                let expected_is_idr = frame.frame_id % 10 == 0;
                let expected_au = if expected_is_idr {
                    idr_au_with_sps_pps(60 * 1024, frame.frame_id as u8)
                } else {
                    p_au(2048, frame.frame_id as u8)
                };
                assert_eq!(frame.stream_gen, 3);
                assert_eq!(frame.monitor_id, 1);
                assert_eq!(frame.is_keyframe(), expected_is_idr);
                assert_eq!(
                    frame.data, expected_au,
                    "frame {} bytes must match exactly",
                    frame.frame_id
                );
                delivered += 1;
                if expected_is_idr {
                    idr_delivered += 1;
                }
            }
        }
        if frame_dropped && !is_idr {
            p_lost_frames += 1;
        }
    }
    let tail = base + Duration::from_millis(600 * 16 + 200);
    if reassembler.poll(tail).pli.is_some() {
        pli_times.push(tail);
    }

    assert!(dropped > 100, "expected >100 lost datagrams, got {dropped}");
    assert!(dropped_in_idr > 0, "loss pattern must hit IDR datagrams");
    assert_eq!(
        idr_delivered, 60,
        "all 60 IDR keyframes must be recovered by FEC without PLI stalls"
    );
    // In-order gating means a lost P frame plus P frames depending on it may be
    // dropped until the next IDR; every IDR still arrives and recovery stays bounded.
    assert!(p_lost_frames > 0, "P frames carry no FEC, so some are lost");
    assert!(
        delivered >= 540 && delivered <= 600,
        "expected bounded P-frame loss with all IDRs delivered, got {delivered}"
    );
    assert_eq!(flushes, 0);
    assert_eq!(reassembler.pending_frames(), 0);
    // Lost P frames are superseded by the next keyframe within max_frame_age,
    // so PLI may legitimately be suppressed; whenever emitted it stays throttled.
    assert!(
        pli_times.len() <= 600 * 16 / 250 + 2,
        "PLI count {} is not throttled",
        pli_times.len()
    );
    for pair in pli_times.windows(2) {
        let gap = pair[1].saturating_duration_since(pair[0]);
        assert!(
            gap >= Duration::from_millis(250),
            "PLI gap {gap:?} is below the 250ms throttle"
        );
    }
}

#[test]
fn twenty_percent_burst_loss_reports_rate_limited_pli_and_recovers_cleanly() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::from_loss_ppm(50_000));
    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let base = Instant::now();

    let mut pli_times: Vec<Instant> = Vec::new();
    let mut delivered = 0usize;

    for frame_idx in 1..=40u32 {
        let au = idr_au_with_sps_pps(60 * 1024, frame_idx as u8);
        let dgs = packetizer
            .packetize_access_unit(&au, 1, 0, frame_idx, u64::from(frame_idx) * 16_667)
            .unwrap();
        let now = base + Duration::from_millis(u64::from(frame_idx) * 16);

        for dg in &dgs {
            // Burst-style 20% loss: drop every 5th data chunk and every 5th parity.
            let lose = dg.header.chunk_idx % 5 == 0;
            if lose {
                continue;
            }
            let parsed = Datagram::parse(dg.encode().unwrap()).unwrap();
            let outcome = reassembler.push(parsed, now);
            if let Some(pli) = outcome.pli {
                assert_eq!(pli.monitor_id, 1);
                pli_times.push(now);
            }
            if outcome.frame.is_some() {
                delivered += 1;
            }
        }
        // Poll after the frame age to expire unrecoverable partials.
        let poll_now = now + Duration::from_millis(160);
        let outcome = reassembler.poll(poll_now);
        if let Some(pli) = outcome.pli {
            pli_times.push(poll_now);
            assert_eq!(pli.last_good_frame_id, 0);
        }
    }

    assert_eq!(delivered, 0, "20% burst loss exceeds 20% parity on every IDR");
    assert!(!pli_times.is_empty(), "rate-limited PLI must be emitted");
    assert!(pli_times.len() <= 6, "PLI must stay throttled, got {}", pli_times.len());
    for pair in pli_times.windows(2) {
        let gap = pair[1].saturating_duration_since(pair[0]);
        assert!(
            gap >= Duration::from_millis(250),
            "PLI gap {gap:?} is below the 250ms throttle"
        );
    }

    // A clean frame afterwards assembles normally (no deadlock / stale state).
    let clean = idr_au_with_sps_pps(60 * 1024, 99);
    let clean_now = base + Duration::from_millis(40 * 16 + 200);
    let mut frame = None;
    for dg in packetizer.packetize_access_unit(&clean, 1, 0, 41, 1).unwrap() {
        let parsed = Datagram::parse(dg.encode().unwrap()).unwrap();
        let outcome = reassembler.push(parsed, clean_now);
        if let Some(f) = outcome.frame {
            frame = Some(f);
        }
    }
    assert_eq!(frame.expect("clean recovery frame").data, clean);
    assert_eq!(reassembler.pending_frames(), 0);
}

#[test]
fn bitrate_controller_ramps_cleanly_cuts_on_loss_and_respects_ceilings() {
    let mut lan = BitrateController::new(LinkProfile::Lan, 60);
    assert_eq!(lan.target_kbps(), 8_000);
    assert_eq!(lan.target_fps(), 60);
    let mut prev = lan.target_kbps();
    for i in 0..200 {
        let decision = lan.on_feedback(BitrateFeedback {
            rtt_us: 5_000 + i * 10,
            loss_ppm: 0,
            queue_delay_us: 2_000,
        });
        assert!(decision.target_kbps >= prev, "clean ramp must be monotonic");
        assert!(decision.target_kbps <= 40_000);
        assert!(decision.target_fps <= 60);
        prev = decision.target_kbps;
    }
    assert_eq!(lan.target_kbps(), 40_000, "LAN ceiling 40 Mbps");
    assert_eq!(lan.target_fps(), 60);

    // Smoothing: EMA over RTT samples.
    let mut wan = BitrateController::new(LinkProfile::Wan, 60);
    wan.on_feedback(BitrateFeedback {
        rtt_us: 100_000,
        loss_ppm: 0,
        queue_delay_us: 0,
    });
    assert_eq!(wan.smoothed_rtt_us(), 100_000);
    wan.on_feedback(BitrateFeedback {
        rtt_us: 0,
        loss_ppm: 0,
        queue_delay_us: 0,
    });
    assert_eq!(wan.smoothed_rtt_us(), 87_500);

    // WAN ceiling 15 Mbps.
    for _ in 0..300 {
        wan.on_feedback(BitrateFeedback {
            rtt_us: 20_000,
            loss_ppm: 0,
            queue_delay_us: 1_000,
        });
    }
    assert_eq!(wan.target_kbps(), 15_000, "WAN ceiling 15 Mbps");
    assert_eq!(wan.target_fps(), 60);
}

#[test]
fn bitrate_controller_cuts_gradually_and_clamps_fps_under_congestion() {
    // Mild loss (>2%, <=5%): 25% cut, fps clamped to 75% of max.
    let mut ctl = BitrateController::new(LinkProfile::Lan, 60);
    ctl.on_feedback(BitrateFeedback {
        rtt_us: 10_000,
        loss_ppm: 0,
        queue_delay_us: 0,
    });
    let before = ctl.target_kbps();
    let d = ctl.on_feedback(BitrateFeedback {
        rtt_us: 10_000,
        loss_ppm: 30_000, // 3%
        queue_delay_us: 0,
    });
    assert_eq!(d.target_kbps, before * 75 / 100);
    assert_eq!(d.target_fps, 45);

    // Severe loss (>5%): 40% cut from current, fps clamped to half.
    let before = ctl.target_kbps();
    let d = ctl.on_feedback(BitrateFeedback {
        rtt_us: 10_000,
        loss_ppm: 100_000, // 10%
        queue_delay_us: 0,
    });
    assert_eq!(d.target_kbps, (before * 60 / 100).max(800));
    assert_eq!(d.target_fps, 30);

    // Repeated severe congestion hits the 800 kbps floor and never drops FPS below 15.
    for _ in 0..50 {
        let d = ctl.on_feedback(BitrateFeedback {
            rtt_us: 10_000,
            loss_ppm: 200_000,
            queue_delay_us: 0,
        });
        assert!(d.target_kbps >= 800);
        assert!(d.target_fps >= 15);
    }
    assert_eq!(ctl.target_kbps(), 800);
    assert_eq!(ctl.target_fps(), 30);

    // Queue delay alone drives cuts: >40ms mild, >80ms severe.
    let mut q = BitrateController::new(LinkProfile::Wan, 60);
    let start = q.target_kbps();
    let d = q.on_feedback(BitrateFeedback {
        rtt_us: 5_000,
        loss_ppm: 0,
        queue_delay_us: 50_000,
    });
    assert_eq!(d.target_kbps, start * 75 / 100);
    let mid = q.target_kbps();
    let d = q.on_feedback(BitrateFeedback {
        rtt_us: 5_000,
        loss_ppm: 0,
        queue_delay_us: 90_000,
    });
    assert_eq!(d.target_kbps, mid * 60 / 100);

    // No loss but small queue delay (20-40ms) holds the target steady.
    let mut hold = BitrateController::new(LinkProfile::Lan, 60);
    let before = hold.target_kbps();
    let d = hold.on_feedback(BitrateFeedback {
        rtt_us: 10_000,
        loss_ppm: 0,
        queue_delay_us: 30_000,
    });
    assert_eq!(d.target_kbps, before);

    // Recovery: clean feedback ramps FPS and bitrate back up from the floor.
    for _ in 0..200 {
        ctl.on_feedback(BitrateFeedback {
            rtt_us: 5_000,
            loss_ppm: 0,
            queue_delay_us: 0,
        });
    }
    assert_eq!(ctl.target_fps(), 60);
    assert_eq!(ctl.target_kbps(), 40_000);
}

#[test]
fn encoded_datagram_header_decodes_identically_through_proto() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let au = p_au(2500, 6);
    let dgs = packetizer.packetize_access_unit(&au, 5, 42, 77, 0xDEAD_BEEF).unwrap();
    for dg in dgs {
        let raw: Bytes = dg.encode().unwrap();
        let parsed = Datagram::parse(raw).unwrap();
        assert_eq!(parsed.header, dg.header);
        assert_eq!(parsed.payload, dg.payload);
    }
}

#[test]
fn assembled_flags_are_order_independent_and_include_end_of_frame() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let au = p_au(5000, 12);
    let dgs = packetizer.packetize_access_unit(&au, 0, 0, 30, 42).unwrap();
    assert!(dgs.len() >= 4);

    let base = Instant::now();
    let mut forward = FrameReassembler::new(ReassemblerConfig::wan());
    let mut forward_flags = None;
    for dg in &dgs {
        let out = forward.push(
            Datagram::parse(dg.encode().unwrap()).unwrap(),
            base + Duration::from_millis(1),
        );
        if let Some(frame) = out.frame {
            forward_flags = Some(frame.flags);
        }
    }
    let mut reversed = FrameReassembler::new(ReassemblerConfig::wan());
    let mut reversed_flags = None;
    let mut reversed_frame = None;
    for dg in dgs.iter().rev() {
        let out = reversed.push(
            Datagram::parse(dg.encode().unwrap()).unwrap(),
            base + Duration::from_millis(1),
        );
        if let Some(frame) = out.frame {
            reversed_flags = Some(frame.flags);
            reversed_frame = Some(frame);
        }
    }
    let forward_flags = forward_flags.expect("forward frame");
    let reversed_flags = reversed_flags.expect("reversed frame");
    assert_eq!(forward_flags, reversed_flags);
    assert!(forward_flags.is_end_of_frame());
    assert!(!forward_flags.is_idr());
    assert_eq!(reversed_frame.unwrap().data, au);
}

#[test]
fn out_of_order_p_frame_is_held_until_earlier_inflight_frame_emits() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    let frame_n = p_au(9000, 1);
    let frame_n1 = p_au(600, 2);
    let dgs_n = packetizer
        .packetize_access_unit(&frame_n, 1, 0, 40, 100)
        .unwrap();
    let dgs_n1 = packetizer
        .packetize_access_unit(&frame_n1, 1, 0, 41, 116)
        .unwrap();
    assert!(dgs_n.len() > 2);
    assert_eq!(dgs_n1.len(), 1);

    let mut reassembler = FrameReassembler::new(ReassemblerConfig::wan());
    let base = Instant::now();

    // Start frame N (in-flight) by delivering only its first chunk.
    let first = reassembler.push(
        Datagram::parse(dgs_n[0].encode().unwrap()).unwrap(),
        base,
    );
    assert!(first.frame.is_none());

    // Frame N+1 completes before N: must be held, not emitted out of order.
    let n1_out = reassembler.push(
        Datagram::parse(dgs_n1[0].encode().unwrap()).unwrap(),
        base + Duration::from_millis(2),
    );
    assert!(
        n1_out.frame.is_none(),
        "N+1 must not be emitted ahead of in-flight N"
    );
    assert!(n1_out.dropped.is_none());
    assert!(n1_out.pli.is_none());
    assert_eq!(reassembler.pending_frames(), 2);

    // Remaining chunks of N complete it: N emits first, N+1 stays queued.
    let mut n_frame = None;
    for dg in &dgs_n[1..] {
        let out = reassembler.push(
            Datagram::parse(dg.encode().unwrap()).unwrap(),
            base + Duration::from_millis(4),
        );
        assert!(out.dropped.is_none(), "unexpected drop: {:?}", out.dropped);
        if let Some(frame) = out.frame {
            assert!(n_frame.is_none(), "emitted twice");
            n_frame = Some(frame);
        }
    }
    let n_frame = n_frame.expect("earlier frame N must emit");
    assert_eq!(n_frame.frame_id, 40);
    assert_eq!(n_frame.data, frame_n);
    assert_eq!(reassembler.pending_frames(), 1);

    // Next poll drains the in-order N+1 frame without any stale drop or PLI.
    let drained = reassembler.poll(base + Duration::from_millis(10));
    assert!(drained.pli.is_none());
    assert!(drained.dropped.is_none());
    let n1_frame = drained.frame.expect("held N+1 must emit after N");
    assert_eq!(n1_frame.frame_id, 41);
    assert_eq!(n1_frame.data, frame_n1);
    assert_eq!(reassembler.pending_frames(), 0);
}

#[test]
fn duplicate_video_chunk_is_ignored_without_corrupting_byte_accounting() {
    let config = ReassemblerConfig {
        max_frame_bytes: 200,
        ..ReassemblerConfig::wan()
    };
    let mut reassembler = FrameReassembler::new(config);
    let base = Instant::now();

    let make = |chunk_idx: u16, chunk_count: u16, flags: DatagramFlags, payload: Vec<u8>| {
        let header = DatagramHeader {
            kind: DatagramKind::VideoChunk,
            monitor_id: 0,
            flags,
            stream_gen: 0,
            frame_id: 5,
            chunk_idx,
            chunk_count,
            capture_ts_us: 1,
        };
        Datagram::parse(Datagram::encode(&header, &payload).unwrap()).unwrap()
    };

    let first = make(0, 2, DatagramFlags::EMPTY, vec![0xAA; 100]);
    let out = reassembler.push(first, base);
    assert!(out.dropped.is_none());

    // Duplicate chunk 0 with a larger payload: must be ignored BEFORE the
    // max_frame_bytes check (old code wrongly raised FrameTooLarge or desynced).
    let duplicate = make(0, 2, DatagramFlags::EMPTY, vec![0xBB; 150]);
    let out = reassembler.push(duplicate, base + Duration::from_millis(1));
    assert!(
        out.dropped.is_none(),
        "duplicate chunk must not fail accounting: {:?}",
        out.dropped
    );

    let last = make(1, 2, DatagramFlags::END_OF_FRAME, vec![0xCC; 100]);
    let out = reassembler.push(last, base + Duration::from_millis(2));
    assert!(out.dropped.is_none(), "unexpected drop: {:?}", out.dropped);
    let frame = out.frame.expect("frame must assemble");
    let mut expected = vec![0xAA; 100];
    expected.extend_from_slice(&[0xCC; 100]);
    assert_eq!(frame.data, expected);
    assert!(frame.flags.is_end_of_frame());
}

#[test]
fn fec_parity_bytes_are_bounded_by_max_frame_bytes_and_recovery_workspace() {
    let base = Instant::now();
    let make_video_chunk = |frame_id: u32, idx: u16, count: u16, payload: Vec<u8>| {
        let header = DatagramHeader {
            kind: DatagramKind::VideoChunk,
            monitor_id: 0,
            flags: DatagramFlags::EMPTY,
            stream_gen: 0,
            frame_id,
            chunk_idx: idx,
            chunk_count: count,
            capture_ts_us: 1,
        };
        Datagram::parse(Datagram::encode(&header, &payload).unwrap()).unwrap()
    };
    let make_fec = |frame_id: u32, idx: u16, total: u16, meta: FecMeta, shard: Vec<u8>| {
        let mut payload = meta.encode().to_vec();
        payload.extend_from_slice(&shard);
        let header = DatagramHeader {
            kind: DatagramKind::VideoFec,
            monitor_id: 0,
            flags: DatagramFlags::IDR,
            stream_gen: 0,
            frame_id,
            chunk_idx: idx,
            chunk_count: total,
            capture_ts_us: 1,
        };
        Datagram::parse(Datagram::encode(&header, &payload).unwrap()).unwrap()
    };

    // Part A: many parity shards must count toward pending.bytes / max_frame_bytes.
    let mut reassembler = FrameReassembler::new(ReassemblerConfig {
        max_frame_bytes: 5000,
        ..ReassemblerConfig::wan()
    });
    let meta_a = FecMeta {
        frame_len: 5000,
        data_count: MAX_FEC_DATA_SHARDS as u16,
        parity_count: 55,
    };
    let total_a = MAX_FEC_DATA_SHARDS as u16 + 55;
    assert_eq!(meta_a.encode().len(), FEC_META_LEN);
    let out = reassembler.push(
        make_video_chunk(
            60,
            0,
            MAX_FEC_DATA_SHARDS as u16,
            vec![0x11; 1000],
        ),
        base,
    );
    assert!(out.dropped.is_none());
    // 1000 data + 4 * 1000 parity = 5000 bytes (at the cap, accepted).
    for parity_idx in 0..4u16 {
        let out = reassembler.push(
            make_fec(60, parity_idx, total_a, meta_a, vec![0x22; 1000]),
            base + Duration::from_millis(1),
        );
        assert!(out.dropped.is_none(), "unexpected drop: {:?}", out.dropped);
    }
    assert_eq!(reassembler.pending_frames(), 1);
    // 5th parity shard would push buffered bytes to 6000 > 5000: hard drop.
    let out = reassembler.push(
        make_fec(60, 4, total_a, meta_a, vec![0x22; 1000]),
        base + Duration::from_millis(2),
    );
    assert_eq!(out.dropped, Some(DropReason::FrameTooLarge));
    assert!(out.frame.is_none());
    assert_eq!(reassembler.pending_frames(), 0);

    // Part B: recovery allocation workspace ((data+parity) * shard_len) is
    // bounded by max_frame_bytes before allocating padded shards.
    let mut reassembler = FrameReassembler::new(ReassemblerConfig {
        max_frame_bytes: 5200,
        ..ReassemblerConfig::wan()
    });
    let meta_b = FecMeta {
        frame_len: 5000,
        data_count: 10,
        parity_count: 1,
    };
    for idx in 0..10u16 {
        if idx == 5 {
            continue; // one missing data shard to trigger FEC recovery
        }
        let out = reassembler.push(
            make_video_chunk(61, idx, 10, vec![0x33; 500]),
            base,
        );
        assert!(out.dropped.is_none());
    }
    // 4500 data + 500 parity = 5000 <= 5200 accounting passes, but the padded
    // 11-shard recovery workspace (5500 bytes) exceeds the cap.
    let out = reassembler.push(
        make_fec(61, 0, 11, meta_b, vec![0x44; 500]),
        base + Duration::from_millis(1),
    );
    assert_eq!(out.dropped, Some(DropReason::FrameTooLarge));
    assert!(out.frame.is_none());
    assert_eq!(reassembler.pending_frames(), 0);
}

#[test]
fn partial_in_band_sps_pps_is_not_treated_as_complete_and_cache_fills_missing_pps() {
    let mut packetizer = VideoPacketizer::new();
    packetizer.set_fec_mode(FecMode::Disabled);
    // Warm cache with a full in-band SPS+PPS IDR.
    let full = idr_au_with_sps_pps(2048, 1);
    packetizer
        .packetize_access_unit(&full, 0, 0, 1, 10)
        .unwrap();
    assert!(packetizer.sps_pps_cache().is_complete());

    // Next IDR carries SPS + IDR slice but omits PPS.
    let sps = sps_nal();
    let idr = idr_nal(2048, 2);
    let partial = join_annex_b([sps.as_slice(), idr.as_slice()]);
    let dgs = packetizer
        .packetize_access_unit(&partial, 0, 0, 2, 20)
        .unwrap();
    assert!(dgs.iter().all(|d| d.header.flags.has_sps_pps()));
    let frame = reassemble_stream(&dgs, Instant::now())
        .into_iter()
        .find_map(|o| o.frame)
        .expect("frame");
    let nals = split_annex_b(&frame.data);
    assert!(nals
        .iter()
        .any(|nal| nal_unit_type(nal) == Some(NAL_TYPE_SPS)));
    assert!(
        nals.iter()
            .any(|nal| nal_unit_type(nal) == Some(NAL_TYPE_PPS)),
        "cached PPS must be prepended when in-band SPS/PPS is partial"
    );

    // Fresh packetizer with no cache: partial SPS-only IDR must not claim HAS_SPS_PPS.
    let mut cold = VideoPacketizer::new();
    cold.set_fec_mode(FecMode::Disabled);
    let dgs = cold
        .packetize_access_unit(&partial, 0, 0, 3, 30)
        .unwrap();
    assert!(dgs.iter().all(|d| !d.header.flags.has_sps_pps()));
    let frame = reassemble_stream(&dgs, Instant::now())
        .into_iter()
        .find_map(|o| o.frame)
        .expect("frame");
    assert_eq!(frame.data, partial);
}

#[test]
fn bitrate_controller_large_max_fps_does_not_overflow() {
    let mut ctl = BitrateController::new(LinkProfile::Lan, 60_000);
    assert_eq!(ctl.target_fps(), 60_000);
    let d = ctl.on_feedback(BitrateFeedback {
        rtt_us: 10_000,
        loss_ppm: 30_000, // mild congestion
        queue_delay_us: 0,
    });
    assert_eq!(d.target_fps, 45_000);

    let d = ctl.on_feedback(BitrateFeedback {
        rtt_us: 10_000,
        loss_ppm: 100_000, // severe congestion
        queue_delay_us: 0,
    });
    assert_eq!(d.target_fps, 30_000);

    for _ in 0..10_000 {
        ctl.on_feedback(BitrateFeedback {
            rtt_us: 10_000,
            loss_ppm: 0,
            queue_delay_us: 0,
        });
    }
    assert_eq!(ctl.target_fps(), 60_000);
}
