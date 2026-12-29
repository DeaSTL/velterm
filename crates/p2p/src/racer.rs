//! 5-tier 1:N P2P route racer (adapted from T3 Code's `ConnectionDriver`):
//! probes `Loopback (0) < LanMtls (1) < TailscaleMtls (2) < PublicMtls (3) < BlindRelay (4)`
//! in parallel with a 500ms direct head-start before accepting a blind relay fallback.

use crate::{HostRoute, RouteKind};
use std::time::{Duration, Instant};
use tokio::net::TcpStream;

pub const DIRECT_HEAD_START: Duration = Duration::from_millis(500);
pub const PROBE_TIMEOUT: Duration = Duration::from_millis(2500);

#[derive(Debug, Clone, PartialEq)]
pub struct WinningRoute {
    pub route: HostRoute,
    pub rtt_ms: f32,
}

/// Races all configured routes for a single host and returns the highest-priority reachable route.
/// Direct routes (`Loopback`, `LanMtls`, `TailscaleMtls`, `PublicMtls`) get a 500 ms head-start
/// so a responsive blind relay never beats a nearby LAN/Tailscale route.
pub async fn race_routes(routes: &[HostRoute]) -> Option<WinningRoute> {
    if routes.is_empty() {
        return None;
    }

    let mut sorted = routes.to_vec();
    sorted.sort_by_key(|r| r.kind);

    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<WinningRoute>();

    for route in sorted {
        let tx = tx.clone();
        tokio::spawn(async move {
            if !route.kind.is_direct() {
                tokio::time::sleep(DIRECT_HEAD_START).await;
            }
            let addr = extract_tcp_addr(&route);
            let start = Instant::now();
            if let Ok(Ok(_stream)) =
                tokio::time::timeout(PROBE_TIMEOUT, TcpStream::connect(&addr)).await
            {
                let rtt_ms = start.elapsed().as_secs_f32() * 1000.0;
                let _ = tx.send(WinningRoute { route, rtt_ms });
            }
        });
    }
    drop(tx);

    let mut best: Option<WinningRoute> = None;
    // Wait for first answer, then give preferred direct routes a short 100ms nearby grace window
    if let Some(first) = rx.recv().await {
        let is_top = first.route.kind == RouteKind::Loopback || first.route.kind == RouteKind::LanMtls;
        best = Some(first);
        if !is_top {
            let deadline = tokio::time::Instant::now() + Duration::from_millis(100);
            while let Ok(Some(cand)) = tokio::time::timeout_at(deadline, rx.recv()).await {
                let replace = best
                    .as_ref()
                    .is_none_or(|cur| cand.route.kind < cur.route.kind);
                if replace {
                    best = Some(cand);
                }
            }
        }
    }
    best
}

fn extract_tcp_addr(route: &HostRoute) -> String {
    let ep = route.endpoint.trim();
    if let Some(stripped) = ep
        .strip_prefix("wss://")
        .or_else(|| ep.strip_prefix("https://"))
    {
        let host_port = stripped.split('/').next().unwrap_or(stripped);
        if host_port.contains(':') {
            host_port.to_owned()
        } else {
            format!("{host_port}:443")
        }
    } else if let Some(stripped) = ep
        .strip_prefix("ws://")
        .or_else(|| ep.strip_prefix("http://"))
    {
        let host_port = stripped.split('/').next().unwrap_or(stripped);
        if host_port.contains(':') {
            host_port.to_owned()
        } else {
            format!("{host_port}:80")
        }
    } else {
        ep.to_owned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn route_racer_prefers_direct_loopback_over_relay() {
        let direct = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let direct_addr = direct.local_addr().unwrap().to_string();
        let relay_addr = relay.local_addr().unwrap().to_string();

        let routes = vec![
            HostRoute {
                kind: RouteKind::BlindRelay,
                endpoint: relay_addr,
            },
            HostRoute {
                kind: RouteKind::Loopback,
                endpoint: direct_addr.clone(),
            },
        ];

        let winner = race_routes(&routes).await.unwrap();
        assert_eq!(winner.route.kind, RouteKind::Loopback);
        assert_eq!(winner.route.endpoint, direct_addr);
    }
}
