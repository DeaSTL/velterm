//! Bilateral trust store (`peers.toml`) and passive pending-peer queue.
//!
//! Enforces explicit per-peer authorization: a connection is accepted only if the peer's
//! Ed25519 SPKI `NodeId` is present in `trusted`.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::RwLock;
use std::time::{SystemTime, UNIX_EPOCH};
use velterm_core::mesh::{
    NodeId, PeerEntry, PeerRole, PendingPeer, load_peers_from, save_peers_to,
};
use velterm_core::model::normalize_host_id;

pub struct TrustStore {
    peers_path: Option<PathBuf>,
    inner: RwLock<TrustInner>,
}

struct TrustInner {
    trusted: HashMap<NodeId, PeerEntry>,
    /// Live discovered endpoints (LAN beacons + Tier 1 directory), separate from static config
    /// so dynamic IPs don't dirty `peers.toml` on every beacon.
    dynamic_endpoints: HashMap<NodeId, Vec<String>>,
    /// Verified in-cluster Nodes seen on LAN/Tier 1 that are NOT yet pinned in `trusted`.
    pending: HashMap<NodeId, PendingPeer>,
}

impl TrustStore {
    pub fn load(peers_path: PathBuf) -> Self {
        let entries = load_peers_from(&peers_path);
        let mut trusted = HashMap::new();
        for e in entries {
            trusted.insert(e.node_id, e);
        }
        Self {
            peers_path: Some(peers_path),
            inner: RwLock::new(TrustInner {
                trusted,
                dynamic_endpoints: HashMap::new(),
                pending: HashMap::new(),
            }),
        }
    }

    pub fn in_memory() -> Self {
        Self {
            peers_path: None,
            inner: RwLock::new(TrustInner {
                trusted: HashMap::new(),
                dynamic_endpoints: HashMap::new(),
                pending: HashMap::new(),
            }),
        }
    }

    pub fn is_trusted(&self, node_id: &NodeId) -> bool {
        self.inner
            .read()
            .map(|g| g.trusted.contains_key(node_id))
            .unwrap_or(false)
    }

    pub fn get(&self, node_id: &NodeId) -> Option<PeerEntry> {
        self.inner
            .read()
            .ok()
            .and_then(|g| g.trusted.get(node_id).cloned())
    }

    pub fn all_trusted(&self) -> Vec<PeerEntry> {
        let Ok(g) = self.inner.read() else {
            return Vec::new();
        };
        let mut list: Vec<PeerEntry> = g.trusted.values().cloned().collect();
        list.sort_by(|a, b| a.name.cmp(&b.name));
        list
    }

    /// Finds a trusted entry by normalized alias, exact name, canonical `NodeId`, or short prefix.
    pub fn find_trusted(&self, query: &str) -> Option<PeerEntry> {
        let q = query.trim();
        if q.is_empty() {
            return None;
        }
        let Ok(g) = self.inner.read() else {
            return None;
        };
        if let Ok(id) = q.parse::<NodeId>()
            && let Some(entry) = g.trusted.get(&id)
        {
            return Some(entry.clone());
        }
        let norm = normalize_host_id(q);
        let lower = q.to_ascii_lowercase();
        for entry in g.trusted.values() {
            if entry.name.eq_ignore_ascii_case(q)
                || normalize_host_id(&entry.name) == norm
                || entry.node_id.short() == lower
            {
                return Some(entry.clone());
            }
        }
        None
    }

    /// Adds or updates a trusted peer and persists `peers.toml` atomically.
    pub fn upsert_trusted(&self, mut entry: PeerEntry) -> Result<PeerEntry, String> {
        entry.name = entry.name.trim().to_owned();
        if entry.name.is_empty() {
            entry.name = entry.node_id.short();
        }
        let snapshot = {
            let mut g = self
                .inner
                .write()
                .map_err(|_| "trust store lock poisoned".to_owned())?;
            g.pending.remove(&entry.node_id);
            g.trusted.insert(entry.node_id, entry.clone());
            let mut list: Vec<PeerEntry> = g.trusted.values().cloned().collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            list
        };
        if let Some(ref path) = self.peers_path {
            save_peers_to(path, &snapshot)
                .map_err(|e| format!("failed to save {}: {e}", path.display()))?;
        }
        Ok(entry)
    }

    /// Removes a trusted peer by name or `NodeId` and persists `peers.toml`.
    pub fn remove_trusted(&self, query: &str) -> Result<Option<PeerEntry>, String> {
        let Some(found) = self.find_trusted(query) else {
            return Ok(None);
        };
        let (removed, snapshot) = {
            let mut g = self
                .inner
                .write()
                .map_err(|_| "trust store lock poisoned".to_owned())?;
            let removed = g.trusted.remove(&found.node_id);
            g.dynamic_endpoints.remove(&found.node_id);
            let mut list: Vec<PeerEntry> = g.trusted.values().cloned().collect();
            list.sort_by(|a, b| a.name.cmp(&b.name));
            (removed, list)
        };
        if let Some(ref path) = self.peers_path {
            save_peers_to(path, &snapshot)
                .map_err(|e| format!("failed to save {}: {e}", path.display()))?;
        }
        Ok(removed)
    }

    /// Updates dynamic discovered endpoints (LAN beacon or Tier 1 directory) for a Node.
    /// Returns `true` if `node_id` is already trusted (so caller can trigger direct upgrade).
    pub fn record_discovered(
        &self,
        local_id: &NodeId,
        cluster_key_bytes: &[u8],
        node_id: NodeId,
        name: String,
        endpoints: Vec<String>,
    ) -> bool {
        if node_id == *local_id {
            return false;
        }
        let Ok(mut g) = self.inner.write() else {
            return false;
        };
        if g.trusted.contains_key(&node_id) {
            if !endpoints.is_empty() {
                let entry = g.dynamic_endpoints.entry(node_id).or_default();
                for ep in endpoints {
                    if !entry.contains(&ep) {
                        entry.insert(0, ep);
                    }
                }
                entry.truncate(8);
            }
            return true;
        }
        let sas = NodeId::sas_code(local_id, &node_id, cluster_key_bytes);
        let now = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        let pending = g.pending.entry(node_id).or_insert_with(|| PendingPeer {
            name: name.clone(),
            node_id,
            endpoints: Vec::new(),
            sas: sas.clone(),
            seen_at_secs: now,
        });
        pending.name = name;
        pending.sas = sas;
        pending.seen_at_secs = now;
        for ep in endpoints {
            if !pending.endpoints.contains(&ep) {
                pending.endpoints.push(ep);
            }
        }
        pending.endpoints.truncate(8);
        false
    }

    pub fn pending_peers(&self) -> Vec<PendingPeer> {
        let Ok(g) = self.inner.read() else {
            return Vec::new();
        };
        let mut list: Vec<PendingPeer> = g.pending.values().cloned().collect();
        list.sort_by_key(|a| std::cmp::Reverse(a.seen_at_secs));
        list
    }

    /// Approves a pending in-cluster Node into `peers.toml`.
    pub fn approve_pending(&self, query: &str, role: PeerRole) -> Result<PeerEntry, String> {
        let q = query.trim();
        let pending = {
            let g = self
                .inner
                .read()
                .map_err(|_| "trust store lock poisoned".to_owned())?;
            let norm = normalize_host_id(q);
            let lower = q.to_ascii_lowercase();
            let parsed_id = q.parse::<NodeId>().ok();
            g.pending
                .values()
                .find(|p| {
                    parsed_id == Some(p.node_id)
                        || p.name.eq_ignore_ascii_case(q)
                        || normalize_host_id(&p.name) == norm
                        || p.node_id.short() == lower
                })
                .cloned()
        }
        .ok_or_else(|| format!("no pending in-cluster peer matching {q:?}"))?;

        let entry = PeerEntry {
            name: pending.name,
            node_id: pending.node_id,
            role,
            endpoints: pending.endpoints,
            color: None,
            trusted_at: Some(format!("{}", pending.seen_at_secs)),
        };
        self.upsert_trusted(entry)
    }

    /// Returns all known direct endpoints for a trusted Peer (dynamic LAN/Tier-1 first, then
    /// configured static endpoints, deduplicated).
    pub fn candidate_endpoints(&self, node_id: &NodeId) -> Vec<String> {
        let Ok(g) = self.inner.read() else {
            return Vec::new();
        };
        let mut out = Vec::new();
        if let Some(dyn_eps) = g.dynamic_endpoints.get(node_id) {
            for ep in dyn_eps {
                if !out.contains(ep) {
                    out.push(ep.clone());
                }
            }
        }
        if let Some(entry) = g.trusted.get(node_id) {
            for ep in &entry.endpoints {
                if !out.contains(ep) {
                    out.push(ep.clone());
                }
            }
        }
        out
    }
}
