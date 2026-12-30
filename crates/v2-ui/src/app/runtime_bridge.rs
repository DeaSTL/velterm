//! Background Tokio SDK/P2P runtime event ingestion and SQLite thread hydration.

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
                        usage: ThreadUsageTotals::default(),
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
                        cached_tokens,
                        cost_usd: reported_cost,
                    } => {
                        let drv = self
                            .accounts
                            .iter()
                            .find(|a| a.account_id == t.account_id)
                            .map(|a| a.driver)
                            .unwrap_or(DriverKind::Claude);
                        let mdl = t
                            .model
                            .as_deref()
                            .or_else(|| {
                                self.accounts
                                    .iter()
                                    .find(|a| a.account_id == t.account_id)
                                    .and_then(|a| a.default_model.as_deref())
                            })
                            .unwrap_or("");
                        let turn_cost = reported_cost
                            .filter(|&c| c > 0.0)
                            .unwrap_or_else(|| {
                                estimate_cost_usd(
                                    drv,
                                    mdl,
                                    input_tokens,
                                    output_tokens,
                                    cached_tokens,
                                )
                            });
                        t.input_tokens = t.input_tokens.saturating_add(input_tokens);
                        t.output_tokens = t.output_tokens.saturating_add(output_tokens);
                        t.cached_tokens = t.cached_tokens.saturating_add(cached_tokens);
                        t.cost_usd += turn_cost;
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
                    usage: ThreadUsageTotals::default(),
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
            RuntimeEvent::UsageDashboardReady(summary) => {
                self.usage_summary = summary;
            }
            RuntimeEvent::Notice { text, is_error } => {
                self.set_toast(text, is_error);
            }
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
        input_tokens: h.usage.input_tokens,
        output_tokens: h.usage.output_tokens,
        cached_tokens: h.usage.cached_tokens,
        cost_usd: h.usage.cost_usd,
    }
}

