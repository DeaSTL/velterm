//! Claude Code transcripts as a media source.
//!
//! velterm starts `claude --session-id <uuid>`, so a session's transcript is
//! `~/.claude/projects/<slug>/<uuid>.jsonl`. It is tailed incrementally: only bytes after the
//! remembered offset are read, and only complete lines are consumed. A shrunken or replaced
//! file (new inode) starts over from 0.
//!
//! Shapes used (JSON lines; `type` is the record type):
//! - `{"type":"assistant","message":{"content":[{"type":"tool_use","id":..,"name":"Read",
//!   "input":{"file_path":..}}]}}`: an image `Read` is a path reference.
//! - `{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":..,
//!   "content":[{"type":"image","source":{"type":"base64","media_type":..,"data":..}}]}]}}`:
//!   a tool's image result (screenshots; Claude's own, possibly downscaled, copy of a `Read`).
//! - `{"type":"user","message":{"content":[{"type":"image","source":{...base64...}}]}}`:
//!   an image the user pasted.
//!
//! Other record types (`api-request-blob`, `attachment`, ...) repeat the same images and are
//! ignored, as is the `toolUseResult` copy on user records.

use super::paths::has_image_ext;
use serde_json::Value;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};

/// Longest transcript line parsed. A 25 MiB image is ~33.5 MiB of base64.
pub const MAX_LINE_BYTES: usize = 40 * 1024 * 1024;
/// Remembered tool calls (id -> name) before the map is reset.
const MAX_TOOL_USES: usize = 4096;

/// An image found in the transcript.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TranscriptImage {
    /// A `Read` tool call on a path with an image extension.
    ReadPath { tool_use_id: String, path: String },
    /// A base64 image block. `tool`/`tool_use_id` are set for tool results; `read_path` when
    /// that tool was an image `Read`.
    Inline {
        data_b64: String,
        tool: Option<String>,
        tool_use_id: Option<String>,
        read_path: Option<String>,
    },
}

#[derive(Debug, Clone)]
struct ToolUse {
    name: String,
    read_path: Option<String>,
}

/// Incremental reader state for one session's transcript.
#[derive(Debug, Default)]
pub struct TailState {
    pub agent_session_id: String,
    pub path: Option<PathBuf>,
    /// Byte offset of the first unconsumed line.
    pub offset: u64,
    pub inode: u64,
    /// Offset last written to the session's media index.
    pub persisted_offset: u64,
    /// Discarding the rest of an over-long line that had no newline yet.
    skipping_long_line: bool,
    tool_uses: HashMap<String, ToolUse>,
    pub last_search: Option<std::time::Instant>,
}

impl TailState {
    pub fn new(agent_session_id: &str, offset: u64, inode: u64) -> Self {
        Self {
            agent_session_id: agent_session_id.to_owned(),
            offset,
            inode,
            persisted_offset: offset,
            ..Self::default()
        }
    }
}

/// A Claude session id is a UUID; anything else can't name a transcript file.
pub fn valid_agent_session_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
}

/// Claude Code's project directory name for a cwd: every non-alphanumeric char becomes `-`.
pub fn project_slug(cwd: &str) -> String {
    cwd.chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect()
}

/// Finds `<uuid>.jsonl`: first under the slug of `directory`, then in any project dir.
pub fn find_transcript(projects: &Path, directory: &str, uuid: &str) -> Option<PathBuf> {
    let file = format!("{uuid}.jsonl");
    let guess = projects.join(project_slug(directory)).join(&file);
    if guess.is_file() {
        return Some(guess);
    }
    std::fs::read_dir(projects)
        .ok()?
        .flatten()
        .map(|e| e.path().join(&file))
        .find(|p| p.is_file())
}

/// Reads complete lines appended since `state.offset` and hands each image they mention to
/// `on_image`, in file order, as it is parsed (nothing is buffered beyond one line).
pub fn read_new_images(
    state: &mut TailState,
    path: &Path,
    mut on_image: impl FnMut(TranscriptImage),
) -> io::Result<()> {
    let mut file = File::open(path)?;
    let meta = file.metadata()?;
    if meta.ino() != state.inode || meta.len() < state.offset {
        // Replaced or truncated: start over.
        state.offset = 0;
        state.inode = meta.ino();
        state.skipping_long_line = false;
        state.tool_uses.clear();
    }
    let len = meta.len();
    if len == state.offset {
        return Ok(());
    }
    file.seek(SeekFrom::Start(state.offset))?;
    let mut reader = BufReader::with_capacity(256 * 1024, file.take(len - state.offset));
    let mut line: Vec<u8> = Vec::new();
    let mut found: Vec<TranscriptImage> = Vec::new();
    let mut pos = state.offset;
    loop {
        let buf = reader.fill_buf()?;
        if buf.is_empty() {
            break;
        }
        if let Some(nl) = buf.iter().position(|&b| b == b'\n') {
            if !state.skipping_long_line && line.len() + nl <= MAX_LINE_BYTES {
                line.extend_from_slice(&buf[..nl]);
                if let Ok(text) = std::str::from_utf8(&line)
                    && may_hold_image(text)
                {
                    if state.tool_uses.len() > MAX_TOOL_USES {
                        state.tool_uses.clear();
                    }
                    parse_line(text, &mut state.tool_uses, &mut found);
                    found.drain(..).for_each(&mut on_image);
                }
            }
            line.clear();
            state.skipping_long_line = false;
            reader.consume(nl + 1);
            pos += nl as u64 + 1;
            state.offset = pos;
        } else {
            let n = buf.len();
            if !state.skipping_long_line {
                if line.len() + n > MAX_LINE_BYTES {
                    line.clear();
                    state.skipping_long_line = true;
                } else {
                    line.extend_from_slice(buf);
                }
            }
            reader.consume(n);
            pos += n as u64;
            if state.skipping_long_line {
                // Too long to ever parse: don't re-read it next time either.
                state.offset = pos;
            }
        }
    }
    // An unterminated last line stays unconsumed (`offset` is its start) unless skipped.
    Ok(())
}

/// Cheap substring filter before JSON parsing: tool calls (for names) and image blocks.
fn may_hold_image(line: &str) -> bool {
    line.contains("\"type\":\"image\"") || line.contains("\"type\":\"tool_use\"")
}

fn blocks(v: &mut Value) -> Option<&mut Vec<Value>> {
    v.get_mut("message")?.get_mut("content")?.as_array_mut()
}

fn take_inline(block: &mut Value) -> Option<String> {
    if block.get("type")?.as_str()? != "image" {
        return None;
    }
    let source = block.get_mut("source")?;
    if source.get("type")?.as_str()? != "base64" {
        return None;
    }
    match source.get_mut("data")?.take() {
        Value::String(s) => Some(s),
        _ => None,
    }
}

fn parse_line(
    line: &str,
    tool_uses: &mut HashMap<String, ToolUse>,
    out: &mut Vec<TranscriptImage>,
) {
    let Ok(mut v) = serde_json::from_str::<Value>(line) else {
        return;
    };
    let kind = v
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_owned();
    let Some(blocks) = blocks(&mut v) else {
        return;
    };
    match kind.as_str() {
        "assistant" => {
            for block in blocks.iter() {
                if block.get("type").and_then(Value::as_str) != Some("tool_use") {
                    continue;
                }
                let (Some(id), Some(name)) = (
                    block.get("id").and_then(Value::as_str),
                    block.get("name").and_then(Value::as_str),
                ) else {
                    continue;
                };
                let read_path = (name == "Read")
                    .then(|| block.pointer("/input/file_path").and_then(Value::as_str))
                    .flatten()
                    .filter(|p| has_image_ext(p))
                    .map(str::to_owned);
                if let Some(path) = &read_path {
                    out.push(TranscriptImage::ReadPath {
                        tool_use_id: id.to_owned(),
                        path: path.clone(),
                    });
                }
                tool_uses.insert(
                    id.to_owned(),
                    ToolUse {
                        name: name.to_owned(),
                        read_path,
                    },
                );
            }
        }
        "user" => {
            for block in blocks.iter_mut() {
                if let Some(data_b64) = take_inline(block) {
                    out.push(TranscriptImage::Inline {
                        data_b64,
                        tool: None,
                        tool_use_id: None,
                        read_path: None,
                    });
                    continue;
                }
                if block.get("type").and_then(Value::as_str) != Some("tool_result") {
                    continue;
                }
                let tool_use_id = block
                    .get("tool_use_id")
                    .and_then(Value::as_str)
                    .map(str::to_owned);
                let tool = tool_use_id.as_deref().and_then(|id| tool_uses.get(id));
                let (tool_name, read_path) = match tool {
                    Some(t) => (Some(t.name.clone()), t.read_path.clone()),
                    None => (None, None),
                };
                let Some(inner) = block.get_mut("content").and_then(Value::as_array_mut) else {
                    continue;
                };
                for item in inner.iter_mut() {
                    if let Some(data_b64) = take_inline(item) {
                        out.push(TranscriptImage::Inline {
                            data_b64,
                            tool: tool_name.clone(),
                            tool_use_id: tool_use_id.clone(),
                            read_path: read_path.clone(),
                        });
                    }
                }
            }
        }
        _ => {}
    }
}

#[cfg(test)]
pub mod tests {
    use super::*;

    pub const FIXTURE: &str = include_str!("testdata/claude_transcript.jsonl");
    pub const PNG_2X2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAIAAAACCAIAAAD91JpzAAAAEElEQVR4nGP4z8AARAwQCgAf7gP9i18U1AAAAABJRU5ErkJggg==";
    const PNG_1X2: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAACCAIAAAAW4yFwAAAADklEQVR4nGPg5ORkAGIAAOAAN/khgYgAAAAASUVORK5CYII=";
    const PNG_1X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAIAAACQd1PeAAAADElEQVR4nGNg+M8AAAICAQB7CYF4AAAAAElFTkSuQmCC";
    const PNG_3X1: &str = "iVBORw0KGgoAAAANSUhEUgAAAAMAAAABCAIAAACUgoPjAAAADUlEQVR4nGNgYPgPQQAL/gL+kc2Z/gAAAABJRU5ErkJggg==";

    pub fn temp_dir(label: &str) -> PathBuf {
        use std::sync::atomic::{AtomicU64, Ordering};
        static SEQ: AtomicU64 = AtomicU64::new(0);
        let p = std::env::temp_dir().join(format!(
            "velterm-media-{label}-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&p);
        std::fs::create_dir_all(&p).unwrap();
        p
    }

    #[test]
    fn parses_read_calls_tool_results_and_pasted_images_from_fixture() {
        let fixture = FIXTURE.replace("{{IMAGE_PATH}}", "/work/repo/chart.png");
        let mut tools = HashMap::new();
        let mut out = Vec::new();
        for line in fixture.lines().filter(|l| may_hold_image(l)) {
            parse_line(line, &mut tools, &mut out);
        }
        assert_eq!(
            out,
            vec![
                TranscriptImage::ReadPath {
                    tool_use_id: "toolu_01".into(),
                    path: "/work/repo/chart.png".into(),
                },
                TranscriptImage::Inline {
                    data_b64: PNG_1X2.into(),
                    tool: Some("Read".into()),
                    tool_use_id: Some("toolu_01".into()),
                    read_path: Some("/work/repo/chart.png".into()),
                },
                TranscriptImage::Inline {
                    data_b64: PNG_1X1.into(),
                    tool: None,
                    tool_use_id: None,
                    read_path: None,
                },
                TranscriptImage::Inline {
                    data_b64: PNG_3X1.into(),
                    tool: Some("mcp__browser__screenshot".into()),
                    tool_use_id: Some("toolu_02".into()),
                    read_path: None,
                },
            ]
        );
        // The non-image Read was remembered (for naming) but produced nothing.
        assert_eq!(tools["toolu_03"].read_path, None);
    }

    fn read_all(state: &mut TailState, path: &Path) -> Vec<TranscriptImage> {
        let mut out = Vec::new();
        read_new_images(state, path, |img| out.push(img)).unwrap();
        out
    }

    #[test]
    fn tails_incrementally_and_resets_on_truncation() {
        let dir = temp_dir("tail");
        let path = dir.join("t.jsonl");
        let fixture = FIXTURE.replace("{{IMAGE_PATH}}", "/work/repo/chart.png");
        let lines: Vec<&str> = fixture.lines().collect();
        let mut state = TailState::new("00000000-0000-4000-8000-000000000001", 0, 0);

        // First two lines plus half of the third: only complete lines are consumed.
        let mut first = format!("{}\n{}\n", lines[0], lines[1]);
        let consumed = first.len() as u64;
        first.push_str(&lines[2][..10]);
        std::fs::write(&path, &first).unwrap();
        let got = read_all(&mut state, &path);
        assert_eq!(got.len(), 1, "{got:?}");
        assert_eq!(state.offset, consumed);

        // Nothing new: nothing read, nothing returned.
        assert!(read_all(&mut state, &path).is_empty());
        assert_eq!(state.offset, consumed);

        // The rest arrives: only the new lines are parsed (the Read is not reported again).
        std::fs::write(&path, &fixture).unwrap();
        let got = read_all(&mut state, &path);
        assert_eq!(got.len(), 3, "{got:?}");
        assert!(
            got.iter()
                .all(|i| matches!(i, TranscriptImage::Inline { .. }))
        );
        assert_eq!(state.offset, fixture.len() as u64);

        // Truncate (rewrite shorter): start over from 0.
        std::fs::write(&path, format!("{}\n", lines[3])).unwrap();
        let got = read_all(&mut state, &path);
        assert_eq!(got.len(), 1);
        assert!(matches!(&got[0], TranscriptImage::Inline { data_b64, .. } if data_b64 == PNG_1X2));
        assert_eq!(state.offset, lines[3].len() as u64 + 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finds_transcript_by_slug_or_scan_and_validates_ids() {
        let dir = temp_dir("find");
        let uuid = "00000000-0000-4000-8000-000000000001";
        assert_eq!(project_slug("/home/me/.claude/x_y"), "-home-me--claude-x-y");
        let slugged = dir.join(project_slug("/work/repo"));
        std::fs::create_dir_all(&slugged).unwrap();
        std::fs::write(slugged.join(format!("{uuid}.jsonl")), b"").unwrap();
        assert_eq!(
            find_transcript(&dir, "/work/repo", uuid),
            Some(slugged.join(format!("{uuid}.jsonl")))
        );
        // A worktree cwd that doesn't match the slug is still found by scanning.
        assert_eq!(
            find_transcript(&dir, "/elsewhere", uuid),
            Some(slugged.join(format!("{uuid}.jsonl")))
        );
        assert_eq!(find_transcript(&dir, "/work/repo", "missing"), None);
        assert!(valid_agent_session_id(uuid));
        assert!(!valid_agent_session_id("../../etc/passwd"));
        assert!(!valid_agent_session_id(""));
        let _ = std::fs::remove_dir_all(&dir);
        let _ = PNG_2X2;
    }
}
