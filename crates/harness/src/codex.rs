//! Pure-Rust Codex App-Server driver (`codex app-server` JSON-RPC NDJSON over stdio).
//! Supports Shadow Home mid-thread account switching, native `turn/steer`, live command output,
//! approval RPCs, and native `account/rateLimits/read`.

use crate::accounts::IsolatedAccount;
use crate::{
    ApprovalKind, BoxFuture, DriverCapabilities, DriverKind, HarnessDriver, HarnessSession,
    NormalizedEvent, RuntimeReply, ToolStatus, TurnOutcome, TurnRequest, next_id,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, broadcast};

pub struct CodexDriver;

impl HarnessDriver for CodexDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Codex
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            can_steer: true,
            can_rollback: true,
            can_fork: true,
            streams_cmd_output: true,
            supports_approvals: true,
            supports_usage: true,
            multiplexes_threads: true,
        }
    }

    fn open_session(
        &self,
        account: &IsolatedAccount,
        cwd: &Path,
        resume_native_id: Option<&str>,
    ) -> BoxFuture<'_, Result<Box<dyn HarnessSession>>> {
        let account = account.clone();
        let cwd = cwd.to_path_buf();
        let resume = resume_native_id.map(str::to_owned);
        Box::pin(async move {
            let s = CodexSession::spawn(&account, &cwd, resume.as_deref()).await?;
            Ok(Box::new(s) as Box<dyn HarnessSession>)
        })
    }
}

pub struct CodexSession {
    account_id: String,
    stdin: Arc<Mutex<ChildStdin>>,
    child: Arc<Mutex<Child>>,
    tx: broadcast::Sender<NormalizedEvent>,
    rpc_seq: AtomicU64,
    thread_id: Arc<Mutex<Option<String>>>,
    active_turn: Arc<Mutex<String>>,
}

impl CodexSession {
    pub async fn spawn(
        account: &IsolatedAccount,
        cwd: &Path,
        resume_native_id: Option<&str>,
    ) -> Result<Self> {
        if let Some(shared) = &account.shared_dir
            && shared != &account.config_dir
        {
            crate::accounts::materialize_codex_shadow_home(shared, &account.config_dir)?;
        }

        let mut cmd = Command::new(&account.descriptor.binary);
        cmd.current_dir(cwd)
            .arg("app-server")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        account.apply_to_tokio_command(&mut cmd);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn codex app-server ({})", account.descriptor.binary))?;
        let stdin = child.stdin.take().context("codex child missing stdin")?;
        let stdout = child.stdout.take().context("codex child missing stdout")?;

        let (tx, _) = broadcast::channel(512);
        let thread_id = Arc::new(Mutex::new(resume_native_id.map(str::to_owned)));
        let active_turn = Arc::new(Mutex::new(next_id("turn")));

        let reader_tx = tx.clone();
        let reader_tid = Arc::clone(&thread_id);
        let reader_turn = Arc::clone(&active_turn);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let item_id = next_id("cdx");
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                if let Some(tid) = val
                    .pointer("/result/thread/id")
                    .or_else(|| val.pointer("/result/threadId"))
                    .and_then(Value::as_str)
                {
                    *reader_tid.lock().await = Some(tid.to_owned());
                    let _ = reader_tx.send(NormalizedEvent::SessionReady {
                        native_session_id: tid.to_owned(),
                    });
                }
                if let Some(method) = val.get("method").and_then(Value::as_str) {
                    let turn_id = reader_turn.lock().await.clone();
                    handle_codex_notification(method, &val, &turn_id, &item_id, &reader_tx);
                }
            }
        });

        let session = Self {
            account_id: account.descriptor.account_id.clone(),
            stdin: Arc::new(Mutex::new(stdin)),
            child: Arc::new(Mutex::new(child)),
            tx,
            rpc_seq: AtomicU64::new(1),
            thread_id,
            active_turn,
        };

        // Codex app-server handshake: initialize + initialized notification + thread/start|resume
        session
            .send_rpc(
                "initialize",
                json!({
                    "clientInfo": { "name": "velterm-v2", "version": "0.1.0" }
                }),
            )
            .await?;
        session
            .send_raw(&json!({ "jsonrpc": "2.0", "method": "initialized", "params": {} }))
            .await?;

        if let Some(tid) = resume_native_id {
            session
                .send_rpc("thread/resume", json!({ "threadId": tid }))
                .await?;
        } else {
            session
                .send_rpc("thread/start", json!({ "cwd": cwd.to_string_lossy() }))
                .await?;
        }

        Ok(session)
    }

    async fn send_rpc(&self, method: &str, params: Value) -> Result<u64> {
        let id = self.rpc_seq.fetch_add(1, Ordering::Relaxed);
        self.send_raw(&json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        }))
        .await?;
        Ok(id)
    }

    async fn send_raw(&self, msg: &Value) -> Result<()> {
        let mut line = serde_json::to_string(msg)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }
}

fn handle_codex_notification(
    method: &str,
    val: &Value,
    turn_id: &str,
    default_item_id: &str,
    tx: &broadcast::Sender<NormalizedEvent>,
) {
    let params = val.get("params").unwrap_or(val);
    match method {
        "item/agentMessage/delta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let _ = tx.send(NormalizedEvent::TextDelta {
                    turn_id: turn_id.to_owned(),
                    item_id: params
                        .get("itemId")
                        .and_then(Value::as_str)
                        .unwrap_or(default_item_id)
                        .to_owned(),
                    chunk: delta.to_owned(),
                });
            }
        }
        "item/reasoning/textDelta" | "item/reasoning/summaryTextDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let _ = tx.send(NormalizedEvent::ThinkingDelta {
                    turn_id: turn_id.to_owned(),
                    item_id: default_item_id.to_owned(),
                    chunk: delta.to_owned(),
                });
            }
        }
        "item/commandExecution/outputDelta" => {
            if let Some(delta) = params.get("delta").and_then(Value::as_str) {
                let _ = tx.send(NormalizedEvent::CmdOutputDelta {
                    item_id: params
                        .get("itemId")
                        .and_then(Value::as_str)
                        .unwrap_or(default_item_id)
                        .to_owned(),
                    chunk: delta.to_owned(),
                });
            }
        }
        "item/started" | "item/completed" => {
            let item = params.get("item").unwrap_or(params);
            let id = item
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or(default_item_id)
                .to_owned();
            let kind = item
                .get("type")
                .and_then(Value::as_str)
                .unwrap_or("Tool")
                .to_owned();
            if kind != "agentMessage" && kind != "reasoning" {
                let target = item
                    .get("command")
                    .or_else(|| item.get("path"))
                    .and_then(Value::as_str)
                    .unwrap_or(&kind)
                    .to_owned();
                let _ = tx.send(NormalizedEvent::ToolCall {
                    turn_id: turn_id.to_owned(),
                    item_id: id,
                    name: kind,
                    target,
                    input: item.clone(),
                    status: if method == "item/completed" {
                        ToolStatus::Completed
                    } else {
                        ToolStatus::Running
                    },
                    duration_ms: None,
                });
            }
        }
        "item/commandExecution/requestApproval"
        | "item/fileChange/requestApproval"
        | "item/permissions/requestApproval" => {
            let req_id = val
                .get("id")
                .map(|v| v.to_string())
                .unwrap_or_else(|| next_id("cdx_req"));
            let kind = if method.contains("command") {
                ApprovalKind::ShellCommand
            } else if method.contains("fileChange") {
                ApprovalKind::FileEdit
            } else {
                ApprovalKind::Permission
            };
            let detail = params
                .get("command")
                .or_else(|| params.get("reason"))
                .and_then(Value::as_str)
                .unwrap_or(method)
                .to_owned();
            let _ = tx.send(NormalizedEvent::ApprovalRequested {
                req_id,
                kind,
                summary: "Codex requested approval".to_owned(),
                command_or_detail: detail,
            });
        }
        "thread/tokenUsage/updated" => {
            let u = params.get("tokenUsage").or_else(|| params.get("usage")).unwrap_or(params);
            let last = u.get("last").unwrap_or(u);
            let input = last
                .get("inputTokens")
                .or_else(|| last.get("input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let output = last
                .get("outputTokens")
                .or_else(|| last.get("output_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            let cached = last
                .get("cachedInputTokens")
                .or_else(|| last.get("cached_input_tokens"))
                .and_then(Value::as_u64)
                .unwrap_or(0);
            if input > 0 || output > 0 {
                let _ = tx.send(NormalizedEvent::UsageUpdated {
                    input_tokens: input,
                    output_tokens: output,
                    cached_tokens: cached,
                    cost_usd: None,
                });
            }
        }
        "turn/completed" => {
            if let Some(u) = params.pointer("/turn/usage").or_else(|| params.get("usage")) {
                let input = u
                    .get("inputTokens")
                    .or_else(|| u.get("input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let output = u
                    .get("outputTokens")
                    .or_else(|| u.get("output_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                let cached = u
                    .get("cachedInputTokens")
                    .or_else(|| u.get("cached_input_tokens"))
                    .and_then(Value::as_u64)
                    .unwrap_or(0);
                if input > 0 || output > 0 {
                    let _ = tx.send(NormalizedEvent::UsageUpdated {
                        input_tokens: input,
                        output_tokens: output,
                        cached_tokens: cached,
                        cost_usd: None,
                    });
                }
            }
            let status = params
                .pointer("/turn/status")
                .and_then(Value::as_str)
                .unwrap_or("completed");
            let outcome = match status {
                "interrupted" => TurnOutcome::Interrupted,
                "failed" => TurnOutcome::Failed,
                _ => TurnOutcome::Completed,
            };
            let _ = tx.send(NormalizedEvent::TurnCompleted {
                turn_id: turn_id.to_owned(),
                outcome,
                error: None,
            });
        }
        _ => {}
    }
}

impl HarnessSession for CodexSession {
    fn capabilities(&self) -> DriverCapabilities {
        CodexDriver.capabilities()
    }

    fn subscribe(&self) -> broadcast::Receiver<NormalizedEvent> {
        self.tx.subscribe()
    }

    fn start_turn(&self, req: TurnRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let turn_id = next_id("turn");
            *self.active_turn.lock().await = turn_id.clone();
            let tid = self
                .thread_id
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| "default".to_owned());

            let _ = self.tx.send(NormalizedEvent::TurnStarted {
                turn_id: turn_id.clone(),
                model: req.model.clone(),
                account_id: self.account_id.clone(),
            });

            self.send_rpc(
                "turn/start",
                json!({
                    "threadId": tid,
                    "input": [{ "type": "text", "text": req.prompt }],
                    "model": req.model,
                }),
            )
            .await?;
            Ok(turn_id)
        })
    }

    fn steer_turn(&self, turn_id: &str, text: String) -> BoxFuture<'_, Result<()>> {
        let turn_id = turn_id.to_owned();
        Box::pin(async move {
            let tid = self
                .thread_id
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            let _ = self
                .send_rpc(
                    "turn/steer",
                    json!({
                        "threadId": tid,
                        "turnId": turn_id,
                        "input": [{ "type": "text", "text": text }]
                    }),
                )
                .await?;
            Ok(())
        })
    }

    fn interrupt_turn(&self, turn_id: &str) -> BoxFuture<'_, Result<()>> {
        let turn_id = turn_id.to_owned();
        Box::pin(async move {
            let tid = self
                .thread_id
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            let _ = self
                .send_rpc(
                    "turn/interrupt",
                    json!({ "threadId": tid, "turnId": turn_id }),
                )
                .await?;
            Ok(())
        })
    }

    fn respond_request(&self, req_id: &str, reply: RuntimeReply) -> BoxFuture<'_, Result<()>> {
        let id_val = serde_json::from_str::<Value>(req_id).unwrap_or_else(|_| json!(req_id));
        Box::pin(async move {
            let decision = match reply {
                RuntimeReply::ApproveOnce | RuntimeReply::Answer { .. } => "accept",
                RuntimeReply::ApproveSession => "acceptForSession",
                RuntimeReply::Deny { .. } => "decline",
            };
            self.send_raw(&json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": { "decision": decision }
            }))
            .await
        })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let mut child = self.child.lock().await;
            let _ = child.kill().await;
            Ok(())
        })
    }
}
