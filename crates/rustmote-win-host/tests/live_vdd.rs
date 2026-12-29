#![cfg(windows)]
//! Live SudoVDA smoke test (optional driver — ignored by default because the
//! driver is not installed on the build machine).
//!
//! Run with:
//! `cargo test -p rustmote-win-host --test live_vdd -- --ignored --nocapture`

use rustmote_core::{VirtualDisplayBackend, VirtualDisplaySpec};
use rustmote_win_host::SudoVdaBackend;

#[test]
#[ignore = "requires optional SudoVDA driver installed"]
fn live_sudovda_attach_ping_detach_20_9() {
    let dir = std::env::temp_dir().join(format!("rustmote-vdd-live-{}", std::process::id()));
    let backend = SudoVdaBackend::new(dir.clone());
    let status = backend.is_installed();
    println!("SudoVDA status: {status:?}");
    assert!(
        status.is_ready(),
        "SudoVDA must be installed and have its <=5 s watchdog enabled: {status:?}"
    );
    let mut spec = VirtualDisplaySpec::new(2400, 1080, 60_000, 2.0).clamped();
    spec.display_key = 0x5254_4D4F_5445_0001;
    let handle = backend.attach_display(spec).expect("attach 20:9 virtual display");
    println!(
        "attached guid={:02x?} adapter_luid={:#x} target_id={}",
        handle.monitor_guid, handle.adapter_luid, handle.target_id
    );
    backend.ping(&handle).expect("watchdog ping");
    backend.detach_display(&handle).expect("detach virtual display");
    let _ = std::fs::remove_dir_all(dir);
}
