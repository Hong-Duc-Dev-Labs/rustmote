---
phase: 4
title: "Phase 4: Windows Input Injection, Mixed-DPI Coordinate Mapping & Vietnamese IME"
status: pending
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
- [ ] Implement mixed-DPI multi-monitor coordinate mapping (`coords.rs`) + 6 topology unit tests
- [ ] Implement `SendInput(KEYEVENTF_UNICODE)` injector with UTF-16 surrogate pairs and `RUSTMOTE_INJECT_TAG`
- [ ] Verify Vietnamese sentence `"Tiếng Việt có dấu ă â đ ê ô ơ ư"` with live EVKey/UniKey active on Windows 11
- [ ] Implement Raw Scancode mode (`KEYEVENTF_SCANCODE` + `EXTENDEDKEY`) + stuck-key auto-release guard
- [ ] Implement pointer/scroll injection and loop-free UTF-8 clipboard sync gated by `PERM_CLIPBOARD`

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
