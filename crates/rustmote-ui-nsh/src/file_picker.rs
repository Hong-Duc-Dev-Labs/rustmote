//! Minimal `IFileOpenDialog` wrapper for the "Send file" action. Runs on the
//! UI thread only; the returned paths are handed to `TransferHub`, which opens
//! and hashes each file on a blocking worker.

use std::path::PathBuf;

use windows::Win32::Foundation::HWND;
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
    CoTaskMemFree, CoUninitialize,
};
use windows::Win32::UI::Shell::{
    FILEOPENDIALOGOPTIONS, FOS_ALLOWMULTISELECT, FOS_FILEMUSTEXIST, FOS_FORCEFILESYSTEM,
    FileOpenDialog, IFileOpenDialog, SIGDN_FILESYSPATH,
};
struct ComGuard(bool);

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            // SAFETY: pairs the successful CoInitializeEx above on this thread.
            unsafe { CoUninitialize() };
        }
    }
}

fn init_com() -> ComGuard {
    // SAFETY: balances on drop; a differently-modeled apartment is left alone.
    let hr = unsafe { CoInitializeEx(None, COINIT_APARTMENTTHREADED) };
    ComGuard(hr.is_ok())
}

/// Open the Windows file picker. An empty result means cancel or failure.
#[must_use]
pub fn pick_files(owner: HWND, title: &str) -> Vec<PathBuf> {
    let _com = init_com();
    // SAFETY: classic COM object creation on the UI thread; every interface is
    // released by `Drop` before CoUninitialize runs.
    unsafe { pick_inner(owner, title) }.unwrap_or_default()
}

unsafe fn pick_inner(owner: HWND, title: &str) -> windows::core::Result<Vec<PathBuf>> {
    // SAFETY: standard shell dialog creation; ownership follows the returned COM refs.
    let dialog: IFileOpenDialog =
        unsafe { CoCreateInstance(&FileOpenDialog, None, CLSCTX_INPROC_SERVER)? };
    unsafe {
        dialog.SetOptions(FILEOPENDIALOGOPTIONS(
            FOS_ALLOWMULTISELECT.0 | FOS_FILEMUSTEXIST.0 | FOS_FORCEFILESYSTEM.0,
        ))?;
        let wide: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        dialog.SetTitle(windows::core::PCWSTR(wide.as_ptr()))?;
        dialog.Show(Some(owner))?;
        let items = dialog.GetResults()?;
        let count = items.GetCount()?;
        let mut paths = Vec::with_capacity(count as usize);
        for index in 0..count {
            let item = items.GetItemAt(index)?;
            let name = item.GetDisplayName(SIGDN_FILESYSPATH)?;
            if !name.is_null() {
                let text = name.to_string().unwrap_or_default();
                CoTaskMemFree(Some(name.0 as *const core::ffi::c_void));
                if !text.is_empty() {
                    paths.push(PathBuf::from(text));
                }
            }
        }
        Ok(paths)
    }
}
