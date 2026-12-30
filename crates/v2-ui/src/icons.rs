//! Crisp 4×4-supersampled 24×24 SDF vector icons backed by Vellum v0.2's built-in `StdIcon`
//! set (packed into the shared `2048²` R8 glyph atlas in a single draw call).

use vellum::color::Color;
use vellum::icon::{IconBuilder, StdIcon};
use vellum::prim::DrawList;
use vellum::text::TextEngine;

const ICON_EXPAND: u32 = 1010;

pub fn draw_sidebar_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Sidebar, cx, cy, size, scale, color);
}

pub fn draw_plus_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Plus, cx, cy, size, scale, color);
}

pub fn draw_close_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Close, cx, cy, size, scale, color);
}

pub fn draw_diff_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Diff, cx, cy, size, scale, color);
}

pub fn draw_terminal_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Terminal, cx, cy, size, scale, color);
}

pub fn draw_rewind_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Rewind, cx, cy, size, scale, color);
}

pub fn draw_chevron_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
    expanded: bool,
) {
    let icon = if expanded {
        StdIcon::ChevronDown
    } else {
        StdIcon::ChevronRight
    };
    text.draw_icon_centered(dl, icon, cx, cy, size, scale, color);
}

pub fn draw_send_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Send, cx, cy, size, scale, color);
}

pub fn draw_expand_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered_with(
        dl,
        ICON_EXPAND,
        cx,
        cy,
        size,
        scale,
        color,
        |b: &mut IconBuilder| {
            b.polyline(&[(14.0, 5.5), (18.5, 5.5), (18.5, 10.0)], false)
                .polyline(&[(10.0, 18.5), (5.5, 18.5), (5.5, 14.0)], false)
                .line(18.5, 5.5, 13.0, 11.0)
                .line(5.5, 18.5, 11.0, 13.0);
        },
    );
}

pub fn draw_comment_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: impl Into<Color>,
) {
    text.draw_icon_centered(dl, StdIcon::Comment, cx, cy, size, scale, color);
}
