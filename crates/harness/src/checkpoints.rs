//! Hidden-ref Git checkpoints (`refs/velterm/checkpoints/<thread>/<turn>`), per-turn diffs,
//! canonical checkout leases, and shared-worktree rewind safety guards (adapted from T3 Code's
//! `CheckpointStore.ts` + `CheckpointDiffQuery.ts` + `sharedCheckoutGuard.ts`).

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, OnceLock};
use velterm_core::model::{DiffFile, DiffLine, DiffLineKind};

const EMPTY_TREE_HASH: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";

/// Metadata for a captured turn checkpoint stored under `refs/velterm/checkpoints/<thread>/t<n>`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CheckpointRecord {
    pub thread_id: String,
    pub turn_number: u32,
    pub ref_name: String,
    pub tree_oid: String,
    pub files_changed: usize,
    pub additions: usize,
    pub deletions: usize,
}

/// Per-canonical-repository lock registry preventing concurrent `.git/index.lock` races.
fn repo_lock(canonical_repo: &Path) -> Arc<Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<PathBuf, Arc<Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut guard = match map.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    Arc::clone(
        guard
            .entry(canonical_repo.to_path_buf())
            .or_insert_with(|| Arc::new(Mutex::new(()))),
    )
}

fn git_out(repo: &Path, args: &[&str], extra_env: Option<(&str, &Path)>) -> Result<String> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args).stdin(Stdio::null());
    if let Some((k, v)) = extra_env {
        cmd.env(k, v);
    }
    let out = cmd
        .output()
        .with_context(|| format!("failed to execute git {:?}", args))?;
    if !out.status.success() {
        bail!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn canonical_worktree(path: &Path) -> PathBuf {
    std::fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn sanitize_ref_segment(raw: &str) -> String {
    raw.chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
                c
            } else {
                '-'
            }
        })
        .collect()
}

pub fn checkpoint_ref_name(thread_id: &str, turn_number: u32) -> String {
    format!(
        "refs/velterm/checkpoints/{}/t{turn_number}",
        sanitize_ref_segment(thread_id)
    )
}

/// Returns `true` if `repo` is inside a Git working tree.
pub fn is_git_repo(repo: &Path) -> bool {
    Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "--is-inside-work-tree"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Returns the current branch name (or short HEAD SHA if detached).
pub fn current_branch(repo: &Path) -> Option<String> {
    let br = git_out(repo, &["symbolic-ref", "--short", "HEAD"], None)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if br.is_some() {
        return br;
    }
    git_out(repo, &["rev-parse", "--short", "HEAD"], None)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

/// Captures a hidden-ref workspace snapshot without touching the user's index or branch commits.
///
/// - Clean worktree fast path: resolves `HEAD^{tree}` directly in O(1) without creating a temp index.
/// - Dirty worktree path: stages all tracked + untracked files into a temporary `GIT_INDEX_FILE`,
///   writes a tree object, and points `refs/velterm/checkpoints/<thread>/t<n>` at a hidden commit.
pub fn capture_checkpoint(
    repo: &Path,
    thread_id: &str,
    turn_number: u32,
    prev_ref: Option<&str>,
) -> Result<CheckpointRecord> {
    let canon = canonical_worktree(repo);
    let lock = repo_lock(&canon);
    let _guard = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    let ref_name = checkpoint_ref_name(thread_id, turn_number);
    let status = git_out(&canon, &["status", "--porcelain=v1"], None)?;
    let tree_oid = if status.trim().is_empty() {
        // O(1) clean-HEAD fast path
        git_out(&canon, &["rev-parse", "HEAD^{tree}"], None)
            .map(|s| s.trim().to_owned())
            .unwrap_or_else(|_| EMPTY_TREE_HASH.to_owned())
    } else {
        // Temporary index capture — never mutates the user's `.git/index`
        let tmp_index = std::env::temp_dir().join(format!(
            "velterm-cp-idx-{}-{turn_number}-{}",
            sanitize_ref_segment(thread_id),
            std::process::id()
        ));
        let _ = std::fs::remove_file(&tmp_index);
        // Seed temp index from HEAD when available so deletions are captured accurately
        let _ = git_out(&canon, &["read-tree", "HEAD"], Some(("GIT_INDEX_FILE", &tmp_index)));
        git_out(&canon, &["add", "-A"], Some(("GIT_INDEX_FILE", &tmp_index)))?;
        let oid = git_out(
            &canon,
            &["write-tree"],
            Some(("GIT_INDEX_FILE", &tmp_index)),
        )?
        .trim()
        .to_owned();
        let _ = std::fs::remove_file(&tmp_index);
        oid
    };

    // Wrap tree in an unattached commit object so `git update-ref` and `git diff` work uniformly
    let mut commit_args = vec![
        "commit-tree",
        &tree_oid,
        "-m",
        "velterm checkpoint snapshot",
    ];
    let head_sha = git_out(&canon, &["rev-parse", "--verify", "HEAD"], None)
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());
    if let Some(ref parent) = head_sha {
        commit_args.push("-p");
        commit_args.push(parent);
    }
    let commit_oid = git_out(&canon, &commit_args, None)?.trim().to_owned();
    git_out(&canon, &["update-ref", &ref_name, &commit_oid], None)?;

    // Measure diff stats vs previous checkpoint (or HEAD)
    let base = prev_ref.unwrap_or("HEAD");
    let diff_files = diff_between_refs(&canon, base, &ref_name).unwrap_or_default();
    let additions: usize = diff_files.iter().map(|f| f.additions).sum();
    let deletions: usize = diff_files.iter().map(|f| f.deletions).sum();

    Ok(CheckpointRecord {
        thread_id: thread_id.to_owned(),
        turn_number,
        ref_name,
        tree_oid,
        files_changed: diff_files.len(),
        additions,
        deletions,
    })
}

/// Computes structured unified diffs between two Git refs (e.g., Turn N-1 vs Turn N, or HEAD vs Turn N).
pub fn diff_between_refs(repo: &Path, from_ref: &str, to_ref: &str) -> Result<Vec<DiffFile>> {
    let raw = git_out(
        repo,
        &[
            "diff",
            "--no-color",
            "--unified=3",
            "--no-ext-diff",
            from_ref,
            to_ref,
        ],
        None,
    )?;
    Ok(parse_unified_diff(&raw))
}

/// Computes live working-tree diff against `HEAD` (or empty tree on unborn repos).
pub fn live_working_diff(repo: &Path) -> Result<Vec<DiffFile>> {
    let base = if git_out(repo, &["rev-parse", "--verify", "HEAD"], None).is_ok() {
        "HEAD"
    } else {
        EMPTY_TREE_HASH
    };
    let raw = git_out(
        repo,
        &["diff", "--no-color", "--unified=3", "--no-ext-diff", base],
        None,
    )?;
    Ok(parse_unified_diff(&raw))
}

/// Safely rewinds `repo` to `target_ref` ONLY if no other active thread shares the same
/// canonical worktree path (T3 Code `sharedCheckoutGuard` invariant).
pub fn safe_rewind_to_checkpoint(
    repo: &Path,
    target_ref: &str,
    active_other_worktrees: &[PathBuf],
) -> Result<()> {
    let canon = canonical_worktree(repo);
    for other in active_other_worktrees {
        if canonical_worktree(other) == canon {
            bail!(
                "refusing rewind: another active thread shares worktree {}",
                canon.display()
            );
        }
    }

    let lock = repo_lock(&canon);
    let _guard = match lock.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };

    // Restore files from target checkpoint tree without moving HEAD branch pointer.
    git_out(&canon, &["read-tree", "--reset", "-u", target_ref], None)?;
    // Clean untracked files added after the checkpoint (preserving ignored files).
    git_out(&canon, &["clean", "-fd"], None)?;
    // Reset index back to HEAD so working tree shows exact diff vs HEAD.
    let _ = git_out(&canon, &["reset", "--mixed", "HEAD"], None);
    Ok(())
}

/// Parses standard `git diff --unified=3` output into `velterm_core::model::DiffFile` records.
pub fn parse_unified_diff(raw: &str) -> Vec<DiffFile> {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut current: Option<DiffFile> = None;
    let mut old_line: u32 = 0;
    let mut new_line: u32 = 0;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(f) = current.take() {
                files.push(f);
            }
            let path = rest
                .split(" b/")
                .nth(1)
                .unwrap_or(rest)
                .trim()
                .to_owned();
            current = Some(DiffFile {
                path,
                status: "M".to_owned(),
                additions: 0,
                deletions: 0,
                lines: Vec::new(),
            });
            continue;
        }
        let Some(file) = current.as_mut() else {
            continue;
        };
        if line.starts_with("new file mode") {
            file.status = "A".to_owned();
        } else if line.starts_with("deleted file mode") {
            file.status = "D".to_owned();
        } else if line.starts_with("Binary files ") {
            file.lines.push(DiffLine {
                kind: DiffLineKind::Hunk,
                old_line: None,
                new_line: None,
                text: line.to_owned(),
            });
        } else if line.starts_with("@@ ") {
            let (o, n) = parse_hunk_header(line);
            old_line = o;
            new_line = n;
            file.lines.push(DiffLine {
                kind: DiffLineKind::Hunk,
                old_line: None,
                new_line: None,
                text: line.to_owned(),
            });
        } else if line.starts_with("--- ") || line.starts_with("+++ ") || line.starts_with("index ")
        {
            continue;
        } else if let Some(text) = line.strip_prefix('+') {
            file.additions += 1;
            file.lines.push(DiffLine {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(new_line),
                text: text.to_owned(),
            });
            new_line += 1;
        } else if let Some(text) = line.strip_prefix('-') {
            file.deletions += 1;
            file.lines.push(DiffLine {
                kind: DiffLineKind::Del,
                old_line: Some(old_line),
                new_line: None,
                text: text.to_owned(),
            });
            old_line += 1;
        } else if let Some(text) = line.strip_prefix(' ') {
            file.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(old_line),
                new_line: Some(new_line),
                text: text.to_owned(),
            });
            old_line += 1;
            new_line += 1;
        }
    }
    if let Some(f) = current {
        files.push(f);
    }
    files
}

fn parse_hunk_header(line: &str) -> (u32, u32) {
    let mut old_start = 1u32;
    let mut new_start = 1u32;
    for part in line.split_whitespace() {
        if let Some(rest) = part.strip_prefix('-') {
            if let Some(n) = rest.split(',').next().and_then(|s| s.parse::<u32>().ok()) {
                old_start = n;
            }
        } else if let Some(rest) = part.strip_prefix('+')
            && let Some(n) = rest.split(',').next().and_then(|s| s.parse::<u32>().ok())
        {
            new_start = n;
        }
    }
    (old_start, new_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_ref_checkpoint_capture_diff_and_safe_rewind() {
        let dir = std::env::temp_dir().join(format!("velterm-cp-test-{}", crate::next_id("g")));
        std::fs::create_dir_all(&dir).unwrap();
        git_out(&dir, &["init", "-b", "main"], None).unwrap();
        git_out(&dir, &["config", "user.email", "test@velterm.dev"], None).unwrap();
        git_out(&dir, &["config", "user.name", "Velterm Test"], None).unwrap();

        std::fs::write(dir.join("main.rs"), "fn main() {}\n").unwrap();
        git_out(&dir, &["add", "."], None).unwrap();
        git_out(&dir, &["commit", "-m", "init"], None).unwrap();

        // Turn 1: clean fast path
        let cp1 = capture_checkpoint(&dir, "thr-1", 1, None).unwrap();
        assert_eq!(cp1.additions, 0);

        // Turn 2: dirty edit + untracked file
        std::fs::write(dir.join("main.rs"), "fn main() {\n    println!(\"hi\");\n}\n").unwrap();
        std::fs::write(dir.join("extra.txt"), "hello\n").unwrap();
        let cp2 = capture_checkpoint(&dir, "thr-1", 2, Some(&cp1.ref_name)).unwrap();
        assert!(cp2.additions >= 3);
        assert_eq!(cp2.files_changed, 2);

        // User's branch HEAD must NOT have moved!
        let log = git_out(&dir, &["rev-list", "--count", "HEAD"], None).unwrap();
        assert_eq!(log.trim(), "1");

        // Shared worktree guard must block rewind
        assert!(safe_rewind_to_checkpoint(&dir, &cp1.ref_name, std::slice::from_ref(&dir)).is_err());

        // Isolated worktree rewind restores clean Turn 1 state and deletes extra.txt
        safe_rewind_to_checkpoint(&dir, &cp1.ref_name, &[]).unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("main.rs")).unwrap(),
            "fn main() {}\n"
        );
        assert!(!dir.join("extra.txt").exists());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
