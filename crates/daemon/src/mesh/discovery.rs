//! Keyed LAN UDP discovery beacons (`LanBeacon` authenticated with `cluster_key`).
//!
//! Unauthenticated devices on shared Wi-Fi cannot forge valid beacons and are silently dropped
//! before touching [`TrustStore`]. Trusted Peers seen on LAN trigger immediate direct-path
//! upgrade notifications; untrusted-but-in-cluster Nodes land in the passive pending queue.

use crate::mesh::trust::TrustStore;
use std::net::{IpAddr, Ipv4Addr, SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::{Arc, RwLock};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::sync::broadcast;
use velterm_core::mesh::{
    ClusterKey, DEFAULT_LAN_DISCOVERY_PORT, DEFAULT_LAN_MULTICAST_V4, LanBeacon, NodeId,
};

const BEACON_INTERVAL: Duration = Duration::from_secs(5);
const MAX_BEACON_BYTES: usize = 2048;

/// Spawns LAN UDP multicast/broadcast discovery tasks (sender + receiver).
/// Notifies `lan_seen_tx` whenever a trusted Peer's keyed beacon arrives so any relayed
/// connection can upgrade immediately to Direct LAN.
pub fn spawn_lan_discovery(
    local_id: NodeId,
    local_name: String,
    mesh_port: u16,
    cluster_key: Arc<RwLock<ClusterKey>>,
    trust: Arc<TrustStore>,
    lan_seen_tx: broadcast::Sender<NodeId>,
) -> Option<tokio::task::JoinHandle<()>> {
    let bind_addr = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), DEFAULT_LAN_DISCOVERY_PORT);
    let mcast_ip: Ipv4Addr = DEFAULT_LAN_MULTICAST_V4.parse().ok()?;

    // Bind with SO_REUSEADDR so multiple local processes or tests don't conflict on port 7683.
    let std_sock = bind_reusable_udp(bind_addr).ok()?;
    let _ = std_sock.set_broadcast(true);
    let _ = std_sock.join_multicast_v4(&mcast_ip, &Ipv4Addr::UNSPECIFIED);
    let _ = std_sock.set_nonblocking(true);

    let sock = UdpSocket::from_std(std_sock).ok()?;
    let sock = Arc::new(sock);
    let mcast_dest = SocketAddr::new(IpAddr::V4(mcast_ip), DEFAULT_LAN_DISCOVERY_PORT);
    let bcast_dest = SocketAddr::new(IpAddr::V4(Ipv4Addr::BROADCAST), DEFAULT_LAN_DISCOVERY_PORT);

    Some(tokio::spawn(async move {
        let tx_sock = Arc::clone(&sock);
        let tx_key = Arc::clone(&cluster_key);
        let tx_name = local_name.clone();
        let sender = tokio::spawn(async move {
            let mut ticker = tokio::time::interval(BEACON_INTERVAL);
            loop {
                ticker.tick().await;
                let key = match tx_key.read() {
                    Ok(g) => g.clone(),
                    Err(_) => continue,
                };
                let beacon = LanBeacon::build(&key, local_id, tx_name.clone(), mesh_port);
                if let Ok(bytes) = serde_json::to_vec(&beacon) {
                    let _ = tx_sock.send_to(&bytes, mcast_dest).await;
                    let _ = tx_sock.send_to(&bytes, bcast_dest).await;
                }
            }
        });

        let mut buf = [0u8; MAX_BEACON_BYTES];
        while let Ok((n, src)) = sock.recv_from(&mut buf).await {
            let Ok(beacon) = serde_json::from_slice::<LanBeacon>(&buf[..n]) else {
                continue;
            };
            if beacon.node_id == local_id {
                continue;
            }
            let key = match cluster_key.read() {
                Ok(g) => g.clone(),
                Err(_) => continue,
            };
            if !beacon.verify(&key) {
                continue;
            }
            let ep = SocketAddr::new(src.ip(), beacon.mesh_port).to_string();
            let was_trusted = trust.record_discovered(
                &local_id,
                key.as_bytes(),
                beacon.node_id,
                beacon.name,
                vec![ep],
            );
            if was_trusted {
                let _ = lan_seen_tx.send(beacon.node_id);
            }
        }
        sender.abort();
    }))
}

fn bind_reusable_udp(addr: SocketAddr) -> std::io::Result<StdUdpSocket> {
    #[cfg(unix)]
    {
        use std::os::unix::io::FromRawFd;
        let fd = unsafe { libc::socket(libc::AF_INET, libc::SOCK_DGRAM, 0) };
        if fd < 0 {
            return Err(std::io::Error::last_os_error());
        }
        let one: libc::c_int = 1;
        unsafe {
            let _ = libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_REUSEADDR,
                (&raw const one).cast::<libc::c_void>(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            {
                let _ = libc::setsockopt(
                    fd,
                    libc::SOL_SOCKET,
                    libc::SO_REUSEPORT,
                    (&raw const one).cast::<libc::c_void>(),
                    std::mem::size_of::<libc::c_int>() as libc::socklen_t,
                );
            }
        }
        let sock = unsafe { StdUdpSocket::from_raw_fd(fd) };
        let IpAddr::V4(v4) = addr.ip() else {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "expected IPv4 bind address",
            ));
        };
        let sa = libc::sockaddr_in {
            #[cfg(any(
                target_os = "macos",
                target_os = "ios",
                target_os = "freebsd",
                target_os = "netbsd",
                target_os = "openbsd",
                target_os = "dragonfly"
            ))]
            sin_len: std::mem::size_of::<libc::sockaddr_in>() as u8,
            sin_family: libc::AF_INET as libc::sa_family_t,
            sin_port: addr.port().to_be(),
            sin_addr: libc::in_addr {
                s_addr: u32::from_ne_bytes(v4.octets()),
            },
            sin_zero: [0; 8],
        };
        let rc = unsafe {
            use std::os::unix::io::AsRawFd;
            libc::bind(
                sock.as_raw_fd(),
                (&raw const sa).cast::<libc::sockaddr>(),
                std::mem::size_of::<libc::sockaddr_in>() as libc::socklen_t,
            )
        };
        if rc != 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(sock)
    }
    #[cfg(not(unix))]
    {
        StdUdpSocket::bind(addr)
    }
}

/// Best-effort non-loopback local IPv4 addresses for advertising in Tier 1 endpoint records and QR URIs.
pub fn local_direct_endpoints(mesh_port: u16) -> Vec<String> {
    let mut addrs = Vec::new();
    // Standard UDP route-probe trick (no packets actually sent) finds the primary LAN interface IP.
    for probe in ["192.168.1.1:80", "10.0.0.1:80", "1.1.1.1:80"] {
        if let Ok(sock) = StdUdpSocket::bind("0.0.0.0:0")
            && sock.connect(probe).is_ok()
            && let Ok(local) = sock.local_addr()
            && !local.ip().is_loopback()
            && !local.ip().is_unspecified()
        {
            let ep = SocketAddr::new(local.ip(), mesh_port).to_string();
            if !addrs.contains(&ep) {
                addrs.push(ep);
            }
        }
    }
    addrs
}
