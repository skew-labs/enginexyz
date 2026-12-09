//! Health-routed pool of upstream JSON-RPC endpoints (no solana dependencies; unit-tested against local mock upstreams).
//!
//! Every endpoint has a token bucket (`rps`, burst = one second's worth), a static preference weight (`w`, lower is
//! preferred) and a health record kept by a background probe (`getSlot` processed every `HEALTH_MS`): latency EWMA, last
//! slot, consecutive failures, rate-limit penalty window. A request goes to the healthy endpoint with the best
//! `(w, latency)` that has a token; a second one is raced after `HEDGE_MS`; errors, timeouts and rate-limit answers move
//! on to the next endpoint, each endpoint being tried at most once per request. Tokens are taken before a request leaves
//! (a batch counts as its length, probes count too), so a provider's per-IP limit is respected rather than discovered.
//!
//! Endpoint URLs may carry api keys: nothing here prints one without `redact`.

use axum::body::Bytes;
use futures_util::{future::join_all, stream::FuturesUnordered, StreamExt};
use serde::Deserialize;
use serde_json::{json, Value};
use std::{
    sync::{
        atomic::{AtomicU64, Ordering::Relaxed},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

/// Hop counter carried on every forwarded request, so that two txsend instances listing each other cannot loop.
pub const HOP_HEADER: &str = "x-txsend-hop";
/// A request that already passed through this many pools is not forwarded again.
pub const MAX_HOPS: u32 = 2;
/// Nominal slot time, used to compare slot samples taken at different moments.
const SLOT_MS: u64 = 400;
const BACKOFF_MIN_MS: u64 = 1_000;
const BACKOFF_MAX_MS: u64 = 30_000;
/// A rate-limit answer this long after the previous penalty starts the backoff again at the minimum.
const BACKOFF_FORGET: Duration = Duration::from_secs(60);

// ───────────────────────────── configuration ─────────────────────────────

#[derive(Clone, Debug, PartialEq)]
pub struct Spec {
    pub url: String,
    /// token-bucket rate (requests per second) for this endpoint
    pub rps: f64,
    /// static preference, lower is preferred
    pub w: u32,
    /// part of the sendTransaction backstop
    pub send: bool,
}

#[derive(Clone, Copy, Debug)]
pub struct Cfg {
    pub health_ms: u64,
    pub lag_slots: u64,
    /// 0 disables hedging
    pub hedge_ms: u64,
    pub try_ms: u64,
    /// how long a request waits for a token when every bucket is empty (0 = refuse at once)
    pub wait_ms: u64,
}
impl Default for Cfg {
    fn default() -> Self { Cfg { health_ms: 2000, lag_slots: 25, hedge_ms: 120, try_ms: 2500, wait_ms: 400 } }
}

/// Per-request options.
#[derive(Clone, Copy, Debug)]
pub struct Opts {
    /// hops the incoming request already made (from `HOP_HEADER`)
    pub hops: u32,
    /// per-try timeout override (large internal calls)
    pub try_ms: Option<u64>,
    pub hedge: bool,
}
impl Default for Opts {
    fn default() -> Self { Opts { hops: 0, try_ms: None, hedge: true } }
}

fn host_of(url: &str) -> &str {
    let rest = url.split_once("://").map_or(url, |x| x.1);
    let auth = rest.split(['/', '?', '#']).next().unwrap_or("");
    let host = auth.rsplit_once('@').map_or(auth, |x| x.1);
    if host.starts_with('[') { host.split_inclusive(']').next().unwrap_or(host) } else { host.split(':').next().unwrap_or(host) }
}

/// 200 for a local endpoint (our own proxy or node), 8 otherwise: under the usual public limit of 100 requests / 10 s
/// even with a full one-second burst and the health probes on top.
pub fn default_rps(url: &str) -> f64 {
    let h = host_of(url);
    if h == "localhost" || h == "[::1]" || h.starts_with("127.") { 200.0 } else { 8.0 }
}

/// One item: `url[|rps=N][|w=N][|send=0|1]`.
pub fn parse_item(item: &str) -> Result<Spec, String> {
    let mut parts = item.trim().split('|');
    let url = parts.next().unwrap_or("").trim().to_string();
    if !(url.starts_with("http://") || url.starts_with("https://")) || url.contains(|c: char| c == ',' || c.is_whitespace()) {
        // the url itself is not echoed: a mistyped one may still hold a key
        return Err("bad upstream url (want one http:// or https:// url; a list goes in UPSTREAMS)".into());
    }
    let mut s = Spec { rps: default_rps(&url), url, w: 1, send: true };
    for p in parts {
        let (k, v) = p.split_once('=').map(|(k, v)| (k.trim(), v.trim())).ok_or_else(|| "bad upstream option (want rps=N, w=N or send=0|1)".to_string())?;
        match k {
            "rps" => s.rps = v.parse::<f64>().ok().filter(|r| r.is_finite() && *r > 0.0).ok_or("bad rps= (want a number > 0)")?,
            "w" => s.w = v.parse().map_err(|_| "bad w= (want a non-negative integer)")?,
            "send" => s.send = match v { "0" => false, "1" => true, _ => return Err("bad send= (want 0 or 1)".into()) },
            _ => return Err(format!("unknown upstream option '{k}' (want rps, w or send)")),
        }
    }
    Ok(s)
}

/// `UPSTREAMS`: comma-separated items.
pub fn parse_list(s: &str) -> Result<Vec<Spec>, String> {
    let items = s.split(',').filter(|i| !i.trim().is_empty()).enumerate();
    let v = items.map(|(i, item)| parse_item(item).map_err(|e| format!("item {}: {e}", i + 1))).collect::<Result<Vec<_>, _>>()?;
    if v.is_empty() { Err("UPSTREAMS is empty".into()) } else { Ok(v) }
}

// ───────────────────────────── secrets ─────────────────────────────

/// Makes a text safe to log: in every URL it keeps scheme, host and short path segments and drops credentials, query
/// string and long path segments (provider keys live in one of those); a bare `api-key=…` outside a URL is masked too.
pub fn redact(s: &str) -> String {
    const SCHEMES: [&str; 4] = ["https://", "http://", "wss://", "ws://"];
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some((i, plen)) = SCHEMES.iter().filter_map(|p| rest.find(p).map(|i| (i, p.len()))).min() {
        out.push_str(&rest[..i + plen]);
        let after = &rest[i + plen..];
        let end = after.find(|c: char| c.is_whitespace() || "\"'<>(){},;|".contains(c)).unwrap_or(after.len());
        let url = &after[..end];
        let cut = url.find(['?', '#']).unwrap_or(url.len());
        let mut segs = url[..cut].split('/');
        let auth = segs.next().unwrap_or("");
        match auth.rsplit_once('@') { Some((_, host)) => { out.push_str("***@"); out.push_str(host) } None => out.push_str(auth) }
        for seg in segs { out.push('/'); out.push_str(if seg.len() >= 12 { "***" } else { seg }); }
        if cut < url.len() { out.push_str("?***"); }
        rest = &after[end..];
    }
    out.push_str(rest);
    for key in ["api-key=", "api_key=", "apikey="] {
        let mut from = 0;
        while let Some(i) = out[from..].find(key) {
            let start = from + i + key.len();
            let end = out[start..].find(|c: char| c.is_whitespace() || "&\"'<>(),;|".contains(c)).map_or(out.len(), |e| start + e);
            out.replace_range(start..end, "***");
            from = start + 3;
        }
    }
    out
}

// ───────────────────────────── endpoint state ─────────────────────────────

struct Bucket { tokens: f64, at: Instant }

struct Health {
    ewma_ms: Option<f64>,
    slot: u64,
    slot_at: Option<Instant>,
    fails: u32,
    penalty_until: Option<Instant>,
    backoff_ms: u64,
    logged: &'static str,
}

pub struct Endpoint {
    pub spec: Spec,
    /// bucket capacity: one second's worth, at least one request
    cap: f64,
    /// probe period: `HEALTH_MS`, stretched for a very low `rps` so that probes use at most a quarter of the budget
    probe_every: Duration,
    /// a slot sample older than this says nothing about lag
    stale: Duration,
    bucket: Mutex<Bucket>,
    h: Mutex<Health>,
    /// forwarded requests answered / failed (probes are not counted), and rate-limit answers (probes included)
    pub ok: AtomicU64,
    pub err: AtomicU64,
    pub rate_limited: AtomicU64,
}

impl Endpoint {
    fn new(spec: Spec, cfg: &Cfg) -> Self {
        let cap = spec.rps.max(1.0);
        let probe_every = Duration::from_millis(cfg.health_ms.max(1)).max(Duration::from_secs_f64((4.0 / spec.rps).min(3600.0)));
        Endpoint {
            cap, probe_every, stale: probe_every * 3 + Duration::from_millis(cfg.try_ms),
            bucket: Mutex::new(Bucket { tokens: cap, at: Instant::now() }),
            h: Mutex::new(Health { ewma_ms: None, slot: 0, slot_at: None, fails: 0, penalty_until: None, backoff_ms: 0, logged: "ok" }),
            ok: AtomicU64::new(0), err: AtomicU64::new(0), rate_limited: AtomicU64::new(0), spec,
        }
    }

    fn refilled(&self) -> std::sync::MutexGuard<'_, Bucket> {
        let mut b = self.bucket.lock().unwrap();
        let now = Instant::now();
        b.tokens = (b.tokens + now.saturating_duration_since(b.at).as_secs_f64() * self.spec.rps).min(self.cap);
        b.at = now;
        b
    }
    /// Takes `n` tokens if they are there. A batch larger than the bucket is let through on a full bucket and leaves a
    /// debt that keeps the endpoint closed until it is repaid, so the average rate holds for any batch size.
    pub fn take(&self, n: f64) -> bool {
        let mut b = self.refilled();
        if b.tokens >= n.min(self.cap) { b.tokens -= n; true } else { false }
    }
    /// A probe always counts against the bucket and may borrow its one token; it is skipped while there is a debt.
    fn take_probe(&self) -> bool {
        let mut b = self.refilled();
        if b.tokens >= 0.0 { b.tokens -= 1.0; true } else { false }
    }
    #[cfg(test)]
    pub fn tokens(&self) -> f64 { self.refilled().tokens }

    /// Starts a penalty window: 1 s, doubling up to 30 s while rate-limit answers keep coming (it starts over after a
    /// quiet minute); a longer `Retry-After` is honoured up to the same 30 s. None when a window is already open
    /// (answers to requests that left before it opened must not escalate it).
    fn penalise_at(&self, now: Instant, retry_after: Option<Duration>) -> Option<Duration> {
        let mut h = self.h.lock().unwrap();
        let recent = match h.penalty_until {
            Some(u) if u > now => return None,
            Some(u) => now.duration_since(u) < BACKOFF_FORGET,
            None => false,
        };
        h.backoff_ms = if recent { (h.backoff_ms * 2).clamp(BACKOFF_MIN_MS, BACKOFF_MAX_MS) } else { BACKOFF_MIN_MS };
        let d = Duration::from_millis(h.backoff_ms).max(retry_after.unwrap_or_default().min(Duration::from_millis(BACKOFF_MAX_MS)));
        h.penalty_until = Some(now + d);
        h.logged = "penalty";
        Some(d)
    }
    fn penalty_left(&self, now: Instant) -> Duration {
        self.h.lock().unwrap().penalty_until.map_or(Duration::ZERO, |u| u.saturating_duration_since(now))
    }
    /// Where the endpoint should be by now, from its last fresh slot sample (None: no fresh sample, or probes failing).
    fn est_slot(&self, now: Instant) -> Option<u64> {
        let h = self.h.lock().unwrap();
        let age = now.saturating_duration_since(h.slot_at?);
        (h.fails == 0 && age <= self.stale).then(|| h.slot + age.as_millis() as u64 / SLOT_MS)
    }
    /// "ok", or why the endpoint must not be used now.
    fn state(&self, now: Instant, best: u64, cfg: &Cfg) -> &'static str {
        let est = self.est_slot(now);
        let h = self.h.lock().unwrap();
        if h.penalty_until.is_some_and(|u| u > now) { "penalty" }
        else if h.fails >= 2 { "failing" }
        else if est.is_some_and(|s| best > s + cfg.lag_slots) { "lagging" }
        else { "ok" }
    }
    fn latency(&self) -> Option<f64> { self.h.lock().unwrap().ewma_ms }
}

// ───────────────────────────── responses ─────────────────────────────

enum Scan { Ok, Limited { batch: bool }, Invalid }

/// Looks only at the `error` members of a response (a single object or a batch array); results are skipped, not built.
fn scan(b: &[u8]) -> Scan {
    #[derive(Deserialize)]
    struct R { #[serde(default)] error: Option<Value> }
    let limited = |r: &R| r.error.as_ref().is_some_and(is_rate_limit);
    let batch = b.iter().find(|c| !c.is_ascii_whitespace()) == Some(&b'[');
    let hit = if batch { serde_json::from_slice::<Vec<R>>(b).map(|v| v.iter().any(limited)) } else { serde_json::from_slice::<R>(b).map(|r| limited(&r)) };
    match hit { Ok(true) => Scan::Limited { batch }, Ok(false) => Scan::Ok, Err(_) => Scan::Invalid }
}

/// JSON-RPC error that means "not now, ask someone else": codes -32005 (node unhealthy / behind), -32029, 429, or a
/// message that speaks of a rate (as a word: "rate limit", "rate-limited", "ratelimit"), "too many" or "busy".
fn is_rate_limit(e: &Value) -> bool {
    let code = e.get("code").and_then(|c| c.as_i64().or_else(|| c.as_str().and_then(|s| s.parse().ok())));
    if matches!(code, Some(-32005 | -32029 | 429)) { return true; }
    let m = e.get("message").and_then(|m| m.as_str()).unwrap_or("").to_ascii_lowercase();
    m.contains("too many") || m.contains("busy")
        || m.match_indices("rate").any(|(i, _)| i == 0 || !m.as_bytes()[i - 1].is_ascii_alphabetic())
}

fn method_idempotent(m: &str) -> bool { !(m.starts_with("send") || m == "requestAirdrop") }
/// A request (or every element of a batch) that can safely be asked twice.
fn is_idempotent(body: &Value) -> bool {
    let one = |v: &Value| v.get("method").and_then(|m| m.as_str()).is_none_or(method_idempotent);
    match body { Value::Array(a) => a.iter().all(one), v => one(v) }
}

/// JSON-RPC error answering `body` with its own id (one per element for a batch).
pub fn error_reply(body: &Value, code: i64, msg: &str) -> Bytes {
    let one = |v: &Value| json!({"jsonrpc":"2.0","id":v.get("id").cloned().unwrap_or(Value::Null),"error":{"code":code,"message":msg}});
    let v = match body { Value::Array(a) if !a.is_empty() => Value::Array(a.iter().map(one).collect()), v => one(v) };
    Bytes::from(v.to_string())
}

/// Outcome of one try against one endpoint.
enum Try {
    Ok(Bytes),
    /// rate-limit answer; carries the body when it was a batch response (parts of it may have been served)
    Limited(Option<Bytes>),
    /// `delivered`: the endpoint may have received (and executed) the request; `body`: its JSON answer, if any
    Failed { delivered: bool, body: Option<Bytes> },
}

pub enum Fail {
    /// no healthy endpoint with a token, or every one of them failed
    NoUpstream,
    /// a non-idempotent request failed after it may have been delivered: not retried elsewhere
    Upstream(Option<Bytes>),
}

fn retry_after(r: &reqwest::Response) -> Option<Duration> {
    r.headers().get("retry-after")?.to_str().ok()?.trim().parse::<u64>().ok().map(Duration::from_secs)
}

// ───────────────────────────── the pool ─────────────────────────────

pub struct Pool {
    pub eps: Vec<Arc<Endpoint>>,
    pub cfg: Cfg,
    http: reqwest::Client,
    pub hedged: AtomicU64,
    pub failovers: AtomicU64,
}

impl Pool {
    pub fn new(specs: Vec<Spec>, cfg: Cfg) -> Arc<Pool> {
        let http = reqwest::Client::builder()
            .connect_timeout(Duration::from_millis(cfg.try_ms.clamp(200, 1500)))
            .timeout(Duration::from_secs(20))
            .pool_max_idle_per_host(32)
            .tcp_nodelay(true)
            .build()
            .expect("http client");
        Arc::new(Pool { eps: specs.into_iter().map(|s| Arc::new(Endpoint::new(s, &cfg))).collect(), cfg, http, hedged: AtomicU64::new(0), failovers: AtomicU64::new(0) })
    }

    /// Best slot the pool knows of, from fresh samples of endpoints whose probes succeed.
    fn best_slot(&self, now: Instant) -> u64 { self.eps.iter().filter_map(|e| e.est_slot(now)).max().unwrap_or(0) }

    #[cfg(test)]
    pub fn healthy(&self, ep: &Endpoint) -> bool {
        let now = Instant::now();
        ep.state(now, self.best_slot(now), &self.cfg) == "ok"
    }

    /// Healthy endpoints, best first: by weight, then by probe latency (not yet measured counts as slowest).
    fn candidates(&self) -> Vec<Arc<Endpoint>> {
        let now = Instant::now();
        let best = self.best_slot(now);
        let mut v: Vec<(u32, f64, Arc<Endpoint>)> = self.eps.iter().filter(|e| e.state(now, best, &self.cfg) == "ok")
            .map(|e| (e.spec.w, e.latency().unwrap_or(f64::MAX), e.clone())).collect();
        v.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.total_cmp(&b.1)));
        v.into_iter().map(|x| x.2).collect()
    }

    /// Routing order: the healthy endpoints (best first), then every other one as a last resort, soonest out of its penalty
    /// first. A penalty or a lag is a preference, not a ban: when nothing healthy can take the request the pool still tries
    /// the rest once (within their token buckets) instead of refusing, so a burst of "busy" answers can't stop all reads.
    fn ordered(&self) -> Vec<Arc<Endpoint>> {
        let mut v = self.candidates();
        let now = Instant::now();
        let mut rest: Vec<(Duration, u32, Arc<Endpoint>)> = self.eps.iter().filter(|e| !v.iter().any(|x| Arc::ptr_eq(x, e)))
            .map(|e| (e.penalty_left(now), e.spec.w, e.clone())).collect();
        rest.sort_by(|a, b| a.0.cmp(&b.0).then(a.1.cmp(&b.1)));
        v.extend(rest.into_iter().map(|x| x.2));
        v
    }
    /// A burst that finds every bucket empty waits up to `wait_ms` for a token instead of being refused at once.
    async fn wait_token(&self, n: f64) -> Option<Arc<Endpoint>> {
        let until = Instant::now() + Duration::from_millis(self.cfg.wait_ms);
        while Instant::now() < until {
            tokio::time::sleep(Duration::from_millis(20)).await;
            if let Some(ep) = self.ordered().into_iter().find(|ep| ep.take(n)) { return Some(ep); }
        }
        None
    }

    /// Sum of the endpoints' rates: what the whole pool may send per second.
    pub fn total_rps(&self) -> f64 { self.eps.iter().map(|e| e.spec.rps).sum() }

    fn penalise(&self, ep: &Endpoint, retry_after: Option<Duration>) {
        ep.rate_limited.fetch_add(1, Relaxed);
        if let Some(d) = ep.penalise_at(Instant::now(), retry_after) {
            eprintln!("upstream {}: rate-limited, penalty {:.0}s", redact(&ep.spec.url), d.as_secs_f64());
        }
    }

    fn log_state(&self, ep: &Endpoint) {
        let now = Instant::now();
        let st = ep.state(now, self.best_slot(now), &self.cfg);
        let mut h = ep.h.lock().unwrap();
        if h.logged != st {
            eprintln!("upstream {}: {} -> {}", redact(&ep.spec.url), h.logged, st);
            h.logged = st;
        }
    }

    /// One health probe: `getSlot` (processed). Skipped inside a penalty window and while the bucket is in debt.
    pub async fn probe(&self, ep: &Endpoint) {
        const BODY: &str = r#"{"jsonrpc":"2.0","id":0,"method":"getSlot","params":[{"commitment":"processed"}]}"#;
        if ep.penalty_left(Instant::now()) > Duration::ZERO || !ep.take_probe() { return; }
        let t0 = Instant::now();
        let timeout = Duration::from_millis(self.cfg.try_ms.min(self.cfg.health_ms.max(1000)));
        let r = self.http.post(&ep.spec.url).header("content-type", "application/json").header(HOP_HEADER, 1u32).timeout(timeout).body(BODY).send().await;
        // Ok(slot) | Err(true): rate-limited (penalised, not a failure) | Err(false): failed
        let res: Result<u64, bool> = match r {
            Err(_) => Err(false),
            Ok(resp) if resp.status().as_u16() == 429 => { self.penalise(ep, retry_after(&resp)); Err(true) }
            Ok(resp) if !resp.status().is_success() => Err(false),
            Ok(resp) => match resp.bytes().await {
                Err(_) => Err(false),
                Ok(b) => match scan(&b) {
                    Scan::Limited { .. } => { self.penalise(ep, None); Err(true) }
                    Scan::Invalid => Err(false),
                    Scan::Ok => serde_json::from_slice::<Value>(&b).ok().and_then(|v| v.get("result").and_then(|s| s.as_u64())).ok_or(false),
                },
            },
        };
        let now = Instant::now();
        {
            let mut h = ep.h.lock().unwrap();
            match res {
                Ok(slot) => {
                    let ms = now.duration_since(t0).as_secs_f64() * 1000.0;
                    h.ewma_ms = Some(h.ewma_ms.map_or(ms, |e| e * 0.7 + ms * 0.3));
                    (h.slot, h.slot_at, h.fails) = (slot, Some(now), 0);
                }
                Err(false) => h.fails = h.fails.saturating_add(1),
                Err(true) => {}
            }
        }
        self.log_state(ep);
    }

    /// Probes every endpoint once, concurrently.
    #[cfg(test)]
    pub async fn probe_all(&self) { join_all(self.eps.iter().map(|ep| self.probe(ep))).await; }

    /// Background health: one task per endpoint, so a hanging endpoint never delays the others' probes.
    pub fn spawn_health(self: &Arc<Self>) {
        for ep in &self.eps {
            let (pool, ep) = (self.clone(), ep.clone());
            tokio::spawn(async move {
                loop {
                    pool.probe(&ep).await;
                    tokio::time::sleep(ep.probe_every).await;
                }
            });
        }
    }

    /// One try: the caller has already taken the tokens.
    async fn attempt(&self, ep: Arc<Endpoint>, payload: Bytes, try_ms: u64, hops: u32) -> Try {
        let r = self.http.post(&ep.spec.url).header("content-type", "application/json").header(HOP_HEADER, hops + 1)
            .timeout(Duration::from_millis(try_ms)).body(payload).send().await;
        let resp = match r {
            Ok(resp) => resp,
            Err(e) => {
                ep.err.fetch_add(1, Relaxed);
                // a refused or unreachable endpoint is certain enough to count towards "failing" without waiting for the
                // probe; a timeout is not (a heavy method on a healthy node), the probe decides that
                if e.is_connect() {
                    { let mut h = ep.h.lock().unwrap(); h.fails = h.fails.saturating_add(1); }
                    self.log_state(&ep);
                }
                return Try::Failed { delivered: !e.is_connect(), body: None };
            }
        };
        let status = resp.status();
        if status.as_u16() == 429 {
            self.penalise(&ep, retry_after(&resp));
            return Try::Limited(None);
        }
        let Ok(b) = resp.bytes().await else {
            ep.err.fetch_add(1, Relaxed);
            return Try::Failed { delivered: true, body: None };
        };
        match scan(&b) {
            Scan::Limited { batch } => { self.penalise(&ep, None); Try::Limited(batch.then_some(b)) }
            Scan::Ok if status.is_success() => { ep.ok.fetch_add(1, Relaxed); Try::Ok(b) }
            Scan::Ok => { ep.err.fetch_add(1, Relaxed); Try::Failed { delivered: true, body: Some(b) } }
            Scan::Invalid => { ep.err.fetch_add(1, Relaxed); Try::Failed { delivered: true, body: None } }
        }
    }

    /// Routes one request (an object, or a batch array that travels as one request and costs its length in tokens).
    ///
    /// Healthy endpoints with a token are tried in `(w, latency)` order, each at most once. With one try in flight for
    /// `HEDGE_MS` the next endpoint is raced against it; the first usable answer wins. A non-idempotent request
    /// (`send*`, `requestAirdrop`, or a batch holding one) is never hedged and moves to another endpoint only when it
    /// was certainly not executed (connection refused, or an explicit rate-limit rejection).
    pub async fn forward(&self, body: &Value, o: Opts) -> Result<Bytes, Fail> {
        if o.hops >= MAX_HOPS { return Err(Fail::NoUpstream); }
        let n = match body { Value::Array(a) => a.len().max(1) as f64, _ => 1.0 };
        let idem = is_idempotent(body);
        let payload = Bytes::from(serde_json::to_vec(body).map_err(|_| Fail::NoUpstream)?);
        let try_ms = o.try_ms.unwrap_or(self.cfg.try_ms);
        let hedge = if idem && o.hedge { self.cfg.hedge_ms } else { 0 };
        let mut order = self.ordered().into_iter();
        let mut next = move || order.by_ref().find(|ep| ep.take(n));
        let mut tried = 0usize;
        let mut inflight = FuturesUnordered::new();
        let mut launched = Instant::now();
        let (mut more, mut failed) = (true, false);
        loop {
            if inflight.is_empty() {
                let ep = match next() {
                    Some(ep) => ep,
                    None if tried == 0 => match self.wait_token(n).await { Some(ep) => ep, None => return Err(Fail::NoUpstream) },
                    None => return Err(Fail::NoUpstream),
                };
                tried += 1;
                if failed { self.failovers.fetch_add(1, Relaxed); failed = false; }
                inflight.push(self.attempt(ep, payload.clone(), try_ms, o.hops));
                launched = Instant::now();
            }
            let hedge_at = tokio::time::Instant::from_std(launched + Duration::from_millis(hedge));
            tokio::select! {
                biased;
                t = inflight.next() => match t {
                    Some(Try::Ok(b)) => return Ok(b),
                    Some(Try::Limited(Some(b))) if !idem => return Ok(b),
                    Some(Try::Failed { delivered: true, body }) if !idem => return Err(Fail::Upstream(body)),
                    Some(_) => if inflight.is_empty() { failed = true } else { self.failovers.fetch_add(1, Relaxed); },
                    None => {}
                },
                _ = tokio::time::sleep_until(hedge_at), if hedge > 0 && more && inflight.len() == 1 => match next() {
                    Some(ep) => {
                        tried += 1;
                        self.hedged.fetch_add(1, Relaxed);
                        inflight.push(self.attempt(ep, payload.clone(), try_ms, o.hops));
                        launched = Instant::now();
                    }
                    None => more = false,
                },
            }
        }
    }

    /// `forward` that always yields a JSON-RPC reply: `(false, error body)` carries the request id(s).
    pub async fn rpc(&self, body: &Value, o: Opts) -> (bool, Bytes) {
        match self.forward(body, o).await {
            Ok(b) => (true, b),
            Err(Fail::Upstream(Some(b))) => (false, b),
            Err(Fail::Upstream(None)) => (false, error_reply(body, -32000, "upstream failed (non-idempotent method, not retried)")),
            Err(Fail::NoUpstream) => (false, error_reply(body, -32000, "no upstream available")),
        }
    }

    /// Internal client: one call through the pool, its `result` or a log-safe error.
    pub async fn call(&self, method: &str, params: Value, o: Opts) -> Result<Value, String> {
        let body = json!({"jsonrpc":"2.0","id":1,"method":method,"params":params});
        let b = self.forward(&body, o).await.map_err(|_| format!("{method}: no upstream available"))?;
        let mut v: Value = serde_json::from_slice(&b).map_err(|e| format!("{method}: {e}"))?;
        if let Some(e) = v.get("error").filter(|e| !e.is_null()) {
            let text: String = e.to_string().chars().take(200).collect();
            return Err(format!("{method}: {}", redact(&text)));
        }
        v.get_mut("result").map(Value::take).ok_or_else(|| format!("{method}: no result"))
    }

    /// sendTransaction backstop: the same request to every healthy `send=1` endpoint that has a token, concurrently and
    /// best effort. Returns how many endpoints answered.
    pub async fn send_all(&self, body: &Value, hops: u32) -> usize {
        let Ok(payload) = serde_json::to_vec(body).map(Bytes::from) else { return 0 };
        let eps: Vec<_> = self.candidates().into_iter().filter(|e| e.spec.send && e.take(1.0)).collect();
        let tries = join_all(eps.into_iter().map(|ep| self.attempt(ep, payload.clone(), self.cfg.try_ms, hops))).await;
        tries.iter().filter(|t| matches!(t, Try::Ok(_))).count()
    }

    /// `{"hedged", "failovers", "upstreams": [...]}` for the stats line (URLs redacted).
    pub fn stats(&self) -> Value {
        let now = Instant::now();
        let best = self.best_slot(now);
        let ups: Vec<Value> = self.eps.iter().map(|e| {
            let healthy = e.state(now, best, &self.cfg) == "ok";
            let (lat, slot, fails) = { let h = e.h.lock().unwrap(); (h.ewma_ms, h.slot, h.fails) };
            json!({
                "url": redact(&e.spec.url), "healthy": healthy, "latency_ms": lat.map(|l| (l * 10.0).round() / 10.0), "slot": slot,
                "ok": e.ok.load(Relaxed), "err": e.err.load(Relaxed), "rate_limited": e.rate_limited.load(Relaxed),
                "penalty_s": (e.penalty_left(now).as_secs_f64() * 10.0).ceil() / 10.0,
                "fails": fails, "rps": e.spec.rps, "w": e.spec.w, "send": e.spec.send,
            })
        }).collect();
        json!({"hedged": self.hedged.load(Relaxed), "failovers": self.failovers.load(Relaxed), "upstreams": ups})
    }
}

// ───────────────────────────── tests ─────────────────────────────

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{extract::State, http::{HeaderMap, StatusCode}, response::{IntoResponse, Response}, routing::post, Json, Router};

    /// Local mock upstream on an ephemeral port.
    #[derive(Default)]
    struct Mock {
        name: &'static str,
        /// requests other than the health probe
        hits: AtomicU64,
        probes: AtomicU64,
        slot: AtomicU64,
        delay_ms: AtomicU64,
        /// 0 answer, 1 HTTP 429, 2 JSON-RPC -32005, 3 HTTP 500 with a JSON-RPC error body
        mode: AtomicU64,
        last: Mutex<Option<Value>>,
        last_hop: Mutex<Option<String>>,
    }

    async fn serve(State(m): State<Arc<Mock>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
        let probe = body.get("method").and_then(|x| x.as_str()) == Some("getSlot");
        if probe { m.probes.fetch_add(1, Relaxed); } else {
            m.hits.fetch_add(1, Relaxed);
            *m.last.lock().unwrap() = Some(body.clone());
            *m.last_hop.lock().unwrap() = headers.get(HOP_HEADER).and_then(|v| v.to_str().ok()).map(str::to_string);
        }
        let d = m.delay_ms.load(Relaxed);
        if d > 0 { tokio::time::sleep(Duration::from_millis(d)).await; }
        let id = body.get("id").cloned().unwrap_or(Value::Null);
        match m.mode.load(Relaxed) {
            1 => return (StatusCode::TOO_MANY_REQUESTS, "Too many requests").into_response(),
            2 => return Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32005,"message":"Node is behind by 42 slots"}})).into_response(),
            3 => return (StatusCode::INTERNAL_SERVER_ERROR, Json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32603,"message":"boom"}}))).into_response(),
            _ => {}
        }
        let one = |v: &Value| {
            let method = v.get("method").and_then(|x| x.as_str()).unwrap_or("");
            let result = if method == "getSlot" { json!(m.slot.load(Relaxed)) } else { json!({"from": m.name, "method": method}) };
            json!({"jsonrpc":"2.0","id":v.get("id").cloned().unwrap_or(Value::Null),"result":result})
        };
        Json(match &body { Value::Array(a) => Value::Array(a.iter().map(one).collect()), v => one(v) }).into_response()
    }

    async fn mock(name: &'static str) -> (Arc<Mock>, String) {
        let m = Arc::new(Mock { name, ..Default::default() });
        m.slot.store(1000, Relaxed);
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", l.local_addr().unwrap());
        let app = Router::new().route("/", post(serve)).with_state(m.clone());
        tokio::spawn(async move { axum::serve(l, app).await.unwrap() });
        (m, url)
    }

    /// A URL nothing listens on.
    async fn dead_url() -> String {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        format!("http://{}", l.local_addr().unwrap())
    }

    fn cfg() -> Cfg { Cfg { health_ms: 2000, lag_slots: 25, hedge_ms: 0, try_ms: 1000, wait_ms: 0 } }
    fn pool(items: &[String], cfg: Cfg) -> Arc<Pool> { Pool::new(parse_list(&items.join(",")).unwrap(), cfg) }
    fn req(id: u64, method: &str) -> Value { json!({"jsonrpc":"2.0","id":id,"method":method,"params":[]}) }
    fn parsed(b: &Bytes) -> Value { serde_json::from_slice(b).unwrap() }
    async fn from(p: &Pool, body: &Value) -> String {
        let (ok, b) = p.rpc(body, Opts::default()).await;
        assert!(ok, "request failed: {}", String::from_utf8_lossy(&b));
        parsed(&b)["result"]["from"].as_str().unwrap().to_string()
    }

    #[test]
    fn parse_upstreams_items_and_defaults() {
        let v = parse_list("http://127.0.0.1:8896, https://api.example.com/?api-key=k|rps=25|w=3|send=0 ,http://127.0.0.1:8896|w=2").unwrap();
        assert_eq!(v.len(), 3);
        assert_eq!(v[0], Spec { url: "http://127.0.0.1:8896".into(), rps: 200.0, w: 1, send: true });
        assert_eq!(v[1], Spec { url: "https://api.example.com/?api-key=k".into(), rps: 25.0, w: 3, send: false });
        assert_eq!(v[2], Spec { url: "http://127.0.0.1:8896".into(), rps: 8.0, w: 2, send: true });
        assert_eq!(default_rps("http://localhost:8899"), 200.0);
        assert_eq!(default_rps("https://user:pw@rpc.example.com:443/x"), 8.0);
        // the single-endpoint variables take the same item syntax, but not a list
        assert_eq!(parse_item("https://rpc.example.com|rps=50").unwrap().rps, 50.0);
        assert!(parse_item("http://127.0.0.1:8897,http://127.0.0.1:8896").is_err());
        for bad in ["ftp://x", "http://x|rps=0", "http://x|rps=fast", "http://x|w=-1", "http://x|send=2", "http://x|burst=3", "http://x|rps", ""] {
            assert!(parse_list(bad).is_err(), "{bad}");
        }
        // a config error never echoes a key
        let e = parse_item("htps://api.example.com/?api-key=SECRET_KEY").unwrap_err();
        assert!(!e.contains("SECRET_KEY"), "{e}");
    }

    #[test]
    fn redact_strips_query_strings_and_long_path_tokens() {
        assert_eq!(redact("https://mainnet.helius-rpc.com/?api-key=YOUR_API_KEY_1234_ef"), "https://mainnet.helius-rpc.com/?***");
        assert_eq!(redact("https://x.quiknode.pro/0123456789abcdef0123456789abcdef/"), "https://x.quiknode.pro/***/");
        assert_eq!(redact("https://solana-mainnet.g.alchemy.com/v2/AbCdEfGhIjKlMnOpQrSt"), "https://solana-mainnet.g.alchemy.com/v2/***");
        assert_eq!(redact("http://127.0.0.1:8896"), "http://127.0.0.1:8896");
        assert_eq!(redact("http://127.0.0.1:8896/rpc"), "http://127.0.0.1:8896/rpc");
        assert_eq!(redact("wss://user:hunter2@rpc.example.com/ws"), "wss://***@rpc.example.com/ws");
        assert_eq!(
            redact("error sending request for url (https://a.example/v2/SECRETSECRETSECRET?x=1): timed out"),
            "error sending request for url (https://a.example/v2/***?***): timed out"
        );
        assert_eq!(redact("two https://a.example/?k=1 and http://b.example/LONGLONGLONGLONG/x"), "two https://a.example/?*** and http://b.example/***/x");
        assert_eq!(redact("bad param api-key=SECRET&x=1 here"), "bad param api-key=***&x=1 here");
        assert_eq!(redact("nothing to hide"), "nothing to hide");
    }

    #[test]
    fn rate_limit_errors_are_recognised() {
        for e in [
            json!({"code":-32005,"message":"Node is behind by 42 slots"}), json!({"code":-32029,"message":"x"}), json!({"code":429,"message":"x"}),
            json!({"code":-32000,"message":"Rate limit exceeded"}), json!({"code":-32000,"message":"you are being rate-limited"}),
            json!({"code":-32000,"message":"Too many requests for a specific RPC call"}), json!({"code":-32000,"message":"server busy"}),
            json!({"code":"429","message":"x"}),
        ] {
            assert!(is_rate_limit(&e), "{e}");
        }
        for e in [
            json!({"code":-32602,"message":"Invalid params: unable to generate a strategy"}), json!({"code":-32002,"message":"Transaction simulation failed"}),
            json!({"code":-32601,"message":"Method not found"}), json!("string error"),
        ] {
            assert!(!is_rate_limit(&e), "{e}");
        }
        assert!(matches!(scan(br#"{"jsonrpc":"2.0","id":1,"result":{"value":[1,2,{"error":"inner"}]}}"#), Scan::Ok));
        assert!(matches!(scan(br#" [{"id":1,"result":1},{"id":2,"error":{"code":429,"message":"x"}}]"#), Scan::Limited { batch: true }));
        assert!(matches!(scan(br#"{"id":1,"error":{"code":-32029,"message":"x"}}"#), Scan::Limited { batch: false }));
        assert!(matches!(scan(b"<html>502 Bad Gateway</html>"), Scan::Invalid));
        assert!(is_idempotent(&req(1, "getAccountInfo")) && is_idempotent(&req(1, "simulateTransaction")));
        assert!(!is_idempotent(&req(1, "sendTransaction")) && !is_idempotent(&req(1, "requestAirdrop")));
        assert!(!is_idempotent(&json!([req(1, "getSlot"), req(2, "sendTransaction")])));
    }

    #[test]
    fn penalty_backoff_doubles_from_1s_to_30s() {
        let ep = Endpoint::new(parse_item("http://rpc.example.com").unwrap(), &cfg());
        let mut now = Instant::now();
        let mut seen = vec![];
        for _ in 0..7 {
            let d = ep.penalise_at(now, None).unwrap();
            // a second rate-limit answer inside the window (a request that left earlier) does not escalate
            assert!(ep.penalise_at(now + d / 2, None).is_none());
            assert!(ep.penalty_left(now + d / 2) > Duration::ZERO);
            seen.push(d.as_secs());
            now += d + Duration::from_millis(10);
            assert_eq!(ep.penalty_left(now), Duration::ZERO);
        }
        assert_eq!(seen, [1, 2, 4, 8, 16, 30, 30]);
        // a quiet minute forgets the escalation
        now += BACKOFF_FORGET + Duration::from_secs(1);
        assert_eq!(ep.penalise_at(now, None).unwrap().as_secs(), 1);
        // Retry-After is honoured, capped at the maximum backoff
        now += Duration::from_secs(120);
        assert_eq!(ep.penalise_at(now, Some(Duration::from_secs(7))).unwrap().as_secs(), 7);
        now += Duration::from_secs(120);
        assert_eq!(ep.penalise_at(now, Some(Duration::from_secs(600))).unwrap().as_secs(), 30);
    }

    #[tokio::test]
    async fn failover_on_429_with_penalty() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        a.mode.store(1, Relaxed);
        let p = pool(&[format!("{ua}|w=0"), format!("{ub}|w=1")], cfg());
        // the preferred endpoint answers 429: the same request is served by the next one
        assert_eq!(from(&p, &req(7, "getBalance")).await, "b");
        assert_eq!((a.hits.load(Relaxed), b.hits.load(Relaxed)), (1, 1));
        assert_eq!(p.failovers.load(Relaxed), 1);
        assert_eq!(p.eps[0].rate_limited.load(Relaxed), 1);
        let left = p.eps[0].penalty_left(Instant::now());
        assert!(left > Duration::from_millis(500) && left <= Duration::from_secs(1), "{left:?}");
        assert!(!p.healthy(&p.eps[0]) && p.healthy(&p.eps[1]));
        // inside the penalty window it is neither asked nor probed
        a.mode.store(0, Relaxed);
        for i in 0..5 { assert_eq!(from(&p, &req(i, "getBalance")).await, "b"); }
        p.probe_all().await;
        assert_eq!((a.hits.load(Relaxed), a.probes.load(Relaxed), b.probes.load(Relaxed)), (1, 0, 1));
        let s = p.stats();
        assert_eq!(s["failovers"], 1);
        assert_eq!(s["upstreams"][0]["healthy"], false);
        assert_eq!(s["upstreams"][0]["rate_limited"], 1);
        assert!(s["upstreams"][0]["penalty_s"].as_f64().unwrap() > 0.0);
        assert_eq!(s["upstreams"][1]["ok"], 6);
        // after the window it is preferred again
        tokio::time::sleep(p.eps[0].penalty_left(Instant::now()) + Duration::from_millis(20)).await;
        assert_eq!(from(&p, &req(9, "getBalance")).await, "a");
    }

    #[tokio::test]
    async fn failover_on_jsonrpc_rate_limit_error() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        a.mode.store(2, Relaxed);
        let p = pool(&[format!("{ua}|w=0"), format!("{ub}|w=1")], cfg());
        assert_eq!(from(&p, &req(1, "getBalance")).await, "b");
        assert_eq!((a.hits.load(Relaxed), b.hits.load(Relaxed)), (1, 1));
        assert!(p.eps[0].penalty_left(Instant::now()) > Duration::ZERO);
        assert_eq!(p.eps[0].rate_limited.load(Relaxed), 1);
        // a probe that is answered with a rate-limit error penalises as well (and is not a failure)
        let p2 = pool(&[ua], cfg());
        p2.probe_all().await;
        assert!(p2.eps[0].penalty_left(Instant::now()) > Duration::ZERO);
        assert_eq!(p2.stats()["upstreams"][0]["fails"], 0);
    }

    #[tokio::test]
    async fn lagging_endpoint_skipped() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        a.slot.store(1000, Relaxed);
        b.slot.store(1026, Relaxed);
        let p = pool(&[format!("{ua}|w=0"), format!("{ub}|w=1")], cfg());
        p.probe_all().await;
        // 26 slots behind the best (> LAG_SLOTS 25): skipped although it is the preferred one
        assert!(!p.healthy(&p.eps[0]) && p.healthy(&p.eps[1]));
        for i in 0..4 { assert_eq!(from(&p, &req(i, "getAccountInfo")).await, "b"); }
        assert_eq!(a.hits.load(Relaxed), 0);
        let s = p.stats();
        assert_eq!((s["upstreams"][0]["healthy"].clone(), s["upstreams"][0]["slot"].clone(), s["upstreams"][1]["slot"].clone()), (json!(false), json!(1000), json!(1026)));
        assert!(s["upstreams"][0]["latency_ms"].as_f64().unwrap() > 0.0);
        // it catches up to within the allowed lag: used again
        a.slot.store(1010, Relaxed);
        p.probe_all().await;
        assert!(p.healthy(&p.eps[0]));
        assert_eq!(from(&p, &req(9, "getAccountInfo")).await, "a");
    }

    #[tokio::test]
    async fn failing_endpoint_unhealthy_after_two_failures_and_recovers() {
        let (b, ub) = mock("b").await;
        let p = pool(&[format!("{}|w=0", dead_url().await), format!("{ub}|w=1")], cfg());
        p.probe_all().await;
        assert!(p.healthy(&p.eps[0]), "one failure is not enough");
        // still listed: the request finds it dead and moves on (a refused connection counts as the second failure)
        assert_eq!(from(&p, &req(1, "getBalance")).await, "b");
        assert!(!p.healthy(&p.eps[0]));
        assert_eq!(p.failovers.load(Relaxed), 1);
        assert_eq!(from(&p, &req(2, "getBalance")).await, "b");
        assert_eq!((p.failovers.load(Relaxed), b.hits.load(Relaxed)), (1, 2));
        assert_eq!(p.stats()["upstreams"][0]["err"], 1);
        // HTTP 500 from a live endpoint: probes fail twice, then a good probe brings it back
        let (c, uc) = mock("c").await;
        let p = pool(&[uc], cfg());
        c.mode.store(3, Relaxed);
        p.probe_all().await;
        p.probe_all().await;
        assert!(!p.healthy(&p.eps[0]));
        c.mode.store(0, Relaxed);
        p.probe_all().await;
        assert!(p.healthy(&p.eps[0]));
    }

    #[tokio::test]
    async fn hedged_request_returns_faster_endpoint() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        a.delay_ms.store(600, Relaxed);
        let p = pool(&[format!("{ua}|w=0"), format!("{ub}|w=1")], Cfg { hedge_ms: 40, ..cfg() });
        let t0 = Instant::now();
        assert_eq!(from(&p, &req(1, "getAccountInfo")).await, "b");
        let took = t0.elapsed();
        assert!(took >= Duration::from_millis(40) && took < Duration::from_millis(400), "{took:?}");
        assert_eq!((a.hits.load(Relaxed), b.hits.load(Relaxed)), (1, 1));
        assert_eq!((p.hedged.load(Relaxed), p.failovers.load(Relaxed)), (1, 0));
        assert_eq!(p.stats()["hedged"], 1);
        // a fast first endpoint is not hedged
        a.delay_ms.store(0, Relaxed);
        assert_eq!(from(&p, &req(2, "getAccountInfo")).await, "a");
        assert_eq!((p.hedged.load(Relaxed), b.hits.load(Relaxed)), (1, 1));
        // the hedge loses to a rate-limit answer: the slow first endpoint still delivers
        a.delay_ms.store(150, Relaxed);
        b.mode.store(1, Relaxed);
        assert_eq!(from(&p, &req(3, "getAccountInfo")).await, "a");
        assert_eq!(p.hedged.load(Relaxed), 2);
        // a non-idempotent method is never sent twice
        b.mode.store(0, Relaxed);
        tokio::time::sleep(p.eps[1].penalty_left(Instant::now()) + Duration::from_millis(20)).await;
        let hits_b = b.hits.load(Relaxed);
        assert_eq!(from(&p, &req(4, "requestAirdrop")).await, "a");
        assert_eq!((p.hedged.load(Relaxed), b.hits.load(Relaxed)), (2, hits_b));
        // HEDGE_MS=0 disables hedging
        let p0 = pool(&[format!("{ua}|w=0"), format!("{ub}|w=1")], cfg());
        assert_eq!(from(&p0, &req(5, "getAccountInfo")).await, "a");
        assert_eq!(p0.hedged.load(Relaxed), 0);
    }

    #[tokio::test]
    async fn token_bucket_caps_endpoint_and_others_take_overflow() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        // rps=3: a burst of 3, then one more every 333 ms
        let p = pool(&[format!("{ua}|rps=3|w=0"), format!("{ub}|rps=100|w=1")], cfg());
        let t0 = Instant::now();
        for i in 0..12 { from(&p, &req(i, "getBalance")).await; }
        let allowed = 3 + (t0.elapsed().as_secs_f64() * 3.0).ceil() as u64;
        let (ha, hb) = (a.hits.load(Relaxed), b.hits.load(Relaxed));
        assert!((3..=allowed).contains(&ha), "preferred endpoint got {ha}, bucket allows {allowed}");
        assert_eq!(ha + hb, 12);
        assert!(hb >= 12 - allowed);
        // overflow is routing, not failure
        assert_eq!(p.failovers.load(Relaxed), 0);
        // the bucket refills at its rate
        tokio::time::sleep(Duration::from_millis(400)).await;
        assert_eq!(from(&p, &req(99, "getBalance")).await, "a");
        // with every bucket empty the request is refused locally instead of exceeding a limit
        let p = pool(&[format!("{ua}|rps=1")], cfg());
        assert_eq!(from(&p, &req(1, "getBalance")).await, "a");
        let (ok, body) = p.rpc(&req(2, "getBalance"), Opts::default()).await;
        assert!(!ok);
        assert_eq!(parsed(&body)["error"]["message"], "no upstream available");
        // probes count against the bucket too
        let p = pool(&[format!("{ua}|rps=2")], cfg());
        p.probe_all().await;
        assert!(p.eps[0].tokens() < 1.1);
        assert_eq!(from(&p, &req(1, "getBalance")).await, "a");
        assert!(!p.rpc(&req(2, "getBalance"), Opts::default()).await.0);
    }

    #[tokio::test]
    async fn batch_forwarded_intact_and_counts_tokens() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        let p = pool(&[format!("{ua}|rps=6|w=0"), format!("{ub}|rps=20|w=1")], cfg());
        let batch = json!([
            {"jsonrpc":"2.0","id":1,"method":"getBalance","params":["11111111111111111111111111111111",{"commitment":"processed"}]},
            {"jsonrpc":"2.0","id":"two","method":"getSlot","params":[]},
            {"jsonrpc":"2.0","id":3,"method":"getAccountInfo","params":["x",{"encoding":"base64","dataSlice":{"offset":0,"length":8}}]},
            {"jsonrpc":"2.0","id":4,"method":"getLatestBlockhash"},
        ]);
        let (ok, body) = p.rpc(&batch, Opts::default()).await;
        assert!(ok);
        // one request to one endpoint, body unchanged, answers in order with their ids
        assert_eq!((a.hits.load(Relaxed), b.hits.load(Relaxed)), (1, 0));
        assert_eq!(a.last.lock().unwrap().clone().unwrap(), batch);
        assert_eq!(a.last_hop.lock().unwrap().as_deref(), Some("1"));
        let r = parsed(&body);
        assert_eq!(r.as_array().unwrap().len(), 4);
        assert_eq!((r[0]["id"].clone(), r[1]["id"].clone(), r[3]["id"].clone()), (json!(1), json!("two"), json!(4)));
        assert_eq!(r[1]["result"], 1000);
        assert_eq!(r[2]["result"]["method"], "getAccountInfo");
        // it cost 4 of the 6 tokens: a batch of 6 no longer fits there and goes, whole, to the other endpoint
        let t = p.eps[0].tokens();
        assert!((2.0..4.0).contains(&t), "{t}");
        let big = Value::Array((0..6).map(|i| req(i, "getBalance")).collect());
        let (ok, body) = p.rpc(&big, Opts::default()).await;
        assert!(ok);
        assert_eq!((a.hits.load(Relaxed), b.hits.load(Relaxed)), (1, 1));
        assert_eq!(b.last.lock().unwrap().clone().unwrap(), big);
        assert_eq!(parsed(&body).as_array().unwrap().len(), 6);
        let t = p.eps[1].tokens();
        assert!((14.0..19.0).contains(&t), "{t}");
        // a batch larger than a whole bucket passes on a full one and leaves a debt
        let p = pool(&[format!("{ua}|rps=2")], cfg());
        assert!(p.rpc(&big, Opts::default()).await.0);
        assert!(p.eps[0].tokens() < -3.0);
        assert!(!p.rpc(&req(1, "getBalance"), Opts::default()).await.0);
    }

    /// Every endpoint penalised ("busy" from all of them at once): reads keep flowing as soon as one of them answers again.
    #[tokio::test]
    async fn all_penalised_still_serves_when_one_recovers() {
        let (a, ua) = mock("a").await; let (b, ub) = mock("b").await;
        a.mode.store(1, Relaxed); b.mode.store(1, Relaxed);
        let p = pool(&[ua, ub], cfg());
        assert!(!p.rpc(&req(1, "getBalance"), Opts::default()).await.0);
        assert!(p.eps[0].penalty_left(Instant::now()) > Duration::ZERO && p.eps[1].penalty_left(Instant::now()) > Duration::ZERO);
        b.mode.store(0, Relaxed); // b answers again while both are still inside their penalty windows
        assert!(p.rpc(&req(2, "getBalance"), Opts::default()).await.0, "served through the last-resort order");
    }

    #[tokio::test]
    async fn no_upstream_error_keeps_id() {
        let (a, ua) = mock("a").await;
        a.mode.store(1, Relaxed);
        let p = pool(&[ua, dead_url().await], cfg());
        for id in [json!(42), json!("abc-7"), Value::Null] {
            let (ok, body) = p.rpc(&json!({"jsonrpc":"2.0","id":id,"method":"getBalance","params":[]}), Opts::default()).await;
            assert!(!ok);
            assert_eq!(parsed(&body), json!({"jsonrpc":"2.0","id":id,"error":{"code":-32000,"message":"no upstream available"}}));
        }
        // a penalty is a preference, not a ban: with nothing healthy left each request still tries the penalised endpoint once
        assert_eq!(a.hits.load(Relaxed), 3);
        // a batch gets one error per element, each with its id
        let (ok, body) = p.rpc(&json!([req(5, "getSlot"), req(6, "getBalance")]), Opts::default()).await;
        assert!(!ok);
        let r = parsed(&body);
        assert_eq!((r[0]["id"].clone(), r[1]["id"].clone(), r[1]["error"]["code"].clone()), (json!(5), json!(6), json!(-32000)));
        // the internal client reports it without the url
        let e = p.call("getSlot", json!([]), Opts::default()).await.unwrap_err();
        assert_eq!(e, "getSlot: no upstream available");
    }

    #[tokio::test]
    async fn non_idempotent_not_retried_after_a_response() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        a.mode.store(3, Relaxed);
        let p = pool(&[format!("{ua}|w=0"), format!("{ub}|w=1")], cfg());
        // an idempotent read moves on after the HTTP 500
        assert_eq!(from(&p, &req(1, "getBalance")).await, "b");
        // a non-idempotent call does not: the upstream's own error comes back, the other endpoint is not asked
        let (ok, body) = p.rpc(&req(2, "requestAirdrop"), Opts::default()).await;
        assert!(!ok);
        assert_eq!(parsed(&body)["error"]["message"], "boom");
        assert_eq!(parsed(&body)["id"], 2);
        assert_eq!((a.hits.load(Relaxed), b.hits.load(Relaxed)), (2, 1));
        // … nor after a timeout (it may have been executed)
        a.mode.store(0, Relaxed);
        a.delay_ms.store(300, Relaxed);
        let (ok, body) = p.rpc(&req(3, "sendTransaction"), Opts { try_ms: Some(80), ..Default::default() }).await;
        assert!(!ok);
        assert_eq!(parsed(&body)["id"], 3);
        assert_eq!(b.hits.load(Relaxed), 1);
        // an explicit rate-limit rejection was not executed: that one may go elsewhere
        a.delay_ms.store(0, Relaxed);
        a.mode.store(1, Relaxed);
        assert_eq!(from(&p, &req(4, "requestAirdrop")).await, "b");
    }

    #[tokio::test]
    async fn backstop_goes_to_every_healthy_send_endpoint() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        let (c, uc) = mock("c").await;
        let (d, ud) = mock("d").await;
        let (e, ue) = mock("e").await;
        d.slot.store(900, Relaxed); // lagging
        e.mode.store(1, Relaxed); // rate-limits
        let p = pool(&[format!("{ua}|w=0"), format!("{ub}|w=5|rps=2"), format!("{uc}|send=0"), ud, ue, dead_url().await], cfg());
        p.probe_all().await;
        let tx = req(1, "sendTransaction");
        // a and b take it (weights do not matter); c is send=0, d lags, e is in its penalty window, the last one is dead
        assert_eq!(p.send_all(&tx, 0).await, 2);
        assert_eq!([&a, &b, &c, &d, &e].map(|m| m.hits.load(Relaxed)), [1, 1, 0, 0, 0]);
        assert_eq!(a.last.lock().unwrap().clone().unwrap(), tx);
        // tokens are respected: b (rps=2, one spent on the probe) has none left for the next one
        assert_eq!(p.send_all(&tx, 0).await, 1);
        assert_eq!([&a, &b].map(|m| m.hits.load(Relaxed)), [2, 1]);
        // reads still reach the send=0 endpoint
        let p = pool(&[format!("{uc}|send=0")], cfg());
        assert_eq!(from(&p, &req(2, "getBalance")).await, "c");
    }

    #[tokio::test]
    async fn hop_limit_stops_forwarding_loops() {
        let (a, ua) = mock("a").await;
        let p = pool(&[ua], cfg());
        let (ok, _) = p.rpc(&req(1, "getBalance"), Opts { hops: 1, ..Default::default() }).await;
        assert!(ok);
        assert_eq!(a.last_hop.lock().unwrap().as_deref(), Some("2"));
        let (ok, body) = p.rpc(&req(2, "getBalance"), Opts { hops: MAX_HOPS, ..Default::default() }).await;
        assert!(!ok);
        assert_eq!(parsed(&body)["id"], 2);
        assert_eq!(a.hits.load(Relaxed), 1);
    }

    #[tokio::test]
    async fn internal_call_returns_result_through_the_pool() {
        let (a, ua) = mock("a").await;
        let (b, ub) = mock("b").await;
        a.mode.store(1, Relaxed);
        b.slot.store(4242, Relaxed);
        let p = pool(&[format!("{ua}|w=0"), format!("{ub}|w=1")], cfg());
        assert_eq!(p.call("getSlot", json!([{"commitment":"processed"}]), Opts::default()).await.unwrap(), 4242);
        assert_eq!(p.call("getSlotLeaders", json!([1, 2]), Opts { hedge: false, try_ms: Some(5000), hops: 0 }).await.unwrap()["from"], "b");
    }
}
