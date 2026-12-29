//! Self-signed NIST P-256 ECDSA identity + bilateral SPKI-pinned TLS 1.3 mTLS configs
//! (100% compatible with rustls on Linux/macOS and native Swift `NWProtocolTLS` on iOS).

use anyhow::{Context, Result};
use p256::ecdsa::SigningKey;
use p256::pkcs8::DecodePrivateKey;
use rcgen::{CertificateParams, KeyPair, PKCS_ECDSA_P256_SHA256};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName, UnixTime};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{ClientConfig, DigitallySignedStruct, DistinguishedName, ServerConfig, SignatureScheme};
use std::collections::HashSet;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use velterm_core::mesh::NodeId;

pub struct DeviceIdentity {
    pub node_id: NodeId,
    pub cert_der: CertificateDer<'static>,
    pub key_der_bytes: Vec<u8>,
}

impl DeviceIdentity {
    /// Loads or generates a persistent NIST P-256 ECDSA certificate + key inside `dir`.
    pub fn load_or_generate(dir: &Path, common_name: &str) -> Result<Self> {
        fs::create_dir_all(dir)?;
        let cert_path = dir.join("identity.der");
        let key_path = dir.join("identity.key.der");

        if cert_path.is_file() && key_path.is_file() {
            let cert_bytes = fs::read(&cert_path)?;
            let key_bytes = fs::read(&key_path)?;
            let node_id = NodeId::from_cert_der(&cert_bytes).map_err(anyhow::Error::msg)?;
            return Ok(Self {
                node_id,
                cert_der: CertificateDer::from(cert_bytes),
                key_der_bytes: key_bytes,
            });
        }

        let key_pair = KeyPair::generate_for(&PKCS_ECDSA_P256_SHA256)
            .context("generate P-256 ECDSA key pair")?;
        let mut params = CertificateParams::new(vec![common_name.to_owned()])?;
        params.distinguished_name.push(rcgen::DnType::CommonName, common_name);
        let cert = params.self_signed(&key_pair)?;
        let cert_bytes = cert.der().to_vec();
        let key_bytes = key_pair.serialize_der();

        fs::write(&cert_path, &cert_bytes)?;
        fs::write(&key_path, &key_bytes)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = fs::set_permissions(&key_path, fs::Permissions::from_mode(0o600));
        }

        let node_id = NodeId::from_cert_der(&cert_bytes).map_err(anyhow::Error::msg)?;
        Ok(Self {
            node_id,
            cert_der: CertificateDer::from(cert_bytes),
            key_der_bytes: key_bytes,
        })
    }

    pub fn private_key(&self) -> Result<PrivateKeyDer<'static>> {
        PrivateKeyDer::try_from(self.key_der_bytes.clone())
            .map_err(|e| anyhow::anyhow!("invalid private key DER: {e}"))
    }

    /// Returns the P-256 ECDSA signing key for Tier 1 `velterm-peer` challenge authentication.
    pub fn signing_key(&self) -> Result<SigningKey> {
        SigningKey::from_pkcs8_der(&self.key_der_bytes)
            .map_err(|e| anyhow::anyhow!("parse P-256 PKCS#8 signing key: {e}"))
    }

    /// Returns the uncompressed SEC1 public key hex matching `NodeId::from_p256_verifying_key`.
    pub fn pubkey_sec1_hex(&self) -> Result<String> {
        let sk = self.signing_key()?;
        let vk = sk.verifying_key();
        Ok(velterm_core::mesh::encode_hex(
            vk.to_encoded_point(false).as_bytes(),
        ))
    }
}

#[allow(deprecated)]
fn crypto_provider() -> rustls::crypto::CryptoProvider {
    rustls::crypto::ring::default_provider()
}

#[derive(Debug)]
struct PinnedSpkiVerifier {
    allowed: HashSet<NodeId>,
}

impl PinnedSpkiVerifier {
    fn check(&self, cert: &CertificateDer<'_>) -> Result<(), rustls::Error> {
        let nid = NodeId::from_cert_der(cert.as_ref())
            .map_err(|_| rustls::Error::InvalidCertificate(rustls::CertificateError::BadEncoding))?;
        if self.allowed.is_empty() || self.allowed.contains(&nid) {
            Ok(())
        } else {
            Err(rustls::Error::InvalidCertificate(
                rustls::CertificateError::ApplicationVerificationFailure,
            ))
        }
    }
}

impl ServerCertVerifier for PinnedSpkiVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &crypto_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &crypto_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        crypto_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

impl ClientCertVerifier for PinnedSpkiVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, rustls::Error> {
        self.check(end_entity)?;
        Ok(ClientCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls12_signature(
            message,
            cert,
            dss,
            &crypto_provider().signature_verification_algorithms,
        )
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        rustls::crypto::verify_tls13_signature(
            message,
            cert,
            dss,
            &crypto_provider().signature_verification_algorithms,
        )
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        crypto_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Builds a TLS 1.3 mTLS `ServerConfig` enforcing bilateral SPKI pinning.
pub fn build_server_config(
    identity: &DeviceIdentity,
    pinned_clients: HashSet<NodeId>,
) -> Result<Arc<ServerConfig>> {
    let provider = Arc::new(crypto_provider());
    let verifier = Arc::new(PinnedSpkiVerifier {
        allowed: pinned_clients,
    });
    let cfg = ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert_der.clone()], identity.private_key()?)?;
    Ok(Arc::new(cfg))
}

/// Builds a TLS 1.3 mTLS `ClientConfig` pinning a specific remote host's SPKI `NodeId`.
pub fn build_client_config(
    identity: &DeviceIdentity,
    expected_host: NodeId,
) -> Result<Arc<ClientConfig>> {
    let provider = Arc::new(crypto_provider());
    let mut allowed = HashSet::new();
    allowed.insert(expected_host);
    let verifier = Arc::new(PinnedSpkiVerifier { allowed });
    let cfg = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13])?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.cert_der.clone()], identity.private_key()?)?;
    Ok(Arc::new(cfg))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generates_and_reloads_p256_identity_deterministically() {
        let dir = std::env::temp_dir().join(format!(
            "velterm-tls-test-{}",
            velterm_harness::next_id("id")
        ));
        let id1 = DeviceIdentity::load_or_generate(&dir, "velterm-test").unwrap();
        let id2 = DeviceIdentity::load_or_generate(&dir, "velterm-test").unwrap();
        assert_eq!(id1.node_id, id2.node_id);
        let _ = build_client_config(&id1, id2.node_id).unwrap();
        let _ = fs::remove_dir_all(&dir);
    }
}
