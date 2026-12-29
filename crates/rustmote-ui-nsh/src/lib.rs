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
pub mod gpu_spike;
pub mod hud;
#[cfg(windows)]
pub mod input_capture;
pub mod pairing_view;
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
use std::time::{Duration, Instant};

#[cfg(windows)]
use app::{
    APP_TITLE, AppSnapshot, DesktopController, MonitorUi, PairingUi, PeerUi,
    take_monitor_window_context,
};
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
    let base = theme();
    view()
        .flex_col()
        .size_full()
        .bg(move || base.background)
        .child(header(snapshot))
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
                        .bg(rgb(0x0f172a))
                        .child(
                            view()
                                .flex_col()
                                .gap_3()
                                .p_3()
                                .child(host_section(controller.clone(), snapshot))
                                .child(pairing_section(controller.clone(), snapshot, qr_input))
                                .child(approvals_section(controller.clone(), snapshot))
                                .child(peers_section(controller.clone(), snapshot))
                                .child(viewer_section(
                                    controller.clone(),
                                    snapshot,
                                    endpoint_input,
                                    pin_input,
                                    qr_input,
                                ))
                                .child(activity_section(snapshot)),
                        ),
                )
                .child(
                    view()
                        .flex_col()
                        .flex_1()
                        .h_full()
                        .child(gpu_view().flex_1().focusable(true).renderer(move || {
                            ViewportRenderer::new(viewport_controller.main_viewport())
                        }))
                        .child(viewport_footer(snapshot)),
                ),
        )
}

#[cfg(windows)]
#[component]
pub fn MonitorWindowRoot() -> impl IntoElement {
    let Some(ctx) = take_monitor_window_context() else {
        return view()
            .flex_col()
            .size_full()
            .bg(rgb(0x0b1220))
            .p_4()
            .child(text("Rustmote monitor window context missing").text_color(rgb(0xe2e8f0)))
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
        .bg(rgb(0x0b1220))
        .child(
            view()
                .flex_row()
                .items_center()
                .justify_between()
                .h(px(HEADER_LOGICAL_HEIGHT))
                .px_3()
                .bg(rgb(0x111a2e))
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
                    .text_color(rgb(0xe2e8f0))
                    .text_sm(),
                )
                .child(
                    text(move || {
                        let _ = snapshot.get();
                        let metrics = shared.metrics();
                        format!("{} frames", metrics.frames_rendered)
                    })
                    .text_color(rgb(0x94a3b8))
                    .text_xs(),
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
    view().size_full().bg(rgb(0x0b1220)).child(
        gpu_view()
            .flex_1()
            .focusable(true)
            .renderer(move || ViewportRenderer::new(shared.clone())),
    )
}

// ---------------------------------------------------------------------------
// UI helpers
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn short_endpoint(id: &str) -> String {
    if id.len() <= 18 {
        id.to_string()
    } else {
        format!("{}…{}", &id[..8], &id[id.len() - 6..])
    }
}

#[cfg(windows)]
fn action_button(label: impl Into<String>, primary: bool, on_press: impl Fn() + 'static) -> View {
    let label: String = label.into();
    let background = if primary {
        rgb(0x2563eb)
    } else {
        rgb(0x334155)
    };
    view()
        .px_3()
        .py_1()
        .rounded_md()
        .bg(background)
        .on_press(move || on_press())
        .child(text(label).text_color(rgb(0xf8fafc)).text_sm())
}

#[cfg(windows)]
fn section_card() -> View {
    view()
        .flex_col()
        .gap_2()
        .p_3()
        .rounded_lg()
        .bg(rgb(0x1e293b))
}

#[cfg(windows)]
fn section_title(title: &'static str) -> Text {
    text(title).text_color(rgb(0xe2e8f0)).text_sm()
}

#[cfg(windows)]
fn header(snapshot: Signal<AppSnapshot>) -> View {
    view()
        .flex_row()
        .items_center()
        .justify_between()
        .h(px(HEADER_LOGICAL_HEIGHT))
        .w_full()
        .px_4()
        .bg(rgb(0x111a2e))
        .child(text(APP_TITLE).text_color(rgb(0xf8fafc)).text_lg())
        .child(
            text(move || {
                let state = snapshot.get();
                format!(
                    "Host: {} | Endpoint: {}",
                    if state.hosting { "ON" } else { "OFF" },
                    short_endpoint(&state.endpoint_id)
                )
            })
            .text_color(rgb(0x94a3b8))
            .text_xs(),
        )
}

#[cfg(windows)]
fn host_section(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let open_controller = controller.clone();
    let close_controller = controller.clone();
    let tray_controller = controller.clone();
    let tray_controller_off = controller.clone();
    let tray_controller_toggle = controller.clone();
    let vdd_install_controller = controller.clone();
    let vdd_remove_controller = controller.clone();
    let vdd_side_controller = controller.clone();
    section_card()
        .child(section_title("Host mode"))
        .child(
            text(move || snapshot.get().host_status)
                .text_color(rgb(0x94a3b8))
                .text_xs(),
        )
        .child(
            view()
                .flex_row()
                .gap_2()
                .items_center()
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
                        action_button("Stop Host", false, move || {
                            controller.toggle_host();
                        })
                    },
                ))
                .child(action_button("Open Pairing", true, move || {
                    if let Err(err) = open_controller.open_pairing_window() {
                        log::warn!("open pairing: {err}");
                    }
                }))
                .child(action_button("Close Pairing", false, move || {
                    close_controller.close_pairing_window();
                })),
        )
        .child(
            view().flex_row().gap_2().items_center().child(
                view()
                    .px_3()
                    .py_1()
                    .rounded_md()
                    .bg(rgb(0x334155))
                    .on_press(move || {
                        let now = snapshot.get_untracked().minimize_to_tray;
                        tray_controller_toggle.set_minimize_to_tray(!now);
                    })
                    .child(
                        text(move || {
                            if snapshot.get().minimize_to_tray {
                                "Close to tray: ON"
                            } else {
                                "Close to tray: OFF"
                            }
                        })
                        .text_color(rgb(0xf8fafc))
                        .text_xs(),
                    ),
            ),
        )
        .child(
            text(move || {
                let state = snapshot.get();
                format!(
                    "Active viewers: {} | Endpoint: {}",
                    state.host_sessions, state.endpoint_id
                )
            })
            .text_color(rgb(0x64748b))
            .text_xs(),
        )
        .child(
            text(move || {
                let state = snapshot.get();
                let active = if state.vdd_active > 0 {
                    format!(" · {} active", state.vdd_active)
                } else {
                    String::new()
                };
                format!("Extended Display: {}{}", state.vdd_status, active)
            })
            .text_color(rgb(0x94a3b8))
            .text_xs(),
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
                .child(action_button("Remove Virtual Displays", false, move || {
                    vdd_remove_controller.remove_virtual_displays();
                }))
                .child(
                    view()
                        .px_3()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x334155))
                        .on_press(move || {
                            vdd_side_controller.cycle_vdd_default_side();
                        })
                        .child(
                            text(move || {
                                format!(
                                    "Extended side: {}",
                                    snapshot.get().vdd_side
                                )
                            })
                            .text_color(rgb(0xf8fafc))
                            .text_xs(),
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
        .child(section_title("Host pairing (QR + PIN + SAS)"))
        .child(when(
            move || snapshot.get().pairing.is_some(),
            move || {
                let controller = controller.clone();
                view()
                    .flex_col()
                    .gap_2()
                    .child(
                        text(move || {
                            let state = snapshot.get();
                            state
                                .pairing
                                .as_ref()
                                .map(|pairing| {
                                    let card = pairing_countdown_line(pairing);
                                    format!("PIN: {} | {}", pairing.pin, card)
                                })
                                .unwrap_or_default()
                        })
                        .text_color(rgb(0x38bdf8))
                        .text_base(),
                    )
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
                                .text_color(rgb(0xf87171))
                                .into_element();
                        }
                        svg(ImageSrc::svg_markup(&pairing.qr_svg))
                            .w(px(220.0))
                            .h(px(220.0))
                            .into_element()
                    }))
                    .child(
                        text(move || {
                            let state = snapshot.get();
                            state
                                .pairing
                                .as_ref()
                                .map(|pairing| {
                                    if pairing.rotated {
                                        "PIN rotated after a failed attempt; QR ticket was reissued".to_string()
                                    } else {
                                        "Scan the QR ticket (60 s) or type the 6-digit PIN on the other device".to_string()
                                    }
                                })
                                .unwrap_or_default()
                        })
                        .text_color(rgb(0x94a3b8))
                        .text_xs(),
                    )
                    .child(action_button("Regenerate Window", false, move || {
                        if let Err(err) = controller.open_pairing_window() {
                            log::warn!("regenerate pairing window: {err}");
                        }
                    }))
            },
        ))
        .child(when(
            move || snapshot.get().pairing.is_none(),
            move || {
                view().flex_col().gap_1()
                    .child(
                        text("No pairing window open. Start Host, then Open Pairing to show a QR + 6-digit PIN.")
                            .text_color(rgb(0x94a3b8))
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
            text("Viewer QR payload (paste a host QR string):")
                .text_color(rgb(0x94a3b8))
                .text_xs(),
        )
        .child(
            view()
                .px_2()
                .py_1()
                .rounded_md()
                .bg(rgb(0x0f172a))
                .child(
                    input()
                        .value(qr_input)
                        .placeholder("Paste QR pairing JSON")
                        .on_change(move |value: &str| qr_input.set(value.to_string())),
                ),
        )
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
        .child(section_title("Incoming peer approval (SAS)"))
        .child(
            text(move || {
                let pending = snapshot.get().pending_approvals.len();
                if pending == 0 {
                    "No pending pairing requests".to_string()
                } else {
                    format!("{pending} pending — compare the 4-digit SAS with the other device")
                }
            })
            .text_color(rgb(0x94a3b8))
            .text_xs(),
        )
        .child(each(
            move || snapshot.get().pending_approvals,
            |pending| pending.id,
            move |pending, _index| {
                let approve_controller = seed_controller.clone();
                let reject_controller = seed_controller.clone();
                view()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x0f172a))
                    .child(
                        text(move || {
                            let request = pending.get();
                            format!(
                                "{} [{}] SAS {:04}",
                                request.device_name,
                                pairing_view::pair_mode_label(request.mode),
                                request.sas
                            )
                        })
                        .text_color(rgb(0xf8fafc))
                        .text_xs(),
                    )
                    .child(
                        text(move || short_endpoint(&pending.get().endpoint_id))
                            .text_color(rgb(0x64748b))
                            .text_xs(),
                    )
                    .child(
                        view()
                            .flex_row()
                            .gap_2()
                            .child(action_button("Approve (SAS matches)", true, move || {
                                approve_controller.approve_pairing(
                                    pending.get_untracked().id,
                                    PeerPermissions::ALL.bits(),
                                );
                            }))
                            .child(action_button("Reject", false, move || {
                                reject_controller.approve_pairing(pending.get_untracked().id, 0);
                            })),
                    )
            },
        ))
}

#[cfg(windows)]
fn peers_section(controller: Arc<DesktopController>, snapshot: Signal<AppSnapshot>) -> View {
    let row_controller = controller.clone();
    section_card()
        .child(section_title("Paired devices & permissions"))
        .child(
            text(move || {
                let peers = &snapshot.get().peers;
                if peers.is_empty() {
                    "No paired devices yet".to_string()
                } else {
                    format!("{} paired device(s)", peers.len())
                }
            })
            .text_color(rgb(0x94a3b8))
            .text_xs(),
        )
        .child(each(
            move || snapshot.get().peers,
            |peer| peer.endpoint_id.clone(),
            move |peer, _index| {
                let connect_controller = row_controller.clone();
                let revoke_controller = row_controller.clone();
                let perm_controller = row_controller.clone();
                view()
                    .flex_col()
                    .gap_1()
                    .p_2()
                    .rounded_md()
                    .bg(rgb(0x0f172a))
                    .child(
                        text(move || {
                            let p = peer.get();
                            format!(
                                "{} {}",
                                p.display_name,
                                if p.online {
                                    "● online"
                                } else {
                                    "○ offline"
                                }
                            )
                        })
                        .text_color(rgb(0xf8fafc))
                        .text_xs(),
                    )
                    .child(
                        text(move || {
                            let p = peer.get();
                            format!(
                                "{} | perms 0x{:02x}",
                                short_endpoint(&p.endpoint_id),
                                p.permissions
                            )
                        })
                        .text_color(rgb(0x64748b))
                        .text_xs(),
                    )
                    .child(
                        view()
                            .flex_row()
                            .flex_wrap()
                            .gap_1()
                            .child(perm_button(peer, 0x01, "View", perm_controller.clone()))
                            .child(perm_button(peer, 0x02, "Control", perm_controller.clone()))
                            .child(perm_button(peer, 0x04, "Display", perm_controller.clone()))
                            .child(perm_button(
                                peer,
                                0x08,
                                "Clipboard",
                                perm_controller.clone(),
                            )),
                    )
                    .child(
                        view()
                            .flex_row()
                            .gap_2()
                            .child(action_button("Connect", true, move || {
                                let id = peer.get_untracked().endpoint_id;
                                if let Err(err) = connect_controller.connect_peer(&id) {
                                    log::warn!("connect peer: {err}");
                                }
                            }))
                            .child(action_button("Revoke", false, move || {
                                let id = peer.get_untracked().endpoint_id;
                                if let Err(err) = revoke_controller.revoke_peer(&id) {
                                    log::warn!("revoke peer: {err}");
                                }
                            })),
                    )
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
        .px_2()
        .py_1()
        .rounded_md()
        .bg(move || {
            let p = peer.get();
            if p.permissions & bit != 0 {
                rgb(0x166534)
            } else {
                rgb(0x334155)
            }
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
        .child(text(label).text_color(rgb(0xf8fafc)).text_xs())
        .into_element()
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
        .child(section_title("Viewer — connect to Android / Windows host"))
        .child(
            text(move || {
                let state = snapshot.get();
                format!(
                    "{} | peer: {}",
                    state.viewer.status,
                    if state.viewer.peer_name.is_empty() {
                        "—".to_string()
                    } else {
                        state.viewer.peer_name.clone()
                    }
                )
            })
            .text_color(rgb(0x38bdf8))
            .text_xs(),
        )
        .child(
            text(move || {
                let state = snapshot.get();
                let sas = state
                    .viewer
                    .sas
                    .map(|sas| format!("{sas:04}"))
                    .unwrap_or_else(|| "—".to_string());
                format!(
                    "SAS: {} | host caps 0x{:02x}",
                    sas, state.viewer.host_capabilities
                )
            })
            .text_color(rgb(0x94a3b8))
            .text_xs(),
        )
        .child(
            view()
                .flex_col()
                .gap_1()
                .child(
                    view()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x0f172a))
                        .child(
                            input()
                                .value(endpoint_input)
                                .placeholder("Host EndpointId (or pick a paired device)")
                                .on_change(move |value: &str| endpoint_input.set(value.to_string())),
                        ),
                )
                .child(
                    view()
                        .px_2()
                        .py_1()
                        .rounded_md()
                        .bg(rgb(0x0f172a))
                        .child(
                            input()
                                .value(pin_input)
                                .placeholder("6-digit pairing PIN")
                                .on_change(move |value: &str| pin_input.set(value.to_string())),
                        ),
                )
                .child(
                    view()
                        .flex_row()
                        .gap_2()
                        .flex_wrap()
                        .child(action_button("Pair with PIN", true, move || {
                            let pin = pin_input.get_untracked();
                            let endpoint = endpoint_input.get_untracked();
                            if let Err(err) = pin_controller.pair_with_pin(&endpoint, &pin) {
                                log::warn!("pair with PIN: {err}");
                            }
                        }))
                        .child(action_button("Pair with QR payload", false, move || {
                            let qr = qr_input.get_untracked();
                            if let Err(err) = qr_controller.pair_with_qr_text(&qr) {
                                log::warn!("pair with QR: {err}");
                            }
                        }))
                        .child(action_button("Connect paired peer", true, move || {
                            let endpoint = endpoint_input.get_untracked();
                            if let Err(err) = connect_controller.connect_peer(&endpoint) {
                                log::warn!("connect: {err}");
                            }
                        }))
                        .child(action_button("Disconnect", false, move || {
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
                .child(action_button("◀ Prev", false, move || prev_controller.cycle_monitor(-1)))
                .child(
                    text(move || {
                        let state = snapshot.get();
                        if state.viewer.monitors.is_empty() {
                            "Monitors: —".to_string()
                        } else {
                            format!(
                                "Monitor {}/{} (active {})",
                                state.viewer.selected_monitor,
                                state.viewer.monitors.len(),
                                state.viewer.active_monitor
                            )
                        }
                    })
                    .text_color(rgb(0xe2e8f0))
                    .text_xs(),
                )
                .child(action_button("Next ▶", false, move || next_controller.cycle_monitor(1))),
        )
        .child(each(
            move || snapshot.get().viewer.monitors,
            |monitor| monitor.id,
            move |monitor, _index| monitor_button(monitor, monitor_controller.clone()),
        ))
        .child(
            text("Hotkeys: Ctrl+Alt+1..9 switch monitor | Ctrl+Alt+←/→ prev/next | Ctrl+Alt+Shift+D HUD | Ctrl+Alt+Shift+R Raw Scancode")
                .text_color(rgb(0x64748b))
                .text_xs(),
        )
        .child(
            view()
                .flex_row()
                .gap_2()
                .flex_wrap()
                .child(action_button("Toggle Raw Scancode", false, move || {
                    raw_controller.toggle_raw_scancode();
                }))
                .child(action_button("Toggle HUD", false, move || {
                    hud_controller.toggle_hud();
                }))
                .child(action_button("1-Window-Per-Monitor", false, move || {
                    multi_controller.toggle_multi_window();
                }))
                .child(action_button("Mouse Capture", false, move || {
                    pointer_controller.toggle_pointer_capture();
                })),
        )
        .child(
            text(move || {
                let state = snapshot.get();
                let viewer = &state.viewer;
                format!(
                    "Input: {} | Mouse: {} | HUD: {} | Multi-window: {} | Windows open: {:?}",
                    state.input_mode_label,
                    if viewer.pointer_capture { "capturing" } else { "off" },
                    if viewer.hud_visible { "on" } else { "off" },
                    if viewer.multi_window { "1-window-per-monitor" } else { "single-window" },
                    viewer.open_monitor_windows
                )
            })
            .text_color(rgb(0x94a3b8))
            .text_xs(),
        )
        .child(
            text(move || {
                let state = snapshot.get();
                format!(
                    "Codec: {} | Clipboard sync events: {} | Zero-copy: {}",
                    state.viewer.hud.codec,
                    state.viewer.clipboard_events,
                    state.viewer.viewport.zero_copy_imported
                )
            })
            .text_color(rgb(0x64748b))
            .text_xs(),
        )
}

#[cfg(windows)]
fn monitor_button(
    monitor: ReadSignal<MonitorUi>,
    controller: Arc<DesktopController>,
) -> AnyElement {
    view()
        .px_2()
        .py_1()
        .rounded_md()
        .bg(move || {
            let info = monitor.get();
            if info.is_primary {
                rgb(0x1d4ed8)
            } else {
                rgb(0x334155)
            }
        })
        .on_press(move || {
            let info = monitor.get_untracked();
            controller.select_monitor(info.id);
        })
        .child(
            text(move || {
                let info = monitor.get();
                format!(
                    "Monitor {} — {} ({}x{})",
                    info.id, info.name, info.width, info.height
                )
            })
            .text_color(rgb(0xf8fafc))
            .text_xs(),
        )
        .into_element()
}

#[cfg(windows)]
fn activity_section(snapshot: Signal<AppSnapshot>) -> View {
    section_card().child(section_title("Activity")).child(
        text(move || snapshot.get().logs.join("\n"))
            .text_color(rgb(0x94a3b8))
            .text_xs(),
    )
}

#[cfg(windows)]
fn viewport_footer(snapshot: Signal<AppSnapshot>) -> View {
    view()
        .flex_col()
        .gap_1()
        .p_2()
        .w_full()
        .h(move || px(viewport_footer_height(snapshot.get().viewer.hud_visible)))
        .overflow_hidden()
        .bg(rgb(0x111827))
        .child(
            text(move || snapshot.get().viewer.hud.status_line())
                .text_color(rgb(0xe2e8f0))
                .text_xs(),
        )
        .child(when(
            move || snapshot.get().viewer.hud_visible,
            move || {
                text(move || snapshot.get().viewer.hud.hud_lines().join("\n"))
                    .text_color(rgb(0x94a3b8))
                    .text_xs()
            },
        ))
        .child(
            text(move || {
                let state = snapshot.get();
                if state.viewer.pointer_capture {
                    "Mouse capture is ON: pointer inside the viewport controls the remote host; use the sidebar for local controls."
                        .to_string()
                } else {
                    "Click 'Mouse Capture' (or Ctrl+Alt+1..9) to control the remote desktop; EVKey/IMM32 typing is captured while connected."
                        .to_string()
                }
            })
            .text_color(rgb(0x64748b))
            .text_xs(),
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
    fn snapshot_refreshes_when_pairing_countdown_ticks() {
        let snapshot = app::AppSnapshot {
            endpoint_id: String::new(),
            device_name: String::new(),
            hosting: false,
            host_sessions: 0,
            host_status: String::new(),
            pairing: None,
            pending_approvals: Vec::new(),
            peers: Vec::new(),
            viewer: app::ViewerUi::default(),
            logs: Vec::new(),
            minimize_to_tray: false,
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
