//! Token-efficient AI session naming using a throwaway headless CLI invocation.
//!
//! Instead of summarizing an entire multi-megabyte transcript, each session is compressed
//! in Rust into a fixed-budget JSON digest (~200-300 tokens max):
//! - **Claude Code**: head 64 KiB + tail 96 KiB of `~/.claude/projects/<slug>/<uuid>.jsonl`,
//!   keeping only the first 1-2 user prompts, last 2-3 user prompts, up to 5 touched file
//!   basenames, and any existing `customTitle`/`aiTitle`.
//! - **Antigravity (`agy`)**: tail 2 MiB of `~/.gemini/antigravity-cli/history.jsonl` filtered
//!   by `conversationId`, keeping first 2 + last 3 user prompts.
//! - **Fallback (all other tools or empty transcripts)**: cleaned head + tail slice of the
//!   session's live PTY scrollback (ANSI, box-drawing, and spinner lines stripped).
//!
//! Multiple sessions are batched into a single throwaway CLI call (`claude -p --no-session-persistence`,
//! `agy -p`, or `gemini -p`) with tool definitions and workspace context stripped so fixed prompt
//! overhead is paid once.

use crate::media::claude::find_transcript;
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio::process::Command as TokioCommand;
use velterm_core::config::AiRenameConfig;
use velterm_core::model::{basename, home_dir};
use velterm_core::status::strip_ansi;
use velterm_core::tools::{is_binary_on_path, normalize_tool_id};

const CLAUDE_HEAD_BYTES: usize = 64 * 1024;
const CLAUDE_TAIL_BYTES: usize = 96 * 1024;
const AGY_HISTORY_TAIL_BYTES: usize = 2 * 1024 * 1024;

const MAX_FIRST_PROMPTS: usize = 2;
const MAX_RECENT_PROMPTS: usize = 3;
const MAX_FIRST_PROMPT_CHARS: usize = 240;
const MAX_RECENT_PROMPT_CHARS: usize = 200;
const MAX_FILES: usize = 5;
const MAX_SUMMARY_CHARS: usize = 160;
const MAX_PANE_EXCERPT_CHARS: usize = 800;
const MAX_TITLE_CHARS: usize = 44;
pub const MAX_BATCH_SIZE: usize = 15;
const CLI_TIMEOUT: Duration = Duration::from_secs(45);

const SYSTEM_PROMPT: &str = "\
You generate concise human-readable titles (2 to 5 words, e.g. \"Fix PTY scrollback\", \
\"Auth token refresh\", \"K8s deploy setup\") for coding agent and terminal sessions. \
Base each title on the user's goal or most recent topic pivot in the JSON input. \
Do not include tool names, quotes, markdown, or trailing punctuation. \
Return strictly valid JSON matching the schema.";

const OUTPUT_JSON_SCHEMA: &str = r#"{"type":"object","properties":{"names":{"type":"array","items":{"type":"object","properties":{"id":{"type":"string"},"name":{"type":"string"}},"required":["id","name"],"additionalProperties":false}}},"required":["names"],"additionalProperties":false}"#;

#[derive(Debug, Clone)]
pub struct SessionDigestInput {
    pub id: String,
    pub tool: String,
    pub directory: String,
    pub agent_session_id: Option<String>,
    pub worktree_branch: Option<String>,
    pub summary: String,
    pub pane_plain: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct SessionDigest {
    pub id: String,
    #[serde(skip_serializing_if = "String::is_empty")]
    pub dir: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub existing_title: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub first_prompts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub recent_prompts: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub files: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pane: Option<String>,
}

#[derive(Debug, Clone)]
pub struct PreparedDigest {
    pub digest: SessionDigest,
    pub hash: u64,
}

impl PreparedDigest {
    pub fn has_signal(&self) -> bool {
        let d = &self.digest;
        !d.first_prompts.is_empty()
            || !d.recent_prompts.is_empty()
            || !d.files.is_empty()
            || d.existing_title.is_some()
            || d.summary.is_some()
            || d.pane.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenamerCli {
    Claude,
    Agy,
    Gemini,
}

impl RenamerCli {
    pub const fn id(self) -> &'static str {
        match self {
            Self::Claude => "claude",
            Self::Agy => "agy",
            Self::Gemini => "gemini",
        }
    }

    pub fn from_tool_id(raw: &str) -> Option<Self> {
        match normalize_tool_id(raw) {
            "claude" => Some(Self::Claude),
            "agy" => Some(Self::Agy),
            "gemini" => Some(Self::Gemini),
            _ => None,
        }
    }
}

pub fn resolve_renamer_cli(cfg: &AiRenameConfig) -> Result<(RenamerCli, Option<String>)> {
    let model = cfg
        .model
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_owned);

    if let Some(raw_tool) = cfg.tool.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        let Some(cli) = RenamerCli::from_tool_id(raw_tool) else {
            bail!(
                "unsupported [ai_rename].tool `{raw_tool}` (supported: claude, agy, gemini)"
            );
        };
        if !is_binary_on_path(cli.id()) {
            bail!("configured [ai_rename].tool `{}` is not on PATH", cli.id());
        }
        return Ok((cli, model));
    }

    for cli in [RenamerCli::Claude, RenamerCli::Agy, RenamerCli::Gemini] {
        if is_binary_on_path(cli.id()) {
            return Ok((cli, model));
        }
    }

    bail!("no supported AI CLI found on PATH for AI rename (need claude, agy, or gemini)")
}

/// Extracts compact, fixed-budget digests for a slice of sessions.
/// Safe to call inside `tokio::task::spawn_blocking`.
pub fn extract_digests(inputs: &[SessionDigestInput]) -> Vec<PreparedDigest> {
    let home = home_dir();
    let needs_agy_history = inputs
        .iter()
        .any(|i| i.tool == "agy" && i.agent_session_id.as_deref().is_some_and(|s| !s.is_empty()));
    let agy_prompts = if needs_agy_history {
        load_agy_prompts(&home)
    } else {
        HashMap::new()
    };

    inputs
        .iter()
        .map(|input| extract_single_digest(input, &home, &agy_prompts))
        .collect()
}

fn extract_single_digest(
    input: &SessionDigestInput,
    home: &Path,
    agy_prompts: &HashMap<String, Vec<String>>,
) -> PreparedDigest {
    let mut digest = SessionDigest {
        id: input.id.clone(),
        dir: basename(&input.directory),
        branch: input
            .worktree_branch
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_owned),
        ..SessionDigest::default()
    };

    if input.tool == "claude"
        && let Some(uuid) = input.agent_session_id.as_deref().filter(|s| !s.is_empty())
        && let Some(path) = find_transcript(&home.join(".claude/projects"), &input.directory, uuid)
    {
        populate_from_claude_transcript(&path, &mut digest);
    } else if input.tool == "agy"
        && let Some(cid) = input.agent_session_id.as_deref().filter(|s| !s.is_empty())
        && let Some(prompts) = agy_prompts.get(cid)
    {
        populate_prompt_samples(prompts, &mut digest);
    }

    let clean_sum = clean_summary(&input.summary);
    if !clean_sum.is_empty() {
        digest.summary = Some(truncate_chars(&clean_sum, MAX_SUMMARY_CHARS));
    }

    // Only include PTY pane excerpt when no transcript prompts were found.
    if digest.first_prompts.is_empty()
        && digest.recent_prompts.is_empty()
        && let Some(raw_pane) = input.pane_plain.as_deref()
    {
        let excerpt = build_pane_excerpt(raw_pane);
        if !excerpt.is_empty() {
            digest.pane = Some(excerpt);
        }
    }

    let hash = digest_hash(&digest);
    PreparedDigest { digest, hash }
}

fn populate_from_claude_transcript(path: &Path, digest: &mut SessionDigest) {
    let Ok(mut f) = File::open(path) else {
        return;
    };
    let Ok(meta) = f.metadata() else {
        return;
    };
    let file_len = meta.len();
    if file_len == 0 {
        return;
    }

    let head_len = (file_len as usize).min(CLAUDE_HEAD_BYTES);
    let mut head_buf = vec![0u8; head_len];
    if f.read_exact(&mut head_buf).is_err() {
        return;
    }
    let head_str = String::from_utf8_lossy(&head_buf);

    let tail_str = if (file_len as usize) > CLAUDE_HEAD_BYTES {
        let start = file_len.saturating_sub(CLAUDE_TAIL_BYTES as u64);
        if f.seek(SeekFrom::Start(start)).is_ok() {
            let mut tail_buf = Vec::with_capacity(CLAUDE_TAIL_BYTES);
            if f.read_to_end(&mut tail_buf).is_ok() {
                let raw = String::from_utf8_lossy(&tail_buf).into_owned();
                if let Some(nl) = raw.find('\n') {
                    raw[nl + 1..].to_owned()
                } else {
                    String::new()
                }
            } else {
                String::new()
            }
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    populate_from_claude_chunks(&head_str, &tail_str, digest);
}

fn populate_from_claude_chunks(head: &str, tail: &str, digest: &mut SessionDigest) {
    let mut head_prompts: Vec<String> = Vec::new();
    let mut tail_prompts: Vec<String> = Vec::new();
    let mut files: Vec<String> = Vec::new();
    let mut seen_files: HashSet<String> = HashSet::new();
    let mut title_rank: u8 = 0;

    let mut scan_chunk = |chunk: &str, is_tail: bool| {
        for line in chunk.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            if v.get("isSidechain").and_then(Value::as_bool) == Some(true) {
                continue;
            }

            for (key, rank) in [
                ("summary", 1u8),
                ("agentName", 2u8),
                ("aiTitle", 3u8),
                ("customTitle", 4u8),
            ] {
                if rank >= title_rank
                    && let Some(s) = v.get(key).and_then(Value::as_str)
                {
                    let clean = clean_single_line(s);
                    if !clean.is_empty() {
                        digest.existing_title = Some(truncate_chars(&clean, 80));
                        title_rank = rank;
                    }
                }
            }

            let rec_type = v.get("type").and_then(Value::as_str);
            if rec_type == Some("user")
                && !v.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
                && let Some(msg) = v.get("message")
                && let Some(text) = extract_claude_user_text(msg)
            {
                if is_tail {
                    tail_prompts.push(text);
                } else {
                    head_prompts.push(text);
                }
            } else if rec_type == Some("assistant")
                && let Some(content) = v
                    .get("message")
                    .and_then(|m| m.get("content"))
                    .and_then(Value::as_array)
            {
                for block in content {
                    if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                        continue;
                    }
                    if let Some(inp) = block.get("input") {
                        for field in ["file_path", "path"] {
                            if let Some(p) = inp.get(field).and_then(Value::as_str) {
                                let base = basename(p.trim());
                                if !base.is_empty()
                                    && base.len() <= 48
                                    && !base.contains(' ')
                                    && seen_files.insert(base.clone())
                                {
                                    files.push(base);
                                }
                            }
                        }
                    }
                }
            }
        }
    };

    scan_chunk(head, false);
    if !tail.is_empty() {
        scan_chunk(tail, true);
    }

    // First prompts from head; recent prompts from tail (or end of head if single chunk).
    for p in head_prompts.iter().take(MAX_FIRST_PROMPTS) {
        digest
            .first_prompts
            .push(truncate_chars(p, MAX_FIRST_PROMPT_CHARS));
    }

    let tail_source = if tail_prompts.is_empty() {
        &head_prompts
    } else {
        &tail_prompts
    };
    let mut recent: Vec<String> = Vec::new();
    for p in tail_source.iter().rev() {
        let clamped = truncate_chars(p, MAX_RECENT_PROMPT_CHARS);
        if digest.first_prompts.iter().any(|fp| fp == &clamped || fp.starts_with(&clamped) || clamped.starts_with(fp)) {
            continue;
        }
        if !recent.contains(&clamped) {
            recent.push(clamped);
            if recent.len() >= MAX_RECENT_PROMPTS {
                break;
            }
        }
    }
    recent.reverse();
    digest.recent_prompts = recent;

    // Prefer the most recently touched files.
    if files.len() > MAX_FILES {
        digest.files = files[files.len() - MAX_FILES..].to_vec();
    } else {
        digest.files = files;
    }
}

fn extract_claude_user_text(msg: &Value) -> Option<String> {
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        let clean = clean_prompt_text(s);
        return (!clean.is_empty()).then_some(clean);
    }
    if let Some(arr) = content.as_array() {
        for item in arr {
            if item.get("type").and_then(Value::as_str) == Some("text")
                && let Some(t) = item.get("text").and_then(Value::as_str)
            {
                let clean = clean_prompt_text(t);
                if !clean.is_empty() {
                    return Some(clean);
                }
            }
        }
    }
    None
}

fn load_agy_prompts(home: &Path) -> HashMap<String, Vec<String>> {
    let mut map: HashMap<String, Vec<String>> = HashMap::new();
    let path = home.join(".gemini/antigravity-cli/history.jsonl");
    let Some(text) = read_tail_text(&path, AGY_HISTORY_TAIL_BYTES) else {
        return map;
    };
    for line in text.lines() {
        let trimmed = line.trim();
        if !trimmed.starts_with('{') {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
            continue;
        };
        let Some(cid) = v.get("conversationId").and_then(Value::as_str) else {
            continue;
        };
        if cid.is_empty() {
            continue;
        }
        let display = v
            .get("display")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let is_slash = v.get("type").and_then(Value::as_str) == Some("slash_command")
            || display.starts_with('/');
        if display.is_empty() || is_slash {
            continue;
        }
        let clean = clean_prompt_text(display);
        if !clean.is_empty() {
            map.entry(cid.to_owned()).or_default().push(clean);
        }
    }
    map
}

fn populate_prompt_samples(prompts: &[String], digest: &mut SessionDigest) {
    for p in prompts.iter().take(MAX_FIRST_PROMPTS) {
        digest
            .first_prompts
            .push(truncate_chars(p, MAX_FIRST_PROMPT_CHARS));
    }
    let mut recent = Vec::new();
    for p in prompts.iter().rev() {
        let clamped = truncate_chars(p, MAX_RECENT_PROMPT_CHARS);
        if digest.first_prompts.iter().any(|fp| fp == &clamped || fp.starts_with(&clamped) || clamped.starts_with(fp)) {
            continue;
        }
        if !recent.contains(&clamped) {
            recent.push(clamped);
            if recent.len() >= MAX_RECENT_PROMPTS {
                break;
            }
        }
    }
    recent.reverse();
    digest.recent_prompts = recent;
}

fn read_tail_text(path: &Path, max_bytes: usize) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let len = f.metadata().ok()?.len() as usize;
    let start = len.saturating_sub(max_bytes);
    if start > 0 {
        f.seek(SeekFrom::Start(start as u64)).ok()?;
    }
    let mut buf = Vec::with_capacity(len - start);
    f.read_to_end(&mut buf).ok()?;
    let mut s = String::from_utf8_lossy(&buf).into_owned();
    if start > 0
        && let Some(pos) = s.find('\n')
    {
        s = s[pos + 1..].to_owned();
    }
    Some(s)
}

/// Cleans PTY scrollback down to a bounded head+tail excerpt, stripping ANSI escapes,
/// box-drawing dividers, spinner frames, and consecutive duplicate lines.
pub fn build_pane_excerpt(raw: &str) -> String {
    let plain = strip_ansi(raw);
    let mut meaningful: Vec<String> = Vec::new();
    for line in plain.lines() {
        let cleaned = clean_single_line(line);
        if cleaned.len() < 3 || is_terminal_chrome(&cleaned) {
            continue;
        }
        if meaningful.last().is_some_and(|prev| prev == &cleaned) {
            continue;
        }
        meaningful.push(truncate_chars(&cleaned, 120));
    }
    if meaningful.is_empty() {
        return String::new();
    }

    let selected: Vec<&str> = if meaningful.len() <= 24 {
        meaningful.iter().map(String::as_str).collect()
    } else {
        let mut out: Vec<&str> = meaningful[..8].iter().map(String::as_str).collect();
        out.push("...");
        out.extend(
            meaningful[meaningful.len() - 16..]
                .iter()
                .map(String::as_str),
        );
        out
    };

    let joined = selected.join("\n");
    truncate_chars(&joined, MAX_PANE_EXCERPT_CHARS)
}

fn is_terminal_chrome(line: &str) -> bool {
    let has_alnum = line.chars().any(|c| c.is_alphanumeric());
    if !has_alnum {
        return true;
    }
    // Skip short prompt-only or status-hint lines.
    let low = line.to_ascii_lowercase();
    if low.starts_with("? for shortcuts")
        || low.starts_with("esc to interrupt")
        || low.starts_with("ctrl+")
        || low.starts_with("shift+tab")
    {
        return true;
    }
    // Skip lines dominated by box drawing / decoration characters.
    let total = line.chars().count();
    let deco = line
        .chars()
        .filter(|&c| {
            ('\u{2500}'..='\u{259F}').contains(&c)
                || matches!(c, '─' | '━' | '═' | '│' | '┃' | '⠋'..='⣿' | '·' | '•')
        })
        .count();
    deco * 2 >= total
}

fn clean_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_summary(raw: &str) -> String {
    let clean = clean_single_line(raw);
    if clean.len() < 4 || is_terminal_chrome(&clean) {
        return String::new();
    }
    clean
}

fn clean_prompt_text(raw: &str) -> String {
    let mut text = raw.trim();
    if text.is_empty()
        || text.starts_with("<local-command-caveat>")
        || text.starts_with("<task-notification>")
        || text.starts_with("<system-reminder>")
        || text.starts_with("<command-name>")
        || text.starts_with("<command-message>")
    {
        return String::new();
    }
    if let Some(idx) = text.find("Then do the task:") {
        text = text[idx + "Then do the task:".len()..].trim();
    } else if text.starts_with("First, run this exact shell command once")
        && let Some(pos) = text.find("\n\n")
    {
        text = text[pos + 2..].trim();
    }
    // Strip fenced code blocks to keep prompts compact and intent-focused.
    let mut out = String::with_capacity(text.len().min(512));
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            if !out.is_empty() {
                out.push(' ');
            }
            out.push_str(line.trim());
            if out.len() > 600 {
                break;
            }
        }
    }
    clean_single_line(&out)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

fn digest_hash(digest: &SessionDigest) -> u64 {
    let bytes = serde_json::to_vec(digest).unwrap_or_default();
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Runs throwaway headless CLI call(s) in batches of up to `MAX_BATCH_SIZE` and returns
/// `(session_id -> sanitized_new_title, tool_used)`.
pub async fn generate_names(
    digests: &[SessionDigest],
    cfg: &AiRenameConfig,
) -> Result<(HashMap<String, String>, String)> {
    if digests.is_empty() {
        return Ok((HashMap::new(), String::new()));
    }
    let (cli, model) = resolve_renamer_cli(cfg)?;
    let mut all_names: HashMap<String, String> = HashMap::new();

    for chunk in digests.chunks(MAX_BATCH_SIZE) {
        let allowed_ids: HashSet<&str> = chunk.iter().map(|d| d.id.as_str()).collect();
        let payload = serde_json::to_string(chunk).context("failed to serialize session digests")?;
        let raw_stdout = invoke_cli(cli, model.as_deref(), &payload).await?;
        let parsed = parse_ai_rename_response(&raw_stdout, &allowed_ids)?;
        all_names.extend(parsed);
    }

    Ok((all_names, cli.id().to_owned()))
}

async fn invoke_cli(cli: RenamerCli, model: Option<&str>, digests_json: &str) -> Result<String> {
    let user_prompt = format!(
        "Name each session below. Return JSON matching {{\"names\":[{{\"id\":\"...\",\"name\":\"...\"}}]}}.\n\nSessions:\n{digests_json}"
    );
    let combined_prompt = format!("{SYSTEM_PROMPT}\n\n{user_prompt}");

    let mut cmd = TokioCommand::new(cli.id());
    cmd.current_dir(std::env::temp_dir())
        .env_remove("CLAUDECODE")
        .env_remove("VELTERM_SESSION_ID")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());

    let write_stdin = match cli {
        RenamerCli::Claude => {
            let effective_model = model.unwrap_or("haiku");
            cmd.args([
                "-p",
                "--no-session-persistence",
                "--model",
                effective_model,
                "--tools",
                "",
                "--effort",
                "low",
                "--system-prompt",
                SYSTEM_PROMPT,
                "--output-format",
                "json",
                "--json-schema",
                OUTPUT_JSON_SCHEMA,
            ]);
            cmd.stdin(Stdio::piped());
            Some(user_prompt)
        }
        RenamerCli::Agy => {
            let effective_model = model.unwrap_or("gemini-4-hydrogen-low");
            cmd.args([
                "--effort",
                "low",
                "--disable-slash-commands",
                "--output-format",
                "json",
                "--json-schema",
                OUTPUT_JSON_SCHEMA,
                "--print-timeout",
                "40s",
                "--model",
                effective_model,
                "-p",
                &combined_prompt,
            ]);
            cmd.stdin(Stdio::null());
            None
        }
        RenamerCli::Gemini => {
            cmd.args(["-p", &combined_prompt, "-o", "json"]);
            if let Some(m) = model {
                cmd.args(["-m", m]);
            }
            cmd.stdin(Stdio::null());
            None
        }
    };

    let mut child = cmd
        .spawn()
        .with_context(|| format!("failed to launch `{}` for AI rename", cli.id()))?;

    if let Some(stdin_text) = write_stdin
        && let Some(mut stdin) = child.stdin.take()
    {
        let _ = stdin.write_all(stdin_text.as_bytes()).await;
        let _ = stdin.shutdown().await;
    }

    let output = match tokio::time::timeout(CLI_TIMEOUT, child.wait_with_output()).await {
        Ok(res) => res.with_context(|| format!("failed waiting for `{}`", cli.id()))?,
        Err(_) => {
            bail!(
                "`{}` timed out after {}s during AI rename",
                cli.id(),
                CLI_TIMEOUT.as_secs()
            );
        }
    };

    let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
    if cli == RenamerCli::Agy
        && let Some(conv_id) = extract_agy_conversation_id(&stdout)
    {
        cleanup_agy_conversation(conv_id);
    }
    if !output.status.success() {
        let stderr = clean_single_line(&String::from_utf8_lossy(&output.stderr));
        let detail = if !stderr.is_empty() {
            truncate_chars(&stderr, 200)
        } else {
            truncate_chars(&clean_single_line(&stdout), 200)
        };
        bail!(
            "`{}` exited with {}: {}",
            cli.id(),
            output.status,
            if detail.is_empty() {
                "no output".to_owned()
            } else {
                detail
            }
        );
    }

    Ok(stdout)
}

fn extract_agy_conversation_id(raw: &str) -> Option<String> {
    let val: Value = serde_json::from_str(raw.trim()).ok()?;
    let id = val.get("conversation_id").and_then(Value::as_str)?.trim();
    if !id.is_empty()
        && id.len() <= 64
        && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
    {
        Some(id.to_owned())
    } else {
        None
    }
}

fn cleanup_agy_conversation(conv_id: String) {
    tokio::spawn(async move {
        let mut cmd = TokioCommand::new("agy");
        cmd.args(["conversations", "clean", "--yes", &conv_id])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        if let Ok(mut child) = cmd.spawn() {
            let _ = tokio::time::timeout(Duration::from_secs(10), child.wait()).await;
        }
    });
}

/// Parses structured JSON output from `claude`, `agy`, or `gemini`, unwrapping CLI envelopes
/// (`structured_output`, `result`, `response`, `text`) and code fences if needed.
pub fn parse_ai_rename_response(
    raw: &str,
    allowed_ids: &HashSet<&str>,
) -> Result<HashMap<String, String>> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        bail!("AI rename CLI returned empty output");
    }

    if let Ok(val) = serde_json::from_str::<Value>(trimmed)
        && let Some(map) = extract_names_from_value(&val, allowed_ids, 0)
    {
        return Ok(map);
    }

    if let Some(val) = parse_embedded_json(trimmed)
        && let Some(map) = extract_names_from_value(&val, allowed_ids, 0)
    {
        return Ok(map);
    }

    bail!(
        "could not parse JSON names from AI rename output: {}",
        truncate_chars(&clean_single_line(trimmed), 160)
    )
}

fn extract_names_from_value(
    val: &Value,
    allowed_ids: &HashSet<&str>,
    depth: u8,
) -> Option<HashMap<String, String>> {
    if depth > 4 {
        return None;
    }

    // 1. Direct schema: {"names": [{"id": "...", "name": "..."}]} or {"names": {"id": "name"}}
    if let Some(names_val) = val.get("names") {
        if let Some(arr) = names_val.as_array() {
            let mut out = HashMap::new();
            for item in arr {
                let id = item.get("id").and_then(Value::as_str).map(str::trim);
                let name = item.get("name").and_then(Value::as_str);
                if let (Some(id), Some(name)) = (id, name)
                    && allowed_ids.contains(id)
                    && let Some(clean) = sanitize_ai_title(name)
                {
                    out.insert(id.to_owned(), clean);
                }
            }
            return Some(out);
        }
        if let Some(obj) = names_val.as_object() {
            let mut out = HashMap::new();
            for (id, v) in obj {
                if allowed_ids.contains(id.as_str())
                    && let Some(name) = v.as_str()
                    && let Some(clean) = sanitize_ai_title(name)
                {
                    out.insert(id.clone(), clean);
                }
            }
            return Some(out);
        }
    }

    // 2. CLI envelope keys (`structured_output`, `result`, `response`, `text`, `output`).
    for key in ["structured_output", "result", "response", "text", "output"] {
        let Some(inner) = val.get(key) else {
            continue;
        };
        if inner.is_object() || inner.is_array() {
            if let Some(found) = extract_names_from_value(inner, allowed_ids, depth + 1) {
                return Some(found);
            }
        } else if let Some(s) = inner.as_str()
            && let Some(parsed) = parse_embedded_json(s)
            && let Some(found) = extract_names_from_value(&parsed, allowed_ids, depth + 1)
        {
            return Some(found);
        }
    }

    // 3. Direct array of {id, name} items.
    if let Some(arr) = val.as_array() {
        let mut out = HashMap::new();
        for item in arr {
            let id = item.get("id").and_then(Value::as_str).map(str::trim);
            let name = item.get("name").and_then(Value::as_str);
            if let (Some(id), Some(name)) = (id, name)
                && allowed_ids.contains(id)
                && let Some(clean) = sanitize_ai_title(name)
            {
                out.insert(id.to_owned(), clean);
            }
        }
        if !out.is_empty() {
            return Some(out);
        }
    }

    None
}

fn parse_embedded_json(raw: &str) -> Option<Value> {
    let trimmed = raw.trim();
    if let Ok(v) = serde_json::from_str::<Value>(trimmed) {
        return Some(v);
    }
    // Strip ```json ... ``` markdown fences if present.
    if let Some(start) = trimmed.find("```") {
        let after = &trimmed[start + 3..];
        let body = after.find('\n').map(|nl| &after[nl + 1..]).unwrap_or(after);
        if let Some(end) = body.find("```")
            && let Ok(v) = serde_json::from_str::<Value>(body[..end].trim())
        {
            return Some(v);
        }
    }
    // Last resort: outermost `{ ... }`.
    let open = trimmed.find('{')?;
    let close = trimmed.rfind('}')?;
    if close > open {
        return serde_json::from_str::<Value>(&trimmed[open..=close]).ok();
    }
    None
}

pub fn sanitize_ai_title(raw: &str) -> Option<String> {
    let trimmed = raw
        .trim()
        .trim_matches(['"', '\'', '`'])
        .trim()
        .trim_end_matches(['.', '!', ':', ';'])
        .trim();
    let single = clean_single_line(trimmed);
    if single.is_empty() {
        return None;
    }
    let low = single.to_ascii_lowercase();
    if matches!(
        low.as_str(),
        "untitled" | "unknown" | "none" | "n/a" | "session" | "new session" | "empty"
    ) {
        return None;
    }
    if single.chars().count() <= MAX_TITLE_CHARS {
        return Some(single);
    }
    // Clamp on a word boundary when possible.
    let prefix: String = single.chars().take(MAX_TITLE_CHARS).collect();
    if let Some(sp) = prefix.rfind(' ')
        && sp >= 12
    {
        return Some(prefix[..sp].trim_end().to_owned());
    }
    Some(prefix.trim_end().to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_bounded_claude_digest_dropping_tool_outputs_and_keeping_pivots() {
        let head = concat!(
            r#"{"type":"user","message":{"role":"user","content":"<system-reminder>ignore me</system-reminder>"}}"#, "\n",
            r#"{"type":"user","message":{"role":"user","content":"Add recency sorting to the session rail"}}"#, "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t1","name":"Read","input":{"file_path":"/repo/crates/ui/src/app.rs"}}]}}"#, "\n",
            r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"t1","content":"HUGE FILE CONTENTS..."}]}}"#, "\n",
            r#"{"type":"user","message":{"role":"user","content":"Also make sure drag-and-drop still moves between groups"}}"#, "\n",
        );
        let tail = concat!(
            r#"{"type":"user","message":{"role":"user","content":"Now implement token-efficient AI session rename"}}"#, "\n",
            r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"t2","name":"Write","input":{"file_path":"/repo/crates/daemon/src/ai_rename.rs"}}]}}"#, "\n",
            r#"{"type":"summary","aiTitle":"Recency sort and AI rename"}"#, "\n",
        );

        let mut digest = SessionDigest {
            id: "abcd1234".into(),
            dir: "velterm".into(),
            ..SessionDigest::default()
        };
        populate_from_claude_chunks(head, tail, &mut digest);

        assert_eq!(digest.first_prompts.len(), 2);
        assert_eq!(
            digest.first_prompts[0],
            "Add recency sorting to the session rail"
        );
        assert_eq!(
            digest.recent_prompts,
            vec!["Now implement token-efficient AI session rename"]
        );
        assert_eq!(digest.files, vec!["app.rs", "ai_rename.rs"]);
        assert_eq!(
            digest.existing_title.as_deref(),
            Some("Recency sort and AI rename")
        );
    }

    #[test]
    fn pane_excerpt_strips_ansi_chrome_and_deduplicates() {
        let raw = "\x1b[32m────────────────────────\x1b[0m\n\
                   ⠋ thinking...\n\
                   ? for shortcuts\n\
                   cargo test --workspace\n\
                   cargo test --workspace\n\
                   test ai_rename::tests::ok ... ok\n";
        let excerpt = build_pane_excerpt(raw);
        assert!(excerpt.contains("cargo test --workspace"), "{excerpt}");
        assert!(excerpt.contains("test ai_rename::tests::ok"), "{excerpt}");
        assert!(!excerpt.contains("────"), "{excerpt}");
        assert!(!excerpt.contains("? for shortcuts"), "{excerpt}");
        assert_eq!(excerpt.matches("cargo test --workspace").count(), 1);
    }

    #[test]
    fn parses_claude_agy_and_gemini_json_envelopes() {
        let allowed: HashSet<&str> = ["s1", "s2"].into_iter().collect();

        // 1. Claude structured_output envelope.
        let claude = r#"{"type":"result","structured_output":{"names":[{"id":"s1","name":"Fix PTY scrollback."},{"id":"s2","name":"\"Auth token refresh\""},{"id":"unknown","name":"Ignored"}]}}"#;
        let parsed = parse_ai_rename_response(claude, &allowed).unwrap();
        assert_eq!(parsed.get("s1").map(String::as_str), Some("Fix PTY scrollback"));
        assert_eq!(parsed.get("s2").map(String::as_str), Some("Auth token refresh"));
        assert!(!parsed.contains_key("unknown"));

        // 2. Gemini response string with markdown code fence.
        let gemini = r#"{"response":"Here you go:\n```json\n{\"names\":{\"s1\":\"Add recency sort\"}}\n```"}"#;
        let parsed = parse_ai_rename_response(gemini, &allowed).unwrap();
        assert_eq!(parsed.get("s1").map(String::as_str), Some("Add recency sort"));

        // 3. Direct JSON object.
        let direct = r#"{"names":[{"id":"s2","name":"Untitled"},{"id":"s1","name":"K8s deploy setup"}]}"#;
        let parsed = parse_ai_rename_response(direct, &allowed).unwrap();
        assert_eq!(parsed.get("s1").map(String::as_str), Some("K8s deploy setup"));
        assert!(!parsed.contains_key("s2")); // "Untitled" rejected
    }

    #[test]
    fn sanitize_title_clamps_on_word_boundary() {
        let long = "Refactor the entire Vulkan renderer and scrollback pipeline for performance";
        let clean = sanitize_ai_title(long).unwrap();
        assert!(clean.chars().count() <= MAX_TITLE_CHARS, "{clean}");
        assert!(!clean.ends_with(' '));
        assert_eq!(sanitize_ai_title("  \"Fix bug.\"  ").as_deref(), Some("Fix bug"));
        assert_eq!(sanitize_ai_title("N/A"), None);
    }
}
