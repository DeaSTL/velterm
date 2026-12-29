//! Zero-trust SPAKE2 one-code / QR pairing over `velterm-peer`'s `/v1/pair/{room_hash}` room.
//!
//! Both peers prove knowledge of the pairing code via SPAKE2 (Ed25519 group), derive a shared
//! 256-bit key, and exchange AEAD-encrypted [`PairingBundle`] payloads pinning each other's
//! P-256 SPKI `NodeId`, direct endpoints, and shared `ClusterKey` (for E2EE Account Vault sync).

use anyhow::{Context, Result, bail};
use base64::Engine;
use futures_util::{SinkExt, StreamExt};
use std::time::Duration;
use tokio_tungstenite::tungstenite::Message as WsMsg;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::tungstenite::http::HeaderValue;
use velterm_core::mesh::{
    PairRoomMsg, PairingBundle, SpakePairState, open_pairing_bundle, pairing_room_hash,
    seal_pairing_bundle,
};

const ROLE_TAG_INITIATOR: &[u8] = b"velterm-pair-bundle-initiator-v1";
const ROLE_TAG_JOINER: &[u8] = b"velterm-pair-bundle-joiner-v1";

/// Runs a complete bilateral SPAKE2 pairing exchange over `relay_base_ws/v1/pair/{room_hash}`.
///
/// `is_initiator`: `true` for the host daemon (`velterm-hostd --pair`), `false` for the joining
/// desktop/iOS client (`:pair <code> <relay_ws_url>`).
/// Returns the verified peer's [`PairingBundle`].
pub async fn run_spake2_pairing(
    relay_base_ws: &str,
    bearer_token: Option<&str>,
    code: &str,
    is_initiator: bool,
    local_bundle: &PairingBundle,
    timeout: Duration,
) -> Result<PairingBundle> {
    let room = pairing_room_hash(code);
    let url = format!("{}/v1/pair/{room}", relay_base_ws.trim_end_matches('/'));
    let mut req = url.as_str().into_client_request()?;
    if let Some(tok) = bearer_token {
        req.headers_mut().insert(
            "Authorization",
            HeaderValue::from_str(&format!("Bearer {tok}"))?,
        );
    }

    let (mut ws, _) = tokio::time::timeout(timeout, tokio_tungstenite::connect_async(req))
        .await
        .context("timed out connecting to pairing room")?
        .with_context(|| format!("connect pairing room {url}"))?;

    // Wait for Ready from velterm-peer once both sides have entered the room
    let ready = tokio::time::timeout(timeout, async {
        while let Some(Ok(WsMsg::Text(t))) = ws.next().await {
            let msg: PairRoomMsg = serde_json::from_str(&t)?;
            match msg {
                PairRoomMsg::Ready { role } => return Ok(role),
                PairRoomMsg::Error { message } => bail!("pairing room error: {message}"),
                _ => {}
            }
        }
        bail!("pairing room closed before peer joined")
    })
    .await
    .context("timed out waiting for peer to join pairing room")??;

    // Use the server-assigned role if needed, or our explicit initiator/joiner flag
    let act_as_init = is_initiator || ready == "initiator";
    let (spake, our_msg) = if act_as_init {
        SpakePairState::start_initiator(code)
    } else {
        SpakePairState::start_joiner(code)
    };

    // Send round-1 SPAKE2 public point
    let msg_b64 = base64::engine::general_purpose::STANDARD.encode(&our_msg);
    ws.send(WsMsg::Text(
        serde_json::to_string(&PairRoomMsg::SpakeMsg { data_b64: msg_b64 })?.into(),
    ))
    .await?;

    // Receive peer's round-1 SPAKE2 point
    let peer_spake_bytes = tokio::time::timeout(timeout, async {
        while let Some(Ok(WsMsg::Text(t))) = ws.next().await {
            match serde_json::from_str::<PairRoomMsg>(&t)? {
                PairRoomMsg::SpakeMsg { data_b64 } => {
                    return Ok(base64::engine::general_purpose::STANDARD.decode(data_b64)?);
                }
                PairRoomMsg::Error { message } => bail!("pairing error: {message}"),
                _ => {}
            }
        }
        bail!("pairing room closed before SPAKE2 point")
    })
    .await
    .context("timed out waiting for SPAKE2 point")??;

    let shared_key = spake
        .finish(&peer_spake_bytes)
        .map_err(anyhow::Error::msg)?;

    let (our_tag, peer_tag) = if act_as_init {
        (ROLE_TAG_INITIATOR, ROLE_TAG_JOINER)
    } else {
        (ROLE_TAG_JOINER, ROLE_TAG_INITIATOR)
    };

    let sealed_ours =
        seal_pairing_bundle(&shared_key, our_tag, local_bundle).map_err(anyhow::Error::msg)?;
    let sealed_b64 = base64::engine::general_purpose::STANDARD.encode(&sealed_ours);
    ws.send(WsMsg::Text(
        serde_json::to_string(&PairRoomMsg::EncryptedBundle {
            data_b64: sealed_b64,
        })?
        .into(),
    ))
    .await?;

    let peer_sealed = tokio::time::timeout(timeout, async {
        while let Some(Ok(WsMsg::Text(t))) = ws.next().await {
            match serde_json::from_str::<PairRoomMsg>(&t)? {
                PairRoomMsg::EncryptedBundle { data_b64 } => {
                    return Ok(base64::engine::general_purpose::STANDARD.decode(data_b64)?);
                }
                PairRoomMsg::Error { message } => bail!("pairing error: {message}"),
                _ => {}
            }
        }
        bail!("pairing room closed before encrypted bundle")
    })
    .await
    .context("timed out waiting for encrypted pairing bundle")??;

    let peer_bundle =
        open_pairing_bundle(&shared_key, peer_tag, &peer_sealed).map_err(anyhow::Error::msg)?;

    let _ = ws
        .send(WsMsg::Text(serde_json::to_string(&PairRoomMsg::Done)?.into()))
        .await;
    let _ = ws.close(None).await;

    Ok(peer_bundle)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tls::DeviceIdentity;
    use velterm_core::mesh::{ClusterKey, PeerRole, generate_pairing_code};

    #[tokio::test]
    async fn spake2_pairing_exchanges_bundles_and_cluster_key_over_velterm_peer() {
        let (peer_addr, peer_handle) = velterm_peer::spawn_for_test(
            "127.0.0.1:0".parse().unwrap(),
            velterm_peer::PeerServerConfig::default(),
        )
        .await
        .unwrap();
        let relay_url = format!("ws://{peer_addr}");
        let code = generate_pairing_code();

        let dir = std::env::temp_dir().join(format!(
            "velterm-pair-e2e-{}",
            velterm_harness::next_id("p")
        ));
        let host_id = DeviceIdentity::load_or_generate(&dir.join("h"), "gpu-box").unwrap();
        let cli_id = DeviceIdentity::load_or_generate(&dir.join("c"), "macbook").unwrap();
        let ck = ClusterKey::generate();

        let host_bundle = PairingBundle {
            node_id: host_id.node_id,
            name: "gpu-box".to_owned(),
            role: PeerRole::Peer,
            addrs: vec!["192.168.1.50:7682".to_owned()],
            cluster_key_hex: Some(ck.to_hex()),
            relay_url: Some(relay_url.clone()),
            relay_token: None,
        };
        let cli_bundle = PairingBundle {
            node_id: cli_id.node_id,
            name: "macbook".to_owned(),
            role: PeerRole::Client,
            addrs: Vec::new(),
            cluster_key_hex: None,
            relay_url: None,
            relay_token: None,
        };

        let relay_h = relay_url.clone();
        let code_h = code.clone();
        let hb_clone = host_bundle.clone();
        let t_host = tokio::spawn(async move {
            run_spake2_pairing(&relay_h, None, &code_h, true, &hb_clone, Duration::from_secs(5))
                .await
        });

        tokio::time::sleep(Duration::from_millis(50)).await;
        let received_host = run_spake2_pairing(
            &relay_url,
            None,
            &code,
            false,
            &cli_bundle,
            Duration::from_secs(5),
        )
        .await
        .unwrap();
        let received_cli = t_host.await.unwrap().unwrap();

        assert_eq!(received_host.node_id, host_id.node_id);
        assert_eq!(received_host.cluster_key_hex.as_deref(), Some(ck.to_hex().as_str()));
        assert_eq!(received_host.addrs, vec!["192.168.1.50:7682".to_owned()]);
        assert_eq!(received_cli.node_id, cli_id.node_id);

        peer_handle.abort();
        let _ = std::fs::remove_dir_all(&dir);
    }
}
