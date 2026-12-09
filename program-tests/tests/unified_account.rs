// LiteSVM verification & CU benchmarks for v3.2 unified single-account scaling:
// 1. TriggerBook (64 TP/SL slots, permissionless execution against GridBook)
// 2. OracleHub (128 markets in 1 read-only account) + dynamic UserPosExt realloc (16 -> 64 positions)
// 3. GridBook Worst-Price Eviction (spam-proof 384-slot general limit pool)
#![allow(dead_code, unused_imports)]
#[path = "../../perp-core/src/spec.rs"]
mod spec;
#[path = "../../program/src/state.rs"]
mod state;
include!("common.rs");

const IX_GRID_INIT: u8 = 99;
const IX_GRID_REGISTER_MM: u8 = 100;
const IX_GRID_REPLACE: u8 = 101;
const IX_GRID_TAKE: u8 = 102;
const IX_GRID_PLACE: u8 = 103;
const IX_GRID_CLAIM: u8 = 105;
const IX_HUB_SET_AUTH: u8 = 115;
const IX_GRID_LIQUIDATE: u8 = 116;
const IX_LIQUIDATE: u8 = spec::IX_LIQUIDATE as u8;
const IX_ADL_RANK: u8 = spec::IX_ADL_RANK as u8;
const IX_ADL: u8 = spec::IX_BACKSTOP as u8;
const IX_TRIG_BOOK_INIT: u8 = 107;
const IX_TRIG_BOOK_SET: u8 = 108;
const IX_TRIG_BOOK_CANCEL: u8 = 109;
const IX_TRIG_BOOK_EXEC: u8 = 110;
const IX_HUB_INIT: u8 = 111;
const IX_HUB_UPSERT_BATCH: u8 = 112;
const IX_HUB_CHECK_MARGIN: u8 = 113;
const IX_USER_EXPAND_POS: u8 = 114;

const GRID_BOOK_SIZE: usize = 112 + (1 + 16) * 8 * 2 + 8 * 96 + 32 * 64 + 1024 * 32 + 512 * 64;
const TRIG_BOOK_SIZE: usize = 80 + 64 * 88; // 5,712 B
const ORACLE_HUB_SIZE: usize = 56 + 128 * 64; // 8,248 B

fn pack_replace(mm_idx: u8, base_delta: i16, bids: &[(u8, u32); 8], asks: &[(u8, u32); 8]) -> Vec<u8> {
    let mut d = Vec::with_capacity(85);
    d.push(IX_GRID_REPLACE);
    d.push(mm_idx);
    d.push(1);
    d.extend_from_slice(&base_delta.to_le_bytes());
    for &(off, lots) in bids {
        d.push(off);
        d.extend_from_slice(&lots.to_le_bytes());
    }
    for &(off, lots) in asks {
        d.push(off);
        d.extend_from_slice(&lots.to_le_bytes());
    }
    d
}

fn pack_trig_set(kind: u8, side: u8, ro: u8, trig_px: u64, lim_px: u64, qty: u64, oid: u64) -> Vec<u8> {
    let mut d = Vec::with_capacity(45);
    d.push(IX_TRIG_BOOK_SET);
    d.push(kind);
    d.push(side);
    d.push(ro);
    d.push(0);
    d.extend_from_slice(&trig_px.to_le_bytes());
    d.extend_from_slice(&lim_px.to_le_bytes());
    d.extend_from_slice(&qty.to_le_bytes());
    d.extend_from_slice(&oid.to_le_bytes());
    d.extend_from_slice(&0u64.to_le_bytes()); // GTC
    d
}

#[test]
fn v32_trigger_book_64_slots_and_grid_exec() {
    let mut e = Env::new();
    e.oracle_update("ora_init", 1000_00000000, None);
    let (mm_auth, mm_user) = e.user(5_000_000_000);
    let (tk_auth, tk_user) = e.user(5_000_000_000);
    let keeper = Keypair::new();
    e.svm.airdrop(&keeper.pubkey(), 10_000_000_000).unwrap();

    // Setup GridBook + MM quotes around ORACLE (100_000)
    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send("gb_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)], d_init, &[&e.admin.insecure_clone()], true);
    e.send("gb_reg_mm", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), r(&mm_auth.pubkey()), r(&mm_user)], vec![IX_GRID_REGISTER_MM, 0], &[&e.admin.insecure_clone()], true);

    let bids = [(1, 200), (2, 200), (3, 200), (4, 200), (5, 200), (6, 200), (7, 200), (8, 200)];
    let asks = [(1, 200), (2, 200), (3, 200), (4, 200), (5, 200), (6, 200), (7, 200), (8, 200)];
    e.send("gb_mm_quote", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 0, &bids, &asks), &[&mm_auth.insecure_clone()], true);

    // Taker opens Long 50 lots on GridBook
    let mut d_take = vec![IX_GRID_TAKE, 0, 0];
    d_take.extend_from_slice(&(ORACLE + 10).to_le_bytes());
    d_take.extend_from_slice(&50u64.to_le_bytes());
    e.send("taker_open_long_50", vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), w(&tk_user), r(&e.market), w(&gb)], d_take, &[&tk_auth.insecure_clone()], true);

    // 1. Init TriggerBook (64 slots)
    let tb = Address::new_unique();
    e.prog_acct(tb, TRIG_BOOK_SIZE);
    e.send(
        "trig_book_init (64 slots)",
        vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), r(&tk_user), w(&tb)],
        vec![IX_TRIG_BOOK_INIT],
        &[&tk_auth.insecure_clone()],
        true,
    );

    // 2. Fill all 64 slots (32 TP + 32 SL pairs) — proves 4-slot User ceiling is broken!
    // Slot 0 = Long TP at mark >= 100_000 (immediately triggerable), Slots 1..63 = distant TP/SL
    e.send(
        "trig_book_set (slot 0 TP)",
        vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), r(&tk_user), r(&e.market), w(&tb)],
        pack_trig_set(1, 1, 1, ORACLE, ORACLE - 50, 50, 1000),
        &[&tk_auth.insecure_clone()],
        true,
    );
    for i in 1..64u64 {
        let kind = (i % 2) as u8;
        let px = if kind == 1 { ORACLE + 5000 + i } else { ORACLE - 5000 - i };
        e.send(
            &format!("trig_set_{}", i),
            vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), r(&tk_user), r(&e.market), w(&tb)],
            pack_trig_set(kind, 1, 1, px, 0, 10, 1000 + i),
            &[&tk_auth.insecure_clone()],
            true,
        );
    }
    let tb_dat = e.svm.get_account(&tb).unwrap().data;
    let cnt = u64::from_le_bytes(tb_dat[72..80].try_into().unwrap());
    assert_eq!(cnt, 64, "expected 64 active triggers in TriggerBook");

    // 3. Cancel slot 63 -> count becomes 63
    e.send(
        "trig_book_cancel (slot 63)",
        vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), w(&tb)],
        vec![IX_TRIG_BOOK_CANCEL, 63],
        &[&tk_auth.insecure_clone()],
        true,
    );
    let cnt2 = u64::from_le_bytes(e.svm.get_account(&tb).unwrap().data[72..80].try_into().unwrap());
    assert_eq!(cnt2, 63);

    // 4. Permissionless keeper executes slot 0 (Long TP at ORACLE) -> closes taker's 50-lot long!
    e.send(
        "trig_book_exec (keeper closes 50 long)",
        vec![
            AccountMeta::new_readonly(keeper.pubkey(), true),
            w(&tk_user),
            r(&e.market),
            w(&gb),
            w(&tb),
        ],
        vec![IX_TRIG_BOOK_EXEC, 0],
        &[&keeper],
        true,
    );
    let u_dat = e.svm.get_account(&tk_user).unwrap().data;
    let base_after = i64::from_le_bytes(u_dat[128..136].try_into().unwrap());
    assert_eq!(base_after, 0, "TriggerBook TP exec must close 50-lot long to 0");
    println!("PASS: TriggerBook 64-slot capacity + cancel + permissionless GridBook exec verified!");
}

#[test]
fn v32_oracle_hub_and_dynamic_user_expand_64_pos() {
    let mut e = Env::new();
    e.oracle_update("ora_init", 1000_00000000, None);
    let (u_auth, u_pk) = e.user(5_000_000_000);
    // Fund u_pk with extra lamports for rent exemption after realloc to 7,320 B
    let mut acc = e.svm.get_account(&u_pk).unwrap();
    acc.lamports += 100_000_000;
    e.svm.set_account(u_pk, acc).unwrap();

    // 1. Dynamically expand single User account from 16 -> 64 unified cross-margin positions (no subaccounts!)
    e.send(
        "user_expand_pos (16 -> 64 unified positions)",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk)],
        vec![IX_USER_EXPAND_POS, 48],
        &[&u_auth.insecure_clone()],
        true,
    );
    let u_acc = e.svm.get_account(&u_pk).unwrap();
    assert!(u_acc.data.len() >= 7320, "expanded user len={} < 7320", u_acc.data.len());
    println!("PASS: User dynamically resized 2,048 B -> {} B (64 unified cross-margin slots)!", u_acc.data.len());

    // 2. Init single-account OracleHub (128 markets in 8,248 B)
    let hub = Address::new_unique();
    e.prog_acct(hub, ORACLE_HUB_SIZE);
    e.send(
        "hub_init (128 markets / 8.2KB)",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)],
        vec![IX_HUB_INIT],
        &[&e.admin.insecure_clone()],
        true,
    );

    // 3. Batch-upsert 16 markets in ONE single transaction
    let mut batch = vec![IX_HUB_UPSERT_BATCH, 16];
    for i in 0..16u8 {
        batch.push(i);
        let mk = if i == 0 { e.market.to_bytes() } else { [i + 10; 32] };
        batch.extend_from_slice(&mk);
        batch.extend_from_slice(&ORACLE.to_le_bytes()); // mark_px
        batch.extend_from_slice(&ORACLE.to_le_bytes()); // oracle_px
        batch.extend_from_slice(&1000u16.to_le_bytes()); // imr_bps
        batch.extend_from_slice(&500u16.to_le_bytes());  // mmr_bps
    }
    e.send(
        "hub_upsert_batch (16 markets in 1 TX)",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)],
        batch,
        &[&e.admin.insecure_clone()],
        true,
    );
    let h_dat = e.svm.get_account(&hub).unwrap().data;
    let n_ent = u64::from_le_bytes(h_dat[40..48].try_into().unwrap());
    assert_eq!(n_ent, 16, "expected 16 active markets in OracleHub");

    // 4. Verify single-account cross-margin check reading ONLY [user, hub]
    let mut chk = vec![IX_HUB_CHECK_MARGIN, 0];
    chk.extend_from_slice(&100u64.to_le_bytes()); // max_age_slots = 100
    e.send(
        "hub_check_margin (constant 1 oracle acct)",
        vec![r(&u_pk), r(&hub)],
        chk,
        &[],
        true,
    );
    println!("PASS: OracleHub 16-market batch upsert + 1-account portfolio margin check verified!");
}

#[test]
fn v32_grid_book_worst_price_eviction() {
    let mut e = Env::new();
    e.oracle_update("ora_init", 1000_00000000, None);
    let (mm_auth, mm_user) = e.user(5_000_000_000);
    let (u_auth, u_pk) = e.user(5_000_000_000);

    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send("gb_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)], d_init, &[&e.admin.insecure_clone()], true);
    e.send("gb_reg_mm", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), r(&mm_auth.pubkey()), r(&mm_user)], vec![IX_GRID_REGISTER_MM, 0], &[&e.admin.insecure_clone()], true);

    // Fill all 384 general limit slots (128..512) with lowball bids (ORACLE - 400 .. ORACLE - 17)
    for i in 0..384u64 {
        let px = ORACLE - 400 + i;
        let mut d = vec![IX_GRID_PLACE, 0];
        d.extend_from_slice(&px.to_le_bytes());
        d.extend_from_slice(&5u64.to_le_bytes());
        e.send(
            "place_fill",
            vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb)],
            d,
            &[&u_auth.insecure_clone()],
            true,
        );
    }

    // Now pool is 100% full (384/384). Submit a BETTER bid at ORACLE - 5 -> MUST evict worst bid (ORACLE - 400)!
    let mut d_good = vec![IX_GRID_PLACE, 0];
    d_good.extend_from_slice(&(ORACLE - 5).to_le_bytes());
    d_good.extend_from_slice(&25u64.to_le_bytes());
    e.send(
        "grid_place_WITH_EVICTION (better bid evicts worst)",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb)],
        d_good,
        &[&u_auth.insecure_clone()],
        true,
    );

    // Verify a WORSE bid at ORACLE - 450 is cleanly rejected (ShardFull)!
    let mut d_spam = vec![IX_GRID_PLACE, 0];
    d_spam.extend_from_slice(&(ORACLE - 450).to_le_bytes());
    d_spam.extend_from_slice(&1u64.to_le_bytes());
    e.send(
        "grid_place_SPAM_REJECTED (worse than worst)",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb)],
        d_spam,
        &[&u_auth.insecure_clone()],
        false,
    );
    println!("PASS: GridBook Phoenix-style Worst-Price Eviction & spam rejection verified!");
}

#[test]
fn v321_64_pos_grid_take_and_trigger_exec() {
    let mut e = Env::new();
    e.oracle_update("ora_init", 1000_00000000, None);
    let (mm_auth, mm_user) = e.user(5_000_000_000);
    let (u_auth, u_pk) = e.user(5_000_000_000);

    // 1. Setup GridBook + MM bid/ask quotes around ORACLE (100_000 ticks)
    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send("gb_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)], d_init, &[&e.admin.insecure_clone()], true);
    e.send("gb_reg_mm", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), r(&mm_auth.pubkey()), r(&mm_user)], vec![IX_GRID_REGISTER_MM, 0], &[&e.admin.insecure_clone()], true);
    let mut bids = [(0u8, 0u32); 8];
    let mut asks = [(0u8, 0u32); 8];
    bids[0] = (1, 200); // ORACLE - 1
    asks[0] = (1, 200); // ORACLE + 1
    e.send("mm_quote", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 0, &bids, &asks), &[&mm_auth.insecure_clone()], true);

    // 2. Expand User to 64 unified positions (2,048 B -> 7,320 B)
    e.svm.airdrop(&u_pk, 200_000_000).unwrap();
    e.send("user_expand_pos_64", vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk)], vec![IX_USER_EXPAND_POS, 48], &[&u_auth.insecure_clone()], true);

    // 3. Populate all 16 base slots (u.pos[0..16]) with 16 distinct synthetic positions & register all 17 markets in OracleHub
    let hub = Address::new_unique();
    e.prog_acct(hub, ORACLE_HUB_SIZE);
    e.send("hub_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)], vec![IX_HUB_INIT], &[&e.admin.insecure_clone()], true);
    let mut batch1 = vec![IX_HUB_UPSERT_BATCH, 16];
    let mut u_acc = e.svm.get_account(&u_pk).unwrap();
    for i in 0..16usize {
        let mk = [(i as u8) + 42; 32];
        let off = 96 + i * 96;
        u_acc.data[off..off + 32].copy_from_slice(&mk);
        u_acc.data[off + 32..off + 40].copy_from_slice(&10i64.to_le_bytes());
        u_acc.data[off + 72..off + 80].copy_from_slice(&(10 * ORACLE as i64).to_le_bytes());
        batch1.push(i as u8);
        batch1.extend_from_slice(&mk);
        batch1.extend_from_slice(&ORACLE.to_le_bytes());
        batch1.extend_from_slice(&ORACLE.to_le_bytes());
        batch1.extend_from_slice(&1000u16.to_le_bytes());
        batch1.extend_from_slice(&500u16.to_le_bytes());
    }
    e.svm.set_account(u_pk, u_acc).unwrap();
    e.send("hub_upsert_16", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)], batch1, &[&e.admin.insecure_clone()], true);
    let mut batch2 = vec![IX_HUB_UPSERT_BATCH, 1, 16];
    batch2.extend_from_slice(&e.market.to_bytes());
    batch2.extend_from_slice(&ORACLE.to_le_bytes());
    batch2.extend_from_slice(&ORACLE.to_le_bytes());
    batch2.extend_from_slice(&1000u16.to_le_bytes());
    batch2.extend_from_slice(&500u16.to_le_bytes());
    e.send("hub_upsert_17th", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)], batch2, &[&e.admin.insecure_clone()], true);

    // 4. Open 17th position (+50 lots) via IX_GRID_TAKE passing ONLY 5 accounts (with single OracleHub!)
    let mut take_d = vec![IX_GRID_TAKE, 0, 0];
    take_d.extend_from_slice(&(ORACLE + 50).to_le_bytes());
    take_d.extend_from_slice(&50u64.to_le_bytes());
    e.send(
        "grid_take_17TH_POS_WITH_ORACLE_HUB (5 accts total!)",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb), r(&hub)],
        take_d,
        &[&u_auth.insecure_clone()],
        true,
    );
    let u_after = e.svm.get_account(&u_pk).unwrap().data;
    assert_eq!(&u_after[2712..2744], &e.market.to_bytes(), "17th market should be in UserPosExt[0]");
    let ext0_base = i64::from_le_bytes(u_after[2712 + 32..2712 + 40].try_into().unwrap());
    assert_eq!(ext0_base, 50, "expected +50 long in UserPosExt[0]");

    // 5. Set TP trigger in TriggerBook & execute permissionlessly to close 17th position!
    let tb = Address::new_unique();
    e.prog_acct(tb, TRIG_BOOK_SIZE);
    e.send("tb_init", vec![AccountMeta::new_readonly(u_auth.pubkey(), true), r(&u_pk), w(&tb)], vec![IX_TRIG_BOOK_INIT], &[&u_auth.insecure_clone()], true);
    e.send("tb_set_17th_tp", vec![AccountMeta::new_readonly(u_auth.pubkey(), true), r(&u_pk), r(&e.market), w(&tb)], pack_trig_set(1, 1, 1, ORACLE, 0, u64::MAX, 99), &[&u_auth.insecure_clone()], true);

    let keeper = Keypair::new();
    e.svm.airdrop(&keeper.pubkey(), 1_000_000_000).unwrap();
    e.send(
        "trig_book_exec_CLOSE_17TH_POS (permissionless)",
        vec![AccountMeta::new_readonly(keeper.pubkey(), true), w(&u_pk), r(&e.market), w(&gb), w(&tb)],
        vec![IX_TRIG_BOOK_EXEC, 0],
        &[&keeper],
        true,
    );
    let u_closed = e.svm.get_account(&u_pk).unwrap().data;
    assert_eq!(&u_closed[2712..2744], &[0u8; 32], "17th position should be closed & GCed from UserPosExt[0]");
    println!("PASS: 17th unified position traded with 1 OracleHub + closed by TriggerBook!");
}

#[test]
fn sec_p0_reject_spoofed_hub_iso_margin_and_cum_place() {
    let mut e = Env::new();
    e.oracle_update("ora_init", 1000_00000000, None);
    let (mm_auth, mm_user) = e.user(5_000_000_000);
    let (u_auth, u_pk) = e.user(500_000); // $0.50 (500k units -> 50 lots @ 100k = 5M notional -> 10% IMR = 500k)
    let (attacker, _) = e.user(1_000_000);

    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send("gb_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)], d_init, &[&e.admin.insecure_clone()], true);
    e.send("gb_reg_mm", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), r(&mm_auth.pubkey()), r(&mm_user)], vec![IX_GRID_REGISTER_MM, 0], &[&e.admin.insecure_clone()], true);
    let mut bids = [(0u8, 0u32); 8];
    let mut asks = [(0u8, 0u32); 8];
    bids[0] = (1, 500);
    asks[0] = (1, 500);
    e.send("mm_quote", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 0, &bids, &asks), &[&mm_auth.insecure_clone()], true);

    // 1. P0 Spoofed OracleHub MUST be rejected by IX_GRID_TAKE!
    let fake_hub = Address::new_unique();
    e.prog_acct(fake_hub, ORACLE_HUB_SIZE);
    e.send("fake_hub_init", vec![AccountMeta::new_readonly(attacker.pubkey(), true), w(&fake_hub)], vec![IX_HUB_INIT], &[&attacker.insecure_clone()], true);
    let mut fb = vec![IX_HUB_UPSERT_BATCH, 1, 0];
    fb.extend_from_slice(&e.market.to_bytes());
    fb.extend_from_slice(&(ORACLE * 10).to_le_bytes());
    fb.extend_from_slice(&(ORACLE * 10).to_le_bytes());
    fb.extend_from_slice(&500u16.to_le_bytes());
    fb.extend_from_slice(&250u16.to_le_bytes());
    e.send("fake_hub_upsert", vec![AccountMeta::new_readonly(attacker.pubkey(), true), w(&fake_hub)], fb, &[&attacker.insecure_clone()], true);

    let mut take_d = vec![IX_GRID_TAKE, 0, 0];
    take_d.extend_from_slice(&(ORACLE + 50).to_le_bytes());
    take_d.extend_from_slice(&10u64.to_le_bytes());
    e.send(
        "SPOOFED_ORACLE_HUB_REJECTED",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb), r(&fake_hub)],
        take_d.clone(),
        &[&u_auth.insecure_clone()],
        false,
    );

    // 2. P1 Cumulative resting order margin check in IX_GRID_PLACE:
    // u has 500k collateral -> 40 lots @ 99_990 -> IMR ~400k (PASS), 2nd 40-lot order -> cum IMR ~800k > 500k (MUST FAIL!)
    let mut gp = vec![IX_GRID_PLACE, 0];
    gp.extend_from_slice(&(ORACLE - 10).to_le_bytes());
    gp.extend_from_slice(&40u64.to_le_bytes());
    e.send("grid_place_within_margin", vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb)], gp.clone(), &[&u_auth.insecure_clone()], true);
    e.send("grid_place_OVER_CUM_MARGIN_REJECTED", vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb)], gp, &[&u_auth.insecure_clone()], false);

    // 3. P0 Isolated margin POS_ISO with 0 iso_margin MUST fail IX_GRID_TAKE even with cross cash!
    let (iso_auth, iso_pk) = e.user(5_000_000_000);
    let mut iso_acc = e.svm.get_account(&iso_pk).unwrap();
    // Set pos[0] = market with POS_ISO flag (1) and iso_margin = 0
    iso_acc.data[96..128].copy_from_slice(&e.market.to_bytes());
    iso_acc.data[96 + 88..96 + 96].copy_from_slice(&1u64.to_le_bytes()); // flags = POS_ISO
    e.svm.set_account(iso_pk, iso_acc).unwrap();
    e.send(
        "POS_ISO_ZERO_MARGIN_REJECTED",
        vec![AccountMeta::new_readonly(iso_auth.pubkey(), true), w(&iso_pk), r(&e.market), w(&gb)],
        take_d,
        &[&iso_auth.insecure_clone()],
        false,
    );
    println!("PASS: Spoofed OracleHub, Cumulative grid_place over-leverage, and POS_ISO bypass ALL REJECTED!");
}
#[test]
fn grid_liquidate_partial_cancel_trigbook_and_64pos_adl() {
    let mut e = Env::new();
    e.oracle_update("ora_init", 1000_00000000, None);

    // 1. Setup GridBook + MM (slot 0) expanded to 64 unified positions
    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send("gb_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)], d_init, &[&e.admin.insecure_clone()], true);

    let (mm_auth, mm_pk) = e.user(500_000_000_000);
    // Expand MM account to 64 unified positions (16 + 48)
    let target_len = 2048 + 16 + 48 * 96;
    e.svm.airdrop(&mm_pk, 100_000_000).unwrap();
    let mut exp_d = vec![IX_USER_EXPAND_POS];
    exp_d.extend_from_slice(&48u16.to_le_bytes());
    e.send("mm_expand_64", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), w(&mm_pk)], exp_d, &[&mm_auth.insecure_clone()], true);
    assert!(e.data(&mm_pk).len() >= target_len);

    e.send(
        "reg_mm",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), r(&mm_auth.pubkey()), r(&mm_pk)],
        vec![IX_GRID_REGISTER_MM, 0],
        &[&e.admin.insecure_clone()],
        true,
    );
    let bids = [(1, 200), (2, 200), (3, 200), (4, 200), (5, 200), (6, 200), (7, 200), (8, 200)];
    let asks = [(1, 200), (2, 200), (3, 200), (4, 200), (5, 200), (6, 200), (7, 200), (8, 200)];
    e.send(
        "mm_quote",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, 0, &bids, &asks),
        &[&mm_auth.insecure_clone()],
        true,
    );

    // 2. Setup OracleHub (admin authority)
    let hub = Address::new_unique();
    e.prog_acct(hub, ORACLE_HUB_SIZE);
    e.send("hub_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)], vec![IX_HUB_INIT], &[&e.admin.insecure_clone()], true);
    let upsert_hub = |e: &mut Env, slot_idx: u8, mkt: Address, px: u64| {
        let mut hb = vec![IX_HUB_UPSERT_BATCH, 1, slot_idx];
        hb.extend_from_slice(mkt.as_ref());
        hb.extend_from_slice(&px.to_le_bytes());
        hb.extend_from_slice(&px.to_le_bytes());
        hb.extend_from_slice(&1000u16.to_le_bytes());
        hb.extend_from_slice(&500u16.to_le_bytes());
        e.send("hub_upsert", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)], hb, &[&e.admin.insecure_clone()], true);
    };
    let mkt_pk = e.market; upsert_hub(&mut e, 0, mkt_pk, ORACLE);

    // 3. Target user opens Long 10 lots @ ~100_001 with 140_000 collateral + places resting bid + TriggerBook SL
    let (t_auth, t_pk) = e.user(140_000);
    let mut take_d = vec![IX_GRID_TAKE, 0, 0];
    take_d.extend_from_slice(&(ORACLE + 50).to_le_bytes());
    take_d.extend_from_slice(&10u64.to_le_bytes());
    e.send("target_open_long", vec![AccountMeta::new_readonly(t_auth.pubkey(), true), w(&t_pk), r(&e.market), w(&gb)], take_d, &[&t_auth.insecure_clone()], true);

    let mut gp = vec![IX_GRID_PLACE, 0];
    gp.extend_from_slice(&(ORACLE - 100).to_le_bytes());
    gp.extend_from_slice(&1u64.to_le_bytes());
    e.send("target_resting_bid", vec![AccountMeta::new_readonly(t_auth.pubkey(), true), w(&t_pk), r(&e.market), w(&gb)], gp, &[&t_auth.insecure_clone()], true);

    let tb = Address::new_unique();
    e.prog_acct(tb, TRIG_BOOK_SIZE);
    e.send("tb_init", vec![AccountMeta::new_readonly(t_auth.pubkey(), true), r(&t_pk), w(&tb)], vec![IX_TRIG_BOOK_INIT], &[&t_auth.insecure_clone()], true);
    e.send(
        "tb_set_sl",
        vec![AccountMeta::new_readonly(t_auth.pubkey(), true), r(&t_pk), r(&e.market), w(&tb)],
        pack_trig_set(0, 1, 1, ORACLE - 5000, 0, 10, 1),
        &[&t_auth.insecure_clone()],
        true,
    );

    let (_k_auth, k_pk) = e.user(10_000);

    // 4. Solvent user MUST be rejected by IX_GRID_LIQUIDATE
    let mut liq_d = vec![IX_GRID_LIQUIDATE];
    liq_d.extend_from_slice(&100u64.to_le_bytes());
    e.send(
        "SOLVENT_LIQ_REJECTED",
        vec![w(&t_pk), r(&e.market), w(&gb), w(&e.ins), r(&hub), w(&k_pk), w(&tb)],
        liq_d.clone(),
        &[],
        false,
    );

    // 5. Drop price 100_000 -> 90_000 (-10%): target loses 100k -> eq ~40k < MMR 45k -> partial liquidation!
    // Update Market oracle directly via 2-step jump (or oracle_update) + requote MM at 90_000
    e.set_time(e.slot + 2);
    e.oracle_update("ora_950", 950_00000000, None);
    e.set_time(e.slot + 2);
    e.oracle_update("ora_900", 900_00000000, None);
    let mkt_pk = e.market; upsert_hub(&mut e, 0, mkt_pk, 90_000);
    e.send(
        "mm_requote_90k",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, -10_000, &bids, &asks),
        &[&mm_auth.insecure_clone()],
        true,
    );

    let k_cash_before = e.user_state(&k_pk).cash;
    let ins_bal_before = e.ins_bal();
    e.send(
        "GRID_LIQUIDATE_PARTIAL_OK",
        vec![w(&t_pk), r(&e.market), w(&gb), w(&e.ins), r(&hub), w(&k_pk), w(&tb)],
        liq_d.clone(),
        &[],
        true,
    );
    let t_base_after_partial = e.user_state(&t_pk).pos[0].base;
    let k_cash_after = e.user_state(&k_pk).cash;
    let ins_bal_after = e.ins_bal();
    assert!(t_base_after_partial < 10 && t_base_after_partial > 0, "expected partial liq, got base={t_base_after_partial}");
    assert!(k_cash_after > k_cash_before, "keeper must receive LIQ_KEEPER_SHARE_BPS reward");
    assert!(ins_bal_after > ins_bal_before, "insurance must receive liquidation penalty fee");

    // Verify target's resting limit bid was automatically cancelled!
    let gb_raw = e.data(&gb);
    let orders_off = gb_raw.len() - 512 * 64;
    for slot_i in 128..512 {
        let o = orders_off + slot_i * 64;
        let active = u32::from_le_bytes(gb_raw[o + 60..o + 64].try_into().unwrap());
        assert!(!(active != 0 && gb_raw[o..o + 32] == *t_pk.as_ref()), "zombie resting order found after grid_liquidate!");
    }

    // 6. Drop price to 78_000, clear MM quotes -> empty book -> IX_GRID_LIQUIDATE marks POS_FLAG_ADL_ELIGIBLE!
    for p_step in [860_00000000i64, 820_00000000, 780_00000000] {
        e.set_time(e.slot + 2);
        e.oracle_update("ora_down", p_step, None);
    }
    let mkt_pk = e.market; upsert_hub(&mut e, 0, mkt_pk, 78_000);
    let empty8 = [(1, 0); 8];
    e.send(
        "mm_clear_book",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, 0, &empty8, &empty8),
        &[&mm_auth.insecure_clone()],
        true,
    );
    e.send(
        "GRID_LIQUIDATE_EMPTY_MARKS_ADL",
        vec![w(&t_pk), r(&e.market), w(&gb), w(&e.ins), r(&hub)],
        liq_d.clone(),
        &[],
        true,
    );

    // 7. Fill MM's first 16 pos slots with dummy active markets so e.market lands in UserPosExt slot 16 (>= 16)!
    {
        let mut mm_acc = e.svm.get_account(&mm_pk).unwrap();
        for i in 0..16usize {
            let dm = Address::new_unique();
            upsert_hub(&mut e, (i + 1) as u8, dm, 100_000);
            let off = 96 + i * 96;
            mm_acc.data[off..off + 32].copy_from_slice(dm.as_ref());
            mm_acc.data[off + 32..off + 40].copy_from_slice(&1i64.to_le_bytes());
            mm_acc.data[off + 40..off + 48].copy_from_slice(&100_000i64.to_le_bytes());
        }
        e.svm.set_account(mm_pk, mm_acc).unwrap();
    }
    // Claim MM winning short into UserPosExt slot 16!
    e.send("mm_claim_into_ext", vec![w(&mm_pk), r(&e.market), w(&gb), r(&hub)], vec![IX_GRID_CLAIM, 0], &[], true);

    // 8. Run IX_ADL_RANK + IX_ADL against MM counterparty in UserPosExt slot 16 using ONLY 1 OracleHub!
    e.send("ADL_RANK_64POS_EXT_OK", vec![r(&e.market), w(&e.rank), w(&mm_pk), r(&hub)], vec![IX_ADL_RANK], &[], true);
    e.send(
        "ADL_EXEC_64POS_EXT_OK",
        vec![w(&t_pk), w(&e.market), w(&e.ins), w(&e.rank), w(&mm_pk), r(&hub)],
        vec![IX_ADL],
        &[],
        true,
    );
    assert_eq!(e.user_state(&t_pk).pos[0].base, 0, "bankrupt target MUST be fully deleveraged via 64-pos ADL!");

    // 9. Verify 64-pos Liquidator (mm_pk holding 16+ positions) can execute IX_LIQUIDATE via OracleHub!
    e.send(
        "mm_requote_78k",
        vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, (e.market_state().oracle_px as i64 - 90_000) as i16, &bids, &asks),
        &[&mm_auth.insecure_clone()],
        true,
    );
    let (t2_auth, t2_pk) = e.user(100_000);
    let mut tk2 = vec![IX_GRID_TAKE, 0, 0];
    let px_now = e.market_state().oracle_px; tk2.extend_from_slice(&(px_now + 200).to_le_bytes());
    tk2.extend_from_slice(&10u64.to_le_bytes());
    e.send("t2_open", vec![AccountMeta::new_readonly(t2_auth.pubkey(), true), w(&t2_pk), r(&e.market), w(&gb)], tk2, &[&t2_auth.insecure_clone()], true);

    for p_step in [740_00000000i64, 700_00000000] {
        e.set_time(e.slot + 2);
        e.oracle_update("ora_70k", p_step, None);
    }
    let mkt_pk = e.market; upsert_hub(&mut e, 0, mkt_pk, 70_000);
    let mut lq_d = vec![IX_LIQUIDATE];
    lq_d.extend_from_slice(&10u64.to_le_bytes());
    e.send(
        "LIQUIDATE_64POS_LIQUIDATOR_OK",
        vec![
            AccountMeta::new_readonly(mm_auth.pubkey(), true),
            w(&mm_pk),
            w(&t2_pk),
            r(&e.market),
            w(&e.ins),
            r(&hub),
        ],
        lq_d,
        &[&mm_auth.insecure_clone()],
        true,
    );
    assert!(e.user_state(&t2_pk).pos[0].base < 10, "64-pos liquidator must reduce underwater target");
}
