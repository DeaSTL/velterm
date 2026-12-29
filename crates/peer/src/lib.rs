//! Zero-trust Tier 1 (rendezvous & encrypted directory) and Tier 2 (blind WebSocket byte relay)
//! server for Velterm mesh federation.
//!
//! Security properties:
//! - Never sees `cluster_key` or plaintext terminal/RPC bytes.
//! - Directory entries are stored and returned as opaque base64 ciphertexts keyed by opaque
//!   `cluster_room_id`.
//! - Pairing rooms relay SPAKE2 frames between at most two peers and burn immediately on close.
//! - Relay pipes splice opaque WebSocket binary frames between two single-use `session_token`
//!   endpoints carrying inner end-to-end mTLS 1.3.

use axum::Router;
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, put};
use futures_util::{SinkExt, StreamExt};
use rand::RngCore;
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::{Mutex, mpsc, oneshot};
use velterm_core::mesh::{
    DirectoryBlob, NodeId, PairRoomMsg, RelayControlClientMsg, RelayControlServerMsg, encode_hex,
    verify_relay_challenge,
};

const MAX_DIR_BLOB_B64_BYTES: usize = 64 * 1024;
const MAX_VAULT_BLOB_BYTES: usize = 256 * 1024;
const MAX_VAULT_ENTRIES: usize = 1024;
const MAX_PEERS_PER_ROOM: usize = 64;
const PAIR_ROOM_TTL: Duration = Duration::from_secs(300);
const RELAY_SESSION_TTL: Duration = Duration::from_secs(30);
const CONTROL_AUTH_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug, Clone, Default)]
pub struct PeerServerConfig {
    /// Optional admission bearer token (`VELTERM_RELAY_TOKEN`). When `Some`, every `/v1/*`
    /// WebSocket upgrade must present `Authorization: Bearer <token>`.
    pub relay_token: Option<String>,
}

struct OnlineNode {
    cluster_room_id: String,
    tx: mpsc::UnboundedSender<RelayControlServerMsg>,
}

struct PairSlot {
    created_at: Instant,
    peer_tx: oneshot::Sender<WebSocket>,
}

struct RelaySlot {
    created_at: Instant,
    /// `None` while waiting for first peer; `Some(tx)` when first peer is parked waiting for second.
    waiting: Option<oneshot::Sender<WebSocket>>,
}

struct PeerState {
    config: PeerServerConfig,
    online: Mutex<HashMap<NodeId, OnlineNode>>,
    directories: Mutex<HashMap<String, HashMap<NodeId, DirectoryBlob>>>,
    pair_rooms: Mutex<HashMap<String, PairSlot>>,
    relay_slots: Mutex<HashMap<String, RelaySlot>>,
    vault_blobs: Mutex<HashMap<String, String>>,
}

impl PeerState {
    fn new(config: PeerServerConfig) -> Arc<Self> {
        let state = Arc::new(Self {
            config,
            online: Mutex::new(HashMap::new()),
            directories: Mutex::new(HashMap::new()),
            pair_rooms: Mutex::new(HashMap::new()),
            relay_slots: Mutex::new(HashMap::new()),
            vault_blobs: Mutex::new(HashMap::new()),
        });
        let weak = Arc::downgrade(&state);
        tokio::spawn(async move {
            let mut interval = tokio::time::interval(Duration::from_secs(30));
            loop {
                interval.tick().await;
                let Some(st) = weak.upgrade() else {
                    break;
                };
                let now = Instant::now();
                st.pair_rooms
                    .lock()
                    .await
                    .retain(|_, slot| now.duration_since(slot.created_at) < PAIR_ROOM_TTL);
                st.relay_slots
                    .lock()
                    .await
                    .retain(|_, slot| now.duration_since(slot.created_at) < RELAY_SESSION_TTL);
            }
        });
        state
    }

    fn check_admission(&self, headers: &HeaderMap) -> bool {
        let Some(ref expected) = self.config.relay_token else {
            return true;
        };
        let Some(raw) = headers.get(axum::http::header::AUTHORIZATION) else {
            return false;
        };
        let Ok(val) = raw.to_str() else {
            return false;
        };
        let Some(provided) = val.strip_prefix("Bearer ").map(str::trim) else {
            return false;
        };
        constant_time_str_eq(expected, provided)
    }
}

pub fn build_router(config: PeerServerConfig) -> Router {
    let state = PeerState::new(config);
    Router::new()
        .route("/healthz", get(healthz))
        .route("/v1/control", get(ws_control))
        .route("/v1/pair/{room_hash}", get(ws_pair))
        .route("/v1/relay/{session_token}", get(ws_relay))
        .route("/v1/vault/{blob_id}", put(put_vault_blob).get(get_vault_blob))
        .with_state(state)
}

pub async fn serve(listener: tokio::net::TcpListener, config: PeerServerConfig) -> anyhow::Result<()> {
    let app = build_router(config);
    axum::serve(listener, app).await?;
    Ok(())
}

/// Spawns the server on `addr` and returns the bound address + abort handle (useful for tests).
pub async fn spawn_for_test(
    addr: SocketAddr,
    config: PeerServerConfig,
) -> anyhow::Result<(SocketAddr, tokio::task::JoinHandle<()>)> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let bound = listener.local_addr()?;
    let app = build_router(config);
    let handle = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });
    Ok((bound, handle))
}

async fn healthz() -> &'static str {
    "ok"
}

fn valid_blob_id(id: &str) -> bool {
    (32..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii_hexdigit())
}

async fn put_vault_blob(
    Path(blob_id): Path<String>,
    headers: HeaderMap,
    State(state): State<Arc<PeerState>>,
    body: String,
) -> impl IntoResponse {
    if !state.check_admission(&headers) {
        return StatusCode::UNAUTHORIZED;
    }
    if !valid_blob_id(&blob_id) || body.is_empty() || body.len() > MAX_VAULT_BLOB_BYTES {
        return StatusCode::BAD_REQUEST;
    }
    let mut blobs = state.vault_blobs.lock().await;
    if !blobs.contains_key(&blob_id) && blobs.len() >= MAX_VAULT_ENTRIES {
        return StatusCode::INSUFFICIENT_STORAGE;
    }
    blobs.insert(blob_id, body);
    StatusCode::NO_CONTENT
}

async fn get_vault_blob(
    Path(blob_id): Path<String>,
    headers: HeaderMap,
    State(state): State<Arc<PeerState>>,
) -> impl IntoResponse {
    if !state.check_admission(&headers) {
        return (StatusCode::UNAUTHORIZED, String::new());
    }
    if !valid_blob_id(&blob_id) {
        return (StatusCode::BAD_REQUEST, String::new());
    }
    let blobs = state.vault_blobs.lock().await;
    match blobs.get(&blob_id) {
        Some(b) => (StatusCode::OK, b.clone()),
        None => (StatusCode::NOT_FOUND, String::new()),
    }
}

async fn ws_control(
    ws: WebSocketUpgrade,
    headers: HeaderMap,
    State(state): State<Arc<PeerState>>,
) -> impl IntoResponse {
    if !state.check_admission(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    ws.max_message_size(MAX_DIR_BLOB_B64_BYTES + 4096)
        .on_upgrade(move |socket| handle_control(socket, state))
}

async fn handle_control(mut socket: WebSocket, state: Arc<PeerState>) {
    // Step 1: Issue random Ed25519 challenge nonce.
    let mut nonce = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut nonce);
    let nonce_hex = encode_hex(&nonce);
    if send_json(
        &mut socket,
        &RelayControlServerMsg::Challenge {
            nonce_hex: nonce_hex.clone(),
        },
    )
    .await
    .is_err()
    {
        return;
    }

    // Step 2: Receive and verify Auth reply within timeout.
    let auth_frame = tokio::time::timeout(CONTROL_AUTH_TIMEOUT, socket.recv()).await;
    let Ok(Some(Ok(Message::Text(text)))) = auth_frame else {
        return;
    };
    let Ok(RelayControlClientMsg::Auth {
        node_id,
        pubkey_hex,
        signature_hex,
        cluster_room_id,
    }) = serde_json::from_str::<RelayControlClientMsg>(&text)
    else {
        let _ = send_json(
            &mut socket,
            &RelayControlServerMsg::Error {
                message: "expected auth message".to_owned(),
            },
        )
        .await;
        return;
    };

    if cluster_room_id.len() < 16 || cluster_room_id.len() > 128 {
        let _ = send_json(
            &mut socket,
            &RelayControlServerMsg::Error {
                message: "invalid cluster_room_id".to_owned(),
            },
        )
        .await;
        return;
    }

    if let Err(err) = verify_relay_challenge(&nonce_hex, &node_id, &pubkey_hex, &signature_hex) {
        let _ = send_json(&mut socket, &RelayControlServerMsg::Error { message: err }).await;
        return;
    }

    if send_json(&mut socket, &RelayControlServerMsg::Authenticated)
        .await
        .is_err()
    {
        return;
    }

    // Register node online.
    let (out_tx, mut out_rx) = mpsc::unbounded_channel::<RelayControlServerMsg>();
    {
        let mut online = state.online.lock().await;
        online.insert(
            node_id,
            OnlineNode {
                cluster_room_id: cluster_room_id.clone(),
                tx: out_tx.clone(),
            },
        );
    }

    let (mut ws_tx, mut ws_rx) = socket.split();
    let writer = tokio::spawn(async move {
        while let Some(msg) = out_rx.recv().await {
            let Ok(txt) = serde_json::to_string(&msg) else {
                continue;
            };
            if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                break;
            }
        }
    });

    // Main control loop.
    while let Some(Ok(frame)) = ws_rx.next().await {
        match frame {
            Message::Text(txt) => {
                let Ok(req) = serde_json::from_str::<RelayControlClientMsg>(&txt) else {
                    let _ = out_tx.send(RelayControlServerMsg::Error {
                        message: "malformed control message".to_owned(),
                    });
                    continue;
                };
                match req {
                    RelayControlClientMsg::PublishEndpoints { ciphertext_b64 } => {
                        if ciphertext_b64.len() > MAX_DIR_BLOB_B64_BYTES {
                            let _ = out_tx.send(RelayControlServerMsg::Error {
                                message: "endpoint blob too large".to_owned(),
                            });
                            continue;
                        }
                        let entries = {
                            let mut dirs = state.directories.lock().await;
                            let room = dirs.entry(cluster_room_id.clone()).or_default();
                            if room.len() < MAX_PEERS_PER_ROOM || room.contains_key(&node_id) {
                                room.insert(
                                    node_id,
                                    DirectoryBlob {
                                        node_id,
                                        ciphertext_b64,
                                        updated_at_secs: unix_now_secs(),
                                    },
                                );
                            }
                            room.values().cloned().collect::<Vec<_>>()
                        };
                        // Broadcast updated directory to peers in the same cluster room.
                        let online = state.online.lock().await;
                        for (peer_id, peer) in online.iter() {
                            if *peer_id != node_id && peer.cluster_room_id == cluster_room_id {
                                let _ = peer.tx.send(RelayControlServerMsg::Directory {
                                    entries: entries.clone(),
                                });
                            }
                        }
                    }
                    RelayControlClientMsg::GetDirectory => {
                        let entries = {
                            let dirs = state.directories.lock().await;
                            dirs.get(&cluster_room_id)
                                .map(|m| m.values().cloned().collect::<Vec<_>>())
                                .unwrap_or_default()
                        };
                        let _ = out_tx.send(RelayControlServerMsg::Directory { entries });
                    }
                    RelayControlClientMsg::RequestRelay { target_node_id } => {
                        let target_tx = {
                            let online = state.online.lock().await;
                            online
                                .get(&target_node_id)
                                .filter(|t| t.cluster_room_id == cluster_room_id)
                                .map(|t| t.tx.clone())
                        };
                        let Some(target_tx) = target_tx else {
                            let _ = out_tx.send(RelayControlServerMsg::Error {
                                message: format!("target peer {} is not online on relay", target_node_id.short()),
                            });
                            continue;
                        };
                        let mut tok_bytes = [0u8; 32];
                        rand::rngs::OsRng.fill_bytes(&mut tok_bytes);
                        let session_token = encode_hex(&tok_bytes);
                        state.relay_slots.lock().await.insert(
                            session_token.clone(),
                            RelaySlot {
                                created_at: Instant::now(),
                                waiting: None,
                            },
                        );
                        let _ = target_tx.send(RelayControlServerMsg::RelayInvite {
                            from_node_id: node_id,
                            session_token: session_token.clone(),
                        });
                        let _ = out_tx.send(RelayControlServerMsg::RelayReady {
                            target_node_id,
                            session_token,
                        });
                    }
                    RelayControlClientMsg::Ping => {
                        let _ = out_tx.send(RelayControlServerMsg::Pong);
                    }
                    RelayControlClientMsg::Auth { .. } => {
                        let _ = out_tx.send(RelayControlServerMsg::Error {
                            message: "already authenticated".to_owned(),
                        });
                    }
                }
            }
            Message::Close(_) => break,
            _ => {}
        }
    }

    writer.abort();
    let mut online = state.online.lock().await;
    if online
        .get(&node_id)
        .is_some_and(|entry| entry.tx.same_channel(&out_tx))
    {
        online.remove(&node_id);
    }
}

async fn ws_pair(
    ws: WebSocketUpgrade,
    Path(room_hash): Path<String>,
    headers: HeaderMap,
    State(state): State<Arc<PeerState>>,
) -> impl IntoResponse {
    if room_hash.len() < 16 || room_hash.len() > 128 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let admitted = state.check_admission(&headers);
    if !admitted {
        // Zero-config QR onboarding: allow an unauthenticated joiner ONLY if an authenticated
        // initiator is already parked in this 256-bit pairing room.
        let has_initiator = state.pair_rooms.lock().await.contains_key(&room_hash);
        if !has_initiator {
            return StatusCode::UNAUTHORIZED.into_response();
        }
    }
    ws.max_message_size(64 * 1024)
        .on_upgrade(move |socket| handle_pair_room(socket, room_hash, admitted, state))
}

async fn handle_pair_room(
    mut socket: WebSocket,
    room_hash: String,
    admitted: bool,
    state: Arc<PeerState>,
) {
    // Check if an initiator is already parked in this room.
    let existing = { state.pair_rooms.lock().await.remove(&room_hash) };

    if let Some(slot) = existing {
        // We are the joiner: hand our socket to the initiator's task so one task owns the splice.
        let _ = slot.peer_tx.send(socket);
        return;
    }

    // Never allow an unauthenticated client to open/park a new pairing room.
    if !admitted {
        let _ = socket.close().await;
        return;
    }

    // We are the initiator: park and wait up to PAIR_ROOM_TTL for a joiner.
    let (tx, rx) = oneshot::channel::<WebSocket>();
    state.pair_rooms.lock().await.insert(
        room_hash.clone(),
        PairSlot {
            created_at: Instant::now(),
            peer_tx: tx,
        },
    );

    let joiner_ws = tokio::select! {
        res = tokio::time::timeout(PAIR_ROOM_TTL, rx) => {
            match res {
                Ok(Ok(ws)) => ws,
                _ => {
                    state.pair_rooms.lock().await.remove(&room_hash);
                    return;
                }
            }
        }
        // If initiator disconnects while waiting, burn the room immediately.
        msg = socket.recv() => {
            state.pair_rooms.lock().await.remove(&room_hash);
            let _ = msg;
            return;
        }
    };

    // Room is now paired and already removed from map (max 2 participants enforced).
    let mut init_ws = socket;
    let mut join_ws = joiner_ws;
    if send_pair_msg(
        &mut init_ws,
        &PairRoomMsg::Ready {
            role: "initiator".to_owned(),
        },
    )
    .await
    .is_err()
        || send_pair_msg(
            &mut join_ws,
            &PairRoomMsg::Ready {
                role: "joiner".to_owned(),
            },
        )
        .await
        .is_err()
    {
        return;
    }

    splice_websockets(init_ws, join_ws).await;
}

async fn ws_relay(
    ws: WebSocketUpgrade,
    Path(session_token): Path<String>,
    headers: HeaderMap,
    State(state): State<Arc<PeerState>>,
) -> impl IntoResponse {
    if !state.check_admission(&headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if session_token.len() != 64 {
        return StatusCode::BAD_REQUEST.into_response();
    }
    ws.max_message_size(4 * 1024 * 1024)
        .on_upgrade(move |socket| handle_relay(socket, session_token, state))
}

async fn handle_relay(mut socket: WebSocket, session_token: String, state: Arc<PeerState>) {
    enum Action {
        Wait(oneshot::Receiver<WebSocket>),
        Pair(oneshot::Sender<WebSocket>),
        Invalid,
    }

    let action = {
        let mut slots = state.relay_slots.lock().await;
        match slots.get_mut(&session_token) {
            None => Action::Invalid,
            Some(slot) if slot.created_at.elapsed() >= RELAY_SESSION_TTL => {
                slots.remove(&session_token);
                Action::Invalid
            }
            Some(slot) if slot.waiting.is_none() => {
                let (tx, rx) = oneshot::channel();
                slot.waiting = Some(tx);
                Action::Wait(rx)
            }
            Some(_) => {
                // Second peer arrived: remove single-use slot immediately.
                if let Some(mut slot) = slots.remove(&session_token)
                    && let Some(tx) = slot.waiting.take()
                {
                    Action::Pair(tx)
                } else {
                    Action::Invalid
                }
            }
        }
    };

    match action {
        Action::Invalid => {
            let _ = socket.close().await;
        }
        Action::Pair(tx) => {
            let _ = tx.send(socket);
        }
        Action::Wait(rx) => {
            let peer_ws = tokio::select! {
                res = tokio::time::timeout(RELAY_SESSION_TTL, rx) => {
                    match res {
                        Ok(Ok(ws)) => ws,
                        _ => {
                            state.relay_slots.lock().await.remove(&session_token);
                            let _ = socket.close().await;
                            return;
                        }
                    }
                }
                msg = socket.recv() => {
                    state.relay_slots.lock().await.remove(&session_token);
                    let _ = msg;
                    return;
                }
            };
            splice_websockets(socket, peer_ws).await;
        }
    }
}

/// Blindly copies WebSocket text & binary frames bidirectionally between two peers until either
/// side closes. Never inspects payloads.
async fn splice_websockets(ws_a: WebSocket, ws_b: WebSocket) {
    let (mut tx_a, mut rx_a) = ws_a.split();
    let (mut tx_b, mut rx_b) = ws_b.split();

    let a_to_b = async {
        while let Some(Ok(msg)) = rx_a.next().await {
            match msg {
                Message::Binary(b) => {
                    if tx_b.send(Message::Binary(b)).await.is_err() {
                        break;
                    }
                }
                Message::Text(t) => {
                    if tx_b.send(Message::Text(t)).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => {
                    let _ = tx_b.send(Message::Close(None)).await;
                    break;
                }
                Message::Ping(_) | Message::Pong(_) => {}
            }
        }
    };

    let b_to_a = async {
        while let Some(Ok(msg)) = rx_b.next().await {
            match msg {
                Message::Binary(b) => {
                    if tx_a.send(Message::Binary(b)).await.is_err() {
                        break;
                    }
                }
                Message::Text(t) => {
                    if tx_a.send(Message::Text(t)).await.is_err() {
                        break;
                    }
                }
                Message::Close(_) => {
                    let _ = tx_a.send(Message::Close(None)).await;
                    break;
                }
                Message::Ping(_) | Message::Pong(_) => {}
            }
        }
    };

    tokio::select! {
        () = a_to_b => {}
        () = b_to_a => {}
    }
}

async fn send_json(socket: &mut WebSocket, msg: &RelayControlServerMsg) -> Result<(), ()> {
    let txt = serde_json::to_string(msg).map_err(|_| ())?;
    socket
        .send(Message::Text(txt.into()))
        .await
        .map_err(|_| ())
}

async fn send_pair_msg(socket: &mut WebSocket, msg: &PairRoomMsg) -> Result<(), ()> {
    let txt = serde_json::to_string(msg).map_err(|_| ())?;
    socket
        .send(Message::Text(txt.into()))
        .await
        .map_err(|_| ())
}

fn unix_now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn constant_time_str_eq(a: &str, b: &str) -> bool {
    let ab = a.as_bytes();
    let bb = b.as_bytes();
    if ab.len() != bb.len() {
        return false;
    }
    let mut diff = 0u8;
    for i in 0..ab.len() {
        diff |= ab[i] ^ bb[i];
    }
    diff == 0
}

#[cfg(test)]
mod tests {
    use super::*;
    use p256::ecdsa::SigningKey;
    use tokio_tungstenite::tungstenite::client::IntoClientRequest;
    use tokio_tungstenite::tungstenite::Message as WsMsg;
    use velterm_core::mesh::{ClusterKey, encode_base64, pairing_room_hash, sign_relay_challenge};

    async fn connect_ws(
        url: &str,
        token: Option<&str>,
    ) -> Result<
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
        tokio_tungstenite::tungstenite::Error,
    > {
        let mut req = url.into_client_request()?;
        if let Some(tok) = token {
            req.headers_mut().insert(
                "Authorization",
                format!("Bearer {tok}").parse().unwrap(),
            );
        }
        let (ws, _) = tokio_tungstenite::connect_async(req).await?;
        Ok(ws)
    }

    async fn auth_control(
        base: &str,
        token: Option<&str>,
        sk: &SigningKey,
        room_id: &str,
    ) -> (
        NodeId,
        tokio_tungstenite::WebSocketStream<
            tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>,
        >,
    ) {
        let mut ws = connect_ws(&format!("{base}/v1/control"), token)
            .await
            .unwrap();
        let Some(Ok(WsMsg::Text(chal))) = ws.next().await else {
            panic!("expected challenge");
        };
        let RelayControlServerMsg::Challenge { nonce_hex } =
            serde_json::from_str(&chal).unwrap()
        else {
            panic!("bad challenge");
        };
        let vk = sk.verifying_key();
        let node_id = NodeId::from_p256_verifying_key(vk);
        let sig = sign_relay_challenge(&nonce_hex, sk);
        let auth = RelayControlClientMsg::Auth {
            node_id,
            pubkey_hex: encode_hex(vk.to_encoded_point(false).as_bytes()),
            signature_hex: sig,
            cluster_room_id: room_id.to_owned(),
        };
        ws.send(WsMsg::Text(serde_json::to_string(&auth).unwrap().into()))
            .await
            .unwrap();
        let Some(Ok(WsMsg::Text(reply))) = ws.next().await else {
            panic!("expected auth reply");
        };
        assert_eq!(
            serde_json::from_str::<RelayControlServerMsg>(&reply).unwrap(),
            RelayControlServerMsg::Authenticated
        );
        (node_id, ws)
    }

    #[tokio::test]
    async fn relay_enforces_token_directory_and_blind_splice() {
        let token = "secret-relay-token-123";
        let (addr, handle) = spawn_for_test(
            "127.0.0.1:0".parse().unwrap(),
            PeerServerConfig {
                relay_token: Some(token.to_owned()),
            },
        )
        .await
        .unwrap();
        let base = format!("ws://{addr}");

        // Unauthorized client is rejected with 401.
        assert!(connect_ws(&format!("{base}/v1/control"), None).await.is_err());
        assert!(
            connect_ws(&format!("{base}/v1/control"), Some("wrong"))
                .await
                .is_err()
        );

        let cluster = ClusterKey::generate();
        let room = cluster.room_id();
        let sk_a = SigningKey::random(&mut rand::rngs::OsRng);
        let sk_b = SigningKey::random(&mut rand::rngs::OsRng);
        let (_id_a, mut ws_a) = auth_control(&base, Some(token), &sk_a, &room).await;
        let (id_b, mut ws_b) = auth_control(&base, Some(token), &sk_b, &room).await;

        // Publish encrypted directory blob from A -> B receives update.
        let sealed = cluster.seal_directory_blob(b"192.168.1.10:7682").unwrap();
        let pub_msg = RelayControlClientMsg::PublishEndpoints {
            ciphertext_b64: encode_base64(&sealed),
        };
        ws_a.send(WsMsg::Text(serde_json::to_string(&pub_msg).unwrap().into()))
            .await
            .unwrap();

        let Some(Ok(WsMsg::Text(dir_txt))) = ws_b.next().await else {
            panic!("expected directory push");
        };
        let RelayControlServerMsg::Directory { entries } =
            serde_json::from_str(&dir_txt).unwrap()
        else {
            panic!("expected directory variant");
        };
        assert_eq!(entries.len(), 1);
        let raw = velterm_core::mesh::decode_base64(&entries[0].ciphertext_b64).unwrap();
        assert_eq!(cluster.open_directory_blob(&raw).unwrap(), b"192.168.1.10:7682");

        // A requests Tier 2 blind relay to B.
        let req = RelayControlClientMsg::RequestRelay {
            target_node_id: id_b,
        };
        ws_a.send(WsMsg::Text(serde_json::to_string(&req).unwrap().into()))
            .await
            .unwrap();

        let Some(Ok(WsMsg::Text(ready_txt))) = ws_a.next().await else {
            panic!("expected RelayReady");
        };
        let RelayControlServerMsg::RelayReady { session_token, .. } =
            serde_json::from_str(&ready_txt).unwrap()
        else {
            panic!("expected RelayReady variant");
        };

        let Some(Ok(WsMsg::Text(inv_txt))) = ws_b.next().await else {
            panic!("expected RelayInvite");
        };
        let RelayControlServerMsg::RelayInvite {
            session_token: inv_tok,
            ..
        } = serde_json::from_str(&inv_txt).unwrap()
        else {
            panic!("expected RelayInvite variant");
        };
        assert_eq!(session_token, inv_tok);

        // Both open /v1/relay/{session_token} and exchange opaque bytes.
        let mut r_a = connect_ws(&format!("{base}/v1/relay/{session_token}"), Some(token))
            .await
            .unwrap();
        let mut r_b = connect_ws(&format!("{base}/v1/relay/{session_token}"), Some(token))
            .await
            .unwrap();

        r_a.send(WsMsg::Binary(b"inner-mtls-ciphertext".to_vec().into()))
            .await
            .unwrap();
        let Some(Ok(WsMsg::Binary(recv))) = r_b.next().await else {
            panic!("expected relayed binary frame");
        };
        assert_eq!(&recv[..], b"inner-mtls-ciphertext");

        // Reusing a single-use relay token closes immediately.
        let mut r_c = connect_ws(&format!("{base}/v1/relay/{session_token}"), Some(token))
            .await
            .unwrap();
        let next = r_c.next().await;
        assert!(matches!(next, None | Some(Ok(WsMsg::Close(_))) | Some(Err(_))));

        handle.abort();
    }

    #[tokio::test]
    async fn pairing_room_relays_two_parties_only() {
        let (addr, handle) = spawn_for_test(
            "127.0.0.1:0".parse().unwrap(),
            PeerServerConfig { relay_token: None },
        )
        .await
        .unwrap();
        let base = format!("ws://{addr}");
        let room = pairing_room_hash("42-amber-cedar");

        let mut p1 = connect_ws(&format!("{base}/v1/pair/{room}"), None)
            .await
            .unwrap();
        let mut p2 = connect_ws(&format!("{base}/v1/pair/{room}"), None)
            .await
            .unwrap();

        let Some(Ok(WsMsg::Text(r1))) = p1.next().await else {
            panic!("expected Ready 1");
        };
        let Some(Ok(WsMsg::Text(r2))) = p2.next().await else {
            panic!("expected Ready 2");
        };
        assert_eq!(
            serde_json::from_str::<PairRoomMsg>(&r1).unwrap(),
            PairRoomMsg::Ready {
                role: "initiator".into()
            }
        );
        assert_eq!(
            serde_json::from_str::<PairRoomMsg>(&r2).unwrap(),
            PairRoomMsg::Ready {
                role: "joiner".into()
            }
        );

        let m = PairRoomMsg::SpakeMsg {
            data_b64: "AAAA".into(),
        };
        p1.send(WsMsg::Text(serde_json::to_string(&m).unwrap().into()))
            .await
            .unwrap();
        let Some(Ok(WsMsg::Text(got))) = p2.next().await else {
            panic!("expected forwarded msg");
        };
        assert_eq!(serde_json::from_str::<PairRoomMsg>(&got).unwrap(), m);

        handle.abort();
    }

    #[tokio::test]
    async fn pairing_room_allows_unauth_joiner_only_when_auth_initiator_parked() {
        let (addr, handle) = spawn_for_test(
            "127.0.0.1:0".parse().unwrap(),
            PeerServerConfig {
                relay_token: Some("secret-token".into()),
            },
        )
        .await
        .unwrap();
        let base = format!("ws://{addr}");
        let room = pairing_room_hash("99-cobalt-prism");

        // Unauthenticated client cannot open a new room.
        assert!(connect_ws(&format!("{base}/v1/pair/{room}"), None)
            .await
            .is_err());

        // Authenticated initiator parks in the room.
        let mut p1 = connect_ws(&format!("{base}/v1/pair/{room}"), Some("secret-token"))
            .await
            .unwrap();
        // Give the initiator task a moment to insert into pair_rooms.
        tokio::time::sleep(Duration::from_millis(30)).await;

        // Unauthenticated joiner (e.g. brand-new iPhone scanning QR) can join that exact room.
        let mut p2 = connect_ws(&format!("{base}/v1/pair/{room}"), None)
            .await
            .unwrap();

        let Some(Ok(WsMsg::Text(r1))) = p1.next().await else {
            panic!("expected Ready 1");
        };
        let Some(Ok(WsMsg::Text(r2))) = p2.next().await else {
            panic!("expected Ready 2");
        };
        assert_eq!(
            serde_json::from_str::<PairRoomMsg>(&r1).unwrap(),
            PairRoomMsg::Ready {
                role: "initiator".into()
            }
        );
        assert_eq!(
            serde_json::from_str::<PairRoomMsg>(&r2).unwrap(),
            PairRoomMsg::Ready {
                role: "joiner".into()
            }
        );

        handle.abort();
    }

    #[tokio::test]
    async fn opaque_vault_blob_put_get_and_admission() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (addr, handle) = spawn_for_test(
            "127.0.0.1:0".parse().unwrap(),
            PeerServerConfig {
                relay_token: Some("vault-secret".to_owned()),
            },
        )
        .await
        .unwrap();
        let blob_id = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
        let payload = "opaque-chacha20poly1305-ciphertext-b64==";

        // PUT with valid bearer token
        let mut s = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req = format!(
            "PUT /v1/vault/{blob_id} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer vault-secret\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{payload}",
            payload.len()
        );
        s.write_all(req.as_bytes()).await.unwrap();
        let mut resp = String::new();
        s.read_to_string(&mut resp).await.unwrap();
        assert!(resp.starts_with("HTTP/1.1 204"), "unexpected PUT resp: {resp}");

        // GET without token -> 401
        let mut s2 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req2 = format!("GET /v1/vault/{blob_id} HTTP/1.1\r\nHost: {addr}\r\nConnection: close\r\n\r\n");
        s2.write_all(req2.as_bytes()).await.unwrap();
        let mut resp2 = String::new();
        s2.read_to_string(&mut resp2).await.unwrap();
        assert!(resp2.starts_with("HTTP/1.1 401"), "expected 401: {resp2}");

        // GET with valid token -> 200 + exact ciphertext
        let mut s3 = tokio::net::TcpStream::connect(addr).await.unwrap();
        let req3 = format!(
            "GET /v1/vault/{blob_id} HTTP/1.1\r\nHost: {addr}\r\nAuthorization: Bearer vault-secret\r\nConnection: close\r\n\r\n"
        );
        s3.write_all(req3.as_bytes()).await.unwrap();
        let mut resp3 = String::new();
        s3.read_to_string(&mut resp3).await.unwrap();
        assert!(resp3.starts_with("HTTP/1.1 200"), "expected 200: {resp3}");
        assert!(resp3.ends_with(payload), "payload mismatch: {resp3}");

        handle.abort();
    }
}
