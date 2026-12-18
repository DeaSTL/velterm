//! `velterm-peer` — Standalone zero-trust Tier 1 (rendezvous/directory) & Tier 2 (blind WSS relay)
//! binary for Velterm mesh federation.
//!
//! Configuration via environment variables:
//! - `VELTERM_PEER_LISTEN` (default `0.0.0.0:7680`)
//! - `VELTERM_RELAY_TOKEN` (optional; when set, requires `Authorization: Bearer <token>`)

use anyhow::Context;
use std::net::SocketAddr;
use velterm_peer::{PeerServerConfig, serve};

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let listen: SocketAddr = std::env::var("VELTERM_PEER_LISTEN")
        .unwrap_or_else(|_| "0.0.0.0:7680".to_owned())
        .parse()
        .context("invalid VELTERM_PEER_LISTEN socket address")?;
    let relay_token = std::env::var("VELTERM_RELAY_TOKEN")
        .ok()
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty());

    let listener = tokio::net::TcpListener::bind(listen)
        .await
        .with_context(|| format!("failed to bind velterm-peer on {listen}"))?;
    let auth_state = if relay_token.is_some() {
        "admission token required"
    } else {
        "open (no VELTERM_RELAY_TOKEN set)"
    };
    eprintln!("velterm-peer listening on {listen} ({auth_state})");
    serve(listener, PeerServerConfig { relay_token }).await
}
