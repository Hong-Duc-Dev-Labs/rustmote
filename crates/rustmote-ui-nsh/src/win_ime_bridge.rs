//! Gate B Spike: Parallel Windows EVKey (`VK_BACK` + `WM_CHAR`), IMM32 IME
//! (`WM_IME_SETCONTEXT`/`WM_IME_COMPOSITION`), and raw modifier shortcuts
//! (`Ctrl+C`, `Alt+F4`, `Win+D`, `Esc`, Arrows) via `SetWindowSubclass` on
//! `nsh_platform_windows::AppView::hwnd()`.

use std::sync::{
    Arc, Mutex,
    atomic::{AtomicBool, Ordering},
};

use rustmote_core::{ImeCompositionState, ImeEvent, InputEvent, Modifiers};
use windows::Win32::{
    Foundation::{HWND, LPARAM, LRESULT, WPARAM},
    UI::{
        Input::{
            Ime::{
                GCS_COMPSTR, GCS_RESULTSTR, IME_COMPOSITION_STRING, ISC_SHOWUICOMPOSITIONWINDOW,
                ImmGetCompositionStringW, ImmGetContext, ImmReleaseContext,
            },
            KeyboardAndMouse::{
                GetKeyState, VK_BACK, VK_CONTROL, VK_DOWN, VK_ESCAPE, VK_LEFT, VK_LWIN, VK_MENU,
                VK_RIGHT, VK_RWIN, VK_SHIFT, VK_TAB, VK_UP,
            },
        },
        Shell::{DefSubclassProc, RemoveWindowSubclass, SetWindowSubclass},
        WindowsAndMessaging::{
            SendMessageW, WM_CHAR, WM_IME_COMPOSITION, WM_IME_ENDCOMPOSITION, WM_IME_SETCONTEXT,
            WM_IME_STARTCOMPOSITION, WM_KEYDOWN, WM_KEYUP, WM_SYSCHAR, WM_SYSKEYDOWN, WM_SYSKEYUP,
        },
    },
};

const SUBCLASS_ID: usize = 0x5255_5354; // "RUST"

#[derive(Debug, Default)]
pub struct BridgeState {
    pub active: AtomicBool,
    pub events: Mutex<Vec<InputEvent>>,
    pub ime_messages_seen: Mutex<Vec<u32>>,
    surrogate: Mutex<u16>,
    /// Optional test override for modifier keys when running automated Win32 message probes
    /// without mutating global desktop keyboard state.
    override_modifiers: Mutex<Option<Modifiers>>,
}

impl BridgeState {
    #[must_use]
    pub fn new(active: bool) -> Arc<Self> {
        Arc::new(Self {
            active: AtomicBool::new(active),
            events: Mutex::new(Vec::new()),
            ime_messages_seen: Mutex::new(Vec::new()),
            surrogate: Mutex::new(0),
            override_modifiers: Mutex::new(None),
        })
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

/// RAII guard for the `SetWindowSubclass` remote input hook on `AppView::hwnd()`.
pub struct RemoteInputBridge {
    hwnd: HWND,
    raw_ptr: *const BridgeState,
    pub state: Arc<BridgeState>,
}

impl RemoteInputBridge {
    pub fn attach(hwnd: HWND, state: Arc<BridgeState>) -> Result<Self, &'static str> {
        let raw_ptr = Arc::into_raw(Arc::clone(&state));
        // SAFETY: `raw_ptr` remains valid until `Drop` removes the subclass and reclaims the Arc.
        let ok = unsafe {
            SetWindowSubclass(hwnd, Some(remote_subclass_proc), SUBCLASS_ID, raw_ptr as usize)
        };
        if !ok.as_bool() {
            // SAFETY: reclaim ref on failure.
            unsafe {
                let _ = Arc::from_raw(raw_ptr);
            }
            return Err("SetWindowSubclass failed");
        }
        Ok(Self {
            hwnd,
            raw_ptr,
            state,
        })
    }
}

impl Drop for RemoteInputBridge {
    fn drop(&mut self) {
        // SAFETY: removes the exact subclass installed in `attach` and balances `Arc::into_raw`.
        unsafe {
            let _ = RemoveWindowSubclass(self.hwnd, Some(remote_subclass_proc), SUBCLASS_ID);
            let _ = Arc::from_raw(self.raw_ptr);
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
            let read = ImmGetCompositionStringW(
                himc,
                flag,
                Some(buf.as_mut_ptr().cast()),
                bytes as u32,
            );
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

unsafe extern "system" fn remote_subclass_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
    _uid_subclass: usize,
    ref_data: usize,
) -> LRESULT {
    // SAFETY: `ref_data` is kept alive by `RemoteInputBridge` until RemoveWindowSubclass.
    let state = unsafe { &*(ref_data as *const BridgeState) };
    if !state.active.load(Ordering::Acquire) {
        return unsafe { DefSubclassProc(hwnd, msg, wparam, lparam) };
    }

    match msg {
        WM_KEYDOWN | WM_SYSKEYDOWN | WM_KEYUP | WM_SYSKEYUP => {
            let pressed = matches!(msg, WM_KEYDOWN | WM_SYSKEYDOWN);
            let vk = wparam.0 as u16;
            let scancode = ((lparam.0 as usize >> 16) & 0xFF) as u32;
            let modifiers = state.current_modifiers();

            if pressed && vk == VK_BACK.0 && !modifiers.any_shortcut() {
                state.push(InputEvent::Ime(ImeEvent::DeleteBackward { count: 1 }));
                return LRESULT(0);
            }

            if modifiers.any_shortcut() || is_navigation_or_control_vk(vk) {
                state.push(InputEvent::RawKey {
                    scancode,
                    pressed,
                    modifiers,
                });
                // Consume shortcuts (including Alt+F4) so the local viewer window does not close or beep.
                return LRESULT(0);
            }
        }
        WM_SYSCHAR => {
            // Suppress Alt+key system menu beep while remote viewport has focus.
            return LRESULT(0);
        }
        WM_CHAR => {
            let unit = wparam.0 as u16;
            if (0xD800..0xDC00).contains(&unit) {
                if let Ok(mut s) = state.surrogate.lock() {
                    *s = unit;
                }
                return LRESULT(0);
            }
            let text = if (0xDC00..0xE000).contains(&unit) {
                let high = state.surrogate.lock().map(|mut s| std::mem::take(&mut *s)).unwrap_or(0);
                String::from_utf16_lossy(&[high, unit])
            } else {
                String::from_utf16_lossy(&[unit])
            };
            let clean: String = text.chars().filter(|c| !c.is_control()).collect();
            if !clean.is_empty() {
                state.push(InputEvent::Ime(ImeEvent::Commit { text: clean }));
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
        SendMessageW(hwnd, WM_IME_STARTCOMPOSITION, Some(WPARAM(0)), Some(LPARAM(0)));
        SendMessageW(
            hwnd,
            WM_IME_COMPOSITION,
            Some(WPARAM(0)),
            Some(LPARAM((GCS_COMPSTR.0 | GCS_RESULTSTR.0) as isize)),
        );
        SendMessageW(hwnd, WM_IME_ENDCOMPOSITION, Some(WPARAM(0)), Some(LPARAM(0)));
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
            SendMessageW(hwnd, msg, Some(WPARAM(vk as usize)), Some(LPARAM(lparam as isize)));
        }
    }
    *state.override_modifiers.lock().expect("lock") = None;

    let mut ime_state = ImeCompositionState::default();
    let mut captured_shortcuts = Vec::new();
    for ev in state.events.lock().expect("lock").iter() {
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
    let all_shortcuts_captured = captured_shortcuts
        == vec!["Ctrl+C", "Alt+F4", "Win+D", "Esc", "ArrowUp"];

    Ok(GateBReport {
        evkey_reconstructed,
        evkey_exact_match,
        imm32_messages_intercepted,
        raw_shortcuts_captured: captured_shortcuts,
        all_shortcuts_captured,
    })
}
