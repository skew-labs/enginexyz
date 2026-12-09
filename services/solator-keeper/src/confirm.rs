//! In-flight transaction confirmation tracker, urgent re-broadcaster, and on-chain `UseAdl` escalator.
//!
//! Prevents duplicate concurrent sends for the same target, polls `getSignatureStatuses` in batches,
//! re-broadcasts unconfirmed urgent liquidations until `lastValidBlockHeight` expires, and pushes
//! any on-chain `Custom(23)` (`UseAdl`) / `Custom(25)` (`NoFill`) failure directly to the ADL channel.

use crate::layout::{classify_tx_err, Pubkey};
use crate::rpc::{RpcTransport, SentTx};
use crate::state::KeeperMetrics;
use serde_json::json;
use std::{
    collections::{HashMap, HashSet},
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio::sync::{mpsc, Mutex};
use tracing::{debug, info, warn};

const MAX_INFLIGHT: usize = 512;
const MAX_REBROADCASTS: u8 = 3;
const REBROADCAST_INTERVAL: Duration = Duration::from_millis(800);
const MAX_TX_TTL: Duration = Duration::from_secs(45);

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub enum DedupKey {
    HubBatch(u8),
    Trigger(Pubkey, u8),
    Liquidate(Pubkey, Pubkey),
    Adl(Pubkey, Pubkey),
    Claim(Pubkey, Pubkey, u8),
}

#[derive(Clone, Debug)]
pub struct AdlEscalation {
    pub user: Pubkey,
    pub market: Pubkey,
    pub base: i64,
}

#[derive(Clone, Debug)]
pub enum TrackedMeta {
    Liquidate { user: Pubkey, market: Pubkey, base: i64 },
    Other(&'static str),
}

impl TrackedMeta {
    fn label(&self) -> &'static str {
        match self {
            Self::Liquidate { .. } => "liquidate",
            Self::Other(s) => s,
        }
    }
}

struct InFlightTx {
    dedups: Vec<DedupKey>,
    tx_b64: String,
    last_valid_block_height: u64,
    urgent: bool,
    sent_at: Instant,
    last_broadcast_at: Instant,
    rebroadcasts: u8,
    meta: TrackedMeta,
}

#[derive(Clone)]
pub struct ConfirmTracker {
    inner: Arc<Mutex<TrackerInner>>,
    metrics: Arc<KeeperMetrics>,
    adl_tx: mpsc::Sender<AdlEscalation>,
}

struct TrackerInner {
    by_sig: HashMap<String, InFlightTx>,
    active_dedups: HashSet<DedupKey>,
}

impl ConfirmTracker {
    pub fn new(metrics: Arc<KeeperMetrics>, adl_tx: mpsc::Sender<AdlEscalation>) -> Self {
        Self {
            inner: Arc::new(Mutex::new(TrackerInner {
                by_sig: HashMap::with_capacity(64),
                active_dedups: HashSet::with_capacity(64),
            })),
            metrics,
            adl_tx,
        }
    }

    pub async fn is_inflight(&self, key: &DedupKey) -> bool {
        self.inner.lock().await.active_dedups.contains(key)
    }

    pub async fn track(&self, dedup: DedupKey, sent: SentTx, urgent: bool, meta: TrackedMeta) {
        self.track_many(vec![dedup], sent, urgent, meta).await;
    }

    pub async fn track_many(
        &self,
        dedups: Vec<DedupKey>,
        sent: SentTx,
        urgent: bool,
        meta: TrackedMeta,
    ) {
        let mut guard = self.inner.lock().await;
        if guard.by_sig.len() >= MAX_INFLIGHT {
            // Evict oldest entry to keep memory strictly bounded
            if let Some(oldest_sig) = guard
                .by_sig
                .iter()
                .min_by_key(|(_, v)| v.sent_at)
                .map(|(k, _)| k.clone())
            {
                if let Some(removed) = guard.by_sig.remove(&oldest_sig) {
                    for dk in &removed.dedups {
                        guard.active_dedups.remove(dk);
                    }
                }
            }
        }
        let now = Instant::now();
        for dk in &dedups {
            guard.active_dedups.insert(dk.clone());
        }
        guard.by_sig.insert(
            sent.signature,
            InFlightTx {
                dedups,
                tx_b64: sent.tx_b64,
                last_valid_block_height: sent.last_valid_block_height,
                urgent,
                sent_at: now,
                last_broadcast_at: now,
                rebroadcasts: 0,
                meta,
            },
        );
        self.metrics
            .inflight_txs
            .store(guard.by_sig.len() as u64, Ordering::Relaxed);
    }

    pub async fn poll_once(&self, rpc: &RpcTransport) {
        let sigs: Vec<String> = {
            let guard = self.inner.lock().await;
            if guard.by_sig.is_empty() {
                return;
            }
            guard.by_sig.keys().cloned().collect()
        };

        let mut statuses: HashMap<String, serde_json::Value> = HashMap::with_capacity(sigs.len());
        for chunk in sigs.chunks(100) {
            if let Ok(res) = rpc
                .rpc_read(
                    "getSignatureStatuses",
                    json!([chunk, { "searchTransactionHistory": false }]),
                )
                .await
            {
                if let Some(arr) = res.get("value").and_then(|v| v.as_array()) {
                    for (sig, st) in chunk.iter().zip(arr.iter()) {
                        if !st.is_null() {
                            statuses.insert(sig.clone(), st.clone());
                        }
                    }
                }
            }
        }

        let cur_height = self.metrics.current_block_height.load(Ordering::Relaxed);
        let now = Instant::now();
        let mut to_rebroadcast: Vec<(String, String)> = Vec::new();
        let mut adl_escalations: Vec<AdlEscalation> = Vec::new();

        {
            let mut guard = self.inner.lock().await;
            let mut finished: Vec<String> = Vec::new();

            for (sig, entry) in guard.by_sig.iter_mut() {
                if let Some(st) = statuses.get(sig) {
                    if let Some(err_val) = st.get("err").filter(|v| !v.is_null()) {
                        self.metrics.failed_onchain_txs.fetch_add(1, Ordering::Relaxed);
                        let kind = classify_tx_err(err_val);
                        if kind.needs_adl() {
                            if let TrackedMeta::Liquidate { user, market, base } = entry.meta {
                                self.metrics.adl_escalations.fetch_add(1, Ordering::Relaxed);
                                adl_escalations.push(AdlEscalation { user, market, base });
                            }
                        } else if !kind.is_benign_race() {
                            warn!(sig = %sig, kind = entry.meta.label(), err = %err_val, "tracked tx failed on-chain");
                        } else {
                            debug!(sig = %sig, kind = entry.meta.label(), err_kind = ?kind, "benign race on-chain");
                        }
                        finished.push(sig.clone());
                        continue;
                    }
                    let conf = st
                        .get("confirmationStatus")
                        .and_then(|v| v.as_str())
                        .unwrap_or("");
                    if conf == "confirmed" || conf == "finalized" {
                        self.metrics.landed_txs.fetch_add(1, Ordering::Relaxed);
                        info!(
                            sig = %sig,
                            kind = entry.meta.label(),
                            latency_ms = now.saturating_duration_since(entry.sent_at).as_millis() as u64,
                            rebroadcasts = entry.rebroadcasts,
                            "tx confirmed"
                        );
                        finished.push(sig.clone());
                        continue;
                    }
                }

                // Check blockhash expiry or max TTL
                let block_expired = cur_height > 0
                    && entry.last_valid_block_height > 0
                    && cur_height > entry.last_valid_block_height;
                if block_expired || now.saturating_duration_since(entry.sent_at) > MAX_TX_TTL {
                    self.metrics.expired_txs.fetch_add(1, Ordering::Relaxed);
                    debug!(sig = %sig, "tracked tx expired before confirmation");
                    finished.push(sig.clone());
                    continue;
                }

                // Re-broadcast urgent unconfirmed TXs to improve sub-slot landing probability
                if entry.urgent
                    && entry.rebroadcasts < MAX_REBROADCASTS
                    && now.saturating_duration_since(entry.last_broadcast_at) >= REBROADCAST_INTERVAL
                {
                    entry.rebroadcasts += 1;
                    entry.last_broadcast_at = now;
                    to_rebroadcast.push((sig.clone(), entry.tx_b64.clone()));
                }
            }

            for sig in finished {
                if let Some(removed) = guard.by_sig.remove(&sig) {
                    for dk in &removed.dedups {
                        guard.active_dedups.remove(dk);
                    }
                }
            }
            self.metrics
                .inflight_txs
                .store(guard.by_sig.len() as u64, Ordering::Relaxed);
        }

        for (sig, b64) in to_rebroadcast {
            self.metrics.rebroadcast_txs.fetch_add(1, Ordering::Relaxed);
            let _ = rpc.broadcast_b64(&b64, &sig).await;
        }
        for esc in adl_escalations {
            let _ = self.adl_tx.try_send(esc);
        }
    }

    pub async fn run_loop(
        self,
        rpc: RpcTransport,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        loop {
            self.poll_once(&rpc).await;
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(800)) => {}
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::rpc::FeeBounds;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    async fn spawn_status_rpc(status_val: serde_json::Value) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                let status_val = status_val.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 4096];
                    let _ = s.read(&mut buf).await;
                    let body = json!({
                        "jsonrpc": "2.0", "id": 1,
                        "result": { "value": [status_val] }
                    })
                    .to_string();
                    let resp = format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    );
                    let _ = s.write_all(resp.as_bytes()).await;
                    let _ = s.shutdown().await;
                });
            }
        });
        format!("http://{addr}")
    }

    #[tokio::test]
    async fn dedups_inflight_and_escalates_onchain_use_adl() {
        let metrics = KeeperMetrics::new(25_000, 50_000);
        let (adl_tx, mut adl_rx) = mpsc::channel(8);
        let tracker = ConfirmTracker::new(Arc::clone(&metrics), adl_tx);

        let user = [1u8; 32];
        let market = [2u8; 32];
        let key = DedupKey::Liquidate(user, market);
        assert!(!tracker.is_inflight(&key).await);

        tracker
            .track(
                key.clone(),
                SentTx {
                    signature: "sigUseAdl".to_string(),
                    tx_b64: "AAAA".to_string(),
                    last_valid_block_height: 999,
                },
                true,
                TrackedMeta::Liquidate {
                    user,
                    market,
                    base: 42,
                },
            )
            .await;
        assert!(tracker.is_inflight(&key).await);

        let url = spawn_status_rpc(json!({
            "slot": 123,
            "confirmationStatus": "confirmed",
            "err": { "InstructionError": [2, { "Custom": 23 }] }
        }))
        .await;
        let rpc = RpcTransport::new(
            vec![url],
            vec![],
            Arc::clone(&metrics),
            false,
            FeeBounds {
                min_normal: 10_000,
                max_normal: 100_000,
                min_urgent: 20_000,
                max_urgent: 200_000,
            },
            vec![],
        )
        .expect("rpc");

        tracker.poll_once(&rpc).await;
        assert!(!tracker.is_inflight(&key).await);
        assert_eq!(metrics.adl_escalations.load(Ordering::Relaxed), 1);

        let esc = adl_rx.try_recv().expect("received ADL escalation");
        assert_eq!(esc.user, user);
        assert_eq!(esc.market, market);
        assert_eq!(esc.base, 42);
    }
}
