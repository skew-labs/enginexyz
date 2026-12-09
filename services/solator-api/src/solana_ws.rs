//! Zero-Cost Devnet Real-Time WebSocket Mirror (`programSubscribe` x 2).
//!
//! Opens a single WebSocket connection to free Devnet RPC (`wss://api.devnet.solana.com`
//! or any comma-separated `SOLATOR_DEVNET_WS_URLS` failover list) with ONLY 2 subscriptions:
//!   1. `programSubscribe(PROGRAM_ID, dataSize=68736, memcmp(0, DISC_GRID_BOOK))` -> instant L2 book push
//!   2. `programSubscribe(PROGRAM_ID, memcmp(0, DISC_MARKET))`                   -> instant Market ctx push
//!
//! When connected & receiving live events, `solana_sync.rs` automatically steps down its
//! `getMultipleAccounts` loops from 450ms/1800ms polling to 15s/10s anti-entropy checks,
//! slashing Devnet RPC 429 load while delivering sub-slot orderbook push latency at $0 extra cost.
//! If the WS ever disconnects or goes silent (>25s), polling seamlessly resumes at full speed.

use crate::decoder::{
    decode_grid_orders, decode_market, DISC_MARKET, GRID_ORDERS_LEN, GRID_ORDERS_OFFSET,
};
use crate::solana_sync::{apply_decoded_market_ctx, apply_gridbook_orders, load_grid_books_map};
use crate::state::{EngineState, SOLATOR_PROGRAM_ID};
use crate::types::{now_ms, WsPushEvent};
use base64::Engine as _;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::time::{Duration, Instant};
use tokio_tungstenite::{connect_async, tungstenite::Message};

const DISC_GRID_BOOK: u64 = 0x5045525047524944; // "PERPGRID"
const GRID_BOOK_SIZE: usize = GRID_ORDERS_OFFSET + GRID_ORDERS_LEN; // 68,736 B
const DEFAULT_DEVNET_WS: &str = "wss://api.devnet.solana.com";
const PING_INTERVAL: Duration = Duration::from_secs(15);
const READ_IDLE_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Clone, Copy, PartialEq, Eq)]
enum SubKind {
    GridBook,
    Market,
}

fn parse_ws_urls() -> Vec<String> {
    let raw = std::env::var("SOLATOR_DEVNET_WS_URLS")
        .or_else(|_| std::env::var("SOLATOR_DEVNET_WS_URL"))
        .unwrap_or_else(|_| DEFAULT_DEVNET_WS.to_string());
    let urls: Vec<String> = raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| s.starts_with("ws://") || s.starts_with("wss://"))
        .collect();
    if urls.is_empty() {
        vec![DEFAULT_DEVNET_WS.to_string()]
    } else {
        urls
    }
}

pub fn spawn_devnet_ws_mirror(st: Arc<EngineState>) {
    let enabled = match std::env::var("SOLATOR_DEVNET_WS_ENABLED").ok().as_deref() {
        Some("0") | Some("false") | Some("FALSE") | Some("no") => false,
        _ => true,
    };
    if !enabled {
        eprintln!("[solator-ws-mirror] disabled via SOLATOR_DEVNET_WS_ENABLED=0");
        return;
    }

    tokio::spawn(async move {
        // Wait briefly for initial catalog load before subscribing
        for _ in 0..30 {
            if st.phx_catalog_ready.load(Ordering::Relaxed) {
                break;
            }
            tokio::time::sleep(Duration::from_millis(200)).await;
        }

        let urls = parse_ws_urls();
        let commitment = std::env::var("SOLATOR_DEVNET_WS_COMMITMENT")
            .unwrap_or_else(|_| "processed".to_string());
        let mut idx: usize = 0;
        let mut backoff_secs: u64 = 1;

        loop {
            let url = &urls[idx % urls.len()];
            let started = Instant::now();
            match pump_once(&st, url, &commitment).await {
                Ok(()) => {}
                Err(e) => {
                    st.devnet_ws_connected.store(false, Ordering::Relaxed);
                    eprintln!(
                        "[solator-ws-mirror] disconnected ({}): {} — retrying in {}s",
                        url, e, backoff_secs
                    );
                }
            }
            // If connection stayed healthy > 30s, reset backoff; otherwise rotate failover URL
            if started.elapsed() > Duration::from_secs(30) {
                backoff_secs = 1;
            } else {
                idx = idx.wrapping_add(1);
                backoff_secs = (backoff_secs * 2).min(30);
            }
            tokio::time::sleep(Duration::from_secs(backoff_secs)).await;
        }
    });
}

async fn build_gb_pk_to_coin(st: &EngineState) -> HashMap<String, String> {
    let mut rev = HashMap::new();
    let grid_map = load_grid_books_map();
    let universe = st.universe.read().await;
    for m in universe.iter() {
        if let Some(gb_pk) = grid_map.get(&m.name.to_uppercase()) {
            rev.insert(gb_pk.clone(), m.name.clone());
        }
    }
    for (coin_up, gb_pk) in grid_map {
        rev.entry(gb_pk).or_insert(coin_up);
    }
    rev
}

async fn pump_once(st: &EngineState, ws_url: &str, commitment: &str) -> Result<(), String> {
    let (ws_stream, _) = tokio::time::timeout(Duration::from_secs(10), connect_async(ws_url))
        .await
        .map_err(|_| "connect timeout".to_string())?
        .map_err(|e| format!("connect failed: {e}"))?;

    let (mut write, mut read) = ws_stream.split();
    let gb_disc_b58 = bs58::encode(&DISC_GRID_BOOK.to_le_bytes()).into_string();
    let mkt_disc_b58 = bs58::encode(&DISC_MARKET.to_le_bytes()).into_string();

    // Subscription 1: All GridBooks (68,736 B, DISC_GRID_BOOK @ 0)
    let sub_gb = json!({
        "jsonrpc": "2.0",
        "id": 1,
        "method": "programSubscribe",
        "params": [
            SOLATOR_PROGRAM_ID,
            {
                "encoding": "base64",
                "commitment": commitment,
                "filters": [
                    { "dataSize": GRID_BOOK_SIZE },
                    { "memcmp": { "offset": 0, "bytes": gb_disc_b58 } }
                ]
            }
        ]
    });
    write
        .send(Message::Text(sub_gb.to_string()))
        .await
        .map_err(|e| format!("send sub_gb: {e}"))?;

    // Subscription 2: All Markets (DISC_MARKET @ 0)
    let sub_mkt = json!({
        "jsonrpc": "2.0",
        "id": 2,
        "method": "programSubscribe",
        "params": [
            SOLATOR_PROGRAM_ID,
            {
                "encoding": "base64",
                "commitment": commitment,
                "filters": [
                    { "memcmp": { "offset": 0, "bytes": mkt_disc_b58 } }
                ]
            }
        ]
    });
    write
        .send(Message::Text(sub_mkt.to_string()))
        .await
        .map_err(|e| format!("send sub_mkt: {e}"))?;

    st.devnet_ws_connected.store(true, Ordering::Relaxed);
    eprintln!(
        "[solator-ws-mirror] connected to {} (2 programSubscribe filters, commitment={})",
        ws_url, commitment
    );

    let mut sub_map: HashMap<u64, SubKind> = HashMap::with_capacity(4);
    let mut gb_to_coin = build_gb_pk_to_coin(st).await;
    let mut last_gb_reload = Instant::now();
    let mut ping_iv = tokio::time::interval(PING_INTERVAL);
    let mut idle_deadline = Instant::now() + READ_IDLE_TIMEOUT;

    loop {
        if last_gb_reload.elapsed() > Duration::from_secs(60) {
            gb_to_coin = build_gb_pk_to_coin(st).await;
            last_gb_reload = Instant::now();
        }

        tokio::select! {
            _ = ping_iv.tick() => {
                write
                    .send(Message::Ping(vec![1, 2, 3, 4]))
                    .await
                    .map_err(|e| format!("ping send: {e}"))?;
            }
            _ = tokio::time::sleep_until(idle_deadline) => {
                return Err("idle timeout (60s without WS frames)".to_string());
            }
            maybe = read.next() => {
                idle_deadline = Instant::now() + READ_IDLE_TIMEOUT;
                let msg = match maybe {
                    Some(Ok(m)) => m,
                    Some(Err(e)) => return Err(format!("read error: {e}")),
                    None => return Err("stream closed by peer".to_string()),
                };
                match msg {
                    Message::Ping(p) => {
                        let _ = write.send(Message::Pong(p)).await;
                    }
                    Message::Pong(_) => {}
                    Message::Close(_) => return Err("close frame received".to_string()),
                    Message::Text(txt) => {
                        handle_ws_frame(st, &txt, &mut sub_map, &gb_to_coin);
                    }
                    _ => {}
                }
            }
        }
    }
}

fn handle_ws_frame(
    st: &EngineState,
    txt: &str,
    sub_map: &mut HashMap<u64, SubKind>,
    gb_to_coin: &HashMap<String, String>,
) {
    let Ok(v) = serde_json::from_str::<Value>(txt) else {
        return;
    };

    // Subscription confirmation ACK
    if let (Some(id), Some(sub_id)) = (
        v.get("id").and_then(|x| x.as_u64()),
        v.get("result").and_then(|x| x.as_u64()),
    ) {
        match id {
            1 => {
                sub_map.insert(sub_id, SubKind::GridBook);
            }
            2 => {
                sub_map.insert(sub_id, SubKind::Market);
            }
            _ => {}
        }
        return;
    }

    let Some(sub_id) = v.pointer("/params/subscription").and_then(|x| x.as_u64()) else {
        return;
    };
    let Some(&kind) = sub_map.get(&sub_id) else {
        return;
    };

    if let Some(slot) = v.pointer("/params/result/context/slot").and_then(|x| x.as_u64()) {
        if slot > st.current_slot.load(Ordering::Relaxed) {
            st.current_slot.store(slot, Ordering::Relaxed);
        }
    }

    let Some(pubkey) = v
        .pointer("/params/result/value/pubkey")
        .and_then(|x| x.as_str())
    else {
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

    st.devnet_ws_events.fetch_add(1, Ordering::Relaxed);
    st.devnet_ws_last_event_ms
        .store(now_ms(), Ordering::Relaxed);

    match kind {
        SubKind::GridBook => {
            if raw.len() < GRID_BOOK_SIZE {
                return;
            }
            let Some(coin_up) = gb_to_coin.get(pubkey) else {
                return;
            };
            let meta_opt = st
                .coin_meta
                .get(coin_up)
                .map(|m| m.value().clone())
                .or_else(|| {
                    st.alias_map
                        .get(coin_up)
                        .and_then(|c| st.coin_meta.get(c.value()).map(|m| m.value().clone()))
                });
            let Some(meta) = meta_opt else {
                return;
            };
            let orders = decode_grid_orders(&raw[GRID_ORDERS_OFFSET..GRID_BOOK_SIZE]);
            apply_gridbook_orders(st, &meta, orders);
        }
        SubKind::Market => {
            st.devnet_raw_b64.insert(pubkey.to_string(), b64.to_string());
            let Some(coin) = st.market_pk_to_coin.get(pubkey).map(|c| c.value().clone()) else {
                return;
            };
            let Some(meta) = st.coin_meta.get(&coin).map(|m| m.value().clone()) else {
                return;
            };
            if let Some(dm) = decode_market(&raw) {
                if apply_decoded_market_ctx(st, &meta, &dm) {
                    let _ = st.tx_events.send(WsPushEvent::AllMids(st.all_mids_map()));
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gridbook_size_matches_onchain_layout() {
        assert_eq!(GRID_BOOK_SIZE, 68_736);
        assert_eq!(
            bs58::encode(&DISC_GRID_BOOK.to_le_bytes()).into_string().len(),
            11
        );
    }
}
