//! Gate B Spike: Parallel Windows EVKey (`VK_BACK` + `WM_CHAR`), IMM32 IME
//! (`WM_IME_SETCONTEXT`/`WM_IME_COMPOSITION`), and raw modifier shortcuts
//! (`Ctrl+C`, `Alt+F4`, `Win+D`, `Esc`, Arrows) via `SetWindowSubclass` on
//! `nsh_platform_windows::AppView::hwnd()`.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, AtomicU8, Ordering},
};

use rustmote_core::{
    ImeCompositionState, ImeEvent, InputEvent, Modifiers, MonitorId, PointerButton,
};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        HiDpi::GetDpiForWindow,
        Input::{
            Ime::{
                GCS_COMPSTR, GCS_RESULTSTR, IME_COMPOSITION_STRING, ISC_SHOWUICOMPOSITIONWINDOW,
                ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
            },
            KeyboardAndMouse::{
                GetKeyState, VK_BACK, VK_CONTROL, VK_DELETE, VK_DOWN, VK_END, VK_ESCAPE, VK_HOME,
                VK_INSERT, VK_LEFT, VK_LWIN, VK_MENU, VK_NEXT, VK_PRIOR, VK_RETURN, VK_RIGHT,
                VK_RWIN, VK_SCROLL, VK_SHIFT, VK_TAB, VK_UP,
            },
        },
        Shell::{
            DefSubclassProc, DragAcceptFiles, DragFinish, DragQueryFileW, HDROP,
            RemoveWindowSubclass, SetWindowSubclass,
        },
        WindowsAndMessaging::{
            GetClientRect, GetCursorPos, SendMessageW, WM_ACTIVATE, WM_CAPTURECHANGED, WM_CHAR,
            WM_DROPFILES, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_SETCONTEXT, WM_IME_STARTCOMPOSITION,
            WM_KEYDOWN, WM_KEYUP, WM_KILLFOCUS, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
            WM_MBUTTONUP, WM_MOUSEHWHEEL, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCDESTROY,
            WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

const SUBCLASS_ID: usize = 0x5255_5354; // "RUST"

#[derive(Debug, Default)]
pub struct BridgeState {
    pub active: AtomicBool,
    pub events: Mutex<Vec<InputEvent>>,
    pub ime_messages_seen: Mutex<Vec<u32>>,
    /// Raw Scancode mode: every key becomes a `RawKey` (USB HID usage after
    /// routing) and text/IME messages are suppressed.
    pub raw_scancode: AtomicBool,
    /// Mouse capture inside the remote viewport (sidebar/header stay local).
    pub pointer_capture: AtomicBool,
    /// Wire monitor id used for normalized pointer coordinates.
    pub active_monitor: AtomicU8,
    /// Source video dimensions used to map pointer coordinates into the
    /// letterboxed video rect; `(0, 0)` means no active video.
    pub video_size: Mutex<(u32, u32)>,
    /// Logical footer height under the viewport (HUD-aware pointer geometry).
    footer_logical_height: Mutex<f32>,
    /// Keyboard/IME capture only while the remote viewport (not sidebar inputs)
    /// holds focus.
    viewport_focused: AtomicBool,
    /// Scancodes whose key-down was forwarded to the remote host.
    pressed_keys: Mutex<HashSet<u32>>,
    /// Pointer buttons currently down remotely (`bit = 1 << button index`).
    pressed_buttons: AtomicU8,
    surrogate: Mutex<u16>,
    /// Optional test override for modifier keys when running automated Win32 message probes
    /// without mutating global desktop keyboard state.
    override_modifiers: Mutex<Option<Modifiers>>,
    /// Files dropped on the window, drained by the controller tick.
    dropped_files: Mutex<Vec<PathBuf>>,
}

impl BridgeState {
    #[must_use]
    pub fn new(active: bool) -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(active),
            events: Mutex::new(Vec::new()),
            ime_messages_seen: Mutex::new(Vec::new()),
            raw_scancode: AtomicBool::new(false),
            pointer_capture: AtomicBool::new(false),
            active_monitor: AtomicU8::new(0),
            video_size: Mutex::new((0, 0)),
            footer_logical_height: Mutex::new(
                crate::input_capture::FOOTER_BASE_LOGICAL_HEIGHT,
            ),
            viewport_focused: AtomicBool::new(false),
            pressed_keys: Mutex::new(HashSet::new()),
            pressed_buttons: AtomicU8::new(0),
            surrogate: Mutex::new(0),
            override_modifiers: Mutex::new(None),
            dropped_files: Mutex::new(Vec::new()),
        })
    }

    /// Files dragged onto the window since the last drain.
    pub fn take_dropped_files(&self) -> Vec<PathBuf> {
        std::mem::take(
            &mut *self
                .dropped_files
                .lock()
                .unwrap_or_else(|p| p.into_inner()),
        )
    }

    /// Update the footer height used by pointer normalization.
    pub fn set_footer_logical_height(&self, height: f32) {
        if height.is_finite() && height >= 0.0 {
            *self
                .footer_logical_height
                .lock()
                .unwrap_or_else(|p| p.into_inner()) = height;
        }
    }

    #[must_use]
    pub fn footer_logical_height(&self) -> f32 {
        *self
            .footer_logical_height
            .lock()
            .unwrap_or_else(|p| p.into_inner())
    }

    #[must_use]
    pub fn viewport_focused(&self) -> bool {
        self.viewport_focused.load(Ordering::Acquire)
    }

    pub fn set_viewport_focused(&self, focused: bool) {
        self.viewport_focused.store(focused, Ordering::Release);
    }

    /// Activate/deactivate capture (deactivation releases all held state).
    pub fn set_active(&self, active: bool) {
        if !active {
            self.release_all_held();
            self.viewport_focused.store(false, Ordering::Release);
        }
        self.active.store(active, Ordering::Release);
    }

    /// Record a remote key-down so its release is always forwarded.
    pub fn mark_key_pressed(&self, scancode: u32) {
        self.pressed_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .insert(scancode);
    }

    /// Remove a pressed key; returns whether it was tracked.
    pub fn take_pressed_key(&self, scancode: u32) -> bool {
        self.pressed_keys
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .remove(&scancode)
    }

    /// Emit key-ups for every remote-held key plus button-ups for every
    /// remote-held pointer button (focus loss, sidebar click, disconnect).
    pub fn release_all_held(&self) {
        let keys: Vec<u32> = {
            let mut guard = self.pressed_keys.lock().unwrap_or_else(|p| p.into_inner());
            guard.drain().collect()
        };
        if !keys.is_empty() {
            let modifiers = self.current_modifiers();
            for scancode in keys {
                self.push(InputEvent::RawKey {
                    scancode,
                    pressed: false,
                    modifiers,
                });
            }
        }
        let buttons = self.pressed_buttons.swap(0, Ordering::AcqRel);
        if buttons != 0 {
            for button in [
                PointerButton::Left,
                PointerButton::Right,
                PointerButton::Middle,
            ] {
                if buttons & button_bit(button) != 0 {
                    self.push(InputEvent::PointerButton {
                        button,
                        pressed: false,
                    });
                }
            }
        }
    }

    /// Drain captured events since the last call (used by the input pump).
    pub fn drain_events(&self) -> Vec<InputEvent> {
        let mut guard = self.events.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut *guard)
    }

    pub fn set_raw_scancode(&self, enabled: bool) {
        self.raw_scancode.store(enabled, Ordering::Release);
    }

    #[must_use]
    pub fn raw_scancode_enabled(&self) -> bool {
        self.raw_scancode.load(Ordering::Acquire)
    }

    /// Update the active video's source dimensions after a decoded frame,
    /// preserving the current capture flag and monitor id.
    pub fn update_video_size(&self, size: (u32, u32)) {
        *self.video_size.lock().unwrap_or_else(|p| p.into_inner()) = size;
    }

    /// Configure viewport mouse capture: `enabled` gates capture; pointer
    /// coordinates are mapped to `monitor_id` inside the letterboxed
    /// `video_size` (source pixels, swapped for 90/270 rotation by the caller).
    pub fn set_pointer_capture(&self, enabled: bool, monitor_id: u8, video_size: (u32, u32)) {
        self.active_monitor.store(monitor_id, Ordering::Release);
        *self.video_size.lock().unwrap_or_else(|p| p.into_inner()) = video_size;
        self.pointer_capture.store(enabled, Ordering::Release);
    }

    fn current_modifiers(&self) -> Modifiers {
        if let Ok(ov) = self.override_modifiers.lock()
            && let Some(m) = *ov
        {
            return m;
        }
        // SAFETY: read-only thread key state queries.
        unsafe {
            Modifiers {
                ctrl: (GetKeyState(i32::from(VK_CONTROL.0)) as u16 & 0x8000) != 0,
                alt: (GetKeyState(i32::from(VK_MENU.0)) as u16 & 0x8000) != 0,
                shift: (GetKeyState(i32::from(VK_SHIFT.0)) as u16 & 0x8000) != 0,
                meta: ((GetKeyState(i32::from(VK_LWIN.0)) as u16
                    | GetKeyState(i32::from(VK_RWIN.0)) as u16)
                    & 0x8000)
                    != 0,
            }
        }
    }

    fn push(&self, ev: InputEvent) {
        if let Ok(mut guard) = self.events.lock() {
            guard.push(ev);
        }
    }
}

fn button_bit(button: PointerButton) -> u8 {
    match button {
        PointerButton::Left => 1,
        PointerButton::Right => 2,
        PointerButton::Middle => 4,
        PointerButton::Back => 8,
        PointerButton::Forward => 16,
    }
}

/// Subclass context shared by the Win32 proc and its RAII guard; freed exactly
/// once either in `WM_NCDESTROY` or in `Drop`. The `removed` flag lives in an
/// `Arc` owned by both sides so the guard never dereferences a freed hook.
struct RemoteHook {
    state: Arc<BridgeState>,
    removed: Arc<AtomicBool>,
}

/// RAII guard for the `SetWindowSubclass` remote input hook on `AppView::hwnd()`.
pub struct RemoteInputBridge {
    hwnd: HWND,
    hook: *mut RemoteHook,
    removed: Arc<AtomicBool>,
    pub state: Arc<BridgeState>,
}

impl RemoteInputBridge {
    pub fn attach(hwnd: HWND, state: Arc<BridgeState>) -> Result<Self, &'static str> {
        let removed = Arc::new(AtomicBool::new(false));
        let hook = Box::into_raw(Box::new(RemoteHook {
            state: Arc::clone(&state),
            removed: Arc::clone(&removed),
        }));
        // SAFETY: `hook` is reclaimed exactly once (WM_NCDESTROY or Drop).
        let ok = unsafe {
            SetWindowSubclass(hwnd, Some(remote_subclass_proc), SUBCLASS_ID, hook as usize)
        };
        if !ok.as_bool() {
            // SAFETY: install failed; reclaim the Box directly.
            unsafe {
                drop(Box::from_raw(hook));
            }
            return Err("SetWindowSubclass failed");
        }
        // SAFETY: `hwnd` is a live top-level window owned by this process.
        unsafe { DragAcceptFiles(hwnd, true) };
        Ok(Self {
            hwnd,
            hook,
            removed,
            state,
        })
    }
}

impl Drop for RemoteInputBridge {
    fn drop(&mut self) {
        // SAFETY: remove if the window is still alive; the hook is freed once.
        unsafe {
            let _ = RemoveWindowSubclass(self.hwnd, Some(remote_subclass_proc), SUBCLASS_ID);
            DragAcceptFiles(self.hwnd, false);
            if !self.hook.is_null() && !self.removed.swap(true, Ordering::AcqRel) {
                drop(Box::from_raw(self.hook));
            }
        }
    }
}

fn is_navigation_or_control_vk(vk: u16) -> bool {
    matches!(
        vk,
        x if x == VK_ESCAPE.0
            || x == VK_TAB.0
            || x == VK_LEFT.0
            || x == VK_UP.0
            || x == VK_RIGHT.0
            || x == VK_DOWN.0
            || x == VK_RETURN.0
            || x == VK_DELETE.0
            || x == VK_HOME.0
            || x == VK_END.0
            || x == VK_PRIOR.0
            || x == VK_NEXT.0
            || x == VK_INSERT.0
            || x == VK_SCROLL.0
            // F1..F24
            || (0x70..=0x87).contains(&x)
    )
}

unsafe fn read_imm_string(hwnd: HWND, flag: IME_COMPOSITION_STRING) -> Option<String> {
    // SAFETY: caller ensures `hwnd` is valid on the UI thread.
    unsafe {
        let himc = ImmGetContext(hwnd);
        if himc.is_invalid() {
            return None;
        }
        let bytes = ImmGetCompositionStringW(himc, flag, None, 0);
        let result = if bytes > 0 {
            let mut buf = vec![0u16; (bytes as usize) / 2];
            let read =
                ImmGetCompositionStringW(himc, flag, Some(buf.as_mut_ptr().cast()), bytes as u32);
            if read > 0 {
                let len = (read as usize) / 2;
                Some(String::from_utf16_lossy(&buf[..len]))
            } else {
                None
            }
        } else {
            None
        };
        let _ = ImmReleaseContext(hwnd, himc);
        result
    }
}

/// Map a client-area point to normalized video coordinates inside the remote
/// viewport (right of the sidebar, below the header, letterboxed to the
/// source video aspect). Returns `None` when the pointer is outside the
/// viewport or no video is active.
fn pointer_video_point(
    hwnd: HWND,
    client_x: i32,
    client_y: i32,
    state: &BridgeState,
) -> Option<(f32, f32)> {
    let (src_w, src_h) = *state.video_size.lock().unwrap_or_else(|p| p.into_inner());
    if src_w == 0 || src_h == 0 {
        return None;
    }
    let mut rect = windows::Win32::Foundation::RECT::default();
    // SAFETY: valid window handle and out pointer.
    if unsafe { GetClientRect(hwnd, &mut rect) }.is_err() {
        return None;
    }
    let client_w = (rect.right - rect.left).max(0) as f32;
    let client_h = (rect.bottom - rect.top).max(0) as f32;
    // SAFETY: valid window handle; returns 0 on failure.
    let raw_dpi = unsafe { GetDpiForWindow(hwnd) };
    let dpi = if raw_dpi == 0 { 96.0 } else { raw_dpi as f32 };
    crate::input_capture::normalize_viewport_point(
        client_w,
        client_h,
        dpi,
        client_x as f32,
        client_y as f32,
        src_w,
        src_h,
        state.footer_logical_height(),
    )
}

fn pointer_client_point(hwnd: HWND, msg: u32, lparam: LPARAM) -> Option<(i32, i32)> {
    if matches!(msg, WM_MOUSEWHEEL | WM_MOUSEHWHEEL) {
        let mut pt = windows::Win32::Foundation::POINT::default();
        // SAFETY: valid out pointer; converts screen to client coordinates.
        unsafe {
            let _ = GetCursorPos(&mut pt);
            let _ = windows::Win32::Graphics::Gdi::ScreenToClient(hwnd, &mut pt);
        }
        Some((pt.x, pt.y))
    } else {
        let x = (lparam.0 & 0xFFFF) as u16 as i16 as i32;
        let y = ((lparam.0 >> 16) & 0xFFFF) as u16 as i16 as i32;
        Some((x, y))
    }
}

fn pointer_button(msg: u32) -> Option<(PointerButton, bool)> {
    match msg {
        WM_LBUTTONDOWN => Some((PointerButton::Left, true)),
        WM_LBUTTONUP => Some((PointerButton::Left, false)),
        WM_RBUTTONDOWN => Some((PointerButton::Right, true)),
        WM_RBUTTONUP => Some((PointerButton::Right, false)),
        WM_MBUTTONDOWN => Some((PointerButton::Middle, true)),
        WM_MBUTTONUP => Some((PointerButton::Middle, false)),
        _ => None,
    }
}

fn handle_pointer_message(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    state: &BridgeState,
) -> bool {
    let Some((x, y)) = pointer_client_point(hwnd, msg, lparam) else {
        return false;
    };
    let point = pointer_video_point(hwnd, x, y, state);
    let monitor_id = MonitorId(u32::from(state.active_monitor.load(Ordering::Acquire)));
    if let Some((button, pressed)) = pointer_button(msg) {
        let bit = button_bit(button);
        if pressed {
            let Some((u, v)) = point else {
                return false;
            };
            // Flush a move first so the click lands at its exact position.
            state.push(InputEvent::PointerMoveNormalized { monitor_id, u, v });
            let previous = state.pressed_buttons.fetch_or(bit, Ordering::AcqRel);
            if previous & bit == 0 {
                state.push(InputEvent::PointerButton { button, pressed: true });
            }
            return true;
        }
        // A button that went down inside the viewport must always release,
        // even if the drag left the viewport or capture bounds.
        let previous = state
            .pressed_buttons
            .fetch_and(!bit, Ordering::AcqRel);
        if previous & bit == 0 {
            return false;
        }
        if let Some((u, v)) = point {
            state.push(InputEvent::PointerMoveNormalized { monitor_id, u, v });
        }
        state.push(InputEvent::PointerButton {
            button,
            pressed: false,
        });
        return true;
    }
    let Some((u, v)) = point else {
        return false;
    };
    let move_event = InputEvent::PointerMoveNormalized { monitor_id, u, v };
    match msg {
        WM_MOUSEMOVE => {
            state.push(move_event);
            true
        }
        WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let delta = ((wparam.0 >> 16) & 0xFFFF) as u16 as i16;
            let notches = delta as f32 / 120.0;
            let (dx, dy) = if msg == WM_MOUSEHWHEEL {
                (notches, 0.0)
            } else {
                (0.0, notches)
            };
            state.push(InputEvent::Scroll { dx, dy });
            true
        }
        _ => false,
    }
}

/// Decode one `WM_CHAR` UTF-16 code unit. Surrogate pairs are combined; an
/// orphan low surrogate (or stale high surrogate) emits nothing rather than
/// U+FFFD; non-surrogates clear any stale pending high surrogate.
fn decode_wm_char_unit(unit: u16, pending_high: &mut u16) -> Option<String> {
    if (0xD800..0xDC00).contains(&unit) {
        *pending_high = unit;
        return None;
    }
    if (0xDC00..0xE000).contains(&unit) {
        let high = std::mem::take(pending_high);
        if !(0xD800..0xDC00).contains(&high) {
            return None;
        }
        return Some(String::from_utf16_lossy(&[high, unit]));
    }
    *pending_high = 0;
    Some(String::from_utf16_lossy(&[unit]))
}

unsafe extern "system" fn remote_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid_subclass: usize,
    ref_data: usize,
) -> LRESULT {
    // SAFETY: `ref_data` is the Box<RemoteHook> installed by RemoteInputBridge.
    let hook = unsafe { &*(ref_data as *const RemoteHook) };
    if msg == WM_NCDESTROY {
        // SAFETY: remove before the HWND is fully destroyed, then chain and
        // reclaim the hook exactly once even if the guard outlives us.
        let removed = Arc::clone(&hook.removed);
        unsafe {
            let _ = RemoveWindowSubclass(hwnd, Some(remote_subclass_proc), SUBCLASS_ID);
            let result = DefSubclassProc(hwnd, msg, wparam, lparam);
            if !removed.swap(true, Ordering::AcqRel) {
                drop(Box::from_raw(ref_data as *mut RemoteHook));
            }
            return result;
        }
    }
    let state = &hook.state;

    if msg == WM_DROPFILES {
        // SAFETY: `wparam` carries an HDROP owned by this thread; paths are
        // copied out before `DragFinish` releases the drop handle.
        unsafe {
            let drop = HDROP(wparam.0 as *mut core::ffi::c_void);
            let count = DragQueryFileW(drop, u32::MAX, None);
            let mut files = Vec::new();
            for index in 0..count {
                let len = DragQueryFileW(drop, index, None) as usize;
                if len == 0 {
                    continue;
                }
                let mut buf = vec![0u16; len + 1];
                let written = DragQueryFileW(drop, index, Some(&mut buf)) as usize;
                if written == 0 {
                    continue;
                }
                files.push(PathBuf::from(String::from_utf16_lossy(
                    &buf[..written.min(len)],
                )));
            }
            DragFinish(drop);
            if !files.is_empty() {
                state
                    .dropped_files
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .extend(files);
            }
        }
        return LRESULT(0);
    }

    match msg {
        WM_KILLFOCUS | WM_CAPTURECHANGED => {
            if state.active.load(Ordering::Acquire) {
                state.release_all_held();
                state.set_viewport_focused(false);
            }
        }
        WM_ACTIVATE => {
            // LOWORD(wparam) == WA_INACTIVE
            if (wparam.0 & 0xFFFF) == 0 && state.active.load(Ordering::Acquire) {
                state.release_all_held();
                state.set_viewport_focused(false);
            }
        }
        _ => {}
    }

    if !state.active.load(Ordering::Acquire) {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }

    match msg {
        WM_MOUSEMOVE | WM_LBUTTONDOWN | WM_LBUTTONUP | WM_RBUTTONDOWN | WM_RBUTTONUP
        | WM_MBUTTONDOWN | WM_MBUTTONUP | WM_MOUSEWHEEL | WM_MOUSEHWHEEL => {
            let mut press_inside = false;
            if let Some((_, pressed)) = pointer_button(msg) {
                if pressed {
                    let inside = pointer_client_point(hwnd, msg, lparam)
                        .and_then(|(x, y)| pointer_video_point(hwnd, x, y, state))
                        .is_some();
                    press_inside = inside;
                    state.set_viewport_focused(inside);
                    if !inside {
                        // Clicking the sidebar/header/footer ends remote key capture.
                        state.release_all_held();
                    }
                }
            }
            if state.pointer_capture.load(Ordering::Acquire)
                && handle_pointer_message(hwnd, msg, wparam, lparam, state)
            {
                if press_inside {
                    // A captured press never reaches nsh, so a sidebar text field
                    // would keep the caret and swallow local keystrokes while they
                    // are forwarded remotely. Chain the press once so focus moves
                    // to the viewport before the remote click is consumed.
                    let _ = unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
                }
                return LRESULT(0);
            }
            return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
        }
        _ => {}
    }

    // Keyboard/IME capture is gated on viewport focus so sidebar inputs work.
    if !state.viewport_focused() {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }

    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let vk = wparam.0 as u16;
            let base_scan = ((lparam.0 as usize >> 16) & 0xFF) as u32;
            // Bit 24 of lparam marks E0-prefixed keys (arrows, right modifiers,
            // Insert/Delete/Home/End/PageUp/PageDown); keep it above the 8-bit
            // Set-1 code so the HID mapper can tell both variants apart.
            let extended = ((lparam.0 as usize >> 24) & 1) != 0;
            let scancode = base_scan | if extended { 0x100 } else { 0 };
            let modifiers = state.current_modifiers();

            if !pressed {
                // Always forward the release of any key we forwarded down,
                // regardless of the modifiers still held at release time.
                let was_tracked = state.take_pressed_key(scancode);
                if state.raw_scancode_enabled() || was_tracked {
                    state.push(InputEvent::RawKey {
                        scancode,
                        pressed: false,
                        modifiers,
                    });
                    return LRESULT(0);
                }
                return LRESULT(0);
            }

            if state.raw_scancode_enabled()
                || modifiers.any_shortcut()
                || is_navigation_or_control_vk(vk)
            {
                state.mark_key_pressed(scancode);
                state.push(InputEvent::RawKey {
                    scancode,
                    pressed: true,
                    modifiers,
                });
                // Consume shortcuts (including Alt+F4) so the local viewer window does not close or beep.
                return LRESULT(0);
            }

            if vk == VK_BACK.0 && !modifiers.any_shortcut() {
                state.push(InputEvent::Ime(ImeEvent::DeleteBackward { count: 1 }));
                return LRESULT(0);
            }
        }
        WM_SYSCHAR => {
            // Suppress Alt+key system menu beep while remote viewport has focus.
            return LRESULT(0);
        }
        WM_CHAR => {
            if state.raw_scancode_enabled() {
                return LRESULT(0);
            }
            let unit = wparam.0 as u16;
            let text = {
                let mut pending = state.surrogate.lock().unwrap_or_else(|p| p.into_inner());
                decode_wm_char_unit(unit, &mut pending)
            };
            if let Some(text) = text {
                let clean: String = text.chars().filter(|c| !c.is_control()).collect();
                if !clean.is_empty() {
                    state.push(InputEvent::Ime(ImeEvent::Commit { text: clean }));
                }
            }
            return LRESULT(0);
        }
        WM_IME_SETCONTEXT => {
            if let Ok(mut seen) = state.ime_messages_seen.lock() {
                seen.push(msg);
            }
            let stripped = LPARAM(lparam.0 & !(ISC_SHOWUICOMPOSITIONWINDOW as isize));
            return unsafe { DefSubclassProc(hwnd, msg, wparam, stripped) };
        }
        WM_IME_STARTCOMPOSITION => {
            if let Ok(mut seen) = state.ime_messages_seen.lock() {
                seen.push(msg);
            }
            return LRESULT(0);
        }
        WM_IME_COMPOSITION => {
            if state.raw_scancode_enabled() {
                return LRESULT(0);
            }
            if let Ok(mut seen) = state.ime_messages_seen.lock() {
                seen.push(msg);
            }
            let flags = lparam.0 as u32;
            if (flags & GCS_COMPSTR.0) != 0
                && let Some(text) = unsafe { read_imm_string(hwnd, GCS_COMPSTR) }
            {
                let cursor = text.chars().count();
                state.push(InputEvent::Ime(ImeEvent::Preedit { text, cursor }));
            }
            if (flags & GCS_RESULTSTR.0) != 0
                && let Some(text) = unsafe { read_imm_string(hwnd, GCS_RESULTSTR) }
            {
                state.push(InputEvent::Ime(ImeEvent::Commit { text }));
            }
            return LRESULT(0);
        }
        WM_IME_ENDCOMPOSITION => {
            if state.raw_scancode_enabled() {
                return LRESULT(0);
            }
            if let Ok(mut seen) = state.ime_messages_seen.lock() {
                seen.push(msg);
            }
            state.push(InputEvent::Ime(ImeEvent::Preedit {
                text: String::new(),
                cursor: 0,
            }));
            return LRESULT(0);
        }
        _ => {}
    }

    unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) }
}

#[derive(Debug)]
pub struct GateBReport {
    pub evkey_reconstructed: String,
    pub evkey_exact_match: bool,
    pub imm32_messages_intercepted: usize,
    pub raw_shortcuts_captured: Vec<String>,
    pub all_shortcuts_captured: bool,
}

/// Runs a live Win32 message probe through `hwnd` verifying EVKey (`VK_BACK` + `WM_CHAR`),
/// IMM32 IME messages, and simultaneous raw shortcuts (`Ctrl+C`, `Alt+F4`, `Win+D`, `Esc`, `ArrowUp`).
pub fn run_gate_b_probe(hwnd: HWND) -> Result<GateBReport, &'static str> {
    let state = BridgeState::new(true);
    state.set_viewport_focused(true);
    let _bridge = RemoteInputBridge::attach(hwnd, Arc::clone(&state))?;

    let send_char_str = |s: &str| {
        for unit in s.encode_utf16() {
            // SAFETY: dispatching synthetic WM_CHAR through the live AppView HWND.
            unsafe {
                SendMessageW(hwnd, WM_CHAR, Some(WPARAM(unit as usize)), Some(LPARAM(1)));
            }
        }
    };
    let send_vk_back = |count: usize| {
        for _ in 0..count {
            // SAFETY: matches EVKey's WH_KEYBOARD_LL injected VK_BACK keydown.
            unsafe {
                SendMessageW(
                    hwnd,
                    WM_KEYDOWN,
                    Some(WPARAM(VK_BACK.0 as usize)),
                    Some(LPARAM(0x000E_0001)),
                );
            }
        }
    };

    // 1. Simulate live EVKey Telex sequence:
    //    "Tieng" -> 3x VK_BACK -> "ếng " -> "Viet" -> 3x VK_BACK -> "iệt " -> "có dấu ă â đ ê ô ơ ư🚀"
    send_char_str("Tieng");
    send_vk_back(3);
    send_char_str("ếng ");
    send_char_str("Viet");
    send_vk_back(3);
    send_char_str("iệt ");
    send_char_str("có dấu ă â đ ê ô ơ ư🚀");

    // 2. Simulate IMM32 lifecycle messages (WM_IME_SETCONTEXT, START, COMPOSITION, END).
    // SAFETY: live IMM32 window messages to verify routing & no crash/drop.
    unsafe {
        SendMessageW(
            hwnd,
            WM_IME_SETCONTEXT,
            Some(WPARAM(1)),
            Some(LPARAM(ISC_SHOWUICOMPOSITIONWINDOW as isize)),
        );
        SendMessageW(
            hwnd,
            WM_IME_STARTCOMPOSITION,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        );
        SendMessageW(
            hwnd,
            WM_IME_COMPOSITION,
            Some(WPARAM(0)),
            Some(LPARAM((GCS_COMPSTR.0 | GCS_RESULTSTR.0) as isize)),
        );
        SendMessageW(
            hwnd,
            WM_IME_ENDCOMPOSITION,
            Some(WPARAM(0)),
            Some(LPARAM(0)),
        );
    }

    // 3. Simulate simultaneous raw shortcuts without disturbing EVKey text stream.
    let shortcuts: [(&str, u32, u16, u32, Modifiers); 5] = [
        (
            "Ctrl+C",
            WM_KEYDOWN,
            b'C' as u16,
            0x2E,
            Modifiers {
                ctrl: true,
                ..Default::default()
            },
        ),
        (
            "Alt+F4",
            WM_SYSKEYDOWN,
            0x73, // VK_F4
            0x3E,
            Modifiers {
                alt: true,
                ..Default::default()
            },
        ),
        (
            "Win+D",
            WM_KEYDOWN,
            b'D' as u16,
            0x20,
            Modifiers {
                meta: true,
                ..Default::default()
            },
        ),
        ("Esc", WM_KEYDOWN, VK_ESCAPE.0, 0x01, Modifiers::default()),
        ("ArrowUp", WM_KEYDOWN, VK_UP.0, 0x48, Modifiers::default()),
    ];

    for (_label, msg, vk, scancode, mods) in shortcuts {
        *state.override_modifiers.lock().expect("lock") = Some(mods);
        let lparam = ((scancode as usize) << 16) | 1;
        // SAFETY: live keydown dispatched through the subclassed AppView HWND.
        unsafe {
            SendMessageW(
                hwnd,
                msg,
                Some(WPARAM(vk as usize)),
                Some(LPARAM(lparam as isize)),
            );
        }
    }
    *state.override_modifiers.lock().expect("lock") = None;

    let mut ime_state = ImeCompositionState::default();
    let mut captured_shortcuts = Vec::new();
    for ev in state.drain_events().iter() {
        match ev {
            InputEvent::Ime(ime) => ime_state.apply(ime),
            InputEvent::RawKey {
                scancode,
                pressed: true,
                modifiers,
            } => {
                let tag = match (*scancode, modifiers.ctrl, modifiers.alt, modifiers.meta) {
                    (0x2E, true, false, false) => "Ctrl+C",
                    (0x3E, false, true, false) => "Alt+F4",
                    (0x20, false, false, true) => "Win+D",
                    (0x01, false, false, false) => "Esc",
                    (0x48, false, false, false) => "ArrowUp",
                    _ => "Other",
                };
                captured_shortcuts.push(tag.to_string());
            }
            _ => {}
        }
    }

    let expected = "Tiếng Việt có dấu ă â đ ê ô ơ ư🚀";
    let evkey_reconstructed = ime_state.committed().to_string();
    let evkey_exact_match = evkey_reconstructed == expected;
    let imm32_messages_intercepted = state.ime_messages_seen.lock().expect("lock").len();
    let all_shortcuts_captured =
        captured_shortcuts == vec!["Ctrl+C", "Alt+F4", "Win+D", "Esc", "ArrowUp"];

    Ok(GateBReport {
        evkey_reconstructed,
        evkey_exact_match,
        imm32_messages_intercepted,
        raw_shortcuts_captured: captured_shortcuts,
        all_shortcuts_captured,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, HWND_MESSAGE, WINDOW_EX_STYLE, WINDOW_STYLE,
    };

    #[test]
    fn control_keys_include_enter_delete_navigation_function_and_scroll_lock() {
        for vk in [
            VK_RETURN.0,
            VK_DELETE.0,
            VK_HOME.0,
            VK_END.0,
            VK_PRIOR.0,
            VK_NEXT.0,
            VK_INSERT.0,
            VK_SCROLL.0,
            0x70, // F1
            0x7B, // F12
        ] {
            assert!(
                is_navigation_or_control_vk(vk),
                "vk {vk:#x} must bypass IME text capture"
            );
        }
        assert!(!is_navigation_or_control_vk(b'A' as u16));
        assert!(!is_navigation_or_control_vk(VK_BACK.0));
    }

    #[test]
    fn decode_wm_char_unit_combines_surrogates_and_drops_orphans() {
        let mut pending = 0u16;
        let high = 0xD83D;
        let low = 0xDE80;
        assert_eq!(decode_wm_char_unit(high, &mut pending), None);
        assert_eq!(pending, high);
        assert_eq!(
            decode_wm_char_unit(low, &mut pending).as_deref(),
            Some("🚀")
        );
        assert_eq!(pending, 0);

        // Orphan low surrogate must be ignored, not replaced with U+FFFD.
        assert_eq!(decode_wm_char_unit(low, &mut pending), None);
        // A non-surrogate clears any stale high surrogate.
        assert_eq!(decode_wm_char_unit(high, &mut pending), None);
        assert_eq!(
            decode_wm_char_unit(b'a' as u16, &mut pending).as_deref(),
            Some("a")
        );
        assert_eq!(pending, 0);
    }

    #[test]
    fn release_all_held_emits_key_and_button_ups_once() {
        let state = BridgeState::new(true);
        state.mark_key_pressed(0x1E);
        state
            .pressed_buttons
            .fetch_or(button_bit(PointerButton::Left), Ordering::AcqRel);
        state.release_all_held();
        let events = state.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            InputEvent::RawKey {
                scancode: 0x1E,
                pressed: false,
                ..
            }
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            InputEvent::PointerButton {
                button: PointerButton::Left,
                pressed: false
            }
        )));
        assert!(state.drain_events().is_empty());
        assert!(state.pressed_keys.lock().unwrap().is_empty());
        assert_eq!(state.pressed_buttons.load(Ordering::Acquire), 0);
    }

    #[test]
    fn set_active_false_releases_held_state_and_viewport_focus() {
        let state = BridgeState::new(false);
        state.set_active(true);
        state.set_viewport_focused(true);
        state.mark_key_pressed(0x1E);
        state.set_active(false);
        assert!(!state.active.load(Ordering::Acquire));
        assert!(!state.viewport_focused());
        let events = state.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            InputEvent::RawKey {
                scancode: 0x1E,
                pressed: false,
                ..
            }
        )));
    }

    fn message_only_window() -> HWND {
        let class: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let class_ptr = windows::core::PCWSTR(class.as_ptr());
        unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_ptr,
                class_ptr,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("message-only window")
    }

    #[test]
    fn subclass_gates_keyboard_on_viewport_focus_and_releases_on_focus_loss() {
        let hwnd = message_only_window();
        let state = BridgeState::new(true);
        let bridge = RemoteInputBridge::attach(hwnd, state.clone()).expect("attach subclass");
        let enter_down = LPARAM(((0x1Cisize) << 16) | 1);

        // Sidebar/input focus: Enter stays local and is not forwarded.
        let _ = unsafe {
            SendMessageW(
                hwnd,
                WM_KEYDOWN,
                Some(WPARAM(VK_RETURN.0 as usize)),
                Some(enter_down),
            )
        };
        assert!(
            state.drain_events().is_empty(),
            "keyboard must stay local when viewport is not focused"
        );

        // Viewport focus: Enter is forwarded as a remote raw key.
        state.set_viewport_focused(true);
        let _ = unsafe {
            SendMessageW(
                hwnd,
                WM_KEYDOWN,
                Some(WPARAM(VK_RETURN.0 as usize)),
                Some(enter_down),
            )
        };
        let events = state.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            InputEvent::RawKey {
                scancode: 0x1C,
                pressed: true,
                ..
            }
        )));

        // Focus loss synthesizes the key-up so the remote host is not stuck.
        let _ = unsafe { SendMessageW(hwnd, WM_KILLFOCUS, Some(WPARAM(0)), Some(LPARAM(0))) };
        let events = state.drain_events();
        assert!(events.iter().any(|event| matches!(
            event,
            InputEvent::RawKey {
                scancode: 0x1C,
                pressed: false,
                ..
            }
        )));
        assert!(!state.viewport_focused());
        drop(bridge);
        let _ = unsafe { DestroyWindow(hwnd) };
    }

    #[test]
    fn subclass_guard_survives_wm_ncdestroy_and_drop() {
        let hwnd = message_only_window();
        {
            let state = BridgeState::new(true);
            let bridge = RemoteInputBridge::attach(hwnd, state).expect("attach subclass");
            // First cleanup path: WM_NCDESTROY reclaims the hook box.
            let _ = unsafe { SendMessageW(hwnd, WM_NCDESTROY, None, None) };
            // Guard drop must not dereference the freed hook.
            drop(bridge);
        }
        // Second cleanup path: guard drop before window destruction.
        {
            let state = BridgeState::new(true);
            let bridge = RemoteInputBridge::attach(hwnd, state).expect("re-attach subclass");
            drop(bridge);
        }
        let _ = unsafe { DestroyWindow(hwnd) };
    }
}
