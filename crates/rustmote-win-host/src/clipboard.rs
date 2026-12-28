//! Loop-free UTF-8 clipboard synchronization for Windows.
//!
//! A hidden message-only window registers with `AddClipboardFormatListener`
//! and drains `WM_CLIPBOARDUPDATE` on a dedicated thread. Text is capped at
//! [`MAX_CLIPBOARD_BYTES`] and hashed with BLAKE3 so a remote `ClipboardText`
//! written by the host does not echo back as a local change (and duplicate
//! local copies are suppressed).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{self, SyncSender};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use rustmote_proto::MAX_CLIPBOARD_BYTES;
use windows::Win32::Foundation::{
    E_ACCESSDENIED, GetLastError, GlobalFree, HANDLE, HGLOBAL, HINSTANCE, HWND, LPARAM, LRESULT,
    NO_ERROR, S_OK, SetLastError, WPARAM,
};
use windows::Win32::System::DataExchange::{
    AddClipboardFormatListener, CloseClipboard, EmptyClipboard, GetClipboardData, OpenClipboard,
    RemoveClipboardFormatListener, SetClipboardData,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Memory::{
    GMEM_MOVEABLE, GlobalAlloc, GlobalLock, GlobalSize, GlobalUnlock,
};
use windows::Win32::System::Ole::CF_UNICODETEXT;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, HWND_MESSAGE,
    MSG, PostMessageW, RegisterClassExW, TranslateMessage, UnregisterClassW, WINDOW_EX_STYLE,
    WINDOW_STYLE, WM_CLIPBOARDUPDATE, WM_CLOSE, WNDCLASSEXW,
};
use windows::core::{PCWSTR, w};

use crate::error::HostError;

const MAX_PENDING_ECHO_HASHES: usize = 32;
const MAX_PENDING_CLIPBOARD_CHANGES: usize = 8;
const OPEN_CLIPBOARD_ATTEMPTS: u8 = 4;
const OPEN_CLIPBOARD_RETRY_DELAY: Duration = Duration::from_millis(5);

/// BLAKE3 hash of a clipboard payload, domain-separated from cursor/other hashes.
#[must_use]
pub fn hash_clipboard_text(text: &str) -> [u8; 32] {
    let mut hasher = blake3::Hasher::new();
    hasher.update(b"rustmote-clipboard-v1");
    hasher.update(text.as_bytes());
    *hasher.finalize().as_bytes()
}

/// Reject UTF-8 clipboard payloads above [`MAX_CLIPBOARD_BYTES`] or containing
/// an embedded NUL (which `CF_UNICODETEXT` cannot round-trip faithfully).
pub fn check_clipboard_size(text: &str) -> Result<(), HostError> {
    if text.contains('\0') {
        return Err(HostError::Clipboard(
            "clipboard text contains embedded NUL".into(),
        ));
    }
    if text.len() > MAX_CLIPBOARD_BYTES {
        Err(HostError::Clipboard(format!(
            "clipboard text is {} bytes; limit is {MAX_CLIPBOARD_BYTES}",
            text.len()
        )))
    } else {
        Ok(())
    }
}

/// Tracks pending remote hashes so asynchronous `WM_CLIPBOARDUPDATE` events
/// from remote writes do not echo back as local copies.
///
/// Multiple remote writes may land before the listener thread is drained, and
/// an older local copy may already be queued ahead of a remote write. Pending
/// remote hashes are therefore kept in bounded FIFO order rather than in a
/// single slot; a matching clipboard event drains the matched hash and any
/// older pending writes it superseded.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct EchoGuard {
    pending_remote: VecDeque<[u8; 32]>,
    last_seen: Option<[u8; 32]>,
}

impl EchoGuard {
    /// Record a hash before writing remote text so the resulting listener event is dropped.
    pub fn mark_hash(&mut self, hash: [u8; 32]) {
        if self.pending_remote.contains(&hash) {
            return;
        }
        if self.pending_remote.len() >= MAX_PENDING_ECHO_HASHES {
            self.pending_remote.pop_front();
        }
        self.pending_remote.push_back(hash);
    }

    /// Roll back a mark if the clipboard write failed.
    pub fn release_hash(&mut self, hash: [u8; 32]) {
        if let Some(index) = self
            .pending_remote
            .iter()
            .rposition(|pending| *pending == hash)
        {
            self.pending_remote.remove(index);
        }
    }

    /// Return `true` when a local clipboard change is new and should be sent to the peer.
    pub fn accept_local(&mut self, text: &str) -> bool {
        let hash = hash_clipboard_text(text);
        if let Some(index) = self
            .pending_remote
            .iter()
            .position(|pending| *pending == hash)
        {
            self.pending_remote.drain(..=index);
            self.last_seen = Some(hash);
            return false;
        }
        if self.last_seen == Some(hash) {
            return false;
        }
        self.last_seen = Some(hash);
        true
    }

    pub fn clear(&mut self) {
        self.pending_remote.clear();
        self.last_seen = None;
    }
}

/// Open the clipboard with a short bounded retry on transient access denial
/// (another application briefly owning the clipboard after a change event).
fn open_clipboard(owner: Option<HWND>) -> Result<(), HostError> {
    let mut attempt = 0u8;
    loop {
        match unsafe { OpenClipboard(owner) } {
            Ok(()) => return Ok(()),
            Err(err) if attempt + 1 < OPEN_CLIPBOARD_ATTEMPTS && err.code() == E_ACCESSDENIED => {
                attempt += 1;
                thread::sleep(OPEN_CLIPBOARD_RETRY_DELAY);
            }
            Err(err) => return Err(err.into()),
        }
    }
}

/// Unlock a `GMEM_MOVEABLE` block.
///
/// Win32 `GlobalUnlock` returns `FALSE` with `GetLastError() == NO_ERROR` when
/// the lock count reaches zero (the normal success case). The `windows` crate
/// maps that `FALSE` to `Err`, so only a non-`NO_ERROR` last error is a real
/// failure.
unsafe fn unlock_global(hglobal: HGLOBAL) -> Result<(), HostError> {
    unsafe { SetLastError(NO_ERROR) };
    match unsafe { GlobalUnlock(hglobal) } {
        Ok(()) => Ok(()),
        Err(err) => {
            if err.code() == S_OK || unsafe { GetLastError() } == NO_ERROR {
                Ok(())
            } else {
                Err(HostError::Windows(err))
            }
        }
    }
}

/// Allocate and populate a `GMEM_MOVEABLE` NUL-terminated UTF-16 block.
unsafe fn write_utf16_hglobal(text: &str) -> Result<HGLOBAL, HostError> {
    let mut units: Vec<u16> = text.encode_utf16().collect();
    units.push(0);
    let bytes = units.len() * size_of::<u16>();
    let hglobal = unsafe { GlobalAlloc(GMEM_MOVEABLE, bytes)? };
    let ptr = unsafe { GlobalLock(hglobal) }.cast::<u16>();
    if ptr.is_null() {
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err(HostError::Clipboard(
            "GlobalLock failed while writing clipboard text".into(),
        ));
    }
    unsafe {
        std::ptr::copy_nonoverlapping(units.as_ptr(), ptr, units.len());
    }
    if let Err(err) = unsafe { unlock_global(hglobal) } {
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }
        return Err(err);
    }
    Ok(hglobal)
}

/// Read a `CF_UNICODETEXT` global block bounded by its actual `GlobalSize`.
unsafe fn read_hglobal_utf16(hglobal: HGLOBAL) -> Result<Option<String>, HostError> {
    let block_bytes = unsafe { GlobalSize(hglobal) };
    if block_bytes < size_of::<u16>() {
        return Ok(None);
    }
    let ptr = unsafe { GlobalLock(hglobal) }.cast::<u16>();
    if ptr.is_null() {
        return Err(HostError::Clipboard(
            "GlobalLock failed while reading clipboard text".into(),
        ));
    }
    let result = unsafe {
        let max_units = (block_bytes / size_of::<u16>()).min(MAX_CLIPBOARD_BYTES + 1);
        let mut units = Vec::new();
        let mut terminated = false;
        for index in 0..max_units {
            let unit = ptr.add(index).read();
            if unit == 0 {
                terminated = true;
                break;
            }
            units.push(unit);
        }
        if !terminated || units.len() > MAX_CLIPBOARD_BYTES {
            Ok(None)
        } else {
            match String::from_utf16(&units) {
                Ok(text) if text.len() <= MAX_CLIPBOARD_BYTES => Ok(Some(text)),
                _ => Ok(None),
            }
        }
    };
    let _ = unsafe { unlock_global(hglobal) };
    result
}

/// Read UTF-16 clipboard text as valid UTF-8 (returns `None` for empty, non-text,
/// invalid UTF-16 or payloads larger than [`MAX_CLIPBOARD_BYTES`]).
pub fn read_clipboard_text(owner: Option<HWND>) -> Result<Option<String>, HostError> {
    open_clipboard(owner)?;
    let result = (|| -> Result<Option<String>, HostError> {
        let Ok(handle) = (unsafe { GetClipboardData(u32::from(CF_UNICODETEXT.0)) }) else {
            return Ok(None);
        };
        if handle.0.is_null() {
            return Ok(None);
        }
        unsafe { read_hglobal_utf16(HGLOBAL(handle.0)) }
    })();
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

/// Write UTF-8 text to the Windows clipboard as `CF_UNICODETEXT`.
pub fn set_clipboard_text(owner: Option<HWND>, text: &str) -> Result<(), HostError> {
    check_clipboard_size(text)?;
    open_clipboard(owner)?;
    let result = (|| -> Result<(), HostError> {
        unsafe { EmptyClipboard()? };
        let hglobal = unsafe { write_utf16_hglobal(text)? };
        if let Err(err) =
            unsafe { SetClipboardData(u32::from(CF_UNICODETEXT.0), Some(HANDLE(hglobal.0))) }
        {
            unsafe {
                let _ = GlobalFree(Some(hglobal));
            }
            return Err(err.into());
        }
        // On success the clipboard owns `hglobal`.
        Ok(())
    })();
    unsafe {
        let _ = CloseClipboard();
    }
    result
}

#[derive(Debug, Default)]
struct ClipboardShared {
    alive: bool,
    changes: VecDeque<String>,
}

fn push_change(shared: &mut ClipboardShared, text: String) {
    if shared.changes.len() >= MAX_PENDING_CLIPBOARD_CHANGES {
        shared.changes.pop_front();
    }
    shared.changes.push_back(text);
}

unsafe fn cleanup_clipboard_window(
    shared: &Arc<Mutex<ClipboardShared>>,
    hwnd: HWND,
    class_name: &[u16],
    hinstance: HINSTANCE,
) {
    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
    guard.alive = false;
    unsafe {
        let _ = RemoveClipboardFormatListener(hwnd);
        let _ = DestroyWindow(hwnd);
        let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(hinstance));
    }
}

/// Dedicated clipboard listener thread backed by a hidden `HWND_MESSAGE` window.
pub struct ClipboardWatcher {
    hwnd: isize,
    shared: Arc<Mutex<ClipboardShared>>,
    join: Option<JoinHandle<()>>,
}

impl ClipboardWatcher {
    /// Spawn the hidden window thread and wait until `AddClipboardFormatListener` succeeds.
    pub fn start() -> Result<Self, HostError> {
        let (startup_tx, startup_rx) = mpsc::sync_channel::<Result<isize, HostError>>(1);
        let shared = Arc::new(Mutex::new(ClipboardShared::default()));
        let thread_shared = Arc::clone(&shared);
        let join = thread::Builder::new()
            .name("rustmote-clipboard".into())
            .spawn(move || run_clipboard_thread(startup_tx, thread_shared))
            .map_err(|err| HostError::Clipboard(format!("clipboard thread spawn failed: {err}")))?;

        match startup_rx.recv() {
            Ok(Ok(hwnd)) => Ok(Self {
                hwnd,
                shared,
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
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.changes.pop_front()
    }
}

impl Drop for ClipboardWatcher {
    fn drop(&mut self) {
        if let Some(join) = self.join.take() {
            {
                let shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
                if shared.alive {
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(self.hwnd as *mut core::ffi::c_void)),
                            WM_CLOSE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            }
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

fn run_clipboard_thread(
    startup: SyncSender<Result<isize, HostError>>,
    shared: Arc<Mutex<ClipboardShared>>,
) {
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
        {
            let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
            guard.alive = true;
        }
        if startup.send(Ok(hwnd.0 as isize)).is_err() {
            cleanup_clipboard_window(&shared, hwnd, &class_name, hinstance);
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
                    let mut guard = shared.lock().unwrap_or_else(|e| e.into_inner());
                    if !guard.alive {
                        break;
                    }
                    push_change(&mut guard, text);
                }
                continue;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        cleanup_clipboard_window(&shared, hwnd, &class_name, hinstance);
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

    fn fake_watcher(changes: &[&str]) -> ClipboardWatcher {
        ClipboardWatcher {
            hwnd: 0,
            shared: Arc::new(Mutex::new(ClipboardShared {
                alive: true,
                changes: changes.iter().map(|text| (*text).to_owned()).collect(),
            })),
            join: None,
        }
    }

    #[test]
    fn echo_guard_suppresses_remote_echo_and_dedups_local() {
        let text = "Tiếng Việt có dấu";
        let mut guard = EchoGuard::default();
        let remote_hash = hash_clipboard_text(text);
        guard.mark_hash(remote_hash);
        assert!(!guard.accept_local(text), "remote echo must be suppressed");

        // A failed remote write rolls back its echo mark.
        let mut guard = EchoGuard::default();
        guard.mark_hash(remote_hash);
        guard.release_hash(remote_hash);
        assert!(guard.pending_remote.is_empty());

        assert!(guard.accept_local("local change"));
        assert!(
            !guard.accept_local("local change"),
            "duplicate copy suppressed"
        );

        // Releasing an unrelated hash leaves pending remote marks intact.
        guard.mark_hash([7u8; 32]);
        guard.release_hash([8u8; 32]);
        assert_eq!(guard.pending_remote.len(), 1);

        guard.clear();
        assert!(guard.accept_local("local change"));
        assert!(guard.pending_remote.is_empty());
    }

    #[test]
    fn echo_guard_suppresses_consecutive_remote_writes_before_poll() {
        let mut guard = EchoGuard::default();
        let x = hash_clipboard_text("remote-X");
        let y = hash_clipboard_text("remote-Y");
        guard.mark_hash(x);
        guard.mark_hash(y);
        assert!(!guard.accept_local("remote-X"));
        assert!(!guard.accept_local("remote-Y"));
        assert!(guard.pending_remote.is_empty());
        assert_eq!(guard.last_seen, Some(y));

        // A later local copy of X is a genuine new local change.
        assert!(guard.accept_local("remote-X"));
        assert_eq!(guard.last_seen, Some(x));
    }

    #[test]
    fn echo_guard_preserves_pending_remote_mark_across_queued_local_copy() {
        let mut guard = EchoGuard::default();
        let a = hash_clipboard_text("local-A");
        assert!(guard.accept_local("local-A")); // local copy sent earlier

        // Remote B is written before the local A event is drained.
        let b = hash_clipboard_text("remote-B");
        guard.mark_hash(b);

        // A duplicate local A event arrives after remote mark: suppressed and
        // must not clobber pending B.
        assert!(!guard.accept_local("local-A"));
        assert_eq!(guard.pending_remote.len(), 1);

        // The queued local A was already accepted; remote B still suppressed.
        assert!(!guard.accept_local("remote-B"));
        assert!(guard.pending_remote.is_empty());
        assert_eq!(guard.pending_remote.len(), 0);
        assert_eq!(guard.last_seen, Some(b));
        assert_ne!(guard.last_seen, Some(a));
    }

    #[test]
    fn clipboard_sync_drains_pending_local_then_suppresses_remote_echo() {
        let mut sync = ClipboardSync {
            echo: EchoGuard::default(),
            watcher: Some(fake_watcher(&["local-A", "remote-B", "remote-B"])),
        };
        sync.echo.mark_hash(hash_clipboard_text("remote-B"));
        assert_eq!(sync.poll_local().as_deref(), Some("local-A"));
        assert_eq!(sync.poll_local(), None);
        assert!(sync.echo.pending_remote.is_empty());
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
    fn clipboard_sync_rejects_embedded_nul_before_marking_echo() {
        let mut sync = ClipboardSync::new();
        assert!(matches!(
            sync.receive_remote("a\0b"),
            Err(HostError::Clipboard(_))
        ));
        assert!(sync.echo.pending_remote.is_empty());
    }

    #[test]
    fn clipboard_size_limit_is_enforced_in_bytes_and_rejects_nul() {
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
        // Embedded NUL cannot round-trip through CF_UNICODETEXT and must be
        // rejected before hashing so it cannot cause a divergent echo hash.
        assert!(matches!(
            check_clipboard_size("a\0b"),
            Err(HostError::Clipboard(_))
        ));
    }

    #[test]
    fn global_utf16_write_read_roundtrip_handles_unlock_no_error_and_size_bound() {
        let text = "Tiếng Việt 🚀";
        let hglobal =
            unsafe { write_utf16_hglobal(text) }.expect("GlobalUnlock NO_ERROR is success");
        assert_eq!(
            unsafe { read_hglobal_utf16(hglobal) }.expect("read roundtrip"),
            Some(text.to_owned())
        );
        unsafe {
            let _ = GlobalFree(Some(hglobal));
        }

        // A non-NUL-terminated block of exactly 4 UTF-16 units: the reader must
        // stop at GlobalSize instead of reading beyond the allocation.
        unsafe {
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, 4 * size_of::<u16>()).expect("alloc");
            let ptr = GlobalLock(hglobal).cast::<u16>();
            assert!(!ptr.is_null());
            for index in 0..4 {
                ptr.add(index).write(0x0041 + index as u16);
            }
            assert!(unlock_global(hglobal).is_ok());
            assert_eq!(read_hglobal_utf16(hglobal).expect("bounded read"), None);
            let _ = GlobalFree(Some(hglobal));
        }

        // No NUL within MAX_CLIPBOARD_BYTES + 1 units returns None without
        // scanning the whole oversized block looking for a terminator.
        unsafe {
            let units = MAX_CLIPBOARD_BYTES + 2;
            let hglobal = GlobalAlloc(GMEM_MOVEABLE, units * size_of::<u16>()).expect("alloc big");
            let ptr = GlobalLock(hglobal).cast::<u16>();
            assert!(!ptr.is_null());
            for index in 0..units {
                ptr.add(index).write(0x0041);
            }
            assert!(unlock_global(hglobal).is_ok());
            assert_eq!(read_hglobal_utf16(hglobal).expect("bounded read"), None);
            let _ = GlobalFree(Some(hglobal));
        }
    }

    #[test]
    fn clipboard_shared_queue_evicts_oldest_when_full() {
        let mut shared = ClipboardShared::default();
        for index in 0..(MAX_PENDING_CLIPBOARD_CHANGES + 3) {
            push_change(&mut shared, format!("text-{index}"));
        }
        let expected: Vec<String> = (3..MAX_PENDING_CLIPBOARD_CHANGES + 3)
            .map(|index| format!("text-{index}"))
            .collect();
        assert_eq!(shared.changes.into_iter().collect::<Vec<_>>(), expected);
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
