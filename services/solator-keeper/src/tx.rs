//! Pure-Rust Solana legacy transaction & Solator instruction wire encoder.
//!
//! Zero external Solana SDK bloat; validates exact 1,232-byte packet MTU before signing
//! and supports optional Mainnet Jito tip attachment for MEV-competitive liquidations.

use crate::layout::{
    Pubkey, IX_ADL_RANK, IX_BACKSTOP, IX_GRID_CLAIM, IX_GRID_LIQUIDATE, IX_HUB_UPSERT_BATCH,
    IX_TRIG_BOOK_EXEC, MAX_IMR_BPS, MIN_IMR_BPS, MIN_MMR_BPS,
};
use ed25519_dalek::{Signer, SigningKey};
use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};

pub const SOLANA_TX_MTU: usize = 1_232;
pub const SYSTEM_PROGRAM_ID: Pubkey = [0u8; 32];

/// Official Jito Mainnet tip accounts (rotated round-robin when `SOLATOR_JITO_TIP_LAMPORTS > 0`).
pub const JITO_TIP_ACCOUNTS_B58: &[&str] = &[
    "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
    "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
    "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
    "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
    "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
    "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
    "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
    "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
];

static JITO_RR: AtomicUsize = AtomicUsize::new(0);

pub fn next_jito_tip_account() -> Result<Pubkey, String> {
    let idx = JITO_RR.fetch_add(1, Ordering::Relaxed) % JITO_TIP_ACCOUNTS_B58.len();
    decode_pubkey(JITO_TIP_ACCOUNTS_B58[idx])
}

pub fn compute_budget_program_id() -> Pubkey {
    // ComputeBudget111111111111111111111111111111
    [
        0x03, 0x06, 0x46, 0x6f, 0xe5, 0x21, 0x17, 0x32, 0xff, 0xec, 0xad, 0xba, 0x72, 0xc3, 0x9b,
        0xe7, 0xbc, 0x8c, 0xe5, 0xbb, 0xc5, 0xf7, 0x12, 0x6b, 0x2c, 0x43, 0x9b, 0x3a, 0x40, 0x00,
        0x00, 0x00,
    ]
}

#[derive(Clone, Debug)]
pub struct AccountMeta {
    pub pubkey: Pubkey,
    pub is_signer: bool,
    pub is_writable: bool,
}

impl AccountMeta {
    pub fn writable(pubkey: Pubkey) -> Self {
        Self {
            pubkey,
            is_signer: false,
            is_writable: true,
        }
    }
    pub fn readonly(pubkey: Pubkey) -> Self {
        Self {
            pubkey,
            is_signer: false,
            is_writable: false,
        }
    }
    pub fn signer_writable(pubkey: Pubkey) -> Self {
        Self {
            pubkey,
            is_signer: true,
            is_writable: true,
        }
    }
}

#[derive(Clone, Debug)]
pub struct Instruction {
    pub program_id: Pubkey,
    pub accounts: Vec<AccountMeta>,
    pub data: Vec<u8>,
}

pub fn decode_pubkey(s: &str) -> Result<Pubkey, String> {
    let v = bs58::decode(s)
        .into_vec()
        .map_err(|e| format!("invalid base58 pubkey '{s}': {e}"))?;
    if v.len() != 32 {
        return Err(format!("pubkey '{s}' decoded to {} bytes (expected 32)", v.len()));
    }
    let mut out = [0u8; 32];
    out.copy_from_slice(&v);
    Ok(out)
}

pub fn encode_pubkey(k: &Pubkey) -> String {
    bs58::encode(k).into_string()
}

pub fn short_key(k: &Pubkey) -> String {
    encode_pubkey(k).chars().take(8).collect()
}

fn encode_compact_u16(out: &mut Vec<u8>, mut val: u16) {
    loop {
        let mut elem = (val & 0x7f) as u8;
        val >>= 7;
        if val == 0 {
            out.push(elem);
            break;
        }
        elem |= 0x80;
        out.push(elem);
    }
}

fn compact_u16_len(val: usize) -> usize {
    if val < 0x80 {
        1
    } else if val < 0x4000 {
        2
    } else {
        3
    }
}

/// Exact serialized Solana legacy wire size (bytes) for `[ComputeBudget x2, ..ixs, optional JitoTip]`.
pub fn estimate_tx_wire_size(
    payer: &Pubkey,
    ixs: &[Instruction],
    jito_tip_lamports: u64,
) -> usize {
    let cb_prog = compute_budget_program_id();
    let mut keys: HashMap<Pubkey, ()> = HashMap::with_capacity(32);
    keys.insert(*payer, ());
    keys.insert(cb_prog, ());
    for ix in ixs {
        keys.insert(ix.program_id, ());
        for meta in &ix.accounts {
            keys.insert(meta.pubkey, ());
        }
    }
    if jito_tip_lamports > 0 {
        keys.insert(SYSTEM_PROGRAM_ID, ());
        if let Ok(tip_k) = decode_pubkey(JITO_TIP_ACCOUNTS_B58[0]) {
            keys.insert(tip_k, ());
        }
    }

    let n_keys = keys.len();
    let n_ixs = 2 + ixs.len() + usize::from(jito_tip_lamports > 0);

    // 1 byte sig count + 64 bytes sig + 3 bytes header + compact(n_keys) + 32*n_keys + 32 bytes blockhash + compact(n_ixs)
    let mut len = 1 + 64 + 3 + compact_u16_len(n_keys) + n_keys * 32 + 32 + compact_u16_len(n_ixs);
    // ComputeBudget limit ix: 1 + 1 + 1 + 5 = 8 B; ComputeBudget price ix: 1 + 1 + 1 + 9 = 12 B
    len += 8 + 12;
    for ix in ixs {
        len += 1
            + compact_u16_len(ix.accounts.len())
            + ix.accounts.len()
            + compact_u16_len(ix.data.len())
            + ix.data.len();
    }
    if jito_tip_lamports > 0 {
        // System transfer: prog_idx(1) + compact(2)(1) + 2 accounts(2) + compact(12)(1) + 12 data = 17 B
        len += 17;
    }
    len
}

/// Greedily pack up to `max_per_batch` instructions per transaction while guaranteeing every batch
/// fits strictly within `SOLANA_TX_MTU` (1,232 bytes).
pub fn pack_ix_batches<T>(
    payer: &Pubkey,
    items: Vec<(T, Instruction)>,
    max_per_batch: usize,
    jito_tip_lamports: u64,
) -> Vec<Vec<(T, Instruction)>> {
    let cap = max_per_batch.max(1);
    let mut batches: Vec<Vec<(T, Instruction)>> = Vec::new();
    let mut cur_meta: Vec<T> = Vec::with_capacity(cap);
    let mut cur_ixs: Vec<Instruction> = Vec::with_capacity(cap);

    for (meta, ix) in items {
        if !cur_ixs.is_empty() {
            let mut probe = Vec::with_capacity(cur_ixs.len() + 1);
            probe.extend_from_slice(&cur_ixs);
            probe.push(ix.clone());
            let fits = cur_ixs.len() < cap
                && estimate_tx_wire_size(payer, &probe, jito_tip_lamports) <= SOLANA_TX_MTU;
            if !fits {
                let batch = cur_meta
                    .drain(..)
                    .zip(cur_ixs.drain(..))
                    .collect::<Vec<_>>();
                batches.push(batch);
            }
        }
        cur_meta.push(meta);
        cur_ixs.push(ix);
    }

    if !cur_ixs.is_empty() {
        batches.push(cur_meta.into_iter().zip(cur_ixs.into_iter()).collect());
    }
    batches
}

/// Build an atomic `[IX_HUB_UPSERT_BATCH(user_markets), IX_GRID_LIQUIDATE]` bundle guaranteed to fit
/// under `SOLANA_TX_MTU` (1,232 bytes). Drops trailing hub markets if needed so the target market
/// (`hub_items[0]`) is always refreshed atomically in the exact same slot & transaction as liquidation.
pub fn build_atomic_hub_liq_bundle(
    program_id: Pubkey,
    payer: Pubkey,
    oracle_hub: Pubkey,
    hub_items: &[HubUpsertItem],
    liq_ix: Instruction,
    jito_tip_lamports: u64,
) -> (Vec<Instruction>, usize) {
    if hub_items.is_empty() {
        return (vec![liq_ix], 0);
    }
    let mut take = hub_items.len().min(16);
    while take > 0 {
        if let Ok(hub_ix) = ix_hub_upsert_batch(program_id, payer, oracle_hub, &hub_items[..take]) {
            let probe = vec![hub_ix.clone(), liq_ix.clone()];
            if estimate_tx_wire_size(&payer, &probe, jito_tip_lamports) <= SOLANA_TX_MTU {
                return (probe, take);
            }
        }
        take -= 1;
    }
    (vec![liq_ix], 0)
}

/// Build and sign a single-signer Solana legacy transaction with ComputeBudget header
/// and optional Jito tip transfer. Fails cleanly if size exceeds `SOLANA_TX_MTU` (1,232 bytes).
pub fn build_signed_tx(
    signer: &SigningKey,
    payer: &Pubkey,
    blockhash: &Pubkey,
    ixs: &[Instruction],
    cu_limit: u32,
    cu_price_micro_lamports: u64,
    jito_tip_lamports: u64,
) -> Result<(Vec<u8>, String), String> {
    if ixs.is_empty() {
        return Err("cannot build transaction with 0 instructions".to_string());
    }

    let cb_prog = compute_budget_program_id();
    let mut full_ixs = Vec::with_capacity(ixs.len() + 3);

    // 1. SetComputeUnitLimit (tag=2, u32 LE)
    let mut lim_data = Vec::with_capacity(5);
    lim_data.push(2);
    lim_data.extend_from_slice(&cu_limit.to_le_bytes());
    full_ixs.push(Instruction {
        program_id: cb_prog,
        accounts: Vec::new(),
        data: lim_data,
    });

    // 2. SetComputeUnitPrice (tag=3, u64 LE)
    let mut px_data = Vec::with_capacity(9);
    px_data.push(3);
    px_data.extend_from_slice(&cu_price_micro_lamports.to_le_bytes());
    full_ixs.push(Instruction {
        program_id: cb_prog,
        accounts: Vec::new(),
        data: px_data,
    });

    full_ixs.extend_from_slice(ixs);

    if jito_tip_lamports > 0 {
        let tip_acc = next_jito_tip_account()?;
        full_ixs.push(ix_system_transfer(*payer, tip_acc, jito_tip_lamports));
    }

    let mut acc_map: HashMap<Pubkey, (bool, bool)> = HashMap::with_capacity(32);
    acc_map.insert(*payer, (true, true));
    for ix in &full_ixs {
        for meta in &ix.accounts {
            let e = acc_map.entry(meta.pubkey).or_insert((false, false));
            e.0 |= meta.is_signer;
            e.1 |= meta.is_writable;
        }
        acc_map.entry(ix.program_id).or_insert((false, false));
    }

    let mut w_signers: Vec<Pubkey> = vec![*payer];
    let mut r_signers: Vec<Pubkey> = Vec::new();
    let mut w_nonsigners: Vec<Pubkey> = Vec::new();
    let mut r_nonsigners: Vec<Pubkey> = Vec::new();

    for (k, (s, w)) in &acc_map {
        if k == payer {
            continue;
        }
        match (*s, *w) {
            (true, true) => w_signers.push(*k),
            (true, false) => r_signers.push(*k),
            (false, true) => w_nonsigners.push(*k),
            (false, false) => r_nonsigners.push(*k),
        }
    }
    if w_signers.len() + r_signers.len() != 1 {
        return Err(format!(
            "single-signer builder received {} signers",
            w_signers.len() + r_signers.len()
        ));
    }
    w_nonsigners.sort_unstable();
    r_nonsigners.sort_unstable();

    let mut keys: Vec<Pubkey> = Vec::with_capacity(acc_map.len());
    keys.extend_from_slice(&w_signers);
    keys.extend_from_slice(&r_signers);
    keys.extend_from_slice(&w_nonsigners);
    keys.extend_from_slice(&r_nonsigners);

    if keys.len() > 255 {
        return Err(format!("too many accounts in tx: {}", keys.len()));
    }

    let idx_of = |k: &Pubkey| -> Result<u8, String> {
        keys.iter()
            .position(|x| x == k)
            .map(|i| i as u8)
            .ok_or_else(|| "missing account in compiled key table".to_string())
    };

    let mut msg = Vec::with_capacity(1024);
    msg.push((w_signers.len() + r_signers.len()) as u8);
    msg.push(r_signers.len() as u8);
    msg.push(r_nonsigners.len() as u8);

    encode_compact_u16(&mut msg, keys.len() as u16);
    for k in &keys {
        msg.extend_from_slice(k);
    }
    msg.extend_from_slice(blockhash);

    encode_compact_u16(&mut msg, full_ixs.len() as u16);
    for ix in &full_ixs {
        msg.push(idx_of(&ix.program_id)?);
        encode_compact_u16(&mut msg, ix.accounts.len() as u16);
        for meta in &ix.accounts {
            msg.push(idx_of(&meta.pubkey)?);
        }
        encode_compact_u16(&mut msg, ix.data.len() as u16);
        msg.extend_from_slice(&ix.data);
    }

    let sig = signer.sign(&msg);
    let sig_bytes = sig.to_bytes();
    let mut tx = Vec::with_capacity(1 + 64 + msg.len());
    encode_compact_u16(&mut tx, 1);
    tx.extend_from_slice(&sig_bytes);
    tx.extend_from_slice(&msg);

    if tx.len() > SOLANA_TX_MTU {
        return Err(format!(
            "encoded tx size {} exceeds Solana MTU {}",
            tx.len(),
            SOLANA_TX_MTU
        ));
    }

    Ok((tx, bs58::encode(&sig_bytes).into_string()))
}

#[derive(Clone, Debug)]
pub struct HubUpsertItem {
    pub slot_idx: u8,
    pub market: Pubkey,
    pub mark_px: u64,
    pub oracle_px: u64,
    pub imr_bps: u16,
    pub mmr_bps: u16,
}

/// `IX_HUB_UPSERT_BATCH (112)`: `[authority(s), hub(w)]`
pub fn ix_hub_upsert_batch(
    program_id: Pubkey,
    authority: Pubkey,
    hub: Pubkey,
    items: &[HubUpsertItem],
) -> Result<Instruction, String> {
    if items.is_empty() || items.len() > 16 {
        return Err(format!("hub batch size {} out of range 1..=16", items.len()));
    }
    let mut data = Vec::with_capacity(2 + items.len() * 53);
    data.push(IX_HUB_UPSERT_BATCH);
    data.push(items.len() as u8);
    for it in items {
        if it.mark_px == 0
            || it.oracle_px == 0
            || it.imr_bps < MIN_IMR_BPS
            || it.mmr_bps < MIN_MMR_BPS
            || it.imr_bps <= it.mmr_bps
            || it.imr_bps > MAX_IMR_BPS
        {
            return Err(format!(
                "invalid hub item slot={} mark={} oracle={} imr={} mmr={}",
                it.slot_idx, it.mark_px, it.oracle_px, it.imr_bps, it.mmr_bps
            ));
        }
        data.push(it.slot_idx);
        data.extend_from_slice(&it.market);
        data.extend_from_slice(&it.mark_px.to_le_bytes());
        data.extend_from_slice(&it.oracle_px.to_le_bytes());
        data.extend_from_slice(&it.imr_bps.to_le_bytes());
        data.extend_from_slice(&it.mmr_bps.to_le_bytes());
    }
    Ok(Instruction {
        program_id,
        accounts: vec![
            AccountMeta::signer_writable(authority),
            AccountMeta::writable(hub),
        ],
        data,
    })
}

/// `IX_TRIG_BOOK_EXEC (110)`: `[keeper(s), user(w), market(r), grid_book(w), trigger_book(w)]`
pub fn ix_trig_book_exec(
    program_id: Pubkey,
    keeper: Pubkey,
    user: Pubkey,
    market: Pubkey,
    grid_book: Pubkey,
    trigger_book: Pubkey,
    slot_idx: u8,
) -> Instruction {
    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::signer_writable(keeper),
            AccountMeta::writable(user),
            AccountMeta::readonly(market),
            AccountMeta::writable(grid_book),
            AccountMeta::writable(trigger_book),
        ],
        data: vec![IX_TRIG_BOOK_EXEC, slot_idx],
    }
}

/// `IX_GRID_LIQUIDATE (116)`:
/// `[target_user(w), market(r), grid_book(w), insurance(w), hub(r), ...optional(keeper_user(w), trigger_book(w))]`
pub fn ix_grid_liquidate(
    program_id: Pubkey,
    target_user: Pubkey,
    market: Pubkey,
    grid_book: Pubkey,
    insurance: Pubkey,
    oracle_hub: Pubkey,
    keeper_user: Option<Pubkey>,
    trigger_book: Option<Pubkey>,
    max_qty: u64,
) -> Instruction {
    let mut accounts = vec![
        AccountMeta::writable(target_user),
        AccountMeta::readonly(market),
        AccountMeta::writable(grid_book),
        AccountMeta::writable(insurance),
        AccountMeta::readonly(oracle_hub),
    ];
    if let Some(ku) = keeper_user {
        if ku != target_user {
            accounts.push(AccountMeta::writable(ku));
        }
    }
    if let Some(tb) = trigger_book {
        accounts.push(AccountMeta::writable(tb));
    }
    let mut data = Vec::with_capacity(9);
    data.push(IX_GRID_LIQUIDATE);
    data.extend_from_slice(&max_qty.to_le_bytes());
    Instruction {
        program_id,
        accounts,
        data,
    }
}

/// `IX_ADL_RANK (25)`: `[market(r), rank(w), counterparty(w), hub(r)]`
pub fn ix_adl_rank(
    program_id: Pubkey,
    market: Pubkey,
    rank: Pubkey,
    counterparty: Pubkey,
    oracle_hub: Pubkey,
) -> Instruction {
    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::readonly(market),
            AccountMeta::writable(rank),
            AccountMeta::writable(counterparty),
            AccountMeta::readonly(oracle_hub),
        ],
        data: vec![IX_ADL_RANK],
    }
}

/// `IX_BACKSTOP (6)`: `[target_user(w), market(w), insurance(w), rank(w), counterparty(w), hub(r)]`
pub fn ix_backstop(
    program_id: Pubkey,
    target_user: Pubkey,
    market: Pubkey,
    insurance: Pubkey,
    rank: Pubkey,
    counterparty: Pubkey,
    oracle_hub: Pubkey,
) -> Instruction {
    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::writable(target_user),
            AccountMeta::writable(market),
            AccountMeta::writable(insurance),
            AccountMeta::writable(rank),
            AccountMeta::writable(counterparty),
            AccountMeta::readonly(oracle_hub),
        ],
        data: vec![IX_BACKSTOP],
    }
}

/// `IX_GRID_CLAIM (105)`: `[user(w), market(r), grid_book(w)]`, data: `[105, mm_idx]`
pub fn ix_grid_claim(
    program_id: Pubkey,
    user: Pubkey,
    market: Pubkey,
    grid_book: Pubkey,
    mm_idx: u8,
) -> Instruction {
    Instruction {
        program_id,
        accounts: vec![
            AccountMeta::writable(user),
            AccountMeta::readonly(market),
            AccountMeta::writable(grid_book),
        ],
        data: vec![IX_GRID_CLAIM, mm_idx],
    }
}

/// SystemProgram::Transfer (tag=2 u32 LE + lamports u64 LE)
pub fn ix_system_transfer(from: Pubkey, to: Pubkey, lamports: u64) -> Instruction {
    let mut data = Vec::with_capacity(12);
    data.extend_from_slice(&2u32.to_le_bytes());
    data.extend_from_slice(&lamports.to_le_bytes());
    Instruction {
        program_id: SYSTEM_PROGRAM_ID,
        accounts: vec![
            AccountMeta::signer_writable(from),
            AccountMeta::writable(to),
        ],
        data,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn compute_budget_and_jito_tip_accounts_are_valid() {
        assert_eq!(
            encode_pubkey(&compute_budget_program_id()),
            "ComputeBudget111111111111111111111111111111"
        );
        for s in JITO_TIP_ACCOUNTS_B58 {
            assert!(decode_pubkey(s).is_ok(), "invalid jito tip account {s}");
        }
    }

    #[test]
    fn hub_batch_16_markets_fits_under_solana_mtu() {
        let signer = SigningKey::from_bytes(&[7u8; 32]);
        let payer = signer.verifying_key().to_bytes();
        let items: Vec<HubUpsertItem> = (0..16u8)
            .map(|i| HubUpsertItem {
                slot_idx: i,
                market: [i + 10; 32],
                mark_px: 100_000,
                oracle_px: 100_000,
                imr_bps: 500,
                mmr_bps: 250,
            })
            .collect();
        let ix = ix_hub_upsert_batch([1; 32], payer, [2; 32], &items).expect("valid batch");
        let (tx, _) = build_signed_tx(&signer, &payer, &[3; 32], &[ix], 30_000, 25_000, 0).expect("fits");
        assert!(tx.len() <= SOLANA_TX_MTU);
    }

    #[test]
    fn adl_bundle_with_jito_tip_fits_under_mtu() {
        let signer = SigningKey::from_bytes(&[9u8; 32]);
        let payer = signer.verifying_key().to_bytes();
        let pid = [11u8; 32];
        let ix1 = ix_adl_rank(pid, [1; 32], [2; 32], [3; 32], [4; 32]);
        let ix2 = ix_backstop(pid, [5; 32], [1; 32], [6; 32], [2; 32], [3; 32], [4; 32]);
        let est = estimate_tx_wire_size(&payer, &[ix1.clone(), ix2.clone()], 10_000);
        let (tx, _) =
            build_signed_tx(&signer, &payer, &[8; 32], &[ix1, ix2], 160_000, 50_000, 10_000)
                .expect("tx");
        assert_eq!(est, tx.len(), "wire size estimator must be byte-exact");
        assert!(tx.len() < 700);
    }

    #[test]
    fn atomic_hub_plus_liquidate_bundle_auto_trims_to_mtu() {
        let signer = SigningKey::from_bytes(&[5u8; 32]);
        let payer = signer.verifying_key().to_bytes();
        let pid = [11u8; 32];
        let hub = [12u8; 32];

        let hub_items: Vec<HubUpsertItem> = (0..16u8)
            .map(|i| HubUpsertItem {
                slot_idx: i,
                market: [i + 20; 32],
                mark_px: 50_000,
                oracle_px: 50_000,
                imr_bps: 500,
                mmr_bps: 250,
            })
            .collect();
        let liq_ix = ix_grid_liquidate(
            pid,
            [99; 32],
            [20; 32],
            [21; 32],
            [22; 32],
            hub,
            Some([23; 32]),
            Some([24; 32]),
            1_000_000_000,
        );

        let (bundle, bundled_mkts) =
            build_atomic_hub_liq_bundle(pid, payer, hub, &hub_items, liq_ix, 10_000);
        assert_eq!(bundle.len(), 2);
        assert!(bundled_mkts >= 8, "expected >=8 hub markets bundled, got {bundled_mkts}");
        let (tx, _) =
            build_signed_tx(&signer, &payer, &[7; 32], &bundle, 240_000, 50_000, 10_000)
                .expect("atomic hub+liq tx must fit MTU");
        assert!(tx.len() <= SOLANA_TX_MTU);
    }

    #[test]
    fn packs_grid_claims_and_triggers_into_mtu_safe_batches() {
        let signer = SigningKey::from_bytes(&[4u8; 32]);
        let payer = signer.verifying_key().to_bytes();
        let pid = [11u8; 32];

        // 10 distinct claims -> packs into batches of <= 6, every batch signs <= 1232 B
        let claims: Vec<(usize, Instruction)> = (0..10usize)
            .map(|i| {
                let b = (i as u8) + 30;
                (
                    i,
                    ix_grid_claim(pid, [b; 32], [b + 50; 32], [b + 100; 32], 255),
                )
            })
            .collect();
        let claim_batches = pack_ix_batches(&payer, claims, 6, 0);
        assert_eq!(claim_batches.len(), 2);
        assert_eq!(claim_batches[0].len(), 6);
        assert_eq!(claim_batches[1].len(), 4);
        for batch in &claim_batches {
            let ixs: Vec<Instruction> = batch.iter().map(|(_, ix)| ix.clone()).collect();
            let (tx, _) = build_signed_tx(
                &signer,
                &payer,
                &[1; 32],
                &ixs,
                45_000 * ixs.len() as u32,
                25_000,
                0,
            )
            .expect("claim batch fits MTU");
            assert!(tx.len() <= SOLANA_TX_MTU);
        }

        // 6 distinct triggers -> packs into batches of <= 4, every batch signs <= 1232 B
        let trigs: Vec<(usize, Instruction)> = (0..6usize)
            .map(|i| {
                let b = (i as u8) + 40;
                (
                    i,
                    ix_trig_book_exec(pid, payer, [b; 32], [b + 10; 32], [b + 20; 32], [b + 30; 32], i as u8),
                )
            })
            .collect();
        let trig_batches = pack_ix_batches(&payer, trigs, 4, 0);
        assert_eq!(trig_batches.len(), 2);
        assert_eq!(trig_batches[0].len(), 4);
        assert_eq!(trig_batches[1].len(), 2);
        for batch in &trig_batches {
            let ixs: Vec<Instruction> = batch.iter().map(|(_, ix)| ix.clone()).collect();
            let (tx, _) = build_signed_tx(
                &signer,
                &payer,
                &[1; 32],
                &ixs,
                65_000 * ixs.len() as u32,
                50_000,
                0,
            )
            .expect("trigger batch fits MTU");
            assert!(tx.len() <= SOLANA_TX_MTU);
        }
    }
}
