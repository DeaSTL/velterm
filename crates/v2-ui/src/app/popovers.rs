//! Floating popovers: Account Manager, searchable Model Selector, Slash, @file, and Hosts.

use super::*;

impl App {
    fn popover_viewport(ui: &Ui<'_, HitTarget>) -> Rect {
        let mut vp = ui.viewport;
        vp.cut_top(ui.px(HEADER_H));
        vp.cut_bottom(ui.px(BAR_H));
        vp
    }

    pub(super) fn draw_account_popover(&mut self, ui: &mut Ui<'_, HitTarget>, anchor: Rect) {
        let pal = ui.pal;
        let r_sm = ui.px(R_SM);
        let micro_px = ui.px(FONT_MICRO);
        let pw = ui.px(452.0);
        let row_h = ui.px(66.0);
        let hdr_h = ui.px(34.0);
        let ph = hdr_h + (self.accounts.len().max(1) as f32) * row_h + ui.px(10.0);
        let pop = anchor_popover(
            anchor,
            pw,
            ph,
            Self::popover_viewport(ui),
            0.0,
            ui.px(8.0),
            true,
        );

        draw_modal_card(ui.dl, pop.x, pop.y, pop.w, pop.h, ui.scale, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);
        ui.panel(hdr, Color::TRANSPARENT, Sides::BOTTOM, pal.bdr);

        ui.text_line(
            FontFace::UiSemiBold,
            FONT_META,
            hdr.x + ui.px(12.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_META)),
            (hdr.w - ui.px(148.0)).max(0.0),
            pal.fg,
            "Accounts & Live Auth",
        );

        let rf_r = Rect::new(
            hdr.right() - ui.px(126.0),
            hdr.y + ui.px(5.0),
            ui.px(58.0),
            ui.px(24.0),
        );
        let add_r = Rect::new(
            hdr.right() - ui.px(62.0),
            hdr.y + ui.px(5.0),
            ui.px(52.0),
            ui.px(24.0),
        );
        let rf_fill = if ui.is_hovered(&HitTarget::RefreshAccounts) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(rf_r, ui.px(R_SM), rf_fill, pal.bdr);
        ui.text_line(
            FontFace::UiRegular,
            FONT_MICRO,
            rf_r.x + ui.px(9.0),
            baseline_center(rf_r.y, rf_r.h, ui.px(FONT_MICRO)),
            ui.px(44.0),
            pal.mut_fg,
            "Refresh",
        );
        ui.hit(rf_r, HitTarget::RefreshAccounts);

        let add_fill = if ui.is_hovered(&HitTarget::OpenAddAccountCmd) {
            pal.hov
        } else {
            pal.bg
        };
        let plus_x = add_r.x + ui.px(12.0);
        ui.card(add_r, r_sm, add_fill, pal.acc);
        draw_plus_icon(ui.text, ui.dl, plus_x, add_r.center().1, 10.0, ui.scale, pal.fg);
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_MICRO,
            add_r.x + ui.px(21.0),
            baseline_center(add_r.y, add_r.h, ui.px(FONT_MICRO)),
            ui.px(28.0),
            pal.fg,
            "Add",
        );
        ui.hit(add_r, HitTarget::OpenAddAccountCmd);

        let active_id = self.active_thread().account_id.clone();
        let active_cont = self
            .account_by_id(&active_id)
            .map(|a| a.continuation_key.clone())
            .unwrap_or_default();

        ui.clipped(body, |ui| {
            let mut ry = body.y + ui.px(4.0);
            for ac in &self.accounts {
                let rr = Rect::new(
                    body.x + ui.px(4.0),
                    ry,
                    (body.w - ui.px(8.0)).max(0.0),
                    row_h - ui.px(4.0),
                );
                let pick_w = (rr.w - ui.px(88.0)).max(0.0);
                let pick_r = Rect::new(rr.x, rr.y, pick_w, rr.h);
                let tgt = HitTarget::PickAccount(ac.account_id.clone());
                let is_active = ac.account_id == active_id;
                if is_active {
                    ui.dl.fill_rect(rr, r_sm, pal.sel);
                } else if ui.is_hovered(&tgt) {
                    ui.dl.fill_rect(rr, r_sm, pal.hov);
                }
                let dot_x = rr.x + ui.px(10.0);
                let dot_y = rr.y + ui.px(11.0);
                let dot_sz = ui.px(6.0);
                ui.dl
                    .rect(dot_x, dot_y, dot_sz, dot_sz, dot_sz * 0.5, Color(ac.accent_rgba));
                ui.text_elided(
                    FontFace::UiSemiBold,
                    FONT_BODY,
                    rr.x + ui.px(22.0),
                    rr.y + ui.px(18.0),
                    (pick_w - ui.px(110.0)).max(0.0),
                    pal.fg,
                    &ac.display_name,
                );

                // Real auth state + swap strategy tag
                let (auth_lbl, auth_col) = match ac.auth_state {
                    AuthState::Ready => {
                        let lbl = if is_active {
                            "Active"
                        } else if ac.continuation_key == active_cont {
                            "In-place"
                        } else {
                            "Ready"
                        };
                        (lbl, pal.ok)
                    }
                    AuthState::LoginRequired => ("Sign in", pal.warn),
                    AuthState::Expired => ("Expired", pal.err),
                    AuthState::Unavailable => ("Missing", pal.err),
                    AuthState::Checking => ("Checking", pal.mut_fg),
                };
                let aw = ui.text.measure(FontFace::UiSemiBold, micro_px, auth_lbl);
                ui.text_line(
                    FontFace::UiSemiBold,
                    FONT_MICRO,
                    pick_r.right() - aw - ui.px(8.0),
                    rr.y + ui.px(18.0),
                    aw + ui.px(4.0),
                    auth_col,
                    auth_lbl,
                );

                // Line 2: Real verified identity detail (email / org / path)
                let detail = ac.identity_detail.as_deref().unwrap_or("Probing auth...");
                let dir_hint = ac
                    .config_dir_display
                    .as_deref()
                    .unwrap_or(&ac.isolation_label);
                let sub = format!("{detail} · {dir_hint} · {}", ac.host_id);
                ui.text_elided(
                    FontFace::Mono,
                    FONT_MICRO,
                    rr.x + ui.px(22.0),
                    rr.y + ui.px(34.0),
                    (pick_w - ui.px(28.0)).max(0.0),
                    pal.mut_fg,
                    &sub,
                );

                // Line 3: Real live quota ring + bar (only when CLI reports real quota)
                let bar_x = rr.x + ui.px(22.0);
                let bar_y = rr.y + ui.px(48.0);
                if let Some(q) = ac.quotas.first() {
                    let q_txt = ac
                        .quotas
                        .iter()
                        .take(2)
                        .map(|w| format!("{} {}%", w.label, w.used_pct.round() as u32))
                        .collect::<Vec<_>>()
                        .join(" · ");
                    let used_frac = (q.used_pct / 100.0).clamp(0.0, 1.0);
                    let ring_col = if q.used_pct >= 85.0 {
                        pal.err
                    } else if q.used_pct >= 70.0 {
                        pal.warn
                    } else {
                        pal.ok
                    };
                    let ring_r = ui.px(6.5);
                    ui.ring(
                        bar_x + ring_r,
                        bar_y - ui.px(2.5),
                        ring_r,
                        ui.px(2.2),
                        0.0,
                        used_frac,
                        ring_col,
                        pal.bdr,
                    );

                    let bar_x0 = bar_x + ring_r * 2.0 + ui.px(6.0);
                    let bar_y0 = bar_y - ui.px(4.0);
                    let bar_w = ui.px(78.0);
                    let bar_h = ui.px(3.5);
                    let bar_r = ui.px(1.5);
                    let fw = (bar_w * used_frac).max(ui.px(2.0));
                    ui.dl.rect(bar_x0, bar_y0, bar_w, bar_h, bar_r, pal.bg);
                    ui.dl.rect(bar_x0, bar_y0, fw, bar_h, bar_r, ring_col);
                    let q_x = bar_x0 + bar_w + ui.px(8.0);
                    ui.text_elided(
                        FontFace::Mono,
                        FONT_MICRO,
                        q_x,
                        bar_y,
                        (pick_r.right() - q_x - ui.px(8.0)).max(0.0),
                        pal.mut_fg,
                        &q_txt,
                    );
                } else {
                    let msg = format!("{} · live CLI quota N/A", ac.isolation_label);
                    ui.text_elided(
                        FontFace::Mono,
                        FONT_MICRO,
                        bar_x,
                        bar_y,
                        (pick_w - ui.px(28.0)).max(0.0),
                        pal.ph,
                        &msg,
                    );
                }

                ui.hit(pick_r, tgt);

                // Inline Login / Logout button
                let is_signed_in = ac.auth_state == AuthState::Ready;
                let auth_btn = Rect::new(
                    rr.right() - ui.px(84.0),
                    rr.y + ui.px(18.0),
                    ui.px(54.0),
                    ui.px(24.0),
                );
                let auth_tgt = if is_signed_in {
                    HitTarget::LogoutAccount(ac.host_id.clone(), ac.account_id.clone())
                } else {
                    HitTarget::LoginAccount(ac.host_id.clone(), ac.account_id.clone())
                };
                let auth_fill = if ui.is_hovered(&auth_tgt) {
                    pal.hov
                } else {
                    pal.bg
                };
                let auth_bdr = if is_signed_in { pal.bdr } else { pal.acc };
                ui.card(auth_btn, ui.px(R_SM), auth_fill, auth_bdr);
                ui.text_line(
                    FontFace::UiRegular,
                    FONT_MICRO,
                    auth_btn.x + ui.px(8.0),
                    baseline_center(auth_btn.y, auth_btn.h, ui.px(FONT_MICRO)),
                    ui.px(42.0),
                    pal.fg,
                    if is_signed_in { "Logout" } else { "Login" },
                );
                ui.hit(auth_btn, auth_tgt);

                // Inline Remove account button
                let rm_btn = Rect::new(
                    rr.right() - ui.px(26.0),
                    rr.y + ui.px(18.0),
                    ui.px(22.0),
                    ui.px(24.0),
                );
                let rm_tgt = HitTarget::RemoveAccount(ac.host_id.clone(), ac.account_id.clone());
                let rm_fill = if ui.is_hovered(&rm_tgt) {
                    pal.hov
                } else {
                    pal.bg
                };
                ui.card(rm_btn, ui.px(R_SM), rm_fill, pal.bdr);
                let (rm_cx, rm_cy) = rm_btn.center();
                draw_close_icon(ui.text, ui.dl, rm_cx, rm_cy, 10.0, ui.scale, pal.mut_fg);
                ui.hit(rm_btn, rm_tgt);

                ry += row_h;
            }
        });
    }

    pub(super) fn apply_model_choice(&mut self, model_opt: Option<String>, rt: &SdkRuntime) {
        self.model_popover_open = false;
        self.model_search.clear();
        self.mode = UiMode::Compose;
        let aid = self.active_thread().account_id.clone();
        self.active_thread_mut().model = model_opt.clone();
        if let Some(a) = self.accounts.iter_mut().find(|a| a.account_id == aid) {
            a.default_model = model_opt.clone();
        }
        rt.send(RuntimeCmd::SetAccountDefaultModel {
            account_id: aid,
            model: model_opt.clone(),
        });
        let lbl = model_opt.as_deref().unwrap_or("Auto (CLI default)");
        self.set_toast(format!("Model -> {lbl}"), false);
    }

    pub(super) fn filtered_model_entries(&self) -> Vec<(Option<String>, String)> {
        let acct = self.account_by_id(&self.active_thread().account_id);
        let tokens: Vec<String> = self
            .model_search
            .as_str()
            .split_whitespace()
            .map(|t| t.to_ascii_lowercase())
            .collect();

        let mut out = Vec::new();
        if tokens.is_empty()
            || tokens
                .iter()
                .all(|t| "auto cli default".contains(t.as_str()))
        {
            out.push((None, "Auto (CLI default)".to_owned()));
        }
        if let Some(a) = acct {
            for m in &a.models {
                if tokens.is_empty() {
                    out.push((Some(m.id.clone()), m.label.clone()));
                } else {
                    let hay = format!(
                        "{} {}",
                        m.label.to_ascii_lowercase(),
                        m.id.to_ascii_lowercase()
                    );
                    if tokens.iter().all(|t| hay.contains(t.as_str())) {
                        out.push((Some(m.id.clone()), m.label.clone()));
                    }
                }
            }
        }
        out
    }

    pub(super) fn ensure_model_row_visible(&mut self) {
        let s = self.scale;
        let row_h = 38.0 * s;
        let max_list_h = (300.0 * s).min(self.height * 0.5);
        let row_top = (self.model_sel_idx as f32) * row_h;
        let row_bot = row_top + row_h;
        if row_top < self.model_scroll_y {
            self.model_scroll_y = row_top;
        } else if row_bot > self.model_scroll_y + max_list_h {
            self.model_scroll_y = (row_bot - max_list_h).max(0.0);
        }
    }

    pub(super) fn draw_model_popover(&mut self, ui: &mut Ui<'_, HitTarget>, anchor: Rect) {
        let pal = ui.pal;
        let bdr = ui.bdr();
        let r_sm = ui.px(R_SM);
        let acct = self.account_by_id(&self.active_thread().account_id).cloned();
        let active_model = self
            .active_thread()
            .model
            .clone()
            .or_else(|| acct.as_ref().and_then(|a| a.default_model.clone()));
        let entries = self.filtered_model_entries();
        if !entries.is_empty() && self.model_sel_idx >= entries.len() {
            self.model_sel_idx = entries.len() - 1;
        }

        let pw = ui.px(396.0);
        let hdr_h = ui.px(30.0);
        let search_h = ui.px(34.0);
        let row_h = ui.px(38.0);
        let max_list_h = ui.px(300.0).min(ui.viewport.h * 0.5);
        let content_h = (entries.len().max(1) as f32) * row_h + ui.px(8.0);
        let ph = hdr_h + search_h + content_h.min(max_list_h);
        let pop = anchor_popover(
            anchor,
            pw,
            ph,
            Self::popover_viewport(ui),
            0.0,
            ui.px(8.0),
            true,
        );

        draw_modal_card(ui.dl, pop.x, pop.y, pop.w, pop.h, ui.scale, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);
        let search_band = body.cut_top(search_h);
        let list_rect = body;

        let max_scroll = (content_h - list_rect.h).max(0.0);
        self.model_scroll_y = self.model_scroll_y.clamp(0.0, max_scroll);

        let total_models = acct.as_ref().map(|a| a.models.len()).unwrap_or(0);
        let shown = entries
            .len()
            .saturating_sub(if self.model_search.is_empty() { 1 } else { 0 });
        let title = match acct.as_ref() {
            Some(a) => format!("Models · {} ({shown}/{total_models})", a.display_name),
            None => "Models".to_owned(),
        };
        ui.text_elided(
            FontFace::UiSemiBold,
            FONT_META,
            hdr.x + ui.px(12.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_META)),
            (hdr.w - ui.px(24.0)).max(0.0),
            pal.fg,
            &title,
        );

        // Live search input bar inside popover (caret, selection, horizontal scroll)
        let search_r = Rect::new(
            search_band.x + ui.px(10.0),
            search_band.y + ui.px(3.0),
            (search_band.w - ui.px(20.0)).max(0.0),
            (search_band.h - ui.px(8.0)).max(0.0),
        );
        draw_modal_input(
            ui.dl,
            ui.text,
            ui.pal,
            search_r,
            ui.scale,
            "",
            &self.model_search,
            "Search models or type custom id...",
            true,
            1.0,
        );
        ui.panel(search_band, Color::TRANSPARENT, Sides::BOTTOM, pal.bdr);

        let clip = Rect::new(
            list_rect.x + ui.px(2.0),
            list_rect.y + bdr,
            (list_rect.w - ui.px(4.0)).max(0.0),
            (list_rect.h - bdr).max(0.0),
        );
        ui.clipped(clip, |ui| {
            let mut ry = list_rect.y + ui.px(4.0) - self.model_scroll_y;
            if entries.is_empty() {
                let custom = self.model_search.as_str().trim();
                let rr = Rect::new(
                    list_rect.x + ui.px(6.0),
                    ry,
                    (list_rect.w - ui.px(16.0)).max(0.0),
                    row_h - ui.px(3.0),
                );
                ui.dl.fill_rect(rr, r_sm, pal.sel);
                ui.text_elided(
                    FontFace::UiSemiBold,
                    FONT_BODY,
                    rr.x + ui.px(10.0),
                    rr.y + ui.px(15.0),
                    (rr.w - ui.px(20.0)).max(0.0),
                    pal.fg,
                    &format!("Use custom model ID: {custom}"),
                );
                ui.text_line(
                    FontFace::Mono,
                    FONT_MICRO,
                    rr.x + ui.px(10.0),
                    rr.y + ui.px(29.0),
                    (rr.w - ui.px(20.0)).max(0.0),
                    pal.mut_fg,
                    "Press Enter to apply",
                );
                ui.hit(rr, HitTarget::PickModel(Some(custom.to_owned())));
            } else {
                for (idx, (id_opt, label)) in entries.iter().enumerate() {
                    let rr = Rect::new(
                        list_rect.x + ui.px(6.0),
                        ry,
                        (list_rect.w - ui.px(16.0)).max(0.0),
                        row_h - ui.px(3.0),
                    );
                    let tgt = HitTarget::PickModel(id_opt.clone());
                    let is_active = active_model == *id_opt;
                    let is_kbd_sel = idx == self.model_sel_idx;
                    if rr.bottom() >= clip.y && rr.y <= clip.bottom() {
                        if is_kbd_sel {
                            ui.dl.fill_rect(rr, r_sm, pal.sel);
                        } else if ui.is_hovered(&tgt) {
                            ui.dl.fill_rect(rr, r_sm, pal.hov);
                        }
                        if is_active {
                            let dot_x = rr.right() - ui.px(14.0);
                            let dot_y = rr.center().1 - ui.px(3.0);
                            let dot_sz = ui.px(6.0);
                            ui.dl.rect(dot_x, dot_y, dot_sz, dot_sz, dot_sz * 0.5, pal.ok);
                        }
                        ui.text_elided(
                            FontFace::UiSemiBold,
                            FONT_BODY,
                            rr.x + ui.px(10.0),
                            rr.y + ui.px(15.0),
                            (rr.w - ui.px(30.0)).max(0.0),
                            pal.fg,
                            label,
                        );
                        let sub = id_opt
                            .as_deref()
                            .unwrap_or("Uses harness account's configured default model");
                        ui.text_elided(
                            FontFace::Mono,
                            FONT_MICRO,
                            rr.x + ui.px(10.0),
                            rr.y + ui.px(29.0),
                            (rr.w - ui.px(30.0)).max(0.0),
                            if is_active { pal.ok } else { pal.mut_fg },
                            sub,
                        );
                        ui.hit(rr, tgt);
                    }
                    ry += row_h;
                }
            }

            let sb_r = ui.px(2.0);
            if let Some(sb) = ScrollbarGeom::compute(
                list_rect.right() - ui.px(7.0),
                list_rect.y + ui.px(4.0),
                ui.px(3.5),
                (list_rect.h - ui.px(8.0)).max(0.0),
                content_h,
                self.model_scroll_y,
                ui.px(20.0),
            ) {
                ui.dl.fill_rect(sb.thumb, sb_r, pal.bdr);
            }
        });
    }

    pub(super) fn draw_slash_popover(&mut self, ui: &mut Ui<'_, HitTarget>, anchor: Rect) {
        let items = self.slash_matches();
        if items.is_empty() {
            return;
        }
        if self.slash_sel_idx >= items.len() {
            self.slash_sel_idx = items.len() - 1;
        }

        let pal = ui.pal;
        let r_sm = ui.px(R_SM);
        let micro_px = ui.px(FONT_MICRO);
        let pw = anchor.w.min(ui.px(480.0));
        let hdr_h = ui.px(26.0);
        let row_h = ui.px(30.0);
        let ph = hdr_h + (items.len() as f32) * row_h + ui.px(8.0);
        let pop = anchor_popover(
            anchor,
            pw,
            ph,
            Self::popover_viewport(ui),
            0.0,
            ui.px(8.0),
            true,
        );

        draw_modal_card(ui.dl, pop.x, pop.y, pop.w, pop.h, ui.scale, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);
        ui.panel(hdr, Color::TRANSPARENT, Sides::BOTTOM, pal.bdr);

        ui.text_line(
            FontFace::UiSemiBold,
            FONT_MICRO,
            hdr.x + ui.px(12.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_MICRO)),
            (hdr.w - ui.px(130.0)).max(0.0),
            pal.mut_fg,
            "Slash commands & skills",
        );
        ui.text_line(
            FontFace::Mono,
            FONT_MICRO,
            hdr.right() - ui.px(116.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_MICRO)),
            ui.px(106.0),
            pal.ph,
            "Tab / Enter",
        );

        ui.clipped(body, |ui| {
            let mut ry = body.y + ui.px(4.0);
            for (idx, item) in items.iter().enumerate() {
                let rr = Rect::new(
                    body.x + ui.px(5.0),
                    ry,
                    (body.w - ui.px(10.0)).max(0.0),
                    row_h - ui.px(2.0),
                );
                let tgt = HitTarget::PickSlash(idx);
                if idx == self.slash_sel_idx {
                    ui.dl.fill_rect(rr, r_sm, pal.sel);
                } else if ui.is_hovered(&tgt) {
                    ui.dl.fill_rect(rr, r_sm, pal.hov);
                }

                let badge = item.kind.badge();
                let badge_col = match item.kind {
                    SlashKind::Workspace => pal.acc,
                    SlashKind::Skill => pal.info,
                    SlashKind::Agent => pal.ok,
                };
                let bw = ui.text.measure(FontFace::MonoBold, micro_px, badge) + ui.px(10.0);
                let br = Rect::new(rr.x + ui.px(8.0), rr.y + ui.px(5.0), bw, ui.px(18.0));
                ui.card(br, ui.px(3.0), pal.bg, badge_col);
                ui.text_line(
                    FontFace::MonoBold,
                    FONT_MICRO,
                    br.x + ui.px(5.0),
                    baseline_center(br.y, br.h, ui.px(FONT_MICRO)),
                    bw - ui.px(6.0),
                    badge_col,
                    badge,
                );

                let name_x = br.right() + ui.px(8.0);
                let name_w = ui.text_line(
                    FontFace::MonoBold,
                    FONT_META,
                    name_x,
                    baseline_center(rr.y, rr.h, ui.px(FONT_META)),
                    ui.px(140.0),
                    pal.fg,
                    &item.name,
                );
                let desc_x = name_x + name_w + ui.px(10.0);
                let desc_w = (rr.right() - desc_x - ui.px(8.0)).max(0.0);
                ui.text_elided(
                    FontFace::UiRegular,
                    FONT_MICRO,
                    desc_x,
                    baseline_center(rr.y, rr.h, ui.px(FONT_MICRO)),
                    desc_w,
                    pal.mut_fg,
                    &item.description,
                );
                ui.hit(rr, tgt);
                ry += row_h;
            }
        });
    }

    pub(super) fn draw_file_popover(&mut self, ui: &mut Ui<'_, HitTarget>, anchor: Rect) {
        let items = self.file_matches();
        if items.is_empty() {
            return;
        }
        if self.file_sel_idx >= items.len() {
            self.file_sel_idx = items.len() - 1;
        }

        let pal = ui.pal;
        let r_sm = ui.px(R_SM);
        let pw = anchor.w.min(ui.px(480.0));
        let hdr_h = ui.px(26.0);
        let row_h = ui.px(28.0);
        let ph = hdr_h + (items.len() as f32) * row_h + ui.px(8.0);
        let pop = anchor_popover(
            anchor,
            pw,
            ph,
            Self::popover_viewport(ui),
            0.0,
            ui.px(8.0),
            true,
        );

        draw_modal_card(ui.dl, pop.x, pop.y, pop.w, pop.h, ui.scale, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);
        ui.panel(hdr, Color::TRANSPARENT, Sides::BOTTOM, pal.bdr);

        ui.text_line(
            FontFace::UiSemiBold,
            FONT_MICRO,
            hdr.x + ui.px(12.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_MICRO)),
            (hdr.w - ui.px(130.0)).max(0.0),
            pal.mut_fg,
            "Mention workspace file (@)",
        );
        ui.text_line(
            FontFace::Mono,
            FONT_MICRO,
            hdr.right() - ui.px(116.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_MICRO)),
            ui.px(106.0),
            pal.ph,
            "Tab / Enter",
        );

        ui.clipped(body, |ui| {
            let mut ry = body.y + ui.px(4.0);
            for (idx, rel_path) in items.iter().enumerate() {
                let rr = Rect::new(
                    body.x + ui.px(5.0),
                    ry,
                    (body.w - ui.px(10.0)).max(0.0),
                    row_h - ui.px(2.0),
                );
                let tgt = HitTarget::PickFile(idx);
                if idx == self.file_sel_idx {
                    ui.dl.fill_rect(rr, r_sm, pal.sel);
                } else if ui.is_hovered(&tgt) {
                    ui.dl.fill_rect(rr, r_sm, pal.hov);
                }
                let (dir, base) = match rel_path.rsplit_once('/') {
                    Some((d, b)) => (Some(d), b),
                    None => (None, rel_path.as_str()),
                };
                let bw = ui.text_line(
                    FontFace::MonoBold,
                    FONT_META,
                    rr.x + ui.px(10.0),
                    baseline_center(rr.y, rr.h, ui.px(FONT_META)),
                    (rr.w * 0.55).max(ui.px(110.0)),
                    pal.fg,
                    base,
                );
                if let Some(d) = dir {
                    let dx = rr.x + ui.px(18.0) + bw;
                    let dw = (rr.right() - dx - ui.px(8.0)).max(0.0);
                    ui.text_elided(
                        FontFace::Mono,
                        FONT_MICRO,
                        dx,
                        baseline_center(rr.y, rr.h, ui.px(FONT_MICRO)),
                        dw,
                        pal.ph,
                        d,
                    );
                }
                ui.hit(rr, tgt);
                ry += row_h;
            }
        });
    }

    pub(super) fn draw_hosts_popover(&mut self, ui: &mut Ui<'_, HitTarget>, anchor: Rect) {
        let pal = ui.pal;
        let bdr = ui.bdr();
        let pw = ui.px(468.0);
        let hdr_h = ui.px(34.0);
        let id_h = ui.px(34.0);
        let row_h = ui.px(52.0);
        let ph = hdr_h + id_h + (self.hosts.len().max(1) as f32) * row_h + ui.px(10.0);
        let pop = anchor_popover(
            anchor,
            pw,
            ph,
            Self::popover_viewport(ui),
            0.0,
            ui.px(6.0),
            false,
        );

        draw_modal_card(ui.dl, pop.x, pop.y, pop.w, pop.h, ui.scale, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);

        ui.text_line(
            FontFace::UiSemiBold,
            FONT_META,
            hdr.x + ui.px(12.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_META)),
            (hdr.w - ui.px(180.0)).max(0.0),
            pal.fg,
            "1:N P2P Network & Hosts",
        );

        let vault_r = Rect::new(
            hdr.right() - ui.px(148.0),
            hdr.y + ui.px(5.0),
            ui.px(72.0),
            ui.px(24.0),
        );
        let pair_r = Rect::new(
            hdr.right() - ui.px(70.0),
            hdr.y + ui.px(5.0),
            ui.px(60.0),
            ui.px(24.0),
        );
        let vault_fill = if ui.is_hovered(&HitTarget::SyncVaultNow) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(vault_r, ui.px(R_SM), vault_fill, pal.bdr);
        ui.text_line(
            FontFace::UiRegular,
            FONT_MICRO,
            vault_r.x + ui.px(8.0),
            baseline_center(vault_r.y, vault_r.h, ui.px(FONT_MICRO)),
            ui.px(60.0),
            pal.mut_fg,
            "Vault Sync",
        );
        ui.hit(vault_r, HitTarget::SyncVaultNow);

        let pair_fill = if ui.is_hovered(&HitTarget::OpenPairCmd) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(pair_r, ui.px(R_SM), pair_fill, pal.acc);
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_MICRO,
            pair_r.x + ui.px(10.0),
            baseline_center(pair_r.y, pair_r.h, ui.px(FONT_MICRO)),
            ui.px(44.0),
            pal.fg,
            "+ Pair",
        );
        ui.hit(pair_r, HitTarget::OpenPairCmd);

        // Local P-256 identity & LAN beacon strip
        let id_strip = body.cut_top(id_h);
        ui.panel(
            id_strip.inset_xy(bdr, 0.0),
            pal.bg,
            Sides::TOP | Sides::BOTTOM,
            pal.bdr,
        );
        let short_nid: String = if self.local_node_id.len() > 22 {
            format!("{}…", &self.local_node_id[..22])
        } else {
            self.local_node_id.clone()
        };
        let short_room: String = self.local_cluster_room.chars().take(10).collect();
        let id_lbl = format!("This Mac: {short_nid} · room {short_room} · LAN beacon on");
        ui.text_elided(
            FontFace::Mono,
            FONT_MICRO,
            id_strip.x + ui.px(12.0),
            baseline_center(id_strip.y, id_strip.h, ui.px(FONT_MICRO)),
            (id_strip.w - ui.px(86.0)).max(0.0),
            pal.mut_fg,
            &id_lbl,
        );
        let cp_r = Rect::new(
            id_strip.right() - ui.px(68.0),
            id_strip.y + ui.px(6.0),
            ui.px(58.0),
            ui.px(22.0),
        );
        let cp_fill = if ui.is_hovered(&HitTarget::CopyLocalNodeId) {
            pal.hov
        } else {
            pal.sec
        };
        ui.card(cp_r, ui.px(R_SM), cp_fill, pal.bdr);
        ui.text_line(
            FontFace::UiRegular,
            FONT_MICRO,
            cp_r.x + ui.px(10.0),
            baseline_center(cp_r.y, cp_r.h, ui.px(FONT_MICRO)),
            ui.px(44.0),
            pal.fg,
            "Copy ID",
        );
        ui.hit(cp_r, HitTarget::CopyLocalNodeId);

        // Host rows
        ui.clipped(body, |ui| {
            let mut ry = body.y + ui.px(4.0);
            for h in &self.hosts {
                let rr = Rect::new(
                    body.x + ui.px(6.0),
                    ry,
                    (body.w - ui.px(12.0)).max(0.0),
                    row_h - ui.px(4.0),
                );
                let dot_col = if h.online {
                    pal.ok
                } else if h.reconnecting {
                    pal.warn
                } else {
                    pal.err
                };
                let dot_x = rr.x + ui.px(8.0);
                let dot_y = rr.y + ui.px(11.0);
                let dot_sz = ui.px(6.0);
                ui.dl.rect(dot_x, dot_y, dot_sz, dot_sz, dot_sz * 0.5, dot_col);
                ui.text_elided(
                    FontFace::UiSemiBold,
                    FONT_BODY,
                    rr.x + ui.px(20.0),
                    rr.y + ui.px(18.0),
                    ui.px(160.0),
                    pal.fg,
                    &h.label,
                );
                let tier = if h.online {
                    format!("{} · {:.1}ms", h.route_label, h.rtt_ms)
                } else {
                    h.route_label.clone()
                };
                ui.text_elided(
                    FontFace::Mono,
                    FONT_MICRO,
                    rr.x + ui.px(184.0),
                    rr.y + ui.px(18.0),
                    (rr.w - ui.px(270.0)).max(0.0),
                    dot_col,
                    &tier,
                );

                let ep_txt = h.endpoint.as_deref().unwrap_or("no active route");
                let rc_suffix = if h.reconnects > 0 {
                    format!(" · {} reconnects", h.reconnects)
                } else {
                    String::new()
                };
                let sub = format!("{ep_txt}{rc_suffix}");
                ui.text_elided(
                    FontFace::Mono,
                    FONT_MICRO,
                    rr.x + ui.px(20.0),
                    rr.y + ui.px(36.0),
                    (rr.w - ui.px(106.0)).max(0.0),
                    pal.mut_fg,
                    &sub,
                );

                if h.host_id != "local" {
                    let rec_r = Rect::new(
                        rr.right() - ui.px(74.0),
                        rr.y + ui.px(12.0),
                        ui.px(68.0),
                        ui.px(24.0),
                    );
                    let rtgt = HitTarget::ReconnectHost(h.host_id.clone());
                    let rec_fill = if ui.is_hovered(&rtgt) {
                        pal.hov
                    } else {
                        pal.bg
                    };
                    ui.card(rec_r, ui.px(R_SM), rec_fill, pal.bdr);
                    ui.text_line(
                        FontFace::UiRegular,
                        FONT_MICRO,
                        rec_r.x + ui.px(8.0),
                        baseline_center(rec_r.y, rec_r.h, ui.px(FONT_MICRO)),
                        ui.px(56.0),
                        pal.fg,
                        "Reconnect",
                    );
                    ui.hit(rec_r, rtgt);
                }
                ry += row_h;
            }
        });
    }
}
