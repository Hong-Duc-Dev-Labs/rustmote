//! Permission-gated Windows input injection.
//!
//! [`InputController`] applies `PeerPermissions::CONTROL_INPUT` and
//! `PeerPermissions::CLIPBOARD` gates to `rustmote_proto::ControlMsg`, routes
//! pointer/Unicode/scancode events through a pluggable [`InputSink`], and
//! releases every held key/button on mode switch, permission revocation and
//! disconnect.

pub mod coords;
pub mod pointer;
pub mod scancode;
pub mod unicode_ime;

use rustmote_core::{DisplayTopology, Modifiers as CoreModifiers, PeerPermissions};
use rustmote_proto::control::{MAX_BATCH_EVENTS, MAX_IME_DELETE};
use rustmote_proto::{
    ControlMsg, ImeEvent, InputEvent, MAX_IME_TEXT_BYTES, Modifiers as ProtoModifiers,
    PointerButton,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, INPUT_0, INPUT_KEYBOARD, KEYBD_EVENT_FLAGS, KEYBDINPUT, SendInput, VIRTUAL_KEY,
};
use windows::Win32::UI::Input::Pointer::POINTER_TOUCH_INFO;

use crate::clipboard::ClipboardSync;
use crate::error::HostError;

/// `dwExtraInfo` tag stamped on every injected keyboard/mouse record
/// (ASCII `RUSTMOTE`, truncated on 32-bit targets).
pub const RUSTMOTE_INJECT_TAG: usize = 0x5255_5354_4D4F_5445u64 as usize;

/// Maximum `INPUT` records a single `InputBatch` may generate. Keeps a
/// malicious `DeleteBackward`/`Commit` burst below the Windows input queue
/// limit (`USERPostMessageLimit` defaults to 10,000).
pub const MAX_BATCH_INPUT_RECORDS: usize = 4096;

/// Input interpretation mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum InputMode {
    /// Local IME commits UTF-8 text via `KEYEVENTF_UNICODE`; raw printable keys
    /// without Ctrl/Alt/Win are ignored so EVKey/UniKey never see mixed input.
    #[default]
    UnicodeIme,
    /// Canonical USB HID usages map to `KEYEVENTF_SCANCODE` for gaming,
    /// shortcuts and remote-IME workflows.
    RawScancode,
}

/// Abstraction over OS input injection so unit tests can inspect records
/// without touching the live desktop input queue.
pub trait InputSink: Send {
    fn send(&mut self, inputs: &[INPUT]) -> Result<(), HostError>;

    /// Submit a complete synthetic touch frame. Defaults to the live Win32
    /// touch injector; tests override it to capture frames.
    fn send_touch(&mut self, contacts: &[POINTER_TOUCH_INFO]) -> Result<(), HostError> {
        pointer::inject_touch_frame(contacts)
    }
}

/// Production sink that calls Win32 `SendInput` synchronously.
#[derive(Debug, Default, Clone, Copy)]
pub struct WindowsInputSink;

impl InputSink for WindowsInputSink {
    fn send(&mut self, inputs: &[INPUT]) -> Result<(), HostError> {
        if inputs.is_empty() {
            return Ok(());
        }
        let expected = u32::try_from(inputs.len())
            .map_err(|_| HostError::Input("too many INPUT records in one batch".into()))?;
        let sent = unsafe { SendInput(inputs, size_of::<INPUT>() as i32) };
        if sent != expected {
            return Err(HostError::Input(format!(
                "SendInput injected {sent}/{expected} records (blocked by UIPI or another input thread)"
            )));
        }
        Ok(())
    }
}

pub(crate) fn keyboard_input(vk: VIRTUAL_KEY, scan: u16, flags: KEYBD_EVENT_FLAGS) -> INPUT {
    INPUT {
        r#type: INPUT_KEYBOARD,
        Anonymous: INPUT_0 {
            ki: KEYBDINPUT {
                wVk: vk,
                wScan: scan,
                dwFlags: flags,
                time: 0,
                dwExtraInfo: RUSTMOTE_INJECT_TAG,
            },
        },
    }
}

fn permission_name(permission: PeerPermissions) -> &'static str {
    if permission == PeerPermissions::CONTROL_INPUT {
        "CONTROL_INPUT"
    } else if permission == PeerPermissions::CLIPBOARD {
        "CLIPBOARD"
    } else {
        "peer permission"
    }
}

/// Per-peer input and clipboard handler.
pub struct InputController {
    sink: Box<dyn InputSink>,
    mode: InputMode,
    topology: DisplayTopology,
    guard: scancode::PressedKeyGuard,
    wheel: pointer::WheelAccumulator,
    touch: pointer::TouchState,
    pressed_buttons: Vec<PointerButton>,
    clipboard: ClipboardSync,
    permissions: PeerPermissions,
}

impl InputController {
    /// Production controller using Win32 `SendInput`.
    pub fn new(topology: DisplayTopology) -> Self {
        Self::with_sink(topology, Box::new(WindowsInputSink))
    }

    /// Controller with an injected sink (used by deterministic tests and Phase 6/7 harnesses).
    pub fn with_sink(topology: DisplayTopology, sink: Box<dyn InputSink>) -> Self {
        Self {
            sink,
            mode: InputMode::UnicodeIme,
            topology,
            guard: scancode::PressedKeyGuard::new(),
            wheel: pointer::WheelAccumulator::new(),
            touch: pointer::TouchState::new(),
            pressed_buttons: Vec::new(),
            clipboard: ClipboardSync::new(),
            permissions: PeerPermissions::NONE,
        }
    }

    #[must_use]
    pub fn mode(&self) -> InputMode {
        self.mode
    }

    #[must_use]
    pub fn permissions(&self) -> PeerPermissions {
        self.permissions
    }

    #[must_use]
    pub fn topology(&self) -> &DisplayTopology {
        &self.topology
    }

    pub fn set_topology(&mut self, topology: DisplayTopology) {
        self.topology = topology;
    }

    /// Toggle Unicode IME / Raw Scancode mode, releasing held keys first.
    pub fn set_mode(&mut self, mode: InputMode) -> Result<(), HostError> {
        if self.mode != mode {
            self.release_all()?;
            self.mode = mode;
        }
        Ok(())
    }

    /// Update the live ACL permission bits. Revoking `CONTROL_INPUT` releases
    /// every held key/mouse button; revoking `CLIPBOARD` stops the listener and
    /// clears echo state so a later grant never flushes stale local copies.
    pub fn set_permissions(&mut self, permissions: PeerPermissions) -> Result<(), HostError> {
        let had_clipboard = self.permissions.contains(PeerPermissions::CLIPBOARD);
        self.permissions = permissions;
        if !permissions.contains(PeerPermissions::CONTROL_INPUT) {
            self.release_all()?;
        }
        if !permissions.contains(PeerPermissions::CLIPBOARD) {
            if had_clipboard {
                self.clipboard.stop_watcher();
            }
            self.clipboard.reset_echo();
        }
        Ok(())
    }

    /// Handle one reliable control message. Only `InputBatch` and
    /// `ClipboardText` are acted on; other messages are ignored here.
    pub fn handle_control(&mut self, msg: &ControlMsg) -> Result<(), HostError> {
        match msg {
            ControlMsg::InputBatch { events, .. } => self.inject_events(events),
            ControlMsg::ClipboardText { utf8, .. } => {
                self.require(PeerPermissions::CLIPBOARD)?;
                self.clipboard.receive_remote(utf8)
            }
            _ => Ok(()),
        }
    }

    /// Inject a batch of wire input events gated by `CONTROL_INPUT`.
    pub fn inject_events(&mut self, events: &[InputEvent]) -> Result<(), HostError> {
        self.require(PeerPermissions::CONTROL_INPUT)?;
        self.check_batch_budget(events)?;
        for event in events {
            self.inject_event(event)?;
        }
        Ok(())
    }

    /// Reject oversized or record-amplifying batches before injecting anything.
    fn check_batch_budget(&self, events: &[InputEvent]) -> Result<(), HostError> {
        if events.len() > MAX_BATCH_EVENTS {
            return Err(HostError::Input(format!(
                "input batch has {} events; limit is {MAX_BATCH_EVENTS}",
                events.len()
            )));
        }
        let raw_key_events = events
            .iter()
            .filter(|event| matches!(event, InputEvent::RawKey { .. }))
            .count();
        let max_pressed = self
            .guard
            .pressed_count()
            .saturating_add(raw_key_events.saturating_mul(5));
        let mut total = 0usize;
        for event in events {
            let cost = match event {
                InputEvent::PointerMoveNormalized { .. } | InputEvent::PointerButton { .. } => 1,
                InputEvent::Scroll { .. } => 2,
                InputEvent::Touch { .. } => 0,
                InputEvent::RawKey { scancode, .. } => {
                    let is_modifier = u16::try_from(*scancode)
                        .ok()
                        .is_some_and(scancode::is_modifier_usage);
                    if is_modifier { 1 } else { 5 }
                }
                InputEvent::Ime(ImeEvent::Preedit { .. }) => 0,
                InputEvent::Ime(ImeEvent::Commit { text }) => {
                    let units = text.encode_utf16().count();
                    max_pressed.saturating_add(units.saturating_mul(2))
                }
                InputEvent::Ime(ImeEvent::DeleteBackward { count }) => max_pressed.saturating_add(
                    usize::try_from(*count)
                        .unwrap_or(usize::MAX)
                        .saturating_mul(2),
                ),
                InputEvent::Ime(ImeEvent::EditorAction(_)) => max_pressed.saturating_add(2),
            };
            total = total.saturating_add(cost);
            if total > MAX_BATCH_INPUT_RECORDS {
                return Err(HostError::Input(format!(
                    "input batch requires more than {MAX_BATCH_INPUT_RECORDS} INPUT records"
                )));
            }
        }
        Ok(())
    }

    /// Inject a relative pointer delta (trackpad / FPS-drag mode), gated by
    /// `CONTROL_INPUT`.
    pub fn inject_relative_move(&mut self, dx: i32, dy: i32) -> Result<(), HostError> {
        self.require(PeerPermissions::CONTROL_INPUT)?;
        self.sink.send(&[pointer::relative_move_input(dx, dy)])
    }

    /// Release all held keys, auto-held modifiers, mouse buttons, active touch
    /// contacts and scroll residue. Safe to call when nothing is held.
    /// State is restored if injection fails so a retry can release everything.
    pub fn release_all(&mut self) -> Result<(), HostError> {
        let saved_guard = self.guard.clone();
        let saved_buttons = self.pressed_buttons.clone();
        let saved_touch = self.touch.clone();
        let saved_wheel = self.wheel.clone();

        let mut inputs = Vec::new();
        self.guard.release_all(&mut inputs);
        for button in std::mem::take(&mut self.pressed_buttons) {
            inputs.push(pointer::button_input(button, false));
        }
        let touch_frame = self.touch.cancel_all_frame();
        self.wheel.reset();

        if let Err(err) = self.send_nonempty(inputs) {
            self.guard = saved_guard;
            self.pressed_buttons = saved_buttons;
            self.touch = saved_touch;
            self.wheel = saved_wheel;
            return Err(err);
        }
        if !touch_frame.is_empty()
            && let Err(err) = self.sink.send_touch(&touch_frame)
        {
            // Keys/buttons are already released; restore contacts so a
            // retry can cancel the still-down touch contacts.
            self.touch = saved_touch;
            return Err(err);
        }
        Ok(())
    }

    /// Tear down peer state: revoke permissions, stop clipboard listening and
    /// synthesize key/button ups for everything still held.
    pub fn disconnect(&mut self) -> Result<(), HostError> {
        self.permissions = PeerPermissions::NONE;
        self.clipboard.stop_watcher();
        self.clipboard.reset_echo();
        self.release_all()
    }

    /// Start the hidden clipboard listener (requires `CLIPBOARD`).
    pub fn start_clipboard_watcher(&mut self) -> Result<(), HostError> {
        self.require(PeerPermissions::CLIPBOARD)?;
        self.clipboard.start_watcher()
    }

    /// Return the next local clipboard change for forwarding to the peer, or
    /// `None` when `CLIPBOARD` is not granted / no new non-echoed text exists.
    pub fn poll_clipboard(&mut self) -> Option<String> {
        if !self.permissions.contains(PeerPermissions::CLIPBOARD) {
            return None;
        }
        self.clipboard.poll_local()
    }

    fn require(&self, permission: PeerPermissions) -> Result<(), HostError> {
        if self.permissions.contains(permission) {
            Ok(())
        } else {
            Err(HostError::PermissionDenied(permission_name(permission)))
        }
    }

    fn send_nonempty(&mut self, inputs: Vec<INPUT>) -> Result<(), HostError> {
        if inputs.is_empty() {
            Ok(())
        } else {
            self.sink.send(&inputs)
        }
    }

    fn inject_event(&mut self, event: &InputEvent) -> Result<(), HostError> {
        match event {
            InputEvent::PointerMoveNormalized { monitor_id, u, v } => {
                let desktop = coords::VirtualDesktop::current()?;
                let target =
                    coords::map_normalized_point(&self.topology, *monitor_id, *u, *v, &desktop)?;
                let input = pointer::move_absolute_input(target.abs_x, target.abs_y);
                self.sink.send(&[input])
            }
            InputEvent::PointerButton { button, pressed } => {
                let position = self.pressed_buttons.iter().position(|held| held == button);
                if *pressed {
                    if position.is_some() {
                        return Ok(());
                    }
                    self.pressed_buttons.push(*button);
                } else {
                    let Some(position) = position else {
                        return Ok(());
                    };
                    self.pressed_buttons.remove(position);
                }
                let input = pointer::button_input(*button, *pressed);
                self.sink.send(&[input])
            }
            InputEvent::Scroll { dx, dy } => {
                let inputs = self.wheel.push(*dx, *dy);
                self.send_nonempty(inputs)
            }
            InputEvent::Touch {
                id,
                phase,
                monitor_id,
                u,
                v,
            } => {
                let monitor =
                    coords::resolve_monitor(&self.topology, *monitor_id).ok_or_else(|| {
                        HostError::Input(format!("monitor id {monitor_id} is not in topology"))
                    })?;
                let (pixel_x, pixel_y) =
                    monitor.bounds_px.denormalize(*u, *v).ok_or_else(|| {
                        HostError::Input(format!(
                            "monitor id {monitor_id} has degenerate bounds for touch"
                        ))
                    })?;
                let frame = self.touch.frame_for(*id, *phase, pixel_x, pixel_y)?;
                if !frame.is_empty() {
                    self.sink.send_touch(&frame)?;
                }
                Ok(())
            }
            InputEvent::RawKey {
                scancode,
                pressed,
                modifiers,
            } => {
                let Ok(usage) = u16::try_from(*scancode) else {
                    return Ok(());
                };
                let ProtoModifiers {
                    ctrl,
                    alt,
                    shift,
                    meta,
                } = *modifiers;
                let held = self.guard.is_pressed(usage);
                let shortcut = ctrl || alt || meta || self.guard.has_shortcut_modifier();
                if self.mode == InputMode::UnicodeIme
                    && !held
                    && scancode::is_printable_usage(usage)
                    && !shortcut
                {
                    return Ok(());
                }
                let core_modifiers = CoreModifiers {
                    ctrl,
                    alt,
                    shift,
                    meta,
                };
                let mut inputs = Vec::new();
                if *pressed {
                    self.guard.press(usage, core_modifiers, &mut inputs);
                } else {
                    self.guard.release(usage, &mut inputs);
                }
                self.send_nonempty(inputs)
            }
            InputEvent::Ime(ime) => self.inject_ime(ime),
        }
    }

    fn inject_ime(&mut self, ime: &ImeEvent) -> Result<(), HostError> {
        match ime {
            ImeEvent::Preedit { .. } => Ok(()),
            ImeEvent::Commit { text } => {
                if text.len() > MAX_IME_TEXT_BYTES {
                    return Err(HostError::Input(format!(
                        "IME commit is {} bytes; limit is {MAX_IME_TEXT_BYTES}",
                        text.len()
                    )));
                }
                let mut inputs = Vec::new();
                self.guard.release_all(&mut inputs);
                inputs.extend(unicode_ime::unicode_text_inputs(text));
                self.send_nonempty(inputs)
            }
            ImeEvent::DeleteBackward { count } => {
                if *count > MAX_IME_DELETE {
                    return Err(HostError::Input(format!(
                        "IME delete count {count} exceeds {MAX_IME_DELETE}"
                    )));
                }
                let mut inputs = Vec::new();
                self.guard.release_all(&mut inputs);
                inputs.extend(unicode_ime::delete_backward_inputs(*count));
                self.send_nonempty(inputs)
            }
            ImeEvent::EditorAction(action) => {
                let mut inputs = Vec::new();
                self.guard.release_all(&mut inputs);
                inputs.extend(unicode_ime::editor_action_inputs(*action));
                self.send_nonempty(inputs)
            }
        }
    }
}

impl Drop for InputController {
    fn drop(&mut self) {
        let _ = self.release_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmote_proto::{EditorAction, Modifiers as ProtoModifiers, TouchPhase};
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::{Arc, Mutex};
    use windows::Win32::UI::Input::KeyboardAndMouse::{
        KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, KEYEVENTF_UNICODE, VK_BACK,
    };
    use windows::Win32::UI::Input::Pointer::{
        POINTER_FLAG_CANCELED, POINTER_FLAG_DOWN, POINTER_FLAG_PRIMARY, POINTER_FLAG_UP,
        POINTER_FLAG_UPDATE, POINTER_FLAGS,
    };

    #[derive(Clone, Debug, PartialEq, Eq)]
    struct RecordedContact {
        id: u32,
        flags: POINTER_FLAGS,
        pixel_x: i32,
        pixel_y: i32,
        pressure: u32,
    }

    #[derive(Clone, Default)]
    struct RecordingSink {
        batches: Arc<Mutex<Vec<Vec<INPUT>>>>,
        touch_frames: Arc<Mutex<Vec<Vec<RecordedContact>>>>,
        fail_send: Arc<AtomicBool>,
    }

    impl InputSink for RecordingSink {
        fn send(&mut self, inputs: &[INPUT]) -> Result<(), HostError> {
            if self.fail_send.load(Ordering::Relaxed) {
                return Err(HostError::Input("injected UIPI failure".into()));
            }
            self.batches
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(inputs.to_vec());
            Ok(())
        }

        fn send_touch(&mut self, contacts: &[POINTER_TOUCH_INFO]) -> Result<(), HostError> {
            if self.fail_send.load(Ordering::Relaxed) {
                return Err(HostError::Input("injected touch failure".into()));
            }
            let frame: Vec<RecordedContact> = contacts
                .iter()
                .map(|contact| RecordedContact {
                    id: contact.pointerInfo.pointerId,
                    flags: contact.pointerInfo.pointerFlags,
                    pixel_x: contact.pointerInfo.ptPixelLocation.x,
                    pixel_y: contact.pointerInfo.ptPixelLocation.y,
                    pressure: contact.pressure,
                })
                .collect();
            self.touch_frames
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(frame);
            Ok(())
        }
    }

    fn topology() -> DisplayTopology {
        use rustmote_core::{MonitorId, MonitorInfo, RectPx};
        DisplayTopology {
            generation: 1,
            monitors: vec![MonitorInfo {
                id: MonitorId(0),
                name: "primary".into(),
                bounds_px: RectPx {
                    x: 0,
                    y: 0,
                    width: 1920,
                    height: 1080,
                },
                dpi_scale: 1.0,
                refresh_mhz: 60_000,
                is_primary: true,
                is_virtual: false,
            }],
        }
    }

    fn controller(permissions: PeerPermissions) -> (InputController, Arc<Mutex<Vec<Vec<INPUT>>>>) {
        let sink = RecordingSink::default();
        let batches = Arc::clone(&sink.batches);
        let mut controller = InputController::with_sink(topology(), Box::new(sink));
        controller.set_permissions(permissions).unwrap();
        (controller, batches)
    }

    fn controller_recorded(permissions: PeerPermissions) -> (InputController, RecordingSink) {
        let sink = RecordingSink::default();
        let mut controller = InputController::with_sink(topology(), Box::new(sink.clone()));
        controller.set_permissions(permissions).unwrap();
        (controller, sink)
    }

    fn all_touch_frames(
        frames: &Arc<Mutex<Vec<Vec<RecordedContact>>>>,
    ) -> Vec<Vec<RecordedContact>> {
        frames.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn key(input: &INPUT) -> KEYBDINPUT {
        assert_eq!(
            input.r#type,
            windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD
        );
        // SAFETY: keyboard records are constructed as INPUT_0 { ki }.
        unsafe { input.Anonymous.ki }
    }

    fn all_batches(batches: &Arc<Mutex<Vec<Vec<INPUT>>>>) -> Vec<Vec<INPUT>> {
        batches.lock().unwrap_or_else(|e| e.into_inner()).clone()
    }

    fn last_batch(batches: &Arc<Mutex<Vec<Vec<INPUT>>>>) -> Vec<INPUT> {
        batches
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .last()
            .cloned()
            .unwrap_or_default()
    }

    fn modifiers(ctrl: bool, alt: bool, shift: bool, meta: bool) -> ProtoModifiers {
        ProtoModifiers {
            ctrl,
            alt,
            shift,
            meta,
        }
    }

    #[test]
    fn control_messages_require_control_input_and_clipboard_permissions() {
        let (mut controller, batches) = controller(PeerPermissions::VIEW_SCREEN);
        let input = ControlMsg::InputBatch {
            seq: 1,
            events: vec![InputEvent::Ime(ImeEvent::Commit { text: "a".into() })],
        };
        assert!(matches!(
            controller.handle_control(&input),
            Err(HostError::PermissionDenied("CONTROL_INPUT"))
        ));
        let clipboard = ControlMsg::ClipboardText {
            seq: 2,
            utf8: "secret".into(),
        };
        assert!(matches!(
            controller.handle_control(&clipboard),
            Err(HostError::PermissionDenied("CLIPBOARD"))
        ));
        assert!(batches.lock().unwrap().is_empty());
        assert!(
            controller
                .handle_control(&ControlMsg::Heartbeat { ts_us: 1 })
                .is_ok()
        );
        assert!(controller.start_clipboard_watcher().is_err());
        assert!(controller.poll_clipboard().is_none());
    }

    #[test]
    fn ime_commit_releases_held_ctrl_and_batches_unicode_records() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::LEFT_CTRL,
                pressed: true,
                modifiers: modifiers(true, false, false, false),
            }])
            .unwrap();
        assert_eq!(batches.lock().unwrap().len(), 1);
        batches.lock().unwrap().clear();

        controller
            .inject_events(&[InputEvent::Ime(ImeEvent::Commit {
                text: "A🚀".into()
            })])
            .unwrap();
        let batch = last_batch(&batches);
        let expected_units: Vec<u16> = "A🚀".encode_utf16().collect();
        assert_eq!(expected_units, vec![0x0041, 0xD83D, 0xDE80]);
        assert_eq!(batch.len(), 1 + expected_units.len() * 2);
        // Held modifier is released in the same atomic batch as the commit.
        let ctrl_up = key(&batch[0]);
        assert_eq!(ctrl_up.wScan, 0x1D);
        assert_eq!(ctrl_up.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP);
        assert_eq!(ctrl_up.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        for (index, unit) in expected_units.iter().copied().enumerate() {
            let down = key(&batch[1 + index * 2]);
            let up = key(&batch[2 + index * 2]);
            assert_eq!(down.wVk, VIRTUAL_KEY(0));
            assert_eq!(up.wVk, VIRTUAL_KEY(0));
            assert_eq!(down.wScan, unit);
            assert_eq!(up.wScan, unit);
            assert!(down.dwFlags.contains(KEYEVENTF_UNICODE));
            assert_eq!(up.dwFlags, KEYEVENTF_UNICODE | KEYEVENTF_KEYUP);
            assert_eq!(down.dwExtraInfo, RUSTMOTE_INJECT_TAG);
            assert_eq!(up.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        }
    }

    #[test]
    fn raw_mode_filter_blocks_plain_printable_in_ime_mode_but_keeps_shortcuts() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);
        // Plain `C` in Unicode IME mode: ignored (text arrives via Commit).
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        assert!(batches.lock().unwrap().is_empty());

        // Ctrl+C shortcut is always available, auto-pressing/releasing Ctrl.
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: true,
                modifiers: modifiers(true, false, false, false),
            }])
            .unwrap();
        let down = last_batch(&batches);
        assert_eq!(down.len(), 2);
        assert_eq!(key(&down[0]).wScan, 0x1D);
        assert_eq!(key(&down[1]).wScan, 0x2E);
        assert_eq!(key(&down[1]).dwExtraInfo, RUSTMOTE_INJECT_TAG);

        batches.lock().unwrap().clear();
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: false,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        let up = last_batch(&batches);
        assert_eq!(up.len(), 2);
        assert_eq!(key(&up[0]).wScan, 0x2E);
        assert_eq!(key(&up[1]).wScan, 0x1D);
        assert!(key(&up[0]).dwFlags.contains(KEYEVENTF_KEYUP));
        assert!(key(&up[1]).dwFlags.contains(KEYEVENTF_KEYUP));

        // Raw Scancode mode injects plain printable keys with or without Ctrl.
        controller.set_mode(InputMode::RawScancode).unwrap();
        batches.lock().unwrap().clear();
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        let plain_down = last_batch(&batches);
        assert_eq!(plain_down.len(), 1);
        assert_eq!(key(&plain_down[0]).wScan, 0x2E);
        assert_eq!(key(&plain_down[0]).dwFlags, KEYEVENTF_SCANCODE);
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: false,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        let plain_up = last_batch(&batches);
        assert_eq!(
            key(&plain_up[0]).dwFlags,
            KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP
        );
    }

    #[test]
    fn mode_toggle_releases_held_keys_before_switching() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);
        controller.set_mode(InputMode::RawScancode).unwrap();
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::LEFT_SHIFT,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        batches.lock().unwrap().clear();
        controller.set_mode(InputMode::UnicodeIme).unwrap();
        let release = last_batch(&batches);
        assert_eq!(release.len(), 1);
        assert_eq!(key(&release[0]).wScan, 0x2A);
        assert!(key(&release[0]).dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(controller.mode(), InputMode::UnicodeIme);
    }

    #[test]
    fn disconnect_and_permission_revoke_release_stuck_keys_and_mouse_buttons() {
        let (mut controller, batches) =
            controller(PeerPermissions::VIEW_SCREEN | PeerPermissions::CONTROL_INPUT);
        controller
            .inject_events(&[
                InputEvent::RawKey {
                    scancode: scancode::hid::LEFT_CTRL,
                    pressed: true,
                    modifiers: modifiers(false, false, false, false),
                },
                InputEvent::RawKey {
                    scancode: scancode::hid::RIGHT_SHIFT,
                    pressed: true,
                    modifiers: modifiers(false, false, false, false),
                },
                InputEvent::PointerButton {
                    button: PointerButton::Left,
                    pressed: true,
                },
            ])
            .unwrap();
        batches.lock().unwrap().clear();

        controller
            .set_permissions(PeerPermissions::VIEW_SCREEN)
            .unwrap();
        let release = last_batch(&batches);
        assert_eq!(release.len(), 3);
        let shift_up = key(&release[0]);
        assert_eq!(shift_up.wScan, 0x36);
        assert!(shift_up.dwFlags.contains(KEYEVENTF_KEYUP));
        let ctrl_up = key(&release[1]);
        assert_eq!(ctrl_up.wScan, 0x1D);
        assert!(ctrl_up.dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(
            release[2].r#type,
            windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE
        );
        // SAFETY: the third record is the left mouse-button release.
        let left_up = unsafe { release[2].Anonymous.mi };
        assert_eq!(
            left_up.dwFlags,
            windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_LEFTUP
        );
        assert_eq!(left_up.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        assert!(matches!(
            controller.inject_events(&[]),
            Err(HostError::PermissionDenied("CONTROL_INPUT"))
        ));

        // Re-grant, hold a key, then disconnect.
        controller
            .set_permissions(PeerPermissions::VIEW_SCREEN | PeerPermissions::CONTROL_INPUT)
            .unwrap();
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::LEFT_CTRL,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        batches.lock().unwrap().clear();
        controller.disconnect().unwrap();
        let final_release = last_batch(&batches);
        assert_eq!(final_release.len(), 1);
        assert_eq!(key(&final_release[0]).wScan, 0x1D);
        assert!(key(&final_release[0]).dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(controller.permissions(), PeerPermissions::NONE);
        assert!(matches!(
            controller.inject_events(&[]),
            Err(HostError::PermissionDenied("CONTROL_INPUT"))
        ));
    }

    #[test]
    fn ime_delete_backward_editor_action_and_limits() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);
        controller
            .inject_events(&[InputEvent::Ime(ImeEvent::DeleteBackward { count: 2 })])
            .unwrap();
        let deleted = last_batch(&batches);
        assert_eq!(deleted.len(), 4);
        for input in &deleted {
            let ki = key(input);
            assert_eq!(ki.wVk, VK_BACK);
            assert_eq!(ki.wScan, 0x0E);
            assert_eq!(ki.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        }
        assert!(key(&deleted[0]).dwFlags.0 == 0);
        assert_eq!(key(&deleted[1]).dwFlags, KEYEVENTF_KEYUP);

        controller
            .inject_events(&[InputEvent::Ime(ImeEvent::EditorAction(EditorAction::Next))])
            .unwrap();
        let editor = last_batch(&batches);
        assert_eq!(editor.len(), 2);
        assert_eq!(key(&editor[0]).wScan, 0x0F);
        assert_eq!(key(&editor[0]).dwFlags, KEYEVENTF_SCANCODE);
        assert_eq!(
            key(&editor[1]).dwFlags,
            KEYEVENTF_SCANCODE | KEYEVENTF_KEYUP
        );

        batches.lock().unwrap().clear();
        controller
            .inject_events(&[
                InputEvent::Ime(ImeEvent::Preedit {
                    text: "Tiế".into(),
                    cursor: 3,
                }),
                InputEvent::Ime(ImeEvent::DeleteBackward { count: 0 }),
            ])
            .unwrap();
        assert!(batches.lock().unwrap().is_empty());

        assert!(matches!(
            controller.inject_events(&[InputEvent::Ime(ImeEvent::Commit {
                text: "x".repeat(MAX_IME_TEXT_BYTES + 1)
            })]),
            Err(HostError::Input(_))
        ));
        assert!(matches!(
            controller.inject_events(&[InputEvent::Ime(ImeEvent::DeleteBackward {
                count: MAX_IME_DELETE + 1
            })]),
            Err(HostError::Input(_))
        ));
    }

    #[test]
    fn scroll_and_mouse_buttons_use_accumulator_and_dedup_stuck_state() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);
        controller
            .inject_events(&[InputEvent::Scroll { dx: 0.0, dy: 0.5 }])
            .unwrap();
        assert!(batches.lock().unwrap().is_empty());
        controller
            .inject_events(&[InputEvent::Scroll { dx: 0.0, dy: 0.5 }])
            .unwrap();
        let wheel = last_batch(&batches);
        assert_eq!(wheel.len(), 1);
        // SAFETY: scroll emits mouse records.
        let mi = unsafe { wheel[0].Anonymous.mi };
        assert_eq!(mi.mouseData as i32, 120);
        assert_eq!(mi.dwExtraInfo, RUSTMOTE_INJECT_TAG);

        batches.lock().unwrap().clear();
        controller
            .inject_events(&[InputEvent::PointerButton {
                button: PointerButton::Right,
                pressed: true,
            }])
            .unwrap();
        controller
            .inject_events(&[InputEvent::PointerButton {
                button: PointerButton::Right,
                pressed: true,
            }])
            .unwrap();
        assert_eq!(batches.lock().unwrap().len(), 1);
        controller
            .inject_events(&[InputEvent::PointerButton {
                button: PointerButton::Right,
                pressed: false,
            }])
            .unwrap();
        let up = last_batch(&batches);
        // SAFETY: button emits mouse records.
        let up_mi = unsafe { up[0].Anonymous.mi };
        assert_eq!(
            up_mi.dwFlags,
            windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_RIGHTUP
        );

        batches.lock().unwrap().clear();
        controller.inject_relative_move(-5, 7).unwrap();
        let relative = last_batch(&batches);
        // SAFETY: relative movement emits a mouse record.
        let relative_mi = unsafe { relative[0].Anonymous.mi };
        assert_eq!((relative_mi.dx, relative_mi.dy), (-5, 7));
        assert_eq!(
            relative_mi.dwFlags,
            windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MOVE
        );
    }

    #[test]
    fn pointer_move_normalized_emits_virtual_desktop_move_through_sink() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);
        controller
            .inject_events(&[InputEvent::PointerMoveNormalized {
                monitor_id: 0,
                u: 0.5,
                v: 0.5,
            }])
            .unwrap();
        let batch = last_batch(&batches);
        assert_eq!(batch.len(), 1);
        assert_eq!(
            batch[0].r#type,
            windows::Win32::UI::Input::KeyboardAndMouse::INPUT_MOUSE
        );
        // SAFETY: normalized pointer movement emits a mouse record.
        let mi = unsafe { batch[0].Anonymous.mi };
        assert_eq!(
            mi.dwFlags,
            windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_MOVE
                | windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_ABSOLUTE
                | windows::Win32::UI::Input::KeyboardAndMouse::MOUSEEVENTF_VIRTUALDESK
        );
        assert!((0..=65_535).contains(&mi.dx));
        assert!((0..=65_535).contains(&mi.dy));
        assert_eq!(mi.dwExtraInfo, RUSTMOTE_INJECT_TAG);

        controller.set_topology(topology());
        assert!(matches!(
            controller.inject_events(&[InputEvent::PointerMoveNormalized {
                monitor_id: 99,
                u: 0.5,
                v: 0.5,
            }]),
            Err(HostError::Input(_))
        ));
    }

    #[test]
    fn drop_releases_held_keys_automatically() {
        let batches = Arc::new(Mutex::new(Vec::new()));
        {
            let sink = RecordingSink {
                batches: batches.clone(),
                ..RecordingSink::default()
            };
            let mut controller = InputController::with_sink(topology(), Box::new(sink));
            controller
                .set_permissions(PeerPermissions::CONTROL_INPUT)
                .unwrap();
            controller
                .inject_events(&[InputEvent::RawKey {
                    scancode: scancode::hid::LEFT_CTRL,
                    pressed: true,
                    modifiers: modifiers(false, false, false, false),
                }])
                .unwrap();
            batches.lock().unwrap().clear();
        }
        let release = last_batch(&batches);
        assert_eq!(release.len(), 1);
        assert_eq!(key(&release[0]).wScan, 0x1D);
        assert!(key(&release[0]).dwFlags.contains(KEYEVENTF_KEYUP));
    }

    #[test]
    fn touch_and_extended_scancodes_build_expected_records() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);
        controller.set_mode(InputMode::RawScancode).unwrap();
        controller
            .inject_events(&[
                InputEvent::RawKey {
                    scancode: scancode::hid::ARROW_LEFT,
                    pressed: true,
                    modifiers: modifiers(false, false, false, false),
                },
                InputEvent::RawKey {
                    scancode: scancode::hid::RIGHT_GUI,
                    pressed: true,
                    modifiers: modifiers(false, false, false, false),
                },
            ])
            .unwrap();
        let recorded = all_batches(&batches);
        let arrow = key(&recorded[0][0]);
        assert_eq!(arrow.wScan, 0x4B);
        assert_eq!(arrow.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY);
        let win = key(&recorded[1][0]);
        assert_eq!(win.wScan, 0x5C);
        assert_eq!(win.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY);
        let touch = pointer::build_touch_contact(0, TouchPhase::Down, 10, 20, 512);
        assert_eq!(touch.pointerInfo.pointerId, 0);
    }

    #[test]
    fn unicode_ime_explicit_modifiers_are_recognized_and_right_modifier_avoids_left_auto() {
        // Explicit LEFT_CTRL followed by C with no modifier bits must inject C.
        let (mut left_controller, left_batches) = controller(PeerPermissions::CONTROL_INPUT);
        left_controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::LEFT_CTRL,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        left_batches.lock().unwrap().clear();
        left_controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        let c_down = last_batch(&left_batches);
        assert_eq!(c_down.len(), 1);
        assert_eq!(key(&c_down[0]).wScan, 0x2E);
        assert_eq!(key(&c_down[0]).dwFlags, KEYEVENTF_SCANCODE);

        // Explicit RIGHT_CTRL + C with ctrl bit must not auto-press left Ctrl.
        let (mut right_controller, right_batches) = controller(PeerPermissions::CONTROL_INPUT);
        right_controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::RIGHT_CTRL,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        right_batches.lock().unwrap().clear();
        right_controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: true,
                modifiers: modifiers(true, false, false, false),
            }])
            .unwrap();
        let right_batch = last_batch(&right_batches);
        assert_eq!(right_batch.len(), 1);
        assert_eq!(key(&right_batch[0]).wScan, 0x2E);
        assert!(!key(&right_batch[0]).dwFlags.contains(KEYEVENTF_EXTENDEDKEY));

        right_batches.lock().unwrap().clear();
        right_controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::C,
                pressed: false,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        assert_eq!(last_batch(&right_batches).len(), 1);
        right_batches.lock().unwrap().clear();
        right_controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::RIGHT_CTRL,
                pressed: false,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        let ctrl_up = last_batch(&right_batches);
        assert_eq!(ctrl_up.len(), 1);
        let ctrl_up_key = key(&ctrl_up[0]);
        assert_eq!(ctrl_up_key.wScan, 0x1D);
        assert!(ctrl_up_key.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(ctrl_up_key.dwFlags.contains(KEYEVENTF_KEYUP));
    }

    #[test]
    fn input_batch_enforces_event_and_record_budgets_before_sending() {
        let (mut controller, batches) = controller(PeerPermissions::CONTROL_INPUT);

        let too_many_events = vec![
            InputEvent::Ime(ImeEvent::Preedit {
                text: String::new(),
                cursor: 0,
            });
            MAX_BATCH_EVENTS + 1
        ];
        assert!(matches!(
            controller.inject_events(&too_many_events),
            Err(HostError::Input(_))
        ));
        assert!(batches.lock().unwrap().is_empty());

        // A single protocol-valid delete of 4096 emits 8192 records: bounded.
        assert!(matches!(
            controller.inject_events(&[InputEvent::Ime(ImeEvent::DeleteBackward {
                count: MAX_IME_DELETE
            })]),
            Err(HostError::Input(_))
        ));
        assert!(batches.lock().unwrap().is_empty());

        // Aggregate across a batch: 1025 + 1025 backspaces = 4100 records.
        assert!(matches!(
            controller.inject_events(&[
                InputEvent::Ime(ImeEvent::DeleteBackward { count: 1025 }),
                InputEvent::Ime(ImeEvent::DeleteBackward { count: 1025 }),
            ]),
            Err(HostError::Input(_))
        ));
        assert!(batches.lock().unwrap().is_empty());

        // Exactly at the 4096-record budget is accepted.
        controller
            .inject_events(&[
                InputEvent::Ime(ImeEvent::DeleteBackward { count: 1024 }),
                InputEvent::Ime(ImeEvent::DeleteBackward { count: 1024 }),
            ])
            .unwrap();
        let accepted_records: usize = all_batches(&batches).iter().map(Vec::len).sum();
        assert_eq!(accepted_records, MAX_BATCH_INPUT_RECORDS);

        // Commit amplification shares the same budget: 2048 ASCII chars = 4096
        // records accepted, 2049 chars = 4098 records rejected before SendInput.
        batches.lock().unwrap().clear();
        controller
            .inject_events(&[InputEvent::Ime(ImeEvent::Commit {
                text: "a".repeat(2048),
            })])
            .unwrap();
        assert_eq!(all_batches(&batches)[0].len(), MAX_BATCH_INPUT_RECORDS);
        batches.lock().unwrap().clear();
        assert!(matches!(
            controller.inject_events(&[InputEvent::Ime(ImeEvent::Commit {
                text: "a".repeat(2049),
            })]),
            Err(HostError::Input(_))
        ));
        assert!(batches.lock().unwrap().is_empty());
    }

    #[test]
    fn touch_events_submit_complete_multi_contact_frames_and_revoke_cancels() {
        let (mut controller, sink) = controller_recorded(PeerPermissions::CONTROL_INPUT);
        let touch = |id: u32, phase: TouchPhase, u: f32, v: f32| InputEvent::Touch {
            id,
            phase,
            monitor_id: 0,
            u,
            v,
        };

        controller
            .inject_events(&[touch(0, TouchPhase::Down, 0.25, 0.25)])
            .unwrap();
        controller
            .inject_events(&[touch(0, TouchPhase::Move, 0.5, 0.5)])
            .unwrap();
        controller
            .inject_events(&[touch(1, TouchPhase::Down, 0.75, 0.75)])
            .unwrap();
        controller
            .inject_events(&[touch(1, TouchPhase::Up, 0.1, 0.1)])
            .unwrap();
        assert_eq!(controller.touch.active_count(), 1);

        controller
            .set_permissions(PeerPermissions::VIEW_SCREEN)
            .unwrap();
        assert_eq!(controller.touch.active_count(), 0);

        let frames = all_touch_frames(&sink.touch_frames);
        assert_eq!(frames.len(), 5);
        assert!(sink.batches.lock().unwrap().is_empty());

        // 0: first contact down.
        assert_eq!(frames[0].len(), 1);
        let c0 = &frames[0][0];
        assert_eq!(c0.id, 0);
        assert!(c0.flags.contains(POINTER_FLAG_DOWN));
        assert!(!c0.flags.contains(POINTER_FLAG_UPDATE));
        assert_eq!((c0.pixel_x, c0.pixel_y), (480, 270));

        // 1: first contact move.
        assert_eq!(frames[1].len(), 1);
        let c0 = &frames[1][0];
        assert!(c0.flags.contains(POINTER_FLAG_UPDATE));
        assert!(!c0.flags.contains(POINTER_FLAG_DOWN));
        assert_eq!((c0.pixel_x, c0.pixel_y), (960, 540));

        // 2: second contact down includes contact 0 as UPDATE in the same frame.
        assert_eq!(frames[2].len(), 2);
        let c0 = &frames[2][0];
        let c1 = &frames[2][1];
        assert_eq!(c0.id, 0);
        assert!(c0.flags.contains(POINTER_FLAG_UPDATE));
        assert_eq!((c0.pixel_x, c0.pixel_y), (960, 540));
        assert_eq!(c1.id, 1);
        assert!(c1.flags.contains(POINTER_FLAG_DOWN));
        assert!(!c1.flags.contains(POINTER_FLAG_UPDATE));
        assert_eq!((c1.pixel_x, c1.pixel_y), (1439, 809));

        // 3: Up reuses the last (1439,809) and still includes contact 0.
        assert_eq!(frames[3].len(), 2);
        let c0 = &frames[3][0];
        let c1 = &frames[3][1];
        assert!(c0.flags.contains(POINTER_FLAG_UPDATE));
        assert_eq!((c0.pixel_x, c0.pixel_y), (960, 540));
        assert_eq!(c1.id, 1);
        assert_eq!(c1.flags, POINTER_FLAG_UP);
        assert_eq!((c1.pixel_x, c1.pixel_y), (1439, 809));

        // 4: permission revocation cancels the remaining contact at its last position.
        assert_eq!(frames[4].len(), 1);
        let c0 = &frames[4][0];
        assert_eq!(c0.id, 0);
        assert_eq!(
            c0.flags,
            POINTER_FLAG_UP | POINTER_FLAG_CANCELED | POINTER_FLAG_PRIMARY
        );
        assert_eq!((c0.pixel_x, c0.pixel_y), (960, 540));
    }

    #[test]
    fn failed_release_preserves_guard_state_and_mode_for_retry() {
        let (mut controller, sink) = controller_recorded(PeerPermissions::CONTROL_INPUT);
        controller.set_mode(InputMode::RawScancode).unwrap();
        controller
            .inject_events(&[InputEvent::RawKey {
                scancode: scancode::hid::LEFT_CTRL,
                pressed: true,
                modifiers: modifiers(false, false, false, false),
            }])
            .unwrap();
        sink.batches.lock().unwrap().clear();

        sink.fail_send.store(true, Ordering::Relaxed);
        assert!(matches!(
            controller.set_mode(InputMode::UnicodeIme),
            Err(HostError::Input(_))
        ));
        assert_eq!(controller.mode(), InputMode::RawScancode);
        assert!(controller.guard.is_pressed(scancode::hid::LEFT_CTRL as u16));
        assert!(sink.batches.lock().unwrap().is_empty());

        sink.fail_send.store(false, Ordering::Relaxed);
        controller.set_mode(InputMode::UnicodeIme).unwrap();
        let release = last_batch(&sink.batches);
        assert_eq!(release.len(), 1);
        assert_eq!(key(&release[0]).wScan, 0x1D);
        assert!(key(&release[0]).dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(controller.mode(), InputMode::UnicodeIme);
        assert!(!controller.guard.is_pressed(scancode::hid::LEFT_CTRL as u16));
    }
}
