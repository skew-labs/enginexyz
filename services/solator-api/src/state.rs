use crate::catalog::load_markets_from_disk;
use crate::decoder::DecodedFastMaker;
use crate::types::{
    fmt_px, now_ms, secs_to_interval, AssetCtx, CachedCandleSeries, HlCandle, HlTrade,
    L2BookSnapshot, L2Level, MarketMeta, WsPushEvent,
};
use dashmap::{DashMap, DashSet};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::sync::{broadcast, Notify, RwLock};

pub const UI_ORIGIN_DEFAULT: &str = "http://127.0.0.1:3200";
pub const PHOENIX_ORIGIN_DEFAULT: &str = "";
pub const BRIDGE_ORIGIN_DEFAULT: &str = "http://127.0.0.1:19991";
pub const RPC_PRIMARY_DEFAULT: &str = "http://127.0.0.1:8896";
pub const RPC_FALLBACK_DEFAULT: &str = "http://127.0.0.1:8898";
pub const TX_RELAY_DEFAULT: &str = "http://127.0.0.1:8897";
pub const MARKETS_JSON_DEFAULT: &str = "config/markets.json";
pub const STATE_JSON_DEFAULT: &str = "config/state-v2.json";
pub const DATA_DIR_DEFAULT: &str = "/var/lib/solator-ui";
pub const POINTS_JSON_DEFAULT: &str = "config/points.json";
pub const SNAPSHOT_PATH_DEFAULT: &str = "/var/lib/solator-api/state_snapshot.json";
pub const SOLATOR_PROGRAM_ID: &str = "GzQXmUPcMQpRPvWs5XzVP72bfD5Hm9jnM9ZWNs49MPJz";

#[derive(Serialize, Deserialize, Default)]
struct DiskSnapshot {
    at_ms: u64,
    universe: Vec<MarketMeta>,
    asset_ctxs: HashMap<String, AssetCtx>,
    mids: HashMap<String, String>,
    books: HashMap<String, L2BookSnapshot>,
}

pub struct EngineState {
    pub started_ms: u64,
    pub ui_origin: String,
    pub phoenix_origin: String,
    pub bridge_origin: String,
    pub rpc_primary: String,
    pub rpc_fallback: String,
    pub tx_relay: String,
    pub markets_json_path: String,
    pub state_json_path: String,
    pub data_dir: String,
    pub points_json_path: String,
    pub snapshot_path: String,
    pub http: reqwest::Client,
    pub stream_http: reqwest::Client,

    pub current_slot: AtomicU64,
    pub devnet_ws_connected: AtomicBool,
    pub devnet_ws_events: AtomicU64,
    pub devnet_ws_last_event_ms: AtomicU64,
    pub phx_catalog_ready: AtomicBool,
    pub universe: RwLock<Vec<MarketMeta>>,
    pub coin_meta: DashMap<String, MarketMeta>,
    pub market_pk_to_coin: DashMap<String, String>,
    pub alias_map: DashMap<String, String>,
    pub asset_ctxs: DashMap<String, AssetCtx>,
    pub mids: DashMap<String, String>,
    pub day_bounds: DashMap<String, (f64, f64, f64)>, // coin -> (open_prev, high, low)
    pub books: DashMap<String, L2BookSnapshot>,
    pub trades: DashMap<String, VecDeque<HlTrade>>,
    pub candles: DashMap<(String, u64), CachedCandleSeries>,
    pub mode_candles: DashMap<(String, u64, String), CachedCandleSeries>,
    pub mark_ring: DashMap<String, VecDeque<(u64, f64, f64, f64, f64)>>,
    pub index_ring: DashMap<String, VecDeque<(u64, f64, f64, f64, f64)>>,
    pub last_ring: DashMap<String, VecDeque<(u64, f64, f64, f64, f64)>>,
    pub house_makers: DashMap<String, Vec<DecodedFastMaker>>, // market_pk -> makers
    pub house_users: RwLock<HashSet<String>>,
    pub leaderboard_cache: DashMap<String, Value>, // window -> response json
    pub points_cache: RwLock<Option<Value>>,
    pub phx_live_raw: DashMap<String, Value>,
    pub devnet_raw_b64: DashMap<String, String>,

    pub book_subs: DashMap<String, AtomicUsize>,
    pub trade_subs: DashMap<String, AtomicUsize>,
    pub phx_book_inflight: DashSet<String>,
    pub book_sub_notify: Notify,
    pub ws_clients: AtomicUsize,
    pub tx_events: broadcast::Sender<WsPushEvent>,
    pub oracle: Arc<crate::oracle_engine::OracleEngine>,
}

impl EngineState {
    pub fn new() -> Arc<Self> {
        let ui_origin = std::env::var("SOLATOR_UI_ORIGIN").unwrap_or_else(|_| UI_ORIGIN_DEFAULT.into());
        let phoenix_origin =
            std::env::var("PHOENIX_UPSTREAM_ORIGIN").unwrap_or_else(|_| PHOENIX_ORIGIN_DEFAULT.into());
        let bridge_origin =
            std::env::var("BRIDGE_ORIGIN").unwrap_or_else(|_| BRIDGE_ORIGIN_DEFAULT.into());
        let rpc_primary =
            std::env::var("SOLATOR_RPC_PRIMARY").unwrap_or_else(|_| RPC_PRIMARY_DEFAULT.into());
        let rpc_fallback =
            std::env::var("SOLATOR_RPC_FALLBACK").unwrap_or_else(|_| RPC_FALLBACK_DEFAULT.into());
        let tx_relay = std::env::var("SOLATOR_TX_RELAY").unwrap_or_else(|_| TX_RELAY_DEFAULT.into());
        let markets_json_path =
            std::env::var("SOLATOR_MARKETS_JSON").unwrap_or_else(|_| MARKETS_JSON_DEFAULT.into());
        let state_json_path =
            std::env::var("STATE_JSON").unwrap_or_else(|_| STATE_JSON_DEFAULT.into());
        let data_dir = std::env::var("DATA_DIR").unwrap_or_else(|_| DATA_DIR_DEFAULT.into());
        let points_json_path =
            std::env::var("SOLATOR_POINTS_JSON").unwrap_or_else(|_| POINTS_JSON_DEFAULT.into());
        let snapshot_path =
            std::env::var("SOLATOR_API_SNAPSHOT").unwrap_or_else(|_| SNAPSHOT_PATH_DEFAULT.into());

        let http = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(10))
            .pool_max_idle_per_host(32)
            .build()
            .expect("reqwest http client");

        let stream_http = reqwest::Client::builder()
            .connect_timeout(std::time::Duration::from_secs(6))
            .pool_max_idle_per_host(16)
            .build()
            .expect("reqwest stream client");

        let (tx_events, _) = broadcast::channel(4096);

        let st = Arc::new(Self {
            started_ms: now_ms(),
            ui_origin,
            phoenix_origin,
            bridge_origin,
            rpc_primary,
            rpc_fallback,
            tx_relay,
            markets_json_path,
            state_json_path,
            data_dir,
            points_json_path,
            snapshot_path,
            http,
            stream_http,
            current_slot: AtomicU64::new(0),
            devnet_ws_connected: AtomicBool::new(false),
            devnet_ws_events: AtomicU64::new(0),
            devnet_ws_last_event_ms: AtomicU64::new(0),
            phx_catalog_ready: AtomicBool::new(false),
            universe: RwLock::new(Vec::new()),
            coin_meta: DashMap::new(),
            market_pk_to_coin: DashMap::new(),
            alias_map: DashMap::new(),
            asset_ctxs: DashMap::new(),
            mids: DashMap::new(),
            day_bounds: DashMap::new(),
            books: DashMap::new(),
            trades: DashMap::new(),
            candles: DashMap::new(),
            mode_candles: DashMap::new(),
            mark_ring: DashMap::new(),
            index_ring: DashMap::new(),
            last_ring: DashMap::new(),
            house_makers: DashMap::new(),
            house_users: RwLock::new(HashSet::new()),
            leaderboard_cache: DashMap::new(),
            points_cache: RwLock::new(None),
            phx_live_raw: DashMap::new(),
            devnet_raw_b64: DashMap::new(),
            book_subs: DashMap::new(),
            trade_subs: DashMap::new(),
            phx_book_inflight: DashSet::new(),
            book_sub_notify: Notify::new(),
            ws_clients: AtomicUsize::new(0),
            tx_events,
            oracle: crate::oracle_engine::OracleEngine::new(),
        });

        st.load_disk_snapshot();
        st.reload_catalog_sync(&HashMap::new());
        st
    }

    /// True when the Devnet WebSocket `programSubscribe` mirror is connected and has received
    /// an on-chain update within the last 25 seconds (allows polling loops to step down to anti-entropy cadence).
    pub fn is_devnet_ws_fresh(&self) -> bool {
        if !self.devnet_ws_connected.load(Ordering::Relaxed) {
            return false;
        }
        let last = self.devnet_ws_last_event_ms.load(Ordering::Relaxed);
        last > 0 && now_ms().saturating_sub(last) < 25_000
    }

    pub fn reload_catalog_sync(&self, phx_live_by_sym: &HashMap<String, Value>) {
        let list = load_markets_from_disk(&self.markets_json_path, &self.state_json_path, phx_live_by_sym);
        if list.is_empty() {
            return;
        }
        for m in &list {
            self.coin_meta.insert(m.name.clone(), m.clone());
            self.market_pk_to_coin.insert(m.market_pubkey.clone(), m.name.clone());
            self.alias_map.insert(m.symbol.to_uppercase(), m.name.clone());
            if let Some(ref ps) = m.phoenix_symbol {
                self.alias_map.insert(ps.to_uppercase(), m.name.clone());
            }
        }
        if let Ok(mut guard) = self.universe.try_write() {
            *guard = list;
        }
    }

    pub async fn reload_catalog_async(&self, phx_live_by_sym: &HashMap<String, Value>) {
        let list = load_markets_from_disk(&self.markets_json_path, &self.state_json_path, phx_live_by_sym);
        if list.is_empty() {
            return;
        }
        for m in &list {
            let prev_was_phx = self
                .coin_meta
                .get(&m.name)
                .map(|old| old.exec_venue == "phoenix")
                .unwrap_or(false);
            if m.exec_venue == "phoenix" && !prev_was_phx {
                // Purge any stale Devnet book snapshot loaded before Phoenix catalog hydrated
                self.books.remove(&m.name);
            }
            self.coin_meta.insert(m.name.clone(), m.clone());
            self.market_pk_to_coin.insert(m.market_pubkey.clone(), m.name.clone());
            self.alias_map.insert(m.symbol.to_uppercase(), m.name.clone());
            if let Some(ref ps) = m.phoenix_symbol {
                self.alias_map.insert(ps.to_uppercase(), m.name.clone());
            }
        }
        let mut guard = self.universe.write().await;
        *guard = list;
        self.phx_catalog_ready.store(true, Ordering::Relaxed);
    }

    pub fn resolve_coin(&self, raw: &str) -> String {
        let mut s = raw.trim().to_uppercase();
        if let Some(stripped) = s.strip_suffix("-USDC") {
            s = stripped.to_string();
        }
        if let Some(mapped) = self.alias_map.get(&s) {
            return mapped.value().clone();
        }
        match s.as_str() {
            "SPY" => "SP500".into(),
            "WTIOIL" => "CL".into(),
            "EURUSD" => "EUR".into(),
            "GBPUSD" => "GBP".into(),
            "USDJPY" => "JPY".into(),
            "SKHY" => "SKHX".into(),
            _ => s,
        }
    }

    pub fn inc_sub(&self, coin_raw: &str, is_book: bool) {
        let coin = self.resolve_coin(coin_raw);
        let map = if is_book { &self.book_subs } else { &self.trade_subs };
        if let Some(entry) = map.get(&coin) {
            entry.fetch_add(1, Ordering::Relaxed);
        } else {
            map.insert(coin, AtomicUsize::new(1));
        }
        if is_book {
            self.book_sub_notify.notify_one();
        }
    }

    pub fn dec_sub(&self, coin_raw: &str, is_book: bool) {
        let coin = self.resolve_coin(coin_raw);
        let map = if is_book { &self.book_subs } else { &self.trade_subs };
        let mut hit_zero = false;
        if let Some(entry) = map.get(&coin) {
            let _ = entry.try_update(Ordering::Relaxed, Ordering::Relaxed, |v| {
                let next = v.saturating_sub(1);
                hit_zero = next == 0;
                Some(next)
            });
        }
        if hit_zero {
            map.remove_if(&coin, |_, v| v.load(Ordering::Relaxed) == 0);
        }
    }

    pub fn is_active_sub(&self, coin: &str) -> bool {
        let b = self
            .book_subs
            .get(coin)
            .map(|v| v.load(Ordering::Relaxed) > 0)
            .unwrap_or(false);
        let t = self
            .trade_subs
            .get(coin)
            .map(|v| v.load(Ordering::Relaxed) > 0)
            .unwrap_or(false);
        b || t
    }

    pub fn all_mids_map(&self) -> HashMap<String, String> {
        let mut out = HashMap::with_capacity(self.mids.len());
        for r in self.mids.iter() {
            out.insert(r.key().clone(), r.value().clone());
        }
        out
    }

    pub fn record_day_bounds(&self, coin: &str, mark: f64, prev_day: f64) -> (f64, f64) {
        if !(mark > 0.0 && mark.is_finite()) {
            return (0.0, 0.0);
        }
        let mut entry = self.day_bounds.entry(coin.to_string()).or_insert_with(|| {
            let base = if prev_day > 0.0 { prev_day } else { mark };
            (base, mark.max(base), mark.min(base))
        });
        if mark > entry.1 {
            entry.1 = mark;
        }
        if mark < entry.2 || entry.2 <= 0.0 {
            entry.2 = mark;
        }
        (entry.1, entry.2)
    }


    #[allow(dead_code)]
    pub fn record_ring_tick(ring: &DashMap<String, VecDeque<(u64, f64, f64, f64, f64)>>, coin: &str, px: f64) {
        if !(px > 0.0 && px.is_finite()) {
            return;
        }
        let bkt = (crate::types::now_secs() / 60) * 60;
        let mut q = ring.entry(coin.to_string()).or_insert_with(|| VecDeque::with_capacity(1500));
        if let Some(last) = q.back_mut() {
            if last.0 == bkt {
                if px > last.2 { last.2 = px; }
                if px < last.3 { last.3 = px; }
                last.4 = px;
                return;
            }
            if bkt < last.0 {
                return;
            }
            // Only open a new bar if price actually moved or new minute arrived smoothly from prev close
            let op = last.4;
            q.push_back((bkt, op, op.max(px), op.min(px), px));
        } else {
            q.push_back((bkt, px, px, px, px));
        }
        while q.len() > 2880 {
            q.pop_front();
        }
    }

    pub fn resample_ring(ring: &DashMap<String, VecDeque<(u64, f64, f64, f64, f64)>>, coin: &str, iv_secs: u64) -> Vec<(u64, f64, f64, f64, f64)> {
        let Some(q) = ring.get(coin) else { return Vec::new(); };
        let mut out: Vec<(u64, f64, f64, f64, f64)> = Vec::new();
        for &(t, o, h, l, c) in q.iter() {
            let bkt = (t / iv_secs) * iv_secs;
            if let Some(last) = out.last_mut() {
                if last.0 == bkt {
                    if h > last.2 { last.2 = h; }
                    if l < last.3 { last.3 = l; }
                    last.4 = c;
                    continue;
                }
            }
            out.push((bkt, o, h, l, c));
        }
        out
    }

    pub fn update_mid_and_live_candles(&self, coin: &str, px_usd: f64, dp: u32) {
        if !(px_usd > 0.0 && px_usd.is_finite()) || !self.coin_meta.contains_key(coin) {
            return;
        }
        let px_str = fmt_px(px_usd, dp);
        self.mids.insert(coin.to_string(), px_str.clone());
        let _ = self.record_day_bounds(coin, px_usd, px_usd);

        let now = now_ms();
        let now_sec = now / 1000;
        for mut entry in self.candles.iter_mut() {
            let (ref c_coin, iv_secs) = *entry.key();
            if c_coin != coin || iv_secs == 0 || entry.value().is_hl_source || entry.value().is_phoenix_source {
                continue;
            }
            let bucket_sec = (now_sec / iv_secs) * iv_secs;
            let bucket_ms = bucket_sec * 1000;
            let end_ms = (bucket_sec + iv_secs) * 1000 - 1;
            let bars = &mut entry.value_mut().bars;
            let changed_bar: Option<HlCandle> = if let Some(last) = bars.last_mut() {
                if last.t == bucket_ms {
                    let prev_c = last.c.parse::<f64>().unwrap_or(px_usd);
                    let prev_h = last.h.parse::<f64>().unwrap_or(px_usd);
                    let prev_l = last.l.parse::<f64>().unwrap_or(px_usd);
                    if prev_c > 0.0 && (px_usd / prev_c - 1.0).abs() < 0.08 {
                        last.c = px_str.clone();
                        if px_usd > prev_h {
                            last.h = px_str.clone();
                        }
                        if px_usd < prev_l {
                            last.l = px_str.clone();
                        }
                        Some(last.clone())
                    } else {
                        None
                    }
                } else if bucket_ms > last.t {
                    let open_px = last.c.parse::<f64>().unwrap_or(px_usd);
                    let open_s = last.c.clone();
                    let hi = fmt_px(open_px.max(px_usd), dp);
                    let lo = fmt_px(open_px.min(px_usd), dp);
                    let nb = HlCandle {
                        t: bucket_ms,
                        T: end_ms,
                        s: coin.to_string(),
                        i: secs_to_interval(iv_secs).to_string(),
                        o: open_s,
                        c: px_str.clone(),
                        h: hi,
                        l: lo,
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

            if let Some(bar) = changed_bar {
                let _ = self.tx_events.send(WsPushEvent::Candle {
                    coin: coin.to_string(),
                    interval: secs_to_interval(iv_secs).to_string(),
                    bar,
                });
            }
        }
    }

    pub fn apply_l2_sig_figs(book: &L2BookSnapshot, n_sig_figs: Option<u32>) -> L2BookSnapshot {
        let Some(sf) = n_sig_figs else {
            return book.clone();
        };
        if !(2..=5).contains(&sf) {
            return book.clone();
        }
        let group_side = |lvls: &[L2Level], round_up: bool| -> Vec<L2Level> {
            let mut ordered: Vec<(f64, L2Level)> = Vec::new();
            let mut map: HashMap<String, usize> = HashMap::new();
            for l in lvls {
                let p: f64 = l.px.parse().unwrap_or(0.0);
                let s: f64 = l.sz.parse().unwrap_or(0.0);
                if !(p > 0.0 && s > 0.0) {
                    continue;
                }
                let mag = p.log10().floor() as i32;
                let step = 10f64.powi(mag - (sf as i32) + 1);
                let gp = if round_up {
                    (p / step).ceil() * step
                } else {
                    (p / step).floor() * step
                };
                let key = fmt_px(gp, 6);
                if let Some(&idx) = map.get(&key) {
                    let prev_s: f64 = ordered[idx].1.sz.parse().unwrap_or(0.0);
                    ordered[idx].1.sz = format!("{}", prev_s + s);
                    ordered[idx].1.n += l.n;
                } else {
                    map.insert(key.clone(), ordered.len());
                    ordered.push((
                        gp,
                        L2Level {
                            px: key,
                            sz: l.sz.clone(),
                            n: l.n,
                        },
                    ));
                }
            }
            ordered.sort_by(|a, b| {
                if round_up {
                    a.0.partial_cmp(&b.0).unwrap_or(std::cmp::Ordering::Equal)
                } else {
                    b.0.partial_cmp(&a.0).unwrap_or(std::cmp::Ordering::Equal)
                }
            });
            ordered.into_iter().map(|x| x.1).collect()
        };
        L2BookSnapshot {
            coin: book.coin.clone(),
            time: book.time,
            levels: [group_side(&book.levels[0], false), group_side(&book.levels[1], true)],
        }
    }

    pub async fn save_disk_snapshot(&self) {
        let universe = self.universe.read().await.clone();
        if universe.is_empty() {
            return;
        }
        let snap = DiskSnapshot {
            at_ms: now_ms(),
            universe,
            asset_ctxs: self
                .asset_ctxs
                .iter()
                .map(|r| (r.key().clone(), r.value().clone()))
                .collect(),
            mids: self.all_mids_map(),
            books: self
                .books
                .iter()
                .map(|r| (r.key().clone(), r.value().clone()))
                .collect(),
        };
        let tmp = format!("{}.tmp", self.snapshot_path);
        if let Ok(json) = serde_json::to_vec(&snap) {
            if let Some(parent) = std::path::Path::new(&self.snapshot_path).parent() {
                let _ = tokio::fs::create_dir_all(parent).await;
            }
            if tokio::fs::write(&tmp, &json).await.is_ok() {
                let _ = tokio::fs::rename(&tmp, &self.snapshot_path).await;
            }
        }
    }

    fn load_disk_snapshot(&self) {
        let Ok(raw) = std::fs::read(&self.snapshot_path) else {
            return;
        };
        let Ok(snap) = serde_json::from_slice::<DiskSnapshot>(&raw) else {
            return;
        };
        for (k, v) in snap.asset_ctxs {
            self.asset_ctxs.insert(k, v);
        }
        for (k, v) in snap.mids {
            self.mids.insert(k, v);
        }
        for (k, v) in snap.books {
            self.books.insert(k, v);
        }
        eprintln!(
            "[solator-engine] warm disk cache restored: books={} mids={}",
            self.books.len(),
            self.mids.len()
        );
    }
}
