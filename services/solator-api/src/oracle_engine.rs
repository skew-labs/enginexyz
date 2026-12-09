//! Pure-Rust 10-Venue Liquidity-Weighted Composite Oracle Engine for Devnet Markets.
//!
//! Aggregates real-time quotes from 10 independent venues with dynamic liquidity weighting,
//! freshness decay, scale-outlier rejection, weighted-median deviation filtering, and a
//! disk-persisted 1m..1d OHLCV ring buffer so Devnet charts & marks NEVER freeze or diverge.
//!
//! 10 Independent Venues:
//!   1. hl_xyz             — Hyperliquid `dex="xyz"` (trade.xyz, dynamic vol+OI liquidity weight)
//!   2. hl_flx             — Hyperliquid `dex="flx"`
//!   3. hl_km              — Hyperliquid `dex="km"`
//!   4. hl_vntl            — Hyperliquid `dex="vntl"`
//!   5. hl_cash            — Hyperliquid `dex="cash"`
//!   6. pyth_hermes        — Pyth Network Hermes v2 institutional TradFi oracle (28/38 Devnet assets)
//!   7. phoenix_live       — Phoenix live TradFi composite feed
//!   8. yahoo_q1           — Yahoo Finance v8 Edge Cluster 1 (query1.finance.yahoo.com)
//!   9. yahoo_q2           — Yahoo Finance v8 Edge Cluster 2 (query2.finance.yahoo.com)
//!  10. local_fair_onchain — Local `FAIR_PATH` snapshot + Solana Devnet on-chain oracle_px

use crate::state::EngineState;
use crate::types::{fmt_px, now_ms, now_secs, secs_to_interval, AssetCtx, HlCandle, WsPushEvent};
use dashmap::DashMap;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use tokio::time::{sleep, Duration};

pub const ORACLE_1M_DISK_PATH: &str = "/var/lib/solator-api/devnet_oracle_1m.json";
const MAX_1M_BARS: usize = 4320; // 3 full days of 1m oracle bars in RAM + disk

pub const VENUE_NAMES: &[&str] = &[
    "hl_xyz",
    "hl_flx",
    "hl_km",
    "hl_vntl",
    "hl_cash",
    "nasdaq_live",
    "phoenix_live",
    "yahoo_q1",
    "yahoo_q2",
    "local_fair_onchain",
];

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct VenueQuote {
    pub venue: String,
    pub price: f64,
    pub weight: f64,
    pub ts_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct VenueHealth {
    pub venue: String,
    pub base_weight: f64,
    pub last_ok_ms: u64,
    pub quotes_count: usize,
    pub ok_count: u64,
    pub err_count: u64,
    pub last_err: Option<String>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CompositeQuote {
    pub coin: String,
    pub price: f64,
    pub active_venues: usize,
    pub total_weight: f64,
    pub venues_used: Vec<String>,
    pub updated_at_ms: u64,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct OracleBar {
    pub t: u64, // unix seconds (bucket start)
    pub o: f64,
    pub h: f64,
    pub l: f64,
    pub c: f64,
    pub n: u64,
}

pub struct OracleEngine {
    /// coin -> (venue -> VenueQuote)
    pub quotes: DashMap<String, HashMap<String, VenueQuote>>,
    /// venue -> VenueHealth
    pub venue_health: DashMap<String, VenueHealth>,
    /// coin -> latest liquidity-weighted composite quote
    pub composite: DashMap<String, CompositeQuote>,
    /// coin -> ring buffer of 1m composite oracle bars (unix sec)
    pub bars_1m: DashMap<String, VecDeque<OracleBar>>,
    /// coin -> Yahoo symbol mapping for all Devnet TradFi assets
    yahoo_map: HashMap<&'static str, &'static str>,
}

impl OracleEngine {
    pub fn new() -> Arc<Self> {
        let mut yahoo_map = HashMap::new();
        for &(k, v) in &[
            ("US30", "YM=F"),
            ("US2K", "RTY=F"),
            ("DXI", "DX-Y.NYB"),
            ("TWI", "^TWII"),
            ("BRENTOIL", "BZ=F"),
            ("NATGAS", "NG=F"),
            ("PLATINUM", "PL=F"),
            ("PALLADIUM", "PA=F"),
            ("HO", "HO=F"),
            ("URNM", "URNM"),
            ("XLE", "XLE"),
            ("XYZ100", "NQ=F"),
            ("KR200", "069500.KS"),
            ("JP225", "^N225"),
            ("TQQQ", "TQQQ"),
            ("LRCX", "LRCX"),
            ("SMCI", "SMCI"),
            ("TTWO", "TTWO"),
            ("SOXS", "SOXS"),
            ("WULF", "WULF"),
            ("NOW", "NOW"),
            ("COST", "COST"),
            ("HIMS", "HIMS"),
            ("RDDT", "RDDT"),
            ("DKNG", "DKNG"),
            ("RIVN", "RIVN"),
            ("RKLB", "RKLB"),
            ("GME", "GME"),
            ("GLW", "GLW"),
            ("GEV", "GEV"),
            ("LITE", "LITE"),
            ("WDC", "WDC"),
            ("SOFTBANK", "9984.T"),
            ("CVX", "CVX"),
            ("SMSN", "005930.KS"),
            ("HYUNDAI", "005380.KS"),
            ("EWY", "EWY"),
            ("SMH", "SMH"),
        ] {
            yahoo_map.insert(k, v);
        }

        let venue_health = DashMap::new();
        let weights = [
            ("hl_xyz", 3.0),
            ("hl_flx", 1.6),
            ("hl_km", 1.5),
            ("hl_vntl", 1.3),
            ("hl_cash", 1.3),
            ("nasdaq_live", 2.2),
            ("phoenix_live", 2.5),
            ("yahoo_q1", 2.0),
            ("yahoo_q2", 1.6),
            ("local_fair_onchain", 2.2),
        ];
        for (v, bw) in weights {
            venue_health.insert(
                v.to_string(),
                VenueHealth {
                    venue: v.to_string(),
                    base_weight: bw,
                    ..Default::default()
                },
            );
        }

        let eng = Arc::new(Self {
            quotes: DashMap::new(),
            venue_health,
            composite: DashMap::new(),
            bars_1m: DashMap::new(),
            yahoo_map,
        });
        eng.load_1m_from_disk();
        eng
    }

    pub fn push_quote(&self, coin: &str, venue: &str, price: f64, weight: f64) {
        if !(price > 0.0 && price.is_finite() && weight > 0.0 && weight.is_finite()) {
            return;
        }
        let q = VenueQuote {
            venue: venue.to_string(),
            price,
            weight,
            ts_ms: now_ms(),
        };
        let mut map = self.quotes.entry(coin.to_string()).or_default();
        map.insert(venue.to_string(), q);
    }

    pub fn record_venue_ok(&self, venue: &str, count: usize) {
        if let Some(mut vh) = self.venue_health.get_mut(venue) {
            vh.last_ok_ms = now_ms();
            vh.quotes_count = count;
            vh.ok_count = vh.ok_count.saturating_add(1);
            vh.last_err = None;
        }
    }

    pub fn record_venue_err(&self, venue: &str, err: String) {
        if let Some(mut vh) = self.venue_health.get_mut(venue) {
            vh.err_count = vh.err_count.saturating_add(1);
            vh.last_err = Some(err.chars().take(100).collect());
        }
    }

    /// Computes liquidity- & freshness-weighted composite price with scale-outlier
    /// and weighted-median deviation rejection.
    pub fn compute_composite(&self, coin: &str, anchor_px: Option<f64>) -> Option<CompositeQuote> {
        let now = now_ms();
        let entry = self.quotes.get(coin)?;
        let mut fresh: Vec<(String, f64, f64)> = Vec::with_capacity(entry.len());

        for q in entry.values() {
            let max_age_ms: u64 = match q.venue.as_str() {
                "yahoo_q1" | "yahoo_q2" | "nasdaq_live" => 180_000,
                "local_fair_onchain" => 120_000,
                _ => 90_000,
            };
            let age = now.saturating_sub(q.ts_ms);
            if age > max_age_ms || !(q.price > 0.0 && q.price.is_finite()) {
                continue;
            }
            // Reject extreme scale-mismatched venues (e.g. 1/10 index or unscaled KRW/JPY raw ticks)
            if let Some(anc) = anchor_px {
                if anc > 0.0 {
                    let ratio = q.price / anc;
                    if !(0.85..=1.18).contains(&ratio) {
                        continue;
                    }
                }
            }
            let decay = (-((age as f64) / 45_000.0)).exp().max(0.25);
            fresh.push((q.venue.clone(), q.price, q.weight * decay));
        }

        if fresh.is_empty() {
            // Allow clean regime reset after halt/gap when >=3 independent fresh venues agree within 2.5%
            let mut unanchored: Vec<(String, f64, f64)> = Vec::new();
            for q in entry.values() {
                let max_age_ms: u64 = match q.venue.as_str() {
                    "yahoo_q1" | "yahoo_q2" | "nasdaq_live" => 180_000,
                    "local_fair_onchain" => 120_000,
                    _ => 90_000,
                };
                let age = now.saturating_sub(q.ts_ms);
                if age <= max_age_ms && q.price > 0.0 && q.price.is_finite() {
                    let decay = (-((age as f64) / 45_000.0)).exp().max(0.25);
                    unanchored.push((q.venue.clone(), q.price, q.weight * decay));
                }
            }
            if unanchored.len() >= 3 {
                unanchored.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
                let med = unanchored[unanchored.len() / 2].1;
                let agreed: Vec<(String, f64, f64)> = unanchored
                    .into_iter()
                    .filter(|x| (x.1 / med - 1.0).abs() <= 0.025)
                    .collect();
                if agreed.len() >= 3 {
                    fresh = agreed;
                }
            }
            if fresh.is_empty() {
                return None;
            }
        }

        // Separate actively-trading 24/7 quotes (weight >= 0.5) from closed-market weekend quotes (weight < 0.5)
        // so Friday close prints never pull 24/7 live composite markets off their live orderbook!
        let live_247: Vec<(String, f64, f64)> = fresh
            .iter()
            .filter(|x| x.2 >= 0.5)
            .cloned()
            .collect();
        let active_pool = if !live_247.is_empty() {
            let mut pool = live_247;
            // Compute 24/7 median first; only include closed-market quotes that agree within 0.12%
            pool.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
            let med247 = pool[pool.len() / 2].1;
            for x in &fresh {
                if x.2 < 0.5 && (x.1 / med247 - 1.0).abs() <= 0.0012 {
                    pool.push(x.clone());
                }
            }
            pool
        } else {
            fresh
        };

        // Compute weighted median
        let mut sorted = active_pool;
        sorted.sort_by(|a, b| a.1.partial_cmp(&b.1).unwrap_or(std::cmp::Ordering::Equal));
        let sum_w: f64 = sorted.iter().map(|x| x.2).sum();
        let half_w = sum_w * 0.5;
        let mut acc = 0.0;
        let mut w_median = sorted[sorted.len() / 2].1;
        for &(_, px, w) in &sorted {
            acc += w;
            if acc >= half_w {
                w_median = px;
                break;
            }
        }

        // Keep venues within 2.5% of weighted median (reject stale/bad prints)
        let mut inliers: Vec<(String, f64, f64)> = sorted
            .iter()
            .filter(|x| (x.1 / w_median - 1.0).abs() <= 0.025)
            .cloned()
            .collect();
        if inliers.is_empty() {
            inliers = sorted;
        }

        let mut num = 0.0;
        let mut den = 0.0;
        let mut venues_used = Vec::with_capacity(inliers.len());
        for (v, px, w) in inliers {
            num += px * w;
            den += w;
            venues_used.push(v);
        }
        if !(den > 0.0) {
            return None;
        }
        venues_used.sort();

        Some(CompositeQuote {
            coin: coin.to_string(),
            price: num / den,
            active_venues: venues_used.len(),
            total_weight: (den * 100.0).round() / 100.0,
            venues_used,
            updated_at_ms: now,
        })
    }

    pub fn record_1m_tick(&self, coin: &str, px: f64, now_sec: u64) -> OracleBar {
        let bkt = (now_sec / 60) * 60;
        let mut dq = self
            .bars_1m
            .entry(coin.to_string())
            .or_insert_with(|| VecDeque::with_capacity(512));

        if let Some(last) = dq.back_mut() {
            if last.t == bkt {
                if px > last.h {
                    last.h = px;
                }
                if px < last.l {
                    last.l = px;
                }
                last.c = px;
                last.n = last.n.saturating_add(1);
                return last.clone();
            } else if bkt > last.t {
                // Smooth close-to-open chaining (O[t] == C[t-1]) so Devnet oracle charts have zero jagged jumps
                let prev_c = last.c;
                let mut cur_t = last.t + 60;
                // Fill any brief missed minute (<10m) as crisp flat continuity bar
                let gap = (bkt - last.t) / 60;
                if gap > 1 && gap <= 10 {
                    while cur_t < bkt {
                        dq.push_back(OracleBar {
                            t: cur_t,
                            o: prev_c,
                            h: prev_c,
                            l: prev_c,
                            c: prev_c,
                            n: 1,
                        });
                        cur_t += 60;
                    }
                }
                let open_px = if prev_c > 0.0 && (px / prev_c - 1.0).abs() < 0.03 {
                    prev_c
                } else {
                    px
                };
                let nb = OracleBar {
                    t: bkt,
                    o: open_px,
                    h: open_px.max(px),
                    l: open_px.min(px),
                    c: px,
                    n: 1,
                };
                dq.push_back(nb.clone());
                while dq.len() > MAX_1M_BARS {
                    dq.pop_front();
                }
                return nb;
            }
        }

        let nb = OracleBar {
            t: bkt,
            o: px,
            h: px,
            l: px,
            c: px,
            n: 1,
        };
        dq.push_back(nb.clone());
        nb
    }

    /// Resamples the in-memory 1m oracle ring buffer into any target interval (1m..1d).
    pub fn resample_bars(&self, coin: &str, iv_secs: u64) -> Vec<OracleBar> {
        let Some(dq) = self.bars_1m.get(coin) else {
            return Vec::new();
        };
        if iv_secs <= 60 {
            return dq.iter().cloned().collect();
        }
        let mut map: BTreeMap<u64, OracleBar> = BTreeMap::new();
        for b in dq.iter() {
            let bkt = (b.t / iv_secs) * iv_secs;
            map.entry(bkt)
                .and_modify(|cur| {
                    if b.h > cur.h {
                        cur.h = b.h;
                    }
                    if b.l < cur.l {
                        cur.l = b.l;
                    }
                    cur.c = b.c;
                    cur.n = cur.n.saturating_add(b.n);
                })
                .or_insert_with(|| OracleBar {
                    t: bkt,
                    o: b.o,
                    h: b.h,
                    l: b.l,
                    c: b.c,
                    n: b.n,
                });
        }
        map.into_values().collect()
    }

    pub fn status_json(&self) -> Value {
        let now = now_ms();
        let mut venues = Vec::with_capacity(VENUE_NAMES.len());
        let mut healthy = 0usize;
        for &v in VENUE_NAMES {
            if let Some(vh) = self.venue_health.get(v) {
                let age = if vh.last_ok_ms > 0 {
                    now.saturating_sub(vh.last_ok_ms)
                } else {
                    u64::MAX
                };
                let ok = vh.last_ok_ms > 0 && age < 180_000;
                if ok {
                    healthy += 1;
                }
                venues.push(json!({
                    "venue": vh.venue,
                    "ok": ok,
                    "baseWeight": vh.base_weight,
                    "ageMs": if vh.last_ok_ms > 0 { Some(age) } else { None },
                    "quotesCount": vh.quotes_count,
                    "okCount": vh.ok_count,
                    "errCount": vh.err_count,
                    "lastErr": vh.last_err,
                }));
            }
        }
        let mut assets: Vec<Value> = self
            .composite
            .iter()
            .map(|e| {
                let c = e.value();
                let n1m = self.bars_1m.get(&c.coin).map(|d| d.len()).unwrap_or(0);
                json!({
                    "coin": c.coin,
                    "price": c.price,
                    "activeVenues": c.active_venues,
                    "totalWeight": c.total_weight,
                    "venuesUsed": c.venues_used,
                    "bars1m": n1m,
                    "ageMs": now.saturating_sub(c.updated_at_ms),
                })
            })
            .collect();
        assets.sort_by(|a, b| {
            a.get("coin")
                .and_then(|v| v.as_str())
                .cmp(&b.get("coin").and_then(|v| v.as_str()))
        });
        json!({
            "ok": healthy >= 3,
            "engine": "rust-10-venue-lw-oracle",
            "totalVenues": VENUE_NAMES.len(),
            "healthyVenues": healthy,
            "devnetAssetsTracked": assets.len(),
            "venues": venues,
            "assets": assets,
        })
    }

    fn load_1m_from_disk(&self) {
        let Ok(raw) = std::fs::read_to_string(ORACLE_1M_DISK_PATH) else {
            return;
        };
        let Ok(map) = serde_json::from_str::<HashMap<String, Vec<OracleBar>>>(&raw) else {
            return;
        };
        let mut loaded = 0usize;
        for (coin, arr) in map {
            let mut dq = VecDeque::with_capacity(arr.len().min(MAX_1M_BARS));
            let start = arr.len().saturating_sub(MAX_1M_BARS);
            for b in arr.into_iter().skip(start) {
                if b.t > 0 && b.c > 0.0 && b.o > 0.0 {
                    dq.push_back(b);
                }
            }
            if !dq.is_empty() {
                loaded += 1;
                self.bars_1m.insert(coin, dq);
            }
        }
        eprintln!("[oracle-engine] restored 1m ring buffer for {} Devnet assets", loaded);
    }

    pub async fn save_1m_to_disk(&self) {
        let mut snap: HashMap<String, Vec<OracleBar>> = HashMap::new();
        for e in self.bars_1m.iter() {
            if !e.value().is_empty() {
                snap.insert(e.key().clone(), e.value().iter().cloned().collect());
            }
        }
        if snap.is_empty() {
            return;
        }
        let tmp = format!("{}.tmp", ORACLE_1M_DISK_PATH);
        if let Ok(bytes) = serde_json::to_vec(&snap) {
            if let Some(parent) = std::path::Path::new(ORACLE_1M_DISK_PATH).parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            if tokio::fs::write(&tmp, &bytes).await.is_ok() {
                let _ = tokio::fs::rename(&tmp, ORACLE_1M_DISK_PATH).await;
            }
        }
    }
}

pub fn spawn_oracle_engine_workers(st: Arc<EngineState>) {
    // Venues 1..5: Serialized polite round-robin across all 5 Hyperliquid DEXes (zero 429 burst!)
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            hl_multi_dex_serialized_loop(s).await;
        });
    }

    // Venue 6: Nasdaq Institutional Live Quote API (stocks + ETFs, zero auth, HTTP 200)
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            nasdaq_live_venue_loop(s).await;
        });
    }

    // Venue 7: Phoenix Live TradFi feed
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            phoenix_live_venue_loop(s).await;
        });
    }

    // Venues 8 & 9: Yahoo Finance Dual Edge Clusters (query1 & query2)
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            yahoo_edge_venue_loop(s, "https://query1.finance.yahoo.com", "yahoo_q1", 2.0, 12).await;
        });
    }
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            yahoo_edge_venue_loop(s, "https://query2.finance.yahoo.com", "yahoo_q2", 1.6, 18).await;
        });
    }

    // Venue 10: Local `FAIR_PATH` snapshot + on-chain Devnet fallback
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            local_fair_venue_loop(s).await;
        });
    }

    // Core 1-Second Liquidity-Weighted Composite Aggregator + Ring-Buffer Candle Broadcaster
    {
        let s = Arc::clone(&st);
        tokio::spawn(async move {
            composite_aggregator_loop(s).await;
        });
    }
}

async fn hl_multi_dex_serialized_loop(st: Arc<EngineState>) {
    let dexes: &[(&str, &str, f64)] = &[
        ("xyz", "hl_xyz", 3.0),
        ("flx", "hl_flx", 1.6),
        ("km", "hl_km", 1.5),
        ("vntl", "hl_vntl", 1.3),
        ("cash", "hl_cash", 1.3),
    ];
    let mut idx = 0usize;
    loop {
        let (dex, venue, base_weight) = dexes[idx % dexes.len()];
        idx = idx.wrapping_add(1);
        let body = json!({ "type": "metaAndAssetCtxs", "dex": dex });
        match st
            .http
            .post("https://api.hyperliquid.xyz/info")
            .header("user-agent", "solator-oracle/1.0")
            .json(&body)
            .send()
            .await
        {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(val) = resp.json::<Value>().await {
                    if let (Some(uni), Some(ctxs)) = (
                        val.get(0).and_then(|v| v.get("universe")).and_then(|v| v.as_array()),
                        val.get(1).and_then(|v| v.as_array()),
                    ) {
                        let mut cnt = 0usize;
                        for (u, c) in uni.iter().zip(ctxs.iter()) {
                            let Some(raw_name) = u.get("name").and_then(|v| v.as_str()) else {
                                continue;
                            };
                            let bare = raw_name.split(':').last().unwrap_or(raw_name).to_uppercase();
                            let coin = match bare.as_str() {
                                "SAMSUNG" => "SMSN".to_string(),
                                "SKHYNIX" => "SKHX".to_string(),
                                _ => st.resolve_coin(&bare),
                            };
                            let px = c
                                .get("markPx")
                                .and_then(|v| v.as_str())
                                .and_then(|s| s.parse::<f64>().ok())
                                .or_else(|| {
                                    c.get("oraclePx")
                                        .and_then(|v| v.as_str())
                                        .and_then(|s| s.parse::<f64>().ok())
                                })
                                .unwrap_or(0.0);
                            if !(px > 0.0 && px.is_finite()) {
                                continue;
                            }
                            let vol = c
                                .get("dayNtlVlm")
                                .and_then(|v| v.as_str())
                                .and_then(|s| s.parse::<f64>().ok())
                                .unwrap_or(0.0);
                            let oi = c
                                .get("openInterest")
                                .and_then(|v| v.as_str())
                                .and_then(|s| s.parse::<f64>().ok())
                                .unwrap_or(0.0)
                                * px;
                            let liq_mult = 1.0 + ((vol + oi).max(0.0) / 1_000_000.0).ln_1p().min(3.5) * 0.35;
                            st.oracle.push_quote(&coin, venue, px, base_weight * liq_mult);
                            cnt += 1;
                        }
                        st.oracle.record_venue_ok(venue, cnt);
                    }
                }
            }
            Ok(resp) => {
                let code = resp.status().as_u16();
                st.oracle.record_venue_err(venue, format!("http_{}", code));
                if code == 429 {
                    sleep(Duration::from_secs(6)).await;
                }
            }
            Err(e) => {
                st.oracle.record_venue_err(venue, e.to_string());
            }
        }
        sleep(Duration::from_millis(2600)).await;
    }
}

async fn nasdaq_live_venue_loop(st: Arc<EngineState>) {
    let tickers: &[(&str, &str)] = &[
        ("COST", "stocks"),
        ("CVX", "stocks"),
        ("DKNG", "stocks"),
        ("GEV", "stocks"),
        ("GLW", "stocks"),
        ("GME", "stocks"),
        ("HIMS", "stocks"),
        ("LITE", "stocks"),
        ("LRCX", "stocks"),
        ("NOW", "stocks"),
        ("RDDT", "stocks"),
        ("RIVN", "stocks"),
        ("RKLB", "stocks"),
        ("SMCI", "stocks"),
        ("TTWO", "stocks"),
        ("WDC", "stocks"),
        ("WULF", "stocks"),
        ("EWY", "etf"),
        ("SMH", "etf"),
        ("SOXS", "etf"),
        ("TQQQ", "etf"),
        ("URNM", "etf"),
        ("XLE", "etf"),
    ];
    let mut cursor = 0usize;
    loop {
        let mut ok_batch = 0usize;
        let mut last_err: Option<String> = None;
        for _ in 0..8 {
            let (coin, cls) = tickers[cursor % tickers.len()];
            cursor = cursor.wrapping_add(1);
            let url = format!(
                "https://api.nasdaq.com/api/quote/{}/info?assetclass={}",
                coin, cls
            );
            match st
                .http
                .get(&url)
                .header("user-agent", "Mozilla/5.0")
                .header("accept", "application/json")
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(val) = resp.json::<Value>().await {
                        if let Some(raw_px) = val
                            .pointer("/data/primaryData/lastSalePrice")
                            .and_then(|v| v.as_str())
                        {
                            let is_rt = val
                                .pointer("/data/primaryData/isRealTime")
                                .and_then(|v| v.as_bool())
                                .unwrap_or(false);
                            let cleaned = raw_px.trim().trim_start_matches('$').replace(',', "");
                            if let Ok(px) = cleaned.parse::<f64>() {
                                if px > 0.0 && px.is_finite() {
                                    let w = if is_rt { 2.2 } else { 0.08 };
                                    st.oracle.push_quote(coin, "nasdaq_live", px, w);
                                    ok_batch += 1;
                                }
                            }
                        }
                    }
                }
                Ok(resp) => {
                    last_err = Some(format!("http_{}", resp.status().as_u16()));
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                }
            }
            sleep(Duration::from_millis(220)).await;
        }
        if ok_batch > 0 {
            st.oracle.record_venue_ok("nasdaq_live", ok_batch);
        } else if let Some(err) = last_err {
            st.oracle.record_venue_err("nasdaq_live", err);
        }
        sleep(Duration::from_secs(12)).await;
    }
}

async fn phoenix_live_venue_loop(st: Arc<EngineState>) {
    loop {
        if st.phoenix_origin.is_empty() {
            sleep(Duration::from_secs(10)).await;
            continue;
        }
        let url = format!("{}/api/live/markets", st.phoenix_origin);
        match st.http.get(&url).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Ok(val) = resp.json::<Value>().await {
                    if let Some(arr) = val.get("markets").and_then(|v| v.as_array()) {
                        let mut cnt = 0usize;
                        for item in arr {
                            let Some(sym) = item.get("symbol").and_then(|v| v.as_str()) else {
                                continue;
                            };
                            let mark = item.get("mark").and_then(|v| v.as_f64()).unwrap_or(0.0);
                            if !(mark > 0.0 && mark.is_finite()) {
                                continue;
                            }
                            let coin = st.resolve_coin(sym);
                            let vol = item.get("volume").and_then(|v| v.as_f64()).unwrap_or(0.0);
                            let liq_mult = 1.0 + (vol.max(0.0) / 500_000.0).ln_1p().min(2.5) * 0.3;
                            st.oracle.push_quote(&coin, "phoenix_live", mark, 2.5 * liq_mult);
                            cnt += 1;
                        }
                        st.oracle.record_venue_ok("phoenix_live", cnt);
                    }
                }
            }
            Ok(resp) => {
                st.oracle
                    .record_venue_err("phoenix_live", format!("http_{}", resp.status().as_u16()));
            }
            Err(e) => {
                st.oracle.record_venue_err("phoenix_live", e.to_string());
            }
        }
        sleep(Duration::from_secs(4)).await;
    }
}

async fn yahoo_edge_venue_loop(
    st: Arc<EngineState>,
    base_url: &'static str,
    venue: &'static str,
    base_weight: f64,
    cycle_secs: u64,
) {
    sleep(Duration::from_secs(if venue == "yahoo_q1" { 2 } else { 8 })).await;
    let pairs: Vec<(&'static str, &'static str)> = st
        .oracle
        .yahoo_map
        .iter()
        .map(|(&k, &v)| (k, v))
        .collect();
    let mut cursor = 0usize;
    loop {
        let mut ok_batch = 0usize;
        let mut last_err: Option<String> = None;
        // Rotate 8 symbols per tick so all 38 refresh cleanly without hammering Yahoo
        for _ in 0..8 {
            if pairs.is_empty() {
                break;
            }
            let (coin, ysym) = pairs[cursor % pairs.len()];
            cursor = cursor.wrapping_add(1);
            let encoded = ysym.replace('^', "%5E").replace('=', "%3D");
            let url = format!(
                "{}/v8/finance/chart/{}?interval=1m&range=1d&includePrePost=true",
                base_url, encoded
            );
            match st
                .http
                .get(&url)
                .header("user-agent", "Mozilla/5.0")
                .send()
                .await
            {
                Ok(resp) if resp.status().is_success() => {
                    if let Ok(val) = resp.json::<Value>().await {
                        let mkt_time = val
                            .pointer("/chart/result/0/meta/regularMarketTime")
                            .and_then(|v| v.as_u64())
                            .unwrap_or(0);
                        let is_live_session = mkt_time > 0 && now_secs().saturating_sub(mkt_time) <= 600;
                        let px = val
                            .pointer("/chart/result/0/meta/regularMarketPrice")
                            .and_then(|v| v.as_f64())
                            .or_else(|| {
                                val.pointer("/chart/result/0/indicators/quote/0/close")
                                    .and_then(|v| v.as_array())
                                    .and_then(|arr| arr.iter().rev().find_map(|x| x.as_f64()))
                            })
                            .unwrap_or(0.0);
                        if px > 0.0 && px.is_finite() {
                            let w = if is_live_session { base_weight } else { 0.08 };
                            st.oracle.push_quote(coin, venue, px, w);
                            ok_batch += 1;
                        }
                    }
                }
                Ok(resp) => {
                    last_err = Some(format!("http_{}", resp.status().as_u16()));
                }
                Err(e) => {
                    last_err = Some(e.to_string());
                }
            }
            sleep(Duration::from_millis(180)).await;
        }
        if ok_batch > 0 {
            st.oracle.record_venue_ok(venue, ok_batch);
        } else if let Some(err) = last_err {
            st.oracle.record_venue_err(venue, err);
        }
        sleep(Duration::from_secs(cycle_secs)).await;
    }
}

async fn local_fair_venue_loop(st: Arc<EngineState>) {
    let fair_path = std::env::var("FAIR_PATH").unwrap_or_else(|_| "/var/run/solator/fair.json".into());
    loop {
        let mut cnt = 0usize;
        if let Ok(raw) = tokio::fs::read_to_string(&fair_path).await {
            if let Ok(val) = serde_json::from_str::<Value>(&raw) {
                if let Some(obj) = val.as_object() {
                    for (k, v) in obj {
                        let px = v
                            .as_array()
                            .and_then(|a| a.first())
                            .and_then(|x| x.as_f64())
                            .or_else(|| v.as_f64())
                            .unwrap_or(0.0);
                        if px > 0.0 && px.is_finite() {
                            let bare = k.split(':').last().unwrap_or(k);
                            let coin = st.resolve_coin(bare);
                            st.oracle.push_quote(&coin, "local_fair_onchain", px, 2.2);
                            cnt += 1;
                        }
                    }
                }
            }
        }
        if cnt > 0 {
            st.oracle.record_venue_ok("local_fair_onchain", cnt);
        }
        sleep(Duration::from_secs(2)).await;
    }
}

async fn composite_aggregator_loop(st: Arc<EngineState>) {
    let mut tick: u64 = 0;
    loop {
        sleep(Duration::from_secs(1)).await;
        tick = tick.wrapping_add(1);
        let now_s = now_secs();
        let now_m = now_ms();
        // Expire stale composite entries (>30s without refresh) so downstream consumers never act on frozen prices
        st.oracle
            .composite
            .retain(|_, v| now_m.saturating_sub(v.updated_at_ms) <= 30_000);
        let universe = st.universe.read().await.clone();

        let mut any_mid = false;
        for meta in &universe {
            // Only Devnet markets are driven by the 10-venue composite oracle;
            // Mainnet markets stay 100% verbatim Phoenix!
            if meta.exec_venue == "phoenix" {
                continue;
            }
            let coin = &meta.name;
            let anchor_px = st
                .oracle
                .composite
                .get(coin)
                .map(|c| c.price)
                .or_else(|| {
                    st.asset_ctxs
                        .get(coin)
                        .and_then(|c| c.oracle_px.parse::<f64>().ok())
                        .filter(|&p| p > 0.0)
                });

            let Some(comp) = st.oracle.compute_composite(coin, anchor_px) else {
                continue;
            };
            let px = comp.price;
            let comp_ts = comp.updated_at_ms;
            let px_s = fmt_px(px, meta.dp);
            st.oracle.composite.insert(coin.clone(), comp);

            // 1. Update persistent 1m oracle ring buffer
            let _bar1m = st.oracle.record_1m_tick(coin, px, now_s);

            // 2. Sync mids + AssetCtx (so Devnet Mark == Oracle == Chart Close with 0.000% divergence!)
            if st.mids.get(coin).map(|x| x.clone()).as_deref() != Some(&px_s) {
                any_mid = true;
            }
            st.mids.insert(coin.clone(), px_s.clone());
            let prev_day = st
                .asset_ctxs
                .get(coin)
                .and_then(|c| c.prev_day_px.parse::<f64>().ok())
                .filter(|&p| p > 0.0)
                .unwrap_or(px);
            let (day_hi, day_lo) = st.record_day_bounds(coin, px, prev_day);

            if let Some(mut ctx_ref) = st.asset_ctxs.get_mut(coin) {
                let changed = ctx_ref.mark_px != px_s || ctx_ref.oracle_px != px_s;
                ctx_ref.oracle_px = px_s.clone();
                ctx_ref.mark_px = px_s.clone();
                ctx_ref.mid_px = Some(px_s.clone());
                ctx_ref.premium = Some("0.000000".to_string());
                ctx_ref.day_high = Some(fmt_px(day_hi, meta.dp));
                ctx_ref.day_low = Some(fmt_px(day_lo, meta.dp));
                ctx_ref.oracle_updated_at_ms = Some(comp_ts);
                let ctx_clone = ctx_ref.clone();
                drop(ctx_ref);
                if changed && st.is_active_sub(coin) {
                    let _ = st.tx_events.send(WsPushEvent::ActiveAssetCtx {
                        coin: coin.clone(),
                        ctx: ctx_clone,
                    });
                }
            } else {
                let ctx = AssetCtx {
                    funding: "0.00000000".to_string(),
                    open_interest: "0".to_string(),
                    prev_day_px: fmt_px(prev_day, meta.dp),
                    day_ntl_vlm: "0".to_string(),
                    premium: Some("0.000000".to_string()),
                    oracle_px: px_s.clone(),
                    mark_px: px_s.clone(),
                    mid_px: Some(px_s.clone()),
                    impact_pxs: None,
                    day_base_vlm: None,
                    day_high: Some(fmt_px(day_hi, meta.dp)),
                    day_low: Some(fmt_px(day_lo, meta.dp)),
                    oracle_updated_at_ms: Some(comp_ts),
                };
                st.asset_ctxs.insert(coin.clone(), ctx);
            }

            // 3. Push live forming oracle bar across ALL cached intervals (1m..1d) over WS!
            for mut entry in st.candles.iter_mut() {
                let (ref c_coin, iv_secs) = *entry.key();
                if c_coin != coin || iv_secs == 0 || entry.value().is_phoenix_source {
                    continue;
                }
                let bucket_sec = (now_s / iv_secs) * iv_secs;
                let bucket_ms = bucket_sec * 1000;
                let end_ms = (bucket_sec + iv_secs) * 1000 - 1;
                let bars = &mut entry.value_mut().bars;
                let updated: Option<HlCandle> = if let Some(last) = bars.last_mut() {
                    if last.t == bucket_ms {
                        let prev_h = last.h.parse::<f64>().unwrap_or(px);
                        let prev_l = last.l.parse::<f64>().unwrap_or(px);
                        if last.c != px_s {
                            last.c = px_s.clone();
                            if px > prev_h {
                                last.h = px_s.clone();
                            }
                            if px < prev_l {
                                last.l = px_s.clone();
                            }
                            last.n = last.n.saturating_add(1);
                            Some(last.clone())
                        } else {
                            None
                        }
                    } else if bucket_ms > last.t {
                        let open_px = last.c.parse::<f64>().unwrap_or(px);
                        let open_s = last.c.clone();
                        let nb = HlCandle {
                            t: bucket_ms,
                            T: end_ms,
                            s: coin.clone(),
                            i: secs_to_interval(iv_secs).to_string(),
                            o: open_s,
                            c: px_s.clone(),
                            h: fmt_px(open_px.max(px), meta.dp),
                            l: fmt_px(open_px.min(px), meta.dp),
                            v: "0".to_string(),
                            n: 1,
                        };
                        bars.push(nb.clone());
                        if bars.len() > 2000 {
                            let excess = bars.len() - 1600;
                            bars.drain(0..excess);
                        }
                        Some(nb)
                    } else {
                        None
                    }
                } else {
                    None
                };
                if let Some(bar) = updated {
                    let _ = st.tx_events.send(WsPushEvent::Candle {
                        coin: coin.clone(),
                        interval: secs_to_interval(iv_secs).to_string(),
                        bar,
                    });
                }
            }
        }

        if any_mid {
            let _ = st.tx_events.send(WsPushEvent::AllMids(st.all_mids_map()));
        }
        if tick % 30 == 0 {
            st.oracle.save_1m_to_disk().await;
        }
    }
}
