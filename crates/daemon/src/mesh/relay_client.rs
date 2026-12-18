//! Zero-trust Relay (`velterm-peer`) client:
//! - Maintains one persistent outbound WebSocket `/v1/control` session per Node (Tier 1).
//! - Publishes `AEAD(cluster_key)`-encrypted `SignedEndpointRecord` blobs & ingests peers' updates.
//! - Accepts `RelayInvite` wakeups from trusted Peers/Clients, opening `/v1/relay/{token}` and
//!   running inner E2E mTLS 1.3 (`TlsAcceptor`) directly inside [`WsByteStream`].
//! - Opens outbound Tier 2 blind relay streams on demand (`request_relay_stream`).
//! - Implements one-step SPAKE2 pairing over Tier 1 `/v1/pair/{room_hash}`.

use crate::mesh::identity::NodeIdentity;
use crate::mesh::tls::WsByteStream;
use crate::mesh::trust::TrustStore;
use anyhow::{Context, Result, bail};
use futures_util::{SinkExt, StreamExt};
use std::collections::HashMap;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, mpsc, oneshot};
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use velterm_core::mesh::{
    ClusterKey, EndpointRecord, NodeId, PairRoomMsg, PairingBundle, PeerRole,
    RelayControlClientMsg, RelayControlServerMsg, SignedEndpointRecord, SpakePairState,
    decode_base64, encode_base64, open_pairing_bundle, pairing_room_hash, seal_pairing_bundle,
    sign_relay_challenge,
};

const RELAY_BACKOFF_MIN: Duration = Duration::from_secs(1);
const RELAY_BACKOFF_MAX: Duration = Duration::from_secs(30);
const RELAY_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

type PendingRelayMap = Arc<Mutex<HashMap<NodeId, Vec<oneshot::Sender<Result<String>>>>>>;

#[derive(Clone)]
pub struct RelayHandle {
    relay_url: String,
    relay_token: Option<String>,
    cmd_tx: mpsc::UnboundedSender<RelayCmd>,
    pending_requests: PendingRelayMap,
}

enum RelayCmd {
    PublishNow,
    RequestRelay { target: NodeId },
}

/// Callback invoked whenever a trusted Peer/Client invites us to an inbound Tier 2 blind relay
/// pipe. The callback runs `TlsAcceptor` + `ipc::connection` on the supplied `WsByteStream`.
pub type InboundRelayHandler = Arc<dyn Fn(NodeId, WsByteStream) + Send + Sync>;

impl RelayHandle {
    pub fn spawn(
        relay_url: String,
        relay_token: Option<String>,
        identity: NodeIdentity,
        local_name: String,
        local_addrs: Vec<String>,
        cluster_key: Arc<RwLock<ClusterKey>>,
        trust: Arc<TrustStore>,
        on_inbound_relay: InboundRelayHandler,
    ) -> (Self, tokio::task::JoinHandle<()>) {
        let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
        let pending_requests: PendingRelayMap = Arc::new(Mutex::new(HashMap::new()));

        let handle = Self {
            relay_url: relay_url.trim_end_matches('/').to_owned(),
            relay_token: relay_token.clone(),
            cmd_tx,
            pending_requests: Arc::clone(&pending_requests),
        };

        let url_clone = handle.relay_url.clone();
        let task = tokio::spawn(async move {
            run_control_supervisor(
                url_clone,
                relay_token,
                identity,
                local_name,
                local_addrs,
                cluster_key,
                trust,
                on_inbound_relay,
                cmd_rx,
                pending_requests,
            )
            .await;
        });

        (handle, task)
    }

    pub fn trigger_publish(&self) {
        let _ = self.cmd_tx.send(RelayCmd::PublishNow);
    }

    /// Requests a single-use Tier 2 blind relay session to `target` and opens the WebSocket pipe.
    pub async fn open_relay_stream(&self, target: NodeId) -> Result<WsByteStream> {
        let (tx, rx) = oneshot::channel();
        {
            let mut map = self.pending_requests.lock().await;
            map.entry(target).or_default().push(tx);
        }
        self.cmd_tx
            .send(RelayCmd::RequestRelay { target })
            .map_err(|_| anyhow::anyhow!("relay control task stopped"))?;

        let token = tokio::time::timeout(RELAY_REQUEST_TIMEOUT, rx)
            .await
            .map_err(|_| anyhow::anyhow!("timed out waiting for RelayReady"))?
            .map_err(|_| anyhow::anyhow!("relay request cancelled"))??;

        let url = format!("{}/v1/relay/{token}", self.relay_url);
        let ws = connect_ws(&url, self.relay_token.as_deref())
            .await
            .with_context(|| format!("connect Tier 2 relay {url}"))?;
        Ok(WsByteStream::from_ws(ws))
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_control_supervisor(
    relay_url: String,
    relay_token: Option<String>,
    identity: NodeIdentity,
    local_name: String,
    local_addrs: Vec<String>,
    cluster_key: Arc<RwLock<ClusterKey>>,
    trust: Arc<TrustStore>,
    on_inbound_relay: InboundRelayHandler,
    mut cmd_rx: mpsc::UnboundedReceiver<RelayCmd>,
    pending_requests: PendingRelayMap,
) {
    let mut backoff = RELAY_BACKOFF_MIN;
    loop {
        let control_url = format!("{relay_url}/v1/control");
        match connect_ws(&control_url, relay_token.as_deref()).await {
            Ok(ws) => {
                backoff = RELAY_BACKOFF_MIN;
                let _ = run_control_session(
                    ws,
                    &relay_url,
                    relay_token.as_deref(),
                    &identity,
                    &local_name,
                    &local_addrs,
                    &cluster_key,
                    &trust,
                    &on_inbound_relay,
                    &mut cmd_rx,
                    &pending_requests,
                )
                .await;
            }
            Err(_) => {
                // Drain queued relay requests with an error so callers fail fast instead of hanging.
                fail_all_pending(&pending_requests, "relay control channel offline").await;
            }
        }
        tokio::time::sleep(backoff).await;
        backoff = (backoff * 2).min(RELAY_BACKOFF_MAX);
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_control_session(
    mut ws: tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    relay_url: &str,
    relay_token: Option<&str>,
    identity: &NodeIdentity,
    local_name: &str,
    local_addrs: &[String],
    cluster_key: &Arc<RwLock<ClusterKey>>,
    trust: &Arc<TrustStore>,
    on_inbound_relay: &InboundRelayHandler,
    cmd_rx: &mut mpsc::UnboundedReceiver<RelayCmd>,
    pending_requests: &PendingRelayMap,
) -> Result<()> {
    // 1. Challenge -> Auth
    let Some(Ok(WsMsg::Text(chal_txt))) = ws.next().await else {
        bail!("relay closed before Challenge");
    };
    let RelayControlServerMsg::Challenge { nonce_hex } = serde_json::from_str(&chal_txt)? else {
        bail!("expected Challenge from relay");
    };
    let room_id = cluster_key
        .read()
        .map_err(|_| anyhow::anyhow!("cluster_key poisoned"))?
        .room_id();
    let auth = RelayControlClientMsg::Auth {
        node_id: identity.node_id,
        pubkey_hex: identity.pubkey_hex(),
        signature_hex: sign_relay_challenge(&nonce_hex, &identity.signing_key),
        cluster_room_id: room_id,
    };
    ws.send(WsMsg::Text(serde_json::to_string(&auth)?.into()))
        .await?;

    let Some(Ok(WsMsg::Text(reply_txt))) = ws.next().await else {
        bail!("relay closed before Authenticated");
    };
    match serde_json::from_str::<RelayControlServerMsg>(&reply_txt)? {
        RelayControlServerMsg::Authenticated => {}
        RelayControlServerMsg::Error { message } => bail!("relay auth rejected: {message}"),
        _ => bail!("unexpected relay auth reply"),
    }

    // 2. Publish our encrypted signed endpoint record + fetch directory.
    publish_endpoints(&mut ws, identity, local_name, local_addrs, cluster_key).await?;
    let get_dir = serde_json::to_string(&RelayControlClientMsg::GetDirectory)?;
    ws.send(WsMsg::Text(get_dir.into())).await?;

    // 3. Steady-state loop (keepalive ping every 30s).
    let mut ping_tick = tokio::time::interval(Duration::from_secs(30));
    ping_tick.tick().await;

    loop {
        tokio::select! {
            _ = ping_tick.tick() => {
                let ping = serde_json::to_string(&RelayControlClientMsg::Ping)?;
                ws.send(WsMsg::Text(ping.into())).await?;
            }
            cmd = cmd_rx.recv() => {
                let Some(cmd) = cmd else {
                    return Ok(());
                };
                match cmd {
                    RelayCmd::PublishNow => {
                        publish_endpoints(&mut ws, identity, local_name, local_addrs, cluster_key).await?;
                    }
                    RelayCmd::RequestRelay { target } => {
                        let msg = serde_json::to_string(&RelayControlClientMsg::RequestRelay {
                            target_node_id: target,
                        })?;
                        ws.send(WsMsg::Text(msg.into())).await?;
                    }
                }
            }
            frame = ws.next() => {
                let Some(Ok(frame)) = frame else {
                    fail_all_pending(pending_requests, "relay control disconnected").await;
                    return Ok(());
                };
                match frame {
                    WsMsg::Text(txt) => {
                        let Ok(msg) = serde_json::from_str::<RelayControlServerMsg>(&txt) else {
                            continue;
                        };
                        match msg {
                            RelayControlServerMsg::Directory { entries } => {
                                ingest_directory(identity.node_id, cluster_key, trust, entries);
                            }
                            RelayControlServerMsg::RelayReady { target_node_id, session_token } => {
                                let mut map = pending_requests.lock().await;
                                if let Some(waiters) = map.get_mut(&target_node_id)
                                    && let Some(tx) = waiters.pop()
                                {
                                    let _ = tx.send(Ok(session_token));
                                }
                            }
                            RelayControlServerMsg::RelayInvite { from_node_id, session_token } => {
                                if !trust.is_trusted(&from_node_id) {
                                    continue;
                                }
                                let url = format!("{relay_url}/v1/relay/{session_token}");
                                let tok = relay_token.map(str::to_owned);
                                let handler = Arc::clone(on_inbound_relay);
                                tokio::spawn(async move {
                                    if let Ok(relay_ws) = connect_ws(&url, tok.as_deref()).await {
                                        handler(from_node_id, WsByteStream::from_ws(relay_ws));
                                    }
                                });
                            }
                            RelayControlServerMsg::Error { message } => {
                                // Fail oldest pending waiter if any.
                                let mut map = pending_requests.lock().await;
                                for waiters in map.values_mut() {
                                    if let Some(tx) = waiters.pop() {
                                        let _ = tx.send(Err(anyhow::anyhow!("{message}")));
                                        break;
                                    }
                                }
                            }
                            RelayControlServerMsg::Pong
                            | RelayControlServerMsg::Authenticated
                            | RelayControlServerMsg::Challenge { .. } => {}
                        }
                    }
                    WsMsg::Close(_) => {
                        fail_all_pending(pending_requests, "relay closed").await;
                        return Ok(());
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn publish_endpoints(
    ws: &mut tokio_tungstenite::WebSocketStream<
        tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
    >,
    identity: &NodeIdentity,
    local_name: &str,
    local_addrs: &[String],
    cluster_key: &Arc<RwLock<ClusterKey>>,
) -> Result<()> {
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let rec = EndpointRecord {
        node_id: identity.node_id,
        name: local_name.to_owned(),
        role: PeerRole::Peer,
        addrs: local_addrs.to_vec(),
        timestamp_secs: now,
        pubkey_hex: identity.pubkey_hex(),
    };
    let signed = SignedEndpointRecord::sign(&rec, &identity.signing_key)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let pt = serde_json::to_vec(&signed)?;
    let sealed = cluster_key
        .read()
        .map_err(|_| anyhow::anyhow!("cluster_key poisoned"))?
        .seal_directory_blob(&pt)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let msg = RelayControlClientMsg::PublishEndpoints {
        ciphertext_b64: encode_base64(&sealed),
    };
    ws.send(WsMsg::Text(serde_json::to_string(&msg)?.into()))
        .await?;
    Ok(())
}

fn ingest_directory(
    local_id: NodeId,
    cluster_key: &Arc<RwLock<ClusterKey>>,
    trust: &Arc<TrustStore>,
    entries: Vec<velterm_core::mesh::DirectoryBlob>,
) {
    let Ok(ck) = cluster_key.read() else {
        return;
    };
    for blob in entries {
        if blob.node_id == local_id {
            continue;
        }
        let Ok(sealed) = decode_base64(&blob.ciphertext_b64) else {
            continue;
        };
        let Ok(pt) = ck.open_directory_blob(&sealed) else {
            continue;
        };
        let Ok(signed) = serde_json::from_slice::<SignedEndpointRecord>(&pt) else {
            continue;
        };
        let Ok(rec) = signed.verify() else {
            continue;
        };
        if rec.node_id != blob.node_id {
            continue;
        }
        let _ = trust.record_discovered(
            &local_id,
            ck.as_bytes(),
            rec.node_id,
            rec.name,
            rec.addrs,
        );
    }
}

async fn fail_all_pending(pending: &PendingRelayMap, reason: &str) {
    let mut map = pending.lock().await;
    for waiters in map.values_mut() {
        while let Some(tx) = waiters.pop() {
            let _ = tx.send(Err(anyhow::anyhow!("{reason}")));
        }
    }
}

pub async fn connect_ws(
    url: &str,
    relay_token: Option<&str>,
) -> Result<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
> {
    let mut req = url
        .into_client_request()
        .with_context(|| format!("invalid websocket URL: {url}"))?;
    if let Some(tok) = relay_token.filter(|s| !s.is_empty()) {
        req.headers_mut().insert(
            "Authorization",
            format!("Bearer {tok}")
                .parse()
                .context("invalid relay_token header value")?,
        );
    }
    let (ws, _) = tokio_tungstenite::connect_async(req)
        .await
        .with_context(|| format!("websocket connect failed: {url}"))?;
    Ok(ws)
}

/// Runs a complete end-to-end SPAKE2 pairing exchange through a Tier 1 Relay pairing room
/// (`/v1/pair/{room_hash}`). Returns `(peer_bundle, sas_code)`.
///
/// The Relay never sees the plaintext pairing code, the derived SPAKE2 key, or the exchanged
/// `cluster_key` / `relay_token` / `NodeId` bundles.
pub async fn run_spake2_pairing(
    relay_url: &str,
    relay_token: Option<&str>,
    code: &str,
    local_bundle: PairingBundle,
) -> Result<(PairingBundle, String)> {
    let room = pairing_room_hash(code);
    let url = format!("{}/v1/pair/{room}", relay_url.trim_end_matches('/'));
    let mut ws = connect_ws(&url, relay_token).await?;

    // Wait for Ready { role: "initiator" | "joiner" }.
    let Some(Ok(WsMsg::Text(ready_txt))) = ws.next().await else {
        bail!("pairing room closed before peer joined");
    };
    let PairRoomMsg::Ready { role } = serde_json::from_str(&ready_txt)? else {
        bail!("unexpected message waiting for pairing peer");
    };
    let is_initiator = role == "initiator";

    // Round 1: SPAKE2 curve point exchange.
    let (spake_state, my_spake_msg) = if is_initiator {
        SpakePairState::start_initiator(code)
    } else {
        SpakePairState::start_joiner(code)
    };
    let out_msg = PairRoomMsg::SpakeMsg {
        data_b64: encode_base64(&my_spake_msg),
    };
    ws.send(WsMsg::Text(serde_json::to_string(&out_msg)?.into()))
        .await?;

    let Some(Ok(WsMsg::Text(peer_spake_txt))) = ws.next().await else {
        bail!("peer disconnected during SPAKE2 exchange");
    };
    let PairRoomMsg::SpakeMsg { data_b64 } = serde_json::from_str(&peer_spake_txt)? else {
        bail!("expected SpakeMsg from peer");
    };
    let peer_spake_bytes = decode_base64(&data_b64).map_err(|e| anyhow::anyhow!("{e}"))?;
    let shared_key = spake_state
        .finish(&peer_spake_bytes)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    // Round 2: Exchange AEAD-encrypted PairingBundles.
    let my_tag: &[u8] = if is_initiator { b"initiator" } else { b"joiner" };
    let peer_tag: &[u8] = if is_initiator { b"joiner" } else { b"initiator" };
    let sealed = seal_pairing_bundle(&shared_key, my_tag, &local_bundle)
        .map_err(|e| anyhow::anyhow!("{e}"))?;
    let bundle_msg = PairRoomMsg::EncryptedBundle {
        data_b64: encode_base64(&sealed),
    };
    ws.send(WsMsg::Text(serde_json::to_string(&bundle_msg)?.into()))
        .await?;

    let Some(Ok(WsMsg::Text(peer_bundle_txt))) = ws.next().await else {
        bail!("peer disconnected during encrypted bundle swap");
    };
    let PairRoomMsg::EncryptedBundle { data_b64: peer_b64 } =
        serde_json::from_str(&peer_bundle_txt)?
    else {
        bail!("expected EncryptedBundle from peer");
    };
    let peer_sealed = decode_base64(&peer_b64).map_err(|e| anyhow::anyhow!("{e}"))?;
    let peer_bundle = open_pairing_bundle(&shared_key, peer_tag, &peer_sealed)
        .map_err(|e| anyhow::anyhow!("{e}"))?;

    let sas = NodeId::sas_code(&local_bundle.node_id, &peer_bundle.node_id, &shared_key);
    let _ = ws
        .send(WsMsg::Text(serde_json::to_string(&PairRoomMsg::Done)?.into()))
        .await;
    let _ = ws.close(None).await;

    Ok((peer_bundle, sas))
}
