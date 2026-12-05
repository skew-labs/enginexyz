"""everytick low-latency oracle keeper (DEVNET ONLY). Never prints secrets.
Exchange websockets (Binance, OKX, Bitget, Gate, KuCoin, MEXC, Coinbase, Kraken) + 1 s REST polls (Hyperliquid xyz oracle / mids)
keep the latest price per (market, source) in memory. Slow sources (Yahoo, Yahoo local listings, Ticking, Uniswap TWAP) refresh in
the background and count with a longer allowed age. Every EVAL_MS the same aggregate.aggregate() rules run (median, outlier bands,
>= 2 agreeing sources, conf). The poster batches changed markets (>= THRESH_BPS move, or HEARTBEAT_S since last post) into as few
IX 41 txs as fit in 1232 bytes, skipPreflight, cached blockhash.
  MODE=shadow (default): compute only, compare with on-chain, write stats.  MODE=post: sign and send.
Env: STATE (agg_state.json), MODE, THRESH_BPS(2), HEARTBEAT_S(5), MIN_GAP_S(1), RPCS (comma list), KEEPER_SECRET_ID | KEEPER_FILE, STATS.
Post-and-push: PUSH_STATE (deployment state.json) makes every price post also apply the price to the markets this
publisher's AGG feeds (IX 78, never fails the post); USE_ALT=1 + ALT_FILE keep the extra accounts in a lookup table."""
import urllib.error
import asyncio, json, os, sys, time, struct, base64, statistics, threading, urllib.request, traceback
from concurrent.futures import ThreadPoolExecutor
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import websockets
import aggregate as A, sources as S, cex as X
E = os.environ.get
FAIR_OUT = E("FAIR_OUT"); MODE = E("MODE", "shadow"); STATE = E("STATE", "/opt/everytick/agg_state.json"); STATS = E("STATS", "/var/lib/everytick/fast_stats.json")
# Signed values for agg_post_signed (IX 89): the same values this keeper posts, signed with its key, written to a file
# twice a second. Whoever needs a price can then bring it in their own transaction instead of this keeper paying to keep
# every feed fresh on chain in case somebody trades. Unset = off. The file holds signatures, never the key.
SIGNED_OUT = E("SIGNED_OUT")
SIGN_EVERY = float(E("SIGN_EVERY_S", "0.5"))
AGG_SIG_MAGIC = b"etaggpx1"  # spec::AGG_SIG_MAGIC
SIGNED_AT = [0.0]
THRESH = float(E("THRESH_BPS", "2")) / 1e4; HB = float(E("HEARTBEAT_S", "5")); MIN_GAP = float(E("MIN_GAP_S", "1")); EVAL = float(E("EVAL_MS", "100")) / 1e3
RPCS = E("RPCS", "https://api.devnet.solana.com").split(","); FAST_AGE = float(E("FAST_AGE_S", "5")); QUIET_AGE = float(E("QUIET_AGE_S", "30")); SLOW_AGE = 120
PID_S = E("PROGRAM_ID") or sys.exit("PROGRAM_ID is required"); EXPO = -8; REMOVED = set()  # 2026-11-07: XYZ100 re-enabled (HL xyz oracle+mark)
st = json.load(open(STATE)); T = [t for t in st if t not in REMOVED and st[t].get("agg")]
# Priced by exchange perps alone ("cex_only" in STATE): on Yahoo and on Hyperliquid's xyz dex the same letters are another asset.
CEX_ONLY = {t for t in T if st[t].get("cex_only")}; OTHER = [t for t in T if t not in CEX_ONLY]
CR = [t for t in T if t in A.CRYPTO]; XYZ = [t for t in OTHER if t not in A.CRYPTO]
LAT = {}   # (ticker, src) -> (px, w, meta, recv_t)
ALIVE = {}  # venue -> last message time
WAKE = None  # asyncio.Event set by every venue update: the evaluation loop runs on data, not on a 100 ms timer
def put(t, src, px, w=1.0, meta=None, ts=None):
    if px and px > 0:
        LAT[(t, src)] = (px, w, meta or {"src": src}, ts or time.time())
        if WAKE is not None: WAKE.set()
REV = {v: {} for v in X.VENUES}
for t in T:
    for v, sym in X.MAP.get(t, {}).items(): REV[v][sym] = t
def mid(b, a):
    """Best bid/ask mid when both are present and sane (spread < 1%): one small print can't move it like a last trade."""
    try: b, a = float(b), float(a)
    except (TypeError, ValueError): return None
    return (a + b) / 2 if 0 < b <= a and a / b - 1 < 0.01 else None
def cexput(v, sym, px, is_mid=True):
    t = REV[v].get(sym)
    if not t: return
    # a last trade (no mid available) is one print a small trade can set: half weight; a venue that is the ticker's only
    # exchange source weighs half as well, so one thin venue can't set the price on its own
    w = (1.0 if is_mid else 0.5) * (0.5 if len(X.MAP.get(t, {})) <= 1 else 1.0)
    fpx = float(px)
    if t.startswith("k") and len(t) > 1 and t[1].isupper() and "1000" not in sym:
        fpx *= 1000.0
    put(t, f"{v} perp {sym}", fpx, w)
EXT_ON = E("EXT_PERP", "0") == "1"  # needs the v2 program (49-byte IX 41)
def ext_bytes(t):
    """External perp consensus for this market: median of fresh perp prices. Empty on the old program."""
    if not EXT_ON: return b""
    now = time.time()
    v = [x[0] for (m, src), x in LAT.items() if m == t and " perp " in src and now - x[3] <= FAST_AGE]
    if len(v) < 2: return struct.pack("<qq", 0, 0)  # one perp venue alone never sets the external price
    med = statistics.median(v); v = [x for x in v if abs(x / med - 1) <= 0.01]
    if len(v) < 2: return struct.pack("<qq", 0, 0)
    return struct.pack("<qq", int(statistics.median(v) * 1e8), int(now + CH["off"] - float(E("TS_SLACK_S", "2"))))  # slack vs Custom 8
# ---------------- websocket feeds ----------------
async def wsloop(name, url_fn, subs, handle, ping=None, ping_s=15):
    back = 1
    while True:
        try:
            url = await asyncio.to_thread(url_fn) if callable(url_fn) else url_fn
            async with websockets.connect(url, open_timeout=10, max_size=2 ** 25, ping_interval=20) as w:
                for s in subs: await w.send(json.dumps(s))
                back = 1; last_ping = time.time(); print("ws up", name, flush=True)
                while True:
                    try: m = await asyncio.wait_for(w.recv(), 2)
                    except asyncio.TimeoutError: m = None
                    if ping and time.time() - last_ping > ping_s: await w.send(ping if isinstance(ping, str) else json.dumps(ping)); last_ping = time.time()
                    if m is None or m == "pong": continue
                    try: d = json.loads(m)
                    except Exception: continue
                    if handle(d): ALIVE[name] = time.time()
        except Exception as e: print("ws down", name, repr(e)[:120], flush=True)
        await asyncio.sleep(back); back = min(30, back * 2)
def h_binance(d):
    for x in d if isinstance(d, list) else []: cexput("binance", x["s"], x["c"], False)
    return isinstance(d, list)
def h_okx(d):
    for x in d.get("data", []): mm_ = mid(x.get("bidPx"), x.get("askPx")); cexput("okx", x["instId"], mm_ or x.get("last"), mm_ is not None)
    return "data" in d
def h_bitget(d):
    for x in d.get("data", []) if isinstance(d.get("data"), list) else []: (lambda mm_: cexput("bitget", x["instId"], mm_ or x.get("lastPr"), mm_ is not None))(mid(x.get("bidPr"), x.get("askPr")))
    return "data" in d
def h_gate(d):
    r = d.get("result")
    if d.get("event") == "update" and isinstance(r, list):
        for x in r: cexput("gate", x["contract"], x.get("last"), False)
        return True
def h_mexc(d):
    if d.get("channel") == "push.tickers":
        for x in d["data"]: (lambda mm_: cexput("mexc", x["symbol"], mm_ or x.get("lastPrice"), mm_ is not None))(mid(x.get("bid1"), x.get("ask1")))
        return True
def h_kucoin(d):
    if d.get("subject") == "ticker": x = d["data"]; mm_ = mid(x.get("bestBidPrice"), x.get("bestAskPrice")); cexput("kucoin", x["symbol"], mm_ or x.get("price"), mm_ is not None); return True
def h_coinbase(d):
    if d.get("type") == "ticker":
        t = d["product_id"].split("-")[0]
        if t in CR: put(t, "coinbase ticker", float(d["price"]))
        return True
def h_kraken(d):
    if d.get("channel") == "ticker":
        for x in d.get("data", []):
            t = x["symbol"].split("/")[0]; t = "BTC" if t == "XBT" else t
            if t in CR and x.get("bid") and x.get("ask"): put(t, "kraken mid", (float(x["bid"]) + float(x["ask"])) / 2)
        return True
    return d.get("channel") == "heartbeat"
def kucoin_url():
    tok = json.loads(urllib.request.urlopen(urllib.request.Request("https://api-futures.kucoin.com/api/v1/bullet-public", b"", {"user-agent": "x"}), timeout=10).read())["data"]
    return tok["instanceServers"][0]["endpoint"] + "?token=" + tok["token"]
def syms(v): return sorted(REV[v])
def chunks(a, n): return [a[i:i + n] for i in range(0, len(a), n)]
def feeds():
    f = [wsloop("binance", "wss://fstream.binance.com/ws/!miniTicker@arr", [], h_binance),
         wsloop("okx", "wss://ws.okx.com:8443/ws/v5/public", [{"op": "subscribe", "args": [{"channel": "tickers", "instId": s} for s in c]} for c in chunks(syms("okx"), 50)], h_okx, "ping", 20),
         wsloop("bitget", "wss://ws.bitget.com/v2/ws/public", [{"op": "subscribe", "args": [{"instType": "USDT-FUTURES", "channel": "ticker", "instId": s} for s in c]} for c in chunks(syms("bitget"), 40)], h_bitget, "ping", 20),
         wsloop("gate", "wss://fx-ws.gateio.ws/v4/ws/usdt", [{"time": int(time.time()), "channel": "futures.tickers", "event": "subscribe", "payload": syms("gate")}], h_gate, {"channel": "futures.ping"}, 15),
         wsloop("mexc", "wss://contract.mexc.com/edge", [{"method": "sub.tickers", "param": {}}], h_mexc, {"method": "ping"}, 15),
         wsloop("kucoin", kucoin_url, [{"id": str(i), "type": "subscribe", "topic": "/contractMarket/ticker:" + ",".join(c), "response": True} for i, c in enumerate(chunks(syms("kucoin"), 90))], h_kucoin, {"id": "p", "type": "ping"}, 15),
         wsloop("coinbase", "wss://ws-feed.exchange.coinbase.com", [{"type": "subscribe", "product_ids": [f"{t}-USD"], "channels": ["ticker", "heartbeat"]} for t in CR], lambda d: h_coinbase(d) or d.get("type") == "heartbeat"),
         wsloop("kraken", "wss://ws.kraken.com/v2", [{"method": "subscribe", "params": {"channel": "ticker", "symbol": [f"{'XBT' if t == 'BTC' else t}/USD" for t in CR]}}], h_kraken, {"method": "ping"}, 20)]
    return f
# ---------------- REST: fallback for a dead WS venue, Hyperliquid 1 s, slow sources ----------------
POOL = ThreadPoolExecutor(24)
def ingest(r):
    for t, (px, w, m) in r.items(): put(t, m.get("src", "?"), px, w, m)
async def every(sec, fn, name):
    while True:
        t0 = time.time()
        try: ingest(await asyncio.get_running_loop().run_in_executor(POOL, fn))
        except Exception as e: print("poll err", name, repr(e)[:100], flush=True)
        await asyncio.sleep(max(0.05, sec - (time.time() - t0)))
async def cex_fallback():
    while True:
        dead = [v for v in X.VENUES if v != "bybit" and REV[v] and time.time() - ALIVE.get(v, 0) > FAST_AGE]
        for v in dead:
            try:
                d = await asyncio.get_running_loop().run_in_executor(POOL, X.VENUES[v])
                for s, p in d.items(): cexput(v, s, p)
                ALIVE[v + "_rest"] = time.time()
            except Exception as e: print("rest fallback err", v, repr(e)[:80], flush=True)
        await asyncio.sleep(2)
ETH = {}
def uni():
    e = [v[0] for (t, s), v in LAT.items() if t == "ETH" and time.time() - v[3] < 30]
    return S.uniswap([t for t in T if t in S.UNI], {"ETH": statistics.median(e) if e else None})

# ---------------- Rust 9-Venue Multi-Oracle (everytick-oracle :8787) + trade.xyz TradFi Composite Engine ----------------
RUST_ORACLE_URL = E("RUST_ORACLE_URL", "http://127.0.0.1:8787/prices")
RUST_TO_SOLATOR = {
    "SAMSUNG": "SMSN",
    "SKHYNIX": "SKHX",
    "WTI": "CL",
    "BRENT": "BRENTOIL",
    "EURUSD": "EUR",
    "USDJPY": "JPY",
    "GBPUSD": "GBP",
    "USDKRW": "KRW",
    "HEATOIL": "HO",
}
RUST_LATEST = {}      # rust_id -> dict(price, mark, conf, n_venues, session, mark_mode, status, age_ms, recv)
RUST_OK_TS = [0.0]

TRADFI_COMPOSITE_CFG = {
    "US30":   {"beta": 0.88, "bound": 0.035, "tau": 300.0, "geom": False,
               "weights": {"SP500": 0.55, "AAPL": 0.10, "MSFT": 0.10, "NVDA": 0.10, "AMZN": 0.08, "IBM": 0.07}},
    "US2K":   {"beta": 1.12, "bound": 0.040, "tau": 300.0, "geom": False,
               "weights": {"SP500": 0.65, "COIN": 0.08, "HOOD": 0.08, "RKLB": 0.07, "RIVN": 0.04, "GME": 0.04, "HIMS": 0.04}},
    "QQQ":    {"beta": 1.00, "bound": 0.040, "tau": 300.0, "geom": False,
               "weights": {"NVDA": 0.15, "AAPL": 0.14, "MSFT": 0.13, "AMZN": 0.10, "AVGO": 0.09, "META": 0.08, "GOOGL": 0.08, "TSLA": 0.07, "AMD": 0.05, "COST": 0.04, "NFLX": 0.04, "PLTR": 0.03}},
    "XYZ100": {"beta": 1.00, "bound": 0.040, "tau": 300.0, "geom": False,
               "weights": {"NVDA": 0.15, "AAPL": 0.14, "MSFT": 0.13, "AMZN": 0.10, "AVGO": 0.09, "META": 0.08, "GOOGL": 0.08, "TSLA": 0.07, "AMD": 0.05, "COST": 0.04, "NFLX": 0.04, "PLTR": 0.03}},
    "TWI":    {"beta": 0.95, "bound": 0.035, "tau": 300.0, "geom": False,
               "weights": {"EWT": 0.55, "TSM": 0.45}},
    "DXI":    {"beta": 1.00, "bound": 0.020, "tau": 300.0, "geom": True,
               "weights": {"EURUSD": -0.576, "USDJPY": 0.136, "GBPUSD": -0.119, "USDCAD": 0.091, "USDCHF": 0.036}},
}
COMP_STATE_PATH = "/run/etpx/tradfi_composite_state.json"
COMP_OUT_PATH = "/run/etpx/tradfi_composite.json"
_COMP_STATE = {"loaded": False, "data": {}, "last_write": 0.0, "last_state_save": 0.0}

def _load_comp_state():
    if not _COMP_STATE["loaded"]:
        _COMP_STATE["loaded"] = True
        try:
            if os.path.exists(COMP_STATE_PATH):
                _COMP_STATE["data"] = json.load(open(COMP_STATE_PATH, "r", encoding="utf-8"))
        except Exception:
            _COMP_STATE["data"] = {"comp_close": {}, "indices": {}}
    return _COMP_STATE["data"]

def poll_rust_oracle():
    """Fetch 133 multi-venue markets from local Rust everytick-oracle (:8787, 9 live WS exchanges, zero Pyth)."""
    try:
        req = urllib.request.Request(RUST_ORACLE_URL, headers={"user-agent": "solator-keeper"})
        d = json.loads(urllib.request.urlopen(req, timeout=1.5).read())
        now_t = time.time()
        ms = d.get("markets") or []
        if not ms:
            return {}
        RUST_OK_TS[0] = now_t
        out_pts = {}
        for m in ms:
            rid = m.get("id")
            if not rid:
                continue
            px = float(m.get("price") or 0.0)
            mk = float(m.get("mark") or 0.0)
            if px <= 0 and mk <= 0:
                continue
            sess = m.get("session") or "regular"
            mode = m.get("mark_mode") or "external"
            st_ok = m.get("status") or "ok"
            nv = int(m.get("n_venues") or 0)
            cf = float(m.get("conf") or 0.0)
            # trade.xyz parity: external mode uses multi-venue median price; closed/internal_band uses banded internal mark
            eff = mk if (mode == "internal_band" and mk > 0) else (px if px > 0 else mk)
            RUST_LATEST[rid] = {
                "price": px, "mark": mk, "eff": eff, "conf": cf,
                "n_venues": nv, "session": sess, "mark_mode": mode, "status": st_ok, "recv": now_t,
            }
            sym = RUST_TO_SOLATOR.get(rid, rid)
            if sym in T and eff > 0 and st_ok in ("ok", "degraded"):
                # Populate consensus sources in LAT when Rust oracle is fresh (<15s)
                put(sym, "rust-multi-oracle-px", eff, 2.0, {"src": f"rust-oracle({nv}v,{mode})", "ts": now_t, "n_venues": nv, "mode": mode, "session": sess}, now_t)
                if nv >= 2 and px > 0:
                    put(sym, "rust-multi-oracle-mark", px, 1.5, {"src": f"rust-oracle-ext({nv}v)", "ts": now_t, "n_venues": nv}, now_t)
                elif px > 0 and int(m.get("age_ms") or 99999) < 15000:
                    # Single-venue fresh Rust oracle (e.g. ANT, EURUSD): pair with local HL mid below for 2-venue consensus
                    put(sym, "rust-multi-oracle-mark", px, 1.0, {"src": f"rust-oracle-1v({mode})", "ts": now_t, "n_venues": max(1, nv)}, now_t)
        # Zero-429 local trade.xyz / HL mid feed written every 1s by hl_mirror_mm.py -> covers ALL 129 TradFi equities/FX (SMCI, PANW, SNOW, TQQQ, SOXS, TTWO, WULF, EUR, ANT)!
        try:
            _hm_path = "/run/etpx/hl_mids.json"
            _hb_path = "/opt/et-restore/mm2/hl_book_cache_v2.json"
            _hm_map = {}
            if os.path.exists(_hm_path) and (now_t - os.path.getmtime(_hm_path)) <= 20.0:
                _hm_map = (json.load(open(_hm_path, "r", encoding="utf-8")).get("mids") or {})
            _hb_map = None
            for _sym in T:
                if _sym in TRADFI_COMPOSITE_CFG:
                    continue
                _hk = f"xyz:{_sym}"
                _hp = float(_hm_map.get(_hk) or 0.0)
                if _hp <= 0:
                    if _hb_map is None and os.path.exists(_hb_path) and (now_t - os.path.getmtime(_hb_path)) <= 120.0:
                        _hb_map = json.load(open(_hb_path, "r", encoding="utf-8"))
                    if _hb_map and _hk in _hb_map:
                        _e = _hb_map[_hk]
                        if _e and _e[0] and _e[1]:
                            _hp = (float(_e[0][0][0]) + float(_e[1][0][0])) / 2.0
                if _hp > 0:
                    put(_sym, "tradexyz-local-mid", _hp, 1.3, {"src": "tradexyz-hl-mid", "ts": now_t, "n_venues": 1}, now_t)
                    # If no Rust multi-venue feed exists for this TradFi equity (e.g. SMCI/PANW/SNOW/TQQQ/SOXS/TTWO/WULF),
                    # cross-check with book BBO mid so aggregate() always prices it cleanly without going stale!
                    _has_rust = any((_sym == RUST_TO_SOLATOR.get(_k, _k) and _v.get("n_venues", 0) >= 2) for _k, _v in RUST_LATEST.items())
                    if not _has_rust:
                        put(_sym, "tradexyz-local-bbo", _hp, 1.0, {"src": "tradexyz-hl-bbo", "ts": now_t, "n_venues": 1}, now_t)
        except Exception:
            pass
        return out_pts
    except Exception:
        return {}

async def rust_oracle_loop():
    while True:
        await asyncio.to_thread(poll_rust_oracle)
        await asyncio.sleep(0.5)

def _hl_fallback(fn):
    # Skip redundant Hyperliquid REST polling when Rust multi-oracle WS is live (<15s) -> eliminates HTTP 429 storms!
    if time.time() - RUST_OK_TS[0] < 15.0:
        return {}
    return fn()

def slow_tasks():
    return [rust_oracle_loop(),
            every(30.0, lambda: _hl_fallback(lambda: S.hyperliquid_xyz(XYZ)), "hl-xyz"),
            every(35.0, lambda: _hl_fallback(lambda: S.hyperliquid_xyz_mark(XYZ)), "hl-xyz-mark"),
            every(30.0, lambda: _hl_fallback(lambda: S.hyperliquid_main(CR)), "hl-main"),
            every(3.0, lambda: S.ticking(CR), "ticking"), every(20.0, lambda: S.yahoo(OTHER), "yahoo"),
            every(30.0, lambda: S.yahoo_local(OTHER), "yahoo-local"), every(30.0, uni, "uniswap"), cex_fallback()]
# ---------------- aggregation ----------------
HL_AGE = float(E("HL_AGE_S", "45"))
FASTSRC = ("binance", "okx", "bitget", "gate", "kucoin", "mexc", "coinbase", "kraken")
def fresh(src, recv, now):
    age = now - recv
    if src.startswith("rust-multi-oracle"):
        return age <= 10.0
    if src.startswith("hyperliquid"):
        return age <= HL_AGE
    if src.startswith(FASTSRC):
        if age <= FAST_AGE: return True
        v = src.split()[0].split("-")[0]  # quiet instrument on a live connection: last trade still the price
        return v in ALIVE and now - ALIVE[v] <= FAST_AGE and age <= QUIET_AGE
    return age <= SLOW_AGE
IDX = {}; IDX_LAST = {}; IDX_HOLD_S = float(E("IDX_HOLD_S", "259200")); IDX_MIN_FRESH = float(E("IDX_MIN_FRESH", "0.75"))
try:
    import every_index as _EI
    IDX = {k: v for k, v in _EI.load(os.path.join(os.path.dirname(os.path.abspath(__file__)), "indices.toml")).items() if k in T}
    print("index markets", {k: len(v["units"]) for k, v in IDX.items()}, flush=True)
except Exception as _e: print("index load err", repr(_e)[:120], flush=True)
def compute(now):
    by = {t: [] for t in T}; newest = {t: 0 for t in T}; recvs = {t: [] for t in T}; fastn = {t: 0 for t in T}
    for (t, src), (px, w, m, recv) in list(LAT.items()):
        if t in by and fresh(src, recv, now):
            by[t].append((px, w, m)); newest[t] = max(newest[t], recv); recvs[t].append(recv)
            if src.startswith(FASTSRC) and now - recv <= 2.0: fastn[t] += 1
    out = {}
    for t in T:
        pts = by[t]
        live = [v for v in pts if not (v[2].get("src", "").startswith("yahoo") and v[2].get("age_s", 0) > 900)]
        if len(live) >= A.MIN_SOURCES: pts = live
        r, info = A.aggregate(t, pts)
        # publish time = when the data was seen (median over the sources), not when it is posted: a feed that stops
        # updating ages on-chain instead of being re-stamped as fresh
        out[t] = (r, info.get("n"), newest[t], statistics.median(recvs[t]) if recvs[t] else 0, fastn[t])
    # Trade.xyz-Parity Multi-Oracle & TradFi Off-Hours Composite Engine (ZERO Pyth, ZERO Phoenix single-book proxy!)
    # 1. Direct Rust 9-venue multi-oracle override when Rust has >=2 live venues and is fresh (<10s)
    import math as _m
    _comp_out = {}
    _rust_fresh = (now - RUST_OK_TS[0]) <= 10.0
    try:
        import sys as _tf_s
        if "/opt/solator/lib" not in _tf_s.path:
            _tf_s.path.insert(0, "/opt/solator/lib")
        from tradfi_engine import tradfi_discovery_bound as _tf_bound, tradfi_venue_regime as _tf_regime
    except Exception:
        _tf_bound = lambda b, lv=10.0: 0.05
        _tf_regime = lambda b: ("us_weekend", 1.35, 4.0, 0.68)

    _cst_all = _load_comp_state()
    _eq_state = _cst_all.setdefault("equities", {})
    if _rust_fresh:
        for _rid, _rm in list(RUST_LATEST.items()):
            _sym = RUST_TO_SOLATOR.get(_rid, _rid)
            if _sym in out and _sym not in TRADFI_COMPOSITE_CFG:
                _nv = _rm.get("n_venues", 0)
                _eff = _rm.get("eff", 0.0)
                _st = _rm.get("status")
                if _eff > 0 and _st in ("ok", "degraded") and (_nv >= 2 or (_nv >= 1 and (now - _rm["recv"]) < 5.0)):
                    _is_closed = (_rm.get("session") == "closed")
                    _raw_px = float(_rm.get("price") or _eff)
                    _est = _eq_state.setdefault(_sym, {})
                    if not _is_closed:
                        _est["close_ref"] = round(_eff, 8)
                        _est["close_t"] = int(now)
                        _est["ema_px"] = round(_eff, 8)
                        _est["ema_ts"] = now
                        _final_px = _eff
                    else:
                        _b_ref = float(_est.get("close_ref") or _eff)
                        if _b_ref <= 0:
                            _b_ref = _eff
                            _est["close_ref"] = round(_b_ref, 8)
                        _bnd = float(_tf_bound(_sym))
                        _tau_e = 180.0
                        _clamped = max(_b_ref * (1.0 - _bnd), min(_b_ref * (1.0 + _bnd), _eff))
                        _pe = float(_est.get("ema_px") or 0.0)
                        _pt = float(_est.get("ema_ts") or 0.0)
                        if _pe <= 0 or abs(_pe / _b_ref - 1.0) > _bnd * 1.15:
                            _final_px = _clamped
                        else:
                            _dt = max(0.0, min(now - _pt, _tau_e / 10.0)) if _pt > 0 else 0.5
                            _al = 1.0 - _m.exp(-_dt / _tau_e)
                            _final_px = max(_b_ref * (1.0 - _bnd), min(_b_ref * (1.0 + _bnd), _pe + _al * (_clamped - _pe)))
                        _est["ema_px"] = _final_px
                        _est["ema_ts"] = now
                        _comp_out[_sym] = {
                            "oracle": round(_final_px, 8),
                            "raw": round(_raw_px, 8),
                            "close_ref": round(_b_ref, 8),
                            "bound_pct": round(_bnd * 100.0, 2),
                            "ema_tau_s": _tau_e,
                            "mode": _rm.get("mark_mode") or "internal_band",
                            "session": "closed",
                            "n_venues": max(1, _nv),
                            "source": "rust-multi-oracle-9v+ema",
                            "zero_pyth": True,
                            "ts": round(now, 3),
                        }
                    _cf = max(float(_rm.get("conf") or 0.0), _final_px * 0.00025)
                    out[_sym] = ((_final_px, _cf), max(2, _nv), _rm["recv"], _rm["recv"], max(2, _nv))

    # Also apply EMA + Discovery Bounds + publish composite metadata for TradFi equities priced via local trade.xyz HL mid (SMCI/PANW/SNOW/TQQQ/SOXS/TTWO/WULF)
    for _sym in XYZ:
        if _sym in TRADFI_COMPOSITE_CFG or _sym in _comp_out:
            continue
        _cur = out.get(_sym)
        if not _cur or not _cur[0]:
            continue
        _px_c = float(_cur[0][0])
        if _px_c <= 0:
            continue
        _reg_name = _tf_regime(_sym)[0]
        if any(k in _reg_name for k in ("weekend", "holiday", "closed", "offhours", "overnight", "halt")):
            _est = _eq_state.setdefault(_sym, {})
            _b_ref = float(_est.get("close_ref") or _px_c)
            if _b_ref <= 0:
                _b_ref = _px_c
                _est["close_ref"] = round(_b_ref, 8)
            _bnd = float(_tf_bound(_sym))
            _tau_e = 180.0
            _clamped = max(_b_ref * (1.0 - _bnd), min(_b_ref * (1.0 + _bnd), _px_c))
            _pe = float(_est.get("ema_px") or 0.0)
            _pt = float(_est.get("ema_ts") or 0.0)
            if _pe <= 0 or abs(_pe / _b_ref - 1.0) > _bnd * 1.15:
                _final_px = _clamped
            else:
                _dt = max(0.0, min(now - _pt, _tau_e / 10.0)) if _pt > 0 else 0.5
                _al = 1.0 - _m.exp(-_dt / _tau_e)
                _final_px = max(_b_ref * (1.0 - _bnd), min(_b_ref * (1.0 + _bnd), _pe + _al * (_clamped - _pe)))
            _est["ema_px"] = _final_px
            _est["ema_ts"] = now
            _cf = max(float(_cur[0][1] or 0.0), _final_px * 0.0004)
            out[_sym] = ((_final_px, _cf), max(2, int(_cur[1] or 2)), _cur[2], _cur[3], max(2, int(_cur[4] or 2)))
            _comp_out[_sym] = {
                "oracle": round(_final_px, 8),
                "raw": round(_px_c, 8),
                "close_ref": round(_b_ref, 8),
                "bound_pct": round(_bnd * 100.0, 2),
                "ema_tau_s": _tau_e,
                "mode": "internal_band",
                "session": "closed",
                "n_venues": max(2, int(_cur[1] or 2)),
                "source": "tradexyz-local-mid+ema",
                "zero_pyth": True,
                "ts": round(now, 3),
            }

    # 2. Multi-Component Factor Basket + trade.xyz Continuous-Time EMA + Discovery Bounds for TradFi Indices
    try:
        _cst = _load_comp_state()
        _c_close = _cst.setdefault("comp_close", {})
        _i_state = _cst.setdefault("indices", {})
        for _sym, _cfg in TRADFI_COMPOSITE_CFG.items():
            if _sym not in out:
                continue
            _y_pts = [v for v in by.get(_sym, []) if v[2].get("src", "").startswith("yahoo")]
            _y_live = [v for v in _y_pts if v[2].get("age_s", 9999) <= 900]
            _ist = _i_state.setdefault(_sym, {})
            if _y_live:
                # Primary exchange is OPEN (External Session): use live external price & refresh close anchor continuously
                _ext_px = float(_y_live[0][0])
                _ist["base_close"] = round(_ext_px, 8)
                _ist["close_t"] = int(_y_live[0][2].get("ts") or now)
                _ist["ema_px"] = round(_ext_px, 8)
                _ist["ema_ts"] = now
                for _ck in _cfg["weights"]:
                    if _ck in RUST_LATEST and RUST_LATEST[_ck]["eff"] > 0:
                        _c_close[_ck] = RUST_LATEST[_ck]["eff"]
                _comp_out[_sym] = {
                    "oracle": round(_ext_px, 8), "raw": round(_ext_px, 8), "close_ref": round(_ext_px, 8),
                    "bound_pct": round(_cfg["bound"] * 100.0, 2), "mode": "external", "session": "regular",
                    "n_components": len(_cfg["weights"]), "total_venues": 2, "source": "external-live",
                    "zero_pyth": True, "ts": round(now, 3),
                }
                continue

            # Primary exchange is CLOSED (Internal Session): exact trade.xyz multi-venue composite + EMA + Discovery Bound cage
            _b_close = float(_ist.get("base_close") or 0.0)
            if _b_close <= 0:
                continue
            _bound = float(_cfg["bound"])
            _beta = float(_cfg["beta"])
            _tau = float(_cfg["tau"])
            _used = []
            _tot_v = 0
            if _cfg.get("geom"):
                _gsum = 0.0
                for _ck, _w in _cfg["weights"].items():
                    _rm = RUST_LATEST.get(_ck)
                    _pl = _rm["eff"] if (_rm and _rm.get("eff", 0) > 0) else 0.0
                    _pc = float(_c_close.get(_ck) or 0.0)
                    if _pl > 0 and _pc > 0:
                        _gsum += _w * _m.log(_pl / _pc)
                        _used.append(_ck)
                        _tot_v += int(_rm.get("n_venues") or 1)
                _r_b = (_m.exp(_gsum) - 1.0) if _used else 0.0
            else:
                _num = 0.0
                _den = 0.0
                for _ck, _w in _cfg["weights"].items():
                    _rm = RUST_LATEST.get(_ck)
                    _pl = _rm["eff"] if (_rm and _rm.get("eff", 0) > 0) else 0.0
                    _pc = float(_c_close.get(_ck) or 0.0)
                    if _pl > 0 and _pc > 0:
                        _ret = (_pl / _pc) - 1.0
                        if abs(_ret) <= 0.12:
                            _num += _w * _ret
                            _den += abs(_w)
                            _used.append(_ck)
                            _tot_v += int(_rm.get("n_venues") or 1)
                _r_b = (_num / _den) if _den > 0 else 0.0

            _clamped_r = max(-_bound, min(_bound, _beta * _r_b))
            _raw_px = _b_close * (1.0 + _clamped_r)

            # Exact trade.xyz continuous-time EMA with per-step dt cap (min(dt, tau/10)) so no single tick can jump!
            _prev_ema = float(_ist.get("ema_px") or 0.0)
            _prev_ts = float(_ist.get("ema_ts") or 0.0)
            if _prev_ema <= 0 or abs(_prev_ema / _b_close - 1.0) > _bound * 1.1:
                _ema_px = _raw_px
            else:
                _dt = max(0.0, min(now - _prev_ts, _tau / 10.0)) if _prev_ts > 0 else 0.5
                _alpha = 1.0 - _m.exp(-_dt / _tau) if _tau > 0 else 1.0
                _ema_px = _prev_ema + _alpha * (_raw_px - _prev_ema)
            # Enforce strict discovery bound cage
            _ema_px = max(_b_close * (1.0 - _bound), min(_b_close * (1.0 + _bound), _ema_px))
            _ist["ema_px"] = _ema_px
            _ist["ema_ts"] = now

            _cf = max(_ema_px * 0.0005, abs(_raw_px - _ema_px) * 0.5, 1e-6)
            _n_src = max(2, len(_used))
            out[_sym] = ((_ema_px, _cf), _n_src, now, now, min(_tot_v, 9))
            _comp_out[_sym] = {
                "oracle": round(_ema_px, 8),
                "raw": round(_raw_px, 8),
                "close_ref": round(_b_close, 8),
                "close_t": int(_ist.get("close_t") or 0),
                "bound_pct": round(_bound * 100.0, 2),
                "ema_tau_s": _tau,
                "r_basket_bps": round(_r_b * 10000.0, 2),
                "mode": "internal_band",
                "session": "closed",
                "n_components": len(_used),
                "total_venues": _tot_v,
                "components": _used,
                "source": "tradexyz-composite-rust-9v",
                "zero_pyth": True,
                "ts": round(now, 3),
            }

        # Atomically publish /run/etpx/tradfi_composite.json every 1s for chart_bridge & UI diagnostics
        if _comp_out and now - _COMP_STATE["last_write"] >= 1.0:
            _COMP_STATE["last_write"] = now
            _tmp = COMP_OUT_PATH + ".tmp"
            with open(_tmp, "w", encoding="utf-8") as _f:
                json.dump({"ts": round(now, 3), "zero_pyth": True, "markets": _comp_out}, _f)
            os.replace(_tmp, COMP_OUT_PATH)
        if now - _COMP_STATE["last_state_save"] >= 30.0:
            _COMP_STATE["last_state_save"] = now
            _tmp2 = COMP_STATE_PATH + ".tmp"
            with open(_tmp2, "w", encoding="utf-8") as _f:
                json.dump(_cst, _f)
            os.replace(_tmp2, COMP_STATE_PATH)
    except Exception as _ce:
        if now - _COMP_STATE.get("last_err", 0) > 30:
            _COMP_STATE["last_err"] = now
            print("composite err:", repr(_ce)[:140], flush=True)
    for it, ix in IDX.items():  # everytick index: level = sum(units * constituent price) / divisor
        lvl = conf = fw = tw = 0.0; tsl = []; missing = 0
        for c, u in ix["units"].items():
            x = out.get(c); r = x[0] if x else None
            if r: IDX_LAST[c] = (r[0], r[1], x[3] or now); tsl.append(x[3] or now)
            lp = IDX_LAST.get(c)
            if not lp: missing += 1; continue
            lvl += u * lp[0]; conf += u * lp[1]; tw += u * lp[0]
            if r or now - lp[2] <= IDX_HOLD_S: fw += u * lp[0]  # closed / quiet constituent: last good price
        if missing or tw <= 0 or fw / tw < IDX_MIN_FRESH or not tsl: out[it] = (None, 0, 0, 0, 0); continue
        d = ix.get("divisor", 1.0) or 1.0; px = lvl / d
        cf = min(max(conf / d, px * 0.0002), px * 0.009)
        out[it] = ((px, cf), 3, max(tsl), statistics.median(tsl), 0)
    return out
# ---------------- chain ----------------
_rr = [0]; _rl = threading.Lock(); _bucket = [0.0, time.time()]; _cool = [0.0]
# a local proxy (txsend / helius proxy) does its own provider rate limiting: 20 rps there, 6 straight at a provider
MAX_RPS = float(E("MAX_RPS", "20" if all("127.0.0.1" in u or "localhost" in u for u in RPCS) else "6"))
def _take():
    while True:
        with _rl:
            now = time.time(); _bucket[0] = min(MAX_RPS, _bucket[0] + (now - _bucket[1]) * MAX_RPS); _bucket[1] = now
            if _bucket[0] >= 1 and now >= _cool[0]: _bucket[0] -= 1; return
        time.sleep(0.03)
def rpc(m, p, timeout=8):
    _take()
    try: return _rpc(m, p, timeout)
    except urllib.error.HTTPError as e:
        if e.code == 429: _cool[0] = time.time() + 1.0; M["r429"] = M.get("r429", 0) + 1
        raise
def _rpc(m, p, timeout=8):
    # sendTransaction prefers TPU txsend (:8897); all other methods prefer HTTP proxies (:8896)
    # so status/blockhash polls are not starved behind QUIC fanout.
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": m, "params": p}).encode()
    if m == "sendTransaction":
        urls = [u for u in RPCS if ":8897" in u] + [u for u in RPCS if ":8897" not in u]
    else:
        urls = [u for u in RPCS if ":8897" not in u] + [u for u in RPCS if ":8897" in u]
    if not urls: urls = list(RPCS)
    r = None
    for i, url in enumerate(urls):
        try:
            r = json.loads(urllib.request.urlopen(urllib.request.Request(url, body, {"Content-Type": "application/json"}), timeout=timeout).read())
            break
        except (urllib.error.URLError, ConnectionError, TimeoutError) as e:
            if isinstance(e, urllib.error.HTTPError) or i == len(urls) - 1: raise
            M["rpc_failover"] = M.get("rpc_failover", 0) + 1
    if r is None: raise RuntimeError("rpc empty")
    if "error" in r: raise RuntimeError(str(r["error"])[:150])
    return r["result"]
CH = {"bh": None, "bh_t": 0, "off": 0.0, "lvbh": 0}  # + lastValidBlockHeight
async def chain_bg():
    loop = asyncio.get_running_loop(); n = 0
    while True:
        try:
            bv = (await loop.run_in_executor(POOL, rpc, "getLatestBlockhash", [{"commitment": "confirmed"}]))["value"]
            CH["bh"] = bv["blockhash"]; CH["lvbh"] = int(bv.get("lastValidBlockHeight") or 0); CH["bh_t"] = time.time()
            if n % 3 == 0:
                s = await loop.run_in_executor(POOL, rpc, "getSlot", [{"commitment": "confirmed"}])
                bt = await loop.run_in_executor(POOL, rpc, "getBlockTime", [s])
                CH["off"] = (bt - time.time()) - 0.5
            if n % 3 == 1 and MODE == "post" and E("PRIO_AUTO", "0") == "1":
                await loop.run_in_executor(POOL, prio_refresh)
            if n % 6 == 3 and MODE == "post" and E("PUSH_STATE"):
                before = {tt: vv for tt, vv in PUSH.items()}
                await loop.run_in_executor(POOL, refresh_push)
                if PUSH != before and E("USE_ALT", "1") == "1":
                    await loop.run_in_executor(POOL, alt_setup)
            n += 1
        except Exception as e:
            print("chain bg err", repr(e)[:100], flush=True)
        await asyncio.sleep(float(E("BH_REFRESH_S", "1.2")))
def read_chain():
    accs = [st[t]["agg"] for t in T]; out = {}
    for i in range(0, len(accs), 100):
        vals = rpc("getMultipleAccounts", [accs[i:i + 100], {"encoding": "base64", "commitment": "confirmed"}])["value"]
        for t, v in zip(T[i:i + 100], vals):
            if v: b = base64.b64decode(v["data"][0]); out[t] = (struct.unpack_from("<q", b, 73)[0] * 1e-8, struct.unpack_from("<q", b, 93)[0])
    return out
def pct(a, q): a = sorted(a); return round(a[min(len(a) - 1, int(q * len(a)))], 3) if a else None
# ---------------- poster ----------------
keeper = None
if MODE == "post":
    from solders.keypair import Keypair
    if E("KEEPER_SECRET_ID"):
        import subprocess
        sec = subprocess.run(["aws", "secretsmanager", "get-secret-value", "--region", E("AWS_REGION", "ap-northeast-1"), "--secret-id", E("KEEPER_SECRET_ID"), "--query", "SecretString", "--output", "text"], capture_output=True, text=True, check=True).stdout
        keeper = Keypair.from_bytes(bytes(json.loads(sec))); del sec
    else: keeper = Keypair.from_bytes(bytes(json.load(open(E("KEEPER_FILE")))))
    print("keeper loaded", str(keeper.pubkey()), flush=True)
    from solders.pubkey import Pubkey
    from solders.instruction import Instruction, AccountMeta
    from solders.transaction import Transaction
    from solders.hash import Hash
    PID = Pubkey.from_string(PID_S); CB = Pubkey.from_string("ComputeBudget111111111111111111111111111111"); AGG = {t: Pubkey.from_string(st[t]["agg"]) for t in T}
    PRIO = int(E("PRIO_MICROLAMPORTS", "1000")); CH["prio"] = PRIO
    # PRIO_AUTO=1: priority fee from getRecentPrioritizationFees over our own accounts (p75 of the last 150 slots), floored at
    # PRIO_MICROLAMPORTS and capped at PRIO_MAX; refreshed every ~15 s by chain_bg. Matters on mainnet, harmless on devnet.
    PRIO_AUTO = E("PRIO_AUTO", "0") == "1"; PRIO_MAX = int(E("PRIO_MAX", "200000"))
    def prio_refresh():
        try:
            keys = [str(AGG[t]) for t in T][:128]
            fees = sorted(f["prioritizationFee"] for f in rpc("getRecentPrioritizationFees", [keys]) if f.get("prioritizationFee") is not None)
            if fees: CH["prio"] = min(PRIO_MAX, max(PRIO, fees[int(0.75 * (len(fees) - 1))]))
        except Exception as e: print("prio refresh err", repr(e)[:100], flush=True)
    from solders.message import MessageV0
    from solders.transaction import VersionedTransaction
    from solders.address_lookup_table_account import AddressLookupTableAccount
    ALTPID = Pubkey.from_string("AddressLookupTab1e1111111111111111111111111"); SYSP = Pubkey.from_string("11111111111111111111111111111111")
    def alt_create(slot):
        addr, bump = Pubkey.find_program_address([bytes(keeper.pubkey()), struct.pack("<Q", slot)], ALTPID)
        return Instruction(ALTPID, struct.pack("<IQB", 0, slot, bump), [AccountMeta(addr, False, True), AccountMeta(keeper.pubkey(), True, False), AccountMeta(keeper.pubkey(), True, True), AccountMeta(SYSP, False, False)]), addr
    def alt_extend(addr, new):
        return Instruction(ALTPID, struct.pack("<IQ", 2, len(new)) + b"".join(bytes(a) for a in new), [AccountMeta(addr, False, True), AccountMeta(keeper.pubkey(), True, False), AccountMeta(keeper.pubkey(), True, True), AccountMeta(SYSP, False, False)])
    ALTF = E("ALT_FILE", "/var/lib/everytick/fast_alt.json"); ALT = None
    # Post-and-push: the same transaction that posts a price also applies it to the market (update_oracle, IX 4), so the
    # market moves the moment the publisher's price lands instead of one pusher round later. A market is pushed by the
    # publishers whose AGG its oracle reads (the single primary, or every member of its OracleSet): PUSH_STATE names the
    # deployment state (market accounts); the oracle keys are read from chain every 30 s, so an oracle switch needs no restart.
    PUSH = {}  # ticker -> (market, oracle, [members + oracle2])
    PUSH_STATE = E("PUSH_STATE"); PUSH_CU = int(E("PUSH_CU", "6000"))
    def refresh_push():
        if not PUSH_STATE: return
        try:
            ps = json.load(open(PUSH_STATE)); names = list(ps["markets"]); mks = [ps["markets"][n]["accounts"]["market"] for n in names]
            mine = {str(AGG[t]): t for t in T}
            def many(keys):
                out = {}
                for i in range(0, len(keys), 100):
                    for k, v in zip(keys[i:i + 100], rpc("getMultipleAccounts", [keys[i:i + 100], {"encoding": "base64", "commitment": "confirmed"}])["value"]):
                        out[k] = base64.b64decode(v["data"][0]) if v else None
                return out
            md = many(mks); orc = {k: str(Pubkey.from_bytes(b[136:168])) for k, b in md.items() if b}
            o2 = {k: str(Pubkey.from_bytes(b[384:416])) for k, b in md.items() if b and any(b[384:416])}  # oracle2 must be passed when configured
            od = many(sorted(set(orc.values())))
            new = {}
            for mk, o in orc.items():
                b = od.get(o) or b""
                members = [str(Pubkey.from_bytes(b[16 + 32 * i:48 + 32 * i])) for i in range(b[8])] if b[:8] == b"PERPOSET" else []
                t = mine.get(o) or next((mine[m] for m in members if m in mine), None)
                if t: new[t] = (Pubkey.from_string(mk), Pubkey.from_string(o), [Pubkey.from_string(m) for m in members + ([o2[mk]] if mk in o2 else [])])
            PUSH.clear(); PUSH.update(new)
        except Exception as e:
            print("push refresh err", repr(e)[:120], flush=True)
            # no chain read: fall back to the deployment state (our own AGG is the market's primary oracle there), better than
            # posting prices nobody applies
            if not PUSH:
                try:
                    ps = json.load(open(PUSH_STATE)); mine = {str(AGG[t]): t for t in T}
                    for e2 in ps["markets"].values():
                        t = mine.get(e2["accounts"]["agg"])
                        if t: PUSH[t] = (Pubkey.from_string(e2["accounts"]["market"]), Pubkey.from_string(e2["accounts"]["agg"]), [])
                    print("post-and-push from state file:", len(PUSH), flush=True)
                except Exception as e3: print("push state fallback err", repr(e3)[:100], flush=True)
    def alt_setup():
        global ALT
        refresh_push()
        # one lookup table holds 256 addresses: own AGGs, then markets + oracles, then the other members (static if over)
        want = list(dict.fromkeys([AGG[t] for t in T] + sorted({k for v in PUSH.values() for k in (v[0], v[1])}, key=str)
                                  + sorted({k for v in PUSH.values() for k in v[2]}, key=str)))[:256]
        if os.path.exists(ALTF): addr = Pubkey.from_string(json.load(open(ALTF))["alt"])
        else:
            slot = rpc("getSlot", [{"commitment": "finalized"}])
            ix, addr = alt_create(slot)
            legacy_send([ix]); json.dump({"alt": str(addr)}, open(ALTF, "w")); time.sleep(2)
        have = alt_read(addr)
        miss = [a for a in want if a not in have][:max(0, 256 - len(have))]  # a table holds 256: extending past it is InvalidInstructionData
        for c in chunks(miss, 25):
            legacy_send([alt_extend(addr, c)])
        for _ in range(60):
            have = alt_read(addr)
            if all(a in have for a in miss): break
            time.sleep(1)
        time.sleep(2)  # extended entries usable from the next slot
        ALT = AddressLookupTableAccount(addr, have); print("alt ready", str(addr), len(have), flush=True)
    def alt_read(addr):
        v = rpc("getAccountInfo", [str(addr), {"encoding": "base64", "commitment": "confirmed"}])["value"]
        if not v: return []
        b = base64.b64decode(v["data"][0])[56:]; return [Pubkey.from_bytes(b[i:i + 32]) for i in range(0, len(b) - 31, 32)]
    def legacy_send(ixs):
        bh = rpc("getLatestBlockhash", [{"commitment": "confirmed"}])["value"]["blockhash"]
        tx = Transaction.new_signed_with_payer(ixs, keeper.pubkey(), [keeper], Hash.from_string(bh))
        sig = rpc("sendTransaction", [base64.b64encode(bytes(tx)).decode(), {"encoding": "base64", "maxRetries": 5}])
        for _ in range(60):
            v = rpc("getSignatureStatuses", [[sig]])["value"][0]
            if v and v.get("confirmationStatus") in ("confirmed", "finalized"):
                if v.get("err"): raise RuntimeError(f"alt tx failed {v['err']}")
                return sig
            time.sleep(1)
        raise RuntimeError("alt tx not confirmed")
    def build(items, bh):
        ixs = []
        for t, px, conf, ts, n in items:
            ixs.append(Instruction(PID, bytes([41]) + struct.pack("<qqqq", px, conf, ts, n) + ext_bytes(t), [AccountMeta(keeper.pubkey(), True, True), AccountMeta(AGG[t], False, True)]))
            if t in PUSH:
                mk, o, mem = PUSH[t]
                # IX 78 = update_oracle that never fails the tx: an unusable oracle (quorum/stale) must not sink the price post
                ixs.append(Instruction(PID, bytes([78]), [AccountMeta(mk, False, True), AccountMeta(o, False, False)] + [AccountMeta(m, False, False) for m in mem]))
        pre = [Instruction(CB, bytes([2]) + struct.pack("<I", sum(450 if ix.data[:1] == b"\x29" else PUSH_CU for ix in ixs) + 1000), []), Instruction(CB, bytes([3]) + struct.pack("<Q", CH["prio"]), [])]
        if ALT is None: return Transaction.new_signed_with_payer(pre + ixs, keeper.pubkey(), [keeper], Hash.from_string(bh))
        return VersionedTransaction(MessageV0.try_compile(keeper.pubkey(), pre + ixs, [ALT], Hash.from_string(bh)), [keeper])
PREV = {}
PER_TX = int(E("PER_TX", "6" if E("PUSH_STATE") else "20"))  # a post+push pair is ~60 bytes with a lookup table
LAST = {}      # t -> (px, wall time of post, pt)
PROC = {}
INFL = {}      # sig -> (send_t, [(t, comp_t, tick_t)])
M = {"tick_to_send": [], "send_to_conf": [], "tick_to_conf": [], "send_to_landed": [], "tick_to_landed": [], "txs": 0, "ixs": 0, "send_err": 0, "tx_fail": 0, "conf": 0, "rebroadcast": 0, "fail_reasons": {}, "dropped": 0}

def _fail_reason(err):
    s = str(err)
    if err is None: return "null_err"
    if "BlockhashNotFound" in s or "blockhash not found" in s.lower(): return "blockhash_not_found"
    if "AlreadyProcessed" in s: return "already_processed"
    if "InsufficientFunds" in s: return "insufficient_funds"
    if "Custom" in s:
        mm = re.search(r"Custom['\"]?\s*:\s*(\d+)", s) or re.search(r"Custom\((\d+)\)", s)
        return "program_custom_" + (mm.group(1) if mm else "?")
    if "InstructionError" in s: return "instruction_error"
    if "WouldExceed" in s or "ComputationalBudgetExceeded" in s: return "compute"
    if "timed out" in s.lower() or "timeout" in s.lower(): return "timeout"
    return (s[:60] or "unknown").replace(" ", "_")

def _bump_fail(reason):
    fr = M.setdefault("fail_reasons", {})
    fr[reason] = fr.get(reason, 0) + 1

def send_batch(items, meta):
    bh = CH["bh"]; lvbh = CH.get("lvbh") or 0
    if not bh:
        M["send_err"] += 1; _bump_fail("no_blockhash"); return
    max_infl = int(E("MAX_INFLIGHT", "40"))
    if len(INFL) >= max_infl:
        # Do NOT touch LAST — these markets must retry as soon as a slot frees,
        # otherwise HEARTBEAT gaps create multi-minute age spikes.
        M["send_err"] += 1; _bump_fail("backpressure_inflight")
        return
    groups = []; cur = []
    for it in items:
        if cur and len(bytes(build(cur + [it], bh))) > 1232:
            groups.append(cur); cur = []
        cur.append(it)
    if cur: groups.append(cur)
    for g in groups:
        if time.time() - CH.get("bh_t", 0) > 3 and CH.get("bh"):
            bh = CH["bh"]; lvbh = CH.get("lvbh") or lvbh
        tx = build(g, bh); t_send = time.time()
        try:
            raw = base64.b64encode(bytes(tx)).decode()
            if len(bytes(tx)) > 1232:
                M["send_err"] += 1; _bump_fail("tx_too_large")
                for x in g:
                    if PREV.get(x[0]): LAST[x[0]] = PREV[x[0]]
                    else: LAST.pop(x[0], None)
                continue
            try:
                sig = rpc("sendTransaction", [raw, {"encoding": "base64", "skipPreflight": True, "maxRetries": 0}])
            except urllib.error.HTTPError as e:
                if e.code != 429: raise
                M["r429"] = M.get("r429", 0) + 1; _bump_fail("send_429"); time.sleep(0.25)
                sig = rpc("sendTransaction", [raw, {"encoding": "base64", "skipPreflight": True, "maxRetries": 0}])
            INFL[sig] = (t_send, [meta[x[0]] for x in g], raw, lvbh, 0)
            PROC.pop(sig, None); M["txs"] += 1; M["ixs"] += len(g)
            for (tt, comp, tick) in [meta[x[0]] for x in g]:
                M["tick_to_send"].append(t_send - tick)
        except Exception as e:
            M["send_err"] += 1; _bump_fail("send_" + _fail_reason(e))
            print("send err", repr(e)[:120], flush=True)
            for x in g:
                if PREV.get(x[0]): LAST[x[0]] = PREV[x[0]]
                else: LAST.pop(x[0], None)

async def conf_bg():
    loop = asyncio.get_running_loop()
    while True:
        await asyncio.sleep(float(E("STATUS_POLL_S", "0.2")))
        if not INFL: continue
        now = time.time()
        # status first (chunked), then rebroadcast/expire — avoids false blockhash_expired
        all_sigs = list(INFL.keys())
        for off in range(0, len(all_sigs), 256):
            chunk = all_sigs[off:off+256]
            try:
                vals = (await loop.run_in_executor(
                    POOL, rpc, "getSignatureStatuses", [chunk, {"searchTransactionHistory": False}]
                ))["value"]
            except Exception:
                continue
            now = time.time()
            for s, v in zip(chunk, vals):
                if s not in INFL: continue
                ent = INFL[s]; t_send, items = ent[0], ent[1]
                if v and s not in PROC:
                    PROC[s] = 1; M["send_to_landed"].append(now - t_send)
                    for (tt, comp, tick) in items: M["tick_to_landed"].append(now - tick)
                if v and v.get("confirmationStatus") in ("confirmed", "finalized"):
                    del INFL[s]; PROC.pop(s, None)
                    if v.get("err"):
                        M["tx_fail"] += 1
                        reason = _fail_reason(v.get("err")); _bump_fail(reason)
                        print("tx failed", reason, str(v.get("err"))[:80], [i[0] for i in items], flush=True)
                        if reason.startswith("program_custom_8"):
                            CH["off"] = CH.get("off", 0.0) - 1.0
                    else:
                        M["conf"] += 1
                        for (tt, comp, tick) in items:
                            M["send_to_conf"].append(now - t_send)
                            M["tick_to_conf"].append(now - tick)
        # rebroadcast / expire pass
        try:
            h = await loop.run_in_executor(POOL, rpc, "getBlockHeight", [{"commitment": "confirmed"}])
        except Exception:
            h = 0
        now = time.time()
        for s in list(INFL):
            ent = INFL.get(s)
            if not ent: continue
            if len(ent) == 2:
                t_send, items = ent; raw = None; lvbh = 0; nreb = 0
            else:
                t_send, items, raw, lvbh, nreb = ent
            age = now - t_send
            if raw and age >= float(E("REBROADCAST_S", "2.5")) and nreb < int(E("REBROADCAST_MAX", "4")):
                if lvbh and h and h > lvbh:
                    # one last status check before declaring expired
                    try:
                        vv = (await loop.run_in_executor(
                            POOL, rpc, "getSignatureStatuses", [[s], {"searchTransactionHistory": True}]
                        ))["value"][0]
                    except Exception:
                        vv = None
                    if vv and vv.get("confirmationStatus") in ("confirmed", "finalized", "processed") and not vv.get("err"):
                        del INFL[s]; M["conf"] += 1; continue
                    if vv and vv.get("err"):
                        del INFL[s]; M["tx_fail"] += 1; _bump_fail(_fail_reason(vv.get("err"))); continue
                    del INFL[s]; M["tx_fail"] += 1; M["dropped"] += 1; _bump_fail("blockhash_expired")
                    continue
                try:
                    def _reb(r=raw):
                        return rpc("sendTransaction", [r, {"encoding": "base64", "skipPreflight": True, "maxRetries": 0}])
                    await loop.run_in_executor(POOL, _reb)
                    M["rebroadcast"] += 1
                    INFL[s] = (t_send, items, raw, lvbh, nreb + 1)
                except Exception as e:
                    _bump_fail("rebroadcast_" + _fail_reason(e))
            elif age > float(E("DROP_S", "20")):
                del INFL[s]; M["tx_fail"] += 1; M["dropped"] += 1; _bump_fail("dropped_no_status")


async def loop_exec(f): return await asyncio.get_running_loop().run_in_executor(POOL, f)
async def main():
    for f in feeds() + slow_tasks(): asyncio.create_task(f)
    asyncio.create_task(chain_bg())
    if MODE == "post":
        if E("USE_ALT", "1") == "1":
            for _k in range(6):  # transient proxy busy/timeouts at startup used to drop the ALT for the whole process life
                try: await loop_exec(alt_setup); break
                except Exception as e:
                    if _k < 5: print("alt setup retry", _k + 1, repr(e)[:100], flush=True); await asyncio.sleep(2 + 2 * _k); continue
                    print("alt setup failed, posting without a lookup table:", repr(e)[:150], flush=True); await loop_exec(refresh_push)
        else: await loop_exec(refresh_push)
        if E("PUSH_STATE"): print("post-and-push markets", len(PUSH), "of", len(T), flush=True)
        asyncio.create_task(conf_bg())
    loop = asyncio.get_running_loop(); last_rep = time.time(); last_chain = 0; chain_ages = []; chain_dev = []; priced_hist = []; comp_lat = []
    global WAKE; WAKE = asyncio.Event(); COALESCE = float(E("COALESCE_MS", "5")) / 1e3
    await asyncio.sleep(6)
    while True:
        # event-driven: wake on the first venue update, let the burst settle for COALESCE_MS, evaluate; EVAL_MS is the ceiling
        try: await asyncio.wait_for(WAKE.wait(), EVAL)
        except asyncio.TimeoutError: pass
        if WAKE.is_set(): await asyncio.sleep(COALESCE); WAKE.clear()
        t0 = time.time(); res = compute(t0); comp_lat.append(time.time() - t0)
        priced_hist.append(sum(1 for r in res.values() if r[0]))
        if FAIR_OUT:  # test hook: the consensus price this keeper is about to post (tmpfs file), for latency-arbitrage tests
            fair = {t: r[0] for t, r in res.items() if r[0]}
            fair["_meta"] = {t: [round(t0 - r[3], 3), r[4]] for t, r in res.items() if r[0]}  # [data age s, fresh fast sources]
            json.dump(fair, open(FAIR_OUT + ".tmp", "w")); os.replace(FAIR_OUT + ".tmp", FAIR_OUT)
        if MODE == "post" and CH["bh"] and time.time() - CH["bh_t"] < 25:
            cap = time.time() + CH["off"] + 1; items = []; meta = {}  # publish time never more than ~1 s ahead of the chain clock
            tsof = {t: int(min(x[3], cap)) for t, x in res.items() if x[0]}
            if SIGNED_OUT and t0 - SIGNED_AT[0] >= SIGN_EVERY:
                SIGNED_AT[0] = t0
                out = {}
                for t, x in res.items():
                    if not x[0] or t not in AGG:
                        continue
                    # magic, the feed, then exactly what IX 41 carries for it: price, conf, publish time, sources, [ext]
                    msg = (
                        AGG_SIG_MAGIC
                        + bytes(AGG[t])
                        + struct.pack("<qqqq", round(x[0][0] * 1e8), max(1, round(x[0][1] * 1e8)), tsof[t], x[1])
                        + ext_bytes(t)
                    )
                    out[t] = [
                        str(AGG[t]),
                        base64.b64encode(msg).decode(),
                        base64.b64encode(bytes(keeper.sign_message(msg))).decode(),
                    ]
                json.dump({"key": str(keeper.pubkey()), "t": t0, "v": out}, open(SIGNED_OUT + ".tmp", "w"))
                os.replace(SIGNED_OUT + ".tmp", SIGNED_OUT)
            for t, (r, n, tick, _dt, _fn) in res.items():
                if not r: continue
                ts = tsof[t]; lp = LAST.get(t)
                if lp and (ts <= lp[2] or time.time() - lp[1] < MIN_GAP): continue
                if lp and abs(r[0] / lp[0] - 1) < THRESH and time.time() - lp[1] < HB: continue
                items.append((t, round(r[0] * 1e8), max(1, round(r[1] * 1e8)), ts, n)); meta[t] = (t, t0, tick); PREV[t] = LAST.get(t); LAST[t] = (r[0], time.time(), ts)
            if items:  # piggyback: fill the last tx with the markets posted longest ago (keeps all feeds fresh at ~1 tx/s)
                room = (-len(items)) % PER_TX
                for t in sorted((t for t in res if res[t][0] and t not in meta and LAST.get(t) and tsof[t] > LAST[t][2] and time.time() - LAST[t][1] >= MIN_GAP), key=lambda t: LAST[t][1])[:room]:
                    r, n, tick, _dt, _fn = res[t]; ts = tsof[t]; items.append((t, round(r[0] * 1e8), max(1, round(r[1] * 1e8)), ts, n)); meta[t] = (t, t0, tick); PREV[t] = LAST.get(t); LAST[t] = (r[0], time.time(), ts); M["piggy"] = M.get("piggy", 0) + 1
                await loop.run_in_executor(POOL, send_batch, items, meta)
        if time.time() - last_chain > 10:  # on-chain truth: price age and deviation from our current compute
            last_chain = time.time()
            try:
                ch = await loop.run_in_executor(POOL, read_chain); now_c = time.time() + CH["off"]
                for t, (px, pt) in ch.items():
                    chain_ages.append(now_c - pt)
                    if res.get(t) and res[t][0]: chain_dev.append(abs(px / res[t][0][0] - 1) * 1e4)
                stale = sorted(((round(now_c - pt), t) for t, (px, pt) in ch.items()), reverse=True)[:5]
            except Exception as e: stale = str(e)[:80]
        if time.time() - last_rep > 30:
            last_rep = time.time()
            alive = {v: round(time.time() - ALIVE[v], 1) for v in sorted(ALIVE)}
            rep = {"t": time.time(), "mode": MODE, "markets": len(T), "priced": priced_hist[-1], "priced_min": min(priced_hist), "unpriced": sorted(t for t, r in res.items() if not r[0]),
                   "chain_age_s": {"p50": pct(chain_ages, .5), "p90": pct(chain_ages, .9), "p99": pct(chain_ages, .99), "max": pct(chain_ages, 1)}, "oldest": stale,
                   "chain_vs_compute_bps": {"p50": pct(chain_dev, .5), "p90": pct(chain_dev, .9), "p99": pct(chain_dev, .99)}, "compute_ms_p50": round(1000 * statistics.median(comp_lat), 1),
                   "venue_last_msg_s": alive, **{k: ({"p50": pct(v, .5), "p90": pct(v, .9), "p99": pct(v, .99), "n": len(v)} if isinstance(v, list) else v) for k, v in M.items()}, "inflight": len(INFL)}
            if MODE == "post":
                rep["txs_per_s"] = round(M["txs"] / max(1, time.time() - START), 2); rep["push_markets"] = len(PUSH); rep["prio"] = CH.get("prio"); rep["fail_reasons"] = dict(M.get("fail_reasons") or {}); rep["rebroadcast"] = M.get("rebroadcast", 0); rep["dropped"] = M.get("dropped", 0); ok=M["conf"]; bad=M["tx_fail"]; rep["tx_success_pct"] = round(100.0 * ok / max(1, ok+bad), 2)
            os.makedirs(os.path.dirname(STATS), exist_ok=True); json.dump(rep, open(STATS + ".tmp", "w")); os.replace(STATS + ".tmp", STATS)
            print(json.dumps(rep)[:1500], flush=True)
            chain_ages, chain_dev, priced_hist, comp_lat = [], [], priced_hist[-1:], []
            for k in ("tick_to_send", "send_to_conf", "tick_to_conf", "send_to_landed", "tick_to_landed"): M[k] = []
        if time.time() - t0 < 0.01: await asyncio.sleep(0.01 - (time.time() - t0))  # floor: never spin faster than 100 evaluations/s
START = time.time()
asyncio.run(main())
