//! Live desktop smoke tests for input injection.
//!
//! Every test here injects real Win32 input and is `#[ignore]` so automated
//! `cargo test` runs stay entirely synthetic and never touch active windows.

#![cfg(windows)]

use std::thread;
use std::time::{Duration, Instant};

use rustmote_core::{DisplayTopology, MonitorId, MonitorInfo, PeerPermissions, RectPx};
use rustmote_proto::{ImeEvent, InputEvent, Modifiers};
use rustmote_win_host::{InputController, InputMode, VirtualDesktop};
use windows::core::w;
use windows::Win32::Foundation::{HINSTANCE, HWND};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SetFocus, VK_CONTROL, VK_SHIFT,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DestroyWindow, DispatchMessageW, GetWindowTextW, MSG, PM_REMOVE,
    PeekMessageW, SetForegroundWindow, SetWindowTextW, TranslateMessage, WS_EX_CLIENTEDGE,
    WS_POPUP, WS_VISIBLE,
};

const HID_BACKSPACE: u32 = 0x2A;
const HID_LEFT_CTRL: u32 = 0xE0;
const HID_LEFT_SHIFT: u32 = 0xE1;

struct EditWindow {
    hwnd: HWND,
}

impl EditWindow {
    fn new() -> Self {
        let instance = unsafe { GetModuleHandleW(None) }.expect("GetModuleHandleW");
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_CLIENTEDGE,
                w!("EDIT"),
                w!("Rustmote live input smoke"),
                WS_POPUP | WS_VISIBLE,
                120,
                120,
                640,
                200,
                None,
                None,
                Some(HINSTANCE(instance.0)),
                None,
            )
        }
        .expect("create EDIT window");
        show_and_focus(hwnd);
        Self { hwnd }
    }

    fn clear(&self) {
        unsafe { SetWindowTextW(self.hwnd, w!("")) }.expect("clear edit window");
        pump(Duration::from_millis(20));
    }

    fn text(&self) -> String {
        let mut buffer = [0u16; 2048];
        let len = unsafe { GetWindowTextW(self.hwnd, &mut buffer) };
        String::from_utf16_lossy(&buffer[..len.max(0) as usize])
    }
}

impl Drop for EditWindow {
    fn drop(&mut self) {
        unsafe {
            let _ = DestroyWindow(self.hwnd);
        }
    }
}

fn show_and_focus(hwnd: HWND) {
    unsafe {
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
    }
    pump(Duration::from_millis(100));
}

fn pump(duration: Duration) {
    let deadline = Instant::now() + duration;
    loop {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        if Instant::now() >= deadline {
            break;
        }
        thread::sleep(Duration::from_millis(5));
    }
}

fn primary_topology() -> DisplayTopology {
    let desktop = VirtualDesktop::current().expect("virtual desktop");
    DisplayTopology {
        generation: 1,
        monitors: vec![MonitorInfo {
            id: MonitorId(0),
            name: "live-primary".into(),
            bounds_px: RectPx {
                x: desktop.left,
                y: desktop.top,
                width: desktop.width as u32,
                height: desktop.height as u32,
            },
            dpi_scale: 1.0,
            refresh_mhz: 60_000,
            is_primary: true,
            is_virtual: false,
        }],
    }
}

fn modifiers() -> Modifiers {
    Modifiers::default()
}

#[test]
#[ignore = "live desktop: injects Unicode text and raw scancodes into a test-owned EDIT window"]
fn live_vietnamese_unicode_and_stuck_key_release() {
    let window = EditWindow::new();
    let mut controller = InputController::new(primary_topology());
    controller
        .set_permissions(PeerPermissions::VIEW_SCREEN | PeerPermissions::CONTROL_INPUT)
        .unwrap();

    // Default Local IME + Unicode Commit mode: safe with EVKey/UniKey active
    // because every printable code unit (including ASCII) is KEYEVENTF_UNICODE.
    let sample = "Tiếng Việt có dấu ă â đ ê ô ơ ư";
    controller
        .inject_events(&[InputEvent::Ime(ImeEvent::Commit {
            text: sample.into(),
        })])
        .unwrap();
    pump(Duration::from_millis(250));
    assert_eq!(window.text(), sample);

    // DeleteBackward + commit + surrogate-pair emoji.
    window.clear();
    controller
        .inject_events(&[
            InputEvent::Ime(ImeEvent::Commit {
                text: "abc".into(),
            }),
            InputEvent::Ime(ImeEvent::DeleteBackward { count: 1 }),
            InputEvent::Ime(ImeEvent::Commit {
                text: "🚀".into(),
            }),
        ])
        .unwrap();
    pump(Duration::from_millis(250));
    assert_eq!(window.text(), "ab🚀");

    // Raw Scancode mode toggle + Backspace scancode.
    window.clear();
    controller
        .inject_events(&[InputEvent::Ime(ImeEvent::Commit {
            text: "ab".into(),
        })])
        .unwrap();
    controller.set_mode(InputMode::RawScancode).unwrap();
    controller
        .inject_events(&[
            InputEvent::RawKey {
                scancode: HID_BACKSPACE,
                pressed: true,
                modifiers: modifiers(),
            },
            InputEvent::RawKey {
                scancode: HID_BACKSPACE,
                pressed: false,
                modifiers: modifiers(),
            },
        ])
        .unwrap();
    pump(Duration::from_millis(200));
    assert_eq!(window.text(), "a");

    // Hold Ctrl + Shift, disconnect, and verify GetAsyncKeyState sees both released.
    controller
        .inject_events(&[
            InputEvent::RawKey {
                scancode: HID_LEFT_CTRL,
                pressed: true,
                modifiers: modifiers(),
            },
            InputEvent::RawKey {
                scancode: HID_LEFT_SHIFT,
                pressed: true,
                modifiers: modifiers(),
            },
        ])
        .unwrap();
    pump(Duration::from_millis(80));
    assert_ne!(
        unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 } & 0x8000,
        0
    );
    assert_ne!(
        unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 } & 0x8000,
        0
    );
    controller.disconnect().unwrap();
    pump(Duration::from_millis(100));
    assert_eq!(
        unsafe { GetAsyncKeyState(VK_CONTROL.0 as i32) as u16 } & 0x8000,
        0
    );
    assert_eq!(
        unsafe { GetAsyncKeyState(VK_SHIFT.0 as i32) as u16 } & 0x8000,
        0
    );
}
