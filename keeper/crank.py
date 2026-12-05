"""Solator permissionless keeper crank (DEVNET). One process does three jobs:
  1. liquidation: liquidate_book (IX 34, book first, 25% chunks, escalating band) -> ADL backstop (IX 6) when the program
     answers UseAdl (insurance can't cover) or the book is empty (NoFill -> ADL-eligible window).
  2. TP/SL: exec_trigger (IX 21) when the trigger price is crossed (oracle, or mark / mark+oracle per flags).
  3. TWAP: exec_trigger (IX 21) every `interval` slots while slices remain.
Health math mirrors program/src/lib.rs (health / iso_health, mark = mark_px or oracle_px) to pick candidates; every action is
simulated first, so the program stays the judge (racing keepers / stale views just get NotLiquidatable/NotTriggered -> skipped).
Key: KEEPER_KEY file (never printed). Public RPC only, rate limited. Env: CRANK_RPC, CRANK_RPS, CRANK_PERIOD, CRANK_MAX_SOL_DAY.
"""

import base64, json, os, re, struct, sys, threading, time, collections
from solders.keypair import Keypair
from solders.pubkey import Pubkey
from solders.instruction import Instruction, AccountMeta
from solders.transaction import Transaction, VersionedTransaction
from solders.message import MessageV0
from solders.address_lookup_table_account import AddressLookupTableAccount
from solders.hash import Hash
from solders.system_program import create_account, CreateAccountParams
import urllib.request

HERE = os.path.dirname(os.path.abspath(__file__))
URL = os.environ.get("CRANK_RPC", "https://api.devnet.solana.com")
PID = Pubkey.from_string(os.environ["CRANK_PROGRAM"])
KEY = os.environ.get("KEEPER_KEY", HERE + "/../devnet-keys/keeper_crank1.json")
STATE = os.environ.get("CRANK_STATE", HERE + "/crank_state.json")
RPS = float(os.environ.get("CRANK_RPS", "4"))
PERIOD = float(os.environ.get("CRANK_PERIOD", "3"))
MAX_SOL_DAY = float(os.environ.get("CRANK_MAX_SOL_DAY", "0.5"))
MIN_BAL = 50_000_000
CU_PRICE = int(os.environ.get("CRANK_CU_PRICE", "1000"))  # micro-lamports/CU (devnet: minimal)
CU_PRICE_MAX = int(
    os.environ.get("CRANK_CU_PRICE_MAX", "200000")
)  # cap for the dynamic fee (micro-lamports/CU)
FEE_CACHE = {}
ONLY = set(filter(None, os.environ.get("CRANK_ONLY_MARKETS", "").split(",")))
TOKEN = Pubkey.from_string("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA")
CB = Pubkey.from_string("ComputeBudget111111111111111111111111111111")
# layout (program/src/state.rs, checked against mm-bot/perp_spec.hpp)
MARKET_SIZE, USER_SIZE, SHARD_SIZE, INS_SIZE = 896, 2048, 10096, 56
M_MINT, M_VAULT, M_INS, M_ORACLE, M_IMR, M_MMR, M_STALE_SLOTS, M_MAX_AGE = (
    40,
    72,
    104,
    136,
    216,
    224,
    232,
    248,
)
M_OPX, M_OSLOT, M_PAUSED, M_OTS, M_ORACLE2, M_NSH, M_RANK, M_MARK = 280, 296, 352, 376, 384, 456, 464, 560
M_OCONF = 288
BAND_MAX_BPS = 50  # oracle band added to the requirements (spec::BAND_MAX_BPS)
U_AUTH, U_CASH, U_HOME, U_POS, U_TRIG, POS_SZ, TRIG_SZ = 8, 40, 64, 96, 1632, 96, 104
N_POS = 16
DISC_USER, DISC_MARKET, DISC_SHARD = 0x5045525055535201, 0x504552504D4B5401, 0x5045525053485201
E_NAMES = {
    3: "Margin",
    4: "Stale",
    5: "NotLiquidatable",
    10: "NotBankrupt",
    15: "Paused",
    16: "NotTriggered",
    19: "MissingShards",
    20: "Rank",
    23: "UseAdl",
    25: "NoFill",
}
POS_ISO, POS_ADL_ELIG, ADL_WINDOW = 1, 2, 25


def redact(x):
    return re.sub(r"(api-key=)[^&\s\"']*", r"\1***", str(x))  # never log a provider key


def log(*a):
    print(time.strftime("%H:%M:%S"), *(redact(x) for x in a), flush=True)


# ---------- rate-limited RPC ----------
_lk = threading.Lock()
_next = [0.0]
STATS = collections.Counter()


def rpc(method, params, tries=8):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    for i in range(tries):
        with _lk:
            w = _next[0] - time.time()
            if w > 0:
                time.sleep(w)
            _next[0] = max(time.time(), _next[0]) + 1.0 / RPS
        try:
            STATS["rpc"] += 1
            r = json.loads(
                urllib.request.urlopen(
                    urllib.request.Request(URL, body, {"Content-Type": "application/json"}), timeout=30
                ).read()
            )
            if "error" in r and r["error"].get("code") in (429, -32005, -32004):
                raise RuntimeError(r["error"])
            return r
        except Exception as e:
            STATS["rpc_retry"] += 1
            if i == tries - 1:
                raise
            time.sleep(min(20, 0.5 * 2**i))  # exponential backoff (429-friendly)


def gpa(size, filters=(), slc=None):
    cfg = {"encoding": "base64", "commitment": "confirmed", "filters": [{"dataSize": size}, *filters]}
    if slc:
        cfg["dataSlice"] = {"offset": slc[0], "length": slc[1]}
    return [
        (a["pubkey"], base64.b64decode(a["account"]["data"][0]))
        for a in rpc("getProgramAccounts", [str(PID), cfg])["result"]
    ]


def acct(pk):
    v = rpc("getAccountInfo", [str(pk), {"encoding": "base64", "commitment": "confirmed"}])["result"]["value"]
    return base64.b64decode(v["data"][0]) if v else None


def u64(b, o):
    return struct.unpack_from("<Q", b, o)[0]


def i64(b, o):
    return struct.unpack_from("<q", b, o)[0]


def pk(b, o):
    return str(Pubkey.from_bytes(b[o : o + 32]))


W = lambda k: AccountMeta(Pubkey.from_string(str(k)), False, True)
R = lambda k: AccountMeta(Pubkey.from_string(str(k)), False, False)


def _key():
    sid = os.environ.get("KEEPER_SECRET")  # AWS: key lives only in Secrets Manager, loaded into memory
    if sid:
        import subprocess

        return json.loads(
            subprocess.run(
                [
                    "aws",
                    "secretsmanager",
                    "get-secret-value",
                    "--region",
                    os.environ.get("AWS_REGION", "ap-northeast-1"),
                    "--secret-id",
                    sid,
                    "--query",
                    "SecretString",
                    "--output",
                    "text",
                ],
                capture_output=True,
                text=True,
                check=True,
            ).stdout
        )
    return json.load(open(KEY))


kp = Keypair.from_bytes(bytes(_key()))
ME = str(kp.pubkey())
st = json.load(open(STATE)) if os.path.exists(STATE) else {}
st.setdefault("kusers", {})
st.setdefault("ktoken", {})
st.setdefault("spend", [])


def save():
    json.dump(st, open(STATE + ".tmp", "w"), indent=1)
    os.replace(STATE + ".tmp", STATE)


# ---------- fee budget ----------
def spent_24h():
    now = time.time()
    st["spend"] = [s for s in st["spend"] if now - s[0] < 86400]
    return sum(s[1] for s in st["spend"]) / 1e9


def budget_ok(essential=False):
    """Fee budget for routine work (maker settles, triggers). Liquidation and ADL are essential: they never stop on the budget
    (an unliquidated account is a loss for everyone), only on the wallet's minimum balance."""
    if essential:
        return True
    if spent_24h() >= MAX_SOL_DAY:
        STATS["budget_block"] += 1
        if STATS["budget_block"] % 100 == 1:
            log("ALERT fee budget for routine work used up; liquidations continue")
        return False
    return True


# ---------- tx ----------
def cu_price(ixs):
    """Priority fee from what recently landed on the accounts this tx writes (local fee market): 75th percentile of the
    last ~150 slots, floored at CRANK_CU_PRICE and capped at CRANK_CU_PRICE_MAX. Cached 10 s per account set.
    Liquidations race other keepers, so paying the going rate on the hot market account is what gets them in.
    """
    keys = sorted({str(a.pubkey) for ix in ixs for a in ix.accounts if a.is_writable})[:128]
    k = tuple(keys)
    hit = FEE_CACHE.get(k)
    if hit and time.time() - hit[0] < 10:
        return hit[1]
    p = CU_PRICE
    try:
        fees = sorted(x["prioritizationFee"] for x in rpc("getRecentPrioritizationFees", [keys])["result"])
        if fees:
            p = max(CU_PRICE, min(CU_PRICE_MAX, fees[int(len(fees) * 0.75)]))
    except Exception:
        pass
    FEE_CACHE[k] = (time.time(), p)
    return p


def cb(cu, price=None):
    return [
        Instruction(CB, bytes([2]) + struct.pack("<I", cu), []),
        Instruction(CB, bytes([3]) + struct.pack("<Q", CU_PRICE if price is None else price), []),
    ]


BH = [None, 0.0]


def blockhash():
    if BH[0] is None or time.time() - BH[1] > 2:
        BH[0] = Hash.from_string(
            rpc("getLatestBlockhash", [{"commitment": "confirmed"}])["result"]["value"]["blockhash"]
        )
        BH[1] = time.time()
    return BH[0]


def build(ixs, signers=(), cu=400_000, price=None):
    """Legacy when it fits, else v0 with the keeper's address lookup tables (accounts with many positions, big makers)."""
    bh = blockhash()
    ixs = cb(cu, cu_price(ixs) if price is None else price) + ixs
    raw = bytes(Transaction.new_signed_with_payer(ixs, kp.pubkey(), [kp, *signers], bh))
    if len(raw) <= 1232:
        return raw
    alts = alt_accounts()
    if alts:
        msg = MessageV0.try_compile(kp.pubkey(), ixs, alts, bh)
        raw = bytes(VersionedTransaction(msg, [kp, *signers]))
        if len(raw) <= 1232:
            STATS["v0_tx"] += 1
            return raw
        alt_want(
            a.pubkey for ix in ixs for a in ix.accounts
        )  # missing from the tables: add them for the next try
    raise ValueError(f"tx too large {len(raw)}B")


def custom_err(err):
    try:
        ie = err["InstructionError"]
        c = ie[1]["Custom"] if isinstance(ie[1], dict) else None
        return ie[0], c
    except Exception:
        return None, None


def simulate(raw):
    r = rpc(
        "simulateTransaction",
        [
            base64.b64encode(raw).decode(),
            {"encoding": "base64", "sigVerify": False, "commitment": "confirmed"},
        ],
    )["result"]["value"]
    return r["err"], r.get("unitsConsumed"), r.get("logs") or []


ASYNC = (
    {}
)  # sig -> (sent, label): routine sends are confirmed in the background (the loop never waits on them)


def confirm_bg():
    while True:
        time.sleep(2)
        try:
            sigs = list(ASYNC)[:200]
            if not sigs:
                continue
            for sg, v in zip(sigs, rpc("getSignatureStatuses", [sigs])["result"]["value"]):
                sent, label = ASYNC[sg]
                if v and v.get("confirmationStatus") in ("confirmed", "finalized"):
                    ASYNC.pop(sg)
                    st["spend"].append([time.time(), 5000])
                    STATS["bg_ok" if v.get("err") is None else "bg_fail"] += 1
                    if v.get("err") is not None:
                        log(label, "FAIL", v["err"], sg)
                elif time.time() - sent > 60:
                    ASYNC.pop(sg)
                    STATS["bg_dropped"] += 1
        except Exception as e:
            log("confirm_bg", str(e)[:120])


def send_async(label, raw):
    sig = rpc(
        "sendTransaction",
        [base64.b64encode(raw).decode(), {"encoding": "base64", "skipPreflight": True, "maxRetries": 3}],
    ).get("result")
    if sig:
        ASYNC[sig] = (time.time(), label)
    return bool(sig)


def send(label, raw, wait=30):
    """send + confirm; returns (ok, err, sig). Fee accounted from the confirmed meta."""
    sig = rpc(
        "sendTransaction",
        [base64.b64encode(raw).decode(), {"encoding": "base64", "skipPreflight": True, "maxRetries": 5}],
    ).get("result")
    if not sig:
        return False, "send failed", None
    t0 = time.time()
    while time.time() - t0 < wait:
        s = rpc("getSignatureStatuses", [[sig]])["result"]["value"][0]
        if s and s.get("confirmationStatus") in ("confirmed", "finalized"):
            fee = 5000
            try:
                fee = rpc(
                    "getTransaction",
                    [
                        sig,
                        {"commitment": "confirmed", "encoding": "json", "maxSupportedTransactionVersion": 0},
                    ],
                )["result"]["meta"]["fee"]
            except Exception:
                pass
            st["spend"].append([time.time(), fee])
            save()
            log(label, "OK" if s["err"] is None else f"FAIL {s['err']}", sig)
            return s["err"] is None, s["err"], sig
        time.sleep(0.5)
    log(label, "not confirmed (blockhash expires; safe to retry later)", sig)
    return False, "timeout", sig


# ---------- address lookup tables (v0 transactions for liquidations of accounts with many positions) ----------
ALT_PID = Pubkey.from_string("AddressLookupTab1e1111111111111111111111111")
SYSP = Pubkey.from_string("11111111111111111111111111111111")
ALT = {"tables": {}, "want": set(), "t": 0.0}  # tables: address -> [keys]
ALT_T = [None]


def alt_accounts():
    return [
        AddressLookupTableAccount(Pubkey.from_string(a), [Pubkey.from_string(k) for k in ks])
        for a, ks in ALT["tables"].items()
        if ks
    ]


def alt_want(keys):
    for k in keys:
        ALT["want"].add(str(k))


def alt_read(a):
    d = acct(a)
    return [str(Pubkey.from_bytes(d[i : i + 32])) for i in range(56, len(d) - 31, 32)] if d else None


def alt_sync():
    """Keep every static account the crank passes (markets, insurance, ranks, oracles and set members, shards, registered books
    and their slabs, keeper accounts) in the keeper's own lookup tables. Runs at most once a minute; new tables / extensions are
    small legacy transactions."""
    if time.time() - ALT["t"] < 60:
        return  # not budgeted: liquidations of big accounts depend on the tables
    ALT["t"] = time.time()
    try:
        for m in MK[0].values():
            alt_want(
                [
                    m.k,
                    m.ins,
                    m.rank,
                    m.oracle,
                    m.vault,
                    *oset_members(m.oracle),
                    *m.shards,
                    *[x for x in m.fb if x],
                ]
            )
            for fk in m.fb:
                if fk:
                    alt_want(FSLABS.get(fk, []))
        alt_want([TOKEN, *st["kusers"].values()])
        for a in st.setdefault("alts", []):
            ks = alt_read(a)
            if ks is not None:
                ALT["tables"][a] = ks
        have = {k for ks in ALT["tables"].values() for k in ks}
        miss = sorted(ALT["want"] - have - {str(Pubkey.default())})
        while miss:
            tab = next((a for a, ks in ALT["tables"].items() if len(ks) < 256), None)
            if tab is None:
                slot = rpc("getSlot", [{"commitment": "finalized"}])["result"]
                addr, bump = Pubkey.find_program_address(
                    [bytes(kp.pubkey()), struct.pack("<Q", slot)], ALT_PID
                )
                ix = Instruction(
                    ALT_PID,
                    struct.pack("<IQB", 0, slot, bump),
                    [
                        AccountMeta(addr, False, True),
                        AccountMeta(kp.pubkey(), True, False),
                        AccountMeta(kp.pubkey(), True, True),
                        AccountMeta(SYSP, False, False),
                    ],
                )
                ok, _, _ = send("lookup table create", build([ix], (), 50_000, CU_PRICE))
                if not ok:
                    return
                st["alts"].append(str(addr))
                save()
                ALT["tables"][str(addr)] = []
                tab = str(addr)
            room = 256 - len(ALT["tables"][tab])
            chunk = miss[: min(20, room)]
            ix = Instruction(
                ALT_PID,
                struct.pack("<IQ", 2, len(chunk)) + b"".join(bytes(Pubkey.from_string(k)) for k in chunk),
                [
                    AccountMeta(Pubkey.from_string(tab), False, True),
                    AccountMeta(kp.pubkey(), True, False),
                    AccountMeta(kp.pubkey(), True, True),
                    AccountMeta(SYSP, False, False),
                ],
            )
            ok, _, _ = send(f"lookup table +{len(chunk)}", build([ix], (), 50_000, CU_PRICE))
            if not ok:
                return
            ALT["tables"][tab] = ALT["tables"][tab] + chunk
            miss = miss[len(chunk) :]
    except Exception as e:
        log("lookup tables", str(e)[:150])


# ---------- chain view ----------
# Accounts come from a cache: one getProgramAccounts per type at start and every CRANK_REFRESH_S, plus programSubscribe
# streams (markets, users, fast books) that update it as soon as an account changes and wake the loop. Detection latency is
# the stream's, not the polling period's, and the RPC load stays flat.
WS_URL = os.environ.get("CRANK_WS") or URL.replace("https://", "wss://").replace("http://", "ws://").replace(
    ":8899", ":8900"
)
REFRESH_S = float(os.environ.get("CRANK_REFRESH_S", "60"))
MIN_TICK = float(os.environ.get("CRANK_MIN_TICK", "0.3"))
RAW = {}
RAW_T = [0.0]
WAKE = threading.Event()
STREAM_UP = [False]
WS_SLOT = [0, 0.0]  # latest slot seen on the stream, when
# "processed": react one slot earlier; every action re-validates on chain, so a rolled-back slot costs at most a failed tx fee
WS_COMMIT = os.environ.get("CRANK_WS_COMMITMENT", "processed")


def cached(size):
    return list(RAW.get(size, {}).items())


def refresh_raw(force=False):
    # without a live stream the cache is only as fresh as the last full read: then read every tick, as before
    if (
        not force
        and STREAM_UP[0]
        and time.time() - RAW_T[0] < REFRESH_S
        and all(RAW.get(z) is not None for z in STREAM_SIZES)
    ):
        return
    for z in STREAM_SIZES:
        RAW[z] = dict(gpa(z))
    RAW_T[0] = time.time()


def ws_loop():
    try:
        import asyncio, websockets
    except ImportError:
        log("stream off: websockets not installed, polling every tick")
        return

    async def run():
        while True:
            try:
                async with websockets.connect(WS_URL, ping_interval=20, max_size=2**24) as ws:
                    for i, z in enumerate(STREAM_SIZES):
                        await ws.send(
                            json.dumps(
                                {
                                    "jsonrpc": "2.0",
                                    "id": i + 1,
                                    "method": "programSubscribe",
                                    "params": [
                                        str(PID),
                                        {
                                            "encoding": "base64",
                                            "commitment": WS_COMMIT,
                                            "filters": [{"dataSize": z}],
                                        },
                                    ],
                                }
                            )
                        )
                    subs = {}
                    async for msg in ws:
                        j = json.loads(msg)
                        if "result" in j and "id" in j:
                            subs[j["result"]] = STREAM_SIZES[j["id"] - 1]
                            if len(subs) == len(STREAM_SIZES):
                                STREAM_UP[0] = True
                                RAW_T[0] = 0.0
                                log("stream up", WS_URL)
                            continue
                        prm = j.get("params")
                        z = subs.get(prm.get("subscription")) if prm else None
                        if z is None:
                            continue
                        v = prm["result"]["value"]
                        RAW.setdefault(z, {})[v["pubkey"]] = base64.b64decode(v["account"]["data"][0])
                        cs = prm["result"].get("context", {}).get("slot")
                        if cs and cs > WS_SLOT[0]:
                            WS_SLOT[0] = cs
                            WS_SLOT[1] = time.time()
                        STATS["ws_update"] += 1
                        WAKE.set()
            except Exception as e:
                STREAM_UP[0] = False
                STATS["ws_reconnect"] += 1
                log("stream", str(e)[:150])
                await asyncio.sleep(5)

    asyncio.run(run())


class Mkt:
    pass


SH = {}
SH_T = [0]


def load_shards():
    if time.time() - SH_T[0] < 600 and SH:
        return
    SH.clear()
    for k, d in gpa(SHARD_SIZE, slc=(0, 112)):
        if u64(d, 0) == DISC_SHARD:
            SH.setdefault(pk(d, 8), []).append((u64(d, 104), k))
    for v in SH.values():
        v.sort()
    SH_T[0] = time.time()


def load_markets():
    out = {}
    for k, d in cached(MARKET_SIZE):
        if u64(d, 0) != DISC_MARKET or (ONLY and k not in ONLY):
            continue
        m = Mkt()
        m.k = k
        m.mint, m.vault, m.ins, m.oracle = pk(d, M_MINT), pk(d, M_VAULT), pk(d, M_INS), pk(d, M_ORACLE)
        m.imr, m.mmr, m.opx, m.oslot, m.ots = (
            u64(d, M_IMR),
            u64(d, M_MMR),
            u64(d, M_OPX),
            u64(d, M_OSLOT),
            i64(d, M_OTS),
        )
        m.band = (
            min(BAND_MAX_BPS, u64(d, M_OCONF) * 10000 // m.opx) if m.opx else 0
        )  # same band the program adds to MM
        m.stale_slots, m.max_age = u64(d, M_STALE_SLOTS), u64(d, M_MAX_AGE)
        m.paused, m.oracle2, m.rank, m.markpx = (
            u64(d, M_PAUSED),
            pk(d, M_ORACLE2),
            pk(d, M_RANK),
            u64(d, M_MARK),
        )
        m.mark = m.markpx or m.opx
        m.shards = [s for _, s in SH.get(k, [])]
        z = str(Pubkey.default())
        m.fb = [x if x != z else None for x in (pk(d, 832), pk(d, 864))]  # [takes sells, takes buys]
        out[k] = m
    return out


def load_users():
    us = []
    for k, d in cached(USER_SIZE):
        if u64(d, 0) != DISC_USER:
            continue
        u = {
            "k": k,
            "auth": pk(d, U_AUTH),
            "cash": i64(d, U_CASH),
            "home": pk(d, U_HOME),
            "pos": [],
            "trig": [],
        }
        for i in range(N_POS):
            o = U_POS + i * POS_SZ
            if d[o : o + 32] == bytes(32):
                continue
            u["pos"].append(
                {
                    "m": pk(d, o),
                    "base": i64(d, o + 32),
                    "bid": u64(d, o + 48),
                    "ask": u64(d, o + 56),
                    "n": u64(d, o + 64),
                    "iso": i64(d, o + 80),
                    "flags": u64(d, o + 88),
                }
            )
        for i in range(4):
            o = U_TRIG + i * TRIG_SZ
            kind = u64(d, o + 32)
            if kind == 0:
                continue
            u["trig"].append(
                {
                    "slot": i,
                    "m": pk(d, o),
                    "kind": kind,
                    "side": u64(d, o + 40),
                    "tpx": u64(d, o + 48),
                    "qty": u64(d, o + 64),
                    "tip": u64(d, o + 72),
                    "interval": u64(d, o + 80),
                    "next": u64(d, o + 88),
                    "left": u64(d, o + 96),
                }
            )
        us.append(u)
    return us


def bps_up(x, b):
    return (x * b + 9999) // 10000  # x >= 0 here


def health(u, mk, pos):
    """(equity, maint) governing `pos`, same as program phealth (funding settlement ignored; simulation is the judge)."""

    def term(p, m):
        return p["base"] * m.mark, bps_up(abs(p["base"]) * m.mark, m.mmr + getattr(m, "band", 0))

    if pos["flags"] & POS_ISO:
        m = mk[pos["m"]]
        e, mm = term(pos, m)
        return pos["iso"] + e, mm
    eq, mm = u["cash"], 0
    for p in u["pos"]:
        if p["flags"] & POS_ISO:
            continue
        if p["m"] not in mk:
            return None
        e, r = term(p, mk[p["m"]])
        eq += e
        mm += r
    return eq, mm


def stale(m, slot, now):
    return m.opx == 0 or slot > m.oslot + m.stale_slots or now - m.ots > m.max_age


# ---------- instructions ----------
OSET_CACHE = {}  # oracle key -> (time, [member keys]); an OracleSet primary needs every member passed


def oset_members(k):
    t, mem = OSET_CACHE.get(k, (0, None))
    if mem is not None and time.time() - t < 60:
        return mem
    mem = []
    try:
        d = acct(k)
        if d and d[:8] == b"PERPOSET":
            mem = [pk(d, 16 + 32 * i) for i in range(min(d[8], 8))]
        elif d is None and OSET_CACHE.get(k, (0, None))[1]:
            mem = OSET_CACHE[k][1]  # read gap: keep the known members
    except Exception:
        mem = OSET_CACHE.get(k, (0, []))[1] or []
    OSET_CACHE[k] = (time.time(), mem)
    return mem


def ix_update_oracle(m):
    accs = (
        [W(m.k), R(m.oracle)]
        + [R(x) for x in oset_members(m.oracle)]
        + ([R(m.oracle2)] if m.oracle2 != str(Pubkey.default()) else [])
        + [R(s) for s in m.shards]
    )
    return Instruction(PID, bytes([4]), accs)


def other_markets(u, m):
    return [R(p["m"]) for p in u["pos"] if p["m"] != m.k]


def ix_liq_book(u, m):
    return Instruction(
        PID,
        bytes([34]) + struct.pack("<Q", 2**64 - 1),
        [W(u["k"]), R(m.k), W(m.ins)] + [W(s) for s in m.shards] + other_markets(u, m),
    )


def ix_liq_cancel(u, mm):
    """IX 77: claim + cancel the account's orders in market mm (allowed only while it is below maintenance there). The program
    judges the whole cross account, so every shard of each market where it has orders is passed (its fills all claimed).
    """
    others = [
        p["m"]
        for p in u["pos"]
        if p["m"] != mm.k and (p.get("n") or p.get("bid") or p.get("ask")) and p["m"] in MK[0]
    ]
    extra = [W(s) for om in others for s in MK[0][om].shards]
    return Instruction(
        PID, bytes([77]), [W(u["k"]), R(mm.k)] + [W(s) for s in mm.shards] + other_markets(u, mm) + extra
    )


def clear_other_orders(u, m):
    """A liquidation / ADL judges the account only with no resting orders on its judged positions; the liquidated market's own
    are cancelled inside the liquidation, the others here first (one small transaction per market)."""
    iso = next((p for p in u["pos"] if p["m"] == m.k), {}).get("flags", 0) & POS_ISO
    for p in u["pos"]:
        if p["m"] == m.k or not (p.get("n") or p.get("bid") or p.get("ask")):
            continue
        if iso or p["flags"] & POS_ISO:
            continue
        mm = MK[0].get(p["m"])
        if mm is None:
            log("liq_cancel: market not tracked", p["m"][:8], "(CRANK_ONLY_MARKETS?)")
            continue
        attempt(
            f"liq_cancel {u['k'][:6]} @{mm.k[:6]}",
            ("lc", u["k"], mm.k),
            [ix_update_oracle(mm)] + settle_ixs(u, MK[0]) + [ix_liq_cancel(u, mm)],
            essential=True,
        )


def ix_adl(u, m, cands):
    """ADL claims and cancels the target's orders in this market's shards (passed after the candidates). Every market each
    candidate holds is passed too: a candidate the program can't re-score keeps its rank, and if it is the top one ADL refuses.
    """
    by = {x["k"]: x for x in RAWU[0]}
    held = {p["m"] for c in cands for p in by.get(c, {}).get("pos", [])} | {p["m"] for p in u["pos"]}
    extra = [R(x) for x in sorted(held - {m.k})]
    has_orders = any(p["m"] == m.k and (p.get("n") or p.get("bid") or p.get("ask")) for p in u["pos"])
    return Instruction(
        PID,
        bytes([6]),
        [W(u["k"]), W(m.k), W(m.ins), W(m.rank)]
        + [W(c) for c in cands]
        + extra
        + ([W(s) for s in m.shards] if has_orders else []),
    )


def ix_exec(ku, u, m, slot, side=None):
    """Trigger execution. On a market with a FastBook the trigger fills against maker quotes too: pass the book for the side
    it trades (a buy hits asks: book side 0 or 2; a sell hits bids: 0 or 1) and that book's slabs."""
    fast = []
    if side is not None:
        fk = (
            m.fb[1] if side == 0 else m.fb[0]
        )  # a buy hits makers' asks (book [1]), a sell their bids (book [0])
        if fk and fk in FSLABS:
            fast = [W(fk)] + [R(x) for x in FSLABS[fk]]
    return Instruction(
        PID,
        bytes([21, slot]),
        [AccountMeta(kp.pubkey(), True, True), W(ku), W(u["k"]), R(m.k)]
        + fast
        + [W(s) for s in m.shards]
        + other_markets(u, m),
    )


def keeper_user(m):
    """keeper's own user account bound to this market's vault (exec_trigger tips land here). Created lazily, deposit 0."""
    if m.vault in st["kusers"]:
        return st["kusers"][m.vault]
    if not budget_ok():
        return None
    tok = st["ktoken"].get(m.mint)
    if not tok:
        t = Keypair()
        rent = rpc("getMinimumBalanceForRentExemption", [165])["result"]
        ixs = [
            create_account(
                CreateAccountParams(
                    from_pubkey=kp.pubkey(), to_pubkey=t.pubkey(), lamports=rent, space=165, owner=TOKEN
                )
            ),
            Instruction(TOKEN, bytes([18]) + bytes(kp.pubkey()), [W(t.pubkey()), R(m.mint)]),
        ]
        ok, _, _ = send(f"keeper token acct {m.mint[:6]}", build(ixs, [t], 50_000))
        if not ok:
            return None
        tok = st["ktoken"][m.mint] = str(t.pubkey())
        save()
    u = Keypair()
    rent = rpc("getMinimumBalanceForRentExemption", [USER_SIZE])["result"]
    ixs = [
        create_account(
            CreateAccountParams(
                from_pubkey=kp.pubkey(), to_pubkey=u.pubkey(), lamports=rent, space=USER_SIZE, owner=PID
            )
        ),
        Instruction(PID, bytes([12]), [AccountMeta(kp.pubkey(), True, True), W(u.pubkey())]),
        Instruction(
            PID,
            bytes([13]) + struct.pack("<Q", 0),
            [AccountMeta(kp.pubkey(), True, True), W(u.pubkey()), R(m.k), W(m.vault), W(tok), R(TOKEN)],
        ),
    ]
    ok, _, _ = send(f"keeper user for {m.k[:6]}", build(ixs, [u], 60_000))
    if not ok:
        return None
    st["kusers"][m.vault] = str(u.pubkey())
    save()
    return st["kusers"][m.vault]


# ---------- idempotence ----------
INFLIGHT = {}  # key -> until (s): never resend the same action while the last one may still land


def busy(key):
    return INFLIGHT.get(key, 0) > time.time()


def hold(key, s):
    INFLIGHT[key] = time.time() + s


BACK = (
    {}
)  # key -> seconds: repeated simulation failures back off (5 s .. 5 min), so a spammer can't eat the loop


def attempt(label, key, ixs, signers=(), cu=None, essential=False, wait=True, price=None):
    if cu is None:
        cu = 1_400_000 if essential else 400_000
    """simulate -> send. Returns ('ok'|'skip'|err name, units). Essential = liquidation / ADL (no fee budget, short backoff).
    When the leading update_oracle is what fails (members disagree for a moment), the action is retried on the stored price,
    which the program still accepts while it is within the staleness window."""
    if busy(key):
        return "busy", None
    if not budget_ok(essential):
        return "budget", None
    try:
        raw = build(ixs, signers, cu, price)
    except ValueError as e:
        log(label, "SKIP", e)
        hold(key, 60)
        STATS["too_large"] += 1
        return "too_large", None
    err, units, logs = simulate(raw)
    if err is not None and ixs and ixs[0].data[:1] == bytes([4]) and custom_err(err)[0] == 2 and len(ixs) > 1:
        STATS["oracle_update_refused"] += 1
        ixs = ixs[1:]
        try:
            raw = build(ixs, signers, cu, price)
        except ValueError:
            return "too_large", None
        err, units, logs = simulate(raw)
    if (
        err is None and units and units * 1.3 + 20_000 < cu
    ):  # pay for what the simulation used, not the ceiling
        try:
            raw = build(ixs, signers, int(units * 1.3) + 20_000, price)
        except ValueError:
            pass
    if err is not None:
        idx, c = custom_err(err)
        name = E_NAMES.get(c, str(err))
        STATS[f"sim_{name}"] += 1
        if c == 19:
            SH_T[0] = 0  # MissingShards: the shard list is out of date, reload it now
        b = min(300.0, BACK.get(key, 2.5 if essential else 5.0) * 2)
        BACK[key] = b
        hold(key, min(b, 10.0) if essential else b)
        return name, units
    BACK.pop(key, None)
    hold(
        key, 45
    )  # covers send->confirm; a racing keeper / re-scan can't double-execute (program also one-shots)
    if not wait:
        ok = send_async(label, raw)
        STATS["sent_async" if ok else "sent_fail"] += 1
        return ("ok" if ok else "fail send"), units
    ok, e, sig = send(label, raw)
    STATS["sent_ok" if ok else "sent_fail"] += 1
    if ok:
        INFLIGHT.pop(key, None)
    return ("ok" if ok else f"fail {e}"), units


RANK_N = 8


def rank_top(m, side, k=RANK_N):
    """The program's own ADL queue for `side` (0 = longs, 1 = shorts): its top entries must be passed (the program refuses to
    skip one it couldn't re-score), stale ones included (passing them re-scores / evicts them)."""
    d = acct(m.rank) if m.rank != str(Pubkey.default()) else None
    if not d:
        return []
    n = min(u64(d, 40 + 8 * side), RANK_N)
    return [pk(d, 56 + (side * RANK_N + i) * 40) for i in range(min(n, k))]


def adl_candidates(users, m, target_base):
    want_long = target_base < 0  # counterparties hold the opposite side
    c = []
    for u in users:
        for p in u["pos"]:
            if p["m"] == m.k and p["base"] != 0 and (p["base"] > 0) == want_long:
                pnl_lev = (
                    abs(p["base"]) * m.mark
                )  # rough: bigger, more profitable first; program re-scores all passed
                c.append((pnl_lev, u["k"]))
    # every ranked entry first (stale ones get evicted by the program, so the top that remains is always among them), then the
    # largest positions; bounded by the transaction's account budget (markets of all candidates are passed too)
    top = rank_top(m, 0 if want_long else 1)
    by = {x["k"]: x for x in RAWU[0]}
    out, mk_seen, budget = [], {m.k}, 40
    for k in dict.fromkeys(top + [k for _, k in sorted(c, reverse=True)]):
        mks = {p["m"] for p in by.get(k, {}).get("pos", [])} - mk_seen
        if len(out) >= 8 or 1 + len(mks) > budget:
            if k in top:
                continue
            break
        out.append(k)
        mk_seen |= mks
        budget -= 1 + len(mks)
    return out


VAULT = os.environ.get("VAULT")
VAULT_SUB = os.environ.get("VAULT_SUB")
LINKS = {}
VLINK_SIZE, FAST_SIZE, DISC_VLINK, DISC_FAST = 80, 2192, 0x50455250564C4B01, 0x5045525046415301
STREAM_SIZES = [MARKET_SIZE, USER_SIZE, FAST_SIZE]


def load_links():
    if not VAULT or LINKS:
        return
    for k, d in gpa(VLINK_SIZE):
        if u64(d, 0) == DISC_VLINK and pk(d, 8) == VAULT:
            LINKS[pk(d, 40)] = k


def vault_subs():
    """Every active sub-account of the vault (the takeover judges its cap on the live NAV: all of them, with their markets)."""
    d = acct(VAULT)
    if not d:
        return []
    active, n = u64(d, 152), min(u64(d, 160), 32)
    return [pk(d, 168 + 32 * i) for i in range(n) if active >> i & 1]


def ix_takeover(u, m):
    by = {x["k"]: x for x in RAWU[0]}
    subs = [s for s in vault_subs() if s != VAULT_SUB]
    held = {p["m"] for k in [VAULT_SUB] + subs for p in by.get(k, {}).get("pos", [])}
    extra = sorted(held - {p["m"] for p in u["pos"]} - {m.k})
    return Instruction(
        PID,
        bytes([55]) + struct.pack("<Q", 2**64 - 1),
        [W(VAULT), W(VAULT_SUB), W(u["k"]), R(m.k), W(m.ins), R(LINKS[m.k])]
        + [W(s) for s in m.shards]
        + other_markets(u, m)
        + [W(x) for x in subs]
        + [R(x) for x in extra],
    )


def try_vault(u, m):
    """Loss order: the vault steps in before ADL. Only when it is configured and linked to this market."""
    load_links()
    if not VAULT or m.k not in LINKS:
        return False
    r, _ = attempt(
        f"vault takeover {u['k'][:6]} @{m.k[:6]}",
        ("vault", u["k"], m.k),
        [ix_update_oracle(m)] + settle_ixs(u, MK[0]) + [ix_takeover(u, m)],
        essential=True,
    )
    if r != "ok":
        log("vault takeover", u["k"][:6], "->", r)
    return r == "ok"


FAST = {}
SETTLE_AT = {}
MK = [{}]
FSLABS = {}
RAWU = [[]]  # FastBook key -> its makers' slabs


def ix_settle(uk, fk, mkt, u, mk):
    om = other_markets(u, mk[mkt]) if u else []
    return Instruction(PID, bytes([65]), [W(uk), R(mkt), W(fk)] + om)


DUE = []  # settles found by load_fast, sent after the liquidation pass


def load_fast(mk):
    """Read the registered FastBooks (only those: Market.fast_book) and every maker's unsettled fills."""
    FAST.clear()
    FSLABS.clear()
    DUE.clear()
    reg = {fk: m.k for m in mk.values() for fk in m.fb if fk}
    for k, d in cached(FAST_SIZE):
        if u64(d, 0) != DISC_FAST or k not in reg or pk(d, 8) != reg[k]:
            continue
        mkt = reg[k]
        n = min(u64(d, 48), 16)
        FSLABS[k] = [pk(d, 80 + i * 112) for i in range(n)]
        for i in range(n):
            o = 80 + i * 112
            uk, mg, base, q, tgt = (
                pk(d, o + 32),
                i64(d, o + 64),
                i64(d, o + 80),
                i64(d, o + 88),
                i64(d, o + 104),
            )
            FAST.setdefault(uk, []).append((k, mkt, base, q, mg))
            drift = tgt > 0 and mg != tgt and time.time() - SETTLE_AT.get((k, i), 0) > 30
            if base != 0 or q != 0 or drift:
                DUE.append((k, i, mkt, uk, base, q))


def settle_makers(mk, users):
    """Move maker fills into their User (keeps budgets refilled and exposure visible to liquidation). Routine: budgeted,
    base priority fee, fire-and-forget. Auto-mode makers whose margin is off target are settled at most every 30 s.
    """
    by = {u["k"]: u for u in users}
    for k, i, mkt, uk, base, q in DUE:
        SETTLE_AT[(k, i)] = time.time()
        attempt(
            f"settle maker {uk[:6]}",
            ("settle", k, i, base, q),
            [ix_settle(uk, k, mkt, by.get(uk), mk)],
            cu=80_000,
            wait=False,
            price=CU_PRICE,
        )


def with_pending(u):
    """The account as liquidation will see it once its maker fills are settled in the same transaction
    (fills in, quote in cash, locked margin back if it is short)."""
    ent = FAST.get(u["k"])
    if not ent:
        return u
    v = dict(u, pos=[dict(p) for p in u["pos"]])
    for _, mkt, base, q, mg in ent:
        v["cash"] += q + mg
        p = next((p for p in v["pos"] if p["m"] == mkt), None)
        if p is None:
            v["pos"].append({"m": mkt, "base": base, "bid": 0, "ask": 0, "iso": 0, "flags": 0})
        else:
            p["base"] += base
    return v


def settle_ixs(u, mk):
    """Before liquidating a maker: settle every book it quotes on that holds fills or locked margin (margin comes back first,
    so insurance / ADL don't cover what the maker still has)."""
    return [
        ix_settle(u["k"], fk, mkt, u, mk)
        for fk, mkt, base, q, mg in FAST.get(u["k"], ())
        if base != 0 or q != 0 or mg > 0
    ]


def ix_liq_fast(u, m, sell=True):
    """A long is liquidated by selling into makers' bids (book side 0 or 1), a short by buying their asks (0 or 2). Every approved
    maker of the market's registered book is passed (the program requires all); one call sweeps at most 24 levels, so the loop
    in do_liq repeats until the account is healthy."""
    fk = m.fb[0] if sell else m.fb[1]
    slabs = FSLABS.get(fk, [])
    # the market's shards follow (claimed first; with shards in the market, an empty-book proof needs every opposite one)
    return Instruction(
        PID,
        bytes([70, len(slabs)]) + struct.pack("<Q", 2**64 - 1),
        [W(u["k"]), R(m.k), W(m.ins), W(fk)]
        + [R(s) for s in slabs]
        + other_markets(u, m)
        + [W(s) for s in m.shards],
    )


def do_liq(u, p, m, users):
    key = ("liq", u["k"], m.k)
    use_fast = False
    clear_other_orders(u, m)
    for _ in range(
        int(os.environ.get("CRANK_LIQ_ROUNDS", "16"))
    ):  # one bounded chunk per tx, repeat while still below maintenance
        side_book = m.fb[0] if p["base"] > 0 else m.fb[1]
        fast = bool(side_book) and side_book in FSLABS
        if not fast and not m.shards:
            log("no book to liquidate into", u["k"][:6], m.k[:6])
            return
        name, ix = (
            ("liquidate_fast", ix_liq_fast(u, m, p["base"] > 0))
            if fast
            else ("liquidate_book", ix_liq_book(u, m))
        )
        ku = keeper_user(
            m
        )  # our User on this vault: the program pays it LIQ_KEEPER_SHARE_BPS of the liquidation fee
        if ku:
            ix = Instruction(ix.program_id, bytes(ix.data), list(ix.accounts) + [W(ku)])
        ixs = [ix_update_oracle(m)] + settle_ixs(u, MK[0]) + [ix]
        # No liquidity in the band: the program only opens the ADL window (event 5, "BQ=="). Then send liquidation + ADL in
        # one transaction, so the account is closed in one confirmation instead of two.
        try:
            e0, _, lg = simulate(build(ixs))
            if e0 is None and any("Program data: BQ==" in l for l in lg):
                cands = adl_candidates(users, m, p["base"])
                if cands:
                    ixs = ixs + [ix_adl(u, m, cands)]
                    name += "+ADL"
        except ValueError:
            pass
        r, units = attempt(f"{name} {u['k'][:6]} @{m.k[:6]} base={p['base']}", key, ixs, essential=True)
        if r == "too_large" and name.endswith(
            "+ADL"
        ):  # liquidation and ADL don't fit together: liquidation alone first
            r, units = attempt(
                f"{name[:-4]} {u['k'][:6]} @{m.k[:6]} base={p['base']}",
                key + ("solo",),
                ixs[:-1],
                essential=True,
            )
        if r == "NoFill" and not fast and bool(side_book) and side_book in FSLABS:
            use_fast = True
            continue  # book empty in band: try maker quotes
        if r == "ok":
            d = acct(u["k"])
            nb = None
            for i in range(N_POS):
                o = U_POS + i * POS_SZ
                if pk(d, o) == m.k:
                    nb, fl = i64(d, o + 32), u64(d, o + 88)
            if nb is None or nb == 0:
                return
            if nb == p["base"] and fl & POS_ADL_ELIG:  # book empty in the widest band -> ADL window opened
                cands = adl_candidates(users, m, p["base"])
                if try_vault(u, m):
                    return
                if cands:
                    r2, _ = attempt(
                        f"ADL(no book) {u['k'][:6]} @{m.k[:6]}",
                        ("adl", u["k"], m.k),
                        [ix_update_oracle(m)] + settle_ixs(u, MK[0]) + [ix_adl(u, m, cands)],
                        essential=True,
                    )
                    if r2 not in ("ok", "busy"):
                        log("ADL(no book)", u["k"][:6], "->", r2)
                return
            p = dict(p, base=nb)
            continue
        if r in ("UseAdl", "NoFill") or (r == "NotLiquidatable" and p["flags"] & POS_ADL_ELIG):
            if try_vault(u, m):
                return
            cands = adl_candidates(users, m, p["base"])
            if not cands:
                log("ADL needed but no counterparty", u["k"][:6])
                return
            # NoFill with every shard passed marks the position ADL-eligible in the same (successful) tx -> handled by "ok"; here: UseAdl
            r2, _ = attempt(
                f"ADL {u['k'][:6]} @{m.k[:6]}",
                ("adl", u["k"], m.k),
                [ix_update_oracle(m)] + settle_ixs(u, MK[0]) + [ix_adl(u, m, cands)],
                essential=True,
            )
            if r2 != "ok":
                log("ADL", u["k"][:6], "->", r2)
                return
            continue
        if r not in ("busy",):
            log("liq", u["k"][:6], "->", r)
        return


def tick():
    load_shards()
    refresh_raw()
    mk = load_markets()
    users = load_users()
    MK[0] = mk
    load_fast(mk)
    raw_users = users
    RAWU[0] = users
    users = [with_pending(u) for u in users]
    # the slot of the update that woke us is the slot we are reacting to; an RPC round trip here only delays the reaction
    slot = (
        WS_SLOT[0]
        if time.time() - WS_SLOT[1] < 2.0
        else rpc("getSlot", [{"commitment": "confirmed"}])["result"]
    )
    now = int(time.time())
    n_liq = n_trig = 0

    def one_user(u):
        nonlocal n_liq
        # an account under water in several markets loses the position holding the most maintenance first
        for p in sorted(
            u["pos"],
            key=lambda p: -(abs(p["base"]) * mk[p["m"]].mark * mk[p["m"]].mmr) if p["m"] in mk else 0,
        ):
            m = mk.get(p["m"])
            if not m or p["base"] == 0 or m.mark == 0:
                continue
            h = health(u, mk, p)
            elig = p["flags"] & POS_ADL_ELIG and slot <= (p["flags"] >> 8) + ADL_WINDOW
            # the view here ignores unsettled funding and unclaimed resting fills: accounts within 2% of maintenance are
            # simulated as well, the program decides (NotLiquidatable just backs off)
            if h and (h[0] < h[1] + h[1] // 50 or elig):
                n_liq += 1
                if h[0] < h[1] or elig:
                    log(
                        f"candidate {u['k'][:6]} @{m.k[:6]} eq={h[0]} mm={h[1]} base={p['base']} elig={bool(elig)}"
                    )

                if elig:
                    clear_other_orders(u, m)
                    cands = adl_candidates(users, m, p["base"])
                    if try_vault(u, m):
                        continue
                    if cands:
                        r, _ = attempt(
                            f"ADL(eligible) {u['k'][:6]}",
                            ("adl", u["k"], m.k),
                            [ix_update_oracle(m)] + settle_ixs(u, MK[0]) + [ix_adl(u, m, cands)],
                            essential=True,
                        )
                        if r not in ("ok", "busy"):
                            log("ADL(eligible)", u["k"][:6], "->", r)
                    else:
                        log("ADL window open but no counterparty", u["k"][:6])
                else:
                    do_liq(u, p, m, users)

    for u in users:  # one account's failure never stops the scan of the others
        try:
            one_user(u)
        except Exception as e:
            STATS["user_err"] += 1
            log("user", u["k"][:6], "err", str(e)[:160])
    settle_makers(mk, raw_users)
    for u in users:
        for t in u["trig"]:
            m = mk.get(t["m"])
            if not m or u["home"] != m.vault:
                continue
            k8, bid = t["kind"] & 0xFF, t["side"] == 0

            def thr(px):
                return (
                    (px <= t["tpx"] if bid else px >= t["tpx"])
                    if k8 == 1
                    else (px >= t["tpx"] if bid else px <= t["tpx"]) if k8 == 2 else False
                )

            if k8 == 3:
                fire = slot >= t["next"]
            elif t["kind"] & 256:
                fire = thr(m.mark) and (not t["kind"] & 512 or thr(m.opx))
            else:
                fire = thr(m.opx)
            if not fire:
                continue
            n_trig += 1
            ku = keeper_user(m)
            if not ku:
                continue
            name = {1: "TP", 2: "SL", 3: "TWAP"}.get(k8, "?")
            key = ("trig", u["k"], t["slot"], t["next"] if k8 == 3 else t["tpx"])
            r, _ = attempt(
                f"{name} exec {u['k'][:6]} slot{t['slot']} @{m.k[:6]}",
                key,
                [ix_update_oracle(m), ix_exec(ku, u, m, t["slot"], t["side"])],
                wait=False,
            )
            if r not in ("ok", "busy", "NotTriggered"):
                log(name, u["k"][:6], "->", r)
            if r == "NotTriggered":
                hold(key, 10)
    return len(mk), len(users), n_liq, n_trig


def main():
    bal = rpc("getBalance", [ME])["result"]["value"]
    log(f"keeper {ME} balance {bal/1e9:.3f} SOL, rpc {URL}, {RPS} rps, budget {MAX_SOL_DAY} SOL/day")
    last = 0
    if os.environ.get("CRANK_STREAM", "1") == "1":
        threading.Thread(target=ws_loop, daemon=True).start()
    threading.Thread(target=confirm_bg, daemon=True).start()
    # the keeper's reward account per collateral vault exists before the first liquidation, so that one isn't delayed
    try:
        load_shards()
        refresh_raw(force=True)
        seen = set()
        for m in load_markets().values():
            if m.vault not in seen:
                seen.add(m.vault)
                keeper_user(m)
    except Exception as e:
        log("keeper account warmup", str(e)[:150])
    bal, bal_t = 0, 0.0
    while True:
        t0 = time.time()
        try:
            if (
                t0 - bal_t > 30
            ):  # the balance check is not on the reaction path: once per 30 s, not one RPC round trip per wake
                bal = rpc("getBalance", [ME])["result"]["value"]
                bal_t = t0
            if bal < MIN_BAL:
                log("ALERT balance below minimum, idle")
                time.sleep(60)
                bal_t = 0.0
                continue
            nm, nu, nl, nt = tick()
            if ALT_T[0] is None or not ALT_T[0].is_alive():
                ALT_T[0] = threading.Thread(target=alt_sync, daemon=True)
                ALT_T[0].start()
            if time.time() - last > 60:
                last = time.time()
                log(
                    f"scan markets={nm} users={nu} liq_cand={nl} trig_due={nt} spent24h={spent_24h():.5f} SOL stats={dict(STATS)}"
                )
                hp = os.path.join(os.path.dirname(STATE), "crank_health.json")
                open(hp + ".tmp", "w").write(
                    json.dumps(
                        {"t": time.time(), "markets": nm, "users": nu, "balance": bal / 1e9, "stats": STATS}
                    )
                )
                os.replace(hp + ".tmp", hp)
        except Exception as e:
            log("tick err", str(e)[:300])
            time.sleep(5)
        WAKE.wait(timeout=max(0.0, PERIOD - (time.time() - t0)))
        WAKE.clear()
        time.sleep(max(0.0, MIN_TICK - (time.time() - t0)))


if __name__ == "__main__":
    main()
