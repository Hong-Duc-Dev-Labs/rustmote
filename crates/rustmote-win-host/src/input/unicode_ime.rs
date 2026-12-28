//! Vietnamese-safe Unicode text injection via `KEYEVENTF_UNICODE`.
//!
//! Every UTF-16 code unit in a `Commit` becomes a key-down/key-up pair with
//! `wVk = 0`, `wScan = code_unit`, `KEYEVENTF_UNICODE` and
//! `dwExtraInfo = RUSTMOTE_INJECT_TAG`. Printable ASCII is sent through the
//! same path (never raw `wVk`), so EVKey/UniKey Telex/VNI hooks never see a
//! mixed ASCII+VK stream to mutate their word buffer. Surrogate pairs are
//! emitted in order as their two code units in the same batch.

use rustmote_proto::control::MAX_IME_DELETE;
use rustmote_proto::EditorAction;
use windows::Win32::UI::Input::KeyboardAndMouse::{
    INPUT, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, KEYEVENTF_UNICODE, VIRTUAL_KEY, VK_BACK,
};

use crate::input::keyboard_input;
use crate::input::scancode::{hid, hid_to_scancode, scancode_input};

/// Number of `INPUT` records a single Unicode commit produces
/// (down + up for every UTF-16 code unit).
#[must_use]
pub fn unicode_record_count(text: &str) -> usize {
    text.encode_utf16().count() * 2
}

/// Build the tagged `KEYEVENTF_UNICODE` down/up records for `text`.
///
/// The entire string belongs in one `SendInput` call so surrogate pairs and
/// Vietnamese diacritic sequences cannot interleave with other injected input.
#[must_use]
pub fn unicode_text_inputs(text: &str) -> Vec<INPUT> {
    let mut inputs = Vec::with_capacity(unicode_record_count(text));
    for unit in text.encode_utf16() {
        inputs.push(keyboard_input(
            VIRTUAL_KEY(0),
            unit,
            KEYEVENTF_UNICODE,
        ));
        inputs.push(keyboard_input(
            VIRTUAL_KEY(0),
            unit,
            KEYEVENTF_UNICODE | KEYEVENTF_KEYUP,
        ));
    }
    inputs
}

/// Build tagged `VK_BACK` down/up pairs for `count` backspaces, bounded by
/// [`MAX_IME_DELETE`].
#[must_use]
pub fn delete_backward_inputs(count: u32) -> Vec<INPUT> {
    let count = count.min(MAX_IME_DELETE) as usize;
    let mut inputs = Vec::with_capacity(count * 2);
    for _ in 0..count {
        inputs.push(keyboard_input(VK_BACK, 0x0E, KEYBD_EVENT_FLAGS(0)));
        inputs.push(keyboard_input(VK_BACK, 0x0E, KEYEVENTF_KEYUP));
    }
    inputs
}

/// Map an Android soft-keyboard editor action to a Windows Enter/Tab scancode pair.
#[must_use]
pub fn editor_action_inputs(action: EditorAction) -> Vec<INPUT> {
    let usage = match action {
        EditorAction::Enter
        | EditorAction::Done
        | EditorAction::Search
        | EditorAction::Send => hid::ENTER,
        EditorAction::Tab | EditorAction::Next => hid::TAB,
    };
    let scan = hid_to_scancode(usage).expect("HID Enter/Tab are mapped");
    vec![scancode_input(scan, false), scancode_input(scan, true)]
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::RUSTMOTE_INJECT_TAG;
    use windows::Win32::UI::Input::KeyboardAndMouse::KEYBDINPUT;

    const SAMPLE: &str = "Tiếng Việt có dấu ă â đ ê ô ơ ư";

    fn key(input: &INPUT) -> KEYBDINPUT {
        assert_eq!(
            input.r#type,
            windows::Win32::UI::Input::KeyboardAndMouse::INPUT_KEYBOARD
        );
        // SAFETY: keyboard records are constructed as INPUT_0 { ki }.
        unsafe { input.Anonymous.ki }
    }

    fn assert_unicode_record(input: &INPUT, unit: u16, key_up: bool) {
        let ki = key(input);
        assert_eq!(ki.wVk, VIRTUAL_KEY(0));
        assert_eq!(ki.wScan, unit);
        assert_eq!(ki.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        assert!(ki.dwFlags.contains(KEYEVENTF_UNICODE));
        let mut expected = KEYEVENTF_UNICODE;
        if key_up {
            expected |= KEYEVENTF_KEYUP;
        }
        assert_eq!(ki.dwFlags, expected);
    }

    #[test]
    fn vietnamese_sentence_emits_only_unicode_pairs_with_tag() {
        let inputs = unicode_text_inputs(SAMPLE);
        let units: Vec<u16> = SAMPLE.encode_utf16().collect();
        assert_eq!(inputs.len(), units.len() * 2);

        for (index, unit) in units.iter().copied().enumerate() {
            assert_unicode_record(&inputs[index * 2], unit, false);
            assert_unicode_record(&inputs[index * 2 + 1], unit, true);
        }
        // ASCII letters and spaces in the sentence also use KEYEVENTF_UNICODE,
        // never raw wVk, so EVKey/UniKey cannot treat them as Telex/VNI input.
        for input in &inputs {
            let ki = key(input);
            assert_eq!(ki.wVk, VIRTUAL_KEY(0));
            assert!(ki.dwFlags.contains(KEYEVENTF_UNICODE));
            assert_eq!(ki.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        }
    }

    #[test]
    fn emoji_surrogate_pair_stays_adjacent_in_batch() {
        let text = "a🚀b";
        let units: Vec<u16> = text.encode_utf16().collect();
        assert_eq!(units, vec![0x0061, 0xD83D, 0xDE80, 0x0062]);

        let inputs = unicode_text_inputs(text);
        assert_eq!(inputs.len(), 8);
        assert_unicode_record(&inputs[0], 0x0061, false);
        assert_unicode_record(&inputs[1], 0x0061, true);
        assert_unicode_record(&inputs[2], 0xD83D, false);
        assert_unicode_record(&inputs[3], 0xD83D, true);
        assert_unicode_record(&inputs[4], 0xDE80, false);
        assert_unicode_record(&inputs[5], 0xDE80, true);
        assert_unicode_record(&inputs[6], 0x0062, false);
        assert_unicode_record(&inputs[7], 0x0062, true);
    }

    #[test]
    fn nfc_and_nfd_diacritics_are_preserved_verbatim() {
        let nfc = "Tiếng Việt";
        let nfd = "Tie\u{0302}\u{0301}ng Vie\u{0323}\u{0302}t";
        assert_ne!(nfc, nfd);

        for text in [nfc, nfd] {
            let units: Vec<u16> = text.encode_utf16().collect();
            let inputs = unicode_text_inputs(text);
            assert_eq!(inputs.len(), units.len() * 2);
            let scanned: Vec<u16> = inputs
                .iter()
                .step_by(2)
                .map(|input| key(input).wScan)
                .collect();
            assert_eq!(scanned, units);
        }
    }

    #[test]
    fn empty_text_produces_no_records() {
        assert!(unicode_text_inputs("").is_empty());
        assert_eq!(unicode_record_count(""), 0);
    }

    #[test]
    fn delete_backward_emits_vk_back_pairs_and_is_bounded() {
        let inputs = delete_backward_inputs(3);
        assert_eq!(inputs.len(), 6);
        for index in (0..inputs.len()).step_by(2) {
            let down = key(&inputs[index]);
            let up = key(&inputs[index + 1]);
            assert_eq!(down.wVk, VK_BACK);
            assert_eq!(down.wScan, 0x0E);
            assert_eq!(down.dwFlags, KEYBD_EVENT_FLAGS(0));
            assert_eq!(down.dwExtraInfo, RUSTMOTE_INJECT_TAG);
            assert_eq!(up.wVk, VK_BACK);
            assert_eq!(up.wScan, 0x0E);
            assert_eq!(up.dwFlags, KEYEVENTF_KEYUP);
            assert_eq!(up.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        }

        let capped = delete_backward_inputs(u32::MAX);
        assert_eq!(capped.len(), MAX_IME_DELETE as usize * 2);
    }

    #[test]
    fn editor_actions_map_to_scancode_enter_or_tab() {
        for (action, expected_scan) in [
            (EditorAction::Enter, 0x1C),
            (EditorAction::Done, 0x1C),
            (EditorAction::Search, 0x1C),
            (EditorAction::Send, 0x1C),
            (EditorAction::Tab, 0x0F),
            (EditorAction::Next, 0x0F),
        ] {
            let inputs = editor_action_inputs(action);
            assert_eq!(inputs.len(), 2);
            let down = key(&inputs[0]);
            let up = key(&inputs[1]);
            assert_eq!(down.wVk, VIRTUAL_KEY(0));
            assert_eq!(down.wScan, expected_scan);
            assert_eq!(
                down.dwFlags,
                windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_SCANCODE
            );
            assert_eq!(up.wScan, expected_scan);
            assert_eq!(
                up.dwFlags,
                windows::Win32::UI::Input::KeyboardAndMouse::KEYEVENTF_SCANCODE
                    | KEYEVENTF_KEYUP
            );
            assert_eq!(down.dwExtraInfo, RUSTMOTE_INJECT_TAG);
            assert_eq!(up.dwExtraInfo, RUSTMOTE_INJECT_TAG);
        }
    }
}
