//! Per-thread isolated Git worktree management & branch telemetry.
//!
//! Creates sibling worktrees under `<repo_parent>/.velterm-worktrees/<repo>-<slug>` on fresh
//! branches (`velterm/<slug>` or a user-specified branch) so parallel coding agents never
//! clobber each other's working trees and hidden-ref rewind stays unblocked.

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorktreeInfo {
    pub path: PathBuf,
    pub branch: String,
    pub repo_root: PathBuf,
    pub is_linked_worktree: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BranchStatus {
    pub branch: String,
    pub ahead: u32,
    pub behind: u32,
    pub dirty_files: usize,
    pub is_worktree: bool,
}

fn git_cmd(repo: &Path, args: &[&str]) -> Result<String> {
    let out = Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(args)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("failed to execute git {args:?}"))?;
    if !out.status.success() {
        bail!(
            "git {:?} failed: {}",
            args,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for c in raw.trim().chars() {
        let lower = c.to_ascii_lowercase();
        if lower.is_ascii_alphanumeric() {
            out.push(lower);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "task".to_owned()
    } else {
        out.chars().take(36).collect()
    }
}

/// Resolves the top-level directory of the git checkout containing `path`.
pub fn repo_toplevel(path: &Path) -> Result<PathBuf> {
    let raw = git_cmd(path, &["rev-parse", "--show-toplevel"])?;
    Ok(PathBuf::from(raw.trim()))
}

/// Returns `true` when `path` lives inside a linked git worktree (`git worktree add`)
/// rather than the primary repository checkout.
pub fn is_linked_worktree(path: &Path) -> bool {
    let Ok(git_dir) = git_cmd(path, &["rev-parse", "--git-dir"]) else {
        return false;
    };
    let Ok(common_dir) = git_cmd(path, &["rev-parse", "--git-common-dir"]) else {
        return false;
    };
    let g = Path::new(git_dir.trim());
    let c = Path::new(common_dir.trim());
    let g_abs = if g.is_absolute() { g.to_path_buf() } else { path.join(g) };
    let c_abs = if c.is_absolute() { c.to_path_buf() } else { path.join(c) };
    let g_canon = std::fs::canonicalize(&g_abs).unwrap_or(g_abs);
    let c_canon = std::fs::canonicalize(&c_abs).unwrap_or(c_abs);
    g_canon != c_canon
}

/// Inspects branch name, upstream ahead/behind counts, dirty file count, and linked-worktree state.
pub fn inspect_branch_status(cwd: &Path) -> Option<BranchStatus> {
    let branch = git_cmd(cwd, &["symbolic-ref", "--short", "HEAD"])
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
        .or_else(|| {
            git_cmd(cwd, &["rev-parse", "--short", "HEAD"])
                .ok()
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })?;

    let dirty_files = git_cmd(cwd, &["status", "--porcelain=v1"])
        .map(|s| s.lines().filter(|l| !l.trim().is_empty()).count())
        .unwrap_or(0);

    let (ahead, behind) = git_cmd(cwd, &["rev-list", "--left-right", "--count", "@{u}...HEAD"])
        .ok()
        .and_then(|s| {
            let mut it = s.split_whitespace();
            let behind = it.next()?.parse::<u32>().ok()?;
            let ahead = it.next()?.parse::<u32>().ok()?;
            Some((ahead, behind))
        })
        .unwrap_or((0, 0));

    Some(BranchStatus {
        branch,
        ahead,
        behind,
        dirty_files,
        is_worktree: is_linked_worktree(cwd),
    })
}

/// Creates a fresh isolated git worktree for a thread under `<repo_parent>/.velterm-worktrees/`.
///
/// If `branch_hint` is `Some`, uses it as the branch name (creating it if it doesn't exist yet);
/// otherwise generates `velterm/<short-id>`.
pub fn create_thread_worktree(repo: &Path, branch_hint: Option<&str>) -> Result<WorktreeInfo> {
    let top = repo_toplevel(repo)?;
    let canon_top = std::fs::canonicalize(&top).unwrap_or(top);
    let repo_name = canon_top
        .file_name()
        .and_then(|s| s.to_str())
        .map(sanitize_slug)
        .unwrap_or_else(|| "repo".to_owned());
    let parent = canon_top
        .parent()
        .context("cannot resolve parent directory for worktrees")?;
    let wt_root = parent.join(".velterm-worktrees");
    std::fs::create_dir_all(&wt_root)
        .with_context(|| format!("create worktree root {}", wt_root.display()))?;

    let unique = crate::next_id("wt");
    let short_suffix = unique.rsplit('-').next().unwrap_or("1");
    let (branch, slug) = match branch_hint.map(str::trim).filter(|s| !s.is_empty()) {
        Some(custom) => {
            let slug = sanitize_slug(custom);
            (custom.to_owned(), format!("{slug}-{short_suffix}"))
        }
        None => {
            let slug = format!("wt-{short_suffix}");
            (format!("velterm/{slug}"), slug)
        }
    };

    let wt_path = wt_root.join(format!("{repo_name}-{slug}"));
    let wt_str = wt_path.to_string_lossy().into_owned();

    // Check if the requested branch already exists locally; if so check it out, else create it.
    let branch_exists = git_cmd(
        &canon_top,
        &["show-ref", "--verify", "--quiet", &format!("refs/heads/{branch}")],
    )
    .is_ok();

    if branch_exists {
        git_cmd(&canon_top, &["worktree", "add", &wt_str, &branch])?;
    } else {
        git_cmd(&canon_top, &["worktree", "add", "-b", &branch, &wt_str])?;
    }

    Ok(WorktreeInfo {
        path: wt_path,
        branch,
        repo_root: canon_top,
        is_linked_worktree: true,
    })
}

/// Safely removes a linked git worktree (refusing if `worktree_path` is not a linked worktree).
pub fn remove_thread_worktree(worktree_path: &Path, force: bool) -> Result<()> {
    if !is_linked_worktree(worktree_path) {
        bail!(
            "refusing to remove {}: not a linked git worktree",
            worktree_path.display()
        );
    }
    let common_dir = git_cmd(worktree_path, &["rev-parse", "--git-common-dir"])?;
    let common_path = {
        let p = Path::new(common_dir.trim());
        if p.is_absolute() {
            p.to_path_buf()
        } else {
            worktree_path.join(p)
        }
    };
    let main_repo = common_path
        .parent()
        .context("resolve primary repo from git-common-dir")?;
    let wt_str = worktree_path.to_string_lossy().into_owned();
    if force {
        git_cmd(main_repo, &["worktree", "remove", "--force", &wt_str])?;
    } else {
        git_cmd(main_repo, &["worktree", "remove", &wt_str])?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::checkpoints::{capture_checkpoint, safe_rewind_to_checkpoint};

    fn git_ok(dir: &Path, args: &[&str]) -> Result<()> {
        let _ = git_cmd(dir, args)?;
        Ok(())
    }

    #[test]
    fn creates_inspects_rewinds_and_removes_isolated_worktree() -> Result<()> {
        let base = std::env::temp_dir().join(format!("velterm-wt-test-{}", crate::next_id("t")));
        let repo = base.join("demo-repo");
        std::fs::create_dir_all(&repo)?;

        git_ok(&repo, &["init", "-b", "main"])?;
        git_ok(&repo, &["config", "user.email", "test@velterm.local"])?;
        git_ok(&repo, &["config", "user.name", "Velterm Test"])?;
        std::fs::write(repo.join("README.md"), "hello\n")?;
        git_ok(&repo, &["add", "."])?;
        git_ok(&repo, &["commit", "-m", "initial"])?;

        assert!(!is_linked_worktree(&repo));
        let main_status = inspect_branch_status(&repo).context("main branch status")?;
        assert_eq!(main_status.branch, "main");
        assert!(!main_status.is_worktree);
        assert_eq!(main_status.dirty_files, 0);

        // Create isolated worktree
        let wt = create_thread_worktree(&repo, Some("feat/parallel-agent"))?;
        assert!(wt.path.exists());
        assert!(wt.is_linked_worktree);
        assert!(is_linked_worktree(&wt.path));
        assert_eq!(wt.branch, "feat/parallel-agent");

        // Dirty file in worktree does NOT dirty main repo, and rewind works even with main active!
        std::fs::write(wt.path.join("notes.txt"), "v1\n")?;
        let wt_status = inspect_branch_status(&wt.path).context("wt branch status")?;
        assert_eq!(wt_status.dirty_files, 1);
        assert!(wt_status.is_worktree);
        assert_eq!(
            inspect_branch_status(&repo)
                .map(|s| s.dirty_files)
                .unwrap_or(99),
            0
        );

        let cp1 = capture_checkpoint(&wt.path, "thr-wt", 1, None)?;
        std::fs::write(wt.path.join("extra.txt"), "temporary\n")?;
        safe_rewind_to_checkpoint(&wt.path, &cp1.ref_name, std::slice::from_ref(&repo))?;
        assert!(!wt.path.join("extra.txt").exists());
        assert!(wt.path.join("notes.txt").exists());

        // Clean worktree removal (force because notes.txt is untracked)
        remove_thread_worktree(&wt.path, true)?;
        assert!(!wt.path.exists());

        // Refuses to remove primary checkout
        assert!(remove_thread_worktree(&repo, true).is_err());

        let _ = std::fs::remove_dir_all(&base);
        Ok(())
    }
}
