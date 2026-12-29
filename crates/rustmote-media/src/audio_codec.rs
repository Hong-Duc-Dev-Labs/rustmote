//! One fixed-duration Opus frame per datagram. PCM is signed, interleaved
//! 16-bit audio in the native byte order on both platforms.

use opusic_c::{Application, Bitrate, Channels, Decoder, Encoder, ErrorCode, InbandFec, SampleRate};
use rustmote_proto::AudioChannel;

pub const SAMPLE_RATE: u32 = 48_000;
pub const FRAME_MS: usize = 20;
pub const FRAME_SAMPLES: usize = SAMPLE_RATE as usize * FRAME_MS / 1000;
pub const STEREO_SAMPLES: usize = 2 * FRAME_SAMPLES;
pub const MAX_ENCODED_BYTES: usize = 600;

fn channels(channel: AudioChannel) -> Channels {
    match channel {
        AudioChannel::System => Channels::Stereo,
        AudioChannel::Mic => Channels::Mono,
    }
}

pub struct AudioEncoder {
    encoder: Encoder,
    samples: usize,
    packet: [u8; MAX_ENCODED_BYTES],
}

impl AudioEncoder {
    pub fn new(channel: AudioChannel) -> Result<Self, ErrorCode> {
        let (app, bitrate) = match channel {
            AudioChannel::System => (Application::Audio, 96_000),
            AudioChannel::Mic => (Application::Voip, 32_000),
        };
        let mut encoder = Encoder::new(channels(channel), SampleRate::Hz48000, app)?;
        encoder.set_bitrate(Bitrate::Value(bitrate))?;
        encoder.set_vbr(true)?;
        encoder.set_vbr_constraint(true)?;
        encoder.set_dtx(true)?;
        if channel == AudioChannel::Mic {
            encoder.set_inband_fec(InbandFec::Mode1)?;
            encoder.set_packet_loss(5)?;
        }
        Ok(Self {
            encoder,
            samples: FRAME_SAMPLES * channel.channels() as usize,
            packet: [0; MAX_ENCODED_BYTES],
        })
    }

    pub fn reset(&mut self) -> Result<(), ErrorCode> {
        self.encoder.reset()
    }

    pub fn encode(&mut self, pcm: &[i16]) -> Result<&[u8], ErrorCode> {
        if pcm.len() != self.samples {
            return Err(ErrorCode::BadArg);
        }
        // The safe binding takes u16 sample words, passed unchanged to opus_int16.
        let count = self.encoder.encode_to_slice(bytemuck::cast_slice(pcm), &mut self.packet)?;
        Ok(&self.packet[..count])
    }
}

pub struct AudioDecoder {
    decoder: Decoder,
    samples: usize,
}

impl AudioDecoder {
    pub fn new(channel: AudioChannel) -> Result<Self, ErrorCode> {
        Ok(Self {
            decoder: Decoder::new(channels(channel), SampleRate::Hz48000)?,
            samples: FRAME_SAMPLES * channel.channels() as usize,
        })
    }

    pub fn reset(&mut self) -> Result<(), ErrorCode> {
        self.decoder.reset()
    }

    /// Use None for packet loss. With FEC, Opus decodes the *previous*
    /// frame from the following packet and falls back to PLC if unavailable.
    pub fn decode(&mut self, packet: Option<&[u8]>, fec: bool, pcm: &mut [i16]) -> Result<(), ErrorCode> {
        if pcm.len() != self.samples {
            return Err(ErrorCode::BadArg);
        }
        if let Some(data) = packet
            && (data.is_empty() || data.len() > super::audio_packet::MAX_PAYLOAD_BYTES
                || self.decoder.get_nb_samples(data)? != FRAME_SAMPLES)
        {
            return Err(ErrorCode::InvalidPacket);
        }
        let count = self.decoder.decode_to_slice(
            packet.unwrap_or_default(), bytemuck::cast_slice_mut(pcm), fec,
        )?;
        if count != FRAME_SAMPLES {
            return Err(ErrorCode::InvalidPacket);
        }
        Ok(())
    }
}

/// Smooth limiter above 75% full scale, leaving quiet samples unchanged.
pub fn mix_voice(stereo: &mut [i16; STEREO_SAMPLES], voice: &[i16; FRAME_SAMPLES]) {
    for (pair, &mic) in stereo.chunks_exact_mut(2).zip(voice) {
        for sample in pair {
            let sum = i32::from(*sample) + i32::from(mic);
            let over = (sum.abs() - 24_576).max(0);
            let limited = if over == 0 { sum } else {
                sum.signum() * (24_576 + over * 8191 / (8191 + over))
            };
            *sample = limited as i16;
        }
    }
}
