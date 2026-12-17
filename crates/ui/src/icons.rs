//! Crisp 24×24 SDF vector icons for `veltermui`, rasterized on demand into
//! `vellum::text::TextEngine`'s shared R8 glyph atlas so icons draw in 1 Vulkan pass.

use std::f32::consts::PI;
use vellum::icon::IconBuilder;
use vellum::prim::DrawList;
use vellum::text::TextEngine;

#[repr(u32)]
#[allow(dead_code)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AgIcon {
    BrandMark = 1,
    Plus = 2,
    Folder = 3,
    ChevronRight = 4,
    ChevronDown = 5,
    Send = 6,
    Revive = 7,
    Kill = 8,
    Restart = 9,
    Trash = 10,
    Theme = 11,
    Sidebar = 12,
    Close = 13,
    Help = 14,
    Diff = 15,
    Import = 16,
    Image = 17,
}

pub fn draw_icon_centered(
    text: &mut TextEngine,
    dl: &mut DrawList,
    icon: AgIcon,
    cx: f32,
    cy: f32,
    logical_size: f32,
    scale: f32,
    color: u32,
) {
    text.draw_icon_centered_with(dl, icon as u32, cx, cy, logical_size, scale, color, |b| {
        build_icon(icon, b)
    });
}

fn build_icon(icon: AgIcon, b: &mut IconBuilder) {
    match icon {
        AgIcon::BrandMark => {
            b.rounded_rect_styled(2.5, 3.5, 19.0, 17.0, 3.2, false, 1.7, 0.72);
            b.polyline_styled(&[(6.5, 9.0), (10.5, 12.0), (6.5, 15.0)], false, 1.9, 1.0);
            b.line_styled(12.2, 15.0, 17.5, 15.0, 1.9, 1.0);
        }
        AgIcon::Plus => {
            b.line(12.0, 5.5, 12.0, 18.5);
            b.line(5.5, 12.0, 18.5, 12.0);
        }
        AgIcon::Folder => {
            b.polyline(
                &[
                    (3.0, 6.5),
                    (9.5, 6.5),
                    (11.5, 8.8),
                    (21.0, 8.8),
                    (21.0, 19.0),
                    (3.0, 19.0),
                ],
                true,
            );
        }
        AgIcon::ChevronRight => {
            b.polyline(&[(9.0, 6.5), (15.0, 12.0), (9.0, 17.5)], false);
        }
        AgIcon::ChevronDown => {
            b.polyline(&[(6.5, 9.0), (12.0, 15.0), (17.5, 9.0)], false);
        }
        AgIcon::Send => {
            // Symmetric paper-plane silhouette along the bottom-left -> top-right diagonal.
            b.polyline(&[(3.5, 10.5), (20.0, 4.0), (13.5, 20.5), (10.5, 13.5)], true);
            b.line(10.5, 13.5, 20.0, 4.0);
        }
        AgIcon::Revive => {
            b.polyline(&[(8.0, 5.5), (18.5, 12.0), (8.0, 18.5)], true);
        }
        AgIcon::Kill => {
            b.rounded_rect(6.0, 6.0, 12.0, 12.0, 2.0, false);
        }
        AgIcon::Restart => {
            // 306° clockwise arc ending cleanly at the arrowhead tip (16.8, 7.2).
            b.arc(12.0, 12.0, 6.8, 0.05 * PI, 1.75 * PI);
            b.polyline(&[(13.2, 7.2), (16.8, 7.2), (16.8, 3.6)], false);
        }
        AgIcon::Trash => {
            b.line(4.5, 6.5, 19.5, 6.5);
            b.polyline(&[(9.0, 6.5), (9.8, 4.0), (14.2, 4.0), (15.0, 6.5)], false);
            b.polyline(&[(6.5, 6.5), (7.5, 19.5), (16.5, 19.5), (17.5, 6.5)], false);
        }
        AgIcon::Theme => {
            b.circle(12.0, 12.0, 7.2, false);
            b.filled_half_disk(12.0, 12.0, 7.2, true);
        }
        AgIcon::Sidebar => {
            b.rounded_rect(3.0, 4.5, 18.0, 15.0, 2.5, false);
            b.line(9.5, 4.5, 9.5, 19.5);
        }
        AgIcon::Close => {
            b.line(6.5, 6.5, 17.5, 17.5);
            b.line(17.5, 6.5, 6.5, 17.5);
        }
        AgIcon::Help => {
            b.circle_styled(12.0, 12.0, 8.0, false, 1.6, 0.9);
            b.arc_styled(12.0, 9.2, 2.5, -PI, 0.5 * PI, 1.6, 1.0);
            b.line_styled(12.0, 11.7, 12.0, 13.3, 1.6, 1.0);
            b.circle(12.0, 16.5, 1.0, true);
        }
        AgIcon::Diff => {
            // Vertically centered ± diff indicator (span 5.5..18.5 around y=12.0).
            b.line(12.0, 5.5, 12.0, 13.5);
            b.line(8.0, 9.5, 16.0, 9.5);
            b.line(8.0, 18.5, 16.0, 18.5);
        }
        AgIcon::Import => {
            // Downward arrow into an open tray.
            b.line(12.0, 3.5, 12.0, 14.5);
            b.polyline(&[(8.0, 10.5), (12.0, 14.5), (16.0, 10.5)], false);
            b.polyline(
                &[(4.5, 14.5), (4.5, 19.5), (19.5, 19.5), (19.5, 14.5)],
                false,
            );
        }
        AgIcon::Image => {
            // Picture frame with a mountain ridge, as in the images-view mockup.
            b.rounded_rect(3.0, 4.0, 18.0, 16.0, 2.0, false);
            b.polyline(
                &[
                    (3.0, 16.0),
                    (8.0, 11.0),
                    (12.0, 15.0),
                    (15.0, 12.0),
                    (21.0, 18.0),
                ],
                false,
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL_ICONS: [AgIcon; 17] = [
        AgIcon::BrandMark,
        AgIcon::Plus,
        AgIcon::Folder,
        AgIcon::ChevronRight,
        AgIcon::ChevronDown,
        AgIcon::Send,
        AgIcon::Revive,
        AgIcon::Kill,
        AgIcon::Restart,
        AgIcon::Trash,
        AgIcon::Theme,
        AgIcon::Sidebar,
        AgIcon::Close,
        AgIcon::Help,
        AgIcon::Diff,
        AgIcon::Import,
        AgIcon::Image,
    ];

    #[test]
    fn rasterizes_all_ag_icons_without_panicking() {
        let mut text = TextEngine::new();
        let mut dl = DrawList::new(64);
        dl.begin(256.0, 256.0);

        for (i, icon) in ALL_ICONS.iter().copied().enumerate() {
            let before = dl.prims.len();
            draw_icon_centered(
                &mut text,
                &mut dl,
                icon,
                16.0 + (i as f32) * 12.0,
                16.0,
                16.0,
                1.0,
                0xFFFF_FFFF,
            );
            assert_eq!(
                dl.prims.len(),
                before + 1,
                "icon {icon:?} should emit exactly one glyph primitive"
            );
            let p = dl.prims.last().unwrap();
            assert!(p.rect[2] > 0.0 && p.rect[3] > 0.0);
        }
        assert!(text.has_pending_upload());
    }
}
