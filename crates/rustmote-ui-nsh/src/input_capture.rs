//! Viewer-side input routing:
//! - Win32 Set-1 scan codes (with the `0x100` extended marker) → USB HID
//!   usages, the wire unit every `RawKey` uses on Windows and Android hosts.
//! - Parallel Vietnamese IME: EVKey/UniKey `VK_BACK` + `WM_CHAR` bursts and
//!   IMM32 preedit/commit become `ImeEvent`; shortcuts and navigation keys
//!   travel as `RawKey` so both streams never collide.
//! - Raw Scancode mode: all keys travel as HID `RawKey` and text/IME events are
//!   suppressed for gaming / remote-IME workflows.
//! - Local viewer hotkeys (monitor switch, HUD, Raw Scancode toggle) consumed
//!   before forwarding.
//! - Viewport pointer normalization against the letterboxed video rect.
//!
//! Pure functions keep the mapping testable without a live desktop.

use std::collections::BTreeSet;

use rustmote_core::{ImeEvent as CoreImeEvent, InputEvent as CoreInputEvent, Modifiers};
use rustmote_proto::{
    EditorAction as ProtoEditorAction, ImeEvent as ProtoImeEvent, InputEvent as ProtoInputEvent,
    Modifiers as ProtoModifiers, PointerButton as ProtoPointerButton,
    TouchPhase as ProtoTouchPhase,
};

/// Logical width of the sidebar in the viewer layout (points at 96 DPI).
pub const SIDEBAR_LOGICAL_WIDTH: f32 = 360.0;
/// Logical height of the header strip (points at 96 DPI).
pub const HEADER_LOGICAL_HEIGHT: f32 = 52.0;
/// Footer height with the HUD hidden: 8pt padding top/bottom, the compact
/// status pill strip (~24pt), a 4pt gap, the hint line (16pt) and the 1pt
/// top border, with a few points of headroom.
pub const FOOTER_BASE_LOGICAL_HEIGHT: f32 = 64.0;
/// Extra footer height when the telemetry HUD is visible: two rows of chip
/// stats (~26pt each), 4pt gaps between them and the surrounding rows.
pub const FOOTER_HUD_EXTRA_LOGICAL_HEIGHT: f32 = 68.0;

/// Exact footer height (logical points) for the current HUD visibility,
/// shared by the layout and pointer normalization.
#[must_use]
pub fn viewport_footer_height(hud_visible: bool) -> f32 {
    if hud_visible {
        FOOTER_BASE_LOGICAL_HEIGHT + FOOTER_HUD_EXTRA_LOGICAL_HEIGHT
    } else {
        FOOTER_BASE_LOGICAL_HEIGHT
    }
}

/// Local viewer commands bound to hotkeys (never sent to the remote host).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LocalCommand {
    /// `Ctrl+Alt+1..9`: switch to the Nth remote monitor.
    SelectMonitorIndex(u8),
    /// `Ctrl+Alt+Left`: previous monitor.
    MonitorPrev,
    /// `Ctrl+Alt+Right`: next monitor.
    MonitorNext,
    /// `Ctrl+Alt+Shift+D`: toggle telemetry HUD.
    ToggleHud,
    /// `Ctrl+Alt+Shift+R` or `ScrollLock`: toggle Raw Scancode mode.
    ToggleRawScancode,
}

const CTRL_ALT_1_SCAN: u32 = 0x02; // '1'
const CTRL_ALT_9_SCAN: u32 = 0x0A; // '9'
const LEFT_ARROW_EXT: u32 = 0x100 | 0x4B;
const RIGHT_ARROW_EXT: u32 = 0x100 | 0x4D;
const D_SCAN: u32 = 0x20;
const R_SCAN: u32 = 0x13;
const SCROLL_LOCK_SCAN: u32 = 0x46;

/// Classify a local viewer hotkey from a Win32 Set-1 scan code. Returns the
/// command only on key-down; key-up of the same combination is ignored.
#[must_use]
pub fn classify_local_hotkey(
    scancode: u32,
    pressed: bool,
    modifiers: Modifiers,
) -> Option<LocalCommand> {
    if !pressed {
        return None;
    }
    if modifiers.ctrl && modifiers.alt {
        if scancode == LEFT_ARROW_EXT {
            return Some(LocalCommand::MonitorPrev);
        }
        if scancode == RIGHT_ARROW_EXT {
            return Some(LocalCommand::MonitorNext);
        }
        if modifiers.shift {
            if scancode == D_SCAN {
                return Some(LocalCommand::ToggleHud);
            }
            if scancode == R_SCAN {
                return Some(LocalCommand::ToggleRawScancode);
            }
        } else if (CTRL_ALT_1_SCAN..=CTRL_ALT_9_SCAN).contains(&scancode) {
            return Some(LocalCommand::SelectMonitorIndex(
                (scancode - CTRL_ALT_1_SCAN + 1) as u8,
            ));
        }
    }
    if scancode == SCROLL_LOCK_SCAN
        && !modifiers.ctrl
        && !modifiers.alt
        && !modifiers.shift
        && !modifiers.meta
    {
        return Some(LocalCommand::ToggleRawScancode);
    }
    None
}

/// Map a Win32 Set-1 scan code (bit 8 = E0 extended) to a USB HID Usage Page
/// 0x07 keyboard usage id. Returns `None` for unmapped keys.
#[must_use]
pub fn set1_to_hid(scancode: u32) -> Option<u32> {
    let code = (scancode & 0xFF) as u8;
    let extended = scancode & 0x100 != 0;
    if extended {
        return match code {
            0x1C => Some(0x58), // Keypad Enter
            0x1D => Some(0xE4), // Right Ctrl
            0x35 => Some(0x54), // Keypad /
            0x38 => Some(0xE6), // Right Alt
            0x47 => Some(0x4A), // Home
            0x48 => Some(0x52), // Up arrow
            0x49 => Some(0x4B), // Page Up
            0x4B => Some(0x50), // Left arrow
            0x4D => Some(0x4F), // Right arrow
            0x4F => Some(0x4D), // End
            0x50 => Some(0x51), // Down arrow
            0x51 => Some(0x4E), // Page Down
            0x52 => Some(0x49), // Insert
            0x53 => Some(0x4C), // Delete
            0x5B => Some(0xE3), // Left GUI
            0x5C => Some(0xE7), // Right GUI
            0x5D => Some(0x65), // Application / Menu
            _ => None,
        };
    }
    let usage = match code {
        0x01 => 0x29,                                 // Esc
        0x02..=0x0A => 0x1E + u32::from(code - 0x02), // 1..9
        0x0B => 0x27,                                 // 0
        0x0C => 0x2D,                                 // -
        0x0D => 0x2E,                                 // =
        0x0E => 0x2A,                                 // Backspace
        0x0F => 0x2B,                                 // Tab
        0x10 => 0x14,                                 // Q
        0x11 => 0x1A,                                 // W
        0x12 => 0x08,                                 // E
        0x13 => 0x15,                                 // R
        0x14 => 0x17,                                 // T
        0x15 => 0x1C,                                 // Y
        0x16 => 0x18,                                 // U
        0x17 => 0x0C,                                 // I
        0x18 => 0x12,                                 // O
        0x19 => 0x13,                                 // P
        0x1A => 0x2F,                                 // [
        0x1B => 0x30,                                 // ]
        0x1C => 0x28,                                 // Enter
        0x1D => 0xE0,                                 // Left Ctrl
        0x1E => 0x04,                                 // A
        0x1F => 0x16,                                 // S
        0x20 => 0x07,                                 // D
        0x21 => 0x09,                                 // F
        0x22 => 0x0A,                                 // G
        0x23 => 0x0B,                                 // H
        0x24 => 0x0D,                                 // J
        0x25 => 0x0E,                                 // K
        0x26 => 0x0F,                                 // L
        0x27 => 0x33,                                 // ;
        0x28 => 0x34,                                 // '
        0x29 => 0x35,                                 // `
        0x2A => 0xE1,                                 // Left Shift
        0x2B => 0x31,                                 // backslash
        0x2C => 0x1D,                                 // Z
        0x2D => 0x1B,                                 // X
        0x2E => 0x06,                                 // C
        0x2F => 0x19,                                 // V
        0x30 => 0x05,                                 // B
        0x31 => 0x11,                                 // N
        0x32 => 0x10,                                 // M
        0x33 => 0x36,                                 // ,
        0x34 => 0x37,                                 // .
        0x35 => 0x38,                                 // /
        0x36 => 0xE5,                                 // Right Shift
        0x37 => 0x46,                                 // Print Screen
        0x39 => 0x2C,                                 // Space
        0x3A => 0x39,                                 // Caps Lock
        0x3B..=0x44 => 0x3A + u32::from(code - 0x3B), // F1..F10
        0x45 => 0x48,                                 // Pause / Num Lock fallback
        0x46 => 0x47,                                 // Scroll Lock
        0x47 => 0x5F,                                 // Keypad 7
        0x48 => 0x60,                                 // Keypad 8
        0x49 => 0x61,                                 // Keypad 9
        0x4A => 0x56,                                 // Keypad -
        0x4B => 0x5C,                                 // Keypad 4
        0x4C => 0x5D,                                 // Keypad 5
        0x4D => 0x5E,                                 // Keypad 6
        0x4E => 0x57,                                 // Keypad +
        0x4F => 0x59,                                 // Keypad 1
        0x50 => 0x5A,                                 // Keypad 2
        0x51 => 0x5B,                                 // Keypad 3
        0x52 => 0x62,                                 // Keypad 0
        0x53 => 0x63,                                 // Keypad .
        0x57 => 0x44,                                 // F11
        0x58 => 0x45,                                 // F12
        0x38 => 0xE2,                                 // Left Alt
        _ => return None,
    };
    Some(usage)
}

fn to_proto_modifiers(m: Modifiers) -> ProtoModifiers {
    ProtoModifiers {
        ctrl: m.ctrl,
        alt: m.alt,
        shift: m.shift,
        meta: m.meta,
    }
}

fn to_proto_button(button: rustmote_core::PointerButton) -> ProtoPointerButton {
    match button {
        rustmote_core::PointerButton::Left => ProtoPointerButton::Left,
        rustmote_core::PointerButton::Right => ProtoPointerButton::Right,
        rustmote_core::PointerButton::Middle => ProtoPointerButton::Middle,
        rustmote_core::PointerButton::Back => ProtoPointerButton::Back,
        rustmote_core::PointerButton::Forward => ProtoPointerButton::Forward,
    }
}

fn to_proto_touch_phase(phase: rustmote_core::TouchPhase) -> ProtoTouchPhase {
    match phase {
        rustmote_core::TouchPhase::Down => ProtoTouchPhase::Down,
        rustmote_core::TouchPhase::Move => ProtoTouchPhase::Move,
        rustmote_core::TouchPhase::Up => ProtoTouchPhase::Up,
        rustmote_core::TouchPhase::Cancel => ProtoTouchPhase::Cancel,
    }
}

fn to_proto_ime(event: &CoreImeEvent) -> ProtoImeEvent {
    match event {
        CoreImeEvent::Preedit { text, cursor } => ProtoImeEvent::Preedit {
            text: text.clone(),
            cursor: u32::try_from(*cursor).unwrap_or(u32::MAX),
        },
        CoreImeEvent::Commit { text } => ProtoImeEvent::Commit { text: text.clone() },
        CoreImeEvent::DeleteBackward { count } => ProtoImeEvent::DeleteBackward { count: *count },
        CoreImeEvent::EditorAction(action) => ProtoImeEvent::EditorAction(match action {
            rustmote_core::EditorAction::Enter => ProtoEditorAction::Enter,
            rustmote_core::EditorAction::Tab => ProtoEditorAction::Tab,
            rustmote_core::EditorAction::Done => ProtoEditorAction::Done,
            rustmote_core::EditorAction::Next => ProtoEditorAction::Next,
            rustmote_core::EditorAction::Search => ProtoEditorAction::Search,
            rustmote_core::EditorAction::Send => ProtoEditorAction::Send,
        }),
    }
}

/// Converts captured local input into wire `InputBatch` events.
#[derive(Debug, Default)]
pub struct InputRouter {
    raw_scancode: bool,
    pending: Vec<ProtoInputEvent>,
    /// Scancodes whose press was forwarded and whose key-up is still owed.
    held: BTreeSet<u32>,
}

impl InputRouter {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn raw_scancode(&self) -> bool {
        self.raw_scancode
    }

    pub fn set_raw_scancode(&mut self, enabled: bool) {
        self.raw_scancode = enabled;
    }

    /// Forward synthetic key-ups for every key currently held remotely so
    /// consuming a local hotkey (Ctrl/Alt + digit/arrow) never leaves modifiers
    /// stuck down on the remote host.
    fn release_held(&mut self) -> Vec<ProtoInputEvent> {
        let mut out = Vec::new();
        for scancode in std::mem::take(&mut self.held) {
            if let Some(usage) = set1_to_hid(scancode) {
                out.push(ProtoInputEvent::RawKey {
                    scancode: usage,
                    pressed: false,
                    modifiers: ProtoModifiers::default(),
                });
            }
        }
        out
    }

    /// Route one captured core input event. Returns local viewer commands for
    /// hotkeys (which are not forwarded to the remote host).
    pub fn route(&mut self, event: CoreInputEvent) -> Vec<LocalCommand> {
        let mut commands = Vec::new();
        match event {
            CoreInputEvent::Ime(ime) => {
                if !self.raw_scancode {
                    self.pending.push(ProtoInputEvent::Ime(to_proto_ime(&ime)));
                }
            }
            CoreInputEvent::RawKey {
                scancode,
                pressed,
                modifiers,
            } => {
                if pressed && let Some(command) = classify_local_hotkey(scancode, true, modifiers)
                {
                    commands.push(command);
                    // The hotkey's modifier presses were already forwarded in
                    // earlier batches; synthesize their releases immediately.
                    let released = self.release_held();
                    self.pending.extend(released);
                    return commands;
                }
                let proto_modifiers = to_proto_modifiers(modifiers);
                if !pressed {
                    if !self.held.remove(&scancode) {
                        // Untracked release (local hotkey modifier/digit, or a
                        // key consumed locally): never forward stale ups.
                        return commands;
                    }
                    if let Some(usage) = set1_to_hid(scancode) {
                        self.pending.push(ProtoInputEvent::RawKey {
                            scancode: usage,
                            pressed: false,
                            modifiers: proto_modifiers,
                        });
                    }
                    return commands;
                }
                if let Some(usage) = set1_to_hid(scancode) {
                    self.pending.push(ProtoInputEvent::RawKey {
                        scancode: usage,
                        pressed: true,
                        modifiers: proto_modifiers,
                    });
                    self.held.insert(scancode);
                }
            }
            CoreInputEvent::PointerMoveNormalized { monitor_id, u, v } => {
                let monitor_id = u8::try_from(monitor_id.0).unwrap_or(0);
                self.pending
                    .push(ProtoInputEvent::PointerMoveNormalized { monitor_id, u, v });
            }
            CoreInputEvent::PointerButton { button, pressed } => {
                self.pending.push(ProtoInputEvent::PointerButton {
                    button: to_proto_button(button),
                    pressed,
                });
            }
            CoreInputEvent::Scroll { dx, dy } => {
                self.pending.push(ProtoInputEvent::Scroll { dx, dy });
            }
            CoreInputEvent::Touch {
                id,
                phase,
                monitor_id,
                u,
                v,
            } => {
                self.pending.push(ProtoInputEvent::Touch {
                    id,
                    phase: to_proto_touch_phase(phase),
                    monitor_id: u8::try_from(monitor_id.0).unwrap_or(0),
                    u,
                    v,
                });
            }
        }
        commands
    }

    /// Take everything queued since the last batch.
    pub fn take_batch(&mut self) -> Vec<ProtoInputEvent> {
        std::mem::take(&mut self.pending)
    }
}

/// Normalize a client-area pointer pixel into `[0, 1]` video coordinates.
///
/// The remote viewport sits right of [`SIDEBAR_LOGICAL_WIDTH`] and below
/// [`HEADER_LOGICAL_HEIGHT`] (logical points at 96 DPI), and the video is
/// letterboxed inside that rectangle preserving the source aspect ratio.
/// Returns `None` when the pointer is outside the viewport or no video size is
/// known.
#[must_use]
#[allow(clippy::too_many_arguments)]
pub fn normalize_viewport_point(
    client_w: f32,
    client_h: f32,
    dpi: f32,
    x: f32,
    y: f32,
    src_w: u32,
    src_h: u32,
    footer_logical_height: f32,
) -> Option<(f32, f32)> {
    if client_w <= 0.0
        || client_h <= 0.0
        || !client_w.is_finite()
        || !client_h.is_finite()
        || src_w == 0
        || src_h == 0
    {
        return None;
    }
    let scale = if dpi.is_finite() && dpi > 0.0 {
        dpi / 96.0
    } else {
        1.0
    };
    let viewport_x = SIDEBAR_LOGICAL_WIDTH * scale;
    let viewport_y = HEADER_LOGICAL_HEIGHT * scale;
    let footer = if footer_logical_height.is_finite() && footer_logical_height > 0.0 {
        footer_logical_height * scale
    } else {
        0.0
    };
    let viewport_w = client_w - viewport_x;
    let viewport_h = client_h - viewport_y - footer;
    if viewport_w <= 1.0 || viewport_h <= 1.0 || x < viewport_x || y < viewport_y {
        return None;
    }
    let local_x = x - viewport_x;
    let local_y = y - viewport_y;
    if local_x > viewport_w || local_y > viewport_h {
        return None;
    }
    // Letterboxed video rect inside the viewport.
    let src_aspect = f64::from(src_w) / f64::from(src_h);
    let view_aspect = viewport_w as f64 / viewport_h as f64;
    let (video_w, video_h) = if src_aspect >= view_aspect {
        (viewport_w, (viewport_w as f64 / src_aspect) as f32)
    } else {
        ((viewport_h as f64 * src_aspect) as f32, viewport_h)
    };
    if video_w <= 0.0 || video_h <= 0.0 {
        return None;
    }
    let off_x = (viewport_w - video_w) * 0.5;
    let off_y = (viewport_h - video_h) * 0.5;
    let u = ((local_x - off_x) / video_w).clamp(0.0, 1.0);
    let v = ((local_y - off_y) / video_h).clamp(0.0, 1.0);
    Some((u, v))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mods(ctrl: bool, alt: bool, shift: bool, meta: bool) -> Modifiers {
        Modifiers {
            ctrl,
            alt,
            shift,
            meta,
        }
    }

    #[test]
    fn set1_maps_letters_arrows_and_modifiers_to_hid() {
        assert_eq!(set1_to_hid(0x1E), Some(0x04)); // A
        assert_eq!(set1_to_hid(0x2E), Some(0x06)); // C
        assert_eq!(set1_to_hid(0x2F), Some(0x19)); // V
        assert_eq!(set1_to_hid(0x31), Some(0x11)); // N
        assert_eq!(set1_to_hid(0x01), Some(0x29)); // Esc
        assert_eq!(set1_to_hid(0x39), Some(0x2C)); // Space
        assert_eq!(set1_to_hid(0x100 | 0x4B), Some(0x50)); // Left arrow
        assert_eq!(set1_to_hid(0x100 | 0x48), Some(0x52)); // Up arrow
        assert_eq!(set1_to_hid(0x100 | 0x1D), Some(0xE4)); // Right Ctrl
        assert_eq!(set1_to_hid(0x38), Some(0xE2)); // Left Alt
        assert_eq!(set1_to_hid(0x100 | 0x53), Some(0x4C)); // Delete
        assert_eq!(set1_to_hid(0x44), Some(0x43)); // F10
        assert_eq!(set1_to_hid(0x58), Some(0x45)); // F12
        assert_eq!(set1_to_hid(0x999), None);
    }

    #[test]
    fn local_hotkeys_are_classified_and_never_forwarded() {
        let ctrl_alt = mods(true, true, false, false);
        assert_eq!(
            classify_local_hotkey(0x02, true, ctrl_alt),
            Some(LocalCommand::SelectMonitorIndex(1))
        );
        assert_eq!(
            classify_local_hotkey(0x0A, true, ctrl_alt),
            Some(LocalCommand::SelectMonitorIndex(9))
        );
        assert_eq!(
            classify_local_hotkey(0x100 | 0x4B, true, ctrl_alt),
            Some(LocalCommand::MonitorPrev)
        );
        assert_eq!(
            classify_local_hotkey(0x100 | 0x4D, true, ctrl_alt),
            Some(LocalCommand::MonitorNext)
        );
        assert_eq!(
            classify_local_hotkey(0x20, true, mods(true, true, true, false)),
            Some(LocalCommand::ToggleHud)
        );
        assert_eq!(
            classify_local_hotkey(0x13, true, mods(true, true, true, false)),
            Some(LocalCommand::ToggleRawScancode)
        );
        assert_eq!(
            classify_local_hotkey(0x46, true, Modifiers::default()),
            Some(LocalCommand::ToggleRawScancode)
        );
        // Key-up is never a command.
        assert_eq!(classify_local_hotkey(0x02, false, ctrl_alt), None);

        let mut router = InputRouter::new();
        let cmds = router.route(CoreInputEvent::RawKey {
            scancode: 0x02,
            pressed: true,
            modifiers: ctrl_alt,
        });
        assert_eq!(cmds, vec![LocalCommand::SelectMonitorIndex(1)]);
        assert!(router.take_batch().is_empty());
    }

    #[test]
    fn normal_mode_forwards_ime_and_shortcuts_without_collision() {
        let mut router = InputRouter::new();
        // EVKey-style Vietnamese sequence.
        let events = router.route(CoreInputEvent::Ime(CoreImeEvent::Commit {
            text: "Tiếng".to_string(),
        }));
        assert!(events.is_empty());
        router.route(CoreInputEvent::Ime(CoreImeEvent::DeleteBackward {
            count: 3,
        }));
        router.route(CoreInputEvent::Ime(CoreImeEvent::Commit {
            text: "ếng ".to_string(),
        }));
        // Ctrl+C shortcut travels as HID C with ctrl held.
        router.route(CoreInputEvent::RawKey {
            scancode: 0x2E,
            pressed: true,
            modifiers: mods(true, false, false, false),
        });
        // Alt+Left travels as HID Left with alt held.
        router.route(CoreInputEvent::RawKey {
            scancode: 0x100 | 0x4B,
            pressed: true,
            modifiers: mods(false, true, false, false),
        });
        let batch = router.take_batch();
        assert_eq!(batch.len(), 5);
        assert_eq!(
            batch[0],
            ProtoInputEvent::Ime(ProtoImeEvent::Commit {
                text: "Tiếng".into()
            })
        );
        assert_eq!(
            batch[1],
            ProtoInputEvent::Ime(ProtoImeEvent::DeleteBackward { count: 3 })
        );
        assert_eq!(
            batch[3],
            ProtoInputEvent::RawKey {
                scancode: 0x06,
                pressed: true,
                modifiers: ProtoModifiers {
                    ctrl: true,
                    ..Default::default()
                }
            }
        );
        let ProtoInputEvent::RawKey {
            scancode,
            modifiers,
            ..
        } = batch[4]
        else {
            panic!("expected RawKey");
        };
        assert_eq!(scancode, 0x50);
        assert!(modifiers.alt);
    }

    #[test]
    fn raw_scancode_mode_forwards_keys_and_suppresses_ime() {
        let mut router = InputRouter::new();
        router.set_raw_scancode(true);
        router.route(CoreInputEvent::Ime(CoreImeEvent::Commit {
            text: "ă".into(),
        }));
        router.route(CoreInputEvent::RawKey {
            scancode: 0x1E,
            pressed: true,
            modifiers: mods(false, false, false, false),
        });
        router.route(CoreInputEvent::RawKey {
            scancode: 0x1E,
            pressed: false,
            modifiers: mods(false, false, false, false),
        });
        let batch = router.take_batch();
        assert_eq!(batch.len(), 2, "IME commit must be suppressed in raw mode");
        assert!(matches!(
            &batch[0],
            ProtoInputEvent::RawKey {
                scancode: 0x04,
                pressed: true,
                ..
            }
        ));
        assert!(matches!(
            &batch[1],
            ProtoInputEvent::RawKey {
                scancode: 0x04,
                pressed: false,
                ..
            }
        ));
    }

    #[test]
    fn local_hotkey_releases_previously_forwarded_modifiers() {
        let mut router = InputRouter::new();
        // Ctrl went down first and was forwarded to the remote host.
        router.route(CoreInputEvent::RawKey {
            scancode: 0x1D,
            pressed: true,
            modifiers: mods(true, false, false, false),
        });
        let first = router.take_batch();
        assert_eq!(first.len(), 1);

        // Ctrl+Alt+1 is a local monitor hotkey: it must not forward '1' and
        // must synthesize the release for the already-forwarded Ctrl.
        let commands = router.route(CoreInputEvent::RawKey {
            scancode: 0x02,
            pressed: true,
            modifiers: mods(true, true, false, false),
        });
        assert_eq!(commands, vec![LocalCommand::SelectMonitorIndex(1)]);
        let released = router.take_batch();
        assert_eq!(
            released,
            vec![ProtoInputEvent::RawKey {
                scancode: 0xE0,
                pressed: false,
                modifiers: ProtoModifiers::default(),
            }]
        );

        // Late physical key-up for the consumed modifier is not forwarded again.
        router.route(CoreInputEvent::RawKey {
            scancode: 0x1D,
            pressed: false,
            modifiers: mods(false, false, false, false),
        });
        assert!(router.take_batch().is_empty());
    }

    #[test]
    fn pointer_normalization_respects_sidebar_header_and_letterbox() {
        // 1400x800 client at 100%: viewport is (360, header)..(1400, 800).
        // 16:9 source letterboxes at width 1040 => height 585, so the vertical
        // bars are (748 - 585) / 2 = 81.5pt each.
        let header = HEADER_LOGICAL_HEIGHT;
        let bars = (800.0 - header - 1040.0 * 9.0 / 16.0) / 2.0;
        let (u, v) = normalize_viewport_point(
            1400.0,
            800.0,
            96.0,
            360.0,
            header + bars,
            1920,
            1080,
            0.0,
        )
        .expect("inside video");
        assert!(u.abs() < 1e-4, "left edge u={u}");
        assert!(v.abs() < 1e-4, "top edge v={v}");
        let (u, v) = normalize_viewport_point(
            1400.0,
            800.0,
            96.0,
            1400.0,
            800.0 - bars,
            1920,
            1080,
            0.0,
        )
        .expect("inside video");
        assert!((u - 1.0).abs() < 1e-4, "right edge u={u}");
        assert!((v - 1.0).abs() < 1e-4, "bottom edge v={v}");

        // Sidebar and header are outside the remote viewport.
        assert!(
            normalize_viewport_point(1400.0, 800.0, 96.0, 100.0, 400.0, 1920, 1080, 0.0)
                .is_none()
        );
        assert!(
            normalize_viewport_point(1400.0, 800.0, 96.0, 800.0, 20.0, 1920, 1080, 0.0)
                .is_none()
        );
        // Header band: the spec puts it at 52pt, so a point 0.5pt above the
        // bottom edge is still outside the video and below it is inside.
        assert!(normalize_viewport_point(1400.0, 800.0, 96.0, 800.0, 20.0, 1920, 1080, 0.0).is_none());
        assert!(
            normalize_viewport_point(
                1400.0,
                800.0,
                96.0,
                800.0,
                HEADER_LOGICAL_HEIGHT - 0.5,
                1920,
                1080,
                0.0,
            )
            .is_none(),
            "the header band must not receive remote pointer events"
        );
        assert!(
            normalize_viewport_point(
                1400.0,
                800.0,
                96.0,
                800.0,
                HEADER_LOGICAL_HEIGHT + 0.5,
                1920,
                1080,
                0.0,
            )
            .is_some(),
            "the first point below the header is inside the video"
        );

        // Unknown video size or degenerate window.
        assert!(normalize_viewport_point(1400.0, 800.0, 96.0, 800.0, 400.0, 0, 0, 0.0).is_none());
        assert!(normalize_viewport_point(0.0, 0.0, 96.0, 0.0, 0.0, 1920, 1080, 0.0).is_none());

        // 150% DPI scales the sidebar/header.
        let scaled_header = HEADER_LOGICAL_HEIGHT * 1.5;
        let scaled_bars = (1300.0 - scaled_header - 1460.0 * 9.0 / 16.0) / 2.0;
        let (u, _) = normalize_viewport_point(
            2000.0,
            1300.0,
            144.0,
            540.0,
            scaled_header + scaled_bars,
            1920,
            1080,
            0.0,
        )
        .expect("inside at 150%");
        assert!(u.abs() < 1e-4);
        assert!(
            normalize_viewport_point(
                2000.0,
                1300.0,
                144.0,
                800.0,
                scaled_header - 0.5,
                1920,
                1080,
                0.0,
            )
            .is_none(),
            "the 150% DPI header band must stay outside the viewport"
        );
    }

    #[test]
    fn pointer_normalization_subtracts_hud_aware_footer() {
        // HUD hidden footer = FOOTER_BASE_LOGICAL_HEIGHT (64 logical points).
        // The footer strip itself is outside the viewport; the image area ends
        // above it.
        let footer = viewport_footer_height(false);
        assert!(footer > 0.0);
        let inside_image = HEADER_LOGICAL_HEIGHT + (800.0 - HEADER_LOGICAL_HEIGHT - footer);
        assert!(
            normalize_viewport_point(
                1400.0,
                800.0,
                96.0,
                800.0,
                inside_image - 0.5,
                1920,
                1080,
                footer,
            )
            .is_some()
        );
        assert!(
            normalize_viewport_point(
                1400.0,
                800.0,
                96.0,
                800.0,
                inside_image + 1.0,
                1920,
                1080,
                footer,
            )
            .is_none(),
            "points in the footer must not map into video space"
        );

        // Toggling the HUD grows the footer and shifts the bottom edge up.
        let hud_footer = viewport_footer_height(true);
        assert!(hud_footer > footer);
        assert!(
            normalize_viewport_point(1400.0, 800.0, 96.0, 800.0, 800.0 - footer - 1.0, 1920, 1080, hud_footer)
                .is_none()
        );
    }

    #[test]
    fn pointer_events_route_to_wire_events() {
        let mut router = InputRouter::new();
        router.route(CoreInputEvent::PointerMoveNormalized {
            monitor_id: rustmote_core::MonitorId(2),
            u: 0.25,
            v: 0.75,
        });
        router.route(CoreInputEvent::PointerButton {
            button: rustmote_core::PointerButton::Left,
            pressed: true,
        });
        router.route(CoreInputEvent::Scroll { dx: 0.0, dy: -1.0 });
        let batch = router.take_batch();
        assert_eq!(
            batch[0],
            ProtoInputEvent::PointerMoveNormalized {
                monitor_id: 2,
                u: 0.25,
                v: 0.75
            }
        );
        assert_eq!(
            batch[1],
            ProtoInputEvent::PointerButton {
                button: ProtoPointerButton::Left,
                pressed: true
            }
        );
        assert_eq!(batch[2], ProtoInputEvent::Scroll { dx: 0.0, dy: -1.0 });
    }
}
