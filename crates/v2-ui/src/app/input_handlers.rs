//! Pointer, keyboard, multi-click selection, approval, and focus/file-drop handlers.

use super::*;

impl App {
    pub(super) fn normalized_timeline_selection(&self) -> Option<(f32, f32, f32, f32)> {
        let sel = self.timeline_sel.as_ref()?;
        if sel.thread_id != self.active_thread().id {
            return None;
        }
        let dy = (sel.focus_y - sel.anchor_y).abs();
        let dx = (sel.focus_x - sel.anchor_x).abs();
        if dy < 3.0 && dx < 4.0 {
            return None;
        }
        if sel.anchor_y < sel.focus_y
            || ((sel.anchor_y - sel.focus_y).abs() < 4.0 && sel.anchor_x <= sel.focus_x)
        {
            Some((sel.anchor_x, sel.anchor_y, sel.focus_x, sel.focus_y))
        } else {
            Some((sel.focus_x, sel.focus_y, sel.anchor_x, sel.anchor_y))
        }
    }

    pub(super) fn extract_selected_timeline_text(
        &self,
        text_engine: &mut TextEngine,
    ) -> Option<String> {
        let (sx, sy, ex, ey) = self.normalized_timeline_selection()?;
        let mut out_lines: Vec<String> = Vec::new();
        for ln in &self.selectable_lines {
            if ln.content_y_bot < sy || ln.content_y_top > ey {
                continue;
            }
            if ln.text.is_empty() {
                continue;
            }
            let is_first = ln.content_y_top <= sy && sy <= ln.content_y_bot;
            let is_last = ln.content_y_top <= ey && ey <= ln.content_y_bot;
            let b0 = if is_first {
                text_engine.hit_test_x(ln.face, ln.font_px, &ln.text, (sx - ln.x_left).max(0.0))
            } else {
                0
            };
            let b1 = if is_last {
                text_engine.hit_test_x(ln.face, ln.font_px, &ln.text, (ex - ln.x_left).max(0.0))
            } else {
                ln.text.len()
            };
            if b1 > b0 && ln.text.is_char_boundary(b0) && ln.text.is_char_boundary(b1) {
                out_lines.push(ln.text[b0..b1].to_owned());
            }
        }
        if out_lines.is_empty() {
            None
        } else {
            Some(out_lines.join("\n"))
        }
    }

    /// Returns the inline Tab-completion ghost text suffix for the current composer state
    /// (full suggestion when empty, or remaining suffix when typing a matching prefix).
    pub(super) fn active_ghost_suffix(&self) -> Option<String> {
        if self.active_thread().active_turn_id.is_some() {
            return None;
        }
        let sugs = &self.active_thread().next_suggestions;
        if sugs.is_empty() {
            return None;
        }
        if self.composer.is_empty() {
            let idx = self.suggestion_idx % sugs.len();
            return Some(sugs[idx].clone());
        }
        if self.composer.lines.len() == 1 && self.composer.col == self.composer.lines[0].len() {
            let cur = &self.composer.lines[0];
            if cur.starts_with('/') {
                return None;
            }
            let cur_low = cur.to_ascii_lowercase();
            for s in sugs {
                if s.len() > cur.len()
                    && s.is_char_boundary(cur.len())
                    && s[..cur.len()].to_ascii_lowercase() == cur_low
                {
                    return Some(s[cur.len()..].to_owned());
                }
            }
        }
        None
    }

    pub fn handle_event(&mut self, ev: WindowEvent, text_engine: &mut TextEngine, rt: &SdkRuntime) {
        match ev {
            WindowEvent::Close => self.quit = true,
            WindowEvent::Resize {
                width,
                height,
                scale,
            } => {
                self.width = width as f32;
                self.height = height as f32;
                self.scale = scale.max(1.0);
                self.dirty = true;
            }
            WindowEvent::Frame | WindowEvent::KeyboardLeave => {}
            WindowEvent::FocusChanged(focused) => {
                self.window_focused = focused;
                self.dirty = true;
            }
            WindowEvent::FileDrop(paths) => {
                if !paths.is_empty() {
                    let cwd = self.active_thread().cwd.clone();
                    let mut attached = 0usize;
                    for p in paths {
                        let display = p
                            .strip_prefix(&cwd)
                            .map(|rel| format!("@{} ", rel.display()))
                            .unwrap_or_else(|_| format!("{} ", p.display()));
                        self.composer.insert_str(&display);
                        attached += 1;
                    }
                    self.mode = UiMode::Compose;
                    self.set_toast(format!("Attached {attached} dropped file(s) to prompt"), false);
                    self.dirty = true;
                }
            }
            WindowEvent::PointerLeave => {
                if self.hovered.take().is_some() {
                    self.dirty = true;
                }
            }
            WindowEvent::PointerMove { x, y } => {
                self.pointer = (x, y);
                let scroll = self.active_thread().scroll_y;
                if let Some(ref mut sel) = self.timeline_sel
                    && sel.dragging
                {
                    sel.focus_x = x;
                    sel.focus_y = y + scroll;
                    self.dirty = true;
                    return;
                }
                let next_hov = self.hits.hit_at(x, y).cloned();
                if next_hov != self.hovered {
                    self.hovered = next_hov;
                    self.dirty = true;
                }
            }
            WindowEvent::PointerScroll { dy, .. } => {
                let s = self.scale;
                let rail_px = if self.rail_open { RAIL_W * s } else { 0.0 };
                if self.model_popover_open {
                    self.model_scroll_y = (self.model_scroll_y + dy * 2.0 * s).max(0.0);
                } else if self.diff_open && (self.diff_modal || self.pointer.0 > self.width - 440.0 * s) {
                    self.diff_scroll_y = (self.diff_scroll_y + dy * 2.0 * s).max(0.0);
                } else if self.pointer.0 > rail_px {
                    let t = self.active_thread_mut();
                    t.scroll_y = (t.scroll_y + dy * 2.0 * s).max(0.0);
                    t.sticky_bottom = false;
                }
                self.dirty = true;
            }
            WindowEvent::PointerButton {
                button,
                pressed,
                x,
                y,
                clicks,
            } => {
                self.pointer = (x, y);
                if button == BTN_LEFT {
                    if pressed {
                        let [tx, ty, tw, th] = self.timeline_rect;
                        let in_timeline =
                            x >= tx && x <= tx + tw && y >= ty && y <= ty + th;
                        if in_timeline && self.hits.hit_at(x, y).is_none() {
                            let scroll = self.active_thread().scroll_y;
                            let tid = self.active_thread().id.clone();
                            let cy = y + scroll;
                            if clicks >= 2
                                && let Some(ln) = self
                                    .selectable_lines
                                    .iter()
                                    .find(|l| cy >= l.content_y_top && cy <= l.content_y_bot)
                                    .cloned()
                            {
                                let (sx, ex) = if clicks >= 3 {
                                    (ln.x_left, ln.x_right)
                                } else {
                                    word_bounds_x(&ln, x, text_engine)
                                };
                                self.timeline_sel = Some(TimelineSelection {
                                    thread_id: tid,
                                    anchor_x: sx,
                                    anchor_y: ln.content_y_top + 1.0,
                                    focus_x: ex,
                                    focus_y: ln.content_y_bot - 1.0,
                                    dragging: false,
                                });
                            } else {
                                self.timeline_sel = Some(TimelineSelection {
                                    thread_id: tid,
                                    anchor_x: x,
                                    anchor_y: cy,
                                    focus_x: x,
                                    focus_y: cy,
                                    dragging: true,
                                });
                            }
                            self.dirty = true;
                        } else {
                            self.timeline_sel = None;
                            self.handle_click(x, y, rt);
                        }
                    } else if let Some(ref mut sel) = self.timeline_sel
                        && sel.dragging
                    {
                        sel.dragging = false;
                        if self.normalized_timeline_selection().is_none() {
                            self.timeline_sel = None;
                        }
                        self.dirty = true;
                    }
                }
            }
            WindowEvent::Key {
                keycode,
                pressed,
                modifiers,
                text,
            } => {
                if pressed {
                    self.handle_key(keycode, modifiers, text, text_engine, rt);
                }
            }
        }
    }

    pub(super) fn handle_click(&mut self, x: f32, y: f32, rt: &SdkRuntime) {
        let Some(hit) = self.hits.hit_at(x, y).cloned() else {
            if self.acct_popover_open || self.model_popover_open || self.hosts_popover_open {
                self.acct_popover_open = false;
                self.model_popover_open = false;
                self.hosts_popover_open = false;
                if self.mode == UiMode::ModelSearch {
                    self.mode = UiMode::Compose;
                }
                self.dirty = true;
            }
            return;
        };
        self.dirty = true;
        match hit {
            HitTarget::HostFilter(h) => self.host_filter = h,
            HitTarget::Thread(id) => {
                if let Some(i) = self.threads.iter().position(|t| t.id == id) {
                    self.active_thread_idx = i;
                    self.acct_popover_open = false;
                    self.diff_draft = None;
                    self.timeline_sel = None;
                    self.refresh_workspace_files_if_needed();
                }
            }
            HitTarget::DeleteThread(id) => {
                self.delete_thread_by_id(&id, rt);
            }
            HitTarget::NewThread => self.spawn_new_thread(),
            HitTarget::NewWorktree => self.spawn_worktree_thread(None, rt),
            HitTarget::ForkThread(up_to) => self.fork_active_thread(up_to, false, None, rt),
            HitTarget::ToggleRail => self.rail_open = !self.rail_open,
            HitTarget::ToggleDiff => {
                self.diff_open = !self.diff_open;
                if self.diff_open {
                    let t = self.active_thread();
                    rt.send(RuntimeCmd::LoadDiff {
                        host_id: t.host_id.clone(),
                        thread_id: t.id.clone(),
                        cwd: t.cwd.clone(),
                        from_ref: None,
                        to_ref: None,
                    });
                } else {
                    self.diff_draft = None;
                }
            }
            HitTarget::ToggleDiffModal => self.diff_modal = !self.diff_modal,
            HitTarget::CloseDiff => {
                self.diff_open = false;
                self.diff_draft = None;
                if self.mode == UiMode::DiffComment {
                    self.mode = UiMode::Nav;
                }
            }
            HitTarget::TogglePty => {
                self.pty_open = !self.pty_open;
                if self.pty_open {
                    self.ensure_active_pty(rt);
                    self.mode = UiMode::Term;
                } else {
                    self.mode = UiMode::Compose;
                }
            }
            HitTarget::FocusComposer => {
                self.mode = UiMode::Compose;
                self.acct_popover_open = false;
                self.model_popover_open = false;
                self.diff_draft = None;
            }
            HitTarget::FocusPtyInput => {
                self.mode = UiMode::Term;
            }
            HitTarget::SendPrompt => self.dispatch_prompt(rt),
            HitTarget::ToggleAcctPopover => {
                self.acct_popover_open = !self.acct_popover_open;
                self.model_popover_open = false;
                self.hosts_popover_open = false;
                if self.mode == UiMode::ModelSearch {
                    self.mode = UiMode::Compose;
                }
            }
            HitTarget::ToggleModelPopover => {
                self.model_popover_open = !self.model_popover_open;
                self.acct_popover_open = false;
                self.hosts_popover_open = false;
                self.model_scroll_y = 0.0;
                self.model_search.clear();
                self.model_sel_idx = 0;
                self.mode = if self.model_popover_open {
                    UiMode::ModelSearch
                } else {
                    UiMode::Compose
                };
            }
            HitTarget::ToggleHostsPopover => {
                self.hosts_popover_open = !self.hosts_popover_open;
                self.acct_popover_open = false;
                self.model_popover_open = false;
            }
            HitTarget::ReconnectHost(hid) => {
                rt.send(RuntimeCmd::ReconnectHost { host_id: hid });
            }
            HitTarget::CopyLocalNodeId => {
                if !self.local_node_id.is_empty() {
                    write_clipboard(&self.local_node_id);
                    self.set_toast("Copied local P-256 NodeId to clipboard", false);
                }
            }
            HitTarget::OpenPairCmd => {
                self.hosts_popover_open = false;
                self.mode = UiMode::Cmd;
                self.cmdbar.open(
                    ':',
                    "CMD",
                    "pair <code> <ws://relay-host:7680>",
                    "pair ",
                );
                self.cmdbar.set_suggestions(command_suggestions("pair"));
            }
            HitTarget::SyncVaultNow => {
                rt.send(RuntimeCmd::SyncVault);
            }
            HitTarget::PickModel(model_opt) => {
                self.apply_model_choice(model_opt, rt);
            }
            HitTarget::PickSlash(idx) => {
                let matches = self.slash_matches();
                if let Some(item) = matches.get(idx).cloned() {
                    self.apply_slash_item(item, true, rt);
                }
            }
            HitTarget::PickFile(idx) => {
                let matches = self.file_matches();
                if let Some(path) = matches.get(idx) {
                    self.apply_file_mention(path);
                }
            }
            HitTarget::PickAccount(to_id) => {
                self.acct_popover_open = false;
                let t = self.active_thread();
                let from_id = t.account_id.clone();
                if from_id != to_id {
                    let mut recent = String::new();
                    for tu in t.turns.iter().rev().take(4).rev() {
                        let role = if tu.is_user { "User" } else { "Assistant" };
                        let snippet: String = tu.text.chars().take(400).collect();
                        recent.push_str(&format!("- {role}: {snippet}\n"));
                    }
                    let summary = format!("Thread: {}\nRecent turns:\n{recent}", t.title);
                    rt.send(RuntimeCmd::SwitchAccount {
                        thread_id: t.id.clone(),
                        from_account_id: from_id,
                        to_account_id: to_id,
                        cwd: t.cwd.clone(),
                        branch: t.branch.clone(),
                        summary,
                    });
                }
            }
            HitTarget::LoginAccount(hid, aid) => {
                rt.send(RuntimeCmd::LoginAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            HitTarget::LogoutAccount(hid, aid) => {
                rt.send(RuntimeCmd::LogoutAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            HitTarget::RemoveAccount(hid, aid) => {
                rt.send(RuntimeCmd::RemoveAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            HitTarget::RefreshAccounts => {
                rt.send(RuntimeCmd::RefreshAccounts);
            }
            HitTarget::OpenAddAccountCmd => {
                self.acct_popover_open = false;
                self.mode = UiMode::Cmd;
                self.cmdbar.open(
                    ':',
                    "CMD",
                    "add-account <claude|agy|codex|opencode> <Name> [path]",
                    "add-account ",
                );
                self.cmdbar
                    .set_suggestions(command_suggestions("add-account"));
            }
            HitTarget::CyclePermMode => self.perm_mode = self.perm_mode.next(),
            HitTarget::ApproveOnce(tid, rid) => {
                self.resolve_approval(&tid, &rid, RuntimeReply::ApproveOnce, rt);
            }
            HitTarget::ApproveSession(tid, rid) => {
                self.resolve_approval(&tid, &rid, RuntimeReply::ApproveSession, rt);
            }
            HitTarget::DenyApproval(tid, rid) => {
                self.resolve_approval(&tid, &rid, RuntimeReply::Deny { reason: None }, rt);
            }
            HitTarget::ToggleThinking(ti) => {
                if let Some(turn) = self.active_thread_mut().turns.get_mut(ti) {
                    turn.thinking_expanded = !turn.thinking_expanded;
                }
            }
            HitTarget::ToggleTools(ti) => {
                if let Some(turn) = self.active_thread_mut().turns.get_mut(ti) {
                    turn.tools_expanded = !turn.tools_expanded;
                }
            }
            HitTarget::ToggleToolOutput(ti, si) => {
                if let Some(turn) = self.active_thread_mut().turns.get_mut(ti)
                    && let Some(step) = turn.tools.get_mut(si)
                {
                    step.expanded = !step.expanded;
                }
            }
            HitTarget::CopyCode(raw) => {
                let line_cnt = raw.lines().count().max(1);
                write_clipboard(&raw);
                self.set_toast(format!("Copied {line_cnt} line(s) of code"), false);
            }
            HitTarget::CopyTurn(ti) => {
                if let Some(turn) = self.active_thread().turns.get(ti) {
                    write_clipboard(&turn.text);
                    self.set_toast("Copied response to clipboard", false);
                }
            }
            HitTarget::DiffFile(i) => {
                self.diff_file_idx = i;
                self.diff_scroll_y = 0.0;
                self.diff_draft = None;
            }
            HitTarget::DiffLine(line_idx) => {
                let files = &self.active_thread().diff_files;
                if let Some(f) = files.get(self.diff_file_idx)
                    && let Some(ln) = f.lines.get(line_idx)
                {
                    self.diff_draft = Some(DiffDraft {
                        file_path: f.path.clone(),
                        line_idx,
                        line_text: ln.text.clone(),
                        input: TextInputState::default(),
                    });
                    self.mode = UiMode::DiffComment;
                }
            }
            HitTarget::SendDiffComments => {
                let comments = std::mem::take(&mut self.active_thread_mut().diff_comments);
                if !comments.is_empty() {
                    let mut prompt =
                        String::from("Please address these inline diff review comments:\n\n");
                    for c in &comments {
                        prompt.push_str(&format!(
                            "- `{}` (line {}): `{}`\n  Review note: {}\n",
                            c.file_path,
                            c.line_idx + 1,
                            c.line_text.trim(),
                            c.note
                        ));
                    }
                    self.diff_draft = None;
                    self.mode = UiMode::Compose;
                    self.dispatch_prompt_text(prompt, rt);
                    self.set_toast(
                        format!("Sent {} review comment(s) to agent", comments.len()),
                        false,
                    );
                }
            }
            HitTarget::ClearDiffComments => {
                self.active_thread_mut().diff_comments.clear();
                self.diff_draft = None;
                self.set_toast("Cleared diff review notes", false);
            }
            HitTarget::RewindLatest => self.trigger_rewind(rt),
            HitTarget::OpenCmdBar => {
                self.mode = UiMode::Cmd;
                self.cmdbar.open(
                    ':',
                    "CMD",
                    "theme | diff | pty | ship | add-host | vault-sync | oauth | rewind | q",
                    "",
                );
                self.cmdbar.set_suggestions(command_suggestions(""));
            }
            HitTarget::SteerNow => {
                let t = self.active_thread_mut();
                if let Some(turn_id) = t.active_turn_id.clone()
                    && !t.queued_prompts.is_empty()
                {
                    let next_q = t.queued_prompts.remove(0);
                    let tid = t.id.clone();
                    let hid = t.host_id.clone();
                    if next_q.id > 0 {
                        rt.send(RuntimeCmd::RemoveQueuedPrompt {
                            thread_id: tid.clone(),
                            id: next_q.id,
                        });
                    }
                    rt.send(RuntimeCmd::SteerTurn {
                        host_id: hid,
                        thread_id: tid,
                        turn_id,
                        text: next_q.prompt,
                    });
                    self.set_toast("Sent native SDK steer", false);
                }
            }
            HitTarget::DropNextQueued => {
                let t = self.active_thread_mut();
                if !t.queued_prompts.is_empty() {
                    let dropped = t.queued_prompts.remove(0);
                    let tid = t.id.clone();
                    if dropped.id > 0 {
                        rt.send(RuntimeCmd::RemoveQueuedPrompt {
                            thread_id: tid,
                            id: dropped.id,
                        });
                    }
                    self.set_toast("Dropped next queued prompt", false);
                }
            }
            HitTarget::CancelQueue => {
                let tid = self.active_thread().id.clone();
                self.active_thread_mut().queued_prompts.clear();
                rt.send(RuntimeCmd::ClearPromptQueue { thread_id: tid });
                self.set_toast("Cleared prompt queue", false);
            }
            HitTarget::ToggleUsageDashboard => {
                self.usage_dashboard_open = !self.usage_dashboard_open;
                self.acct_popover_open = false;
                self.model_popover_open = false;
                self.hosts_popover_open = false;
                if self.usage_dashboard_open {
                    rt.send(RuntimeCmd::RefreshUsageDashboard);
                }
            }
            HitTarget::CloseUsageDashboard => {
                self.usage_dashboard_open = false;
            }
            HitTarget::SetUsageMetric(m) => {
                self.usage_metric = m;
            }
            HitTarget::RefreshUsage => {
                rt.send(RuntimeCmd::RefreshUsageDashboard);
                self.set_toast("Refreshed SQLite usage telemetry", false);
            }
            HitTarget::UsageDayBar(_) => {}
            HitTarget::FailoverAccount(target_id) => {
                self.trigger_handoff(Some(&target_id), rt);
            }
        }
    }

    pub(super) fn resolve_approval(
        &mut self,
        tid: &str,
        req_id: &str,
        reply: RuntimeReply,
        rt: &SdkRuntime,
    ) {
        let approved = !matches!(reply, RuntimeReply::Deny { .. });
        if let Some(t) = self.threads.iter_mut().find(|t| t.id == tid) {
            for turn in &mut t.turns {
                if let Some(ap) = &mut turn.approval
                    && ap.req_id == req_id
                {
                    ap.resolved = Some(approved);
                }
            }
            if t.status == ThreadStatus::Waiting {
                t.status = ThreadStatus::Working;
            }
        }
        let hid = self
            .threads
            .iter()
            .find(|t| t.id == tid)
            .map(|t| t.host_id.clone())
            .unwrap_or_else(|| "local".to_owned());
        let toast_msg = match &reply {
            RuntimeReply::Answer { .. } => "Sent answer to agent",
            RuntimeReply::Deny { .. } => "Denied SDK tool request",
            RuntimeReply::ApproveOnce | RuntimeReply::ApproveSession => "Sent SDK approval",
        };
        rt.send(RuntimeCmd::RespondApproval {
            host_id: hid,
            thread_id: tid.to_owned(),
            req_id: req_id.to_owned(),
            reply,
        });
        self.set_toast(toast_msg, !approved);
    }


    pub(super) fn handle_key(
        &mut self,
        kc: u32,
        mods: Modifiers,
        text: Option<char>,
        text_engine: &mut TextEngine,
        rt: &SdkRuntime,
    ) {
        self.dirty = true;

        // Cmd+C (macOS) / Ctrl+C (Linux) copies any active mouse selection in the timeline
        if mods.primary() && !mods.shift && kc == KEY_C && self.mode != UiMode::Term
            && let Some(selected) = self.extract_selected_timeline_text(text_engine)
        {
            write_clipboard(&selected);
            let lines = selected.lines().count().max(1);
            self.set_toast(format!("Copied {lines} selected line(s)"), false);
            return;
        }

        // Universal Ctrl+Shift+* host layer (zero conflicts with composer or terminal)
        if mods.ctrl && mods.shift {
            match kc {
                KEY_B => {
                    self.rail_open = !self.rail_open;
                    return;
                }
                KEY_D => {
                    self.diff_open = !self.diff_open;
                    if self.diff_open {
                        let t = self.active_thread();
                        rt.send(RuntimeCmd::LoadDiff {
                            host_id: t.host_id.clone(),
                            thread_id: t.id.clone(),
                            cwd: t.cwd.clone(),
                            from_ref: None,
                            to_ref: None,
                        });
                    }
                    return;
                }
                KEY_T => {
                    self.pty_open = !self.pty_open;
                    if self.pty_open {
                        self.ensure_active_pty(rt);
                        self.mode = UiMode::Term;
                    } else {
                        self.mode = UiMode::Compose;
                    }
                    return;
                }
                KEY_W => {
                    if let Some(i) = self
                        .threads
                        .iter()
                        .position(|t| t.status == ThreadStatus::Waiting)
                    {
                        self.active_thread_idx = i;
                        self.set_toast("Jumped to thread needing approval", false);
                    }
                    return;
                }
                KEY_SEMICOLON => {
                    self.mode = UiMode::Cmd;
                    self.cmdbar.open(
                        ':',
                        "CMD",
                        "theme | diff | pty | ship | add-host | vault-sync | oauth | rewind | q",
                        "",
                    );
                    self.cmdbar.set_suggestions(command_suggestions(""));
                    return;
                }
                _ => {}
            }
        }

        match self.mode {
            UiMode::ModelSearch => {
                if kc == KEY_ESC {
                    self.model_popover_open = false;
                    self.model_search.clear();
                    self.mode = UiMode::Compose;
                    return;
                }
                let entries = self.filtered_model_entries();
                match kc {
                    KEY_UP => {
                        if !entries.is_empty() {
                            self.model_sel_idx =
                                (self.model_sel_idx + entries.len() - 1) % entries.len();
                            self.ensure_model_row_visible();
                        }
                    }
                    KEY_DOWN => {
                        if !entries.is_empty() {
                            self.model_sel_idx = (self.model_sel_idx + 1) % entries.len();
                            self.ensure_model_row_visible();
                        }
                    }
                    KEY_ENTER | KEY_KPENTER => {
                        if let Some((id_opt, _)) = entries.get(self.model_sel_idx) {
                            self.apply_model_choice(id_opt.clone(), rt);
                        } else {
                            let custom = self.model_search.as_str().trim().to_owned();
                            if !custom.is_empty() {
                                self.apply_model_choice(Some(custom), rt);
                            } else {
                                self.model_popover_open = false;
                                self.mode = UiMode::Compose;
                            }
                        }
                    }
                    _ => {
                        if self
                            .model_search
                            .handle_key(kc, mods, text, read_clipboard)
                            .is_edited()
                        {
                            self.model_sel_idx = 0;
                            self.model_scroll_y = 0.0;
                        }
                    }
                }
            }
            UiMode::DiffComment => {
                if kc == KEY_ESC {
                    self.diff_draft = None;
                    self.mode = UiMode::Nav;
                    return;
                }
                match kc {
                    KEY_ENTER | KEY_KPENTER => {
                        if let Some(draft) = self.diff_draft.take() {
                            let note = draft.input.as_str().trim().to_owned();
                            if !note.is_empty() {
                                self.active_thread_mut().diff_comments.push(DiffReviewComment {
                                    file_path: draft.file_path,
                                    line_idx: draft.line_idx,
                                    line_text: draft.line_text,
                                    note,
                                });
                                self.set_toast("Pinned inline diff comment", false);
                            }
                        }
                        self.mode = UiMode::Nav;
                    }
                    _ => {
                        if let Some(d) = &mut self.diff_draft {
                            let _ = d.input.handle_key(kc, mods, text, read_clipboard);
                        }
                    }
                }
            }
            UiMode::Cmd => match self.cmdbar.handle_key(kc, mods, text) {
                CommandBarEvent::Cancel => self.mode = UiMode::Nav,
                CommandBarEvent::Submit(raw) => {
                    self.mode = UiMode::Nav;
                    self.run_ex_command(&raw, rt);
                }
                CommandBarEvent::Changed => {
                    let q = self.cmdbar.input.clone();
                    self.cmdbar.set_suggestions(command_suggestions(&q));
                }
                CommandBarEvent::SelectionChanged | CommandBarEvent::None => {}
            },
            UiMode::Compose => {
                let slash_items = self.slash_matches();
                let file_items = if slash_items.is_empty() {
                    self.file_matches()
                } else {
                    Vec::new()
                };
                if kc == KEY_ESC {
                    if self.usage_dashboard_open {
                        self.usage_dashboard_open = false;
                    } else if !slash_items.is_empty() {
                        self.slash_dismissed = true;
                    } else if !file_items.is_empty() {
                        self.file_dismissed = true;
                    } else if self.acct_popover_open
                        || self.model_popover_open
                        || self.hosts_popover_open
                    {
                        self.acct_popover_open = false;
                        self.model_popover_open = false;
                        self.hosts_popover_open = false;
                    } else {
                        self.mode = UiMode::Nav;
                    }
                    return;
                }
                if !slash_items.is_empty() {
                    match kc {
                        KEY_UP => {
                            self.slash_sel_idx =
                                (self.slash_sel_idx + slash_items.len() - 1) % slash_items.len();
                            return;
                        }
                        KEY_DOWN => {
                            self.slash_sel_idx = (self.slash_sel_idx + 1) % slash_items.len();
                            return;
                        }
                        KEY_TAB => {
                            let idx = self.slash_sel_idx.min(slash_items.len() - 1);
                            self.apply_slash_item(slash_items[idx].clone(), false, rt);
                            return;
                        }
                        KEY_ENTER | KEY_KPENTER if !mods.shift => {
                            let idx = self.slash_sel_idx.min(slash_items.len() - 1);
                            self.apply_slash_item(slash_items[idx].clone(), true, rt);
                            return;
                        }
                        _ => {}
                    }
                }
                if !file_items.is_empty() {
                    match kc {
                        KEY_UP => {
                            self.file_sel_idx =
                                (self.file_sel_idx + file_items.len() - 1) % file_items.len();
                            return;
                        }
                        KEY_DOWN => {
                            self.file_sel_idx = (self.file_sel_idx + 1) % file_items.len();
                            return;
                        }
                        KEY_TAB | KEY_ENTER | KEY_KPENTER if !mods.shift => {
                            let idx = self.file_sel_idx.min(file_items.len() - 1);
                            self.apply_file_mention(&file_items[idx]);
                            return;
                        }
                        _ => {}
                    }
                }
                if kc == KEY_TAB {
                    let n = self.active_thread().next_suggestions.len();
                    if mods.shift && self.composer.is_empty() && n > 1 {
                        self.suggestion_idx = (self.suggestion_idx + 1) % n;
                    } else if let Some(suffix) = self.active_ghost_suffix() {
                        self.composer.insert_str(&suffix);
                    }
                    return;
                }
                if mods.primary() && kc == KEY_V {
                    if let Some(clip) = read_clipboard() {
                        self.composer.insert_str(&clip);
                    } else if let Some(png) = read_clipboard_image() {
                        let tmp = std::env::temp_dir().join(format!(
                            "velterm-paste-{}.png",
                            velterm_harness::next_id("img")
                        ));
                        if std::fs::write(&tmp, png).is_ok() {
                            self.composer.insert_str(&format!("{} ", tmp.display()));
                            self.set_toast("Attached clipboard screenshot PNG", false);
                        }
                    }
                    return;
                }
                if mods.primary() && kc == KEY_Z {
                    if mods.shift {
                        self.composer.redo();
                    } else {
                        self.composer.undo();
                    }
                    return;
                }
                match kc {
                    KEY_ENTER | KEY_KPENTER => {
                        if mods.shift {
                            self.composer.insert_newline();
                        } else {
                            self.dispatch_prompt(rt);
                        }
                    }
                    KEY_BACKSPACE => {
                        self.composer.backspace();
                        self.slash_dismissed = false;
                        self.slash_sel_idx = 0;
                        self.file_dismissed = false;
                        self.file_sel_idx = 0;
                    }
                    KEY_DELETE => self.composer.delete_forward(),
                    KEY_LEFT => self.composer.move_left(),
                    KEY_RIGHT => self.composer.move_right(),
                    KEY_UP => self.composer.move_up(),
                    KEY_DOWN => self.composer.move_down(),
                    KEY_HOME => self.composer.move_home(),
                    KEY_END => self.composer.move_end(),
                    _ => {
                        if !mods.ctrl
                            && !mods.cmd
                            && !mods.alt
                            && let Some(ch) = text
                            && !ch.is_control()
                        {
                            self.composer.insert_char(ch);
                            self.slash_dismissed = false;
                            self.slash_sel_idx = 0;
                            self.file_dismissed = false;
                            self.file_sel_idx = 0;
                        }
                    }
                }
            }
            UiMode::Term => {
                if kc == KEY_ESC {
                    self.mode = UiMode::Nav;
                    return;
                }
                self.ensure_active_pty(rt);
                let tid = self.active_thread().id.clone();
                if let Some(pty) = self.ptys.get(&tid) {
                    if (mods.primary() || (mods.ctrl && mods.shift)) && kc == KEY_V {
                        if let Some(clip) = read_clipboard() {
                            pty.write_bytes(clip.as_bytes());
                        }
                        return;
                    }
                    pty.send_key(kc, mods, text);
                }
            }
            UiMode::Nav => {
                if text == Some(':') {
                    self.mode = UiMode::Cmd;
                    self.cmdbar.open(
                        ':',
                        "CMD",
                        "theme | diff | pty | ship | add-host | vault-sync | oauth | rewind | q",
                        "",
                    );
                    self.cmdbar.set_suggestions(command_suggestions(""));
                    return;
                }
                if kc == KEY_ESC {
                    self.usage_dashboard_open = false;
                    self.acct_popover_open = false;
                    self.model_popover_open = false;
                    self.hosts_popover_open = false;
                    if self.diff_open && self.diff_modal {
                        self.diff_open = false;
                    }
                    return;
                }
                // Live y / a / n approval hotkeys in [NAV]
                let pending = self.active_thread().turns.iter().find_map(|tu| {
                    tu.approval
                        .as_ref()
                        .filter(|a| a.resolved.is_none())
                        .map(|a| (a.req_id.clone(), a.kind.clone()))
                });
                if let Some((rid, kind)) = pending {
                    let tid = self.active_thread().id.clone();
                    if kind != ApprovalKind::UserQuestion {
                        if kc == KEY_Y {
                            self.resolve_approval(&tid, &rid, RuntimeReply::ApproveOnce, rt);
                            return;
                        }
                        if kc == KEY_A {
                            self.resolve_approval(&tid, &rid, RuntimeReply::ApproveSession, rt);
                            return;
                        }
                    }
                    if kc == KEY_N {
                        self.resolve_approval(
                            &tid,
                            &rid,
                            RuntimeReply::Deny { reason: None },
                            rt,
                        );
                        return;
                    }
                }
                match kc {
                    KEY_J | KEY_DOWN => {
                        if !self.threads.is_empty() {
                            self.active_thread_idx =
                                (self.active_thread_idx + 1) % self.threads.len();
                        }
                    }
                    KEY_K | KEY_UP => {
                        if !self.threads.is_empty() {
                            self.active_thread_idx =
                                (self.active_thread_idx + self.threads.len() - 1)
                                    % self.threads.len();
                        }
                    }
                    KEY_N => self.spawn_new_thread(),
                    KEY_ENTER | KEY_KPENTER => self.mode = UiMode::Compose,
                    KEY_T => self.theme = self.theme.next(),
                    _ => {}
                }
            }
        }
    }

}
