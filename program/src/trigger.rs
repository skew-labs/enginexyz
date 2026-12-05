//! Orders that execute later: take-profit, stop-loss, TWAP slices and next-price orders.
//!
//! A next-price order is committed at slot t and can only be filled at the price the book's signer signed for slot
//! t + NEXT_DELAY_SLOTS: neither the taker nor whoever executes it can pick the price, and a maker's quote cannot be
//! picked off by someone who has already seen the next tick. The signed price arrives as an Ed25519 instruction in the
//! same transaction and is read through the instructions sysvar (`next_px`).

use super::*;

/// Slot at which a trigger was committed for next-price execution: a next-price order at its creation (next_slot), a TWAP slice
/// (trigger_px) or a stop (slices_left) when a keeper armed it.
pub(crate) fn commit_slot(t: &Trigger) -> u64 {
    match t.kind & 0xff {
        spec::TRIGGER_KIND_NEXT => t.next_slot,
        TRIGGER_KIND_TWAP => t.trigger_px,
        _ => t.slices_left,
    }
}

/// A live commitment: it can still be filled at its price, so it can be neither replaced nor starved of margin.
pub(crate) fn committed(t: &Trigger, slot: u64) -> bool {
    t.kind != 0
        && (t.kind & 0xff == spec::TRIGGER_KIND_NEXT || t.kind & spec::TRIGGER_KIND_FLAG_ARMED != 0)
        && slot <= commit_slot(t).saturating_add(spec::NEXT_DELAY_SLOTS).saturating_add(spec::NEXT_EXPIRY_SLOTS)
}

/// The price the book's signer signed for slot `want` of this market, from the Ed25519 instruction right before this one (key,
/// signature and message all inside that instruction). One price a market a slot: whoever executes cannot choose it.
pub(crate) fn next_px(
    pid: &Address,
    f: &FastBook,
    m: &Market,
    mk: &Key,
    want: u64,
    nw: Now,
    xs: &[AccountView],
) -> Result<u64, ProgramError> {
    match verify_next_px(pid, f, mk, m.oracle_px, want, xs) {
        Ok(px) => Ok(px),
        Err(e) => {
            // Permissionless liveness fallback: if the off-chain signer/quorum halts or censors past
            // `want + NEXT_FALLBACK_SLOTS`, settle against the decentralized on-chain oracle provided it was
            // published strictly at or after `want` (unknowable at commit slot t) and is fresh.
            if next_px_fallback_ok(
                want,
                nw.0,
                nw.1,
                m.oracle_px,
                m.oracle_slot,
                m.oracle_ts,
                m.max_staleness_slots,
                m.max_age_secs,
            ) {
                Ok(m.oracle_px)
            } else {
                Err(e)
            }
        }
    }
}

/// accs: authority(s), user(w), market(r). data: tag, slot u8, kind u8, side u8, trigger_px, limit_px, qty, tip, interval, slices (u64s)
pub(crate) fn set_trigger(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() < 4 + 6 * 8 {
        return Err(err(E::BadData));
    }
    let u: &mut User = load(&a[1], pid, DISC_USER, USER_SIZE)?;
    let m: &Market = load_ref(&a[2], pid, DISC_MARKET, MARKET_SIZE)?;
    if !sg(pid, &a[0]) || u.authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }
    home(u, m)?;
    let (s, k, side) = (d[1] as usize, d[2] as u64, d[3] as u64);
    let v = |i: usize| rd64(d, 4 + 8 * i);
    // kind byte: low 6 bits = TP/SL/TWAP, bit 6 = FLAG_MARK (>>2 of 256), bit 7 = FLAG_CONFIRM_ORACLE (>>2 of 512)
    let k = (k & 0x3f) | ((k >> 6 & 1) << 8) | ((k >> 7 & 1) << 9);
    if s >= MAX_TRIGGERS || k & 0xff > spec::TRIGGER_KIND_NEXT || side > 1 {
        return Err(err(E::BadData));
    }
    let now = clock()?.slot;
    // a commitment stands until it is filled or lapses: overwriting the slot would be a way to take it back
    if committed(&u.triggers[s], now) {
        return Err(err(E::Locked));
    }
    let next = k & 0xff == spec::TRIGGER_KIND_NEXT;
    let twap = k & 0xff == TRIGGER_KIND_TWAP || next;
    // TP/SL: next_slot is the "has protected a position" mark (see gc_pos); a TWAP's is its next slice
    let armed = u.pos.iter().any(|p| p.market == key(&a[2]) && p.base != 0) as u64;
    let mut t = Trigger {
        market: key(&a[2]),
        kind: k,
        side,
        trigger_px: v(0)?,
        limit_px: v(1)?,
        qty: v(2)?,
        tip: v(3)?,
        interval: v(4)?,
        next_slot: if twap { now } else { armed },
        slices_left: v(5)?,
    };
    // next price: one shot, committed at this slot (next_slot), no trigger level
    if next {
        if t.qty == 0 {
            return Err(err(E::BadData));
        }
        t.trigger_px = 0;
        t.interval = 1;
        t.slices_left = 1;
    } else if twap {
        t.trigger_px = 0;
    } else {
        t.slices_left = 0;
    } // these fields hold the commitment slot once a keeper arms them
    if twap && (t.slices_left == 0 || t.interval == 0) {
        return Err(err(E::BadData));
    }
    u.triggers[s] = t;
    Ok(())
}

/// Permissionless keeper crank. accs: keeper(s), keeper user(w), target user(w), market(r), [fast book(w), slabs(r)...], shards(w)..., [other markets]
/// data: tag, slot u8
pub(crate) fn exec_trigger(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 5 || d.len() < 2 || a[1].address() == a[2].address() {
        return Err(err(E::BadData));
    }
    let kp: &mut User = load(&a[1], pid, DISC_USER, USER_SIZE)?;
    let (t, mut ext) = load_user_split(&a[2], pid)?;
    let m: &Market = load_ref(&a[3], pid, DISC_MARKET, MARKET_SIZE)?;
    if !sg(pid, &a[0]) || kp.authority != key(&a[0]) {
        return Err(err(E::BadAccount));
    }
    home(kp, m)?;
    home(t, m)?;
    let (tk, mk) = (key(&a[2]), key(&a[3]));
    let si = d[1] as usize;
    if si >= MAX_TRIGGERS {
        return Err(err(E::BadData));
    }
    let tr = t.triggers[si];
    if tr.kind == 0 || tr.market != mk {
        return Err(err(E::NotTriggered));
    }
    let clk = clock()?;
    let slot = clk.slot;
    let nw: Now = (slot, clk.unix_timestamp);
    if stale(m, nw) {
        return Err(err(E::Stale));
    }
    let bid = tr.side == SIDE_BID;
    let k8 = tr.kind & 0xff;
    let thr = |px: u64| match k8 {
        TRIGGER_KIND_TP => {
            if bid {
                px <= tr.trigger_px
            } else {
                px >= tr.trigger_px
            }
        }
        TRIGGER_KIND_SL => {
            if bid {
                px >= tr.trigger_px
            } else {
                px <= tr.trigger_px
            }
        }
        _ => false,
    };
    // same rule as perp_core::trigger_fires: oracle by default; FLAG_MARK = mark, + FLAG_CONFIRM_ORACLE = both
    // Next-price execution. A next-price order is committed from its creation; a stop or a TWAP slice once a keeper arms it
    // (arm = 1 in the data, allowed when it would fire). A commitment fills only at the price signed for its own slot +
    // NEXT_DELAY_SLOTS, and lapses NEXT_EXPIRY_SLOTS later.
    let next = k8 == spec::TRIGGER_KIND_NEXT;
    let armed = next || tr.kind & spec::TRIGGER_KIND_FLAG_ARMED != 0;
    let at = commit_slot(&tr) + spec::NEXT_DELAY_SLOTS;
    if armed {
        if slot > at + spec::NEXT_EXPIRY_SLOTS {
            let w = &mut t.triggers[si];
            if next {
                w.kind = 0;
            } else {
                w.kind &= !spec::TRIGGER_KIND_FLAG_ARMED;
                if k8 == TRIGGER_KIND_TWAP {
                    w.trigger_px = 0;
                } else {
                    w.slices_left = 0;
                }
            }
            gc_pos(t);
            return Ok(());
        }
        if slot < at {
            return Err(err(E::NotTriggered));
        }
    }
    let fire = if armed {
        true
    } else if k8 == TRIGGER_KIND_TWAP {
        slot >= tr.next_slot
    } else if tr.kind & spec::TRIGGER_KIND_FLAG_MARK != 0 {
        thr(mark(m)) && (tr.kind & spec::TRIGGER_KIND_FLAG_CONFIRM_ORACLE == 0 || thr(m.oracle_px))
    } else {
        thr(m.oracle_px)
    };
    if !fire {
        return Err(err(E::NotTriggered));
    }
    if !armed && d.len() > 2 && d[2] == 1 {
        let w = &mut t.triggers[si];
        w.kind |= spec::TRIGGER_KIND_FLAG_ARMED;
        if k8 == TRIGGER_KIND_TWAP {
            w.trigger_px = slot;
        } else {
            w.slices_left = slot;
        }
        return Ok(());
    }
    let rest = &a[4..];
    claim_all(pid, t, &mut ext, &tk, rest)?;
    settle_funding_all(pid, t, &a[3..])?;
    let pi = pos_idx(t, &mk, m.funding_index)?;
    let twap = k8 == TRIGGER_KIND_TWAP || next; // a next-price order is one slice
                                                // a slice is what is left over the slices left, so a short fill is caught up by the later ones (and qty < slices still trades)
    let mut qty = if twap { (tr.qty / tr.slices_left.max(1)).max(1).min(tr.qty) } else { tr.qty };
    if twap && qty == 0 {
        t.triggers[si].kind = 0;
        gc_pos(t);
        return Ok(());
    } // nothing left: clear, no tip
    if !twap {
        // the reduce cap is read off the position: with resting orders, verify the account's active shards (UserExt) or all own-side shards
        if t.pos[pi].n_orders != 0 {
            let need_mask = ext.as_deref().map_or(0, |e| ext_mask_of(e, &mk));
            if need_mask != 0 {
                let mut seen_own = [0u64; 4];
                let mut got_mask = 0u64;
                for x in rest {
                    if !x.owned_by(pid) || disc_of(x) != DISC_SHARD {
                        continue;
                    }
                    let s: &Shard = load_ref(x, pid, DISC_SHARD, SHARD_SIZE)?;
                    if s.market != mk {
                        continue;
                    }
                    mark_seen(&mut seen_own, s.shard_no)?;
                    if s.shard_no < 64 {
                        got_mask |= 1u64 << s.shard_no;
                    }
                }
                if got_mask & need_mask != need_mask {
                    return Err(err(E::MissingShards));
                }
            } else {
                all_shards(pid, rest, &mk, m, tr.side)?;
            }
        }
        let b = t.pos[pi].base;
        let cap = if bid && b < 0 {
            (-b) as u64
        } else if !bid && b > 0 {
            b as u64
        } else {
            0
        };
        qty = qty.min(cap);
    } else if m.paused != 0 {
        return Err(err(E::Paused));
    }
    let taker_bps = TIERS[(t.tier as usize).min(TIERS.len() - 1)].0;
    if qty == 0 {
        t.triggers[si].kind = 0;
        gc_pos(t);
        return Ok(());
    } // nothing to reduce: clear, no tip
      // no limit = market: the mark -/+ 10%, so a triggered stop is never sold to a stub bid (and a buy stop can fill at all)
    let limit = if tr.limit_px != 0 {
        tr.limit_px
    } else {
        let px = mark(m);
        let s = bps_of(px, spec::TRIGGER_MARKET_SLIP_BPS);
        if bid {
            px + s
        } else {
            px.saturating_sub(s).max(TICK)
        }
    };
    let opp_side = if bid { SIDE_ASK } else { SIDE_BID };
    let opp = if bid { 1usize } else { 0usize };
    let fast_acc = rest.iter().find(|x| is_fast_disc(disc_of(x)));
    if m.fast_book[opp] != [0; 32] && fast_acc.is_none_or(|x| key(x) != m.fast_book[opp]) {
        return Err(err(E::MissingShards));
    }
    let fk_opt = fast_acc.map(key);
    let bidx = find_book_index(pid, rest, &mk, opp_side, fk_opt.as_ref())?;
    let (passed_sh, _) = if bidx.is_some() {
        passed_shards_mask(pid, rest, &mk, opp_side)?
    } else {
        // Legacy path: every opposite shard must be passed directly (no routing to a worse bid)
        all_shards(pid, rest, &mk, m, opp_side)?;
        (0, 0)
    };
    let tip = core::cmp::min(tr.tip, MAX_KEEPER_TIP) as i64;
    let mut fast_oi_delta = 0i128;
    let mut worst_px = 0u64;
    let filled = if let Some(fx) = fast_acc {
        let fb: &mut FastBook = load_fast(fx, pid)?;
        if fb.market != mk || (fb.side != 0 && fb.side != opp as u64 + 1) || !book_ok(m, &key(fx), opp) {
            return Err(err(E::BadAccount));
        }
        let px0 = mark(m);
        let band = quote_band(px0);
        let (blo, bhi) = bound_range(m);
        let (lo, hi) = (px0.saturating_sub(band).max(blo), (px0 + band).min(bhi));
        let (sl, cnt, _, passed_slabs) = collect_slabs(pid, fb, rest, &tk, None, bidx.is_none(), true)?;
        let base_ix = (fb.idx as usize) << 4 | opp << 3;
        let nx = if armed {
            next_px(pid, fb, m, &mk, at, nw, rest)?
        } else {
            if sl[..cnt]
                .iter()
                .any(|&(sp, _)| unsafe { (*sp).lad.get_unchecked(base_ix >> 3).flags } & spec::LADDER_NEXT != 0)
            {
                return Err(err(E::NotTriggered));
            }
            0
        };
        let r = {
            let mut ev = FastEv::new(&tk, bid);
            let r = fast_match(
                pid,
                fb,
                &sl[..cnt],
                base_ix,
                opp,
                bid,
                lo,
                hi,
                rest,
                &mk,
                m,
                t,
                &tk,
                pi,
                limit,
                qty,
                slot,
                taker_bps,
                &mut ev,
                0,
                nx,
                Some(&mut worst_px),
            )?;
            ev.flush();
            fast_oi_delta = fb.oi_long_delta as i128;
            r
        };
        if let Some(idx) = bidx {
            let px_fresh_now = fb.fast_px != 0 && slot <= fb.fast_slot + spec::FAST_PX_MAX_SLOTS;
            let sh = signer_halted_ok(&fb.px_signer, fb.fast_slot, slot, m.oracle_px, m.oracle_slot);
            verify_book_index_bound(
                idx,
                m,
                Some(fb),
                opp_side,
                &tk,
                passed_sh,
                passed_slabs,
                worst_px,
                book_px(fb, m, slot),
                slot,
                px_fresh_now,
                sh,
                armed,
                nx,
            )?;
        }
        r
    } else {
        if armed {
            return Err(err(E::NotTriggered));
        }
        let tf = take(pid, rest, &mk, m, t, &tk, pi, bid, limit, qty, slot, taker_bps, STP_CANCEL_OLDEST)?;
        worst_px = tf.worst_px;
        if let Some(idx) = bidx {
            verify_book_index_bound(
                idx, m, None, opp_side, &tk, passed_sh, 0, worst_px, m.oracle_px, slot, true, false, false, 0,
            )?;
        }
        tf.filled
    };
    if filled == 0 {
        return Err(err(E::NotTriggered));
    } // AUDIT M-1: no tip / no slice burn without a fill
      // TP/SL: the tip is paid in proportion to the fill, out of what is left of it -- however many partial fills it takes, the
      // keepers together earn the tip once (a keeper feeding it one lot at a time gains nothing)
    let full_tip = tip;
    let tip = if twap { tip } else { (tip as i128 * filled as i128 / qty as i128) as i64 };
    let w = &mut t.triggers[si];
    if twap {
        w.qty -= filled;
        w.slices_left -= 1;
        w.next_slot = slot + tr.interval; // what a slice missed stays in the order
        w.kind &= !spec::TRIGGER_KIND_FLAG_ARMED;
        if !next {
            w.trigger_px = 0;
        } // the next slice is committed afresh
        if w.slices_left == 0 || w.qty == 0 {
            w.kind = 0;
        }
        credit(t, pi, -(tip as i128))?;
        let (eq, im, _) = phealth(pid, t, pi, &a[3..], nw, true)?;
        if eq < im {
            return Err(err(E::Margin));
        }
        // a TWAP slice adds risk like any order: same position and open-interest caps
        let p = &t.pos[pi];
        if m.max_position != 0
            && core::cmp::max((p.base as i128 + p.bid_open as i128).abs(), (p.base as i128 - p.ask_open as i128).abs())
                > m.max_position as i128
        {
            return Err(err(E::Cap));
        }
        if m.max_oi != 0 && m.oi_long as i128 + fast_oi_delta + if bid { filled as i128 } else { 0 } > m.max_oi as i128 {
            return Err(err(E::Cap));
        }
    } else {
        // a partial fill leaves the rest of the stop armed (it used to be spent by its first lot, leaving the position bare)
        if filled == qty {
            w.kind = 0;
        } else {
            w.qty = w.qty.saturating_sub(filled);
            w.tip = (full_tip - tip) as u64;
            w.kind &= !spec::TRIGGER_KIND_FLAG_ARMED;
            w.slices_left = 0;
        }
        // TP/SL reduce: never leave bad debt (fills may include resting orders from shards the keeper passed)
        credit(t, pi, -(tip as i128))?;
        let (eq, _, _) = phealth(pid, t, pi, &a[3..], nw, false)?;
        if eq < 0 {
            return Err(err(E::Margin));
        }
        if t.pos[pi].flags & POS_ISO == 0 {
            let (ce, _, _) = health_im(pid, t, &a[3..], nw, false)?;
            if ce < 0 {
                return Err(err(E::Margin));
            }
        }
    }
    kp.cash = i64c(kp.cash as i128 + tip as i128)?;
    emit(&[&[EVENTS_TRIGGER as u8, si as u8, tr.kind as u8], &tk, &filled.to_le_bytes()]);
    gc_pos(t);
    Ok(())
}
