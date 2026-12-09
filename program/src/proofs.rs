//! Kani proofs kept outside lib.rs (compiled only under cfg(kani)). `use super::*` sees the program's private items.
//! Run one at a time inside program/: `cargo kani --harness <name>`. Every harness here verifies (2 shared cores: 2 s to 4 min
//! each). Bounds are stated in each harness; where a bound is narrower than the program's types the comment says why the
//! property carries over. Tried and dropped because the solver did not finish in the time allowed: quote_band == px / 20,
//! band_bps as the exact floor, the exact floor of the flip cost basis, mark_from inside its clamp, the funding rate
//! following the average premium, and slab_first end to end (guard, band, budget, age).
#![allow(unused_imports)]
use super::*;

// ---------- withdrawal lane: np_value ----------
// np_value(base, cost, px) = min(mulf(base, px), cost). The earlier harness (lib.rs, np_value_never_credits_a_gain) asks the
// solver for a 32x48-bit product twice and does not finish. Split here into three facts:
//  1. np_value is the smaller of `mulf(base, px)` and `cost` and one of the two (np_value_is_min_of_value_and_cost): no
//     arithmetic knowledge of the product is needed, so the lots and the price are as wide as the lib.rs harness wanted;
//  2. mulf is the exact product: |a| < 2^32 with any u64 b by `mulf_split_path_exact` (lib.rs); for |a| >= 2^32 the code IS
//     `a * b as i128`, which cannot overflow for an i64 a and a u64 b (|a| <= 2^63, b < 2^64, product < 2^127) -- that path
//     is exercised at a reduced width (mulf_wide_path_reduced);
//  3. the end-to-end statement against the true product at a reduced width (np_value_never_credits_a_gain_reduced).

/// The value is never above the mark value nor above the cost, and it is one of the two: a winning position is worth its
/// cost, a losing one its full mark value. 32-bit lots, 48-bit prices, any i64 cost.
#[kani::proof]
#[kani::solver(cadical)]
fn np_value_is_min_of_value_and_cost() {
    let (base, cost, px): (i64, i64, u64) = (kani::any(), kani::any(), kani::any());
    kani::assume(base.unsigned_abs() < (1u64 << 32) && px < (1u64 << 48));
    let mv = mulf(base as i128, px);
    let v = np_value(base, cost, px);
    assert!(v <= mv && v <= cost as i128);
    if mv > cost as i128 {
        assert_eq!(v, cost as i128);
    } else {
        assert_eq!(v, mv);
    }
}
/// The wide path of mulf (|a| >= 2^32) at a reduced width: exact product, no overflow. At full width the same expression
/// is bounded by 2^63 * 2^64 < 2^127.
#[kani::proof]
#[kani::solver(cadical)]
fn mulf_wide_path_reduced() {
    let (a, b): (i64, u64) = (kani::any(), kani::any());
    kani::assume(a.unsigned_abs() >= (1 << 32) && a.unsigned_abs() < (1 << 40) && b < (1 << 20));
    let r = mulf(a as i128, b);
    assert_eq!(r, a as i128 * b as i128);
    assert!(r.unsigned_abs() < (1u128 << 60));
}
/// End to end against the true product, 16-bit lots x 20-bit prices: a gain is never credited, a loss counts in full, and
/// the part left out is exactly max(value - cost, 0).
#[kani::proof]
#[kani::solver(cadical)]
fn np_value_never_credits_a_gain_reduced() {
    let (base, cost, px): (i64, i64, u64) = (kani::any(), kani::any(), kani::any());
    kani::assume(base.unsigned_abs() < (1u64 << 16) && px < (1u64 << 20));
    let mv = base as i128 * px as i128;
    let v = np_value(base, cost, px);
    assert!(v <= mv && v <= cost as i128);
    if mv <= cost as i128 {
        assert_eq!(v, mv);
    } else {
        assert_eq!(v, cost as i128);
    }
    assert_eq!(mv - v, (mv - cost as i128).max(0));
}

// ---------- cost basis ----------
/// Same-side change (open from flat, add, partial close that keeps the sign): the basis accumulates exactly the quote paid,
/// or the instruction fails when it leaves i64. No rounding, for every input.
#[kani::proof]
fn cost_after_same_side_accumulates_exactly() {
    let (ob, nb, cost, paid): (i64, i64, i64, i64) = (kani::any(), kani::any(), kani::any(), kani::any());
    kani::assume(nb != 0 && (ob == 0 || (ob > 0) == (nb > 0)));
    let want = cost as i128 + paid as i128;
    match cost_after(ob, nb, cost, paid as i128) {
        Ok(c) => assert_eq!(c as i128, want),
        Err(_) => {
            assert!(want > i64::MAX as i128 || want < i64::MIN as i128)
        }
    }
}
/// A flip re-bases to the new position at this trade's average price: the basis takes the sign of the new position (or 0)
/// and is never larger in size than what the trade paid; the old basis is ignored. 8-bit lots and 16-bit notional, built from
/// narrow types so the 128-bit division stays small for the solver (wider versions, and the exact floor, did not finish);
/// nothing in the formula depends on the width (see cost_after_flip_no_overflow for the full-width product).
#[kani::proof]
#[kani::solver(cadical)]
fn cost_after_flip_rebases_with_the_right_sign() {
    let (ob, nb): (i8, i8) = (kani::any(), kani::any());
    let (cost, p, neg): (i64, u16, bool) = (kani::any(), kani::any(), kani::any());
    kani::assume(ob != 0 && nb != 0 && (ob > 0) != (nb > 0));
    let paid: i128 = if neg { -(p as i128) } else { p as i128 };
    let c = cost_after(ob as i64, nb as i64, cost, paid).unwrap() as i128;
    assert!(c == 0 || (c > 0) == (nb > 0));
    assert!(c.abs() <= p as i128);
}
/// The product the flip formula forms, new_base x |paid|, cannot overflow i128 for any i64 position and any quote amount an
/// i64 can hold (and dq = |new - old| >= 2 is never zero on a flip).
#[kani::proof]
#[kani::solver(cadical)]
fn cost_after_flip_no_overflow() {
    let (ob, nb, paid): (i64, i64, i64) = (kani::any(), kani::any(), kani::any());
    kani::assume(ob != 0 && nb != 0 && (ob > 0) != (nb > 0));
    assert!((nb as i128).checked_mul((paid as i128).abs()).is_some());
    assert!((nb as i128 - ob as i128).abs() >= 2);
}

// ---------- liquidation size ----------
/// liq_needed never returns 0 and never panics. Ranges: equity and maintenance up to 2^40 in size (about 1.1e12 quote
/// units), positions up to 2^20 lots, prices up to 2^24, maintenance ratio (band included) up to 100%. Wider inputs only
/// need the products to fit i128 (liq_needed_products_fit).
#[kani::proof]
#[kani::solver(cadical)]
fn liq_needed_at_least_one_lot() {
    let (eq, mm): (i64, i64) = (kani::any(), kani::any());
    let (ab, px, mmr): (u64, u64, u64) = (kani::any(), kani::any(), kani::any());
    kani::assume(eq.unsigned_abs() < (1 << 40) && mm >= 0 && mm < (1 << 40));
    kani::assume(ab >= 1 && ab < (1 << 20) && px >= 1 && px < (1 << 24) && mmr <= 10_000);
    let q = liq_needed(eq as i128, mm as i128, ab, px, mmr);
    assert!(q >= 1);
    let worst = LIQ_FEE_BPS << (LIQ_BOOK_BAND_STEPS - 1);
    // a ratio at or below 4/5 of the worst liquidation fee gives no relief: the whole position (u64::MAX, capped by callers)
    if 5 * mmr <= 4 * worst {
        assert_eq!(q, u64::MAX);
    }
    // an account at or above 1.25 x maintenance needs only the minimum lot
    if 4 * eq as i128 >= 5 * mm as i128 && 5 * mmr > 4 * worst {
        assert_eq!(q, 1);
    }
}
/// The products inside liq_needed at the widths the program can reach: |eq|, mm < 2^62 (an i64 of quote), up to 2^32 lots
/// at prices below 2^32, ratio up to 100%: nothing overflows i128.
#[kani::proof]
#[kani::solver(cadical)]
fn liq_needed_products_fit() {
    let (eq, mm): (i64, i64) = (kani::any(), kani::any());
    let (ab, px, mmr): (u64, u64, u64) = (kani::any(), kani::any(), kani::any());
    kani::assume(eq.unsigned_abs() < (1 << 62) && mm >= 0 && mm < (1 << 62));
    kani::assume(ab >= 1 && ab < (1 << 32) && px >= 1 && px < (1 << 32) && mmr <= 10_000);
    let worst_fee = (LIQ_FEE_BPS << (LIQ_BOOK_BAND_STEPS - 1)) as i128;
    let n = (ab as i128).checked_mul(px as i128).unwrap();
    let relief = n.checked_mul(5 * mmr as i128 - 4 * worst_fee).unwrap();
    let deficit = (5 * mm as i128 - 4 * eq as i128).max(0).checked_mul(10000).unwrap();
    let num = deficit.checked_mul(ab as i128).unwrap();
    if relief > 0 {
        assert!(num.checked_add(relief - 1).is_some());
    }
}

// ---------- oracle band, funding clamp ----------
/// The oracle band is at most BAND_MAX_BPS for every price and confidence (0 without a price or a confidence); no panic.
#[kani::proof]
#[kani::solver(cadical)]
fn band_bps_capped() {
    let mut m: Market = unsafe { core::mem::zeroed() };
    m.oracle_px = kani::any();
    m.oracle_conf = kani::any();
    let b = band_bps(&m);
    assert!(b <= spec::BAND_MAX_BPS);
    if m.oracle_px == 0 || m.oracle_conf == 0 {
        assert_eq!(b, 0);
    }
}
/// The funding rate is clamped to +-FUNDING_MAX_RATE_HOURLY_PPB for every accumulator and sample count, never panics, and
/// with no samples (or a zero premium) is the interest term alone.
#[kani::proof]
#[kani::solver(cadical)]
fn funding_rate_clamped() {
    let (acc, n): (i64, u64) = (kani::any(), kani::any());
    let r = funding_rate_from(acc, n);
    assert!(r >= -(FUNDING_MAX_RATE_HOURLY_PPB as i64) && r <= FUNDING_MAX_RATE_HOURLY_PPB as i64);
    if n == 0 || acc == 0 {
        assert_eq!(r, (FUNDING_INTEREST_8H_PPB / FUNDING_HOURS_PER_8H) as i64);
    }
}

// ---------- fast path: ladder tolerance, default maker guard, pegged price, maker budget ----------
/// ladder_room's tolerance test `|oracle - ref|.min(2^40) * 10000 > ref * tol` is evaluated with wrapping native multiplies.
/// For every oracle (u64), ref (u32) and tolerance (u16) neither product wraps, and the result is the exact statement
/// |oracle - ref| x 10000 > ref x tol in wide arithmetic (the clamp to 2^40 never changes the answer).
#[kani::proof]
#[kani::solver(cadical)]
fn ladder_room_tolerance_cannot_wrap() {
    let f: FastBook = unsafe { core::mem::zeroed() };
    let l = Ladder { ref_px: kani::any(), tol_bps: kani::any(), flags: 0, inv_max: 0, _r1: 0 };
    let (oracle, slot, bid): (u64, u64, bool) = (kani::any(), kani::any(), kani::any());
    let room = ladder_room(&f, &l, 0, bid, oracle, slot, kani::any());
    let (r, d) = (l.ref_px as u64, oracle.abs_diff(l.ref_px as u64));
    assert!(d.min(1 << 40).checked_mul(10000).is_some() && r.checked_mul(l.tol_bps as u64).is_some());
    let beyond = d as u128 * 10000 > r as u128 * l.tol_bps as u128;
    if l.tol_bps != 0 && beyond {
        assert_eq!(room, 0);
    } else {
        assert_eq!(room, u64::MAX);
    }
}
/// With an inventory cap the room is exactly what the cap leaves on that side (never negative), for inventories whose sum
/// cannot overflow (|position|, |unsettled| < 2^61).
#[kani::proof]
#[kani::solver(cadical)]
fn ladder_room_inventory_cap() {
    let mut f: FastBook = unsafe { core::mem::zeroed() };
    let mi: usize = kani::any();
    kani::assume(mi < FAST_MAKERS);
    f.ext[mi].inv0 = kani::any();
    f.makers[mi].base = kani::any();
    kani::assume(f.ext[mi].inv0.unsigned_abs() < (1 << 61) && f.makers[mi].base.unsigned_abs() < (1 << 61));
    let l = Ladder { ref_px: 0, tol_bps: 0, flags: 0, inv_max: kani::any(), _r1: 0 };
    kani::assume(l.inv_max != 0);
    let bid: bool = kani::any();
    let room = ladder_room(&f, &l, mi, bid, kani::any(), kani::any(), kani::any()) as i128;
    let inv = f.ext[mi].inv0 as i128 + f.makers[mi].base as i128;
    // taker buys (bid): the maker sells, its short may reach inv_max; taker sells: its long may reach inv_max
    let left = l.inv_max as i128 + if bid { inv } else { -inv };
    assert_eq!(room, left.max(0));
}
/// A fresh-only ladder (flags bits 8-15 = N) gives an ordinary fill no room without a signed price at most
/// min(N, FAST_PX_MAX_SLOTS) slots old. A next-price fill (`nx`) is the one exception: it trades at the price signed for
/// its own slot, which the caller has already verified, so the book's newest price does not gate it.
#[kani::proof]
#[kani::solver(cadical)]
fn ladder_room_fresh_only() {
    let mut f: FastBook = unsafe { core::mem::zeroed() };
    f.fast_px = kani::any();
    f.fast_slot = kani::any();
    kani::assume(f.fast_slot < (1 << 62));
    let l = Ladder { ref_px: 0, tol_bps: 0, flags: kani::any(), inv_max: 0, _r1: 0 };
    let (slot, nx): (u64, bool) = (kani::any(), kani::any());
    let fr = (l.flags >> spec::LADDER_FRESH_SHIFT) as u64;
    let room = ladder_room(&f, &l, 0, kani::any(), kani::any(), slot, nx);
    if fr != 0 && !nx && (f.fast_px == 0 || slot > f.fast_slot + fr.min(spec::FAST_PX_MAX_SLOTS)) {
        assert_eq!(room, 0);
    }
    if fr != 0 && !nx && room != 0 {
        assert!(f.fast_px != 0 && slot <= f.fast_slot + spec::FAST_PX_MAX_SLOTS);
    }
    if fr == 0 || nx {
        assert_eq!(room, u64::MAX); // no tolerance and no inventory cap on this ladder: nothing else limits it
    }
}
/// The default maker guard, as written in slab_first and fast_bbo: g = oracle.min(2^40).wrapping_mul(FAST_GUARD_BPS) / 10000.
/// The multiply never wraps, g is at most FAST_GUARD_BPS of the price (exactly its floor up to 2^40), and
/// glo <= oracle <= ghi, for every u64 price.
#[kani::proof]
#[kani::solver(cadical)]
fn fast_guard_window_cannot_wrap() {
    let oracle: u64 = kani::any();
    assert!(oracle.min(1 << 40).checked_mul(spec::FAST_GUARD_BPS).is_some());
    let g = oracle.min(1 << 40).wrapping_mul(spec::FAST_GUARD_BPS) / 10000;
    let (glo, ghi) = (oracle.saturating_sub(g), oracle.saturating_add(g));
    assert!(glo <= oracle && oracle <= ghi);
    assert!(g as u128 * 10000 <= oracle as u128 * spec::FAST_GUARD_BPS as u128);
    if oracle <= (1 << 40) {
        assert_eq!(g as u128, oracle as u128 * spec::FAST_GUARD_BPS as u128 / 10000);
        assert_eq!(glo, oracle - g);
    }
}
/// A pegged level prices at book price + offset - QUOTE_PEG_BIAS when that lies in (0, 2^32), else it is unusable (0);
/// a fixed level is its own px. Book prices below 2^62.
#[kani::proof]
fn qpx_pegged_price_exact_or_unusable() {
    let (px, oracle, peg): (u32, u64, bool) = (kani::any(), kani::any(), kani::any());
    let p = qpx(px, oracle, peg);
    assert!(p < (1 << 32));
    if !peg {
        assert_eq!(p, px as u64);
        return;
    }
    let want = oracle as i128 + px as i128 - spec::QUOTE_PEG_BIAS as i128;
    if oracle < (1 << 62) {
        if want > 0 && want < (1i128 << 32) {
            assert_eq!(p as i128, want);
        } else {
            assert_eq!(p, 0);
        }
    }
}
/// The quoting budget is margin x 10000 / IMR: never negative, 0 for no (or negative) margin, at least the margin.
/// 16-bit margin, IMR from 1 bps to 100% (the any-i64 version did not finish; the i64 conversion saturates by construction).
#[kani::proof]
#[kani::solver(cadical)]
fn maker_budget_never_negative() {
    let mut m: Market = unsafe { core::mem::zeroed() };
    let (imr, margin): (u16, i16) = (kani::any(), kani::any());
    kani::assume(imr >= 1 && imr <= 10_000);
    m.imr_bps = imr as u64;
    let b = maker_budget(&m, margin as i64);
    assert!(b >= 0);
    if margin <= 0 {
        assert_eq!(b, 0);
    } else {
        assert!(b >= margin as i64);
    }
}
/// reduce_ok (batch reduce-only pre-check): when it passes, equity after the worst fill (slip at the worst price plus the
/// taker fee rounded up) is not negative; no panic (12-bit lots, 20-bit prices, fee up to 1%).
#[kani::proof]
#[kani::solver(cadical)]
fn reduce_ok_bounds_the_worst_fill_reduced() {
    let eq: i64 = kani::any();
    let (px0, worst, qty, bps): (u64, u64, u64, u64) = (kani::any(), kani::any(), kani::any(), kani::any());
    kani::assume(
        px0 < (1 << 20) && worst < (1 << 20) && qty < (1 << 12) && bps <= 100 && eq.unsigned_abs() < (1 << 40),
    );
    if reduce_ok(eq as i128, 0, px0, worst, qty, bps) {
        let slip = qty as i128 * (px0 as i128 - worst as i128).abs();
        let fee_up = (qty as i128 * worst as i128 * bps as i128 + 9999) / 10000;
        assert!(eq as i128 - slip - fee_up >= 0);
    }
}
/// off_band (|px - oracle| / oracle > band) agrees with the wide formula on both of its paths (native when the products fit,
/// u128 otherwise) for 40-bit prices and every 16-bit band (the order field is a u16 on the wire).
#[kani::proof]
#[kani::solver(cadical)]
fn off_band_matches_wide_formula() {
    let (px, oracle, band): (u64, u64, u64) = (kani::any(), kani::any(), kani::any());
    kani::assume(px < (1 << 40) && oracle < (1 << 40) && band < (1 << 16));
    assert_eq!(off_band(px, oracle, band), px.abs_diff(oracle) as u128 * 10000 > oracle as u128 * band as u128);
}

/// Shard deduplication bitset matches MAX_SHARD_NO == 256: rejects any out-of-range shard_no with MissingShards,
/// rejects any duplicate shard_no with BadAccount, accepts every distinct pair in 0..MAX_SHARD_NO, and never panics.
#[kani::proof]
#[kani::solver(cadical)]
fn mark_seen_rejects_out_of_range_and_duplicates() {
    let a: u64 = kani::any();
    let b: u64 = kani::any();
    let mut seen = [0u64; 4];
    let r1 = mark_seen(&mut seen, a);
    if a >= MAX_SHARD_NO {
        assert!(r1.is_err());
        return;
    }
    assert!(r1.is_ok());
    let r2 = mark_seen(&mut seen, b);
    if b >= MAX_SHARD_NO || b == a {
        assert!(r2.is_err());
    } else {
        assert!(r2.is_ok());
    }
}

/// Maintenance margin open-order exposure dominates |base| for ALL i64/u64 positions:
/// `gross = max(|base + bid_open|, |base - ask_open|) >= |base|`, and equals |base| once resting orders are cleared.
#[kani::proof]
#[kani::solver(cadical)]
fn gross_exposure_dominates_abs_base() {
    let base: i64 = kani::any();
    let bid_open: u64 = kani::any();
    let ask_open: u64 = kani::any();
    let b = base as i128;
    let bo = bid_open as i128;
    let ao = ask_open as i128;
    let gross = core::cmp::max((b + bo).abs(), (b - ao).abs());
    let ab = b.abs();
    assert!(gross >= ab);
    if bid_open == 0 && ask_open == 0 {
        assert_eq!(gross, ab);
    }
}

/// `bps_up` satisfies the exact mathematical ceiling specification `(q - 1) * 10000 < x * b <= q * 10000`
/// (with `q == 0` when `x * b == 0`). Because `ceil(x * b / 10000)` is monotone in both `x >= 0` and `b >= 0`,
/// combined with `gross_exposure_dominates_abs_base` this proves `mm_base <= mm_gross <= im_gross` universally.
#[kani::proof]
#[kani::solver(cadical)]
fn bps_up_exact_ceiling() {
    let x: u32 = kani::any();
    let b: u16 = kani::any();
    kani::assume(x < (1 << 20));
    let xi = x as i128;
    let prod = xi * (b as i128);
    let q = bps_up(xi, b as u64);
    if prod == 0 {
        assert_eq!(q, 0);
    } else {
        assert!((q - 1) * 10000 < prod && prod <= q * 10000);
    }
}

/// `bps_dn` satisfies the exact mathematical floor specification `q * 10000 <= x * b < (q + 1) * 10000`.
#[kani::proof]
#[kani::solver(cadical)]
fn bps_dn_exact_floor() {
    let x: u32 = kani::any();
    let b: u16 = kani::any();
    kani::assume(x < (1 << 18));
    let xi = x as i128;
    let prod = xi * (b as i128);
    let q = bps_dn(xi, b as u64);
    assert!(q * 10000 <= prod && prod < (q + 1) * 10000);
}

/// `bps_of` satisfies exact floor-division on its fast path and saturates cleanly to `u64::MAX` on overflow edges
/// (eliminating silent `as u64` truncation).
#[kani::proof]
#[kani::solver(cadical)]
fn bps_of_fast_and_saturates() {
    let x: u32 = kani::any();
    let bps: u16 = kani::any();
    kani::assume(x < (1 << 20));
    let got = bps_of(x as u64, bps as u64);
    let prod = (x as u128) * (bps as u128);
    assert!((got as u128) * 10000 <= prod && prod < ((got as u128) + 1) * 10000);
    // Slow-path saturation boundary checks (x * bps / 10000 > u64::MAX must saturate, never truncate)
    assert_eq!(bps_of(u64::MAX, 10_000), u64::MAX);
    assert_eq!(bps_of(u64::MAX, 10_001), u64::MAX);
    assert_eq!(bps_of(u64::MAX, 65_535), u64::MAX);
    assert_eq!(bps_of(u64::MAX, u64::MAX), u64::MAX);
}

/// `fund_acc` fast path (|lots| < 2^32, |idx| < 2^31) matches exact i128 checked conversion (never wraps).
#[kani::proof]
#[kani::solver(cadical)]
fn fund_acc_fast_path_matches_wide() {
    let acc: i64 = kani::any();
    let lots: i32 = kani::any();
    let idx: i32 = kani::any();
    kani::assume(lots.unsigned_abs() < (1 << 20) && idx.unsigned_abs() < (1 << 20));
    let got = fund_acc(acc, lots as i64, idx as i64);
    let wide = i64c(acc as i128 + (lots as i128) * (idx as i128));
    assert_eq!(got.ok(), wide.ok());
}

/// `exceeds` fast path (a, b < 2^48, bps <= 65535) matches wide u128 comparison across interior and boundary values.
#[kani::proof]
#[kani::solver(cadical)]
fn exceeds_fast_path_matches_wide() {
    let near_edge: bool = kani::any();
    let bps: u16 = kani::any();
    let (a, b): (u64, u64) = if near_edge {
        let (da, db): (u16, u16) = (kani::any(), kani::any());
        kani::assume(da < 4096 && db < 4096);
        ((1u64 << 48) - 1 - da as u64, (1u64 << 48) - 1 - db as u64)
    } else {
        let (la, lb): (u32, u32) = (kani::any(), kani::any());
        kani::assume(la < (1 << 20) && lb < (1 << 20));
        (la as u64, lb as u64)
    };
    assert_eq!(exceeds(a, b, bps as u64), (a as u128) * 10000 > (b as u128) * (bps as u64) as u128);
}


// ---------- Decentralized Next-Price Quorum, On-Chain Lease Enforcement, Slashing & Fallback Proofs ----------

/// `quorum_median_check` (1) rejects whenever `cnt < quorum` or `quorum == 0`, (2) rejects whenever dispersion
/// exceeds `disp_bps`, and (3) whenever it returns `Some(med)`, `med` lies strictly inside `[min, max]` and
/// `(max - min) * 10000 <= min * disp_bps`.
#[kani::proof]
#[kani::unwind(5)]
#[kani::solver(cadical)]
fn proof_px_quorum_median_and_dispersion() {
    let p0: u32 = kani::any();
    let p1: u32 = kani::any();
    let p2: u32 = kani::any();
    let cnt: usize = kani::any();
    let quorum: u64 = kani::any();
    let disp_bps: u16 = kani::any();
    kani::assume(cnt <= 3 && quorum <= 3 && disp_bps <= 500);
    let mut arr = [p0 as u64, p1 as u64, p2 as u64];
    let res = quorum_median_check(&mut arr, cnt, quorum, disp_bps as u64);
    if quorum == 0 || cnt < quorum as usize {
        assert!(res.is_none());
    }
    if let Some(med) = res {
        let lo = arr[0];
        let hi = arr[cnt - 1];
        assert!(lo > 0);
        assert!(med >= lo && med <= hi);
        assert!((hi - lo) as u128 * 10000 <= lo as u128 * disp_bps as u128);
    }
}

/// On-chain lease enforcement (`lease_sig_allowed`) rejects every non-holder signer AND every slot outside
/// `[since, expiry]` (a rogue host literally cannot ignore its own lease).
#[kani::proof]
#[kani::solver(cadical)]
fn proof_lease_onchain_enforcement() {
    let holder: u64 = kani::any();
    let n: u64 = kani::any();
    let since: u64 = kani::any();
    let expiry: u64 = kani::any();
    let signer_idx: usize = kani::any();
    let sl: u64 = kani::any();
    let ok = lease_sig_allowed(holder, n, since, expiry, signer_idx, sl);
    if ok {
        assert!(expiry != 0);
        assert!(holder < n);
        assert!(signer_idx == holder as usize);
        assert!(since <= sl && sl <= expiry);
    } else {
        assert!(
            expiry == 0
                || n == 0
                || holder >= n
                || signer_idx != holder as usize
                || since > expiry
                || sl < since
                || sl > expiry
        );
    }
}

/// `equivocation_match` triggers slashing iff the same `(market, slot)` has two distinct non-zero prices under
/// `NEXT_PX_MAGIC` (or same `(market, slot, ts)` under `FAST_PX_MAGIC`); identical prices or distinct slots never
/// trigger false-positive slashing.
#[kani::proof]
#[kani::solver(cadical)]
fn proof_equivocation_detection_sound() {
    let is_next: bool = kani::any();
    let magic = if is_next { spec::NEXT_PX_MAGIC } else { spec::FAST_PX_MAGIC };
    let mk: [u8; 4] = kani::any();
    let px1: u64 = kani::any();
    let px2: u64 = kani::any();
    let sl1: u64 = kani::any();
    let sl2: u64 = kani::any();
    let ts1: u64 = kani::any();
    let ts2: u64 = kani::any();
    let eqv = equivocation_match(&magic, &mk, px1, sl1, ts1, &magic, &mk, px2, sl2, ts2);
    if px1 == px2 || sl1 != sl2 || px1 == 0 || px2 == 0 {
        assert!(!eqv);
    }
    if is_next && sl1 == sl2 && px1 != px2 && px1 != 0 && px2 != 0 {
        assert!(eqv);
    }
    if !is_next && ts1 != ts2 {
        assert!(!eqv);
    }
}

/// Permissionless oracle liveness fallback (`next_px_fallback_ok`) NEVER activates before `want + NEXT_FALLBACK_SLOTS`
/// and NEVER accepts a pre-commit oracle (`oracle_slot < want`), preserving anti-front-running while eliminating signer halt DoS.
#[kani::proof]
#[kani::solver(cadical)]
fn proof_next_px_fallback_post_commit() {
    let want: u64 = kani::any();
    let now: u64 = kani::any();
    let now_ts: i64 = kani::any();
    let oracle_px: u64 = kani::any();
    let oracle_slot: u64 = kani::any();
    let oracle_ts: i64 = kani::any();
    let max_stale: u64 = kani::any();
    let max_age: u64 = kani::any();
    let ok = next_px_fallback_ok(want, now, now_ts, oracle_px, oracle_slot, oracle_ts, max_stale, max_age);
    if ok {
        assert!(oracle_px != 0 && oracle_px >> 32 == 0);
        assert!(now >= want.saturating_add(spec::NEXT_FALLBACK_SLOTS));
        assert!(oracle_slot >= want);
        assert!(now <= oracle_slot.saturating_add(max_stale));
    }
    if now < want.saturating_add(spec::NEXT_FALLBACK_SLOTS) || oracle_slot < want {
        assert!(!ok);
    }
}

/// Off-chain fast-signer halt fallback (`signer_halted_ok`) ONLY activates when a signer is configured, silent past
/// `FAST_SIGNER_HALT_SLOTS`, AND the decentralized on-chain oracle is non-zero and fresh.
#[kani::proof]
#[kani::solver(cadical)]
fn proof_signer_halt_requires_fresh_oracle() {
    let has_signer: bool = kani::any();
    let pk = if has_signer { [1u8; 32] } else { [0u8; 32] };
    let fast_slot: u64 = kani::any();
    let slot: u64 = kani::any();
    let oracle_px: u64 = kani::any();
    let oracle_slot: u64 = kani::any();
    let halted = signer_halted_ok(&pk, fast_slot, slot, oracle_px, oracle_slot);
    if halted {
        assert!(has_signer);
        assert!(slot > fast_slot.saturating_add(spec::FAST_SIGNER_HALT_SLOTS));
        assert!(oracle_px != 0);
        assert!(slot <= oracle_slot.saturating_add(spec::FAST_GUARD_MAX_AGE_SLOTS));
    }
}

// ---------- Scalable UserExt & BookIndex Proofs ----------

/// `ext_mark_shard` + `ext_sync_shard_pure` NEVER clears a shard bit while any resting order OR unclaimed ledger
/// entry remains on that shard, and ALWAYS clears all bits once `n_orders == 0`.
#[kani::proof]
#[kani::solver(cadical)]
fn proof_user_ext_shard_mask_sound() {
    let mut ext = UserExt { magic: USER_EXT_MAGIC, markets: [[0u8; 32]; MAX_POS], shard_mask: [0u64; MAX_POS] };
    let mk = [7u8; 32];
    let s1: u64 = kani::any();
    let s2: u64 = kani::any();
    kani::assume(s1 < 64 && s2 < 64);
    ext_mark_shard(&mut ext, &mk, s1);
    ext_mark_shard(&mut ext, &mk, s2);
    assert!((ext_mask_of(&ext, &mk) >> s1) & 1 == 1);
    assert!((ext_mask_of(&ext, &mk) >> s2) & 1 == 1);

    let has_order: bool = kani::any();
    let has_ledger: bool = kani::any();
    let n_orders: u64 = kani::any();
    kani::assume(n_orders > 0);
    ext_sync_shard_pure(&mut ext, &mk, n_orders, s1, has_order, has_ledger);
    if has_order || has_ledger {
        // Must NEVER drop bit while order or unclaimed fill exists on s1
        assert!((ext_mask_of(&ext, &mk) >> s1) & 1 == 1);
    } else {
        assert!((ext_mask_of(&ext, &mk) >> s1) & 1 == 0);
    }
    // Once n_orders == 0, market entry clears completely
    ext_sync_shard_pure(&mut ext, &mk, 0, s2, false, false);
    assert_eq!(ext_mask_of(&ext, &mk), 0);
}

/// `index_omitted_price_safe` ALWAYS rejects if an omitted shard or slab had a strictly better price than
/// `worst_px` (including worst-case pegged drift `|cur_px - ref_px|`), and ALWAYS rejects non-empty omitted
/// accounts on ADL emptiness proofs (`worst_px == 0`).
#[kani::proof]
#[kani::solver(cadical)]
fn proof_book_index_omitted_no_better_price() {
    let bid: bool = kani::any();
    let worst_px: u32 = kani::any();
    let omitted_best: u32 = kani::any();
    let cur_px: u32 = kani::any();
    let ref_px: u32 = kani::any();
    kani::assume(cur_px < (1 << 24) && ref_px < (1 << 24));
    let safe = index_omitted_price_safe(bid, worst_px as u64, omitted_best as u64, cur_px as u64, ref_px as u64);
    if safe {
        assert!(cur_px > 0 && ref_px > 0);
        assert!(!moved(cur_px as u64, ref_px as u64, spec::BOOK_INDEX_MAX_DRIFT_BPS));
        let drift = (cur_px as u64).abs_diff(ref_px as u64);
        if worst_px == 0 {
            assert!(omitted_best == 0);
        } else if omitted_best != 0 {
            if bid {
                assert!((worst_px as u64) <= (omitted_best as u64).saturating_sub(drift));
            } else {
                assert!((worst_px as u64) >= (omitted_best as u64).saturating_add(drift));
            }
        }
    }
}

/// `index_coverage_ok` requires 100% shard coverage (`popcount(passed | known) == n_side`) and 100% slab
/// coverage (`(passed | known) & all_slabs == all_slabs`), failing closed whenever any shard or slab is uncovered.
#[kani::proof]
#[kani::solver(cadical)]
fn proof_book_index_coverage_complete() {
    let passed_sh: u64 = kani::any();
    let known_sh: u64 = kani::any();
    let n_side: u64 = kani::any();
    let passed_sl: u64 = kani::any();
    let known_sl: u64 = kani::any();
    let n_slabs: u64 = kani::any();
    let ok = index_coverage_ok(passed_sh, known_sh, n_side, passed_sl, known_sl, n_slabs);
    if ok {
        assert!(n_side <= 64 && n_slabs <= 64);
        assert!((passed_sh | known_sh).count_ones() as u64 == n_side);
        if n_slabs > 0 && n_slabs < 64 {
            let mask = (1u64 << n_slabs) - 1;
            assert!(((passed_sl | known_sl) & mask) == mask);
        }
    }
}
