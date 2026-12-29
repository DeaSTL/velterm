//! Dual-Gate mTLS 1.3 Peer Federation (`veltermd` mesh layer).
//!
//! Replaces OpenSSH `ControlMaster` federation (`remote.rs`) with:
//! - Self-signed Ed25519 X.509 Node identity (`NodeId = SHA-256(SPKI)`)
//! - Strict bilateral allowlist in `peers.toml` (`PeerRole::Peer` vs `PeerRole::Client`)
//! - Keyed LAN UDP discovery (`HMAC(cluster_key)`) + Tier 1 encrypted endpoint directory
//! - Happy-Eyeballs path race: Direct LAN/IP P2P first -> Tier 2 blind WSS relay fallback
//! - Background direct-LAN probe upgrading relayed `Watch` + `RPC/Media` back to P2P
//! - Connection-per-stream (`Watch`, reusable `RPC/Media`, on-demand `Attach`) with inner E2E mTLS
//! - 1-hop local-only `Watch` for `Peer` connections and transparent remote media forwarding

pub mod discovery;
pub mod identity;
pub mod relay_client;
pub mod tls;
pub mod trust;

use crate::gateway::gateway_filter;
use crate::ipc::{ConnDeps, connection};
use crate::mesh::discovery::{local_direct_endpoints, spawn_lan_discovery};
use crate::mesh::identity::{
    NodeIdentity, cluster_key_path, load_or_generate_cluster_key, node_key_path, save_cluster_key,
};
use crate::mesh::relay_client::{InboundRelayHandler, RelayHandle, run_spake2_pairing};
use crate::mesh::tls::{
    MeshStream, WsByteStream, build_tls_acceptor, build_tls_connector, mesh_server_name,
    peer_node_id_from_server_conn,
};
use crate::mesh::trust::TrustStore;
use anyhow::{Context, Result, bail};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Semaphore, broadcast, mpsc, watch};
use velterm_core::config::MeshConfig;
use velterm_core::mesh::{
    ClusterKey, NodeId, PairingBundle, PeerEntry, PeerRole, PendingPeer, build_pairing_qr_uri,
    generate_pairing_code, peers_toml_path,
};
use velterm_core::model::{
    Group, HostConnectionState, HostInfo, Session, SessionStatus, ToolInfo, is_local_host,
    normalize_host_id,
};
use velterm_core::protocol::{
    IPC_MAX_LINE_BYTES, MEDIA_MAX_BYTES, PROTOCOL_VERSION, PTY_FRAME_ERROR, Request, Response,
    encode_pty_frame,
};

const MAX_INBOUND_MESH_CONNS: usize = 128;
const DIRECT_RACE_TIMEOUT: Duration = Duration::from_millis(350);
const RELAY_UPGRADE_INTERVAL: Duration = Duration::from_secs(30);
const BACKOFF_INITIAL: Duration = Duration::from_secs(1);
const BACKOFF_MAX: Duration = Duration::from_secs(15);
const DEFAULT_RPC_TIMEOUT: Duration = Duration::from_secs(20);
const MEDIA_RPC_MAX_LINE_BYTES: usize = 40 * 1024 * 1024;
const NOTIFY_DEBOUNCE: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub enum MeshEvent {
    StateChanged,
    FocusSession {
        host_id: String,
        session_id: String,
    },
    SessionAlert {
        host_id: String,
        session_name: String,
        status: SessionStatus,
        summary: String,
    },
}

#[derive(Debug, Clone, Copy)]
enum PeerCmd {
    Connect,
    Disconnect,
    Shutdown,
}

#[derive(Default)]
struct PeerSnapshot {
    conn_state: HostConnectionState,
    error: Option<String>,
    via_relay: bool,
    home_dir: String,
    default_tool: String,
    groups: Vec<Group>,
    sessions: Vec<Session>,
    tools: Vec<ToolInfo>,
    protocol_version: Option<u32>,
}

struct PeerHandle {
    entry: PeerEntry,
    alias: String,
    snapshot: Arc<RwLock<PeerSnapshot>>,
    cmd_tx: mpsc::UnboundedSender<PeerCmd>,
    revoke_tx: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// Manages this Node's identity, `TrustStore`, inbound mTLS listener, LAN discovery, optional
/// zero-trust Relay client, and outbound Peer supervisors.
pub struct MeshManager {
    pub identity: NodeIdentity,
    pub local_name: String,
    pub cluster_key: Arc<RwLock<ClusterKey>>,
    cluster_key_file: Option<PathBuf>,
    pub trust: Arc<TrustStore>,
    pub config: RwLock<MeshConfig>,
    relay: RwLock<Option<RelayHandle>>,
    relay_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    listener_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    discovery_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    runtime_deps: RwLock<Option<(tokio_rustls::TlsAcceptor, ConnDeps)>>,
    bound_addr: RwLock<Option<SocketAddr>>,
    lan_seen_tx: broadcast::Sender<NodeId>,
    /// Per-peer revocation channels: flipping to `true` immediately drops active inbound &
    /// outbound streams for that `NodeId` on `untrust_peer()`.
    revocations: Mutex<HashMap<NodeId, watch::Sender<bool>>>,
    peers: RwLock<HashMap<String, PeerHandle>>,
    events_tx: mpsc::UnboundedSender<MeshEvent>,
}

impl MeshManager {
    /// Production constructor loading persistent `node.key`, `cluster.key`, and `peers.toml`.
    pub fn load(
        config: MeshConfig,
        default_name: String,
        events_tx: mpsc::UnboundedSender<MeshEvent>,
    ) -> Result<Arc<Self>> {
        tls::ensure_crypto_provider();
        let local_name = config
            .name
            .clone()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or(default_name);
        let identity = NodeIdentity::load_or_generate(&node_key_path(), &local_name)?;
        let ck_path = cluster_key_path();
        let ck = load_or_generate_cluster_key(&ck_path)?;
        let trust = Arc::new(TrustStore::load(peers_toml_path()));
        let (lan_seen_tx, _) = broadcast::channel(64);

        Ok(Arc::new(Self {
            identity,
            local_name,
            cluster_key: Arc::new(RwLock::new(ck)),
            cluster_key_file: Some(ck_path),
            trust,
            config: RwLock::new(config),
            relay: RwLock::new(None),
            relay_task: Mutex::new(None),
            listener_task: Mutex::new(None),
            discovery_task: Mutex::new(None),
            runtime_deps: RwLock::new(None),
            bound_addr: RwLock::new(None),
            lan_seen_tx,
            revocations: Mutex::new(HashMap::new()),
            peers: RwLock::new(HashMap::new()),
            events_tx,
        }))
    }

    /// Ephemeral in-memory constructor for integration tests.
    pub fn ephemeral(
        local_name: String,
        cluster_key: ClusterKey,
        config: MeshConfig,
        events_tx: mpsc::UnboundedSender<MeshEvent>,
    ) -> Result<Arc<Self>> {
        tls::ensure_crypto_provider();
        let identity = NodeIdentity::generate_ephemeral(&local_name)?;
        let (lan_seen_tx, _) = broadcast::channel(64);
        Ok(Arc::new(Self {
            identity,
            local_name,
            cluster_key: Arc::new(RwLock::new(cluster_key)),
            cluster_key_file: None,
            trust: Arc::new(TrustStore::in_memory()),
            config: RwLock::new(config),
            relay: RwLock::new(None),
            relay_task: Mutex::new(None),
            listener_task: Mutex::new(None),
            discovery_task: Mutex::new(None),
            runtime_deps: RwLock::new(None),
            bound_addr: RwLock::new(None),
            lan_seen_tx,
            revocations: Mutex::new(HashMap::new()),
            peers: RwLock::new(HashMap::new()),
            events_tx,
        }))
    }

    /// Starts the inbound mTLS TCP listener, optional LAN UDP discovery, optional Relay client,
    /// and syncs all trusted `Peer` supervisors from `peers.toml`.
    pub async fn start(self: &Arc<Self>, deps: ConnDeps) -> Result<Option<SocketAddr>> {
        let cfg = self
            .config
            .read()
            .map(|g| g.clone())
            .unwrap_or_default();
        if !cfg.enabled {
            return Ok(None);
        }

        let acceptor = build_tls_acceptor(&self.identity, Arc::clone(&self.trust))?;
        let listener = TcpListener::bind(&cfg.listen)
            .await
            .with_context(|| format!("failed to bind mesh mTLS listener on {}", cfg.listen))?;
        let bound = listener.local_addr()?;
        if let Ok(mut b) = self.bound_addr.write() {
            *b = Some(bound);
        }
        if let Ok(mut rd) = self.runtime_deps.write() {
            *rd = Some((acceptor.clone(), deps.clone()));
        }

        // 1. Spawn inbound mTLS TCP listener.
        let sem = Arc::new(Semaphore::new(MAX_INBOUND_MESH_CONNS));
        let me_listen = Arc::clone(self);
        let acc_listen = acceptor.clone();
        let deps_listen = deps.clone();
        let listen_handle = tokio::spawn(async move {
            loop {
                let Ok((stream, _peer_addr)) = listener.accept().await else {
                    continue;
                };
                let _ = stream.set_nodelay(true);
                let Ok(permit) = Arc::clone(&sem).try_acquire_owned() else {
                    drop(stream);
                    continue;
                };
                let acc = acc_listen.clone();
                let deps = deps_listen.clone();
                let me = Arc::clone(&me_listen);
                tokio::spawn(async move {
                    let _permit = permit;
                    let Ok(tls_stream) = acc.accept(stream).await else {
                        return;
                    };
                    let Some(peer_id) = peer_node_id_from_server_conn(tls_stream.get_ref().1)
                    else {
                        return;
                    };
                    me.serve_authenticated_stream(peer_id, tls_stream, deps)
                        .await;
                });
            }
        });
        if let Ok(mut guard) = self.listener_task.lock()
            && let Some(old) = guard.replace(listen_handle)
        {
            old.abort();
        }

        // 2. Spawn keyed LAN UDP discovery if enabled.
        if cfg.lan_discovery
            && let Some(disc_handle) = spawn_lan_discovery(
                self.identity.node_id,
                self.local_name.clone(),
                bound.port(),
                Arc::clone(&self.cluster_key),
                Arc::clone(&self.trust),
                self.lan_seen_tx.clone(),
            )
            && let Ok(mut guard) = self.discovery_task.lock()
            && let Some(old) = guard.replace(disc_handle)
        {
            old.abort();
        }

        // 3. Spawn optional Tier 1 / Tier 2 Relay client if `relay_url` is configured.
        if let Some(relay_url) = cfg.relay_url.clone().filter(|s| !s.trim().is_empty()) {
            self.start_relay_client(relay_url, cfg.relay_token.clone(), bound.port(), acceptor, deps);
        }

        // 4. Sync outbound Peer supervisors.
        self.sync_peers();
        Ok(Some(bound))
    }

    fn start_relay_client(
        self: &Arc<Self>,
        relay_url: String,
        relay_token: Option<String>,
        mesh_port: u16,
        acceptor: tokio_rustls::TlsAcceptor,
        deps: ConnDeps,
    ) {
        let local_addrs = local_direct_endpoints(mesh_port);
        let me_relay = Arc::clone(self);
        let on_inbound: InboundRelayHandler = Arc::new(move |claimed_id, ws_stream| {
            let acc = acceptor.clone();
            let deps = deps.clone();
            let me = Arc::clone(&me_relay);
            tokio::spawn(async move {
                let Ok(tls_stream) = acc.accept(ws_stream).await else {
                    return;
                };
                let Some(actual_id) = peer_node_id_from_server_conn(tls_stream.get_ref().1) else {
                    return;
                };
                if actual_id != claimed_id {
                    return;
                }
                me.serve_authenticated_stream(actual_id, tls_stream, deps)
                    .await;
            });
        });

        let (handle, task) = RelayHandle::spawn(
            relay_url,
            relay_token,
            self.identity.clone(),
            self.local_name.clone(),
            local_addrs,
            Arc::clone(&self.cluster_key),
            Arc::clone(&self.trust),
            on_inbound,
        );
        if let Ok(mut r) = self.relay.write() {
            *r = Some(handle);
        }
        if let Ok(mut t) = self.relay_task.lock()
            && let Some(old) = t.replace(task)
        {
            old.abort();
        }
    }

    async fn serve_authenticated_stream<S>(&self, peer_id: NodeId, stream: S, deps: ConnDeps)
    where
        S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
    {
        let Some(entry) = self.trust.get(&peer_id) else {
            return;
        };
        let mut revoke_rx = self.subscribe_revocation(peer_id);
        let (read, write) = tokio::io::split(stream);
        // 1-hop local-only Watch for Peer daemons; full view allowed for thin Clients (veltermapp).
        let local_only_watch = entry.role == PeerRole::Peer;
        let filter = if entry.role == PeerRole::Client {
            mesh_client_filter
        } else {
            gateway_filter
        };
        let event_rx = deps.subscribe_events();
        let conn_fut = connection(
            read,
            write,
            deps.with_local_only_watch(local_only_watch),
            event_rx,
            filter,
        );
        tokio::select! {
            _ = conn_fut => {}
            _ = wait_revoked(&mut revoke_rx) => {}
        }
    }

    fn subscribe_revocation(&self, peer_id: NodeId) -> watch::Receiver<bool> {
        let Ok(mut map) = self.revocations.lock() else {
            let (_tx, rx) = watch::channel(false);
            return rx;
        };
        map.entry(peer_id)
            .or_insert_with(|| watch::channel(false).0)
            .subscribe()
    }

    fn trigger_revocation(&self, peer_id: NodeId) {
        if let Ok(mut map) = self.revocations.lock()
            && let Some(tx) = map.remove(&peer_id)
        {
            let _ = tx.send(true);
        }
    }

    pub fn bound_addr(&self) -> Option<SocketAddr> {
        self.bound_addr.read().ok().and_then(|g| *g)
    }

    pub fn relay_url(&self) -> Option<String> {
        self.config.read().ok().and_then(|g| g.relay_url.clone())
    }

    pub fn cluster_key_hex(&self) -> String {
        self.cluster_key
            .read()
            .map(|g| g.to_hex())
            .unwrap_or_default()
    }

    /// Manually rotates `cluster.key` (e.g. after a stolen device) and re-publishes to Relay.
    pub fn rotate_cluster_key(&self) -> Result<String> {
        let new_key = ClusterKey::generate();
        if let Some(ref path) = self.cluster_key_file {
            save_cluster_key(path, &new_key)?;
        }
        let room_id = new_key.room_id();
        if let Ok(mut guard) = self.cluster_key.write() {
            *guard = new_key;
        }
        if let Ok(guard) = self.relay.read()
            && let Some(ref relay) = *guard
        {
            relay.trigger_publish();
        }
        Ok(room_id)
    }

    /// Synchronizes outbound Peer supervisor tasks with all `PeerRole::Peer` entries in `TrustStore`.
    pub fn sync_peers(self: &Arc<Self>) {
        let desired: HashMap<String, PeerEntry> = self
            .trust
            .all_trusted()
            .into_iter()
            .filter(|e| e.role == PeerRole::Peer && e.node_id != self.identity.node_id)
            .map(|e| (normalize_host_id(&e.name), e))
            .collect();

        let mut changed = false;
        if let Ok(mut guard) = self.peers.write() {
            let remove_keys: Vec<String> = guard
                .iter()
                .filter(|(k, h)| match desired.get(*k) {
                    None => true,
                    Some(d) => d.node_id != h.entry.node_id,
                })
                .map(|(k, _)| k.clone())
                .collect();
            for k in remove_keys {
                if let Some(handle) = guard.remove(&k) {
                    let _ = handle.revoke_tx.send(true);
                    let _ = handle.cmd_tx.send(PeerCmd::Shutdown);
                    handle.task.abort();
                    changed = true;
                }
            }

            for (alias, entry) in desired {
                if let Some(existing) = guard.get_mut(&alias) {
                    existing.entry = entry;
                    let _ = existing.cmd_tx.send(PeerCmd::Connect);
                    continue;
                }
                let snapshot = Arc::new(RwLock::new(PeerSnapshot {
                    conn_state: HostConnectionState::Connecting,
                    ..Default::default()
                }));
                let (cmd_tx, cmd_rx) = mpsc::unbounded_channel();
                let (revoke_tx, revoke_rx) = watch::channel(false);
                let me = Arc::clone(self);
                let snap_clone = Arc::clone(&snapshot);
                let alias_clone = alias.clone();
                let entry_clone = entry.clone();
                let task = tokio::spawn(async move {
                    me.run_peer_supervisor(alias_clone, entry_clone, snap_clone, cmd_rx, revoke_rx)
                        .await;
                });
                guard.insert(
                    alias.clone(),
                    PeerHandle {
                        entry,
                        alias,
                        snapshot,
                        cmd_tx,
                        revoke_tx,
                        task,
                    },
                );
                changed = true;
            }
        }
        if changed {
            let _ = self.events_tx.send(MeshEvent::StateChanged);
        }
    }

    /// Trusts a peer directly (used by pairing, approval, and tests) and starts its supervisor.
    pub fn trust_peer(self: &Arc<Self>, entry: PeerEntry) -> Result<PeerEntry, String> {
        let saved = self.trust.upsert_trusted(entry)?;
        self.sync_peers();
        Ok(saved)
    }

    /// Approves a passive pending in-cluster Node into `peers.toml`.
    pub fn approve_pending_peer(
        self: &Arc<Self>,
        query: &str,
        role: PeerRole,
    ) -> Result<PeerEntry, String> {
        let saved = self.trust.approve_pending(query, role)?;
        self.sync_peers();
        Ok(saved)
    }

    /// Immediately revokes a peer: deletes from `peers.toml`, aborts outbound supervisor, and
    /// drops all live inbound/outbound streams for that `NodeId`.
    pub fn untrust_peer(self: &Arc<Self>, query: &str) -> Result<Option<PeerEntry>, String> {
        let removed = self.trust.remove_trusted(query)?;
        if let Some(ref entry) = removed {
            self.trigger_revocation(entry.node_id);
            self.sync_peers();
        }
        Ok(removed)
    }

    pub fn connect_peer(&self, query: &str) -> Result<(), String> {
        let key = normalize_host_id(query);
        let guard = self.peers.read().map_err(|_| "peers lock poisoned".to_owned())?;
        let Some(handle) = guard.get(&key) else {
            return Err(format!("unknown peer '{query}'"));
        };
        let _ = handle.cmd_tx.send(PeerCmd::Connect);
        Ok(())
    }

    pub fn disconnect_peer(&self, query: &str) -> Result<(), String> {
        let key = normalize_host_id(query);
        let guard = self.peers.read().map_err(|_| "peers lock poisoned".to_owned())?;
        let Some(handle) = guard.get(&key) else {
            return Err(format!("unknown peer '{query}'"));
        };
        let _ = handle.cmd_tx.send(PeerCmd::Disconnect);
        Ok(())
    }

    pub fn has_peer(&self, host_id: &str) -> bool {
        let key = normalize_host_id(host_id);
        self.peers
            .read()
            .map(|g| g.contains_key(&key))
            .unwrap_or(false)
    }

    /// Builds a pairing code + QR URI for starting one-step SPAKE2 pairing over the configured Relay.
    pub fn prepare_pairing_invite(&self) -> (String, String) {
        let code = generate_pairing_code();
        let port = self
            .bound_addr()
            .map(|a| a.port())
            .unwrap_or(velterm_core::mesh::DEFAULT_MESH_PORT);
        let addrs = local_direct_endpoints(port);
        let relay = self.relay_url();
        let qr = build_pairing_qr_uri(
            &self.identity.node_id,
            &self.local_name,
            &code,
            relay.as_deref(),
            &addrs,
        );
        (code, qr)
    }

    /// Runs a full one-step SPAKE2 pairing over Tier 1 Relay, updating `cluster_key` & `relay_url`
    /// (when joining) and pinning the remote peer in `peers.toml`.
    pub async fn complete_spake2_pairing(
        self: &Arc<Self>,
        code: &str,
        relay_url_override: Option<String>,
        relay_token_override: Option<String>,
        send_cluster_secrets: bool,
    ) -> Result<(PeerEntry, String)> {
        let cfg = self.config.read().map(|g| g.clone()).unwrap_or_default();
        let relay_url = relay_url_override
            .or(cfg.relay_url)
            .ok_or_else(|| anyhow::anyhow!("no relay_url configured for SPAKE2 pairing"))?;
        let relay_token = relay_token_override.or(cfg.relay_token);

        let port = self
            .bound_addr()
            .map(|a| a.port())
            .unwrap_or(velterm_core::mesh::DEFAULT_MESH_PORT);
        let local_bundle = PairingBundle {
            node_id: self.identity.node_id,
            name: self.local_name.clone(),
            role: PeerRole::Peer,
            addrs: local_direct_endpoints(port),
            cluster_key_hex: send_cluster_secrets.then(|| self.cluster_key_hex()),
            relay_url: send_cluster_secrets.then(|| relay_url.clone()),
            relay_token: if send_cluster_secrets {
                relay_token.clone()
            } else {
                None
            },
        };

        let (peer_bundle, sas) =
            run_spake2_pairing(&relay_url, relay_token.as_deref(), code, local_bundle).await?;

        // If we are the joiner and received a ClusterKey, adopt & persist it.
        if let Some(ref ck_hex) = peer_bundle.cluster_key_hex
            && let Ok(ck) = ClusterKey::from_hex(ck_hex)
        {
            if let Some(ref path) = self.cluster_key_file {
                let _ = save_cluster_key(path, &ck);
            }
            if let Ok(mut g) = self.cluster_key.write() {
                *g = ck;
            }
        }
        if (peer_bundle.relay_url.is_some() || peer_bundle.relay_token.is_some())
            && let Ok(mut c) = self.config.write()
        {
            if let Some(u) = peer_bundle.relay_url.clone() {
                c.relay_url = Some(u);
            }
            if let Some(t) = peer_bundle.relay_token.clone() {
                c.relay_token = Some(t);
            }
        }
        // If pairing bootstrapped a Relay URL on a Node that started without one, spin up
        // the Tier 1/Tier 2 Relay client immediately (no daemon restart needed).
        if let Some(new_relay_url) = peer_bundle.relay_url.filter(|s| !s.trim().is_empty())
            && let Ok(rd) = self.runtime_deps.read()
            && let Some((ref acceptor, ref deps)) = *rd
        {
            let tok = self.config.read().ok().and_then(|c| c.relay_token.clone());
            self.start_relay_client(new_relay_url, tok, port, acceptor.clone(), deps.clone());
        }

        let entry = PeerEntry {
            name: peer_bundle.name,
            node_id: peer_bundle.node_id,
            role: peer_bundle.role,
            endpoints: peer_bundle.addrs,
            color: None,
            trusted_at: None,
        };
        let saved = self
            .trust_peer(entry)
            .map_err(|e| anyhow::anyhow!("{e}"))?;
        Ok((saved, sas))
    }

    /// Happy-Eyeballs dialer: races Direct LAN/known endpoints for `DIRECT_RACE_TIMEOUT`, then
    /// seamlessly falls back to a Tier 2 blind Relay stream — running inner E2E mTLS 1.3 pinned
    /// to `target_id` on whichever path wins.
    pub async fn dial_peer_stream(&self, target_id: NodeId) -> Result<MeshStream> {
        let connector = build_tls_connector(&self.identity, target_id)?;
        let endpoints = self.trust.candidate_endpoints(&target_id);

        if !endpoints.is_empty()
            && let Ok(tcp) = race_direct_tcp(&endpoints, DIRECT_RACE_TIMEOUT).await
        {
            let tls = connector
                .connect(mesh_server_name(), tcp)
                .await
                .context("direct mTLS handshake failed")?;
            return Ok(MeshStream::Direct(tls));
        }

        // Direct failed or no endpoints known -> try Tier 2 blind Relay fallback.
        let relay = self.relay.read().ok().and_then(|g| g.clone());
        let Some(relay) = relay else {
            bail!(
                "peer {} unreachable directly and no Relay is configured",
                target_id.short()
            );
        };
        let ws_pipe: WsByteStream = relay.open_relay_stream(target_id).await?;
        let tls = connector
            .connect(mesh_server_name(), ws_pipe)
            .await
            .context("relayed inner E2E mTLS handshake failed")?;
        Ok(MeshStream::Relayed(tls))
    }

    async fn try_direct_peer_stream(&self, target_id: NodeId) -> Result<MeshStream> {
        let endpoints = self.trust.candidate_endpoints(&target_id);
        if endpoints.is_empty() {
            bail!("no direct endpoints");
        }
        let connector = build_tls_connector(&self.identity, target_id)?;
        let tcp = race_direct_tcp(&endpoints, DIRECT_RACE_TIMEOUT).await?;
        let tls = connector
            .connect(mesh_server_name(), tcp)
            .await
            .context("direct upgrade mTLS failed")?;
        Ok(MeshStream::Direct(tls))
    }

    async fn run_peer_supervisor(
        self: Arc<Self>,
        alias: String,
        entry: PeerEntry,
        snapshot: Arc<RwLock<PeerSnapshot>>,
        mut cmd_rx: mpsc::UnboundedReceiver<PeerCmd>,
        mut revoke_rx: watch::Receiver<bool>,
    ) {
        let mut backoff = BACKOFF_INITIAL;
        let mut want_connected = true;
        let mut last_notified: HashMap<String, (SessionStatus, Instant)> = HashMap::new();

        loop {
            if *revoke_rx.borrow() {
                break;
            }
            if !want_connected {
                if let Ok(mut s) = snapshot.write() {
                    s.conn_state = HostConnectionState::Offline;
                    s.via_relay = false;
                }
                let _ = self.events_tx.send(MeshEvent::StateChanged);
                tokio::select! {
                    cmd = cmd_rx.recv() => match cmd {
                        Some(PeerCmd::Connect) => { want_connected = true; backoff = BACKOFF_INITIAL; }
                        Some(PeerCmd::Disconnect) => {}
                        Some(PeerCmd::Shutdown) | None => break,
                    },
                    _ = wait_revoked(&mut revoke_rx) => break,
                }
                continue;
            }

            if let Ok(mut s) = snapshot.write() {
                s.conn_state = if s.sessions.is_empty() {
                    HostConnectionState::Connecting
                } else {
                    HostConnectionState::Reconnecting
                };
            }
            let _ = self.events_tx.send(MeshEvent::StateChanged);

            let stream = tokio::select! {
                res = self.dial_peer_stream(entry.node_id) => res,
                cmd = cmd_rx.recv() => match cmd {
                    Some(PeerCmd::Disconnect) => { want_connected = false; continue; }
                    Some(PeerCmd::Shutdown) | None => break,
                    Some(PeerCmd::Connect) => continue,
                },
                _ = wait_revoked(&mut revoke_rx) => break,
            };

            let stream = match stream {
                Ok(s) => {
                    backoff = BACKOFF_INITIAL;
                    s
                }
                Err(e) => {
                    if let Ok(mut s) = snapshot.write() {
                        s.conn_state = HostConnectionState::Offline;
                        s.error = Some(e.to_string());
                        s.via_relay = false;
                    }
                    let _ = self.events_tx.send(MeshEvent::StateChanged);
                    tokio::select! {
                        () = tokio::time::sleep(backoff) => {
                            backoff = (backoff * 2).min(BACKOFF_MAX);
                        }
                        cmd = cmd_rx.recv() => match cmd {
                            Some(PeerCmd::Connect) => { backoff = BACKOFF_INITIAL; }
                            Some(PeerCmd::Disconnect) => { want_connected = false; }
                            Some(PeerCmd::Shutdown) | None => break,
                        },
                        _ = wait_revoked(&mut revoke_rx) => break,
                    }
                    continue;
                }
            };

            let mut via_relay = stream.is_relayed();
            let mut active_stream = stream;
            let mut lan_rx = self.lan_seen_tx.subscribe();
            let mut upgrade_tick = tokio::time::interval(RELAY_UPGRADE_INTERVAL);
            upgrade_tick.tick().await;

            'watch_session: loop {
                if let Ok(mut s) = snapshot.write() {
                    s.via_relay = via_relay;
                    s.error = None;
                }
                let (read, mut write) = tokio::io::split(active_stream);
                let Ok(mut req_line) = serde_json::to_vec(&Request::Watch) else {
                    break 'watch_session;
                };
                req_line.push(b'\n');
                if write.write_all(&req_line).await.is_err() || write.flush().await.is_err() {
                    break 'watch_session;
                }

                let mut reader = BufReader::new(read);
                let mut upgraded: Option<MeshStream> = None;

                loop {
                    tokio::select! {
                        line_res = read_bounded_async_line(&mut reader, IPC_MAX_LINE_BYTES) => {
                            match line_res {
                                Ok(Some(line)) => {
                                    if let Ok(resp) = serde_json::from_str::<Response>(&line) {
                                        self.handle_watch_response(
                                            &alias,
                                            &snapshot,
                                            resp,
                                            &mut last_notified,
                                        );
                                    }
                                }
                                _ => break,
                            }
                        }
                        // Background upgrade from Tier 2 Relay back to Direct LAN!
                        _ = upgrade_tick.tick(), if via_relay => {
                            if let Ok(direct) = self.try_direct_peer_stream(entry.node_id).await {
                                upgraded = Some(direct);
                                break;
                            }
                        }
                        seen = lan_rx.recv(), if via_relay => {
                            if seen == Ok(entry.node_id)
                                && let Ok(direct) = self.try_direct_peer_stream(entry.node_id).await
                            {
                                upgraded = Some(direct);
                                break;
                            }
                        }
                        cmd = cmd_rx.recv() => match cmd {
                            Some(PeerCmd::Disconnect) => {
                                want_connected = false;
                                break 'watch_session;
                            }
                            Some(PeerCmd::Shutdown) | None => return,
                            Some(PeerCmd::Connect) => {}
                        },
                        _ = wait_revoked(&mut revoke_rx) => return,
                    }
                }

                if let Some(direct) = upgraded {
                    via_relay = false;
                    active_stream = direct;
                    continue 'watch_session;
                }
                break 'watch_session;
            }
        }
    }

    fn handle_watch_response(
        &self,
        alias: &str,
        snapshot: &Arc<RwLock<PeerSnapshot>>,
        resp: Response,
        last_notified: &mut HashMap<String, (SessionStatus, Instant)>,
    ) {
        match resp {
            Response::Status(status) => {
                let mut changed = false;
                if let Ok(mut s) = snapshot.write() {
                    let next_protocol_version = Some(status.protocol_version);
                    let (next_conn_state, next_error) = if status.protocol_version > 0
                        && status.protocol_version < PROTOCOL_VERSION
                    {
                        (
                            HostConnectionState::VersionMismatch,
                            Some(format!(
                                "peer runs protocol v{} (local requires v{})",
                                status.protocol_version, PROTOCOL_VERSION
                            )),
                        )
                    } else {
                        (HostConnectionState::Connected, None)
                    };

                    // Keep only remote peer's own local groups & sessions (belt-and-suspenders 1-hop).
                    let next_groups: Vec<Group> = status
                        .groups
                        .into_iter()
                        .filter(|g| is_local_host(&g.host_id))
                        .map(|mut g| {
                            g.host_id = alias.to_owned();
                            g
                        })
                        .collect();

                    let mut new_sessions = Vec::new();
                    for mut sess in status
                        .sessions
                        .into_iter()
                        .filter(|s| is_local_host(s.effective_host()))
                    {
                        sess.host_id = alias.to_owned();
                        if matches!(
                            sess.status,
                            SessionStatus::Waiting | SessionStatus::Finished
                        ) {
                            let now = Instant::now();
                            let should_notify = match last_notified.get(&sess.id) {
                                Some((prev, at)) => {
                                    *prev != sess.status
                                        || now.duration_since(*at) >= NOTIFY_DEBOUNCE
                                }
                                None => false,
                            };
                            if should_notify {
                                let _ = self.events_tx.send(MeshEvent::SessionAlert {
                                    host_id: alias.to_owned(),
                                    session_name: sess.name.clone(),
                                    status: sess.status,
                                    summary: sess.summary.clone(),
                                });
                            }
                            last_notified.insert(sess.id.clone(), (sess.status, now));
                        }
                        new_sessions.push(sess);
                    }

                    if s.protocol_version != next_protocol_version
                        || s.conn_state != next_conn_state
                        || s.error != next_error
                        || s.home_dir != status.home_dir
                        || s.default_tool != status.default_tool
                        || s.tools != status.tools
                        || s.groups != next_groups
                        || s.sessions != new_sessions
                    {
                        s.protocol_version = next_protocol_version;
                        s.conn_state = next_conn_state;
                        s.error = next_error;
                        s.home_dir = status.home_dir;
                        s.default_tool = status.default_tool;
                        s.tools = status.tools;
                        s.groups = next_groups;
                        s.sessions = new_sessions;
                        changed = true;
                    }
                }
                if changed {
                    let _ = self.events_tx.send(MeshEvent::StateChanged);
                }
            }
            Response::FocusSession { session_id, .. } => {
                let _ = self.events_tx.send(MeshEvent::FocusSession {
                    host_id: alias.to_owned(),
                    session_id,
                });
            }
            _ => {}
        }
    }

    /// Returns `HostInfo` entries for all trusted `Peer` Nodes (preserving existing UI/iOS schema).
    pub fn host_infos(&self) -> Vec<HostInfo> {
        let Ok(guard) = self.peers.read() else {
            return Vec::new();
        };
        let mut out: Vec<HostInfo> = guard
            .values()
            .map(|h| {
                let snap = h.snapshot.read().ok();
                let (state, error, home_dir, tools, default_tool) = match snap {
                    Some(s) => {
                        let err = s.error.clone().or_else(|| {
                            (s.conn_state == HostConnectionState::Connected && s.via_relay)
                                .then(|| "via relay".to_owned())
                        });
                        (
                            s.conn_state,
                            err,
                            s.home_dir.clone(),
                            s.tools.clone(),
                            s.default_tool.clone(),
                        )
                    }
                    None => (
                        HostConnectionState::Offline,
                        None,
                        String::new(),
                        Vec::new(),
                        String::new(),
                    ),
                };
                HostInfo {
                    id: h.alias.clone(),
                    ssh: h.entry.node_id.short(),
                    state,
                    error,
                    home_dir,
                    tools,
                    default_tool,
                    color: h.entry.color.clone(),
                    auto_connect: true,
                    config_managed: false,
                }
            })
            .collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    pub fn merged_remote_groups_and_sessions(&self) -> (Vec<Group>, Vec<Session>) {
        let Ok(guard) = self.peers.read() else {
            return (Vec::new(), Vec::new());
        };
        let mut groups = Vec::new();
        let mut sessions = Vec::new();
        for h in guard.values() {
            if let Ok(s) = h.snapshot.read() {
                groups.extend(s.groups.iter().cloned());
                sessions.extend(s.sessions.iter().cloned());
            }
        }
        (groups, sessions)
    }

    pub fn find_remote_session_host(&self, target: &str) -> Result<Option<(String, String)>, String> {
        let Ok(guard) = self.peers.read() else {
            return Ok(None);
        };
        let mut hits: Vec<(String, String)> = Vec::new();
        for h in guard.values() {
            if let Ok(s) = h.snapshot.read()
                && let Some(sess) = s
                    .sessions
                    .iter()
                    .find(|sess| sess.id == target || sess.name.eq_ignore_ascii_case(target))
            {
                hits.push((h.alias.clone(), sess.id.clone()));
            }
        }
        match hits.len() {
            0 => Ok(None),
            1 => Ok(hits.into_iter().next()),
            _ => {
                let names: Vec<&str> = hits.iter().map(|(h, _)| h.as_str()).collect();
                Err(format!(
                    "ambiguous session '{target}' exists on multiple peers: {}",
                    names.join(", ")
                ))
            }
        }
    }

    pub fn find_remote_group_host(&self, group_id: &str) -> Result<Option<(String, String)>, String> {
        let Ok(guard) = self.peers.read() else {
            return Ok(None);
        };
        let mut hits: Vec<(String, String)> = Vec::new();
        for h in guard.values() {
            if let Ok(s) = h.snapshot.read()
                && let Some(grp) = s
                    .groups
                    .iter()
                    .find(|g| g.id == group_id || g.name.eq_ignore_ascii_case(group_id))
            {
                hits.push((h.alias.clone(), grp.id.clone()));
            }
        }
        match hits.len() {
            0 => Ok(None),
            1 => Ok(hits.into_iter().next()),
            _ => {
                let names: Vec<&str> = hits.iter().map(|(h, _)| h.as_str()).collect();
                Err(format!(
                    "ambiguous group '{group_id}' exists on multiple peers: {}",
                    names.join(", ")
                ))
            }
        }
    }

    pub fn find_remote_group_id_by_name(&self, host_id: &str, name: &str) -> Option<String> {
        let key = normalize_host_id(host_id);
        let guard = self.peers.read().ok()?;
        let handle = guard.get(&key)?;
        let snap = handle.snapshot.read().ok()?;
        snap.groups
            .iter()
            .find(|g| g.name.eq_ignore_ascii_case(name))
            .map(|g| g.id.clone())
    }

    /// Forwards a single JSON-lines RPC (including `ListMedia` / `GetMedia`) over an E2E mTLS
    /// stream to the Peer identified by `host_id`.
    pub async fn forward_rpc(&self, host_id: &str, req: Request) -> Response {
        let key = normalize_host_id(host_id);
        let node_id = match self.peers.read() {
            Ok(g) => match g.get(&key) {
                Some(h) => h.entry.node_id,
                None => return Response::error(format!("unknown peer '{host_id}'")),
            },
            Err(_) => return Response::error("mesh lock poisoned"),
        };
        let max_line = if matches!(req, Request::GetMedia { .. }) {
            MEDIA_RPC_MAX_LINE_BYTES
        } else {
            IPC_MAX_LINE_BYTES
        };

        let rpc_timeout = if matches!(req, Request::AiRenameSessions { .. }) {
            Duration::from_secs(90)
        } else {
            DEFAULT_RPC_TIMEOUT
        };

        let fut = async {
            let mut stream = self.dial_peer_stream(node_id).await?;
            let mut line = serde_json::to_vec(&req)?;
            line.push(b'\n');
            stream.write_all(&line).await?;
            stream.flush().await?;
            let mut reader = BufReader::new(stream);
            let Some(reply) = read_bounded_async_line(&mut reader, max_line).await? else {
                bail!("peer closed connection before replying");
            };
            let mut resp: Response = serde_json::from_str(&reply)?;
            tag_response_host(&mut resp, &key);
            Ok::<Response, anyhow::Error>(resp)
        };

        match tokio::time::timeout(rpc_timeout, fut).await {
            Ok(Ok(resp)) => resp,
            Ok(Err(e)) => Response::error(format!("peer '{host_id}': {e}")),
            Err(_) => Response::error(format!("peer '{host_id}' timed out")),
        }
    }

    /// Forwards `Request::GetMedia` over a Peer's mTLS stream, streaming the JSON `MediaData`
    /// header followed by exact raw image bytes straight into `client_write`.
    pub async fn proxy_get_media<W>(
        &self,
        host_id: &str,
        session_id: &str,
        media_id: &str,
        client_write: &mut W,
    ) -> std::io::Result<()>
    where
        W: AsyncWrite + Unpin,
    {
        let key = normalize_host_id(host_id);
        let Some(node_id) = self
            .peers
            .read()
            .ok()
            .and_then(|g| g.get(&key).map(|h| h.entry.node_id))
        else {
            let line = serde_json::to_vec(&Response::error(format!("unknown peer '{host_id}'")))
                .unwrap_or_default();
            client_write.write_all(&line).await?;
            client_write.write_all(b"\n").await?;
            return client_write.flush().await;
        };

        let mut stream = match self.dial_peer_stream(node_id).await {
            Ok(s) => s,
            Err(e) => {
                let line = serde_json::to_vec(&Response::error(format!("peer '{host_id}': {e}")))
                    .unwrap_or_default();
                client_write.write_all(&line).await?;
                client_write.write_all(b"\n").await?;
                return client_write.flush().await;
            }
        };

        let req = Request::GetMedia {
            host_id: None,
            session_id: session_id.to_owned(),
            id: media_id.to_owned(),
        };
        if let Ok(mut req_line) = serde_json::to_vec(&req) {
            req_line.push(b'\n');
            stream.write_all(&req_line).await?;
            stream.flush().await?;
        }
        let mut reader = BufReader::new(stream);
        let Some(header_line) = read_bounded_async_line(&mut reader, IPC_MAX_LINE_BYTES).await?
        else {
            let line = serde_json::to_vec(&Response::error("peer closed before media header"))
                .unwrap_or_default();
            client_write.write_all(&line).await?;
            client_write.write_all(b"\n").await?;
            return client_write.flush().await;
        };
        let Ok(resp) = serde_json::from_str::<Response>(&header_line) else {
            let line = serde_json::to_vec(&Response::error("invalid media header from peer"))
                .unwrap_or_default();
            client_write.write_all(&line).await?;
            client_write.write_all(b"\n").await?;
            return client_write.flush().await;
        };
        match resp {
            Response::MediaData { bytes, .. } if bytes <= MEDIA_MAX_BYTES => {
                client_write.write_all(header_line.as_bytes()).await?;
                client_write.write_all(b"\n").await?;
                let mut limited = reader.take(bytes);
                let copied = tokio::io::copy(&mut limited, client_write).await?;
                if copied != bytes {
                    return Err(std::io::Error::new(
                        std::io::ErrorKind::UnexpectedEof,
                        "remote peer truncated media payload",
                    ));
                }
                client_write.flush().await
            }
            Response::Error { .. } => {
                client_write.write_all(header_line.as_bytes()).await?;
                client_write.write_all(b"\n").await?;
                client_write.flush().await
            }
            _ => {
                let line = serde_json::to_vec(&Response::error("unexpected media reply from peer"))
                    .unwrap_or_default();
                client_write.write_all(&line).await?;
                client_write.write_all(b"\n").await?;
                client_write.flush().await
            }
        }
    }

    /// Streams a remote `Request::Attach` bidirectionally over a dedicated E2E mTLS connection.
    #[allow(clippy::too_many_arguments)]
    pub async fn proxy_attach<R, W>(
        &self,
        host_id: &str,
        session_id: &str,
        cols: u16,
        rows: u16,
        xpixel: u16,
        ypixel: u16,
        mirror: bool,
        mut client_read: R,
        mut client_write: W,
        pre_buf: Vec<u8>,
    ) -> std::io::Result<()>
    where
        R: AsyncRead + Unpin + Send,
        W: AsyncWrite + Unpin + Send,
    {
        let key = normalize_host_id(host_id);
        let Some(node_id) = self
            .peers
            .read()
            .ok()
            .and_then(|g| g.get(&key).map(|h| h.entry.node_id))
        else {
            let mut frame = Vec::new();
            encode_pty_frame(
                &mut frame,
                PTY_FRAME_ERROR,
                format!("unknown peer '{host_id}'").as_bytes(),
            );
            let _ = client_write.write_all(&frame).await;
            return Ok(());
        };

        let stream = match self.dial_peer_stream(node_id).await {
            Ok(s) => s,
            Err(e) => {
                let mut frame = Vec::new();
                encode_pty_frame(
                    &mut frame,
                    PTY_FRAME_ERROR,
                    format!("peer '{host_id}': {e}").as_bytes(),
                );
                let _ = client_write.write_all(&frame).await;
                return Ok(());
            }
        };

        let (mut peer_read, mut peer_write) = tokio::io::split(stream);
        let attach_req = Request::Attach {
            host_id: None,
            session_id: session_id.to_owned(),
            cols,
            rows,
            xpixel,
            ypixel,
            mirror,
        };
        if let Ok(mut line) = serde_json::to_vec(&attach_req) {
            line.push(b'\n');
            if peer_write.write_all(&line).await.is_err() {
                return Ok(());
            }
            if !pre_buf.is_empty() && peer_write.write_all(&pre_buf).await.is_err() {
                return Ok(());
            }
            let _ = peer_write.flush().await;
        }

        let mut revoke_rx = self.subscribe_revocation(node_id);
        let c_to_p = async {
            let mut buf = [0u8; 16 * 1024];
            loop {
                match client_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if peer_write.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        let _ = peer_write.flush().await;
                    }
                }
            }
        };
        let p_to_c = async {
            let mut buf = [0u8; 32 * 1024];
            loop {
                match peer_read.read(&mut buf).await {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        if client_write.write_all(&buf[..n]).await.is_err() {
                            break;
                        }
                        let _ = client_write.flush().await;
                    }
                }
            }
        };

        tokio::select! {
            () = c_to_p => {}
            () = p_to_c => {}
            () = wait_revoked(&mut revoke_rx) => {}
        }
        Ok(())
    }

    pub async fn shutdown_all(&self) {
        if let Ok(mut g) = self.listener_task.lock()
            && let Some(h) = g.take()
        {
            h.abort();
        }
        if let Ok(mut g) = self.discovery_task.lock()
            && let Some(h) = g.take()
        {
            h.abort();
        }
        if let Ok(mut g) = self.relay_task.lock()
            && let Some(h) = g.take()
        {
            h.abort();
        }
        let handles: Vec<tokio::task::JoinHandle<()>> = match self.peers.write() {
            Ok(mut g) => g
                .drain()
                .map(|(_, h)| {
                    let _ = h.revoke_tx.send(true);
                    let _ = h.cmd_tx.send(PeerCmd::Shutdown);
                    h.task.abort();
                    h.task
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        for h in handles {
            let _ = h.await;
        }
    }

    pub fn pending_peers(&self) -> Vec<PendingPeer> {
        self.trust.pending_peers()
    }
}

async fn race_direct_tcp(endpoints: &[String], timeout: Duration) -> Result<TcpStream> {
    let mut set = tokio::task::JoinSet::new();
    for ep in endpoints {
        let ep = ep.clone();
        set.spawn(async move {
            let stream = TcpStream::connect(&ep).await?;
            let _ = stream.set_nodelay(true);
            Ok::<TcpStream, std::io::Error>(stream)
        });
    }
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);
    loop {
        tokio::select! {
            () = &mut deadline => {
                set.abort_all();
                bail!("direct TCP connect timed out");
            }
            joined = set.join_next() => {
                match joined {
                    Some(Ok(Ok(stream))) => {
                        set.abort_all();
                        return Ok(stream);
                    }
                    Some(_) => continue,
                    None => bail!("all direct endpoints failed"),
                }
            }
        }
    }
}

async fn wait_revoked(rx: &mut watch::Receiver<bool>) {
    loop {
        if *rx.borrow() {
            return;
        }
        if rx.changed().await.is_err() {
            std::future::pending::<()>().await;
        }
    }
}

/// Request policy for mTLS-authenticated `PeerRole::Client` nodes (e.g. `veltermapp` on iPhone):
/// allows all session/media work plus cluster status & peer approval/revocation, while still
/// preventing remote daemon shutdown (`Quit`), desktop window control, or cluster key rotation.
fn mesh_client_filter(req: &Request) -> Result<(), &'static str> {
    match req {
        Request::Mux { request, .. } => {
            if matches!(request.as_ref(), Request::Mux { .. }) {
                Err("nested mux requests are not allowed")
            } else {
                mesh_client_filter(request)
            }
        }
        Request::MeshStatus | Request::PeerApprove { .. } | Request::PeerUntrust { .. } => Ok(()),
        other => gateway_filter(other),
    }
}

fn tag_response_host(resp: &mut Response, host_id: &str) {
    match resp {
        Response::Session(s) => s.host_id = host_id.to_owned(),
        Response::Group(g) => g.host_id = host_id.to_owned(),
        Response::AiRenamed { host_id: h, .. } => *h = host_id.to_owned(),
        Response::Status(st) => {
            for g in &mut st.groups {
                if is_local_host(&g.host_id) {
                    g.host_id = host_id.to_owned();
                }
            }
            for s in &mut st.sessions {
                if is_local_host(s.effective_host()) {
                    s.host_id = host_id.to_owned();
                }
            }
        }
        _ => {}
    }
}

async fn read_bounded_async_line<R: AsyncRead + Unpin>(
    reader: &mut BufReader<R>,
    max_bytes: usize,
) -> std::io::Result<Option<String>> {
    let mut buf = Vec::new();
    let mut too_long = false;
    loop {
        let available = reader.fill_buf().await?;
        if available.is_empty() {
            if buf.is_empty() || too_long {
                return Ok(None);
            }
            break;
        }
        if let Some(nl) = available.iter().position(|&b| b == b'\n') {
            if !too_long {
                if buf.len().saturating_add(nl) > max_bytes {
                    too_long = true;
                } else {
                    buf.extend_from_slice(&available[..nl]);
                }
            }
            reader.consume(nl + 1);
            if too_long {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "response line exceeded max bytes",
                ));
            }
            break;
        } else {
            let len = available.len();
            if !too_long {
                if buf.len().saturating_add(len) > max_bytes {
                    too_long = true;
                    buf.clear();
                } else {
                    buf.extend_from_slice(available);
                }
            }
            reader.consume(len);
        }
    }
    if buf.last() == Some(&b'\r') {
        buf.pop();
    }
    String::from_utf8(buf)
        .map(Some)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ipc::{Hub, Reply};
    use crate::media::MediaLibrary;
    use crate::pty::PtyManager;
    use velterm_core::model::{DaemonStatus, LOCAL_HOST_ID};

    type TestNodeHarness = (
        ConnDeps,
        Arc<Hub>,
        mpsc::Receiver<(Request, Reply)>,
        Arc<PtyManager>,
    );

    fn make_test_deps(
        node_name: &str,
        media: Option<Arc<MediaLibrary>>,
    ) -> TestNodeHarness {
        let pty = PtyManager::new(mpsc::unbounded_channel().0);
        let mut init = DaemonStatus {
            protocol_version: PROTOCOL_VERSION,
            ..DaemonStatus::default()
        };
        init.sessions.push(Session {
            id: format!("sess-{node_name}"),
            name: format!("work-{node_name}"),
            host_id: LOCAL_HOST_ID.to_owned(),
            group_id: String::new(),
            tool: "shell".into(),
            directory: "/tmp".into(),
            agent_session_id: None,
            worktree_branch: None,
            worktree_repo: None,
            status: SessionStatus::Idle,
            summary: String::new(),
            archived: false,
            created_at: 0,
            updated_at: 0,
            media_count: 0,
            media_revision: 0,
        });
        let sock_dir = std::env::temp_dir().join(format!(
            "velterm-mesh-hub-{node_name}-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&sock_dir);
        let crate::ipc::Claim::Ours(hub) =
            crate::ipc::claim_at(sock_dir.join("test.sock")).unwrap()
        else {
            panic!("expected Claim::Ours");
        };
        hub.publish_status(init);
        let (req_tx, req_rx) = mpsc::channel(32);
        let deps = hub.conn_deps(req_tx, Arc::clone(&pty), None, media);
        (deps, hub, req_rx, pty)
    }

    #[tokio::test]
    async fn direct_mtls_and_tier2_blind_relay_federation_and_revocation() {
        // 1. Spawn a real zero-trust velterm-peer Relay with admission token.
        let relay_token = "mesh-test-relay-token";
        let (relay_addr, relay_handle) = velterm_peer::spawn_for_test(
            "127.0.0.1:0".parse().unwrap(),
            velterm_peer::PeerServerConfig {
                relay_token: Some(relay_token.to_owned()),
            },
        )
        .await
        .unwrap();
        let relay_url = format!("ws://{relay_addr}");
        let cluster = ClusterKey::generate();

        // 2. Spin up Node B ("mac-studio") with a real IPC loop + MediaLibrary.
        let media_dir = std::env::temp_dir().join(format!(
            "velterm-mesh-media-test-{}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&media_dir);
        let (media_b, _media_updates) =
            MediaLibrary::start(crate::media::MediaPaths::under(&media_dir));
        let media_b = Arc::new(media_b);
        let (deps_b, _hub_b, mut rx_b, _pty_b) =
            make_test_deps("mac-studio", Some(Arc::clone(&media_b)));
        tokio::spawn(async move {
            while let Some((req, reply)) = rx_b.recv().await {
                let resp = match req {
                    Request::CreateGroup {
                        name, directory, ..
                    } => Response::Group(Box::new(Group {
                        id: "grp-1".into(),
                        name,
                        directory,
                        host_id: LOCAL_HOST_ID.into(),
                        collapsed: false,
                    })),
                    _ => Response::ok("ok"),
                };
                reply.send(resp);
            }
        });

        let (ev_tx_b, _ev_rx_b) = mpsc::unbounded_channel();
        let mesh_b = MeshManager::ephemeral(
            "mac-studio".into(),
            cluster.clone(),
            MeshConfig {
                enabled: true,
                listen: "127.0.0.1:0".into(),
                name: Some("mac-studio".into()),
                relay_url: Some(relay_url.clone()),
                relay_token: Some(relay_token.to_owned()),
                lan_discovery: false,
            },
            ev_tx_b,
        )
        .unwrap();
        let bound_b = mesh_b.start(deps_b).await.unwrap().unwrap();

        // 3. Spin up Node A ("linux-dev") connected to the same Relay.
        let (deps_a, _hub_a, _rx_a, _pty_a) = make_test_deps("linux-dev", None);
        let (ev_tx_a, _ev_rx_a) = mpsc::unbounded_channel();
        let mesh_a = MeshManager::ephemeral(
            "linux-dev".into(),
            cluster.clone(),
            MeshConfig {
                enabled: true,
                listen: "127.0.0.1:0".into(),
                name: Some("linux-dev".into()),
                relay_url: Some(relay_url.clone()),
                relay_token: Some(relay_token.to_owned()),
                lan_discovery: false,
            },
            ev_tx_a,
        )
        .unwrap();
        let _bound_a = mesh_a.start(deps_a).await.unwrap().unwrap();

        // 4. Test one-step SPAKE2 pairing over Tier 1 /v1/pair/{room}!
        let code = generate_pairing_code();
        let ma = Arc::clone(&mesh_a);
        let mb = Arc::clone(&mesh_b);
        let c1 = code.clone();
        let c2 = code.clone();
        let (pair_a, pair_b) = tokio::join!(
            ma.complete_spake2_pairing(&c1, None, None, true),
            mb.complete_spake2_pairing(&c2, None, None, false),
        );
        let (entry_b_on_a, sas_a) = pair_a.unwrap();
        let (entry_a_on_b, sas_b) = pair_b.unwrap();
        assert_eq!(sas_a, sas_b, "both peers must derive identical 6-digit SAS");
        assert_eq!(entry_b_on_a.node_id, mesh_b.identity.node_id);
        assert_eq!(entry_a_on_b.node_id, mesh_a.identity.node_id);

        // Give Relay /v1/control a brief moment to register both nodes.
        // Force NO direct endpoints on A -> B so traffic MUST use Tier 2 blind WSS relay!
        mesh_a
            .trust_peer(PeerEntry {
                name: "mac-studio".into(),
                node_id: mesh_b.identity.node_id,
                role: PeerRole::Peer,
                endpoints: Vec::new(),
                color: None,
                trusted_at: None,
            })
            .unwrap();

        // Wait until A's Watch over Tier 2 Blind Relay connects and aggregates B's session!
        let deadline = Instant::now() + Duration::from_secs(6);
        let mut connected_via_relay = false;
        while Instant::now() < deadline {
            let infos = mesh_a.host_infos();
            let (_, sessions) = mesh_a.merged_remote_groups_and_sessions();
            if infos
                .iter()
                .any(|h| h.id == "mac-studio" && h.state == HostConnectionState::Connected)
                && sessions.iter().any(|s| s.id == "sess-mac-studio")
            {
                connected_via_relay = true;
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(
            connected_via_relay,
            "Node A must federate with Node B via Tier 2 blind WSS relay with E2E mTLS"
        );

        // Forward an RPC (`CreateGroup`) over the blind relay + inner mTLS!
        let resp = mesh_a
            .forward_rpc(
                "mac-studio",
                Request::CreateGroup {
                    host_id: None,
                    name: "MeshGroup".into(),
                    directory: String::new(),
                },
            )
            .await;
        match resp {
            Response::Group(g) => {
                assert_eq!(g.name, "MeshGroup");
                assert_eq!(g.host_id, "mac-studio");
            }
            other => panic!("expected Response::Group, got {other:?}"),
        }

        // Forward remote `ListMedia` over mTLS!
        let media_resp = mesh_a
            .forward_rpc(
                "mac-studio",
                Request::ListMedia {
                    host_id: None,
                    session_id: "sess-mac-studio".into(),
                },
            )
            .await;
        match media_resp {
            Response::Media { session_id, items } => {
                assert_eq!(session_id, "sess-mac-studio");
                assert!(items.is_empty());
            }
            other => panic!("expected Response::Media, got {other:?}"),
        }

        // Verify capability filter: remote peer MUST NOT be able to Quit Node B!
        let quit_resp = mesh_a.forward_rpc("mac-studio", Request::Quit).await;
        assert!(matches!(quit_resp, Response::Error { .. }));

        // Now give Node A the direct loopback endpoint and verify Direct P2P mTLS wins!
        mesh_a
            .trust_peer(PeerEntry {
                name: "mac-studio".into(),
                node_id: mesh_b.identity.node_id,
                role: PeerRole::Peer,
                endpoints: vec![bound_b.to_string()],
                color: None,
                trusted_at: None,
            })
            .unwrap();
        let direct_stream = mesh_a.dial_peer_stream(mesh_b.identity.node_id).await.unwrap();
        assert!(
            !direct_stream.is_relayed(),
            "Happy-Eyeballs dialer must prefer Direct P2P when reachable"
        );
        drop(direct_stream);

        // Revocation: untrusting Node A on Node B immediately blocks subsequent connections!
        mesh_b.untrust_peer("linux-dev").unwrap();
        let after_revoke = mesh_a
            .forward_rpc(
                "mac-studio",
                Request::CreateGroup {
                    host_id: None,
                    name: "Blocked".into(),
                    directory: String::new(),
                },
            )
            .await;
        assert!(
            matches!(after_revoke, Response::Error { .. }),
            "revoked peer must be rejected by mTLS verifier, got {after_revoke:?}"
        );

        mesh_a.shutdown_all().await;
        mesh_b.shutdown_all().await;
        relay_handle.abort();
        let _ = std::fs::remove_dir_all(&media_dir);
    }
}
