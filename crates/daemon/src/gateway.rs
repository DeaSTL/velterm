//! Tailnet gateway: serves the `veltermd` protocol over TCP on this machine's Tailscale
//! addresses, so a phone on the same tailnet can use it.
//!
//! - Binds only the addresses `tailscale status --json` reports in `Self.TailscaleIPs`, never
//!   a wildcard address. WireGuard already encrypts tailnet traffic, so there is no TLS.
//! - Every connection is identified with `tailscale whois` before any request is read. Only
//!   untagged nodes owned by the same Tailscale user as this machine are served.
//! - Served connections get the same protocol as the Unix socket, minus the requests in
//!   [`gateway_filter`].

use crate::ipc::{ConnDeps, connection};
use std::future::Future;
use std::net::{IpAddr, SocketAddr};
use std::process::Stdio;
use std::sync::Arc;
use std::time::Duration;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Semaphore;
use velterm_core::protocol::Request;

const MAX_GATEWAY_CONNECTIONS: usize = 64;
const TAILSCALE_TIMEOUT: Duration = Duration::from_secs(5);
const BRING_UP_BACKOFF_START: Duration = Duration::from_secs(2);
const BRING_UP_BACKOFF_MAX: Duration = Duration::from_secs(60);

pub const DENIED_OVER_GATEWAY: &str = "not allowed over the tailnet gateway";

/// This machine's node, from `tailscale status --json`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SelfNode {
    pub user_id: u64,
    pub ips: Vec<IpAddr>,
}

/// A connecting peer, from `tailscale whois --json <ip>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerNode {
    pub name: String,
    pub user_id: u64,
    pub tags: Vec<String>,
}

fn parse_json(json: &[u8]) -> Result<serde_json::Value, String> {
    serde_json::from_slice(json).map_err(|e| format!("invalid JSON: {e}"))
}

/// Parses `tailscale status --json`. Fails unless the backend is running and reports a user
/// and at least one address.
pub fn parse_status(json: &[u8]) -> Result<SelfNode, String> {
    let v = parse_json(json)?;
    if let Some(state) = v.get("BackendState").and_then(|s| s.as_str())
        && state != "Running"
    {
        return Err(format!("tailscale is not running (state {state})"));
    }
    let me = v.get("Self").ok_or("status has no Self")?;
    let user_id = me
        .get("UserID")
        .and_then(serde_json::Value::as_u64)
        .filter(|&id| id != 0)
        .ok_or("status has no Self.UserID")?;
    let ips = me
        .get("TailscaleIPs")
        .and_then(|a| a.as_array())
        .ok_or("status has no Self.TailscaleIPs")?
        .iter()
        .map(|ip| {
            ip.as_str()
                .and_then(|s| s.parse::<IpAddr>().ok())
                .ok_or_else(|| format!("bad address in Self.TailscaleIPs: {ip}"))
        })
        .collect::<Result<Vec<_>, _>>()?;
    if ips.is_empty() {
        return Err("tailscale reports no addresses for this machine".to_owned());
    }
    Ok(SelfNode { user_id, ips })
}

/// Parses `tailscale whois --json`. `Node.Tags` may be `null` or absent (tailscale omits it
/// for some untagged nodes); both mean no tags. Any other shape is an error.
pub fn parse_whois(json: &[u8]) -> Result<PeerNode, String> {
    let v = parse_json(json)?;
    let node = v.get("Node").ok_or("whois has no Node")?;
    let name = node
        .get("Name")
        .and_then(|n| n.as_str())
        .unwrap_or_default()
        .trim_end_matches('.')
        .to_owned();
    let tags = match node.get("Tags") {
        None | Some(serde_json::Value::Null) => Vec::new(),
        Some(serde_json::Value::Array(items)) => items
            .iter()
            .map(|t| {
                t.as_str()
                    .map(str::to_owned)
                    .ok_or_else(|| format!("bad entry in Node.Tags: {t}"))
            })
            .collect::<Result<Vec<_>, _>>()?,
        Some(other) => return Err(format!("bad Node.Tags: {other}")),
    };
    let user_id = v
        .get("UserProfile")
        .and_then(|p| p.get("ID"))
        .and_then(serde_json::Value::as_u64)
        .filter(|&id| id != 0)
        .ok_or("whois has no UserProfile.ID")?;
    Ok(PeerNode {
        name,
        user_id,
        tags,
    })
}

/// The gateway's security decision. A peer is served only if it is an untagged node owned
/// by the same Tailscale user as this machine. Connections from this machine's own Tailscale
/// addresses are refused too: tailscale would vouch for any local user there, and local
/// clients have the Unix socket.
pub fn authorize(me: &SelfNode, peer_ip: IpAddr, peer: &PeerNode) -> Result<(), String> {
    if me.ips.contains(&peer_ip) {
        return Err("connection from this machine (use the Unix socket)".to_owned());
    }
    if !peer.tags.is_empty() {
        return Err(format!(
            "node {} is tagged ({})",
            peer.name,
            peer.tags.join(",")
        ));
    }
    if peer.user_id != me.user_id {
        return Err(format!(
            "node {} belongs to user {}, not {}",
            peer.name, peer.user_id, me.user_id
        ));
    }
    Ok(())
}

/// Parses a whois reply and applies [`authorize`].
pub fn authorize_whois(me: &SelfNode, peer_ip: IpAddr, whois_json: &[u8]) -> Result<(), String> {
    authorize(me, peer_ip, &parse_whois(whois_json)?)
}

/// Requests a remote client may not make: they control the daemon's lifecycle, the local
/// desktop window, or the remote host configuration. Exhaustive on purpose, so a new
/// `Request` variant has to be classified here before it compiles.
pub fn gateway_filter(req: &Request) -> Result<(), &'static str> {
    match req {
        Request::Status
        | Request::Watch
        | Request::Attach { .. }
        | Request::CreateSession { .. }
        | Request::SendPrompt { .. }
        | Request::SendKeys { .. }
        | Request::ReadPane { .. }
        | Request::WaitSession { .. }
        | Request::KillSession { .. }
        | Request::ReviveSession { .. }
        | Request::RestartSession { .. }
        | Request::RenameSession { .. }
        | Request::AiRenameSessions { .. }
        | Request::MoveSession { .. }
        | Request::ReorderSession { .. }
        | Request::GetDiff { .. }
        | Request::ArchiveSession { .. }
        | Request::AcknowledgeSession { .. }
        | Request::DeleteSession { .. }
        | Request::CreateGroup { .. }
        | Request::RenameGroup { .. }
        | Request::ToggleGroup { .. }
        | Request::DeleteGroup { .. }
        | Request::DiscoverExternal { .. }
        | Request::ImportSessions { .. }
        | Request::CompleteDir { .. }
        | Request::ListMedia { .. }
        | Request::GetMedia { .. } => Ok(()),
        Request::Mux { request, .. } => {
            if matches!(request.as_ref(), Request::Mux { .. }) {
                Err(DENIED_OVER_GATEWAY)
            } else {
                gateway_filter(request)
            }
        }
        Request::Quit
        | Request::Show { .. }
        | Request::Hide
        | Request::MeshStatus
        | Request::PeerPairPrepare
        | Request::PeerPairComplete { .. }
        | Request::PeerApprove { .. }
        | Request::PeerTrust { .. }
        | Request::PeerUntrust { .. }
        | Request::PeerConnect { .. }
        | Request::PeerDisconnect { .. }
        | Request::ClusterRotateKey => Err(DENIED_OVER_GATEWAY),
    }
}

async fn run_tailscale(args: &[&str]) -> Result<Vec<u8>, String> {
    let mut cmd = tokio::process::Command::new("tailscale");
    cmd.args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    let out = tokio::time::timeout(TAILSCALE_TIMEOUT, cmd.output())
        .await
        .map_err(|_| format!("`tailscale {}` timed out", args.join(" ")))?
        .map_err(|e| format!("couldn't run tailscale: {e}"))?;
    if !out.status.success() {
        let stderr = String::from_utf8_lossy(&out.stderr);
        return Err(format!(
            "`tailscale {}` failed ({}): {}",
            args.join(" "),
            out.status,
            stderr.lines().next().unwrap_or("").trim()
        ));
    }
    Ok(out.stdout)
}

async fn tailscale_self() -> Result<SelfNode, String> {
    parse_status(&run_tailscale(&["status", "--json", "--peers=false"]).await?)
}

async fn tailscale_authorize(me: &SelfNode, peer_ip: IpAddr) -> Result<(), String> {
    let ip = peer_ip.to_string();
    let json = run_tailscale(&["whois", "--json", &ip]).await?;
    authorize_whois(me, peer_ip, &json)
}

/// Starts the gateway in the background. Waits for Tailscale with backoff if it isn't up yet.
pub fn spawn(deps: ConnDeps, port: u16) {
    tokio::spawn(run(deps, port));
}

async fn run(deps: ConnDeps, port: u16) {
    let mut delay = BRING_UP_BACKOFF_START;
    let mut last_err = String::new();
    let (me, listeners) = loop {
        match bring_up(port).await {
            Ok(up) => break up,
            Err(e) => {
                if e != last_err {
                    eprintln!("veltermd: gateway: {e}; retrying (backoff up to 60s)");
                    last_err = e;
                }
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(BRING_UP_BACKOFF_MAX);
            }
        }
    };
    let me = Arc::new(me);
    let gate = Arc::new(Semaphore::new(MAX_GATEWAY_CONNECTIONS));
    let authorize = Arc::new(move |peer_ip: IpAddr| {
        let me = Arc::clone(&me);
        async move { tailscale_authorize(&me, peer_ip).await }
    });
    for listener in listeners {
        if let Ok(addr) = listener.local_addr() {
            eprintln!("veltermd: gateway listening on {addr}");
        }
        tokio::spawn(serve(
            listener,
            deps.clone(),
            Arc::clone(&gate),
            Arc::clone(&authorize),
        ));
    }
}

async fn bring_up(port: u16) -> Result<(SelfNode, Vec<TcpListener>), String> {
    let me = tailscale_self().await?;
    let mut listeners = Vec::new();
    let mut errors = Vec::new();
    for &ip in &me.ips {
        // Belt and braces: Tailscale never reports these, and the gateway must not bind them.
        if ip.is_unspecified() || ip.is_loopback() {
            errors.push(format!("refusing to bind {ip}"));
            continue;
        }
        let addr = SocketAddr::new(ip, port);
        match TcpListener::bind(addr).await {
            Ok(l) => listeners.push(l),
            Err(e) => errors.push(format!("couldn't bind {addr}: {e}")),
        }
    }
    for e in &errors {
        eprintln!("veltermd: gateway: {e}");
    }
    if listeners.is_empty() {
        return Err("no Tailscale address could be bound".to_owned());
    }
    Ok((me, listeners))
}

/// Accept loop for one listener. `authorize` runs for each connection before any byte is
/// read from it; on `Err` the connection is dropped and the reason logged.
pub async fn serve<A, F>(
    listener: TcpListener,
    deps: ConnDeps,
    gate: Arc<Semaphore>,
    authorize: Arc<A>,
) where
    A: Fn(IpAddr) -> F + Send + Sync + 'static,
    F: Future<Output = Result<(), String>> + Send + 'static,
{
    loop {
        let Ok(permit) = Arc::clone(&gate).acquire_owned().await else {
            break;
        };
        match listener.accept().await {
            Ok((stream, peer)) => {
                let deps = deps.clone();
                let authorize = Arc::clone(&authorize);
                tokio::spawn(async move {
                    let _permit = permit;
                    let peer_ip = peer.ip().to_canonical();
                    if let Err(reason) = authorize(peer_ip).await {
                        eprintln!("veltermd: gateway: refused {peer_ip}: {reason}");
                        return;
                    }
                    serve_stream(stream, deps).await;
                });
            }
            Err(_) => {
                drop(permit);
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        }
    }
}

async fn serve_stream(stream: TcpStream, deps: ConnDeps) {
    let _ = stream.set_nodelay(true);
    enable_keepalive(&stream);
    let event_rx = deps.subscribe_events();
    let (read, write) = stream.into_split();
    let _ = Box::pin(connection(read, write, deps, event_rx, gateway_filter)).await;
}

/// Phones sleep and switch networks without closing sockets. Keepalive probes make a
/// vanished client's connection error out (freeing its slot and its PTY attach) in a few
/// minutes instead of hanging until there is output to send.
fn enable_keepalive(stream: &TcpStream) {
    use std::os::fd::AsRawFd;
    let fd = stream.as_raw_fd();
    let set = |level: libc::c_int, name: libc::c_int, value: libc::c_int| {
        // SAFETY: `fd` is a live socket owned by `stream` for the duration of this call, and
        // `value` is a valid c_int whose size is passed alongside it.
        unsafe {
            libc::setsockopt(
                fd,
                level,
                name,
                std::ptr::from_ref(&value).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    };
    set(libc::SOL_SOCKET, libc::SO_KEEPALIVE, 1);
    #[cfg(target_os = "linux")]
    {
        set(libc::IPPROTO_TCP, libc::TCP_KEEPIDLE, 60);
        set(libc::IPPROTO_TCP, libc::TCP_KEEPINTVL, 15);
        set(libc::IPPROTO_TCP, libc::TCP_KEEPCNT, 4);
    }
    #[cfg(target_os = "macos")]
    set(libc::IPPROTO_TCP, libc::TCP_KEEPALIVE, 60);
}

#[cfg(test)]
mod tests {
    use super::*;

    const STATUS_JSON: &str = r#"{
        "BackendState": "Running",
        "Self": {
            "ID": "nnGv5Ef5ei11CNTRL",
            "UserID": 32187122553472,
            "TailscaleIPs": ["100.80.196.61", "fd7a:115c:a1e0::f22a:c43e"]
        }
    }"#;

    const WHOIS_PHONE: &str = r#"{
        "Node": {"ID": 5391681225152435, "Name": "iphone182.taild6929e.ts.net.",
                 "User": 32187122553472, "Tags": null},
        "UserProfile": {"ID": 32187122553472, "LoginName": "DeaSTL@github", "DisplayName": "D"}
    }"#;

    fn me() -> SelfNode {
        parse_status(STATUS_JSON.as_bytes()).unwrap()
    }

    fn phone_ip() -> IpAddr {
        "100.89.238.39".parse().unwrap()
    }

    fn peer(user_id: u64, tags: &[&str]) -> PeerNode {
        PeerNode {
            name: "peer".to_owned(),
            user_id,
            tags: tags.iter().map(|t| (*t).to_owned()).collect(),
        }
    }

    #[test]
    fn parses_status_self_user_and_addresses() {
        let me = me();
        assert_eq!(me.user_id, 32187122553472);
        assert_eq!(
            me.ips,
            vec![
                "100.80.196.61".parse::<IpAddr>().unwrap(),
                "fd7a:115c:a1e0::f22a:c43e".parse::<IpAddr>().unwrap(),
            ]
        );
    }

    #[test]
    fn status_parse_rejects_unusable_states() {
        for bad in [
            "not json",
            r#"{"BackendState":"Stopped","Self":{"UserID":1,"TailscaleIPs":["100.1.2.3"]}}"#,
            r#"{"BackendState":"Running"}"#,
            r#"{"Self":{"TailscaleIPs":["100.1.2.3"]}}"#,
            r#"{"Self":{"UserID":0,"TailscaleIPs":["100.1.2.3"]}}"#,
            r#"{"Self":{"UserID":1,"TailscaleIPs":[]}}"#,
            r#"{"Self":{"UserID":1,"TailscaleIPs":null}}"#,
            r#"{"Self":{"UserID":1,"TailscaleIPs":["not-an-ip"]}}"#,
        ] {
            assert!(parse_status(bad.as_bytes()).is_err(), "accepted: {bad}");
        }
    }

    #[test]
    fn parses_whois_reply() {
        let p = parse_whois(WHOIS_PHONE.as_bytes()).unwrap();
        assert_eq!(p.name, "iphone182.taild6929e.ts.net");
        assert_eq!(p.user_id, 32187122553472);
        assert!(p.tags.is_empty());

        let tagged = r#"{"Node":{"Name":"ci.","Tags":["tag:ci","tag:server"]},
                         "UserProfile":{"ID":7}}"#;
        let p = parse_whois(tagged.as_bytes()).unwrap();
        assert_eq!(p.tags, vec!["tag:ci", "tag:server"]);

        // Tailscale omits `Tags` for some untagged nodes (seen for the local node).
        let no_tags_key = r#"{"Node":{"Name":"a."},"UserProfile":{"ID":7}}"#;
        assert!(parse_whois(no_tags_key.as_bytes()).unwrap().tags.is_empty());
    }

    #[test]
    fn authorize_allows_same_user_untagged() {
        assert_eq!(
            authorize(&me(), phone_ip(), &peer(32187122553472, &[])),
            Ok(())
        );
        assert_eq!(
            authorize_whois(&me(), phone_ip(), WHOIS_PHONE.as_bytes()),
            Ok(())
        );
    }

    #[test]
    fn authorize_denies_other_user() {
        assert!(authorize(&me(), phone_ip(), &peer(99, &[])).is_err());
    }

    #[test]
    fn authorize_denies_tagged_node_even_for_same_user() {
        let err = authorize(&me(), phone_ip(), &peer(32187122553472, &["tag:server"]));
        assert!(err.unwrap_err().contains("tagged"));
    }

    #[test]
    fn authorize_denies_connections_from_own_addresses() {
        for ip in &me().ips {
            assert!(authorize(&me(), *ip, &peer(32187122553472, &[])).is_err());
        }
    }

    #[test]
    fn authorize_denies_missing_or_malformed_whois_fields() {
        for bad in [
            "",
            "{}",
            r#"{"UserProfile":{"ID":32187122553472}}"#,
            r#"{"Node":{"Tags":null}}"#,
            r#"{"Node":{"Tags":null},"UserProfile":{}}"#,
            r#"{"Node":{"Tags":null},"UserProfile":{"ID":"32187122553472"}}"#,
            r#"{"Node":{"Tags":"tag:ci"},"UserProfile":{"ID":32187122553472}}"#,
            r#"{"Node":{"Tags":[1]},"UserProfile":{"ID":32187122553472}}"#,
        ] {
            assert!(
                authorize_whois(&me(), phone_ip(), bad.as_bytes()).is_err(),
                "allowed: {bad}"
            );
        }
    }

    #[test]
    fn gateway_filter_denies_lifecycle_window_and_host_config() {
        let denied = [
            Request::Quit,
            Request::Show {
                host_id: None,
                session_id: None,
            },
            Request::Hide,
            Request::MeshStatus,
            Request::PeerPairPrepare,
            Request::PeerPairComplete {
                code: "12-amber-cedar".into(),
                relay_url: None,
                relay_token: None,
                initiator: true,
            },
            Request::PeerApprove {
                target: "x".into(),
                role: velterm_core::mesh::PeerRole::Peer,
            },
            Request::PeerUntrust { target: "x".into() },
            Request::PeerConnect { target: "x".into() },
            Request::PeerDisconnect { target: "x".into() },
            Request::ClusterRotateKey,
        ];
        for req in &denied {
            assert_eq!(gateway_filter(req), Err(DENIED_OVER_GATEWAY), "{req:?}");
        }
    }

    #[test]
    fn gateway_filter_allows_session_work() {
        let allowed = [
            Request::Status,
            Request::Watch,
            Request::Attach {
                host_id: None,
                session_id: "s1".into(),
                cols: 80,
                rows: 24,
                xpixel: 0,
                ypixel: 0,
                mirror: true,
            },
            Request::SendKeys {
                host_id: None,
                session_id: "s1".into(),
                keys: vec!["C-c".into()],
            },
            Request::KillSession {
                host_id: None,
                session_id: "s1".into(),
            },
            Request::ListMedia {
                host_id: None,
                session_id: "s1".into(),
            },
            Request::GetMedia {
                host_id: None,
                session_id: "s1".into(),
                id: "0".repeat(64),
            },
        ];
        for req in &allowed {
            assert_eq!(gateway_filter(req), Ok(()), "{req:?}");
        }
    }
}
