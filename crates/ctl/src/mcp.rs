//! Minimal, spec-compliant MCP (Model Context Protocol) JSON-RPC 2.0 server over stdio.
//!
//! Dispatches `tools/call` on a bounded set of worker threads so long-running `wait_session`
//! calls never block `ping` or concurrent MCP tool invocations. Zero Tokio or heavy SDK bloat.

use crate::{connect_or_spawn, resolve_dir, send_request};
use velterm_core::model::{DiffLineKind, SessionDiff, SessionStatus, is_local_host, normalize_host_id};
use velterm_core::protocol::{
    BoundedLine, IPC_MAX_LINE_BYTES, Request, Response, read_bounded_line,
};
use anyhow::Result;
use serde_json::{Map, Value, json};
use std::io::{self, BufRead, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2024-11-05", "2025-03-26", "2025-06-18"];
const DEFAULT_PROTOCOL_VERSION: &str = "2024-11-05";
const MAX_CONCURRENT_WORKERS: usize = 32;
const SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_millis(200);
const DEFAULT_READ_MAX_BYTES: usize = 32_768;
const MAX_READ_MAX_BYTES: usize = 262_144;
const DEFAULT_DIFF_MAX_BYTES: usize = 32_768;
const MAX_DIFF_MAX_BYTES: usize = 262_144;

const SESSION_STATUS_ENUM: &[&str] = &[
    "starting", "working", "waiting", "finished", "errored", "idle", "dead",
];

pub fn run_mcp_stdio() -> Result<()> {
    let stdin = io::stdin();
    let reader = stdin.lock();
    let writer = io::BufWriter::new(io::stdout());
    run_mcp_io(reader, writer, IPC_MAX_LINE_BYTES)
}

struct WorkerPool {
    state: Arc<(Mutex<usize>, Condvar)>,
}

struct WorkerGuard {
    state: Arc<(Mutex<usize>, Condvar)>,
}

impl Drop for WorkerGuard {
    fn drop(&mut self) {
        let (lock, cvar) = &*self.state;
        if let Ok(mut active) = lock.lock() {
            *active = active.saturating_sub(1);
            cvar.notify_all();
        }
    }
}

impl WorkerPool {
    fn new() -> Self {
        Self {
            state: Arc::new((Mutex::new(0), Condvar::new())),
        }
    }

    fn try_acquire(&self) -> Option<WorkerGuard> {
        let (lock, _) = &*self.state;
        let mut active = lock.lock().ok()?;
        if *active >= MAX_CONCURRENT_WORKERS {
            return None;
        }
        *active += 1;
        Some(WorkerGuard {
            state: Arc::clone(&self.state),
        })
    }

    fn wait_grace(&self, timeout: Duration) {
        let (lock, cvar) = &*self.state;
        if let Ok(guard) = lock.lock() {
            let _ = cvar.wait_timeout_while(guard, timeout, |active| *active > 0);
        }
    }
}

fn negotiate_protocol_version(params: &Value) -> &'static str {
    if let Some(req_ver) = params.get("protocolVersion").and_then(Value::as_str)
        && let Some(&matched) = SUPPORTED_PROTOCOL_VERSIONS
            .iter()
            .find(|&&v| v == req_ver)
    {
        return matched;
    }
    DEFAULT_PROTOCOL_VERSION
}

fn run_mcp_io<R: BufRead, W: Write + Send + 'static>(
    mut reader: R,
    writer: W,
    max_line_bytes: usize,
) -> Result<()> {
    let out = Arc::new(Mutex::new(writer));
    let pool = WorkerPool::new();

    loop {
        let line = match read_bounded_line(&mut reader, max_line_bytes) {
            Ok(BoundedLine::Eof) => break,
            Ok(BoundedLine::TooLong) => {
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": {
                            "code": -32600,
                            "message": format!("invalid request: line exceeds maximum size ({max_line_bytes} bytes)")
                        }
                    }),
                )?;
                continue;
            }
            Ok(BoundedLine::Line(s)) => s,
            Err(e) if e.kind() == io::ErrorKind::InvalidData => {
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("parse error: invalid UTF-8 ({e})") }
                    }),
                )?;
                continue;
            }
            Err(e) => return Err(e.into()),
        };

        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let msg: Value = match serde_json::from_str(trimmed) {
            Ok(v) => v,
            Err(e) => {
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": Value::Null,
                        "error": { "code": -32700, "message": format!("parse error: {e}") }
                    }),
                )?;
                continue;
            }
        };

        if !msg.is_object() {
            write_json_locked(
                &out,
                &json!({
                    "jsonrpc": "2.0",
                    "id": Value::Null,
                    "error": { "code": -32600, "message": "invalid request: expected JSON object" }
                }),
            )?;
            continue;
        }

        let id = msg.get("id").cloned();
        let Some(method) = msg.get("method").and_then(Value::as_str) else {
            if let Some(id) = id {
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32600, "message": "invalid request: missing method" }
                    }),
                )?;
            }
            continue;
        };
        let params = msg.get("params").cloned().unwrap_or_else(|| json!({}));

        // JSON-RPC notifications carry no `id` and expect no reply.
        let Some(id) = id else {
            continue;
        };

        match method {
            "initialize" => {
                let negotiated = negotiate_protocol_version(&params);
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {
                            "protocolVersion": negotiated,
                            "capabilities": { "tools": {} },
                            "serverInfo": {
                                "name": "velterm",
                                "version": env!("CARGO_PKG_VERSION")
                            },
                            "instructions": "Manage sibling AI coding agent sessions in velterm. Use list_tools to see installed CLIs and saved prompts, list_sessions to inspect agents, create_session to spawn one, send_session or send_keys to steer it, wait_session to wait until it rests, read_session to read its pane, and get_diff to inspect uncommitted changes."
                        }
                    }),
                )?;
            }
            "ping" => {
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": {}
                    }),
                )?;
            }
            "tools/list" => {
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "result": { "tools": tool_definitions() }
                    }),
                )?;
            }
            "tools/call" => {
                let Some(name) = params.get("name").and_then(Value::as_str).map(str::to_owned) else {
                    write_json_locked(
                        &out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": { "code": -32602, "message": "invalid params: missing tool name" }
                        }),
                    )?;
                    continue;
                };
                let args = params.get("arguments").cloned().unwrap_or_else(|| json!({}));
                let plan = match build_tool_plan(&name, &args) {
                    Ok(p) => p,
                    Err((code, message)) => {
                        write_json_locked(
                            &out,
                            &json!({
                                "jsonrpc": "2.0",
                                "id": id,
                                "error": { "code": code, "message": message }
                            }),
                        )?;
                        continue;
                    }
                };

                let Some(guard) = pool.try_acquire() else {
                    write_json_locked(
                        &out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32000,
                                "message": format!("server busy: reached limit of {MAX_CONCURRENT_WORKERS} concurrent tool calls")
                            }
                        }),
                    )?;
                    continue;
                };

                let out_c = Arc::clone(&out);
                let id_c = id.clone();
                if let Err(e) = std::thread::Builder::new()
                    .name(format!("mcp-{name}"))
                    .spawn(move || {
                        let _guard = guard;
                        let reply = match execute_tool_plan(plan) {
                            Ok((text, is_error)) => json!({
                                "jsonrpc": "2.0",
                                "id": id_c,
                                "result": {
                                    "content": [{ "type": "text", "text": text }],
                                    "isError": is_error
                                }
                            }),
                            Err((code, message)) => json!({
                                "jsonrpc": "2.0",
                                "id": id_c,
                                "error": { "code": code, "message": message }
                            }),
                        };
                        let _ = write_json_locked(&out_c, &reply);
                    })
                {
                    write_json_locked(
                        &out,
                        &json!({
                            "jsonrpc": "2.0",
                            "id": id,
                            "error": {
                                "code": -32000,
                                "message": format!("failed to spawn worker thread: {e}")
                            }
                        }),
                    )?;
                }
            }
            _ => {
                write_json_locked(
                    &out,
                    &json!({
                        "jsonrpc": "2.0",
                        "id": id,
                        "error": { "code": -32601, "message": format!("method not found: {method}") }
                    }),
                )?;
            }
        }
    }

    // Allow short in-flight RPCs to flush without hanging exit on a 300s wait_session.
    pool.wait_grace(SHUTDOWN_GRACE_PERIOD);
    Ok(())
}

fn write_json_locked<W: Write>(out: &Arc<Mutex<W>>, val: &Value) -> io::Result<()> {
    let mut guard = out
        .lock()
        .map_err(|_| io::Error::other("stdout lock poisoned"))?;
    serde_json::to_writer(&mut *guard, val)?;
    guard.write_all(b"\n")?;
    guard.flush()
}

fn annotations(read_only: bool, destructive: bool, idempotent: bool) -> Value {
    json!({
        "readOnlyHint": read_only,
        "destructiveHint": destructive,
        "idempotentHint": idempotent
    })
}

fn tool_definitions() -> Value {
    json!([
        {
            "name": "list_hosts",
            "description": "List local and configured remote SSH hosts with their connection status, home directory, and installed tools.",
            "annotations": annotations(true, false, true),
            "inputSchema": { "type": "object", "properties": {}, "additionalProperties": false }
        },
        {
            "name": "list_sessions",
            "description": "List managed agent and shell sessions with their live status, tool, host, group, directory, and latest summary. Archived sessions are excluded by default.",
            "annotations": annotations(true, false, true),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID filter (e.g. 'local' or remote SSH host alias)" },
                    "group": { "type": "string", "description": "Optional group ID, group name, or 'root' for ungrouped sessions" },
                    "status": {
                        "type": "string",
                        "enum": SESSION_STATUS_ENUM,
                        "description": "Optional status filter"
                    },
                    "include_archived": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include archived sessions (default false)"
                    }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "list_tools",
            "description": "List installed agent CLI tools, the configured default tool, and saved prompt templates available for create_session.",
            "annotations": annotations(true, false, true),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID to query tools on (defaults to local)" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "create_session",
            "description": "Spawn a new agent or shell session inside veltermd's native PTY multiplexer (locally or on a connected remote SSH host).",
            "annotations": annotations(false, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID (defaults to local)" },
                    "name": { "type": "string", "description": "Short kebab-case session name" },
                    "tool": { "type": "string", "description": "CLI tool (claude, agy, opencode, codex, gemini, grok, shell)" },
                    "directory": { "type": "string", "description": "Working directory path (on the target host)" },
                    "group": { "type": "string", "description": "Group name or ID" },
                    "prompt": { "type": "string", "description": "Optional initial task prompt" },
                    "saved": { "type": "string", "description": "Optional saved prompt template name (use list_tools to discover)" },
                    "worktree": {
                        "type": "boolean",
                        "default": false,
                        "description": "Create an isolated git worktree & branch ag/<name>"
                    }
                }
            }
        },
        {
            "name": "send_session",
            "description": "Send a prompt message into a running agent session and submit it.",
            "annotations": annotations(false, false, false),
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "message"],
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID (or pass host/session_id)" },
                    "session_id": { "type": "string", "description": "Session ID, name, or host/session" },
                    "message": { "type": "string", "description": "Prompt text to send" }
                }
            }
        },
        {
            "name": "send_keys",
            "description": "Send named key events (e.g. C-c, Enter, Escape, Up, y) directly into a session's PTY to interrupt or answer prompts.",
            "annotations": annotations(false, false, false),
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "keys"],
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID" },
                    "session_id": { "type": "string", "description": "Session ID, name, or host/session" },
                    "keys": {
                        "type": "array",
                        "minItems": 1,
                        "items": { "type": "string" },
                        "description": "Ordered list of key tokens (e.g. [\"C-c\"] or [\"y\", \"Enter\"])"
                    }
                }
            }
        },
        {
            "name": "read_session",
            "description": "Read recent text output from a session's terminal pane in a compact header + raw text format.",
            "annotations": annotations(true, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID" },
                    "session_id": { "type": "string", "description": "Session ID, name, or host/session" },
                    "lines": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 2000,
                        "default": 120,
                        "description": "Number of recent lines (default 120, max 2000)"
                    },
                    "ansi": {
                        "type": "boolean",
                        "default": false,
                        "description": "Include ANSI escape sequences (default false)"
                    },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_READ_MAX_BYTES,
                        "default": DEFAULT_READ_MAX_BYTES,
                        "description": "Maximum bytes of pane text to return (tail preserved, default 32768, max 262144)"
                    }
                }
            }
        },
        {
            "name": "wait_session",
            "description": "Wait until a session enters a resting state (finished, waiting, idle, errored, dead) or a custom set of states.",
            "annotations": annotations(true, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID" },
                    "session_id": { "type": "string", "description": "Session ID, name, or host/session" },
                    "until": {
                        "type": "array",
                        "items": { "type": "string", "enum": SESSION_STATUS_ENUM },
                        "description": "Optional list of target states"
                    },
                    "timeout_s": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 300,
                        "default": 60,
                        "description": "Timeout in seconds (default 60, max 300)"
                    }
                }
            }
        },
        {
            "name": "get_diff",
            "description": "Inspect uncommitted git changes in a session's working directory.",
            "annotations": annotations(true, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID" },
                    "session_id": { "type": "string", "description": "Session ID, name, or host/session" },
                    "max_bytes": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": MAX_DIFF_MAX_BYTES,
                        "default": DEFAULT_DIFF_MAX_BYTES,
                        "description": "Maximum bytes of diff output to return (default 32768, max 262144)"
                    }
                }
            }
        },
        {
            "name": "kill_session",
            "description": "Kill a session's PTY process to free RAM while keeping metadata for later revive.",
            "annotations": annotations(false, true, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string" }
                }
            }
        },
        {
            "name": "revive_session",
            "description": "Revive a dead session onto its previous conversation.",
            "annotations": annotations(false, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string" }
                }
            }
        },
        {
            "name": "restart_session",
            "description": "Restart a session on a clean conversation with the same name, tool, and directory.",
            "annotations": annotations(false, true, false),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string" }
                }
            }
        },
        {
            "name": "rename_session",
            "description": "Rename an existing session (defaults to $VELTERM_SESSION_ID if session_id is omitted).",
            "annotations": annotations(false, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string" },
                    "name": { "type": "string" }
                }
            }
        },
        {
            "name": "move_session",
            "description": "Move a session into another project group (pass 'root' or '' for ungrouped root).",
            "annotations": annotations(false, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "group_id"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string", "description": "Session ID or name" },
                    "group_id": { "type": "string", "description": "Target group ID, group name, or 'root'/'' for ungrouped" }
                }
            }
        },
        {
            "name": "archive_session",
            "description": "Archive or unarchive a session out of the active rail.",
            "annotations": annotations(false, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id", "archived"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string", "description": "Session ID or name" },
                    "archived": { "type": "boolean", "description": "True to archive, false to unarchive" }
                }
            }
        },
        {
            "name": "focus_session",
            "description": "Open or focus veltermui directly on a specific session.",
            "annotations": annotations(false, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string", "description": "Session ID or name" }
                }
            }
        },
        {
            "name": "delete_session",
            "description": "Kill and permanently delete a session.",
            "annotations": annotations(false, true, false),
            "inputSchema": {
                "type": "object",
                "required": ["session_id"],
                "properties": {
                    "host": { "type": "string" },
                    "session_id": { "type": "string" }
                }
            }
        },
        {
            "name": "list_groups",
            "description": "List all project groups.",
            "annotations": annotations(true, false, true),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID filter" }
                },
                "additionalProperties": false
            }
        },
        {
            "name": "create_group",
            "description": "Create a project group with an optional default directory.",
            "annotations": annotations(false, false, false),
            "inputSchema": {
                "type": "object",
                "required": ["name"],
                "properties": {
                    "host": { "type": "string" },
                    "name": { "type": "string" },
                    "directory": { "type": "string" }
                }
            }
        },
        {
            "name": "rename_group",
            "description": "Rename an existing project group.",
            "annotations": annotations(false, false, true),
            "inputSchema": {
                "type": "object",
                "required": ["group_id", "name"],
                "properties": {
                    "host": { "type": "string" },
                    "group_id": { "type": "string", "description": "Group ID or current name" },
                    "name": { "type": "string", "description": "New group name" }
                }
            }
        },
        {
            "name": "delete_group",
            "description": "Delete a project group (its sessions move to root).",
            "annotations": annotations(false, true, false),
            "inputSchema": {
                "type": "object",
                "required": ["group_id"],
                "properties": {
                    "host": { "type": "string" },
                    "group_id": { "type": "string" }
                }
            }
        },
        {
            "name": "discover_external_sessions",
            "description": "Discover recent Claude Code (claude) and Antigravity (agy) sessions that can be imported into velterm.",
            "annotations": annotations(true, false, true),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID (defaults to local)" },
                    "tool": {
                        "type": "string",
                        "enum": ["claude", "agy"],
                        "description": "Optional tool filter: claude or agy"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 25,
                        "description": "Maximum sessions to return (default 25, max 200)"
                    },
                    "exclude_imported": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true, exclude sessions already imported into velterm"
                    }
                }
            }
        },
        {
            "name": "import_sessions",
            "description": "Import discovered external Claude/Agy sessions into velterm (dormant by default, or resumed live with launch=true).",
            "annotations": annotations(false, false, false),
            "inputSchema": {
                "type": "object",
                "properties": {
                    "host": { "type": "string", "description": "Optional host ID (defaults to local)" },
                    "tool": {
                        "type": "string",
                        "enum": ["claude", "agy"],
                        "description": "Optional tool filter: claude or agy"
                    },
                    "limit": {
                        "type": "integer",
                        "minimum": 1,
                        "maximum": 200,
                        "default": 10,
                        "description": "Max recent unimported sessions to import (default 10, max 200)"
                    },
                    "external_ids": {
                        "type": "array",
                        "items": { "type": "string" },
                        "description": "Optional specific external session IDs to import"
                    },
                    "group": { "type": "string", "description": "Optional target group name or ID" },
                    "launch": {
                        "type": "boolean",
                        "default": false,
                        "description": "If true, immediately launch/resume imported sessions"
                    }
                }
            }
        }
    ])
}

type RpcErr = (i32, String);

fn args_map(args: &Value) -> std::result::Result<&Map<String, Value>, RpcErr> {
    match args {
        Value::Object(m) => Ok(m),
        _ => Err((-32602, "invalid params: arguments must be a JSON object".into())),
    }
}

fn opt_str_arg(args: &Map<String, Value>, key: &str) -> std::result::Result<Option<String>, RpcErr> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Ok(None)
            } else {
                Ok(Some(trimmed.to_owned()))
            }
        }
        Some(_) => Err((-32602, format!("invalid param '{key}': expected string"))),
    }
}

fn req_str_arg(args: &Map<String, Value>, key: &str) -> std::result::Result<String, RpcErr> {
    match args.get(key) {
        None | Some(Value::Null) => Err((-32602, format!("missing required param '{key}'"))),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            if trimmed.is_empty() {
                Err((-32602, format!("invalid param '{key}': must not be empty")))
            } else {
                Ok(trimmed.to_owned())
            }
        }
        Some(_) => Err((-32602, format!("invalid param '{key}': expected string"))),
    }
}

fn req_str_allow_empty_arg(
    args: &Map<String, Value>,
    key: &str,
) -> std::result::Result<String, RpcErr> {
    match args.get(key) {
        None | Some(Value::Null) => Err((-32602, format!("missing required param '{key}'"))),
        Some(Value::String(s)) => Ok(s.trim().to_owned()),
        Some(_) => Err((-32602, format!("invalid param '{key}': expected string"))),
    }
}

fn opt_bool_arg(
    args: &Map<String, Value>,
    key: &str,
    default: bool,
) -> std::result::Result<bool, RpcErr> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err((-32602, format!("invalid param '{key}': expected boolean"))),
    }
}

fn req_bool_arg(args: &Map<String, Value>, key: &str) -> std::result::Result<bool, RpcErr> {
    match args.get(key) {
        None | Some(Value::Null) => Err((-32602, format!("missing required param '{key}'"))),
        Some(Value::Bool(b)) => Ok(*b),
        Some(_) => Err((-32602, format!("invalid param '{key}': expected boolean"))),
    }
}

fn opt_u64_arg(
    args: &Map<String, Value>,
    key: &str,
    default: u64,
    min: u64,
    max: u64,
) -> std::result::Result<u64, RpcErr> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(default),
        Some(v) => {
            if let Some(n) = v.as_u64() {
                Ok(n.clamp(min, max))
            } else if v.is_i64() {
                Err((
                    -32602,
                    format!("invalid param '{key}': expected non-negative integer"),
                ))
            } else {
                Err((-32602, format!("invalid param '{key}': expected integer")))
            }
        }
    }
}

fn opt_str_array_arg(
    args: &Map<String, Value>,
    key: &str,
) -> std::result::Result<Option<Vec<String>>, RpcErr> {
    match args.get(key) {
        None | Some(Value::Null) => Ok(None),
        Some(Value::Array(arr)) => {
            let mut out = Vec::with_capacity(arr.len());
            for item in arr {
                let s = item.as_str().ok_or_else(|| {
                    (
                        -32602,
                        format!("invalid param '{key}': all entries must be strings"),
                    )
                })?;
                out.push(s.to_owned());
            }
            Ok(Some(out))
        }
        Some(_) => Err((
            -32602,
            format!("invalid param '{key}': expected array of strings"),
        )),
    }
}

#[derive(Debug)]
enum ToolPlan {
    ListHosts,
    ListSessions {
        host: Option<String>,
        group: Option<String>,
        status: Option<SessionStatus>,
        include_archived: bool,
    },
    ListTools {
        host: Option<String>,
    },
    ListGroups {
        host: Option<String>,
    },
    ReadSession {
        req: Request,
        max_bytes: usize,
    },
    GetDiff {
        req: Request,
        max_bytes: usize,
    },
    ImportSessions {
        host_id: Option<String>,
        tool: Option<String>,
        limit: usize,
        ids: Vec<String>,
        group_id: Option<String>,
        launch: bool,
    },
    Standard {
        req: Request,
        timeout: Option<Duration>,
    },
}

fn build_tool_plan(name: &str, raw_args: &Value) -> std::result::Result<ToolPlan, RpcErr> {
    let args = args_map(raw_args)?;
    let host_id = opt_str_arg(args, "host")?;
    let is_remote = host_id.as_deref().is_some_and(|h| !is_local_host(h));
    match name {
        "list_hosts" => Ok(ToolPlan::ListHosts),
        "list_sessions" => {
            let group = opt_str_arg(args, "group")?;
            let status = match opt_str_arg(args, "status")? {
                Some(raw) => Some(SessionStatus::from_name(&raw).ok_or_else(|| {
                    (
                        -32602,
                        format!(
                            "invalid param 'status': unknown status '{raw}' (expected one of: {})",
                            SESSION_STATUS_ENUM.join(", ")
                        ),
                    )
                })?),
                None => None,
            };
            let include_archived = opt_bool_arg(args, "include_archived", false)?;
            Ok(ToolPlan::ListSessions {
                host: host_id,
                group,
                status,
                include_archived,
            })
        }
        "list_tools" => Ok(ToolPlan::ListTools { host: host_id }),
        "list_groups" => Ok(ToolPlan::ListGroups { host: host_id }),
        "create_session" => {
            let group = opt_str_arg(args, "group")?;
            let directory = if is_remote {
                opt_str_arg(args, "directory")?
            } else {
                opt_str_arg(args, "directory")?
                    .map(|d| resolve_dir(&d))
                    .or_else(|| {
                        if group.is_none() {
                            std::env::current_dir()
                                .ok()
                                .map(|p| p.to_string_lossy().into_owned())
                        } else {
                            None
                        }
                    })
            };
            let req = Request::CreateSession {
                host_id,
                name: opt_str_arg(args, "name")?,
                tool: opt_str_arg(args, "tool")?,
                directory,
                group_id: group,
                prompt: opt_str_arg(args, "prompt")?,
                saved_prompt: opt_str_arg(args, "saved")?,
                worktree: opt_bool_arg(args, "worktree", false)?,
            };
            Ok(ToolPlan::Standard { req, timeout: None })
        }
        "send_session" => {
            let sid = req_str_arg(args, "session_id")?;
            let msg = req_str_arg(args, "message")?;
            Ok(ToolPlan::Standard {
                req: Request::SendPrompt {
                    host_id,
                    session_id: sid,
                    prompt: msg,
                },
                timeout: None,
            })
        }
        "send_keys" => {
            let sid = req_str_arg(args, "session_id")?;
            let keys = opt_str_array_arg(args, "keys")?
                .ok_or_else(|| (-32602, "missing required param 'keys'".into()))?;
            if keys.is_empty() {
                return Err((
                    -32602,
                    "invalid param 'keys': must contain at least one key".into(),
                ));
            }
            Ok(ToolPlan::Standard {
                req: Request::SendKeys {
                    host_id,
                    session_id: sid,
                    keys,
                },
                timeout: None,
            })
        }
        "read_session" => {
            let sid = req_str_arg(args, "session_id")?;
            let lines = opt_u64_arg(args, "lines", 120, 1, 2000)? as usize;
            let ansi = opt_bool_arg(args, "ansi", false)?;
            let max_bytes = opt_u64_arg(
                args,
                "max_bytes",
                DEFAULT_READ_MAX_BYTES as u64,
                1,
                MAX_READ_MAX_BYTES as u64,
            )? as usize;
            Ok(ToolPlan::ReadSession {
                req: Request::ReadPane {
                    host_id,
                    session_id: sid,
                    lines,
                    ansi,
                },
                max_bytes,
            })
        }
        "wait_session" => {
            let sid = req_str_arg(args, "session_id")?;
            let mut until = Vec::new();
            if let Some(raw_list) = opt_str_array_arg(args, "until")? {
                for raw in raw_list {
                    let st = SessionStatus::from_name(&raw).ok_or_else(|| {
                        (-32602, format!("unknown session status in until: {raw}"))
                    })?;
                    until.push(st);
                }
            }
            let timeout_s = opt_u64_arg(args, "timeout_s", 60, 1, 300)?;
            Ok(ToolPlan::Standard {
                req: Request::WaitSession {
                    host_id,
                    session_id: sid,
                    until,
                    timeout_secs: timeout_s,
                },
                timeout: Some(Duration::from_secs(timeout_s + 10)),
            })
        }
        "get_diff" => {
            let sid = req_str_arg(args, "session_id")?;
            let max_bytes = opt_u64_arg(
                args,
                "max_bytes",
                DEFAULT_DIFF_MAX_BYTES as u64,
                1,
                MAX_DIFF_MAX_BYTES as u64,
            )? as usize;
            Ok(ToolPlan::GetDiff {
                req: Request::GetDiff {
                    host_id,
                    session_id: sid,
                },
                max_bytes,
            })
        }
        "kill_session" => {
            let sid = req_str_arg(args, "session_id")?;
            Ok(ToolPlan::Standard {
                req: Request::KillSession {
                    host_id,
                    session_id: sid,
                },
                timeout: None,
            })
        }
        "revive_session" => {
            let sid = req_str_arg(args, "session_id")?;
            Ok(ToolPlan::Standard {
                req: Request::ReviveSession {
                    host_id,
                    session_id: sid,
                },
                timeout: None,
            })
        }
        "restart_session" => {
            let sid = req_str_arg(args, "session_id")?;
            Ok(ToolPlan::Standard {
                req: Request::RestartSession {
                    host_id,
                    session_id: sid,
                },
                timeout: None,
            })
        }
        "rename_session" => {
            let sid = opt_str_arg(args, "session_id")?
                .or_else(|| std::env::var("VELTERM_SESSION_ID").ok())
                .filter(|s| !s.trim().is_empty())
                .ok_or((
                    -32602,
                    "missing session_id (and VELTERM_SESSION_ID not set)".into(),
                ))?;
            let new_name = req_str_arg(args, "name")?;
            Ok(ToolPlan::Standard {
                req: Request::RenameSession {
                    host_id,
                    session_id: sid,
                    name: new_name,
                },
                timeout: None,
            })
        }
        "move_session" => {
            let sid = req_str_arg(args, "session_id")?;
            let raw_gid = req_str_allow_empty_arg(args, "group_id")?;
            let group_id = if raw_gid.eq_ignore_ascii_case("root") {
                String::new()
            } else {
                raw_gid
            };
            Ok(ToolPlan::Standard {
                req: Request::MoveSession {
                    host_id,
                    session_id: sid,
                    group_id,
                },
                timeout: None,
            })
        }
        "archive_session" => {
            let sid = req_str_arg(args, "session_id")?;
            let archived = req_bool_arg(args, "archived")?;
            Ok(ToolPlan::Standard {
                req: Request::ArchiveSession {
                    host_id,
                    session_id: sid,
                    archived,
                },
                timeout: None,
            })
        }
        "focus_session" => {
            let sid = req_str_arg(args, "session_id")?;
            Ok(ToolPlan::Standard {
                req: Request::Show {
                    host_id,
                    session_id: Some(sid),
                },
                timeout: None,
            })
        }
        "delete_session" => {
            let sid = req_str_arg(args, "session_id")?;
            Ok(ToolPlan::Standard {
                req: Request::DeleteSession {
                    host_id,
                    session_id: sid,
                },
                timeout: None,
            })
        }
        "create_group" => {
            let gname = req_str_arg(args, "name")?;
            let dir = if is_remote {
                opt_str_arg(args, "directory")?.unwrap_or_default()
            } else {
                opt_str_arg(args, "directory")?
                    .map(|d| resolve_dir(&d))
                    .unwrap_or_default()
            };
            Ok(ToolPlan::Standard {
                req: Request::CreateGroup {
                    host_id,
                    name: gname,
                    directory: dir,
                },
                timeout: None,
            })
        }
        "rename_group" => {
            let gid = req_str_arg(args, "group_id")?;
            let gname = req_str_arg(args, "name")?;
            Ok(ToolPlan::Standard {
                req: Request::RenameGroup {
                    host_id,
                    group_id: gid,
                    name: gname,
                },
                timeout: None,
            })
        }
        "delete_group" => {
            let gid = req_str_arg(args, "group_id")?;
            Ok(ToolPlan::Standard {
                req: Request::DeleteGroup {
                    host_id,
                    group_id: gid,
                },
                timeout: None,
            })
        }
        "discover_external_sessions" => {
            let tool = opt_str_arg(args, "tool")?;
            let limit = opt_u64_arg(args, "limit", 25, 1, 200)? as usize;
            let exclude_imported = opt_bool_arg(args, "exclude_imported", false)?;
            Ok(ToolPlan::Standard {
                req: Request::DiscoverExternal {
                    host_id,
                    tool,
                    limit,
                    exclude_imported,
                },
                timeout: None,
            })
        }
        "import_sessions" => {
            let tool = opt_str_arg(args, "tool")?;
            let limit = opt_u64_arg(args, "limit", 10, 1, 200)? as usize;
            let ids = opt_str_array_arg(args, "external_ids")?.unwrap_or_default();
            let group_id = opt_str_arg(args, "group")?;
            let launch = opt_bool_arg(args, "launch", false)?;
            Ok(ToolPlan::ImportSessions {
                host_id,
                tool,
                limit,
                ids,
                group_id,
                launch,
            })
        }
        other => Err((-32602, format!("unknown tool: {other}"))),
    }
}

fn import_discover_request(
    host_id: Option<String>,
    tool: Option<String>,
    limit: usize,
    ids: &[String],
) -> Request {
    let exclude_imported = ids.is_empty();
    let fetch_limit = if ids.is_empty() { limit } else { 200 };
    Request::DiscoverExternal {
        host_id,
        tool,
        limit: fetch_limit,
        exclude_imported,
    }
}

fn execute_tool_plan(plan: ToolPlan) -> std::result::Result<(String, bool), RpcErr> {
    let mut conn = match connect_or_spawn() {
        Ok(c) => c,
        Err(e) => return Ok((format!("failed to connect to veltermd: {e:#}"), true)),
    };

    match plan {
        ToolPlan::ListHosts => match send_request(&mut conn, &Request::Status) {
            Ok(Response::Error { message }) => Ok((message, true)),
            Ok(Response::Status(st)) => {
                let val = serde_json::to_string(&st.hosts).unwrap_or_else(|_| "[]".into());
                Ok((val, false))
            }
            Ok(_) => Ok(("unexpected daemon response".into(), true)),
            Err(e) => Ok((format!("daemon RPC failed: {e:#}"), true)),
        },
        ToolPlan::ListSessions {
            host,
            group,
            status,
            include_archived,
        } => match send_request(&mut conn, &Request::Status) {
            Ok(Response::Error { message }) => Ok((message, true)),
            Ok(Response::Status(st)) => {
                let norm_host = host.as_deref().map(normalize_host_id);
                let resolved_group_ids: Option<Vec<String>> = group.as_deref().map(|g| {
                    if g.eq_ignore_ascii_case("root") {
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
                            .filter(|gr| gr.id == g || gr.name.eq_ignore_ascii_case(g))
                            .map(|gr| gr.id.clone())
                            .collect();
                        if ids.is_empty() {
                            ids.push(g.to_owned());
                        }
                        ids
                    }
                });
                let mut filtered: Vec<_> = st
                    .sessions
                    .iter()
                    .filter(|s| include_archived || !s.archived)
                    .filter(|s| {
                        norm_host
                            .as_deref()
                            .is_none_or(|h| s.effective_host().eq_ignore_ascii_case(h))
                    })
                    .filter(|s| status.is_none_or(|want| s.status == want))
                    .filter(|s| {
                        resolved_group_ids
                            .as_deref()
                            .is_none_or(|gids| gids.contains(&s.group_id))
                    })
                    .collect();
                filtered.sort_by(|a, b| velterm_core::model::compare_sessions_by_recency(a, b));
                let val = serde_json::to_string(&filtered).unwrap_or_else(|_| "[]".into());
                Ok((val, false))
            }
            Ok(_) => Ok(("unexpected daemon response".into(), true)),
            Err(e) => Ok((format!("daemon RPC failed: {e:#}"), true)),
        },
        ToolPlan::ListTools { host } => match send_request(&mut conn, &Request::Status) {
            Ok(Response::Error { message }) => Ok((message, true)),
            Ok(Response::Status(st)) => {
                let (default_tool, tools_slice) = if let Some(h) = host.as_deref() {
                    if let Some(hi) = st.find_host(h) {
                        (hi.default_tool.as_str(), hi.tools.as_slice())
                    } else {
                        return Ok((format!("host not found: {h}"), true));
                    }
                } else {
                    (st.default_tool.as_str(), st.tools.as_slice())
                };
                let installed: Vec<_> = tools_slice.iter().filter(|t| t.installed).collect();
                let payload = json!({
                    "default_tool": default_tool,
                    "tools": installed,
                    "saved_prompts": st.saved_prompts,
                });
                let val = serde_json::to_string(&payload).unwrap_or_else(|_| "{}".into());
                Ok((val, false))
            }
            Ok(_) => Ok(("unexpected daemon response".into(), true)),
            Err(e) => Ok((format!("daemon RPC failed: {e:#}"), true)),
        },
        ToolPlan::ListGroups { host } => match send_request(&mut conn, &Request::Status) {
            Ok(Response::Error { message }) => Ok((message, true)),
            Ok(Response::Status(st)) => {
                let norm_host = host.as_deref().map(normalize_host_id);
                let groups: Vec<_> = st
                    .groups
                    .iter()
                    .filter(|g| {
                        norm_host
                            .as_deref()
                            .is_none_or(|h| g.effective_host().eq_ignore_ascii_case(h))
                    })
                    .collect();
                let val = serde_json::to_string(&groups).unwrap_or_else(|_| "[]".into());
                Ok((val, false))
            }
            Ok(_) => Ok(("unexpected daemon response".into(), true)),
            Err(e) => Ok((format!("daemon RPC failed: {e:#}"), true)),
        },
        ToolPlan::ReadSession { req, max_bytes } => match send_request(&mut conn, &req) {
            Ok(Response::Error { message }) => Ok((message, true)),
            Ok(Response::Pane {
                session_id,
                status,
                content,
                ..
            }) => Ok((
                format_pane_output(&session_id, status, &content, max_bytes),
                false,
            )),
            Ok(other) => Ok((
                serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
                false,
            )),
            Err(e) => Ok((format!("daemon RPC failed: {e:#}"), true)),
        },
        ToolPlan::GetDiff { req, max_bytes } => match send_request(&mut conn, &req) {
            Ok(Response::Error { message }) => Ok((message, true)),
            Ok(Response::Diff(diff)) => Ok((format_diff_output(&diff, max_bytes), false)),
            Ok(other) => Ok((
                serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
                false,
            )),
            Err(e) => Ok((format!("daemon RPC failed: {e:#}"), true)),
        },
        ToolPlan::ImportSessions {
            host_id,
            tool,
            limit,
            ids,
            group_id,
            launch,
        } => {
            let disc_req = import_discover_request(host_id.clone(), tool, limit, &ids);
            let disc = match send_request(&mut conn, &disc_req) {
                Ok(Response::ExternalSessions { sessions, .. }) => sessions,
                Ok(Response::Error { message }) => return Ok((message, true)),
                Ok(_) => return Ok(("unexpected daemon response".into(), true)),
                Err(e) => return Ok((format!("discover RPC failed: {e:#}"), true)),
            };
            let items: Vec<velterm_core::model::ImportSessionItem> = disc
                .into_iter()
                .filter(|s| {
                    if !ids.is_empty() {
                        ids.iter().any(|w| {
                            s.external_id.eq_ignore_ascii_case(w) || s.external_id.starts_with(w)
                        })
                    } else {
                        !s.already_imported
                    }
                })
                .take(limit)
                .map(|s| velterm_core::model::ImportSessionItem {
                    tool: s.tool,
                    external_id: s.external_id,
                    name: s.title,
                    directory: s.directory,
                    updated_at: s.updated_at,
                })
                .collect();
            match send_request(
                &mut conn,
                &Request::ImportSessions {
                    host_id,
                    items,
                    group_id,
                    launch,
                },
            ) {
                Ok(Response::Error { message }) => Ok((message, true)),
                Ok(other) => Ok((
                    serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
                    false,
                )),
                Err(e) => Ok((format!("import RPC failed: {e:#}"), true)),
            }
        }
        ToolPlan::Standard { req, timeout } => {
            if let Some(t) = timeout {
                let _ = conn.set_read_timeout(Some(t));
            }
            match send_request(&mut conn, &req) {
                Ok(Response::Error { message }) => Ok((message, true)),
                Ok(other) => Ok((
                    serde_json::to_string(&other).unwrap_or_else(|_| "{}".into()),
                    false,
                )),
                Err(e) => Ok((format!("daemon RPC failed: {e:#}"), true)),
            }
        }
    }
}

fn format_pane_output(
    session_id: &str,
    status: SessionStatus,
    content: &str,
    max_bytes: usize,
) -> String {
    let (body, truncated) = if content.len() > max_bytes {
        let mut start = content.len().saturating_sub(max_bytes);
        while start < content.len() && !content.is_char_boundary(start) {
            start += 1;
        }
        (&content[start..], true)
    } else {
        (content, false)
    };
    if body.is_empty() {
        format!("[session={session_id} status={} truncated={truncated}]", status.as_str())
    } else {
        format!(
            "[session={session_id} status={} truncated={truncated}]\n{body}",
            status.as_str()
        )
    }
}

fn format_diff_output(diff: &SessionDiff, max_bytes: usize) -> String {
    let mut body = String::new();
    let mut body_truncated = false;
    if diff.files.is_empty() {
        body.push_str("(clean working tree)");
    } else {
        'files: for f in &diff.files {
            let file_hdr = format!(
                "=== {} {} (+{}/-{})\n",
                f.status, f.path, f.additions, f.deletions
            );
            if body.len() + file_hdr.len() > max_bytes {
                body_truncated = true;
                break 'files;
            }
            body.push_str(&file_hdr);
            for line in &f.lines {
                let prefix = match line.kind {
                    DiffLineKind::Hunk => "",
                    DiffLineKind::Add => "+",
                    DiffLineKind::Del => "-",
                    DiffLineKind::Context => " ",
                };
                let needed = prefix.len() + line.text.len() + 1;
                if body.len() + needed > max_bytes {
                    body_truncated = true;
                    break 'files;
                }
                body.push_str(prefix);
                body.push_str(&line.text);
                body.push('\n');
            }
        }
        if body_truncated {
            body.push_str("...[truncated]");
        }
    }
    let truncated = diff.truncated || body_truncated;
    format!(
        "[repo={} branch={} files={} truncated={truncated}]\n{}",
        diff.repo_root,
        diff.branch,
        diff.files.len(),
        body.trim_end_matches('\n')
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use velterm_core::model::{DiffFile, DiffLine};
    use std::io::Cursor;

    #[derive(Clone, Default)]
    struct SharedBuf(Arc<Mutex<Vec<u8>>>);

    impl SharedBuf {
        fn take_lines(&self) -> Vec<Value> {
            let bytes = self.0.lock().unwrap().clone();
            let text = String::from_utf8(bytes).unwrap();
            text.lines()
                .filter(|l| !l.trim().is_empty())
                .map(|l| serde_json::from_str(l).unwrap())
                .collect()
        }
    }

    impl Write for SharedBuf {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn run_lines(input: &str) -> Vec<Value> {
        let out = SharedBuf::default();
        run_mcp_io(Cursor::new(input.as_bytes()), out.clone(), IPC_MAX_LINE_BYTES).unwrap();
        out.take_lines()
    }

    #[test]
    fn initialize_negotiates_supported_versions_and_falls_back() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"2025-06-18"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"initialize","params":{"protocolVersion":"2099-01-01"}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"initialize","params":{}}"#,
            "\n"
        );
        let resps = run_lines(input);
        assert_eq!(resps.len(), 4);
        assert_eq!(resps[0]["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(resps[1]["result"]["protocolVersion"], "2025-06-18");
        assert_eq!(resps[2]["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(resps[3]["result"]["protocolVersion"], "2024-11-05");
    }

    #[test]
    fn ping_notifications_unknown_method_and_parse_error() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"no/such_method"}"#,
            "\n",
            "not-json\n"
        );
        let resps = run_lines(input);
        assert_eq!(resps.len(), 3);
        assert_eq!(resps[0]["id"], 1);
        assert_eq!(resps[0]["result"], json!({}));
        assert_eq!(resps[1]["id"], 2);
        assert_eq!(resps[1]["error"]["code"], -32601);
        assert_eq!(resps[2]["error"]["code"], -32700);
    }

    #[test]
    fn tools_list_includes_all_new_tools_schemas_and_annotations() {
        let resps = run_lines(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#);
        assert_eq!(resps.len(), 1);
        let tools = resps[0]["result"]["tools"].as_array().unwrap();
        let names: Vec<&str> = tools
            .iter()
            .map(|t| t["name"].as_str().unwrap())
            .collect();
        for expected in [
            "list_hosts",
            "send_keys",
            "get_diff",
            "list_tools",
            "move_session",
            "archive_session",
            "focus_session",
            "rename_group",
            "list_sessions",
            "read_session",
            "wait_session",
        ] {
            assert!(names.contains(&expected), "missing tool {expected}");
        }
        // Every tool must carry MCP annotations and be handled by build_tool_plan.
        for t in tools {
            let name = t["name"].as_str().unwrap();
            if let Err((_, msg)) = build_tool_plan(name, &json!({})) {
                assert!(
                    !msg.starts_with("unknown tool:"),
                    "{name} missing from build_tool_plan"
                );
            }
            let ann = t["annotations"].as_object().unwrap();
            assert!(ann.contains_key("readOnlyHint"));
            assert!(ann.contains_key("destructiveHint"));
            assert!(ann.contains_key("idempotentHint"));
        }
        let wait = tools.iter().find(|t| t["name"] == "wait_session").unwrap();
        assert!(wait["inputSchema"]["properties"]["until"]["items"]["enum"].is_array());
        assert_eq!(wait["inputSchema"]["properties"]["timeout_s"]["maximum"], 300);
    }

    #[test]
    fn strict_param_validation_rejects_bad_types_and_unknown_tools() {
        let input = concat!(
            r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"bogus_tool","arguments":{}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"read_session","arguments":{"session_id":"s1","lines":-10}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"wait_session","arguments":{"session_id":"s1","timeout_s":"30"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"create_session","arguments":{"worktree":"yes"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"archive_session","arguments":{"session_id":"s1","archived":"true"}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"send_keys","arguments":{"session_id":"s1","keys":[]}}}"#,
            "\n",
            r#"{"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"list_sessions","arguments":{"status":"nonsense"}}}"#,
            "\n"
        );
        let resps = run_lines(input);
        assert_eq!(resps.len(), 7);
        for (i, r) in resps.iter().enumerate() {
            assert_eq!(
                r["error"]["code"], -32602,
                "case {} expected -32602, got {}",
                i + 1,
                r
            );
        }
    }

    #[test]
    fn move_session_normalizes_root_and_import_sets_exclude_imported() {
        let plan = build_tool_plan(
            "move_session",
            &json!({"session_id": "abc", "group_id": "root"}),
        )
        .unwrap();
        match plan {
            ToolPlan::Standard {
                req:
                    Request::MoveSession {
                        host_id: None,
                        session_id,
                        group_id,
                    },
                ..
            } => {
                assert_eq!(session_id, "abc");
                assert_eq!(group_id, "");
            }
            other => panic!("unexpected plan: {other:?}"),
        }

        let imp = build_tool_plan(
            "import_sessions",
            &json!({"host": "linux-box", "tool": "claude", "limit": 9999, "group": "work", "launch": true}),
        )
        .unwrap();
        match imp {
            ToolPlan::ImportSessions {
                host_id,
                tool,
                limit,
                ids,
                group_id,
                launch,
            } => {
                assert_eq!(host_id.as_deref(), Some("linux-box"));
                assert_eq!(tool.as_deref(), Some("claude"));
                assert_eq!(limit, 200);
                assert!(ids.is_empty());
                assert_eq!(group_id.as_deref(), Some("work"));
                assert!(launch);
                assert!(matches!(
                    import_discover_request(host_id.clone(), tool.clone(), limit, &ids),
                    Request::DiscoverExternal {
                        host_id: Some(ref h),
                        limit: 200,
                        exclude_imported: true,
                        ..
                    } if h == "linux-box"
                ));
                assert!(matches!(
                    import_discover_request(host_id, tool, 5, &["ext-1".to_owned()]),
                    Request::DiscoverExternal {
                        limit: 200,
                        exclude_imported: false,
                        ..
                    }
                ));
            }
            other => panic!("unexpected plan: {other:?}"),
        }
    }

    #[test]
    fn bounded_line_reader_rejects_oversized_lines_and_recovers() {
        let input = format!("{}\n{{\"jsonrpc\":\"2.0\",\"id\":9,\"method\":\"ping\"}}\n", "x".repeat(128));
        let out = SharedBuf::default();
        run_mcp_io(Cursor::new(input.as_bytes()), out.clone(), 64).unwrap();
        let resps = out.take_lines();
        assert_eq!(resps.len(), 2);
        assert_eq!(resps[0]["error"]["code"], -32600);
        assert_eq!(resps[1]["id"], 9);
        assert_eq!(resps[1]["result"], json!({}));
    }

    #[test]
    fn format_pane_output_truncates_utf8_safely_keeping_tail() {
        let content = "αβγδεζηθικλμνξοπ";
        let out = format_pane_output("s1", SessionStatus::Working, content, 7);
        assert!(out.starts_with("[session=s1 status=working truncated=true]\n"));
        let body = out.split_once('\n').unwrap().1;
        assert!(body.len() <= 7);
        assert!(content.ends_with(body));
        assert!(!body.is_empty());

        let full = format_pane_output("s1", SessionStatus::Idle, "hello", 100);
        assert_eq!(full, "[session=s1 status=idle truncated=false]\nhello");
    }

    #[test]
    fn format_diff_output_marks_truncation_from_daemon_or_max_bytes() {
        let diff = SessionDiff {
            session_id: "s1".into(),
            repo_root: "/tmp/repo".into(),
            branch: "main".into(),
            files: vec![DiffFile {
                path: "src/lib.rs".into(),
                status: "M".into(),
                additions: 1,
                deletions: 0,
                lines: vec![
                    DiffLine {
                        kind: DiffLineKind::Hunk,
                        old_line: None,
                        new_line: None,
                        text: "@@ -1,1 +1,2 @@".into(),
                    },
                    DiffLine {
                        kind: DiffLineKind::Add,
                        old_line: None,
                        new_line: Some(2),
                        text: "pub fn added() {}".into(),
                    },
                ],
            }],
            truncated: true,
            host_id: String::new(),
        };
        let full = format_diff_output(&diff, 4096);
        assert!(full.contains("truncated=true"));
        assert!(full.contains("+pub fn added() {}"));

        let small = format_diff_output(&diff, 24);
        assert!(small.contains("truncated=true"));
        assert!(small.contains("...[truncated]"));
    }
}
