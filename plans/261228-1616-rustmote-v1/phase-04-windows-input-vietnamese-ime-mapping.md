---
phase: 4
title: "Phase 4: Windows Input Injection, Mixed-DPI Coordinate Mapping & Vietnamese IME"
status: completed
priority: P1
effort: "3-4d"
dependencies: [1, 2, 3]
---

# Phase 4: Windows Input Injection, Mixed-DPI Coordinate Mapping & Vietnamese IME

## Goal
Implement precision Windows input injection in `rustmote-win-host` supporting mixed-DPI multi-monitor normalized `[0..1]` pointer mapping, EVKey/UniKey-safe Vietnamese Unicode typing (default Local IME + Unicode Commit), toggleable Raw Scancode mode for shortcuts/gaming/remote-IME, and bidirectional clipboard sync.

## Requirements
- **Mixed-DPI Per-Monitor Normalized Mapping**:
  - Clients transmit `(monitor_id, u ∈ [0.0..1.0], v ∈ [0.0..1.0])` relative to the viewed monitor.
  - Host resolves `monitor_id` against current `DisplayTopology` (physical pixel `RECT` under `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2`), computes exact target desktop pixel `(px, py)`:
    - `px = bounds.left + round(u * (bounds.width - 1))`
    - `py = bounds.top + round(v * (bounds.height - 1))`
  - Converts `(px, py)` to Win32 virtual desktop normalized space `[0..65535]` using `GetSystemMetrics(SM_XVIRTUALSCREEN / SM_YVIRTUALSCREEN / SM_CXVIRTUALSCREEN / SM_CYVIRTUALSCREEN)` and injects via `SendInput` with `MOUSEEVENTF_MOVE | MOUSEEVENTF_ABSOLUTE | MOUSEEVENTF_VIRTUALDESK`.
  - Correctly handles negative coordinates (secondary monitor left/above primary) and mixed DPI (e.g., Primary 150% + Secondary 100% + Extended Mobile 200%).
- **Vietnamese Text Input (Default: Local IME + Unicode Commit)**:
  - Client runs its local IME (Android Gboard/Labankey or remote PC IME) and sends `ImeEvent::Commit { text }` (UTF-8) + `ImeEvent::DeleteBackward { count }`.
  - Host encodes UTF-8 → UTF-16 (`str::encode_utf16()`), emitting paired `KEYEVENTF_UNICODE` (down) + `KEYEVENTF_UNICODE | KEYEVENTF_KEYUP` (up) `INPUT` records in a single atomic `SendInput` batch, properly preserving UTF-16 surrogate pairs (emoji / SMP characters).
  - Tag every injected event with `dwExtraInfo = RUSTMOTE_INJECT_TAG` (`0x52555354_4D4F5445` / truncated to `usize`).
  - **EVKey / UniKey Hook-Collision Mitigation**:
    - Because `KEYEVENTF_UNICODE` synthesizes `VK_PACKET (0xE7)` with `LLKHF_INJECTED` set, standard `WH_KEYBOARD_LL` hooks in EVKey and UniKey normally ignore Unicode packets — **EXCEPT** `VK_BACK` (`DeleteBackward`) or rapid mixed ASCII+Unicode sequences can accidentally mutate EVKey's internal word buffer!
    - **Mitigation & Verification**:
      1. Never mix raw ASCII `wVk` keystrokes with `KEYEVENTF_UNICODE` inside the same `Commit` string — emit ALL printable characters of a `Commit` (including ASCII letters/spaces) via `KEYEVENTF_UNICODE` so EVKey/UniKey never intercept them as Telex/VNI keystrokes.
      2. Test `DeleteBackward` (`VK_BACK`) + subsequent `KEYEVENTF_UNICODE` commit against live **EVKey** and **UniKey** (Telex & VNI enabled) on Windows 11 across Notepad, Chrome, VS Code, and Zalo PC.
      3. Document exact verified behavior and add a toggleable fallback (clipboard-paste commit for apps that drop `VK_PACKET` if any edge-case app is found during testing, only if needed).
- **Toggleable Raw Scancode Mode**:
  - Support `InputMode::RawScancode` (plus always-available modifier shortcuts like `Ctrl+C`, `Ctrl+V`, `Alt+Tab`, `Win`, `Esc`, `F1..F12`, Arrow keys).
  - Map canonical USB HID / DOM keycodes to Win32 hardware scan codes (`KEYEVENTF_SCANCODE`, plus `KEYEVENTF_EXTENDEDKEY` for right-modifiers, arrows, Home/End/PgUp/PgDn/Insert/Delete, Win keys).
  - **Stuck-Key Safety**: track currently pressed keys/modifiers in a `HashSet<u16>` per session; on client disconnect, mode switch, or focus loss, automatically synthesize `KEYEVENTF_KEYUP` for every held key so `Ctrl`/`Alt`/`Shift`/`Win` can never get stuck down.
- **Mouse, Scroll & Touch/Stylus Extensions**:
  - Left/Right/Middle/X1/X2 mouse buttons, smooth vertical & horizontal wheel (`MOUSEEVENTF_WHEEL`, `MOUSEEVENTF_HWHEEL`), relative delta mode (for trackpad/FPS-like drag), and optional Windows `InjectTouchInput` / `InjectSyntheticPointerInput` (`POINTER_TYPE_TOUCH` / `POINTER_TYPE_PEN`) cleanly prepared for Phase 7 Extended Display touch/stylus input.
- **Bidirectional Clipboard Sync**:
  - Monitor Windows clipboard via `AddClipboardFormatListener` on a hidden message-only window (`HWND_MESSAGE`), hash UTF-8 text (BLAKE3) to prevent echo loops, cap payload at 256 KiB, and respect per-peer `PERM_CLIPBOARD` permission.

## Files to Create / Modify
- Create: `crates/rustmote-win-host/src/input/mod.rs`
- Create: `crates/rustmote-win-host/src/input/coords.rs` (mixed-DPI virtual desktop coordinate math + comprehensive unit tests)
- Create: `crates/rustmote-win-host/src/input/unicode_ime.rs` (`SendInput(KEYEVENTF_UNICODE)` + surrogate pairs + `dwExtraInfo` + `DeleteBackward`)
- Create: `crates/rustmote-win-host/src/input/scancode.rs` (canonical keycode → Win32 scancode + extended flags + stuck-key tracker)
- Create: `crates/rustmote-win-host/src/input/pointer.rs` (mouse buttons, wheel, relative move, optional synthetic touch/pen)
- Create: `crates/rustmote-win-host/src/clipboard.rs` (loop-free UTF-8 clipboard listener & setter)
- Modify: `crates/rustmote-win-host/src/lib.rs` (wire input & clipboard handlers behind peer permission checks)

## Implementation Steps
1. **Implement `coords.rs` with unit-tested mixed-DPI math**:
   - Write pure functions converting `(MonitorInfo, VirtualDesktopRect, u, v) -> (abs_x, abs_y)` in `[0..65535]`.
   - Unit-test 6 topologies: single 1080p, dual 1080p side-by-side, negative-left secondary monitor, mixed 4K@150% + 1080p@100%, portrait 20:9 mobile extended monitor right of 1440p primary, and boundary clamping (`u = -0.1`, `u = 1.0`).
2. **Implement `unicode_ime.rs` & EVKey/UniKey verification**:
   - Batch `KEYEVENTF_UNICODE` down+up events for any UTF-8 string (including NFC/NFD Vietnamese diacritics and 4-byte UTF-8 emojis → UTF-16 surrogate pairs) with `dwExtraInfo = RUSTMOTE_INJECT_TAG`.
   - Enforce `PERM_CONTROL_INPUT` before calling `SendInput`.
   - Run manual + automated Notepad/Chrome/VS Code verification with EVKey active (Telex mode ON) typing `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` + backspace edits + emoji `"🚀"`.
3. **Implement `scancode.rs` & Stuck-Key Guard**:
   - Build complete canonical keycode → Win32 PS/2 Set-1 scancode lookup table with `KEYEVENTF_EXTENDEDKEY` flags.
   - Implement `PressedKeyGuard::release_all()` invoked automatically on `Drop`, session disconnect, and mode toggle.
4. **Implement `pointer.rs` & `clipboard.rs`**:
   - Wire absolute/relative mouse, scroll, buttons, and `AddClipboardFormatListener` with BLAKE3 echo-suppression hash.

## Todo
- [x] Implement mixed-DPI multi-monitor coordinate mapping (`coords.rs`) + 6 topology unit tests
- [x] Implement `SendInput(KEYEVENTF_UNICODE)` injector with UTF-16 surrogate pairs and `RUSTMOTE_INJECT_TAG`
- [ ] Verify Vietnamese sentence `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` with live EVKey/UniKey active on Windows 11 (deferred to Phase 8 live matrix: EVKey is not installed on this machine and UniKey is installed but not running; automated Unicode batching is covered and the live desktop smoke test is `#[ignore]`)
- [x] Implement Raw Scancode mode (`KEYEVENTF_SCANCODE` + `EXTENDEDKEY`) + stuck-key auto-release guard
- [x] Implement pointer/scroll injection and loop-free UTF-8 clipboard sync gated by `PERM_CLIPBOARD`

## Verification
- `cargo test -p rustmote-win-host` passes all coordinate-mapping, UTF-16 surrogate-pair batching, scancode table, and stuck-key release unit tests.
- Live Windows 11 test with EVKey active (Vietnamese Telex ON) injects `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` cleanly with 0 mangled diacritics in Notepad, Chrome, and VS Code.
- Disconnect while holding `Ctrl` + `Shift` releases both modifiers immediately (verified via `GetAsyncKeyState`).

## Success Criteria
- Cursor lands within ±1 physical pixel of target across mixed-DPI (150% + 100%) and negative-coordinate multi-monitor setups.
- Vietnamese `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` types cleanly into Windows apps even while local EVKey/UniKey is enabled.
- Raw Scancode mode executes `Ctrl+C`, `Ctrl+V`, `Alt+Tab`, `Win+D`, and arrow keys reliably with zero stuck keys on disconnect.
- Unauthorized peers (`!PERM_CONTROL_INPUT` / `!PERM_CLIPBOARD`) cannot inject input or read/write clipboard.

## Risk Assessment
- **High — UIPI (User Interface Privilege Isolation) blocks `SendInput` into elevated (Administrator) windows**: If the foreground window is an elevated terminal or Task Manager and `rustmote` runs unelevated, `SendInput` silently drops events. *Signal*: `SendInput` returns 0 or foreground window stays unresponsive while elevated. *Mitigation*: Detect foreground elevation mismatch via `OpenProcessToken` / integrity check where permitted and show a subtle HUD indicator ("Target window is elevated — run Rustmote as Admin to control").
- **Medium — EVKey / UniKey intercepting `VK_BACK` or `VK_SPACE` around Unicode commits**: Some Vietnamese IMEs maintain a rolling character buffer triggered by `VK_BACK`. *Mitigation*: Emit spaces via `KEYEVENTF_UNICODE` (not `VK_SPACE`) and verify `VK_BACK` behavior with EVKey/UniKey during Step 2; if EVKey resets/corrupts on `VK_BACK`, document and handle cleanly.
- **Medium — Games/anti-cheat ignoring `KEYEVENTF_UNICODE` or `LLKHF_INJECTED`**: Raw Scancode mode addresses games that ignore `VK_PACKET`; kernel-level anti-cheats that block `LLKHF_INJECTED` are an inherent OS boundary (non-goal to bypass).

## Completion Notes (2026-12-29)

**Status**: Completed.

### Implemented (`crates/rustmote-win-host`)
- **`input/coords.rs`**: `VirtualDesktop::current()` via `GetSystemMetrics(SM_X/Y/CXVIRTUALSCREEN)`, `map_normalized_point()` resolving wire `monitor_id` against `DisplayTopology`, denormalizing physical pixels via core `RectPx::denormalize` (clamped, non-finite safe) and converting to Win32 `[0..65535]` absolute desktop coordinates. DPI scale is intentionally not re-applied: PMv2 topology bounds are already physical pixels. Six topology tests (single 1080p; dual side-by-side; negative-left/negative-y secondary; mixed 4K@150% + 1080p@100% + artificial 200%; portrait 20:9 mobile right of 1440p primary; boundary clamp + unknown monitor) verify round-trip mapping within ±1 px.
- **`input/scancode.rs`**: canonical USB HID page-0x07 usage → PS/2 Set-1 scan code table (letters, digits, punctuation, F1–F12/F13–F24, navigation/arrows, keypad, app/menu, media volume/mute, left/right modifiers with `KEYEVENTF_EXTENDEDKEY`; `Pause` documented unmapped because it needs an `E1` prefix). `PressedKeyGuard` tracks held keys, explicitly held modifiers and refcounted auto-held Ctrl/Alt/Shift/Win modifiers; emits `KEYEVENTF_SCANCODE` records tagged with `dwExtraInfo = RUSTMOTE_INJECT_TAG`; `release_all()` unwinds in reverse press order and is idempotent.
- **`input/unicode_ime.rs`**: `unicode_text_inputs()` batches down+up `KEYEVENTF_UNICODE` records for every UTF-16 code unit (including ASCII and surrogate pairs, exact code-unit order, tagged) so EVKey/UniKey Telex/VNI hooks never see a mixed raw-VK stream. `delete_backward_inputs()` emits tagged `VK_BACK`/scan `0x0E` pairs bounded by `MAX_IME_DELETE`. `editor_action_inputs()` maps Enter/Done/Search/Send → Enter and Tab/Next → Tab scancodes.
- **`input/pointer.rs`**: absolute virtual-desktop mouse move (`MOVE|ABSOLUTE|VIRTUALDESK`), relative delta move, Left/Right/Middle/X1/X2 buttons, `WheelAccumulator` emitting `WHEEL`/`HWHEEL` in 120-unit detents from smooth fractional notches, plus pure `build_touch_contact`/`inject_touch` (`InitializeTouchInjection`/`InjectTouchInput`) and `SyntheticPenInjector` (`CreateSyntheticPointerDevice`/`InjectSyntheticPointerInput`) builders ready for Phase 7. All mouse/keyboard records carry the inject tag.
- **`clipboard.rs`**: hidden `HWND_MESSAGE` listener thread (`AddClipboardFormatListener`) draining `WM_CLIPBOARDUPDATE`, BLAKE3 `EchoGuard` to suppress remote echoes/duplicate local copies, 256 KiB UTF-8 cap (`MAX_CLIPBOARD_BYTES`), UTF-16 clipboard read/write via `CF_UNICODETEXT`, and `ClipboardSync` for per-peer sessions. Live clipboard mutation test is `#[ignore]`; hidden-window start/stop is unit-tested.
- **`input/mod.rs` + `lib.rs`**: `InputController` wires `rustmote_proto::{ControlMsg, InputEvent, ImeEvent}` to `rustmote_core::PeerPermissions`: `InputBatch` requires `CONTROL_INPUT`, `ClipboardText` requires `CLIPBOARD`, `set_permissions` releases held keys/mouse buttons and stops clipboard listening on revocation, `disconnect()` and `Drop` release stuck input, mode toggle releases held keys before switching. `InputMode::UnicodeIme` (default) ignores unmodified printable raw keys but always allows shortcut modifiers and non-printable keys; `InputMode::RawScancode` injects every mapped HID usage. `set_permissions`/`disconnect`/`inject_relative_move`/`start_clipboard_watcher`/`poll_clipboard` form the host integration surface for the future session loop. Testable via `InputSink`; no unit test calls `SendInput`.
- **`tests/live_input.rs`**: one `#[ignore]` live desktop smoke test creates a test-owned `EDIT` window and verifies Vietnamese Unicode commit, DeleteBackward + emoji, Raw Scancode Backspace, and Ctrl+Shift release on disconnect via `GetAsyncKeyState`.

### Verification evidence
- `cargo test --workspace` (plain `cargo`, Windows MSVC): **170 passed, 0 failed, 5 ignored**.
  - `rustmote-win-host` lib: **102 passed, 1 ignored** (1 ignored = live clipboard roundtrip): 57 Phase 4 tests (41 initial input/clipboard tests + 16 review regression tests for 2 Blockers, 6 Majors, 6 Minors) plus previous 45 Phase 3 tests.
  - Ignored: 3 existing `hw_smoke` + 1 `live_input` + 1 live clipboard test.
  - Existing crates: core 13, media 24, proto 12, transport 18, ui-nsh 1.
- `cargo check --workspace --all-targets`: clean exit 0, 0 warnings.
- `cargo clippy -p rustmote-win-host --all-targets`: new Phase 4 files add no warnings; pre-existing warnings remain in other Phase 2–3 files and were not touched.

### Code Review Fixes (2026-12-29)
All findings from `phase4-code-review.md` fixed with targeted regression tests:
- **Blockers**: `GlobalUnlock` returning `FALSE` with `GetLastError() == NO_ERROR` is treated as success (`unlock_global`, tested via real `GMEM_MOVEABLE` write/read roundtrip); `touch_flags` now emits only valid mutually exclusive combinations (`Down = DOWN|INRANGE|INCONTACT`, `Move = UPDATE|INRANGE|INCONTACT`, `Up = UP`, `Cancel = UP|CANCELED`) with exact flag assertions.
- **Majors**: clipboard reads bounded by `GlobalSize` (tested with non-NUL-terminated and oversized blocks); `EchoGuard` uses a bounded pending-remote FIFO + `last_seen` and rejects embedded NULs (tested consecutive remote writes, queued local copy ahead of remote, NUL rejection); right-side modifiers suppress left auto-modifiers and `InputController` checks `has_shortcut_modifier()` for `UnicodeIme` (tested all four modifier pairs + explicit left/right Ctrl controller cases); `inject_events` enforces `MAX_BATCH_EVENTS` and a 4096-record aggregate `INPUT` budget before injection (tested over-limit event count, single 4096 delete, aggregate 4100, exact 4096 boundary, commit amplification); `TouchState` submits all active contacts per frame, reuses last coordinates on `Up`, and `release_all` cancels active contacts (tested multi-contact frame sequence + permission-revoke cancel); Num Lock maps to extended `0x45` (tested).
- **Minors**: held-key repeat re-emits key-down without duplicate state; `VirtualDesktop::to_absolute` uses half-pixel `floor(..., 65536 / span)` with `f64` (tested low-offset exact roundtrip + `i32`-overflow origin); clipboard `OpenClipboard` retries transient `E_ACCESSDENIED`, pending changes evict oldest at 8, watcher drop synchronizes `alive` under mutex before `PostMessage`/destroy; `release_all` restores guard/button/touch/wheel state on injection failure (tested failing sink + retry); Keypad `=` printable; removed redundant `ProtoModifiers` const (inline exhaustive destructuring), `unicode_record_count`, public `to_pixel`, and public `hid` module (now test-only trimmed fixture with no private aliases).

### EVKey / UniKey collision behavior
- `Commit` emits every printable code unit (ASCII letters, spaces, punctuation and Vietnamese precomposed/decomposed characters) via `KEYEVENTF_UNICODE` with `wVk = 0` and `KEYEVENTF_UNICODE` in one `SendInput` batch; Windows delivers these as `VK_PACKET (0xE7)` injected characters that standard `WH_KEYBOARD_LL` Telex/VNI hooks ignore.
- Held tracked modifiers/keys are released at the head of the same batch before a Commit/Delete/EditorAction, preventing suppressible `Ctrl`+character or stuck-modifier collisions.
- `DeleteBackward` intentionally uses `VK_BACK` (scan `0x0E`) because Windows has no Unicode backspace; EVKey/UniKey may still observe `VK_BACK` in their word buffer per the plan's medium risk. The live EVKey/UniKey matrix on Notepad/Chrome/VS Code/Zalo PC was **not** executed on this machine (EVKey absent; UniKey not running/should not be launched without an interactive verification session) and is handed to the Phase 8 live verification matrix. The optional clipboard-paste fallback is not implemented because no app edge case was observed/tested live.

### Known limitations / not exercised live
- Live `SendInput` (including the ignored `live_vietnamese_unicode_and_stuck_key_release`) and live clipboard watcher mutation were not run during automated verification; they are `#[ignore]` and require an interactive desktop session. Unit/integration tests use a recording `InputSink` and never inject keystrokes/clicks into the desktop.
- The hidden clipboard listener's local-change path was not exercised live in this run (only start/stop); ignore test `live_clipboard_roundtrip_and_listener` covers it when run explicitly.
- `InputEvent::Touch` wires normalized topology coords to `InjectTouchInput`; pen injection is exposed via `SyntheticPenInjector` for Phase 7 (no wire pen event exists in the Phase 2 contract).
- Relative pointer movement is exposed as `InputController::inject_relative_move`; the current `rustmote-proto` `InputEvent` schema has no relative-move variant, so it is not reachable via `InputBatch` yet.
- UIPI blocking of elevated target windows is surfaced as a `SendInput` short-count `HostError::Input`; no foreground-elevation HUD detection was added in this phase (Phase 6 UI concern).
- `Pause` key cannot be represented by single-record `KEYEVENTF_SCANCODE` injection (`E1` prefix) and is intentionally unmapped.
