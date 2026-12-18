//! Mesh identity, cluster key crypto, bilateral `peers.toml` store, SPAKE2 pairing helpers,
//! LAN discovery beacons, and zero-trust Relay (`velterm-peer`) wire protocol types.

use base64::Engine;
use chacha20poly1305::aead::{Aead, KeyInit, Payload};
use chacha20poly1305::{ChaCha20Poly1305, Nonce};
use p256::ecdsa::signature::{Signer, Verifier};
use p256::ecdsa::{Signature, SigningKey, VerifyingKey};
use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

pub const DEFAULT_MESH_PORT: u16 = 7682;
pub const DEFAULT_LAN_DISCOVERY_PORT: u16 = 7683;
pub const DEFAULT_LAN_MULTICAST_V4: &str = "239.255.76.82";

/// RFC 5480 DER SubjectPublicKeyInfo prefix for an uncompressed 65-byte NIST P-256 public key
/// (`0x04 || X(32) || Y(32)`):
/// `SEQUENCE { SEQUENCE { OID id-ecPublicKey, OID prime256v1 }, BIT STRING (0 unused bits, 65 bytes) }`.
///
/// Using NIST P-256 ensures 100% native TLS 1.3 mTLS and CryptoKit/Security.framework
/// interoperability on iOS (`NWProtocolTLS` + `SecIdentity`) as well as Linux/macOS (`rustls`).
const P256_SPKI_PREFIX: [u8; 26] = [
    0x30, 0x59, 0x30, 0x13, 0x06, 0x07, 0x2a, 0x86, 0x48, 0xce, 0x3d, 0x02, 0x01, 0x06, 0x08,
    0x2a, 0x86, 0x48, 0xce, 0x3d, 0x03, 0x01, 0x07, 0x03, 0x42, 0x00,
];

/// Persistent cryptographic identity of a **Node** or **Client**:
/// SHA-256 of its NIST P-256 SubjectPublicKeyInfo (SPKI) DER bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct NodeId([u8; 32]);

impl NodeId {
    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    /// Computes the canonical `NodeId` directly from a NIST P-256 verifying key using
    /// the RFC 5480 SPKI DER encoding (guaranteed identical to `from_cert_der` and iOS CryptoKit).
    pub fn from_p256_verifying_key(vk: &VerifyingKey) -> Self {
        let ep = vk.to_encoded_point(false);
        let mut spki = [0u8; 91];
        spki[..26].copy_from_slice(&P256_SPKI_PREFIX);
        spki[26..].copy_from_slice(ep.as_bytes());
        let digest = Sha256::digest(spki);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Self(out)
    }

    /// Computes the canonical `NodeId` from a DER-encoded X.509 certificate by hashing
    /// its SubjectPublicKeyInfo bytes.
    pub fn from_cert_der(cert_der: &[u8]) -> Result<Self, String> {
        let (_, cert) = x509_parser::parse_x509_certificate(cert_der)
            .map_err(|e| format!("invalid X.509 certificate DER: {e}"))?;
        let spki_raw = cert.public_key().raw;
        let digest = Sha256::digest(spki_raw);
        let mut out = [0u8; 32];
        out.copy_from_slice(&digest);
        Ok(Self(out))
    }

    /// Canonical string form: `sha256:<64-lowercase-hex>`.
    pub fn to_canonical(&self) -> String {
        format!("sha256:{}", encode_hex(&self.0))
    }

    /// Short human-readable prefix (`4a9c-2f10-e8b1`).
    pub fn short(&self) -> String {
        let hex = encode_hex(&self.0[..6]);
        format!("{}-{}-{}", &hex[0..4], &hex[4..8], &hex[8..12])
    }

    /// Symmetric 6-digit Short Authentication String (`482-917`) derived from two NodeIds
    /// and a shared context (e.g., cluster key or SPAKE2 key). Order-independent.
    pub fn sas_code(a: &Self, b: &Self, context: &[u8]) -> String {
        let (lo, hi) = if a.0 <= b.0 { (a, b) } else { (b, a) };
        let mut hasher = blake3::Hasher::new();
        hasher.update(b"velterm sas v1\0");
        hasher.update(&lo.0);
        hasher.update(&hi.0);
        hasher.update(context);
        let digest = hasher.finalize();
        let bytes = digest.as_bytes();
        let n = u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]) % 1_000_000;
        format!("{:03}-{:03}", n / 1000, n % 1000)
    }
}

impl fmt::Display for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.to_canonical())
    }
}

impl fmt::Debug for NodeId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "NodeId({})", self.short())
    }
}

impl FromStr for NodeId {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let trimmed = s.trim();
        let hex = trimmed
            .strip_prefix("sha256:")
            .or_else(|| trimmed.strip_prefix("SHA256:"))
            .unwrap_or(trimmed);
        let bytes = decode_hex_32(hex)?;
        Ok(Self(bytes))
    }
}

impl Serialize for NodeId {
    fn serialize<S: serde::Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.to_canonical())
    }
}

impl<'de> Deserialize<'de> for NodeId {
    fn deserialize<D: serde::Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        Self::from_str(&raw).map_err(serde::de::Error::custom)
    }
}

/// Role of a trusted entry in `peers.toml`.
///
/// Controls only whether `veltermd` initiates outbound federation (`Peer`) or accepts
/// inbound-only connections (`Client`, e.g., iOS `veltermapp`). Both share the same
/// remote capability boundary.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum PeerRole {
    #[default]
    Peer,
    Client,
}

impl PeerRole {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Peer => "peer",
            Self::Client => "client",
        }
    }
}

impl FromStr for PeerRole {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "peer" => Ok(Self::Peer),
            "client" => Ok(Self::Client),
            other => Err(format!("invalid peer role {other:?} (expected peer or client)")),
        }
    }
}

/// Strictly client-side 256-bit **Cluster Key** shared across a single-owner **Cluster**.
///
/// Never sent to the **Relay**; used only to blind LAN discovery beacons, derive the opaque
/// Tier 1 directory `room_id`, and AEAD-encrypt endpoint records stored on the Relay.
#[derive(Clone, PartialEq, Eq)]
pub struct ClusterKey([u8; 32]);

impl ClusterKey {
    pub fn generate() -> Self {
        let mut bytes = [0u8; 32];
        rand::rngs::OsRng.fill_bytes(&mut bytes);
        Self(bytes)
    }

    pub const fn from_bytes(bytes: [u8; 32]) -> Self {
        Self(bytes)
    }

    pub const fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    pub fn to_hex(&self) -> String {
        encode_hex(&self.0)
    }

    pub fn from_hex(s: &str) -> Result<Self, String> {
        Ok(Self(decode_hex_32(s.trim())?))
    }

    /// Opaque room identifier safe to send to a zero-trust **Relay**.
    pub fn room_id(&self) -> String {
        let key = blake3::derive_key("velterm cluster room id v1", &self.0);
        encode_hex(&key)
    }

    /// 16-byte keyed MAC authenticating a LAN discovery beacon.
    pub fn beacon_mac(
        &self,
        node_id: &NodeId,
        mesh_port: u16,
        name: &str,
        nonce: &[u8; 16],
    ) -> [u8; 16] {
        let mac_key = blake3::derive_key("velterm lan beacon mac v1", &self.0);
        let mut hasher = blake3::Hasher::new_keyed(&mac_key);
        hasher.update(node_id.as_bytes());
        hasher.update(&mesh_port.to_be_bytes());
        hasher.update(&(name.len() as u32).to_be_bytes());
        hasher.update(name.as_bytes());
        hasher.update(nonce);
        let digest = hasher.finalize();
        let mut out = [0u8; 16];
        out.copy_from_slice(&digest.as_bytes()[..16]);
        out
    }

    fn directory_aead_key(&self) -> [u8; 32] {
        blake3::derive_key("velterm directory aead v1", &self.0)
    }

    /// Encrypts an endpoint record blob for storage on Tier 1 of the Relay.
    /// Wire format: `[12-byte random nonce][ChaCha20Poly1305 ciphertext + 16-byte tag]`.
    pub fn seal_directory_blob(&self, plaintext: &[u8]) -> Result<Vec<u8>, String> {
        let key = self.directory_aead_key();
        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|e| format!("aead init failed: {e}"))?;
        let mut nonce_bytes = [0u8; 12];
        rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
        let aad = self.room_id();
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce_bytes),
                Payload {
                    msg: plaintext,
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|e| format!("directory seal failed: {e}"))?;
        let mut out = Vec::with_capacity(12 + ciphertext.len());
        out.extend_from_slice(&nonce_bytes);
        out.extend_from_slice(&ciphertext);
        Ok(out)
    }

    /// Decrypts a Tier 1 Relay directory blob sealed by [`Self::seal_directory_blob`].
    pub fn open_directory_blob(&self, sealed: &[u8]) -> Result<Vec<u8>, String> {
        if sealed.len() < 12 + 16 {
            return Err("sealed directory blob too short".to_owned());
        }
        let key = self.directory_aead_key();
        let cipher = ChaCha20Poly1305::new_from_slice(&key)
            .map_err(|e| format!("aead init failed: {e}"))?;
        let aad = self.room_id();
        cipher
            .decrypt(
                Nonce::from_slice(&sealed[..12]),
                Payload {
                    msg: &sealed[12..],
                    aad: aad.as_bytes(),
                },
            )
            .map_err(|_| "directory blob authentication failed (wrong cluster key or tampered)".to_owned())
    }
}

impl fmt::Debug for ClusterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "ClusterKey(room={})", &self.room_id()[..12])
    }
}

/// Signed endpoint advertisement published to Tier 1 Relay (encrypted inside `ClusterKey`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EndpointRecord {
    pub node_id: NodeId,
    pub name: String,
    pub role: PeerRole,
    pub addrs: Vec<String>,
    pub timestamp_secs: u64,
    pub pubkey_hex: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedEndpointRecord {
    pub record_json: String,
    pub signature_hex: String,
}

impl SignedEndpointRecord {
    pub fn sign(record: &EndpointRecord, signing_key: &SigningKey) -> Result<Self, String> {
        let record_json =
            serde_json::to_string(record).map_err(|e| format!("serialize endpoint record: {e}"))?;
        let mut msg = Vec::with_capacity(32 + record_json.len());
        msg.extend_from_slice(b"velterm endpoint record v1\0");
        msg.extend_from_slice(record_json.as_bytes());
        let sig: Signature = signing_key.sign(&msg);
        Ok(Self {
            record_json,
            signature_hex: encode_hex(&sig.to_bytes()),
        })
    }

    pub fn verify(&self) -> Result<EndpointRecord, String> {
        let record: EndpointRecord = serde_json::from_str(&self.record_json)
            .map_err(|e| format!("invalid endpoint record json: {e}"))?;
        let pub_bytes = decode_hex(&record.pubkey_hex)?;
        let vk = VerifyingKey::from_sec1_bytes(&pub_bytes)
            .map_err(|e| format!("invalid P-256 SEC1 pubkey: {e}"))?;
        let expected_id = NodeId::from_p256_verifying_key(&vk);
        if expected_id != record.node_id {
            return Err("endpoint record node_id does not match pubkey".to_owned());
        }
        let sig_bytes = decode_hex_64(&self.signature_hex)?;
        let sig = Signature::from_slice(&sig_bytes)
            .map_err(|e| format!("invalid P-256 signature bytes: {e}"))?;
        let mut msg = Vec::with_capacity(32 + self.record_json.len());
        msg.extend_from_slice(b"velterm endpoint record v1\0");
        msg.extend_from_slice(self.record_json.as_bytes());
        vk.verify(&msg, &sig)
            .map_err(|_| "endpoint record signature invalid".to_owned())?;
        Ok(record)
    }
}

/// Keyed UDP/mDNS LAN discovery packet. Unauthenticated senders cannot forge a valid `mac_hex`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LanBeacon {
    pub v: u8,
    pub node_id: NodeId,
    pub name: String,
    pub mesh_port: u16,
    pub nonce_hex: String,
    pub mac_hex: String,
}

impl LanBeacon {
    pub fn build(cluster_key: &ClusterKey, node_id: NodeId, name: String, mesh_port: u16) -> Self {
        let mut nonce = [0u8; 16];
        rand::rngs::OsRng.fill_bytes(&mut nonce);
        let mac = cluster_key.beacon_mac(&node_id, mesh_port, &name, &nonce);
        Self {
            v: 1,
            node_id,
            name,
            mesh_port,
            nonce_hex: encode_hex(&nonce),
            mac_hex: encode_hex(&mac),
        }
    }

    pub fn verify(&self, cluster_key: &ClusterKey) -> bool {
        if self.v != 1 || self.mesh_port == 0 {
            return false;
        }
        let Ok(nonce) = decode_hex_16(&self.nonce_hex) else {
            return false;
        };
        let Ok(provided_mac) = decode_hex_16(&self.mac_hex) else {
            return false;
        };
        let expected = cluster_key.beacon_mac(&self.node_id, self.mesh_port, &self.name, &nonce);
        constant_time_eq_16(&expected, &provided_mac)
    }
}

// ---------------------------------------------------------------------------
// SPAKE2 Pairing helpers (one-step `velterm pair` + QR bootstrap)
// ---------------------------------------------------------------------------

const PAIR_WORDS: &[&str] = &[
    "acorn", "amber", "anchor", "apple", "atlas", "aurora", "badge", "basalt", "beacon", "birch",
    "blaze", "breeze", "bridge", "brook", "canyon", "cedar", "chalk", "cinder", "citadel", "cliff",
    "clover", "cobalt", "comet", "copper", "coral", "crane", "crest", "crown", "crystal", "cypress",
    "dawn", "delta", "drift", "dune", "echo", "elm", "ember", "falcon", "fern", "fjord", "flint",
    "forest", "forge", "frost", "galaxy", "garnet", "glacier", "grove", "harbor", "hawk", "hazel",
    "hearth", "heron", "horizon", "indigo", "iris", "island", "ivory", "jade", "jasper", "juniper",
    "keel", "kelp", "kestrel", "kindle", "lagoon", "lantern", "larch", "laurel", "ledge", "lichen",
    "linden", "lotus", "lunar", "maple", "marble", "meadow", "mesa", "meteor", "mist", "monarch",
    "moss", "nebula", "nectar", "north", "nova", "oak", "oasis", "obsidian", "ochre", "olive",
    "onyx", "opal", "orbit", "orchid", "osprey", "otter", "pebble", "pelican", "petal", "phoenix",
    "pine", "plume", "polar", "poplar", "prairie", "prism", "pulse", "quartz", "quill", "raven",
    "reef", "ridge", "ripple", "river", "robin", "rowan", "ruby", "saffron", "sage", "sierra",
    "silver", "slate", "solar", "spruce", "star", "stone", "summit", "swift", "tamarack", "thistle",
    "timber", "topaz", "trail", "tulip", "tundra", "umber", "vale", "velvet", "verge", "vesper",
    "violet", "walnut", "willow", "zephyr",
];

/// Generates a human-friendly 3-part SPAKE2 pairing code such as `7-coral-velvet`.
pub fn generate_pairing_code() -> String {
    let mut rng = rand::rngs::OsRng;
    let num = (rng.next_u32() % 90) + 10;
    let w1 = PAIR_WORDS[(rng.next_u32() as usize) % PAIR_WORDS.len()];
    let w2 = PAIR_WORDS[(rng.next_u32() as usize) % PAIR_WORDS.len()];
    format!("{num}-{w1}-{w2}")
}

/// Derives the opaque Tier 1 pairing room ID from a pairing code so the Relay never sees
/// the plaintext code.
pub fn pairing_room_hash(code: &str) -> String {
    let norm = code.trim().to_ascii_lowercase();
    let digest = blake3::derive_key("velterm pair room v1", norm.as_bytes());
    encode_hex(&digest)
}

/// Active SPAKE2 handshake state (role A = initiator, role B = joiner).
pub struct SpakePairState(spake2::Spake2<spake2::Ed25519Group>);

impl SpakePairState {
    pub fn start_initiator(code: &str) -> (Self, Vec<u8>) {
        let norm = code.trim().to_ascii_lowercase();
        let (st, msg) = spake2::Spake2::<spake2::Ed25519Group>::start_a(
            &spake2::Password::new(norm.as_bytes()),
            &spake2::Identity::new(b"velterm-pair-initiator-v1"),
            &spake2::Identity::new(b"velterm-pair-joiner-v1"),
        );
        (Self(st), msg)
    }

    pub fn start_joiner(code: &str) -> (Self, Vec<u8>) {
        let norm = code.trim().to_ascii_lowercase();
        let (st, msg) = spake2::Spake2::<spake2::Ed25519Group>::start_b(
            &spake2::Password::new(norm.as_bytes()),
            &spake2::Identity::new(b"velterm-pair-initiator-v1"),
            &spake2::Identity::new(b"velterm-pair-joiner-v1"),
        );
        (Self(st), msg)
    }

    pub fn finish(self, peer_msg: &[u8]) -> Result<Vec<u8>, String> {
        self.0
            .finish(peer_msg)
            .map_err(|e| format!("SPAKE2 finish failed: {e}"))
    }
}

/// Payload exchanged encrypted inside the SPAKE2 pairing handshake.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairingBundle {
    pub node_id: NodeId,
    pub name: String,
    pub role: PeerRole,
    pub addrs: Vec<String>,
    /// Present when sent by the initiator (existing Cluster member) to bootstrap the joiner.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cluster_key_hex: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_url: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relay_token: Option<String>,
}

/// Seals a [`PairingBundle`] using the 32-byte key derived from SPAKE2.
pub fn seal_pairing_bundle(
    spake_key: &[u8],
    role_tag: &[u8],
    bundle: &PairingBundle,
) -> Result<Vec<u8>, String> {
    let aead_key = blake3::derive_key("velterm pair bundle aead v1", spake_key);
    let cipher = ChaCha20Poly1305::new_from_slice(&aead_key)
        .map_err(|e| format!("pair aead init: {e}"))?;
    let mut nonce_bytes = [0u8; 12];
    rand::rngs::OsRng.fill_bytes(&mut nonce_bytes);
    let pt = serde_json::to_vec(bundle).map_err(|e| format!("serialize pairing bundle: {e}"))?;
    let ct = cipher
        .encrypt(
            Nonce::from_slice(&nonce_bytes),
            Payload {
                msg: &pt,
                aad: role_tag,
            },
        )
        .map_err(|e| format!("seal pairing bundle: {e}"))?;
    let mut out = Vec::with_capacity(12 + ct.len());
    out.extend_from_slice(&nonce_bytes);
    out.extend_from_slice(&ct);
    Ok(out)
}

/// Decrypts a [`PairingBundle`] sealed by [`seal_pairing_bundle`].
pub fn open_pairing_bundle(
    spake_key: &[u8],
    role_tag: &[u8],
    sealed: &[u8],
) -> Result<PairingBundle, String> {
    if sealed.len() < 12 + 16 {
        return Err("sealed pairing bundle too short".to_owned());
    }
    let aead_key = blake3::derive_key("velterm pair bundle aead v1", spake_key);
    let cipher = ChaCha20Poly1305::new_from_slice(&aead_key)
        .map_err(|e| format!("pair aead init: {e}"))?;
    let pt = cipher
        .decrypt(
            Nonce::from_slice(&sealed[..12]),
            Payload {
                msg: &sealed[12..],
                aad: role_tag,
            },
        )
        .map_err(|_| "pairing authentication failed (wrong code or MITM)".to_owned())?;
    serde_json::from_slice(&pt).map_err(|e| format!("invalid pairing bundle json: {e}"))
}

/// Builds a `velterm://pair?...` URI suitable for QR encoding (e.g., iOS `veltermapp`).
pub fn build_pairing_qr_uri(
    node_id: &NodeId,
    name: &str,
    code: &str,
    relay_url: Option<&str>,
    addrs: &[String],
) -> String {
    let mut uri = format!(
        "velterm://pair?fp={}&name={}&code={}",
        percent_encode(&node_id.to_canonical()),
        percent_encode(name),
        percent_encode(code),
    );
    if let Some(url) = relay_url.filter(|s| !s.trim().is_empty()) {
        uri.push_str("&relay=");
        uri.push_str(&percent_encode(url));
    }
    if !addrs.is_empty() {
        uri.push_str("&addrs=");
        uri.push_str(&percent_encode(&addrs.join(",")));
    }
    uri
}

// ---------------------------------------------------------------------------
// Relay (`velterm-peer`) wire protocol shared between server & daemon
// ---------------------------------------------------------------------------

/// Signed P-256 ECDSA challenge-response authenticating a Node's presence on Tier 1 Relay.
pub fn sign_relay_challenge(nonce_hex: &str, signing_key: &SigningKey) -> String {
    let mut msg = Vec::with_capacity(32 + nonce_hex.len());
    msg.extend_from_slice(b"velterm relay auth v1\0");
    msg.extend_from_slice(nonce_hex.as_bytes());
    let sig: Signature = signing_key.sign(&msg);
    encode_hex(&sig.to_bytes())
}

pub fn verify_relay_challenge(
    nonce_hex: &str,
    node_id: &NodeId,
    pubkey_hex: &str,
    signature_hex: &str,
) -> Result<(), String> {
    let pub_bytes = decode_hex(pubkey_hex)?;
    let vk = VerifyingKey::from_sec1_bytes(&pub_bytes)
        .map_err(|e| format!("invalid P-256 pubkey: {e}"))?;
    if NodeId::from_p256_verifying_key(&vk) != *node_id {
        return Err("node_id does not match pubkey".to_owned());
    }
    let sig_bytes = decode_hex_64(signature_hex)?;
    let sig = Signature::from_slice(&sig_bytes)
        .map_err(|e| format!("invalid P-256 signature: {e}"))?;
    let mut msg = Vec::with_capacity(32 + nonce_hex.len());
    msg.extend_from_slice(b"velterm relay auth v1\0");
    msg.extend_from_slice(nonce_hex.as_bytes());
    vk.verify(&msg, &sig)
        .map_err(|_| "relay auth signature invalid".to_owned())
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DirectoryBlob {
    pub node_id: NodeId,
    pub ciphertext_b64: String,
    pub updated_at_secs: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayControlClientMsg {
    Auth {
        node_id: NodeId,
        pubkey_hex: String,
        signature_hex: String,
        cluster_room_id: String,
    },
    PublishEndpoints {
        ciphertext_b64: String,
    },
    GetDirectory,
    RequestRelay {
        target_node_id: NodeId,
    },
    Ping,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum RelayControlServerMsg {
    Challenge {
        nonce_hex: String,
    },
    Authenticated,
    Directory {
        entries: Vec<DirectoryBlob>,
    },
    RelayReady {
        target_node_id: NodeId,
        session_token: String,
    },
    RelayInvite {
        from_node_id: NodeId,
        session_token: String,
    },
    Error {
        message: String,
    },
    Pong,
}

/// Messages relayed inside a Tier 1 ephemeral SPAKE2 pairing room (`/v1/pair/{room_hash}`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum PairRoomMsg {
    /// Sent by server once 2 participants are present (`initiator` vs `joiner`).
    Ready { role: String },
    /// SPAKE2 round-1 public curve point (base64).
    SpakeMsg { data_b64: String },
    /// AEAD-encrypted [`PairingBundle`] (base64).
    EncryptedBundle { data_b64: String },
    /// Confirmation after both sides verify SAS / pin certificates.
    Done,
    /// Error / room burn notice.
    Error { message: String },
}

// ---------------------------------------------------------------------------
// Bilateral `peers.toml` store (~/.config/velterm/peers.toml)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PeerEntry {
    pub name: String,
    pub node_id: NodeId,
    #[serde(default)]
    pub role: PeerRole,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub endpoints: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub color: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trusted_at: Option<String>,
}

/// A Node that proved knowledge of our `cluster_key` on LAN (or Tier 1) but has not yet
/// been explicitly pinned in `peers.toml`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PendingPeer {
    pub name: String,
    pub node_id: NodeId,
    pub endpoints: Vec<String>,
    pub sas: String,
    pub seen_at_secs: u64,
}

pub fn peers_toml_path() -> PathBuf {
    dirs::config_dir()
        .map(|d| d.join("velterm"))
        .unwrap_or_else(crate::store::uid_tmp_dir)
        .join("peers.toml")
}

pub fn load_peers_from(path: &Path) -> Vec<PeerEntry> {
    let Ok(text) = std::fs::read_to_string(path) else {
        return Vec::new();
    };
    parse_peers_toml(&text)
}

pub fn save_peers_to(path: &Path, peers: &[PeerEntry]) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let body = render_peers_toml(peers);
    let tmp = path.with_extension("toml.tmp");
    std::fs::write(&tmp, body)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
    }
    std::fs::rename(&tmp, path)
}

pub fn render_peers_toml(peers: &[PeerEntry]) -> String {
    let mut out = String::from("# Velterm bilateral trusted peers allowlist (managed by veltermd)\n");
    for p in peers {
        out.push_str("\n[[peers]]\n");
        out.push_str(&format!("name = {}\n", toml_quote(&p.name)));
        out.push_str(&format!("node_id = {}\n", toml_quote(&p.node_id.to_canonical())));
        out.push_str(&format!("role = {}\n", toml_quote(p.role.as_str())));
        if !p.endpoints.is_empty() {
            let items: Vec<String> = p.endpoints.iter().map(|e| toml_quote(e)).collect();
            out.push_str(&format!("endpoints = [{}]\n", items.join(", ")));
        }
        if let Some(ref c) = p.color {
            out.push_str(&format!("color = {}\n", toml_quote(c)));
        }
        if let Some(ref ts) = p.trusted_at {
            out.push_str(&format!("trusted_at = {}\n", toml_quote(ts)));
        }
    }
    out
}

pub fn parse_peers_toml(text: &str) -> Vec<PeerEntry> {
    let mut out = Vec::new();
    let mut in_peer = false;
    let mut name = String::new();
    let mut node_id: Option<NodeId> = None;
    let mut role = PeerRole::Peer;
    let mut endpoints: Vec<String> = Vec::new();
    let mut color: Option<String> = None;
    let mut trusted_at: Option<String> = None;

    let flush = |out: &mut Vec<PeerEntry>,
                 name: &mut String,
                 node_id: &mut Option<NodeId>,
                 role: &mut PeerRole,
                 endpoints: &mut Vec<String>,
                 color: &mut Option<String>,
                 trusted_at: &mut Option<String>| {
        if let Some(id) = node_id.take() {
            let clean_name = if name.trim().is_empty() {
                id.short()
            } else {
                name.trim().to_owned()
            };
            out.push(PeerEntry {
                name: clean_name,
                node_id: id,
                role: *role,
                endpoints: std::mem::take(endpoints),
                color: color.take(),
                trusted_at: trusted_at.take(),
            });
        }
        name.clear();
        *role = PeerRole::Peer;
        endpoints.clear();
        *color = None;
        *trusted_at = None;
    };

    for raw_line in text.lines() {
        let line = strip_toml_comment(raw_line).trim();
        if line.is_empty() {
            continue;
        }
        if line == "[[peers]]" {
            if in_peer {
                flush(
                    &mut out,
                    &mut name,
                    &mut node_id,
                    &mut role,
                    &mut endpoints,
                    &mut color,
                    &mut trusted_at,
                );
            }
            in_peer = true;
            continue;
        }
        if line.starts_with('[') && line.ends_with(']') {
            if in_peer {
                flush(
                    &mut out,
                    &mut name,
                    &mut node_id,
                    &mut role,
                    &mut endpoints,
                    &mut color,
                    &mut trusted_at,
                );
            }
            in_peer = false;
            continue;
        }
        if !in_peer {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let key = k.trim();
        let val = v.trim();
        match key {
            "name" => name = unquote_toml_str(val),
            "node_id" | "fingerprint" => {
                if let Ok(id) = NodeId::from_str(&unquote_toml_str(val)) {
                    node_id = Some(id);
                }
            }
            "role" => {
                if let Ok(r) = PeerRole::from_str(&unquote_toml_str(val)) {
                    role = r;
                }
            }
            "endpoints" => {
                endpoints = parse_toml_string_array(val);
            }
            "color" => {
                let s = unquote_toml_str(val);
                if !s.is_empty() {
                    color = Some(s);
                }
            }
            "trusted_at" => {
                let s = unquote_toml_str(val);
                if !s.is_empty() {
                    trusted_at = Some(s);
                }
            }
            _ => {}
        }
    }
    if in_peer {
        flush(
            &mut out,
            &mut name,
            &mut node_id,
            &mut role,
            &mut endpoints,
            &mut color,
            &mut trusted_at,
        );
    }
    out
}

// ---------------------------------------------------------------------------
// Hex / base64 / constant-time / TOML helpers
// ---------------------------------------------------------------------------

pub fn encode_base64(data: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(data)
}

pub fn decode_base64(s: &str) -> Result<Vec<u8>, String> {
    base64::engine::general_purpose::STANDARD
        .decode(s.trim())
        .map_err(|e| format!("invalid base64: {e}"))
}

pub fn encode_hex(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(HEX[(b >> 4) as usize] as char);
        out.push(HEX[(b & 0x0f) as usize] as char);
    }
    out
}

pub fn decode_hex(s: &str) -> Result<Vec<u8>, String> {
    let bytes = s.as_bytes();
    if !bytes.len().is_multiple_of(2) {
        return Err("odd hex length".to_owned());
    }
    let mut out = Vec::with_capacity(bytes.len() / 2);
    let (chunks, _) = bytes.as_chunks::<2>();
    for &[a, b] in chunks {
        let hi = hex_nibble(a)?;
        let lo = hex_nibble(b)?;
        out.push((hi << 4) | lo);
    }
    Ok(out)
}

fn hex_nibble(b: u8) -> Result<u8, String> {
    match b {
        b'0'..=b'9' => Ok(b - b'0'),
        b'a'..=b'f' => Ok(b - b'a' + 10),
        b'A'..=b'F' => Ok(b - b'A' + 10),
        _ => Err(format!("invalid hex byte: 0x{b:02x}")),
    }
}

fn decode_hex_16(s: &str) -> Result<[u8; 16], String> {
    let v = decode_hex(s)?;
    v.try_into()
        .map_err(|_| "expected 16 bytes (32 hex chars)".to_owned())
}

fn decode_hex_32(s: &str) -> Result<[u8; 32], String> {
    let v = decode_hex(s)?;
    v.try_into()
        .map_err(|_| "expected 32 bytes (64 hex chars)".to_owned())
}

fn decode_hex_64(s: &str) -> Result<[u8; 64], String> {
    let v = decode_hex(s)?;
    v.try_into()
        .map_err(|_| "expected 64 bytes (128 hex chars)".to_owned())
}

fn constant_time_eq_16(a: &[u8; 16], b: &[u8; 16]) -> bool {
    let mut diff = 0u8;
    for i in 0..16 {
        diff |= a[i] ^ b[i];
    }
    diff == 0
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~' | b':') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

fn toml_quote(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn strip_toml_comment(line: &str) -> &str {
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for (idx, ch) in line.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_dq => escaped = true,
            '"' if !in_sq => in_dq = !in_dq,
            '\'' if !in_dq => in_sq = !in_sq,
            '#' if !in_dq && !in_sq => return &line[..idx],
            _ => {}
        }
    }
    line
}

fn unquote_toml_str(s: &str) -> String {
    let t = s.trim();
    if t.len() >= 2 && t.starts_with('"') && t.ends_with('"') {
        let mut out = String::with_capacity(t.len() - 2);
        let mut chars = t[1..t.len() - 1].chars();
        while let Some(ch) = chars.next() {
            if ch == '\\' {
                match chars.next() {
                    Some('n') => out.push('\n'),
                    Some('r') => out.push('\r'),
                    Some('t') => out.push('\t'),
                    Some('"') => out.push('"'),
                    Some('\\') | None => out.push('\\'),
                    Some(other) => {
                        out.push('\\');
                        out.push(other);
                    }
                }
            } else {
                out.push(ch);
            }
        }
        out
    } else if t.len() >= 2 && t.starts_with('\'') && t.ends_with('\'') {
        t[1..t.len() - 1].to_owned()
    } else {
        t.to_owned()
    }
}

fn parse_toml_string_array(val: &str) -> Vec<String> {
    let trimmed = val.trim();
    let Some(inner) = trimmed.strip_prefix('[').and_then(|s| s.strip_suffix(']')) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut in_dq = false;
    let mut in_sq = false;
    let mut escaped = false;
    for ch in inner.chars() {
        if escaped {
            cur.push(ch);
            escaped = false;
            continue;
        }
        match ch {
            '\\' if in_dq => {
                cur.push(ch);
                escaped = true;
            }
            '"' if !in_sq => {
                in_dq = !in_dq;
                cur.push(ch);
            }
            '\'' if !in_dq => {
                in_sq = !in_sq;
                cur.push(ch);
            }
            ',' if !in_dq && !in_sq => {
                let item = unquote_toml_str(&cur);
                if !item.is_empty() {
                    out.push(item);
                }
                cur.clear();
            }
            c => cur.push(c),
        }
    }
    let item = unquote_toml_str(&cur);
    if !item.is_empty() {
        out.push(item);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_id_roundtrip_and_symmetric_sas() {
        let sk_a = SigningKey::random(&mut rand::rngs::OsRng);
        let sk_b = SigningKey::random(&mut rand::rngs::OsRng);
        let a = NodeId::from_p256_verifying_key(sk_a.verifying_key());
        let b = NodeId::from_p256_verifying_key(sk_b.verifying_key());

        let parsed: NodeId = a.to_canonical().parse().unwrap();
        assert_eq!(a, parsed);
        assert_eq!(NodeId::sas_code(&a, &b, b"ctx"), NodeId::sas_code(&b, &a, b"ctx"));
        assert_eq!(NodeId::sas_code(&a, &b, b"ctx").len(), 7);
    }

    #[test]
    fn cluster_key_seals_directory_and_rejects_wrong_key() {
        let k1 = ClusterKey::generate();
        let k2 = ClusterKey::generate();
        assert_ne!(k1.room_id(), k2.room_id());

        let sealed = k1.seal_directory_blob(b"{\"addrs\":[\"192.168.1.10:7682\"]}").unwrap();
        let opened = k1.open_directory_blob(&sealed).unwrap();
        assert_eq!(opened, b"{\"addrs\":[\"192.168.1.10:7682\"]}");
        assert!(k2.open_directory_blob(&sealed).is_err());
    }

    #[test]
    fn lan_beacon_authenticates_cluster_key_only() {
        let k1 = ClusterKey::generate();
        let k2 = ClusterKey::generate();
        let sk = SigningKey::random(&mut rand::rngs::OsRng);
        let id = NodeId::from_p256_verifying_key(sk.verifying_key());

        let mut beacon = LanBeacon::build(&k1, id, "linux-dev".into(), 7682);
        assert!(beacon.verify(&k1));
        assert!(!beacon.verify(&k2));

        beacon.mesh_port = 9999;
        assert!(!beacon.verify(&k1));
    }

    #[test]
    fn signed_endpoint_record_and_relay_challenge_verify() {
        let sk = SigningKey::random(&mut rand::rngs::OsRng);
        let vk = sk.verifying_key();
        let pub_hex = encode_hex(vk.to_encoded_point(false).as_bytes());
        let id = NodeId::from_p256_verifying_key(vk);
        let rec = EndpointRecord {
            node_id: id,
            name: "mac-studio".into(),
            role: PeerRole::Peer,
            addrs: vec!["192.168.1.42:7682".into()],
            timestamp_secs: 1_797_625_000,
            pubkey_hex: pub_hex.clone(),
        };
        let signed = SignedEndpointRecord::sign(&rec, &sk).unwrap();
        assert_eq!(signed.verify().unwrap(), rec);

        let sig = sign_relay_challenge("deadbeef", &sk);
        verify_relay_challenge("deadbeef", &id, &pub_hex, &sig).unwrap();
        assert!(verify_relay_challenge("other", &id, &pub_hex, &sig).is_err());
    }

    #[test]
    fn spake2_pairing_bundle_roundtrip_and_wrong_code_fails() {
        let code = generate_pairing_code();
        assert!(code.contains('-'));
        let id_a = spake2::Identity::new(b"velterm-pair-initiator");
        let id_b = spake2::Identity::new(b"velterm-pair-joiner");
        let (st_a, msg_a) = spake2::Spake2::<spake2::Ed25519Group>::start_a(
            &spake2::Password::new(code.as_bytes()),
            &id_a,
            &id_b,
        );
        let (st_b, msg_b) = spake2::Spake2::<spake2::Ed25519Group>::start_b(
            &spake2::Password::new(code.as_bytes()),
            &id_a,
            &id_b,
        );
        let key_a = st_a.finish(&msg_b).unwrap();
        let key_b = st_b.finish(&msg_a).unwrap();
        assert_eq!(key_a, key_b);

        let sk = SigningKey::random(&mut rand::rngs::OsRng);
        let bundle = PairingBundle {
            node_id: NodeId::from_p256_verifying_key(sk.verifying_key()),
            name: "linux-dev".into(),
            role: PeerRole::Peer,
            addrs: vec!["192.168.1.10:7682".into()],
            cluster_key_hex: Some(ClusterKey::generate().to_hex()),
            relay_url: Some("wss://peer.example.com".into()),
            relay_token: Some("tok_123".into()),
        };
        let sealed = seal_pairing_bundle(&key_a, b"init", &bundle).unwrap();
        let opened = open_pairing_bundle(&key_b, b"init", &sealed).unwrap();
        assert_eq!(opened, bundle);
        assert!(open_pairing_bundle(b"wrong-key-bytes-32-chars-padding", b"init", &sealed).is_err());
    }

    #[test]
    fn peers_toml_roundtrip() {
        let sk1 = SigningKey::random(&mut rand::rngs::OsRng);
        let sk2 = SigningKey::random(&mut rand::rngs::OsRng);
        let peers = vec![
            PeerEntry {
                name: "mac-studio".into(),
                node_id: NodeId::from_p256_verifying_key(sk1.verifying_key()),
                role: PeerRole::Peer,
                endpoints: vec!["192.168.1.42:7682".into(), "100.88.14.9:7682".into()],
                color: Some("#f59e0b".into()),
                trusted_at: Some("2026-12-18T15:00:00Z".into()),
            },
            PeerEntry {
                name: "iphone".into(),
                node_id: NodeId::from_p256_verifying_key(sk2.verifying_key()),
                role: PeerRole::Client,
                endpoints: Vec::new(),
                color: None,
                trusted_at: None,
            },
        ];
        let toml = render_peers_toml(&peers);
        let parsed = parse_peers_toml(&toml);
        assert_eq!(parsed, peers);
    }

    #[test]
    fn cross_language_swift_interop_vectors() {
        struct FixedRng(u8);
        impl rand::RngCore for FixedRng {
            fn next_u32(&mut self) -> u32 {
                let mut b = [0u8; 4];
                self.fill_bytes(&mut b);
                u32::from_le_bytes(b)
            }
            fn next_u64(&mut self) -> u64 {
                let mut b = [0u8; 8];
                self.fill_bytes(&mut b);
                u64::from_le_bytes(b)
            }
            fn fill_bytes(&mut self, dest: &mut [u8]) {
                for slot in dest.iter_mut() {
                    *slot = self.0;
                    self.0 = self.0.wrapping_add(1);
                }
            }
            fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand::Error> {
                self.fill_bytes(dest);
                Ok(())
            }
        }
        impl rand::CryptoRng for FixedRng {}

        let h_empty = encode_hex(blake3::hash(b"").as_bytes());
        let h_hello = encode_hex(blake3::hash(b"hello velterm").as_bytes());
        let long_in: Vec<u8> = (0u32..2500).map(|i| (i % 251) as u8).collect();
        let h_long = encode_hex(blake3::hash(&long_in).as_bytes());
        let room_pair = pairing_room_hash("42-amber-cedar");
        let ck = ClusterKey::from_bytes([0x11; 32]);
        let ck_room = ck.room_id();
        let id_a = NodeId::from_bytes([0xAA; 32]);
        let id_b = NodeId::from_bytes([0xBB; 32]);
        let mac = encode_hex(&ck.beacon_mac(&id_a, 7682, "linux-dev", &[0x22; 16]));
        let sas = NodeId::sas_code(&id_a, &id_b, b"context-bytes");

        let (st_a, msg_a) = spake2::Spake2::<spake2::Ed25519Group>::start_a_with_rng(
            &spake2::Password::new(b"42-amber-cedar"),
            &spake2::Identity::new(b"velterm-pair-initiator-v1"),
            &spake2::Identity::new(b"velterm-pair-joiner-v1"),
            FixedRng(1),
        );
        let (st_b, msg_b) = spake2::Spake2::<spake2::Ed25519Group>::start_b_with_rng(
            &spake2::Password::new(b"42-amber-cedar"),
            &spake2::Identity::new(b"velterm-pair-initiator-v1"),
            &spake2::Identity::new(b"velterm-pair-joiner-v1"),
            FixedRng(100),
        );
        let key_a = st_a.finish(&msg_b).unwrap();
        let key_b = st_b.finish(&msg_a).unwrap();
        assert_eq!(key_a, key_b);

        assert_eq!(h_empty, "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262");
        assert_eq!(h_hello, "d84bf5da17193f575607cbd0a1d38af96de21b6b76af126311721e26ec198feb");
        assert_eq!(h_long, "95e809954ebdd862debeb347d5715c09e73d150cd0704d4bbd834993a730e2ff");
        assert_eq!(room_pair, "d58906926d1914f18c210f074c485f55f16b1f10b2162b74e71b55536bd9496a");
        assert_eq!(ck_room, "8602814bda80d5d6db08b2af6e23dd1d950e64b9ccfd214a1061751fbd119ba5");
        assert_eq!(mac, "e982523cef34575bf7a75025d502b3d9");
        assert_eq!(sas, "707-527");
        assert_eq!(
            encode_hex(&msg_a),
            "4122e155a7db9981d5135e8ca002bbaff9b283f3afdb056d4d01c372269bf7f3af"
        );
        assert_eq!(
            encode_hex(&msg_b),
            "425719cb4d46ff34218f0e238e87524ad18aca71d2fd1a6137cf47e4b497591113"
        );
        assert_eq!(
            encode_hex(&key_a),
            "75b5fe3a56247ff2271805749ccfdc23d948e9d4978e7d4aefc0c7a35e56d96e"
        );
    }
}
