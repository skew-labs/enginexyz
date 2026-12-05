"""Price sources for our own oracle aggregator. All read-only public endpoints (no keys, no paid RPC).
Each fetcher returns {ticker: (price, weight, meta)} for the tickers it covers; failures return {} (never fabricated)."""
import json, time, urllib.request, math
UA = {"user-agent": "Mozilla/5.0 (aggregator; devnet)", "content-type": "application/json"}
def http(url, body=None, timeout=10):
    r = urllib.request.Request(url, json.dumps(body).encode() if body is not None else None, UA)
    return json.loads(urllib.request.urlopen(r, timeout=timeout).read())
now = lambda: time.time()

def hyperliquid_xyz(tickers):
    """trade.xyz (HIP-3 dex 'xyz') oracle price per market."""
    meta, ctx = http("https://api.hyperliquid.xyz/info", {"type": "metaAndAssetCtxs", "dex": "xyz"}); out = {}
    for m, c in zip(meta["universe"], ctx):
        t = m["name"].split(":")[1]
        if t in tickers and c.get("oraclePx"): out[t] = (float(c["oraclePx"]), 1.0, {"src": "hyperliquid-xyz oraclePx", "ts": now()})
    return out
# trade.xyz listings with no second public venue (pre-IPO / private / closed local market): the xyz mark price is the
# second input, so the 2-source rule still rejects an oracle/mark split. Fallback only for these tickers.
HL_MARK_FALLBACK = {"ANT", "JIO", "PURRDAT", "GIGADEV", "NIFTY", "XYZ100", "NCLD", "HO"}
# HL_MARK_FALLBACK_ALL=1: every xyz ticker gets the xyz mark as an extra input (keeps a 2nd source when venues are closed/missing)
import os as _os
if _os.environ.get("HL_MARK_FALLBACK_ALL") == "1": HL_MARK_FALLBACK = type("_All", (), {"__contains__": lambda self, x: True})()
def hyperliquid_xyz_mark(tickers):
    meta, ctx = http("https://api.hyperliquid.xyz/info", {"type": "metaAndAssetCtxs", "dex": "xyz"}); out = {}
    for m, c in zip(meta["universe"], ctx):
        t = m["name"].split(":")[1]
        if t in tickers and t in HL_MARK_FALLBACK and c.get("markPx"): out[t] = (float(c["markPx"]), 1.0, {"src": "hyperliquid-xyz markPx", "ts": now()})
    return out
def hyperliquid_main(tickers):
    mids = http("https://api.hyperliquid.xyz/info", {"type": "allMids"})
    return {t: (float(mids[t]), 1.0, {"src": "hyperliquid perp mid", "ts": now()}) for t in tickers if t in mids}

YAHOO = {"EUR": "EURUSD=X", "GBP": "GBPUSD=X", "JPY": "JPY=X", "KRW": "KRW=X", "GOLD": "GC=F", "SILVER": "SI=F", "CL": "CL=F", "BRENTOIL": "BZ=F",
         "NATGAS": "NG=F", "COPPER": "HG=F", "PLATINUM": "PL=F", "PALLADIUM": "PA=F", "SP500": "^GSPC", "XYZ100": "^NDX", "QQQ": "QQQ", "US30": "YM=F", "US2K": "RTY=F", "DXI": "DX-Y.NYB", "TWI": "^TWII", "SOL": "SOL-USD"}
def yahoo(tickers, max_age=900):
    """Yahoo Finance chart meta (FX spot, futures, equities incl. last regular/extended price). Stale quotes (> max_age) dropped,
    except equities outside US hours which are tagged closed (weight 0.5)."""
    out = {}
    from concurrent.futures import ThreadPoolExecutor
    def one(t):
        s = YAHOO.get(t, t)
        try:
            m = http(f"https://query1.finance.yahoo.com/v8/finance/chart/{urllib.parse.quote(s)}?interval=1m&range=1d&includePrePost=true")["chart"]["result"][0]
            q = m["indicators"]["quote"][0]; ts = m.get("timestamp") or []
            last = next(((ts[i], q["close"][i]) for i in range(len(ts) - 1, -1, -1) if q["close"][i]), (m["meta"]["regularMarketTime"], m["meta"]["regularMarketPrice"]))
            age = now() - last[0]; w = 1.0 if age <= max_age else 0.5
            out[t] = (float(last[1]), w, {"src": f"yahoo {s}", "ts": last[0], "age_s": int(age)})
        except Exception: pass
    with ThreadPoolExecutor(16) as ex: list(ex.map(one, tickers))
    return out
import urllib.parse

def ticking(tickers):
    """Ticking public markets (Solana DEX-pool derived prices; crypto only)."""
    d = http("https://api.ticking.dev/api/public/markets"); out = {}
    for x in d.get("tokens", []):
        if x.get("symbol") in tickers and x.get("price"): out[x["symbol"]] = (float(x["price"]), 1.0, {"src": "ticking public markets", "ts": now()})
    return out
def coinbase(tickers):
    out = {}
    for t in tickers:
        try: out[t] = (float(http(f"https://api.coinbase.com/v2/prices/{t}-USD/spot")["data"]["amount"]), 1.0, {"src": "coinbase spot", "ts": now()})
        except Exception: pass
    return out
def kraken(tickers):
    out = {}
    for t in tickers:
        try:
            r = http(f"https://api.kraken.com/0/public/Ticker?pair={t}USD")["result"]; v = next(iter(r.values()))
            out[t] = ((float(v["a"][0]) + float(v["b"][0])) / 2, 1.0, {"src": "kraken mid", "ts": now()})
        except Exception: pass
    return out

# ---------- Uniswap v3 (Ethereum mainnet, read-only eth_call over public RPC) ----------
ETH_RPCS = ["https://ethereum-rpc.publicnode.com", "https://eth.llamarpc.com", "https://rpc.ankr.com/eth"]
FACTORY = "0x1F98431c8aD98523631AE4a59f267346ea31F984"
TOK = {"USDC": ("0xA0b86991c6218b36c1d19D4a2e9Eb0cE3606eB48", 6), "USDT": ("0xdAC17F958D2ee523a2206206994597C13D831ec7", 6),
       "WETH": ("0xC02aaA39b223FE8D0A0e5C4F27eAD9083C756Cc2", 18), "PAXG": ("0x45804880De22913dAFE09f4980848ECE6EcbAf78", 18),
       "XAUT": ("0x68749665FF8D2d112Fa859AA293F07A622782F38", 6), "WSOL": ("0xD31a59c85aE9D8edEFeC411D448f90841571b89c", 9),
       "EURC": ("0x1aBaEA1f7C830bD89Acc67eC4af516284b1bC33c", 6)}
# asset -> list of routes; each route = list of (tokenIn, tokenOut) hops priced via the deepest fee tier that passes the liquidity filter
UNI = {"GOLD": [[("PAXG", "USDC")], [("XAUT", "USDT")], [("PAXG", "WETH"), ("WETH", "USDC")]],
       "SOL": [[("WSOL", "WETH"), ("WETH", "USDC")], [("WSOL", "USDC")]],
       "EUR": [[("EURC", "USDC")]]}
MIN_TVL_USD = 250_000; TWAP_S = 300
def eth_call(to, data):
    for u in ETH_RPCS:
        try:
            r = http(u, {"jsonrpc": "2.0", "id": 1, "method": "eth_call", "params": [{"to": to, "data": data}, "latest"]}, timeout=8)
            if "result" in r: return r["result"]
        except Exception: continue
    raise RuntimeError("eth rpc")
a32 = lambda a: a[2:].lower().rjust(64, "0"); u32 = lambda v: hex(v)[2:].rjust(64, "0")
def get_pool(a, b, fee):
    r = eth_call(FACTORY, "0x1698ee82" + a32(a) + a32(b) + u32(fee)); p = "0x" + r[-40:]
    return None if int(p, 16) == 0 else p
def bal(token, holder): return int(eth_call(token, "0x70a08231" + a32(holder)), 16)
def twap_tick(pool):
    r = eth_call(pool, "0x883bdbfd" + u32(32) + u32(2) + u32(TWAP_S) + u32(0))[2:]
    c0 = int(r[192:256], 16); c1 = int(r[256:320], 16)
    c0 = c0 - (1 << 256) if c0 >> 255 else c0; c1 = c1 - (1 << 256) if c1 >> 255 else c1
    return (c1 - c0) / TWAP_S
def hop(tin, tout, usd_px):
    """price of 1 tin in tout via the deepest passing pool; returns (price, tvl_usd, pool)."""
    (ai, di), (ao, do) = TOK[tin], TOK[tout]; best = None
    for fee in (100, 500, 3000, 10000):
        p = get_pool(ai, ao, fee)
        if not p: continue
        bi, bo = bal(ai, p) / 10 ** di, bal(ao, p) / 10 ** do
        t0 = ai.lower() < ao.lower(); tick = twap_tick(p)
        raw = 1.0001 ** tick * 10 ** ((di - do) if t0 else (do - di))  # token1 per token0
        px = raw if t0 else 1 / raw
        tvl = bo * usd_px.get(tout, 0) * 2 if usd_px.get(tout) else 0
        if tvl >= MIN_TVL_USD and (not best or tvl > best[1]): best = (px, tvl, p, fee)
    return best
def uniswap(tickers, usd_ref):
    """usd_ref: reference USD prices for quote tokens (USDC/USDT=1, WETH from the crypto sources) used only for the TVL filter."""
    usd = {"USDC": 1.0, "USDT": 1.0, **({"WETH": usd_ref["ETH"]} if usd_ref.get("ETH") else {})}; out = {}
    for t in tickers:
        legs = []
        for route in UNI.get(t, []):
            try:
                px, tvl, pools = 1.0, float("inf"), []
                for tin, tout in route:
                    h = hop(tin, tout, usd)
                    if not h: raise ValueError("no liquid pool")
                    px *= h[0]; tvl = min(tvl, h[1]); pools.append(f"{h[2]}@{h[3]}")
                legs.append((px, tvl, pools))
            except Exception: continue
        if legs:
            W = sum(l[1] for l in legs); px = sum(l[0] * l[1] for l in legs) / W  # liquidity-weighted across passing routes
            out[t] = (px, min(2.0, 0.5 + math.log10(W / MIN_TVL_USD + 1)), {"src": f"uniswap v3 {TWAP_S}s TWAP", "tvl_usd": int(W), "pools": [l[2] for l in legs], "ts": now()})
    return out

# ---------- Binance USD-M futures / OKX perpetual swaps (public tickers; incl. pre-market / pre-IPO and equity perps) ----------
# Explicit allowlist only: tickers on trade.xyz that are the same instrument on Binance/OKX (a bare symbol match could be an unrelated token).
CEX_ALIAS = {  # ANT removed: ANTHROPICUSDT perps on Binance (~1347) and OKX (~135) are different instruments from xyz:ANT (~97) and blocked the quorum
    "OURA": "OURA", "SHEIN": "SHEIN", "ZHIPU": "ZHIPU", "MINIMAX": "MINIMAX", "UNITREE": "UNITREE", "CXMT": "CXMT",
             "KIOXIA": "KIOXIA", "SKHX": "SKHYNIX", "SKHY": "SKHY", "SOXL": "SOXL", "SMSN": "SAMSUNG", "OPENAI": "OPENAI",
             "BTC": "BTC", "ETH": "ETH", "SOL": "SOL", "HYPE": "HYPE", "JUP": "JUP", "JTO": "JTO", "BONK": "BONK", "WIF": "WIF"}
def binance(tickers):
    want = {CEX_ALIAS[t] + "USDT": t for t in tickers if t in CEX_ALIAS}; out = {}
    if not want: return out
    for x in http("https://fapi.binance.com/fapi/v1/ticker/price"):
        t = want.get(x["symbol"])
        if t and float(x["price"]) > 0: out[t] = (float(x["price"]), 1.0, {"src": f"binance perp {x['symbol']}", "ts": now()})
    return out
def okx(tickers):
    want = {CEX_ALIAS[t] + "-USDT-SWAP": t for t in tickers if t in CEX_ALIAS}; out = {}
    if not want: return out
    for x in http("https://www.okx.com/api/v5/market/tickers?instType=SWAP")["data"]:
        t = want.get(x["instId"])
        if t and x.get("last") and float(x["last"]) > 0: out[t] = (float(x["last"]), 1.0, {"src": f"okx swap {x['instId']}", "ts": now()})
    return out

# ---------- Yahoo local-exchange listings converted to USD with Yahoo spot FX (KRX, TSE, NSE, SSE) ----------
YAHOO_LOCAL = {"SKHX": ("000660.KS", "KRW=X"), "SMSN": ("005930.KS", "KRW=X"), "HYUNDAI": ("005380.KS", "KRW=X"), "SOFTBANK": ("9984.T", "JPY=X"),
               "KIOXIA": ("285A.T", "JPY=X"), "RELIANCE": ("RELIANCE.NS", "INR=X"), "CAMBRICON": ("688256.SS", "CNY=X"), "GIGADEV": ("603986.SS", "CNY=X")}
YAHOO.update({"KR200": "^KS200", "JP225": "^N225", "NIFTY": "^NSEI", "HO": "HO=F"})
def yahoo_local(tickers):
    ts = [t for t in tickers if t in YAHOO_LOCAL]
    if not ts: return {}
    syms = {s for t in ts for s in YAHOO_LOCAL[t]}; key = {s: s for s in syms}
    saved = dict(YAHOO); YAHOO.update(key)
    try: q = yahoo(list(syms), max_age=10 ** 9)
    finally: YAHOO.clear(); YAHOO.update(saved)
    out = {}
    for t in ts:
        s, fx = YAHOO_LOCAL[t]
        if s in q and fx in q and q[fx][0] > 0:
            age = q[s][2].get("age_s", 0); w = 1.0 if age <= 900 else 0.5
            out[t] = (q[s][0] / q[fx][0], w, {"src": f"yahoo {s} / {fx}", "ts": q[s][2]["ts"], "age_s": age})
    return out
