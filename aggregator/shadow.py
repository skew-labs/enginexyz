"""SHADOW oracle: compute aggregated prices, never post. No keys used."""
import json, time, sys, os
sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
import aggregate as A
T = json.load(open(os.path.dirname(os.path.abspath(__file__)) + "/../tickers.json"))
while True:
    t0 = time.time()
    try:
        g = A.collect(T); rep = {}
        for t in T:
            r, info = A.aggregate(t, g[t]); rep[t] = {"px": r[0] if r else None, "n": info.get("n")}
        json.dump({"t": time.time(), "rep": rep}, open("/var/lib/everytick/shadow.json.tmp", "w")); os.replace("/var/lib/everytick/shadow.json.tmp", "/var/lib/everytick/shadow.json")
        print("round ok priced", sum(1 for v in rep.values() if v["px"]), "of", len(T), flush=True)
    except Exception as e: print("round err", str(e)[:200], flush=True)
    time.sleep(max(1, 10 - (time.time() - t0)))
