//! Native Vellum v0.2 GPU Cost & Usage Breakdown Dashboard with Charts
//! (14-day daily spend/token stacked bar chart, multi-segment SDF account donut ring,
//! and ranked model breakdown horizontal bars — all rendered in the same single draw call).

use super::*;
use velterm_harness::usage::{format_tokens_compact, format_usd, max_quota_used_pct};

impl App {
    pub(super) fn draw_usage_dashboard(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        let pal = *ui.pal;
        let s = ui.scale;
        let bdr = ui.bdr();

        draw_modal_card(ui.dl, area.x, area.y, area.w, area.h, s, &pal, 1.0);
        let mut body = area;

        // ==================== HEADER ====================
        let hdr = body.cut_top(ui.px(42.0));
        ui.panel(hdr, Color::TRANSPARENT, Sides::BOTTOM, pal.bdr);

        ui.text_line(
            FontFace::UiSemiBold,
            FONT_TITLE,
            hdr.x + ui.px(16.0),
            baseline_center(hdr.y, hdr.h, ui.px(FONT_TITLE)),
            (hdr.w - ui.px(320.0)).max(ui.px(80.0)),
            pal.fg,
            "Cost & Usage Breakdown",
        );

        let mut rx = hdr.right() - ui.px(12.0);
        let close_r = Rect::new(rx - ui.px(24.0), hdr.y + ui.px(9.0), ui.px(24.0), ui.px(24.0));
        let close_bg = if ui.is_hovered(&HitTarget::CloseUsageDashboard) {
            pal.hov
        } else {
            pal.bg
        };
        ui.card(close_r, ui.px(R_SM), close_bg, pal.bdr);
        draw_close_icon(
            ui.text,
            ui.dl,
            close_r.center().0,
            close_r.center().1,
            11.0,
            s,
            pal.mut_fg,
        );
        ui.hit(close_r, HitTarget::CloseUsageDashboard);
        rx = close_r.x - ui.px(8.0);

        let rf_w = ui.px(64.0);
        let rf_r = Rect::new(rx - rf_w, hdr.y + ui.px(9.0), rf_w, ui.px(24.0));
        ui.card(
            rf_r,
            ui.px(R_SM),
            if ui.is_hovered(&HitTarget::RefreshUsage) {
                pal.hov
            } else {
                pal.bg
            },
            pal.bdr,
        );
        ui.text_line(
            FontFace::UiRegular,
            FONT_MICRO,
            rf_r.x + ui.px(12.0),
            baseline_center(rf_r.y, rf_r.h, ui.px(FONT_MICRO)),
            rf_r.w - ui.px(16.0),
            pal.mut_fg,
            "Refresh",
        );
        ui.hit(rf_r, HitTarget::RefreshUsage);
        rx = rf_r.x - ui.px(10.0);

        // Metric toggle pills: Spend ($) | Tokens
        for (metric, lbl) in [
            (UsageChartMetric::Tokens, "Tokens"),
            (UsageChartMetric::Spend, "Spend ($)"),
        ] {
            let pw = ui.text.measure(FontFace::UiSemiBold, ui.px(FONT_MICRO), lbl) + ui.px(18.0);
            let pr = Rect::new(rx - pw, hdr.y + ui.px(9.0), pw, ui.px(24.0));
            let tgt = HitTarget::SetUsageMetric(metric);
            let active = self.usage_metric == metric;
            ui.card(
                pr,
                ui.px(R_SM),
                if active {
                    pal.sel
                } else if ui.is_hovered(&tgt) {
                    pal.hov
                } else {
                    pal.bg
                },
                if active { pal.acc } else { pal.bdr },
            );
            ui.text_line(
                if active {
                    FontFace::UiSemiBold
                } else {
                    FontFace::UiRegular
                },
                FONT_MICRO,
                pr.x + ui.px(9.0),
                baseline_center(pr.y, pr.h, ui.px(FONT_MICRO)),
                pr.w - ui.px(12.0),
                if active { pal.fg } else { pal.mut_fg },
                lbl,
            );
            ui.hit(pr, tgt);
            rx = pr.x - ui.px(6.0);
        }

        let mut content = body.inset_xy(ui.px(16.0), ui.px(14.0));
        let summary = self.usage_summary.clone();

        // ==================== KPI STRIP (4 METRIC CARDS) ====================
        let kpi_row = content.cut_top(ui.px(66.0));
        let kpi_gap = ui.px(10.0);
        let kpi_w = ((kpi_row.w - kpi_gap * 3.0) / 4.0).max(ui.px(80.0));
        let total_tokens = summary.total_input_tokens + summary.total_output_tokens;
        let cache_pct = if summary.total_input_tokens > 0 {
            ((summary.total_cached_tokens as f64 / summary.total_input_tokens as f64) * 100.0)
                .clamp(0.0, 100.0)
        } else {
            0.0
        };
        let kpis = [
            (
                "ESTIMATED SPEND",
                format_usd(summary.total_cost_usd),
                format!("{} turns logged", summary.turn_count),
                pal.fg,
            ),
            (
                "TOTAL TOKENS",
                format_tokens_compact(total_tokens),
                format!(
                    "{} in · {} out",
                    format_tokens_compact(summary.total_input_tokens),
                    format_tokens_compact(summary.total_output_tokens)
                ),
                pal.info,
            ),
            (
                "CACHE EFFICIENCY",
                format!("{cache_pct:.0}%"),
                format!(
                    "Saved ~{}",
                    format_usd(summary.estimated_cache_savings_usd)
                ),
                pal.ok,
            ),
            (
                "ACTIVE ACCOUNTS",
                format!("{}", summary.by_account.len()),
                format!("{} model(s) used", summary.by_model.len()),
                pal.acc,
            ),
        ];
        for (i, (label, big, sub, accent)) in kpis.iter().enumerate() {
            let kr = Rect::new(
                kpi_row.x + (i as f32) * (kpi_w + kpi_gap),
                kpi_row.y,
                kpi_w,
                kpi_row.h,
            );
            ui.card(kr, ui.px(R_MD), pal.bg, pal.bdr);
            ui.text_elided(
                FontFace::Mono,
                FONT_MICRO,
                kr.x + ui.px(12.0),
                kr.y + ui.px(17.0),
                kr.w - ui.px(24.0),
                pal.ph,
                label,
            );
            ui.text_elided(
                FontFace::UiSemiBold,
                FONT_TITLE + 3.0,
                kr.x + ui.px(12.0),
                kr.y + ui.px(40.0),
                kr.w - ui.px(24.0),
                *accent,
                big,
            );
            ui.text_elided(
                FontFace::Mono,
                FONT_MICRO,
                kr.x + ui.px(12.0),
                kr.y + ui.px(56.0),
                kr.w - ui.px(24.0),
                pal.mut_fg,
                sub,
            );
        }

        content.cut_top(ui.px(12.0));

        // Calm empty state when no turns have been logged yet (zero fake numbers!)
        if summary.turn_count == 0 {
            let empty_card = content;
            ui.card(empty_card, ui.px(R_MD), pal.bg, pal.bdr);
            let cy = empty_card.center().1;
            let msg = "No usage recorded yet — send a turn to populate live 14-day spend, token, and account charts.";
            let mw = ui.text.measure(FontFace::UiRegular, ui.px(FONT_BODY), msg);
            let tx = (empty_card.x + (empty_card.w - mw) * 0.5).max(empty_card.x + ui.px(20.0));
            ui.text_elided(
                FontFace::UiRegular,
                FONT_BODY,
                tx,
                cy,
                empty_card.w - ui.px(40.0),
                pal.mut_fg,
                msg,
            );
            return;
        }

        // ==================== CHART 1: 14-DAY DAILY BAR CHART ====================
        let chart_h = (content.h * 0.44).clamp(ui.px(150.0), ui.px(220.0));
        let chart_card = content.cut_top(chart_h);
        ui.card(chart_card, ui.px(R_MD), pal.bg, pal.bdr);

        let mut ch_inner = chart_card.inset_xy(ui.px(14.0), ui.px(10.0));
        let ch_hdr = ch_inner.cut_top(ui.px(22.0));
        let title_str = match self.usage_metric {
            UsageChartMetric::Spend => "Daily Spend (Last 14 Days)",
            UsageChartMetric::Tokens => "Daily Tokens — Input / Output (Last 14 Days)",
        };
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_META,
            ch_hdr.x,
            baseline_center(ch_hdr.y, ch_hdr.h, ui.px(FONT_META)),
            ui.px(280.0),
            pal.fg,
            title_str,
        );

        // Hovered day readout in chart header
        let hovered_day_idx = (0..summary.daily_buckets.len())
            .find(|&idx| ui.is_hovered(&HitTarget::UsageDayBar(idx)));
        if let Some(d_idx) = hovered_day_idx
            && let Some(b) = summary.daily_buckets.get(d_idx)
        {
            let detail = format!(
                "{} · {} · {} in / {} out · {} turn(s)",
                b.label,
                format_usd(b.cost_usd),
                format_tokens_compact(b.input_tokens),
                format_tokens_compact(b.output_tokens),
                b.turns
            );
            let dw = ui.text.measure(FontFace::Mono, ui.px(FONT_MICRO), &detail);
            ui.text_elided(
                FontFace::Mono,
                FONT_MICRO,
                (ch_hdr.right() - dw).max(ch_hdr.x + ui.px(220.0)),
                baseline_center(ch_hdr.y, ch_hdr.h, ui.px(FONT_MICRO)),
                (ch_hdr.w - ui.px(220.0)).max(ui.px(60.0)),
                pal.acc,
                &detail,
            );
        } else if self.usage_metric == UsageChartMetric::Tokens {
            // Compact legend
            let mut lx = ch_hdr.right();
            for (lbl, col) in [("Output", pal.acc), ("Input", pal.info)] {
                let lw = ui.text.measure(FontFace::Mono, ui.px(FONT_MICRO), lbl);
                lx -= lw;
                ui.text_line(
                    FontFace::Mono,
                    FONT_MICRO,
                    lx,
                    baseline_center(ch_hdr.y, ch_hdr.h, ui.px(FONT_MICRO)),
                    lw + ui.px(4.0),
                    pal.mut_fg,
                    lbl,
                );
                lx -= ui.px(12.0);
                ui.dl.fill_rect(
                    Rect::new(lx, ch_hdr.center().1 - ui.px(3.5), ui.px(7.0), ui.px(7.0)),
                    ui.px(2.0),
                    col,
                );
                lx -= ui.px(14.0);
            }
        }

        ch_inner.cut_top(ui.px(6.0));
        let axis_w = ui.px(52.0);
        let x_labels_h = ui.px(18.0);
        let mut plot = ch_inner;
        let x_labels_row = plot.cut_bottom(x_labels_h);
        let y_axis_col = plot.cut_left(axis_w);
        let _ = x_labels_row;

        let max_val: f64 = summary
            .daily_buckets
            .iter()
            .map(|b| match self.usage_metric {
                UsageChartMetric::Spend => b.cost_usd,
                UsageChartMetric::Tokens => (b.input_tokens + b.output_tokens) as f64,
            })
            .fold(0.0f64, f64::max)
            .max(1e-6);

        // 3 clean horizontal gridlines (top, mid, baseline)
        for step in 0..=2 {
            let frac = step as f32 / 2.0;
            let gy = plot.y + plot.h * (1.0 - frac);
            ui.dl
                .rect(plot.x, gy, plot.w, bdr, R_NONE, pal.bdr.alpha(0.65));
            let val = max_val * (frac as f64);
            let lbl = match self.usage_metric {
                UsageChartMetric::Spend => format_usd(val),
                UsageChartMetric::Tokens => format_tokens_compact(val.round() as u64),
            };
            ui.text_elided(
                FontFace::Mono,
                FONT_MICRO,
                y_axis_col.x,
                gy + ui.px(3.0),
                y_axis_col.w - ui.px(6.0),
                pal.ph,
                &lbl,
            );
        }

        // 14 vertical bars
        let n_days = summary.daily_buckets.len().max(1);
        let slot_w = plot.w / n_days as f32;
        let bar_w = (slot_w * 0.58).clamp(ui.px(8.0), ui.px(28.0));
        for (i, b) in summary.daily_buckets.iter().enumerate() {
            let slot_x = plot.x + (i as f32) * slot_w;
            let bx = slot_x + (slot_w - bar_w) * 0.5;
            let hit_r = Rect::new(slot_x, plot.y, slot_w, plot.h + x_labels_h);
            let tgt = HitTarget::UsageDayBar(i);
            let hovered = ui.is_hovered(&tgt);
            if hovered {
                ui.dl
                    .fill_rect(Rect::new(slot_x, plot.y, slot_w, plot.h), ui.px(3.0), pal.hov);
            }
            match self.usage_metric {
                UsageChartMetric::Spend => {
                    if b.cost_usd > 0.0 {
                        let bh = ((b.cost_usd / max_val) as f32 * plot.h).max(ui.px(2.5));
                        let br = Rect::new(bx, plot.bottom() - bh, bar_w, bh);
                        ui.dl.gradient_dir(
                            br,
                            ui.px(3.0),
                            if hovered { pal.acc } else { pal.acc.alpha(0.92) },
                            pal.acc.alpha(0.42),
                            vellum::geom::GradDir::Vertical,
                        );
                    }
                }
                UsageChartMetric::Tokens => {
                    let tot = (b.input_tokens + b.output_tokens) as f64;
                    if tot > 0.0 {
                        let total_h = ((tot / max_val) as f32 * plot.h).max(ui.px(2.5));
                        let out_h =
                            ((b.output_tokens as f64 / tot) as f32 * total_h).clamp(0.0, total_h);
                        let in_h = (total_h - out_h).max(0.0);
                        if in_h > 0.5 {
                            ui.dl.fill_rect(
                                Rect::new(bx, plot.bottom() - in_h, bar_w, in_h),
                                ui.px(2.0),
                                if hovered { pal.info } else { pal.info.alpha(0.82) },
                            );
                        }
                        if out_h > 0.5 {
                            ui.dl.fill_rect(
                                Rect::new(bx, plot.bottom() - total_h, bar_w, out_h),
                                ui.px(2.0),
                                if hovered { pal.acc } else { pal.acc.alpha(0.9) },
                            );
                        }
                    }
                }
            }
            if i % 2 == 1 || i == n_days - 1 {
                let lw = ui.text.measure(FontFace::Mono, ui.px(FONT_MICRO), &b.label);
                let lx = slot_x + (slot_w - lw) * 0.5;
                ui.text_line(
                    FontFace::Mono,
                    FONT_MICRO,
                    lx,
                    plot.bottom() + ui.px(13.0),
                    slot_w + ui.px(12.0),
                    if hovered { pal.fg } else { pal.ph },
                    &b.label,
                );
            }
            ui.hit(hit_r, tgt);
        }

        content.cut_top(ui.px(12.0));

        // ==================== BOTTOM SPLIT: ACCOUNT DONUT + MODEL BARS ====================
        let (acct_card, model_card) = content.split_h(content.w * 0.48, ui.px(12.0));

        // Left: Multi-segment SDF Donut Ring by Account
        ui.card(acct_card, ui.px(R_MD), pal.bg, pal.bdr);
        let mut a_in = acct_card.inset_xy(ui.px(14.0), ui.px(10.0));
        let a_hdr = a_in.cut_top(ui.px(22.0));
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_META,
            a_hdr.x,
            baseline_center(a_hdr.y, a_hdr.h, ui.px(FONT_META)),
            a_hdr.w,
            pal.fg,
            "Spend by Account",
        );
        a_in.cut_top(ui.px(6.0));

        let ring_col_w = (a_in.w * 0.38).clamp(ui.px(92.0), ui.px(146.0));
        let (ring_box, legend_box) = a_in.split_h(ring_col_w, ui.px(12.0));
        let ring_r = (ring_box.w.min(ring_box.h) * 0.44).clamp(ui.px(28.0), ui.px(56.0));
        let ring_thick = (ring_r * 0.24).clamp(ui.px(6.0), ui.px(12.0));
        let (rcx, rcy) = ring_box.center();

        // Background track ring
        ui.ring(rcx, rcy, ring_r, ring_thick, 0.0, 1.0, pal.bdr, pal.bdr);

        let total_acct_val: f64 = summary
            .by_account
            .iter()
            .map(|a| match self.usage_metric {
                UsageChartMetric::Spend => a.cost_usd,
                UsageChartMetric::Tokens => (a.input_tokens + a.output_tokens) as f64,
            })
            .sum::<f64>()
            .max(1e-6);

        let mut cursor_norm = 0.0f32;
        for row in &summary.by_account {
            let val = match self.usage_metric {
                UsageChartMetric::Spend => row.cost_usd,
                UsageChartMetric::Tokens => (row.input_tokens + row.output_tokens) as f64,
            };
            let sweep = (val / total_acct_val) as f32;
            if sweep > 0.004 {
                let col = self
                    .account_by_id(&row.account_id)
                    .map(|a| Color(a.accent_rgba))
                    .unwrap_or(pal.acc);
                ui.ring(
                    rcx,
                    rcy,
                    ring_r,
                    ring_thick,
                    cursor_norm,
                    (sweep - 0.006).max(0.004),
                    col,
                    Color::TRANSPARENT,
                );
                cursor_norm += sweep;
            }
        }
        // Center total readout inside donut
        let center_lbl = match self.usage_metric {
            UsageChartMetric::Spend => format_usd(summary.total_cost_usd),
            UsageChartMetric::Tokens => format_tokens_compact(total_tokens),
        };
        let cw = ui.text.measure(FontFace::UiSemiBold, ui.px(FONT_META), &center_lbl);
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_META,
            rcx - cw * 0.5,
            rcy + ui.px(4.0),
            ring_r * 1.5,
            pal.fg,
            &center_lbl,
        );

        // Account legend list
        ui.clipped(legend_box, |ui| {
            let mut ly = legend_box.y;
            let row_h = ui.px(30.0);
            for row in summary.by_account.iter().take(6) {
                let acct_opt = self.account_by_id(&row.account_id);
                let col = acct_opt.map(|a| Color(a.accent_rgba)).unwrap_or(pal.acc);
                let name = acct_opt
                    .map(|a| a.display_name.as_str())
                    .unwrap_or(row.account_id.as_str());
                let quota_suffix = acct_opt
                    .and_then(max_quota_used_pct)
                    .map(|q| format!(" · {:.0}%q", q))
                    .unwrap_or_default();

                ui.dl.fill_rect(
                    Rect::new(legend_box.x, ly + ui.px(6.0), ui.px(7.0), ui.px(7.0)),
                    ui.px(3.5),
                    col,
                );
                let cost_lbl = format_usd(row.cost_usd);
                let cost_w = ui.text.measure(FontFace::MonoBold, ui.px(FONT_MICRO), &cost_lbl);
                ui.text_elided(
                    FontFace::UiSemiBold,
                    FONT_META,
                    legend_box.x + ui.px(13.0),
                    ly + ui.px(13.0),
                    (legend_box.w - cost_w - ui.px(20.0)).max(ui.px(40.0)),
                    pal.fg,
                    name,
                );
                ui.text_line(
                    FontFace::MonoBold,
                    FONT_MICRO,
                    legend_box.right() - cost_w,
                    ly + ui.px(13.0),
                    cost_w + ui.px(4.0),
                    pal.fg,
                    &cost_lbl,
                );
                let sub = format!(
                    "{} tok · {} turn(s){quota_suffix}",
                    format_tokens_compact(row.input_tokens + row.output_tokens),
                    row.turns
                );
                ui.text_elided(
                    FontFace::Mono,
                    FONT_MICRO,
                    legend_box.x + ui.px(13.0),
                    ly + ui.px(25.0),
                    legend_box.w - ui.px(14.0),
                    pal.mut_fg,
                    &sub,
                );
                ly += row_h;
            }
        });

        // Right: Ranked Model Breakdown Horizontal Bars
        ui.card(model_card, ui.px(R_MD), pal.bg, pal.bdr);
        let mut m_in = model_card.inset_xy(ui.px(14.0), ui.px(10.0));
        let m_hdr = m_in.cut_top(ui.px(22.0));
        ui.text_line(
            FontFace::UiSemiBold,
            FONT_META,
            m_hdr.x,
            baseline_center(m_hdr.y, m_hdr.h, ui.px(FONT_META)),
            m_hdr.w,
            pal.fg,
            "Breakdown by Model",
        );
        m_in.cut_top(ui.px(6.0));

        let max_model_val: f64 = summary
            .by_model
            .iter()
            .map(|m| match self.usage_metric {
                UsageChartMetric::Spend => m.cost_usd,
                UsageChartMetric::Tokens => (m.input_tokens + m.output_tokens) as f64,
            })
            .fold(0.0f64, f64::max)
            .max(1e-6);

        ui.clipped(m_in, |ui| {
            let mut my = m_in.y;
            let row_h = ui.px(32.0);
            for (idx, m) in summary.by_model.iter().take(6).enumerate() {
                let short_name = m.model.rsplit('/').next().unwrap_or(&m.model);
                let val_str = format!(
                    "{} · {}",
                    format_usd(m.cost_usd),
                    format_tokens_compact(m.input_tokens + m.output_tokens)
                );
                let vw = ui.text.measure(FontFace::Mono, ui.px(FONT_MICRO), &val_str);
                ui.text_elided(
                    FontFace::Mono,
                    FONT_MICRO,
                    m_in.x,
                    my + ui.px(11.0),
                    (m_in.w - vw - ui.px(12.0)).max(ui.px(60.0)),
                    pal.fg,
                    short_name,
                );
                ui.text_line(
                    FontFace::Mono,
                    FONT_MICRO,
                    m_in.right() - vw,
                    my + ui.px(11.0),
                    vw + ui.px(4.0),
                    pal.mut_fg,
                    &val_str,
                );
                let track = Rect::new(m_in.x, my + ui.px(17.0), m_in.w, ui.px(6.0));
                ui.dl.fill_rect(track, ui.px(3.0), pal.sec);
                let val = match self.usage_metric {
                    UsageChartMetric::Spend => m.cost_usd,
                    UsageChartMetric::Tokens => (m.input_tokens + m.output_tokens) as f64,
                };
                let frac = (val / max_model_val) as f32;
                let fill_col = match idx % 3 {
                    0 => pal.acc,
                    1 => pal.info,
                    _ => pal.ok,
                };
                if frac > 0.005 {
                    ui.dl.fill_rect(
                        Rect::new(track.x, track.y, (track.w * frac).max(ui.px(4.0)), track.h),
                        ui.px(3.0),
                        fill_col,
                    );
                }
                my += row_h;
            }
        });
    }
}
