//! Detached per-user conditional trigger book (`TriggerBook`, 64 TP/SL slots).
//!
//! Keeps TP/SL orders out of the 2,048 B `User` margin account so traders can set up to 32
//! TP+SL pairs across 100+ markets with zero impact on margin-check CU or write-lock contention.

use super::*;

pub const DISC_TRIG_BOOK: u64 = 0x5045525054524947; // "PERPTRIG"
pub const TRIG_BOOK_SLOTS: usize = 64;
/// Maximum execution slippage from `mark_px` for market (`limit_px == 0`) triggers (5% = 500 bps).
pub const TRIGGER_MARKET_SLIP_BPS: u128 = 500;

#[repr(C)]
#[derive(Clone, Copy)]
pub struct TriggerEntry {
    pub market: Key,       // 32 B
    pub trigger_px: u64,   // 8 B (mark_px tick units)
    pub limit_px: u64,     // 8 B (0 = market/IOC bound)
    pub qty: u64,          // 8 B (lots)
    pub order_id: u64,     // 8 B (client id)
    pub created_slot: u64, // 8 B
    pub expiry_slot: u64,  // 8 B (0 = GTC)
    pub kind: u8,          // 0 = SL, 1 = TP
    pub side: u8,          // 0 = buy (close short), 1 = sell (close long)
    pub reduce_only: u8,   // 1 = reduce-only
    pub active: u8,        // 1 = live, 0 = empty
    pub _pad: [u8; 4],
} // 88 B

#[repr(C)]
pub struct TriggerBook {
    pub disc: u64,
    pub authority: Key,
    pub user: Key,
    pub count: u64,
    pub slots: [TriggerEntry; TRIG_BOOK_SLOTS],
}

pub const TRIG_BOOK_SIZE: usize = core::mem::size_of::<TriggerBook>();

const _: () = assert!(core::mem::size_of::<TriggerEntry>() == 88);
const _: () = assert!(TRIG_BOOK_SIZE == 80 + TRIG_BOOK_SLOTS * 88);

/// IX_TRIG_BOOK_INIT (107): [authority(s), user(r), trigger_book(w)]
pub(crate) fn trig_book_init(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 3 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let u: &User = load_ref(&a[1], pid, DISC_USER, USER_SIZE)?;
    let auth_k = key(&a[0]);
    if u.authority != auth_k {
        return Err(err(E::BadAccount));
    }
    let uk = key(&a[1]);
    let tb: &mut TriggerBook = load_init(&a[2], pid, TRIG_BOOK_SIZE)?;
    tb.disc = DISC_TRIG_BOOK;
    tb.authority = auth_k;
    tb.user = uk;
    tb.count = 0;
    Ok(())
}

/// IX_TRIG_BOOK_SET (108): [authority(s), user(r), market(r), trigger_book(w)]
/// Data: [kind: u8, side: u8, reduce_only: u8, _pad: u8, trigger_px: u64, limit_px: u64, qty: u64, order_id: u64, expiry_slot: u64] (44 B)
pub(crate) fn trig_book_set(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() < 44 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let u: &User = load_ref(&a[1], pid, DISC_USER, USER_SIZE)?;
    let auth_k = key(&a[0]);
    if u.authority != auth_k {
        return Err(err(E::BadAccount));
    }
    let _m: &Market = load_ref(&a[2], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[2]);
    let uk = key(&a[1]);
    let tb: &mut TriggerBook = load(&a[3], pid, DISC_TRIG_BOOK, TRIG_BOOK_SIZE)?;
    if tb.authority != auth_k || tb.user != uk {
        return Err(err(E::BadAccount));
    }

    let kind = d[0];
    let side = d[1];
    let reduce_only = d[2];
    if kind > 1 || side > 1 {
        return Err(err(E::BadData));
    }
    let trigger_px = u64::from_le_bytes(d[4..12].try_into().unwrap());
    let limit_px = u64::from_le_bytes(d[12..20].try_into().unwrap());
    let qty = u64::from_le_bytes(d[20..28].try_into().unwrap());
    let order_id = u64::from_le_bytes(d[28..36].try_into().unwrap());
    let expiry_slot = u64::from_le_bytes(d[36..44].try_into().unwrap());
    if trigger_px == 0 || qty == 0 {
        return Err(err(E::BadData));
    }

    let slot_now = clock()?.slot;
    let mut free_i = usize::MAX;
    let mut i = 0;
    while i < TRIG_BOOK_SLOTS {
        let e = &tb.slots[i];
        if e.active == 0 || (e.expiry_slot != 0 && slot_now > e.expiry_slot) {
            if e.active != 0 {
                tb.slots[i].active = 0;
                tb.count = tb.count.saturating_sub(1);
            }
            if free_i == usize::MAX {
                free_i = i;
            }
        }
        i += 1;
    }
    if free_i == usize::MAX {
        return Err(err(E::Cap));
    }

    tb.slots[free_i] = TriggerEntry {
        market: mk,
        trigger_px,
        limit_px,
        qty,
        order_id,
        created_slot: slot_now,
        expiry_slot,
        kind,
        side,
        reduce_only,
        active: 1,
        _pad: [0; 4],
    };
    tb.count += 1;
    Ok(())
}

/// IX_TRIG_BOOK_CANCEL (109): [authority(s), trigger_book(w)]
/// Data: [slot_idx: u8]
pub(crate) fn trig_book_cancel(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.is_empty() || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let auth_k = key(&a[0]);
    let tb: &mut TriggerBook = load(&a[1], pid, DISC_TRIG_BOOK, TRIG_BOOK_SIZE)?;
    if tb.authority != auth_k {
        return Err(err(E::BadAccount));
    }
    let idx = d[0] as usize;
    if idx >= TRIG_BOOK_SLOTS {
        return Err(err(E::BadData));
    }
    if tb.slots[idx].active != 0 {
        tb.slots[idx].active = 0;
        tb.count = tb.count.saturating_sub(1);
    }
    Ok(())
}

/// IX_TRIG_BOOK_EXEC (110): permissionless keeper execution against `GridBook` when `market.mark_px` crosses `trigger_px`.
/// Accounts: [keeper(s), user(w), market(r), grid_book(w), trigger_book(w)]
/// Data: [slot_idx: u8]
pub(crate) fn trig_book_exec(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 5 || d.is_empty() || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let idx = d[0] as usize;
    if idx >= TRIG_BOOK_SLOTS {
        return Err(err(E::BadData));
    }

    let uk = key(&a[1]);
    let mk = key(&a[2]);
    let mark_px = {
        let m: &Market = load_ref(&a[2], pid, DISC_MARKET, MARKET_SIZE)?;
        if m.mark_px != 0 { m.mark_px } else { m.oracle_px }
    };
    if mark_px == 0 {
        return Err(err(E::Oracle));
    }

    let entry = {
        let tb: &mut TriggerBook = load(&a[4], pid, DISC_TRIG_BOOK, TRIG_BOOK_SIZE)?;
        if tb.user != uk {
            return Err(err(E::BadAccount));
        }
        let e = tb.slots[idx];
        if e.active == 0 || e.market != mk {
            return Err(err(E::NotTriggered));
        }
        let slot_now = clock()?.slot;
        if e.expiry_slot != 0 && slot_now > e.expiry_slot {
            tb.slots[idx].active = 0;
            tb.count = tb.count.saturating_sub(1);
            return Err(err(E::NotTriggered));
        }
        // Trigger condition evaluated strictly on mark_px:
        // side=1 (sell to close long): SL fires at mark <= trigger, TP fires at mark >= trigger.
        // side=0 (buy to close short): SL fires at mark >= trigger, TP fires at mark <= trigger.
        let fired = match (e.side, e.kind) {
            (1, 0) => mark_px <= e.trigger_px, // Long SL
            (1, 1) => mark_px >= e.trigger_px, // Long TP
            (0, 0) => mark_px >= e.trigger_px, // Short SL
            (0, 1) => mark_px <= e.trigger_px, // Short TP
            _ => false,
        };
        if !fired {
            return Err(err(E::NotTriggered));
        }
        tb.slots[idx].active = 0;
        tb.count = tb.count.saturating_sub(1);
        e
    };

    // Enforce reduce-only cap against user's current position in `mk`
    let exec_qty = if entry.reduce_only != 0 {
        let cur_base = oracle_hub::user_pos_base(&a[1], pid, &mk)?;

        if entry.side == 1 && cur_base > 0 {
            entry.qty.min(cur_base as u64)
        } else if entry.side == 0 && cur_base < 0 {
            entry.qty.min(cur_base.unsigned_abs())
        } else {
            return Ok(()); // Position already closed; trigger consumed cleanly
        }
    } else {
        entry.qty
    };
    if exec_qty == 0 {
        return Ok(());
    }

    let slip = ((mark_px as u128 * TRIGGER_MARKET_SLIP_BPS) / 10_000) as u64;
    let lim = if entry.limit_px != 0 {
        entry.limit_px
    } else if entry.side == 0 {
        mark_px.saturating_add(slip.max(1))
    } else {
        mark_px.saturating_sub(slip).max(1)
    };
    let mut take_data = [0u8; 18];
    take_data[0] = entry.side;
    take_data[1] = entry.reduce_only & 1; // bit0=reduce_only, bit1=0 (IOC)
    take_data[2..10].copy_from_slice(&lim.to_le_bytes());
    take_data[10..18].copy_from_slice(&exec_qty.to_le_bytes());
    // Forward remaining accounts (`a[5..]`: OracleHub, PegBook, CollateralRegistry, UserCollat, extra markets)
    // so TriggerBook TP/SL works seamlessly for cross-margin & RWA-collateralized accounts!
    grid_book::grid_take_internal(pid, &mut a[1..], &take_data)
}
