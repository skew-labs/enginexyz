//! On-chain latency of a taker order and a maker requote on a deployment, the way a fast client sees it: the transaction goes
//! straight to the current and next leaders over QUIC (TPU, through the local tpu_relay); its status comes from signature subscriptions (processed and
//! confirmed) opened before the send on ONE websocket, and the current slot from a slot subscription on the same socket. The
//! only RPC reads are a blockhash every 20 transactions and the TPU client's leader schedule, so the public per-IP read limit
//! stays out of the timing. Usage: lat_probe2 <config.json> <n> <out.json> (config: deploy/lat_probe_cfg.py). Never prints keys.
use std::{sync::{atomic::{AtomicU64, Ordering::Relaxed}, Arc}, time::{Duration, Instant}};
use futures::StreamExt;
use serde_json::{json, Value};
use solana_address::Address;
use solana_client::{nonblocking::{pubsub_client::PubsubClient, rpc_client::RpcClient}, rpc_config::RpcSignatureSubscribeConfig, rpc_response::RpcSignatureResult};
use std::io::{Read, Write};
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;

fn relay_send(relay: &str, wire: &[u8]) -> anyhow::Result<()> {
    use base64::Engine;
    let body = serde_json::to_vec(&json!({"jsonrpc": "2.0", "id": 1, "method": "sendTransaction",
        "params": [base64::engine::general_purpose::STANDARD.encode(wire), {"encoding": "base64", "skipPreflight": true}]}))?;
    let mut c = std::net::TcpStream::connect(relay)?;
    write!(c, "POST / HTTP/1.0\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n", body.len())?;
    c.write_all(&body)?;
    let mut r = Vec::new(); c.read_to_end(&mut r)?;
    Ok(())
}
fn addr(v: &Value) -> Address { v.as_str().unwrap().parse().unwrap() }
fn sub(c: CommitmentConfig) -> Option<RpcSignatureSubscribeConfig> { Some(RpcSignatureSubscribeConfig { commitment: Some(c), enable_received_notification: Some(false) }) }

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let c: Value = serde_json::from_slice(&std::fs::read(&a[1])?)?;
    let n: usize = a[2].parse()?;
    let key: Vec<u8> = serde_json::from_slice(&std::fs::read(c["key"].as_str().unwrap())?)?;
    let kp = Keypair::try_from(&key[..])?;
    let (pid, market, agg, fast, user, slab) = (addr(&c["program"]), addr(&c["market"]), addr(&c["agg"]), addr(&c["fast"]), addr(&c["user"]), addr(&c["slab"]));
    let slabs: Vec<Address> = c["slabs"].as_array().unwrap().iter().map(addr).collect();
    let (idx, px, ws) = (c["idx"].as_u64().unwrap(), c["px"].as_u64().unwrap(), c["ws"].as_str().unwrap().to_string());
    let rpc = Arc::new(RpcClient::new(c["rpc"].as_str().unwrap().to_string()));
    // sends go through the local tpu_relay (QUIC to the leaders); it keeps the leader schedule warm
    let relay = c["relay"].as_str().unwrap_or("127.0.0.1:8897").to_string();
    eprintln!("probe: connecting websocket");
    let ps = Arc::new(PubsubClient::new(ws.as_str()).await?);
    eprintln!("probe: websocket up");
    let cur = Arc::new(AtomicU64::new(0));
    { let (ps, cur) = (ps.clone(), cur.clone());
      tokio::spawn(async move { if let Ok((mut s, _u)) = ps.slot_subscribe().await { while let Some(si) = s.next().await { cur.store(si.slot, Relaxed); } } }); }
    let cb: Address = "ComputeBudget111111111111111111111111111111".parse()?;
    let budget = |cu: u32| vec![Instruction::new_with_bytes(cb, &[&[2u8][..], &cu.to_le_bytes()].concat(), vec![]),
                                Instruction::new_with_bytes(cb, &[&[3u8][..], &10_000u64.to_le_bytes()].concat(), vec![])];
    let mut out = json!({});
    for kind in ["requote", "take"] {
        let (mut tp, mut tc, mut slots, mut lost, mut errs) = (Vec::new(), Vec::new(), Vec::new(), 0usize, 0usize);
        let mut sent: Vec<(solana_signature::Signature, u64)> = Vec::new();
        let mut bh = rpc.get_latest_blockhash_with_commitment(CommitmentConfig::processed()).await?.0;
        eprintln!("probe: {kind}: blockhash, slot {}", cur.load(Relaxed));
        for i in 0..n {
            if i % 20 == 19 { if let Ok(x) = rpc.get_latest_blockhash_with_commitment(CommitmentConfig::processed()).await { bh = x.0; } }
            let mut ixs = budget(if kind == "take" { 40_000 } else { 4_000 });
            if kind == "requote" {
                // far from the mark (bids down, asks up: best-first ladders) so nobody fills the probe's quotes
                let mut d = vec![63u8];
                for (s, l, m) in [(0u64, 0u64, 0.80), (0, 1, 0.79), (1, 0, 1.20), (1, 1, 1.21)] {
                    d.extend_from_slice(&((idx << 4 | s << 3 | l) as u16).to_le_bytes());
                    d.extend_from_slice(&((px as f64 * m) as u32 + (i as u32 % 7)).to_le_bytes()); d.extend_from_slice(&1u32.to_le_bytes());
                }
                ixs.push(Instruction::new_with_bytes(pid, &d, vec![AccountMeta::new(kp.pubkey(), true), AccountMeta::new(slab, false)]));
            } else {
                let side = (i % 2) as u8;
                let limit = if side == 0 { px + px / 50 } else { px - px / 50 };
                ixs.push(Instruction::new_with_bytes(pid, &[4u8], vec![AccountMeta::new(market, false), AccountMeta::new_readonly(agg, false)]));
                let mut d = vec![66u8, side, 0, slabs.len() as u8]; d.extend_from_slice(&limit.to_le_bytes()); d.extend_from_slice(&1u64.to_le_bytes());
                let mut acc = vec![AccountMeta::new(kp.pubkey(), true), AccountMeta::new(user, false), AccountMeta::new_readonly(market, false), AccountMeta::new(fast, false)];
                acc.extend(slabs.iter().map(|s| AccountMeta::new_readonly(*s, false)));
                ixs.push(Instruction::new_with_bytes(pid, &d, acc));
            }
            let tx = Transaction::new_signed_with_payer(&ixs, Some(&kp.pubkey()), &[&kp], bh);
            let sig = tx.signatures[0];
            let subs = tokio::time::timeout(Duration::from_secs(5), async { (ps.signature_subscribe(&sig, sub(CommitmentConfig::processed())).await, ps.signature_subscribe(&sig, sub(CommitmentConfig::confirmed())).await) }).await;
            let Ok((Ok((mut sp, up)), Ok((mut sc, uc)))) = subs else {
                // no subscription: still send, and find the landing slot afterwards
                sent.push((sig, cur.load(Relaxed))); relay_send(&relay, &bincode::serialize(&tx)?)?; lost += 1; continue };
            let s0 = cur.load(Relaxed);
            sent.push((sig, s0));
            let t0 = Instant::now();
            relay_send(&relay, &bincode::serialize(&tx)?)?;
            let wait = Duration::from_secs(8);
            // each notification is timed when it arrives (both are polled together, each stamps its own time)
            let fp = async { let r = tokio::time::timeout(wait, sp.next()).await; (r, t0.elapsed().as_secs_f64()) };
            let fc = async { let r = tokio::time::timeout(wait, sc.next()).await; (r, t0.elapsed().as_secs_f64()) };
            let ((rp, ep), (rc, ec)) = tokio::join!(fp, fc);
            match rp {
                Ok(Some(r)) => {
                    tp.push(ep.min(99.0)); slots.push(r.context.slot.saturating_sub(s0) as f64);
                    if let RpcSignatureResult::ProcessedSignature(x) = r.value { if x.err.is_some() { errs += 1; } }
                    if let Ok(Some(_)) = rc { tc.push(ec); }
                }
                _ => lost += 1,
            }
            up().await; uc().await;
            if i % 5 == 0 { eprintln!("probe: {kind} {i}: seen {} lost {}", tp.len(), lost); }
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        // landing slots of everything sent, from one status read (covers sends whose notification never came)
        tokio::time::sleep(Duration::from_secs(15)).await;
        let sigs: Vec<_> = sent.iter().map(|x| x.0).collect();
        let mut land = Vec::new();
        if let Ok(st) = rpc.get_signature_statuses(&sigs).await {
            for (x, (_, s0)) in st.value.iter().zip(&sent) { if let Some(x) = x { land.push(x.slot.saturating_sub(*s0) as f64); } }
        }
        let landed_any = land.len();
        let q = |v: &mut Vec<f64>, p: f64| { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); if v.is_empty() { Value::Null } else { json!((v[((p * v.len() as f64) as usize).min(v.len() - 1)] * 1000.0).round() / 1000.0) } };
        out[kind] = json!({"n": n, "landed_by_status": landed_any, "status_slots_after_send": {"p50": q(&mut land, 0.5), "p95": q(&mut land, 0.95), "max": q(&mut land, 1.0)}, "landed": tp.len(), "landed_with_error": errs, "never_seen": lost,
            "processed_s": {"p50": q(&mut tp, 0.5), "p95": q(&mut tp, 0.95), "p99": q(&mut tp, 0.99)},
            "confirmed_s": {"p50": q(&mut tc, 0.5), "p95": q(&mut tc, 0.95), "p99": q(&mut tc, 0.99)},
            "slots_after_send": {"p50": q(&mut slots, 0.5), "p95": q(&mut slots, 0.95)}});
        eprintln!("{kind}: {}", out[kind]);
    }
    std::fs::write(&a[3], serde_json::to_vec_pretty(&out)?)?;
    println!("{out}");
    Ok(())
}
