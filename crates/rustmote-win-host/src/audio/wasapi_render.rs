use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use rustmote_media::audio_codec::{SAMPLE_RATE, STEREO_SAMPLES};
use wasapi::{Direction, SampleType, StreamMode, WasapiError, WaveFormat};

use super::{PLAYING, Worker, default_device};

struct PlaybackGuard;
impl Drop for PlaybackGuard {
    fn drop(&mut self) { PLAYING.fetch_sub(1, Ordering::AcqRel); }
}

pub(super) fn run(worker: &Worker) -> Result<(), WasapiError> {
    let device = default_device(false)?;
    let id = device.get_id()?;
    let mut client = device.get_iaudioclient()?;
    let format = WaveFormat::new(16, 16, SampleType::Int, SAMPLE_RATE as usize, 2, None);
    client.initialize_client(&format, Direction::Render,
        StreamMode::EventsShared { autoconvert: true, buffer_duration_hns: 200_000 }, None)?;
    let event = client.set_get_eventhandle()?;
    let render = client.get_audiorenderclient()?;
    let mut samples = [0i16; STEREO_SAMPLES];
    let mut cursor = samples.len();
    let mut last_check = Instant::now();
    PLAYING.fetch_add(1, Ordering::AcqRel);
    let _playback = PlaybackGuard;
    client.start_stream()?;
    while worker.active() {
        let ready = event.wait_for_event(40).is_ok();
        if last_check.elapsed() >= Duration::from_millis(400) {
            if default_device(false)?.get_id()? != id { break; }
            last_check = Instant::now();
        }
        if !ready { continue; }
        let mut space = client.get_available_space_in_frames()? as usize * 2;
        while space > 0 && worker.active() {
            if cursor == samples.len() {
                worker.audio.render(&mut samples);
                cursor = 0;
            }
            let count = space.min(samples.len() - cursor);
            render.write_to_device(bytemuck::cast_slice(&samples[cursor..cursor + count]), None)?;
            space -= count;
            cursor += count;
        }
    }
    client.stop_stream()
}
