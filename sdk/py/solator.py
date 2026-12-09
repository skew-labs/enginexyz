"""Solator Python SDK: instruction builders and account decoders for the perp program (program/src/lib.rs).
Prices are in market price units (oracle price scaled by px_mul/px_div), sizes in lots, collateral in token base units.
Builders return solders Instructions; signing and sending stay with the caller."""

import struct
from solders.pubkey import Pubkey
from solders.instruction import Instruction, AccountMeta

TOKEN_PROGRAM = Pubkey.from_string("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA")
IX = dict(
    PLACE=1,
    CANCEL=2,
    BATCH=3,
    UPDATE_ORACLE=4,
    LIQUIDATE=5,
    ADL=6,
    INIT_MARKET=10,
    INIT_SHARD=11,
    INIT_USER=12,
    DEPOSIT=13,
    WITHDRAW=14,
    SETTLE=15,
    AGGREGATE=16,
    SET_TRIGGER=20,
    EXEC_TRIGGER=21,
    CRANK_CLAIM=24,
    ADL_RANK=25,
    SET_ISOLATED=30,
    ISO_TRANSFER=31,
    LIQUIDATE_BOOK=34,
    AGG_INIT=40,
    AGG_POST=41,
    SET_DELEGATE=42,
    OSET_INIT=43,
    ADMIN_PROPOSE=28,
    ADMIN_EXECUTE=29,
    VAULT_DEPOSIT=53,
    VAULT_WITHDRAW=54,
    VAULT_TAKEOVER=55,
    VAULT_CRANK=56,
    SLAB_INIT=60,
    SLAB_QUOTE=63,
    SLAB_FUND=64,
    SLAB_SETTLE=65,
    TAKE_FAST=66,
    SLAB_KILL=67,
    LIQUIDATE_FAST=70,
    ASSERT=71,
    TAKE_FAST_BATCH=72,
    SLAB_GROW=73,
    FAST_SIGNER=74,
    FAST_PX=75,
    FAST_REGISTER=76,
    LIQ_CANCEL=77,
    UPDATE_ORACLE_SOFT=78,
)
ERRORS = {
    1: "BadAccount",
    2: "BadData",
    3: "Margin",
    4: "Stale",
    5: "NotLiquidatable",
    6: "ShardFull",
    7: "NoShard",
    8: "Oracle",
    9: "Expired",
    10: "NotBankrupt",
    11: "Math",
    12: "Cap",
    13: "Ledger",
    14: "FokUnfilled",
    15: "Paused",
    16: "NotTriggered",
    17: "Vault",
    18: "TokenProgram",
    19: "MissingShards",
    20: "Rank",
    21: "Timelock",
    22: "Isolated",
    23: "UseAdl",
    24: "Breaker",
    25: "NoFill",
    26: "Locked",
    27: "Halted",
    28: "Assert",
}
SIDE_BID, SIDE_ASK = 0, 1
FLAG_REDUCE_ONLY = 1
SIZES = dict(AGG=160, OSET=272, MARKET=896, USER=2048, SLAB=41056, FAST=2192, INSURANCE=56, VAULT_LINK=80)
SLAB_QUOTES, PEG_BIAS, LADDER_PEG = 2048, 1 << 31, 1
LADDER_FRESH_SHIFT, FAST_PX_MAX_SLOTS, FAST_PX_MAGIC = 8, 8, b"etfastpx"
ED25519_PROGRAM = Pubkey.from_string("Ed25519SigVerify111111111111111111111111111")
INSTRUCTIONS_SYSVAR = Pubkey.from_string("Sysvar1nstructions1111111111111111111111111")
SLAB_LEVELS = 8


def _w(k):
    return AccountMeta(_pk(k), False, True)


def _r(k):
    return AccountMeta(_pk(k), False, False)


def _s(k, writable=False):
    return AccountMeta(_pk(k), True, writable)


def _pk(k):
    return k if isinstance(k, Pubkey) else Pubkey.from_string(str(k))


def _ix(pid, data, accs):
    return Instruction(_pk(pid), bytes(data), accs)


def vault_pda(pid, seed):
    """Token-vault authority: seed is the market key (own vault) or the pool key (shared collateral)."""
    return Pubkey.find_program_address([b"vault", bytes(_pk(seed))], _pk(pid))[0]


def quote_index(market_idx, side, level):
    """Slot of one quote in a maker's slab: market idx << 4 | side << 3 | level (side 0 bid, 1 ask; level 0..7)."""
    assert 0 <= level < SLAB_LEVELS and side in (0, 1)
    return market_idx << 4 | side << 3 | level


# ---------- accounts ----------
def init_user(pid, authority, user):
    return _ix(pid, [IX["INIT_USER"]], [_s(authority), _w(user)])


def deposit(pid, authority, user, market, token_vault, src, amount):
    return _ix(
        pid,
        bytes([IX["DEPOSIT"]]) + struct.pack("<Q", amount),
        [_s(authority), _w(user), _r(market), _w(token_vault), _w(src), _r(TOKEN_PROGRAM)],
    )


def withdraw(pid, authority, user, market, token_vault, dst, vault_authority, amount, extra=()):
    """extra: every other market the user has a position in; for each market where the user has resting orders, every shard of
    that market (so all of its fills are claimed); for each market where it still has maker margin locked, that market's
    registered FastBook(s) with its fills there settled first (slab_settle)."""
    return _ix(
        pid,
        bytes([IX["WITHDRAW"]]) + struct.pack("<Q", amount),
        [
            _s(authority),
            _w(user),
            _r(market),
            _w(token_vault),
            _w(dst),
            _r(TOKEN_PROGRAM),
            _r(vault_authority),
        ]
        + [_w(x) for x in extra],
    )


# ---------- fast quote path ----------
def slab_init(pid, authority, user, slab):
    return _ix(pid, [IX["SLAB_INIT"]], [_s(authority), _r(user), _w(slab)])


def ladder_items(market_idx, side, peg=False, inv_cap=0, ref_px=None, tol_bps=0, fresh_slots=0):
    """slab_quote settings items for one ladder (side 0 bid, 1 ask); put them before the quote items. peg: quote px become
    offsets from the oracle (px = offset + 2^31). inv_cap: lots of inventory on this side after which the ladder stops.
    ref_px / tol_bps: the ladder stops once the oracle is tol_bps from ref_px. fresh_slots: the ladder fills only while the
    book's signed price is at most that many slots old (1..8; pegged ladders then follow the signed price)."""
    lad = market_idx << 1 | side
    out = [(0xC000 | lad, inv_cap, (1 if peg else 0) | fresh_slots << LADDER_FRESH_SHIFT)]
    if tol_bps:
        out.append((0x8000 | lad, ref_px, tol_bps))
    return out


def slab_grow(pid, account):
    """Grow a slab / fast book made by an earlier program version to the current size. Transfer the extra rent to the account
    first in the same transaction."""
    return _ix(pid, bytes([IX["SLAB_GROW"]]), [_w(account)])


def slab_quote(pid, authority, slab, items):
    """items: [(quote_index, px, qty)]; qty 0 pulls a level. Up to ~95 items per transaction."""
    d = bytes([IX["SLAB_QUOTE"]]) + b"".join(struct.pack("<HII", i, p, q) for i, p, q in items)
    return _ix(pid, d, [_s(authority), _w(slab)])


def slab_kill(pid, authority, slab, on=True):
    return _ix(pid, bytes([IX["SLAB_KILL"], 1 if on else 0]), [_s(authority), _w(slab)])


def slab_fund(pid, authority, user, market, fast, amount, target=None, other_markets=()):
    """Lock (amount > 0) or release (< 0) quoting margin. target > 0 = auto mode (keepers keep margin at target from idle cash)."""
    d = (
        bytes([IX["SLAB_FUND"]])
        + struct.pack("<q", amount)
        + (struct.pack("<q", target) if target is not None else b"")
    )
    return _ix(pid, d, [_s(authority), _w(user), _r(market), _w(fast)] + [_r(x) for x in other_markets])


def slab_settle(pid, user, market, fast, other_markets=()):
    return _ix(pid, [IX["SLAB_SETTLE"]], [_w(user), _r(market), _w(fast)] + [_r(x) for x in other_markets])


def take_fast(
    pid,
    authority,
    user,
    market,
    fast,
    slabs,
    side,
    limit,
    qty,
    reduce_only=False,
    shards=(),
    other_markets=(),
    signed=False,
):
    """Taker order against maker slabs (and resting book orders when opposite shards are passed). IOC at `limit`.
    signed: put ed25519_ix(...) right before this instruction; the book takes the newest signed price from it.
    """
    d = bytes([IX["TAKE_FAST"], side, FLAG_REDUCE_ONLY if reduce_only else 0, len(slabs)]) + struct.pack(
        "<QQ", limit, qty
    )
    return _ix(
        pid,
        d,
        [_s(authority), _w(user), _r(market), _w(fast)]
        + [_r(s) for s in slabs]
        + [_w(s) for s in shards]
        + [_r(x) for x in other_markets]
        + ([_r(INSTRUCTIONS_SYSVAR)] if signed else []),
    )


def fast_px_message(market, px, slot, ts_ms):
    """The 64 bytes a price signer signs for one market: magic, market key, px (price units), its slot, its ms clock."""
    return FAST_PX_MAGIC + bytes(_pk(market)) + struct.pack("<QQQ", px, slot, ts_ms)


def ed25519_ix(entries):
    """Ed25519 program instruction checking [(signer pubkey, 64-byte signature, message)], all kept in its own data (the only
    layout the perp program reads). Goes right before take_fast / take_fast_batch / fast_px_push."""
    n = len(entries)
    base = 2 + 14 * n
    head, body = bytearray([n, 0]), bytearray()
    for pk, sig, msg in entries:
        po = base + len(body)
        body += bytes(_pk(pk))
        so = base + len(body)
        body += bytes(sig)
        mo = base + len(body)
        body += msg
        head += struct.pack("<HHHHHHH", so, 0xFFFF, po, 0xFFFF, mo, len(msg), 0xFFFF)
    return Instruction(ED25519_PROGRAM, bytes(head + body), [])


def fast_signer(pid, admin, market, fast, signer):
    """Admin: the key whose signed prices this book takes (Pubkey.default() = none)."""
    return _ix(pid, bytes([IX["FAST_SIGNER"]]) + bytes(_pk(signer)), [_s(admin), _r(market), _w(fast)])


def fast_px_push(pid, fast, market):
    """Hand the book a newer signed price without trading (after ed25519_ix)."""
    return _ix(pid, bytes([IX["FAST_PX"]]), [_w(fast), _r(market), _r(INSTRUCTIONS_SYSVAR)])


def liquidate_fast(pid, user, market, insurance, fast, slabs, max_qty=2**64 - 1, other_markets=()):
    return _ix(
        pid,
        bytes([IX["LIQUIDATE_FAST"], len(slabs)]) + struct.pack("<Q", max_qty),
        [_w(user), _r(market), _w(insurance), _w(fast)]
        + [_r(s) for s in slabs]
        + [_r(x) for x in other_markets],
    )


# ---------- atomic guard ----------
def assert_state(pid, user, markets=(), tokens=(), min_equity=None, other_markets=()):
    """Last instruction of a multi-leg transaction: reverts everything unless each (market, min_base, max_base) holds,
    each (token_account, min_amount) holds, and cross equity >= min_equity (None = unchecked)."""
    d = bytes([IX["ASSERT"], len(markets), len(tokens)]) + struct.pack(
        "<q", -(2**63) if min_equity is None else min_equity
    )
    d += b"".join(struct.pack("<qq", lo, hi) for _, lo, hi in markets) + b"".join(
        struct.pack("<Q", m) for _, m in tokens
    )
    return _ix(
        pid,
        d,
        [_r(user)]
        + [_r(m) for m, _, _ in markets]
        + [_r(t) for t, _ in tokens]
        + [_r(x) for x in other_markets],
    )


# ---------- oracle / keeper ----------
def update_oracle(pid, market, oracle, oracle2=None, shards=(), members=()):
    """members: every member of an OracleSet primary (all of them, or the program refuses the update)."""
    return _ix(
        pid,
        [IX["UPDATE_ORACLE"]],
        [_w(market), _r(oracle)]
        + [_r(m) for m in members]
        + ([_r(oracle2)] if oracle2 else [])
        + [_r(s) for s in shards],
    )


def update_oracle_soft(pid, market, oracle, oracle2=None, shards=(), members=()):
    """update_oracle that never fails the transaction (post-and-push): an unusable oracle leaves the market untouched."""
    return _ix(
        pid, [IX["UPDATE_ORACLE_SOFT"]], update_oracle(pid, market, oracle, oracle2, shards, members).accounts
    )


def agg_init(pid, authority, agg, feed_id, expo=-8, max_jump_bps=2000):
    """authority signs every later post; agg: program-owned AGG_SIZE account, zeroed."""
    return _ix(
        pid,
        bytes([IX["AGG_INIT"]]) + bytes(feed_id) + struct.pack("<iQ", expo, max_jump_bps),
        [_s(authority), _w(agg)],
    )


def oset_init(pid, creator, oset, members, quorum):
    """OracleSet over independent AGG publishers (quorum > n/2, members distinct). Used once a market's oracle points at it."""
    return _ix(
        pid,
        bytes([IX["OSET_INIT"], quorum, len(members)]) + b"".join(bytes(_pk(m)) for m in members),
        [_s(creator), _w(oset)],
    )


ADMIN_OPS = dict(IMR=4, MMR=5, SET_ADMIN=8, ORACLE2=10, ORACLE=11)


def admin_propose(pid, admin, market, op, val=0, key=None):
    """Timelocked change (TIMELOCK_SLOTS). op 0 cancels the pending one; ORACLE: key = new primary oracle (AGG or OracleSet)."""
    return _ix(
        pid,
        bytes([IX["ADMIN_PROPOSE"], op]) + struct.pack("<Q", val) + (bytes(_pk(key)) if key else b""),
        [_s(admin), _w(market)],
    )


def admin_execute(pid, market):
    """Permissionless once the timelock passed."""
    return _ix(pid, [IX["ADMIN_EXECUTE"]], [_w(market)])


def decode_oset(b):
    if b[:8] != b"PERPOSET":
        return None
    n = b[8]
    return dict(n=n, quorum=b[9], members=[_key(b, 16 + 32 * i) for i in range(n)])


def decode_agg(b):
    if b[:8] != b"PERPAGG\x01":
        return None
    q = lambda o: struct.unpack_from("<q", b, o)[0]
    return dict(
        authority=_key(b, 8),
        feed_id=bytes(b[41:73]),
        price=q(73),
        conf=q(81),
        expo=struct.unpack_from("<i", b, 89)[0],
        publish_time=q(93),
        max_jump_bps=q(109),
        n_sources=q(117),
        ext_px=q(133),
        ext_ts=q(141),
    )


def liquidate_book(pid, user, market, insurance, shards, max_qty=2**64 - 1, other_markets=()):
    return _ix(
        pid,
        bytes([IX["LIQUIDATE_BOOK"]]) + struct.pack("<Q", max_qty),
        [_w(user), _r(market), _w(insurance)] + [_w(s) for s in shards] + [_r(x) for x in other_markets],
    )


# ---------- vault ----------
def vault_deposit(pid, owner, vault, receipt, sub0, market, token_vault, src, amount, active=()):
    """active: every active sub-account besides sub0 and the markets they hold positions in (the program prices the vault from them)."""
    return _ix(
        pid,
        bytes([IX["VAULT_DEPOSIT"]]) + struct.pack("<Q", amount),
        [_s(owner), _w(vault), _w(receipt), _w(sub0), _r(market), _w(token_vault), _w(src), _r(TOKEN_PROGRAM)]
        + [_w(x) for x in active],
    )


def vault_withdraw(
    pid, owner, vault, receipt, sub0, market, token_vault, dst, vault_authority, shares, active=()
):
    return _ix(
        pid,
        bytes([IX["VAULT_WITHDRAW"]]) + struct.pack("<Q", shares),
        [
            _s(owner),
            _w(vault),
            _w(receipt),
            _w(sub0),
            _r(market),
            _w(token_vault),
            _w(dst),
            _r(TOKEN_PROGRAM),
            _r(vault_authority),
        ]
        + [_w(x) for x in active],
    )


# ---------- decoders ----------
def _u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def _i64(b, o):
    return struct.unpack_from("<q", b, o)[0]


def _key(b, o):
    return Pubkey.from_bytes(b[o : o + 32])


def decode_user(b):
    pos = []
    for i in range(16):
        o = 96 + i * 96
        if b[o : o + 32] == bytes(32):
            break  # positions are packed at the front
        pos.append(
            dict(
                market=_key(b, o),
                base=_i64(b, o + 32),
                funding_snap=_i64(b, o + 40),
                bid_open=_u64(b, o + 48),
                ask_open=_u64(b, o + 56),
                n_orders=_u64(b, o + 64),
                cost=_i64(b, o + 72),
                iso_margin=_i64(b, o + 80),
                flags=_u64(b, o + 88),
            )
        )
    return dict(
        authority=_key(b, 8),
        cash=_i64(b, 40),
        tier=_u64(b, 48),
        maker_volume=_u64(b, 56),
        home_vault=_key(b, 64),
        positions=pos,
    )


def decode_fastbook(b):
    n = _u64(b, 48)
    makers = [
        dict(
            slab=_key(b, o),
            user=_key(b, o + 32),
            margin=_i64(b, o + 64),
            budget=_i64(b, o + 72),
            base=_i64(b, o + 80),
            quote=_i64(b, o + 88),
            volume=_u64(b, o + 96),
            target=_i64(b, o + 104),
        )
        for o in (80 + i * 112 for i in range(n))
    ]
    for i, mk in enumerate(
        makers
    ):  # copied from the maker's account at its last settle: position here, rebate bps
        mk["inv0"], mk["rebate_bps"] = (
            (_i64(b, 2008 + i * 16), _u64(b, 2016 + i * 16)) if len(b) >= 2136 else (0, 0)
        )
    sp = (
        dict(px_signer=_key(b, 2136), fast_px=_u64(b, 2168), fast_slot=_u64(b, 2176), fast_ts=_u64(b, 2184))
        if len(b) >= 2192
        else dict(px_signer=Pubkey.default(), fast_px=0, fast_slot=0, fast_ts=0)
    )  # newest signed price this book has seen
    return dict(
        market=_key(b, 8),
        idx=_u64(b, 40),
        oi_long_delta=_i64(b, 56),
        fee_accum=_i64(b, 64),
        fills=_u64(b, 72),
        makers=makers,
        side=_u64(b, 2000) if len(b) >= 2008 else 0,
        **sp
    )  # 0 both sides, 1 makers' bids (sellers hit), 2 makers' asks (buyers hit)


def book_for(market, taker_side):
    """The FastBook a taker order must use: the one the market registered for that side (Market.fast_book; the program refuses
    any other). market: decode_market() dict. Buys (0) hit makers' asks (fast_book[1]), sells (1) hit bids (fast_book[0]).
    """
    k = market["fast_book"][1 if taker_side == 0 else 0]
    return None if k == Pubkey.default() else k


def decode_ladder(b, lad):
    """Maker settings of ladder `lad` (market idx << 1 | side): price quoted against, tolerance bps, flags, inventory cap."""
    if len(b) < SIZES["SLAB"]:
        return dict(ref_px=0, tol_bps=0, pegged=False, inv_max=0, fresh_slots=0)
    ref, tol, fl, inv = struct.unpack_from("<IHHI", b, 96 + SLAB_QUOTES * 16 + lad * 16)
    return dict(
        ref_px=ref,
        tol_bps=tol,
        pegged=bool(fl & LADDER_PEG),
        inv_max=inv,
        fresh_slots=fl >> LADDER_FRESH_SHIFT,
    )


def quote_price(px, oracle, pegged):
    """Price a taker sees for a quote level (pegged ladders: oracle + px - 2^31; 0 = unusable)."""
    if not pegged:
        return px
    e = oracle + px - PEG_BIAS
    return e if 0 < e < 1 << 32 else 0


def decode_slab(b, market_idx=None, oracle=None):
    """Quotes of one market (or all). With `oracle`, each quote also gets `price` (pegged ladders resolved)."""
    q = []
    rng = range(market_idx << 4, (market_idx + 1) << 4) if market_idx is not None else range(SLAB_QUOTES)
    for i in rng:
        px, qty, gen, slot = struct.unpack_from("<IIII", b, 96 + i * 16)
        if qty:
            lad = decode_ladder(b, i >> 3)
            q.append(
                dict(
                    index=i,
                    side="ask" if i >> 3 & 1 else "bid",
                    level=i & 7,
                    px=px,
                    qty=qty,
                    slot=slot,
                    gen=gen,
                    pegged=lad["pegged"],
                    price=quote_price(px, oracle, lad["pegged"]) if oracle is not None else None,
                )
            )
    return dict(
        authority=_key(b, 8),
        user=_key(b, 40),
        gen=_u64(b, 72),
        count=_u64(b, 80),
        killed=_u64(b, 88) != 0,
        quotes=q,
    )


def decode_market(b):
    return dict(
        admin=_key(b, 8),
        mint=_key(b, 40),
        vault=_key(b, 72),
        insurance=_key(b, 104),
        oracle=_key(b, 136),
        imr_bps=_u64(b, 216),
        mmr_bps=_u64(b, 224),
        oracle_px=_u64(b, 280),
        oracle_conf=_u64(b, 288),
        oracle_slot=_u64(b, 296),
        paused=_u64(b, 352),
        n_shards=_u64(b, 456),
        mark_px=_u64(b, 560),
        max_staleness_slots=_u64(b, 232),
        max_conf_bps=_u64(b, 240),
        max_age_secs=_u64(b, 248),
        oracle_ts=struct.unpack_from("<q", b, 376)[0],
        oracle2=_key(b, 384),
        feed_id=bytes(b[168:200]),
        pending_op=_u64(b, 648),
        pending_val=_u64(b, 656),
        pending_eta=_u64(b, 664),
        pending_key=_key(b, 672),
        ext_px=_u64(b, 784),
        fast_book=[_key(b, 832), _key(b, 864)],
    )


def health(user, markets):
    """(equity, initial, maintenance) as the program computes it for cross positions; markets: {market Pubkey: decode_market()}."""
    eq, im, mm = user["cash"], 0, 0
    for p in user["positions"]:
        if p["flags"] & 1:
            continue
        m = markets[p["market"]]
        px = m["mark_px"] or m["oracle_px"]
        b = band_bps(m)
        gross = max(abs(p["base"] + p["bid_open"]), abs(p["base"] - p["ask_open"]))
        eq += p["base"] * px
        im += -(-gross * px * (m["imr_bps"] + b) // 10000)
        mm += -(-abs(p["base"]) * px * (m["mmr_bps"] + b) // 10000)
    return eq, im, mm


BAND_MAX_BPS = 50


def band_bps(m):
    """Oracle band the program adds to the margin requirements: confidence as bps of the oracle price, capped (spec::BAND_MAX_BPS)."""
    return min(BAND_MAX_BPS, m.get("oracle_conf", 0) * 10000 // m["oracle_px"]) if m.get("oracle_px") else 0


def liquidation_price(user, markets, market):
    """Mark price of `market` at which this cross account reaches maintenance, other positions held at their marks.
    Same terms as the program's health (equity = cash + sum base*mark, maintenance = sum |base|*mark*mmr). None when flat,
    isolated, or when the position can't be liquidated by this market's price alone (e.g. fully hedged)."""
    eq_rest, mm_rest, b, mmr = user["cash"], 0, None, None
    for p in user["positions"]:
        if p["flags"] & 1:
            continue
        m = markets[p["market"]]
        px = m["mark_px"] or m["oracle_px"]
        if p["market"] == market:
            b, mmr = p["base"], m["mmr_bps"] + band_bps(m)
            continue
        eq_rest += p["base"] * px
        mm_rest += abs(p["base"]) * px * (m["mmr_bps"] + band_bps(m)) / 10000
    if not b:
        return None
    den = b - abs(b) * mmr / 10000
    if den == 0:
        return None
    px = (mm_rest - eq_rest) / den
    return px if px > 0 else None
