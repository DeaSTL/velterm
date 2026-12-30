//! Pure-Rust ACP (Agent Client Protocol) JSON-RPC 2.0 stdio driver.
//! Drives `agy acp`, `kiro-cli acp`, `fx acp`, and any ACP-compliant agent with zero JS/Node.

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

pub struct AcpDriver;

impl HarnessDriver for AcpDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Acp
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            can_steer: false,
            can_rollback: false,
            can_fork: false,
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
            let s = AcpSession::spawn(&account, &cwd, resume.as_deref()).await?;
            Ok(Box::new(s) as Box<dyn HarnessSession>)
        })
    }
}

pub struct AcpSession {
    account_id: String,
    stdin: Arc<Mutex<ChildStdin>>,
    child: Arc<Mutex<Child>>,
    tx: broadcast::Sender<NormalizedEvent>,
    rpc_seq: AtomicU64,
    acp_session_id: Arc<Mutex<Option<String>>>,
    active_turn: Arc<Mutex<String>>,
}

impl AcpSession {
    pub async fn spawn(
        account: &IsolatedAccount,
        cwd: &Path,
        resume_native_id: Option<&str>,
    ) -> Result<Self> {
        let mut cmd = Command::new(&account.descriptor.binary);
        cmd.current_dir(cwd)
            .arg("acp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        account.apply_to_tokio_command(&mut cmd);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn ACP binary {} acp", account.descriptor.binary))?;
        let stdin = child.stdin.take().context("acp child missing stdin")?;
        let stdout = child.stdout.take().context("acp child missing stdout")?;

        let (tx, _) = broadcast::channel(512);
        let acp_session_id = Arc::new(Mutex::new(resume_native_id.map(str::to_owned)));
        let active_turn = Arc::new(Mutex::new(next_id("turn")));

        let reader_tx = tx.clone();
        let reader_sid = Arc::clone(&acp_session_id);
        let reader_turn = Arc::clone(&active_turn);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let item_id = next_id("acp");
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                // Capture sessionId returned from session/new
                if let Some(sid) = val.pointer("/result/sessionId").and_then(Value::as_str) {
                    *reader_sid.lock().await = Some(sid.to_owned());
                    let _ = reader_tx.send(NormalizedEvent::SessionReady {
                        native_session_id: sid.to_owned(),
                    });
                    continue;
                }
                let turn_id = reader_turn.lock().await.clone();
                if let Some(method) = val.get("method").and_then(Value::as_str) {
                    handle_acp_method(method, &val, &turn_id, &item_id, &reader_tx);
                } else if val.get("result").is_some()
                    && val.pointer("/result/stopReason").is_some()
                {
                    let _ = reader_tx.send(NormalizedEvent::TurnCompleted {
                        turn_id,
                        outcome: TurnOutcome::Completed,
                        error: None,
                    });
                } else if let Some(err) = val.get("error") {
                    let msg = err
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("ACP error")
                        .to_owned();
                    let _ = reader_tx.send(NormalizedEvent::TurnCompleted {
                        turn_id,
                        outcome: TurnOutcome::Failed,
                        error: Some(msg),
                    });
                }
            }
        });

        let session = Self {
            account_id: account.descriptor.account_id.clone(),
            stdin: Arc::new(Mutex::new(stdin)),
            child: Arc::new(Mutex::new(child)),
            tx,
            rpc_seq: AtomicU64::new(1),
            acp_session_id,
            active_turn,
        };

        // ACP JSON-RPC 2.0 handshake: initialize + session/new
        session
            .send_rpc(
                "initialize",
                json!({
                    "protocolVersion": 1,
                    "clientInfo": { "name": "velterm-v2", "version": "0.1.0" },
                    "clientCapabilities": {}
                }),
            )
            .await?;

        if resume_native_id.is_none() {
            session
                .send_rpc(
                    "session/new",
                    json!({
                        "cwd": cwd.to_string_lossy(),
                        "mcpServers": []
                    }),
                )
                .await?;
        }

        Ok(session)
    }

    async fn send_rpc(&self, method: &str, params: Value) -> Result<u64> {
        let id = self.rpc_seq.fetch_add(1, Ordering::Relaxed);
        let msg = json!({
            "jsonrpc": "2.0",
            "id": id,
            "method": method,
            "params": params
        });
        let mut line = serde_json::to_string(&msg)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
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

fn handle_acp_method(
    method: &str,
    val: &Value,
    turn_id: &str,
    default_item_id: &str,
    tx: &broadcast::Sender<NormalizedEvent>,
) {
    let params = val.get("params").unwrap_or(val);
    match method {
        "session/update" => {
            let update = params.get("update").unwrap_or(params);
            let kind = update
                .get("sessionUpdate")
                .or_else(|| update.get("type"))
                .and_then(Value::as_str)
                .unwrap_or("");
            match kind {
                "agent_message_chunk" | "agent_message" => {
                    if let Some(text) = update
                        .pointer("/content/text")
                        .or_else(|| update.get("text"))
                        .and_then(Value::as_str)
                    {
                        let _ = tx.send(NormalizedEvent::TextDelta {
                            turn_id: turn_id.to_owned(),
                            item_id: default_item_id.to_owned(),
                            chunk: text.to_owned(),
                        });
                    }
                }
                "agent_thought_chunk" | "agent_thought" => {
                    if let Some(text) = update
                        .pointer("/content/text")
                        .or_else(|| update.get("text"))
                        .and_then(Value::as_str)
                    {
                        let _ = tx.send(NormalizedEvent::ThinkingDelta {
                            turn_id: turn_id.to_owned(),
                            item_id: default_item_id.to_owned(),
                            chunk: text.to_owned(),
                        });
                    }
                }
                "tool_call" | "tool_call_update" => {
                    let id = update
                        .get("toolCallId")
                        .and_then(Value::as_str)
                        .unwrap_or(default_item_id)
                        .to_owned();
                    let title = update
                        .get("title")
                        .and_then(Value::as_str)
                        .unwrap_or("Tool")
                        .to_owned();
                    let status = match update.get("status").and_then(Value::as_str) {
                        Some("completed") => ToolStatus::Completed,
                        Some("failed") => ToolStatus::Failed,
                        _ => ToolStatus::Running,
                    };
                    let _ = tx.send(NormalizedEvent::ToolCall {
                        turn_id: turn_id.to_owned(),
                        item_id: id,
                        name: "ACP Tool".to_owned(),
                        target: title,
                        input: update.clone(),
                        status,
                        duration_ms: None,
                    });
                }
                "usage_update" | "turn_usage" => {
                    let u = update.get("usage").unwrap_or(update);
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
                        .get("cachedReadTokens")
                        .or_else(|| u.get("cached_tokens"))
                        .and_then(Value::as_u64)
                        .unwrap_or(0);
                    let cost_usd = u
                        .get("costUsd")
                        .or_else(|| u.get("cost_usd"))
                        .or_else(|| u.get("cost"))
                        .and_then(Value::as_f64)
                        .filter(|&c| c > 0.0);
                    if input > 0 || output > 0 || cost_usd.is_some() {
                        let _ = tx.send(NormalizedEvent::UsageUpdated {
                            input_tokens: input,
                            output_tokens: output,
                            cached_tokens: cached,
                            cost_usd,
                        });
                    }
                }
                _ => {}
            }
        }
        "session/request_permission" => {
            let req_id = val
                .get("id")
                .map(|v| v.to_string())
                .unwrap_or_else(|| next_id("acp_req"));
            let title = params
                .pointer("/toolCall/title")
                .and_then(Value::as_str)
                .unwrap_or("ACP permission request")
                .to_owned();
            let _ = tx.send(NormalizedEvent::ApprovalRequested {
                req_id,
                kind: ApprovalKind::Permission,
                summary: "ACP agent requested permission".to_owned(),
                command_or_detail: title,
            });
        }
        _ => {}
    }
}

impl HarnessSession for AcpSession {
    fn capabilities(&self) -> DriverCapabilities {
        AcpDriver.capabilities()
    }

    fn subscribe(&self) -> broadcast::Receiver<NormalizedEvent> {
        self.tx.subscribe()
    }

    fn start_turn(&self, req: TurnRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let turn_id = next_id("turn");
            *self.active_turn.lock().await = turn_id.clone();
            let sid = self
                .acp_session_id
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| "default".to_owned());

            if let Some(ref model) = req.model {
                let _ = self
                    .send_rpc(
                        "session/set_model",
                        json!({
                            "sessionId": sid,
                            "modelId": model,
                        }),
                    )
                    .await;
            }

            let _ = self.tx.send(NormalizedEvent::TurnStarted {
                turn_id: turn_id.clone(),
                model: req.model,
                account_id: self.account_id.clone(),
            });

            self.send_rpc(
                "session/prompt",
                json!({
                    "sessionId": sid,
                    "prompt": [{ "type": "text", "text": req.prompt }]
                }),
            )
            .await?;
            Ok(turn_id)
        })
    }

    fn steer_turn(&self, turn_id: &str, text: String) -> BoxFuture<'_, Result<()>> {
        let tid = turn_id.to_owned();
        Box::pin(async move {
            self.interrupt_turn(&tid).await?;
            let _ = self
                .start_turn(TurnRequest {
                    prompt: text,
                    model: None,
                    permission_mode: crate::PermissionMode::Ask,
                })
                .await?;
            Ok(())
        })
    }

    fn interrupt_turn(&self, _turn_id: &str) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            let sid = self
                .acp_session_id
                .lock()
                .await
                .clone()
                .unwrap_or_else(|| "default".to_owned());
            let _ = self
                .send_rpc("session/cancel", json!({ "sessionId": sid }))
                .await?;
            Ok(())
        })
    }

    fn respond_request(&self, req_id: &str, reply: RuntimeReply) -> BoxFuture<'_, Result<()>> {
        let id_val = serde_json::from_str::<Value>(req_id).unwrap_or_else(|_| json!(req_id));
        Box::pin(async move {
            let outcome = match reply {
                RuntimeReply::ApproveOnce => json!({ "outcome": "selected", "optionId": "allow_once" }),
                RuntimeReply::ApproveSession => json!({ "outcome": "selected", "optionId": "allow_always" }),
                RuntimeReply::Deny { .. } => json!({ "outcome": "cancelled" }),
                RuntimeReply::Answer { text } => json!({ "outcome": "selected", "text": text }),
            };
            self.send_raw(&json!({
                "jsonrpc": "2.0",
                "id": id_val,
                "result": { "outcome": outcome }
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
