//! On-chain latency of a taker order and a maker requote on a deployment, measured the way a fast client sees it: the
//! transaction goes straight to the current and next leaders over QUIC (TPU), and its status comes from signature
//! subscriptions (processed and confirmed) opened before the send, so no RPC polling or per-IP read limit is in the timing.
//! Usage: lat_probe <config.json> <n> <out.json>. Config from deploy/lat_probe_cfg.py. Never prints keys.
use std::{sync::{mpsc, Arc}, thread, time::{Duration, Instant}};
use serde_json::{json, Value};
use solana_address::Address;
use solana_client::{pubsub_client::PubsubClient, rpc_client::RpcClient, rpc_config::RpcSignatureSubscribeConfig, tpu_client::{TpuClient, TpuClientConfig}};
use solana_commitment_config::CommitmentConfig;
use solana_instruction::{AccountMeta, Instruction};
use solana_keypair::Keypair;
use solana_signer::Signer;
use solana_transaction::Transaction;

fn addr(v: &Value) -> Address { v.as_str().unwrap().parse().unwrap() }

fn main() -> anyhow::Result<()> {
    let a: Vec<String> = std::env::args().collect();
    let c: Value = serde_json::from_slice(&std::fs::read(&a[1])?)?;
    let n: usize = a[2].parse()?;
    let key: Vec<u8> = serde_json::from_slice(&std::fs::read(c["key"].as_str().unwrap())?)?;
    let kp = Keypair::try_from(&key[..])?;
    let (pid, market, agg, fast, user, slab) = (addr(&c["program"]), addr(&c["market"]), addr(&c["agg"]), addr(&c["fast"]), addr(&c["user"]), addr(&c["slab"]));
    let slabs: Vec<Address> = c["slabs"].as_array().unwrap().iter().map(addr).collect();
    let (idx, px, ws) = (c["idx"].as_u64().unwrap(), c["px"].as_u64().unwrap(), c["ws"].as_str().unwrap().to_string());
    let rpc = Arc::new(RpcClient::new(c["rpc"].as_str().unwrap().to_string()));
    let tpu = TpuClient::new(rpc.clone(), &ws, TpuClientConfig { fanout_slots: 2 })?;
    let cb: Address = "ComputeBudget111111111111111111111111111111".parse()?;
    let budget = |cu: u32| vec![Instruction::new_with_bytes(cb, &[&[2u8][..], &cu.to_le_bytes()].concat(), vec![]),
                                Instruction::new_with_bytes(cb, &[&[3u8][..], &10_000u64.to_le_bytes()].concat(), vec![])];
    let mut out = json!({});
    for kind in ["requote", "take"] {
        let (mut tp, mut tc, mut slots, mut lost) = (Vec::new(), Vec::new(), Vec::new(), 0usize);
        let mut bh = rpc.get_latest_blockhash_with_commitment(CommitmentConfig::processed())?.0;
        for i in 0..n {
            if i % 10 == 9 { bh = rpc.get_latest_blockhash_with_commitment(CommitmentConfig::processed())?.0; }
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
            let (txc, rxc) = mpsc::channel();
            for cm in [CommitmentConfig::processed(), CommitmentConfig::confirmed()] {
                let (ws, txc) = (ws.clone(), txc.clone());
                thread::spawn(move || {
                    let cfg = RpcSignatureSubscribeConfig { commitment: Some(cm), enable_received_notification: Some(false) };
                    if let Ok((_s, rx)) = PubsubClient::signature_subscribe(ws.as_str(), &sig, Some(cfg)) {
                        let _ = txc.send((cm, None, Instant::now()));
                        if let Ok(r) = rx.recv_timeout(Duration::from_secs(25)) { let _ = txc.send((cm, Some(r.context.slot), Instant::now())); }
                    }
                });
            }
            // both subscriptions open before the send
            let mut ready = 0; let t_wait = Instant::now();
            while ready < 2 && t_wait.elapsed() < Duration::from_secs(10) { if let Ok((_, None, _)) = rxc.recv_timeout(Duration::from_secs(10)) { ready += 1; } }
            let s0 = rpc.get_slot_with_commitment(CommitmentConfig::processed()).unwrap_or(0);
            let t0 = Instant::now();
            tpu.send_wire_transaction(bincode_tx(&tx));
            let (mut gp, mut gc) = (None, None);
            while (gp.is_none() || gc.is_none()) && t0.elapsed() < Duration::from_secs(25) {
                match rxc.recv_timeout(Duration::from_secs(25)) {
                    Ok((cm, Some(slot), t)) => { let dt = (t - t0).as_secs_f64(); if cm == CommitmentConfig::processed() { gp = Some(dt); slots.push(slot.saturating_sub(s0) as f64); } else { gc = Some(dt); } }
                    Ok(_) => {}
                    Err(_) => break,
                }
            }
            match (gp, gc) { (Some(p), c_) => { tp.push(p); if let Some(c_) = c_ { tc.push(c_); } } _ => lost += 1 }
            thread::sleep(Duration::from_millis(300));
        }
        let q = |v: &mut Vec<f64>, p: f64| { v.sort_by(|a, b| a.partial_cmp(b).unwrap()); if v.is_empty() { Value::Null } else { json!((v[((p * v.len() as f64) as usize).min(v.len() - 1)] * 1000.0).round() / 1000.0) } };
        out[kind] = json!({"n": n, "landed": tp.len(), "never_landed": lost,
            "processed_s": {"p50": q(&mut tp, 0.5), "p95": q(&mut tp, 0.95), "p99": q(&mut tp, 0.99)},
            "confirmed_s": {"p50": q(&mut tc, 0.5), "p95": q(&mut tc, 0.95), "p99": q(&mut tc, 0.99)},
            "slots_after_send": {"p50": q(&mut slots, 0.5), "p95": q(&mut slots, 0.95)}});
        eprintln!("{kind}: {}", out[kind]);
    }
    std::fs::write(&a[3], serde_json::to_vec_pretty(&out)?)?;
    println!("{out}");
    Ok(())
}

fn bincode_tx(tx: &Transaction) -> Vec<u8> { bincode::serialize(tx).expect("tx serializes") }
