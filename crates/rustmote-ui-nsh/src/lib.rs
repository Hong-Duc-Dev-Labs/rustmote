//! Rustmote Windows desktop client (`longbridge/nsh` + `nsh-gpu`):
//! unified Host + Viewer shell, pairing (QR + 6-digit PIN + SAS), paired
//! device ACL management, multi-monitor viewer, 1-window-per-monitor mode,
//! hardware cursor overlay, Vietnamese IME/shortcut capture, Raw Scancode
//! toggle, clipboard sync and the live telemetry HUD.
//!
//! The Phase 0 Gate A/B spike (`gpu_spike`, `win_ime_bridge::run_gate_b_probe`)
//! stays available through `--spike`.

#[cfg(windows)]
pub mod app;
pub mod adaptive;
#[cfg(windows)]
pub mod autostart;
#[cfg(windows)]
pub mod file_picker;
pub mod fonts;
pub mod gpu_spike;
#[cfg(windows)]
pub mod icons;
pub mod hud;
#[cfg(windows)]
pub mod input_capture;
pub mod pairing_view;
pub mod quality;
pub mod reconnect;
#[cfg(windows)]
pub mod viewport;
#[cfg(windows)]
pub mod win_ime_bridge;

#[cfg(windows)]
use std::sync::atomic::{AtomicIsize, Ordering};
#[cfg(windows)]
use std::sync::{Arc, OnceLock};

#[cfg(windows)]
use nsh_base::input;
#[cfg(windows)]
use nsh_base::theme;
#[cfg(windows)]
use nsh_core::element::ImageSrc;
use nsh_core::element::desktop::window as app_window;
#[cfg(windows)]
use nsh_core::element::desktop::{MenuItem, set_tray, tray};
#[cfg(windows)]
use nsh_core::prelude::*;
#[cfg(windows)]
use nsh_gpu::GpuViewExt;
#[cfg(windows)]
use rustmote_core::PeerPermissions;
#[cfg(windows)]
use rustmote_transport::file_transfer::{TransferInfo, TransferState};
#[cfg(windows)]
use std::time::{Duration, Instant};

#[cfg(windows)]
use app::{
    APP_TITLE, AppSnapshot, DesktopController, HostSessionUi, MonitorUi, PairingUi, PeerUi,
    take_monitor_window_context,
};
#[cfg(windows)]
use crate::quality::StreamQuality;
#[cfg(windows)]
use input_capture::{
    HEADER_LOGICAL_HEIGHT, SIDEBAR_LOGICAL_WIDTH, viewport_footer_height,
};
#[cfg(windows)]
use viewport::ViewportRenderer;

/// Phase 0 spike shared GPU state (kept for `--spike`).
static SPIKE_SHARED: OnceLock<Arc<gpu_spike::SpikeShared>> = OnceLock::new();

pub fn spike_shared() -> Arc<gpu_spike::SpikeShared> {
    SPIKE_SHARED
        .get_or_init(|| Arc::new(gpu_spike::SpikeShared::new()))
        .clone()
}

#[cfg(windows)]
static CONTROLLER: OnceLock<Arc<DesktopController>> = OnceLock::new();
#[cfg(windows)]
static MAIN_HWND: AtomicIsize = AtomicIsize::new(0);

/// Custom message posted by the tray "Quit" item to the main UI HWND so the
/// `GetMessageW` loop exits on its owning thread.
///
/// Kept outside `nsh-platform-windows`' reserved `WM_APP + 1..=15` block:
/// `WM_APP + 1` is its engine wake-up message, so treating that as quit made
/// the desktop app exit before its first commit was dispatched.
pub const WM_APP_QUIT: u32 = 0x8000 + 0x1000;

/// Initialise the shared desktop controller with the Win32 input bridge used
/// by `main.rs` (idempotent; the first bridge state wins).
#[cfg(windows)]
pub fn init_desktop(
    bridge: Arc<win_ime_bridge::BridgeState>,
) -> Result<Arc<DesktopController>, String> {
    if let Some(controller) = CONTROLLER.get() {
        return Ok(controller.clone());
    }
    let controller = DesktopController::new(bridge)?;
    let _ = CONTROLLER.set(controller.clone());
    Ok(controller)
}

/// Shared desktop controller, created lazily for `nsh dev` runs.
#[cfg(windows)]
#[must_use]
pub fn desktop_controller() -> Arc<DesktopController> {
    CONTROLLER
        .get_or_init(|| {
            let bridge = win_ime_bridge::BridgeState::new(false);
            DesktopController::new(bridge).expect("desktop controller init")
        })
        .clone()
}

/// Record the main window handle for tray "Show" / close-to-tray handling.
#[cfg(windows)]
pub fn set_main_hwnd(hwnd: isize) {
    MAIN_HWND.store(hwnd, Ordering::Release);
}

#[cfg(windows)]
fn main_hwnd() -> windows::Win32::Foundation::HWND {
    windows::Win32::Foundation::HWND(MAIN_HWND.load(Ordering::Acquire) as *mut core::ffi::c_void)
}

fn show_main_window_from_tray() {
    let hwnd = MAIN_HWND.load(Ordering::Acquire);
    if hwnd != 0 && CONTROLLER.get().is_some() {
        let controller = desktop_controller();
        controller.show_main_window(hwnd);
    }
}

/// Ask the main UI thread to exit (bypasses close-to-tray). Safe from any
/// `nsh` callback thread.
#[cfg(windows)]
pub fn request_quit_from_tray() {
    let hwnd = MAIN_HWND.load(Ordering::Acquire);
    if hwnd != 0 {
        // SAFETY: posts a thread-directed message to the main window's queue.
        unsafe {
            let _ = windows::Win32::UI::WindowsAndMessaging::PostMessageW(
                Some(windows::Win32::Foundation::HWND(hwnd as *mut core::ffi::c_void)),
                WM_APP_QUIT,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

// ---------------------------------------------------------------------------
// Phase 0 spike root component
// ---------------------------------------------------------------------------

#[native_module("rustmote-spike/native")]
fn native(registry: &mut Registry) {
    registry.register::<App>();
    registry.register::<SpikeApp>();
}

/// Phase 0 Gate A/B spike root: one `gpu_view` bound to the synthetic D3D11
/// producer (`--spike`).
#[cfg(windows)]
#[component]
pub fn SpikeApp() -> impl IntoElement {
    let shared = spike_shared();
    let content = move || {
        let shared = shared.clone();
        view().flex_1().bg(move || theme().background).child(
            gpu_view()
                .flex_1()
                .focusable(true)
                .renderer(move || gpu_spike::RemoteViewportRenderer::new(shared.clone())),
        )
    };
    app_window().id("main").content(content)
}

#[cfg(windows)]
#[component]
pub fn App() -> impl IntoElement {
    let controller = desktop_controller();
    let snapshot = signal(controller.snapshot());
    let endpoint_input = signal(String::new());
    let pin_input = signal(String::new());
    let qr_input = signal(String::new());
    let relay_input = signal(controller.relay_setting());

    // Install the Windows system tray icon: click restores the main window;
    // menu offers Show / Quit while Host mode keeps running in the background.
    set_tray(
        tray()
            .tooltip("Rustmote — Host & Viewer")
            .on_click(|_| show_main_window_from_tray())
            .menu([
                MenuItem::new("Show Rustmote").on_select(show_main_window_from_tray),
                MenuItem::new("Quit").on_select(|| request_quit_from_tray()),
            ]),
    );

    // Poll controller state for the reactive UI.
    let poll_controller = controller.clone();
    let _poll = spawn(async move {
        let mut last_countdown = String::new();
        loop {
            timer(Duration::from_millis(150)).await;
            let next = poll_controller.snapshot();
            if next.session_prompt.is_some() && snapshot.get_untracked().session_prompt.is_none() {
                show_main_window_from_tray();
            }
            let next_countdown = next
                .pairing
                .as_ref()
                .map(pairing_countdown_line)
                .unwrap_or_default();
            if snapshot_needs_refresh(
                &snapshot.get_untracked(),
                &next,
                &last_countdown,
                &next_countdown,
            ) {
                last_countdown = next_countdown;
                snapshot.set(next);
            }
        }
    });

    let viewport_controller = controller.clone();
    let footer_controller = controller.clone();
    view()
        .flex_col()
        .size_full()
        .bg(rgb(ui::STAGE))
        .child(header(controller.clone(), snapshot))
        .child(
            view()
                .flex_row()
                .flex_1()
                .w_full()
                .overflow_hidden()
                .child(
                    scroll()
                        .w(px(SIDEBAR_LOGICAL_WIDTH))
                        .h_full()
                        .bg(rgb(ui::FRAME))
                        .border_r_1()
                        .border_r_color(rgba(ui::EDGE_RGBA))
                        .child(
                            view()
                                .flex_col()
                                .gap_2()
                                .p_2()
                                .child(host_section(controller.clone(), snapshot))
                                .child(pairing_section(controller.clone(), snapshot, qr_input))
                                .child(when(
                                    move || !snapshot.get().pending_approvals.is_empty(),
                                    {
                                        let approvals = controller.clone();
                                        move || approvals_section(approvals.clone(), snapshot)
                                    },
                                ))
                                .child(peers_section(controller.clone(), snapshot))
                                .child(viewer_section(
                                    controller.clone(),
                                    snapshot,
                                    endpoint_input,
                                    pin_input,
                                    qr_input,
                                ))
                                .child(transfers_section(controller.clone(), snapshot))
                                .child(relay_section(controller.clone(), snapshot, relay_input))
                                .child(activity_section(snapshot)),
                        ),
                )
                .child(
                    view()
                        .relative()
                        .flex_col()
                        .flex_1()
                        .h_full()
                        .bg(rgb(ui::STAGE))
                        .child(gpu_view().flex_1().focusable(true).renderer(move || {
                            ViewportRenderer::new(viewport_controller.main_viewport())
                        }))
                        .child(when(
                            move || !snapshot.get().viewer.connected,
                            {
                                let overlay = controller.clone();
                                move || stage_overlay(overlay.clone(), snapshot)
                            },
                        ))
                        .child(viewport_footer(footer_controller, snapshot)),
                ),
        )
        .child(when(
            move || snapshot.get().revoke_prompt.is_some(),
            {
                let confirm = controller.clone();
                move || {
                    let cancel = confirm.clone();
                    let approve = confirm.clone();
                    view()
                        .absolute()
                        .left(px(0.))
                        .top(px(0.))
                        .size_full()
                        .z_index(50)
                        .items_center()
                        .justify_center()
                        .bg(rgba(0x00000099))
                        .on_press(|| {})
                        .child(
                            section_card()
                                .w(px(390.))
                                .child(section_title("Revoke this device?"))
                                .child(
                                    text(move || {
                                        snapshot
                                            .get()
                                            .revoke_prompt
                                            .map(|peer| peer.display_name)
                                            .unwrap_or_default()
                                    })
                                    .text_color(rgb(ui::INK))
                                    .font_weight(FontWeight::SEMIBOLD),
                                )
                                .child(
                                    text("Its permissions are deleted and it must pair again with the QR code or PIN. This cannot be undone.")
                                        .text_color(rgb(ui::MUTE))
                                        .text_sm(),
                                )
                                .child(
                                    view().flex_row().gap_2()
                                        .child(ghost_button("Keep device", ui::INK, ui::CTL_HOVER, move || {
                                            if let Some(peer) = snapshot.get_untracked().revoke_prompt {
                                                cancel.answer_revoke(&peer.endpoint_id, false);
                                            }
                                        }))
                                        .child(danger_button("Revoke", move || {
                                            if let Some(peer) = snapshot.get_untracked().revoke_prompt {
                                                approve.answer_revoke(&peer.endpoint_id, true);
                                            }
                                        })),
                                ),
                        )
                }
            },
        ))
        .child(each(
            move || snapshot.get().session_prompt.into_iter().collect::<Vec<_>>(),
            |request| request.id,
            move |request, _| {
                let approve = controller.clone();
                let always = controller.clone();
                let deny = controller.clone();
                view().absolute().left(px(0.)).top(px(0.)).size_full().z_index(50)
                    .items_center().justify_center().bg(rgba(0x00000099))
                    .on_press(|| {})
                    .child(section_card().w(px(420.))
                        .child(section_title("Allow a remote session?"))
                        .child(text(move || request.get().device_name.clone())
                            .text_color(rgb(ui::INK)).font_weight(FontWeight::SEMIBOLD))
                        .child(text(move || short_endpoint(&request.get().endpoint_id))
                            .text_color(rgb(ui::MUTE)).font_family(ui::MONO).text_xs())
                        .child(text(move || format!("Uses current permissions · declines in {}s", request.get().seconds_left))
                            .text_color(rgb(ui::MUTE)).text_sm())
                        .child(
                            text("Always allow skips this prompt next time for this device; turn it off under Paired devices → Auto-approve.")
                                .text_color(rgb(ui::MUTE))
                                .text_xs(),
                        )
                        .child(view().flex_row().flex_wrap().gap_2()
                            .child(ghost_button("Decline", ui::INK, ui::CTL_HOVER, move || {
                                deny.answer_session(request.get_untracked().id, false)
                            }))
                            .child(action_button("Allow once", false, move || {
                                approve.answer_session(request.get_untracked().id, true)
                            }))
                            .child(action_button("Always allow", true, move || {
                                always.answer_session_always(request.get_untracked().id)
                            }))))
            },
        ))
}

#[cfg(windows)]
#[component]
pub fn MonitorWindowRoot() -> impl IntoElement {
    let Some(ctx) = take_monitor_window_context() else {
        return view()
            .flex_col()
            .size_full()
            .bg(rgb(ui::STAGE))
            .p_4()
            .child(text("Rustmote monitor window context missing").text_color(rgb(ui::INK)))
            .into_element();
    };
    let monitor_id = ctx.monitor_id;
    let shared = ctx.shared;
    let controller = ctx.controller;
    let snapshot = signal(controller.snapshot());
    let poll_controller = controller.clone();
    let _poll = spawn(async move {
        loop {
            timer(Duration::from_millis(200)).await;
            let next = poll_controller.snapshot();
            if snapshot.get_untracked() != next {
                snapshot.set(next);
            }
        }
    });
    let shared_render = shared.clone();
    view()
        .flex_col()
        .size_full()
        .bg(rgb(ui::STAGE))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(HEADER_LOGICAL_HEIGHT))
                .px_3()
                .bg(rgb(ui::FRAME))
                .border_b_1()
                .border_b_color(rgba(ui::EDGE_RGBA))
                .child(
                    text(move || {
                        let state = snapshot.get();
                        let name = state
                            .viewer
                            .monitors
                            .iter()
                            .find(|monitor| monitor.id == monitor_id)
                            .map(|monitor| monitor.name.clone())
                            .unwrap_or_else(|| format!("Monitor {monitor_id}"));
                        format!("Rustmote — Monitor {monitor_id}: {name}")
                    })
                    .text_color(rgb(ui::INK))
                    .text_sm()
                    .font_weight(FontWeight::SEMIBOLD),
                )
                .child(
                    text(move || {
                        let _ = snapshot.get();
                        let metrics = shared.metrics();
                        format!("{} FRAMES", metrics.frames_rendered)
                    })
                    .text_color(rgb(ui::MUTE))
                    .text_size(px(ui::T_CAP))
                    .font_family(ui::MONO)
                    .tabular_nums(),
                ),
        )
        .child(
            gpu_view()
                .flex_1()
                .focusable(true)
                .renderer(move || ViewportRenderer::new(shared_render.clone())),
        )
        .into_element()
}

// ---------------------------------------------------------------------------
// Headless render smoke test hook (tests/hw_render_smoke.rs)
// ---------------------------------------------------------------------------

#[cfg(windows)]
static SMOKE_VIEWPORT: std::sync::Mutex<Option<Arc<viewport::ViewportShared>>> =
    std::sync::Mutex::new(None);

/// Install the viewport shared by [`SmokeViewportRoot`] (hardware smoke test).
#[cfg(windows)]
pub fn set_smoke_viewport(shared: Arc<viewport::ViewportShared>) {
    *SMOKE_VIEWPORT.lock().unwrap_or_else(|p| p.into_inner()) = Some(shared);
}

/// Minimal `nsh-gpu` viewport root used by the ignored hardware smoke test.
#[cfg(windows)]
#[component]
pub fn SmokeViewportRoot() -> impl IntoElement {
    let shared = SMOKE_VIEWPORT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .unwrap_or_else(|| Arc::new(viewport::ViewportShared::new()));
    view().size_full().bg(rgb(ui::STAGE)).child(
        gpu_view()
            .flex_1()
            .focusable(true)
            .renderer(move || ViewportRenderer::new(shared.clone())),
    )
}

// ---------------------------------------------------------------------------
// UI helpers
// ---------------------------------------------------------------------------

/// Mạc Họa Kỳ Studio neutral design tokens: pure achromatic obsidian/graphite
/// surface ladder, 1px translucent white hairlines, one restrained commit
/// green and inverted warm-alabaster active pills.
#[cfg(windows)]
mod ui {
    // Surface ladder
    pub const STAGE: u32 = 0x16171B;
    pub const FRAME: u32 = 0x0D0D0E;
    pub const TILE: u32 = 0x1C1C1E;
    pub const CTL: u32 = 0x2B2B2E;
    /// Hover lift for controls. `0x38383C` left `MUTE` at 4.22:1 on it, under
    /// AA, so the lift stops here: `MUTE` ≈4.6:1, `INK` ≈11.6:1.
    pub const CTL_HOVER: u32 = 0x32323A;

    // Hairlines (RGBA: 0xRRGGBBAA)
    pub const EDGE_RGBA: u32 = 0xFFFFFF14;
    pub const EDGE_HI_RGBA: u32 = 0xFFFFFF24;

    // Typography ink
    pub const INK: u32 = 0xF5F5F6;
    pub const MUTE: u32 = 0x9B9BA1;

    // Type scale (points): micro label, caption, body, section lead
    pub const T_MICRO: f32 = 10.0;
    pub const T_CAP: f32 = 11.0;
    pub const T_BODY: f32 = 12.0;
    pub const T_LEAD: f32 = 13.0;

    // Accents
    pub const COMMIT: u32 = 0x32C879;
    pub const COMMIT_HI: u32 = 0x52DD93;
    pub const ON_COMMIT: u32 = 0x091A10;
    pub const SEL: u32 = 0xF3F3EE;
    pub const SEL_HOVER: u32 = 0xE5E5DF;
    pub const ON_SEL: u32 = 0x111111;
    pub const FOCUS: u32 = 0x378EF0;

    // Header band: one step above FRAME, with a stronger ring so chips read as
    // boxes against it (TILE on HEADER_BG is only 1.11:1).
    pub const HEADER_BG: u32 = 0x101114;
    pub const HEADER_RING_RGBA: u32 = 0xFFFFFF2E;

    // Semantic status
    pub const GOOD: u32 = 0x3FBF73;
    pub const GOOD_SOFT: u32 = 0x132A1E;
    pub const WARN: u32 = 0xF0A52E;
    pub const WARN_SOFT: u32 = 0x2E2412;
    pub const BAD: u32 = 0xFF7378;
    pub const BAD_SOFT: u32 = 0x32181B;
    /// Ink on a solid `BAD` fill (destructive hover): 7.3:1.
    pub const ON_BAD: u32 = 0x1A0B0C;

    // Windows 11 studio concentric radii
    pub const R_TILE: f32 = 8.0;
    pub const R_CTL: f32 = 6.0;
    /// Icon chip and other 16pt affordances; the header's icon tile is the
    /// only current user and it is still written as a literal.
    #[allow(dead_code)]
    pub const R_ICON: f32 = 4.0;
    pub const R_KBD: f32 = 4.0;

    pub const MONO: &str = crate::fonts::MONO;
}

#[cfg(windows)]
fn status_dot(color: u32) -> View {
    view()
        .w(px(8.0))
        .h(px(8.0))
        .rounded_full()
        .bg(rgb(color))
}

#[cfg(windows)]
fn chip_label(label: impl Into<String>, color: u32) -> Text {
    text(label.into())
        .text_size(px(ui::T_MICRO))
        .font_family(ui::MONO)
        .letter_spacing(px(0.5))
        .text_color(rgb(color))
}

#[cfg(windows)]
fn kbd(label: &'static str) -> View {
    view()
        .px(px(5.0))
        .py(px(2.0))
        .rounded(px(ui::R_KBD))
        .bg(rgb(ui::CTL))
        .border_1()
        .border_color(rgba(ui::EDGE_HI_RGBA))
        .child(
            text(label)
                .text_size(px(ui::T_MICRO))
                .font_weight(FontWeight::MEDIUM)
                .font_family(ui::MONO)
                .text_color(rgb(ui::INK)),
        )
}

#[cfg(windows)]
fn short_endpoint(id: &str) -> String {
    if id.len() <= 18 {
        id.to_string()
    } else {
        format!("{}…{}", &id[..8], &id[id.len() - 6..])
    }
}

#[cfg(windows)]
/// Shared body of the command buttons: the optional glyph sits before the
/// label so a text button can carry a Kubai icon without changing its colour
/// contract.
#[cfg(windows)]
fn cmd_button(
    label: impl Into<String>,
    glyph: Option<AnyElement>,
    bg: u32,
    bg_hover: u32,
    fg: u32,
    on_press: impl Fn() + 'static,
) -> View {
    let label: String = label.into();
    let mut button = view()
        .flex_row()
        .items_center()
        .gap_1()
        .px_3()
        .py_1()
        .rounded(px(ui::R_CTL))
        .bg(rgb(bg))
        .cursor_pointer()
        .hover(move |s| s.bg(rgb(bg_hover)))
        // A press reads past hover: the same lift, dimmed a step.
        .active(move |s| s.bg(rgb(bg_hover)).opacity(0.9))
        .focus_visible(|s| s.outline(px(1.0)).outline_color(rgb(ui::FOCUS)))
        .on_press(move || on_press());
    if let Some(glyph) = glyph {
        button = button.child(glyph);
    }
    button.child(
        text(label)
            .text_size(px(ui::T_BODY))
            .font_weight(FontWeight::SEMIBOLD)
            .whitespace_nowrap()
            .text_color(rgb(fg)),
    )
}

#[cfg(windows)]
fn action_button(label: impl Into<String>, primary: bool, on_press: impl Fn() + 'static) -> View {
    let (bg, bg_hover, fg) = if primary {
        (ui::COMMIT, ui::COMMIT_HI, ui::ON_COMMIT)
    } else {
        (ui::CTL, ui::CTL_HOVER, ui::INK)
    };
    cmd_button(label, None, bg, bg_hover, fg, on_press)
}

#[cfg(windows)]
fn action_button_icon(
    glyph: AnyElement,
    label: impl Into<String>,
    primary: bool,
    on_press: impl Fn() + 'static,
) -> View {
    let (bg, bg_hover, fg) = if primary {
        (ui::COMMIT, ui::COMMIT_HI, ui::ON_COMMIT)
    } else {
        (ui::CTL, ui::CTL_HOVER, ui::INK)
    };
    cmd_button(label, Some(glyph), bg, bg_hover, fg, on_press)
}

#[cfg(windows)]
fn ghost_button_icon(
    glyph: AnyElement,
    label: impl Into<String>,
    fg: u32,
    hover_bg: u32,
    on_press: impl Fn() + 'static,
) -> View {
    cmd_button(label, Some(glyph), ui::CTL, hover_bg, fg, on_press)
}


#[cfg(windows)]
fn ghost_button(label: impl Into<String>, fg: u32, hover_bg: u32, on_press: impl Fn() + 'static) -> View {
    cmd_button(label, None, ui::CTL, hover_bg, fg, on_press)
}

/// The one destructive action style: a soft red tile that turns solid red on
/// hover and press, with the label moving to `ON_BAD` so both states clear AA.
#[cfg(windows)]
fn danger_button(label: impl Into<String>, on_press: impl Fn() + 'static) -> View {
    let label: String = label.into();
    view()
        .group()
        .px_3()
        .py_1()
        .rounded(px(ui::R_CTL))
        .bg(rgb(ui::BAD_SOFT))
        .border_1()
        .border_color(rgb(ui::BAD))
        .cursor_pointer()
        .hover(|s| s.bg(rgb(ui::BAD)))
        .active(|s| s.bg(rgb(ui::BAD)))
        .focus_visible(|s| s.outline(px(1.0)).outline_color(rgb(ui::FOCUS)))
        .on_press(move || on_press())
        .child(
            text(label)
                .text_size(px(ui::T_BODY))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(rgb(ui::BAD))
                // The label follows the tile's own hover and press.
                .group_hover(|s| s.text_color(rgb(ui::ON_BAD)))
                .group_active(|s| s.text_color(rgb(ui::ON_BAD))),
        )
}

#[cfg(windows)]
fn section_card() -> View {
    view()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded(px(ui::R_TILE))
        .bg(rgb(ui::TILE))
        .border_1()
        .border_color(rgba(ui::EDGE_RGBA))
}

#[cfg(windows)]
fn section_title(title: &'static str) -> View {
    view().flex_row().items_center().child(
        text(title)
            .text_size(px(ui::T_LEAD))
            .font_weight(FontWeight::SEMIBOLD)
            .letter_spacing(px(-0.1))
            .text_color(rgb(ui::INK)),
    )
}

#[cfg(windows)]
fn text_field(value: Signal<String>, placeholder: &'static str) -> View {
    view()
        .px_3()
        .py_2()
        .rounded(px(ui::R_CTL))
        .bg(rgb(ui::CTL))
        .border_1()
        .border_color(rgba(ui::EDGE_HI_RGBA))
        .hover(|s| s.border_color(rgb(ui::FOCUS)))
        // The frame itself is not focusable: the ring follows the input in it.
        .focus_within(|s| s.border_color(rgb(ui::FOCUS)))
        .child(
            input()
                .value(value)
                .placeholder(placeholder)
                .text_color(rgb(ui::INK))
                .placeholder_color(rgb(ui::MUTE))
                .on_change(move |v: &str| value.set(v.to_string())),
        )
}

#[cfg(windows)]
fn header(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let copied = signal(false);
    let copied_token = signal(0u64);
    let copy_controller = controller.clone();
    let hud_controller = controller.clone();
    let pointer_controller = controller.clone();
    view()
        .flex_row()
        .items_center()
        .h(px(HEADER_LOGICAL_HEIGHT))
        .w_full()
        .px(px(16.0))
        .bg(rgb(ui::HEADER_BG))
        .border_b_1()
        .border_b_color(rgba(ui::EDGE_RGBA))
        // Brand: mark, wordmark, product chip.
        .child(
            view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap(px(10.0))
                .child(
                    view()
                        .flex()
                        .items_center()
                        .justify_center()
                        .w(px(28.0))
                        .h(px(28.0))
                        .rounded(px(ui::R_TILE))
                        .bg(rgb(ui::TILE))
                        .border_1()
                        .border_color(rgba(ui::HEADER_RING_RGBA))
                        .child(crate::icons::app_mark(16.0, ui::COMMIT)),
                )
                .child(
                    text(APP_TITLE)
                        .text_size(px(15.0))
                        .font_weight(FontWeight::SEMIBOLD)
                        .letter_spacing(px(-0.2))
                        .whitespace_nowrap()
                        .text_color(rgb(ui::INK)),
                )
                .child(
                    view()
                        .h(px(20.0))
                        .px(px(8.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(ui::R_CTL))
                        .border_1()
                        .border_color(rgba(ui::HEADER_RING_RGBA))
                        .child(
                            text("REMOTE DESKTOP")
                                .text_size(px(ui::T_MICRO))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(ui::MONO)
                                .letter_spacing(px(0.55))
                                .whitespace_nowrap()
                                .text_color(rgb(ui::MUTE)),
                        ),
                ),
        )
        // Hairline divider between brand and context.
        .child(
            view()
                .w(px(1.0))
                .h(px(20.0))
                .mx(px(14.0))
                .flex_shrink_0()
                .bg(rgba(ui::EDGE_RGBA)),
        )
        // Context: the ID another person reads out loud, plus live counts.
        .child(
            view()
                .flex_1()
                .flex_row()
                .items_center()
                .gap_2()
                .min_w(px(0.0))
                .overflow_hidden()
                .child(
                    view()
                        .h(px(26.0))
                        .min_w(px(0.0))
                        .max_w(px(232.0))
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .px(px(9.0))
                        .rounded(px(ui::R_TILE))
                        .bg(rgb(ui::TILE))
                        .border_1()
                        .border_color(rgba(ui::HEADER_RING_RGBA))
                        .child(chip_label("ID", ui::MUTE))
                        .child(
                            // Only the endpoint truncates when the window narrows;
                            // the copy button keeps its 20pt hit area.
                            view().flex_1().min_w(px(0.0)).overflow_hidden().child(
                                text(move || short_endpoint(&snapshot.get().endpoint_id))
                                    .truncate()
                                    .text_size(px(11.5))
                                    .font_family(ui::MONO)
                                    .tabular_nums()
                                    .text_color(rgb(ui::INK)),
                            ),
                        )
                        .child(
                            view()
                                .flex_shrink_0()
                                .flex()
                                .items_center()
                                .justify_center()
                                .w(px(20.0))
                                .h(px(20.0))
                                .rounded(px(ui::R_KBD))
                                .cursor_pointer()
                                .label(move || {
                                    SharedString::from(if copied.get() {
                                        "Device ID copied"
                                    } else {
                                        "Copy device ID"
                                    })
                                })
                                .bg(move || {
                                    if copied.get() {
                                        rgb(ui::GOOD_SOFT)
                                    } else {
                                        rgba(0u32)
                                    }
                                })
                                .hover(|s| s.bg(rgb(ui::CTL_HOVER)))
                                .focus_visible(|s| s.outline(px(1.0)).outline_color(rgb(ui::FOCUS)))
                                .on_press(move || {
                                    drop(set_clipboard_text(copy_controller.endpoint_id()));
                                    let token = copied_token.get_untracked().wrapping_add(1);
                                    copied_token.set(token);
                                    copied.set(true);
                                    spawn(async move {
                                        timer(std::time::Duration::from_millis(1200)).await;
                                        // A newer press owns the state now.
                                        if copied_token.get_untracked() == token {
                                            copied.set(false);
                                        }
                                    });
                                })
                                .child(when(
                                    move || copied.get(),
                                    move || crate::icons::check(14.0, ui::GOOD),
                                ))
                                .child(when(
                                    move || !copied.get(),
                                    move || crate::icons::copy(14.0, ui::MUTE),
                                )),
                        ),
                )
                .child(when(
                    move || snapshot.get().host_sessions > 0,
                    move || {
                        view()
                            .flex_shrink_0()
                            .flex_row()
                            .items_center()
                            .gap_1()
                            .child(
                                text(move || {
                                    let count = snapshot.get().host_sessions;
                                    if count == 1 {
                                        "1 VIEWER".to_string()
                                    } else {
                                        format!("{count} VIEWERS")
                                    }
                                })
                                .text_size(px(ui::T_MICRO))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(ui::MONO)
                                .letter_spacing(px(0.3))
                                .tabular_nums()
                                .text_color(rgb(ui::MUTE)),
                            )
                    },
                )),
        )
        // Status: share state, then the two view toggles.
        .child(
            view()
                .flex_shrink_0()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    view()
                        .h(px(26.0))
                        .min_w(px(104.0))
                        .flex_row()
                        .items_center()
                        .justify_center()
                        .gap_1()
                        .px_2()
                        .rounded_full()
                        .bg(move || {
                            if snapshot.get().hosting {
                                rgb(ui::GOOD_SOFT)
                            } else {
                                rgb(ui::CTL)
                            }
                        })
                        .border_1()
                        .border_color(move || {
                            if snapshot.get().hosting {
                                rgba(0x3FBF7355)
                            } else {
                                rgba(ui::HEADER_RING_RGBA)
                            }
                        })
                        .child(
                            view()
                                .w(px(7.0))
                                .h(px(7.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(move || {
                                    if snapshot.get().hosting {
                                        rgb(ui::GOOD)
                                    } else {
                                        rgb(ui::MUTE)
                                    }
                                }),
                        )
                        .child(
                            text(move || {
                                if snapshot.get().hosting {
                                    "Host online".to_string()
                                } else {
                                    "Host offline".to_string()
                                }
                            })
                            .whitespace_nowrap()
                            .text_size(px(11.5))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(move || {
                                if snapshot.get().hosting {
                                    rgb(ui::GOOD)
                                } else {
                                    rgb(ui::MUTE)
                                }
                            }),
                        ),
                )
                .child(header_icon_button(
                    kubai_icons_nsh::line::layout_dashboard(),
                    "Telemetry HUD",
                    move || snapshot.get().viewer.hud_visible,
                    move || hud_controller.toggle_hud(),
                ))
                .child(header_icon_button(
                    kubai_icons_nsh::line::mouse_pointer_click(),
                    "Mouse capture",
                    move || {
                        snapshot.get().viewer.connected
                            && snapshot.get().viewer.pointer_capture
                    },
                    move || pointer_controller.toggle_pointer_capture(),
                )),
        )
}

/// A 30x30 square icon button: the glyph tint (INK -> COMMIT) and the soft
/// tile both follow the state, and the icon carries its label for screen
/// readers.
#[cfg(windows)]
fn header_icon_button(
    glyph: impl Into<kubai_icons_nsh::LineSource> + 'static,
    label: &'static str,
    active: impl Fn() -> bool + Copy + 'static,
    on_press: impl Fn() + 'static,
) -> View {
    view()
        .flex_shrink_0()
        .w(px(30.0))
        .h(px(30.0))
        .flex()
        .items_center()
        .justify_center()
        .rounded(px(ui::R_CTL))
        .cursor_pointer()
        .bg(move || {
            if active() {
                rgb(ui::CTL)
            } else {
                rgba(0u32)
            }
        })
        .hover(|s| s.bg(rgb(ui::CTL_HOVER)))
        .active(|s| s.bg(rgb(ui::CTL_HOVER)).opacity(0.9))
        .focus_visible(|s| s.outline(px(1.0)).outline_color(rgb(ui::FOCUS)))
        .on_press(move || on_press())
        .child(crate::icons::toggle(
            glyph,
            16.0,
            label,
            active,
            ui::COMMIT,
            ui::INK,
        ))
}

#[cfg(windows)]
fn host_section(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let close_controller = controller.clone();
    let tray_controller = controller.clone();
    let tray_controller_off = controller.clone();
    let tray_controller_toggle = controller.clone();
    let autostart_toggle = controller.clone();
    let vdd_install_controller = controller.clone();
    let vdd_remove_controller = controller.clone();
    let vdd_side_controller = controller.clone();
    section_card()
        .child(section_title("Host"))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    view()
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_full()
                        .bg(move || {
                            if snapshot.get().hosting {
                                rgb(ui::GOOD)
                            } else {
                                rgb(ui::MUTE)
                            }
                        }),
                )
                .child(
                    text(move || snapshot.get().host_status)
                        .text_size(px(ui::T_BODY))
                        .text_color(rgb(ui::MUTE)),
                ),
        )
        .child(
            view()
                .flex_row()
                .gap_2()
                .items_center()
                .flex_wrap()
                .child(when(
                    move || !snapshot.get().hosting,
                    move || {
                        let controller = tray_controller.clone();
                        action_button("Start Host", true, move || {
                            controller.toggle_host();
                        })
                    },
                ))
                .child(when(
                    move || snapshot.get().hosting,
                    move || {
                        let controller = tray_controller_off.clone();
                        danger_button("Stop Host", move || {
                            controller.toggle_host();
                        })
                    },
                ))
                .child(action_button("Close Pairing", false, move || {
                    close_controller.close_pairing_window();
                })),
        )
        .child(
            view()
                .flex_col()
                .gap_2()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(status_dot(ui::MUTE))
                        .child(
                            text(move || {
                                let state = snapshot.get();
                                format!(
                                    "Viewers {} · {}",
                                    state.host_sessions,
                                    short_endpoint(&state.endpoint_id)
                                )
                            })
                            .text_size(px(ui::T_CAP))
                            .font_family(ui::MONO)
                            .tabular_nums()
                            .text_color(rgb(ui::MUTE)),
                        ),
                )
                .child(
                    view()
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .bg(move || {
                            if snapshot.get().minimize_to_tray {
                                rgb(ui::SEL)
                            } else {
                                rgb(ui::CTL)
                            }
                        })
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(move || {
                                if snapshot.get().minimize_to_tray {
                                    rgb(ui::SEL_HOVER)
                                } else {
                                    rgb(ui::CTL_HOVER)
                                }
                            })
                        })
                        .on_press(move || {
                            let now = snapshot.get_untracked().minimize_to_tray;
                            tray_controller_toggle.set_minimize_to_tray(!now);
                        })
                        .child(
                            text(move || {
                                if snapshot.get().minimize_to_tray {
                                    "Close to tray · On".to_string()
                                } else {
                                    "Close to tray · Off".to_string()
                                }
                            })
                            .text_size(px(ui::T_CAP))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(move || {
                                if snapshot.get().minimize_to_tray {
                                    rgb(ui::ON_SEL)
                                } else {
                                    rgb(ui::MUTE)
                                }
                            }),
                        ),
                )
                .child(
                    view()
                        .px_3()
                        .py_1()
                        .rounded_full()
                        .bg(move || {
                            if snapshot.get().autostart_enabled {
                                rgb(ui::SEL)
                            } else {
                                rgb(ui::CTL)
                            }
                        })
                        .cursor_pointer()
                        .hover(move |s| {
                            s.bg(move || {
                                if snapshot.get().autostart_enabled {
                                    rgb(ui::SEL_HOVER)
                                } else {
                                    rgb(ui::CTL_HOVER)
                                }
                            })
                        })
                        .on_press(move || {
                            let now = snapshot.get_untracked().autostart_enabled;
                            autostart_toggle.set_autostart(!now);
                        })
                        .child(
                            text(move || {
                                if snapshot.get().autostart_enabled {
                                    "Start at login · On".to_string()
                                } else {
                                    "Start at login · Off".to_string()
                                }
                            })
                            .text_size(px(ui::T_CAP))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(move || {
                                if snapshot.get().autostart_enabled {
                                    rgb(ui::ON_SEL)
                                } else {
                                    rgb(ui::MUTE)
                                }
                            }),
                        ),
                ),
        )
        .child(when(
            move || !snapshot.get().host_session_list.is_empty(),
            {
                let sessions = controller.clone();
                move || host_sessions_list(sessions.clone(), snapshot)
            },
        ))
        // Extended Display (SudoVDA) status card
        .child(
            view()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded(px(ui::R_CTL))
                .bg(rgb(ui::TILE))
                .border_1()
                .border_color(rgba(ui::EDGE_RGBA))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .justify_between()
                        .child(
                            view()
                                .flex_row()
                                .items_center()
                                .gap_2()
                                .child(status_dot(ui::MUTE))
                                .child(
                                    text("Extended display · SudoVDA")
                                        .text_size(px(ui::T_CAP))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(ui::INK)),
                                ),
                        )
                        .child(
                            text(move || {
                                let active = snapshot.get().vdd_active;
                                if active > 0 {
                                    format!("{active} active")
                                } else {
                                    "Idle".to_string()
                                }
                            })
                            .text_size(px(ui::T_MICRO))
                            .font_family(ui::MONO)
                            .tabular_nums()
                            .text_color(move || {
                                if snapshot.get().vdd_active > 0 {
                                    rgb(ui::GOOD)
                                } else {
                                    rgb(ui::MUTE)
                                }
                            }),
                        ),
                )
                .child(
                    text(move || snapshot.get().vdd_status)
                        .text_xs()
                        .text_color(rgb(ui::MUTE)),
                )
                .child(
                    view()
                        .flex_row()
                        .flex_wrap()
                        .gap_2()
                        .items_center()
                        .child(action_button("Install SudoVDA…", false, move || {
                            vdd_install_controller.open_vdd_install_page();
                        }))
                        .child(danger_button(
                            "Remove Virtual Displays",
                            move || {
                                vdd_remove_controller.remove_virtual_displays();
                            },
                        ))
                        .child(
                            view()
                                .px_3()
                                .py_1()
                                .rounded(px(ui::R_CTL))
                                .bg(rgb(ui::CTL))
                                .cursor_pointer()
                                .hover(|s| s.bg(rgb(ui::CTL_HOVER)))
                                .on_press(move || {
                                    vdd_side_controller.cycle_vdd_default_side();
                                })
                                .child(
                                    text(move || {
                                        format!("Side  {}", snapshot.get().vdd_side)
                                    })
                                    .text_size(px(ui::T_BODY))
                                    .text_color(rgb(ui::INK)),
                                ),
                        ),
                ),
        )
}

#[cfg(windows)]
fn pairing_section(
    controller: Arc<DesktopController>,
    snapshot: Signal<AppSnapshot>,
    qr_input: Signal<String>,
) -> impl IntoElement {
    let open_controller = controller.clone();
    section_card()
        .child(section_title("Pairing"))
        .child(when(
            move || snapshot.get().pairing.is_some(),
            move || {
                let controller = controller.clone();
                view()
                    .flex_col()
                    .gap_3()
                    .child(
                        view()
                            .flex_row()
                            .gap_3()
                            .items_center()
                            .child(
                                view()
                                    .p(px(10.0))
                                    .rounded(px(ui::R_TILE))
                                    .bg(rgb(0xFFFFFF))
                                    .child(dynamic(move || {
                                        let state = snapshot.get();
                                        let Some(pairing) = state.pairing.as_ref() else {
                                            return text("").into_element();
                                        };
                                        if pairing.qr_svg.is_empty() {
                                            let reason = pairing
                                                .qr_error
                                                .clone()
                                                .unwrap_or_else(|| "QR unavailable".to_string());
                                            return text(reason)
                                                .text_color(rgb(ui::BAD))
                                                .into_element();
                                        }
                                        svg(ImageSrc::svg_markup(&pairing.qr_svg))
                                            .w(px(168.0))
                                            .h(px(168.0))
                                            .into_element()
                                    })),
                            )
                            .child(
                                view()
                                    .flex_col()
                                    .gap_2()
                                    .flex_1()
                                    .child(
                                        text("Pairing PIN")
                                            .text_size(px(ui::T_MICRO))
                                            .letter_spacing(px(0.5))
                                            .text_color(rgb(ui::MUTE)),
                                    )
                                    .child(
                                        text(move || {
                                            let state = snapshot.get();
                                            state
                                                .pairing
                                                .as_ref()
                                                .map(|pairing| {
                                                    pairing
                                                        .pin
                                                        .chars()
                                                        .collect::<Vec<_>>()
                                                        .chunks(3)
                                                        .map(|c| c.iter().collect::<String>())
                                                        .collect::<Vec<_>>()
                                                        .join(" ")
                                                })
                                                .unwrap_or_default()
                                        })
                                        .text_2xl()
                                        .font_weight(FontWeight::BOLD)
                                        .font_family(ui::MONO)
                                        .tabular_nums()
                                        .text_color(rgb(ui::INK)),
                                    )
                                    .child(
                                        text(move || {
                                            let state = snapshot.get();
                                            state
                                                .pairing
                                                .as_ref()
                                                .map(pairing_countdown_line)
                                                .unwrap_or_default()
                                        })
                                        .text_size(px(ui::T_CAP))
                                        .font_family(ui::MONO)
                                        .tabular_nums()
                                        .text_color(rgb(ui::WARN)),
                                    ),
                            ),
                    )
                    .child(
                        text(move || {
                            let state = snapshot.get();
                            state
                                .pairing
                                .as_ref()
                                .map(|pairing| {
                                    if pairing.rotated {
                                        "PIN rotated after a failed attempt; QR ticket was reissued.".to_string()
                                    } else {
                                        "Scan the QR ticket (60 s) or type the 6-digit PIN on the other device. Match the 4-digit SAS before approving.".to_string()
                                    }
                                })
                                .unwrap_or_default()
                        })
                        .text_color(rgb(ui::MUTE))
                        .text_xs(),
                    )
                    .child(
                        view().flex_row().gap_2().child(action_button(
                            "Regenerate Window",
                            false,
                            move || {
                                if let Err(err) = controller.open_pairing_window() {
                                    log::warn!("regenerate pairing window: {err}");
                                }
                            },
                        )),
                    )
            },
        ))
        .child(when(
            move || snapshot.get().pairing.is_none(),
            move || {
                view().flex_col().gap_2()
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .rounded_full()
                            .bg(rgb(ui::CTL))
                            .child(status_dot(ui::MUTE))
                            .child(
                                text("No device is waiting to pair")
                                    .text_size(px(ui::T_CAP))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(ui::MUTE)),
                            ),
                    )
                    .child(
                        text("Start Host, then Open Pairing to show a QR + 6-digit PIN.")
                            .text_color(rgb(ui::MUTE))
                            .text_xs(),
                    )
                    .child({
                        let controller = open_controller.clone();
                        action_button("Open Pairing", true, move || {
                            if let Err(err) = controller.open_pairing_window() {
                                log::warn!("open pairing: {err}");
                            }
                        })
                    })
            },
        ))
        .child(
            text("Viewer QR payload")
                .text_size(px(ui::T_MICRO))
                .letter_spacing(px(0.5))
                .text_color(rgb(ui::MUTE)),
        )
        .child(text_field(qr_input, "Paste QR pairing JSON"))
}

#[cfg(windows)]
fn pairing_countdown_line(pairing: &PairingUi) -> String {
    let now = Instant::now();
    let countdown = pairing_view::PairingCountdown::start(pairing.opened_at);
    let window = countdown.window_remaining_secs(now);
    let qr = countdown.qr_remaining_secs(now);
    format!(
        "window {}s | QR ticket {}{}",
        window,
        qr,
        if countdown.qr_expired(now) {
            " (expired)"
        } else {
            ""
        }
    )
}

#[cfg(windows)]
fn approvals_section(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let seed_controller = controller.clone();
    section_card()
        .child(section_title("Incoming peer approval · SAS"))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(status_dot(ui::WARN))
                .child(
                    text(move || {
                        let pending = snapshot.get().pending_approvals.len();
                        if pending == 0 {
                            "No pending pairing requests".to_string()
                        } else {
                            format!("{pending} pending — compare the 4-digit SAS with the other device")
                        }
                    })
                    .text_color(rgb(ui::MUTE))
                    .text_xs(),
                ),
        )
        .child(each(
            move || snapshot.get().pending_approvals,
            |pending| pending.id,
            move |pending, _index| {
                let approve_controller = seed_controller.clone();
                let auto_approve_controller = seed_controller.clone();
                let reject_controller = seed_controller.clone();
                view()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(ui::R_CTL))
                    .bg(rgb(ui::TILE))
                    .border_1()
                    .border_color(rgba(ui::EDGE_RGBA))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                text(move || pending.get().device_name.clone())
                                    .text_sm()
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .text_color(rgb(ui::INK)),
                            )
                            .child(
                                text(move || {
                                    pairing_view::pair_mode_label(pending.get().mode).to_string()
                                })
                                .text_size(px(ui::T_MICRO))
                                .text_color(rgb(ui::MUTE)),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .gap_3()
                            .child(
                                view()
                                    .flex_col()
                                    .gap_1()
                                    .child(chip_label("SAS", ui::MUTE))
                                    .child(
                                        text(move || format!("{:04}", pending.get().sas))
                                            .text_2xl()
                                            .font_weight(FontWeight::BOLD)
                                            .font_family(ui::MONO)
                                            .tabular_nums()
                                            .text_color(rgb(ui::INK)),
                                    ),
                            )
                            .child(
                                view()
                                    .flex_col()
                                    .gap_1()
                                    .flex_1()
                                    .child(chip_label("ENDPOINT", ui::MUTE))
                                    .child(
                                        text(move || short_endpoint(&pending.get().endpoint_id))
                                            .text_size(px(ui::T_CAP))
                                            .font_family(ui::MONO)
                                            .text_color(rgb(ui::MUTE)),
                                    ),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(action_button("Approve (SAS matches)", true, move || {
                                approve_controller.approve_pairing(
                                    pending.get_untracked().id,
                                    PeerPermissions::DEFAULT_PAIRED.bits(),
                                );
                            }))
                            .child(action_button("Approve & auto-approve", false, move || {
                                auto_approve_controller.approve_pairing(
                                    pending.get_untracked().id,
                                    app::always_allow_permissions(PeerPermissions::DEFAULT_PAIRED),
                                );
                            }))
                            .child(danger_button("Reject", move || {
                                reject_controller
                                    .approve_pairing(pending.get_untracked().id, 0);
                            })),
                    )
            },
        ))
}

#[cfg(windows)]
fn relay_section(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>, setting: Signal<String>) -> View {
    section_card()
        .child(section_title("Network"))
        .child(text(move || snapshot.get().relay_status.clone()).text_color(rgb(ui::MUTE)).text_sm())
        .child(text_field(setting, "https://relay.example.org"))
        .child(view().flex_row().gap_1().flex_wrap()
            .child(action_button("Default", false, move || setting.set(String::new())))
            .child(action_button("LAN only", false, move || setting.set("lan".to_string())))
            .child(action_button("Apply", true, move || controller.apply_relay(&setting.get_untracked()))))
        .child(text("Applying ends active sessions. Clear the URL for the default relay.")
            .text_xs().text_color(rgb(ui::MUTE)))
}

#[cfg(windows)]
fn peers_section(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let row_controller = controller.clone();
    section_card()
        .child(section_title("Paired devices"))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(status_dot(ui::MUTE))
                .child(
                    text(move || {
                        let peers = &snapshot.get().peers;
                        if peers.is_empty() {
                            "No paired devices yet".to_string()
                        } else {
                            format!("{} paired device(s)", peers.len())
                        }
                    })
                    .text_color(rgb(ui::MUTE))
                    .text_xs(),
                ),
        )
        .child(each(
            move || snapshot.get().peers,
            |peer| peer.endpoint_id.clone(),
            move |peer, _index| {
                let connect_controller = row_controller.clone();
                let revoke_controller = row_controller.clone();
                let perm_controller = row_controller.clone();
                let audio_controller = row_controller.clone();
                let transfer_controller = row_controller.clone();
                let send_peer_controller = row_controller.clone();
                view()
                    .flex_col()
                    .gap_2()
                    .p_3()
                    .rounded(px(ui::R_CTL))
                    .bg(rgb(ui::TILE))
                    .border_1()
                    .border_color(rgba(ui::EDGE_RGBA))
                    .hover(|s| s.border_color(rgba(ui::EDGE_HI_RGBA)))
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .gap_2()
                            .child(
                                view().flex_1().overflow_hidden().child(
                                    text(move || peer.get().display_name.clone())
                                        .truncate()
                                        .text_sm()
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(rgb(ui::INK)),
                                ),
                            )
                            .child(
                                view()
                                    .flex_shrink_0()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_1()
                                    .rounded_full()
                                    .bg(move || {
                                        if peer.get().online {
                                            rgb(ui::GOOD_SOFT)
                                        } else {
                                            rgb(ui::CTL)
                                        }
                                    })
                                    .child(
                                        view()
                                            .w(px(6.0))
                                            .h(px(6.0))
                                            .rounded_full()
                                            .bg(move || {
                                                if peer.get().online {
                                                    rgb(ui::GOOD)
                                                } else {
                                                    rgb(ui::MUTE)
                                                }
                                            }),
                                    )
                                    .child(
                                        text(move || {
                                            if peer.get().online {
                                                "ONLINE".to_string()
                                            } else {
                                                "OFFLINE".to_string()
                                            }
                                        })
                                        .text_xs()
                                        .text_color(move || {
                                            if peer.get().online {
                                                rgb(ui::GOOD)
                                            } else {
                                                rgb(ui::MUTE)
                                            }
                                        }),
                                    ),
                            ),
                    )
                    .child(
                        view()
                            .flex_row()
                            .items_center()
                            .justify_between()
                            .child(
                                text(move || short_endpoint(&peer.get().endpoint_id))
                                    .text_size(px(ui::T_CAP))
                                    .font_family(ui::MONO)
                                    .text_color(rgb(ui::MUTE)),
                            )
                            .child(
                                text(move || {
                                    let bits = peer.get().permissions;
                                    let count = (0..7).filter(|bit| bits & (1 << bit) != 0).count();
                                    match count {
                                        0 => "no permissions".to_string(),
                                        7 => "full access".to_string(),
                                        n => format!("{n} of 7 permissions"),
                                    }
                                })
                                .text_size(px(ui::T_CAP))
                                .text_color(rgb(ui::MUTE)),
                            ),
                    )
                    .child(perm_group(
                        "SCREEN",
                        &[
                            (0x01, "View"),
                            (0x02, "Control"),
                            (0x04, "Display"),
                            (0x08, "Clipboard"),
                        ],
                        peer,
                        perm_controller.clone(),
                    ))
                    .child(perm_group(
                        "SESSION",
                        &[
                            (PeerPermissions::AUDIO.bits(), "Audio"),
                            (PeerPermissions::FILE_TRANSFER.bits(), "Files"),
                            (PeerPermissions::UNATTENDED.bits(), "Auto-approve"),
                        ],
                        peer,
                        perm_controller.clone(),
                    ))
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(each(
                                move || snapshot.get().audio.into_iter().filter(|a| a.host && a.peer == peer.get().endpoint_id).collect::<Vec<_>>(),
                                |audio| audio.id,
                                move |audio, _| audio_controls(audio_controller.clone(), audio),
                            ))
                            .child(ghost_button_icon(
                                crate::icons::upload(14.0, ui::INK).into_element(),
                                "Send file",
                                ui::INK,
                                ui::CTL_HOVER,
                                move || {
                                    let peer_id = peer.get_untracked().endpoint_id;
                                    pick_and_send(
                                        send_peer_controller.host_transfer_session(&peer_id),
                                        send_peer_controller.clone(),
                                    );
                                },
                            ))
                            .child(action_button_icon(
                                crate::icons::link(14.0, ui::ON_COMMIT).into_element(),
                                "Connect",
                                true,
                                move || {
                                    let id = peer.get_untracked().endpoint_id;
                                    if let Err(err) = connect_controller.connect_peer(&id) {
                                        connect_controller.record(format!("Connect failed: {err}"));
                                    }
                                },
                            ))
                            .child(danger_button("Revoke", move || {
                                let id = peer.get_untracked().endpoint_id;
                                revoke_controller.request_revoke(&id);
                            })),
                    )
                    .child(each(
                        move || snapshot.get().transfers.into_iter().filter(|t| t.peer == peer.get().endpoint_id && !t.state.finished()).collect::<Vec<_>>(),
                        |transfer| transfer.id,
                        move |transfer, _| transfer_row(transfer_controller.clone(), transfer),
                    ))
            },
        ))
}

#[cfg(windows)]
fn perm_button(
    peer: ReadSignal<PeerUi>,
    bit: u8,
    label: &'static str,
    controller: Arc<DesktopController>,
) -> AnyElement {
    let toggle_controller = controller;
    view()
        .px(px(7.0))
        .py(px(2.0))
        .rounded_full()
        .cursor_pointer()
        .bg(move || {
            let p = peer.get();
            if p.permissions & bit != 0 {
                rgb(ui::SEL)
            } else {
                rgb(ui::CTL)
            }
        })
        .hover(move |s| {
            s.bg(move || {
                if peer.get().permissions & bit != 0 {
                    rgb(ui::SEL_HOVER)
                } else {
                    rgb(ui::CTL_HOVER)
                }
            })
        })
        .on_press(move || {
            let p = peer.get_untracked();
            let next = if p.permissions & bit != 0 {
                p.permissions & !bit
            } else {
                p.permissions | bit
            };
            if let Err(err) = toggle_controller.set_peer_permissions(&p.endpoint_id, next) {
                log::warn!("set permissions: {err}");
            }
        })
        .child(
            text(label)
                .text_size(px(ui::T_MICRO))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || {
                    let p = peer.get();
                    if p.permissions & bit != 0 {
                        rgb(ui::ON_SEL)
                    } else {
                        rgb(ui::MUTE)
                    }
                }),
        )
        .into_element()
}

/// One labelled permission row: a fixed-width caption keeps every chip of a
/// peer tile aligned, so a 4-chip row never wraps unevenly at 360pt.
#[cfg(windows)]
fn perm_group(
    label: &'static str,
    items: &[(u8, &'static str)],
    peer: ReadSignal<PeerUi>,
    controller: Arc<DesktopController>,
) -> View {
    let mut chips = view().flex_row().flex_wrap().items_center().gap_1();
    for (bit, name) in items {
        chips = chips.child(perm_button(peer, *bit, name, controller.clone()));
    }
    view()
        .flex_row()
        .items_start()
        .gap_2()
        .child(
            view()
                .w(px(48.0))
                .pt(px(4.0))
                .flex_shrink_0()
                .child(
                    text(label)
                        .text_size(px(9.5))
                        .letter_spacing(px(0.6))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(ui::MUTE)),
                ),
        )
        .child(chips)
}

#[cfg(windows)]
fn toggle_chip(
    label: &'static str,
    active: impl Fn() -> bool + Copy + 'static,
    on_press: impl Fn() + 'static,
) -> View {
    view()
        .px_3()
        .py_1()
        .rounded_full()
        .cursor_pointer()
        .bg(move || {
            if active() {
                rgb(ui::SEL)
            } else {
                rgb(ui::CTL)
            }
        })
        .hover(move |s| {
            s.bg(move || {
                if active() {
                    rgb(ui::SEL_HOVER)
                } else {
                    rgb(ui::CTL_HOVER)
                }
            })
        })
        .on_press(move || on_press())
        .child(
            text(label)
                .text_size(px(ui::T_BODY))
                .font_weight(FontWeight::SEMIBOLD)
                .text_color(move || {
                    if active() {
                        rgb(ui::ON_SEL)
                    } else {
                        rgb(ui::MUTE)
                    }
                }),
        )
}

#[cfg(windows)]
fn viewer_section(
    controller: Arc<DesktopController>,
    snapshot: Signal<AppSnapshot>,
    endpoint_input: Signal<String>,
    pin_input: Signal<String>,
    qr_input: Signal<String>,
) -> View {
    let pin_controller = controller.clone();
    let qr_controller = controller.clone();
    let connect_controller = controller.clone();
    let disconnect_controller = controller.clone();
    let raw_controller = controller.clone();
    let hud_controller = controller.clone();
    let multi_controller = controller.clone();
    let pointer_controller = controller.clone();
    let monitor_controller = controller.clone();
    let prev_controller = controller.clone();
    let next_controller = controller.clone();
    section_card()
        .child(section_title("Viewer"))
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .child(
                    view()
                        .w(px(8.0))
                        .h(px(8.0))
                        .rounded_full()
                        .bg(move || {
                            let viewer = &snapshot.get().viewer;
                            if viewer.connected {
                                rgb(ui::GOOD)
                            } else if viewer.connecting || viewer.reconnecting {
                                rgb(ui::WARN)
                            } else {
                                rgb(ui::MUTE)
                            }
                        }),
                )
                .child(
                    text(move || {
                        let state = snapshot.get();
                        format!(
                            "{}  ·  peer: {}",
                            state.viewer.status,
                            if state.viewer.peer_name.is_empty() {
                                "—".to_string()
                            } else {
                                state.viewer.peer_name.clone()
                            }
                        )
                    })
                    .text_size(px(ui::T_CAP))
                    .font_weight(FontWeight::SEMIBOLD)
                    .text_color(move || {
                        let viewer = &snapshot.get().viewer;
                        if viewer.connected {
                            rgb(ui::GOOD)
                        } else if viewer.connecting || viewer.reconnecting {
                            rgb(ui::WARN)
                        } else {
                            rgb(ui::MUTE)
                        }
                    }),
                ),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_3()
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(chip_label("SAS", ui::MUTE))
                        .child(
                            text(move || {
                                snapshot
                                    .get()
                                    .viewer
                                    .sas
                                    .map(|sas| format!("{sas:04}"))
                                    .unwrap_or_else(|| "————".to_string())
                            })
                            .text_sm()
                            .font_weight(FontWeight::BOLD)
                            .font_family(ui::MONO)
                            .tabular_nums()
                            .text_color(rgb(ui::INK)),
                        ),
                )
                .child(when(
                    move || snapshot.get().viewer.connected,
                    move || {
                        view()
                            .flex_row()
                            .items_center()
                            .gap_2()
                            .child(chip_label("HOST OFFERS", ui::MUTE))
                            .child(
                                view().flex_1().overflow_hidden().child(
                                    text(move || {
                                        let bits = snapshot.get().viewer.host_capabilities;
                                        let mut names = Vec::new();
                                        if bits & 1 != 0 {
                                            names.push("screen");
                                        }
                                        if bits & 2 != 0 {
                                            names.push("input");
                                        }
                                        if bits & 4 != 0 {
                                            names.push("extra display");
                                        }
                                        if bits & 0x10 != 0 {
                                            names.push("raw keys");
                                        }
                                        if bits & 0x20 != 0 {
                                            names.push("system audio");
                                        }
                                        if bits & 0x40 != 0 {
                                            names.push("microphone");
                                        }
                                        if bits & 0x80 != 0 {
                                            names.push("files");
                                        }
                                        if names.is_empty() {
                                            "no optional features".to_string()
                                        } else {
                                            names.join(" · ")
                                        }
                                    })
                                    .truncate()
                                    .text_xs()
                                    .text_color(rgb(ui::MUTE)),
                                ),
                            )
                    },
                )),
        )
        .child(
            view()
                .flex_col()
                .gap_2()
                .child(text_field(
                    endpoint_input,
                    "Host EndpointId (or pick a paired device)",
                ))
                .child(text_field(pin_input, "6-digit pairing PIN"))
                .child(
                    view()
                        .flex_row()
                        .gap_2()
                        .flex_wrap()
                        .child(action_button("Pair with PIN", true, move || {
                            let pin = pin_input.get_untracked();
                            let endpoint = endpoint_input.get_untracked();
                            if let Err(err) = pin_controller.pair_with_pin(&endpoint, &pin) {
                                pin_controller.record(format!("Pair with PIN failed: {err}"));
                            }
                        }))
                        .child(action_button("Pair with QR payload", false, move || {
                            let qr = qr_input.get_untracked();
                            if let Err(err) = qr_controller.pair_with_qr_text(&qr) {
                                qr_controller.record(format!("Pair with QR failed: {err}"));
                            }
                        }))
                        .child(action_button("Connect paired peer", true, move || {
                            let endpoint = endpoint_input.get_untracked();
                            if let Err(err) = connect_controller.connect_peer(&endpoint) {
                                connect_controller.record(format!("Connect failed: {err}"));
                            }
                        }))
                        .child(danger_button("Disconnect", move || {
                            disconnect_controller.disconnect_viewer();
                        })),
                ),
        )
        // Monitor switcher
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(action_button("◀ Prev", false, move || {
                    prev_controller.cycle_monitor(-1);
                }))
                .child(
                    text(move || {
                        let state = snapshot.get();
                        if state.viewer.monitors.is_empty() {
                            "MONITORS —".to_string()
                        } else {
                            format!(
                                "MON {}/{} · ACTIVE {}",
                                state
                                    .viewer
                                    .current_monitor()
                                    .unwrap_or(state.viewer.active_monitor),
                                state.viewer.monitors.len(),
                                state.viewer.active_monitor
                            )
                        }
                    })
                    .text_xs()
                    .font_family(ui::MONO)
                    .text_color(rgb(ui::INK)),
                )
                .child(action_button("Next ▶", false, move || {
                    next_controller.cycle_monitor(1);
                })),
        )
        .child(each(
            move || snapshot.get().viewer.monitors,
            |monitor| monitor.id,
            move |monitor, _index| monitor_button(monitor, monitor_controller.clone()),
        ))
        .child(
            view()
                .flex_col()
                .gap_1()
                .child(chip_label("STREAM QUALITY", ui::MUTE))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .flex_wrap()
                        .child(toggle_chip(
                            "Full",
                            {
                                let snapshot = snapshot;
                                move || snapshot.get().viewer.quality == StreamQuality::Full
                            },
                            {
                                let controller = controller.clone();
                                move || controller.set_quality(StreamQuality::Full)
                            },
                        ))
                        .child(toggle_chip(
                            "Balanced",
                            {
                                let snapshot = snapshot;
                                move || snapshot.get().viewer.quality == StreamQuality::Balanced
                            },
                            {
                                let controller = controller.clone();
                                move || controller.set_quality(StreamQuality::Balanced)
                            },
                        ))
                        .child(toggle_chip(
                            "Saver",
                            {
                                let snapshot = snapshot;
                                move || snapshot.get().viewer.quality == StreamQuality::Saver
                            },
                            {
                                let controller = controller.clone();
                                move || controller.set_quality(StreamQuality::Saver)
                            },
                        ))
                        .child(
                            text(move || snapshot.get().viewer.quality.detail())
                                .text_xs()
                                .text_color(rgb(ui::MUTE)),
                        ),
                ),
        )
        .child(
            view()
                .flex_row()
                .gap_2()
                .flex_wrap()
                .child(toggle_chip(
                    "Raw Scancode",
                    {
                        let snapshot = snapshot;
                        move || snapshot.get().viewer.raw_scancode
                    },
                    move || {
                        raw_controller.toggle_raw_scancode();
                    },
                ))
                .child(toggle_chip(
                    "Telemetry HUD",
                    {
                        let snapshot = snapshot;
                        move || snapshot.get().viewer.hud_visible
                    },
                    move || {
                        hud_controller.toggle_hud();
                    },
                ))
                .child(toggle_chip(
                    "1-Window-Per-Monitor",
                    {
                        let snapshot = snapshot;
                        move || snapshot.get().viewer.multi_window
                    },
                    move || {
                        multi_controller.toggle_multi_window();
                    },
                ))
                .child(toggle_chip(
                    "Mouse Capture",
                    {
                        let snapshot = snapshot;
                        move || snapshot.get().viewer.pointer_capture
                    },
                    move || {
                        pointer_controller.toggle_pointer_capture();
                    },
                )),
        )
        .child(
            text("Hotkeys  Ctrl+Alt+1–9 monitor · Ctrl+Alt+←/→ prev/next · Ctrl+Alt+Shift+D HUD · Ctrl+Alt+Shift+R Raw scancode")
                .text_size(px(ui::T_MICRO))
                .text_color(rgb(ui::MUTE)),
        )
        .child(when(
            move || snapshot.get().viewer.connected,
            move || {
                view()
                    .flex_col()
                    .gap_1()
                    .child(
                        text(move || {
                            let state = snapshot.get();
                            let viewer = &state.viewer;
                            format!(
                                "Input: {} · Mouse: {} · HUD: {} · {} window(s)",
                                state.input_mode_label,
                                if viewer.pointer_capture { "capturing" } else { "off" },
                                if viewer.hud_visible { "on" } else { "off" },
                                viewer.open_monitor_windows.len()
                            )
                        })
                        .text_color(rgb(ui::MUTE))
                        .text_xs(),
                    )
                    .child(
                        text(move || {
                            let state = snapshot.get();
                            format!(
                                "Codec: {} · Clipboard events: {} · Zero-copy: {}",
                                state.viewer.hud.codec,
                                state.viewer.clipboard_events,
                                state.viewer.viewport.zero_copy_imported
                            )
                        })
                        .text_color(rgb(ui::MUTE))
                        .text_xs(),
                    )
            },
        ))
}

#[cfg(windows)]
fn monitor_button(
    monitor: ReadSignal<MonitorUi>,
    controller: Arc<DesktopController>,
) -> AnyElement {
    view()
        .px_3()
        .py_1()
        .rounded_full()
        .cursor_pointer()
        .bg(move || {
            let info = monitor.get();
            if info.is_primary {
                rgb(ui::SEL)
            } else {
                rgb(ui::CTL)
            }
        })
        .hover(move |s| {
            s.bg(move || {
                if monitor.get().is_primary {
                    rgb(ui::SEL_HOVER)
                } else {
                    rgb(ui::CTL_HOVER)
                }
            })
        })
        .on_press(move || {
            let info = monitor.get_untracked();
            controller.select_monitor(info.id);
        })
        .child(
            text(move || {
                let info = monitor.get();
                format!(
                    "Display {} · {} · {}x{}",
                    info.id, info.name, info.width, info.height
                )
            })
            .text_size(px(ui::T_CAP))
            .font_weight(FontWeight::SEMIBOLD)
            .font_family(ui::MONO)
            .tabular_nums()
            .text_color(move || {
                let info = monitor.get();
                if info.is_primary {
                    rgb(ui::ON_SEL)
                } else {
                    rgb(ui::MUTE)
                }
            }),
        )
        .into_element()
}

#[cfg(windows)]
fn activity_section(snapshot: Signal<AppSnapshot>) -> View {
    section_card()
        .child(section_title("Activity log"))
        .child(
            text(move || {
                let logs = snapshot.get().logs;
                let start = logs.len().saturating_sub(8);
                logs[start..].join("\n")
            })
            .text_xs()
            .font_family(ui::MONO)
            .text_color(rgb(ui::MUTE)),
        )
}

#[cfg(windows)]
fn hud_stat(
    label: &'static str,
    value: impl Fn() -> String + Copy + 'static,
    color: u32,
) -> View {
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .px_2()
        .py_1()
        .rounded(px(ui::R_CTL))
        .bg(rgb(ui::TILE))
        .border_1()
        .border_color(rgba(ui::EDGE_RGBA))
        .child(
            text(label)
                .text_size(px(ui::T_MICRO))
                .font_family(ui::MONO)
                .letter_spacing(px(0.5))
                .text_color(rgb(ui::MUTE)),
        )
        .child(
            text(value)
                .text_size(px(ui::T_CAP))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(ui::MONO)
                .tabular_nums()
                .text_color(rgb(color)),
        )
}

#[cfg(windows)]
fn human_bytes(bytes: u64) -> String {
    const UNITS: [&str; 4] = ["B", "KB", "MB", "GB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1024.0 && unit + 1 < UNITS.len() {
        value /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{bytes} B")
    } else {
        format!("{value:.1} {}", UNITS[unit])
    }
}

#[cfg(windows)]
fn transfer_state_label(state: TransferState) -> &'static str {
    match state {
        TransferState::Hashing => "Hashing…",
        TransferState::Confirm => "Waiting for approval",
        TransferState::Waiting => "Waiting for receiver",
        TransferState::Transferring => "Transferring",
        TransferState::Saving => "Saving",
        TransferState::Complete => "Complete",
        TransferState::Failed => "Failed",
        TransferState::Cancelled => "Cancelled",
    }
}

#[cfg(windows)]
fn transfer_progress(info: &TransferInfo) -> f32 {
    if info.total == 0 {
        return if info.state == TransferState::Complete {
            1.0
        } else {
            0.0
        };
    }
    (info.bytes as f32 / info.total as f32).clamp(0.0, 1.0)
}

/// Live host viewer list: one row per accepted host connection (main viewer
/// or secondary monitor window) with session-local input pause and kick.
#[cfg(windows)]
fn host_sessions_list(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    view()
        .flex_col()
        .gap_1()
        .child(
            text("Active viewers")
                .text_size(px(ui::T_MICRO))
                .font_weight(FontWeight::SEMIBOLD)
                .font_family(ui::MONO)
                .letter_spacing(px(0.3))
                .text_color(rgb(ui::MUTE)),
        )
        .child(each(
            move || snapshot.get().host_session_list,
            |session| session.id,
            move |session, _| host_session_row(controller.clone(), session),
        ))
}

#[cfg(windows)]
fn host_session_row(controller: Arc<DesktopController>, session: ReadSignal<HostSessionUi>) -> View {
    let pause = controller.clone();
    let resume = controller.clone();
    let kick = controller;
    view()
        .flex_col()
        .gap_1()
        .p_2()
        .rounded(px(ui::R_CTL))
        .bg(rgb(ui::CTL))
        .border_1()
        .border_color(rgba(ui::EDGE_RGBA))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view().flex_1().overflow_hidden().child(
                        text(move || session.get().peer_name.clone())
                            .truncate()
                            .text_sm()
                            .text_color(rgb(ui::INK)),
                    ),
                )
                .child(
                    text(move || {
                        session
                            .get()
                            .monitor_id
                            .map_or_else(|| "MON —".to_string(), |id| format!("MON {id}"))
                    })
                    .flex_shrink_0()
                    .text_size(px(ui::T_MICRO))
                    .font_family(ui::MONO)
                    .text_color(rgb(ui::MUTE)),
                ),
        )
        .child(
            text(move || {
                let s = session.get();
                let mut detail = format!(
                    "{} · {}s",
                    short_endpoint(&s.peer_id),
                    s.connected_secs
                );
                if !s.has_control {
                    detail.push_str(" · view only");
                }
                if s.input_blocked {
                    detail.push_str(" · input paused");
                }
                detail
            })
            .text_size(px(ui::T_MICRO))
            .font_family(ui::MONO)
            .tabular_nums()
            .text_color(rgb(ui::MUTE)),
        )
        .child(
            view()
                .flex_row()
                .items_center()
                .gap_2()
                .flex_wrap()
                .child(when(
                    move || session.get().has_control && !session.get().input_blocked,
                    move || {
                        let pause = pause.clone();
                        action_button("Pause input", false, move || {
                            pause.set_host_session_input_blocked(session.get_untracked().id, true);
                        })
                    },
                ))
                .child(when(
                    move || session.get().has_control && session.get().input_blocked,
                    move || {
                        let resume = resume.clone();
                        action_button("Resume input", false, move || {
                            resume.set_host_session_input_blocked(session.get_untracked().id, false);
                        })
                    },
                ))
                .child(ghost_button("Disconnect", ui::BAD, ui::BAD_SOFT, move || {
                    kick.disconnect_host_session(session.get_untracked().id);
                })),
        )
}

/// One compact transfer row: name, direction, progress and the actions the
/// current state allows.
#[cfg(windows)]
fn transfer_row(controller: Arc<DesktopController>, info: ReadSignal<TransferInfo>) -> View {
    let accept = controller.clone();
    let decline = controller.clone();
    let cancel = controller;
    view()
        .flex_col()
        .gap_1()
        .p_2()
        .rounded(px(ui::R_CTL))
        .bg(rgb(ui::TILE))
        .border_1()
        .border_color(rgba(ui::EDGE_RGBA))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view().flex_1().overflow_hidden().flex_row().items_center().gap_1()
                        .child({
                            let incoming = info.get_untracked().incoming;
                            view().flex_shrink_0().child(if incoming {
                                crate::icons::download(14.0, ui::MUTE).into_element()
                            } else {
                                crate::icons::upload(14.0, ui::MUTE).into_element()
                            })
                        })
                        .child(
                            view().overflow_hidden().child(
                                text(move || info.get().name.clone())
                                    .truncate()
                                    .text_sm()
                                    .text_color(rgb(ui::INK)),
                            ),
                        ),
                )
                .child(
                    text(move || transfer_state_label(info.get().state))
                        .text_size(px(ui::T_MICRO))
                        .flex_shrink_0()
                        .text_color(rgb(ui::MUTE)),
                ),
        )
        .child(
            view()
                .flex_col()
                .gap_1()
                .child(
                    view()
                        .w_full()
                        .h(px(4.0))
                        .rounded_full()
                        .bg(rgba(ui::EDGE_RGBA))
                        .overflow_hidden()
                        .child(
                            view()
                                .h(px(4.0))
                                .rounded_full()
                                .bg(move || {
                                    let transfer = info.get();
                                    if transfer.state == TransferState::Failed {
                                        rgb(ui::BAD)
                                    } else {
                                        rgb(ui::GOOD)
                                    }
                                })
                                .w(move || relative(transfer_progress(&info.get()))),
                        ),
                )
                .child(
                    text(move || {
                        let transfer = info.get();
                        let mut line = format!(
                            "{} / {}",
                            human_bytes(transfer.bytes),
                            human_bytes(transfer.total)
                        );
                        if transfer.resumed > 0 {
                            line.push_str(&format!(" · resumed {}", human_bytes(transfer.resumed)));
                        }
                        if let Some(error) = &transfer.error {
                            line.push_str(&format!(" · {error}"));
                        }
                        line
                    })
                    .text_size(px(ui::T_MICRO))
                    .font_family(ui::MONO)
                    .tabular_nums()
                    .text_color(rgb(ui::MUTE)),
                ),
        )
        .child(when(
            move || info.get().state == TransferState::Confirm,
            move || {
                let yes = accept.clone();
                let no = decline.clone();
                view()
                    .flex_row()
                    .gap_2()
                    .child(action_button("Accept", true, move || {
                        yes.answer_transfer(info.get_untracked().id, true);
                    }))
                    .child(action_button("Decline", false, move || {
                        no.answer_transfer(info.get_untracked().id, false);
                    }))
            },
        ))
        // Only a running transfer can be cancelled; while a decision is
        // pending the Accept/Decline pair is the whole choice set.
        .child(when(
            move || {
                matches!(
                    info.get().state,
                    TransferState::Hashing
                        | TransferState::Waiting
                        | TransferState::Transferring
                        | TransferState::Saving
                )
            },
            move || {
                let abort = cancel.clone();
                ghost_button("Cancel", ui::BAD, ui::BAD_SOFT, move || {
                    abort.cancel_transfer(info.get_untracked().id);
                })
            },
        ))
}

/// Resolve which session a "Send file" press should use, then hand the picked
/// paths to the transfer hub (hashing happens off the UI thread).
#[cfg(windows)]
fn pick_and_send(session: Option<u64>, sender: Arc<DesktopController>) {
    let Some(session) = session else {
        log::warn!("Send file: no live session for this peer");
        return;
    };
    let files = crate::file_picker::pick_files(main_hwnd(), "Send file");
    for path in files {
        if let Err(err) = sender.send_file(session, &path) {
            log::warn!("send file {}: {err}", path.display());
        }
    }
}

#[cfg(windows)]
fn transfers_section(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let send = controller.clone();
    section_card()
        .child(section_title("File transfers"))
        .child(
            text(move || {
                let snapshot = snapshot.get();
                if snapshot.transfer_sessions.is_empty() {
                    "Connect a device to send or receive files".to_string()
                } else {
                    format!(
                        "{} active session(s) · saving to Downloads\\Rustmote",
                        snapshot.transfer_sessions.len()
                    )
                }
            })
            .text_color(rgb(ui::MUTE))
            .text_xs(),
        )
        .child(each(
            move || {
                let mut transfers: Vec<TransferInfo> = snapshot.get().transfers;
                transfers.sort_by_key(|transfer| (transfer.state.finished(), transfer.id));
                transfers
            },
            |transfer| transfer.id,
            move |transfer, _| transfer_row(controller.clone(), transfer),
        ))
        .child(action_button("Send file…", false, move || {
            pick_and_send(send.viewer_transfer_session(), send.clone());
        }))
}

/// Aggregate footer indicator: one chip no matter how many files move.
#[cfg(windows)]
fn footer_transfer_chip(snapshot: Signal<AppSnapshot>) -> View {
    view()
        .flex_row()
        .items_center()
        .gap_1()
        .child(
            text(move || {
                let active: Vec<TransferInfo> = snapshot
                    .get()
                    .transfers
                    .into_iter()
                    .filter(|transfer| !transfer.state.finished())
                    .collect();
                match active
                    .iter()
                    .find(|transfer| transfer.state == TransferState::Transferring)
                {
                    Some(transfer) => format!(
                        "⇅ {:.0}% · {} file(s)",
                        transfer_progress(transfer) * 100.0,
                        active.len()
                    ),
                    None => format!("⇅ {} file(s)", active.len()),
                }
            })
            .text_size(px(10.5))
            .font_family(ui::MONO)
            .tabular_nums()
            .text_color(rgb(ui::MUTE)),
        )
}

#[cfg(windows)]
fn overlay_step(index: &'static str, body: &'static str) -> View {
    view()
        .flex_row()
        .items_start()
        .gap_2()
        .child(
            view()
                .w(px(18.0))
                .h(px(18.0))
                .flex_shrink_0()
                .rounded_full()
                .bg(rgb(ui::CTL))
                .items_center()
                .justify_center()
                .child(
                    text(index)
                        .text_size(px(10.0))
                        .font_family(ui::MONO)
                        .text_color(rgb(ui::MUTE)),
                ),
        )
        .child(
            view().flex_1().child(
                text(body)
                    .text_size(px(12.0))
                    .text_color(rgb(ui::MUTE)),
            ),
        )
}

/// Fills the otherwise empty stage while no viewer session exists: what to do
/// next, the local device ID with a copy action, and one entry point.
#[cfg(windows)]
fn stage_overlay(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let pair_controller = controller.clone();
    let copy_controller = controller.clone();
    view()
        .absolute()
        .left(px(0.0))
        .top(px(0.0))
        .right(px(0.0))
        .bottom(px(0.0))
        .items_center()
        .justify_center()
        .child(
            view()
                .flex_col()
                .gap_3()
                .w(px(438.0))
                .p(px(20.0))
                .rounded(px(ui::R_TILE))
                .bg(rgb(ui::FRAME))
                .border_1()
                .border_color(rgba(ui::EDGE_RGBA))
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(
                            view()
                                .w(px(8.0))
                                .h(px(8.0))
                                .rounded_full()
                                .bg(move || {
                                    if snapshot.get().viewer.connecting
                                        || snapshot.get().viewer.reconnecting
                                    {
                                        rgb(ui::WARN)
                                    } else {
                                        rgb(ui::MUTE)
                                    }
                                }),
                        )
                        .child(
                            text(move || {
                                let viewer = &snapshot.get().viewer;
                                if viewer.connecting {
                                    "Connecting…".to_string()
                                } else if viewer.reconnecting {
                                    "Reconnecting…".to_string()
                                } else {
                                    "No active session".to_string()
                                }
                            })
                            .text_size(px(15.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .text_color(rgb(ui::INK)),
                        )
                        .child(when(
                            move || snapshot.get().viewer.connecting,
                            move || {
                                view()
                                    .px_2()
                                    .py(px(2.0))
                                    .rounded_full()
                                    .bg(rgb(ui::WARN_SOFT))
                                    .child(
                                        text("in progress")
                                            .text_size(px(ui::T_MICRO))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .text_color(rgb(ui::WARN)),
                                    )
                            },
                        )),
                )
                .child(
                    view().w_full().overflow_hidden().child(
                        text(move || {
                            let viewer = &snapshot.get().viewer;
                            if viewer.status == "Idle" {
                                "Ready — pair a phone here, or connect a device you already paired."
                                    .to_string()
                            } else {
                                viewer.status.clone()
                            }
                        })
                        .truncate()
                        .text_size(px(12.0))
                        .text_color(rgb(ui::MUTE)),
                    ),
                )
                .child(
                    view()
                        .flex_col()
                        .gap_2()
                        .child(overlay_step(
                            "1",
                            "Start Host, then open the pairing window for a QR code or 6-digit PIN.",
                        ))
                        .child(overlay_step(
                            "2",
                            "Scan it from the Rustmote Android app — each pairing is confirmed with a 4-digit SAS.",
                        ))
                        .child(overlay_step(
                            "3",
                            "While viewing, drag files into this window to send them; audio toggles live in the footer.",
                        )),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(chip_label("YOUR ID", ui::MUTE))
                        .child(
                            view().flex_1().overflow_hidden().child(
                                text(move || snapshot.get().endpoint_id.clone())
                                    .truncate()
                                    .text_size(px(11.0))
                                    .font_family(ui::MONO)
                                    .text_color(rgb(ui::INK)),
                            ),
                        )
                        .child(ghost_button("Copy", ui::INK, ui::CTL_HOVER, move || {
                            drop(set_clipboard_text(copy_controller.endpoint_id()));
                        })),
                )
                .child(
                    view()
                        .flex_row()
                        .items_center()
                        .gap_2()
                        .child(action_button("Open pairing", true, move || {
                            if let Err(err) = pair_controller.start_host() {
                                pair_controller.record(format!("Start Host: {err}"));
                                return;
                            }
                            if let Err(err) = pair_controller.open_pairing_window() {
                                pair_controller.record(format!("Open pairing: {err}"));
                            }
                        })),
                ),
        )
}

#[cfg(windows)]
fn audio_controls(controller: Arc<DesktopController>, audio: ReadSignal<app::AudioUi>) -> View {
    let mic = controller.clone();
    view().flex_row().gap_1()
        .child(toggle_chip("Speaker", move || audio.get().speaker, move || {
            controller.toggle_audio(audio.get_untracked().id, false);
        }))
        .child(toggle_chip("Mic", move || audio.get().mic, move || {
            mic.toggle_audio(audio.get_untracked().id, true);
        }))
}

#[cfg(windows)]
fn viewport_footer(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let prev_controller = controller.clone();
    let next_controller = controller.clone();
    let raw_controller = controller.clone();
    let send_controller = controller.clone();
    let ms = |value: Option<f32>| -> String {
        value.map_or_else(|| "n/a".to_string(), |ms| format!("{ms:.1}ms"))
    };
    view()
        .flex_col()
        .gap_1()
        .px_3()
        .py_2()
        .w_full()
        .h(move || px(viewport_footer_height(snapshot.get().viewer.hud_visible)))
        .overflow_hidden()
        .bg(rgb(ui::FRAME))
        .border_t_1()
        .border_t_color(rgba(ui::EDGE_RGBA))
        // Compact always-on status strip
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .gap_2()
                .child(
                    view()
                        .flex_1()
                        .overflow_hidden()
                        .flex_row()
                        .items_center()
                        .gap_3()
                        .child(
                            view()
                                .w(px(8.0))
                                .h(px(8.0))
                                .flex_shrink_0()
                                .rounded_full()
                                .bg(move || {
                                    let viewer = &snapshot.get().viewer;
                                    if viewer.connected && viewer.hud.rtt_ms.is_some() {
                                        rgb(ui::GOOD)
                                    } else if viewer.connecting {
                                        rgb(ui::WARN)
                                    } else {
                                        rgb(ui::MUTE)
                                    }
                                }),
                        )
                        .child(
                            view().flex_1().overflow_hidden().child(
                                text(move || {
                                    let state = snapshot.get();
                                    // Idle: never present placeholder telemetry as real numbers.
                                    if !state.viewer.connected {
                                        return if state.viewer.connecting {
                                            "Connecting · negotiating video…".to_string()
                                        } else {
                                            "Standby · no remote screen".to_string()
                                        };
                                    }
                                    let t = state.viewer.hud;
                                    format!(
                                        "{} · {}x{} · {:.1} FPS",
                                        t.path.as_str(),
                                        t.resolution.0,
                                        t.resolution.1,
                                        t.fps
                                    )
                                })
                                .truncate()
                                .text_size(px(ui::T_CAP))
                                .font_weight(FontWeight::SEMIBOLD)
                                .font_family(ui::MONO)
                                .tabular_nums()
                                .text_color(rgb(ui::INK)),
                            ),
                        )
                        .child(when(
                            move || snapshot.get().viewer.connected,
                            move || {
                                view().flex_row().items_center().gap_1().child(
                                    text(move || {
                                        let t = snapshot.get().viewer.hud;
                                        format!(
                                            "RTT {}",
                                            t.rtt_ms
                                                .map_or_else(|| "—".to_string(), |rtt| format!("{rtt:.1}ms"))
                                        )
                                    })
                                    .text_size(px(ui::T_CAP))
                                    .font_family(ui::MONO)
                                    .tabular_nums()
                                    .text_color(rgb(ui::MUTE)),
                                )
                            },
                        )),
                )
                .child(
                    view()
                        .flex_shrink_0()
                        .flex_row()
                        .flex_wrap()
                        .items_center()
                        .justify_end()
                        .gap_2()
                        // One aggregate chip instead of one per file keeps the
                        // footer inside 64pt even with several transfers.
                        .child(when(
                            move || snapshot.get().transfers.iter().any(|t| !t.state.finished()),
                            move || footer_transfer_chip(snapshot),
                        ))
                        .child(when(
                            move || snapshot.get().viewer.connected,
                            {
                                let send = send_controller.clone();
                                move || ghost_button_icon(
                                    crate::icons::upload(14.0, ui::INK).into_element(),
                                    "Send file",
                                    ui::INK,
                                    ui::CTL_HOVER,
                                    {
                                        let send = send.clone();
                                        move || pick_and_send(send.viewer_transfer_session(), send.clone())
                                    },
                                )
                            },
                        ))
                        .child(each(
                            move || snapshot.get().audio.into_iter().filter(|a| !a.host).collect::<Vec<_>>(),
                            |audio| audio.id,
                            {
                                let audio_controller = controller.clone();
                                move |audio, _| audio_controls(audio_controller.clone(), audio)
                            },
                        ))
                        .child(when(
                            move || snapshot.get().viewer.hud_visible && snapshot.get().viewer.connected,
                            move || {
                                let prev = prev_controller.clone();
                                let next = next_controller.clone();
                                let raw = raw_controller.clone();
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(ghost_button("◀", ui::MUTE, ui::CTL_HOVER, move || {
                                        prev.cycle_monitor(-1);
                                    }))
                                    .child(
                                        text(move || {
                                            let viewer = &snapshot.get().viewer;
                                            // `cycle_monitor` moves `selected_monitor`; `active_monitor`
                                            // only follows host Topology updates, so the badge must read
                                            // the selection (falling back to the active monitor).
                                            let current = viewer
                                                .current_monitor()
                                                .unwrap_or(viewer.active_monitor);
                                            let index = viewer
                                                .monitors
                                                .iter()
                                                .position(|m| m.id == current)
                                                .map(|i| i + 1)
                                                .unwrap_or(0);
                                            format!("MON {}/{}", index, viewer.monitors.len())
                                        })
                                        .text_size(px(ui::T_CAP))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .font_family(ui::MONO)
                                        .tabular_nums()
                                        .text_color(rgb(ui::INK)),
                                    )
                                    .child(ghost_button("▶", ui::MUTE, ui::CTL_HOVER, move || {
                                        next.cycle_monitor(1);
                                    }))
                                    .child(toggle_chip(
                                        "Raw scancode",
                                        {
                                            let snapshot = snapshot;
                                            move || snapshot.get().viewer.raw_scancode
                                        },
                                        move || {
                                            raw.toggle_raw_scancode();
                                        },
                                    ))
                            },
                        ))
                        .child(when(
                            move || !snapshot.get().viewer.hud_visible && snapshot.get().viewer.connected,
                            move || {
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .child(
                                        text("HUD")
                                            .text_size(px(ui::T_MICRO))
                                            .font_family(ui::MONO)
                                            .text_color(rgb(ui::MUTE)),
                                    )
                                    .child(kbd("Ctrl+Alt+Shift+D"))
                            },
                        )),
                ),
        )
        // Expanded telemetry HUD
        .child(when(
            move || snapshot.get().viewer.hud_visible,
            move || {
                view()
                    .flex_col()
                    .gap_1()
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_2()
                            .child(hud_stat(
                                "CAP",
                                {
                                    let snapshot = snapshot;
                                    move || ms(snapshot.get().viewer.hud.capture_ms)
                                },
                                ui::INK,
                            ))
                            .child(hud_stat(
                                "ENC",
                                {
                                    let snapshot = snapshot;
                                    move || ms(snapshot.get().viewer.hud.encode_ms)
                                },
                                ui::INK,
                            ))
                            .child(hud_stat(
                                "DEC",
                                {
                                    let snapshot = snapshot;
                                    move || ms(snapshot.get().viewer.hud.decode_ms)
                                },
                                ui::INK,
                            ))
                            .child(hud_stat(
                                "RENDER",
                                {
                                    let snapshot = snapshot;
                                    move || ms(snapshot.get().viewer.hud.render_ms)
                                },
                                ui::INK,
                            ))
                            .child(hud_stat(
                                "BITRATE",
                                {
                                    let snapshot = snapshot;
                                    move || format!("{:.2} Mbps", snapshot.get().viewer.hud.bitrate_mbps)
                                },
                                ui::INK,
                            ))
                            .child(hud_stat(
                                "LOSS",
                                {
                                    let snapshot = snapshot;
                                    move || format!("{:.2}%", snapshot.get().viewer.hud.packet_loss_pct)
                                },
                                ui::MUTE,
                            )),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .items_center()
                            .gap_2()
                            .child(hud_stat(
                                "CODEC",
                                {
                                    let snapshot = snapshot;
                                    move || snapshot.get().viewer.hud.codec.clone()
                                },
                                ui::INK,
                            ))
                            .child(hud_stat(
                                "INPUT",
                                {
                                    let snapshot = snapshot;
                                    move || snapshot.get().viewer.hud.input_mode.as_str().to_string()
                                },
                                ui::INK,
                            ))
                            .child(
                                view()
                                    .flex_row()
                                    .items_center()
                                    .gap_1()
                                    .px_2()
                                    .py_1()
                                    .rounded(px(ui::R_CTL))
                                    .border_1()
                                    .bg(move || {
                                        if snapshot.get().viewer.viewport.zero_copy_imported {
                                            rgb(ui::GOOD_SOFT)
                                        } else {
                                            rgb(ui::CTL)
                                        }
                                    })
                                    .border_color(move || {
                                        if snapshot.get().viewer.viewport.zero_copy_imported {
                                            rgb(ui::GOOD)
                                        } else {
                                            rgba(ui::EDGE_RGBA)
                                        }
                                    })
                                    .child(
                                        text(move || {
                                            if snapshot.get().viewer.viewport.zero_copy_imported {
                                                "HW zero-copy · D3D11".to_string()
                                            } else {
                                                "HW zero-copy · pending".to_string()
                                            }
                                        })
                                        .text_size(px(ui::T_MICRO))
                                        .font_weight(FontWeight::SEMIBOLD)
                                        .text_color(move || {
                                            if snapshot.get().viewer.viewport.zero_copy_imported {
                                                rgb(ui::GOOD)
                                            } else {
                                                rgb(ui::MUTE)
                                            }
                                        }),
                                    ),
                            ),
                    )
            },
        ))
        .child(
            text(move || {
                let state = snapshot.get();
                if state.viewer.pointer_capture {
                    "Mouse capture is on: pointer inside the viewport controls the remote host; use the sidebar for local controls."
                        .to_string()
                } else {
                    "Click 'Mouse Capture' (or Ctrl+Alt+1–9) to control the remote desktop; EVKey/IMM32 typing is captured while connected."
                        .to_string()
                }
            })
            .text_color(rgb(ui::MUTE))
            .text_size(px(ui::T_MICRO)),
        )
}

/// Snapshot refresh predicate: also wake the UI when the pairing countdown
/// text changes even though the immutable snapshot fields compare equal.
#[cfg(windows)]
fn snapshot_needs_refresh(
    previous: &AppSnapshot,
    next: &AppSnapshot,
    previous_countdown: &str,
    next_countdown: &str,
) -> bool {
    previous != next || previous_countdown != next_countdown
}

// ---------------------------------------------------------------------------
// Non-Windows placeholder (Windows client only)
// ---------------------------------------------------------------------------

#[cfg(not(windows))]
#[component]
pub fn App() -> impl IntoElement {
    view()
        .flex_col()
        .p_4()
        .child(text("Rustmote Windows client requires Windows."))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustmote_core::{
        DecodedFrame, FrameMeta, FrameRotation, MonitorId, NativeFrameHandle, VideoSink,
    };

    #[test]
    fn nsh_video_sink_validates_shared_handle() {
        let shared = Arc::new(gpu_spike::SpikeShared::new());
        let mut sink = gpu_spike::NshVideoSink::new(shared.clone());
        let meta = FrameMeta {
            monitor_id: MonitorId(0),
            stream_gen: 1,
            capture_ts_us: 100,
            width: 1920,
            height: 1080,
            rotation: FrameRotation::Deg0,
        };

        assert!(
            sink.submit_frame(DecodedFrame {
                meta,
                handle: NativeFrameHandle::D3d11SharedHandle(
                    rustmote_core::SharedTextureHandle::borrowed(0, 1),
                ),
            })
            .is_err()
        );
        assert!(
            sink.submit_frame(DecodedFrame {
                meta,
                handle: NativeFrameHandle::D3d11SharedHandle(
                    rustmote_core::SharedTextureHandle::borrowed(0x1234, 1),
                ),
            })
            .is_ok()
        );
        assert_eq!(
            shared
                .shared_nt_handle
                .load(std::sync::atomic::Ordering::Acquire),
            0x1234
        );
    }

    #[cfg(windows)]
    #[test]
    fn always_allow_keeps_existing_bits_and_adds_unattended() {
        let base = PeerPermissions::DEFAULT_PAIRED;
        let all = app::always_allow_permissions(base);
        assert_eq!(all, base.bits() | PeerPermissions::UNATTENDED.bits());
        assert_ne!(all & PeerPermissions::UNATTENDED.bits(), 0);
        // Idempotent: granting again does not widen beyond the known mask.
        assert_eq!(
            app::always_allow_permissions(PeerPermissions::from_bits(all)),
            all
        );
    }

    #[cfg(windows)]
    #[test]
    fn snapshot_refreshes_when_pairing_countdown_ticks() {
        let snapshot = app::AppSnapshot {
            endpoint_id: String::new(),
            device_name: String::new(),
            hosting: false,
            host_sessions: 0,
            host_session_list: Vec::new(),
            host_status: String::new(),
            pairing: None,
            pending_approvals: Vec::new(),
            session_prompt: None,
            revoke_prompt: None,
            audio: Vec::new(),
            transfers: Vec::new(),
            transfer_sessions: Vec::new(),
            relay_status: String::new(),
            peers: Vec::new(),
            viewer: app::ViewerUi::default(),
            logs: Vec::new(),
            minimize_to_tray: false,
            autostart_enabled: false,
            input_mode_label: "",
            vdd_status: String::new(),
            vdd_side: "Right",
            vdd_active: 0,
        };
        assert!(!snapshot_needs_refresh(
            &snapshot,
            &snapshot.clone(),
            "window 120s | QR ticket 60",
            "window 120s | QR ticket 60"
        ));
        assert!(snapshot_needs_refresh(
            &snapshot,
            &snapshot.clone(),
            "window 120s | QR ticket 60",
            "window 120s | QR ticket 59"
        ));
        let mut changed = snapshot.clone();
        changed.host_sessions = 1;
        assert!(snapshot_needs_refresh(
            &snapshot, &changed, "same", "same"
        ));
    }

    #[cfg(windows)]
    #[test]
    fn tray_quit_posts_wm_app_quit_to_main_hwnd_queue() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, HWND_MESSAGE, MSG, PM_REMOVE, PeekMessageW,
            WINDOW_EX_STYLE, WINDOW_STYLE,
        };

        let class: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();
        let class_ptr = windows::core::PCWSTR(class.as_ptr());
        let hwnd = unsafe {
            CreateWindowExW(
                WINDOW_EX_STYLE(0),
                class_ptr,
                class_ptr,
                WINDOW_STYLE(0),
                0,
                0,
                0,
                0,
                Some(HWND_MESSAGE),
                None,
                None,
                None,
            )
        }
        .expect("message-only window");
        set_main_hwnd(hwnd.0 as isize);
        // Simulate the tray callback running on a foreign engine thread.
        std::thread::spawn(request_quit_from_tray)
            .join()
            .expect("tray quit thread");
        let mut msg = MSG::default();
        let got = unsafe { PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE) };
        set_main_hwnd(0);
        let _ = unsafe { DestroyWindow(hwnd) };
        assert!(got.as_bool(), "WM_APP_QUIT must be queued on the UI thread");
        assert_eq!(msg.message, WM_APP_QUIT);
    }

    #[cfg(windows)]
    #[test]
    fn wm_app_quit_does_not_collide_with_nsh_internal_messages() {
        // nsh-platform-windows uses WM_APP + 1..=15 (WM_NSH_WAKE = WM_APP + 1),
        // so the quit message must stay in WM_APP's range above that block.
        assert!(WM_APP_QUIT > 0x8000 + 15, "WM_APP_QUIT collides with nsh");
        assert!(WM_APP_QUIT <= 0xbfff, "WM_APP_QUIT must be a WM_APP message");
        assert_ne!(WM_APP_QUIT, 0x8001, "nsh WM_NSH_WAKE wake-up message");
    }
}
