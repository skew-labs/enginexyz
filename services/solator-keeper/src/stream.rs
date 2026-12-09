//! Real-time Solana WebSocket subscriber feeding `StateMirror` with sub-50ms reaction latency.
//!
//! Uses ONLY 4 lightweight subscriptions (compatible with free public & tier-0 Devnet/Mainnet WS):
//! 1. `slotSubscribe` (live slot for staleness & TriggerBook expiry checks)
//! 2. `programSubscribe` filtered by `DISC_MARKET` (all configured Markets in 1 subscription)
//! 3. `programSubscribe` filtered by `DISC_USER` (`User` + `UserPosExt` mutations)
//! 4. `programSubscribe` filtered by `DISC_TRIG_BOOK` (`TriggerBook` mutations)
//!
//! Enforces 15s Ping keepalive, 45s read-idle watchdog, exponential-backoff reconnect,
//! and triggers an immediate anti-entropy reconciliation after every reconnect.

use crate::layout::{
    parse_market, parse_trigger_book, parse_user_positions, Pubkey, DISC_MARKET, DISC_TRIG_BOOK,
    DISC_USER, TRIG_BOOK_SIZE,
};
use crate::mirror::StateMirror;
use crate::state::KeeperMetrics;
use crate::tx::decode_pubkey;
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::{
    collections::HashMap,
    sync::{atomic::Ordering, Arc},
    time::Duration,
};
use tokio::sync::{mpsc, Notify, RwLock};
use tokio_tungstenite::{connect_async, tungstenite::Message};
use tracing::{debug, info, warn};

const PING_INTERVAL: Duration = Duration::from_secs(15);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(45);

#[derive(Clone)]
pub struct MarketSubSpec {
    pub market: Pubkey,
    pub fallback_imr: u16,
    pub fallback_mmr: u16,
}

/// Derive a default `wss://` URL from an HTTP(S) Solana RPC URL when `SOLATOR_WS_URL` is unset.
pub fn derive_ws_url(http_url: &str) -> String {
    if let Some(rest) = http_url.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = http_url.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        http_url.to_string()
    }
}

#[derive(Clone, Copy)]
enum SubTarget {
    Slot,
    MarketsProgram,
    UsersProgram,
    TriggerBooksProgram,
}

#[allow(clippy::too_many_arguments)]
pub async fn run_ws_stream_loop(
    ws_url: String,
    program_id_b58: String,
    markets: Vec<MarketSubSpec>,
    mirror: Arc<RwLock<StateMirror>>,
    metrics: Arc<KeeperMetrics>,
    dirty_mkt_tx: mpsc::Sender<Pubkey>,
    hub_notify: Arc<Notify>,
    engine_notify: Arc<Notify>,
    reconcile_notify: Arc<Notify>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let market_specs: HashMap<Pubkey, (u16, u16)> = markets
        .into_iter()
        .map(|m| (m.market, (m.fallback_imr, m.fallback_mmr)))
        .collect();
    let mut backoff_secs: u64 = 1;

    loop {
        if *shutdown.borrow() {
            break;
        }

        let started = tokio::time::Instant::now();
        match connect_and_pump(
            &ws_url,
            &program_id_b58,
            &market_specs,
            &mirror,
            &metrics,
            &dirty_mkt_tx,
            &hub_notify,
            &engine_notify,
            &reconcile_notify,
            &mut shutdown,
        )
        .await
        {
            Ok(()) => break,
            Err(e) => {
                metrics.ws_connected.store(false, Ordering::Relaxed);
                metrics.ws_reconnects.fetch_add(1, Ordering::Relaxed);
                warn!(url = %ws_url, err = %e, retry_secs = backoff_secs, "WS stream disconnected");
            }
        }

        if started.elapsed() > Duration::from_secs(30) {
            backoff_secs = 1;
        }
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(backoff_secs)) => {}
        }
        backoff_secs = (backoff_secs * 2).min(30);
    }
}

#[allow(clippy::too_many_arguments)]
async fn connect_and_pump(
    ws_url: &str,
    program_id_b58: &str,
    market_specs: &HashMap<Pubkey, (u16, u16)>,
    mirror: &Arc<RwLock<StateMirror>>,
    metrics: &Arc<KeeperMetrics>,
    dirty_mkt_tx: &mpsc::Sender<Pubkey>,
    hub_notify: &Arc<Notify>,
    engine_notify: &Arc<Notify>,
    reconcile_notify: &Arc<Notify>,
    shutdown: &mut tokio::sync::watch::Receiver<bool>,
) -> Result<(), String> {
    let (ws_stream, _) = tokio::time::timeout(Duration::from_secs(10), connect_async(ws_url))
        .await
        .map_err(|_| "WS connect timeout".to_string())?
        .map_err(|e| format!("WS connect failed: {e}"))?;

    let (mut write, mut read) = ws_stream.split();
    metrics.ws_connected.store(true, Ordering::Relaxed);
    info!(url = %ws_url, markets = market_specs.len(), subs = 4, "WS stream connected");

    let mut pending_reqs: HashMap<u64, SubTarget> = HashMap::new();
    let mut active_subs: HashMap<u64, SubTarget> = HashMap::new();

    // 1. slotSubscribe
    pending_reqs.insert(1, SubTarget::Slot);
    write
        .send(Message::Text(
            json!({"jsonrpc":"2.0","id":1,"method":"slotSubscribe"}).to_string(),
        ))
        .await
        .map_err(|e| format!("slotSubscribe send: {e}"))?;

    // 2. programSubscribe for all Markets (1 sub covers all 43+ markets!)
    let mkt_disc_b58 = bs58::encode(&DISC_MARKET.to_le_bytes()).into_string();
    pending_reqs.insert(2, SubTarget::MarketsProgram);
    write
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 2,
                "method": "programSubscribe",
                "params": [
                    program_id_b58,
                    {
                        "encoding": "base64",
                        "commitment": "confirmed",
                        "filters": [
                            { "memcmp": { "offset": 0, "bytes": mkt_disc_b58 } }
                        ]
                    }
                ]
            })
            .to_string(),
        ))
        .await
        .map_err(|e| format!("programSubscribe(Market) send: {e}"))?;

    // 3. programSubscribe for User accounts
    let user_disc_b64 = base64::engine::general_purpose::STANDARD.encode(DISC_USER.to_le_bytes());
    pending_reqs.insert(3, SubTarget::UsersProgram);
    write
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 3,
                "method": "programSubscribe",
                "params": [
                    program_id_b58,
                    {
                        "encoding": "base64",
                        "commitment": "confirmed",
                        "filters": [
                            { "memcmp": { "offset": 0, "bytes": user_disc_b64, "encoding": "base64" } }
                        ]
                    }
                ]
            })
            .to_string(),
        ))
        .await
        .map_err(|e| format!("programSubscribe(User) send: {e}"))?;

    // 4. programSubscribe for TriggerBook accounts
    let tb_disc_b58 = bs58::encode(&DISC_TRIG_BOOK.to_le_bytes()).into_string();
    pending_reqs.insert(4, SubTarget::TriggerBooksProgram);
    write
        .send(Message::Text(
            json!({
                "jsonrpc": "2.0",
                "id": 4,
                "method": "programSubscribe",
                "params": [
                    program_id_b58,
                    {
                        "encoding": "base64",
                        "commitment": "confirmed",
                        "filters": [
                            { "dataSize": TRIG_BOOK_SIZE },
                            { "memcmp": { "offset": 0, "bytes": tb_disc_b58 } }
                        ]
                    }
                ]
            })
            .to_string(),
        ))
        .await
        .map_err(|e| format!("programSubscribe(TriggerBook) send: {e}"))?;

    // Trigger immediate anti-entropy snapshot sync right after subscribing
    reconcile_notify.notify_one();

    let mut ping_iv = tokio::time::interval(PING_INTERVAL);
    let mut idle_deadline = tokio::time::Instant::now() + READ_IDLE_TIMEOUT;

    loop {
        tokio::select! {
            _ = shutdown.changed() => {
                let _ = write.send(Message::Close(None)).await;
                metrics.ws_connected.store(false, Ordering::Relaxed);
                return Ok(());
            }
            _ = ping_iv.tick() => {
                write
                    .send(Message::Ping(vec![1, 2, 3, 4]))
                    .await
                    .map_err(|e| format!("WS ping send: {e}"))?;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                return Err("WS read idle timeout (45s with no messages)".to_string());
            }
            maybe_msg = read.next() => {
                idle_deadline = tokio::time::Instant::now() + READ_IDLE_TIMEOUT;
                let msg = match maybe_msg {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(format!("WS read error: {e}")),
                    None => return Err("WS stream closed by peer".to_string()),
                };
                match msg {
                    Message::Ping(payload) => {
                        let _ = write.send(Message::Pong(payload)).await;
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => return Err("WS close frame received".to_string()),
                    Message::Text(txt) => {
                        handle_ws_text(
                            &txt,
                            market_specs,
                            &mut pending_reqs,
                            &mut active_subs,
                            mirror,
                            metrics,
                            dirty_mkt_tx,
                            hub_notify,
                            engine_notify,
                        )
                        .await;
                    }
                    _ => {}
                }
            }
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn handle_ws_text(
    txt: &str,
    market_specs: &HashMap<Pubkey, (u16, u16)>,
    pending_reqs: &mut HashMap<u64, SubTarget>,
    active_subs: &mut HashMap<u64, SubTarget>,
    mirror: &Arc<RwLock<StateMirror>>,
    metrics: &Arc<KeeperMetrics>,
    dirty_mkt_tx: &mpsc::Sender<Pubkey>,
    hub_notify: &Arc<Notify>,
    engine_notify: &Arc<Notify>,
) {
    let Ok(v) = serde_json::from_str::<Value>(txt) else {
        return;
    };

    if let (Some(id), Some(sub_id)) = (
        v.get("id").and_then(|x| x.as_u64()),
        v.get("result").and_then(|x| x.as_u64()),
    ) {
        if let Some(target) = pending_reqs.remove(&id) {
            active_subs.insert(sub_id, target);
        }
        return;
    }

    let Some(sub_id) = v.pointer("/params/subscription").and_then(|x| x.as_u64()) else {
        return;
    };
    let Some(&target) = active_subs.get(&sub_id) else {
        return;
    };
    metrics.ws_events.fetch_add(1, Ordering::Relaxed);

    match target {
        SubTarget::Slot => {
            if let Some(slot) = v.pointer("/params/result/slot").and_then(|x| x.as_u64()) {
                metrics.current_slot.store(slot, Ordering::Relaxed);
            }
        }
        SubTarget::MarketsProgram => {
            let Some(pk_str) = v.pointer("/params/result/value/pubkey").and_then(|x| x.as_str())
            else {
                return;
            };
            let Ok(pk) = decode_pubkey(pk_str) else {
                return;
            };
            let Some(&(fb_imr, fb_mmr)) = market_specs.get(&pk) else {
                return;
            };
            let Some(b64) = v
                .pointer("/params/result/value/account/data/0")
                .and_then(|x| x.as_str())
            else {
                return;
            };
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                return;
            };
            if let Some(snap) = parse_market(pk, &raw, fb_imr, fb_mmr) {
                let changed = mirror.write().await.upsert_market(snap);
                if changed {
                    let _ = dirty_mkt_tx.try_send(pk);
                    hub_notify.notify_one();
                    engine_notify.notify_one();
                }
            }
        }
        SubTarget::UsersProgram => {
            let Some(pk_str) = v.pointer("/params/result/value/pubkey").and_then(|x| x.as_str())
            else {
                return;
            };
            let Ok(pk) = decode_pubkey(pk_str) else {
                return;
            };
            let Some(b64) = v
                .pointer("/params/result/value/account/data/0")
                .and_then(|x| x.as_str())
            else {
                mirror.write().await.remove_user(&pk);
                return;
            };
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                return;
            };
            if let Some(user) = parse_user_positions(pk, &raw) {
                mirror.write().await.upsert_user(user);
                engine_notify.notify_one();
                debug!(user = %pk_str, "WS user mirror updated");
            }
        }
        SubTarget::TriggerBooksProgram => {
            let Some(pk_str) = v.pointer("/params/result/value/pubkey").and_then(|x| x.as_str())
            else {
                return;
            };
            let Ok(pk) = decode_pubkey(pk_str) else {
                return;
            };
            let Some(b64) = v
                .pointer("/params/result/value/account/data/0")
                .and_then(|x| x.as_str())
            else {
                return;
            };
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                return;
            };
            if let Some(tb) = parse_trigger_book(pk, &raw) {
                mirror.write().await.upsert_trigger_book(tb);
                engine_notify.notify_one();
                debug!(tb = %pk_str, "WS trigger book mirror updated");
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn derives_ws_url_cleanly() {
        assert_eq!(
            derive_ws_url("https://api.devnet.solana.com"),
            "wss://api.devnet.solana.com"
        );
        assert_eq!(
            derive_ws_url("http://127.0.0.1:8899"),
            "ws://127.0.0.1:8899"
        );
    }
}
