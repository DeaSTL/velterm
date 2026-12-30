//! Context-aware next-prompt suggestions and live `/` slash command & skill discovery
//! (scanning built-in workspace commands, agent commands, and local `~/.claude` / `~/.gemini`
//! skills & custom command markdown files).

use crate::TurnOutcome;
use std::collections::HashSet;
use std::fs;
use std::path::Path;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SlashKind {
    Workspace,
    Skill,
    Agent,
}

impl SlashKind {
    pub const fn badge(self) -> &'static str {
        match self {
            Self::Workspace => "CMD",
            Self::Skill => "SKILL",
            Self::Agent => "AGENT",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SlashItem {
    /// Leading-slash command name, e.g. `/model`, `/diff`, `/impeccable`.
    pub name: String,
    /// Text inserted into the composer on `Tab` (often with trailing space if it takes args).
    pub insert: String,
    pub description: String,
    pub kind: SlashKind,
}

/// Discovers built-in workspace slash commands, common agent slash commands, and real local
/// skills/commands from `~/.claude/commands`, `<cwd>/.claude/commands`, `~/.claude/skills`,
/// and `~/.gemini/config/skills`.
pub fn discover_slash_commands(cwd: &Path) -> Vec<SlashItem> {
    let mut out = builtin_slash_commands();
    let mut seen: HashSet<String> = out.iter().map(|i| i.name.clone()).collect();

    // Project-local Claude commands (<cwd>/.claude/commands/*.md)
    scan_markdown_commands(&cwd.join(".claude/commands"), SlashKind::Skill, &mut seen, &mut out);

    if let Some(home) = dirs::home_dir() {
        scan_markdown_commands(
            &home.join(".claude/commands"),
            SlashKind::Skill,
            &mut seen,
            &mut out,
        );
        scan_skill_dirs(&home.join(".claude/skills"), &mut seen, &mut out);
        scan_skill_dirs(&home.join(".gemini/config/skills"), &mut seen, &mut out);
    }

    out
}

fn builtin_slash_commands() -> Vec<SlashItem> {
    let ws = [
        ("/model", "/model ", "Switch or search models for active account"),
        ("/account", "/account", "Open Account Manager (auth, quotas, add/login)"),
        ("/usage", "/usage", "Open Cost & Usage Breakdown Dashboard with charts"),
        ("/handoff", "/handoff ", "Failover or hand off active thread to another account"),
        ("/add-account", "/add-account ", "Create isolated account (<driver> <Name> [path])"),
        ("/diff", "/diff", "Toggle hidden-ref checkpoint diff inspector"),
        ("/modal", "/modal", "Toggle fullscreen modal diff view"),
        ("/pty", "/pty", "Toggle interactive VT100 worktree shell drawer"),
        ("/queue", "/queue ", "Queue a follow-up prompt (auto-runs after current turn)"),
        ("/worktree", "/worktree ", "Spin up a new thread in an isolated git worktree [branch]"),
        ("/fork", "/fork", "Fork active thread into a parallel sibling thread"),
        ("/rewind", "/rewind", "Rewind isolated worktree to latest checkpoint"),
        ("/ship", "/ship ", "Commit, push branch, and open GitHub PR [commit msg]"),
        ("/pr", "/pr ", "Alias for /ship (commit, push, and create GitHub PR)"),
        ("/theme", "/theme ", "Switch theme (monolith | atelier | espresso | paper)"),
        ("/new", "/new", "Start a new SDK thread"),
        ("/rename", "/rename ", "Rename active thread"),
        ("/delete", "/delete", "Delete active thread"),
        ("/pair", "/pair ", "Pair remote velterm-hostd via SPAKE2"),
        ("/hosts", "/hosts", "Open P2P Network & Hosts Inspector"),
        ("/add-host", "/add-host ", "Pin remote velterm-hostd (<label> <addr> <node_id>)"),
        ("/vault-sync", "/vault-sync", "Seal & sync E2EE Account Vault across hosts"),
        ("/stop", "/stop", "Interrupt active SDK turn"),
        ("/clear", "/clear", "Clear composer text"),
    ];
    let agent = [
        ("/compact", "/compact", "Compact conversation context on active harness"),
        ("/review", "/review ", "Ask agent to review current diff and edge cases"),
        ("/tests", "/tests ", "Run test suite and fix any failing tests"),
        ("/fix", "/fix ", "Diagnose and fix the reported issue"),
        ("/explain", "/explain ", "Explain how a file, function, or module works"),
    ];

    let mut items = Vec::with_capacity(ws.len() + agent.len());
    for (name, insert, desc) in ws {
        items.push(SlashItem {
            name: name.to_owned(),
            insert: insert.to_owned(),
            description: desc.to_owned(),
            kind: SlashKind::Workspace,
        });
    }
    for (name, insert, desc) in agent {
        items.push(SlashItem {
            name: name.to_owned(),
            insert: insert.to_owned(),
            description: desc.to_owned(),
            kind: SlashKind::Agent,
        });
    }
    items
}

fn scan_markdown_commands(
    dir: &Path,
    kind: SlashKind,
    seen: &mut HashSet<String>,
    out: &mut Vec<SlashItem>,
) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.extension().and_then(|s| s.to_str()) != Some("md") {
            continue;
        }
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = format!("/{stem}");
        if !seen.insert(name.clone()) {
            continue;
        }
        let desc = fs::read_to_string(&path)
            .ok()
            .and_then(|raw| extract_frontmatter_description(&raw))
            .unwrap_or_else(|| format!("Custom command ({stem})"));
        out.push(SlashItem {
            insert: format!("{name} "),
            name,
            description: desc,
            kind,
        });
    }
}

fn scan_skill_dirs(dir: &Path, seen: &mut HashSet<String>, out: &mut Vec<SlashItem>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_dir() {
            continue;
        }
        let skill_md = path.join("SKILL.md");
        if !skill_md.is_file() {
            continue;
        }
        let Some(folder) = path.file_name().and_then(|s| s.to_str()) else {
            continue;
        };
        let name = format!("/{folder}");
        if !seen.insert(name.clone()) {
            continue;
        }
        let desc = fs::read_to_string(&skill_md)
            .ok()
            .and_then(|raw| extract_frontmatter_description(&raw))
            .unwrap_or_else(|| format!("Installed skill ({folder})"));
        out.push(SlashItem {
            insert: format!("{name} "),
            name,
            description: desc,
            kind: SlashKind::Skill,
        });
    }
}

fn extract_frontmatter_description(raw: &str) -> Option<String> {
    let rest = raw.strip_prefix("---")?;
    let end = rest.find("\n---")?;
    let fm = &rest[..end];
    for line in fm.lines() {
        let trimmed = line.trim();
        if let Some(val) = trimmed.strip_prefix("description:") {
            let cleaned = val.trim().trim_matches('"').trim_matches('\'').trim();
            if !cleaned.is_empty() {
                let short: String = cleaned.chars().take(72).collect();
                return Some(short);
            }
        }
    }
    None
}

/// Filters and ranks slash commands matching a leading-slash query (e.g. `"/mod"` or `"/rev"`).
/// Exact prefix matches on the command name rank first, followed by substring matches.
pub fn filter_slash_commands<'a>(catalog: &'a [SlashItem], raw_input: &str) -> Vec<&'a SlashItem> {
    let trimmed = raw_input.trim_start();
    if !trimmed.starts_with('/') {
        return Vec::new();
    }
    let query_token = trimmed
        .split_whitespace()
        .next()
        .unwrap_or("/")
        .to_ascii_lowercase();
    let needle = query_token.trim_start_matches('/');

    let mut prefix_hits = Vec::new();
    let mut sub_hits = Vec::new();

    for item in catalog {
        let cname = item.name.trim_start_matches('/').to_ascii_lowercase();
        if needle.is_empty() || cname.starts_with(needle) {
            prefix_hits.push(item);
        } else if cname.contains(needle) || item.description.to_ascii_lowercase().contains(needle) {
            sub_hits.push(item);
        }
    }
    prefix_hits.extend(sub_hits);
    prefix_hits
}

/// Context passed into [`suggest_next_prompts`] after a turn settles or on a new thread.
#[derive(Debug, Clone, Default)]
pub struct NextPromptContext {
    pub is_empty_thread: bool,
    pub last_assistant_text: String,
    pub tool_names: Vec<String>,
    pub files_changed: usize,
    pub additions: usize,
    pub deletions: usize,
    pub outcome: Option<TurnOutcome>,
}

/// Generates 3 crisp, context-aware next-prompt suggestions tailored to the current thread state.
pub fn suggest_next_prompts(ctx: &NextPromptContext) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let mut push_unique = |s: &str| {
        if out.len() < 3 && !out.iter().any(|e| e == s) {
            out.push(s.to_owned());
        }
    };

    if ctx.is_empty_thread {
        push_unique("Summarize this repo's architecture and recent changes");
        push_unique("Run the test suite and report any failures");
        push_unique("Review uncommitted changes in this worktree");
        return out;
    }

    let lower = ctx.last_assistant_text.to_ascii_lowercase();
    let asked_question = ctx.last_assistant_text.trim_end().ends_with('?')
        || lower.contains("would you like me to")
        || lower.contains("want me to")
        || lower.contains("should i");
    let mentions_plan = lower.contains("plan")
        || lower.contains("approach")
        || lower.contains("option 1")
        || lower.contains("next step");
    let ran_tests = ctx.tool_names.iter().any(|t| {
        let l = t.to_ascii_lowercase();
        l.contains("test") || l.contains("bash") || l.contains("shell")
    }) && (lower.contains("test") || lower.contains("passed") || lower.contains("failed"));

    if ctx.outcome == Some(TurnOutcome::Failed) {
        push_unique("Diagnose the error and fix the root cause");
        push_unique("Inspect the failing logs and retry");
        push_unique("Revert the last change and try a simpler approach");
        return out;
    }

    if ctx.outcome == Some(TurnOutcome::Interrupted) {
        push_unique("Continue from where you left off");
        push_unique("Summarize what has been changed so far");
        push_unique("Undo partial changes and start fresh");
        return out;
    }

    if asked_question || mentions_plan {
        push_unique("Yes, go ahead with the recommended approach");
        push_unique("Walk through the edge cases before editing");
    }

    if ctx.files_changed > 0 {
        if !ran_tests {
            push_unique("Run tests and clippy to verify these changes");
        }
        push_unique("Review the diff for edge cases and simplify");
        push_unique("Write a concise commit message and summarize the diff");
    } else if lower.contains("error") || lower.contains("bug") || lower.contains("failing") {
        push_unique("Fix this issue and add a regression test");
        push_unique("Show the exact code path causing the failure");
    }

    // Fill remaining slots up to 3 with high-signal follow-ups
    push_unique("Add unit tests covering the new behavior");
    push_unique("Check for edge cases or performance bottlenecks");
    push_unique("Summarize the next highest-priority task");
    out
}

/// Discovers relative workspace file paths for `@file` composer autocomplete.
/// Uses `git ls-files --cached --others --exclude-standard` for instant `.gitignore`-aware
/// indexing, falling back to a bounded directory walk when outside a Git repo.
pub fn discover_workspace_files(cwd: &Path, limit: usize) -> Vec<String> {
    if let Ok(out) = std::process::Command::new("git")
        .arg("-C")
        .arg(cwd)
        .args(["ls-files", "--cached", "--others", "--exclude-standard"])
        .stdin(std::process::Stdio::null())
        .output()
        && out.status.success()
    {
        let mut files: Vec<String> = String::from_utf8_lossy(&out.stdout)
            .lines()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .take(limit)
            .map(str::to_owned)
            .collect();
        files.sort();
        files.dedup();
        if !files.is_empty() {
            return files;
        }
    }

    let mut files = Vec::new();
    walk_workspace_files(cwd, cwd, 0, limit, &mut files);
    files.sort();
    files
}

fn walk_workspace_files(
    root: &Path,
    dir: &Path,
    depth: usize,
    limit: usize,
    out: &mut Vec<String>,
) {
    if depth > 6 || out.len() >= limit {
        return;
    }
    let Ok(rd) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in rd.flatten() {
        if out.len() >= limit {
            break;
        }
        let path = entry.path();
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        if name_str.starts_with('.')
            || matches!(
                name_str.as_ref(),
                "target" | "node_modules" | "dist" | "build" | "__pycache__"
            )
        {
            continue;
        }
        if path.is_dir() {
            walk_workspace_files(root, &path, depth + 1, limit, out);
        } else if path.is_file()
            && let Ok(rel) = path.strip_prefix(root)
        {
            out.push(rel.to_string_lossy().into_owned());
        }
    }
}

/// Fuzzy-filters workspace files for an `@query` token, ranking filename prefix matches
/// ahead of path substrings and subsequence fuzzy hits.
pub fn filter_workspace_files<'a>(
    files: &'a [String],
    query: &str,
    max_results: usize,
) -> Vec<&'a str> {
    let q = query.trim().trim_start_matches('@').to_ascii_lowercase();
    if q.is_empty() {
        return files.iter().take(max_results).map(String::as_str).collect();
    }

    let mut scored: Vec<(u8, usize, &'a str)> = Vec::new();
    for path in files {
        let lower = path.to_ascii_lowercase();
        let base = lower.rsplit('/').next().unwrap_or(&lower);
        let rank = if base.starts_with(&q) {
            0
        } else if lower.starts_with(&q) {
            1
        } else if base.contains(&q) {
            2
        } else if lower.contains(&q) {
            3
        } else if is_subsequence(&q, &lower) {
            4
        } else {
            continue;
        };
        scored.push((rank, path.len(), path.as_str()));
    }
    scored.sort_by_key(|(rank, len, path)| (*rank, *len, *path));
    scored
        .into_iter()
        .take(max_results)
        .map(|(_, _, p)| p)
        .collect()
}

fn is_subsequence(needle: &str, haystack: &str) -> bool {
    let mut n_chars = needle.chars();
    let Some(mut target) = n_chars.next() else {
        return true;
    };
    for ch in haystack.chars() {
        if ch == target {
            if let Some(next) = n_chars.next() {
                target = next;
            } else {
                return true;
            }
        }
    }
    false
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn filters_slash_commands_with_prefix_priority() {
        let catalog = builtin_slash_commands();
        let hits = filter_slash_commands(&catalog, "/mo");
        assert!(!hits.is_empty());
        assert_eq!(hits[0].name, "/model");
        assert!(hits.iter().any(|h| h.name == "/modal"));
    }

    #[test]
    fn parses_skill_frontmatter_descriptions() {
        let raw = "---\nname: demo\ndescription: \"Audit UI contrast and spacing\"\n---\n# Body";
        assert_eq!(
            extract_frontmatter_description(raw).as_deref(),
            Some("Audit UI contrast and spacing")
        );
    }

    #[test]
    fn suggests_contextual_next_prompts_for_edits_and_failures() {
        let edited = suggest_next_prompts(&NextPromptContext {
            is_empty_thread: false,
            last_assistant_text: "Updated the parser and handler.".to_owned(),
            tool_names: vec!["Edit".to_owned()],
            files_changed: 3,
            additions: 42,
            deletions: 5,
            outcome: Some(TurnOutcome::Completed),
        });
        assert_eq!(edited.len(), 3);
        assert!(edited[0].contains("test"));

        let failed = suggest_next_prompts(&NextPromptContext {
            is_empty_thread: false,
            last_assistant_text: "Build failed with borrow error.".to_owned(),
            outcome: Some(TurnOutcome::Failed),
            ..Default::default()
        });
        assert!(failed[0].contains("Diagnose"));
    }

    #[test]
    fn fuzzy_filters_workspace_files_prioritizing_basename_prefix() {
        let files = vec![
            "crates/v2-ui/src/app.rs".to_owned(),
            "crates/v2-ui/src/runtime.rs".to_owned(),
            "crates/harness/src/accounts.rs".to_owned(),
            "Cargo.toml".to_owned(),
        ];
        let hits = filter_workspace_files(&files, "app", 5);
        assert_eq!(hits[0], "crates/v2-ui/src/app.rs");

        let fuzzy = filter_workspace_files(&files, "v2rt", 5);
        assert_eq!(fuzzy, vec!["crates/v2-ui/src/runtime.rs"]);
    }
}
