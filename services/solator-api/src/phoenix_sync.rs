//! Direct Phoenix Mainnet Feed Engine:
//! Polls ${PHOENIX_UPSTREAM_ORIGIN}/api/live/markets, streams ref-counted L2 books,
//! and fetches real Mainnet fills directly without calling Next.js :3200.

use crate::state::EngineState;
use crate::types::{fmt_px, fmt_sz, now_ms, AssetCtx, HlTrade, L2BookSnapshot, L2Level, WsPushEvent};
use dashmap::DashMap;
use serde_json::Value;
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::atomic::Ordering;
use std::sync::Arc;
use tokio::time::{sleep, Duration};

const HOT_PHOENIX_DEFAULTS: &[&str] = &["NVDA", "TSLA", "AAPL", "MSFT", "AMZN", "GOOGL", "META", "AMD", "PLTR", "QQQ", "SP500", "GOLD", "SILVER", "JPY", "CL", "MAG5"];

pub fn spawn_phoenix_workers(st: Arc<EngineState>) {
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            phoenix_markets_loop(s).await;
        });
    }
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            phoenix_sse_supervisor(s).await;
        });
    }
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            phoenix_trades_loop(s).await;
        });
    }
}

async fn phoenix_markets_loop(st: Arc<EngineState>) {
    let mut first = true;
    loop {
        if st.phoenix_origin.is_empty() {
            sleep(Duration::from_secs(10)).await;
            continue;
        }
        let url = format!("{}/api/live/markets", st.phoenix_origin);
        if let Ok(resp) = st.http.get(&url).send().await {
            if let Ok(json) = resp.json::<Value>().await {
                if let Some(arr) = json.get("markets").and_then(|v| v.as_array()) {
                    let mut phx_map: HashMap<String, Value> = HashMap::with_capacity(arr.len());
                    for item in arr {
                        if let Some(sym) = item.get("symbol").and_then(|v| v.as_str()) {
                            let up = sym.to_uppercase();
                            st.phx_live_raw.insert(up.clone(), item.clone());
                            phx_map.insert(up, item.clone());
                        }
                    }
                    if first {
                        first = false;
                        st.reload_catalog_async(&phx_map).await;
                    }

                    let mut any_mid = false;
                    let universe = st.universe.read().await.clone();
                    for meta in &universe {
                        if meta.exec_venue != "phoenix" {
                            continue;
                        }
                        let Some(ref ps) = meta.phoenix_symbol else {
                            continue;
                        };
                        let Some(pr) = phx_map.get(&ps.to_uppercase()) else {
                            continue;
                        };
                        let raw_mark = pr.get("mark").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let oracle = pr.get("oracle").and_then(|v| v.as_f64()).unwrap_or(raw_mark);
                        let raw_mid = pr.get("mid").and_then(|v| v.as_f64()).unwrap_or(raw_mark);
                        // Prefer live L2 book BBO mid when fresh (<5s) so Header Mark never lags behind OrderBook!
                        let live_book_mid = st.books.get(&meta.name).and_then(|bk| {
                            if now_ms().saturating_sub(bk.time) < 5_000 {
                                let bb = bk.levels[0].first().and_then(|l| l.px.parse::<f64>().ok()).unwrap_or(0.0);
                                let ba = bk.levels[1].first().and_then(|l| l.px.parse::<f64>().ok()).unwrap_or(0.0);
                                if bb > 0.0 && ba > 0.0 && bb < ba { Some((bb + ba) / 2.0) } else { None }
                            } else {
                                None
                            }
                        });
                        let mid = live_book_mid.unwrap_or(raw_mid);
                        let mark = live_book_mid.unwrap_or(raw_mark);
                        if !(mark > 0.0) {
                            continue;
                        }
                        let prev = pr
                            .get("prev")
                            .and_then(|v| v.as_f64())
                            .filter(|&x| x > 0.0)
                            .unwrap_or(mark);
                        let funding = pr.get("funding").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        // Upstream Phoenix openInterest is already in base units (shares/oz), not USD.
                        let oi_base = pr.get("openInterest").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let vol_usd = pr.get("volume").and_then(|v| v.as_f64()).unwrap_or(0.0);
                        let (day_high, day_low) = st.record_day_bounds(&meta.name, mark, prev);
                        let prem = if oracle > 0.0 {
                            Some(format!("{:.6}", (mark - oracle) / oracle))
                        } else {
                            None
                        };

                        let ctx = AssetCtx {
                            funding: format!("{:.8}", funding),
                            open_interest: fmt_sz(oi_base, meta.sz_decimals.max(4)),
                            prev_day_px: fmt_px(prev, meta.dp),
                            day_ntl_vlm: format!("{:.2}", vol_usd),
                            premium: prem,
                            oracle_px: fmt_px(oracle, meta.dp),
                            mark_px: fmt_px(mark, meta.dp),
                            mid_px: Some(fmt_px(mid, meta.dp)),
                            impact_pxs: None,
                            day_base_vlm: if mark > 0.0 {
                                Some(fmt_sz(vol_usd / mark, meta.sz_decimals.max(2)))
                            } else {
                                None
                            },
                            day_high: Some(fmt_px(day_high, meta.dp)),
                            day_low: Some(fmt_px(day_low, meta.dp)),
                            oracle_updated_at_ms: Some(now_ms()),
                        };

                        let new_mid_s = fmt_px(mark, meta.dp);
                        if st.mids.get(&meta.name).map(|v| v.clone()).as_deref() != Some(&new_mid_s) {
                            any_mid = true;
                        }
                        st.update_mid_and_live_candles(&meta.name, mark, meta.dp);

                        let changed = st
                            .asset_ctxs
                            .get(&meta.name)
                            .map(|p| p.value() != &ctx)
                            .unwrap_or(true);
                        st.asset_ctxs.insert(meta.name.clone(), ctx.clone());
                        if changed && st.is_active_sub(&meta.name) {
                            let _ = st.tx_events.send(WsPushEvent::ActiveAssetCtx {
                                coin: meta.name.clone(),
                                ctx,
                            });
                        }
                    }

                    if any_mid {
                        let _ = st.tx_events.send(WsPushEvent::AllMids(st.all_mids_map()));
                    }
                }
            }
        }
        sleep(Duration::from_millis(1500)).await;
    }
}

/// Snaps raw Phoenix float prices onto exact market tick grid and aggregates any floating-point duplicates
/// (e.g. 978.55 and 978.5500000000001 on 0.05-tick indices) into a single clean L2 level.
fn parse_and_aggregate_phx_side(
    arr: &[Value],
    tick_usd: f64,
    dp: u32,
    sz_decimals: u32,
    is_bid: bool,
) -> Vec<L2Level> {
    let t = if tick_usd > 0.0 && tick_usd.is_finite() {
        tick_usd
    } else {
        10f64.powi(-(dp as i32))
    };
    let mut agg: BTreeMap<i64, (f64, u32)> = BTreeMap::new();
    for row in arr.iter().take(60) {
        let Some(pair) = row.as_array() else {
            continue;
        };
        let Some(px) = pair.first().and_then(|v| v.as_f64()) else {
            continue;
        };
        let Some(sz) = pair.get(1).and_then(|v| v.as_f64()) else {
            continue;
        };
        if !(px > 0.0 && sz > 0.0 && px.is_finite() && sz.is_finite()) {
            continue;
        }
        let key = (px / t).round() as i64;
        if key <= 0 {
            continue;
        }
        let entry = agg.entry(key).or_insert((0.0, 0));
        entry.0 += sz;
        entry.1 = entry.1.saturating_add(1);
    }
    let sz_dp = sz_decimals.max(4);
    if is_bid {
        agg.into_iter()
            .rev()
            .take(30)
            .map(|(k, (sz, n))| L2Level {
                px: fmt_px((k as f64) * t, dp),
                sz: fmt_sz(sz, sz_dp),
                n,
            })
            .collect()
    } else {
        agg.into_iter()
            .take(30)
            .map(|(k, (sz, n))| L2Level {
                px: fmt_px((k as f64) * t, dp),
                sz: fmt_sz(sz, sz_dp),
                n,
            })
            .collect()
    }
}


fn parse_iso8601_ms(s: &str) -> Option<u64> {
    // Parses "YYYY-MM-DDTHH:MM:SS(.fff)Z" into Unix milliseconds (UTC).
    let b = s.as_bytes();
    if b.len() < 19 {
        return None;
    }
    let y: i64 = s.get(0..4)?.parse().ok()?;
    let m: i64 = s.get(5..7)?.parse().ok()?;
    let d: i64 = s.get(8..10)?.parse().ok()?;
    let hh: i64 = s.get(11..13)?.parse().ok()?;
    let mm: i64 = s.get(14..16)?.parse().ok()?;
    let ss: i64 = s.get(17..19)?.parse().ok()?;
    // Howard Hinnant civil-from-days inverse
    let y_adj = y - if m <= 2 { 1 } else { 0 };
    let era = if y_adj >= 0 { y_adj } else { y_adj - 399 } / 400;
    let yoe = (y_adj - era * 400) as u64;
    let m_adj = (if m > 2 { m - 3 } else { m + 9 }) as u64;
    let doy = (153 * m_adj + 2) / 5 + (d as u64) - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146097 + (doe as i64) - 719468;
    let secs = days * 86400 + hh * 3600 + mm * 60 + ss;
    if secs <= 0 {
        return None;
    }
    Some((secs as u64) * 1000)
}

struct PhxBookInflightGuard<'a> {
    st: &'a EngineState,
    coin: String,
}
impl<'a> Drop for PhxBookInflightGuard<'a> {
    fn drop(&mut self) {
        self.st.phx_book_inflight.remove(&self.coin);
    }
}

pub async fn fetch_phoenix_book_once(st: &EngineState, coin: &str) -> Option<L2BookSnapshot> {
    if !st.phx_book_inflight.insert(coin.to_string()) {
        return st.books.get(coin).map(|b| b.value().clone());
    }
    let _inflight_guard = PhxBookInflightGuard {
        st,
        coin: coin.to_string(),
    };
    if st.phoenix_origin.is_empty() {
        return None;
    }
    let meta = st.coin_meta.get(coin).map(|x| x.clone())?;
    let phx_sym = meta.phoenix_symbol.clone()?;
    let url = format!("{}/api/live/book?symbol={}", st.phoenix_origin, phx_sym);
    let resp = st.http.get(&url).send().await.ok()?;
    let json = resp.json::<Value>().await.ok()?;
    let book = json.get("book")?;
    let bids_raw = book.get("bids").and_then(|v| v.as_array())?;
    let asks_raw = book.get("asks").and_then(|v| v.as_array())?;

    let bids = parse_and_aggregate_phx_side(bids_raw, meta.tick_usd, meta.dp, meta.sz_decimals, true);
    let asks = parse_and_aggregate_phx_side(asks_raw, meta.tick_usd, meta.dp, meta.sz_decimals, false);
    if bids.is_empty() && asks.is_empty() {
        return None;
    }
    let best_b = bids.first().and_then(|l| l.px.parse::<f64>().ok()).unwrap_or(0.0);
    let best_a = asks.first().and_then(|l| l.px.parse::<f64>().ok()).unwrap_or(0.0);
    let live_mid = if best_b > 0.0 && best_a > 0.0 {
        (best_b + best_a) / 2.0
    } else {
        best_b.max(best_a)
    };
    if live_mid > 0.0 {
        let mid_str = fmt_px(live_mid, meta.dp);
        st.mids.insert(coin.to_string(), mid_str.clone());
        let pushed_ctx = if let Some(mut ctx) = st.asset_ctxs.get_mut(coin) {
            let changed_px = ctx.mark_px != mid_str;
            ctx.mid_px = Some(mid_str.clone());
            ctx.mark_px = mid_str;
            if changed_px && st.is_active_sub(coin) { Some(ctx.clone()) } else { None }
        } else {
            None
        };
        if let Some(c) = pushed_ctx {
            let _ = st.tx_events.send(WsPushEvent::ActiveAssetCtx {
                coin: coin.to_string(),
                ctx: c,
            });
        }
    }
    let snap = L2BookSnapshot {
        coin: coin.to_string(),
        time: now_ms(),
        levels: [bids, asks],
    };
    let changed = st.books.get(coin).map(|p| p.levels != snap.levels).unwrap_or(true);
    st.books.insert(coin.to_string(), snap.clone());
    if changed {
        let _ = st.tx_events.send(WsPushEvent::L2Book {
            coin: coin.to_string(),
            book: snap.clone(),
        });
    }
    Some(snap)
}

pub async fn fetch_phoenix_trades_once(st: &EngineState, coin: &str) -> Vec<HlTrade> {
    let Some(meta) = st.coin_meta.get(coin).map(|x| x.clone()) else {
        return Vec::new();
    };
    let Some(ref phx_sym) = meta.phoenix_symbol else {
        return Vec::new();
    };
    let url = format!("https://perp-api.phoenix.trade/v1/trades/{}/fills?limit=60", phx_sym);
    let mut parsed: Vec<HlTrade> = Vec::new();
    if let Ok(resp) = st.http.get(&url).send().await {
        if let Ok(json) = resp.json::<Value>().await {
            if let Some(arr) = json.get("data").and_then(|v| v.as_array()) {
                for (i, t) in arr.iter().enumerate() {
                    let bq = t.get("baseQty").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    let px = t.get("price").and_then(|v| v.as_f64()).unwrap_or(0.0);
                    if !(px > 0.0 && bq.abs() > 0.0) {
                        continue;
                    }
                    let ts_ms = t
                        .get("timestamp")
                        .and_then(|v| v.as_str())
                        .and_then(parse_iso8601_ms)
                        .unwrap_or_else(now_ms);
                    let sig = t
                        .get("transactionSignature")
                        .and_then(|v| v.as_str())
                        .unwrap_or("phx")
                        .to_string();
                    parsed.push(HlTrade {
                        coin: coin.to_string(),
                        side: if bq >= 0.0 { "B".into() } else { "A".into() },
                        px: fmt_px(px, meta.dp),
                        sz: fmt_sz(bq.abs(), meta.sz_decimals.max(4)),
                        time: ts_ms,
                        hash: sig,
                        tid: ts_ms.saturating_mul(100).saturating_add(i as u64),
                    });
                }
            }
        }
    }

    if parsed.is_empty() {
        return st
            .trades
            .get(coin)
            .map(|q| q.iter().cloned().collect())
            .unwrap_or_default();
    }

    let first_hash = parsed[0].hash.clone();
    let prev_first = st
        .trades
        .get(coin)
        .and_then(|q| q.front().map(|x| x.hash.clone()));

    let mut dq = VecDeque::with_capacity(80);
    for t in &parsed {
        dq.push_back(t.clone());
    }
    st.trades.insert(coin.to_string(), dq);

    if prev_first.as_deref() != Some(&first_hash) && st.is_active_sub(coin) {
        let _ = st.tx_events.send(WsPushEvent::Trades {
            coin: coin.to_string(),
            trades: parsed.iter().take(20).cloned().collect(),
        });
    }
    parsed
}

/// Clean, rate-limit-proof Phoenix L2 OrderBook Engine:
/// - Active WS-subscribed Phoenix markets poll `/api/live/book` every 650ms (real-time WS L2 push!)
/// - 16 default hot Phoenix markets stay warm via gentle staggered rotation (1 coin / 250ms, ~4 RPS, zero 429)
/// Eliminates the 16-connection `/api/live/stream` SSE storm that triggered upstream `rate limited`.
async fn phoenix_sse_supervisor(st: Arc<EngineState>) {
    for _ in 0..25 {
        if !st.coin_meta.is_empty() {
            break;
        }
        sleep(Duration::from_millis(200)).await;
    }

    // Background gentle warm-rotation task for HOT_PHOENIX_DEFAULTS
    {
        let st_warm = Arc::clone(&st);
        tokio::spawn(async move {
            let mut idx: usize = 0;
            loop {
                let coin = HOT_PHOENIX_DEFAULTS[idx % HOT_PHOENIX_DEFAULTS.len()];
                idx = idx.wrapping_add(1);
                if !st_warm.is_active_sub(coin) {
                    let _ = fetch_phoenix_book_once(&st_warm, coin).await;
                }
                sleep(Duration::from_millis(250)).await;
            }
        });
    }

    // Fast lane for actively WS-subscribed Phoenix markets (~650ms live book updates!)
    loop {
        let active: Vec<String> = st
            .book_subs
            .iter()
            .filter_map(|entry| {
                if entry.value().load(Ordering::Relaxed) > 0 {
                    let c = entry.key().clone();
                    let is_phx = st
                        .coin_meta
                        .get(&c)
                        .map(|m| m.exec_venue == "phoenix")
                        .unwrap_or(false);
                    if is_phx { Some(c) } else { None }
                } else {
                    None
                }
            })
            .collect();

        if !active.is_empty() {
            let mut futs = Vec::with_capacity(active.len().min(8));
            for coin in active.into_iter().take(8) {
                let s = Arc::clone(&st);
                futs.push(async move {
                    let _ = fetch_phoenix_book_once(&s, &coin).await;
                });
            }
            futures_util::future::join_all(futs).await;
            tokio::select! {
                _ = sleep(Duration::from_millis(650)) => {}
                _ = st.book_sub_notify.notified() => {}
            }
        } else {
            tokio::select! {
                _ = sleep(Duration::from_millis(500)) => {}
                _ = st.book_sub_notify.notified() => {}
            }
        }
    }
}

async fn phoenix_trades_loop(st: Arc<EngineState>) {
    loop {
        let active_phx: Vec<String> = st
            .coin_meta
            .iter()
            .filter(|m| m.exec_venue == "phoenix" && st.is_active_sub(m.key()))
            .map(|m| m.key().clone())
            .collect();
        for coin in active_phx {
            let _ = fetch_phoenix_trades_once(&st, &coin).await;
        }
        sleep(Duration::from_millis(650)).await;
    }
}
