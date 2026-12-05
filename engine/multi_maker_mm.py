#!/usr/bin/env python3
"""Concurrent multi-maker quoting engine with dynamic volatility spreads."""
import base64
from collections import deque
import json
import math
import os
import random
import struct
import sys
import threading
import time
import urllib.request
from pathlib import Path

from solders.compute_budget import set_compute_unit_limit, set_compute_unit_price
from solders.hash import Hash
from solders.instruction import AccountMeta, Instruction
from solders.keypair import Keypair
from solders.pubkey import Pubkey
from solders.transaction import Transaction

RPC_READ = os.environ.get("RPC", "http://127.0.0.1:8898")
RPC_SEND = os.environ.get("SEND_URL", "http://127.0.0.1:8897")
STATE_PATH = Path(os.environ.get("STATE_JSON", "state.json"))
MULTI_PATH = Path(os.environ.get("MULTI_JSON", "multi_makers.json"))
FAIR_PATH = Path(os.environ.get("FAIR_FILE", "/run/etpx/et_fair.json"))
COMP_PATH = Path(os.environ.get("COMP_FILE", "/run/etpx/tradfi_composite.json"))
TELEMETRY_PATH = Path(os.environ.get("VAULT_MM_TELEMETRY", "/run/etpx/tradfi_vault_mm.json"))

PEG_BIAS = 1 << 31
LADDER_PEG = 1
LEVELS = 8
INV_CAP = 500_000_000
IX_SLAB_QUOTE = 63
IX_SLAB_TOUCH = 87

TOUCH_S = float(os.environ.get("TOUCH_S", "5.0"))
PRICE_DRIFT_PCT = float(os.environ.get("PRICE_DRIFT_PCT", "0.0005"))
VOL_DRIFT_BPS = float(os.environ.get("VOL_DRIFT_BPS", "0.8"))
OFFHOURS_GUARD = os.environ.get("OFFHOURS_GUARD", "1") == "1"
TRADFI_ONLY = os.environ.get("TRADFI_ONLY", "0") == "1"

CRYPTO_COINS = {"BTC", "ETH", "SOL", "HYPE", "XRP"}

_ENGINE_DIR = str(Path(__file__).resolve().parent)
if _ENGINE_DIR not in sys.path:
    sys.path.insert(0, _ENGINE_DIR)
from tradfi_engine import (
    PRICE_GUARD as TRADFI_PRICE_GUARD,
    tradfi_venue_regime,
)

# Staggered ladder profiles covering inner, mid-spread, and deep backstop tiers.
STRATEGIES = {
    "tight": {
        "spreads_bps": [5.0, 9.0, 14.0, 20.0, 28.0, 38.0, 50.0, 65.0],
        "usd_lvls":    [25_000, 42_000, 68_000, 98_000, 135_000, 175_000, 215_000, 260_000],
        "breathe_s": 8.0,
        "phase": 0.0,
    },
    "vault_core": {
        "spreads_bps": [5.0, 9.0, 14.0, 20.0, 28.0, 38.0, 50.0, 65.0],
        "usd_lvls":    [28_000, 46_000, 72_000, 105_000, 145_000, 185_000, 230_000, 275_000],
        "breathe_s": 8.0,
        "phase": 0.6,
    },
    "skew": {
        "spreads_bps": [12.0, 22.0, 34.0, 48.0, 66.0, 88.0, 115.0, 148.0],
        "usd_lvls":    [65_000, 105_000, 155_000, 215_000, 280_000, 345_000, 410_000, 480_000],
        "breathe_s": 10.5,
        "phase": 1.4,
    },
    "vault_spread": {
        "spreads_bps": [12.0, 22.0, 34.0, 48.0, 66.0, 88.0, 115.0, 148.0],
        "usd_lvls":    [70_000, 112_000, 165_000, 225_000, 295_000, 360_000, 425_000, 500_000],
        "breathe_s": 10.5,
        "phase": 2.1,
    },
    "deep": {
        "spreads_bps": [30.0, 52.0, 78.0, 110.0, 150.0, 200.0, 260.0, 340.0],
        "usd_lvls":    [160_000, 250_000, 350_000, 460_000, 580_000, 700_000, 820_000, 950_000],
        "breathe_s": 13.0,
        "phase": 3.0,
    },
    "vault_deep": {
        "spreads_bps": [30.0, 52.0, 78.0, 110.0, 150.0, 200.0, 260.0, 340.0],
        "usd_lvls":    [175_000, 265_000, 370_000, 485_000, 610_000, 735_000, 860_000, 990_000],
        "breathe_s": 13.0,
        "phase": 3.7,
    },
}

st = json.load(open(STATE_PATH))
PID = Pubkey.from_string(st["program"])

BH_LOCK = threading.Lock()
BH_CACHE = [None, 0.0]

FILL_LOCK = threading.Lock()
FILL_GENERATION = [0]
LAST_FILLS = {}

GUARD_LOCK = threading.Lock()
TELEM_LOCK = threading.Lock()
MAKER_STATS = {}


class VolTracker:
    """Thread-safe 60-sample rolling realized volatility and momentum estimator."""

    def __init__(self, maxlen: int = 60):
        self.lock = threading.Lock()
        self.samples = {}
        self.ewma_vol = {}
        self.ewma_mom = {}
        self.maxlen = maxlen

    def update_from_fair(self, fair: dict, comp: dict):
        now = time.time()
        with self.lock:
            for ticker, px in fair.items():
                if px <= 0:
                    continue
                dq = self.samples.get(ticker)
                if dq is None:
                    dq = deque(maxlen=self.maxlen)
                    self.samples[ticker] = dq
                    dq.append((now, px))
                    self.ewma_vol[ticker] = 1.8
                    self.ewma_mom[ticker] = 0.0
                    continue
                last_ts, last_px = dq[-1]
                if now - last_ts < 0.8:
                    continue
                dq.append((now, px))
                ret_bps = ((px - last_px) / last_px) * 10_000.0 if last_px > 0 else 0.0
                abs_r = min(60.0, abs(ret_bps))
                prev_v = self.ewma_vol.get(ticker, 1.8)
                self.ewma_vol[ticker] = 0.82 * prev_v + 0.18 * max(1.0, abs_r * 1.4)
                prev_m = self.ewma_mom.get(ticker, 0.0)
                self.ewma_mom[ticker] = 0.72 * prev_m + 0.28 * max(-25.0, min(25.0, ret_bps))

            for ticker, meta in comp.items():
                if not isinstance(meta, dict):
                    continue
                o_px = float(meta.get("oracle") or 0.0)
                c_ref = float(meta.get("close_ref") or 0.0)
                if o_px > 0 and c_ref > 0:
                    dev_bps = min(40.0, abs((o_px - c_ref) / c_ref) * 10_000.0)
                    prev_v = self.ewma_vol.get(ticker, 1.8)
                    self.ewma_vol[ticker] = max(prev_v, 1.5 + 0.18 * dev_bps)

    def metrics(self, ticker: str):
        with self.lock:
            vol_bps = float(self.ewma_vol.get(ticker, 1.8))
            mom_bps = float(self.ewma_mom.get(ticker, 0.0))
        vol_mult = max(0.85, min(3.25, 0.85 + vol_bps / 7.5))
        skew_bps = max(-8.0, min(8.0, mom_bps * 0.35))
        return vol_bps, vol_mult, skew_bps


VOL = VolTracker()


def tradfi_regime(base: str = ""):
    if not OFFHOURS_GUARD:
        return ("regular", 1.0, 5.5, 1.0)
    return tradfi_venue_regime(base)


def rpc(method, params, url=RPC_READ, timeout=6.0):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": method, "params": params}).encode()
    req = urllib.request.Request(url, body, {"content-type": "application/json"})
    return json.loads(urllib.request.urlopen(req, timeout=timeout).read())


def get_bh():
    with BH_LOCK:
        if BH_CACHE[0] and time.time() - BH_CACHE[1] < 8.0:
            return BH_CACHE[0]
    j = rpc("getLatestBlockhash", [{"commitment": "confirmed"}])
    bh = j["result"]["value"]["blockhash"]
    with BH_LOCK:
        BH_CACHE[0] = bh
        BH_CACHE[1] = time.time()
    return bh


def read_fair():
    try:
        raw = json.load(open(FAIR_PATH))
        out = {}
        for k, v in raw.items():
            px = float(v[0]) if isinstance(v, list) and v else (float(v) if isinstance(v, (int, float)) else 0.0)
            if px > 0:
                out[k.split(":")[-1]] = px
        return out
    except Exception:
        return {}


def read_comp():
    try:
        if COMP_PATH.exists():
            d = json.load(open(COMP_PATH))
            if isinstance(d, dict):
                return d
    except Exception:
        pass
    return {}


def pack_item(ix: int, a: int, b: int) -> bytes:
    return struct.pack("<HII", ix & 0xFFFF, a & 0xFFFFFFFF, b & 0xFFFFFFFF)


def build_chunk_data(entries):
    sets, quotes = [], []
    for idx, bids, asks in entries:
        for side in (0, 1):
            lad = (idx << 1) | side
            sets.append(pack_item(0xC000 | lad, INV_CAP, LADDER_PEG))
        for side, book in ((0, bids), (1, asks)):
            for l in range(LEVELS):
                ix = (idx << 4) | (side << 3) | l
                if l < len(book):
                    off, qty = book[l]
                    quotes.append(pack_item(ix, PEG_BIAS + int(off), int(qty)))
                else:
                    quotes.append(pack_item(ix, PEG_BIAS, 0))
    return bytes([IX_SLAB_QUOTE]) + b"".join(sets + quotes)


def broadcast(raw_b64: str):
    for u in (RPC_SEND, RPC_READ):
        try:
            rpc("sendTransaction", [raw_b64, {"encoding": "base64", "skipPreflight": True}], url=u, timeout=3.0)
        except Exception:
            pass


def fill_watcher(flagship_fast_pks):
    """Watch FastBook fill counters and bump FILL_GENERATION on changes."""
    while True:
        try:
            for off in range(0, len(flagship_fast_pks), 50):
                batch = flagship_fast_pks[off : off + 50]
                j = rpc(
                    "getMultipleAccounts",
                    [batch, {"encoding": "base64", "dataSlice": {"offset": 72, "length": 8}, "commitment": "processed"}],
                    timeout=5.0,
                )
                vals = (j.get("result") or {}).get("value") or []
                bumped = False
                for fk, v in zip(batch, vals):
                    if not v or not v.get("data"):
                        continue
                    raw = base64.b64decode(v["data"][0])
                    if len(raw) < 8:
                        continue
                    fills = struct.unpack_from("<Q", raw, 0)[0]
                    prev = LAST_FILLS.get(fk)
                    if prev is not None and fills > prev:
                        bumped = True
                    LAST_FILLS[fk] = fills
                if bumped:
                    with FILL_LOCK:
                        FILL_GENERATION[0] += 1
        except Exception:
            pass
        time.sleep(2.5)


def write_telemetry(now: float):
    try:
        with TELEM_LOCK:
            makers_snap = dict(MAKER_STATS)
        us30_v, us30_m, us30_sk = VOL.metrics("US30")
        nvda_v, nvda_m, nvda_sk = VOL.metrics("NVDA")
        payload = {
            "ts": round(now, 3),
            "makers": makers_snap,
            "vol_sample": {
                "US30": {"vol_bps": round(us30_v, 3), "vol_mult": round(us30_m, 3), "skew_bps": round(us30_sk, 3)},
                "NVDA": {"vol_bps": round(nvda_v, 3), "vol_mult": round(nvda_m, 3), "skew_bps": round(nvda_sk, 3)},
            },
        }
        tmp = str(TELEMETRY_PATH) + ".tmp"
        with open(tmp, "w") as f:
            json.dump(payload, f)
        os.replace(tmp, TELEMETRY_PATH)
    except Exception:
        pass


def maker_loop(m_cfg):
    mid = m_cfg["id"]
    strat = STRATEGIES[mid]
    breathe_s = float(strat.get("breathe_s", 10.0))
    kp = Keypair.from_bytes(bytes(json.load(open(m_cfg["key"]))))
    slab_pk = Pubkey.from_string(m_cfg["slab"])
    mkts = [(k, st["markets"][k]) for k in m_cfg["markets"] if k in st["markets"]]
    chunks = [mkts[i : i + 5] for i in range(0, len(mkts), 5)]

    time.sleep(strat.get("phase", 0.0))

    last_quote_ts = 0.0
    last_touch_ts = 0.0
    last_regime = None
    last_fill_gen = -1
    last_px = {}
    last_vol = {}
    quote_txs = 0
    touch_txs = 0
    cycle = 0

    while True:
        now = time.time()
        try:
            fair = read_fair()
            comp = read_comp()
            VOL.update_from_fair(fair, comp)
            reg_mode = tradfi_regime("NVDA")[0] + "/" + tradfi_regime("GOLD")[0] + "/" + tradfi_regime("EUR")[0]
            with FILL_LOCK:
                cur_fill_gen = FILL_GENERATION[0]

            reason = None
            if last_quote_ts == 0.0:
                reason = "init"
            elif cur_fill_gen != last_fill_gen:
                reason = "fill_event"
            elif reg_mode != last_regime:
                reason = f"regime:{last_regime}->{reg_mode}"
            elif now - last_quote_ts >= breathe_s:
                reason = "vol_breathe"
            else:
                for k, mv in mkts:
                    ticker = mv["ticker"]
                    px = fair.get(ticker, 0.0)
                    p0 = last_px.get(k, 0.0)
                    if px > 0 and p0 > 0 and abs(px - p0) / p0 >= PRICE_DRIFT_PCT:
                        reason = f"px_drift:{k}"
                        break
                    v_cur, _, _ = VOL.metrics(ticker)
                    v_prev = last_vol.get(k)
                    if v_prev is not None and abs(v_cur - v_prev) >= VOL_DRIFT_BPS:
                        reason = f"vol_shift:{k}"
                        break

            bh = Hash.from_string(get_bh())

            if reason is not None:
                sent_ok = 0
                for ch in chunks:
                    entries = []
                    for k, mv in ch:
                        ticker = mv["ticker"]
                        with GUARD_LOCK:
                            px = TRADFI_PRICE_GUARD.filter(ticker, fair.get(ticker, 0.0))
                        if px <= 0:
                            continue
                        is_crypto = ticker in CRYPTO_COINS
                        if TRADFI_ONLY and is_crypto:
                            continue
                        if is_crypto:
                            m_sp, m_fl, m_sz = 1.0, 0.0, 1.0
                        else:
                            _, m_sp, m_fl, m_sz = tradfi_regime(ticker)

                        vol_bps, vol_mult, skew_bps = VOL.metrics(ticker)
                        tick_usd = mv["px_div"] / 1e8
                        px_ticks = max(10, int(round(px / tick_usd)))
                        bids, asks = [], []
                        prev_b, prev_a = 0, 0
                        wave = 1.0 + 0.12 * math.sin(now * 0.42 + strat["phase"] + int(mv["idx"]) * 0.35)
                        for li, (sp_bps, usd_sz) in enumerate(zip(strat["spreads_bps"], strat["usd_lvls"])):
                            base_bps = max(0.4, max(m_fl * (1.0 + 0.14 * li), sp_bps * m_sp * vol_mult))
                            b_bps = max(0.4, base_bps - skew_bps)
                            a_bps = max(0.4, base_bps + skew_bps)
                            b_off = -max(li + 1, int(round(px_ticks * b_bps / 10000.0)))
                            a_off = max(li + 1, int(round(px_ticks * a_bps / 10000.0)))
                            if li > 0 and b_off >= prev_b:
                                b_off = prev_b - 1
                            if li > 0 and a_off <= prev_a:
                                a_off = prev_a + 1
                            prev_b, prev_a = b_off, a_off
                            lvl_jitter = wave * (0.94 + 0.12 * random.random())
                            qty = max(1, min(150_000_000, int(usd_sz * lvl_jitter * m_sz * 1_000_000 / px_ticks)))
                            bids.append((b_off, qty))
                            asks.append((a_off, qty))
                        entries.append((int(mv["idx"]), bids, asks))
                        last_px[k] = px
                        last_vol[k] = vol_bps
                    if not entries:
                        continue
                    data = build_chunk_data(entries)
                    ix = Instruction(PID, data, [AccountMeta(kp.pubkey(), True, True), AccountMeta(slab_pk, False, True)])
                    tx = Transaction.new_signed_with_payer(
                        [set_compute_unit_limit(200_000), set_compute_unit_price(2_500), ix],
                        kp.pubkey(),
                        [kp],
                        bh,
                    )
                    broadcast(base64.b64encode(bytes(tx)).decode())
                    sent_ok += 1
                quote_txs += sent_ok
                last_quote_ts = now
                last_touch_ts = now
                last_regime = reg_mode
                last_fill_gen = cur_fill_gen
                with TELEM_LOCK:
                    MAKER_STATS[mid] = {
                        "name": m_cfg["name"],
                        "q_txs": quote_txs,
                        "touch_txs": touch_txs,
                        "mkts": len(mkts),
                        "reason": reason,
                        "ts": round(now, 2),
                    }
                write_telemetry(now)
                cycle += 1
                if cycle <= 3 or cycle % 6 == 0:
                    print(
                        f"[{time.strftime('%H:%M:%S')}] {m_cfg['name']} REQUOTE reason={reason} regime={reg_mode} q_txs={quote_txs} touch_txs={touch_txs} mkts={len(mkts)}",
                        flush=True,
                    )
            elif now - last_touch_ts >= TOUCH_S:
                ix = Instruction(PID, bytes([IX_SLAB_TOUCH]), [AccountMeta(kp.pubkey(), True, True), AccountMeta(slab_pk, False, True)])
                tx = Transaction.new_signed_with_payer(
                    [set_compute_unit_limit(45_000), set_compute_unit_price(1_500), ix],
                    kp.pubkey(),
                    [kp],
                    bh,
                )
                broadcast(base64.b64encode(bytes(tx)).decode())
                touch_txs += 1
                last_touch_ts = now
        except Exception as e:
            print(f"[{time.strftime('%H:%M:%S')}] {m_cfg['name']} err: {e}", flush=True)
        time.sleep(1.5)


def main():
    doc = json.load(open(MULTI_PATH))
    flagship_fasts = list(dict.fromkeys(
        st["markets"][k]["accounts"]["fast"]
        for m in doc["makers"]
        for k in m["markets"]
        if k in st["markets"] and st["markets"][k].get("accounts", {}).get("fast")
    ))
    threading.Thread(target=fill_watcher, args=(flagship_fasts,), daemon=True).start()
    threads = []
    for m in doc["makers"]:
        if m["id"] not in STRATEGIES:
            continue
        th = threading.Thread(target=maker_loop, args=(m,), daemon=True)
        th.start()
        threads.append(th)
    print(
        f"multi-maker loop started ({len(threads)} makers, {len(flagship_fasts)} fastbooks)",
        flush=True,
    )
    while True:
        time.sleep(60)


if __name__ == "__main__":
    main()
