//! Opt-in "start Host at Windows login" (HKCU Run) support.
//!
//! When enabled, the app writes an HKCU `...\CurrentVersion\Run` value named
//! `Rustmote` that launches the current executable with `--autostart`; when
//! disabled it removes that value. The pure command-line/argument helpers are
//! unit-tested here; the Win32 registry calls live in the private [`reg`]
//! module and are never touched by tests.

#![cfg(windows)]

/// Value name under the Run key.
pub const AUTOSTART_VALUE_NAME: &str = "Rustmote";
/// Argument passed to a login-launched instance so it starts hidden with the
/// Host already running.
pub const AUTOSTART_ARG: &str = "--autostart";
/// HKCU key that launches programs at user login.
pub const RUN_KEY_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";

/// Whether this process was launched with [`AUTOSTART_ARG`].
#[must_use]
pub fn is_autostart_arg() -> bool {
    parse_autostart_arg(&std::env::args().collect::<Vec<_>>())
}

/// Pure argument scan: true when any argument equals [`AUTOSTART_ARG`].
#[must_use]
pub fn parse_autostart_arg(args: &[String]) -> bool {
    args.iter().any(|arg| arg == AUTOSTART_ARG)
}

/// Build the Run command line for `exe_path`, always double-quoting the
/// program path (the Run parser strips the quotes and treats the remainder as
/// arguments), then appending [`AUTOSTART_ARG`].
#[must_use]
pub fn run_command_line(exe_path: &str) -> String {
    format!("\"{exe_path}\" {AUTOSTART_ARG}")
}

/// Whether the Run value is currently present (HKCU).
#[must_use]
pub fn is_enabled() -> bool {
    reg::read().is_some()
}

/// Enable or disable login autostart, writing or removing the HKCU Run value.
pub fn set_enabled(enabled: bool) -> Result<(), String> {
    if enabled {
        let Some(exe) = std::env::current_exe().ok() else {
            return Err("cannot resolve the current executable path".to_string());
        };
        let exe = exe.to_string_lossy().into_owned();
        reg::write(&run_command_line(&exe))
    } else {
        reg::remove()
    }
}

mod reg {
    use super::*;
    use windows::core::PCWSTR;
    use windows::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, KEY_SET_VALUE, REG_SAM_FLAGS, REG_SZ, REG_VALUE_TYPE,
        RegCloseKey, RegDeleteValueW, RegOpenKeyExW, RegQueryValueExW, RegSetValueExW,
    };

    /// NUL-terminated UTF-16 copy of `s`; the caller keeps the buffer alive for
    /// the duration of the registry call.
    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    fn open(access: REG_SAM_FLAGS) -> Result<HKEY, String> {
        let mut hkey = HKEY::default();
        let key = wide(RUN_KEY_PATH);
        // SAFETY: valid key path buffer and pre-defined root handle.
        let result = unsafe {
            RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(key.as_ptr()), None, access, &mut hkey)
        };
        if result != ERROR_SUCCESS {
            return Err(format!("open Run key failed: {result:?}"));
        }
        Ok(hkey)
    }

    /// Read the `Rustmote` Run value as UTF-16; `None` when absent or unreadable.
    pub fn read() -> Option<String> {
        // SAFETY: `hkey` is a valid opened key; buffers are correctly sized.
        unsafe {
            let hkey = open(KEY_READ).ok()?;
            let name = wide(AUTOSTART_VALUE_NAME);
            let mut buf = [0u16; 1024];
            let mut len = (buf.len() * 2) as u32;
            let mut ty = REG_VALUE_TYPE(0);
            let result = RegQueryValueExW(
                hkey,
                PCWSTR(name.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr() as *mut u8),
                Some(&mut len),
            );
            let _ = RegCloseKey(hkey);
            if result != ERROR_SUCCESS {
                return None;
            }
            let chars = &buf[..(len as usize / 2).min(buf.len())];
            let value = String::from_utf16_lossy(chars);
            Some(value.trim_end_matches('\0').to_string())
        }
    }

    /// Write (or overwrite) the Run value with `cmdline` as REG_SZ.
    pub fn write(cmdline: &str) -> Result<(), String> {
        // SAFETY: `hkey` is a valid opened key; `bytes` borrows the local UTF-16
        // buffers that stay alive for the duration of the call.
        unsafe {
            let hkey = open(KEY_SET_VALUE)?;
            let name = wide(AUTOSTART_VALUE_NAME);
            let data = wide(cmdline);
            let bytes = std::slice::from_raw_parts(data.as_ptr() as *const u8, data.len() * 2);
            let result = RegSetValueExW(hkey, PCWSTR(name.as_ptr()), None, REG_SZ, Some(bytes));
            let _ = RegCloseKey(hkey);
            if result != ERROR_SUCCESS {
                return Err(format!("set Run value failed: {result:?}"));
            }
            Ok(())
        }
    }

    /// Remove the Run value; an absent value is a successful no-op.
    pub fn remove() -> Result<(), String> {
        // SAFETY: `hkey` is a valid opened key; `name` buffer is alive for the call.
        unsafe {
            let hkey = open(KEY_SET_VALUE)?;
            let name = wide(AUTOSTART_VALUE_NAME);
            let result = RegDeleteValueW(hkey, PCWSTR(name.as_ptr()));
            let _ = RegCloseKey(hkey);
            if result != ERROR_SUCCESS && result != ERROR_FILE_NOT_FOUND {
                return Err(format!("remove Run value failed: {result:?}"));
            }
            Ok(())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn command_line_quotes_path_and_appends_flag() {
        assert_eq!(
            run_command_line(r"C:\Program Files\Rustmote\rustmote.exe"),
            r#""C:\Program Files\Rustmote\rustmote.exe" --autostart"#
        );
        // No-space paths are still quoted (the Run parser strips the quotes).
        assert_eq!(
            run_command_line(r"C:\Rustmote\rustmote.exe"),
            r#""C:\Rustmote\rustmote.exe" --autostart"#
        );
    }

    #[test]
    fn parse_autostart_arg_matches_exact_flag_only() {
        assert!(parse_autostart_arg(&["--autostart".to_string()]));
        assert!(parse_autostart_arg(&[
            "rustmote.exe".to_string(),
            "--spike".to_string(),
            "--autostart".to_string(),
        ]));
        assert!(!parse_autostart_arg(&["--spike".to_string()]));
        assert!(!parse_autostart_arg(&["--autostart=1".to_string()]));
        assert!(!parse_autostart_arg(&[]));
    }

    #[test]
    fn autostart_value_and_arg_names_are_stable() {
        assert_eq!(AUTOSTART_VALUE_NAME, "Rustmote");
        assert_eq!(AUTOSTART_ARG, "--autostart");
    }
}
