//! Bounded cooldown maps, UTC daily SOL top-up guard, and lock-free telemetry/health server.

use serde::Serialize;
use std::{
    collections::HashMap,
    hash::Hash,
    sync::{
        atomic::{AtomicBool, AtomicU64, Ordering},
        Arc,
    },
    time::{Instant, SystemTime, UNIX_EPOCH},
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tracing::{info, warn};

pub const DEFAULT_MAX_COOLDOWN_ENTRIES: usize = 4_096;
pub const DEFAULT_PRUNE_AGE_SECS: u64 = 600;
pub const DEFAULT_MAX_BACKOFF_SECS: u64 = 300;

#[derive(Clone, Copy, Debug)]
struct CooldownEntry {
    at: Instant,
    streak: u32,
}

/// Bounded exponential-backoff cooldown tracker with deterministic oldest-25% eviction.
pub struct CooldownMap<K: Eq + Hash> {
    map: HashMap<K, CooldownEntry>,
    max_entries: usize,
    prune_age_secs: u64,
    max_wait_secs: u64,
}

impl<K: Eq + Hash> CooldownMap<K> {
    pub fn new() -> Self {
        Self::with_limits(
            DEFAULT_MAX_COOLDOWN_ENTRIES,
            DEFAULT_PRUNE_AGE_SECS,
            DEFAULT_MAX_BACKOFF_SECS,
        )
    }

    pub fn with_limits(max_entries: usize, prune_age_secs: u64, max_wait_secs: u64) -> Self {
        Self {
            map: HashMap::with_capacity(256),
            max_entries: max_entries.max(16),
            prune_age_secs,
            max_wait_secs,
        }
    }

    pub fn is_ready(&self, key: &K, now: Instant, base_secs: u64) -> bool {
        let Some(entry) = self.map.get(key) else {
            return true;
        };
        let shift = entry.streak.min(5);
        let wait = base_secs
            .saturating_mul(1u64 << shift)
            .min(self.max_wait_secs);
        now.saturating_duration_since(entry.at).as_secs() >= wait
    }

    pub fn record_success(&mut self, key: K, now: Instant) {
        self.insert_bounded(key, CooldownEntry { at: now, streak: 0 }, now);
    }

    pub fn record_failure(&mut self, key: K, now: Instant) -> u32 {
        let next_streak = self
            .map
            .get(&key)
            .map(|e| e.streak.saturating_add(1))
            .unwrap_or(1);
        self.insert_bounded(
            key,
            CooldownEntry {
                at: now,
                streak: next_streak,
            },
            now,
        );
        next_streak
    }

    pub fn prune(&mut self, now: Instant) {
        if self.map.len() < self.max_entries / 2 {
            return;
        }
        let max_age = self.prune_age_secs;
        self.map
            .retain(|_, v| now.saturating_duration_since(v.at).as_secs() <= max_age);
    }

    fn insert_bounded(&mut self, key: K, val: CooldownEntry, now: Instant) {
        if self.map.len() >= self.max_entries && !self.map.contains_key(&key) {
            let max_age = self.prune_age_secs;
            self.map
                .retain(|_, v| now.saturating_duration_since(v.at).as_secs() <= max_age);
            if self.map.len() >= self.max_entries {
                let mut ages: Vec<Instant> = self.map.values().map(|v| v.at).collect();
                ages.sort_unstable();
                let cutoff_idx = (ages.len() / 4).max(1).min(ages.len() - 1);
                let cutoff = ages[cutoff_idx];
                self.map.retain(|_, v| v.at > cutoff);
            }
        }
        self.map.insert(key, val);
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.map.len()
    }
}

/// Hard UTC daily SOL top-up ceiling with minimum deployer reserve protection.
pub struct DailyTopupGuard {
    day_index: u64,
    spent_lamports: u64,
    max_daily_lamports: u64,
    min_reserve_lamports: u64,
}

impl DailyTopupGuard {
    pub fn new(max_daily_lamports: u64, min_reserve_lamports: u64) -> Self {
        Self {
            day_index: current_utc_day(),
            spent_lamports: 0,
            max_daily_lamports,
            min_reserve_lamports,
        }
    }

    pub fn rollover_if_needed(&mut self, utc_day: u64) {
        if utc_day != self.day_index {
            self.day_index = utc_day;
            self.spent_lamports = 0;
        }
    }

    pub fn can_spend(&mut self, utc_day: u64, deployer_lamports: u64, amount: u64) -> bool {
        self.rollover_if_needed(utc_day);
        if amount == 0 {
            return false;
        }
        let needed_deployer = amount.saturating_add(self.min_reserve_lamports);
        deployer_lamports >= needed_deployer
            && self.spent_lamports.saturating_add(amount) <= self.max_daily_lamports
    }

    pub fn record_spend(&mut self, utc_day: u64, amount: u64) {
        self.rollover_if_needed(utc_day);
        self.spent_lamports = self.spent_lamports.saturating_add(amount);
    }

    pub fn spent_sol(&self) -> f64 {
        self.spent_lamports as f64 / 1e9
    }

    pub fn max_daily_sol(&self) -> f64 {
        self.max_daily_lamports as f64 / 1e9
    }
}

pub fn current_utc_day() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
        / 86_400
}

pub fn now_secs() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub struct KeeperMetrics {
    pub started_at_ms: u64,
    pub ws_connected: AtomicBool,
    pub ws_events: AtomicU64,
    pub ws_reconnects: AtomicU64,
    pub current_slot: AtomicU64,
    pub current_block_height: AtomicU64,
    pub cu_price_normal: AtomicU64,
    pub cu_price_urgent: AtomicU64,
    pub mirrored_markets: AtomicU64,
    pub mirrored_users: AtomicU64,
    pub mirrored_trigger_books: AtomicU64,
    pub reconciliations: AtomicU64,
    pub last_reconcile_ms: AtomicU64,
    pub last_blockhash_ms: AtomicU64,
    pub hub_sync_txs: AtomicU64,
    pub trig_exec_txs: AtomicU64,
    pub liq_exec_txs: AtomicU64,
    pub adl_exec_txs: AtomicU64,
    pub adl_escalations: AtomicU64,
    pub claim_txs: AtomicU64,
    pub topup_txs: AtomicU64,
    pub inflight_txs: AtomicU64,
    pub landed_txs: AtomicU64,
    pub failed_onchain_txs: AtomicU64,
    pub expired_txs: AtomicU64,
    pub rebroadcast_txs: AtomicU64,
    pub rpc_errors: AtomicU64,
    pub send_errors: AtomicU64,
}

impl KeeperMetrics {
    pub fn new(default_normal_fee: u64, default_urgent_fee: u64) -> Arc<Self> {
        Arc::new(Self {
            started_at_ms: now_ms(),
            ws_connected: AtomicBool::new(false),
            ws_events: AtomicU64::new(0),
            ws_reconnects: AtomicU64::new(0),
            current_slot: AtomicU64::new(0),
            current_block_height: AtomicU64::new(0),
            cu_price_normal: AtomicU64::new(default_normal_fee),
            cu_price_urgent: AtomicU64::new(default_urgent_fee),
            mirrored_markets: AtomicU64::new(0),
            mirrored_users: AtomicU64::new(0),
            mirrored_trigger_books: AtomicU64::new(0),
            reconciliations: AtomicU64::new(0),
            last_reconcile_ms: AtomicU64::new(0),
            last_blockhash_ms: AtomicU64::new(0),
            hub_sync_txs: AtomicU64::new(0),
            trig_exec_txs: AtomicU64::new(0),
            liq_exec_txs: AtomicU64::new(0),
            adl_exec_txs: AtomicU64::new(0),
            adl_escalations: AtomicU64::new(0),
            claim_txs: AtomicU64::new(0),
            topup_txs: AtomicU64::new(0),
            inflight_txs: AtomicU64::new(0),
            landed_txs: AtomicU64::new(0),
            failed_onchain_txs: AtomicU64::new(0),
            expired_txs: AtomicU64::new(0),
            rebroadcast_txs: AtomicU64::new(0),
            rpc_errors: AtomicU64::new(0),
            send_errors: AtomicU64::new(0),
        })
    }

    pub fn snapshot(&self) -> HealthSnapshot {
        let now = now_ms();
        let last_rec = self.last_reconcile_ms.load(Ordering::Relaxed);
        let last_bh = self.last_blockhash_ms.load(Ordering::Relaxed);
        let bh_age_ms = now.saturating_sub(last_bh);
        let rec_age_ms = now.saturating_sub(last_rec);
        let markets = self.mirrored_markets.load(Ordering::Relaxed);
        let healthy = markets > 0 && last_bh > 0 && bh_age_ms < 25_000 && rec_age_ms < 180_000;

        HealthSnapshot {
            ok: healthy,
            uptime_secs: now.saturating_sub(self.started_at_ms) / 1000,
            ws_connected: self.ws_connected.load(Ordering::Relaxed),
            ws_events: self.ws_events.load(Ordering::Relaxed),
            ws_reconnects: self.ws_reconnects.load(Ordering::Relaxed),
            current_slot: self.current_slot.load(Ordering::Relaxed),
            current_block_height: self.current_block_height.load(Ordering::Relaxed),
            cu_price_normal: self.cu_price_normal.load(Ordering::Relaxed),
            cu_price_urgent: self.cu_price_urgent.load(Ordering::Relaxed),
            mirrored_markets: markets,
            mirrored_users: self.mirrored_users.load(Ordering::Relaxed),
            mirrored_trigger_books: self.mirrored_trigger_books.load(Ordering::Relaxed),
            reconciliations: self.reconciliations.load(Ordering::Relaxed),
            hub_sync_txs: self.hub_sync_txs.load(Ordering::Relaxed),
            trig_exec_txs: self.trig_exec_txs.load(Ordering::Relaxed),
            liq_exec_txs: self.liq_exec_txs.load(Ordering::Relaxed),
            adl_exec_txs: self.adl_exec_txs.load(Ordering::Relaxed),
            adl_escalations: self.adl_escalations.load(Ordering::Relaxed),
            claim_txs: self.claim_txs.load(Ordering::Relaxed),
            topup_txs: self.topup_txs.load(Ordering::Relaxed),
            inflight_txs: self.inflight_txs.load(Ordering::Relaxed),
            landed_txs: self.landed_txs.load(Ordering::Relaxed),
            failed_onchain_txs: self.failed_onchain_txs.load(Ordering::Relaxed),
            expired_txs: self.expired_txs.load(Ordering::Relaxed),
            rebroadcast_txs: self.rebroadcast_txs.load(Ordering::Relaxed),
            rpc_errors: self.rpc_errors.load(Ordering::Relaxed),
            send_errors: self.send_errors.load(Ordering::Relaxed),
            blockhash_age_ms: bh_age_ms,
            reconcile_age_ms: rec_age_ms,
        }
    }
}

#[derive(Serialize)]
pub struct HealthSnapshot {
    pub ok: bool,
    pub uptime_secs: u64,
    pub ws_connected: bool,
    pub ws_events: u64,
    pub ws_reconnects: u64,
    pub current_slot: u64,
    pub current_block_height: u64,
    pub cu_price_normal: u64,
    pub cu_price_urgent: u64,
    pub mirrored_markets: u64,
    pub mirrored_users: u64,
    pub mirrored_trigger_books: u64,
    pub reconciliations: u64,
    pub hub_sync_txs: u64,
    pub trig_exec_txs: u64,
    pub liq_exec_txs: u64,
    pub adl_exec_txs: u64,
    pub adl_escalations: u64,
    pub claim_txs: u64,
    pub topup_txs: u64,
    pub inflight_txs: u64,
    pub landed_txs: u64,
    pub failed_onchain_txs: u64,
    pub expired_txs: u64,
    pub rebroadcast_txs: u64,
    pub rpc_errors: u64,
    pub send_errors: u64,
    pub blockhash_age_ms: u64,
    pub reconcile_age_ms: u64,
}

/// Localhost-only HTTP health server (`127.0.0.1:<port>/health`), exits cleanly on shutdown signal.
pub async fn run_health_server(
    port: u16,
    metrics: Arc<KeeperMetrics>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let addr = format!("127.0.0.1:{port}");
    let listener = match TcpListener::bind(&addr).await {
        Ok(l) => {
            info!(addr = %addr, "health server listening (localhost only)");
            l
        }
        Err(e) => {
            warn!(addr = %addr, err = %e, "failed to bind health server; continuing without it");
            return;
        }
    };

    loop {
        let accepted = tokio::select! {
            _ = shutdown.changed() => break,
            res = listener.accept() => res,
        };
        let Ok((mut stream, _)) = accepted else {
            continue;
        };
        let m = Arc::clone(&metrics);
        tokio::spawn(async move {
            let mut req_buf = [0u8; 512];
            let _ = tokio::time::timeout(
                std::time::Duration::from_secs(2),
                stream.read(&mut req_buf),
            )
            .await;
            let snap = m.snapshot();
            let status = if snap.ok {
                "200 OK"
            } else {
                "503 Service Unavailable"
            };
            let body = serde_json::to_string(&snap).unwrap_or_else(|_| "{}".to_string());
            let resp = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(resp.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    #[test]
    fn cooldown_exponential_backoff_and_bounded_eviction() {
        let mut cd = CooldownMap::with_limits(16, 600, 300);
        let t0 = Instant::now();
        assert!(cd.is_ready(&1u32, t0, 10));

        assert_eq!(cd.record_failure(1, t0), 1);
        assert!(!cd.is_ready(&1, t0 + Duration::from_secs(19), 10));
        assert!(cd.is_ready(&1, t0 + Duration::from_secs(20), 10));

        cd.record_success(1, t0 + Duration::from_secs(21));
        assert!(!cd.is_ready(&1, t0 + Duration::from_secs(30), 10));
        assert!(cd.is_ready(&1, t0 + Duration::from_secs(31), 10));

        for k in 0..64u32 {
            cd.record_success(k, t0 + Duration::from_millis(k as u64));
        }
        assert!(cd.len() <= 16);
    }

    #[test]
    fn daily_topup_guard_enforces_cap_reserve_and_rollover() {
        let mut g = DailyTopupGuard::new(3_000_000_000, 500_000_000);
        let day1 = 20_000;
        assert!(!g.can_spend(day1, 1_200_000_000, 1_000_000_000));
        assert!(g.can_spend(day1, 5_000_000_000, 2_000_000_000));
        g.record_spend(day1, 2_000_000_000);
        assert!(!g.can_spend(day1, 5_000_000_000, 1_500_000_000));
        assert!(g.can_spend(day1, 5_000_000_000, 1_000_000_000));
        g.record_spend(day1, 1_000_000_000);
        assert!(g.can_spend(day1 + 1, 5_000_000_000, 2_000_000_000));
    }
}
