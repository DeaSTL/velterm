//! `veltermd`: headless agent session daemon with native in-daemon PTY multiplexer,
//! event-driven status classification, git worktrees, diff review, auto-MCP wiring,
//! desktop notifications, saved prompts, atomic JSON persistence, and Unix IPC.

mod ai_rename;
mod gateway;
mod git;
mod import;
mod ipc;
mod mcp_wire;
mod media;
mod mesh;
mod notify;
mod pty;

use velterm_core::config::{HostConfig, UserConfig, config_path, load_config};
use velterm_core::mesh::{NodeId, PeerEntry};
use velterm_core::model::{
    AiRenameEntry, DaemonStatus, Group, HostConnectionState, HostInfo, LOCAL_HOST_ID, Session,
    SessionStatus, ToolInfo, basename, expand_path, generate_id, home_dir, home_dir_str,
    is_local_host, normalize_host_id, now_secs, short_id_prefix, shorten_home, sibling_binary,
};
use velterm_core::protocol::{PROTOCOL_VERSION, Request, Response, socket_path};
use velterm_core::status::{classify_pane_detailed, extract_summary, strip_ansi};
use velterm_core::store::{PersistedState, load_state, save_state};
use velterm_core::tools::{
    LaunchPlan, build_launch_plan_with_flags, build_launch_plan_with_session_id_and_flags,
    build_revive_command_with_flags, discover_tools, normalize_tool_id, preferred_default_tool,
};
use anyhow::{Context, Result};
use ipc::{Claim, Hub, Incoming};
use mcp_wire::{McpWiring, prepare_mcp_wiring};
use media::{MediaLibrary, MediaPaths, MediaUpdate};
use mesh::{MeshEvent, MeshManager};
use pty::{PtyExit, PtyManager};
use std::collections::{HashMap, HashSet};
use std::process::{ExitCode, Stdio};
use std::sync::{Arc, Condvar, Mutex as StdMutex};
use std::time::{Duration, Instant, SystemTime};
use tokio::process::{Child, Command as TokioCommand};
use tokio::sync::mpsc;

#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

const MI_OPTION_PURGE_DELAY: std::ffi::c_int = 15;
const MI_OPTION_ALLOW_THP: std::ffi::c_int = 43;

unsafe extern "C" {
    fn mi_collect(force: bool);
    fn mi_option_set(option: libc::c_int, value: libc::c_long);
}

fn trim_allocator() {
    unsafe {
        mi_collect(true);
    }
}

fn main() -> ExitCode {
    #[cfg(target_os = "linux")]
    unsafe {
        libc::prctl(libc::PR_SET_THP_DISABLE, 1, 0, 0, 0);
    }
    unsafe {
        mi_option_set(MI_OPTION_PURGE_DELAY, 10);
        mi_option_set(MI_OPTION_ALLOW_THP, 0);
    }

    match run_daemon() {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("veltermd: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run_daemon() -> Result<()> {
    let Claim::Ours(hub) = ipc::claim()? else {
        return Ok(());
    };
    // GUI launchers hand us a bare system PATH; adopt the user's shell PATH so tool
    // discovery and spawned agent PTYs find CLIs in ~/.local/bin etc.
    let user_path = velterm_core::tools::resolve_user_path();
    // SAFETY: still single-threaded here: no Tokio runtime, persister, or IPC threads yet.
    unsafe {
        std::env::set_var("PATH", &user_path);
    }
    let state = DaemonState::load()?;

    let rt = tokio::runtime::Builder::new_current_thread()
        .max_blocking_threads(4)
        .enable_all()
        .build()?;

    rt.block_on(event_loop(hub, state));
    Ok(())
}

struct PersistSlot {
    pending: Option<PersistedState>,
    shutdown: bool,
}

/// Dedicated single-writer background thread that coalesces and debounces `state.json`
/// writes + `fsync` off the Tokio reactor, with a synchronous final flush on daemon exit.
struct StatePersister {
    shared: Arc<(StdMutex<PersistSlot>, Condvar)>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl StatePersister {
    fn new() -> Self {
        let shared = Arc::new((
            StdMutex::new(PersistSlot {
                pending: None,
                shutdown: false,
            }),
            Condvar::new(),
        ));
        let worker_shared = Arc::clone(&shared);
        let handle = match std::thread::Builder::new()
            .name("velterm-persist".to_owned())
            .spawn(move || {
                let (lock, cvar) = &*worker_shared;
                loop {
                    let data = {
                        let Ok(mut slot) = lock.lock() else {
                            break;
                        };
                        while slot.pending.is_none() && !slot.shutdown {
                            slot = match cvar.wait(slot) {
                                Ok(g) => g,
                                Err(_) => return,
                            };
                        }
                        if !slot.shutdown {
                            // Short debounce window so bursts of transitions coalesce into one fsync.
                            let deadline = Instant::now() + Duration::from_millis(150);
                            while !slot.shutdown {
                                let rem = deadline.saturating_duration_since(Instant::now());
                                if rem.is_zero() {
                                    break;
                                }
                                let (g, timeout) = match cvar.wait_timeout(slot, rem) {
                                    Ok(v) => v,
                                    Err(_) => return,
                                };
                                slot = g;
                                if timeout.timed_out() {
                                    break;
                                }
                            }
                        }
                        match slot.pending.take() {
                            Some(d) => d,
                            None if slot.shutdown => break,
                            None => continue,
                        }
                    };
                    if let Err(e) = save_state(&data) {
                        eprintln!("veltermd: failed to save state: {e}");
                    }
                }
            }) {
            Ok(h) => Some(h),
            Err(e) => {
                eprintln!("veltermd: failed to spawn state persister thread, falling back to sync saves: {e}");
                None
            }
        };
        Self { shared, handle }
    }

    fn enqueue(&self, data: PersistedState) {
        if self.handle.is_none() {
            if let Err(e) = save_state(&data) {
                eprintln!("veltermd: failed to save state: {e}");
            }
            return;
        }
        let (lock, cvar) = &*self.shared;
        if let Ok(mut slot) = lock.lock() {
            slot.pending = Some(data);
            cvar.notify_one();
        }
    }

    fn flush_and_shutdown(&mut self, final_data: PersistedState) {
        let (lock, cvar) = &*self.shared;
        if let Ok(mut slot) = lock.lock() {
            slot.pending = Some(final_data);
            slot.shutdown = true;
            cvar.notify_one();
        }
        if let Some(h) = self.handle.take() {
            let _ = h.join();
        } else if let Ok(mut slot) = lock.lock()
            && let Some(data) = slot.pending.take()
            && let Err(e) = save_state(&data)
        {
            eprintln!("veltermd: failed to save state: {e}");
        }
    }
}

fn config_file_mtime() -> Option<SystemTime> {
    std::fs::metadata(config_path())
        .and_then(|m| m.modified())
        .ok()
}

#[derive(Default)]
struct RuntimeMeta {
    pane_hash: Option<u64>,
    output_seq: Option<u64>,
    working_grace_until: Option<Instant>,
    starting_since: Option<Instant>,
    stable_polls: u8,
    last_notified_at: Option<Instant>,
    last_conv_probe_at: Option<Instant>,
    ever_worked: bool,
    auto_rename_attempted: bool,
    last_rename_digest_hash: Option<u64>,
}

impl RuntimeMeta {
    fn clear_live(&mut self) {
        self.pane_hash = None;
        self.output_seq = None;
        self.working_grace_until = None;
        self.starting_since = None;
        self.stable_polls = 0;
        self.last_conv_probe_at = None;
        self.ever_worked = false;
    }
}

struct DaemonState {
    groups: Vec<Group>,
    sessions: Vec<Session>,
    tools: Vec<ToolInfo>,
    config: UserConfig,
    config_mtime: Option<SystemTime>,
    dynamic_hosts: Vec<HostConfig>,
    default_tool: String,
    ui_child: Option<Child>,
    runtime: HashMap<String, RuntimeMeta>,
    revision: u64,
    persister: StatePersister,
}

impl DaemonState {
    fn load() -> Result<Self> {
        let persisted = load_state().context("refusing to start with unreadable state.json")?;
        let config = load_config();
        let config_mtime = config_file_mtime();
        let tools = discover_tools();
        let default_tool = config
            .default_tool
            .clone()
            .or(persisted.default_tool)
            .map(|t| normalize_tool_id(&t).to_owned())
            .filter(|t| !t.trim().is_empty())
            .unwrap_or_else(|| preferred_default_tool(&tools));

        let mut st = Self {
            groups: persisted.groups,
            sessions: persisted.sessions,
            tools,
            config,
            config_mtime,
            dynamic_hosts: persisted.hosts,
            default_tool,
            ui_child: None,
            runtime: HashMap::new(),
            revision: 1,
            persister: StatePersister::new(),
        };
        st.reconcile_initial_sessions();
        Ok(st)
    }

    fn reload_config(&mut self) -> bool {
        let prev_hosts = self.config.hosts.clone();
        self.config_mtime = config_file_mtime();
        self.config = load_config();
        if let Some(t) = self
            .config
            .default_tool
            .as_deref()
            .map(normalize_tool_id)
            .filter(|s| !s.is_empty())
        {
            self.default_tool = t.to_owned();
        }
        prev_hosts != self.config.hosts
    }

    fn refresh_config_if_modified(&mut self) -> bool {
        let cur = config_file_mtime();
        if cur != self.config_mtime {
            return self.reload_config();
        }
        false
    }

    fn resolve_saved_prompt(&mut self, name: &str) -> std::result::Result<String, String> {
        self.reload_config();
        self.config
            .prompts
            .iter()
            .find(|p| p.name.eq_ignore_ascii_case(name.trim()))
            .map(|p| p.body.clone())
            .ok_or_else(|| format!("saved prompt not found: {name}"))
    }

    /// Freshly started `veltermd` owns no live PTYs yet; mark any previously-running
    /// sessions as `Dead` so the user can cleanly revive them with `v`.
    fn reconcile_initial_sessions(&mut self) {
        let mut changed = false;
        for s in &mut self.sessions {
            if s.status != SessionStatus::Dead {
                s.status = SessionStatus::Dead;
                changed = true;
            }
        }
        if changed {
            self.persist();
        }
    }

    fn mark_all_dead(&mut self) {
        for s in &mut self.sessions {
            if s.status != SessionStatus::Dead {
                s.status = SessionStatus::Dead;
            }
        }
    }

    fn build_persisted(&self) -> PersistedState {
        PersistedState {
            version: 1,
            groups: self.groups.clone(),
            sessions: self.sessions.clone(),
            default_tool: Some(self.default_tool.clone()),
            hosts: self.dynamic_hosts.clone(),
        }
    }

    fn persist(&self) {
        self.persister.enqueue(self.build_persisted());
    }

    fn shutdown_persist(&mut self) {
        let data = self.build_persisted();
        self.persister.flush_and_shutdown(data);
    }

    fn mcp_wiring(&self, tool_id: &str) -> McpWiring {
        if self.config.auto_mcp {
            prepare_mcp_wiring(tool_id)
        } else {
            McpWiring::default()
        }
    }

    fn reset_runtime(&mut self, session_id: &str, grace: Option<Duration>, starting: bool) {
        let meta = self.runtime.entry(session_id.to_owned()).or_default();
        meta.clear_live();
        meta.working_grace_until = grace.map(|d| Instant::now() + d);
        meta.starting_since = starting.then(Instant::now);
    }

    fn unique_id(&self) -> String {
        loop {
            let id = generate_id();
            if !self.sessions.iter().any(|s| s.id == id)
                && !self.groups.iter().any(|g| g.id == id)
            {
                return id;
            }
        }
    }

    fn snapshot(&self, remote: &MeshManager) -> DaemonStatus {
        let mut hosts = Vec::new();
        hosts.push(HostInfo {
            id: LOCAL_HOST_ID.to_owned(),
            ssh: String::new(),
            state: HostConnectionState::Local,
            error: None,
            home_dir: home_dir_str().to_owned(),
            tools: self.tools.clone(),
            default_tool: self.default_tool.clone(),
            color: None,
            auto_connect: true,
            config_managed: true,
        });
        hosts.extend(remote.host_infos());

        let (remote_groups, remote_sessions) = remote.merged_remote_groups_and_sessions();
        let mut groups = self.groups.clone();
        groups.extend(remote_groups);
        let mut sessions = self.sessions.clone();
        sessions.extend(remote_sessions);

        DaemonStatus {
            groups,
            sessions,
            tools: self.tools.clone(),
            saved_prompts: self.config.prompts.clone(),
            default_tool: self.default_tool.clone(),
            window_open: self.ui_child.is_some(),
            revision: self.revision,
            protocol_version: PROTOCOL_VERSION,
            home_dir: home_dir_str().to_owned(),
            hosts,
        }
    }

    fn publish(&mut self, hub: &Hub, remote: &MeshManager, persist_disk: bool) {
        self.revision = self.revision.wrapping_add(1);
        if persist_disk {
            self.persist();
        }
        hub.publish_status(self.snapshot(remote));
    }

    /// Copies a media worker update onto its session. True if anything changed.
    fn apply_media_update(&mut self, up: &MediaUpdate) -> bool {
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == up.session_id) else {
            return false;
        };
        if sess.media_count == up.count && sess.media_revision == up.revision {
            return false;
        }
        sess.media_count = up.count;
        sess.media_revision = up.revision;
        true
    }

    fn find_session_idx(&self, key: &str) -> Option<usize> {
        let key = key.trim();
        self.sessions
            .iter()
            .position(|s| s.id == key)
            .or_else(|| self.sessions.iter().position(|s| s.name == key))
    }

    fn find_group_idx(&self, key: &str) -> Option<usize> {
        let key = key.trim();
        self.groups
            .iter()
            .position(|g| g.id == key)
            .or_else(|| {
                self.groups
                    .iter()
                    .position(|g| g.name.eq_ignore_ascii_case(key))
            })
    }

    fn has_active_sessions(&self) -> bool {
        self.sessions.iter().any(|s| s.status.is_active())
    }

    fn spawn_ui(&mut self, initial_session: Option<&str>) -> Result<()> {
        if let Some(child) = self.ui_child.as_mut()
            && let Ok(Some(_)) = child.try_wait()
        {
            self.ui_child = None;
        }
        if self.ui_child.is_some() {
            return Ok(());
        }
        let bin = sibling_binary("veltermui");
        let mut cmd = TokioCommand::new(&bin);
        if let Some(sid) = initial_session {
            cmd.args(["--session", sid]);
        }
        cmd.stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            cmd.pre_exec(|| {
                libc::setsid();
                Ok(())
            });
        }
        let child = cmd.spawn()?;
        self.ui_child = Some(child);
        Ok(())
    }

    async fn hide_ui(&mut self) {
        if let Some(mut child) = self.ui_child.take() {
            if let Some(pid) = child.id() {
                unsafe {
                    libc::kill(pid as libc::pid_t, libc::SIGTERM);
                }
            }
            if tokio::time::timeout(Duration::from_millis(400), child.wait())
                .await
                .is_err()
            {
                let _ = child.kill().await;
                let _ = child.wait().await;
            }
            trim_allocator();
        }
    }

    /// Marks a session `Dead` when its in-daemon PTY exits (guarded against restart races),
    /// capturing any final pane summary from `final_plain` before settling.
    fn on_pty_exited(&mut self, session_id: &str, final_plain: &str, pty: &PtyManager) -> bool {
        if pty.is_live(session_id) {
            return false;
        }
        let Some(sess) = self.sessions.iter_mut().find(|s| s.id == session_id) else {
            return false;
        };
        if sess.status == SessionStatus::Dead {
            return false;
        }
        let plain = strip_ansi(final_plain);
        let next_summary = extract_summary(&plain);
        if !next_summary.is_empty() {
            sess.summary = next_summary;
        }
        sess.status = SessionStatus::Dead;
        sess.updated_at = now_secs();
        if let Some(meta) = self.runtime.get_mut(session_id) {
            meta.clear_live();
        }
        true
    }

    /// Classifies dirty and active sessions in-memory straight from `PtyManager` (0 forks).
    /// Returns `(changed_any, status_changed, auto_rename_session_ids)`.
    fn classify_sessions(
        &mut self,
        pty: &PtyManager,
        dirty: &mut HashSet<String>,
        remote: &Arc<MeshManager>,
        media: &MediaLibrary,
    ) -> (bool, bool, Vec<String>) {
        if self.refresh_config_if_modified() {
            remote.sync_peers();
        }
        let mut changed_any = false;
        let mut status_changed = false;
        let mut auto_rename_ids: Vec<String> = Vec::new();
        let now_epoch = now_secs();
        let now_inst = Instant::now();
        let notify_enabled = self.config.notifications;
        let auto_rename_enabled = self.config.ai_rename.auto;

        for sess in &mut self.sessions {
            if !sess.status.is_alive() {
                continue;
            }
            let is_dirty = dirty.remove(&sess.id);
            let meta = self.runtime.entry(sess.id.clone()).or_default();
            if !is_dirty && !sess.status.is_active() && meta.pane_hash.is_some() {
                continue;
            }

            let snap = pty.snapshot(&sess.id);
            let Some(snap) = snap.filter(|s| {
                if !s.alive {
                    let plain = strip_ansi(&s.visible_plain);
                    let next_summary = extract_summary(&plain);
                    if !next_summary.is_empty() {
                        sess.summary = next_summary;
                    }
                }
                s.alive
            }) else {
                sess.status = SessionStatus::Dead;
                sess.updated_at = now_epoch;
                meta.clear_live();
                changed_any = true;
                status_changed = true;
                continue;
            };

            meta.output_seq = Some(snap.output_seq);

            // New output (or a first look): hand image-path candidates to the media worker.
            if (is_dirty || meta.pane_hash.is_none())
                && let Some((lines, pids)) =
                    pty.media_scan(&sess.id, media::paths::line_may_reference_image)
            {
                media.scan_output(&sess.id, lines, pids, &sess.directory);
            }

            let plain = strip_ansi(&snap.visible_plain);
            let h = fnv1a_64(plain.as_bytes());
            let content_changed = meta.pane_hash.is_some_and(|p| p != h);
            meta.pane_hash = Some(h);

            let prev_status = sess.status;
            // Gate Working promotion strictly on visible content hash delta (`content_changed`),
            // never raw `output_seq` bumps (cursor blink, OSC title updates, resize redraws).
            let res = classify_pane_detailed(
                &sess.tool,
                &plain,
                prev_status,
                content_changed,
                snap.current_command.as_deref(),
            );
            let next_status = apply_status_hysteresis(
                prev_status,
                res,
                content_changed,
                meta,
                now_inst,
            );

            let next_summary = extract_summary(&plain);
            if !next_summary.is_empty() && next_summary != sess.summary {
                sess.summary = next_summary;
                changed_any = true;
            }

            // Periodically capture the live `agy` conversation UUID from its per-process log so
            // reviving this session later resumes the exact conversation instead of blind `agy -c`.
            if sess.tool == "agy"
                && meta
                    .last_conv_probe_at
                    .is_none_or(|t| now_inst.duration_since(t) >= Duration::from_secs(3))
            {
                meta.last_conv_probe_at = Some(now_inst);
                if let Some(pid) = pty.child_pid(&sess.id)
                    && let Some(cid) = import::detect_live_agy_conversation_id(pid)
                    && sess.agent_session_id.as_deref() != Some(cid.as_str())
                {
                    sess.agent_session_id = Some(cid);
                    changed_any = true;
                    status_changed = true;
                }
            }

            // Claude Code writes its transcript as it works: look at the new tail whenever the
            // session printed something or changed state.
            if sess.tool == "claude"
                && (is_dirty || next_status != prev_status)
                && let Some(agent_id) = sess.agent_session_id.as_deref()
            {
                media.scan_transcript(&sess.id, agent_id, &sess.directory);
            }

            if next_status == SessionStatus::Working || prev_status == SessionStatus::Working {
                meta.ever_worked = true;
            }

            if next_status != prev_status {
                sess.status = next_status;
                sess.updated_at = now_epoch;
                changed_any = true;
                status_changed = true;

                if auto_rename_enabled
                    && !sess.archived
                    && sess.tool != "shell"
                    && sess.has_default_name()
                    && meta.ever_worked
                    && !meta.auto_rename_attempted
                    && prev_status == SessionStatus::Working
                    && matches!(
                        next_status,
                        SessionStatus::Finished | SessionStatus::Waiting | SessionStatus::Idle
                    )
                {
                    meta.auto_rename_attempted = true;
                    auto_rename_ids.push(sess.id.clone());
                }

                // Fire desktop notification on meaningful attention transitions (debounced 5s),
                // suppressed while a client is actively attached to this session.
                if notify_enabled
                    && !pty.has_clients(&sess.id)
                    && matches!(
                        next_status,
                        SessionStatus::Waiting | SessionStatus::Finished | SessionStatus::Errored
                    )
                    && meta
                        .last_notified_at
                        .is_none_or(|t| now_inst.duration_since(t) >= Duration::from_secs(5))
                {
                    meta.last_notified_at = Some(now_inst);
                    notify::notify_status(&sess.name, next_status, &sess.summary);
                }
            } else if content_changed {
                sess.updated_at = now_epoch;
            }
        }
        dirty.clear();
        (changed_any, status_changed, auto_rename_ids)
    }
}

struct PendingSessionCreate {
    id: String,
    clean_name: String,
    tool_id: String,
    group_id: String,
    base_dir: String,
    combined_prompt: Option<String>,
    wiring: McpWiring,
    plan: LaunchPlan,
    sock: String,
}

struct AiRenameBatchResult {
    entries: Vec<(String, String, u64)>,
    skipped: usize,
    tool_used: String,
}

enum InternalEvent {
    PromptSendDone {
        session_id: String,
        result: Result<()>,
        reply: ipc::Reply,
    },
    WorktreeCreateDone {
        pending: Box<PendingSessionCreate>,
        result: std::result::Result<git::WorktreeInfo, String>,
        reply: ipc::Reply,
    },
    RestartReady {
        session_id: String,
        reply: ipc::Reply,
    },
    AiRenameDone {
        results: std::result::Result<AiRenameBatchResult, String>,
        only_default_names: bool,
        reply: Option<ipc::Reply>,
    },
}

fn default_node_name() -> String {
    std::env::var("HOSTNAME")
        .ok()
        .filter(|s| !s.trim().is_empty())
        .or_else(|| {
            std::fs::read_to_string("/etc/hostname")
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| "velterm-node".to_owned())
}

async fn event_loop(hub: Arc<Hub>, mut state: DaemonState) {
    let (remote_ev_tx, mut remote_ev_rx) = mpsc::unbounded_channel::<MeshEvent>();
    let remote = match MeshManager::load(
        state.config.mesh.clone(),
        default_node_name(),
        remote_ev_tx.clone(),
    ) {
        Ok(m) => m,
        Err(e) => {
            eprintln!("veltermd: failed to load persistent mesh identity ({e:#}); using ephemeral identity");
            MeshManager::ephemeral(
                default_node_name(),
                velterm_core::mesh::ClusterKey::generate(),
                state.config.mesh.clone(),
                remote_ev_tx,
            )
            .unwrap_or_else(|err| panic!("mesh init failed: {err}"))
        }
    };

    hub.publish_status(state.snapshot(&remote));

    let (exited_tx, mut exited_rx) = mpsc::unbounded_channel::<PtyExit>();
    let pty = PtyManager::new(exited_tx);

    let (internal_tx, mut internal_rx) = mpsc::unbounded_channel::<InternalEvent>();

    let (media, mut media_rx) = MediaLibrary::start(MediaPaths::from_env());

    let (tx, mut rx) = mpsc::channel::<Incoming>(128);
    if state.config.mesh.enabled {
        let mesh_deps = hub.conn_deps(
            tx.clone(),
            Arc::clone(&pty),
            Some(Arc::clone(&remote)),
            Some(Arc::clone(&media)),
        );
        match remote.start(mesh_deps).await {
            Ok(Some(addr)) => {
                eprintln!(
                    "veltermd: mesh mTLS listening on {addr} (node_id={})",
                    remote.identity.node_id.short()
                );
            }
            Ok(None) => {}
            Err(e) => eprintln!("veltermd: mesh listener failed to start: {e:#}"),
        }
    } else {
        remote.sync_peers();
    }
    if state.config.gateway.enabled {
        gateway::spawn(
            hub.conn_deps(
                tx.clone(),
                Arc::clone(&pty),
                Some(Arc::clone(&remote)),
                Some(Arc::clone(&media)),
            ),
            state.config.gateway.port,
        );
    }
    hub.spawn_socket(
        tx,
        Arc::clone(&pty),
        Some(Arc::clone(&remote)),
        Some(Arc::clone(&media)),
    );

    let mut dirty_sessions: HashSet<String> = HashSet::new();
    let mut classify_at: Option<tokio::time::Instant> = None;

    let mut sigterm =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()).ok();
    let mut sigint =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::interrupt()).ok();

    loop {
        if state.has_active_sessions() {
            let settle = tokio::time::Instant::now() + Duration::from_millis(450);
            classify_at = Some(match classify_at {
                Some(existing) if existing <= settle => existing,
                _ => settle,
            });
        }

        tokio::select! {
            _ = wait_signal(&mut sigterm) => {
                sync_all_live_agy_ids(&mut state, &pty);
                remote.shutdown_all().await;
                pty.kill_all_and_wait().await;
                state.mark_all_dead();
                state.hide_ui().await;
                break;
            }
            _ = wait_signal(&mut sigint) => {
                sync_all_live_agy_ids(&mut state, &pty);
                remote.shutdown_all().await;
                pty.kill_all_and_wait().await;
                state.mark_all_dead();
                state.hide_ui().await;
                break;
            }
            _ = wait_ui_exit(&mut state.ui_child) => {
                state.ui_child = None;
                state.publish(&hub, &remote, false);
                trim_allocator();
            }
            Some(rev) = remote_ev_rx.recv() => {
                match rev {
                    MeshEvent::StateChanged => {
                        state.publish(&hub, &remote, false);
                    }
                    MeshEvent::FocusSession { host_id, session_id } => {
                        hub.broadcast(Response::FocusSession { host_id, session_id });
                    }
                    MeshEvent::SessionAlert { host_id, session_name, status, summary } => {
                        if state.config.notifications {
                            let label = format!("[{host_id}] {session_name}");
                            notify::notify_status(&label, status, &summary);
                        }
                    }
                }
            }
            _ = pty.wait_activity() => {
                if pty.take_dirty_into(&mut dirty_sessions) {
                    let target = tokio::time::Instant::now() + Duration::from_millis(180);
                    classify_at = Some(match classify_at {
                        Some(existing) if existing <= target => existing,
                        _ => target,
                    });
                }
            }
            Some(exit) = exited_rx.recv() => {
                dirty_sessions.remove(&exit.session_id);
                if state.on_pty_exited(&exit.session_id, &exit.final_plain, &pty) {
                    state.publish(&hub, &remote, true);
                }
                if pty.is_empty() {
                    trim_allocator();
                }
            }
            Some(ev) = internal_rx.recv() => {
                match ev {
                    InternalEvent::PromptSendDone { session_id, result, reply } => {
                        match result {
                            Ok(()) => {
                                if let Some(i) = state.find_session_idx(&session_id) {
                                    state.sessions[i].status = SessionStatus::Working;
                                    state.sessions[i].updated_at = now_secs();
                                    state.reset_runtime(
                                        &session_id,
                                        Some(Duration::from_millis(1800)),
                                        false,
                                    );
                                    state.publish(&hub, &remote, true);
                                }
                                reply.send(Response::ok("prompt sent"));
                            }
                            Err(e) => reply.send(Response::error(format!("{e:#}"))),
                        }
                    }
                    InternalEvent::WorktreeCreateDone { pending, result, reply } => {
                        match result {
                            Ok(wt) => {
                                finish_create_session(
                                    &mut state,
                                    &hub,
                                    &remote,
                                    &pty,
                                    *pending,
                                    Some(wt),
                                    reply,
                                );
                            }
                            Err(msg) => reply.send(Response::error(msg)),
                        }
                    }
                    InternalEvent::RestartReady { session_id, reply } => {
                        finish_restart_session(&mut state, &hub, &remote, &pty, &session_id, reply);
                    }
                    InternalEvent::AiRenameDone {
                        results,
                        only_default_names,
                        reply,
                    } => {
                        match results {
                            Ok(AiRenameBatchResult {
                                entries,
                                mut skipped,
                                tool_used,
                            }) => {
                                let mut renamed = Vec::new();
                                for (sid, new_name, digest_hash) in entries {
                                    let Some(idx) = state.find_session_idx(&sid) else {
                                        skipped += 1;
                                        continue;
                                    };
                                    if only_default_names && !state.sessions[idx].has_default_name() {
                                        skipped += 1;
                                        continue;
                                    }
                                    let meta = state.runtime.entry(sid.clone()).or_default();
                                    meta.last_rename_digest_hash = Some(digest_hash);
                                    meta.auto_rename_attempted = true;
                                    if state.sessions[idx].name == new_name {
                                        skipped += 1;
                                        continue;
                                    }
                                    let old_name =
                                        std::mem::replace(&mut state.sessions[idx].name, new_name.clone());
                                    renamed.push(AiRenameEntry {
                                        session_id: sid,
                                        old_name,
                                        new_name,
                                    });
                                }
                                if !renamed.is_empty() {
                                    state.publish(&hub, &remote, true);
                                }
                                if let Some(reply) = reply {
                                    reply.send(Response::AiRenamed {
                                        host_id: LOCAL_HOST_ID.to_owned(),
                                        renamed,
                                        skipped,
                                        tool_used,
                                    });
                                }
                            }
                            Err(msg) => {
                                if let Some(reply) = reply {
                                    reply.send(Response::error(msg));
                                } else {
                                    eprintln!("veltermd: background ai-rename failed: {msg}");
                                }
                            }
                        }
                    }
                }
            }
            Some(up) = media_rx.recv() => {
                if state.apply_media_update(&up) {
                    state.publish(&hub, &remote, true);
                }
            }
            Some((req, reply)) = rx.recv() => {
                if handle_request(&mut state, &hub, &remote, &pty, &media, &internal_tx, req, reply).await {
                    sync_all_live_agy_ids(&mut state, &pty);
                    remote.shutdown_all().await;
                    pty.kill_all_and_wait().await;
                    state.mark_all_dead();
                    break;
                }
            }
            _ = sleep_until_or_pending(classify_at) => {
                classify_at = None;
                let _ = pty.take_dirty_into(&mut dirty_sessions);
                let (changed, status_changed, auto_rename_ids) =
                    state.classify_sessions(&pty, &mut dirty_sessions, &remote, &media);
                if changed {
                    state.publish(&hub, &remote, status_changed);
                }
                if !auto_rename_ids.is_empty() {
                    spawn_ai_rename_job(
                        &state,
                        &pty,
                        &internal_tx,
                        auto_rename_ids,
                        true,
                        false,
                        None,
                    );
                }
                if !state.has_active_sessions() && pty.is_empty() {
                    trim_allocator();
                }
            }
        }
    }

    state.shutdown_persist();
    hub.close();
}

async fn wait_signal(sig: &mut Option<tokio::signal::unix::Signal>) {
    match sig {
        Some(s) => {
            s.recv().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn wait_ui_exit(child: &mut Option<Child>) {
    match child {
        Some(c) => {
            let _ = c.wait().await;
        }
        None => std::future::pending::<()>().await,
    }
}

async fn sleep_until_or_pending(deadline: Option<tokio::time::Instant>) {
    match deadline {
        Some(at) => tokio::time::sleep_until(at).await,
        None => std::future::pending::<()>().await,
    }
}

fn spawn_session_pty(
    pty: &Arc<PtyManager>,
    session_id: &str,
    dir: &str,
    shell_command: &str,
    extra_env: &[(String, String)],
    sock: &str,
) -> Result<()> {
    let mut env_refs: Vec<(&str, &str)> = vec![
        ("VELTERM_SESSION_ID", session_id),
        ("VELTERM_SOCKET", sock),
        ("TERM", "xterm-256color"),
        ("COLORTERM", "truecolor"),
    ];
    for (k, v) in extra_env {
        env_refs.push((k.as_str(), v.as_str()));
    }
    pty.spawn(session_id, dir, shell_command, &env_refs)?;
    Ok(())
}

fn finish_create_session(
    state: &mut DaemonState,
    hub: &Hub,
    remote: &MeshManager,
    pty: &Arc<PtyManager>,
    mut pending: PendingSessionCreate,
    worktree: Option<git::WorktreeInfo>,
    reply: ipc::Reply,
) {
    let (final_dir, wt_branch, wt_repo) = match worktree {
        Some(wt) => (wt.worktree_dir, Some(wt.branch), Some(wt.repo_root)),
        None => (pending.base_dir, None, None),
    };
    // Guard against the target group having been deleted while worktree creation was in flight.
    if !pending.group_id.is_empty() && !state.groups.iter().any(|g| g.id == pending.group_id) {
        pending.group_id.clear();
    }

    match spawn_session_pty(
        pty,
        &pending.id,
        &final_dir,
        &pending.plan.shell_command,
        &pending.wiring.extra_env,
        &pending.sock,
    ) {
        Ok(()) => {
            if let Some(p) = pending.plan.deferred_prompt {
                let pty_c = Arc::clone(pty);
                let id_c = pending.id.clone();
                tokio::spawn(async move {
                    tokio::time::sleep(Duration::from_millis(250)).await;
                    if let Err(e) = pty_c.send_prompt(&id_c, &p).await {
                        eprintln!("veltermd: failed to send deferred prompt to {id_c}: {e:#}");
                    }
                });
            }
            let has_prompt = pending.combined_prompt.is_some();
            let now = now_secs();
            let sess = Session {
                id: pending.id.clone(),
                name: pending.clean_name,
                tool: pending.tool_id,
                group_id: pending.group_id,
                directory: final_dir,
                agent_session_id: pending.plan.agent_session_id,
                worktree_branch: wt_branch,
                worktree_repo: wt_repo,
                status: if has_prompt {
                    SessionStatus::Working
                } else {
                    SessionStatus::Starting
                },
                summary: pending
                    .combined_prompt
                    .as_deref()
                    .map(|p| {
                        p.lines()
                            .next()
                            .unwrap_or("")
                            .trim()
                            .chars()
                            .take(72)
                            .collect()
                    })
                    .unwrap_or_default(),
                archived: false,
                created_at: now,
                updated_at: now,
                host_id: String::new(),
                media_count: 0,
                media_revision: 0,
            };
            state.reset_runtime(
                &pending.id,
                if has_prompt {
                    Some(Duration::from_secs(3))
                } else {
                    None
                },
                !has_prompt,
            );
            state.sessions.push(sess.clone());
            state.publish(hub, remote, true);
            reply.send(Response::Session(Box::new(sess)));
        }
        Err(e) => {
            if let Some(repo) = wt_repo {
                let wt_dir = final_dir;
                let br = wt_branch;
                tokio::task::spawn_blocking(move || {
                    git::remove_worktree(&repo, &wt_dir, br.as_deref(), true);
                });
            }
            reply.send(Response::error(format!("{e:#}")));
        }
    }
}

fn sync_live_agy_id_at(sess: &mut Session, pty: &PtyManager) -> bool {
    if sess.tool != "agy" {
        return false;
    }
    let Some(pid) = pty.child_pid(&sess.id) else {
        return false;
    };
    let Some(cid) = import::detect_live_agy_conversation_id(pid) else {
        return false;
    };
    if sess.agent_session_id.as_deref() == Some(cid.as_str()) {
        return false;
    }
    sess.agent_session_id = Some(cid);
    true
}

fn sync_all_live_agy_ids(state: &mut DaemonState, pty: &PtyManager) {
    let mut updated = false;
    for sess in &mut state.sessions {
        if sess.status.is_alive() && sync_live_agy_id_at(sess, pty) {
            updated = true;
        }
    }
    if updated {
        state.persist();
    }
}

fn spawn_ai_rename_job(
    state: &DaemonState,
    pty: &Arc<PtyManager>,
    internal_tx: &mpsc::UnboundedSender<InternalEvent>,
    target_ids: Vec<String>,
    only_default_names: bool,
    force: bool,
    reply: Option<ipc::Reply>,
) {
    let mut items: Vec<(ai_rename::SessionDigestInput, Option<u64>)> =
        Vec::with_capacity(target_ids.len());
    for sid in target_ids {
        let Some(sess) = state.sessions.iter().find(|s| s.id == sid) else {
            continue;
        };
        let pane_plain = if sess.status.is_alive() {
            pty.capture_pane(&sess.id, 120, false).ok()
        } else {
            None
        };
        let prev_hash = state
            .runtime
            .get(&sess.id)
            .and_then(|m| m.last_rename_digest_hash);
        items.push((
            ai_rename::SessionDigestInput {
                id: sess.id.clone(),
                tool: sess.tool.clone(),
                directory: sess.directory.clone(),
                agent_session_id: sess.agent_session_id.clone(),
                worktree_branch: sess.worktree_branch.clone(),
                summary: sess.summary.clone(),
                pane_plain,
            },
            prev_hash,
        ));
    }

    let cfg = state.config.ai_rename.clone();
    let tx = internal_tx.clone();

    tokio::spawn(async move {
        let inputs: Vec<ai_rename::SessionDigestInput> =
            items.iter().map(|(inp, _)| inp.clone()).collect();
        let prev_hashes: HashMap<String, Option<u64>> = items
            .iter()
            .map(|(inp, h)| (inp.id.clone(), *h))
            .collect();

        let prepared = match tokio::task::spawn_blocking(move || {
            ai_rename::extract_digests(&inputs)
        })
        .await
        {
            Ok(p) => p,
            Err(e) => {
                let _ = tx.send(InternalEvent::AiRenameDone {
                    results: Err(format!("digest extraction task failed: {e}")),
                    only_default_names,
                    reply,
                });
                return;
            }
        };

        let mut skipped = 0usize;
        let mut to_send = Vec::new();
        let mut hashes: HashMap<String, u64> = HashMap::new();
        for prep in prepared {
            let prev = prev_hashes.get(&prep.digest.id).copied().flatten();
            if !prep.has_signal() || (!force && prev == Some(prep.hash)) {
                skipped += 1;
                continue;
            }
            hashes.insert(prep.digest.id.clone(), prep.hash);
            to_send.push(prep.digest);
        }

        if to_send.is_empty() {
            let _ = tx.send(InternalEvent::AiRenameDone {
                results: Ok(AiRenameBatchResult {
                    entries: Vec::new(),
                    skipped,
                    tool_used: String::new(),
                }),
                only_default_names,
                reply,
            });
            return;
        }

        let results = match ai_rename::generate_names(&to_send, &cfg).await {
            Ok((names, tool_used)) => {
                let mut entries = Vec::with_capacity(names.len());
                for d in &to_send {
                    if let Some(new_name) = names.get(&d.id) {
                        let h = hashes.get(&d.id).copied().unwrap_or(0);
                        entries.push((d.id.clone(), new_name.clone(), h));
                    } else {
                        skipped += 1;
                    }
                }
                Ok(AiRenameBatchResult {
                    entries,
                    skipped,
                    tool_used,
                })
            }
            Err(e) => Err(format!("{e:#}")),
        };

        let _ = tx.send(InternalEvent::AiRenameDone {
            results,
            only_default_names,
            reply,
        });
    });
}

fn find_live_conversation_owner<'a>(
    sessions: &'a [Session],
    excluding_session_id: &str,
    tool: &str,
    conversation_id: &str,
) -> Option<&'a Session> {
    sessions.iter().find(|other| {
        other.id != excluding_session_id
            && other.status.is_alive()
            && other.tool == tool
            && other.agent_session_id.as_deref() == Some(conversation_id)
    })
}

fn choose_revive_command(
    tool: &str,
    agent_session_id: Option<&str>,
    extra_flags: &[String],
    claude_exists: impl Fn(&str) -> bool,
) -> String {
    let clean_id = agent_session_id.map(str::trim).filter(|s| !s.is_empty());
    if tool == "claude"
        && let Some(cid) = clean_id
        && !claude_exists(cid)
    {
        return build_launch_plan_with_session_id_and_flags(tool, None, Some(cid), extra_flags)
            .shell_command;
    }
    build_revive_command_with_flags(tool, clean_id, extra_flags)
}

fn finish_restart_session(
    state: &mut DaemonState,
    hub: &Hub,
    remote: &Arc<MeshManager>,
    pty: &Arc<PtyManager>,
    session_id: &str,
    reply: ipc::Reply,
) {
    let Some(idx) = state.find_session_idx(session_id) else {
        reply.send(Response::error(format!("session not found: {session_id}")));
        return;
    };
    let sess = state.sessions[idx].clone();
    if !std::path::Path::new(&sess.directory).is_dir() {
        reply.send(Response::error(format!(
            "directory no longer exists: {}",
            sess.directory
        )));
        return;
    }
    if state.refresh_config_if_modified() {
        remote.sync_peers();
    }
    let wiring = state.mcp_wiring(&sess.tool);
    let plan = build_launch_plan_with_flags(&sess.tool, None, &wiring.extra_flags);
    let sock = socket_path().to_string_lossy().into_owned();

    match spawn_session_pty(
        pty,
        &sess.id,
        &sess.directory,
        &plan.shell_command,
        &wiring.extra_env,
        &sock,
    ) {
        Ok(()) => {
            state.sessions[idx].agent_session_id = plan.agent_session_id;
            state.sessions[idx].status = SessionStatus::Starting;
            state.sessions[idx].summary.clear();
            state.sessions[idx].updated_at = now_secs();
            state.reset_runtime(&sess.id, None, true);
            let updated = state.sessions[idx].clone();
            state.publish(hub, remote, true);
            reply.send(Response::Session(Box::new(updated)));
        }
        Err(e) => {
            state.sessions[idx].status = SessionStatus::Dead;
            state.reset_runtime(&sess.id, None, false);
            state.publish(hub, remote, true);
            reply.send(Response::error(format!("{e:#}")));
        }
    }
}

enum RouteDecision {
    Local(Request),
    Remote { host_id: String, req: Request },
    Error(String),
}

fn split_inline_host<'a>(remote: &MeshManager, key: &'a str) -> (Option<&'a str>, &'a str) {
    let trimmed = key.trim();
    let cand = trimmed.strip_prefix('@').unwrap_or(trimmed);
    if let Some((prefix, rest)) = cand.split_once('/')
        && !prefix.is_empty()
        && !rest.is_empty()
        && (is_local_host(prefix) || remote.has_peer(prefix))
    {
        return (Some(prefix), rest);
    }
    (None, trimmed)
}

fn route_request(state: &DaemonState, remote: &MeshManager, req: Request) -> RouteDecision {
    // 1. Explicit `host_id` on request takes highest precedence.
    if let Some(h) = req.explicit_host_id().filter(|h| !h.trim().is_empty()) {
        if !is_local_host(h) {
            return RouteDecision::Remote {
                host_id: normalize_host_id(h),
                req,
            };
        }
        return RouteDecision::Local(req);
    }

    // 2. For session-targeted requests without explicit host_id, check inline `host/session`
    //    or fall back to remote session ownership if not found locally.
    let session_target: Option<&str> = match &req {
        Request::SendPrompt { session_id, .. }
        | Request::SendKeys { session_id, .. }
        | Request::ReadPane { session_id, .. }
        | Request::KillSession { session_id, .. }
        | Request::ReviveSession { session_id, .. }
        | Request::RestartSession { session_id, .. }
        | Request::RenameSession { session_id, .. }
        | Request::MoveSession { session_id, .. }
        | Request::ReorderSession { session_id, .. }
        | Request::GetDiff { session_id, .. }
        | Request::ArchiveSession { session_id, .. }
        | Request::AcknowledgeSession { session_id, .. }
        | Request::DeleteSession { session_id, .. } => Some(session_id.as_str()),
        Request::AiRenameSessions { session_ids, .. } if session_ids.len() == 1 => {
            Some(session_ids[0].as_str())
        }
        _ => None,
    };
    if let Some(raw_key) = session_target {
        let (inline_host, stripped) = split_inline_host(remote, raw_key);
        if let Some(h) = inline_host {
            let h_owned = h.to_owned();
            let stripped_owned = stripped.to_owned();
            let rewritten = rewrite_session_id(req, stripped_owned);
            if is_local_host(&h_owned) {
                return RouteDecision::Local(rewritten);
            }
            return RouteDecision::Remote {
                host_id: normalize_host_id(&h_owned),
                req: rewritten,
            };
        }
        let local_found = state.find_session_idx(raw_key).is_some();
        match remote.find_remote_session_host(raw_key) {
            Ok(Some((remote_host, canonical_id))) => {
                if local_found {
                    return RouteDecision::Error(format!(
                        "ambiguous session `{raw_key}` exists on hosts [local, {remote_host}]; qualify as <host>/{raw_key}"
                    ));
                }
                return RouteDecision::Remote {
                    host_id: remote_host,
                    req: rewrite_session_id(req, canonical_id),
                };
            }
            Ok(None) => return RouteDecision::Local(req),
            Err(msg) => return RouteDecision::Error(msg),
        }
    }

    // 3. For group-targeted requests without explicit host_id, check remote group ownership
    //    if not found locally.
    let group_target: Option<&str> = match &req {
        Request::RenameGroup { group_id, .. }
        | Request::ToggleGroup { group_id, .. }
        | Request::DeleteGroup { group_id, .. } => Some(group_id.as_str()),
        _ => None,
    };
    if let Some(raw_gid) = group_target {
        let local_found = state.find_group_idx(raw_gid).is_some();
        match remote.find_remote_group_host(raw_gid) {
            Ok(Some((remote_host, canonical_gid))) => {
                if local_found {
                    return RouteDecision::Error(format!(
                        "ambiguous group `{raw_gid}` exists on hosts [local, {remote_host}]; specify --host"
                    ));
                }
                return RouteDecision::Remote {
                    host_id: remote_host,
                    req: rewrite_group_id(req, canonical_gid),
                };
            }
            Ok(None) => return RouteDecision::Local(req),
            Err(msg) => return RouteDecision::Error(msg),
        }
    }

    RouteDecision::Local(req)
}

fn rewrite_session_id(mut req: Request, new_id: String) -> Request {
    match &mut req {
        Request::SendPrompt { session_id, .. }
        | Request::SendKeys { session_id, .. }
        | Request::ReadPane { session_id, .. }
        | Request::KillSession { session_id, .. }
        | Request::ReviveSession { session_id, .. }
        | Request::RestartSession { session_id, .. }
        | Request::RenameSession { session_id, .. }
        | Request::MoveSession { session_id, .. }
        | Request::ReorderSession { session_id, .. }
        | Request::GetDiff { session_id, .. }
        | Request::ArchiveSession { session_id, .. }
        | Request::AcknowledgeSession { session_id, .. }
        | Request::DeleteSession { session_id, .. } => {
            *session_id = new_id;
        }
        Request::AiRenameSessions { session_ids, .. } if session_ids.len() == 1 => {
            session_ids[0] = new_id;
        }
        _ => {}
    }
    req
}

fn rewrite_group_id(mut req: Request, new_id: String) -> Request {
    match &mut req {
        Request::RenameGroup { group_id, .. }
        | Request::ToggleGroup { group_id, .. }
        | Request::DeleteGroup { group_id, .. } => {
            *group_id = new_id;
        }
        _ => {}
    }
    req
}

fn complete_local_dirs(prefix: &str, base_dir: Option<&str>) -> Vec<String> {
    let trimmed = prefix.trim();
    let keep_tilde = trimmed == "~" || trimmed.starts_with("~/");
    let base = base_dir
        .filter(|s| !s.trim().is_empty())
        .map(expand_path)
        .unwrap_or_else(home_dir);

    let (search_dir, name_prefix, display_prefix) = if trimmed.is_empty() {
        (base, String::new(), String::new())
    } else if trimmed == "~" {
        (home_dir(), String::new(), "~/".to_owned())
    } else {
        let expanded = if keep_tilde || trimmed.starts_with('/') {
            expand_path(trimmed)
        } else {
            base.join(trimmed)
        };
        if trimmed.ends_with('/') {
            (expanded, String::new(), trimmed.to_owned())
        } else {
            let parent = expanded
                .parent()
                .map(std::path::Path::to_path_buf)
                .unwrap_or_else(|| base.clone());
            let stem = expanded
                .file_name()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_default();
            let disp = match trimmed.rfind('/') {
                Some(idx) => trimmed[..=idx].to_owned(),
                None => String::new(),
            };
            (parent, stem, disp)
        }
    };

    let show_hidden = name_prefix.starts_with('.');
    let name_low = name_prefix.to_ascii_lowercase();
    let Ok(rd) = std::fs::read_dir(&search_dir) else {
        return Vec::new();
    };
    let mut out: Vec<String> = Vec::new();
    for entry in rd.flatten() {
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        let is_dir = ft.is_dir() || (ft.is_symlink() && entry.path().is_dir());
        if !is_dir {
            continue;
        }
        let fname = entry.file_name().to_string_lossy().into_owned();
        if !show_hidden && fname.starts_with('.') {
            continue;
        }
        if !name_low.is_empty() && !fname.to_ascii_lowercase().starts_with(&name_low) {
            continue;
        }
        let formatted = if display_prefix.is_empty() {
            if keep_tilde {
                format!("~/{fname}/")
            } else {
                let full = search_dir.join(&fname);
                format!("{}/", shorten_home(&full.to_string_lossy()))
            }
        } else {
            format!("{display_prefix}{fname}/")
        };
        out.push(formatted);
    }
    out.sort();
    out.truncate(30);
    out
}

/// Returns `true` if `veltermd` should shut down.
#[allow(clippy::too_many_arguments)]
async fn handle_request(
    state: &mut DaemonState,
    hub: &Hub,
    remote: &Arc<MeshManager>,
    pty: &Arc<PtyManager>,
    media: &MediaLibrary,
    internal_tx: &mpsc::UnboundedSender<InternalEvent>,
    req: Request,
    reply: ipc::Reply,
) -> bool {
    // Handle mesh & peer management requests locally before session/group routing.
    match req {
        Request::MeshStatus => {
            let room_id = remote
                .cluster_key
                .read()
                .map(|g| g.room_id())
                .unwrap_or_default();
            reply.send(Response::MeshStatus {
                node_id: remote.identity.node_id,
                name: remote.local_name.clone(),
                listen_addr: remote.bound_addr().map(|a| a.to_string()),
                relay_url: remote.relay_url(),
                cluster_room_id: room_id,
                peers: remote.trust.all_trusted(),
                pending: remote.pending_peers(),
            });
            false
        }
        Request::PeerPairPrepare => {
            let (code, qr_uri) = remote.prepare_pairing_invite();
            reply.send(Response::PairInvite {
                code,
                qr_uri,
                node_id: remote.identity.node_id,
                relay_url: remote.relay_url(),
            });
            false
        }
        Request::PeerPairComplete {
            code,
            relay_url,
            relay_token,
            initiator,
        } => {
            let remote_c = Arc::clone(remote);
            tokio::spawn(async move {
                match remote_c
                    .complete_spake2_pairing(&code, relay_url, relay_token, initiator)
                    .await
                {
                    Ok((peer, sas)) => reply.send(Response::PeerPaired { peer, sas }),
                    Err(e) => reply.send(Response::error(format!("pairing failed: {e:#}"))),
                }
            });
            false
        }
        Request::PeerApprove { target, role } => {
            match remote.approve_pending_peer(&target, role) {
                Ok(peer) => {
                    let sas = remote
                        .cluster_key
                        .read()
                        .map(|ck| {
                            NodeId::sas_code(&remote.identity.node_id, &peer.node_id, ck.as_bytes())
                        })
                        .unwrap_or_default();
                    state.publish(hub, remote, false);
                    reply.send(Response::PeerPaired { peer, sas });
                }
                Err(msg) => reply.send(Response::error(msg)),
            }
            false
        }
        Request::PeerTrust {
            name,
            node_id,
            role,
            endpoints,
        } => {
            let entry = PeerEntry {
                name,
                node_id,
                role,
                endpoints,
                color: None,
                trusted_at: Some(format!("{}", now_secs())),
            };
            match remote.trust_peer(entry) {
                Ok(peer) => {
                    state.publish(hub, remote, false);
                    reply.send(Response::ok(format!(
                        "trusted {} ({})",
                        peer.name,
                        peer.node_id.short()
                    )));
                }
                Err(msg) => reply.send(Response::error(msg)),
            }
            false
        }
        Request::PeerUntrust { target } => {
            match remote.untrust_peer(&target) {
                Ok(Some(removed)) => {
                    state.publish(hub, remote, false);
                    reply.send(Response::ok(format!(
                        "untrusted {} ({})",
                        removed.name,
                        removed.node_id.short()
                    )));
                }
                Ok(None) => reply.send(Response::error(format!("peer not found: {target}"))),
                Err(msg) => reply.send(Response::error(msg)),
            }
            false
        }
        Request::PeerConnect { target } => {
            if is_local_host(&target) {
                reply.send(Response::ok("local node is always connected"));
                return false;
            }
            match remote.connect_peer(&target) {
                Ok(()) => reply.send(Response::ok(format!("connecting to {target}"))),
                Err(msg) => reply.send(Response::error(msg)),
            }
            false
        }
        Request::PeerDisconnect { target } => {
            match remote.disconnect_peer(&target) {
                Ok(()) => reply.send(Response::ok(format!("disconnected {target}"))),
                Err(msg) => reply.send(Response::error(msg)),
            }
            false
        }
        Request::ClusterRotateKey => {
            match remote.rotate_cluster_key() {
                Ok(room_id) => reply.send(Response::ok(format!(
                    "rotated cluster key (new room={}...)",
                    &room_id[..12.min(room_id.len())]
                ))),
                Err(e) => {
                    reply.send(Response::error(format!("failed to rotate cluster key: {e:#}")))
                }
            }
            false
        }
        other => {
            // Route to remote Peer if targeted there.
            let local_req = match route_request(state, remote, other) {
                RouteDecision::Local(r) => r,
                RouteDecision::Error(msg) => {
                    reply.send(Response::error(msg));
                    return false;
                }
                RouteDecision::Remote { host_id, req } => {
                    let remote_c = Arc::clone(remote);
                    tokio::spawn(async move {
                        let resp = match req {
                            Request::ReorderSession {
                                session_id,
                                mut target_group_id,
                                target_group_name,
                                before_session_id,
                                ..
                            } => {
                                // Merged-group drag: auto-create matching group on remote peer if needed.
                                if let Some(gname) = target_group_name
                                    .as_deref()
                                    .map(str::trim)
                                    .filter(|s| !s.is_empty())
                                    && target_group_id.is_empty()
                                {
                                    if let Some(existing_gid) =
                                        remote_c.find_remote_group_id_by_name(&host_id, gname)
                                    {
                                        target_group_id = existing_gid;
                                    } else {
                                        match remote_c
                                            .forward_rpc(
                                                &host_id,
                                                Request::CreateGroup {
                                                    host_id: None,
                                                    name: gname.to_owned(),
                                                    directory: String::new(),
                                                },
                                            )
                                            .await
                                        {
                                            Response::Group(g) => target_group_id = g.id,
                                            err => {
                                                reply.send(err);
                                                return;
                                            }
                                        }
                                    }
                                }
                                remote_c
                                    .forward_rpc(
                                        &host_id,
                                        Request::ReorderSession {
                                            host_id: None,
                                            session_id,
                                            target_group_id,
                                            target_group_name: None,
                                            before_session_id,
                                        },
                                    )
                                    .await
                            }
                            normal => {
                                remote_c
                                    .forward_rpc(&host_id, normal.without_host_id())
                                    .await
                            }
                        };
                        reply.send(resp);
                    });
                    return false;
                }
            };
            handle_local_request(state, hub, remote, pty, media, internal_tx, local_req, reply)
                .await
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_local_request(
    state: &mut DaemonState,
    hub: &Hub,
    remote: &Arc<MeshManager>,
    pty: &Arc<PtyManager>,
    media: &MediaLibrary,
    internal_tx: &mpsc::UnboundedSender<InternalEvent>,
    req: Request,
    reply: ipc::Reply,
) -> bool {
    match req {
        Request::Show {
            host_id,
            session_id,
        } => {
            if state.reload_config() {
                remote.sync_peers();
            }
            let was_open = state.ui_child.is_some();
            if let Err(e) = state.spawn_ui(session_id.as_deref()) {
                reply.send(Response::error(format!("failed to launch veltermui: {e}")));
                return false;
            }
            state.publish(hub, remote, false);
            if was_open && let Some(sid) = session_id {
                hub.broadcast(Response::FocusSession {
                    host_id: host_id.unwrap_or_default(),
                    session_id: sid,
                });
            }
            reply.send(Response::ok("window shown"));
        }
        Request::Hide => {
            state.hide_ui().await;
            state.publish(hub, remote, false);
            reply.send(Response::ok("window hidden"));
        }
        Request::Quit => {
            state.hide_ui().await;
            reply.send_and_ack(Response::ok("veltermd shutting down")).await;
            return true;
        }
        Request::CompleteDir {
            prefix, base_dir, ..
        } => {
            tokio::spawn(async move {
                let prefix_c = prefix.clone();
                let entries = tokio::task::spawn_blocking(move || {
                    complete_local_dirs(&prefix_c, base_dir.as_deref())
                })
                .await
                .unwrap_or_default();
                reply.send(Response::DirCompletions {
                    host_id: LOCAL_HOST_ID.to_owned(),
                    prefix,
                    entries,
                });
            });
        }
        Request::CreateSession {
            name,
            tool,
            directory,
            group_id,
            prompt,
            saved_prompt,
            worktree,
            ..
        } => {
            if state.reload_config() {
                remote.sync_peers();
            }
            let group_id = match resolve_group_id_strict(&state.groups, group_id.as_deref()) {
                Ok(g) => g,
                Err(msg) => {
                    reply.send(Response::error(msg));
                    return false;
                }
            };
            let base_dir = resolve_session_dir(&state.groups, &group_id, directory.as_deref());
            if !std::path::Path::new(&base_dir).is_dir() {
                reply.send(Response::error(format!(
                    "directory does not exist: {base_dir}"
                )));
                return false;
            }
            let tool_id = tool
                .as_deref()
                .map(normalize_tool_id)
                .filter(|s| !s.is_empty())
                .unwrap_or(&state.default_tool)
                .to_owned();

            // Expand optional saved prompt template and prepend to prompt.
            let combined_prompt = match (
                saved_prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()),
                prompt.as_deref().map(str::trim).filter(|s| !s.is_empty()),
            ) {
                (Some(sname), Some(extra)) => match state.resolve_saved_prompt(sname) {
                    Ok(body) => Some(format!("{body}\n\n{extra}")),
                    Err(e) => {
                        reply.send(Response::error(e));
                        return false;
                    }
                },
                (Some(sname), None) => match state.resolve_saved_prompt(sname) {
                    Ok(body) => Some(body),
                    Err(e) => {
                        reply.send(Response::error(e));
                        return false;
                    }
                },
                (None, Some(extra)) => Some(extra.to_owned()),
                (None, None) => None,
            };

            let id = state.unique_id();
            let short_id: String = id.chars().take(4).collect();
            let clean_name = name
                .map(|n| n.trim().to_owned())
                .filter(|n| !n.is_empty())
                .unwrap_or_else(|| format!("{}-{short_id}", basename(&base_dir)));

            let wiring = state.mcp_wiring(&tool_id);
            let plan = build_launch_plan_with_flags(
                &tool_id,
                combined_prompt.as_deref(),
                &wiring.extra_flags,
            );
            let sock = socket_path().to_string_lossy().into_owned();
            let pending = PendingSessionCreate {
                id,
                clean_name,
                tool_id,
                group_id,
                base_dir,
                combined_prompt,
                wiring,
                plan,
                sock,
            };

            if worktree {
                let tx_c = internal_tx.clone();
                let base_dir_c = pending.base_dir.clone();
                let clean_name_c = pending.clean_name.clone();
                let id_c = pending.id.clone();
                tokio::spawn(async move {
                    let result = match tokio::task::spawn_blocking(move || {
                        git::create_worktree(&base_dir_c, &clean_name_c, &id_c)
                    })
                    .await
                    {
                        Ok(Ok(wt)) => Ok(wt),
                        Ok(Err(e)) => Err(format!("{e:#}")),
                        Err(e) => Err(format!("worktree task failed: {e}")),
                    };
                    let _ = tx_c.send(InternalEvent::WorktreeCreateDone {
                        pending: Box::new(pending),
                        result,
                        reply,
                    });
                });
            } else {
                finish_create_session(state, hub, remote, pty, pending, None, reply);
            }
        }
        Request::SendPrompt {
            session_id, prompt, ..
        } => {
            if prompt.trim().is_empty() {
                reply.send(Response::error("prompt cannot be empty"));
                return false;
            }
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            if !state.sessions[idx].status.is_alive() {
                reply.send(Response::error("session is dead — revive it first"));
                return false;
            }
            let sid = state.sessions[idx].id.clone();
            let pty_c = Arc::clone(pty);
            let tx_c = internal_tx.clone();
            tokio::spawn(async move {
                let result = pty_c.send_prompt(&sid, &prompt).await;
                let _ = tx_c.send(InternalEvent::PromptSendDone {
                    session_id: sid,
                    result,
                    reply,
                });
            });
        }
        Request::SendKeys {
            session_id, keys, ..
        } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            if !state.sessions[idx].status.is_alive() {
                reply.send(Response::error("session is dead"));
                return false;
            }
            let sid = state.sessions[idx].id.clone();
            let pty_c = Arc::clone(pty);
            tokio::spawn(async move {
                match pty_c.send_keys(&sid, &keys).await {
                    Ok(()) => reply.send(Response::ok("keys sent")),
                    Err(e) => reply.send(Response::error(format!("{e:#}"))),
                }
            });
        }
        Request::ReadPane {
            session_id,
            lines,
            ansi,
            ..
        } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let sess_id = state.sessions[idx].id.clone();
            let status = state.sessions[idx].status;
            if !status.is_alive() {
                reply.send(Response::Pane {
                    host_id: String::new(),
                    session_id: sess_id,
                    status,
                    content: String::new(),
                });
                return false;
            }
            match pty.capture_pane(&sess_id, lines, ansi) {
                Ok(content) => reply.send(Response::Pane {
                    host_id: String::new(),
                    session_id: sess_id,
                    status,
                    content,
                }),
                Err(e) => reply.send(Response::error(format!("{e:#}"))),
            }
        }
        Request::GetDiff { session_id, .. } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let sid = state.sessions[idx].id.clone();
            let dir = state.sessions[idx].directory.clone();
            tokio::spawn(async move {
                let res =
                    tokio::task::spawn_blocking(move || git::collect_session_diff(&sid, &dir))
                        .await;
                match res {
                    Ok(Ok(diff)) => reply.send(Response::Diff(Box::new(diff))),
                    Ok(Err(e)) => reply.send(Response::error(format!("{e:#}"))),
                    Err(e) => reply.send(Response::error(format!("diff task failed: {e}"))),
                }
            });
        }
        Request::KillSession { session_id, .. } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            sync_live_agy_id_at(&mut state.sessions[idx], pty);
            let sid = state.sessions[idx].id.clone();
            pty.kill(&sid);
            state.sessions[idx].status = SessionStatus::Dead;
            state.sessions[idx].updated_at = now_secs();
            state.reset_runtime(&sid, None, false);
            state.publish(hub, remote, true);
            reply.send(Response::ok("session killed"));
        }
        Request::ReviveSession { session_id, .. } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let sess = state.sessions[idx].clone();
            if sess.status.is_alive() {
                reply.send(Response::error("session is already running"));
                return false;
            }
            if !std::path::Path::new(&sess.directory).is_dir() {
                reply.send(Response::error(format!(
                    "directory no longer exists: {}",
                    sess.directory
                )));
                return false;
            }
            if let Some(cid) = sess
                .agent_session_id
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && let Some(other) = find_live_conversation_owner(&state.sessions, &sess.id, &sess.tool, cid)
            {
                reply.send(Response::error(format!(
                    "conversation already open in running session '{}' ({})",
                    other.name, other.id
                )));
                return false;
            }
            if state.refresh_config_if_modified() {
                remote.sync_peers();
            }
            let wiring = state.mcp_wiring(&sess.tool);
            let revive_cmd = choose_revive_command(
                &sess.tool,
                sess.agent_session_id.as_deref(),
                &wiring.extra_flags,
                import::claude_session_exists_on_disk,
            );
            let sock = socket_path().to_string_lossy().into_owned();

            match spawn_session_pty(
                pty,
                &sess.id,
                &sess.directory,
                &revive_cmd,
                &wiring.extra_env,
                &sock,
            ) {
                Ok(()) => {
                    state.sessions[idx].status = SessionStatus::Starting;
                    state.sessions[idx].updated_at = now_secs();
                    state.reset_runtime(&sess.id, None, true);
                    let updated = state.sessions[idx].clone();
                    state.publish(hub, remote, true);
                    reply.send(Response::Session(Box::new(updated)));
                }
                Err(e) => reply.send(Response::error(format!("{e:#}"))),
            }
        }
        Request::RestartSession { session_id, .. } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let sess = state.sessions[idx].clone();
            if !std::path::Path::new(&sess.directory).is_dir() {
                reply.send(Response::error(format!(
                    "directory no longer exists: {}",
                    sess.directory
                )));
                return false;
            }
            if pty.is_alive(&sess.id) || sess.status.is_alive() {
                let pty_c = Arc::clone(pty);
                let sid = sess.id;
                let tx_c = internal_tx.clone();
                tokio::spawn(async move {
                    pty_c.kill_and_wait(&sid).await;
                    let _ = tx_c.send(InternalEvent::RestartReady {
                        session_id: sid,
                        reply,
                    });
                });
            } else {
                finish_restart_session(state, hub, remote, pty, &sess.id, reply);
            }
        }
        Request::RenameSession {
            session_id, name, ..
        } => {
            let clean = name.trim();
            if clean.is_empty() {
                reply.send(Response::error("name cannot be empty"));
                return false;
            }
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let sid = state.sessions[idx].id.clone();
            state.sessions[idx].name = clean.to_owned();
            state.runtime.entry(sid).or_default().auto_rename_attempted = true;
            let updated = state.sessions[idx].clone();
            state.publish(hub, remote, true);
            reply.send(Response::Session(Box::new(updated)));
        }
        Request::AiRenameSessions {
            session_ids,
            only_default_names,
            force,
            ..
        } => {
            if state.refresh_config_if_modified() {
                remote.sync_peers();
            }
            let target_ids: Vec<String> = if session_ids.is_empty() {
                state
                    .sessions
                    .iter()
                    .filter(|s| !s.archived && (!only_default_names || s.has_default_name()))
                    .map(|s| s.id.clone())
                    .collect()
            } else {
                let mut resolved = Vec::with_capacity(session_ids.len());
                for key in &session_ids {
                    if let Some(idx) = state.find_session_idx(key) {
                        let s = &state.sessions[idx];
                        if (!only_default_names || s.has_default_name())
                            && !resolved.contains(&s.id)
                        {
                            resolved.push(s.id.clone());
                        }
                    } else if session_ids.len() == 1 {
                        reply.send(Response::error(format!("session not found: {key}")));
                        return false;
                    }
                }
                resolved
            };
            if target_ids.is_empty() {
                reply.send(Response::AiRenamed {
                    host_id: LOCAL_HOST_ID.to_owned(),
                    renamed: Vec::new(),
                    skipped: 0,
                    tool_used: String::new(),
                });
                return false;
            }
            spawn_ai_rename_job(
                state,
                pty,
                internal_tx,
                target_ids,
                only_default_names,
                force,
                Some(reply),
            );
        }
        Request::MoveSession {
            session_id,
            group_id,
            ..
        } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let resolved = match resolve_group_id_strict(&state.groups, Some(&group_id)) {
                Ok(g) => g,
                Err(msg) => {
                    reply.send(Response::error(msg));
                    return false;
                }
            };
            state.sessions[idx].group_id = resolved;
            let updated = state.sessions[idx].clone();
            state.publish(hub, remote, true);
            reply.send(Response::Session(Box::new(updated)));
        }
        Request::ReorderSession {
            session_id,
            target_group_id,
            target_group_name,
            before_session_id,
            ..
        } => {
            let Some(src_idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let resolved_group = if let Some(gname) = target_group_name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                && target_group_id.trim().is_empty()
            {
                if let Some(existing) = state
                    .groups
                    .iter()
                    .find(|g| g.name.eq_ignore_ascii_case(gname))
                {
                    existing.id.clone()
                } else {
                    let new_g = Group {
                        id: state.unique_id(),
                        name: gname.to_owned(),
                        directory: String::new(),
                        collapsed: false,
                        host_id: String::new(),
                    };
                    let gid = new_g.id.clone();
                    state.groups.push(new_g);
                    gid
                }
            } else {
                match resolve_group_id_strict(&state.groups, Some(&target_group_id)) {
                    Ok(g) => g,
                    Err(msg) => {
                        reply.send(Response::error(msg));
                        return false;
                    }
                }
            };
            // Self-target reorder (`before_session_id` == self): update group in place without
            // removing and appending to the end of the session list.
            let is_self_target = before_session_id.as_deref().is_some_and(|bid| {
                bid == state.sessions[src_idx].id || bid == session_id
            });
            let moved = if is_self_target {
                state.sessions[src_idx].group_id = resolved_group;
                state.sessions[src_idx].clone()
            } else {
                let mut item = state.sessions.remove(src_idx);
                item.group_id = resolved_group;
                let insert_at = before_session_id
                    .as_deref()
                    .and_then(|bid| state.sessions.iter().position(|s| s.id == bid))
                    .unwrap_or(state.sessions.len());
                state.sessions.insert(insert_at, item.clone());
                item
            };
            state.publish(hub, remote, true);
            reply.send(Response::Session(Box::new(moved)));
        }
        Request::ArchiveSession {
            session_id,
            archived,
            ..
        } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            state.sessions[idx].archived = archived;
            let updated = state.sessions[idx].clone();
            state.publish(hub, remote, true);
            reply.send(Response::Session(Box::new(updated)));
        }
        Request::AcknowledgeSession { session_id, .. } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::ok("noop"));
                return false;
            };
            if state.sessions[idx].status == SessionStatus::Finished {
                state.sessions[idx].status = SessionStatus::Idle;
                state.publish(hub, remote, true);
            }
            reply.send(Response::ok("acknowledged"));
        }
        Request::DeleteSession { session_id, .. } => {
            let Some(idx) = state.find_session_idx(&session_id) else {
                reply.send(Response::error(format!("session not found: {session_id}")));
                return false;
            };
            let removed = state.sessions.remove(idx);
            state.runtime.remove(&removed.id);
            media.forget(&removed.id);
            state.publish(hub, remote, true);
            let pty_c = Arc::clone(pty);
            tokio::spawn(async move {
                pty_c.kill_and_wait(&removed.id).await;
                if let Some(repo) = removed.worktree_repo {
                    let wt_dir = removed.directory;
                    let branch = removed.worktree_branch;
                    let _ = tokio::task::spawn_blocking(move || {
                        git::remove_worktree(&repo, &wt_dir, branch.as_deref(), false);
                    })
                    .await;
                }
                trim_allocator();
                reply.send(Response::ok(format!("deleted {}", removed.name)));
            });
        }
        Request::CreateGroup {
            name, directory, ..
        } => {
            let clean = name.trim();
            if clean.is_empty() {
                reply.send(Response::error("group name cannot be empty"));
                return false;
            }
            let dir = if directory.trim().is_empty() {
                String::new()
            } else {
                let p = expand_path(&directory);
                std::fs::canonicalize(&p)
                    .unwrap_or(p)
                    .to_string_lossy()
                    .into_owned()
            };
            let group = Group {
                id: state.unique_id(),
                name: clean.to_owned(),
                directory: dir,
                collapsed: false,
                host_id: String::new(),
            };
            state.groups.push(group.clone());
            state.publish(hub, remote, true);
            reply.send(Response::Group(Box::new(group)));
        }
        Request::RenameGroup { group_id, name, .. } => {
            let clean = name.trim();
            if clean.is_empty() {
                reply.send(Response::error("group name cannot be empty"));
                return false;
            }
            let Some(idx) = state.find_group_idx(&group_id) else {
                reply.send(Response::error(format!("group not found: {group_id}")));
                return false;
            };
            state.groups[idx].name = clean.to_owned();
            let updated = state.groups[idx].clone();
            state.publish(hub, remote, true);
            reply.send(Response::Group(Box::new(updated)));
        }
        Request::ToggleGroup { group_id, .. } => {
            let Some(idx) = state.find_group_idx(&group_id) else {
                reply.send(Response::error(format!("group not found: {group_id}")));
                return false;
            };
            state.groups[idx].collapsed = !state.groups[idx].collapsed;
            let updated = state.groups[idx].clone();
            state.publish(hub, remote, true);
            reply.send(Response::Group(Box::new(updated)));
        }
        Request::DeleteGroup { group_id, .. } => {
            let Some(idx) = state.find_group_idx(&group_id) else {
                reply.send(Response::error(format!("group not found: {group_id}")));
                return false;
            };
            let removed = state.groups.remove(idx);
            for s in &mut state.sessions {
                if s.group_id == removed.id {
                    s.group_id.clear();
                }
            }
            state.publish(hub, remote, true);
            reply.send(Response::ok(format!("deleted group {}", removed.name)));
        }
        Request::DiscoverExternal {
            tool,
            limit,
            exclude_imported,
            ..
        } => {
            let existing = state.sessions.clone();
            tokio::spawn(async move {
                let res = tokio::task::spawn_blocking(move || {
                    import::discover_external(tool.as_deref(), limit, exclude_imported, &existing)
                })
                .await;
                match res {
                    Ok(sessions) => reply.send(Response::ExternalSessions {
                        host_id: String::new(),
                        sessions,
                    }),
                    Err(e) => reply.send(Response::error(format!("discover failed: {e}"))),
                }
            });
        }
        Request::ImportSessions {
            items,
            group_id,
            launch,
            ..
        } => {
            let explicit_group = match resolve_group_id_strict(&state.groups, group_id.as_deref()) {
                Ok(g) => g,
                Err(msg) => {
                    reply.send(Response::error(msg));
                    return false;
                }
            };
            if state.refresh_config_if_modified() {
                remote.sync_peers();
            }
            let sock = socket_path().to_string_lossy().into_owned();
            let home_fallback = home_dir().to_string_lossy().into_owned();
            let mut created: Vec<Session> = Vec::new();
            let mut skipped = 0usize;

            for item in items {
                let tool = normalize_tool_id(&item.tool).to_owned();
                let ext_id = item.external_id.trim().to_owned();
                if ext_id.is_empty() || (tool != "claude" && tool != "agy") {
                    skipped += 1;
                    continue;
                }
                if state.sessions.iter().any(|s| {
                    s.tool == tool && s.agent_session_id.as_deref() == Some(ext_id.as_str())
                }) {
                    skipped += 1;
                    continue;
                }

                let raw_dir = item.directory.trim();
                let dir = if !raw_dir.is_empty() {
                    let p = expand_path(raw_dir);
                    if p.is_dir() {
                        std::fs::canonicalize(&p)
                            .unwrap_or(p)
                            .to_string_lossy()
                            .into_owned()
                    } else {
                        home_fallback.clone()
                    }
                } else {
                    home_fallback.clone()
                };

                let target_group = if !explicit_group.is_empty() {
                    explicit_group.clone()
                } else {
                    state
                        .groups
                        .iter()
                        .find(|g| !g.directory.is_empty() && g.directory == dir)
                        .map(|g| g.id.clone())
                        .unwrap_or_default()
                };

                let clean_name = item.name.trim();
                let name = if clean_name.is_empty() {
                    format!("{tool}-{}", short_id_prefix(&ext_id))
                } else {
                    clean_name.to_owned()
                };

                let id = state.unique_id();
                let ts = if item.updated_at > 0 {
                    item.updated_at
                } else {
                    now_secs()
                };

                let mut status = SessionStatus::Dead;
                let mut summary = "Imported · run :revive (:v) to resume".to_owned();
                let mut launched = false;

                if launch {
                    let wiring = state.mcp_wiring(&tool);
                    let cmd = build_revive_command_with_flags(
                        &tool,
                        Some(&ext_id),
                        &wiring.extra_flags,
                    );
                    match spawn_session_pty(pty, &id, &dir, &cmd, &wiring.extra_env, &sock) {
                        Ok(()) => {
                            status = SessionStatus::Starting;
                            summary = "Resuming…".to_owned();
                            state.reset_runtime(&id, None, true);
                            launched = true;
                        }
                        Err(e) => {
                            eprintln!(
                                "veltermd: failed to launch imported session {id} ({tool}): {e:#}"
                            );
                        }
                    }
                }

                let sess = Session {
                    id,
                    name,
                    tool,
                    group_id: target_group,
                    directory: dir,
                    agent_session_id: Some(ext_id),
                    worktree_branch: None,
                    worktree_repo: None,
                    status,
                    summary,
                    archived: false,
                    created_at: ts,
                    updated_at: if launched { now_secs() } else { ts },
                    host_id: String::new(),
                    media_count: 0,
                    media_revision: 0,
                };
                state.sessions.push(sess.clone());
                created.push(sess);
            }

            if !created.is_empty() {
                state.publish(hub, remote, true);
            }
            reply.send(Response::Imported {
                host_id: String::new(),
                sessions: created,
                skipped,
            });
        }
        Request::Attach { .. }
        | Request::Status
        | Request::Watch
        | Request::WaitSession { .. }
        | Request::ListMedia { .. }
        | Request::GetMedia { .. }
        | Request::Mux { .. }
        | Request::MeshStatus
        | Request::PeerPairPrepare
        | Request::PeerPairComplete { .. }
        | Request::PeerApprove { .. }
        | Request::PeerTrust { .. }
        | Request::PeerUntrust { .. }
        | Request::PeerConnect { .. }
        | Request::PeerDisconnect { .. }
        | Request::ClusterRotateKey => {
            reply.send(Response::error("handled on transport"));
        }
    }
    false
}

fn resolve_group_id_strict(
    groups: &[Group],
    raw: Option<&str>,
) -> std::result::Result<String, String> {
    let Some(raw) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return Ok(String::new());
    };
    if raw.eq_ignore_ascii_case("root") {
        return Ok(String::new());
    }
    groups
        .iter()
        .find(|g| g.id == raw || g.name.eq_ignore_ascii_case(raw))
        .map(|g| g.id.clone())
        .ok_or_else(|| format!("group not found: {raw}"))
}

fn resolve_session_dir(groups: &[Group], group_id: &str, raw_dir: Option<&str>) -> String {
    if let Some(d) = raw_dir.map(str::trim).filter(|s| !s.is_empty()) {
        let p = expand_path(d);
        return std::fs::canonicalize(&p)
            .unwrap_or(p)
            .to_string_lossy()
            .into_owned();
    }
    if !group_id.is_empty()
        && let Some(g) = groups.iter().find(|g| g.id == group_id)
        && !g.directory.is_empty()
    {
        return g.directory.clone();
    }
    home_dir().to_string_lossy().into_owned()
}

fn apply_status_hysteresis(
    prev_status: SessionStatus,
    res: velterm_core::status::ClassifyResult,
    content_changed: bool,
    meta: &mut RuntimeMeta,
    now_inst: Instant,
) -> SessionStatus {
    let mut next_status = res.status;

    if prev_status == SessionStatus::Starting {
        let started_at = *meta.starting_since.get_or_insert(now_inst);
        if next_status == SessionStatus::Starting
            && !content_changed
            && now_inst.duration_since(started_at) >= Duration::from_secs(8)
        {
            next_status = SessionStatus::Idle;
        }
    }

    if prev_status == SessionStatus::Working {
        let in_grace = meta
            .working_grace_until
            .is_some_and(|deadline| now_inst < deadline);
        if !in_grace {
            meta.working_grace_until = None;
        }
        if res.explicit_working {
            // Only clear working grace on an explicit working signal, never on generic
            // prompt-echo `content_changed == true`.
            meta.stable_polls = 0;
            meta.working_grace_until = None;
        } else if next_status == SessionStatus::Working {
            meta.stable_polls = 0;
        } else if in_grace
            && (matches!(next_status, SessionStatus::Idle | SessionStatus::Finished)
                || (next_status == SessionStatus::Waiting && res.ends_with_question))
        {
            next_status = SessionStatus::Working;
        } else if (next_status == SessionStatus::Finished
            || (next_status == SessionStatus::Waiting && res.ends_with_question))
            && !content_changed
        {
            meta.stable_polls = meta.stable_polls.saturating_add(1);
            if meta.stable_polls < 2 {
                next_status = SessionStatus::Working;
            } else {
                meta.stable_polls = 0;
            }
        }
    } else {
        meta.stable_polls = 0;
    }

    if next_status != SessionStatus::Starting {
        meta.starting_since = None;
    }

    next_status
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut h = 0xcbf2_9ce4_8422_2325u64;
    for &b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

#[cfg(test)]
mod tests {
    use super::*;
    use velterm_core::status::ClassifyResult;

    #[test]
    fn working_grace_survives_prompt_echo_and_question_requires_two_stable_polls() {
        let t0 = Instant::now();
        let mut meta = RuntimeMeta {
            working_grace_until: Some(t0 + Duration::from_secs(2)),
            ..Default::default()
        };

        // Generic content change (e.g. prompt echo) must NOT clear working_grace_until.
        let st1 = apply_status_hysteresis(
            SessionStatus::Working,
            ClassifyResult {
                status: SessionStatus::Working,
                explicit_working: false,
                ends_with_question: false,
            },
            true,
            &mut meta,
            t0 + Duration::from_millis(200),
        );
        assert_eq!(st1, SessionStatus::Working);
        assert!(meta.working_grace_until.is_some());

        // Still inside grace: resting pane stays Working.
        let st2 = apply_status_hysteresis(
            SessionStatus::Working,
            ClassifyResult {
                status: SessionStatus::Finished,
                explicit_working: false,
                ends_with_question: false,
            },
            false,
            &mut meta,
            t0 + Duration::from_millis(500),
        );
        assert_eq!(st2, SessionStatus::Working);

        // After grace expires: ends_with_question Waiting requires 2 stable polls!
        let q_res = ClassifyResult {
            status: SessionStatus::Waiting,
            explicit_working: false,
            ends_with_question: true,
        };
        let after_grace = t0 + Duration::from_secs(3);
        assert_eq!(
            apply_status_hysteresis(SessionStatus::Working, q_res, false, &mut meta, after_grace),
            SessionStatus::Working
        );
        assert_eq!(
            apply_status_hysteresis(
                SessionStatus::Working,
                q_res,
                false,
                &mut meta,
                after_grace + Duration::from_millis(450),
            ),
            SessionStatus::Waiting
        );
    }

    #[test]
    fn explicit_waiting_dialog_transitions_immediately_without_hysteresis() {
        let t0 = Instant::now();
        let mut meta = RuntimeMeta {
            working_grace_until: Some(t0 + Duration::from_secs(2)),
            ..Default::default()
        };
        let dialog = ClassifyResult {
            status: SessionStatus::Waiting,
            explicit_working: false,
            ends_with_question: false,
        };
        assert_eq!(
            apply_status_hysteresis(SessionStatus::Working, dialog, false, &mut meta, t0),
            SessionStatus::Waiting
        );
    }

    #[test]
    fn starting_falls_back_to_idle_only_after_8s_timeout() {
        let t0 = Instant::now();
        let mut meta = RuntimeMeta {
            starting_since: Some(t0),
            ..Default::default()
        };
        let starting = ClassifyResult {
            status: SessionStatus::Starting,
            explicit_working: false,
            ends_with_question: false,
        };
        assert_eq!(
            apply_status_hysteresis(
                SessionStatus::Starting,
                starting,
                false,
                &mut meta,
                t0 + Duration::from_secs(3),
            ),
            SessionStatus::Starting
        );
        assert_eq!(
            apply_status_hysteresis(
                SessionStatus::Starting,
                starting,
                false,
                &mut meta,
                t0 + Duration::from_secs(9),
            ),
            SessionStatus::Idle
        );
    }

    #[test]
    fn resolve_group_id_strict_normalizes_root_and_matches_id_or_name() {
        let groups = vec![Group {
            id: "g1".into(),
            name: "Backend".into(),
            directory: String::new(),
            collapsed: false,
            host_id: String::new(),
        }];
        assert_eq!(resolve_group_id_strict(&groups, None).unwrap(), "");
        assert_eq!(resolve_group_id_strict(&groups, Some("  ")).unwrap(), "");
        assert_eq!(resolve_group_id_strict(&groups, Some("root")).unwrap(), "");
        assert_eq!(resolve_group_id_strict(&groups, Some(" ROOT ")).unwrap(), "");
        assert_eq!(resolve_group_id_strict(&groups, Some("g1")).unwrap(), "g1");
        assert_eq!(resolve_group_id_strict(&groups, Some("backend")).unwrap(), "g1");
        assert!(resolve_group_id_strict(&groups, Some("missing")).is_err());
    }

    #[test]
    fn choose_revive_command_falls_back_to_session_id_for_unpersisted_claude() {
        let flags = vec!["--mcp-config".into(), "/tmp/mcp.json".into()];
        let uuid = "11111111-2222-4333-8444-555555555555";
        let unpersisted = choose_revive_command("claude", Some(uuid), &flags, |_| false);
        assert_eq!(
            unpersisted,
            format!("claude --mcp-config '/tmp/mcp.json' --session-id '{uuid}'")
        );
        let persisted = choose_revive_command("claude", Some(uuid), &flags, |_| true);
        assert_eq!(
            persisted,
            format!("claude --mcp-config '/tmp/mcp.json' --resume '{uuid}'")
        );
        let agy_cmd = choose_revive_command("agy", Some(uuid), &[], |_| false);
        assert_eq!(agy_cmd, format!("agy --conversation '{uuid}'"));
    }

    #[test]
    fn duplicate_conversation_owner_detects_only_live_matching_tool_and_id() {
        let mk = |id: &str, tool: &str, cid: Option<&str>, status: SessionStatus| Session {
            id: id.into(),
            name: format!("sess-{id}"),
            tool: tool.into(),
            group_id: String::new(),
            directory: "/tmp".into(),
            agent_session_id: cid.map(str::to_owned),
            worktree_branch: None,
            worktree_repo: None,
            status,
            summary: String::new(),
            archived: false,
            created_at: 0,
            updated_at: 0,
            host_id: String::new(),
            media_count: 0,
            media_revision: 0,
        };
        let sessions = vec![
            mk("s1", "agy", Some("uuid-a"), SessionStatus::Idle),
            mk("s2", "agy", Some("uuid-a"), SessionStatus::Dead),
            mk("s3", "claude", Some("uuid-a"), SessionStatus::Working),
        ];
        // Reviving s2 sees live s1 owning uuid-a on agy.
        let owner = find_live_conversation_owner(&sessions, "s2", "agy", "uuid-a");
        assert_eq!(owner.map(|s| s.id.as_str()), Some("s1"));
        // Different tool doesn't collide, and self doesn't collide.
        assert!(find_live_conversation_owner(&sessions, "s1", "agy", "uuid-a").is_none());
        assert!(find_live_conversation_owner(&sessions, "s3", "claude", "uuid-a").is_none());
    }
}
