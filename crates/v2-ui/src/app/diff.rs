//! Hidden-ref checkpoint Diff inspector (split & modal) with inline review notes.

use super::*;

impl App {
    pub(super) fn draw_diff_pane(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        let pal = ui.pal;
        let s = ui.scale;
        let bdr = ui.bdr();
        let mut r = area;
        ui.panel(r, pal.sec, Sides::LEFT, pal.bdr);

        let hdr = r.cut_top(ui.px(34.0));
        ui.panel(hdr, Color::TRANSPARENT, Sides::BOTTOM, pal.bdr);
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_BODY,
            hdr.x + ui.px(12.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_BODY)),
            hdr.w - ui.px(176.0),
            pal.fg,
            "Checkpoint Diff",
        );

        let btn_h = ui.px(24.0);
        let btn_y = hdr.y + ui.px(5.0);
        let rw_r = Rect::new(hdr.right() - ui.px(160.0), btn_y, ui.px(66.0), btn_h);
        let md_r = Rect::new(hdr.right() - ui.px(88.0), btn_y, ui.px(52.0), btn_h);
        let cl_r = Rect::new(hdr.right() - ui.px(30.0), btn_y, btn_h, btn_h);

        // Rewind button with SDF icon
        let rw_bg = if ui.is_hovered(&HitTarget::RewindLatest) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(rw_r, ui.px(R_SM), rw_bg, pal.bdr);
        draw_rewind_icon(
            ui.text,
            ui.dl,
            rw_r.x + ui.px(12.0),
            rw_r.center().1,
            11.0,
            s,
            pal.fg,
        );
        ui.text_line(
            FontFace::UiRegular,
            FONT_MICRO,
            rw_r.x + ui.px(22.0),
            baseline_center(rw_r.y, rw_r.h, ui.px(FONT_MICRO)),
            rw_r.w - ui.px(24.0),
            pal.fg,
            "Rewind",
        );
        ui.hit(rw_r, HitTarget::RewindLatest);

        // Modal / Split toggle with SDF icon
        let md_bg = if ui.is_hovered(&HitTarget::ToggleDiffModal) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(md_r, ui.px(R_SM), md_bg, pal.bdr);
        draw_expand_icon(
            ui.text,
            ui.dl,
            md_r.x + ui.px(11.0),
            md_r.center().1,
            10.0,
            s,
            pal.mut_fg,
        );
        ui.text_line(
            FontFace::UiRegular,
            FONT_MICRO,
            md_r.x + ui.px(20.0),
            baseline_center(md_r.y, md_r.h, ui.px(FONT_MICRO)),
            md_r.w - ui.px(22.0),
            pal.fg,
            if self.diff_modal { "Split" } else { "Full" },
        );
        ui.hit(md_r, HitTarget::ToggleDiffModal);

        // Close button with SDF icon
        let cl_bg = if ui.is_hovered(&HitTarget::CloseDiff) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(cl_r, ui.px(R_SM), cl_bg, pal.bdr);
        let (cl_cx, cl_cy) = cl_r.center();
        draw_close_icon(ui.text, ui.dl, cl_cx, cl_cy, 11.0, s, pal.mut_fg);
        ui.hit(cl_r, HitTarget::CloseDiff);

        let thread = self.active_thread();
        let files = &thread.diff_files;
        if files.is_empty() {
            ui.text_line(
                FontFace::UiRegular,
                FONT_BODY,
                r.x + ui.px(14.0),
                r.y + ui.px(26.0),
                r.w - ui.px(28.0),
                pal.mut_fg,
                "Working tree clean — diffs appear here after a turn edits files.",
            );
            return;
        }

        // File selector list
        let list_h = ((files.len().min(4) as f32) * ui.px(24.0)) + ui.px(4.0);
        let list_r = r.cut_top(list_h);
        let mut fy = list_r.y + ui.px(2.0);
        for (i, f) in files.iter().take(4).enumerate() {
            let fr = Rect::new(list_r.x + bdr, fy, list_r.w - bdr, ui.px(24.0));
            let tgt = HitTarget::DiffFile(i);
            if i == self.diff_file_idx {
                ui.dl.rect_sides(
                    fr,
                    R_NONE,
                    pal.sel,
                    ui.px(ACCENT_BAR_W),
                    pal.acc,
                    Sides::LEFT,
                );
            } else if ui.is_hovered(&tgt) {
                ui.dl.fill_rect(fr, R_NONE, pal.hov);
            }
            ui.text_elided(
                FontFace::Mono,
                FONT_MICRO,
                fr.x + ui.px(10.0),
                baseline_center(fr.y, fr.h, ui.px(FONT_MICRO)),
                fr.w - ui.px(74.0),
                pal.fg,
                &f.path,
            );
            let stat = format!("+{} -{}", f.additions, f.deletions);
            ui.text_line(
                FontFace::Mono,
                FONT_MICRO,
                fr.right() - ui.px(60.0),
                baseline_center(fr.y, fr.h, ui.px(FONT_MICRO)),
                ui.px(54.0),
                pal.ok,
                &stat,
            );
            ui.hit(fr, tgt);
            fy += ui.px(24.0);
        }

        let comments = &thread.diff_comments;
        let footer = if comments.is_empty() {
            None
        } else {
            Some(r.cut_bottom(ui.px(36.0)))
        };
        let code_r = Rect::new(r.x, r.y, r.w, r.h.max(1.0));
        let code_clip = Rect::new(
            code_r.x + bdr,
            code_r.y + bdr,
            (code_r.w - bdr).max(0.0),
            (code_r.h - bdr).max(0.0),
        );
        ui.panel(code_r, pal.bg, Sides::TOP | Sides::LEFT, pal.bdr);

        let f = &files[self.diff_file_idx.min(files.len() - 1)];
        let diff_lang = lang_from_path(&f.path);
        let lh = ui.px(17.5);
        let mut ly = code_r.y + ui.px(8.0) - self.diff_scroll_y;

        ui.clipped(code_clip, |ui| {
            for (li, ln) in f.lines.iter().enumerate() {
                let line_rect = Rect::new(code_r.x + bdr, ly, code_r.w - bdr, lh);
                let tgt = HitTarget::DiffLine(li);
                let line_hovered = ui.is_hovered(&tgt);
                if ly + lh >= code_r.y && ly <= code_r.bottom() {
                    let (bg, sign_col, prefix) = match ln.kind {
                        DiffLineKind::Add => (Some(pal.ok.alpha(0.095)), pal.ok, "+"),
                        DiffLineKind::Del => (Some(pal.err.alpha(0.10)), pal.err, "-"),
                        DiffLineKind::Hunk => (Some(pal.sec), pal.info, ""),
                        DiffLineKind::Context => (None, pal.ph, " "),
                    };
                    if line_hovered {
                        ui.dl.fill_rect(line_rect, R_NONE, pal.hov);
                    } else if let Some(bgc) = bg {
                        ui.dl.fill_rect(line_rect, R_NONE, bgc);
                    }
                    if line_hovered {
                        draw_comment_icon(
                            ui.text,
                            ui.dl,
                            code_r.right() - ui.px(14.0),
                            ly + lh * 0.5,
                            10.0,
                            s,
                            pal.acc,
                        );
                    }
                    if ln.kind == DiffLineKind::Hunk {
                        ui.text_elided(
                            FontFace::Mono,
                            FONT_MICRO,
                            code_r.x + ui.px(10.0),
                            ly + ui.px(12.5),
                            code_r.w - ui.px(30.0),
                            sign_col,
                            &ln.text,
                        );
                    } else {
                        let sign_w = ui.text_line(
                            FontFace::MonoBold,
                            FONT_MICRO,
                            code_r.x + ui.px(10.0),
                            ly + ui.px(12.5),
                            ui.px(14.0),
                            sign_col,
                            prefix,
                        );
                        let mut cx = code_r.x + ui.px(10.0) + sign_w;
                        let right_lim = code_r.right() - ui.px(22.0);
                        let spans = highlight_code_line_for_lang(&ln.text, diff_lang);
                        for sp in &spans {
                            let rem = (right_lim - cx).max(0.0);
                            if rem <= 1.0 {
                                break;
                            }
                            let col = if ln.kind == DiffLineKind::Context
                                && sp.style == SpanStyle::Plain
                            {
                                pal.mut_fg
                            } else {
                                code_span_color(sp.style, pal)
                            };
                            cx += ui.text_line(
                                FontFace::Mono,
                                FONT_MICRO,
                                cx,
                                ly + ui.px(12.5),
                                rem,
                                col,
                                &sp.text,
                            );
                        }
                    }
                    ui.hit(line_rect, tgt);
                }
                ly += lh;

                // Existing pinned inline review comments on this line
                for cm in comments
                    .iter()
                    .filter(|c| c.file_path == f.path && c.line_idx == li)
                {
                    let ch = ui.px(26.0);
                    if ly + ch >= code_r.y && ly <= code_r.bottom() {
                        let cm_r = Rect::new(
                            code_r.x + ui.px(12.0),
                            ly + ui.px(2.0),
                            code_r.w - ui.px(24.0),
                            ch - ui.px(4.0),
                        );
                        ui.card(cm_r, ui.px(R_SM), pal.sec, pal.acc);
                        draw_comment_icon(
                            ui.text,
                            ui.dl,
                            code_r.x + ui.px(22.0),
                            ly + ch * 0.5,
                            10.0,
                            s,
                            pal.acc,
                        );
                        ui.text_elided(
                            FontFace::UiRegular,
                            FONT_MICRO,
                            code_r.x + ui.px(32.0),
                            baseline_center(cm_r.y, cm_r.h, ui.px(FONT_MICRO)),
                            code_r.w - ui.px(48.0),
                            pal.fg,
                            &cm.note,
                        );
                    }
                    ly += ch;
                }

                // Active inline comment draft editor right under the clicked line
                if let Some(ref draft) = self.diff_draft
                    && draft.file_path == f.path
                    && draft.line_idx == li
                {
                    let dh_box = ui.px(32.0);
                    if ly + dh_box >= code_r.y && ly <= code_r.bottom() {
                        let input_r = Rect::new(
                            code_r.x + ui.px(12.0),
                            ly + ui.px(2.0),
                            code_r.w - ui.px(24.0),
                            dh_box - ui.px(4.0),
                        );
                        draw_modal_input(
                            ui.dl,
                            ui.text,
                            ui.pal,
                            input_r,
                            ui.scale,
                            "",
                            &draft.input,
                            "Type review note and press Enter...",
                            true,
                            1.0,
                        );
                    }
                    ly += dh_box;
                }
            }
        });

        // Dispatch footer when >=1 inline review comments are anchored
        if let Some(ft) = footer {
            ui.panel(ft, pal.sec, Sides::TOP | Sides::LEFT, pal.bdr);
            let lbl = format!("Send {} note(s) to agent", comments.len());
            let sb_w = ui.text.measure(FontFace::UiSemiBold, ui.px(FONT_META), &lbl) + ui.px(22.0);
            let sb_r = Rect::new(ft.x + ui.px(10.0), ft.y + ui.px(6.0), sb_w, ui.px(24.0));
            ui.dl.fill_rect(sb_r, ui.px(R_SM), pal.acc);
            ui.text_line(
                FontFace::UiSemiBold,
                FONT_META,
                sb_r.x + ui.px(11.0),
                baseline_center(sb_r.y, sb_r.h, ui.px(FONT_META)),
                sb_w - ui.px(14.0),
                pal.acc_fg,
                &lbl,
            );
            ui.hit(sb_r, HitTarget::SendDiffComments);

            let clr_r = Rect::new(
                sb_r.right() + ui.px(6.0),
                ft.y + ui.px(6.0),
                ui.px(46.0),
                ui.px(24.0),
            );
            ui.card(clr_r, ui.px(R_SM), pal.bg, pal.bdr);
            ui.text_line(
                FontFace::UiRegular,
                FONT_MICRO,
                clr_r.x + ui.px(9.0),
                baseline_center(clr_r.y, clr_r.h, ui.px(FONT_MICRO)),
                ui.px(32.0),
                pal.mut_fg,
                "Clear",
            );
            ui.hit(clr_r, HitTarget::ClearDiffComments);
        }
    }
}
