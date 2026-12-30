//! Left multi-host thread rail, workspace header, auxiliary PTY drawer, and bottom dock.

use super::*;

impl App {
    pub(super) fn draw_rail(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        let pal = ui.pal;
        let bdr = ui.bdr();
        ui.panel(area, pal.sec, Sides::RIGHT, pal.bdr);

        // Top rail bar (38px)
        let mut rem = area;
        let hdr = rem.cut_top(ui.px(HEADER_H));
        ui.dl
            .rect(hdr.x, hdr.bottom() - bdr, hdr.w, bdr, R_NONE, pal.bdr);
        ui.dl.rect(
            hdr.x + ui.px(12.0),
            hdr.y + hdr.h * 0.5 - ui.px(3.5),
            ui.px(7.0),
            ui.px(7.0),
            ui.px(3.5),
            pal.ok,
        );
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_BODY,
            hdr.x + ui.px(25.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_BODY)),
            hdr.w - ui.px(156.0),
            pal.fg,
            "Velterm",
        );

        let btn_y = hdr.y + ui.px(7.0);
        let btn_h = ui.px(24.0);

        let wt_r = Rect::new(hdr.right() - ui.px(134.0), btn_y, ui.px(38.0), btn_h);
        let wt_bg = if ui.is_hovered(&HitTarget::NewWorktree) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(wt_r, ui.px(R_SM), wt_bg, pal.bdr);
        ui.text_line(
            FontFace::Mono,
            FONT_MICRO,
            wt_r.x + ui.px(6.0),
            baseline_center(wt_r.y, wt_r.h, ui.px(FONT_MICRO)),
            wt_r.w - ui.px(8.0),
            pal.mut_fg,
            "+WT",
        );
        ui.hit(wt_r, HitTarget::NewWorktree);

        let new_r = Rect::new(hdr.right() - ui.px(92.0), btn_y, ui.px(54.0), btn_h);
        let new_bg = if ui.is_hovered(&HitTarget::NewThread) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(new_r, ui.px(R_SM), new_bg, pal.bdr);
        draw_plus_icon(
            ui.text,
            ui.dl,
            new_r.x + ui.px(12.0),
            new_r.center().1,
            11.0,
            ui.scale,
            pal.fg,
        );
        ui.text_line(
            FontFace::UiRegular,
            FONT_META,
            new_r.x + ui.px(21.0),
            baseline_center(new_r.y, new_r.h, ui.px(FONT_META)),
            new_r.w - ui.px(24.0),
            pal.fg,
            "New",
        );
        ui.hit(new_r, HitTarget::NewThread);

        let col_r = Rect::new(hdr.right() - ui.px(32.0), btn_y, ui.px(24.0), btn_h);
        let col_bg = if ui.is_hovered(&HitTarget::ToggleRail) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(col_r, ui.px(R_SM), col_bg, pal.bdr);
        let (ccx, ccy) = col_r.center();
        draw_sidebar_icon(ui.text, ui.dl, ccx, ccy, 13.0, ui.scale, pal.mut_fg);
        ui.hit(col_r, HitTarget::ToggleRail);

        // Multi-host 1:N P2P filter chips
        let chip_bar = rem.cut_top(ui.px(36.0) + bdr);
        let chip_y = chip_bar.y + ui.px(7.0);
        let mut cx = chip_bar.x + ui.px(10.0);
        let chips = std::iter::once(("all", "All", None)).chain(self.hosts.iter().map(|h| {
            let dot = if h.online {
                Color(h.accent_rgba)
            } else {
                pal.err
            };
            (h.host_id.as_str(), h.label.as_str(), Some(dot))
        }));

        for (id, lbl, dot_opt) in chips {
            let dot_pad = if dot_opt.is_some() { ui.px(11.0) } else { 0.0 };
            let cw = ui.text.measure(FontFace::UiRegular, ui.px(FONT_META), lbl)
                + ui.px(16.0)
                + dot_pad;
            if cx + cw > chip_bar.right() - ui.px(8.0) {
                break;
            }
            let cr = Rect::new(cx, chip_y, cw, ui.px(22.0));
            let tgt = HitTarget::HostFilter(id.to_owned());
            let active = self.host_filter == id;
            let bg = if active {
                pal.sel
            } else if ui.is_hovered(&tgt) {
                pal.hov
            } else {
                pal.sec
            };
            ui.dl.rect_bordered(
                cr.x,
                cr.y,
                cr.w,
                cr.h,
                ui.px(R_SM),
                bg,
                if active { bdr } else { 0.0 },
                pal.bdr,
            );
            if let Some(dc) = dot_opt {
                ui.dl.rect(
                    cr.x + ui.px(7.0),
                    cr.y + ui.px(8.5),
                    ui.px(5.0),
                    ui.px(5.0),
                    ui.px(2.5),
                    dc,
                );
            }
            ui.text_line(
                if active {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                },
                FONT_META,
                cr.x + ui.px(8.0) + dot_pad,
                baseline_center(cr.y, cr.h, ui.px(FONT_META)),
                cw - ui.px(12.0) - dot_pad,
                if active { pal.fg } else { pal.mut_fg },
                lbl,
            );
            ui.hit(cr, tgt);
            cx += cw + ui.px(5.0);
        }
        ui.dl.rect(
            chip_bar.x,
            chip_bar.bottom() - bdr,
            chip_bar.w,
            bdr,
            R_NONE,
            pal.bdr,
        );

        // Thread list + Needs Approval inbox
        let list_clip = Rect::new(rem.x, rem.y, (rem.w - bdr).max(0.0), rem.h);
        let mut y = chip_bar.bottom() - bdr + ui.px(8.0);
        ui.clipped(list_clip, |ui| {
            let mut waiting_threads = self
                .threads
                .iter()
                .filter_map(|t| {
                    t.turns.iter().find_map(|tu| {
                        tu.approval
                            .as_ref()
                            .filter(|a| a.resolved.is_none())
                            .map(|a| (t.id.as_str(), t.title.as_str(), a.detail.as_str()))
                    })
                })
                .peekable();

            if waiting_threads.peek().is_some() {
                let warn_col = pal.warn;
                let warn_tint = pal.warn.alpha(0.10);
                ui.text_line(
                    FontFace::UiSemiBold,
                    FONT_META,
                    area.x + ui.px(12.0),
                    y + ui.px(12.0),
                    area.w - ui.px(24.0),
                    warn_col,
                    "Needs approval",
                );
                y += ui.px(22.0);
                for (tid, title, cmd) in waiting_threads {
                    let cr = Rect::new(area.x + ui.px(10.0), y, area.w - ui.px(20.0), ui.px(48.0));
                    // Full 1px semantic border + subtle tint (zero side-stripe on rounded box!)
                    ui.card(cr, ui.px(R_SM), warn_tint, warn_col);
                    ui.text_elided(
                        FontFace::Mono,
                        FONT_META,
                        cr.x + ui.px(9.0),
                        cr.y + ui.px(18.0),
                        cr.w - ui.px(18.0),
                        pal.fg,
                        cmd,
                    );
                    ui.text_elided(
                        FontFace::UiRegular,
                        FONT_MICRO,
                        cr.x + ui.px(9.0),
                        cr.y + ui.px(36.0),
                        cr.w - ui.px(18.0),
                        pal.mut_fg,
                        title,
                    );
                    ui.hit(cr, HitTarget::Thread(tid.to_owned()));
                    y += ui.px(56.0);
                }
            }

            ui.text_line(
                FontFace::UiSemiBold,
                FONT_META,
                area.x + ui.px(12.0),
                y + ui.px(12.0),
                area.w - ui.px(24.0),
                pal.mut_fg,
                "Threads",
            );
            y += ui.px(24.0);

            for (i, th) in self.threads.iter().enumerate() {
                if self.host_filter != "all" && th.host_id != self.host_filter {
                    continue;
                }
                let row = Rect::new(list_clip.x, y, list_clip.w, ui.px(48.0));
                let tgt = HitTarget::Thread(th.id.clone());
                let del_tgt = HitTarget::DeleteThread(th.id.clone());
                let active = i == self.active_thread_idx;
                let row_hov = ui.is_hovered(&tgt) || ui.is_hovered(&del_tgt);
                if active {
                    ui.dl.rect_sides(
                        row,
                        R_NONE,
                        pal.sel,
                        ui.px(ACCENT_BAR_W),
                        pal.acc,
                        Sides::LEFT,
                    );
                } else if row_hov {
                    ui.dl.fill_rect(row, R_NONE, pal.hov);
                }
                ui.hit(row, tgt);

                let dot_col = match th.status {
                    ThreadStatus::Working => pal.info,
                    ThreadStatus::Waiting => pal.warn,
                    ThreadStatus::Finished => pal.ok,
                    ThreadStatus::Errored => pal.err,
                    ThreadStatus::Idle => pal.mut_fg,
                };
                ui.dl.rect(
                    row.x + ui.px(12.0),
                    row.y + ui.px(13.0),
                    ui.px(6.0),
                    ui.px(6.0),
                    ui.px(3.0),
                    dot_col,
                );
                ui.text_elided(
                    FontFace::UiSemiBold,
                    FONT_BODY,
                    row.x + ui.px(24.0),
                    row.y + ui.px(20.0),
                    row.w - ui.px(34.0),
                    pal.fg,
                    &th.title,
                );
                let acct = self.account_by_id(&th.account_id);
                let acct_name = acct.map(|a| a.display_name.as_str()).unwrap_or(&th.account_id);
                let acct_col = acct.map(|a| Color(a.accent_rgba)).unwrap_or(pal.acc);
                ui.dl.rect(
                    row.x + ui.px(24.0),
                    row.y + ui.px(31.0),
                    ui.px(5.0),
                    ui.px(5.0),
                    ui.px(2.5),
                    acct_col,
                );
                let sub = format!("{acct_name} · {}", th.host_id);
                let diff_str = format!("+{} -{}", th.additions(), th.deletions());
                let dw = ui
                    .text
                    .measure(FontFace::Mono, ui.px(FONT_MICRO), &diff_str);
                ui.text_elided(
                    FontFace::UiRegular,
                    FONT_MICRO,
                    row.x + ui.px(34.0),
                    row.y + ui.px(37.0),
                    (row.w - ui.px(48.0) - dw).max(ui.px(20.0)),
                    pal.mut_fg,
                    &sub,
                );
                if th.additions() > 0 || th.deletions() > 0 {
                    ui.text_line(
                        FontFace::Mono,
                        FONT_MICRO,
                        row.right() - dw - ui.px(10.0),
                        row.y + ui.px(37.0),
                        dw + ui.px(4.0),
                        pal.ok,
                        &diff_str,
                    );
                }
                if row_hov && self.threads.len() > 1 {
                    let dr = Rect::new(
                        row.right() - ui.px(24.0),
                        row.y + ui.px(6.0),
                        ui.px(18.0),
                        ui.px(18.0),
                    );
                    if ui.is_hovered(&del_tgt) {
                        ui.dl.fill_rect(dr, ui.px(R_SM), pal.bg);
                    }
                    let (dcx, dcy) = dr.center();
                    draw_close_icon(ui.text, ui.dl, dcx, dcy, 9.0, ui.scale, pal.mut_fg);
                    ui.hit(dr, del_tgt);
                }
                y += ui.px(48.0);
            }
        });
    }

    pub(super) fn draw_header(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        let pal = ui.pal;
        ui.panel(area, pal.sec, Sides::BOTTOM, pal.bdr);

        let mut lx = area.x + ui.px(14.0);
        if !self.rail_open {
            let br = Rect::new(lx, area.y + ui.px(7.0), ui.px(26.0), ui.px(24.0));
            let bg = if ui.is_hovered(&HitTarget::ToggleRail) {
                pal.hov
            } else {
                pal.bg
            };
            ui.card(br, ui.px(R_SM), bg, pal.bdr);
            let (cx, cy) = br.center();
            draw_sidebar_icon(ui.text, ui.dl, cx, cy, 13.0, ui.scale, pal.fg);
            ui.hit(br, HitTarget::ToggleRail);
            lx += ui.px(34.0);
        }

        let th = self.active_thread();
        let right_reserve = ui.px(380.0);
        let tw = ui.text_elided(
            FontFace::UiSemiBold,
            FONT_TITLE,
            lx,
            baseline_center(area.y, area.h, ui.px(FONT_TITLE)),
            (area.w - (lx - area.x) - right_reserve)
                .min(ui.px(260.0))
                .max(ui.px(80.0)),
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
        let meta_x = lx + tw + ui.px(12.0);
        let meta_max_w = (area.w - (lx - area.x) - tw - right_reserve - ui.px(16.0)).max(0.0);
        let meta_w = ui.text_elided(
            FontFace::Mono,
            FONT_META,
            meta_x,
            baseline_center(area.y, area.h, ui.px(FONT_META)),
            meta_max_w,
            if ui.is_hovered(&HitTarget::ToggleHostsPopover) {
                pal.fg
            } else {
                pal.mut_fg
            },
            &meta,
        );
        if meta_w > 0.0 {
            ui.hit(
                Rect::new(
                    meta_x - ui.px(4.0),
                    area.y + ui.px(6.0),
                    meta_w + ui.px(8.0),
                    area.h - ui.px(12.0),
                ),
                HitTarget::ToggleHostsPopover,
            );
        }

        // Right 3-button workspace control with crisp SDF icons (Shell, Diff, Turn)
        let mut right_strip = Rect::new(
            area.x,
            area.y + ui.px(7.0),
            area.w - ui.px(14.0),
            ui.px(24.0),
        );

        // Shell button
        {
            let lbl = "Shell";
            let bw = ui.text.measure(FontFace::UiRegular, ui.px(FONT_META), lbl) + ui.px(32.0);
            let br = right_strip.cut_right(bw);
            let bg = if self.pty_open {
                pal.sel
            } else if ui.is_hovered(&HitTarget::TogglePty) {
                pal.hov
            } else {
                pal.bg
            };
            ui.card(
                br,
                ui.px(R_SM),
                bg,
                if self.pty_open { pal.acc } else { pal.bdr },
            );
            draw_terminal_icon(
                ui.text,
                ui.dl,
                br.x + ui.px(13.0),
                br.center().1,
                12.0,
                ui.scale,
                pal.fg,
            );
            ui.text_line(
                FontFace::UiRegular,
                FONT_META,
                br.x + ui.px(23.0),
                baseline_center(br.y, br.h, ui.px(FONT_META)),
                bw - ui.px(26.0),
                pal.fg,
                lbl,
            );
            ui.hit(br, HitTarget::TogglePty);
            right_strip.cut_right(ui.px(6.0));
        }

        // Diff button
        {
            let comment_suffix = if th.diff_comments.is_empty() {
                String::new()
            } else {
                format!(" · {}", th.diff_comments.len())
            };
            let lbl = format!("+{} -{}{comment_suffix}", th.additions(), th.deletions());
            let bw = ui.text.measure(FontFace::Mono, ui.px(FONT_META), &lbl) + ui.px(32.0);
            let br = right_strip.cut_right(bw);
            let bg = if self.diff_open {
                pal.sel
            } else if ui.is_hovered(&HitTarget::ToggleDiff) {
                pal.hov
            } else {
                pal.bg
            };
            ui.card(
                br,
                ui.px(R_SM),
                bg,
                if self.diff_open { pal.acc } else { pal.bdr },
            );
            draw_diff_icon(
                ui.text,
                ui.dl,
                br.x + ui.px(13.0),
                br.center().1,
                12.0,
                ui.scale,
                pal.ok,
            );
            ui.text_line(
                FontFace::Mono,
                FONT_META,
                br.x + ui.px(23.0),
                baseline_center(br.y, br.h, ui.px(FONT_META)),
                bw - ui.px(26.0),
                pal.fg,
                &lbl,
            );
            ui.hit(br, HitTarget::ToggleDiff);
            right_strip.cut_right(ui.px(6.0));
        }

        // Turn checkpoint pill
        {
            let lbl = format!("Turn {}", th.checkpoints.len());
            let bw = ui.text.measure(FontFace::UiRegular, ui.px(FONT_META), &lbl) + ui.px(18.0);
            let br = right_strip.cut_right(bw);
            ui.card(br, ui.px(R_SM), pal.bg, pal.bdr);
            ui.text_line(
                FontFace::UiRegular,
                FONT_META,
                br.x + ui.px(9.0),
                baseline_center(br.y, br.h, ui.px(FONT_META)),
                bw - ui.px(12.0),
                pal.mut_fg,
                &lbl,
            );
            ui.hit(br, HitTarget::ToggleDiff);
            right_strip.cut_right(ui.px(6.0));
        }

        // Live Cost & Usage Dashboard pill
        {
            let tot_tok = th.input_tokens + th.output_tokens;
            let lbl = if th.cost_usd > 0.0 || tot_tok > 0 {
                format!("{} · {}", format_usd(th.cost_usd), format_tokens_compact(tot_tok))
            } else if self.usage_summary.total_cost_usd > 0.0 {
                format!("Usage · {}", format_usd(self.usage_summary.total_cost_usd))
            } else {
                "Usage".to_owned()
            };
            let bw = ui.text.measure(FontFace::Mono, ui.px(FONT_META), &lbl) + ui.px(18.0);
            let br = right_strip.cut_right(bw);
            let bg = if self.usage_dashboard_open {
                pal.sel
            } else if ui.is_hovered(&HitTarget::ToggleUsageDashboard) {
                pal.hov
            } else {
                pal.bg
            };
            ui.card(
                br,
                ui.px(R_SM),
                bg,
                if self.usage_dashboard_open {
                    pal.acc
                } else {
                    pal.bdr
                },
            );
            ui.text_line(
                FontFace::Mono,
                FONT_META,
                br.x + ui.px(9.0),
                baseline_center(br.y, br.h, ui.px(FONT_META)),
                bw - ui.px(12.0),
                if self.usage_dashboard_open {
                    pal.fg
                } else {
                    pal.mut_fg
                },
                &lbl,
            );
            ui.hit(br, HitTarget::ToggleUsageDashboard);
        }
    }

    pub(super) fn draw_pty_drawer(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        let pal = ui.pal;
        let bdr = ui.bdr();
        let mut rem = area;
        let hdr_h = ui.px(26.0);
        let hdr = rem.cut_top(hdr_h + bdr);
        ui.panel(hdr, pal.sec, Sides::TOP | Sides::BOTTOM, pal.bdr);
        ui.dl.fill_rect(rem, R_NONE, pal.bg);

        let cwd_str = self.active_thread().cwd.to_string_lossy();
        ui.text_elided(
            FontFace::Mono,
            FONT_MICRO,
            hdr.x + ui.px(12.0),
            baseline_center(hdr.y, hdr_h, ui.px(FONT_MICRO)),
            hdr.w - ui.px(86.0),
            pal.mut_fg,
            &format!("Interactive VT100 PTY · {cwd_str}"),
        );
        let cl_r = Rect::new(
            hdr.right() - ui.px(28.0),
            hdr.y + ui.px(3.0),
            ui.px(20.0),
            ui.px(20.0),
        );
        let (cx, cy) = cl_r.center();
        draw_close_icon(ui.text, ui.dl, cx, cy, 10.0, ui.scale, pal.mut_fg);
        ui.hit(cl_r, HitTarget::TogglePty);

        let body = Rect::new(rem.x, rem.y, rem.w, rem.h.max(1.0));
        let focused = self.mode == UiMode::Term;
        if let Some(pty) = self.ptys.get(&self.active_thread().id) {
            pty.draw(ui.dl, ui.text, pal, body, ui.scale, focused);
        }
        ui.hit_cursor(body, HitTarget::FocusPtyInput, CursorShape::Text);
    }

    pub(super) fn draw_dock(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        let pal = ui.pal;
        if self.mode == UiMode::Cmd {
            let _ = self.cmdbar.draw_docked(
                ui.text,
                ui.dl,
                pal,
                area.to_array(),
                area.y,
                ui.scale,
                true,
                None,
                "",
                None,
            );
            return;
        }

        ui.panel(area, pal.sec, Sides::TOP, pal.bdr);

        let mode_col = match self.mode {
            UiMode::Compose | UiMode::ModelSearch => pal.info,
            UiMode::Term => pal.ok,
            UiMode::DiffComment => pal.warn,
            UiMode::Nav | UiMode::Cmd => pal.acc,
        };
        let mlbl = self.mode.label();
        let mw = ui.text.measure(FontFace::MonoBold, ui.px(FONT_MICRO), mlbl) + ui.px(12.0);
        let badge = Rect::new(
            area.x + ui.px(8.0),
            area.y + ui.px(4.0),
            mw,
            area.h - ui.px(8.0),
        );
        ui.dl.fill_rect(badge, ui.px(3.0), mode_col);
        ui.text_line(
            FontFace::MonoBold,
            FONT_MICRO,
            badge.x + ui.px(6.0),
            baseline_center(area.y, area.h, ui.px(FONT_MICRO)),
            badge.w,
            pal.acc_fg,
            mlbl,
        );

        let hud = format!(
            "1 draw · {}/65k prims · {:.1}ms · 0.0 idle",
            self.last_prim_count, self.last_frame_ms
        );
        let hw = ui.text.measure(FontFace::Mono, ui.px(FONT_MICRO), &hud);
        let hint_x = badge.right() + ui.px(8.0);
        let hint_w = (area.w - (hint_x - area.x) - hw - ui.px(20.0)).max(0.0);
        ui.text_elided(
            FontFace::UiRegular,
            FONT_MICRO,
            hint_x,
            baseline_center(area.y, area.h, ui.px(FONT_MICRO)),
            hint_w,
            pal.mut_fg,
            "Press : for commands · y/a/n approve · Ctrl+Shift+D diff · Ctrl+Shift+T shell",
        );
        ui.hit(
            Rect::new(hint_x, area.y, hint_w, area.h),
            HitTarget::OpenCmdBar,
        );

        ui.text_line(
            FontFace::Mono,
            FONT_MICRO,
            area.right() - hw - ui.px(10.0),
            baseline_center(area.y, area.h, ui.px(FONT_MICRO)),
            hw + ui.px(4.0),
            pal.mut_fg,
            &hud,
        );
    }
}
