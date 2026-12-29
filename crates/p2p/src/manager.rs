//! Resilient per-host 1:N P2P connection manager (`HostConnectionManager`):
//!
//! - 5-tier parallel P2P route racing (merges dynamically discovered LAN / directory routes)
//! - 15s keepalive `Ping`/`Pong` heartbeat with 5s timeout to detect half-open sockets after sleep
//! - Exponential-backoff auto-reconnect (`500ms -> 1s -> 2s -> 4s -> 8s -> 15s`)
//! - Paired `(seq, event_log_id)` cursor tracking + automatic `Watch` replay on reconnect
//! - Zero-drop background direct promotion when connected over `RouteKind::BlindRelay`

use crate::client::{HostClient, RemoteHostHandle};
use crate::lan::classify_endpoint;
use crate::racer::race_routes;
use crate::relay::{dial_blind_relay, fetch_relay_directory};
use crate::tls::DeviceIdentity;
use crate::{HostProfile, HostRequest, HostResponse, HostRoute, RouteKind};
use std::collections::HashMap;
use std::str::FromStr;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use velterm_core::mesh::{ClusterKey, NodeId};

const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const PONG_TIMEOUT: Duration = Duration::from_secs(5);
const DIRECT_PROMOTE_INTERVAL: Duration = Duration::from_secs(20);
const MAX_BACKOFF_MS: u64 = 15_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConnPhase {
    Connecting,
    Connected,
    Reconnecting { attempt: u32 },
    Offline,
}

#[derive(Debug, Clone)]
pub struct HostLinkState {
    pub host_id: String,
    pub label: String,
    pub node_id: String,
    pub phase: ConnPhase,
    pub route_kind: Option<RouteKind>,
    pub route_label: String,
    pub endpoint: Option<String>,
    pub rtt_ms: f32,
    pub reconnects: u32,
    pub accent_rgba: u32,
}

#[derive(Debug)]
pub enum HostManagerEvent {
    LinkChanged(HostLinkState),
    Response {
        host_id: String,
        response: HostResponse,
    },
}

#[derive(Debug)]
enum ManagerCtrl {
    Send(HostRequest),
    AddRoutes(Vec<HostRoute>),
    ForceReconnect,
    Shutdown,
}

/// Cloneable handle to send requests, inject discovered routes, or trigger reconnect on a host.
#[derive(Clone, Debug)]
pub struct ManagedHostHandle {
    ctrl_tx: mpsc::UnboundedSender<ManagerCtrl>,
}

impl ManagedHostHandle {
    pub fn send(&self, req: HostRequest) -> anyhow::Result<()> {
        self.ctrl_tx
            .send(ManagerCtrl::Send(req))
            .map_err(|_| anyhow::anyhow!("host manager stopped"))
    }

    pub fn add_routes(&self, routes: Vec<HostRoute>) {
        let _ = self.ctrl_tx.send(ManagerCtrl::AddRoutes(routes));
    }

    pub fn force_reconnect(&self) {
        let _ = self.ctrl_tx.send(ManagerCtrl::ForceReconnect);
    }

    pub fn shutdown(&self) {
        let _ = self.ctrl_tx.send(ManagerCtrl::Shutdown);
    }
}

/// Spawns a persistent, auto-reconnecting P2P/Blind-Relay connection actor for `profile`.
pub fn spawn_host_manager(
    profile: HostProfile,
    identity: Arc<DeviceIdentity>,
    cluster_key: Arc<ClusterKey>,
    relay_token: Option<String>,
    event_tx: mpsc::UnboundedSender<HostManagerEvent>,
) -> ManagedHostHandle {
    let (ctrl_tx, mut ctrl_rx) = mpsc::unbounded_channel::<ManagerCtrl>();

    tokio::spawn(async move {
        let mut routes = profile.routes.clone();
        let mut cursors: HashMap<String, (i64, String)> = HashMap::new();
        let mut reconnects = 0u32;
        let mut backoff_ms = 500u64;
        let mut ever_connected = false;
        let mut pending_outbound: Vec<HostRequest> = Vec::new();

        'outer: loop {
            let phase = if ever_connected {
                ConnPhase::Reconnecting {
                    attempt: reconnects + 1,
                }
            } else {
                ConnPhase::Connecting
            };
            let _ = event_tx.send(HostManagerEvent::LinkChanged(HostLinkState {
                host_id: profile.host_id.clone(),
                label: profile.label.clone(),
                node_id: profile.node_id.clone(),
                phase,
                route_kind: None,
                route_label: if ever_connected {
                    "Reconnecting".to_owned()
                } else {
                    "Connecting".to_owned()
                },
                endpoint: None,
                rtt_ms: 0.0,
                reconnects,
                accent_rgba: profile.accent_rgba,
            }));

            // Refresh encrypted Tier 1 directory from any configured relay route to learn fresh LAN/Tailscale IPs
            if let Some(relay_ep) = routes
                .iter()
                .find(|r| r.kind == RouteKind::BlindRelay)
                .map(|r| r.endpoint.clone())
                && let Ok(entries) = fetch_relay_directory(
                    &relay_ep,
                    relay_token.as_deref(),
                    &identity,
                    &cluster_key,
                    Duration::from_secs(2),
                )
                .await
                && let Ok(target_nid) = NodeId::from_str(&profile.node_id)
            {
                for rec in entries {
                    if rec.node_id == target_nid {
                        for ep in rec.addrs {
                            if !routes.iter().any(|r| r.endpoint == ep) {
                                routes.push(HostRoute {
                                    kind: classify_endpoint(&ep),
                                    endpoint: ep,
                                });
                            }
                        }
                    }
                }
            }

            // Race all known routes (direct P2P gets 500ms head-start over BlindRelay)
            let connect_res = connect_best_route(
                &routes,
                &profile.node_id,
                &identity,
                &cluster_key,
                relay_token.as_deref(),
            )
            .await;

            let Some((won_route, rtt_ms, mut handle, mut resp_rx)) = connect_res else {
                let _ = event_tx.send(HostManagerEvent::LinkChanged(HostLinkState {
                    host_id: profile.host_id.clone(),
                    label: profile.label.clone(),
                    node_id: profile.node_id.clone(),
                    phase: ConnPhase::Offline,
                    route_kind: None,
                    route_label: "Offline".to_owned(),
                    endpoint: None,
                    rtt_ms: 0.0,
                    reconnects,
                    accent_rgba: profile.accent_rgba,
                }));

                // Sleep with exponential backoff, waking early on ForceReconnect or new LAN routes
                let wait = tokio::time::sleep(Duration::from_millis(backoff_ms));
                tokio::pin!(wait);
                loop {
                    tokio::select! {
                        () = &mut wait => break,
                        cmd = ctrl_rx.recv() => match cmd {
                            Some(ManagerCtrl::Shutdown) | None => break 'outer,
                            Some(ManagerCtrl::ForceReconnect) => {
                                backoff_ms = 500;
                                break;
                            }
                            Some(ManagerCtrl::AddRoutes(extra)) => {
                                let mut added = false;
                                for r in extra {
                                    if !routes.iter().any(|e| e.endpoint == r.endpoint) {
                                        routes.push(r);
                                        added = true;
                                    }
                                }
                                if added {
                                    backoff_ms = 500;
                                    break;
                                }
                            }
                            Some(ManagerCtrl::Send(req)) => {
                                if pending_outbound.len() < 32 {
                                    pending_outbound.push(req);
                                }
                            }
                        }
                    }
                }
                backoff_ms = (backoff_ms * 2).min(MAX_BACKOFF_MS);
                continue;
            };

            if ever_connected {
                reconnects += 1;
            }
            ever_connected = true;
            backoff_ms = 500;

            let mut active_route = won_route;
            let mut active_rtt_ms = rtt_ms;
            emit_connected(
                &event_tx,
                &profile,
                &active_route,
                active_rtt_ms,
                reconnects,
            );

            // Bootstrap session: Ping + Accounts + Threads + Watch delta replay for active cursors
            let _ = handle.send(HostRequest::Ping);
            let _ = handle.send(HostRequest::ListAccounts);
            let _ = handle.send(HostRequest::ListThreads);
            for (tid, (last_seq, log_id)) in &cursors {
                let _ = handle.send(HostRequest::Watch {
                    thread_id: tid.clone(),
                    after_seq: *last_seq,
                    event_log_id: Some(log_id.clone()),
                });
            }
            for req in pending_outbound.drain(..) {
                let _ = handle.send(req);
            }

            let mut hb_tick = tokio::time::interval(HEARTBEAT_INTERVAL);
            hb_tick.reset();
            let mut promote_tick = tokio::time::interval(DIRECT_PROMOTE_INTERVAL);
            promote_tick.reset();
            let mut awaiting_pong_since: Option<Instant> = None;

            loop {
                tokio::select! {
                    _ = hb_tick.tick() => {
                        if let Some(sent_at) = awaiting_pong_since
                            && sent_at.elapsed() >= PONG_TIMEOUT
                        {
                            // Half-open dead connection detected (sleep / Wi-Fi roam)
                            break;
                        }
                        awaiting_pong_since = Some(Instant::now());
                        if handle.send(HostRequest::Ping).is_err() {
                            break;
                        }
                    }
                    _ = promote_tick.tick(), if active_route.kind == RouteKind::BlindRelay => {
                        // Zero-drop background direct promotion!
                        let direct_only: Vec<HostRoute> = routes
                            .iter()
                            .filter(|r| r.kind.is_direct())
                            .cloned()
                            .collect();
                        if !direct_only.is_empty()
                            && let Some((new_route, new_rtt, new_h, new_rx)) = connect_best_route(
                                &direct_only,
                                &profile.node_id,
                                &identity,
                                &cluster_key,
                                relay_token.as_deref(),
                            )
                            .await
                        {
                            active_route = new_route;
                            active_rtt_ms = new_rtt;
                            handle = new_h;
                            resp_rx = new_rx;
                            awaiting_pong_since = None;
                            for (tid, (last_seq, log_id)) in &cursors {
                                let _ = handle.send(HostRequest::Watch {
                                    thread_id: tid.clone(),
                                    after_seq: *last_seq,
                                    event_log_id: Some(log_id.clone()),
                                });
                            }
                            emit_connected(
                                &event_tx,
                                &profile,
                                &active_route,
                                active_rtt_ms,
                                reconnects,
                            );
                        }
                    }
                    resp_opt = resp_rx.recv() => {
                        let Some(resp) = resp_opt else {
                            break;
                        };
                        match &resp {
                            HostResponse::Pong { .. } => {
                                if let Some(sent_at) = awaiting_pong_since.take() {
                                    active_rtt_ms = sent_at.elapsed().as_secs_f32() * 1000.0;
                                    emit_connected(
                                        &event_tx,
                                        &profile,
                                        &active_route,
                                        active_rtt_ms,
                                        reconnects,
                                    );
                                }
                            }
                            HostResponse::EventDelta {
                                seq,
                                event_log_id,
                                thread_id,
                                ..
                            } if *seq > 0 => {
                                cursors.insert(thread_id.clone(), (*seq, event_log_id.clone()));
                            }
                            HostResponse::SnapshotRequired { .. } => {
                                cursors.clear();
                                let _ = handle.send(HostRequest::ListThreads);
                            }
                            _ => {}
                        }
                        if event_tx
                            .send(HostManagerEvent::Response {
                                host_id: profile.host_id.clone(),
                                response: resp,
                            })
                            .is_err()
                        {
                            break 'outer;
                        }
                    }
                    cmd = ctrl_rx.recv() => match cmd {
                        Some(ManagerCtrl::Shutdown) | None => break 'outer,
                        Some(ManagerCtrl::ForceReconnect) => break,
                        Some(ManagerCtrl::AddRoutes(extra)) => {
                            for r in extra {
                                if !routes.iter().any(|e| e.endpoint == r.endpoint) {
                                    routes.push(r);
                                }
                            }
                        }
                        Some(ManagerCtrl::Send(req)) => {
                            if handle.send(req).is_err() {
                                break;
                            }
                        }
                    }
                }
            }
        }
    });

    ManagedHostHandle { ctrl_tx }
}

fn emit_connected(
    tx: &mpsc::UnboundedSender<HostManagerEvent>,
    profile: &HostProfile,
    route: &HostRoute,
    rtt_ms: f32,
    reconnects: u32,
) {
    let _ = tx.send(HostManagerEvent::LinkChanged(HostLinkState {
        host_id: profile.host_id.clone(),
        label: profile.label.clone(),
        node_id: profile.node_id.clone(),
        phase: ConnPhase::Connected,
        route_kind: Some(route.kind),
        route_label: format!("{} (mTLS)", route.kind.short_label()),
        endpoint: Some(route.endpoint.clone()),
        rtt_ms,
        reconnects,
        accent_rgba: profile.accent_rgba,
    }));
}

async fn connect_best_route(
    routes: &[HostRoute],
    expected_node_id: &str,
    identity: &DeviceIdentity,
    cluster_key: &ClusterKey,
    relay_token: Option<&str>,
) -> Option<(
    HostRoute,
    f32,
    RemoteHostHandle,
    mpsc::UnboundedReceiver<HostResponse>,
)> {
    let won = race_routes(routes).await?;
    let t0 = Instant::now();
    if won.route.kind == RouteKind::BlindRelay {
        let target_nid = NodeId::from_str(expected_node_id).ok()?;
        let room = cluster_key.room_id();
        let duplex = dial_blind_relay(
            &won.route.endpoint,
            relay_token,
            identity,
            &room,
            target_nid,
            Duration::from_secs(4),
        )
        .await
        .ok()?;
        let cli = HostClient::connect_over_io(
            duplex,
            expected_node_id,
            identity,
            Duration::from_secs(4),
        )
        .await
        .ok()?;
        let (h, rx) = cli.into_session();
        Some((won.route, t0.elapsed().as_secs_f32() * 1000.0, h, rx))
    } else {
        let cli = HostClient::connect(
            &won.route.endpoint,
            expected_node_id,
            identity,
            Duration::from_secs(3),
        )
        .await
        .ok()?;
        let (h, rx) = cli.into_session();
        Some((won.route, won.rtt_ms, h, rx))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::client::read_bounded_line;
    use crate::tls::build_server_config;
    use std::collections::HashSet;
    use tokio::io::{AsyncWriteExt, BufReader};
    use tokio::net::TcpListener;
    use tokio_rustls::TlsAcceptor;
    use velterm_harness::NormalizedEvent;

    #[tokio::test]
    async fn manager_auto_reconnects_and_replays_watch_cursor() {
        let dir = std::env::temp_dir().join(format!(
            "velterm-mgr-test-{}",
            velterm_harness::next_id("m")
        ));
        let srv_id = DeviceIdentity::load_or_generate(&dir.join("srv"), "box").unwrap();
        let cli_id = Arc::new(DeviceIdentity::load_or_generate(&dir.join("cli"), "mac").unwrap());
        let ck = Arc::new(ClusterKey::generate());

        let mut pinned = HashSet::new();
        pinned.insert(cli_id.node_id);
        let acceptor = TlsAcceptor::from(build_server_config(&srv_id, pinned).unwrap());

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let (watch_tx, mut watch_rx) = mpsc::unbounded_channel::<(String, i64, Option<String>)>();

        let srv_task = tokio::spawn(async move {
            let mut tls_conns = 0usize;
            while let Ok((tcp, _)) = listener.accept().await {
                let Ok(mut tls) = acceptor.accept(tcp).await else {
                    // Ignore plain TCP probe connections from 5-tier route racer
                    continue;
                };
                tls_conns += 1;
                if tls_conns == 1 {
                    let (r, mut w) = tokio::io::split(&mut tls);
                    let mut br = BufReader::new(r);
                    let _ = read_bounded_line(&mut br, 4096).await;
                    let delta = HostResponse::EventDelta {
                        seq: 42,
                        event_log_id: "log_abc".to_owned(),
                        thread_id: "thr_99".to_owned(),
                        event: NormalizedEvent::TextDelta {
                            turn_id: "t1".to_owned(),
                            item_id: "i1".to_owned(),
                            chunk: "hi".to_owned(),
                        },
                    };
                    let mut s = serde_json::to_string(&delta).unwrap();
                    s.push('\n');
                    let _ = w.write_all(s.as_bytes()).await;
                    let _ = w.flush().await;
                    tokio::time::sleep(Duration::from_millis(60)).await;
                    // Drop connection 1 to simulate Wi-Fi drop!
                } else {
                    let (r, _w) = tokio::io::split(&mut tls);
                    let mut br = BufReader::new(r);
                    for _ in 0..8 {
                        let Ok(line) = read_bounded_line(&mut br, 4096).await else {
                            break;
                        };
                        if line.is_empty() {
                            break;
                        }
                        if let Ok(HostRequest::Watch {
                            thread_id,
                            after_seq,
                            event_log_id,
                        }) = serde_json::from_str::<HostRequest>(line.trim())
                        {
                            let _ = watch_tx.send((thread_id, after_seq, event_log_id));
                            return;
                        }
                    }
                }
            }
        });

        let profile = HostProfile {
            host_id: "box".to_owned(),
            label: "box".to_owned(),
            node_id: srv_id.node_id.to_canonical(),
            routes: vec![HostRoute {
                kind: RouteKind::Loopback,
                endpoint: addr.to_string(),
            }],
            accent_rgba: 0x4ade_80ff,
        };
        let (ev_tx, mut ev_rx) = mpsc::unbounded_channel();
        let mgr = spawn_host_manager(profile, cli_id, ck, None, ev_tx);

        // Drain events while awaiting reconnect Watch cursor
        let drain = tokio::spawn(async move { while ev_rx.recv().await.is_some() {} });

        let replayed = tokio::time::timeout(Duration::from_secs(5), watch_rx.recv())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            replayed,
            ("thr_99".to_owned(), 42, Some("log_abc".to_owned()))
        );

        mgr.shutdown();
        drain.abort();
        let _ = srv_task.await;
        let _ = std::fs::remove_dir_all(&dir);
    }
}
