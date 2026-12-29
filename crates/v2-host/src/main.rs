//! `velterm-hostd` — Standalone, zero-mesh Velterm v2 Host Daemon.
//!
//! Accepts direct P2P TLS 1.3 mTLS connections (bilateral P-256 SPKI pinned) AND optional
//! zero-trust `velterm-peer` Tier 2 blind WebSocket relay pipes (carrying identical inner
//! end-to-end TLS 1.3 mTLS) from Vellum desktop (`velterm-v2`) and native iOS (`veltermapp`).

mod pty;
mod service;

use anyhow::{Context, Result};
use base64::Engine;
use clap::{Parser, Subcommand};
use pty::RemotePty;
use service::{ServiceSpec, install_service, print_status, uninstall_service};
use std::collections::HashMap;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncBufReadExt, AsyncRead, AsyncWrite, AsyncWriteExt, BufReader};
use tokio::net::TcpListener;
use tokio_rustls::TlsAcceptor;
use velterm_core::mesh::{NodeId, PairingBundle, PeerRole, build_pairing_qr_uri, generate_pairing_code};
use velterm_harness::accounts::{
    IsolatedAccount, accounts_config_path, add_isolated_account_at, isolated_accounts_root,
    load_or_init_accounts, remove_account_at,
};
use velterm_harness::auth::{login_account, logout_account, probe_account_auth};
use velterm_harness::checkpoints::{
    capture_checkpoint, diff_between_refs, is_git_repo, live_working_diff,
    safe_rewind_to_checkpoint,
};
use velterm_harness::models::discover_account_models;
use velterm_harness::quota::poll_account_quotas;
use velterm_harness::store::VeltermStore;
use velterm_harness::{HarnessSession, NormalizedEvent, TurnRequest, open_session_for_account};
use velterm_p2p::lan::{
    default_discovery_port, detect_local_routes, run_lan_beacon_broadcaster,
};
use velterm_p2p::pair::run_spake2_pairing;
use velterm_p2p::relay::{run_host_relay_listener, seal_host_endpoint_record};
use velterm_p2p::tls::{DeviceIdentity, PinnedClientStore, build_server_config_live};
use velterm_p2p::vault::load_or_generate_cluster_key;
use velterm_p2p::{DEFAULT_HOST_PORT, HostRequest, HostResponse};

#[derive(Parser, Debug)]
#[command(name = "velterm-hostd", about = "Standalone zero-mesh Velterm v2 host daemon")]
struct Args {
    /// Listen address for direct P2P TLS 1.3 mTLS connections.
    #[arg(long, default_value_t = format!("0.0.0.0:{DEFAULT_HOST_PORT}"))]
    listen: String,
    /// Human-readable host identifier advertised to clients.
    #[arg(long, default_value = "host")]
    host_id: String,
    /// Optional pinned client P-256 SPKI fingerprints (`sha256:<hex>`). Empty allows initial pairing.
    #[arg(long = "allow-client")]
    allow_clients: Vec<String>,
    /// Optional `velterm-peer` blind fallback relay WebSocket URL (e.g. `wss://peer.example.com`).
    #[arg(long)]
    relay: Option<String>,
    /// Optional `VELTERM_RELAY_TOKEN` bearer token for the blind fallback relay.
    #[arg(long)]
    relay_token: Option<String>,
    /// Optional explicit cluster room ID; defaults to `cluster_key.room_id()`.
    #[arg(long)]
    cluster_room: Option<String>,
    /// Disable UDP multicast LAN discovery beacons (`239.255.76.82:7683`).
    #[arg(long, default_value_t = false)]
    no_lan_beacon: bool,
    /// Open a one-time SPAKE2 pairing room on `--relay` and print pairing code + QR URI.
    #[arg(long, default_value_t = false)]
    pair: bool,
    /// Optional service management subcommand (`install`, `uninstall`, `status`).
    #[command(subcommand)]
    command: Option<HostCmd>,
}

#[derive(Subcommand, Debug)]
enum HostCmd {
    /// Install & start `velterm-hostd` as a background user service (launchd on macOS, systemd on Linux).
    Install,
    /// Stop and remove the background user service.
    Uninstall,
    /// Print local P-256 NodeId, cluster room, pinned clients, service state, and LAN/Tailscale routes.
    Status,
}

type SessionMap = Arc<tokio::sync::Mutex<HashMap<String, Arc<Box<dyn HarnessSession>>>>>;

struct HostState {
    host_id: String,
    store: Mutex<VeltermStore>,
    accounts: Mutex<HashMap<String, IsolatedAccount>>,
    sessions: SessionMap,
    vault_blob: Mutex<Option<String>>,
}

fn main() -> Result<()> {
    let args = Args::parse();
    let state_dir = dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("velterm-v2");

    if let Some(ref cmd) = args.command {
        return match cmd {
            HostCmd::Install => {
                let bin_path = std::env::current_exe().context("resolve velterm-hostd path")?;
                let spec = ServiceSpec {
                    bin_path,
                    listen: args.listen.clone(),
                    host_id: args.host_id.clone(),
                    relay: args.relay.clone(),
                    relay_token: args.relay_token.clone(),
                    log_path: state_dir.join("hostd.log"),
                };
                let path = install_service(&spec)?;
                println!("Installed velterm-hostd service at {}", path.display());
                Ok(())
            }
            HostCmd::Uninstall => {
                if uninstall_service()? {
                    println!("Uninstalled velterm-hostd service.");
                } else {
                    println!("velterm-hostd service was not installed.");
                }
                Ok(())
            }
            HostCmd::Status => print_status(&state_dir),
        };
    }

    let rt = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?;
    rt.block_on(run(args))
}

async fn run(args: Args) -> Result<()> {
    let state_dir = dirs::state_dir()
        .or_else(dirs::data_local_dir)
        .unwrap_or_else(std::env::temp_dir)
        .join("velterm-v2");
    let identity = Arc::new(DeviceIdentity::load_or_generate(&state_dir, &args.host_id)?);
    let cluster_key = Arc::new(load_or_generate_cluster_key(&state_dir)?);
    let room_id = args
        .cluster_room
        .clone()
        .unwrap_or_else(|| cluster_key.room_id());

    let mut cli_pinned = Vec::new();
    for raw in &args.allow_clients {
        let nid = NodeId::from_str(raw).map_err(anyhow::Error::msg)?;
        cli_pinned.push(nid);
    }
    let pinned_store =
        PinnedClientStore::load_or_init(state_dir.join("allowed_clients.json"), &cli_pinned);

    let tls_cfg = build_server_config_live(&identity, &pinned_store)?;
    let acceptor = TlsAcceptor::from(tls_cfg);
    let listener = TcpListener::bind(&args.listen)
        .await
        .with_context(|| format!("bind mTLS listener on {}", args.listen))?;
    let actual_port = listener.local_addr()?.port();
    let local_routes = detect_local_routes(actual_port);
    let advert_addrs: Vec<String> = if local_routes.is_empty() {
        vec![format!("127.0.0.1:{actual_port}")]
    } else {
        local_routes.iter().map(|r| r.endpoint.clone()).collect()
    };

    let db_path = state_dir.join("hostd.sqlite");
    let store = VeltermStore::open(&db_path)?;
    let loaded = load_or_init_accounts(&args.host_id);
    let acct_count = loaded.len();
    let accounts: HashMap<String, IsolatedAccount> = loaded
        .into_iter()
        .map(|a| (a.descriptor.account_id.clone(), a))
        .collect();

    println!(
        "velterm-hostd listening on {} | host_id={} | node_id={} | room={} | pinned_clients={} | accounts={}",
        args.listen,
        args.host_id,
        identity.node_id.to_canonical(),
        &room_id[..12],
        pinned_store.len(),
        acct_count
    );

    // Broadcast ClusterKey-blinded LAN discovery beacons unless disabled
    if !args.no_lan_beacon {
        let ck_b = Arc::clone(&cluster_key);
        let nid_b = identity.node_id;
        let hname_b = args.host_id.clone();
        tokio::spawn(async move {
            let _ = run_lan_beacon_broadcaster(
                ck_b,
                nid_b,
                hname_b,
                actual_port,
                default_discovery_port(),
            )
            .await;
        });
    }

    let state = Arc::new(HostState {
        host_id: args.host_id.clone(),
        store: Mutex::new(store),
        accounts: Mutex::new(accounts),
        sessions: Arc::new(tokio::sync::Mutex::new(HashMap::new())),
        vault_blob: Mutex::new(None),
    });

    // Optional one-shot SPAKE2 pairing room (--pair --relay ws://...) with live client pinning
    if args.pair {
        if let Some(ref relay_url) = args.relay {
            let code = generate_pairing_code();
            let qr_uri = build_pairing_qr_uri(
                &identity.node_id,
                &args.host_id,
                &code,
                Some(relay_url),
                &advert_addrs,
            );
            println!("=== Velterm SPAKE2 Pairing Ready ===");
            println!("Code:   {code}");
            println!("Client: :pair {code} {relay_url}");
            println!("QR URI: {qr_uri}");
            let bundle = PairingBundle {
                node_id: identity.node_id,
                name: args.host_id.clone(),
                role: PeerRole::Peer,
                addrs: advert_addrs.clone(),
                cluster_key_hex: Some(cluster_key.to_hex()),
                relay_url: Some(relay_url.clone()),
                relay_token: args.relay_token.clone(),
            };
            let r_url = relay_url.clone();
            let r_tok = args.relay_token.clone();
            let pinned_pair = pinned_store.clone();
            tokio::spawn(async move {
                match run_spake2_pairing(
                    &r_url,
                    r_tok.as_deref(),
                    &code,
                    true,
                    &bundle,
                    std::time::Duration::from_secs(300),
                )
                .await
                {
                    Ok(peer) => {
                        let _ = pinned_pair.pin(peer.node_id);
                        println!(
                            "Paired & live-pinned client `{}` ({}) successfully!",
                            peer.name,
                            peer.node_id.to_canonical()
                        );
                    }
                    Err(e) => eprintln!("SPAKE2 pairing ended: {e}"),
                }
            });
        } else {
            eprintln!("--pair requires --relay <ws://...>");
        }
    }

    // Optional blind fallback relay listener + encrypted Tier 1 endpoint directory publication
    if let Some(relay_url) = args.relay {
        let acc_relay = acceptor.clone();
        let st_relay = Arc::clone(&state);
        let id_relay = Arc::clone(&identity);
        let tok_relay = args.relay_token.clone();
        let room = room_id.clone();
        let dir_blob = seal_host_endpoint_record(
            &identity,
            &cluster_key,
            &args.host_id,
            advert_addrs.clone(),
        )
        .ok();
        println!("velterm-hostd registering blind fallback relay at {relay_url}");
        tokio::spawn(async move {
            loop {
                let acc = acc_relay.clone();
                let st = Arc::clone(&st_relay);
                let res = run_host_relay_listener(
                    relay_url.clone(),
                    tok_relay.clone(),
                    Arc::clone(&id_relay),
                    room.clone(),
                    dir_blob.clone(),
                    move |duplex| {
                        let acc_c = acc.clone();
                        let st_c = Arc::clone(&st);
                        tokio::spawn(async move {
                            if let Ok(tls_stream) = acc_c.accept(duplex).await {
                                let _ = handle_client(tls_stream, st_c).await;
                            }
                        });
                    },
                )
                .await;
                if let Err(e) = res {
                    eprintln!("velterm-hostd relay listener reconnecting after error: {e}");
                }
                tokio::time::sleep(std::time::Duration::from_secs(3)).await;
            }
        });
    }

    loop {
        let (tcp, _peer_addr) = listener.accept().await?;
        let acceptor = acceptor.clone();
        let state = Arc::clone(&state);
        tokio::spawn(async move {
            let Ok(tls_stream) = acceptor.accept(tcp).await else {
                return;
            };
            let _ = handle_client(tls_stream, state).await;
        });
    }
}

async fn handle_client<S>(
    stream: tokio_rustls::server::TlsStream<S>,
    state: Arc<HostState>,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let (read_half, write_half) = tokio::io::split(stream);
    let writer = Arc::new(tokio::sync::Mutex::new(write_half));
    let mut lines = BufReader::new(read_half).lines();
    let mut client_ptys: HashMap<String, RemotePty> = HashMap::new();

    while let Ok(Some(line)) = lines.next_line().await {
        let trimmed = line.trim();
        if trimmed.is_empty() {
            continue;
        }
        let req: HostRequest = match serde_json::from_str(trimmed) {
            Ok(r) => r,
            Err(e) => {
                write_resp(
                    &writer,
                    &HostResponse::Error {
                        message: format!("bad json: {e}"),
                    },
                )
                .await?;
                continue;
            }
        };

        let resp = match req {
            HostRequest::Ping => {
                let log_id = state
                    .store
                    .lock()
                    .map(|g| g.event_log_id().to_owned())
                    .unwrap_or_default();
                HostResponse::Pong {
                    host_id: state.host_id.clone(),
                    event_log_id: log_id,
                }
            }
            HostRequest::ListAccounts => {
                let list: Vec<IsolatedAccount> = state
                    .accounts
                    .lock()
                    .map(|g| g.values().cloned().collect())
                    .unwrap_or_default();
                let mut descriptors = Vec::with_capacity(list.len());
                for mut acct in list {
                    let probe = probe_account_auth(&acct).await;
                    acct.descriptor.auth_state = probe.state;
                    acct.descriptor.identity_detail = probe.identity_detail;
                    acct.descriptor.models = discover_account_models(&acct).await;
                    if let Some(q) = poll_account_quotas(&acct).await {
                        acct.descriptor.quotas = q;
                    }
                    descriptors.push(acct.descriptor);
                }
                HostResponse::Accounts {
                    accounts: descriptors,
                }
            }
            HostRequest::CreateAccount {
                driver,
                display_name,
                config_dir,
            } => {
                match add_isolated_account_at(
                    &state.host_id,
                    &accounts_config_path(),
                    &isolated_accounts_root(),
                    driver,
                    &display_name,
                    config_dir.map(PathBuf::from),
                ) {
                    Ok(mut acct) => {
                        let probe = probe_account_auth(&acct).await;
                        acct.descriptor.auth_state = probe.state;
                        acct.descriptor.identity_detail = probe.identity_detail;
                        if let Ok(mut g) = state.accounts.lock() {
                            g.insert(acct.descriptor.account_id.clone(), acct);
                        }
                        let all = state
                            .accounts
                            .lock()
                            .map(|g| g.values().map(|a| a.descriptor.clone()).collect())
                            .unwrap_or_default();
                        HostResponse::Accounts { accounts: all }
                    }
                    Err(e) => HostResponse::Error {
                        message: format!("create account failed: {e}"),
                    },
                }
            }
            HostRequest::RemoveAccount { account_id } => {
                match remove_account_at(&accounts_config_path(), &account_id) {
                    Ok(_) => {
                        if let Ok(mut g) = state.accounts.lock() {
                            g.remove(&account_id);
                        }
                        let all = state
                            .accounts
                            .lock()
                            .map(|g| g.values().map(|a| a.descriptor.clone()).collect())
                            .unwrap_or_default();
                        HostResponse::Accounts { accounts: all }
                    }
                    Err(e) => HostResponse::Error {
                        message: format!("remove account failed: {e}"),
                    },
                }
            }
            HostRequest::LoginAccount { account_id } => {
                let acct = state
                    .accounts
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&account_id).cloned());
                match acct {
                    Some(a) => match login_account(&a).await {
                        Ok(msg) => HostResponse::Ok { message: msg },
                        Err(e) => HostResponse::Error {
                            message: e.to_string(),
                        },
                    },
                    None => HostResponse::Error {
                        message: format!("unknown account {account_id}"),
                    },
                }
            }
            HostRequest::LogoutAccount { account_id } => {
                let acct = state
                    .accounts
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&account_id).cloned());
                match acct {
                    Some(a) => match logout_account(&a).await {
                        Ok(msg) => HostResponse::Ok { message: msg },
                        Err(e) => HostResponse::Error {
                            message: e.to_string(),
                        },
                    },
                    None => HostResponse::Error {
                        message: format!("unknown account {account_id}"),
                    },
                }
            }
            HostRequest::ListThreads => match state.store.lock() {
                Ok(g) => HostResponse::Threads {
                    event_log_id: g.event_log_id().to_owned(),
                    threads: g.list_threads().unwrap_or_default(),
                },
                Err(_) => HostResponse::Error {
                    message: "store lock poisoned".to_owned(),
                },
            },
            HostRequest::Watch {
                thread_id,
                after_seq,
                event_log_id,
            } => {
                let replay = state.store.lock().ok().map(|g| {
                    let cur_log = g.event_log_id().to_owned();
                    let matches = event_log_id.as_deref().is_none_or(|id| id == cur_log);
                    if !matches {
                        Err(cur_log)
                    } else {
                        Ok((
                            cur_log,
                            g.replay_events(&thread_id, after_seq).unwrap_or_default(),
                        ))
                    }
                });
                match replay {
                    Some(Err(cur_log)) => HostResponse::SnapshotRequired {
                        event_log_id: cur_log,
                    },
                    Some(Ok((cur_log, evs))) => {
                        for ev in evs {
                            write_resp(
                                &writer,
                                &HostResponse::EventDelta {
                                    seq: ev.seq,
                                    event_log_id: cur_log.clone(),
                                    thread_id: ev.thread_id,
                                    event: ev.event,
                                },
                            )
                            .await?;
                        }
                        HostResponse::Ok {
                            message: "synchronized".to_owned(),
                        }
                    }
                    None => HostResponse::Error {
                        message: "store unavailable".to_owned(),
                    },
                }
            }
            HostRequest::SendPrompt {
                thread_id,
                account_id,
                cwd,
                prompt,
                model,
                permission_mode,
            } => {
                let Some(account) = state
                    .accounts
                    .lock()
                    .ok()
                    .and_then(|g| g.get(&account_id).cloned())
                else {
                    write_resp(
                        &writer,
                        &HostResponse::Error {
                            message: format!("unknown account {account_id}"),
                        },
                    )
                    .await?;
                    continue;
                };
                let cwd_path = PathBuf::from(&cwd);
                let existing = state.sessions.lock().await.get(&thread_id).cloned();
                let session = match existing {
                    Some(s) => s,
                    None => match open_session_for_account(&account, &cwd_path, None).await {
                        Ok(s) => {
                            let arc_s = Arc::new(s);
                            let mut rx = arc_s.subscribe();
                            let w_sub = Arc::clone(&writer);
                            let st_sub = Arc::clone(&state);
                            let tid_sub = thread_id.clone();
                            let cwd_sub = cwd_path.clone();
                            tokio::spawn(async move {
                                while let Ok(ev) = rx.recv().await {
                                    let is_done =
                                        matches!(ev, NormalizedEvent::TurnCompleted { .. });
                                    let (seq, log_id) = st_sub
                                        .store
                                        .lock()
                                        .ok()
                                        .map(|g| {
                                            let now = velterm_core::model::now_secs() as i64;
                                            let seq = if matches!(
                                                ev,
                                                NormalizedEvent::CmdOutputDelta { .. }
                                            ) {
                                                0
                                            } else {
                                                g.append_event(&tid_sub, &ev, now).unwrap_or(0)
                                            };
                                            (seq, g.event_log_id().to_owned())
                                        })
                                        .unwrap_or((0, String::new()));
                                    let _ = write_resp(
                                        &w_sub,
                                        &HostResponse::EventDelta {
                                            seq,
                                            event_log_id: log_id,
                                            thread_id: tid_sub.clone(),
                                            event: ev,
                                        },
                                    )
                                    .await;
                                    if is_done && is_git_repo(&cwd_sub) {
                                        let next_n = st_sub
                                            .store
                                            .lock()
                                            .ok()
                                            .and_then(|g| g.list_checkpoints(&tid_sub).ok())
                                            .map(|v| (v.len() as u32) + 1)
                                            .unwrap_or(1);
                                        if let Ok(cp) =
                                            capture_checkpoint(&cwd_sub, &tid_sub, next_n, None)
                                        {
                                            if let Ok(g) = st_sub.store.lock() {
                                                let _ = g.save_checkpoint(&cp);
                                            }
                                            let _ = write_resp(
                                                &w_sub,
                                                &HostResponse::Checkpoint {
                                                    thread_id: tid_sub.clone(),
                                                    record: cp,
                                                },
                                            )
                                            .await;
                                        }
                                    }
                                }
                            });
                            state
                                .sessions
                                .lock()
                                .await
                                .insert(thread_id.clone(), Arc::clone(&arc_s));
                            arc_s
                        }
                        Err(e) => {
                            write_resp(
                                &writer,
                                &HostResponse::Error {
                                    message: format!("failed to spawn session: {e}"),
                                },
                            )
                            .await?;
                            continue;
                        }
                    },
                };
                match session
                    .start_turn(TurnRequest {
                        prompt,
                        model,
                        permission_mode,
                    })
                    .await
                {
                    Ok(turn_id) => HostResponse::Ok { message: turn_id },
                    Err(e) => HostResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
            HostRequest::SteerTurn {
                thread_id,
                turn_id,
                text,
            } => {
                if let Some(s) = state.sessions.lock().await.get(&thread_id).cloned() {
                    match s.steer_turn(&turn_id, text).await {
                        Ok(()) => HostResponse::Ok {
                            message: "steered".to_owned(),
                        },
                        Err(e) => HostResponse::Error {
                            message: e.to_string(),
                        },
                    }
                } else {
                    HostResponse::Error {
                        message: "session not active".to_owned(),
                    }
                }
            }
            HostRequest::InterruptTurn { thread_id, turn_id } => {
                if let Some(s) = state.sessions.lock().await.get(&thread_id).cloned() {
                    let _ = s.interrupt_turn(&turn_id).await;
                }
                HostResponse::Ok {
                    message: "interrupted".to_owned(),
                }
            }
            HostRequest::RespondApproval {
                thread_id,
                req_id,
                reply,
            } => {
                if let Some(s) = state.sessions.lock().await.get(&thread_id).cloned() {
                    match s.respond_request(&req_id, reply).await {
                        Ok(()) => HostResponse::Ok {
                            message: "approval sent".to_owned(),
                        },
                        Err(e) => HostResponse::Error {
                            message: e.to_string(),
                        },
                    }
                } else {
                    HostResponse::Error {
                        message: "session not active".to_owned(),
                    }
                }
            }
            HostRequest::GetDiff {
                cwd,
                from_ref,
                to_ref,
            } => {
                let p = PathBuf::from(&cwd);
                let files = match (from_ref.as_deref(), to_ref.as_deref()) {
                    (Some(a), Some(b)) => diff_between_refs(&p, a, b).unwrap_or_default(),
                    _ => live_working_diff(&p).unwrap_or_default(),
                };
                HostResponse::Diff { files }
            }
            HostRequest::Rewind { cwd, target_ref } => {
                match safe_rewind_to_checkpoint(&PathBuf::from(&cwd), &target_ref, &[]) {
                    Ok(()) => HostResponse::Ok {
                        message: format!("rewound to {target_ref}"),
                    },
                    Err(e) => HostResponse::Error {
                        message: e.to_string(),
                    },
                }
            }
            HostRequest::PushVaultBlob { ciphertext_b64 } => {
                if let Ok(mut g) = state.vault_blob.lock() {
                    *g = Some(ciphertext_b64);
                }
                HostResponse::Ok {
                    message: "vault updated".to_owned(),
                }
            }
            HostRequest::PullVaultBlob => {
                let blob = state.vault_blob.lock().ok().and_then(|g| g.clone());
                HostResponse::VaultBlob {
                    ciphertext_b64: blob,
                }
            }
            HostRequest::PushHandoff { bundle } => HostResponse::Ok {
                message: format!(
                    "received {} B handoff for {}",
                    bundle.summary_markdown.len(),
                    bundle.target_account_id
                ),
            },
            HostRequest::ForwardOAuthCallback { account_id, .. } => HostResponse::Ok {
                message: format!("received forwarded OAuth callback for {account_id}"),
            },
            HostRequest::PtyOpen {
                thread_id,
                cwd,
                cols,
                rows,
            } => {
                let dir = PathBuf::from(&cwd);
                let spawn_dir = if dir.is_dir() {
                    dir
                } else {
                    dirs::home_dir().unwrap_or_else(|| PathBuf::from("."))
                };
                match RemotePty::spawn(&spawn_dir, cols, rows) {
                    Ok((pty, mut rx)) => {
                        client_ptys.insert(thread_id.clone(), pty);
                        let w_pty = Arc::clone(&writer);
                        let tid_pty = thread_id.clone();
                        tokio::spawn(async move {
                            while let Some(chunk_opt) = rx.recv().await {
                                match chunk_opt {
                                    Some(bytes) => {
                                        let data_b64 = base64::engine::general_purpose::STANDARD
                                            .encode(&bytes);
                                        if write_resp(
                                            &w_pty,
                                            &HostResponse::PtyData {
                                                thread_id: tid_pty.clone(),
                                                data_b64,
                                            },
                                        )
                                        .await
                                        .is_err()
                                        {
                                            break;
                                        }
                                    }
                                    None => {
                                        let _ = write_resp(
                                            &w_pty,
                                            &HostResponse::PtyExited {
                                                thread_id: tid_pty.clone(),
                                            },
                                        )
                                        .await;
                                        break;
                                    }
                                }
                            }
                        });
                        HostResponse::Ok {
                            message: format!("pty opened for {thread_id}"),
                        }
                    }
                    Err(e) => HostResponse::Error {
                        message: format!("pty open failed: {e}"),
                    },
                }
            }
            HostRequest::PtyInput {
                thread_id,
                data_b64,
            } => {
                if let Some(pty) = client_ptys.get(&thread_id)
                    && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(&data_b64)
                {
                    pty.write(&bytes);
                }
                continue;
            }
            HostRequest::PtyResize {
                thread_id,
                cols,
                rows,
            } => {
                if let Some(pty) = client_ptys.get(&thread_id) {
                    pty.resize(cols, rows);
                }
                continue;
            }
            HostRequest::PtyClose { thread_id } => {
                client_ptys.remove(&thread_id);
                HostResponse::Ok {
                    message: format!("pty closed for {thread_id}"),
                }
            }
        };

        write_resp(&writer, &resp).await?;
    }

    Ok(())
}

async fn write_resp<S>(
    writer: &Arc<tokio::sync::Mutex<tokio::io::WriteHalf<tokio_rustls::server::TlsStream<S>>>>,
    resp: &HostResponse,
) -> Result<()>
where
    S: AsyncRead + AsyncWrite + Unpin + Send + 'static,
{
    let mut line = serde_json::to_string(resp)?;
    line.push('\n');
    let mut w = writer.lock().await;
    w.write_all(line.as_bytes()).await?;
    w.flush().await?;
    Ok(())
}
