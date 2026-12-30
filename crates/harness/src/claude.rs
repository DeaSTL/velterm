//! Pure-Rust native Claude Code SDK driver speaking bidirectional NDJSON over stdio
//! (`claude --input-format stream-json --output-format stream-json --verbose --include-partial-messages`).

use crate::accounts::IsolatedAccount;
use crate::{
    ApprovalKind, BoxFuture, DriverCapabilities, DriverKind, HarnessDriver, HarnessSession,
    NormalizedEvent, PermissionMode, RuntimeReply, ToolStatus, TurnOutcome, TurnRequest, next_id,
};
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::path::Path;
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::process::{Child, ChildStdin, Command};
use tokio::sync::{Mutex, broadcast};

pub struct ClaudeDriver;

impl HarnessDriver for ClaudeDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::Claude
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            can_steer: true,
            can_rollback: true,
            can_fork: true,
            streams_cmd_output: false,
            supports_approvals: true,
            supports_usage: true,
            multiplexes_threads: false,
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
            let session = ClaudeSession::spawn(&account, &cwd, resume.as_deref()).await?;
            Ok(Box::new(session) as Box<dyn HarnessSession>)
        })
    }
}

pub struct ClaudeSession {
    account_id: String,
    stdin: Arc<Mutex<ChildStdin>>,
    child: Arc<Mutex<Child>>,
    tx: broadcast::Sender<NormalizedEvent>,
    active_turn: Arc<Mutex<String>>,
}

impl ClaudeSession {
    pub async fn spawn(
        account: &IsolatedAccount,
        cwd: &Path,
        resume_native_id: Option<&str>,
    ) -> Result<Self> {
        let mut cmd = Command::new(&account.descriptor.binary);
        cmd.current_dir(cwd)
            .args([
                "--print",
                "--input-format",
                "stream-json",
                "--output-format",
                "stream-json",
                "--verbose",
                "--include-partial-messages",
                "--permission-prompt-tool",
                "stdio",
            ])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true);

        if let Some(sid) = resume_native_id {
            cmd.args(["--resume", sid]);
        }
        account.apply_to_tokio_command(&mut cmd);

        let mut child = cmd
            .spawn()
            .with_context(|| format!("spawn claude binary {}", account.descriptor.binary))?;
        let stdin = child
            .stdin
            .take()
            .context("claude child missing piped stdin")?;
        let stdout = child
            .stdout
            .take()
            .context("claude child missing piped stdout")?;

        let (tx, _) = broadcast::channel(512);
        let active_turn = Arc::new(Mutex::new(next_id("turn")));

        let reader_tx = tx.clone();
        let reader_turn = Arc::clone(&active_turn);
        tokio::spawn(async move {
            let mut lines = BufReader::new(stdout).lines();
            let item_id = next_id("msg");
            while let Ok(Some(line)) = lines.next_line().await {
                let trimmed = line.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let Ok(val) = serde_json::from_str::<Value>(trimmed) else {
                    continue;
                };
                let turn_id = reader_turn.lock().await.clone();
                handle_claude_frame(&val, &turn_id, &item_id, &reader_tx);
            }
        });

        Ok(Self {
            account_id: account.descriptor.account_id.clone(),
            stdin: Arc::new(Mutex::new(stdin)),
            child: Arc::new(Mutex::new(child)),
            tx,
            active_turn,
        })
    }

    async fn write_json_line(&self, value: &Value) -> Result<()> {
        let mut line = serde_json::to_string(value)?;
        line.push('\n');
        let mut stdin = self.stdin.lock().await;
        stdin.write_all(line.as_bytes()).await?;
        stdin.flush().await?;
        Ok(())
    }
}

fn handle_claude_frame(
    val: &Value,
    turn_id: &str,
    default_item_id: &str,
    tx: &broadcast::Sender<NormalizedEvent>,
) {
    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
    match kind {
        "system" => {
            if let Some(sid) = val.get("session_id").and_then(Value::as_str) {
                let _ = tx.send(NormalizedEvent::SessionReady {
                    native_session_id: sid.to_owned(),
                });
            }
        }
        "stream_event" => {
            if let Some(ev) = val.get("event") {
                let ev_type = ev.get("type").and_then(Value::as_str).unwrap_or("");
                if ev_type == "content_block_delta"
                    && let Some(delta) = ev.get("delta")
                {
                    match delta.get("type").and_then(Value::as_str).unwrap_or("") {
                        "text_delta" => {
                            if let Some(chunk) = delta.get("text").and_then(Value::as_str) {
                                let _ = tx.send(NormalizedEvent::TextDelta {
                                    turn_id: turn_id.to_owned(),
                                    item_id: default_item_id.to_owned(),
                                    chunk: chunk.to_owned(),
                                });
                            }
                        }
                        "thinking_delta" => {
                            if let Some(chunk) = delta.get("thinking").and_then(Value::as_str) {
                                let _ = tx.send(NormalizedEvent::ThinkingDelta {
                                    turn_id: turn_id.to_owned(),
                                    item_id: default_item_id.to_owned(),
                                    chunk: chunk.to_owned(),
                                });
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        "assistant" => {
            if let Some(blocks) = val
                .pointer("/message/content")
                .and_then(Value::as_array)
            {
                for b in blocks {
                    if b.get("type").and_then(Value::as_str) == Some("tool_use") {
                        let id = b
                            .get("id")
                            .and_then(Value::as_str)
                            .unwrap_or(default_item_id)
                            .to_owned();
                        let name = b
                            .get("name")
                            .and_then(Value::as_str)
                            .unwrap_or("Tool")
                            .to_owned();
                        let input = b.get("input").cloned().unwrap_or(Value::Null);
                        let target = summarize_tool_target(&name, &input);
                        let _ = tx.send(NormalizedEvent::ToolCall {
                            turn_id: turn_id.to_owned(),
                            item_id: id,
                            name,
                            target,
                            input,
                            status: ToolStatus::Running,
                            duration_ms: None,
                        });
                    }
                }
            }
        }
        "control_request" => {
            let req_id = val
                .get("request_id")
                .and_then(Value::as_str)
                .unwrap_or("req")
                .to_owned();
            let req = val.get("request").unwrap_or(val);
            let tool = req
                .get("tool_name")
                .and_then(Value::as_str)
                .unwrap_or("Tool");
            let input = req.get("input").cloned().unwrap_or(Value::Null);
            let is_question = tool.eq_ignore_ascii_case("AskUserQuestion")
                || tool.eq_ignore_ascii_case("ask_user_question");
            let (approval_kind, summary, detail) = if is_question {
                let question_txt = input
                    .get("questions")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|q| q.get("question").and_then(Value::as_str))
                    .or_else(|| input.get("question").and_then(Value::as_str))
                    .unwrap_or("Claude has a question for you")
                    .to_owned();
                let opts: Vec<String> = input
                    .get("questions")
                    .and_then(Value::as_array)
                    .and_then(|arr| arr.first())
                    .and_then(|q| q.get("options").and_then(Value::as_array))
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|o| o.get("label").and_then(Value::as_str))
                            .map(str::to_owned)
                            .collect()
                    })
                    .unwrap_or_default();
                let detail = if opts.is_empty() {
                    question_txt
                } else {
                    format!("{question_txt}  [{}]", opts.join(" / "))
                };
                (
                    ApprovalKind::UserQuestion,
                    "Claude asked a question".to_owned(),
                    detail,
                )
            } else if tool.eq_ignore_ascii_case("bash") {
                (
                    ApprovalKind::ShellCommand,
                    format!("Claude requested {tool}"),
                    summarize_tool_target(tool, &input),
                )
            } else if tool.contains("Edit") || tool.contains("Write") {
                (
                    ApprovalKind::FileEdit,
                    format!("Claude requested {tool}"),
                    summarize_tool_target(tool, &input),
                )
            } else {
                (
                    ApprovalKind::Permission,
                    format!("Claude requested {tool}"),
                    summarize_tool_target(tool, &input),
                )
            };
            let _ = tx.send(NormalizedEvent::ApprovalRequested {
                req_id,
                kind: approval_kind,
                summary,
                command_or_detail: detail,
            });
        }
        "result" => {
            if let Some(usage) = val.get("usage") {
                let exact_cost = val
                    .get("total_cost_usd")
                    .or_else(|| val.get("cost_usd"))
                    .and_then(Value::as_f64);
                let _ = tx.send(NormalizedEvent::UsageUpdated {
                    input_tokens: usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0),
                    output_tokens: usage
                        .get("output_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    cached_tokens: usage
                        .get("cache_read_input_tokens")
                        .and_then(Value::as_u64)
                        .unwrap_or(0),
                    cost_usd: exact_cost,
                });
            }
            let is_err = val.get("is_error").and_then(Value::as_bool).unwrap_or(false);
            let err_msg = if is_err {
                val.get("result").and_then(Value::as_str).map(str::to_owned)
            } else {
                None
            };
            let _ = tx.send(NormalizedEvent::TurnCompleted {
                turn_id: turn_id.to_owned(),
                outcome: if is_err {
                    TurnOutcome::Failed
                } else {
                    TurnOutcome::Completed
                },
                error: err_msg,
            });
        }
        _ => {}
    }
}

pub(crate) fn summarize_tool_target(name: &str, input: &Value) -> String {
    if let Some(cmd) = input.get("command").and_then(Value::as_str) {
        return cmd.to_owned();
    }
    if let Some(path) = input
        .get("file_path")
        .or_else(|| input.get("path"))
        .and_then(Value::as_str)
    {
        return path.to_owned();
    }
    if let Some(pat) = input.get("pattern").and_then(Value::as_str) {
        return pat.to_owned();
    }
    name.to_owned()
}

impl HarnessSession for ClaudeSession {
    fn capabilities(&self) -> DriverCapabilities {
        ClaudeDriver.capabilities()
    }

    fn subscribe(&self) -> broadcast::Receiver<NormalizedEvent> {
        self.tx.subscribe()
    }

    fn start_turn(&self, req: TurnRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let turn_id = next_id("turn");
            *self.active_turn.lock().await = turn_id.clone();

            if let Some(ref model) = req.model {
                let _ = self
                    .write_json_line(&json!({
                        "type": "control_request",
                        "request_id": next_id("ctrl"),
                        "request": { "subtype": "set_model", "model": model }
                    }))
                    .await;
            }

            if req.permission_mode != PermissionMode::Ask {
                let mode_str = match req.permission_mode {
                    PermissionMode::Ask => "default",
                    PermissionMode::AutoEdit => "acceptEdits",
                    PermissionMode::FullAccess => "bypassPermissions",
                };
                let _ = self
                    .write_json_line(&json!({
                        "type": "control_request",
                        "request_id": next_id("ctrl"),
                        "request": { "subtype": "set_permission_mode", "mode": mode_str }
                    }))
                    .await;
            }

            let _ = self.tx.send(NormalizedEvent::TurnStarted {
                turn_id: turn_id.clone(),
                model: req.model.clone(),
                account_id: self.account_id.clone(),
            });

            self.write_json_line(&json!({
                "type": "user",
                "message": {
                    "role": "user",
                    "content": req.prompt,
                }
            }))
            .await?;

            Ok(turn_id)
        })
    }

    fn steer_turn(&self, _turn_id: &str, text: String) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.write_json_line(&json!({
                "type": "user",
                "message": { "role": "user", "content": text }
            }))
            .await
        })
    }

    fn interrupt_turn(&self, _turn_id: &str) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            self.write_json_line(&json!({
                "type": "control_request",
                "request_id": next_id("ctrl"),
                "request": { "subtype": "interrupt" }
            }))
            .await
        })
    }

    fn respond_request(&self, req_id: &str, reply: RuntimeReply) -> BoxFuture<'_, Result<()>> {
        let req_id = req_id.to_owned();
        Box::pin(async move {
            let response = match reply {
                RuntimeReply::ApproveOnce | RuntimeReply::ApproveSession => json!({
                    "behavior": "allow",
                    "updatedInput": {}
                }),
                RuntimeReply::Deny { reason } => json!({
                    "behavior": "deny",
                    "message": reason.unwrap_or_else(|| "Denied by operator in Velterm".to_owned())
                }),
                RuntimeReply::Answer { text } => json!({
                    "behavior": "allow",
                    "updatedInput": { "answer": text }
                }),
            };
            self.write_json_line(&json!({
                "type": "control_response",
                "response": {
                    "subtype": "success",
                    "request_id": req_id,
                    "response": response
                }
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ask_user_question_as_user_question_approval() {
        let (tx, mut rx) = broadcast::channel(8);
        let frame = json!({
            "type": "control_request",
            "request_id": "req-q1",
            "request": {
                "tool_name": "AskUserQuestion",
                "input": {
                    "questions": [{
                        "question": "Which database should we target?",
                        "options": [
                            { "label": "SQLite WAL" },
                            { "label": "Postgres" }
                        ]
                    }]
                }
            }
        });
        handle_claude_frame(&frame, "t1", "item1", &tx);
        let ev = rx.try_recv().ok();
        match ev {
            Some(NormalizedEvent::ApprovalRequested {
                req_id,
                kind,
                command_or_detail,
                ..
            }) => {
                assert_eq!(req_id, "req-q1");
                assert_eq!(kind, ApprovalKind::UserQuestion);
                assert!(command_or_detail.contains("Which database should we target?"));
                assert!(command_or_detail.contains("SQLite WAL / Postgres"));
            }
            other => panic!("expected UserQuestion approval, got {other:?}"),
        }
    }
}
