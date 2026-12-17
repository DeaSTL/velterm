//! Media previews: finds images that sessions reference, caches every version, and serves
//! them to clients (`Request::ListMedia` / `Request::GetMedia`).
//!
//! - Sources: image paths in a session's terminal output (see `PtySession::media_lines`) and
//!   Claude Code transcripts (`claude.rs`).
//! - Blobs are content-addressed: `$XDG_CACHE_HOME/velterm/media/<sha256>` (dir 0700, files
//!   0600, written atomically). Identical content is stored once and never deleted here.
//! - Each session has an index, `<state dir>/media/<session_id>.json`: one `MediaItem` per
//!   distinct content the session referenced. The same path with new content is a new item;
//!   content the session already has adds nothing.
//! - All file work runs on one `velterm-media` thread. The event loop only hands it jobs and
//!   receives `MediaUpdate`s back for the session's `media_count` / `media_revision`.

pub mod claude;
mod codec;
pub mod paths;
mod sniff;

use claude::{TailState, TranscriptImage};
use serde::{Deserialize, Serialize};
use sniff::ImageInfo;
use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, mpsc};
use std::time::{Duration, Instant};
use tokio::sync::mpsc as tokio_mpsc;
use velterm_core::model::{MediaItem, MediaSource, now_secs};
use velterm_core::protocol::MEDIA_MAX_BYTES;
use velterm_core::store::atomic_write_private;

/// Line-candidate cache entries kept per session before it is reset.
const MAX_LINE_CACHE: usize = 4096;
/// File stamps kept per session before the map is reset.
const MAX_SEEN_FILES: usize = 4096;
/// Transcript progress worth persisting even when no image was found.
const OFFSET_PERSIST_STRIDE: u64 = 8 * 1024 * 1024;
/// How often a missing transcript is looked for again.
const TRANSCRIPT_SEARCH_INTERVAL: Duration = Duration::from_secs(5);
/// Jobs handled per batch (the rest wait for the next one).
const MAX_BATCH: usize = 256;

/// Where the media cache and indexes live.
#[derive(Debug, Clone)]
pub struct MediaPaths {
    pub blobs: PathBuf,
    pub indexes: PathBuf,
    pub claude_projects: PathBuf,
    pub home: PathBuf,
}

impl MediaPaths {
    pub fn from_env() -> Self {
        let home = velterm_core::model::home_dir();
        let cache = dirs::cache_dir().unwrap_or_else(|| home.join(".cache"));
        Self {
            blobs: cache.join("velterm").join("media"),
            indexes: velterm_core::store::state_dir().join("media"),
            claude_projects: home.join(".claude").join("projects"),
            home,
        }
    }

    #[cfg(test)]
    pub fn under(root: &Path) -> Self {
        Self {
            blobs: root.join("cache/velterm/media"),
            indexes: root.join("state/velterm/media"),
            claude_projects: root.join("home/.claude/projects"),
            home: root.join("home"),
        }
    }
}

/// A session's media count/revision changed; the event loop copies it onto the `Session`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MediaUpdate {
    pub session_id: String,
    pub count: u32,
    pub revision: u64,
}

/// A cached image ready to stream for `GetMedia`.
#[derive(Debug, Clone)]
pub struct BlobRef {
    pub path: PathBuf,
    pub mime: String,
    pub bytes: u64,
}

enum Job {
    Output {
        session_id: String,
        lines: Vec<String>,
        pids: Vec<i32>,
        directory: String,
    },
    Transcript {
        session_id: String,
        agent_session_id: String,
        directory: String,
    },
    Forget {
        session_id: String,
    },
}

/// Session ids name index files, so only plain ids are accepted.
fn valid_session_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 128
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct TranscriptCursor {
    agent_session_id: String,
    offset: u64,
    inode: u64,
}

/// On-disk form of a session's index.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct SessionIndex {
    #[serde(default)]
    version: u32,
    #[serde(default)]
    next_seq: u64,
    /// Oldest first.
    #[serde(default)]
    items: Vec<MediaItem>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript: Option<TranscriptCursor>,
}

impl SessionIndex {
    fn revision(&self) -> u64 {
        self.items.last().map_or(0, |i| i.seq)
    }

    fn count(&self) -> u32 {
        u32::try_from(self.items.len()).unwrap_or(u32::MAX)
    }
}

/// State shared by the worker (writes) and connection handlers (reads).
struct Shared {
    paths: MediaPaths,
    indexes: Mutex<HashMap<String, SessionIndex>>,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, HashMap<String, SessionIndex>> {
        self.indexes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn index_path(&self, session_id: &str) -> PathBuf {
        self.paths.indexes.join(format!("{session_id}.json"))
    }

    /// The session's index, loaded from disk on first use.
    fn load<'a>(
        &self,
        map: &'a mut HashMap<String, SessionIndex>,
        session_id: &str,
    ) -> &'a mut SessionIndex {
        map.entry(session_id.to_owned()).or_insert_with(|| {
            let path = self.index_path(session_id);
            match std::fs::read(&path) {
                Ok(bytes) => serde_json::from_slice(&bytes).unwrap_or_else(|e| {
                    eprintln!(
                        "veltermd: ignoring corrupt media index {}: {e}",
                        path.display()
                    );
                    SessionIndex::default()
                }),
                Err(_) => SessionIndex::default(),
            }
        })
    }

    fn persist(&self, session_id: &str, index: &mut SessionIndex) {
        index.version = 1;
        let path = self.index_path(session_id);
        let res = serde_json::to_vec_pretty(index)
            .map_err(io::Error::other)
            .and_then(|bytes| atomic_write_private(&path, &bytes));
        if let Err(e) = res {
            eprintln!(
                "veltermd: couldn't save media index {}: {e}",
                path.display()
            );
        }
    }

    fn list(&self, session_id: &str) -> Vec<MediaItem> {
        if !valid_session_id(session_id) {
            return Vec::new();
        }
        let mut map = self.lock();
        let mut items = self.load(&mut map, session_id).items.clone();
        items.reverse();
        items
    }

    fn blob(&self, session_id: &str, id: &str) -> Option<BlobRef> {
        if !valid_session_id(session_id) || !velterm_core::protocol::is_media_id(id) {
            return None;
        }
        let id = id.to_ascii_lowercase();
        let mut map = self.lock();
        let item = self
            .load(&mut map, session_id)
            .items
            .iter()
            .find(|i| i.id == id)?;
        Some(BlobRef {
            path: self.paths.blobs.join(&item.id),
            mime: item.mime.clone(),
            bytes: item.bytes,
        })
    }

    /// Records `data` (already sniffed as `info`) for the session. Returns the new
    /// `(count, revision)` if an item was added; `None` if the session already had it.
    fn add(
        &self,
        session_id: &str,
        data: &[u8],
        info: ImageInfo,
        path: String,
        source: MediaSource,
        tool: Option<String>,
    ) -> Option<(u32, u64)> {
        let id = codec::sha256_hex(data);
        let mut map = self.lock();
        let index = self.load(&mut map, session_id);
        let known = index.items.iter().any(|i| i.id == id);
        if let Err(e) = store_blob(&self.paths.blobs, &id, data) {
            eprintln!("veltermd: couldn't cache image {id}: {e}");
            return None;
        }
        if known {
            return None;
        }
        index.next_seq = index.next_seq.max(index.revision()) + 1;
        index.items.push(MediaItem {
            id,
            path,
            source,
            tool,
            mime: info.kind.mime().to_owned(),
            bytes: data.len() as u64,
            width: info.width,
            height: info.height,
            first_seen: now_secs(),
            seq: index.next_seq,
        });
        self.persist(session_id, index);
        Some((index.count(), index.revision()))
    }

    fn cursor(&self, session_id: &str) -> Option<TranscriptCursor> {
        let mut map = self.lock();
        self.load(&mut map, session_id).transcript.clone()
    }

    fn save_cursor(&self, session_id: &str, cursor: TranscriptCursor) {
        let mut map = self.lock();
        let index = self.load(&mut map, session_id);
        index.transcript = Some(cursor);
        self.persist(session_id, index);
    }

    fn forget(&self, session_id: &str) {
        self.lock().remove(session_id);
        if valid_session_id(session_id) {
            let _ = std::fs::remove_file(self.index_path(session_id));
        }
    }
}

/// Writes a blob unless an identical-size one is already there. Dir 0700, file 0600.
fn store_blob(dir: &Path, id: &str, data: &[u8]) -> io::Result<()> {
    let path = dir.join(id);
    if std::fs::metadata(&path).is_ok_and(|m| m.len() == data.len() as u64) {
        return Ok(());
    }
    std::fs::DirBuilder::new()
        .recursive(true)
        .mode(0o700)
        .create(dir)?;
    std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    atomic_write_private(&path, data)
}

/// Identity of a file version: re-read only when one of these changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct FileStamp {
    dev: u64,
    ino: u64,
    len: u64,
    mtime: i64,
    mtime_nsec: i64,
}

/// Worker-only per-session scan state.
#[derive(Default)]
struct ScanState {
    /// FNV hash of a logical line -> its path candidates.
    line_cache: HashMap<u64, Vec<String>>,
    /// Canonical path -> (stamp when last looked at, was it a cacheable image).
    seen_files: HashMap<PathBuf, (FileStamp, bool)>,
    tail: Option<TailState>,
    /// Transcript `Read` calls whose file was cached from disk (their inline copy is skipped).
    read_captured: HashSet<String>,
}

enum FileOutcome {
    /// An image the session now has (new or already indexed).
    Image { added: Option<(u32, u64)> },
    /// Missing, unreadable, too big, not a regular file or not an image.
    Skipped,
}

struct Worker {
    shared: Arc<Shared>,
    updates: tokio_mpsc::UnboundedSender<MediaUpdate>,
    scans: HashMap<String, ScanState>,
}

fn fnv1a(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

/// Reads at most `MEDIA_MAX_BYTES` from a regular file; `None` if it is larger.
fn read_capped(path: &Path) -> Option<Vec<u8>> {
    let file = File::open(path).ok()?;
    let mut data = Vec::new();
    file.take(MEDIA_MAX_BYTES + 1).read_to_end(&mut data).ok()?;
    (data.len() as u64 <= MEDIA_MAX_BYTES).then_some(data)
}

impl Worker {
    fn run(mut self, rx: mpsc::Receiver<Job>) {
        while let Ok(first) = rx.recv() {
            let mut batch = vec![first];
            while batch.len() < MAX_BATCH
                && let Ok(job) = rx.try_recv()
            {
                batch.push(job);
            }
            self.handle_batch(batch);
        }
    }

    fn handle_batch(&mut self, batch: Vec<Job>) {
        let mut changed: HashMap<String, (u32, u64)> = HashMap::new();
        let mut tailed: HashSet<String> = HashSet::new();
        for job in batch {
            match job {
                Job::Output {
                    session_id,
                    lines,
                    pids,
                    directory,
                } => {
                    if let Some(up) = self.scan_output(&session_id, &lines, &pids, &directory) {
                        changed.insert(session_id, up);
                    }
                }
                Job::Transcript {
                    session_id,
                    agent_session_id,
                    directory,
                } => {
                    if tailed.insert(session_id.clone())
                        && let Some(up) =
                            self.tail_transcript(&session_id, &agent_session_id, &directory)
                    {
                        changed.insert(session_id, up);
                    }
                }
                Job::Forget { session_id } => {
                    self.scans.remove(&session_id);
                    changed.remove(&session_id);
                    self.shared.forget(&session_id);
                }
            }
        }
        for (session_id, (count, revision)) in changed {
            let _ = self.updates.send(MediaUpdate {
                session_id,
                count,
                revision,
            });
        }
    }

    /// Looks at one file a session referenced; reads and caches it only if it changed since
    /// the session last looked (by device, inode, size and mtime).
    fn ingest_file(
        shared: &Shared,
        scan: &mut ScanState,
        session_id: &str,
        path: &Path,
        source: MediaSource,
        tool: Option<&str>,
    ) -> FileOutcome {
        let Ok(canonical) = std::fs::canonicalize(path) else {
            return FileOutcome::Skipped;
        };
        let Ok(meta) = std::fs::metadata(&canonical) else {
            return FileOutcome::Skipped;
        };
        if !meta.is_file() {
            return FileOutcome::Skipped;
        }
        let stamp = FileStamp {
            dev: meta.dev(),
            ino: meta.ino(),
            len: meta.len(),
            mtime: meta.mtime(),
            mtime_nsec: meta.mtime_nsec(),
        };
        if let Some(&(seen, is_image)) = scan.seen_files.get(&canonical)
            && seen == stamp
        {
            return if is_image {
                FileOutcome::Image { added: None }
            } else {
                FileOutcome::Skipped
            };
        }
        if scan.seen_files.len() >= MAX_SEEN_FILES {
            scan.seen_files.clear();
        }
        let data = (stamp.len <= MEDIA_MAX_BYTES)
            .then(|| read_capped(&canonical))
            .flatten();
        let info = data.as_deref().and_then(sniff::sniff);
        scan.seen_files
            .insert(canonical.clone(), (stamp, info.is_some()));
        let (Some(data), Some(info)) = (data, info) else {
            return FileOutcome::Skipped;
        };
        let added = shared.add(
            session_id,
            &data,
            info,
            canonical.to_string_lossy().into_owned(),
            source,
            tool.map(str::to_owned),
        );
        FileOutcome::Image { added }
    }

    fn scan_output(
        &mut self,
        session_id: &str,
        lines: &[String],
        pids: &[i32],
        directory: &str,
    ) -> Option<(u32, u64)> {
        if !valid_session_id(session_id) {
            return None;
        }
        let cwd = pids
            .iter()
            .filter(|&&pid| pid > 0)
            .find_map(|pid| std::fs::read_link(format!("/proc/{pid}/cwd")).ok())
            .unwrap_or_else(|| velterm_core::model::expand_path(directory));
        let home = self.shared.paths.home.clone();
        let scan = self.scans.entry(session_id.to_owned()).or_default();
        let mut last = None;
        for line in lines {
            if scan.line_cache.len() >= MAX_LINE_CACHE {
                scan.line_cache.clear();
            }
            let candidates = scan
                .line_cache
                .entry(fnv1a(line.as_bytes()))
                .or_insert_with(|| paths::extract_candidates(line))
                .clone();
            for cand in candidates {
                let path = paths::resolve(&cand, &cwd, &home);
                if let FileOutcome::Image { added: Some(up) } = Self::ingest_file(
                    &self.shared,
                    scan,
                    session_id,
                    &path,
                    MediaSource::Output,
                    None,
                ) {
                    last = Some(up);
                }
            }
        }
        last
    }

    fn tail_transcript(
        &mut self,
        session_id: &str,
        agent_session_id: &str,
        directory: &str,
    ) -> Option<(u32, u64)> {
        if !valid_session_id(session_id) || !claude::valid_agent_session_id(agent_session_id) {
            return None;
        }
        let shared = Arc::clone(&self.shared);
        let scan = self.scans.entry(session_id.to_owned()).or_default();
        if scan
            .tail
            .as_ref()
            .is_none_or(|t| t.agent_session_id != agent_session_id)
        {
            // New (or restarted) conversation: resume from the persisted cursor if it is
            // for this conversation, else from the start of its transcript.
            let (offset, inode) = shared
                .cursor(session_id)
                .filter(|c| c.agent_session_id == agent_session_id)
                .map_or((0, 0), |c| (c.offset, c.inode));
            scan.tail = Some(TailState::new(agent_session_id, offset, inode));
            scan.read_captured.clear();
        }
        let tail = scan.tail.as_mut()?;
        if tail.path.as_ref().is_none_or(|p| !p.is_file()) {
            if tail
                .last_search
                .is_some_and(|t| t.elapsed() < TRANSCRIPT_SEARCH_INTERVAL)
            {
                return None;
            }
            tail.last_search = Some(Instant::now());
            tail.path =
                claude::find_transcript(&shared.paths.claude_projects, directory, agent_session_id);
        }
        let path = tail.path.clone()?;
        // Images are ingested as they are parsed, so the tail state is moved out of `scan`
        // for the duration of the read.
        let mut tail = scan.tail.take()?;
        let cwd = velterm_core::model::expand_path(directory);
        let mut last = None;
        let read = claude::read_new_images(&mut tail, &path, |image| {
            if let Some(up) = Self::ingest_transcript_image(&shared, scan, session_id, &cwd, image)
            {
                last = Some(up);
            }
        });
        if read.is_err() {
            tail.path = None;
        }
        if scan.read_captured.len() > MAX_SEEN_FILES {
            scan.read_captured.clear();
        }
        if read.is_ok()
            && (last.is_some()
                || tail.offset.abs_diff(tail.persisted_offset) >= OFFSET_PERSIST_STRIDE)
        {
            tail.persisted_offset = tail.offset;
            shared.save_cursor(
                session_id,
                TranscriptCursor {
                    agent_session_id: agent_session_id.to_owned(),
                    offset: tail.offset,
                    inode: tail.inode,
                },
            );
        }
        scan.tail = Some(tail);
        last
    }

    fn ingest_transcript_image(
        shared: &Shared,
        scan: &mut ScanState,
        session_id: &str,
        cwd: &Path,
        image: TranscriptImage,
    ) -> Option<(u32, u64)> {
        match image {
            TranscriptImage::ReadPath { tool_use_id, path } => {
                let resolved = paths::resolve(&path, cwd, &shared.paths.home);
                match Self::ingest_file(
                    shared,
                    scan,
                    session_id,
                    &resolved,
                    MediaSource::Transcript,
                    Some("Read"),
                ) {
                    FileOutcome::Image { added } => {
                        scan.read_captured.insert(tool_use_id);
                        added
                    }
                    FileOutcome::Skipped => None,
                }
            }
            TranscriptImage::Inline {
                data_b64,
                tool,
                tool_use_id,
                read_path,
            } => {
                // Claude's copy of an image `Read` adds nothing when the file itself was
                // cached; it is kept only when the file is gone or unreadable.
                if tool_use_id
                    .as_ref()
                    .is_some_and(|id| scan.read_captured.remove(id))
                {
                    return None;
                }
                let data = codec::decode_base64(data_b64.as_bytes(), MEDIA_MAX_BYTES as usize)?;
                let info = sniff::sniff(&data)?;
                shared.add(
                    session_id,
                    &data,
                    info,
                    read_path.unwrap_or_default(),
                    MediaSource::Transcript,
                    tool,
                )
            }
        }
    }
}

/// Handle to the media cache: job submission for the event loop, reads for clients.
pub struct MediaLibrary {
    shared: Arc<Shared>,
    jobs: mpsc::Sender<Job>,
}

impl MediaLibrary {
    /// Starts the `velterm-media` worker thread. Updates arrive on the returned receiver.
    pub fn start(paths: MediaPaths) -> (Arc<Self>, tokio_mpsc::UnboundedReceiver<MediaUpdate>) {
        let shared = Arc::new(Shared {
            paths,
            indexes: Mutex::new(HashMap::new()),
        });
        let (jobs, rx) = mpsc::channel();
        let (updates, updates_rx) = tokio_mpsc::unbounded_channel();
        let worker = Worker {
            shared: Arc::clone(&shared),
            updates,
            scans: HashMap::new(),
        };
        if let Err(e) = std::thread::Builder::new()
            .name("velterm-media".to_owned())
            .spawn(move || worker.run(rx))
        {
            eprintln!("veltermd: media previews disabled (couldn't start worker): {e}");
        }
        (Arc::new(Self { shared, jobs }), updates_rx)
    }

    /// Queues candidate lines of a session's terminal output. `pids` are tried in order
    /// for `/proc/<pid>/cwd` (foreground process group leader, then the session's child);
    /// `directory` is the fallback for relative paths.
    pub fn scan_output(
        &self,
        session_id: &str,
        lines: Vec<String>,
        pids: Vec<i32>,
        directory: &str,
    ) {
        if lines.is_empty() {
            return;
        }
        let _ = self.jobs.send(Job::Output {
            session_id: session_id.to_owned(),
            lines,
            pids,
            directory: directory.to_owned(),
        });
    }

    /// Queues a look at the new tail of a Claude Code session's transcript.
    pub fn scan_transcript(&self, session_id: &str, agent_session_id: &str, directory: &str) {
        let _ = self.jobs.send(Job::Transcript {
            session_id: session_id.to_owned(),
            agent_session_id: agent_session_id.to_owned(),
            directory: directory.to_owned(),
        });
    }

    /// Drops a deleted session's index (its blobs stay: other sessions may share them).
    pub fn forget(&self, session_id: &str) {
        let _ = self.jobs.send(Job::Forget {
            session_id: session_id.to_owned(),
        });
    }

    /// The session's items, newest first. Blocking (may read the index from disk).
    pub fn list(&self, session_id: &str) -> Vec<MediaItem> {
        self.shared.list(session_id)
    }

    /// The cached file for an id in the session's index. Blocking.
    pub fn blob(&self, session_id: &str, id: &str) -> Option<BlobRef> {
        self.shared.blob(session_id, id)
    }
}

#[cfg(test)]
mod tests {
    use super::claude::tests::{FIXTURE, PNG_2X2, temp_dir};
    use super::sniff::tests::png_header;
    use super::*;

    fn worker(root: &Path) -> (Worker, tokio_mpsc::UnboundedReceiver<MediaUpdate>) {
        let (updates, rx) = tokio_mpsc::unbounded_channel();
        let shared = Arc::new(Shared {
            paths: MediaPaths::under(root),
            indexes: Mutex::new(HashMap::new()),
        });
        (
            Worker {
                shared,
                updates,
                scans: HashMap::new(),
            },
            rx,
        )
    }

    fn output(w: &mut Worker, sid: &str, lines: &[&str], dir: &Path) -> Option<(u32, u64)> {
        let lines: Vec<String> = lines.iter().map(|s| (*s).to_owned()).collect();
        w.scan_output(sid, &lines, &[], &dir.to_string_lossy())
    }

    /// Bumps a file's mtime so a rewrite within the same second is still seen as changed.
    fn touch_later(path: &Path, secs: i64) {
        let t = std::time::SystemTime::now() + Duration::from_secs(secs as u64);
        File::options()
            .write(true)
            .open(path)
            .unwrap()
            .set_modified(t)
            .unwrap();
    }

    #[test]
    fn caches_output_images_once_with_private_perms_and_versions_by_content() {
        let root = temp_dir("versions");
        let (mut w, _rx) = worker(&root);
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let img = work.join("shot.png");
        std::fs::write(&img, png_header(4, 3)).unwrap();

        let up = output(&mut w, "s1", &["saved shot.png"], &work).unwrap();
        assert_eq!(up, (1, 1));
        let items = w.shared.list("s1");
        assert_eq!(items.len(), 1);
        let first = &items[0];
        assert_eq!(first.path, img.canonicalize().unwrap().to_string_lossy());
        assert_eq!(
            (first.width, first.height, first.mime.as_str()),
            (4, 3, "image/png")
        );
        assert_eq!(first.source, MediaSource::Output);
        assert_eq!(first.id, codec::sha256_hex(&png_header(4, 3)));

        // Blob is content-addressed, 0600, in a 0700 dir; the index is 0600 too.
        let blob = w.shared.paths.blobs.join(&first.id);
        assert_eq!(std::fs::read(&blob).unwrap(), png_header(4, 3));
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&blob), 0o600);
        assert_eq!(mode(&w.shared.paths.blobs), 0o700);
        assert_eq!(mode(&w.shared.index_path("s1")), 0o600);
        // No temp files left behind by the atomic writes.
        let names: Vec<String> = std::fs::read_dir(&w.shared.paths.blobs)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(names, vec![first.id.clone()]);

        // Same text again, file unchanged: nothing new (and not even re-read).
        assert_eq!(output(&mut w, "s1", &["saved shot.png"], &work), None);

        // Same path, new content: a new version.
        std::fs::write(&img, png_header(8, 6)).unwrap();
        touch_later(&img, 5);
        assert_eq!(
            output(&mut w, "s1", &["saved shot.png"], &work),
            Some((2, 2))
        );
        let items = w.shared.list("s1");
        assert_eq!((items[0].seq, items[0].width), (2, 8), "newest first");
        assert_eq!((items[1].seq, items[1].width), (1, 4));
        assert_eq!(items[0].path, items[1].path);

        // Back to the first content: the session already has it, so no new item.
        std::fs::write(&img, png_header(4, 3)).unwrap();
        touch_later(&img, 10);
        assert_eq!(output(&mut w, "s1", &["saved shot.png"], &work), None);
        assert_eq!(w.shared.list("s1").len(), 2);

        // Another session referencing the same content gets its own item, same blob.
        let up = output(&mut w, "s2", &[&format!("see {}", img.display())], &work).unwrap();
        assert_eq!(up, (1, 1));
        assert_eq!(std::fs::read_dir(&w.shared.paths.blobs).unwrap().count(), 2);

        // The index survives a restart (fresh worker, same dirs).
        let (w2, _rx2) = worker(&root);
        assert_eq!(w2.shared.list("s1").len(), 2);

        // Forgetting a session drops its index but keeps blobs.
        w.handle_batch(vec![Job::Forget {
            session_id: "s1".into(),
        }]);
        assert!(!w.shared.index_path("s1").exists());
        assert!(w.shared.list("s1").is_empty());
        assert!(blob.exists());
        assert_eq!(w.shared.list("s2").len(), 1);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn skips_non_images_oversized_files_dirs_and_missing_paths() {
        let root = temp_dir("skips");
        let (mut w, _rx) = worker(&root);
        let work = root.join("work");
        std::fs::create_dir_all(work.join("dir.png")).unwrap();
        std::fs::write(work.join("fake.png"), b"this is text, not a png").unwrap();
        let mut big = png_header(10, 10);
        big.resize(MEDIA_MAX_BYTES as usize + 1, 0);
        std::fs::write(work.join("big.png"), &big).unwrap();
        let mut ok = png_header(1, 1);
        ok.resize(MEDIA_MAX_BYTES as usize, 0);
        std::fs::write(work.join("max.png"), &ok).unwrap();

        let got = output(
            &mut w,
            "s1",
            &["fake.png dir.png big.png missing.png", "and max.png"],
            &work,
        );
        assert_eq!(got, Some((1, 1)));
        let items = w.shared.list("s1");
        assert_eq!(items.len(), 1);
        assert!(items[0].path.ends_with("max.png"));
        assert_eq!(items[0].bytes, MEDIA_MAX_BYTES);
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn resolves_relative_home_and_symlinked_paths() {
        let root = temp_dir("resolve");
        let (mut w, _rx) = worker(&root);
        let home = w.shared.paths.home.clone();
        let work = root.join("work");
        std::fs::create_dir_all(work.join("sub")).unwrap();
        std::fs::create_dir_all(home.join("pics")).unwrap();
        std::fs::write(work.join("sub/rel.png"), png_header(1, 1)).unwrap();
        std::fs::write(
            home.join("pics/h.gif"),
            b"GIF89a\x02\x00\x03\x00\x00\x00\x00",
        )
        .unwrap();
        let target = work.join("sub/target.png");
        std::fs::write(&target, png_header(2, 2)).unwrap();
        std::os::unix::fs::symlink(&target, work.join("link.png")).unwrap();

        output(
            &mut w,
            "s1",
            &["sub/rel.png ~/pics/h.gif ./link.png"],
            &work,
        );
        let mut paths: Vec<String> = w.shared.list("s1").into_iter().map(|i| i.path).collect();
        paths.sort();
        let canon = |p: PathBuf| p.canonicalize().unwrap().to_string_lossy().into_owned();
        let mut want = vec![
            canon(work.join("sub/rel.png")),
            canon(home.join("pics/h.gif")),
            canon(target),
        ];
        want.sort();
        assert_eq!(paths, want, "symlinks are recorded by their resolved path");

        // A relative path resolves against the foreground process cwd when one is given.
        let other = root.join("other");
        std::fs::create_dir_all(&other).unwrap();
        std::fs::write(other.join("cwd.webp"), {
            let mut d = b"RIFF\0\0\0\0WEBPVP8L\x05\0\0\0\x2f".to_vec();
            d.extend_from_slice(&0u32.to_le_bytes());
            d
        })
        .unwrap();
        let me = std::process::id() as i32;
        let lines = vec!["cwd.webp".to_owned()];
        // Our own cwd isn't `other`, so point the fallback there and pass a dead pid.
        assert!(
            w.scan_output("s1", &lines, &[i32::MAX], &other.to_string_lossy())
                .is_some()
        );
        // With a live pid, its /proc cwd wins over the fallback directory.
        let cwd = std::env::current_dir().unwrap();
        let rel = root.join("cwd-test.png");
        std::fs::write(&rel, png_header(5, 5)).unwrap();
        let rel_from_cwd = pathdiff(&rel, &cwd);
        let lines = vec![rel_from_cwd];
        assert!(w.scan_output("s1", &lines, &[me], "/nonexistent").is_some());
        let _ = std::fs::remove_dir_all(&root);
    }

    /// `target` relative to `base` (both absolute), via `..` segments.
    fn pathdiff(target: &Path, base: &Path) -> String {
        let t: Vec<_> = target.components().collect();
        let b: Vec<_> = base.components().collect();
        let common = t.iter().zip(&b).take_while(|(x, y)| x == y).count();
        let mut out = PathBuf::new();
        for _ in common..b.len() {
            out.push("..");
        }
        for c in &t[common..] {
            out.push(c);
        }
        out.to_string_lossy().into_owned()
    }

    #[test]
    fn transcript_images_are_cached_and_the_tail_is_incremental() {
        let root = temp_dir("transcript");
        let (mut w, _rx) = worker(&root);
        let uuid = "00000000-0000-4000-8000-000000000001";
        let work = root.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let chart = work.join("chart.png");
        let png_2x2 = codec::decode_base64(PNG_2X2.as_bytes(), 1024).unwrap();
        std::fs::write(&chart, &png_2x2).unwrap();
        let project = w
            .shared
            .paths
            .claude_projects
            .join(claude::project_slug(&work.to_string_lossy()));
        std::fs::create_dir_all(&project).unwrap();
        let transcript = project.join(format!("{uuid}.jsonl"));
        let fixture = FIXTURE.replace("{{IMAGE_PATH}}", &chart.to_string_lossy());
        std::fs::write(&transcript, &fixture).unwrap();

        let dir = work.to_string_lossy().into_owned();
        assert_eq!(w.tail_transcript("s1", uuid, &dir), Some((3, 3)));
        let items = w.shared.list("s1");
        let summary: Vec<(String, Option<String>, u32, u32)> = items
            .iter()
            .rev()
            .map(|i| (i.path.clone(), i.tool.clone(), i.width, i.height))
            .collect();
        let chart_path = chart.canonicalize().unwrap().to_string_lossy().into_owned();
        assert_eq!(
            summary,
            vec![
                // The Read's file from disk; Claude's downscaled inline copy is skipped.
                (chart_path, Some("Read".into()), 2, 2),
                // Pasted by the user.
                (String::new(), None, 1, 1),
                // A screenshot tool result.
                (String::new(), Some("mcp__browser__screenshot".into()), 3, 1),
            ]
        );
        assert!(items.iter().all(|i| i.source == MediaSource::Transcript));

        // No new bytes: nothing to do, and the persisted cursor is at the end.
        assert_eq!(w.tail_transcript("s1", uuid, &dir), None);
        assert_eq!(w.shared.cursor("s1").unwrap().offset, fixture.len() as u64);

        // A restarted daemon resumes from the cursor instead of re-reading.
        let (mut w2, _rx2) = worker(&root);
        assert_eq!(w2.tail_transcript("s1", uuid, &dir), None);
        assert_eq!(
            w2.scans["s1"].tail.as_ref().unwrap().offset,
            fixture.len() as u64
        );

        // Truncated and rewritten without the file on disk: the inline copy of the Read is
        // kept (with the Read's path), and nothing else repeats.
        std::fs::remove_file(&chart).unwrap();
        let lines: Vec<&str> = fixture.lines().collect();
        std::fs::write(&transcript, format!("{}\n{}\n", lines[1], lines[3])).unwrap();
        assert_eq!(w2.tail_transcript("s1", uuid, &dir), Some((4, 4)));
        let newest = &w2.shared.list("s1")[0];
        assert_eq!(newest.path, chart.to_string_lossy());
        assert_eq!((newest.width, newest.height), (1, 2));
        assert_eq!(newest.tool.as_deref(), Some("Read"));
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn worker_thread_reports_updates_and_library_serves_known_ids_only() {
        let root = temp_dir("library");
        let (lib, mut rx) = MediaLibrary::start(MediaPaths::under(&root));
        let img = root.join("a.jpg");
        let mut jpeg = vec![
            0xFF, 0xD8, 0xFF, 0xC0, 0x00, 0x11, 0x08, 0x00, 0x07, 0x00, 0x09,
        ];
        jpeg.extend_from_slice(&[0u8; 12]);
        std::fs::write(&img, &jpeg).unwrap();
        lib.scan_output("s1", vec![format!("{}", img.display())], vec![], "/");
        let up = rx.blocking_recv().unwrap();
        assert_eq!(
            up,
            MediaUpdate {
                session_id: "s1".into(),
                count: 1,
                revision: 1
            }
        );
        let item = &lib.list("s1")[0];
        assert_eq!(
            (item.width, item.height, item.mime.as_str()),
            (9, 7, "image/jpeg")
        );
        let blob = lib.blob("s1", &item.id).unwrap();
        assert_eq!(std::fs::read(&blob.path).unwrap(), jpeg);
        assert_eq!(
            lib.blob("s1", &item.id.to_ascii_uppercase()).unwrap().bytes,
            23
        );
        assert!(lib.blob("s2", &item.id).is_none(), "ids are per session");
        assert!(lib.blob("s1", &"0".repeat(64)).is_none());
        assert!(lib.blob("s1", "../../etc/passwd").is_none());
        assert!(lib.blob("../s1", &item.id).is_none());
        assert!(lib.list("../../x").is_empty());
        let _ = std::fs::remove_dir_all(&root);
    }
}
