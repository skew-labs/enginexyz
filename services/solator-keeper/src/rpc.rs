//! Multi-lane Solana RPC transport:
//! - Read failover pool with jittered retry
//! - Parallel SWQoS / Jito / QUIC fan-out broadcast (`sendTransaction`)
//! - 1.2s background blockhash + `lastValidBlockHeight` cache
//! - 10s dynamic priority-fee estimator (`getRecentPrioritizationFees` p75/p90 with safety clamps)
//! - Structured pre-send simulation classifier (`UseAdl` / `NoFill` / `NotLiquidatable` / `NotTriggered`)

use crate::layout::{classify_tx_err, ProgramErrorKind, Pubkey};
use crate::state::{now_ms, KeeperMetrics};
use crate::tx::{build_signed_tx, decode_pubkey, Instruction};
use base64::Engine as _;
use ed25519_dalek::SigningKey;
use serde_json::{json, Value};
use std::{
    sync::{atomic::Ordering, Arc},
    time::{Duration, Instant},
};
use tokio::sync::RwLock;
use tracing::{debug, warn};

const BLOCKHASH_MAX_AGE: Duration = Duration::from_secs(25);

#[derive(Clone, Copy, Debug)]
pub struct CachedBlockhash {
    pub hash: Pubkey,
    pub last_valid_block_height: u64,
    pub fetched_at: Instant,
}

#[derive(Clone, Debug)]
pub struct SentTx {
    pub signature: String,
    pub tx_b64: String,
    pub last_valid_block_height: u64,
}

#[derive(Debug)]
pub enum SendOutcome {
    Sent(SentTx),
    SimProgramError(ProgramErrorKind),
    TransportError(String),
}

#[derive(Clone, Copy, Debug)]
pub struct FeeBounds {
    pub min_normal: u64,
    pub max_normal: u64,
    pub min_urgent: u64,
    pub max_urgent: u64,
}

/// Compute clamped `(p75_normal, p90_urgent)` micro-lamports/CU from recent Solana fee samples.
pub fn compute_dynamic_fees(samples: &[u64], bounds: FeeBounds) -> (u64, u64) {
    let mut non_zero: Vec<u64> = samples.iter().copied().filter(|&f| f > 0).collect();
    if non_zero.is_empty() {
        return (bounds.min_normal, bounds.min_urgent);
    }
    non_zero.sort_unstable();
    let n = non_zero.len();
    let p75 = non_zero[((n - 1) * 75) / 100];
    let p90 = non_zero[((n - 1) * 90) / 100];
    let normal = p75.clamp(bounds.min_normal, bounds.max_normal);
    let urgent = p90
        .saturating_mul(125)
        .saturating_div(100)
        .max(normal)
        .clamp(bounds.min_urgent, bounds.max_urgent);
    (normal, urgent)
}

#[derive(Clone)]
pub struct RpcTransport {
    client: reqwest::Client,
    read_urls: Vec<String>,
    send_urls: Vec<String>,
    blockhash: Arc<RwLock<Option<CachedBlockhash>>>,
    metrics: Arc<KeeperMetrics>,
    simulate_before_send: bool,
    fee_bounds: FeeBounds,
    fee_lock_accounts: Vec<String>,
}

impl RpcTransport {
    pub fn new(
        read_urls: Vec<String>,
        send_urls: Vec<String>,
        metrics: Arc<KeeperMetrics>,
        simulate_before_send: bool,
        fee_bounds: FeeBounds,
        fee_lock_accounts: Vec<String>,
    ) -> Result<Self, String> {
        if read_urls.is_empty() {
            return Err("at least one RPC read URL is required".to_string());
        }
        let send_urls = if send_urls.is_empty() {
            read_urls.clone()
        } else {
            send_urls
        };
        let client = reqwest::Client::builder()
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(9))
            .pool_max_idle_per_host(16)
            .build()
            .map_err(|e| format!("reqwest client init failed: {e}"))?;

        Ok(Self {
            client,
            read_urls,
            send_urls,
            blockhash: Arc::new(RwLock::new(None)),
            metrics,
            simulate_before_send,
            fee_bounds,
            fee_lock_accounts,
        })
    }

    pub async fn rpc_read(&self, method: &str, params: Value) -> Result<Value, String> {
        let body = json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": method,
            "params": params,
        });
        let attempts = self.read_urls.len().max(2).min(4);
        let mut last_err = String::from("no read endpoints");

        for attempt in 0..attempts {
            let url = &self.read_urls[attempt % self.read_urls.len()];
            match self.client.post(url).json(&body).send().await {
                Ok(resp) => {
                    let status = resp.status();
                    if !status.is_success() {
                        last_err = format!("HTTP {status} from {url}");
                    } else {
                        match resp.json::<Value>().await {
                            Ok(v) => {
                                if let Some(err) = v.get("error") {
                                    last_err = format!("RPC {method} error ({url}): {err}");
                                } else {
                                    return Ok(v.get("result").cloned().unwrap_or(Value::Null));
                                }
                            }
                            Err(e) => last_err = format!("RPC {method} JSON parse ({url}): {e}"),
                        }
                    }
                }
                Err(e) => last_err = format!("RPC {method} transport ({url}): {e}"),
            }
            if attempt + 1 < attempts {
                tokio::time::sleep(Duration::from_millis(200 * (attempt as u64 + 1))).await;
            }
        }

        self.metrics.rpc_errors.fetch_add(1, Ordering::Relaxed);
        Err(last_err)
    }

    pub async fn refresh_blockhash(&self) -> Result<CachedBlockhash, String> {
        let res = self
            .rpc_read("getLatestBlockhash", json!([{ "commitment": "confirmed" }]))
            .await?;
        let bh_str = res
            .pointer("/value/blockhash")
            .and_then(|v| v.as_str())
            .ok_or_else(|| "missing value.blockhash in RPC response".to_string())?;
        let last_valid_block_height = res
            .pointer("/value/lastValidBlockHeight")
            .and_then(|v| v.as_u64())
            .unwrap_or(0);
        let hash = decode_pubkey(bh_str)?;
        let cached = CachedBlockhash {
            hash,
            last_valid_block_height,
            fetched_at: Instant::now(),
        };
        *self.blockhash.write().await = Some(cached);
        self.metrics
            .last_blockhash_ms
            .store(now_ms(), Ordering::Relaxed);
        Ok(cached)
    }

    pub async fn refresh_block_height(&self) -> Result<u64, String> {
        let res = self
            .rpc_read("getBlockHeight", json!([{ "commitment": "confirmed" }]))
            .await?;
        let h = res
            .as_u64()
            .ok_or_else(|| "missing u64 blockHeight".to_string())?;
        self.metrics
            .current_block_height
            .store(h, Ordering::Relaxed);
        Ok(h)
    }

    pub async fn refresh_priority_fees(&self) -> Result<(u64, u64), String> {
        let params = if self.fee_lock_accounts.is_empty() {
            json!([])
        } else {
            json!([self.fee_lock_accounts])
        };
        let res = self.rpc_read("getRecentPrioritizationFees", params).await?;
        let samples: Vec<u64> = res
            .as_array()
            .map(|arr| {
                arr.iter()
                    .filter_map(|x| x.get("prioritizationFee").and_then(|v| v.as_u64()))
                    .collect()
            })
            .unwrap_or_default();
        let (normal, urgent) = compute_dynamic_fees(&samples, self.fee_bounds);
        self.metrics.cu_price_normal.store(normal, Ordering::Relaxed);
        self.metrics.cu_price_urgent.store(urgent, Ordering::Relaxed);
        Ok((normal, urgent))
    }

    /// Background task keeping blockhash fresh (1.2s), block height (2.4s), and dynamic priority fees (10s).
    pub async fn run_blockhash_and_fee_loop(
        self,
        mut shutdown: tokio::sync::watch::Receiver<bool>,
    ) {
        let mut tick: u64 = 0;
        loop {
            if let Err(e) = self.refresh_blockhash().await {
                warn!(err = %e, "blockhash refresh failed");
            }
            if tick % 2 == 0 {
                let _ = self.refresh_block_height().await;
            }
            if tick % 8 == 0 {
                if let Err(e) = self.refresh_priority_fees().await {
                    debug!(err = %e, "priority fee refresh failed (keeping previous)");
                }
            }
            tick = tick.wrapping_add(1);
            tokio::select! {
                _ = shutdown.changed() => break,
                _ = tokio::time::sleep(Duration::from_millis(1_200)) => {}
            }
        }
    }

    pub async fn fresh_blockhash(&self) -> Result<CachedBlockhash, String> {
        if let Some(c) = *self.blockhash.read().await {
            if c.fetched_at.elapsed() < BLOCKHASH_MAX_AGE {
                return Ok(c);
            }
        }
        self.refresh_blockhash().await
    }

    pub fn current_cu_price(&self, urgent: bool) -> u64 {
        if urgent {
            self.metrics.cu_price_urgent.load(Ordering::Relaxed)
        } else {
            self.metrics.cu_price_normal.load(Ordering::Relaxed)
        }
    }

    async fn simulate_b64(&self, tx_b64: &str) -> Result<(), ProgramErrorKind> {
        let res = match self
            .rpc_read(
                "simulateTransaction",
                json!([
                    tx_b64,
                    {
                        "encoding": "base64",
                        "sigVerify": false,
                        "replaceRecentBlockhash": true,
                        "commitment": "processed"
                    }
                ]),
            )
            .await
        {
            Ok(v) => v,
            Err(_) => return Ok(()), // Don't block send if simulation RPC itself blipped
        };
        if let Some(err) = res.pointer("/value/err").filter(|v| !v.is_null()) {
            return Err(classify_tx_err(err));
        }
        Ok(())
    }

    /// Broadcast an already-signed base64 transaction across all send lanes in parallel.
    pub async fn broadcast_b64(&self, tx_b64: &str, local_sig: &str) -> Result<String, String> {
        let body = Arc::new(json!({
            "jsonrpc": "2.0",
            "id": 1,
            "method": "sendTransaction",
            "params": [
                tx_b64,
                {
                    "encoding": "base64",
                    "skipPreflight": true,
                    "maxRetries": 0
                }
            ]
        }));

        let mut handles = Vec::with_capacity(self.send_urls.len());
        for url in &self.send_urls {
            let client = self.client.clone();
            let url = url.clone();
            let body = Arc::clone(&body);
            handles.push(tokio::spawn(async move {
                let resp = client
                    .post(&url)
                    .json(&*body)
                    .send()
                    .await
                    .map_err(|e| format!("{url}: {e}"))?;
                let status = resp.status();
                if !status.is_success() {
                    return Err(format!("{url}: HTTP {status}"));
                }
                let v: Value = resp.json().await.map_err(|e| format!("{url}: {e}"))?;
                if let Some(err) = v.get("error") {
                    return Err(format!("{url}: {err}"));
                }
                let sig = v
                    .get("result")
                    .and_then(|r| r.as_str())
                    .map(String::from)
                    .unwrap_or_default();
                Ok::<(String, String), String>((url, sig))
            }));
        }

        let mut ok_sig: Option<String> = None;
        let mut errs: Vec<String> = Vec::new();
        for h in handles {
            match h.await {
                Ok(Ok((url, sig))) => {
                    debug!(lane = %url, sig = %sig, "tx accepted by send lane");
                    if ok_sig.is_none() {
                        ok_sig = Some(if sig.is_empty() {
                            local_sig.to_string()
                        } else {
                            sig
                        });
                    }
                }
                Ok(Err(e)) => errs.push(e),
                Err(e) => errs.push(format!("join error: {e}")),
            }
        }

        if let Some(sig) = ok_sig {
            Ok(sig)
        } else {
            self.metrics.send_errors.fetch_add(1, Ordering::Relaxed);
            Err(format!("all send lanes failed: {}", errs.join(" | ")))
        }
    }

    /// Sign, optionally simulate-classify, and broadcast across all configured send lanes.
    pub async fn send_instructions(
        &self,
        signer: &SigningKey,
        payer: &Pubkey,
        ixs: &[Instruction],
        cu_limit: u32,
        urgent: bool,
        jito_tip_lamports: u64,
    ) -> SendOutcome {
        let bh = match self.fresh_blockhash().await {
            Ok(b) => b,
            Err(e) => return SendOutcome::TransportError(e),
        };
        let cu_price = self.current_cu_price(urgent);
        let tip = if urgent { jito_tip_lamports } else { 0 };
        let (tx_bytes, local_sig) =
            match build_signed_tx(signer, payer, &bh.hash, ixs, cu_limit, cu_price, tip) {
                Ok(v) => v,
                Err(e) => return SendOutcome::TransportError(e),
            };
        let tx_b64 = base64::engine::general_purpose::STANDARD.encode(&tx_bytes);

        if self.simulate_before_send && !urgent {
            if let Err(kind) = self.simulate_b64(&tx_b64).await {
                return SendOutcome::SimProgramError(kind);
            }
        }

        match self.broadcast_b64(&tx_b64, &local_sig).await {
            Ok(sig) => SendOutcome::Sent(SentTx {
                signature: sig,
                tx_b64,
                last_valid_block_height: bh.last_valid_block_height,
            }),
            Err(e) => SendOutcome::TransportError(e),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tx::ix_system_transfer;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn dynamic_fee_percentiles_and_clamping() {
        let bounds = FeeBounds {
            min_normal: 10_000,
            max_normal: 200_000,
            min_urgent: 25_000,
            max_urgent: 500_000,
        };
        assert_eq!(compute_dynamic_fees(&[], bounds), (10_000, 25_000));
        assert_eq!(compute_dynamic_fees(&[0, 0, 0], bounds), (10_000, 25_000));

        // 10 samples: 10k..100k -> p75 = 70k, p90 = 90k * 1.25 = 112.5k
        let samples: Vec<u64> = (1..=10).map(|i| i * 10_000).collect();
        let (n, u) = compute_dynamic_fees(&samples, bounds);
        assert_eq!(n, 70_000);
        assert_eq!(u, 112_500);

        // Extreme spike clamped cleanly to ceiling
        let spike = vec![5_000_000u64; 10];
        assert_eq!(compute_dynamic_fees(&spike, bounds), (200_000, 500_000));
    }

    async fn spawn_mock_rpc(fail_all: bool) -> String {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let addr = listener.local_addr().expect("addr");
        tokio::spawn(async move {
            loop {
                let Ok((mut s, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0u8; 8192];
                    let n = s.read(&mut buf).await.unwrap_or(0);
                    let req = String::from_utf8_lossy(&buf[..n]);
                    let body_str = req.split("\r\n\r\n").nth(1).unwrap_or("{}");
                    let v: Value = serde_json::from_str(body_str).unwrap_or(Value::Null);
                    let method = v.get("method").and_then(|m| m.as_str()).unwrap_or("");

                    let resp_json = if fail_all {
                        json!({"jsonrpc":"2.0","id":1,"error":{"code":-32000,"message":"down"}})
                    } else {
                        match method {
                            "getLatestBlockhash" => json!({
                                "jsonrpc":"2.0","id":1,
                                "result":{"value":{"blockhash":"11111111111111111111111111111111","lastValidBlockHeight":500}}
                            }),
                            "getRecentPrioritizationFees" => json!({
                                "jsonrpc":"2.0","id":1,
                                "result":[{"prioritizationFee":40000},{"prioritizationFee":80000}]
                            }),
                            "sendTransaction" => json!({
                                "jsonrpc":"2.0","id":1,
                                "result":"mockSig12345"
                            }),
                            _ => json!({"jsonrpc":"2.0","id":1,"result":null}),
                        }
                    };
                    let body = resp_json.to_string();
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
    async fn e2e_mock_rpc_failover_dynamic_fees_and_parallel_fanout() {
        let bad_url = spawn_mock_rpc(true).await;
        let ok_url = spawn_mock_rpc(false).await;
        let metrics = KeeperMetrics::new(25_000, 50_000);
        let bounds = FeeBounds {
            min_normal: 10_000,
            max_normal: 200_000,
            min_urgent: 25_000,
            max_urgent: 500_000,
        };
        let rpc = RpcTransport::new(
            vec![bad_url.clone(), ok_url.clone()],
            vec![bad_url, ok_url],
            Arc::clone(&metrics),
            false,
            bounds,
            vec![],
        )
        .expect("rpc");

        // Read failover: bad_url fails -> seamlessly succeeds on ok_url
        let bh = rpc.refresh_blockhash().await.expect("bh failover");
        assert_eq!(bh.last_valid_block_height, 500);

        let (norm, urg) = rpc.refresh_priority_fees().await.expect("fees");
        assert_eq!(norm, 40_000);
        assert!(urg >= 50_000);

        // Parallel fan-out: 1 lane fails, 1 lane succeeds -> SendOutcome::Sent
        let sk = SigningKey::from_bytes(&[3u8; 32]);
        let payer = sk.verifying_key().to_bytes();
        let ix = ix_system_transfer(payer, [9u8; 32], 1_000);
        match rpc.send_instructions(&sk, &payer, &[ix], 5_000, true, 0).await {
            SendOutcome::Sent(s) => {
                assert_eq!(s.signature, "mockSig12345");
                assert_eq!(s.last_valid_block_height, 500);
            }
            other => panic!("expected Sent, got {other:?}"),
        }
    }
}
