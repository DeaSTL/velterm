//! Narrow git seam for worktree spawning/cleanup and inline diff review.

use velterm_core::model::{DiffFile, DiffLine, DiffLineKind, SessionDiff};
use anyhow::{Context, Result, bail};
use std::io::{self, Read};
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const EMPTY_TREE_HASH: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
const MAX_DIFF_BYTES: usize = 2 * 1024 * 1024;
const MAX_DIFF_LINES: usize = 10_000;
const MAX_DIFF_FILES: usize = 100;
const MAX_UNTRACKED_FILES: usize = 24;
const GIT_DIFF_TIMEOUT: Duration = Duration::from_secs(10);

pub struct WorktreeInfo {
    pub worktree_dir: String,
    pub branch: String,
    pub repo_root: String,
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut last_dash = false;
    for ch in raw.chars() {
        let c = ch.to_ascii_lowercase();
        if c.is_ascii_alphanumeric() {
            out.push(c);
            last_dash = false;
        } else if !last_dash && !out.is_empty() {
            out.push('-');
            last_dash = true;
        }
    }
    let trimmed = out.trim_matches('-');
    if trimmed.is_empty() {
        "session".to_owned()
    } else {
        trimmed.chars().take(40).collect()
    }
}

pub fn repo_root(dir: &str) -> Result<PathBuf> {
    let out = Command::new("git")
        .args(["-C", dir, "rev-parse", "--show-toplevel"])
        .stdin(Stdio::null())
        .output()
        .context("failed to run git rev-parse")?;
    if !out.status.success() {
        bail!(
            "not a git repository: {} ({})",
            dir,
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let root = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    Ok(PathBuf::from(root))
}

/// Resolves the primary repository root via `--git-common-dir` so creating a worktree
/// from inside an existing linked worktree never nests `<wt>-worktrees/`.
pub fn primary_repo_root(dir: &str) -> Result<PathBuf> {
    let out = Command::new("git")
        .args(["-C", dir, "rev-parse", "--git-common-dir"])
        .stdin(Stdio::null())
        .output()
        .context("failed to run git rev-parse --git-common-dir")?;
    if !out.status.success() {
        return repo_root(dir);
    }
    let raw = String::from_utf8_lossy(&out.stdout).trim().to_owned();
    if raw.is_empty() {
        return repo_root(dir);
    }
    let common_path = {
        let p = PathBuf::from(&raw);
        let joined = if p.is_absolute() {
            p
        } else {
            Path::new(dir).join(p)
        };
        std::fs::canonicalize(&joined).unwrap_or(joined)
    };
    if common_path.file_name().and_then(|s| s.to_str()) == Some(".git")
        && let Some(parent) = common_path.parent()
    {
        return Ok(parent.to_path_buf());
    }
    repo_root(dir)
}

fn branch_exists(repo_root: &str, branch: &str) -> bool {
    let ref_name = format!("refs/heads/{branch}");
    Command::new("git")
        .args(["-C", repo_root, "show-ref", "--verify", "--quiet", &ref_name])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Creates a git worktree at `<primary-repo>-worktrees/<slug>` on a fresh unique branch `ag/<slug>`.
pub fn create_worktree(dir: &str, name: &str, id_suffix: &str) -> Result<WorktreeInfo> {
    let root = primary_repo_root(dir)?;
    let repo_name = root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "repo".to_owned());
    let parent = root.parent().unwrap_or_else(|| Path::new("/tmp"));
    let wt_base = parent.join(format!("{repo_name}-worktrees"));
    std::fs::create_dir_all(&wt_base)?;

    let root_str = root.to_string_lossy().into_owned();
    let slug = sanitize_slug(name);

    let mut chosen: Option<(PathBuf, String)> = None;
    for n in 1u32..=100 {
        let (dir_name, br) = if n == 1 {
            (slug.clone(), format!("ag/{slug}"))
        } else {
            (format!("{slug}-{n}"), format!("ag/{slug}-{n}"))
        };
        let cand = wt_base.join(&dir_name);
        if !cand.exists() && !branch_exists(&root_str, &br) {
            chosen = Some((cand, br));
            break;
        }
    }
    let (candidate, branch) = chosen.unwrap_or_else(|| {
        let short: String = id_suffix.chars().take(6).collect();
        (
            wt_base.join(format!("{slug}-{short}")),
            format!("ag/{slug}-{short}"),
        )
    });

    let wt_str = candidate.to_string_lossy().into_owned();

    let out = Command::new("git")
        .args(["-C", &root_str, "worktree", "add", "-b", &branch, &wt_str])
        .stdin(Stdio::null())
        .output()
        .context("failed to run git worktree add")?;

    if !out.status.success() {
        bail!(
            "git worktree add failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }

    Ok(WorktreeInfo {
        worktree_dir: wt_str,
        branch,
        repo_root: root_str,
    })
}

/// Best-effort worktree cleanup: refuses dirty worktrees unless `force` is true.
/// Prunes stale worktree metadata and deletes the branch safely (`branch -d`, merged/unmodified only).
pub fn remove_worktree(repo_root: &str, worktree_dir: &str, branch: Option<&str>, force: bool) {
    let mut args = vec!["-C", repo_root, "worktree", "remove"];
    if force {
        args.push("--force");
    }
    args.push(worktree_dir);
    let removed = Command::new("git")
        .args(&args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());

    let _ = Command::new("git")
        .args(["-C", repo_root, "worktree", "prune"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();

    if (removed || force)
        && let Some(b) = branch.map(str::trim).filter(|s| !s.is_empty())
    {
        let _ = Command::new("git")
            .args(["-C", repo_root, "branch", "-d", b])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

fn has_head_commit(root_str: &str) -> bool {
    Command::new("git")
        .args(["-C", root_str, "rev-parse", "--verify", "--quiet", "HEAD"])
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success())
}

/// Runs `git` with a hard byte cap and wall-clock timeout, killing the child if exceeded.
/// Returns `(exit_success, stdout_bytes, truncated)`.
fn run_git_bounded(args: &[&str], max_bytes: usize, timeout: Duration) -> Result<(bool, Vec<u8>, bool)> {
    let mut child = Command::new("git")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .context("failed to spawn git")?;

    let mut stdout = child
        .stdout
        .take()
        .context("failed to capture git stdout")?;
    let fd = stdout.as_raw_fd();
    let deadline = Instant::now() + timeout;

    let mut buf = Vec::with_capacity(16 * 1024);
    let mut chunk = [0u8; 16 * 1024];
    let mut truncated = false;
    let mut killed = false;

    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            truncated = true;
            killed = true;
            break;
        }
        let mut pfd = libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let timeout_ms = remaining.as_millis().clamp(1, i32::MAX as u128) as libc::c_int;
        let rc = unsafe { libc::poll(&mut pfd, 1, timeout_ms) };
        if rc == 0 {
            truncated = true;
            killed = true;
            break;
        }
        if rc < 0 {
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            break;
        }
        match stdout.read(&mut chunk) {
            Ok(0) => break,
            Ok(n) => {
                if buf.len().saturating_add(n) > max_bytes {
                    let take = max_bytes.saturating_sub(buf.len());
                    buf.extend_from_slice(&chunk[..take]);
                    truncated = true;
                    killed = true;
                    break;
                }
                buf.extend_from_slice(&chunk[..n]);
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(_) => break,
        }
    }
    drop(stdout);

    if killed {
        let _ = child.kill();
        let _ = child.wait();
        return Ok((true, buf, true));
    }

    let exit_ok = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                if Instant::now() >= deadline {
                    let _ = child.kill();
                    let _ = child.wait();
                    truncated = true;
                    break true;
                }
                std::thread::sleep(Duration::from_millis(15));
            }
            Err(_) => break false,
        }
    };

    Ok((exit_ok, buf, truncated))
}

/// Captures uncommitted tracked + untracked changes for inline diff review.
pub fn collect_session_diff(session_id: &str, dir: &str) -> Result<SessionDiff> {
    let root = repo_root(dir)?;
    let root_str = root.to_string_lossy().into_owned();

    let rev_parse_branch = Command::new("git")
        .args(["-C", &root_str, "rev-parse", "--abbrev-ref", "HEAD"])
        .stdin(Stdio::null())
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .filter(|b| !b.is_empty());

    let has_head = rev_parse_branch.is_some();
    let branch = rev_parse_branch
        .or_else(|| {
            Command::new("git")
                .args(["-C", &root_str, "symbolic-ref", "--short", "HEAD"])
                .stdin(Stdio::null())
                .output()
                .ok()
                .filter(|o| o.status.success())
                .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
                .filter(|b| !b.is_empty())
        })
        .unwrap_or_else(|| "HEAD".to_owned());

    let diff_target = if has_head || has_head_commit(&root_str) {
        "HEAD"
    } else {
        EMPTY_TREE_HASH
    };

    let (diff_ok, raw_bytes, mut truncated) = run_git_bounded(
        &[
            "-c",
            "core.quotepath=false",
            "-C",
            &root_str,
            "diff",
            diff_target,
            "--unified=4",
            "--no-color",
            "--no-ext-diff",
        ],
        MAX_DIFF_BYTES,
        GIT_DIFF_TIMEOUT,
    )?;

    let mut raw_diff = if diff_ok {
        String::from_utf8_lossy(&raw_bytes).into_owned()
    } else {
        String::new()
    };
    if truncated && let Some(last_nl) = raw_diff.rfind('\n') {
        raw_diff.truncate(last_nl + 1);
    }

    let (mut files, parse_truncated, mut total_lines) =
        parse_unified_diff_bounded(&raw_diff, MAX_DIFF_FILES, MAX_DIFF_LINES);
    truncated |= parse_truncated;

    // Include untracked files (NUL-delimited; filter out >64 KiB / binary BEFORE capping at 24).
    if let Ok((true, mut untracked_bytes, ls_trunc)) = run_git_bounded(
        &[
            "-c",
            "core.quotepath=false",
            "-C",
            &root_str,
            "ls-files",
            "--others",
            "--exclude-standard",
            "-z",
        ],
        MAX_DIFF_BYTES,
        GIT_DIFF_TIMEOUT,
    ) {
        if ls_trunc {
            truncated = true;
            if let Some(last_nul) = untracked_bytes.iter().rposition(|&b| b == 0) {
                untracked_bytes.truncate(last_nul);
            } else {
                untracked_bytes.clear();
            }
        }
        let mut added_untracked = 0usize;
        for entry in untracked_bytes.split(|&b| b == 0) {
            if entry.is_empty() {
                continue;
            }
            let rel = String::from_utf8_lossy(entry);
            let full = root.join(rel.as_ref());
            let Ok(meta) = std::fs::metadata(&full) else {
                continue;
            };
            if !meta.is_file() || meta.len() > 64 * 1024 {
                continue;
            }
            let Ok(bytes) = std::fs::read(&full) else {
                continue;
            };
            if bytes.contains(&0) {
                continue;
            }

            if added_untracked >= MAX_UNTRACKED_FILES
                || files.len() >= MAX_DIFF_FILES
                || total_lines >= MAX_DIFF_LINES
            {
                truncated = true;
                break;
            }

            let content = String::from_utf8_lossy(&bytes);
            let remaining_lines = MAX_DIFF_LINES.saturating_sub(total_lines).min(500);
            let mut lines = Vec::new();
            let mut line_iter = content.lines();
            for (idx, line) in line_iter.by_ref().take(remaining_lines).enumerate() {
                lines.push(DiffLine {
                    kind: DiffLineKind::Add,
                    old_line: None,
                    new_line: Some((idx + 1) as u32),
                    text: line.to_owned(),
                });
            }
            if line_iter.next().is_some() {
                truncated = true;
            }
            let additions = lines.len();
            total_lines += additions;
            added_untracked += 1;
            files.push(DiffFile {
                path: rel.into_owned(),
                status: "new".to_owned(),
                additions,
                deletions: 0,
                lines,
            });
        }
    }

    Ok(SessionDiff {
        session_id: session_id.to_owned(),
        repo_root: root_str,
        branch,
        files,
        truncated,
        host_id: String::new(),
    })
}

fn parse_diff_git_header_path(rest: &str) -> String {
    // Common case: `a/<path> b/<path>` where old and new paths are identical (even with spaces).
    if let Some(after_a) = rest.strip_prefix("a/") {
        let len = after_a.len();
        if len >= 3 && (len - 3).is_multiple_of(2) {
            let half = (len - 3) / 2;
            if after_a.is_char_boundary(half)
                && after_a[half..].starts_with(" b/")
                && after_a[..half] == after_a[half + 3..]
            {
                return after_a[..half].to_owned();
            }
        }
    }
    rest.rsplit_once(" b/")
        .map(|(_, b)| b)
        .unwrap_or(rest)
        .trim()
        .to_owned()
}

#[cfg(test)]
pub fn parse_unified_diff(raw: &str) -> Vec<DiffFile> {
    parse_unified_diff_bounded(raw, usize::MAX, usize::MAX).0
}

fn parse_unified_diff_bounded(
    raw: &str,
    max_files: usize,
    max_lines: usize,
) -> (Vec<DiffFile>, bool, usize) {
    let mut files: Vec<DiffFile> = Vec::new();
    let mut cur: Option<DiffFile> = None;
    let mut in_hunk = false;
    let mut old_ln: u32 = 0;
    let mut new_ln: u32 = 0;
    let mut total_lines: usize = 0;
    let mut truncated = false;

    for line in raw.lines() {
        if let Some(rest) = line.strip_prefix("diff --git ") {
            if let Some(f) = cur.take() {
                files.push(f);
            }
            if files.len() >= max_files || total_lines >= max_lines {
                truncated = true;
                break;
            }
            in_hunk = false;
            let path = parse_diff_git_header_path(rest);
            cur = Some(DiffFile {
                path,
                status: "mod".to_owned(),
                additions: 0,
                deletions: 0,
                lines: Vec::new(),
            });
            continue;
        }
        let Some(f) = cur.as_mut() else {
            continue;
        };

        if let Some(after_at) = line.strip_prefix("@@ ") {
            if total_lines >= max_lines {
                truncated = true;
                break;
            }
            in_hunk = true;
            let (o, n) = parse_hunk_header(after_at);
            old_ln = o;
            new_ln = n;
            f.lines.push(DiffLine {
                kind: DiffLineKind::Hunk,
                old_line: None,
                new_line: None,
                text: line.to_owned(),
            });
            total_lines += 1;
            continue;
        }

        if !in_hunk {
            if line.starts_with("new file mode") {
                f.status = "add".to_owned();
            } else if line.starts_with("deleted file mode") {
                f.status = "del".to_owned();
            } else if let Some(p) = line.strip_prefix("+++ b/") {
                f.path = p.trim_end_matches('\t').to_owned();
            } else if let Some(p) = line.strip_prefix("--- a/")
                && f.status == "del"
            {
                f.path = p.trim_end_matches('\t').to_owned();
            } else if let Some(p) = line.strip_prefix("rename to ") {
                f.path = p.to_owned();
            }
            continue;
        }

        if line.starts_with("\\ No newline") {
            continue;
        }

        if total_lines >= max_lines {
            truncated = true;
            break;
        }

        if let Some(text) = line.strip_prefix('+') {
            f.additions += 1;
            f.lines.push(DiffLine {
                kind: DiffLineKind::Add,
                old_line: None,
                new_line: Some(new_ln),
                text: text.to_owned(),
            });
            new_ln += 1;
            total_lines += 1;
        } else if let Some(text) = line.strip_prefix('-') {
            f.deletions += 1;
            f.lines.push(DiffLine {
                kind: DiffLineKind::Del,
                old_line: Some(old_ln),
                new_line: None,
                text: text.to_owned(),
            });
            old_ln += 1;
            total_lines += 1;
        } else if let Some(text) = line.strip_prefix(' ') {
            f.lines.push(DiffLine {
                kind: DiffLineKind::Context,
                old_line: Some(old_ln),
                new_line: Some(new_ln),
                text: text.to_owned(),
            });
            old_ln += 1;
            new_ln += 1;
            total_lines += 1;
        }
    }
    if let Some(f) = cur.take() {
        files.push(f);
    }
    (files, truncated, total_lines)
}

fn parse_hunk_header(after_at: &str) -> (u32, u32) {
    // Format: `-12,7 +14,9 @@ ...`
    let mut parts = after_at.split_whitespace();
    let old_part = parts.next().unwrap_or("-1");
    let new_part = parts.next().unwrap_or("+1");
    let old_start = old_part
        .trim_start_matches('-')
        .split(',')
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1);
    let new_start = new_part
        .trim_start_matches('+')
        .split(',')
        .next()
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(1);
    (old_start, new_start)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_unified_diff_line_numbers_and_counts() {
        let diff = "\
diff --git a/src/lib.rs b/src/lib.rs
index 1111111..2222222 100644
--- a/src/lib.rs
+++ b/src/lib.rs
@@ -10,3 +10,4 @@ fn main() {
 let a = 1;
-let b = 2;
+let b = 3;
+let c = 4;
";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "src/lib.rs");
        assert_eq!(files[0].additions, 2);
        assert_eq!(files[0].deletions, 1);
        assert_eq!(files[0].lines[1].old_line, Some(10));
        assert_eq!(files[0].lines[3].new_line, Some(11));
        assert_eq!(files[0].lines[4].new_line, Some(12));
    }

    #[test]
    fn preserves_sql_lua_comments_and_increment_lines_inside_hunks_and_spaced_paths() {
        let diff = "\
diff --git a/my dir/query b.sql b/my dir/query b.sql
index 1111111..2222222 100644
--- a/my dir/query b.sql\t
+++ b/my dir/query b.sql\t
@@ -1,3 +1,3 @@
--- old sql comment
+-- new sql comment
-++ old_counter
+++ new_counter
 SELECT 1;
";
        let files = parse_unified_diff(diff);
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].path, "my dir/query b.sql");
        assert_eq!(files[0].deletions, 2);
        assert_eq!(files[0].additions, 2);
        assert_eq!(files[0].lines[1].kind, DiffLineKind::Del);
        assert_eq!(files[0].lines[1].text, "-- old sql comment");
        assert_eq!(files[0].lines[2].kind, DiffLineKind::Add);
        assert_eq!(files[0].lines[2].text, "-- new sql comment");
        assert_eq!(files[0].lines[3].kind, DiffLineKind::Del);
        assert_eq!(files[0].lines[3].text, "++ old_counter");
        assert_eq!(files[0].lines[4].kind, DiffLineKind::Add);
        assert_eq!(files[0].lines[4].text, "++ new_counter");
    }

    #[test]
    fn unborn_head_and_worktree_uniquification_and_cleanup() {
        let base = std::env::temp_dir().join(format!(
            "velterm-git-test-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let repo = base.join("demo");
        std::fs::create_dir_all(&repo).unwrap();
        let repo_str = repo.to_string_lossy().into_owned();

        assert!(
            Command::new("git")
                .args(["-C", &repo_str, "init", "-q"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["-C", &repo_str, "config", "user.email", "t@example.com"])
                .status()
                .unwrap()
                .success()
        );
        assert!(
            Command::new("git")
                .args(["-C", &repo_str, "config", "user.name", "Test"])
                .status()
                .unwrap()
                .success()
        );

        // Staged file on unborn HEAD must appear in collect_session_diff!
        std::fs::write(repo.join("staged.sql"), "-- comment\nSELECT 1;\n").unwrap();
        assert!(
            Command::new("git")
                .args(["-C", &repo_str, "add", "staged.sql"])
                .status()
                .unwrap()
                .success()
        );
        // Binary untracked file + text untracked file: binary skipped, text included.
        std::fs::write(repo.join("bin.dat"), b"\x00\x01\x02").unwrap();
        std::fs::write(repo.join("new file.txt"), "hello world\n").unwrap();

        let diff = collect_session_diff("s1", &repo_str).unwrap();
        assert!(diff.files.iter().any(|f| f.path == "staged.sql"));
        assert!(diff.files.iter().any(|f| f.path == "new file.txt"));
        assert!(!diff.files.iter().any(|f| f.path == "bin.dat"));

        // Commit so we can test worktrees.
        assert!(
            Command::new("git")
                .args(["-C", &repo_str, "commit", "-q", "-m", "init"])
                .status()
                .unwrap()
                .success()
        );

        let wt1 = create_worktree(&repo_str, "feat", "aaaa").unwrap();
        assert_eq!(wt1.branch, "ag/feat");
        assert_eq!(wt1.repo_root, std::fs::canonicalize(&repo).unwrap().to_string_lossy());

        // Creating a worktree from INSIDE wt1 must resolve primary repo root (no nested -worktrees)
        // AND uniquify branch to `ag/feat-2` instead of reusing `ag/feat`!
        let wt2 = create_worktree(&wt1.worktree_dir, "feat", "bbbb").unwrap();
        assert_eq!(wt2.branch, "ag/feat-2");
        assert_eq!(wt2.repo_root, wt1.repo_root);
        assert!(!wt2.worktree_dir.contains("feat-worktrees"));

        // Clean removal prunes worktree and safely deletes unmodified branch.
        remove_worktree(&wt2.repo_root, &wt2.worktree_dir, Some(&wt2.branch), false);
        assert!(!Path::new(&wt2.worktree_dir).exists());
        assert!(!branch_exists(&wt2.repo_root, &wt2.branch));

        remove_worktree(&wt1.repo_root, &wt1.worktree_dir, Some(&wt1.branch), false);
        let _ = std::fs::remove_dir_all(&base);
    }
}
