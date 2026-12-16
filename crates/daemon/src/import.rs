//! Fast, zero-crate discovery of recent Claude Code (`claude`) and Antigravity (`agy`) sessions.
//!
//! - **Claude Code**: scans `~/.claude/projects/*/*.jsonl` sorted by mtime, reading only the
//!   head + tail 64 KiB of each file (handles 400+ MB logs in < 1 ms) plus `~/.claude/history.jsonl`
//!   fallback metadata.
//! - **Antigravity (`agy`)**: queries `~/.gemini/antigravity-cli/conversation_summaries.db`
//!   read-only via `dlopen("libsqlite3.so.0")` (skipping subagents where `parent_conversation_id != ''`
//!   or `nesting_depth > 0`), with pure-file fallback to `~/.gemini/antigravity-cli/history.jsonl`.

use velterm_core::model::{ExternalSession, Session, home_dir, short_id_prefix};
use velterm_core::tools::normalize_tool_id;
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString, c_char, c_int, c_void};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

const HEAD_TAIL_BYTES: usize = 64 * 1024;
const HISTORY_TAIL_BYTES: usize = 2 * 1024 * 1024;

pub fn discover_external(
    tool_filter: Option<&str>,
    limit: usize,
    exclude_imported: bool,
    existing: &[Session],
) -> Vec<ExternalSession> {
    let limit = limit.clamp(1, 200);
    let norm = tool_filter
        .map(str::trim)
        .filter(|s| !s.is_empty() && !s.eq_ignore_ascii_case("all"))
        .map(normalize_tool_id);

    let imported: HashSet<(&str, &str)> = existing
        .iter()
        .filter_map(|s| {
            s.agent_session_id
                .as_deref()
                .map(|ext| (s.tool.as_str(), ext))
        })
        .collect();

    let scan_limit = if exclude_imported {
        limit.saturating_add(imported.len()).min(200)
    } else {
        limit
    };

    let want_claude = matches!(norm, None | Some("claude"));
    let want_agy = matches!(norm, None | Some("agy"));

    let mut out = Vec::new();
    if want_claude {
        out.extend(discover_claude(scan_limit));
    }
    if want_agy {
        out.extend(discover_agy(scan_limit));
    }

    finalize_discovered(out, &imported, limit, exclude_imported)
}

fn finalize_discovered(
    mut out: Vec<ExternalSession>,
    imported: &HashSet<(&str, &str)>,
    limit: usize,
    exclude_imported: bool,
) -> Vec<ExternalSession> {
    for item in &mut out {
        item.already_imported = imported.contains(&(item.tool.as_str(), item.external_id.as_str()));
    }
    if exclude_imported {
        out.retain(|item| !item.already_imported);
    }
    out.sort_by(|a, b| {
        b.updated_at
            .cmp(&a.updated_at)
            .then_with(|| a.title.cmp(&b.title))
    });
    out.truncate(limit);
    out
}

// ---------------------------------------------------------------------------
// Claude Code discovery (`~/.claude/projects/*/*.jsonl` + `~/.claude/history.jsonl`)
// ---------------------------------------------------------------------------

#[derive(Default)]
struct HistoryFallback {
    directory: String,
    display: String,
    updated_at: u64,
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

fn load_claude_history(home: &Path) -> HashMap<String, HistoryFallback> {
    let mut map: HashMap<String, HistoryFallback> = HashMap::new();
    let Some(text) = read_tail_text(&home.join(".claude/history.jsonl"), HISTORY_TAIL_BYTES) else {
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
        let Some(sid) = v.get("sessionId").and_then(Value::as_str) else {
            continue;
        };
        if sid.is_empty() {
            continue;
        }
        let ts = v
            .get("timestamp")
            .and_then(Value::as_u64)
            .map(|ms| ms / 1000)
            .unwrap_or(0);
        let project = v
            .get("project")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let display = v
            .get("display")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();

        let entry = map.entry(sid.to_owned()).or_default();
        if !project.is_empty() {
            entry.directory = project.to_owned();
        }
        if ts >= entry.updated_at {
            entry.updated_at = ts;
        }
        if entry.display.is_empty() && !display.is_empty() && !display.starts_with('/') {
            let clean = clean_prompt_text(display);
            if !clean.is_empty() {
                entry.display = clean;
            }
        }
    }
    map
}

fn discover_claude(limit: usize) -> Vec<ExternalSession> {
    let home = home_dir();
    let projects_dir = home.join(".claude/projects");
    let Ok(project_entries) = std::fs::read_dir(&projects_dir) else {
        return Vec::new();
    };

    let mut files: Vec<(PathBuf, u64, u64)> = Vec::new();
    for proj in project_entries.flatten() {
        let ppath = proj.path();
        if !ppath.is_dir() {
            continue;
        }
        let Ok(entries) = std::fs::read_dir(&ppath) else {
            continue;
        };
        for entry in entries.flatten() {
            let fpath = entry.path();
            if fpath.extension().and_then(|s| s.to_str()) != Some("jsonl") {
                continue;
            }
            let Ok(meta) = entry.metadata() else {
                continue;
            };
            if !meta.is_file() || meta.len() == 0 {
                continue;
            }
            let mtime = meta
                .modified()
                .ok()
                .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
                .map(|d| d.as_secs())
                .unwrap_or(0);
            files.push((fpath, mtime, meta.len()));
        }
    }

    files.sort_by_key(|a| std::cmp::Reverse(a.1));
    let history = load_claude_history(&home);
    let home_str = home.to_string_lossy().into_owned();

    let mut seen = HashSet::new();
    let mut results = Vec::new();
    for (path, mtime, file_len) in files.into_iter().take(limit.saturating_mul(2).max(20)) {
        let Some(stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        if stem.starts_with("agent-")
            || stem.chars().count() < 8
            || stem.contains(' ')
            || !seen.insert(stem.to_owned())
        {
            continue;
        }
        let Some(parsed) = parse_claude_jsonl_head_tail(&path, file_len) else {
            continue;
        };
        if parsed.is_sidechain_only() {
            continue;
        }
        let hist = history.get(stem);
        let directory = parsed
            .cwd
            .filter(|s| !s.is_empty())
            .or_else(|| hist.map(|h| h.directory.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_else(|| home_str.clone());

        let preview = parsed
            .first_user
            .or_else(|| hist.map(|h| h.display.clone()).filter(|s| !s.is_empty()))
            .unwrap_or_default();

        let title = parsed
            .title
            .filter(|s| !s.is_empty())
            .or_else(|| (!preview.is_empty()).then(|| truncate_chars(&preview, 68)))
            .unwrap_or_default();

        if title.is_empty() && file_len < 1024 {
            continue;
        }
        let final_title = if title.is_empty() {
            format!("claude-{}", short_id_prefix(stem))
        } else {
            truncate_chars(&title, 72)
        };

        results.push(ExternalSession {
            tool: "claude".to_owned(),
            external_id: stem.to_owned(),
            title: final_title,
            preview: truncate_chars(&preview, 110),
            directory,
            updated_at: mtime.max(hist.map(|h| h.updated_at).unwrap_or(0)),
            already_imported: false,
            host_id: String::new(),
        });
        if results.len() >= limit {
            break;
        }
    }

    results
}

#[derive(Default)]
struct ClaudeParsed {
    cwd: Option<String>,
    title: Option<String>,
    first_user: Option<String>,
    saw_sidechain_true: bool,
    saw_sidechain_false: bool,
}

impl ClaudeParsed {
    fn is_sidechain_only(&self) -> bool {
        self.saw_sidechain_true && !self.saw_sidechain_false
    }
}

fn parse_claude_jsonl_head_tail(path: &Path, file_len: u64) -> Option<ClaudeParsed> {
    let mut f = File::open(path).ok()?;
    let head_len = (file_len as usize).min(HEAD_TAIL_BYTES);
    let mut head_buf = vec![0u8; head_len];
    f.read_exact(&mut head_buf).ok()?;
    let head_str = String::from_utf8_lossy(&head_buf);

    let tail_str = if (file_len as usize) > HEAD_TAIL_BYTES {
        let start = file_len.saturating_sub(HEAD_TAIL_BYTES as u64);
        f.seek(SeekFrom::Start(start)).ok()?;
        let mut tail_buf = Vec::with_capacity(HEAD_TAIL_BYTES);
        f.read_to_end(&mut tail_buf).ok()?;
        let raw = String::from_utf8_lossy(&tail_buf).into_owned();
        if let Some(nl) = raw.find('\n') {
            raw[nl + 1..].to_owned()
        } else {
            String::new()
        }
    } else {
        String::new()
    };

    Some(parse_claude_chunks(&head_str, &tail_str))
}

fn parse_claude_chunks(head: &str, tail: &str) -> ClaudeParsed {
    let mut parsed = ClaudeParsed::default();
    let mut title_rank: u8 = 0; // 1=summary, 2=agentName, 3=aiTitle, 4=customTitle

    for chunk in [head, tail] {
        for line in chunk.lines() {
            let trimmed = line.trim();
            if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
                continue;
            }
            let Ok(v) = serde_json::from_str::<Value>(trimmed) else {
                continue;
            };
            match v.get("isSidechain").and_then(Value::as_bool) {
                Some(true) => parsed.saw_sidechain_true = true,
                Some(false) => parsed.saw_sidechain_false = true,
                None => {}
            }
            if parsed.cwd.is_none()
                && let Some(cwd) = v.get("cwd").and_then(Value::as_str)
                && !cwd.trim().is_empty()
            {
                parsed.cwd = Some(cwd.trim().to_owned());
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
                        parsed.title = Some(clean);
                        title_rank = rank;
                    }
                }
            }

            if parsed.first_user.is_none()
                && v.get("type").and_then(Value::as_str) == Some("user")
                && !v.get("isMeta").and_then(Value::as_bool).unwrap_or(false)
                && let Some(msg) = v.get("message")
                && let Some(raw_text) = extract_claude_message_text(msg)
            {
                let clean = clean_prompt_text(&raw_text);
                if !clean.is_empty() {
                    parsed.first_user = Some(clean);
                }
            }
        }
    }

    parsed
}

fn extract_claude_message_text(msg: &Value) -> Option<String> {
    let content = msg.get("content")?;
    if let Some(s) = content.as_str() {
        return Some(s.to_owned());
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

// ---------------------------------------------------------------------------
// Antigravity (`agy`) discovery (`conversation_summaries.db` via dlopen + `history.jsonl`)
// ---------------------------------------------------------------------------

fn load_agy_history(home: &Path) -> HashMap<String, HistoryFallback> {
    let mut map: HashMap<String, HistoryFallback> = HashMap::new();
    let Some(text) = read_tail_text(
        &home.join(".gemini/antigravity-cli/history.jsonl"),
        HISTORY_TAIL_BYTES,
    ) else {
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
        let ts = v
            .get("timestamp")
            .and_then(Value::as_u64)
            .map(|ms| ms / 1000)
            .unwrap_or(0);
        let ws = v
            .get("workspace")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let display = v
            .get("display")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim();
        let is_slash = v.get("type").and_then(Value::as_str) == Some("slash_command")
            || display.starts_with('/');

        let entry = map.entry(cid.to_owned()).or_default();
        if !ws.is_empty() {
            entry.directory = ws.to_owned();
        }
        if ts >= entry.updated_at {
            entry.updated_at = ts;
        }
        if entry.display.is_empty() && !display.is_empty() && !is_slash {
            let clean = clean_prompt_text(display);
            if !clean.is_empty() {
                entry.display = clean;
            }
        }
    }
    map
}

fn discover_agy(limit: usize) -> Vec<ExternalSession> {
    let home = home_dir();
    let home_str = home.to_string_lossy().into_owned();
    let history = load_agy_history(&home);
    let db_path = home.join(".gemini/antigravity-cli/conversation_summaries.db");

    if db_path.is_file()
        && let Some(rows) = query_agy_sqlite(&db_path, limit)
    {
        let mut out = Vec::with_capacity(rows.len());
        for row in rows {
            let hist = history.get(&row.id);
            let dir = parse_workspace_uris(&row.workspace_uris)
                .or_else(|| hist.map(|h| h.directory.clone()).filter(|s| !s.is_empty()))
                .unwrap_or_else(|| home_str.clone());
            let clean_title = clean_single_line(&row.title);
            let clean_preview = clean_prompt_text(&row.preview);
            let hist_display = hist.map(|h| h.display.as_str()).unwrap_or("");

            let title = if !clean_title.is_empty() && clean_title != "(untitled)" {
                truncate_chars(&clean_title, 72)
            } else if !clean_preview.is_empty() {
                truncate_chars(&clean_preview, 72)
            } else if !hist_display.is_empty() {
                truncate_chars(hist_display, 72)
            } else {
                format!("agy-{}", short_id_prefix(&row.id))
            };

            let preview = if !clean_preview.is_empty() {
                truncate_chars(&clean_preview, 110)
            } else {
                truncate_chars(hist_display, 110)
            };

            let updated = parse_utc_datetime(&row.last_modified)
                .unwrap_or(0)
                .max(hist.map(|h| h.updated_at).unwrap_or(0));

            out.push(ExternalSession {
                tool: "agy".to_owned(),
                external_id: row.id,
                title,
                preview,
                directory: dir,
                updated_at: updated,
                already_imported: false,
                host_id: String::new(),
            });
        }
        return out;
    }

    // Pure-file fallback using `~/.gemini/antigravity-cli/history.jsonl`
    let mut out: Vec<ExternalSession> = history
        .into_iter()
        .map(|(cid, h)| {
            let title = if !h.display.is_empty() {
                truncate_chars(&h.display, 72)
            } else {
                format!("agy-{}", short_id_prefix(&cid))
            };
            ExternalSession {
                tool: "agy".to_owned(),
                external_id: cid,
                title,
                preview: truncate_chars(&h.display, 110),
                directory: if h.directory.is_empty() {
                    home_str.clone()
                } else {
                    h.directory
                },
                updated_at: h.updated_at,
                already_imported: false,
                host_id: String::new(),
            }
        })
        .collect();
    out.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
    out.truncate(limit);
    out
}

struct AgyRow {
    id: String,
    title: String,
    preview: String,
    workspace_uris: String,
    last_modified: String,
}

type SqliteOpenV2 =
    unsafe extern "C" fn(*const c_char, *mut *mut c_void, c_int, *const c_char) -> c_int;
type SqliteBusyTimeout = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type SqlitePrepareV2 = unsafe extern "C" fn(
    *mut c_void,
    *const c_char,
    c_int,
    *mut *mut c_void,
    *mut *const c_char,
) -> c_int;
type SqliteBindInt64 = unsafe extern "C" fn(*mut c_void, c_int, i64) -> c_int;
type SqliteStep = unsafe extern "C" fn(*mut c_void) -> c_int;
type SqliteColumnText = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
type SqliteFinalize = unsafe extern "C" fn(*mut c_void) -> c_int;
type SqliteClose = unsafe extern "C" fn(*mut c_void) -> c_int;

struct SqliteLib {
    open_v2: SqliteOpenV2,
    busy_timeout: SqliteBusyTimeout,
    prepare_v2: SqlitePrepareV2,
    bind_int64: SqliteBindInt64,
    step: SqliteStep,
    column_text: SqliteColumnText,
    finalize: SqliteFinalize,
    close: SqliteClose,
}

unsafe impl Send for SqliteLib {}
unsafe impl Sync for SqliteLib {}

static SQLITE_LIB: OnceLock<Option<SqliteLib>> = OnceLock::new();

fn load_sqlite_lib() -> Option<&'static SqliteLib> {
    SQLITE_LIB
        .get_or_init(|| unsafe {
            let lib_names: [&[u8]; 2] = [b"libsqlite3.so.0\0", b"libsqlite3.so\0"];
            let mut handle = std::ptr::null_mut();
            for name in lib_names {
                handle = libc::dlopen(name.as_ptr() as *const c_char, libc::RTLD_LAZY);
                if !handle.is_null() {
                    break;
                }
            }
            if handle.is_null() {
                return None;
            }

            macro_rules! load_sym {
                ($sym:literal, $ty:ty) => {{
                    let ptr = libc::dlsym(handle, concat!($sym, "\0").as_ptr() as *const c_char);
                    if ptr.is_null() {
                        libc::dlclose(handle);
                        return None;
                    }
                    std::mem::transmute::<*mut c_void, $ty>(ptr)
                }};
            }

            Some(SqliteLib {
                open_v2: load_sym!("sqlite3_open_v2", SqliteOpenV2),
                busy_timeout: load_sym!("sqlite3_busy_timeout", SqliteBusyTimeout),
                prepare_v2: load_sym!("sqlite3_prepare_v2", SqlitePrepareV2),
                bind_int64: load_sym!("sqlite3_bind_int64", SqliteBindInt64),
                step: load_sym!("sqlite3_step", SqliteStep),
                column_text: load_sym!("sqlite3_column_text", SqliteColumnText),
                finalize: load_sym!("sqlite3_finalize", SqliteFinalize),
                close: load_sym!("sqlite3_close", SqliteClose),
            })
        })
        .as_ref()
}

fn query_agy_sqlite(db_path: &Path, limit: usize) -> Option<Vec<AgyRow>> {
    const SQLITE_OK: c_int = 0;
    const SQLITE_ROW: c_int = 100;
    const SQLITE_DONE: c_int = 101;
    const SQLITE_OPEN_READONLY: c_int = 0x0000_0001;

    let lib = load_sqlite_lib()?;
    let path_c = CString::new(db_path.to_string_lossy().as_bytes()).ok()?;

    unsafe {
        let mut db: *mut c_void = std::ptr::null_mut();
        if (lib.open_v2)(
            path_c.as_ptr(),
            &mut db,
            SQLITE_OPEN_READONLY,
            std::ptr::null(),
        ) != SQLITE_OK
            || db.is_null()
        {
            if !db.is_null() {
                (lib.close)(db);
            }
            return None;
        }
        (lib.busy_timeout)(db, 300);

        let sql = CString::new(
            "SELECT conversation_id, title, preview, workspace_uris, last_modified_time \
             FROM conversation_summaries \
             WHERE (parent_conversation_id IS NULL OR parent_conversation_id = '') \
               AND (nesting_depth IS NULL OR nesting_depth = 0) \
               AND step_count > 0 \
             ORDER BY last_modified_time DESC \
             LIMIT ?",
        )
        .ok()?;

        let mut stmt: *mut c_void = std::ptr::null_mut();
        let rc = (lib.prepare_v2)(db, sql.as_ptr(), -1, &mut stmt, std::ptr::null_mut());
        if rc != SQLITE_OK || stmt.is_null() {
            (lib.close)(db);
            return None;
        }

        (lib.bind_int64)(stmt, 1, limit as i64);

        let col_str = |stmt: *mut c_void, idx: c_int| -> String {
            let p = (lib.column_text)(stmt, idx);
            if p.is_null() {
                String::new()
            } else {
                CStr::from_ptr(p).to_string_lossy().into_owned()
            }
        };

        let mut rows = Vec::new();
        let mut step_rc;
        loop {
            step_rc = (lib.step)(stmt);
            if step_rc != SQLITE_ROW {
                break;
            }
            let id = col_str(stmt, 0);
            if id.is_empty() {
                continue;
            }
            rows.push(AgyRow {
                id,
                title: col_str(stmt, 1),
                preview: col_str(stmt, 2),
                workspace_uris: col_str(stmt, 3),
                last_modified: col_str(stmt, 4),
            });
        }

        (lib.finalize)(stmt);
        (lib.close)(db);
        if step_rc != SQLITE_DONE {
            return None;
        }
        Some(rows)
    }
}

// ---------------------------------------------------------------------------
// Text, URI, and UTC timestamp helpers (zero extra crates)
// ---------------------------------------------------------------------------

fn parse_workspace_uris(raw: &str) -> Option<String> {
    let arr: Vec<String> = serde_json::from_str(raw).ok()?;
    for uri in arr {
        if let Some(rest) = uri.strip_prefix("file://") {
            let decoded = percent_decode(rest);
            if !decoded.is_empty() {
                return Some(decoded);
            }
        } else if uri.starts_with('/') {
            return Some(uri);
        }
    }
    None
}

fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(h), Some(l)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((h << 4) | l);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_nibble(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Parses `YYYY-MM-DD HH:MM:SS[.frac][Z|+HH:MM|-HH:MM]` (or `T` separator) into Unix epoch secs.
fn parse_utc_datetime(raw: &str) -> Option<u64> {
    let s = raw.trim();
    if !s.is_ascii() || s.len() < 19 {
        return None;
    }
    let b = s.as_bytes();
    if b[4] != b'-' || b[7] != b'-' || (b[10] != b' ' && b[10] != b'T') || b[13] != b':' || b[16] != b':' {
        return None;
    }
    let y: i64 = s[0..4].parse().ok()?;
    let m: u32 = s[5..7].parse().ok()?;
    let d: u32 = s[8..10].parse().ok()?;
    let hh: i64 = s[11..13].parse().ok()?;
    let mm: i64 = s[14..16].parse().ok()?;
    let ss: i64 = s[17..19].parse().ok()?;
    if y < 1970 || !(1..=12).contains(&m) || !(1..=31).contains(&d) {
        return None;
    }

    // Howard Hinnant's civil-from-days inverse algorithm (exact for proleptic Gregorian calendar).
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = y_adj.div_euclid(400);
    let yoe = (y_adj - era * 400) as u64;
    let m_adj = if m > 2 { m - 3 } else { m + 9 } as u64;
    let doy = (153 * m_adj + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + (doe as i64) - 719_468;

    let mut secs = days * 86_400 + hh * 3600 + mm * 60 + ss;

    // Optional timezone offset at end (`+HH:MM` or `-HH:MM`)
    let rest = &s[19..];
    if let Some(sign_pos) = rest.rfind(['+', '-']) {
        let tz = &rest[sign_pos..];
        if tz.len() >= 6 && tz.as_bytes()[3] == b':' {
            let sign: i64 = if tz.starts_with('+') { 1 } else { -1 };
            if let (Ok(tzh), Ok(tzm)) = (tz[1..3].parse::<i64>(), tz[4..6].parse::<i64>()) {
                secs -= sign * (tzh * 3600 + tzm * 60);
            }
        }
    }

    u64::try_from(secs).ok()
}

fn clean_single_line(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn clean_prompt_text(raw: &str) -> String {
    let mut text = raw.trim();
    if text.is_empty()
        || text.starts_with("<local-command-caveat>")
        || text.starts_with("<task-notification>")
        || text.starts_with("<system-reminder>")
        || text.starts_with("<command-name>")
    {
        return String::new();
    }
    // Strip agent-manager session naming preamble if present
    if let Some(idx) = text.find("Then do the task:") {
        text = text[idx + "Then do the task:".len()..].trim();
    } else if text.starts_with("First, run this exact shell command once")
        && let Some(pos) = text.find("\n\n")
    {
        text = text[pos + 2..].trim();
    }
    clean_single_line(text)
}

fn truncate_chars(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        return s.to_owned();
    }
    let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// Checks whether Claude Code has persisted `<session_uuid>.jsonl` under `~/.claude/projects/*/`.
/// Used by `ReviveSession` so a freshly spawned Claude session killed before its first message
/// launches with `--session-id <uuid>` instead of failing `claude --resume <uuid>`.
pub fn claude_session_exists_on_disk(session_uuid: &str) -> bool {
    let clean = session_uuid.trim();
    if clean.is_empty() || clean.contains('/') || clean.contains('\\') || clean.contains("..") {
        return false;
    }
    claude_session_exists_in_projects_dir(&home_dir().join(".claude/projects"), clean)
}

fn claude_session_exists_in_projects_dir(projects_dir: &Path, session_uuid: &str) -> bool {
    let Ok(entries) = std::fs::read_dir(projects_dir) else {
        return false;
    };
    let filename = format!("{session_uuid}.jsonl");
    for entry in entries.flatten() {
        let p = entry.path();
        if p.is_dir() && p.join(&filename).is_file() {
            return true;
        }
    }
    false
}

/// Inspects a live `agy` PTY process tree via `/proc` to discover its current active
/// conversation UUID from its per-process CLI log file (`/proc/<agy_pid>/fd/{1,2}`).
/// Returns the most recent conversation UUID streamed by that `agy` instance.
pub fn detect_live_agy_conversation_id(child_pid: i32) -> Option<String> {
    let agy_pid = find_descendant_pid_by_comm(child_pid, "agy", 2)?;
    let log_path = find_agy_log_fd(agy_pid)?;
    let tail = read_tail_text(&log_path, 64 * 1024)?;
    parse_agy_log_conversation_id(&tail)
}

fn read_proc_comm(pid: i32) -> Option<String> {
    let text = std::fs::read_to_string(format!("/proc/{pid}/comm")).ok()?;
    let trimmed = text.trim();
    (!trimmed.is_empty()).then(|| trimmed.to_owned())
}

fn find_descendant_pid_by_comm(root_pid: i32, target_comm: &str, max_depth: u8) -> Option<i32> {
    if root_pid <= 0 {
        return None;
    }
    if read_proc_comm(root_pid).as_deref() == Some(target_comm) {
        return Some(root_pid);
    }
    if max_depth == 0 {
        return None;
    }
    let children_txt =
        std::fs::read_to_string(format!("/proc/{root_pid}/task/{root_pid}/children")).ok()?;
    for tok in children_txt.split_whitespace() {
        let Ok(cpid) = tok.parse::<i32>() else {
            continue;
        };
        if let Some(found) = find_descendant_pid_by_comm(cpid, target_comm, max_depth - 1) {
            return Some(found);
        }
    }
    None
}

fn find_agy_log_fd(agy_pid: i32) -> Option<PathBuf> {
    for fd in [1u8, 2u8] {
        let Ok(target) = std::fs::read_link(format!("/proc/{agy_pid}/fd/{fd}")) else {
            continue;
        };
        let path_str = target.to_string_lossy();
        if path_str.ends_with(".log") && target.is_file() {
            return Some(target);
        }
    }
    None
}

fn is_uuid_like(tok: &str) -> bool {
    tok.len() >= 8
        && tok.contains('-')
        && tok.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn parse_agy_log_conversation_id(log_text: &str) -> Option<String> {
    const MARKERS: [&str; 4] = [
        "Streaming conversation ",
        "Starting conversation update stream for ",
        "Resuming conversation ",
        "Continuing newest free workspace conversation: ",
    ];
    for line in log_text.lines().rev() {
        for marker in MARKERS {
            let Some(pos) = line.find(marker) else {
                continue;
            };
            let rest = &line[pos + marker.len()..];
            let Some(raw_tok) = rest.split_whitespace().next() else {
                continue;
            };
            let tok = raw_tok.trim_end_matches([')', ',', '.', ';']);
            if is_uuid_like(tok) {
                return Some(tok.to_owned());
            }
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_claude_head_and_tail_titles_and_cwd() {
        let head = r#"{"type":"user","cwd":"/home/user/rail-freight","message":{"role":"user","content":"This session is already named. Then do the task:\n\nFix bridge placement"}}"#;
        let tail = "\n{\"type\":\"ai-title\",\"aiTitle\":\"Dynamic bridge placement\"}\n";
        let parsed = parse_claude_chunks(head, tail);
        assert_eq!(parsed.cwd.as_deref(), Some("/home/user/rail-freight"));
        assert_eq!(parsed.title.as_deref(), Some("Dynamic bridge placement"));
        assert_eq!(parsed.first_user.as_deref(), Some("Fix bridge placement"));
    }

    #[test]
    fn parses_workspace_uris_and_utc_timestamps() {
        assert_eq!(
            parse_workspace_uris(r#"["file:///home/user/my%20repo"]"#).as_deref(),
            Some("/home/user/my repo")
        );
        assert_eq!(
            parse_utc_datetime("2026-12-12 18:18:33.123456+00:00"),
            Some(1_797_099_513)
        );
        assert_eq!(parse_utc_datetime("1970-01-01 00:00:00+00:00"), Some(0));
    }

    #[test]
    fn non_ascii_utf8_ids_and_timestamps_never_panic() {
        assert_eq!(parse_utc_datetime("2026-12-12 18:18:🚀+00:00"), None);
        assert_eq!(parse_utc_datetime("2026-12-12 18:18:33😀"), None);
        assert_eq!(short_id_prefix("日本語セッションID"), "日本語セッション");
        assert_eq!(short_id_prefix("🚀🎉"), "🚀🎉");
    }

    #[test]
    fn claude_sidechain_and_exclude_imported_before_limit() {
        let sidechain = r#"{"type":"user","isSidechain":true,"cwd":"/tmp","message":{"role":"user","content":"subtask"}}"#;
        let parsed = parse_claude_chunks(sidechain, "");
        assert!(parsed.is_sidechain_only());

        let main = r#"{"type":"user","isSidechain":false,"cwd":"/tmp","message":{"role":"user","content":"real task"}}"#;
        let parsed_main = parse_claude_chunks(main, "");
        assert!(!parsed_main.is_sidechain_only());

        let items = vec![
            ExternalSession {
                tool: "claude".into(),
                external_id: "id-1".into(),
                title: "first".into(),
                updated_at: 300,
                ..Default::default()
            },
            ExternalSession {
                tool: "claude".into(),
                external_id: "id-2".into(),
                title: "second".into(),
                updated_at: 200,
                ..Default::default()
            },
            ExternalSession {
                tool: "claude".into(),
                external_id: "id-3".into(),
                title: "third".into(),
                updated_at: 100,
                ..Default::default()
            },
        ];
        let mut imported = HashSet::new();
        imported.insert(("claude", "id-1"));
        let filtered = finalize_discovered(items, &imported, 2, true);
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].external_id, "id-2");
        assert_eq!(filtered[1].external_id, "id-3");
    }

    #[test]
    fn parses_latest_agy_log_conversation_id_across_switches() {
        let log = "\
I1212 14:48:11.378 625 manager.go:1420] Full redraw completed (RerenderAll) for conversation  (epoch 0, items 1) in 2ms
I1212 14:48:14.923 1703 conversation_manager.go:1811] Streaming conversation 007418e9-e98a-435e-b8e8-66666cca9f4b
I1212 14:48:14.925 1703 server.go:1451] Starting conversation update stream for 007418e9-e98a-435e-b8e8-66666cca9f4b
I1212 15:02:00.100 1703 conversation_manager.go:1811] Streaming conversation 38bd0861-e2b9-41d6-a864-966f82ae1624
I1212 15:02:01.000 787 manager.go:1420] Full redraw completed (RerenderAll) for conversation  (epoch 0)
";
        assert_eq!(
            parse_agy_log_conversation_id(log).as_deref(),
            Some("38bd0861-e2b9-41d6-a864-966f82ae1624")
        );
        assert_eq!(parse_agy_log_conversation_id("no conversation here"), None);
    }

    #[test]
    fn claude_session_exists_checks_projects_subdir() {
        let root = std::env::temp_dir().join(format!(
            "velterm-claude-exists-{}",
            velterm_core::model::generate_id()
        ));
        let proj = root.join("-home-user-repo");
        std::fs::create_dir_all(&proj).unwrap();
        let uuid = "11111111-2222-4333-8444-555555555555";
        assert!(!claude_session_exists_in_projects_dir(&root, uuid));
        std::fs::write(proj.join(format!("{uuid}.jsonl")), "{}\n").unwrap();
        assert!(claude_session_exists_in_projects_dir(&root, uuid));
        let _ = std::fs::remove_dir_all(&root);
    }
}
