//! txsend — local JSON-RPC proxy that lands transactions faster.
//!
//! `sendTransaction` is decoded and sent straight to the TPU (QUIC) of the leaders of the next `FANOUT` slots, and, as a
//! backstop, forwarded with `skipPreflight` to every healthy upstream RPC that takes sends (the same signature twice is
//! harmless: the cluster de-duplicates). Every other method is forwarded unchanged through the upstream pool (`pool.rs`:
//! health probes, per-endpoint token buckets, hedged requests, failover), so a client only changes its RPC URL.
//!
//! Leader tracking: `getSlotLeaders` for the next ~1000 slots (refreshed when fewer than 200 remain), `getClusterNodes`
//! for the leaders' `tpu_quic` sockets (every 5 minutes, plus on a miss), both through the pool, and the current slot
//! from the upstream's `slotSubscribe` stream (falls back to polling `getSlot` processed through the pool, every 200 ms
//! or slower when the pool's rate budget is small, when the socket drops).
//!
//! Env: UPSTREAMS (comma-separated `url[|rps=N][|w=N][|send=0|1]`), else UPSTREAM | RPC (one such item),
//! UPSTREAM_WS | WS (ws(s); default derived from the first upstream), HEALTH_MS (2000), LAG_SLOTS (25), HEDGE_MS (120,
//! 0 = off), TRY_MS (2500), LISTEN (127.0.0.1:8897), FANOUT (slots ahead to cover, default 8), ALSO_RPC (1 = also forward
//! sendTransaction upstream, default 1), STATS (path for a JSON stats line every 60 s; also printed).
//! Never logs request bodies; upstream URLs are only ever printed redacted.

mod pool;

use axum::{
    extract::State,
    http::{header::CONTENT_TYPE, HeaderMap, StatusCode},
    response::{IntoResponse, Response},
    routing::post,
    Json, Router,
};
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use futures_util::StreamExt;
use pool::{Opts, Pool};
use serde_json::{json, Value};
use solana_connection_cache::{connection_cache::NewConnectionConfig, nonblocking::client_connection::ClientConnection};
use solana_pubkey::Pubkey;
use solana_pubsub_client::nonblocking::pubsub_client::PubsubClient;
use solana_quic_client::{QuicConfig, QuicConnectionCache, QuicConnectionManager};
use std::{
    collections::HashMap,
    net::SocketAddr,
    str::FromStr,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, RwLock,
    },
    time::{Duration, Instant},
};

fn env(k: &str, d: &str) -> String { std::env::var(k).unwrap_or_else(|_| d.to_string()) }

struct Leaders {
    first_slot: u64,
    leaders: Vec<Pubkey>,
    tpu: HashMap<Pubkey, SocketAddr>,
    nodes_at: Instant,
}
impl Leaders {
    fn socket_for(&self, slot: u64) -> Option<SocketAddr> {
        let i = slot.checked_sub(self.first_slot)? as usize;
        self.tpu.get(self.leaders.get(i)?).copied()
    }
}

struct App {
    pool: Arc<Pool>,
    slot: AtomicU64,
    leaders: RwLock<Option<Leaders>>,
    cache: QuicConnectionCache,
    fanout: u64,
    also_rpc: bool,
    st: Stats,
}
#[derive(Default)]
struct Stats { sent: AtomicU64, tpu_ok: AtomicU64, tpu_err: AtomicU64, no_leader: AtomicU64, fwd: AtomicU64, fwd_err: AtomicU64, slot_src: AtomicU64 }

/// Leaders of the next `fanout` slots starting at the current one, one socket per distinct leader.
fn targets(app: &App) -> Vec<SocketAddr> {
    let slot = app.slot.load(Ordering::Relaxed);
    let g = app.leaders.read().unwrap();
    let Some(l) = g.as_ref() else { return vec![] };
    let mut out: Vec<SocketAddr> = vec![];
    for s in slot..slot + app.fanout {
        if let Some(a) = l.socket_for(s) { if !out.contains(&a) { out.push(a); } }
    }
    out
}

async fn send_tpu(app: Arc<App>, wire: Vec<u8>) {
    let addrs = targets(&app);
    if addrs.is_empty() { app.st.no_leader.fetch_add(1, Ordering::Relaxed); return; }
    let wire = Arc::new(wire);
    let mut jobs = vec![];
    for a in addrs {
        let (app, wire) = (app.clone(), wire.clone());
        jobs.push(tokio::spawn(async move {
            let conn = app.cache.get_nonblocking_connection(&a);
            match tokio::time::timeout(Duration::from_millis(1500), conn.send_data(&wire)).await {
                Ok(Ok(())) => app.st.tpu_ok.fetch_add(1, Ordering::Relaxed),
                _ => app.st.tpu_err.fetch_add(1, Ordering::Relaxed),
            };
        }));
    }
    for j in jobs { let _ = j.await; }
}

fn signature_of(wire: &[u8]) -> Option<String> {
    // legacy and v0 messages both start with the compact signature count followed by 64-byte signatures
    let n = *wire.first()? as usize;
    if n == 0 || wire.len() < 1 + 64 * n { return None; }
    Some(bs58::encode(&wire[1..65]).into_string())
}

fn reply(status: StatusCode, body: impl Into<axum::body::Body>) -> Response {
    (status, [(CONTENT_TYPE, "application/json")], body.into()).into_response()
}
fn reply_json(v: Value) -> Response { reply(StatusCode::OK, v.to_string()) }

async fn handle(State(app): State<Arc<App>>, headers: HeaderMap, Json(body): Json<Value>) -> Response {
    let id = body.get("id").cloned().unwrap_or(Value::Null);
    // set by another txsend that lists this one as an upstream: bounds forwarding between peers
    let hops = headers.get(pool::HOP_HEADER).and_then(|v| v.to_str().ok()).and_then(|v| v.parse::<u32>().ok()).unwrap_or(0);
    if body.get("method").and_then(|m| m.as_str()) != Some("sendTransaction") {
        // single requests and batches (arrays) alike; the upstream's answer is passed on byte for byte
        let (ok, bytes) = app.pool.rpc(&body, Opts { hops, ..Opts::default() }).await;
        if !ok { app.st.fwd_err.fetch_add(1, Ordering::Relaxed); }
        return reply(if ok { StatusCode::OK } else { StatusCode::BAD_GATEWAY }, bytes);
    }
    let params = body.get("params").and_then(|p| p.as_array()).cloned().unwrap_or_default();
    let Some(raw) = params.first().and_then(|v| v.as_str()) else {
        return reply_json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"missing transaction"}}));
    };
    let enc = params.get(1).and_then(|o| o.get("encoding")).and_then(|e| e.as_str()).unwrap_or("base58");
    let wire = if enc == "base64" { B64.decode(raw).ok() } else { bs58::decode(raw).into_vec().ok() };
    let Some(wire) = wire else {
        return reply_json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"bad transaction encoding"}}));
    };
    let Some(sig) = signature_of(&wire) else {
        return reply_json(json!({"jsonrpc":"2.0","id":id,"error":{"code":-32602,"message":"malformed transaction"}}));
    };
    app.st.sent.fetch_add(1, Ordering::Relaxed);
    // TPU first (the latency path), upstreams in parallel as the backstop; the caller gets its signature back at once —
    // a slow or unreachable leader must never hold up the sender (QUIC sends are counted in the stats, not awaited)
    tokio::spawn(send_tpu(app.clone(), wire.clone()));
    // a transaction that another txsend relayed here (hops > 0) goes to the leaders only: relaying it on to this pool's
    // upstreams, which may include that very peer, would bounce it between the two
    if app.also_rpc && hops == 0 {
        let app2 = app.clone();
        let mut b = body.clone();
        if let Some(arr) = b.get_mut("params").and_then(|p| p.as_array_mut()) {
            let opts = arr.get(1).cloned().unwrap_or(json!({}));
            let mut opts = if opts.is_object() { opts } else { json!({}) };
            opts["skipPreflight"] = json!(true);
            if opts.get("maxRetries").is_none() { opts["maxRetries"] = json!(2); }
            if arr.len() > 1 { arr[1] = opts } else { arr.push(opts) }
        }
        tokio::spawn(async move {
            // every healthy send=1 upstream with a token, concurrently; an error only counts when none of them took it
            app2.st.fwd.fetch_add(1, Ordering::Relaxed);
            if app2.pool.send_all(&b, hops).await == 0 { app2.st.fwd_err.fetch_add(1, Ordering::Relaxed); }
        });
    }
    reply_json(json!({"jsonrpc":"2.0","id":id,"result":sig}))
}

/// Current slot (processed) from the best healthy upstream.
async fn get_slot(pool: &Pool) -> Result<u64, String> {
    pool.call("getSlot", json!([{"commitment":"processed"}]), Opts::default()).await?.as_u64().ok_or_else(|| "getSlot: not a number".to_string())
}

async fn refresh_leaders(app: &App) -> Result<(), String> {
    let slot = app.slot.load(Ordering::Relaxed).max(get_slot(&app.pool).await?);
    let start = slot.saturating_sub(8); // a little behind: the slot estimate may lag the cluster
    let v = app.pool.call("getSlotLeaders", json!([start, 1000]), Opts::default()).await?;
    let leaders: Vec<Pubkey> = v.as_array().and_then(|a| a.iter().map(|p| Pubkey::from_str(p.as_str()?).ok()).collect()).ok_or("getSlotLeaders: bad response")?;
    let (need_nodes, mut tpu, nodes_at) = {
        let g = app.leaders.read().unwrap();
        match g.as_ref() {
            Some(l) if l.nodes_at.elapsed() < Duration::from_secs(300) && leaders.iter().all(|p| l.tpu.contains_key(p)) => (false, l.tpu.clone(), l.nodes_at),
            _ => (true, HashMap::new(), Instant::now()),
        }
    };
    if need_nodes {
        tpu.clear();
        // several MB on mainnet: one endpoint, a generous timeout, no second copy raced against it
        let nodes = app.pool.call("getClusterNodes", json!([]), Opts { try_ms: Some(15_000), hedge: false, hops: 0 }).await?;
        for n in nodes.as_array().ok_or("getClusterNodes: bad response")? {
            let pk = n.get("pubkey").and_then(|p| p.as_str()).and_then(|p| Pubkey::from_str(p).ok());
            let a = n.get("tpuQuic").and_then(|a| a.as_str()).and_then(|a| a.parse::<SocketAddr>().ok());
            if let (Some(pk), Some(a)) = (pk, a) { tpu.insert(pk, a); }
        }
    }
    *app.leaders.write().unwrap() = Some(Leaders { first_slot: start, leaders, tpu, nodes_at });
    Ok(())
}

async fn leader_loop(app: Arc<App>) {
    loop {
        let due = {
            let g = app.leaders.read().unwrap();
            match g.as_ref() {
                None => true,
                Some(l) => app.slot.load(Ordering::Relaxed) + 200 > l.first_slot + l.leaders.len() as u64 || l.nodes_at.elapsed() > Duration::from_secs(300),
            }
        };
        if due {
            if let Err(e) = refresh_leaders(&app).await { eprintln!("leaders: {e}"); tokio::time::sleep(Duration::from_secs(2)).await; continue; }
        }
        tokio::time::sleep(Duration::from_millis(400)).await;
    }
}

async fn slot_loop(app: Arc<App>, ws: String) {
    loop {
        // preferred: the upstream's slot stream
        if !ws.is_empty() {
            if let Ok(c) = PubsubClient::new(&ws).await {
                if let Ok((mut s, _unsub)) = c.slot_subscribe().await {
                    app.st.slot_src.store(1, Ordering::Relaxed);
                    while let Ok(Some(info)) = tokio::time::timeout(Duration::from_secs(5), s.next()).await {
                        // the node has processed `slot`; the leader of slot+1 is the earliest one still taking transactions
                        app.slot.store(info.slot + 1, Ordering::Relaxed);
                    }
                }
            }
        }
        // fallback: poll for ~10 s, then try the stream again. Polls take tokens like any request, so they are paced to
        // use at most a quarter of the pool's rate: every 200 ms on a local upstream, 500 ms on one public endpoint
        app.st.slot_src.store(2, Ordering::Relaxed);
        let every = Duration::from_millis(((4000.0 / app.pool.total_rps()) as u64).clamp(200, 2000));
        let until = Instant::now() + Duration::from_secs(10);
        while Instant::now() < until {
            if let Ok(s) = get_slot(&app.pool).await { app.slot.store(s + 1, Ordering::Relaxed); }
            tokio::time::sleep(every).await;
        }
    }
}

async fn stats_loop(app: Arc<App>, path: String) {
    loop {
        tokio::time::sleep(Duration::from_secs(60)).await;
        let g = app.leaders.read().unwrap();
        let (known, covered) = g.as_ref().map(|l| (l.tpu.len(), targets(&app).len())).unwrap_or((0, 0));
        drop(g);
        let s = &app.st;
        let src = ["none", "ws", "poll"][s.slot_src.load(Ordering::Relaxed) as usize % 3];
        let mut line = json!({"slot": app.slot.load(Ordering::Relaxed), "slot_src": src,
            "sent": s.sent.load(Ordering::Relaxed), "tpu_ok": s.tpu_ok.load(Ordering::Relaxed), "tpu_err": s.tpu_err.load(Ordering::Relaxed),
            "no_leader": s.no_leader.load(Ordering::Relaxed), "fwd": s.fwd.load(Ordering::Relaxed), "fwd_err": s.fwd_err.load(Ordering::Relaxed),
            "tpu_known": known, "targets_now": covered, "fanout": app.fanout});
        // hedged, failovers, upstreams: [{url (redacted), healthy, latency_ms, slot, ok, err, rate_limited, penalty_s, …}]
        if let (Some(l), Value::Object(p)) = (line.as_object_mut(), app.pool.stats()) { l.extend(p); }
        println!("{line}");
        if !path.is_empty() { let _ = std::fs::write(&path, line.to_string()); }
    }
}

#[tokio::main]
async fn main() {
    // UPSTREAMS (a list), else one endpoint as before: UPSTREAM, else RPC (the pusher's variable, shared via its env file),
    // else the local proxy
    let specs = match std::env::var("UPSTREAMS") {
        Ok(list) if !list.trim().is_empty() => pool::parse_list(&list).map_err(|e| format!("UPSTREAMS: {e}")),
        _ => pool::parse_item(&std::env::var("UPSTREAM").or_else(|_| std::env::var("RPC")).unwrap_or_else(|_| "http://127.0.0.1:8896".into()))
            .map(|s| vec![s]).map_err(|e| format!("UPSTREAM: {e}")),
    };
    let specs = specs.unwrap_or_else(|e| { eprintln!("config: {e}"); std::process::exit(2) });
    let num = |k: &str, d: u64| env(k, "").trim().parse::<u64>().unwrap_or(d);
    let cfg = pool::Cfg { health_ms: num("HEALTH_MS", 2000).max(100), lag_slots: num("LAG_SLOTS", 25), hedge_ms: num("HEDGE_MS", 120), try_ms: num("TRY_MS", 2500).max(50), wait_ms: num("WAIT_MS", 400) };
    // the slot stream: UPSTREAM_WS, else WS (the signer's variable, shared via ws.env), else derived from the first upstream
    let ws = std::env::var("UPSTREAM_WS").or_else(|_| std::env::var("WS")).unwrap_or_else(|_| specs[0].url.replacen("http", "ws", 1));
    let ups: Vec<String> = specs.iter().map(|s| format!("{} rps={} w={} send={}", pool::redact(&s.url), s.rps, s.w, s.send as u8)).collect();
    let pool = Pool::new(specs, cfg);
    let listen = env("LISTEN", "127.0.0.1:8897");
    // 8 slots = the current leader's remaining slots plus the next leader: its QUIC handshake happens on a transaction
    // that is early for it rather than on the first one it must land
    let fanout = env("FANOUT", "8").parse().unwrap_or(8u64).clamp(1, 16);
    let also_rpc = env("ALSO_RPC", "1") == "1";
    let quic = QuicConfig::new().expect("quic config");
    let cache = QuicConnectionCache::new("txsend", QuicConnectionManager::new_with_connection_config(quic), 4).expect("quic cache");
    let app = Arc::new(App { pool: pool.clone(), slot: AtomicU64::new(0), leaders: RwLock::new(None), cache, fanout, also_rpc, st: Stats::default() });
    pool.spawn_health();
    tokio::spawn(slot_loop(app.clone(), ws));
    tokio::spawn(leader_loop(app.clone()));
    tokio::spawn(stats_loop(app.clone(), env("STATS", "")));
    println!(
        "txsend listening on {listen} upstreams [{}] health_ms {} lag_slots {} hedge_ms {} try_ms {} fanout {fanout} also_rpc {also_rpc}",
        ups.join(", "), cfg.health_ms, cfg.lag_slots, cfg.hedge_ms, cfg.try_ms
    );
    let router = Router::new().route("/", post(handle)).with_state(app);
    let l = tokio::net::TcpListener::bind(&listen).await.expect("bind");
    axum::serve(l, router).await.unwrap();
}
