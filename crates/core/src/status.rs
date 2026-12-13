//! Fast, zero-regex-bloat terminal pane status classifier & summary extractor.
//!
//! Designed for microsecond classification on every poll tick with zero backtracking
//! and minimal heap allocation.

use crate::model::SessionStatus;
use crate::tools::normalize_tool_id;
use std::borrow::Cow;

/// Strips ANSI CSI/OSC/DCS/ESC escape sequences so status rules inspect plain visible text.
/// Zero-copy (`Cow::Borrowed`) when input contains no ESC (`0x1b`) or CR (`\r`).
pub fn strip_ansi(input: &str) -> Cow<'_, str> {
    let bytes = input.as_bytes();
    if !bytes.iter().any(|&b| b == 0x1b || b == b'\r') {
        return Cow::Borrowed(input);
    }

    let mut out = String::with_capacity(input.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == 0x1b {
            i += 1;
            if i >= bytes.len() {
                break;
            }
            match bytes[i] {
                b'[' => {
                    // CSI: ESC [ ... final byte 0x40..=0x7e
                    i += 1;
                    while i < bytes.len() && !(0x40..=0x7e).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() {
                        i += 1;
                    }
                }
                b']' | b'P' | b'X' | b'^' | b'_' => {
                    // OSC / DCS / SOS / PM / APC: terminated by BEL (0x07) or ST (ESC \)
                    i += 1;
                    while i < bytes.len() {
                        if bytes[i] == 0x07 {
                            i += 1;
                            break;
                        }
                        if bytes[i] == 0x1b && i + 1 < bytes.len() && bytes[i + 1] == b'\\' {
                            i += 2;
                            break;
                        }
                        i += 1;
                    }
                }
                0x20..=0x2f => {
                    // Intermediate bytes followed by final ASCII byte (e.g. ESC ( B)
                    i += 1;
                    while i < bytes.len() && (0x20..=0x2f).contains(&bytes[i]) {
                        i += 1;
                    }
                    if i < bytes.len() && bytes[i] < 0x80 {
                        i += 1;
                    }
                }
                b if b < 0x80 => {
                    // 2-byte ASCII ESC sequence
                    i += 1;
                }
                _ => {
                    // Multi-byte UTF-8 following stray ESC: do NOT split UTF-8 boundary.
                }
            }
        } else if bytes[i] == b'\r' {
            i += 1;
        } else if let Some(ch) = input[i..].chars().next() {
            out.push(ch);
            i += ch.len_utf8();
        } else {
            break;
        }
    }
    Cow::Owned(out)
}

/// Zero-alloc ASCII case-insensitive substring check.
fn contains_ci(haystack: &str, needle_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let n = needle_lower.as_bytes();
    if n.is_empty() {
        return true;
    }
    if n.len() > h.len() {
        return false;
    }
    h.windows(n.len())
        .any(|w| w.iter().zip(n).all(|(&a, &b)| a.to_ascii_lowercase() == b))
}

fn starts_with_ci(haystack: &str, prefix_lower: &str) -> bool {
    let h = haystack.as_bytes();
    let p = prefix_lower.as_bytes();
    h.len() >= p.len()
        && h[..p.len()]
            .iter()
            .zip(p)
            .all(|(&a, &b)| a.to_ascii_lowercase() == b)
}

fn is_shell_binary(cmd: &str) -> bool {
    let base = cmd.rsplit('/').next().unwrap_or(cmd).trim_start_matches('-');
    matches!(
        base,
        "sh" | "bash" | "zsh" | "fish" | "dash" | "ash" | "nu" | "nushell" | "ksh" | "tcsh" | "csh"
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClassifyResult {
    pub status: SessionStatus,
    /// `true` when `Working` came from an explicit working signal (spinner, "esc to interrupt",
    /// non-shell foreground command) rather than generic content change.
    pub explicit_working: bool,
    /// `true` when `Waiting` came from the heuristic `ends_with_question` fallback rather than
    /// an explicit interactive dialog/permission prompt.
    pub ends_with_question: bool,
}

impl ClassifyResult {
    const fn simple(status: SessionStatus) -> Self {
        Self {
            status,
            explicit_working: false,
            ends_with_question: false,
        }
    }
}

/// Classifies an agent pane's current status given the tool, plain pane text,
/// previous status, whether the pane content changed since the previous poll,
/// and optional foreground command name from the session PTY (`tcgetpgrp`).
pub fn classify_pane_detailed(
    tool: &str,
    plain_pane: &str,
    prev: SessionStatus,
    changed: bool,
    pane_cmd: Option<&str>,
) -> ClassifyResult {
    let tool = normalize_tool_id(tool);
    if tool == "shell" {
        if let Some(cmd) = pane_cmd
            && !cmd.is_empty()
            && !is_shell_binary(cmd)
        {
            return ClassifyResult {
                status: SessionStatus::Working,
                explicit_working: true,
                ends_with_question: false,
            };
        }
        return ClassifyResult::simple(if changed {
            SessionStatus::Working
        } else {
            SessionStatus::Idle
        });
    }

    // Collect up to the last 40 non-empty lines on the stack (zero heap alloc!).
    let mut tail_rev = [""; 40];
    let mut tail_len = 0usize;
    for raw in plain_pane.lines().rev() {
        let line = raw.trim_end();
        if line.trim().is_empty() {
            continue;
        }
        tail_rev[tail_len] = line;
        tail_len += 1;
        if tail_len == tail_rev.len() {
            break;
        }
    }

    if tail_len == 0 {
        return ClassifyResult::simple(if prev == SessionStatus::Starting {
            SessionStatus::Starting
        } else {
            SessionStatus::Idle
        });
    }

    tail_rev[..tail_len].reverse();
    let tail = &tail_rev[..tail_len];
    let bottom = &tail[tail_len.saturating_sub(10)..];
    let idle_prompt = has_idle_prompt(tool, bottom);

    // 1. Interactive dialogs / permission prompts (Waiting outranks Working).
    if has_waiting_signal(tool, bottom) {
        return ClassifyResult::simple(SessionStatus::Waiting);
    }

    // 2. Explicit active turn indicators (spinners, "esc to cancel/interrupt", etc.).
    // Checked BEFORE limit banners so prose mentioning "rate limit" while actively streaming
    // never flips to Errored.
    if has_working_signal(tool, bottom) {
        return ClassifyResult {
            status: SessionStatus::Working,
            explicit_working: true,
            ends_with_question: false,
        };
    }

    // 3. Rate-limit / fatal usage banners near the active tail (last 12 lines).
    let limit_scope = &tail[tail_len.saturating_sub(12)..];
    if has_limit_banner(tool, limit_scope) {
        return ClassifyResult::simple(SessionStatus::Errored);
    }

    // 4. Explicit error lines near the tail (only when not resting at a clean prompt).
    if !idle_prompt && has_error_signal(tool, bottom) {
        return ClassifyResult::simple(SessionStatus::Errored);
    }

    // 5. Booting (`Starting`) stays Starting until a real prompt (or explicit working/waiting
    // signal above) appears. Never falsely transition `Starting -> Idle` early on splash paint!
    if prev == SessionStatus::Starting {
        if idle_prompt {
            return ClassifyResult::simple(SessionStatus::Idle);
        }
        return ClassifyResult::simple(SessionStatus::Starting);
    }

    // 6. Streaming output change detection: content changing while alive => Working,
    // except don't promote Idle/Finished -> Working if an idle prompt is visible and no
    // explicit working signal appeared (e.g. cursor/footer redraw or typing at prompt).
    if changed {
        if matches!(prev, SessionStatus::Idle | SessionStatus::Finished) && idle_prompt {
            return ClassifyResult::simple(prev);
        }
        return ClassifyResult::simple(SessionStatus::Working);
    }

    // 7. Settling from Working once output stabilizes.
    if prev == SessionStatus::Working {
        if ends_with_question(tail) {
            return ClassifyResult {
                status: SessionStatus::Waiting,
                explicit_working: false,
                ends_with_question: true,
            };
        }
        return ClassifyResult::simple(SessionStatus::Finished);
    }

    if prev == SessionStatus::Finished {
        return ClassifyResult::simple(SessionStatus::Finished);
    }

    ClassifyResult::simple(SessionStatus::Idle)
}

fn has_limit_banner(tool: &str, scope: &[&str]) -> bool {
    for &line in scope {
        let t = line.trim();
        // Ignore indented code/markdown/diff lines quoting limit messages.
        if line.starts_with("    ") || t.starts_with("//") || t.starts_with('#') || t.starts_with('"')
        {
            continue;
        }
        if contains_ci(t, "you've hit your") && contains_ci(t, "limit") {
            return true;
        }
        if contains_ci(t, "usage limit reached")
            || contains_ci(t, "rate limit reached")
            || contains_ci(t, "requires more credits")
            || contains_ci(t, "out of credits")
        {
            return true;
        }
        if tool == "grok" && contains_ci(t, "free usage limit") {
            return true;
        }
    }
    false
}

fn has_waiting_signal(tool: &str, bottom: &[&str]) -> bool {
    match tool {
        "claude" => bottom.iter().any(|l| {
            let t = l.trim_start();
            t.starts_with("Enter to confirm")
                || t.contains("Enter to select")
                || (t.starts_with('❯') && starts_with_numbered_choice(t.trim_start_matches('❯')))
                || (t.starts_with("← ") && t.contains("✔ Submit"))
                || t.starts_with("Quick safety check:")
                || t.starts_with("Is this a project")
        }),
        "agy" => bottom.iter().any(|l| {
            let t = l.trim();
            t.contains("↑/↓ Navigate")
                || t.starts_with("Enter to confirm")
                || t.contains("Enter to select")
        }),
        "opencode" => bottom.iter().any(|l| {
            let t = l.trim();
            (t.starts_with('┃')
                && (t.contains("△ Perm") || (t.contains("Always") && t.contains("Reject"))))
                || (t.starts_with('┃')
                    && (t.contains('⇆') || t.contains("↑↓"))
                    && t.contains("esc"))
        }),
        "codex" => bottom.iter().any(|l| {
            let t = l.trim();
            t.contains("Press enter to confirm")
                || t.contains("Press enter to continue")
                || t.contains("enter to submit answer")
                || t.starts_with("Hooks need review")
                || (t.starts_with('›') && starts_with_numbered_choice(t.trim_start_matches('›')))
        }),
        "gemini" => bottom.iter().any(|l| {
            let t = l.trim();
            t.contains("Waiting for user confirmation")
                || (t.contains('●')
                    && starts_with_numbered_choice(t.split('●').nth(1).unwrap_or("")))
        }),
        "grok" => bottom.iter().any(|l| {
            let t = l.trim();
            t.starts_with("Yes, proceed") || (t.contains('/') && t.contains(":select"))
        }),
        _ => bottom.iter().rev().take(4).any(|l| {
            let t = l.trim();
            contains_ci(t, "[y/n]") || contains_ci(t, "enter to confirm")
        }),
    }
}

fn has_working_signal(tool: &str, bottom: &[&str]) -> bool {
    for &line in bottom {
        let t = line.trim();
        if contains_ci(t, "esc to interrupt") || contains_ci(t, "esc to cancel") {
            return true;
        }
        // Braille spinner at line start (`⠁`..`⣿`, excluding Braille Blank `\u{2800}`).
        if let Some(first) = t.chars().next()
            && ('\u{2801}'..='\u{28FF}').contains(&first)
            && t.chars().nth(1).is_some_and(|c| c.is_whitespace())
        {
            return true;
        }
    }
    match tool {
        "claude" => bottom.iter().rev().any(|l| {
            let t = l.trim();
            matches!(
                t.chars().next(),
                Some('✻' | '✳' | '✶' | '✽' | '✢' | '·' | '✦' | '✧')
            ) && (t.contains("… (") || t.contains("Waiting for ") || t.contains("MCP task"))
        }),
        "opencode" => bottom.iter().rev().take(3).any(|l| {
            let t = l.trim();
            (t.starts_with('■') || t.starts_with('⬝'))
                && t.chars()
                    .take(8)
                    .all(|c| matches!(c, '■' | '⬝' | ' '))
        }),
        "codex" => bottom.iter().rev().take(4).any(|l| {
            let t = l.trim();
            (t.starts_with("• ") || t.starts_with("◦ ")) && t.ends_with('…')
        }),
        _ => false,
    }
}

fn has_error_signal(tool: &str, bottom: &[&str]) -> bool {
    for &line in bottom.iter().rev().take(4) {
        let t = line.trim();
        if starts_with_ci(t, "error:") || (tool == "gemini" && t.starts_with("✕ ")) {
            return true;
        }
    }
    false
}

fn has_idle_prompt(tool: &str, bottom: &[&str]) -> bool {
    bottom.iter().any(|l| {
        let t = l.trim_start();
        match tool {
            "claude" => t.starts_with('❯'),
            "agy" | "gemini" => t == ">" || t.starts_with("> ") || t == "!" || t.starts_with("! "),
            "opencode" => t.starts_with('┃') || t.starts_with('╹'),
            "codex" => t.starts_with('›'),
            "grok" => t.contains('❯'),
            _ => {
                t.starts_with('$')
                    || t.starts_with('%')
                    || t.starts_with('❯')
                    || t.starts_with('>')
            }
        }
    })
}

fn starts_with_numbered_choice(s: &str) -> bool {
    let t = s.trim_start();
    let mut digits = false;
    for ch in t.chars() {
        if ch.is_ascii_digit() {
            digits = true;
        } else {
            return digits && ch == '.';
        }
    }
    false
}

fn ends_with_question(tail: &[&str]) -> bool {
    for &line in tail.iter().rev() {
        let t = line.trim();
        if is_chrome_line(t) {
            continue;
        }
        return t.ends_with('?');
    }
    false
}

fn is_chrome_line(t: &str) -> bool {
    if t.is_empty() {
        return true;
    }
    let only_box = t.chars().all(|c| {
        c.is_whitespace()
            || matches!(
                c,
                '─' | '━'
                    | '│'
                    | '┃'
                    | '╭'
                    | '╮'
                    | '╰'
                    | '╯'
                    | '┌'
                    | '┐'
                    | '└'
                    | '┘'
                    | '╹'
                    | '▄'
                    | '▀'
                    | '█'
            )
    });
    if only_box {
        return true;
    }
    let titled_box_border = (t.starts_with('╭') && t.ends_with('╮'))
        || (t.starts_with('╰') && t.ends_with('╯'))
        || (t.starts_with('┌') && t.ends_with('┐'))
        || (t.starts_with('└') && t.ends_with('┘'));
    if titled_box_border {
        return true;
    }
    t.starts_with('❯')
        || t.starts_with('›')
        || t == ">"
        || t == "!"
        || t.starts_with("? for shortcuts")
        || starts_with_ci(t, "shift+tab")
        || contains_ci(t, "bypass permissions")
        || contains_ci(t, "shift+tab to cycle")
        || contains_ci(t, "auto-accept edits")
        || contains_ci(t, "accept edits on")
        || contains_ci(t, "plan mode on")
        || contains_ci(t, "esc to interrupt")
        || contains_ci(t, "esc to cancel")
        || contains_ci(t, "ctrl+o to expand")
        || contains_ci(t, "ctrl+b to run in background")
        || contains_ci(t, "ctrl+c to exit")
        || contains_ci(t, "ctrl+c again")
        || contains_ci(t, "ctrl+d to exit")
        || contains_ci(t, "ctrl+p commands")
        || contains_ci(t, "tab agents")
        || contains_ci(t, "tab to switch")
        || contains_ci(t, "context left")
        || contains_ci(t, "% left")
        || contains_ci(t, "? for help")
        || contains_ci(t, "no sandbox")
        || contains_ci(t, "/help for commands")
        || contains_ci(t, "shift+enter for newline")
        || contains_ci(t, "↑/↓ navigate")
}

/// Extracts a clean, single-line summary snippet from the tail of a pane for the session rail.
pub fn extract_summary(plain_pane: &str) -> String {
    for line in plain_pane.lines().rev() {
        let t = line.trim();
        if t.is_empty() || is_chrome_line(t) {
            continue;
        }
        let cleaned = t
            .trim_start_matches(['●', '⏺', '✦', '◆', '•', '┃', '│', ' '])
            .trim();
        if cleaned.is_empty() {
            continue;
        }
        let mut out = String::new();
        for ch in cleaned.chars().take(76) {
            if !ch.is_control() {
                out.push(ch);
            }
        }
        if !out.is_empty() {
            return out;
        }
    }
    String::new()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strip_ansi_removes_csi_osc_dcs_and_never_panics_on_utf8() {
        let raw = "\x1b[38;2;255;100;0mHello\x1b[0m \x1b]0;title\x07\x1b(Bworld\x1bPignored\x1b\\!";
        assert_eq!(strip_ansi(raw).as_ref(), "Hello world!");

        // Borrowed fast path when clean.
        assert!(matches!(strip_ansi("plain text"), Cow::Borrowed(_)));

        // Stray ESC before multi-byte UTF-8 must never panic.
        let weird = "\x1b─hello";
        assert_eq!(strip_ansi(weird).as_ref(), "─hello");
    }

    #[test]
    fn classifies_claude_working_waiting_and_finished() {
        let working = "✳ Thinking… (4s · thinking)\n\n❯ \nesc to interrupt";
        assert_eq!(
            classify_pane_detailed("claude", working, SessionStatus::Idle, false, None).status,
            SessionStatus::Working
        );

        let waiting = "Quick safety check:\n❯ 1. Yes\n2. No\nEnter to confirm";
        assert_eq!(
            classify_pane_detailed("claude", waiting, SessionStatus::Working, false, None).status,
            SessionStatus::Waiting
        );

        let done = "● All 14 tests pass now.\n────────\n❯ ";
        assert_eq!(
            classify_pane_detailed("claude", done, SessionStatus::Working, false, None).status,
            SessionStatus::Finished
        );
    }

    #[test]
    fn starting_session_settles_to_idle_not_finished() {
        let banner = "Welcome to Claude\n────────\n❯ ";
        assert_eq!(
            classify_pane_detailed("claude", banner, SessionStatus::Starting, true, None).status,
            SessionStatus::Idle
        );

        let gemini_prompt = "Gemini CLI\n> ";
        assert_eq!(
            classify_pane_detailed("gemini", gemini_prompt, SessionStatus::Starting, true, None)
                .status,
            SessionStatus::Idle
        );
    }

    #[test]
    fn shell_detects_running_foreground_command() {
        assert_eq!(
            classify_pane_detailed("shell", "$ cargo build", SessionStatus::Idle, false, Some("cargo"))
                .status,
            SessionStatus::Working
        );
        assert_eq!(
            classify_pane_detailed("shell", "$ ", SessionStatus::Working, false, Some("zsh"))
                .status,
            SessionStatus::Idle
        );
    }

    #[test]
    fn classifies_agy_spinner_and_dialog() {
        let working = "⣻  Generating...\nesc to cancel";
        assert_eq!(
            classify_pane_detailed("agy", working, SessionStatus::Idle, false, None).status,
            SessionStatus::Working
        );

        let waiting = "Choose option:\n↑/↓ Navigate · Enter to select";
        assert_eq!(
            classify_pane_detailed("agy", waiting, SessionStatus::Working, false, None).status,
            SessionStatus::Waiting
        );
    }

    #[test]
    fn working_signal_outranks_rate_limit_prose_and_excludes_braille_blank() {
        let streaming_about_limits =
            "Updating docs: handle 'rate limit reached' gracefully.\n✳ Streaming… (2s · thinking)\nesc to interrupt";
        let res = classify_pane_detailed(
            "claude",
            streaming_about_limits,
            SessionStatus::Working,
            true,
            None,
        );
        assert_eq!(res.status, SessionStatus::Working);
        assert!(res.explicit_working);

        // Braille Blank (\u{2800}) followed by space must NOT trigger Working.
        let braille_blank = "\u{2800} some padded footer\n❯ ";
        assert_eq!(
            classify_pane_detailed("claude", braille_blank, SessionStatus::Idle, false, None)
                .status,
            SessionStatus::Idle
        );
    }

    #[test]
    fn idle_with_visible_prompt_does_not_flip_working_on_generic_change() {
        let pane = "All done.\n────────\n❯ \n100% context left · ? for shortcuts";
        assert_eq!(
            classify_pane_detailed("claude", pane, SessionStatus::Idle, true, None).status,
            SessionStatus::Idle
        );
        assert_eq!(
            classify_pane_detailed("claude", pane, SessionStatus::Finished, true, None).status,
            SessionStatus::Finished
        );
    }

    #[test]
    fn starting_stays_starting_until_prompt_or_signal_and_question_flag_set() {
        let splash = "Loading MCP servers...\nInitializing workspace";
        assert_eq!(
            classify_pane_detailed("claude", splash, SessionStatus::Starting, false, None).status,
            SessionStatus::Starting
        );

        let question = "Should I deploy to staging?\n────────\n❯ \naccept edits on (shift+tab to cycle)";
        let res = classify_pane_detailed("claude", question, SessionStatus::Working, false, None);
        assert_eq!(res.status, SessionStatus::Waiting);
        assert!(res.ends_with_question);
    }
}
