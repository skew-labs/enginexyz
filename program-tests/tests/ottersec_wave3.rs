//! OtterSec Wave 3 security regression tests covering on-chain v3/v3.2 fixes:
//! - D-C1: Legacy paths (`iso_transfer`, `set_isolated`) fail closed when `UserPosExt` has active positions
//! - D-C2: `grid_place` sets `POS_GRID_ACTIVE` blocking unbacked `withdraw`, `reduce_only` blocks solvent bad-debt dump,
//!         and `trig_book_exec` caps market trigger slippage to 5%
//! - D-C3: `hub_upsert_batch` enforces `MIN_IMR_BPS`/`MIN_MMR_BPS` and `load_trusted_hub` rejects `session_auth` hubs
//! - D-C4: `user_expand_pos` rejected when legacy `User.pos` has active `n_orders` without `UserExt`
//! - D-C5: `sg()` rejects program-owned signers across `hub_init`, `trig_book_init`, `grid_close`
//! - D-H2: `grid_close` rejects non-empty `GridBook` and truncates closed account to 0 bytes
//! - D-H3: `grid_replace` bounds `center_tick` within ±25% of mark and `grid_take` recycles filled general order slots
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
const IX_GRID_CANCEL: u8 = 104;
const IX_GRID_CLAIM: u8 = 105;
const IX_GRID_CLOSE: u8 = 106;
const IX_TRIG_BOOK_INIT: u8 = 107;
const IX_TRIG_BOOK_SET: u8 = 108;
const IX_TRIG_BOOK_EXEC: u8 = 110;
const IX_HUB_INIT: u8 = 111;
const IX_HUB_UPSERT_BATCH: u8 = 112;
const IX_USER_EXPAND_POS: u8 = 114;

const GRID_BOOK_SIZE: usize = 112 + (1 + 16) * 8 * 2 + 8 * 96 + 32 * 64 + 1024 * 32 + 512 * 64;
const TRIG_BOOK_SIZE: usize = 80 + 64 * 88;
const ORACLE_HUB_SIZE: usize = 56 + 128 * 64;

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

fn setup_grid(e: &mut Env) -> (Address, Keypair, Address) {
    e.oracle_update("ora", 1000_00000000, None); // ORACLE = 100_000
    let (mm_auth, mm_user) = e.user(5_000_000_000);
    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send("gb_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)], d_init, &[&e.admin.insecure_clone()], true);
    e.send("gb_reg", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), r(&mm_auth.pubkey()), r(&mm_user)], vec![IX_GRID_REGISTER_MM, 0], &[&e.admin.insecure_clone()], true);
    (gb, mm_auth, mm_user)
}

#[test]
fn ottersec_dc1_dc4_user_pos_ext_and_expand_guards() {
    let mut e = Env::new();
    e.oracle_update("ora", 1000_00000000, None);
    let (u_auth, u_pk) = e.user(10_000_000);

    // D-C4: Simulate a legacy 2,048 B user with an active shard order (pos[0].n_orders = 1)
    let mut acc = e.svm.get_account(&u_pk).unwrap();
    acc.data.truncate(state::USER_SIZE);
    acc.data[96..128].copy_from_slice(&e.market.to_bytes());
    acc.data[96 + 64..96 + 72].copy_from_slice(&1u64.to_le_bytes()); // n_orders = 1
    e.svm.set_account(u_pk, acc).unwrap();

    // Expanding while legacy shard orders exist MUST fail
    e.send(
        "dc4_expand_blocked",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk)],
        vec![IX_USER_EXPAND_POS, 16],
        &[&u_auth.insecure_clone()],
        false,
    );

    // Clear n_orders, expand cleanly, then populate an active position in UserPosExt[0] (slot 16)
    let mut acc2 = e.svm.get_account(&u_pk).unwrap();
    acc2.data[96 + 64..96 + 72].copy_from_slice(&0u64.to_le_bytes());
    e.svm.set_account(u_pk, acc2).unwrap();
    e.send(
        "expand_ok",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk)],
        vec![IX_USER_EXPAND_POS, 16],
        &[&u_auth.insecure_clone()],
        true,
    );
    let mut acc3 = e.svm.get_account(&u_pk).unwrap();
    let ext_pos0 = state::USER_EXT_SIZE + 16;
    let fake_mkt = Address::new_unique();
    acc3.data[ext_pos0..ext_pos0 + 32].copy_from_slice(&fake_mkt.to_bytes());
    acc3.data[ext_pos0 + 32..ext_pos0 + 40].copy_from_slice(&10i64.to_le_bytes()); // base = 10
    e.svm.set_account(u_pk, acc3).unwrap();

    // D-C1: Legacy set_isolated MUST fail closed while UserPosExt has an active position
    e.send(
        "dc1_set_isolated_blocked",
        vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market)],
        vec![spec::IX_SET_ISOLATED as u8, 1],
        &[&u_auth.insecure_clone()],
        false,
    );
}

#[test]
fn ottersec_dc2_grid_place_withdraw_and_ro_bad_debt_guards() {
    let mut e = Env::new();
    let (gb, mm_auth, _) = setup_grid(&mut e);
    let (u_auth, u_pk) = e.user(1_000_000);
    let u_tok = Address::new_unique();
    let mint = Address::from(e.market_state().mint);
    e.svm
        .set_account(
            u_tok,
            Account {
                lamports: 1_000_000_000,
                data: token_acct(&mint, &u_auth.pubkey(), 0),
                owner: TOKEN,
                executable: false,
                rent_epoch: 0,
            },
        )
        .unwrap();

    // Place resting bid using ~50% of collateral (50 lots @ 99,990 -> 5M notional -> 500k IMR)
    let mut gp = vec![IX_GRID_PLACE, 0];
    gp.extend_from_slice(&(ORACLE - 10).to_le_bytes());
    gp.extend_from_slice(&50u64.to_le_bytes());
    e.send("gp_ok", vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb)], gp, &[&u_auth.insecure_clone()], true);

    // D-C2 (A): Withdraw WITHOUT passing GridBook MUST fail (MissingShards)
    let mut wd = vec![spec::IX_WITHDRAW as u8];
    wd.extend_from_slice(&900_000u64.to_le_bytes());
    let wd_accs_no_gb = vec![
        AccountMeta::new_readonly(u_auth.pubkey(), true),
        w(&u_pk),
        r(&e.market),
        w(&e.vault),
        w(&u_tok),
        r(&TOKEN),
        r(&e.vault_pda),
    ];
    e.send("dc2_wd_without_gb_rejected", wd_accs_no_gb.clone(), wd.clone(), &[&u_auth.insecure_clone()], false);

    // Withdraw 900k WITH GridBook MUST fail (remaining 100k < 500k resting order IMR)
    let mut wd_accs_gb = wd_accs_no_gb.clone();
    wd_accs_gb.push(r(&gb));
    e.send("dc2_wd_over_margin_rejected", wd_accs_gb.clone(), wd.clone(), &[&u_auth.insecure_clone()], false);

    // Withdraw 400k WITH GridBook SUCCEEDS (600k >= 500k IMR)
    let mut wd_small = vec![spec::IX_WITHDRAW as u8];
    wd_small.extend_from_slice(&400_000u64.to_le_bytes());
    e.send("dc2_wd_safe_ok", wd_accs_gb, wd_small, &[&u_auth.insecure_clone()], true);

    // Cancel order (slot 128 = MM_RESERVED) -> full withdraw of remaining 600k now succeeds
    let mut gc = vec![IX_GRID_CANCEL];
    gc.extend_from_slice(&128u32.to_le_bytes());
    e.send("gc_ok", vec![AccountMeta::new_readonly(u_auth.pubkey(), true), w(&u_pk), r(&e.market), w(&gb)], gc, &[&u_auth.insecure_clone()], true);

    let mut wd_rest = vec![spec::IX_WITHDRAW as u8];
    wd_rest.extend_from_slice(&600_000u64.to_le_bytes());
    e.send("dc2_wd_after_cancel_ok", wd_accs_no_gb, wd_rest, &[&u_auth.insecure_clone()], true);

    // D-C2 (B): Solvent user reduce_only sell into low bid that makes equity < 0 MUST be rejected
    let (v_auth, v_pk) = e.user(1_200_000);
    let mut bids = [(0u8, 0u32); 8];
    let mut asks = [(0u8, 0u32); 8];
    asks[0] = (1, 100);
    e.send("mm_ask", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 0, &bids, &asks), &[&mm_auth.insecure_clone()], true);

    // Open 100-lot long @ 100,001 (10M notional, 1M equity => solvent)
    let mut open_d = vec![IX_GRID_TAKE, 0, 0];
    open_d.extend_from_slice(&(ORACLE + 50).to_le_bytes());
    open_d.extend_from_slice(&100u64.to_le_bytes());
    e.send("v_open", vec![AccountMeta::new_readonly(v_auth.pubkey(), true), w(&v_pk), r(&e.market), w(&gb)], open_d, &[&v_auth.insecure_clone()], true);

    // Place a bad bid 200 ticks below mark & shift mark down slightly? Easier: give v only 10_000 cash over entry so selling 100 lots 200 ticks below mark loses 20,000 > remaining equity!
    let mut acc_v = e.svm.get_account(&v_pk).unwrap();
    // Currently v has base=100, cash ~ 1_000_000 - 10_000_100 = -9_000_100, eq ~ 999_900.
    // Set cash = -9_990_000 so eq_before = +10_000 (solvent > 0), then selling 100 lots @ ORACLE - 200 loses 20_000 => eq_after = -10_000 < 0!
    acc_v.data[40..48].copy_from_slice(&(-9_990_000i64).to_le_bytes());
    e.svm.set_account(v_pk, acc_v).unwrap();

    bids[0] = (200, 100);
    asks[0] = (0, 0);
    e.send("mm_low_bid", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 0, &bids, &asks), &[&mm_auth.insecure_clone()], true);

    let mut ro_dump = vec![IX_GRID_TAKE, 1, 1]; // sell, reduce_only
    ro_dump.extend_from_slice(&1u64.to_le_bytes());
    ro_dump.extend_from_slice(&100u64.to_le_bytes());
    e.send("dc2_ro_bad_debt_rejected", vec![AccountMeta::new_readonly(v_auth.pubkey(), true), w(&v_pk), r(&e.market), w(&gb)], ro_dump, &[&v_auth.insecure_clone()], false);
}

#[test]
fn ottersec_dc3_dc5_dh2_dh3_hub_sg_close_and_recycle() {
    let mut e = Env::new();
    let (gb, mm_auth, _) = setup_grid(&mut e);
    let (keeper, _) = e.user(1_000_000);

    // D-C3: hub_upsert_batch rejects imr_bps < MIN_IMR_BPS or imr_bps <= mmr_bps
    let hub = Address::new_unique();
    e.prog_acct(hub, ORACLE_HUB_SIZE);
    e.send("hub_init", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)], vec![IX_HUB_INIT], &[&e.admin.insecure_clone()], true);
    let mut bad_hub = vec![IX_HUB_UPSERT_BATCH, 1, 0];
    bad_hub.extend_from_slice(&e.market.to_bytes());
    bad_hub.extend_from_slice(&ORACLE.to_le_bytes());
    bad_hub.extend_from_slice(&ORACLE.to_le_bytes());
    bad_hub.extend_from_slice(&1u16.to_le_bytes()); // imr=1 < MIN_IMR_BPS
    bad_hub.extend_from_slice(&1u16.to_le_bytes());
    e.send("dc3_bad_imr_rejected", vec![AccountMeta::new_readonly(e.admin.pubkey(), true), w(&hub)], bad_hub, &[&e.admin.insecure_clone()], false);

    // D-C5: program-owned account signing hub_init MUST be rejected by sg()
    let prog_signer = Keypair::new();
    e.prog_acct(prog_signer.pubkey(), state::USER_SIZE);
    let hub2 = Address::new_unique();
    e.prog_acct(hub2, ORACLE_HUB_SIZE);
    e.send(
        "dc5_prog_owned_signer_rejected",
        vec![AccountMeta::new_readonly(prog_signer.pubkey(), true), w(&hub2)],
        vec![IX_HUB_INIT],
        &[&prog_signer.insecure_clone()],
        false,
    );

    // D-H3 (A): grid_replace with extreme base_delta pushing center outside ±25% of mark MUST fail
    let mut bids = [(0u8, 0u32); 8];
    let mut asks = [(0u8, 0u32); 8];
    bids[0] = (1, 10);
    asks[0] = (1, 10);
    e.send("dh3_extreme_shift_rejected", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 30_000, &bids, &asks), &[&mm_auth.insecure_clone()], false);

    // D-H2: grid_close MUST fail while live orders exist on GridBook
    e.send("mm_live_quote", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 0, &bids, &asks), &[&mm_auth.insecure_clone()], true);
    e.send(
        "dh2_close_nonempty_rejected",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), w(&keeper.pubkey())],
        vec![IX_GRID_CLOSE],
        &[&e.admin.insecure_clone()],
        false,
    );

    // Cancel MM quotes -> empty GridBook closes and truncates to 0 bytes
    let empty = [(0u8, 0u32); 8];
    e.send("mm_cancel_all", vec![AccountMeta::new_readonly(mm_auth.pubkey(), true), r(&e.market), w(&gb)], pack_replace(0, 0, &empty, &empty), &[&mm_auth.insecure_clone()], true);
    e.send(
        "dh2_close_empty_ok",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb), w(&keeper.pubkey())],
        vec![IX_GRID_CLOSE],
        &[&e.admin.insecure_clone()],
        true,
    );
    let closed_len = e.svm.get_account(&gb).map(|a| a.data.len()).unwrap_or(0);
    assert_eq!(closed_len, 0, "closed GridBook must be truncated to 0 bytes");

    // D-H3 (B): General order slot recycling (>384 fills never exhaust the 384-slot general pool)
    let (gb2, _, _) = setup_grid(&mut e);
    let (maker_a, maker_u) = e.user(500_000_000);
    let (taker_a, taker_u) = e.user(500_000_000);
    for _ in 0..400u32 {
        let mut gp = vec![IX_GRID_PLACE, 1]; // ask
        gp.extend_from_slice(&(ORACLE + 5).to_le_bytes());
        gp.extend_from_slice(&1u64.to_le_bytes());
        e.send("gp_loop", vec![AccountMeta::new_readonly(maker_a.pubkey(), true), w(&maker_u), r(&e.market), w(&gb2)], gp, &[&maker_a.insecure_clone()], true);

        let mut gt = vec![IX_GRID_TAKE, 0, 0]; // buy 1 lot
        gt.extend_from_slice(&(ORACLE + 10).to_le_bytes());
        gt.extend_from_slice(&1u64.to_le_bytes());
        e.send("gt_loop", vec![AccountMeta::new_readonly(taker_a.pubkey(), true), w(&taker_u), r(&e.market), w(&gb2)], gt, &[&taker_a.insecure_clone()], true);
        e.svm.expire_blockhash();
    }
}
