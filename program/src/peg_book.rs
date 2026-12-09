//! Zero-Cancel Oracle-Anchored Hybrid CLOB (`PegBook` v3.3)
//!
//! Attaches up to `8` parametric, zero-cancel Market Maker quote curves directly alongside
//! `GridBook` (sharing `GridBook.mms[0..8]` zero-write-lock fill accumulators and `IX_GRID_CLAIM`):
//! - Takers supply a fresh Ed25519-signed `(fair_px, ts_ms, conf_bps)` message (`SOLPEG01`) via
//!   the preceding `Ed25519SigVerify` precompile (single signer or `PxQuorum` m-of-n).
//! - Monotonic `last_ts_ms` + bounded `max_age_ms` eliminate stale-quote cherry-picking (LVR).
//! - Intra-slot Avellaneda-Stoikov inventory skew dynamically shifts bid/ask prices on every fill
//!   from live `base_inv + gb.mms[mm_idx].base_delta` with ZERO MM cancel/requote transactions.
//! - Volatility-linked spread widening (`base_spread_bps + conf_bps * vol_mult_bps / 10_000`)
//!   automatically widens during cross-venue dispersion spikes and tightens when calm.
//! - Single-loop NBBO matching inside `grid_book::grid_take_internal` pits `PegBook` curves
//!   against passive `GridBook` 2-Tier Bitmap resting orders on strict price priority.
//!
//! NOTE (Space Shuttle Warning):
//! Every rounding direction, monotonic `last_ts_ms` gate, and intra-slot inventory cap in this
//! module exists to prevent toxic-flow LVR and cherry-picking under adversarial order flow.
//! Do not simplify bounds or relax checks without re-proving `program-tests/tests/peg_book.rs`.

use super::*;

pub const DISC_PEG_BOOK: u64 = 0x5045525050454731; // "PERPPEG1"
pub const PEG_MAX_MMS: usize = grid_book::MAX_MMS; // 8 (1-to-1 with GridBook.mms[0..8])
pub const PEG_TIERS: usize = 4;
pub const PEG_MAX_AGE_MS_CAP: u32 = 10_000;
pub const PEG_DEFAULT_MAX_AGE_MS: u32 = 2_000;
pub const PEG_MAX_CONF_BPS: u16 = 500;
pub const PEG_MAX_VOL_ADD_BPS: u64 = 500;
pub const PEG_DEFAULT_MAX_DEV_MARK_BPS: u64 = 500; // 5% guard vs Market.mark_px

#[repr(C)]
#[derive(Clone, Copy)]
pub struct PegCurve {
    pub max_long: i64,             // hard max net long inventory in lots (>= 0)
    pub max_short: i64,            // hard max net short magnitude in lots (>= 0; inv >= -max_short)
    pub max_qty_per_slot: u64,     // per-slot toxic-flow cap in lots (0 = unlimited)
    pub slot_bid_filled: u64,      // lots MM bought (taker sold) in `last_fill_slot`
    pub slot_ask_filled: u64,      // lots MM sold (taker bought) in `last_fill_slot`
    pub last_fill_slot: u64,       // slot of `slot_*_filled`
    pub base_inv: i64,             // claimed baseline inventory; live inv = base_inv + gb.mms[i].base_delta
    pub level_lots: [u64; PEG_TIERS],
    pub base_spread_bps: [u16; PEG_TIERS],
    pub skew_max_bps: u16,         // Avellaneda-Stoikov skew in bps at 100% inventory limit
    pub vol_mult_bps: u16,         // conf_bps multiplier (10_000 = 1.0x)
    pub min_spread_bps: u16,       // hard floor half-spread in bps
    pub max_dev_mark_bps: u16,     // auto-pause if |fair_px - mark| > max_dev_mark_bps (0 => 500 bps)
    pub enabled: u8,               // 1 = live, 0 = paused
    pub n_levels: u8,              // 1..=4 active tiers
    pub _pad: [u8; 22],
} // 128 B

#[repr(C)]
pub struct PegBook {
    pub disc: u64,
    pub market: Key,
    pub grid_book: Key,
    pub px_signer: Key,            // single Ed25519 pubkey OR PxQuorum account address
    pub last_px: u64,
    pub last_ts_ms: u64,           // strictly monotonic millisecond timestamp (blocks cherry-picking)
    pub last_slot: u64,
    pub last_conf_bps: u16,
    pub last_flags: u16,           // bit 0 = pause_pegged
    pub max_age_ms: u32,
    pub quorum_mode: u8,           // 0 = single key, 1 = PxQuorum account
    pub _pad: [u8; 7],
    pub curves: [PegCurve; PEG_MAX_MMS],
} // 144 + 8 * 128 = 1,168 B

pub const PEG_CURVE_SIZE: usize = core::mem::size_of::<PegCurve>();
pub const PEG_BOOK_SIZE: usize = core::mem::size_of::<PegBook>();

const _: () = assert!(PEG_CURVE_SIZE == 128);
const _: () = assert!(PEG_BOOK_SIZE == 144 + PEG_MAX_MMS * 128);

/// IX_PEG_INIT (117): Admin-only initialization of a `PegBook` attached to `(market, grid_book)`.
/// Accounts: `[admin_signer, market(r), grid_book(r), peg_book(w), ...optional(multisig, px_quorum)]`
/// Data: `[px_signer: 32 B, max_age_ms: u32 LE, quorum_mode: u8]` (37 B)
pub(crate) fn peg_init(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() < 37 {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    if !auth(pid, &m.admin, a) {
        return Err(err(E::BadAccount));
    }
    let mk = key(&a[1]);
    let gb: &grid_book::GridBook = load_ref(&a[2], pid, grid_book::DISC_GRID_BOOK, grid_book::GRID_BOOK_SIZE)?;
    if gb.market != mk {
        return Err(err(E::BadAccount));
    }
    let mut signer = [0u8; 32];
    signer.copy_from_slice(&d[0..32]);
    let max_age_ms = u32::from_le_bytes([d[32], d[33], d[34], d[35]]);
    let quorum_mode = d[36];
    if signer == [0u8; 32] || quorum_mode > 1 || max_age_ms > PEG_MAX_AGE_MS_CAP {
        return Err(err(E::BadData));
    }
    if quorum_mode == 1 {
        let qx = a[4..]
            .iter()
            .find(|x| key(x) == signer && x.owned_by(pid))
            .ok_or(err(E::BadAccount))?;
        let _ = load_ref::<PxQuorum>(qx, pid, DISC_PX_QUORUM, PX_QUORUM_SIZE)?;
    }
    let pb: &mut PegBook = load_init(&a[3], pid, PEG_BOOK_SIZE)?;
    pb.disc = DISC_PEG_BOOK;
    pb.market = mk;
    pb.grid_book = key(&a[2]);
    pb.px_signer = signer;
    pb.max_age_ms = if max_age_ms == 0 { PEG_DEFAULT_MAX_AGE_MS } else { max_age_ms };
    pb.quorum_mode = quorum_mode;
    Ok(())
}

/// IX_PEG_SET_SIGNER (119): Admin-only rotation of `PegBook.px_signer` and freshness bound.
/// Accounts: `[admin_signer, market(r), peg_book(w), ...optional(multisig, px_quorum)]`
/// Data: `[px_signer: 32 B, max_age_ms: u32 LE, quorum_mode: u8]` (37 B)
pub(crate) fn peg_set_signer(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() < 37 {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    if !auth(pid, &m.admin, a) {
        return Err(err(E::BadAccount));
    }
    let mk = key(&a[1]);
    let pb: &mut PegBook = load(&a[2], pid, DISC_PEG_BOOK, PEG_BOOK_SIZE)?;
    if pb.market != mk {
        return Err(err(E::BadAccount));
    }
    let mut signer = [0u8; 32];
    signer.copy_from_slice(&d[0..32]);
    let max_age_ms = u32::from_le_bytes([d[32], d[33], d[34], d[35]]);
    let quorum_mode = d[36];
    if signer == [0u8; 32] || quorum_mode > 1 || max_age_ms > PEG_MAX_AGE_MS_CAP {
        return Err(err(E::BadData));
    }
    if quorum_mode == 1 {
        let qx = a[3..]
            .iter()
            .find(|x| key(x) == signer && x.owned_by(pid))
            .ok_or(err(E::BadAccount))?;
        let _ = load_ref::<PxQuorum>(qx, pid, DISC_PX_QUORUM, PX_QUORUM_SIZE)?;
    }
    pb.px_signer = signer;
    pb.quorum_mode = quorum_mode;
    pb.max_age_ms = if max_age_ms == 0 { PEG_DEFAULT_MAX_AGE_MS } else { max_age_ms };
    pb.last_px = 0;
    pb.last_slot = 0;
    Ok(())
}

/// IX_PEG_SET_CURVE (118): Registered GridBook MM sets its Zero-Cancel Parametric Quote Curve.
/// Accounts: `[mm_authority(s), market(r), grid_book(r), peg_book(w)]`
/// Data (84 B):
///   [0]: mm_idx (u8)
///   [1]: enabled (u8: 0|1)
///   [2]: n_levels (u8: 1..=4 when enabled)
///   [3]: _pad
///   [4..12]: max_long (i64 LE)
///   [12..20]: max_short (i64 LE)
///   [20..28]: max_qty_per_slot (u64 LE)
///   [28..36]: base_inv (i64 LE)
///   [36..38]: skew_max_bps (u16 LE)
///   [38..40]: vol_mult_bps (u16 LE)
///   [40..42]: min_spread_bps (u16 LE)
///   [42..44]: max_dev_mark_bps (u16 LE)
///   [44..52]: base_spread_bps ([u16; 4] LE)
///   [52..84]: level_lots ([u64; 4] LE)
pub(crate) fn peg_set_curve(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 4 || d.len() < 84 || !sg(pid, &a[0]) {
        return Err(err(E::BadData));
    }
    let mk = key(&a[1]);
    let _m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let gb: &grid_book::GridBook = load_ref(&a[2], pid, grid_book::DISC_GRID_BOOK, grid_book::GRID_BOOK_SIZE)?;
    if gb.market != mk {
        return Err(err(E::BadAccount));
    }
    let mm_idx = d[0] as usize;
    if mm_idx >= PEG_MAX_MMS || gb.mms[mm_idx].authority != key(&a[0]) || gb.mms[mm_idx].user == [0; 32] {
        return Err(err(E::BadAccount));
    }
    let pb: &mut PegBook = load(&a[3], pid, DISC_PEG_BOOK, PEG_BOOK_SIZE)?;
    if pb.market != mk || pb.grid_book != key(&a[2]) {
        return Err(err(E::BadAccount));
    }

    let enabled = d[1];
    let n_levels = d[2];
    if enabled > 1 || n_levels as usize > PEG_TIERS || (enabled == 1 && n_levels == 0) {
        return Err(err(E::BadData));
    }
    let max_long = i64::from_le_bytes(d[4..12].try_into().unwrap());
    let max_short = i64::from_le_bytes(d[12..20].try_into().unwrap());
    let max_qty_per_slot = u64::from_le_bytes(d[20..28].try_into().unwrap());
    let base_inv = i64::from_le_bytes(d[28..36].try_into().unwrap());
    let skew_max_bps = u16::from_le_bytes([d[36], d[37]]);
    let vol_mult_bps = u16::from_le_bytes([d[38], d[39]]);
    let min_spread_bps = u16::from_le_bytes([d[40], d[41]]);
    let max_dev_mark_bps = u16::from_le_bytes([d[42], d[43]]);
    if max_long < 0 || max_short < 0 || skew_max_bps > 1_000 || min_spread_bps > 1_000 || max_dev_mark_bps > 2_000 {
        return Err(err(E::BadData));
    }

    let mut base_spread_bps = [0u16; PEG_TIERS];
    let mut level_lots = [0u64; PEG_TIERS];
    let mut prev_sp = 0u16;
    for i in 0..PEG_TIERS {
        let sp = u16::from_le_bytes([d[44 + 2 * i], d[45 + 2 * i]]);
        let lots = u64::from_le_bytes(d[52 + 8 * i..60 + 8 * i].try_into().unwrap());
        if i < n_levels as usize {
            if sp == 0 || sp > 2_000 || sp < prev_sp || lots == 0 {
                return Err(err(E::BadData));
            }
            prev_sp = sp;
        }
        base_spread_bps[i] = sp;
        level_lots[i] = lots;
    }

    let c = &mut pb.curves[mm_idx];
    c.max_long = max_long;
    c.max_short = max_short;
    c.max_qty_per_slot = max_qty_per_slot;
    c.base_inv = base_inv;
    c.level_lots = level_lots;
    c.base_spread_bps = base_spread_bps;
    c.skew_max_bps = skew_max_bps;
    c.vol_mult_bps = vol_mult_bps;
    c.min_spread_bps = min_spread_bps;
    c.max_dev_mark_bps = max_dev_mark_bps;
    c.enabled = enabled;
    c.n_levels = n_levels;
    Ok(())
}

/// Decode entry `i` of a self-contained Ed25519 precompile instruction carrying a 64-byte `PEG_PX_MAGIC` message.
#[inline(always)]
fn ed25519_peg_entry(d: &[u8], i: usize) -> Option<(&[u8], &[u8])> {
    let o = 2 + 14 * i;
    if d.len() < o + 14 {
        return None;
    }
    let h = |k: usize| u16::from_le_bytes([d[o + 2 * k], d[o + 2 * k + 1]]) as usize;
    if h(1) != 0xffff || h(3) != 0xffff || h(6) != 0xffff || h(5) != spec::PEG_PX_MSG {
        return None;
    }
    let (pk, mo) = (h(2), h(4));
    if d.len() < pk + 32 || d.len() < mo + spec::PEG_PX_MSG {
        return None;
    }
    Some((&d[pk..pk + 32], &d[mo..mo + spec::PEG_PX_MSG]))
}

#[inline(always)]
fn med_u64_small(v: &mut [u64]) -> u64 {
    for i in 1..v.len() {
        let x = v[i];
        let mut j = i;
        while j > 0 && v[j - 1] > x {
            v[j] = v[j - 1];
            j -= 1;
        }
        v[j] = x;
    }
    let n = v.len();
    if n % 2 == 1 {
        v[n / 2]
    } else {
        v[n / 2 - 1] / 2 + v[n / 2] / 2 + (v[n / 2 - 1] % 2 + v[n / 2] % 2) / 2
    }
}

/// Inspect preceding `Ed25519SigVerify` instruction for a fresh `SOLPEG01` signed price.
/// - Enforces strict signer / `PxQuorum` verification.
/// - Enforces strictly monotonic `ts_ms >= pb.last_ts_ms` (blocks stale cherry-picking attacks).
/// - Enforces `|now_ms - ts_ms| <= pb.max_age_ms`.
/// - Returns `Ok(None)` cleanly (graceful degradation to `GridBook` resting orders) if no signed price is attached.
pub(crate) fn try_refresh_signed_px(
    pid: &Address,
    pb: &mut PegBook,
    mk: &Key,
    extras: &[AccountView],
    slot: u64,
    unix_ts_s: i64,
) -> Result<Option<(u64, u16)>, ProgramError> {
    let now_ms = (unix_ts_s.max(0) as u64).saturating_mul(1_000);
    let max_age = (pb.max_age_ms as u64).min(PEG_MAX_AGE_MS_CAP as u64);

    // Inspect preceding Ed25519SigVerify precompile if Instructions sysvar is supplied
    let parsed: Option<(u64, u64, u16, u16)> = with_prev_ed25519(extras, |ed| {
        let n_sigs = ed[0] as usize;
        if n_sigs == 0 {
            return Ok(None);
        }
        if pb.quorum_mode == 0 {
            for i in 0..n_sigs {
                let Some((pk, msg)) = ed25519_peg_entry(ed, i) else { continue };
                if pk != &pb.px_signer[..] || msg[0..8] != spec::PEG_PX_MAGIC || &msg[8..40] != &mk[..] {
                    continue;
                }
                let fair_px = u64::from_le_bytes(msg[40..48].try_into().unwrap());
                let ts_ms = u64::from_le_bytes(msg[48..56].try_into().unwrap());
                let conf_bps = u16::from_le_bytes([msg[56], msg[57]]).min(PEG_MAX_CONF_BPS);
                let flags = u16::from_le_bytes([msg[58], msg[59]]);
                if fair_px == 0 {
                    return Err(err(E::Oracle));
                }
                return Ok(Some((fair_px, ts_ms, conf_bps, flags)));
            }
            return Ok(None);
        }

        // PxQuorum m-of-n mode
        let qx = extras
            .iter()
            .find(|x| key(x) == pb.px_signer && x.owned_by(pid))
            .ok_or(err(E::BadAccount))?;
        let q: &PxQuorum = load_ref(qx, pid, DISC_PX_QUORUM, PX_QUORUM_SIZE)?;
        let n_mem = (q.n as usize).min(spec::PX_QUORUM_MAX);
        let need = (q.quorum as usize).max(1);
        let mut pxs = [0u64; spec::PX_QUORUM_MAX];
        let mut tss = [0u64; spec::PX_QUORUM_MAX];
        let mut confs = [0u64; spec::PX_QUORUM_MAX];
        let mut seen: u64 = 0;
        let mut pause_votes: usize = 0;
        let mut k: usize = 0;
        for i in 0..n_sigs {
            let Some((pk, msg)) = ed25519_peg_entry(ed, i) else { continue };
            if msg[0..8] != spec::PEG_PX_MAGIC || &msg[8..40] != &mk[..] {
                continue;
            }
            let Some(mi) = q.members[..n_mem].iter().position(|m| &m[..] == pk) else { continue };
            if ((seen >> mi) & 1) != 0 || ((q.slashed >> mi) & 1) != 0 {
                continue;
            }
            let fair_px = u64::from_le_bytes(msg[40..48].try_into().unwrap());
            let ts_ms = u64::from_le_bytes(msg[48..56].try_into().unwrap());
            let conf_bps = u16::from_le_bytes([msg[56], msg[57]]).min(PEG_MAX_CONF_BPS);
            let flags = u16::from_le_bytes([msg[58], msg[59]]);
            if fair_px == 0 {
                continue;
            }
            seen |= 1u64 << mi;
            pxs[k] = fair_px;
            tss[k] = ts_ms;
            confs[k] = conf_bps as u64;
            if (flags & 1) != 0 {
                pause_votes += 1;
            }
            k += 1;
            if k == spec::PX_QUORUM_MAX {
                break;
            }
        }
        if k < need {
            return Err(err(E::Oracle));
        }
        let med_px = med_u64_small(&mut pxs[..k]);
        let med_ts = med_u64_small(&mut tss[..k]);
        let med_conf = (med_u64_small(&mut confs[..k]) as u16).min(PEG_MAX_CONF_BPS);
        let flags = if pause_votes * 2 >= k { 1u16 } else { 0u16 };
        Ok(Some((med_px, med_ts, med_conf, flags)))
    })?
    .flatten();

    if let Some((fair_px, ts_ms, conf_bps, flags)) = parsed {
        // Strict anti-cherry-picking: reject any timestamp older than already observed
        if ts_ms < pb.last_ts_ms {
            return Err(err(E::Stale));
        }
        // Reject stale or far-future timestamps (allow +2s clock skew tolerance against validator unix_timestamp)
        if now_ms > ts_ms.saturating_add(max_age) || ts_ms > now_ms.saturating_add(2_000) {
            return Err(err(E::Stale));
        }
        pb.last_px = fair_px;
        pb.last_ts_ms = ts_ms;
        pb.last_slot = slot;
        pb.last_conf_bps = conf_bps;
        pb.last_flags = flags;
        if (flags & 1) != 0 {
            return Ok(None);
        }
        return Ok(Some((fair_px, conf_bps)));
    }

    // Reuse same-slot already-verified fresh price if available (zero duplicate Ed25519 needed within same slot)
    if pb.last_px != 0
        && pb.last_slot == slot
        && (pb.last_flags & 1) == 0
        && now_ms <= pb.last_ts_ms.saturating_add(max_age)
    {
        return Ok(Some((pb.last_px, pb.last_conf_bps)));
    }
    Ok(None)
}

/// Evaluate best live zero-cancel quote across all enabled MM curves in `PegBook` given `(fair_px, conf_bps)`.
/// Returns `Some((mm_idx, quote_px, avail_lots))` using LIVE `gb.mms[i].base_delta` for intra-slot Avellaneda-Stoikov skew.
pub(crate) fn best_peg_quote(
    pb: &PegBook,
    gb: &grid_book::GridBook,
    m: &Market,
    taker_uk: &Key,
    bid_taker: bool,
    fair_px: u64,
    conf_bps: u16,
    slot: u64,
) -> Option<(usize, u64, u64)> {
    let mpx = mark(m);
    let mut best: Option<(usize, u64, u64)> = None;

    let mut i = 0usize;
    while i < PEG_MAX_MMS {
        let c = &pb.curves[i];
        let mm = &gb.mms[i];
        if c.enabled == 0 || c.n_levels == 0 || mm.user == [0; 32] || mm.user == *taker_uk {
            i += 1;
            continue;
        }
        let max_dev = if c.max_dev_mark_bps == 0 {
            PEG_DEFAULT_MAX_DEV_MARK_BPS
        } else {
            c.max_dev_mark_bps as u64
        };
        if mpx > 0 && exceeds(fair_px.abs_diff(mpx), mpx, max_dev) {
            i += 1;
            continue;
        }

        // Live inventory = claimed baseline + unsettled GridBook maker delta (updates on every intra-slot fill!)
        let cur_inv = c.base_inv.saturating_add(mm.base_delta);
        let inv_cap: u64 = if bid_taker {
            // Taker buys -> MM sells -> inv decreases toward -max_short
            (cur_inv as i128 + c.max_short as i128).max(0) as u64
        } else {
            // Taker sells -> MM buys -> inv increases toward +max_long
            (c.max_long as i128 - cur_inv as i128).max(0) as u64
        };
        if inv_cap == 0 {
            i += 1;
            continue;
        }

        let (sb, sa) = if c.last_fill_slot == slot {
            (c.slot_bid_filled, c.slot_ask_filled)
        } else {
            (0u64, 0u64)
        };
        let slot_cap = if c.max_qty_per_slot == 0 {
            u64::MAX
        } else {
            c.max_qty_per_slot.saturating_sub(sb.saturating_add(sa))
        };
        if slot_cap == 0 {
            i += 1;
            continue;
        }

        // Locate active parametric depth tier based on side volume already filled this slot
        let side_used = if bid_taker { sa } else { sb };
        let n_lv = (c.n_levels as usize).min(PEG_TIERS);
        let mut cum: u64 = 0;
        let mut tier_idx = usize::MAX;
        let mut tier_rem: u64 = 0;
        let mut t = 0usize;
        while t < n_lv {
            cum = cum.saturating_add(c.level_lots[t]);
            if side_used < cum {
                tier_idx = t;
                tier_rem = cum - side_used;
                break;
            }
            t += 1;
        }
        if tier_idx == usize::MAX || tier_rem == 0 {
            i += 1;
            continue;
        }

        let avail = inv_cap.min(slot_cap).min(tier_rem);
        if avail == 0 {
            i += 1;
            continue;
        }

        // Dynamic volatility widening + Avellaneda-Stoikov inventory skew
        let base_sp = c.base_spread_bps[tier_idx] as i128;
        let vol_add = (((conf_bps as u64) * (c.vol_mult_bps as u64)) / 10_000).min(PEG_MAX_VOL_ADD_BPS) as i128;
        let skew_bps: i128 = if c.skew_max_bps == 0 || cur_inv == 0 {
            0
        } else {
            let lim = (if cur_inv > 0 { c.max_long } else { c.max_short }).max(1) as i128;
            let raw = (cur_inv as i128) * (c.skew_max_bps as i128) / lim;
            raw.clamp(-(c.skew_max_bps as i128), c.skew_max_bps as i128)
        };
        let floor_sp = c.min_spread_bps as i128;

        let px: u64 = if bid_taker {
            // MM Ask: long inv (+skew) lowers ask to shed long; short inv (-skew) raises ask to defend
            let off_bps = (base_sp + vol_add - skew_bps).max(floor_sp) as u128;
            (((fair_px as u128) * (10_000u128 + off_bps) + 9_999) / 10_000).max(1) as u64
        } else {
            // MM Bid: long inv (+skew) lowers bid to stop buying; short inv (-skew) raises bid to cover
            let off_bps = (base_sp + vol_add + skew_bps).max(floor_sp).min(9_999) as u128;
            (((fair_px as u128) * (10_000u128 - off_bps)) / 10_000).max(1) as u64
        };

        let better = match best {
            None => true,
            Some((_, bpx, _)) => (bid_taker && px < bpx) || (!bid_taker && px > bpx),
        };
        if better {
            best = Some((i, px, avail));
        }
        i += 1;
    }

    best
}

/// Record intra-slot consumption on `PegBook.curves[mm_idx]` after a pegged fill executes.
#[inline(always)]
pub(crate) fn record_peg_fill(pb: &mut PegBook, mm_idx: usize, bid_taker: bool, fq: u64, slot: u64) {
    let c = &mut pb.curves[mm_idx];
    if c.last_fill_slot != slot {
        c.slot_bid_filled = 0;
        c.slot_ask_filled = 0;
        c.last_fill_slot = slot;
    }
    if bid_taker {
        c.slot_ask_filled = c.slot_ask_filled.saturating_add(fq);
    } else {
        c.slot_bid_filled = c.slot_bid_filled.saturating_add(fq);
    }
}
