# Dual-Gate mTLS Peer Federation with Two-Tier Blind Relay

We are replacing Velterm's OpenSSH `ControlMaster` federation (`remote.rs`) and eventually its plaintext Tailscale-CLI `[gateway]` (`gateway.rs`) with a symmetric, zero-SSH peer mesh: every **Node** and **Client** holds a self-signed NIST P-256 ECDSA certificate identified by its SPKI SHA-256 fingerprint (**Node Identity**) — chosen over Ed25519 so Apple's `Network.framework` (`NWProtocolTLS` + `Security.framework` / `CryptoKit.P256`) negotiates TLS 1.3 mTLS natively on iOS with zero FFI — connections require explicit bilateral pinning in `peers.toml`, and discovery combines a client-side **Cluster Key** (keyed LAN beacons + encrypted endpoint directory) with a self-hostable zero-trust **Relay** (`velterm-peer`) that acts as a Tier 1 pairing/rendezvous mailbox and a Tier 2 blind WebSocket byte-relay fallback when direct P2P fails.

## Considered Options

- **OpenSSH `ControlMaster` + `velterm proxy` (dropped):** Required SSH key/agent setup, dragged ~1,480 LOC of subprocess lifecycle and auth-session hacks across all four crates, couldn't serve the iOS client, and blocked remote media forwarding.
- **Tailscale-only plaintext TCP (`gateway.rs`):** Worked for iOS over Tailscale but required every machine to join a single tailnet, shelled out to `tailscale status`/`whois` per connection, and offered no LAN-only or standalone pairing story. We keep `[gateway]` on port `7681` temporarily until `veltermapp` cuts over to `[mesh]` on `7682`.
- **Noise Protocol (`Noise_IKpsk2`) + SPAKE2:** Minimal pure-Rust footprint, but Apple's `Network.framework` does not speak Noise natively, forcing a Rust UniFFI/XCFramework bridge into `veltermapp`.
- **Cluster Root CA + signed leaf certificates:** Eliminates pairwise approvals in large fleets and allows fleet-wide CRL revocation, but introduces a privileged CA private key that must be backed up and protected; overkill for a single-owner personal cluster.
- **`iroh` QUIC mesh + `iroh-relay`:** Gives internet UDP hole-punching and QUIC multi-streaming out of the box, but requires UniFFI bindings on iOS instead of native Swift `NWProtocolTLS` + WebSockets and can hit restrictive UDP firewalls.

## Consequences

- **Two-secret boundary:** `cluster_key` never leaves devices (blinds LAN beacons and encrypts Tier 1 directory blobs), while `relay_token` only gates Relay bandwidth admission. Compromising the Relay reveals no plaintext terminal output, no endpoint IPs, and no ability to inject a peer.
- **Connection-per-stream (no custom muxer):** Each Peer maintains 2–3 concurrent mTLS 1.3 streams (`Watch`, reusable `RPC/Media`, on-demand `Attach`), matching `ipc.rs` and Swift `VeltermKit` identically and preventing large media fetches from head-of-line blocking interactive PTY typing.
- **1-hop symmetric aggregation:** Peer-to-Peer `Watch` returns only local sessions to eliminate duplicate sessions and loops in 3+ Node meshes; thin Clients may optionally request `include_peers: true`.
- **Uniform remote capability boundary:** All authenticated remote Peers and Clients pass through the same capability filter (`Quit`, `Show`, `Hide`, and trust mutations stay Unix-socket-only); `role = "peer" | "client"` in `peers.toml` controls only whether a Node initiates outbound federation.
