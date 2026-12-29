//! End-to-End Encrypted Account Vault sealed under `ClusterKey` (ChaCha20-Poly1305 + BLAKE3 KDF).
//!
//! Enables seamless cross-device account syncing across hosts & clients while keeping `velterm-peer`
//! completely zero-trust (it only ever sees opaque ciphertext keyed by `vault_blob_id()`).

use anyhow::{Result, bail};
use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::fs;
use std::path::Path;
use velterm_core::mesh::{ClusterKey, encode_hex};
use velterm_harness::DriverKind;
use velterm_harness::accounts::{
    StoredAccountSpec, add_isolated_account_at, load_account_specs,
};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VaultAccountProfile {
    pub account_id: String,
    pub driver: DriverKind,
    pub display_name: String,
    pub accent_rgba: u32,
    pub default_model: Option<String>,
    /// Portable secret references (e.g. `op://vault/item/field`) or encrypted env vars.
    #[serde(default)]
    pub env_secrets: BTreeMap<String, String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AccountVault {
    pub revision: u64,
    pub updated_at: u64,
    pub profiles: Vec<VaultAccountProfile>,
}

/// Loads or generates the persistent 256-bit `ClusterKey` stored at `<state_dir>/cluster.key` (0600).
pub fn load_or_generate_cluster_key(state_dir: &Path) -> Result<ClusterKey> {
    fs::create_dir_all(state_dir)?;
    let path = state_dir.join("cluster.key");
    if path.is_file() {
        let hex = fs::read_to_string(&path)?;
        return ClusterKey::from_hex(&hex).map_err(anyhow::Error::msg);
    }
    let key = ClusterKey::generate();
    fs::write(&path, format!("{}\n", key.to_hex()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(&path, fs::Permissions::from_mode(0o600));
    }
    Ok(key)
}

/// Builds an `AccountVault` snapshot from persisted local account specifications.
pub fn build_vault_from_specs(specs: &[StoredAccountSpec], revision: u64) -> AccountVault {
    AccountVault {
        revision,
        updated_at: velterm_core::model::now_secs(),
        profiles: specs
            .iter()
            .map(|s| VaultAccountProfile {
                account_id: s.account_id.clone(),
                driver: s.driver,
                display_name: s.display_name.clone(),
                accent_rgba: s.accent_rgba,
                default_model: s.default_model.clone(),
                env_secrets: s.extra_env.clone(),
            })
            .collect(),
    }
}

/// Merges any missing accounts from a decrypted `AccountVault` into the local host's account
/// registry, materializing fresh isolated directories (and Codex Shadow Homes) as needed.
pub fn merge_vault_into_registry(
    vault: &AccountVault,
    host_id: &str,
    cfg_path: &Path,
    accounts_root: &Path,
) -> Result<usize> {
    let existing = load_account_specs(cfg_path);
    let mut added = 0usize;
    for prof in &vault.profiles {
        let already = existing.iter().any(|e| {
            e.account_id == prof.account_id
                || (e.driver == prof.driver && e.display_name == prof.display_name)
        });
        if !already {
            add_isolated_account_at(
                host_id,
                cfg_path,
                accounts_root,
                prof.driver,
                &prof.display_name,
                None,
            )?;
            added += 1;
        }
    }
    Ok(added)
}

/// Opaque storage key for the encrypted vault blob on `velterm-peer` (never reveals `ClusterKey`).
pub fn vault_blob_id(cluster_key: &ClusterKey) -> String {
    let key = blake3::derive_key("velterm account vault blob id v1", cluster_key.as_bytes());
    encode_hex(&key)
}

fn vault_aead_key(cluster_key: &ClusterKey) -> [u8; 32] {
    blake3::derive_key("velterm account vault aead v1", cluster_key.as_bytes())
}

impl AccountVault {
    /// Encrypts the vault under `cluster_key` with AAD bound to `vault_blob_id`.
    /// Returns base64url(12B nonce || ciphertext || 16B Poly1305 tag).
    pub fn seal_b64(&self, cluster_key: &ClusterKey) -> Result<String> {
        let plaintext = serde_json::to_vec(self)?;
        let key = vault_aead_key(cluster_key);
        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|e| anyhow::anyhow!("vault aead init: {e}"))?;
        let mut nonce_bytes = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let aad = vault_blob_id(cluster_key);
        let ct = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: &plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|e| anyhow::anyhow!("vault seal failed: {e}"))?;
        let mut raw = Vec::with_capacity(12 + ct.len());
        raw.extend_from_slice(&nonce_bytes);
        raw.extend_from_slice(&ct);
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(raw))
    }

    /// Decrypts a vault blob sealed with [`Self::seal_b64`].
    pub fn open_b64(sealed_b64: &str, cluster_key: &ClusterKey) -> Result<Self> {
        let raw = base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(sealed_b64.trim())?;
        if raw.len() < 12 + 16 {
            bail!("vault ciphertext too short");
        }
        let (nonce_bytes, ct) = raw.split_at(12);
        let key = vault_aead_key(cluster_key);
        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|e| anyhow::anyhow!("vault aead init: {e}"))?;
        let aad = vault_blob_id(cluster_key);
        let pt = cipher
            .decrypt(
                Nonce::from_slice(nonce_bytes),
                Payload {
                    msg: ct,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| anyhow::anyhow!("vault decryption failed (wrong cluster key or tampered)"))?;
        Ok(serde_json::from_slice(&pt)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn account_vault_seals_and_opens_under_cluster_key_only() {
        let k1 = ClusterKey::generate();
        let k2 = ClusterKey::generate();
        let mut env = BTreeMap::new();
        env.insert("ANTHROPIC_API_KEY".to_owned(), "op://Work/Claude/api".to_owned());
        let vault = AccountVault {
            revision: 3,
            updated_at: 1_798_000_000,
            profiles: vec![VaultAccountProfile {
                account_id: "claude-work".to_owned(),
                driver: DriverKind::Claude,
                display_name: "Claude · Work".to_owned(),
                accent_rgba: 0xe87a_35ff,
                default_model: Some("claude-sonnet-4-6".to_owned()),
                env_secrets: env,
            }],
        };

        let sealed = vault.seal_b64(&k1).unwrap();
        let opened = AccountVault::open_b64(&sealed, &k1).unwrap();
        assert_eq!(opened, vault);
        assert!(AccountVault::open_b64(&sealed, &k2).is_err());
    }

    #[test]
    fn persistent_cluster_key_and_vault_merge_work() {
        let dir = std::env::temp_dir().join(format!(
            "velterm-vault-merge-{}",
            velterm_harness::next_id("v")
        ));
        let k1 = load_or_generate_cluster_key(&dir).unwrap();
        let k2 = load_or_generate_cluster_key(&dir).unwrap();
        assert_eq!(k1.to_hex(), k2.to_hex());

        let vault = AccountVault {
            revision: 1,
            updated_at: 1,
            profiles: vec![VaultAccountProfile {
                account_id: "claude-team".to_owned(),
                driver: DriverKind::Claude,
                display_name: "Team Claude".to_owned(),
                accent_rgba: 0xe87a_35ff,
                default_model: None,
                env_secrets: BTreeMap::new(),
            }],
        };
        let cfg = dir.join("accounts.json");
        let root = dir.join("profiles");
        assert_eq!(merge_vault_into_registry(&vault, "local", &cfg, &root).unwrap(), 1);
        // Second merge is idempotent
        assert_eq!(merge_vault_into_registry(&vault, "local", &cfg, &root).unwrap(), 0);
        let _ = fs::remove_dir_all(&dir);
    }
}
