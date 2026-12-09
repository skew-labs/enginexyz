//! Liquidation, in the order it is tried: against the book in chunks inside a price band (`liquidate_book`,
//! `liquidate_fast`), then by a liquidator or the vault taking the position over at the mark (`liquidate`), and only
//! for an account that is bankrupt after that, auto-deleveraging (`adl.rs`). An account is judged only when it has no
//! resting orders left (`no_resting`), so no one can hide a fill to make a solvent account look insolvent.

use super::*;

/// Permissionless (IX_LIQ_CANCEL). accs: user(w), market(r), [that market's shards (w)], [the user's other markets].
/// Only for an account below maintenance on its position in `market` (whole cross account, or that isolated position): its
/// fills in the passed shards are claimed and its resting orders there cancelled. Cancelling only frees initial margin, so
/// doing it for an account that is being liquidated is safe, and it lets the liquidation that follows see a complete account.
pub(crate) fn liq_cancel(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 2 {
        return Err(err(E::BadData));
    }
    // Fail closed if account holds RWA collateral (must use GridBook / collat-aware liquidation path)
    if collat::user_has_collat_flag(&a[0]) {
        return Err(err(E::BadAccount));
    }
    let (t, mut ext) = load_user_split(&a[0], pid)?;
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    home(t, m)?;
    let (tk, mk) = (key(&a[0]), key(&a[1]));
    let clk = clock()?;
    let nw: Now = (clk.slot, clk.unix_timestamp);
    claim_all(pid, t, &mut ext, &tk, &a[2..])?;
    settle_funding_all(pid, t, &a[1..])?;
    let pi = t.pos.iter().position(|p| p.market == mk).ok_or(err(E::NotLiquidatable))?;
    let iso = t.pos[pi].flags & POS_ISO != 0;
    complete_view(pid, t, ext.as_deref(), &tk, &a[1..], if iso { Some(&mk) } else { None })?;
    if !iso {
        maker_clear(pid, t, &tk, m, &a[1..])?;
    }
    let (eq, _, mm) = phealth(pid, t, pi, &a[1..], nw, true)?;
    if eq >= mm {
        return Err(err(E::NotLiquidatable));
    }
    cancel_all_judged_writable(&a[2..], pid, &mk, &tk, t, &mut ext, pi)?;
    gc_pos(t);
    Ok(())
}

/// Before an account is judged for liquidation / ADL (and before any deficit is socialized): no resting orders, so no fills
/// left unclaimed, on the positions that make up the judged health (every cross position, or the isolated one). Otherwise a
/// liquidator choosing which shards to pass could hide a profitable fill and make a solvent account look bankrupt.
/// The liquidated market's own orders are cancelled by the liquidation itself; others first through IX_LIQ_CANCEL.
pub(crate) fn no_resting(u: &User, pi: usize) -> ProgramResult {
    let iso = u.pos[pi].flags & POS_ISO != 0;
    for (i, p) in u.pos.iter().enumerate() {
        if p.market == [0; 32] {
            break;
        }
        let judged = if iso { i == pi } else { p.flags & POS_ISO == 0 };
        if judged && (p.n_orders != 0 || p.bid_open != 0 || p.ask_open != 0) {
            return Err(err(E::MissingShards));
        }
    }
    Ok(())
}

/// Unified `no_resting` across all 0..64 positions (`User.pos` + `UserPosExt`) so extended positions
/// can never bypass resting-order checks during liquidation or ADL (D-H4).
pub(crate) fn no_resting_ext(u: &User, ext: &[Pos], pi: usize) -> ProgramResult {
    let iso = (oracle_hub::pos_ref(u, ext, pi).flags & POS_ISO) != 0;
    for (i, p) in u.pos.iter().enumerate() {
        if p.market == [0; 32] {
            break;
        }
        let judged = if iso { i == pi } else { p.flags & POS_ISO == 0 };
        if judged && (p.n_orders != 0 || p.bid_open != 0 || p.ask_open != 0) {
            return Err(err(E::MissingShards));
        }
    }
    for (j, p) in ext.iter().enumerate() {
        if p.market == [0; 32] {
            continue;
        }
        let idx = MAX_POS + j;
        let judged = if iso { idx == pi } else { p.flags & POS_ISO == 0 };
        if judged && (p.n_orders != 0 || p.bid_open != 0 || p.ask_open != 0) {
            return Err(err(E::MissingShards));
        }
    }
    Ok(())
}

/// AUDIT M-6: liquidation is a takeover at the protocol price (no book, no shard choice, no price discretion):
/// the liquidator assumes min(|base|, max_qty) of the target's position at the mark price, the target pays
/// LIQ_FEE_BPS to the liquidator and the same to insurance (capped by remaining equity). The liquidator must
/// stay above initial margin. Same terms for every liquidator -> self-dealing gains nothing.
/// accs: liquidator authority(s), liquidator user(w), target user(w), market(r), insurance(w), target-order shards(w)..., [other markets]
/// data: tag, max_qty u64
pub(crate) fn liquidate(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    liquidate_core(pid, a, d, false)
}

#[inline(never)]
pub(crate) fn liquidate_core(pid: &Address, a: &mut [AccountView], d: &[u8], vlt: bool) -> ProgramResult {
    if a.len() < 5 {
        return Err(err(E::BadData));
    }
    let max_qty = rd64(d, 1)?;
    if a[1].address() == a[2].address() {
        return Err(err(E::BadAccount));
    }
    let lq_has_collat = collat::user_has_collat_flag(&a[1]);
    let t_has_collat = collat::user_has_collat_flag(&a[2]);
    let lq_k = key(&a[1]);
    let (lq, _lq_ext_hdr, lq_ext) = oracle_hub::load_user_full(&a[1], pid)?;
    let (t, mut ext, ext_pos) = oracle_hub::load_user_full(&a[2], pid)?;
    let m: &Market = load_ref(&a[3], pid, DISC_MARKET, MARKET_SIZE)?;
    let ins: &mut Insurance = load(&a[4], pid, DISC_INS, INS_SIZE)?;
    let (tk, mk) = (key(&a[2]), key(&a[3]));
    if (!vlt && !sg(pid, &a[0])) || lq.authority != key(&a[0]) || m.insurance != key(&a[4]) {
        return Err(err(E::BadAccount));
    }
    home(lq, m)?;
    home(t, m)?;
    let clk = clock()?;
    let nw: Now = (clk.slot, clk.unix_timestamp);
    if stale(m, nw) {
        return Err(err(E::Stale));
    }
    let mkts = &a[3..];
    let hub_ref = if a.len() > 5 { oracle_hub::load_trusted_hub(&a[5..], pid, m)? } else { None };
    let t_collat = collat::load_verified_collat(pid, &tk, &t.home_vault, Some(&m.admin), &a[5..], t_has_collat)?;
    let lq_collat = collat::load_verified_collat(pid, &lq_k, &lq.home_vault, Some(&m.admin), &a[5..], lq_has_collat)?;
    claim_all(pid, t, &mut ext, &tk, &a[5..])?;
    oracle_hub::settle_funding_ext(pid, t, ext_pos, mkts, hub_ref.is_some())?;
    oracle_hub::settle_funding_ext(pid, lq, lq_ext, mkts, hub_ref.is_some())?;
    let pi = oracle_hub::pos_find_ext(t, ext_pos, &mk).ok_or(err(E::NotLiquidatable))?;
    let pi_iso = (oracle_hub::pos_ref(t, ext_pos, pi).flags & POS_ISO) != 0;
    if !pi_iso {
        maker_clear(pid, t, &tk, m, mkts)?;
    }
    let (eq, _, mut mm) = oracle_hub::phealth_ext(pid, t, ext_pos, pi, mkts, hub_ref, t_collat, nw, true)?;
    if eq >= (if vlt { mm * 2 / 3 } else { mm }) {
        return Err(err(E::NotLiquidatable));
    }
    let cancelled = if pi < MAX_POS { cancel_all_judged(&a[5..], pid, &tk, t, &mut ext, pi)? } else { 0 };
    no_resting_ext(t, ext_pos, pi)?;
    if cancelled > 0 {
        let (_, _, mm_post) = oracle_hub::phealth_ext(pid, t, ext_pos, pi, mkts, hub_ref, t_collat, nw, false)?;
        mm = mm_post;
        if eq >= (if vlt { mm * 2 / 3 } else { mm }) {
            return Err(err(E::NotLiquidatable));
        }
    }
    let b = oracle_hub::pos_ref(t, ext_pos, pi).base;
    if b == 0 {
        return Err(err(E::NotLiquidatable));
    }
    let px = mark(m);
    let ab = b.unsigned_abs();
    let q = if vlt {
        ab.min(max_qty)
    } else {
        ab.min(max_qty).min(liq_chunk(ab)).min(liq_needed(eq, mm, ab, px, m.mmr_bps + band_bps(m)))
    };
    if q == 0 {
        return Err(err(E::BadData));
    }
    let li = oracle_hub::pos_idx_ext(lq, lq_ext, &mk, m.funding_index)?;
    if oracle_hub::pos_ref(lq, lq_ext, li).flags & POS_ISO != 0 {
        return Err(err(E::Isolated));
    }
    let s: i64 = if b > 0 { 1 } else { -1 };
    let n = mulf(q as i128, px);
    let tp_mut = oracle_hub::pos_mut(t, ext_pos, pi);
    let lp_mut = oracle_hub::pos_mut(lq, lq_ext, li);
    let l0 = long(tp_mut.base) + long(lp_mut.base);
    let (otb, olb) = (tp_mut.base, lp_mut.base);
    tp_mut.base -= s * q as i64;
    let new_tb = tp_mut.base;
    tp_mut.cost = cost_after(otb, new_tb, tp_mut.cost, -(s as i128) * n)?;
    lp_mut.base += s * q as i64;
    let new_lb = lp_mut.base;
    lp_mut.cost = cost_after(olb, new_lb, lp_mut.cost, s as i128 * n)?;
    oracle_hub::credit_ext(t, ext_pos, pi, s as i128 * n)?;
    lq.cash = i64c(lq.cash as i128 - s as i128 * n)?;
    ins.oi_long_delta += long(new_tb) + long(new_lb) - l0;
    if m.max_position != 0 && new_lb.unsigned_abs() > m.max_position {
        return Err(err(E::Cap));
    }
    let eq2 = eq;
    let fee = bps_dn(n, LIQ_FEE_BPS).min(if eq2 > 0 { eq2 / 2 } else { 0 });
    oracle_hub::credit_ext(t, ext_pos, pi, -2 * fee)?;
    lq.cash = i64c(lq.cash as i128 + fee)?;
    ins.balance = i64c(ins.balance as i128 + fee)?;
    if eq2 < 0 {
        let cap = ins.balance.max(0) as i128 + if vlt { lq.cash.max(0) as i128 } else { 0 };
        if -eq2 > cap {
            return Err(err(E::UseAdl));
        }
        let closed = if pi_iso {
            new_tb == 0
        } else {
            t.pos.iter().all(|p| p.base == 0 || p.flags & POS_ISO != 0)
                && ext_pos.iter().all(|p| p.base == 0 || p.flags & POS_ISO != 0)
        };
        if closed {
            let from_ins = (-eq2).min(ins.balance.max(0) as i128);
            let from_v = -eq2 - from_ins;
            ins.balance = i64c(ins.balance as i128 - from_ins)?;
            lq.cash = i64c(lq.cash as i128 - from_v)?;
            oracle_hub::credit_ext(t, ext_pos, pi, -eq2)?;
        }
    }
    let (le, lim, _) = oracle_hub::phealth_ext(pid, lq, lq_ext, li, mkts, hub_ref, lq_collat, nw, true)?;
    if le < lim {
        return Err(err(E::Margin));
    }
    emit(&[&[EVENTS_LIQUIDATION as u8], &tk, &q.to_le_bytes(), &px.to_le_bytes(), &key(&a[1])]);
    oracle_hub::gc_pos_ext(t, ext_pos);
    oracle_hub::gc_pos_ext(lq, lq_ext);
    Ok(())
}

/// AUDIT V5-3: book liquidation, no liquidator capital. Permissionless. Cancels the target's orders in this
/// market, then sends ONE reduce-only IOC chunk (<= LIQ_BOOK_CHUNK_BPS of |base|, <= max_qty, >= 1 lot) into the
/// book, limited to mark -/+ LIQ_BOOK_BAND_BPS. Fee (LIQ_FEE_BPS of filled x mark, capped at remaining equity)
/// -> insurance. A deficit above the insurance balance reverts with UseAdl (ADL path); insurance never < 0.
/// Same rule as perp_core::Exchange::liquidate_book (conformance-tested against core + C++).
/// accs: target user(w), market(r), insurance(w), shards(w)..., [other markets]. data: tag, max_qty u64
pub(crate) fn liquidate_book(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 {
        return Err(err(E::BadData));
    }
    let max_qty = rd64(d, 1)?;
    if collat::user_has_collat_flag(&a[0]) {
        return Err(err(E::BadAccount));
    }
    let (t, mut ext) = load_user_split(&a[0], pid)?;
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let ins: &mut Insurance = load(&a[2], pid, DISC_INS, INS_SIZE)?;
    if m.insurance != key(&a[2]) {
        return Err(err(E::BadAccount));
    }
    home(t, m)?;
    let (tk, mk) = (key(&a[0]), key(&a[1]));
    let clk = clock()?;
    let nw: Now = (clk.slot, clk.unix_timestamp);
    if stale(m, nw) {
        return Err(err(E::Stale));
    }
    let mkts = &a[1..];
    claim_all(pid, t, &mut ext, &tk, &a[3..])?;
    settle_funding_all(pid, t, mkts)?;
    let pi = t.pos.iter().position(|p| p.market == mk).ok_or(err(E::NotLiquidatable))?;
    if t.pos[pi].flags & POS_ISO == 0 {
        maker_clear(pid, t, &tk, m, mkts)?;
    }
    let (eq, _, mut mm) = phealth(pid, t, pi, mkts, nw, true)?;
    if eq >= mm {
        return Err(err(E::NotLiquidatable));
    }
    let cancelled = cancel_all_judged(&a[3..], pid, &tk, t, &mut ext, pi)?;
    no_resting(t, pi)?;
    if cancelled > 0 {
        let (_, _, mm_post) = phealth(pid, t, pi, mkts, nw, false)?;
        mm = mm_post;
        if eq >= mm {
            return Err(err(E::NotLiquidatable));
        }
    }
    let b = t.pos[pi].base;
    if b == 0 {
        return Err(err(E::NotLiquidatable));
    }
    let ab = b.unsigned_abs();
    let px = mark(m);
    let bid = b < 0;
    let q = ab.min(max_qty).min(liq_chunk(ab)).min(liq_needed(eq, mm, ab, px, m.mmr_bps + band_bps(m)));
    if q == 0 {
        return Err(err(E::BadData));
    }
    let taker_bps = TIERS[(t.tier as usize).min(TIERS.len() - 1)].0;
    // maker quotes on that side are book too: such a market is liquidated by liquidate_fast, which takes both
    if m.fast_book[if bid { 1 } else { 0 }] != [0; 32] {
        return Err(err(E::BadAccount));
    }
    let sside = if bid { SIDE_ASK } else { SIDE_BID };
    let bidx = find_book_index(pid, &a[3..], &mk, sside, None)?;
    let (passed_sh, _) = if bidx.is_some() {
        passed_shards_mask(pid, &a[3..], &mk, sside)?
    } else {
        // Legacy path: every opposite shard passed directly, each once
        all_shards(pid, &a[3..], &mk, m, sside)?;
        (0, 0)
    };
    // AUDIT V6-1: escalate the band (5% -> 10% -> 20%); each wider step doubles the liquidation fee (penalty to insurance)
    let (mut filled, mut step, mut worst_px) = (0u64, 0u64, 0u64);
    while step < LIQ_BOOK_BAND_STEPS {
        let band = px * (LIQ_BOOK_BAND_BPS << step) / 10000;
        let limit = if bid { px + band } else { px.saturating_sub(band).max(1) };
        let tf = take(pid, &a[3..], &mk, m, t, &tk, pi, bid, limit, q, clk.slot, taker_bps, STP_CANCEL_OLDEST)?;
        filled = tf.filled;
        track_worst(&mut worst_px, bid, tf.worst_px);
        if filled != 0 {
            break;
        }
        step += 1;
    }
    if let Some(idx) = bidx {
        // Verify every omitted opposite shard was freshly scanned and had no better price (or empty for ADL)
        verify_book_index_bound(
            idx, m, None, sside, &tk, passed_sh, 0, worst_px, m.oracle_px, clk.slot, true, false, false, 0,
        )?;
    }
    if filled == 0 {
        if m.n_shards == 0 || m.n_shards > MAX_SHARDS_PER_MARKET {
            return Err(err(E::NoFill));
        }
        if m.fast_book[if bid { 1 } else { 0 }] != [0; 32] {
            return Err(err(E::NoFill));
        }
        if bidx.is_none() {
            let mut seen = 0u64;
            for x in a[3..].iter() {
                if let Ok(sh) = load_ref::<Shard>(x, pid, DISC_SHARD, SHARD_SIZE) {
                    if sh.market == mk && sh.shard_no < MAX_SHARDS_PER_MARKET {
                        seen |= 1 << sh.shard_no;
                    }
                }
            }
            let all = if m.n_shards == MAX_SHARDS_PER_MARKET { u64::MAX } else { (1u64 << m.n_shards) - 1 };
            if seen & all != all {
                return Err(err(E::NoFill));
            }
        }
        t.pos[pi].flags = (t.pos[pi].flags & (POS_ISO | POS_PIN)) | spec::POS_FLAG_ADL_ELIGIBLE | (clk.slot << 8);
        emit(&[&[spec::EVENTS_LIQ_NOFILL as u8], &tk, &clk.slot.to_le_bytes()]);
        return Ok(());
    }
    let f = Fill1 { filled };
    let (eq2, _, _) = phealth(pid, t, pi, mkts, nw, false)?;
    let n = mulf(f.filled as i128, px);
    let fee = bps_dn(n, LIQ_FEE_BPS << step).min(eq2.max(0));
    credit(t, pi, -fee)?;
    pay_liq_fee(pid, &a[3..], &tk, m, ins, fee)?;
    if eq2 < 0 {
        if -eq2 > ins.balance.max(0) as i128 {
            return Err(err(E::UseAdl));
        }
        let closed = if t.pos[pi].flags & POS_ISO != 0 {
            t.pos[pi].base == 0
        } else {
            t.pos.iter().all(|p| p.base == 0 || p.flags & POS_ISO != 0)
        };
        if closed {
            ins.balance = i64c(ins.balance as i128 + eq2)?;
            credit(t, pi, -eq2)?;
        }
    }
    emit(&[&[EVENTS_LIQUIDATION as u8], &tk, &f.filled.to_le_bytes(), &px.to_le_bytes(), &[0u8; 32]]);
    gc_pos(t);
    Ok(())
}

/// Liquidation fee: LIQ_KEEPER_SHARE_BPS goes to the keeper that sent the liquidation (the first other User account passed;
/// it must hold cash against the same vault), the rest to insurance. Without a keeper account all of it goes to insurance.
/// Paying whoever does the work lets anyone run a liquidator, so liquidations don't hang on one operator.
pub(crate) fn pay_liq_fee(
    pid: &Address,
    rest: &[AccountView],
    tk: &Key,
    m: &Market,
    ins: &mut Insurance,
    fee: i128,
) -> ProgramResult {
    let mut to_ins = fee;
    if let Some(x) = rest.iter().find(|x| x.owned_by(pid) && disc_of(x) == DISC_USER && key(x) != *tk) {
        let k: &mut User = load(x, pid, DISC_USER, USER_SIZE)?;
        if k.home_vault != m.vault {
            return Err(err(E::Vault));
        }
        let share = fee * spec::LIQ_KEEPER_SHARE_BPS as i128 / 10000;
        k.cash = i64c(k.cash as i128 + share)?;
        to_ins -= share;
    }
    ins.balance = i64c(ins.balance as i128 + to_ins)?;
    Ok(())
}

pub(crate) struct Fill1 {
    filled: u64,
}

/// Lots to close so that afterwards equity >= 1.25 x maintenance. Closing q of |base| lots at the mark frees q/|base| of
/// the maintenance requirement and costs at most the widest-band fee (LIQ_FEE_BPS << 2), so
/// q >= (1.25 mm - eq) / (notional x (1.25 mmr - worst fee) / |base|). Partial liquidation like Hyperliquid's: an account just
/// under maintenance loses a sliver instead of a fixed 25% chunk (the chunk stays as the cap per transaction). At least 1 lot.
pub(crate) fn liq_needed(eq: i128, mm: i128, ab: u64, px: u64, mmr_bps: u64) -> u64 {
    let worst_fee = (LIQ_FEE_BPS << (LIQ_BOOK_BAND_STEPS - 1)) as i128;
    let relief = mulf(ab as i128, px) * (5 * mmr_bps as i128 - 4 * worst_fee); // x 40000 per |base| lots
    let deficit = (5 * mm - 4 * eq).max(0) * 10000; // (1.25 mm - eq) x 40000
    if relief <= 0 {
        return u64::MAX;
    }
    u64::try_from((deficit * ab as i128 + relief - 1) / relief).unwrap_or(u64::MAX).max(1)
}

#[inline(always)]
pub(crate) fn liq_chunk(ab: u64) -> u64 {
    ((ab as u128 * LIQ_BOOK_CHUNK_BPS as u128 + 9999) / 10000).max(1) as u64
}

/// Liquidation against maker quotes, for markets (or moments) where the fast book holds the liquidity. Same rules as
/// liquidate_book: below maintenance, 25% chunks, fee to insurance, bankrupt remainder to insurance or UseAdl.
/// When nothing fills, the market has no shards and every approved maker's slab was passed, the position becomes
/// ADL-eligible (the fast book is provably empty within the band). Accounts with resting book orders go through liquidate_book.
/// accs: user(w), market(r), insurance(w), fast(w), slabs(r) x ns, [other markets]. data: tag, ns u8, max_qty u64
pub(crate) fn liquidate_fast(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() != 10 {
        return Err(err(E::BadData));
    }
    let (ns, max_qty) = (d[1] as usize, rd64(d, 2)?);
    if ns > FAST_MAKERS || a.len() < 4 + ns {
        return Err(err(E::BadData));
    }
    if collat::user_has_collat_flag(&a[0]) {
        return Err(err(E::BadAccount));
    }
    let (t, mut ext) = load_user_split(&a[0], pid)?;
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let ins: &mut Insurance = load(&a[2], pid, DISC_INS, INS_SIZE)?;
    let f: &mut FastBook = load_fast(&a[3], pid)?;
    let (tk, mk) = (key(&a[0]), key(&a[1]));
    if m.insurance != key(&a[2]) || f.market != mk {
        return Err(err(E::BadAccount));
    }
    home(t, m)?;
    let clk = clock()?;
    let nw: Now = (clk.slot, clk.unix_timestamp);
    let slot = clk.slot;
    if stale(m, nw) {
        return Err(err(E::Stale));
    }
    let mkts = &a[1..];
    claim_all(pid, t, &mut ext, &tk, &a[4 + ns..])?;
    settle_funding_all(pid, t, mkts)?;
    let pi = t.pos.iter().position(|p| p.market == mk).ok_or(err(E::NotLiquidatable))?;
    if t.pos[pi].flags & POS_ISO == 0 {
        maker_clear(pid, t, &tk, m, mkts)?;
    }
    let (eq, _, mut mm) = phealth(pid, t, pi, mkts, nw, true)?;
    if eq >= mm {
        return Err(err(E::NotLiquidatable));
    }
    let cancelled = cancel_all_judged(&a[4 + ns..], pid, &tk, t, &mut ext, pi)?;
    no_resting(t, pi)?;
    if cancelled > 0 {
        let (_, _, mm_post) = phealth(pid, t, pi, mkts, nw, false)?;
        mm = mm_post;
        if eq >= mm {
            return Err(err(E::NotLiquidatable));
        }
    }
    let b = t.pos[pi].base;
    if b == 0 {
        return Err(err(E::NotLiquidatable));
    }
    let ab = b.unsigned_abs();
    let px = mark(m);
    let bid = b < 0;
    let mut left = ab.min(max_qty).min(liq_chunk(ab)).min(liq_needed(eq, mm, ab, px, m.mmr_bps + band_bps(m)));
    if left == 0 {
        return Err(err(E::BadData));
    }
    // same price window as an ordinary take: a liquidation never reaches quotes a taker couldn't
    let band = quote_band(px);
    let (blo, bhi) = bound_range(m);
    let (lo, hi) = (px.saturating_sub(band).max(blo).max(1), (px + band).min(bhi));
    let opp = if bid { 1usize } else { 0usize };
    if (f.side != 0 && f.side != opp as u64 + 1) || !book_ok(m, &key(&a[3]), opp) {
        return Err(err(E::BadAccount));
    }
    let base_ix = (f.idx as usize) << 4 | opp << 3;
    let sside = if bid { SIDE_ASK } else { SIDE_BID };
    let fk = key(&a[3]);
    let bidx = find_book_index(pid, &a[4 + ns..], &mk, sside, Some(&fk))?;
    // Either every approved maker & opposite shard is passed directly, OR a fresh read-only `BookIndex` covers omitted ones.
    let (sl, cnt, unreg, passed_slabs) = collect_slabs(pid, f, &a[4..4 + ns], &tk, None, bidx.is_none(), false)?;
    let unregistered = unreg != 0;
    let base0 = long(t.pos[pi].base);
    let (mut filled, mut notional, mut worst_px) = (0u64, 0i128, 0u64);
    let hybrid = m.n_side[sside as usize] != 0;
    let (passed_sh, _) = if hybrid {
        if bidx.is_some() {
            passed_shards_mask(pid, &a[4 + ns..], &mk, sside)?
        } else {
            all_shards(pid, &a[4 + ns..], &mk, m, sside)?;
            (0, 0)
        }
    } else {
        (0, 0)
    };
    let taker_bps = TIERS[(t.tier as usize).min(TIERS.len() - 1)].0;
    let mut in_shards = 0i64;
    let mut shard_fill = 0u64;
    let mut step = 0u64;
    // resting orders and maker quotes fill best price first: before each maker level, the shards' orders strictly better than it
    // the shards' best price is read once and refreshed only after a shard fill (not before every maker level)
    let mut sbest: Option<u64> =
        if hybrid { best(&a[4 + ns..], pid, &mk, sside, m.oracle_px) } else { None };
    let mut shard_take =
        |t: &mut User, lim: u64, left: u64, sbest: &mut Option<u64>| -> Result<(u64, i128, u64), ProgramError> {
            let reach = match *sbest {
                Some(p) => {
                    if bid {
                        p <= lim
                    } else {
                        p >= lim
                    }
                }
                None => false,
            };
            if !reach {
                return Ok((0, 0, 0));
            }
            let lb = long(t.pos[pi].base);
            let tf = take(pid, &a[4 + ns..], &mk, m, t, &tk, pi, bid, lim, left, slot, taker_bps, STP_CANCEL_OLDEST)?;
            in_shards += long(t.pos[pi].base) - lb;
            shard_fill += tf.filled;
            *sbest = best(&a[4 + ns..], pid, &mk, sside, m.oracle_px);
            Ok((tf.filled, tf.notional, tf.worst_px))
        };
    let mut ev = FastEv::new(&tk, bid);
    // same rule as a take: maker quotes fill only while the price they are judged against is recent (resting orders still do)
    let aged = !(f.fast_px != 0 && slot <= f.fast_slot + spec::FAST_PX_MAX_SLOTS)
        && slot > m.oracle_slot + spec::FAST_GUARD_MAX_AGE_SLOTS;
    let mut levels = 0u32;
    while left > 0 && levels < spec::LIQ_FAST_MAX_LEVELS {
        let best = if aged {
            None
        } else {
            best_quote(f, &sl[..cnt], base_ix, opp, bid, slot, lo, hi, book_px(f, m, slot), true)
        }; // a liquidation fills next-price ladders too, at the book's price
        if hybrid {
            let lim = match best {
                Some((_, _, bp, _)) => {
                    if bid {
                        hi.min(bp)
                    } else {
                        lo.max(bp)
                    }
                }
                None => {
                    if bid {
                        hi
                    } else {
                        lo
                    }
                }
            };
            let (sf, sn, sw) = shard_take(t, lim, left, &mut sbest)?;
            track_worst(&mut worst_px, bid, sw);
            left -= sf;
            filled += sf;
            notional += sn;
            if left == 0 {
                break;
            }
        }
        let Some((bk, bl, bp, ba)) = best else { break };
        levels += 1;
        let (sp, mi) = sl[bk];
        let q = unsafe { &(*sp).quotes[base_ix + bl] };
        let fq = ba.min(left);
        track_worst(&mut worst_px, bid, bp);
        let nt = fill_maker(f, mi, q, opp << 3 | bl, bid, bp, fq, 0, m.funding_index)?;
        let sg: i128 = if bid { 1 } else { -1 };
        credit(t, pi, -sg * nt as i128)?;
        let ob = t.pos[pi].base;
        t.pos[pi].base = ob.checked_add(sg as i64 * fq as i64).ok_or(err(E::Math))?;
        t.pos[pi].cost = cost_after(ob, t.pos[pi].base, t.pos[pi].cost, sg * nt as i128)?;
        ev.push(bp, fq, (mi as u64) << 32 | q.gen as u64);
        filled += fq;
        notional += nt as i128;
        left -= fq;
    }
    ev.flush();
    // nothing within the quote band: the shards' orders further out, as a book liquidation would (10%, then 20%; each wider step
    // doubles the fee, a penalty to insurance)
    let lad = ((f.idx as usize) << 1 | opp).min(SLAB_LADDERS - 1);
    let signer_halted = signer_halted_ok(&f.px_signer, f.fast_slot, slot, m.oracle_px, m.oracle_slot);
    let ladders_off = f.px_signer != [0; 32]
        && !signer_halted
        && sl[..cnt].iter().any(|&(sp, _)| {
            let fr = (unsafe { (*sp).lad[lad].flags } >> spec::LADDER_FRESH_SHIFT) as u64;
            fr != 0 && (f.fast_px == 0 || slot > f.fast_slot + fr.min(spec::FAST_PX_MAX_SLOTS))
        });
    while filled == 0 && hybrid && !ladders_off && step + 1 < LIQ_BOOK_BAND_STEPS {
        step += 1;
        let band = (px as u128 * (LIQ_BOOK_BAND_BPS << step) as u128 / 10000) as u64;
        let lim = if bid { (px + band).min(bhi) } else { px.saturating_sub(band).max(blo).max(1) };
        let (sf, sn, sw) = shard_take(t, lim, left, &mut sbest)?;
        track_worst(&mut worst_px, bid, sw);
        left -= sf;
        filled += sf;
        notional += sn;
    }
    let px_fresh_now = f.fast_px != 0 && slot <= f.fast_slot + spec::FAST_PX_MAX_SLOTS;
    if let Some(idx) = bidx {
        verify_book_index_bound(
            idx,
            m,
            Some(f),
            sside,
            &tk,
            passed_sh,
            passed_slabs,
            worst_px,
            book_px(f, m, slot),
            slot,
            px_fresh_now,
            signer_halted,
            true,
            0,
        )?;
    }
    if filled == 0 {
        // no fill opens ADL only when the book really is empty: it has makers (a spare empty book proves nothing), all were
        // passed (checked above), and fresh-only ladders are not merely switched off for want of a current signed price
        let px_fresh = f.fast_px != 0 && slot <= f.fast_slot + spec::FAST_PX_MAX_SLOTS;
        if f.n == 0 || unregistered || (f.px_signer != [0; 32] && !px_fresh && !signer_halted) {
            return Err(err(E::NoFill));
        }
        // a market with shards too (all opposite shards were passed above): none may hold a live order a book liquidation could
        // still reach (its widest band, any better price; expired / off-band orders can never fill and don't count)
        if m.n_side[sside as usize] != 0 {
            let wide = (px as u128 * (LIQ_BOOK_BAND_BPS << (LIQ_BOOK_BAND_STEPS - 1)) as u128 / 10000) as u64;
            for x in a[4 + ns..].iter() {
                if !x.owned_by(pid) || disc_of(x) != DISC_SHARD {
                    continue;
                }
                let s: &Shard = load_ref(x, pid, DISC_SHARD, SHARD_SIZE)?;
                if s.market != mk || s.side != sside {
                    continue;
                }
                let live = s.orders[..s.n as usize].iter().any(|o| {
                    let p = eff(o, sside == SIDE_BID, m.oracle_px);
                    let gone = (o.expiry_slot != 0 && slot > o.expiry_slot)
                        || (o.band_bps != 0 && off_band(p, m.oracle_px, o.band_bps))
                        || p < blo
                        || p > bhi;
                    !gone
                        && o.owner != tk
                        && if sside == SIDE_BID { p >= px.saturating_sub(wide) } else { p <= px + wide }
                });
                if live {
                    return Err(err(E::NoFill));
                }
            }
        }
        // a fresh-only ladder switched off only because the stored signed price is older than its own window is not "empty"
        if ladders_off {
            return Err(err(E::NoFill));
        }
        t.pos[pi].flags = (t.pos[pi].flags & (POS_ISO | POS_PIN)) | spec::POS_FLAG_ADL_ELIGIBLE | (slot << 8);
        emit(&[&[spec::EVENTS_LIQ_NOFILL as u8], &tk, &slot.to_le_bytes()]);
        return Ok(());
    }
    f.oi_long_delta += long(t.pos[pi].base) - base0 - in_shards; // the shard part is booked on its shard by take()
    if filled > shard_fill {
        f.fills += 1;
    }
    let (eq2, _, _) = phealth(pid, t, pi, mkts, nw, false)?;
    let fee = bps_dn(notional, LIQ_FEE_BPS << step).min(eq2.max(0));
    credit(t, pi, -fee)?;
    pay_liq_fee(pid, &a[4 + ns..], &tk, m, ins, fee)?;
    if eq2 < 0 {
        if -eq2 > ins.balance.max(0) as i128 {
            return Err(err(E::UseAdl));
        }
        let closed = if t.pos[pi].flags & POS_ISO != 0 {
            t.pos[pi].base == 0
        } else {
            t.pos.iter().all(|p| p.base == 0 || p.flags & POS_ISO != 0)
        };
        if closed {
            ins.balance = i64c(ins.balance as i128 + eq2)?;
            credit(t, pi, -eq2)?;
        }
    }
    emit(&[&[EVENTS_LIQUIDATION as u8], &tk, &filled.to_le_bytes(), &px.to_le_bytes(), &[0u8; 32]]);
    gc_pos(t);
    Ok(())
}
