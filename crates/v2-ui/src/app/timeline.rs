//! Editorial structured SDK timeline, thinking/tool disclosures, code fences, and selection.

use super::*;

impl App {
    pub(super) fn draw_timeline(
        &mut self,
        dl: &mut DrawList,
        text: &mut TextEngine,
        pal: &Palette,
        rect: [f32; 4],
        s: f32,
        bdr: f32,
    ) {
        let area = Rect::from(rect);
        self.timeline_rect = rect;
        self.selectable_lines.clear();
        let scroll_y = self.active_thread().scroll_y;
        let active_sel = self.normalized_timeline_selection();
        let visible = |y: f32, h: f32| y + h >= area.y && y <= area.bottom();

        // Centered ~74ch editorial reading column
        let col_w = (area.w - 56.0 * s).min(MAX_TIMELINE_W * s).max(180.0 * s);
        let col_x = area.x + (area.w - col_w) * 0.5;
        let body_fs = (FONT_BODY + 0.5) * s;
        let inline_code_fs = FONT_META * s;
        let line_h = 22.5 * s;
        let code_lh = 18.5 * s;

        let turns = self.active_thread().turns.clone();
        let active_tid = self.active_thread().id.clone();
        let mut cursor_y = area.y + 24.0 * s - scroll_y;
        let start_y = cursor_y;

        let paint_sel = |dl: &mut DrawList,
                         sel_lines: &mut Vec<SelectableLine>,
                         y_top: f32,
                         y_bot: f32,
                         x_l: f32,
                         x_r: f32,
                         line_txt: String| {
            let cy_top = y_top + scroll_y;
            let cy_bot = y_bot + scroll_y;
            if let Some((sx, sy, ex, ey)) = active_sel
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
                        (y_bot - y_top).max(12.0 * s),
                        2.0 * s,
                        pal.info.alpha(0.24),
                    );
                }
            }
            sel_lines.push(SelectableLine {
                content_y_top: cy_top,
                content_y_bot: cy_bot,
                x_left: x_l,
                x_right: x_r,
                text: line_txt,
            });
        };

        dl.with_clip(area, |dl| {
            for (ti, turn) in turns.iter().enumerate() {
                if turn.is_user {
                    let clean = sanitize_display_text(&turn.text);
                    let max_bubble_w = (col_w * 0.78).max(120.0 * s);
                    let pad_x = 15.0 * s;
                    let pad_y = 10.0 * s;
                    let wrapped = wrap_text(&clean, max_bubble_w - pad_x * 2.0, |seg| {
                        text.measure(FontFace::UiRegular, body_fs, seg)
                    });
                    let max_line_w = wrapped
                        .iter()
                        .map(|l| text.measure(FontFace::UiRegular, body_fs, l))
                        .fold(0.0f32, f32::max);
                    let bubble_w = (max_line_w + pad_x * 2.0).clamp(72.0 * s, max_bubble_w);
                    let bubble_h = pad_y * 2.0 + (wrapped.len().max(1) as f32) * line_h - 4.0 * s;
                    let bubble = Rect::new(col_x + col_w - bubble_w, cursor_y, bubble_w, bubble_h);

                    if visible(bubble.y, bubble.h) {
                        dl.rect_sides(
                            bubble,
                            (R_MD + 4.0) * s,
                            pal.sec,
                            bdr,
                            pal.bdr,
                            Sides::ALL,
                        );
                        let mut ly = bubble.y + pad_y + 13.5 * s;
                        for line in &wrapped {
                            let lw = text.measure(FontFace::UiRegular, body_fs, line);
                            paint_sel(
                                dl,
                                &mut self.selectable_lines,
                                ly - 14.0 * s,
                                ly + 5.0 * s,
                                bubble.x + pad_x,
                                (bubble.x + pad_x + lw).min(bubble.right() - pad_x),
                                line.clone(),
                            );
                            text.draw_line(
                                dl,
                                FontFace::UiRegular,
                                body_fs,
                                bubble.x + pad_x,
                                ly,
                                bubble.w - pad_x * 2.0,
                                pal.fg,
                                line,
                            );
                            ly += line_h;
                        }
                    }
                    cursor_y += bubble_h + 22.0 * s;
                    continue;
                }

                // Assistant header: quiet dot + account name + subtle model tag
                let acct_name = self
                    .account_by_id(&turn.account_id)
                    .map(|a| a.display_name.clone())
                    .unwrap_or_else(|| turn.account_id.clone());
                let acct_col = self
                    .account_by_id(&turn.account_id)
                    .map(|a| Color(a.accent_rgba))
                    .unwrap_or(pal.acc);
                if visible(cursor_y, 24.0 * s) {
                    dl.rect(
                        col_x,
                        cursor_y + 5.0 * s,
                        6.0 * s,
                        6.0 * s,
                        3.0 * s,
                        acct_col,
                    );
                    let adv = text.draw_line(
                        dl,
                        FontFace::UiSemiBold,
                        FONT_META * s,
                        col_x + 13.0 * s,
                        cursor_y + 12.0 * s,
                        col_w * 0.6,
                        pal.fg,
                        &acct_name,
                    );
                    if let Some(ref mdl) = turn.model {
                        let short_m = mdl.rsplit('/').next().unwrap_or(mdl);
                        text.draw_elided(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            col_x + 21.0 * s + adv,
                            cursor_y + 12.0 * s,
                            (col_w - adv - 76.0 * s).max(0.0),
                            pal.ph,
                            short_m,
                        );
                    }
                    if !turn.text.is_empty() {
                        let cp_r = Rect::new(
                            col_x + col_w - 40.0 * s,
                            cursor_y - 1.0 * s,
                            40.0 * s,
                            19.0 * s,
                        );
                        let cp_tgt = HitTarget::CopyTurn(ti);
                        let hovered = self.is_hovered(&cp_tgt);
                        if hovered {
                            dl.fill_rect(cp_r, R_SM * s, pal.hov);
                        }
                        text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            FONT_MICRO * s,
                            cp_r.x + 6.0 * s,
                            baseline_center(cp_r.y, cp_r.h, FONT_MICRO * s),
                            32.0 * s,
                            if hovered { pal.fg } else { pal.ph },
                            "Copy",
                        );
                        self.hits.push_clipped(cp_r, area, cp_tgt);
                    }
                }
                cursor_y += 24.0 * s;

                // Whisper-quiet collapsible Thinking / Reasoning disclosure
                if !turn.thinking.is_empty() {
                    let clean_think = sanitize_display_text(&turn.thinking);
                    let words = clean_think.split_whitespace().count();
                    let lbl = format!("Thought · {words} words");
                    let pill_w =
                        (text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 34.0 * s)
                            .min(col_w);
                    let hdr_r = Rect::new(col_x, cursor_y, pill_w, 23.0 * s);
                    if visible(hdr_r.y, hdr_r.h) {
                        let tgt = HitTarget::ToggleThinking(ti);
                        let hovered = self.is_hovered(&tgt);
                        if hovered || turn.thinking_expanded {
                            dl.fill_rect(hdr_r, R_SM * s, if hovered { pal.hov } else { pal.sec });
                        }
                        draw_chevron_icon(
                            text,
                            dl,
                            hdr_r.x + 10.0 * s,
                            hdr_r.center().1,
                            10.0,
                            s,
                            pal.ph,
                            turn.thinking_expanded,
                        );
                        text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            FONT_META * s,
                            hdr_r.x + 21.0 * s,
                            baseline_center(hdr_r.y, hdr_r.h, FONT_META * s),
                            hdr_r.w - 26.0 * s,
                            pal.ph,
                            &lbl,
                        );
                        self.hits.push_clipped(hdr_r, area, tgt);
                    }
                    cursor_y += 26.0 * s;

                    if turn.thinking_expanded {
                        let guide_start = cursor_y;
                        let think_lh = 18.5 * s;
                        let wrapped = wrap_text(&clean_think, col_w - 22.0 * s, |seg| {
                            text.measure(FontFace::UiRegular, FONT_META * s, seg)
                        });
                        for line in wrapped.iter().take(40) {
                            if visible(cursor_y, think_lh) {
                                let lw = text.measure(FontFace::UiRegular, FONT_META * s, line);
                                paint_sel(
                                    dl,
                                    &mut self.selectable_lines,
                                    cursor_y,
                                    cursor_y + think_lh,
                                    col_x + 16.0 * s,
                                    (col_x + 16.0 * s + lw).min(col_x + col_w),
                                    line.clone(),
                                );
                                text.draw_line(
                                    dl,
                                    FontFace::UiRegular,
                                    FONT_META * s,
                                    col_x + 16.0 * s,
                                    cursor_y + 13.0 * s,
                                    col_w - 20.0 * s,
                                    pal.mut_fg,
                                    line,
                                );
                            }
                            cursor_y += think_lh;
                        }
                        let guide_h = (cursor_y - guide_start - 3.0 * s).max(0.0);
                        if guide_h > 0.0 && visible(guide_start, guide_h) {
                            dl.rect(
                                col_x + 6.0 * s,
                                guide_start,
                                (1.5 * s).max(1.0),
                                guide_h,
                                R_NONE,
                                pal.bdr,
                            );
                        }
                        cursor_y += 8.0 * s;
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
                        (text.measure(FontFace::UiRegular, FONT_META * s, &lbl) + 34.0 * s)
                            .min(col_w);
                    let hdr_r = Rect::new(col_x, cursor_y, pill_w, 24.0 * s);
                    if visible(hdr_r.y, hdr_r.h) {
                        let tgt = HitTarget::ToggleTools(ti);
                        let hovered = self.is_hovered(&tgt);
                        if hovered || turn.tools_expanded {
                            dl.fill_rect(hdr_r, R_SM * s, if hovered { pal.hov } else { pal.sec });
                        }
                        draw_chevron_icon(
                            text,
                            dl,
                            hdr_r.x + 10.0 * s,
                            hdr_r.center().1,
                            10.0,
                            s,
                            pal.mut_fg,
                            turn.tools_expanded,
                        );
                        text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            FONT_META * s,
                            hdr_r.x + 21.0 * s,
                            baseline_center(hdr_r.y, hdr_r.h, FONT_META * s),
                            hdr_r.w - 26.0 * s,
                            pal.mut_fg,
                            &lbl,
                        );
                        self.hits.push_clipped(hdr_r, area, tgt);
                    }
                    cursor_y += 28.0 * s;

                    if turn.tools_expanded {
                        let guide_start = cursor_y;
                        for (si, step) in turn.tools.iter().enumerate() {
                            let sr = Rect::new(col_x + 14.0 * s, cursor_y, col_w - 14.0 * s, 22.0 * s);
                            if visible(sr.y, sr.h) {
                                let line = format!("{}  {}", step.name, step.target);
                                text.draw_elided(
                                    dl,
                                    FontFace::Mono,
                                    FONT_MICRO * s,
                                    sr.x + 4.0 * s,
                                    baseline_center(sr.y, sr.h, FONT_MICRO * s),
                                    sr.w - 60.0 * s,
                                    pal.mut_fg,
                                    &line,
                                );
                                if !step.output.is_empty() {
                                    let ob = Rect::new(
                                        sr.right() - 48.0 * s,
                                        sr.y + 2.0 * s,
                                        44.0 * s,
                                        18.0 * s,
                                    );
                                    let otgt = HitTarget::ToggleToolOutput(ti, si);
                                    if self.is_hovered(&otgt) {
                                        dl.fill_rect(ob, R_SM * s, pal.hov);
                                    }
                                    text.draw_line(
                                        dl,
                                        FontFace::UiRegular,
                                        FONT_MICRO * s,
                                        ob.x + 5.0 * s,
                                        baseline_center(ob.y, ob.h, FONT_MICRO * s),
                                        38.0 * s,
                                        pal.mut_fg,
                                        if step.expanded { "Hide" } else { "Output" },
                                    );
                                    self.hits.push_clipped(ob, area, otgt);
                                }
                            }
                            cursor_y += 23.0 * s;

                            if step.expanded && !step.output.is_empty() {
                                let out_lines: Vec<&str> = step.output.lines().take(12).collect();
                                let oh = (out_lines.len() as f32) * code_lh + 12.0 * s;
                                let out_box =
                                    Rect::new(col_x + 16.0 * s, cursor_y, col_w - 16.0 * s, oh);
                                if visible(out_box.y, out_box.h) {
                                    dl.rect_sides(
                                        out_box,
                                        R_SM * s,
                                        pal.sec,
                                        bdr,
                                        pal.bdr,
                                        Sides::ALL,
                                    );
                                    let mut oy = out_box.y + 15.0 * s;
                                    for ol in out_lines {
                                        text.draw_elided(
                                            dl,
                                            FontFace::Mono,
                                            FONT_MICRO * s,
                                            out_box.x + 8.0 * s,
                                            oy,
                                            out_box.w - 24.0 * s,
                                            pal.mut_fg,
                                            ol,
                                        );
                                        oy += code_lh;
                                    }
                                }
                                cursor_y += oh + 6.0 * s;
                            }
                        }
                        let guide_h = (cursor_y - guide_start - 4.0 * s).max(0.0);
                        if guide_h > 0.0 && visible(guide_start, guide_h) {
                            dl.rect(
                                col_x + 6.0 * s,
                                guide_start,
                                (1.5 * s).max(1.0),
                                guide_h,
                                R_NONE,
                                pal.bdr,
                            );
                        }
                        cursor_y += 8.0 * s;
                    }
                }

                // Rich styled Markdown blocks (inline code pills + bold + italic quotes + syntax-highlighted blocks)
                if !turn.text.is_empty() {
                    let draw_wrapped_spans = |dl: &mut DrawList,
                                              text: &mut TextEngine,
                                              sel_lines: &mut Vec<SelectableLine>,
                                              spans: &[StyledSpan],
                                              x_off: f32,
                                              wrap_w: f32,
                                              base_face: FontFace,
                                              base_col: Color,
                                              bullet: bool,
                                              quote_bar: bool,
                                              cy: &mut f32| {
                        let wrapped = wrap_styled_spans(spans, wrap_w, |seg, st| {
                            measure_styled_span(text, seg, st, base_face, body_fs, inline_code_fs, s)
                        });
                        if quote_bar {
                            let qh = (wrapped.len().max(1) as f32) * line_h;
                            if visible(*cy, qh) {
                                dl.rect(
                                    col_x + 2.0 * s,
                                    *cy + 2.0 * s,
                                    2.0 * s,
                                    (qh - 4.0 * s).max(8.0 * s),
                                    1.0 * s,
                                    pal.bdr,
                                );
                            }
                        }
                        let lx = col_x + x_off;
                        for (li, line) in wrapped.iter().enumerate() {
                            if visible(*cy, line_h) {
                                if bullet && li == 0 {
                                    dl.rect(
                                        col_x + 5.0 * s,
                                        *cy + 9.5 * s,
                                        4.0 * s,
                                        4.0 * s,
                                        2.0 * s,
                                        pal.mut_fg,
                                    );
                                }
                                let lw: f32 = line
                                    .iter()
                                    .map(|sp| {
                                        measure_styled_span(
                                            text,
                                            &sp.text,
                                            sp.style,
                                            base_face,
                                            body_fs,
                                            inline_code_fs,
                                            s,
                                        )
                                    })
                                    .sum();
                                let plain: String =
                                    line.iter().map(|sp| sp.text.as_str()).collect();
                                paint_sel(
                                    dl,
                                    sel_lines,
                                    *cy,
                                    *cy + line_h,
                                    lx,
                                    (lx + lw).min(col_x + col_w),
                                    plain,
                                );
                                draw_styled_spans_line(
                                    dl,
                                    text,
                                    pal,
                                    lx,
                                    *cy + 15.0 * s,
                                    col_w - x_off,
                                    line,
                                    base_face,
                                    body_fs,
                                    inline_code_fs,
                                    base_col,
                                    s,
                                    bdr,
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
                                cursor_y += 6.0 * s;
                                if visible(cursor_y, 26.0 * s) {
                                    let hw = text.measure(
                                        FontFace::UiSemiBold,
                                        (FONT_TITLE + 1.0) * s,
                                        &heading,
                                    );
                                    paint_sel(
                                        dl,
                                        &mut self.selectable_lines,
                                        cursor_y,
                                        cursor_y + 24.0 * s,
                                        col_x,
                                        (col_x + hw).min(col_x + col_w),
                                        heading.clone(),
                                    );
                                    text.draw_elided(
                                        dl,
                                        FontFace::UiSemiBold,
                                        (FONT_TITLE + 1.0) * s,
                                        col_x,
                                        cursor_y + 17.0 * s,
                                        col_w,
                                        pal.fg,
                                        &heading,
                                    );
                                }
                                cursor_y += 28.0 * s;
                            }
                            MdBlock::Paragraph { spans } => {
                                draw_wrapped_spans(
                                    dl,
                                    text,
                                    &mut self.selectable_lines,
                                    &spans,
                                    0.0,
                                    col_w,
                                    FontFace::UiRegular,
                                    pal.fg,
                                    false,
                                    false,
                                    &mut cursor_y,
                                );
                                cursor_y += 10.0 * s;
                            }
                            MdBlock::Quote { spans } => {
                                draw_wrapped_spans(
                                    dl,
                                    text,
                                    &mut self.selectable_lines,
                                    &spans,
                                    14.0 * s,
                                    col_w - 16.0 * s,
                                    FontFace::UiItalic,
                                    pal.mut_fg,
                                    false,
                                    true,
                                    &mut cursor_y,
                                );
                                cursor_y += 10.0 * s;
                            }
                            MdBlock::ListItem { spans, .. } => {
                                draw_wrapped_spans(
                                    dl,
                                    text,
                                    &mut self.selectable_lines,
                                    &spans,
                                    18.0 * s,
                                    col_w - 20.0 * s,
                                    FontFace::UiRegular,
                                    pal.fg,
                                    true,
                                    false,
                                    &mut cursor_y,
                                );
                                cursor_y += 5.5 * s;
                            }
                            MdBlock::CodeBlock { lang, raw, lines } => {
                                let box_h =
                                    28.0 * s + (lines.len().max(1) as f32) * code_lh + 12.0 * s;
                                let code_box = Rect::new(col_x, cursor_y, col_w, box_h);
                                if visible(code_box.y, code_box.h) {
                                    dl.rect_sides(
                                        code_box,
                                        R_MD * s,
                                        pal.sec,
                                        bdr,
                                        pal.bdr,
                                        Sides::ALL,
                                    );
                                    dl.rect(
                                        code_box.x,
                                        code_box.y + 25.0 * s,
                                        code_box.w,
                                        bdr,
                                        R_NONE,
                                        pal.bdr,
                                    );
                                    text.draw_line(
                                        dl,
                                        FontFace::Mono,
                                        FONT_MICRO * s,
                                        code_box.x + 12.0 * s,
                                        code_box.y + 16.0 * s,
                                        code_box.w - 72.0 * s,
                                        pal.mut_fg,
                                        if lang.is_empty() { "code" } else { &lang },
                                    );
                                    let cp_r = Rect::new(
                                        code_box.right() - 50.0 * s,
                                        code_box.y + 3.0 * s,
                                        44.0 * s,
                                        19.0 * s,
                                    );
                                    let cp_tgt = HitTarget::CopyCode(raw);
                                    let hovered = self.is_hovered(&cp_tgt);
                                    if hovered {
                                        dl.fill_rect(cp_r, R_SM * s, pal.hov);
                                    }
                                    text.draw_line(
                                        dl,
                                        FontFace::UiRegular,
                                        FONT_MICRO * s,
                                        cp_r.x + 8.0 * s,
                                        baseline_center(cp_r.y, cp_r.h, FONT_MICRO * s),
                                        32.0 * s,
                                        if hovered { pal.fg } else { pal.mut_fg },
                                        "Copy",
                                    );
                                    self.hits.push_clipped(cp_r, area, cp_tgt);
                                    let mut cy = code_box.y + 42.0 * s;
                                    for code_line in &lines {
                                        let plain_code: String =
                                            code_line.iter().map(|sp| sp.text.as_str()).collect();
                                        let cw = text.measure(
                                            FontFace::Mono,
                                            FONT_META * s,
                                            &plain_code,
                                        );
                                        paint_sel(
                                            dl,
                                            &mut self.selectable_lines,
                                            cy - 13.0 * s,
                                            cy + 5.0 * s,
                                            code_box.x + 12.0 * s,
                                            (code_box.x + 12.0 * s + cw)
                                                .min(code_box.right() - 12.0 * s),
                                            plain_code,
                                        );
                                        let mut cx = code_box.x + 12.0 * s;
                                        for sp in code_line {
                                            let col = code_span_color(sp.style, pal);
                                            let adv = text.draw_line(
                                                dl,
                                                FontFace::Mono,
                                                FONT_META * s,
                                                cx,
                                                cy,
                                                (code_box.right() - 12.0 * s - cx).max(0.0),
                                                col,
                                                &sp.text,
                                            );
                                            cx += adv;
                                        }
                                        cy += code_lh;
                                    }
                                }
                                cursor_y += box_h + 12.0 * s;
                            }
                        }
                    }
                }

                // Live Interactive Approval Card (full 1px semantic border + subtle tint)
                if let Some(ap) = &turn.approval {
                    let card_h = if ap.resolved.is_some() { 58.0 * s } else { 104.0 * s };
                    let card = Rect::new(col_x, cursor_y, col_w, card_h);
                    if visible(card.y, card.h) {
                        let (bdr_col, fill_col, title_txt) = match ap.resolved {
                            None => (pal.warn, pal.warn.alpha(0.095), "Approval required"),
                            Some(true) => (pal.bdr, pal.ok.alpha(0.09), "Approved"),
                            Some(false) => (pal.bdr, pal.err.alpha(0.09), "Denied"),
                        };
                        dl.rect_sides(card, R_MD * s, fill_col, bdr, bdr_col, Sides::ALL);
                        let kind_lbl = match ap.kind {
                            ApprovalKind::ShellCommand => "Shell",
                            ApprovalKind::FileEdit => "File Edit",
                            ApprovalKind::Permission => "Permission",
                            ApprovalKind::UserQuestion => "Question",
                        };
                        text.draw_line(
                            dl,
                            FontFace::UiSemiBold,
                            FONT_META * s,
                            card.x + 12.0 * s,
                            card.y + 18.0 * s,
                            card.w - 24.0 * s,
                            bdr_col,
                            &format!("{title_txt} · {kind_lbl} · {}", ap.summary),
                        );
                        let detail_box =
                            Rect::new(card.x + 12.0 * s, card.y + 26.0 * s, card.w - 24.0 * s, 26.0 * s);
                        dl.rect_sides(detail_box, R_SM * s, pal.bg, bdr, pal.bdr, Sides::ALL);
                        text.draw_elided(
                            dl,
                            FontFace::Mono,
                            FONT_META * s,
                            detail_box.x + 8.0 * s,
                            baseline_center(detail_box.y, detail_box.h, FONT_META * s),
                            detail_box.w - 16.0 * s,
                            pal.fg,
                            &ap.detail,
                        );
                        if ap.resolved.is_none() {
                            let by = card.y + 62.0 * s;
                            if ap.kind == ApprovalKind::UserQuestion {
                                text.draw_line(
                                    dl,
                                    FontFace::UiRegular,
                                    FONT_META * s,
                                    card.x + 12.0 * s,
                                    baseline_center(by, 28.0 * s, FONT_META * s),
                                    card.w - 116.0 * s,
                                    pal.mut_fg,
                                    "Type your answer in the composer below and press Enter",
                                );
                                let b3 = Rect::new(card.right() - 92.0 * s, by, 80.0 * s, 28.0 * s);
                                dl.rect_sides(b3, R_SM * s, pal.bg, bdr, pal.err, Sides::ALL);
                                text.draw_line(
                                    dl,
                                    FontFace::UiRegular,
                                    FONT_META * s,
                                    b3.x + 10.0 * s,
                                    baseline_center(b3.y, b3.h, FONT_META * s),
                                    64.0 * s,
                                    pal.err,
                                    "Cancel [n]",
                                );
                                self.hits.push_clipped(
                                    b3,
                                    area,
                                    HitTarget::DenyApproval(active_tid.clone(), ap.req_id.clone()),
                                );
                            } else {
                                let b1 = Rect::new(card.x + 12.0 * s, by, 96.0 * s, 28.0 * s);
                                let b2 = Rect::new(card.x + 116.0 * s, by, 96.0 * s, 28.0 * s);
                                let b3 = Rect::new(card.x + 220.0 * s, by, 80.0 * s, 28.0 * s);
                                dl.fill_rect(b1, R_SM * s, pal.ok);
                                text.draw_line(
                                    dl,
                                    FontFace::UiSemiBold,
                                    FONT_META * s,
                                    b1.x + 12.0 * s,
                                    baseline_center(b1.y, b1.h, FONT_META * s),
                                    80.0 * s,
                                    pal.acc_fg,
                                    "Approve [y]",
                                );
                                dl.rect_sides(b2, R_SM * s, pal.bg, bdr, pal.bdr, Sides::ALL);
                                text.draw_line(
                                    dl,
                                    FontFace::UiRegular,
                                    FONT_META * s,
                                    b2.x + 12.0 * s,
                                    baseline_center(b2.y, b2.h, FONT_META * s),
                                    80.0 * s,
                                    pal.fg,
                                    "Session [a]",
                                );
                                dl.rect_sides(b3, R_SM * s, pal.bg, bdr, pal.err, Sides::ALL);
                                text.draw_line(
                                    dl,
                                    FontFace::UiRegular,
                                    FONT_META * s,
                                    b3.x + 14.0 * s,
                                    baseline_center(b3.y, b3.h, FONT_META * s),
                                    64.0 * s,
                                    pal.err,
                                    "Deny [n]",
                                );

                                self.hits.push_clipped(
                                    b1,
                                    area,
                                    HitTarget::ApproveOnce(active_tid.clone(), ap.req_id.clone()),
                                );
                                self.hits.push_clipped(
                                    b2,
                                    area,
                                    HitTarget::ApproveSession(
                                        active_tid.clone(),
                                        ap.req_id.clone(),
                                    ),
                                );
                                self.hits.push_clipped(
                                    b3,
                                    area,
                                    HitTarget::DenyApproval(active_tid.clone(), ap.req_id.clone()),
                                );
                            }
                        }
                    }
                    cursor_y += card_h + 12.0 * s;
                }

                // Whisper-quiet hairline checkpoint strip (NO heavy box; only shown when files changed)
                if let Some(cp) = &turn.checkpoint
                    && cp.files_changed > 0
                {
                    let row_h = 26.0 * s;
                    if visible(cursor_y, row_h) {
                        dl.rect(col_x, cursor_y, col_w, bdr, R_NONE, pal.bdr);
                        let base_y = baseline_center(cursor_y + 2.0 * s, row_h, FONT_MICRO * s);
                        let mut mx = col_x;
                        let turn_lbl = format!("Turn {}  ", cp.turn_number);
                        mx += text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            FONT_MICRO * s,
                            mx,
                            base_y,
                            80.0 * s,
                            pal.ph,
                            &turn_lbl,
                        );
                        let add_lbl = format!("+{} ", cp.additions);
                        mx += text.draw_line(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            mx,
                            base_y,
                            80.0 * s,
                            pal.ok,
                            &add_lbl,
                        );
                        let del_lbl = format!("-{}  ", cp.deletions);
                        mx += text.draw_line(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            mx,
                            base_y,
                            80.0 * s,
                            pal.err,
                            &del_lbl,
                        );
                        let files_lbl = format!("{} files", cp.files_changed);
                        text.draw_line(
                            dl,
                            FontFace::Mono,
                            FONT_MICRO * s,
                            mx,
                            base_y,
                            120.0 * s,
                            pal.ph,
                            &files_lbl,
                        );

                        let mut actions = Rect::new(col_x, cursor_y + 3.0 * s, col_w, 22.0 * s);
                        let rw = actions.cut_right(52.0 * s);
                        actions.cut_right(6.0 * s);
                        let fk = actions.cut_right(38.0 * s);
                        actions.cut_right(6.0 * s);
                        let vd = actions.cut_right(60.0 * s);

                        if self.is_hovered(&HitTarget::ToggleDiff) {
                            dl.fill_rect(vd, R_SM * s, pal.hov);
                        }
                        let fk_tgt = HitTarget::ForkThread(Some(cp.turn_number));
                        if self.is_hovered(&fk_tgt) {
                            dl.fill_rect(fk, R_SM * s, pal.hov);
                        }
                        if self.is_hovered(&HitTarget::RewindLatest) {
                            dl.fill_rect(rw, R_SM * s, pal.hov);
                        }
                        text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            FONT_MICRO * s,
                            vd.x + 4.0 * s,
                            base_y,
                            56.0 * s,
                            pal.mut_fg,
                            "View diff",
                        );
                        text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            FONT_MICRO * s,
                            fk.x + 6.0 * s,
                            base_y,
                            30.0 * s,
                            pal.mut_fg,
                            "Fork",
                        );
                        text.draw_line(
                            dl,
                            FontFace::UiRegular,
                            FONT_MICRO * s,
                            rw.x + 6.0 * s,
                            base_y,
                            46.0 * s,
                            pal.mut_fg,
                            "Rewind",
                        );
                        self.hits.push_clipped(vd, area, HitTarget::ToggleDiff);
                        self.hits.push_clipped(fk, area, fk_tgt);
                        self.hits.push_clipped(rw, area, HitTarget::RewindLatest);
                    }
                    cursor_y += row_h + 6.0 * s;
                }

                cursor_y += 22.0 * s;
            }

            let total_h = (cursor_y - start_y).max(0.0);
            let max_scroll = (total_h + 32.0 * s - area.h).max(0.0);
            if self.active_thread().sticky_bottom {
                self.active_thread_mut().scroll_y = max_scroll;
            } else {
                let cur = self.active_thread().scroll_y.clamp(0.0, max_scroll);
                self.active_thread_mut().scroll_y = cur;
            }

            if let Some(sb) = ScrollbarGeom::compute(
                area.right() - 8.0 * s,
                area.y + 4.0 * s,
                4.0 * s,
                area.h - 8.0 * s,
                total_h + 32.0 * s,
                self.active_thread().scroll_y,
                24.0 * s,
            ) {
                dl.fill_rect(sb.thumb, 2.0 * s, pal.bdr);
            }
        });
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

pub(super) fn word_bounds_x(ln: &SelectableLine, click_x: f32) -> (f32, f32) {
    let chars: Vec<char> = ln.text.chars().collect();
    if chars.is_empty() {
        return (ln.x_left, ln.x_right);
    }
    let w = (ln.x_right - ln.x_left).max(1.0);
    let frac = ((click_x - ln.x_left) / w).clamp(0.0, 0.999);
    let idx = ((frac * chars.len() as f32).floor() as usize).min(chars.len() - 1);
    let is_word = |c: char| c.is_alphanumeric() || matches!(c, '_' | '-' | '/' | '.');
    let target_word = is_word(chars[idx]);
    let mut start = idx;
    while start > 0 && is_word(chars[start - 1]) == target_word {
        start -= 1;
    }
    let mut end = idx + 1;
    while end < chars.len() && is_word(chars[end]) == target_word {
        end += 1;
    }
    let x0 = ln.x_left + (start as f32 / chars.len() as f32) * w;
    let x1 = ln.x_left + (end as f32 / chars.len() as f32) * w;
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
    style: SpanStyle,
    base_face: FontFace,
    body_fs: f32,
    code_fs: f32,
    s: f32,
) -> f32 {
    match style {
        SpanStyle::Bold => text.measure(FontFace::UiSemiBold, body_fs, seg),
        SpanStyle::CodeInline => text.measure(FontFace::Mono, code_fs, seg) + 12.0 * s,
        _ => text.measure(base_face, body_fs, seg),
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_styled_spans_line(
    dl: &mut DrawList,
    text: &mut TextEngine,
    pal: &Palette,
    x: f32,
    baseline_y: f32,
    max_w: f32,
    spans: &[StyledSpan],
    base_face: FontFace,
    body_fs: f32,
    code_fs: f32,
    base_color: Color,
    s: f32,
    bdr: f32,
) {
    let mut cx = x;
    let right_limit = x + max_w;
    for sp in spans {
        let rem = (right_limit - cx).max(0.0);
        if rem <= 1.0 {
            break;
        }
        match sp.style {
            SpanStyle::Bold => {
                cx += text.draw_line(
                    dl,
                    FontFace::UiSemiBold,
                    body_fs,
                    cx,
                    baseline_y,
                    rem,
                    pal.fg,
                    &sp.text,
                );
            }
            SpanStyle::CodeInline => {
                let tw = text.measure(FontFace::Mono, code_fs, &sp.text);
                let pad_x = 5.0 * s;
                let pill_w = (tw + pad_x * 2.0).min(rem);
                let pill = Rect::new(
                    cx + 1.0 * s,
                    baseline_y - 13.0 * s,
                    (pill_w - 2.0 * s).max(4.0 * s),
                    18.0 * s,
                );
                dl.rect_sides(pill, R_SM * s, pal.sec, bdr, pal.bdr, Sides::ALL);
                text.draw_elided(
                    dl,
                    FontFace::Mono,
                    code_fs,
                    cx + pad_x,
                    baseline_y - 0.5 * s,
                    (pill_w - pad_x * 2.0).max(0.0),
                    pal.fg,
                    &sp.text,
                );
                cx += pill_w + 2.0 * s;
            }
            _ => {
                cx += text.draw_line(
                    dl,
                    base_face,
                    body_fs,
                    cx,
                    baseline_y,
                    rem,
                    base_color,
                    &sp.text,
                );
            }
        }
    }
}
