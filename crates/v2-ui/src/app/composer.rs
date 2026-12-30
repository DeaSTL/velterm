//! Multiline SDK prompt composer, inline Tab ghost completion, and queue/steer bar.

use super::*;

impl App {
    pub(super) fn draw_composer(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let r = Rect::from(rect);
        dl.rect_sides(r, R_NONE, pal.sec, bdr, pal.bdr, Sides::TOP);

        let col_w = (r.w - 32.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
        let box_r = r.center_box(col_w, r.h - 20.0 * s);
        let focused = self.mode == UiMode::Compose && self.window_focused;
        dl.rect_bordered(
            box_r.x,
            box_r.y,
            box_r.w,
            box_r.h,
            R_MD * s,
            pal.bg,
            bdr,
            if focused { pal.acc } else { pal.bdr },
        );
        self.hits
            .push_cursor(box_r, HitTarget::FocusComposer, CursorShape::Text);

        let ghost_suffix = self.active_ghost_suffix();
        let sug_count = self.active_thread().next_suggestions.len();
        let has_question = self.active_thread().pending_question().is_some();
        let next_queued_preview = self
            .active_thread()
            .queued_prompts
            .first()
            .map(|q| format!("Next queued: {}", q.prompt));
        let text_clip = Rect::new(
            box_r.x + 10.0 * s,
            box_r.y + 6.0 * s,
            box_r.w - 20.0 * s,
            (box_r.h - 34.0 * s).max(18.0 * s),
        );
        dl.with_clip(text_clip, |dl| {
            if self.composer.is_empty() {
                let ghost_owned: String = if has_question {
                    "Answer agent's question and press Enter...".to_owned()
                } else if let Some(ref qprev) = next_queued_preview {
                    qprev.clone()
                } else {
                    ghost_suffix
                        .as_deref()
                        .unwrap_or("Message agent via native SDK... (/ for commands, Shift+Enter newline)")
                        .to_owned()
                };
                let show_tab_hint =
                    !has_question && next_queued_preview.is_none() && ghost_suffix.is_some();
                let hint_lbl = if show_tab_hint && sug_count > 1 {
                    format!("Tab  {}/{}", (self.suggestion_idx % sug_count) + 1, sug_count)
                } else {
                    "Tab".to_owned()
                };
                let tab_w = if show_tab_hint {
                    text.measure(FontFace::Mono, FONT_MICRO * s, &hint_lbl) + 14.0 * s
                } else {
                    0.0
                };
                text.draw_elided(
                    dl,
                    FontFace::UiRegular,
                    FONT_BODY * s,
                    box_r.x + 14.0 * s,
                    box_r.y + 22.0 * s,
                    (box_r.w - 28.0 * s - tab_w).max(40.0 * s),
                    if has_question {
                        pal.warn.alpha(0.90)
                    } else {
                        pal.ph
                    },
                    &ghost_owned,
                );
                if show_tab_hint {
                    let tr = Rect::new(
                        box_r.right() - tab_w - 10.0 * s,
                        box_r.y + 10.0 * s,
                        tab_w,
                        18.0 * s,
                    );
                    dl.rect_bordered(tr.x, tr.y, tr.w, tr.h, 3.0 * s, pal.sec, bdr, pal.bdr);
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        tr.x + 6.0 * s,
                        baseline_center(tr.y, tr.h, FONT_MICRO * s),
                        tab_w - 8.0 * s,
                        pal.mut_fg,
                        &hint_lbl,
                    );
                }
                if focused {
                    dl.rect(
                        box_r.x + 12.0 * s,
                        box_r.y + 10.0 * s,
                        1.8 * s,
                        15.0 * s,
                        0.0,
                        pal.acc,
                    );
                }
            } else {
                let lh = 17.0 * s;
                let start_row = self.composer.row.saturating_sub(2);
                for (vi, row_idx) in (start_row..self.composer.lines.len()).take(3).enumerate() {
                    let line = &self.composer.lines[row_idx];
                    let base_y = box_r.y + 21.0 * s + (vi as f32) * lh;
                    let drawn_w = text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_BODY * s,
                        box_r.x + 12.0 * s,
                        base_y,
                        box_r.w - 24.0 * s,
                        pal.fg,
                        line,
                    );
                    if row_idx == 0
                        && let Some(ref suf) = ghost_suffix
                    {
                        let gx = box_r.x + 12.0 * s + drawn_w;
                        let rem = (box_r.right() - 54.0 * s - gx).max(0.0);
                        if rem > 12.0 * s {
                            text.draw_elided(
                                dl,
                                FontFace::UiRegular,
                                FONT_BODY * s,
                                gx,
                                base_y,
                                rem,
                                pal.ph,
                                suf,
                            );
                            let tr = Rect::new(
                                box_r.right() - 42.0 * s,
                                box_r.y + 10.0 * s,
                                32.0 * s,
                                18.0 * s,
                            );
                            dl.rect_bordered(
                                tr.x, tr.y, tr.w, tr.h, 3.0 * s, pal.sec, bdr, pal.bdr,
                            );
                            text.draw_line(
                                dl,
                                FontFace::Mono,
                                FONT_MICRO * s,
                                tr.x + 6.0 * s,
                                baseline_center(tr.y, tr.h, FONT_MICRO * s),
                                24.0 * s,
                                pal.mut_fg,
                                "Tab",
                            );
                        }
                    }
                    if focused && row_idx == self.composer.row {
                        let prefix = &line[..self.composer.col.min(line.len())];
                        let cx_pos = box_r.x
                            + 12.0 * s
                            + text.measure(FontFace::UiRegular, FONT_BODY * s, prefix);
                        dl.rect(cx_pos, base_y - 12.0 * s, 1.8 * s, 15.0 * s, 0.0, pal.acc);
                    }
                }
            }
        });

        // Bottom control strip inside composer
        let bar_y = box_r.bottom() - 30.0 * s;
        let pill_h = 24.0 * s;
        let acct = self.account_by_id(&self.active_thread().account_id).cloned();
        let acct_lbl = acct
            .as_ref()
            .map(|a| {
                if a.auth_state == AuthState::LoginRequired {
                    format!("{} · Sign in", a.display_name)
                } else if let Some(q) = a.quotas.first() {
                    format!("{} · {} {}%", a.display_name, q.label, q.used_pct.round() as u32)
                } else {
                    a.display_name.clone()
                }
            })
            .unwrap_or_else(|| self.active_thread().account_id.clone());
        let acct_col = acct
            .as_ref()
            .map(|a| Color(a.accent_rgba))
            .unwrap_or(pal.acc);

        let ap_w = text.measure(FontFace::UiRegular, FONT_META * s, &acct_lbl) + 28.0 * s;
        let ap_r = Rect::new(box_r.x + 10.0 * s, bar_y, ap_w, pill_h);
        let ap_bg = if self.is_hovered(&HitTarget::ToggleAcctPopover) {
            pal.hov
        } else {
            pal.sec
        };
        dl.rect_bordered(ap_r.x, ap_r.y, ap_r.w, ap_r.h, R_SM * s, ap_bg, bdr, pal.bdr);
        dl.rect(
            ap_r.x + 8.0 * s,
            ap_r.y + 9.0 * s,
            6.0 * s,
            6.0 * s,
            3.0 * s,
            acct_col,
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            ap_r.x + 19.0 * s,
            baseline_center(ap_r.y, ap_r.h, FONT_META * s),
            ap_w - 22.0 * s,
            pal.fg,
            &acct_lbl,
        );
        self.hits.push(ap_r, HitTarget::ToggleAcctPopover);

        // Live Model selector pill right beside Account pill
        let active_model_id = self
            .active_thread()
            .model
            .clone()
            .or_else(|| acct.as_ref().and_then(|a| a.default_model.clone()));
        let model_lbl = match active_model_id.as_deref() {
            Some(mid) => acct
                .as_ref()
                .and_then(|a| a.models.iter().find(|m| m.id == mid))
                .map(|m| m.label.clone())
                .unwrap_or_else(|| mid.to_owned()),
            None => "Model · Auto".to_owned(),
        };
        let md_w = (text.measure(FontFace::UiRegular, FONT_META * s, &model_lbl) + 20.0 * s)
            .min(185.0 * s);
        let md_r = Rect::new(ap_r.right() + 6.0 * s, bar_y, md_w, pill_h);
        let md_bg = if self.model_popover_open {
            pal.sel
        } else if self.is_hovered(&HitTarget::ToggleModelPopover) {
            pal.hov
        } else {
            pal.sec
        };
        dl.rect_bordered(
            md_r.x,
            md_r.y,
            md_r.w,
            md_r.h,
            R_SM * s,
            md_bg,
            bdr,
            if self.model_popover_open { pal.acc } else { pal.bdr },
        );
        text.draw_elided(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            md_r.x + 9.0 * s,
            baseline_center(md_r.y, md_r.h, FONT_META * s),
            md_w - 16.0 * s,
            pal.fg,
            &model_lbl,
        );
        self.hits.push(md_r, HitTarget::ToggleModelPopover);

        let pm_lbl = self.perm_mode.label();
        let pm_w = text.measure(FontFace::UiRegular, FONT_META * s, pm_lbl) + 18.0 * s;
        let pm_r = Rect::new(md_r.right() + 6.0 * s, bar_y, pm_w, pill_h);
        let pm_bg = if self.is_hovered(&HitTarget::CyclePermMode) {
            pal.hov
        } else {
            pal.sec
        };
        dl.rect_bordered(pm_r.x, pm_r.y, pm_r.w, pm_r.h, R_SM * s, pm_bg, bdr, pal.bdr);
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            pm_r.x + 9.0 * s,
            baseline_center(pm_r.y, pm_r.h, FONT_META * s),
            pm_w - 14.0 * s,
            pal.mut_fg,
            pm_lbl,
        );
        self.hits.push(pm_r, HitTarget::CyclePermMode);

        let mut next_x = pm_r.right() + 8.0 * s;
        if self.active_thread().pending_handoff.is_some() {
            let hl = "Handoff armed";
            let hw = text.measure(FontFace::UiSemiBold, FONT_MICRO * s, hl) + 16.0 * s;
            dl.rect_bordered(
                next_x,
                bar_y,
                hw,
                pill_h,
                R_SM * s,
                pal.warn.alpha(0.095),
                bdr,
                pal.warn,
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_MICRO * s,
                next_x + 8.0 * s,
                baseline_center(bar_y, pill_h, FONT_MICRO * s),
                hw - 10.0 * s,
                pal.warn,
                hl,
            );
            next_x += hw + 6.0 * s;
        }

        let q_len = self.active_thread().queued_prompts.len();
        if q_len > 0 {
            let steer_lbl = format!("Steer ({q_len})");
            let sw_btn = text.measure(FontFace::UiSemiBold, FONT_MICRO * s, &steer_lbl) + 18.0 * s;
            let st_r = Rect::new(next_x, bar_y, sw_btn, pill_h);
            dl.rect_bordered(
                st_r.x,
                st_r.y,
                st_r.w,
                st_r.h,
                R_SM * s,
                pal.info.alpha(0.11),
                bdr,
                pal.info,
            );
            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_MICRO * s,
                st_r.x + 9.0 * s,
                baseline_center(st_r.y, st_r.h, FONT_MICRO * s),
                sw_btn - 12.0 * s,
                pal.fg,
                &steer_lbl,
            );
            self.hits.push(st_r, HitTarget::SteerNow);
            let mut qx = st_r.right() + 4.0 * s;
            if q_len > 1 {
                let pop_r = Rect::new(qx, bar_y, 34.0 * s, pill_h);
                dl.rect_bordered(
                    pop_r.x, pop_r.y, pop_r.w, pop_r.h, R_SM * s, pal.sec, bdr, pal.bdr,
                );
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    FONT_MICRO * s,
                    pop_r.x + 7.0 * s,
                    baseline_center(pop_r.y, pop_r.h, FONT_MICRO * s),
                    24.0 * s,
                    pal.mut_fg,
                    "Pop",
                );
                self.hits.push(pop_r, HitTarget::DropNextQueued);
                qx = pop_r.right() + 4.0 * s;
            }
            let cn_r = Rect::new(qx, bar_y, pill_h, pill_h);
            dl.rect_bordered(cn_r.x, cn_r.y, cn_r.w, cn_r.h, R_SM * s, pal.sec, bdr, pal.bdr);
            let (cn_cx, cn_cy) = cn_r.center();
            draw_close_icon(text, dl, cn_cx, cn_cy, 11.0, s, pal.mut_fg);
            self.hits.push(cn_r, HitTarget::CancelQueue);
        }

        // Send button with crisp SDF arrow icon
        let send_lbl = if has_question {
            "Answer"
        } else if self.active_thread().active_turn_id.is_some() {
            "Queue"
        } else {
            "Send"
        };
        let sw = 72.0 * s;
        let sr = Rect::new(box_r.right() - sw - 10.0 * s, bar_y, sw, pill_h);
        dl.fill_rect(sr, R_SM * s, pal.acc);
        draw_send_icon(text, dl, sr.x + 15.0 * s, sr.center().1, 11.0, s, pal.acc_fg);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            sr.x + 25.0 * s,
            baseline_center(sr.y, sr.h, FONT_META * s),
            sw - 28.0 * s,
            pal.acc_fg,
            send_lbl,
        );
        self.hits.push(sr, HitTarget::SendPrompt);
    }
}
