//! Zero-copy binary account decoders matching `program/src/state.rs`
//! and `perp-core/src/spec.rs`.

use std::collections::HashMap;

pub const DISC_MARKET: u64 = 0x504552504d4b5401;
#[allow(dead_code)]
pub const DISC_SHARD: u64 = 0x5045525053485201;
pub const DISC_USER: u64 = 0x5045525055535201;

pub const SLAB_QUOTES: usize = 2048;
#[allow(dead_code)]
pub const SLAB_LEVELS: usize = 8;
pub const FAST_MAKERS: usize = 8;
pub const QUOTE_MAX_AGE_SLOTS: u64 = 30;
pub const NEXT_QUOTE_MAX_AGE_SLOTS: u64 = 150;
pub const FAST_PX_MAX_SLOTS: u64 = 8;
pub const PEG_BIAS: i64 = 1i64 << 31;

#[inline]
fn r_u16(b: &[u8], off: usize) -> u16 {
    if off + 2 > b.len() {
        return 0;
    }
    u16::from_le_bytes([b[off], b[off + 1]])
}

#[inline]
fn r_u32(b: &[u8], off: usize) -> u32 {
    if off + 4 > b.len() {
        return 0;
    }
    u32::from_le_bytes([b[off], b[off + 1], b[off + 2], b[off + 3]])
}

#[inline]
fn r_u64(b: &[u8], off: usize) -> u64 {
    if off + 8 > b.len() {
        return 0;
    }
    u64::from_le_bytes(b[off..off + 8].try_into().unwrap_or([0; 8]))
}

#[inline]
fn r_i64(b: &[u8], off: usize) -> i64 {
    if off + 8 > b.len() {
        return 0;
    }
    i64::from_le_bytes(b[off..off + 8].try_into().unwrap_or([0; 8]))
}

#[inline]
fn r_pubkey(b: &[u8], off: usize) -> String {
    if off + 32 > b.len() {
        return String::new();
    }
    let slice = &b[off..off + 32];
    if slice.iter().all(|&x| x == 0) {
        return String::new();
    }
    bs58::encode(slice).into_string()
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct DecodedMarket {
    pub imr_bps: u64,
    pub mmr_bps: u64,
    pub px_div: u64,
    pub oracle_px: u64,
    pub oracle_conf: u64,
    pub oracle_slot: u64,
    pub funding_index: i64,
    pub funding_rate: i64,
    pub oi_long: u64,
    pub paused: u64,
    pub oracle_ts: i64,
    pub n_shards: u64,
    pub mark_px: u64,
    pub bound_ref: u64,
    pub bound_bps: u64,
    pub session: u64,
    pub ext_px: u64,
    pub fast_book: [String; 2],
}

pub fn decode_market(b: &[u8]) -> Option<DecodedMarket> {
    if b.len() < 896 || r_u64(b, 0) != DISC_MARKET {
        return None;
    }
    let oracle_px = r_u64(b, 280);
    let mark_raw = r_u64(b, 560);
    Some(DecodedMarket {
        imr_bps: r_u64(b, 216),
        mmr_bps: r_u64(b, 224),
        px_div: r_u64(b, 272),
        oracle_px,
        oracle_conf: r_u64(b, 288),
        oracle_slot: r_u64(b, 296),
        funding_index: r_i64(b, 304),
        funding_rate: r_i64(b, 312),
        oi_long: r_u64(b, 328),
        paused: r_u64(b, 352),
        oracle_ts: r_i64(b, 376),
        n_shards: r_u64(b, 456),
        mark_px: if mark_raw > 0 { mark_raw } else { oracle_px },
        bound_ref: r_u64(b, 728),
        bound_bps: r_u64(b, 736),
        session: r_u64(b, 776),
        ext_px: r_u64(b, 784),
        fast_book: [r_pubkey(b, 832), r_pubkey(b, 864)],
    })
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct DecodedFastMaker {
    pub slab: String,
    pub user: String,
    pub margin: i64,
    pub budget: i64,
    pub base: i64,
    pub quote: i64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct DecodedFastBook {
    pub market: String,
    pub idx: usize,
    pub fee_accum: i64,
    pub fills: u64,
    pub makers: Vec<DecodedFastMaker>,
    pub used: Vec<(u32, u32)>,
    pub side: u64,
    pub inv0: Vec<i64>,
    pub fast_px: u64,
    pub fast_slot: u64,
}

pub fn decode_fast_book(b: &[u8]) -> Option<DecodedFastBook> {
    if b.len() < 80 + FAST_MAKERS * 112 {
        return None;
    }
    let idx = r_u64(b, 40) as usize;
    let n = (r_u64(b, 48) as usize).min(FAST_MAKERS);
    let mut makers = Vec::with_capacity(n);
    for i in 0..n {
        let o = 80 + i * 112;
        makers.push(DecodedFastMaker {
            slab: r_pubkey(b, o),
            user: r_pubkey(b, o + 32),
            margin: r_i64(b, o + 64),
            budget: r_i64(b, o + 72),
            base: r_i64(b, o + 80),
            quote: r_i64(b, o + 88),
        });
    }
    let used_base = 80 + FAST_MAKERS * 112; // 976
    let mut used = Vec::with_capacity(FAST_MAKERS * 16);
    for i in 0..(FAST_MAKERS * 16) {
        let o = used_base + i * 8;
        used.push((r_u32(b, o), r_u32(b, o + 4)));
    }
    let side = if b.len() >= 2008 { r_u64(b, 2000) } else { 0 };
    let mut inv0 = Vec::with_capacity(n);
    for i in 0..n {
        if b.len() >= 2136 {
            inv0.push(r_i64(b, 2008 + i * 16));
        } else {
            inv0.push(0);
        }
    }
    let fast_px = if b.len() >= 2192 { r_u64(b, 2168) } else { 0 };
    let fast_slot = if b.len() >= 2192 { r_u64(b, 2176) } else { 0 };

    Some(DecodedFastBook {
        market: r_pubkey(b, 8),
        idx,
        fee_accum: r_i64(b, 64),
        fills: r_u64(b, 72),
        makers,
        used,
        side,
        inv0,
        fast_px,
        fast_slot,
    })
}

#[derive(Clone, Debug)]
struct SlabQuote {
    side: u8,
    level: usize,
    px: u32,
    qty: u32,
    gen: u32,
    slot: u32,
}

#[derive(Clone, Debug)]
struct SlabLadder {
    ref_px: u32,
    tol_bps: u16,
    pegged: bool,
    inv_max: u32,
    fresh_slots: u64,
    life: u64,
}

fn decode_ladder(b: &[u8], lad_idx: usize) -> SlabLadder {
    let min_slab = 96 + SLAB_QUOTES * 16 + (lad_idx + 1) * 16;
    if b.len() < min_slab {
        return SlabLadder {
            ref_px: 0,
            tol_bps: 0,
            pegged: false,
            inv_max: 0,
            fresh_slots: 0,
            life: QUOTE_MAX_AGE_SLOTS,
        };
    }
    let o = 96 + SLAB_QUOTES * 16 + lad_idx * 16;
    let fl = r_u16(b, o + 6);
    SlabLadder {
        ref_px: r_u32(b, o),
        tol_bps: r_u16(b, o + 4),
        pegged: (fl & 1) == 1,
        inv_max: r_u32(b, o + 8),
        fresh_slots: (fl >> 8) as u64,
        life: if (fl & 2) != 0 {
            NEXT_QUOTE_MAX_AGE_SLOTS
        } else {
            QUOTE_MAX_AGE_SLOTS
        },
    }
}

fn quote_price(px: u32, oracle_px: u64, pegged: bool) -> u64 {
    if !pegged {
        return px as u64;
    }
    let e = (oracle_px as i64) + (px as i64) - PEG_BIAS;
    if e > 0 && e < (u32::MAX as i64) {
        e as u64
    } else {
        0
    }
}

/// Exact Rust equivalent of `sdk/solator.ts::fastDepth` enforcing all maker slab safety guards.
pub fn compute_fast_depth(
    fb: &DecodedFastBook,
    slabs: &HashMap<String, Vec<u8>>,
    slot: u64,
    mark_px: u64,
    mut oracle_px: u64,
) -> Vec<(u8, u64, u64)> {
    let mut out = Vec::new();
    if fb.fast_px > 0 && slot <= fb.fast_slot.saturating_add(FAST_PX_MAX_SLOTS) {
        oracle_px = fb.fast_px;
    }
    if oracle_px == 0 {
        oracle_px = mark_px;
    }

    let start_i = fb.idx.saturating_mul(16);
    let end_i = ((fb.idx + 1).saturating_mul(16)).min(SLAB_QUOTES);

    for (mi, m) in fb.makers.iter().enumerate() {
        let Some(raw) = slabs.get(&m.slab) else {
            continue;
        };
        if raw.len() < 96 + end_i * 16 {
            continue;
        }
        let killed = r_u64(raw, 88) != 0;
        if killed || m.budget <= 0 {
            continue;
        }

        let mut quotes = Vec::with_capacity(16);
        for i in start_i..end_i {
            let o = 96 + i * 16;
            let qty = r_u32(raw, o + 4);
            if qty > 0 {
                quotes.push(SlabQuote {
                    side: ((i >> 3) & 1) as u8,
                    level: i & 7,
                    px: r_u32(raw, o),
                    qty,
                    gen: r_u32(raw, o + 8),
                    slot: r_u32(raw, o + 12),
                });
            }
        }

        let inv = fb.inv0.get(mi).copied().unwrap_or(0).saturating_add(m.base);
        for sd in [0u8, 1u8] {
            if fb.side != 0 && fb.side != (sd as u64 + 1) {
                continue;
            }
            let lad = decode_ladder(raw, (fb.idx << 1) | (sd as usize));
            if lad.fresh_slots > 0
                && (fb.fast_px == 0 || slot > fb.fast_slot.saturating_add(lad.fresh_slots.min(FAST_PX_MAX_SLOTS)))
            {
                continue;
            }
            if lad.tol_bps > 0 && lad.ref_px > 0 {
                let ref_p = lad.ref_px as u128;
                let diff = (oracle_px as i128 - ref_p as i128).unsigned_abs();
                if diff * 10_000 > ref_p * (lad.tol_bps as u128) {
                    continue;
                }
            }

            let mut room: i64 = if lad.inv_max > 0 {
                let imax = lad.inv_max as i64;
                if sd == 1 {
                    imax.saturating_add(inv)
                } else {
                    imax.saturating_sub(inv)
                }
            } else {
                i64::MAX
            };

            for q in &quotes {
                if q.side != sd {
                    continue;
                }
                let px = quote_price(q.px, oracle_px, lad.pegged);
                if px == 0 {
                    continue;
                }
                if slot > (q.slot as u64).saturating_add(lad.life) {
                    continue;
                }
                if mark_px > 0 {
                    let diff = (px as i128 - mark_px as i128).unsigned_abs();
                    if diff * 10_000 > (mark_px as u128) * 500 {
                        continue;
                    }
                }
                let used_idx = mi * 16 + ((sd as usize) << 3) + q.level;
                let (u_gen, u_qty) = fb.used.get(used_idx).copied().unwrap_or((0, 0));
                let left = if u_gen == q.gen {
                    q.qty.saturating_sub(u_qty) as u64
                } else {
                    q.qty as u64
                };
                let max_by_budget = (m.budget as u64) / px;
                let qty = left.min(max_by_budget).min(room.max(0) as u64);
                if qty > 0 {
                    room = room.saturating_sub(qty as i64);
                    out.push((sd, px, qty));
                }
            }
        }
    }
    out
}

/// Decodes resting Shard orders (limit / peg / spline).
#[allow(dead_code)]
pub fn decode_shard(b: &[u8], oracle_px: u64) -> Vec<(u8, u64, u64)> {
    if b.len() < 88 || r_u64(b, 0) != DISC_SHARD {
        return Vec::new();
    }
    let side = r_u64(b, 40) as u8;
    let n = (r_u64(b, 64) as usize).min(64);
    let mut out = Vec::new();
    // Order struct is 104 bytes starting after Shard header (disc8 + market32 + side8 + lo8 + width8 + seq8 + n8 + nled8 + oi_delta8 + fee8 + shard_no8 = 112? Verify len)
    let hdr = 112usize;
    let order_sz = 104usize;
    if b.len() < hdr + n * order_sz {
        return out;
    }
    for i in 0..n {
        let o = hdr + i * order_sz;
        let qty = r_u64(b, o + 48);
        if qty == 0 {
            continue;
        }
        let price = r_u64(b, o + 40);
        let meta = r_u64(b, o + 72);
        let kind = meta & 0xff;
        let a1 = r_i64(b, o + 80);
        let a2 = r_u64(b, o + 88);
        let a3 = r_u64(b, o + 96);
        if kind == 1 {
            // KIND_PEG
            let mut p = (oracle_px as i64 + a1).max(1) as u64;
            if a2 > 0 && p < a2 {
                p = a2;
            }
            if a3 > 0 && p > a3 {
                p = a3;
            }
            out.push((side, p, qty));
        } else if kind == 0 {
            out.push((side, price, qty));
        }
    }
    out
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct DecodedUserPos {
    pub market: String,
    pub base: i64,
    pub funding_snap: i64,
    pub bid_open: u64,
    pub ask_open: u64,
    pub n_orders: u64,
    pub cost: i64,
    pub iso_margin: i64,
    pub flags: u64,
}

#[derive(Clone, Debug)]
#[allow(dead_code)]
pub struct DecodedUser {
    pub authority: String,
    pub cash: i64,
    pub tier: u64,
    pub maker_volume: u64,
    pub positions: Vec<DecodedUserPos>,
}

pub fn decode_user(b: &[u8]) -> Option<DecodedUser> {
    if b.len() < 96 + 16 * 96 || r_u64(b, 0) != DISC_USER {
        return None;
    }
    let mut positions = Vec::new();
    for i in 0..16 {
        let o = 96 + i * 96;
        let mkt = r_pubkey(b, o);
        if mkt.is_empty() {
            break;
        }
        let base = r_i64(b, o + 32);
        let bid_open = r_u64(b, o + 48);
        let ask_open = r_u64(b, o + 56);
        let cost = r_i64(b, o + 72);
        let iso_margin = r_i64(b, o + 80);
        if base == 0 && bid_open == 0 && ask_open == 0 && iso_margin == 0 {
            continue;
        }
        positions.push(DecodedUserPos {
            market: mkt,
            base,
            funding_snap: r_i64(b, o + 40),
            bid_open,
            ask_open,
            n_orders: r_u64(b, o + 64),
            cost,
            iso_margin,
            flags: r_u64(b, o + 88),
        });
    }
    Some(DecodedUser {
        authority: r_pubkey(b, 8),
        cash: r_i64(b, 40),
        tier: r_u64(b, 48),
        maker_volume: r_u64(b, 56),
        positions,
    })
}


pub const GRID_ORDERS_OFFSET: usize = 35_968;
pub const GRID_ORDERS_LEN: usize = 32_768; // 512 * 64 B (slim 68.7 KB GridBook)

/// Decodes active GridBook orders from a `dataSlice` starting at `GRID_ORDERS_OFFSET`.
/// Each `GridOrder` (64 B): owner(32), raw_tick(u64 @ +32), lots(u64 @ +40), prev(u32 @ +48),
/// next(u32 @ +52), side(u16 @ +56: 0=bid, 1=ask), mm_idx(u16 @ +58), active(u32 @ +60).
pub fn decode_grid_orders(slice: &[u8]) -> Vec<(u16, u64, u64)> {
    let mut out = Vec::with_capacity(64);
    let n = slice.len() / 64;
    for i in 0..n {
        let o = i * 64;
        let active = r_u32(slice, o + 60);
        if active == 0 {
            continue;
        }
        let side = u16::from_le_bytes([slice[o + 56], slice[o + 57]]);
        if side > 1 {
            continue;
        }
        let raw_tick = r_u64(slice, o + 32);
        let lots = r_u64(slice, o + 40);
        if raw_tick > 0 && lots > 0 {
            out.push((side, raw_tick, lots));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_market_and_user_decoding() {
        let mut m = vec![0u8; 900];
        m[0..8].copy_from_slice(&DISC_MARKET.to_le_bytes());
        m[216..224].copy_from_slice(&1000u64.to_le_bytes());
        m[272..280].copy_from_slice(&100000000u64.to_le_bytes());
        m[280..288].copy_from_slice(&50500u64.to_le_bytes());
        m[560..568].copy_from_slice(&50505u64.to_le_bytes());
        let dm = decode_market(&m).expect("decode_market");
        assert_eq!(dm.imr_bps, 1000);
        assert_eq!(dm.px_div, 100000000);
        assert_eq!(dm.oracle_px, 50500);
        assert_eq!(dm.mark_px, 50505);

        let mut u = vec![0u8; 96 + 16 * 96];
        u[0..8].copy_from_slice(&DISC_USER.to_le_bytes());
        u[8] = 1;
        u[40..48].copy_from_slice(&10_000_000_000i64.to_le_bytes());
        let du = decode_user(&u).expect("decode_user");
        assert_eq!(du.cash, 10_000_000_000);
        assert!(du.positions.is_empty());
    }

    #[test]
    fn test_quote_price_peg() {
        assert_eq!(quote_price(100, 50000, false), 100);
        let biased = (PEG_BIAS + 12) as u32;
        assert_eq!(quote_price(biased, 50000, true), 50012);
    }
}
