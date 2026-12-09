//! Solator Production Event-Driven Rust Keeper (`solator-keeper` v2.0)
//!
//! Decoupled 8-worker concurrent architecture for Devnet & competitive Mainnet execution:
//! 1. `blockhash_and_fee_worker`: 1.2s blockhash/`lastValidBlockHeight` + 10s dynamic priority fees
//! 2. `ws_stream_worker`: real-time `slotSubscribe` + `accountSubscribe`(Markets) + `programSubscribe`(Users/TriggerBooks)
//! 3. `reconcile_worker`: startup bootstrap + post-reconnect & periodic anti-entropy `StateMirror` sync
//! 4. `oracle_hub_worker`: event-triggered + heartbeat 16-market/TX `IX_HUB_UPSERT_BATCH` sync
//! 5. `execution_worker`: sub-50ms RAM-indexed Liquidation (`IX_GRID_LIQUIDATE`), instant `UseAdl`/`NoFill`
//!    escalation (`IX_ADL_RANK` + `IX_BACKSTOP`), and `TriggerBook` (`IX_TRIG_BOOK_EXEC`) executor
//! 6. `claim_worker`: dedicated `GridBook` `mms[0..8]` + `ledger[0..32]` `IX_GRID_CLAIM` settlement crank
//! 7. `confirm_tracker_worker`: in-flight dedup, `getSignatureStatuses` polling, urgent TX re-broadcast
//! 8. `watchdog_worker` & `health_server`: optional UTC-daily-capped SOL guard + localhost `/health`

mod confirm;
mod layout;
mod mirror;
mod rpc;
mod state;
mod stream;
mod tx;

use base64::Engine as _;
use confirm::{AdlEscalation, ConfirmTracker, DedupKey, TrackedMeta};
use ed25519_dalek::SigningKey;
use layout::{
    evaluate_fired_triggers, evaluate_liquidation_targets, parse_grid_claims_slice, parse_market,
    parse_trigger_book, parse_user_positions, select_adl_counterparty, FiredTrigger,
    MarketSnapshot, Pubkey, DISC_TRIG_BOOK, DISC_USER, GB_CLAIMS_SLICE_LEN, GB_MMS_OFF,
    TRIG_BOOK_SIZE, ZERO_KEY,
};
use mirror::StateMirror;
use rpc::{FeeBounds, RpcTransport, SendOutcome};
use serde::Deserialize;
use serde_json::{json, Value};
use state::{
    current_utc_day, now_ms, now_secs, run_health_server, CooldownMap, DailyTopupGuard,
    KeeperMetrics,
};
use std::{
    collections::{HashMap, HashSet},
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use stream::{derive_ws_url, run_ws_stream_loop, MarketSubSpec};
use tokio::sync::{mpsc, watch, Notify, RwLock};
use tracing::{debug, error, info, warn};
use tx::{
    build_atomic_hub_liq_bundle, decode_pubkey, encode_pubkey, ix_adl_rank, ix_backstop,
    ix_grid_claim, ix_grid_liquidate, ix_hub_upsert_batch, ix_system_transfer, ix_trig_book_exec,
    pack_ix_batches, short_key, HubUpsertItem, Instruction,
};

const MAX_LIQ_QTY: u64 = 1_000_000_000;

#[derive(Deserialize)]
struct HubMarketCfg {
    slot_idx: u8,
    market: String,
    #[serde(default = "default_imr")]
    imr_bps: u16,
    #[serde(default = "default_mmr")]
    mmr_bps: u16,
}

fn default_imr() -> u16 {
    500
}
fn default_mmr() -> u16 {
    250
}

#[derive(Deserialize)]
struct HubCfgFile {
    program_id: String,
    oracle_hub: String,
    markets: Vec<HubMarketCfg>,
}

#[derive(Deserialize)]
struct GridMarketCfg {
    coin: String,
    market: String,
    grid_book: String,
}

#[derive(Deserialize)]
struct GridCfgFile {
    markets: Vec<GridMarketCfg>,
}

#[derive(Clone)]
struct ResolvedHubMarket {
    slot_idx: u8,
    market: Pubkey,
    market_b58: String,
    fallback_imr: u16,
    fallback_mmr: u16,
}

#[derive(Clone)]
struct ResolvedGridMarket {
    coin: String,
    market: Pubkey,
    grid_book: Pubkey,
    grid_book_b58: String,
}

#[derive(Clone)]
struct WatchdogWallet {
    name: String,
    pubkey: Pubkey,
    pubkey_b58: String,
    min_lamports: u64,
    topup_lamports: u64,
}

struct Config {
    program_id: Pubkey,
    program_id_b58: String,
    oracle_hub: Pubkey,
    oracle_hub_b58: String,
    signer: SigningKey,
    payer: Pubkey,
    keeper_user: Option<Pubkey>,
    hub_markets: Vec<ResolvedHubMarket>,
    hub_slot_by_market: HashMap<Pubkey, u8>,
    grid_markets: Vec<ResolvedGridMarket>,
    grid_by_market: HashMap<Pubkey, (String, Pubkey)>,
    fallback_extra: HashMap<Pubkey, (Pubkey, Pubkey)>,
    read_urls: Vec<String>,
    send_urls: Vec<String>,
    ws_enabled: bool,
    ws_url: String,
    simulate_before_send: bool,
    atomic_hub_liq: bool,
    max_claim_batch: usize,
    max_trigger_batch: usize,
    include_mm_claims: bool,
    topup_enabled: bool,
    max_daily_topup_lamports: u64,
    watchdog_wallets: Vec<WatchdogWallet>,
    jito_tip_lamports: u64,
    fee_bounds: FeeBounds,
    max_txs_per_burst: usize,
    reconcile_secs: u64,
    hub_heartbeat_secs: u64,
    hub_move_bps: u64,
    claim_scan_secs: u64,
    health_port: u16,
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

fn env_bool(key: &str, default: bool) -> bool {
    match std::env::var(key).ok().as_deref() {
        Some("1") | Some("true") | Some("TRUE") | Some("yes") => true,
        Some("0") | Some("false") | Some("FALSE") | Some("no") => false,
        _ => default,
    }
}

fn split_urls(raw: &str) -> Vec<String> {
    raw.split(',')
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

fn load_keypair(path: &str) -> Result<(SigningKey, Pubkey), String> {
    let text = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read keypair '{path}': {e}"))?;
    let bytes: Vec<u8> = serde_json::from_str(&text)
        .map_err(|e| format!("failed to parse keypair JSON '{path}': {e}"))?;
    if bytes.len() != 64 {
        return Err(format!(
            "keypair '{path}' has {} bytes (expected 64)",
            bytes.len()
        ));
    }
    let mut sec = [0u8; 32];
    let mut pubk = [0u8; 32];
    sec.copy_from_slice(&bytes[..32]);
    pubk.copy_from_slice(&bytes[32..64]);
    let sk = SigningKey::from_bytes(&sec);
    if sk.verifying_key().to_bytes() != pubk {
        return Err(format!("keypair '{path}' public key mismatch"));
    }
    Ok((sk, pubk))
}

fn load_fallback_extra(path: &str) -> HashMap<Pubkey, (Pubkey, Pubkey)> {
    let mut out = HashMap::new();
    let Ok(text) = std::fs::read_to_string(path) else {
        return out;
    };
    let Ok(val) = serde_json::from_str::<Value>(&text) else {
        return out;
    };
    let entries: Vec<&Value> = match val.get("markets") {
        Some(Value::Array(arr)) => arr.iter().collect(),
        Some(Value::Object(map)) => map.values().collect(),
        _ => return out,
    };
    for m in entries {
        let accs = m.get("accounts").filter(|v| v.is_object()).unwrap_or(m);
        let mk_s = accs
            .get("market")
            .or_else(|| m.get("market"))
            .and_then(|v| v.as_str());
        let ins_s = accs
            .get("insurance")
            .or_else(|| m.get("insurance"))
            .and_then(|v| v.as_str());
        let rk_s = accs
            .get("rank")
            .or_else(|| accs.get("adl_rank"))
            .or_else(|| m.get("rank"))
            .and_then(|v| v.as_str());
        if let (Some(mk), Some(ins), Some(rk)) = (mk_s, ins_s, rk_s) {
            if let (Ok(mk_k), Ok(ins_k), Ok(rk_k)) =
                (decode_pubkey(mk), decode_pubkey(ins), decode_pubkey(rk))
            {
                out.insert(mk_k, (ins_k, rk_k));
            }
        }
    }
    out
}

fn parse_watchdog_wallets(raw: &str) -> Result<Vec<WatchdogWallet>, String> {
    let arr: Vec<Value> =
        serde_json::from_str(raw).map_err(|e| format!("invalid SOLATOR_WATCHDOG_WALLETS: {e}"))?;
    let mut out = Vec::with_capacity(arr.len());
    for item in arr {
        let Some(row) = item.as_array() else {
            continue;
        };
        if row.len() < 4 {
            continue;
        }
        let name = row[0].as_str().unwrap_or("wallet").to_string();
        let pk_str = row[1].as_str().unwrap_or("");
        let min_sol = row[2].as_f64().unwrap_or(0.0).max(0.0);
        let topup_sol = row[3].as_f64().unwrap_or(0.0).max(0.0);
        let pk = decode_pubkey(pk_str)?;
        out.push(WatchdogWallet {
            name,
            pubkey: pk,
            pubkey_b58: pk_str.to_string(),
            min_lamports: (min_sol * 1e9) as u64,
            topup_lamports: (topup_sol * 1e9) as u64,
        });
    }
    Ok(out)
}

fn load_config() -> Result<Config, String> {
    let hub_path = std::env::var("SOLATOR_ORACLE_HUB_CFG")
        .unwrap_or_else(|_| "config/oracle_hub.json".to_string());
    let grid_path = std::env::var("SOLATOR_GRID_MARKETS_CFG")
        .unwrap_or_else(|_| "config/grid_markets.json".to_string());
    let state_path = std::env::var("SOLATOR_STATE_JSON")
        .unwrap_or_else(|_| "config/state-v2.json".to_string());
    let keypair_path = std::env::var("SOLATOR_KEEPER_KEYPAIR")
        .map_err(|_| "SOLATOR_KEEPER_KEYPAIR env var is required".to_string())?;

    let hub_cfg: HubCfgFile = serde_json::from_str(
        &std::fs::read_to_string(&hub_path).map_err(|e| format!("read '{hub_path}': {e}"))?,
    )
    .map_err(|e| format!("parse '{hub_path}': {e}"))?;

    let grid_cfg: GridCfgFile = serde_json::from_str(
        &std::fs::read_to_string(&grid_path).map_err(|e| format!("read '{grid_path}': {e}"))?,
    )
    .map_err(|e| format!("parse '{grid_path}': {e}"))?;

    let program_id = decode_pubkey(&hub_cfg.program_id)?;
    let oracle_hub = decode_pubkey(&hub_cfg.oracle_hub)?;
    let (signer, payer) = load_keypair(&keypair_path)?;

    let keeper_user = match std::env::var("SOLATOR_KEEPER_USER").ok() {
        Some(s) if !s.trim().is_empty() => Some(decode_pubkey(s.trim())?),
        _ => None,
    };

    let mut hub_markets = Vec::with_capacity(hub_cfg.markets.len());
    let mut hub_slot_by_market = HashMap::with_capacity(hub_cfg.markets.len());
    for m in hub_cfg.markets {
        let mk = decode_pubkey(&m.market)?;
        hub_slot_by_market.insert(mk, m.slot_idx);
        hub_markets.push(ResolvedHubMarket {
            slot_idx: m.slot_idx,
            market: mk,
            market_b58: m.market,
            fallback_imr: m.imr_bps,
            fallback_mmr: m.mmr_bps,
        });
    }

    let mut grid_markets = Vec::with_capacity(grid_cfg.markets.len());
    let mut grid_by_market = HashMap::with_capacity(grid_cfg.markets.len());
    for m in grid_cfg.markets {
        let mk = decode_pubkey(&m.market)?;
        let gb = decode_pubkey(&m.grid_book)?;
        grid_by_market.insert(mk, (m.coin.clone(), gb));
        grid_markets.push(ResolvedGridMarket {
            coin: m.coin,
            market: mk,
            grid_book: gb,
            grid_book_b58: m.grid_book,
        });
    }

    let primary_read = std::env::var("SOLATOR_RPC_READ")
        .unwrap_or_else(|_| "https://api.devnet.solana.com".to_string());
    let mut read_urls = split_urls(&primary_read);
    if let Ok(fb) = std::env::var("SOLATOR_RPC_FALLBACK") {
        for u in split_urls(&fb) {
            if !read_urls.contains(&u) {
                read_urls.push(u);
            }
        }
    }
    let send_urls = match std::env::var("SOLATOR_RPC_SEND") {
        Ok(s) if !s.trim().is_empty() => split_urls(&s),
        _ => read_urls.clone(),
    };
    let ws_url = match std::env::var("SOLATOR_WS_URL") {
        Ok(s) if !s.trim().is_empty() => s.trim().to_string(),
        _ => derive_ws_url(read_urls.first().map(|s| s.as_str()).unwrap_or("")),
    };

    let watchdog_wallets = match std::env::var("SOLATOR_WATCHDOG_WALLETS") {
        Ok(raw) if !raw.trim().is_empty() => parse_watchdog_wallets(&raw)?,
        _ => Vec::new(),
    };
    let max_daily_sol: f64 = std::env::var("SOLATOR_MAX_DAILY_TOPUP_SOL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(3.0);

    let min_norm = env_u64("SOLATOR_CU_PRICE_MIN", 25_000);
    let max_norm = env_u64("SOLATOR_CU_PRICE_MAX", 250_000).max(min_norm);
    let min_urg = env_u64("SOLATOR_CU_PRICE_URGENT_MIN", 50_000).max(min_norm);
    let max_urg = env_u64("SOLATOR_CU_PRICE_URGENT_MAX", 1_000_000).max(min_urg);

    Ok(Config {
        program_id,
        program_id_b58: hub_cfg.program_id,
        oracle_hub,
        oracle_hub_b58: hub_cfg.oracle_hub,
        signer,
        payer,
        keeper_user,
        hub_markets,
        hub_slot_by_market,
        grid_markets,
        grid_by_market,
        fallback_extra: load_fallback_extra(&state_path),
        read_urls,
        send_urls,
        ws_enabled: env_bool("SOLATOR_WS_ENABLED", true),
        ws_url,
        simulate_before_send: env_bool("SOLATOR_SIMULATE_BEFORE_SEND", true),
        atomic_hub_liq: env_bool("SOLATOR_ATOMIC_HUB_LIQ", true),
        max_claim_batch: (env_u64("SOLATOR_MAX_CLAIM_BATCH", 6) as usize).clamp(1, 6),
        max_trigger_batch: (env_u64("SOLATOR_MAX_TRIGGER_BATCH", 4) as usize).clamp(1, 6),
        include_mm_claims: env_bool("SOLATOR_INCLUDE_MM_CLAIMS", false),
        topup_enabled: env_bool("SOLATOR_TOPUP_ENABLED", false),
        max_daily_topup_lamports: (max_daily_sol.max(0.0) * 1e9) as u64,
        watchdog_wallets,
        jito_tip_lamports: env_u64("SOLATOR_JITO_TIP_LAMPORTS", 0),
        fee_bounds: FeeBounds {
            min_normal: min_norm,
            max_normal: max_norm,
            min_urgent: min_urg,
            max_urgent: max_urg,
        },
        max_txs_per_burst: env_u64("SOLATOR_MAX_TXS_PER_BURST", 24) as usize,
        reconcile_secs: env_u64("SOLATOR_RECONCILE_SECS", 30).max(5),
        hub_heartbeat_secs: env_u64("SOLATOR_HUB_HEARTBEAT_SECS", 45),
        hub_move_bps: env_u64("SOLATOR_HUB_MOVE_BPS", 25),
        claim_scan_secs: env_u64("SOLATOR_CLAIM_SCAN_SECS", 3).max(1),
        health_port: env_u64("SOLATOR_KEEPER_HEALTH_PORT", 19600) as u16,
    })
}

async fn reconcile_markets_once(
    cfg: &Config,
    rpc: &RpcTransport,
    mirror: &Arc<RwLock<StateMirror>>,
    metrics: &KeeperMetrics,
) -> usize {
    let mut fetched = Vec::with_capacity(cfg.hub_markets.len());
    for chunk in cfg.hub_markets.chunks(100) {
        let keys: Vec<&str> = chunk.iter().map(|m| m.market_b58.as_str()).collect();
        let Ok(res) = rpc
            .rpc_read(
                "getMultipleAccounts",
                json!([keys, { "encoding": "base64", "commitment": "confirmed" }]),
            )
            .await
        else {
            continue;
        };
        let Some(vals) = res.get("value").and_then(|v| v.as_array()) else {
            continue;
        };
        for (m, acc) in chunk.iter().zip(vals.iter()) {
            let Some(b64) = acc.pointer("/data/0").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                continue;
            };
            if let Some(snap) = parse_market(m.market, &raw, m.fallback_imr, m.fallback_mmr) {
                fetched.push(snap);
            }
        }
    }

    let n = fetched.len();
    if n > 0 {
        let mut guard = mirror.write().await;
        for snap in fetched {
            guard.upsert_market(snap);
        }
        metrics
            .mirrored_markets
            .store(guard.markets.len() as u64, Ordering::Relaxed);
    }
    n
}

async fn reconcile_full_snapshot(
    cfg: &Config,
    rpc: &RpcTransport,
    mirror: &Arc<RwLock<StateMirror>>,
    metrics: &KeeperMetrics,
) {
    // Refresh current slot too (useful if WS is temporarily offline)
    if let Ok(slot_v) = rpc
        .rpc_read("getSlot", json!([{ "commitment": "confirmed" }]))
        .await
    {
        if let Some(s) = slot_v.as_u64() {
            metrics.current_slot.store(s, Ordering::Relaxed);
        }
    }

    let mkts_ok = reconcile_markets_once(cfg, rpc, mirror, metrics).await;

    // Reconcile Users
    let user_disc_b64 = base64::engine::general_purpose::STANDARD.encode(DISC_USER.to_le_bytes());
    let users_res = rpc
        .rpc_read(
            "getProgramAccounts",
            json!([
                cfg.program_id_b58,
                {
                    "encoding": "base64",
                    "commitment": "confirmed",
                    "filters": [
                        { "memcmp": { "offset": 0, "bytes": user_disc_b64, "encoding": "base64" } }
                    ]
                }
            ]),
        )
        .await;
    if let Ok(Value::Array(items)) = users_res {
        let mut parsed = Vec::with_capacity(items.len());
        for item in items {
            let Some(pk_s) = item.get("pubkey").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(pk) = decode_pubkey(pk_s) else {
                continue;
            };
            let Some(b64) = item.pointer("/account/data/0").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                continue;
            };
            if let Some(u) = parse_user_positions(pk, &raw) {
                if !u.positions.is_empty() {
                    parsed.push(u);
                }
            }
        }
        let mut guard = mirror.write().await;
        guard.replace_all_users(parsed);
        metrics
            .mirrored_users
            .store(guard.users.len() as u64, Ordering::Relaxed);
    }

    // Reconcile TriggerBooks
    let tb_disc_b58 = bs58::encode(&DISC_TRIG_BOOK.to_le_bytes()).into_string();
    let tbs_res = rpc
        .rpc_read(
            "getProgramAccounts",
            json!([
                cfg.program_id_b58,
                {
                    "encoding": "base64",
                    "commitment": "confirmed",
                    "filters": [
                        { "dataSize": TRIG_BOOK_SIZE },
                        { "memcmp": { "offset": 0, "bytes": tb_disc_b58 } }
                    ]
                }
            ]),
        )
        .await;
    if let Ok(Value::Array(items)) = tbs_res {
        let mut parsed = Vec::with_capacity(items.len());
        for item in items {
            let Some(pk_s) = item.get("pubkey").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(pk) = decode_pubkey(pk_s) else {
                continue;
            };
            let Some(b64) = item.pointer("/account/data/0").and_then(|v| v.as_str()) else {
                continue;
            };
            let Ok(raw) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                continue;
            };
            if let Some(tb) = parse_trigger_book(pk, &raw) {
                parsed.push(tb);
            }
        }
        let mut guard = mirror.write().await;
        guard.replace_all_trigger_books(parsed);
        metrics
            .mirrored_trigger_books
            .store(guard.trigger_books.len() as u64, Ordering::Relaxed);
    }

    metrics.reconciliations.fetch_add(1, Ordering::Relaxed);
    metrics.last_reconcile_ms.store(now_ms(), Ordering::Relaxed);
    debug!(
        markets = mkts_ok,
        users = metrics.mirrored_users.load(Ordering::Relaxed),
        tbs = metrics.mirrored_trigger_books.load(Ordering::Relaxed),
        "StateMirror reconciled"
    );
}

async fn run_reconcile_worker(
    cfg: Arc<Config>,
    rpc: RpcTransport,
    mirror: Arc<RwLock<StateMirror>>,
    metrics: Arc<KeeperMetrics>,
    reconcile_notify: Arc<Notify>,
    hub_notify: Arc<Notify>,
    engine_notify: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut full_counter: u64 = 0;
    loop {
        let ws_up = metrics.ws_connected.load(Ordering::Relaxed);
        // When WS is healthy, full reconcile every `reconcile_secs`.
        // When WS is disconnected, fast-poll markets every 3s and full reconcile every 9s.
        if ws_up || full_counter % 3 == 0 {
            reconcile_full_snapshot(&cfg, &rpc, &mirror, &metrics).await;
        } else {
            reconcile_markets_once(&cfg, &rpc, &mirror, &metrics).await;
        }
        full_counter = full_counter.wrapping_add(1);
        hub_notify.notify_one();
        engine_notify.notify_one();

        let wait = if metrics.ws_connected.load(Ordering::Relaxed) {
            Duration::from_secs(cfg.reconcile_secs)
        } else {
            Duration::from_secs(3)
        };

        tokio::select! {
            _ = shutdown.changed() => break,
            _ = reconcile_notify.notified() => {
                // Force full snapshot on WS reconnect
                full_counter = 0;
            }
            _ = tokio::time::sleep(wait) => {}
        }
    }
}

async fn run_oracle_hub_worker(
    cfg: Arc<Config>,
    rpc: RpcTransport,
    mirror: Arc<RwLock<StateMirror>>,
    tracker: ConfirmTracker,
    metrics: Arc<KeeperMetrics>,
    hub_notify: Arc<Notify>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut last_hub_px: HashMap<Pubkey, (u64, Instant)> = HashMap::new();

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = hub_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(5)) => {}
        }

        let now = Instant::now();
        let dirty: Vec<HubUpsertItem> = {
            let guard = mirror.read().await;
            let mut out = Vec::new();
            for m in &cfg.hub_markets {
                let Some(snap) = guard.markets.get(&m.market) else {
                    continue;
                };
                let (prev_px, age_secs) = match last_hub_px.get(&m.market) {
                    Some(&(p, ts)) => (p, now.saturating_duration_since(ts).as_secs()),
                    None => (0, u64::MAX),
                };
                let moved = prev_px == 0
                    || (snap.mark_px.abs_diff(prev_px) as u128).saturating_mul(10_000)
                        >= (prev_px as u128).saturating_mul(cfg.hub_move_bps as u128);
                if moved || age_secs >= cfg.hub_heartbeat_secs {
                    out.push(HubUpsertItem {
                        slot_idx: m.slot_idx,
                        market: m.market,
                        mark_px: snap.mark_px,
                        oracle_px: snap.oracle_px,
                        imr_bps: snap.imr_bps,
                        mmr_bps: snap.mmr_bps,
                    });
                }
            }
            out
        };

        if dirty.is_empty() {
            continue;
        }

        let mut sigs = Vec::new();
        for (batch_idx, chunk) in dirty.chunks(16).enumerate() {
            let dedup = DedupKey::HubBatch(batch_idx as u8);
            if tracker.is_inflight(&dedup).await {
                continue;
            }
            let ix = match ix_hub_upsert_batch(cfg.program_id, cfg.payer, cfg.oracle_hub, chunk) {
                Ok(ix) => ix,
                Err(e) => {
                    warn!(err = %e, "skipping invalid hub batch");
                    continue;
                }
            };
            match rpc
                .send_instructions(&cfg.signer, &cfg.payer, &[ix], 35_000, false, 0)
                .await
            {
                SendOutcome::Sent(sent) => {
                    metrics.hub_sync_txs.fetch_add(1, Ordering::Relaxed);
                    for it in chunk {
                        last_hub_px.insert(it.market, (it.mark_px, now));
                    }
                    sigs.push(sent.signature.chars().take(12).collect::<String>());
                    tracker
                        .track(dedup, sent, false, TrackedMeta::Other("hub_sync"))
                        .await;
                }
                SendOutcome::SimProgramError(kind) => {
                    warn!(kind = ?kind, batch = chunk.len(), "OracleHub sim error");
                }
                SendOutcome::TransportError(e) => {
                    warn!(err = %e, batch = chunk.len(), "OracleHub send failed");
                }
            }
        }
        if !sigs.is_empty() {
            info!(
                updated = dirty.len(),
                total = cfg.hub_markets.len(),
                txs = sigs.len(),
                sigs = ?sigs,
                "OracleHub synced"
            );
        }
    }
}

async fn fire_adl(
    cfg: &Config,
    rpc: &RpcTransport,
    mirror: &Arc<RwLock<StateMirror>>,
    tracker: &ConfirmTracker,
    metrics: &KeeperMetrics,
    user: Pubkey,
    market: Pubkey,
    base: i64,
) {
    let dedup = DedupKey::Adl(user, market);
    if tracker.is_inflight(&dedup).await {
        return;
    }
    let (ins_pk, rank_pk, opp_pk, hub_item) = {
        let guard = mirror.read().await;
        let (ins, rk) = match guard.markets.get(&market) {
            Some(snap) if snap.insurance != ZERO_KEY && snap.adl_rank != ZERO_KEY => {
                (snap.insurance, snap.adl_rank)
            }
            _ => match cfg.fallback_extra.get(&market) {
                Some(&pair) => pair,
                None => return,
            },
        };
        let Some(opp) = select_adl_counterparty(guard.users.values(), &user, &market, base) else {
            return;
        };
        let hi = if cfg.atomic_hub_liq {
            match (cfg.hub_slot_by_market.get(&market), guard.markets.get(&market)) {
                (Some(&slot_idx), Some(snap)) => Some(HubUpsertItem {
                    slot_idx,
                    market,
                    mark_px: snap.mark_px,
                    oracle_px: snap.oracle_px,
                    imr_bps: snap.imr_bps,
                    mmr_bps: snap.mmr_bps,
                }),
                _ => None,
            }
        } else {
            None
        };
        (ins, rk, opp, hi)
    };

    let ix_r = ix_adl_rank(cfg.program_id, market, rank_pk, opp_pk, cfg.oracle_hub);
    let ix_a = ix_backstop(
        cfg.program_id,
        user,
        market,
        ins_pk,
        rank_pk,
        opp_pk,
        cfg.oracle_hub,
    );
    let mut bundle: Vec<Instruction> = Vec::with_capacity(3);
    if let Some(item) = hub_item {
        if let Ok(hub_ix) = ix_hub_upsert_batch(cfg.program_id, cfg.payer, cfg.oracle_hub, &[item])
        {
            bundle.push(hub_ix);
        }
    }
    let has_hub = !bundle.is_empty();
    bundle.push(ix_r);
    bundle.push(ix_a);
    let cu_lim = if has_hub { 185_000 } else { 170_000 };
    match rpc
        .send_instructions(
            &cfg.signer,
            &cfg.payer,
            &bundle,
            cu_lim,
            true,
            cfg.jito_tip_lamports,
        )
        .await
    {
        SendOutcome::Sent(sent) => {
            metrics.adl_exec_txs.fetch_add(1, Ordering::Relaxed);
            info!(
                target = %short_key(&user),
                opp = %short_key(&opp_pk),
                market = %short_key(&market),
                atomic_hub = has_hub,
                sig = %sent.signature,
                "IX_ADL backstop sent"
            );
            tracker
                .track(dedup, sent, true, TrackedMeta::Other("adl"))
                .await;
        }
        SendOutcome::SimProgramError(kind) => {
            debug!(target = %short_key(&user), kind = ?kind, "IX_ADL sim skipped");
        }
        SendOutcome::TransportError(e) => {
            warn!(target = %short_key(&user), err = %e, "IX_ADL send failed");
        }
    }
}

#[allow(clippy::too_many_arguments)]
async fn run_execution_worker(
    cfg: Arc<Config>,
    rpc: RpcTransport,
    mirror: Arc<RwLock<StateMirror>>,
    tracker: ConfirmTracker,
    metrics: Arc<KeeperMetrics>,
    engine_notify: Arc<Notify>,
    mut dirty_mkt_rx: mpsc::Receiver<Pubkey>,
    mut adl_rx: mpsc::Receiver<AdlEscalation>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut liq_cd: CooldownMap<(Pubkey, Pubkey)> = CooldownMap::new();
    let mut trig_cd: CooldownMap<(Pubkey, u8)> = CooldownMap::new();

    loop {
        let mut full_sweep = false;
        tokio::select! {
            _ = shutdown.changed() => break,
            Some(esc) = adl_rx.recv() => {
                info!(
                    target = %short_key(&esc.user),
                    market = %short_key(&esc.market),
                    "immediate ADL escalation from on-chain UseAdl/NoFill"
                );
                fire_adl(&cfg, &rpc, &mirror, &tracker, &metrics, esc.user, esc.market, esc.base).await;
                continue;
            }
            _ = engine_notify.notified() => {}
            _ = tokio::time::sleep(Duration::from_secs(2)) => {
                full_sweep = true;
            }
        }

        // Drain any dirty markets queued by WS events
        let mut dirty_set: HashSet<Pubkey> = HashSet::new();
        while let Ok(mk) = dirty_mkt_rx.try_recv() {
            dirty_set.insert(mk);
        }
        let dirty_vec: Vec<Pubkey> = if full_sweep {
            Vec::new()
        } else {
            dirty_set.into_iter().collect()
        };

        let now = Instant::now();
        liq_cd.prune(now);
        trig_cd.prune(now);

        let cur_slot = metrics.current_slot.load(Ordering::Relaxed);
        let cur_ts = now_secs();

        // Snapshot liquidation targets, fired triggers, and hub refresh data in microseconds under one read lock
        let (mut liq_targets, fired_triggers, market_snaps, user_open_mkts, user_tbs) = {
            let guard = mirror.read().await;
            if guard.markets.is_empty() {
                continue;
            }

            let user_keys = guard.affected_users(&dirty_vec);
            let mut targets = Vec::new();
            let mut u_mkts: HashMap<Pubkey, Vec<Pubkey>> = HashMap::new();
            for uk in user_keys {
                if let Some(u) = guard.users.get(&uk) {
                    let mut t = evaluate_liquidation_targets(u, cur_slot, cur_ts, |mk| {
                        guard.markets.get(mk)
                    });
                    if !t.is_empty() {
                        u_mkts.insert(uk, u.positions.iter().map(|p| p.market).collect());
                        targets.append(&mut t);
                    }
                }
            }

            let tb_keys = guard.affected_trigger_books(&dirty_vec);
            let mut trigs = Vec::new();
            for tbk in tb_keys {
                if let Some(tb) = guard.trigger_books.get(&tbk) {
                    let mut f = evaluate_fired_triggers(
                        tb,
                        cur_slot,
                        |mk| guard.markets.get(mk).map(|s| s.mark_px),
                        |u, mk| guard.users.get(u).map(|usr| usr.position_base(mk)),
                    );
                    trigs.append(&mut f);
                }
            }

            let msnaps: HashMap<Pubkey, MarketSnapshot> = guard.markets.clone();
            let utbs = guard.user_to_tb.clone();
            (targets, trigs, msnaps, u_mkts, utbs)
        };

        liq_targets.sort_unstable_by(|a, b| b.deficit.cmp(&a.deficit));

        let mut burst_txs: usize = 0;

        // 1. Execute highest-priority liquidations with atomic [IX_HUB_UPSERT_BATCH, IX_GRID_LIQUIDATE]
        for target in liq_targets {
            if burst_txs >= cfg.max_txs_per_burst {
                break;
            }
            let Some((coin, gb_pk)) = cfg.grid_by_market.get(&target.market) else {
                continue;
            };
            let (ins_pk, _rank_pk) = match market_snaps.get(&target.market) {
                Some(snap) if snap.insurance != ZERO_KEY && snap.adl_rank != ZERO_KEY => {
                    (snap.insurance, snap.adl_rank)
                }
                _ => match cfg.fallback_extra.get(&target.market) {
                    Some(&pair) => pair,
                    None => continue,
                },
            };
            let ck = (target.user, target.market);
            let dedup = DedupKey::Liquidate(target.user, target.market);
            if tracker.is_inflight(&dedup).await || !liq_cd.is_ready(&ck, now, 10) {
                continue;
            }

            let liq_ix = ix_grid_liquidate(
                cfg.program_id,
                target.user,
                target.market,
                *gb_pk,
                ins_pk,
                cfg.oracle_hub,
                cfg.keeper_user,
                user_tbs.get(&target.user).copied(),
                MAX_LIQ_QTY,
            );
            let urgent = target.equity <= 0 || target.deficit.saturating_mul(4) >= target.mm_req;
            let tip = if urgent { cfg.jito_tip_lamports } else { 0 };

            // Build atomic OracleHub refresh list: target.market first, then user's other open markets
            let mut hub_items: Vec<HubUpsertItem> = Vec::new();
            if cfg.atomic_hub_liq {
                let mut seen_mkts = HashSet::new();
                let mut push_mkt = |mk: Pubkey| {
                    if !seen_mkts.insert(mk) {
                        return;
                    }
                    if let (Some(&slot_idx), Some(snap)) =
                        (cfg.hub_slot_by_market.get(&mk), market_snaps.get(&mk))
                    {
                        hub_items.push(HubUpsertItem {
                            slot_idx,
                            market: mk,
                            mark_px: snap.mark_px,
                            oracle_px: snap.oracle_px,
                            imr_bps: snap.imr_bps,
                            mmr_bps: snap.mmr_bps,
                        });
                    }
                };
                push_mkt(target.market);
                if let Some(other_mkts) = user_open_mkts.get(&target.user) {
                    for &mk in other_mkts {
                        push_mkt(mk);
                    }
                }
            }

            let (bundle_ixs, bundled_hub_mkts) = build_atomic_hub_liq_bundle(
                cfg.program_id,
                cfg.payer,
                cfg.oracle_hub,
                &hub_items,
                liq_ix,
                tip,
            );
            let cu_limit = 150_000u32.saturating_add((bundled_hub_mkts as u32).saturating_mul(5_000));

            match rpc
                .send_instructions(
                    &cfg.signer,
                    &cfg.payer,
                    &bundle_ixs,
                    cu_limit,
                    urgent,
                    cfg.jito_tip_lamports,
                )
                .await
            {
                SendOutcome::Sent(sent) => {
                    burst_txs += 1;
                    metrics.liq_exec_txs.fetch_add(1, Ordering::Relaxed);
                    liq_cd.record_success(ck, now);
                    info!(
                        user = %short_key(&target.user),
                        coin = %coin,
                        iso = target.is_isolated,
                        base = target.base,
                        eq = target.equity,
                        mm = target.mm_req,
                        atomic_hub_mkts = bundled_hub_mkts,
                        urgent,
                        sig = %sent.signature,
                        "IX_GRID_LIQUIDATE sent"
                    );
                    tracker
                        .track(
                            dedup,
                            sent,
                            urgent,
                            TrackedMeta::Liquidate {
                                user: target.user,
                                market: target.market,
                                base: target.base,
                            },
                        )
                        .await;
                    if target.equity < 0 && burst_txs < cfg.max_txs_per_burst {
                        fire_adl(
                            &cfg,
                            &rpc,
                            &mirror,
                            &tracker,
                            &metrics,
                            target.user,
                            target.market,
                            target.base,
                        )
                        .await;
                        burst_txs += 1;
                    }
                }
                SendOutcome::SimProgramError(kind) if kind.needs_adl() => {
                    metrics.adl_escalations.fetch_add(1, Ordering::Relaxed);
                    info!(
                        user = %short_key(&target.user),
                        coin = %coin,
                        kind = ?kind,
                        "sim returned UseAdl/NoFill -> escalating immediately to IX_ADL"
                    );
                    fire_adl(
                        &cfg,
                        &rpc,
                        &mirror,
                        &tracker,
                        &metrics,
                        target.user,
                        target.market,
                        target.base,
                    )
                    .await;
                    burst_txs += 1;
                }
                SendOutcome::SimProgramError(kind) if kind.is_benign_race() => {
                    liq_cd.record_success(ck, now);
                    debug!(user = %short_key(&target.user), coin = %coin, kind = ?kind, "liq sim benign race");
                }
                SendOutcome::SimProgramError(kind) => {
                    let streak = liq_cd.record_failure(ck, now);
                    warn!(user = %short_key(&target.user), coin = %coin, kind = ?kind, streak, "liq sim rejected");
                }
                SendOutcome::TransportError(e) => {
                    let streak = liq_cd.record_failure(ck, now);
                    warn!(user = %short_key(&target.user), coin = %coin, streak, err = %e, "liq send failed");
                }
            }
        }

        // 2. Execute fired TriggerBook TP/SL orders (MTU-packed up to `max_trigger_batch` IXs/TX with solo fallback)
        let mut ready_trigs: Vec<((FiredTrigger, String), Instruction)> = Vec::new();
        for trig in fired_triggers {
            let Some((coin, gb_pk)) = cfg.grid_by_market.get(&trig.market) else {
                continue;
            };
            let ck = (trig.trigger_book, trig.slot_idx);
            let dedup = DedupKey::Trigger(trig.trigger_book, trig.slot_idx);
            if tracker.is_inflight(&dedup).await || !trig_cd.is_ready(&ck, now, 10) {
                continue;
            }
            let ix = ix_trig_book_exec(
                cfg.program_id,
                cfg.payer,
                trig.user,
                trig.market,
                *gb_pk,
                trig.trigger_book,
                trig.slot_idx,
            );
            ready_trigs.push(((trig, coin.clone()), ix));
        }

        for batch in pack_ix_batches(&cfg.payer, ready_trigs, cfg.max_trigger_batch, 0) {
            if burst_txs >= cfg.max_txs_per_burst {
                break;
            }
            let batch_len = batch.len();
            let ixs: Vec<Instruction> = batch.iter().map(|(_, ix)| ix.clone()).collect();
            let cu_limit = 65_000u32.saturating_mul(batch_len as u32);

            match rpc
                .send_instructions(&cfg.signer, &cfg.payer, &ixs, cu_limit, true, 0)
                .await
            {
                SendOutcome::Sent(sent) => {
                    burst_txs += 1;
                    metrics
                        .trig_exec_txs
                        .fetch_add(batch_len as u64, Ordering::Relaxed);
                    let mut dedups = Vec::with_capacity(batch_len);
                    for ((trig, coin), _) in &batch {
                        let ck = (trig.trigger_book, trig.slot_idx);
                        trig_cd.record_success(ck, now);
                        dedups.push(DedupKey::Trigger(trig.trigger_book, trig.slot_idx));
                        info!(
                            tb = %short_key(&trig.trigger_book),
                            user = %short_key(&trig.user),
                            coin = %coin,
                            slot = trig.slot_idx,
                            kind = if trig.kind == 1 { "TP" } else { "SL" },
                            mark = trig.mark_px,
                            trig_px = trig.trigger_px,
                            batch_size = batch_len,
                            sig = %sent.signature,
                            "TriggerBook executed"
                        );
                    }
                    tracker
                        .track_many(dedups, sent, true, TrackedMeta::Other("trigger_batch"))
                        .await;
                }
                SendOutcome::SimProgramError(_) if batch_len > 1 => {
                    // Isolate raced slot by retrying each trigger in this batch individually
                    for ((trig, coin), solo_ix) in batch {
                        if burst_txs >= cfg.max_txs_per_burst {
                            break;
                        }
                        let ck = (trig.trigger_book, trig.slot_idx);
                        let dedup = DedupKey::Trigger(trig.trigger_book, trig.slot_idx);
                        match rpc
                            .send_instructions(&cfg.signer, &cfg.payer, &[solo_ix], 65_000, true, 0)
                            .await
                        {
                            SendOutcome::Sent(sent) => {
                                burst_txs += 1;
                                metrics.trig_exec_txs.fetch_add(1, Ordering::Relaxed);
                                trig_cd.record_success(ck, now);
                                info!(
                                    tb = %short_key(&trig.trigger_book),
                                    user = %short_key(&trig.user),
                                    coin = %coin,
                                    slot = trig.slot_idx,
                                    sig = %sent.signature,
                                    "TriggerBook executed (solo fallback)"
                                );
                                tracker
                                    .track(dedup, sent, true, TrackedMeta::Other("trigger"))
                                    .await;
                            }
                            SendOutcome::SimProgramError(kind) if kind.is_benign_race() => {
                                trig_cd.record_success(ck, now);
                            }
                            SendOutcome::SimProgramError(kind) => {
                                let streak = trig_cd.record_failure(ck, now);
                                warn!(tb = %short_key(&trig.trigger_book), slot = trig.slot_idx, kind = ?kind, streak, "trigger solo sim rejected");
                            }
                            SendOutcome::TransportError(e) => {
                                let streak = trig_cd.record_failure(ck, now);
                                warn!(tb = %short_key(&trig.trigger_book), slot = trig.slot_idx, streak, err = %e, "trigger solo send failed");
                            }
                        }
                    }
                }
                SendOutcome::SimProgramError(kind) if kind.is_benign_race() => {
                    for ((trig, _), _) in &batch {
                        trig_cd.record_success((trig.trigger_book, trig.slot_idx), now);
                    }
                }
                SendOutcome::SimProgramError(kind) => {
                    for ((trig, _), _) in &batch {
                        let streak = trig_cd.record_failure((trig.trigger_book, trig.slot_idx), now);
                        warn!(tb = %short_key(&trig.trigger_book), slot = trig.slot_idx, kind = ?kind, streak, "trigger sim rejected");
                    }
                }
                SendOutcome::TransportError(e) => {
                    for ((trig, _), _) in &batch {
                        let streak = trig_cd.record_failure((trig.trigger_book, trig.slot_idx), now);
                        warn!(tb = %short_key(&trig.trigger_book), slot = trig.slot_idx, streak, err = %e, "trigger send failed");
                    }
                }
            }
        }
    }
}

async fn run_claim_worker(
    cfg: Arc<Config>,
    rpc: RpcTransport,
    tracker: ConfirmTracker,
    metrics: Arc<KeeperMetrics>,
    mut shutdown: watch::Receiver<bool>,
) {
    let mut claim_cd: CooldownMap<(Pubkey, Pubkey, u8)> = CooldownMap::new();

    loop {
        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(cfg.claim_scan_secs)) => {}
        }

        let now = Instant::now();
        claim_cd.prune(now);

        struct PendingClaimMeta {
            coin: String,
            grid_book: Pubkey,
            user: Pubkey,
            mm_idx: u8,
            base_delta: i64,
            quote_delta: i64,
        }

        let mut ready_claims: Vec<(PendingClaimMeta, Instruction)> = Vec::new();
        for chunk in cfg.grid_markets.chunks(100) {
            let keys: Vec<&str> = chunk.iter().map(|g| g.grid_book_b58.as_str()).collect();
            let Ok(res) = rpc
                .rpc_read(
                    "getMultipleAccounts",
                    json!([
                        keys,
                        {
                            "encoding": "base64",
                            "commitment": "confirmed",
                            "dataSlice": {
                                "offset": GB_MMS_OFF,
                                "length": GB_CLAIMS_SLICE_LEN
                            }
                        }
                    ]),
                )
                .await
            else {
                continue;
            };
            let Some(vals) = res.get("value").and_then(|v| v.as_array()) else {
                continue;
            };

            for (gm, acc) in chunk.iter().zip(vals.iter()) {
                let Some(b64) = acc.pointer("/data/0").and_then(|v| v.as_str()) else {
                    continue;
                };
                let Ok(slice) = base64::engine::general_purpose::STANDARD.decode(b64) else {
                    continue;
                };
                for c in parse_grid_claims_slice(&slice, cfg.include_mm_claims) {
                    let ck = (gm.grid_book, c.user, c.mm_idx);
                    let dedup = DedupKey::Claim(gm.grid_book, c.user, c.mm_idx);
                    if tracker.is_inflight(&dedup).await || !claim_cd.is_ready(&ck, now, 12) {
                        continue;
                    }
                    let ix = ix_grid_claim(cfg.program_id, c.user, gm.market, gm.grid_book, c.mm_idx);
                    ready_claims.push((
                        PendingClaimMeta {
                            coin: gm.coin.clone(),
                            grid_book: gm.grid_book,
                            user: c.user,
                            mm_idx: c.mm_idx,
                            base_delta: c.base_delta,
                            quote_delta: c.quote_delta,
                        },
                        ix,
                    ));
                }
            }
        }

        // Pack up to `max_claim_batch` (default 6) idempotent IX_GRID_CLAIMs into 1 MTU-safe TX
        let mut sent_in_pass: usize = 0;
        for batch in pack_ix_batches(&cfg.payer, ready_claims, cfg.max_claim_batch, 0) {
            if sent_in_pass >= cfg.max_txs_per_burst {
                break;
            }
            let batch_len = batch.len();
            let ixs: Vec<Instruction> = batch.iter().map(|(_, ix)| ix.clone()).collect();
            let cu_limit = 42_000u32.saturating_mul(batch_len as u32);
            match rpc
                .send_instructions(&cfg.signer, &cfg.payer, &ixs, cu_limit, false, 0)
                .await
            {
                SendOutcome::Sent(sent) => {
                    sent_in_pass += 1;
                    metrics
                        .claim_txs
                        .fetch_add(batch_len as u64, Ordering::Relaxed);
                    let mut dedups = Vec::with_capacity(batch_len);
                    for (m, _) in &batch {
                        let ck = (m.grid_book, m.user, m.mm_idx);
                        claim_cd.record_success(ck, now);
                        dedups.push(DedupKey::Claim(m.grid_book, m.user, m.mm_idx));
                        info!(
                            coin = %m.coin,
                            user = %short_key(&m.user),
                            mm_idx = m.mm_idx,
                            base = m.base_delta,
                            quote = m.quote_delta,
                            batch_size = batch_len,
                            sig = %sent.signature,
                            "IX_GRID_CLAIM sent"
                        );
                    }
                    tracker
                        .track_many(dedups, sent, false, TrackedMeta::Other("claim_batch"))
                        .await;
                }
                SendOutcome::SimProgramError(_) => {
                    for (m, _) in &batch {
                        claim_cd.record_success((m.grid_book, m.user, m.mm_idx), now);
                    }
                }
                SendOutcome::TransportError(e) => {
                    for (m, _) in &batch {
                        let streak = claim_cd.record_failure((m.grid_book, m.user, m.mm_idx), now);
                        warn!(coin = %m.coin, user = %short_key(&m.user), streak, err = %e, "claim batch failed");
                    }
                }
            }
        }
    }
}

async fn run_watchdog_worker(
    cfg: Arc<Config>,
    rpc: RpcTransport,
    metrics: Arc<KeeperMetrics>,
    mut shutdown: watch::Receiver<bool>,
) {
    if cfg.watchdog_wallets.is_empty() {
        return;
    }
    let mut guard = DailyTopupGuard::new(cfg.max_daily_topup_lamports, 500_000_000);

    loop {
        let today = current_utc_day();
        guard.rollover_if_needed(today);

        if let Ok(v) = rpc
            .rpc_read("getBalance", json!([encode_pubkey(&cfg.payer)]))
            .await
        {
            let mut deployer_bal = v.pointer("/value").and_then(|x| x.as_u64()).unwrap_or(0);
            let mut summary_parts: Vec<String> = Vec::with_capacity(cfg.watchdog_wallets.len());
            for w in &cfg.watchdog_wallets {
                let Ok(bv) = rpc.rpc_read("getBalance", json!([w.pubkey_b58])).await else {
                    summary_parts.push(format!("{}=err", w.name));
                    continue;
                };
                let Some(bal) = bv.pointer("/value").and_then(|x| x.as_u64()) else {
                    summary_parts.push(format!("{}=err", w.name));
                    continue;
                };
                summary_parts.push(format!("{}={:.3}SOL", w.name, bal as f64 / 1e9));
                if bal < w.min_lamports {
                    if cfg.topup_enabled && guard.can_spend(today, deployer_bal, w.topup_lamports) {
                        let ix = ix_system_transfer(cfg.payer, w.pubkey, w.topup_lamports);
                        if let SendOutcome::Sent(sent) = rpc
                            .send_instructions(&cfg.signer, &cfg.payer, &[ix], 5_000, false, 0)
                            .await
                        {
                            deployer_bal = deployer_bal.saturating_sub(w.topup_lamports);
                            guard.record_spend(today, w.topup_lamports);
                            metrics.topup_txs.fetch_add(1, Ordering::Relaxed);
                            info!(
                                wallet = %w.name,
                                was_sol = bal as f64 / 1e9,
                                topup_sol = w.topup_lamports as f64 / 1e9,
                                today_sol = guard.spent_sol(),
                                sig = %sent.signature,
                                "watchdog auto-topup sent"
                            );
                        }
                    } else {
                        warn!(
                            wallet = %w.name,
                            bal_sol = bal as f64 / 1e9,
                            min_sol = w.min_lamports as f64 / 1e9,
                            topup_enabled = cfg.topup_enabled,
                            today_sol = guard.spent_sol(),
                            max_sol = guard.max_daily_sol(),
                            "LOW_BALANCE"
                        );
                    }
                }
            }
            info!(
                wallets = %summary_parts.join(" "),
                topup_today_sol = format!("{:.2}/{:.2}", guard.spent_sol(), guard.max_daily_sol()),
                "watchdog health"
            );
        }

        tokio::select! {
            _ = shutdown.changed() => break,
            _ = tokio::time::sleep(Duration::from_secs(60)) => {}
        }
    }
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| tracing_subscriber::EnvFilter::new("info")),
        )
        .with_target(false)
        .init();

    let cfg = match load_config() {
        Ok(c) => Arc::new(c),
        Err(e) => {
            error!(err = %e, "startup config error");
            std::process::exit(1);
        }
    };

    let metrics = KeeperMetrics::new(cfg.fee_bounds.min_normal, cfg.fee_bounds.min_urgent);
    let rpc = match RpcTransport::new(
        cfg.read_urls.clone(),
        cfg.send_urls.clone(),
        Arc::clone(&metrics),
        cfg.simulate_before_send,
        cfg.fee_bounds,
        vec![cfg.program_id_b58.clone(), cfg.oracle_hub_b58.clone()],
    ) {
        Ok(r) => r,
        Err(e) => {
            error!(err = %e, "RPC transport init failed");
            std::process::exit(1);
        }
    };

    let _ = rpc.refresh_blockhash().await;
    let _ = rpc.refresh_block_height().await;
    let _ = rpc.refresh_priority_fees().await;

    let mirror = Arc::new(RwLock::new(StateMirror::default()));
    let (shutdown_tx, shutdown_rx) = watch::channel(false);
    let (dirty_mkt_tx, dirty_mkt_rx) = mpsc::channel::<Pubkey>(512);
    let (adl_tx, adl_rx) = mpsc::channel::<AdlEscalation>(128);
    let hub_notify = Arc::new(Notify::new());
    let engine_notify = Arc::new(Notify::new());
    let reconcile_notify = Arc::new(Notify::new());
    let tracker = ConfirmTracker::new(Arc::clone(&metrics), adl_tx);

    info!(
        version = "2.1.0",
        program = %cfg.program_id_b58,
        hub = %cfg.oracle_hub_b58,
        signer = %encode_pubkey(&cfg.payer),
        hub_markets = cfg.hub_markets.len(),
        grid_markets = cfg.grid_markets.len(),
        read_lanes = cfg.read_urls.len(),
        send_lanes = cfg.send_urls.len(),
        ws_enabled = cfg.ws_enabled,
        ws_url = %cfg.ws_url,
        simulate = cfg.simulate_before_send,
        atomic_hub_liq = cfg.atomic_hub_liq,
        max_claim_batch = cfg.max_claim_batch,
        max_trigger_batch = cfg.max_trigger_batch,
        jito_tip = cfg.jito_tip_lamports,
        "solator-keeper v2.1 started"
    );

    let mut handles = Vec::new();

    // 1. Blockhash + BlockHeight + Dynamic Priority Fees
    handles.push(tokio::spawn(
        rpc.clone()
            .run_blockhash_and_fee_loop(shutdown_rx.clone()),
    ));

    // 2. Real-Time WebSocket State Stream
    if cfg.ws_enabled && !cfg.ws_url.is_empty() {
        let mspecs: Vec<MarketSubSpec> = cfg
            .hub_markets
            .iter()
            .map(|m| MarketSubSpec {
                market: m.market,
                fallback_imr: m.fallback_imr,
                fallback_mmr: m.fallback_mmr,
            })
            .collect();
        handles.push(tokio::spawn(run_ws_stream_loop(
            cfg.ws_url.clone(),
            cfg.program_id_b58.clone(),
            mspecs,
            Arc::clone(&mirror),
            Arc::clone(&metrics),
            dirty_mkt_tx,
            Arc::clone(&hub_notify),
            Arc::clone(&engine_notify),
            Arc::clone(&reconcile_notify),
            shutdown_rx.clone(),
        )));
    }

    // 3. Anti-Entropy StateMirror Reconciler
    handles.push(tokio::spawn(run_reconcile_worker(
        Arc::clone(&cfg),
        rpc.clone(),
        Arc::clone(&mirror),
        Arc::clone(&metrics),
        Arc::clone(&reconcile_notify),
        Arc::clone(&hub_notify),
        Arc::clone(&engine_notify),
        shutdown_rx.clone(),
    )));

    // 4. OracleHub Batch Sync Worker
    handles.push(tokio::spawn(run_oracle_hub_worker(
        Arc::clone(&cfg),
        rpc.clone(),
        Arc::clone(&mirror),
        tracker.clone(),
        Arc::clone(&metrics),
        Arc::clone(&hub_notify),
        shutdown_rx.clone(),
    )));

    // 5. Event-Driven Liquidation, ADL & TriggerBook Execution Worker
    handles.push(tokio::spawn(run_execution_worker(
        Arc::clone(&cfg),
        rpc.clone(),
        Arc::clone(&mirror),
        tracker.clone(),
        Arc::clone(&metrics),
        Arc::clone(&engine_notify),
        dirty_mkt_rx,
        adl_rx,
        shutdown_rx.clone(),
    )));

    // 6. GridBook Maker Ledger Claim Worker
    handles.push(tokio::spawn(run_claim_worker(
        Arc::clone(&cfg),
        rpc.clone(),
        tracker.clone(),
        Arc::clone(&metrics),
        shutdown_rx.clone(),
    )));

    // 7. Confirmation Tracker & Urgent Re-Broadcaster
    handles.push(tokio::spawn(
        tracker.run_loop(rpc.clone(), shutdown_rx.clone()),
    ));

    // 8. Optional Watchdog + Localhost Health Server
    handles.push(tokio::spawn(run_watchdog_worker(
        Arc::clone(&cfg),
        rpc,
        Arc::clone(&metrics),
        shutdown_rx.clone(),
    )));
    if cfg.health_port > 0 {
        handles.push(tokio::spawn(run_health_server(
            cfg.health_port,
            Arc::clone(&metrics),
            shutdown_rx.clone(),
        )));
    }

    wait_shutdown().await;
    info!("shutdown signal received; stopping workers gracefully");
    let _ = shutdown_tx.send(true);

    for h in handles {
        let _ = tokio::time::timeout(Duration::from_secs(5), h).await;
    }
    info!("solator-keeper exited cleanly");
}

async fn wait_shutdown() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        let mut sigterm = match signal(SignalKind::terminate()) {
            Ok(s) => s,
            Err(_) => {
                let _ = tokio::signal::ctrl_c().await;
                return;
            }
        };
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {}
            _ = sigterm.recv() => {}
        }
    }
    #[cfg(not(unix))]
    {
        let _ = tokio::signal::ctrl_c().await;
    }
}
