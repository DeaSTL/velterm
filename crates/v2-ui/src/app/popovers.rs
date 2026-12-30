//! Floating popovers: Account Manager, searchable Model Selector, Slash, @file, and Hosts.

use super::*;

impl App {
    fn popover_viewport(&self, s: f32) -> Rect {
        let mut vp = Rect::from_size(self.width, self.height);
        vp.cut_top(HEADER_H * s);
        vp.cut_bottom(BAR_H * s);
        vp
    }

    pub(super) fn draw_account_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        s: f32,
        bdr: f32,
    ) {
        let pw = 452.0 * s;
        let row_h = 66.0 * s;
        let hdr_h = 34.0 * s;
        let ph = hdr_h + (self.accounts.len().max(1) as f32) * row_h + 10.0 * s;
        let anchor = Rect::new(x, bottom_y, 0.0, 0.0);
        let pop = anchor_popover(anchor, pw, ph, self.popover_viewport(s), 0.0, 8.0 * s, true);

        draw_modal_card(dl, pop.x, pop.y, pop.w, pop.h, s, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);
        dl.rect_sides(hdr, R_NONE, Color::TRANSPARENT, bdr, pal.bdr, Sides::BOTTOM);

        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            hdr.x + 12.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_META * s),
            (hdr.w - 148.0 * s).max(0.0),
            pal.fg,
            "Accounts & Live Auth",
        );

        let rf_r = Rect::new(hdr.right() - 126.0 * s, hdr.y + 5.0 * s, 58.0 * s, 24.0 * s);
        let add_r = Rect::new(hdr.right() - 62.0 * s, hdr.y + 5.0 * s, 52.0 * s, 24.0 * s);
        let rf_fill = if self.is_hovered(&HitTarget::RefreshAccounts) { pal.hov } else { pal.bg };
        dl.rect_sides(rf_r, R_SM * s, rf_fill, bdr, pal.bdr, Sides::ALL);
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            rf_r.x + 9.0 * s,
            baseline_center(rf_r.y, rf_r.h, FONT_MICRO * s),
            44.0 * s,
            pal.mut_fg,
            "Refresh",
        );
        self.hits.push(rf_r, HitTarget::RefreshAccounts);

        let add_fill = if self.is_hovered(&HitTarget::OpenAddAccountCmd) { pal.hov } else { pal.bg };
        dl.rect_sides(add_r, R_SM * s, add_fill, bdr, pal.acc, Sides::ALL);
        draw_plus_icon(text, dl, add_r.x + 12.0 * s, add_r.center().1, 10.0, s, pal.fg);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            add_r.x + 21.0 * s,
            baseline_center(add_r.y, add_r.h, FONT_MICRO * s),
            28.0 * s,
            pal.fg,
            "Add",
        );
        self.hits.push(add_r, HitTarget::OpenAddAccountCmd);

        let active_id = self.active_thread().account_id.clone();
        let active_cont = self
            .account_by_id(&active_id)
            .map(|a| a.continuation_key.clone())
            .unwrap_or_default();

        dl.with_clip(body, |dl| {
            let mut ry = body.y + 4.0 * s;
            for ac in &self.accounts {
                let rr = Rect::new(body.x + 4.0 * s, ry, (body.w - 8.0 * s).max(0.0), row_h - 4.0 * s);
                let pick_w = (rr.w - 88.0 * s).max(0.0);
                let pick_r = Rect::new(rr.x, rr.y, pick_w, rr.h);
                let tgt = HitTarget::PickAccount(ac.account_id.clone());
                let is_active = ac.account_id == active_id;
                if is_active {
                    dl.fill_rect(rr, R_SM * s, pal.sel);
                } else if self.is_hovered(&tgt) {
                    dl.fill_rect(rr, R_SM * s, pal.hov);
                }
                dl.rect(rr.x + 10.0 * s, rr.y + 11.0 * s, 6.0 * s, 6.0 * s, 3.0 * s, Color(ac.accent_rgba));
                text.draw_elided(
                    dl,
                    FontFace::UiSemiBold,
                    FONT_BODY * s,
                    rr.x + 22.0 * s,
                    rr.y + 18.0 * s,
                    (pick_w - 110.0 * s).max(0.0),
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
                let aw = text.measure(FontFace::UiSemiBold, FONT_MICRO * s, auth_lbl);
                text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    FONT_MICRO * s,
                    pick_r.right() - aw - 8.0 * s,
                    rr.y + 18.0 * s,
                    aw + 4.0 * s,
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
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    rr.x + 22.0 * s,
                    rr.y + 34.0 * s,
                    (pick_w - 28.0 * s).max(0.0),
                    pal.mut_fg,
                    &sub,
                );

                // Line 3: Real live quota ring + bar (only when CLI reports real quota)
                let bar_x = rr.x + 22.0 * s;
                let bar_y = rr.y + 48.0 * s;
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
                    let ring_r = 6.5 * s;
                    dl.ring(bar_x + ring_r, bar_y - 2.5 * s, ring_r, 2.2 * s, 0.0, used_frac, ring_col, pal.bdr);

                    let bar_x0 = bar_x + ring_r * 2.0 + 6.0 * s;
                    let bar_w = 78.0 * s;
                    let bar_h = 3.5 * s;
                    dl.rect(bar_x0, bar_y - 4.0 * s, bar_w, bar_h, 1.5 * s, pal.bg);
                    let fw = (bar_w * used_frac).max(2.0 * s);
                    dl.rect(bar_x0, bar_y - 4.0 * s, fw, bar_h, 1.5 * s, ring_col);
                    let q_x = bar_x0 + bar_w + 8.0 * s;
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        q_x,
                        bar_y,
                        (pick_r.right() - q_x - 8.0 * s).max(0.0),
                        pal.mut_fg,
                        &q_txt,
                    );
                } else {
                    let msg = format!("{} · live CLI quota N/A", ac.isolation_label);
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        bar_x,
                        bar_y,
                        (pick_w - 28.0 * s).max(0.0),
                        pal.ph,
                        &msg,
                    );
                }

                self.hits.push_clipped(pick_r, body, tgt);

                // Inline Login / Logout button
                let is_signed_in = ac.auth_state == AuthState::Ready;
                let auth_btn = Rect::new(rr.right() - 84.0 * s, rr.y + 18.0 * s, 54.0 * s, 24.0 * s);
                let auth_tgt = if is_signed_in {
                    HitTarget::LogoutAccount(ac.host_id.clone(), ac.account_id.clone())
                } else {
                    HitTarget::LoginAccount(ac.host_id.clone(), ac.account_id.clone())
                };
                let auth_fill = if self.is_hovered(&auth_tgt) { pal.hov } else { pal.bg };
                let auth_bdr = if is_signed_in { pal.bdr } else { pal.acc };
                dl.rect_sides(auth_btn, R_SM * s, auth_fill, bdr, auth_bdr, Sides::ALL);
                text.draw_line(
                    dl,
                    FontFace::UiRegular,
                    FONT_MICRO * s,
                    auth_btn.x + 8.0 * s,
                    baseline_center(auth_btn.y, auth_btn.h, FONT_MICRO * s),
                    42.0 * s,
                    pal.fg,
                    if is_signed_in { "Logout" } else { "Login" },
                );
                self.hits.push_clipped(auth_btn, body, auth_tgt);

                // Inline Remove account button
                let rm_btn = Rect::new(rr.right() - 26.0 * s, rr.y + 18.0 * s, 22.0 * s, 24.0 * s);
                let rm_tgt = HitTarget::RemoveAccount(ac.host_id.clone(), ac.account_id.clone());
                let rm_fill = if self.is_hovered(&rm_tgt) { pal.hov } else { pal.bg };
                dl.rect_sides(rm_btn, R_SM * s, rm_fill, bdr, pal.bdr, Sides::ALL);
                let (rm_cx, rm_cy) = rm_btn.center();
                draw_close_icon(text, dl, rm_cx, rm_cy, 10.0, s, pal.mut_fg);
                self.hits.push_clipped(rm_btn, body, rm_tgt);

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

    pub(super) fn draw_model_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        s: f32,
        bdr: f32,
    ) {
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

        let pw = 396.0 * s;
        let hdr_h = 30.0 * s;
        let search_h = 34.0 * s;
        let row_h = 38.0 * s;
        let max_list_h = (300.0 * s).min(self.height * 0.5);
        let content_h = (entries.len().max(1) as f32) * row_h + 8.0 * s;
        let ph = hdr_h + search_h + content_h.min(max_list_h);
        let anchor = Rect::new(x, bottom_y, 0.0, 0.0);
        let pop = anchor_popover(anchor, pw, ph, self.popover_viewport(s), 0.0, 8.0 * s, true);

        draw_modal_card(dl, pop.x, pop.y, pop.w, pop.h, s, pal, 1.0);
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
        text.draw_elided(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            hdr.x + 12.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_META * s),
            (hdr.w - 24.0 * s).max(0.0),
            pal.fg,
            &title,
        );

        // Live search input bar inside popover
        let sb_r = Rect::new(
            search_band.x + 10.0 * s,
            search_band.y + 3.0 * s,
            (search_band.w - 20.0 * s).max(0.0),
            (search_band.h - 8.0 * s).max(0.0),
        );
        dl.rect_sides(sb_r, R_SM * s, pal.bg, bdr, pal.acc, Sides::ALL);
        if self.model_search.is_empty() {
            text.draw_elided(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                sb_r.x + 9.0 * s,
                baseline_center(sb_r.y, sb_r.h, FONT_META * s),
                (sb_r.w - 18.0 * s).max(0.0),
                pal.ph,
                "Search models (e.g. opus, neon, flash, openrouter)...",
            );
            dl.rect(sb_r.x + 9.0 * s, sb_r.y + 5.0 * s, 1.6 * s, (sb_r.h - 10.0 * s).max(0.0), R_NONE, pal.acc);
        } else {
            let adv = text.draw_elided(
                dl,
                FontFace::Mono,
                FONT_META * s,
                sb_r.x + 9.0 * s,
                baseline_center(sb_r.y, sb_r.h, FONT_META * s),
                (sb_r.w - 22.0 * s).max(0.0),
                pal.fg,
                &self.model_search,
            );
            dl.rect(sb_r.x + 9.0 * s + adv + 1.0 * s, sb_r.y + 5.0 * s, 1.6 * s, (sb_r.h - 10.0 * s).max(0.0), R_NONE, pal.acc);
        }

        dl.rect_sides(search_band, R_NONE, Color::TRANSPARENT, bdr, pal.bdr, Sides::BOTTOM);

        let clip = Rect::new(
            list_rect.x + 2.0 * s,
            list_rect.y + bdr,
            (list_rect.w - 4.0 * s).max(0.0),
            (list_rect.h - bdr).max(0.0),
        );
        dl.with_clip(clip, |dl| {
            let mut ry = list_rect.y + 4.0 * s - self.model_scroll_y;
            if entries.is_empty() {
                let custom = self.model_search.trim();
                let rr = Rect::new(list_rect.x + 6.0 * s, ry, (list_rect.w - 16.0 * s).max(0.0), row_h - 3.0 * s);
                dl.fill_rect(rr, R_SM * s, pal.sel);
                text.draw_elided(
                    dl,
                    FontFace::UiSemiBold,
                    FONT_BODY * s,
                    rr.x + 10.0 * s,
                    rr.y + 15.0 * s,
                    (rr.w - 20.0 * s).max(0.0),
                    pal.fg,
                    &format!("Use custom model ID: {custom}"),
                );
                text.draw_line(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    rr.x + 10.0 * s,
                    rr.y + 29.0 * s,
                    (rr.w - 20.0 * s).max(0.0),
                    pal.mut_fg,
                    "Press Enter to apply",
                );
                self.hits
                    .push_clipped(rr, clip, HitTarget::PickModel(Some(custom.to_owned())));
            } else {
                for (idx, (id_opt, label)) in entries.iter().enumerate() {
                    let rr = Rect::new(list_rect.x + 6.0 * s, ry, (list_rect.w - 16.0 * s).max(0.0), row_h - 3.0 * s);
                    let tgt = HitTarget::PickModel(id_opt.clone());
                    let is_active = active_model == *id_opt;
                    let is_kbd_sel = idx == self.model_sel_idx;
                    if rr.bottom() >= clip.y && rr.y <= clip.bottom() {
                        if is_kbd_sel {
                            dl.fill_rect(rr, R_SM * s, pal.sel);
                        } else if self.is_hovered(&tgt) {
                            dl.fill_rect(rr, R_SM * s, pal.hov);
                        }
                        if is_active {
                            dl.rect(rr.right() - 14.0 * s, rr.center().1 - 3.0 * s, 6.0 * s, 6.0 * s, 3.0 * s, pal.ok);
                        }
                        text.draw_elided(
                            dl,
                            FontFace::UiSemiBold,
                            FONT_BODY * s,
                            rr.x + 10.0 * s,
                            rr.y + 15.0 * s,
                            (rr.w - 30.0 * s).max(0.0),
                            pal.fg,
                            label,
                        );
                        let sub = id_opt
                            .as_deref()
                            .unwrap_or("Uses harness account's configured default model");
                        text.draw_elided(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            rr.x + 10.0 * s,
                            rr.y + 29.0 * s,
                            (rr.w - 30.0 * s).max(0.0),
                            if is_active { pal.ok } else { pal.mut_fg },
                            sub,
                        );
                        self.hits.push_clipped(rr, clip, tgt);
                    }
                    ry += row_h;
                }
            }

            if let Some(sb) = ScrollbarGeom::compute(
                list_rect.right() - 7.0 * s,
                list_rect.y + 4.0 * s,
                3.5 * s,
                (list_rect.h - 8.0 * s).max(0.0),
                content_h,
                self.model_scroll_y,
                20.0 * s,
            ) {
                dl.fill_rect(sb.thumb, 2.0 * s, pal.bdr);
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_slash_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        max_w: f32,
        s: f32,
        bdr: f32,
    ) {
        let items = self.slash_matches();
        if items.is_empty() {
            return;
        }
        if self.slash_sel_idx >= items.len() {
            self.slash_sel_idx = items.len() - 1;
        }

        let pw = max_w.min(480.0 * s);
        let hdr_h = 26.0 * s;
        let row_h = 30.0 * s;
        let ph = hdr_h + (items.len() as f32) * row_h + 8.0 * s;
        let anchor = Rect::new(x, bottom_y, 0.0, 0.0);
        let pop = anchor_popover(anchor, pw, ph, self.popover_viewport(s), 0.0, 8.0 * s, true);

        draw_modal_card(dl, pop.x, pop.y, pop.w, pop.h, s, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);
        dl.rect_sides(hdr, R_NONE, Color::TRANSPARENT, bdr, pal.bdr, Sides::BOTTOM);

        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            hdr.x + 12.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_MICRO * s),
            (hdr.w - 130.0 * s).max(0.0),
            pal.mut_fg,
            "Slash commands & skills",
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            hdr.right() - 116.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_MICRO * s),
            106.0 * s,
            pal.ph,
            "Tab / Enter",
        );

        dl.with_clip(body, |dl| {
            let mut ry = body.y + 4.0 * s;
            for (idx, item) in items.iter().enumerate() {
                let rr = Rect::new(body.x + 5.0 * s, ry, (body.w - 10.0 * s).max(0.0), row_h - 2.0 * s);
                let tgt = HitTarget::PickSlash(idx);
                if idx == self.slash_sel_idx {
                    dl.fill_rect(rr, R_SM * s, pal.sel);
                } else if self.is_hovered(&tgt) {
                    dl.fill_rect(rr, R_SM * s, pal.hov);
                }

                let badge = item.kind.badge();
                let badge_col = match item.kind {
                    SlashKind::Workspace => pal.acc,
                    SlashKind::Skill => pal.info,
                    SlashKind::Agent => pal.ok,
                };
                let bw = text.measure(FontFace::MonoBold, FONT_MICRO * s, badge) + 10.0 * s;
                let br = Rect::new(rr.x + 8.0 * s, rr.y + 5.0 * s, bw, 18.0 * s);
                dl.rect_sides(br, 3.0 * s, pal.bg, bdr, badge_col, Sides::ALL);
                text.draw_line(
                    dl,
                    FontFace::MonoBold,
                    FONT_MICRO * s,
                    br.x + 5.0 * s,
                    baseline_center(br.y, br.h, FONT_MICRO * s),
                    bw - 6.0 * s,
                    badge_col,
                    badge,
                );

                let name_x = br.right() + 8.0 * s;
                let name_w = text.draw_line(
                    dl,
                    FontFace::MonoBold,
                    FONT_META * s,
                    name_x,
                    baseline_center(rr.y, rr.h, FONT_META * s),
                    140.0 * s,
                    pal.fg,
                    &item.name,
                );
                let desc_x = name_x + name_w + 10.0 * s;
                let desc_w = (rr.right() - desc_x - 8.0 * s).max(0.0);
                text.draw_elided(
                    dl,
                    FontFace::UiRegular,
                    FONT_MICRO * s,
                    desc_x,
                    baseline_center(rr.y, rr.h, FONT_MICRO * s),
                    desc_w,
                    pal.mut_fg,
                    &item.description,
                );
                self.hits.push_clipped(rr, body, tgt);
                ry += row_h;
            }
        });
    }

    #[allow(clippy::too_many_arguments)]
    pub(super) fn draw_file_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        bottom_y: f32,
        max_w: f32,
        s: f32,
        bdr: f32,
    ) {
        let items = self.file_matches();
        if items.is_empty() {
            return;
        }
        if self.file_sel_idx >= items.len() {
            self.file_sel_idx = items.len() - 1;
        }

        let pw = max_w.min(480.0 * s);
        let hdr_h = 26.0 * s;
        let row_h = 28.0 * s;
        let ph = hdr_h + (items.len() as f32) * row_h + 8.0 * s;
        let anchor = Rect::new(x, bottom_y, 0.0, 0.0);
        let pop = anchor_popover(anchor, pw, ph, self.popover_viewport(s), 0.0, 8.0 * s, true);

        draw_modal_card(dl, pop.x, pop.y, pop.w, pop.h, s, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);
        dl.rect_sides(hdr, R_NONE, Color::TRANSPARENT, bdr, pal.bdr, Sides::BOTTOM);

        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            hdr.x + 12.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_MICRO * s),
            (hdr.w - 130.0 * s).max(0.0),
            pal.mut_fg,
            "Mention workspace file (@)",
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            hdr.right() - 116.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_MICRO * s),
            106.0 * s,
            pal.ph,
            "Tab / Enter",
        );

        dl.with_clip(body, |dl| {
            let mut ry = body.y + 4.0 * s;
            for (idx, rel_path) in items.iter().enumerate() {
                let rr = Rect::new(body.x + 5.0 * s, ry, (body.w - 10.0 * s).max(0.0), row_h - 2.0 * s);
                let tgt = HitTarget::PickFile(idx);
                if idx == self.file_sel_idx {
                    dl.fill_rect(rr, R_SM * s, pal.sel);
                } else if self.is_hovered(&tgt) {
                    dl.fill_rect(rr, R_SM * s, pal.hov);
                }
                let (dir, base) = match rel_path.rsplit_once('/') {
                    Some((d, b)) => (Some(d), b),
                    None => (None, rel_path.as_str()),
                };
                let bw = text.draw_line(
                    dl,
                    FontFace::MonoBold,
                    FONT_META * s,
                    rr.x + 10.0 * s,
                    baseline_center(rr.y, rr.h, FONT_META * s),
                    (rr.w * 0.55).max(110.0 * s),
                    pal.fg,
                    base,
                );
                if let Some(d) = dir {
                    let dx = rr.x + 18.0 * s + bw;
                    let dw = (rr.right() - dx - 8.0 * s).max(0.0);
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        dx,
                        baseline_center(rr.y, rr.h, FONT_MICRO * s),
                        dw,
                        pal.ph,
                        d,
                    );
                }
                self.hits.push_clipped(rr, body, tgt);
                ry += row_h;
            }
        });
    }

    pub(super) fn draw_hosts_popover(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        x: f32,
        y: f32,
        s: f32,
        bdr: f32,
    ) {
        let pw = 468.0 * s;
        let hdr_h = 34.0 * s;
        let id_h = 34.0 * s;
        let row_h = 52.0 * s;
        let ph = hdr_h + id_h + (self.hosts.len().max(1) as f32) * row_h + 10.0 * s;
        let anchor = Rect::new(x, y, 0.0, 0.0);
        let pop = anchor_popover(anchor, pw, ph, self.popover_viewport(s), 0.0, 6.0 * s, false);

        draw_modal_card(dl, pop.x, pop.y, pop.w, pop.h, s, pal, 1.0);
        let mut body = pop;
        let hdr = body.cut_top(hdr_h);

        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_META * s,
            hdr.x + 12.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_META * s),
            (hdr.w - 180.0 * s).max(0.0),
            pal.fg,
            "1:N P2P Network & Hosts",
        );

        let vault_r = Rect::new(hdr.right() - 148.0 * s, hdr.y + 5.0 * s, 72.0 * s, 24.0 * s);
        let pair_r = Rect::new(hdr.right() - 70.0 * s, hdr.y + 5.0 * s, 60.0 * s, 24.0 * s);
        let vault_fill = if self.is_hovered(&HitTarget::SyncVaultNow) { pal.hov } else { pal.bg };
        dl.rect_sides(vault_r, R_SM * s, vault_fill, bdr, pal.bdr, Sides::ALL);
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            vault_r.x + 8.0 * s,
            baseline_center(vault_r.y, vault_r.h, FONT_MICRO * s),
            60.0 * s,
            pal.mut_fg,
            "Vault Sync",
        );
        self.hits.push(vault_r, HitTarget::SyncVaultNow);

        let pair_fill = if self.is_hovered(&HitTarget::OpenPairCmd) { pal.hov } else { pal.bg };
        dl.rect_sides(pair_r, R_SM * s, pair_fill, bdr, pal.acc, Sides::ALL);
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_MICRO * s,
            pair_r.x + 10.0 * s,
            baseline_center(pair_r.y, pair_r.h, FONT_MICRO * s),
            44.0 * s,
            pal.fg,
            "+ Pair",
        );
        self.hits.push(pair_r, HitTarget::OpenPairCmd);

        // Local P-256 identity & LAN beacon strip
        let id_strip = body.cut_top(id_h);
        dl.rect_sides(
            id_strip.inset_xy(bdr, 0.0),
            R_NONE,
            pal.bg,
            bdr,
            pal.bdr,
            Sides::TOP | Sides::BOTTOM,
        );
        let short_nid: String = if self.local_node_id.len() > 22 {
            format!("{}…", &self.local_node_id[..22])
        } else {
            self.local_node_id.clone()
        };
        let short_room: String = self.local_cluster_room.chars().take(10).collect();
        let id_lbl = format!("This Mac: {short_nid} · room {short_room} · LAN beacon on");
        text.draw_elided(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            id_strip.x + 12.0 * s,
            baseline_center(id_strip.y, id_strip.h, FONT_MICRO * s),
            (id_strip.w - 86.0 * s).max(0.0),
            pal.mut_fg,
            &id_lbl,
        );
        let cp_r = Rect::new(id_strip.right() - 68.0 * s, id_strip.y + 6.0 * s, 58.0 * s, 22.0 * s);
        let cp_fill = if self.is_hovered(&HitTarget::CopyLocalNodeId) { pal.hov } else { pal.sec };
        dl.rect_sides(cp_r, R_SM * s, cp_fill, bdr, pal.bdr, Sides::ALL);
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            cp_r.x + 10.0 * s,
            baseline_center(cp_r.y, cp_r.h, FONT_MICRO * s),
            44.0 * s,
            pal.fg,
            "Copy ID",
        );
        self.hits.push(cp_r, HitTarget::CopyLocalNodeId);

        // Host rows
        dl.with_clip(body, |dl| {
            let mut ry = body.y + 4.0 * s;
            for h in &self.hosts {
                let rr = Rect::new(body.x + 6.0 * s, ry, (body.w - 12.0 * s).max(0.0), row_h - 4.0 * s);
                let dot_col = if h.online {
                    pal.ok
                } else if h.reconnecting {
                    pal.warn
                } else {
                    pal.err
                };
                dl.rect(rr.x + 8.0 * s, rr.y + 11.0 * s, 6.0 * s, 6.0 * s, 3.0 * s, dot_col);
                text.draw_elided(
                    dl,
                    FontFace::UiSemiBold,
                    FONT_BODY * s,
                    rr.x + 20.0 * s,
                    rr.y + 18.0 * s,
                    160.0 * s,
                    pal.fg,
                    &h.label,
                );
                let tier = if h.online {
                    format!("{} · {:.1}ms", h.route_label, h.rtt_ms)
                } else {
                    h.route_label.clone()
                };
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    rr.x + 184.0 * s,
                    rr.y + 18.0 * s,
                    (rr.w - 270.0 * s).max(0.0),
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
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    FONT_MICRO * s,
                    rr.x + 20.0 * s,
                    rr.y + 36.0 * s,
                    (rr.w - 106.0 * s).max(0.0),
                    pal.mut_fg,
                    &sub,
                );

                if h.host_id != "local" {
                    let rec_r = Rect::new(rr.right() - 74.0 * s, rr.y + 12.0 * s, 68.0 * s, 24.0 * s);
                    let rtgt = HitTarget::ReconnectHost(h.host_id.clone());
                    let rec_fill = if self.is_hovered(&rtgt) { pal.hov } else { pal.bg };
                    dl.rect_sides(rec_r, R_SM * s, rec_fill, bdr, pal.bdr, Sides::ALL);
                    text.draw_line(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        rec_r.x + 8.0 * s,
                        baseline_center(rec_r.y, rec_r.h, FONT_MICRO * s),
                        56.0 * s,
                        pal.fg,
                        "Reconnect",
                    );
                    self.hits.push_clipped(rec_r, body, rtgt);
                }
                ry += row_h;
            }
        });
    }
}
