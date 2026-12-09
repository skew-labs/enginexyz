#[path = "../../program/src/state.rs"]
#[allow(dead_code)]
mod state;
#[path = "../../perp-core/src/spec.rs"]
#[allow(dead_code)]
mod spec;

include!("common.rs");

const IOC: u8 = 4;
const BAD_ACCOUNT: u32 = 1;
const NOT_LIQUIDATABLE: u32 = 5;
const CAP: u32 = 12;
const MISSING_SHARDS: u32 = 19;
const MAX_TAKE_SHARDS: u64 = 16;

fn alloc(e: &mut Env, k: Address, sz: usize) {
    e.svm.set_account(k, Account { lamports: 1_000_000_000, data: vec![0u8; sz], owner: e.pid, executable: false, rent_epoch: 0 }).unwrap();
}

fn single(item: Vec<u8>) -> Vec<u8> {
    let mut d = vec![1u8];
    d.extend_from_slice(&item);
    d
}

fn amt(tag: u8, v: u64) -> Vec<u8> {
    let mut d = vec![tag];
    d.extend_from_slice(&v.to_le_bytes());
    d
}

fn code(r: Result<(), String>) -> Option<u32> {
    match r {
        Ok(()) => None,
        Err(s) => Some(
            s.split("Custom(")
                .nth(1)
                .and_then(|x| x.split(')').next())
                .and_then(|x| x.parse().ok())
                .unwrap_or(u32::MAX),
        ),
    }
}

fn try_send(e: &mut Env, accounts: Vec<AccountMeta>, data: Vec<u8>, signers: &[&Keypair]) -> Option<u32> {
    let ix = Instruction { program_id: e.pid, accounts, data };
    let mut s: Vec<&Keypair> = vec![&e.admin];
    s.extend_from_slice(signers);
    let tx = Transaction::new_signed_with_payer(&[ix], Some(&e.admin.pubkey()), &s, e.svm.latest_blockhash());
    let r = e.svm.send_transaction(tx);
    e.svm.expire_blockhash();
    code(match r {
        Ok(_) => Ok(()),
        Err(f) => Err(format!("{:?}\n{}", f.err, f.meta.logs.join("\n"))),
    })
}

struct Mkt {
    market: Address,
    ins: Address,
    oracle: Address,
    feed: [u8; 32],
    vault: Address,
    vault_pda: Address,
}

fn switch(e: &mut Env, m: &Mkt) {
    e.market = m.market;
    e.ins = m.ins;
    e.oracle = m.oracle;
    e.feed = m.feed;
    e.vault = m.vault;
    e.vault_pda = m.vault_pda;
}

fn pool2(e: &mut Env) -> (Mkt, Mkt, Keypair) {
    let pa = Keypair::new();
    e.svm.airdrop(&pa.pubkey(), 10_000_000_000).unwrap();
    let pool = Address::new_unique();
    let (vpda, bump) = Address::find_program_address(&[b"vault", pool.as_ref()], &e.pid);
    let mint = Address::from(e.market_state().mint);
    let vault = Address::new_unique();
    e.svm
        .set_account(
            vault,
            Account {
                lamports: 1_000_000_000,
                data: token_acct(&mint, &vpda, 0),
                owner: TOKEN,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();
    alloc(e, pool, POOL_SIZE);
    let mut d = vec![27u8, bump];
    d.extend_from_slice(&0u64.to_le_bytes());
    e.send("", vec![AccountMeta::new(pa.pubkey(), true), w(&pool), r(&vault)], d, &[&pa], true);

    let mut mk = |feed_b: u8| -> Mkt {
        let market = Address::new_unique();
        let ins = Address::new_unique();
        let oracle = Address::new_unique();
        let feed = [feed_b; 32];
        alloc(e, market, MARKET_SIZE);
        alloc(e, ins, INS_SIZE);
        let mut pd = vec![32u8];
        pd.extend_from_slice(market.as_ref());
        e.send("", vec![w(&pool), AccountMeta::new_readonly(pa.pubkey(), true)], pd, &[&pa], true);
        e.set_time(e.slot + spec::TIMELOCK_SLOTS + 1);
        let mut id = vec![10u8, bump];
        id.extend_from_slice(&feed);
        for v in [BW, 1000, 500, 3600, (-8i64) as u64, 1, 1_000_000, 1_000_000_000] {
            id.extend_from_slice(&v.to_le_bytes());
        }
        e.send(
            "",
            vec![
                AccountMeta::new(e.admin.pubkey(), true),
                w(&market),
                w(&ins),
                r(&vault),
                r(&oracle),
                w(&pool),
                AccountMeta::new(pa.pubkey(), true),
            ],
            id,
            &[&pa],
            true,
        );
        Mkt { market, ins, oracle, feed, vault, vault_pda: vpda }
    };
    let ma = mk(11);
    let mb = mk(12);
    (ma, mb, pa)
}

fn upd(e: &mut Env, ms: &[&Mkt], px_e8: i64) {
    for m in ms {
        switch(e, m);
        e.oracle_update("", px_e8, None);
    }
}

#[test]
fn fix1_duplicate_writable_account_aliasing_and_readonly_load_rejected() {
    let mut e = Env::new();
    e.oracle_update("", 1000_00000000, None);
    let b0 = e.shard(0, 99_900);
    let a0 = e.shard(1, 100_000);
    let (t, tu) = e.user(5_000_000);
    let (mk, orc) = (e.market, e.oracle);

    // 1. Duplicate writable Shard passed to aggregate -> rejected upfront by check_no_program_alias (BadAccount)
    assert_eq!(
        try_send(&mut e, vec![w(&mk), w(&a0), w(&a0)], vec![16], &[]),
        Some(BAD_ACCOUNT),
        "duplicate writable Shard must be rejected"
    );

    // 2. Duplicate writable User passed to batch -> rejected upfront
    assert_eq!(
        try_send(
            &mut e,
            vec![AccountMeta::new(t.pubkey(), true), w(&tu), r(&mk), w(&b0), w(&tu)],
            single(place_item(0, 1, 99_950, 10, 0, 0)),
            &[&t],
        ),
        Some(BAD_ACCOUNT),
        "duplicate writable User must be rejected"
    );

    // 3. Duplicate writable Market passed to update_oracle -> rejected upfront
    assert_eq!(
        try_send(&mut e, vec![w(&mk), r(&orc), w(&mk)], vec![4], &[]),
        Some(BAD_ACCOUNT),
        "duplicate writable Market must be rejected"
    );

    // 4. Duplicate writable User passed to settle_funding -> rejected upfront
    assert_eq!(
        try_send(&mut e, vec![w(&tu), r(&mk), w(&tu)], vec![15], &[]),
        Some(BAD_ACCOUNT),
        "duplicate writable User in settle must be rejected"
    );

    // 5. Read-only Shard passed to place (mutating path) -> rejected by load::is_writable()
    assert_eq!(
        try_send(
            &mut e,
            vec![AccountMeta::new(t.pubkey(), true), w(&tu), r(&mk), r(&b0)],
            single(place_item(0, 1, 99_950, 10, 0, 0)),
            &[&t],
        ),
        Some(BAD_ACCOUNT),
        "read-only Shard passed to place must be rejected"
    );

    // 6. Read-only User passed to settle_funding -> rejected by load::is_writable()
    assert_eq!(
        try_send(&mut e, vec![r(&tu), r(&mk)], vec![15], &[]),
        Some(BAD_ACCOUNT),
        "read-only User passed to settle must be rejected"
    );

    // 7. Read-only Market passed to aggregate -> rejected by load::is_writable()
    assert_eq!(
        try_send(&mut e, vec![r(&mk), w(&a0)], vec![16], &[]),
        Some(BAD_ACCOUNT),
        "read-only Market passed to aggregate must be rejected"
    );

    // 8. Control: non-aliased read-only Market duplicated in read-only slots is sound (&T + &T) and succeeds
    assert_eq!(
        try_send(&mut e, vec![w(&tu), r(&mk), r(&mk)], vec![15], &[]),
        None,
        "shared read-only Market views do not alias &mut"
    );
}

#[test]
fn fix2_shard_limit_aligned_across_spec_init_and_book() {
    assert_eq!(spec::MAX_SHARD_NO, 256, "MAX_SHARD_NO must match 256-bit [u64; 4] mark_seen bitset");
    assert_eq!(spec::MAX_SHARDS_PER_MARKET, 64, "MAX_SHARDS_PER_MARKET must match init_shard & liquidate_book mask");
    assert_eq!(spec::ORDER_ID_SHARD_BITS_CAP, 1 << 23, "ORDER_ID_SHARD_BITS_CAP documents 23-bit order_id high field");
    assert!(spec::MAX_SHARDS_PER_MARKET <= spec::MAX_SHARD_NO);
    assert!(spec::MAX_SHARD_NO <= spec::ORDER_ID_SHARD_BITS_CAP);

    let mut e = Env::new();
    e.oracle_update("", 1000_00000000, None);

    let (mk, orc, adm) = (e.market, e.oracle, e.admin.pubkey());
    // Create MAX_TAKE_SHARDS (16) bid shards and 16 ask shards -> all succeed (total 32 <= MAX_SHARDS_PER_MARKET)
    let mut bids = Vec::new();
    let mut asks = Vec::new();
    for i in 0..MAX_TAKE_SHARDS {
        bids.push(e.shard(0, 90_000 + i * BW));
        asks.push(e.shard(1, 100_000 + i * BW));
    }
    assert_eq!(e.market_state().n_shards, 2 * MAX_TAKE_SHARDS);

    // 17th bid shard hits MAX_TAKE_SHARDS cap cleanly (E::Cap = 12)
    let extra = Address::new_unique();
    alloc(&mut e, extra, SHARD_SIZE);
    let mut d = vec![11u8, 0u8];
    d.extend_from_slice(&(90_000 + MAX_TAKE_SHARDS * BW).to_le_bytes());
    assert_eq!(
        try_send(&mut e, vec![AccountMeta::new(adm, true), w(&mk), w(&extra)], d, &[]),
        Some(CAP),
        "exceeding per-side shard limit returns Cap"
    );

    // Full-set oracle update across all 32 shards succeeds cleanly
    let mut upd_accs = vec![w(&mk), r(&orc)];
    for s in bids.iter().chain(asks.iter()) {
        upd_accs.push(r(s));
    }
    e.set_time(e.slot + 1);
    e.oracle_update("", 1000_00000000, None);
    assert_eq!(try_send(&mut e, upd_accs, vec![4], &[]), None, "oracle scan_book accepts full 32-shard set");

    // Duplicate read-only shard in oracle scan_book is caught by mark_seen (BadAccount)
    let dup_accs = vec![w(&mk), r(&orc), r(&bids[0]), r(&bids[0])];
    assert_eq!(try_send(&mut e, dup_accs, vec![4], &[]), Some(BAD_ACCOUNT), "mark_seen rejects duplicate shard");
}

#[test]
fn fix3_open_order_mm_and_single_tx_cross_market_liquidation() {
    let mut e = Env::new();
    let (ma, mb, pa) = pool2(&mut e);
    upd(&mut e, &[&ma, &mb], 1000_00000000);

    switch(&mut e, &ma);
    let a0 = e.shard_by(1, 100_000, &pa);
    let b0 = e.shard_by(0, 90_000, &pa);
    let b_near = e.shard_by(0, 99_900, &pa);

    let (lp, lpu) = e.user(50_000_000_000);
    // LP offers liquidity on A
    e.send("", trade_accts(&lp, &lpu, &ma.market, &[a0]), single(place_item(1, 1, 100_000, 500, 0, 0)), &[&lp], true);
    e.send("", trade_accts(&lp, &lpu, &ma.market, &[b0]), single(place_item(0, 1, 90_000, 1000, 0, 0)), &[&lp], true);

    // -------------------------------------------------------------------------
    // Part A: Account with healthy small position (base = 10, mm_pos ~ 50k) + HUGE resting bid (bid_open = 170)
    // After a small price drop from 100k -> 96k, eq drops below mm_gross (180 * 96k * 5% = 864k),
    // while eq (~1.81M -> wait let's size cash tightly!) stays WELL ABOVE mm_pos (10 * 96k * 5% = 48k)!
    // -------------------------------------------------------------------------
    // At px = 100_000 (notional per lot = 100_000):
    // IMR = 1000 bps (10%), MMR = 500 bps (5%).
    // Trader deposits 1_000_000 ($1.00):
    // - Opens long 10 lots @ 100_000 (notional 1_000_000, IM=100k, MM=50k)
    // - Places resting bid for 90 lots @ 99_900 (gross = 100 lots, notional 10_000_000, IM=1_000_000 <= eq 1_000_000!)
    // Now price rises to 101_000? Wait: on a long 10 lots, price rise increases eq by +10*1k = +10k, while mm_gross rises by 100*1k*5% = +5k.
    // On a price DROP to 95_000:
    // - eq = 1_000_000 - 10*5_000 = 950_000. mm_gross(95k) = 100 * 95k * 5% = 475_000. Still above.
    // To get mm_pos <= eq < mm_gross cleanly:
    // Deposit 1_000_000, buy 60 lots @ 100_000 (cost 6_000_000), place resting bid 40 lots @ 99_900 (gross = 100 lots, IM = 1_000_000).
    // Now drop oracle from 100_000 -> 91_000 (drop 9_000 per lot):
    // - eq = 1_000_000 - 60 * 9_000 = 460_000
    // - mm_pos   = 60 * 91_000 * 5% = 273_000  (eq 460k >= mm_pos 273k -> POSITION IS HEALTHY!)
    // - mm_gross = 100 * 91_000 * 5% = 455_000 -> drop to 90_500:
    //   eq = 1_000_000 - 60 * 9_500 = 430_000
    //   mm_pos   = 60 * 90_500 * 5% = 271_500  (eq 430k >> mm_pos 271.5k -> HEALTHY POSITION!)
    //   mm_gross = 100 * 90_500 * 5% = 452_500 (eq 430k < mm_gross 452.5k -> OPEN ORDERS BREACH MM!)
    let (u1, u1u) = e.user(1_010_000);
    e.send("", trade_accts(&u1, &u1u, &ma.market, &[a0]), single(place_item(0, IOC, 100_000, 60, 0, 0)), &[&u1], true);
    e.send("", trade_accts(&u1, &u1u, &ma.market, &[b_near]), single(place_item(0, 1, 99_900, 40, 0, 0)), &[&u1], true);

    // While healthy (px = 100_000), liq_cancel MUST reject with NotLiquidatable
    assert_eq!(
        try_send(&mut e, vec![w(&u1u), r(&ma.market), w(&a0), w(&b0), w(&b_near)], vec![77], &[]),
        Some(NOT_LIQUIDATABLE),
        "healthy account with resting orders must reject liq_cancel"
    );

    // Drop price to 90_500 -> eq (430k) < mm_gross (452.5k), while eq (430k) > mm_pos (271.5k)
    e.set_time(e.slot + 1);
    upd(&mut e, &[&ma, &mb], 905_00000000);
    switch(&mut e, &ma);

    // 1. liquidate_book MUST NOT seize the healthy 60-lot position (post-cancel recheck returns NotLiquidatable!)
    assert_eq!(
        try_send(&mut e, vec![w(&u1u), r(&ma.market), w(&ma.ins), w(&a0), w(&b0), w(&b_near)], amt(34, u64::MAX), &[]),
        Some(NOT_LIQUIDATABLE),
        "liquidate_book must not seize a position that is healthy once open orders are cancelled"
    );

    // 2. IX_LIQ_CANCEL NOW SUCCEEDS because mm includes open orders (eq < mm_gross)!
    assert_eq!(
        try_send(&mut e, vec![w(&u1u), r(&ma.market), w(&a0), w(&b0), w(&b_near)], vec![77], &[]),
        None,
        "liq_cancel must clear under-margined resting orders when eq < mm_gross"
    );
    let u1s = e.user_state(&u1u);
    assert_eq!(u1s.pos[0].bid_open, 0, "resting bid cleared by liq_cancel");
    assert_eq!(u1s.pos[0].base, 60, "healthy position preserved untouched");

    // -------------------------------------------------------------------------
    // Part B: Underwater cross-margin account with resting order in Market B
    // Liquidate in ONE SINGLE TX (no prior IX_LIQ_CANCEL!) by passing Market B's shards!
    // -------------------------------------------------------------------------
    e.set_time(e.slot + 1);
    upd(&mut e, &[&ma, &mb], 1000_00000000);
    switch(&mut e, &mb);
    let sb0 = e.shard_by(0, 50_000, &pa);
    let sb1 = e.shard_by(1, 110_000, &pa);

    switch(&mut e, &ma);
    let (u2, u2u) = e.user(1_500_000);
    // Open long 130 lots on Market A
    e.send("", trade_accts(&u2, &u2u, &ma.market, &[a0]), single(place_item(0, IOC, 100_000, 130, 0, 0)), &[&u2], true);
    // Park resting bid on Market B
    switch(&mut e, &mb);
    let mut acc_b = trade_accts(&u2, &u2u, &mb.market, &[sb0]);
    acc_b.push(r(&ma.market));
    e.send("", acc_b, single(place_item(0, 1, 50_000, 5, 0, 0)), &[&u2], true);

    // Price drops to 92_000 -> u2 is deeply underwater on Market A (eq ~ 460k < mm_pos ~ 598k)
    e.set_time(e.slot + 1);
    upd(&mut e, &[&ma, &mb], 920_00000000);
    switch(&mut e, &ma);

    // 1. Omitting Market B's shard STILL returns MissingShards (hidden-fill defense preserved!)
    assert_eq!(
        try_send(&mut e, vec![w(&u2u), r(&ma.market), w(&ma.ins), w(&a0), w(&b0), w(&b_near), r(&mb.market)], amt(34, u64::MAX), &[]),
        Some(MISSING_SHARDS),
        "omitting Market B shard must still fail with MissingShards"
    );

    // 2. Passing Market B's shards directly to liquidate_book liquidates in ONE ATOMIC TX without prior liq_cancel!
    assert_eq!(
        try_send(
            &mut e,
            vec![w(&u2u), r(&ma.market), w(&ma.ins), w(&a0), w(&b0), w(&b_near), r(&mb.market), w(&sb0), w(&sb1)],
            amt(34, u64::MAX),
            &[],
        ),
        None,
        "single-TX liquidate_book must atomically cancel Market B orders and liquidate without prior liq_cancel"
    );
    let u2s = e.user_state(&u2u);
    let pos_a = u2s.pos.iter().find(|p| p.market == ma.market.to_bytes()).expect("pos A");
    assert!(pos_a.base < 130, "Market A position was liquidated in single TX (base={})", pos_a.base);
    let has_b_orders = u2s.pos.iter().any(|p| p.market == mb.market.to_bytes() && (p.n_orders != 0 || p.bid_open != 0 || p.ask_open != 0));
    assert!(!has_b_orders, "Market B resting orders were atomically cancelled in the liquidation TX");
}
