//! Optional virtual display subsystem: backend contract (from `rustmote-core`),
//! SudoVDA IOCTL client, lifecycle manager with 3 s driver watchdog heartbeat +
//! RAII teardown, layout persistence and guided install helper.

pub mod installer;
pub mod layout;
pub mod sudovda;

use std::collections::HashMap;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::sync::{Arc, Mutex, Weak};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use rustmote_core::{
    CoreError, DriverStatus, ModeUpdateResult, VirtualDisplayBackend, VirtualDisplaySpec,
    VirtualMonitorHandle,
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

    /// Wall-clock time until the next keepalive should be sent.
    #[must_use]
    pub fn time_until_due(&self, now: Instant) -> Duration {
        self.last_keepalive
            .checked_add(HEARTBEAT_INTERVAL)
            .map_or(Duration::ZERO, |due| due.saturating_duration_since(now))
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
    /// Connection that currently owns this display (stable connection id).
    owner_connection: u64,
}

type ReleaseHook = Arc<dyn Fn(&[u8; 32]) + Send + Sync>;

struct ManagerInner {
    backend: Arc<dyn VirtualDisplayBackend>,
    entries: Mutex<HashMap<[u8; 32], Entry>>,
    last_error: Mutex<Option<String>>,
    release_hook: Mutex<Option<ReleaseHook>>,
}

impl ManagerInner {
    fn set_error(&self, message: impl Into<String>) {
        *self.last_error.lock().unwrap_or_else(|e| e.into_inner()) = Some(message.into());
    }

    fn notify_released(&self, peer: &[u8; 32]) {
        let hook = self
            .release_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        if let Some(hook) = hook {
            hook(peer);
        }
    }

    fn heartbeat_tick(&self, _now: Instant) -> usize {
        // SudoVDA's watchdog is driver-global: ping once per tick outside the
        // entries lock so UI snapshot access is never blocked by DeviceIoControl.
        let first_handle = {
            let guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.values().next().map(|entry| entry.handle.clone())
        };
        let Some(handle) = first_handle else {
            return 0;
        };
        let ping_result = self.backend.ping(&handle);
        let stale: Vec<([u8; 32], Entry)> = {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            match ping_result {
                Ok(()) => {
                    for entry in guard.values_mut() {
                        entry.failed_pings = 0;
                    }
                    return 0;
                }
                Err(err) => {
                    self.set_error(format!("watchdog ping failed: {err}"));
                    let mut drop_peers = Vec::new();
                    for (peer, entry) in guard.iter_mut() {
                        entry.failed_pings = entry.failed_pings.saturating_add(1);
                        if should_drop_entry(entry.failed_pings) {
                            drop_peers.push(*peer);
                        }
                    }
                    drop_peers
                        .into_iter()
                        .filter_map(|peer| guard.remove(&peer).map(|entry| (peer, entry)))
                        .collect()
                }
            }
        };
        let dropped = stale.len();
        for (peer, entry) in stale {
            if let Err(err) = self.backend.detach_display(&entry.handle) {
                self.set_error(format!("stale display detach failed: {err}"));
            }
            self.notify_released(&peer);
        }
        dropped
    }

    fn detach_all(&self) -> usize {
        let entries: Vec<([u8; 32], Entry)> = {
            let mut guard = self.entries.lock().unwrap_or_else(|e| e.into_inner());
            guard.drain().collect()
        };
        let mut detached = 0usize;
        for (peer, entry) in entries {
            if let Err(err) = self.backend.detach_display(&entry.handle) {
                self.set_error(format!("teardown detach failed: {err}"));
            }
            self.notify_released(&peer);
            detached += 1;
        }
        detached
    }
}

/// Host-wide virtual display lifecycle manager (one backend, max 2 hosts wide
/// enforced by `VirtualDisplayGovernor` in the session layer).
pub struct VirtualDisplayManager {
    inner: Arc<ManagerInner>,
    stop_tx: Mutex<Option<Sender<()>>>,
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
            release_hook: Mutex::new(None),
        });
        if backend.is_installed().is_ready()
            && let Err(err) = backend.sweep_stale()
        {
            inner.set_error(format!("startup orphan sweep failed: {err}"));
        }
        let (stop_tx, stop_rx) = mpsc::channel::<()>();
        let weak: Weak<ManagerInner> = Arc::downgrade(&inner);
        let thread = thread::Builder::new()
            .name("rustmote-vdd-wd".into())
            .spawn(move || {
                let mut clock = WatchdogClock::new(Instant::now());
                loop {
                    let wait = clock.time_until_due(Instant::now());
                    match stop_rx.recv_timeout(wait) {
                        Ok(()) | Err(RecvTimeoutError::Disconnected) => break,
                        Err(RecvTimeoutError::Timeout) => {}
                    }
                    let now = Instant::now();
                    if !clock.is_due(now) {
                        continue;
                    }
                    let Some(inner) = weak.upgrade() else {
                        break;
                    };
                    inner.heartbeat_tick(now);
                    clock.record(Instant::now());
                }
            })
            .ok();
        if thread.is_none() {
            inner.set_error("failed to start virtual display watchdog thread");
        }
        Self {
            inner,
            stop_tx: Mutex::new(Some(stop_tx)),
            thread: Mutex::new(thread),
        }
    }

    #[must_use]
    pub fn driver_status(&self) -> DriverStatus {
        self.inner.backend.is_installed()
    }

    /// Register a callback invoked whenever a peer's display is removed for
    /// any reason (disconnect, update failure, watchdog drop, emergency detach).
    pub fn set_release_hook(&self, hook: impl Fn(&[u8; 32]) + Send + Sync + 'static) {
        *self
            .inner
            .release_hook
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = Some(Arc::new(hook));
    }

    /// Attach a new virtual display for `peer` or update the existing one.
    /// `owner_connection` identifies the accepted connection that owns it.
    pub fn attach_or_update(
        &self,
        peer: [u8; 32],
        owner_connection: u64,
        spec: VirtualDisplaySpec,
    ) -> Result<VirtualMonitorHandle, HostError> {
        let spec = spec.clamped();
        enum UpdateAction {
            Return(Result<VirtualMonitorHandle, HostError>),
            RemovedRelease(CoreError),
        }
        let action = {
            let mut guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            if let Some(entry) = guard.get_mut(&peer) {
                match self.inner.backend.update_mode(&entry.handle, spec) {
                    Ok(ModeUpdateResult::Applied(handle)) => {
                        entry.handle = handle.clone();
                        entry.failed_pings = 0;
                        entry.owner_connection = owner_connection;
                        UpdateAction::Return(Ok(handle))
                    }
                    Ok(ModeUpdateResult::RolledBack { handle, error }) => {
                        entry.handle = handle;
                        entry.failed_pings = 0;
                        entry.owner_connection = owner_connection;
                        self.inner.set_error(format!("mode update rolled back: {error}"));
                        UpdateAction::Return(Err(HostError::Core(CoreError::Backend(error))))
                    }
                    Err(err) => {
                        guard.remove(&peer);
                        self.inner.set_error(format!("mode update failed: {err}"));
                        UpdateAction::RemovedRelease(err)
                    }
                }
            } else {
                match self.inner.backend.attach_display(spec) {
                    Ok(handle) => {
                        guard.insert(
                            peer,
                            Entry {
                                handle: handle.clone(),
                                failed_pings: 0,
                                owner_connection,
                            },
                        );
                        UpdateAction::Return(Ok(handle))
                    }
                    Err(err) => {
                        self.inner.set_error(format!("attach failed: {err}"));
                        // Governor authorized this request before attach; release it.
                        UpdateAction::RemovedRelease(err)
                    }
                }
            }
        };
        match action {
            UpdateAction::Return(result) => result,
            UpdateAction::RemovedRelease(err) => {
                self.inner.notify_released(&peer);
                Err(HostError::Core(err))
            }
        }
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
            self.inner.notify_released(peer);
            true
        } else {
            false
        }
    }

    /// Detach `peer` only if `owner_connection` still owns the display; a
    /// reconnect that replaced the previous connection cannot be torn down by
    /// the older connection's teardown.
    pub fn detach_if_owner(&self, peer: &[u8; 32], owner_connection: u64) -> bool {
        let entry = {
            let mut guard = self.inner.entries.lock().unwrap_or_else(|e| e.into_inner());
            match guard.get(peer) {
                Some(entry) if entry.owner_connection == owner_connection => guard.remove(peer),
                _ => None,
            }
        };
        if let Some(entry) = entry {
            if let Err(err) = self.inner.backend.detach_display(&entry.handle) {
                self.inner.set_error(format!("detach failed: {err}"));
            }
            self.inner.notify_released(peer);
            true
        } else {
            false
        }
    }

    #[must_use]
    pub fn has_peer(&self, peer: &[u8; 32]) -> bool {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .contains_key(peer)
    }

    /// Detach every active virtual display (emergency button / host stop).
    pub fn detach_all(&self) -> usize {
        self.inner.detach_all()
    }

    /// Remove stale monitors recorded in the backend journal.
    pub fn sweep_stale(&self) -> Result<usize, HostError> {
        self.inner.backend.sweep_stale().map_err(HostError::Core)
    }

    #[must_use]
    pub fn active_count(&self) -> usize {
        self.inner
            .entries
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .len()
    }

    /// Deterministic heartbeat step used by tests (and the watchdog thread).
    pub fn heartbeat_tick(&self, now: Instant) -> usize {
        self.inner.heartbeat_tick(now)
    }

    /// Stop the heartbeat thread first, then detach every entry.
    pub fn shutdown(&self) {
        if let Some(tx) = self
            .stop_tx
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            let _ = tx.send(());
        }
        if let Some(handle) = self.thread.lock().unwrap_or_else(|e| e.into_inner()).take() {
            let _ = handle.join();
        }
        self.inner.detach_all();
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
        next_target: u32,
        fail_ping: bool,
        fail_attach: bool,
        fail_update: bool,
        fail_update_restored: bool,
        fail_update_gone: bool,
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
            let mut state = self.state.lock().unwrap();
            if state.fail_attach {
                return Err(CoreError::Backend("attach failed".into()));
            }
            state.attach += 1;
            state.next_target += 1;
            let target_id = state.next_target;
            Ok(VirtualMonitorHandle {
                monitor_guid: [spec.display_key as u8; 16],
                adapter_luid: 0x1234,
                target_id,
                spec,
            })
        }

        fn update_mode(
            &self,
            handle: &VirtualMonitorHandle,
            spec: VirtualDisplaySpec,
        ) -> Result<ModeUpdateResult, CoreError> {
            let mut state = self.state.lock().unwrap();
            state.update += 1;
            if state.fail_update_gone {
                return Err(CoreError::Backend("update failed".into()));
            }
            if state.fail_update_restored {
                let mut restored = handle.clone();
                restored.target_id += 10;
                return Ok(ModeUpdateResult::RolledBack {
                    handle: restored,
                    error: "update failed".into(),
                });
            }
            if state.fail_update {
                return Err(CoreError::Backend("update failed".into()));
            }
            let mut updated = handle.clone();
            updated.spec = spec;
            updated.target_id += 1;
            Ok(ModeUpdateResult::Applied(updated))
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

    fn active_handle(
        manager: &VirtualDisplayManager,
        peer: &[u8; 32],
    ) -> Option<VirtualMonitorHandle> {
        manager
            .inner
            .entries
            .lock()
            .unwrap()
            .get(peer)
            .map(|entry| entry.handle.clone())
    }

    #[test]
    fn heartbeat_scheduler_tracks_wall_clock_instant_instead_of_sleep_slices() {
        let t0 = Instant::now();
        let mut clock = WatchdogClock::new(t0);
        assert_eq!(
            clock.time_until_due(t0 + Duration::from_millis(500)),
            Duration::from_millis(500)
        );
        // Drifted wake-up (e.g. Windows 15.6 ms tick after many 20 ms sleeps)
        // is already due instead of accumulating requested slice durations.
        assert_eq!(clock.time_until_due(t0 + Duration::from_millis(1500)), Duration::ZERO);
        clock.record(t0 + Duration::from_millis(1500));
        assert_eq!(
            clock.time_until_due(t0 + Duration::from_millis(1600)),
            Duration::from_millis(900)
        );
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
        let first = manager.attach_or_update(peer, 1, spec(42)).unwrap();
        assert_eq!(first.spec.width, 2400);
        assert_eq!(first.target_id, 1);
        assert_eq!(manager.active_count(), 1);

        // Odd 19.5:9 portrait request is clamped before it reaches the backend.
        let mut portrait = VirtualDisplaySpec::new(1081, 2401, 90_000, 1.5);
        portrait.orientation = rustmote_core::DisplayOrientation::Portrait;
        let updated = manager.attach_or_update(peer, 1, portrait).unwrap();
        assert_eq!(backend.state.lock().unwrap().update, 1);
        assert_eq!(updated.spec.width, 1080);
        assert_eq!(updated.spec.height, 2400);
        assert_eq!(updated.target_id, 2, "re-attach target_id propagated back");
        assert_eq!(active_handle(&manager, &peer).unwrap().target_id, 2);
        assert_eq!(backend.state.lock().unwrap().attach, 1);

        assert!(manager.detach(&peer));
        assert!(!manager.detach(&peer));
        assert_eq!(backend.state.lock().unwrap().detach, 1);
        assert_eq!(manager.active_count(), 0);

        manager.attach_or_update([8u8; 32], 1, spec(43)).unwrap();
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
        manager.attach_or_update(healthy, 1, spec(1)).unwrap();
        manager.attach_or_update(failing, 2, spec(2)).unwrap();
        let now = Instant::now();
        // Healthy ping succeeds; failure injection applies globally, so
        // first verify 2 failures do not drop anything.
        backend.state.lock().unwrap().fail_ping = true;
        assert_eq!(manager.heartbeat_tick(now), 0);
        assert_eq!(manager.heartbeat_tick(now), 0);
        assert_eq!(manager.active_count(), 2);
        assert_eq!(
            backend.state.lock().unwrap().ping,
            2,
            "one driver-global ping per tick, not one per display"
        );
        // Recovery resets the failure counter.
        backend.state.lock().unwrap().fail_ping = false;
        assert_eq!(manager.heartbeat_tick(now), 0);
        backend.state.lock().unwrap().fail_ping = true;
        assert_eq!(manager.heartbeat_tick(now), 0);
        assert_eq!(manager.heartbeat_tick(now), 0);
        assert_eq!(
            backend.state.lock().unwrap().ping,
            5,
            "5 ticks total with entries attached"
        );
        // Third consecutive failure drops both stale entries and asks the
        // backend to detach them.
        assert_eq!(manager.heartbeat_tick(now), 2);
        assert_eq!(manager.active_count(), 0);
        assert!(backend.state.lock().unwrap().detach >= 2);
        assert!(manager.inner.last_error.lock().unwrap().is_some());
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
        manager.attach_or_update(peer_a, 1, spec(1)).unwrap();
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
        let rotated_handle = manager.attach_or_update(peer_a, 1, rotated).unwrap();
        assert_eq!(rotated_handle.spec.height, 2400);
        assert_eq!(backend.state.lock().unwrap().update, 1);

        // Host-wide cap (2) blocks the third peer.
        assert!(governor
            .authorize_request(peer_b, with_ext, t0 + Duration::from_millis(600))
            .is_ok());
        manager.attach_or_update(peer_b, 2, spec(2)).unwrap();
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

    #[test]
    fn governor_stays_in_sync_across_update_errors_watchdog_emergency_and_reconnect() {
        let backend = Arc::new(FakeBackend {
            installed: true,
            ..Default::default()
        });
        let manager = VirtualDisplayManager::new(backend.clone());
        let governor = Arc::new(Mutex::new(VirtualDisplayGovernor::new()));
        {
            let governor = governor.clone();
            manager.set_release_hook(move |peer| {
                governor
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .release_peer(peer);
            });
        }
        let t0 = Instant::now();
        let peer = [20u8; 32];
        let govern = |peer, ms| {
            governor
                .lock()
                .unwrap()
                .authorize_request(
                    peer,
                    PeerPermissions::VIEW_SCREEN | PeerPermissions::EXTENDED_DISPLAY,
                    t0 + Duration::from_millis(ms),
                )
                .unwrap();
        };

        // attach failure releases the slot the governor just authorized.
        backend.state.lock().unwrap().fail_attach = true;
        govern(peer, 0);
        assert!(manager.attach_or_update(peer, 1, spec(1)).is_err());
        assert_eq!(governor.lock().unwrap().active_host_wide(), 0);
        backend.state.lock().unwrap().fail_attach = false;

        govern(peer, 500);
        manager.attach_or_update(peer, 1, spec(1)).unwrap();
        assert_eq!(governor.lock().unwrap().active_host_wide(), 1);

        // Rolled back update keeps display attached and governor active.
        backend.state.lock().unwrap().fail_update_restored = true;
        govern(peer, 1000);
        assert!(manager.attach_or_update(peer, 1, spec(2)).is_err());
        assert!(manager.has_peer(&peer));
        assert_eq!(governor.lock().unwrap().active_host_wide(), 1);
        assert_eq!(active_handle(&manager, &peer).unwrap().target_id, 11);
        backend.state.lock().unwrap().fail_update_restored = false;

        // Unrecoverable update removes entry and releases governor.
        backend.state.lock().unwrap().fail_update_gone = true;
        govern(peer, 1500);
        assert!(manager.attach_or_update(peer, 1, spec(2)).is_err());
        assert!(!manager.has_peer(&peer));
        assert_eq!(governor.lock().unwrap().active_host_wide(), 0);
        backend.state.lock().unwrap().fail_update_gone = false;

        // Watchdog drop releases governor.
        govern(peer, 2000);
        manager.attach_or_update(peer, 1, spec(1)).unwrap();
        backend.state.lock().unwrap().fail_ping = true;
        let now = Instant::now();
        for _ in 0..3 {
            manager.heartbeat_tick(now);
        }
        assert_eq!(manager.active_count(), 0);
        assert_eq!(governor.lock().unwrap().active_host_wide(), 0);
        backend.state.lock().unwrap().fail_ping = false;

        // Emergency detach_all releases governor.
        govern(peer, 2500);
        manager.attach_or_update(peer, 1, spec(1)).unwrap();
        assert_eq!(governor.lock().unwrap().active_host_wide(), 1);
        assert_eq!(manager.detach_all(), 1);
        assert_eq!(governor.lock().unwrap().active_host_wide(), 0);

        // Reconnect: old connection teardown cannot detach the new owner.
        govern(peer, 3000);
        manager.attach_or_update(peer, 7, spec(1)).unwrap();
        govern(peer, 3500); // same peer update on new connection
        manager.attach_or_update(peer, 8, spec(2)).unwrap();
        assert!(!manager.detach_if_owner(&peer, 7));
        assert!(manager.has_peer(&peer));
        assert_eq!(governor.lock().unwrap().active_host_wide(), 1);
        assert!(manager.detach_if_owner(&peer, 8));
        assert_eq!(governor.lock().unwrap().active_host_wide(), 0);
    }
}
