//! Canonical USB HID keyboard usage -> Win32 PS/2 Set-1 scan-code mapping,
//! raw scancode injection and the stuck-key guard.
//!
//! `InputEvent::RawKey.scancode` carries the numeric USB HID Usage Page 0x07
//! keyboard/keypad usage id (matching the canonical DOM `code` set). Each
//! mapped usage emits `KEYEVENTF_SCANCODE`, plus `KEYEVENTF_EXTENDEDKEY` for
//! right modifiers, navigation cluster keys, arrows, Win keys and other `E0`
//! prefixed keys.

use std::collections::{BTreeMap, BTreeSet};

use rustmote_core::Modifiers;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, KEYEVENTF_EXTENDEDKEY, KEYEVENTF_KEYUP, KEYEVENTF_SCANCODE, VIRTUAL_KEY,
};

/// USB HID keyboard usage ids (Usage Page 0x07) referenced by unit tests.
#[cfg(test)]
pub(crate) mod hid {
    pub const A: u32 = 0x04;
    pub const C: u32 = 0x06;
    pub const V: u32 = 0x19;
    pub const Z: u32 = 0x1D;
    pub const ONE: u32 = 0x1E;
    pub const ZERO: u32 = 0x27;
    pub const ENTER: u32 = 0x28;
    pub const ESCAPE: u32 = 0x29;
    pub const BACKSPACE: u32 = 0x2A;
    pub const TAB: u32 = 0x2B;
    pub const SPACE: u32 = 0x2C;
    pub const F1: u32 = 0x3A;
    pub const F11: u32 = 0x44;
    pub const F12: u32 = 0x45;
    pub const PRINT_SCREEN: u32 = 0x46;
    pub const PAUSE: u32 = 0x48;
    pub const INSERT: u32 = 0x49;
    pub const HOME: u32 = 0x4A;
    pub const DELETE: u32 = 0x4C;
    pub const END: u32 = 0x4D;
    pub const PAGE_DOWN: u32 = 0x4E;
    pub const ARROW_LEFT: u32 = 0x50;
    pub const ARROW_UP: u32 = 0x52;
    pub const NUM_LOCK: u32 = 0x53;
    pub const APPLICATION: u32 = 0x65;
    pub const F24: u32 = 0x73;
    pub const MUTE: u32 = 0x7F;
    pub const VOLUME_UP: u32 = 0x80;
    pub const VOLUME_DOWN: u32 = 0x81;
    pub const LEFT_CTRL: u32 = 0xE0;
    pub const LEFT_SHIFT: u32 = 0xE1;
    pub const LEFT_ALT: u32 = 0xE2;
    pub const LEFT_GUI: u32 = 0xE3;
    pub const RIGHT_CTRL: u32 = 0xE4;
    pub const RIGHT_SHIFT: u32 = 0xE5;
    pub const RIGHT_ALT: u32 = 0xE6;
    pub const RIGHT_GUI: u32 = 0xE7;
}

/// Win32 PS/2 Set-1 scan code plus whether `KEYEVENTF_EXTENDEDKEY` is required.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Scancode {
    pub code: u16,
    pub extended: bool,
}

const fn plain(code: u16) -> Option<Scancode> {
    Some(Scancode {
        code,
        extended: false,
    })
}

const fn extended(code: u16) -> Option<Scancode> {
    Some(Scancode {
        code,
        extended: true,
    })
}

/// Map a USB HID keyboard usage id (page 0x07) to a Win32 Set-1 scan code.
///
/// `Pause` requires the `E1 1D 45` prefix sequence that a single
/// `KEYEVENTF_SCANCODE` record cannot express, so it is intentionally unmapped.
#[must_use]
pub fn hid_to_scancode(usage: u32) -> Option<Scancode> {
    const LETTERS: [u16; 26] = [
        0x1E, 0x30, 0x2E, 0x20, 0x12, 0x21, 0x22, 0x23, 0x17, 0x24, 0x25, 0x26, 0x32, 0x31, 0x18,
        0x19, 0x10, 0x13, 0x1F, 0x14, 0x16, 0x2F, 0x11, 0x2D, 0x15, 0x2C,
    ];
    const DIGITS: [u16; 10] = [0x02, 0x03, 0x04, 0x05, 0x06, 0x07, 0x08, 0x09, 0x0A, 0x0B];
    const F1_TO_F10: [u16; 10] = [0x3B, 0x3C, 0x3D, 0x3E, 0x3F, 0x40, 0x41, 0x42, 0x43, 0x44];
    const F13_TO_F24: [u16; 12] = [
        0x64, 0x65, 0x66, 0x67, 0x68, 0x69, 0x6A, 0x6B, 0x6C, 0x6D, 0x6E, 0x76,
    ];
    const KEYPAD_1_TO_9: [u16; 9] = [0x4F, 0x50, 0x51, 0x4B, 0x4C, 0x4D, 0x47, 0x48, 0x49];

    match usage {
        0x04..=0x1D => plain(LETTERS[(usage - 0x04) as usize]),
        0x1E..=0x27 => plain(DIGITS[(usage - 0x1E) as usize]),
        0x28 => plain(0x1C), // Enter
        0x29 => plain(0x01), // Escape
        0x2A => plain(0x0E), // Backspace
        0x2B => plain(0x0F), // Tab
        0x2C => plain(0x39), // Space
        0x2D => plain(0x0C), // - _
        0x2E => plain(0x0D), // = +
        0x2F => plain(0x1A), // [ {
        0x30 => plain(0x1B), // ] }
        0x31 => plain(0x2B), // \ |
        0x32 => plain(0x2B), // Non-US # ~ (ISO key at the US backslash position)
        0x33 => plain(0x27), // ; :
        0x34 => plain(0x28), // ' "
        0x35 => plain(0x29), // ` ~
        0x36 => plain(0x33), // , <
        0x37 => plain(0x34), // . >
        0x38 => plain(0x35), // / ?
        0x39 => plain(0x3A), // Caps Lock
        0x3A..=0x43 => plain(F1_TO_F10[(usage - 0x3A) as usize]),
        0x44 => plain(0x57),    // F11
        0x45 => plain(0x58),    // F12
        0x46 => extended(0x37), // Print Screen
        0x47 => plain(0x46),    // Scroll Lock
        0x48 => None,           // Pause needs the E1 prefix sequence
        0x49 => extended(0x52), // Insert
        0x4A => extended(0x47), // Home
        0x4B => extended(0x49), // Page Up
        0x4C => extended(0x53), // Delete
        0x4D => extended(0x4F), // End
        0x4E => extended(0x51), // Page Down
        0x4F => extended(0x4D), // Arrow Right
        0x50 => extended(0x4B), // Arrow Left
        0x51 => extended(0x50), // Arrow Down
        0x52 => extended(0x48), // Arrow Up
        0x53 => extended(0x45), // Num Lock (E0 45; non-extended 0x45 is Pause)
        0x54 => extended(0x35), // Keypad /
        0x55 => plain(0x37),    // Keypad *
        0x56 => plain(0x4A),    // Keypad -
        0x57 => plain(0x4E),    // Keypad +
        0x58 => extended(0x1C), // Keypad Enter
        0x59..=0x61 => plain(KEYPAD_1_TO_9[(usage - 0x59) as usize]),
        0x62 => plain(0x52),    // Keypad 0
        0x63 => plain(0x53),    // Keypad .
        0x64 => plain(0x56),    // Non-US \ |
        0x65 => extended(0x5D), // Application / Menu
        0x67 => plain(0x59),    // Keypad =
        0x68..=0x73 => plain(F13_TO_F24[(usage - 0x68) as usize]),
        0x7F => extended(0x20), // Mute
        0x80 => extended(0x30), // Volume Up
        0x81 => extended(0x2E), // Volume Down
        0xE0 => plain(0x1D),    // Left Ctrl
        0xE1 => plain(0x2A),    // Left Shift
        0xE2 => plain(0x38),    // Left Alt
        0xE3 => extended(0x5B), // Left GUI / Win
        0xE4 => extended(0x1D), // Right Ctrl
        0xE5 => plain(0x36),    // Right Shift
        0xE6 => extended(0x38), // Right Alt / AltGr
        0xE7 => extended(0x5C), // Right GUI / Win
        _ => None,
    }
}

/// True for HID modifier usages `0xE0..=0xE7`.
#[must_use]
pub const fn is_modifier_usage(usage: u16) -> bool {
    usage >= 0xE0 && usage <= 0xE7
}

/// True for keys that normally produce text in a host IME buffer.
/// Raw printable keys are ignored in `InputMode::UnicodeIme` unless a
/// shortcut modifier (Ctrl/Alt/Win) is held.
#[must_use]
pub const fn is_printable_usage(usage: u16) -> bool {
    // Exclude Enter (0x28), Escape (0x29), Backspace (0x2A), Tab (0x2B),
    // NumLock (0x53) and Keypad Enter (0x58).
    (usage >= 0x04 && usage <= 0x27)
        || (usage >= 0x2C && usage <= 0x38)
        || (usage >= 0x54 && usage <= 0x57)
        || (usage >= 0x59 && usage <= 0x64)
        || usage == 0x67 // Keypad =
}

/// Build one `KEYEVENTF_SCANCODE` record tagged with `RUSTMOTE_INJECT_TAG`.
#[must_use]
pub fn scancode_input(scan: Scancode, key_up: bool) -> INPUT {
    let mut flags = KEYEVENTF_SCANCODE;
    if scan.extended {
        flags |= KEYEVENTF_EXTENDEDKEY;
    }
    if key_up {
        flags |= KEYEVENTF_KEYUP;
    }
    crate::input::keyboard_input(VIRTUAL_KEY(0), scan.code, flags)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct PressedKey {
    usage: u16,
    scan: Scancode,
}

/// Tracks keys physically held down on the host and guarantees their release.
///
/// Modifier usages may be explicitly pressed by the client or auto-held to
/// satisfy a `Modifiers` shortcut on a non-modifier key (e.g. `Ctrl+C` with
/// `modifiers.ctrl = true`). Auto-held modifiers use refcounts so releasing
/// one shortcut key never lifts a modifier still needed by another held key.
#[derive(Debug, Default, Clone)]
pub struct PressedKeyGuard {
    pressed: Vec<PressedKey>,
    explicit_mods: BTreeSet<u16>,
    auto_mod_refs: BTreeMap<u16, u32>,
    key_auto_mods: BTreeMap<u16, Vec<u16>>,
}

impl PressedKeyGuard {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn pressed_count(&self) -> usize {
        self.pressed.len()
    }

    #[must_use]
    pub fn is_pressed(&self, usage: u16) -> bool {
        self.pressed.iter().any(|key| key.usage == usage)
    }

    /// True when any Ctrl, Alt/AltGr or Win modifier (left or right, explicit
    /// or auto-held) is currently down.
    #[must_use]
    pub fn has_shortcut_modifier(&self) -> bool {
        // Left/right Ctrl, Alt/AltGr and Win usages.
        [0xE0u16, 0xE4, 0xE2, 0xE6, 0xE3, 0xE7]
            .into_iter()
            .any(|usage| self.is_pressed(usage))
    }

    fn press_usage(&mut self, usage: u16, scan: Scancode, out: &mut Vec<INPUT>) {
        if self.is_pressed(usage) {
            return;
        }
        self.pressed.push(PressedKey { usage, scan });
        out.push(scancode_input(scan, false));
    }

    fn release_usage(&mut self, usage: u16, out: &mut Vec<INPUT>) {
        if let Some(index) = self.pressed.iter().position(|key| key.usage == usage) {
            let key = self.pressed.remove(index);
            out.push(scancode_input(key.scan, true));
        }
    }

    /// Handle a key-down event, emitting any auto-pressed modifiers first.
    /// Returns `false` for an unmapped usage.
    pub fn press(&mut self, usage: u16, modifiers: Modifiers, out: &mut Vec<INPUT>) -> bool {
        let Some(scan) = hid_to_scancode(u32::from(usage)) else {
            return false;
        };
        if is_modifier_usage(usage) {
            if self.explicit_mods.insert(usage) {
                self.press_usage(usage, scan, out);
            }
            return true;
        }
        if self.is_pressed(usage) {
            // SendInput does not synthesize hardware typematic repeat; re-emit
            // the key-down record for client-forwarded repeats without
            // duplicating the held entry.
            out.push(scancode_input(scan, false));
            return true;
        }

        let required = [
            (modifiers.ctrl, 0xE0u16, 0xE4u16),
            (modifiers.alt, 0xE2, 0xE6),
            (modifiers.shift, 0xE1, 0xE5),
            (modifiers.meta, 0xE3, 0xE7),
        ];
        let mut auto_mods = Vec::new();
        for (active, left_usage, right_usage) in required {
            if !active
                || self.explicit_mods.contains(&left_usage)
                || self.explicit_mods.contains(&right_usage)
            {
                continue;
            }
            let Some(mod_scan) = hid_to_scancode(u32::from(left_usage)) else {
                continue;
            };
            self.press_usage(left_usage, mod_scan, out);
            *self.auto_mod_refs.entry(left_usage).or_insert(0) += 1;
            auto_mods.push(left_usage);
        }
        self.key_auto_mods.insert(usage, auto_mods);
        self.press_usage(usage, scan, out);
        true
    }

    /// Handle a key-up event, releasing the key and any auto-held modifiers
    /// that no other held key still requires.
    pub fn release(&mut self, usage: u16, out: &mut Vec<INPUT>) -> bool {
        if hid_to_scancode(u32::from(usage)).is_none() {
            return false;
        }
        if is_modifier_usage(usage) {
            self.explicit_mods.remove(&usage);
            if self.auto_mod_refs.get(&usage).copied().unwrap_or(0) == 0 {
                self.release_usage(usage, out);
            }
            return true;
        }
        self.release_usage(usage, out);
        if let Some(auto_mods) = self.key_auto_mods.remove(&usage) {
            for mod_usage in auto_mods.into_iter().rev() {
                let release_mod = match self.auto_mod_refs.get_mut(&mod_usage) {
                    Some(refs) => {
                        *refs = refs.saturating_sub(1);
                        *refs == 0
                    }
                    None => false,
                };
                if release_mod {
                    self.auto_mod_refs.remove(&mod_usage);
                    if !self.explicit_mods.contains(&mod_usage) {
                        self.release_usage(mod_usage, out);
                    }
                }
            }
        }
        true
    }

    /// Emit `KEYEVENTF_KEYUP` for every held key in reverse press order and
    /// clear all guard state. Returns the number of key-up records emitted.
    pub fn release_all(&mut self, out: &mut Vec<INPUT>) -> usize {
        let count = self.pressed.len();
        for key in self.pressed.iter().rev() {
            out.push(scancode_input(key.scan, true));
        }
        self.pressed.clear();
        self.explicit_mods.clear();
        self.auto_mod_refs.clear();
        self.key_auto_mods.clear();
        count
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::UI::Input::KeyboardAndMouse::KEYBDINPUT;

    fn key(input: &INPUT) -> KEYBDINPUT {
        assert_eq!(
            input.r#type,
            windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD
        );
        // SAFETY: keyboard records are constructed as INPUT_0 { ki }.
        unsafe { input.Anonymous.ki }
    }

    fn is_down(input: &INPUT) -> bool {
        !key(input).dwFlags.contains(KEYEVENTF_KEYUP)
    }

    #[test]
    fn hid_table_maps_letters_digits_navigation_modifiers_and_media() {
        assert_eq!(
            hid_to_scancode(hid::A),
            Some(Scancode {
                code: 0x1E,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::Z),
            Some(Scancode {
                code: 0x2C,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::ONE),
            Some(Scancode {
                code: 0x02,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::ZERO),
            Some(Scancode {
                code: 0x0B,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::ENTER),
            Some(Scancode {
                code: 0x1C,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::ESCAPE),
            Some(Scancode {
                code: 0x01,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::BACKSPACE),
            Some(Scancode {
                code: 0x0E,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::TAB),
            Some(Scancode {
                code: 0x0F,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::SPACE),
            Some(Scancode {
                code: 0x39,
                extended: false
            })
        );

        assert_eq!(
            hid_to_scancode(hid::ARROW_LEFT),
            Some(Scancode {
                code: 0x4B,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::ARROW_UP),
            Some(Scancode {
                code: 0x48,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::DELETE),
            Some(Scancode {
                code: 0x53,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::HOME),
            Some(Scancode {
                code: 0x47,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::PAGE_DOWN),
            Some(Scancode {
                code: 0x51,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::INSERT),
            Some(Scancode {
                code: 0x52,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::END),
            Some(Scancode {
                code: 0x4F,
                extended: true
            })
        );

        assert_eq!(
            hid_to_scancode(hid::F1),
            Some(Scancode {
                code: 0x3B,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::F11),
            Some(Scancode {
                code: 0x57,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::F12),
            Some(Scancode {
                code: 0x58,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::F24),
            Some(Scancode {
                code: 0x76,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::PRINT_SCREEN),
            Some(Scancode {
                code: 0x37,
                extended: true
            })
        );
        assert_eq!(hid_to_scancode(hid::PAUSE), None);
        assert_eq!(
            hid_to_scancode(hid::NUM_LOCK),
            Some(Scancode {
                code: 0x45,
                extended: true
            })
        );

        assert_eq!(
            hid_to_scancode(hid::LEFT_CTRL),
            Some(Scancode {
                code: 0x1D,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::LEFT_SHIFT),
            Some(Scancode {
                code: 0x2A,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::LEFT_ALT),
            Some(Scancode {
                code: 0x38,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::LEFT_GUI),
            Some(Scancode {
                code: 0x5B,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::RIGHT_CTRL),
            Some(Scancode {
                code: 0x1D,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::RIGHT_SHIFT),
            Some(Scancode {
                code: 0x36,
                extended: false
            })
        );
        assert_eq!(
            hid_to_scancode(hid::RIGHT_ALT),
            Some(Scancode {
                code: 0x38,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::RIGHT_GUI),
            Some(Scancode {
                code: 0x5C,
                extended: true
            })
        );

        assert_eq!(
            hid_to_scancode(0x54),
            Some(Scancode {
                code: 0x35,
                extended: true
            })
        ); // KP /
        assert_eq!(
            hid_to_scancode(0x58),
            Some(Scancode {
                code: 0x1C,
                extended: true
            })
        ); // KP Enter
        assert_eq!(
            hid_to_scancode(0x62),
            Some(Scancode {
                code: 0x52,
                extended: false
            })
        ); // KP 0
        assert_eq!(
            hid_to_scancode(hid::APPLICATION),
            Some(Scancode {
                code: 0x5D,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::MUTE),
            Some(Scancode {
                code: 0x20,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::VOLUME_UP),
            Some(Scancode {
                code: 0x30,
                extended: true
            })
        );
        assert_eq!(
            hid_to_scancode(hid::VOLUME_DOWN),
            Some(Scancode {
                code: 0x2E,
                extended: true
            })
        );
        assert_eq!(hid_to_scancode(0xFFFF), None);
    }

    #[test]
    fn scancode_input_sets_extended_keyup_and_multimedia_tags() {
        let down = scancode_input(
            Scancode {
                code: 0x4B,
                extended: true,
            },
            false,
        );
        let key_down = key(&down);
        assert_eq!(key_down.wScan, 0x4B);
        assert_eq!(key_down.wVk, VIRTUAL_KEY(0));
        assert!(key_down.dwFlags.contains(KEYEVENTF_SCANCODE));
        assert!(key_down.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(!key_down.dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(key_down.dwExtraInfo, crate::input::RUSTMOTE_INJECT_TAG);

        let up = scancode_input(
            Scancode {
                code: 0x1D,
                extended: true,
            },
            true,
        );
        let key_up = key(&up);
        assert_eq!(
            key_up.dwFlags,
            KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY | KEYEVENTF_KEYUP
        );
        assert_eq!(key_up.dwExtraInfo, crate::input::RUSTMOTE_INJECT_TAG);
    }

    #[test]
    fn is_modifier_and_printable_classification() {
        assert!(is_modifier_usage(0xE0));
        assert!(is_modifier_usage(0xE7));
        assert!(!is_modifier_usage(0xDF));
        assert!(is_printable_usage(0x04));
        assert!(is_printable_usage(0x2C));
        assert!(is_printable_usage(0x38));
        assert!(is_printable_usage(0x63));
        assert!(is_printable_usage(0x67), "Keypad = is printable");
        assert!(!is_printable_usage(hid::ESCAPE as u16));
        assert!(!is_printable_usage(hid::DELETE as u16));
        assert!(!is_printable_usage(hid::LEFT_CTRL as u16));
        assert!(!is_printable_usage(hid::F1 as u16));
    }

    #[test]
    fn num_lock_emits_extended_scancode_flags() {
        let scan = hid_to_scancode(hid::NUM_LOCK).unwrap();
        assert_eq!(
            scan,
            Scancode {
                code: 0x45,
                extended: true
            }
        );
        let input = scancode_input(scan, false);
        let ki = key(&input);
        assert_eq!(ki.wScan, 0x45);
        assert_eq!(ki.dwFlags, KEYEVENTF_SCANCODE | KEYEVENTF_EXTENDEDKEY);
        assert_eq!(ki.dwExtraInfo, crate::input::RUSTMOTE_INJECT_TAG);
    }

    #[test]
    fn held_key_repeat_reemits_keydown_without_duplicating_state() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        assert!(guard.press(hid::BACKSPACE as u16, Modifiers::default(), &mut out));
        assert_eq!(out.len(), 1);
        assert!(is_down(&out[0]));
        assert_eq!(guard.pressed_count(), 1);

        out.clear();
        assert!(guard.press(hid::BACKSPACE as u16, Modifiers::default(), &mut out));
        assert_eq!(out.len(), 1);
        let repeat = key(&out[0]);
        assert_eq!(repeat.wScan, 0x0E);
        assert!(!repeat.dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(guard.pressed_count(), 1);

        out.clear();
        assert!(guard.release(hid::BACKSPACE as u16, &mut out));
        assert_eq!(out.len(), 1);
        assert!(key(&out[0]).dwFlags.contains(KEYEVENTF_KEYUP));
        assert_eq!(guard.pressed_count(), 0);
    }

    #[test]
    fn right_modifiers_suppress_left_auto_modifiers_for_every_pair() {
        let cases = [
            (
                hid::RIGHT_CTRL,
                Modifiers {
                    ctrl: true,
                    ..Modifiers::default()
                },
            ),
            (
                hid::RIGHT_ALT,
                Modifiers {
                    alt: true,
                    ..Modifiers::default()
                },
            ),
            (
                hid::RIGHT_SHIFT,
                Modifiers {
                    shift: true,
                    ..Modifiers::default()
                },
            ),
            (
                hid::RIGHT_GUI,
                Modifiers {
                    meta: true,
                    ..Modifiers::default()
                },
            ),
        ];
        for (right_modifier, modifiers) in cases {
            let mut guard = PressedKeyGuard::new();
            let mut out = Vec::new();
            assert!(guard.press(right_modifier as u16, Modifiers::default(), &mut out));
            assert_eq!(out.len(), 1);
            let right_scan = key(&out[0]).wScan;

            out.clear();
            assert!(guard.press(hid::C as u16, modifiers, &mut out));
            assert_eq!(
                out.len(),
                1,
                "no left auto modifier for right modifier {right_modifier:#x}"
            );
            assert_eq!(key(&out[0]).wScan, 0x2E);
            assert!(is_down(&out[0]));

            out.clear();
            assert!(guard.release(hid::C as u16, &mut out));
            assert_eq!(out.len(), 1);
            assert_eq!(key(&out[0]).wScan, 0x2E);

            out.clear();
            assert!(guard.release(right_modifier as u16, &mut out));
            assert_eq!(out.len(), 1);
            assert_eq!(key(&out[0]).wScan, right_scan);
            assert!(!is_down(&out[0]));
            assert_eq!(guard.pressed_count(), 0);
        }
    }

    #[test]
    fn has_shortcut_modifier_tracks_explicit_left_and_right_modifiers() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        assert!(!guard.has_shortcut_modifier());
        for usage in [
            hid::LEFT_CTRL,
            hid::RIGHT_CTRL,
            hid::LEFT_ALT,
            hid::RIGHT_ALT,
            hid::LEFT_GUI,
            hid::RIGHT_GUI,
        ] {
            assert!(guard.press(usage as u16, Modifiers::default(), &mut out));
            assert!(
                guard.has_shortcut_modifier(),
                "modifier {usage:#x} must count as shortcut"
            );
            out.clear();
            assert!(guard.release(usage as u16, &mut out));
            assert!(!guard.has_shortcut_modifier());
            assert_eq!(guard.pressed_count(), 0);
        }
        // Shift is not a shortcut modifier for Unicode IME filtering.
        assert!(guard.press(hid::LEFT_SHIFT as u16, Modifiers::default(), &mut out));
        assert!(!guard.has_shortcut_modifier());
    }

    #[test]
    fn auto_modifies_ctrl_for_shortcut_and_releases_it_after_key_up() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        assert!(guard.press(
            hid::C as u16,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &mut out
        ));
        assert_eq!(out.len(), 2);
        let ctrl_down = key(&out[0]);
        assert_eq!(ctrl_down.wScan, 0x1D);
        assert!(!ctrl_down.dwFlags.contains(KEYEVENTF_EXTENDEDKEY));
        assert!(is_down(&out[0]));
        let c_down = key(&out[1]);
        assert_eq!(c_down.wScan, 0x2E);
        assert!(is_down(&out[1]));
        assert_eq!(guard.pressed_count(), 2);

        out.clear();
        assert!(guard.release(hid::C as u16, &mut out));
        assert_eq!(out.len(), 2);
        assert_eq!(key(&out[0]).wScan, 0x2E);
        assert!(!is_down(&out[0]));
        assert_eq!(key(&out[1]).wScan, 0x1D);
        assert!(!is_down(&out[1]));
        assert_eq!(guard.pressed_count(), 0);
    }

    #[test]
    fn shared_auto_modifier_stays_down_until_last_key_releases() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        let ctrl = Modifiers {
            ctrl: true,
            ..Modifiers::default()
        };
        guard.press(hid::C as u16, ctrl, &mut out);
        guard.press(hid::V as u16, ctrl, &mut out);
        assert_eq!(out.len(), 3); // Ctrl down, C down, V down (no duplicate Ctrl)
        assert_eq!(guard.pressed_count(), 3);

        out.clear();
        guard.release(hid::C as u16, &mut out);
        assert_eq!(out.len(), 1); // Only C up; Ctrl still needed by V.
        assert_eq!(key(&out[0]).wScan, 0x2E);

        out.clear();
        guard.release(hid::V as u16, &mut out);
        assert_eq!(out.len(), 2); // V up, then Ctrl up.
        assert_eq!(key(&out[0]).wScan, 0x2F);
        assert_eq!(key(&out[1]).wScan, 0x1D);
        assert_eq!(guard.pressed_count(), 0);
    }

    #[test]
    fn explicit_modifier_is_not_double_pressed_or_released_early() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        assert!(guard.press(hid::LEFT_CTRL as u16, Modifiers::default(), &mut out));
        assert_eq!(out.len(), 1);
        assert_eq!(key(&out[0]).wScan, 0x1D);
        assert!(is_down(&out[0]));

        out.clear();
        guard.press(
            hid::C as u16,
            Modifiers {
                ctrl: true,
                ..Modifiers::default()
            },
            &mut out,
        );
        assert_eq!(out.len(), 1); // Only C down; Ctrl is already explicitly held.
        assert_eq!(key(&out[0]).wScan, 0x2E);

        out.clear();
        guard.release(hid::C as u16, &mut out);
        assert_eq!(out.len(), 1); // Only C up; explicit Ctrl stays down.
        assert_eq!(key(&out[0]).wScan, 0x2E);
        assert!(guard.is_pressed(hid::LEFT_CTRL as u16));

        out.clear();
        guard.release(hid::LEFT_CTRL as u16, &mut out);
        assert_eq!(out.len(), 1);
        assert_eq!(key(&out[0]).wScan, 0x1D);
        assert!(!is_down(&out[0]));
        assert_eq!(guard.pressed_count(), 0);
    }

    #[test]
    fn release_all_unwinds_ctrl_and_shift_in_reverse_order_and_is_idempotent() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        guard.press(hid::LEFT_CTRL as u16, Modifiers::default(), &mut out);
        guard.press(hid::LEFT_SHIFT as u16, Modifiers::default(), &mut out);
        assert_eq!(out.len(), 2);

        out.clear();
        assert_eq!(guard.release_all(&mut out), 2);
        assert_eq!(out.len(), 2);
        let first = key(&out[0]);
        let second = key(&out[1]);
        assert_eq!(first.wScan, 0x2A); // Shift up first (last pressed).
        assert_eq!(second.wScan, 0x1D);
        for input in &out {
            let ki = key(input);
            assert!(ki.dwFlags.contains(KEYEVENTF_KEYUP));
            assert!(ki.dwFlags.contains(KEYEVENTF_SCANCODE));
            assert_eq!(ki.dwExtraInfo, crate::input::RUSTMOTE_INJECT_TAG);
        }
        assert_eq!(guard.pressed_count(), 0);

        out.clear();
        assert_eq!(guard.release_all(&mut out), 0);
        assert!(out.is_empty());
    }

    #[test]
    fn release_all_releases_auto_modifiers_and_keys() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        guard.press(
            hid::V as u16,
            Modifiers {
                ctrl: true,
                shift: true,
                ..Modifiers::default()
            },
            &mut out,
        );
        assert_eq!(out.len(), 3); // Ctrl, Shift, V
        out.clear();
        assert_eq!(guard.release_all(&mut out), 3);
        assert_eq!(out.len(), 3);
        // Reverse order: V (0x2F), Shift (0x2A), Ctrl (0x1D).
        let scans: Vec<u16> = out.iter().map(|i| key(i).wScan).collect();
        assert_eq!(scans, vec![0x2F, 0x2A, 0x1D]);
        assert_eq!(guard.pressed_count(), 0);
        assert!(guard.explicit_mods.is_empty());
        assert!(guard.auto_mod_refs.is_empty());
        assert!(guard.key_auto_mods.is_empty());
    }

    #[test]
    fn unknown_usage_is_ignored() {
        let mut guard = PressedKeyGuard::new();
        let mut out = Vec::new();
        assert!(!guard.press(0xFFFF, Modifiers::default(), &mut out));
        assert!(!guard.release(0xFFFF, &mut out));
        assert!(out.is_empty());
    }
}
