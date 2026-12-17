//! Multi-machine SSH federation supervisor for `veltermd`.
//!
//! Manages per-host OpenSSH `ControlMaster` connections and multiplexed `velterm proxy`
//! stdio channels for:
//! - Live `Watch` snapshot aggregation (with `PROTOCOL_VERSION` check & remote alert relay)
//! - On-demand JSON-lines RPC forwarding
//! - Bidirectional framed binary PTY `Attach` stream splicing
//! - Exponential-backoff reconnects while preserving dimmed last-known remote sessions

use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::mpsc;
use velterm_core::config::HostConfig;
use velterm_core::model::{
    DaemonStatus, Group, HostConnectionState, HostInfo, Session, SessionStatus, ToolInfo,
    is_local_host, normalize_host_id,
};
use velterm_core::protocol::{
    IPC_MAX_LINE_BYTES, PROTOCOL_VERSION, PTY_FRAME_ERROR, Request, Response, encode_pty_frame,
};
use velterm_core::store::uid_tmp_dir;
use velterm_core::tools::shell_quote;

const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(15);
const MASTER_READY_TIMEOUT: Duration = Duration::from_secs(12);
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(20);
const NOTIFY_DEBOUNCE: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum RemoteEvent {
    StateChanged,
    FocusSession { host_id: String, session_id: String },
    SessionAlert {
        host_id: String,
        session_name: String,
        status: SessionStatus,
        summary: String,
    },
}

#[derive(Debug, Clone, Copy)]
enum HostCmd {
    Connect,
    Disconnect,
    Shutdown,
    AuthWarmed,
}

#[derive(Default)]
struct RemoteHostSnapshot {
    conn_state: HostConnectionState,
    error: Option<String>,
    home_dir: String,
    tools: Vec<ToolInfo>,
    default_tool: String,
    groups: Vec<Group>,
    sessions: Vec<Session>,
    seen_initial_status: bool,
    prev_statuses: HashMap<String, SessionStatus>,
    last_notified: HashMap<String, Instant>,
}

struct RemoteHostEntry {
    config: HostConfig,
    config_managed: bool,
    ctl_path: PathBuf,
    snapshot: Mutex<RemoteHostSnapshot>,
    cmd_tx: mpsc::UnboundedSender<HostCmd>,
}

impl RemoteHostEntry {
    fn host_info(&self) -> HostInfo {
        let snap = self
            .snapshot
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        HostInfo {
            id: self.config.name.clone(),
            ssh: self.config.ssh.clone(),
            state: snap.conn_state,
            error: snap.error.clone(),
            home_dir: snap.home_dir.clone(),
            tools: snap.tools.clone(),
            default_tool: snap.default_tool.clone(),
            color: self.config.color.clone(),
            auto_connect: self.config.auto_connect,
            config_managed: self.config_managed,
        }
    }
}

pub struct RemoteManager {
    entries: RwLock<Vec<Arc<RemoteHostEntry>>>,
    events_tx: mpsc::UnboundedSender<RemoteEvent>,
}

impl RemoteManager {
    pub fn new(events_tx: mpsc::UnboundedSender<RemoteEvent>) -> Arc<Self> {
        Arc::new(Self {
            entries: RwLock::new(Vec::new()),
            events_tx,
        })
    }

    /// Synchronizes the running remote supervisors with the merged list of
    /// `(HostConfig, config_managed)` entries from `config.toml` + `state.json`.
    pub fn sync_hosts(&self, desired: Vec<(HostConfig, bool)>) {
        let mut to_stop = Vec::new();
        {
            let mut guard = self.entries.write().unwrap_or_else(|e| e.into_inner());

            // Remove hosts no longer present or whose SSH target / args / bin changed.
            let mut kept: Vec<Arc<RemoteHostEntry>> = Vec::with_capacity(desired.len());
            for existing in guard.drain(..) {
                let matching = desired.iter().find(|(cfg, _)| {
                    cfg.name.eq_ignore_ascii_case(&existing.config.name)
                        && cfg.ssh == existing.config.ssh
                        && cfg.remote_bin == existing.config.remote_bin
                        && cfg.ssh_args == existing.config.ssh_args
                        && cfg.color == existing.config.color
                        && cfg.auto_connect == existing.config.auto_connect
                });
                if matching.is_some() {
                    kept.push(existing);
                } else {
                    to_stop.push(existing);
                }
            }

            // Spawn supervisors for new/updated hosts in desired order.
            let mut ordered: Vec<Arc<RemoteHostEntry>> = Vec::with_capacity(desired.len());
            for (cfg, config_managed) in desired {
                if is_local_host(&cfg.name) {
                    continue;
                }
                if let Some(pos) = kept
                    .iter()
                    .position(|e| e.config.name.eq_ignore_ascii_case(&cfg.name))
                {
                    ordered.push(kept.remove(pos));
                } else {
                    let entry = spawn_host_entry(cfg, config_managed, self.events_tx.clone());
                    ordered.push(entry);
                }
            }
            to_stop.extend(kept);
            *guard = ordered;
        }

        for old in to_stop {
            let _ = old.cmd_tx.send(HostCmd::Shutdown);
        }
        let _ = self.events_tx.send(RemoteEvent::StateChanged);
    }

    pub fn host_infos(&self) -> Vec<HostInfo> {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard.iter().map(|e| e.host_info()).collect()
    }

    pub fn merged_remote_groups_and_sessions(&self) -> (Vec<Group>, Vec<Session>) {
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let mut groups = Vec::new();
        let mut sessions = Vec::new();
        for entry in guard.iter() {
            let snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            groups.extend(snap.groups.iter().cloned());
            sessions.extend(snap.sessions.iter().cloned());
        }
        (groups, sessions)
    }

    pub fn has_host(&self, host_id: &str) -> bool {
        self.get_entry(host_id).is_some()
    }

    pub fn host_config_and_ctl(&self, host_id: &str) -> Option<(HostConfig, PathBuf)> {
        self.get_entry(host_id)
            .map(|e| (e.config.clone(), e.ctl_path.clone()))
    }

    pub fn connect_host(&self, host_id: &str) -> Result<()> {
        let entry = self
            .get_entry(host_id)
            .with_context(|| format!("host not found: {host_id}"))?;
        let _ = entry.cmd_tx.send(HostCmd::Connect);
        Ok(())
    }

    pub fn disconnect_host(&self, host_id: &str) -> Result<()> {
        let entry = self
            .get_entry(host_id)
            .with_context(|| format!("host not found: {host_id}"))?;
        let _ = entry.cmd_tx.send(HostCmd::Disconnect);
        Ok(())
    }

    pub fn notify_auth_warmed(&self, host_id: &str) {
        if let Some(entry) = self.get_entry(host_id) {
            let _ = entry.cmd_tx.send(HostCmd::AuthWarmed);
        }
    }

    /// Gracefully shuts down all local SSH `ControlMaster` connections without stopping
    /// any remote `veltermd` daemons.
    pub async fn shutdown_all(&self) {
        let entries: Vec<Arc<RemoteHostEntry>> = {
            let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
            guard.clone()
        };
        for entry in &entries {
            let _ = entry.cmd_tx.send(HostCmd::Shutdown);
        }
        for entry in &entries {
            close_control_master(&entry.config, &entry.ctl_path).await;
        }
    }

    /// Finds the group ID on `host_id` matching `name` (case-insensitive), if any.
    pub fn find_remote_group_id_by_name(&self, host_id: &str, name: &str) -> Option<String> {
        let entry = self.get_entry(host_id)?;
        let snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snap.groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(name.trim()))
            .map(|g| g.id.clone())
    }

    /// Resolves which remote host owns a session ID or name when no explicit `host_id` was given.
    pub fn find_remote_session_host(&self, key: &str) -> std::result::Result<Option<(String, String)>, String> {
        let key = key.trim();
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let mut id_hits: Vec<(String, String)> = Vec::new();
        let mut name_hits: Vec<(String, String)> = Vec::new();
        for entry in guard.iter() {
            let snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            for s in &snap.sessions {
                if s.id == key {
                    id_hits.push((entry.config.name.clone(), s.id.clone()));
                } else if s.name == key {
                    name_hits.push((entry.config.name.clone(), s.id.clone()));
                }
            }
        }
        if id_hits.len() == 1 {
            return Ok(Some(id_hits.remove(0)));
        }
        if id_hits.len() > 1 {
            let hosts: Vec<&str> = id_hits.iter().map(|(h, _)| h.as_str()).collect();
            return Err(format!(
                "ambiguous session id `{key}` exists on hosts [{}]; qualify as <host>/{key}",
                hosts.join(", ")
            ));
        }
        if name_hits.len() == 1 {
            return Ok(Some(name_hits.remove(0)));
        }
        if name_hits.len() > 1 {
            let hosts: Vec<&str> = name_hits.iter().map(|(h, _)| h.as_str()).collect();
            return Err(format!(
                "ambiguous session `{key}` exists on hosts [{}]; qualify as <host>/{key}",
                hosts.join(", ")
            ));
        }
        Ok(None)
    }

    /// Resolves which remote host owns a group ID or name when no explicit `host_id` was given.
    pub fn find_remote_group_host(&self, key: &str) -> std::result::Result<Option<(String, String)>, String> {
        let key = key.trim();
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        let mut hits: Vec<(String, String)> = Vec::new();
        for entry in guard.iter() {
            let snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            for g in &snap.groups {
                if g.id == key || g.name.eq_ignore_ascii_case(key) {
                    hits.push((entry.config.name.clone(), g.id.clone()));
                }
            }
        }
        if hits.len() == 1 {
            return Ok(Some(hits.remove(0)));
        }
        if hits.len() > 1 {
            let hosts: Vec<&str> = hits.iter().map(|(h, _)| h.as_str()).collect();
            return Err(format!(
                "ambiguous group `{key}` exists on hosts [{}]; specify --host",
                hosts.join(", ")
            ));
        }
        Ok(None)
    }

    /// Forwards a single JSON-lines RPC request to `host_id` and tags the response with `host_id`.
    pub async fn forward_rpc(
        &self,
        host_id: &str,
        req: Request,
        timeout: Option<Duration>,
    ) -> Response {
        let Some(entry) = self.get_entry(host_id) else {
            return Response::error(format!("host not found: {host_id}"));
        };
        let state = {
            let snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            (snap.conn_state, snap.error.clone())
        };
        if !state.0.is_online() {
            let reason = state
                .1
                .unwrap_or_else(|| state.0.as_str().to_owned());
            return Response::error(format!("host '{}' is offline ({reason})", entry.config.name));
        }

        let clean_req = req.without_host_id();
        let timeout_dur = timeout.unwrap_or(DEFAULT_RPC_TIMEOUT);
        let fut = async {
            let mut chan = open_proxy_channel(&entry.config, &entry.ctl_path).await?;
            let mut line = serde_json::to_vec(&clean_req)?;
            line.push(b'\n');
            chan.write_all(&line).await?;
            chan.flush().await?;
            chan.shutdown_write().await;

            let mut reader = BufReader::new(chan.read_half());
            let mut raw = Vec::new();
            let got = read_bounded_async_line(&mut reader, &mut raw, IPC_MAX_LINE_BYTES).await?;
            if !got {
                bail!("remote host '{}' closed RPC stream without replying", entry.config.name);
            }
            let s = std::str::from_utf8(&raw).context("remote RPC reply was not valid UTF-8")?;
            let resp: Response =
                serde_json::from_str(s.trim()).context("invalid JSON reply from remote host")?;
            Ok::<Response, anyhow::Error>(tag_response_host(resp, &entry.config.name))
        };

        match tokio::time::timeout(timeout_dur, fut).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => Response::error(format!("remote '{}' RPC failed: {e:#}", entry.config.name)),
            Err(_) => Response::error(format!("remote '{}' RPC timed out", entry.config.name)),
        }
    }

    /// Streams a remote `Request::Attach` bidirectionally between the local UI/CLI socket
    /// and a multiplexed `velterm proxy` channel on `host_id`.
    ///
    /// `mirror` is forwarded as-is, and the remote daemon's frames (including mirror
    /// `PTY_FRAME_RESIZE` size frames) are spliced through byte-for-byte. A remote daemon that
    /// would ignore `mirror` can't be reached here: hosts whose protocol version differs from
    /// `PROTOCOL_VERSION` (v4 added mirror) are held in `VersionMismatch` and never go online,
    /// so the attach is refused below with "host ... is offline (remote veltermd protocol ...)".
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_attach<R, W>(
        &self,
        host_id: &str,
        session_id: &str,
        cols: u16,
        rows: u16,
        xpixel: u16,
        ypixel: u16,
        mirror: bool,
        mut local_read: R,
        mut local_write: W,
        pre_buf: Vec<u8>,
    ) -> std::io::Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let Some(entry) = self.get_entry(host_id) else {
            send_pty_error(&mut local_write, &format!("host not found: {host_id}")).await;
            return Ok(());
        };
        let state = {
            let snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            (snap.conn_state, snap.error.clone())
        };
        if !state.0.is_online() {
            let reason = state.1.unwrap_or_else(|| state.0.as_str().to_owned());
            send_pty_error(
                &mut local_write,
                &format!("host '{}' is offline ({reason})", entry.config.name),
            )
            .await;
            return Ok(());
        }

        let mut chan = match tokio::time::timeout(
            Duration::from_secs(10),
            open_proxy_channel(&entry.config, &entry.ctl_path),
        )
        .await
        {
            Ok(Ok(c)) => c,
            Ok(Err(e)) => {
                send_pty_error(
                    &mut local_write,
                    &format!("remote attach to '{}' failed: {e:#}", entry.config.name),
                )
                .await;
                return Ok(());
            }
            Err(_) => {
                send_pty_error(
                    &mut local_write,
                    &format!("remote attach to '{}' timed out", entry.config.name),
                )
                .await;
                return Ok(());
            }
        };

        let attach_req = Request::Attach {
            host_id: None,
            session_id: session_id.to_owned(),
            cols,
            rows,
            xpixel,
            ypixel,
            mirror,
        };
        let Ok(mut line) = serde_json::to_vec(&attach_req) else {
            send_pty_error(&mut local_write, "failed to serialize attach request").await;
            return Ok(());
        };
        line.push(b'\n');
        if let Err(e) = chan.write_all(&line).await {
            send_pty_error(&mut local_write, &format!("remote attach write failed: {e}")).await;
            return Ok(());
        }
        if !pre_buf.is_empty() && chan.write_all(&pre_buf).await.is_err() {
            send_pty_error(&mut local_write, "remote attach disconnected").await;
            return Ok(());
        }
        let _ = chan.flush().await;

        let (mut remote_read, mut remote_write, mut _child_guard) = chan.into_split();

        let mut local_to_remote = vec![0u8; 16 * 1024];
        let mut remote_to_local = vec![0u8; 32 * 1024];

        loop {
            tokio::select! {
                res = local_read.read(&mut local_to_remote) => {
                    match res {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            if remote_write.write_all(&local_to_remote[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
                res = remote_read.read(&mut remote_to_local) => {
                    match res {
                        Ok(0) => {
                            // Remote stream closed (session exited or SSH dropped).
                            break;
                        }
                        Err(_) => {
                            send_pty_error(
                                &mut local_write,
                                &format!("connection to '{}' lost — reconnecting", entry.config.name),
                            ).await;
                            break;
                        }
                        Ok(n) => {
                            if local_write.write_all(&remote_to_local[..n]).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
        Ok(())
    }

    fn get_entry(&self, host_id: &str) -> Option<Arc<RemoteHostEntry>> {
        let norm = normalize_host_id(host_id);
        let guard = self.entries.read().unwrap_or_else(|e| e.into_inner());
        guard
            .iter()
            .find(|e| e.config.name.eq_ignore_ascii_case(&norm))
            .cloned()
    }
}

async fn send_pty_error<W: AsyncWrite + Unpin>(write: &mut W, msg: &str) {
    let mut frame = Vec::new();
    encode_pty_frame(&mut frame, PTY_FRAME_ERROR, msg.as_bytes());
    let _ = write.write_all(&frame).await;
}

fn spawn_host_entry(
    config: HostConfig,
    config_managed: bool,
    events_tx: mpsc::UnboundedSender<RemoteEvent>,
) -> Arc<RemoteHostEntry> {
    let ctl_path = control_socket_path(&config.name);
    let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
    let initial_state = if config.auto_connect {
        HostConnectionState::Connecting
    } else {
        HostConnectionState::Offline
    };
    let entry = Arc::new(RemoteHostEntry {
        config,
        config_managed,
        ctl_path,
        snapshot: Mutex::new(RemoteHostSnapshot {
            conn_state: initial_state,
            ..Default::default()
        }),
        cmd_tx,
    });
    let entry_c = Arc::clone(&entry);
    tokio::spawn(async move {
        run_host_supervisor(entry_c, cmd_rx, events_tx).await;
    });
    entry
}

pub fn control_socket_path(host_name: &str) -> PathBuf {
    let dir = uid_tmp_dir();
    let _ = std::fs::create_dir_all(&dir);
    let hash = fnv1a_32(host_name.as_bytes());
    dir.join(format!("ssh-{hash:08x}.ctl"))
}

pub fn build_interactive_auth_command(config: &HostConfig, ctl_path: &Path) -> String {
    let mut parts: Vec<String> = vec![
        "ssh".to_owned(),
        "-o".to_owned(),
        "ControlMaster=yes".to_owned(),
        "-o".to_owned(),
        format!("ControlPath={}", ctl_path.display()),
        "-o".to_owned(),
        "ControlPersist=600".to_owned(),
        "-o".to_owned(),
        "ServerAliveInterval=5".to_owned(),
        "-o".to_owned(),
        "ServerAliveCountMax=3".to_owned(),
    ];
    for arg in &config.ssh_args {
        parts.push(arg.clone());
    }
    parts.push("--".to_owned());
    parts.push(config.ssh.clone());
    parts.push("echo 'velterm: SSH ControlMaster ready — closing in 1s...' && sleep 1".to_owned());
    parts
        .into_iter()
        .map(|p| shell_quote(&p))
        .collect::<Vec<_>>()
        .join(" ")
}

fn fnv1a_32(bytes: &[u8]) -> u32 {
    let mut h = 0x811c_9dc5u32;
    for &b in bytes {
        h ^= b as u32;
        h = h.wrapping_mul(0x0100_0193);
    }
    h
}

fn tag_response_host(resp: Response, host_id: &str) -> Response {
    match resp {
        Response::Session(mut s) => {
            s.host_id = host_id.to_owned();
            Response::Session(s)
        }
        Response::Group(mut g) => {
            g.host_id = host_id.to_owned();
            Response::Group(g)
        }
        Response::Pane {
            session_id,
            status,
            content,
            ..
        } => Response::Pane {
            host_id: host_id.to_owned(),
            session_id,
            status,
            content,
        },
        Response::WaitResult {
            session_id,
            status,
            timed_out,
            summary,
            ..
        } => Response::WaitResult {
            host_id: host_id.to_owned(),
            session_id,
            status,
            timed_out,
            summary,
        },
        Response::FocusSession { session_id, .. } => Response::FocusSession {
            host_id: host_id.to_owned(),
            session_id,
        },
        Response::Diff(mut d) => {
            d.host_id = host_id.to_owned();
            Response::Diff(d)
        }
        Response::ExternalSessions { mut sessions, .. } => {
            for s in &mut sessions {
                s.host_id = host_id.to_owned();
            }
            Response::ExternalSessions {
                host_id: host_id.to_owned(),
                sessions,
            }
        }
        Response::Imported {
            mut sessions,
            skipped,
            ..
        } => {
            for s in &mut sessions {
                s.host_id = host_id.to_owned();
            }
            Response::Imported {
                host_id: host_id.to_owned(),
                sessions,
                skipped,
            }
        }
        Response::DirCompletions {
            prefix, entries, ..
        } => Response::DirCompletions {
            host_id: host_id.to_owned(),
            prefix,
            entries,
        },
        other => other,
    }
}

fn classify_ssh_stderr_is_auth(stderr: &str) -> bool {
    let low = stderr.to_ascii_lowercase();
    low.contains("permission denied")
        || low.contains("host key verification failed")
        || low.contains("authenticity of host")
        || low.contains("passphrase")
        || low.contains("publickey")
        || low.contains("verification code")
        || low.contains("two-factor")
        || low.contains("keyboard-interactive")
}

fn summarize_stderr(stderr: &str) -> String {
    stderr
        .lines()
        .map(str::trim)
        .rfind(|l| !l.is_empty() && !l.starts_with("Warning:"))
        .unwrap_or(stderr.trim())
        .chars()
        .take(160)
        .collect()
}

fn remote_proxy_shell_command(config: &HostConfig) -> String {
    let bin = config
        .remote_bin
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("velterm");
    let quoted_bin = if let Some(rest) = bin.strip_prefix("~/") {
        format!("\"$HOME\"/{}", shell_quote(rest))
    } else {
        shell_quote(bin)
    };
    format!(
        "PATH=\"$HOME/.local/bin:/usr/local/bin:/opt/homebrew/bin:$PATH\" exec {quoted_bin} proxy"
    )
}

async fn check_control_master(config: &HostConfig, ctl_path: &Path) -> bool {
    if !ctl_path.exists() {
        return false;
    }
    let mut cmd = Command::new("ssh");
    cmd.args(["-O", "check", "-o"])
        .arg(format!("ControlPath={}", ctl_path.display()))
        .arg("--")
        .arg(&config.ssh)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    matches!(
        tokio::time::timeout(Duration::from_secs(3), cmd.status()).await,
        Ok(Ok(st)) if st.success()
    )
}

async fn close_control_master(config: &HostConfig, ctl_path: &Path) {
    if !ctl_path.exists() {
        return;
    }
    let mut cmd = Command::new("ssh");
    cmd.args(["-O", "exit", "-o"])
        .arg(format!("ControlPath={}", ctl_path.display()))
        .arg("--")
        .arg(&config.ssh)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let _ = tokio::time::timeout(Duration::from_secs(2), cmd.status()).await;
    let _ = std::fs::remove_file(ctl_path);
}

enum MasterOutcome {
    Ready(Option<Child>),
    AuthFailed(String),
    Failed(String),
}

async fn ensure_control_master(config: &HostConfig, ctl_path: &Path) -> MasterOutcome {
    #[cfg(test)]
    if config.ssh.starts_with("unix://") {
        return MasterOutcome::Ready(None);
    }

    if check_control_master(config, ctl_path).await {
        return MasterOutcome::Ready(None);
    }
    let _ = std::fs::remove_file(ctl_path);

    let mut cmd = Command::new("ssh");
    cmd.args([
        "-N",
        "-T",
        "-o",
        "ControlMaster=yes",
        "-o",
        "ControlPersist=no",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
        "ServerAliveInterval=5",
        "-o",
        "ServerAliveCountMax=3",
        "-o",
        "ExitOnForwardFailure=yes",
        "-o",
    ])
    .arg(format!("ControlPath={}", ctl_path.display()));
    for arg in &config.ssh_args {
        cmd.arg(arg);
    }
    cmd.arg("--")
        .arg(&config.ssh)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true);

    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return MasterOutcome::Failed(format!("failed to spawn ssh: {e}")),
    };

    let stderr = child.stderr.take();
    let stderr_acc = Arc::new(Mutex::new(String::new()));
    let stderr_acc_c = Arc::clone(&stderr_acc);
    if let Some(err_pipe) = stderr {
        tokio::spawn(async move {
            let mut reader = BufReader::new(err_pipe);
            let mut line = Vec::with_capacity(256);
            loop {
                match read_bounded_async_line(&mut reader, &mut line, 4096).await {
                    Ok(false) | Err(_) => break,
                    Ok(true) => {
                        let s = String::from_utf8_lossy(&line);
                        let mut g = stderr_acc_c.lock().unwrap_or_else(|e| e.into_inner());
                        if g.len() < 4096 {
                            g.push_str(&s);
                        }
                    }
                }
            }
        });
    }

    let deadline = tokio::time::Instant::now() + MASTER_READY_TIMEOUT;
    loop {
        if let Ok(Some(status)) = child.try_wait() {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let raw_err = stderr_acc
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let msg = summarize_stderr(&raw_err);
            let detail = if msg.is_empty() {
                format!("ssh exited ({status})")
            } else {
                msg
            };
            if classify_ssh_stderr_is_auth(&raw_err) {
                return MasterOutcome::AuthFailed(detail);
            }
            return MasterOutcome::Failed(detail);
        }
        if ctl_path.exists() && check_control_master(config, ctl_path).await {
            return MasterOutcome::Ready(Some(child));
        }
        if tokio::time::Instant::now() >= deadline {
            let _ = child.kill().await;
            let _ = child.wait().await;
            let raw_err = stderr_acc
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .clone();
            let msg = summarize_stderr(&raw_err);
            return MasterOutcome::Failed(if msg.is_empty() {
                "ssh connection timed out".to_owned()
            } else {
                msg
            });
        }
        tokio::time::sleep(Duration::from_millis(60)).await;
    }
}

enum ProxyChannel {
    Ssh {
        child: Box<Child>,
        stdin: Option<tokio::process::ChildStdin>,
        stdout: Option<tokio::process::ChildStdout>,
    },
    #[cfg(test)]
    Unix {
        read: Option<tokio::net::unix::OwnedReadHalf>,
        write: Option<tokio::net::unix::OwnedWriteHalf>,
    },
}

enum ProxyRead {
    Ssh(tokio::process::ChildStdout),
    #[cfg(test)]
    Unix(tokio::net::unix::OwnedReadHalf),
}

enum ProxyWrite {
    Ssh(tokio::process::ChildStdin),
    #[cfg(test)]
    Unix(tokio::net::unix::OwnedWriteHalf),
}

impl AsyncRead for ProxyRead {
    fn poll_read(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &mut tokio::io::ReadBuf<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Ssh(s) => std::pin::Pin::new(s).poll_read(cx, buf),
            #[cfg(test)]
            Self::Unix(u) => std::pin::Pin::new(u).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for ProxyWrite {
    fn poll_write(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
        buf: &[u8],
    ) -> std::task::Poll<std::io::Result<usize>> {
        match self.get_mut() {
            Self::Ssh(s) => std::pin::Pin::new(s).poll_write(cx, buf),
            #[cfg(test)]
            Self::Unix(u) => std::pin::Pin::new(u).poll_write(cx, buf),
        }
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Ssh(s) => std::pin::Pin::new(s).poll_flush(cx),
            #[cfg(test)]
            Self::Unix(u) => std::pin::Pin::new(u).poll_flush(cx),
        }
    }

    fn poll_shutdown(
        self: std::pin::Pin<&mut Self>,
        cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<std::io::Result<()>> {
        match self.get_mut() {
            Self::Ssh(s) => std::pin::Pin::new(s).poll_shutdown(cx),
            #[cfg(test)]
            Self::Unix(u) => std::pin::Pin::new(u).poll_shutdown(cx),
        }
    }
}

struct ChildGuard(Option<Child>);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        if let Some(mut c) = self.0.take() {
            let _ = c.start_kill();
        }
    }
}

impl ProxyChannel {
    async fn write_all(&mut self, data: &[u8]) -> std::io::Result<()> {
        match self {
            Self::Ssh { stdin, .. } => {
                if let Some(s) = stdin.as_mut() {
                    s.write_all(data).await
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "stdin closed",
                    ))
                }
            }
            #[cfg(test)]
            Self::Unix { write, .. } => {
                if let Some(w) = write.as_mut() {
                    w.write_all(data).await
                } else {
                    Err(std::io::Error::new(
                        std::io::ErrorKind::BrokenPipe,
                        "socket closed",
                    ))
                }
            }
        }
    }

    async fn flush(&mut self) -> std::io::Result<()> {
        match self {
            Self::Ssh { stdin, .. } => {
                if let Some(s) = stdin.as_mut() {
                    s.flush().await
                } else {
                    Ok(())
                }
            }
            #[cfg(test)]
            Self::Unix { write, .. } => {
                if let Some(w) = write.as_mut() {
                    w.flush().await
                } else {
                    Ok(())
                }
            }
        }
    }

    async fn shutdown_write(&mut self) {
        match self {
            Self::Ssh { stdin, .. } => {
                if let Some(mut s) = stdin.take() {
                    let _ = s.shutdown().await;
                }
            }
            #[cfg(test)]
            Self::Unix { write, .. } => {
                if let Some(mut w) = write.take() {
                    let _ = w.shutdown().await;
                }
            }
        }
    }

    fn read_half(&mut self) -> ProxyRead {
        match self {
            Self::Ssh { stdout, .. } => {
                // Safe: only called once per ProxyChannel lifecycle.
                ProxyRead::Ssh(stdout.take().unwrap_or_else(|| unreachable!()))
            }
            #[cfg(test)]
            Self::Unix { read, .. } => {
                ProxyRead::Unix(read.take().unwrap_or_else(|| unreachable!()))
            }
        }
    }

    fn into_split(self) -> (ProxyRead, ProxyWrite, ChildGuard) {
        match self {
            Self::Ssh {
                child,
                stdin,
                stdout,
            } => (
                ProxyRead::Ssh(stdout.unwrap_or_else(|| unreachable!())),
                ProxyWrite::Ssh(stdin.unwrap_or_else(|| unreachable!())),
                ChildGuard(Some(*child)),
            ),
            #[cfg(test)]
            Self::Unix { read, write } => (
                ProxyRead::Unix(read.unwrap_or_else(|| unreachable!())),
                ProxyWrite::Unix(write.unwrap_or_else(|| unreachable!())),
                ChildGuard(None),
            ),
        }
    }
}

async fn open_proxy_channel(config: &HostConfig, ctl_path: &Path) -> Result<ProxyChannel> {
    #[cfg(test)]
    if let Some(sock) = config.ssh.strip_prefix("unix://") {
        let stream = tokio::net::UnixStream::connect(sock)
            .await
            .with_context(|| format!("connect test remote socket {sock}"))?;
        let (r, w) = stream.into_split();
        return Ok(ProxyChannel::Unix {
            read: Some(r),
            write: Some(w),
        });
    }

    let remote_cmd = remote_proxy_shell_command(config);
    let mut cmd = Command::new("ssh");
    cmd.args([
        "-T",
        "-o",
        "ControlMaster=no",
        "-o",
        "BatchMode=yes",
        "-o",
        "ConnectTimeout=8",
        "-o",
    ])
    .arg(format!("ControlPath={}", ctl_path.display()));
    for arg in &config.ssh_args {
        cmd.arg(arg);
    }
    cmd.arg("--")
        .arg(&config.ssh)
        .arg(remote_cmd)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .kill_on_drop(true);

    let mut child = cmd.spawn().context("failed to spawn ssh proxy channel")?;
    let stdin = child.stdin.take().context("missing ssh channel stdin")?;
    let stdout = child.stdout.take().context("missing ssh channel stdout")?;
    Ok(ProxyChannel::Ssh {
        child: Box::new(child),
        stdin: Some(stdin),
        stdout: Some(stdout),
    })
}

async fn read_bounded_async_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    out: &mut Vec<u8>,
    max_bytes: usize,
) -> std::io::Result<bool> {
    out.clear();
    loop {
        let buf = reader.fill_buf().await?;
        if buf.is_empty() {
            return Ok(!out.is_empty());
        }
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            let take = nl + 1;
            if out.len().saturating_add(take) > max_bytes {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "remote line exceeded max length",
                ));
            }
            out.extend_from_slice(&buf[..take]);
            reader.consume(take);
            return Ok(true);
        }
        let avail = buf.len();
        if out.len().saturating_add(avail) > max_bytes {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "remote line exceeded max length",
            ));
        }
        out.extend_from_slice(buf);
        reader.consume(avail);
    }
}

async fn run_host_supervisor(
    entry: Arc<RemoteHostEntry>,
    mut cmd_rx: mpsc::UnboundedReceiver<HostCmd>,
    events_tx: mpsc::UnboundedSender<RemoteEvent>,
) {
    let mut enabled = entry.config.auto_connect;
    let mut backoff = BACKOFF_INITIAL;

    loop {
        if !enabled {
            let Some(cmd) = cmd_rx.recv().await else {
                break;
            };
            match cmd {
                HostCmd::Connect | HostCmd::AuthWarmed => {
                    enabled = true;
                    backoff = BACKOFF_INITIAL;
                }
                HostCmd::Disconnect => {}
                HostCmd::Shutdown => break,
            }
            continue;
        }

        // Transition to Connecting / Reconnecting.
        {
            let mut snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
            snap.conn_state = if snap.seen_initial_status {
                HostConnectionState::Reconnecting
            } else {
                HostConnectionState::Connecting
            };
            snap.error = None;
        }
        let _ = events_tx.send(RemoteEvent::StateChanged);

        // Step 1: Ensure ControlMaster is running (interruptible by Disconnect/Shutdown).
        let master_res = tokio::select! {
            res = ensure_control_master(&entry.config, &entry.ctl_path) => res,
            cmd = cmd_rx.recv() => {
                match cmd {
                    None | Some(HostCmd::Shutdown) => {
                        close_control_master(&entry.config, &entry.ctl_path).await;
                        break;
                    }
                    Some(HostCmd::Disconnect) => {
                        enabled = false;
                        close_control_master(&entry.config, &entry.ctl_path).await;
                        set_host_state(&entry, HostConnectionState::Offline, None, &events_tx);
                        continue;
                    }
                    Some(HostCmd::Connect | HostCmd::AuthWarmed) => continue,
                }
            }
        };

        let mut master_child = match master_res {
            MasterOutcome::Ready(child) => child,
            MasterOutcome::AuthFailed(msg) => {
                enabled = false;
                set_host_state(&entry, HostConnectionState::AuthRequired, Some(msg), &events_tx);
                continue;
            }
            MasterOutcome::Failed(msg) => {
                let st = {
                    let snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
                    if snap.seen_initial_status {
                        HostConnectionState::Reconnecting
                    } else {
                        HostConnectionState::Offline
                    }
                };
                set_host_state(&entry, st, Some(msg), &events_tx);
                if !wait_backoff(&mut cmd_rx, backoff, &mut enabled, &entry, &events_tx).await {
                    break;
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };

        // Step 2: Open persistent `Watch` stream over `velterm proxy`.
        let watch_res = open_proxy_channel(&entry.config, &entry.ctl_path).await;
        let mut chan = match watch_res {
            Ok(c) => c,
            Err(e) => {
                if let Some(mut c) = master_child.take() {
                    let _ = c.kill().await;
                }
                set_host_state(
                    &entry,
                    HostConnectionState::Reconnecting,
                    Some(format!("proxy failed: {e:#}")),
                    &events_tx,
                );
                if !wait_backoff(&mut cmd_rx, backoff, &mut enabled, &entry, &events_tx).await {
                    break;
                }
                backoff = (backoff * 2).min(BACKOFF_MAX);
                continue;
            }
        };

        if let Err(e) = chan.write_all(b"{\"cmd\":\"watch\"}\n").await {
            if let Some(mut c) = master_child.take() {
                let _ = c.kill().await;
            }
            set_host_state(
                &entry,
                HostConnectionState::Reconnecting,
                Some(format!("watch handshake failed: {e}")),
                &events_tx,
            );
            if !wait_backoff(&mut cmd_rx, backoff, &mut enabled, &entry, &events_tx).await {
                break;
            }
            backoff = (backoff * 2).min(BACKOFF_MAX);
            continue;
        }
        let _ = chan.flush().await;

        let (read_half, _write_half, _chan_guard) = chan.into_split();
        let mut reader = BufReader::new(read_half);
        let mut line_buf = Vec::with_capacity(4096);
        let mut stop_retrying = false;
        let mut shutdown = false;

        loop {
            tokio::select! {
                res = read_bounded_async_line(&mut reader, &mut line_buf, IPC_MAX_LINE_BYTES) => {
                    match res {
                        Ok(false) => {
                            // EOF on watch stream.
                            break;
                        }
                        Err(e) => {
                            set_host_state(
                                &entry,
                                HostConnectionState::Reconnecting,
                                Some(format!("watch read error: {e}")),
                                &events_tx,
                            );
                            break;
                        }
                        Ok(true) => {
                            let Ok(text) = std::str::from_utf8(&line_buf) else {
                                continue;
                            };
                            let trimmed = text.trim();
                            if trimmed.is_empty() {
                                continue;
                            }
                            let Ok(resp) = serde_json::from_str::<Response>(trimmed) else {
                                continue;
                            };
                            match resp {
                                Response::Status(st) => {
                                    if st.protocol_version != 0
                                        && st.protocol_version != PROTOCOL_VERSION
                                    {
                                        set_host_state(
                                            &entry,
                                            HostConnectionState::VersionMismatch,
                                            Some(format!(
                                                "remote veltermd protocol v{} != local v{} — update remote veltermd",
                                                st.protocol_version, PROTOCOL_VERSION
                                            )),
                                            &events_tx,
                                        );
                                        stop_retrying = true;
                                        break;
                                    }
                                    backoff = BACKOFF_INITIAL;
                                    apply_remote_status(&entry, *st, &events_tx);
                                }
                                Response::FocusSession { session_id, .. } => {
                                    let _ = events_tx.send(RemoteEvent::FocusSession {
                                        host_id: entry.config.name.clone(),
                                        session_id,
                                    });
                                }
                                _ => {}
                            }
                        }
                    }
                }
                cmd = cmd_rx.recv() => {
                    match cmd {
                        None | Some(HostCmd::Shutdown) => {
                            shutdown = true;
                            break;
                        }
                        Some(HostCmd::Disconnect) => {
                            enabled = false;
                            stop_retrying = true;
                            break;
                        }
                        Some(HostCmd::Connect | HostCmd::AuthWarmed) => {
                            // Already connected; ignore.
                        }
                    }
                }
            }
        }

        drop(_chan_guard);
        if let Some(mut c) = master_child.take() {
            let _ = c.kill().await;
            let _ = c.wait().await;
        }
        if shutdown {
            close_control_master(&entry.config, &entry.ctl_path).await;
            break;
        }
        if stop_retrying {
            if !enabled {
                close_control_master(&entry.config, &entry.ctl_path).await;
                set_host_state(&entry, HostConnectionState::Offline, None, &events_tx);
            } else {
                // Version mismatch: disable retries until user explicitly reconnects.
                enabled = false;
            }
            continue;
        }

        // Unexpected disconnect: keep last-known sessions dimmed and auto-reconnect.
        set_host_state(
            &entry,
            HostConnectionState::Reconnecting,
            Some("connection lost — reconnecting".to_owned()),
            &events_tx,
        );
        if !wait_backoff(&mut cmd_rx, backoff, &mut enabled, &entry, &events_tx).await {
            break;
        }
        backoff = (backoff * 2).min(BACKOFF_MAX);
    }
}

async fn wait_backoff(
    cmd_rx: &mut mpsc::UnboundedReceiver<HostCmd>,
    dur: Duration,
    enabled: &mut bool,
    entry: &RemoteHostEntry,
    events_tx: &mpsc::UnboundedSender<RemoteEvent>,
) -> bool {
    tokio::select! {
        _ = tokio::time::sleep(dur) => true,
        cmd = cmd_rx.recv() => match cmd {
            None | Some(HostCmd::Shutdown) => false,
            Some(HostCmd::Disconnect) => {
                *enabled = false;
                close_control_master(&entry.config, &entry.ctl_path).await;
                set_host_state(entry, HostConnectionState::Offline, None, events_tx);
                true
            }
            Some(HostCmd::Connect | HostCmd::AuthWarmed) => true,
        }
    }
}

fn set_host_state(
    entry: &RemoteHostEntry,
    state: HostConnectionState,
    error: Option<String>,
    events_tx: &mpsc::UnboundedSender<RemoteEvent>,
) {
    {
        let mut snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        snap.conn_state = state;
        snap.error = error;
    }
    let _ = events_tx.send(RemoteEvent::StateChanged);
}

fn apply_remote_status(
    entry: &RemoteHostEntry,
    mut remote_status: DaemonStatus,
    events_tx: &mpsc::UnboundedSender<RemoteEvent>,
) {
    let host_id = &entry.config.name;
    // Keep only the remote host's own local groups/sessions (avoid transitive federation loops).
    remote_status.groups.retain(|g| is_local_host(&g.host_id));
    remote_status.sessions.retain(|s| is_local_host(&s.host_id));
    for g in &mut remote_status.groups {
        g.host_id = host_id.clone();
    }
    for s in &mut remote_status.sessions {
        s.host_id = host_id.clone();
    }

    let now = Instant::now();
    let mut alerts = Vec::new();
    {
        let mut snap = entry.snapshot.lock().unwrap_or_else(|e| e.into_inner());
        let was_initialized = snap.seen_initial_status;

        if was_initialized {
            for s in &remote_status.sessions {
                let prev = snap.prev_statuses.get(&s.id).copied();
                if prev.is_some_and(|p| p != s.status)
                    && matches!(
                        s.status,
                        SessionStatus::Waiting | SessionStatus::Finished | SessionStatus::Errored
                    )
                    && snap
                        .last_notified
                        .get(&s.id)
                        .is_none_or(|t| now.duration_since(*t) >= NOTIFY_DEBOUNCE)
                {
                    snap.last_notified.insert(s.id.clone(), now);
                    alerts.push(RemoteEvent::SessionAlert {
                        host_id: host_id.clone(),
                        session_name: s.name.clone(),
                        status: s.status,
                        summary: s.summary.clone(),
                    });
                }
            }
        }

        snap.prev_statuses.clear();
        for s in &remote_status.sessions {
            snap.prev_statuses.insert(s.id.clone(), s.status);
        }
        snap.conn_state = HostConnectionState::Connected;
        snap.error = None;
        snap.home_dir = remote_status.home_dir;
        snap.tools = remote_status.tools;
        snap.default_tool = remote_status.default_tool;
        snap.groups = remote_status.groups;
        snap.sessions = remote_status.sessions;
        snap.seen_initial_status = true;
    }

    for alert in alerts {
        let _ = events_tx.send(alert);
    }
    let _ = events_tx.send(RemoteEvent::StateChanged);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn classifies_ssh_auth_errors_and_builds_proxy_command() {
        assert!(classify_ssh_stderr_is_auth(
            "Permission denied (publickey,keyboard-interactive)."
        ));
        assert!(classify_ssh_stderr_is_auth("Host key verification failed."));
        assert!(!classify_ssh_stderr_is_auth(
            "ssh: connect to host box port 22: Connection timed out"
        ));

        let cfg = HostConfig {
            name: "linux".into(),
            ssh: "ubuntu@linux".into(),
            auto_connect: true,
            remote_bin: Some("~/.local/bin/velterm".into()),
            color: None,
            ssh_args: Vec::new(),
        };
        let cmd = remote_proxy_shell_command(&cfg);
        assert!(cmd.contains("$HOME/.local/bin"));
        assert!(cmd.contains("exec \"$HOME\"/'.local/bin/velterm' proxy"));
    }

    #[test]
    fn control_socket_path_stays_compact_for_macos_sun_path_limit() {
        let p = control_socket_path("very-long-production-gpu-cluster-hostname-01");
        assert!(
            p.to_string_lossy().len() < 80,
            "path too long: {}",
            p.display()
        );
    }
}
