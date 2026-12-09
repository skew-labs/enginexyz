//! Auto-deleveraging: a bankrupt position is closed against the most profitable, most leveraged opposite positions at the
//! bankruptcy price. The ranking is kept on chain (`Rank`), maintained permissionlessly, and `adl` refuses a
//! counterparty that is not at the head of it.

use super::*;

/// ADL score of position `p` at mark price `px`: `(PnL / equity) * (|notional| / equity)`, both scaled `1e4`.
/// Returns `None` when flat, non-profitable, or `equity <= 0`.
pub(crate) fn adl_score_pos(p: &Pos, px: u64, eq: i128) -> Option<i64> {
    if p.base == 0 || eq <= 0 {
        return None;
    }
    let notional = mulf(p.base as i128, px);
    let pnl = notional - p.cost as i128;
    if pnl <= 0 {
        return None;
    }
    let a = pnl.checked_mul(10000).map(|x| x / eq);
    let b = notional.abs().checked_mul(10000).map(|x| x / eq);
    let s = match (a, b) {
        (Some(a), Some(b)) => a.checked_mul(b).map(|x| x / 10000).unwrap_or(i128::MAX),
        _ => i128::MAX,
    };
    Some(s.min(i64::MAX as i128) as i64)
}

pub(crate) fn rank_n(r: &Rank, side: usize) -> usize {
    (if side == 0 { r.n_long } else { r.n_short }) as usize
}

pub(crate) fn rank_set_n(r: &mut Rank, side: usize, n: usize) {
    if side == 0 {
        r.n_long = n as u64
    } else {
        r.n_short = n as u64
    }
}

pub(crate) fn rank_remove(r: &mut Rank, side: usize, user: &Key) {
    let (o, n) = (side * RANK_N, rank_n(r, side));
    if let Some(i) = r.entries[o..o + n].iter().position(|e| e.user == *user) {
        r.entries.copy_within(o + i + 1..o + n, o + i);
        rank_set_n(r, side, n - 1);
    }
}

/// insert sorted by score desc (ties: earlier entry first); full list keeps the top RANK_N.
pub(crate) fn rank_insert(r: &mut Rank, side: usize, user: &Key, score: i64) {
    let (o, n) = (side * RANK_N, rank_n(r, side));
    let i = r.entries[o..o + n].iter().position(|e| e.score < score).unwrap_or(n);
    if i >= RANK_N {
        return;
    }
    let end = if n == RANK_N { n - 1 } else { n };
    r.entries.copy_within(o + i..o + end, o + i + 1);
    r.entries[o + i] = RankEntry { user: *user, score };
    rank_set_n(r, side, end + 1);
}

/// Permissionless: (re)score one account in this market's ADL queue at the current price.
/// accs: market(r), rank(w), user(w), [other markets of the user]
#[inline(never)]
pub(crate) fn adl_rank(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 3 {
        return Err(err(E::BadData));
    }
    let u_has_collat = collat::user_has_collat_flag(&a[2]);
    let m: &Market = load_ref(&a[0], pid, DISC_MARKET, MARKET_SIZE)?;
    let r: &mut Rank = load(&a[1], pid, DISC_RANK, RANK_SIZE)?;
    let (u, _ext_hdr, ext_pos) = oracle_hub::load_user_full(&a[2], pid)?;
    if m.adl_rank != key(&a[1]) {
        return Err(err(E::BadAccount));
    }
    home(u, m)?;
    let clk = clock()?;
    let nw: Now = (clk.slot, clk.unix_timestamp);
    if stale(m, nw) {
        return Err(err(E::Stale));
    }
    let (uk, mk) = (key(&a[2]), key(&a[0]));
    let hub_ref = if a.len() > 3 { oracle_hub::load_trusted_hub(&a[3..], pid, m)? } else { None };
    let u_collat = collat::load_verified_collat(pid, &uk, &u.home_vault, Some(&m.admin), &a[3..], u_has_collat)?;
    oracle_hub::settle_funding_ext(pid, u, ext_pos, a, hub_ref.is_some())?;
    rank_remove(r, 0, &uk);
    rank_remove(r, 1, &uk);
    if let Some(pi) = oracle_hub::pos_find_ext(u, ext_pos, &mk) {
        // Rank unified 0..64 cross and isolated positions via OracleHub (isolated uses own equity).
        let (eq, _, _) = oracle_hub::phealth_ext(pid, u, ext_pos, pi, a, hub_ref, u_collat, nw, false)?;
        let pr = oracle_hub::pos_ref(u, ext_pos, pi);
        if let Some(s) = adl_score_pos(pr, mark(m), eq) {
            rank_insert(r, if pr.base > 0 { 0 } else { 1 }, &uk, s);
        }
    }
    Ok(())
}

/// ADL / backstop for a bankrupt account (equity < 0). The counterparty is NOT chosen by the caller: the
/// program walks the on-chain ranking (opposite side, best score first), re-scores each entry, evicts
/// ineligible ones, and uses the first eligible. The caller must pass the user accounts of every entry it walks.
/// Closes at the mark; deficit -> insurance, then the counterparty up to its own equity (it can never be made
/// bankrupt), remainder recorded as market bad debt.
/// accs: target user(w), market(w), insurance(w), rank(w), ranked users(w)..., [other markets]
#[inline(never)]
pub(crate) fn adl(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 5 {
        return Err(err(E::BadAccount));
    }
    let t_has_collat = collat::user_has_collat_flag(&a[0]);
    let (t, mut ext, ext_pos) = oracle_hub::load_user_full(&a[0], pid)?;
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let ins: &mut Insurance = load(&a[2], pid, DISC_INS, INS_SIZE)?;
    let r: &mut Rank = load(&a[3], pid, DISC_RANK, RANK_SIZE)?;
    if m.insurance != key(&a[2]) || m.adl_rank != key(&a[3]) {
        return Err(err(E::BadAccount));
    }
    home(t, m)?;
    let clk = clock()?;
    let nw: Now = (clk.slot, clk.unix_timestamp);
    if stale(m, nw) {
        return Err(err(E::Stale));
    }
    let (tk, mk) = (key(&a[0]), key(&a[1]));
    let mkts = &a[1..];
    let hub_ref = if a.len() > 4 { oracle_hub::load_trusted_hub(&a[4..], pid, m)? } else { None };
    let t_collat = collat::load_verified_collat(pid, &tk, &t.home_vault, Some(&m.admin), &a[4..], t_has_collat)?;
    claim_all(pid, t, &mut ext, &tk, &a[4..])?;
    oracle_hub::settle_funding_ext(pid, t, ext_pos, mkts, hub_ref.is_some())?;
    let ti = oracle_hub::pos_find_ext(t, ext_pos, &mk).ok_or(err(E::NotBankrupt))?;
    let ti_iso = (oracle_hub::pos_ref(t, ext_pos, ti).flags & POS_ISO) != 0;
    if !ti_iso {
        maker_clear(pid, t, &tk, m, mkts)?;
    }
    if ti < MAX_POS {
        cancel_all_judged(&a[4..], pid, &tk, t, &mut ext, ti)?;
    }
    no_resting_ext(t, ext_pos, ti)?;
    let (eq, _, tmm) = oracle_hub::phealth_ext(pid, t, ext_pos, ti, mkts, hub_ref, t_collat, nw, true)?;
    let fl = oracle_hub::pos_ref(t, ext_pos, ti).flags;
    let eligible = fl & spec::POS_FLAG_ADL_ELIGIBLE != 0 && clk.slot <= (fl >> 8) + LIQ_ADL_WINDOW_SLOTS && eq < tmm;
    if eq >= 0 && !eligible {
        return Err(err(E::NotBankrupt));
    }
    let tb = oracle_hub::pos_ref(t, ext_pos, ti).base;
    if tb == 0 {
        return Err(err(E::NotBankrupt));
    }
    let side = if tb > 0 { 1 } else { 0 }; // counterparties hold the opposite position
    let px = mark(m);
    // AUDIT N-4: every candidate passed by the caller is re-scored now (fresh ranking at use time)
    // Entries that can't be used (the target itself, non-user / foreign accounts) are evicted here too, so after
    // this loop every passed account is freshly scored and the walk needs no second health pass (CU).
    for ca in a[4..].iter() {
        let ck = key(ca);
        if ck == tk {
            rank_remove(r, side, &ck);
            continue;
        }
        let c_has_collat = collat::user_has_collat_flag(ca);
        let Ok((c, _cext_hdr, c_ext)) = oracle_hub::load_user_full(ca, pid) else { continue };
        if home(c, m).is_err() {
            rank_remove(r, side, &ck);
            continue;
        }
        let Ok(c_collat) = collat::load_verified_collat(pid, &ck, &c.home_vault, Some(&m.admin), &a[4..], c_has_collat) else {
            continue;
        };
        // its other markets not passed (and no hub): keeps its place (refused below if it is the top)
        if oracle_hub::settle_funding_ext(pid, c, c_ext, mkts, hub_ref.is_some()).is_err() {
            continue;
        }
        rank_remove(r, side, &ck);
        if let Some(ci) = oracle_hub::pos_find_ext(c, c_ext, &mk) {
            let cp = oracle_hub::pos_ref(c, c_ext, ci);
            if cp.base != 0 && ((cp.base > 0) == (side == 0)) {
                let (ce, _, _) = oracle_hub::phealth_ext(pid, c, c_ext, ci, mkts, hub_ref, c_collat, nw, false)?;
                if let Some(s) = adl_score_pos(cp, px, ce) {
                    rank_insert(r, side, &ck, s);
                }
            }
        }
    }
    if rank_n(r, side) == 0 {
        return Err(err(E::Rank));
    }
    let ck = r.entries[side * RANK_N].user;

    let ca = a[4..].iter().find(|x| key(x) == ck).ok_or(err(E::Rank))?; // top entry must be passed (and was just re-scored)
    let c_has_collat = collat::user_has_collat_flag(ca);
    let (c, _cext_hdr, c_ext) = oracle_hub::load_user_full(ca, pid)?;
    let c_collat = collat::load_verified_collat(pid, &ck, &c.home_vault, Some(&m.admin), &a[4..], c_has_collat)?;
    // the top entry must have been re-scored in this call (its markets or OracleHub passed) and must hold the opposite side now
    if home(c, m).is_err() || oracle_hub::settle_funding_ext(pid, c, c_ext, mkts, hub_ref.is_some()).is_err() {
        return Err(err(E::Rank));
    }
    let ci = oracle_hub::pos_find_ext(c, c_ext, &mk).ok_or(err(E::Rank))?;
    let cb = oracle_hub::pos_ref(c, c_ext, ci).base;
    if cb == 0 || (cb > 0) != (side == 0) {
        return Err(err(E::Rank));
    }
    let q = tb.unsigned_abs().min(cb.unsigned_abs()) as i64;
    // the target's deficit belongs to its whole position: this step carries only the closed lots' share of it
    let share = |d: i128| -> i128 { (d * q as i128 + tb.unsigned_abs() as i128 - 1) / tb.unsigned_abs() as i128 };
    let dq = if tb > 0 { -q } else { q }; // target reduces toward 0
    let n = mulf(dq as i128, px);
    let l0 = long(tb) + long(cb);
    let tp_m = oracle_hub::pos_mut(t, ext_pos, ti);
    let cp_m = oracle_hub::pos_mut(c, c_ext, ci);
    let (otb, ocb) = (tp_m.base, cp_m.base);
    let c_gain = ((mulf(ocb as i128, px) - cp_m.cost as i128) * q as i128 / ocb.unsigned_abs() as i128).max(0);
    tp_m.base += dq;
    let new_tb = tp_m.base;
    tp_m.cost = cost_after(otb, new_tb, tp_m.cost, n)?;
    cp_m.base -= dq;
    let new_cb = cp_m.base;
    cp_m.cost = cost_after(ocb, new_cb, cp_m.cost, -n)?;
    {
        let mw: &mut Market = load(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
        mw.oi_long = mw.oi_long.wrapping_add_signed(long(new_tb) + long(new_cb) - l0);
    }
    oracle_hub::credit_ext(t, ext_pos, ti, -n)?;
    oracle_hub::credit_ext(c, c_ext, ci, n)?;
    let (mut eq2, _, _) = oracle_hub::phealth_ext(pid, t, ext_pos, ti, mkts, hub_ref, t_collat, nw, false)?;
    if eligible && eq2 > 0 {
        let fee = bps_dn(n.abs(), LIQ_FEE_BPS << (LIQ_BOOK_BAND_STEPS - 1)).min(eq2);
        oracle_hub::credit_ext(t, ext_pos, ti, -fee)?;
        ins.balance = i64c(ins.balance as i128 + fee)?;
        eq2 -= fee;
    }
    let (mut ce, _, _) = oracle_hub::phealth_ext(pid, c, c_ext, ci, mkts, hub_ref, c_collat, nw, false)?;
    if eq2 < 0 {
        let deficit = share(-eq2);
        let from_ins = deficit.min(ins.balance.max(0) as i128);
        let from_c = (deficit - from_ins).min(ce.max(0)).min(c_gain);
        ins.balance = i64c(ins.balance as i128 - from_ins)?;
        oracle_hub::credit_ext(c, c_ext, ci, -from_c)?;
        ce -= from_c;
        oracle_hub::credit_ext(t, ext_pos, ti, deficit)?;
        let mw: &mut Market = load(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
        mw.bad_debt = i64c(mw.bad_debt as i128 + deficit - from_ins - from_c)?;
    }
    rank_remove(r, side, &ck);
    if let Some(s) = adl_score_pos(oracle_hub::pos_ref(c, c_ext, ci), px, ce) {
        rank_insert(r, side, &ck, s);
    }
    emit(&[&[EVENTS_ADL as u8], &tk, &ck, &q.to_le_bytes()]);
    oracle_hub::gc_pos_ext(t, ext_pos);
    oracle_hub::gc_pos_ext(c, c_ext);
    Ok(())
}
