//! Images view (`Ctrl+Shift+I` / `:images`) support for `veltermui`.
//!
//! - `group_media`: a session's `ListMedia` items as files (grouped by path, every version)
//!   and screenshots from Claude (transcript images with no file on disk).
//! - `GalleryView`: selection, version and compare state plus its key handling.
//! - `read_media_response`: the `GetMedia` reader (one JSON header line, then raw bytes).
//! - `MediaWorker`: one background thread that fetches images over its own daemon
//!   connection into a per-process cache directory and composes compare-mode stage frames.
//! - `StageComposer`: sequences `vellum::stage::StageLoader` decodes for one or two images.

use std::collections::VecDeque;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::os::fd::RawFd;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use vellum::event::{
    KEY_C, KEY_DOWN, KEY_ESC, KEY_H, KEY_J, KEY_K, KEY_L, KEY_LEFT, KEY_O, KEY_Q, KEY_RIGHT,
    KEY_UP, KEY_Y, Modifiers,
};
use vellum::gpu::{STAGE_MAX_PIXELS, STAGE_TEX_DIM};
use vellum::waker::{Waker, WakerSender};
use velterm_core::model::MediaItem;
use velterm_core::protocol::{MEDIA_MAX_BYTES, Request, Response, socket_path};
use velterm_core::store::atomic_write_private;

/// Longest `GetMedia` header line accepted before the connection is treated as broken.
const MAX_HEADER_BYTES: u64 = 64 * 1024;
/// On-disk budget for fetched images in this process's cache directory.
const DISK_CACHE_MAX_BYTES: u64 = 128 * 1024 * 1024;
const DISK_CACHE_MAX_FILES: usize = 512;
const RPC_READ_TIMEOUT: Duration = Duration::from_secs(20);
const RPC_WRITE_TIMEOUT: Duration = Duration::from_secs(5);
/// Pixels between the two frames packed into the stage texture in compare mode.
const PACK_GAP: u32 = 2;

// ── Grouping ────────────────────────────────────────────────────────────────

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EntryKind {
    /// An image path: printed in terminal output, or read by Claude.
    File,
    /// A transcript image with no file on disk (screenshot, pasted image).
    Screenshot,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GalleryEntry {
    pub kind: EntryKind,
    /// Stable identity across refreshes: the path for files, the media id for screenshots.
    pub key: String,
    /// Every version, oldest first (`v1` .. `vN`).
    pub versions: Vec<MediaItem>,
}

impl GalleryEntry {
    pub fn newest_seq(&self) -> u64 {
        self.versions.last().map_or(0, |v| v.seq)
    }
}

/// Groups `ListMedia` items: files first (one entry per path, most recently changed first),
/// then screenshots from Claude (one entry per image, newest first). Versions are ordered
/// oldest first by `seq`.
pub fn group_media(items: &[MediaItem]) -> Vec<GalleryEntry> {
    let mut files: Vec<GalleryEntry> = Vec::new();
    let mut shots: Vec<GalleryEntry> = Vec::new();
    for item in items {
        if item.path.is_empty() {
            shots.push(GalleryEntry {
                kind: EntryKind::Screenshot,
                key: item.id.clone(),
                versions: vec![item.clone()],
            });
        } else if let Some(entry) = files.iter_mut().find(|e| e.key == item.path) {
            entry.versions.push(item.clone());
        } else {
            files.push(GalleryEntry {
                kind: EntryKind::File,
                key: item.path.clone(),
                versions: vec![item.clone()],
            });
        }
    }
    for entry in &mut files {
        entry
            .versions
            .sort_by(|a, b| a.seq.cmp(&b.seq).then(a.first_seen.cmp(&b.first_seen)));
    }
    files.sort_by(|a, b| b.newest_seq().cmp(&a.newest_seq()).then(a.key.cmp(&b.key)));
    shots.sort_by_key(|e| std::cmp::Reverse(e.newest_seq()));
    files.extend(shots);
    files
}

/// One row of the images list: a group heading or an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ListRow {
    Header(EntryKind),
    Entry(usize),
}

pub fn list_rows(entries: &[GalleryEntry]) -> Vec<ListRow> {
    let mut rows = Vec::with_capacity(entries.len() + 2);
    let mut last: Option<EntryKind> = None;
    for (i, e) in entries.iter().enumerate() {
        if last != Some(e.kind) {
            rows.push(ListRow::Header(e.kind));
            last = Some(e.kind);
        }
        rows.push(ListRow::Entry(i));
    }
    rows
}

pub fn group_title(kind: EntryKind) -> &'static str {
    match kind {
        EntryKind::File => "Files",
        EntryKind::Screenshot => "Screenshots from Claude",
    }
}

// ── Display helpers ─────────────────────────────────────────────────────────

/// `path` relative to the session directory when inside it, else with `~` for home.
pub fn display_path(path: &str, session_dir: &str, home: &str) -> String {
    let dir = session_dir.trim_end_matches('/');
    if !dir.is_empty()
        && let Some(rest) = path.strip_prefix(dir)
        && let Some(rel) = rest.strip_prefix('/')
        && !rel.is_empty()
    {
        return rel.to_owned();
    }
    let home = home.trim_end_matches('/');
    if !home.is_empty()
        && let Some(rest) = path.strip_prefix(home)
        && (rest.is_empty() || rest.starts_with('/'))
    {
        return format!("~{rest}");
    }
    path.to_owned()
}

/// The largest `[x, y, w, h]` with the image's aspect ratio centered in `rect`.
pub fn aspect_fit(rect: [f32; 4], img_w: u32, img_h: u32) -> [f32; 4] {
    let [x, y, w, h] = rect;
    if img_w == 0 || img_h == 0 || w <= 0.0 || h <= 0.0 {
        return rect;
    }
    let scale = (w / img_w as f32).min(h / img_h as f32);
    let (fw, fh) = (img_w as f32 * scale, img_h as f32 * scale);
    [x + (w - fw) * 0.5, y + (h - fh) * 0.5, fw, fh]
}

/// `image/png` -> `PNG`.
pub fn mime_label(mime: &str) -> String {
    let sub = mime.rsplit('/').next().unwrap_or(mime);
    if sub.eq_ignore_ascii_case("jpeg") {
        "JPEG".to_owned()
    } else {
        sub.to_ascii_uppercase()
    }
}

pub fn format_bytes(bytes: u64) -> String {
    if bytes >= 1024 * 1024 {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    } else if bytes >= 1024 {
        format!("{} KB", bytes.div_ceil(1024))
    } else {
        format!("{bytes} B")
    }
}

/// Local wall-clock `HH:MM` for a Unix timestamp.
pub fn local_hhmm(epoch_secs: u64) -> String {
    let t = epoch_secs.min(i64::MAX as u64) as libc::time_t;
    let mut tm: libc::tm = unsafe { std::mem::zeroed() };
    if unsafe { libc::localtime_r(&t, &mut tm) }.is_null() {
        return "--:--".to_owned();
    }
    format!("{:02}:{:02}", tm.tm_hour, tm.tm_min)
}

fn file_extension(mime: &str) -> Option<&'static str> {
    match mime {
        "image/png" => Some("png"),
        "image/jpeg" => Some("jpg"),
        "image/gif" => Some("gif"),
        "image/webp" => Some("webp"),
        _ => None,
    }
}

fn cache_file_name(id: &str, mime: &str) -> String {
    match file_extension(mime) {
        Some(ext) => format!("{id}.{ext}"),
        None => id.to_owned(),
    }
}

// ── View state & keys ───────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GalleryKeyAction {
    Ignored,
    /// The selected image or version changed: fetch and stage what is now shown.
    SelectionChanged,
    Close,
    CopyPath,
    Open,
    Notice(&'static str),
}

#[derive(Debug, Clone)]
pub struct GalleryView {
    pub host_id: String,
    pub session_id: String,
    pub session_name: String,
    /// Session directory, for showing paths relative to it.
    pub session_dir: String,
    pub loading: bool,
    /// `ListMedia` failed (e.g. "media from remote hosts isn't supported yet").
    pub error: Option<String>,
    pub entries: Vec<GalleryEntry>,
    pub item_count: usize,
    pub entry_idx: usize,
    pub version_idx: usize,
    pub compare: bool,
    /// `Session::media_revision` the current list reflects (or was requested for).
    pub seen_revision: u64,
    pub list_scroll: usize,
    pub list_visible_rows: usize,
    pub list_rect: [f32; 4],
    /// Token of the newest stage request and the ids it shows (left to right).
    pub stage_token: u64,
    pub stage_ids: Vec<String>,
    /// Whether `stage_ids` were sent to the stage (or found unfetchable).
    pub stage_requested: bool,
    /// UVs of each shown image once the stage texture holds them.
    pub stage_uvs: Option<Vec<[f32; 4]>>,
    pub stage_error: Option<String>,
}

impl GalleryView {
    pub fn new(
        host_id: String,
        session_id: String,
        session_name: String,
        session_dir: String,
        revision: u64,
    ) -> Self {
        Self {
            host_id,
            session_id,
            session_name,
            session_dir,
            loading: true,
            error: None,
            entries: Vec::new(),
            item_count: 0,
            entry_idx: 0,
            version_idx: 0,
            compare: false,
            seen_revision: revision,
            list_scroll: 0,
            list_visible_rows: 16,
            list_rect: [0.0; 4],
            stage_token: 0,
            stage_ids: Vec::new(),
            stage_requested: false,
            stage_uvs: None,
            stage_error: None,
        }
    }

    pub fn selected_entry(&self) -> Option<&GalleryEntry> {
        self.entries.get(self.entry_idx)
    }

    pub fn selected_item(&self) -> Option<&MediaItem> {
        self.selected_entry()
            .and_then(|e| e.versions.get(self.version_idx))
    }

    /// `(older, newer)` version indices shown in compare mode: the selected version and the
    /// one before it (or v1 and v2 when v1 is selected). `None` with fewer than 2 versions.
    pub fn compare_pair(&self) -> Option<(usize, usize)> {
        let n = self.selected_entry()?.versions.len();
        if n < 2 {
            return None;
        }
        let newer = self.version_idx.clamp(1, n - 1);
        Some((newer - 1, newer))
    }

    /// Items on the stage, left to right (older first in compare mode).
    pub fn shown_items(&self) -> Vec<&MediaItem> {
        let Some(entry) = self.selected_entry() else {
            return Vec::new();
        };
        if self.compare
            && let Some((older, newer)) = self.compare_pair()
        {
            return vec![&entry.versions[older], &entry.versions[newer]];
        }
        entry.versions.get(self.version_idx).into_iter().collect()
    }

    /// Replaces the list after `ListMedia`, keeping the selected file and version when they
    /// still exist. A file that was showing its newest version follows it to the new newest.
    pub fn set_items(&mut self, items: &[MediaItem]) {
        let prev_key = self.selected_entry().map(|e| e.key.clone());
        let prev_id = self.selected_item().map(|i| i.id.clone());
        let was_newest = self
            .selected_entry()
            .is_some_and(|e| self.version_idx + 1 >= e.versions.len());

        self.entries = group_media(items);
        self.item_count = items.len();
        self.loading = false;
        self.error = None;

        self.entry_idx = prev_key
            .and_then(|k| self.entries.iter().position(|e| e.key == k))
            .unwrap_or(0);
        let n = self.selected_entry().map_or(0, |e| e.versions.len());
        self.version_idx = if was_newest {
            n.saturating_sub(1)
        } else {
            prev_id
                .and_then(|id| {
                    self.selected_entry()
                        .and_then(|e| e.versions.iter().position(|v| v.id == id))
                })
                .unwrap_or(n.saturating_sub(1))
        };
        self.ensure_selected_visible();
    }

    fn select_entry(&mut self, idx: usize) {
        self.entry_idx = idx;
        self.version_idx = self
            .selected_entry()
            .map_or(0, |e| e.versions.len().saturating_sub(1));
        self.ensure_selected_visible();
    }

    pub fn select_entry_by_click(&mut self, idx: usize) -> bool {
        if idx >= self.entries.len() || idx == self.entry_idx {
            return false;
        }
        self.select_entry(idx);
        true
    }

    pub fn select_version_by_click(&mut self, idx: usize) -> bool {
        let n = self.selected_entry().map_or(0, |e| e.versions.len());
        if idx >= n || idx == self.version_idx {
            return false;
        }
        self.version_idx = idx;
        true
    }

    pub fn ensure_selected_visible(&mut self) {
        let rows = list_rows(&self.entries);
        let Some(row) = rows
            .iter()
            .position(|r| *r == ListRow::Entry(self.entry_idx))
        else {
            self.list_scroll = 0;
            return;
        };
        // Show the group heading above the first entry of a group when scrolling up to it.
        let top = if row > 0 && matches!(rows[row - 1], ListRow::Header(_)) {
            row - 1
        } else {
            row
        };
        let vis = self.list_visible_rows.max(1);
        if top < self.list_scroll {
            self.list_scroll = top;
        } else if row >= self.list_scroll + vis {
            self.list_scroll = row + 1 - vis;
        }
        self.list_scroll = self.list_scroll.min(rows.len().saturating_sub(vis));
    }

    pub fn scroll_list(&mut self, delta: isize) -> bool {
        let rows = list_rows(&self.entries).len();
        let max = rows.saturating_sub(self.list_visible_rows.max(1));
        let next = (self.list_scroll as isize + delta).clamp(0, max as isize) as usize;
        let changed = next != self.list_scroll;
        self.list_scroll = next;
        changed
    }

    pub fn handle_key(&mut self, keycode: u32, mods: Modifiers) -> GalleryKeyAction {
        if mods.ctrl || mods.alt {
            return GalleryKeyAction::Ignored;
        }
        match keycode {
            KEY_ESC | KEY_Q => GalleryKeyAction::Close,
            KEY_J | KEY_DOWN => {
                if self.entry_idx + 1 < self.entries.len() {
                    self.select_entry(self.entry_idx + 1);
                    GalleryKeyAction::SelectionChanged
                } else {
                    GalleryKeyAction::Ignored
                }
            }
            KEY_K | KEY_UP => {
                if self.entry_idx > 0 && !self.entries.is_empty() {
                    self.select_entry(self.entry_idx - 1);
                    GalleryKeyAction::SelectionChanged
                } else {
                    GalleryKeyAction::Ignored
                }
            }
            KEY_H | KEY_LEFT => {
                if self.version_idx > 0 {
                    self.version_idx -= 1;
                    GalleryKeyAction::SelectionChanged
                } else {
                    GalleryKeyAction::Ignored
                }
            }
            KEY_L | KEY_RIGHT => {
                let n = self.selected_entry().map_or(0, |e| e.versions.len());
                if self.version_idx + 1 < n {
                    self.version_idx += 1;
                    GalleryKeyAction::SelectionChanged
                } else {
                    GalleryKeyAction::Ignored
                }
            }
            KEY_C => {
                if self.compare {
                    self.compare = false;
                    GalleryKeyAction::SelectionChanged
                } else if self.compare_pair().is_some() {
                    self.compare = true;
                    GalleryKeyAction::SelectionChanged
                } else if self.selected_entry().is_some() {
                    GalleryKeyAction::Notice("only one version to compare")
                } else {
                    GalleryKeyAction::Ignored
                }
            }
            KEY_Y if self.selected_item().is_some() => GalleryKeyAction::CopyPath,
            KEY_O if self.selected_item().is_some() => GalleryKeyAction::Open,
            _ => GalleryKeyAction::Ignored,
        }
    }
}

// ── GetMedia reader ─────────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaPayload {
    pub id: String,
    pub mime: String,
    pub bytes: Vec<u8>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FetchError {
    /// The daemon answered with an error line; the connection is still usable.
    Daemon(String),
    /// The connection broke or sent something unreadable; drop it.
    Io(String),
}

/// Reads one `GetMedia` answer from `reader`: an `error` line, or a `media_data` header line
/// followed by exactly `bytes` raw bytes. The payload is read through the same buffered
/// reader as the header, so bytes the buffer already pulled in are not lost. On success the
/// reader is positioned at the next JSON line.
pub fn read_media_response<R: BufRead>(reader: &mut R) -> Result<MediaPayload, FetchError> {
    let mut line = Vec::with_capacity(256);
    let n = reader
        .by_ref()
        .take(MAX_HEADER_BYTES)
        .read_until(b'\n', &mut line)
        .map_err(|e| FetchError::Io(format!("read header: {e}")))?;
    if n == 0 {
        return Err(FetchError::Io("daemon closed the connection".to_owned()));
    }
    if line.last() != Some(&b'\n') {
        return Err(FetchError::Io(
            "truncated or oversized media header".to_owned(),
        ));
    }
    let resp: Response = serde_json::from_slice(&line[..line.len() - 1])
        .map_err(|e| FetchError::Io(format!("bad media header: {e}")))?;
    match resp {
        Response::Error { message } => Err(FetchError::Daemon(message)),
        Response::MediaData {
            id, mime, bytes, ..
        } => {
            if bytes > MEDIA_MAX_BYTES {
                return Err(FetchError::Io(format!(
                    "media payload of {bytes} bytes exceeds the {MEDIA_MAX_BYTES} byte limit"
                )));
            }
            let mut buf = Vec::with_capacity(bytes as usize);
            reader
                .by_ref()
                .take(bytes)
                .read_to_end(&mut buf)
                .map_err(|e| FetchError::Io(format!("read payload: {e}")))?;
            if buf.len() as u64 != bytes {
                return Err(FetchError::Io(format!(
                    "media payload ended after {} of {bytes} bytes",
                    buf.len()
                )));
            }
            Ok(MediaPayload {
                id,
                mime,
                bytes: buf,
            })
        }
        _ => Err(FetchError::Io("unexpected answer to get_media".to_owned())),
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FetchJob {
    pub host_id: Option<String>,
    pub session_id: String,
    pub id: String,
    pub mime: String,
}

/// Sends `GetMedia` on `conn` (connecting first if needed) and reads the answer. A broken
/// reused connection is replaced once; a daemon error line leaves the connection open.
pub fn fetch_media(
    conn: &mut Option<BufReader<UnixStream>>,
    socket: &Path,
    job: &FetchJob,
) -> Result<MediaPayload, String> {
    let req = Request::GetMedia {
        host_id: job.host_id.clone(),
        session_id: job.session_id.clone(),
        id: job.id.clone(),
    };
    let mut line = serde_json::to_vec(&req).map_err(|e| e.to_string())?;
    line.push(b'\n');

    for attempt in 0..2 {
        let reused = conn.is_some();
        if conn.is_none() {
            let stream = UnixStream::connect(socket)
                .map_err(|e| format!("connect {}: {e}", socket.display()))?;
            let _ = stream.set_read_timeout(Some(RPC_READ_TIMEOUT));
            let _ = stream.set_write_timeout(Some(RPC_WRITE_TIMEOUT));
            *conn = Some(BufReader::new(stream));
        }
        let Some(reader) = conn.as_mut() else {
            break;
        };
        let result = reader
            .get_mut()
            .write_all(&line)
            .map_err(|e| FetchError::Io(format!("send get_media: {e}")))
            .and_then(|()| read_media_response(reader));
        match result {
            Ok(payload) => return Ok(payload),
            Err(FetchError::Daemon(msg)) => return Err(msg),
            Err(FetchError::Io(msg)) => {
                *conn = None;
                if !reused || attempt == 1 {
                    return Err(msg);
                }
            }
        }
    }
    Err("could not reach veltermd".to_owned())
}

// ── Disk cache bookkeeping ──────────────────────────────────────────────────

/// Oldest-first budget for fetched files; `insert` returns what to delete.
#[derive(Debug)]
pub struct DiskLru {
    entries: VecDeque<(String, PathBuf, u64)>,
    total: u64,
    max_bytes: u64,
    max_files: usize,
}

impl DiskLru {
    pub fn new(max_bytes: u64, max_files: usize) -> Self {
        Self {
            entries: VecDeque::new(),
            total: 0,
            max_bytes,
            max_files: max_files.max(1),
        }
    }

    /// Marks `id` recently used; false if it is not cached.
    pub fn touch(&mut self, id: &str) -> bool {
        let Some(pos) = self.entries.iter().position(|(k, _, _)| k == id) else {
            return false;
        };
        if let Some(e) = self.entries.remove(pos) {
            self.entries.push_back(e);
        }
        true
    }

    /// Records a new file and evicts the oldest others until within budget. The file just
    /// inserted is never evicted, even when it alone exceeds the budget.
    pub fn insert(&mut self, id: String, path: PathBuf, bytes: u64) -> Vec<(String, PathBuf)> {
        if let Some(pos) = self.entries.iter().position(|(k, _, _)| *k == id)
            && let Some((_, _, old)) = self.entries.remove(pos)
        {
            self.total = self.total.saturating_sub(old);
        }
        self.entries.push_back((id, path, bytes));
        self.total += bytes;
        let mut evicted = Vec::new();
        while self.entries.len() > 1
            && (self.total > self.max_bytes || self.entries.len() > self.max_files)
        {
            let Some((k, p, b)) = self.entries.pop_front() else {
                break;
            };
            self.total = self.total.saturating_sub(b);
            evicted.push((k, p));
        }
        evicted
    }

    #[cfg(test)]
    pub fn total_bytes(&self) -> u64 {
        self.total
    }
}

// ── Stage composition ───────────────────────────────────────────────────────

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RgbaFrame {
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

/// One stage texture upload plus the UVs of each image within it, left to right.
#[derive(Debug, Clone)]
pub struct StageUpload {
    pub token: u64,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
    pub uvs: Vec<[f32; 4]>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PackLayout {
    pub width: u32,
    pub height: u32,
    /// `[x, y, w, h]` of each frame inside the packed texture.
    pub rects: Vec<[u32; 4]>,
}

fn fits_stage(w: u32, h: u32) -> bool {
    (1..=STAGE_TEX_DIM).contains(&w)
        && (1..=STAGE_TEX_DIM).contains(&h)
        && (w as usize) * (h as usize) <= STAGE_MAX_PIXELS
}

fn arrange(sizes: &[(u32, u32)], scale: f64, horizontal: bool) -> PackLayout {
    let mut rects = Vec::with_capacity(sizes.len());
    let mut cursor = 0u32;
    let mut cross = 0u32;
    for &(w, h) in sizes {
        let sw = ((w as f64 * scale).floor() as u32).max(1);
        let sh = ((h as f64 * scale).floor() as u32).max(1);
        if horizontal {
            rects.push([cursor, 0, sw, sh]);
            cursor += sw + PACK_GAP;
            cross = cross.max(sh);
        } else {
            rects.push([0, cursor, sw, sh]);
            cursor += sh + PACK_GAP;
            cross = cross.max(sw);
        }
    }
    let along = cursor.saturating_sub(PACK_GAP);
    let (width, height) = if horizontal {
        (along, cross)
    } else {
        (cross, along)
    };
    PackLayout {
        width,
        height,
        rects,
    }
}

fn fit_scale(sizes: &[(u32, u32)], horizontal: bool) -> Option<(f64, PackLayout)> {
    let base = arrange(sizes, 1.0, horizontal);
    let (bw, bh) = (base.width.max(1) as f64, base.height.max(1) as f64);
    let dim = STAGE_TEX_DIM as f64;
    let mut scale = 1.0f64
        .min(dim / bw)
        .min(dim / bh)
        .min((STAGE_MAX_PIXELS as f64 / (bw * bh)).sqrt());
    for _ in 0..200 {
        let layout = arrange(sizes, scale, horizontal);
        if fits_stage(layout.width, layout.height) {
            return Some((scale, layout));
        }
        scale *= 0.98;
    }
    None
}

/// Packs frames of `sizes` into one stage texture, scaling all of them by the same factor
/// (never up) so they keep their relative size. Picks side by side or stacked, whichever
/// keeps more resolution.
pub fn pack_layout(sizes: &[(u32, u32)]) -> Option<PackLayout> {
    if sizes.is_empty() || sizes.iter().any(|&(w, h)| w == 0 || h == 0) {
        return None;
    }
    match (fit_scale(sizes, true), fit_scale(sizes, false)) {
        (Some((sh, h)), Some((sv, v))) => Some(if sv > sh { v } else { h }),
        (Some((_, h)), None) => Some(h),
        (None, Some((_, v))) => Some(v),
        (None, None) => None,
    }
}

/// Half-texel-inset UVs of `rect` inside the `STAGE_TEX_DIM` stage texture.
pub fn rect_uv(rect: [u32; 4]) -> [f32; 4] {
    let [x, y, w, h] = rect;
    let inv = 1.0 / STAGE_TEX_DIM as f32;
    let u0 = (x as f32 + 0.5) * inv;
    let v0 = (y as f32 + 0.5) * inv;
    let u1 = ((x + w) as f32 - 0.5).max(x as f32 + 0.5) * inv;
    let v1 = ((y + h) as f32 - 0.5).max(y as f32 + 0.5) * inv;
    [u0, v0, u1, v1]
}

/// Box-filter resample of an RGBA frame to `dw` x `dh` (used only to shrink).
fn resample_box(src: &RgbaFrame, dw: u32, dh: u32) -> Vec<u8> {
    let (sw, sh) = (src.width as usize, src.height as usize);
    let (dw, dh) = (dw as usize, dh as usize);
    let mut out = vec![0u8; dw * dh * 4];
    for dy in 0..dh {
        let y0 = dy * sh / dh;
        let y1 = ((dy + 1) * sh / dh).max(y0 + 1).min(sh);
        for dx in 0..dw {
            let x0 = dx * sw / dw;
            let x1 = ((dx + 1) * sw / dw).max(x0 + 1).min(sw);
            let mut acc = [0u32; 4];
            for y in y0..y1 {
                let row = &src.rgba[(y * sw + x0) * 4..(y * sw + x1) * 4];
                for px in row.as_chunks::<4>().0 {
                    for c in 0..4 {
                        acc[c] += px[c] as u32;
                    }
                }
            }
            let count = ((y1 - y0) * (x1 - x0)) as u32;
            let o = (dy * dw + dx) * 4;
            for c in 0..4 {
                out[o + c] = (acc[c] / count.max(1)) as u8;
            }
        }
    }
    out
}

/// Packs `frames` into one stage upload (see `pack_layout`).
pub fn compose_frames(token: u64, frames: &[RgbaFrame]) -> Option<StageUpload> {
    let sizes: Vec<(u32, u32)> = frames.iter().map(|f| (f.width, f.height)).collect();
    if frames
        .iter()
        .any(|f| f.rgba.len() != f.width as usize * f.height as usize * 4)
    {
        return None;
    }
    let layout = pack_layout(&sizes)?;
    let (cw, ch) = (layout.width as usize, layout.height as usize);
    let mut canvas = vec![0u8; cw * ch * 4];
    for (frame, rect) in frames.iter().zip(&layout.rects) {
        let [x, y, w, h] = *rect;
        let scaled;
        let pixels: &[u8] = if (w, h) == (frame.width, frame.height) {
            &frame.rgba
        } else {
            scaled = resample_box(frame, w, h);
            &scaled
        };
        let row_bytes = w as usize * 4;
        for row in 0..h as usize {
            let dst = ((y as usize + row) * cw + x as usize) * 4;
            canvas[dst..dst + row_bytes]
                .copy_from_slice(&pixels[row * row_bytes..(row + 1) * row_bytes]);
        }
    }
    Some(StageUpload {
        token,
        width: layout.width,
        height: layout.height,
        rgba: canvas,
        uvs: layout.rects.iter().copied().map(rect_uv).collect(),
    })
}

#[derive(Debug)]
pub enum StageStep {
    Idle,
    /// Ask the stage loader to decode `path` under `generation`.
    Load {
        generation: u64,
        path: PathBuf,
    },
    /// One image: upload as is.
    Upload(StageUpload),
    /// Two images decoded: pack them off the UI thread (`MediaWorker::compose`).
    Compose {
        token: u64,
        frames: Vec<RgbaFrame>,
    },
}

/// Decodes the images of one stage request in order through the stage loader (which runs
/// one task at a time), then hands back an upload or a compose job.
#[derive(Debug, Default)]
pub struct StageComposer {
    token: u64,
    paths: Vec<PathBuf>,
    frames: Vec<RgbaFrame>,
    generation: u64,
    loading: Option<u64>,
}

impl StageComposer {
    pub fn request(&mut self, token: u64, paths: Vec<PathBuf>) -> StageStep {
        self.token = token;
        self.paths = paths;
        self.frames.clear();
        self.loading = None;
        self.next_load()
    }

    fn next_load(&mut self) -> StageStep {
        let Some(path) = self.paths.get(self.frames.len()).cloned() else {
            return StageStep::Idle;
        };
        self.generation = self.generation.wrapping_add(1);
        self.loading = Some(self.generation);
        StageStep::Load {
            generation: self.generation,
            path,
        }
    }

    pub fn on_frame(
        &mut self,
        generation: u64,
        width: u32,
        height: u32,
        rgba: Vec<u8>,
    ) -> StageStep {
        if self.loading != Some(generation) {
            return StageStep::Idle;
        }
        self.loading = None;
        self.frames.push(RgbaFrame {
            width,
            height,
            rgba,
        });
        if self.frames.len() < self.paths.len() {
            return self.next_load();
        }
        let mut frames = std::mem::take(&mut self.frames);
        if frames.len() == 1 {
            let f = frames.remove(0);
            return StageStep::Upload(StageUpload {
                token: self.token,
                width: f.width,
                height: f.height,
                uvs: vec![rect_uv([0, 0, f.width, f.height])],
                rgba: f.rgba,
            });
        }
        StageStep::Compose {
            token: self.token,
            frames,
        }
    }

    /// The token whose decode failed, if `generation` is the one in flight.
    pub fn on_failed(&mut self, generation: u64) -> Option<u64> {
        if self.loading != Some(generation) {
            return None;
        }
        self.loading = None;
        self.frames.clear();
        self.paths.clear();
        Some(self.token)
    }

    pub fn is_current(&self, token: u64) -> bool {
        self.token == token
    }

    pub fn clear(&mut self) {
        self.token = 0;
        self.paths.clear();
        self.frames.clear();
        self.loading = None;
    }
}

// ── Background worker ───────────────────────────────────────────────────────

enum WorkerJob {
    Fetch(FetchJob),
    Compose { token: u64, frames: Vec<RgbaFrame> },
}

#[derive(Debug)]
pub enum WorkerEvent {
    Fetched {
        id: String,
        path: PathBuf,
    },
    FetchFailed {
        id: String,
        message: String,
    },
    /// Files deleted to stay within the disk budget.
    Evicted(Vec<String>),
    Composed(StageUpload),
}

#[derive(Default)]
struct WorkerState {
    jobs: VecDeque<WorkerJob>,
    events: Vec<WorkerEvent>,
    shutdown: bool,
}

type Shared = Arc<(Mutex<WorkerState>, Condvar)>;

/// One thread that fetches images from `veltermd` over its own connection into
/// `$XDG_CACHE_HOME/velterm/ui-media/<pid>/` (removed on exit) and packs compare frames.
pub struct MediaWorker {
    shared: Shared,
    waker: Waker,
    dir: PathBuf,
}

fn media_cache_root() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(velterm_core::store::uid_tmp_dir);
    base.join("velterm").join("ui-media")
}

fn pid_alive(pid: i32) -> bool {
    if pid <= 0 {
        return false;
    }
    let rc = unsafe { libc::kill(pid, 0) };
    rc == 0 || io::Error::last_os_error().raw_os_error() != Some(libc::ESRCH)
}

/// Removes cache directories left behind by `veltermui` processes that no longer exist.
fn sweep_stale_dirs(root: &Path, own_pid: u32) {
    let Ok(rd) = std::fs::read_dir(root) else {
        return;
    };
    for ent in rd.flatten() {
        let name = ent.file_name();
        let Some(pid) = name.to_str().and_then(|n| n.parse::<i32>().ok()) else {
            continue;
        };
        if pid as u32 != own_pid && !pid_alive(pid) {
            let _ = std::fs::remove_dir_all(ent.path());
        }
    }
}

impl MediaWorker {
    pub fn new() -> io::Result<Self> {
        let root = media_cache_root();
        let pid = std::process::id();
        sweep_stale_dirs(&root, pid);
        let dir = root.join(pid.to_string());
        let _ = std::fs::remove_dir_all(&dir);

        let waker = Waker::new()?;
        let shared: Shared = Arc::new((Mutex::new(WorkerState::default()), Condvar::new()));
        let st = Arc::clone(&shared);
        let tx = waker.sender();
        let wdir = dir.clone();
        let socket = socket_path();
        std::thread::Builder::new()
            .name("velterm-media".to_owned())
            .spawn(move || worker_loop(st, tx, wdir, socket))?;
        Ok(Self { shared, waker, dir })
    }

    pub fn event_fd(&self) -> RawFd {
        self.waker.raw_fd()
    }

    /// Resets the wake fd and returns everything the worker finished since the last call.
    pub fn drain(&self) -> Vec<WorkerEvent> {
        self.waker.drain();
        let mut guard = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
        std::mem::take(&mut guard.events)
    }

    pub fn fetch(&self, job: FetchJob) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        if guard
            .jobs
            .iter()
            .any(|j| matches!(j, WorkerJob::Fetch(f) if f.id == job.id))
        {
            return;
        }
        guard.jobs.push_back(WorkerJob::Fetch(job));
        cvar.notify_one();
    }

    /// Queues a compare-mode pack ahead of pending fetches; drops older pack jobs.
    pub fn compose(&self, token: u64, frames: Vec<RgbaFrame>) {
        let (lock, cvar) = &*self.shared;
        let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
        guard
            .jobs
            .retain(|j| !matches!(j, WorkerJob::Compose { .. }));
        guard.jobs.push_front(WorkerJob::Compose { token, frames });
        cvar.notify_one();
    }

    /// Drops queued fetches (the images view closed); a fetch in progress still finishes.
    pub fn cancel_fetches(&self) {
        let mut guard = self.shared.0.lock().unwrap_or_else(|p| p.into_inner());
        guard.jobs.retain(|j| !matches!(j, WorkerJob::Fetch(_)));
    }
}

impl Drop for MediaWorker {
    fn drop(&mut self) {
        {
            let (lock, cvar) = &*self.shared;
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            guard.shutdown = true;
            guard.jobs.clear();
            cvar.notify_all();
        }
        // Not joined: the worker may sit in a socket read for up to `RPC_READ_TIMEOUT`.
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn worker_loop(shared: Shared, waker: WakerSender, dir: PathBuf, socket: PathBuf) {
    let (lock, cvar) = &*shared;
    let mut conn: Option<BufReader<UnixStream>> = None;
    let mut disk = DiskLru::new(DISK_CACHE_MAX_BYTES, DISK_CACHE_MAX_FILES);
    loop {
        let job = {
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            while guard.jobs.is_empty() && !guard.shutdown {
                guard = cvar.wait(guard).unwrap_or_else(|p| p.into_inner());
            }
            if guard.shutdown {
                return;
            }
            guard.jobs.pop_front()
        };
        let Some(job) = job else {
            continue;
        };
        let mut events = Vec::with_capacity(2);
        match job {
            WorkerJob::Fetch(job) => {
                let path = dir.join(cache_file_name(&job.id, &job.mime));
                if disk.touch(&job.id) && path.is_file() {
                    events.push(WorkerEvent::Fetched { id: job.id, path });
                } else {
                    match fetch_media(&mut conn, &socket, &job) {
                        Ok(payload) => {
                            let shutting_down =
                                lock.lock().unwrap_or_else(|p| p.into_inner()).shutdown;
                            if shutting_down {
                                return;
                            }
                            match atomic_write_private(&path, &payload.bytes) {
                                Ok(()) => {
                                    let evicted = disk.insert(
                                        job.id.clone(),
                                        path.clone(),
                                        payload.bytes.len() as u64,
                                    );
                                    if !evicted.is_empty() {
                                        let mut ids = Vec::with_capacity(evicted.len());
                                        for (id, p) in evicted {
                                            let _ = std::fs::remove_file(p);
                                            ids.push(id);
                                        }
                                        events.push(WorkerEvent::Evicted(ids));
                                    }
                                    events.push(WorkerEvent::Fetched { id: job.id, path });
                                }
                                Err(e) => events.push(WorkerEvent::FetchFailed {
                                    id: job.id,
                                    message: format!("cache write failed: {e}"),
                                }),
                            }
                        }
                        Err(message) => events.push(WorkerEvent::FetchFailed {
                            id: job.id,
                            message,
                        }),
                    }
                }
            }
            WorkerJob::Compose { token, frames } => {
                if let Some(upload) = compose_frames(token, &frames) {
                    events.push(WorkerEvent::Composed(upload));
                }
            }
        }
        {
            let mut guard = lock.lock().unwrap_or_else(|p| p.into_inner());
            if guard.shutdown {
                return;
            }
            guard.events.extend(events);
        }
        waker.wake();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Cursor;
    use std::os::unix::net::UnixListener;
    use velterm_core::model::MediaSource;

    fn item(id: &str, path: &str, source: MediaSource, seq: u64) -> MediaItem {
        MediaItem {
            id: id.to_owned(),
            path: path.to_owned(),
            source,
            tool: None,
            mime: "image/png".to_owned(),
            bytes: 10,
            width: 4,
            height: 3,
            first_seen: 1000 + seq,
            seq,
        }
    }

    /// Yields at most `chunk` bytes per `read`, to split headers and payloads across reads.
    struct Chunked {
        data: Vec<u8>,
        pos: usize,
        chunk: usize,
    }

    impl Read for Chunked {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            let n = self.chunk.min(buf.len()).min(self.data.len() - self.pos);
            buf[..n].copy_from_slice(&self.data[self.pos..self.pos + n]);
            self.pos += n;
            Ok(n)
        }
    }

    fn media_header(id: &str, n: usize) -> Vec<u8> {
        let mut v = serde_json::to_vec(&Response::MediaData {
            session_id: "s1".into(),
            id: id.into(),
            mime: "image/png".into(),
            bytes: n as u64,
        })
        .unwrap();
        v.push(b'\n');
        v
    }

    fn error_line(msg: &str) -> Vec<u8> {
        let mut v = serde_json::to_vec(&Response::error(msg)).unwrap();
        v.push(b'\n');
        v
    }

    #[test]
    fn group_media_splits_files_and_screenshots_and_orders_versions() {
        let items = vec![
            // Newest first, as ListMedia returns them.
            item("e", "", MediaSource::Transcript, 6),
            item("d", "/p/out/render.png", MediaSource::Output, 5),
            item("c", "/p/bench.png", MediaSource::Output, 4),
            item("b", "/p/out/render.png", MediaSource::Transcript, 3),
            item("x", "", MediaSource::Transcript, 2),
            item("a", "/p/out/render.png", MediaSource::Output, 1),
        ];
        let entries = group_media(&items);
        let keys: Vec<(EntryKind, &str)> =
            entries.iter().map(|e| (e.kind, e.key.as_str())).collect();
        assert_eq!(
            keys,
            vec![
                (EntryKind::File, "/p/out/render.png"),
                (EntryKind::File, "/p/bench.png"),
                (EntryKind::Screenshot, "e"),
                (EntryKind::Screenshot, "x"),
            ]
        );
        // A Claude Read of a path joins that file's versions; versions are oldest first.
        let ids: Vec<&str> = entries[0].versions.iter().map(|v| v.id.as_str()).collect();
        assert_eq!(ids, vec!["a", "b", "d"]);
        assert_eq!(entries[1].versions.len(), 1);

        let rows = list_rows(&entries);
        assert_eq!(
            rows,
            vec![
                ListRow::Header(EntryKind::File),
                ListRow::Entry(0),
                ListRow::Entry(1),
                ListRow::Header(EntryKind::Screenshot),
                ListRow::Entry(2),
                ListRow::Entry(3),
            ]
        );
    }

    #[test]
    fn group_media_orders_versions_by_seq_even_when_input_is_shuffled() {
        let items = vec![
            item("v2", "/a.png", MediaSource::Output, 20),
            item("v3", "/a.png", MediaSource::Output, 30),
            item("v1", "/a.png", MediaSource::Output, 10),
        ];
        let entries = group_media(&items);
        assert_eq!(entries.len(), 1);
        let seqs: Vec<u64> = entries[0].versions.iter().map(|v| v.seq).collect();
        assert_eq!(seqs, vec![10, 20, 30]);
        assert!(group_media(&[]).is_empty());
    }

    fn view_with(items: &[MediaItem]) -> GalleryView {
        let mut v = GalleryView::new("local".into(), "s1".into(), "demo".into(), "/p".into(), 1);
        v.set_items(items);
        v
    }

    #[test]
    fn gallery_keys_move_between_images_and_versions() {
        let items = vec![
            item("x", "", MediaSource::Transcript, 4),
            item("c", "/p/a.png", MediaSource::Output, 3),
            item("b", "/p/a.png", MediaSource::Output, 2),
            item("a", "/p/a.png", MediaSource::Output, 1),
        ];
        let mut v = view_with(&items);
        let none = Modifiers::default();
        // Starts on the newest version of the first file.
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("c"));
        assert_eq!(v.handle_key(KEY_L, none), GalleryKeyAction::Ignored);
        assert_eq!(
            v.handle_key(KEY_H, none),
            GalleryKeyAction::SelectionChanged
        );
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("b"));
        assert_eq!(
            v.handle_key(KEY_H, none),
            GalleryKeyAction::SelectionChanged
        );
        assert_eq!(v.handle_key(KEY_H, none), GalleryKeyAction::Ignored);
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("a"));

        // Compare: v1 selected shows v1 | v2.
        assert_eq!(
            v.handle_key(KEY_C, none),
            GalleryKeyAction::SelectionChanged
        );
        let shown: Vec<&str> = v.shown_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(shown, vec!["a", "b"]);
        v.handle_key(KEY_L, none);
        v.handle_key(KEY_L, none);
        let shown: Vec<&str> = v.shown_items().iter().map(|i| i.id.as_str()).collect();
        assert_eq!(shown, vec!["b", "c"], "newer version on the right");

        // j moves to the screenshot (newest version), where compare has nothing to pair.
        assert_eq!(
            v.handle_key(KEY_J, none),
            GalleryKeyAction::SelectionChanged
        );
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("x"));
        assert_eq!(v.shown_items().len(), 1);
        assert_eq!(v.handle_key(KEY_J, none), GalleryKeyAction::Ignored);
        assert_eq!(
            v.handle_key(KEY_C, none),
            GalleryKeyAction::SelectionChanged
        );
        assert!(!v.compare);
        assert_eq!(
            v.handle_key(KEY_C, none),
            GalleryKeyAction::Notice("only one version to compare")
        );
        assert_eq!(
            v.handle_key(KEY_K, none),
            GalleryKeyAction::SelectionChanged
        );
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("c"));

        assert_eq!(v.handle_key(KEY_Y, none), GalleryKeyAction::CopyPath);
        assert_eq!(v.handle_key(KEY_O, none), GalleryKeyAction::Open);
        assert_eq!(v.handle_key(KEY_ESC, none), GalleryKeyAction::Close);
        let ctrl = Modifiers {
            ctrl: true,
            ..Default::default()
        };
        assert_eq!(v.handle_key(KEY_J, ctrl), GalleryKeyAction::Ignored);
    }

    #[test]
    fn gallery_refresh_keeps_selection_and_follows_newest() {
        let mut items = vec![
            item("b", "/p/a.png", MediaSource::Output, 2),
            item("a", "/p/a.png", MediaSource::Output, 1),
            item("z", "/p/z.png", MediaSource::Output, 0),
        ];
        let mut v = view_with(&items);
        v.handle_key(KEY_J, Modifiers::default());
        assert_eq!(v.selected_entry().map(|e| e.key.as_str()), Some("/p/z.png"));
        // A new version of a.png reorders the list; z.png stays selected.
        items.insert(0, item("c", "/p/a.png", MediaSource::Output, 3));
        v.set_items(&items);
        assert_eq!(v.selected_entry().map(|e| e.key.as_str()), Some("/p/z.png"));

        // On a.png's newest version, a new version becomes the selection.
        v.handle_key(KEY_K, Modifiers::default());
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("c"));
        items.insert(0, item("d", "/p/a.png", MediaSource::Output, 4));
        v.set_items(&items);
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("d"));

        // On an older version, the selection stays on it.
        v.handle_key(KEY_H, Modifiers::default());
        v.handle_key(KEY_H, Modifiers::default());
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("b"));
        items.insert(0, item("e", "/p/a.png", MediaSource::Output, 5));
        v.set_items(&items);
        assert_eq!(v.selected_item().map(|i| i.id.as_str()), Some("b"));
    }

    #[test]
    fn display_helpers_format_paths_mime_and_sizes() {
        assert_eq!(display_path("/p/out/a.png", "/p", "/home/u"), "out/a.png");
        assert_eq!(display_path("/p/out/a.png", "/p/", "/home/u"), "out/a.png");
        assert_eq!(display_path("/pq/a.png", "/p", "/home/u"), "/pq/a.png");
        assert_eq!(display_path("/home/u/x.png", "/p", "/home/u"), "~/x.png");
        assert_eq!(display_path("/home/ux.png", "", "/home/u"), "/home/ux.png");
        assert_eq!(mime_label("image/png"), "PNG");
        assert_eq!(mime_label("image/jpeg"), "JPEG");
        assert_eq!(format_bytes(412 * 1024), "412 KB");
        assert_eq!(format_bytes(900), "900 B");
        assert_eq!(format_bytes(3 * 1024 * 1024 / 2), "1.5 MB");
        assert_eq!(cache_file_name("ab", "image/jpeg"), "ab.jpg");
        assert_eq!(cache_file_name("ab", "image/bmp"), "ab");
        assert_eq!(local_hhmm(0).len(), 5);
        assert_eq!(
            aspect_fit([0.0, 0.0, 200.0, 100.0], 100, 100),
            [50.0, 0.0, 100.0, 100.0]
        );
        assert_eq!(
            aspect_fit([10.0, 0.0, 100.0, 100.0], 200, 50),
            [10.0, 37.5, 100.0, 25.0]
        );
        assert_eq!(aspect_fit([0.0, 0.0, 5.0, 5.0], 0, 3), [0.0, 0.0, 5.0, 5.0]);
    }

    #[test]
    fn read_media_response_reads_payload_split_across_reads() {
        let payload: Vec<u8> = (0..5000u32).map(|i| (i % 251) as u8).collect();
        let mut wire = media_header("abc", payload.len());
        wire.extend_from_slice(&payload);
        // A second answer on the same connection must still be readable afterwards.
        wire.extend_from_slice(&media_header("def", 3));
        wire.extend_from_slice(b"xyz");
        for chunk in [1, 7, 64, 4096] {
            let mut r = BufReader::with_capacity(
                16,
                Chunked {
                    data: wire.clone(),
                    pos: 0,
                    chunk,
                },
            );
            let got = read_media_response(&mut r).unwrap();
            assert_eq!(got.id, "abc");
            assert_eq!(got.mime, "image/png");
            assert_eq!(got.bytes, payload, "chunk={chunk}");
            let next = read_media_response(&mut r).unwrap();
            assert_eq!(
                (next.id.as_str(), next.bytes.as_slice()),
                ("def", &b"xyz"[..])
            );
        }
    }

    #[test]
    fn read_media_response_returns_daemon_error_and_keeps_stream_usable() {
        let mut wire = error_line("media from remote hosts isn't supported yet");
        wire.extend_from_slice(&media_header("ok", 2));
        wire.extend_from_slice(b"hi");
        let mut r = BufReader::new(Cursor::new(wire));
        assert_eq!(
            read_media_response(&mut r),
            Err(FetchError::Daemon(
                "media from remote hosts isn't supported yet".to_owned()
            ))
        );
        assert_eq!(read_media_response(&mut r).unwrap().bytes, b"hi");
    }

    #[test]
    fn read_media_response_rejects_short_oversized_and_unexpected_answers() {
        let mut short = media_header("abc", 10);
        short.extend_from_slice(b"12345");
        let err = read_media_response(&mut BufReader::new(Cursor::new(short))).unwrap_err();
        assert!(
            matches!(err, FetchError::Io(ref m) if m.contains("5 of 10")),
            "{err:?}"
        );

        let huge = media_header("abc", (MEDIA_MAX_BYTES + 1) as usize);
        assert!(matches!(
            read_media_response(&mut BufReader::new(Cursor::new(huge))),
            Err(FetchError::Io(_))
        ));

        let mut ok_line = serde_json::to_vec(&Response::ok("hi")).unwrap();
        ok_line.push(b'\n');
        assert!(matches!(
            read_media_response(&mut BufReader::new(Cursor::new(ok_line))),
            Err(FetchError::Io(_))
        ));
        assert!(matches!(
            read_media_response(&mut BufReader::new(Cursor::new(Vec::new()))),
            Err(FetchError::Io(_))
        ));
        assert!(matches!(
            read_media_response(&mut BufReader::new(Cursor::new(b"{\"type\":".to_vec()))),
            Err(FetchError::Io(_))
        ));
    }

    #[test]
    fn fetch_media_reuses_connection_and_surfaces_daemon_errors() {
        let dir =
            std::env::temp_dir().join(format!("velterm-ui-media-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let sock = dir.join("d.sock");
        let listener = UnixListener::bind(&sock).unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            let mut reader = BufReader::new(stream);
            let mut answered = 0;
            while let velterm_core::protocol::BoundedLine::Line(line) =
                velterm_core::protocol::read_bounded_line(&mut reader, 64 * 1024).unwrap()
            {
                let req: Request = serde_json::from_str(&line).unwrap();
                let Request::GetMedia { id, .. } = req else {
                    panic!("unexpected request {line}");
                };
                let w = reader.get_mut();
                if id == "missing" {
                    w.write_all(&error_line("no media missing in session s1"))
                        .unwrap();
                } else {
                    w.write_all(&media_header(&id, 4)).unwrap();
                    w.write_all(b"\x89PNG").unwrap();
                }
                answered += 1;
            }
            answered
        });

        let mut conn = None;
        let job = |id: &str| FetchJob {
            host_id: None,
            session_id: "s1".into(),
            id: id.into(),
            mime: "image/png".into(),
        };
        let a = fetch_media(&mut conn, &sock, &job("one")).unwrap();
        assert_eq!(a.bytes, b"\x89PNG");
        assert_eq!(
            fetch_media(&mut conn, &sock, &job("missing")),
            Err("no media missing in session s1".to_owned())
        );
        assert!(conn.is_some(), "an error line keeps the connection");
        assert_eq!(
            fetch_media(&mut conn, &sock, &job("two")).unwrap().id,
            "two"
        );
        drop(conn);
        assert_eq!(server.join().unwrap(), 3, "all requests on one connection");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn disk_lru_evicts_oldest_but_never_the_new_file() {
        let mut lru = DiskLru::new(100, 3);
        assert!(lru.insert("a".into(), "a".into(), 40).is_empty());
        assert!(lru.insert("b".into(), "b".into(), 40).is_empty());
        assert!(lru.touch("a"));
        let ev: Vec<String> = lru
            .insert("c".into(), "c".into(), 40)
            .into_iter()
            .map(|e| e.0)
            .collect();
        assert_eq!(ev, vec!["b"], "a was touched, so b is the oldest");
        assert_eq!(lru.total_bytes(), 80);
        let ev = lru.insert("big".into(), "big".into(), 500);
        assert_eq!(ev.len(), 2);
        assert_eq!(lru.total_bytes(), 500);
        assert!(!lru.touch("zzz"));
    }

    #[test]
    fn pack_layout_fits_stage_limits_and_keeps_relative_size() {
        // Small frames are not scaled and sit side by side.
        let l = pack_layout(&[(400, 300), (400, 300)]).unwrap();
        assert_eq!(l.rects, vec![[0, 0, 400, 300], [402, 0, 400, 300]]);
        assert_eq!((l.width, l.height), (802, 300));

        // Two 1600x900 frames must shrink; both by the same factor.
        let l = pack_layout(&[(1600, 900), (1600, 900)]).unwrap();
        assert!(fits_stage(l.width, l.height));
        assert_eq!(l.rects[0][2], l.rects[1][2]);
        assert!(l.rects[0][2] >= 900, "keeps most resolution: {:?}", l.rects);

        // Tall frames stack beside each other, wide ones stack vertically.
        let wide = pack_layout(&[(1900, 300), (1900, 300)]).unwrap();
        assert_eq!(wide.rects[1][0], 0);
        assert_eq!(wide.rects[1][1], wide.rects[0][3] + PACK_GAP);

        // Rects never overlap and stay in bounds.
        for l in [&wide, &pack_layout(&[(5000, 4000), (10, 10)]).unwrap()] {
            for r in &l.rects {
                assert!(r[0] + r[2] <= l.width && r[1] + r[3] <= l.height);
            }
            let (a, b) = (l.rects[0], l.rects[1]);
            let disjoint = a[0] + a[2] <= b[0] || a[1] + a[3] <= b[1];
            assert!(disjoint, "{:?}", l.rects);
        }
        assert!(pack_layout(&[]).is_none());
        assert!(pack_layout(&[(0, 10)]).is_none());
    }

    #[test]
    fn compose_frames_blits_and_shrinks_into_one_upload() {
        let red = RgbaFrame {
            width: 2,
            height: 2,
            rgba: [255, 0, 0, 255].repeat(4),
        };
        let blue = RgbaFrame {
            width: 2,
            height: 1,
            rgba: [0, 0, 255, 255].repeat(2),
        };
        let up = compose_frames(7, &[red.clone(), blue]).unwrap();
        assert_eq!((up.token, up.width, up.height), (7, 6, 2));
        assert_eq!(&up.rgba[0..4], &[255, 0, 0, 255]);
        let px = |x: usize, y: usize| &up.rgba[(y * 6 + x) * 4..(y * 6 + x) * 4 + 4];
        assert_eq!(px(4, 0), &[0, 0, 255, 255]);
        assert_eq!(
            px(4, 1),
            &[0, 0, 0, 0],
            "below the shorter frame stays clear"
        );
        assert_eq!(up.uvs.len(), 2);
        assert!(up.uvs[0][2] < up.uvs[1][0]);

        let shrunk = resample_box(&red, 1, 1);
        assert_eq!(shrunk, vec![255, 0, 0, 255]);
        let bad = RgbaFrame {
            width: 3,
            height: 3,
            rgba: vec![0; 4],
        };
        assert!(compose_frames(1, &[bad]).is_none());
    }

    #[test]
    fn stage_composer_loads_in_order_and_ignores_stale_frames() {
        let mut c = StageComposer::default();
        let StageStep::Load {
            generation: g1,
            path,
        } = c.request(5, vec!["/a.png".into(), "/b.png".into()])
        else {
            panic!("expected first load");
        };
        assert_eq!(path, PathBuf::from("/a.png"));
        assert!(matches!(
            c.on_frame(g1 + 100, 1, 1, vec![0; 4]),
            StageStep::Idle
        ));
        let StageStep::Load {
            generation: g2,
            path,
        } = c.on_frame(g1, 1, 1, vec![1; 4])
        else {
            panic!("expected second load");
        };
        assert_eq!(path, PathBuf::from("/b.png"));
        let StageStep::Compose { token, frames } = c.on_frame(g2, 1, 1, vec![2; 4]) else {
            panic!("expected compose");
        };
        assert_eq!(token, 5);
        assert_eq!(frames[0].rgba, vec![1; 4]);
        assert_eq!(frames[1].rgba, vec![2; 4]);

        // A new request supersedes; a single image uploads directly.
        let StageStep::Load { generation: g3, .. } = c.request(6, vec!["/c.png".into()]) else {
            panic!("expected load");
        };
        assert!(c.is_current(6));
        let StageStep::Upload(up) = c.on_frame(g3, 3, 2, vec![9; 24]) else {
            panic!("expected upload");
        };
        assert_eq!((up.token, up.width, up.height, up.uvs.len()), (6, 3, 2, 1));

        let StageStep::Load { generation: g4, .. } = c.request(7, vec!["/d.png".into()]) else {
            panic!("expected load");
        };
        assert_eq!(c.on_failed(g4 + 1), None);
        assert_eq!(c.on_failed(g4), Some(7));
        assert!(matches!(c.request(8, Vec::new()), StageStep::Idle));
    }
}
