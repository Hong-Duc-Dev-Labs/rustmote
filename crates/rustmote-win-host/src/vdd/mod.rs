//! Optional virtual display subsystem: backend contract (from `rustmote-core`),
//! SudoVDA IOCTL client, lifecycle manager with 3 s driver watchdog heartbeat +
//! RAII teardown, layout persistence and guided install helper.

pub mod installer;
pub mod layout;
pub mod sudovda;

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustmote_core::{
    DriverStatus, VirtualDisplayBackend, VirtualDisplaySpec, VirtualMonitorHandle,
};

use crate::error::HostError;

pub use layout::{LayoutPreference, LayoutStore, VirtualDisplaySide, layout_rect};
pub use sudovda::SudoVdaBackend;

/// Host heartbeat cadence (must stay well below SudoVDA's 3 s watchdog).
pub const HEARTBEAT_INTERVAL: Duration = Duration::from_millis(1000);
/// Driver watchdog budget used for recovery decisions.
pub const WATCHDOG_TIMEOUT: Duration = Duration::from_millis(3000);
/// Consecutive ping failures before a stale entry is detached and forgotten.
pub const WATCHDOG_GRACE_FAILURES: u32 = 3;

/// Pure heartbeat deadline tracker (unit-tested without sleeps).
#[derive(Debug, Clone, Copy)]
pub struct WatchdogClock {
    last_keepalive: Instant,
}

impl WatchdogClock {
    #[must_use]
    pub fn new(now: Instant) -> Self {
        Self {
            last_keepalive: now,
        }
    }

    pub fn record(&mut self, now: Instant) {
        self.last_keepalive = now;
    }

    #[must_use]
    pub fn last_keepalive(&self) -> Instant {
        self.last_keepalive
    }

    #[must_use]
    pub fn is_due(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_keepalive) >= HEARTBEAT_INTERVAL
    }

    #[must_use]
    pub fn is_stale(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.last_keepalive) >= WATCHDOG_TIMEOUT
    }
}

/// True when repeated ping failures mean the monitor should be treated as
/// stale and removed.
#[must_use]
pub const fn should_drop_entry(failed_pings: u32) -> bool {
    failed_pings >= WATCHDOG_GRACE_FAILURES
}

#[derive(Debug, Clone)]
struct Entry {
    handle: VirtualMonitorHandle,
    failed_pings: u32,
}

/// Snapshot of one active virtual display for UI/telemetry.
#[derive(Debug, Clone)]
pub struct ActiveVirtualDisplay {
    pub peer: [u8; 32],
    pub handle: VirtualMonitorHandle,
}

struct ManagerInner {
    backend: Arc<dyn VirtualDisplayBackend>,
    entries: Mutex<HashMap<[u8; 32], Entry>>,
    last_error: Mutex<Option<String>>,
}

impl ManagerInner {
    fn set_error(&self, message: impl Into<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(message.into());
    }

    fn heartbeat_tick(&self, _now: Instant) -> usize {
        let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
        let mut stale = Vec::new();
        for (peer, entry) in guard.iter_mut() {
            match self.backend.ping(&entry.handle) {
                Ok(()) => entry.failed_pings = 0,
                Err(err) => {
                    entry.failed_pings = entry.failed_pings.saturating_add(1);
                    self.set_error(format!("watchdog ping failed: {err}"));
                    if should_drop_entry(entry.failed_pings) {
                        stale.push(*peer);
                    }
                }
            }
        }
        let mut dropped = 0usize;
        for peer in stale {
            if let Some(entry) = guard.remove(&peer) {
                if let Err(err) = self.backend.detach_display(&entry.handle) {
                    self.set_error(format!("stale display detach failed: {err}"));
                }
                dropped += 1;
            }
        }
        dropped
    }

    fn detach_all(&self) -> usize {
        let entries: Vec<Entry> = {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().map(|(_, entry)| entry).collect()
        };
        let mut detached = 0usize;
        for entry in entries {
            if let Err(err) = self.backend.detach_display(&entry.handle) {
                self.set_error(format!("teardown detach failed: {err}"));
            }
            detached += 1;
        }
        detached
    }
}

/// Host-wide virtual display lifecycle manager (one backend, max 2 hosts wide
/// enforced by `VirtualDisplayGovernor` in the session layer).
pub struct VirtualDisplayManager {
    inner: Arc<ManagerInner>,
    stop: Arc<AtomicBool>,
    thread: Mutex<Option<JoinHandle<()>>>,
}

impl VirtualDisplayManager {
    /// Create the manager, sweep stale monitors recorded by a previous process
    /// (when the driver is present) and start the 1 s keepalive thread.
    #[must_use]
    pub fn new(backend: Arc<dyn VirtualDisplayBackend>) -> Self {
        let inner = Arc::new(ManagerInner {
            backend: backend.clone(),
            entries: Mutex::new(HashMap::new()),
            last_error: Mutex::new(None),
        });
        if backend.is_installed().is_ready()
            && let Err(err) = backend.sweep_stale()
        {
            inner.set_error(format!("startup orphan sweep failed: {err}"));
        }
        let stop = Arc::new(AtomicBool::new(false));
        let stop_thread = stop.clone();
        let weak: Weak<ManagerInner> = Arc::downgrade(&inner);
        let thread = thread::Builder::new()
            .name("rustmote-vdd-wd".into())
            .spawn(move || {
                let mut remaining = HEARTBEAT_INTERVAL;
                while !stop_thread.load(Ordering::Relaxed) {
                    let slice = remaining.min(Duration::from_millis(20));
                    thread::sleep(slice);
                    remaining = remaining.saturating_sub(slice);
                    if !remaining.is_zero() {
                        continue;
                    }
                    remaining = HEARTBEAT_INTERVAL;
                    if stop_thread.load(Ordering::Relaxed) {
                        break;
                    }
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    inner.heartbeat_tick(Instant::now());
                }
            })
            .ok();
        if thread.is_none() {
            inner.set_error("failed to start virtual display watchdog thread");
        }
        Self {
            inner,
            stop,
            thread: Mutex::new(thread),
        }
    }

    #[must_use]
    pub fn is_ready(&self) -> bool {
        self.inner.backend.is_installed().is_ready()
    }

    #[must_use]
    pub fn driver_status(&self) -> DriverStatus {
        self.inner.backend.is_installed()
    }

    /// Attach a new virtual display for `peer` or update the existing one.
    pub fn attach_or_update(
        &self,
        peer: [u8; 32],
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualMonitorHandle, HostError> {
        let spec = spec.clamped();
        let mut guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = guard.get_mut(&peer) {
            self.inner
                .backend
                .update_mode(&entry.handle, spec)
                .map_err(|err| {
                    self.inner.set_error(format!("mode update failed: {err}"));
                    HostError::Core(err)
                })?;
            entry.handle.spec = spec;
            entry.failed_pings = 0;
            return Ok(entry.handle.clone());
        }
        let handle = self.inner.backend.attach_display(spec).map_err(|err| {
            self.inner.set_error(format!("attach failed: {err}"));
            HostError::Core(err)
        })?;
        guard.insert(
            peer,
            Entry {
                handle: handle.clone(),
                failed_pings: 0,
            },
        );
        Ok(handle)
    }

    /// Detach the virtual display owned by `peer`, if any.
    pub fn detach(&self, peer: &[u8; 32]) -> bool {
        let entry = {
            let mut guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.remove(peer)
        };
        if let Some(entry) = entry {
            if let Err(err) = self.inner.backend.detach_display(&entry.handle) {
                self.inner.set_error(format!("detach failed: {err}"));
            }
            true
        } else {
            false
        }
    }

    /// Detach every active virtual display (emergency button / host stop).
    pub fn detach_all(&self) -> usize {
        self.inner.detach_all()
    }

    /// Remove stale monitors recorded in the backend journal even if no
    /// manager is currently hosting.
    pub fn sweep_stale(&self) -> Result<usize, HostError> {
        self.inner
            .inner_sweep()
            .map_err(HostError::Core)
    }

    #[must_use]
    pub fn active_displays(&self) -> Vec<ActiveVirtualDisplay> {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .map(|(peer, entry)| ActiveVirtualDisplay {
                peer: *peer,
                handle: entry.handle.clone(),
            })
            .collect()
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    #[must_use]
    pub fn last_error(&self) -> Option<String> {
        self.inner
            .last_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Deterministic heartbeat step used by tests (and the watchdog thread).
    pub fn heartbeat_tick(&self, now: Instant) -> usize {
        self.inner.heartbeat_tick(now)
    }

    /// Stop the heartbeat thread first, then detach every entry.
    pub fn shutdown(&self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        self.inner.detach_all();
    }
}

impl ManagerInner {
    fn inner_sweep(&self) -> Result<usize, rustmote_core::CoreError> {
        self.backend.sweep_stale()
    }
}

impl Drop for VirtualDisplayManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl std::fmt::Debug for VirtualDisplayManager {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("VirtualDisplayManager")
            .field("active", &self.active_count())
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    use rustmote_core::{
        CoreError, DisplayPositionHint, PeerPermissions, VirtualDisplayGovernor,
    };

    #[derive(Default)]
    struct FakeState {
        attach: usize,
        update: usize,
        ping: usize,
        detach: usize,
        sweep: usize,
        fail_ping: bool,
        fail_update: bool,
    }

    #[derive(Default)]
    struct FakeBackend {
        state: Mutex<FakeState>,
        installed: bool,
    }

    impl VirtualDisplayBackend for FakeBackend {
        fn is_installed(&self) -> DriverStatus {
            if self.installed {
                DriverStatus::Ready {
                    version: "0.2.1-test".into(),
                    watchdog_timeout_secs: 3,
                }
            } else {
                DriverStatus::NotInstalled
            }
        }

        fn attach_display(
            &self,
            spec: VirtualDisplaySpec,
        ) -> Result<VirtualMonitorHandle, CoreError> {
            self.state.lock().unwrap().attach += 1;
            Ok(VirtualMonitorHandle {
                monitor_guid: [spec.display_key as u8; 16],
                adapter_luid: 0x1234,
                target_id: 1,
                spec,
            })
        }

        fn update_mode(
            &self,
            handle: &VirtualMonitorHandle,
            spec: VirtualDisplaySpec,
        ) -> Result<(), CoreError> {
            let mut state = self.state.lock().unwrap();
            if state.fail_update {
                return Err(CoreError::Backend("update failed".into()));
            }
            state.update += 1;
            let _ = (handle, spec);
            Ok(())
        }

        fn ping(&self, _handle: &VirtualMonitorHandle) -> Result<(), CoreError> {
            let mut state = self.state.lock().unwrap();
            state.ping += 1;
            if state.fail_ping {
                Err(CoreError::Backend("driver unresponsive".into()))
            } else {
                Ok(())
            }
        }

        fn detach_display(&self, _handle: &VirtualMonitorHandle) -> Result<(), CoreError> {
            self.state.lock().unwrap().detach += 1;
            Ok(())
        }

        fn sweep_stale(&self) -> Result<usize, CoreError> {
            self.state.lock().unwrap().sweep += 1;
            Ok(1)
        }
    }

    fn spec(key: u64) -> VirtualDisplaySpec {
        let mut spec = VirtualDisplaySpec::new(2400, 1080, 60_000, 2.0);
        spec.display_key = key;
        spec
    }

    #[test]
    fn watchdog_clock_flags_due_and_stale_windows() {
        let t0 = Instant::now();
        let mut clock = WatchdogClock::new(t0);
        assert!(!clock.is_due(t0 + Duration::from_millis(999)));
        assert!(clock.is_due(t0 + Duration::from_millis(1000)));
        assert!(!clock.is_stale(t0 + Duration::from_millis(2999)));
        assert!(clock.is_stale(t0 + Duration::from_millis(3000)));
        clock.record(t0 + Duration::from_millis(500));
        assert!(!clock.is_stale(t0 + Duration::from_millis(3000)));
        assert!(should_drop_entry(3));
        assert!(!should_drop_entry(2));
    }

    #[test]
    fn manager_attaches_updates_detaches_and_drops_without_leaks() {
        let backend = Arc::new(FakeBackend {
            installed: true,
            ..Default::default()
        });
        let manager = VirtualDisplayManager::new(backend.clone());
        assert_eq!(backend.state.lock().unwrap().sweep, 1, "startup orphan sweep ran");
        let peer = [7u8; 32];
        let first = manager.attach_or_update(peer, spec(42)).unwrap();
        assert_eq!(first.spec.width, 2400);
        assert_eq!(manager.active_count(), 1);

        // Odd 19.5:9 portrait request is clamped before it reaches the backend.
        let mut portrait = VirtualDisplaySpec::new(1081, 2401, 90_000, 1.5);
        portrait.orientation = rustmote_core::DisplayOrientation::Portrait;
        manager.attach_or_update(peer, portrait).unwrap();
        assert_eq!(backend.state.lock().unwrap().update, 1);
        assert_eq!(manager.active_displays()[0].handle.spec.height, 2160);
        assert_eq!(backend.state.lock().unwrap().attach, 1);

        assert!(manager.detach(&peer));
        assert!(!manager.detach(&peer));
        assert_eq!(backend.state.lock().unwrap().detach, 1);
        assert_eq!(manager.active_count(), 0);

        manager.attach_or_update([8u8; 32], spec(43)).unwrap();
        drop(manager);
        assert_eq!(
            backend.state.lock().unwrap().detach,
            2,
            "RAII Drop detaches remaining displays"
        );
    }

    #[test]
    fn heartbeat_detaches_monitor_after_three_failed_pings_and_keeps_healthy_ones() {
        let backend = Arc::new(FakeBackend {
            installed: true,
            ..Default::default()
        });
        let manager = VirtualDisplayManager::new(backend.clone());
        let healthy = [1u8; 32];
        let failing = [2u8; 32];
        manager.attach_or_update(healthy, spec(1)).unwrap();
        manager.attach_or_update(failing, spec(2)).unwrap();
        let now = Instant::now();
        // Healthy ping succeeds; failure injection applies to all entries, so
        // first verify 2 failures do not drop anything.
        backend.state.lock().unwrap().fail_ping = true;
        assert_eq!(manager.heartbeat_tick(now), 0);
        assert_eq!(manager.heartbeat_tick(now), 0);
        assert_eq!(manager.active_count(), 2);
        // Recovery resets the failure counter.
        backend.state.lock().unwrap().fail_ping = false;
        assert_eq!(manager.heartbeat_tick(now), 0);
        backend.state.lock().unwrap().fail_ping = true;
        assert_eq!(manager.heartbeat_tick(now), 0);
        assert_eq!(manager.heartbeat_tick(now), 0);
        // Third consecutive failure drops both stale entries and asks the
        // backend to detach them.
        assert_eq!(manager.heartbeat_tick(now), 2);
        assert_eq!(manager.active_count(), 0);
        assert!(backend.state.lock().unwrap().detach >= 2);
        assert!(manager.last_error().is_some());
    }

    #[test]
    fn permission_rate_limit_and_host_cap_govern_extended_display_requests() {
        let backend = Arc::new(FakeBackend {
            installed: true,
            ..Default::default()
        });
        let manager = VirtualDisplayManager::new(backend.clone());
        let mut governor = VirtualDisplayGovernor::new();
        let t0 = Instant::now();
        let peer_a = [10u8; 32];
        let peer_b = [11u8; 32];
        let peer_c = [12u8; 32];
        let with_ext = PeerPermissions::VIEW_SCREEN | PeerPermissions::EXTENDED_DISPLAY;

        // VIEW_SCREEN-only peer cannot attach anything.
        assert!(governor.authorize_request(peer_a, PeerPermissions::VIEW_SCREEN, t0).is_err());
        assert_eq!(manager.active_count(), 0);

        governor.authorize_request(peer_a, with_ext, t0).unwrap();
        manager.attach_or_update(peer_a, spec(1)).unwrap();
        assert_eq!(backend.state.lock().unwrap().attach, 1);

        // Mode flapping within 500 ms is rejected before touching the driver.
        assert!(governor
            .authorize_request(peer_a, with_ext, t0 + Duration::from_millis(200))
            .is_err());
        assert_eq!(backend.state.lock().unwrap().update, 0);

        governor
            .authorize_request(peer_a, with_ext, t0 + Duration::from_millis(500))
            .unwrap();
        let mut rotated = spec(1);
        rotated.orientation = rustmote_core::DisplayOrientation::Portrait;
        rotated.width = 1080;
        rotated.height = 2400;
        rotated.position_hint = Some(DisplayPositionHint { x: -1, y: 0 });
        manager.attach_or_update(peer_a, rotated).unwrap();
        assert_eq!(backend.state.lock().unwrap().update, 1);

        // Host-wide cap (2) blocks the third peer.
        assert!(governor
            .authorize_request(peer_b, with_ext, t0 + Duration::from_millis(600))
            .is_ok());
        manager.attach_or_update(peer_b, spec(2)).unwrap();
        assert!(governor
            .authorize_request(peer_c, with_ext, t0 + Duration::from_millis(700))
            .is_err());
        assert_eq!(manager.active_count(), 2);

        manager.detach(&peer_b);
        governor.release_peer(&peer_b);
        assert_eq!(manager.active_count(), 1);
        assert!(governor
            .authorize_request(peer_c, with_ext, t0 + Duration::from_millis(800))
            .is_ok());
    }
}
