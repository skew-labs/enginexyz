//! Signed price verification: decentralized k-of-n `PxQuorum`, on-chain enforced `Lease`, equivocation slashing,
//! and permissionless decentralized oracle liveness fallback.
//!
//! `FastBook.px_signer` may name:
//!   1. A program-owned `PxQuorum` account (`DISC_PX_QUORUM`): requires >= `quorum` distinct, non-slashed independent
//!      signers for the same market and returns their exact median (subject to `max_disp_bps` and `FAST_PX_MAX_DEV_BPS`).
//!      Eliminates single-signer centralization completely.
//!   2. A program-owned `Lease` account (`DISC_LEASE`): enforces on-chain that ONLY `l.members[l.holder]` may sign and
//!      ONLY for slots `l.since <= sl <= l.expiry`. No shared private key; a rogue host cannot ignore its own lease.
//!   3. A legacy Ed25519 pubkey (backwards-compatible single-signer mode).
//!
//! Both `PxQuorum` and `Lease` support permissionless cryptographic equivocation slashing (`IX_PX_QUORUM_SLASH`,
//! `IX_LEASE_SLASH`), and committed next-price orders + liquidations degrade cleanly to the decentralized on-chain
//! oracle (`NEXT_FALLBACK_SLOTS`, `FAST_SIGNER_HALT_SLOTS`) if off-chain signers halt or censor.

use super::*;

/// Ed25519SigVerify111111111111111111111111111
pub(crate) const ED25519_ID: Key = [
    3, 125, 70, 214, 124, 147, 251, 190, 18, 249, 66, 143, 131, 141, 64, 255, 5, 112, 116, 73, 39, 244, 138, 100, 252,
    202, 112, 68, 128, 0, 0, 0,
];

/// Pure k-of-n median & dispersion check (proved by Kani).
/// Sorts `prices[..cnt]` ascending, enforces `cnt >= quorum > 0`, `prices[0] > 0`, and
/// `(max - min) * 10000 <= min * disp_bps`, then returns the exact integer median.
#[inline(always)]
pub(crate) fn quorum_median_check(prices: &mut [u64], cnt: usize, quorum: u64, disp_bps: u64) -> Option<u64> {
    if quorum == 0 || cnt < quorum as usize || cnt > prices.len() {
        return None;
    }
    // Insertion sort on <= 8 elements (stack-tiny, deterministic, O(n^2) with n <= 8)
    for i in 1..cnt {
        let v = prices[i];
        let mut j = i;
        while j > 0 && prices[j - 1] > v {
            prices[j] = prices[j - 1];
            j -= 1;
        }
        prices[j] = v;
    }
    let lo = prices[0];
    let hi = prices[cnt - 1];
    if lo == 0 {
        return None;
    }
    if (hi - lo) as u128 * 10000 > lo as u128 * disp_bps as u128 {
        return None;
    }
    let med = if cnt & 1 == 1 {
        prices[cnt / 2]
    } else {
        // Overflow-safe midpoint for u64
        let a = prices[cnt / 2 - 1];
        let b = prices[cnt / 2];
        a + (b - a) / 2
    };
    Some(med)
}

/// Pure on-chain lease enforcement predicate (proved by Kani):
/// only the active holder may sign, and strictly within `[since, expiry]`.
#[inline(always)]
pub(crate) fn lease_sig_allowed(holder: u64, n: u64, since: u64, expiry: u64, signer_idx: usize, sl: u64) -> bool {
    expiry != 0
        && n > 0
        && holder < n
        && signer_idx == holder as usize
        && since <= expiry
        && sl >= since
        && sl <= expiry
}

/// Pure equivocation predicate (proved by Kani):
/// - For `NEXT_PX_MAGIC`: two distinct prices for the same `(market, slot)` is always slashable equivocation.
/// - For `FAST_PX_MAGIC`: two distinct prices for the same `(market, slot, ts)` is slashable equivocation.
#[inline(always)]
pub(crate) fn equivocation_match(
    magic1: &[u8],
    mk1: &[u8],
    px1: u64,
    sl1: u64,
    ts1: u64,
    magic2: &[u8],
    mk2: &[u8],
    px2: u64,
    sl2: u64,
    ts2: u64,
) -> bool {
    if magic1 != magic2 || mk1 != mk2 || sl1 != sl2 || px1 == px2 || px1 == 0 || px2 == 0 {
        return false;
    }
    if magic1 == spec::NEXT_PX_MAGIC {
        true
    } else if magic1 == spec::FAST_PX_MAGIC {
        ts1 == ts2
    } else {
        false
    }
}

/// Pure permissionless oracle liveness fallback predicate for committed next-price orders (proved by Kani):
/// activates ONLY after `want + NEXT_FALLBACK_SLOTS` AND requires a strictly post-commit (`oracle_slot >= want`)
/// fresh decentralized on-chain oracle update.
#[inline(always)]
pub(crate) fn next_px_fallback_ok(
    want: u64,
    now: u64,
    now_ts: i64,
    oracle_px: u64,
    oracle_slot: u64,
    oracle_ts: i64,
    max_stale: u64,
    max_age: u64,
) -> bool {
    oracle_px != 0
        && oracle_px >> 32 == 0
        && now >= want.saturating_add(spec::NEXT_FALLBACK_SLOTS)
        && oracle_slot >= want
        && now <= oracle_slot.saturating_add(max_stale)
        && now_ts.saturating_sub(oracle_ts) <= max_age as i64
}

/// Pure halt detector for liquidations / ADL: off-chain fast signer has been silent > `FAST_SIGNER_HALT_SLOTS`
/// while the decentralized on-chain oracle is fresh within `FAST_GUARD_MAX_AGE_SLOTS`.
#[inline(always)]
pub(crate) fn signer_halted_ok(
    px_signer: &Key,
    fast_slot: u64,
    slot: u64,
    oracle_px: u64,
    oracle_slot: u64,
) -> bool {
    *px_signer != [0; 32]
        && slot > fast_slot.saturating_add(spec::FAST_SIGNER_HALT_SLOTS)
        && oracle_px != 0
        && slot <= oracle_slot.saturating_add(spec::FAST_GUARD_MAX_AGE_SLOTS)
}

pub(crate) enum PxAuth<'a> {
    Quorum(&'a PxQuorum),
    Lease(&'a Lease),
    Single(Key),
}

/// Fail-closed auth resolver (SOL-HIGH-01): if `FastBook.disc` is pinned to `DISC_FAST_QUORUM` or
/// `DISC_FAST_LEASE`, omitting the program-owned Quorum/Lease account from `xs` is rejected with `BadAccount`
/// and can NEVER downgrade to `PxAuth::Single`.
pub(crate) fn resolve_px_auth<'a>(pid: &Address, f: &FastBook, xs: &'a [AccountView]) -> Result<PxAuth<'a>, ProgramError> {
    let signer = &f.px_signer;
    match f.disc {
        DISC_FAST_QUORUM => {
            let x = xs.iter().find(|x| key(x) == *signer && x.owned_by(pid)).ok_or(err(E::BadAccount))?;
            Ok(PxAuth::Quorum(load_ref(x, pid, DISC_PX_QUORUM, PX_QUORUM_SIZE)?))
        }
        DISC_FAST_LEASE => {
            let x = xs.iter().find(|x| key(x) == *signer && x.owned_by(pid)).ok_or(err(E::BadAccount))?;
            Ok(PxAuth::Lease(load_ref(x, pid, DISC_LEASE, LEASE_SIZE)?))
        }
        _ => {
            if let Some(x) = xs.iter().find(|x| key(x) == *signer && x.owned_by(pid)) {
                return match disc_of(x) {
                    DISC_PX_QUORUM => Ok(PxAuth::Quorum(load_ref(x, pid, DISC_PX_QUORUM, PX_QUORUM_SIZE)?)),
                    DISC_LEASE => Ok(PxAuth::Lease(load_ref(x, pid, DISC_LEASE, LEASE_SIZE)?)),
                    _ => Err(err(E::BadAccount)),
                };
            }
            Ok(PxAuth::Single(*signer))
        }
    }
}

/// Determine the pinned `FastBook.disc` for a newly assigned `px_signer` key (SOL-HIGH-01).
pub(crate) fn px_signer_disc(pid: &Address, signer: &Key, mode_hint: u64, accs: &[AccountView]) -> Result<u64, ProgramError> {
    if *signer == [0; 32] {
        return Ok(DISC_FAST);
    }
    if let Some(x) = accs.iter().find(|x| key(x) == *signer && x.owned_by(pid)) {
        return match disc_of(x) {
            DISC_LEASE => {
                if mode_hint == 2 {
                    return Err(err(E::BadAccount));
                }
                let _ = load_ref::<Lease>(x, pid, DISC_LEASE, LEASE_SIZE)?;
                Ok(DISC_FAST_LEASE)
            }
            DISC_PX_QUORUM => {
                if mode_hint == 1 {
                    return Err(err(E::BadAccount));
                }
                let _ = load_ref::<PxQuorum>(x, pid, DISC_PX_QUORUM, PX_QUORUM_SIZE)?;
                Ok(DISC_FAST_QUORUM)
            }
            _ => Err(err(E::BadAccount)),
        };
    }
    match mode_hint {
        1 => Ok(DISC_FAST_LEASE),
        2 => Ok(DISC_FAST_QUORUM),
        0 => Ok(DISC_FAST),
        _ => Err(err(E::BadData)),
    }
}

/// Run `f` on the raw Ed25519 instruction bytes immediately preceding the current instruction.
/// Returns `Ok(None)` if the Instructions sysvar is absent or the previous instruction is not Ed25519.
pub(crate) fn with_prev_ed25519<R>(
    xs: &[AccountView],
    f: impl FnOnce(&[u8]) -> Result<R, ProgramError>,
) -> Result<Option<R>, ProgramError> {
    let Some(x) = xs.iter().find(|x| x.address() == &INSTRUCTIONS_ID) else { return Ok(None) };
    let ins = Instructions::try_from(x)?;
    let cur = ins.load_current_index() as usize;
    if cur == 0 {
        return Ok(None);
    }
    let e = ins.load_instruction_at(cur - 1)?;
    if e.get_program_id().to_bytes() != ED25519_ID {
        return Ok(None);
    }
    let d = e.get_instruction_data();
    if d.is_empty() {
        return Ok(None);
    }
    Ok(Some(f(d)?))
}

/// Decode entry `i` of a self-contained Ed25519 precompile instruction (key, sig, msg all in the same ix data,
/// message length == `FAST_PX_MSG`). Returns `Some((pk_slice, msg_slice))`.
#[inline(always)]
pub(crate) fn ed25519_entry(d: &[u8], i: usize) -> Option<(&[u8], &[u8])> {
    let o = 2 + 14 * i;
    if d.len() < o + 14 {
        return None;
    }
    let h = |k: usize| u16::from_le_bytes([d[o + 2 * k], d[o + 2 * k + 1]]) as usize;
    if h(1) != 0xffff || h(3) != 0xffff || h(6) != 0xffff || h(5) != spec::FAST_PX_MSG {
        return None;
    }
    let (pk, mo) = (h(2), h(4));
    if d.len() < pk + 32 || d.len() < mo + spec::FAST_PX_MSG {
        return None;
    }
    Some((&d[pk..pk + 32], &d[mo..mo + spec::FAST_PX_MSG]))
}

/// Find a conflicting Ed25519 signature pair from any member in `members[..n]` inside `d`.
/// Returns `Some(member_idx)` on cryptographic proof of equivocation.
pub(crate) fn find_equivocating_member(d: &[u8], members: &[Key], n: usize, skip_mask: u64) -> Result<Option<usize>, ProgramError> {
    let cnt = d[0] as usize;
    for i in 0..cnt {
        let Some((pk1, m1)) = ed25519_entry(d, i) else { continue };
        if pk1 == [0u8; 32] {
            continue;
        }
        let Some(mi) = members[..n].iter().position(|k| *k == pk1) else { continue };
        if (skip_mask >> mi) & 1 != 0 {
            continue;
        }
        let (px1, sl1, ts1) = (rd64(m1, 40)?, rd64(m1, 48)?, rd64(m1, 56)?);
        for j in (i + 1)..cnt {
            let Some((pk2, m2)) = ed25519_entry(d, j) else { continue };
            if pk2 != pk1 {
                continue;
            }
            let (px2, sl2, ts2) = (rd64(m2, 40)?, rd64(m2, 48)?, rd64(m2, 56)?);
            if equivocation_match(&m1[0..8], &m1[8..40], px1, sl1, ts1, &m2[0..8], &m2[8..40], px2, sl2, ts2) {
                return Ok(Some(mi));
            }
        }
    }
    Ok(None)
}

/// Take the newest signed price for book `f` from the Ed25519 instruction right before this one, when the Instructions
/// sysvar is among `xs`. Enforces `PxQuorum` (k-of-n median + dispersion), on-chain `Lease` (active holder + slot
/// window), or legacy single `px_signer`.
pub(crate) fn fresh_px(
    pid: &Address,
    f: &mut FastBook,
    mk: &Key,
    oracle: u64,
    nw: Now,
    xs: &[AccountView],
) -> ProgramResult {
    if f.px_signer == [0; 32] || oracle == 0 {
        return Ok(());
    }
    let slot = nw.0;
    // Upper bound on off-chain millisecond timestamp (clock + 10s) prevents `ts = u64::MAX` permanent freeze (SOL-MED-01).
    let max_ts = if nw.1 > 0 { (nw.1 as u64).saturating_add(10).saturating_mul(1000) } else { u64::MAX - 1 };
    let auth = resolve_px_auth(pid, f, xs)?;
    let _ = with_prev_ed25519(xs, |d| {
    match auth {
        PxAuth::Quorum(q) => {
            let n = (q.n as usize).min(PX_QUORUM_MAX);
            let mut prices = [0u64; PX_QUORUM_MAX];
            let mut cnt = 0usize;
            let mut seen = 0u64;
            let mut min_sl = u64::MAX;
            let mut min_ts = u64::MAX;
            for i in 0..d[0] as usize {
                let Some((pk, msg)) = ed25519_entry(d, i) else { continue };
                if &msg[0..8] != &spec::FAST_PX_MAGIC || &msg[8..40] != mk {
                    continue;
                }
                let Some(mi) = q.members[..n].iter().position(|k| *k == pk) else { continue };
                if ((q.slashed | seen) >> mi) & 1 != 0 {
                    continue;
                }
                let (px, sl, ts) = (rd64(msg, 40)?, rd64(msg, 48)?, rd64(msg, 56)?);
                if ts <= f.fast_ts
                    || ts > max_ts
                    || px == 0
                    || px >> 32 != 0
                    || sl.saturating_add(spec::FAST_PX_TAKE_SLOTS) < slot
                    || moved(px, oracle, spec::FAST_PX_MAX_DEV_BPS)
                {
                    continue;
                }
                seen |= 1u64 << mi;
                prices[cnt] = px;
                cnt += 1;
                if sl < min_sl {
                    min_sl = sl;
                }
                if ts < min_ts {
                    min_ts = ts;
                }
            }
            let disp = if q.max_disp_bps == 0 { spec::PX_QUORUM_DEFAULT_DISP_BPS } else { q.max_disp_bps };
            if let Some(med) = quorum_median_check(&mut prices, cnt, q.quorum, disp) {
                f.fast_px = med;
                f.fast_slot = min_sl.min(slot);
                f.fast_ts = min_ts;
            }
        }
        PxAuth::Lease(l) => {
            let n = (l.n as usize).min(LEASE_MEMBERS);
            let h = l.holder as usize;
            if h >= n || l.members[h] == [0; 32] {
                return Ok(());
            }
            let active_pk = &l.members[h];
            for i in 0..d[0] as usize {
                let Some((pk, msg)) = ed25519_entry(d, i) else { continue };
                if pk != active_pk || &msg[0..8] != &spec::FAST_PX_MAGIC || &msg[8..40] != mk {
                    continue;
                }
                let (px, sl, ts) = (rd64(msg, 40)?, rd64(msg, 48)?, rd64(msg, 56)?);
                if !lease_sig_allowed(l.holder, l.n, l.since, l.expiry, h, sl)
                    || ts <= f.fast_ts
                    || ts > max_ts
                    || px == 0
                    || px >> 32 != 0
                    || sl.saturating_add(spec::FAST_PX_TAKE_SLOTS) < slot
                    || moved(px, oracle, spec::FAST_PX_MAX_DEV_BPS)
                {
                    continue;
                }
                f.fast_px = px;
                f.fast_slot = sl.min(slot);
                f.fast_ts = ts;
            }
        }
        PxAuth::Single(signer_pk) => {
            for i in 0..d[0] as usize {
                let Some((pk, msg)) = ed25519_entry(d, i) else { continue };
                if pk != &signer_pk || &msg[0..8] != &spec::FAST_PX_MAGIC || &msg[8..40] != mk {
                    continue;
                }
                let (px, sl, ts) = (rd64(msg, 40)?, rd64(msg, 48)?, rd64(msg, 56)?);
                if ts <= f.fast_ts
                    || ts > max_ts
                    || px == 0
                    || px >> 32 != 0
                    || sl.saturating_add(spec::FAST_PX_TAKE_SLOTS) < slot
                    || moved(px, oracle, spec::FAST_PX_MAX_DEV_BPS)
                {
                    continue;
                }
                f.fast_px = px;
                f.fast_slot = sl.min(slot);
                f.fast_ts = ts;
            }
        }
    }
    Ok(())
    })?;
    Ok(())
}

/// Read the committed next-price for slot `want` of market `mk`, enforcing `PxQuorum`, on-chain `Lease`,
/// or legacy single signer. Returns `Err(E::NotTriggered)` if no valid price is present.
pub(crate) fn verify_next_px(
    pid: &Address,
    f: &FastBook,
    mk: &Key,
    oracle: u64,
    want: u64,
    xs: &[AccountView],
) -> Result<u64, ProgramError> {
    let no = err(E::NotTriggered);
    if f.px_signer == [0; 32] || oracle == 0 {
        return Err(no);
    }
    let auth = resolve_px_auth(pid, f, xs)?;
    match with_prev_ed25519(xs, |d| {
    match auth {
        PxAuth::Quorum(q) => {
            let n = (q.n as usize).min(PX_QUORUM_MAX);
            let mut prices = [0u64; PX_QUORUM_MAX];
            let mut cnt = 0usize;
            let mut seen = 0u64;
            for i in 0..d[0] as usize {
                let Some((pk, msg)) = ed25519_entry(d, i) else { continue };
                if &msg[0..8] != &spec::NEXT_PX_MAGIC || &msg[8..40] != mk {
                    continue;
                }
                let Some(mi) = q.members[..n].iter().position(|k| *k == pk) else { continue };
                if ((q.slashed | seen) >> mi) & 1 != 0 {
                    continue;
                }
                let (px, sl) = (rd64(msg, 40)?, rd64(msg, 48)?);
                if sl != want || px == 0 || px >> 32 != 0 || moved(px, oracle, spec::FAST_PX_MAX_DEV_BPS) {
                    continue;
                }
                seen |= 1u64 << mi;
                prices[cnt] = px;
                cnt += 1;
            }
            let disp = if q.max_disp_bps == 0 { spec::PX_QUORUM_DEFAULT_DISP_BPS } else { q.max_disp_bps };
            quorum_median_check(&mut prices, cnt, q.quorum, disp).ok_or(no)
        }
        PxAuth::Lease(l) => {
            let n = (l.n as usize).min(LEASE_MEMBERS);
            let h = l.holder as usize;
            if h >= n || l.members[h] == [0; 32] {
                return Err(no);
            }
            if !lease_sig_allowed(l.holder, l.n, l.since, l.expiry, h, want) {
                return Err(no);
            }
            let active_pk = &l.members[h];
            for i in 0..d[0] as usize {
                let Some((pk, msg)) = ed25519_entry(d, i) else { continue };
                if pk != active_pk || &msg[0..8] != &spec::NEXT_PX_MAGIC || &msg[8..40] != mk {
                    continue;
                }
                let (px, sl) = (rd64(msg, 40)?, rd64(msg, 48)?);
                if sl != want || px == 0 || px >> 32 != 0 || moved(px, oracle, spec::FAST_PX_MAX_DEV_BPS) {
                    continue;
                }
                return Ok(px);
            }
            Err(no)
        }
        PxAuth::Single(signer_pk) => {
            for i in 0..d[0] as usize {
                let Some((pk, msg)) = ed25519_entry(d, i) else { continue };
                if pk != &signer_pk || &msg[0..8] != &spec::NEXT_PX_MAGIC || &msg[8..40] != mk {
                    continue;
                }
                let (px, sl) = (rd64(msg, 40)?, rd64(msg, 48)?);
                if sl != want || px == 0 || px >> 32 != 0 || moved(px, oracle, spec::FAST_PX_MAX_DEV_BPS) {
                    continue;
                }
                return Ok(px);
            }
            Err(no)
        }
    }
    })? {
        Some(px) => Ok(px),
        None => Err(err(E::NotTriggered)),
    }
}

/// Price pegged ladders and tolerance checks use: the book's signed price while fresh, else the oracle.
#[inline(always)]
pub(crate) fn book_px(f: &FastBook, m: &Market, slot: u64) -> u64 {
    if f.fast_px != 0 && slot <= f.fast_slot.saturating_add(spec::FAST_PX_MAX_SLOTS) {
        f.fast_px
    } else {
        m.oracle_px
    }
}

/// Admin sets the key (or `PxQuorum` / `Lease` account address) whose signed prices a book takes (zero = none).
/// accs: admin(s), market(r), fast(w). data: tag, key [32]
pub(crate) fn fast_signer(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 3 || d.len() != 33 {
        return Err(err(E::BadData));
    }
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let f: &mut FastBook = load_fast(&a[2], pid)?;
    if !auth(pid, &m.admin, a) || f.market != key(&a[1]) {
        return Err(err(E::BadAccount));
    }
    if d[1..33] != [0u8; 32] && (f.px_signer != [0; 32] || m.oracle_px != 0) {
        return Err(err(E::Timelock));
    }
    f.px_signer.copy_from_slice(&d[1..33]);
    f.disc = px_signer_disc(pid, &f.px_signer, 0, &a[3..])?;
    f.fast_px = 0;
    f.fast_slot = 0;
    f.fast_ts = 0;
    Ok(())
}

/// Anyone may hand a book a newer signed price without trading.
/// accs: fast(w), market(r), Instructions sysvar, [optional PxQuorum or Lease(r)]
pub(crate) fn fast_px_push(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 3 {
        return Err(err(E::BadData));
    }
    let f: &mut FastBook = load_fast(&a[0], pid)?;
    let m: &Market = load_ref(&a[1], pid, DISC_MARKET, MARKET_SIZE)?;
    let mk = key(&a[1]);
    if f.market != mk {
        return Err(err(E::BadAccount));
    }
    let clk = clock()?;
    fresh_px(pid, f, &mk, m.oracle_px, (clk.slot, clk.unix_timestamp), &a[2..])
}

/// Initialize a decentralized k-of-n `PxQuorum` signer set.
/// accs: admin(s), quorum(w, zeroed). data: tag u8, quorum u8, max_disp_bps u16 LE, n u8, n * member [32]
pub(crate) fn px_quorum_init(pid: &Address, a: &mut [AccountView], d: &[u8]) -> ProgramResult {
    if a.len() < 2 || d.len() < 5 {
        return Err(err(E::BadData));
    }
    let quorum = d[1] as usize;
    let max_disp_bps = u16::from_le_bytes([d[2], d[3]]) as u64;
    let n = d[4] as usize;
    if n == 0
        || n > PX_QUORUM_MAX
        || quorum == 0
        || quorum > n
        || max_disp_bps > spec::FAST_PX_MAX_DEV_BPS
        || d.len() != 5 + 32 * n
    {
        return Err(err(E::BadData));
    }
    if !sg(pid, &a[0]) || !a[1].owned_by(pid) || a[1].data_len() < PX_QUORUM_SIZE || disc_of(&a[1]) != 0 {
        return Err(err(E::BadAccount));
    }
    let mut members = [[0u8; 32]; PX_QUORUM_MAX];
    for i in 0..n {
        members[i].copy_from_slice(&d[5 + 32 * i..37 + 32 * i]);
        if members[i] == [0; 32] || members[..i].contains(&members[i]) {
            return Err(err(E::BadData));
        }
    }
    let q: &mut PxQuorum = load_init(&a[1], pid, PX_QUORUM_SIZE)?;
    q.disc = DISC_PX_QUORUM;
    q.admin = key(&a[0]);
    q.members = members;
    q.n = n as u64;
    q.quorum = quorum as u64;
    q.max_disp_bps = max_disp_bps;
    q.slashed = 0;
    Ok(())
}

/// Permissionless equivocation slashing for `PxQuorum`: permanently revokes any member proven via two valid
/// Ed25519 signatures in the preceding instruction to have signed conflicting prices.
/// accs: quorum(w), Instructions sysvar
pub(crate) fn px_quorum_slash(pid: &Address, a: &mut [AccountView]) -> ProgramResult {
    if a.len() < 2 {
        return Err(err(E::BadData));
    }
    let q: &mut PxQuorum = load(&a[0], pid, DISC_PX_QUORUM, PX_QUORUM_SIZE)?;
    let n = (q.n as usize).min(PX_QUORUM_MAX);
    let mi = with_prev_ed25519(&a[1..], |d| find_equivocating_member(d, &q.members, n, q.slashed))?
        .flatten()
        .ok_or(err(E::BadData))?;
    q.slashed |= 1u64 << mi;
    Ok(())
}
