//! Cluster-key-blinded LAN auto-discovery (`LanBeacon` over UDP multicast `239.255.76.82:7683`)
//! and local LAN / Tailscale interface address detection via `getifaddrs`.

use crate::{HostRoute, RouteKind};
use anyhow::Result;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::Arc;
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use velterm_core::mesh::{
    ClusterKey, DEFAULT_LAN_DISCOVERY_PORT, DEFAULT_LAN_MULTICAST_V4, LanBeacon, NodeId,
};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DiscoveredLanHost {
    pub host_id: String,
    pub node_id: NodeId,
    pub endpoint: String,
    pub route_kind: RouteKind,
}

/// Classifies an endpoint string (`ip:port` or `ws://...`) into its 5-tier [`RouteKind`].
pub fn classify_endpoint(endpoint: &str) -> RouteKind {
    if endpoint.starts_with("ws://") || endpoint.starts_with("wss://") {
        return RouteKind::BlindRelay;
    }
    let host = endpoint
        .rsplit_once(':')
        .map(|(h, _)| h.trim_matches(|c| c == '[' || c == ']'))
        .unwrap_or(endpoint);
    if host == "127.0.0.1" || host == "::1" || host.eq_ignore_ascii_case("localhost") {
        return RouteKind::Loopback;
    }
    if let Ok(IpAddr::V4(v4)) = host.parse::<IpAddr>() {
        let [a, b, ..] = v4.octets();
        if a == 100 && (64..=127).contains(&b) {
            return RouteKind::TailscaleMtls;
        }
        if a == 10 || (a == 172 && (16..=31).contains(&b)) || (a == 192 && b == 168) {
            return RouteKind::LanMtls;
        }
    }
    RouteKind::PublicMtls
}

/// Enumerates real local IPv4 LAN (`192.168.x` / `10.x` / `172.16-31.x`) and Tailscale
/// (`100.64.0.0/10`) endpoints for `listen_port`, ordered by route priority.
pub fn detect_local_routes(listen_port: u16) -> Vec<HostRoute> {
    let mut routes = Vec::new();
    #[cfg(unix)]
    {
        let mut ifap: *mut libc::ifaddrs = std::ptr::null_mut();
        if unsafe { libc::getifaddrs(&mut ifap) } == 0 && !ifap.is_null() {
            let mut cur = ifap;
            while !cur.is_null() {
                let ifa = unsafe { &*cur };
                if !ifa.ifa_addr.is_null() {
                    let family = unsafe { (*ifa.ifa_addr).sa_family as i32 };
                    if family == libc::AF_INET {
                        let sin = unsafe { &*(ifa.ifa_addr.cast::<libc::sockaddr_in>()) };
                        let ip = Ipv4Addr::from(u32::from_be(sin.sin_addr.s_addr));
                        if !ip.is_loopback() && !ip.is_link_local() && !ip.is_unspecified() {
                            let ep = format!("{ip}:{listen_port}");
                            let kind = classify_endpoint(&ep);
                            if !routes.iter().any(|r: &HostRoute| r.endpoint == ep) {
                                routes.push(HostRoute { kind, endpoint: ep });
                            }
                        }
                    }
                }
                cur = ifa.ifa_next;
            }
            unsafe { libc::freeifaddrs(ifap) };
        }
    }
    routes.sort_by_key(|r| r.kind);
    routes
}

/// Periodically broadcasts a `ClusterKey`-authenticated `LanBeacon` over UDP multicast
/// (`239.255.76.82:7683`) so desktop & iOS clients on the same Wi-Fi/LAN auto-discover this host.
pub async fn run_lan_beacon_broadcaster(
    cluster_key: Arc<ClusterKey>,
    node_id: NodeId,
    host_name: String,
    listen_port: u16,
    discovery_port: u16,
) -> Result<()> {
    let sock = UdpSocket::bind("0.0.0.0:0").await?;
    let _ = sock.set_broadcast(true);
    let _ = sock.set_multicast_ttl_v4(2);
    let mcast_ip: Ipv4Addr = DEFAULT_LAN_MULTICAST_V4
        .parse()
        .unwrap_or(Ipv4Addr::new(239, 255, 76, 82));
    let mcast_addr = SocketAddr::V4(SocketAddrV4::new(mcast_ip, discovery_port));
    let bcast_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::BROADCAST, discovery_port));

    let mut tick = tokio::time::interval(Duration::from_secs(3));
    loop {
        tick.tick().await;
        let beacon = LanBeacon::build(&cluster_key, node_id, host_name.clone(), listen_port);
        if let Ok(bytes) = serde_json::to_vec(&beacon) {
            let _ = sock.send_to(&bytes, mcast_addr).await;
            let _ = sock.send_to(&bytes, bcast_addr).await;
        }
    }
}

/// Listens for `ClusterKey`-authenticated `LanBeacon` packets on `discovery_port` and emits
/// verified [`DiscoveredLanHost`] records to `tx` (silently drops forged or other-cluster packets).
pub async fn run_lan_beacon_listener(
    cluster_key: Arc<ClusterKey>,
    self_node_id: NodeId,
    discovery_port: u16,
    tx: mpsc::UnboundedSender<DiscoveredLanHost>,
) -> Result<()> {
    let bind_addr = SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::UNSPECIFIED, discovery_port));
    let sock = UdpSocket::bind(bind_addr).await?;
    let mcast_ip: Ipv4Addr = DEFAULT_LAN_MULTICAST_V4
        .parse()
        .unwrap_or(Ipv4Addr::new(239, 255, 76, 82));
    let _ = sock.join_multicast_v4(mcast_ip, Ipv4Addr::UNSPECIFIED);

    let mut buf = [0u8; 2048];
    loop {
        let Ok((n, src)) = sock.recv_from(&mut buf).await else {
            break;
        };
        let Ok(beacon) = serde_json::from_slice::<LanBeacon>(&buf[..n]) else {
            continue;
        };
        if beacon.node_id == self_node_id || !beacon.verify(&cluster_key) {
            continue;
        }
        let endpoint = format!("{}:{}", src.ip(), beacon.mesh_port);
        let route_kind = classify_endpoint(&endpoint);
        let host_id = beacon.name.to_ascii_lowercase().replace(' ', "-");
        if tx
            .send(DiscoveredLanHost {
                host_id,
                node_id: beacon.node_id,
                endpoint,
                route_kind,
            })
            .is_err()
        {
            break;
        }
    }
    Ok(())
}

pub const fn default_discovery_port() -> u16 {
    DEFAULT_LAN_DISCOVERY_PORT
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::DeviceIdentity;

    #[test]
    fn classifies_all_five_route_tiers_accurately() {
        assert_eq!(classify_endpoint("127.0.0.1:7682"), RouteKind::Loopback);
        assert_eq!(classify_endpoint("192.168.1.20:7682"), RouteKind::LanMtls);
        assert_eq!(classify_endpoint("10.0.0.5:7682"), RouteKind::LanMtls);
        assert_eq!(classify_endpoint("100.88.12.4:7682"), RouteKind::TailscaleMtls);
        assert_eq!(classify_endpoint("203.0.113.10:7682"), RouteKind::PublicMtls);
        assert_eq!(classify_endpoint("wss://peer.example.com"), RouteKind::BlindRelay);
    }

    #[tokio::test]
    async fn lan_beacon_verifies_cluster_key_and_rejects_foreign_cluster() {
        let dir = std::env::temp_dir().join(format!(
            "velterm-lan-test-{}",
            velterm_harness::next_id("l")
        ));
        let host_id = DeviceIdentity::load_or_generate(&dir.join("h"), "studio-mac").unwrap();
        let cli_id = DeviceIdentity::load_or_generate(&dir.join("c"), "laptop").unwrap();
        let ck = Arc::new(ClusterKey::generate());
        let wrong_ck = ClusterKey::generate();

        let listener = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();

        let sender = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        // Send forged beacon first, then valid cluster beacon
        let bad = LanBeacon::build(&wrong_ck, host_id.node_id, "rogue".to_owned(), 7682);
        sender
            .send_to(&serde_json::to_vec(&bad).unwrap(), ("127.0.0.1", port))
            .await
            .unwrap();
        let good = LanBeacon::build(&ck, host_id.node_id, "studio-mac".to_owned(), 7682);
        sender
            .send_to(&serde_json::to_vec(&good).unwrap(), ("127.0.0.1", port))
            .await
            .unwrap();

        let mut buf = [0u8; 2048];
        let mut accepted = None;
        for _ in 0..2 {
            let (n, src) = listener.recv_from(&mut buf).await.unwrap();
            let b: LanBeacon = serde_json::from_slice(&buf[..n]).unwrap();
            if b.node_id != cli_id.node_id && b.verify(&ck) {
                accepted = Some((b.name, format!("{}:{}", src.ip(), b.mesh_port)));
            }
        }
        assert_eq!(
            accepted,
            Some(("studio-mac".to_owned(), "127.0.0.1:7682".to_owned()))
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
