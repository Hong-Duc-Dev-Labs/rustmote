//! WASAPI device workers. Each worker owns all of its COM interfaces and
//! polls only while the corresponding channel is negotiated and authorized.
mod wasapi_capture;
mod wasapi_render;

use std::sync::{Arc, atomic::{AtomicBool, AtomicUsize, Ordering}};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustmote_transport::session_audio::{CAPTURE_SYSTEM, MICROPHONE, PLAYBACK, SessionAudio};
use wasapi::{DeviceEnumerator, Direction, Role, WasapiError};
use windows::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL};

/// Endpoint-loopback fallback sees playback from *all* of our connections.
static PLAYING: AtomicUsize = AtomicUsize::new(0);

struct Worker {
    audio: Arc<SessionAudio>,
    stop: Arc<AtomicBool>,
    mode: u8,
}

impl Worker {
    fn running(&self) -> bool {
        !self.stop.load(Ordering::Acquire) && !self.audio.closed()
    }

    fn active(&self) -> bool {
        self.running() && self.audio.flags() & self.mode != 0
    }

    fn run(self) {
        if wasapi::initialize_mta().is_err() { return; }
        // SAFETY: the pseudo handle belongs to this worker thread.
        unsafe { let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL); }
        let mut failures = 0_u32;
        while self.running() {
            if !self.active() {
                thread::sleep(Duration::from_millis(20));
                continue;
            }
            let result = match self.mode {
                PLAYBACK => wasapi_render::run(&self),
                MICROPHONE => wasapi_capture::mic(&self),
                _ => wasapi_capture::system(&self),
            };
            if let Err(err) = result {
                failures = failures.saturating_add(1);
                if failures.is_power_of_two() {
                    tracing::warn!("WASAPI worker {} will reopen the device: {err}", self.mode);
                }
                // Device invalidated, disconnected or no default endpoint.
                thread::sleep(Duration::from_millis(200));
            } else {
                failures = 0;
            }
        }
        wasapi::deinitialize();
    }
}

fn default_device(input: bool) -> Result<wasapi::Device, WasapiError> {
    let (direction, role) = if input {
        (Direction::Capture, Role::Communications)
    } else {
        (Direction::Render, Role::Console)
    };
    DeviceEnumerator::new()?.get_default_device_for_role(direction, role)
}

/// Dropping the session signals every worker immediately. Joins run outside
/// Tokio's I/O workers because a driver may still be closing a device.
pub struct WindowsAudio {
    stop: Arc<AtomicBool>,
    threads: Vec<JoinHandle<()>>,
}

impl WindowsAudio {
    pub fn start(audio: &Arc<SessionAudio>) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let mut threads = Vec::new();
        if audio.supported() {
            for (mode, name) in [
                (CAPTURE_SYSTEM, "rustmote-loopback"),
                (MICROPHONE, "rustmote-mic"),
                (PLAYBACK, "rustmote-playback"),
            ] {
                if mode == CAPTURE_SYSTEM && !audio.is_host() { continue; }
                let worker = Worker { audio: audio.clone(), stop: stop.clone(), mode };
                match thread::Builder::new().name(name.to_owned()).spawn(move || worker.run()) {
                    Ok(handle) => threads.push(handle),
                    Err(error) => tracing::warn!("Unable to start {name}: {error}"),
                }
            }
        }
        Self { stop, threads }
    }
}

impl Drop for WindowsAudio {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        let threads = std::mem::take(&mut self.threads);
        if !threads.is_empty() {
            let _ = thread::Builder::new().name("rustmote-audio-join".into()).spawn(move || {
                for thread in threads { let _ = thread.join(); }
            });
        }
    }
}
