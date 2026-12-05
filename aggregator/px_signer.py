"""Price signer: signs the oracle keeper's consensus price for each fast book as everytick's 64-byte fast_px_message (market,
px in price units, slot, ms clock) whenever it changes, and at least every HEARTBEAT_MS, and keeps the last RING per book in a
tmpfs file for takers and makers to attach (ed25519_ix before take_fast / fast_px_push). A book takes these prices once its
admin sets this key (fast_signer). Env: KEY (signer keypair file), FAIR (keeper FAIR_OUT file), STATE (devnet state.json),
MARKETS (names), RPC, WS, OUT, HEARTBEAT_MS, RING. Never prints keys."""
import os, sys, json, time, base64, asyncio, threading, urllib.request
sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "sdk", "py")); import everytick as et
from solders.keypair import Keypair
import websockets
E = os.environ.get
kp = Keypair.from_bytes(bytes(json.load(open(E("KEY"))))); FAIR = E("FAIR", "/dev/shm/et_fair.json"); OUT = E("OUT", "/dev/shm/et_fastpx.json")
RPC, WS = E("RPC", "http://127.0.0.1:8898"), E("WS", "wss://api.devnet.solana.com"); HB, RING = int(E("HEARTBEAT_MS", "200")) / 1e3, int(E("RING", "64"))
# a fair price older than this is never (re)signed: a stalled keeper must not keep fresh-only ladders filling at an old price
FAIR_MAX_AGE = float(E("FAIR_MAX_AGE_MS", "400")) / 1e3
# ... and the data behind it must itself be fresh and come from at least MIN_FAST live fast venues (the keeper rewrites FAIR every
# 100 ms even when its sources have stopped, so the file's age alone proves nothing)
DATA_MAX_AGE = float(E("DATA_MAX_AGE_MS", "1500")) / 1e3; MIN_FAST = int(E("MIN_FAST", "2"))
SLOT_SILENT_MAX = float(E("SLOT_SILENT_S", "3"))  # no slot notification for this long: stop signing (slot would be a guess)
st = json.load(open(E("STATE", "/data/et/devnet/state.json"))); names = E("MARKETS", "BTC").split(",")
def rpc(m, p): return json.load(urllib.request.urlopen(urllib.request.Request(RPC, json.dumps({"jsonrpc": "2.0", "id": 1, "method": m, "params": p}).encode(), {"content-type": "application/json"}), timeout=5))["result"]
mk = [st["markets"][n]["accounts"]["market"] for n in names]
raw = [base64.b64decode(x["data"][0]) for x in rpc("getMultipleAccounts", [mk, {"encoding": "base64"}])["value"]]
# the program's conversion: oracle price (1e-8 USD, expo -8) * px_mul / px_div, truncated
scale = {n: (int.from_bytes(b[264:272], "little", signed=True), int.from_bytes(b[272:280], "little", signed=True)) for n, b in zip(names, raw)}
SLOT = {"s": rpc("getSlot", [{"commitment": "processed"}]), "t": time.time()}
async def slots():
    while True:
        try:
            async with websockets.connect(WS, ping_interval=20, **({'local_addr': (os.environ['WS_SRC'], 0)} if os.environ.get('WS_SRC') else {})) as w:
                await w.send(json.dumps({"jsonrpc": "2.0", "id": 1, "method": "slotSubscribe"}))
                async for m in w:
                    v = json.loads(m).get("params", {}).get("result")
                    if v: SLOT["s"] = max(SLOT["s"], v["slot"]); SLOT["t"] = time.time()
        except Exception as e: print("ws", repr(e)[:80], flush=True); await asyncio.sleep(1)
threading.Thread(target=lambda: asyncio.run(slots()), daemon=True).start()
RATE = {"ms": float(E("SLOT_MS", "400")), "s0": SLOT["s"], "t0": SLOT["t"]}
def slot_now():  # websocket slot, carried forward at the measured slot time (400 ms devnet, ~200 ms after Alpenglow) if notifications pause
    if SLOT["s"] - RATE["s0"] >= 50: RATE["ms"] = max(50.0, (SLOT["t"] - RATE["t0"]) * 1000 / (SLOT["s"] - RATE["s0"])); RATE["s0"], RATE["t0"] = SLOT["s"], SLOT["t"]
    if time.time() - SLOT["t"] > SLOT_SILENT_MAX: return None  # never extrapolate far: a slot running ahead widens a taker's choice
    return SLOT["s"] + min(8, max(0, int((time.time() - SLOT["t"]) * 1000 / RATE["ms"]) - 1))
ring = {m: [] for m in mk}; last = {m: (0, 0.0) for m in mk}; mt = 0; n = 0
print(json.dumps({"signer": str(kp.pubkey()), "books": names}), flush=True)
while True:
    try:
        t = os.stat(FAIR).st_mtime; now = time.time(); fair = None
        if t != mt or any(now - last[m][1] >= HB for m in mk): fair = json.load(open(FAIR)); mt = t
        if fair and now - max(t, float(fair.get("t", t)) if isinstance(fair, dict) else t) > FAIR_MAX_AGE: fair = None  # stale: sign nothing
        if fair:
            out = False
            meta = fair.get("_meta", {})
            for nme, m in zip(names, mk):
                tk = nme if nme in fair else nme.split(":")[-1]  # FAIR is keyed by ticker, state by market name (xyz:GOLD)
                v = fair.get(tk); v = v[0] if isinstance(v, list) else v
                if not v: continue
                md = meta.get(tk)
                if md is None or md[0] > DATA_MAX_AGE or md[1] < MIN_FAST: continue  # stale or thin data: sign nothing
                mul, div = scale[nme]; px = int(round(float(v) * 1e8)) * mul // div
                if px == last[m][0] and now - last[m][1] < HB: continue
                s, ts = slot_now(), int(now * 1000)
                if s is None: continue
                msg = et.fast_px_message(m, px, s, ts)
                ring[m] = (ring[m] + [[px, s, ts, bytes(kp.sign_message(msg)).hex()]])[-RING:]; last[m] = (px, now); out = True; n += 1
            if out:
                json.dump({"signer": str(kp.pubkey()), "t": now, "books": ring}, open(OUT + ".tmp", "w")); os.replace(OUT + ".tmp", OUT)
                if n % 500 == 1: print(json.dumps({"signed": n, "slot": slot_now()}), flush=True)
    except Exception as e: print("err", repr(e)[:120], flush=True); time.sleep(0.5)
    time.sleep(0.01)
