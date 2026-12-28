//! Loop-free UTF-8 clipboard synchronization for Windows.
//!
//! A hidden message-only window registers with `AddClipboardFormatListener`
//! and drains `WM_CLIPBOARDUPDATE` on a dedicated thread. Text is capped at
//! [`MAX_CLIPBOARD_BYTES`] and hashed with BLAKE3 so a remote `ClipboardText`
//! written by the host does not echo back as a local change (and duplicate
//! local copies are suppressed).

use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, Receiver, SyncSender};
use std::thread::{self, JoinHandle};

use rustmote_proto::MAX_CLIPBOARD_BYTES;
use windows::core::{PCWSTR, w};
use windows::Win32::Foundation::{
    GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalUnlock};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PostMessageW, RegisterClassExW, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLIPBOARDUPDATE, WM_CLOSE, WNDCLASSEXW,
};

use crate::error::HostError;

/// BLAKE3 hash of a clipboard payload, domain-separated from cursor/other hashes.
#[must_use]
pub fn hash_clipboard_text(text: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rustmote-clipboard-v1");
    hasher.update(text.as_bytes());
    *hasher.finalize().as_bytes()
}

/// Reject UTF-8 clipboard payloads above [`MAX_CLIPBOARD_BYTES`].
pub fn check_clipboard_size(text: &str) -> Result<(), HostError> {
    if text.len() > MAX_CLIPBOARD_BYTES {
        Err(HostError::Clipboard(format!(
            "clipboard text is {} bytes; limit is {MAX_CLIPBOARD_BYTES}",
            text.len()
        )))
    } else {
        Ok(())
    }
}

/// Tracks the last clipboard hash so remote writes do not echo back.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct EchoGuard {
    last_hash: Option<[u8; 32]>,
}

impl EchoGuard {
    #[must_use]
    pub fn last_hash(&self) -> Option<[u8; 32]> {
        self.last_hash
    }

    /// Record a hash before writing remote text so the resulting listener event is dropped.
    pub fn mark_hash(&mut self, hash: [u8; 32]) {
        self.last_hash = Some(hash);
    }

    /// Roll back a mark if the clipboard write failed.
    pub fn release_hash(&mut self, hash: [u8; 32]) {
        if self.last_hash == Some(hash) {
            self.last_hash = None;
        }
    }

    /// Return `true` when a local clipboard change is new and should be sent to the peer.
    pub fn accept_local(&mut self, text: &str) -> bool {
        let hash = hash_clipboard_text(text);
        if self.last_hash == Some(hash) {
            false
        } else {
            self.last_hash = Some(hash);
            true
        }
    }

    pub fn clear(&mut self) {
        self.last_hash = None;
    }
}

/// Read UTF-16 clipboard text as valid UTF-8 (returns `None` for empty, non-text,
/// invalid UTF-16 or payloads larger than [`MAX_CLIPBOARD_BYTES`]).
pub fn read_clipboard_text(owner: Option<HWND>) -> Result<Option<String>, HostError> {
    unsafe {
        OpenClipboard(owner)?;
        let result = (|| -> Result<Option<String>, HostError> {
            let Ok(handle) = GetClipboardData(u32::from(CF_UNICODETEXT.0)) else {
                return Ok(None);
            };
            if handle.0.is_null() {
                return Ok(None);
            }
            let hglobal = HGLOBAL(handle.0);
            let ptr = GlobalLock(hglobal).cast::<u16>();
            if ptr.is_null() {
                return Err(HostError::Clipboard(
                    "GlobalLock failed while reading clipboard text".into(),
                ));
            }
            let mut units = Vec::new();
            let mut truncated = false;
            let mut index = 0usize;
            loop {
                // Cap reads at MAX_CLIPBOARD_BYTES + 1 UTF-16 units: ASCII is the
                // worst case (1 UTF-8 byte per UTF-16 unit), so longer payloads
                // cannot fit the wire cap anyway.
                let unit = *ptr.add(index);
                if unit == 0 {
                    break;
                }
                if index == MAX_CLIPBOARD_BYTES {
                    truncated = true;
                    break;
                }
                units.push(unit);
                index += 1;
            }
            let _ = GlobalUnlock(hglobal);
            if truncated {
                return Ok(None);
            }
            let text = match String::from_utf16(&units) {
                Ok(text) => text,
                Err(_) => return Ok(None),
            };
            if text.len() > MAX_CLIPBOARD_BYTES {
                return Ok(None);
            }
            Ok(Some(text))
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Write UTF-8 text to the Windows clipboard as `CF_UNICODETEXT`.
pub fn set_clipboard_text(owner: Option<HWND>, text: &str) -> Result<(), HostError> {
    check_clipboard_size(text)?;
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes = units.len() * size_of::<u16>();
    unsafe {
        OpenClipboard(owner)?;
        let result = (|| -> Result<(), HostError> {
            EmptyClipboard()?;
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, bytes)?;
            let ptr = GlobalLock(hglobal).cast::<u16>();
            if ptr.is_null() {
                let _ = GlobalFree(Some(hglobal));
                return Err(HostError::Clipboard(
                    "GlobalLock failed while writing clipboard text".into(),
                ));
            }
            std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
            if let Err(err) = GlobalUnlock(hglobal) {
                let _ = GlobalFree(Some(hglobal));
                return Err(HostError::Windows(err));
            }
            if let Err(err) = SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hglobal.0))) {
                let _ = GlobalFree(Some(hglobal));
                return Err(HostError::Windows(err));
            }
            // On success the clipboard owns `hglobal`.
            Ok(())
        })();
        let _ = CloseClipboard();
        result
    }
}

/// Dedicated clipboard listener thread backed by a hidden `HWND_MESSAGE` window.
pub struct ClipboardWatcher {
    hwnd: isize,
    changes: Receiver<String>,
    join: Option<JoinHandle<()>>,
}

impl ClipboardWatcher {
    /// Spawn the hidden window thread and wait until `AddClipboardFormatListener` succeeds.
    pub fn start() -> Result<Self, HostError> {
        let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<isize, HostError>>(1);
        let (changes_tx, changes_rx) = mpsc::sync_channel::<String>(8);
        let join = thread::Builder::new()
            .name("rustmote-clipboard".into())
            .spawn(move || run_clipboard_thread(startup_tx, changes_tx))
            .map_err(|err| HostError::Clipboard(format!("clipboard thread spawn failed: {err}")))?;

        match startup_rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                hwnd,
                changes: changes_rx,
                join: Some(join),
            }),
            Ok(Err(err)) => {
                let _ = join.join();
                Err(err)
            }
            Err(_) => {
                let _ = join.join();
                Err(HostError::Clipboard(
                    "clipboard listener thread exited before startup completed".into(),
                ))
            }
        }
    }

    /// Non-blocking receive of the next local clipboard text change.
    #[must_use]
    pub fn try_recv(&self) -> Option<String> {
        self.changes.try_recv().ok()
    }
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        unsafe {
            let _ = PostMessageW(
                Some(HWND(self.hwnd as *mut core::ffi::c_void)),
                WM_CLOSE,
                WPARAM(0),
                LPARAM(0),
            );
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

fn clipboard_class_name() -> Vec<u16> {
    static NEXT_CLASS: AtomicU32 = AtomicU32::new(0);
    let id = NEXT_CLASS.fetch_add(1, Ordering::Relaxed);
    let name = format!("RustmoteClipboardListener_{}_{id}", unsafe {
        GetCurrentProcessId()
    });
    name.encode_utf16().chain(std::iter::once(0)).collect()
}

unsafe extern "system" fn clipboard_wndproc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

fn run_clipboard_thread(startup: SyncSender<Result<isize, HostError>>, changes: SyncSender<String>) {
    unsafe {
        let instance = match GetModuleHandleW(None) {
            Ok(instance) => instance,
            Err(err) => {
                let _ = startup.send(Err(err.into()));
                return;
            }
        };
        let hinstance = HINSTANCE(instance.0);
        let class_name = clipboard_class_name();
        let class = WNDCLASSEXW {
            cbSize: size_of::<WNDCLASSEXW>() as u32,
            lpfnWndProc: Some(clipboard_wndproc),
            hInstance: hinstance,
            lpszClassName: PCWSTR(class_name.as_ptr()),
            ..Default::default()
        };
        if RegisterClassExW(&class) == 0 {
            let _ = startup.send(Err(windows::core::Error::from_thread().into()));
            return;
        }
        let hwnd = match CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()),
            w!("Rustmote clipboard listener"),
            WINDOW_STYLE(0),
            0,
            0,
            0,
            0,
            Some(HWND_MESSAGE),
            None,
            Some(hinstance),
            None,
        ) {
            Ok(hwnd) => hwnd,
            Err(err) => {
                let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
                let _ = startup.send(Err(err.into()));
                return;
            }
        };
        if let Err(err) = AddClipboardFormatListener(hwnd) {
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
            let _ = startup.send(Err(err.into()));
            return;
        }
        if startup.send(Ok(hwnd.0 as isize)).is_err() {
            let _ = RemoveClipboardFormatListener(hwnd);
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
            return;
        }

        let mut msg = MSG::default();
        loop {
            let result = GetMessageW(&mut msg, None, 0, 0);
            if result.0 == 0 || result.0 == -1 {
                break;
            }
            if msg.message == WM_CLOSE {
                break;
            }
            if msg.message == WM_CLIPBOARDUPDATE {
                if let Ok(Some(text)) = read_clipboard_text(None)
                    && text.len() <= MAX_CLIPBOARD_BYTES
                {
                    match changes.try_send(text) {
                        Ok(()) | Err(mpsc::TrySendError::Full(_)) => {}
                        Err(mpsc::TrySendError::Disconnected(_)) => break,
                    }
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
    }
}

/// Loop-free clipboard state shared by one peer session.
#[derive(Default)]
pub struct ClipboardSync {
    echo: EchoGuard,
    watcher: Option<ClipboardWatcher>,
}

impl ClipboardSync {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Start the hidden clipboard listener if it is not already running.
    pub fn start_watcher(&mut self) -> Result<(), HostError> {
        if self.watcher.is_none() {
            self.watcher = Some(ClipboardWatcher::start()?);
        }
        Ok(())
    }

    /// Stop the listener thread (used on disconnect).
    pub fn stop_watcher(&mut self) {
        self.watcher = None;
    }

    /// Apply a remote `ClipboardText` payload locally after validating its size.
    pub fn receive_remote(&mut self, text: &str) -> Result<(), HostError> {
        check_clipboard_size(text)?;
        let hash = hash_clipboard_text(text);
        self.echo.mark_hash(hash);
        if let Err(err) = set_clipboard_text(None, text) {
            self.echo.release_hash(hash);
            return Err(err);
        }
        Ok(())
    }

    /// Drain local clipboard changes and return the first non-echoed text.
    pub fn poll_local(&mut self) -> Option<String> {
        let watcher = self.watcher.as_ref()?;
        loop {
            let text = watcher.try_recv()?;
            if text.len() <= MAX_CLIPBOARD_BYTES && self.echo.accept_local(&text) {
                return Some(text);
            }
        }
    }

    pub fn reset_echo(&mut self) {
        self.echo.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn echo_guard_suppresses_remote_echo_and_dedups_local() {
        let text = "Tiếng Việt có dấu";
        let mut guard = EchoGuard::default();
        let remote_hash = hash_clipboard_text(text);
        guard.mark_hash(remote_hash);
        assert!(!guard.accept_local(text), "remote echo must be suppressed");

        // A failed remote write rolls back its echo mark.
        guard.release_hash(remote_hash);
        assert_eq!(guard.last_hash(), None);

        assert!(guard.accept_local("local change"));
        assert!(!guard.accept_local("local change"), "duplicate copy suppressed");

        // Releasing an unrelated hash leaves the active mark intact.
        guard.mark_hash([7u8; 32]);
        guard.release_hash([8u8; 32]);
        assert_eq!(guard.last_hash(), Some([7u8; 32]));

        guard.clear();
        assert!(guard.accept_local("local change"));
    }

    #[test]
    fn hash_is_deterministic_and_distinguishes_payloads() {
        let a = hash_clipboard_text("same");
        let b = hash_clipboard_text("same");
        let c = hash_clipboard_text("different");
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_ne!(hash_clipboard_text(""), [0u8; 32]);
    }

    #[test]
    fn clipboard_size_limit_is_enforced_in_bytes() {
        let exact = "a".repeat(MAX_CLIPBOARD_BYTES);
        check_clipboard_size(&exact).unwrap();
        let over = format!("{exact}b");
        assert!(matches!(
            check_clipboard_size(&over),
            Err(HostError::Clipboard(_))
        ));
        // Multi-byte UTF-8 counts bytes, not characters.
        let vietnamese = "ệ".repeat(MAX_CLIPBOARD_BYTES / 3 + 1);
        assert!(matches!(
            check_clipboard_size(&vietnamese),
            Err(HostError::Clipboard(_))
        ));
    }

    #[test]
    fn clipboard_watcher_starts_and_stops_cleanly() {
        let watcher = ClipboardWatcher::start().expect("hidden clipboard listener");
        assert!(watcher.try_recv().is_none());
        drop(watcher);
    }

    #[test]
    #[ignore = "live desktop: reads, overwrites and restores the user clipboard"]
    fn live_clipboard_roundtrip_and_listener() {
        let original = read_clipboard_text(None).expect("read initial clipboard");
        let mut sync = ClipboardSync::new();
        sync.start_watcher().expect("start clipboard watcher");
        let marker = format!("rustmote-clipboard-live-{}", std::process::id());
        set_clipboard_text(None, &marker).expect("set marker clipboard text");
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(2);
        let mut received = None;
        while std::time::Instant::now() < deadline {
            if let Some(text) = sync.poll_local() {
                received = Some(text);
                break;
            }
            thread::sleep(std::time::Duration::from_millis(10));
        }
        assert_eq!(received.as_deref(), Some(marker.as_str()));
        if let Some(original) = original {
            let _ = set_clipboard_text(None, &original);
        }
    }
}
