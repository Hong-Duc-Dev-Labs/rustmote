//! Audio negotiation and datagram routing shared by both native shells.
//! Only explicit local UI actions can enable the local microphone.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Instant;

use rustmote_core::{PeerPermissions, SessionRole};
use rustmote_media::audio_codec::{AudioEncoder, FRAME_SAMPLES, SAMPLE_RATE, STEREO_SAMPLES, mix_voice};
use rustmote_media::audio_jitter::AudioPlayout;
use rustmote_media::audio_packet::AudioPacket;
use rustmote_proto::{AudioChannel::{self, Mic, System}, ControlMsg, Datagram, DatagramKind, HostCapabilities};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::{SessionDatagrams, SessionPermissionGuard, TransportError};
use crate::session::CLOSE_REVOKED;

/// Device/UI status, also used by Android's direct-buffer audio bridge.
pub const AVAILABLE: u8 = 1;
pub const SPEAKER: u8 = 2;
pub const MICROPHONE: u8 = 4;
pub const CAPTURE_SYSTEM: u8 = 8;
pub const PLAYBACK: u8 = 16;
pub const HOST: u8 = 32;
pub const REMOTE_MIC: u8 = 64;
pub const PLAY_SYSTEM: u8 = 128;

static NEXT_ID: AtomicU64 = AtomicU64::new(1);

#[derive(Default)]
struct Policy {
    lease: Option<crate::acl::PermissionLease>,
    speaker: bool,
    microphone: bool,
    remote_mic: bool,
    system: bool,
}

#[derive(Default)]
struct SendChannel {
    codec: Option<AudioEncoder>,
    epoch: u8,
    seq: u32,
}

pub struct SessionAudio {
    id: u64,
    role: SessionRole,
    capabilities: HostCapabilities,
    guard: SessionPermissionGuard,
    dgrams: SessionDatagrams,
    control: mpsc::UnboundedSender<ControlMsg>,
    policy: Mutex<Policy>,
    tx: [Mutex<SendChannel>; 2],
    rx: [Mutex<Option<AudioPlayout>>; 2],
    started: Instant,
    closed: AtomicBool,
}

impl SessionAudio {
    fn new(role: SessionRole, capabilities: HostCapabilities, guard: SessionPermissionGuard,
        dgrams: SessionDatagrams, control: mpsc::UnboundedSender<ControlMsg>) -> Self {
        Self {
            id: NEXT_ID.fetch_add(1, Ordering::Relaxed),
            role, capabilities, guard, dgrams, control,
            policy: Mutex::new(Policy::default()),
            tx: std::array::from_fn(|_| Mutex::new(SendChannel::default())),
            rx: std::array::from_fn(|_| Mutex::new(None)),
            started: Instant::now(),
            closed: AtomicBool::new(false),
        }
    }

    pub fn id(&self) -> u64 { self.id }

    pub fn is_host(&self) -> bool { self.role == SessionRole::Host }

    pub fn peer_id(&self) -> iroh::EndpointId { self.guard.peer_id() }

    pub fn supported(&self) -> bool {
        self.capabilities.contains(HostCapabilities::AUDIO_SYSTEM)
            || self.capabilities.contains(HostCapabilities::AUDIO_MIC)
    }

    pub fn closed(&self) -> bool {
        self.closed.load(Ordering::Acquire) || self.dgrams.connection().close_reason().is_some()
    }

    fn lock(&self) -> MutexGuard<'_, Policy> {
        self.policy.lock().unwrap_or_else(|p| p.into_inner())
    }

    fn authorized(&self) -> bool {
        self.supported() && !self.closed() && self.guard.has_permission(PeerPermissions::AUDIO)
    }

    fn signal(&self, msg: ControlMsg) { let _ = self.control.send(msg); }

    fn request_system(&self) {
        self.signal(ControlMsg::AudioStart { channel: System, sample_rate_hz: SAMPLE_RATE, channels: 2 });
    }

    fn permission_changed(&self, initial: bool) {
        let lease = if self.supported() { self.guard.lease(PeerPermissions::AUDIO) } else { None };
        let mut policy = self.lock();
        if policy.lease.as_ref().is_some_and(|lease| lease.active()) { return; }
        if policy.lease.is_some() {
            if policy.microphone {
                self.signal(ControlMsg::AudioState { channel: Mic, active: false });
            }
            *policy = Policy::default();
            self.clear_playback();
            self.restart_capture(Mic);
            self.restart_capture(System);
            if self.capabilities.contains(HostCapabilities::AUDIO_SYSTEM) {
                self.signal(if self.is_host() {
                    ControlMsg::AudioState { channel: System, active: false }
                } else {
                    ControlMsg::AudioStop { channel: System }
                });
            }
        }
        if lease.is_some() {
            policy.lease = lease;
            policy.speaker = true;
            if self.capabilities.contains(HostCapabilities::AUDIO_SYSTEM) {
                if self.is_host() {
                    // Also allows the viewer to request system audio when a grant
                    // is made during a running session.
                    if !initial {
                        self.signal(ControlMsg::AudioState { channel: System, active: true });
                    }
                } else {
                    self.request_system();
                    policy.system = true;
                }
            }
        }
    }

    /// Return true for all audio controls, including unsupported or denied
    /// requests, so no platform can reinterpret them as device permissions.
    pub fn handle_control(&self, msg: &ControlMsg) -> bool {
        if !matches!(msg, ControlMsg::AudioStart { .. } | ControlMsg::AudioStop { .. } | ControlMsg::AudioState { .. }) {
            return false;
        }
        if !self.authorized() || self.guard.check_control_permission(msg).is_err() { return true; }
        let mut policy = self.lock();
        if !policy.lease.as_ref().is_some_and(|lease| lease.active()) { return true; }
        match *msg {
            ControlMsg::AudioStart { channel: System, .. } if self.is_host()
                && self.capabilities.contains(HostCapabilities::AUDIO_SYSTEM) => {
                policy.system = true;
            }
            ControlMsg::AudioStop { channel: System } if self.is_host() => {
                policy.system = false;
            }
            ControlMsg::AudioState { channel: System, active } if !self.is_host()
                && self.capabilities.contains(HostCapabilities::AUDIO_SYSTEM) => {
                if active && policy.speaker {
                    // A request may have crossed the host's grant in flight.
                    self.request_system();
                }
                policy.system = active && policy.speaker;
                if !active { self.clear_channel(System); }
            }
            ControlMsg::AudioState { channel: Mic, active }
                if self.capabilities.contains(HostCapabilities::AUDIO_MIC) => {
                policy.remote_mic = active;
                if !active { self.clear_channel(Mic); }
            }
            _ => {} // A remote request never turns on the local microphone.
        }
        true
    }

    pub fn set_mic(&self, enabled: bool) -> bool {
        if !self.capabilities.contains(HostCapabilities::AUDIO_MIC) || (enabled && !self.authorized()) {
            return false;
        }
        let mut policy = self.lock();
        if !policy.lease.as_ref().is_some_and(|lease| lease.active()) { return false; }
        if policy.microphone != enabled {
            policy.microphone = enabled;
            self.restart_capture(Mic);
            self.signal(ControlMsg::AudioState { channel: Mic, active: enabled });
        }
        true
    }

    pub fn set_speaker(&self, enabled: bool) -> bool {
        if !self.authorized() { return false; }
        let mut policy = self.lock();
        if !policy.lease.as_ref().is_some_and(|lease| lease.active()) { return false; }
        if policy.speaker == enabled { return true; }
        policy.speaker = enabled;
        if !enabled { self.clear_playback(); }
        if !self.is_host() && self.capabilities.contains(HostCapabilities::AUDIO_SYSTEM) {
            policy.system = enabled;
            if enabled { self.request_system(); } else { self.signal(ControlMsg::AudioStop { channel: System }); }
        }
        true
    }

    pub fn flags(&self) -> u8 {
        let mut flags = if self.is_host() { HOST } else { 0 };
        if !self.authorized() { return flags; }
        let p = self.lock();
        if !p.lease.as_ref().is_some_and(|lease| lease.active()) { return flags; }
        flags |= AVAILABLE;
        if p.speaker { flags |= SPEAKER; }
        if p.microphone { flags |= MICROPHONE; }
        if p.remote_mic { flags |= REMOTE_MIC; }
        if p.system && self.is_host() { flags |= CAPTURE_SYSTEM; }
        if p.system && !self.is_host() && p.speaker { flags |= PLAY_SYSTEM; }
        if p.speaker && (p.remote_mic || (p.system && !self.is_host())) { flags |= PLAYBACK; }
        flags
    }

    fn clear_channel(&self, channel: AudioChannel) {
        if let Some(playout) = self.rx[channel as usize].lock().unwrap_or_else(|p| p.into_inner()).as_mut() {
            playout.clear();
        }
    }

    fn clear_playback(&self) {
        self.clear_channel(System);
        self.clear_channel(Mic);
    }

    pub fn restart_capture(&self, channel: AudioChannel) {
        let mut tx = self.tx[channel as usize].lock().unwrap_or_else(|p| p.into_inner());
        tx.seq = 0;
        tx.epoch = tx.epoch.wrapping_add(1);
        if let Some(codec) = tx.codec.as_mut() { let _ = codec.reset(); }
    }

    /// Called by OS capture workers. Encoding cannot queue data behind video.
    pub fn capture(&self, channel: AudioChannel, pcm: &[i16]) -> bool {
        // A re-grant must never combine an earlier mic choice with a new lease.
        // Serialize the encoder handoff with mute/restart (policy -> tx).
        let policy = self.lock();
        let enabled = match channel {
            Mic => policy.microphone,
            System => self.is_host() && policy.system,
        };
        if !enabled || self.closed() { return false; }
        let Some(lease) = policy.lease.as_ref().filter(|lease| lease.active()).cloned() else { return false };
        let mut tx = self.tx[channel as usize].lock().unwrap_or_else(|p| p.into_inner());
        drop(policy);
        if tx.codec.is_none() { tx.codec = AudioEncoder::new(channel).ok(); }
        let header = AudioPacket::header(channel, tx.epoch, tx.seq, self.started.elapsed().as_micros() as u64);
        tx.seq = tx.seq.wrapping_add(1);
        let Some(codec) = tx.codec.as_mut() else { return false };
        let Ok(payload) = codec.encode(pcm) else { return false };
        if !lease.active() || self.closed() { return false; }
        self.dgrams.try_send_datagram(&header, payload).is_ok()
    }

    fn receive(&self, datagram: Datagram) {
        let Some(pkt) = AudioPacket::parse(datagram) else { return };
        let policy = self.lock();
        if !policy.speaker || !policy.lease.as_ref().is_some_and(|lease| lease.active())
            || (pkt.channel == Mic && !policy.remote_mic)
            || (pkt.channel == System && (self.is_host() || !policy.system)) { return; }
        let mut rx = self.rx[pkt.channel as usize].lock().unwrap_or_else(|p| p.into_inner());
        drop(policy);
        if rx.is_none() { *rx = AudioPlayout::new(pkt.channel).ok(); }
        if let Some(playout) = rx.as_mut() { playout.push(pkt, Instant::now()); }
    }

    /// Pull exactly one 20 ms stereo frame on the OS playback thread.
    pub fn render(&self, output: &mut [i16; STEREO_SAMPLES]) {
        output.fill(0);
        let flags = self.flags();
        if flags & PLAYBACK == 0 { return; }
        let now = Instant::now();
        if flags & PLAY_SYSTEM != 0
            && let Some(playout) = self.rx[System as usize].lock().unwrap_or_else(|p| p.into_inner()).as_mut()
        {
            playout.render(now, output);
        }
        if flags & REMOTE_MIC != 0
            && let Some(playout) = self.rx[Mic as usize].lock().unwrap_or_else(|p| p.into_inner()).as_mut()
        {
            let mut voice = [0; FRAME_SAMPLES];
            playout.render(now, &mut voice);
            mix_voice(output, &voice);
        }
    }
}

/// A single reader per QUIC connection. Audio is routed immediately even if
/// a host is waiting on a monitor change or the video decoder is busy.
pub struct DatagramPump {
    pub audio: Arc<SessionAudio>,
    task: JoinHandle<()>,
    video: mpsc::Receiver<Datagram>,
}

impl DatagramPump {
    pub fn start(
        role: SessionRole, capabilities: HostCapabilities, guard: SessionPermissionGuard,
        dgrams: SessionDatagrams, control: mpsc::UnboundedSender<ControlMsg>,
    ) -> Self {
        let mut changes = guard.changes();
        let audio = Arc::new(SessionAudio::new(role, capabilities, guard, dgrams.clone(), control));
        audio.permission_changed(true);
        let (video_tx, video) = mpsc::channel(512);
        let target = audio.clone();
        let task = tokio::spawn(async move {
            let mut invalid = 0u32;
            loop {
                tokio::select! {
                    biased;
                    _ = changes.changed() => {
                        if target.guard.current_permissions().is_none() {
                            dgrams.close(CLOSE_REVOKED, "rustmote: revoked");
                            break;
                        }
                        target.permission_changed(false);
                    }
                    dg = dgrams.recv_datagram() => match dg {
                        Ok(datagram) if datagram.header.kind == DatagramKind::Audio => target.receive(datagram),
                        Ok(datagram) if role == SessionRole::Viewer => { let _ = video_tx.try_send(datagram); }
                        Ok(_) => {}
                        Err(TransportError::Proto(err)) => {
                            invalid = invalid.saturating_add(1);
                            if invalid.is_power_of_two() { log::debug!("Ignoring malformed datagram #{invalid}: {err}"); }
                        }
                        Err(_) => break,
                    }
                }
            }
            target.closed.store(true, Ordering::Release);
        });
        Self { audio, task, video }
    }

    pub async fn recv(&mut self) -> Option<Datagram> { self.video.recv().await }
}

impl Drop for DatagramPump {
    fn drop(&mut self) {
        self.audio.closed.store(true, Ordering::Release);
        self.task.abort();
    }
}
