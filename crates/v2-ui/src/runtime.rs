//! Off-thread Tokio SDK, multi-account auth/quota/CRUD, Git checkpoints, SQLite WAL,
//! resilient 1:N P2P/blind-relay `HostConnectionManager`, and LAN auto-discovery worker
//! bridged to Vellum's `Reactor` via `WakerSender` (0.0 idle wakeups/sec).

use base64::Engine;
use std::collections::HashMap;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;
use tokio::sync::mpsc as tokio_mpsc;
use vellum::waker::WakerSender;
use velterm_core::mesh::{ClusterKey, PairingBundle, PeerRole};
use velterm_core::model::DiffFile;
use velterm_harness::accounts::{
    IsolatedAccount, accounts_config_path, add_isolated_account_at, isolated_accounts_root,
    load_account_specs, load_or_init_accounts, remove_account_at, set_account_default_model_at,
};
use velterm_harness::auth::{login_account, logout_account, probe_account_auth};
use velterm_harness::checkpoints::{
    CheckpointRecord, capture_checkpoint, current_branch, diff_between_refs, is_git_repo,
    live_working_diff, safe_rewind_to_checkpoint,
};
use velterm_harness::models::discover_account_models;
use velterm_harness::quota::poll_account_quotas;
use velterm_harness::store::{QueuedPrompt, StoredEvent, StoredThread, VeltermStore};
use velterm_harness::usage::{
    ThreadUsageTotals, UsageDashboardSummary, UsageRecord, estimate_cost_usd,
};
use velterm_harness::worktrees::{
    BranchStatus, create_thread_worktree, inspect_branch_status, remove_thread_worktree,
};
use velterm_harness::{
    AccountDescriptor, AuthState, DriverKind, ModelOption, NormalizedEvent, PermissionMode,
    QuotaWindow, RuntimeReply, SwitchStrategy, TurnOutcome, TurnRequest, open_session_for_account,
    plan_account_switch,
};
use velterm_p2p::lan::{
    classify_endpoint, default_discovery_port, run_lan_beacon_listener, DiscoveredLanHost,
};
use velterm_p2p::manager::{
    ConnPhase, HostManagerEvent, ManagedHostHandle, spawn_host_manager,
};
use velterm_p2p::oauth_capture::{bind_local_callback, wait_for_callback};
use velterm_p2p::pair::run_spake2_pairing;
use velterm_p2p::tls::DeviceIdentity;
use velterm_p2p::vault::{
    AccountVault, build_vault_from_specs, load_or_generate_cluster_key, merge_vault_into_registry,
    pull_vault_from_peer_http, push_vault_to_peer_http,
};
use velterm_p2p::{
    HostProfile, HostRequest, HostResponse, HostRoute, RouteKind, hosts_config_path, load_hosts,
    save_hosts,
};

#[derive(Debug, Clone)]
pub struct HydratedThread {
    pub thread: StoredThread,
    pub events: Vec<StoredEvent>,
    pub checkpoints: Vec<CheckpointRecord>,
    pub queued_prompts: Vec<QueuedPrompt>,
    pub branch_status: Option<BranchStatus>,
    pub usage: ThreadUsageTotals,
}

#[derive(Debug, Clone)]
pub struct HostStatus {
    pub host_id: String,
    pub label: String,
    pub node_id: String,
    pub route_label: String,
    pub endpoint: Option<String>,
    pub rtt_ms: f32,
    pub online: bool,
    pub reconnecting: bool,
    pub reconnects: u32,
    pub accent_rgba: u32,
}

/// Commands sent from the Vellum UI main thread to the background Tokio runtime.
#[derive(Debug)]
pub enum RuntimeCmd {
    SendPrompt {
        host_id: String,
        thread_id: String,
        account_id: String,
        cwd: PathBuf,
        prompt: String,
        model: Option<String>,
        permission_mode: PermissionMode,
        resume_native_id: Option<String>,
    },
    SteerTurn {
        host_id: String,
        thread_id: String,
        turn_id: String,
        text: String,
    },
    InterruptTurn {
        host_id: String,
        thread_id: String,
        turn_id: String,
    },
    RespondApproval {
        host_id: String,
        thread_id: String,
        req_id: String,
        reply: RuntimeReply,
    },
    SwitchAccount {
        thread_id: String,
        from_account_id: String,
        to_account_id: String,
        cwd: PathBuf,
        branch: String,
        summary: String,
    },
    CreateAccount {
        host_id: String,
        driver: DriverKind,
        display_name: String,
        config_dir: Option<PathBuf>,
    },
    RemoveAccount {
        host_id: String,
        account_id: String,
    },
    LoginAccount {
        host_id: String,
        account_id: String,
    },
    LogoutAccount {
        host_id: String,
        account_id: String,
    },
    SetAccountDefaultModel {
        account_id: String,
        model: Option<String>,
    },
    RefreshAccounts,
    RefreshUsageDashboard,
    CaptureCheckpoint {
        thread_id: String,
        cwd: PathBuf,
        turn_number: u32,
        prev_ref: Option<String>,
    },
    LoadDiff {
        host_id: String,
        thread_id: String,
        cwd: PathBuf,
        from_ref: Option<String>,
        to_ref: Option<String>,
    },
    RewindCheckpoint {
        host_id: String,
        cwd: PathBuf,
        target_ref: String,
        other_worktrees: Vec<PathBuf>,
    },
    PersistThread(StoredThread),
    PersistEvents {
        thread_id: String,
        events: Vec<NormalizedEvent>,
    },
    EnqueuePrompt {
        thread_id: String,
        prompt: String,
    },
    RemoveQueuedPrompt {
        thread_id: String,
        id: i64,
    },
    ClearPromptQueue {
        thread_id: String,
    },
    CreateWorktreeThread {
        base_cwd: PathBuf,
        account_id: String,
        driver: DriverKind,
        branch_hint: Option<String>,
        title_override: Option<String>,
        copied_events: Vec<NormalizedEvent>,
        pending_handoff: Option<String>,
    },
    RemoveWorktree {
        path: PathBuf,
        force: bool,
    },
    RefreshBranchStatus {
        thread_id: String,
        cwd: PathBuf,
    },
    DeleteThread {
        thread_id: String,
    },
    RenameThread {
        thread_id: String,
        title: String,
    },
    AddHost {
        label: String,
        endpoint: String,
        node_id: String,
    },
    ReconnectHost {
        host_id: String,
    },
    PairHost {
        code: String,
        relay_url: String,
    },
    StartRemoteOAuth {
        host_id: String,
        account_id: String,
    },
    SyncVault,
    PtyOpen {
        host_id: String,
        thread_id: String,
        cwd: PathBuf,
        cols: u16,
        rows: u16,
    },
    PtyInput {
        host_id: String,
        thread_id: String,
        data: Vec<u8>,
    },
    PtyResize {
        host_id: String,
        thread_id: String,
        cols: u16,
        rows: u16,
    },
    PtyClose {
        host_id: String,
        thread_id: String,
    },
    ShipBranch {
        cwd: PathBuf,
        branch: String,
        title: String,
        commit_message: Option<String>,
    },
}

/// Events delivered back to the UI thread, always followed by `WakerSender::wake()`.
#[derive(Debug)]
pub enum RuntimeEvent {
    LocalIdentity {
        node_id: String,
        cluster_room: String,
    },
    AccountsReady(Vec<AccountDescriptor>),
    AccountAuthUpdated {
        account_id: String,
        auth_state: AuthState,
        identity_detail: Option<String>,
    },
    RemoteAccountsReady {
        host_id: String,
        accounts: Vec<AccountDescriptor>,
    },
    RemoteThreadsReady {
        host_id: String,
        threads: Vec<StoredThread>,
    },
    HydratedThreads(Vec<HydratedThread>),
    QuotasUpdated {
        account_id: String,
        quotas: Vec<QuotaWindow>,
    },
    ModelsUpdated {
        account_id: String,
        models: Vec<ModelOption>,
    },
    HostRouteStatus(HostStatus),
    HarnessEvent {
        thread_id: String,
        event: NormalizedEvent,
    },
    CheckpointCaptured {
        thread_id: String,
        record: CheckpointRecord,
    },
    DiffLoaded {
        thread_id: String,
        files: Vec<DiffFile>,
    },
    AccountSwitched {
        thread_id: String,
        to_account_id: String,
        in_place: bool,
        handoff_prompt: Option<String>,
        note: String,
    },
    RemotePtyData {
        thread_id: String,
        bytes: Vec<u8>,
    },
    RemotePtyExited {
        thread_id: String,
    },
    PromptQueueUpdated {
        thread_id: String,
        items: Vec<QueuedPrompt>,
    },
    WorktreeThreadCreated {
        thread: StoredThread,
        branch_status: Option<BranchStatus>,
        copied_events: Vec<NormalizedEvent>,
        pending_handoff: Option<String>,
    },
    BranchStatusUpdated {
        thread_id: String,
        status: BranchStatus,
    },
    UsageDashboardReady(UsageDashboardSummary),
    Notice {
        text: String,
        is_error: bool,
    },
}

type RemoteMap = Arc<tokio::sync::Mutex<HashMap<String, ManagedHostHandle>>>;
type LocalAccountsMap = Arc<tokio::sync::Mutex<HashMap<String, IsolatedAccount>>>;

pub struct SdkRuntime {
    cmd_tx: tokio_mpsc::UnboundedSender<RuntimeCmd>,
    ev_rx: mpsc::Receiver<RuntimeEvent>,
}

impl SdkRuntime {
    pub fn spawn(waker: WakerSender) -> Self {
        let (cmd_tx, mut cmd_rx) = tokio_mpsc::unbounded_channel::<RuntimeCmd>();
        let (ev_tx, ev_rx) = mpsc::channel::<RuntimeEvent>();

        let _ = std::thread::Builder::new()
            .name("velterm-v2-tokio".to_owned())
            .spawn(move || {
                let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                else {
                    return;
                };

                rt.block_on(async move {
                    let emit = |ev: RuntimeEvent| {
                        let _ = ev_tx.send(ev);
                        waker.wake();
                    };

                    let state_dir = dirs::state_dir()
                        .or_else(dirs::data_local_dir)
                        .unwrap_or_else(std::env::temp_dir)
                        .join("velterm-v2");
                    let db_path = state_dir.join("state.sqlite");
                    let store = VeltermStore::open(&db_path)
                        .or_else(|_| VeltermStore::open_in_memory())
                        .ok()
                        .map(|s| Arc::new(Mutex::new(s)));

                    let identity = Arc::new(
                        DeviceIdentity::load_or_generate(&state_dir, "velterm-v2-client").ok(),
                    );
                    let cluster_key = Arc::new(
                        load_or_generate_cluster_key(&state_dir)
                            .unwrap_or_else(|_| ClusterKey::generate()),
                    );
                    if let Some(ref dev_id) = *identity {
                        emit(RuntimeEvent::LocalIdentity {
                            node_id: dev_id.node_id.to_canonical(),
                            cluster_room: cluster_key.room_id(),
                        });
                    }

                    let remote_hosts: RemoteMap = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

                    // 1. Hydrate persisted SQLite WAL threads + replayed events + checkpoints
                    if let Some(ref db) = store
                        && let Ok(guard) = db.lock()
                        && let Ok(threads) = guard.list_threads()
                    {
                        let mut hydrated = Vec::with_capacity(threads.len());
                        for th in threads.into_iter().take(24) {
                            let events = guard.replay_events(&th.thread_id, 0).unwrap_or_default();
                            let checkpoints =
                                guard.list_checkpoints(&th.thread_id).unwrap_or_default();
                            let queued_prompts =
                                guard.list_queued_prompts(&th.thread_id).unwrap_or_default();
                            let branch_status = if th.host_id == "local" {
                                inspect_branch_status(&PathBuf::from(&th.cwd))
                            } else {
                                None
                            };
                            let usage = guard
                                .thread_usage_totals(&th.thread_id)
                                .unwrap_or_default();
                            hydrated.push(HydratedThread {
                                thread: th,
                                events,
                                checkpoints,
                                queued_prompts,
                                branch_status,
                                usage,
                            });
                        }
                        if !hydrated.is_empty() {
                            emit(RuntimeEvent::HydratedThreads(hydrated));
                        }
                        let now = velterm_core::model::now_secs() as i64;
                        if let Ok(dash) = guard.query_usage_dashboard(14, now) {
                            emit(RuntimeEvent::UsageDashboardReady(dash));
                        }
                    }

                    // 2. Load persistent ~/.config/velterm-v2/accounts.json & run REAL auth + quota + model probes
                    let accounts_vec = load_or_init_accounts("local");
                    let accounts: LocalAccountsMap = Arc::new(tokio::sync::Mutex::new(
                        accounts_vec
                            .iter()
                            .map(|a| (a.descriptor.account_id.clone(), a.clone()))
                            .collect(),
                    ));
                    emit(RuntimeEvent::AccountsReady(
                        accounts_vec.iter().map(|a| a.descriptor.clone()).collect(),
                    ));
                    spawn_account_probes(accounts_vec, ev_tx.clone(), waker.clone());

                    // 3. Central HostConnectionManager event bridge
                    let (mgr_ev_tx, mut mgr_ev_rx) =
                        tokio_mpsc::unbounded_channel::<HostManagerEvent>();
                    {
                        let ev_tx_m = ev_tx.clone();
                        let w_m = waker.clone();
                        let ck_m = Arc::clone(&cluster_key);
                        let la_m = Arc::clone(&accounts);
                        tokio::spawn(async move {
                            let mut last_thread_by_host: HashMap<String, String> = HashMap::new();
                            while let Some(mev) = mgr_ev_rx.recv().await {
                                match mev {
                                    HostManagerEvent::LinkChanged(st) => {
                                        let online = st.phase == ConnPhase::Connected;
                                        let reconnecting = matches!(
                                            st.phase,
                                            ConnPhase::Connecting | ConnPhase::Reconnecting { .. }
                                        );
                                        let _ = ev_tx_m.send(RuntimeEvent::HostRouteStatus(
                                            HostStatus {
                                                host_id: st.host_id,
                                                label: st.label,
                                                node_id: st.node_id,
                                                route_label: st.route_label,
                                                endpoint: st.endpoint,
                                                rtt_ms: st.rtt_ms,
                                                online,
                                                reconnecting,
                                                reconnects: st.reconnects,
                                                accent_rgba: st.accent_rgba,
                                            },
                                        ));
                                        w_m.wake();
                                    }
                                    HostManagerEvent::Response { host_id, response } => {
                                        handle_remote_host_response(
                                            &host_id,
                                            response,
                                            &mut last_thread_by_host,
                                            &ck_m,
                                            &la_m,
                                            &ev_tx_m,
                                            &w_m,
                                        )
                                        .await;
                                    }
                                }
                            }
                        });
                    }

                    // 4. Load pinned 1:N P2P hosts from ~/.config/velterm-v2/hosts.json & start resilient managers
                    let hosts_cfg_path = hosts_config_path();
                    let hosts_list = Arc::new(tokio::sync::Mutex::new(load_hosts(&hosts_cfg_path)));
                    if let Some(ref dev_id) = *identity {
                        let dev_arc = Arc::new(DeviceIdentity {
                            node_id: dev_id.node_id,
                            cert_der: dev_id.cert_der.clone(),
                            key_der_bytes: dev_id.key_der_bytes.clone(),
                        });
                        let initial_hosts = hosts_list.lock().await.clone();
                        for hp in initial_hosts {
                            let h = spawn_host_manager(
                                hp.clone(),
                                Arc::clone(&dev_arc),
                                Arc::clone(&cluster_key),
                                None,
                                mgr_ev_tx.clone(),
                            );
                            remote_hosts.lock().await.insert(hp.host_id, h);
                        }

                        // 5. Auto-discover ClusterKey-authenticated LAN hosts via UDP multicast beacons
                        let (lan_tx, mut lan_rx) =
                            tokio_mpsc::unbounded_channel::<DiscoveredLanHost>();
                        let ck_lan = Arc::clone(&cluster_key);
                        let self_nid = dev_arc.node_id;
                        tokio::spawn(async move {
                            let _ = run_lan_beacon_listener(
                                ck_lan,
                                self_nid,
                                default_discovery_port(),
                                lan_tx,
                            )
                            .await;
                        });
                        let remotes_lan = Arc::clone(&remote_hosts);
                        let hosts_lan = Arc::clone(&hosts_list);
                        let dev_lan = Arc::clone(&dev_arc);
                        let ck_lan2 = Arc::clone(&cluster_key);
                        let mgr_tx_lan = mgr_ev_tx.clone();
                        let ev_tx_lan = ev_tx.clone();
                        let w_lan = waker.clone();
                        tokio::spawn(async move {
                            while let Some(disc) = lan_rx.recv().await {
                                let route = HostRoute {
                                    kind: disc.route_kind,
                                    endpoint: disc.endpoint.clone(),
                                };
                                if let Some(existing) =
                                    remotes_lan.lock().await.get(&disc.host_id).cloned()
                                {
                                    existing.add_routes(vec![route]);
                                    continue;
                                }
                                let hp = HostProfile {
                                    host_id: disc.host_id.clone(),
                                    label: disc.host_id.clone(),
                                    node_id: disc.node_id.to_canonical(),
                                    routes: vec![route],
                                    accent_rgba: 0x4ade_80ff,
                                };
                                hosts_lan.lock().await.push(hp.clone());
                                let handle = spawn_host_manager(
                                    hp,
                                    Arc::clone(&dev_lan),
                                    Arc::clone(&ck_lan2),
                                    None,
                                    mgr_tx_lan.clone(),
                                );
                                remotes_lan
                                    .lock()
                                    .await
                                    .insert(disc.host_id.clone(), handle);
                                let _ = ev_tx_lan.send(RuntimeEvent::Notice {
                                    text: format!(
                                        "Auto-discovered LAN host `{}` ({})",
                                        disc.host_id, disc.endpoint
                                    ),
                                    is_error: false,
                                });
                                w_lan.wake();
                            }
                        });
                    }

                    type SessionMap = Arc<
                        tokio::sync::Mutex<
                            HashMap<String, Arc<Box<dyn velterm_harness::HarnessSession>>>,
                        >,
                    >;
                    let sessions: SessionMap = Arc::new(tokio::sync::Mutex::new(HashMap::new()));

                    while let Some(cmd) = cmd_rx.recv().await {
                        match cmd {
                            RuntimeCmd::PersistThread(th) => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let _ = guard.upsert_thread(&th);
                                }
                            }
                            RuntimeCmd::PersistEvents { thread_id, events } => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let now = velterm_core::model::now_secs() as i64;
                                    for ev in &events {
                                        let _ = guard.append_event(&thread_id, ev, now);
                                    }
                                }
                            }
                            RuntimeCmd::EnqueuePrompt { thread_id, prompt } => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let now = velterm_core::model::now_secs() as i64;
                                    let _ = guard.enqueue_prompt(&thread_id, &prompt, now);
                                    let items =
                                        guard.list_queued_prompts(&thread_id).unwrap_or_default();
                                    emit(RuntimeEvent::PromptQueueUpdated { thread_id, items });
                                }
                            }
                            RuntimeCmd::RemoveQueuedPrompt { thread_id, id } => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let _ = guard.delete_queued_prompt(id);
                                    let items =
                                        guard.list_queued_prompts(&thread_id).unwrap_or_default();
                                    emit(RuntimeEvent::PromptQueueUpdated { thread_id, items });
                                }
                            }
                            RuntimeCmd::ClearPromptQueue { thread_id } => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let _ = guard.clear_prompt_queue(&thread_id);
                                    emit(RuntimeEvent::PromptQueueUpdated {
                                        thread_id,
                                        items: Vec::new(),
                                    });
                                }
                            }
                            RuntimeCmd::CreateWorktreeThread {
                                base_cwd,
                                account_id,
                                driver,
                                branch_hint,
                                title_override,
                                copied_events,
                                pending_handoff,
                            } => {
                                let db_opt = store.clone();
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::task::spawn_blocking(move || {
                                    match create_thread_worktree(&base_cwd, branch_hint.as_deref())
                                    {
                                        Ok(wt) => {
                                            let tid = velterm_harness::next_id("thr");
                                            let now = velterm_core::model::now_secs() as i64;
                                            let title = title_override
                                                .unwrap_or_else(|| format!("WT · {}", wt.branch));
                                            let stored = StoredThread {
                                                thread_id: tid.clone(),
                                                host_id: "local".to_owned(),
                                                account_id,
                                                driver,
                                                title,
                                                cwd: wt.path.to_string_lossy().into_owned(),
                                                branch: wt.branch.clone(),
                                                native_session_id: None,
                                                updated_at: now,
                                            };
                                            if let Some(ref db) = db_opt
                                                && let Ok(guard) = db.lock()
                                            {
                                                let _ = guard.upsert_thread(&stored);
                                                for ev in &copied_events {
                                                    let _ = guard.append_event(&tid, ev, now);
                                                }
                                            }
                                            let status = inspect_branch_status(&wt.path);
                                            let _ = ev_tx.send(
                                                RuntimeEvent::WorktreeThreadCreated {
                                                    thread: stored,
                                                    branch_status: status,
                                                    copied_events,
                                                    pending_handoff,
                                                },
                                            );
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!(
                                                    "Created isolated worktree on `{}` ({})",
                                                    wt.branch,
                                                    wt.path.display()
                                                ),
                                                is_error: false,
                                            });
                                        }
                                        Err(e) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!("Worktree creation failed: {e}"),
                                                is_error: true,
                                            });
                                        }
                                    }
                                    waker.wake();
                                });
                            }
                            RuntimeCmd::RemoveWorktree { path, force } => {
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::task::spawn_blocking(move || {
                                    match remove_thread_worktree(&path, force) {
                                        Ok(()) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!(
                                                    "Removed linked worktree {}",
                                                    path.display()
                                                ),
                                                is_error: false,
                                            });
                                        }
                                        Err(e) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!("Worktree remove failed: {e}"),
                                                is_error: true,
                                            });
                                        }
                                    }
                                    waker.wake();
                                });
                            }
                            RuntimeCmd::RefreshBranchStatus { thread_id, cwd } => {
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::task::spawn_blocking(move || {
                                    if let Some(status) = inspect_branch_status(&cwd) {
                                        let _ = ev_tx.send(RuntimeEvent::BranchStatusUpdated {
                                            thread_id,
                                            status,
                                        });
                                        waker.wake();
                                    }
                                });
                            }
                            RuntimeCmd::DeleteThread { thread_id } => {
                                if let Some(old) = sessions.lock().await.remove(&thread_id) {
                                    let _ = old.shutdown().await;
                                }
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let _ = guard.delete_thread(&thread_id);
                                }
                            }
                            RuntimeCmd::RenameThread { thread_id, title } => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let _ = guard.rename_thread(&thread_id, &title);
                                }
                            }
                            RuntimeCmd::ReconnectHost { host_id } => {
                                if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned() {
                                    h.force_reconnect();
                                    emit(RuntimeEvent::Notice {
                                        text: format!("Reconnecting `{host_id}`..."),
                                        is_error: false,
                                    });
                                }
                            }
                            RuntimeCmd::CreateAccount {
                                host_id,
                                driver,
                                display_name,
                                config_dir,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::CreateAccount {
                                            driver,
                                            display_name: display_name.clone(),
                                            config_dir: config_dir
                                                .map(|p| p.to_string_lossy().into_owned()),
                                        });
                                        emit(RuntimeEvent::Notice {
                                            text: format!(
                                                "Creating isolated `{display_name}` on `{host_id}`..."
                                            ),
                                            is_error: false,
                                        });
                                    } else {
                                        emit(RuntimeEvent::Notice {
                                            text: format!("Remote host `{host_id}` is offline"),
                                            is_error: true,
                                        });
                                    }
                                    continue;
                                }

                                match add_isolated_account_at(
                                    "local",
                                    &accounts_config_path(),
                                    &isolated_accounts_root(),
                                    driver,
                                    &display_name,
                                    config_dir,
                                ) {
                                    Ok(acct) => {
                                        let id = acct.descriptor.account_id.clone();
                                        let dir_disp = acct
                                            .descriptor
                                            .config_dir_display
                                            .clone()
                                            .unwrap_or_default();
                                        let mut guard = accounts.lock().await;
                                        guard.insert(id.clone(), acct.clone());
                                        let all: Vec<AccountDescriptor> =
                                            guard.values().map(|a| a.descriptor.clone()).collect();
                                        drop(guard);
                                        emit(RuntimeEvent::AccountsReady(all));
                                        emit(RuntimeEvent::Notice {
                                            text: format!(
                                                "Created `{id}` ({dir_disp}) — click Login to sign in"
                                            ),
                                            is_error: false,
                                        });
                                        spawn_account_probes(
                                            vec![acct],
                                            ev_tx.clone(),
                                            waker.clone(),
                                        );
                                    }
                                    Err(e) => {
                                        emit(RuntimeEvent::Notice {
                                            text: format!("Create account failed: {e}"),
                                            is_error: true,
                                        });
                                    }
                                }
                            }
                            RuntimeCmd::RemoveAccount {
                                host_id,
                                account_id,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::RemoveAccount {
                                            account_id: account_id.clone(),
                                        });
                                    }
                                    continue;
                                }
                                match remove_account_at(&accounts_config_path(), &account_id) {
                                    Ok(true) => {
                                        let mut guard = accounts.lock().await;
                                        guard.remove(&account_id);
                                        let all: Vec<AccountDescriptor> =
                                            guard.values().map(|a| a.descriptor.clone()).collect();
                                        drop(guard);
                                        emit(RuntimeEvent::AccountsReady(all));
                                        emit(RuntimeEvent::Notice {
                                            text: format!("Removed account `{account_id}`"),
                                            is_error: false,
                                        });
                                    }
                                    Ok(false) => {
                                        emit(RuntimeEvent::Notice {
                                            text: format!("Account `{account_id}` not found"),
                                            is_error: true,
                                        });
                                    }
                                    Err(e) => {
                                        emit(RuntimeEvent::Notice {
                                            text: format!("Remove account failed: {e}"),
                                            is_error: true,
                                        });
                                    }
                                }
                            }
                            RuntimeCmd::LoginAccount {
                                host_id,
                                account_id,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::LoginAccount {
                                            account_id: account_id.clone(),
                                        });
                                        emit(RuntimeEvent::Notice {
                                            text: format!(
                                                "Started isolated login for `{account_id}` on `{host_id}`"
                                            ),
                                            is_error: false,
                                        });
                                    }
                                    continue;
                                }
                                let acct_opt = accounts.lock().await.get(&account_id).cloned();
                                let Some(acct) = acct_opt else {
                                    emit(RuntimeEvent::Notice {
                                        text: format!("Unknown account `{account_id}`"),
                                        is_error: true,
                                    });
                                    continue;
                                };
                                emit(RuntimeEvent::Notice {
                                    text: format!(
                                        "Launching isolated login for `{}`...",
                                        acct.descriptor.display_name
                                    ),
                                    is_error: false,
                                });
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::spawn(async move {
                                    match login_account(&acct).await {
                                        Ok(msg) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: msg,
                                                is_error: false,
                                            });
                                            waker.wake();
                                            spawn_account_probes(
                                                vec![acct],
                                                ev_tx.clone(),
                                                waker.clone(),
                                            );
                                        }
                                        Err(e) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: e.to_string(),
                                                is_error: true,
                                            });
                                            waker.wake();
                                        }
                                    }
                                });
                            }
                            RuntimeCmd::LogoutAccount {
                                host_id,
                                account_id,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::LogoutAccount {
                                            account_id: account_id.clone(),
                                        });
                                    }
                                    continue;
                                }
                                let acct_opt = accounts.lock().await.get(&account_id).cloned();
                                let Some(acct) = acct_opt else {
                                    continue;
                                };
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::spawn(async move {
                                    match logout_account(&acct).await {
                                        Ok(msg) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: msg,
                                                is_error: false,
                                            });
                                            waker.wake();
                                            spawn_account_probes(
                                                vec![acct],
                                                ev_tx.clone(),
                                                waker.clone(),
                                            );
                                        }
                                        Err(e) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: e.to_string(),
                                                is_error: true,
                                            });
                                            waker.wake();
                                        }
                                    }
                                });
                            }
                            RuntimeCmd::SetAccountDefaultModel { account_id, model } => {
                                let _ = set_account_default_model_at(
                                    &accounts_config_path(),
                                    &account_id,
                                    model.clone(),
                                );
                                if let Some(a) = accounts.lock().await.get_mut(&account_id) {
                                    a.descriptor.default_model = model;
                                }
                            }
                            RuntimeCmd::RefreshAccounts => {
                                let list: Vec<IsolatedAccount> =
                                    accounts.lock().await.values().cloned().collect();
                                spawn_account_probes(list, ev_tx.clone(), waker.clone());
                                let remotes: Vec<ManagedHostHandle> =
                                    remote_hosts.lock().await.values().cloned().collect();
                                for h in remotes {
                                    let _ = h.send(HostRequest::ListAccounts);
                                }
                                emit(RuntimeEvent::Notice {
                                    text: "Refreshing real auth status & live quotas..."
                                        .to_owned(),
                                    is_error: false,
                                });
                            }
                            RuntimeCmd::RefreshUsageDashboard => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let now = velterm_core::model::now_secs() as i64;
                                    if let Ok(dash) = guard.query_usage_dashboard(14, now) {
                                        emit(RuntimeEvent::UsageDashboardReady(dash));
                                    }
                                }
                            }
                            RuntimeCmd::SendPrompt {
                                host_id,
                                thread_id,
                                account_id,
                                cwd,
                                prompt,
                                model,
                                permission_mode,
                                resume_native_id,
                            } => {
                                if let Some(ref db) = store
                                    && let Ok(guard) = db.lock()
                                {
                                    let now = velterm_core::model::now_secs() as i64;
                                    let _ = guard.append_event(
                                        &thread_id,
                                        &NormalizedEvent::UserPrompt {
                                            turn_id: velterm_harness::next_id("usr"),
                                            account_id: account_id.clone(),
                                            text: prompt.clone(),
                                        },
                                        now,
                                    );
                                }
                                if host_id != "local" {
                                    let handle = remote_hosts.lock().await.get(&host_id).cloned();
                                    match handle {
                                        Some(h) => {
                                            if let Err(e) = h.send(HostRequest::SendPrompt {
                                                thread_id: thread_id.clone(),
                                                account_id,
                                                cwd: cwd.to_string_lossy().into_owned(),
                                                prompt,
                                                model,
                                                permission_mode,
                                            }) {
                                                emit(RuntimeEvent::Notice {
                                                    text: format!(
                                                        "Remote host `{host_id}` error: {e}"
                                                    ),
                                                    is_error: true,
                                                });
                                            }
                                        }
                                        None => {
                                            emit(RuntimeEvent::Notice {
                                                text: format!("Remote host `{host_id}` is offline"),
                                                is_error: true,
                                            });
                                        }
                                    }
                                    continue;
                                }

                                let acct_opt = accounts.lock().await.get(&account_id).cloned();
                                let Some(account) = acct_opt else {
                                    emit(RuntimeEvent::Notice {
                                        text: format!(
                                            "Account `{account_id}` not configured locally"
                                        ),
                                        is_error: true,
                                    });
                                    emit(RuntimeEvent::HarnessEvent {
                                        thread_id,
                                        event: NormalizedEvent::TurnCompleted {
                                            turn_id: velterm_harness::next_id("turn"),
                                            outcome: TurnOutcome::Failed,
                                            error: Some(format!(
                                                "Account `{account_id}` unavailable locally"
                                            )),
                                        },
                                    });
                                    continue;
                                };

                                let sessions = Arc::clone(&sessions);
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                let store = store.clone();
                                tokio::spawn(async move {
                                    let send_ev = |ev: RuntimeEvent| {
                                        let _ = ev_tx.send(ev);
                                        waker.wake();
                                    };

                                    let existing = sessions.lock().await.get(&thread_id).cloned();
                                    let session = match existing {
                                        Some(s) => s,
                                        None => {
                                            match open_session_for_account(
                                                &account,
                                                &cwd,
                                                resume_native_id.as_deref(),
                                            )
                                            .await
                                            {
                                                Ok(s) => {
                                                    let arc_s = Arc::new(s);
                                                    let mut rx = arc_s.subscribe();
                                                    let tid_sub = thread_id.clone();
                                                    let tx_sub = ev_tx.clone();
                                                    let w_sub = waker.clone();
                                                    let st_sub = store.clone();
                                                    let default_acct = account.descriptor.account_id.clone();
                                                    let default_drv = account.descriptor.driver;
                                                    let default_mdl = account
                                                        .descriptor
                                                        .default_model
                                                        .clone()
                                                        .unwrap_or_default();
                                                    tokio::spawn(async move {
                                                        let mut cur_acct = default_acct;
                                                        let mut cur_model = default_mdl;
                                                        while let Ok(ev) = rx.recv().await {
                                                            if let NormalizedEvent::TurnStarted {
                                                                ref model,
                                                                ref account_id,
                                                                ..
                                                            } = ev
                                                            {
                                                                if !account_id.is_empty() {
                                                                    cur_acct = account_id.clone();
                                                                }
                                                                if let Some(m) = model {
                                                                    cur_model = m.clone();
                                                                }
                                                            }
                                                            if !matches!(
                                                                ev,
                                                                NormalizedEvent::CmdOutputDelta { .. }
                                                            ) && let Some(ref db) = st_sub
                                                                && let Ok(g) = db.lock()
                                                            {
                                                                let now =
                                                                    velterm_core::model::now_secs()
                                                                        as i64;
                                                                let _ = g.append_event(
                                                                    &tid_sub, &ev, now,
                                                                );
                                                                if let NormalizedEvent::UsageUpdated {
                                                                    input_tokens,
                                                                    output_tokens,
                                                                    cached_tokens,
                                                                    cost_usd: reported_cost,
                                                                } = ev
                                                                {
                                                                    let cost_usd = reported_cost
                                                                        .filter(|&c| c > 0.0)
                                                                        .unwrap_or_else(|| {
                                                                            estimate_cost_usd(
                                                                                default_drv,
                                                                                &cur_model,
                                                                                input_tokens,
                                                                                output_tokens,
                                                                                cached_tokens,
                                                                            )
                                                                        });
                                                                    let _ = g.record_usage(&UsageRecord {
                                                                        thread_id: tid_sub.clone(),
                                                                        account_id: cur_acct.clone(),
                                                                        driver: default_drv,
                                                                        model: cur_model.clone(),
                                                                        input_tokens,
                                                                        output_tokens,
                                                                        cached_tokens,
                                                                        cost_usd,
                                                                        created_at: now,
                                                                    });
                                                                    if let Ok(dash) =
                                                                        g.query_usage_dashboard(14, now)
                                                                    {
                                                                        let _ = tx_sub.send(
                                                                            RuntimeEvent::UsageDashboardReady(
                                                                                dash,
                                                                            ),
                                                                        );
                                                                    }
                                                                }
                                                            }
                                                            let _ = tx_sub.send(
                                                                RuntimeEvent::HarnessEvent {
                                                                    thread_id: tid_sub.clone(),
                                                                    event: ev,
                                                                },
                                                            );
                                                            w_sub.wake();
                                                        }
                                                    });
                                                    sessions.lock().await.insert(
                                                        thread_id.clone(),
                                                        Arc::clone(&arc_s),
                                                    );
                                                    arc_s
                                                }
                                                Err(e) => {
                                                    send_ev(RuntimeEvent::Notice {
                                                        text: format!("Failed to start SDK: {e}"),
                                                        is_error: true,
                                                    });
                                                    send_ev(RuntimeEvent::HarnessEvent {
                                                        thread_id,
                                                        event: NormalizedEvent::TurnCompleted {
                                                            turn_id: velterm_harness::next_id(
                                                                "turn",
                                                            ),
                                                            outcome: TurnOutcome::Failed,
                                                            error: Some(e.to_string()),
                                                        },
                                                    });
                                                    return;
                                                }
                                            }
                                        }
                                    };

                                    if let Err(e) = session
                                        .start_turn(TurnRequest {
                                            prompt,
                                            model,
                                            permission_mode,
                                        })
                                        .await
                                    {
                                        send_ev(RuntimeEvent::Notice {
                                            text: format!("SDK turn failed: {e}"),
                                            is_error: true,
                                        });
                                    }
                                });
                            }
                            RuntimeCmd::SteerTurn {
                                host_id,
                                thread_id,
                                turn_id,
                                text,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::SteerTurn {
                                            thread_id,
                                            turn_id,
                                            text,
                                        });
                                    }
                                    continue;
                                }
                                if let Some(s) = sessions.lock().await.get(&thread_id).cloned() {
                                    let ev_tx = ev_tx.clone();
                                    let waker = waker.clone();
                                    tokio::spawn(async move {
                                        if let Err(e) = s.steer_turn(&turn_id, text).await {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!("Steer failed: {e}"),
                                                is_error: true,
                                            });
                                            waker.wake();
                                        }
                                    });
                                }
                            }
                            RuntimeCmd::InterruptTurn {
                                host_id,
                                thread_id,
                                turn_id,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::InterruptTurn {
                                            thread_id,
                                            turn_id,
                                        });
                                    }
                                    continue;
                                }
                                if let Some(s) = sessions.lock().await.get(&thread_id).cloned() {
                                    tokio::spawn(async move {
                                        let _ = s.interrupt_turn(&turn_id).await;
                                    });
                                }
                            }
                            RuntimeCmd::RespondApproval {
                                host_id,
                                thread_id,
                                req_id,
                                reply,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::RespondApproval {
                                            thread_id,
                                            req_id,
                                            reply,
                                        });
                                    }
                                    continue;
                                }
                                if let Some(s) = sessions.lock().await.get(&thread_id).cloned() {
                                    let ev_tx = ev_tx.clone();
                                    let waker = waker.clone();
                                    tokio::spawn(async move {
                                        if let Err(e) = s.respond_request(&req_id, reply).await {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!("Approval reply failed: {e}"),
                                                is_error: true,
                                            });
                                            waker.wake();
                                        }
                                    });
                                }
                            }
                            RuntimeCmd::SwitchAccount {
                                thread_id,
                                from_account_id,
                                to_account_id,
                                cwd,
                                branch,
                                summary,
                            } => {
                                if let Some(old) = sessions.lock().await.remove(&thread_id) {
                                    let _ = old.shutdown().await;
                                }
                                let (from_desc, to_desc) = {
                                    let g = accounts.lock().await;
                                    (
                                        g.get(&from_account_id).map(|a| a.descriptor.clone()),
                                        g.get(&to_account_id).map(|a| a.descriptor.clone()),
                                    )
                                };
                                let (in_place, handoff_prompt, note) = match (from_desc, to_desc) {
                                    (Some(f), Some(t)) => {
                                        let patch = live_working_diff(&cwd)
                                            .map(|v| {
                                                v.iter()
                                                    .take(12)
                                                    .map(|d| {
                                                        format!(
                                                            "{} (+{} -{})",
                                                            d.path, d.additions, d.deletions
                                                        )
                                                    })
                                                    .collect::<Vec<_>>()
                                                    .join("\n")
                                            })
                                            .unwrap_or_default();
                                        match plan_account_switch(
                                            &f, &t, summary, &branch, "HEAD", patch,
                                        ) {
                                            SwitchStrategy::InPlaceAccountSwap { .. } => (
                                                true,
                                                None,
                                                format!(
                                                    "In-place Shadow Home swap -> {} (0 context lost)",
                                                    t.display_name
                                                ),
                                            ),
                                            SwitchStrategy::PortableHandoff(bundle) => {
                                                let mut ctx = format!(
                                                    "[Velterm Cross-Account Handoff from `{}` -> `{}` on branch `{}`]\n{}\n",
                                                    f.account_id,
                                                    bundle.target_account_id,
                                                    bundle.branch,
                                                    bundle.summary_markdown
                                                );
                                                if !bundle.uncommitted_patch.is_empty() {
                                                    ctx.push_str("\nModified files:\n");
                                                    ctx.push_str(&bundle.uncommitted_patch);
                                                    ctx.push('\n');
                                                }
                                                let sz = ctx.len();
                                                (
                                                    false,
                                                    Some(ctx),
                                                    format!(
                                                        "Armed {sz} B handoff context -> {} (injected on next turn)",
                                                        t.display_name
                                                    ),
                                                )
                                            }
                                        }
                                    }
                                    _ => (
                                        false,
                                        None,
                                        format!("Switched account -> {to_account_id}"),
                                    ),
                                };
                                emit(RuntimeEvent::AccountSwitched {
                                    thread_id,
                                    to_account_id,
                                    in_place,
                                    handoff_prompt,
                                    note,
                                });
                            }
                            RuntimeCmd::CaptureCheckpoint {
                                thread_id,
                                cwd,
                                turn_number,
                                prev_ref,
                            } => {
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                let store = store.clone();
                                tokio::task::spawn_blocking(move || {
                                    if !is_git_repo(&cwd) {
                                        return;
                                    }
                                    if let Ok(rec) = capture_checkpoint(
                                        &cwd,
                                        &thread_id,
                                        turn_number,
                                        prev_ref.as_deref(),
                                    ) {
                                        if let Some(ref db) = store
                                            && let Ok(g) = db.lock()
                                        {
                                            let _ = g.save_checkpoint(&rec);
                                        }
                                        let _ = ev_tx.send(RuntimeEvent::CheckpointCaptured {
                                            thread_id,
                                            record: rec,
                                        });
                                        waker.wake();
                                    }
                                });
                            }
                            RuntimeCmd::LoadDiff {
                                host_id,
                                thread_id,
                                cwd,
                                from_ref,
                                to_ref,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::GetDiff {
                                            cwd: cwd.to_string_lossy().into_owned(),
                                            from_ref,
                                            to_ref,
                                        });
                                    }
                                    continue;
                                }
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::task::spawn_blocking(move || {
                                    let files = match (from_ref.as_deref(), to_ref.as_deref()) {
                                        (Some(a), Some(b)) => {
                                            diff_between_refs(&cwd, a, b).unwrap_or_default()
                                        }
                                        _ => live_working_diff(&cwd).unwrap_or_default(),
                                    };
                                    let _ =
                                        ev_tx.send(RuntimeEvent::DiffLoaded { thread_id, files });
                                    waker.wake();
                                });
                            }
                            RuntimeCmd::RewindCheckpoint {
                                host_id,
                                cwd,
                                target_ref,
                                other_worktrees,
                            } => {
                                if host_id != "local" {
                                    if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned()
                                    {
                                        let _ = h.send(HostRequest::Rewind {
                                            cwd: cwd.to_string_lossy().into_owned(),
                                            target_ref,
                                        });
                                    }
                                    continue;
                                }
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::task::spawn_blocking(move || {
                                    let res = safe_rewind_to_checkpoint(
                                        &cwd,
                                        &target_ref,
                                        &other_worktrees,
                                    );
                                    let (text, is_error) = match res {
                                        Ok(()) => {
                                            (format!("Rewound worktree to {target_ref}"), false)
                                        }
                                        Err(e) => (format!("Rewind blocked: {e}"), true),
                                    };
                                    let _ = ev_tx.send(RuntimeEvent::Notice { text, is_error });
                                    waker.wake();
                                });
                            }
                            RuntimeCmd::AddHost {
                                label,
                                endpoint,
                                node_id,
                            } => {
                                let kind = classify_endpoint(&endpoint);
                                let host_id = label.to_ascii_lowercase().replace(' ', "-");
                                let hp = HostProfile {
                                    host_id: host_id.clone(),
                                    label: label.clone(),
                                    node_id,
                                    routes: vec![HostRoute { kind, endpoint }],
                                    accent_rgba: 0x6cb0_ffff,
                                };
                                let mut list = hosts_list.lock().await;
                                list.retain(|h| h.host_id != host_id);
                                list.push(hp.clone());
                                let _ = save_hosts(&hosts_cfg_path, &list);
                                drop(list);
                                if let Some(old) = remote_hosts.lock().await.remove(&host_id) {
                                    old.shutdown();
                                }
                                if let Some(ref dev_id) = *identity {
                                    let dev_arc = Arc::new(DeviceIdentity {
                                        node_id: dev_id.node_id,
                                        cert_der: dev_id.cert_der.clone(),
                                        key_der_bytes: dev_id.key_der_bytes.clone(),
                                    });
                                    let h = spawn_host_manager(
                                        hp,
                                        dev_arc,
                                        Arc::clone(&cluster_key),
                                        None,
                                        mgr_ev_tx.clone(),
                                    );
                                    remote_hosts.lock().await.insert(host_id, h);
                                }
                                emit(RuntimeEvent::Notice {
                                    text: format!("Pinned P2P host `{label}` — racing routes..."),
                                    is_error: false,
                                });
                            }
                            RuntimeCmd::PairHost { code, relay_url } => {
                                let id_opt = Arc::clone(&identity);
                                let hosts_list_p = Arc::clone(&hosts_list);
                                let hosts_cfg_p = hosts_cfg_path.clone();
                                let state_dir_p = state_dir.clone();
                                let remotes_p = Arc::clone(&remote_hosts);
                                let mgr_tx_p = mgr_ev_tx.clone();
                                let ck_p = Arc::clone(&cluster_key);
                                let ev_tx_p = ev_tx.clone();
                                let w_p = waker.clone();
                                emit(RuntimeEvent::Notice {
                                    text: format!("Joining SPAKE2 pairing room `{code}`..."),
                                    is_error: false,
                                });
                                tokio::spawn(async move {
                                    let Some(ref dev_id) = *id_opt else {
                                        return;
                                    };
                                    let local_bundle = PairingBundle {
                                        node_id: dev_id.node_id,
                                        name: "velterm-v2-client".to_owned(),
                                        role: PeerRole::Client,
                                        addrs: Vec::new(),
                                        cluster_key_hex: None,
                                        relay_url: Some(relay_url.clone()),
                                        relay_token: None,
                                    };
                                    match run_spake2_pairing(
                                        &relay_url,
                                        None,
                                        &code,
                                        false,
                                        &local_bundle,
                                        Duration::from_secs(60),
                                    )
                                    .await
                                    {
                                        Ok(peer) => {
                                            let active_ck = if let Some(ref ck_hex) =
                                                peer.cluster_key_hex
                                                && let Ok(parsed) = ClusterKey::from_hex(ck_hex)
                                            {
                                                let ck_path = state_dir_p.join("cluster.key");
                                                let _ = std::fs::write(
                                                    &ck_path,
                                                    format!("{ck_hex}\n"),
                                                );
                                                Arc::new(parsed)
                                            } else {
                                                ck_p
                                            };
                                            let mut routes: Vec<HostRoute> = peer
                                                .addrs
                                                .iter()
                                                .map(|ep| HostRoute {
                                                    kind: classify_endpoint(ep),
                                                    endpoint: ep.clone(),
                                                })
                                                .collect();
                                            routes.push(HostRoute {
                                                kind: RouteKind::BlindRelay,
                                                endpoint: relay_url.clone(),
                                            });
                                            let hid =
                                                peer.name.to_ascii_lowercase().replace(' ', "-");
                                            let hp = HostProfile {
                                                host_id: hid.clone(),
                                                label: peer.name.clone(),
                                                node_id: peer.node_id.to_canonical(),
                                                routes,
                                                accent_rgba: 0x6cb0_ffff,
                                            };
                                            {
                                                let mut list = hosts_list_p.lock().await;
                                                list.retain(|h| h.host_id != hid);
                                                list.push(hp.clone());
                                                let _ = save_hosts(&hosts_cfg_p, &list);
                                            }
                                            if let Some(old) = remotes_p.lock().await.remove(&hid) {
                                                old.shutdown();
                                            }
                                            let dev_arc = Arc::new(DeviceIdentity {
                                                node_id: dev_id.node_id,
                                                cert_der: dev_id.cert_der.clone(),
                                                key_der_bytes: dev_id.key_der_bytes.clone(),
                                            });
                                            let h = spawn_host_manager(
                                                hp,
                                                dev_arc,
                                                active_ck,
                                                peer.relay_token,
                                                mgr_tx_p,
                                            );
                                            remotes_p.lock().await.insert(hid, h);
                                            let _ = ev_tx_p.send(RuntimeEvent::Notice {
                                                text: format!(
                                                    "Paired host `{}` via SPAKE2 — connecting mTLS...",
                                                    peer.name
                                                ),
                                                is_error: false,
                                            });
                                            w_p.wake();
                                        }
                                        Err(e) => {
                                            let _ = ev_tx_p.send(RuntimeEvent::Notice {
                                                text: format!("SPAKE2 pairing failed: {e}"),
                                                is_error: true,
                                            });
                                            w_p.wake();
                                        }
                                    }
                                });
                            }
                            RuntimeCmd::StartRemoteOAuth {
                                host_id,
                                account_id,
                            } => {
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                let remote_hosts = Arc::clone(&remote_hosts);
                                tokio::spawn(async move {
                                    match bind_local_callback(0).await {
                                        Ok((uri, listener)) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!(
                                                    "OAuth listener ready for {account_id} at {uri}"
                                                ),
                                                is_error: false,
                                            });
                                            waker.wake();
                                            match wait_for_callback(
                                                listener,
                                                Duration::from_secs(120),
                                            )
                                            .await
                                            {
                                                Ok(cb) => {
                                                    let mut forwarded = false;
                                                    if host_id != "local"
                                                        && let Some(h) = remote_hosts
                                                            .lock()
                                                            .await
                                                            .get(&host_id)
                                                            .cloned()
                                                    {
                                                        forwarded = h
                                                            .send(
                                                                HostRequest::ForwardOAuthCallback {
                                                                    account_id: account_id.clone(),
                                                                    code: cb.code.clone(),
                                                                    state: cb.state.clone(),
                                                                },
                                                            )
                                                            .is_ok();
                                                    }
                                                    let note = if forwarded {
                                                        format!(
                                                            "Forwarded OAuth code for {account_id} to `{host_id}` over mTLS"
                                                        )
                                                    } else {
                                                        format!(
                                                            "Captured OAuth code ({} chars) for {account_id}",
                                                            cb.code.len()
                                                        )
                                                    };
                                                    let _ = ev_tx.send(RuntimeEvent::Notice {
                                                        text: note,
                                                        is_error: false,
                                                    });
                                                    waker.wake();
                                                }
                                                Err(e) => {
                                                    let _ = ev_tx.send(RuntimeEvent::Notice {
                                                        text: format!("OAuth capture ended: {e}"),
                                                        is_error: true,
                                                    });
                                                    waker.wake();
                                                }
                                            }
                                        }
                                        Err(e) => {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!("OAuth bind failed: {e}"),
                                                is_error: true,
                                            });
                                            waker.wake();
                                        }
                                    }
                                });
                            }
                            RuntimeCmd::PtyOpen {
                                host_id,
                                thread_id,
                                cwd,
                                cols,
                                rows,
                            } => {
                                if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned() {
                                    let _ = h.send(HostRequest::PtyOpen {
                                        thread_id,
                                        cwd: cwd.to_string_lossy().into_owned(),
                                        cols,
                                        rows,
                                    });
                                }
                            }
                            RuntimeCmd::PtyInput {
                                host_id,
                                thread_id,
                                data,
                            } => {
                                if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned() {
                                    let data_b64 =
                                        base64::engine::general_purpose::STANDARD.encode(&data);
                                    let _ = h.send(HostRequest::PtyInput {
                                        thread_id,
                                        data_b64,
                                    });
                                }
                            }
                            RuntimeCmd::PtyResize {
                                host_id,
                                thread_id,
                                cols,
                                rows,
                            } => {
                                if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned() {
                                    let _ = h.send(HostRequest::PtyResize {
                                        thread_id,
                                        cols,
                                        rows,
                                    });
                                }
                            }
                            RuntimeCmd::PtyClose { host_id, thread_id } => {
                                if let Some(h) = remote_hosts.lock().await.get(&host_id).cloned() {
                                    let _ = h.send(HostRequest::PtyClose { thread_id });
                                }
                            }
                            RuntimeCmd::SyncVault => {
                                let specs = load_account_specs(&accounts_config_path());
                                let vault = build_vault_from_specs(&specs, 1);
                                let sealed = vault.seal_b64(&cluster_key);
                                let remote_hosts = Arc::clone(&remote_hosts);
                                let hosts_snapshot = hosts_list.lock().await.clone();
                                let ck_v = Arc::clone(&cluster_key);
                                let la_v = Arc::clone(&accounts);
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::spawn(async move {
                                    let Ok(blob) = sealed else {
                                        let _ = ev_tx.send(RuntimeEvent::Notice {
                                            text: "Failed to seal E2EE Account Vault".to_owned(),
                                            is_error: true,
                                        });
                                        waker.wake();
                                        return;
                                    };
                                    let handles: Vec<ManagedHostHandle> =
                                        remote_hosts.lock().await.values().cloned().collect();
                                    let mut pushed = 0usize;
                                    for h in &handles {
                                        if h.send(HostRequest::PushVaultBlob {
                                            ciphertext_b64: blob.clone(),
                                        })
                                        .is_ok()
                                        {
                                            let _ = h.send(HostRequest::PullVaultBlob);
                                            pushed += 1;
                                        }
                                    }

                                    // Also push & pull via any configured velterm-peer blind relay URL
                                    let mut relay_urls: Vec<String> = hosts_snapshot
                                        .iter()
                                        .flat_map(|hp| hp.routes.iter())
                                        .filter(|r| r.kind == RouteKind::BlindRelay)
                                        .map(|r| r.endpoint.clone())
                                        .collect();
                                    relay_urls.sort();
                                    relay_urls.dedup();
                                    let mut relay_ok = 0usize;
                                    for rurl in &relay_urls {
                                        if let Ok(Some(remote_ct)) = pull_vault_from_peer_http(
                                            rurl,
                                            None,
                                            &ck_v,
                                            Duration::from_secs(3),
                                        )
                                        .await
                                            && let Ok(rv) = AccountVault::open_b64(&remote_ct, &ck_v)
                                            && let Ok(added) = merge_vault_into_registry(
                                                &rv,
                                                "local",
                                                &accounts_config_path(),
                                                &isolated_accounts_root(),
                                            )
                                            && added > 0
                                        {
                                            let reloaded = load_or_init_accounts("local");
                                            let mut g = la_v.lock().await;
                                            g.clear();
                                            for a in &reloaded {
                                                g.insert(
                                                    a.descriptor.account_id.clone(),
                                                    a.clone(),
                                                );
                                            }
                                            drop(g);
                                            let _ = ev_tx.send(RuntimeEvent::AccountsReady(
                                                reloaded
                                                    .iter()
                                                    .map(|a| a.descriptor.clone())
                                                    .collect(),
                                            ));
                                        }
                                        if push_vault_to_peer_http(
                                            rurl,
                                            None,
                                            &ck_v,
                                            &blob,
                                            Duration::from_secs(3),
                                        )
                                        .await
                                        .is_ok()
                                        {
                                            relay_ok += 1;
                                        }
                                    }

                                    let _ = ev_tx.send(RuntimeEvent::Notice {
                                        text: format!(
                                            "E2EE Vault ({} profiles, {} B) synced: {pushed}/{} host(s), {relay_ok}/{} relay(s)",
                                            specs.len(),
                                            blob.len(),
                                            handles.len(),
                                            relay_urls.len()
                                        ),
                                        is_error: false,
                                    });
                                    waker.wake();
                                });
                            }
                            RuntimeCmd::ShipBranch {
                                cwd,
                                branch,
                                title,
                                commit_message,
                            } => {
                                let ev_tx = ev_tx.clone();
                                let waker = waker.clone();
                                tokio::spawn(async move {
                                    // 1. Auto-commit dirty changes when present so :ship/:pr actually ships work
                                    let status_out = tokio::process::Command::new("git")
                                        .args(["status", "--porcelain=v1"])
                                        .current_dir(&cwd)
                                        .stdin(Stdio::null())
                                        .output()
                                        .await;
                                    let mut committed = false;
                                    if let Ok(st) = status_out
                                        && st.status.success()
                                        && !String::from_utf8_lossy(&st.stdout).trim().is_empty()
                                    {
                                        let add = tokio::process::Command::new("git")
                                            .args(["add", "-A"])
                                            .current_dir(&cwd)
                                            .stdin(Stdio::null())
                                            .output()
                                            .await;
                                        if let Err(e) = add {
                                            let _ = ev_tx.send(RuntimeEvent::Notice {
                                                text: format!("git add failed: {e}"),
                                                is_error: true,
                                            });
                                            waker.wake();
                                            return;
                                        }
                                        let msg = commit_message
                                            .as_deref()
                                            .map(str::trim)
                                            .filter(|s| !s.is_empty())
                                            .unwrap_or(&title);
                                        let commit = tokio::process::Command::new("git")
                                            .args(["commit", "-m", msg])
                                            .current_dir(&cwd)
                                            .stdin(Stdio::null())
                                            .output()
                                            .await;
                                        match commit {
                                            Ok(c) if c.status.success() => committed = true,
                                            Ok(c) => {
                                                let _ = ev_tx.send(RuntimeEvent::Notice {
                                                    text: format!(
                                                        "git commit failed: {}",
                                                        String::from_utf8_lossy(&c.stderr).trim()
                                                    ),
                                                    is_error: true,
                                                });
                                                waker.wake();
                                                return;
                                            }
                                            Err(e) => {
                                                let _ = ev_tx.send(RuntimeEvent::Notice {
                                                    text: format!("git commit error: {e}"),
                                                    is_error: true,
                                                });
                                                waker.wake();
                                                return;
                                            }
                                        }
                                    }

                                    // 2. Push branch with upstream tracking
                                    let push = tokio::process::Command::new("git")
                                        .args(["push", "-u", "origin", &branch])
                                        .current_dir(&cwd)
                                        .stdin(Stdio::null())
                                        .output()
                                        .await;
                                    let commit_prefix = if committed { "Committed & " } else { "" };
                                    let msg = match push {
                                        Ok(o) if o.status.success() => {
                                            // 3. Check if PR already exists, otherwise create it
                                            let existing = tokio::process::Command::new("gh")
                                                .args(["pr", "view", "--json", "url", "-q", ".url"])
                                                .current_dir(&cwd)
                                                .stdin(Stdio::null())
                                                .output()
                                                .await;
                                            if let Ok(ex) = existing
                                                && ex.status.success()
                                                && !String::from_utf8_lossy(&ex.stdout)
                                                    .trim()
                                                    .is_empty()
                                            {
                                                (
                                                    format!(
                                                        "{commit_prefix}updated PR: {}",
                                                        String::from_utf8_lossy(&ex.stdout).trim()
                                                    ),
                                                    false,
                                                )
                                            } else {
                                                let pr = tokio::process::Command::new("gh")
                                                    .args([
                                                        "pr",
                                                        "create",
                                                        "--title",
                                                        &title,
                                                        "--body",
                                                        "Shipped from Velterm v2 native SDK workspace.",
                                                    ])
                                                    .current_dir(&cwd)
                                                    .stdin(Stdio::null())
                                                    .output()
                                                    .await;
                                                match pr {
                                                    Ok(p) if p.status.success() => (
                                                        format!(
                                                            "{commit_prefix}shipped PR: {}",
                                                            String::from_utf8_lossy(&p.stdout)
                                                                .trim()
                                                        ),
                                                        false,
                                                    ),
                                                    Ok(p) => (
                                                        format!(
                                                            "{commit_prefix}pushed {branch}; gh pr: {}",
                                                            String::from_utf8_lossy(&p.stderr)
                                                                .trim()
                                                        ),
                                                        false,
                                                    ),
                                                    Err(e) => (
                                                        format!(
                                                            "{commit_prefix}pushed {branch} (gh unavailable: {e})"
                                                        ),
                                                        false,
                                                    ),
                                                }
                                            }
                                        }
                                        Ok(o) => (
                                            format!(
                                                "git push failed: {}",
                                                String::from_utf8_lossy(&o.stderr).trim()
                                            ),
                                            true,
                                        ),
                                        Err(e) => (format!("git push error: {e}"), true),
                                    };
                                    let _ = ev_tx.send(RuntimeEvent::Notice {
                                        text: msg.0,
                                        is_error: msg.1,
                                    });
                                    waker.wake();
                                });
                            }
                        }
                    }
                });
            });

        Self { cmd_tx, ev_rx }
    }

    pub fn send(&self, cmd: RuntimeCmd) {
        let _ = self.cmd_tx.send(cmd);
    }

    pub fn sender(&self) -> tokio_mpsc::UnboundedSender<RuntimeCmd> {
        self.cmd_tx.clone()
    }

    pub fn drain_events(&self) -> Vec<RuntimeEvent> {
        let mut out = Vec::new();
        while let Ok(ev) = self.ev_rx.try_recv() {
            out.push(ev);
        }
        out
    }

    pub fn detect_branch(cwd: &std::path::Path) -> String {
        current_branch(cwd).unwrap_or_else(|| "main".to_owned())
    }
}

async fn handle_remote_host_response(
    hid: &str,
    resp: HostResponse,
    last_thread_by_host: &mut HashMap<String, String>,
    ck: &Arc<ClusterKey>,
    local_accounts: &LocalAccountsMap,
    ev_tx: &mpsc::Sender<RuntimeEvent>,
    waker: &WakerSender,
) {
    match resp {
        HostResponse::Accounts { accounts } => {
            let _ = ev_tx.send(RuntimeEvent::RemoteAccountsReady {
                host_id: hid.to_owned(),
                accounts,
            });
            waker.wake();
        }
        HostResponse::Threads { threads, .. } => {
            let _ = ev_tx.send(RuntimeEvent::RemoteThreadsReady {
                host_id: hid.to_owned(),
                threads,
            });
            waker.wake();
        }
        HostResponse::EventDelta {
            thread_id, event, ..
        } => {
            last_thread_by_host.insert(hid.to_owned(), thread_id.clone());
            let _ = ev_tx.send(RuntimeEvent::HarnessEvent { thread_id, event });
            waker.wake();
        }
        HostResponse::Checkpoint { thread_id, record } => {
            let _ = ev_tx.send(RuntimeEvent::CheckpointCaptured { thread_id, record });
            waker.wake();
        }
        HostResponse::Diff { files } => {
            if let Some(tid) = last_thread_by_host.get(hid).cloned() {
                let _ = ev_tx.send(RuntimeEvent::DiffLoaded {
                    thread_id: tid,
                    files,
                });
                waker.wake();
            }
        }
        HostResponse::VaultBlob {
            ciphertext_b64: Some(ct),
        } => {
            if let Ok(vault) = AccountVault::open_b64(&ct, ck)
                && let Ok(added) = merge_vault_into_registry(
                    &vault,
                    "local",
                    &accounts_config_path(),
                    &isolated_accounts_root(),
                )
                && added > 0
            {
                let reloaded = load_or_init_accounts("local");
                let mut g = local_accounts.lock().await;
                g.clear();
                for a in &reloaded {
                    g.insert(a.descriptor.account_id.clone(), a.clone());
                }
                drop(g);
                let _ = ev_tx.send(RuntimeEvent::AccountsReady(
                    reloaded.iter().map(|a| a.descriptor.clone()).collect(),
                ));
                let _ = ev_tx.send(RuntimeEvent::Notice {
                    text: format!("Merged {added} new account(s) from E2EE Vault"),
                    is_error: false,
                });
                waker.wake();
                spawn_account_probes(reloaded, ev_tx.clone(), waker.clone());
            }
        }
        HostResponse::Ok { message } => {
            if message.contains("Signed") || message.contains("Cleared") {
                let _ = ev_tx.send(RuntimeEvent::Notice {
                    text: format!("[{hid}] {message}"),
                    is_error: false,
                });
                waker.wake();
            }
        }
        HostResponse::Error { message } => {
            let _ = ev_tx.send(RuntimeEvent::Notice {
                text: format!("[{hid}] {message}"),
                is_error: true,
            });
            waker.wake();
        }
        HostResponse::PtyData {
            thread_id,
            data_b64,
        } => {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data_b64) {
                let _ = ev_tx.send(RuntimeEvent::RemotePtyData { thread_id, bytes });
                waker.wake();
            }
        }
        HostResponse::PtyExited { thread_id } => {
            let _ = ev_tx.send(RuntimeEvent::RemotePtyExited { thread_id });
            waker.wake();
        }
        HostResponse::Pong { .. }
        | HostResponse::VaultBlob {
            ciphertext_b64: None,
        }
        | HostResponse::SnapshotRequired { .. } => {}
    }
}

fn spawn_account_probes(
    list: Vec<IsolatedAccount>,
    ev_tx: mpsc::Sender<RuntimeEvent>,
    waker: WakerSender,
) {
    for acct in list {
        let ev_tx_a = ev_tx.clone();
        let w_a = waker.clone();
        tokio::spawn(async move {
            let auth = probe_account_auth(&acct).await;
            let _ = ev_tx_a.send(RuntimeEvent::AccountAuthUpdated {
                account_id: acct.descriptor.account_id.clone(),
                auth_state: auth.state,
                identity_detail: auth.identity_detail,
            });
            w_a.wake();

            let models = discover_account_models(&acct).await;
            if !models.is_empty() {
                let _ = ev_tx_a.send(RuntimeEvent::ModelsUpdated {
                    account_id: acct.descriptor.account_id.clone(),
                    models,
                });
                w_a.wake();
            }

            if auth.state == AuthState::Ready
                && let Some(quotas) = poll_account_quotas(&acct).await
            {
                let _ = ev_tx_a.send(RuntimeEvent::QuotasUpdated {
                    account_id: acct.descriptor.account_id,
                    quotas,
                });
                w_a.wake();
            }
        });
    }
}
