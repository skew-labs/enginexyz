"""Public perp/futures tickers from centralized exchanges (no keys). Each venue -> {venue_symbol: last price}.
Symbol mapping is an explicit, verified allowlist in cex_map.json (built by `python3 cex.py build`: a venue symbol is mapped to
one of our tickers only if its base name matches (or a known alias) AND its price is within 2% of an independent reference at build time),
so an unrelated token with the same ticker can't enter the median."""
import json, os, sys, time, urllib.request
UA = {"user-agent": "Mozilla/5.0 (aggregator; devnet)"}
def http(u, t=10): return json.loads(urllib.request.urlopen(urllib.request.Request(u, headers=UA), timeout=t).read())
def binance(): return {x["symbol"]: float(x["price"]) for x in http("https://fapi.binance.com/fapi/v1/ticker/price")}
def okx(): return {x["instId"]: float(x["last"]) for x in http("https://www.okx.com/api/v5/market/tickers?instType=SWAP")["data"] if x.get("last")}
def bybit(): return {x["symbol"]: float(x["lastPrice"]) for x in http("https://api.bybit.com/v5/market/tickers?category=linear")["result"]["list"] if x.get("lastPrice")}
def gate(): return {x["contract"]: float(x["last"]) for x in http("https://api.gateio.ws/api/v4/futures/usdt/tickers") if x.get("last")}
def bitget(): return {x["symbol"]: float(x["lastPr"]) for x in http("https://api.bitget.com/api/v2/mix/market/tickers?productType=USDT-FUTURES")["data"] if x.get("lastPr")}
def kucoin(): return {x["symbol"]: float(x["lastTradePrice"]) for x in http("https://api-futures.kucoin.com/api/v1/contracts/active")["data"] if x.get("lastTradePrice")}
def mexc(): return {x["symbol"]: float(x["lastPrice"]) for x in http("https://contract.mexc.com/api/v1/contract/ticker")["data"] if x.get("lastPrice")}
VENUES = {"binance": binance, "okx": okx, "bybit": bybit, "gate": gate, "bitget": bitget, "kucoin": kucoin, "mexc": mexc}
FMT = {"binance": "{}USDT", "okx": "{}-USDT-SWAP", "bybit": "{}USDT", "gate": "{}_USDT", "bitget": "{}USDT", "kucoin": "{}USDTM", "mexc": "{}_USDT"}
ALIAS = {"ANT": ["ANTHROPIC"], "SKHX": ["SKHYNIX"], "SMSN": ["SAMSUNG"], "BTC": ["XBT"], "GOLD": ["XAU", "PAXG", "XAUT"], "SILVER": ["XAG"],
         "CL": ["WTI", "USOIL", "CL"], "BRENTOIL": ["BRENT", "UKOIL"], "NATGAS": ["NATGAS", "NG"], "COPPER": ["COPPER", "XCU"], "PLATINUM": ["XPT"], "PALLADIUM": ["XPD"],
         "SP500": ["SPX500", "SPX", "US500"], "OPENAI": ["OPENAI"]}
MAPF = os.path.join(os.path.dirname(os.path.abspath(__file__)), "cex_map.json")
MAP = json.load(open(MAPF)) if os.path.exists(MAPF) else {}
_cache = {"t": 0, "v": {}}
def snapshot(max_age=8):
    if time.time() - _cache["t"] < max_age: return _cache["v"]
    from concurrent.futures import ThreadPoolExecutor
    def one(kv):
        try: return kv[0], kv[1]()
        except Exception: return kv[0], {}
    with ThreadPoolExecutor(len(VENUES)) as ex: v = dict(ex.map(one, VENUES.items()))
    _cache.update(t=time.time(), v=v); return v
def prices(tickers):
    """{ticker: [(price, weight, meta), ...]} one point per venue that lists the verified instrument."""
    snap = snapshot(); out = {}
    for t in tickers:
        for venue, sym in MAP.get(t, {}).items():
            p = snap.get(venue, {}).get(sym)
            if p and p > 0: out.setdefault(t, []).append((p, 1.0, {"src": f"{venue} perp {sym}", "ts": time.time()}))
    return out
if __name__ == "__main__" and sys.argv[1:] == ["build"]:
    import sources as S
    rows = json.load(open(os.path.join(os.path.dirname(MAPF), "../ui/lib/markets.json")))
    xs = sorted({r["coin"] for r in rows if r["dex"] == "xyz" and not r["delisted"]}); cr = ["SOL", "BTC", "ETH", "HYPE", "JUP", "JTO", "BONK", "WIF"]
    ref = {t: v[0] for t, v in S.hyperliquid_xyz(xs).items()}; ref.update({t: v[0] for t, v in S.coinbase(cr).items()})
    if "BONK" not in ref: ref.update({t: v[0] for t, v in S.kraken(["BONK"]).items()})
    snap = snapshot(0); m = {}
    for t, rp in ref.items():
        for venue, d in snap.items():
            for base in [t] + ALIAS.get(t, []):
                sym = FMT[venue].format(base)
                if sym in d and abs(d[sym] / rp - 1) <= 0.02: m.setdefault(t, {})[venue] = sym; break
    json.dump(m, open(MAPF, "w"), indent=1, sort_keys=True)
    print({k: len(v) for k, v in snap.items()}, "mapped tickers", len(m))
