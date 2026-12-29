//! Host-side multi-account registry (`~/.config/velterm-v2/accounts.json`) and isolation engine.
//!
//! - Claude Code: isolates via `CLAUDE_CONFIG_DIR` (preserving `HOME` for macOS Keychain) and strips
//!   inherited parent session env vars (`CLAUDECODE`, `CLAUDE_CODE_SESSION_ID`, etc.).
//! - Codex: materializes a **Shadow Home** symlinking shared `sessions/`, `sqlite/`, `skills/`,
//!   and `config.toml` while keeping `auth.json` + `models_cache*.json` private per account, setting
//!   `CODEX_HOME=<shadow>` + `CODEX_SQLITE_HOME=<shared>` so users can swap accounts mid-thread.
//! - Antigravity (`agy`): per-account `GEMINI_HOME` + `AGY_CLI_FORCE_FILE_TOKEN_STORAGE=1` +
//!   `AGY_ACP_FORCE_FILE_STORAGE=1` to avoid OS keyring collisions across Google accounts.
//! - OpenCode: per-account `XDG_CONFIG_HOME` / `XDG_DATA_HOME` overrides.

use crate::{AccountDescriptor, AuthState, DriverKind, QuotaWindow};
use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Environment variables stripped from spawned Claude processes so nested host sessions never leak.
const CLAUDE_STRIP_ENV: &[&str] = &[
    "CLAUDECODE",
    "CLAUDE_CODE_SESSION_ID",
    "CLAUDE_CODE_MESSAGING_SOCKET",
    "CLAUDE_EFFORT",
    "ELECTRON_RUN_AS_NODE",
];

/// Shared subdirectories/files symlinked from `~/.codex` into each Codex Shadow Home.
const CODEX_SHADOW_SHARED_ENTRIES: &[&str] = &[
    "sessions",
    "archived_sessions",
    "sqlite",
    "skills",
    "plugins",
    "cache",
    "logs",
    "config.toml",
];

/// Persistent account specification stored in `~/.config/velterm-v2/accounts.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredAccountSpec {
    pub account_id: String,
    pub driver: DriverKind,
    pub display_name: String,
    pub accent_rgba: u32,
    pub config_dir: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub shared_dir: Option<PathBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub binary_override: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub extra_env: BTreeMap<String, String>,
}

/// Concrete host-side environment launch configuration for a single isolated account.
#[derive(Debug, Clone)]
pub struct IsolatedAccount {
    pub descriptor: AccountDescriptor,
    /// Per-account isolated directory (`CLAUDE_CONFIG_DIR`, Codex shadow dir, `GEMINI_HOME`, etc.).
    pub config_dir: PathBuf,
    /// Shared data directory (used by Codex Shadow Home as `CODEX_SQLITE_HOME`).
    pub shared_dir: Option<PathBuf>,
    /// Extra environment variables to inject into the spawned harness process.
    pub env_set: BTreeMap<String, String>,
    /// Environment variables to explicitly remove before spawning.
    pub env_remove: Vec<String>,
}

impl IsolatedAccount {
    /// Applies this account's exact environment isolation to a `tokio::process::Command`.
    pub fn apply_to_tokio_command(&self, cmd: &mut tokio::process::Command) {
        for key in &self.env_remove {
            cmd.env_remove(key);
        }
        for (k, v) in &self.env_set {
            cmd.env(k, v);
        }
    }

    /// Applies this account's exact environment isolation to a `std::process::Command`.
    pub fn apply_to_std_command(&self, cmd: &mut Command) {
        for key in &self.env_remove {
            cmd.env_remove(key);
        }
        for (k, v) in &self.env_set {
            cmd.env(k, v);
        }
    }

    pub fn to_spec(&self) -> StoredAccountSpec {
        StoredAccountSpec {
            account_id: self.descriptor.account_id.clone(),
            driver: self.descriptor.driver,
            display_name: self.descriptor.display_name.clone(),
            accent_rgba: self.descriptor.accent_rgba,
            config_dir: self.config_dir.clone(),
            shared_dir: self.shared_dir.clone(),
            binary_override: Some(self.descriptor.binary.clone()),
            default_model: self.descriptor.default_model.clone(),
            extra_env: BTreeMap::new(),
        }
    }
}

pub fn accounts_config_path() -> PathBuf {
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("velterm-v2/accounts.json")
}

pub fn isolated_accounts_root() -> PathBuf {
    dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("velterm-v2/accounts")
}

pub fn load_account_specs(path: &Path) -> Vec<StoredAccountSpec> {
    fs::read_to_string(path)
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

pub fn save_account_specs(path: &Path, specs: &[StoredAccountSpec]) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)?;
    }
    let body = serde_json::to_string_pretty(specs)?;
    fs::write(path, body)?;
    Ok(())
}

/// Converts a `StoredAccountSpec` into a live `IsolatedAccount` for `host_id`.
pub fn materialize_spec(host_id: &str, spec: &StoredAccountSpec) -> IsolatedAccount {
    let default_bin = match spec.driver {
        DriverKind::Claude => find_binary("claude").unwrap_or_else(|| "claude".to_owned()),
        DriverKind::Codex => find_binary("codex").unwrap_or_else(|| "codex".to_owned()),
        DriverKind::Acp => find_binary("agy").unwrap_or_else(|| "agy".to_owned()),
        DriverKind::OpenCode => find_binary("opencode").unwrap_or_else(|| "opencode".to_owned()),
    };
    let bin = spec
        .binary_override
        .as_deref()
        .filter(|b| Path::new(b).is_file())
        .map(str::to_owned)
        .unwrap_or(default_bin);

    let mut acct = match spec.driver {
        DriverKind::Claude => build_claude_account(
            host_id,
            &spec.account_id,
            &spec.display_name,
            spec.accent_rgba,
            spec.config_dir.clone(),
            bin,
            Vec::new(),
        ),
        DriverKind::Codex => {
            let shared = spec.shared_dir.clone().unwrap_or_else(|| {
                dirs::home_dir()
                    .unwrap_or_else(|| PathBuf::from("."))
                    .join(".codex")
            });
            build_codex_shadow_account(
                host_id,
                &spec.account_id,
                &spec.display_name,
                spec.accent_rgba,
                shared,
                spec.config_dir.clone(),
                bin,
                Vec::new(),
            )
        }
        DriverKind::Acp => build_acp_agy_account(
            host_id,
            &spec.account_id,
            &spec.display_name,
            spec.accent_rgba,
            spec.config_dir.clone(),
            bin,
            Vec::new(),
        ),
        DriverKind::OpenCode => build_opencode_account(
            host_id,
            &spec.account_id,
            &spec.display_name,
            spec.accent_rgba,
            spec.config_dir.clone(),
            bin,
            Vec::new(),
        ),
    };
    for (k, v) in &spec.extra_env {
        acct.env_set.insert(k.clone(), v.clone());
    }
    acct.descriptor.default_model = spec.default_model.clone();
    acct
}

/// Loads accounts from `~/.config/velterm-v2/accounts.json` (seeding from real local auto-discovery
/// on first run and persisting so user edits stick across restarts).
pub fn load_or_init_accounts(host_id: &str) -> Vec<IsolatedAccount> {
    load_or_init_accounts_at(host_id, &accounts_config_path())
}

pub fn load_or_init_accounts_at(host_id: &str, cfg_path: &Path) -> Vec<IsolatedAccount> {
    if cfg_path.is_file() {
        let specs = load_account_specs(cfg_path);
        if !specs.is_empty() {
            return specs
                .iter()
                .map(|s| materialize_spec(host_id, s))
                .collect();
        }
    }
    let discovered = discover_local_accounts(host_id);
    let specs: Vec<StoredAccountSpec> = discovered.iter().map(IsolatedAccount::to_spec).collect();
    let _ = save_account_specs(cfg_path, &specs);
    discovered
}

/// Creates a brand-new isolated account directory (materializing a Codex Shadow Home when
/// `driver == DriverKind::Codex`), saves it to `cfg_path`, and returns the live `IsolatedAccount`.
pub fn add_isolated_account_at(
    host_id: &str,
    cfg_path: &Path,
    accounts_root: &Path,
    driver: DriverKind,
    display_name: &str,
    custom_dir: Option<PathBuf>,
) -> Result<IsolatedAccount> {
    let trimmed = display_name.trim();
    if trimmed.is_empty() {
        bail!("account display name cannot be empty");
    }
    let slug: String = trimmed
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() {
                c.to_ascii_lowercase()
            } else {
                '-'
            }
        })
        .collect();
    let slug = slug.trim_matches('-').to_owned();
    let base_id = format!("{}-{}", driver.as_str(), if slug.is_empty() { "acct" } else { &slug });

    let mut specs = load_account_specs(cfg_path);
    let mut account_id = base_id.clone();
    let mut suffix = 2usize;
    while specs.iter().any(|s| s.account_id == account_id) {
        account_id = format!("{base_id}-{suffix}");
        suffix += 1;
    }

    let config_dir = custom_dir.unwrap_or_else(|| accounts_root.join(&account_id));
    fs::create_dir_all(&config_dir)
        .with_context(|| format!("create isolated account dir {}", config_dir.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&config_dir, fs::Permissions::from_mode(0o700));
    }

    let shared_dir = if driver == DriverKind::Codex {
        let shared = dirs::home_dir()
            .unwrap_or_else(|| PathBuf::from("."))
            .join(".codex");
        materialize_codex_shadow_home(&shared, &config_dir)?;
        Some(shared)
    } else {
        None
    };

    let accent_rgba = default_accent_for_driver(driver, specs.len());
    let spec = StoredAccountSpec {
        account_id,
        driver,
        display_name: trimmed.to_owned(),
        accent_rgba,
        config_dir,
        shared_dir,
        binary_override: None,
        default_model: None,
        extra_env: BTreeMap::new(),
    };
    let live = materialize_spec(host_id, &spec);
    specs.push(spec);
    save_account_specs(cfg_path, &specs)?;
    Ok(live)
}

pub fn remove_account_at(cfg_path: &Path, account_id: &str) -> Result<bool> {
    let mut specs = load_account_specs(cfg_path);
    let before = specs.len();
    specs.retain(|s| s.account_id != account_id);
    if specs.len() == before {
        return Ok(false);
    }
    save_account_specs(cfg_path, &specs)?;
    Ok(true)
}

pub fn set_account_default_model_at(
    cfg_path: &Path,
    account_id: &str,
    model: Option<String>,
) -> Result<bool> {
    let mut specs = load_account_specs(cfg_path);
    let mut found = false;
    for s in &mut specs {
        if s.account_id == account_id {
            s.default_model = model.clone();
            found = true;
        }
    }
    if found {
        save_account_specs(cfg_path, &specs)?;
    }
    Ok(found)
}

fn default_accent_for_driver(driver: DriverKind, idx: usize) -> u32 {
    const PALETTE: [u32; 6] = [
        0xe87a_35ff,
        0xd4a8_53ff,
        0xb894_ffff,
        0x4ade_80ff,
        0x6cb0_ffff,
        0x5fa8_76ff,
    ];
    match driver {
        DriverKind::Claude => PALETTE[idx % 2],
        DriverKind::Acp => 0xb894_ffff,
        DriverKind::Codex => PALETTE[3 + (idx % 2)],
        DriverKind::OpenCode => 0x5fa8_76ff,
    }
}

/// Materializes a Codex Shadow Home so two Codex accounts share thread history & SQLite WAL
/// while isolating `auth.json` and model caches (`CODEX_HOME=<shadow>`, `CODEX_SQLITE_HOME=<shared>`).
pub fn materialize_codex_shadow_home(shared_home: &Path, shadow_home: &Path) -> Result<()> {
    fs::create_dir_all(shared_home)
        .with_context(|| format!("create codex shared home {}", shared_home.display()))?;
    fs::create_dir_all(shadow_home)
        .with_context(|| format!("create codex shadow home {}", shadow_home.display()))?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::{PermissionsExt, symlink};
        let _ = fs::set_permissions(shadow_home, fs::Permissions::from_mode(0o700));

        for entry in CODEX_SHADOW_SHARED_ENTRIES {
            let src = shared_home.join(entry);
            let dst = shadow_home.join(entry);
            if !src.exists() {
                if !entry.contains('.') {
                    let _ = fs::create_dir_all(&src);
                } else {
                    continue;
                }
            }
            if dst.symlink_metadata().is_err() {
                symlink(&src, &dst).with_context(|| {
                    format!("symlink {} -> {}", src.display(), dst.display())
                })?;
            }
        }

        // Enforce that auth.json in the shadow home is NEVER a symlink back to shared_home.
        let auth_file = shadow_home.join("auth.json");
        if let Ok(meta) = auth_file.symlink_metadata()
            && meta.file_type().is_symlink()
        {
            fs::remove_file(&auth_file)?;
        }
    }

    Ok(())
}

/// Builds an isolated Claude Code account using `CLAUDE_CONFIG_DIR`.
pub fn build_claude_account(
    host_id: &str,
    account_id: &str,
    display_name: &str,
    accent_rgba: u32,
    config_dir: PathBuf,
    binary: String,
    quotas: Vec<QuotaWindow>,
) -> IsolatedAccount {
    let canonical = fs::canonicalize(&config_dir).unwrap_or_else(|_| config_dir.clone());
    let dir_str = config_dir.to_string_lossy().into_owned();
    let mut env_set = BTreeMap::new();
    env_set.insert("CLAUDE_CONFIG_DIR".to_owned(), dir_str.clone());
    env_set.insert("CLAUDE_CODE_ENTRYPOINT".to_owned(), "velterm-v2".to_owned());

    IsolatedAccount {
        descriptor: AccountDescriptor {
            account_id: account_id.to_owned(),
            host_id: host_id.to_owned(),
            driver: DriverKind::Claude,
            binary,
            display_name: display_name.to_owned(),
            accent_rgba,
            continuation_key: format!("claude:home:{}", canonical.display()),
            isolation_label: "CLAUDE_CONFIG_DIR".to_owned(),
            auth_state: AuthState::Checking,
            identity_detail: None,
            config_dir_display: Some(compact_home_path(&dir_str)),
            default_model: None,
            models: Vec::new(),
            quotas,
        },
        config_dir,
        shared_dir: None,
        env_set,
        env_remove: CLAUDE_STRIP_ENV.iter().map(|s| (*s).to_owned()).collect(),
    }
}

/// Builds an isolated Codex Shadow Home account (supports seamless mid-thread switching!).
#[allow(clippy::too_many_arguments)]
pub fn build_codex_shadow_account(
    host_id: &str,
    account_id: &str,
    display_name: &str,
    accent_rgba: u32,
    shared_home: PathBuf,
    shadow_home: PathBuf,
    binary: String,
    quotas: Vec<QuotaWindow>,
) -> IsolatedAccount {
    let canonical_shared = fs::canonicalize(&shared_home).unwrap_or_else(|_| shared_home.clone());
    let shadow_str = shadow_home.to_string_lossy().into_owned();
    let mut env_set = BTreeMap::new();
    env_set.insert("CODEX_HOME".to_owned(), shadow_str.clone());
    env_set.insert(
        "CODEX_SQLITE_HOME".to_owned(),
        shared_home.to_string_lossy().into_owned(),
    );

    IsolatedAccount {
        descriptor: AccountDescriptor {
            account_id: account_id.to_owned(),
            host_id: host_id.to_owned(),
            driver: DriverKind::Codex,
            binary,
            display_name: display_name.to_owned(),
            accent_rgba,
            continuation_key: format!("codex:home:{}", canonical_shared.display()),
            isolation_label: "Shadow Home".to_owned(),
            auth_state: AuthState::Checking,
            identity_detail: None,
            config_dir_display: Some(compact_home_path(&shadow_str)),
            default_model: None,
            models: Vec::new(),
            quotas,
        },
        config_dir: shadow_home,
        shared_dir: Some(shared_home),
        env_set,
        env_remove: vec!["ELECTRON_RUN_AS_NODE".to_owned()],
    }
}

/// Builds an isolated Antigravity (`agy acp`) account using file-backed token storage.
pub fn build_acp_agy_account(
    host_id: &str,
    account_id: &str,
    display_name: &str,
    accent_rgba: u32,
    gemini_home: PathBuf,
    binary: String,
    quotas: Vec<QuotaWindow>,
) -> IsolatedAccount {
    let canonical = fs::canonicalize(&gemini_home).unwrap_or_else(|_| gemini_home.clone());
    let dir_str = gemini_home.to_string_lossy().into_owned();
    let mut env_set = BTreeMap::new();
    env_set.insert("GEMINI_HOME".to_owned(), dir_str.clone());
    env_set.insert("AGY_CLI_FORCE_FILE_TOKEN_STORAGE".to_owned(), "1".to_owned());
    env_set.insert("AGY_ACP_FORCE_FILE_STORAGE".to_owned(), "1".to_owned());
    env_set.insert("AGY_CLI_DISABLE_AUTO_UPDATE".to_owned(), "true".to_owned());

    IsolatedAccount {
        descriptor: AccountDescriptor {
            account_id: account_id.to_owned(),
            host_id: host_id.to_owned(),
            driver: DriverKind::Acp,
            binary,
            display_name: display_name.to_owned(),
            accent_rgba,
            continuation_key: format!("acp:agy:{}", canonical.display()),
            isolation_label: "GEMINI_HOME".to_owned(),
            auth_state: AuthState::Checking,
            identity_detail: None,
            config_dir_display: Some(compact_home_path(&dir_str)),
            default_model: None,
            models: Vec::new(),
            quotas,
        },
        config_dir: gemini_home,
        shared_dir: None,
        env_set,
        env_remove: vec!["GEMINI_API_KEY".to_owned(), "GOOGLE_API_KEY".to_owned()],
    }
}

/// Builds an OpenCode account (`opencode`).
pub fn build_opencode_account(
    host_id: &str,
    account_id: &str,
    display_name: &str,
    accent_rgba: u32,
    config_dir: PathBuf,
    binary: String,
    quotas: Vec<QuotaWindow>,
) -> IsolatedAccount {
    let canonical = fs::canonicalize(&config_dir).unwrap_or_else(|_| config_dir.clone());
    let dir_str = config_dir.to_string_lossy().into_owned();
    let mut env_set = BTreeMap::new();
    // Isolate non-default OpenCode profiles via XDG_CONFIG_HOME / XDG_DATA_HOME
    let default_dir = dirs::home_dir().map(|h| h.join(".opencode"));
    if default_dir.as_ref() != Some(&config_dir) {
        env_set.insert("XDG_CONFIG_HOME".to_owned(), dir_str.clone());
        env_set.insert("XDG_DATA_HOME".to_owned(), dir_str.clone());
    }

    IsolatedAccount {
        descriptor: AccountDescriptor {
            account_id: account_id.to_owned(),
            host_id: host_id.to_owned(),
            driver: DriverKind::OpenCode,
            binary,
            display_name: display_name.to_owned(),
            accent_rgba,
            continuation_key: format!("opencode:{}", canonical.display()),
            isolation_label: "OPENCODE_HOME".to_owned(),
            auth_state: AuthState::Checking,
            identity_detail: None,
            config_dir_display: Some(compact_home_path(&dir_str)),
            default_model: None,
            models: Vec::new(),
            quotas,
        },
        config_dir,
        shared_dir: None,
        env_set,
        env_remove: Vec::new(),
    }
}

fn compact_home_path(raw: &str) -> String {
    if let Some(home) = dirs::home_dir() {
        let hs = home.to_string_lossy();
        if let Some(rest) = raw.strip_prefix(hs.as_ref()) {
            return format!("~{rest}");
        }
    }
    raw.to_owned()
}

/// Resolves an executable binary on `PATH` (or common user bin dirs).
pub fn find_binary(name: &str) -> Option<String> {
    if let Some(paths) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&paths) {
            let cand = dir.join(name);
            if cand.is_file() {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    if let Some(home) = dirs::home_dir() {
        for rel in [".local/bin", ".opencode/bin", ".cargo/bin", ".bun/bin"] {
            let cand = home.join(rel).join(name);
            if cand.is_file() {
                return Some(cand.to_string_lossy().into_owned());
            }
        }
    }
    None
}

/// Auto-discovers real local harness accounts on this machine with ZERO hardcoded fake quotas.
pub fn discover_local_accounts(host_id: &str) -> Vec<IsolatedAccount> {
    let Some(home) = dirs::home_dir() else {
        return Vec::new();
    };
    let mut out = Vec::new();

    if let Some(bin) = find_binary("claude") {
        let default_dir = home.join(".claude");
        if default_dir.is_dir() {
            out.push(build_claude_account(
                host_id,
                "claude-personal",
                "Claude · Primary",
                0xe87a_35ff,
                default_dir,
                bin.clone(),
                Vec::new(),
            ));
        }
        let work_dir = home.join(".claude-work");
        if work_dir.is_dir() {
            out.push(build_claude_account(
                host_id,
                "claude-work",
                "Claude · Work",
                0xd4a8_53ff,
                work_dir,
                bin,
                Vec::new(),
            ));
        }
    }

    if let Some(bin) = find_binary("agy") {
        let gemini_dir = home.join(".gemini");
        out.push(build_acp_agy_account(
            host_id,
            "agy-default",
            "Agy · ACP",
            0xb894_ffff,
            gemini_dir,
            bin,
            Vec::new(),
        ));
    }

    if let Some(bin) = find_binary("codex") {
        let shared = home.join(".codex");
        out.push(build_codex_shadow_account(
            host_id,
            "codex-default",
            "Codex · Primary",
            0x4ade_80ff,
            shared.clone(),
            shared.clone(),
            bin.clone(),
            Vec::new(),
        ));
        let shadow_work = home.join(".codex-work");
        if shadow_work.is_dir() {
            out.push(build_codex_shadow_account(
                host_id,
                "codex-work",
                "Codex · Work",
                0x6cb0_ffff,
                shared,
                shadow_work,
                bin,
                Vec::new(),
            ));
        }
    }

    if let Some(bin) = find_binary("opencode") {
        out.push(build_opencode_account(
            host_id,
            "opencode-default",
            "OpenCode · Local",
            0x5fa8_76ff,
            home.join(".opencode"),
            bin,
            Vec::new(),
        ));
    }

    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn codex_shadow_home_symlinks_shared_dirs_and_keeps_auth_private() {
        let base = std::env::temp_dir().join(format!("velterm-shadow-test-{}", crate::next_id("t")));
        let shared = base.join("shared");
        let shadow = base.join("shadow");
        fs::create_dir_all(shared.join("sessions")).unwrap();
        fs::write(shared.join("auth.json"), r#"{"token":"shared"}"#).unwrap();

        materialize_codex_shadow_home(&shared, &shadow).unwrap();

        assert!(shadow.join("sessions").symlink_metadata().unwrap().file_type().is_symlink());
        assert!(!shadow.join("auth.json").exists());

        let a1 = build_codex_shadow_account(
            "local",
            "codex-1",
            "Codex 1",
            0x4ade_80ff,
            shared.clone(),
            shadow,
            "codex".to_owned(),
            vec![],
        );
        let a2 = build_codex_shadow_account(
            "local",
            "codex-2",
            "Codex 2",
            0x6cb0_ffff,
            shared,
            base.join("shadow2"),
            "codex".to_owned(),
            vec![],
        );
        assert_eq!(a1.descriptor.continuation_key, a2.descriptor.continuation_key);
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn account_registry_persists_crud_and_creates_isolated_dirs() {
        let base = std::env::temp_dir().join(format!("velterm-acct-crud-{}", crate::next_id("t")));
        let cfg = base.join("accounts.json");
        let root = base.join("profiles");

        let a1 = add_isolated_account_at(
            "local",
            &cfg,
            &root,
            DriverKind::Claude,
            "Client Alpha",
            None,
        )
        .unwrap();
        assert_eq!(a1.descriptor.account_id, "claude-client-alpha");
        assert!(a1.config_dir.is_dir());

        let a2 = add_isolated_account_at(
            "local",
            &cfg,
            &root,
            DriverKind::Claude,
            "Client Alpha",
            None,
        )
        .unwrap();
        assert_eq!(a2.descriptor.account_id, "claude-client-alpha-2");

        let loaded = load_or_init_accounts_at("local", &cfg);
        assert_eq!(loaded.len(), 2);

        assert!(remove_account_at(&cfg, "claude-client-alpha").unwrap());
        let after = load_or_init_accounts_at("local", &cfg);
        assert_eq!(after.len(), 1);
        assert_eq!(after[0].descriptor.account_id, "claude-client-alpha-2");

        let _ = fs::remove_dir_all(&base);
    }
}
