//! Ultra-lightweight CLI controller & MCP stdio server (`velterm`) for `veltermd`.
//!
//! Speaks JSON-lines directly over `$XDG_RUNTIME_DIR/velterm.sock` with zero
//! Vulkan, Wayland, or Tokio dependencies.

mod mcp;

use velterm_core::model::{
    DaemonStatus, ExternalSession, ImportSessionItem, Session, SessionStatus,
    compare_sessions_by_recency, expand_path, format_age, is_local_host, normalize_host_id,
    now_secs, short_id_prefix, shorten_home, sibling_binary,
};
use velterm_core::protocol::{
    BoundedLine, IPC_MAX_LINE_BYTES, PTY_FRAME_DATA, PTY_FRAME_ERROR, PTY_FRAME_EXITED, Request,
    Response, drain_pty_frames, encode_pty_frame, encode_pty_resize, read_bounded_line,
    socket_path,
};
use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand, ValueEnum};
use std::fs::OpenOptions;
use std::io::{self, BufReader, Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Command as Process, ExitCode, Stdio};
use std::sync::RwLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const NOT_RUNNING: u8 = 3;
const WAIT_TIMEOUT_EXIT: u8 = 124;
const STARTUP_WAIT: Duration = Duration::from_secs(5);
const IO_TIMEOUT: Duration = Duration::from_secs(30);

static SOCKET_OVERRIDE: RwLock<Option<PathBuf>> = RwLock::new(None);

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum CompletionShell {
    Bash,
    Zsh,
    Fish,
}

#[derive(Debug, Parser)]
#[command(
    name = "velterm",
    version,
    about = "Control veltermd, manage AI agent sessions, or run as an MCP stdio server.",
    long_about = "Minimalist, fast CLI controller for veltermd.\n\n\
        Run with no command to open the Vulkan window; every command steers the \
        running veltermd instance, starting it in the background if need be."
)]
struct Cli {
    #[command(subcommand)]
    command: Option<Command>,

    /// Print the daemon's answers as raw JSON lines.
    #[arg(long, global = true)]
    json: bool,

    /// Minimal scripting output (print IDs only for spawn/ls/group/import).
    #[arg(short = 'q', long, global = true)]
    quiet: bool,

    /// Override the veltermd Unix socket path (takes precedence over $VELTERM_SOCKET).
    #[arg(long, global = true, value_name = "PATH")]
    socket: Option<PathBuf>,

    /// Target a specific host alias (e.g. `local` or a configured SSH host).
    #[arg(long, global = true, value_name = "HOST")]
    host: Option<String>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Open or focus the velterm Vulkan window (optionally focusing a session).
    Show { session: Option<String> },
    /// Close the Vulkan window while keeping veltermd and all live PTY sessions alive.
    Hide,
    /// Shut down veltermd and close any open window.
    Quit,
    /// Show daemon status and session counts.
    Status,
    /// Stream live daemon status events until interrupted.
    Watch,
    /// List sessions (sorted by recency by default).
    #[command(alias = "sessions")]
    Ls {
        #[arg(short = 'a', long)]
        archived: bool,
        /// Filter sessions to a project group ID, group name, or `root` for ungrouped.
        #[arg(short = 'g', long)]
        group: Option<String>,
        /// Preserve manual/insertion order instead of sorting by recency.
        #[arg(long)]
        manual: bool,
    },
    /// Spawn a new agent or shell session.
    Spawn {
        /// Prompt text to start the agent with.
        #[arg(short, long)]
        prompt: Option<String>,
        /// Name of a saved prompt from ~/.config/velterm/config.toml.
        #[arg(long)]
        saved: Option<String>,
        /// Spawn into an isolated git worktree (<repo>-worktrees/<name>, branch ag/<name>).
        #[arg(short = 'w', long)]
        worktree: bool,
        /// Agent CLI tool (claude, agy, opencode, codex, gemini, grok, shell).
        #[arg(short, long)]
        tool: Option<String>,
        /// Session display name.
        #[arg(short, long)]
        name: Option<String>,
        /// Working directory (defaults to group dir or current dir).
        #[arg(short, long)]
        dir: Option<String>,
        /// Project group ID or name.
        #[arg(short, long)]
        group: Option<String>,
    },
    /// Send a prompt into a running session (pass `--stdin` or `-` to read from stdin).
    Send {
        session: String,
        /// Read prompt text from stdin (supports multiline prompts and leading hyphens).
        #[arg(long)]
        stdin: bool,
        #[arg(required_unless_present = "stdin")]
        message: Vec<String>,
    },
    /// Send named keys (e.g. C-c, Enter, Up) into a session's PTY.
    Keys {
        session: String,
        #[arg(required = true)]
        keys: Vec<String>,
    },
    /// Capture recent pane output from a session.
    Read {
        session: String,
        #[arg(short = 'n', long, default_value_t = 120)]
        lines: usize,
        #[arg(long)]
        ansi: bool,
    },
    /// Wait until a session reaches a resting state (or specified states).
    Wait {
        session: String,
        /// Target states (comma-separated or repeated: finished, waiting, idle, errored, dead).
        #[arg(short, long, value_delimiter = ',')]
        until: Vec<String>,
        #[arg(
            short,
            long,
            default_value_t = 60,
            value_parser = clap::value_parser!(u64).range(1..=300)
        )]
        timeout: u64,
    },
    /// Inspect uncommitted git diff for a session's working directory.
    Diff { session: String },
    /// List images a session referenced (cached by veltermd), newest first.
    Media { session: String },
    /// Archive or unarchive a session.
    Archive {
        session: String,
        /// Restore an archived session back into the active rail.
        #[arg(long)]
        unarchive: bool,
    },
    /// Kill a session's PTY process (metadata preserved for revive).
    Kill { session: String },
    /// Revive a dead session onto its conversation.
    Revive { session: String },
    /// Restart a session on a fresh conversation.
    Restart { session: String },
    /// Rename a session (defaults to $VELTERM_SESSION_ID if only NEW_NAME is given, or use `--ai`).
    Rename {
        #[arg(value_name = "SESSION_OR_NAME")]
        first: Option<String>,
        #[arg(value_name = "NEW_NAME")]
        second: Option<String>,
        /// Generate a concise title via a token-efficient throwaway AI CLI call.
        #[arg(long)]
        ai: bool,
        /// With `--ai`, rename all active sessions in a single batch.
        #[arg(long)]
        all: bool,
        /// With `--ai`, only rename sessions that still have an auto-generated default name.
        #[arg(long)]
        default_only: bool,
        /// With `--ai`, regenerate even if the session digest has not changed.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Generate short human titles for one or more sessions via a token-efficient throwaway AI call.
    #[command(name = "ai-rename")]
    AiRename {
        /// Session IDs or names to rename (omit to rename all active sessions on the target host).
        sessions: Vec<String>,
        /// Only rename sessions that still have an auto-generated default name.
        #[arg(long)]
        default_only: bool,
        /// Regenerate even if the session digest has not changed.
        #[arg(short = 'f', long)]
        force: bool,
    },
    /// Move a session into another group (`root` or empty string = ungrouped root).
    Move { session: String, group: String },
    /// Permanently delete a session.
    Rm { session: String },
    /// Attach directly to a session's PTY in the current terminal (Ctrl+] to detach).
    Attach { session: String },
    /// Manage project groups.
    Group {
        #[command(subcommand)]
        action: GroupAction,
    },
    /// Discover or import recent Claude Code (`claude`) and Antigravity (`agy`) sessions.
    Import {
        /// Filter to a specific tool (`claude` or `agy`).
        #[arg(short, long)]
        tool: Option<String>,
        /// Maximum number of recent sessions to list or import.
        #[arg(short = 'n', long, default_value_t = 15)]
        limit: usize,
        /// List discoverable sessions without importing them.
        #[arg(long)]
        list: bool,
        /// Import only specific external session IDs (exact or prefix match, repeatable).
        #[arg(long = "id")]
        ids: Vec<String>,
        /// Target project group ID or name (defaults to matching group by directory).
        #[arg(short, long)]
        group: Option<String>,
        /// Immediately launch/resume imported sessions instead of importing dormant (0 RAM).
        #[arg(long)]
        launch: bool,
    },
    /// Pair with another Node or iPhone Client via one-step SPAKE2 + QR bootstrap.
    Pair {
        /// Pairing code from another Node (omit to generate a new code & QR).
        code: Option<String>,
        /// Override Relay URL (`wss://peer.example.com`).
        #[arg(long)]
        relay: Option<String>,
        /// Override Relay admission token (never the Cluster Key).
        #[arg(long)]
        relay_token: Option<String>,
        /// Suppress terminal QR code output when generating an invite.
        #[arg(long)]
        no_qr: bool,
    },
    /// Manage federated mesh Peers and Clients (`peers.toml`).
    #[command(visible_alias = "host")]
    Peer {
        #[command(subcommand)]
        action: PeerAction,
    },
    /// Manage Cluster-level secrets.
    Cluster {
        #[command(subcommand)]
        action: ClusterAction,
    },
    /// Print shell completion script for bash, zsh, or fish.
    Completions { shell: CompletionShell },
    /// Run the Model Context Protocol (MCP) JSON-RPC server over stdio.
    Mcp,
}

#[derive(Debug, Subcommand)]
enum PeerAction {
    /// List live federated Nodes & session counts.
    Ls,
    /// Show Node identity, Relay config, trusted Peers/Clients, and pending approvals.
    Status,
    /// Approve an in-cluster Node from the passive pending queue into `peers.toml`.
    Approve {
        target: String,
        #[arg(long, default_value = "peer")]
        role: String,
    },
    /// Manually pin a Peer or Client by `NodeId` and optional direct endpoints.
    Trust {
        name: String,
        node_id: String,
        #[arg(long, default_value = "peer")]
        role: String,
        #[arg(long = "endpoint")]
        endpoints: Vec<String>,
    },
    /// Immediately revoke trust for a Peer or Client and drop active streams.
    #[command(visible_alias = "rm")]
    Untrust { target: String },
    /// Reconnect to a trusted Peer.
    Connect { target: String },
    /// Disconnect from a trusted Peer (keeps it in `peers.toml`).
    Disconnect { target: String },
}

#[derive(Debug, Subcommand)]
enum ClusterAction {
    /// Rotate the client-side `cluster.key` (e.g., after a stolen device).
    RotateKey,
}

#[derive(Debug, Subcommand)]
enum GroupAction {
    Ls,
    Add {
        name: String,
        #[arg(short, long, default_value = "")]
        dir: String,
    },
    Rename { group: String, name: String },
    Rm { group: String },
}

pub fn effective_socket_path() -> PathBuf {
    if let Ok(guard) = SOCKET_OVERRIDE.read()
        && let Some(p) = guard.as_ref()
    {
        return p.clone();
    }
    socket_path()
}

pub fn resolve_dir(raw: &str) -> String {
    let p = expand_path(raw);
    let abs = if p.is_absolute() {
        p
    } else {
        std::env::current_dir()
            .unwrap_or_else(|_| PathBuf::from("/"))
            .join(p)
    };
    std::fs::canonicalize(&abs)
        .unwrap_or(abs)
        .to_string_lossy()
        .into_owned()
}

fn normalize_group_target(group: &str) -> String {
    if group.trim().eq_ignore_ascii_case("root") {
        String::new()
    } else {
        group.trim().to_owned()
    }
}

fn filter_sessions<'a>(
    st: &'a DaemonStatus,
    show_archived: bool,
    group_filter: Option<&str>,
    host_filter: Option<&str>,
) -> Vec<&'a Session> {
    let norm_host = host_filter
        .filter(|h| !h.trim().is_empty())
        .map(normalize_host_id);
    let resolved_gids: Option<Vec<String>> = group_filter.map(|g| {
        let trimmed = g.trim();
        if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("root") {
            vec![String::new()]
        } else {
            let mut ids: Vec<String> = st
                .groups
                .iter()
                .filter(|gr| {
                    norm_host
                        .as_deref()
                        .is_none_or(|h| gr.effective_host().eq_ignore_ascii_case(h))
                })
                .filter(|gr| gr.id == trimmed || gr.name.eq_ignore_ascii_case(trimmed))
                .map(|gr| gr.id.clone())
                .collect();
            if ids.is_empty() {
                ids.push(trimmed.to_owned());
            }
            ids
        }
    });
    st.sessions
        .iter()
        .filter(|s| show_archived || !s.archived)
        .filter(|s| {
            norm_host
                .as_deref()
                .is_none_or(|h| s.effective_host().eq_ignore_ascii_case(h))
        })
        .filter(|s| {
            resolved_gids
                .as_deref()
                .is_none_or(|gids| gids.contains(&s.group_id))
        })
        .collect()
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(e) => {
            eprintln!("velterm: {e:#}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    if let Ok(mut guard) = SOCKET_OVERRIDE.write() {
        *guard = cli.socket.clone();
    }

    let json_mode = cli.json;
    let quiet = cli.quiet;
    let host_opt = cli.host.filter(|h| !h.trim().is_empty());
    let cmd = cli.command.unwrap_or(Command::Show { session: None });

    match cmd {
        Command::Mcp => {
            mcp::run_mcp_stdio()?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Pair {
            code,
            relay,
            relay_token,
            no_qr,
        } => run_pair_cli(code, relay, relay_token, no_qr, json_mode, quiet),
        Command::Completions { shell } => {
            print!("{}", completion_script(shell));
            Ok(ExitCode::SUCCESS)
        }
        Command::Status | Command::Hide | Command::Quit => {
            let Some(mut conn) = connect_existing() else {
                if matches!(cmd, Command::Quit | Command::Hide) {
                    if json_mode {
                        println!("{{\"running\":false,\"ok\":true}}");
                    } else if !quiet {
                        println!("veltermd is not running");
                    }
                    return Ok(ExitCode::SUCCESS);
                }
                if json_mode {
                    println!("{{\"running\":false}}");
                } else if !quiet {
                    eprintln!("veltermd is not running");
                }
                return Ok(ExitCode::from(NOT_RUNNING));
            };
            let req = match cmd {
                Command::Status => Request::Status,
                Command::Hide => Request::Hide,
                Command::Quit => Request::Quit,
                _ => unreachable!(),
            };
            let resp = send_request(&mut conn, &req)?;
            print_response(&resp, json_mode, quiet);
            Ok(if matches!(resp, Response::Error { .. }) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        Command::Watch => {
            let mut conn = connect_or_spawn()?;
            let mut line = serde_json::to_vec(&Request::Watch)?;
            line.push(b'\n');
            conn.write_all(&line)?;
            let _ = conn.set_read_timeout(None);
            let mut reader = BufReader::new(conn);
            loop {
                match read_bounded_line(&mut reader, IPC_MAX_LINE_BYTES)? {
                    BoundedLine::Eof => {
                        eprintln!("velterm: daemon disconnected");
                        return Ok(ExitCode::FAILURE);
                    }
                    BoundedLine::TooLong => {
                        eprintln!(
                            "velterm: skipping oversized daemon event (> {IPC_MAX_LINE_BYTES} bytes)"
                        );
                        continue;
                    }
                    BoundedLine::Line(raw) => {
                        let trimmed = raw.trim();
                        if trimmed.is_empty() {
                            continue;
                        }
                        if json_mode {
                            println!("{trimmed}");
                        } else {
                            match serde_json::from_str::<Response>(trimmed) {
                                Ok(resp) => print_response(&resp, false, quiet),
                                Err(e) => {
                                    eprintln!("velterm: malformed daemon event: {e}");
                                }
                            }
                        }
                    }
                }
            }
        }
        Command::Attach { session } => {
            let mut conn = connect_or_spawn()?;
            let resp = send_request(&mut conn, &Request::Status)?;
            let Response::Status(st) = resp else {
                bail!("unexpected daemon response");
            };
            let s = st
                .resolve_session_target(host_opt.as_deref(), &session)
                .map_err(|e| anyhow::anyhow!("{e}"))?;
            if !s.status.is_alive() {
                bail!(
                    "session '{}' is dead — run `velterm revive {}` first",
                    s.name,
                    s.id
                );
            }
            let target_host = if s.is_local() {
                None
            } else {
                Some(s.effective_host().to_owned())
            };
            let sid = s.id.clone();
            drop(conn);
            attach_native_pty(target_host, &sid)?;
            Ok(ExitCode::SUCCESS)
        }
        Command::Ls {
            archived,
            group,
            manual,
        } => {
            let mut conn = connect_or_spawn()?;
            let resp = send_request(&mut conn, &Request::Status)?;
            if let Response::Status(st) = resp {
                let mut visible =
                    filter_sessions(&st, archived, group.as_deref(), host_opt.as_deref());
                if !manual {
                    visible.sort_by(|a, b| compare_sessions_by_recency(a, b));
                }
                if json_mode {
                    println!("{}", serde_json::to_string(&visible)?);
                } else if quiet {
                    for s in visible {
                        println!("{}", s.id);
                    }
                } else {
                    print_session_table(&st, &visible);
                }
                return Ok(ExitCode::SUCCESS);
            }
            print_response(&resp, json_mode, quiet);
            Ok(ExitCode::FAILURE)
        }
        Command::Peer {
            action: PeerAction::Ls,
        } => {
            let mut conn = connect_or_spawn()?;
            let resp = send_request(&mut conn, &Request::Status)?;
            if let Response::Status(st) = resp {
                if json_mode {
                    println!("{}", serde_json::to_string(&st.hosts)?);
                } else if quiet {
                    for h in &st.hosts {
                        println!("{}", h.id);
                    }
                } else if st.hosts.is_empty() {
                    println!("local (local)");
                } else {
                    for h in &st.hosts {
                        let count = st
                            .sessions
                            .iter()
                            .filter(|s| {
                                !s.archived && s.effective_host().eq_ignore_ascii_case(&h.id)
                            })
                            .count();
                        let target = if h.ssh.is_empty() { "-" } else { &h.ssh };
                        let err = h
                            .error
                            .as_deref()
                            .map(|e| format!("  [{e}]"))
                            .unwrap_or_default();
                        println!(
                            "{:<14} {:<12} {:>2} sessions  {}{}",
                            h.id,
                            h.state.short_label(),
                            count,
                            target,
                            err
                        );
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            print_response(&resp, json_mode, quiet);
            Ok(ExitCode::FAILURE)
        }
        Command::Group {
            action: GroupAction::Ls,
        } => {
            let mut conn = connect_or_spawn()?;
            let resp = send_request(&mut conn, &Request::Status)?;
            if let Response::Status(st) = resp {
                let norm_host = host_opt.as_deref().map(normalize_host_id);
                let groups: Vec<_> = st
                    .groups
                    .iter()
                    .filter(|g| {
                        norm_host
                            .as_deref()
                            .is_none_or(|h| g.effective_host().eq_ignore_ascii_case(h))
                    })
                    .collect();
                if json_mode {
                    println!("{}", serde_json::to_string(&groups)?);
                } else if quiet {
                    for g in &groups {
                        println!("{}", g.id);
                    }
                } else if groups.is_empty() {
                    println!("no groups");
                } else {
                    let multi = st.is_multi_host();
                    for g in &groups {
                        let count = st
                            .sessions
                            .iter()
                            .filter(|s| {
                                !s.archived
                                    && s.group_id == g.id
                                    && s.effective_host()
                                        .eq_ignore_ascii_case(g.effective_host())
                            })
                            .count();
                        let dir = if g.directory.is_empty() {
                            "-".to_owned()
                        } else {
                            st.shorten_path_for_host(g.effective_host(), &g.directory)
                        };
                        if multi {
                            println!(
                                "{:<10} {:<12} {:<18} {:>2} sessions   {}",
                                g.id,
                                g.effective_host(),
                                g.name,
                                count,
                                dir
                            );
                        } else {
                            println!(
                                "{:<10} {:<18} {:>2} sessions   {}",
                                g.id, g.name, count, dir
                            );
                        }
                    }
                }
                return Ok(ExitCode::SUCCESS);
            }
            print_response(&resp, json_mode, quiet);
            Ok(ExitCode::FAILURE)
        }
        Command::Import {
            tool,
            limit,
            list,
            ids,
            group,
            launch,
        } => {
            let mut conn = connect_or_spawn()?;
            let exclude_imported = !list && ids.is_empty();
            let fetch_limit = if ids.is_empty() {
                limit.clamp(1, 200)
            } else {
                200
            };
            let disc = send_request(
                &mut conn,
                &Request::DiscoverExternal {
                    host_id: host_opt.clone(),
                    tool,
                    limit: fetch_limit,
                    exclude_imported,
                },
            )?;
            let Response::ExternalSessions { host_id, sessions } = disc else {
                print_response(&disc, json_mode, quiet);
                return Ok(ExitCode::FAILURE);
            };
            if list {
                print_response(
                    &Response::ExternalSessions { host_id, sessions },
                    json_mode,
                    quiet,
                );
                return Ok(ExitCode::SUCCESS);
            }

            let selected: Vec<ImportSessionItem> = sessions
                .into_iter()
                .filter(|s| {
                    if !ids.is_empty() {
                        ids.iter().any(|want| {
                            s.external_id.eq_ignore_ascii_case(want)
                                || s.external_id.starts_with(want)
                        })
                    } else {
                        !s.already_imported
                    }
                })
                .take(limit.clamp(1, 200))
                .map(|s| ImportSessionItem {
                    tool: s.tool,
                    external_id: s.external_id,
                    name: s.title,
                    directory: s.directory,
                    updated_at: s.updated_at,
                })
                .collect();

            if selected.is_empty() {
                if json_mode {
                    println!("{{\"type\":\"imported\",\"sessions\":[],\"skipped\":0}}");
                } else if !quiet {
                    println!(
                        "nothing new to import (all matching recent sessions are already in velterm)"
                    );
                }
                return Ok(ExitCode::SUCCESS);
            }

            let resp = send_request(
                &mut conn,
                &Request::ImportSessions {
                    host_id: host_opt,
                    items: selected,
                    group_id: group,
                    launch,
                },
            )?;
            print_response(&resp, json_mode, quiet);
            Ok(if matches!(resp, Response::Error { .. }) {
                ExitCode::FAILURE
            } else {
                ExitCode::SUCCESS
            })
        }
        other => {
            let (req, custom_timeout) = build_rpc_request(other, host_opt)?;
            let mut conn = connect_or_spawn()?;
            if let Some(t) = custom_timeout {
                let _ = conn.set_read_timeout(Some(t));
            }
            let resp = send_request(&mut conn, &req)?;
            print_response(&resp, json_mode, quiet);
            Ok(match resp {
                Response::Error { .. } => ExitCode::FAILURE,
                Response::WaitResult {
                    timed_out: true, ..
                } => ExitCode::from(WAIT_TIMEOUT_EXIT),
                Response::Pane {
                    status: SessionStatus::Dead,
                    content,
                    ..
                } if content.trim().is_empty() => ExitCode::FAILURE,
                _ => ExitCode::SUCCESS,
            })
        }
    }
}

fn read_prompt_from_stdin() -> Result<String> {
    let mut buf = String::new();
    io::stdin()
        .take((IPC_MAX_LINE_BYTES / 2) as u64)
        .read_to_string(&mut buf)
        .context("failed to read prompt from stdin")?;
    let trimmed = buf.trim_end_matches(['\r', '\n']);
    if trimmed.is_empty() {
        bail!("stdin prompt is empty");
    }
    Ok(trimmed.to_owned())
}

fn build_rpc_request(
    cmd: Command,
    host_id: Option<String>,
) -> Result<(Request, Option<Duration>)> {
    let is_remote = host_id.as_deref().is_some_and(|h| !is_local_host(h));
    Ok(match cmd {
        Command::Show { session } => (
            Request::Show {
                host_id,
                session_id: session,
            },
            None,
        ),
        Command::Spawn {
            prompt,
            saved,
            worktree,
            tool,
            name,
            dir,
            group,
        } => {
            let resolved_dir = if is_remote {
                dir
            } else {
                dir.map(|d| resolve_dir(&d)).or_else(|| {
                    if group.is_none() {
                        std::env::current_dir()
                            .ok()
                            .map(|p| p.to_string_lossy().into_owned())
                    } else {
                        None
                    }
                })
            };
            (
                Request::CreateSession {
                    host_id,
                    name,
                    tool,
                    directory: resolved_dir,
                    group_id: group,
                    prompt,
                    saved_prompt: saved,
                    worktree,
                },
                None,
            )
        }
        Command::Send {
            session,
            stdin,
            message,
        } => {
            let prompt = if stdin || (message.len() == 1 && message[0] == "-") {
                read_prompt_from_stdin()?
            } else {
                message.join(" ")
            };
            (
                Request::SendPrompt {
                    host_id,
                    session_id: session,
                    prompt,
                },
                None,
            )
        }
        Command::Keys { session, keys } => (
            Request::SendKeys {
                host_id,
                session_id: session,
                keys,
            },
            None,
        ),
        Command::Read {
            session,
            lines,
            ansi,
        } => (
            Request::ReadPane {
                host_id,
                session_id: session,
                lines,
                ansi,
            },
            None,
        ),
        Command::Wait {
            session,
            until,
            timeout,
        } => {
            let mut states = Vec::with_capacity(until.len());
            for raw in &until {
                let Some(st) = SessionStatus::from_name(raw) else {
                    bail!(
                        "unknown status {raw:?} (expected: starting, working, waiting, finished, errored, idle, dead)"
                    );
                };
                states.push(st);
            }
            (
                Request::WaitSession {
                    host_id,
                    session_id: session,
                    until: states,
                    timeout_secs: timeout,
                },
                Some(Duration::from_secs(timeout + 10)),
            )
        }
        Command::Diff { session } => (
            Request::GetDiff {
                host_id,
                session_id: session,
            },
            None,
        ),
        Command::Media { session } => (
            Request::ListMedia {
                host_id,
                session_id: session,
            },
            None,
        ),
        Command::Archive { session, unarchive } => (
            Request::ArchiveSession {
                host_id,
                session_id: session,
                archived: !unarchive,
            },
            None,
        ),
        Command::Kill { session } => (
            Request::KillSession {
                host_id,
                session_id: session,
            },
            None,
        ),
        Command::Revive { session } => (
            Request::ReviveSession {
                host_id,
                session_id: session,
            },
            None,
        ),
        Command::Restart { session } => (
            Request::RestartSession {
                host_id,
                session_id: session,
            },
            None,
        ),
        Command::Rename {
            first,
            second,
            ai,
            all,
            default_only,
            force,
        } => {
            if ai || all || default_only {
                let session_ids = if all || (default_only && first.is_none()) {
                    Vec::new()
                } else if let Some(target) = first {
                    let mut ids = vec![target];
                    if let Some(extra) = second {
                        ids.push(extra);
                    }
                    ids
                } else if let Ok(sid) = std::env::var("VELTERM_SESSION_ID")
                    && !sid.trim().is_empty()
                {
                    vec![sid]
                } else {
                    Vec::new()
                };
                let effective_force = force || (!all && !default_only && !session_ids.is_empty());
                (
                    Request::AiRenameSessions {
                        host_id,
                        session_ids,
                        only_default_names: default_only,
                        force: effective_force,
                    },
                    Some(Duration::from_secs(90)),
                )
            } else {
                let Some(first) = first else {
                    bail!("usage: velterm rename <SESSION> <NEW_NAME> (or `velterm rename --ai`)");
                };
                match second {
                    Some(new_name) => (
                        Request::RenameSession {
                            host_id,
                            session_id: first,
                            name: new_name,
                        },
                        None,
                    ),
                    None => {
                        let sid = std::env::var("VELTERM_SESSION_ID")
                            .ok()
                            .filter(|s| !s.trim().is_empty())
                            .context("provide <SESSION_OR_NAME> <NEW_NAME> or run inside a velterm session")?;
                        (
                            Request::RenameSession {
                                host_id,
                                session_id: sid,
                                name: first,
                            },
                            None,
                        )
                    }
                }
            }
        }
        Command::AiRename {
            sessions,
            default_only,
            force,
        } => {
            let effective_force = force || (!default_only && !sessions.is_empty());
            (
                Request::AiRenameSessions {
                    host_id,
                    session_ids: sessions,
                    only_default_names: default_only,
                    force: effective_force,
                },
                Some(Duration::from_secs(90)),
            )
        }
        Command::Move { session, group } => (
            Request::MoveSession {
                host_id,
                session_id: session,
                group_id: normalize_group_target(&group),
            },
            None,
        ),
        Command::Rm { session } => (
            Request::DeleteSession {
                host_id,
                session_id: session,
            },
            None,
        ),
        Command::Group { action } => match action {
            GroupAction::Add { name, dir } => (
                Request::CreateGroup {
                    host_id,
                    name,
                    directory: if dir.trim().is_empty() {
                        String::new()
                    } else if is_remote {
                        dir
                    } else {
                        resolve_dir(&dir)
                    },
                },
                None,
            ),
            GroupAction::Rename { group, name } => (
                Request::RenameGroup {
                    host_id,
                    group_id: group,
                    name,
                },
                None,
            ),
            GroupAction::Rm { group } => (
                Request::DeleteGroup {
                    host_id,
                    group_id: group,
                },
                None,
            ),
            GroupAction::Ls => bail!("internal error: group ls handled separately"),
        },
        Command::Peer { action } => match action {
            PeerAction::Status => (Request::MeshStatus, None),
            PeerAction::Approve { target, role } => (
                Request::PeerApprove {
                    target,
                    role: role.parse().map_err(|e: String| anyhow::anyhow!("{e}"))?,
                },
                None,
            ),
            PeerAction::Trust {
                name,
                node_id,
                role,
                endpoints,
            } => (
                Request::PeerTrust {
                    name,
                    node_id: node_id.parse().map_err(|e: String| anyhow::anyhow!("{e}"))?,
                    role: role.parse().map_err(|e: String| anyhow::anyhow!("{e}"))?,
                    endpoints,
                },
                None,
            ),
            PeerAction::Untrust { target } => (Request::PeerUntrust { target }, None),
            PeerAction::Connect { target } => (Request::PeerConnect { target }, None),
            PeerAction::Disconnect { target } => (Request::PeerDisconnect { target }, None),
            PeerAction::Ls => bail!("internal error: peer ls handled separately"),
        },
        Command::Cluster {
            action: ClusterAction::RotateKey,
        } => (Request::ClusterRotateKey, None),
        _ => bail!("internal error: command handled separately"),
    })
}

pub fn connect_existing() -> Option<UnixStream> {
    let stream = UnixStream::connect(effective_socket_path()).ok()?;
    let _ = stream.set_read_timeout(Some(IO_TIMEOUT));
    let _ = stream.set_write_timeout(Some(IO_TIMEOUT));
    Some(stream)
}

fn read_startup_stderr(path: &Option<PathBuf>) -> String {
    let Some(p) = path else {
        return String::new();
    };
    let Ok(f) = std::fs::File::open(p) else {
        return String::new();
    };
    let mut buf = Vec::new();
    let _ = f.take(4096).read_to_end(&mut buf);
    String::from_utf8_lossy(&buf).trim().to_owned()
}

pub fn connect_or_spawn() -> Result<UnixStream> {
    if let Some(s) = connect_existing() {
        return Ok(s);
    }
    let sock_path = effective_socket_path();
    let daemon_bin = sibling_binary("veltermd");
    let mut cmd = Process::new(&daemon_bin);
    cmd.stdin(Stdio::null()).stdout(Stdio::null());

    if let Ok(guard) = SOCKET_OVERRIDE.read()
        && let Some(override_sock) = guard.as_ref()
    {
        cmd.env("VELTERM_SOCKET", override_sock);
    }

    let stderr_log = sock_path.with_extension("stderr.log");
    let log_path = match OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .open(&stderr_log)
    {
        Ok(file) => {
            cmd.stderr(Stdio::from(file));
            Some(stderr_log)
        }
        Err(_) => {
            cmd.stderr(Stdio::null());
            None
        }
    };

    unsafe {
        cmd.pre_exec(|| {
            libc::setsid();
            Ok(())
        });
    }
    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to spawn {}", daemon_bin.display()))?;

    let deadline = Instant::now() + STARTUP_WAIT;
    while Instant::now() < deadline {
        if let Some(s) = connect_existing() {
            return Ok(s);
        }
        if let Ok(Some(status)) = child.try_wait() {
            // Check one last time in case another daemon won the flock race.
            if let Some(s) = connect_existing() {
                return Ok(s);
            }
            let diag = read_startup_stderr(&log_path);
            if diag.is_empty() {
                bail!("veltermd exited early with {status}");
            } else {
                bail!("veltermd exited early with {status}:\n{diag}");
            }
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let diag = read_startup_stderr(&log_path);
    if diag.is_empty() {
        bail!("timed out waiting for veltermd to start")
    } else {
        bail!("timed out waiting for veltermd to start:\n{diag}")
    }
}

pub fn send_request(stream: &mut UnixStream, req: &Request) -> Result<Response> {
    let mut line = serde_json::to_vec(req)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.flush()?;

    let mut reader = BufReader::new(stream);
    match read_bounded_line(&mut reader, IPC_MAX_LINE_BYTES)? {
        BoundedLine::Eof => bail!("veltermd closed connection without replying"),
        BoundedLine::TooLong => {
            bail!("daemon response exceeded maximum line size ({IPC_MAX_LINE_BYTES} bytes)")
        }
        BoundedLine::Line(reply) => {
            serde_json::from_str(&reply).context("invalid JSON reply from veltermd")
        }
    }
}

fn print_external_sessions(sessions: &[ExternalSession], quiet: bool) {
    if quiet {
        for s in sessions {
            println!("{}", s.external_id);
        }
        return;
    }
    if sessions.is_empty() {
        println!("no recent claude or agy sessions found");
        return;
    }
    let now = now_secs();
    for s in sessions {
        let mark = if s.already_imported { "✓" } else { " " };
        let short_id = short_id_prefix(&s.external_id);
        println!(
            "{mark} {:<6} {:>4}  {short_id}  {:<26}  {}",
            s.tool,
            format_age(s.updated_at, now),
            shorten_home(&s.directory),
            s.title
        );
    }
}

fn print_session_table(st: &DaemonStatus, visible: &[&Session]) {
    let now = now_secs();
    if visible.is_empty() {
        println!("no sessions (use `velterm spawn` or press `n` in veltermui)");
        return;
    }
    let multi = st.is_multi_host();
    for s in visible {
        let group_name = st
            .groups
            .iter()
            .find(|g| {
                g.id == s.group_id
                    && g.effective_host()
                        .eq_ignore_ascii_case(s.effective_host())
            })
            .map(|g| g.name.as_str())
            .unwrap_or("-");
        let dir = st.shorten_path_for_host(s.effective_host(), &s.directory);
        if multi {
            println!(
                "{} {:<4}  {:<12} {:<10} {:<18} {:<9} {:<12} {:>4}  {}",
                s.status.glyph(),
                s.status.short_label(),
                s.effective_host(),
                s.id,
                s.name,
                s.tool,
                group_name,
                format_age(s.updated_at, now),
                dir,
            );
        } else {
            println!(
                "{} {:<4}  {:<10} {:<18} {:<9} {:<12} {:>4}  {}",
                s.status.glyph(),
                s.status.short_label(),
                s.id,
                s.name,
                s.tool,
                group_name,
                format_age(s.updated_at, now),
                dir,
            );
        }
    }
}

fn print_response(resp: &Response, as_json: bool, quiet: bool) {
    if as_json {
        if let Ok(s) = serde_json::to_string(resp) {
            println!("{s}");
        }
        return;
    }
    match resp {
        Response::Ok { message } => {
            if !quiet {
                println!("{message}");
            }
        }
        Response::Error { message } => eprintln!("error: {message}"),
        Response::Status(st) => {
            let c = st.counts();
            if quiet {
                println!("{}", c.total);
                return;
            }
            println!(
                "window:   {}",
                if st.window_open { "open" } else { "closed" }
            );
            println!("pty:      native (in-daemon)");
            println!("default:  {}", st.default_tool);
            println!(
                "sessions: {} total ({} working · {} waiting · {} done · {} err · {} idle · {} dead)",
                c.total, c.working, c.waiting, c.finished, c.errored, c.idle, c.dead
            );
            println!("groups:   {}", st.groups.len());
            if st.is_multi_host() {
                let host_list: Vec<String> = st
                    .hosts
                    .iter()
                    .map(|h| format!("{}({})", h.id, h.state.as_str()))
                    .collect();
                println!("hosts:    {}", host_list.join(", "));
            }
        }
        Response::Session(s) => {
            if quiet {
                println!("{}", s.id);
            } else {
                println!(
                    "{} [{}] {} ({}) in {}",
                    s.status.glyph(),
                    s.id,
                    s.name,
                    s.tool,
                    shorten_home(&s.directory)
                );
            }
        }
        Response::Group(g) => {
            if quiet {
                println!("{}", g.id);
            } else {
                println!(
                    "[{}] {} ({})",
                    g.id,
                    g.name,
                    if g.directory.is_empty() {
                        "-"
                    } else {
                        &g.directory
                    }
                );
            }
        }
        Response::Pane {
            session_id,
            status,
            content,
            ..
        } => {
            if !content.is_empty() {
                print!("{content}");
                if !content.ends_with('\n') {
                    println!();
                }
            }
            if *status == SessionStatus::Dead && !quiet {
                eprintln!(
                    "velterm: session '{session_id}' is dead (revive with `velterm revive {session_id}`)"
                );
            }
        }
        Response::WaitResult {
            session_id,
            status,
            timed_out,
            summary,
            ..
        } => {
            if quiet {
                println!("{}", status.as_str());
                return;
            }
            println!(
                "{} [{}] {}{}",
                status.glyph(),
                session_id,
                status.as_str(),
                if *timed_out { " (timed out)" } else { "" }
            );
            if !summary.is_empty() {
                println!("  {summary}");
            }
        }
        Response::FocusSession { session_id, .. } => {
            if quiet {
                println!("{session_id}");
            } else {
                println!("[focus] {session_id}");
            }
        }
        Response::Diff(d) => {
            if quiet {
                for f in &d.files {
                    println!("{}", f.path);
                }
                return;
            }
            println!(
                "repo: {} ({}){}",
                shorten_home(&d.repo_root),
                d.branch,
                if d.truncated { " [truncated]" } else { "" }
            );
            if d.files.is_empty() {
                println!("  (clean working tree)");
            } else {
                for f in &d.files {
                    println!(
                        "  {:<4} +{:<4} -{:<4} {}",
                        f.status, f.additions, f.deletions, f.path
                    );
                }
                if d.truncated {
                    println!("  ... diff output truncated by daemon size limit");
                }
            }
        }
        Response::ExternalSessions { sessions, .. } => {
            print_external_sessions(sessions, quiet);
        }
        Response::Imported {
            sessions, skipped, ..
        } => {
            if quiet {
                for s in sessions {
                    println!("{}", s.id);
                }
                return;
            }
            println!(
                "imported {} session(s){}",
                sessions.len(),
                if *skipped > 0 {
                    format!(" ({skipped} skipped)")
                } else {
                    String::new()
                }
            );
            for s in sessions {
                println!(
                    "  {} [{}] {} ({}) in {}",
                    s.status.glyph(),
                    s.id,
                    s.name,
                    s.tool,
                    shorten_home(&s.directory)
                );
            }
        }
        Response::DirCompletions { entries, .. } => {
            for e in entries {
                println!("{e}");
            }
        }
        Response::Media { items, .. } => {
            if quiet {
                for m in items {
                    println!("{}", m.id);
                }
                return;
            }
            if items.is_empty() {
                println!("(no media)");
            }
            let now = now_secs();
            for m in items {
                let origin = match (m.path.is_empty(), m.tool.as_deref()) {
                    (false, _) => shorten_home(&m.path),
                    (true, Some(tool)) => format!("<{tool} result>"),
                    (true, None) => "<inline image>".to_owned(),
                };
                println!(
                    "#{:<4} {} {:>5}x{:<5} {:>9}  {:<10} {}  {}",
                    m.seq,
                    &m.id[..m.id.len().min(12)],
                    m.width,
                    m.height,
                    m.bytes,
                    m.mime.trim_start_matches("image/"),
                    format_age(m.first_seen, now),
                    origin
                );
            }
        }
        Response::MediaData { id, bytes, .. } => {
            println!("{id}: {bytes} bytes");
        }
        Response::MeshStatus {
            node_id,
            name,
            listen_addr,
            relay_url,
            cluster_room_id,
            peers,
            pending,
        } => {
            if quiet {
                println!("{node_id}");
                return;
            }
            println!("node:     {name} ({})", node_id.short());
            println!("node_id:  {node_id}");
            println!(
                "listen:   {}",
                listen_addr
                    .as_deref()
                    .unwrap_or("disabled ([mesh] enabled = false)")
            );
            println!("relay:    {}", relay_url.as_deref().unwrap_or("none"));
            println!(
                "cluster:  room {}...",
                &cluster_room_id[..cluster_room_id.len().min(16)]
            );
            if peers.is_empty() {
                println!("peers:    (none — run `velterm pair` to pair a machine or iPhone)");
            } else {
                println!("peers ({}):", peers.len());
                for p in peers {
                    let eps = if p.endpoints.is_empty() {
                        "relay/auto".to_owned()
                    } else {
                        p.endpoints.join(", ")
                    };
                    println!(
                        "  {:<14} {:<6}  {}  [{}]",
                        p.name,
                        p.role.as_str(),
                        p.node_id.short(),
                        eps
                    );
                }
            }
            if !pending.is_empty() {
                println!("pending approvals ({}):", pending.len());
                for p in pending {
                    println!(
                        "  {:<14} {}  SAS {}  -> `velterm peer approve {}`",
                        p.name,
                        p.node_id.short(),
                        p.sas,
                        p.name
                    );
                }
            }
        }
        Response::PairInvite {
            code,
            qr_uri,
            node_id,
            relay_url,
        } => {
            if quiet {
                println!("{code}");
                return;
            }
            println!("Pairing code: {code}");
            println!("Node ID:      {}", node_id.short());
            if let Some(url) = relay_url {
                println!("Relay:        {url}");
            }
            println!("QR URI:       {qr_uri}");
        }
        Response::PeerPaired { peer, sas } => {
            if quiet {
                println!("{}", peer.node_id);
                return;
            }
            println!(
                "Paired {} ({}, role={}) — SAS {} (pinned in peers.toml)",
                peer.name,
                peer.node_id.short(),
                peer.role.as_str(),
                sas
            );
        }
        Response::AiRenamed {
            renamed,
            skipped,
            tool_used,
            ..
        } => {
            if quiet {
                for r in renamed {
                    println!("{}\t{}", r.session_id, r.new_name);
                }
                return;
            }
            if renamed.is_empty() {
                println!("no sessions renamed ({skipped} skipped)");
                return;
            }
            let via = if tool_used.is_empty() {
                String::new()
            } else {
                format!(" via {tool_used}")
            };
            let skip_str = if *skipped > 0 {
                format!(" ({skipped} skipped)")
            } else {
                String::new()
            };
            println!("renamed {} session(s){via}{skip_str}:", renamed.len());
            for r in renamed {
                println!("  [{}] {} -> {}", r.session_id, r.old_name, r.new_name);
            }
        }
        Response::MediaInline {
            id,
            mime,
            data_base64,
            ..
        } => {
            println!("{id} ({mime}, {} base64 chars)", data_base64.len());
        }
        Response::MuxReply { response, .. } => {
            print_response(response, as_json, quiet);
        }
    }
}

fn render_qr_terminal(data: &str) -> Option<String> {
    let code = qrcode::QrCode::new(data.as_bytes()).ok()?;
    Some(
        code.render::<qrcode::render::unicode::Dense1x2>()
            .quiet_zone(true)
            .build(),
    )
}

fn run_pair_cli(
    code_opt: Option<String>,
    relay: Option<String>,
    relay_token: Option<String>,
    no_qr: bool,
    json_mode: bool,
    quiet: bool,
) -> Result<ExitCode> {
    let mut conn = connect_or_spawn()?;
    let _ = conn.set_read_timeout(Some(Duration::from_secs(310)));

    let (code, initiator) = match code_opt {
        Some(c) => (c, false),
        None => {
            let invite = send_request(&mut conn, &Request::PeerPairPrepare)?;
            match invite {
                Response::PairInvite {
                    code,
                    qr_uri,
                    node_id,
                    relay_url,
                } => {
                    if !json_mode && !quiet {
                        println!("Node:         {}", node_id.short());
                        println!("Pairing code: {code}");
                        if let Some(ref url) = relay_url {
                            println!("On the other machine run:");
                            println!("  velterm pair {code} --relay {url}");
                        } else {
                            println!("On the other machine run:");
                            println!("  velterm pair {code} --relay <wss://your-relay>");
                        }
                        if !no_qr
                            && let Some(qr) = render_qr_terminal(&qr_uri)
                        {
                            println!("\n{qr}");
                        }
                        println!("Waiting for peer to join (expires in 5m)...");
                    }
                    (code, true)
                }
                other => {
                    print_response(&other, json_mode, quiet);
                    return Ok(ExitCode::FAILURE);
                }
            }
        }
    };

    let resp = send_request(
        &mut conn,
        &Request::PeerPairComplete {
            code,
            relay_url: relay,
            relay_token,
            initiator,
        },
    )?;
    let ok = !matches!(resp, Response::Error { .. });
    print_response(&resp, json_mode, quiet);
    Ok(if ok { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

fn completion_script(shell: CompletionShell) -> &'static str {
    match shell {
        CompletionShell::Bash => r#"_velterm() {
    local cur prev cmd i
    COMPREPLY=()
    cur="${COMP_WORDS[COMP_CWORD]}"
    prev="${COMP_WORDS[COMP_CWORD-1]}"
    local cmds="show hide quit status watch ls spawn send keys read wait diff archive kill revive restart rename move rm attach group host import completions mcp"
    if [[ "${prev}" == "--socket" ]]; then
        COMPREPLY=( $(compgen -f -- "${cur}") )
        return 0
    fi
    cmd=""
    i=1
    while [[ ${i} -lt ${COMP_CWORD} ]]; do
        case "${COMP_WORDS[i]}" in
            --socket)
                ((i += 2))
                continue
                ;;
            --socket=*|--json|-q|--quiet|-*)
                ((i += 1))
                continue
                ;;
            *)
                cmd="${COMP_WORDS[i]}"
                break
                ;;
        esac
    done
    if [[ -z "${cmd}" ]]; then
        COMPREPLY=( $(compgen -W "${cmds} --json --quiet --socket --help --version" -- "${cur}") )
        return 0
    fi
    case "${cmd}" in
        group)
            COMPREPLY=( $(compgen -W "ls add rename rm" -- "${cur}") )
            ;;
        host)
            COMPREPLY=( $(compgen -W "ls add rm connect disconnect quit" -- "${cur}") )
            ;;
        completions)
            COMPREPLY=( $(compgen -W "bash zsh fish" -- "${cur}") )
            ;;
        spawn)
            if [[ "${prev}" == "-t" || "${prev}" == "--tool" ]]; then
                COMPREPLY=( $(compgen -W "claude agy opencode codex gemini grok shell" -- "${cur}") )
            else
                COMPREPLY=( $(compgen -W "--prompt --saved --worktree --tool --name --dir --group" -- "${cur}") )
            fi
            ;;
        ls)
            COMPREPLY=( $(compgen -W "--archived --group --json --quiet" -- "${cur}") )
            ;;
        send)
            COMPREPLY=( $(compgen -W "--stdin" -- "${cur}") )
            ;;
        archive)
            COMPREPLY=( $(compgen -W "--unarchive" -- "${cur}") )
            ;;
        wait)
            COMPREPLY=( $(compgen -W "--until --timeout" -- "${cur}") )
            ;;
        import)
            COMPREPLY=( $(compgen -W "--tool --limit --list --id --group --launch" -- "${cur}") )
            ;;
    esac
}
complete -F _velterm velterm
"#,
        CompletionShell::Zsh => r#"#compdef velterm

_velterm() {
    local -a commands
    commands=(
        'show:Open or focus the velterm Vulkan window'
        'hide:Close window while keeping veltermd alive'
        'quit:Shut down veltermd'
        'status:Show daemon status and session counts'
        'watch:Stream live daemon status events'
        'ls:List sessions'
        'spawn:Spawn a new agent or shell session'
        'send:Send a prompt into a running session'
        'keys:Send named keys into a session PTY'
        'read:Capture recent pane output'
        'wait:Wait until a session reaches target states'
        'diff:Inspect uncommitted git diff for a session'
        'archive:Archive or unarchive a session'
        'kill:Kill a session PTY process'
        'revive:Revive a dead session'
        'restart:Restart a session on a clean conversation'
        'rename:Rename a session'
        'move:Move a session into another group'
        'rm:Permanently delete a session'
        'attach:Attach directly to a session PTY'
        'group:Manage project groups'
        'host:Manage remote SSH hosts'
        'import:Discover or import external sessions'
        'completions:Generate shell completions'
        'mcp:Run MCP JSON-RPC server over stdio'
    )
    _arguments -C \
        '--json[Output raw JSON]' \
        '(-q --quiet)'{-q,--quiet}'[Minimal scripting output]' \
        '--socket[Override veltermd Unix socket path]:path:_files' \
        '1: :->cmd' \
        '*::arg:->args'

    case $state in
        cmd)
            _describe 'command' commands
            ;;
        args)
            case $words[1] in
                group)
                    _values 'group action' ls add rename rm
                    ;;
                completions)
                    _values 'shell' bash zsh fish
                    ;;
            esac
            ;;
    esac
}

compdef _velterm velterm
"#,
        CompletionShell::Fish => r#"set -l cmds show hide quit status watch ls spawn send keys read wait diff archive kill revive restart rename move rm attach group import completions mcp
complete -c velterm -f
complete -c velterm -l json -d "Print raw JSON"
complete -c velterm -s q -l quiet -d "Minimal scripting output"
complete -c velterm -l socket -r -d "Override veltermd Unix socket path"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a show -d "Open or focus velterm window"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a hide -d "Close window, keep daemon alive"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a quit -d "Shut down veltermd"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a status -d "Show daemon status"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a watch -d "Stream daemon events"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a ls -d "List sessions"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a spawn -d "Spawn agent or shell session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a send -d "Send prompt to session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a keys -d "Send keys to session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a read -d "Capture pane output"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a wait -d "Wait for session state"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a diff -d "Inspect session git diff"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a archive -d "Archive or unarchive session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a kill -d "Kill session PTY"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a revive -d "Revive dead session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a restart -d "Restart session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a rename -d "Rename session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a move -d "Move session to group"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a rm -d "Delete session"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a attach -d "Attach to session PTY"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a group -d "Manage project groups"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a import -d "Import external sessions"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a completions -d "Print shell completions"
complete -c velterm -n "not __fish_seen_subcommand_from $cmds" -a mcp -d "Run MCP stdio server"
complete -c velterm -n "__fish_seen_subcommand_from group" -a "ls add rename rm"
complete -c velterm -n "__fish_seen_subcommand_from completions" -a "bash zsh fish"
"#,
    }
}

static WINCH_FLAG: AtomicBool = AtomicBool::new(false);

extern "C" fn handle_sigwinch(_: libc::c_int) {
    WINCH_FLAG.store(true, Ordering::Release);
}

struct RawTermGuard {
    fd: libc::c_int,
    saved: Option<libc::termios>,
}

impl RawTermGuard {
    fn enter(fd: libc::c_int) -> Self {
        let is_tty = unsafe { libc::isatty(fd) == 1 };
        if !is_tty {
            return Self { fd, saved: None };
        }
        let mut orig: libc::termios = unsafe { std::mem::zeroed() };
        if unsafe { libc::tcgetattr(fd, &mut orig) } != 0 {
            return Self { fd, saved: None };
        }
        let mut raw = orig;
        unsafe {
            libc::cfmakeraw(&mut raw);
            libc::tcsetattr(fd, libc::TCSANOW, &raw);
        }
        Self {
            fd,
            saved: Some(orig),
        }
    }
}

impl Drop for RawTermGuard {
    fn drop(&mut self) {
        if let Some(ref orig) = self.saved {
            let reset = b"\x1b[?2026l\x1b[?1049l\x1b[?1000l\x1b[?1002l\x1b[?1003l\x1b[?1006l\x1b[?1004l\x1b[?2004l\x1b[<u\x1b[?25h\x1b[0m";
            let _ = write_all_fd(libc::STDOUT_FILENO, reset);
            unsafe {
                libc::tcsetattr(self.fd, libc::TCSANOW, orig);
            }
        }
    }
}

fn query_tty_winsize() -> (u16, u16, u16, u16) {
    let mut ws: libc::winsize = unsafe { std::mem::zeroed() };
    if unsafe { libc::ioctl(libc::STDOUT_FILENO, libc::TIOCGWINSZ, &mut ws) } == 0
        && ws.ws_col > 0
        && ws.ws_row > 0
    {
        return (ws.ws_col, ws.ws_row, ws.ws_xpixel, ws.ws_ypixel);
    }
    (120, 36, 0, 0)
}

fn write_all_fd(fd: libc::c_int, mut data: &[u8]) -> std::io::Result<()> {
    while !data.is_empty() {
        let n = unsafe { libc::write(fd, data.as_ptr().cast(), data.len()) };
        if n > 0 {
            data = &data[n as usize..];
        } else {
            let err = std::io::Error::last_os_error();
            match err.kind() {
                std::io::ErrorKind::Interrupted => continue,
                std::io::ErrorKind::WouldBlock => {
                    let mut pfd = libc::pollfd {
                        fd,
                        events: libc::POLLOUT,
                        revents: 0,
                    };
                    unsafe {
                        libc::poll(&mut pfd, 1, 100);
                    }
                }
                _ => return Err(err),
            }
        }
    }
    Ok(())
}

/// Attaches the current terminal directly to a live `veltermd` PTY session over the
/// framed binary Unix socket stream (zero `tmux` required; press `Ctrl+]` to detach).
fn attach_native_pty(host_id: Option<String>, session_id: &str) -> Result<()> {
    let (cols, rows, xpixel, ypixel) = query_tty_winsize();
    let mut stream = UnixStream::connect(effective_socket_path())
        .context("failed to connect to veltermd attach socket")?;
    let req = Request::Attach {
        host_id,
        session_id: session_id.to_owned(),
        cols,
        rows,
        xpixel,
        ypixel,
        mirror: false,
    };
    let mut line = serde_json::to_vec(&req)?;
    line.push(b'\n');
    stream.write_all(&line)?;
    stream.set_nonblocking(true)?;

    // Install SIGWINCH handler without SA_RESTART so poll(2) wakes immediately on resize.
    WINCH_FLAG.store(false, Ordering::Release);
    unsafe {
        let mut sa: libc::sigaction = std::mem::zeroed();
        sa.sa_sigaction = handle_sigwinch as *const () as usize;
        sa.sa_flags = 0;
        libc::sigemptyset(&mut sa.sa_mask);
        libc::sigaction(libc::SIGWINCH, &sa, std::ptr::null_mut());
    }

    let is_tty = unsafe { libc::isatty(libc::STDOUT_FILENO) == 1 };
    let _guard = RawTermGuard::enter(libc::STDIN_FILENO);
    let mut cleared_screen = false;

    let sock_fd = stream.as_raw_fd();
    let mut read_buf = Vec::with_capacity(16 * 1024);
    let mut out_frame = Vec::with_capacity(4096);
    let mut tmp = [0u8; 16 * 1024];
    let mut detached = false;
    let mut stdin_open = true;
    let mut attach_err: Option<String> = None;

    loop {
        if WINCH_FLAG.swap(false, Ordering::AcqRel) {
            let (c, r, xp, yp) = query_tty_winsize();
            out_frame.clear();
            encode_pty_resize(&mut out_frame, c, r, xp, yp);
            if write_all_fd(sock_fd, &out_frame).is_err() {
                break;
            }
        }

        let mut pfds = [
            libc::pollfd {
                fd: if stdin_open { libc::STDIN_FILENO } else { -1 },
                events: libc::POLLIN,
                revents: 0,
            },
            libc::pollfd {
                fd: sock_fd,
                events: libc::POLLIN,
                revents: 0,
            },
        ];
        let rc = unsafe { libc::poll(pfds.as_mut_ptr(), pfds.len() as libc::nfds_t, -1) };
        if rc < 0 {
            let err = std::io::Error::last_os_error();
            if err.kind() == std::io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }

        if stdin_open && (pfds[0].revents & (libc::POLLIN | libc::POLLHUP)) != 0 {
            let n = unsafe { libc::read(libc::STDIN_FILENO, tmp.as_mut_ptr().cast(), tmp.len()) };
            if n > 0 {
                let slice = &tmp[..n as usize];
                // Ctrl+] (0x1d) cleanly detaches while keeping the session running in veltermd.
                if let Some(pos) = slice.iter().position(|&b| b == 0x1d) {
                    if pos > 0 {
                        out_frame.clear();
                        encode_pty_frame(&mut out_frame, PTY_FRAME_DATA, &slice[..pos]);
                        let _ = write_all_fd(sock_fd, &out_frame);
                    }
                    detached = true;
                    break;
                }
                out_frame.clear();
                encode_pty_frame(&mut out_frame, PTY_FRAME_DATA, slice);
                if write_all_fd(sock_fd, &out_frame).is_err() {
                    break;
                }
            } else if n == 0 {
                stdin_open = false;
            } else {
                let err = std::io::Error::last_os_error();
                if err.kind() != std::io::ErrorKind::Interrupted
                    && err.kind() != std::io::ErrorKind::WouldBlock
                {
                    stdin_open = false;
                }
            }
        }

        if (pfds[1].revents & (libc::POLLIN | libc::POLLHUP | libc::POLLERR)) != 0 {
            let mut eof = false;
            loop {
                if read_buf.len() >= 128 * 1024 {
                    break;
                }
                let n = unsafe { libc::read(sock_fd, tmp.as_mut_ptr().cast(), tmp.len()) };
                if n > 0 {
                    read_buf.extend_from_slice(&tmp[..n as usize]);
                } else if n == 0 {
                    eof = true;
                    break;
                } else {
                    let err = std::io::Error::last_os_error();
                    match err.kind() {
                        std::io::ErrorKind::WouldBlock => break,
                        std::io::ErrorKind::Interrupted => continue,
                        _ => {
                            eof = true;
                            break;
                        }
                    }
                }
            }

            let mut done = false;
            match drain_pty_frames(&mut read_buf, |tag, payload| match tag {
                PTY_FRAME_DATA => {
                    if is_tty && !cleared_screen {
                        cleared_screen = true;
                        let _ = write_all_fd(libc::STDOUT_FILENO, b"\x1b[2J\x1b[H");
                    }
                    if !payload.is_empty() && write_all_fd(libc::STDOUT_FILENO, payload).is_err() {
                        done = true;
                        return false;
                    }
                    true
                }
                PTY_FRAME_EXITED => {
                    done = true;
                    false
                }
                PTY_FRAME_ERROR => {
                    attach_err = Some(String::from_utf8_lossy(payload).into_owned());
                    done = true;
                    false
                }
                _ => true,
            }) {
                Ok(_) => {}
                Err(e) => {
                    attach_err = Some(e.to_owned());
                    done = true;
                }
            }
            if done || eof {
                break;
            }
        }
    }

    drop(_guard);
    if let Some(msg) = attach_err {
        bail!("{msg}");
    }
    if detached {
        eprintln!("\n[velterm: detached]");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use velterm_core::model::Group;
    use std::io::Cursor;

    #[test]
    fn clap_parses_new_subcommands_and_global_flags() {
        let cli = Cli::try_parse_from([
            "velterm",
            "-q",
            "--socket",
            "/tmp/custom.sock",
            "diff",
            "s1",
        ])
        .unwrap();
        assert!(cli.quiet);
        assert_eq!(cli.socket, Some(PathBuf::from("/tmp/custom.sock")));
        assert!(matches!(cli.command, Some(Command::Diff { ref session }) if session == "s1"));

        let arch = Cli::try_parse_from(["velterm", "archive", "s1", "--unarchive"]).unwrap();
        assert!(matches!(
            arch.command,
            Some(Command::Archive {
                ref session,
                unarchive: true
            }) if session == "s1"
        ));

        let mv = Cli::try_parse_from(["velterm", "move", "s1", "root"]).unwrap();
        let (req, _) = build_rpc_request(mv.command.unwrap(), None).unwrap();
        assert!(matches!(
            req,
            Request::MoveSession {
                host_id: None,
                ref session_id,
                ref group_id
            } if session_id == "s1" && group_id.is_empty()
        ));

        let host_spawn = Cli::try_parse_from([
            "velterm",
            "--host",
            "linux-box",
            "spawn",
            "--dir",
            "~/work",
            "--tool",
            "claude",
        ])
        .unwrap();
        assert_eq!(host_spawn.host.as_deref(), Some("linux-box"));
        let (req, _) = build_rpc_request(host_spawn.command.unwrap(), host_spawn.host).unwrap();
        assert!(matches!(
            req,
            Request::CreateSession {
                host_id: Some(ref h),
                directory: Some(ref d),
                ..
            } if h == "linux-box" && d == "~/work"
        ));

        let peer_untrust = Cli::try_parse_from(["velterm", "peer", "untrust", "gpu"]).unwrap();
        let (req, _) = build_rpc_request(peer_untrust.command.unwrap(), None).unwrap();
        assert!(matches!(
            req,
            Request::PeerUntrust { ref target } if target == "gpu"
        ));

        let peer_approve =
            Cli::try_parse_from(["velterm", "peer", "approve", "mac-studio", "--role", "client"])
                .unwrap();
        let (req, _) = build_rpc_request(peer_approve.command.unwrap(), None).unwrap();
        assert!(matches!(
            req,
            Request::PeerApprove {
                ref target,
                role: velterm_core::mesh::PeerRole::Client
            } if target == "mac-studio"
        ));

        let send_stdin = Cli::try_parse_from(["velterm", "send", "s1", "--stdin"]).unwrap();
        assert!(matches!(
            send_stdin.command,
            Some(Command::Send {
                ref session,
                stdin: true,
                ref message
            }) if session == "s1" && message.is_empty()
        ));

        let send_dash = Cli::try_parse_from(["velterm", "send", "s1", "-"]).unwrap();
        assert!(matches!(
            send_dash.command,
            Some(Command::Send {
                ref session,
                stdin: false,
                ref message
            }) if session == "s1" && message == &vec!["-".to_owned()]
        ));

        let comp = Cli::try_parse_from(["velterm", "completions", "fish"]).unwrap();
        assert!(matches!(
            comp.command,
            Some(Command::Completions {
                shell: CompletionShell::Fish
            })
        ));
        assert!(completion_script(CompletionShell::Bash).contains("_velterm"));
        assert!(completion_script(CompletionShell::Zsh).contains("#compdef velterm"));
        assert!(completion_script(CompletionShell::Fish).contains("complete -c velterm"));
    }

    #[test]
    fn clap_enforces_wait_timeout_bounds() {
        assert!(Cli::try_parse_from(["velterm", "wait", "s1", "--timeout", "0"]).is_err());
        assert!(Cli::try_parse_from(["velterm", "wait", "s1", "--timeout", "301"]).is_err());
        let ok = Cli::try_parse_from(["velterm", "wait", "s1", "--timeout", "300"]).unwrap();
        assert!(matches!(ok.command, Some(Command::Wait { timeout: 300, .. })));
    }

    #[test]
    fn short_id_prefix_is_utf8_char_safe() {
        let emoji_id = "🔥🚀🎯🌟💡🧠⚡🎨EXTRA";
        let shortened = short_id_prefix(emoji_id);
        assert_eq!(shortened.chars().count(), 8);
        assert_eq!(shortened, "🔥🚀🎯🌟💡🧠⚡🎨");
        assert_eq!(short_id_prefix("abc"), "abc");
    }

    #[test]
    fn filter_sessions_honors_archived_and_group() {
        let mut st = DaemonStatus::default();
        st.groups.push(Group {
            id: "g1".into(),
            name: "Alpha".into(),
            directory: String::new(),
            collapsed: false,
            host_id: String::new(),
        });
        st.sessions = vec![
            Session {
                id: "s1".into(),
                name: "a".into(),
                tool: "claude".into(),
                group_id: "g1".into(),
                directory: "/tmp".into(),
                agent_session_id: None,
                worktree_branch: None,
                worktree_repo: None,
                status: SessionStatus::Idle,
                summary: String::new(),
                archived: false,
                created_at: 0,
                updated_at: 0,
                host_id: String::new(),
                media_count: 0,
                media_revision: 0,
            },
            Session {
                id: "s2".into(),
                name: "b".into(),
                tool: "claude".into(),
                group_id: String::new(),
                directory: "/tmp".into(),
                agent_session_id: None,
                worktree_branch: None,
                worktree_repo: None,
                status: SessionStatus::Idle,
                summary: String::new(),
                archived: true,
                created_at: 0,
                updated_at: 0,
                host_id: "linux-box".into(),
                media_count: 0,
                media_revision: 0,
            },
        ];

        assert_eq!(filter_sessions(&st, false, None, None).len(), 1);
        assert_eq!(filter_sessions(&st, true, None, None).len(), 2);
        assert_eq!(filter_sessions(&st, false, Some("alpha"), None).len(), 1);
        assert_eq!(filter_sessions(&st, true, Some("root"), None).len(), 1);
        assert_eq!(filter_sessions(&st, false, Some("root"), None).len(), 0);
        assert_eq!(filter_sessions(&st, true, None, Some("linux-box")).len(), 1);
        assert_eq!(filter_sessions(&st, true, None, Some("local")).len(), 1);
    }

    #[test]
    fn read_bounded_line_enforces_limit_and_recovers() {
        let mut small = Cursor::new(b"{\"type\":\"ok\",\"message\":\"hi\"}\n");
        assert!(matches!(
            read_bounded_line(&mut small, 64).unwrap(),
            BoundedLine::Line(_)
        ));

        let big_payload = format!("{}\n{{\"type\":\"ok\",\"message\":\"after\"}}\n", "a".repeat(128));
        let mut big = Cursor::new(big_payload.as_bytes());
        assert_eq!(read_bounded_line(&mut big, 64).unwrap(), BoundedLine::TooLong);
        assert_eq!(
            read_bounded_line(&mut big, 64).unwrap(),
            BoundedLine::Line("{\"type\":\"ok\",\"message\":\"after\"}".to_owned())
        );
    }
}
