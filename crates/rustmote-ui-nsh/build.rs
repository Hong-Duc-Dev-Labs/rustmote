//! Embeds the Rustmote application icon into the Windows executable.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    embed_windows_icon();
}

/// `nsh-platform-windows` loads icon resource `1` for the window, taskbar and
/// tray, and `winresource` assigns that id to the icon set here.
#[cfg(windows)]
fn embed_windows_icon() {
    const ICON: &str = "../../assets/branding/rustmote.ico";
    println!("cargo:rerun-if-changed={ICON}");
    // This `cfg` describes the build host; skip Android cross-compiles.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }
    let mut resource = winresource::WindowsResource::new();
    resource.set_icon(ICON);
    if let Err(error) = resource.compile() {
        panic!("failed to embed {ICON}: {error}");
    }
}

#[cfg(not(windows))]
fn embed_windows_icon() {}
