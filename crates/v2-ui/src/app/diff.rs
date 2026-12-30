//! Hidden-ref checkpoint Diff inspector (split & modal) with inline review notes.

use super::*;

impl App {
    pub(super) fn draw_diff_pane(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let mut r = Rect::from(rect);
        dl.rect_sides(r, R_NONE, pal.sec, bdr, pal.bdr, Sides::LEFT);

        let hdr = r.cut_top(34.0 * s);
        dl.rect_sides(hdr, R_NONE, Color::TRANSPARENT, bdr, pal.bdr, Sides::BOTTOM);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_BODY * s,
            hdr.x + 12.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_BODY * s),
            hdr.w - 176.0 * s,
            pal.fg,
            "Checkpoint Diff",
        );

        let btn_h = 24.0 * s;
        let btn_y = hdr.y + 5.0 * s;
        let rw_r = Rect::new(hdr.right() - 160.0 * s, btn_y, 66.0 * s, btn_h);
        let md_r = Rect::new(hdr.right() - 88.0 * s, btn_y, 52.0 * s, btn_h);
        let cl_r = Rect::new(hdr.right() - 30.0 * s, btn_y, btn_h, btn_h);

        // Rewind button with SDF icon
        let rw_bg = if self.is_hovered(&HitTarget::RewindLatest) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(rw_r.x, rw_r.y, rw_r.w, rw_r.h, R_SM * s, rw_bg, bdr, pal.bdr);
        draw_rewind_icon(text, dl, rw_r.x + 12.0 * s, rw_r.center().1, 11.0, s, pal.fg);
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            rw_r.x + 22.0 * s,
            baseline_center(rw_r.y, rw_r.h, FONT_MICRO * s),
            rw_r.w - 24.0 * s,
            pal.fg,
            "Rewind",
        );
        self.hits.push(rw_r, HitTarget::RewindLatest);

        // Modal / Split toggle with SDF icon
        let md_bg = if self.is_hovered(&HitTarget::ToggleDiffModal) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(md_r.x, md_r.y, md_r.w, md_r.h, R_SM * s, md_bg, bdr, pal.bdr);
        draw_expand_icon(text, dl, md_r.x + 11.0 * s, md_r.center().1, 10.0, s, pal.mut_fg);
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            md_r.x + 20.0 * s,
            baseline_center(md_r.y, md_r.h, FONT_MICRO * s),
            md_r.w - 22.0 * s,
            pal.fg,
            if self.diff_modal { "Split" } else { "Full" },
        );
        self.hits.push(md_r, HitTarget::ToggleDiffModal);

        // Close button with SDF icon
        let cl_bg = if self.is_hovered(&HitTarget::CloseDiff) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(cl_r.x, cl_r.y, cl_r.w, cl_r.h, R_SM * s, cl_bg, bdr, pal.bdr);
        let (cl_cx, cl_cy) = cl_r.center();
        draw_close_icon(text, dl, cl_cx, cl_cy, 11.0, s, pal.mut_fg);
        self.hits.push(cl_r, HitTarget::CloseDiff);

        let files = self.active_thread().diff_files.clone();
        if files.is_empty() {
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_BODY * s,
                r.x + 14.0 * s,
                r.y + 26.0 * s,
                r.w - 28.0 * s,
                pal.mut_fg,
                "Working tree clean — diffs appear here after a turn edits files.",
            );
            return;
        }

        // File selector list
        let list_h = ((files.len().min(4) as f32) * 24.0 * s) + 4.0 * s;
        let list_r = r.cut_top(list_h);
        let mut fy = list_r.y + 2.0 * s;
        for (i, f) in files.iter().take(4).enumerate() {
            let fr = Rect::new(list_r.x + bdr, fy, list_r.w - bdr, 24.0 * s);
            let tgt = HitTarget::DiffFile(i);
            if i == self.diff_file_idx {
                dl.rect_sides(fr, R_NONE, pal.sel, ACCENT_BAR_W * s, pal.acc, Sides::LEFT);
            } else if self.is_hovered(&tgt) {
                dl.fill_rect(fr, R_NONE, pal.hov);
            }
            text.draw_elided(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                fr.x + 10.0 * s,
                baseline_center(fr.y, fr.h, FONT_MICRO * s),
                fr.w - 74.0 * s,
                pal.fg,
                &f.path,
            );
            let stat = format!("+{} -{}", f.additions, f.deletions);
            text.draw_line(
                dl,
                FontFace::Mono,
                FONT_MICRO * s,
                fr.right() - 60.0 * s,
                baseline_center(fr.y, fr.h, FONT_MICRO * s),
                54.0 * s,
                pal.ok,
                &stat,
            );
            self.hits.push(fr, tgt);
            fy += 24.0 * s;
        }

        let comments = self.active_thread().diff_comments.clone();
        let footer = if comments.is_empty() {
            None
        } else {
            Some(r.cut_bottom(36.0 * s))
        };
        let code_r = Rect::new(r.x, r.y, r.w, r.h.max(1.0));
        let code_clip = Rect::new(
            code_r.x + bdr,
            code_r.y + bdr,
            (code_r.w - bdr).max(0.0),
            (code_r.h - bdr).max(0.0),
        );
        dl.rect_sides(code_r, R_NONE, pal.bg, bdr, pal.bdr, Sides::TOP | Sides::LEFT);

        let f = &files[self.diff_file_idx.min(files.len() - 1)];
        let diff_lang = lang_from_path(&f.path);
        let lh = 17.5 * s;
        let mut ly = code_r.y + 8.0 * s - self.diff_scroll_y;
        let active_draft = self.diff_draft.clone();

        dl.with_clip(code_clip, |dl| {
            for (li, ln) in f.lines.iter().enumerate() {
                let line_rect = Rect::new(code_r.x + bdr, ly, code_r.w - bdr, lh);
                let tgt = HitTarget::DiffLine(li);
                let line_hovered = self.is_hovered(&tgt);
                if ly + lh >= code_r.y && ly <= code_r.bottom() {
                    let (bg, sign_col, prefix) = match ln.kind {
                        DiffLineKind::Add => (Some(pal.ok.alpha(0.095)), pal.ok, "+"),
                        DiffLineKind::Del => (Some(pal.err.alpha(0.10)), pal.err, "-"),
                        DiffLineKind::Hunk => (Some(pal.sec), pal.info, ""),
                        DiffLineKind::Context => (None, pal.ph, " "),
                    };
                    if line_hovered {
                        dl.fill_rect(line_rect, R_NONE, pal.hov);
                    } else if let Some(bgc) = bg {
                        dl.fill_rect(line_rect, R_NONE, bgc);
                    }
                    if line_hovered {
                        draw_comment_icon(
                            text,
                            dl,
                            code_r.right() - 14.0 * s,
                            ly + lh * 0.5,
                            10.0,
                            s,
                            pal.acc,
                        );
                    }
                    if ln.kind == DiffLineKind::Hunk {
                        text.draw_elided(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            code_r.x + 10.0 * s,
                            ly + 12.5 * s,
                            code_r.w - 30.0 * s,
                            sign_col,
                            &ln.text,
                        );
                    } else {
                        let sign_w = text.draw_line(
                            dl,
                            FontFace::MonoBold,
                            FONT_MICRO * s,
                            code_r.x + 10.0 * s,
                            ly + 12.5 * s,
                            14.0 * s,
                            sign_col,
                            prefix,
                        );
                        let mut cx = code_r.x + 10.0 * s + sign_w;
                        let right_lim = code_r.right() - 22.0 * s;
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
                            cx += text.draw_line(
                                dl,
                                FontFace::Mono,
                                FONT_MICRO * s,
                                cx,
                                ly + 12.5 * s,
                                rem,
                                col,
                                &sp.text,
                            );
                        }
                    }
                    self.hits.push_clipped(line_rect, code_clip, tgt);
                }
                ly += lh;

                // Existing pinned inline review comments on this line
                for cm in comments
                    .iter()
                    .filter(|c| c.file_path == f.path && c.line_idx == li)
                {
                    let ch = 26.0 * s;
                    if ly + ch >= code_r.y && ly <= code_r.bottom() {
                        let cm_r = Rect::new(
                            code_r.x + 12.0 * s,
                            ly + 2.0 * s,
                            code_r.w - 24.0 * s,
                            ch - 4.0 * s,
                        );
                        dl.rect_bordered(
                            cm_r.x, cm_r.y, cm_r.w, cm_r.h, R_SM * s, pal.sec, bdr, pal.acc,
                        );
                        draw_comment_icon(
                            text,
                            dl,
                            code_r.x + 22.0 * s,
                            ly + ch * 0.5,
                            10.0,
                            s,
                            pal.acc,
                        );
                        text.draw_elided(
                            dl,
                            FontFace::UiRegular,
                            FONT_MICRO * s,
                            code_r.x + 32.0 * s,
                            baseline_center(cm_r.y, cm_r.h, FONT_MICRO * s),
                            code_r.w - 48.0 * s,
                            pal.fg,
                            &cm.note,
                        );
                    }
                    ly += ch;
                }

                // Active inline comment draft editor right under the clicked line
                if let Some(ref d) = active_draft
                    && d.file_path == f.path
                    && d.line_idx == li
                {
                    let dh_box = 32.0 * s;
                    if ly + dh_box >= code_r.y && ly <= code_r.bottom() {
                        let dr = Rect::new(
                            code_r.x + 12.0 * s,
                            ly + 2.0 * s,
                            code_r.w - 24.0 * s,
                            dh_box - 4.0 * s,
                        );
                        dl.rect_bordered(
                            dr.x, dr.y, dr.w, dr.h, R_SM * s, pal.bg, bdr, pal.acc,
                        );
                        let display = if d.input.is_empty() {
                            "Type inline review note (Enter to pin, Esc to cancel)..."
                        } else {
                            d.input.as_str()
                        };
                        let col = if d.input.is_empty() { pal.ph } else { pal.fg };
                        text.draw_elided(
                            dl,
                            FontFace::UiRegular,
                            FONT_MICRO * s,
                            code_r.x + 20.0 * s,
                            baseline_center(dr.y, dr.h, FONT_MICRO * s),
                            code_r.w - 40.0 * s,
                            col,
                            display,
                        );
                    }
                    ly += dh_box;
                }
            }
        });

        // Dispatch footer when >=1 inline review comments are anchored
        if let Some(ft) = footer {
            dl.rect_sides(ft, R_NONE, pal.sec, bdr, pal.bdr, Sides::TOP | Sides::LEFT);
            let lbl = format!("Send {} note(s) to agent", comments.len());
            let sb_w = text.measure(FontFace::UiSemiBold, FONT_META * s, &lbl) + 22.0 * s;
            let sb_r = Rect::new(ft.x + 10.0 * s, ft.y + 6.0 * s, sb_w, 24.0 * s);
            dl.fill_rect(sb_r, R_SM * s, pal.acc);
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_META * s,
                sb_r.x + 11.0 * s,
                baseline_center(sb_r.y, sb_r.h, FONT_META * s),
                sb_w - 14.0 * s,
                pal.acc_fg,
                &lbl,
            );
            self.hits.push(sb_r, HitTarget::SendDiffComments);

            let clr_r = Rect::new(sb_r.right() + 6.0 * s, ft.y + 6.0 * s, 46.0 * s, 24.0 * s);
            dl.rect_bordered(
                clr_r.x, clr_r.y, clr_r.w, clr_r.h, R_SM * s, pal.bg, bdr, pal.bdr,
            );
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_MICRO * s,
                clr_r.x + 9.0 * s,
                baseline_center(clr_r.y, clr_r.h, FONT_MICRO * s),
                32.0 * s,
                pal.mut_fg,
                "Clear",
            );
            self.hits.push(clr_r, HitTarget::ClearDiffComments);
        }
    }
}
