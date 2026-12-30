//! Multiline SDK prompt composer, inline Tab ghost completion, and queue/steer bar.

use super::*;

impl App {
    pub(super) fn draw_composer(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        let pal = ui.pal;
        let s = ui.scale;
        ui.panel(area, pal.sec, Sides::TOP, pal.bdr);

        let col_w = (area.w - ui.px(32.0))
            .min(ui.px(MAX_TIMELINE_W))
            .max(ui.px(180.0));
        let box_r = area.center_box(col_w, area.h - ui.px(20.0));
        let focused = self.mode == UiMode::Compose && self.window_focused;
        ui.card(
            box_r,
            ui.px(R_MD),
            pal.bg,
            if focused { pal.acc } else { pal.bdr },
        );
        ui.hit_cursor(box_r, HitTarget::FocusComposer, CursorShape::Text);

        let ghost_suffix = self.active_ghost_suffix();
        let thread = self.active_thread();
        let sug_count = thread.next_suggestions.len();
        let has_question = thread.pending_question().is_some();
        let next_queued_preview = thread
            .queued_prompts
            .first()
            .map(|q| format!("Next queued: {}", q.prompt));
        let text_clip = Rect::new(
            box_r.x + ui.px(10.0),
            box_r.y + ui.px(6.0),
            box_r.w - ui.px(20.0),
            (box_r.h - ui.px(34.0)).max(ui.px(18.0)),
        );
        ui.clipped(text_clip, |ui| {
            if self.composer.is_empty() {
                let ghost_text: &str = if has_question {
                    "Answer agent's question and press Enter..."
                } else if let Some(ref qprev) = next_queued_preview {
                    qprev.as_str()
                } else {
                    ghost_suffix.as_deref().unwrap_or(
                        "Message agent via native SDK... (/ for commands, Shift+Enter newline)",
                    )
                };
                let show_tab_hint =
                    !has_question && next_queued_preview.is_none() && ghost_suffix.is_some();
                let hint_lbl = if show_tab_hint && sug_count > 1 {
                    format!("Tab  {}/{}", (self.suggestion_idx % sug_count) + 1, sug_count)
                } else {
                    "Tab".to_owned()
                };
                let tab_w = if show_tab_hint {
                    ui.text.measure(FontFace::Mono, ui.px(FONT_MICRO), &hint_lbl) + ui.px(14.0)
                } else {
                    0.0
                };
                ui.text_elided(
                    FontFace::UiRegular,
                    FONT_BODY,
                    box_r.x + ui.px(14.0),
                    box_r.y + ui.px(22.0),
                    (box_r.w - ui.px(28.0) - tab_w).max(ui.px(40.0)),
                    if has_question {
                        pal.warn.alpha(0.90)
                    } else {
                        pal.ph
                    },
                    ghost_text,
                );
                if show_tab_hint {
                    let tr = Rect::new(
                        box_r.right() - tab_w - ui.px(10.0),
                        box_r.y + ui.px(10.0),
                        tab_w,
                        ui.px(18.0),
                    );
                    ui.card(tr, ui.px(3.0), pal.sec, pal.bdr);
                    ui.text_line(
                        FontFace::Mono,
                        FONT_MICRO,
                        tr.x + ui.px(6.0),
                        baseline_center(tr.y, tr.h, ui.px(FONT_MICRO)),
                        tab_w - ui.px(8.0),
                        pal.mut_fg,
                        &hint_lbl,
                    );
                }
                if focused {
                    ui.dl.rect(
                        box_r.x + ui.px(12.0),
                        box_r.y + ui.px(10.0),
                        ui.px(1.8),
                        ui.px(15.0),
                        0.0,
                        pal.acc,
                    );
                }
            } else {
                let lh = ui.px(17.0);
                let start_row = self.composer.row.saturating_sub(2);
                for (vi, row_idx) in (start_row..self.composer.lines.len()).take(3).enumerate() {
                    let line = &self.composer.lines[row_idx];
                    let base_y = box_r.y + ui.px(21.0) + (vi as f32) * lh;
                    let drawn_w = ui.text_line(
                        FontFace::UiRegular,
                        FONT_BODY,
                        box_r.x + ui.px(12.0),
                        base_y,
                        box_r.w - ui.px(24.0),
                        pal.fg,
                        line,
                    );
                    if row_idx == 0
                        && let Some(ref suf) = ghost_suffix
                    {
                        let gx = box_r.x + ui.px(12.0) + drawn_w;
                        let rem = (box_r.right() - ui.px(54.0) - gx).max(0.0);
                        if rem > ui.px(12.0) {
                            ui.text_elided(
                                FontFace::UiRegular,
                                FONT_BODY,
                                gx,
                                base_y,
                                rem,
                                pal.ph,
                                suf,
                            );
                            let tr = Rect::new(
                                box_r.right() - ui.px(42.0),
                                box_r.y + ui.px(10.0),
                                ui.px(32.0),
                                ui.px(18.0),
                            );
                            ui.card(tr, ui.px(3.0), pal.sec, pal.bdr);
                            ui.text_line(
                                FontFace::Mono,
                                FONT_MICRO,
                                tr.x + ui.px(6.0),
                                baseline_center(tr.y, tr.h, ui.px(FONT_MICRO)),
                                ui.px(24.0),
                                pal.mut_fg,
                                "Tab",
                            );
                        }
                    }
                    if focused && row_idx == self.composer.row {
                        let prefix = &line[..self.composer.col.min(line.len())];
                        let cx_pos = box_r.x
                            + ui.px(12.0)
                            + ui.text
                                .measure(FontFace::UiRegular, ui.px(FONT_BODY), prefix);
                        ui.dl.rect(
                            cx_pos,
                            base_y - ui.px(12.0),
                            ui.px(1.8),
                            ui.px(15.0),
                            0.0,
                            pal.acc,
                        );
                    }
                }
            }
        });

        // Bottom control strip inside composer
        let bar_y = box_r.bottom() - ui.px(30.0);
        let pill_h = ui.px(24.0);
        let acct = self.account_by_id(&thread.account_id);
        let acct_lbl = acct
            .map(|a| {
                if a.auth_state == AuthState::LoginRequired {
                    format!("{} · Sign in", a.display_name)
                } else if let Some(q) = a.quotas.first() {
                    format!("{} · {} {}%", a.display_name, q.label, q.used_pct.round() as u32)
                } else {
                    a.display_name.clone()
                }
            })
            .unwrap_or_else(|| thread.account_id.clone());
        let acct_col = acct.map_or(pal.acc, |a| Color(a.accent_rgba));
        let quota_pct = acct.and_then(max_quota_used_pct);
        let low_quota = acct.is_some_and(is_account_low_quota);
        let failover_candidate = if low_quota {
            acct.and_then(|a| select_failover_account(a, &self.accounts))
                .map(|cand| (cand.account_id.clone(), cand.display_name.clone()))
        } else {
            None
        };

        let icon_lead = if quota_pct.is_some() { ui.px(24.0) } else { ui.px(19.0) };
        let ap_w = ui.text.measure(FontFace::UiRegular, ui.px(FONT_META), &acct_lbl)
            + icon_lead
            + ui.px(10.0);
        let ap_r = Rect::new(box_r.x + ui.px(10.0), bar_y, ap_w, pill_h);
        let ap_bg = if ui.is_hovered(&HitTarget::ToggleAcctPopover) {
            pal.hov
        } else {
            pal.sec
        };
        let ap_bdr = if low_quota { pal.warn } else { pal.bdr };
        ui.card(ap_r, ui.px(R_SM), ap_bg, ap_bdr);
        if let Some(pct) = quota_pct {
            let ring_col = if pct >= 85.0 {
                pal.err
            } else if pct >= 70.0 {
                pal.warn
            } else {
                pal.ok
            };
            ui.ring(
                ap_r.x + ui.px(12.0),
                ap_r.center().1,
                ui.px(6.0),
                ui.px(2.0),
                0.0,
                (pct / 100.0).clamp(0.03, 1.0),
                ring_col,
                pal.bdr,
            );
        } else {
            ui.dl.rect(
                ap_r.x + ui.px(8.0),
                ap_r.y + ui.px(9.0),
                ui.px(6.0),
                ui.px(6.0),
                ui.px(3.0),
                acct_col,
            );
        }
        ui.text_line(
            FontFace::UiRegular,
            FONT_META,
            ap_r.x + icon_lead,
            baseline_center(ap_r.y, ap_r.h, ui.px(FONT_META)),
            ap_w - icon_lead - ui.px(4.0),
            if low_quota { pal.warn } else { pal.fg },
            &acct_lbl,
        );
        ui.hit(ap_r, HitTarget::ToggleAcctPopover);

        // Live Model selector pill right beside Account pill
        let active_model_id = thread
            .model
            .as_deref()
            .or_else(|| acct.and_then(|a| a.default_model.as_deref()));
        let model_lbl = match active_model_id {
            Some(mid) => acct
                .and_then(|a| a.models.iter().find(|m| m.id == mid))
                .map(|m| m.label.as_str())
                .unwrap_or(mid),
            None => "Model · Auto",
        };
        let md_w = (ui
            .text
            .measure(FontFace::UiRegular, ui.px(FONT_META), model_lbl)
            + ui.px(20.0))
        .min(ui.px(185.0));
        let md_r = Rect::new(ap_r.right() + ui.px(6.0), bar_y, md_w, pill_h);
        let md_bg = if self.model_popover_open {
            pal.sel
        } else if ui.is_hovered(&HitTarget::ToggleModelPopover) {
            pal.hov
        } else {
            pal.sec
        };
        ui.card(
            md_r,
            ui.px(R_SM),
            md_bg,
            if self.model_popover_open {
                pal.acc
            } else {
                pal.bdr
            },
        );
        ui.text_elided(
            FontFace::UiRegular,
            FONT_META,
            md_r.x + ui.px(9.0),
            baseline_center(md_r.y, md_r.h, ui.px(FONT_META)),
            md_w - ui.px(16.0),
            pal.fg,
            model_lbl,
        );
        ui.hit(md_r, HitTarget::ToggleModelPopover);

        let pm_lbl = self.perm_mode.label();
        let pm_w = ui.text.measure(FontFace::UiRegular, ui.px(FONT_META), pm_lbl) + ui.px(18.0);
        let pm_r = Rect::new(md_r.right() + ui.px(6.0), bar_y, pm_w, pill_h);
        let pm_bg = if ui.is_hovered(&HitTarget::CyclePermMode) {
            pal.hov
        } else {
            pal.sec
        };
        ui.card(pm_r, ui.px(R_SM), pm_bg, pal.bdr);
        ui.text_line(
            FontFace::UiRegular,
            FONT_META,
            pm_r.x + ui.px(9.0),
            baseline_center(pm_r.y, pm_r.h, ui.px(FONT_META)),
            pm_w - ui.px(14.0),
            pal.mut_fg,
            pm_lbl,
        );
        ui.hit(pm_r, HitTarget::CyclePermMode);

        let mut next_x = pm_r.right() + ui.px(8.0);
        if let Some((cand_id, cand_name)) = failover_candidate {
            let fl = format!("Failover -> {cand_name}");
            let fw = (ui.text.measure(FontFace::UiSemiBold, ui.px(FONT_MICRO), &fl) + ui.px(16.0))
                .min(ui.px(170.0));
            let fr = Rect::new(next_x, bar_y, fw, pill_h);
            let tgt = HitTarget::FailoverAccount(cand_id);
            let fbg = if ui.is_hovered(&tgt) {
                pal.warn.alpha(0.22)
            } else {
                pal.warn.alpha(0.11)
            };
            ui.card(fr, ui.px(R_SM), fbg, pal.warn);
            ui.text_elided(
                FontFace::UiSemiBold,
                FONT_MICRO,
                fr.x + ui.px(8.0),
                baseline_center(fr.y, fr.h, ui.px(FONT_MICRO)),
                fw - ui.px(12.0),
                pal.warn,
                &fl,
            );
            ui.hit(fr, tgt);
            next_x += fw + ui.px(6.0);
        }
        if thread.pending_handoff.is_some() {
            let hl = "Handoff armed";
            let hw = ui.text.measure(FontFace::UiSemiBold, ui.px(FONT_MICRO), hl) + ui.px(16.0);
            let hr = Rect::new(next_x, bar_y, hw, pill_h);
            ui.card(hr, ui.px(R_SM), pal.warn.alpha(0.095), pal.warn);
            ui.text_line(
                FontFace::UiSemiBold,
                FONT_MICRO,
                hr.x + ui.px(8.0),
                baseline_center(hr.y, hr.h, ui.px(FONT_MICRO)),
                hw - ui.px(10.0),
                pal.warn,
                hl,
            );
            next_x += hw + ui.px(6.0);
        }

        let q_len = thread.queued_prompts.len();
        if q_len > 0 {
            let steer_lbl = format!("Steer ({q_len})");
            let sw_btn =
                ui.text.measure(FontFace::UiSemiBold, ui.px(FONT_MICRO), &steer_lbl) + ui.px(18.0);
            let st_r = Rect::new(next_x, bar_y, sw_btn, pill_h);
            ui.card(st_r, ui.px(R_SM), pal.info.alpha(0.11), pal.info);
            ui.text_line(
                FontFace::UiSemiBold,
                FONT_MICRO,
                st_r.x + ui.px(9.0),
                baseline_center(st_r.y, st_r.h, ui.px(FONT_MICRO)),
                sw_btn - ui.px(12.0),
                pal.fg,
                &steer_lbl,
            );
            ui.hit(st_r, HitTarget::SteerNow);
            let mut qx = st_r.right() + ui.px(4.0);
            if q_len > 1 {
                let pop_r = Rect::new(qx, bar_y, ui.px(34.0), pill_h);
                ui.card(pop_r, ui.px(R_SM), pal.sec, pal.bdr);
                ui.text_line(
                    FontFace::UiRegular,
                    FONT_MICRO,
                    pop_r.x + ui.px(7.0),
                    baseline_center(pop_r.y, pop_r.h, ui.px(FONT_MICRO)),
                    ui.px(24.0),
                    pal.mut_fg,
                    "Pop",
                );
                ui.hit(pop_r, HitTarget::DropNextQueued);
                qx = pop_r.right() + ui.px(4.0);
            }
            let cn_r = Rect::new(qx, bar_y, pill_h, pill_h);
            ui.card(cn_r, ui.px(R_SM), pal.sec, pal.bdr);
            let (cn_cx, cn_cy) = cn_r.center();
            draw_close_icon(ui.text, ui.dl, cn_cx, cn_cy, 11.0, s, pal.mut_fg);
            ui.hit(cn_r, HitTarget::CancelQueue);
        }

        // Send button with crisp SDF arrow icon
        let send_lbl = if has_question {
            "Answer"
        } else if thread.active_turn_id.is_some() {
            "Queue"
        } else {
            "Send"
        };
        let sw = ui.px(72.0);
        let sr = Rect::new(box_r.right() - sw - ui.px(10.0), bar_y, sw, pill_h);
        ui.dl.fill_rect(sr, ui.px(R_SM), pal.acc);
        draw_send_icon(
            ui.text,
            ui.dl,
            sr.x + ui.px(15.0),
            sr.center().1,
            11.0,
            s,
            pal.acc_fg,
        );
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_META,
            sr.x + ui.px(25.0),
            baseline_center(sr.y, sr.h, ui.px(FONT_META)),
            sw - ui.px(28.0),
            pal.acc_fg,
            send_lbl,
        );
        ui.hit(sr, HitTarget::SendPrompt);
    }
}
