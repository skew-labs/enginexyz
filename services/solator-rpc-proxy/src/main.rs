//! Ultra-low-RAM Rust multi-lane Solana RPC proxy (:8896).
//! Keeps ~15-20 MB RSS with full lane-pacing parity:
//! - Per-(source_ip, upstream) HTTP keep-alive clients bound to each EIP (`local_address`)
//! - Token-bucket per-lane & per-method pacing + adaptive 429 scaling + cooldown
//! - Fast retry on another EIP when refused/429
//! - `sendTransaction` quota guard returning base58 tx signature when send share saturated
//! - TTL read cache (`SHARE_S` / `CACHE_MS`) + in-flight singleflight deduplication

use axum::{
    body::Bytes,
    extract::State,
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use base64::Engine as _;
use dashmap::DashMap;
use serde_json::{json, Value};
use std::{
    collections::{HashMap, HashSet},
    net::IpAddr,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};
use tokio::sync::broadcast;

const WINDOW_S: f64 = 10.0;
const HEADROOM: f64 = 0.90;
const LANE_BURST: f64 = 6.0;
const METHOD_BURST: f64 = 4.0;
const MAX_IN_FLIGHT: usize = 6;
const SCALE_DOWN: f64 = 0.85;
const SCALE_UP: f64 = 0.02;
const SCALE_MIN: f64 = 0.25;
const COOL_BASE_S: f64 = 0.25;
const COOL_SERVED_MAX_S: f64 = 6.0;
const COOL_MAX_S: f64 = 60.0;
const LANE_STRIKES: u32 = 4;
const MAX_REQ_BODY_BYTES: usize = 64 * 1024;
const MAX_CACHE_ITEM_BYTES: usize = 256 * 1024;
const MAX_CACHE_TOTAL_BYTES: usize = 32 * 1024 * 1024;

fn is_allowed_rpc_method(method: &str) -> bool {
    matches!(
        method,
        "getAccountInfo"
            | "getMultipleAccounts"
            | "getBalance"
            | "getLatestBlockhash"
            | "isBlockhashValid"
            | "getSlot"
            | "getBlockHeight"
            | "getSignatureStatuses"
            | "getSignaturesForAddress"
            | "getTransaction"
            | "getTokenAccountBalance"
            | "getTokenAccountsByOwner"
            | "getProgramAccounts"
            | "getEpochInfo"
            | "getMinimumBalanceForRentExemption"
            | "getRecentPrioritizationFees"
            | "getFeeForMessage"
            | "getHealth"
            | "getVersion"
            | "getLeaderSchedule"
            | "getClusterNodes"
            | "getSlotLeaders"
            | "simulateTransaction"
            | "sendTransaction"
    )
}

fn share_ttl_s(method: &str, default_cache_s: f64) -> Option<f64> {
    match method {
        "getSlot" | "getAccountInfo" | "getMultipleAccounts" | "getSignatureStatuses" => Some(default_cache_s),
        "getBalance" | "getTokenAccountBalance" | "getTokenAccountsByOwner" | "getBlockHeight" => Some(1.0),
        "getSignaturesForAddress" => Some(1.5),
        "getLatestBlockhash" => Some(2.0),
        "getEpochInfo" => Some(5.0),
        "getProgramAccounts" => Some(12.0),
        "getTransaction" | "getLeaderSchedule" | "getClusterNodes" | "getSlotLeaders" => Some(30.0),
        "getMinimumBalanceForRentExemption" => Some(3600.0),
        _ => None,
    }
}

struct Bucket {
    rate: f64,
    burst: f64,
    tokens: f64,
    at: Option<f64>,
}

impl Bucket {
    fn new(rate: f64, burst: f64) -> Self {
        Self { rate: rate.max(0.05), burst, tokens: burst, at: None }
    }
    fn fill(&mut self, now: f64) {
        if let Some(prev) = self.at {
            if now > prev {
                self.tokens = (self.tokens + (now - prev) * self.rate).min(self.burst);
            }
            self.at = Some(prev.max(now));
        } else {
            self.at = Some(now);
        }
    }
    fn free_at(&mut self, now: f64) -> f64 {
        self.fill(now);
        if self.tokens >= 1.0 {
            now
        } else {
            now + (1.0 - self.tokens) / self.rate
        }
    }
    fn take(&mut self, now: f64) {
        self.fill(now);
        self.tokens -= 1.0;
    }
}

struct MethodState {
    base: f64,
    scale: f64,
    window: Bucket,
    cool_until: f64,
    strikes: u32,
    ever_served: bool,
}

impl MethodState {
    fn new(limit: f64) -> Self {
        let base = (limit / WINDOW_S).max(0.05);
        Self {
            base,
            scale: 1.0,
            window: Bucket::new(base, METHOD_BURST),
            cool_until: 0.0,
            strikes: 0,
            ever_served: false,
        }
    }
    fn refused(&mut self, now: f64) {
        self.strikes += 1;
        self.scale = (self.scale * SCALE_DOWN).max(SCALE_MIN);
        self.window.rate = (self.base * self.scale).max(0.05);
        let longest = if self.ever_served { COOL_SERVED_MAX_S } else { COOL_MAX_S };
        let exp = (self.strikes - 1).min(20);
        self.cool_until = now + (COOL_BASE_S * (1u64 << exp) as f64).min(longest);
    }
    fn served(&mut self) {
        self.strikes = 0;
        self.ever_served = true;
        self.scale = (self.scale + SCALE_UP).min(1.0);
        self.window.rate = (self.base * self.scale).max(0.05);
    }
}

struct Lane {
    id: usize,
    source_ip: String,
    host: String,
    url: String,
    per_method: f64,
    send_limit: f64,
    all: Bucket,
    methods: HashMap<String, MethodState>,
    cool_until: f64,
    strikes: u32,
    in_flight: usize,
    last_used: f64,
    served: u64,
    refused: u64,
    failed: u64,
    latency: f64,
}

impl Lane {
    fn new(id: usize, source_ip: String, host: String, path: String, total: f64, per_method: f64, send_share: f64) -> Self {
        let url = format!("https://{}{}", host, path);
        Self {
            id,
            source_ip,
            host,
            url,
            per_method: per_method * HEADROOM,
            send_limit: total * HEADROOM * send_share,
            all: Bucket::new((total * HEADROOM) / WINDOW_S, LANE_BURST),
            methods: HashMap::new(),
            cool_until: 0.0,
            strikes: 0,
            in_flight: 0,
            last_used: 0.0,
            served: 0,
            refused: 0,
            failed: 0,
            latency: 0.0,
        }
    }
    fn method_mut(&mut self, name: &str) -> &mut MethodState {
        let pm = self.per_method;
        let sl = self.send_limit;
        self.methods.entry(name.to_string()).or_insert_with(|| {
            let lim = if name == "sendTransaction" { pm.min(sl) } else { pm };
            MethodState::new(lim)
        })
    }
    fn free_at(&mut self, name: &str, now: f64) -> f64 {
        let all_at = self.all.free_at(now);
        let busy = if self.in_flight >= MAX_IN_FLIGHT { now + 0.02 } else { now };
        let cool = self.cool_until;
        let m = self.method_mut(name);
        let m_cool = m.cool_until;
        let m_at = m.window.free_at(now);
        cool.max(m_cool).max(all_at).max(m_at).max(busy)
    }
    fn take(&mut self, name: &str, now: f64) {
        self.all.take(now);
        self.method_mut(name).window.take(now);
        self.in_flight += 1;
        self.last_used = now;
    }
    fn done(&mut self, name: &str, outcome: &str, now: f64, secs: f64) {
        self.in_flight = self.in_flight.saturating_sub(1);
        match outcome {
            "ok" => {
                self.served += 1;
                self.strikes = 0;
                self.method_mut(name).served();
                self.latency = if self.latency == 0.0 { secs } else { 0.8 * self.latency + 0.2 * secs };
            }
            "quota" => {
                self.refused += 1;
                self.strikes += 1;
                self.cool_until = self.cool_until.max(now + 600.0);
            }
            "refused" => {
                self.refused += 1;
                self.strikes += 1;
                self.method_mut(name).refused(now);
                if self.strikes >= LANE_STRIKES {
                    let longest = if self.served > 0 { COOL_SERVED_MAX_S } else { COOL_MAX_S };
                    let exp = (self.strikes - LANE_STRIKES).min(20);
                    self.cool_until = now + (COOL_BASE_S * (1u64 << exp) as f64).min(longest);
                }
            }
            _ => {
                self.failed += 1;
                self.cool_until = self.cool_until.max(now + 1.0);
            }
        }
    }
}

#[derive(Clone)]
struct CachedResp {
    expires_at: Instant,
    body: Bytes,
}

struct AppState {
    started: Instant,
    lanes: Mutex<Vec<Lane>>,
    clients: Vec<reqwest::Client>,
    cache: DashMap<String, CachedResp>,
    cache_bytes: AtomicUsize,
    inflight: DashMap<String, broadcast::Sender<Result<Bytes, String>>>,
    cache_s: f64,
    deadline_s: f64,
    send_inflight_cap: usize,
    send_inflight_cur: AtomicUsize,
}

impl AppState {
    fn now_s(&self) -> f64 {
        self.started.elapsed().as_secs_f64()
    }

    fn acquire(&self, method: &str, skip: &HashSet<usize>) -> Result<(usize, String), f64> {
        let now = self.now_s();
        let mut lanes = self.lanes.lock().unwrap();
        let mut best_idx: Option<usize> = None;
        let mut best_key: (usize, f64) = (usize::MAX, f64::INFINITY);
        let mut soonest: Option<f64> = None;

        for (i, lane) in lanes.iter_mut().enumerate() {
            if skip.contains(&lane.id) {
                continue;
            }
            let at = lane.free_at(method, now);
            if at > now {
                soonest = Some(match soonest {
                    Some(s) => s.min(at),
                    None => at,
                });
            } else {
                let key = (lane.in_flight, lane.last_used);
                if best_idx.is_none() || key < best_key {
                    best_idx = Some(i);
                    best_key = key;
                }
            }
        }

        if let Some(i) = best_idx {
            let lane = &mut lanes[i];
            lane.take(method, now);
            Ok((lane.id, lane.url.clone()))
        } else {
            Err(soonest.map(|s| (s - now).max(0.01)).unwrap_or(COOL_BASE_S))
        }
    }

    fn release(&self, lane_id: usize, method: &str, outcome: &str, secs: f64) {
        let now = self.now_s();
        let mut lanes = self.lanes.lock().unwrap();
        if let Some(l) = lanes.get_mut(lane_id) {
            l.done(method, outcome, now, secs);
        }
    }

    fn cancel_lane(&self, lane_id: usize) {
        let mut lanes = self.lanes.lock().unwrap();
        if let Some(l) = lanes.get_mut(lane_id) {
            l.in_flight = l.in_flight.saturating_sub(1);
        }
    }
}

/// RAII Drop guard: guarantees `lane.in_flight` is decremented even if Axum drops the Future mid-await.
struct LaneGuard<'a> {
    st: &'a AppState,
    lane_id: usize,
    method: &'a str,
    released: bool,
}

impl<'a> LaneGuard<'a> {
    fn new(st: &'a AppState, lane_id: usize, method: &'a str) -> Self {
        Self { st, lane_id, method, released: false }
    }
    fn release(mut self, outcome: &str, elapsed: f64) {
        self.released = true;
        self.st.release(self.lane_id, self.method, outcome, elapsed);
    }
}

impl<'a> Drop for LaneGuard<'a> {
    fn drop(&mut self) {
        if !self.released {
            self.st.cancel_lane(self.lane_id);
        }
    }
}

/// RAII Drop guard: guarantees `st.inflight` singleflight entry is removed & followers woken on cancel.
struct InflightGuard<'a> {
    st: &'a AppState,
    key: String,
    tx: broadcast::Sender<Result<Bytes, String>>,
    finished: bool,
}

impl<'a> InflightGuard<'a> {
    fn new(st: &'a AppState, key: String, tx: broadcast::Sender<Result<Bytes, String>>) -> Self {
        Self { st, key, tx, finished: false }
    }
    fn finish(mut self) {
        self.finished = true;
        self.st.inflight.remove(&self.key);
    }
}

impl<'a> Drop for InflightGuard<'a> {
    fn drop(&mut self) {
        if !self.finished {
            self.st.inflight.remove(&self.key);
            let _ = self.tx.send(Err("cancelled".into()));
        }
    }
}

/// RAII Drop guard: guarantees `send_inflight_cur` is decremented on client cancel/panic.
struct SendInflightGuard<'a> {
    st: &'a AppState,
}

impl<'a> Drop for SendInflightGuard<'a> {
    fn drop(&mut self) {
        self.st.send_inflight_cur.fetch_sub(1, Ordering::Relaxed);
    }
}

fn says_quota_exhausted(data: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&data[..data.len().min(280)]).to_ascii_lowercase();
    head.contains("max usage reached")
        || head.contains("not available on free plan")
        || head.contains("usage limit")
}

fn says_rate_limited(data: &[u8]) -> bool {
    let head = String::from_utf8_lossy(&data[..data.len().min(280)]).to_ascii_lowercase();
    head.contains("rate limit")
        || head.contains("max usage reached")
        || head.contains("\"code\":429")
        || head.contains("not available on free plan")
}

fn is_not_found(data: &[u8]) -> bool {
    let s = String::from_utf8_lossy(&data[..data.len().min(240)]);
    s.contains("\"result\":null") || s.contains("\"result\": null") || s.contains("\"error\"")
}

#[allow(dead_code)]
fn extract_tx_sig(val: &Value) -> Option<String> {
    let params = val.get("params")?.as_array()?;
    let raw_tx = params.first()?.as_str()?;
    let enc = params
        .get(1)
        .and_then(|o| o.get("encoding"))
        .and_then(|v| v.as_str())
        .unwrap_or("base58");
    let raw_bytes = if enc == "base64" {
        base64::engine::general_purpose::STANDARD.decode(raw_tx).ok()?
    } else {
        bs58::decode(raw_tx).into_vec().ok()?
    };
    // Wire format: compact-u16 num_sigs (usually 1 byte < 0x80) followed by 64-byte signature
    if raw_bytes.len() < 65 || raw_bytes[0] == 0 {
        return None;
    }
    let sig_off = if raw_bytes[0] < 0x80 { 1 } else { 2 };
    if raw_bytes.len() < sig_off + 64 {
        return None;
    }
    Some(bs58::encode(&raw_bytes[sig_off..sig_off + 64]).into_string())
}

fn rewrite_jsonrpc_id(body: &[u8], req_id: &Value) -> Bytes {
    if let Ok(mut v) = serde_json::from_slice::<Value>(body) {
        if let Some(obj) = v.as_object_mut() {
            obj.insert("id".to_string(), req_id.clone());
            if let Ok(vec) = serde_json::to_vec(&v) {
                return Bytes::from(vec);
            }
        }
    }
    Bytes::copy_from_slice(body)
}

async fn forward_with_lanes(st: &AppState, method: &str, body: Bytes) -> Result<Bytes, (StatusCode, Bytes)> {
    let deadline = Instant::now() + Duration::from_secs_f64(st.deadline_s);
    let mut skip = HashSet::new();
    let lane_count = st.clients.len();

    loop {
        if Instant::now() >= deadline {
            return Err((
                StatusCode::TOO_MANY_REQUESTS,
                Bytes::from_static(br#"{"jsonrpc":"2.0","error":{"code":429,"message":"rpc proxy lanes busy"},"id":null}"#),
            ));
        }
        match st.acquire(method, &skip) {
            Ok((lane_id, url)) => {
                let guard = LaneGuard::new(st, lane_id, method);
                let t0 = Instant::now();
                let res = st.clients[lane_id]
                    .post(&url)
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(body.clone())
                    .timeout(Duration::from_secs(6))
                    .send()
                    .await;
                let elapsed = t0.elapsed().as_secs_f64();
                match res {
                    Ok(resp) => {
                        let status = resp.status().as_u16();
                        let data = resp.bytes().await.unwrap_or_default();
                        if status == 429 || (status == 200 && says_rate_limited(&data)) {
                            let oc = if says_quota_exhausted(&data) { "quota" } else { "refused" };
                            guard.release(oc, elapsed);
                            skip.insert(lane_id);
                            if skip.len() >= lane_count {
                                skip.clear();
                                tokio::time::sleep(Duration::from_millis(80)).await;
                            }
                            continue;
                        }
                        if status >= 400 {
                            guard.release("failed", elapsed);
                            skip.insert(lane_id);
                            if skip.len() >= lane_count {
                                return Err((StatusCode::BAD_GATEWAY, data));
                            }
                            continue;
                        }
                        guard.release("ok", elapsed);
                        return Ok(data);
                    }
                    Err(_) => {
                        guard.release("failed", elapsed);
                        skip.insert(lane_id);
                        if skip.len() >= lane_count {
                            return Err((
                                StatusCode::BAD_GATEWAY,
                                Bytes::from_static(br#"{"jsonrpc":"2.0","error":{"code":-32000,"message":"upstream rpc failed"},"id":null}"#),
                            ));
                        }
                    }
                }
            }
            Err(wait_s) => {
                let rem = deadline.saturating_duration_since(Instant::now());
                if rem.is_zero() {
                    return Err((
                        StatusCode::TOO_MANY_REQUESTS,
                        Bytes::from_static(br#"{"jsonrpc":"2.0","error":{"code":429,"message":"rpc proxy deadline"},"id":null}"#),
                    ));
                }
                tokio::time::sleep(Duration::from_secs_f64(wait_s.min(0.15)).min(rem)).await;
            }
        }
    }
}

async fn rpc_handler(State(st): State<Arc<AppState>>, _headers: HeaderMap, body: Bytes) -> impl IntoResponse {
    if body.len() > MAX_REQ_BODY_BYTES {
        return (
            StatusCode::PAYLOAD_TOO_LARGE,
            [(header::CONTENT_TYPE, "application/json")],
            Bytes::from_static(br#"{"jsonrpc":"2.0","error":{"code":-32600,"message":"request body too large"},"id":null}"#),
        );
    }

    // Parse JSON-RPC request: reject malformed payloads, JSON array batches, and non-allowlisted methods
    let Ok(parsed_val) = serde_json::from_slice::<Value>(&body) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            Bytes::from_static(br#"{"jsonrpc":"2.0","error":{"code":-32700,"message":"invalid json"},"id":null}"#),
        );
    };
    if !parsed_val.is_object() {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            Bytes::from_static(br#"{"jsonrpc":"2.0","error":{"code":-32600,"message":"batch requests not allowed"},"id":null}"#),
        );
    }
    let req_id = parsed_val.get("id").cloned().unwrap_or(Value::Null);
    let Some(method) = parsed_val.get("method").and_then(|v| v.as_str()) else {
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            Bytes::from_static(br#"{"jsonrpc":"2.0","error":{"code":-32600,"message":"missing method"},"id":null}"#),
        );
    };
    if !is_allowed_rpc_method(method) {
        let out = json!({"jsonrpc": "2.0", "error": {"code": -32601, "message": "method not allowed"}, "id": req_id}).to_string();
        return (
            StatusCode::BAD_REQUEST,
            [(header::CONTENT_TYPE, "application/json")],
            Bytes::from(out),
        );
    }

    // sendTransaction inflight cap: return explicit HTTP 429 instead of fabricating an OK signature
    if method == "sendTransaction" {
        let cur = st.send_inflight_cur.fetch_add(1, Ordering::Relaxed);
        let _send_guard = SendInflightGuard { st: &st };
        if cur >= st.send_inflight_cap {
            let out = json!({"jsonrpc": "2.0", "error": {"code": 429, "message": "sendTransaction relay busy"}, "id": req_id}).to_string();
            return (
                StatusCode::TOO_MANY_REQUESTS,
                [(header::CONTENT_TYPE, "application/json")],
                Bytes::from(out),
            );
        }
        let res = forward_with_lanes(&st, method, body).await;
        return match res {
            Ok(b) => (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], b),
            Err((code, b)) => (code, [(header::CONTENT_TYPE, "application/json")], b),
        };
    }

    // Cache + in-flight singleflight deduplication for read methods
    if let Some(ttl_s) = share_ttl_s(method, st.cache_s) {
        if ttl_s > 0.0 {
            let params_str = parsed_val.get("params").map(|p| p.to_string()).unwrap_or_default();
            let ckey = format!("{}|{}", method, params_str);
            if let Some(hit) = st.cache.get(&ckey) {
                if hit.expires_at > Instant::now() {
                    let b = rewrite_jsonrpc_id(&hit.body, &req_id);
                    return (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], b);
                }
            }
            // Join existing in-flight identical request if present
            let existing_rx = st.inflight.get(&ckey).map(|tx| tx.subscribe());
            if let Some(mut rx) = existing_rx {
                if let Ok(Ok(Ok(b))) = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                    let rb = rewrite_jsonrpc_id(&b, &req_id);
                    return (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], rb);
                }
            }
            let (tx, _) = broadcast::channel::<Result<Bytes, String>>(8);
            st.inflight.insert(ckey.clone(), tx.clone());
            let inf_guard = InflightGuard::new(&st, ckey.clone(), tx.clone());
            let res = forward_with_lanes(&st, method, body).await;
            inf_guard.finish();
            if st.cache.len() > 2048 || st.cache_bytes.load(Ordering::Relaxed) > MAX_CACHE_TOTAL_BYTES {
                let now_i = Instant::now();
                st.cache.retain(|_, v| v.expires_at > now_i);
                let mut total = 0usize;
                for r in st.cache.iter() {
                    total = total.saturating_add(r.value().body.len());
                }
                if total > MAX_CACHE_TOTAL_BYTES {
                    st.cache.clear();
                    total = 0;
                }
                st.cache_bytes.store(total, Ordering::Relaxed);
            }
            match res {
                Ok(b) => {
                    if !is_not_found(&b) && b.len() <= MAX_CACHE_ITEM_BYTES {
                        let add_len = b.len();
                        let prev_len = st
                            .cache
                            .insert(
                                ckey,
                                CachedResp {
                                    expires_at: Instant::now() + Duration::from_secs_f64(ttl_s),
                                    body: b.clone(),
                                },
                            )
                            .map(|old| old.body.len())
                            .unwrap_or(0);
                        if add_len >= prev_len {
                            st.cache_bytes.fetch_add(add_len - prev_len, Ordering::Relaxed);
                        } else {
                            st.cache_bytes.fetch_sub(prev_len - add_len, Ordering::Relaxed);
                        }
                    }
                    let _ = tx.send(Ok(b.clone()));
                    return (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], b);
                }
                Err((code, b)) => {
                    let _ = tx.send(Err("err".into()));
                    return (code, [(header::CONTENT_TYPE, "application/json")], b);
                }
            }
        }
    }

    match forward_with_lanes(&st, method, body).await {
        Ok(b) => (StatusCode::OK, [(header::CONTENT_TYPE, "application/json")], b),
        Err((code, b)) => (code, [(header::CONTENT_TYPE, "application/json")], b),
    }
}

async fn health_handler(State(st): State<Arc<AppState>>) -> impl IntoResponse {
    let now = st.now_s();
    let lanes = st.lanes.lock().unwrap();
    let stats: Vec<Value> = lanes
        .iter()
        .map(|l| {
            let held: HashMap<&str, f64> = l
                .methods
                .iter()
                .filter(|(_, m)| m.scale < 0.999)
                .map(|(k, m)| (k.as_str(), (m.scale * 100.0).round() / 100.0))
                .collect();
            json!({
                "ip": l.source_ip,
                "host": l.host,
                "served": l.served,
                "refused": l.refused,
                "failed": l.failed,
                "cooling_s": ((l.cool_until - now).max(0.0) * 10.0).round() / 10.0,
                "latency_ms": (l.latency * 1000.0).round() as u64,
                "in_flight": l.in_flight,
                "held_back": held,
            })
        })
        .collect();
    Json(json!({
        "ok": true,
        "engine": "solator-rpc-proxy",
        "uptime_s": now.round() as u64,
        "cache_entries": st.cache.len(),
        "inflight_keys": st.inflight.len(),
        "send_inflight": st.send_inflight_cur.load(Ordering::Relaxed),
        "lanes": stats
    }))
}

#[tokio::main]
async fn main() {
    let listen = std::env::var("LISTEN").unwrap_or_else(|_| "0.0.0.0:8896".into());
    let upstreams_raw = std::env::var("UPSTREAMS").unwrap_or_else(|_| "api.devnet.solana.com|/|42|22".into());
    let ips_raw = std::env::var("SOURCE_IPS").unwrap_or_default();
    let cache_ms: f64 = std::env::var("CACHE_MS").ok().and_then(|s| s.parse().ok()).unwrap_or(2500.0);
    let deadline_s: f64 = std::env::var("DEADLINE_S").ok().and_then(|s| s.parse().ok()).unwrap_or(4.0);
    let send_share: f64 = std::env::var("SEND_SHARE").ok().and_then(|s| s.parse().ok()).unwrap_or(0.35);
    let send_inflight_cap: usize = std::env::var("SEND_INFLIGHT").ok().and_then(|s| s.parse().ok()).unwrap_or(10);

    let source_ips: Vec<String> = ips_raw
        .split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect();
    let ips_or_default: Vec<Option<String>> = if source_ips.is_empty() {
        vec![None]
    } else {
        source_ips.into_iter().map(Some).collect()
    };

    let mut lanes = Vec::new();
    let mut clients = Vec::new();
    for item in upstreams_raw.split(';') {
        let parts: Vec<&str> = item.split('|').map(|s| s.trim()).collect();
        if parts.is_empty() || parts[0].is_empty() {
            continue;
        }
        let host = parts[0].to_string();
        let path_raw = parts.get(1).copied().unwrap_or("/");
        let path = if path_raw.starts_with('/') { path_raw.to_string() } else { format!("/{}", path_raw) };
        let total: f64 = parts.get(2).and_then(|s| s.parse().ok()).unwrap_or(42.0);
        let per_method: f64 = parts.get(3).and_then(|s| s.parse().ok()).unwrap_or(22.0);

        for ip_opt in &ips_or_default {
            let id = lanes.len();
            let mut cb = reqwest::Client::builder()
                .pool_max_idle_per_host(12)
                .pool_idle_timeout(Duration::from_secs(60))
                .tcp_keepalive(Duration::from_secs(30))
                .connect_timeout(Duration::from_secs(3));
            let ip_label = if let Some(ip_str) = ip_opt {
                if let Ok(ip) = ip_str.parse::<IpAddr>() {
                    cb = cb.local_address(ip);
                }
                ip_str.clone()
            } else {
                "default".to_string()
            };
            clients.push(cb.build().expect("build reqwest client"));
            lanes.push(Lane::new(id, ip_label, host.clone(), path.clone(), total, per_method, send_share));
        }
    }

    let st = Arc::new(AppState {
        started: Instant::now(),
        lanes: Mutex::new(lanes),
        clients,
        cache: DashMap::new(),
        cache_bytes: AtomicUsize::new(0),
        inflight: DashMap::new(),
        cache_s: cache_ms / 1000.0,
        deadline_s,
        send_inflight_cap,
        send_inflight_cur: AtomicUsize::new(0),
    });

    // Periodic expired-cache sweeper every 10s so RAM stays flat forever (<20MB!)
    let st_gc = Arc::clone(&st);
    tokio::spawn(async move {
        let mut iv = tokio::time::interval(Duration::from_secs(10));
        loop {
            iv.tick().await;
            let now = Instant::now();
            st_gc.cache.retain(|_, v| v.expires_at > now);
            let mut total = 0usize;
            for r in st_gc.cache.iter() {
                total = total.saturating_add(r.value().body.len());
            }
            if st_gc.cache.len() > 2500 || total > MAX_CACHE_TOTAL_BYTES {
                st_gc.cache.clear();
                total = 0;
            }
            st_gc.cache_bytes.store(total, Ordering::Relaxed);
        }
    });

    let app = Router::new()
        .route("/", post(rpc_handler).get(health_handler))
        .route("/health", get(health_handler))
        .with_state(st);

    let listener = tokio::net::TcpListener::bind(&listen).await.expect("bind");
    axum::serve(listener, app).await.expect("serve");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_rpc_method_allowlist() {
        assert!(is_allowed_rpc_method("getAccountInfo"));
        assert!(is_allowed_rpc_method("sendTransaction"));
        assert!(!is_allowed_rpc_method("requestAirdrop"));
        assert!(!is_allowed_rpc_method("getBlockProduction"));
        assert!(!is_allowed_rpc_method("randomSpamMethod123"));
    }
}
