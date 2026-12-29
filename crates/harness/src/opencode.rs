//! Pure-Rust OpenCode driver (`opencode run --format json`).

use crate::accounts::IsolatedAccount;
use crate::{
    BoxFuture, DriverCapabilities, DriverKind, HarnessDriver, HarnessSession, NormalizedEvent,
    RuntimeReply, ToolStatus, TurnOutcome, TurnRequest, next_id,
};
use anyhow::{Context, Result};
use serde_json::Value;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, BufReader};
use tokio::process::{Child, Command};
use tokio::sync::{Mutex, broadcast};

pub struct OpenCodeDriver;

impl HarnessDriver for OpenCodeDriver {
    fn kind(&self) -> DriverKind {
        DriverKind::OpenCode
    }

    fn capabilities(&self) -> DriverCapabilities {
        DriverCapabilities {
            can_steer: false,
            can_rollback: false,
            can_fork: false,
            streams_cmd_output: true,
            supports_approvals: false,
            supports_usage: false,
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
            let (tx, _) = broadcast::channel(512);
            Ok(Box::new(OpenCodeSession {
                account,
                cwd,
                native_session_id: Arc::new(Mutex::new(resume)),
                active_child: Arc::new(Mutex::new(None)),
                tx,
            }) as Box<dyn HarnessSession>)
        })
    }
}

pub struct OpenCodeSession {
    account: IsolatedAccount,
    cwd: PathBuf,
    native_session_id: Arc<Mutex<Option<String>>>,
    active_child: Arc<Mutex<Option<Child>>>,
    tx: broadcast::Sender<NormalizedEvent>,
}

impl HarnessSession for OpenCodeSession {
    fn capabilities(&self) -> DriverCapabilities {
        OpenCodeDriver.capabilities()
    }

    fn subscribe(&self) -> broadcast::Receiver<NormalizedEvent> {
        self.tx.subscribe()
    }

    fn start_turn(&self, req: TurnRequest) -> BoxFuture<'_, Result<String>> {
        Box::pin(async move {
            let turn_id = next_id("turn");
            let mut cmd = Command::new(&self.account.descriptor.binary);
            cmd.current_dir(&self.cwd)
                .args(["run", "--format", "json"])
                .stdout(Stdio::piped())
                .stderr(Stdio::null())
                .stdin(Stdio::null())
                .kill_on_drop(true);
            if let Some(sid) = self.native_session_id.lock().await.clone() {
                cmd.args(["--session", &sid]);
            }
            if let Some(ref model) = req.model {
                cmd.args(["--model", model]);
            }
            cmd.arg(&req.prompt);
            self.account.apply_to_tokio_command(&mut cmd);

            let mut child = cmd
                .spawn()
                .with_context(|| format!("spawn opencode ({})", self.account.descriptor.binary))?;
            let stdout = child.stdout.take().context("opencode missing stdout")?;
            *self.active_child.lock().await = Some(child);

            let _ = self.tx.send(NormalizedEvent::TurnStarted {
                turn_id: turn_id.clone(),
                model: req.model,
                account_id: self.account.descriptor.account_id.clone(),
            });

            let tx = self.tx.clone();
            let tid = turn_id.clone();
            let sid_store = Arc::clone(&self.native_session_id);
            tokio::spawn(async move {
                let mut lines = BufReader::new(stdout).lines();
                let item_id = next_id("oc");
                while let Ok(Some(line)) = lines.next_line().await {
                    let Ok(val) = serde_json::from_str::<Value>(line.trim()) else {
                        continue;
                    };
                    if let Some(sid) = val.get("sessionID").and_then(Value::as_str) {
                        *sid_store.lock().await = Some(sid.to_owned());
                    }
                    let kind = val.get("type").and_then(Value::as_str).unwrap_or("");
                    match kind {
                        "text" => {
                            if let Some(text) =
                                val.pointer("/part/text").and_then(Value::as_str)
                            {
                                let _ = tx.send(NormalizedEvent::TextDelta {
                                    turn_id: tid.clone(),
                                    item_id: item_id.clone(),
                                    chunk: text.to_owned(),
                                });
                            }
                        }
                        "tool_use" => {
                            let name = val
                                .pointer("/part/tool")
                                .and_then(Value::as_str)
                                .unwrap_or("Tool")
                                .to_owned();
                            let _ = tx.send(NormalizedEvent::ToolCall {
                                turn_id: tid.clone(),
                                item_id: next_id("tool"),
                                name: name.clone(),
                                target: name,
                                input: val.clone(),
                                status: ToolStatus::Completed,
                                duration_ms: None,
                            });
                        }
                        _ => {}
                    }
                }
                let _ = tx.send(NormalizedEvent::TurnCompleted {
                    turn_id: tid,
                    outcome: TurnOutcome::Completed,
                    error: None,
                });
            });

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
            if let Some(mut c) = self.active_child.lock().await.take() {
                let _ = c.kill().await;
            }
            Ok(())
        })
    }

    fn respond_request(&self, _req_id: &str, _reply: RuntimeReply) -> BoxFuture<'_, Result<()>> {
        Box::pin(async { Ok(()) })
    }

    fn shutdown(&self) -> BoxFuture<'_, Result<()>> {
        Box::pin(async move {
            if let Some(mut c) = self.active_child.lock().await.take() {
                let _ = c.kill().await;
            }
            Ok(())
        })
    }
}
