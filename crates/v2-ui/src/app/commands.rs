//! Prompt dispatch, slash/@file autocomplete, worktree/fork orchestration, and ex-commands.

use super::*;

impl App {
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
                cached_tokens: 0,
                cost_usd: 0.0,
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
                cached_tokens: 0,
                cost_usd: 0.0,
            },
        );
        self.active_thread_idx = 0;
        self.mode = UiMode::Compose;
        self.dirty = true;
        self.set_toast("Forked thread — send a prompt to diverge cleanly", false);
    }

    pub(super) fn trigger_handoff(&mut self, explicit_target: Option<&str>, rt: &SdkRuntime) {
        let cur_id = self.active_thread().account_id.clone();
        let target_id = match explicit_target.map(str::trim).filter(|s| !s.is_empty()) {
            Some(wanted) => self
                .accounts
                .iter()
                .find(|a| {
                    a.account_id.eq_ignore_ascii_case(wanted)
                        || a.display_name.to_ascii_lowercase().contains(&wanted.to_ascii_lowercase())
                })
                .map(|a| a.account_id.clone()),
            None => self
                .account_by_id(&cur_id)
                .and_then(|cur| select_failover_account(cur, &self.accounts))
                .map(|a| a.account_id.clone()),
        };

        let Some(to_account_id) = target_id else {
            self.set_toast(
                "No ready failover account found — add or sign in to another account",
                true,
            );
            return;
        };
        if to_account_id == cur_id {
            self.set_toast("Already using that account", false);
            return;
        }
        let t = self.active_thread();
        let mut summary = format!(
            "Continuing thread '{}' on branch `{}`.\nRecent context:\n",
            t.title, t.branch
        );
        for turn in t.turns.iter().rev().take(6).rev() {
            if turn.turn_id == "welcome" || turn.turn_id == "init" {
                continue;
            }
            let role = if turn.is_user { "User" } else { "Assistant" };
            let snippet: String = turn.text.chars().take(600).collect();
            summary.push_str(&format!("\n{role}: {}\n", snippet.trim()));
        }
        rt.send(RuntimeCmd::SwitchAccount {
            thread_id: t.id.clone(),
            from_account_id: cur_id,
            to_account_id,
            cwd: t.cwd.clone(),
            branch: t.branch.clone(),
            summary,
        });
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
                self.hosts_popover_open = false;
            }
            "usage" | "costs" => {
                self.usage_dashboard_open = !self.usage_dashboard_open;
                self.acct_popover_open = false;
                self.model_popover_open = false;
                self.hosts_popover_open = false;
                if self.usage_dashboard_open {
                    rt.send(RuntimeCmd::RefreshUsageDashboard);
                }
            }
            "handoff" | "failover" => {
                let target = Some(rest.trim()).filter(|s| !s.is_empty());
                self.trigger_handoff(target, rt);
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
            | "usage"
            | "costs"
            | "handoff"
            | "failover"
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
        ("usage", "Open Cost & Usage Breakdown Dashboard with charts"),
        ("handoff ", "Failover or hand off thread to another account (:handoff [account])"),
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

