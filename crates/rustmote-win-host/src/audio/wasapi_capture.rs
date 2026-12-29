use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rustmote_media::audio_codec::{FRAME_SAMPLES, SAMPLE_RATE, STEREO_SAMPLES};
use rustmote_proto::AudioChannel;
use wasapi::{AudioClient, AudioClientProperties, Direction, SampleType, StreamCategory, StreamMode, WasapiError, WaveFormat};

use super::{PLAYING, Worker, default_device};

/// Fractional phase survives arbitrary WASAPI packet boundaries. Resample
/// once per frame, keeping left/right perfectly aligned.
struct PcmFrames {
    rate: u32,
    channels: usize,
    phase: u32,
    previous: [i16; 2],
    initialized: bool,
    frame: [i16; STEREO_SAMPLES],
    used: usize,
}

impl PcmFrames {
    fn new(rate: u32, channels: usize) -> Self {
        Self { rate, channels, phase: 0, previous: [0; 2], initialized: false, frame: [0; STEREO_SAMPLES], used: 0 }
    }

    fn push(&mut self, pcm: &[i16], mut emit: impl FnMut(&[i16])) {
        for current in pcm.chunks_exact(self.channels) {
            if !self.initialized {
                self.previous[..self.channels].copy_from_slice(current);
                self.initialized = true;
            }
            while self.phase < SAMPLE_RATE {
                for (ch, &sample) in current.iter().enumerate() {
                    let a = i64::from(self.previous[ch]);
                    self.frame[self.used] = if self.rate == SAMPLE_RATE { sample } else {
                        (a + (i64::from(sample) - a) * i64::from(self.phase) / i64::from(SAMPLE_RATE)) as i16
                    };
                    self.used += 1;
                }
                if self.used == self.channels * FRAME_SAMPLES {
                    emit(&self.frame[..self.used]);
                    self.used = 0;
                }
                self.phase += self.rate;
            }
            self.phase -= SAMPLE_RATE;
            self.previous[..self.channels].copy_from_slice(current);
        }
    }
}

fn open(mut client: AudioClient, rate: u32, channels: usize) -> Result<AudioClient, WasapiError> {
    let format = WaveFormat::new(16, 16, SampleType::Int, rate as usize, channels, None);
    client.initialize_client(&format, Direction::Capture,
        StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 }, None)?;
    Ok(client)
}

pub(super) fn mic(worker: &Worker) -> Result<(), WasapiError> {
    let device = default_device(true)?;
    let client = device.get_iaudioclient()?;
    let _ = client.set_properties(AudioClientProperties::new().set_category(StreamCategory::Communications));
    let rate = client.get_mixformat()?.get_samplespersec().clamp(8_000, 192_000);
    let client = open(client, rate, 1)?;
    if let Ok(aec) = client.get_aec_control() {
        let render = default_device(false).and_then(|device| device.get_id()).ok();
        let _ = aec.set_echo_cancellation_render_endpoint(render);
    }
    capture(worker, client, AudioChannel::Mic, rate, Some(device.get_id()?))
}

pub(super) fn system(worker: &Worker) -> Result<(), WasapiError> {
    // wasapi 0.27 uses ActivateAudioInterfaceAsync and
    // PROCESS_LOOPBACK_MODE_EXCLUDE_TARGET_PROCESS_TREE when include_tree=false.
    let process = AudioClient::new_application_loopback_client(std::process::id(), false)
        .and_then(|client| open(client, SAMPLE_RATE, 2));
    match process {
        Ok(client) => capture(worker, client, AudioChannel::System, SAMPLE_RATE, None),
        Err(_) => {
            let device = default_device(false)?;
            let client = device.get_iaudioclient()?;
            let rate = client.get_mixformat()?.get_samplespersec().clamp(8_000, 192_000);
            capture(worker, open(client, rate, 2)?, AudioChannel::System, rate, Some(device.get_id()?))
        }
    }
}

fn capture(worker: &Worker, client: AudioClient, channel: AudioChannel, rate: u32,
    endpoint: Option<String>) -> Result<(), WasapiError> {
    let event = client.set_get_eventhandle()?;
    let source = client.get_audiocaptureclient()?;
    let channels = usize::from(channel.channels());
    let mut pcm = PcmFrames::new(rate, channels);
    // Process loopback does not implement GetBufferSize reliably. Bound the
    // scratch buffer independently to 100 ms at the negotiated sample rate.
    let mut scratch = vec![0i16; rate as usize / 10 * channels];
    let fallback = channel == AudioChannel::System && endpoint.is_some();
    let mut muted_until = Instant::now();
    let mut last_check = Instant::now();
    worker.audio.restart_capture(channel);
    client.start_stream()?;
    while worker.active() {
        let ready = event.wait_for_event(40).is_ok();
        if last_check.elapsed() >= Duration::from_millis(400) {
            if let Some(id) = &endpoint
                && default_device(channel == AudioChannel::Mic)?.get_id()? != *id { break; }
            last_check = Instant::now();
        }
        if !ready { continue; }
        while worker.active() && source.get_next_packet_size()?.unwrap_or(0) > 0 {
            let (frames, _) = source.read_from_device(bytemuck::cast_slice_mut(&mut scratch))?;
            if frames == 0 { break; }
            if fallback && PLAYING.load(Ordering::Acquire) != 0 {
                muted_until = Instant::now() + Duration::from_millis(120);
            }
            if fallback && Instant::now() < muted_until {
                pcm.used = 0;
                continue;
            }
            pcm.push(&scratch[..frames as usize * channels], |frame| {
                worker.audio.capture(channel, frame);
            });
        }
    }
    client.stop_stream()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn resampling_is_continuous_across_irregular_device_chunks() {
        for (rate, channels) in [(44_100, 2), (48_000, 1), (96_000, 2)] {
            let input: Vec<i16> = (0..rate).flat_map(|_| [1234, -1234].into_iter().take(channels)).collect();
            let mut frames = PcmFrames::new(rate, channels);
            let mut count = 0;
            for chunk in input.chunks(137 * channels) {
                frames.push(chunk, |samples| {
                    assert_eq!(samples.len(), FRAME_SAMPLES * channels);
                    assert!(samples.chunks(channels).all(|pair| pair == &input[..channels]));
                    count += 1;
                });
            }
            assert_eq!(count, 50);
            assert_eq!(frames.used, 0);
        }
    }
}
