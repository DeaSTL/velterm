//! Zero-trust `velterm-peer` Tier 2 blind WebSocket relay client & host acceptor.
//!
//! Splices opaque WebSocket binary frames into an in-memory `tokio::io::DuplexStream` so the exact
//! same bilateral P-256 SPKI-pinned TLS 1.3 mTLS handshake runs end-to-end inside the relay pipe.

use crate::tls::DeviceIdentity;
use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use velterm_core::mesh::{
    ClusterKey, EndpointRecord, NodeId, PeerRole, RelayControlClientMsg, RelayControlServerMsg,
    SignedEndpointRecord, sign_relay_challenge,
};

const DUPLEX_BUF_BYTES: usize = 256 * 1024;

async fn connect_ws(
    url: &str,
    bearer_token: Option<&str>,
) -> Result<
    tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
> {
    let mut req = url.into_client_request()?;
    if let Some(tok) = bearer_token {
        req.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {tok}"))?,
        );
    }
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .with_context(|| format!("connect relay WS {url}"))?;
    Ok(ws)
}

async fn authenticate_control(
    relay_base_ws: &str,
    bearer_token: Option<&str>,
    identity: &DeviceIdentity,
    cluster_room_id: &str,
) -> Result<
    tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
> {
    let base = relay_base_ws.trim_end_matches('/');
    let mut ws = connect_ws(&format!("{base}/v1/control"), bearer_token).await?;

    let challenge = match ws.next().await {
        Some(Ok(WsMsg::Text(t))) => serde_json::from_str::<RelayControlServerMsg>(&t)?,
        _ => bail!("relay closed before Challenge"),
    };
    let RelayControlServerMsg::Challenge { nonce_hex } = challenge else {
        bail!("expected Challenge from velterm-peer");
    };

    let sk = identity.signing_key()?;
    let signature_hex = sign_relay_challenge(&nonce_hex, &sk);
    let pubkey_hex = identity.pubkey_sec1_hex()?;
    let auth = RelayControlClientMsg::Auth {
        node_id: identity.node_id,
        pubkey_hex,
        signature_hex,
        cluster_room_id: cluster_room_id.to_owned(),
    };
    ws.send(WsMsg::Text(serde_json::to_string(&auth)?.into()))
        .await?;

    let resp = match ws.next().await {
        Some(Ok(WsMsg::Text(t))) => serde_json::from_str::<RelayControlServerMsg>(&t)?,
        _ => bail!("relay closed during Auth"),
    };
    match resp {
        RelayControlServerMsg::Authenticated => Ok(ws),
        RelayControlServerMsg::Error { message } => bail!("relay auth rejected: {message}"),
        other => bail!("unexpected relay auth reply: {other:?}"),
    }
}

/// Pumps WebSocket binary frames into a `DuplexStream` so `tokio-rustls` can run end-to-end mTLS.
fn bridge_ws_to_duplex(
    ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
) -> DuplexStream {
    let (client_end, relay_end) = tokio::io::duplex(DUPLEX_BUF_BYTES);
    let (mut ws_tx, mut ws_rx) = ws.split();
    let (mut io_r, mut io_w) = tokio::io::split(relay_end);

    tokio::spawn(async move {
        let ws_to_io = async {
            while let Some(Ok(msg)) = ws_rx.next().await {
                match msg {
                    WsMsg::Binary(b) => {
                        if io_w.write_all(&b).await.is_err() {
                            break;
                        }
                    }
                    WsMsg::Close(_) => break,
                    _ => {}
                }
            }
            let _ = io_w.shutdown().await;
        };

        let io_to_ws = async {
            let mut buf = vec![0u8; 32 * 1024];
            loop {
                match io_r.read(&mut buf).await {
                    Ok(0) | Err(_) => {
                        let _ = ws_tx.send(WsMsg::Close(None)).await;
                        break;
                    }
                    Ok(n) => {
                        if ws_tx
                            .send(WsMsg::Binary(buf[..n].to_vec().into()))
                            .await
                            .is_err()
                        {
                            break;
                        }
                    }
                }
            }
        };

        tokio::select! {
            () = ws_to_io => {}
            () = io_to_ws => {}
        }
    });

    client_end
}

/// Client-side Tier 2 blind relay dialer: requests a single-use relay pipe to `target_node_id`
/// on `velterm-peer` and returns a `DuplexStream` ready for `HostClient::connect_over_io`.
pub async fn dial_blind_relay(
    relay_base_ws: &str,
    bearer_token: Option<&str>,
    identity: &DeviceIdentity,
    cluster_room_id: &str,
    target_node_id: NodeId,
    timeout: Duration,
) -> Result<DuplexStream> {
    let mut ctrl = tokio::time::timeout(
        timeout,
        authenticate_control(relay_base_ws, bearer_token, identity, cluster_room_id),
    )
    .await
    .context("timed out authenticating on blind relay")??;

    let req = RelayControlClientMsg::RequestRelay { target_node_id };
    ctrl.send(WsMsg::Text(serde_json::to_string(&req)?.into()))
        .await?;

    let token = tokio::time::timeout(timeout, async {
        while let Some(Ok(WsMsg::Text(t))) = ctrl.next().await {
            match serde_json::from_str::<RelayControlServerMsg>(&t)? {
                RelayControlServerMsg::RelayReady { session_token, .. } => {
                    return Ok(session_token);
                }
                RelayControlServerMsg::Error { message } => {
                    bail!("relay denied request: {message}");
                }
                _ => {}
            }
        }
        bail!("relay control channel closed before RelayReady")
    })
    .await
    .context("timed out waiting for RelayReady")??;

    let base = relay_base_ws.trim_end_matches('/');
    let ws = connect_ws(&format!("{base}/v1/relay/{token}"), bearer_token).await?;
    Ok(bridge_ws_to_duplex(ws))
}

/// Publishes a P-256 signed, `ClusterKey`-AEAD-encrypted [`EndpointRecord`] to `velterm-peer`'s
/// Tier 1 directory over an already-authenticated `/v1/control` WebSocket.
pub fn seal_host_endpoint_record(
    identity: &DeviceIdentity,
    cluster_key: &ClusterKey,
    host_name: &str,
    addrs: Vec<String>,
) -> Result<String> {
    let sk = identity.signing_key()?;
    let pubkey_hex = identity.pubkey_sec1_hex()?;
    let rec = EndpointRecord {
        node_id: identity.node_id,
        name: host_name.to_owned(),
        role: PeerRole::Peer,
        addrs,
        timestamp_secs: velterm_core::model::now_secs(),
        pubkey_hex,
    };
    let signed = SignedEndpointRecord::sign(&rec, &sk).map_err(anyhow::Error::msg)?;
    let pt = serde_json::to_vec(&signed)?;
    let sealed = cluster_key
        .seal_directory_blob(&pt)
        .map_err(anyhow::Error::msg)?;
    Ok(base64::engine::general_purpose::STANDARD.encode(sealed))
}

/// Fetches, AEAD-decrypts, and P-256 verifies all host [`EndpointRecord`]s stored in the
/// `velterm-peer` Tier 1 directory for `cluster_key.room_id()`.
pub async fn fetch_relay_directory(
    relay_base_ws: &str,
    bearer_token: Option<&str>,
    identity: &DeviceIdentity,
    cluster_key: &ClusterKey,
    timeout: Duration,
) -> Result<Vec<EndpointRecord>> {
    let room = cluster_key.room_id();
    let mut ctrl = tokio::time::timeout(
        timeout,
        authenticate_control(relay_base_ws, bearer_token, identity, &room),
    )
    .await
    .context("timed out authenticating for directory fetch")??;

    ctrl.send(WsMsg::Text(
        serde_json::to_string(&RelayControlClientMsg::GetDirectory)?.into(),
    ))
    .await?;

    let blobs = tokio::time::timeout(timeout, async {
        while let Some(Ok(WsMsg::Text(t))) = ctrl.next().await {
            match serde_json::from_str::<RelayControlServerMsg>(&t)? {
                RelayControlServerMsg::Directory { entries } => return Ok(entries),
                RelayControlServerMsg::Error { message } => bail!("directory error: {message}"),
                _ => {}
            }
        }
        bail!("relay closed before Directory response")
    })
    .await
    .context("timed out waiting for Directory response")??;

    let _ = ctrl.close(None).await;

    let mut out = Vec::new();
    for blob in blobs {
        let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(&blob.ciphertext_b64) else {
            continue;
        };
        let Ok(pt) = cluster_key.open_directory_blob(&raw) else {
            continue;
        };
        let Ok(signed) = serde_json::from_slice::<SignedEndpointRecord>(&pt) else {
            continue;
        };
        if let Ok(rec) = signed.verify()
            && rec.node_id == blob.node_id
        {
            out.push(rec);
        }
    }
    Ok(out)
}

/// Host-side Tier 2 blind relay listener for `velterm-hostd`: registers on `velterm-peer`,
/// optionally publishes encrypted direct LAN/Tailscale endpoints to Tier 1 directory,
/// waits for `RelayInvite` frames, and invokes `on_stream` with each incoming `DuplexStream`.
#[allow(clippy::too_many_arguments)]
pub async fn run_host_relay_listener<F>(
    relay_base_ws: String,
    bearer_token: Option<String>,
    identity: std::sync::Arc<DeviceIdentity>,
    cluster_room_id: String,
    publish_directory_b64: Option<String>,
    on_stream: F,
) -> Result<()>
where
    F: Fn(DuplexStream) + Send + Sync + 'static,
{
    let on_stream = std::sync::Arc::new(on_stream);
    let mut ctrl = authenticate_control(
        &relay_base_ws,
        bearer_token.as_deref(),
        &identity,
        &cluster_room_id,
    )
    .await?;

    if let Some(ciphertext_b64) = publish_directory_b64 {
        let msg = RelayControlClientMsg::PublishEndpoints { ciphertext_b64 };
        let _ = ctrl
            .send(WsMsg::Text(serde_json::to_string(&msg)?.into()))
            .await;
    }

    let base = relay_base_ws.trim_end_matches('/').to_owned();
    while let Some(Ok(msg)) = ctrl.next().await {
        if let WsMsg::Text(t) = msg
            && let Ok(RelayControlServerMsg::RelayInvite { session_token, .. }) =
                serde_json::from_str::<RelayControlServerMsg>(&t)
        {
            let url = format!("{base}/v1/relay/{session_token}");
            let tok = bearer_token.clone();
            let cb = std::sync::Arc::clone(&on_stream);
            tokio::spawn(async move {
                if let Ok(ws) = connect_ws(&url, tok.as_deref()).await {
                    let stream = bridge_ws_to_duplex(ws);
                    cb(stream);
                }
            });
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::{HostClient, read_bounded_line};
    use crate::tls::build_server_config;
    use crate::{HostRequest, HostResponse};
    use std::collections::HashSet;
    use std::sync::Arc;
    use tokio::io::{AsyncWriteExt, BufReader};
    use tokio_rustls::TlsAcceptor;

    #[tokio::test]
    async fn end_to_end_mtls_over_velterm_peer_blind_relay() {
        let (peer_addr, peer_handle) = velterm_peer::spawn_for_test(
            "127.0.0.1:0".parse().unwrap(),
            velterm_peer::PeerServerConfig {
                relay_token: Some("e2e-relay-tok".to_owned()),
            },
        )
        .await
        .unwrap();
        let relay_url = format!("ws://{peer_addr}");

        let dir = std::env::temp_dir().join(format!(
            "velterm-relay-mtls-{}",
            velterm_harness::next_id("r")
        ));
        let host_id = Arc::new(DeviceIdentity::load_or_generate(&dir.join("host"), "natted-host").unwrap());
        let client_id = DeviceIdentity::load_or_generate(&dir.join("cli"), "mac-client").unwrap();

        let mut pinned_clients = HashSet::new();
        pinned_clients.insert(client_id.node_id);
        let srv_cfg = build_server_config(&host_id, pinned_clients).unwrap();
        let acceptor = TlsAcceptor::from(srv_cfg);

        // Start hostd blind-relay acceptor
        let host_id_bg = Arc::clone(&host_id);
        let relay_url_bg = relay_url.clone();
        let ck = ClusterKey::generate();
        let room_id = ck.room_id();
        let pub_b64 = seal_host_endpoint_record(
            &host_id,
            &ck,
            "natted-gpu-box",
            vec!["100.88.1.9:7682".to_owned(), "192.168.1.44:7682".to_owned()],
        )
        .unwrap();
        let room_bg = room_id.clone();
        let host_task = tokio::spawn(async move {
            let _ = run_host_relay_listener(
                relay_url_bg,
                Some("e2e-relay-tok".to_owned()),
                host_id_bg,
                room_bg,
                Some(pub_b64),
                move |duplex| {
                    let acc = acceptor.clone();
                    tokio::spawn(async move {
                        if let Ok(mut tls) = acc.accept(duplex).await {
                            let (r, mut w) = tokio::io::split(&mut tls);
                            let mut br = BufReader::new(r);
                            if let Ok(line) = read_bounded_line(&mut br, 4096).await
                                && let Ok(HostRequest::Ping) = serde_json::from_str(line.trim())
                            {
                                let resp = HostResponse::Pong {
                                    host_id: "natted-gpu-box".to_owned(),
                                    event_log_id: "log_relay".to_owned(),
                                };
                                let mut s = serde_json::to_string(&resp).unwrap();
                                s.push('\n');
                                let _ = w.write_all(s.as_bytes()).await;
                                let _ = w.flush().await;
                            }
                        }
                    });
                },
            )
            .await;
        });

        // Wait briefly for host to finish /v1/control challenge auth & publish encrypted directory
        tokio::time::sleep(Duration::from_millis(80)).await;

        // Verify encrypted Tier 1 directory fetch + AEAD decrypt + P-256 signature verification
        let dir_entries = fetch_relay_directory(
            &relay_url,
            Some("e2e-relay-tok"),
            &client_id,
            &ck,
            Duration::from_secs(3),
        )
        .await
        .unwrap();
        assert_eq!(dir_entries.len(), 1);
        assert_eq!(dir_entries[0].name, "natted-gpu-box");
        assert_eq!(
            dir_entries[0].addrs,
            vec!["100.88.1.9:7682".to_owned(), "192.168.1.44:7682".to_owned()]
        );

        // Client dials blind relay pipe and completes end-to-end P-256 mTLS 1.3 inside it!
        let duplex = dial_blind_relay(
            &relay_url,
            Some("e2e-relay-tok"),
            &client_id,
            &room_id,
            host_id.node_id,
            Duration::from_secs(3),
        )
        .await
        .unwrap();

        let mut cli = HostClient::connect_over_io(
            duplex,
            &host_id.node_id.to_canonical(),
            &client_id,
            Duration::from_secs(3),
        )
        .await
        .unwrap();

        let pong = cli.call(&HostRequest::Ping).await.unwrap();
        assert!(matches!(
            pong,
            HostResponse::Pong { host_id, .. } if host_id == "natted-gpu-box"
        ));

        host_task.abort();
        peer_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
