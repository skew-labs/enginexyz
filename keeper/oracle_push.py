"""Solator oracle pusher (permissionless update_oracle, IX 4). Never prints secrets.
Moves each market's primary oracle (a single AGG or an OracleSet of independent publishers) into the market. Works out by itself
which accounts to pass: it reads every market's oracle key, and for an OracleSet its members, so a timelocked oracle switch needs
no restart. A market is pushed only when one of its sources has a newer publish time than the market's, at most every MIN_GAP_S,
and then when the source median moved >= MOVE_BPS or HEARTBEAT_S passed. Several pushers can run (one per host): STANDBY_S > 0
makes this one act only for markets whose on-chain oracle is older than STANDBY_S seconds (so the primary pusher pays the fees).
Env: RPC, KEY (fee payer file), STATE (deployment state with markets), MARKETS (names, empty = all), PROGRAM (optional override),
PERIOD_S (0.5), MIN_GAP_S (1), HEARTBEAT_S (3), MOVE_BPS (1), STANDBY_S (0), CU_PRICE (1000), MAX_ACCTS (26, keeps a tx under 1232 bytes), STATS (json path),
SAMPLE_S (2), SAMPLES_PER_ROUND (2), ALT_FILE (lookup table record, for whole-book samples)."""

import os, sys, json, time, base64, struct, statistics, urllib.request

sys.path.insert(0, os.path.join(os.path.dirname(os.path.abspath(__file__)), "..", "sdk", "py"))
import solator as et
from solders.keypair import Keypair
from solders.pubkey import Pubkey
from solders.hash import Hash
from solders.message import Message
from solders.transaction import Transaction, VersionedTransaction
from solders.message import MessageV0
from solders.address_lookup_table_account import AddressLookupTableAccount
from solders.instruction import Instruction, AccountMeta
from solders.compute_budget import set_compute_unit_limit, set_compute_unit_price

E = os.environ.get
RPC = E("RPC", "http://127.0.0.1:8896")
KP = Keypair.from_bytes(bytes(json.load(open(E("KEY")))))
ST = json.load(open(E("STATE", "/data/et/devnet/state.json")))
PID = Pubkey.from_string(E("PROGRAM") or ST["program"])
NAMES = [n for n in (E("MARKETS") or "").split(",") if n] or list(ST["markets"])
PERIOD, MIN_GAP, HB = float(E("PERIOD_S", "0.5")), float(E("MIN_GAP_S", "1")), float(E("HEARTBEAT_S", "3"))
MOVE, STANDBY, CU_PRICE, MAX_ACCTS = (
    float(E("MOVE_BPS", "1")) / 1e4,
    float(E("STANDBY_S", "0")),
    int(E("CU_PRICE", "1000")),
    int(E("MAX_ACCTS", "26")),
)
STATS = E("STATS")
REFRESH_S = 30
# Book sample (mark EMA, funding premium): the program takes one only from the whole book (every shard and every registered
# FastBook with all its makers' slabs). Each market gets such an update every SAMPLE_S; the others carry the oracle only.
SAMPLE_S = float(E("SAMPLE_S", "2"))
SHARD_SIZE = 10096
MK = {n: Pubkey.from_string(ST["markets"][n]["accounts"]["market"]) for n in NAMES}

RPC_URLS = RPC.split(
    ","
)  # RPC may be a comma list: the first is primary (txsend), the rest are tried when it is unreachable


def rpc(m, p):
    body = json.dumps({"jsonrpc": "2.0", "id": 1, "method": m, "params": p}).encode()
    for i, u in enumerate(RPC_URLS):
        try:
            r = json.load(
                urllib.request.urlopen(
                    urllib.request.Request(u, body, {"content-type": "application/json"}), timeout=8
                )
            )
            break
        except (urllib.error.URLError, ConnectionError, TimeoutError) as e:
            if isinstance(e, urllib.error.HTTPError) or i == len(RPC_URLS) - 1:
                raise
            STAT["rpc_failover"] = STAT.get("rpc_failover", 0) + 1
    if "error" in r:
        raise RuntimeError(str(r["error"])[:160])
    return r["result"]


def accounts(keys):
    out = {}
    for i in range(0, len(keys), 100):
        ch = keys[i : i + 100]
        for k, v in zip(
            ch,
            rpc(
                "getMultipleAccounts",
                [[str(x) for x in ch], {"encoding": "base64", "commitment": "processed"}],
            )["value"],
        ):
            out[k] = base64.b64decode(v["data"][0]) if v else None
    return out


CFG = {}  # name -> dict(oracle, members (list), oracle2, book (list: shards, books, slabs))


def book_accounts(ms):
    """Per market: every shard, the registered FastBooks and their makers' slabs."""
    out = {n: [] for n in ms}
    try:
        by_m = {}
        for a in rpc(
            "getProgramAccounts",
            [
                str(PID),
                {
                    "encoding": "base64",
                    "filters": [{"dataSize": SHARD_SIZE}],
                    "dataSlice": {"offset": 8, "length": 32},
                },
            ],
        ):
            by_m.setdefault(str(Pubkey.from_bytes(base64.b64decode(a["account"]["data"][0]))), []).append(
                Pubkey.from_string(a["pubkey"])
            )
        books = {
            n: [k for k in dict.fromkeys(d["fast_book"]) if k != Pubkey.default()] for n, d in ms.items()
        }
        fb = accounts(sorted({k for v in books.values() for k in v}, key=str))
        for n, d in ms.items():
            slabs = []
            for k in books[n]:
                b = fb.get(k)
                if b:
                    slabs += [
                        Pubkey.from_bytes(b[80 + i * 112 : 112 + i * 112])
                        for i in range(min(struct.unpack_from("<Q", b, 48)[0], 16))
                    ]
            out[n] = by_m.get(str(MK[n]), []) + books[n] + list(dict.fromkeys(slabs))
    except Exception as e:
        print("book accounts", repr(e)[:120], flush=True)
    return out


def refresh():
    ms = accounts(list(MK.values()))
    orc = {}
    dm = {}
    for n, k in MK.items():
        b = ms.get(k)
        if b:
            d = et.decode_market(b)
            orc[n] = (d["oracle"], d["oracle2"])
            dm[n] = d
    bk = book_accounts(dm)
    ob = accounts(list({o for o, _ in orc.values()}))
    for n, (o, o2) in orc.items():
        b = ob.get(o)
        if b is None and n in CFG and CFG[n]["oracle"] == o:
            continue  # read failed: keep the known set, don't drop its members
        s = et.decode_oset(b or b"")
        CFG[n] = dict(
            oracle=o,
            members=s["members"] if s else [],
            oracle2=None if o2 == Pubkey.default() else o2,
            book=bk.get(n, []),
        )


LAST = {}  # name -> (time, source median)
SAMPLED = {}  # name -> last time the whole book went with the update
BACKOFF = (
    {}
)  # name -> (until, seconds): a market whose update the program refuses is retried alone, with growing delay
PENDING = {}  # signature -> (sent time, [names]): landing is checked, not assumed
SUSPECT = set()  # markets whose last transaction failed on chain: simulated before the next send
STAT = dict(sent=0, landed=0, failed_onchain=0, dropped=0, sim_refused=0, err=0, rounds=0, skipped_standby=0)


def due(now, ms, src):
    out = []
    for n, c in CFG.items():
        mb = ms.get(MK[n])
        if not mb:
            continue
        m = et.decode_market(mb)
        LAST_SAMPLE_SLOT[n] = struct.unpack_from("<Q", mb, 368)[0]
        srcs = c["members"] or [c["oracle"]]
        ag = [et.decode_agg(src.get(x) or b"") for x in srcs]
        ag = [a for a in ag if a and a["price"] > 0]
        if not ag:
            continue
        newest = max(a["publish_time"] for a in ag)
        if newest <= m["oracle_ts"]:
            continue  # nothing newer to apply
        if STANDBY and now - m["oracle_ts"] < STANDBY:
            STAT["skipped_standby"] += 1
            continue
        med = statistics.median(a["price"] for a in ag)
        t0, p0 = LAST.get(n, (0, 0))
        if now - t0 < MIN_GAP or now < BACKOFF.get(n, (0, 0))[0]:
            continue
        if now - t0 < HB and p0 and abs(med - p0) < p0 * MOVE:
            continue
        out.append((n, med))
    return out


# ---- book samples: one market per transaction, own compute budget, v0 with the pusher's lookup table; never in the way of
# the price updates (a failed or oversized sample is just skipped until the next period) ----
ALT_PID = Pubkey.from_string("AddressLookupTab1e1111111111111111111111111")
SYSP = Pubkey.from_string("11111111111111111111111111111111")
ALTS = {
    "tables": {},
    "t": 0.0,
}  # address -> keys; several tables (256 keys each), recorded in ALT_FILE only once confirmed
ALT_FILE = E("ALT_FILE")


def _send_confirm(ixs):
    bh = Hash.from_string(rpc("getLatestBlockhash", [{"commitment": "confirmed"}])["value"]["blockhash"])
    sig = rpc(
        "sendTransaction",
        [
            base64.b64encode(
                bytes(Transaction([KP], Message.new_with_blockhash(ixs, KP.pubkey(), bh), bh))
            ).decode(),
            {"encoding": "base64"},
        ],
    )
    for _ in range(30):
        time.sleep(1)
        v = rpc("getSignatureStatuses", [[sig]])["value"][0]
        if v and v.get("confirmationStatus") in ("confirmed", "finalized"):
            return v.get("err") is None
    return False


def _alt_ix(kind, addr, data_tail):
    return Instruction(
        ALT_PID,
        struct.pack("<I", kind) + data_tail,
        [
            AccountMeta(addr, False, True),
            AccountMeta(KP.pubkey(), True, False),
            AccountMeta(KP.pubkey(), True, True),
            AccountMeta(SYSP, False, False),
        ],
    )


def alt_sync():
    """Every market's sample accounts (market, oracle, set members, shards, books, slabs) in the pusher's lookup tables. Runs at
    most once a minute; a new table is recorded only after its creation is confirmed; a full table gets a successor.
    """
    if not ALT_FILE or time.time() - ALTS["t"] < 60:
        return
    ALTS["t"] = time.time()
    try:
        rec = json.load(open(ALT_FILE)) if os.path.exists(ALT_FILE) else {}
        recs = rec.get("alts", []) + ([rec["alt"]] if rec.get("alt") else [])  # old single-table record too
        for a in recs:
            v = rpc("getAccountInfo", [a, {"encoding": "base64", "commitment": "confirmed"}])["value"]
            d = base64.b64decode(v["data"][0]) if v else b""
            ALTS["tables"][a] = (
                [Pubkey.from_bytes(d[i : i + 32]) for i in range(56, len(d) - 31, 32)] if d else []
            )
        have = {k for ks in ALTS["tables"].values() for k in ks}
        want = []
        for n, c in CFG.items():
            want += [MK[n], c["oracle"], *c["members"], *c["book"]]
        miss = [k for k in dict.fromkeys(want) if k not in have]
        while miss:
            tab = next((a for a, ks in ALTS["tables"].items() if len(ks) < 256), None)
            if tab is None:
                slot = rpc("getSlot", [{"commitment": "finalized"}])
                addr, bump = Pubkey.find_program_address(
                    [bytes(KP.pubkey()), struct.pack("<Q", slot)], ALT_PID
                )
                if not _send_confirm([_alt_ix(0, addr, struct.pack("<QB", slot, bump))]):
                    return
                ALTS["tables"][str(addr)] = []
                tab = str(addr)
                json.dump({"alts": list(ALTS["tables"])}, open(ALT_FILE + ".tmp", "w"))
                os.replace(ALT_FILE + ".tmp", ALT_FILE)
            ch = miss[: min(20, 256 - len(ALTS["tables"][tab]))]
            if not _send_confirm(
                [
                    _alt_ix(
                        2,
                        Pubkey.from_string(tab),
                        struct.pack("<Q", len(ch)) + b"".join(bytes(k) for k in ch),
                    )
                ]
            ):
                return
            ALTS["tables"][tab] = ALTS["tables"][tab] + ch
            miss = miss[len(ch) :]
    except Exception as e:
        print("alt", repr(e)[:120], flush=True)


SAMPLES_PER_ROUND = int(E("SAMPLES_PER_ROUND", "2"))
LAST_SAMPLE_SLOT = (
    {}
)  # name -> the market's last book-sample slot on chain (event_seq), read with the price round
import threading

ALT_THREAD = [None]
SAMPLE_T = [None]


def alt_sync_bg():
    if ALT_THREAD[0] is not None and ALT_THREAD[0].is_alive():
        return
    ALT_THREAD[0] = threading.Thread(target=alt_sync, daemon=True)
    ALT_THREAD[0].start()


def sample_round(t, bh):
    alt_sync_bg()
    due = [n for n, c in CFG.items() if c["book"] and t - SAMPLED.get(n, 0) >= SAMPLE_S]
    if STANDBY:  # a standby samples only markets whose on-chain sample is 3 periods old (the primary is down)
        slot = rpc("getSlot", [{"commitment": "processed"}])
        due = [n for n in due if slot - LAST_SAMPLE_SLOT.get(n, 0) > 3 * SAMPLE_S / 0.4]
    due = sorted(due, key=lambda n: SAMPLED.get(n, 0))[:SAMPLES_PER_ROUND]
    for n in due:
        SAMPLED[n] = t  # one try per period, success or not
        c = CFG[n]
        ix = et.update_oracle(PID, MK[n], c["oracle"], c["oracle2"], shards=c["book"], members=c["members"])
        try:
            alts = [
                AddressLookupTableAccount(Pubkey.from_string(a), list(ks))
                for a, ks in list(ALTS["tables"].items())
                if ks
            ]

            def pack(cu):
                return bytes(
                    VersionedTransaction(
                        MessageV0.try_compile(
                            KP.pubkey(),
                            [set_compute_unit_limit(cu), set_compute_unit_price(CU_PRICE), ix],
                            alts,
                            bh,
                        ),
                        [KP],
                    )
                )

            raw = pack(1_400_000)
            if len(raw) > 1232:
                STAT["sample_too_large"] = STAT.get("sample_too_large", 0) + 1
                continue
            sim = rpc(
                "simulateTransaction",
                [
                    base64.b64encode(raw).decode(),
                    {
                        "encoding": "base64",
                        "sigVerify": False,
                        "commitment": "processed",
                        "replaceRecentBlockhash": True,
                    },
                ],
            )["value"]
            if sim.get("err"):
                STAT["sample_refused"] = STAT.get("sample_refused", 0) + 1
                continue
            # pay for what it uses (the priority fee is per requested unit), with headroom for a book that grew since
            raw = pack(min(1_400_000, int((sim.get("unitsConsumed") or 200_000) * 1.5) + 20_000))
            rpc(
                "sendTransaction",
                [
                    base64.b64encode(raw).decode(),
                    {"encoding": "base64", "skipPreflight": True, "maxRetries": 2},
                ],
            )
            STAT["samples"] = STAT.get("samples", 0) + 1
        except Exception as e:
            STAT["err"] += 1
            print("sample err", n, repr(e)[:120], flush=True)


def main():
    print(
        f"oracle pusher {KP.pubkey()} markets={len(MK)} rpc={RPC.split('?')[0]} standby={STANDBY}", flush=True
    )
    bh, bh_t, ref_t, log_t = None, 0, 0, time.time()
    while True:
        t = time.time()
        try:
            if t - ref_t > REFRESH_S:
                refresh()
                ref_t = t
            if t - bh_t > 2:
                bh = Hash.from_string(
                    rpc("getLatestBlockhash", [{"commitment": "processed"}])["value"]["blockhash"]
                )
                bh_t = t
            srcs = sorted({x for c in CFG.values() for x in (c["members"] or [c["oracle"]])}, key=str)
            got = accounts(list(MK.values()) + srcs)
            todo = due(t, got, got)
            batch, n_acc = [], 0

            def flush(batch):
                if not batch:
                    return
                ixs = [
                    set_compute_unit_limit(16000 * len(batch) + 2000),
                    set_compute_unit_price(CU_PRICE + STAT["rounds"] % 5),
                ]
                for n, _ in batch:
                    c = CFG[n]
                    ixs.append(et.update_oracle(PID, MK[n], c["oracle"], c["oracle2"], members=c["members"]))
                tx = Transaction([KP], Message.new_with_blockhash(ixs, KP.pubkey(), bh), bh)
                if len(bytes(tx)) > 1232 and len(batch) > 1:  # packet limit: split
                    h = len(batch) // 2
                    flush(batch[:h])
                    flush(batch[h:])
                    return
                raw = base64.b64encode(bytes(tx)).decode()
                try:
                    # one market the program refuses (no quorum, members disagree) must not hold back the others in its batch:
                    # simulate, take the refused market out (it retries alone with backoff), resend the rest. The simulation
                    # (an extra round trip per batch) runs only while a market in the batch is suspect: in backoff, or in a
                    # transaction that failed on chain since the last clean one.
                    suspect = any(n in BACKOFF or n in SUSPECT for n, _ in batch)
                    sim = (
                        rpc(
                            "simulateTransaction",
                            [
                                raw,
                                {
                                    "encoding": "base64",
                                    "sigVerify": False,
                                    "commitment": "processed",
                                    "replaceRecentBlockhash": True,
                                },
                            ],
                        )["value"]
                        if suspect
                        else {}
                    )
                    if sim.get("err"):
                        ie = sim["err"].get("InstructionError") if isinstance(sim["err"], dict) else None
                        i = ie[0] - 2 if ie else -1
                        if 0 <= i < len(batch):
                            n = batch[i][0]
                            d = min(60.0, BACKOFF.get(n, (0, 1.0))[1] * 2)
                            BACKOFF[n] = (t + d, d)
                            STAT["sim_refused"] += 1
                            if d >= 8:
                                print("refused", n, str(ie[1])[:60], f"retry in {d:.0f}s", flush=True)
                            rest = batch[:i] + batch[i + 1 :]
                            if rest:
                                flush(rest)
                            return
                        STAT["err"] += 1
                        print("sim err", str(sim["err"])[:120], flush=True)
                        return
                    sig = rpc(
                        "sendTransaction",
                        [raw, {"encoding": "base64", "skipPreflight": True, "maxRetries": 2}],
                    )
                    STAT["sent"] += 1
                    PENDING[sig] = (t, [n for n, _ in batch])
                    for n, med in batch:
                        LAST[n] = (t, med)
                        BACKOFF.pop(n, None)
                        (SUSPECT.discard(n) if suspect else None)
                except Exception as e:
                    STAT["err"] += 1
                    print("send err", repr(e)[:140], flush=True)

            for n, med in todo:
                k = 2 + len(CFG[n]["members"]) + (1 if CFG[n]["oracle2"] else 0)
                if n_acc + k > MAX_ACCTS:
                    flush(batch)
                    batch, n_acc = [], 0
                batch.append((n, med))
                n_acc += k
            flush(batch)
            if SAMPLE_T[0] is None or not SAMPLE_T[0].is_alive():
                SAMPLE_T[0] = threading.Thread(target=sample_round, args=(t, bh), daemon=True)
                SAMPLE_T[0].start()
            STAT["rounds"] += 1
            if STAT["rounds"] % 4 == 0 and PENDING:  # landing check (batched)
                sigs = list(PENDING)[:256]
                for sg, v in zip(sigs, rpc("getSignatureStatuses", [sigs])["value"]):
                    if v and v.get("confirmationStatus") in ("confirmed", "finalized"):
                        ok = not v.get("err")
                        STAT["landed" if ok else "failed_onchain"] += 1
                        if not ok:
                            SUSPECT.update(PENDING[sg][1])  # next sends of these markets are simulated first
                        PENDING.pop(sg)
                    elif t - PENDING[sg][0] > 30:
                        STAT["dropped"] += 1
                        PENDING.pop(sg)
        except Exception as e:
            STAT["err"] += 1
            print("round err", repr(e)[:160], flush=True)
        if time.time() - log_t > 60:
            sets = sum(1 for c in CFG.values() if c["members"])
            print(json.dumps(dict(STAT, markets=len(CFG), oracle_sets=sets)), flush=True)
            log_t = time.time()
            if STATS:
                try:
                    json.dump(
                        dict(STAT, t=time.time(), markets=len(CFG), oracle_sets=sets),
                        open(STATS + ".tmp", "w"),
                    )
                    os.replace(STATS + ".tmp", STATS)
                except Exception:
                    pass
        time.sleep(max(0.0, PERIOD - (time.time() - t)))


if __name__ == "__main__":
    main()
