# Rustmote v1 — Manual Interactive QA Checklist

The automated suites cover everything that can run without human consent or
hardware installation (see [v1-verification-report.md](v1-verification-report.md)).
Three checks need human hands: live third-party Windows IMEs, the optional
SudoVDA driver installed with UAC, and Android consent taps on the phone.

Complete these on a machine with the release artifacts:

- Windows 10/11 x64, interactive desktop, GPU with hardware H.264 MFT.
- Android 14–16 phone (`SM-G977N`, Android 16, `arm64-v8a` for v1).
- Release artifacts built with `pwsh ./scripts/package-release.ps1`.

---

## 1. Live EVKey / UniKey Desktop Typing Matrix

**Why manual:** EVKey and UniKey are third-party keyboard hooks on the live
desktop; automated tests only exercise the synthetic `InputController` and a
test-owned `EDIT` window.

**Prepare**
1. Install EVKey (Telex ON) or UniKey on Windows; keep it running.
2. Launch Host mode in `rustmote.exe`; pair the Android app (QR or 6-digit PIN)
   and grant at least `VIEW_SCREEN`, `CONTROL_INPUT`, `CLIPBOARD`.
3. Open Notepad, Chrome, VS Code, and Zalo PC (at least Notepad + one browser
   or editor).
4. On Android, connect as Viewer and select the Windows monitor.

**Android → Windows, Local IME + Unicode Commit**
- Type exactly: `Tiếng Việt có dấu ă â đ ê ô ơ ư`
  - Expected in every target app: the exact string, no duplicated/dropped
    diacritics, no menu shortcuts triggered while typing Vietnamese.
- Press Backspace twice, then type `abc`, then type uppercase
  `Ă Â Đ Ê Ô Ơ Ư` (use Shift or Caps Lock as appropriate).
  - Expected: backspace deletes the correct code points; uppercase diacritics
    render exactly.
- Type `🚀` (emoji keyboard).
  - Expected: single rocket emoji (UTF-16 surrogate pair), not two replacement
    glyphs.
- Repeat quickly for ~30 seconds in Chrome and VS Code; EVKey must not insert
  raw scan-code garbage or swallow characters.

**Android → Windows, Raw Scancode mode**
1. Toggle Raw Scancode mode in the viewer controls.
2. Verify each of: `Ctrl+C`, `Ctrl+V`, `Alt+Tab`, `Win+D`, `Esc`, Arrow keys.
   - Expected: native shortcut behavior; `Alt+Tab`/`Win+D` are not stuck.
3. Hold `Ctrl+Shift` on Android, then force disconnect (airplane mode or
   close the session) while keys are held.
   - Expected: Windows has zero stuck modifiers (`GetAsyncKeyState` or just
     typing/clicking normally); host releases held keys on disconnect.

**Windows → Android (Pure App, no ADB, `RustmoteImeService`)**
1. On Windows, connect to the Android host (first enable the Rustmote Virtual
   IME on the phone, see item 3).
2. On the phone, focus the target text field and select **Rustmote Virtual
   Keyboard** manually: tap a text field, then tap **Choose keyboard (1-tap
   picker)** in Rustmote's Host screen (or use Android's keyboard switcher).
   Non-system apps cannot force-activate an IME on Android 14–16, so selection
   is always a manual user tap. The "Rustmote Remote Keyboard Active" banner
   confirms the IME is active.
3. With EVKey active on Windows, type the same string plus Backspace,
   uppercase, and `🚀` into **Zalo**, **Chrome**, and **Samsung Notes /
   Editor** on the phone.
   - Expected: exact text in each app. On disconnect Rustmote calls
     `switchToLastInputMethod` to restore the previous keyboard; if an OEM
     skin does not switch back, tap the keyboard banner to restore it.

**Pass:** all strings/shortcuts match, emoji is a single glyph, zero stuck keys,
previous Android keyboard restores on disconnect.

---

## 2. SudoVDA One-Time UAC Install + Crash-Kill Teardown Test

**Why manual:** installing the optional SudoVDA driver needs an administrator
UAC prompt and a one-time community UMDF certificate trust; Rustmote never
auto-elevates.

**Prepare**
1. Download the official SudoVDA release from the upstream
   `SudoMaker/SudoVDA` releases page (see Host → Extended Display →
   `Install SudoVDA…`).
2. Approve the UAC prompt once to install the driver/certificate (no Windows
   `testsigning` watermark). Reboot if the installer asks.
3. Start `rustmote.exe` as a normal standard user. Confirm Host Settings shows
   the SudoVDA status badge as ready (`DriverStatus::Ready`) and
   `CAP_VIRTUAL_DISPLAY` is advertised.

**Attach, stream, rotate**
1. Pair the Android phone, open Extended Display / start a virtual display.
2. Confirm Windows Display Settings shows the new virtual monitor at the
   negotiated even dimensions (portrait 1080×2400 or landscape 2400×1080 for a
   20:9 phone) next to the physical display.
3. Drag Notepad and Chrome onto the virtual (phone) monitor.
4. Rotate the phone portrait ↔ landscape 10 times.
   - Expected: stream renegotiates after the 300 ms debounce, no crashes, odd
     20:9 aspect renders sharply (not stretched), windows stay reachable.
5. Optional fast path: connect the phone via USB tethering (RNDIS
   `192.168.42.x/44.x`); confirm the session prefers the direct USB path and
   falls back gracefully when the cable is unplugged.

**Crash-kill watchdog (critical)**
1. Find the Rustmote process id: `Get-Process rustmote` (or from the window
   title). **Never kill `cargo` by name.**
2. While windows are open on the phone/virtual monitor, run:
   ```powershell
   Stop-Process -Id <rustmote_pid> -Force
   ```
3. Start a stopwatch.
   - Expected within **≤ 5 s**: SudoVDA's ~3 s driver watchdog unplugs the
     virtual display; Windows DWM moves every window back to the surviving
     physical monitor(s). Verify Display Settings no longer lists the virtual
     monitor and no window is stranded off-screen.
4. Relaunch `rustmote.exe`; confirm the startup orphan sweep removes any stale
   virtual display.

**Graceful + absent driver**
- Use the emergency `Remove Virtual Displays` button and normal disconnect;
  both must remove the virtual monitor immediately.
- On a host without SudoVDA installed, normal remote desktop still works and
  Extended Display shows guided driver setup instead of crashing.

**Pass:** virtual monitor attaches, 10 rotations are clean, hard kill removes
it in ≤ 5 s with zero stranded windows, and the non-VDD fallback is clean.

---

## 3. Manual Android MediaProjection / Accessibility / IME Consent Tap

**Why manual:** Android 14–16 requires an in-person MediaProjection consent
dialog, Accessibility settings toggle, notification permission, and IME
selection. Automated checks only query `adb devices`/properties read-only and
never tap or start activities.

**Prepare**
1. Install the release APK:
   ```powershell
   adb install -r dist/rustmote-android-arm64-v8a-v0.1.0.apk
   ```
   (or sideload the APK from the GitHub release; allow install from the file
   manager when prompted).
2. Open **Rustmote** on `SM-G977N` (Android 16).
3. Grant the **Notifications** permission when asked.
4. Enable the **Rustmote Accessibility Service** in Android Settings →
   Accessibility (system settings page; confirm the guided two-tap unlock if
   Restricted Settings appears for sideloaded APKs).
5. Enable **Rustmote Virtual IME** in Settings → System → Languages & input →
   On-screen keyboard → Manage on-screen keyboards. Keep the previous keyboard
   selected as the default until you need to type from Windows.
6. Return to Rustmote and choose **Host mode**. The Host screen should show
   "Rustmote Virtual Keyboard: Enabled (not selected — use Choose keyboard)".

**Consent and control**
1. From Windows `rustmote.exe`, pair (QR or PIN) and connect to the phone.
2. Tap **Start screen sharing** on the phone when prompted; approve Android's
   system **MediaProjection** consent dialog.
   - Expected: foreground notification appears, the phone screen reaches
     Windows, and the host advertises `CAP_SCREEN_HOST`.
3. Control the phone from Windows: tap, drag, scroll, Back/Home/Recents.
   - Expected: gestures land under the finger (check all four corners and
     center); no permission errors.
4. Type from Windows into the phone (Chrome address bar + Samsung Notes):
   - On the phone, focus the text field and manually select **Rustmote Virtual
     Keyboard** via **Choose keyboard (1-tap picker)** in the Rustmote Host
     screen (or Android's keyboard switcher). Android does not let a
     non-system app switch the IME programmatically, so this tap is required.
   - Expected: the "Rustmote Remote Keyboard Active" banner appears, and
     Vietnamese text and `🚀` land correctly in the focused app.
5. Disconnect from Windows.
   - Expected: MediaProjection stops, notification clears, and Rustmote calls
     `switchToLastInputMethod` to restore the previous Android keyboard (tap
     the banner to switch back if the OEM skin does not); reconnecting asks
     for consent again (no silent background capture).

**Pass:** consent dialogs appear as required, screen sharing and touch/nav
work, virtual IME types cleanly after manual selection and restores the
previous keyboard on disconnect.

---

## Optional: Glass-to-Glass Latency Camera Measurement

The automated benchmark measures internal stages only (capture, encode, QUIC
loopback RTT, reassembly, decode, GPU present). To measure real glass-to-glass:

1. Run `cargo run --release -p rustmote-bench-latency -- --seconds 30 --report dist/bench-camera.json`
   (or run the GUI normally) so the top-most `FRAME nnnnnn / T+nnnnnn ms`
   counter + timestamp barcode window is visible on the host display and is
   captured into the stream.
2. Use a high-speed camera (≥ 240 fps) to record the host screen and the
   viewer screen side by side at 1920×1080@60.
3. For LAN (Wi-Fi/USB RNDIS): compute p95 glass-to-glass. Target **< 40 ms**.
4. For regional WAN: repeat over a real mobile 4G/5G or remote route
   (30–50 ms RTT); target p95 **< 100 ms** with no permanent freeze at 5%
   packet loss.
5. Record the p50/p95/p99 values and network path in the QA log.
