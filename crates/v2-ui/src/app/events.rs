//! Runtime events, pointer/keyboard input, slash/@file autocomplete, and ex-commands.

use super::*;

impl App {
    pub fn handle_runtime_event(&mut self, ev: RuntimeEvent, rt: &SdkRuntime) {
        self.dirty = true;
        match ev {
            RuntimeEvent::LocalIdentity {
                node_id,
                cluster_room,
            } => {
                self.local_node_id = node_id.clone();
                self.local_cluster_room = cluster_room;
                if let Some(lh) = self.hosts.iter_mut().find(|h| h.host_id == "local") {
                    lh.node_id = node_id;
                }
            }
            RuntimeEvent::AccountsReady(list) => {
                if !list.is_empty() {
                    let first_id = list[0].account_id.clone();
                    // Keep remote host accounts while replacing local ones
                    let remote: Vec<AccountDescriptor> = self
                        .accounts
                        .iter()
                        .filter(|a| a.host_id != "local")
                        .cloned()
                        .collect();
                    self.accounts = list;
                    self.accounts.extend(remote);
                    if self.account_by_id(&self.active_thread().account_id).is_none() {
                        self.active_thread_mut().account_id = first_id;
                    }
                    let count = self.accounts.len();
                    self.set_toast(format!("Discovered {count} SDK account(s)"), false);
                }
            }
            RuntimeEvent::AccountAuthUpdated {
                account_id,
                auth_state,
                identity_detail,
            } => {
                if let Some(acct) = self
                    .accounts
                    .iter_mut()
                    .find(|a| a.account_id == account_id)
                {
                    acct.auth_state = auth_state;
                    acct.identity_detail = identity_detail;
                }
            }
            RuntimeEvent::RemoteAccountsReady { host_id, accounts } => {
                let n = accounts.len();
                self.accounts.retain(|a| a.host_id != host_id);
                self.accounts.extend(accounts);
                if n > 0 {
                    self.set_toast(format!("Loaded {n} remote account(s) from `{host_id}`"), false);
                }
            }
            RuntimeEvent::RemoteThreadsReady { host_id, threads } => {
                let mut added = 0usize;
                for st in threads {
                    if self.threads.iter().any(|t| t.id == st.thread_id) {
                        continue;
                    }
                    self.threads.push(rebuild_thread_from_hydrated(HydratedThread {
                        thread: st,
                        events: Vec::new(),
                        checkpoints: Vec::new(),
                        queued_prompts: Vec::new(),
                        branch_status: None,
                    }));
                    added += 1;
                }
                if added > 0 {
                    self.set_toast(format!("Synced {added} thread(s) from `{host_id}`"), false);
                }
            }
            RuntimeEvent::HydratedThreads(list) => {
                let mut added = 0usize;
                for h in list {
                    if self.threads.iter().any(|t| t.id == h.thread.thread_id) {
                        continue;
                    }
                    self.threads.push(rebuild_thread_from_hydrated(h));
                    added += 1;
                }
                if added > 0 {
                    self.set_toast(format!("Hydrated {added} persisted thread(s) from SQLite"), false);
                }
            }
            RuntimeEvent::QuotasUpdated { account_id, quotas } => {
                if let Some(acct) = self
                    .accounts
                    .iter_mut()
                    .find(|a| a.account_id == account_id)
                {
                    acct.quotas = quotas;
                }
            }
            RuntimeEvent::ModelsUpdated { account_id, models } => {
                if let Some(acct) = self
                    .accounts
                    .iter_mut()
                    .find(|a| a.account_id == account_id)
                {
                    acct.models = models;
                }
            }
            RuntimeEvent::HostRouteStatus(status) => {
                let prev_online = self
                    .hosts
                    .iter()
                    .find(|h| h.host_id == status.host_id)
                    .map(|h| h.online);
                let state_changed = prev_online != Some(status.online);
                let msg = if status.online {
                    format!(
                        "Host `{}` connected via {} ({:.1}ms)",
                        status.label, status.route_label, status.rtt_ms
                    )
                } else if status.reconnecting {
                    format!("Reconnecting host `{}`...", status.label)
                } else {
                    format!("Host `{}` offline — retrying in background", status.label)
                };
                let is_err = !status.online && !status.reconnecting;
                if let Some(existing) = self
                    .hosts
                    .iter_mut()
                    .find(|h| h.host_id == status.host_id)
                {
                    *existing = status;
                } else {
                    self.hosts.push(status);
                }
                if state_changed {
                    self.set_toast(msg, is_err);
                }
            }
            RuntimeEvent::HarnessEvent { thread_id, event } => {
                let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) else {
                    return;
                };
                match event {
                    NormalizedEvent::SessionReady { native_session_id } => {
                        t.native_session_id = Some(native_session_id);
                    }
                    NormalizedEvent::UserPrompt { .. } => {}
                    NormalizedEvent::TurnStarted {
                        turn_id,
                        model,
                        account_id,
                    } => {
                        t.status = ThreadStatus::Working;
                        t.active_turn_id = Some(turn_id.clone());
                        t.turns.push(TurnView {
                            is_user: false,
                            turn_id,
                            account_id,
                            model,
                            thinking: String::new(),
            thinking_expanded: false,
                            text: String::new(),
                            tools: Vec::new(),
                            tools_expanded: false,
                            approval: None,
                            checkpoint: None,
                        });
                    }
                    NormalizedEvent::TextDelta { chunk, .. } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            last.text.push_str(&chunk);
                        }
                    }
                    NormalizedEvent::ThinkingDelta { chunk, .. } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            last.thinking.push_str(&chunk);
                        }
                    }
                    NormalizedEvent::ToolCall {
                        item_id,
                        name,
                        target,
                        status,
                        ..
                    } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            if !last.text.is_empty() && !last.text.ends_with('\n') {
                                last.text.push_str("\n\n");
                            }
                            if let Some(existing) =
                                last.tools.iter_mut().find(|s| s.item_id == item_id)
                            {
                                existing.status = status;
                                existing.target = target;
                            } else {
                                last.tools.push(ToolStep {
                                    item_id,
                                    name,
                                    target,
                                    status,
                                    output: String::new(),
                                    expanded: false,
                                });
                            }
                        }
                    }
                    NormalizedEvent::CmdOutputDelta { item_id, chunk } => {
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user)
                            && let Some(step) = last.tools.iter_mut().find(|s| s.item_id == item_id)
                        {
                            step.output.push_str(&chunk);
                            if step.output.len() > 16_384 {
                                let drain = step.output.len() - 16_384;
                                step.output.drain(..drain);
                            }
                        }
                    }
                    NormalizedEvent::ApprovalRequested {
                        req_id,
                        kind,
                        summary,
                        command_or_detail,
                    } => {
                        t.status = ThreadStatus::Waiting;
                        if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                            last.approval = Some(ApprovalItem {
                                req_id,
                                kind,
                                summary,
                                detail: command_or_detail,
                                resolved: None,
                            });
                        }
                    }
                    NormalizedEvent::UsageUpdated {
                        input_tokens,
                        output_tokens,
                        ..
                    } => {
                        t.input_tokens = input_tokens;
                        t.output_tokens = output_tokens;
                    }
                    NormalizedEvent::TurnCompleted { outcome, error, .. } => {
                        t.active_turn_id = None;
                        t.status = match outcome {
                            TurnOutcome::Completed => ThreadStatus::Finished,
                            TurnOutcome::Interrupted => ThreadStatus::Idle,
                            TurnOutcome::Failed => ThreadStatus::Errored,
                        };
                        if let Some(err) = error
                            && let Some(last) = t.turns.last_mut().filter(|u| !u.is_user)
                        {
                            if !last.text.is_empty() {
                                last.text.push_str("\n\n");
                            }
                            last.text.push_str(&format!("Error: {err}"));
                        }
                        let next_cp = (t.checkpoints.len() as u32) + 1;
                        let prev_ref = t.checkpoints.last().map(|c| c.ref_name.clone());
                        // Refresh context-aware next-prompt suggestions from completed turn
                        let (last_txt, tools) = t
                            .turns
                            .last()
                            .map(|u| {
                                (
                                    u.text.clone(),
                                    u.tools.iter().map(|s| s.name.clone()).collect(),
                                )
                            })
                            .unwrap_or_default();
                        t.next_suggestions = suggest_next_prompts(&NextPromptContext {
                            is_empty_thread: false,
                            last_assistant_text: last_txt,
                            tool_names: tools,
                            files_changed: 0,
                            additions: 0,
                            deletions: 0,
                            outcome: Some(outcome),
                        });
                        rt.send(RuntimeCmd::CaptureCheckpoint {
                            thread_id: t.id.clone(),
                            cwd: t.cwd.clone(),
                            turn_number: next_cp,
                            prev_ref,
                        });
                        if t.host_id == "local" {
                            rt.send(RuntimeCmd::RefreshBranchStatus {
                                thread_id: t.id.clone(),
                                cwd: t.cwd.clone(),
                            });
                        }
                        if !t.queued_prompts.is_empty() {
                            let next_q = t.queued_prompts.remove(0);
                            let tid = t.id.clone();
                            let aid = t.account_id.clone();
                            let cwd = t.cwd.clone();
                            let resume = t.native_session_id.clone();
                            let pmode = self.perm_mode;
                            if next_q.id > 0 {
                                rt.send(RuntimeCmd::RemoveQueuedPrompt {
                                    thread_id: tid.clone(),
                                    id: next_q.id,
                                });
                            }
                            let queued = next_q.prompt;
                            t.turns.push(TurnView {
                                is_user: true,
                                turn_id: velterm_harness::next_id("usr"),
                                account_id: aid.clone(),
                                model: None,
                                thinking: String::new(),
            thinking_expanded: false,
                                text: queued.clone(),
                                tools: Vec::new(),
                                tools_expanded: false,
                                approval: None,
                                checkpoint: None,
                            });
                            let title = t.title.clone();
                            let branch = t.branch.clone();
                            let host_id = t.host_id.clone();
                            let drv = self
                                .accounts
                                .iter()
                                .find(|a| a.account_id == aid)
                                .map(|a| a.driver)
                                .unwrap_or(DriverKind::Claude);
                            rt.send(RuntimeCmd::PersistThread(
                                velterm_harness::store::StoredThread {
                                    thread_id: tid.clone(),
                                    host_id: host_id.clone(),
                                    account_id: aid.clone(),
                                    driver: drv,
                                    title,
                                    cwd: cwd.to_string_lossy().into_owned(),
                                    branch,
                                    native_session_id: resume.clone(),
                                    updated_at: velterm_core::model::now_secs() as i64,
                                },
                            ));
                            let model = t.model.clone().or_else(|| {
                                self.accounts
                                    .iter()
                                    .find(|a| a.account_id == aid)
                                    .and_then(|a| a.default_model.clone())
                            });
                            rt.send(RuntimeCmd::SendPrompt {
                                host_id,
                                thread_id: tid,
                                account_id: aid,
                                cwd,
                                prompt: queued,
                                model,
                                permission_mode: pmode,
                                resume_native_id: resume,
                            });
                        }
                    }
                }
            }
            RuntimeEvent::CheckpointCaptured { thread_id, record } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    if let Some(last) = t.turns.last_mut().filter(|u| !u.is_user) {
                        last.checkpoint = Some(record.clone());
                    }
                    let hid = t.host_id.clone();
                    let prev_ref = t.checkpoints.last().map(|c| c.ref_name.clone());
                    let to_ref = record.ref_name.clone();
                    let cwd = t.cwd.clone();
                    let (files_changed, additions, deletions) =
                        (record.files_changed, record.additions, record.deletions);
                    t.checkpoints.push(record);
                    if files_changed > 0 {
                        let (last_txt, tools) = t
                            .turns
                            .last()
                            .map(|u| {
                                (
                                    u.text.clone(),
                                    u.tools.iter().map(|s| s.name.clone()).collect(),
                                )
                            })
                            .unwrap_or_default();
                        t.next_suggestions = suggest_next_prompts(&NextPromptContext {
                            is_empty_thread: false,
                            last_assistant_text: last_txt,
                            tool_names: tools,
                            files_changed,
                            additions,
                            deletions,
                            outcome: Some(TurnOutcome::Completed),
                        });
                    }
                    rt.send(RuntimeCmd::LoadDiff {
                        host_id: hid,
                        thread_id,
                        cwd,
                        from_ref: prev_ref.or_else(|| Some("HEAD".to_owned())),
                        to_ref: Some(to_ref),
                    });
                }
            }
            RuntimeEvent::DiffLoaded { thread_id, files } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.diff_files = files;
                }
            }
            RuntimeEvent::AccountSwitched {
                thread_id,
                to_account_id,
                in_place,
                handoff_prompt,
                note,
            } => {
                let acct_def_model = self
                    .account_by_id(&to_account_id)
                    .and_then(|a| a.default_model.clone());
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.account_id = to_account_id;
                    t.model = acct_def_model;
                    if !in_place {
                        t.native_session_id = None;
                        t.pending_handoff = handoff_prompt;
                    } else {
                        t.pending_handoff = None;
                    }
                }
                self.set_toast(note, false);
            }
            RuntimeEvent::RemotePtyData { thread_id, bytes } => {
                if let Some(pty) = self.ptys.get(&thread_id) {
                    pty.feed_remote_bytes(&bytes);
                }
            }
            RuntimeEvent::RemotePtyExited { thread_id } => {
                if let Some(pty) = self.ptys.get(&thread_id) {
                    pty.mark_remote_exited();
                }
            }
            RuntimeEvent::PromptQueueUpdated { thread_id, items } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.queued_prompts = items;
                }
            }
            RuntimeEvent::WorktreeThreadCreated {
                thread,
                branch_status,
                copied_events,
                pending_handoff,
            } => {
                let stored_events = copied_events
                    .into_iter()
                    .enumerate()
                    .map(|(i, event)| velterm_harness::store::StoredEvent {
                        seq: (i + 1) as i64,
                        thread_id: thread.thread_id.clone(),
                        event,
                        created_at: thread.updated_at,
                    })
                    .collect();
                let mut tv = rebuild_thread_from_hydrated(HydratedThread {
                    thread,
                    events: stored_events,
                    checkpoints: Vec::new(),
                    queued_prompts: Vec::new(),
                    branch_status,
                });
                tv.pending_handoff = pending_handoff;
                self.threads.insert(0, tv);
                self.active_thread_idx = 0;
                self.mode = UiMode::Compose;
                self.refresh_workspace_files_if_needed();
                self.dirty = true;
            }
            RuntimeEvent::BranchStatusUpdated { thread_id, status } => {
                if let Some(t) = self.threads.iter_mut().find(|t| t.id == thread_id) {
                    t.branch = status.branch.clone();
                    t.branch_status = Some(status);
                }
            }
            RuntimeEvent::Notice { text, is_error } => {
                self.set_toast(text, is_error);
            }
        }
    }

    pub(super) fn dispatch_prompt_text(&mut self, raw: String, rt: &SdkRuntime) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        let prompt = trimmed.to_owned();
        // If agent is waiting on an interactive UserQuestion, deliver the text directly as the answer!
        if let Some((req_id, _)) = self.active_thread().pending_question() {
            let tid = self.active_thread().id.clone();
            self.resolve_approval(&tid, &req_id, RuntimeReply::Answer { text: prompt }, rt);
            return;
        }
        let perm = self.perm_mode;
        let t = self.active_thread_mut();
        if t.active_turn_id.is_some() {
            let tid = t.id.clone();
            t.queued_prompts.push(QueuedPrompt {
                id: 0,
                thread_id: tid.clone(),
                prompt: prompt.clone(),
                created_at: velterm_core::model::now_secs() as i64,
            });
            let count = t.queued_prompts.len();
            rt.send(RuntimeCmd::EnqueuePrompt {
                thread_id: tid,
                prompt,
            });
            self.set_toast(
                format!("Queued follow-up #{count} (click Steer to redirect immediately)"),
                false,
            );
            return;
        }
        let tid = t.id.clone();
        let aid = t.account_id.clone();
        let cwd = t.cwd.clone();
        let resume = t.native_session_id.clone();
        let handoff = t.pending_handoff.take();
        let wire_prompt = match handoff {
            Some(ctx) => format!("{ctx}\n---\nUser request:\n{prompt}"),
            None => prompt.clone(),
        };
        if t.turns.len() <= 1 {
            let short: String = prompt.chars().take(42).collect();
            t.title = short;
        }
        t.turns.push(TurnView {
            is_user: true,
            turn_id: velterm_harness::next_id("usr"),
            account_id: aid.clone(),
            model: None,
            thinking: String::new(),
            thinking_expanded: false,
            text: prompt,
            tools: Vec::new(),
            tools_expanded: false,
            approval: None,
            checkpoint: None,
        });
        t.sticky_bottom = true;
        let title = t.title.clone();
        let branch = t.branch.clone();
        let host_id = t.host_id.clone();
        let model = t.model.clone().or_else(|| {
            self.accounts
                .iter()
                .find(|a| a.account_id == aid)
                .and_then(|a| a.default_model.clone())
        });
        let drv = self
            .accounts
            .iter()
            .find(|a| a.account_id == aid)
            .map(|a| a.driver)
            .unwrap_or(DriverKind::Claude);
        rt.send(RuntimeCmd::PersistThread(
            velterm_harness::store::StoredThread {
                thread_id: tid.clone(),
                host_id: host_id.clone(),
                account_id: aid.clone(),
                driver: drv,
                title,
                cwd: cwd.to_string_lossy().into_owned(),
                branch,
                native_session_id: resume.clone(),
                updated_at: velterm_core::model::now_secs() as i64,
            },
        ));
        rt.send(RuntimeCmd::SendPrompt {
            host_id,
            thread_id: tid,
            account_id: aid,
            cwd,
            prompt: wire_prompt,
            model,
            permission_mode: perm,
            resume_native_id: resume,
        });
        self.dirty = true;
    }

    pub(super) fn dispatch_prompt(&mut self, rt: &SdkRuntime) {
        let prompt = self.composer.take_text();
        self.slash_dismissed = false;
        self.slash_sel_idx = 0;
        let trimmed = prompt.trim();
        if let Some(rest) = trimmed.strip_prefix('/') {
            let cmd_word = rest.split_whitespace().next().unwrap_or("");
            if cmd_word == "clear" {
                return;
            }
            if is_workspace_slash_cmd(cmd_word) {
                self.run_ex_command(rest, rt);
                return;
            }
        }
        self.dispatch_prompt_text(prompt, rt);
    }

    pub(super) fn slash_matches(&self) -> Vec<SlashItem> {
        if self.slash_dismissed || self.mode != UiMode::Compose || self.composer.lines.len() != 1 {
            return Vec::new();
        }
        let line = &self.composer.lines[0];
        if !line.starts_with('/') || line.contains(' ') {
            return Vec::new();
        }
        filter_slash_commands(&self.slash_catalog, line)
            .into_iter()
            .take(8)
            .cloned()
            .collect()
    }

    pub(super) fn apply_slash_item(&mut self, item: SlashItem, execute_if_ready: bool, rt: &SdkRuntime) {
        let _ = self.composer.take_text();
        self.slash_sel_idx = 0;
        if execute_if_ready
            && item.kind == SlashKind::Workspace
            && !item.insert.ends_with(' ')
        {
            self.slash_dismissed = false;
            let cmd = item.name.trim_start_matches('/');
            if cmd != "clear" {
                self.run_ex_command(cmd, rt);
            }
            return;
        }
        self.composer.insert_str(&item.insert);
        self.slash_dismissed = true;
        self.mode = UiMode::Compose;
    }

    pub(super) fn refresh_workspace_files_if_needed(&mut self) {
        let cwd = self.active_thread().cwd.clone();
        if cwd != self.workspace_files_cwd && self.active_thread().host_id == "local" {
            self.workspace_files = discover_workspace_files(&cwd, 1500);
            self.workspace_files_cwd = cwd;
            self.file_sel_idx = 0;
        }
    }

    /// Detects an active `@<query>` mention immediately preceding the composer cursor.
    /// Returns `(at_byte_idx, cursor_byte_idx, query)`.
    pub(super) fn active_at_mention(&self) -> Option<(usize, usize, String)> {
        if self.file_dismissed || self.mode != UiMode::Compose {
            return None;
        }
        let line = self.composer.lines.get(self.composer.row)?;
        let col = self.composer.col.min(line.len());
        if !line.is_char_boundary(col) {
            return None;
        }
        let before = &line[..col];
        let at_idx = before.rfind('@')?;
        if at_idx > 0
            && !before[..at_idx]
                .chars()
                .next_back()
                .is_some_and(char::is_whitespace)
        {
            return None;
        }
        let query = &before[at_idx + 1..];
        if query.chars().any(char::is_whitespace) {
            return None;
        }
        Some((at_idx, col, query.to_owned()))
    }

    pub(super) fn file_matches(&self) -> Vec<String> {
        let Some((_, _, query)) = self.active_at_mention() else {
            return Vec::new();
        };
        filter_workspace_files(&self.workspace_files, &query, 8)
            .into_iter()
            .map(str::to_owned)
            .collect()
    }

    pub(super) fn apply_file_mention(&mut self, rel_path: &str) {
        let Some((at_idx, col, _)) = self.active_at_mention() else {
            return;
        };
        if let Some(line) = self.composer.lines.get_mut(self.composer.row) {
            let replacement = format!("@{rel_path} ");
            line.replace_range(at_idx..col, &replacement);
            self.composer.col = at_idx + replacement.len();
        }
        self.file_sel_idx = 0;
        self.file_dismissed = false;
        self.mode = UiMode::Compose;
    }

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

    pub(super) fn extract_selected_timeline_text(&self) -> Option<String> {
        let (sx, sy, ex, ey) = self.normalized_timeline_selection()?;
        let mut out_lines: Vec<String> = Vec::new();
        for ln in &self.selectable_lines {
            if ln.content_y_bot < sy || ln.content_y_top > ey {
                continue;
            }
            let width = (ln.x_right - ln.x_left).max(1.0);
            let is_first = ln.content_y_top <= sy && sy <= ln.content_y_bot;
            let is_last = ln.content_y_top <= ey && ey <= ln.content_y_bot;
            let x0 = if is_first { sx } else { ln.x_left };
            let x1 = if is_last { ex } else { ln.x_right };
            let chars: Vec<char> = ln.text.chars().collect();
            if chars.is_empty() {
                continue;
            }
            let f0 = ((x0 - ln.x_left) / width).clamp(0.0, 1.0);
            let f1 = ((x1 - ln.x_left) / width).clamp(0.0, 1.0);
            let i0 = ((f0 * chars.len() as f32).floor() as usize).min(chars.len());
            let i1 = ((f1 * chars.len() as f32).ceil() as usize).min(chars.len());
            if i1 > i0 {
                let slice: String = chars[i0..i1].iter().collect();
                out_lines.push(slice);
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

    pub fn handle_event(&mut self, ev: WindowEvent, rt: &SdkRuntime) {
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
                                    word_bounds_x(&ln, x)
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
                    self.handle_key(keycode, modifiers, text, rt);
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
                        input: String::new(),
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

    pub(super) fn trigger_rewind(&mut self, rt: &SdkRuntime) {
        let active_id = self.active_thread().id.clone();
        let cwd = self.active_thread().cwd.clone();
        let Some(cp) = self.active_thread().checkpoints.last().cloned() else {
            self.set_toast("No turn checkpoint captured yet", true);
            return;
        };
        let other_worktrees: Vec<PathBuf> = self
            .threads
            .iter()
            .filter(|t| t.id != active_id)
            .map(|t| t.cwd.clone())
            .collect();
        let hid = self.active_thread().host_id.clone();
        rt.send(RuntimeCmd::RewindCheckpoint {
            host_id: hid,
            cwd,
            target_ref: cp.ref_name,
            other_worktrees,
        });
    }

    pub(super) fn ensure_active_pty(&mut self, rt: &SdkRuntime) {
        let tid = self.active_thread().id.clone();
        if self.ptys.contains_key(&tid) {
            return;
        }
        let hid = self.active_thread().host_id.clone();
        let cwd = self.active_thread().cwd.clone();
        if hid != "local" {
            let tx_in = rt.sender();
            let tx_rsz = rt.sender();
            let hid_in = hid.clone();
            let tid_in = tid.clone();
            let hid_rsz = hid.clone();
            let tid_rsz = tid.clone();
            let pty = EmbeddedPty::new_remote(
                100,
                14,
                move |data| {
                    let _ = tx_in.send(RuntimeCmd::PtyInput {
                        host_id: hid_in.clone(),
                        thread_id: tid_in.clone(),
                        data: data.to_vec(),
                    });
                },
                move |cols, rows| {
                    let _ = tx_rsz.send(RuntimeCmd::PtyResize {
                        host_id: hid_rsz.clone(),
                        thread_id: tid_rsz.clone(),
                        cols,
                        rows,
                    });
                },
            );
            self.ptys.insert(tid.clone(), pty);
            rt.send(RuntimeCmd::PtyOpen {
                host_id: hid,
                thread_id: tid,
                cwd,
                cols: 100,
                rows: 14,
            });
            return;
        }
        match EmbeddedPty::spawn(&cwd, 100, 14, self.waker.clone()) {
            Ok(p) => {
                self.ptys.insert(tid, p);
            }
            Err(e) => {
                self.set_toast(format!("Failed to start PTY: {e}"), true);
            }
        }
    }

    pub(super) fn delete_thread_by_id(&mut self, id: &str, rt: &SdkRuntime) {
        if self.threads.len() <= 1 {
            self.set_toast("Cannot delete the last remaining thread", true);
            return;
        }
        if let Some(pos) = self.threads.iter().position(|t| t.id == id) {
            let hid = self.threads[pos].host_id.clone();
            self.threads.remove(pos);
            if self.ptys.remove(id).is_some() && hid != "local" {
                rt.send(RuntimeCmd::PtyClose {
                    host_id: hid,
                    thread_id: id.to_owned(),
                });
            }
            if self.active_thread_idx >= self.threads.len() {
                self.active_thread_idx = self.threads.len().saturating_sub(1);
            }
            rt.send(RuntimeCmd::DeleteThread {
                thread_id: id.to_owned(),
            });
            self.set_toast("Deleted thread", false);
        }
    }

    pub(super) fn spawn_new_thread(&mut self) {
        let target_host = if self.host_filter != "all" {
            self.host_filter.clone()
        } else {
            self.active_thread().host_id.clone()
        };
        let cwd = self.active_thread().cwd.clone();
        let acct = self
            .accounts
            .iter()
            .find(|a| a.host_id == target_host)
            .map(|a| a.account_id.clone())
            .unwrap_or_else(|| self.active_thread().account_id.clone());
        let branch = SdkRuntime::detect_branch(&cwd);
        let branch_status = inspect_branch_status(&cwd);
        let id = velterm_harness::next_id("thr");
        self.threads.insert(
            0,
            ThreadView {
                id,
                host_id: target_host,
                account_id: acct.clone(),
                model: self
                    .account_by_id(&acct)
                    .and_then(|a| a.default_model.clone()),
                title: "New SDK thread".to_owned(),
                cwd,
                branch,
                native_session_id: None,
                status: ThreadStatus::Idle,
                turns: vec![TurnView {
                    is_user: false,
                    turn_id: "init".to_owned(),
                    account_id: acct,
                    model: None,
                    thinking: String::new(),
            thinking_expanded: false,
                    text: "Ready. Send a prompt below to start a native SDK turn.".to_owned(),
                    tools: Vec::new(),
                    tools_expanded: false,
                    approval: None,
                    checkpoint: None,
                }],
                checkpoints: Vec::new(),
                diff_files: Vec::new(),
                diff_comments: Vec::new(),
                scroll_y: 0.0,
                sticky_bottom: true,
                active_turn_id: None,
                queued_prompts: Vec::new(),
                branch_status,
                pending_handoff: None,
                next_suggestions: suggest_next_prompts(&NextPromptContext {
                    is_empty_thread: true,
                    ..Default::default()
                }),
                input_tokens: 0,
                output_tokens: 0,
            },
        );
        self.active_thread_idx = 0;
        self.mode = UiMode::Compose;
        self.dirty = true;
    }

    pub(super) fn spawn_worktree_thread(&mut self, branch_hint: Option<String>, rt: &SdkRuntime) {
        let base_cwd = self.active_thread().cwd.clone();
        let account_id = self.active_thread().account_id.clone();
        let driver = self
            .account_by_id(&account_id)
            .map(|a| a.driver)
            .unwrap_or(DriverKind::Claude);
        rt.send(RuntimeCmd::CreateWorktreeThread {
            base_cwd,
            account_id,
            driver,
            branch_hint,
            title_override: None,
            copied_events: Vec::new(),
            pending_handoff: None,
        });
        self.set_toast("Creating isolated git worktree...", false);
    }

    pub(super) fn fork_active_thread(
        &mut self,
        up_to_turn: Option<u32>,
        isolate_worktree: bool,
        branch_hint: Option<String>,
        rt: &SdkRuntime,
    ) {
        let src = self.active_thread().clone();
        let mut copied_turns: Vec<TurnView> = Vec::new();
        let mut assistant_turns_seen = 0u32;
        for turn in &src.turns {
            let mut cloned = turn.clone();
            cloned.approval = None;
            copied_turns.push(cloned);
            if !turn.is_user && turn.turn_id != "welcome" && turn.turn_id != "init" {
                assistant_turns_seen += 1;
                if let Some(limit) = up_to_turn
                    && assistant_turns_seen >= limit
                {
                    break;
                }
            }
        }

        let mut summary = format!(
            "Forked from thread '{}' (branch `{}`). Prior conversation context:\n",
            src.title, src.branch
        );
        let mut copied_events: Vec<NormalizedEvent> = Vec::new();
        for turn in &copied_turns {
            if turn.turn_id == "welcome" || turn.turn_id == "init" {
                continue;
            }
            if turn.is_user {
                summary.push_str(&format!("\nUser: {}\n", turn.text.trim()));
                copied_events.push(NormalizedEvent::UserPrompt {
                    turn_id: turn.turn_id.clone(),
                    account_id: turn.account_id.clone(),
                    text: turn.text.clone(),
                });
            } else {
                let snippet: String = turn.text.chars().take(1200).collect();
                summary.push_str(&format!("\nAssistant: {}\n", snippet.trim()));
                copied_events.push(NormalizedEvent::TurnStarted {
                    turn_id: turn.turn_id.clone(),
                    model: turn.model.clone(),
                    account_id: turn.account_id.clone(),
                });
                if !turn.text.is_empty() {
                    copied_events.push(NormalizedEvent::TextDelta {
                        turn_id: turn.turn_id.clone(),
                        item_id: velterm_harness::next_id("msg"),
                        chunk: turn.text.clone(),
                    });
                }
                copied_events.push(NormalizedEvent::TurnCompleted {
                    turn_id: turn.turn_id.clone(),
                    outcome: TurnOutcome::Completed,
                    error: None,
                });
            }
        }
        if summary.len() > velterm_harness::MAX_HANDOFF_SUMMARY_BYTES {
            let mut cut = velterm_harness::MAX_HANDOFF_SUMMARY_BYTES;
            while cut > 0 && !summary.is_char_boundary(cut) {
                cut -= 1;
            }
            summary.truncate(cut);
        }

        let fork_title = match up_to_turn {
            Some(n) => format!("Fork (T{n}) · {}", src.title),
            None => format!("Fork · {}", src.title),
        };
        let drv = self
            .account_by_id(&src.account_id)
            .map(|a| a.driver)
            .unwrap_or(DriverKind::Claude);

        if isolate_worktree && src.host_id == "local" {
            rt.send(RuntimeCmd::CreateWorktreeThread {
                base_cwd: src.cwd,
                account_id: src.account_id,
                driver: drv,
                branch_hint,
                title_override: Some(fork_title),
                copied_events,
                pending_handoff: Some(summary),
            });
            self.set_toast("Forking thread into isolated git worktree...", false);
            return;
        }

        let new_id = velterm_harness::next_id("thr");
        let now = velterm_core::model::now_secs() as i64;
        rt.send(RuntimeCmd::PersistThread(
            velterm_harness::store::StoredThread {
                thread_id: new_id.clone(),
                host_id: src.host_id.clone(),
                account_id: src.account_id.clone(),
                driver: drv,
                title: fork_title.clone(),
                cwd: src.cwd.to_string_lossy().into_owned(),
                branch: src.branch.clone(),
                native_session_id: None,
                updated_at: now,
            },
        ));
        if !copied_events.is_empty() {
            rt.send(RuntimeCmd::PersistEvents {
                thread_id: new_id.clone(),
                events: copied_events,
            });
        }
        self.threads.insert(
            0,
            ThreadView {
                id: new_id,
                host_id: src.host_id,
                account_id: src.account_id,
                model: src.model,
                title: fork_title,
                cwd: src.cwd.clone(),
                branch: src.branch,
                native_session_id: None,
                status: ThreadStatus::Idle,
                turns: copied_turns,
                checkpoints: Vec::new(),
                diff_files: Vec::new(),
                diff_comments: Vec::new(),
                scroll_y: 0.0,
                sticky_bottom: true,
                active_turn_id: None,
                queued_prompts: Vec::new(),
                branch_status: inspect_branch_status(&src.cwd),
                pending_handoff: Some(summary),
                next_suggestions: src.next_suggestions,
                input_tokens: 0,
                output_tokens: 0,
            },
        );
        self.active_thread_idx = 0;
        self.mode = UiMode::Compose;
        self.dirty = true;
        self.set_toast("Forked thread — send a prompt to diverge cleanly", false);
    }

    pub(super) fn handle_key(&mut self, kc: u32, mods: Modifiers, text: Option<char>, rt: &SdkRuntime) {
        self.dirty = true;

        // Cmd+C (macOS) / Ctrl+C (Linux) copies any active mouse selection in the timeline
        if mods.primary() && !mods.shift && kc == KEY_C && self.mode != UiMode::Term
            && let Some(selected) = self.extract_selected_timeline_text()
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
                            let custom = self.model_search.trim().to_owned();
                            if !custom.is_empty() {
                                self.apply_model_choice(Some(custom), rt);
                            } else {
                                self.model_popover_open = false;
                                self.mode = UiMode::Compose;
                            }
                        }
                    }
                    KEY_BACKSPACE => {
                        self.model_search.pop();
                        self.model_sel_idx = 0;
                        self.model_scroll_y = 0.0;
                    }
                    _ => {
                        if !mods.ctrl
                            && !mods.cmd
                            && !mods.alt
                            && let Some(ch) = text
                            && !ch.is_control()
                        {
                            self.model_search.push(ch);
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
                            let note = draft.input.trim().to_owned();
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
                    KEY_BACKSPACE => {
                        if let Some(d) = &mut self.diff_draft {
                            d.input.pop();
                        }
                    }
                    _ => {
                        if !mods.ctrl
                            && !mods.alt
                            && let Some(ch) = text
                            && !ch.is_control()
                            && let Some(d) = &mut self.diff_draft
                        {
                            d.input.push(ch);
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
                    if !slash_items.is_empty() {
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
                    if mods.ctrl && mods.shift && kc == KEY_V {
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

    pub(super) fn run_ex_command(&mut self, raw: &str, rt: &SdkRuntime) {
        let cmd = raw.trim().trim_start_matches(':');
        let rest = cmd
            .split_once(char::is_whitespace)
            .map(|(_, r)| r.trim())
            .unwrap_or("");
        let mut parts = cmd.split_whitespace();
        match parts.next().unwrap_or("") {
            "theme" => {
                if let Some(name) = parts.next()
                    && let Some(kind) = ThemeKind::from_name(name)
                {
                    self.theme = kind;
                    self.set_toast(format!("Theme -> {}", kind.name()), false);
                } else {
                    self.theme = self.theme.next();
                    self.set_toast(format!("Theme -> {}", self.theme.name()), false);
                }
            }
            "diff" => {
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
            }
            "modal" => {
                self.diff_open = true;
                self.diff_modal = !self.diff_modal;
            }
            "pty" | "shell" => {
                self.pty_open = !self.pty_open;
                if self.pty_open {
                    self.ensure_active_pty(rt);
                    self.mode = UiMode::Term;
                } else {
                    self.mode = UiMode::Compose;
                }
            }
            "rename" => {
                let new_title = parts.collect::<Vec<_>>().join(" ");
                if new_title.is_empty() {
                    self.set_toast("Usage: :rename <new thread title>", true);
                } else {
                    let tid = self.active_thread().id.clone();
                    self.active_thread_mut().title = new_title.clone();
                    rt.send(RuntimeCmd::RenameThread {
                        thread_id: tid,
                        title: new_title.clone(),
                    });
                    self.set_toast(format!("Renamed thread -> {new_title}"), false);
                }
            }
            "delete" => {
                let tid = self.active_thread().id.clone();
                self.delete_thread_by_id(&tid, rt);
            }
            "pair" => {
                if let (Some(code), Some(relay_url)) = (parts.next(), parts.next()) {
                    rt.send(RuntimeCmd::PairHost {
                        code: code.to_owned(),
                        relay_url: relay_url.to_owned(),
                    });
                } else {
                    self.set_toast("Usage: :pair <code> <ws://relay-host:7680>", true);
                }
            }
            "hosts" | "network" => {
                self.hosts_popover_open = !self.hosts_popover_open;
                self.acct_popover_open = false;
                self.model_popover_open = false;
            }
            "rail" => self.rail_open = !self.rail_open,
            "account" | "accounts" => {
                self.acct_popover_open = !self.acct_popover_open;
                self.model_popover_open = false;
            }
            "model" | "models" => {
                if let Some(m) = parts.next() {
                    let chosen = if m.eq_ignore_ascii_case("auto")
                        || m.eq_ignore_ascii_case("default")
                    {
                        None
                    } else {
                        Some(m.to_owned())
                    };
                    let aid = self.active_thread().account_id.clone();
                    self.active_thread_mut().model = chosen.clone();
                    if let Some(a) = self.accounts.iter_mut().find(|a| a.account_id == aid) {
                        a.default_model = chosen.clone();
                    }
                    rt.send(RuntimeCmd::SetAccountDefaultModel {
                        account_id: aid,
                        model: chosen.clone(),
                    });
                    let lbl = chosen.as_deref().unwrap_or("Auto (CLI default)");
                    self.set_toast(format!("Model -> {lbl}"), false);
                } else {
                    self.model_popover_open = !self.model_popover_open;
                    self.acct_popover_open = false;
                    self.model_scroll_y = 0.0;
                    self.model_search.clear();
                    self.model_sel_idx = 0;
                    if self.model_popover_open {
                        self.mode = UiMode::ModelSearch;
                    }
                }
            }
            "accounts-refresh" => rt.send(RuntimeCmd::RefreshAccounts),
            "add-account" => {
                if let (Some(drv_str), Some(name)) = (parts.next(), parts.next()) {
                    if let Some(driver) = DriverKind::parse(drv_str) {
                        let rest: Vec<&str> = parts.collect();
                        let (display_name, custom_dir) = if let Some(last) = rest.last()
                            && (last.starts_with('/') || last.starts_with('~'))
                        {
                            let mut name_parts = vec![name];
                            name_parts.extend_from_slice(&rest[..rest.len() - 1]);
                            let expanded = if let Some(stripped) = last.strip_prefix("~/")
                                && let Some(h) = dirs::home_dir()
                            {
                                h.join(stripped)
                            } else {
                                PathBuf::from(last)
                            };
                            (name_parts.join(" "), Some(expanded))
                        } else {
                            let mut name_parts = vec![name];
                            name_parts.extend_from_slice(&rest);
                            (name_parts.join(" "), None)
                        };
                        let hid = if self.host_filter != "all" {
                            self.host_filter.clone()
                        } else {
                            self.active_thread().host_id.clone()
                        };
                        rt.send(RuntimeCmd::CreateAccount {
                            host_id: hid,
                            driver,
                            display_name,
                            config_dir: custom_dir,
                        });
                    } else {
                        self.set_toast(
                            "Unknown driver — use: claude | agy | codex | opencode",
                            true,
                        );
                    }
                } else {
                    self.set_toast(
                        "Usage: :add-account <claude|agy|codex|opencode> <Name> [path]",
                        true,
                    );
                }
            }
            "remove-account" => {
                if let Some(aid) = parts.next() {
                    let hid = self
                        .account_by_id(aid)
                        .map(|a| a.host_id.clone())
                        .unwrap_or_else(|| "local".to_owned());
                    rt.send(RuntimeCmd::RemoveAccount {
                        host_id: hid,
                        account_id: aid.to_owned(),
                    });
                } else {
                    self.set_toast("Usage: :remove-account <account_id>", true);
                }
            }
            "login" => {
                let aid = parts
                    .next()
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.active_thread().account_id.clone());
                let hid = self
                    .account_by_id(&aid)
                    .map(|a| a.host_id.clone())
                    .unwrap_or_else(|| "local".to_owned());
                rt.send(RuntimeCmd::LoginAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            "logout" => {
                let aid = parts
                    .next()
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.active_thread().account_id.clone());
                let hid = self
                    .account_by_id(&aid)
                    .map(|a| a.host_id.clone())
                    .unwrap_or_else(|| "local".to_owned());
                rt.send(RuntimeCmd::LogoutAccount {
                    host_id: hid,
                    account_id: aid,
                });
            }
            "new" => self.spawn_new_thread(),
            "queue" => {
                let text = rest.trim();
                if text.is_empty() {
                    let n = self.active_thread().queued_prompts.len();
                    self.set_toast(
                        format!("{n} prompt(s) queued — usage: :queue <prompt>"),
                        false,
                    );
                } else {
                    let tid = self.active_thread().id.clone();
                    if self.active_thread().active_turn_id.is_some() {
                        self.active_thread_mut().queued_prompts.push(QueuedPrompt {
                            id: 0,
                            thread_id: tid.clone(),
                            prompt: text.to_owned(),
                            created_at: velterm_core::model::now_secs() as i64,
                        });
                        rt.send(RuntimeCmd::EnqueuePrompt {
                            thread_id: tid,
                            prompt: text.to_owned(),
                        });
                        let n = self.active_thread().queued_prompts.len();
                        self.set_toast(format!("Queued follow-up #{n}"), false);
                    } else {
                        self.dispatch_prompt_text(text.to_owned(), rt);
                    }
                }
            }
            "worktree" | "wt" => {
                let branch_hint = Some(rest.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                self.spawn_worktree_thread(branch_hint, rt);
            }
            "worktree-remove" | "wt-remove" => {
                let path = self.active_thread().cwd.clone();
                let force = rest.trim() == "--force" || rest.trim() == "-f";
                rt.send(RuntimeCmd::RemoveWorktree { path, force });
            }
            "fork" => {
                let up_to = rest.trim().parse::<u32>().ok();
                self.fork_active_thread(up_to, false, None, rt);
            }
            "fork-wt" => {
                let branch_hint = Some(rest.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                self.fork_active_thread(None, true, branch_hint, rt);
            }
            "rewind" => self.trigger_rewind(rt),
            "ship" | "pr" => {
                let t = self.active_thread();
                let commit_message = Some(rest.trim())
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned);
                rt.send(RuntimeCmd::ShipBranch {
                    cwd: t.cwd.clone(),
                    branch: t.branch.clone(),
                    title: t.title.clone(),
                    commit_message,
                });
                self.set_toast(format!("Shipping branch `{}`...", t.branch), false);
            }
            "add-host" => {
                if let (Some(label), Some(endpoint), Some(node_id)) =
                    (parts.next(), parts.next(), parts.next())
                {
                    rt.send(RuntimeCmd::AddHost {
                        label: label.to_owned(),
                        endpoint: endpoint.to_owned(),
                        node_id: node_id.to_owned(),
                    });
                } else {
                    self.set_toast("Usage: :add-host <label> <host:port> <sha256:...>", true);
                }
            }
            "oauth" => {
                let hid = self.active_thread().host_id.clone();
                let acct_id = parts
                    .next()
                    .map(str::to_owned)
                    .unwrap_or_else(|| self.active_thread().account_id.clone());
                rt.send(RuntimeCmd::StartRemoteOAuth {
                    host_id: hid,
                    account_id: acct_id,
                });
            }
            "vault-sync" => {
                rt.send(RuntimeCmd::SyncVault);
            }
            "stop" | "interrupt" => {
                if let Some(tid) = self.active_thread().active_turn_id.clone() {
                    rt.send(RuntimeCmd::InterruptTurn {
                        host_id: self.active_thread().host_id.clone(),
                        thread_id: self.active_thread().id.clone(),
                        turn_id: tid,
                    });
                    self.set_toast("Sent SDK interrupt", false);
                }
            }
            "q" | "quit" => self.quit = true,
            other => self.set_toast(format!("Unknown command: :{other}"), true),
        }
    }

}

fn rebuild_thread_from_hydrated(h: HydratedThread) -> ThreadView {
    let mut turns = Vec::new();
    for ev in h.events {
        match ev.event {
            NormalizedEvent::UserPrompt {
                turn_id,
                account_id,
                text,
            } => {
                turns.push(TurnView {
                    is_user: true,
                    turn_id,
                    account_id,
                    model: None,
                    thinking: String::new(),
            thinking_expanded: false,
                    text,
                    tools: Vec::new(),
                    tools_expanded: false,
                    approval: None,
                    checkpoint: None,
                });
            }
            NormalizedEvent::TurnStarted {
                turn_id,
                model,
                account_id,
            } => {
                turns.push(TurnView {
                    is_user: false,
                    turn_id,
                    account_id,
                    model,
                    thinking: String::new(),
            thinking_expanded: false,
                    text: String::new(),
                    tools: Vec::new(),
                    tools_expanded: false,
                    approval: None,
                    checkpoint: None,
                });
            }
            NormalizedEvent::TextDelta { chunk, .. } => {
                if let Some(last) = turns.last_mut() {
                    last.text.push_str(&chunk);
                }
            }
            NormalizedEvent::ThinkingDelta { chunk, .. } => {
                if let Some(last) = turns.last_mut() {
                    last.thinking.push_str(&chunk);
                }
            }
            NormalizedEvent::ToolCall {
                item_id,
                name,
                target,
                status,
                ..
            } => {
                if let Some(last) = turns.last_mut() {
                    if let Some(existing) = last.tools.iter_mut().find(|s| s.item_id == item_id) {
                        existing.status = status;
                        existing.target = target;
                    } else {
                        last.tools.push(ToolStep {
                            item_id,
                            name,
                            target,
                            status,
                            output: String::new(),
                            expanded: false,
                        });
                    }
                }
            }
            _ => {}
        }
    }
    if turns.is_empty() {
        turns.push(TurnView {
            is_user: false,
            turn_id: "hydrated".to_owned(),
            account_id: h.thread.account_id.clone(),
            model: None,
            thinking: String::new(),
            thinking_expanded: false,
            text: "Hydrated persisted thread from SQLite WAL. Send a message below to resume."
                .to_owned(),
            tools: Vec::new(),
            tools_expanded: false,
            approval: None,
            checkpoint: h.checkpoints.last().cloned(),
        });
    } else if let (Some(last_turn), Some(last_cp)) = (turns.last_mut(), h.checkpoints.last()) {
        last_turn.checkpoint = Some(last_cp.clone());
    }

    let next_suggestions = suggest_next_prompts(&NextPromptContext {
        is_empty_thread: false,
        last_assistant_text: turns.last().map(|t| t.text.clone()).unwrap_or_default(),
        files_changed: h.checkpoints.last().map(|c| c.files_changed).unwrap_or(0),
        ..Default::default()
    });

    ThreadView {
        id: h.thread.thread_id,
        host_id: h.thread.host_id,
        account_id: h.thread.account_id,
        model: None,
        title: h.thread.title,
        cwd: PathBuf::from(h.thread.cwd),
        branch: h.thread.branch,
        native_session_id: h.thread.native_session_id,
        status: ThreadStatus::Idle,
        turns,
        checkpoints: h.checkpoints,
        diff_files: Vec::new(),
        diff_comments: Vec::new(),
        scroll_y: 0.0,
        sticky_bottom: true,
        active_turn_id: None,
        queued_prompts: h.queued_prompts,
        branch_status: h.branch_status,
        pending_handoff: None,
        next_suggestions,
        input_tokens: 0,
        output_tokens: 0,
    }
}

fn is_workspace_slash_cmd(cmd: &str) -> bool {
    matches!(
        cmd,
        "theme"
            | "diff"
            | "modal"
            | "pty"
            | "shell"
            | "rail"
            | "account"
            | "accounts"
            | "accounts-refresh"
            | "model"
            | "models"
            | "add-account"
            | "remove-account"
            | "login"
            | "logout"
            | "new"
            | "queue"
            | "worktree"
            | "wt"
            | "worktree-remove"
            | "wt-remove"
            | "fork"
            | "fork-wt"
            | "rename"
            | "delete"
            | "rewind"
            | "ship"
            | "pr"
            | "pair"
            | "hosts"
            | "network"
            | "add-host"
            | "oauth"
            | "vault-sync"
            | "stop"
            | "interrupt"
            | "q"
            | "quit"
    )
}

pub(super) fn command_suggestions(query: &str) -> Vec<Suggestion> {
    let q = query.trim().trim_start_matches(':').to_ascii_lowercase();
    let items = [
        ("theme monolith", "Gallery monochrome palette"),
        ("theme atelier", "Warm anodized charcoal + Braun amber"),
        ("theme espresso", "Deep espresso + champagne brass"),
        ("theme paper", "Warm Paper light + kiln terracotta"),
        ("diff", "Toggle hidden-ref checkpoint diff inspector"),
        ("modal", "Toggle Diff Split / Fullscreen Modal mode"),
        ("pty", "Toggle auxiliary worktree shell drawer"),
        ("rail", "Toggle multi-host thread rail"),
        ("account", "Open Account Manager (live auth, quotas, login/add/remove)"),
        ("model", "Open live Model Selector (or :model <id|auto>)"),
        ("add-account ", "Create isolated account (<claude|agy|codex|opencode> <Name> [path])"),
        ("remove-account ", "Remove an account from registry (<account_id>)"),
        ("login", "Launch isolated sign-in for active (or named) account"),
        ("logout", "Sign out active (or named) isolated account"),
        ("accounts-refresh", "Re-probe live CLI auth status and quotas"),
        ("new", "Start a new SDK thread"),
        ("queue ", "Queue follow-up prompt in SQLite FIFO (:queue <prompt>)"),
        ("worktree ", "Create isolated git worktree thread (:worktree [branch])"),
        ("worktree-remove", "Remove active linked git worktree (add --force if dirty)"),
        ("fork", "Fork active thread into a sibling thread (:fork [turn])"),
        ("fork-wt ", "Fork active thread into a new isolated git worktree [branch]"),
        ("rename ", "Rename active thread (<new title>)"),
        ("delete", "Delete active thread from SQLite"),
        ("rewind", "Rewind isolated worktree to latest checkpoint"),
        ("ship ", "Auto-commit, push branch, and open/update GitHub PR [commit msg]"),
        ("pr ", "Alias for :ship (commit, push, and create/update GitHub PR)"),
        ("pair ", "Pair remote velterm-hostd via SPAKE2 (<code> <ws://relay>)"),
        ("hosts", "Open 1:N P2P Network & Hosts Inspector"),
        ("add-host ", "Pin standalone velterm-hostd (<label> <host:port> <sha256:...>)"),
        ("oauth", "Start local 127.0.0.1 OAuth callback capture"),
        ("vault-sync", "Seal E2EE Account Vault (persistent cluster.key) & sync"),
        ("stop", "Interrupt active SDK turn"),
        ("q", "Quit Velterm v2"),
    ];
    items
        .into_iter()
        .filter(|(c, d)| q.is_empty() || c.contains(&q) || d.to_ascii_lowercase().contains(&q))
        .map(|(c, d)| Suggestion::new(c, c, d))
        .collect()
}

