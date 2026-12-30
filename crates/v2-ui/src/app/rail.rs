//! Left multi-host thread rail, workspace header, auxiliary PTY drawer, and bottom dock.

use super::*;

impl App {
    pub(super) fn draw_rail(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let area = Rect::from(rect);
        dl.rect_sides(area, R_NONE, pal.sec, bdr, pal.bdr, Sides::RIGHT);

        // Top rail bar (38px)
        let mut rem = area;
        let hdr = rem.cut_top(HEADER_H * s);
        dl.rect(hdr.x, hdr.bottom() - bdr, hdr.w, bdr, R_NONE, pal.bdr);
        dl.rect(
            hdr.x + 12.0 * s,
            hdr.y + hdr.h * 0.5 - 3.5 * s,
            7.0 * s,
            7.0 * s,
            3.5 * s,
            pal.ok,
        );
        text.draw_line(
            dl,
            FontFace::UiSemiBold,
            FONT_BODY * s,
            hdr.x + 25.0 * s,
            baseline_center(hdr.y, hdr.h, FONT_BODY * s),
            hdr.w - 156.0 * s,
            pal.fg,
            "Velterm",
        );

        let btn_y = hdr.y + 7.0 * s;
        let btn_h = 24.0 * s;

        let wt_r = Rect::new(hdr.right() - 134.0 * s, btn_y, 38.0 * s, btn_h);
        let wt_bg = if self.is_hovered(&HitTarget::NewWorktree) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(
            wt_r.x,
            wt_r.y,
            wt_r.w,
            wt_r.h,
            R_SM * s,
            wt_bg,
            bdr,
            pal.bdr,
        );
        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            wt_r.x + 6.0 * s,
            baseline_center(wt_r.y, wt_r.h, FONT_MICRO * s),
            wt_r.w - 8.0 * s,
            pal.mut_fg,
            "+WT",
        );
        self.hits.push(wt_r, HitTarget::NewWorktree);

        let new_r = Rect::new(hdr.right() - 92.0 * s, btn_y, 54.0 * s, btn_h);
        let new_bg = if self.is_hovered(&HitTarget::NewThread) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(
            new_r.x,
            new_r.y,
            new_r.w,
            new_r.h,
            R_SM * s,
            new_bg,
            bdr,
            pal.bdr,
        );
        draw_plus_icon(
            text,
            dl,
            new_r.x + 12.0 * s,
            new_r.center().1,
            11.0,
            s,
            pal.fg,
        );
        text.draw_line(
            dl,
            FontFace::UiRegular,
            FONT_META * s,
            new_r.x + 21.0 * s,
            baseline_center(new_r.y, new_r.h, FONT_META * s),
            new_r.w - 24.0 * s,
            pal.fg,
            "New",
        );
        self.hits.push(new_r, HitTarget::NewThread);

        let col_r = Rect::new(hdr.right() - 32.0 * s, btn_y, 24.0 * s, btn_h);
        let col_bg = if self.is_hovered(&HitTarget::ToggleRail) {
            pal.hov
        } else {
            pal.bg
        };
        dl.rect_bordered(
            col_r.x,
            col_r.y,
            col_r.w,
            col_r.h,
            R_SM * s,
            col_bg,
            bdr,
            pal.bdr,
        );
        let (ccx, ccy) = col_r.center();
        draw_sidebar_icon(text, dl, ccx, ccy, 13.0, s, pal.mut_fg);
        self.hits.push(col_r, HitTarget::ToggleRail);

        // Multi-host 1:N P2P filter chips
        let chip_bar = rem.cut_top(36.0 * s + bdr);
        let chip_y = chip_bar.y + 7.0 * s;
        let mut cx = chip_bar.x + 10.0 * s;
        let mut chip_entries: Vec<(String, String, Option<Color>)> =
            vec![("all".to_owned(), "All".to_owned(), None)];
        for h in &self.hosts {
            let dot = if h.online {
                Color(h.accent_rgba)
            } else {
                pal.err
            };
            chip_entries.push((h.host_id.clone(), h.label.clone(), Some(dot)));
        }

        for (id, lbl, dot_opt) in chip_entries {
            let dot_pad = if dot_opt.is_some() { 11.0 * s } else { 0.0 };
            let cw = text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 16.0 * s + dot_pad;
            if cx + cw > chip_bar.right() - 8.0 * s {
                break;
            }
            let cr = Rect::new(cx, chip_y, cw, 22.0 * s);
            let tgt = HitTarget::HostFilter(id.clone());
            let active = self.host_filter == id;
            let bg = if active {
                pal.sel
            } else if self.is_hovered(&tgt) {
                pal.hov
            } else {
                pal.sec
            };
            dl.rect_bordered(
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                R_SM * s,
                bg,
                if active { bdr } else { 0.0 },
                pal.bdr,
            );
            if let Some(dc) = dot_opt {
                dl.rect(
                    cr.x + 7.0 * s,
                    cr.y + 8.5 * s,
                    5.0 * s,
                    5.0 * s,
                    2.5 * s,
                    dc,
                );
            }
            text.draw_line(
                dl,
                if active {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                },
                FONT_META * s,
                cr.x + 8.0 * s + dot_pad,
                baseline_center(cr.y, cr.h, FONT_META * s),
                cw - 12.0 * s - dot_pad,
                if active { pal.fg } else { pal.mut_fg },
                &lbl,
            );
            self.hits.push(cr, tgt);
            cx += cw + 5.0 * s;
        }
        dl.rect(
            chip_bar.x,
            chip_bar.bottom() - bdr,
            chip_bar.w,
            bdr,
            R_NONE,
            pal.bdr,
        );

        // Thread list + Needs Approval inbox
        let list_clip = Rect::new(rem.x, rem.y, (rem.w - bdr).max(0.0), rem.h);
        let mut y = chip_bar.bottom() - bdr + 8.0 * s;
        dl.with_clip(list_clip, |dl| {
            let waiting_threads: Vec<(String, String, String)> = self
                .threads
                .iter()
                .filter_map(|t| {
                    t.turns.iter().find_map(|tu| {
                        tu.approval
                            .as_ref()
                            .filter(|a| a.resolved.is_none())
                            .map(|a| (t.id.clone(), t.title.clone(), a.detail.clone()))
                    })
                })
                .collect();

            if !waiting_threads.is_empty() {
                let warn_col = pal.warn;
                let warn_tint = pal.warn.alpha(0.10);
                text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    FONT_META * s,
                    area.x + 12.0 * s,
                    y + 12.0 * s,
                    area.w - 24.0 * s,
                    warn_col,
                    "Needs approval",
                );
                y += 22.0 * s;
                for (tid, title, cmd) in waiting_threads {
                    let cr = Rect::new(area.x + 10.0 * s, y, area.w - 20.0 * s, 48.0 * s);
                    // Full 1px semantic border + subtle tint (zero side-stripe on rounded box!)
                    dl.rect_bordered(cr.x, cr.y, cr.w, cr.h, R_SM * s, warn_tint, bdr, warn_col);
                    text.draw_elided(
                        dl,
                        FontFace::Mono,
                        FONT_META * s,
                        cr.x + 9.0 * s,
                        cr.y + 18.0 * s,
                        cr.w - 18.0 * s,
                        pal.fg,
                        &cmd,
                    );
                    text.draw_elided(
                        dl,
                        FontFace::UiRegular,
                        FONT_MICRO * s,
                        cr.x + 9.0 * s,
                        cr.y + 36.0 * s,
                        cr.w - 18.0 * s,
                        pal.mut_fg,
                        &title,
                    );
                    self.hits.push(cr, HitTarget::Thread(tid));
                    y += 56.0 * s;
                }
            }

            text.draw_line(
                dl,
                FontFace::UiSemiBold,
                FONT_META * s,
                area.x + 12.0 * s,
                y + 12.0 * s,
                area.w - 24.0 * s,
                pal.mut_fg,
                "Threads",
            );
            y += 24.0 * s;

            for (i, th) in self.threads.iter().enumerate() {
                if self.host_filter != "all" && th.host_id != self.host_filter {
                    continue;
                }
                let row = Rect::new(list_clip.x, y, list_clip.w, 48.0 * s);
                let tgt = HitTarget::Thread(th.id.clone());
                let active = i == self.active_thread_idx;
                if active {
                    dl.rect_sides(row, R_NONE, pal.sel, ACCENT_BAR_W * s, pal.acc, Sides::LEFT);
                } else if self.is_hovered(&tgt) {
                    dl.fill_rect(row, R_NONE, pal.hov);
                }
                let dot_col = match th.status {
                    ThreadStatus::Working => pal.info,
                    ThreadStatus::Waiting => pal.warn,
                    ThreadStatus::Finished => pal.ok,
                    ThreadStatus::Errored => pal.err,
                    ThreadStatus::Idle => pal.mut_fg,
                };
                dl.rect(
                    row.x + 12.0 * s,
                    row.y + 13.0 * s,
                    6.0 * s,
                    6.0 * s,
                    3.0 * s,
                    dot_col,
                );
                text.draw_elided(
                    dl,
                    FontFace::UiSemiBold,
                    FONT_BODY * s,
                    row.x + 24.0 * s,
                    row.y + 20.0 * s,
                    row.w - 34.0 * s,
                    pal.fg,
                    &th.title,
                );
                let acct_name = self
                    .account_by_id(&th.account_id)
                    .map(|a| a.display_name.as_str())
                    .unwrap_or(&th.account_id);
                let acct_col = self
                    .account_by_id(&th.account_id)
                    .map(|a| Color(a.accent_rgba))
                    .unwrap_or(pal.acc);
                dl.rect(
                    row.x + 24.0 * s,
                    row.y + 31.0 * s,
                    5.0 * s,
                    5.0 * s,
                    2.5 * s,
                    acct_col,
                );
                let sub = format!("{acct_name} · {}", th.host_id);
                let diff_str = format!("+{} -{}", th.additions(), th.deletions());
                let dw = text.measure(FontFace::Mono, FONT_MICRO * s, &diff_str);
                text.draw_elided(
                    dl,
                    FontFace::UiRegular,
                    FONT_MICRO * s,
                    row.x + 34.0 * s,
                    row.y + 37.0 * s,
                    (row.w - 48.0 * s - dw).max(20.0 * s),
                    pal.mut_fg,
                    &sub,
                );
                if th.additions() > 0 || th.deletions() > 0 {
                    text.draw_line(
                        dl,
                        FontFace::Mono,
                        FONT_MICRO * s,
                        row.right() - dw - 10.0 * s,
                        row.y + 37.0 * s,
                        dw + 4.0 * s,
                        pal.ok,
                        &diff_str,
                    );
                }
                let del_tgt = HitTarget::DeleteThread(th.id.clone());
                let row_hov = self.is_hovered(&tgt) || self.is_hovered(&del_tgt);
                if row_hov && self.threads.len() > 1 {
                    let dr =
                        Rect::new(row.right() - 24.0 * s, row.y + 6.0 * s, 18.0 * s, 18.0 * s);
                    if self.is_hovered(&del_tgt) {
                        dl.fill_rect(dr, R_SM * s, pal.bg);
                    }
                    let (dcx, dcy) = dr.center();
                    draw_close_icon(text, dl, dcx, dcy, 9.0, s, pal.mut_fg);
                    self.hits.push(dr, del_tgt);
                }
                self.hits.push(row, tgt);
                y += 48.0 * s;
            }
        });
    }

    pub(super) fn draw_header(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let area = Rect::from(rect);
        dl.rect_sides(area, R_NONE, pal.sec, bdr, pal.bdr, Sides::BOTTOM);

        let mut lx = area.x + 14.0 * s;
        if !self.rail_open {
            let br = Rect::new(lx, area.y + 7.0 * s, 26.0 * s, 24.0 * s);
            let bg = if self.is_hovered(&HitTarget::ToggleRail) {
                pal.hov
            } else {
                pal.bg
            };
            dl.rect_bordered(br.x, br.y, br.w, br.h, R_SM * s, bg, bdr, pal.bdr);
            let (cx, cy) = br.center();
            draw_sidebar_icon(text, dl, cx, cy, 13.0, s, pal.fg);
            self.hits.push(br, HitTarget::ToggleRail);
            lx += 34.0 * s;
        }

        let th = self.active_thread().clone();
        let right_reserve = 285.0 * s;
        let tw = text.draw_elided(
            dl,
            FontFace::UiSemiBold,
            FONT_TITLE * s,
            lx,
            baseline_center(area.y, area.h, FONT_TITLE * s),
            (area.w - (lx - area.x) - right_reserve)
                .min(260.0 * s)
                .max(80.0 * s),
            pal.fg,
            &th.title,
        );
        let route_str = self
            .host_by_id(&th.host_id)
            .map(|h| format!("{} {:.1}ms", h.route_label, h.rtt_ms))
            .unwrap_or_else(|| "Local".to_owned());
        let branch_meta = match &th.branch_status {
            Some(bs) => {
                let mut parts = Vec::new();
                if bs.is_worktree {
                    parts.push(format!("WT:{}", bs.branch));
                } else {
                    parts.push(bs.branch.clone());
                }
                if bs.dirty_files > 0 {
                    parts.push(format!("*{}", bs.dirty_files));
                }
                if bs.ahead > 0 || bs.behind > 0 {
                    parts.push(format!("+{} -{}", bs.ahead, bs.behind));
                }
                parts.join(" ")
            }
            None => th.branch.clone(),
        };
        let meta = format!("{} · {branch_meta} · {route_str}", th.host_id);
        let meta_x = lx + tw + 12.0 * s;
        let meta_max_w = (area.w - (lx - area.x) - tw - right_reserve - 16.0 * s).max(0.0);
        let meta_w = text.draw_elided(
            dl,
            FontFace::Mono,
            FONT_META * s,
            meta_x,
            baseline_center(area.y, area.h, FONT_META * s),
            meta_max_w,
            if self.is_hovered(&HitTarget::ToggleHostsPopover) {
                pal.fg
            } else {
                pal.mut_fg
            },
            &meta,
        );
        if meta_w > 0.0 {
            self.hits.push(
                Rect::new(
                    meta_x - 4.0 * s,
                    area.y + 6.0 * s,
                    meta_w + 8.0 * s,
                    area.h - 12.0 * s,
                ),
                HitTarget::ToggleHostsPopover,
            );
        }

        // Right 3-button workspace control with crisp SDF icons (Shell, Diff, Turn)
        let mut right_strip = Rect::new(area.x, area.y + 7.0 * s, area.w - 14.0 * s, 24.0 * s);

        // Shell button
        {
            let lbl = "Shell";
            let bw = text.measure(FontFace::UiRegular, FONT_META * s, lbl) + 32.0 * s;
            let br = right_strip.cut_right(bw);
            let bg = if self.pty_open {
                pal.sel
            } else if self.is_hovered(&HitTarget::TogglePty) {
                pal.hov
            } else {
                pal.bg
            };
            dl.rect_bordered(
                br.x,
                br.y,
                br.w,
                br.h,
                R_SM * s,
                bg,
                bdr,
                if self.pty_open { pal.acc } else { pal.bdr },
            );
            draw_terminal_icon(text, dl, br.x + 13.0 * s, br.center().1, 12.0, s, pal.fg);
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                br.x + 23.0 * s,
                baseline_center(br.y, br.h, FONT_META * s),
                bw - 26.0 * s,
                pal.fg,
                lbl,
            );
            self.hits.push(br, HitTarget::TogglePty);
            right_strip.cut_right(6.0 * s);
        }

        // Diff button
        {
            let comment_suffix = if th.diff_comments.is_empty() {
                String::new()
            } else {
                format!(" · {}", th.diff_comments.len())
            };
            let lbl = format!("+{} -{}{comment_suffix}", th.additions(), th.deletions());
            let bw = text.measure(FontFace::Mono, FONT_META * s, &lbl) + 32.0 * s;
            let br = right_strip.cut_right(bw);
            let bg = if self.diff_open {
                pal.sel
            } else if self.is_hovered(&HitTarget::ToggleDiff) {
                pal.hov
            } else {
                pal.bg
            };
            dl.rect_bordered(
                br.x,
                br.y,
                br.w,
                br.h,
                R_SM * s,
                bg,
                bdr,
                if self.diff_open { pal.acc } else { pal.bdr },
            );
            draw_diff_icon(text, dl, br.x + 13.0 * s, br.center().1, 12.0, s, pal.ok);
            text.draw_line(
                dl,
                FontFace::Mono,
                FONT_META * s,
                br.x + 23.0 * s,
                baseline_center(br.y, br.h, FONT_META * s),
                bw - 26.0 * s,
                pal.fg,
                &lbl,
            );
            self.hits.push(br, HitTarget::ToggleDiff);
            right_strip.cut_right(6.0 * s);
        }

        // Turn checkpoint pill
        {
            let lbl = format!("Turn {}", th.checkpoints.len());
            let bw = text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 18.0 * s;
            let br = right_strip.cut_right(bw);
            dl.rect_bordered(br.x, br.y, br.w, br.h, R_SM * s, pal.bg, bdr, pal.bdr);
            text.draw_line(
                dl,
                FontFace::UiRegular,
                FONT_META * s,
                br.x + 9.0 * s,
                baseline_center(br.y, br.h, FONT_META * s),
                bw - 12.0 * s,
                pal.mut_fg,
                &lbl,
            );
            self.hits.push(br, HitTarget::ToggleDiff);
        }
    }

    pub(super) fn draw_pty_drawer(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let mut rem = Rect::from(rect);
        let hdr_h = 26.0 * s;
        let hdr = rem.cut_top(hdr_h + bdr);
        dl.rect_sides(
            hdr,
            R_NONE,
            pal.sec,
            bdr,
            pal.bdr,
            Sides::TOP | Sides::BOTTOM,
        );
        dl.fill_rect(rem, R_NONE, pal.bg);

        let cwd_str = self.active_thread().cwd.to_string_lossy().into_owned();
        text.draw_elided(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            hdr.x + 12.0 * s,
            baseline_center(hdr.y, hdr_h, FONT_MICRO * s),
            hdr.w - 86.0 * s,
            pal.mut_fg,
            &format!("Interactive VT100 PTY · {cwd_str}"),
        );
        let cl_r = Rect::new(hdr.right() - 28.0 * s, hdr.y + 3.0 * s, 20.0 * s, 20.0 * s);
        let (cx, cy) = cl_r.center();
        draw_close_icon(text, dl, cx, cy, 10.0, s, pal.mut_fg);
        self.hits.push(cl_r, HitTarget::TogglePty);

        let body_rect = [rem.x, rem.y, rem.w, rem.h.max(1.0)];
        let tid = self.active_thread().id.clone();
        let focused = self.mode == UiMode::Term;
        if let Some(pty) = self.ptys.get(&tid) {
            pty.draw(dl, text, pal, body_rect, s, focused);
        }
        self.hits.push(body_rect, HitTarget::FocusPtyInput);
    }

    pub(super) fn draw_dock(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let area = Rect::from(rect);
        if self.mode == UiMode::Cmd {
            let _ = self
                .cmdbar
                .draw_docked(text, dl, pal, rect, area.y, s, true, None, "", None);
            return;
        }

        dl.rect_sides(area, R_NONE, pal.sec, bdr, pal.bdr, Sides::TOP);

        let mode_col = match self.mode {
            UiMode::Compose | UiMode::ModelSearch => pal.info,
            UiMode::Term => pal.ok,
            UiMode::DiffComment => pal.warn,
            UiMode::Nav | UiMode::Cmd => pal.acc,
        };
        let mlbl = self.mode.label();
        let mw = text.measure(FontFace::MonoBold, FONT_MICRO * s, mlbl) + 12.0 * s;
        let badge = Rect::new(area.x + 8.0 * s, area.y + 4.0 * s, mw, area.h - 8.0 * s);
        dl.fill_rect(badge, 3.0 * s, mode_col);
        text.draw_line(
            dl,
            FontFace::MonoBold,
            FONT_MICRO * s,
            badge.x + 6.0 * s,
            baseline_center(area.y, area.h, FONT_MICRO * s),
            badge.w,
            pal.acc_fg,
            mlbl,
        );

        let hud = format!(
            "1 draw · {}/65k prims · {:.1}ms · 0.0 idle",
            self.last_prim_count, self.last_frame_ms
        );
        let hw = text.measure(FontFace::Mono, FONT_MICRO * s, &hud);
        let hint_x = badge.right() + 8.0 * s;
        let hint_w = (area.w - (hint_x - area.x) - hw - 20.0 * s).max(0.0);
        text.draw_elided(
            dl,
            FontFace::UiRegular,
            FONT_MICRO * s,
            hint_x,
            baseline_center(area.y, area.h, FONT_MICRO * s),
            hint_w,
            pal.mut_fg,
            "Press : for commands · y/a/n approve · Ctrl+Shift+D diff · Ctrl+Shift+T shell",
        );
        self.hits
            .push(Rect::new(hint_x, area.y, hint_w, area.h), HitTarget::OpenCmdBar);

        text.draw_line(
            dl,
            FontFace::Mono,
            FONT_MICRO * s,
            area.right() - hw - 10.0 * s,
            baseline_center(area.y, area.h, FONT_MICRO * s),
            hw + 4.0 * s,
            pal.mut_fg,
            &hud,
        );
    }
}
