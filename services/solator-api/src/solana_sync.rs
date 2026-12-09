//! Native Batched On-Chain Solana Sync Engine:
//! - Batches ALL 38 Devnet Market + FastBook + Maker Slab accounts in 2-3 RPC calls directly against :8896/:8898
//! - Decodes zero-copy contract state & FastDepth orderbooks in pure Rust
//! - Computes Leaderboard & Points natively in RAM from disk fills + live house accounts
//! - Decodes user accounts via `getProgramAccounts` for clearinghouseState
//! Zero calls to Next.js :3200.

use crate::decoder::{
    compute_fast_depth, decode_fast_book, decode_grid_orders, decode_market, decode_user,
    DecodedFastBook, GRID_ORDERS_LEN, GRID_ORDERS_OFFSET,
    DecodedMarket, DecodedUser,
};
use crate::state::{EngineState, SOLATOR_PROGRAM_ID};
use crate::types::{
    fmt_px, fmt_sz, now_ms, now_secs, AssetCtx, HlTrade, L2BookSnapshot, L2Level, WsPushEvent,
};
use base64::Engine;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::time::{sleep, Duration};


pub fn load_grid_books_map() -> HashMap<String, String> {
    let mut map = HashMap::new();
    let path = std::env::var("GRID_MARKETS_JSON")
        .unwrap_or_else(|_| "config/grid_markets.json".to_string());
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return map;
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return map;
    };
    if let Some(arr) = val.get("markets").and_then(|v| v.as_array()) {
        for item in arr {
            let coin = item.get("coin").and_then(|v| v.as_str()).unwrap_or("").trim().to_uppercase();
            let gb = item.get("grid_book").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
            if !coin.is_empty() && !gb.is_empty() {
                map.insert(coin, gb);
            }
        }
    }
    map
}

async fn get_multiple_accounts_slice_with_slot(
    st: &EngineState,
    keys: &[String],
    offset: usize,
    length: usize,
) -> (u64, HashMap<String, Vec<u8>>) {
    let mut out = HashMap::with_capacity(keys.len());
    let mut max_slot: u64 = 0;
    for chunk in keys.chunks(16) {
        let params = json!([
            chunk,
            {
                "encoding": "base64",
                "commitment": "processed",
                "dataSlice": { "offset": offset, "length": length }
            }
        ]);
        if let Some(res) = rpc_call(st, "getMultipleAccounts", params).await {
            if let Some(s) = res.get("context").and_then(|c| c.get("slot")).and_then(|v| v.as_u64()) {
                if s > max_slot {
                    max_slot = s;
                }
            }
            if let Some(vals) = res.get("value").and_then(|v| v.as_array()) {
                for (i, acc) in vals.iter().enumerate() {
                    if let Some(b64) = acc.get("data").and_then(|d| d.get(0)).and_then(|s| s.as_str()) {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            if let Some(k) = chunk.get(i) {
                                out.insert(k.clone(), bytes);
                            }
                        }
                    }
                }
            }
        }
    }
    (max_slot, out)
}

pub fn apply_gridbook_orders(
    st: &EngineState,
    m: &crate::types::MarketMeta,
    orders: Vec<(u16, u64, u64)>,
) {
    if orders.is_empty() {
        return;
    }
    let tick = if m.tick_usd > 0.0 { m.tick_usd } else { 1e-4 };
    let lot = m.lot_size();
    let mut bid_map: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
    let mut ask_map: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
    for (side, raw_tick, lots) in orders {
        let target = if side == 0 { &mut bid_map } else { &mut ask_map };
        let e = target.entry(raw_tick).or_insert((0, 0));
        e.0 = e.0.saturating_add(lots);
        e.1 = e.1.saturating_add(1);
    }
    let bids: Vec<L2Level> = bid_map
        .into_iter()
        .rev()
        .take(28)
        .map(|(px_t, (qty_l, cnt))| L2Level {
            px: fmt_px(px_t as f64 * tick, m.dp),
            sz: fmt_sz(qty_l as f64 * lot, m.sz_decimals.max(4)),
            n: cnt,
        })
        .collect();
    let asks: Vec<L2Level> = ask_map
        .into_iter()
        .take(28)
        .map(|(px_t, (qty_l, cnt))| L2Level {
            px: fmt_px(px_t as f64 * tick, m.dp),
            sz: fmt_sz(qty_l as f64 * lot, m.sz_decimals.max(4)),
            n: cnt,
        })
        .collect();
    if !bids.is_empty() || !asks.is_empty() {
        let snap = L2BookSnapshot {
            coin: m.name.clone(),
            time: now_ms(),
            levels: [bids, asks],
        };
        let changed = st
            .books
            .get(&m.name)
            .map(|p| p.levels != snap.levels)
            .unwrap_or(true);
        if let (Some(b0), Some(a0)) = (snap.levels[0].first(), snap.levels[1].first()) {
            if let (Ok(bp), Ok(ap)) = (b0.px.parse::<f64>(), a0.px.parse::<f64>()) {
                if bp > 0.0 && ap > 0.0 && bp < ap {
                    let mid_s = fmt_px((bp + ap) * 0.5, m.dp);
                    st.mids.insert(m.name.clone(), mid_s.clone());
                    if let Some(mut c) = st.asset_ctxs.get_mut(&m.name) {
                        c.mid_px = Some(mid_s);
                    }
                }
            }
        }
        st.books.insert(m.name.clone(), snap.clone());
        if changed {
            let _ = st.tx_events.send(WsPushEvent::L2Book {
                coin: m.name.clone(),
                book: snap,
            });
        }
    }
}

pub fn apply_decoded_market_ctx(
    st: &EngineState,
    m: &crate::types::MarketMeta,
    dm: &DecodedMarket,
) -> bool {
    let tick = if m.tick_usd > 0.0 { m.tick_usd } else { 1e-4 };
    let lot = m.lot_size();

    let onchain_oracle_usd = dm.oracle_px as f64 * tick;
    let onchain_mark_usd = dm.mark_px as f64 * tick;
    if onchain_oracle_usd > 0.0 && onchain_oracle_usd.is_finite() {
        st.oracle
            .push_quote(&m.name, "local_fair_onchain", onchain_oracle_usd, 2.0);
    }
    let comp_opt = st.oracle.composite.get(&m.name).and_then(|c| {
        if now_ms().saturating_sub(c.updated_at_ms) <= 30_000 {
            Some((c.price, c.updated_at_ms))
        } else {
            None
        }
    });
    let comp_px = comp_opt.map(|x| x.0);
    let comp_ts = comp_opt.map(|x| x.1);
    let oracle_usd = comp_px.unwrap_or(onchain_oracle_usd);
    let mark_usd = comp_px.unwrap_or(onchain_mark_usd);
    let prev_usd = if dm.bound_ref > 0 {
        dm.bound_ref as f64 * tick
    } else {
        mark_usd
    };
    if !(mark_usd > 0.0) {
        return false;
    }

    let oi_base = (dm.oi_long as f64) * lot;
    let funding_hr = (dm.funding_rate as f64) / 1e7;
    let (day_high, day_low) = st.record_day_bounds(&m.name, mark_usd, prev_usd);
    let prem = if oracle_usd > 0.0 {
        Some(format!("{:.6}", (mark_usd - oracle_usd) / oracle_usd))
    } else {
        None
    };

    let ctx = AssetCtx {
        funding: format!("{:.8}", funding_hr),
        open_interest: fmt_sz(oi_base, m.sz_decimals.max(4)),
        prev_day_px: fmt_px(prev_usd, m.dp),
        day_ntl_vlm: "0".to_string(),
        premium: prem,
        oracle_px: fmt_px(oracle_usd, m.dp),
        mark_px: fmt_px(mark_usd, m.dp),
        mid_px: Some(fmt_px(mark_usd, m.dp)),
        impact_pxs: None,
        day_base_vlm: None,
        day_high: Some(fmt_px(day_high, m.dp)),
        day_low: Some(fmt_px(day_low, m.dp)),
        oracle_updated_at_ms: Some(comp_ts.unwrap_or_else(now_ms)),
    };

    let mid_s = fmt_px(mark_usd, m.dp);
    let mid_changed = st.mids.get(&m.name).map(|x| x.clone()).as_deref() != Some(&mid_s);
    st.update_mid_and_live_candles(&m.name, mark_usd, m.dp);

    let ctx_changed = st
        .asset_ctxs
        .get(&m.name)
        .map(|p| p.value() != &ctx)
        .unwrap_or(true);
    st.asset_ctxs.insert(m.name.clone(), ctx.clone());
    if ctx_changed && st.is_active_sub(&m.name) {
        let _ = st.tx_events.send(WsPushEvent::ActiveAssetCtx {
            coin: m.name.clone(),
            ctx,
        });
    }
    mid_changed
}

async fn gridbook_fast_loop(st: Arc<EngineState>) {
    for _ in 0..30 {
        if st.phx_catalog_ready.load(Ordering::Relaxed) {
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }
    let mut tick_n: u64 = 0;
    loop {
        let grid_map = load_grid_books_map();
        if grid_map.is_empty() {
            sleep(Duration::from_secs(3)).await;
            continue;
        }
        let ws_fresh = st.is_devnet_ws_fresh();
        let full_sweep = ws_fresh || tick_n % 4 == 0;
        tick_n = tick_n.wrapping_add(1);
        let universe = st.universe.read().await.clone();
        let mut pairs: Vec<(crate::types::MarketMeta, String)> = Vec::new();
        let mut gb_keys: Vec<String> = Vec::new();
        for m in universe {
            if let Some(gb) = grid_map.get(&m.name.to_uppercase()) {
                if full_sweep || st.is_active_sub(&m.name) {
                    gb_keys.push(gb.clone());
                    pairs.push((m, gb.clone()));
                }
            }
        }
        if !gb_keys.is_empty() {
            let (slot_now, slices) = get_multiple_accounts_slice_with_slot(
                &st,
                &gb_keys,
                GRID_ORDERS_OFFSET,
                GRID_ORDERS_LEN,
            )
            .await;
            if slot_now > st.current_slot.load(Ordering::Relaxed) {
                st.current_slot.store(slot_now, Ordering::Relaxed);
            }
            for (m, gb_pk) in &pairs {
                let Some(raw) = slices.get(gb_pk) else { continue; };
                apply_gridbook_orders(&st, m, decode_grid_orders(raw));
            }
        }
        if st.is_devnet_ws_fresh() {
            // WS push mirror is active & healthy: step down to 15s anti-entropy sweep
            sleep(Duration::from_secs(15)).await;
        } else {
            sleep(Duration::from_millis(450)).await;
        }
    }
}

pub fn spawn_solana_workers(st: Arc<EngineState>) {
    crate::solana_ws::spawn_devnet_ws_mirror(Arc::clone(&st));
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            solana_market_book_loop(s).await;
        });
    }
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            devnet_active_book_fast_loop(s).await;
        });
    }
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            gridbook_fast_loop(s).await;
        });
    }
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            leaderboard_points_loop(s).await;
        });
    }
}

async fn rpc_call(st: &EngineState, method: &str, params: Value) -> Option<Value> {
    let body = json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params });
    for url in [&st.rpc_primary, &st.rpc_fallback] {
        if let Ok(resp) = st.http.post(url).json(&body).send().await {
            if let Ok(j) = resp.json::<Value>().await {
                if let Some(res) = j.get("result") {
                    if !res.is_null() {
                        return Some(res.clone());
                    }
                }
            }
        }
    }
    None
}

pub async fn get_multiple_accounts_with_slot(
    st: &EngineState,
    keys: &[String],
) -> (u64, HashMap<String, Vec<u8>>) {
    let mut out = HashMap::with_capacity(keys.len());
    let mut max_slot: u64 = 0;
    for chunk in keys.chunks(100) {
        let params = json!([chunk, { "encoding": "base64", "commitment": "processed" }]);
        if let Some(res) = rpc_call(st, "getMultipleAccounts", params).await {
            if let Some(s) = res.get("context").and_then(|c| c.get("slot")).and_then(|v| v.as_u64()) {
                if s > max_slot {
                    max_slot = s;
                }
            }
            if let Some(vals) = res.get("value").and_then(|v| v.as_array()) {
                for (i, acc) in vals.iter().enumerate() {
                    if let Some(b64) = acc
                        .get("data")
                        .and_then(|d| d.get(0))
                        .and_then(|s| s.as_str())
                    {
                        if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                            if let Some(k) = chunk.get(i) {
                                out.insert(k.clone(), bytes);
                            }
                        }
                    }
                }
            }
        }
    }
    (max_slot, out)
}

pub async fn get_multiple_accounts_bytes(
    st: &EngineState,
    keys: &[String],
) -> HashMap<String, Vec<u8>> {
    get_multiple_accounts_with_slot(st, keys).await.1
}

async fn solana_market_book_loop(st: Arc<EngineState>) {
    for _ in 0..30 {
        if st.phx_catalog_ready.load(Ordering::Relaxed) {
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }

    let mut cached_slab_vec: Vec<String> = Vec::new();
    loop {
        let universe = st.universe.read().await.clone();
        let dev_mkts: Vec<_> = universe
            .iter()
            .filter(|m| m.exec_venue != "phoenix" && !m.market_pubkey.is_empty())
            .cloned()
            .collect();

        if !dev_mkts.is_empty() {
            // Batch 1 (Markets + FastBooks) & Batch 2 (Cached Maker Slabs) in PARALLEL!
            // Also extracts slot directly from context.slot -> eliminates wasted standalone getSlot RPC!
            let mut batch1_keys: Vec<String> = Vec::with_capacity(dev_mkts.len() * 2);
            for m in &dev_mkts {
                batch1_keys.push(m.market_pubkey.clone());
                if let Some(ref fb) = m.fast_pubkey {
                    if !fb.is_empty() {
                        batch1_keys.push(fb.clone());
                    }
                }
            }
            let (res1, res2) = tokio::join!(
                get_multiple_accounts_with_slot(&st, &batch1_keys),
                async {
                    if cached_slab_vec.is_empty() {
                        (0u64, HashMap::new())
                    } else {
                        get_multiple_accounts_with_slot(&st, &cached_slab_vec).await
                    }
                }
            );
            let slot_now = res1.0.max(res2.0);
            if slot_now > 0 {
                st.current_slot.store(slot_now, Ordering::Relaxed);
            }
            let slot = st.current_slot.load(Ordering::Relaxed);
            let accs1 = res1.1;
            for (k, bytes) in &accs1 {
                st.devnet_raw_b64.insert(k.clone(), base64::engine::general_purpose::STANDARD.encode(bytes));
            }
            let mut slabs_prefetched = res2.1;

            let mut decoded_mkts: HashMap<String, DecodedMarket> = HashMap::new();
            let mut decoded_fbs: HashMap<String, DecodedFastBook> = HashMap::new();
            let mut slab_keys: HashSet<String> = HashSet::new();
            let mut house_user_set: HashSet<String> = HashSet::new();

            for m in &dev_mkts {
                if let Some(mb) = accs1.get(&m.market_pubkey) {
                    if let Some(dm) = decode_market(mb) {
                        for fk in &dm.fast_book {
                            if !fk.is_empty() && !accs1.contains_key(fk) {
                                // ignore if unregistered
                            }
                        }
                        decoded_mkts.insert(m.name.clone(), dm);
                    }
                }
                if let Some(ref fb_pk) = m.fast_pubkey {
                    if let Some(fb_bytes) = accs1.get(fb_pk) {
                        if let Some(dfb) = decode_fast_book(fb_bytes) {
                            for mk in &dfb.makers {
                                if !mk.slab.is_empty() {
                                    slab_keys.insert(mk.slab.clone());
                                }
                                if !mk.user.is_empty() {
                                    house_user_set.insert(mk.user.clone());
                                }
                            }
                            st.house_makers
                                .insert(m.market_pubkey.clone(), dfb.makers.clone());
                            decoded_fbs.insert(m.name.clone(), dfb);
                        }
                    }
                }
            }
            if !house_user_set.is_empty() {
                let mut guard = st.house_users.write().await;
                *guard = house_user_set;
            }

            // Reuse parallel-prefetched maker slabs; only fetch delta if new maker slabs appeared
            let slab_vec: Vec<String> = slab_keys.into_iter().collect();
            let missing: Vec<String> = slab_vec
                .iter()
                .filter(|k| !slabs_prefetched.contains_key(*k))
                .cloned()
                .collect();
            if !missing.is_empty() {
                let (delta_slot, delta_map) = get_multiple_accounts_with_slot(&st, &missing).await;
                if delta_slot > st.current_slot.load(Ordering::Relaxed) {
                    st.current_slot.store(delta_slot, Ordering::Relaxed);
                }
                slabs_prefetched.extend(delta_map);
            }
            cached_slab_vec = slab_vec;
            let slabs_map = slabs_prefetched;

            let mut any_mid = false;
            for m in &dev_mkts {
                let Some(dm) = decoded_mkts.get(&m.name) else {
                    continue;
                };
                let tick = if m.tick_usd > 0.0 { m.tick_usd } else { 1e-4 };
                let lot = m.lot_size();

                let onchain_oracle_usd = dm.oracle_px as f64 * tick;
                let onchain_mark_usd = dm.mark_px as f64 * tick;
                if onchain_oracle_usd > 0.0 && onchain_oracle_usd.is_finite() {
                    st.oracle
                        .push_quote(&m.name, "local_fair_onchain", onchain_oracle_usd, 2.0);
                }
                let comp_opt = st.oracle.composite.get(&m.name).and_then(|c| {
                    if now_ms().saturating_sub(c.updated_at_ms) <= 30_000 {
                        Some((c.price, c.updated_at_ms))
                    } else {
                        None
                    }
                });
                let comp_px = comp_opt.map(|x| x.0);
                let comp_ts = comp_opt.map(|x| x.1);
                let oracle_usd = comp_px.unwrap_or(onchain_oracle_usd);
                let mark_usd = comp_px.unwrap_or(onchain_mark_usd);
                let prev_usd = if dm.bound_ref > 0 {
                    dm.bound_ref as f64 * tick
                } else {
                    mark_usd
                };
                if !(mark_usd > 0.0) {
                    continue;
                }

                // Compute aggregated L2Book from FastBook + Slabs
                let gb_owners = load_grid_books_map();
                if !gb_owners.contains_key(&m.name.to_uppercase()) {
                if let Some(dfb) = decoded_fbs.get(&m.name) {
                    let levels = compute_fast_depth(dfb, &slabs_map, slot, dm.mark_px, dm.oracle_px);
                    let mut bid_map: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
                    let mut ask_map: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
                    for (side, px_ticks, qty_lots) in levels {
                        let entry = if side == 0 {
                            bid_map.entry(px_ticks).or_insert((0, 0))
                        } else {
                            ask_map.entry(px_ticks).or_insert((0, 0))
                        };
                        entry.0 = entry.0.saturating_add(qty_lots);
                        entry.1 = entry.1.saturating_add(1);
                    }
                    let bids: Vec<L2Level> = bid_map
                        .into_iter()
                        .rev()
                        .take(28)
                        .map(|(px_t, (qty_l, cnt))| L2Level {
                            px: fmt_px(px_t as f64 * tick, m.dp),
                            sz: fmt_sz(qty_l as f64 * lot, m.sz_decimals.max(4)),
                            n: cnt,
                        })
                        .collect();
                    let asks: Vec<L2Level> = ask_map
                        .into_iter()
                        .take(28)
                        .map(|(px_t, (qty_l, cnt))| L2Level {
                            px: fmt_px(px_t as f64 * tick, m.dp),
                            sz: fmt_sz(qty_l as f64 * lot, m.sz_decimals.max(4)),
                            n: cnt,
                        })
                        .collect();
                    if !bids.is_empty() || !asks.is_empty() {
                        let snap = L2BookSnapshot {
                            coin: m.name.clone(),
                            time: now_ms(),
                            levels: [bids, asks],
                        };
                        let changed = st
                            .books
                            .get(&m.name)
                            .map(|p| p.levels != snap.levels)
                            .unwrap_or(true);
                        st.books.insert(m.name.clone(), snap.clone());
                        if changed {
                            let _ = st.tx_events.send(WsPushEvent::L2Book {
                                coin: m.name.clone(),
                                book: snap,
                            });
                        }
                    }
                }

                }

                let oi_base = (dm.oi_long as f64) * lot;
                let funding_hr = (dm.funding_rate as f64) / 1e7;
                let (day_high, day_low) = st.record_day_bounds(&m.name, mark_usd, prev_usd);
                let prem = if oracle_usd > 0.0 {
                    Some(format!("{:.6}", (mark_usd - oracle_usd) / oracle_usd))
                } else {
                    None
                };

                let ctx = AssetCtx {
                    funding: format!("{:.8}", funding_hr),
                    open_interest: fmt_sz(oi_base, m.sz_decimals.max(4)),
                    prev_day_px: fmt_px(prev_usd, m.dp),
                    day_ntl_vlm: "0".to_string(),
                    premium: prem,
                    oracle_px: fmt_px(oracle_usd, m.dp),
                    mark_px: fmt_px(mark_usd, m.dp),
                    mid_px: Some(fmt_px(mark_usd, m.dp)),
                    impact_pxs: None,
                    day_base_vlm: None,
                    day_high: Some(fmt_px(day_high, m.dp)),
                    day_low: Some(fmt_px(day_low, m.dp)),
                    oracle_updated_at_ms: Some(comp_ts.unwrap_or_else(now_ms)),
                };

                let mid_s = fmt_px(mark_usd, m.dp);
                if st.mids.get(&m.name).map(|x| x.clone()).as_deref() != Some(&mid_s) {
                    any_mid = true;
                }
                st.update_mid_and_live_candles(&m.name, mark_usd, m.dp);

                let ctx_changed = st
                    .asset_ctxs
                    .get(&m.name)
                    .map(|p| p.value() != &ctx)
                    .unwrap_or(true);
                st.asset_ctxs.insert(m.name.clone(), ctx.clone());
                if ctx_changed && st.is_active_sub(&m.name) {
                    let _ = st.tx_events.send(WsPushEvent::ActiveAssetCtx {
                        coin: m.name.clone(),
                        ctx,
                    });
                }
            }

            if any_mid {
                let _ = st.tx_events.send(WsPushEvent::AllMids(st.all_mids_map()));
            }
        }

        if st.is_devnet_ws_fresh() {
            // WS push mirror is active & healthy: 10s anti-entropy reconciliation
            sleep(Duration::from_secs(10)).await;
        } else {
            sleep(Duration::from_millis(1800)).await;
        }
    }
}

/// CME Hot-Market Fast Lane: streams actively subscribed Devnet markets at ~350ms
/// (Solana native slot heartbeat) in ONE single batched getMultipleAccounts RPC call.
async fn devnet_active_book_fast_loop(st: Arc<EngineState>) {
    for _ in 0..30 {
        if st.phx_catalog_ready.load(Ordering::Relaxed) {
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }
    loop {
        let universe = st.universe.read().await.clone();
        let gb_skip_pre = load_grid_books_map();
        let hot_mkts: Vec<_> = universe
            .iter()
            .filter(|m| {
                m.exec_venue != "phoenix"
                    && !m.market_pubkey.is_empty()
                    && !gb_skip_pre.contains_key(&m.name.to_uppercase())
                    && st.is_active_sub(&m.name)
            })
            .take(4)
            .cloned()
            .collect();

        if !hot_mkts.is_empty() {
            let mut keys: Vec<String> = Vec::with_capacity(24);
            let mut seen: HashSet<String> = HashSet::new();
            for m in &hot_mkts {
                if seen.insert(m.market_pubkey.clone()) {
                    keys.push(m.market_pubkey.clone());
                }
                if let Some(ref fb) = m.fast_pubkey {
                    if !fb.is_empty() && seen.insert(fb.clone()) {
                        keys.push(fb.clone());
                    }
                }
                if let Some(makers) = st.house_makers.get(&m.market_pubkey) {
                    for mk in makers.value() {
                        if !mk.slab.is_empty() && seen.insert(mk.slab.clone()) {
                            keys.push(mk.slab.clone());
                        }
                    }
                }
            }

            if !keys.is_empty() {
                let (slot_now, accs) = get_multiple_accounts_with_slot(&st, &keys).await;
                if slot_now > st.current_slot.load(Ordering::Relaxed) {
                    st.current_slot.store(slot_now, Ordering::Relaxed);
                }
                let slot = st.current_slot.load(Ordering::Relaxed);

                let gb_skip = load_grid_books_map();
                for m in &hot_mkts {
                    if gb_skip.contains_key(&m.name.to_uppercase()) { continue; }
                    if let Some(mb) = accs.get(&m.market_pubkey) {
                        st.devnet_raw_b64.insert(
                            m.market_pubkey.clone(),
                            base64::engine::general_purpose::STANDARD.encode(mb),
                        );
                    }
                    if let Some(ref fb_pk) = m.fast_pubkey {
                        if let Some(fb_bytes) = accs.get(fb_pk) {
                            st.devnet_raw_b64.insert(
                                fb_pk.clone(),
                                base64::engine::general_purpose::STANDARD.encode(fb_bytes),
                            );
                        }
                    }
                    let Some(mb) = accs.get(&m.market_pubkey) else { continue; };
                    let Some(dm) = decode_market(mb) else { continue; };
                    let Some(ref fb_pk) = m.fast_pubkey else { continue; };
                    let Some(fb_bytes) = accs.get(fb_pk) else { continue; };
                    let Some(dfb) = decode_fast_book(fb_bytes) else { continue; };

                    let tick = if m.tick_usd > 0.0 { m.tick_usd } else { 1e-4 };
                    let lot = m.lot_size();
                    let levels = compute_fast_depth(&dfb, &accs, slot, dm.mark_px, dm.oracle_px);
                    let mut bid_map: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
                    let mut ask_map: BTreeMap<u64, (u64, u32)> = BTreeMap::new();
                    for (side, px_ticks, qty_lots) in levels {
                        let entry = if side == 0 {
                            bid_map.entry(px_ticks).or_insert((0, 0))
                        } else {
                            ask_map.entry(px_ticks).or_insert((0, 0))
                        };
                        entry.0 = entry.0.saturating_add(qty_lots);
                        entry.1 = entry.1.saturating_add(1);
                    }
                    let bids: Vec<L2Level> = bid_map
                        .into_iter()
                        .rev()
                        .take(28)
                        .map(|(px_t, (qty_l, cnt))| L2Level {
                            px: fmt_px(px_t as f64 * tick, m.dp),
                            sz: fmt_sz(qty_l as f64 * lot, m.sz_decimals.max(4)),
                            n: cnt,
                        })
                        .collect();
                    let asks: Vec<L2Level> = ask_map
                        .into_iter()
                        .take(28)
                        .map(|(px_t, (qty_l, cnt))| L2Level {
                            px: fmt_px(px_t as f64 * tick, m.dp),
                            sz: fmt_sz(qty_l as f64 * lot, m.sz_decimals.max(4)),
                            n: cnt,
                        })
                        .collect();
                    if !bids.is_empty() || !asks.is_empty() {
                        let snap = L2BookSnapshot {
                            coin: m.name.clone(),
                            time: now_ms(),
                            levels: [bids, asks],
                        };
                        let changed = st
                            .books
                            .get(&m.name)
                            .map(|p| p.levels != snap.levels)
                            .unwrap_or(true);
                        st.books.insert(m.name.clone(), snap.clone());
                        if changed {
                            let _ = st.tx_events.send(WsPushEvent::L2Book {
                                coin: m.name.clone(),
                                book: snap,
                            });
                        }
                    }
                }
            }
            sleep(Duration::from_millis(350)).await;
        } else {
            sleep(Duration::from_millis(500)).await;
        }
    }
}

#[derive(Clone, Debug)]
struct DiskFill {
    sig: String,
    time: u64,
    px: f64,
    qty: f64,
    taker_bid: bool,
    taker: String,
    maker: String,
    mi: Option<usize>,
}

fn read_market_fills_from_disk(data_dir: &str, mkt_pk: &str) -> Vec<DiskFill> {
    if mkt_pk.len() < 12 {
        return Vec::new();
    }
    let path = format!("{}/fills_{}.json", data_dir, &mkt_pk[..12]);
    let Ok(raw) = std::fs::read_to_string(&path) else {
        return Vec::new();
    };
    let Ok(val) = serde_json::from_str::<Value>(&raw) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    if let Some(obj) = val.as_object() {
        for (sig_k, arr_v) in obj {
            let Some(arr) = arr_v.as_array() else {
                continue;
            };
            for row in arr {
                let t = row.get("time").and_then(|v| v.as_u64()).unwrap_or(0);
                let px = row.get("px").and_then(|v| v.as_f64()).unwrap_or(0.0);
                let qty = row.get("qty").and_then(|v| v.as_f64()).unwrap_or(0.0);
                if !(t > 0 && px > 0.0 && qty > 0.0) {
                    continue;
                }
                let taker_bid = row.get("takerBid").and_then(|v| v.as_bool()).unwrap_or(true);
                let taker = row
                    .get("taker")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let maker = row
                    .get("maker")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .to_string();
                let mi = row.get("mi").and_then(|v| v.as_u64()).map(|x| x as usize);
                let sig = row
                    .get("sig")
                    .and_then(|v| v.as_str())
                    .unwrap_or(sig_k)
                    .to_string();
                out.push(DiskFill {
                    sig,
                    time: t,
                    px,
                    qty,
                    taker_bid,
                    taker,
                    maker,
                    mi,
                });
            }
        }
    }
    out.sort_by(|a, b| b.time.cmp(&a.time));
    out
}

async fn leaderboard_points_loop(st: Arc<EngineState>) {
    for _ in 0..20 {
        if !st.coin_meta.is_empty() && !st.house_makers.is_empty() {
            break;
        }
        sleep(Duration::from_millis(300)).await;
    }

    loop {
        recompute_analytics(&st).await;
        sleep(Duration::from_secs(20)).await;
    }
}

async fn recompute_analytics(st: &EngineState) {
    let universe = st.universe.read().await.clone();
    let house_users = st.house_users.read().await.clone();
    let data_dir = st.data_dir.clone();

    let pts_cfg: Value = tokio::fs::read_to_string(&st.points_json_path)
        .await
        .ok()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_else(|| json!({"season":{"name":"Season 1","start":1794182400,"epochDays":7},"rules":{"takerFeeBps":5,"pointsPerFeeUsd":100,"makerPointsBps":2,"excludeHouse":true},"allocation":{"status":"proposal"}}));

    let season_start = pts_cfg
        .get("season")
        .and_then(|s| s.get("start"))
        .and_then(|v| v.as_u64())
        .unwrap_or(1794182400);
    let epoch_days = pts_cfg
        .get("season")
        .and_then(|s| s.get("epochDays"))
        .and_then(|v| v.as_u64())
        .unwrap_or(7);
    let taker_fee_bps = pts_cfg
        .get("rules")
        .and_then(|r| r.get("takerFeeBps"))
        .and_then(|v| v.as_f64())
        .unwrap_or(5.0);
    let pts_per_fee = pts_cfg
        .get("rules")
        .and_then(|r| r.get("pointsPerFeeUsd"))
        .and_then(|v| v.as_f64())
        .unwrap_or(100.0);
    let maker_pts_bps = pts_cfg
        .get("rules")
        .and_then(|r| r.get("makerPointsBps"))
        .and_then(|v| v.as_f64())
        .unwrap_or(2.0);
    let exclude_house = pts_cfg
        .get("rules")
        .and_then(|r| r.get("excludeHouse"))
        .and_then(|v| v.as_bool())
        .unwrap_or(true);

    // Load all market fills off-thread cleanly
    let mkt_list: Vec<_> = universe.clone();
    let dd_clone = data_dir.clone();
    let fills_by_mkt: HashMap<String, Vec<DiskFill>> = tokio::task::spawn_blocking(move || {
        let mut map = HashMap::new();
        for m in mkt_list {
            let fs = read_market_fills_from_disk(&dd_clone, &m.market_pubkey);
            if !fs.is_empty() {
                map.insert(m.market_pubkey, fs);
            }
        }
        map
    })
    .await
    .unwrap_or_default();

    // Update recent trades per Devnet coin in EngineState
    for m in &universe {
        if m.exec_venue == "phoenix" {
            continue;
        }
        if let Some(fs) = fills_by_mkt.get(&m.market_pubkey) {
            let lot = m.lot_size();
            let mut dq = VecDeque::with_capacity(60);
            for (idx, f) in fs.iter().take(60).enumerate() {
                dq.push_back(HlTrade {
                    coin: m.name.clone(),
                    side: if f.taker_bid { "B".into() } else { "A".into() },
                    px: fmt_px(f.px * m.tick_usd, m.dp),
                    sz: fmt_sz(f.qty * lot, m.sz_decimals.max(4)),
                    time: f.time * 1000,
                    hash: f.sig.clone(),
                    tid: f.time.saturating_mul(1000).saturating_add(idx as u64),
                });
            }
            if !dq.is_empty() {
                st.trades.insert(m.name.clone(), dq);
            }
        }
    }

    let now = now_secs();
    let epoch_len = epoch_days * 86400;
    let en = (now.saturating_sub(season_start)) / epoch_len.max(1);
    let es = season_start + en * epoch_len;

    // Aggregate Points ledger
    #[derive(Default)]
    struct PtAcc {
        points: f64,
        epoch: f64,
        taker_usd: f64,
        maker_usd: f64,
        fees_usd: f64,
        fills: u64,
        last: u64,
    }
    let mut pt_map: HashMap<String, PtAcc> = HashMap::new();
    let mut pt_days: BTreeMap<u64, (f64, f64, f64)> = BTreeMap::new(); // day -> (vol, fees, pts)
    let mut pt_activity: Vec<Value> = Vec::new();
    let mut tot_vol = 0.0;
    let mut tot_fees = 0.0;
    let mut tot_fills: u64 = 0;
    let mut since: Option<u64> = None;

    for m in &universe {
        let Some(fl) = fills_by_mkt.get(&m.market_pubkey) else {
            continue;
        };
        let lot = m.lot_size();
        let makers = st.house_makers.get(&m.market_pubkey);
        for f in fl {
            if f.time < season_start {
                continue;
            }
            let usd = f.px * m.tick_usd * f.qty * lot;
            if !(usd > 0.0) {
                continue;
            }
            let maker = if !f.maker.is_empty() {
                f.maker.clone()
            } else if let (Some(ref mks), Some(mi)) = (&makers, f.mi) {
                mks.get(mi).map(|x| x.user.clone()).unwrap_or_default()
            } else {
                String::new()
            };
            let t_house = exclude_house && house_users.contains(&f.taker);
            let m_house = maker.is_empty() || (exclude_house && house_users.contains(&maker));
            if t_house && m_house {
                continue;
            }
            let fee = (usd * taker_fee_bps) / 1e4;
            tot_fills += 1;
            tot_vol += usd;
            since = Some(since.map_or(f.time, |s| s.min(f.time)));
            let day = (f.time / 86400) * 86400;
            let d_entry = pt_days.entry(day).or_insert((0.0, 0.0, 0.0));
            d_entry.0 += usd;

            if !t_house && !f.taker.is_empty() {
                let pts = fee * pts_per_fee;
                tot_fees += fee;
                d_entry.1 += fee;
                d_entry.2 += pts;
                let r = pt_map.entry(f.taker.clone()).or_default();
                r.points += pts;
                if f.time >= es {
                    r.epoch += pts;
                }
                r.taker_usd += usd;
                r.fees_usd += fee;
                r.fills += 1;
                r.last = r.last.max(f.time);
                if pt_activity.len() < 120 {
                    pt_activity.push(json!({
                        "time": f.time,
                        "type": "taker",
                        "user": f.taker,
                        "market": m.symbol,
                        "usd": usd,
                        "points": pts,
                        "sig": f.sig,
                    }));
                }
            }
            if !m_house && maker != f.taker {
                let pts = ((usd * maker_pts_bps) / 1e4) * pts_per_fee;
                d_entry.2 += pts;
                let r = pt_map.entry(maker.clone()).or_default();
                r.points += pts;
                if f.time >= es {
                    r.epoch += pts;
                }
                r.maker_usd += usd;
                r.fills += 1;
                r.last = r.last.max(f.time);
            }
        }
    }

    let mut pt_rows: Vec<_> = pt_map.into_iter().collect();
    pt_rows.sort_by(|a, b| b.1.points.partial_cmp(&a.1.points).unwrap_or(std::cmp::Ordering::Equal));
    let mut cum_pts = 0.0;
    let days_json: Vec<Value> = pt_days
        .into_iter()
        .map(|(t, (v, f, p))| {
            cum_pts += p;
            json!({ "t": t, "volUsd": v, "feesUsd": f, "points": p, "cum": cum_pts })
        })
        .collect();
    let epoch_pts: f64 = pt_rows.iter().map(|r| r.1.epoch).sum();
    let top_json: Vec<Value> = pt_rows
        .iter()
        .take(100)
        .enumerate()
        .map(|(i, (u, r))| {
            json!({
                "rank": i + 1,
                "user": u,
                "points": r.points,
                "epoch": r.epoch,
                "takerUsd": r.taker_usd,
                "makerUsd": r.maker_usd,
                "feesUsd": r.fees_usd,
                "fills": r.fills,
                "last": r.last,
            })
        })
        .collect();

    let mut venue_vol24 = 0.0;
    let mut venue_oi = 0.0;
    for m in &universe {
        if let Some(ctx) = st.asset_ctxs.get(&m.name) {
            let v = ctx.day_ntl_vlm.parse::<f64>().unwrap_or(0.0);
            let oi = ctx.open_interest.parse::<f64>().unwrap_or(0.0);
            let mk = ctx.mark_px.parse::<f64>().unwrap_or(0.0);
            venue_vol24 += v;
            venue_oi += oi * mk;
        }
    }

    let pts_payload = json!({
        "asOf": now,
        "season": pts_cfg.get("season").cloned().unwrap_or_else(|| json!({"name": "Season 1"})),
        "rules": pts_cfg.get("rules").cloned().unwrap_or_else(|| json!({})),
        "allocation": pts_cfg.get("allocation").cloned().unwrap_or_else(|| json!({})),
        "totals": {
            "points": cum_pts,
            "accounts": top_json.len(),
            "volUsd": tot_vol,
            "feesUsd": tot_fees,
            "fills": tot_fills,
            "since": since,
        },
        "epoch": { "n": en + 1, "start": es, "end": es + epoch_len, "points": epoch_pts },
        "days": days_json,
        "top": top_json,
        "activity": pt_activity.into_iter().take(25).collect::<Vec<_>>(),
        "venue": {
            "vol24Usd": venue_vol24,
            "oiUsd": venue_oi,
            "feesUsd": tot_fees,
            "quotedMarkets": universe.len(),
            "totalMarkets": universe.len(),
        }
    });
    *st.points_cache.write().await = Some(pts_payload);

    // Aggregate Leaderboard across windows (24h, 7d, 30d, all)
    let windows: [(&str, u64); 4] = [
        ("24h", 86400),
        ("7d", 7 * 86400),
        ("30d", 30 * 86400),
        ("all", 10 * 365 * 86400),
    ];

    // Collect trader keys across 30d/all first and batch-fetch on-chain User account equities once!
    let mut all_traders: HashSet<String> = HashSet::new();
    for m in &universe {
        if let Some(fl) = fills_by_mkt.get(&m.market_pubkey) {
            for f in fl {
                if !f.taker.is_empty() && !house_users.contains(&f.taker) {
                    all_traders.insert(f.taker.clone());
                }
            }
        }
    }
    let trader_keys: Vec<String> = all_traders.into_iter().take(150).collect();
    let raw_users = if trader_keys.is_empty() {
        HashMap::new()
    } else {
        get_multiple_accounts_bytes(st, &trader_keys).await
    };

    let mut equities: HashMap<String, f64> = HashMap::new();
    let meta_by_pk: HashMap<String, (f64, f64)> = universe
        .iter()
        .map(|m| {
            let mk = st
                .asset_ctxs
                .get(&m.name)
                .and_then(|c| c.mark_px.parse::<f64>().ok())
                .unwrap_or(0.0);
            (m.market_pubkey.clone(), (mk, m.lot_size()))
        })
        .collect();

    for (tk, bytes) in &raw_users {
        if let Some(du) = decode_user(bytes) {
            let cash_usd = (du.cash as f64) / 1e6;
            let mut net_eq = cash_usd;
            for p in &du.positions {
                let (mark, lot) = meta_by_pk.get(&p.market).copied().unwrap_or((0.0, 0.0));
                let sz = (p.base as f64) * lot;
                let cost_usd = (p.cost as f64) / 1e6;
                let iso_usd = (p.iso_margin as f64) / 1e6;
                net_eq += iso_usd + (sz * mark - cost_usd);
            }
            equities.insert(tk.clone(), net_eq.max(0.0));
        }
    }

    for (w_name, w_secs) in windows {
        let cutoff = now.saturating_sub(w_secs);
        struct Agg {
            vol: f64,
            fills: u64,
            last: u64,
            pos: HashMap<String, (f64, f64, f64)>, // qty, cash, mark
        }
        let mut map: HashMap<String, Agg> = HashMap::new();

        for m in &universe {
            let Some(fl) = fills_by_mkt.get(&m.market_pubkey) else {
                continue;
            };
            let lot = m.lot_size();
            let mark_usd = st
                .asset_ctxs
                .get(&m.name)
                .and_then(|c| c.mark_px.parse::<f64>().ok())
                .unwrap_or(0.0);
            let makers = st.house_makers.get(&m.market_pubkey);

            for f in fl {
                if f.time < cutoff {
                    continue;
                }
                let px_usd = f.px * m.tick_usd;
                let base_sz = f.qty * lot;
                let usd = px_usd * base_sz;
                if !(usd > 0.0) {
                    continue;
                }
                let maker = if !f.maker.is_empty() {
                    f.maker.clone()
                } else if let (Some(ref mks), Some(mi)) = (&makers, f.mi) {
                    mks.get(mi).map(|x| x.user.clone()).unwrap_or_default()
                } else {
                    String::new()
                };
                let t_house = house_users.contains(&f.taker);
                let m_house = maker.is_empty() || house_users.contains(&maker);
                if t_house && m_house {
                    continue;
                }

                let fee = usd * 0.0005;
                if !t_house && !f.taker.is_empty() {
                    let agg = map.entry(f.taker.clone()).or_insert_with(|| Agg {
                        vol: 0.0,
                        fills: 0,
                        last: 0,
                        pos: HashMap::new(),
                    });
                    agg.vol += usd;
                    agg.fills += 1;
                    agg.last = agg.last.max(f.time);
                    let signed_q = if f.taker_bid { base_sz } else { -base_sz };
                    let p = agg
                        .pos
                        .entry(m.market_pubkey.clone())
                        .or_insert((0.0, 0.0, if mark_usd > 0.0 { mark_usd } else { px_usd }));
                    p.0 += signed_q;
                    p.1 -= signed_q * px_usd + fee;
                    p.2 = if mark_usd > 0.0 { mark_usd } else { px_usd };
                }
                if !m_house && !maker.is_empty() {
                    let agg = map.entry(maker).or_insert_with(|| Agg {
                        vol: 0.0,
                        fills: 0,
                        last: 0,
                        pos: HashMap::new(),
                    });
                    agg.vol += usd;
                    agg.fills += 1;
                    agg.last = agg.last.max(f.time);
                    let signed_q = if f.taker_bid { -base_sz } else { base_sz };
                    let p = agg
                        .pos
                        .entry(m.market_pubkey.clone())
                        .or_insert((0.0, 0.0, if mark_usd > 0.0 { mark_usd } else { px_usd }));
                    p.0 += signed_q;
                    p.1 -= signed_q * px_usd;
                    p.2 = if mark_usd > 0.0 { mark_usd } else { px_usd };
                }
            }
        }

        let mut rows: Vec<(String, f64, f64, f64, f64, u64, u64)> = map
            .into_iter()
            .map(|(trader, a)| {
                let win_pnl: f64 = a.pos.values().map(|(q, c, mk)| c + q * mk).sum();
                let acct_val = equities.get(&trader).copied().unwrap_or(0.0);
                let denom = (acct_val - win_pnl).max(acct_val).max(a.vol * 0.08).max(100.0);
                let roi = ((win_pnl / denom) * 100.0).clamp(-99.99, 9999.99);
                (
                    trader,
                    (acct_val * 100.0).round() / 100.0,
                    (win_pnl * 100.0).round() / 100.0,
                    (roi * 100.0).round() / 100.0,
                    (a.vol * 100.0).round() / 100.0,
                    a.fills,
                    a.last,
                )
            })
            .collect();

        rows.sort_by(|a, b| {
            b.2.partial_cmp(&a.2)
                .unwrap_or(std::cmp::Ordering::Equal)
                .then_with(|| b.4.partial_cmp(&a.4).unwrap_or(std::cmp::Ordering::Equal))
        });

        let ranked: Vec<Value> = rows
            .into_iter()
            .enumerate()
            .map(|(i, r)| {
                json!({
                    "rank": i + 1,
                    "trader": r.0,
                    "accountValue": r.1,
                    "pnl": r.2,
                    "roi": r.3,
                    "volume": r.4,
                    "fills": r.5,
                    "last": r.6,
                })
            })
            .collect();

        st.leaderboard_cache.insert(
            w_name.to_string(),
            json!({
                "window": w_name,
                "asOf": now,
                "total": ranked.len(),
                "rows": ranked,
            }),
        );
    }
}

pub async fn fetch_devnet_clearinghouse_state(st: &EngineState, owner: &str) -> Value {
    let params = json!([
        SOLATOR_PROGRAM_ID,
        {
            "encoding": "base64",
            "commitment": "processed",
            "filters": [{ "memcmp": { "offset": 8, "bytes": owner } }]
        }
    ]);
    let Some(res) = rpc_call(st, "getProgramAccounts", params).await else {
        return json!({ "assetPositions": [], "marginSummary": { "accountValue": "0", "totalNtlPos": "0", "totalRawUsd": "0", "totalMarginUsed": "0" }, "withdrawable": "0" });
    };
    let Some(arr) = res.as_array() else {
        return json!({ "assetPositions": [], "marginSummary": { "accountValue": "0", "totalNtlPos": "0", "totalRawUsd": "0", "totalMarginUsed": "0" }, "withdrawable": "0" });
    };

    let mut chosen: Option<DecodedUser> = None;
    for entry in arr {
        if let Some(b64) = entry
            .get("account")
            .and_then(|a| a.get("data"))
            .and_then(|d| d.get(0))
            .and_then(|s| s.as_str())
        {
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(b64) {
                if let Some(du) = decode_user(&bytes) {
                    if du.authority == owner {
                        chosen = Some(du);
                        break;
                    }
                }
            }
        }
    }

    let Some(du) = chosen else {
        return json!({ "assetPositions": [], "marginSummary": { "accountValue": "0", "totalNtlPos": "0", "totalRawUsd": "0", "totalMarginUsed": "0" }, "withdrawable": "0" });
    };

    let cash_usd = (du.cash as f64) / 1e6;
    let mut total_ntl = 0.0;
    let mut total_upnl = 0.0;
    let mut total_iso = 0.0;
    let mut asset_positions = Vec::new();
    for p in &du.positions {
        let Some(coin) = st.market_pk_to_coin.get(&p.market).map(|x| x.clone()) else {
            continue;
        };
        let Some(meta) = st.coin_meta.get(&coin).map(|x| x.clone()) else {
            continue;
        };
        let lot = meta.lot_size();
        let sz = (p.base as f64) * lot;
        let mark = st
            .asset_ctxs
            .get(&coin)
            .and_then(|c| c.mark_px.parse::<f64>().ok())
            .unwrap_or(0.0);
        let ntl = sz.abs() * mark;
        let cost_usd = (p.cost as f64) / 1e6;
        let iso_usd = (p.iso_margin as f64) / 1e6;
        let upnl = sz * mark - cost_usd;
        total_ntl += ntl;
        total_upnl += upnl;
        total_iso += iso_usd;
        if sz.abs() > 0.0 {
            asset_positions.push(json!({
                "type": if (p.flags & 1) != 0 { "isolated" } else { "cross" },
                "position": {
                    "coin": coin,
                    "szi": fmt_sz(sz, meta.sz_decimals.max(4)),
                    "positionValue": format!("{:.2}", ntl),
                    "unrealizedPnl": format!("{:.2}", upnl),
                    "marginUsed": format!("{:.2}", iso_usd.max(ntl / (meta.max_leverage.max(1) as f64))),
                }
            }));
        }
    }

    let equity = (cash_usd + total_iso + total_upnl).max(0.0);
    json!({
        "assetPositions": asset_positions,
        "marginSummary": {
            "accountValue": format!("{:.2}", equity),
            "totalNtlPos": format!("{:.2}", total_ntl),
            "totalRawUsd": format!("{:.2}", cash_usd),
            "totalMarginUsed": format!("{:.2}", total_iso),
        },
        "withdrawable": format!("{:.2}", cash_usd.max(0.0)),
    })
}
