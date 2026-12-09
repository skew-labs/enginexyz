use crate::candle_engine::{get_candle_snapshot, get_candle_snapshot_mode};
use crate::phoenix_sync::{fetch_phoenix_book_once, fetch_phoenix_trades_once};
use crate::solana_sync::fetch_devnet_clearinghouse_state;
use crate::state::EngineState;
use crate::types::{
    interval_to_secs, now_ms, secs_to_interval, ExchangeRequest, InfoRequest,
    WsClientMsg, WsPushEvent, WsSub,
};
use axum::extract::ws::{Message, WebSocket, WebSocketUpgrade};
use axum::extract::State;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use axum::Json;
use futures_util::{SinkExt, StreamExt};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{interval, Duration};

const MAX_WS_CLIENTS: usize = 2000;
const MAX_SUBS_PER_CLIENT: usize = 64;

fn is_valid_pubkey(s: &str) -> bool {
    if !(32..=44).contains(&s.len()) {
        return false;
    }
    bs58::decode(s).into_vec().map(|b| b.len() == 32).unwrap_or(false)
}

pub async fn health(State(st): State<Arc<EngineState>>) -> impl IntoResponse {
    let markets = st.universe.read().await.len();
    let books = st.books.len();
    let slot = st.current_slot.load(Ordering::Relaxed);
    let ws_clients = st.ws_clients.load(Ordering::Relaxed);
    let devnet_ws_connected = st.devnet_ws_connected.load(Ordering::Relaxed);
    let devnet_ws_events = st.devnet_ws_events.load(Ordering::Relaxed);
    let devnet_ws_last = st.devnet_ws_last_event_ms.load(Ordering::Relaxed);
    let devnet_ws_age_ms = if devnet_ws_last > 0 {
        now_ms().saturating_sub(devnet_ws_last)
    } else {
        0
    };
    let uptime_sec = (now_ms().saturating_sub(st.started_ms)) / 1000;
    Json(json!({
        "ok": true,
        "service": "solator-api",
        "engine": "rust-zero-copy-core",
        "markets": markets,
        "books": books,
        "slot": slot,
        "wsClients": ws_clients,
        "devnetWsConnected": devnet_ws_connected,
        "devnetWsEvents": devnet_ws_events,
        "devnetWsAgeMs": devnet_ws_age_ms,
        "uptimeSec": uptime_sec,
    }))
}

pub async fn oracle_status(State(st): State<Arc<EngineState>>) -> impl IntoResponse {
    Json(st.oracle.status_json())
}

pub async fn info_handler(
    State(st): State<Arc<EngineState>>,
    Json(req): Json<InfoRequest>,
) -> (StatusCode, Json<Value>) {
    match req.req_type.as_str() {
        "devnetSlim" => {
            let q = req.coin.as_deref().unwrap_or("").trim();
            let q_up = q.to_uppercase().replace("-USDC", "");
            let universe = st.universe.read().await;
            let meta = universe.iter().find(|m| {
                m.market_pubkey == q
                    || m.name.eq_ignore_ascii_case(&q_up)
                    || m.symbol.eq_ignore_ascii_case(q)
            });
            if let Some(m) = meta {
                let mut accs = serde_json::Map::new();
                if let Some(v) = st.devnet_raw_b64.get(&m.market_pubkey) {
                    accs.insert(m.market_pubkey.clone(), json!(v.value()));
                }
                if let Some(ref fb) = m.fast_pubkey {
                    if let Some(v) = st.devnet_raw_b64.get(fb) {
                        accs.insert(fb.clone(), json!(v.value()));
                    }
                }
                let slot = st.current_slot.load(Ordering::Relaxed);
                return (
                    StatusCode::OK,
                    Json(json!({
                        "slot": slot,
                        "at": now_ms(),
                        "live": !accs.is_empty(),
                        "slim": true,
                        "accounts": accs,
                    })),
                );
            }
            return (StatusCode::NOT_FOUND, Json(json!({ "error": "unknown market" })));
        }
        "meta" => {
            let universe = st.universe.read().await.clone();
            (StatusCode::OK, Json(json!({ "universe": universe })))
        }
        "metaAndAssetCtxs" => {
            let universe = st.universe.read().await.clone();
            let mut ctxs = Vec::with_capacity(universe.len());
            for m in &universe {
                if let Some(ctx) = st.asset_ctxs.get(&m.name) {
                    ctxs.push(serde_json::to_value(ctx.value()).unwrap_or(Value::Null));
                } else {
                    ctxs.push(json!({
                        "funding": "0",
                        "openInterest": "0",
                        "prevDayPx": "0",
                        "dayNtlVlm": "0",
                        "oraclePx": "0",
                        "markPx": "0",
                        "midPx": null,
                    }));
                }
            }
            (
                StatusCode::OK,
                Json(json!([{ "universe": universe }, ctxs])),
            )
        }
        "allMids" => (StatusCode::OK, Json(json!(st.all_mids_map()))),
        "oracleStatus" => (StatusCode::OK, Json(st.oracle.status_json())),
        "activeAssetCtx" => {
            let coin = st.resolve_coin(req.coin.as_deref().unwrap_or(""));
            if let Some(ctx) = st.asset_ctxs.get(&coin) {
                (StatusCode::OK, Json(json!({ "coin": coin, "ctx": ctx.value() })))
            } else {
                (StatusCode::NOT_FOUND, Json(json!({ "error": "unknown_coin", "coin": coin })))
            }
        }
        "l2Book" => {
            let coin = st.resolve_coin(req.coin.as_deref().unwrap_or(""));
            let is_phx = st
                .coin_meta
                .get(&coin)
                .map(|m| m.exec_venue == "phoenix")
                .unwrap_or(false);
            let cached_opt = st.books.get(&coin).map(|b| b.value().clone());
            let book_opt = if is_phx {
                match cached_opt {
                    Some(b) => {
                        if now_ms().saturating_sub(b.time) > 2500 {
                            let st_bg = Arc::clone(&st);
                            let coin_bg = coin.clone();
                            tokio::spawn(async move {
                                let _ = fetch_phoenix_book_once(&st_bg, &coin_bg).await;
                            });
                        }
                        Some(b)
                    }
                    None => fetch_phoenix_book_once(&st, &coin).await,
                }
            } else {
                cached_opt
            };
            match book_opt {
                Some(b) => (
                    StatusCode::OK,
                    Json(json!(EngineState::apply_l2_sig_figs(&b, req.n_sig_figs))),
                ),
                None => (
                    StatusCode::OK,
                    Json(json!({ "coin": coin, "time": now_ms(), "levels": [[], []] })),
                ),
            }
        }
        "recentTrades" => {
            let coin = st.resolve_coin(req.coin.as_deref().unwrap_or(""));
            let list = if let Some(q) = st.trades.get(&coin) {
                if !q.is_empty() {
                    q.iter().cloned().collect()
                } else if st
                    .coin_meta
                    .get(&coin)
                    .map(|m| m.exec_venue == "phoenix")
                    .unwrap_or(false)
                {
                    fetch_phoenix_trades_once(&st, &coin).await
                } else {
                    Vec::new()
                }
            } else if st
                .coin_meta
                .get(&coin)
                .map(|m| m.exec_venue == "phoenix")
                .unwrap_or(false)
            {
                fetch_phoenix_trades_once(&st, &coin).await
            } else {
                Vec::new()
            };
            (StatusCode::OK, Json(json!(list)))
        }
        "candleSnapshot" => {
            let Some(sub) = req.req else {
                return (StatusCode::BAD_REQUEST, Json(json!({ "error": "missing_req" })));
            };
            let coin = st.resolve_coin(sub.get("coin").and_then(|v| v.as_str()).unwrap_or(""));
            let iv_secs = interval_to_secs(sub.get("interval").and_then(|v| v.as_str()).unwrap_or("5m"));
            let start_ms = sub.get("startTime").and_then(|v| v.as_u64());
            let end_ms = sub.get("endTime").and_then(|v| v.as_u64());
            let price_type = sub.get("priceType").and_then(|v| v.as_str());
            let bars = get_candle_snapshot_mode(&st, &coin, iv_secs, start_ms, end_ms, price_type).await;
            (StatusCode::OK, Json(json!(bars)))
        }
        "leaderboard" => {
            let w = match req.window.as_deref().unwrap_or("30d").to_lowercase().as_str() {
                "24h" => "24h",
                "7d" => "7d",
                "all" => "all",
                _ => "30d",
            };
            if let Some(cached) = st.leaderboard_cache.get(w) {
                (StatusCode::OK, Json(cached.value().clone()))
            } else {
                (
                    StatusCode::OK,
                    Json(json!({ "window": w, "asOf": now_ms() / 1000, "total": 0, "rows": [] })),
                )
            }
        }
        "points" => {
            let guard = st.points_cache.read().await;
            if let Some(ref p) = *guard {
                let mut out = p.clone();
                if let Some(ref user) = req.user {
                    let u = user.trim();
                    if !u.is_empty() {
                        if let Some(top) = p.get("top").and_then(|v| v.as_array()) {
                            if let Some(me) = top.iter().find(|r| r.get("user").and_then(|x| x.as_str()) == Some(u)) {
                                if let Some(obj) = out.as_object_mut() {
                                    obj.insert("me".into(), me.clone());
                                }
                            }
                        }
                    }
                }
                (StatusCode::OK, Json(out))
            } else {
                (StatusCode::OK, Json(json!({ "asOf": now_ms() / 1000, "totals": null, "top": [] })))
            }
        }
        "clearinghouseState" | "openOrders" | "frontendOpenOrders" | "userFills" | "userFunding" | "webData2" => {
            let user = req.user.as_deref().unwrap_or("").trim();
            if user.is_empty() {
                let empty = match req.req_type.as_str() {
                    "openOrders" | "frontendOpenOrders" | "userFills" | "userFunding" => json!([]),
                    "webData2" => {
                        let universe = st.universe.read().await.clone();
                        json!({ "clearinghouseState": null, "openOrders": [], "meta": { "universe": universe } })
                    }
                    _ => json!({ "assetPositions": [], "marginSummary": { "accountValue": "0", "totalNtlPos": "0", "totalRawUsd": "0", "totalMarginUsed": "0" }, "withdrawable": "0" }),
                };
                return (StatusCode::OK, Json(empty));
            }
            if !is_valid_pubkey(user) {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "error": "invalid_user_pubkey" })),
                );
            }
            let dev_state = fetch_devnet_clearinghouse_state(&st, user).await;
            let phx_url = format!("{}/api/phoenix/account?authority={}", st.ui_origin, user);
            let phx = match st.http.get(&phx_url).send().await {
                Ok(r) if r.status().is_success() => r.json::<Value>().await.unwrap_or(Value::Null),
                _ => Value::Null,
            };
            let out = match req.req_type.as_str() {
                "openOrders" | "frontendOpenOrders" => phx.get("orders").cloned().unwrap_or_else(|| json!([])),
                "userFills" => phx.get("trades").cloned().unwrap_or_else(|| json!([])),
                "userFunding" => phx.get("funding").cloned().unwrap_or_else(|| json!([])),
                "webData2" => {
                    let universe = st.universe.read().await.clone();
                    json!({ "clearinghouseState": dev_state, "phoenix": phx, "meta": { "universe": universe } })
                }
                _ => {
                    if phx.is_object() && !phx.get("positions").and_then(|v| v.as_array()).map(|a| a.is_empty()).unwrap_or(true) {
                        json!({ "devnet": dev_state, "phoenix": phx })
                    } else {
                        dev_state
                    }
                }
            };
            (StatusCode::OK, Json(out))
        }
        other => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "error": "unsupported_info_type", "type": other })),
        ),
    }
}

pub async fn exchange_handler(
    State(st): State<Arc<EngineState>>,
    Json(req): Json<ExchangeRequest>,
) -> (StatusCode, Json<Value>) {
    let action_type = req
        .action
        .get("type")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    match action_type {
        "sendTx" => {
            let tx_b64 = req.action.get("tx").and_then(|v| v.as_str()).unwrap_or("");
            if tx_b64.is_empty() {
                return (
                    StatusCode::BAD_REQUEST,
                    Json(json!({ "status": "err", "response": "missing_tx" })),
                );
            }
            let rpc_body = json!({
                "jsonrpc": "2.0",
                "id": req.nonce.unwrap_or(1),
                "method": "sendTransaction",
                "params": [tx_b64, { "encoding": "base64", "skipPreflight": true }]
            });
            match st.http.post(&st.tx_relay).json(&rpc_body).send().await {
                Ok(r) => {
                    let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
                    if let Some(sig) = body.get("result") {
                        (
                            StatusCode::OK,
                            Json(json!({ "status": "ok", "response": { "type": "sendTx", "data": { "signature": sig } } })),
                        )
                    } else {
                        (StatusCode::BAD_REQUEST, Json(json!({ "status": "err", "response": body })))
                    }
                }
                Err(e) => (
                    StatusCode::BAD_GATEWAY,
                    Json(json!({ "status": "err", "response": e.to_string() })),
                ),
            }
        }
        "phoenixOrder" | "order" | "cancel" | "updateLeverage" => {
            let payload = req.action.get("payload").cloned().unwrap_or_else(|| req.action.clone());
            let url = format!("{}/api/phoenix/order", st.ui_origin);
            match st.http.post(&url).json(&payload).send().await {
                Ok(r) => {
                    let status = r.status();
                    let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
                    if status.is_success() {
                        (
                            StatusCode::OK,
                            Json(json!({ "status": "ok", "response": { "type": action_type, "data": body } })),
                        )
                    } else {
                        (StatusCode::BAD_REQUEST, Json(json!({ "status": "err", "response": body })))
                    }
                }
                Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "status": "err", "response": e.to_string() }))),
            }
        }
        "phoenixSend" => {
            let url = format!("{}/api/phoenix/send", st.ui_origin);
            match st.http.post(&url).json(&req.action).send().await {
                Ok(r) => {
                    let status = r.status();
                    let body = r.json::<Value>().await.unwrap_or_else(|_| json!({}));
                    if status.is_success() {
                        (
                            StatusCode::OK,
                            Json(json!({ "status": "ok", "response": { "type": "phoenixSend", "data": body } })),
                        )
                    } else {
                        (StatusCode::BAD_REQUEST, Json(json!({ "status": "err", "response": body })))
                    }
                }
                Err(e) => (StatusCode::BAD_GATEWAY, Json(json!({ "status": "err", "response": e.to_string() }))),
            }
        }
        other => (
            StatusCode::BAD_REQUEST,
            Json(json!({ "status": "err", "response": format!("unsupported_action: {}", other) })),
        ),
    }
}

pub async fn ws_handler(
    ws: WebSocketUpgrade,
    State(st): State<Arc<EngineState>>,
) -> impl IntoResponse {
    if st.ws_clients.load(Ordering::Relaxed) >= MAX_WS_CLIENTS {
        return StatusCode::SERVICE_UNAVAILABLE.into_response();
    }
    ws.on_upgrade(move |socket| handle_ws_connection(socket, st))
}

async fn handle_ws_connection(socket: WebSocket, st: Arc<EngineState>) {
    st.ws_clients.fetch_add(1, Ordering::Relaxed);
    let (mut ws_tx, mut ws_rx) = socket.split();
    let (out_tx, mut out_rx) = mpsc::channel::<String>(256);

    let writer = tokio::spawn(async move {
        let mut ping_iv = interval(Duration::from_secs(25));
        ping_iv.tick().await;
        loop {
            tokio::select! {
                Some(txt) = out_rx.recv() => {
                    if ws_tx.send(Message::Text(txt.into())).await.is_err() {
                        break;
                    }
                }
                _ = ping_iv.tick() => {
                    if ws_tx.send(Message::Ping(Vec::new().into())).await.is_err() {
                        break;
                    }
                }
            }
        }
    });

    let mut subs: HashSet<WsSub> = HashSet::new();
    let mut rx_events = st.tx_events.subscribe();

    loop {
        tokio::select! {
            inbound = ws_rx.next() => {
                match inbound {
                    Some(Ok(Message::Text(txt))) => {
                        if let Ok(msg) = serde_json::from_str::<WsClientMsg>(txt.as_str()) {
                            match msg.method.as_str() {
                                "ping" => {
                                    let _ = out_tx.try_send(r#"{"channel":"pong"}"#.to_string());
                                }
                                "subscribe" => {
                                    if let Some(sub) = msg.subscription {
                                        if let Some(canonical) = canonicalize_and_validate_sub(&st, sub) {
                                            if subs.len() < MAX_SUBS_PER_CLIENT && subs.insert(canonical.clone()) {
                                                track_sub_delta(&st, &canonical, true);
                                                let ack = json!({
                                                    "channel": "subscriptionResponse",
                                                    "data": { "method": "subscribe", "subscription": canonical }
                                                });
                                                let _ = out_tx.try_send(ack.to_string());
                                                push_initial_snapshot(&st, &canonical, &out_tx).await;
                                            }
                                        }
                                    }
                                }
                                "unsubscribe" => {
                                    if let Some(sub) = msg.subscription {
                                        if let Some(canonical) = canonicalize_and_validate_sub(&st, sub) {
                                            if subs.remove(&canonical) {
                                                track_sub_delta(&st, &canonical, false);
                                                let ack = json!({
                                                    "channel": "subscriptionResponse",
                                                    "data": { "method": "unsubscribe", "subscription": canonical }
                                                });
                                                let _ = out_tx.try_send(ack.to_string());
                                            }
                                        }
                                    }
                                }
                                _ => {}
                            }
                        }
                    }
                    Some(Ok(Message::Ping(_))) => {}
                    Some(Ok(Message::Close(_))) | None | Some(Err(_)) => break,
                    _ => {}
                }
            }
            ev = rx_events.recv() => {
                match ev {
                    Ok(WsPushEvent::AllMids(mids)) => {
                        if subs.contains(&WsSub::AllMids) {
                            let frame = json!({ "channel": "allMids", "data": { "mids": mids } });
                            let _ = out_tx.try_send(frame.to_string());
                        }
                    }
                    Ok(WsPushEvent::L2Book { coin, book }) => {
                        for s in &subs {
                            if let WsSub::L2Book { coin: sc, n_sig_figs } = s {
                                if sc == &coin {
                                    let shaped = EngineState::apply_l2_sig_figs(&book, *n_sig_figs);
                                    let frame = json!({ "channel": "l2Book", "data": shaped });
                                    let _ = out_tx.try_send(frame.to_string());
                                }
                            }
                        }
                    }
                    Ok(WsPushEvent::Trades { coin, trades }) => {
                        if subs.iter().any(|s| matches!(s, WsSub::Trades { coin: sc } if sc == &coin)) {
                            let frame = json!({ "channel": "trades", "data": trades });
                            let _ = out_tx.try_send(frame.to_string());
                        }
                    }
                    Ok(WsPushEvent::Candle { coin, interval, bar }) => {
                        if subs.iter().any(|s| matches!(s, WsSub::Candle { coin: sc, interval: siv } if sc == &coin && siv == &interval)) {
                            let frame = json!({ "channel": "candle", "data": bar });
                            let _ = out_tx.try_send(frame.to_string());
                        }
                    }
                    Ok(WsPushEvent::ActiveAssetCtx { coin, ctx }) => {
                        if subs.iter().any(|s| matches!(s, WsSub::ActiveAssetCtx { coin: sc } if sc == &coin)) {
                            let frame = json!({ "channel": "activeAssetCtx", "data": { "coin": coin, "ctx": ctx } });
                            let _ = out_tx.try_send(frame.to_string());
                        }
                    }
                    Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
                    Err(_) => break,
                }
            }
        }
    }

    for s in subs {
        track_sub_delta(&st, &s, false);
    }
    writer.abort();
    st.ws_clients.fetch_sub(1, Ordering::Relaxed);
}

fn canonicalize_and_validate_sub(st: &EngineState, sub: WsSub) -> Option<WsSub> {
    match sub {
        WsSub::L2Book { coin, n_sig_figs } => {
            let c = st.resolve_coin(&coin);
            if !st.coin_meta.contains_key(&c) {
                return None;
            }
            Some(WsSub::L2Book {
                coin: c,
                n_sig_figs: n_sig_figs.filter(|&v| (2..=5).contains(&v)),
            })
        }
        WsSub::Trades { coin } => {
            let c = st.resolve_coin(&coin);
            if !st.coin_meta.contains_key(&c) {
                return None;
            }
            Some(WsSub::Trades { coin: c })
        }
        WsSub::Candle { coin, interval } => {
            let c = st.resolve_coin(&coin);
            if !st.coin_meta.contains_key(&c) {
                return None;
            }
            Some(WsSub::Candle {
                coin: c,
                interval: secs_to_interval(interval_to_secs(&interval)).to_string(),
            })
        }
        WsSub::ActiveAssetCtx { coin } => {
            let c = st.resolve_coin(&coin);
            if !st.coin_meta.contains_key(&c) {
                return None;
            }
            Some(WsSub::ActiveAssetCtx { coin: c })
        }
        WsSub::WebData2 { ref user } | WsSub::OrderUpdates { ref user } => {
            if !is_valid_pubkey(user) {
                return None;
            }
            Some(sub)
        }
        WsSub::AllMids => Some(WsSub::AllMids),
    }
}

fn track_sub_delta(st: &EngineState, sub: &WsSub, inc: bool) {
    match sub {
        WsSub::L2Book { coin, .. } => {
            if inc {
                st.inc_sub(coin, true);
            } else {
                st.dec_sub(coin, true);
            }
        }
        WsSub::Trades { coin } => {
            if inc {
                st.inc_sub(coin, false);
            } else {
                st.dec_sub(coin, false);
            }
        }
        _ => {}
    }
}

async fn push_initial_snapshot(st: &EngineState, sub: &WsSub, out_tx: &mpsc::Sender<String>) {
    match sub {
        WsSub::AllMids => {
            let mids = st.all_mids_map();
            if !mids.is_empty() {
                let frame = json!({ "channel": "allMids", "data": { "mids": mids } });
                let _ = out_tx.try_send(frame.to_string());
            }
        }
        WsSub::L2Book { coin, n_sig_figs } => {
            let is_phx = st
                .coin_meta
                .get(coin)
                .map(|m| m.exec_venue == "phoenix")
                .unwrap_or(false);
            let cached_opt = st.books.get(coin).map(|b| b.value().clone());
            let need_phx_refresh = is_phx
                && cached_opt
                    .as_ref()
                    .map(|b| now_ms().saturating_sub(b.time) > 2500)
                    .unwrap_or(true);
            let book_opt = if need_phx_refresh {
                fetch_phoenix_book_once(st, coin).await.or(cached_opt)
            } else {
                cached_opt
            };
            if let Some(book) = book_opt {
                let shaped = EngineState::apply_l2_sig_figs(&book, *n_sig_figs);
                let frame = json!({ "channel": "l2Book", "data": shaped });
                let _ = out_tx.try_send(frame.to_string());
            }
        }
        WsSub::Trades { coin } => {
            let list = if let Some(q) = st.trades.get(coin) {
                if !q.is_empty() {
                    q.iter().take(40).cloned().collect()
                } else if st
                    .coin_meta
                    .get(coin)
                    .map(|m| m.exec_venue == "phoenix")
                    .unwrap_or(false)
                {
                    fetch_phoenix_trades_once(st, coin).await
                } else {
                    Vec::new()
                }
            } else {
                Vec::new()
            };
            if !list.is_empty() {
                let frame = json!({ "channel": "trades", "data": list });
                let _ = out_tx.try_send(frame.to_string());
            }
        }
        WsSub::ActiveAssetCtx { coin } => {
            if let Some(ctx) = st.asset_ctxs.get(coin) {
                let frame = json!({ "channel": "activeAssetCtx", "data": { "coin": coin, "ctx": ctx.value() } });
                let _ = out_tx.try_send(frame.to_string());
            }
        }
        WsSub::Candle { coin, interval } => {
            let iv_secs = interval_to_secs(interval);
            let latest_bar = if let Some(cached) = st.candles.get(&(coin.clone(), iv_secs)) {
                cached.bars.last().cloned()
            } else {
                let bars = get_candle_snapshot(st, coin, iv_secs, None, None).await;
                bars.last().cloned()
            };
            if let Some(bar) = latest_bar {
                let frame = json!({ "channel": "candle", "data": bar });
                let _ = out_tx.try_send(frame.to_string());
            }
        }
        _ => {}
    }
}

#[derive(serde::Deserialize)]
pub struct LbQuery {
    pub window: Option<String>,
}

pub async fn get_leaderboard(
    State(st): State<Arc<EngineState>>,
    axum::extract::Query(q): axum::extract::Query<LbQuery>,
) -> impl IntoResponse {
    let w = match q.window.as_deref().unwrap_or("30d").to_lowercase().as_str() {
        "24h" => "24h",
        "7d" => "7d",
        "all" => "all",
        _ => "30d",
    };
    if let Some(cached) = st.leaderboard_cache.get(w) {
        (StatusCode::OK, Json(cached.value().clone()))
    } else {
        (
            StatusCode::OK,
            Json(json!({ "window": w, "asOf": now_ms() / 1000, "total": 0, "rows": [] })),
        )
    }
}
