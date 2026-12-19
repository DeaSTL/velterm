//! Dual-Gate TLS 1.3 mTLS verifiers (pinned Ed25519 SPKI `NodeId` verification) plus a
//! `WsByteStream` (`AsyncRead + AsyncWrite`) adapter so the exact same `tokio-rustls` mTLS 1.3
//! session runs over both direct `TcpStream` and Tier 2 blind WebSocket relay pipes.

use crate::mesh::identity::NodeIdentity;
use crate::mesh::trust::TrustStore;
use anyhow::Result;
use futures_util::{SinkExt, StreamExt};
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::crypto::{CryptoProvider, verify_tls12_signature, verify_tls13_signature};
use rustls::server::danger::{ClientCertVerified, ClientCertVerifier};
use rustls::{
    CertificateError, ClientConfig, DigitallySignedStruct, DistinguishedName, Error as TlsError,
    ServerConfig, SignatureScheme,
};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};
use std::pin::Pin;
use std::sync::{Arc, OnceLock};
use std::task::{Context, Poll};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf};
use tokio_rustls::{TlsAcceptor, TlsConnector};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use velterm_core::mesh::NodeId;

pub const MESH_ALPN: &[u8] = b"velterm-mesh/1";

#[allow(deprecated)]
pub fn ensure_crypto_provider() {
    static INIT: OnceLock<()> = OnceLock::new();
    INIT.get_or_init(|| {
        let _ = rustls::crypto::ring::default_provider().install_default();
    });
}

#[allow(deprecated)]
fn provider() -> Arc<CryptoProvider> {
    ensure_crypto_provider();
    Arc::new(rustls::crypto::ring::default_provider())
}

/// Server-side mTLS verifier: accepts a client certificate ONLY if its SPKI SHA-256 `NodeId`
/// is currently pinned in [`TrustStore`].
#[derive(Debug)]
struct PinnedClientVerifier {
    trust: Arc<TrustStore>,
    crypto: Arc<CryptoProvider>,
}

impl std::fmt::Debug for TrustStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("TrustStore(..)")
    }
}

impl ClientCertVerifier for PinnedClientVerifier {
    fn root_hint_subjects(&self) -> &[DistinguishedName] {
        &[]
    }

    fn verify_client_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _now: UnixTime,
    ) -> Result<ClientCertVerified, TlsError> {
        let peer_id = NodeId::from_cert_der(end_entity.as_ref())
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
        if self.trust.is_trusted(&peer_id) {
            Ok(ClientCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(CertificateError::UnknownIssuer))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.crypto.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.crypto.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.crypto.signature_verification_algorithms.supported_schemes()
    }

    fn client_auth_mandatory(&self) -> bool {
        true
    }
}

/// Client-side mTLS verifier: accepts a server certificate ONLY if its SPKI SHA-256 `NodeId`
/// equals `expected_node_id`.
#[derive(Debug)]
struct PinnedServerVerifier {
    expected: NodeId,
    crypto: Arc<CryptoProvider>,
}

impl ServerCertVerifier for PinnedServerVerifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        _intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, TlsError> {
        let actual = NodeId::from_cert_der(end_entity.as_ref())
            .map_err(|_| TlsError::InvalidCertificate(CertificateError::BadEncoding))?;
        if actual == self.expected {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(TlsError::InvalidCertificate(CertificateError::NotValidForName))
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls12_signature(message, cert, dss, &self.crypto.signature_verification_algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, TlsError> {
        verify_tls13_signature(message, cert, dss, &self.crypto.signature_verification_algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.crypto.signature_verification_algorithms.supported_schemes()
    }
}

pub fn build_tls_acceptor(identity: &NodeIdentity, trust: Arc<TrustStore>) -> Result<TlsAcceptor> {
    let crypto = provider();
    let verifier = Arc::new(PinnedClientVerifier {
        trust,
        crypto: Arc::clone(&crypto),
    });
    let mut cfg = ServerConfig::builder_with_provider(crypto)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| anyhow::anyhow!("tls server versions: {e}"))?
        .with_client_cert_verifier(verifier)
        .with_single_cert(vec![identity.cert_der.clone()], identity.private_key_der())
        .map_err(|e| anyhow::anyhow!("tls server cert: {e}"))?;
    cfg.alpn_protocols = vec![MESH_ALPN.to_vec()];
    Ok(TlsAcceptor::from(Arc::new(cfg)))
}

pub fn build_tls_connector(identity: &NodeIdentity, expected_peer: NodeId) -> Result<TlsConnector> {
    let crypto = provider();
    let verifier = Arc::new(PinnedServerVerifier {
        expected: expected_peer,
        crypto: Arc::clone(&crypto),
    });
    let mut cfg = ClientConfig::builder_with_provider(crypto)
        .with_protocol_versions(&[&rustls::version::TLS13])
        .map_err(|e| anyhow::anyhow!("tls client versions: {e}"))?
        .dangerous()
        .with_custom_certificate_verifier(verifier)
        .with_client_auth_cert(vec![identity.cert_der.clone()], identity.private_key_der())
        .map_err(|e| anyhow::anyhow!("tls client cert: {e}"))?;
    cfg.alpn_protocols = vec![MESH_ALPN.to_vec()];
    Ok(TlsConnector::from(Arc::new(cfg)))
}

pub fn peer_node_id_from_server_conn(conn: &rustls::ServerConnection) -> Option<NodeId> {
    let certs = conn.peer_certificates()?;
    let leaf = certs.first()?;
    NodeId::from_cert_der(leaf.as_ref()).ok()
}

pub fn mesh_server_name() -> ServerName<'static> {
    ServerName::try_from("velterm.local")
        .unwrap_or_else(|_| ServerName::IpAddress(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST).into()))
}

/// Adapts any `tokio-tungstenite` WebSocket stream into a plain `AsyncRead + AsyncWrite` byte
/// pipe (bridged via an in-memory `DuplexStream` pump) so `tokio-rustls` runs E2E mTLS 1.3
/// directly inside Tier 2 blind WebSocket relay pipes.
pub struct WsByteStream {
    inner: DuplexStream,
    pump: tokio::task::JoinHandle<()>,
}

impl WsByteStream {
    pub fn from_ws<S>(ws: tokio_tungstenite::WebSocketStream<S>) -> Self
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let (client_end, mut bridge_end) = tokio::io::duplex(256 * 1024);
        let pump = tokio::spawn(async move {
            let (mut ws_tx, mut ws_rx) = ws.split();
            let (mut br_rx, mut br_tx) = tokio::io::split(&mut bridge_end);

            let ws_to_duplex = async {
                use tokio::io::AsyncWriteExt;
                while let Some(Ok(msg)) = ws_rx.next().await {
                    match msg {
                        WsMsg::Binary(b) => {
                            if br_tx.write_all(&b).await.is_err() {
                                break;
                            }
                        }
                        WsMsg::Close(_) => break,
                        _ => {}
                    }
                }
                let _ = br_tx.shutdown().await;
            };

            let duplex_to_ws = async {
                use tokio::io::AsyncReadExt;
                let mut buf = vec![0u8; 32 * 1024];
                loop {
                    match br_rx.read(&mut buf).await {
                        Ok(0) | Err(_) => {
                            let _ = ws_tx.send(WsMsg::Close(None)).await;
                            break;
                        }
                        Ok(n) => {
                            if ws_tx.send(WsMsg::Binary(buf[..n].to_vec().into())).await.is_err() {
                                break;
                            }
                        }
                    }
                }
            };

            tokio::select! {
                () = ws_to_duplex => {}
                () = duplex_to_ws => {}
            }
        });
        Self {
            inner: client_end,
            pump,
        }
    }
}

impl Drop for WsByteStream {
    fn drop(&mut self) {
        self.pump.abort();
    }
}

impl AsyncRead for WsByteStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl AsyncWrite for WsByteStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.inner).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(cx)
    }
}

/// Unified stream returned by the mesh dialer: either direct TCP mTLS or Tier 2 Relay mTLS.
pub enum MeshStream {
    Direct(tokio_rustls::client::TlsStream<tokio::net::TcpStream>),
    Relayed(tokio_rustls::client::TlsStream<WsByteStream>),
}

impl MeshStream {
    pub const fn is_relayed(&self) -> bool {
        matches!(self, Self::Relayed(_))
    }
}

impl AsyncRead for MeshStream {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_read(cx, buf),
            Self::Relayed(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for MeshStream {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_write(cx, buf),
            Self::Relayed(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_flush(cx),
            Self::Relayed(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        match &mut *self {
            Self::Direct(s) => Pin::new(s).poll_shutdown(cx),
            Self::Relayed(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use velterm_core::mesh::{PeerEntry, PeerRole};

    #[tokio::test]
    async fn mtls_accepts_pinned_peer_and_rejects_untrusted_peer() {
        let id_server = NodeIdentity::generate_ephemeral("server").unwrap();
        let id_trusted = NodeIdentity::generate_ephemeral("trusted").unwrap();
        let id_rogue = NodeIdentity::generate_ephemeral("rogue").unwrap();

        let trust = Arc::new(TrustStore::in_memory());
        trust
            .upsert_trusted(PeerEntry {
                name: "trusted".into(),
                node_id: id_trusted.node_id,
                role: PeerRole::Peer,
                endpoints: Vec::new(),
                color: None,
                trusted_at: None,
            })
            .unwrap();

        let acceptor = build_tls_acceptor(&id_server, Arc::clone(&trust)).unwrap();

        // Trusted peer succeeds.
        let (a, b) = tokio::io::duplex(64 * 1024);
        let conn_ok = build_tls_connector(&id_trusted, id_server.node_id).unwrap();
        let acc1 = acceptor.clone();
        let srv = tokio::spawn(async move {
            let mut s = acc1.accept(a).await.unwrap();
            let got_id = peer_node_id_from_server_conn(s.get_ref().1).unwrap();
            assert_eq!(got_id, id_trusted.node_id);
            let mut buf = [0u8; 5];
            s.read_exact(&mut buf).await.unwrap();
            assert_eq!(&buf, b"hello");
            s.write_all(b"world").await.unwrap();
            s.flush().await.unwrap();
        });
        let mut cli = conn_ok.connect(mesh_server_name(), b).await.unwrap();
        cli.write_all(b"hello").await.unwrap();
        cli.flush().await.unwrap();
        let mut reply = [0u8; 5];
        cli.read_exact(&mut reply).await.unwrap();
        assert_eq!(&reply, b"world");
        srv.await.unwrap();

        // Rogue untrusted peer is rejected during TLS handshake!
        let (a2, b2) = tokio::io::duplex(64 * 1024);
        let conn_rogue = build_tls_connector(&id_rogue, id_server.node_id).unwrap();
        let acc2 = acceptor.clone();
        let srv2 = tokio::spawn(async move { acc2.accept(a2).await.is_err() });
        let cli2 = conn_rogue.connect(mesh_server_name(), b2).await;
        // In TLS 1.3 client may finish before reading server's post-handshake alert; reading fails.
        let client_failed = match cli2 {
            Err(_) => true,
            Ok(mut s) => {
                let mut tmp = [0u8; 1];
                s.read(&mut tmp).await.is_err()
            }
        };
        assert!(srv2.await.unwrap(), "server must reject untrusted cert");
        assert!(client_failed, "untrusted client must not read data");
    }
}
