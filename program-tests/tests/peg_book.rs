//! LiteSVM verification & CU benchmarks for v3.3 Zero-Cancel Oracle-Anchored Hybrid CLOB (`PegBook` × `GridBook`):
//! 1. Zero-Cancel LVR Immunity: +2% fair price jump teleports MM quotes atomically via Ed25519 signed price with 0 MM txs
//! 2. Intra-Slot Avellaneda-Stoikov Skew & Dynamic Vol-Widening without MM cancel/requote transactions
//! 3. Single-Loop NBBO Competition against passive GridBook resting orders, anti-cherry-picking monotonic `ts_ms`,
//!    hard `max_qty_per_slot`/`max_short` caps, and graceful fallback to GridBook when no signed price is attached
#![allow(dead_code, unused_imports)]
#[path = "../../perp-core/src/spec.rs"]
mod spec;
#[path = "../../program/src/state.rs"]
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

const IX_GRID_INIT: u8 = 99;
const IX_GRID_REGISTER_MM: u8 = 100;
const IX_GRID_TAKE: u8 = 102;
const IX_GRID_PLACE: u8 = 103;
const IX_GRID_CLAIM: u8 = 105;
const IX_PEG_INIT: u8 = 117;
const IX_PEG_SET_CURVE: u8 = 118;

const GRID_BOOK_SIZE: usize = 112 + (1 + 16) * 8 * 2 + 8 * 96 + 32 * 64 + 1024 * 32 + 512 * 64;
const PEG_BOOK_SIZE: usize = 144 + 8 * 128; // 1,168 B

fn peg_msg(market: &Address, fair_px: u64, ts_ms: u64, conf_bps: u16, flags: u16, seq: u32) -> [u8; 64] {
    let mut m = [0u8; 64];
    m[0..8].copy_from_slice(&spec::PEG_PX_MAGIC);
    m[8..40].copy_from_slice(market.as_ref());
    m[40..48].copy_from_slice(&fair_px.to_le_bytes());
    m[48..56].copy_from_slice(&ts_ms.to_le_bytes());
    m[56..58].copy_from_slice(&conf_bps.to_le_bytes());
    m[58..60].copy_from_slice(&flags.to_le_bytes());
    m[60..64].copy_from_slice(&seq.to_le_bytes());
    m
}

fn ed25519_peg_ix(entries: &[(&Keypair, [u8; 64])]) -> Instruction {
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

fn pack_set_curve(
    mm_idx: u8,
    enabled: u8,
    n_levels: u8,
    max_long: i64,
    max_short: i64,
    max_qty_per_slot: u64,
    base_inv: i64,
    skew_max_bps: u16,
    vol_mult_bps: u16,
    min_spread_bps: u16,
    max_dev_mark_bps: u16,
    spreads: [u16; 4],
    lots: [u64; 4],
) -> Vec<u8> {
    let mut d = Vec::with_capacity(85);
    d.push(IX_PEG_SET_CURVE);
    d.push(mm_idx);
    d.push(enabled);
    d.push(n_levels);
    d.push(0);
    d.extend_from_slice(&max_long.to_le_bytes());
    d.extend_from_slice(&max_short.to_le_bytes());
    d.extend_from_slice(&max_qty_per_slot.to_le_bytes());
    d.extend_from_slice(&base_inv.to_le_bytes());
    d.extend_from_slice(&skew_max_bps.to_le_bytes());
    d.extend_from_slice(&vol_mult_bps.to_le_bytes());
    d.extend_from_slice(&min_spread_bps.to_le_bytes());
    d.extend_from_slice(&max_dev_mark_bps.to_le_bytes());
    for s in spreads {
        d.extend_from_slice(&s.to_le_bytes());
    }
    for l in lots {
        d.extend_from_slice(&l.to_le_bytes());
    }
    d
}

fn setup_hybrid(e: &mut Env) -> (Address, Address, Keypair, Keypair, Address) {
    e.oracle_update("ora", 1000_00000000, None); // ORACLE = 100_000
    let (mm_auth, mm_user) = e.user(5_000_000_000);
    let px_signer = Keypair::new();

    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send("gb_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)], d_init, &[&e.admin.insecure_clone()], true);
    e.send("gb_reg_mm", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), r(&mm_auth.pubkey()), r(&mm_user)], vec![IX_GRID_REGISTER_MM, 0], &[&e.admin.insecure_clone()], true);

    let pb = Address::new_unique();
    e.prog_acct(pb, PEG_BOOK_SIZE);
    let mut p_init = vec![IX_PEG_INIT];
    p_init.extend_from_slice(px_signer.pubkey().as_ref());
    p_init.extend_from_slice(&2_000u32.to_le_bytes()); // 2s max age
    p_init.push(0); // single key mode
    e.send(
        "peg_init",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), r(&gb), w(&pb)],
        p_init,
        &[&e.admin.insecure_clone()],
        true,
    );

    (gb, pb, px_signer, mm_auth, mm_user)
}

fn read_user_pos0(e: &Env, user: &Address) -> (i64, i64, i64) {
    let acc = e.svm.get_account(user).unwrap();
    let cash = i64::from_le_bytes(acc.data[40..48].try_into().unwrap());
    let base = i64::from_le_bytes(acc.data[96 + 32..96 + 40].try_into().unwrap());
    let cost = i64::from_le_bytes(acc.data[96 + 72..96 + 80].try_into().unwrap());
    (cash, base, cost)
}

fn take_with_peg(
    e: &mut Env,
    taker_auth: &Keypair,
    taker_u: &Address,
    gb: &Address,
    pb: &Address,
    px_signer: &Keypair,
    msg: Option<[u8; 64]>,
    side: u8,
    limit_px: u64,
    qty: u64,
) -> Result<u64, String> {
    let mut td = vec![IX_GRID_TAKE, side, 0];
    td.extend_from_slice(&limit_px.to_le_bytes());
    td.extend_from_slice(&qty.to_le_bytes());
    let take_ix = Instruction {
        program_id: e.pid,
        accounts: vec![
            AccountMeta::new_readonly(taker_auth.pubkey(), true),
            w(taker_u),
            r(&e.market),
            w(gb),
            w(pb),
            r(&INSTRUCTIONS_SYSVAR),
        ],
        data: td,
    };
    let ixs = match msg {
        Some(m) => vec![ed25519_peg_ix(&[(px_signer, m)]), take_ix],
        None => vec![take_ix],
    };
    let tx = Transaction::new_signed_with_payer(&ixs, Some(&taker_auth.pubkey()), &[taker_auth], e.svm.latest_blockhash());
    let res = e.svm.send_transaction(tx);
    e.svm.expire_blockhash();
    match res {
        Ok(meta) => Ok(meta.compute_units_consumed),
        Err(err) => Err(format!("{:?}", err.err)),
    }
}

#[test]
fn peg_zero_cancel_lvr_immunity_and_cu() {
    let mut e = Env::new();
    let (gb, pb, px_signer, mm_auth, mm_user) = setup_hybrid(&mut e);
    let (t_auth, t_u) = e.user(500_000_000);

    // Register MM0 Zero-Cancel curve once: 2/5/10/20 bps spreads, 10/20/40/80 lots, 20 bps max skew, 1.5x vol mult
    let curve = pack_set_curve(0, 1, 4, 200, 200, 100, 0, 20, 15_000, 1, 500, [2, 5, 10, 20], [10, 20, 40, 80]);
    e.send(
        "peg_set_curve",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), r(&gb), w(&pb)],
        curve,
        &[&mm_auth.insecure_clone()],
        true,
    );

    // Fair price jumps +2.0% (100_000 -> 102_000) with ZERO MM cancel/requote transactions!
    let now_ms = (e.ts as u64) * 1_000;
    let m_jump = peg_msg(&e.market, 102_000, now_ms, 0, 0, 1);

    // 1. Toxic sniping taker trying to buy at stale 100_500 MUST get zero fill (LVR = 0!)
    let snipe = take_with_peg(&mut e, &t_auth, &t_u, &gb, &pb, &px_signer, Some(m_jump), 0, 100_500, 5);
    assert!(snipe.is_err(), "stale-price LVR snipe MUST fail against teleported PegBook ask");

    // 2. Honest taker buying 5 lots at new fair (limit 103_000) fills at ceil(102_000 * 1.0002) = 102_021
    let m_jump2 = peg_msg(&e.market, 102_000, now_ms + 100, 0, 0, 2);
    let cu = take_with_peg(&mut e, &t_auth, &t_u, &gb, &pb, &px_signer, Some(m_jump2), 0, 103_000, 5)
        .expect("honest peg take must fill");
    let (_, base, cost) = read_user_pos0(&e, &t_u);
    assert_eq!(base, 5);
    let avg_px = cost / 5;
    assert_eq!(avg_px, 102_021, "exact 2bps ask above teleported 102_000 fair");
    println!("PASS: PegBook Zero-Cancel LVR Immunity verified! 5-lot take CU = {cu}");

    // 3. MM seamlessly claims pegged fills via existing IX_GRID_CLAIM (zero new settlement instruction!)
    e.send("grid_claim_mm0", vec![w(&mm_user), r(&e.market), w(&gb)], vec![IX_GRID_CLAIM, 0], &[], true);
    let (_, mm_base, _) = read_user_pos0(&e, &mm_user);
    assert_eq!(mm_base, -5, "MM received exact -5 short delta from PegBook fill");
}

#[test]
fn peg_intraslot_avellaneda_stoikov_skew_and_vol_widening() {
    let mut e = Env::new();
    let (gb, pb, px_signer, mm_auth, _) = setup_hybrid(&mut e);
    let (t1_auth, t1_u) = e.user(500_000_000);
    let (t2_auth, t2_u) = e.user(500_000_000);
    let (t3_auth, t3_u) = e.user(500_000_000);

    // MM0 curve: max_short=20, max_long=20, skew_max=20 bps, vol_mult=15_000 (1.5x), tier0=2bps (10 lots), tier1=5bps (10 lots)
    let curve = pack_set_curve(0, 1, 2, 20, 20, 100, 0, 20, 15_000, 1, 500, [2, 5, 0, 0], [10, 10, 0, 0]);
    e.send(
        "peg_set_curve",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), r(&gb), w(&pb)],
        curve,
        &[&mm_auth.insecure_clone()],
        true,
    );

    let now_ms = (e.ts as u64) * 1_000;
    let m0 = peg_msg(&e.market, 100_000, now_ms, 0, 0, 1);

    // Fill 1 in slot S: 10 lots at inv=0 -> tier 0 (2 bps) -> 100_020
    take_with_peg(&mut e, &t1_auth, &t1_u, &gb, &pb, &px_signer, Some(m0), 0, 105_000, 10).expect("fill 1");
    let (_, b1, c1) = read_user_pos0(&e, &t1_u);
    assert_eq!((b1, c1 / 10), (10, 100_020));

    // Fill 2 in THE EXACT SAME SLOT S (zero Ed25519 needed, zero MM tx!):
    // MM live inv is now -10 / 20 => skew = -10 bps => tier 1 ask = 5 - (-10) = 15 bps => 100_150!
    take_with_peg(&mut e, &t2_auth, &t2_u, &gb, &pb, &px_signer, None, 0, 105_000, 10).expect("fill 2 same slot");
    let (_, b2, c2) = read_user_pos0(&e, &t2_u);
    assert_eq!((b2, c2 / 10), (10, 100_150), "intra-slot Avellaneda-Stoikov skew raised ask 2bps -> 15bps!");

    // Advance 1 slot & push volatile signed price (conf_bps = 20 => vol_add = 20 * 1.5 = 30 bps):
    // MM is now at max_short (-20), so taker SELLS 5 lots to MM bid:
    // inv = -20 / 20 => skew = -20 bps; tier 0 bid_off = (2 + 30 + (-20)).max(1) = 12 bps => 99_880!
    let next_sl = e.slot + 1;
    e.set_time(next_sl);
    let m_vol = peg_msg(&e.market, 100_000, (e.ts as u64) * 1_000, 20, 0, 2);
    take_with_peg(&mut e, &t3_auth, &t3_u, &gb, &pb, &px_signer, Some(m_vol), 1, 95_000, 5).expect("vol-widened sell");
    let (_, b3, c3) = read_user_pos0(&e, &t3_u);
    assert_eq!(b3, -5);
    assert_eq!((-c3) / 5, 99_880, "dynamic vol-widening (+30bps) + short-covering skew (-20bps) = 12bps bid");
    println!("PASS: Intra-slot Avellaneda-Stoikov skew (100_020 -> 100_150) & dynamic vol-widening (99_880) verified!");
}

#[test]
fn peg_nbbo_hybrid_competition_and_risk_guards() {
    let mut e = Env::new();
    let (gb, pb, px_signer, mm_auth, _) = setup_hybrid(&mut e);
    let (maker_a, maker_u) = e.user(500_000_000);
    let (taker_a, taker_u) = e.user(500_000_000);

    // MM0 PegBook curve: ask at 100_020 (2 bps), max_qty_per_slot = 12
    let curve = pack_set_curve(0, 1, 1, 100, 100, 12, 0, 0, 0, 1, 500, [2, 0, 0, 0], [50, 0, 0, 0]);
    e.send(
        "peg_set_curve",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), r(&gb), w(&pb)],
        curve,
        &[&mm_auth.insecure_clone()],
        true,
    );

    // Passive resting user posts a tighter GridBook ask at 100_010 (5 lots) AND a wider ask at 100_050 (10 lots)
    let mut gp1 = vec![IX_GRID_PLACE, 1];
    gp1.extend_from_slice(&100_010u64.to_le_bytes());
    gp1.extend_from_slice(&5u64.to_le_bytes());
    e.send("gp_tight", vec![AccountMeta::new_readonly(maker_a.pubkey(), true), w(&maker_u), r(&e.market), w(&gb)], gp1, &[&maker_a.insecure_clone()], true);

    let mut gp2 = vec![IX_GRID_PLACE, 1];
    gp2.extend_from_slice(&100_050u64.to_le_bytes());
    gp2.extend_from_slice(&10u64.to_le_bytes());
    e.send("gp_wide", vec![AccountMeta::new_readonly(maker_a.pubkey(), true), w(&maker_u), r(&e.market), w(&gb)], gp2, &[&maker_a.insecure_clone()], true);

    // Single-TX NBBO sweep of 20 lots:
    //  - First 5 lots fill passive GridBook ask @ 100_010 (strictly better than PegBook 100_020)
    //  - Next 12 lots fill PegBook MM curve @ 100_020 (strictly better than GridBook 100_050, capped by max_qty_per_slot=12!)
    //  - Last 3 lots spill back to passive GridBook ask @ 100_050!
    let now_ms = (e.ts as u64) * 1_000;
    let m0 = peg_msg(&e.market, 100_000, now_ms + 500, 0, 0, 1);
    take_with_peg(&mut e, &taker_a, &taker_u, &gb, &pb, &px_signer, Some(m0), 0, 101_000, 20).expect("nbbo hybrid sweep");
    let (_, base, cost) = read_user_pos0(&e, &taker_u);
    assert_eq!(base, 20);
    let expected_cost = 5 * 100_010 + 12 * 100_020 + 3 * 100_050;
    assert_eq!(cost, expected_cost, "exact 3-leg NBBO routing (Grid 100_010 -> Peg 100_020 cap 12 -> Grid 100_050)");

    // Anti-cherry-picking: older ts_ms < last_ts_ms MUST be rejected (Stale)
    let m_old = peg_msg(&e.market, 99_500, now_ms + 100, 0, 0, 2);
    let cherry = take_with_peg(&mut e, &taker_a, &taker_u, &gb, &pb, &px_signer, Some(m_old), 0, 101_000, 1);
    assert!(cherry.is_err(), "cherry-picked older ts_ms MUST fail");

    // Graceful degradation: next slot with NO signed price attached -> PegBook sleeps, remaining 7 lots on GridBook @ 100_050 still fill!
    let next_sl = e.slot + 2;
    e.set_time(next_sl);
    take_with_peg(&mut e, &taker_a, &taker_u, &gb, &pb, &px_signer, None, 0, 101_000, 7).expect("graceful grid fallback");
    let (_, base2, _) = read_user_pos0(&e, &taker_u);
    assert_eq!(base2, 27, "passive GridBook liquidity filled cleanly with no signed price");
    println!("PASS: 3-leg NBBO hybrid sweep, slot cap, anti-cherry-picking, and graceful fallback ALL VERIFIED!");
}
