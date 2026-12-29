//! Kubai Icons (https://icons.kubai.design/) in one place: every surface picks
//! an icon by intent and size, never by drawing paths by hand.
//!
//! Sizes follow the header spec (`docs/design/title-bar-spec.md`): 14 for inline
//! captions, 16 for control glyphs, 20 for a primary action. Stroke width keeps
//! an optically even hairline across sizes (`31.2 / size`, clamped to 1.6–2.2).

use kubai_icons_nsh::{LineSource, line, line_icon};
use nsh_core::prelude::*;

/// Inline with caption text.
pub const SMALL: f32 = 14.0;
/// Default control glyph.
pub const MEDIUM: f32 = 16.0;
/// Header mark and primary actions.
pub const LARGE: f32 = 20.0;

fn stroke_for(size: f32) -> f32 {
    (31.2 / size).clamp(1.6, 2.2)
}

/// A line icon at `size`, tinted with a `ui` colour token.
pub fn icon(source: impl Into<LineSource>, size: f32, color: u32) -> impl IntoElement {
    line_icon()
        .icon(source)
        .size(size)
        .stroke_width(stroke_for(size))
        .color(Hsla::from(rgb(color)))
}

/// The app mark: this is a remote desktop, so the screen glyph.
pub fn app_mark(size: f32, color: u32) -> impl IntoElement {
    icon(line::desktop(), size, color)
}

pub fn host_status(size: f32, color: u32) -> impl IntoElement {
    icon(line::server(), size, color)
}

pub fn copy(size: f32, color: u32) -> impl IntoElement {
    icon(line::copy(), size, color)
}

pub fn monitor(size: f32, color: u32) -> impl IntoElement {
    icon(line::monitor(), size, color)
}

pub fn settings(size: f32, color: u32) -> impl IntoElement {
    icon(line::settings(), size, color)
}

pub fn files(size: f32, color: u32) -> impl IntoElement {
    icon(line::folder(), size, color)
}

pub fn volume(size: f32, color: u32) -> impl IntoElement {
    icon(line::volume_2(), size, color)
}

pub fn microphone(size: f32, color: u32) -> impl IntoElement {
    icon(line::mic(), size, color)
}

pub fn download(size: f32, color: u32) -> impl IntoElement {
    icon(line::download(), size, color)
}

pub fn upload(size: f32, color: u32) -> impl IntoElement {
    icon(line::upload(), size, color)
}

pub fn link(size: f32, color: u32) -> impl IntoElement {
    icon(line::link(), size, color)
}

pub fn unlink(size: f32, color: u32) -> impl IntoElement {
    icon(line::unlink(), size, color)
}

pub fn shield(size: f32, color: u32) -> impl IntoElement {
    icon(line::shield_check(), size, color)
}

pub fn keyboard(size: f32, color: u32) -> impl IntoElement {
    icon(line::keyboard(), size, color)
}

/// Remote pointer capture (the header's mouse button).
pub fn pointer(size: f32, color: u32) -> impl IntoElement {
    icon(line::mouse_pointer_click(), size, color)
}

pub fn clipboard(size: f32, color: u32) -> impl IntoElement {
    icon(line::clipboard(), size, color)
}

pub fn hud(size: f32, color: u32) -> impl IntoElement {
    icon(line::layout_dashboard(), size, color)
}

pub fn close(size: f32, color: u32) -> impl IntoElement {
    icon(line::x(), size, color)
}

pub fn check(size: f32, color: u32) -> impl IntoElement {
    icon(line::check(), size, color)
}

pub fn add(size: f32, color: u32) -> impl IntoElement {
    icon(line::plus(), size, color)
}
