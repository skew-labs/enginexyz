# Keeper end-to-end on a local validator: real program, one market, a fast maker in auto-margin mode, a 9x taker.
# The crank runs as a separate process against the validator. We crash the price and check that the crank settles
# the maker, liquidates the taker (book -> ADL, no shards here), and leaves the books balanced.
import sys, os, time, struct, json, subprocess, signal

os.environ["NM"] = "1"
src = open("/data/et/everytick/bench/real.py").read().split("def idx(k,s,l)")[0]
exec(src)
pid = Pubkey.from_string(sys.argv[1])
pay = Keypair.from_json(open(sys.argv[2]).read())
c = C()
mint, mkts = setup(c, pid, pay)
x = mkts[0]
rk, ir = newacct(c, pay, 696, pid)
okc(
    c,
    tx2(c, pay, [ir, Instruction(pid, bytes([26]), [S(pay.pubkey()), W(x["m"]), W(rk.pubkey())])], [rk]),
    "init_rank",
)


def user(dep):
    kp = Keypair()
    airdrop(c, kp)
    u, i0 = newacct(c, kp, USER, pid)
    src_, i1 = newacct(c, kp, 165, TOKEN)
    okc(
        c,
        tx2(
            c,
            kp,
            [
                i0,
                i1,
                Instruction(TOKEN, bytes([18]) + bytes(kp.pubkey()), [W(src_.pubkey()), R(mint)]),
                Instruction(pid, bytes([12]), [S(kp.pubkey()), W(u.pubkey())]),
            ],
            [u, src_],
        ),
        "user",
    )
    okc(
        c,
        tx2(
            c,
            pay,
            [
                Instruction(
                    TOKEN, bytes([7]) + struct.pack("<Q", dep), [W(mint), W(src_.pubkey()), S(pay.pubkey())]
                )
            ],
        ),
        "mintto",
    )
    okc(
        c,
        tx2(
            c,
            kp,
            [
                Instruction(
                    pid,
                    bytes([13]) + struct.pack("<Q", dep),
                    [S(kp.pubkey()), W(u.pubkey()), R(x["m"]), W(x["tv"]), W(src_.pubkey()), R(TOKEN)],
                )
            ],
        ),
        "deposit",
    )
    return kp, u.pubkey()


LAST_TS = [0]


def post(px):
    ts = max(int(time.time()), LAST_TS[0] + 1)
    LAST_TS[0] = ts
    okc(
        c,
        tx2(
            c,
            pay,
            [
                Instruction(
                    pid,
                    bytes([41]) + struct.pack("<qqqq", px, px // 1000, ts, 3),
                    [S(pay.pubkey()), W(x["agg"])],
                ),
                Instruction(pid, bytes([4]), [W(x["m"]), R(x["agg"])]),
            ],
        ),
        "oracle",
    )


def ustate(u):
    d = c.data(u, 0, 2048)
    cash = struct.unpack_from("<q", d, 40)[0]
    pos = []
    for i in range(16):
        o = 96 + i * 96
        if d[o : o + 32] != bytes(32):
            pos.append(struct.unpack_from("<q", d, o + 32)[0])
    return cash, pos


def fstate():
    d = c.data(x["fast"], 0, 2000)
    o = 80
    return dict(
        margin=struct.unpack_from("<q", d, o + 64)[0],
        budget=struct.unpack_from("<q", d, o + 72)[0],
        base=struct.unpack_from("<q", d, o + 80)[0],
        quote=struct.unpack_from("<q", d, o + 88)[0],
        target=struct.unpack_from("<q", d, o + 104)[0],
    )


res = {}
mkp, mu = user(100_000_000_000)
s, i0 = newacct(c, mkp, SLAB, pid)
okc(c, tx2(c, mkp, [i0, Instruction(pid, bytes([60]), [S(mkp.pubkey()), R(mu), W(s.pubkey())])], [s]), "slab")
slab = s.pubkey()
okc(
    c,
    tx2(c, pay, [Instruction(pid, bytes([62]), [S(pay.pubkey()), R(x["m"]), W(x["fast"]), R(slab)])]),
    "join",
)
okc(
    c,
    tx2(
        c,
        mkp,
        [
            Instruction(
                pid,
                bytes([64]) + struct.pack("<qq", 0, 20_000_000_000),
                [S(mkp.pubkey()), W(mu), R(x["m"]), W(x["fast"])],
            )
        ],
    ),
    "fund auto",
)
tkp, tu = user(1_000_000_000)
post(1000_00000000)
okc(
    c,
    tx2(
        c,
        mkp,
        [
            Instruction(
                pid,
                bytes([63])
                + struct.pack("<HII", 8, 100_010, 1_000_000)
                + struct.pack("<HII", 0, 99_990, 1_000_000),
                [AccountMeta(mkp.pubkey(), True, False), W(slab)],
            )
        ],
    ),
    "quote",
)
# auto mode: nothing locked yet; the crank's settle must move margin to target before anyone can fill
ck = Keypair()
airdrop(c, ck)
while c.call("getBalance", [str(ck.pubkey()), {"commitment": "finalized"}])["result"]["value"] == 0:
    time.sleep(1)
kf = "/data/et/e2e/keeper.json"
open(kf, "w").write(json.dumps(list(bytes(ck))))
env = dict(
    os.environ,
    CRANK_RPC="http://127.0.0.1:8899",
    CRANK_PROGRAM=str(pid),
    KEEPER_KEY=kf,
    CRANK_STATE="/data/et/e2e/state.json",
    CRANK_RPS="40",
    CRANK_PERIOD="1",
    CRANK_MAX_SOL_DAY="5",
)
cr = subprocess.Popen(
    [
        os.environ.get("CRANK_PY", "/opt/everytick-venv/bin/python"),
        "-u",
        "/data/et/everytick/keeper/crank.py",
    ],
    env=env,
    stdout=open("/data/et/e2e/crank.log", "w"),
    stderr=subprocess.STDOUT,
)


def until(f, sec, tag):
    t0 = time.time()
    while time.time() - t0 < sec:
        if f():
            return round(time.time() - t0, 1)
        if int(time.time() - t0) % 3 == 0:
            post(1000_00000000 if tag != "liq" else PX_NOW[0])
        time.sleep(1)
    return None


PX_NOW = [1000_00000000]
res["auto_margin_s"] = until(lambda: fstate()["margin"] == 20_000_000_000, 90, "auto")
if res["auto_margin_s"] is None:
    cr.send_signal(signal.SIGTERM)
    print(json.dumps(res, default=str))
    sys.exit(1)
    res["fast_after_auto"] = fstate()
post(1000_00000000)
okc(
    c,
    tx2(
        c,
        mkp,
        [
            Instruction(
                pid,
                bytes([63])
                + struct.pack("<HII", 8, 100_010, 1_000_000)
                + struct.pack("<HII", 0, 99_990, 1_000_000),
                [AccountMeta(mkp.pubkey(), True, False), W(slab)],
            )
        ],
    ),
    "quote2",
)
q = 90_000
okc(
    c,
    tx2(
        c,
        tkp,
        [
            set_compute_unit_limit(60000),
            Instruction(
                pid,
                bytes([66, 0, 0, 1]) + struct.pack("<QQ", 101_000, q),
                [AccountMeta(tkp.pubkey(), True, False), W(tu), R(x["m"]), W(x["fast"]), R(slab)],
            ),
        ],
    ),
    "take 9x",
)
res["taker_after_take"] = ustate(tu)
if res["taker_after_take"][1] != [q]:
    cr.send_signal(signal.SIGTERM)
    print(json.dumps(res, default=str))
    sys.exit(2)
res["fast_after_take"] = fstate()
res["settle_s"] = until(lambda: fstate()["base"] == 0, 30, "settle")
res["maker_after_settle"] = ustate(mu)
# crash the price 9% and keep the oracle fresh; the crank should liquidate the taker
PX_NOW[0] = 910_00000000
post(PX_NOW[0])
res["liq_s"] = until(lambda: ustate(tu)[1][:1] != [q], 120, "liq")
time.sleep(3)
res["taker_after"] = ustate(tu)
res["maker_after"] = ustate(mu)
res["fast_after"] = fstate()
res["ins"] = struct.unpack_from("<q", c.data(x["ins"], 0, 56), 8)[0]
md = c.data(x["m"], 0, 832)
res["market_oi_long"] = struct.unpack_from("<q", md, 0)[0]
cr.send_signal(signal.SIGTERM)
time.sleep(1)
print(json.dumps(res, default=str), flush=True)
