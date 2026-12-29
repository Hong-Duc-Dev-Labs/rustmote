use std::time::{Duration, Instant};

use bytes::Bytes;
use rustmote_media::audio_codec::{
    AudioDecoder, AudioEncoder, FRAME_SAMPLES, MAX_ENCODED_BYTES, SAMPLE_RATE, STEREO_SAMPLES, mix_voice,
};
use rustmote_media::audio_jitter::{AudioJitterBuffer, AudioPlayout, MAX_BUFFERED_PACKETS, Playout};
use rustmote_media::audio_packet::{AudioPacket, MAX_PAYLOAD_BYTES};
use rustmote_proto::{AudioChannel::{self, Mic, System}, Datagram};

fn tone(index: usize) -> i16 {
    let phase = std::f64::consts::TAU * 440. * index as f64 / SAMPLE_RATE as f64;
    (phase.sin() * 12_000.) as i16
}

fn packet(channel: AudioChannel, seq: u32, epoch: u8) -> AudioPacket {
    AudioPacket { channel, sequence: seq, epoch, payload: Bytes::from_static(&[1, 2]) }
}

fn ms(n: u64) -> Duration { Duration::from_millis(n) }

#[test]
fn opus_stereo_and_voice_roundtrip_has_bounded_delay_and_noise() {
    for channel in [System, Mic] {
        let channels = channel.channels() as usize;
        let mut enc = AudioEncoder::new(channel).unwrap();
        let mut dec = AudioDecoder::new(channel).unwrap();
        let len = FRAME_SAMPLES * channels;
        let mut decoded = Vec::new();
        assert!(enc.encode(&[1; 100]).is_err());
        for n in 0..24 {
            let frame: Vec<_> = (0..len).map(|i| tone(n * FRAME_SAMPLES + i / channels)).collect();
            let data = enc.encode(&frame).unwrap();
            assert!((1..=MAX_ENCODED_BYTES).contains(&data.len()));
            let header = AudioPacket::header(channel, 2, n as u32, 20_000 * n as u64);
            let dg = Datagram::parse(Datagram::encode(&header, data).unwrap()).unwrap();
            let pkt = AudioPacket::parse(dg).unwrap();
            assert_eq!((pkt.sequence, pkt.epoch, pkt.channel), (n as u32, 2, channel));
            let mut out = vec![0; len];
            dec.decode(Some(&pkt.payload), false, &mut out).unwrap();
            decoded.extend(out);
        }
        // Compare after encoder lookahead, allowing the small phase shift of the voice filter.
        let ratio = (280..=350).map(|delay| {
            let (mut signal, mut noise) = (0., 0.);
            for i in 3 * FRAME_SAMPLES..decoded.len() / channels {
                let expected = f64::from(tone(i - delay));
                signal += expected * expected;
                let error = f64::from(decoded[i * channels]) - expected;
                noise += error * error;
            }
            10.0 * (signal / noise).log10()
        }).fold(f64::NEG_INFINITY, f64::max);
        eprintln!("{channel:?} roundtrip SNR {ratio:.1} dB");
        assert!(ratio > 12.0, "{channel:?} SNR {ratio:.1} dB");
        assert!(dec.decode(Some(&[]), false, &mut vec![0; len]).is_err());
        assert!(dec.decode(None, false, &mut vec![0; len]).is_ok());
    }
}

#[test]
fn jitter_reorders_at_wrap_recovers_loss_and_fades_after_five_frames() {
    let mut jitter = AudioJitterBuffer::new(Mic);
    let t = Instant::now();
    let mut first = packet(Mic, u32::MAX, 255);
    first.payload = Bytes::from_static(&[9]);
    assert!(jitter.push(first, t));
    assert!(jitter.push(packet(Mic, 1, 255), t + ms(10)));
    assert!(!jitter.push(packet(Mic, 1, 255), t + ms(11)));
    assert!(jitter.push(packet(Mic, 0, 255), t + ms(12)));
    assert_eq!(jitter.pop(t + ms(19)), Playout::Silence);
    let start = t + jitter.target_delay();
    assert_eq!(jitter.pop(start), Playout::Packet(Bytes::from_static(&[9])));
    assert!(matches!(jitter.pop(start + ms(20)), Playout::Packet(_)));
    assert!(matches!(jitter.pop(start + ms(40)), Playout::Packet(_)));
    assert!(jitter.push(packet(Mic, 3, 255), start + ms(55)));
    assert!(matches!(jitter.pop(start + ms(60)), Playout::Recover(_)));
    assert!(matches!(jitter.pop(start + ms(80)), Playout::Packet(_)));
    for i in 1..=5 {
        assert_eq!(jitter.pop(start + ms(80 + 20 * i)), Playout::Conceal { fade: i == 5 });
    }
    assert_eq!(jitter.pop(start + ms(200)), Playout::Silence);
}

#[test]
fn epochs_and_payloads_are_bounded_and_channels_are_isolated() {
    let mut jitter = AudioJitterBuffer::new(System);
    let t = Instant::now();
    assert!(jitter.push(packet(System, 0, 255), t));
    assert!(!jitter.push(packet(System, 0, 0), t + ms(50)));
    assert!(jitter.push(packet(System, 0, 0), t + ms(100)));
    assert!(!jitter.push(packet(System, 1, 255), t + ms(300)));
    assert!(!jitter.push(packet(Mic, 1, 0), t + ms(301)));
    for len in [0, MAX_PAYLOAD_BYTES + 1] {
        let mut bad = packet(System, 1, 0);
        bad.payload = Bytes::from(vec![0; len]);
        let dg = Datagram { header: AudioPacket::header(System, 0, 1, 0), payload: bad.payload.clone() };
        assert!(AudioPacket::parse(dg).is_none() && !jitter.push(bad, t + ms(302)));
    }
    for seq in 1..=500 {
        assert!(jitter.push(packet(System, seq, 0), t + ms(303)));
        assert!(jitter.queued() <= MAX_BUFFERED_PACKETS.min(4));
    }
    assert!(!matches!(jitter.pop(t + ms(400)), Playout::Packet(_)));
    assert!(jitter.push(packet(System, 2_000_000_000, 0), t + ms(401)));
    assert_eq!(jitter.queued(), 1);
}

#[test]
fn simulated_five_percent_loss_and_fifteen_ms_jitter_stay_bounded() {
    let mut jitter = AudioJitterBuffer::new(Mic);
    let mut enc = AudioEncoder::new(Mic).unwrap();
    let mut play = AudioPlayout::new(Mic).unwrap();
    let mut pcm = [0i16; FRAME_SAMPLES];
    let t = Instant::now();
    let mut drops = 0;
    let mut recovered = 0;
    let mut expanded = false;
    let mut rendered = 0;
    let mut seed = 42_u32;
    // Drop one pseudorandom frame per block of twenty, never the initial one.
    let mut drop_at = 7;
    for seq in 0..400_u32 {
        seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
        let now = t + ms(u64::from(seq) * 20);
        if seq == drop_at {
            drops += 1;
            drop_at = (seq / 20 + 1) * 20 + seed % 20;
        } else {
            let arrival = now + ms(u64::from(seed >> 28));
            let mut pkt = packet(Mic, seq, 1);
            let samples = std::array::from_fn::<_, FRAME_SAMPLES, _>(|i| tone(seq as usize * FRAME_SAMPLES + i));
            let data = Bytes::copy_from_slice(enc.encode(&samples).unwrap());
            pkt.payload = data.clone();
            play.push(pkt, arrival);
            jitter.push(AudioPacket { payload: data, ..packet(Mic, seq, 1) }, arrival);
        }
        let tick = now + ms(15);
        match jitter.pop(tick) {
            Playout::Recover(_) => recovered += 1,
            Playout::Packet(_) => rendered += 1,
            _ => {}
        }
        play.render(tick, &mut pcm);
        assert!(jitter.queued() <= MAX_BUFFERED_PACKETS);
        assert!((ms(20)..=ms(40)).contains(&jitter.target_delay()));
        expanded |= jitter.target_delay() == ms(40);
    }
    assert_eq!(drops, 20);
    assert!(expanded && recovered >= 15 && rendered >= 370, "recovered {recovered}, rendered {rendered}");
    assert!(pcm.iter().any(|v| *v != 0));
    play.clear();
    play.render(t + ms(9_000), &mut pcm);
    assert!(pcm.iter().all(|v| *v == 0));
}

#[test]
fn mixer_preserves_quiet_stereo_and_compresses_peaks_symmetrically() {
    let mut stereo = [i16::MAX; STEREO_SAMPLES];
    stereo[0] = i16::MIN;
    stereo[2] = -800;
    stereo[3] = 150;
    let mut voice = [i16::MAX; FRAME_SAMPLES];
    voice[0] = i16::MIN;
    voice[1] = 50;
    mix_voice(&mut stereo, &voice);
    assert!(stereo[0] < -24_576 && stereo[4] > 24_576 && stereo[4] < i16::MAX);
    assert_eq!(&stereo[2..4], &[-750, 200]);
}
