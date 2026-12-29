//! Optional SudoVDA driver status detection and guided install helper.
//!
//! Never elevates or launches an MSI/UAC prompt automatically: the helper only
//! reports status and opens the official releases page for the user.

use rustmote_core::{DriverStatus, VirtualDisplayBackend};
use windows::Win32::UI::Shell::ShellExecuteW;
use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
use windows::core::HSTRING;

use crate::error::HostError;
use crate::vdd::sudovda::SudoVdaBackend;

pub const SUDOVDA_RELEASES_URL: &str = "https://github.com/SudoMaker/SudoVDA/releases";

/// Human-readable badge/status string shared by the Windows Host UI.
#[must_use]
pub fn status_badge(status: &DriverStatus) -> String {
    match status {
        DriverStatus::Ready {
            version,
            watchdog_timeout_secs,
        } => format!("SudoVDA ready · v{version} · {watchdog_timeout_secs}s watchdog"),
        DriverStatus::NotInstalled => {
            "SudoVDA not installed (optional; required for Extended Display)".to_string()
        }
        DriverStatus::Unavailable(reason) => format!("SudoVDA unavailable: {reason}"),
    }
}

/// Open the official SudoVDA releases page in the default browser.
pub fn open_install_page() -> Result<(), HostError> {
    let operation = HSTRING::from("open");
    let url = HSTRING::from(SUDOVDA_RELEASES_URL);
    let result = unsafe {
        ShellExecuteW(
            None,
            &operation,
            &url,
            None,
            None,
            SW_SHOWNORMAL,
        )
    };
    if result.0 as isize <= 32 {
        return Err(HostError::Pipeline(format!(
            "ShellExecuteW failed to open {SUDOVDA_RELEASES_URL} (code {})",
            result.0 as isize
        )));
    }
    Ok(())
}

/// Detect SudoVDA status without touching elevation or installing anything.
#[must_use]
pub fn detect_status(backend: &SudoVdaBackend) -> DriverStatus {
    backend.is_installed()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_badges_cover_not_installed_ready_and_unavailable() {
        assert!(status_badge(&DriverStatus::NotInstalled).contains("optional"));
        assert!(status_badge(&DriverStatus::Unavailable("Code 52".into())).contains("Code 52"));
        assert!(status_badge(&DriverStatus::Ready {
            version: "0.2.1".into(),
            watchdog_timeout_secs: 3
        })
        .contains("3s watchdog"));
    }
}
