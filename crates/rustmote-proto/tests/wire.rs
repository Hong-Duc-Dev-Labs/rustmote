use bytes::Bytes;
use rustmote_proto::datagram::hex;
use rustmote_proto::{
    AUDIO_RESERVED_KIND, AudioChannel, ControlMsg, CursorPosPayload, DATAGRAM_HEADER_LEN, Datagram,
    DatagramFlags, DatagramHeader, DatagramKind, EditorAction, HostCapabilities, ImeEvent,
    InputEvent, MAX_CLIPBOARD_BYTES, MAX_CONTROL_FRAME, Modifiers, MonitorInfo, Orientation,
    OsKind, PointerButton, PositionHint, ProtoError, TouchPhase, decode_control, encode_control,
};

fn sample_messages() -> Vec<ControlMsg> {
    let mut caps = HostCapabilities::SCREEN_HOST;
    caps.insert(HostCapabilities::INPUT_HOST);
    caps.insert(HostCapabilities::VIRTUAL_DISPLAY);
    caps.insert(HostCapabilities::UNICODE_IME);
    caps.insert(HostCapabilities::RAW_SCANCODE);
    vec![
        ControlMsg::Hello {
            proto_version: 1,
            device_name: "SM-G977N".to_string(),
            os_kind: OsKind::Android,
            capabilities: caps,
        },
        ControlMsg::DisplayTopology {
            monitors: vec![
                MonitorInfo {
                    monitor_id: 0,
                    name: "DELL-100".to_string(),
                    x: -1920,
                    y: 0,
                    width: 1920,
                    height: 1080,
                    dpi_scale: 1.0,
                    refresh_mhz: 60_000,
                    is_primary: false,
                    is_virtual: false,
                },
                MonitorInfo {
                    monitor_id: 1,
                    name: "LAPTOP-150".to_string(),
                    x: 0,
                    y: 0,
                    width: 2560,
                    height: 1440,
                    dpi_scale: 1.5,
                    refresh_mhz: 144_000,
                    is_primary: true,
                    is_virtual: false,
                },
            ],
            active_monitor_id: 1,
        },
        ControlMsg::SelectMonitor {
            monitor_id: 1,
            max_width: 2560,
            max_height: 1600,
            target_fps: 60,
        },
        ControlMsg::VirtualDisplayRequest {
            width: 2400,
            height: 1080,
            refresh_mhz: 60_000,
            dpi_scale: 2.0,
            orientation: Orientation::Landscape,
            position_hint: Some(PositionHint { x: 2560, y: 180 }),
        },
        ControlMsg::VirtualDisplayAck {
            monitor_id: 2,
            actual_width: 2400,
            actual_height: 1080,
            actual_refresh_mhz: 60_000,
            error: None,
        },
        ControlMsg::VirtualDisplayAck {
            monitor_id: 0,
            actual_width: 0,
            actual_height: 0,
            actual_refresh_mhz: 0,
            error: Some("driver rejected mode".to_string()),
        },
        ControlMsg::VirtualDisplayStop,
        ControlMsg::InputBatch {
            seq: 42,
            events: vec![
                InputEvent::PointerMoveNormalized {
                    monitor_id: 1,
                    u: 0.25,
                    v: 0.75,
                },
                InputEvent::PointerButton {
                    button: PointerButton::Left,
                    pressed: true,
                },
                InputEvent::Scroll { dx: 0.0, dy: -1.5 },
                InputEvent::Touch {
                    id: 7,
                    phase: TouchPhase::Move,
                    monitor_id: 1,
                    u: 0.5,
                    v: 0.5,
                },
                InputEvent::RawKey {
                    scancode: 0x1E,
                    pressed: true,
                    modifiers: Modifiers {
                        ctrl: true,
                        alt: false,
                        shift: true,
                        meta: false,
                    },
                },
                InputEvent::Ime(ImeEvent::Preedit {
                    text: "Tiế".to_string(),
                    cursor: 3,
                }),
                InputEvent::Ime(ImeEvent::Commit {
                    text: "Tiếng Việt có dấu ă â đ ê ô ơ ư".to_string(),
                }),
                InputEvent::Ime(ImeEvent::DeleteBackward { count: 3 }),
                InputEvent::Ime(ImeEvent::EditorAction(EditorAction::Enter)),
            ],
        },
        ControlMsg::ClipboardText {
            seq: 9,
            utf8: "Tiếng Việt có dấu ă â đ ê ô ơ ư 🚀".to_string(),
        },
        ControlMsg::PliRequest {
            monitor_id: 1,
            last_good_frame_id: 600,
        },
        ControlMsg::BitrateHint {
            monitor_id: 1,
            target_kbps: 12_000,
            rtt_us: 18_500,
            loss_ppm: 5_000,
        },
        ControlMsg::Heartbeat { ts_us: 123_456_789 },
        ControlMsg::HeartbeatAck {
            echo_ts_us: 123_456_789,
        },
        ControlMsg::InputMode { raw_scancode: true },
        ControlMsg::HostMetrics {
            capture_ms: Some(1.5),
            encode_ms: Some(4.25),
        },
        ControlMsg::HostMetrics {
            capture_ms: None,
            encode_ms: None,
        },
    ]
}

#[test]
fn host_metrics_rejects_negative_or_non_finite_values() {
    assert!(
        encode_control(&ControlMsg::HostMetrics {
            capture_ms: Some(-1.0),
            encode_ms: None,
        })
        .is_err()
    );
    assert!(
        encode_control(&ControlMsg::HostMetrics {
            capture_ms: None,
            encode_ms: Some(f32::NAN),
        })
        .is_err()
    );
}

#[test]
fn v1_postcard_ordinals_and_audio_extension_are_stable() {
    let mut messages = sample_messages();
    messages.extend([
        ControlMsg::AudioStart { channel: AudioChannel::System, sample_rate_hz: 48_000, channels: 2 },
        ControlMsg::AudioStop { channel: AudioChannel::System },
        ControlMsg::AudioState { channel: AudioChannel::Mic, active: true },
    ]);
    let ordinals = [0, 1, 2, 3, 4, 4, 5, 6, 7, 8, 9, 10, 11, 13, 12, 12, 14, 15, 16];
    assert_eq!(messages.len(), ordinals.len());
    for (msg, ordinal) in messages.into_iter().zip(ordinals) {
        let wire = encode_control(&msg).unwrap();
        assert_eq!(wire[5], ordinal);
        assert_eq!(decode_control(&wire).unwrap(), msg);
    }
    for (rate, channels) in [(44_100, 1), (48_000, 0), (48_000, 2), (48_000, 3)] {
        assert!(encode_control(&ControlMsg::AudioStart {
            channel: AudioChannel::Mic, sample_rate_hz: rate, channels
        }).is_err());
    }
}

#[test]
fn roundtrip_all_control_messages() {
    for msg in sample_messages() {
        let frame = encode_control(&msg).expect("encode");
        assert_eq!(frame[4], 1, "version byte");
        let declared = u32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) as usize;
        assert_eq!(declared + 4, frame.len());
        let decoded = decode_control(&frame).expect("decode");
        assert_eq!(decoded, msg);
    }
}

#[test]
fn oversized_clipboard_rejected_on_encode_and_decode() {
    let too_big = "a".repeat(MAX_CLIPBOARD_BYTES + 1);
    let msg = ControlMsg::ClipboardText {
        seq: 1,
        utf8: too_big.clone(),
    };
    assert!(matches!(
        encode_control(&msg),
        Err(ProtoError::Malformed("clipboard too large"))
    ));

    // Craft a structurally valid frame bypassing encode-time validation.
    let payload = postcard::to_allocvec(&msg).unwrap();
    let mut frame = Vec::with_capacity(5 + payload.len());
    frame.extend_from_slice(&((1 + payload.len()) as u32).to_le_bytes());
    frame.push(1);
    frame.extend_from_slice(&payload);
    assert!(matches!(
        decode_control(&frame),
        Err(ProtoError::Malformed("clipboard too large"))
    ));
}

#[test]
fn oversized_monitor_list_and_bad_dpi_rejected() {
    let mon = |id: u8, dpi: f32| MonitorInfo {
        monitor_id: id,
        name: "M".to_string(),
        x: 0,
        y: 0,
        width: 1920,
        height: 1080,
        dpi_scale: dpi,
        refresh_mhz: 60_000,
        is_primary: id == 0,
        is_virtual: false,
    };
    let many: Vec<MonitorInfo> = (0..17).map(|i| mon(i, 1.0)).collect();
    let msg = ControlMsg::DisplayTopology {
        monitors: many,
        active_monitor_id: 0,
    };
    assert!(matches!(
        encode_control(&msg),
        Err(ProtoError::Malformed("too many monitors"))
    ));

    let bad_dpi = ControlMsg::DisplayTopology {
        monitors: vec![mon(0, f32::NAN)],
        active_monitor_id: 0,
    };
    assert!(matches!(
        encode_control(&bad_dpi),
        Err(ProtoError::Malformed("dpi_scale must be finite"))
    ));

    let missing_active = ControlMsg::DisplayTopology {
        monitors: vec![mon(0, 1.0)],
        active_monitor_id: 3,
    };
    assert!(matches!(
        encode_control(&missing_active),
        Err(ProtoError::Malformed("active_monitor_id not in topology"))
    ));
}

#[test]
fn malformed_control_frames_rejected() {
    assert_eq!(decode_control(&[]), Err(ProtoError::Truncated));
    assert_eq!(decode_control(&[0, 1, 2]), Err(ProtoError::Truncated));

    let mut huge = Vec::new();
    huge.extend_from_slice(&((MAX_CONTROL_FRAME + 1) as u32).to_le_bytes());
    huge.push(1);
    assert!(matches!(
        decode_control(&huge),
        Err(ProtoError::FrameTooLarge(n)) if n == MAX_CONTROL_FRAME + 1
    ));

    assert!(matches!(
        decode_control(&[0, 0, 0, 0, 1]),
        Err(ProtoError::Malformed("empty control payload"))
    ));

    // Declared len larger than actual frame.
    let valid = encode_control(&ControlMsg::Heartbeat { ts_us: 5 }).unwrap();
    let mut truncated = valid.clone();
    truncated.pop();
    assert!(matches!(
        decode_control(&truncated),
        Err(ProtoError::Malformed("control frame length mismatch"))
    ));

    // Unknown version byte.
    let mut bad_version = valid.clone();
    bad_version[4] = 2;
    assert_eq!(decode_control(&bad_version), Err(ProtoError::UnsupportedVersion(2)));

    // Truncated postcard payload with correct header length.
    let truncated_payload = [1u8, 0, 0, 0, 1, 0xFF];
    assert!(matches!(
        decode_control(&truncated_payload),
        Err(ProtoError::Decode(_)) | Err(ProtoError::Malformed(_))
    ));

    // Trailing garbage inside declared payload.
    let mut trailing = valid.clone();
    trailing.push(0xAB);
    let new_len = (trailing.len() - 4) as u32;
    trailing[..4].copy_from_slice(&new_len.to_le_bytes());
    assert!(matches!(
        decode_control(&trailing),
        Err(ProtoError::Malformed("trailing bytes after control message"))
    ));

    // Hello with unsupported inner proto_version.
    let hello = ControlMsg::Hello {
        proto_version: 2,
        device_name: "x".to_string(),
        os_kind: OsKind::Windows,
        capabilities: HostCapabilities::empty(),
    };
    let payload = postcard::to_allocvec(&hello).unwrap();
    let mut frame = Vec::new();
    frame.extend_from_slice(&((1 + payload.len()) as u32).to_le_bytes());
    frame.push(1);
    frame.extend_from_slice(&payload);
    assert_eq!(decode_control(&frame), Err(ProtoError::UnsupportedVersion(2)));
}

#[test]
fn datagram_header_exact_20_byte_layout() {
    assert_eq!(DATAGRAM_HEADER_LEN, 20);
    let header = DatagramHeader {
        kind: DatagramKind::VideoChunk,
        monitor_id: 7,
        flags: {
            let mut f = DatagramFlags::IDR;
            f.insert(DatagramFlags::HAS_SPS_PPS);
            f.insert(DatagramFlags::END_OF_FRAME);
            f
        },
        stream_gen: 200,
        frame_id: 0x1122_3344,
        chunk_idx: 3,
        chunk_count: 54,
        capture_ts_us: 0x0102_0304_0506_0708,
    };
    let mut out = [0u8; DATAGRAM_HEADER_LEN];
    header.encode_into(&mut out).unwrap();
    assert_eq!(
        out,
        [
            1, 7, 0x07, 200, 0x44, 0x33, 0x22, 0x11, 3, 0, 54, 0, 0x08, 0x07, 0x06, 0x05, 0x04, 0x03,
            0x02, 0x01
        ]
    );
    let decoded = DatagramHeader::decode(&out).unwrap();
    assert_eq!(decoded, header);
    assert!(decoded.flags.is_idr());
    assert!(decoded.flags.has_sps_pps());
    assert!(decoded.flags.is_end_of_frame());
}

#[test]
fn audio_kind_five_roundtrip() {
    assert_eq!(AUDIO_RESERVED_KIND, 5);
    let header = DatagramHeader {
        kind: DatagramKind::Audio,
        monitor_id: 1,
        flags: DatagramFlags::EMPTY,
        stream_gen: 0,
        frame_id: 0,
        chunk_idx: 0,
        chunk_count: 1,
        capture_ts_us: 0,
    };
    let encoded = Datagram::encode(&header, b"opus").unwrap();
    assert_eq!(encoded[0], 5);
    let parsed = Datagram::parse(encoded).unwrap();
    assert_eq!(parsed.header.kind, DatagramKind::Audio);
    assert_eq!(parsed.header.kind.as_u8(), AUDIO_RESERVED_KIND);
    assert!(parsed.header.kind.is_reserved_v1());
    assert_eq!(&parsed.payload[..], b"opus");
    for bad in [
        DatagramHeader { monitor_id: 2, ..header },
        DatagramHeader { chunk_idx: 1, ..header },
        DatagramHeader { chunk_count: 2, ..header },
        DatagramHeader { flags: DatagramFlags::IDR, ..header },
    ] {
        assert!(Datagram::encode(&bad, b"opus").is_err());
    }
}

#[test]
fn datagram_zero_copy_payload_shares_allocation() {
    let header = DatagramHeader {
        kind: DatagramKind::VideoChunk,
        monitor_id: 0,
        flags: DatagramFlags::EMPTY,
        stream_gen: 1,
        frame_id: 9,
        chunk_idx: 0,
        chunk_count: 1,
        capture_ts_us: 42,
    };
    let header_bytes = {
        let mut out = [0u8; DATAGRAM_HEADER_LEN];
        header.encode_into(&mut out).unwrap();
        out
    };
    let mut raw = vec![0u8; DATAGRAM_HEADER_LEN + 64];
    raw[..DATAGRAM_HEADER_LEN].copy_from_slice(&header_bytes);
    let bytes = Bytes::from(raw);
    let base = bytes.as_ptr();

    let parsed = Datagram::parse(bytes.clone()).unwrap();
    assert_eq!(parsed.header, header);
    assert_eq!(parsed.payload.len(), 64);
    // Zero-copy: the payload slice points 20 bytes into the original allocation.
    assert_eq!(parsed.payload.as_ptr(), base.wrapping_add(DATAGRAM_HEADER_LEN));
}

#[test]
fn malformed_datagrams_rejected() {
    assert_eq!(
        Datagram::parse(Bytes::from(vec![0u8; DATAGRAM_HEADER_LEN - 1])),
        Err(ProtoError::Truncated)
    );

    let mk = |kind: u8, flags: u8, idx: u16, count: u16| {
        let mut buf = vec![0u8; DATAGRAM_HEADER_LEN];
        buf[0] = kind;
        buf[2] = flags;
        buf[8..10].copy_from_slice(&idx.to_le_bytes());
        buf[10..12].copy_from_slice(&count.to_le_bytes());
        Bytes::from(buf)
    };
    assert_eq!(Datagram::parse(mk(0, 0, 0, 1)), Err(ProtoError::UnknownKind(0)));
    assert_eq!(Datagram::parse(mk(6, 0, 0, 1)), Err(ProtoError::UnknownKind(6)));
    assert_eq!(Datagram::parse(mk(255, 0, 0, 1)), Err(ProtoError::UnknownKind(255)));
    assert!(matches!(
        Datagram::parse(mk(1, 0x80, 0, 1)),
        Err(ProtoError::InvalidDatagram("unknown datagram flag bits"))
    ));
    assert!(matches!(
        Datagram::parse(mk(1, 0, 0, 0)),
        Err(ProtoError::InvalidDatagram("chunk_count must be non-zero"))
    ));
    assert!(matches!(
        Datagram::parse(mk(1, 0, 5, 5)),
        Err(ProtoError::InvalidDatagram("chunk_idx >= chunk_count"))
    ));
    assert!(matches!(
        Datagram::parse(mk(2, 0, 54, 54)),
        Err(ProtoError::InvalidDatagram("chunk_idx >= chunk_count"))
    ));
    // Valid VideoFec indices parse.
    assert!(Datagram::parse(mk(2, 0, 53, 54)).is_ok());

    let header = DatagramHeader {
        kind: DatagramKind::VideoChunk,
        monitor_id: 0,
        flags: DatagramFlags::EMPTY,
        stream_gen: 0,
        frame_id: 0,
        chunk_idx: 0,
        chunk_count: 1,
        capture_ts_us: 0,
    };
    let too_big = vec![0u8; 65_536 - DATAGRAM_HEADER_LEN];
    assert!(matches!(
        Datagram::encode(&header, &too_big),
        Err(ProtoError::InvalidDatagram("datagram exceeds 65535 bytes"))
    ));
}

#[test]
fn stream_gen_epoch_values_roundtrip() {
    for epoch in 0u8..=255 {
        let header = DatagramHeader {
            kind: DatagramKind::CursorPos,
            monitor_id: 1,
            flags: DatagramFlags::EMPTY,
            stream_gen: epoch,
            frame_id: 0,
            chunk_idx: 0,
            chunk_count: 1,
            capture_ts_us: epoch as u64,
        };
        let bytes = Datagram::encode(&header, &[0u8; 8]).unwrap();
        assert_eq!(bytes[3], epoch);
        let parsed = Datagram::parse(bytes).unwrap();
        assert_eq!(parsed.header.stream_gen, epoch);
    }
}

#[test]
fn cursor_pos_payload_roundtrip_and_validation() {
    let pos = CursorPosPayload {
        x_norm: 0.25,
        y_norm: 0.875,
    };
    let encoded = pos.encode().unwrap();
    assert_eq!(CursorPosPayload::decode(&encoded).unwrap(), pos);
    assert!(CursorPosPayload::decode(&encoded[..7]).is_err());

    let nan = CursorPosPayload {
        x_norm: f32::NAN,
        y_norm: 0.5,
    };
    assert!(nan.encode().is_err());
    let mut bad = [0u8; 8];
    bad[..4].copy_from_slice(&f32::INFINITY.to_le_bytes());
    assert!(CursorPosPayload::decode(&bad).is_err());
}

#[test]
fn cursor_datagram_serialization_is_sub_millisecond() {
    let header = DatagramHeader {
        kind: DatagramKind::CursorPos,
        monitor_id: 0,
        flags: DatagramFlags::EMPTY,
        stream_gen: 3,
        frame_id: 0,
        chunk_idx: 0,
        chunk_count: 1,
        capture_ts_us: 1,
    };
    let payload = CursorPosPayload {
        x_norm: 0.5,
        y_norm: 0.5,
    }
    .encode()
    .unwrap();
    let start = std::time::Instant::now();
    for _ in 0..10_000 {
        let bytes = Datagram::encode(&header, &payload).unwrap();
        assert_eq!(bytes.len(), DATAGRAM_HEADER_LEN + 8);
    }
    let elapsed = start.elapsed();
    // Success criterion: cursor datagrams stay under 1 ms serialization each.
    assert!(
        elapsed < std::time::Duration::from_millis(500),
        "10k cursor datagrams took {elapsed:?} (>50us each)"
    );
}

fn xorshift(state: &mut u64) -> u64 {
    let mut x = *state;
    x ^= x << 13;
    x ^= x >> 7;
    x ^= x << 17;
    *state = x;
    x
}

#[test]
fn fuzz_like_mutations_never_panic() {
    let mut seed = 0x9E37_79B9_7F4A_7C15u64;
    let valid_frames: Vec<Vec<u8>> = sample_messages()
        .iter()
        .map(|m| encode_control(m).unwrap())
        .collect();
    let header = DatagramHeader {
        kind: DatagramKind::VideoFec,
        monitor_id: 1,
        flags: DatagramFlags::IDR,
        stream_gen: 9,
        frame_id: 12,
        chunk_idx: 1,
        chunk_count: 5,
        capture_ts_us: 99,
    };
    let valid_datagram = Datagram::encode(&header, &[0xAA; 64]).unwrap();

    for i in 0..2000 {
        let frame = &valid_frames[(xorshift(&mut seed) as usize) % valid_frames.len()];
        let r = xorshift(&mut seed);
        let mut mutated = frame.clone();
        match r % 4 {
            0 => {
                let cut = (r as usize / 4) % (mutated.len() + 1);
                mutated.truncate(cut);
            }
            1 => {
                let idx = (r as usize / 4) % mutated.len();
                mutated[idx] ^= (xorshift(&mut seed) & 0xFF) as u8;
            }
            2 => mutated.push((r >> 8) as u8),
            _ => {
                let idx = (r as usize / 4) % mutated.len();
                mutated[idx] = (xorshift(&mut seed) & 0xFF) as u8;
            }
        }
        let _ = decode_control(&mutated);

        let mut d = valid_datagram.to_vec();
        let dr = xorshift(&mut seed);
        match dr % 5 {
            0 => d.truncate((dr as usize / 5) % (DATAGRAM_HEADER_LEN + 8)),
            1 => {
                let idx = (dr as usize / 5) % d.len();
                d[idx] ^= 0xFF;
            }
            2 => d.push(0),
            3 => d.clear(),
            _ => {
                let len = (dr as usize / 5) % 64;
                d = (0..len).map(|n| (n as u8).wrapping_mul(i as u8)).collect();
            }
        }
        if let Ok(parsed) = Datagram::parse(Bytes::from(d)) {
            let _ = parsed.payload.len();
        }
    }

    // Hex helper used by QR pairing payloads.
    assert_eq!(hex::decode_hex("00ff10").unwrap(), vec![0, 255, 16]);
    assert_eq!(hex::encode_hex(&[0, 255, 16]), "00ff10");
    assert!(hex::decode_hex("0").is_err());
    assert!(hex::decode_hex("zz").is_err());
}
