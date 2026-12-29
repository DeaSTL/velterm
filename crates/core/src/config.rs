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
//!
//! [gateway]
//! enabled = false
//! port = 7681
//! ```

use crate::model::SessionSortMode;
use crate::store::{atomic_write_private, uid_tmp_dir};
use crate::tools::normalize_tool_id;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SavedPrompt {
    pub name: String,
    pub body: String,
}

fn default_host_auto_connect() -> bool {
    true
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct HostConfig {
    pub name: String,
    pub ssh: String,
    #[serde(default = "default_host_auto_connect")]
    pub auto_connect: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_bin: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub ssh_args: Vec<String>,
}

pub const DEFAULT_GATEWAY_PORT: u16 = 7681;

/// `[gateway]`: TCP listener on this machine's Tailscale addresses for remote clients.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayConfig {
    pub enabled: bool,
    pub port: u16,
}

impl Default for GatewayConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            port: DEFAULT_GATEWAY_PORT,
        }
    }
}

/// `[mesh]`: Dual-Gate mTLS 1.3 peer federation listener + LAN discovery + optional zero-trust Relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MeshConfig {
    pub enabled: bool,
    /// Socket address to bind for inbound mTLS peer/client connections (default `0.0.0.0:7682`).
    pub listen: String,
    /// Human-friendly Node display name (defaults to system hostname when unset).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Optional zero-trust Relay URL (`wss://peer.example.com`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    /// Optional admission secret strictly for the Relay (never the Cluster Key).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_token: Option<String>,
    /// Enable keyed LAN UDP/multicast discovery beacons.
    pub lan_discovery: bool,
}

impl Default for MeshConfig {
    fn default() -> Self {
        Self {
            enabled: false,
            listen: format!("0.0.0.0:{}", crate::mesh::DEFAULT_MESH_PORT),
            name: None,
            relay_url: None,
            relay_token: None,
            lan_discovery: true,
        }
    }
}

/// `[ai_rename]`: token-efficient throwaway AI session naming settings.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AiRenameConfig {
    /// Automatically name default-named sessions once after their first completed turn.
    pub auto: bool,
    /// Override which CLI runs the throwaway naming call (`claude`, `agy`, `gemini`).
    /// When `None`, auto-selects the fastest installed CLI.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool: Option<String>,
    /// Optional model override passed to the throwaway CLI (e.g. `haiku`, `gemini-2.5-flash`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UserConfig {
    pub notifications: bool,
    pub auto_mcp: bool,
    pub default_tool: Option<String>,
    #[serde(default)]
    pub sort_mode: SessionSortMode,
    pub prompts: Vec<SavedPrompt>,
    #[serde(default)]
    pub hosts: Vec<HostConfig>,
    #[serde(default)]
    pub gateway: GatewayConfig,
    #[serde(default)]
    pub mesh: MeshConfig,
    #[serde(default)]
    pub ai_rename: AiRenameConfig,
}

impl Default for UserConfig {
    fn default() -> Self {
        Self {
            notifications: true,
            auto_mcp: true,
            default_tool: None,
            sort_mode: SessionSortMode::Recency,
            prompts: Vec::new(),
            hosts: Vec::new(),
            gateway: GatewayConfig::default(),
            mesh: MeshConfig::default(),
            ai_rename: AiRenameConfig::default(),
        }
    }
}

pub fn save_sort_mode(mode: SessionSortMode) -> std::io::Result<()> {
    save_sort_mode_to(&config_path(), mode)
}

pub fn save_sort_mode_to(path: &Path, mode: SessionSortMode) -> std::io::Result<()> {
    let existing = std::fs::read_to_string(path).unwrap_or_default();
    let line_val = format!("sort_mode = \"{}\"", mode.as_str());
    let mut lines: Vec<String> = existing.lines().map(str::to_owned).collect();
    let mut replaced = false;
    let mut first_section_idx = lines.len();
    for (idx, raw) in lines.iter_mut().enumerate() {
        let trimmed = raw.trim();
        let header = strip_inline_comment(trimmed).trim();
        if header.starts_with('[') && header.ends_with(']') {
            first_section_idx = idx;
            break;
        }
        if let Some((k, _)) = trimmed.split_once('=')
            && k.trim() == "sort_mode"
        {
            *raw = line_val.clone();
            replaced = true;
            break;
        }
    }
    if !replaced {
        lines.insert(first_section_idx, line_val);
    }
    let mut out = lines.join("\n");
    if !out.ends_with('\n') {
        out.push('\n');
    }
    atomic_write_private(path, out.as_bytes())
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
        HostItem,
        Opacity,
        Gateway,
        Mesh,
        AiRename,
        Other,
    }
    let mut sec = Section::Root;
    let mut cur_name = String::new();
    let mut cur_body = String::new();

    #[derive(Default)]
    struct PendingHost {
        name: String,
        ssh: String,
        auto_connect: Option<bool>,
        remote_bin: Option<String>,
        color: Option<String>,
        ssh_args: Vec<String>,
    }
    let mut cur_host = PendingHost::default();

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

    let flush_host = |hosts: &mut Vec<HostConfig>, h: &mut PendingHost| {
        let raw_ssh = h.ssh.trim();
        let raw_name = h.name.trim();
        let ssh = if !raw_ssh.is_empty() {
            raw_ssh.to_owned()
        } else if !raw_name.is_empty() {
            raw_name.to_owned()
        } else {
            *h = PendingHost::default();
            return;
        };
        let name = if !raw_name.is_empty() {
            raw_name.to_owned()
        } else {
            derive_host_name(&ssh)
        };
        if !name.is_empty()
            && !name.eq_ignore_ascii_case("local")
            && !hosts.iter().any(|x| x.name.eq_ignore_ascii_case(&name))
        {
            hosts.push(HostConfig {
                name,
                ssh,
                auto_connect: h.auto_connect.unwrap_or(true),
                remote_bin: h.remote_bin.take().filter(|s| !s.trim().is_empty()),
                color: h.color.take().filter(|s| !s.trim().is_empty()),
                ssh_args: std::mem::take(&mut h.ssh_args),
            });
        }
        *h = PendingHost::default();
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
        if header_candidate.starts_with('[') && header_candidate.ends_with(']') {
            if sec == Section::PromptItem {
                flush_item(&mut cfg.prompts, &mut cur_name, &mut cur_body);
            } else if sec == Section::HostItem {
                flush_host(&mut cfg.hosts, &mut cur_host);
            }
            sec = match header_candidate {
                "[[prompts]]" => Section::PromptItem,
                "[prompts]" => Section::PromptsTable,
                "[[hosts]]" | "[[machines]]" => Section::HostItem,
                "[opacity]" => Section::Opacity,
                "[gateway]" => Section::Gateway,
                "[mesh]" => Section::Mesh,
                "[ai_rename]" | "[ai-rename]" => Section::AiRename,
                _ => Section::Other,
            };
            continue;
        }

        let Some((raw_k, raw_v)) = trimmed_raw.split_once('=') else {
            continue;
        };
        let key = raw_k.trim();
        let val_trim_raw = raw_v.trim();
        let raw_stripped = strip_inline_comment(val_trim_raw).trim();

        // Handle multi-line `"""..."""` basic strings and `'''...'''` literal strings
        // before stripping `#` comments so `#` inside multi-line strings is preserved.
        let value = if let Some(after_open) = val_trim_raw.strip_prefix("\"\"\"") {
            let raw_multi = collect_multiline(after_open, "\"\"\"", true, &lines, &mut i);
            unescape_basic_str(&raw_multi)
        } else if let Some(after_open) = val_trim_raw.strip_prefix("'''") {
            collect_multiline(after_open, "'''", false, &lines, &mut i)
        } else {
            unquote_toml_str(raw_stripped)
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
                "sort_mode" => {
                    if let Some(m) = SessionSortMode::from_name(&value) {
                        cfg.sort_mode = m;
                    } else {
                        eprintln!("velterm: config.toml: invalid `sort_mode`: {value:?}");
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
            Section::HostItem => match key {
                "name" | "alias" => cur_host.name = value,
                "ssh" | "host" | "target" => cur_host.ssh = value,
                "auto_connect" => {
                    if let Some(b) = parse_bool(&value) {
                        cur_host.auto_connect = Some(b);
                    } else {
                        eprintln!(
                            "velterm: config.toml: invalid boolean for `auto_connect`: {value:?}"
                        );
                    }
                }
                "remote_bin" | "bin" => cur_host.remote_bin = Some(value),
                "color" => cur_host.color = Some(value),
                "ssh_args" => {
                    cur_host.ssh_args = parse_toml_string_list(raw_stripped);
                }
                _ => {
                    eprintln!("velterm: config.toml: unknown [[hosts]] key `{key}`");
                }
            },
            Section::Gateway => match key {
                "enabled" => {
                    if let Some(b) = parse_bool(&value) {
                        cfg.gateway.enabled = b;
                    } else {
                        eprintln!(
                            "velterm: config.toml: invalid boolean for `gateway.enabled`: {value:?}"
                        );
                    }
                }
                "port" => match value.trim().parse::<u16>() {
                    Ok(port) if port != 0 => cfg.gateway.port = port,
                    _ => {
                        eprintln!("velterm: config.toml: invalid `gateway.port`: {value:?}");
                    }
                },
                _ => {
                    eprintln!("velterm: config.toml: unknown [gateway] key `{key}`");
                }
            },
            Section::Mesh => match key {
                "enabled" => {
                    if let Some(b) = parse_bool(&value) {
                        cfg.mesh.enabled = b;
                    } else {
                        eprintln!(
                            "velterm: config.toml: invalid boolean for `mesh.enabled`: {value:?}"
                        );
                    }
                }
                "listen" => {
                    let s = value.trim();
                    if !s.is_empty() {
                        cfg.mesh.listen = s.to_owned();
                    }
                }
                "port" => match value.trim().parse::<u16>() {
                    Ok(port) if port != 0 => cfg.mesh.listen = format!("0.0.0.0:{port}"),
                    _ => {
                        eprintln!("velterm: config.toml: invalid `mesh.port`: {value:?}");
                    }
                },
                "name" => {
                    let s = value.trim();
                    cfg.mesh.name = (!s.is_empty()).then(|| s.to_owned());
                }
                "relay_url" => {
                    let s = value.trim();
                    cfg.mesh.relay_url = (!s.is_empty()).then(|| s.to_owned());
                }
                "relay_token" => {
                    let s = value.trim();
                    cfg.mesh.relay_token = (!s.is_empty()).then(|| s.to_owned());
                }
                "lan_discovery" | "mdns" => {
                    if let Some(b) = parse_bool(&value) {
                        cfg.mesh.lan_discovery = b;
                    } else {
                        eprintln!(
                            "velterm: config.toml: invalid boolean for `mesh.lan_discovery`: {value:?}"
                        );
                    }
                }
                _ => {
                    eprintln!("velterm: config.toml: unknown [mesh] key `{key}`");
                }
            },
            Section::AiRename => match key {
                "auto" | "enabled" => {
                    if let Some(b) = parse_bool(&value) {
                        cfg.ai_rename.auto = b;
                    } else {
                        eprintln!(
                            "velterm: config.toml: invalid boolean for `ai_rename.auto`: {value:?}"
                        );
                    }
                }
                "tool" | "cli" => {
                    let norm = normalize_tool_id(&value);
                    cfg.ai_rename.tool = (!norm.is_empty()).then(|| norm.to_owned());
                }
                "model" => {
                    let s = value.trim();
                    cfg.ai_rename.model = (!s.is_empty()).then(|| s.to_owned());
                }
                _ => {
                    eprintln!("velterm: config.toml: unknown [ai_rename] key `{key}`");
                }
            },
            // `[opacity]` is managed directly by `vellum::opacity::load_opacity` / `save_opacity`.
            Section::Opacity | Section::Other => {}
        }
    }

    if sec == Section::PromptItem {
        flush_item(&mut cfg.prompts, &mut cur_name, &mut cur_body);
    } else if sec == Section::HostItem {
        flush_host(&mut cfg.hosts, &mut cur_host);
    }
    cfg
}

/// Derives a compact host alias from an SSH target (`user@host.example.com:22` -> `host.example.com`).
pub fn derive_host_name(ssh_target: &str) -> String {
    let trimmed = ssh_target.trim();
    let without_user = trimmed
        .rsplit_once('@')
        .map_or(trimmed, |(_, host)| host);
    let without_port = without_user
        .split_once(':')
        .map_or(without_user, |(host, _)| host);
    without_port.trim().to_owned()
}

fn parse_toml_string_list(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    if let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) {
        let mut out = Vec::new();
        let mut cur = String::new();
        let mut in_double = false;
        let mut in_single = false;
        let mut escaped = false;
        for ch in inner.chars() {
            if in_double {
                if escaped {
                    cur.push('\\');
                    cur.push(ch);
                    escaped = false;
                } else if ch == '\\' {
                    escaped = true;
                } else if ch == '"' {
                    in_double = false;
                    cur.push('"');
                } else {
                    cur.push(ch);
                }
            } else if in_single {
                if ch == '\'' {
                    in_single = false;
                }
                cur.push(ch);
            } else {
                match ch {
                    '"' => {
                        in_double = true;
                        cur.push(ch);
                    }
                    '\'' => {
                        in_single = true;
                        cur.push(ch);
                    }
                    ',' => {
                        let item = unquote_toml_str(&cur);
                        if !item.trim().is_empty() {
                            out.push(item);
                        }
                        cur.clear();
                    }
                    _ => cur.push(ch),
                }
            }
        }
        let item = unquote_toml_str(&cur);
        if !item.trim().is_empty() {
            out.push(item);
        }
        return out;
    }
    let unquoted = unquote_toml_str(trimmed);
    unquoted
        .split_whitespace()
        .map(str::to_owned)
        .collect()
}

/// Discovers concrete `Host` aliases from `~/.ssh/config` (and top-level `Include` files).
pub fn discover_ssh_config_hosts() -> Vec<String> {
    let ssh_dir = crate::model::home_dir().join(".ssh");
    let cfg_path = ssh_dir.join("config");
    let mut out = Vec::new();
    let mut visited = std::collections::HashSet::new();
    collect_ssh_config_hosts_from(&cfg_path, &ssh_dir, 0, &mut visited, &mut out);
    out
}

fn collect_ssh_config_hosts_from(
    path: &Path,
    ssh_dir: &Path,
    depth: usize,
    visited: &mut std::collections::HashSet<PathBuf>,
    out: &mut Vec<String>,
) {
    if depth > 4 || !visited.insert(path.to_path_buf()) {
        return;
    }
    let Ok(text) = std::fs::read_to_string(path) else {
        return;
    };
    let (hosts, includes) = parse_ssh_config_hosts_and_includes(&text);
    for h in hosts {
        if !out.iter().any(|existing| existing.eq_ignore_ascii_case(&h)) {
            out.push(h);
        }
    }
    for inc in includes {
        let base = if inc.starts_with('/') {
            PathBuf::from(&inc)
        } else if let Some(rest) = inc.strip_prefix("~/") {
            crate::model::home_dir().join(rest)
        } else {
            ssh_dir.join(&inc)
        };
        if let Some(pattern_name) = base.file_name().and_then(|s| s.to_str())
            && pattern_name.contains('*')
        {
            if let Some(parent) = base.parent()
                && let Ok(rd) = std::fs::read_dir(parent)
            {
                let mut matches: Vec<PathBuf> = rd
                    .flatten()
                    .map(|e| e.path())
                    .filter(|p| {
                        p.is_file()
                            && p.file_name()
                                .and_then(|s| s.to_str())
                                .is_some_and(|n| wildcard_matches(pattern_name, n))
                    })
                    .collect();
                matches.sort();
                for m in matches {
                    collect_ssh_config_hosts_from(&m, ssh_dir, depth + 1, visited, out);
                }
            }
        } else if base.is_file() {
            collect_ssh_config_hosts_from(&base, ssh_dir, depth + 1, visited, out);
        }
    }
}

fn wildcard_matches(pattern: &str, text: &str) -> bool {
    let parts: Vec<&str> = pattern.split('*').collect();
    if parts.len() == 1 {
        return pattern == text;
    }
    let mut rest = text;
    for (idx, part) in parts.iter().enumerate() {
        if part.is_empty() {
            continue;
        }
        if idx == 0 {
            let Some(after) = rest.strip_prefix(part) else {
                return false;
            };
            rest = after;
        } else if idx + 1 == parts.len() {
            return rest.ends_with(part);
        } else if let Some(pos) = rest.find(part) {
            rest = &rest[pos + part.len()..];
        } else {
            return false;
        }
    }
    true
}

/// Parses concrete `Host` entries from an OpenSSH config string (excluding wildcards and negations).
pub fn parse_ssh_config_hosts(text: &str) -> Vec<String> {
    parse_ssh_config_hosts_and_includes(text).0
}

fn parse_ssh_config_hosts_and_includes(text: &str) -> (Vec<String>, Vec<String>) {
    let mut hosts = Vec::new();
    let mut includes = Vec::new();
    for raw in text.lines() {
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        let line = trimmed.split('#').next().unwrap_or(trimmed).trim();
        let mut parts = line.split_whitespace();
        let Some(keyword) = parts.next() else {
            continue;
        };
        if keyword.eq_ignore_ascii_case("host") {
            for pat in parts {
                let pat = pat.trim_matches('"');
                if pat.is_empty()
                    || pat.contains('*')
                    || pat.contains('?')
                    || pat.starts_with('!')
                    || pat.eq_ignore_ascii_case("local")
                {
                    continue;
                }
                if !hosts.iter().any(|h: &String| h.eq_ignore_ascii_case(pat)) {
                    hosts.push(pat.to_owned());
                }
            }
        } else if keyword.eq_ignore_ascii_case("include") {
            for pat in parts {
                let pat = pat.trim_matches('"');
                if !pat.is_empty() {
                    includes.push(pat.to_owned());
                }
            }
        }
    }
    (hosts, includes)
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

    #[test]
    fn parses_hosts_section_and_ssh_config_aliases() {
        let src = r##"
notifications = true

[[hosts]]
name = "gpu-box"
ssh = "deastl@gpu-box.tailnet"
auto_connect = true
remote_bin = "~/.local/bin/velterm"
color = "#7aa2f7"
ssh_args = ["-p", "2222", "-i", "~/.ssh/id_ed25519"]

[[hosts]]
ssh = "ubuntu@dev-linux"
auto_connect = false
ssh_args = "-J bastion"

[[hosts]]
name = "local"
ssh = "ignored-reserved"
"##;
        let cfg = parse_config(src);
        assert_eq!(cfg.hosts.len(), 2);
        assert_eq!(cfg.hosts[0].name, "gpu-box");
        assert_eq!(cfg.hosts[0].ssh, "deastl@gpu-box.tailnet");
        assert!(cfg.hosts[0].auto_connect);
        assert_eq!(
            cfg.hosts[0].remote_bin.as_deref(),
            Some("~/.local/bin/velterm")
        );
        assert_eq!(cfg.hosts[0].color.as_deref(), Some("#7aa2f7"));
        assert_eq!(
            cfg.hosts[0].ssh_args,
            vec!["-p", "2222", "-i", "~/.ssh/id_ed25519"]
        );
        assert_eq!(cfg.hosts[1].name, "dev-linux");
        assert!(!cfg.hosts[1].auto_connect);
        assert_eq!(cfg.hosts[1].ssh_args, vec!["-J", "bastion"]);

        let ssh_cfg = r#"
# Comment
Include config.d/*.conf
Host *
    ServerAliveInterval 30
Host gpu-box dev-linux *.internal !blocked
    User deastl
Host pi-home
    HostName 10.0.0.5
"#;
        let aliases = parse_ssh_config_hosts(ssh_cfg);
        assert_eq!(aliases, vec!["gpu-box", "dev-linux", "pi-home"]);
    }

    #[test]
    fn gateway_defaults_to_disabled_on_7681() {
        let cfg = parse_config("notifications = true\n");
        assert_eq!(cfg.gateway, GatewayConfig::default());
        assert!(!cfg.gateway.enabled);
        assert_eq!(cfg.gateway.port, 7681);
    }

    #[test]
    fn parses_gateway_section() {
        let src = r#"
notifications = false

[gateway]
enabled = true # opt in
port = 9000

[[prompts]]
name = "after"
body = "still parsed"
"#;
        let cfg = parse_config(src);
        assert!(!cfg.notifications);
        assert!(cfg.gateway.enabled);
        assert_eq!(cfg.gateway.port, 9000);
        assert_eq!(cfg.prompts.len(), 1);
        assert_eq!(cfg.prompts[0].name, "after");
    }

    #[test]
    fn gateway_bad_values_keep_defaults() {
        for bad in [
            "[gateway]\nenabled = maybe\nport = 0\n",
            "[gateway]\nenabled = \"sure\"\nport = 70000\n",
            "[gateway]\nport = -1\n",
            "[gateway]\nport = \"http\"\n",
        ] {
            let cfg = parse_config(bad);
            assert_eq!(cfg.gateway, GatewayConfig::default(), "input: {bad:?}");
        }
        // A quoted port is accepted like other quoted scalars in this parser.
        let cfg = parse_config("[gateway]\nport = \"8123\"\n");
        assert_eq!(cfg.gateway.port, 8123);
    }

    #[test]
    fn parses_sort_mode_and_ai_rename_section() {
        let src = r#"
sort_mode = "manual"

[ai_rename]
auto = true
tool = "antigravity"
model = "gemini-4-hydrogen-low"
"#;
        let cfg = parse_config(src);
        assert_eq!(cfg.sort_mode, SessionSortMode::Manual);
        assert!(cfg.ai_rename.auto);
        assert_eq!(cfg.ai_rename.tool.as_deref(), Some("agy"));
        assert_eq!(
            cfg.ai_rename.model.as_deref(),
            Some("gemini-4-hydrogen-low")
        );

        let dir = std::env::temp_dir().join(format!("velterm-cfg-sort-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join("config.toml");
        save_sort_mode_to(&path, SessionSortMode::Manual).unwrap();
        assert_eq!(load_config_from(&path).sort_mode, SessionSortMode::Manual);
        save_sort_mode_to(&path, SessionSortMode::Recency).unwrap();
        assert_eq!(load_config_from(&path).sort_mode, SessionSortMode::Recency);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
