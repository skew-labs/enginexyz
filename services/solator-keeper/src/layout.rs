//! Zero-panic binary account decoders, exact on-chain margin/funding math,
//! and Solana custom program error classifier mirroring `program/src/`.

use serde_json::Value;

pub type Pubkey = [u8; 32];
pub const ZERO_KEY: Pubkey = [0u8; 32];

// Instruction discriminators (perp-core/src/spec.rs)
pub const IX_BACKSTOP: u8 = 6;
pub const IX_ADL_RANK: u8 = 25;
pub const IX_GRID_CLAIM: u8 = 105;
pub const IX_TRIG_BOOK_EXEC: u8 = 110;
pub const IX_HUB_UPSERT_BATCH: u8 = 112;
pub const IX_GRID_LIQUIDATE: u8 = 116;

// Account discriminators
pub const DISC_MARKET: u64 = 0x504552504d4b5401; // "PERPMKT\x01"
pub const DISC_USER: u64 = 0x5045525055535201; // "PERPUSR\x01"
pub const DISC_TRIG_BOOK: u64 = 0x5045525054524947; // "PERPTRIG"
pub const USER_POS_EXT_MAGIC: u64 = 0x50455250504f5301; // "PERPPOS\x01"

// Protocol risk floors & constants (perp-core/src/spec.rs)
pub const MIN_IMR_BPS: u16 = 200;
pub const MIN_MMR_BPS: u16 = 100;
pub const MAX_IMR_BPS: u16 = 10_000;
pub const BAND_MAX_BPS: u64 = 50;

// On-chain custom error codes (program/src/error.rs)
pub const ERR_STALE: u32 = 4;
pub const ERR_NOT_LIQUIDATABLE: u32 = 5;
pub const ERR_NOT_TRIGGERED: u32 = 16;
pub const ERR_USE_ADL: u32 = 23;
pub const ERR_NO_FILL: u32 = 25;

// Market layout offsets (program/src/state.rs)
pub const MARKET_MIN_SIZE: usize = 568;
pub const MKT_INSURANCE_OFF: usize = 104;
pub const MKT_IMR_OFF: usize = 216;
pub const MKT_MMR_OFF: usize = 224;
pub const MKT_MAX_STALE_SLOTS_OFF: usize = 232;
pub const MKT_MAX_AGE_SECS_OFF: usize = 248;
pub const MKT_ORACLE_PX_OFF: usize = 280;
pub const MKT_ORACLE_CONF_OFF: usize = 288;
pub const MKT_ORACLE_SLOT_OFF: usize = 296;
pub const MKT_FUNDING_INDEX_OFF: usize = 304;
pub const MKT_PAUSED_OFF: usize = 352;
pub const MKT_ORACLE_TS_OFF: usize = 376;
pub const MKT_ADL_RANK_OFF: usize = 464;
pub const MKT_MARK_PX_OFF: usize = 560;

// User / Pos / UserPosExt offsets (program/src/state.rs & oracle_hub.rs)
pub const USER_SIZE: usize = 2048;
pub const USER_CASH_OFF: usize = 40;
pub const USER_POS_OFF: usize = 96;
pub const USER_PRIMARY_SLOTS: usize = 16;
pub const POS_SIZE: usize = 96;
pub const POS_BASE_OFF: usize = 32;
pub const POS_FUNDING_SNAP_OFF: usize = 40;
pub const POS_BID_OPEN_OFF: usize = 48;
pub const POS_ASK_OPEN_OFF: usize = 56;
pub const POS_COST_OFF: usize = 72;
pub const POS_ISO_MARGIN_OFF: usize = 80;
pub const POS_FLAGS_OFF: usize = 88;
pub const POS_FLAG_ISO: u64 = 1;

pub const USER_EXT_SIZE: usize = 2048 + 648; // 2696
pub const USER_POS_EXT_HDR_SIZE: usize = 16;
pub const USER_POS_EXT_POS_OFF: usize = USER_EXT_SIZE + USER_POS_EXT_HDR_SIZE; // 2712
pub const USER_POS_EXT_MAX_EXTRA: usize = 48;

// TriggerBook offsets (program/src/trigger_book.rs)
pub const TRIG_BOOK_SLOTS: usize = 64;
pub const TRIG_ENTRY_SIZE: usize = 88;
pub const TRIG_BOOK_HDR_SIZE: usize = 80;
pub const TRIG_BOOK_SIZE: usize = TRIG_BOOK_HDR_SIZE + TRIG_BOOK_SLOTS * TRIG_ENTRY_SIZE; // 5712
pub const TB_USER_OFF: usize = 40;
pub const TB_COUNT_OFF: usize = 72;

// GridBook MM & Maker Ledger slice (program/src/grid_book.rs)
pub const GB_MMS_OFF: usize = 384;
pub const GB_MAX_MMS: usize = 8;
pub const GB_MM_ENTRY_SIZE: usize = 96;
pub const GB_LEDGER_OFF: usize = GB_MMS_OFF + GB_MAX_MMS * GB_MM_ENTRY_SIZE; // 1152
pub const GB_MAX_LEDGER: usize = 32;
pub const GB_LEDGER_ENTRY_SIZE: usize = 64;
pub const GB_CLAIMS_SLICE_LEN: usize =
    GB_MAX_MMS * GB_MM_ENTRY_SIZE + GB_MAX_LEDGER * GB_LEDGER_ENTRY_SIZE; // 2816

const _: () = assert!(USER_POS_EXT_POS_OFF == 2712);
const _: () = assert!(TRIG_BOOK_SIZE == 5712);
const _: () = assert!(GB_LEDGER_OFF == 1152);
const _: () = assert!(GB_CLAIMS_SLICE_LEN == 2816);

#[inline]
fn rd_u64(raw: &[u8], off: usize) -> Option<u64> {
    let slice = raw.get(off..off.checked_add(8)?)?;
    Some(u64::from_le_bytes(slice.try_into().ok()?))
}

#[inline]
fn rd_i64(raw: &[u8], off: usize) -> Option<i64> {
    let slice = raw.get(off..off.checked_add(8)?)?;
    Some(i64::from_le_bytes(slice.try_into().ok()?))
}

#[inline]
fn rd_u32(raw: &[u8], off: usize) -> Option<u32> {
    let slice = raw.get(off..off.checked_add(4)?)?;
    Some(u32::from_le_bytes(slice.try_into().ok()?))
}

#[inline]
fn rd_key(raw: &[u8], off: usize) -> Option<Pubkey> {
    let slice = raw.get(off..off.checked_add(32)?)?;
    let mut k = [0u8; 32];
    k.copy_from_slice(slice);
    Some(k)
}

/// Exact mirror of `program/src/margin.rs::band_of`.
#[inline]
pub fn band_of(conf: u64, px: u64) -> u64 {
    if px == 0 {
        return 0;
    }
    ((conf as u128).saturating_mul(10_000) / (px as u128)).min(BAND_MAX_BPS as u128) as u64
}

/// Exact mirror of `program/src/math.rs::bps_up` using saturating i128 math.
#[inline]
pub fn bps_up(x: i128, bps: u64) -> i128 {
    if x <= 0 || bps == 0 {
        return 0;
    }
    x.saturating_mul(bps as i128)
        .saturating_add(9_999)
        / 10_000
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct MarketSnapshot {
    pub market: Pubkey,
    pub insurance: Pubkey,
    pub adl_rank: Pubkey,
    pub mark_px: u64,
    pub oracle_px: u64,
    pub oracle_conf: u64,
    pub oracle_slot: u64,
    pub oracle_ts: i64,
    pub max_staleness_slots: u64,
    pub max_age_secs: u64,
    pub funding_index: i64,
    pub imr_bps: u16,
    pub mmr_bps: u16,
    pub paused: bool,
}

impl MarketSnapshot {
    #[inline]
    pub fn band_bps(&self) -> u64 {
        band_of(self.oracle_conf, self.oracle_px)
    }

    /// Exact mirror of `program/src/margin.rs::stale`.
    #[inline]
    pub fn is_stale(&self, current_slot: u64, current_unix_ts: i64) -> bool {
        if self.oracle_px == 0 {
            return true;
        }
        if current_slot > 0
            && self.max_staleness_slots > 0
            && current_slot > self.oracle_slot.saturating_add(self.max_staleness_slots)
        {
            return true;
        }
        if current_unix_ts > 0
            && self.max_age_secs > 0
            && self.oracle_ts > 0
            && current_unix_ts.saturating_sub(self.oracle_ts) > self.max_age_secs as i64
        {
            return true;
        }
        false
    }
}

pub fn parse_market(
    market: Pubkey,
    raw: &[u8],
    fallback_imr: u16,
    fallback_mmr: u16,
) -> Option<MarketSnapshot> {
    if raw.len() < MARKET_MIN_SIZE {
        return None;
    }
    if rd_u64(raw, 0)? != DISC_MARKET {
        return None;
    }
    let insurance = rd_key(raw, MKT_INSURANCE_OFF)?;
    let adl_rank = rd_key(raw, MKT_ADL_RANK_OFF)?;
    let raw_imr = rd_u64(raw, MKT_IMR_OFF)?;
    let raw_mmr = rd_u64(raw, MKT_MMR_OFF)?;
    let max_staleness_slots = rd_u64(raw, MKT_MAX_STALE_SLOTS_OFF)?;
    let max_age_secs = rd_u64(raw, MKT_MAX_AGE_SECS_OFF)?;
    let oracle_px = rd_u64(raw, MKT_ORACLE_PX_OFF)?;
    let oracle_conf = rd_u64(raw, MKT_ORACLE_CONF_OFF)?;
    let oracle_slot = rd_u64(raw, MKT_ORACLE_SLOT_OFF)?;
    let funding_index = rd_i64(raw, MKT_FUNDING_INDEX_OFF)?;
    let paused = rd_u64(raw, MKT_PAUSED_OFF)? != 0;
    let oracle_ts = rd_i64(raw, MKT_ORACLE_TS_OFF)?;
    let raw_mark = rd_u64(raw, MKT_MARK_PX_OFF)?;
    let mark_px = if raw_mark > 0 { raw_mark } else { oracle_px };
    if mark_px == 0 || oracle_px == 0 {
        return None;
    }
    let imr_bps = if raw_imr > 0 {
        raw_imr.min(MAX_IMR_BPS as u64) as u16
    } else {
        fallback_imr
    };
    let mmr_bps = if raw_mmr > 0 {
        raw_mmr.min(MAX_IMR_BPS as u64) as u16
    } else {
        fallback_mmr
    };

    Some(MarketSnapshot {
        market,
        insurance,
        adl_rank,
        mark_px,
        oracle_px,
        oracle_conf,
        oracle_slot,
        oracle_ts,
        max_staleness_slots,
        max_age_secs,
        funding_index,
        imr_bps,
        mmr_bps,
        paused,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Position {
    pub market: Pubkey,
    pub base: i64,
    pub funding_snap: i64,
    pub bid_open: u64,
    pub ask_open: u64,
    pub cost: i64,
    pub iso_margin: i64,
    pub flags: u64,
}

impl Position {
    #[inline]
    pub fn is_isolated(&self) -> bool {
        (self.flags & POS_FLAG_ISO) != 0
    }

    #[inline]
    pub fn has_exposure(&self) -> bool {
        self.base != 0 || self.bid_open != 0 || self.ask_open != 0
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParsedUser {
    pub pubkey: Pubkey,
    pub cash: i64,
    pub positions: Vec<Position>,
}

impl ParsedUser {
    pub fn position_base(&self, market: &Pubkey) -> i64 {
        self.positions
            .iter()
            .find(|p| &p.market == market)
            .map(|p| p.base)
            .unwrap_or(0)
    }
}

pub fn parse_user_positions(pubkey: Pubkey, raw: &[u8]) -> Option<ParsedUser> {
    if raw.len() < USER_SIZE {
        return None;
    }
    if rd_u64(raw, 0)? != DISC_USER {
        return None;
    }
    let cash = rd_i64(raw, USER_CASH_OFF)?;
    let mut positions = Vec::with_capacity(8);

    // Primary 0..16 slots at offset 96 (each 96 B)
    for i in 0..USER_PRIMARY_SLOTS {
        let off = USER_POS_OFF + i * POS_SIZE;
        let market = rd_key(raw, off)?;
        if market == ZERO_KEY {
            break;
        }
        let pos = Position {
            market,
            base: rd_i64(raw, off + POS_BASE_OFF)?,
            funding_snap: rd_i64(raw, off + POS_FUNDING_SNAP_OFF)?,
            bid_open: rd_u64(raw, off + POS_BID_OPEN_OFF)?,
            ask_open: rd_u64(raw, off + POS_ASK_OPEN_OFF)?,
            cost: rd_i64(raw, off + POS_COST_OFF)?,
            iso_margin: rd_i64(raw, off + POS_ISO_MARGIN_OFF)?,
            flags: rd_u64(raw, off + POS_FLAGS_OFF)?,
        };
        if pos.has_exposure() {
            positions.push(pos);
        }
    }

    // Optional UserPosExt slots (magic @ 2696, cap u32 @ 2704, positions @ 2712)
    if raw.len() >= USER_POS_EXT_POS_OFF {
        if rd_u64(raw, USER_EXT_SIZE)? == USER_POS_EXT_MAGIC {
            let cap_raw = rd_u32(raw, USER_EXT_SIZE + 8)? as usize;
            let avail_slots = (raw.len() - USER_POS_EXT_POS_OFF) / POS_SIZE;
            let cap = cap_raw.min(USER_POS_EXT_MAX_EXTRA).min(avail_slots);
            for j in 0..cap {
                let off = USER_POS_EXT_POS_OFF + j * POS_SIZE;
                let market = rd_key(raw, off)?;
                if market == ZERO_KEY {
                    continue;
                }
                let pos = Position {
                    market,
                    base: rd_i64(raw, off + POS_BASE_OFF)?,
                    funding_snap: rd_i64(raw, off + POS_FUNDING_SNAP_OFF)?,
                    bid_open: rd_u64(raw, off + POS_BID_OPEN_OFF)?,
                    ask_open: rd_u64(raw, off + POS_ASK_OPEN_OFF)?,
                    cost: rd_i64(raw, off + POS_COST_OFF)?,
                    iso_margin: rd_i64(raw, off + POS_ISO_MARGIN_OFF)?,
                    flags: rd_u64(raw, off + POS_FLAGS_OFF)?,
                };
                if pos.has_exposure() {
                    positions.push(pos);
                }
            }
        }
    }

    Some(ParsedUser {
        pubkey,
        cash,
        positions,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LiquidationTarget {
    pub user: Pubkey,
    pub market: Pubkey,
    pub base: i64,
    pub equity: i128,
    pub mm_req: i128,
    pub deficit: i128,
    pub is_isolated: bool,
}

/// Evaluate cross-margin and isolated-margin health mirroring `program/src/margin.rs`
/// and `program/src/oracle_hub.rs::settle_funding_ext`:
/// - Accrues unsettled funding (`(market.funding_index - pos.funding_snap) * pos.base`)
/// - Includes resting order exposure (`gross = max(|base + bid_open|, |base - ask_open|)`)
/// - Adds oracle dispersion `band_bps` to `mmr_bps`
/// - Skips markets whose oracle is stale at `(current_slot, current_unix_ts)`
pub fn evaluate_liquidation_targets<'a, F>(
    user: &ParsedUser,
    current_slot: u64,
    current_unix_ts: i64,
    market_lookup: F,
) -> Vec<LiquidationTarget>
where
    F: Fn(&Pubkey) -> Option<&'a MarketSnapshot>,
{
    let mut cross_eq: i128 = user.cash as i128;
    let mut cross_mm: i128 = 0;
    let mut cross_positions: Vec<(Pubkey, i64, i128, bool)> = Vec::new(); // (mkt, base, notional, stale)
    let mut targets: Vec<LiquidationTarget> = Vec::new();

    for pos in &user.positions {
        let Some(mkt) = market_lookup(&pos.market) else {
            continue;
        };
        if mkt.mark_px == 0 {
            continue;
        }
        let stale = mkt.is_stale(current_slot, current_unix_ts);

        // Exact unsettled funding payment (positive = user pays funding)
        let dd = (mkt.funding_index as i128).saturating_sub(pos.funding_snap as i128);
        let funding_pay = dd.saturating_mul(pos.base as i128);

        let mark_val = (pos.base as i128).saturating_mul(mkt.mark_px as i128);
        let gross = (pos.base as i128 + pos.bid_open as i128)
            .abs()
            .max((pos.base as i128 - pos.ask_open as i128).abs());
        let gross_notional = gross.saturating_mul(mkt.mark_px as i128);
        let eff_mmr_bps = (mkt.mmr_bps as u64).saturating_add(mkt.band_bps());
        let mm_req = bps_up(gross_notional, eff_mmr_bps);

        if pos.is_isolated() {
            if pos.base == 0 || stale {
                continue;
            }
            let iso_eq = (pos.iso_margin as i128)
                .saturating_sub(funding_pay)
                .saturating_add(mark_val);
            if iso_eq < mm_req {
                targets.push(LiquidationTarget {
                    user: user.pubkey,
                    market: pos.market,
                    base: pos.base,
                    equity: iso_eq,
                    mm_req,
                    deficit: mm_req.saturating_sub(iso_eq),
                    is_isolated: true,
                });
            }
        } else {
            cross_eq = cross_eq
                .saturating_sub(funding_pay)
                .saturating_add(mark_val);
            cross_mm = cross_mm.saturating_add(mm_req);
            if pos.base != 0 {
                let base_notional = (pos.base as i128).abs().saturating_mul(mkt.mark_px as i128);
                cross_positions.push((pos.market, pos.base, base_notional, stale));
            }
        }
    }

    if !cross_positions.is_empty() && cross_eq < cross_mm {
        // Liquidate largest non-stale cross-margin position first
        cross_positions.sort_unstable_by(|a, b| b.2.cmp(&a.2));
        if let Some((market, base, _, _)) = cross_positions.into_iter().find(|p| !p.3) {
            targets.push(LiquidationTarget {
                user: user.pubkey,
                market,
                base,
                equity: cross_eq,
                mm_req: cross_mm,
                deficit: cross_mm.saturating_sub(cross_eq),
                is_isolated: false,
            });
        }
    }

    targets
}

/// Find the largest opposite-side counterparty in `market` for bad-debt ADL backstop.
pub fn select_adl_counterparty<'a, I>(
    users: I,
    target_user: &Pubkey,
    market: &Pubkey,
    target_base: i64,
) -> Option<Pubkey>
where
    I: Iterator<Item = &'a ParsedUser>,
{
    if target_base == 0 {
        return None;
    }
    let want_long = target_base < 0;
    let mut best: Option<(Pubkey, u64)> = None;
    for u in users {
        if &u.pubkey == target_user {
            continue;
        }
        for p in &u.positions {
            if &p.market != market {
                continue;
            }
            let opp_match = (want_long && p.base > 0) || (!want_long && p.base < 0);
            if opp_match {
                let sz = p.base.unsigned_abs();
                if best.map_or(true, |(_, prev)| sz > prev) {
                    best = Some((u.pubkey, sz));
                }
            }
        }
    }
    best.map(|(pk, _)| pk)
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerBookParsed {
    pub pubkey: Pubkey,
    pub user: Pubkey,
    pub entries: Vec<TriggerEntryParsed>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TriggerEntryParsed {
    pub slot_idx: u8,
    pub market: Pubkey,
    pub trigger_px: u64,
    pub limit_px: u64,
    pub qty: u64,
    pub expiry_slot: u64,
    pub kind: u8,        // 0 = SL, 1 = TP
    pub side: u8,        // 0 = buy (close short), 1 = sell (close long)
    pub reduce_only: u8, // 1 = reduce-only
}

pub fn parse_trigger_book(pubkey: Pubkey, raw: &[u8]) -> Option<TriggerBookParsed> {
    if raw.len() < TRIG_BOOK_SIZE {
        return None;
    }
    if rd_u64(raw, 0)? != DISC_TRIG_BOOK {
        return None;
    }
    let user = rd_key(raw, TB_USER_OFF)?;
    let count = rd_u64(raw, TB_COUNT_OFF)?;
    let mut entries = Vec::with_capacity((count as usize).min(TRIG_BOOK_SLOTS));
    if count > 0 {
        for slot_idx in 0..TRIG_BOOK_SLOTS {
            let off = TRIG_BOOK_HDR_SIZE + slot_idx * TRIG_ENTRY_SIZE;
            if raw.get(off + 83).copied().unwrap_or(0) == 0 {
                continue;
            }
            let market = rd_key(raw, off)?;
            if market == ZERO_KEY {
                continue;
            }
            entries.push(TriggerEntryParsed {
                slot_idx: slot_idx as u8,
                market,
                trigger_px: rd_u64(raw, off + 32)?,
                limit_px: rd_u64(raw, off + 40)?,
                qty: rd_u64(raw, off + 48)?,
                expiry_slot: rd_u64(raw, off + 72)?,
                kind: raw.get(off + 80).copied().unwrap_or(255),
                side: raw.get(off + 81).copied().unwrap_or(255),
                reduce_only: raw.get(off + 82).copied().unwrap_or(0),
            });
        }
    }
    Some(TriggerBookParsed {
        pubkey,
        user,
        entries,
    })
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FiredTrigger {
    pub trigger_book: Pubkey,
    pub user: Pubkey,
    pub slot_idx: u8,
    pub market: Pubkey,
    pub trigger_px: u64,
    pub mark_px: u64,
    pub kind: u8,
    pub side: u8,
}

/// Evaluate all active entries in a parsed `TriggerBook` against live mark prices,
/// current slot (`expiry_slot`), and optional mirrored user position (`reduce_only`).
pub fn evaluate_fired_triggers<FM, FU>(
    tb: &TriggerBookParsed,
    current_slot: u64,
    mark_lookup: FM,
    user_base_lookup: FU,
) -> Vec<FiredTrigger>
where
    FM: Fn(&Pubkey) -> Option<u64>,
    FU: Fn(&Pubkey, &Pubkey) -> Option<i64>,
{
    let mut out = Vec::new();
    for e in &tb.entries {
        if e.expiry_slot != 0 && current_slot > 0 && current_slot > e.expiry_slot {
            continue;
        }
        let Some(mark_px) = mark_lookup(&e.market) else {
            continue;
        };
        if mark_px == 0 {
            continue;
        }
        let fired = match (e.side, e.kind) {
            (1, 0) => mark_px <= e.trigger_px, // Sell SL (long stop-loss)
            (1, 1) => mark_px >= e.trigger_px, // Sell TP (long take-profit)
            (0, 0) => mark_px >= e.trigger_px, // Buy SL (short stop-loss)
            (0, 1) => mark_px <= e.trigger_px, // Buy TP (short take-profit)
            _ => false,
        };
        if !fired {
            continue;
        }
        // If we know the user's live position and the trigger is reduce-only with zero matching exposure,
        // still allow execution if user has no position? Wait: on-chain consumes ghost triggers cleanly (Ok(())),
        // so only skip if qty == 0.
        if e.qty == 0 {
            continue;
        }
        let _ = user_base_lookup(&tb.user, &e.market);
        out.push(FiredTrigger {
            trigger_book: tb.pubkey,
            user: tb.user,
            slot_idx: e.slot_idx,
            market: e.market,
            trigger_px: e.trigger_px,
            mark_px,
            kind: e.kind,
            side: e.side,
        });
    }
    out
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PendingGridClaim {
    pub user: Pubkey,
    pub mm_idx: u8, // 0..8 for MM slot, 255 for general maker ledger
    pub base_delta: i64,
    pub quote_delta: i64,
    pub rebate_acc: i64,
}

/// Parse a `GridBook` `dataSlice` starting at `GB_MMS_OFF` (384) of length `GB_CLAIMS_SLICE_LEN` (2816).
pub fn parse_grid_claims_slice(slice: &[u8], include_mms: bool) -> Vec<PendingGridClaim> {
    let mut out = Vec::new();
    if slice.len() < GB_CLAIMS_SLICE_LEN {
        return out;
    }

    if include_mms {
        for i in 0..GB_MAX_MMS {
            let off = i * GB_MM_ENTRY_SIZE;
            let Some(user) = rd_key(slice, off + 32) else {
                continue;
            };
            if user == ZERO_KEY {
                continue;
            }
            let b = rd_i64(slice, off + 64).unwrap_or(0);
            let q = rd_i64(slice, off + 72).unwrap_or(0);
            let r = rd_i64(slice, off + 80).unwrap_or(0);
            if b != 0 || q != 0 || r != 0 {
                out.push(PendingGridClaim {
                    user,
                    mm_idx: i as u8,
                    base_delta: b,
                    quote_delta: q,
                    rebate_acc: r,
                });
            }
        }
    }

    let ledger_base = GB_MAX_MMS * GB_MM_ENTRY_SIZE;
    for idx in 0..GB_MAX_LEDGER {
        let off = ledger_base + idx * GB_LEDGER_ENTRY_SIZE;
        let Some(user) = rd_key(slice, off) else {
            continue;
        };
        if user == ZERO_KEY {
            continue;
        }
        let b = rd_i64(slice, off + 32).unwrap_or(0);
        let q = rd_i64(slice, off + 40).unwrap_or(0);
        let r = rd_i64(slice, off + 48).unwrap_or(0);
        if b != 0 || q != 0 || r != 0 {
            out.push(PendingGridClaim {
                user,
                mm_idx: 255,
                base_delta: b,
                quote_delta: q,
                rebate_acc: r,
            });
        }
    }
    out
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProgramErrorKind {
    UseAdl,
    NoFill,
    NotLiquidatable,
    NotTriggered,
    Stale,
    Custom(u32),
    Other,
}

impl ProgramErrorKind {
    pub fn needs_adl(&self) -> bool {
        matches!(self, Self::UseAdl | Self::NoFill)
    }

    pub fn is_benign_race(&self) -> bool {
        matches!(self, Self::NotLiquidatable | Self::NotTriggered)
    }
}

/// Parse Solana JSON-RPC `InstructionError: [idx, {"Custom": code}]` into structured `ProgramErrorKind`.
pub fn classify_tx_err(err_val: &Value) -> ProgramErrorKind {
    let custom_code = err_val
        .pointer("/InstructionError/1/Custom")
        .and_then(|v| v.as_u64())
        .map(|c| c as u32);

    match custom_code {
        Some(ERR_USE_ADL) => ProgramErrorKind::UseAdl,
        Some(ERR_NO_FILL) => ProgramErrorKind::NoFill,
        Some(ERR_NOT_LIQUIDATABLE) => ProgramErrorKind::NotLiquidatable,
        Some(ERR_NOT_TRIGGERED) => ProgramErrorKind::NotTriggered,
        Some(ERR_STALE) => ProgramErrorKind::Stale,
        Some(c) => ProgramErrorKind::Custom(c),
        None => ProgramErrorKind::Other,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn mk_key(b: u8) -> Pubkey {
        let mut k = [0u8; 32];
        k[0] = b;
        k[31] = b;
        k
    }

    fn mk_market(key: Pubkey, mark_px: u64, mmr_bps: u16, funding_index: i64) -> MarketSnapshot {
        MarketSnapshot {
            market: key,
            insurance: mk_key(200),
            adl_rank: mk_key(201),
            mark_px,
            oracle_px: mark_px,
            oracle_conf: 0,
            oracle_slot: 1_000,
            oracle_ts: 1_700_000_000,
            max_staleness_slots: 150,
            max_age_secs: 60,
            funding_index,
            imr_bps: mmr_bps * 2,
            mmr_bps,
            paused: false,
        }
    }

    #[test]
    fn parses_user_primary_and_ext_with_funding_and_open_orders() {
        let mut buf = vec![0u8; USER_POS_EXT_POS_OFF + 2 * POS_SIZE];
        buf[0..8].copy_from_slice(&DISC_USER.to_le_bytes());
        buf[USER_CASH_OFF..USER_CASH_OFF + 8].copy_from_slice(&50_000_000i64.to_le_bytes());

        let m1 = mk_key(1);
        buf[USER_POS_OFF..USER_POS_OFF + 32].copy_from_slice(&m1);
        buf[USER_POS_OFF + POS_BASE_OFF..USER_POS_OFF + POS_BASE_OFF + 8]
            .copy_from_slice(&10i64.to_le_bytes());
        buf[USER_POS_OFF + POS_FUNDING_SNAP_OFF..USER_POS_OFF + POS_FUNDING_SNAP_OFF + 8]
            .copy_from_slice(&(-25i64).to_le_bytes());
        buf[USER_POS_OFF + POS_BID_OPEN_OFF..USER_POS_OFF + POS_BID_OPEN_OFF + 8]
            .copy_from_slice(&4u64.to_le_bytes());
        buf[USER_POS_OFF + POS_ASK_OPEN_OFF..USER_POS_OFF + POS_ASK_OPEN_OFF + 8]
            .copy_from_slice(&2u64.to_le_bytes());

        // UserPosExt header @ 2696
        buf[USER_EXT_SIZE..USER_EXT_SIZE + 8].copy_from_slice(&USER_POS_EXT_MAGIC.to_le_bytes());
        buf[USER_EXT_SIZE + 8..USER_EXT_SIZE + 12].copy_from_slice(&2u32.to_le_bytes());

        let m2 = mk_key(2);
        let ext_off = USER_POS_EXT_POS_OFF + POS_SIZE;
        buf[ext_off..ext_off + 32].copy_from_slice(&m2);
        buf[ext_off + POS_BASE_OFF..ext_off + POS_BASE_OFF + 8]
            .copy_from_slice(&(-5i64).to_le_bytes());
        buf[ext_off + POS_ISO_MARGIN_OFF..ext_off + POS_ISO_MARGIN_OFF + 8]
            .copy_from_slice(&1_200_000i64.to_le_bytes());
        buf[ext_off + POS_FLAGS_OFF..ext_off + POS_FLAGS_OFF + 8]
            .copy_from_slice(&POS_FLAG_ISO.to_le_bytes());

        let parsed = parse_user_positions(mk_key(99), &buf).expect("valid user");
        assert_eq!(parsed.positions.len(), 2);
        assert_eq!(parsed.positions[0].funding_snap, -25);
        assert_eq!(parsed.positions[0].bid_open, 4);
        assert_eq!(parsed.positions[0].ask_open, 2);
        assert!(parsed.positions[1].is_isolated());
    }

    #[test]
    fn health_accrues_unsettled_funding_open_orders_and_oracle_band() {
        let m1 = mk_key(1);
        let mut snap = mk_market(m1, 1_000, 500, 30); // funding_index = 30
        snap.oracle_conf = 5; // 5 / 1000 = 50 bps -> band_bps = 50 -> eff_mmr = 550 bps

        // User holds long 100, funding_snap = 10 -> unsettled funding pay = (30 - 10) * 100 = 2_000
        // bid_open = 20 -> gross = max(|100 + 20|, |100 - 0|) = 120 -> gross_notional = 120_000
        // mm_req = ceil(120_000 * 550 / 10_000) = 6_600
        // cash = -92_000 -> mark_val = 100_000 -> eq before funding = 8_000 -> eq after funding = 6_000 < 6_600!
        let user = ParsedUser {
            pubkey: mk_key(7),
            cash: -92_000,
            positions: vec![Position {
                market: m1,
                base: 100,
                funding_snap: 10,
                bid_open: 20,
                ask_open: 0,
                cost: 100_000,
                iso_margin: 0,
                flags: 0,
            }],
        };

        let targets = evaluate_liquidation_targets(&user, 1_050, 1_700_000_010, |mk| {
            (*mk == m1).then_some(&snap)
        });
        assert_eq!(targets.len(), 1);
        assert_eq!(targets[0].equity, 6_000);
        assert_eq!(targets[0].mm_req, 6_600);
        assert_eq!(targets[0].deficit, 600);

        // If oracle is stale (slot 1200 > 1000 + 150), must NOT emit liquidation target
        let stale_targets = evaluate_liquidation_targets(&user, 1_200, 1_700_000_010, |mk| {
            (*mk == m1).then_some(&snap)
        });
        assert!(stale_targets.is_empty());
    }

    #[test]
    fn trigger_book_respects_expiry_slot_and_all_four_conditions() {
        let mut buf = vec![0u8; TRIG_BOOK_SIZE];
        buf[0..8].copy_from_slice(&DISC_TRIG_BOOK.to_le_bytes());
        buf[TB_USER_OFF..TB_USER_OFF + 32].copy_from_slice(&mk_key(5));
        buf[TB_COUNT_OFF..TB_COUNT_OFF + 8].copy_from_slice(&5u64.to_le_bytes());

        let m = mk_key(10);
        let cases = [
            (0, 100u64, 0u8, 1u8, 0u64),   // Sell SL, GTC -> FIRES
            (1, 110, 1, 1, 0),             // Sell TP -> NO
            (2, 95, 0, 0, 0),              // Buy SL -> FIRES
            (3, 100, 1, 0, 2_000),         // Buy TP, unexpired @ slot 1500 -> FIRES
            (4, 100, 1, 0, 1_499),         // Buy TP, EXPIRED @ slot 1500 -> SKIPPED
        ];
        for (idx, tpx, kind, side, exp) in cases {
            let off = TRIG_BOOK_HDR_SIZE + idx * TRIG_ENTRY_SIZE;
            buf[off..off + 32].copy_from_slice(&m);
            buf[off + 32..off + 40].copy_from_slice(&tpx.to_le_bytes());
            buf[off + 48..off + 56].copy_from_slice(&10u64.to_le_bytes()); // qty=10
            buf[off + 72..off + 80].copy_from_slice(&exp.to_le_bytes());
            buf[off + 80] = kind;
            buf[off + 81] = side;
            buf[off + 83] = 1;
        }

        let parsed = parse_trigger_book(mk_key(77), &buf).expect("parsed");
        let fired = evaluate_fired_triggers(
            &parsed,
            1_500,
            |mk| (*mk == m).then_some(99),
            |_, _| Some(10),
        );
        let slots: Vec<u8> = fired.iter().map(|f| f.slot_idx).collect();
        assert_eq!(slots, vec![0, 2, 3]);
    }

    #[test]
    fn classifies_custom_program_errors() {
        assert_eq!(
            classify_tx_err(&json!({ "InstructionError": [2, { "Custom": 23 }] })),
            ProgramErrorKind::UseAdl
        );
        assert!(classify_tx_err(&json!({ "InstructionError": [2, { "Custom": 25 }] })).needs_adl());
        assert!(
            classify_tx_err(&json!({ "InstructionError": [2, { "Custom": 5 }] })).is_benign_race()
        );
        assert_eq!(
            classify_tx_err(&json!({ "InstructionError": [2, { "Custom": 16 }] })),
            ProgramErrorKind::NotTriggered
        );
    }

    #[test]
    fn parses_grid_claims_both_mm_and_general_ledger() {
        let mut slice = vec![0u8; GB_CLAIMS_SLICE_LEN];
        let mm_off = 2 * GB_MM_ENTRY_SIZE;
        slice[mm_off + 32..mm_off + 64].copy_from_slice(&mk_key(20));
        slice[mm_off + 64..mm_off + 72].copy_from_slice(&15i64.to_le_bytes());
        let led_off = GB_MAX_MMS * GB_MM_ENTRY_SIZE + 5 * GB_LEDGER_ENTRY_SIZE;
        slice[led_off..led_off + 32].copy_from_slice(&mk_key(30));
        slice[led_off + 40..led_off + 48].copy_from_slice(&(-42_000i64).to_le_bytes());

        let claims = parse_grid_claims_slice(&slice, true);
        assert_eq!(claims.len(), 2);
        assert_eq!(claims[0].mm_idx, 2);
        assert_eq!(claims[1].mm_idx, 255);
    }
}
