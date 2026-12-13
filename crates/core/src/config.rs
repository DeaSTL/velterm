//! Minimal zero-dependency config & saved prompt loader (`~/.config/velterm/config.toml`).
//!
//! Example `~/.config/velterm/config.toml`:
//! ```toml
//! notifications = true
//! auto_mcp = true
//!
//! [[prompts]]
//! name = "audit"
//! body = "Audit the current diff for bugs, edge cases, and missing tests."
//! ```

use crate::store::uid_tmp_dir;
use crate::tools::normalize_tool_id;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPrompt {
    pub name: String,
    pub body: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserConfig {
    pub notifications: bool,
    pub auto_mcp: bool,
    pub default_tool: Option<String>,
    pub prompts: Vec<SavedPrompt>,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            notifications: true,
            auto_mcp: true,
            default_tool: None,
            prompts: Vec::new(),
        }
    }
}

pub fn config_path() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("velterm"))
        .unwrap_or_else(uid_tmp_dir)
        .join("config.toml")
}

pub fn load_config() -> UserConfig {
    load_config_from(&config_path())
}

pub fn load_config_from(path: &Path) -> UserConfig {
    let Ok(text) = std::fs::read_to_string(path) else {
        return UserConfig::default();
    };
    parse_config(&text)
}

pub fn parse_config(text: &str) -> UserConfig {
    let mut cfg = UserConfig::default();
    #[derive(PartialEq)]
    enum Section {
        Root,
        PromptsTable,
        PromptItem,
        Opacity,
        Other,
    }
    let mut sec = Section::Root;
    let mut cur_name = String::new();
    let mut cur_body = String::new();

    let flush_item = |prompts: &mut Vec<SavedPrompt>, name: &mut String, body: &mut String| {
        if !name.trim().is_empty() && !body.trim().is_empty() {
            prompts.push(SavedPrompt {
                name: name.trim().to_owned(),
                body: body.trim().to_owned(),
            });
        }
        name.clear();
        body.clear();
    };

    let lines: Vec<&str> = text.lines().collect();
    let mut i = 0usize;
    while i < lines.len() {
        let raw_line = lines[i];
        i += 1;
        let trimmed_raw = raw_line.trim();
        if trimmed_raw.is_empty() || trimmed_raw.starts_with('#') {
            continue;
        }
        let header_candidate = strip_inline_comment(trimmed_raw).trim();
        if header_candidate == "[[prompts]]" {
            if sec == Section::PromptItem {
                flush_item(&mut cfg.prompts, &mut cur_name, &mut cur_body);
            }
            sec = Section::PromptItem;
            continue;
        }
        if header_candidate == "[prompts]" {
            if sec == Section::PromptItem {
                flush_item(&mut cfg.prompts, &mut cur_name, &mut cur_body);
            }
            sec = Section::PromptsTable;
            continue;
        }
        if header_candidate == "[opacity]" {
            if sec == Section::PromptItem {
                flush_item(&mut cfg.prompts, &mut cur_name, &mut cur_body);
            }
            sec = Section::Opacity;
            continue;
        }
        if header_candidate.starts_with('[') && header_candidate.ends_with(']') {
            if sec == Section::PromptItem {
                flush_item(&mut cfg.prompts, &mut cur_name, &mut cur_body);
            }
            sec = Section::Other;
            continue;
        }

        let Some((raw_k, raw_v)) = trimmed_raw.split_once('=') else {
            continue;
        };
        let key = raw_k.trim();
        let val_trim_raw = raw_v.trim();

        // Handle multi-line `"""..."""` basic strings and `'''...'''` literal strings
        // before stripping `#` comments so `#` inside multi-line strings is preserved.
        let value = if let Some(after_open) = val_trim_raw.strip_prefix("\"\"\"") {
            let raw_multi = collect_multiline(after_open, "\"\"\"", true, &lines, &mut i);
            unescape_basic_str(&raw_multi)
        } else if let Some(after_open) = val_trim_raw.strip_prefix("'''") {
            collect_multiline(after_open, "'''", false, &lines, &mut i)
        } else {
            let stripped = strip_inline_comment(val_trim_raw).trim();
            unquote_toml_str(stripped)
        };

        match sec {
            Section::Root => match key {
                "notifications" => {
                    if let Some(b) = parse_bool(&value) {
                        cfg.notifications = b;
                    } else {
                        eprintln!(
                            "velterm: config.toml: invalid boolean for `notifications`: {value:?}"
                        );
                    }
                }
                "auto_mcp" => {
                    if let Some(b) = parse_bool(&value) {
                        cfg.auto_mcp = b;
                    } else {
                        eprintln!(
                            "velterm: config.toml: invalid boolean for `auto_mcp`: {value:?}"
                        );
                    }
                }
                "default_tool" => {
                    let norm = normalize_tool_id(&value);
                    if !norm.is_empty() {
                        cfg.default_tool = Some(norm.to_owned());
                    }
                }
                "theme" => {
                    // Managed directly by `vellum::theme::load_saved_theme` / `save_theme`.
                }
                _ => {
                    eprintln!("velterm: config.toml: unknown config key `{key}`");
                }
            },
            Section::PromptsTable => {
                let clean_key = unquote_table_key(key);
                if !clean_key.is_empty() && !value.trim().is_empty() {
                    cfg.prompts.push(SavedPrompt {
                        name: clean_key,
                        body: value.trim().to_owned(),
                    });
                }
            }
            Section::PromptItem => match key {
                "name" => cur_name = value,
                "body" | "prompt" | "text" => cur_body = value,
                _ => {
                    eprintln!("velterm: config.toml: unknown [[prompts]] key `{key}`");
                }
            },
            // `[opacity]` is managed directly by `vellum::opacity::load_opacity` / `save_opacity`.
            Section::Opacity | Section::Other => {}
        }
    }

    if sec == Section::PromptItem {
        flush_item(&mut cfg.prompts, &mut cur_name, &mut cur_body);
    }
    cfg
}

fn strip_inline_comment(line: &str) -> &str {
    let mut in_double = false;
    let mut in_single = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if in_double {
            if escaped {
                escaped = false;
            } else if ch == '\\' {
                escaped = true;
            } else if ch == '"' {
                in_double = false;
            }
        } else if in_single {
            if ch == '\'' {
                in_single = false;
            }
        } else {
            match ch {
                '"' => in_double = true,
                '\'' => in_single = true,
                '#' => return &line[..idx],
                _ => {}
            }
        }
    }
    line
}

fn find_unescaped_delim(s: &str, delim: &str, allow_escapes: bool) -> Option<usize> {
    if !allow_escapes {
        return s.find(delim);
    }
    let mut escaped = false;
    for (idx, ch) in s.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if ch == '\\' {
            escaped = true;
            continue;
        }
        if s[idx..].starts_with(delim) {
            return Some(idx);
        }
    }
    None
}

fn collect_multiline(
    after_open: &str,
    delim: &str,
    allow_escapes: bool,
    lines: &[&str],
    i: &mut usize,
) -> String {
    if let Some(pos) = find_unescaped_delim(after_open, delim, allow_escapes) {
        return after_open[..pos].to_owned();
    }
    let mut acc = String::new();
    if !after_open.is_empty() {
        acc.push_str(after_open);
        acc.push('\n');
    }
    while *i < lines.len() {
        let ln = lines[*i];
        *i += 1;
        if let Some(pos) = find_unescaped_delim(ln, delim, allow_escapes) {
            acc.push_str(&ln[..pos]);
            break;
        }
        acc.push_str(ln);
        acc.push('\n');
    }
    acc
}

fn unescape_basic_str(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut chars = raw.chars();
    while let Some(c) = chars.next() {
        if c == '\\' {
            match chars.next() {
                Some('n') => out.push('\n'),
                Some('t') => out.push('\t'),
                Some('r') => out.push('\r'),
                Some('"') => out.push('"'),
                Some('\\') => out.push('\\'),
                Some(other) => {
                    out.push('\\');
                    out.push(other);
                }
                None => break,
            }
        } else {
            out.push(c);
        }
    }
    out
}

fn unquote_table_key(key: &str) -> String {
    let trimmed = key.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('"') && trimmed.ends_with('"') {
        unescape_basic_str(&trimmed[1..trimmed.len() - 1])
    } else if trimmed.len() >= 2 && trimmed.starts_with('\'') && trimmed.ends_with('\'') {
        trimmed[1..trimmed.len() - 1].to_owned()
    } else {
        trimmed.trim_matches(|c| c == '"' || c == '\'').to_owned()
    }
}

fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "true" | "1" | "yes" => Some(true),
        "false" | "0" | "no" => Some(false),
        _ => None,
    }
}

fn unquote_toml_str(raw: &str) -> String {
    let trimmed = raw.trim();
    if let Some(rest) = trimmed.strip_prefix('"') {
        let inner = match find_unescaped_delim(rest, "\"", true) {
            Some(end) => &rest[..end],
            None => rest,
        };
        return unescape_basic_str(inner);
    }
    if let Some(rest) = trimmed.strip_prefix('\'') {
        return rest.split('\'').next().unwrap_or("").to_owned();
    }
    trimmed.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_root_flags_and_saved_prompts() {
        let src = r#"
# velterm config
notifications = false
auto_mcp = true
default_tool = "claude"

[[prompts]]
name = "review"
body = """
Inspect git diff.
Report P0/P1 bugs only.
"""

[prompts]
tests = "Run cargo test and fix failures.\nKeep diffs small."
"#;
        let cfg = parse_config(src);
        assert!(!cfg.notifications);
        assert!(cfg.auto_mcp);
        assert_eq!(cfg.default_tool.as_deref(), Some("claude"));
        assert_eq!(cfg.prompts.len(), 2);
        assert_eq!(cfg.prompts[0].name, "review");
        assert!(cfg.prompts[0].body.contains("Report P0/P1 bugs only."));
        assert_eq!(cfg.prompts[1].name, "tests");
        assert!(cfg.prompts[1].body.contains("Keep diffs small."));
    }

    #[test]
    fn parses_inline_comments_multiline_literals_escapes_and_normalized_tool() {
        let src = r#"
notifications = false # quiet mode
default_tool = "antigravity" # alias should normalize to agy

[[prompts]] # array item with inline comment
name = "audit #1" # inline comment outside quotes
body = """
Line 1\nLine 2 with \"quotes\" and # hash
"""

[[prompts]]
name = "literal"
body = '''
Keep \n verbatim and # hash
'''

[prompts] # table header with comment
'quick-fix' = "Check #42 and fix"
"#;
        let cfg = parse_config(src);
        assert!(!cfg.notifications);
        assert_eq!(cfg.default_tool.as_deref(), Some("agy"));
        assert_eq!(cfg.prompts.len(), 3);
        assert_eq!(cfg.prompts[0].name, "audit #1");
        assert!(cfg.prompts[0].body.contains("Line 1\nLine 2 with \"quotes\" and # hash"));
        assert_eq!(cfg.prompts[1].name, "literal");
        assert_eq!(cfg.prompts[1].body, "Keep \\n verbatim and # hash");
        assert_eq!(cfg.prompts[2].name, "quick-fix");
        assert_eq!(cfg.prompts[2].body, "Check #42 and fix");
    }

    #[test]
    fn recognizes_opacity_section_without_breaking_other_sections() {
        let src = r#"# User config
theme = "monolith"
notifications = true

[opacity]
content = 0.80 # subtle transparency
rail = 90%
header = 0.92
bar = 0.94
overlays = 0.95
scrim = 0.85
cell_bg = 0.90
unfocused = 0.95

[[prompts]]
name = "check"
body = "Run tests"
"#;
        let cfg = parse_config(src);
        assert!(cfg.notifications);
        assert_eq!(cfg.prompts.len(), 1);
        assert_eq!(cfg.prompts[0].name, "check");
        assert_eq!(cfg.prompts[0].body, "Run tests");
    }
}
