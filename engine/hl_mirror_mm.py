#!/usr/bin/env python3
"""Mirror Hyperliquid / trade.xyz L2 books onto everytick slab quotes (IX 63).
Box-local MM: existing mm.json key, public RPC via local proxy. No AWS et-live-mm.
Crypto (BTC/ETH/SOL/HYPE) -> HL main l2Book; everything else -> xyz:<BASE>.
Reloads live markets from /api/markets (or MARKETS_URL) so new listings are picked up.
"""
from __future__ import annotations
import datetime, json, os, struct, time, base64, urllib.request, urllib.error, concurrent.futures
from pathlib import Path

from solders.keypair import Keypair
from solders.pubkey import Pubkey
from solders.instruction import Instruction, AccountMeta
from solders.message import Message
from solders.transaction import Transaction
from solders.hash import Hash
from solders.compute_budget import set_compute_unit_limit, set_compute_unit_price

RPC = os.environ.get("RPC", "http://127.0.0.1:18999")
HL = "https://api.hyperliquid.xyz/info"
MARKETS_URL = os.environ.get("MARKETS_URL", "https://www.evevrytick.xyz/api/markets")
CF_RESOLVE = os.environ.get("CF_IP", "18.160.10.3")  # optional Host-via-IP helper unused; curl elsewhere
PAYER = Path(os.environ.get("PAYER", "/workspace/solana-perp/devnet-keys/mm.json"))
PROGRAM = Pubkey.from_string(os.environ.get("PROGRAM", "7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ"))
USER = Pubkey.from_string(os.environ.get("MM_USER", "DsniXAmwCjQcnoNuvwTq8EtQFtxNBdpbAaHAgPjcDJx9"))
SLAB = Pubkey.from_string(os.environ.get("SLAB", "5QNNGvBWCpQmgp1aWVoXdZeyxSj6QxeDyq7APXaKvmBw"))
LEVELS = int(os.environ.get("LEVELS", "8"))          # per side, max 8 (slab slot layout)
MAX_LEVEL_LOTS = int(os.environ.get("MAX_LEVEL_LOTS", "5000"))
MIN_LEVEL_LOTS = int(os.environ.get("MIN_LEVEL_LOTS", "1"))
PERIOD = float(os.environ.get("PERIOD", "2.0"))
RELOAD_S = float(os.environ.get("RELOAD_S", "60"))
MAIN_COINS = set(os.environ.get("MAIN_COINS", "BTC,ETH,SOL,HYPE").split(","))
MAIN_COINS.add("STRK")
INV_CAP = int(os.environ.get("INV_CAP", "50000"))
CU_LIMIT = int(os.environ.get("CU_LIMIT", "300000"))
CU_PRICE = int(os.environ.get("CU_PRICE", "1000"))
LOG = Path(os.environ.get("LOG", "/workspace/solana-perp/devnet/logs/hl_mirror_mm.log"))

def log(msg: str):
  print(f"{time.strftime('%Y-%m-%d %H:%M:%S')} {msg}", flush=True)

def rpc(method, params, timeout=8, tries=3):
  # bounded: every call <= timeout s, <= tries attempts (a 60 s x 4 retry chain stalled the whole loop for minutes, 05:01 KST)
  body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
  req = urllib.request.Request(RPC, data=body, headers={"content-type": "application/json", "connection": "close"})
  for i in range(tries):
    try:
      j = json.loads(urllib.request.urlopen(req, timeout=timeout).read())
      if "error" in j: raise RuntimeError(j["error"])
      return j["result"]
    except Exception as e:
      if i == tries - 1: raise
      time.sleep(0.4 * (i + 1))

def hl_post(body):
  req = urllib.request.Request(HL, data=json.dumps(body).encode(), headers={"content-type": "application/json"})
  return json.loads(urllib.request.urlopen(req, timeout=20).read())

def _shape_markets(data):
  ms = data["markets"] if isinstance(data, dict) else data
  return [m for m in ms if m.get("idx") is not None and m.get("fast") and m.get("market") and m.get("tickUsd") not in (None, 0)]
def fetch_markets():
  # Solator frontend (plain HTTP on et-web, Host header) when MARKETS_HTTP is set; the old site is gone.
  u = os.environ.get("MARKETS_HTTP")
  if u:
    req = urllib.request.Request(u, headers={"Host": os.environ.get("MARKETS_HOST", "solator.xyz")})
    return _shape_markets(json.loads(urllib.request.urlopen(req, timeout=60).read()))
  return _fetch_markets_legacy()
def _fetch_markets_legacy():
  # Prefer API (live list). Fall back to cached file.
  try:
    # Resolve via real CF IP when local DNS is fake (198.18.x)
    import socket
    # Try normal first
    try:
      req = urllib.request.Request(MARKETS_URL, headers={"cache-control": "no-cache"})
      raw = urllib.request.urlopen(req, timeout=25).read()
    except Exception:
      # force IP
      ip = CF_RESOLVE
      req = urllib.request.Request(
        f"https://{ip}/api/markets",
        headers={"Host": "www.evevrytick.xyz", "cache-control": "no-cache"},
      )
      import ssl
      ctx = ssl.create_default_context()
      # CF may need SNI — use curl subprocess as reliable fallback
      raise RuntimeError("use curl")
    data = json.loads(raw)
  except Exception:
    import subprocess
    out = subprocess.check_output(
      ["curl", "-m", "30", "-sS", "--resolve", f"www.evevrytick.xyz:443:{CF_RESOLVE}", MARKETS_URL],
      text=True,
    )
    data = json.loads(out)
  ms = data["markets"] if isinstance(data, dict) else data
  out = []
  for m in ms:
    if m.get("idx") is None or not m.get("fast") or not m.get("market"):
      continue
    # include NATGAS even if live=False so book mirrors HL; skip only if no tick
    if m.get("tickUsd") in (None, 0):
      continue
    out.append(m)
  return out

def hl_coin(base: str) -> str:
  return base if base in MAIN_COINS else f"xyz:{base}"

def l2_book(coin: str):
  d = hl_post({"type": "l2Book", "coin": coin})
  levels = d.get("levels")
  if not levels or len(levels) != 2:
    raise RuntimeError(f"bad l2 for {coin}: {str(d)[:120]}")
  bids = [(float(x["px"]), float(x["sz"])) for x in levels[0][:LEVELS]]
  asks = [(float(x["px"]), float(x["sz"])) for x in levels[1][:LEVELS]]
  return bids, asks

# --- book cache: HL l2Book is rate-limited (~124 books/cycle took ~55s, quotes expire after 30 slots).
# A background thread refreshes books at L2_RPS; every cycle re-anchors the cached ladder to the latest
# allMids price (one call per dex), so on-chain quotes are re-sent every PERIOD with trade.xyz shape.
import threading
L2_RPS = float(os.environ.get("L2_RPS", "4"))
BOOKS = {}; BOOK_LK = threading.Lock(); WANT = []
BOOK_FILE = Path(os.environ.get("BOOK_CACHE", "/workspace/solana-perp/devnet/logs/hl_book_cache.json"))
try: BOOKS.update({k: tuple(v) for k, v in json.loads(BOOK_FILE.read_text()).items()})
except Exception: pass
def book_worker():
  i = 0; last_dump = time.time()
  while True:
    coins = list(WANT)
    if not coins: time.sleep(1); continue
    c = coins[i % len(coins)]; i += 1
    if time.time() - last_dump > 30:
      try:
        with BOOK_LK: BOOK_FILE.write_text(json.dumps(BOOKS))
      except Exception: pass
      last_dump = time.time()
    try:
      b, a = l2_book(c)
      if b and a:
        with BOOK_LK: BOOKS[c] = (b, a, (b[0][0] + a[0][0]) / 2, time.time())
    except Exception as e:
      if "429" in str(e): time.sleep(3)
    time.sleep(1 / L2_RPS)
def all_mids():
  out = {}
  for body, pre in (({"type": "allMids"}, ""), ({"type": "allMids", "dex": "xyz"}, "")):
    try:
      for k, v in hl_post(body).items(): out[k] = float(v)
    except Exception: pass
  return out
MIDS = {}
JOINED_OLD = set(os.environ.get("JOINED_OLD", "").split(",")) if os.environ.get("JOINED_OLD") else set(json.loads(Path('/workspace/solana-perp/devnet/logs/joined_old.json').read_text()))
BH = [None, 0.0]
def bh_worker():
  while True:
    try: BH[0] = rpc("getLatestBlockhash", [{"commitment": "processed"}])["value"]["blockhash"]; BH[1] = time.time()
    except Exception: pass
    time.sleep(2.0)
MIDS_OUT = os.environ.get("MIDS_OUT", "/run/etpx/hl_mids.json")
def mids_worker():
  while True:
    m = all_mids()
    if m:
      MIDS.update(m)
      try:
        tmp = MIDS_OUT + ".tmp"
        with open(tmp, "w", encoding="utf-8") as _f:
          json.dump({"ts": round(time.time(), 3), "mids": MIDS}, _f)
        os.replace(tmp, MIDS_OUT)
      except Exception:
        pass
    time.sleep(1.0)
# everytick's own index markets: no outside book. Mid = our published index level (keeper fair file); ladder shape borrowed
# from a comparable index book (sizes rescaled to keep the same notional per level).
SYNTH = {"xyz:EVERY100": "xyz:XYZ100", "xyz:QQQ": "xyz:TQQQ", "xyz:US30": "xyz:SP500", "xyz:US2K": "xyz:SP500", "xyz:DXI": "xyz:EUR", "xyz:TWI": "xyz:KR200"}
FAIR_FILE = os.environ.get("FAIR_FILE", "/run/etpx/et_fair.json")
def synth_mid(coin):
  base = coin.split(":")[-1]
  if time.time() - os.path.getmtime(FAIR_FILE) > 15: raise RuntimeError("index price stale")
  f = json.loads(Path(FAIR_FILE).read_text()); m = (f.get("_meta") or {}).get(base)
  if base not in f or not m or m[0] > 60: raise RuntimeError("index price stale")
  return float(f[base][0])
def l2_cached(coin):
  if coin in SYNTH:
    shape = SYNTH[coin]; b, a = l2_cached(shape)
    if not b or not a: raise RuntimeError("no shape book")
    mid0 = (b[0][0] + a[0][0]) / 2; cur = synth_mid(coin); r = cur / mid0
    return [(p * r, q / r) for p, q in b], [(p * r, q / r) for p, q in a]
  with BOOK_LK: e = BOOKS.get(coin)
  if not e: return l2_book(coin) if len(BOOKS) < 3 else (_ for _ in ()).throw(RuntimeError("no book yet"))
  b, a, mid0, _ = e; cur = MIDS.get(coin)
  if not cur or mid0 <= 0: return b, a
  r = cur / mid0
  return [(p * r, q) for p, q in b], [(p * r, q) for p, q in a]

TARGET_LEVEL_USD = float(os.environ.get("TARGET_LEVEL_USD", "250000"))
MAJOR_LEVEL_USD = float(os.environ.get("MAJOR_LEVEL_USD", "500000"))
MAJORS_DEEP = {"BTC", "ETH", "SOL", "HYPE", "XRP", "GOLD", "SILVER", "US30", "US2K", "SP500", "XYZ100", "QQQ", "TWI", "DXI", "NVDA", "TSLA", "AAPL", "MSFT", "META", "AMZN", "GOOGL", "SMSN", "SKHX", "EUR", "JPY"}

def scale_sizes(sizes: list[float], sz_decimals: int, cap_lots: int = None) -> list[int]:
  """HL coin sz -> lots, preserve realistic L2 depth shape scaled to deep $250K-$500K/level liquidity."""
  if not sizes:
    return []
  cap = int(cap_lots if cap_lots is not None else MAX_LEVEL_LOTS)
  cap = max(MIN_LEVEL_LOTS, min(200_000_000, cap))
  raw = [max(0.0, s) * (10 ** sz_decimals) for s in sizes]
  mx = max(raw) if raw else 0
  if mx <= 0:
    return [0] * len(raw)
  scale = cap / mx
  min_q = max(MIN_LEVEL_LOTS, cap // 25)  # keep even top-of-book deep (>= $10K-$20K at BBO!)
  out = []
  for r in raw:
    q = int(r * scale)
    if r > 0 and q < min_q:
      q = min_q
    out.append(min(cap, q))
  return out

def item(ix: int, a: int, b: int) -> bytes:
  return struct.pack("<HII", ix & 0xFFFF, a & 0xFFFFFFFF, b & 0xFFFFFFFF)

# ---- quotes as offsets from the price (PEG=1) ----
# An absolute quote is wrong the moment the price moves, so every level of every market was re-sent every cycle: 27
# transactions each 3 seconds whether or not Hyperliquid's book had changed shape. A pegged ladder (spec::LADDER_PEG) holds
# offsets, and the program adds the oracle to them at the moment of a fill. The price moves the quotes; this bot re-sends a
# market's ladder only when its shape has drifted (DRIFT_BPS of the price on any level, SIZE_DRIFT of any size), and
# otherwise only keeps it alive: a quote is usable for 30 slots (12 s) after it was written.
# Keeping alive is a re-send of the unchanged ladder every REFRESH_S until the program has slab_touch (IX 87); with it
# (TOUCH=1) it is one small transaction for all slabs every TOUCH_S, and what takers used of a level stays used.
PEG = os.environ.get("PEG", "0") == "1"
PEG_BIAS = 1 << 31  # spec::QUOTE_PEG_BIAS: a level's price is oracle + px - PEG_BIAS
LADDER_PEG = 1      # spec::LADDER_PEG
DRIFT_BPS = float(os.environ.get("DRIFT_BPS", "1"))
SIZE_DRIFT = float(os.environ.get("SIZE_DRIFT", "0.2"))
TOUCH = os.environ.get("TOUCH", "0") == "1"
TOUCH_S = float(os.environ.get("TOUCH_S", "4"))  # three chances inside the 12 s a quote lives
PEG_SENT = {}  # symbol -> (bids, asks, time): the offsets the chain holds for it

# ---- Event-driven fill watcher + automatic TradFi off-hours/weekend spread guard ----
OFFHOURS_GUARD = os.environ.get("OFFHOURS_GUARD", "1") == "1"
TRADFI_ONLY = os.environ.get("TRADFI_ONLY", "1") == "1"
OFFHOURS_SPREAD_MULT = float(os.environ.get("OFFHOURS_SPREAD_MULT", "2.5"))
OFFHOURS_FLOOR_BPS = float(os.environ.get("OFFHOURS_FLOOR_BPS", "20.0"))
OFFHOURS_SIZE_MULT = float(os.environ.get("OFFHOURS_SIZE_MULT", "0.50"))
WEEKEND_SPREAD_MULT = float(os.environ.get("WEEKEND_SPREAD_MULT", "3.5"))
WEEKEND_FLOOR_BPS = float(os.environ.get("WEEKEND_FLOOR_BPS", "35.0"))
WEEKEND_SIZE_MULT = float(os.environ.get("WEEKEND_SIZE_MULT", "0.35"))
REGULAR_TRADFI_FLOOR_BPS = float(os.environ.get("REGULAR_TRADFI_FLOOR_BPS", "6.0"))

FILLED_DIRTY = set()      # symbols that had a real on-chain fill -> immediate requote
LAST_FILLS = {}           # fast_book pubkey -> last observed u64 fills count
LAST_REGIME = [None]
ALL_MKTS_REF = []         # shared snapshot for fill_watcher
FILL_EVENTS_TOTAL = [0]
TOUCH_TXS_TOTAL = [0]
QUOTE_TXS_TOTAL = [0]


import sys as _tf_sys
if "/opt/solator/lib" not in _tf_sys.path:
    _tf_sys.path.insert(0, "/opt/solator/lib")
from tradfi_engine import (
    tradfi_venue_regime,
    tradfi_tier_for_base,
    TRADFI_TIER_POLICY,
    PRICE_GUARD as TRADFI_PRICE_GUARD,
    telemetry_snapshot as tradfi_telemetry_snapshot,
    HIGHBETA_ISO_BASES,
)


def tradfi_regime(base=""):
  """Return (mode_name, spread_mult, floor_half_bps, size_mult) per TradFi venue in UTC."""
  if not OFFHOURS_GUARD:
    return ("regular", 1.0, REGULAR_TRADFI_FLOOR_BPS, 1.0)
  return tradfi_venue_regime(base)

def fill_watcher():
  """Poll FastBook.fills (u64 @ off 72) in lightweight batches every 3s to trigger instant post-fill requotes."""
  while True:
    try:
      snap = list(ALL_MKTS_REF)
      if snap:
        for i in range(0, len(snap), 80):
          chunk = snap[i : i + 80]
          pks = [m["fast"] for m in chunk]
          res = rpc("getMultipleAccounts", [pks, {"encoding": "base64", "dataSlice": {"offset": 72, "length": 8}, "commitment": "processed"}], timeout=6, tries=1)
          vals = (res or {}).get("value") or []
          for m, v in zip(chunk, vals):
            if not v or not v.get("data"):
              continue
            raw = base64.b64decode(v["data"][0])
            if len(raw) < 8:
              continue
            fills = struct.unpack_from("<Q", raw, 0)[0]
            fk = m["fast"]
            prev = LAST_FILLS.get(fk)
            if prev is not None and fills > prev:
              FILLED_DIRTY.add(m["symbol"])
              FILL_EVENTS_TOTAL[0] += (fills - prev)
            LAST_FILLS[fk] = fills
    except Exception:
      pass
    time.sleep(3.0)


def peg_offsets(bids, asks):
  """Tick ladders [(px, qty)] -> the same ladders with px as an offset from the price between the two best levels.
  The same number is taken from both sides, so the spread and every gap between levels are exactly what they were."""
  ref = (bids[0][0] + asks[0][0]) // 2 if bids and asks else (bids or asks)[0][0]
  return ref, [(px - ref, q) for px, q in bids], [(px - ref, q) for px, q in asks]

def peg_dirty(sym, ref, bids, asks, now):
  """Does the ladder on chain still say what this one says? No when it was never sent, when a level sits DRIFT_BPS of the
  price (never less than one tick) from where it was sent, when a size has changed by more than SIZE_DRIFT, or, without
  slab_touch, when it was written REFRESH_S ago and has to be written again to stay alive."""
  last = PEG_SENT.get(sym)
  if not last: return True
  lb, la, t = last
  if not TOUCH and now - t >= REFRESH_S: return True
  tol = max(1, round(ref * DRIFT_BPS / 1e4))
  for cur, old in ((bids, lb), (asks, la)):
    if len(cur) != len(old): return True
    for (p, q), (p0, q0) in zip(cur, old):
      if abs(p - p0) >= tol or abs(q - q0) > SIZE_DRIFT * max(q0, 1): return True
  return False

def build_items(markets_books, flags=0):
  """markets_books: list of (mkt_cfg, bids_lots[(px_int,qty)], asks_lots). flags: the ladders' flags (LADDER_PEG when the
  px are offsets)."""
  # chunks of 5 whole markets, each chunk = [their 10 set items][their 80 level items] (sets must lead): a ladder is never split
  # across two txs (a half-rewritten ladder fails ladder_ok -> BadData -> the chunk's quotes expire = empty book)
  if len(markets_books) > 5:
    out = []
    for j in range(0, len(markets_books), 5): out += build_items(markets_books[j:j + 5], flags)
    return out
  sets, quotes = [], []
  for m, bids, asks in markets_books:
    idx = int(m["idx"])
    for side in (0, 1):
      lad = (idx << 1) | side
      # flags 0: absolute prices (and a leftover peg is switched off). LADDER_PEG: the px below are offsets. FRESH stays 0:
      # the ladder follows the market's oracle, and the book's signed price when a taker brings one.
      sets.append(item(0xC000 | lad, INV_CAP, flags))
    for side, book in ((0, bids), (1, asks)):
      for l in range(LEVELS):
        ix = (idx << 4) | (side << 3) | l
        if l < len(book):
          px, qty = book[l]
          quotes.append(item(ix, int(px), int(qty)))
        else:
          quotes.append(item(ix, 1, 0))  # clear unused level
  return sets + quotes

LAST_SENT = {}; SKIPPED = [0]; REFRESH_S = float(os.environ.get("REFRESH_S", "6")); SEND_DEADLINE = float(os.environ.get("SEND_DEADLINE", "12"))
SEND_URL = os.environ.get("SEND_URL", "https://www.evevrytick.xyz/tx")  # et-web txsend (TPU fan-out), same path the site uses
def send_raw(raw):
  # dual path: a dropped tx lets the slab quotes age past the 30-slot TTL (empty book); fan the same signed tx to the
  # local RPC proxy too (same signature, idempotent), so one lossy path no longer expires a market's quotes.
  if os.environ.get("DUAL_SEND", "1") == "1":
    threading.Thread(target=lambda: _try(lambda: rpc("sendTransaction", [raw, {"encoding": "base64", "skipPreflight": True, "maxRetries": 3}], 5, 1)), daemon=True).start()
  return _send_web(raw)
def _try(f):
  try: return f()
  except Exception: return None
def _send_web(raw):
  body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": "sendTransaction", "params": [raw, {"encoding": "base64", "skipPreflight": True, "preflightCommitment": "processed"}]}).encode()
  try:
    j = json.loads(urllib.request.urlopen(urllib.request.Request(SEND_URL, data=body, headers={"content-type": "application/json"}), timeout=5).read())
    if "result" in j: return j["result"]
  except Exception: pass
  return rpc("sendTransaction", [raw, {"encoding": "base64", "skipPreflight": True, "preflightCommitment": "processed"}], 5, 1)
def send_ixs(kp: Keypair, ixs, bh: Hash):
  msg = Message.new_with_blockhash(ixs, kp.pubkey(), bh)
  tx = Transaction.new_unsigned(msg)
  tx.sign([kp], bh)
  raw = base64.b64encode(bytes(tx)).decode()
  return send_raw(raw)

def slab_kill(kp, bh, on: int):
  ix = Instruction(PROGRAM, bytes([67, on & 1]), [
    AccountMeta(kp.pubkey(), True, False),
    AccountMeta(SLAB, False, True),
  ])
  return send_ixs(kp, [ix], bh)

MAKERS_FILE = Path(os.environ.get("MAKERS", "/workspace/solana-perp/devnet-keys/mm_makers.json"))
def slab_map():
  """base -> slab. Markets joined via makers.py live in their group's slab; the original listings use SLAB."""
  try:
    st = json.loads(MAKERS_FILE.read_text()); return {b: Pubkey.from_string(g["slab"]) for g in st["groups"] for b in g["markets"]}
  except Exception: return {}
def all_slabs(joined_old):
  return list(dict.fromkeys(list(slab_map().values()) + ([SLAB] if joined_old else [])))
def slab_touch(kp, bh, slabs):
  """Keep-alive (IX 87): stamps every live quote of these slabs with the current slot, writes nothing else."""
  ix = Instruction(PROGRAM, bytes([87]), [AccountMeta(kp.pubkey(), True, False)] + [AccountMeta(s, False, True) for s in slabs])
  return send_ixs(kp, [set_compute_unit_limit(20_000 + 15_000 * len(slabs)), set_compute_unit_price(CU_PRICE), ix], bh)
def send_quotes_multi(kp, books, bh, joined_old, flags=0):
  smap = slab_map(); by = {}
  for mb in books:
    b = mb[0]["base"]; sl = smap.get(b) or (SLAB if b in joined_old else None)
    if sl is not None: by.setdefault(sl, []).append(mb)
  sigs, errs = [], 0
  for sl, bk in by.items():
    s2, e2 = send_quotes(kp, build_items(bk, flags), bh, sl); sigs += s2; errs += e2
  return sigs, errs
def send_quotes(kp, items, bh, slab=None):
  slab = slab or SLAB
  # chunk 90 items per slab_quote
  sigs, errs = [], 0
  now = time.time(); todo = []
  for o in range(0, len(items), 90):
    # unchanged chunk (same 5 markets, same levels) re-sent at most every REFRESH_S: quotes expire after 30 slots (~12 s),
    # so an idle market is still re-stamped well inside the TTL while ~half the per-cycle txs (fees) are saved
    k = (str(slab), b"".join(items[o:o + 90])); last = LAST_SENT.get(k)
    if last and now - last < REFRESH_S: SKIPPED[0] += 1; continue
    todo.append(o)
  def one(o):
    chunk = items[o:o + 90]
    data = bytes([63]) + b"".join(chunk)
    ixs = [
      set_compute_unit_limit(CU_LIMIT),
      set_compute_unit_price(CU_PRICE),
      Instruction(PROGRAM, data, [
        AccountMeta(kp.pubkey(), True, False),
        AccountMeta(slab, False, True),
      ]),
    ]
    try:
      return send_ixs(kp, ixs, bh), None
    except Exception as e:
      return None, e
  ex = concurrent.futures.ThreadPoolExecutor(max_workers=8)
  futs = {ex.submit(one, o): o for o in todo}
  done, pend = concurrent.futures.wait(futs, timeout=SEND_DEADLINE)
  ex.shutdown(wait=False, cancel_futures=True)
  for f in done:
    sig, e = f.result()
    if e is None: sigs.append(sig); LAST_SENT[(str(slab), b"".join(items[futs[f]:futs[f] + 90]))] = now
    else: errs += 1; log(f"send_err {str(e)[:160]}")
  if pend: errs += len(pend); log(f"send_deadline {len(pend)} chunks unsent after {SEND_DEADLINE}s")
  if len(LAST_SENT) > 2000: LAST_SENT.clear()
  return sigs, errs

def to_ticks(px: float, tick_usd: float) -> int:
  if tick_usd <= 0:
    return max(1, int(round(px)))
  return max(1, int(round(px / tick_usd)))

def prepare_market(m):
  coin = hl_coin(m["base"])
  try:
    bids, asks = l2_cached(coin)
  except Exception as e:
    return m, None, str(e)
  tick = float(m["tickUsd"])
  szdec = int(m.get("szDecimals") or 0)
  mid_px = (bids[0][0] + asks[0][0]) / 2.0 if (bids and asks) else (bids[0][0] if bids else (asks[0][0] if asks else 0.0))
  px_ticks = max(1, to_ticks(mid_px, tick)) if mid_px > 0 else 1000
  is_crypto = m.get("base") in MAIN_COINS
  reg_mode, sp_mult, fl_bps, sz_mult = ("crypto_24x7", 1.0, 0.0, 1.0) if is_crypto else tradfi_regime(m.get("base", ""))
  tgt_usd = (MAJOR_LEVEL_USD if m.get("base") in MAJORS_DEEP else TARGET_LEVEL_USD) * sz_mult
  # 1 lot notional = 1e-6 * px_ticks USD -> cap_lots = tgt_usd * 1e6 / px_ticks
  cap_lots = max(MAX_LEVEL_LOTS, min(200_000_000, int(tgt_usd * 1_000_000 / px_ticks)))
  b_lots = scale_sizes([s for _, s in bids], szdec, cap_lots)
  a_lots = scale_sizes([s for _, s in asks], szdec, cap_lots)
  b_out = [(to_ticks(px, tick), q) for (px, _), q in zip(bids, b_lots)]
  a_out = [(to_ticks(px, tick), q) for (px, _), q in zip(asks, a_lots)]
  # Apply automatic TradFi off-hours / weekend spread widening symmetrically around mid
  if TRADFI_ONLY and is_crypto:
    return m, None, "skipped_crypto_phoenix"
  if not is_crypto and b_out and a_out and (sp_mult > 1.0 or fl_bps > 0.0):
    mid_t = (b_out[0][0] + a_out[0][0]) // 2
    min_half = max(1, int(round(mid_t * fl_bps / 10000.0)))
    cur_half = max(1, (a_out[0][0] - b_out[0][0]) // 2)
    want_half = max(min_half, int(round(cur_half * sp_mult)))
    extra = max(0, want_half - cur_half)
    if extra > 0 or sp_mult > 1.0:
      b0_px = b_out[0][0]
      a0_px = a_out[0][0]
      b_new = []
      for i, (px, q) in enumerate(b_out):
        step_out = max(i, int(round((b0_px - px) * sp_mult)))
        b_new.append((max(1, mid_t - want_half - step_out), q))
      a_new = []
      for i, (px, q) in enumerate(a_out):
        step_out = max(i, int(round((px - a0_px) * sp_mult)))
        a_new.append((max(1, mid_t + want_half + step_out), q))
      b_out, a_out = b_new, a_new
  # Coarser ticks than HL can lock/cross — enforce 1-tick spread + monotonic ladders
  if b_out and a_out and a_out[0][0] <= b_out[0][0]:
    a_out[0] = (b_out[0][0] + 1, a_out[0][1])
  for i in range(1, len(b_out)):
    if b_out[i][0] >= b_out[i-1][0]:
      b_out[i] = (b_out[i-1][0] - 1, b_out[i][1])
  for i in range(1, len(a_out)):
    if a_out[i][0] <= a_out[i-1][0]:
      a_out[i] = (a_out[i-1][0] + 1, a_out[i][1])
  b_out = [(max(1, px), q) for px, q in b_out]
  a_out = [(max(1, px), q) for px, q in a_out]
  return m, (b_out, a_out), None

def main():
  kp = Keypair.from_bytes(bytes(json.loads(PAYER.read_text())))
  log(f"start payer={kp.pubkey()} levels={LEVELS} period={PERIOD}s main={sorted(MAIN_COINS)} peg={PEG} touch={TOUCH}")
  markets = fetch_markets()
  log(f"markets {len(markets)}: {', '.join(m['symbol'] for m in markets[:8])}...")
  last_reload = time.time()
  n = 0
  touched = [0.0]  # when the keep-alive last went out
  # ensure unkill
  try:
    bh = Hash.from_string(rpc("getLatestBlockhash", [{"commitment": "processed"}])["value"]["blockhash"])
    sig = slab_kill(kp, bh, 0)
    log(f"unkill {sig}")
  except Exception as e:
    log(f"unkill_err {e}")

  ALL_MKTS_REF[:] = markets
  threading.Thread(target=book_worker, daemon=True).start(); threading.Thread(target=mids_worker, daemon=True).start(); threading.Thread(target=bh_worker, daemon=True).start(); threading.Thread(target=fill_watcher, daemon=True).start()
  while True:
    t0 = time.time()
    try:
      if time.time() - last_reload > RELOAD_S:
        markets = fetch_markets()
        ALL_MKTS_REF[:] = markets
        last_reload = time.time()
        log(f"reload markets={len(markets)}")

      WANT[:] = list(dict.fromkeys(SYNTH.get(hl_coin(m["base"]), hl_coin(m["base"])) for m in markets))
      t1 = time.time()
      books, fails = [], []
      with concurrent.futures.ThreadPoolExecutor(max_workers=16) as ex:
        futs = [ex.submit(prepare_market, m) for m in markets]
        try: it = list(concurrent.futures.as_completed(futs, timeout=15))
        except concurrent.futures.TimeoutError: it = [f for f in futs if f.done()]; log("prep_deadline")
        for fut in it:
          m, book, err = fut.result()
          if err:
            fails.append((m["symbol"], err))
          else:
            bids, asks = book
            books.append((m, bids, asks))

      if not books:
        log(f"no books fails={fails[:3]}")
        time.sleep(PERIOD)
        continue

      items = [] if PEG else build_items(books); t2 = time.time()
      bh = Hash.from_string(BH[0] if BH[0] and time.time() - BH[1] < 40 else rpc("getLatestBlockhash", [{"commitment": "processed"}])["value"]["blockhash"])
      t3 = time.time()
      if PEG:
        cur_reg = tradfi_regime("NVDA")[0] + "|" + tradfi_regime("GOLD")[0] + "|" + tradfi_regime("EUR")[0] + "|" + tradfi_regime("SMSN")[0]
        reg_flipped = LAST_REGIME[0] is not None and LAST_REGIME[0] != cur_reg
        if reg_flipped:
          log(f"tradfi_regime_switch {LAST_REGIME[0]} -> {cur_reg}: forcing TradFi requote")
        LAST_REGIME[0] = cur_reg
        # Event-driven: only rewrite ladders on real fill, regime switch, or large shape drift; otherwise rely on LADDER_PEG + slab_touch!
        dirty = []
        filled_now = set(FILLED_DIRTY)
        FILLED_DIRTY.difference_update(filled_now)
        for m, bids, asks in books:
          if not bids and not asks: continue
          ref, pb, pa = peg_offsets(bids, asks)
          sym = m["symbol"]
          force = (sym in filled_now) or (reg_flipped and m.get("base") not in MAIN_COINS)
          if force or peg_dirty(sym, ref, pb, pa, t3):
            dirty.append((m, pb, pa))
        send = [(m, [(PEG_BIAS + p, q) for p, q in pb], [(PEG_BIAS + p, q) for p, q in pa]) for m, pb, pa in dirty]
        sigs, errs = send_quotes_multi(kp, send, bh, JOINED_OLD, LADDER_PEG) if send else ([], 0)
        QUOTE_TXS_TOTAL[0] += len(sigs)
        if not errs:
          for m, pb, pa in dirty: PEG_SENT[m["symbol"]] = (pb, pa, t3)
        else:
          FILLED_DIRTY.update(filled_now)
        if TOUCH and t3 - touched[0] >= TOUCH_S:
          try:
            slab_touch(kp, bh, all_slabs(JOINED_OLD))
            touched[0] = t3
            TOUCH_TXS_TOTAL[0] += 1
          except Exception as e: errs += 1; log(f"touch_err {str(e)[:160]}")
        items = [None] * (18 * len(send))  # for the log line: what was written this round (2 settings + 16 levels a market)
      else:
        sigs, errs = send_quotes_multi(kp, books, bh, JOINED_OLD)
      t4 = time.time()
      n += 1
      # sample tops for log
      sample = []
      for m, bids, asks in books:
        if m["symbol"] in ("BTC-USDC", "ETH-USDC", "SOL-USDC", "NVDA-USDC", "TSLA-USDC"):
          sample.append(f"{m['symbol']}:b{bids[0] if bids else None}/a{asks[0] if asks else None}")
      if n % 3 == 1 or errs:
        log(f"cycle={time.time()-t0:.1f}s regime={tradfi_regime('NVDA')[0]}/{tradfi_regime('GOLD')[0]}/{tradfi_regime('EUR')[0]} mkts={len(books)} q_txs={len(sigs)} tot_q={QUOTE_TXS_TOTAL[0]} tot_touch={TOUCH_TXS_TOTAL[0]} fill_ev={FILL_EVENTS_TOTAL[0]} err={errs} { ' '.join(sample) }")
        if fails[:3]:
          log(f"hl_fail {fails[:3]}")
    except Exception as e:
      log(f"loop_err {e}")
      time.sleep(1)
    el = time.time() - t0
    time.sleep(max(0.2, PERIOD - el))

if __name__ == "__main__":
  main()
