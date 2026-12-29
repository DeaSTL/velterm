//! Incremental markdown block parser + lightweight syntax highlighter emitting
//! immutable finalized blocks plus a single mutable streaming tail block.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpanStyle {
    Plain,
    Bold,
    CodeInline,
    Keyword,
    TypeName,
    StringLit,
    Comment,
    Number,
    Macro,
    Property,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StyledSpan {
    pub text: String,
    pub style: SpanStyle,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MdBlock {
    Heading {
        level: u8,
        text: String,
    },
    Paragraph {
        spans: Vec<StyledSpan>,
    },
    ListItem {
        bullet: String,
        spans: Vec<StyledSpan>,
    },
    Quote {
        spans: Vec<StyledSpan>,
    },
    CodeBlock {
        lang: String,
        raw: String,
        lines: Vec<Vec<StyledSpan>>,
    },
}

/// Parses markdown text into structured blocks (fenced code blocks, headings, bullets,
/// blockquotes, inline `` `code` `` and `**bold**` runs).
pub fn parse_markdown(input: &str) -> Vec<MdBlock> {
    let mut blocks = Vec::new();
    let mut in_code = false;
    let mut code_lang = String::new();
    let mut code_raw_lines: Vec<String> = Vec::new();
    let mut code_lines: Vec<Vec<StyledSpan>> = Vec::new();
    let mut para_buf = String::new();

    let flush_para = |buf: &mut String, out: &mut Vec<MdBlock>| {
        let trimmed = buf.trim();
        if !trimmed.is_empty() {
            out.push(MdBlock::Paragraph {
                spans: parse_inline_spans(trimmed),
            });
        }
        buf.clear();
    };

    for raw_line in input.lines() {
        let trimmed = raw_line.trim_start();
        if let Some(fence_rest) = trimmed.strip_prefix("```") {
            if in_code {
                blocks.push(MdBlock::CodeBlock {
                    lang: std::mem::take(&mut code_lang),
                    raw: std::mem::take(&mut code_raw_lines).join("\n"),
                    lines: std::mem::take(&mut code_lines),
                });
                in_code = false;
            } else {
                flush_para(&mut para_buf, &mut blocks);
                in_code = true;
                code_lang = fence_rest.trim().to_owned();
            }
            continue;
        }

        if in_code {
            code_raw_lines.push(raw_line.to_owned());
            code_lines.push(highlight_code_line_for_lang(raw_line, &code_lang));
            continue;
        }

        if trimmed.is_empty() {
            flush_para(&mut para_buf, &mut blocks);
            continue;
        }

        if let Some((level, rest)) = parse_heading(trimmed) {
            flush_para(&mut para_buf, &mut blocks);
            blocks.push(MdBlock::Heading {
                level,
                text: rest.to_owned(),
            });
            continue;
        }

        if let Some(rest) = trimmed.strip_prefix("> ") {
            flush_para(&mut para_buf, &mut blocks);
            blocks.push(MdBlock::Quote {
                spans: parse_inline_spans(rest),
            });
            continue;
        }

        if let Some(rest) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            flush_para(&mut para_buf, &mut blocks);
            blocks.push(MdBlock::ListItem {
                bullet: "•".to_owned(),
                spans: parse_inline_spans(rest),
            });
            continue;
        }

        if !para_buf.is_empty() {
            para_buf.push(' ');
        }
        para_buf.push_str(trimmed);
    }

    if in_code {
        blocks.push(MdBlock::CodeBlock {
            lang: code_lang,
            raw: code_raw_lines.join("\n"),
            lines: code_lines,
        });
    } else {
        flush_para(&mut para_buf, &mut blocks);
    }

    blocks
}

fn parse_heading(line: &str) -> Option<(u8, &str)> {
    let hashes = line.bytes().take_while(|&b| b == b'#').count();
    if (1..=6).contains(&hashes) {
        let rest = line.get(hashes..)?.strip_prefix(' ')?;
        return Some((hashes as u8, rest.trim()));
    }
    None
}

fn parse_inline_spans(text: &str) -> Vec<StyledSpan> {
    let mut out = Vec::new();
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut plain_start = 0;

    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 1 < bytes.len() && bytes[i + 1] == b'`' {
            if i > plain_start {
                out.push(StyledSpan {
                    text: text[plain_start..i].to_owned(),
                    style: SpanStyle::Plain,
                });
            }
            i += 1;
            plain_start = i;
            continue;
        }
        if bytes[i] == b'`' {
            let tick_count = bytes[i..].iter().take_while(|&&b| b == b'`').count();
            let delim = &text[i..i + tick_count];
            if let Some(rel_end) = text[i + tick_count..].find(delim) {
                if i > plain_start {
                    out.push(StyledSpan {
                        text: text[plain_start..i].to_owned(),
                        style: SpanStyle::Plain,
                    });
                }
                let inner = text[i + tick_count..i + tick_count + rel_end].trim();
                out.push(StyledSpan {
                    text: inner.to_owned(),
                    style: SpanStyle::CodeInline,
                });
                i = i + tick_count + rel_end + tick_count;
                plain_start = i;
                continue;
            }
        } else if text[i..].starts_with("**")
            && let Some(rel_end) = text[i + 2..].find("**")
        {
            if i > plain_start {
                out.push(StyledSpan {
                    text: text[plain_start..i].to_owned(),
                    style: SpanStyle::Plain,
                });
            }
            out.push(StyledSpan {
                text: text[i + 2..i + 2 + rel_end].to_owned(),
                style: SpanStyle::Bold,
            });
            i = i + 2 + rel_end + 2;
            plain_start = i;
            continue;
        }
        if let Some(ch) = text[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
    }

    if plain_start < text.len() {
        out.push(StyledSpan {
            text: text[plain_start..].to_owned(),
            style: SpanStyle::Plain,
        });
    }
    if out.is_empty() {
        out.push(StyledSpan {
            text: text.to_owned(),
            style: SpanStyle::Plain,
        });
    }
    out
}

const KEYWORDS_COMMON: &[&str] = &[
    "fn", "pub", "async", "await", "let", "mut", "struct", "enum", "impl", "trait", "for", "if",
    "else", "match", "return", "use", "mod", "const", "static", "where", "while", "loop", "true",
    "false", "self", "Self", "in", "as", "ref", "move", "unsafe", "extern", "crate", "super",
    "break", "continue", "dyn", "type", "function", "export", "import", "from", "class", "interface",
    "extends", "implements", "new", "var", "null", "undefined", "void", "typeof", "readonly",
    "def", "None", "True", "False", "lambda", "with", "yield", "raise", "try", "except", "finally",
    "pass", "elif", "and", "or", "not", "is", "func", "guard", "actor", "protocol", "extension",
    "private", "public", "internal", "fileprivate", "open", "override", "final", "defer", "go",
    "chan", "select", "package", "switch", "case", "default", "fallthrough", "nil", "SELECT",
    "FROM", "WHERE", "INSERT", "INTO", "VALUES", "UPDATE", "DELETE", "CREATE", "TABLE", "INDEX",
    "ORDER", "BY", "LIMIT", "JOIN", "LEFT", "ON", "AND", "OR", "NOT", "NULL", "PRIMARY", "KEY",
];

/// Infers a short syntax-highlighting language tag from a file path or extension.
pub fn lang_from_path(path: &str) -> &'static str {
    let ext = path.rsplit('.').next().unwrap_or("").to_ascii_lowercase();
    match ext.as_str() {
        "rs" => "rust",
        "ts" | "tsx" | "mts" => "ts",
        "js" | "jsx" | "mjs" | "cjs" => "js",
        "py" | "pyi" => "python",
        "swift" => "swift",
        "go" => "go",
        "json" | "jsonc" => "json",
        "toml" => "toml",
        "yaml" | "yml" => "yaml",
        "sh" | "bash" | "zsh" => "sh",
        "sql" => "sql",
        "c" | "h" | "cc" | "cpp" | "hpp" => "cpp",
        "md" | "markdown" => "md",
        _ => "",
    }
}

/// Fast, zero-regex line highlighter for common programming languages.
pub fn highlight_code_line(line: &str) -> Vec<StyledSpan> {
    highlight_code_line_for_lang(line, "")
}

/// Language-aware zero-regex line highlighter supporting Rust, TS/JS, Python, Swift, Go,
/// JSON, TOML/YAML, Shell, SQL, and C/C++.
pub fn highlight_code_line_for_lang(line: &str, lang: &str) -> Vec<StyledSpan> {
    let lang = lang.trim().to_ascii_lowercase();
    let hash_comments = matches!(
        lang.as_str(),
        "py" | "python" | "sh" | "bash" | "zsh" | "shell" | "toml" | "yaml" | "yml" | "rb" | ""
    );
    let dash_comments = matches!(lang.as_str(), "sql" | "lua" | "haskell");
    let is_json = matches!(lang.as_str(), "json" | "jsonc");
    let is_config = matches!(lang.as_str(), "toml" | "yaml" | "yml");

    let mut out = Vec::new();
    let bytes = line.as_bytes();
    let mut i = 0;

    // TOML section headers `[dependencies]`
    if is_config && line.trim_start().starts_with('[') && line.trim_end().ends_with(']') {
        return vec![StyledSpan {
            text: line.to_owned(),
            style: SpanStyle::TypeName,
        }];
    }

    while i < bytes.len() {
        // Line comments
        if line[i..].starts_with("//")
            || (dash_comments && line[i..].starts_with("--"))
            || (hash_comments
                && bytes[i] == b'#'
                && !line[i..].starts_with("#[")
                && !line[i..].starts_with("#!["))
        {
            out.push(StyledSpan {
                text: line[i..].to_owned(),
                style: SpanStyle::Comment,
            });
            break;
        }

        // Rust attributes `#[...]` / `#![...]`
        if line[i..].starts_with("#[") || line[i..].starts_with("#![") {
            let start = i;
            let mut depth = 0usize;
            while i < bytes.len() {
                if bytes[i] == b'[' {
                    depth += 1;
                } else if bytes[i] == b']' {
                    depth = depth.saturating_sub(1);
                    i += 1;
                    if depth == 0 {
                        break;
                    }
                    continue;
                }
                i += 1;
            }
            out.push(StyledSpan {
                text: line[start..i].to_owned(),
                style: SpanStyle::Macro,
            });
            continue;
        }

        // Decorators / Swift attributes (`@MainActor`, `@dataclass`)
        if bytes[i] == b'@'
            && i + 1 < bytes.len()
            && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
        {
            let start = i;
            i += 1;
            while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                i += 1;
            }
            out.push(StyledSpan {
                text: line[start..i].to_owned(),
                style: SpanStyle::Macro,
            });
            continue;
        }

        // String literals (`"`, `'`, or JS/TS template `` ` ``)
        if bytes[i] == b'"' || bytes[i] == b'\'' || bytes[i] == b'`' {
            let quote = bytes[i];
            // Rust lifetime `'a` / `'static` — don't treat as an unclosed string literal!
            if quote == b'\''
                && matches!(lang.as_str(), "rs" | "rust" | "")
                && i + 1 < bytes.len()
                && (bytes[i + 1].is_ascii_alphabetic() || bytes[i + 1] == b'_')
                && !line[i + 1..].starts_with(|c: char| c != '\'' && line[i + 2..].starts_with('\''))
            {
                let start = i;
                i += 1;
                while i < bytes.len() && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_') {
                    i += 1;
                }
                out.push(StyledSpan {
                    text: line[start..i].to_owned(),
                    style: SpanStyle::Macro,
                });
                continue;
            }
            let start = i;
            i += 1;
            while i < bytes.len() {
                if bytes[i] == b'\\' && i + 1 < bytes.len() {
                    i += 2;
                    continue;
                }
                let b = bytes[i];
                i += 1;
                if b == quote {
                    break;
                }
            }
            let is_json_key = is_json && line[i..].trim_start().starts_with(':');
            out.push(StyledSpan {
                text: line[start..i].to_owned(),
                style: if is_json_key {
                    SpanStyle::Property
                } else {
                    SpanStyle::StringLit
                },
            });
            continue;
        }

        // Identifiers, keywords, macros (`println!`), config keys (`key = ...` / `key: ...`), types
        if bytes[i].is_ascii_alphabetic() || bytes[i] == b'_' {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || (is_config && bytes[i] == b'-'))
            {
                i += 1;
            }
            if i < bytes.len() && bytes[i] == b'!' {
                i += 1;
                out.push(StyledSpan {
                    text: line[start..i].to_owned(),
                    style: SpanStyle::Macro,
                });
                continue;
            }
            let word = &line[start..i];
            let rest_trim = line[i..].trim_start();
            let style = if is_config
                && (rest_trim.starts_with('=') || rest_trim.starts_with(':'))
                && line[..start].trim().is_empty()
            {
                SpanStyle::Property
            } else if KEYWORDS_COMMON.contains(&word) {
                SpanStyle::Keyword
            } else if word.bytes().next().is_some_and(|b| b.is_ascii_uppercase()) {
                SpanStyle::TypeName
            } else {
                SpanStyle::Plain
            };
            out.push(StyledSpan {
                text: word.to_owned(),
                style,
            });
            continue;
        }

        // Numbers (decimal, hex `0x..`, floats)
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len()
                && (bytes[i].is_ascii_alphanumeric() || bytes[i] == b'_' || bytes[i] == b'.')
            {
                i += 1;
            }
            out.push(StyledSpan {
                text: line[start..i].to_owned(),
                style: SpanStyle::Number,
            });
            continue;
        }

        let start = i;
        if let Some(ch) = line[i..].chars().next() {
            i += ch.len_utf8();
        } else {
            break;
        }
        if let Some(last) = out.last_mut()
            && last.style == SpanStyle::Plain
        {
            last.text.push_str(&line[start..i]);
        } else {
            out.push(StyledSpan {
                text: line[start..i].to_owned(),
                style: SpanStyle::Plain,
            });
        }
    }
    out
}

/// Word-wraps styled inline spans (`Plain`, `Bold`, `CodeInline`) into visual lines while
/// preserving every span's exact style across line breaks.
pub fn wrap_styled_spans<F>(
    spans: &[StyledSpan],
    max_width: f32,
    mut measure: F,
) -> Vec<Vec<StyledSpan>>
where
    F: FnMut(&str, SpanStyle) -> f32,
{
    if max_width <= 8.0 {
        return vec![spans.to_vec()];
    }
    let mut lines: Vec<Vec<StyledSpan>> = Vec::new();
    let mut cur_line: Vec<StyledSpan> = Vec::new();
    let mut cur_w = 0.0f32;

    let push_seg = |cur_line: &mut Vec<StyledSpan>, style: SpanStyle, seg: &str| {
        if seg.is_empty() {
            return;
        }
        if let Some(last) = cur_line.last_mut()
            && last.style == style
            && style != SpanStyle::CodeInline
        {
            last.text.push_str(seg);
        } else {
            cur_line.push(StyledSpan {
                text: seg.to_owned(),
                style,
            });
        }
    };

    for sp in spans {
        if sp.style == SpanStyle::CodeInline {
            let w = measure(&sp.text, SpanStyle::CodeInline);
            if cur_w > 0.0 && cur_w + w > max_width {
                lines.push(std::mem::take(&mut cur_line));
                cur_w = 0.0;
            }
            push_seg(&mut cur_line, SpanStyle::CodeInline, &sp.text);
            cur_w += w;
            continue;
        }

        // Split plain/bold text preserving whitespace tokens
        let mut token = String::new();
        let mut is_ws = false;
        let mut tokens: Vec<String> = Vec::new();
        for ch in sp.text.chars() {
            let w = ch.is_whitespace();
            if !token.is_empty() && w != is_ws {
                tokens.push(std::mem::take(&mut token));
            }
            is_ws = w;
            token.push(ch);
        }
        if !token.is_empty() {
            tokens.push(token);
        }

        for tok in tokens {
            let ws_only = tok.chars().all(char::is_whitespace);
            if ws_only && cur_w == 0.0 {
                continue;
            }
            let tw = measure(&tok, sp.style);
            if cur_w > 0.0 && !ws_only && cur_w + tw > max_width {
                // Trim trailing whitespace on wrapped line
                if let Some(last) = cur_line.last_mut()
                    && last.style != SpanStyle::CodeInline
                {
                    let trimmed = last.text.trim_end().to_owned();
                    last.text = trimmed;
                }
                lines.push(std::mem::take(&mut cur_line));
                cur_w = 0.0;
            }
            push_seg(&mut cur_line, sp.style, &tok);
            cur_w += tw;
        }
    }

    if !cur_line.is_empty() || lines.is_empty() {
        lines.push(cur_line);
    }
    lines
}

/// Word-wraps `text` into visual lines constrained by `max_width` using a caller-supplied
/// measurement closure (keeps `velterm-layout` 100% decoupled from `TextEngine`/GPU).
pub fn wrap_text<F>(text: &str, max_width: f32, mut measure: F) -> Vec<String>
where
    F: FnMut(&str) -> f32,
{
    if max_width <= 8.0 {
        return vec![text.to_owned()];
    }
    let mut lines = Vec::new();
    for raw in text.split('\n') {
        if raw.is_empty() {
            lines.push(String::new());
            continue;
        }
        let mut current = String::new();
        for word in raw.split_whitespace() {
            if current.is_empty() {
                if measure(word) <= max_width {
                    current.push_str(word);
                } else {
                    // Hard-wrap single ultra-long token (paths / hashes)
                    for ch in word.chars() {
                        let mut probe = current.clone();
                        probe.push(ch);
                        if !current.is_empty() && measure(&probe) > max_width {
                            lines.push(std::mem::take(&mut current));
                        }
                        current.push(ch);
                    }
                }
            } else {
                let mut probe = current.clone();
                probe.push(' ');
                probe.push_str(word);
                if measure(&probe) <= max_width {
                    current = probe;
                } else {
                    lines.push(std::mem::take(&mut current));
                    current.push_str(word);
                }
            }
        }
        lines.push(current);
    }
    if lines.is_empty() {
        lines.push(String::new());
    }
    lines
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_headings_bullets_inline_code_and_fenced_blocks() {
        let md = "# Title\nHello **world** with `cargo test`\n- item one\n```rust\npub fn main() {}\n```";
        let blocks = parse_markdown(md);
        assert_eq!(blocks.len(), 4);
        assert!(matches!(blocks[0], MdBlock::Heading { level: 1, .. }));
        assert!(matches!(blocks[1], MdBlock::Paragraph { .. }));
        assert!(matches!(blocks[2], MdBlock::ListItem { .. }));
        assert!(matches!(blocks[3], MdBlock::CodeBlock { .. }));
    }

    #[test]
    fn wraps_text_cleanly_at_width_budget() {
        let wrapped = wrap_text("one two three four five", 10.0, |s| s.len() as f32);
        assert_eq!(wrapped, vec!["one two", "three four", "five"]);
    }

    #[test]
    fn wraps_styled_spans_preserving_inline_code_and_bold() {
        let spans = parse_inline_spans("Run `cargo test` for **all** crates");
        let lines = wrap_styled_spans(&spans, 18.0, |s, st| {
            let pad = if st == SpanStyle::CodeInline { 2.0 } else { 0.0 };
            s.len() as f32 + pad
        });
        assert!(lines.len() >= 2);
        let has_code = lines
            .iter()
            .flatten()
            .any(|sp| sp.style == SpanStyle::CodeInline && sp.text == "cargo test");
        let has_bold = lines
            .iter()
            .flatten()
            .any(|sp| sp.style == SpanStyle::Bold && sp.text == "all");
        assert!(has_code && has_bold);
    }

    #[test]
    fn highlights_rust_macros_attributes_lifetimes_and_json_keys() {
        let rs = highlight_code_line_for_lang("#[derive(Debug)] pub fn run<'a>() { println!(\"hi\"); }", "rust");
        assert!(rs.iter().any(|s| s.style == SpanStyle::Macro && s.text == "#[derive(Debug)]"));
        assert!(rs.iter().any(|s| s.style == SpanStyle::Macro && s.text == "'a"));
        assert!(rs.iter().any(|s| s.style == SpanStyle::Macro && s.text == "println!"));
        assert!(rs.iter().any(|s| s.style == SpanStyle::StringLit && s.text == "\"hi\""));

        let js = highlight_code_line_for_lang("  \"model\": \"claude-sonnet\",", "json");
        assert!(js.iter().any(|s| s.style == SpanStyle::Property && s.text == "\"model\""));
        assert!(js.iter().any(|s| s.style == SpanStyle::StringLit && s.text == "\"claude-sonnet\""));
        assert_eq!(lang_from_path("crates/v2-ui/src/app.rs"), "rust");
    }
}
