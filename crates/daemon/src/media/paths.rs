//! Finding image paths in terminal text and resolving them to files.

use std::path::{Path, PathBuf};

const IMAGE_EXTS: [&[u8]; 5] = [b"png", b"jpg", b"jpeg", b"gif", b"webp"];
/// Longest delimited (quoted / bracketed) span searched for a path containing spaces.
const MAX_SPAN: usize = 4096;

/// True if `path` ends in `.png`, `.jpg`, `.jpeg`, `.gif` or `.webp` (any case).
pub fn has_image_ext(path: &str) -> bool {
    let b = path.as_bytes();
    b.iter().rposition(|&c| c == b'.').is_some_and(|dot| {
        IMAGE_EXTS
            .iter()
            .any(|e| b[dot + 1..].eq_ignore_ascii_case(e))
    })
}

/// Byte offsets just past each image extension in `line` that ends a path-like token
/// (`x.png`, `x.png:12`, `x.png)`, `x.png.` but not `x.pngs`, `x.png.bak` or `x.png/`).
fn ext_ends(line: &str) -> impl Iterator<Item = usize> + '_ {
    let b = line.as_bytes();
    b.iter().enumerate().filter_map(move |(i, &c)| {
        if c != b'.' || i == 0 {
            return None;
        }
        IMAGE_EXTS.iter().find_map(|ext| {
            let end = i + 1 + ext.len();
            (end <= b.len() && b[i + 1..end].eq_ignore_ascii_case(ext) && ends_token(b, end))
                .then_some(end)
        })
    })
}

fn ends_token(b: &[u8], end: usize) -> bool {
    match b.get(end) {
        Some(c) if c.is_ascii_alphanumeric() || matches!(c, b'_' | b'-' | b'/' | b'\\') => false,
        Some(b'.') => !b.get(end + 1).is_some_and(|c| c.is_ascii_alphanumeric()),
        None | Some(_) => true,
    }
}

/// Cheap pre-filter: could this line mention an image path at all?
pub fn line_may_reference_image(line: &str) -> bool {
    ext_ends(line).next().is_some()
}

/// Characters that end a bare (unquoted) path token when scanning backwards.
fn is_bare_delim(c: char) -> bool {
    c.is_whitespace()
        || matches!(
            c,
            '"' | '\''
                | '`'
                | '('
                | ')'
                | '['
                | ']'
                | '<'
                | '>'
                | '{'
                | '}'
                | '|'
                | ','
                | ';'
                | '='
        )
        || (!c.is_ascii() && !c.is_alphanumeric())
}

/// Turns a raw token into a path string: unwraps `file://` URLs (percent-decoded), drops
/// other URLs, and peels a `label:` prefix glued to an absolute path (`saved:/tmp/a.png`).
fn normalize_token(raw: &str) -> Option<String> {
    let tok = raw.trim();
    if tok.is_empty() {
        return None;
    }
    let lower = tok.to_ascii_lowercase();
    if let Some(at) = lower.find("file://") {
        let mut rest = &tok[at + "file://".len()..];
        if rest.len() >= 9 && rest[..9].eq_ignore_ascii_case("localhost") {
            rest = &rest[9..];
        }
        if !rest.starts_with('/') {
            return None;
        }
        return Some(percent_decode(rest));
    }
    if tok.contains("://") {
        return None;
    }
    if !tok.starts_with(['/', '~', '.'])
        && let Some(colon) = tok.find(':')
        && tok[colon + 1..].starts_with(['/', '~'])
    {
        return Some(tok[colon + 1..].to_owned());
    }
    Some(tok.to_owned())
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%'
            && let Some(hex) = b.get(i + 1..i + 3)
            && let Ok(v) = u8::from_str_radix(std::str::from_utf8(hex).unwrap_or("zz"), 16)
        {
            out.push(v);
            i += 3;
            continue;
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Skips a `:12` or `:12:5` line/column suffix starting at `at`.
fn skip_line_suffix(b: &[u8], mut at: usize) -> usize {
    for _ in 0..2 {
        if b.get(at) == Some(&b':') && b.get(at + 1).is_some_and(u8::is_ascii_digit) {
            at += 1;
            while b.get(at).is_some_and(u8::is_ascii_digit) {
                at += 1;
            }
        }
    }
    at
}

/// Image path candidates mentioned in one logical line of terminal text, in order, deduped.
/// Recognises absolute, `~` and relative paths, `file://` URLs, Markdown `![alt](path)`,
/// paths in quotes, backticks, parentheses or angle brackets (which may contain spaces), and
/// paths followed by punctuation or a `:line` suffix. Whether a candidate is really an image
/// is decided later from the file's magic bytes.
pub fn extract_candidates(line: &str) -> Vec<String> {
    let b = line.as_bytes();
    let mut out: Vec<String> = Vec::new();
    let mut push = |raw: &str| {
        if let Some(p) = normalize_token(raw)
            && has_image_ext(&p)
            && !out.contains(&p)
        {
            out.push(p);
        }
    };
    for end in ext_ends(line) {
        // Delimited span (may contain spaces): the closing delimiter right after the
        // extension (or its `:line` suffix) pairs with the nearest matching opener before it.
        let after = skip_line_suffix(b, end);
        let opener = match b.get(after) {
            Some(b'"') => Some(b'"'),
            Some(b'\'') => Some(b'\''),
            Some(b'`') => Some(b'`'),
            Some(b')') => Some(b'('),
            Some(b'>') => Some(b'<'),
            _ => None,
        };
        if let Some(open) = opener
            && let Some(start) = b[..end].iter().rposition(|&c| c == open)
            // A parenthesised span only counts as a Markdown link target: `](...)`.
            && (open != b'(' || start > 0 && b[start - 1] == b']')
            && end - start <= MAX_SPAN
            && line.is_char_boundary(start + 1)
        {
            let span = &line[start + 1..end];
            if span.contains(char::is_whitespace) {
                push(span);
            }
        }
        // Bare token: walk back to the nearest delimiter.
        let start = line[..end]
            .char_indices()
            .rev()
            .find(|&(_, c)| is_bare_delim(c))
            .map_or(0, |(i, c)| i + c.len_utf8());
        push(&line[start..end]);
    }
    out
}

/// Resolves a candidate against the session's cwd (`~` expands to `home`). The result is not
/// canonicalised; see `open_image_file`.
pub fn resolve(candidate: &str, cwd: &Path, home: &Path) -> PathBuf {
    if candidate == "~" {
        return home.to_path_buf();
    }
    if let Some(rest) = candidate.strip_prefix("~/") {
        return home.join(rest);
    }
    let p = Path::new(candidate);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        cwd.join(p)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn c(line: &str) -> Vec<String> {
        extract_candidates(line)
    }

    #[test]
    fn extracts_absolute_home_and_relative_paths() {
        assert_eq!(c("wrote /tmp/out/shot.png"), ["/tmp/out/shot.png"]);
        assert_eq!(c("see ~/Pictures/a.JPG now"), ["~/Pictures/a.JPG"]);
        assert_eq!(c("./img/x.jpeg and ../y.gif"), ["./img/x.jpeg", "../y.gif"]);
        assert_eq!(c("assets/logo.WebP"), ["assets/logo.WebP"]);
        assert_eq!(c("plain.png"), ["plain.png"]);
    }

    #[test]
    fn strips_trailing_punctuation_and_line_suffixes() {
        assert_eq!(c("Saved to /tmp/a.png."), ["/tmp/a.png"]);
        assert_eq!(
            c("files: /tmp/a.png, /tmp/b.png; done!"),
            ["/tmp/a.png", "/tmp/b.png"]
        );
        assert_eq!(c("src/ui/icon.png:12 is used"), ["src/ui/icon.png"]);
        assert_eq!(c("src/ui/icon.png:12:5"), ["src/ui/icon.png"]);
        assert_eq!(c("is it /tmp/a.png?"), ["/tmp/a.png"]);
    }

    #[test]
    fn handles_quotes_backticks_parens_markdown_and_urls() {
        assert_eq!(c(r#"open "/tmp/a.png""#), ["/tmp/a.png"]);
        assert_eq!(c("open '/tmp/a.png'"), ["/tmp/a.png"]);
        assert_eq!(c("open `/tmp/a.png`"), ["/tmp/a.png"]);
        assert_eq!(c("(see /tmp/a.png)"), ["/tmp/a.png"]);
        assert_eq!(c("![diagram](docs/arch.png)"), ["docs/arch.png"]);
        assert_eq!(c("[/tmp/a.png]"), ["/tmp/a.png"]);
        assert_eq!(c("<file:///tmp/a.png>"), ["/tmp/a.png"]);
        assert_eq!(
            c("file://localhost/tmp/my%20shot.png"),
            ["/tmp/my shot.png"]
        );
        assert_eq!(c("saved:/tmp/a.png"), ["/tmp/a.png"]);
        assert_eq!(c("--out=/tmp/a.png"), ["/tmp/a.png"]);
        assert!(c("https://example.com/a.png").is_empty());
        assert_eq!(c("  ⎿  Read(/tmp/a.png)"), ["/tmp/a.png"]);
        assert_eq!(c("│ /tmp/a.png │"), ["/tmp/a.png"]);
    }

    #[test]
    fn keeps_spaces_inside_delimiters() {
        assert_eq!(
            c(r#"Saved "/tmp/my shot.png" ok"#),
            ["/tmp/my shot.png", "shot.png"]
        );
        assert_eq!(
            c("![a](<docs/my diagram.png>)"),
            ["docs/my diagram.png", "diagram.png"]
        );
        assert_eq!(c("`/tmp/a b.png:3`"), ["/tmp/a b.png", "b.png"]);
    }

    #[test]
    fn ignores_non_image_extensions_and_lookalikes() {
        assert!(c("cargo build --release").is_empty());
        assert!(c("/tmp/a.pngx /tmp/b.png.bak /tmp/c.svg /tmp/d.png/inner").is_empty());
        assert!(c(".png").is_empty());
        assert!(!line_may_reference_image("just some text. more."));
        assert!(line_may_reference_image("x /tmp/a.PNG"));
    }

    #[test]
    fn wrapped_line_joined_by_the_terminal_reads_as_one_path() {
        // The PTY layer joins soft-wrapped rows into one logical line before extraction.
        let row1 = "Screenshot saved to /home/me/projects/very/long/director";
        let row2 = "y/name/screenshot-2026.png";
        assert_eq!(
            c(&format!("{row1}{row2}")),
            ["/home/me/projects/very/long/directory/name/screenshot-2026.png"]
        );
    }

    #[test]
    fn resolves_relative_home_and_absolute() {
        let cwd = Path::new("/work/repo");
        let home = Path::new("/home/me");
        assert_eq!(
            resolve("a/b.png", cwd, home),
            Path::new("/work/repo/a/b.png")
        );
        assert_eq!(
            resolve("./b.png", cwd, home),
            Path::new("/work/repo/./b.png")
        );
        assert_eq!(resolve("~/b.png", cwd, home), Path::new("/home/me/b.png"));
        assert_eq!(resolve("/x/b.png", cwd, home), Path::new("/x/b.png"));
    }
}
