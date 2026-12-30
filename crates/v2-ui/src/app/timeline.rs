//! Editorial structured SDK timeline, thinking/tool disclosures, code fences, and selection.

use super::*;

#[derive(Clone, Copy)]
struct SpanStyleCtx {
    base_face: FontFace,
    body_fs: f32,
    code_fs: f32,
    base_color: Color,
}

struct SelTracker {
    lines: Vec<SelectableLine>,
    active_sel: Option<(f32, f32, f32, f32)>,
    scroll_y: f32,
    highlight: Color,
    scale: f32,
}

impl SelTracker {
    fn record(
        &mut self,
        dl: &mut DrawList,
        bounds: Rect,
        face: FontFace,
        font_px: f32,
        text: String,
    ) {
        let x_l = bounds.x;
        let x_r = bounds.right().max(x_l);
        let y_top = bounds.y;
        let y_bot = bounds.bottom().max(y_top);
        let cy_top = y_top + self.scroll_y;
        let cy_bot = y_bot + self.scroll_y;
        if let Some((sx, sy, ex, ey)) = self.active_sel
            && cy_bot >= sy
            && cy_top <= ey
        {
            let is_first = cy_top <= sy && sy <= cy_bot;
            let is_last = cy_top <= ey && ey <= cy_bot;
            let hl_x0 = if is_first { sx.clamp(x_l, x_r) } else { x_l };
            let hl_x1 = if is_last { ex.clamp(x_l, x_r) } else { x_r };
            if hl_x1 > hl_x0 + 1.0 {
                dl.rect(
                    hl_x0,
                    y_top,
                    hl_x1 - hl_x0,
                    (y_bot - y_top).max(12.0 * self.scale),
                    2.0 * self.scale,
                    self.highlight,
                );
            }
        }
        self.lines.push(SelectableLine {
            content_y_top: cy_top,
            content_y_bot: cy_bot,
            x_left: x_l,
            x_right: x_r,
            face,
            font_px,
            text,
        });
    }
}

impl App {
    pub(super) fn draw_timeline(&mut self, ui: &mut Ui<'_, HitTarget>, area: Rect) {
        self.timeline_rect = area.to_array();
        let pal = *ui.pal;
        let s = ui.scale;
        let px = |v: f32| v * s;
        let bdr = ui.bdr();
        let scroll_y = self.active_thread().scroll_y;
        let active_sel = self.normalized_timeline_selection();
        let visible = |y: f32, h: f32| y + h >= area.y && y <= area.bottom();

        // Centered ~74ch editorial reading column
        let col_w = (area.w - px(56.0))
            .min(px(MAX_TIMELINE_W))
            .max(px(180.0));
        let col_x = area.x + (area.w - col_w) * 0.5;
        let body_logical = FONT_BODY + 0.5;
        let heading_logical = FONT_TITLE + 1.0;
        let body_fs = px(body_logical);
        let heading_fs = px(heading_logical);
        let meta_fs = px(FONT_META);
        let micro_fs = px(FONT_MICRO);
        let inline_code_fs = meta_fs;
        let line_h = px(22.5);
        let code_lh = px(18.5);

        let mut sel = SelTracker {
            lines: Vec::with_capacity(self.selectable_lines.len()),
            active_sel,
            scroll_y,
            highlight: pal.info.alpha(0.24),
            scale: s,
        };

        let mut cursor_y = area.y + px(24.0) - scroll_y;
        let start_y = cursor_y;

        let thread = self.active_thread();
        let turns = &thread.turns;
        let active_tid = &thread.id;

        ui.clipped(area, |ui| {
            for (ti, turn) in turns.iter().enumerate() {
                if turn.is_user {
                    let clean = sanitize_display_text(&turn.text);
                    let max_bubble_w = (col_w * 0.78).max(px(120.0));
                    let pad_x = px(15.0);
                    let pad_y = px(10.0);
                    let wrapped = wrap_text(&clean, max_bubble_w - pad_x * 2.0, |seg| {
                        ui.text.measure(FontFace::UiRegular, body_fs, seg)
                    });
                    let max_line_w = wrapped
                        .iter()
                        .map(|l| ui.text.measure(FontFace::UiRegular, body_fs, l))
                        .fold(0.0f32, f32::max);
                    let bubble_w = (max_line_w + pad_x * 2.0).clamp(px(72.0), max_bubble_w);
                    let bubble_h =
                        pad_y * 2.0 + (wrapped.len().max(1) as f32) * line_h - px(4.0);
                    let bubble = Rect::new(col_x + col_w - bubble_w, cursor_y, bubble_w, bubble_h);

                    if visible(bubble.y, bubble.h) {
                        ui.card(bubble, px(R_MD + 4.0), pal.sec, pal.bdr);
                        let mut ly = bubble.y + pad_y + px(13.5);
                        let inner_w = (bubble.w - pad_x * 2.0).max(0.0);
                        for line in &wrapped {
                            let lw = ui.text.measure(FontFace::UiRegular, body_fs, line);
                            sel.record(
                                ui.dl,
                                Rect::new(
                                    bubble.x + pad_x,
                                    ly - px(14.0),
                                    lw.min(inner_w),
                                    px(19.0),
                                ),
                                FontFace::UiRegular,
                                body_fs,
                                line.clone(),
                            );
                            ui.text_line(
                                FontFace::UiRegular,
                                body_logical,
                                bubble.x + pad_x,
                                ly,
                                inner_w,
                                pal.fg,
                                line,
                            );
                            ly += line_h;
                        }
                    }
                    cursor_y += bubble_h + px(22.0);
                    continue;
                }

                // Assistant header: quiet dot + account name + subtle model tag
                let acct = self.account_by_id(&turn.account_id);
                let acct_name = acct.map_or(turn.account_id.as_str(), |a| a.display_name.as_str());
                let acct_col = acct.map_or(pal.acc, |a| Color(a.accent_rgba));
                if visible(cursor_y, px(24.0)) {
                    ui.dl.rect(
                        col_x,
                        cursor_y + px(5.0),
                        px(6.0),
                        px(6.0),
                        px(3.0),
                        acct_col,
                    );
                    let adv = ui.text_line(
                        FontFace::UiSemiBold,
                        FONT_META,
                        col_x + px(13.0),
                        cursor_y + px(12.0),
                        col_w * 0.6,
                        pal.fg,
                        acct_name,
                    );
                    if let Some(ref mdl) = turn.model {
                        let short_m = mdl.rsplit('/').next().unwrap_or(mdl);
                        ui.text_elided(
                            FontFace::Mono,
                            FONT_MICRO,
                            col_x + px(21.0) + adv,
                            cursor_y + px(12.0),
                            (col_w - adv - px(76.0)).max(0.0),
                            pal.ph,
                            short_m,
                        );
                    }
                    if !turn.text.is_empty() {
                        let cp_r = Rect::new(
                            col_x + col_w - px(40.0),
                            cursor_y - px(1.0),
                            px(40.0),
                            px(19.0),
                        );
                        let cp_tgt = HitTarget::CopyTurn(ti);
                        let hovered = ui.is_hovered(&cp_tgt);
                        if hovered {
                            ui.dl.fill_rect(cp_r, px(R_SM), pal.hov);
                        }
                        ui.text_line(
                            FontFace::UiRegular,
                            FONT_MICRO,
                            cp_r.x + px(6.0),
                            baseline_center(cp_r.y, cp_r.h, micro_fs),
                            px(32.0),
                            if hovered { pal.fg } else { pal.ph },
                            "Copy",
                        );
                        ui.hit(cp_r, cp_tgt);
                    }
                }
                cursor_y += px(24.0);

                // Whisper-quiet collapsible Thinking / Reasoning disclosure
                if !turn.thinking.is_empty() {
                    let clean_think = sanitize_display_text(&turn.thinking);
                    let words = clean_think.split_whitespace().count();
                    let lbl = format!("Thought · {words} words");
                    let pill_w =
                        (ui.text.measure(FontFace::UiRegular, meta_fs, &lbl) + px(34.0))
                            .min(col_w);
                    let hdr_r = Rect::new(col_x, cursor_y, pill_w, px(23.0));
                    if visible(hdr_r.y, hdr_r.h) {
                        let tgt = HitTarget::ToggleThinking(ti);
                        let hovered = ui.is_hovered(&tgt);
                        if hovered || turn.thinking_expanded {
                            ui.dl.fill_rect(
                                hdr_r,
                                px(R_SM),
                                if hovered { pal.hov } else { pal.sec },
                            );
                        }
                        draw_chevron_icon(
                            ui.text,
                            ui.dl,
                            hdr_r.x + px(10.0),
                            hdr_r.center().1,
                            10.0,
                            s,
                            pal.ph,
                            turn.thinking_expanded,
                        );
                        ui.text_line(
                            FontFace::UiRegular,
                            FONT_META,
                            hdr_r.x + px(21.0),
                            baseline_center(hdr_r.y, hdr_r.h, meta_fs),
                            hdr_r.w - px(26.0),
                            pal.ph,
                            &lbl,
                        );
                        ui.hit(hdr_r, tgt);
                    }
                    cursor_y += px(26.0);

                    if turn.thinking_expanded {
                        let guide_start = cursor_y;
                        let think_lh = px(18.5);
                        let wrapped = wrap_text(&clean_think, col_w - px(22.0), |seg| {
                            ui.text.measure(FontFace::UiRegular, meta_fs, seg)
                        });
                        let think_max_w = (col_w - px(16.0)).max(0.0);
                        for line in wrapped.iter().take(40) {
                            if visible(cursor_y, think_lh) {
                                let lw = ui.text.measure(FontFace::UiRegular, meta_fs, line);
                                sel.record(
                                    ui.dl,
                                    Rect::new(
                                        col_x + px(16.0),
                                        cursor_y,
                                        lw.min(think_max_w),
                                        think_lh,
                                    ),
                                    FontFace::UiRegular,
                                    meta_fs,
                                    line.clone(),
                                );
                                ui.text_line(
                                    FontFace::UiRegular,
                                    FONT_META,
                                    col_x + px(16.0),
                                    cursor_y + px(13.0),
                                    col_w - px(20.0),
                                    pal.mut_fg,
                                    line,
                                );
                            }
                            cursor_y += think_lh;
                        }
                        let guide_h = (cursor_y - guide_start - px(3.0)).max(0.0);
                        if guide_h > 0.0 && visible(guide_start, guide_h) {
                            ui.dl.rect(
                                col_x + px(6.0),
                                guide_start,
                                px(1.5).max(1.0),
                                guide_h,
                                R_NONE,
                                pal.bdr,
                            );
                        }
                        cursor_y += px(8.0);
                    }
                }

                // Borderless inline tool disclosure (zero 740px form-input box!)
                if !turn.tools.is_empty() {
                    let lbl = if turn.tools.len() == 1 {
                        "1 tool step".to_owned()
                    } else {
                        format!("{} tool steps", turn.tools.len())
                    };
                    let pill_w =
                        (ui.text.measure(FontFace::UiRegular, meta_fs, &lbl) + px(34.0))
                            .min(col_w);
                    let hdr_r = Rect::new(col_x, cursor_y, pill_w, px(24.0));
                    if visible(hdr_r.y, hdr_r.h) {
                        let tgt = HitTarget::ToggleTools(ti);
                        let hovered = ui.is_hovered(&tgt);
                        if hovered || turn.tools_expanded {
                            ui.dl.fill_rect(
                                hdr_r,
                                px(R_SM),
                                if hovered { pal.hov } else { pal.sec },
                            );
                        }
                        draw_chevron_icon(
                            ui.text,
                            ui.dl,
                            hdr_r.x + px(10.0),
                            hdr_r.center().1,
                            10.0,
                            s,
                            pal.mut_fg,
                            turn.tools_expanded,
                        );
                        ui.text_line(
                            FontFace::UiRegular,
                            FONT_META,
                            hdr_r.x + px(21.0),
                            baseline_center(hdr_r.y, hdr_r.h, meta_fs),
                            hdr_r.w - px(26.0),
                            pal.mut_fg,
                            &lbl,
                        );
                        ui.hit(hdr_r, tgt);
                    }
                    cursor_y += px(28.0);

                    if turn.tools_expanded {
                        let guide_start = cursor_y;
                        for (si, step) in turn.tools.iter().enumerate() {
                            let sr = Rect::new(
                                col_x + px(14.0),
                                cursor_y,
                                col_w - px(14.0),
                                px(22.0),
                            );
                            if visible(sr.y, sr.h) {
                                let line = format!("{}  {}", step.name, step.target);
                                ui.text_elided(
                                    FontFace::Mono,
                                    FONT_MICRO,
                                    sr.x + px(4.0),
                                    baseline_center(sr.y, sr.h, micro_fs),
                                    sr.w - px(60.0),
                                    pal.mut_fg,
                                    &line,
                                );
                                if !step.output.is_empty() {
                                    let ob = Rect::new(
                                        sr.right() - px(48.0),
                                        sr.y + px(2.0),
                                        px(44.0),
                                        px(18.0),
                                    );
                                    let otgt = HitTarget::ToggleToolOutput(ti, si);
                                    if ui.is_hovered(&otgt) {
                                        ui.dl.fill_rect(ob, px(R_SM), pal.hov);
                                    }
                                    ui.text_line(
                                        FontFace::UiRegular,
                                        FONT_MICRO,
                                        ob.x + px(5.0),
                                        baseline_center(ob.y, ob.h, micro_fs),
                                        px(38.0),
                                        pal.mut_fg,
                                        if step.expanded { "Hide" } else { "Output" },
                                    );
                                    ui.hit(ob, otgt);
                                }
                            }
                            cursor_y += px(23.0);

                            if step.expanded && !step.output.is_empty() {
                                let out_lines: Vec<&str> = step.output.lines().take(12).collect();
                                let oh = (out_lines.len() as f32) * code_lh + px(12.0);
                                let out_box = Rect::new(
                                    col_x + px(16.0),
                                    cursor_y,
                                    col_w - px(16.0),
                                    oh,
                                );
                                if visible(out_box.y, out_box.h) {
                                    ui.card(out_box, px(R_SM), pal.sec, pal.bdr);
                                    let mut oy = out_box.y + px(15.0);
                                    for ol in out_lines {
                                        ui.text_elided(
                                            FontFace::Mono,
                                            FONT_MICRO,
                                            out_box.x + px(8.0),
                                            oy,
                                            out_box.w - px(24.0),
                                            pal.mut_fg,
                                            ol,
                                        );
                                        oy += code_lh;
                                    }
                                }
                                cursor_y += oh + px(6.0);
                            }
                        }
                        let guide_h = (cursor_y - guide_start - px(4.0)).max(0.0);
                        if guide_h > 0.0 && visible(guide_start, guide_h) {
                            ui.dl.rect(
                                col_x + px(6.0),
                                guide_start,
                                px(1.5).max(1.0),
                                guide_h,
                                R_NONE,
                                pal.bdr,
                            );
                        }
                        cursor_y += px(8.0);
                    }
                }

                // Rich styled Markdown blocks (inline code pills + bold + italic quotes + syntax-highlighted blocks)
                if !turn.text.is_empty() {
                    let draw_wrapped_spans = |ui: &mut Ui<'_, HitTarget>,
                                              sel: &mut SelTracker,
                                              spans: &[StyledSpan],
                                              x_off: f32,
                                              wrap_w: f32,
                                              style: SpanStyleCtx,
                                              bullet: bool,
                                              quote_bar: bool,
                                              cy: &mut f32| {
                        let wrapped = wrap_styled_spans(spans, wrap_w, |seg, st| {
                            measure_styled_span(ui.text, seg, st, style, s)
                        });
                        if quote_bar {
                            let qh = (wrapped.len().max(1) as f32) * line_h;
                            if visible(*cy, qh) {
                                ui.dl.rect(
                                    col_x + px(2.0),
                                    *cy + px(2.0),
                                    px(2.0),
                                    (qh - px(4.0)).max(px(8.0)),
                                    px(1.0),
                                    pal.bdr,
                                );
                            }
                        }
                        let lx = col_x + x_off;
                        let max_line_w = (col_w - x_off).max(0.0);
                        for (li, line) in wrapped.iter().enumerate() {
                            if visible(*cy, line_h) {
                                if bullet && li == 0 {
                                    ui.dl.rect(
                                        col_x + px(5.0),
                                        *cy + px(9.5),
                                        px(4.0),
                                        px(4.0),
                                        px(2.0),
                                        pal.mut_fg,
                                    );
                                }
                                let lw: f32 = line
                                    .iter()
                                    .map(|sp| {
                                        measure_styled_span(ui.text, &sp.text, sp.style, style, s)
                                    })
                                    .sum();
                                let plain: String =
                                    line.iter().map(|sp| sp.text.as_str()).collect();
                                sel.record(
                                    ui.dl,
                                    Rect::new(lx, *cy, lw.min(max_line_w), line_h),
                                    style.base_face,
                                    body_fs,
                                    plain,
                                );
                                draw_styled_spans_line(
                                    ui,
                                    lx,
                                    *cy + px(15.0),
                                    max_line_w,
                                    line,
                                    style,
                                );
                            }
                            *cy += line_h;
                        }
                    };
                    let clean_md = sanitize_display_text(&turn.text);
                    let blocks = parse_markdown(&clean_md);
                    for blk in blocks {
                        match blk {
                            MdBlock::Heading { text: heading, .. } => {
                                cursor_y += px(6.0);
                                if visible(cursor_y, px(26.0)) {
                                    let hw = ui.text.measure(
                                        FontFace::UiSemiBold,
                                        heading_fs,
                                        &heading,
                                    );
                                    sel.record(
                                        ui.dl,
                                        Rect::new(
                                            col_x,
                                            cursor_y,
                                            hw.min(col_w),
                                            px(24.0),
                                        ),
                                        FontFace::UiSemiBold,
                                        heading_fs,
                                        heading.clone(),
                                    );
                                    ui.text_elided(
                                        FontFace::UiSemiBold,
                                        heading_logical,
                                        col_x,
                                        cursor_y + px(17.0),
                                        col_w,
                                        pal.fg,
                                        &heading,
                                    );
                                }
                                cursor_y += px(28.0);
                            }
                            MdBlock::Paragraph { spans } => {
                                draw_wrapped_spans(
                                    ui,
                                    &mut sel,
                                    &spans,
                                    0.0,
                                    col_w,
                                    SpanStyleCtx {
                                        base_face: FontFace::UiRegular,
                                        body_fs,
                                        code_fs: inline_code_fs,
                                        base_color: pal.fg,
                                    },
                                    false,
                                    false,
                                    &mut cursor_y,
                                );
                                cursor_y += px(10.0);
                            }
                            MdBlock::Quote { spans } => {
                                draw_wrapped_spans(
                                    ui,
                                    &mut sel,
                                    &spans,
                                    px(14.0),
                                    col_w - px(16.0),
                                    SpanStyleCtx {
                                        base_face: FontFace::UiItalic,
                                        body_fs,
                                        code_fs: inline_code_fs,
                                        base_color: pal.mut_fg,
                                    },
                                    false,
                                    true,
                                    &mut cursor_y,
                                );
                                cursor_y += px(10.0);
                            }
                            MdBlock::ListItem { spans, .. } => {
                                draw_wrapped_spans(
                                    ui,
                                    &mut sel,
                                    &spans,
                                    px(18.0),
                                    col_w - px(20.0),
                                    SpanStyleCtx {
                                        base_face: FontFace::UiRegular,
                                        body_fs,
                                        code_fs: inline_code_fs,
                                        base_color: pal.fg,
                                    },
                                    true,
                                    false,
                                    &mut cursor_y,
                                );
                                cursor_y += px(5.5);
                            }
                            MdBlock::CodeBlock { lang, raw, lines } => {
                                let box_h = px(28.0)
                                    + (lines.len().max(1) as f32) * code_lh
                                    + px(12.0);
                                let code_box = Rect::new(col_x, cursor_y, col_w, box_h);
                                if visible(code_box.y, code_box.h) {
                                    ui.card(code_box, px(R_MD), pal.sec, pal.bdr);
                                    ui.dl.rect(
                                        code_box.x,
                                        code_box.y + px(25.0),
                                        code_box.w,
                                        bdr,
                                        R_NONE,
                                        pal.bdr,
                                    );
                                    ui.text_line(
                                        FontFace::Mono,
                                        FONT_MICRO,
                                        code_box.x + px(12.0),
                                        code_box.y + px(16.0),
                                        code_box.w - px(72.0),
                                        pal.mut_fg,
                                        if lang.is_empty() { "code" } else { &lang },
                                    );
                                    let cp_r = Rect::new(
                                        code_box.right() - px(50.0),
                                        code_box.y + px(3.0),
                                        px(44.0),
                                        px(19.0),
                                    );
                                    let cp_tgt = HitTarget::CopyCode(raw);
                                    let hovered = ui.is_hovered(&cp_tgt);
                                    if hovered {
                                        ui.dl.fill_rect(cp_r, px(R_SM), pal.hov);
                                    }
                                    ui.text_line(
                                        FontFace::UiRegular,
                                        FONT_MICRO,
                                        cp_r.x + px(8.0),
                                        baseline_center(cp_r.y, cp_r.h, micro_fs),
                                        px(32.0),
                                        if hovered { pal.fg } else { pal.mut_fg },
                                        "Copy",
                                    );
                                    ui.hit(cp_r, cp_tgt);
                                    let mut cy = code_box.y + px(42.0);
                                    let code_inner_w = (code_box.w - px(24.0)).max(0.0);
                                    for code_line in &lines {
                                        let plain_code: String =
                                            code_line.iter().map(|sp| sp.text.as_str()).collect();
                                        let cw =
                                            ui.text.measure(FontFace::Mono, meta_fs, &plain_code);
                                        sel.record(
                                            ui.dl,
                                            Rect::new(
                                                code_box.x + px(12.0),
                                                cy - px(13.0),
                                                cw.min(code_inner_w),
                                                px(18.0),
                                            ),
                                            FontFace::Mono,
                                            meta_fs,
                                            plain_code,
                                        );
                                        let mut cx = code_box.x + px(12.0);
                                        for sp in code_line {
                                            let col = code_span_color(sp.style, &pal);
                                            let adv = ui.text_line(
                                                FontFace::Mono,
                                                FONT_META,
                                                cx,
                                                cy,
                                                (code_box.right() - px(12.0) - cx).max(0.0),
                                                col,
                                                &sp.text,
                                            );
                                            cx += adv;
                                        }
                                        cy += code_lh;
                                    }
                                }
                                cursor_y += box_h + px(12.0);
                            }
                        }
                    }
                }

                // Live Interactive Approval Card (full 1px semantic border + subtle tint)
                if let Some(ap) = &turn.approval {
                    let card_h = if ap.resolved.is_some() {
                        px(58.0)
                    } else {
                        px(104.0)
                    };
                    let card = Rect::new(col_x, cursor_y, col_w, card_h);
                    if visible(card.y, card.h) {
                        let (bdr_col, fill_col, title_txt) = match ap.resolved {
                            None => (pal.warn, pal.warn.alpha(0.095), "Approval required"),
                            Some(true) => (pal.bdr, pal.ok.alpha(0.09), "Approved"),
                            Some(false) => (pal.bdr, pal.err.alpha(0.09), "Denied"),
                        };
                        ui.card(card, px(R_MD), fill_col, bdr_col);
                        let kind_lbl = match ap.kind {
                            ApprovalKind::ShellCommand => "Shell",
                            ApprovalKind::FileEdit => "File Edit",
                            ApprovalKind::Permission => "Permission",
                            ApprovalKind::UserQuestion => "Question",
                        };
                        ui.text_line(
                            FontFace::UiSemiBold,
                            FONT_META,
                            card.x + px(12.0),
                            card.y + px(18.0),
                            card.w - px(24.0),
                            bdr_col,
                            &format!("{title_txt} · {kind_lbl} · {}", ap.summary),
                        );
                        let detail_box = Rect::new(
                            card.x + px(12.0),
                            card.y + px(26.0),
                            card.w - px(24.0),
                            px(26.0),
                        );
                        ui.card(detail_box, px(R_SM), pal.bg, pal.bdr);
                        ui.text_elided(
                            FontFace::Mono,
                            FONT_META,
                            detail_box.x + px(8.0),
                            baseline_center(detail_box.y, detail_box.h, meta_fs),
                            detail_box.w - px(16.0),
                            pal.fg,
                            &ap.detail,
                        );
                        if ap.resolved.is_none() {
                            let by = card.y + px(62.0);
                            if ap.kind == ApprovalKind::UserQuestion {
                                ui.text_line(
                                    FontFace::UiRegular,
                                    FONT_META,
                                    card.x + px(12.0),
                                    baseline_center(by, px(28.0), meta_fs),
                                    card.w - px(116.0),
                                    pal.mut_fg,
                                    "Type your answer in the composer below and press Enter",
                                );
                                let b3 = Rect::new(
                                    card.right() - px(92.0),
                                    by,
                                    px(80.0),
                                    px(28.0),
                                );
                                ui.card(b3, px(R_SM), pal.bg, pal.err);
                                ui.text_line(
                                    FontFace::UiRegular,
                                    FONT_META,
                                    b3.x + px(10.0),
                                    baseline_center(b3.y, b3.h, meta_fs),
                                    px(64.0),
                                    pal.err,
                                    "Cancel [n]",
                                );
                                ui.hit(
                                    b3,
                                    HitTarget::DenyApproval(
                                        active_tid.to_owned(),
                                        ap.req_id.clone(),
                                    ),
                                );
                            } else {
                                let b1 = Rect::new(
                                    card.x + px(12.0),
                                    by,
                                    px(96.0),
                                    px(28.0),
                                );
                                let b2 = Rect::new(
                                    card.x + px(116.0),
                                    by,
                                    px(96.0),
                                    px(28.0),
                                );
                                let b3 = Rect::new(
                                    card.x + px(220.0),
                                    by,
                                    px(80.0),
                                    px(28.0),
                                );
                                ui.dl.fill_rect(b1, px(R_SM), pal.ok);
                                ui.text_line(
                                    FontFace::UiSemiBold,
                                    FONT_META,
                                    b1.x + px(12.0),
                                    baseline_center(b1.y, b1.h, meta_fs),
                                    px(80.0),
                                    pal.acc_fg,
                                    "Approve [y]",
                                );
                                ui.card(b2, px(R_SM), pal.bg, pal.bdr);
                                ui.text_line(
                                    FontFace::UiRegular,
                                    FONT_META,
                                    b2.x + px(12.0),
                                    baseline_center(b2.y, b2.h, meta_fs),
                                    px(80.0),
                                    pal.fg,
                                    "Session [a]",
                                );
                                ui.card(b3, px(R_SM), pal.bg, pal.err);
                                ui.text_line(
                                    FontFace::UiRegular,
                                    FONT_META,
                                    b3.x + px(14.0),
                                    baseline_center(b3.y, b3.h, meta_fs),
                                    px(64.0),
                                    pal.err,
                                    "Deny [n]",
                                );

                                ui.hit(
                                    b1,
                                    HitTarget::ApproveOnce(
                                        active_tid.to_owned(),
                                        ap.req_id.clone(),
                                    ),
                                );
                                ui.hit(
                                    b2,
                                    HitTarget::ApproveSession(
                                        active_tid.to_owned(),
                                        ap.req_id.clone(),
                                    ),
                                );
                                ui.hit(
                                    b3,
                                    HitTarget::DenyApproval(
                                        active_tid.to_owned(),
                                        ap.req_id.clone(),
                                    ),
                                );
                            }
                        }
                    }
                    cursor_y += card_h + px(12.0);
                }

                // Whisper-quiet hairline checkpoint strip (NO heavy box; only shown when files changed)
                if let Some(cp) = &turn.checkpoint
                    && cp.files_changed > 0
                {
                    let row_h = px(26.0);
                    if visible(cursor_y, row_h) {
                        ui.dl.rect(col_x, cursor_y, col_w, bdr, R_NONE, pal.bdr);
                        let base_y = baseline_center(cursor_y + px(2.0), row_h, micro_fs);
                        let mut mx = col_x;
                        let turn_lbl = format!("Turn {}  ", cp.turn_number);
                        mx += ui.text_line(
                            FontFace::UiRegular,
                            FONT_MICRO,
                            mx,
                            base_y,
                            px(80.0),
                            pal.ph,
                            &turn_lbl,
                        );
                        let add_lbl = format!("+{} ", cp.additions);
                        mx += ui.text_line(
                            FontFace::Mono,
                            FONT_MICRO,
                            mx,
                            base_y,
                            px(80.0),
                            pal.ok,
                            &add_lbl,
                        );
                        let del_lbl = format!("-{}  ", cp.deletions);
                        mx += ui.text_line(
                            FontFace::Mono,
                            FONT_MICRO,
                            mx,
                            base_y,
                            px(80.0),
                            pal.err,
                            &del_lbl,
                        );
                        let files_lbl = format!("{} files", cp.files_changed);
                        ui.text_line(
                            FontFace::Mono,
                            FONT_MICRO,
                            mx,
                            base_y,
                            px(120.0),
                            pal.ph,
                            &files_lbl,
                        );

                        let mut actions =
                            Rect::new(col_x, cursor_y + px(3.0), col_w, px(22.0));
                        let rw = actions.cut_right(px(52.0));
                        actions.cut_right(px(6.0));
                        let fk = actions.cut_right(px(38.0));
                        actions.cut_right(px(6.0));
                        let vd = actions.cut_right(px(60.0));

                        if ui.is_hovered(&HitTarget::ToggleDiff) {
                            ui.dl.fill_rect(vd, px(R_SM), pal.hov);
                        }
                        let fk_tgt = HitTarget::ForkThread(Some(cp.turn_number));
                        if ui.is_hovered(&fk_tgt) {
                            ui.dl.fill_rect(fk, px(R_SM), pal.hov);
                        }
                        if ui.is_hovered(&HitTarget::RewindLatest) {
                            ui.dl.fill_rect(rw, px(R_SM), pal.hov);
                        }
                        ui.text_line(
                            FontFace::UiRegular,
                            FONT_MICRO,
                            vd.x + px(4.0),
                            base_y,
                            px(56.0),
                            pal.mut_fg,
                            "View diff",
                        );
                        ui.text_line(
                            FontFace::UiRegular,
                            FONT_MICRO,
                            fk.x + px(6.0),
                            base_y,
                            px(30.0),
                            pal.mut_fg,
                            "Fork",
                        );
                        ui.text_line(
                            FontFace::UiRegular,
                            FONT_MICRO,
                            rw.x + px(6.0),
                            base_y,
                            px(46.0),
                            pal.mut_fg,
                            "Rewind",
                        );
                        ui.hit(vd, HitTarget::ToggleDiff);
                        ui.hit(fk, fk_tgt);
                        ui.hit(rw, HitTarget::RewindLatest);
                    }
                    cursor_y += row_h + px(6.0);
                }

                cursor_y += px(22.0);
            }
        });

        self.selectable_lines = sel.lines;
        let total_h = (cursor_y - start_y).max(0.0);
        let max_scroll = (total_h + px(32.0) - area.h).max(0.0);
        let next_scroll = {
            let t = self.active_thread_mut();
            if t.sticky_bottom {
                t.scroll_y = max_scroll;
            } else {
                t.scroll_y = t.scroll_y.clamp(0.0, max_scroll);
            }
            t.scroll_y
        };

        if let Some(sb) = ScrollbarGeom::compute(
            area.right() - px(8.0),
            area.y + px(4.0),
            px(4.0),
            area.h - px(8.0),
            total_h + px(32.0),
            next_scroll,
            px(24.0),
        ) {
            ui.dl.fill_rect(sb.thumb, px(2.0), pal.bdr);
        }
    }
}

/// Strips non-BMP color-emoji codepoints and variation selectors that monochrome vector font
/// fallbacks would otherwise render as tofu boxes.
fn sanitize_display_text(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    for ch in raw.chars() {
        let cp = ch as u32;
        if cp >= 0x1F000 || cp == 0xFE0F || cp == 0xFE0E || cp == 0x200D {
            continue;
        }
        out.push(ch);
    }
    out
}

pub(super) fn word_bounds_x(
    ln: &SelectableLine,
    click_x: f32,
    text_engine: &mut TextEngine,
) -> (f32, f32) {
    if ln.text.is_empty() {
        return (ln.x_left, ln.x_right);
    }
    let rel_x = (click_x - ln.x_left).max(0.0);
    let mut off = text_engine.hit_test_x(ln.face, ln.font_px, &ln.text, rel_x);
    if off >= ln.text.len() {
        off = ln
            .text
            .char_indices()
            .next_back()
            .map_or(0, |(idx, _)| idx);
    }
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.');
    let Some(ch) = ln.text[off..].chars().next() else {
        return (ln.x_left, ln.x_right);
    };
    let (anchor_off, anchor_len, target_word) = if !is_word(ch)
        && let Some((prev_idx, prev_ch)) = ln.text[..off].char_indices().next_back()
        && is_word(prev_ch)
    {
        (prev_idx, prev_ch.len_utf8(), true)
    } else {
        (off, ch.len_utf8(), is_word(ch))
    };

    let start_byte = ln.text[..anchor_off]
        .char_indices()
        .rev()
        .take_while(|&(_, c)| is_word(c) == target_word)
        .last()
        .map_or(anchor_off, |(idx, _)| idx);

    let after_anchor = anchor_off + anchor_len;
    let end_byte = ln.text[after_anchor..]
        .char_indices()
        .find(|&(_, c)| is_word(c) != target_word)
        .map_or(ln.text.len(), |(rel_idx, _)| after_anchor + rel_idx);

    let x0 = ln.x_left + text_engine.measure(ln.face, ln.font_px, &ln.text[..start_byte]);
    let x1 = ln.x_left + text_engine.measure(ln.face, ln.font_px, &ln.text[..end_byte]);
    (x0, x1)
}

pub(super) fn code_span_color(style: SpanStyle, pal: &Palette) -> Color {
    match style {
        SpanStyle::Keyword => pal.acc,
        SpanStyle::TypeName => pal.info,
        SpanStyle::StringLit => pal.ok,
        SpanStyle::Comment => pal.ph,
        SpanStyle::Number => pal.warn,
        SpanStyle::Macro => Color::hex(0xb894ff),
        SpanStyle::Property => Color::hex(0x5ed4c8),
        _ => pal.fg,
    }
}

fn measure_styled_span(
    text: &mut TextEngine,
    seg: &str,
    span_style: SpanStyle,
    ctx: SpanStyleCtx,
    scale: f32,
) -> f32 {
    match span_style {
        SpanStyle::Bold => text.measure(FontFace::UiSemiBold, ctx.body_fs, seg),
        SpanStyle::CodeInline => text.measure(FontFace::Mono, ctx.code_fs, seg) + 12.0 * scale,
        _ => text.measure(ctx.base_face, ctx.body_fs, seg),
    }
}

fn draw_styled_spans_line(
    ui: &mut Ui<'_, HitTarget>,
    x: f32,
    baseline_y: f32,
    max_w: f32,
    spans: &[StyledSpan],
    style: SpanStyleCtx,
) {
    let mut cx = x;
    let right_limit = x + max_w;
    let s = ui.scale;
    let px = |v: f32| v * s;
    let fg = ui.pal.fg;
    let sec = ui.pal.sec;
    let bdr = ui.pal.bdr;
    for sp in spans {
        let rem = (right_limit - cx).max(0.0);
        if rem <= 1.0 {
            break;
        }
        match sp.style {
            SpanStyle::Bold => {
                cx += ui.text.draw_line(
                    ui.dl,
                    FontFace::UiSemiBold,
                    style.body_fs,
                    cx,
                    baseline_y,
                    rem,
                    fg,
                    &sp.text,
                );
            }
            SpanStyle::CodeInline => {
                let tw = ui.text.measure(FontFace::Mono, style.code_fs, &sp.text);
                let pad_x = px(5.0);
                let pill_w = (tw + pad_x * 2.0).min(rem);
                let pill = Rect::new(
                    cx + px(1.0),
                    baseline_y - px(13.0),
                    (pill_w - px(2.0)).max(px(4.0)),
                    px(18.0),
                );
                ui.card(pill, px(R_SM), sec, bdr);
                ui.text.draw_elided(
                    ui.dl,
                    FontFace::Mono,
                    style.code_fs,
                    cx + pad_x,
                    baseline_y - px(0.5),
                    (pill_w - pad_x * 2.0).max(0.0),
                    fg,
                    &sp.text,
                );
                cx += pill_w + px(2.0);
            }
            _ => {
                cx += ui.text.draw_line(
                    ui.dl,
                    style.base_face,
                    style.body_fs,
                    cx,
                    baseline_y,
                    rem,
                    style.base_color,
                    &sp.text,
                );
            }
        }
    }
}
