# Local test of the C++ MM's atomic hedge: real program, real SPL tokens, v0 transaction with an address lookup table.
import os, sys, json, time, struct, subprocess, signal

sys.path.insert(0, "/data/et/everytick/sdk/py")
import solator as et

sys.path.insert(0, "/data/et/everytick/deploy")
import setup_devnet as sd
from solders.keypair import Keypair
from solders.pubkey import Pubkey
from solders.instruction import Instruction, AccountMeta
from solders.compute_budget import set_compute_unit_limit

P = Pubkey.from_string
st = sd.st
PID = sd.PID
ADMIN = sd.ADMIN
T = sd.TOKEN
n0 = "SOL"
A = {k: P(v) for k, v in st["markets"][n0]["accounts"].items()}
mint, vault = P(st["mint"]), P(st["vault"])


def fund(kp, sol=2):
    sd.send(
        [
            Instruction(
                P("11111111111111111111111111111111"),
                struct.pack("<IQ", 2, int(sol * 1e9)),
                [sd.S(ADMIN.pubkey()), sd.W(kp.pubkey())],
            )
        ],
        [],
        "fund sol",
    )


def user(dep):
    kp = Keypair()
    fund(kp, 1)
    u, i0 = sd.new_acct(et.SIZES["USER"], PID)
    s_, i1 = sd.new_acct(165, T)
    sd.send(
        [
            i0,
            i1,
            Instruction(T, bytes([18]) + bytes(kp.pubkey()), [sd.W(s_.pubkey()), sd.R(mint)]),
            et.init_user(PID, kp.pubkey(), u.pubkey()),
            Instruction(
                T, bytes([7]) + struct.pack("<Q", dep), [sd.W(mint), sd.W(s_.pubkey()), sd.S(ADMIN.pubkey())]
            ),
        ],
        [u, s_, kp],
        "user",
    )
    sd.send([et.deposit(PID, kp.pubkey(), u.pubkey(), A["market"], vault, s_.pubkey(), dep)], [kp], "deposit")
    return kp, u.pubkey()


mm = Keypair()
fund(mm, 5)


def tok(m, owner):
    k, i = sd.new_acct(165, T)
    sd.send([i, Instruction(T, bytes([18]) + bytes(owner), [sd.W(k.pubkey()), sd.R(m)])], [k], "tok")
    return k.pubkey()


def newmint(dec):
    k, i = sd.new_acct(82, T)
    sd.send(
        [i, Instruction(T, bytes([20, dec]) + bytes(mm.pubkey()) + bytes([0]), [sd.W(k.pubkey())])],
        [k],
        "mint",
    )
    return k.pubkey()


BASE, QUOTE = newmint(9), newmint(6)
mb, mq = tok(BASE, mm.pubkey()), tok(QUOTE, mm.pubkey())
sink = tok(BASE, Keypair().pubkey())
sinkq = tok(QUOTE, Keypair().pubkey())
sd.send(
    [
        Instruction(
            T,
            bytes([7]) + struct.pack("<Q", 100 * 10**9),
            [sd.W(BASE), sd.W(mb), AccountMeta(mm.pubkey(), True, False)],
        )
    ],
    [mm],
    "mint base",
)
# address lookup table holding the sinks and mints (exercises the v0 path)
ALTP = P("AddressLookupTab1e1111111111111111111111111")
SYS = P("11111111111111111111111111111111")
slot = sd.rpc("getSlot", [{"commitment": "finalized"}])["result"]
alt, bump = Pubkey.find_program_address([bytes(ADMIN.pubkey()), struct.pack("<Q", slot)], ALTP)
sd.send(
    [
        Instruction(
            ALTP,
            struct.pack("<IQB", 0, slot, bump),
            [sd.W(alt), AccountMeta(ADMIN.pubkey(), True, False), sd.S(ADMIN.pubkey()), sd.R(SYS)],
        )
    ],
    [],
    "alt create",
)
sd.send(
    [
        Instruction(
            ALTP,
            struct.pack("<IQ", 2, 4) + b"".join(bytes(x) for x in (sink, sinkq, BASE, QUOTE)),
            [sd.W(alt), AccountMeta(ADMIN.pubkey(), True, False), sd.S(ADMIN.pubkey()), sd.R(SYS)],
        )
    ],
    [],
    "alt extend",
)
time.sleep(2)
cfg = {
    "rate": {f"{BASE}>{QUOTE}": 150 / 1000, f"{QUOTE}>{BASE}": 1000 / 150},
    "mode_file": "/tmp/jupmode",
    "alt": str(alt),
    "accounts": {str(BASE): str(mb), str(QUOTE): str(mq)},
    "sink": {str(BASE): str(sink), str(QUOTE): str(sinkq)},
}
json.dump(cfg, open("/tmp/jupcfg.json", "w"))
open("/tmp/jupmode", "w").write("ok")
jup = subprocess.Popen(["python3", "/data/et/everytick/mm-bot/mock_jup.py", "8787", "/tmp/jupcfg.json"])
# maker account for the MM key: perp user + slab, joined to SOL
u, i0 = sd.new_acct(et.SIZES["USER"], PID)
s_, i1 = sd.new_acct(165, T)
sd.send(
    [
        i0,
        i1,
        Instruction(T, bytes([18]) + bytes(mm.pubkey()), [sd.W(s_.pubkey()), sd.R(mint)]),
        et.init_user(PID, mm.pubkey(), u.pubkey()),
        Instruction(
            T, bytes([7]) + struct.pack("<Q", 10**12), [sd.W(mint), sd.W(s_.pubkey()), sd.S(ADMIN.pubkey())]
        ),
    ],
    [u, s_, mm],
    "mm user",
)
sd.send([et.deposit(PID, mm.pubkey(), u.pubkey(), A["market"], vault, s_.pubkey(), 10**12)], [mm], "deposit")
slab, i2 = sd.new_acct(et.SIZES["SLAB"], PID)
sd.send([i2, et.slab_init(PID, mm.pubkey(), u.pubkey(), slab.pubkey())], [slab, mm], "slab")
sd.send(
    [
        Instruction(
            PID, bytes([62]), [sd.S(ADMIN.pubkey()), sd.R(A["market"]), sd.W(A["fast"]), sd.R(slab.pubkey())]
        )
    ],
    [],
    "join",
)
json.dump(list(bytes(mm)), open("/tmp/hmm.json", "w"))
pxdiv = 1_000_000  # SOL market: 1 lot = 100/px_div SOL = 1e-4 SOL
open("/tmp/hmm.cfg", "w").write(
    f"rpc_host 127.0.0.1\nrpc_port 8899\npayer_file /tmp/hmm.json\nprogram {PID}\nuser {u.pubkey()}\nslab {slab.pubkey()}\n"
    f"markets {A['market']}:{A['fast']}:{st['markets'][n0]['idx']}\nsize 20000\nmax_pos 200000\ntarget 100000000000\nperiod_ms 800\nlevels 2\n"
    f"hedge_api http://127.0.0.1:8787\nhedges {A['market']}:{BASE}:{QUOTE}:9:{mb}:{mq}:{pxdiv}:{100 * 10**9}\nhedge_lots 1000\nhedge_slippage_bps 50\n"
)
stop = [False]
import threading


def poster():
    while not stop[0]:
        try:
            sd.send(
                [sd.post_ix(A["agg"], 150_00000000), et.update_oracle(PID, A["market"], A["agg"])],
                [sd.ORC],
                "post",
            )
        except SystemExit:
            pass
        time.sleep(1)


threading.Thread(target=poster, daemon=True).start()
time.sleep(3)
mmp = subprocess.Popen(
    ["/data/et/fast_mm", "/tmp/hmm.cfg"], stdout=open("/tmp/hmm.log", "w"), stderr=subprocess.STDOUT
)
time.sleep(6)
tk, tu = user(10_000_000_000)


def sell(q):
    f = et.decode_fastbook(sd.acct(A["fast"]))
    sd.send(
        [
            set_compute_unit_limit(60000),
            et.update_oracle(PID, A["market"], A["agg"]),
            et.take_fast(
                PID,
                tk.pubkey(),
                tu,
                A["market"],
                A["fast"],
                [x["slab"] for x in f["makers"]],
                et.SIDE_ASK,
                1,
                q,
            ),
        ],
        [tk],
        "sell",
    )


bal = lambda k: struct.unpack_from("<Q", sd.acct(k), 64)[0]
r = {"base0": bal(mb)}
sell(5000)  # MM buys 5000 lots = 0.5 SOL of perp long -> hedge sells ~0.5 spot SOL
time.sleep(25)
r["after_ok"] = (bal(mb), bal(mq))
open("/tmp/jupmode", "w").write("short")
sell(5000)
time.sleep(25)
r["after_short"] = (bal(mb), bal(mq))
stop[0] = True
mmp.send_signal(signal.SIGTERM)
jup.send_signal(signal.SIGTERM)
print(json.dumps(r))
print(open("/tmp/hmm.log").read()[-900:])
