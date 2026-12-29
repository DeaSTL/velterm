//! Async TLS 1.3 mTLS client & persistent bidirectional session for standalone `velterm-hostd`
//! daemons (works identically over direct TCP sockets OR `velterm-peer` blind relay pipes).

use crate::tls::{DeviceIdentity, build_client_config};
use crate::{HostRequest, HostResponse};
use anyhow::{Context, Result, bail};
use rustls::pki_types::ServerName;
use std::str::FromStr;
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;
use tokio::sync::mpsc;
use tokio_rustls::TlsConnector;
use velterm_core::mesh::NodeId;

const MAX_RESPONSE_LINE_BYTES: usize = 2 * 1024 * 1024;

pub struct HostClient<S = TcpStream> {
    reader: BufReader<tokio::io::ReadHalf<tokio_rustls::client::TlsStream<S>>>,
    writer: tokio::io::WriteHalf<tokio_rustls::client::TlsStream<S>>,
}

impl HostClient<TcpStream> {
    /// Connects directly to `endpoint` (`host:port`) over TLS 1.3 mTLS pinned to `expected_node_id`.
    pub async fn connect(
        endpoint: &str,
        expected_node_id: &str,
        identity: &DeviceIdentity,
        timeout: Duration,
    ) -> Result<Self> {
        let tcp = tokio::time::timeout(timeout, TcpStream::connect(endpoint))
            .await
            .context("timed out connecting TCP to velterm-hostd")?
            .with_context(|| format!("connect TCP to {endpoint}"))?;
        let _ = tcp.set_nodelay(true);
        Self::connect_over_io(tcp, expected_node_id, identity, timeout).await
    }
}

impl<S: AsyncRead + AsyncWrite + Unpin + Send + 'static> HostClient<S> {
    /// Performs a bilateral P-256 SPKI-pinned TLS 1.3 mTLS handshake over any byte stream
    /// (direct TCP socket OR `velterm-peer` blind WebSocket relay pipe).
    pub async fn connect_over_io(
        io: S,
        expected_node_id: &str,
        identity: &DeviceIdentity,
        timeout: Duration,
    ) -> Result<Self> {
        let node_id = NodeId::from_str(expected_node_id).map_err(anyhow::Error::msg)?;
        let cfg = build_client_config(identity, node_id)?;
        let connector = TlsConnector::from(cfg);

        let server_name = ServerName::try_from("velterm-hostd".to_owned())
            .map_err(|e| anyhow::anyhow!("invalid SNI: {e}"))?;
        let tls = tokio::time::timeout(timeout, connector.connect(server_name, io))
            .await
            .context("timed out during TLS 1.3 mTLS handshake")?
            .context("TLS 1.3 mTLS handshake failed")?;

        let (r, w) = tokio::io::split(tls);
        Ok(Self {
            reader: BufReader::new(r),
            writer: w,
        })
    }

    pub async fn send(&mut self, req: &HostRequest) -> Result<()> {
        let mut line = serde_json::to_string(req)?;
        line.push('\n');
        self.writer.write_all(line.as_bytes()).await?;
        self.writer.flush().await?;
        Ok(())
    }

    pub async fn recv(&mut self) -> Result<HostResponse> {
        let line = read_bounded_line(&mut self.reader, MAX_RESPONSE_LINE_BYTES).await?;
        if line.is_empty() {
            bail!("velterm-hostd closed connection");
        }
        let resp: HostResponse = serde_json::from_str(line.trim())?;
        Ok(resp)
    }

    pub async fn call(&mut self, req: &HostRequest) -> Result<HostResponse> {
        self.send(req).await?;
        self.recv().await
    }

    /// Splits this authenticated mTLS client into a persistent bidirectional streaming session
    /// backed by two background Tokio tasks (writer + reader).
    pub fn into_session(self) -> (RemoteHostHandle, mpsc::UnboundedReceiver<HostResponse>) {
        let (req_tx, mut req_rx) = mpsc::unbounded_channel::<HostRequest>();
        let (resp_tx, resp_rx) = mpsc::unbounded_channel::<HostResponse>();
        let mut reader = self.reader;
        let mut writer = self.writer;

        tokio::spawn(async move {
            while let Some(req) = req_rx.recv().await {
                let Ok(mut line) = serde_json::to_string(&req) else {
                    continue;
                };
                line.push('\n');
                if writer.write_all(line.as_bytes()).await.is_err() {
                    break;
                }
                if writer.flush().await.is_err() {
                    break;
                }
            }
        });

        tokio::spawn(async move {
            while let Ok(line) = read_bounded_line(&mut reader, MAX_RESPONSE_LINE_BYTES).await {
                if line.is_empty() {
                    break;
                }
                if let Ok(resp) = serde_json::from_str::<HostResponse>(line.trim())
                    && resp_tx.send(resp).is_err()
                {
                    break;
                }
            }
        });

        (RemoteHostHandle { req_tx }, resp_rx)
    }
}

/// Cloneable handle to send requests to an active remote `velterm-hostd` mTLS session.
#[derive(Clone, Debug)]
pub struct RemoteHostHandle {
    req_tx: mpsc::UnboundedSender<HostRequest>,
}

impl RemoteHostHandle {
    pub fn send(&self, req: HostRequest) -> Result<()> {
        self.req_tx
            .send(req)
            .map_err(|_| anyhow::anyhow!("remote host mTLS session closed"))
    }
}

pub async fn read_bounded_line<R: AsyncBufReadExt + Unpin>(
    reader: &mut R,
    max_bytes: usize,
) -> Result<String> {
    let mut buf = Vec::with_capacity(512);
    loop {
        let avail = reader.fill_buf().await?;
        if avail.is_empty() {
            break;
        }
        if let Some(nl) = avail.iter().position(|&b| b == b'\n') {
            let take = (nl + 1).min(max_bytes.saturating_sub(buf.len()));
            buf.extend_from_slice(&avail[..take]);
            reader.consume(nl + 1);
            break;
        }
        let n = avail.len();
        let take = n.min(max_bytes.saturating_sub(buf.len()));
        buf.extend_from_slice(&avail[..take]);
        reader.consume(n);
        if buf.len() >= max_bytes {
            break;
        }
    }
    Ok(String::from_utf8_lossy(&buf).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::build_server_config;
    use std::collections::HashSet;
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;

    #[tokio::test]
    async fn mtls_client_and_server_roundtrip_ping_and_reject_unpinned() {
        let dir = std::env::temp_dir().join(format!(
            "velterm-mtls-e2e-{}",
            velterm_harness::next_id("t")
        ));
        let srv_id = DeviceIdentity::load_or_generate(&dir.join("srv"), "host-srv").unwrap();
        let cli_id = DeviceIdentity::load_or_generate(&dir.join("cli"), "client-mac").unwrap();
        let rogue_id = DeviceIdentity::load_or_generate(&dir.join("rogue"), "rogue").unwrap();

        let mut pinned_clients = HashSet::new();
        pinned_clients.insert(cli_id.node_id);
        let srv_cfg = build_server_config(&srv_id, pinned_clients).unwrap();
        let acceptor = TlsAcceptor::from(srv_cfg);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let srv_node = srv_id.node_id.to_canonical();

        let server = tokio::spawn(async move {
            for _ in 0..2 {
                if let Ok((tcp, _)) = listener.accept().await
                    && let Ok(mut tls) = acceptor.accept(tcp).await
                {
                    let (r, mut w) = tokio::io::split(&mut tls);
                    let mut br = BufReader::new(r);
                    let req_line = read_bounded_line(&mut br, 4096).await.unwrap();
                    let req: HostRequest = serde_json::from_str(req_line.trim()).unwrap();
                    assert!(matches!(req, HostRequest::Ping));
                    let resp = HostResponse::Pong {
                        host_id: "gpu-box".to_owned(),
                        event_log_id: "log_test".to_owned(),
                    };
                    let mut out = serde_json::to_string(&resp).unwrap();
                    out.push('\n');
                    w.write_all(out.as_bytes()).await.unwrap();
                    w.flush().await.unwrap();
                }
            }
        });

        let mut client = HostClient::connect(
            &addr.to_string(),
            &srv_node,
            &cli_id,
            Duration::from_secs(2),
        )
        .await
        .unwrap();
        let resp = client.call(&HostRequest::Ping).await.unwrap();
        assert!(matches!(
            resp,
            HostResponse::Pong { host_id, .. } if host_id == "gpu-box"
        ));

        let rogue_res = HostClient::connect(
            &addr.to_string(),
            &srv_node,
            &rogue_id,
            Duration::from_secs(2),
        )
        .await;
        let rogue_rejected = match rogue_res {
            Err(_) => true,
            Ok(mut c) => c.call(&HostRequest::Ping).await.is_err(),
        };
        assert!(rogue_rejected, "unpinned client must be rejected by mTLS server");

        let _ = server.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
