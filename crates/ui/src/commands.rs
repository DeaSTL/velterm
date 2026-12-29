//! `velterm` Vim Ex-command grammar, dynamic argument completions, and fuzzy session jump
//! powered by the reusable `vellum::cmdbar` primitive.

use std::path::{Path, PathBuf};
use vellum::cmdbar::{Suggestion, complete_directories, fuzzy_match, split_shell_tokens};
use vellum::opacity::{OpacityAction, complete_opacity_args, parse_opacity_args};
use vellum::prim::rgba;
use vellum::theme::{Palette, ThemeKind, complete_theme_args, is_monochrome_palette, to_u32};
use velterm_core::config::discover_ssh_config_hosts;
use velterm_core::model::{
    DaemonStatus, SessionSortMode, SessionStatus, expand_path, format_age, home_dir, is_local_host,
    normalize_host_id, now_secs, shorten_home,
};
use velterm_core::tools::find_tool;

pub const VELTERM_OPACITY_ZONES: &[&str] = &[
    "terminal",
    "rail",
    "header",
    "bar",
    "overlays",
    "scrim",
    "cell_bg",
    "unfocused",
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CmdMode {
    /// `:` — Ex commands (`:spawn`, `:go`, `:send`, `:diff`, `:import`, `:theme`, …)
    Ex,
    /// `/` — Instant fuzzy jump to any session or group
    Jump,
    /// `>` — Send a prompt to the active session (with saved-prompt autocomplete)
    Prompt,
}

impl CmdMode {
    pub fn prefix(self) -> char {
        match self {
            Self::Ex => ':',
            Self::Jump => '/',
            Self::Prompt => '>',
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ex => "CMD",
            Self::Jump => "JUMP",
            Self::Prompt => "SEND",
        }
    }

    pub fn placeholder(self) -> &'static str {
        match self {
            Self::Ex => "command…",
            Self::Jump => "jump to session or group…",
            Self::Prompt => "send prompt (Tab for saved)…",
        }
    }
}

struct ExSpec {
    name: &'static str,
    aliases: &'static [&'static str],
    arg_hint: &'static str,
    desc: &'static str,
    takes_args: bool,
}

const EX_COMMANDS: &[ExSpec] = &[
    ExSpec {
        name: "spawn",
        aliases: &["sp", "new"],
        arg_hint: "[@host] <tool> [dir] [--wt] [--saved <tpl>] [name]",
        desc: "Spawn new agent session",
        takes_args: true,
    },
    ExSpec {
        name: "host",
        aliases: &["ssh", "machine"],
        arg_hint: "<connect|disconnect|add|rm|auth|solo|all|quit> [host]",
        desc: "Manage & filter remote SSH hosts",
        takes_args: true,
    },
    ExSpec {
        name: "go",
        aliases: &["b", "buf", "focus", "jump"],
        arg_hint: "<session>",
        desc: "Focus session terminal",
        takes_args: true,
    },
    ExSpec {
        name: "send",
        aliases: &[],
        arg_hint: "<session> <prompt...>",
        desc: "Send prompt to session",
        takes_args: true,
    },
    ExSpec {
        name: "prompt",
        aliases: &["p"],
        arg_hint: "<message or saved prompt>",
        desc: "Send prompt to active session",
        takes_args: true,
    },
    ExSpec {
        name: "import",
        aliases: &["imp"],
        arg_hint: "[claude|agy]",
        desc: "Import Claude or Agy sessions",
        takes_args: false,
    },
    ExSpec {
        name: "diff",
        aliases: &["review", "d"],
        arg_hint: "",
        desc: "Review git diff",
        takes_args: false,
    },
    ExSpec {
        name: "images",
        aliases: &["img", "media", "gallery"],
        arg_hint: "",
        desc: "Browse session images",
        takes_args: false,
    },
    ExSpec {
        name: "kill",
        aliases: &["x"],
        arg_hint: "[session]",
        desc: "Stop session process",
        takes_args: false,
    },
    ExSpec {
        name: "revive",
        aliases: &["v"],
        arg_hint: "[session]",
        desc: "Resume stopped session",
        takes_args: false,
    },
    ExSpec {
        name: "restart",
        aliases: &["R"],
        arg_hint: "[session]",
        desc: "Restart with fresh conversation",
        takes_args: false,
    },
    ExSpec {
        name: "rename",
        aliases: &["rn"],
        arg_hint: "[new-name|--ai]",
        desc: "Rename session or group",
        takes_args: false,
    },
    ExSpec {
        name: "rename-ai",
        aliases: &["airename", "rn-ai", "ai-rename"],
        arg_hint: "[all|default|<session>]",
        desc: "AI-rename session(s) with throwaway call",
        takes_args: false,
    },
    ExSpec {
        name: "sort",
        aliases: &["order"],
        arg_hint: "[recency|manual|toggle]",
        desc: "Toggle or set session sort order",
        takes_args: false,
    },
    ExSpec {
        name: "move",
        aliases: &["mv"],
        arg_hint: "<group|root>",
        desc: "Move session to group",
        takes_args: true,
    },
    ExSpec {
        name: "group",
        aliases: &["g"],
        arg_hint: "<name> [dir]",
        desc: "Create project group",
        takes_args: true,
    },
    ExSpec {
        name: "rm",
        aliases: &["del", "delete"],
        arg_hint: "[session]",
        desc: "Delete session",
        takes_args: false,
    },
    ExSpec {
        name: "theme",
        aliases: &["th"],
        arg_hint: "<Monolith|Atelier|Espresso|Paper>",
        desc: "Switch color palette",
        takes_args: true,
    },
    ExSpec {
        name: "opacity",
        aliases: &["op", "alpha"],
        arg_hint: "[preset|zone] [0.0..1.0|%]",
        desc: "Set per-region transparency",
        takes_args: true,
    },
    ExSpec {
        name: "rail",
        aliases: &["sidebar"],
        arg_hint: "",
        desc: "Toggle session rail",
        takes_args: false,
    },
    ExSpec {
        name: "shell",
        aliases: &["sh"],
        arg_hint: "",
        desc: "Open shell in directory",
        takes_args: false,
    },
    ExSpec {
        name: "help",
        aliases: &["h", "?"],
        arg_hint: "",
        desc: "Show keybindings",
        takes_args: false,
    },
    ExSpec {
        name: "q",
        aliases: &["quit"],
        arg_hint: "",
        desc: "Close window",
        takes_args: false,
    },
    ExSpec {
        name: "qa",
        aliases: &["qall"],
        arg_hint: "",
        desc: "Stop daemon and quit",
        takes_args: false,
    },
    ExSpec {
        name: "reconnect",
        aliases: &["reconn"],
        arg_hint: "",
        desc: "Reconnect to daemon",
        takes_args: false,
    },
];

fn canonical_verb(raw: &str) -> Option<&'static ExSpec> {
    let low = raw.trim().to_ascii_lowercase();
    EX_COMMANDS.iter().find(|spec| {
        spec.name == low || spec.aliases.iter().any(|a| a.eq_ignore_ascii_case(&low))
    })
}

/// Cached remote directory entries returned by `Request::CompleteDir`.
#[derive(Debug, Clone, Default)]
pub struct RemoteDirCache {
    pub host_id: String,
    pub prefix: String,
    pub entries: Vec<String>,
}

/// Detects whether the current command-bar input is completing a directory on a remote host,
/// returning `(host_id, dir_prefix)` so the UI can dispatch `Request::CompleteDir`.
pub fn detect_remote_dir_query(
    mode: CmdMode,
    input: &str,
    default_host: &str,
) -> Option<(String, String)> {
    if mode != CmdMode::Ex {
        return None;
    }
    let trimmed_start = input.trim_start();
    let sp = trimmed_start.find(' ')?;
    let raw_verb = &trimmed_start[..sp];
    let rest = &trimmed_start[sp + 1..];
    let spec = canonical_verb(raw_verb)?;
    match spec.name {
        "spawn" => {
            let (_prefix, cur_token, prior_tokens) = split_active_arg(rest);
            let (target_host, effective_prior) = extract_spawn_host(&prior_tokens, default_host);
            if is_local_host(&target_host) || effective_prior.is_empty() {
                return None;
            }
            if matches!(
                prior_tokens.last().map(String::as_str),
                Some("--saved" | "--host" | "-H")
            ) {
                return None;
            }
            if cur_token.starts_with('-') {
                return None;
            }
            let after_dir_flag = matches!(
                prior_tokens.last().map(String::as_str),
                Some("--dir" | "-d")
            );
            let typing_path = after_dir_flag || is_explicit_path_syntax(cur_token);
            let already_has_dir = effective_prior
                .iter()
                .skip(1)
                .any(|t| !t.starts_with('-') && is_explicit_path_syntax(t));
            if typing_path || !already_has_dir {
                Some((target_host, cur_token.to_owned()))
            } else {
                None
            }
        }
        "group" => {
            let (_prefix, cur_token, prior_tokens) = split_active_arg(rest);
            let (target_host, effective_prior) = extract_spawn_host(&prior_tokens, default_host);
            if is_local_host(&target_host) || effective_prior.is_empty() {
                return None;
            }
            if matches!(prior_tokens.last().map(String::as_str), Some("--host" | "-H")) {
                return None;
            }
            Some((target_host, cur_token.to_owned()))
        }
        _ => None,
    }
}

fn extract_spawn_host(prior_tokens: &[String], default_host: &str) -> (String, Vec<String>) {
    let mut host = normalize_host_id(default_host);
    let mut cleaned = Vec::with_capacity(prior_tokens.len());
    let mut i = 0;
    while i < prior_tokens.len() {
        let tok = &prior_tokens[i];
        if let Some(h) = tok.strip_prefix('@').filter(|s| !s.is_empty()) {
            host = normalize_host_id(h);
        } else if matches!(tok.as_str(), "--host" | "-H") {
            if let Some(next) = prior_tokens.get(i + 1) {
                host = normalize_host_id(next);
                i += 1;
            }
        } else if let Some(h) = tok.strip_prefix("--host=").filter(|s| !s.is_empty()) {
            host = normalize_host_id(h);
        } else {
            cleaned.push(tok.clone());
        }
        i += 1;
    }
    (host, cleaned)
}

/// Computes live fuzzy suggestions for the command bar based on mode, current input, and daemon state.
#[cfg(test)]
pub fn build_suggestions(
    mode: CmdMode,
    input: &str,
    status: &DaemonStatus,
    base_dir: &Path,
    pal: &Palette,
) -> Vec<Suggestion> {
    build_suggestions_with_context(
        mode,
        input,
        status,
        base_dir,
        velterm_core::model::LOCAL_HOST_ID,
        None,
        pal,
    )
}

/// Multi-host-aware command-bar suggestion builder supporting remote host tool catalogs
/// and cached remote directory completions.
pub fn build_suggestions_with_context(
    mode: CmdMode,
    input: &str,
    status: &DaemonStatus,
    base_dir: &Path,
    default_host: &str,
    remote_dirs: Option<&RemoteDirCache>,
    pal: &Palette,
) -> Vec<Suggestion> {
    match mode {
        CmdMode::Jump => build_jump_suggestions(input, status, pal),
        CmdMode::Prompt => build_prompt_suggestions(input, status),
        CmdMode::Ex => {
            build_ex_suggestions(input, status, base_dir, default_host, remote_dirs, pal)
        }
    }
}

fn build_jump_suggestions(input: &str, status: &DaemonStatus, pal: &Palette) -> Vec<Suggestion> {
    let raw_q = input.trim();
    // Support `@host query` prefix filtering in `/` fuzzy jump!
    let (host_filter, q) = if let Some(rest) = raw_q.strip_prefix('@') {
        match rest.split_once(' ') {
            Some((h, tail)) if !h.is_empty() => (Some(h.to_ascii_lowercase()), tail.trim()),
            _ => (Some(rest.to_ascii_lowercase()), ""),
        }
    } else {
        (None, raw_q)
    };
    let multi = status.is_multi_host();
    let now = now_secs();
    let mut ranked: Vec<(Suggestion, u64)> = Vec::new();

    for s in &status.sessions {
        if s.archived {
            continue;
        }
        let shost = s.effective_host();
        if let Some(hf) = host_filter.as_deref()
            && !shost.to_ascii_lowercase().contains(hf)
        {
            continue;
        }
        let short_dir = status.shorten_path_for_host(shost, &s.directory);
        let haystack_hit = fuzzy_match(q, &s.name)
            .or_else(|| fuzzy_match(q, &short_dir).map(|(sc, _)| (sc - 15, Vec::new())))
            .or_else(|| fuzzy_match(q, &s.tool).map(|(sc, _)| (sc - 20, Vec::new())))
            .or_else(|| fuzzy_match(q, shost).map(|(sc, _)| (sc - 12, Vec::new())));
        let Some((mut score, indices)) = haystack_hit else {
            continue;
        };
        if q.is_empty() {
            score += match s.status {
                SessionStatus::Waiting => 40,
                SessionStatus::Finished => 30,
                SessionStatus::Working | SessionStatus::Starting => 20,
                SessionStatus::Idle => 10,
                SessionStatus::Errored => 25,
                SessionStatus::Dead => 0,
            };
        }
        let detail = if multi {
            format!(
                "@{} · {} · {} · {}",
                shost,
                s.status.short_label(),
                short_dir,
                format_age(s.updated_at, now)
            )
        } else {
            format!(
                "{} · {} · {}",
                s.status.short_label(),
                short_dir,
                format_age(s.updated_at, now)
            )
        };
        let mut sug = Suggestion::new(&s.name, &s.name, detail);
        sug.submit_text = Some(if s.is_local() {
            format!("__session:{}", s.id)
        } else {
            format!("__session:{}/{}", shost, s.id)
        });
        sug.badge = Some(tool_badge(&s.tool).to_owned());
        sug.badge_color = Some(status_color(s.status, pal));
        sug.match_indices = indices;
        sug.score = score;
        ranked.push((sug, s.updated_at));
    }

    let mut seen_groups = std::collections::HashSet::new();
    for g in &status.groups {
        let ghost = g.effective_host();
        if let Some(hf) = host_filter.as_deref()
            && !ghost.to_ascii_lowercase().contains(hf)
        {
            continue;
        }
        let key = g.name.trim().to_ascii_lowercase();
        if !seen_groups.insert(key) {
            continue;
        }
        let Some((score, indices)) = fuzzy_match(q, &g.name) else {
            continue;
        };
        let mut sug = Suggestion::new(
            &g.name,
            &g.name,
            if g.directory.is_empty() {
                "group".to_owned()
            } else {
                format!(
                    "group · {}",
                    status.shorten_path_for_host(ghost, &g.directory)
                )
            },
        );
        sug.submit_text = Some(format!("__group:{}", g.id));
        sug.badge = Some("GRP".to_owned());
        sug.badge_color = Some(to_u32(pal.mut_fg));
        sug.match_indices = indices;
        sug.score = score - 5;
        ranked.push((sug, 0));
    }

    ranked.sort_by(|(a, a_ts), (b, b_ts)| {
        b.score
            .cmp(&a.score)
            .then_with(|| b_ts.cmp(a_ts))
            .then_with(|| a.label.cmp(&b.label))
    });
    ranked.into_iter().map(|(s, _)| s).collect()
}

fn build_prompt_suggestions(input: &str, status: &DaemonStatus) -> Vec<Suggestion> {
    let q = input.trim();
    let mut out = Vec::new();
    for p in &status.saved_prompts {
        let matched = fuzzy_match(q, &p.name)
            .or_else(|| fuzzy_match(q, &p.body).map(|(sc, _)| (sc - 20, Vec::new())));
        let Some((score, indices)) = matched else {
            continue;
        };
        let mut sug = Suggestion::new(&p.name, &p.body, truncate_detail(&p.body, 56));
        sug.match_indices = indices;
        sug.score = score;
        out.push(sug);
    }
    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    out
}

fn build_ex_suggestions(
    input: &str,
    status: &DaemonStatus,
    base_dir: &Path,
    default_host: &str,
    remote_dirs: Option<&RemoteDirCache>,
    pal: &Palette,
) -> Vec<Suggestion> {
    let trimmed_start = input.trim_start();
    // If there's a space after the verb, switch to argument-aware completions!
    if let Some(sp) = trimmed_start.find(' ') {
        let raw_verb = &trimmed_start[..sp];
        let rest = &trimmed_start[sp + 1..];
        if let Some(spec) = canonical_verb(raw_verb) {
            return build_arg_suggestions(
                spec,
                raw_verb,
                rest,
                status,
                base_dir,
                default_host,
                remote_dirs,
                pal,
            );
        }
        return Vec::new();
    }

    // Otherwise complete Ex command verbs
    let mut out = Vec::new();
    for spec in EX_COMMANDS {
        let mut best = fuzzy_match(trimmed_start, spec.name);
        for &alias in spec.aliases {
            if let Some((sc, _)) = fuzzy_match(trimmed_start, alias) {
                let adj = sc - 2;
                if best.as_ref().is_none_or(|(b, _)| adj > *b) {
                    best = Some((adj, Vec::new()));
                }
            }
        }
        let Some((score, indices)) = best else {
            continue;
        };
        let insert = if spec.takes_args {
            format!("{} ", spec.name)
        } else {
            spec.name.to_owned()
        };
        let mut sug = Suggestion::new(spec.name, insert, spec.desc);
        if !spec.takes_args {
            sug.submit_text = Some(spec.name.to_owned());
        }
        sug.arg_hint = spec.arg_hint.to_owned();
        sug.match_indices = indices;
        sug.score = score;
        out.push(sug);
    }

    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    out
}

#[allow(clippy::too_many_arguments)]
fn build_arg_suggestions(
    spec: &ExSpec,
    typed_verb: &str,
    rest: &str,
    status: &DaemonStatus,
    base_dir: &Path,
    default_host: &str,
    remote_dirs: Option<&RemoteDirCache>,
    pal: &Palette,
) -> Vec<Suggestion> {
    let mut out = Vec::new();
    match spec.name {
        "host" => {
            let (prefix, cur_token, prior_tokens) = split_active_arg(rest);
            if prior_tokens.is_empty() {
                for (sub, desc, needs_arg) in [
                    ("connect", "Connect to a configured or ~/.ssh/config host", true),
                    ("disconnect", "Disconnect remote SSH tunnel (keeps remote alive)", true),
                    ("add", "Add a remote SSH host: :host add <name> [ssh]", true),
                    ("rm", "Remove a dynamic remote host", true),
                    ("auth", "Open interactive SSH auth terminal for host", true),
                    ("solo", "Solo one host in the rail filter", true),
                    ("all", "Show all hosts in the rail filter", false),
                    ("quit", "Stop a remote veltermd daemon", true),
                ] {
                    let Some((score, indices)) = fuzzy_match(cur_token, sub) else {
                        continue;
                    };
                    let insert = if needs_arg {
                        format!("{typed_verb} {sub} ")
                    } else {
                        format!("{typed_verb} {sub}")
                    };
                    let mut sug = Suggestion::new(sub, insert.clone(), desc);
                    if !needs_arg {
                        sug.submit_text = Some(insert);
                    }
                    sug.match_indices = indices;
                    sug.score = score;
                    out.push(sug);
                }
            } else if prior_tokens.len() == 1 {
                let sub = prior_tokens[0].to_ascii_lowercase();
                let mut seen = std::collections::HashSet::new();
                for h in &status.hosts {
                    if matches!(sub.as_str(), "disconnect" | "rm" | "auth" | "quit") && h.is_local()
                    {
                        continue;
                    }
                    let Some((score, indices)) = fuzzy_match(cur_token, &h.id) else {
                        continue;
                    };
                    seen.insert(h.id.to_ascii_lowercase());
                    let cmd = join_cmd(typed_verb, prefix, &h.id);
                    let mut sug = Suggestion::new(
                        &h.id,
                        if sub == "add" {
                            format!("{cmd} ")
                        } else {
                            cmd.clone()
                        },
                        if h.ssh.is_empty() {
                            h.state.short_label().to_owned()
                        } else {
                            format!("{} · {}", h.state.short_label(), h.ssh)
                        },
                    );
                    if sub != "add" {
                        sug.submit_text = Some(cmd);
                    }
                    sug.badge = Some(h.state.short_label().to_owned());
                    sug.badge_color = Some(to_u32(pal.mut_fg));
                    sug.match_indices = indices;
                    sug.score = score + 10;
                    out.push(sug);
                }
                if matches!(sub.as_str(), "connect" | "add") {
                    for alias in discover_ssh_config_hosts() {
                        if !seen.insert(alias.to_ascii_lowercase()) {
                            continue;
                        }
                        let Some((score, indices)) = fuzzy_match(cur_token, &alias) else {
                            continue;
                        };
                        let cmd = join_cmd(typed_verb, prefix, &alias);
                        let mut sug = Suggestion::new(
                            &alias,
                            cmd.clone(),
                            "from ~/.ssh/config",
                        );
                        if sub == "connect" {
                            sug.submit_text = Some(cmd);
                        }
                        sug.badge = Some("SSH".to_owned());
                        sug.badge_color = Some(to_u32(pal.mut_fg));
                        sug.match_indices = indices;
                        sug.score = score;
                        out.push(sug);
                    }
                }
            }
        }
        "go" | "kill" | "revive" | "restart" | "rm" | "send" => {
            // For `send`, only complete the first token (session name) before the message
            let (q, is_first_arg) = if spec.name == "send" && rest.contains(' ') {
                ("", false)
            } else {
                (rest.trim(), true)
            };
            if !is_first_arg {
                return out;
            }
            let now = now_secs();
            let mut name_counts: std::collections::HashMap<String, usize> =
                std::collections::HashMap::new();
            for s in &status.sessions {
                if !s.archived {
                    *name_counts
                        .entry(s.name.to_ascii_lowercase())
                        .or_insert(0) += 1;
                }
            }
            for s in &status.sessions {
                if s.archived {
                    continue;
                }
                if spec.name == "kill" && !s.status.is_alive() {
                    continue;
                }
                if spec.name == "revive" && s.status.is_alive() {
                    continue;
                }
                let matched = fuzzy_match(q, &s.name).or_else(|| {
                    fuzzy_match(q, &s.id).map(|(sc, _)| (sc, Vec::new()))
                });
                let Some((score, indices)) = matched else {
                    continue;
                };
                let dup_name = name_counts
                    .get(&s.name.to_ascii_lowercase())
                    .copied()
                    .unwrap_or(0)
                    > 1;
                let use_id_in_insert =
                    dup_name || (spec.name == "send" && s.name.contains(char::is_whitespace));
                let shost = s.effective_host();
                let target_tok = if !s.is_local() {
                    format!("{shost}/{}", if use_id_in_insert { &s.id } else { &s.name })
                } else if use_id_in_insert {
                    s.id.clone()
                } else {
                    s.name.clone()
                };
                let insert = if spec.name == "send" {
                    format!("{typed_verb} {target_tok} ")
                } else {
                    format!("{typed_verb} {target_tok}")
                };
                let short_dir = status.shorten_path_for_host(shost, &s.directory);
                let mut sug = Suggestion::new(
                    &s.name,
                    insert,
                    if status.is_multi_host() {
                        format!(
                            "@{shost} · {} · {} · {} · {}",
                            s.id,
                            s.status.short_label(),
                            short_dir,
                            format_age(s.updated_at, now)
                        )
                    } else {
                        format!(
                            "{} · {} · {} · {}",
                            s.id,
                            s.status.short_label(),
                            short_dir,
                            format_age(s.updated_at, now)
                        )
                    },
                );
                let optional_target = matches!(spec.name, "kill" | "revive" | "restart" | "rm");
                if spec.name != "send" && !(optional_target && q.is_empty()) {
                    let submit_id = if s.is_local() {
                        s.id.clone()
                    } else {
                        format!("{shost}/{}", s.id)
                    };
                    sug.submit_text = Some(format!("{typed_verb} {submit_id}"));
                }
                sug.badge = Some(tool_badge(&s.tool).to_owned());
                sug.badge_color = Some(status_color(s.status, pal));
                sug.match_indices = indices;
                sug.score = score;
                out.push(sug);
            }
        }
        "spawn" => {
            let (prefix, cur_token, prior_tokens) = split_active_arg(rest);
            let (target_host, effective_prior) = extract_spawn_host(&prior_tokens, default_host);
            let is_remote = !is_local_host(&target_host);

            if matches!(prior_tokens.last().map(String::as_str), Some("--host" | "-H"))
                || (effective_prior.is_empty() && cur_token.starts_with('@'))
            {
                let hq = cur_token.strip_prefix('@').unwrap_or(cur_token);
                let at_mode = cur_token.starts_with('@');
                for h in &status.hosts {
                    let Some((score, indices)) = fuzzy_match(hq, &h.id) else {
                        continue;
                    };
                    let tok = if at_mode {
                        format!("@{} ", h.id)
                    } else {
                        format!("{} ", h.id)
                    };
                    let insert = join_cmd(typed_verb, prefix, &tok);
                    let mut sug = Suggestion::new(
                        if at_mode { format!("@{}", h.id) } else { h.id.clone() },
                        insert,
                        h.state.short_label(),
                    );
                    sug.badge = Some("HOST".to_owned());
                    sug.badge_color = Some(to_u32(pal.mut_fg));
                    sug.match_indices = indices;
                    sug.score = score;
                    out.push(sug);
                }
            } else if effective_prior.is_empty() {
                // Completing arg 1: tool ID (`claude`, `agy`, ...) on target host — even with multiple spaces.
                let host_tools = status
                    .find_host(&target_host)
                    .filter(|h| !h.tools.is_empty())
                    .map(|h| h.tools.as_slice())
                    .unwrap_or(status.tools.as_slice());
                for t in host_tools {
                    if !t.installed {
                        continue;
                    }
                    let Some((score, indices)) = fuzzy_match(cur_token, &t.id) else {
                        continue;
                    };
                    let insert = join_cmd(typed_verb, prefix, &format!("{} ", t.id));
                    let mut sug = Suggestion::new(&t.id, insert, t.label.clone());
                    sug.badge = Some(t.badge.clone());
                    sug.badge_color = Some(to_u32(pal.mut_fg));
                    sug.match_indices = indices;
                    sug.score = score;
                    out.push(sug);
                }
            } else if prior_tokens.last().map(String::as_str) == Some("--saved") {
                for p in &status.saved_prompts {
                    let Some((score, indices)) = fuzzy_match(cur_token, &p.name) else {
                        continue;
                    };
                    let insert = join_cmd(typed_verb, prefix, &format!("{} ", p.name));
                    let mut sug = Suggestion::new(&p.name, insert, truncate_detail(&p.body, 50));
                    sug.match_indices = indices;
                    sug.score = score;
                    out.push(sug);
                }
            } else {
                let already_has_dir = effective_prior
                    .iter()
                    .skip(1)
                    .any(|t| !t.starts_with('-') && (is_remote && is_explicit_path_syntax(t) || !is_remote && looks_like_dir_token(t, base_dir)));
                let after_dir_flag = matches!(
                    prior_tokens.last().map(String::as_str),
                    Some("--dir" | "-d")
                );
                let typing_flag = cur_token.starts_with('-');
                let typing_path = after_dir_flag || is_explicit_path_syntax(cur_token);
                let show_dirs = !typing_flag && (typing_path || !already_has_dir);
                let show_flags =
                    typing_flag || (!typing_path && (cur_token.is_empty() || already_has_dir));
                let mixed_kinds = show_dirs && show_flags;

                // Directory completions: local FS or cached remote `CompleteDir` results!
                if show_dirs {
                    if is_remote {
                        if let Some(cache) = remote_dirs
                            && cache.host_id.eq_ignore_ascii_case(&target_host)
                        {
                            for entry in &cache.entries {
                                let (score, indices) = if cur_token.is_empty() {
                                    (30, Vec::new())
                                } else if let Some(hit) = fuzzy_match(cur_token, entry) {
                                    hit
                                } else {
                                    continue;
                                };
                                let tok = if entry.contains(char::is_whitespace) {
                                    format!("\"{entry}\"")
                                } else {
                                    entry.clone()
                                };
                                let insert = join_cmd(typed_verb, prefix, &tok);
                                let mut sug = Suggestion::new(
                                    entry,
                                    insert.clone(),
                                    format!("@{target_host}"),
                                );
                                if !cur_token.is_empty() && typing_path {
                                    sug.submit_text = Some(insert);
                                }
                                if mixed_kinds {
                                    sug.badge = Some("DIR".to_owned());
                                    sug.badge_color = Some(to_u32(pal.mut_fg));
                                }
                                sug.match_indices = indices;
                                sug.score = score + 20;
                                out.push(sug);
                            }
                        }
                    } else {
                        let home = home_dir();
                        let dirs = complete_directories(cur_token, base_dir, &home, 14);
                        for cand in dirs {
                            let insert = join_cmd(typed_verb, prefix, &cand.token);
                            let detail = shorten_home(&cand.full_path.to_string_lossy());
                            let mut sug = Suggestion::new(cand.display, insert.clone(), detail);
                            if !cur_token.is_empty() && typing_path {
                                sug.submit_text = Some(insert);
                            }
                            if mixed_kinds {
                                sug.badge = Some("DIR".to_owned());
                                sug.badge_color = Some(to_u32(pal.mut_fg));
                            }
                            sug.match_indices = cand.match_indices;
                            sug.score = cand.score + 20;
                            out.push(sug);
                        }
                    }
                    // When empty right after `<tool> `, also surface quick path roots & group dirs
                    if cur_token.is_empty() {
                        for (root_tok, detail, bonus) in [
                            ("~/", "Home directory", 12),
                            ("../", "Parent directory", 10),
                        ] {
                            let insert = join_cmd(typed_verb, prefix, root_tok);
                            let mut sug = Suggestion::new(root_tok, insert, detail);
                            if mixed_kinds {
                                sug.badge = Some("DIR".to_owned());
                                sug.badge_color = Some(to_u32(pal.mut_fg));
                            }
                            sug.score = bonus;
                            out.push(sug);
                        }
                        for g in &status.groups {
                            if g.directory.is_empty()
                                || !g.effective_host().eq_ignore_ascii_case(&target_host)
                            {
                                continue;
                            }
                            let short = status.shorten_path_for_host(&target_host, &g.directory);
                            let tok = if short.contains(char::is_whitespace) {
                                format!("\"{short}\"")
                            } else {
                                short.clone()
                            };
                            let insert = join_cmd(typed_verb, prefix, &tok);
                            let mut sug = Suggestion::new(
                                &short,
                                insert,
                                format!("group: {}", g.name),
                            );
                            if mixed_kinds {
                                sug.badge = Some("GRP".to_owned());
                                sug.badge_color = Some(to_u32(pal.mut_fg));
                            }
                            sug.score = 15;
                            out.push(sug);
                        }
                    }
                }

                // Flags (`--wt`, `--saved`, `--host`) when typing `-` or when space-ready
                if show_flags {
                    for (flag, desc) in [
                        ("--wt", "Isolate in git worktree"),
                        ("--saved", "Attach saved prompt"),
                        ("--host", "Target specific host"),
                    ] {
                        if prior_tokens.iter().any(|t| t == flag) {
                            continue;
                        }
                        let Some((score, indices)) = fuzzy_match(cur_token, flag) else {
                            continue;
                        };
                        let insert = join_cmd(typed_verb, prefix, &format!("{flag} "));
                        let mut sug = Suggestion::new(flag, insert, desc);
                        if mixed_kinds {
                            sug.badge = Some("FLG".to_owned());
                            sug.badge_color = Some(to_u32(pal.mut_fg));
                        }
                        sug.match_indices = indices;
                        sug.score = score - if cur_token.is_empty() { 5 } else { 0 };
                        out.push(sug);
                    }
                }
            }
        }
        "group" => {
            let (prefix, cur_token, prior_tokens) = split_active_arg(rest);
            let (target_host, effective_prior) = extract_spawn_host(&prior_tokens, default_host);
            let is_remote = !is_local_host(&target_host);
            // Arg 2+ of `:group <name> [dir]` completes directories
            if !effective_prior.is_empty() {
                if is_remote {
                    if let Some(cache) = remote_dirs
                        && cache.host_id.eq_ignore_ascii_case(&target_host)
                    {
                        for entry in &cache.entries {
                            let (score, indices) = if cur_token.is_empty() {
                                (20, Vec::new())
                            } else if let Some(hit) = fuzzy_match(cur_token, entry) {
                                hit
                            } else {
                                continue;
                            };
                            let insert = join_cmd(typed_verb, prefix, entry);
                            let mut sug = Suggestion::new(
                                entry,
                                insert.clone(),
                                format!("@{target_host}"),
                            );
                            if !cur_token.is_empty() {
                                sug.submit_text = Some(insert);
                            }
                            sug.match_indices = indices;
                            sug.score = score;
                            out.push(sug);
                        }
                    }
                } else {
                    let home = home_dir();
                    for cand in complete_directories(cur_token, base_dir, &home, 14) {
                        let insert = join_cmd(typed_verb, prefix, &cand.token);
                        let detail = shorten_home(&cand.full_path.to_string_lossy());
                        let mut sug = Suggestion::new(cand.display, insert.clone(), detail);
                        if !cur_token.is_empty() {
                            sug.submit_text = Some(insert);
                        }
                        sug.match_indices = cand.match_indices;
                        sug.score = cand.score;
                        out.push(sug);
                    }
                }
            }
        }
        "sort" => {
            let q = rest.trim();
            for (name, desc) in [
                ("recency", "Most recently active sessions first"),
                ("manual", "Custom drag-and-drop order"),
                ("toggle", "Switch between recency and manual"),
            ] {
                let Some((score, indices)) = fuzzy_match(q, name) else {
                    continue;
                };
                let cmd = format!("{typed_verb} {name}");
                let mut sug = Suggestion::new(name, cmd.clone(), desc);
                sug.submit_text = Some(cmd);
                sug.match_indices = indices;
                sug.score = score;
                out.push(sug);
            }
        }
        "rename-ai" => {
            let q = rest.trim();
            for (name, desc, bonus) in [
                ("default", "Rename all default-named sessions in one batch", 12),
                ("all", "Rename all active sessions in one batch", 10),
            ] {
                if let Some((score, indices)) = fuzzy_match(q, name) {
                    let cmd = format!("{typed_verb} {name}");
                    let mut sug = Suggestion::new(name, cmd.clone(), desc);
                    sug.submit_text = Some(cmd);
                    sug.match_indices = indices;
                    sug.score = score + bonus;
                    out.push(sug);
                }
            }
            for s in &status.sessions {
                if s.archived {
                    continue;
                }
                let Some((score, indices)) = fuzzy_match(q, &s.name)
                    .or_else(|| fuzzy_match(q, &s.id).map(|(sc, _)| (sc, Vec::new())))
                else {
                    continue;
                };
                let shost = s.effective_host();
                let target = if s.is_local() {
                    s.id.clone()
                } else {
                    format!("{shost}/{}", s.id)
                };
                let cmd = format!("{typed_verb} {target}");
                let mut sug = Suggestion::new(&s.name, cmd.clone(), format!("{} · {}", s.id, s.status.short_label()));
                sug.submit_text = Some(cmd);
                sug.badge = Some(tool_badge(&s.tool).to_owned());
                sug.badge_color = Some(status_color(s.status, pal));
                sug.match_indices = indices;
                sug.score = score;
                out.push(sug);
            }
        }
        "import" => {
            let q = rest.trim();
            for (name, desc) in [
                ("all", "Claude and Agy sessions"),
                ("claude", "Claude Code sessions"),
                ("agy", "Antigravity sessions"),
            ] {
                let Some((score, indices)) = fuzzy_match(q, name) else {
                    continue;
                };
                let cmd = format!("{typed_verb} {name}");
                let mut sug = Suggestion::new(name, cmd.clone(), desc);
                sug.submit_text = Some(cmd);
                sug.match_indices = indices;
                sug.score = score;
                out.push(sug);
            }
        }
        "theme" => {
            return complete_theme_args(typed_verb, rest);
        }
        "opacity" => {
            return complete_opacity_args(typed_verb, rest, VELTERM_OPACITY_ZONES);
        }
        "move" => {
            let q = rest.trim();
            if let Some((score, indices)) = fuzzy_match(q, "root") {
                let cmd = format!("{typed_verb} root");
                let mut sug = Suggestion::new("root", cmd.clone(), "Move to ungrouped root");
                sug.submit_text = Some(cmd);
                sug.match_indices = indices;
                sug.score = score;
                out.push(sug);
            }
            for g in &status.groups {
                let Some((score, indices)) = fuzzy_match(q, &g.name) else {
                    continue;
                };
                let cmd = format!("{typed_verb} {}", g.name);
                let mut sug = Suggestion::new(
                    &g.name,
                    cmd.clone(),
                    if g.directory.is_empty() {
                        "group".to_owned()
                    } else {
                        shorten_home(&g.directory)
                    },
                );
                sug.submit_text = Some(cmd);
                sug.match_indices = indices;
                sug.score = score;
                out.push(sug);
            }
        }
        "prompt" => {
            let q = rest.trim();
            for p in &status.saved_prompts {
                let Some((score, indices)) = fuzzy_match(q, &p.name) else {
                    continue;
                };
                let cmd = format!("{typed_verb} {}", p.body);
                let mut sug = Suggestion::new(&p.name, cmd, truncate_detail(&p.body, 50));
                sug.match_indices = indices;
                sug.score = score;
                out.push(sug);
            }
        }
        _ => {}
    }

    out.sort_by(|a, b| b.score.cmp(&a.score).then_with(|| a.label.cmp(&b.label)));
    out
}

/// Parsed subcommand for `:host`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostExAction {
    Connect(String),
    Disconnect(String),
    Add { name: String, ssh: String },
    Remove(String),
    Auth(String),
    Quit(String),
    Solo(String),
    ShowAll,
}

/// Parsed result of executing a `:` Ex command.
#[derive(Debug, Clone, PartialEq)]
pub enum ExAction {
    OpenNewSessionModal,
    Host(HostExAction),
    Spawn {
        host_id: Option<String>,
        tool: String,
        directory: Option<String>,
        name: Option<String>,
        worktree: bool,
        saved_prompt: Option<String>,
    },
    GoSession(String),
    SendToSession {
        target: String,
        prompt: String,
    },
    PromptActive(String),
    OpenImport(Option<String>),
    OpenDiff,
    OpenImages,
    Kill(Option<String>),
    Revive(Option<String>),
    Restart(Option<String>),
    Rename(Option<String>),
    AiRename {
        target: Option<String>,
        all: bool,
        only_default_names: bool,
        force: bool,
    },
    SetSortMode(Option<SessionSortMode>),
    MoveToGroup(String),
    CreateGroup {
        host_id: Option<String>,
        name: String,
        directory: String,
    },
    Delete(Option<String>),
    SetTheme(ThemeKind),
    Opacity(OpacityAction),
    ToggleRail,
    QuickShell,
    OpenHelp,
    QuitWindow,
    QuitDaemon,
    Reconnect,
    Error(String),
}

pub fn parse_ex_command(raw: &str, base_dir: &Path) -> ExAction {
    let trimmed = raw.trim().trim_start_matches(':').trim();
    if trimmed.is_empty() {
        return ExAction::Error("empty command".into());
    }
    let (verb_raw, rest) = match trimmed.find(' ') {
        Some(i) => (&trimmed[..i], trimmed[i + 1..].trim()),
        None => (trimmed, ""),
    };
    let Some(spec) = canonical_verb(verb_raw) else {
        return ExAction::Error(format!("unknown command :{verb_raw} (try :help)"));
    };

    match spec.name {
        "host" => {
            let parts = split_shell_tokens(rest);
            if parts.is_empty() {
                return ExAction::Error(
                    "usage: :host <connect|disconnect|add|rm|auth|solo|all|quit> [host]".into(),
                );
            }
            let sub = parts[0].to_ascii_lowercase();
            match sub.as_str() {
                "connect" | "conn" | "c" => match parts.get(1) {
                    Some(h) => ExAction::Host(HostExAction::Connect(h.clone())),
                    None => ExAction::Error("usage: :host connect <host>".into()),
                },
                "disconnect" | "disc" | "dc" => match parts.get(1) {
                    Some(h) => ExAction::Host(HostExAction::Disconnect(h.clone())),
                    None => ExAction::Error("usage: :host disconnect <host>".into()),
                },
                "add" => match parts.get(1) {
                    Some(name) => {
                        let ssh = parts.get(2).cloned().unwrap_or_else(|| name.clone());
                        ExAction::Host(HostExAction::Add {
                            name: name.clone(),
                            ssh,
                        })
                    }
                    None => ExAction::Error("usage: :host add <name> [ssh-target]".into()),
                },
                "rm" | "remove" | "del" => match parts.get(1) {
                    Some(h) => ExAction::Host(HostExAction::Remove(h.clone())),
                    None => ExAction::Error("usage: :host rm <host>".into()),
                },
                "auth" => match parts.get(1) {
                    Some(h) => ExAction::Host(HostExAction::Auth(h.clone())),
                    None => ExAction::Error("usage: :host auth <host>".into()),
                },
                "quit" => match parts.get(1) {
                    Some(h) => ExAction::Host(HostExAction::Quit(h.clone())),
                    None => ExAction::Error("usage: :host quit <host>".into()),
                },
                "solo" => match parts.get(1) {
                    Some(h) => ExAction::Host(HostExAction::Solo(h.clone())),
                    None => ExAction::Error("usage: :host solo <host>".into()),
                },
                "all" => ExAction::Host(HostExAction::ShowAll),
                _ => ExAction::Host(HostExAction::Connect(parts[0].clone())),
            }
        }
        "spawn" => {
            if rest.is_empty() {
                return ExAction::OpenNewSessionModal;
            }
            let parts = split_shell_tokens(rest);
            if parts.is_empty() {
                return ExAction::OpenNewSessionModal;
            }
            let mut host_id: Option<String> = None;
            let mut filtered: Vec<String> = Vec::with_capacity(parts.len());
            let mut idx = 0;
            while idx < parts.len() {
                let p = &parts[idx];
                if let Some(h) = p.strip_prefix('@').filter(|s| !s.is_empty()) {
                    host_id = Some(normalize_host_id(h));
                } else if matches!(p.as_str(), "--host" | "-H") {
                    if let Some(next) = parts.get(idx + 1) {
                        host_id = Some(normalize_host_id(next));
                        idx += 1;
                    }
                } else if let Some(h) = p.strip_prefix("--host=").filter(|s| !s.is_empty()) {
                    host_id = Some(normalize_host_id(h));
                } else {
                    filtered.push(p.clone());
                }
                idx += 1;
            }
            if filtered.is_empty() {
                return ExAction::OpenNewSessionModal;
            }
            let is_remote = host_id.as_deref().is_some_and(|h| !is_local_host(h));
            let tool = filtered[0].clone();
            let mut directory: Option<String> = None;
            let mut worktree = false;
            let mut saved_prompt = None;
            let mut name_parts = Vec::new();
            let mut i = 1usize;
            while i < filtered.len() {
                match filtered[i].as_str() {
                    "--wt" | "--worktree" | "-w" => worktree = true,
                    "--saved" => {
                        if let Some(next) = filtered.get(i + 1) {
                            saved_prompt = Some(next.clone());
                            i += 1;
                        }
                    }
                    "--dir" | "-d" => {
                        if let Some(next) = filtered.get(i + 1) {
                            directory = Some(if is_remote {
                                next.clone()
                            } else {
                                resolve_user_dir(next, base_dir)
                            });
                            i += 1;
                        }
                    }
                    other => {
                        let is_dir = if is_remote {
                            is_explicit_path_syntax(other)
                        } else {
                            looks_like_dir_token(other, base_dir)
                        };
                        if directory.is_none() && is_dir {
                            directory = Some(if is_remote {
                                other.to_owned()
                            } else {
                                resolve_user_dir(other, base_dir)
                            });
                        } else {
                            name_parts.push(other.to_owned());
                        }
                    }
                }
                i += 1;
            }
            let name = if name_parts.is_empty() {
                None
            } else {
                Some(name_parts.join("-"))
            };
            ExAction::Spawn {
                host_id,
                tool,
                directory,
                name,
                worktree,
                saved_prompt,
            }
        }
        "go" => {
            if rest.is_empty() {
                ExAction::Error("usage: :go <session>".into())
            } else {
                ExAction::GoSession(rest.to_owned())
            }
        }
        "send" => match rest.find(' ') {
            Some(i) => {
                let target = rest[..i].trim();
                let prompt = rest[i + 1..].trim();
                if target.is_empty() || prompt.is_empty() {
                    ExAction::Error("usage: :send <session> <prompt>".into())
                } else {
                    ExAction::SendToSession {
                        target: target.to_owned(),
                        prompt: prompt.to_owned(),
                    }
                }
            }
            None => ExAction::Error("usage: :send <session> <prompt>".into()),
        },
        "prompt" => {
            if rest.is_empty() {
                ExAction::Error("usage: :prompt <message>".into())
            } else {
                ExAction::PromptActive(rest.to_owned())
            }
        }
        "import" => {
            let filter = match rest.to_ascii_lowercase().as_str() {
                "" | "all" => None,
                "claude" | "cl" => Some("claude".to_owned()),
                "agy" | "ag" | "antigravity" => Some("agy".to_owned()),
                other => return ExAction::Error(format!("unknown import filter: {other}")),
            };
            ExAction::OpenImport(filter)
        }
        "diff" => ExAction::OpenDiff,
        "images" => ExAction::OpenImages,
        "kill" => ExAction::Kill((!rest.is_empty()).then(|| rest.to_owned())),
        "revive" => ExAction::Revive((!rest.is_empty()).then(|| rest.to_owned())),
        "restart" => ExAction::Restart((!rest.is_empty()).then(|| rest.to_owned())),
        "rename" => {
            let parts = split_shell_tokens(rest);
            if parts.first().is_some_and(|p| p == "--ai") {
                parse_ai_rename_args(&parts[1..])
            } else {
                ExAction::Rename((!rest.is_empty()).then(|| rest.to_owned()))
            }
        }
        "rename-ai" => {
            let parts = split_shell_tokens(rest);
            parse_ai_rename_args(&parts)
        }
        "sort" => {
            let arg = rest.trim().to_ascii_lowercase();
            if arg.is_empty() || arg == "toggle" {
                ExAction::SetSortMode(None)
            } else if let Some(mode) = SessionSortMode::from_name(&arg) {
                ExAction::SetSortMode(Some(mode))
            } else {
                ExAction::Error("usage: :sort [recency|manual|toggle]".into())
            }
        }
        "move" => {
            if rest.is_empty() {
                ExAction::Error("usage: :move <group|root>".into())
            } else {
                ExAction::MoveToGroup(rest.to_owned())
            }
        }
        "group" => {
            let parts = split_shell_tokens(rest);
            let mut host_id: Option<String> = None;
            let mut filtered: Vec<String> = Vec::with_capacity(parts.len());
            let mut idx = 0;
            while idx < parts.len() {
                let p = &parts[idx];
                if let Some(h) = p.strip_prefix('@').filter(|s| !s.is_empty()) {
                    host_id = Some(normalize_host_id(h));
                } else if matches!(p.as_str(), "--host" | "-H") {
                    if let Some(next) = parts.get(idx + 1) {
                        host_id = Some(normalize_host_id(next));
                        idx += 1;
                    }
                } else if let Some(h) = p.strip_prefix("--host=").filter(|s| !s.is_empty()) {
                    host_id = Some(normalize_host_id(h));
                } else {
                    filtered.push(p.clone());
                }
                idx += 1;
            }
            if filtered.is_empty() {
                ExAction::Error("usage: :group [@host] <name> [dir]".into())
            } else {
                let is_remote = host_id.as_deref().is_some_and(|h| !is_local_host(h));
                let directory = if filtered.len() >= 2 {
                    if is_remote {
                        filtered[1].clone()
                    } else {
                        resolve_user_dir(&filtered[1], base_dir)
                    }
                } else {
                    String::new()
                };
                ExAction::CreateGroup {
                    host_id,
                    name: filtered[0].clone(),
                    directory,
                }
            }
        }
        "rm" => ExAction::Delete((!rest.is_empty()).then(|| rest.to_owned())),
        "theme" => {
            let lower = rest.to_ascii_lowercase();
            let kind = match lower.as_str() {
                "monolith" | "m" => ThemeKind::Monolith,
                "atelier" | "a" => ThemeKind::Atelier,
                "espresso" | "e" => ThemeKind::Espresso,
                "paper" | "p" => ThemeKind::Paper,
                _ => {
                    return ExAction::Error(
                        "usage: :theme <Monolith|Atelier|Espresso|Paper>".into(),
                    );
                }
            };
            ExAction::SetTheme(kind)
        }
        "opacity" => match parse_opacity_args(rest) {
            Ok(action) => ExAction::Opacity(action),
            Err(msg) => ExAction::Error(msg),
        },
        "rail" => ExAction::ToggleRail,
        "shell" => ExAction::QuickShell,
        "help" => ExAction::OpenHelp,
        "q" => ExAction::QuitWindow,
        "qa" => ExAction::QuitDaemon,
        "reconnect" => ExAction::Reconnect,
        _ => ExAction::Error(format!("unhandled command :{verb_raw}")),
    }
}

fn parse_ai_rename_args(parts: &[String]) -> ExAction {
    let mut all = false;
    let mut only_default_names = false;
    let mut force = false;
    let mut target: Option<String> = None;

    for tok in parts {
        match tok.to_ascii_lowercase().as_str() {
            "all" | "--all" | "-a" => all = true,
            "default" | "defaults" | "untitled" | "--default" | "--default-only" => {
                all = true;
                only_default_names = true;
            }
            "--force" | "-f" => force = true,
            _ if target.is_none() => target = Some(tok.clone()),
            _ => {}
        }
    }
    // Single-target / marked manual invocation always forces a fresh title unless bulk `all` was requested without `--force`.
    if !all {
        force = true;
    }
    ExAction::AiRename {
        target,
        all,
        only_default_names,
        force,
    }
}

fn split_active_arg(rest: &str) -> (&str, &str, Vec<String>) {
    if rest.ends_with(char::is_whitespace) {
        let prefix = rest.trim_end();
        let prior = split_shell_tokens(prefix);
        return (prefix, "", prior);
    }
    // Find last whitespace outside quotes (UTF-8 char-boundary safe).
    let mut quote: Option<char> = None;
    let mut last_ws: Option<(usize, usize)> = None;
    for (idx, ch) in rest.char_indices() {
        match quote {
            Some(q) if ch == q => quote = None,
            None if ch == '"' || ch == '\'' => quote = Some(ch),
            None if ch.is_whitespace() => last_ws = Some((idx, ch.len_utf8())),
            Some(_) | None => {}
        }
    }
    match last_ws {
        Some((pos, ws_len)) => {
            let prefix = rest[..pos].trim_end();
            let cur = rest[pos + ws_len..].trim_start();
            (prefix, cur, split_shell_tokens(prefix))
        }
        None => ("", rest.trim_start(), Vec::new()),
    }
}

fn join_cmd(verb: &str, prefix: &str, arg: &str) -> String {
    if prefix.is_empty() {
        format!("{verb} {arg}")
    } else {
        format!("{verb} {prefix} {arg}")
    }
}

fn is_explicit_path_syntax(tok: &str) -> bool {
    tok == "~"
        || tok == "."
        || tok == ".."
        || tok.starts_with("~/")
        || tok.starts_with('/')
        || tok.starts_with("./")
        || tok.starts_with("../")
        || tok.contains('/')
}

fn looks_like_dir_token(tok: &str, base_dir: &Path) -> bool {
    if is_explicit_path_syntax(tok) {
        return true;
    }
    base_dir.join(tok).is_dir()
}

/// Resolves `~`, relative (`./`, `../`, bare subdir), and absolute directory paths against `base_dir`.
pub fn resolve_user_dir(raw: &str, base_dir: &Path) -> String {
    let trimmed = raw.trim();
    let p: PathBuf = if trimmed == "~" || trimmed.starts_with("~/") {
        expand_path(trimmed)
    } else {
        let cand = PathBuf::from(trimmed);
        if cand.is_absolute() {
            cand
        } else {
            base_dir.join(cand)
        }
    };
    let clean = std::fs::canonicalize(&p).unwrap_or(p);
    clean.to_string_lossy().into_owned()
}

fn tool_badge(tool: &str) -> &'static str {
    find_tool(tool).map_or("SH", |t| t.badge)
}

/// Shared theme-aware status color across rail, statusline, header, and command-bar badges.
pub fn status_color(status: SessionStatus, pal: &Palette) -> u32 {
    let mono = is_monochrome_palette(pal);
    match status {
        SessionStatus::Starting | SessionStatus::Working => {
            if mono {
                to_u32(pal.fg)
            } else if pal.light {
                rgba(0xa6, 0x44, 0x0c, 255)
            } else {
                rgba(0xe8, 0x94, 0x45, 255)
            }
        }
        SessionStatus::Waiting => {
            if mono {
                to_u32(pal.fg)
            } else if pal.light {
                rgba(0x6e, 0x3a, 0x87, 255)
            } else {
                rgba(0xb7, 0x94, 0xe8, 255)
            }
        }
        SessionStatus::Finished => to_u32(pal.ok),
        SessionStatus::Errored => to_u32(pal.err),
        SessionStatus::Idle | SessionStatus::Dead => to_u32(pal.mut_fg),
    }
}

fn truncate_detail(s: &str, max: usize) -> String {
    let clean: String = s.split_whitespace().collect::<Vec<_>>().join(" ");
    if clean.chars().count() <= max {
        return clean;
    }
    let mut out: String = clean.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_images_command_and_aliases() {
        let base = Path::new("/tmp");
        for verb in ["images", ":img", "media", "gallery"] {
            assert_eq!(parse_ex_command(verb, base), ExAction::OpenImages, "{verb}");
        }
        assert_eq!(parse_ex_command("diff", base), ExAction::OpenDiff);
    }

    #[test]
    fn parses_spawn_flags_directories_and_aliases() {
        let base = std::env::temp_dir().join(format!("velterm-cmdtest-{}", std::process::id()));
        let sub = base.join("such-and-such");
        let _ = std::fs::create_dir_all(&sub);
        let canon_sub = std::fs::canonicalize(&sub)
            .unwrap()
            .to_string_lossy()
            .into_owned();

        assert_eq!(
            parse_ex_command("sp claude --wt --saved review fix bug", &base),
            ExAction::Spawn {
                host_id: None,
                tool: "claude".into(),
                directory: None,
                name: Some("fix-bug".into()),
                worktree: true,
                saved_prompt: Some("review".into()),
            }
        );
        assert_eq!(
            parse_ex_command("spawn @linux-box claude ~/work/app", &base),
            ExAction::Spawn {
                host_id: Some("linux-box".into()),
                tool: "claude".into(),
                directory: Some("~/work/app".into()),
                name: None,
                worktree: false,
                saved_prompt: None,
            }
        );
        assert_eq!(
            parse_ex_command("host connect linux-box", &base),
            ExAction::Host(HostExAction::Connect("linux-box".into()))
        );
        assert_eq!(
            parse_ex_command("spawn agy ./such-and-such", &base),
            ExAction::Spawn {
                host_id: None,
                tool: "agy".into(),
                directory: Some(canon_sub.clone()),
                name: None,
                worktree: false,
                saved_prompt: None,
            }
        );
        assert_eq!(
            parse_ex_command("spawn agy ./such-and-such --wt my-task", &base),
            ExAction::Spawn {
                host_id: None,
                tool: "agy".into(),
                directory: Some(canon_sub),
                name: Some("my-task".into()),
                worktree: true,
                saved_prompt: None,
            }
        );
        assert_eq!(
            parse_ex_command(":th paper", &base),
            ExAction::SetTheme(ThemeKind::Paper)
        );
        assert_eq!(
            parse_ex_command("imp agy", &base),
            ExAction::OpenImport(Some("agy".into()))
        );
        assert_eq!(parse_ex_command("q", &base), ExAction::QuitWindow);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn completes_verbs_themes_and_spawn_directories() {
        let base = std::env::temp_dir().join(format!("velterm-dircomp-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("such-and-such")).unwrap();

        let status = DaemonStatus::default();
        let pal = ThemeKind::Monolith.palette();
        let verbs = build_suggestions(CmdMode::Ex, "sp", &status, &base, &pal);
        assert_eq!(verbs.first().map(|s| s.label.as_str()), Some("spawn"));

        let themes = build_suggestions(CmdMode::Ex, "theme at", &status, &base, &pal);
        assert_eq!(themes.first().map(|s| s.label.as_str()), Some("Atelier"));

        let dirs = build_suggestions(CmdMode::Ex, "spawn agy ./su", &status, &base, &pal);
        assert_eq!(dirs.first().map(|s| s.label.as_str()), Some("./such-and-such/"));
        assert_eq!(
            dirs.first().map(|s| s.insert.as_str()),
            Some("spawn agy ./such-and-such/")
        );

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn spawn_multi_space_completes_tools_and_utf8_whitespace_does_not_panic() {
        let base = std::env::temp_dir().join(format!("velterm-utf8ws-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("sub")).unwrap();

        let status = DaemonStatus {
            tools: vec![
                velterm_core::model::ToolInfo {
                    id: "claude".into(),
                    label: "Claude Code".into(),
                    badge: "CL".into(),
                    command: "claude".into(),
                    installed: true,
                    is_shell: false,
                },
                velterm_core::model::ToolInfo {
                    id: "agy".into(),
                    label: "Antigravity".into(),
                    badge: "AG".into(),
                    command: "agy".into(),
                    installed: true,
                    is_shell: false,
                },
            ],
            ..Default::default()
        };
        let pal = ThemeKind::Paper.palette();

        // `:spawn  ` (multiple spaces) must still complete tools, not directories.
        let tools = build_suggestions(CmdMode::Ex, "spawn  ", &status, &base, &pal);
        assert!(tools.iter().any(|s| s.label == "claude"));
        assert!(tools.iter().any(|s| s.label == "agy"));
        assert!(!tools.iter().any(|s| s.badge.as_deref() == Some("DIR")));

        // Multi-byte UTF-8 whitespace (em-space U+2003, NBSP U+00A0) must never panic on slice.
        let (prefix, cur, prior) = split_active_arg("claude\u{2003}./sub");
        assert_eq!(prefix, "claude");
        assert_eq!(cur, "./sub");
        assert_eq!(prior, vec!["claude"]);

        let (prefix2, cur2, prior2) = split_active_arg("claude\u{00A0}");
        assert_eq!(prefix2, "claude");
        assert_eq!(cur2, "");
        assert_eq!(prior2, vec!["claude"]);

        assert_eq!(parse_ex_command(":reconnect", &base), ExAction::Reconnect);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn cached_directory_completion_serves_subsequent_keystrokes_and_hidden_toggle() {
        let base = std::env::temp_dir().join(format!("velterm-dircache-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(base.join("alpha-dir")).unwrap();
        std::fs::create_dir_all(base.join(".hidden-dir")).unwrap();

        let home = home_dir();
        let first = complete_directories("./al", &base, &home, 10);
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].display, "./alpha-dir/");

        // Dotfile hidden unless query starts with `.`, served from the same cached parent entry.
        let hidden = complete_directories("./.hi", &base, &home, 10);
        assert_eq!(hidden.len(), 1);
        assert_eq!(hidden[0].display, "./.hidden-dir/");

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn trailing_space_kill_does_not_auto_target_first_session_unless_user_picked() {
        use velterm_core::model::Session;
        use vellum::cmdbar::{CommandBar, CommandBarEvent};
        use vellum::event::{KEY_DOWN, KEY_ENTER, Modifiers};

        let mk_sess = |id: &str, name: &str, tool: &str| Session {
            id: id.into(),
            name: name.into(),
            tool: tool.into(),
            group_id: String::new(),
            directory: "/tmp".into(),
            agent_session_id: None,
            worktree_branch: None,
            worktree_repo: None,
            status: SessionStatus::Idle,
            summary: String::new(),
            archived: false,
            created_at: 0,
            updated_at: 0,
            host_id: String::new(),
            media_count: 0,
            media_revision: 0,
        };
        let status = DaemonStatus {
            sessions: vec![
                mk_sess("s1", "alpha-sess", "claude"),
                mk_sess("s2", "beta-sess", "agy"),
            ],
            ..Default::default()
        };
        let pal = ThemeKind::Monolith.palette();
        let base = std::env::temp_dir();

        // `:kill ` (trailing space): suggestions must NOT auto-submit on Enter without user_picked.
        let sugs = build_suggestions(CmdMode::Ex, "kill ", &status, &base, &pal);
        assert_eq!(sugs.len(), 2);
        assert!(sugs.iter().all(|s| s.submit_text.is_none()));

        let mut bar = CommandBar::new(':', "CMD", "command…");
        bar.open(':', "CMD", "command…", "kill ");
        bar.set_suggestions(sugs.clone());
        assert_eq!(
            bar.handle_key(KEY_ENTER, Modifiers::default(), None),
            CommandBarEvent::Submit("kill".into())
        );

        // Once the user navigates with Down (`user_picked == true`), Enter targets the picked row!
        bar.open(':', "CMD", "command…", "kill ");
        bar.set_suggestions(sugs);
        assert_eq!(
            bar.handle_key(KEY_DOWN, Modifiers::default(), None),
            CommandBarEvent::SelectionChanged
        );
        assert_eq!(
            bar.handle_key(KEY_ENTER, Modifiers::default(), None),
            CommandBarEvent::Submit("kill beta-sess".into())
        );

        // With a non-empty filter (`:kill al`), Enter submits the exact session ID directly.
        let filtered = build_suggestions(CmdMode::Ex, "kill al", &status, &base, &pal);
        assert_eq!(
            filtered.first().and_then(|s| s.submit_text.as_deref()),
            Some("kill s1")
        );

        // Duplicate session names must emit distinct session IDs in both insert & submit_text.
        let mut dup_a = mk_sess("fa1881e3", "DESIGN.md UI sampler", "claude");
        dup_a.status = SessionStatus::Dead;
        let mut dup_b = mk_sess("e5f4e81d", "DESIGN.md UI sampler", "claude");
        dup_b.status = SessionStatus::Dead;
        let dup_status = DaemonStatus {
            sessions: vec![dup_a, dup_b],
            ..Default::default()
        };
        let dup_sugs = build_suggestions(CmdMode::Ex, "revive ", &dup_status, &base, &pal);
        assert_eq!(dup_sugs.len(), 2);
        assert_eq!(dup_sugs[0].insert, "revive fa1881e3");
        assert_eq!(dup_sugs[1].insert, "revive e5f4e81d");
        bar.open(':', "CMD", "command…", "revive ");
        bar.set_suggestions(dup_sugs);
        bar.handle_key(KEY_DOWN, Modifiers::default(), None);
        assert_eq!(
            bar.handle_key(KEY_ENTER, Modifiers::default(), None),
            CommandBarEvent::Submit("revive e5f4e81d".into())
        );
    }

    #[test]
    fn monolith_status_color_is_monochrome_and_uniform_lists_omit_badges() {
        let mono = ThemeKind::Monolith.palette();
        let atelier = ThemeKind::Atelier.palette();
        let paper = ThemeKind::Paper.palette();

        assert!(is_monochrome_palette(&mono));
        assert!(!is_monochrome_palette(&atelier));
        assert!(!is_monochrome_palette(&paper));

        assert_eq!(status_color(SessionStatus::Working, &mono), to_u32(mono.fg));
        assert_eq!(status_color(SessionStatus::Waiting, &mono), to_u32(mono.fg));
        assert_eq!(status_color(SessionStatus::Finished, &mono), to_u32(mono.ok));
        assert_eq!(status_color(SessionStatus::Errored, &mono), to_u32(mono.err));
        assert_ne!(status_color(SessionStatus::Working, &atelier), to_u32(atelier.fg));

        let status = DaemonStatus::default();
        let base = std::env::temp_dir();
        let verbs = build_suggestions(CmdMode::Ex, "", &status, &base, &mono);
        assert!(!verbs.is_empty());
        assert!(verbs.iter().all(|s| s.badge.is_none()));
        let themes = build_suggestions(CmdMode::Ex, "theme ", &status, &base, &mono);
        assert_eq!(themes.len(), 4);
        assert!(themes.iter().all(|s| s.badge.is_none()));
    }

    #[test]
    fn parses_opacity_aliases_presets_values_zones_and_errors() {
        let base = std::env::temp_dir();

        assert_eq!(parse_ex_command(":opacity", &base), ExAction::Opacity(OpacityAction::Show));
        assert_eq!(parse_ex_command(":op", &base), ExAction::Opacity(OpacityAction::Show));
        assert_eq!(parse_ex_command(":alpha", &base), ExAction::Opacity(OpacityAction::Show));
        assert_eq!(parse_ex_command(":op all", &base), ExAction::Opacity(OpacityAction::Show));

        assert_eq!(
            parse_ex_command(":op frosted", &base),
            ExAction::Opacity(OpacityAction::Preset("frosted".into()))
        );
        assert_eq!(
            parse_ex_command(":alpha terminal-only", &base),
            ExAction::Opacity(OpacityAction::Preset("terminal-only".into()))
        );
        assert_eq!(
            parse_ex_command(":opacity reset", &base),
            ExAction::Opacity(OpacityAction::Preset("reset".into()))
        );

        assert_eq!(
            parse_ex_command(":op 0.85", &base),
            ExAction::Opacity(OpacityAction::Set {
                zone: "all".into(),
                value: 0.85,
            })
        );
        assert_eq!(
            parse_ex_command(":alpha 90%", &base),
            ExAction::Opacity(OpacityAction::Set {
                zone: "all".into(),
                value: 0.90,
            })
        );

        assert_eq!(
            parse_ex_command(":op terminal 0.80", &base),
            ExAction::Opacity(OpacityAction::Set {
                zone: "terminal".into(),
                value: 0.80,
            })
        );
        assert_eq!(
            parse_ex_command(":op rail 90%", &base),
            ExAction::Opacity(OpacityAction::Set {
                zone: "rail".into(),
                value: 0.90,
            })
        );
        assert_eq!(
            parse_ex_command(":op cell_bg 0.85", &base),
            ExAction::Opacity(OpacityAction::Set {
                zone: "cell_bg".into(),
                value: 0.85,
            })
        );
        assert_eq!(
            parse_ex_command(":op all 0.75", &base),
            ExAction::Opacity(OpacityAction::Set {
                zone: "all".into(),
                value: 0.75,
            })
        );

        // Single known zone inspects that zone instead of triggering terminal-only preset.
        assert_eq!(
            parse_ex_command(":op terminal", &base),
            ExAction::Opacity(OpacityAction::ShowZone("terminal".into()))
        );
        assert_eq!(
            parse_ex_command(":op rail", &base),
            ExAction::Opacity(OpacityAction::ShowZone("rail".into()))
        );

        // Invalid preset, zone, value, or extra arguments return ExAction::Error.
        assert!(matches!(parse_ex_command(":op bogus", &base), ExAction::Error(_)));
        assert!(matches!(parse_ex_command(":op bogus 0.5", &base), ExAction::Error(_)));
        assert!(matches!(parse_ex_command(":op terminal 1.5", &base), ExAction::Error(_)));
        assert!(matches!(parse_ex_command(":op terminal 120%", &base), ExAction::Error(_)));
        assert!(matches!(parse_ex_command(":op terminal 0.8 extra", &base), ExAction::Error(_)));
    }

    #[test]
    fn completes_opacity_verb_presets_zones_and_value_stops() {
        let status = DaemonStatus::default();
        let base = std::env::temp_dir();
        let pal = ThemeKind::Monolith.palette();

        // Verb matching by name and aliases.
        let verb = build_suggestions(CmdMode::Ex, "op", &status, &base, &pal);
        assert_eq!(verb.first().map(|s| s.label.as_str()), Some("opacity"));
        let alias = build_suggestions(CmdMode::Ex, "alpha", &status, &base, &pal);
        assert_eq!(alias.first().map(|s| s.label.as_str()), Some("opacity"));

        // Arg 1: presets + zones.
        let arg1 = build_suggestions(CmdMode::Ex, "op ", &status, &base, &pal);
        let labels: Vec<&str> = arg1.iter().map(|s| s.label.as_str()).collect();
        for expected in [
            "solid",
            "content-only",
            "frosted",
            "glass",
            "all",
            "terminal",
            "rail",
            "header",
            "bar",
            "overlays",
            "scrim",
            "cell_bg",
            "unfocused",
        ] {
            assert!(labels.contains(&expected), "missing suggestion {expected:?}");
        }
        // Preset suggestions execute directly on Enter (`submit_text`), zones advance to arg 2.
        let frosted = arg1.iter().find(|s| s.label == "frosted").unwrap();
        assert_eq!(frosted.submit_text.as_deref(), Some("op frosted"));
        let rail = arg1.iter().find(|s| s.label == "rail").unwrap();
        assert_eq!(rail.insert, "op rail ");
        assert!(rail.submit_text.is_none());

        // Fuzzy filter arg 1.
        let fz = build_suggestions(CmdMode::Ex, "opacity fro", &status, &base, &pal);
        assert_eq!(fz.first().map(|s| s.label.as_str()), Some("frosted"));

        // Arg 2 after zone or `all`: value stops in descending order.
        let stops = build_suggestions(CmdMode::Ex, "op terminal ", &status, &base, &pal);
        let stop_labels: Vec<&str> = stops.iter().map(|s| s.label.as_str()).collect();
        assert_eq!(stop_labels, vec!["1.00", "0.95", "0.90", "0.85", "0.80", "0.70", "0.55"]);
        assert_eq!(stops[4].submit_text.as_deref(), Some("op terminal 0.80"));

        let stops_all = build_suggestions(CmdMode::Ex, "alpha all 0.8", &status, &base, &pal);
        assert!(stops_all.iter().any(|s| s.label == "0.85"));
        assert!(stops_all.iter().any(|s| s.label == "0.80"));

        // Presets don't offer arg 2 value stops.
        let no_stops = build_suggestions(CmdMode::Ex, "op frosted ", &status, &base, &pal);
        assert!(no_stops.is_empty());
    }

    #[test]
    fn parses_sort_and_ai_rename_commands() {
        let base = std::env::temp_dir();
        assert_eq!(parse_ex_command(":sort", &base), ExAction::SetSortMode(None));
        assert_eq!(
            parse_ex_command(":sort recency", &base),
            ExAction::SetSortMode(Some(SessionSortMode::Recency))
        );
        assert_eq!(
            parse_ex_command(":order manual", &base),
            ExAction::SetSortMode(Some(SessionSortMode::Manual))
        );
        assert!(matches!(
            parse_ex_command(":sort bogus", &base),
            ExAction::Error(_)
        ));

        assert_eq!(
            parse_ex_command(":rename-ai", &base),
            ExAction::AiRename {
                target: None,
                all: false,
                only_default_names: false,
                force: true,
            }
        );
        assert_eq!(
            parse_ex_command(":rename --ai default", &base),
            ExAction::AiRename {
                target: None,
                all: true,
                only_default_names: true,
                force: false,
            }
        );
        assert_eq!(
            parse_ex_command(":rn-ai all --force", &base),
            ExAction::AiRename {
                target: None,
                all: true,
                only_default_names: false,
                force: true,
            }
        );
    }
}
