//! Crisp 4×4-supersampled 24×24 SDF vector icons packed into Vellum's R8 glyph atlas
//! (single draw call, zero unicode/emoji chrome).

use vellum::icon::IconBuilder;
use vellum::prim::DrawList;
use vellum::text::TextEngine;

pub const ICON_SIDEBAR: u32 = 1001;
pub const ICON_PLUS: u32 = 1002;
pub const ICON_CLOSE: u32 = 1003;
pub const ICON_DIFF: u32 = 1004;
pub const ICON_TERMINAL: u32 = 1005;
pub const ICON_REWIND: u32 = 1006;
pub const ICON_CHEVRON_DOWN: u32 = 1007;
pub const ICON_CHEVRON_RIGHT: u32 = 1008;
pub const ICON_SEND: u32 = 1009;
pub const ICON_EXPAND: u32 = 1010;
pub const ICON_COMMENT: u32 = 1011;

pub fn draw_sidebar_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_SIDEBAR, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.rounded_rect(3.5, 4.5, 17.0, 15.0, 2.5, false);
        b.line(9.5, 4.5, 9.5, 19.5);
    });
}

pub fn draw_plus_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_PLUS, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.line(12.0, 5.5, 12.0, 18.5);
        b.line(5.5, 12.0, 18.5, 12.0);
    });
}

pub fn draw_close_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_CLOSE, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.line(6.5, 6.5, 17.5, 17.5);
        b.line(17.5, 6.5, 6.5, 17.5);
    });
}

pub fn draw_diff_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_DIFF, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.line(12.0, 5.0, 12.0, 12.0);
        b.line(8.5, 8.5, 15.5, 8.5);
        b.line(8.5, 17.0, 15.5, 17.0);
    });
}

pub fn draw_terminal_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_TERMINAL, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.polyline(&[(5.5, 7.5), (10.5, 12.0), (5.5, 16.5)], false);
        b.line(12.5, 16.5, 18.5, 16.5);
    });
}

pub fn draw_rewind_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_REWIND, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.arc(12.5, 12.5, 6.5, -2.5, 1.8);
        b.polyline(&[(5.0, 6.0), (6.5, 10.5), (11.0, 9.0)], false);
    });
}

pub fn draw_chevron_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
    expanded: bool,
) {
    if expanded {
        text.draw_icon_centered_with(
            dl,
            ICON_CHEVRON_DOWN,
            cx,
            cy,
            size,
            scale,
            color,
            |b: &mut IconBuilder| {
                b.polyline(&[(6.5, 9.0), (12.0, 15.0), (17.5, 9.0)], false);
            },
        );
    } else {
        text.draw_icon_centered_with(
            dl,
            ICON_CHEVRON_RIGHT,
            cx,
            cy,
            size,
            scale,
            color,
            |b: &mut IconBuilder| {
                b.polyline(&[(9.0, 6.5), (15.0, 12.0), (9.0, 17.5)], false);
            },
        );
    }
}

pub fn draw_send_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_SEND, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.line(12.0, 18.0, 12.0, 6.0);
        b.polyline(&[(7.0, 11.0), (12.0, 6.0), (17.0, 11.0)], false);
    });
}

pub fn draw_expand_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_EXPAND, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.polyline(&[(14.0, 5.5), (18.5, 5.5), (18.5, 10.0)], false);
        b.polyline(&[(10.0, 18.5), (5.5, 18.5), (5.5, 14.0)], false);
        b.line(18.5, 5.5, 13.0, 11.0);
        b.line(5.5, 18.5, 11.0, 13.0);
    });
}

pub fn draw_comment_icon(
    text: &mut TextEngine,
    dl: &mut DrawList,
    cx: f32,
    cy: f32,
    size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, ICON_COMMENT, cx, cy, size, scale, color, |b: &mut IconBuilder| {
        b.rounded_rect(4.5, 5.0, 15.0, 11.5, 2.5, false);
        b.polyline(&[(8.5, 16.5), (8.5, 20.0), (12.5, 16.5)], false);
    });
}
