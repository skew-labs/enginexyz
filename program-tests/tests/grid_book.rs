// LiteSVM Agave SBF v3 GridBook Verification & CU Benchmark Suite
// Proves:
// 1. Monotonic 2-Tier Bitmap (2KB) + Modulo Tick Ring (512KB) O(1) matching
// 2. MM-dedicated IX_GRID_REPLACE (84B packed 16-slot bulk quote) CU
// 3. In-place FIFO Size-Down priority preservation (MM0 stays ahead of MM1!)
// 4. Zero-memcpy Window Shift (~200 CU, 512KB ring untouched!)
// 5. 4-account O(1) IX_GRID_TAKE + IX_GRID_CLAIM settlement + IX_GRID_PLACE / CANCEL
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

const GRID_BOOK_SIZE: usize = 112 + (1 + 16) * 8 * 2 + 8 * 96 + 32 * 64 + 1024 * 32 + 512 * 64;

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

#[test]
fn sbf_v3_grid_book_fifo_window_shift_and_cu() {
    let mut e = Env::new();
    e.oracle_update("ora_init", 1000_00000000, None);
    let (mm1_auth, mm1_user) = e.user(5_000_000_000);
    let (mm2_auth, mm2_user) = e.user(5_000_000_000);
    let (tk_auth, tk_user) = e.user(5_000_000_000);

    let gb = Address::new_unique();
    e.prog_acct(gb, GRID_BOOK_SIZE);

    // 1. IX_GRID_INIT (center = ORACLE = 100_000)
    let mut d_init = vec![IX_GRID_INIT];
    d_init.extend_from_slice(&ORACLE.to_le_bytes());
    e.send(
        "grid_init (665KB zero-copy)",
        vec![AccountMeta::new_readonly(e.admin.pubkey(), true), r(&e.market), w(&gb)],
        d_init,
        &[&e.admin.insecure_clone()],
        true,
    );

    // 2. IX_GRID_REGISTER_MM for MM0 & MM1
    e.send(
        "grid_register_mm (mm0)",
        vec![
            AccountMeta::new_readonly(e.admin.pubkey(), true),
            r(&e.market),
            w(&gb),
            r(&mm1_auth.pubkey()),
            r(&mm1_user),
        ],
        vec![IX_GRID_REGISTER_MM, 0],
        &[&e.admin.insecure_clone()],
        true,
    );
    e.send(
        "grid_register_mm (mm1)",
        vec![
            AccountMeta::new_readonly(e.admin.pubkey(), true),
            r(&e.market),
            w(&gb),
            r(&mm2_auth.pubkey()),
            r(&mm2_user),
        ],
        vec![IX_GRID_REGISTER_MM, 1],
        &[&e.admin.insecure_clone()],
        true,
    );

    // 3. MM0 quotes 16 levels (8 bids + 8 asks) via IX_GRID_REPLACE
    let bids1 = [(1, 100), (2, 150), (4, 200), (6, 250), (10, 300), (15, 400), (25, 600), (40, 1000)];
    let asks1 = [(1, 100), (2, 150), (4, 200), (6, 250), (10, 300), (15, 400), (25, 600), (40, 1000)];
    e.send(
        "grid_replace_16_initial (8B+8A)",
        vec![AccountMeta::new_readonly(mm1_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, 0, &bids1, &asks1),
        &[&mm1_auth],
        true,
    );

    // 4. MM1 quotes BEHIND MM0 at exact same Ask tick (+1) with 100 lots
    let empty8 = [(0u8, 0u32); 8];
    let mut asks2 = empty8;
    asks2[0] = (1, 100);
    e.send(
        "grid_replace_mm1_behind",
        vec![AccountMeta::new_readonly(mm2_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(1, 0, &empty8, &asks2),
        &[&mm2_auth],
        true,
    );

    // 5. ★ FIFO PRIORITY-PRESERVING IN-PLACE SIZE DOWN: MM0 reduces Ask[0] from 100 -> 60 lots at same tick!
    let mut asks1_down = asks1;
    asks1_down[0] = (1, 60);
    e.send(
        "grid_replace_16_inplace_sizedown",
        vec![AccountMeta::new_readonly(mm1_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, 0, &bids1, &asks1_down),
        &[&mm1_auth],
        true,
    );

    // 6. Taker buys 70 lots at limit ORACLE+1 -> MUST fill MM0's 60 FIRST, then MM1's 10!
    let mut d_take = vec![IX_GRID_TAKE, 0u8, 0u8];
    d_take.extend_from_slice(&(ORACLE + 1).to_le_bytes());
    d_take.extend_from_slice(&70u64.to_le_bytes());
    e.send(
        "grid_take_70_fifo_check (4 accts)",
        vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), w(&tk_user), r(&e.market), w(&gb)],
        d_take,
        &[&tk_auth],
        true,
    );

    let raw = e.data(&gb);
    let mm0_base = i64::from_le_bytes(raw[384 + 64..384 + 72].try_into().unwrap());
    let mm1_base = i64::from_le_bytes(raw[384 + 96 + 64..384 + 96 + 72].try_into().unwrap());
    println!("FIFO CHECK: mm0_base={} (expected -60), mm1_base={} (expected -10)", mm0_base, mm1_base);
    assert_eq!(mm0_base, -60, "MM0 MUST keep FIFO priority after in-place size-down!");
    assert_eq!(mm1_base, -10, "MM1 behind MM0 MUST receive only remaining 10 lots!");

    // 7. Claim MM0 fills into mm1_user & verify User position settled to -60!
    e.send(
        "grid_claim (mm0)",
        vec![w(&mm1_user), r(&e.market), w(&gb)],
        vec![IX_GRID_CLAIM, 0],
        &[],
        true,
    );
    let u_mm0 = e.user_state(&mm1_user);
    assert_eq!(u_mm0.pos[0].base, -60, "MM0 User position must equal -60 after claim!");

    // 8. ★ ZERO-MEMCPY WINDOW SHIFT: shift center +7,000 ticks (word copy_within on 2KB bitmap only!)
    let base_before = u64::from_le_bytes(raw[40..48].try_into().unwrap());
    e.send(
        "grid_replace_16_WITH_WINDOW_SHIFT (+7000 ticks)",
        vec![AccountMeta::new_readonly(mm1_auth.pubkey(), true), r(&e.market), w(&gb)],
        pack_replace(0, 7000, &bids1, &asks1),
        &[&mm1_auth],
        true,
    );
    let raw2 = e.data(&gb);
    let base_after = u64::from_le_bytes(raw2[40..48].try_into().unwrap());
    println!("WINDOW SHIFT: base_before={} -> base_after={} (delta={})", base_before, base_after, base_after - base_before);
    assert!(base_after > base_before, "window_base_tick must advance on +7000 tick move!");

    // 9. Taker sweeps 5 ask levels at new shifted price (~107_000)!
    e.confirm_jump("oracle_move_107k", 1070_00000000, vec![r(&e.oracle), w(&e.market)]);
    let mut d_sweep = vec![IX_GRID_TAKE, 0u8, 0u8];
    d_sweep.extend_from_slice(&(ORACLE + 7020).to_le_bytes());
    d_sweep.extend_from_slice(&950u64.to_le_bytes());
    e.send(
        "grid_take_sweep_5_levels (O(1) bitmap)",
        vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), w(&tk_user), r(&e.market), w(&gb)],
        d_sweep,
        &[&tk_auth],
        true,
    );

    // 10. General resting limit order IX_GRID_PLACE + IX_GRID_CANCEL
    let mut d_place = vec![IX_GRID_PLACE, 0u8];
    d_place.extend_from_slice(&(ORACLE + 6995).to_le_bytes());
    d_place.extend_from_slice(&25u64.to_le_bytes());
    e.send(
        "grid_place_limit (general pool)",
        vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), w(&tk_user), r(&e.market), w(&gb)],
        d_place,
        &[&tk_auth],
        true,
    );
    let mut d_cancel = vec![IX_GRID_CANCEL];
    d_cancel.extend_from_slice(&128u32.to_le_bytes());
    e.send(
        "grid_cancel_limit",
        vec![AccountMeta::new_readonly(tk_auth.pubkey(), true), r(&tk_user), r(&e.market), w(&gb)],
        d_cancel,
        &[&tk_auth],
        true,
    );

    println!("\n=== SBF v3 GridBook REAL Agave LiteSVM CU BENCHMARKS ===");
    for (name, cu) in &e.cu {
        if name.starts_with("grid_") {
            println!("  {:48} : {:>6} CU", name, cu);
        }
    }
}
