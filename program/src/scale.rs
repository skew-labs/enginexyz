//! Scalable account-light views (`UserExt` exact active-shard bitmap) and permissionless paged liquidity proofs
//! (`BookIndex`), removing the O(m.n_shards + f.n) Solana transaction account-limit ceiling from `complete_view`,
//! `all_shards`, and `collect_slabs(.., all = true)` without relaxing any anti-manipulation invariant.

use super::*;

// ==================== 1. UserExt: Exact Per-Market Active-Shard Bitmap ====================

/// Look up the exact 64-bit active-shard mask for `mk` inside `ext` (0 if absent).
#[inline(always)]
pub(crate) fn ext_mask_of(ext: &UserExt, mk: &Key) -> u64 {
    for i in 0..MAX_POS {
        if ext.markets[i] == *mk {
            return ext.shard_mask[i];
        }
    }
    0
}

/// Record that the user has an active resting order on `shard_no` of market `mk`.
#[inline(always)]
pub(crate) fn ext_mark_shard(ext: &mut UserExt, mk: &Key, shard_no: u64) {
    if shard_no >= 64 {
        return;
    }
    let bit = 1u64 << shard_no;
    let mut free = usize::MAX;
    for i in 0..MAX_POS {
        if ext.markets[i] == *mk {
            ext.shard_mask[i] |= bit;
            return;
        }
        if free == usize::MAX && (ext.markets[i] == [0; 32] || ext.shard_mask[i] == 0) {
            free = i;
        }
    }
    if free != usize::MAX {
        ext.markets[free] = *mk;
        ext.shard_mask[free] = bit;
    }
}

/// Clear all shard bits for `mk` (called once `pos.n_orders == 0`).
#[inline(always)]
pub(crate) fn ext_clear_market(ext: &mut UserExt, mk: &Key) {
    for i in 0..MAX_POS {
        if ext.markets[i] == *mk {
            ext.markets[i] = [0; 32];
            ext.shard_mask[i] = 0;
            return;
        }
    }
}

/// Pure shard-bit synchronization predicate (proved by Kani):
/// clears `shard_no` ONLY if `n_orders == 0` OR neither resting orders nor unclaimed ledger entries remain for `uk` on `s`.
#[inline(always)]
pub(crate) fn ext_sync_shard_pure(
    ext: &mut UserExt,
    mk: &Key,
    n_orders: u64,
    shard_no: u64,
    has_order: bool,
    has_ledger: bool,
) {
    if n_orders == 0 {
        ext_clear_market(ext, mk);
        return;
    }
    if shard_no >= 64 || has_order || has_ledger {
        return;
    }
    let bit = 1u64 << shard_no;
    for i in 0..MAX_POS {
        if ext.markets[i] == *mk {
            ext.shard_mask[i] &= !bit;
            if ext.shard_mask[i] == 0 {
                ext.markets[i] = [0; 32];
            }
            return;
        }
    }
}

/// Synchronize `ext` after `claim` / `cancel` on shard `s`.
#[inline(always)]
pub(crate) fn ext_sync_shard(ext: &mut UserExt, mk: &Key, n_orders: u64, uk: &Key, s: &Shard) {
    if n_orders == 0 {
        ext_clear_market(ext, mk);
        return;
    }
    if s.shard_no >= 64 {
        return;
    }
    let has_order = s.orders[..(s.n as usize).min(MAX_ORDERS)].iter().any(|o| o.owner == *uk);
    let has_ledger = s.ledger[..(s.nled as usize).min(MAX_LEDGER)].iter().any(|l| l.owner == *uk);
    ext_sync_shard_pure(ext, mk, n_orders, s.shard_no, has_order, has_ledger);
}

/// Upgrade an existing `User` account to `USER_EXT_SIZE` and initialize its exact active-shard bitmap (`IX_USER_ENABLE_EXT`).
/// If the user currently has resting orders (`p.n_orders != 0`), caller passes the user's markets and all shards of those
/// markets once so `complete_view` proves completeness and populates the exact initial `shard_mask`.
/// accs: user(w), [optional markets(r) and shards(r) if any p.n_orders != 0]
pub(crate) fn user_enable_ext(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.is_empty() || !a[0].owned_by(pid) || !a[0].is_writable() || disc_of(&a[0]) != DISC_USER {
        return Err(err(E::BadAccount));
    }
    if a[0].data_len() < USER_EXT_SIZE {
        a[0].resize(USER_EXT_SIZE)?;
    }
    if user_ext_ref(&a[0], pid).is_some() {
        return Ok(()); // already enabled (idempotent)
    }
    let uk = key(&a[0]);
    // Collect active markets and validate full shard set if user currently has resting orders.
    let mut active_mkts = [[0u8; 32]; MAX_POS];
    let mut active_masks = [0u64; MAX_POS];
    let mut n_active = 0usize;
    {
        let u: &User = load_ref(&a[0], pid, DISC_USER, USER_SIZE)?;
        let has_resting = u.pos.iter().any(|p| p.market != [0; 32] && p.n_orders != 0);
        if has_resting {
            // Legacy full-shard completeness proof before trusting the initial bitmap.
            complete_view(pid, u, None, &uk, &a[1..], None)?;
            for p in u.pos.iter() {
                if p.market == [0; 32] {
                    break;
                }
                if p.n_orders == 0 {
                    continue;
                }
                let mut mask = 0u64;
                for x in a[1..].iter() {
                    if !x.owned_by(pid) || disc_of(x) != DISC_SHARD {
                        continue;
                    }
                    let s: &Shard = load_ref(x, pid, DISC_SHARD, SHARD_SIZE)?;
                    if s.market != p.market || s.shard_no >= 64 {
                        continue;
                    }
                    let has_o = s.orders[..(s.n as usize).min(MAX_ORDERS)].iter().any(|o| o.owner == uk);
                    let has_l = s.ledger[..(s.nled as usize).min(MAX_LEDGER)].iter().any(|l| l.owner == uk);
                    if has_o || has_l {
                        mask |= 1u64 << s.shard_no;
                    }
                }
                if mask != 0 && n_active < MAX_POS {
                    active_mkts[n_active] = p.market;
                    active_masks[n_active] = mask;
                    n_active += 1;
                }
            }
        }
    }
    let ext = user_ext_raw_mut(&a[0], pid)?;
    ext.markets = [[0u8; 32]; MAX_POS];
    ext.shard_mask = [0u64; MAX_POS];
    for i in 0..n_active {
        ext.markets[i] = active_mkts[i];
        ext.shard_mask[i] = active_masks[i];
    }
    ext.magic = USER_EXT_MAGIC;
    Ok(())
}

// ==================== 2. BookIndex: Permissionless Paged Liquidity & Emptiness Proof ====================

/// Pure anti-manipulation price bound for an omitted shard or slab (proved by Kani):
/// - Rejects if `cur_px == 0`, `ref_px == 0`, or price drifted beyond `BOOK_INDEX_MAX_DRIFT_BPS` since scan.
/// - When `worst_px == 0` (ADL emptiness proof): omitted account MUST have `omitted_best == 0`.
/// - When `worst_px != 0`: omitted account's best price (conservatively shifted by `|cur_px - ref_px|` in the
///   omitted account's favor to cover pegged orders/quotes) MUST NOT be strictly better than `worst_px`.
#[inline(always)]
pub(crate) fn index_omitted_price_safe(
    bid: bool,
    worst_px: u64,
    omitted_best: u64,
    cur_px: u64,
    ref_px: u64,
) -> bool {
    if cur_px == 0 || ref_px == 0 || moved(cur_px, ref_px, spec::BOOK_INDEX_MAX_DRIFT_BPS) {
        return false;
    }
    if worst_px == 0 {
        return omitted_best == 0;
    }
    if omitted_best == 0 {
        return true;
    }
    let drift = cur_px.abs_diff(ref_px);
    if bid {
        // Buyer hitting asks: lower ask is better; omitted ask could shift down by `drift`.
        worst_px <= omitted_best.saturating_sub(drift)
    } else {
        // Seller hitting bids: higher bid is better; omitted bid could shift up by `drift`.
        worst_px >= omitted_best.saturating_add(drift)
    }
}

/// Pure coverage & freshness check for a `BookIndex` proof (proved by Kani).
#[inline(always)]
pub(crate) fn index_coverage_ok(
    passed_shards: u64,
    known_shards: u64,
    n_side: u64,
    passed_slabs: u64,
    known_slabs: u64,
    n_slabs: u64,
) -> bool {
    if n_side > BOOK_INDEX_CAP as u64 || n_slabs > BOOK_INDEX_CAP as u64 {
        return false;
    }
    if (passed_shards | known_shards).count_ones() as u64 != n_side {
        return false;
    }
    let all_slabs = if n_slabs == 0 {
        0
    } else if n_slabs == 64 {
        u64::MAX
    } else {
        (1u64 << n_slabs) - 1
    };
    ((passed_slabs | known_slabs) & all_slabs) == all_slabs
}

/// Initialize a `BookIndex` for one side (`0` = bids / sells hit, `1` = asks / buys hit) of a market (`IX_BOOK_INDEX_INIT`).
/// accs: payer(s), market(r), book_index(w, zeroed), [optional fast_book(r)]. data: tag u8, side u8
pub(crate) fn book_index_init(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() < 2 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let side = d[1] as u64;
    if side > 1 {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[1]);
    if !a[2].owned_by(pid) || !a[2].is_writable() || a[2].data_len() < BOOK_INDEX_SIZE || disc_of(&a[2]) != 0 {
        return Err(err(E::BadAccount));
    }
    let mut fb_key = m.fast_book[side as usize];
    if a.len() >= 4 {
        let f: &FastBook = load_fast_ref(&a[3], pid)?;
        if f.market != mk || (f.side != 0 && f.side != side + 1) || !book_ok(m, &key(&a[3]), side as usize) {
            return Err(err(E::BadAccount));
        }
        fb_key = key(&a[3]);
    }
    let idx: &mut BookIndex = load_init(&a[2], pid, BOOK_INDEX_SIZE)?;
    idx.disc = DISC_BOOK_INDEX;
    idx.market = mk;
    idx.fast_book = fb_key;
    idx.side = side;
    Ok(())
}

/// Compute the best live effective price on a single resting shard `s` at `slot` within `[blo, bhi]`
/// (skipping expired and off-band orders). Returns 0 if no live order exists.
pub(crate) fn shard_best_live_px(s: &Shard, oracle: u64, slot: u64, blo: u64, bhi: u64) -> u64 {
    let bid_side = s.side == SIDE_BID;
    let mut best = 0u64;
    for i in 0..(s.n as usize).min(MAX_ORDERS) {
        let o = &s.orders[i];
        if o.qty == 0 || (o.expiry_slot != 0 && slot > o.expiry_slot) {
            continue;
        }
        let p = eff(o, bid_side, oracle);
        if p == 0 || p < blo || p > bhi || (o.band_bps != 0 && off_band(p, oracle, o.band_bps)) {
            continue;
        }
        if best == 0 || (bid_side && p > best) || (!bid_side && p < best) {
            best = p;
        }
    }
    best
}

/// Permissionless read-only paged scan (`IX_BOOK_INDEX_SCAN`): updates `BookIndex` with the live best price
/// of any subset of shards and/or approved slabs passed in `a[2..]`, without ever taking write locks on shards,
/// slabs, market, or FastBook.
/// accs: market(r), book_index(w), [optional fast_book(r)], [shards(r)...], [slabs(r)...]
pub(crate) fn book_index_scan(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 2 {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[0], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[0]);
    let idx: &mut BookIndex = load(&a[1], pid, DISC_BOOK_INDEX, BOOK_INDEX_SIZE)?;
    if idx.market != mk || idx.side > 1 {
        return Err(err(E::BadAccount));
    }
    let slot = clock()?.slot;
    let opp = idx.side as usize;
    let bid_taker = idx.side == SIDE_ASK;
    let px0 = mark(m);
    let (blo, bhi) = bound_range(m);
    let band = quote_band(px0);
    let (q_lo, q_hi) = (px0.saturating_sub(band).max(blo).max(1), (px0 + band).min(bhi));

    // Optional FastBook scan (read-only)
    let mut cur_px = m.oracle_px;
    if let Some(fx) = a[2..].iter().find(|x| x.owned_by(pid) && is_fast_disc(disc_of(x))) {
        let fk = key(fx);
        let f: &FastBook = load_fast_ref(fx, pid)?;
        if f.market != mk || (f.side != 0 && f.side != idx.side + 1) || !book_ok(m, &fk, opp) {
            return Err(err(E::BadAccount));
        }
        idx.fast_book = fk;
        cur_px = book_px(f, m, slot);
        let signed_fresh = f.fast_px != 0 && slot <= f.fast_slot.saturating_add(spec::FAST_PX_MAX_SLOTS);
        let n = (f.n as usize).min(FAST_MAKERS);
        let base_ix = (f.idx as usize) << 4 | opp << 3;
        let lad_ix = (base_ix >> 3).min(SLAB_LADDERS - 1);
        let reg_ix = (f.idx as usize).min(SLAB_IDX - 1);
        for x in a[2..].iter() {
            if !x.owned_by(pid) || disc_of(x) != DISC_SLAB {
                continue;
            }
            let s: &Slab = load_ref(x, pid, DISC_SLAB, SLAB_SIZE)?;
            let sk = key(x);
            let Some(mi) = f.makers[..n].iter().position(|e| e.slab == sk) else {
                return Err(err(E::BadAccount));
            };
            let bit = 1u64 << mi;
            idx.known_slabs |= bit;
            if s.idx_market[reg_ix] != mk {
                idx.unreg_slabs |= bit;
                idx.next_slabs &= !bit;
                idx.fresh_slabs &= !bit;
                idx.slab_best[mi] = 0;
                idx.slab_slot[mi] = slot;
                idx.slab_ref_px[mi] = cur_px;
                continue;
            }
            idx.unreg_slabs &= !bit;
            if s.kill != 0 {
                idx.next_slabs &= !bit;
                idx.fresh_slabs &= !bit;
                idx.slab_best[mi] = 0;
                idx.slab_slot[mi] = slot;
                idx.slab_ref_px[mi] = cur_px;
                continue;
            }
            let lflags = s.lad[lad_ix].flags;
            if lflags & spec::LADDER_NEXT != 0 {
                idx.next_slabs |= bit;
            } else {
                idx.next_slabs &= !bit;
            }
            if (lflags >> spec::LADDER_FRESH_SHIFT) != 0 {
                idx.fresh_slabs |= bit;
            } else {
                idx.fresh_slabs &= !bit;
            }
            let c = slab_first(f, s as *const Slab, mi, base_ix, opp, bid_taker, slot, q_lo, q_hi, 0, cur_px, signed_fresh, false);
            idx.slab_best[mi] = c.0;
            idx.slab_slot[mi] = slot;
            idx.slab_ref_px[mi] = cur_px;
        }
    }
    idx.ref_px = cur_px;

    // Resting shards scan (read-only)
    for x in a[2..].iter() {
        if !x.owned_by(pid) || disc_of(x) != DISC_SHARD {
            continue;
        }
        let s: &Shard = load_ref(x, pid, DISC_SHARD, SHARD_SIZE)?;
        if s.market != mk {
            continue;
        }
        if s.shard_no >= BOOK_INDEX_CAP as u64 {
            return Err(err(E::MissingShards));
        }
        let sno = s.shard_no as usize;
        if s.side != idx.side {
            // Shard moved to opposite side via shard_move: evict any stale bit from this side's index
            idx.known_shards &= !(1u64 << sno);
            idx.shard_best[sno] = 0;
            idx.shard_slot[sno] = 0;
            idx.shard_ref_px[sno] = 0;
            continue;
        }
        idx.known_shards |= 1u64 << sno;
        idx.shard_best[sno] = shard_best_live_px(s, m.oracle_px, slot, blo, bhi);
        idx.shard_slot[sno] = slot;
        idx.shard_ref_px[sno] = m.oracle_px;
    }
    Ok(())
}

/// Find a matching read-only `BookIndex` among `a` for `(mk, side, optional fb_key)`.
pub(crate) fn find_book_index<'a>(
    pid: &Address,
    a: &'a [AccountView],
    mk: &Key,
    side: u64,
    fb_key: Option<&Key>,
) -> Result<Option<&'a BookIndex>, ProgramError> {
    for x in a {
        if !x.owned_by(pid) || disc_of(x) != DISC_BOOK_INDEX {
            continue;
        }
        let idx: &BookIndex = load_ref(x, pid, DISC_BOOK_INDEX, BOOK_INDEX_SIZE)?;
        if idx.market != *mk || idx.side != side {
            continue;
        }
        if let Some(fk) = fb_key {
            if idx.fast_book != *fk {
                return Err(err(E::BadAccount));
            }
        }
        return Ok(Some(idx));
    }
    Ok(None)
}

/// Collect the deduplicated bitmask of passed shards for `(mk, side)` (`shard_no < 64`) and their count.
pub(crate) fn passed_shards_mask(
    pid: &Address,
    a: &[AccountView],
    mk: &Key,
    side: u64,
) -> Result<(u64, u64), ProgramError> {
    let mut seen = [0u64; 4];
    let mut mask = 0u64;
    let mut cnt = 0u64;
    for x in a {
        if !x.owned_by(pid) || disc_of(x) != DISC_SHARD {
            continue;
        }
        let s: &Shard = load_ref(x, pid, DISC_SHARD, SHARD_SIZE)?;
        if s.market != *mk || s.side != side {
            continue;
        }
        mark_seen(&mut seen, s.shard_no)?;
        if s.shard_no < 64 {
            mask |= 1u64 << s.shard_no;
        }
        cnt += 1;
    }
    Ok((mask, cnt))
}

/// Verify that every shard on `side` and (if `fast` is `Some`) every approved slab on `fast` omitted from
/// the execution transaction was freshly verified in `idx` and offered NO price better than `worst_px`
/// (or was empty when `worst_px == 0` for ADL).
#[allow(clippy::too_many_arguments)]
pub(crate) fn verify_book_index_bound(
    idx: &BookIndex,
    m: &Market,
    fast: Option<&FastBook>,
    side: u64,
    skip_user: &Key,
    passed_shards: u64,
    passed_slabs: u64,
    worst_px: u64,
    cur_px: u64,
    slot: u64,
    px_fresh: bool,
    signer_halted: bool,
    armed: bool,
    nx_px: u64,
) -> ProgramResult {
    let bid = side == SIDE_ASK;
    let n_side = m.n_side[side as usize];
    let n_slabs = fast.map_or(0, |f| f.n.min(FAST_MAKERS as u64));
    if !index_coverage_ok(passed_shards, idx.known_shards, n_side, passed_slabs, idx.known_slabs, n_slabs) {
        return Err(err(E::MissingShards));
    }

    // Check every omitted shard
    let omitted_shards = idx.known_shards & !passed_shards;
    let mut rem = omitted_shards;
    while rem != 0 {
        let j = rem.trailing_zeros() as usize;
        rem &= rem - 1;
        if slot > idx.shard_slot[j].saturating_add(spec::BOOK_INDEX_MAX_AGE_SLOTS) {
            return Err(err(E::MissingShards));
        }
        if !index_omitted_price_safe(bid, worst_px, idx.shard_best[j], m.oracle_px, idx.shard_ref_px[j]) {
            return Err(err(E::MissingShards));
        }
    }

    // Check every omitted approved slab
    if let Some(f) = fast {
        let all_slabs = if n_slabs == 0 {
            0
        } else if n_slabs == 64 {
            u64::MAX
        } else {
            (1u64 << n_slabs) - 1
        };
        let omitted_slabs = all_slabs & !passed_slabs;
        let mut srem = omitted_slabs;
        while srem != 0 {
            let mi = srem.trailing_zeros() as usize;
            srem &= srem - 1;
            if f.makers[mi].user == *skip_user {
                continue; // user cannot self-trade against own slab
            }
            if slot > idx.slab_slot[mi].saturating_add(spec::BOOK_INDEX_MAX_AGE_SLOTS) {
                return Err(err(E::MissingShards));
            }
            let is_next = (idx.next_slabs >> mi) & 1 != 0;
            if !armed && is_next {
                return Err(err(E::NotTriggered));
            }
            if worst_px == 0 {
                // ADL emptiness proof: cannot omit an unregistered slab or a paused fresh-only ladder (unless signer halted)
                if (idx.unreg_slabs >> mi) & 1 != 0 {
                    return Err(err(E::NoFill));
                }
                if f.px_signer != [0; 32] && !px_fresh && !signer_halted && (idx.fresh_slabs >> mi) & 1 != 0 {
                    return Err(err(E::NoFill));
                }
            }
            let cmp_px = if armed && is_next && nx_px != 0 { nx_px } else { cur_px };
            if !index_omitted_price_safe(bid, worst_px, idx.slab_best[mi], cmp_px, idx.slab_ref_px[mi]) {
                return Err(err(E::MissingShards));
            }
        }
    }
    Ok(())
}

/// Helper to merge a single fill price into a running `worst_px` tracker.
#[inline(always)]
pub(crate) fn track_worst(worst: &mut u64, bid: bool, px: u64) {
    if px == 0 {
        return;
    }
    if *worst == 0 || (bid && px > *worst) || (!bid && px < *worst) {
        *worst = px;
    }
}
