#[path = "../../program/src/state.rs"]
#[allow(dead_code)]
mod state;
include!("common.rs");

const ED25519_PROG: Address = Address::new_from_array([
    3, 125, 70, 214, 124, 147, 251, 190, 18, 249, 66, 143, 131, 141, 64, 255,
    5, 112, 116, 73, 39, 244, 138, 100, 252, 202, 112, 68, 128, 0, 0, 0,
]);
const INSTRUCTIONS_SYSVAR: Address = Address::new_from_array([
    6, 167, 213, 23, 24, 123, 209, 102, 53, 218, 212, 4, 85, 253, 194, 192,
    193, 36, 198, 143, 33, 86, 117, 165, 219, 186, 203, 95, 8, 0, 0, 0,
]);

const IX_PULL_ORACLE: u8 = 98;
const PULL_FLAG_CLOSED: u32 = 1 << 0;
const PULL_FLAG_AUCTION: u32 = 1 << 1;

fn pull_msg(market: &Address, px_raw: i64, conf_raw: u64, pt: i64, flags: u32, seq: u32) -> [u8; 72] {
    let mut m = [0u8; 72];
    m[0..8].copy_from_slice(b"etpull01");
    m[8..40].copy_from_slice(market.as_ref());
    m[40..48].copy_from_slice(&px_raw.to_le_bytes());
    m[48..56].copy_from_slice(&conf_raw.to_le_bytes());
    m[56..64].copy_from_slice(&pt.to_le_bytes());
    m[64..68].copy_from_slice(&flags.to_le_bytes());
    m[68..72].copy_from_slice(&seq.to_le_bytes());
    m
}

/// Build a self-contained Ed25519SigVerify precompile instruction with 1..N signatures.
fn ed25519_ix(entries: &[(&Keypair, [u8; 72])]) -> Instruction {
    let n = entries.len();
    let hdr_len = 2 + 14 * n;
    let mut data = vec![0u8; hdr_len];
    data[0] = n as u8;
    data[1] = 0;
    for (i, (kp, msg)) in entries.iter().enumerate() {
        let sig = kp.sign_message(msg);
        let pk_off = data.len() as u16;
        data.extend_from_slice(kp.pubkey().as_ref());
        let sig_off = data.len() as u16;
        data.extend_from_slice(sig.as_ref());
        let msg_off = data.len() as u16;
        data.extend_from_slice(msg);
        let o = 2 + 14 * i;
        let put = |buf: &mut [u8], k: usize, v: u16| {
            buf[o + 2 * k..o + 2 * k + 2].copy_from_slice(&v.to_le_bytes());
        };
        put(&mut data, 0, sig_off);
        put(&mut data, 1, 0xffff);
        put(&mut data, 2, pk_off);
        put(&mut data, 3, 0xffff);
        put(&mut data, 4, msg_off);
        put(&mut data, 5, msg.len() as u16);
        put(&mut data, 6, 0xffff);
    }
    Instruction { program_id: ED25519_PROG, accounts: vec![], data }
}

fn init_agg(e: &mut Env, keeper: &Keypair, agg: Address) {
    e.prog_acct(agg, state::AGG_SIZE);
    let mut d = vec![40u8];
    d.extend_from_slice(&e.feed);
    d.extend_from_slice(&(-8i32).to_le_bytes());
    d.extend_from_slice(&2000u64.to_le_bytes());
    let ix = Instruction {
        program_id: e.pid,
        accounts: vec![AccountMeta::new(keeper.pubkey(), true), w(&agg)],
        data: d,
    };
    let tx = Transaction::new_signed_with_payer(&[ix], Some(&e.admin.pubkey()), &[&e.admin, keeper], e.svm.latest_blockhash());
    e.svm.send_transaction(tx).expect("init_agg");
    e.svm.expire_blockhash();
}

fn pull_ix(pid: Address, market: Address, oracle_auth: Address, extras: &[AccountMeta]) -> Instruction {
    let mut accounts = vec![w(&market), r(&oracle_auth), r(&INSTRUCTIONS_SYSVAR)];
    accounts.extend_from_slice(extras);
    Instruction { program_id: pid, accounts, data: vec![IX_PULL_ORACLE] }
}

#[test]
fn pull_oracle_single_and_idempotent_concurrent_with_cu_profile() {
    let keeper = Keypair::new();
    let trader = Keypair::new();
    let mut e = Env::new();
    e.svm.airdrop(&trader.pubkey(), 10_000_000_000).unwrap();
    let o = e.oracle; init_agg(&mut e, &keeper, o);

    // Trader pays 100% of gas (protocol keeper signs off-chain, spends 0 SOL!)
    let msg = pull_msg(&e.market, 506_200_000_000, 100_000_000, e.ts + 1, 0, 1);
    let tx = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, msg)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    let res = e.svm.send_transaction(tx).expect("pull_oracle single");
    e.svm.expire_blockhash();
    println!("CU_PULL_ORACLE_SINGLE={}", res.compute_units_consumed);
    assert!(res.compute_units_consumed < 5_000, "unexpectedly high CU: {}", res.compute_units_consumed);
    let ms = e.market_state();
    assert_eq!(ms.oracle_px, 506_200, "price scaled to ticks");
    assert_eq!(ms.oracle_ts, e.ts + 1);

    // Idempotent concurrent pull (same timestamp): second trader in same slot succeeds without reverting!
    let tx2 = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, msg)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    e.svm.send_transaction(tx2).expect("idempotent concurrent pull");
    e.svm.expire_blockhash();

    // Unauthorized signer must be rejected
    let evil = Keypair::new();
    let bad_msg = pull_msg(&e.market, 100_000_000_000, 10_000_000, e.ts + 2, 0, 2);
    let bad_tx = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&evil, bad_msg)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    assert!(e.svm.send_transaction(bad_tx).is_err(), "rogue signer rejected");
    e.svm.expire_blockhash();

    // Stale timestamp (> max_age_secs) must be rejected
    let stale_msg = pull_msg(&e.market, 506_500_000_000, 10_000_000, e.ts - 10_000, 0, 3);
    let stale_tx = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, stale_msg)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    assert!(e.svm.send_transaction(stale_tx).is_err(), "stale timestamp rejected");
}

#[test]
fn pull_oracle_decentralized_2of3_quorum_zero_write_lock() {
    let k1 = Keypair::new();
    let k2 = Keypair::new();
    let k3 = Keypair::new();
    let trader = Keypair::new();
    let mut e = Env::new();
    e.svm.airdrop(&trader.pubkey(), 10_000_000_000).unwrap();

    // Create 3 independent member AGG accounts + OracleSet (2-of-3 quorum)
    let a1 = Keypair::new().pubkey();
    let a2 = Keypair::new().pubkey();
    let a3 = Keypair::new().pubkey();
    init_agg(&mut e, &k1, a1);
    init_agg(&mut e, &k2, a2);
    init_agg(&mut e, &k3, a3);

    // Initialize OracleSet directly at e.oracle (n=3, quorum=2)
    e.prog_acct(e.oracle, state::OSET_SIZE);
    let mut d = vec![43u8, 2u8, 3u8];
    d.extend_from_slice(a1.as_ref());
    d.extend_from_slice(a2.as_ref());
    d.extend_from_slice(a3.as_ref());
    let init_ix = Instruction { program_id: e.pid, accounts: vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&e.oracle)], data: d };
    let tx = Transaction::new_signed_with_payer(&[init_ix], Some(&e.admin.pubkey()), &[&e.admin], e.svm.latest_blockhash());
    e.svm.send_transaction(tx).expect("oset_init");
    e.svm.expire_blockhash();

    let members = [r(&a1), r(&a2), r(&a3)]; // ALL READ-ONLY -> ZERO WRITE LOCKS!

    // 1-of-3 signature alone must fail quorum check
    let m1 = pull_msg(&e.market, 250_000_000_000, 10_000_000, e.ts + 1, 0, 1);
    let tx_fail = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&k1, m1)]), pull_ix(e.pid, e.market, e.oracle, &members)],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    assert!(e.svm.send_transaction(tx_fail).is_err(), "1-of-3 must fail quorum");
    e.svm.expire_blockhash();

    // 2-of-3 signatures succeed and return exact median (midpoint of 250_000 & 250_200 = 250_100)
    let m2 = pull_msg(&e.market, 250_200_000_000, 10_000_000, e.ts + 1, 0, 1);
    let tx_ok = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&k1, m1), (&k2, m2)]), pull_ix(e.pid, e.market, e.oracle, &members)],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    let res = e.svm.send_transaction(tx_ok).expect("2-of-3 pull_oracle");
    e.svm.expire_blockhash();
    println!("CU_PULL_ORACLE_2OF3={}", res.compute_units_consumed);
    assert_eq!(e.market_state().oracle_px, 250_100, "exact 2-of-3 median applied");
}

#[test]
fn tradfi_pull_bounds_auction_guard_and_offhours_half_funding() {
    let keeper = Keypair::new();
    let trader = Keypair::new();
    let mut e = Env::new();
    e.svm.airdrop(&trader.pubkey(), 10_000_000_000).unwrap();
    let o = e.oracle; init_agg(&mut e, &keeper, o);

    // Configure TradFi discovery bounds on Market: ±3.5% (350 bps), thresh 75%, max 2 re-anchors
    let mut cfg_d = vec![69u8]; // IX_MARKET_CFG (65 bytes)
    cfg_d.extend_from_slice(&350u64.to_le_bytes());
    cfg_d.extend_from_slice(&7500u64.to_le_bytes());
    cfg_d.extend_from_slice(&2u64.to_le_bytes());
    cfg_d.extend_from_slice(&0u64.to_le_bytes());
    cfg_d.extend_from_slice(keeper.pubkey().as_ref());
    let cfg_ix = Instruction { program_id: e.pid, accounts: vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&e.market)], data: cfg_d };
    let tx = Transaction::new_signed_with_payer(&[cfg_ix], Some(&e.admin.pubkey()), &[&e.admin], e.svm.latest_blockhash());
    e.svm.send_transaction(tx).expect("market_cfg bounds");
    e.svm.expire_blockhash();

    // 1. Regular session pull sets anchor at 500_000 ($50,000)
    let m_open = pull_msg(&e.market, 500_000_000_000, 10_000_000, e.ts + 1, 0, 1);
    let tx1 = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, m_open)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    e.svm.send_transaction(tx1).expect("open pull");
    e.svm.expire_blockhash();
    assert_eq!(e.market_state().session, 0);
    assert_eq!(e.market_state().bound_ref, 500_000);

    // 2. Opening-Auction bad-print guard: +4% jump with PULL_FLAG_AUCTION rejected (>150 bps)
    let m_bad_auc = pull_msg(&e.market, 520_000_000_000, 10_000_000, e.ts + 2, PULL_FLAG_AUCTION, 2);
    let tx_auc = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, m_bad_auc)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    assert!(e.svm.send_transaction(tx_auc).is_err(), "auction bad-print >150bps rejected");
    e.svm.expire_blockhash();

    // 3. Closed session (PULL_FLAG_CLOSED) flips m.session = 1 and clamps mark inside discovery bounds
    let sl_cl = e.slot + 5; e.set_time(sl_cl);
    let m_closed = pull_msg(&e.market, 505_000_000_000, 10_000_000, e.ts, PULL_FLAG_CLOSED, 3);
    let tx_cl = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, m_closed)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    e.svm.send_transaction(tx_cl).expect("closed pull");
    e.svm.expire_blockhash();
    let ms_cl = e.market_state();
    assert_eq!(ms_cl.session, 1, "flipped to INTERNAL_BAND");
    assert_eq!(ms_cl.bound_ref, 500_000, "bound anchored to last regular close");

    // 4. Verify 0.5x off-hours funding dampening on period roll:
    // Inject identical premium accumulator and roll period in session=0 vs session=1
    let mut acct = e.svm.get_account(&e.market).unwrap();
    let prem_val: i64 = 4_000_000; // 400 bps * 1 slot
    let prem_slots: u64 = 1;
    // Set prem_acc, prem_slots, period_start=0 so next pull rolls funding
    let m_bytes = &mut acct.data;
    // Verify offsets from state::Market via copy
    let mut mk_s: state::Market = unsafe { core::ptr::read_unaligned(m_bytes.as_ptr() as *const state::Market) };
    mk_s.prem_acc = prem_val;
    mk_s.prem_slots = prem_slots;
    mk_s.period_start = 0;
    mk_s.session = 1;
    unsafe { core::ptr::write_unaligned(m_bytes.as_mut_ptr() as *mut state::Market, mk_s) };
    e.svm.set_account(e.market, acct).unwrap();

    let next_sl = e.slot + 10_000; e.set_time(next_sl);
    let m_roll_closed = pull_msg(&e.market, 505_000_000_000, 10_000_000, e.ts, PULL_FLAG_CLOSED, 4);
    let tx_rc = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, m_roll_closed)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    e.svm.send_transaction(tx_rc).expect("roll closed");
    e.svm.expire_blockhash();
    let rate_closed = e.market_state().funding_rate;

    // Now roll the exact same premium in regular session (session=0)
    let mut acct2 = e.svm.get_account(&e.market).unwrap();
    let mut mk_s2: state::Market = unsafe { core::ptr::read_unaligned(acct2.data.as_ptr() as *const state::Market) };
    mk_s2.prem_acc = prem_val;
    mk_s2.prem_slots = prem_slots;
    mk_s2.period_start = 0;
    mk_s2.session = 0;
    unsafe { core::ptr::write_unaligned(acct2.data.as_mut_ptr() as *mut state::Market, mk_s2) };
    e.svm.set_account(e.market, acct2).unwrap();

    let next_sl2 = e.slot + 10_000; e.set_time(next_sl2);
    let m_roll_open = pull_msg(&e.market, 505_000_000_000, 10_000_000, e.ts, 0, 5);
    let tx_ro = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, m_roll_open)]), pull_ix(e.pid, e.market, e.oracle, &[])],
        Some(&trader.pubkey()),
        &[&trader],
        e.svm.latest_blockhash(),
    );
    e.svm.send_transaction(tx_ro).expect("roll open");
    let rate_open = e.market_state().funding_rate;
    println!("FUNDING_RATE_OPEN={} FUNDING_RATE_CLOSED_OFFHOURS={}", rate_open, rate_closed);
    assert!(rate_open > 0);
    assert_eq!(rate_closed, rate_open / 2, "off-hours TradFi funding must be 0.5x regular rate");
}


#[test]
fn atomic_user_paid_pull_and_trade_zero_protocol_sol() {
    let keeper = Keypair::new();
    let mut e = Env::new();
    let o = e.oracle;
    init_agg(&mut e, &keeper, o);

    // Create resting bid & ask shards + two funded traders (maker & taker)
    let sh_ask = e.shard(1, 100_000);
    let (maker_kp, maker_u) = e.user(50_000_000_000);
    let (taker_kp, taker_u) = e.user(50_000_000_000);
    e.svm.airdrop(&maker_kp.pubkey(), 10_000_000_000).unwrap();
    e.svm.airdrop(&taker_kp.pubkey(), 10_000_000_000).unwrap();

    // Record keeper lamports before (must stay 0 -> protocol pays ZERO SOL!)
    let keeper_bal_before = e.svm.get_account(&keeper.pubkey()).map(|a| a.lamports).unwrap_or(0);
    assert_eq!(keeper_bal_before, 0, "off-chain pull signer needs 0 SOL");

    // 1. Maker atomically pulls oracle ($100.00 = 100_000 ticks) and places resting ask at 100_050 in 1 tx (maker pays gas!)
    let m1 = pull_msg(&e.market, 100_000_000_000, 10_000_000, e.ts + 1, 0, 1);
    let place_ask = Instruction {
        program_id: e.pid,
        accounts: trade_accts(&maker_kp, &maker_u, &e.market, &[sh_ask]),
        data: batch_data(&[], &[place_item(1, 1, 100_050, 1_000, 0, 0)]),
    };
    let tx1 = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, m1)]), pull_ix(e.pid, e.market, o, &[]), place_ask],
        Some(&maker_kp.pubkey()),
        &[&maker_kp],
        e.svm.latest_blockhash(),
    );
    let r1 = e.svm.send_transaction(tx1).expect("atomic pull + maker place");
    e.svm.expire_blockhash();
    println!("CU_ATOMIC_PULL_PLUS_PLACE={}", r1.compute_units_consumed);

    // 2. Taker atomically pulls fresh oracle ($100.10 = 100_100 ticks) and crosses resting ask in 1 tx (taker pays gas!)
    let m2 = pull_msg(&e.market, 100_100_000_000, 10_000_000, e.ts + 2, 0, 2);
    let take_bid = Instruction {
        program_id: e.pid,
        accounts: trade_accts(&taker_kp, &taker_u, &e.market, &[sh_ask]),
        data: batch_data(&[], &[place_item(0, 4, 100_200, 500, 0, 0)]), // IOC buy 500 @ 100_200
    };
    let tx2 = Transaction::new_signed_with_payer(
        &[ed25519_ix(&[(&keeper, m2)]), pull_ix(e.pid, e.market, o, &[]), take_bid],
        Some(&taker_kp.pubkey()),
        &[&taker_kp],
        e.svm.latest_blockhash(),
    );
    let r2 = e.svm.send_transaction(tx2).expect("atomic pull + taker fill");
    println!("CU_ATOMIC_PULL_PLUS_FILL={}", r2.compute_units_consumed);

    assert_eq!(e.market_state().oracle_px, 100_100);
    assert_eq!(e.user_state(&taker_u).pos[0].base, 500, "taker filled 500 lots atomically");
    assert_eq!(e.svm.get_account(&keeper.pubkey()).map(|a| a.lamports).unwrap_or(0), 0, "protocol signer spent 0 lamports");
}
