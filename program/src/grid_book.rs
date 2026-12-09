//! Monotonic 2-Tier Bitmap + Modulo Tick Ring + MM In-Place ReplaceGrid (`GridBook` v3)
//!
//! Eliminates SBF tree-traversal cache misses and rebalancing CU completely:
//! - 2-Tier Monotonic Bitmap (`[u64; 4]` L1 + `[u64; 256]` L2 = 2,080 B per side)
//!   indexed by `rel_tick = raw_tick - window_base_tick` (0..16,384).
//! - O(1) Best Bid (`leading_zeros()` x2) & Best Ask (`trailing_zeros()` x2) with zero wrap-around branches.
//! - Modulo Tick Ring (`[TickLevel; 16384]` = 512 KB) indexed by `slot = raw_tick & 16383`:
//!   window shifts only `copy_within` the 2 KB L2 bitmaps (~200 CU, ZERO `memcpy` on the 512 KB ring).
//! - MM-dedicated `IX_GRID_REPLACE` (84 B fixed payload): permanently reserves 16 slots per MM
//!   (`orders[mm_idx*16 .. (mm_idx+1)*16]`), atomically overwrites 8 Bid + 8 Ask levels in-place,
//!   and preserves FIFO queue priority on in-place size-down (`new_tick == old_tick && new_lots <= old_lots`).
//!
//! NOTE (Kubernetes "Space Shuttle" Rule):
//! Like the well-known Kubernetes controller warning — do not "simplify" this matching engine;
//! it is a space shuttle and it needs to keep flying. Inside Solana's 32 KB non-freeable heap
//! and 4 KB stack frames, this loop enforces pre/post-trade solvency, zero-write-lock maker
//! accounting, free-list recycling, and strict NBBO priority across `GridBook` resting orders and
//! `PegBook` parametric curves. Any edit must pass `program-tests/` (`grid_book`, `peg_book`,
//! `unified_account`, `ottersec_wave3`) and `diff-build.sh` before touching on-chain bytecode.

use super::*;

pub const DISC_GRID_BOOK: u64 = 0x5045525047524944; // "PERPGRID"
pub const RING_SIZE: usize = 1_024; // 2^10 ticks (±512 ticks around auto-shifting window)
pub const RING_MASK: usize = RING_SIZE - 1;
pub const L2_WORDS: usize = 16; // 16 * 64 = 1,024
pub const L1_WORDS: usize = 1; // 1 * 64 >= 16 (single-instruction L1!)
pub const MAX_MMS: usize = 8;
pub const MM_SLOTS: usize = 16; // 8 bids (0..8) + 8 asks (8..16)
pub const MM_RESERVED: usize = MAX_MMS * MM_SLOTS; // 128
pub const GRID_MAX_ORDERS: usize = 512; // 0..128 MM reserved, 128..512 general limit pool
pub const GRID_MAKER_LEDGER: usize = 32;
pub const NO_NODE: u32 = u32::MAX;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TickLevel {
    pub head: u32,
    pub tail: u32,
    pub order_count: u32,
    pub side: u32, // 0 = bid, 1 = ask
    pub total_lots: u64,
    pub raw_tick: u64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct GridOrder {
    pub owner: Key,      // 32 B (User PDA key)
    pub raw_tick: u64,   // 8 B
    pub lots: u64,       // 8 B (0 == inactive/empty)
    pub prev: u32,       // 4 B (doubly-linked FIFO queue)
    pub next: u32,       // 4 B
    pub side: u16,       // 2 B (0 = bid, 1 = ask)
    pub mm_idx: u16,     // 2 B (0..15 for MM slot, 0xFFFF for general resting order)
    pub active: u32,     // 4 B (1 = live, 0 = empty)
} // 64 B

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MmFillEntry {
    pub authority: Key,  // 32 B
    pub user: Key,       // 32 B
    pub base_delta: i64, // 8 B (+long, -short)
    pub quote_delta: i64,// 8 B (+cash received, -cash paid)
    pub rebate_acc: i64, // 8 B
    pub fund_acc: i64,   // 8 B
} // 96 B

#[repr(C)]
#[derive(Clone, Copy)]
pub struct MakerLedgerEntry {
    pub user: Key,
    pub base_delta: i64,
    pub quote_delta: i64,
    pub rebate_acc: i64,
    pub fund_acc: i64,
} // 64 B

#[repr(C)]
pub struct GridBook {
    pub disc: u64,
    pub market: Key,
    pub window_base_tick: u64,
    pub center_tick: u64,
    pub seq: u64,
    pub n_mms: u64,
    pub free_head: u32,
    pub free_init: u32,
    pub oi_long_delta: i64,
    pub fee_accum: i64,
    pub last_fill_px: u64,
    pub last_fill_slot: u64,
    // Monotonic 2-Tier Bitmaps (2,080 B per side)
    pub bid_l1: [u64; L1_WORDS],
    pub bid_l2: [u64; L2_WORDS],
    pub ask_l1: [u64; L1_WORDS],
    pub ask_l2: [u64; L2_WORDS],
    // MM fill accumulators + owner metadata (no taker write-lock on MM User accounts!)
    pub mms: [MmFillEntry; MAX_MMS],
    pub ledger: [MakerLedgerEntry; GRID_MAKER_LEDGER],
    // 512 KB Modulo Tick Ring (`slot = raw_tick & 16383`)
    pub levels: [TickLevel; RING_SIZE],
    // Fixed-size order slab (0..256 = MM reserved 16x16, 256..2048 = general limit pool)
    pub orders: [GridOrder; GRID_MAX_ORDERS],
}

pub const GRID_BOOK_SIZE: usize = core::mem::size_of::<GridBook>();

// ═══════════════════════════════════════════════════════════════════════════
// BITMAP PRIMITIVES (O(1) BRANCHLESS, ZERO WRAP-AROUND)
// ═══════════════════════════════════════════════════════════════════════════

#[inline(always)]
fn bm_set(l1: &mut [u64; L1_WORDS], l2: &mut [u64; L2_WORDS], rel: usize) {
    let w2 = rel >> 6;
    let b2 = rel & 63;
    l2[w2] |= 1u64 << b2;
    let w1 = w2 >> 6;
    let b1 = w2 & 63;
    l1[w1] |= 1u64 << b1;
}

#[inline(always)]
fn bm_clear(l1: &mut [u64; L1_WORDS], l2: &mut [u64; L2_WORDS], rel: usize) {
    let w2 = rel >> 6;
    let b2 = rel & 63;
    l2[w2] &= !(1u64 << b2);
    if l2[w2] == 0 {
        let w1 = w2 >> 6;
        let b1 = w2 & 63;
        l1[w1] &= !(1u64 << b1);
    }
}

/// O(1) Best Bid: two `leading_zeros()` instructions, zero wrap-around branches!
#[inline(always)]
pub(crate) fn best_bid_rel(l1: &[u64; L1_WORDS], l2: &[u64; L2_WORDS]) -> Option<usize> {
    let mut i = L1_WORDS;
    while i > 0 {
        i -= 1;
        let w1 = l1[i];
        if w1 != 0 {
            let b1 = 63 - (w1.leading_zeros() as usize);
            let w2_idx = (i << 6) | b1;
            let w2 = l2[w2_idx];
            if w2 != 0 {
                let b2 = 63 - (w2.leading_zeros() as usize);
                return Some((w2_idx << 6) | b2);
            }
        }
    }
    None
}

/// O(1) Best Ask: two `trailing_zeros()` instructions, zero wrap-around branches!
#[inline(always)]
pub(crate) fn best_ask_rel(l1: &[u64; L1_WORDS], l2: &[u64; L2_WORDS]) -> Option<usize> {
    let mut i = 0usize;
    while i < L1_WORDS {
        let w1 = l1[i];
        if w1 != 0 {
            let b1 = w1.trailing_zeros() as usize;
            let w2_idx = (i << 6) | b1;
            let w2 = l2[w2_idx];
            if w2 != 0 {
                let b2 = w2.trailing_zeros() as usize;
                return Some((w2_idx << 6) | b2);
            }
        }
        i += 1;
    }
    None
}

#[inline(always)]
fn rebuild_l1(l1: &mut [u64; L1_WORDS], l2: &[u64; L2_WORDS]) {
    let mut w1 = 0usize;
    while w1 < L1_WORDS {
        let mut mask = 0u64;
        let base = w1 << 6;
        let lim = if L2_WORDS > base { (L2_WORDS - base).min(64) } else { 0 };
        let mut b = 0usize;
        while b < lim {
            if l2[base + b] != 0 {
                mask |= 1u64 << b;
            }
            b += 1;
        }
        l1[w1] = mask;
        w1 += 1;
    }
}

/// Zero-`memcpy` Window Shift (~200 CU): shifts ONLY the 2 KB L2 bitmaps in 64-tick word increments!
/// The 512 KB `levels` Modulo Tick Ring needs ZERO memory copies (`slot = raw_tick & 16383`).
pub(crate) fn shift_window_words(gb: &mut GridBook, word_delta: i64) {
    if word_delta == 0 {
        return;
    }
    if word_delta > 0 {
        let full_words = word_delta as usize;
        if full_words >= L2_WORDS {
            gb.bid_l2.fill(0);
            gb.ask_l2.fill(0);
        } else {
            gb.bid_l2.copy_within(full_words..L2_WORDS, 0);
            gb.ask_l2.copy_within(full_words..L2_WORDS, 0);
            for k in (L2_WORDS - full_words)..L2_WORDS {
                gb.bid_l2[k] = 0;
                gb.ask_l2[k] = 0;
            }
        }
        gb.window_base_tick = gb.window_base_tick.saturating_add((full_words as u64) * 64);
    } else {
        let full_words = (-word_delta) as usize;
        let tick_shift = (full_words as u64) * 64;
        if tick_shift > gb.window_base_tick {
            return;
        }
        let s = full_words.min(L2_WORDS);
        if s >= L2_WORDS {
            gb.bid_l2.fill(0);
            gb.ask_l2.fill(0);
        } else {
            gb.bid_l2.copy_within(0..(L2_WORDS - s), s);
            gb.ask_l2.copy_within(0..(L2_WORDS - s), s);
            for k in 0..s {
                gb.bid_l2[k] = 0;
                gb.ask_l2[k] = 0;
            }
        }
        gb.window_base_tick -= tick_shift;
    }
    rebuild_l1(&mut gb.bid_l1, &gb.bid_l2);
    rebuild_l1(&mut gb.ask_l1, &gb.ask_l2);
}

#[inline(always)]
fn maybe_recenter(gb: &mut GridBook, anchor_tick: u64) {
    if anchor_tick == 0 {
        return;
    }
    let rel = anchor_tick.saturating_sub(gb.window_base_tick);
    // Keep anchor comfortably inside [256 .. 768]; shift by 64-tick words (~80 CU)
    const MARGIN: u64 = (RING_SIZE as u64) / 4;
    if anchor_tick < gb.window_base_tick + MARGIN || rel > (RING_SIZE as u64 - MARGIN) {
        let target_base = anchor_tick.saturating_sub((RING_SIZE as u64) / 2) & !63u64;
        let diff_ticks = target_base as i64 - gb.window_base_tick as i64;
        let word_delta = diff_ticks / 64;
        if word_delta != 0 {
            shift_window_words(gb, word_delta);
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════
// O(1) FIFO LINKED-LIST & MODULO TICK RING OPERATIONS
// ═══════════════════════════════════════════════════════════════════════════

#[inline(always)]
fn link_order_tail(gb: &mut GridBook, ord_idx: u32, raw_tick: u64, side: u16, lots: u64) -> ProgramResult {
    if raw_tick < gb.window_base_tick {
        return Err(err(E::BadData));
    }
    let rel = (raw_tick - gb.window_base_tick) as usize;
    if rel >= RING_SIZE {
        return Err(err(E::BadData));
    }
    let slot = (raw_tick as usize) & RING_MASK;
    let lv = &mut gb.levels[slot];
    // Never overwrite a live modulo-aliased or opposite-side tick level (D-H3).
    if lv.order_count != 0 && (lv.raw_tick != raw_tick || lv.side != side as u32) {
        return Err(err(E::BadData));
    }
    if lv.order_count == 0 {
        lv.head = NO_NODE;
        lv.tail = NO_NODE;
        lv.order_count = 0;
        lv.total_lots = 0;
        lv.raw_tick = raw_tick;
        lv.side = side as u32;
    }
    let old_tail = lv.tail;
    if old_tail == NO_NODE {
        lv.head = ord_idx;
        lv.tail = ord_idx;
    } else {
        lv.tail = ord_idx;
        gb.orders[old_tail as usize].next = ord_idx;
    }
    lv.order_count += 1;
    lv.total_lots = lv.total_lots.saturating_add(lots);

    let o = &mut gb.orders[ord_idx as usize];
    o.raw_tick = raw_tick;
    o.lots = lots;
    o.side = side;
    o.prev = old_tail;
    o.next = NO_NODE;
    o.active = 1;

    if side == 0 {
        bm_set(&mut gb.bid_l1, &mut gb.bid_l2, rel);
    } else {
        bm_set(&mut gb.ask_l1, &mut gb.ask_l2, rel);
    }
    Ok(())
}

#[inline(always)]
fn unlink_order(gb: &mut GridBook, ord_idx: u32) {
    let o = gb.orders[ord_idx as usize];
    if o.active == 0 {
        return;
    }
    let raw_tick = o.raw_tick;
    let slot = (raw_tick as usize) & RING_MASK;
    let prev = o.prev;
    let next = o.next;

    if prev != NO_NODE {
        gb.orders[prev as usize].next = next;
    }
    if next != NO_NODE {
        gb.orders[next as usize].prev = prev;
    }

    let lv = &mut gb.levels[slot];
    if lv.raw_tick == raw_tick && lv.side == o.side as u32 {
        if lv.head == ord_idx {
            lv.head = next;
        }
        if lv.tail == ord_idx {
            lv.tail = prev;
        }
        lv.order_count = lv.order_count.saturating_sub(1);
        lv.total_lots = lv.total_lots.saturating_sub(o.lots);
        if lv.order_count == 0 || lv.total_lots == 0 {
            lv.head = NO_NODE;
            lv.tail = NO_NODE;
            lv.order_count = 0;
            lv.total_lots = 0;
            if raw_tick >= gb.window_base_tick {
                let rel = (raw_tick - gb.window_base_tick) as usize;
                if rel < RING_SIZE {
                    if o.side == 0 {
                        bm_clear(&mut gb.bid_l1, &mut gb.bid_l2, rel);
                    } else {
                        bm_clear(&mut gb.ask_l1, &mut gb.ask_l2, rel);
                    }
                }
            }
        }
    }

    let om = &mut gb.orders[ord_idx as usize];
    om.active = 0;
    om.lots = 0;
    om.prev = NO_NODE;
    om.next = NO_NODE;
}

fn credit_general_maker(gb: &mut GridBook, owner: Key, base_d: i64, quote_d: i64, rebate: i64, fidx: i64) -> ProgramResult {
    let mut free_i: Option<usize> = None;
    let mut i = 0usize;
    while i < GRID_MAKER_LEDGER {
        let e = &mut gb.ledger[i];
        if e.user == owner {
            e.base_delta = e.base_delta.checked_add(base_d).ok_or(err(E::Math))?;
            e.quote_delta = e.quote_delta.checked_add(quote_d).ok_or(err(E::Math))?;
            e.rebate_acc = e.rebate_acc.checked_add(rebate).ok_or(err(E::Math))?;
            e.fund_acc = fund_acc(e.fund_acc, base_d, fidx)?;
            return Ok(());
        }
        if free_i.is_none() && e.user == [0; 32] {
            free_i = Some(i);
        }
        i += 1;
    }
    let idx = free_i.ok_or(err(E::Ledger))?;
    let e = &mut gb.ledger[idx];
    e.user = owner;
    e.base_delta = base_d;
    e.quote_delta = quote_d;
    e.rebate_acc = rebate;
    e.fund_acc = fund_acc(0, base_d, fidx)?;
    Ok(())
}

// ═══════════════════════════════════════════════════════════════════════════
// INSTRUCTIONS (IX 99 .. 105)
// ═══════════════════════════════════════════════════════════════════════════

/// IX_GRID_INIT (99): [admin_signer, market, grid_book], data = [window_center_tick: u64]
pub(crate) fn grid_init(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 {
        return Err(err(E::BadAccount));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    if !auth(pid, &m.admin, a) {
        return Err(err(E::BadAccount));
    }
    let center = if d.len() >= 8 { rd64(d, 0)? } else { m.oracle_px.max(1) };
    let gb: &mut GridBook = load_init(&a[2], pid, GRID_BOOK_SIZE)?;
    gb.disc = DISC_GRID_BOOK;
    gb.market = key(&a[1]);
    gb.center_tick = center;
    gb.window_base_tick = center.saturating_sub((RING_SIZE as u64) / 2) & !63u64;
    gb.free_head = NO_NODE;
    gb.free_init = MM_RESERVED as u32;
    Ok(())
}

/// IX_GRID_REGISTER_MM (100): [admin_signer, market, grid_book, mm_authority, mm_user], data = [mm_idx: u8]
pub(crate) fn grid_register_mm(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 5 || d.is_empty() {
        return Err(err(E::BadAccount));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    if !auth(pid, &m.admin, a) {
        return Err(err(E::BadAccount));
    }
    let gb: &mut GridBook = load(&a[2], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
    if gb.market != key(&a[1]) {
        return Err(err(E::BadAccount));
    }
    let mm_idx = d[0] as usize;
    if mm_idx >= MAX_MMS {
        return Err(err(E::BadData));
    }
    let u: &User = load_ref(&a[4], pid, DISC_USER, USER_SIZE)?;
    let mm_auth = key(&a[3]);
    let mm_user = key(&a[4]);
    if u.authority != mm_auth {
        return Err(err(E::BadAccount));
    }
    gb.mms[mm_idx].authority = mm_auth;
    gb.mms[mm_idx].user = mm_user;
    if (mm_idx as u64 + 1) > gb.n_mms {
        gb.n_mms = mm_idx as u64 + 1;
    }
    // Pre-stamp owner + mm_idx on the 16 permanently reserved slots
    let base = mm_idx * MM_SLOTS;
    for k in 0..MM_SLOTS {
        let o = &mut gb.orders[base + k];
        o.owner = mm_user;
        o.mm_idx = mm_idx as u16;
        o.side = if k < 8 { 0 } else { 1 };
    }
    Ok(())
}

/// IX_GRID_REPLACE (101): MM-dedicated In-Place Bulk Quoting (82 bytes fixed packing!)
/// Accounts: [mm_authority_signer, market, grid_book]
/// Data layout (84 bytes):
///   [0]: mm_idx (u8)
///   [1]: flags (u8: bit 0 = recenter allowed)
///   [2..4]: base_delta (i16 LE relative to gb.center_tick; updates gb.center_tick if non-zero)
///   [4..84]: 16 packed slots x 5 bytes = [(tick_offset: u8, lots: u32 LE); 16]
///            slots 0..8  -> Bids at `new_center - tick_offset` (tick_offset >= 1)
///            slots 8..16 -> Asks at `new_center + tick_offset` (tick_offset >= 1)
///            lots == 0 cancels that slot cleanly.
/// In-place FIFO Size-Down: if `new_tick == old_tick && 0 < new_lots <= old_lots`, mutates `lots` in place!
pub(crate) fn grid_replace(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() < 84 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let gb: &mut GridBook = load(&a[2], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
    if gb.market != key(&a[1]) {
        return Err(err(E::BadAccount));
    }
    let mm_idx = d[0] as usize;
    if mm_idx >= MAX_MMS || gb.mms[mm_idx].authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }
    let base_delta = i16::from_le_bytes([d[2], d[3]]) as i64;
    let anchor = if gb.center_tick == 0 {
        m.oracle_px.max(1)
    } else {
        gb.center_tick
    };
    let new_center = (anchor as i64).saturating_add(base_delta).max(1) as u64;
    // Prevent a single compromised MM from wiping all resting orders via an extreme center_tick jump (D-H3).
    let ref_px = mark(m);
    if ref_px > 0 {
        let lo = (ref_px as u128 * 75 / 100).max(1) as u64;
        let hi = (ref_px as u128 * 125 / 100) as u64;
        if new_center < lo || new_center > hi {
            return Err(err(E::BadData));
        }
    }
    gb.center_tick = new_center;
    maybe_recenter(gb, new_center);

    let slot_base = mm_idx * MM_SLOTS;
    let mm_user = gb.mms[mm_idx].user;

    for k in 0..MM_SLOTS {
        let off = 4 + k * 5;
        let tick_off = d[off] as u64;
        let new_lots = u32::from_le_bytes([d[off + 1], d[off + 2], d[off + 3], d[off + 4]]) as u64;
        let ord_idx = (slot_base + k) as u32;
        let side: u16 = if k < 8 { 0 } else { 1 };

        if new_lots == 0 || tick_off == 0 {
            if gb.orders[ord_idx as usize].active != 0 {
                unlink_order(gb, ord_idx);
            }
            continue;
        }
        let target_tick = if side == 0 {
            new_center.saturating_sub(tick_off).max(1)
        } else {
            new_center.saturating_add(tick_off)
        };

        let cur = gb.orders[ord_idx as usize];
        // ★ PRIORITY-PRESERVING IN-PLACE SIZE DOWN (FIFO queue position kept 100% intact!)
        if cur.active != 0 && cur.raw_tick == target_tick && cur.side == side && new_lots <= cur.lots {
            let delta = cur.lots - new_lots;
            if delta > 0 {
                gb.orders[ord_idx as usize].lots = new_lots;
                let ring_slot = (target_tick as usize) & RING_MASK;
                gb.levels[ring_slot].total_lots = gb.levels[ring_slot].total_lots.saturating_sub(delta);
            }
            continue;
        }

        // Otherwise unlink old tick (if active) and append to new tick tail
        if cur.active != 0 {
            unlink_order(gb, ord_idx);
        }
        gb.orders[ord_idx as usize].owner = mm_user;
        gb.orders[ord_idx as usize].mm_idx = mm_idx as u16;
        let _ = link_order_tail(gb, ord_idx, target_tick, side, new_lots);
    }

    gb.seq = gb.seq.wrapping_add(1);
    Ok(())
}

/// IX_GRID_TAKE (102): O(1) 2-Tier Bitmap Taker IOC/FOK Match (4 accounts total!)
/// Accounts: [signer, user, market, grid_book, ...extra_markets_for_cross_margin]
/// Data: [side: u8 (0=bid/buy, 1=ask/sell), flags: u8 (bit0=reduce_only, bit1=FOK), limit_px: u64, qty: u64]
pub(crate) fn grid_take(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() < 18 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    {
        let u: &User = load_ref(&a[1], pid, DISC_USER, USER_SIZE)?;
        if u.authority != key(&a[0]) {
            return Err(err(E::BadAccount));
        }
    }
    grid_take_internal(pid, &mut a[1..], d)
}

/// Core 3-account GridBook taker match: [user(w), market(r), grid_book(w), ...extra_markets]
pub(crate) fn grid_take_internal(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() < 18 {
        return Err(err(E::BadData));
    }
    let bid = d[0] == 0;
    let flags = d[1];
    let limit_px = rd64(d, 2)?;
    let req_qty = rd64(d, 10)?;
    if req_qty == 0 || limit_px == 0 {
        return Err(err(E::BadData));
    }

    let u_has_collat = collat::user_has_collat_flag(&a[0]);
    let (u, ext_pos) = oracle_hub::load_user_with_pos(&a[0], pid)?;
    let uk = key(&a[0]);
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[1]);
    if u.home_vault != m.vault {
        return Err(err(E::Vault));
    }
    let gb: &mut GridBook = load(&a[2], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
    if gb.market != mk {
        return Err(err(E::BadAccount));
    }

    let cl = clock()?;
    let nw: Now = (cl.slot, cl.unix_timestamp);
    if m.paused != 0 && (flags & 1) == 0 {
        return Err(err(E::Paused));
    }
    if stale(m, nw) {
        return Err(err(E::Stale));
    }

    let mkts = &a[1..];
    let hub_ref = if a.len() > 3 { oracle_hub::load_trusted_hub(&a[3..], pid, m)? } else { None };
    let collat_ref = collat::load_verified_collat(pid, &uk, &u.home_vault, Some(&m.admin), &a[3..], u_has_collat)?;
    let pi = oracle_hub::pos_idx_ext(u, ext_pos, &mk, m.funding_index)?;
    oracle_hub::settle_funding_ext(pid, u, ext_pos, mkts, (flags & 1) != 0 || hub_ref.is_some())?;

    let mut left = req_qty;
    let is_ro = (flags & 1) != 0;
    if is_ro {
        // Reduce-only cap across all 0..64 unified positions
        let b = oracle_hub::pos_ref(u, ext_pos, pi).base;
        left = left.min(if bid && b < 0 {
            (-b) as u64
        } else if !bid && b > 0 {
            b as u64
        } else {
            0
        });
    }
    if left == 0 {
        oracle_hub::gc_pos_ext(u, ext_pos);
        return Err(err(E::NoFill));
    }

    let ro_eq_before: Option<i128> = if is_ro {
        oracle_hub::phealth_ext(pid, u, ext_pos, pi, mkts, hub_ref, collat_ref, nw, false).ok().map(|x| x.0)
    } else {
        None
    };

    let taker_bps = TIERS[(u.tier as usize).min(TIERS.len() - 1)].0;
    let maker_rebate_bps = 1u64.min(taker_bps); // 1 bps maker rebate (capped by taker fee)
    if !is_ro {
        let ok = if (oracle_hub::pos_ref(u, ext_pos, pi).flags & POS_ISO) != 0 {
            oracle_hub::worst_ok_iso(oracle_hub::pos_ref(u, ext_pos, pi), m, bid, left, limit_px, taker_bps)
        } else {
            oracle_hub::worst_ok_ext(pid, u, ext_pos, pi, mkts, hub_ref, collat_ref, nw, m, &mk, bid, left, limit_px, taker_bps)
        };
        if !ok {
            oracle_hub::gc_pos_ext(u, ext_pos);
            return Err(err(E::Margin));
        }
    }

    let mut filled_total: u64 = 0;
    let mut quote_total: u128 = 0;
    let mut last_px: u64 = 0;
    let mut steps: usize = 0;
    let mut ev = EvBuf::new(&uk, bid);

    // Optional v3.3 Zero-Cancel PegBook (same-loop NBBO competition against GridBook resting orders)
    let gb_key = key(&a[2]);
    let mut peg_opt: Option<&mut peg_book::PegBook> = None;
    for x in a[3..].iter() {
        if x.owned_by(pid) && disc_of(x) == peg_book::DISC_PEG_BOOK {
            let pb: &mut peg_book::PegBook = load(x, pid, peg_book::DISC_PEG_BOOK, peg_book::PEG_BOOK_SIZE)?;
            if pb.market != mk || pb.grid_book != gb_key {
                return Err(err(E::BadAccount));
            }
            peg_opt = Some(pb);
            break;
        }
    }
    let peg_px_opt: Option<(u64, u16)> = if let Some(pb) = peg_opt.as_deref_mut() {
        peg_book::try_refresh_signed_px(pid, pb, &mk, &a[3..], cl.slot, cl.unix_timestamp)?
    } else {
        None
    };

    while left > 0 && steps < 32 {
        steps += 1;
        let best_rel = if bid {
            best_ask_rel(&gb.ask_l1, &gb.ask_l2)
        } else {
            best_bid_rel(&gb.bid_l1, &gb.bid_l2)
        };
        let grid_cand: Option<(usize, u64)> = best_rel.and_then(|rel| {
            let gpx = gb.window_base_tick + rel as u64;
            if (bid && gpx > limit_px) || (!bid && gpx < limit_px) {
                None
            } else {
                Some((rel, gpx))
            }
        });
        let peg_cand: Option<(usize, u64, u64)> = match (peg_opt.as_deref(), peg_px_opt) {
            (Some(pb), Some((fpx, cbps))) => {
                peg_book::best_peg_quote(pb, gb, m, &uk, bid, fpx, cbps, cl.slot).filter(|&(_, ppx, _)| {
                    if bid { ppx <= limit_px } else { ppx >= limit_px }
                })
            }
            _ => None,
        };

        let take_peg = match (peg_cand, grid_cand) {
            (None, None) => break,
            (Some(_), None) => true,
            (None, Some(_)) => false,
            (Some((_, ppx, _)), Some((_, gpx))) => (bid && ppx < gpx) || (!bid && ppx > gpx),
        };

        if take_peg {
            let (mm_idx, ppx, pavail) = peg_cand.unwrap();
            let fq = left.min(pavail);
            let nt = (ppx as u128).checked_mul(fq as u128).ok_or(err(E::Math))?;
            let rebate = bps_dn(nt as i128, maker_rebate_bps) as i64;
            let fq_i64 = i64::try_from(fq).map_err(|_| err(E::Math))?;
            let maker_base = if bid { -fq_i64 } else { fq_i64 };
            let maker_quote = if bid { i64c(nt as i128)? } else { -i64c(nt as i128)? };
            let mm_owner = gb.mms[mm_idx].user;
            {
                let mm = &mut gb.mms[mm_idx];
                mm.base_delta = mm.base_delta.checked_add(maker_base).ok_or(err(E::Math))?;
                mm.quote_delta = mm.quote_delta.checked_add(maker_quote).ok_or(err(E::Math))?;
                mm.rebate_acc = mm.rebate_acc.checked_add(rebate).ok_or(err(E::Math))?;
                mm.fund_acc = fund_acc(mm.fund_acc, maker_base, m.funding_index)?;
            }
            gb.fee_accum = i64c(gb.fee_accum as i128 - rebate as i128)?;
            if let Some(pb) = peg_opt.as_deref_mut() {
                peg_book::record_peg_fill(pb, mm_idx, bid, fq, cl.slot);
            }
            ev.push(&mm_owner, ppx, fq, (mm_idx as u64) | (1u64 << 63));
            filled_total += fq;
            quote_total += nt;
            last_px = ppx;
            left -= fq;
            continue;
        }

        let (rel, px) = grid_cand.unwrap();
        let ring_slot = (px as usize) & RING_MASK;
        let mut cur_idx = gb.levels[ring_slot].head;
        if cur_idx == NO_NODE || gb.levels[ring_slot].raw_tick != px {
            // Stale bit cleanup
            if bid {
                bm_clear(&mut gb.ask_l1, &mut gb.ask_l2, rel);
            } else {
                bm_clear(&mut gb.bid_l1, &mut gb.bid_l2, rel);
            }
            continue;
        }

        while left > 0 && cur_idx != NO_NODE {
            let ord = gb.orders[cur_idx as usize];
            let next_idx = ord.next;
            if ord.active == 0 || ord.lots == 0 {
                unlink_order(gb, cur_idx);
                cur_idx = next_idx;
                continue;
            }
            if ord.owner == uk {
                // Self-trade prevention: cancel resting self order and recycle general slot (D-H3)
                unlink_order(gb, cur_idx);
                if (cur_idx as usize) >= MM_RESERVED {
                    gb.orders[cur_idx as usize].next = gb.free_head;
                    gb.free_head = cur_idx;
                }
                cur_idx = next_idx;
                continue;
            }
            let fq = left.min(ord.lots);
            let nt = (px as u128).checked_mul(fq as u128).ok_or(err(E::Math))?;
            let rebate = bps_dn(nt as i128, maker_rebate_bps) as i64;
            let fq_i64 = i64::try_from(fq).map_err(|_| err(E::Math))?;
            let maker_base = if bid { -fq_i64 } else { fq_i64 };
            let maker_quote = if bid { i64c(nt as i128)? } else { -i64c(nt as i128)? };

            if (ord.mm_idx as usize) < MAX_MMS {
                let mm = &mut gb.mms[ord.mm_idx as usize];
                mm.base_delta = mm.base_delta.checked_add(maker_base).ok_or(err(E::Math))?;
                mm.quote_delta = mm.quote_delta.checked_add(maker_quote).ok_or(err(E::Math))?;
                mm.rebate_acc = mm.rebate_acc.checked_add(rebate).ok_or(err(E::Math))?;
                mm.fund_acc = fund_acc(mm.fund_acc, maker_base, m.funding_index)?;
            } else {
                credit_general_maker(gb, ord.owner, maker_base, maker_quote, rebate, m.funding_index)?;
            }

            gb.fee_accum = i64c(gb.fee_accum as i128 - rebate as i128)?;

            if fq == ord.lots {
                unlink_order(gb, cur_idx);
                if (cur_idx as usize) >= MM_RESERVED {
                    gb.orders[cur_idx as usize].next = gb.free_head;
                    gb.free_head = cur_idx;
                }
            } else {
                gb.orders[cur_idx as usize].lots -= fq;
                gb.levels[ring_slot].total_lots = gb.levels[ring_slot].total_lots.saturating_sub(fq);
            }

            ev.push(&ord.owner, px, fq, cur_idx as u64);
            filled_total += fq;
            quote_total += nt;
            last_px = px;
            left -= fq;
            cur_idx = next_idx;
        }
    }

    if (flags & 2) != 0 && filled_total < req_qty {
        return Err(err(E::FokUnfilled));
    }
    if filled_total == 0 {
        oracle_hub::gc_pos_ext(u, ext_pos);
        return Err(err(E::NoFill));
    }

    // Settle taker position & fees atomically
    let fee = bps_up(quote_total as i128, taker_bps);
    gb.fee_accum = i64c(gb.fee_accum as i128 + fee)?;
    gb.last_fill_px = last_px;
    gb.last_fill_slot = cl.slot;
    gb.seq = gb.seq.wrapping_add(1);

    let pos_slot = oracle_hub::pos_mut(u, ext_pos, pi);
    let old_b = pos_slot.base;
    let filled_i64 = i64::try_from(filled_total).map_err(|_| err(E::Math))?;
    let delta_b = if bid { filled_i64 } else { -filled_i64 };
    let new_b = old_b.checked_add(delta_b).ok_or(err(E::Math))?;
    let paid = if bid { quote_total as i128 } else { -(quote_total as i128) };
    pos_slot.cost = cost_after(old_b, new_b, pos_slot.cost, paid)?;
    pos_slot.base = new_b;
    oracle_hub::credit_ext(u, ext_pos, pi, -paid - fee)?;
    gb.oi_long_delta = gb.oi_long_delta.checked_add(long(new_b) - long(old_b)).ok_or(err(E::Math))?;

    // Prevent solvent reduce-only orders from dumping into extreme off-mark bids/asks to manufacture bad debt (D-C2).
    if is_ro {
        if let Some(eq_before) = ro_eq_before {
            if eq_before >= 0 {
                let (eq_after, _, _) = oracle_hub::phealth_ext(pid, u, ext_pos, pi, mkts, hub_ref, collat_ref, nw, false)?;
                if eq_after < 0 {
                    return Err(err(E::Margin));
                }
            }
        } else {
            // Fallback when extra cross-margin markets were not supplied: reject >20% adverse fill vs mark.
            let mpx = mark(m);
            let avg_px = (quote_total / (filled_total as u128)) as u64;
            if mpx > 0 && ((bid && avg_px > mpx.saturating_add(mpx / 5)) || (!bid && avg_px < mpx.saturating_sub(mpx / 5))) {
                return Err(err(E::Margin));
            }
        }
    }

    oracle_hub::gc_pos_ext(u, ext_pos);
    ev.flush();
    Ok(())
}

/// IX_GRID_PLACE (103): Resting post-only limit order into general pool (slots 128..512)
/// Accounts: [signer, user, market, grid_book, ...optional(OracleHub / extra_markets)]
/// Data: [side: u8, px: u64, qty: u64]
pub(crate) fn grid_place(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() < 17 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let side = d[0] as u16;
    if side > 1 {
        return Err(err(E::BadData));
    }
    let px = rd64(d, 1)?;
    let qty = rd64(d, 9)?;
    if px == 0 || qty == 0 {
        return Err(err(E::BadData));
    }
    let u_has_collat = collat::user_has_collat_flag(&a[1]);
    let (u, ext_pos) = oracle_hub::load_user_with_pos(&a[1], pid)?;
    let uk = key(&a[1]);
    if u.authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }
    let m: &Market = load_ref(&a[2], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[2]);
    let gb: &mut GridBook = load(&a[3], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
    if gb.market != mk || u.home_vault != m.vault {
        return Err(err(E::BadAccount));
    }
    let cl = clock()?;
    let nw: Now = (cl.slot, cl.unix_timestamp);
    if m.paused != 0 {
        return Err(err(E::Paused));
    }
    if stale(m, nw) {
        return Err(err(E::Stale));
    }
    let mkts = &a[2..];
    let hub_ref = if a.len() > 4 { oracle_hub::load_trusted_hub(&a[4..], pid, m)? } else { None };
    let collat_ref = collat::load_verified_collat(pid, &uk, &u.home_vault, Some(&m.admin), &a[4..], u_has_collat)?;
    let pi = oracle_hub::pos_idx_ext(u, ext_pos, &mk, m.funding_index)?;
    oracle_hub::settle_funding_ext(pid, u, ext_pos, mkts, hub_ref.is_some())?;
    // True mark-to-market cross/isolated equity minus existing IMR must cover cumulative resting GridBook order IMR (D-C2).
    let (eq, im, _) = oracle_hub::phealth_ext(pid, u, ext_pos, pi, mkts, hub_ref, collat_ref, nw, true)?;
    let mut open_nt: i128 = mulf(qty as i128, px);
    let mut si = MM_RESERVED;
    while si < GRID_MAX_ORDERS {
        let o = &gb.orders[si];
        if o.active != 0 && o.lots > 0 && o.owner == uk {
            open_nt = open_nt.saturating_add(mulf(o.lots as i128, o.raw_tick));
        }
        si += 1;
    }
    let ord_imr = bps_up(open_nt, m.imr_bps + band_bps(m));
    if eq <= 0 || eq < im.saturating_add(ord_imr) {
        oracle_hub::gc_pos_ext(u, ext_pos);
        return Err(err(E::Margin));
    }

    // Post-only crossing guard (O(1) bitmap check!)
    if side == 0 {
        if let Some(rel) = best_ask_rel(&gb.ask_l1, &gb.ask_l2) {
            if px >= gb.window_base_tick + rel as u64 {
                return Err(err(E::BadData));
            }
        }
    } else if let Some(rel) = best_bid_rel(&gb.bid_l1, &gb.bid_l2) {
        if px <= gb.window_base_tick + rel as u64 {
            return Err(err(E::BadData));
        }
    }

    // Allocate free slot in general order pool (128..512); evict worst-priced same-side general order if full
    let ord_idx = if gb.free_head != NO_NODE {
        let idx = gb.free_head;
        gb.free_head = gb.orders[idx as usize].next;
        idx
    } else if (gb.free_init as usize) < GRID_MAX_ORDERS {
        let idx = gb.free_init;
        gb.free_init += 1;
        idx
    } else {
        let mut victim = NO_NODE;
        let mut worst_px = if side == 0 { u64::MAX } else { 0u64 };
        let mut scan = MM_RESERVED;
        while scan < GRID_MAX_ORDERS {
            let o = &gb.orders[scan];
            if o.active != 0 && o.side == side {
                let worse = if side == 0 { o.raw_tick <= worst_px } else { o.raw_tick >= worst_px };
                if worse {
                    worst_px = o.raw_tick;
                    victim = scan as u32;
                }
            }
            scan += 1;
        }
        let better_than_victim = victim != NO_NODE
            && ((side == 0 && px > worst_px) || (side == 1 && px < worst_px));
        if !better_than_victim {
            return Err(err(E::ShardFull));
        }
        unlink_order(gb, victim);
        victim
    };

    gb.orders[ord_idx as usize].owner = uk;
    gb.orders[ord_idx as usize].mm_idx = u16::MAX;
    link_order_tail(gb, ord_idx, px, side, qty)?;
    oracle_hub::pos_mut(u, ext_pos, pi).flags |= POS_GRID_ACTIVE;
    gb.seq = gb.seq.wrapping_add(1);
    Ok(())
}

/// Helper: returns true if `uk` still has any live order or unsettled maker fill on `gb`.
#[inline(always)]
fn user_has_grid_activity(gb: &GridBook, uk: &Key) -> (bool, bool, i128) {
    let mut has_unsettled = false;
    for mm in gb.mms.iter() {
        if mm.user == *uk && (mm.base_delta != 0 || mm.quote_delta != 0 || mm.rebate_acc != 0) {
            has_unsettled = true;
            break;
        }
    }
    if !has_unsettled {
        for e in gb.ledger.iter() {
            if e.user == *uk && (e.base_delta != 0 || e.quote_delta != 0 || e.rebate_acc != 0) {
                has_unsettled = true;
                break;
            }
        }
    }
    let mut open_nt: i128 = 0;
    let mut has_orders = false;
    let mut i = 0usize;
    while i < GRID_MAX_ORDERS {
        let o = &gb.orders[i];
        if o.active != 0 && o.lots > 0 && o.owner == *uk {
            has_orders = true;
            open_nt = open_nt.saturating_add(mulf(o.lots as i128, o.raw_tick));
        }
        i += 1;
    }
    (has_orders, has_unsettled, open_nt)
}

/// Verify GridBook order/fill collateral safety during `custody::withdraw` (D-C2):
/// for every position flagged `POS_GRID_ACTIVE`, requires the market's `GridBook` in `accs`,
/// rejects unsettled fills (`E::Ledger`), and adds open resting order IMR to `extra_im`.
pub(crate) fn verify_grid_withdraw(
    pid: &Address,
    u: &mut User,
    ext_pos: &mut [Pos],
    uk: &Key,
    accs: &[AccountView],
    extra_im: &mut i128,
) -> ProgramResult {
    let mut check_one = |p: &mut Pos| -> ProgramResult {
        if p.market == [0; 32] || (p.flags & POS_GRID_ACTIVE) == 0 {
            return Ok(());
        }
        let mut found_gb: Option<&GridBook> = None;
        for x in accs {
            if x.owned_by(pid) && disc_of(x) == DISC_GRID_BOOK {
                let gb: &GridBook = load_ref(x, pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
                if gb.market == p.market {
                    found_gb = Some(gb);
                    break;
                }
            }
        }
        let gb = found_gb.ok_or(err(E::MissingShards))?;
        let (has_orders, has_unsettled, open_nt) = user_has_grid_activity(gb, uk);
        if has_unsettled {
            return Err(err(E::Ledger));
        }
        if !has_orders {
            p.flags &= !POS_GRID_ACTIVE;
            return Ok(());
        }
        let m = find_market(pid, &p.market, accs)?;
        *extra_im = extra_im.saturating_add(bps_up(open_nt, m.imr_bps + band_bps(m)));
        Ok(())
    };
    for p in u.pos.iter_mut() {
        if p.market == [0; 32] {
            break;
        }
        check_one(p)?;
    }
    for p in ext_pos.iter_mut() {
        check_one(p)?;
    }
    Ok(())
}

/// IX_GRID_CANCEL (104): Cancel resting order by slot index
/// Accounts: [signer, user, market, grid_book]
/// Data: [ord_idx: u32 LE]
pub(crate) fn grid_cancel(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() < 4 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let uk = key(&a[1]);
    let mk = key(&a[2]);
    {
        let u: &User = load_ref(&a[1], pid, DISC_USER, USER_SIZE)?;
        if u.authority != key(&a[0]) {
            return Err(err(E::BadAccount));
        }
    }
    let gb: &mut GridBook = load(&a[3], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
    if gb.market != mk {
        return Err(err(E::BadAccount));
    }
    let ord_idx = u32::from_le_bytes([d[0], d[1], d[2], d[3]]);
    if (ord_idx as usize) >= GRID_MAX_ORDERS || gb.orders[ord_idx as usize].owner != uk {
        return Err(err(E::BadAccount));
    }
    if gb.orders[ord_idx as usize].active != 0 {
        unlink_order(gb, ord_idx);
        if (ord_idx as usize) >= MM_RESERVED {
            gb.orders[ord_idx as usize].next = gb.free_head;
            gb.free_head = ord_idx;
        }
    }
    if a[1].is_writable() {
        let (has_orders, has_unsettled, _) = user_has_grid_activity(gb, &uk);
        if !has_orders && !has_unsettled {
            let (u, ext_pos) = oracle_hub::load_user_with_pos(&a[1], pid)?;
            if let Some(pi) = oracle_hub::pos_find_ext(u, ext_pos, &mk) {
                oracle_hub::pos_mut(u, ext_pos, pi).flags &= !POS_GRID_ACTIVE;
                oracle_hub::gc_pos_ext(u, ext_pos);
            }
        }
    }
    Ok(())
}

/// IX_GRID_CLAIM (105): Settle accumulated MM or resting maker fills from GridBook into User account
/// Accounts: [user, market, grid_book, ...extra_markets]
/// Data: [mm_idx: u8 (0..15 for MM, 255 for general maker ledger)]
pub(crate) fn grid_claim(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.is_empty() {
        return Err(err(E::BadData));
    }
    let (u, ext_pos) = oracle_hub::load_user_with_pos(&a[0], pid)?;
    let uk = key(&a[0]);
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[1]);
    home(u, m)?;
    let gb: &mut GridBook = load(&a[2], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
    if gb.market != mk {
        return Err(err(E::BadAccount));
    }

    let (base_d, quote_d, rebate, f_acc) = if (d[0] as usize) < MAX_MMS {
        let mm = &mut gb.mms[d[0] as usize];
        if mm.user != uk {
            return Err(err(E::BadAccount));
        }
        let out = (mm.base_delta, mm.quote_delta, mm.rebate_acc, mm.fund_acc);
        mm.base_delta = 0;
        mm.quote_delta = 0;
        mm.rebate_acc = 0;
        mm.fund_acc = 0;
        out
    } else {
        let mut found = (0i64, 0i64, 0i64, 0i64);
        for e in gb.ledger.iter_mut() {
            if e.user == uk {
                found = (e.base_delta, e.quote_delta, e.rebate_acc, e.fund_acc);
                *e = MakerLedgerEntry { user: [0; 32], base_delta: 0, quote_delta: 0, rebate_acc: 0, fund_acc: 0 };
                break;
            }
        }
        found
    };

    if base_d == 0 && quote_d == 0 && rebate == 0 {
        return Ok(());
    }

    let pi = oracle_hub::pos_idx_ext(u, ext_pos, &mk, m.funding_index)?;
    oracle_hub::settle_funding_ext(pid, u, ext_pos, &a[1..], true)?;
    let pos_slot = oracle_hub::pos_mut(u, ext_pos, pi);
    let old_b = pos_slot.base;
    let new_b = old_b.checked_add(base_d).ok_or(err(E::Math))?;
    // quote_d is positive when maker received cash (sold), negative when paid cash (bought)
    let paid = -(quote_d as i128);
    pos_slot.cost = cost_after(old_b, new_b, pos_slot.cost, paid)?;
    pos_slot.base = new_b;
    // Funding adjustment for time between fill and claim; route to iso_margin if isolated (D-H5)
    let fund_due = mulf(m.funding_index as i128, base_d.unsigned_abs()) * if base_d < 0 { -1 } else { 1 } - f_acc as i128;
    oracle_hub::credit_ext(u, ext_pos, pi, quote_d as i128 + rebate as i128 - fund_due)?;
    gb.oi_long_delta = gb.oi_long_delta.checked_add(long(new_b) - long(old_b)).ok_or(err(E::Math))?;
    let (has_orders, has_unsettled, _) = user_has_grid_activity(gb, &uk);
    if !has_orders && !has_unsettled {
        oracle_hub::pos_mut(u, ext_pos, pi).flags &= !POS_GRID_ACTIVE;
    }
    oracle_hub::gc_pos_ext(u, ext_pos);
    Ok(())
}

/// IX_GRID_CLOSE (106): Admin-only close of an empty GridBook account to reclaim rent SOL (D-C5, D-H2).
/// Accounts: [admin_signer, market, grid_book (writable), recipient (writable), ...optional multisig]
pub(crate) fn grid_close(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 4 || !a[2].is_writable() || !a[3].is_writable() {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    if !auth(pid, &m.admin, a) {
        return Err(err(E::BadAccount));
    }
    let mk = key(&a[1]);
    if !a[2].owned_by(pid) || a[2].data_len() < 40 {
        return Err(err(E::BadAccount));
    }
    // Verify current-layout GridBook is completely drained before closing (no live orders or unsettled deltas).
    if a[2].data_len() >= GRID_BOOK_SIZE {
        let gb: &GridBook = load_ref(&a[2], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
        if gb.market != mk {
            return Err(err(E::BadAccount));
        }
        if gb.oi_long_delta != 0 || gb.fee_accum != 0 {
            return Err(err(E::Ledger));
        }
        for mm in gb.mms.iter() {
            if mm.base_delta != 0 || mm.quote_delta != 0 || mm.rebate_acc != 0 {
                return Err(err(E::Ledger));
            }
        }
        for e in gb.ledger.iter() {
            if e.user != [0; 32] && (e.base_delta != 0 || e.quote_delta != 0 || e.rebate_acc != 0) {
                return Err(err(E::Ledger));
            }
        }
        for o in gb.orders.iter() {
            if o.active != 0 && o.lots > 0 {
                return Err(err(E::Ledger));
            }
        }
    }
    {
        let mut data = a[2].try_borrow_mut()?;
        let disc = u64::from_le_bytes([
            data[0], data[1], data[2], data[3], data[4], data[5], data[6], data[7],
        ]);
        if disc != DISC_GRID_BOOK || &data[8..40] != &mk[..] {
            return Err(err(E::BadAccount));
        }
        data[0..8].fill(0);
    }
    let lamports = a[2].lamports();
    a[2].set_lamports(0);
    a[3].set_lamports(a[3].lamports().checked_add(lamports).ok_or(err(E::BadData))?);
    // Truncate to 0 bytes so account cannot be revived in the same tx with stale non-zero bytes (D-H2).
    a[2].resize(0)?;
    Ok(())
}
/// Materialize all pending GridBook maker fills (MM slots and general maker ledger) belonging to `uk`
/// into `u` prior to solvency evaluation so unrealized maker profits/losses cannot be concealed.
#[inline(never)]
fn claim_grid_fills_for_user(
    pid: &Address,
    u: &mut User,
    ext_pos: &mut [Pos],
    uk: &Key,
    m: &Market,
    mk: &Key,
    gb: &mut GridBook,
    mkts: &[AccountView],
    allow_hub: bool,
) -> ProgramResult {
    let mut base_d: i64 = 0;
    let mut quote_d: i64 = 0;
    let mut rebate: i64 = 0;
    let mut f_acc: i64 = 0;
    for mm in gb.mms.iter_mut() {
        if mm.user == *uk && (mm.base_delta != 0 || mm.quote_delta != 0 || mm.rebate_acc != 0) {
            base_d = base_d.checked_add(mm.base_delta).ok_or(err(E::Math))?;
            quote_d = quote_d.checked_add(mm.quote_delta).ok_or(err(E::Math))?;
            rebate = rebate.checked_add(mm.rebate_acc).ok_or(err(E::Math))?;
            f_acc = f_acc.checked_add(mm.fund_acc).ok_or(err(E::Math))?;
            mm.base_delta = 0;
            mm.quote_delta = 0;
            mm.rebate_acc = 0;
            mm.fund_acc = 0;
        }
    }
    for e in gb.ledger.iter_mut() {
        if e.user == *uk && (e.base_delta != 0 || e.quote_delta != 0 || e.rebate_acc != 0) {
            base_d = base_d.checked_add(e.base_delta).ok_or(err(E::Math))?;
            quote_d = quote_d.checked_add(e.quote_delta).ok_or(err(E::Math))?;
            rebate = rebate.checked_add(e.rebate_acc).ok_or(err(E::Math))?;
            f_acc = f_acc.checked_add(e.fund_acc).ok_or(err(E::Math))?;
            *e = MakerLedgerEntry { user: [0; 32], base_delta: 0, quote_delta: 0, rebate_acc: 0, fund_acc: 0 };
        }
    }
    if base_d == 0 && quote_d == 0 && rebate == 0 {
        return Ok(());
    }
    let pi = oracle_hub::pos_idx_ext(u, ext_pos, mk, m.funding_index)?;
    oracle_hub::settle_funding_ext(pid, u, ext_pos, mkts, allow_hub)?;
    let pos_slot = oracle_hub::pos_mut(u, ext_pos, pi);
    let old_b = pos_slot.base;
    let new_b = old_b.checked_add(base_d).ok_or(err(E::Math))?;
    let paid = -(quote_d as i128);
    pos_slot.cost = cost_after(old_b, new_b, pos_slot.cost, paid)?;
    pos_slot.base = new_b;
    let fund_due = mulf(m.funding_index as i128, base_d.unsigned_abs()) * if base_d < 0 { -1 } else { 1 } - f_acc as i128;
    oracle_hub::credit_ext(u, ext_pos, pi, quote_d as i128 + rebate as i128 - fund_due)?;
    gb.oi_long_delta = gb.oi_long_delta.checked_add(long(new_b) - long(old_b)).ok_or(err(E::Math))?;
    Ok(())
}

/// `IX_GRID_LIQUIDATE (116)`: permissionless GridBook liquidation across unified `0..64` positions (`UserPosExt`).
///
/// Execution invariants:
/// 1. Materialize pending GridBook maker fills and settle funding before evaluating mark-price health (`eq < mm`).
/// 2. Cancel all resting general limit orders owned by `target` on this book (prevents post-liquidation zombie fills).
/// 3. Match chunked reduce-only size against O(1) GridBook bitmap levels with escalating bands (`5% -> 10% -> 20%`)
///    and self-trade prevention (`ord.owner == target`).
/// 4. If no liquidity exists within the widest band, set `POS_FLAG_ADL_ELIGIBLE` and emit `EVENTS_LIQ_NOFILL`
///    for immediate permissionless `IX_ADL` handoff.
/// 5. Assess step-escalated liquidation fee (keeper share + insurance fund); if residual equity is negative on full
///    close, absorb via insurance fund or return `E::UseAdl` when insurance cannot cover the deficit.
/// 6. When position reaches flat (`new_b == 0`), clear any ghost `TriggerBook` TP/SL slots for this market if passed.
///
/// Accounts: `[target_user(w), market(r), grid_book(w), insurance(w), ...optional(OracleHub, keeper_user(w), trigger_book(w), extra_markets)]`
/// Data: `[max_qty: u64 LE]`
#[inline(never)]
pub(crate) fn grid_liquidate(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() < 8 {
        return Err(err(E::BadData));
    }
    let max_qty = rd64(d, 0)?;
    if max_qty == 0 {
        return Err(err(E::BadData));
    }

    let t_has_collat = collat::user_has_collat_flag(&a[0]);
    let (t, mut ext_hdr, ext_pos) = oracle_hub::load_user_full(&a[0], pid)?;
    let tk = key(&a[0]);
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[1]);
    home(t, m)?;
    let gb: &mut GridBook = load(&a[2], pid, DISC_GRID_BOOK, GRID_BOOK_SIZE)?;
    if gb.market != mk {
        return Err(err(E::BadAccount));
    }
    let ins: &mut Insurance = load(&a[3], pid, DISC_INS, INS_SIZE)?;
    if m.insurance != key(&a[3]) {
        return Err(err(E::BadAccount));
    }

    let cl = clock()?;
    let nw: Now = (cl.slot, cl.unix_timestamp);
    if stale(m, nw) {
        return Err(err(E::Stale));
    }

    let mkts = &a[1..];
    let hub_ref = if a.len() > 4 { oracle_hub::load_trusted_hub(&a[4..], pid, m)? } else { None };
    let collat_ref = collat::load_verified_collat(pid, &tk, &t.home_vault, Some(&m.admin), &a[4..], t_has_collat)?;

    // 1. Claim legacy shard fills and pending GridBook maker fills BEFORE judging health (D-H4).
    claim_all(pid, t, &mut ext_hdr, &tk, &a[4..])?;
    claim_grid_fills_for_user(pid, t, ext_pos, &tk, m, &mk, gb, mkts, hub_ref.is_some())?;
    oracle_hub::settle_funding_ext(pid, t, ext_pos, mkts, hub_ref.is_some())?;

    let pi = oracle_hub::pos_find_ext(t, ext_pos, &mk).ok_or(err(E::NotLiquidatable))?;
    let pi_iso = (oracle_hub::pos_ref(t, ext_pos, pi).flags & POS_ISO) != 0;
    if !pi_iso {
        maker_clear(pid, t, &tk, m, mkts)?;
    }
    no_resting_ext(t, ext_pos, pi)?;
    let b = oracle_hub::pos_ref(t, ext_pos, pi).base;
    if b == 0 {
        return Err(err(E::NotLiquidatable));
    }

    let (eq, _, mm) = oracle_hub::phealth_ext(pid, t, ext_pos, pi, mkts, hub_ref, collat_ref, nw, true)?;
    if eq >= mm {
        return Err(err(E::NotLiquidatable));
    }

    // 2. Cancel all of target's resting limit orders on this GridBook so no zombie fills occur post-liquidation
    let mut scan = MM_RESERVED;
    let mut cancelled_any = false;
    while scan < GRID_MAX_ORDERS {
        if gb.orders[scan].active != 0 && gb.orders[scan].owner == tk {
            unlink_order(gb, scan as u32);
            gb.orders[scan].next = gb.free_head;
            gb.free_head = scan as u32;
            cancelled_any = true;
        }
        scan += 1;
    }
    if cancelled_any {
        gb.seq = gb.seq.wrapping_add(1);
    }
    let (has_orders, has_unsettled, _) = user_has_grid_activity(gb, &tk);
    if !has_orders && !has_unsettled {
        oracle_hub::pos_mut(t, ext_pos, pi).flags &= !POS_GRID_ACTIVE;
    }

    let ab = b.unsigned_abs();
    let px = mark(m);
    let bid = b < 0;
    let q = ab
        .min(max_qty)
        .min(liq_chunk(ab))
        .min(liq_needed(eq, mm, ab, px, m.mmr_bps + band_bps(m)));
    if q == 0 {
        return Err(err(E::BadData));
    }

    // 3. Band-escalated O(1) GridBook matching (5% -> 10% -> 20%; wider step doubles penalty fee)
    let mut filled_total: u64 = 0;
    let mut quote_total: u128 = 0;
    let mut last_px: u64 = 0;
    let mut step: u64 = 0;
    let mut ev = EvBuf::new(&tk, bid);

    while step < LIQ_BOOK_BAND_STEPS {
        let band = (px as u128 * (LIQ_BOOK_BAND_BPS << step) as u128 / 10000) as u64;
        let limit_px = if bid {
            px.saturating_add(band)
        } else {
            px.saturating_sub(band).max(1)
        };
        let mut left = q - filled_total;
        let mut lvl_steps: usize = 0;

        while left > 0 && lvl_steps < 32 {
            lvl_steps += 1;
            let best_rel = if bid {
                best_ask_rel(&gb.ask_l1, &gb.ask_l2)
            } else {
                best_bid_rel(&gb.bid_l1, &gb.bid_l2)
            };
            let Some(rel) = best_rel else { break };
            let cur_px = gb.window_base_tick + rel as u64;
            if (bid && cur_px > limit_px) || (!bid && cur_px < limit_px) {
                break;
            }
            let ring_slot = (cur_px as usize) & RING_MASK;
            let mut cur_idx = gb.levels[ring_slot].head;
            if cur_idx == NO_NODE || gb.levels[ring_slot].raw_tick != cur_px {
                if bid {
                    bm_clear(&mut gb.ask_l1, &mut gb.ask_l2, rel);
                } else {
                    bm_clear(&mut gb.bid_l1, &mut gb.bid_l2, rel);
                }
                continue;
            }

            while cur_idx != NO_NODE && left > 0 {
                let ord = gb.orders[cur_idx as usize];
                let next_idx = ord.next;
                if ord.active == 0 || ord.lots == 0 {
                    unlink_order(gb, cur_idx);
                    cur_idx = next_idx;
                    continue;
                }
                if ord.owner == tk {
                    // Self-trade prevention: cancel target's own order
                    unlink_order(gb, cur_idx);
                    if (cur_idx as usize) >= MM_RESERVED {
                        gb.orders[cur_idx as usize].next = gb.free_head;
                        gb.free_head = cur_idx;
                    }
                    cur_idx = next_idx;
                    continue;
                }

                let fq = left.min(ord.lots);
                let nt = (fq as u128).checked_mul(cur_px as u128).ok_or(err(E::Math))?;
                let maker_base = if bid { -(fq as i64) } else { fq as i64 };
                let maker_quote = if bid { i64c(nt as i128)? } else { i64c(-(nt as i128))? };

                if (ord.mm_idx as usize) < MAX_MMS {
                    let mm_e = &mut gb.mms[ord.mm_idx as usize];
                    mm_e.base_delta = mm_e.base_delta.checked_add(maker_base).ok_or(err(E::Math))?;
                    mm_e.quote_delta = mm_e.quote_delta.checked_add(maker_quote).ok_or(err(E::Math))?;
                    mm_e.fund_acc = fund_acc(mm_e.fund_acc, maker_base, m.funding_index)?;
                } else {
                    credit_general_maker(gb, ord.owner, maker_base, maker_quote, 0, m.funding_index)?;
                }

                if fq == ord.lots {
                    unlink_order(gb, cur_idx);
                    if (cur_idx as usize) >= MM_RESERVED {
                        gb.orders[cur_idx as usize].next = gb.free_head;
                        gb.free_head = cur_idx;
                    }
                } else {
                    gb.orders[cur_idx as usize].lots -= fq;
                    gb.levels[ring_slot].total_lots = gb.levels[ring_slot].total_lots.saturating_sub(fq);
                }

                ev.push(&ord.owner, cur_px, fq, cur_idx as u64);
                filled_total += fq;
                quote_total += nt;
                last_px = cur_px;
                left -= fq;
                cur_idx = next_idx;
            }
        }
        if filled_total != 0 {
            break;
        }
        step += 1;
    }

    // 4. Empty GridBook within widest (20%) band -> mark ADL_ELIGIBLE so permissionless IX_ADL can immediately run
    if filled_total == 0 {
        let pf = oracle_hub::pos_mut(t, ext_pos, pi);
        pf.flags = (pf.flags & (POS_ISO | POS_PIN)) | spec::POS_FLAG_ADL_ELIGIBLE | (cl.slot << 8);
        emit(&[&[spec::EVENTS_LIQ_NOFILL as u8], &tk, &cl.slot.to_le_bytes()]);
        return Ok(());
    }

    // 5. Settle target position
    gb.last_fill_px = last_px;
    gb.last_fill_slot = cl.slot;
    gb.seq = gb.seq.wrapping_add(1);

    let pos_slot = oracle_hub::pos_mut(t, ext_pos, pi);
    let old_b = pos_slot.base;
    let delta_b = if bid { filled_total as i64 } else { -(filled_total as i64) };
    let new_b = old_b.checked_add(delta_b).ok_or(err(E::Math))?;
    let paid = if bid { quote_total as i128 } else { -(quote_total as i128) };
    pos_slot.cost = cost_after(old_b, new_b, pos_slot.cost, paid)?;
    pos_slot.base = new_b;
    oracle_hub::credit_ext(t, ext_pos, pi, -paid)?;
    gb.oi_long_delta = gb.oi_long_delta.checked_add(long(new_b) - long(old_b)).ok_or(err(E::Math))?;

    // 6. Liquidation penalty fee (keeper share + insurance) & bankruptcy / Insurance backstop
    let (eq2, _, _) = oracle_hub::phealth_ext(pid, t, ext_pos, pi, mkts, hub_ref, collat_ref, nw, false)?;
    let notional = mulf(filled_total as i128, px);
    let fee = bps_dn(notional, LIQ_FEE_BPS << step).min(eq2.max(0));
    if fee > 0 {
        oracle_hub::credit_ext(t, ext_pos, pi, -fee)?;
        pay_liq_fee(pid, &a[4..], &tk, m, ins, fee)?;
    }
    let eq_after = eq2 - fee;
    if eq_after < 0 {
        if -eq_after > ins.balance.max(0) as i128 {
            return Err(err(E::UseAdl));
        }
        let closed = if pi_iso {
            new_b == 0
        } else {
            t.pos.iter().all(|p| p.base == 0 || (p.flags & POS_ISO) != 0)
                && ext_pos.iter().all(|p| p.base == 0 || (p.flags & POS_ISO) != 0)
        };
        if closed {
            ins.balance = i64c(ins.balance as i128 + eq_after)?;
            oracle_hub::credit_ext(t, ext_pos, pi, -eq_after)?;
        }
    }

    // 7. If position is now completely closed, clear any ghost TriggerBook TP/SL slots for this market if passed
    if new_b == 0 {
        for x in a[4..].iter() {
            if x.is_writable() && x.owned_by(pid) && disc_of(x) == trigger_book::DISC_TRIG_BOOK {
                if let Ok(tb) = load::<trigger_book::TriggerBook>(x, pid, trigger_book::DISC_TRIG_BOOK, trigger_book::TRIG_BOOK_SIZE) {
                    if tb.user == tk {
                        for sl in tb.slots.iter_mut() {
                            if sl.active != 0 && sl.market == mk {
                                sl.active = 0;
                                tb.count = tb.count.saturating_sub(1);
                            }
                        }
                    }
                }
            }
        }
    }

    emit(&[&[EVENTS_LIQUIDATION as u8], &tk, &filled_total.to_le_bytes(), &px.to_le_bytes(), &[0u8; 32]]);
    oracle_hub::gc_pos_ext(t, ext_pos);
    ev.flush();
    Ok(())
}
