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

/// Guided setup text shown when a viewer selects Extended Display on a host
/// without the optional driver.
#[must_use]
pub fn guided_setup_message(status: &DriverStatus) -> String {
    let head = match status {
        DriverStatus::Ready { .. } => {
            return "SudoVDA is ready. Reconnect Extended Display from the Android app.".to_string();
        }
        DriverStatus::NotInstalled => {
            "Extended Display needs the optional SudoVDA virtual display driver on this Windows PC."
        }
        DriverStatus::Unavailable(reason) => {
            return format!(
                "SudoVDA is installed but unavailable ({reason}). Reinstall or reboot, then retry. Normal remote desktop still works."
            );
        }
    };
    format!(
        "{head}\n\n1. Open the official SudoVDA releases page.\n2. Download and run the installer once (Windows will ask for Admin/UAC).\n3. Return here and reconnect Extended Display.\n\nNormal remote desktop keeps working without it."
    )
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
    fn guided_setup_messages_cover_not_installed_ready_and_unavailable() {
        let missing = guided_setup_message(&DriverStatus::NotInstalled);
        assert!(missing.contains("optional"));
        assert!(missing.contains(SUDOVDA_RELEASES_URL) || missing.contains("releases"));

        let ready = guided_setup_message(&DriverStatus::Ready {
            version: "0.2.1-test".into(),
            watchdog_timeout_secs: 3,
        });
        assert!(ready.contains("ready"));

        let broken = guided_setup_message(&DriverStatus::Unavailable("Code 52".into()));
        assert!(broken.contains("Code 52"));
        assert!(broken.contains("Normal remote desktop still works"));

        assert!(status_badge(&DriverStatus::Ready {
            version: "0.2.1".into(),
            watchdog_timeout_secs: 3
        })
        .contains("3s watchdog"));
    }
}
