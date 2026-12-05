"""Own-oracle aggregator. Fetch -> outlier-reject -> liquidity/quality-weighted median -> confidence.
python3 aggregate.py --dry  prints the current aggregate per asset (prices are public; nothing secret)."""
import json, sys, time, statistics
import sources as S, cex as X
CRYPTO = {"SOL", "STRK", "BTC", "ETH", "HYPE", "JUP", "JTO", "BONK", "WIF"}
TOL = {"crypto": 0.01, "fx": 0.005, "default": 0.02}
# Two sources only: they must agree this closely (a single thin venue can't set or halt the price), else nothing is posted.
TOL2 = {"crypto": 0.003, "fx": 0.002, "default": 0.01}
UNI_MAX_W = 0.5  # on-chain pool price: its liquidity weight is attacker-inflatable (balanceOf), so it never dominates
FX = {"EUR", "GBP", "JPY", "KRW"}
MIN_SOURCES = 2
TOL2_T = {"ANT": 0.03}
# trade.xyz pre-IPO perps with no second public venue: post the xyz deployer oracle (oraclePx) alone; the xyz mark
# carries the perp premium (ANT mark ~3.7% over oracle, 07 Nov) and blocked the 2-source rule. value = fixed conf fraction.
ORACLE_ONLY = {"ANT": 0.004}
YAHOO_SINGLE = {"QQQ": 0.002, "US30": 0.002, "US2K": 0.002, "DXI": 0.002, "TWI": 0.003}
def kind(t): return "crypto" if t in CRYPTO else "fx" if t in FX else "default"
def collect(tickers):
    xyz = [t for t in tickers if t not in CRYPTO]; cr = [t for t in tickers if t in CRYPTO]; got = {t: [] for t in tickers}
    fetchers = [lambda: S.hyperliquid_xyz(xyz), lambda: S.yahoo(tickers), lambda: S.ticking(cr), lambda: S.coinbase(cr + ["ETH"]),
                lambda: S.kraken(cr), lambda: S.hyperliquid_main(cr), 
                lambda: S.yahoo_local(tickers)]
    eth = None
    for f in fetchers:
        try: r = f()
        except Exception as e: r = {}
        for t, v in r.items():
            if t == "ETH" and "coinbase" in v[2].get("src", ""): eth = v[0]
            if t in got and not (t == "ETH" and "ETH" not in cr and "coinbase" in v[2].get("src", "")): got[t].append(v)
    try:
        for t, pts in X.prices(tickers).items(): got[t].extend(pts)
    except Exception: pass
    for t in tickers:  # a closed-market quote (Yahoo, last trade > 15 min old) is left out when >= 2 live 24/7 venues price the asset
        live = [v for v in got[t] if not (v[2].get("src", "").startswith("yahoo") and v[2].get("age_s", 0) > 900)]
        if len(live) >= MIN_SOURCES: got[t] = live
    try:
        for t, v in S.uniswap([t for t in tickers if t in S.UNI], {"ETH": eth}).items(): got[t].append(v)
    except Exception: pass
    return got
def wmedian(pts):
    """Weighted median; when the cumulative weight lands exactly on half, the mean of the two straddling points
    (an even split must not pick the lower side)."""
    pts = sorted(pts); W = sum(w for _, w in pts); c = 0
    for i, (p, w) in enumerate(pts):
        c += w
        if abs(c - W / 2) <= 1e-12 * W and i + 1 < len(pts): return (p + pts[i + 1][0]) / 2
        if c > W / 2: return p
    return pts[-1][0]
def aggregate(t, pts):
    if not pts: return None, {"reason": "no sources"}
    if t in ORACLE_ONLY:
        o = [(p, w, m) for p, w, m in pts if m.get("src") == "hyperliquid-xyz oraclePx"]
        if not o: return None, {"reason": "no xyz oraclePx"}
        px = o[0][0]; return (px, px * ORACLE_ONLY[t]), {"n": 1, "used": [f"hyperliquid-xyz oraclePx={px:.6g}"], "rejected": []}
    med = statistics.median(p for p, _, _ in pts); tol = TOL[kind(t)]
    keep = [(p, w, m) for p, w, m in pts if abs(p / med - 1) <= tol]; rej = [m["src"] for p, w, m in pts if abs(p / med - 1) > tol]
    keep = [(p, min(w, UNI_MAX_W) if m.get("src", "").startswith("uniswap") else w, m) for p, w, m in keep]
    if len(keep) < MIN_SOURCES:
        if t in YAHOO_SINGLE and keep:
            px = keep[0][0]; return (px, px * YAHOO_SINGLE[t]), {"n": 1, "used": [f"{keep[0][2].get('src', 'yahoo')}={px:.6g}"], "rejected": rej}
        return None, {"reason": f"only {len(keep)} agreeing source(s)", "rejected": rej, "sources": [m["src"] for _, _, m in pts]}
    # HL-only pre-IPO tickers (oracle vs mark of the same xyz perp) routinely sit ~1-2% apart
    if len(keep) == 2 and abs(keep[0][0] / keep[1][0] - 1) > TOL2_T.get(t, TOL2[kind(t)]):
        return None, {"reason": "two sources disagree", "sources": [f"{m['src']}={p:.6g}" for p, _, m in keep]}
    px = wmedian([(p, w) for p, w, _ in keep])
    mad = wmedian([(abs(p - px), w) for p, w, _ in keep])
    lo, hi = min(p for p, _, _ in keep), max(p for p, _, _ in keep)
    ps = sorted(p for p, _, _ in keep)
    if len(ps) >= 4: lo, hi = ps[1], ps[-2]  # >= 4 agreeing venues: one extreme print per side (basis/contract-month venue) doesn't set conf
    conf = max(mad, (hi - lo) / 2, px * 0.0002)  # >= half the agreeing-source spread, floor 2 bps
    return (px, conf), {"n": len(keep), "used": [f"{m['src']}={p:.6g} w{w:.2f}" for p, w, m in keep], "rejected": rej}
if __name__ == "__main__":
    tick = sys.argv[2:] or ["SOL", "EUR", "GBP", "JPY", "KRW", "GOLD", "SILVER", "TSLA", "NVDA", "AAPL", "CL", "SP500", "XYZ100"]
    g = collect(tick)
    for t in tick:
        r, info = aggregate(t, g[t]); print(t, f"{r[0]:.6g} ±{r[1]:.3g}" if r else "NO POST", json.dumps(info)[:400])
