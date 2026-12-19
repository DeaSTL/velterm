//! Persistent NIST P-256 Node identity (X.509 self-signed cert + ECDSA signing key) and
//! client-side `ClusterKey` storage (`~/.config/velterm/{node.key,cluster.key}`).
//!
//! Using NIST P-256 guarantees native TLS 1.3 mTLS and CryptoKit/Security.framework
//! compatibility on iOS (`NWProtocolTLS` + `SecIdentity`) as well as Linux/macOS (`rustls`).

use anyhow::{Context, Result};
use p256::ecdsa::SigningKey;
use p256::pkcs8::{DecodePrivateKey, EncodePrivateKey};
use rcgen::{CertificateParams, DistinguishedName, DnType, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls_pki_types::{CertificateDer, PrivateKeyDer, PrivatePkcs8KeyDer};
use std::path::{Path, PathBuf};
use velterm_core::mesh::{ClusterKey, NodeId, encode_hex};

/// Cryptographic identity of this **Node**: a single NIST P-256 keypair used both for X.509 mTLS
/// certificates and for signing Tier 1 endpoint records / Relay auth challenges.
#[derive(Clone)]
pub struct NodeIdentity {
    pub node_id: NodeId,
    pub signing_key: SigningKey,
    pub cert_der: CertificateDer<'static>,
    pub key_pkcs8_der: Vec<u8>,
}

impl NodeIdentity {
    /// Loads the NIST P-256 PKCS#8 private key from `key_path`, generating and saving one (mode 0600)
    /// if absent, and builds its self-signed X.509 certificate.
    pub fn load_or_generate(key_path: &Path, node_name: &str) -> Result<Self> {
        let signing_key = if key_path.exists() {
            let der = std::fs::read(key_path)
                .with_context(|| format!("failed to read node key at {}", key_path.display()))?;
            SigningKey::from_pkcs8_der(&der).map_err(|e| {
                anyhow::anyhow!("invalid P-256 PKCS#8 key in {}: {e}", key_path.display())
            })?
        } else {
            let sk = SigningKey::random(&mut rand::rngs::OsRng);
            let doc = sk
                .to_pkcs8_der()
                .map_err(|e| anyhow::anyhow!("encode P-256 PKCS#8: {e}"))?;
            write_private_file(key_path, doc.as_bytes())?;
            sk
        };
        Self::from_signing_key(signing_key, node_name)
    }

    /// Generates an ephemeral in-memory identity (for tests).
    pub fn generate_ephemeral(node_name: &str) -> Result<Self> {
        let sk = SigningKey::random(&mut rand::rngs::OsRng);
        Self::from_signing_key(sk, node_name)
    }

    pub fn from_signing_key(signing_key: SigningKey, node_name: &str) -> Result<Self> {
        let pkcs8_doc = signing_key
            .to_pkcs8_der()
            .map_err(|e| anyhow::anyhow!("encode P-256 PKCS#8: {e}"))?;
        let key_pkcs8_der = pkcs8_doc.as_bytes().to_vec();

        let key_pair = KeyPair::from_der_and_sign_algo(
            &PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(key_pkcs8_der.clone())),
            &PKCS_ECDSA_P256_SHA256,
        )
        .map_err(|e| anyhow::anyhow!("rcgen KeyPair from P-256 PKCS#8: {e}"))?;

        let mut params = CertificateParams::new(vec!["velterm.local".to_owned()])
            .map_err(|e| anyhow::anyhow!("rcgen params: {e}"))?;
        let mut dn = DistinguishedName::new();
        dn.push(DnType::CommonName, node_name);
        params.distinguished_name = dn;
        params.is_ca = rcgen::IsCa::NoCa;

        let cert = params
            .self_signed(&key_pair)
            .map_err(|e| anyhow::anyhow!("rcgen self_signed: {e}"))?;
        let cert_der = cert.der().clone();

        let node_id = NodeId::from_cert_der(cert_der.as_ref())
            .map_err(|e| anyhow::anyhow!("compute NodeId from generated cert: {e}"))?;
        let expected_from_vk = NodeId::from_p256_verifying_key(signing_key.verifying_key());
        debug_assert_eq!(node_id, expected_from_vk);

        Ok(Self {
            node_id,
            signing_key,
            cert_der,
            key_pkcs8_der,
        })
    }

    pub fn pubkey_hex(&self) -> String {
        encode_hex(self.signing_key.verifying_key().to_encoded_point(false).as_bytes())
    }

    pub fn private_key_der(&self) -> PrivateKeyDer<'static> {
        PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(self.key_pkcs8_der.clone()))
    }
}

pub fn default_config_dir() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("velterm"))
        .unwrap_or_else(velterm_core::store::uid_tmp_dir)
}

pub fn node_key_path() -> PathBuf {
    default_config_dir().join("node.key")
}

pub fn cluster_key_path() -> PathBuf {
    default_config_dir().join("cluster.key")
}

pub fn load_or_generate_cluster_key(path: &Path) -> Result<ClusterKey> {
    if path.exists() {
        let txt = std::fs::read_to_string(path)
            .with_context(|| format!("failed to read cluster key at {}", path.display()))?;
        ClusterKey::from_hex(txt.trim())
            .map_err(|e| anyhow::anyhow!("invalid cluster key in {}: {e}", path.display()))
    } else {
        let key = ClusterKey::generate();
        save_cluster_key(path, &key)?;
        Ok(key)
    }
}

pub fn save_cluster_key(path: &Path, key: &ClusterKey) -> Result<()> {
    write_private_file(path, format!("{}\n", key.to_hex()).as_bytes())
}

fn write_private_file(path: &Path, bytes: &[u8]) -> Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)
            .with_context(|| format!("create dir {}", parent.display()))?;
    }
    let tmp = path.with_extension("tmp");
    std::fs::write(&tmp, bytes).with_context(|| format!("write {}", tmp.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
        .with_context(|| format!("rename {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cert_der_node_id_matches_p256_verifying_key() {
        let id = NodeIdentity::generate_ephemeral("linux-dev").unwrap();
        let from_cert = NodeId::from_cert_der(id.cert_der.as_ref()).unwrap();
        let from_vk = NodeId::from_p256_verifying_key(id.signing_key.verifying_key());
        assert_eq!(id.node_id, from_cert);
        assert_eq!(from_cert, from_vk);
    }

    #[test]
    fn identity_and_cluster_key_persist_cleanly() {
        let dir = std::env::temp_dir().join(format!(
            "velterm-mesh-id-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        let key_path = dir.join("node.key");
        let ck_path = dir.join("cluster.key");

        let id1 = NodeIdentity::load_or_generate(&key_path, "box-a").unwrap();
        let id2 = NodeIdentity::load_or_generate(&key_path, "box-a").unwrap();
        assert_eq!(id1.node_id, id2.node_id);

        let ck1 = load_or_generate_cluster_key(&ck_path).unwrap();
        let ck2 = load_or_generate_cluster_key(&ck_path).unwrap();
        assert_eq!(ck1, ck2);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
