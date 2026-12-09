//! Single-account compressed oracle table (`OracleHub`, 128 markets in 8,248 B)
//! and dynamic `UserPosExt` tail expansion (`16 -> 64` unified cross-margin positions).
//!
//! Allows single-account cross-margin evaluation across up to 64 open positions while passing
//! only one read-only `OracleHub` account in the transaction (no subaccounts required).

use super::*;

pub const DISC_ORACLE_HUB: u64 = 0x5045525048554231; // "PERPHUB1"
pub const HUB_MAX_MARKETS: usize = 128;

pub const USER_POS_EXT_MAGIC: u64 = 0x50455250504f5301; // "PERPPOS\x01"
pub const USER_POS_EXT_MAX_EXTRA: usize = 48; // 16 base + 48 extra = 64 unified cross-margin positions

#[repr(C)]
#[derive(Clone, Copy)]
pub struct OracleHubEntry {
    pub market: Key,    // 32 B
    pub mark_px: u64,   // 8 B (tick units)
    pub oracle_px: u64, // 8 B (tick units)
    pub last_slot: u64, // 8 B
    pub imr_bps: u16,   // 2 B
    pub mmr_bps: u16,   // 2 B
    pub active: u8,     // 1 B
    pub _pad: [u8; 3],
} // 64 B

#[repr(C)]
pub struct OracleHub {
    pub disc: u64,
    pub authority: Key,
    pub n_entries: u64,
    pub last_update_slot: u64,
    pub entries: [OracleHubEntry; HUB_MAX_MARKETS],
}

pub const ORACLE_HUB_SIZE: usize = core::mem::size_of::<OracleHub>();

#[repr(C)]
#[derive(Clone, Copy)]
pub struct UserPosExtHeader {
    pub magic: u64,
    pub cap: u32,
    pub flags: u32,
} // 16 B

pub const USER_POS_EXT_HDR_SIZE: usize = core::mem::size_of::<UserPosExtHeader>();

const _: () = assert!(core::mem::size_of::<OracleHubEntry>() == 64);
const _: () = assert!(ORACLE_HUB_SIZE == 56 + HUB_MAX_MARKETS * 64);
const _: () = assert!(USER_EXT_SIZE % 8 == 0);
const _: () = assert!(USER_POS_EXT_HDR_SIZE == 16);

/// IX_HUB_INIT (111): [authority(s), hub(w)]
pub(crate) fn hub_init(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 2 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let auth_k = key(&a[0]);
    let hub: &mut OracleHub = load_init(&a[1], pid, ORACLE_HUB_SIZE)?;
    hub.disc = DISC_ORACLE_HUB;
    hub.authority = auth_k;
    hub.n_entries = 0;
    hub.last_update_slot = clock()?.slot;
    Ok(())
}

/// IX_HUB_UPSERT_BATCH (112): [authority(s), hub(w)]
/// Data: [count: u8, count * (slot_idx: u8, market: 32 B, mark_px: u64, oracle_px: u64, imr_bps: u16, mmr_bps: u16)] (53 B/entry)
pub(crate) fn hub_upsert_batch(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.is_empty() || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let auth_k = key(&a[0]);
    let hub: &mut OracleHub = load(&a[1], pid, DISC_ORACLE_HUB, ORACLE_HUB_SIZE)?;
    if hub.authority != auth_k {
        return Err(err(E::BadAccount));
    }
    let count = d[0] as usize;
    const ITEM_LEN: usize = 53;
    if count == 0 || d.len() < 1 + count * ITEM_LEN {
        return Err(err(E::BadData));
    }
    let slot_now = clock()?.slot;
    let mut k = 0;
    while k < count {
        let o = 1 + k * ITEM_LEN;
        let idx = d[o] as usize;
        if idx >= HUB_MAX_MARKETS {
            return Err(err(E::BadData));
        }
        let mut mk = [0u8; 32];
        mk.copy_from_slice(&d[o + 1..o + 33]);
        let mark_px = u64::from_le_bytes(d[o + 33..o + 41].try_into().unwrap());
        let oracle_px = u64::from_le_bytes(d[o + 41..o + 49].try_into().unwrap());
        let imr_bps = u16::from_le_bytes([d[o + 49], d[o + 50]]);
        let mmr_bps = u16::from_le_bytes([d[o + 51], d[o + 52]]);
        if mark_px == 0
            || oracle_px == 0
            || (imr_bps as u64) < spec::MIN_IMR_BPS
            || (mmr_bps as u64) < spec::MIN_MMR_BPS
            || imr_bps <= mmr_bps
            || imr_bps > 10_000
        {
            return Err(err(E::BadData));
        }
        let was_active = hub.entries[idx].active;
        hub.entries[idx] = OracleHubEntry {
            market: mk,
            mark_px,
            oracle_px,
            last_slot: slot_now,
            imr_bps,
            mmr_bps,
            active: 1,
            _pad: [0; 3],
        };
        if was_active == 0 {
            hub.n_entries += 1;
        }
        k += 1;
    }
    hub.last_update_slot = slot_now;
    Ok(())
}

/// Evaluate cross-margin portfolio equity, IMR, and MMR across `User.pos` + dynamic `UserPosExt`
/// using a single read-only `OracleHub` account (O(N) linear scan, constant 1 oracle account).
pub(crate) fn hub_portfolio_health(
    pid: &Address,
    user_acc: &AccountView,
    hub: &OracleHub,
    max_age_slots: u64,
    slot_now: u64,
) -> Result<(i128, u128, u128, usize), ProgramError> {
    let u: &User = load_ref(user_acc, pid, DISC_USER, USER_SIZE)?;
    let mut upnl: i128 = 0;
    let mut imr: u128 = 0;
    let mut mmr: u128 = 0;
    let mut open_cnt: usize = 0;

    let mut eval_pos = |pos: &Pos| -> ProgramResult {
        if pos.market == [0; 32] || (pos.flags & POS_ISO) != 0 || (pos.base == 0 && pos.bid_open == 0 && pos.ask_open == 0) {
            return Ok(());
        }
        // Find market in hub
        let mut found: Option<&OracleHubEntry> = None;
        let mut j = 0;
        while j < HUB_MAX_MARKETS {
            let e = &hub.entries[j];
            if e.active != 0 && e.market == pos.market {
                found = Some(e);
                break;
            }
            j += 1;
        }
        let e = found.ok_or(err(E::Oracle))?;
        if (e.imr_bps as u64) < spec::MIN_IMR_BPS || (e.mmr_bps as u64) < spec::MIN_MMR_BPS || e.imr_bps <= e.mmr_bps {
            return Err(err(E::Oracle));
        }
        if max_age_slots != 0 && slot_now.saturating_sub(e.last_slot) > max_age_slots {
            return Err(err(E::Stale));
        }
        let gross = core::cmp::max((pos.base as i128 + pos.bid_open as i128).abs(), (pos.base as i128 - pos.ask_open as i128).abs()) as u128;
        let notional = gross * (e.mark_px as u128);
        upnl += mulf(pos.base as i128, e.mark_px);
        imr += (notional * (e.imr_bps as u128) + 9999) / 10_000;
        mmr += (notional * (e.mmr_bps as u128) + 9999) / 10_000;
        open_cnt += 1;
        Ok(())
    };

    let mut i = 0;
    while i < MAX_POS {
        eval_pos(&u.pos[i])?;
        i += 1;
    }

    // Evaluate optional dynamic UserPosExt tail (extra positions 16..64)
    let len = user_acc.data_len();
    if len >= USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE {
        let base_ptr = unsafe { user_acc.borrow_unchecked().as_ptr().add(USER_EXT_SIZE) };
        let hdr = unsafe { &*(base_ptr as *const UserPosExtHeader) };
        if hdr.magic == USER_POS_EXT_MAGIC {
            let cap = (hdr.cap as usize).min(USER_POS_EXT_MAX_EXTRA);
            let need = USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE + cap * core::mem::size_of::<Pos>();
            if len >= need {
                let pos_ptr = unsafe { base_ptr.add(USER_POS_EXT_HDR_SIZE) as *const Pos };
                let mut e_i = 0;
                while e_i < cap {
                    let pos = unsafe { &*pos_ptr.add(e_i) };
                    eval_pos(pos)?;
                    e_i += 1;
                }
            }
        }
    }

    let eq = (u.cash as i128) + upnl;
    Ok((eq, imr, mmr, open_cnt))
}

/// IX_HUB_CHECK_MARGIN (113): [user(r), hub(r)]
/// Data: [mode: u8 (0 = require eq >= imr, 1 = require eq >= mmr), max_age_slots: u64 LE]
pub(crate) fn hub_check_margin(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.len() < 9 {
        return Err(err(E::BadData));
    }
    let hub: &OracleHub = load_ref(&a[1], pid, DISC_ORACLE_HUB, ORACLE_HUB_SIZE)?;
    let mode = d[0];
    let max_age = u64::from_le_bytes(d[1..9].try_into().unwrap());
    let slot_now = clock()?.slot;
    let (eq, imr, mmr, _cnt) = hub_portfolio_health(pid, &a[0], hub, max_age, slot_now)?;
    let req = if mode == 0 { imr } else { mmr };
    if eq < (req as i128) {
        return Err(err(E::Margin));
    }
    Ok(())
}

/// IX_USER_EXPAND_POS (114): dynamically `realloc` a single `User` account to hold up to 64 unified cross-margin positions.
/// Accounts: [authority(s), user(w)]
/// Data: [extra_slots: u8 (16 | 32 | 48 => total 32 | 48 | 64 positions)]
pub(crate) fn user_expand_pos(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.is_empty() || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let extra = d[0] as usize;
    if extra == 0 || extra > USER_POS_EXT_MAX_EXTRA || extra % 16 != 0 {
        return Err(err(E::BadData));
    }
    let mut has_legacy_orders = false;
    {
        let u: &User = load_ref(&a[1], pid, DISC_USER, USER_SIZE)?;
        if u.authority != key(&a[0]) {
            return Err(err(E::BadAccount));
        }
        for p in u.pos.iter() {
            if p.market == [0; 32] {
                break;
            }
            if p.n_orders != 0 {
                has_legacy_orders = true;
                break;
            }
        }
    }
    let had_ext_magic = user_ext_ref(&a[1], pid).is_some();
    // Prevent initializing UserExt with an empty shard_mask while legacy resting shard orders exist (D-C4).
    if !had_ext_magic && has_legacy_orders {
        return Err(err(E::BadData));
    }
    let want = USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE + extra * core::mem::size_of::<Pos>();
    if a[1].data_len() < want {
        a[1].resize(want)?;
    }
    // Ensure UserExt magic is initialized if account was previously plain 2,048 B
    let ext = user_ext_raw_mut(&a[1], pid)?;
    if ext.magic != USER_EXT_MAGIC {
        ext.magic = USER_EXT_MAGIC;
        ext.markets = [[0u8; 32]; MAX_POS];
        ext.shard_mask = [0u64; MAX_POS];
    }
    let hdr_ptr = unsafe { a[1].borrow_unchecked_mut().as_mut_ptr().add(USER_EXT_SIZE) as *mut UserPosExtHeader };
    let hdr = unsafe { &mut *hdr_ptr };
    if hdr.magic != USER_POS_EXT_MAGIC {
        hdr.magic = USER_POS_EXT_MAGIC;
        hdr.cap = extra as u32;
        hdr.flags = 0;
    } else if (hdr.cap as usize) < extra {
        hdr.cap = extra as u32;
    }
    Ok(())
}

/// Returns `true` if `user_acc` has an initialized `UserPosExt` tail containing any active position (slots 16..63).
#[inline(always)]
pub(crate) fn has_active_ext_pos(user_acc: &AccountView) -> bool {
    let len = user_acc.data_len();
    if len < USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE {
        return false;
    }
    let data = unsafe { user_acc.borrow_unchecked() };
    let hp = unsafe { data.as_ptr().add(USER_EXT_SIZE) };
    let hdr = unsafe { &*(hp as *const UserPosExtHeader) };
    if hdr.magic != USER_POS_EXT_MAGIC {
        return false;
    }
    let cap = (hdr.cap as usize).min(USER_POS_EXT_MAX_EXTRA);
    let need = USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE + cap * core::mem::size_of::<Pos>();
    if len < need || cap == 0 {
        return false;
    }
    let pp = unsafe { hp.add(USER_POS_EXT_HDR_SIZE) as *const Pos };
    let mut i = 0;
    while i < cap {
        let p = unsafe { &*pp.add(i) };
        if p.market != [0; 32]
            && (p.base != 0
                || p.bid_open != 0
                || p.ask_open != 0
                || p.n_orders != 0
                || p.iso_margin != 0
                || (p.flags & (POS_ISO | POS_PIN | POS_GRID_ACTIVE)) != 0)
        {
            return true;
        }
        i += 1;
    }
    false
}

/// Max hub staleness during live GridBook taker / withdraw / liq cross-margin checks (~60s at 2.5 slots/s).
pub const HUB_TAKER_MAX_AGE_SLOTS: u64 = 150;

/// Split-borrow a writable `User` account into disjoint `&mut User` ([0..USER_SIZE)) and optional
/// trailing `&mut [Pos]` ([USER_EXT_SIZE + 16 ..)) for up to 64 unified cross-margin positions.
#[inline(always)]
pub(crate) fn load_user_with_pos<'a>(
    a: &'a AccountView,
    pid: &Address,
) -> Result<(&'a mut User, &'a mut [Pos]), ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < USER_SIZE {
        return Err(err(E::BadAccount));
    }
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<User>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if unsafe { *(p as *const u64) } != DISC_USER {
        return Err(err(E::BadAccount));
    }
    let u = unsafe { &mut *(p as *mut User) };
    let len = a.data_len();
    let ext_pos: &mut [Pos] = if len >= USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE {
        let hp = unsafe { p.add(USER_EXT_SIZE) };
        let hdr = unsafe { &*(hp as *const UserPosExtHeader) };
        if hdr.magic == USER_POS_EXT_MAGIC {
            let cap = (hdr.cap as usize).min(USER_POS_EXT_MAX_EXTRA);
            let need = USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE + cap * core::mem::size_of::<Pos>();
            if len >= need && cap > 0 {
                let pp = unsafe { hp.add(USER_POS_EXT_HDR_SIZE) as *mut Pos };
                unsafe { core::slice::from_raw_parts_mut(pp, cap) }
            } else {
                &mut []
            }
        } else {
            &mut []
        }
    } else {
        &mut []
    };
    Ok((u, ext_pos))
}

#[inline(always)]
pub(crate) fn pos_ref<'a>(u: &'a User, ext: &'a [Pos], pi: usize) -> &'a Pos {
    if pi < MAX_POS { &u.pos[pi] } else { &ext[pi - MAX_POS] }
}

#[inline(always)]
pub(crate) fn pos_mut<'a>(u: &'a mut User, ext: &'a mut [Pos], pi: usize) -> &'a mut Pos {
    if pi < MAX_POS { &mut u.pos[pi] } else { &mut ext[pi - MAX_POS] }
}

/// Read-only base position size for `mk` across `User.pos[0..16]` + optional `UserPosExt[0..48]`.
pub(crate) fn user_pos_base(user_acc: &AccountView, pid: &Address, mk: &Key) -> Result<i64, ProgramError> {
    let u: &User = load_ref(user_acc, pid, DISC_USER, USER_SIZE)?;
    let mut i = 0;
    while i < MAX_POS {
        if u.pos[i].market == *mk {
            return Ok(u.pos[i].base);
        }
        if u.pos[i].market == [0; 32] {
            break;
        }
        i += 1;
    }
    let len = user_acc.data_len();
    if len >= USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE {
        let base_ptr = unsafe { user_acc.borrow_unchecked().as_ptr().add(USER_EXT_SIZE) };
        let hdr = unsafe { &*(base_ptr as *const UserPosExtHeader) };
        if hdr.magic == USER_POS_EXT_MAGIC {
            let cap = (hdr.cap as usize).min(USER_POS_EXT_MAX_EXTRA);
            let need = USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE + cap * core::mem::size_of::<Pos>();
            if len >= need {
                let pos_ptr = unsafe { base_ptr.add(USER_POS_EXT_HDR_SIZE) as *const Pos };
                let mut e_i = 0;
                while e_i < cap {
                    let p = unsafe { &*pos_ptr.add(e_i) };
                    if p.market == *mk {
                        return Ok(p.base);
                    }
                    e_i += 1;
                }
            }
        }
    }
    Ok(0)
}

/// Find or allocate a position slot across `User.pos[0..16]` and optional `UserPosExt[0..cap]`.
pub(crate) fn pos_idx_ext(u: &mut User, ext: &mut [Pos], mk: &Key, funding_index: i64) -> Result<usize, ProgramError> {
    let mut free = usize::MAX;
    for (i, p) in u.pos.iter().enumerate() {
        if p.market == *mk {
            return Ok(i);
        }
        if p.market == [0; 32] && free == usize::MAX {
            free = i;
        }
    }
    for (j, p) in ext.iter().enumerate() {
        if p.market == *mk {
            return Ok(MAX_POS + j);
        }
        if p.market == [0; 32] && free == usize::MAX {
            free = MAX_POS + j;
        }
    }
    if free == usize::MAX {
        return Err(err(E::Cap));
    }
    let empty_pos = Pos {
        market: *mk,
        base: 0,
        funding_snap: funding_index,
        bid_open: 0,
        ask_open: 0,
        n_orders: 0,
        cost: 0,
        iso_margin: 0,
        flags: 0,
    };
    *pos_mut(u, ext, free) = empty_pos;
    Ok(free)
}

/// Compact flat slots in `User.pos` and clear idle slots in `UserPosExt`.
pub(crate) fn gc_pos_ext(u: &mut User, ext: &mut [Pos]) {
    gc_pos(u);
    for p in ext.iter_mut() {
        if p.market == [0; 32] {
            continue;
        }
        if p.base == 0 {
            p.cost = 0;
            p.flags &= POS_ISO | POS_PIN | POS_GRID_ACTIVE;
            if p.bid_open == 0 && p.ask_open == 0 && p.n_orders == 0 && p.iso_margin == 0 && p.flags == 0 {
                p.market = [0; 32];
            }
        }
    }
}

/// Settle funding across `User.pos` + `UserPosExt`. When `allow_missing_others` is true
/// (OracleHub or reduce-only paths), settles any market present in `mkts` without requiring
/// every other open position's Market account to be passed.
pub(crate) fn settle_funding_ext(
    pid: &Address,
    u: &mut User,
    ext: &mut [Pos],
    mkts: &[AccountView],
    allow_missing_others: bool,
) -> ProgramResult {
    let settle_one = |cash: &mut i64, p: &mut Pos| -> ProgramResult {
        if p.market == [0; 32] {
            return Ok(());
        }
        let m = match find_market(pid, &p.market, mkts) {
            Ok(m) => m,
            Err(_) if allow_missing_others => return Ok(()),
            Err(e) => return Err(e),
        };
        let idx = m.funding_index;
        let dd = idx as i128 - p.funding_snap as i128;
        let pay = if dd == 0 {
            0
        } else {
            let r = mulf(dd, p.base.unsigned_abs());
            if p.base < 0 { -r } else { r }
        };
        if p.flags & POS_ISO != 0 {
            p.iso_margin = i64c(p.iso_margin as i128 - pay)?;
        } else {
            *cash = i64c(*cash as i128 - pay)?;
        }
        p.funding_snap = idx;
        Ok(())
    };
    for i in 0..MAX_POS {
        if u.pos[i].market == [0; 32] {
            break;
        }
        let mut cash = u.cash;
        settle_one(&mut cash, &mut u.pos[i])?;
        u.cash = cash;
    }
    for p in ext.iter_mut() {
        if p.market == [0; 32] {
            continue;
        }
        let mut cash = u.cash;
        settle_one(&mut cash, p)?;
        u.cash = cash;
    }
    Ok(())
}

/// Unified 64-position worst-case initial-margin check for `GridBook` taker fills.
/// Uses the active `Market` account for `mk` and either the single `OracleHub` account (constant
/// 1 read-only account for all 64 positions) or legacy per-market accounts in `mkts`.
#[inline(never)]
pub(crate) fn worst_ok_ext(
    pid: &Address,
    u: &User,
    ext: &[Pos],
    pi: usize,
    mkts: &[AccountView],
    hub: Option<&OracleHub>,
    collat: Option<(&collat::CollateralRegistry, &collat::UserCollat)>,
    nw: Now,
    m: &Market,
    mk: &Key,
    bid: bool,
    qty: u64,
    worst: u64,
    taker_bps: u64,
) -> bool {
    let (mut eq, mut im) = (u.cash as i128, 0i128);
    let mut acc_pos = |p: &Pos| -> bool {
        if p.market == [0; 32] || (p.flags & POS_ISO) != 0 {
            return true;
        }
        if p.base == 0 && p.bid_open == 0 && p.ask_open == 0 {
            return true;
        }
        let (px, ib) = if p.market == *mk {
            (mark(m), m.imr_bps + band_bps(m))
        } else if let Some(h) = hub {
            let mut found: Option<&OracleHubEntry> = None;
            let mut j = 0;
            while j < HUB_MAX_MARKETS {
                let e = &h.entries[j];
                if e.active != 0 && e.market == p.market {
                    found = Some(e);
                    break;
                }
                j += 1;
            }
            let Some(e) = found else { return false };
            if (e.imr_bps as u64) < spec::MIN_IMR_BPS || (e.mmr_bps as u64) < spec::MIN_MMR_BPS || e.imr_bps <= e.mmr_bps {
                return false;
            }
            if nw.0.saturating_sub(e.last_slot) > HUB_TAKER_MAX_AGE_SLOTS {
                return false;
            }
            (e.mark_px, e.imr_bps as u64)
        } else {
            let Ok(om) = find_market(pid, &p.market, mkts) else { return false };
            if stale(om, nw) {
                return false;
            }
            (mark(om), om.imr_bps + band_bps(om))
        };
        eq += mulf(p.base as i128, px);
        let gross = core::cmp::max((p.base as i128 + p.bid_open as i128).abs(), (p.base as i128 - p.ask_open as i128).abs());
        im += bps_up(mulf(gross, px), ib);
        true
    };
    for p in u.pos.iter() {
        if p.market == [0; 32] {
            break;
        }
        if !acc_pos(p) { return false; }
    }
    for p in ext.iter() {
        if !acc_pos(p) { return false; }
    }

    let p = pos_ref(u, ext, pi);
    let (px, q) = (mark(m), qty as i128);
    let post_base_i128 = if bid { p.base as i128 + q } else { p.base as i128 - q };
    let Ok(post_base) = i64::try_from(post_base_i128) else { return false };

    let mut collat_eq_imr: i128 = 0;
    let mut wrong_way_imr: i128 = 0;
    if let Some((reg, uc)) = collat {
        let Ok(ce) = collat::evaluate_collat_equity(
            pid,
            u,
            ext,
            reg,
            uc,
            mkts,
            hub,
            nw,
            true,
            Some((mk, post_base)),
        ) else {
            return false;
        };
        collat_eq_imr = ce.eq_imr;
        wrong_way_imr = ce.wrong_way_imr;
    }

    let nt = mulf(q, worst);
    let slip = if bid { nt - mulf(q, px) } else { mulf(q, px) - nt };
    let eq_w = eq + collat_eq_imr - slip.max(0) - bps_up(nt, taker_bps);
    let gross = |b: i128| core::cmp::max((b + p.bid_open as i128).abs(), (b - p.ask_open as i128).abs());
    let (g0, g1) = (gross(p.base as i128), gross(post_base_i128));
    if m.max_position != 0 && g1 > m.max_position as i128 {
        return false;
    }
    let ib = m.imr_bps + band_bps(m);
    let im_w = (if g1 > g0 { im - bps_up(mulf(g0, px), ib) + bps_up(mulf(g1, px), ib) } else { im })
        + wrong_way_imr;
    eq_w >= im_w
}

/// Split-borrow a writable `User` account into 3 strictly disjoint regions:
/// `&mut User` ([0..2048)), optional `&mut UserExt` ([2048..2696)), and `&mut [Pos]` ([2712..)).
#[inline(always)]
pub(crate) fn load_user_full<'a>(
    a: &'a AccountView,
    pid: &Address,
) -> Result<(&'a mut User, Option<&'a mut UserExt>, &'a mut [Pos]), ProgramError> {
    if !a.owned_by(pid) || !a.is_writable() || a.data_len() < USER_SIZE {
        return Err(err(E::BadAccount));
    }
    let p = a.data_ptr() as *mut u8;
    if (p as usize) & (core::mem::align_of::<User>() - 1) != 0 {
        return Err(err(E::BadAccount));
    }
    if unsafe { *(p as *const u64) } != DISC_USER {
        return Err(err(E::BadAccount));
    }
    let u = unsafe { &mut *(p as *mut User) };
    let len = a.data_len();
    let ext = if len >= USER_EXT_SIZE {
        let ep = unsafe { p.add(USER_SIZE) };
        if (ep as usize) & (core::mem::align_of::<UserExt>() - 1) == 0
            && unsafe { *(ep as *const u64) } == USER_EXT_MAGIC
        {
            Some(unsafe { &mut *(ep as *mut UserExt) })
        } else {
            None
        }
    } else {
        None
    };
    let ext_pos: &mut [Pos] = if len >= USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE {
        let hp = unsafe { p.add(USER_EXT_SIZE) };
        let hdr = unsafe { &*(hp as *const UserPosExtHeader) };
        if hdr.magic == USER_POS_EXT_MAGIC {
            let cap = (hdr.cap as usize).min(USER_POS_EXT_MAX_EXTRA);
            let need = USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE + cap * core::mem::size_of::<Pos>();
            if len >= need && cap > 0 {
                let pp = unsafe { hp.add(USER_POS_EXT_HDR_SIZE) as *mut Pos };
                unsafe { core::slice::from_raw_parts_mut(pp, cap) }
            } else {
                &mut []
            }
        } else {
            &mut []
        }
    } else {
        &mut []
    };
    Ok((u, ext, ext_pos))
}

/// Base no-profit cross-margin `(eq_np_base, im_base)` without RWA collateral (used by `collat_withdraw`).
#[inline(never)]
pub(crate) fn health_np_ext_inner(
    pid: &Address,
    u: &User,
    ext: &[Pos],
    mkts: &[AccountView],
    hub: Option<&OracleHub>,
    nw: Now,
) -> Result<(i128, i128), ProgramError> {
    let (mut eq, mut im) = (u.cash as i128, 0i128);
    let mut eval_one = |p: &Pos| -> ProgramResult {
        if p.market == [0; 32] || (p.flags & POS_ISO) != 0 {
            return Ok(());
        }
        if p.base == 0 && p.bid_open == 0 && p.ask_open == 0 {
            return Ok(());
        }
        let (px, ib) = match find_market(pid, &p.market, mkts) {
            Ok(m) => {
                if stale(m, nw) {
                    return Err(err(E::Stale));
                }
                (mark(m), m.imr_bps + band_bps(m))
            }
            Err(_) => {
                let h = hub.ok_or(err(E::BadAccount))?;
                let mut found: Option<&OracleHubEntry> = None;
                let mut j = 0;
                while j < HUB_MAX_MARKETS {
                    let e = &h.entries[j];
                    if e.active != 0 && e.market == p.market {
                        found = Some(e);
                        break;
                    }
                    j += 1;
                }
                let e = found.ok_or(err(E::Oracle))?;
                if (e.imr_bps as u64) < spec::MIN_IMR_BPS || (e.mmr_bps as u64) < spec::MIN_MMR_BPS || e.imr_bps <= e.mmr_bps {
                    return Err(err(E::Oracle));
                }
                if nw.0.saturating_sub(e.last_slot) > HUB_TAKER_MAX_AGE_SLOTS {
                    return Err(err(E::Stale));
                }
                (e.mark_px, e.imr_bps as u64)
            }
        };
        eq += np_value(p.base, p.cost, px);
        let gross = core::cmp::max((p.base as i128 + p.bid_open as i128).abs(), (p.base as i128 - p.ask_open as i128).abs());
        im += bps_up(mulf(gross, px), ib);
        Ok(())
    };
    for p in u.pos.iter() {
        if p.market == [0; 32] {
            break;
        }
        eval_one(p)?;
    }
    for p in ext.iter() {
        eval_one(p)?;
    }
    Ok((eq, im))
}

/// No-profit withdrawal health check across all 0..64 unified positions (`User.pos` + `UserPosExt`) + RWA collateral.
pub(crate) fn health_np_ext(
    pid: &Address,
    u: &User,
    ext: &[Pos],
    mkts: &[AccountView],
    hub: Option<&OracleHub>,
    collat: Option<(&collat::CollateralRegistry, &collat::UserCollat)>,
    nw: Now,
) -> Result<(i128, i128), ProgramError> {
    let (mut eq, mut im) = health_np_ext_inner(pid, u, ext, mkts, hub, nw)?;
    if let Some((reg, uc)) = collat {
        let ce = collat::evaluate_collat_equity(pid, u, ext, reg, uc, mkts, hub, nw, true, None)?;
        eq += ce.eq_imr;
        im += ce.wrong_way_imr;
    }
    Ok((eq, im))
}

/// IX_HUB_SET_AUTH (115): rotate OracleHub authority. Accounts: [cur_authority(s), hub(w)], Data: [new_authority: 32 B].
pub(crate) fn hub_set_auth(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.len() < 32 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let hub: &mut OracleHub = load(&a[1], pid, DISC_ORACLE_HUB, ORACLE_HUB_SIZE)?;
    if hub.authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }
    let mut next = [0u8; 32];
    next.copy_from_slice(&d[0..32]);
    if next == [0u8; 32] {
        return Err(err(E::BadData));
    }
    hub.authority = next;
    Ok(())
}

/// Load an optional `OracleHub` from `extras` and STRICTLY verify its authority matches `m.admin`.
/// Prevents attackers or compromised hot `session_auth` keepers from passing spoofed `OracleHub` accounts.
#[inline(always)]
pub(crate) fn load_trusted_hub<'a>(
    extras: &'a [AccountView],
    pid: &Address,
    m: &Market,
) -> Result<Option<&'a OracleHub>, ProgramError> {
    for extra in extras {
        if disc_of(extra) == DISC_ORACLE_HUB {
            let hub: &OracleHub = load_ref(extra, pid, DISC_ORACLE_HUB, ORACLE_HUB_SIZE)?;
            if hub.authority != m.admin {
                return Err(err(E::BadAccount));
            }
            return Ok(Some(hub));
        }
    }
    Ok(None)
}

#[inline(always)]
pub(crate) fn pos_find_ext(u: &User, ext: &[Pos], mk: &Key) -> Option<usize> {
    for (i, p) in u.pos.iter().enumerate() {
        if p.market == *mk {
            return Some(i);
        }
        if p.market == [0; 32] {
            break;
        }
    }
    for (j, p) in ext.iter().enumerate() {
        if p.market == *mk {
            return Some(MAX_POS + j);
        }
    }
    None
}

#[inline(always)]
pub(crate) fn credit_ext(u: &mut User, ext: &mut [Pos], pi: usize, d: i128) -> ProgramResult {
    let p = pos_mut(u, ext, pi);
    if (p.flags & POS_ISO) != 0 {
        p.iso_margin = i64c(p.iso_margin as i128 + d)?;
    } else {
        u.cash = i64c(u.cash as i128 + d)?;
    }
    Ok(())
}

/// Worst-case initial-margin check for an ISOLATED (`POS_ISO`) GridBook position.
pub(crate) fn worst_ok_iso(
    p: &Pos,
    m: &Market,
    bid: bool,
    qty: u64,
    worst: u64,
    taker_bps: u64,
) -> bool {
    let (px, q) = (mark(m), qty as i128);
    let eq = p.iso_margin as i128 + mulf(p.base as i128, px);
    let nt = mulf(q, worst);
    let slip = if bid { nt - mulf(q, px) } else { mulf(q, px) - nt };
    let eq_w = eq - slip.max(0) - bps_up(nt, taker_bps);
    let gross = |b: i128| core::cmp::max((b + p.bid_open as i128).abs(), (b - p.ask_open as i128).abs());
    let g1 = gross(if bid { p.base as i128 + q } else { p.base as i128 - q });
    if m.max_position != 0 && g1 > m.max_position as i128 {
        return false;
    }
    let ib = m.imr_bps + band_bps(m);
    let im_w = bps_up(mulf(g1, px), ib);
    eq_w >= im_w
}

/// Base cross-margin `(eq_base, im_base, mm_base)` across 0..64 positions without RWA collateral.
#[inline(never)]
pub(crate) fn cross_health_base_ext(
    pid: &Address,
    u: &User,
    ext: &[Pos],
    mkts: &[AccountView],
    hub: Option<&OracleHub>,
    nw: Now,
    need_fresh: bool,
) -> Result<(i128, i128, i128), ProgramError> {
    let (mut eq, mut im, mut mm) = (u.cash as i128, 0i128, 0i128);
    let mut acc = |p: &Pos| -> ProgramResult {
        if p.market == [0; 32] || (p.flags & POS_ISO) != 0 {
            return Ok(());
        }
        if p.base == 0 && p.bid_open == 0 && p.ask_open == 0 {
            return Ok(());
        }
        let (px, ib, mb) = match find_market(pid, &p.market, mkts) {
            Ok(m) => {
                if need_fresh && stale(m, nw) {
                    return Err(err(E::Stale));
                }
                let b = band_bps(m);
                (mark(m), m.imr_bps + b, m.mmr_bps + b)
            }
            Err(_) => {
                let h = hub.ok_or(err(E::BadAccount))?;
                let mut found: Option<&OracleHubEntry> = None;
                let mut j = 0;
                while j < HUB_MAX_MARKETS {
                    let e = &h.entries[j];
                    if e.active != 0 && e.market == p.market {
                        found = Some(e);
                        break;
                    }
                    j += 1;
                }
                let e = found.ok_or(err(E::Oracle))?;
                if (e.imr_bps as u64) < spec::MIN_IMR_BPS || (e.mmr_bps as u64) < spec::MIN_MMR_BPS || e.imr_bps <= e.mmr_bps {
                    return Err(err(E::Oracle));
                }
                if need_fresh && nw.0.saturating_sub(e.last_slot) > HUB_TAKER_MAX_AGE_SLOTS {
                    return Err(err(E::Stale));
                }
                (e.mark_px, e.imr_bps as u64, e.mmr_bps as u64)
            }
        };
        eq += mulf(p.base as i128, px);
        let gross = core::cmp::max((p.base as i128 + p.bid_open as i128).abs(), (p.base as i128 - p.ask_open as i128).abs());
        im += bps_up(mulf(gross, px), ib);
        mm += bps_up(mulf(gross, px), mb);
        Ok(())
    };
    for p in u.pos.iter() {
        if p.market == [0; 32] { break; }
        acc(p)?;
    }
    for p in ext.iter() {
        acc(p)?;
    }
    Ok((eq, im, mm))
}

/// Unified 0..64 position health `(equity_mmr, imr_eff, mmr)` for orders, liquidation & ADL (isolated or cross).
/// For cross accounts holding RWA collateral:
/// - `eq = eq_base + collat_eq_mmr` (exact MMR equity for liquidation checks `eq >= mm`)
/// - `im = im_base + wrong_way_imr + (collat_eq_mmr - collat_eq_imr)` so `eq >= im` is mathematically
///   identical to `eq_base + collat_eq_imr >= im_base + wrong_way_imr`!
#[inline(never)]
pub(crate) fn phealth_ext(
    pid: &Address,
    u: &User,
    ext: &[Pos],
    pi: usize,
    mkts: &[AccountView],
    hub: Option<&OracleHub>,
    collat: Option<(&collat::CollateralRegistry, &collat::UserCollat)>,
    nw: Now,
    need_fresh: bool,
) -> Result<(i128, i128, i128), ProgramError> {
    let tp = pos_ref(u, ext, pi);
    if (tp.flags & POS_ISO) != 0 {
        let m = find_market(pid, &tp.market, mkts)?;
        if need_fresh && stale(m, nw) && (tp.base != 0 || tp.bid_open != 0 || tp.ask_open != 0) {
            return Err(err(E::Stale));
        }
        let (px, b) = (mark(m), band_bps(m));
        let gross = core::cmp::max((tp.base as i128 + tp.bid_open as i128).abs(), (tp.base as i128 - tp.ask_open as i128).abs());
        return Ok((
            tp.iso_margin as i128 + mulf(tp.base as i128, px),
            bps_up(mulf(gross, px), m.imr_bps + b),
            bps_up(mulf(gross, px), m.mmr_bps + b),
        ));
    }
    let (mut eq, mut im, mm) = cross_health_base_ext(pid, u, ext, mkts, hub, nw, need_fresh)?;
    if let Some((reg, uc)) = collat {
        let ce = collat::evaluate_collat_equity(pid, u, ext, reg, uc, mkts, hub, nw, need_fresh, None)?;
        eq += ce.eq_mmr;
        im += ce.wrong_way_imr + (ce.eq_mmr - ce.eq_imr);
    }
    Ok((eq, im, mm))
}
