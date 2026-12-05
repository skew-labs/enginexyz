# SDK smoke test on a local validator: every user-side builder and decoder against the real program.
import sys, os, struct, time, json

os.environ["NM"] = "1"
src = open("/data/et/everytick/bench/real.py").read().split("def idx(k,s,l)")[0]
exec(src)
sys.path.insert(0, "/data/et/everytick/sdk/py")
import solator as et

pid = Pubkey.from_string(sys.argv[1])
pay = Keypair.from_json(open(sys.argv[2]).read())
c = C()
mint, mkts = setup(c, pid, pay)
x = mkts[0]
out = {}


def acct(k):
    return bytes(
        base64.b64decode(
            c.call("getAccountInfo", [str(k), {"encoding": "base64", "commitment": "confirmed"}])["result"][
                "value"
            ]["data"][0]
        )
    )


def newuser(dep):
    kp = Keypair()
    airdrop(c, kp)
    u, i0 = newacct(c, kp, et.SIZES["USER"], pid)
    s_, i1 = newacct(c, kp, 165, TOKEN)
    okc(
        c,
        tx2(
            c,
            kp,
            [
                i0,
                i1,
                Instruction(TOKEN, bytes([18]) + bytes(kp.pubkey()), [W(s_.pubkey()), R(mint)]),
                et.init_user(pid, kp.pubkey(), u.pubkey()),
            ],
            [u, s_],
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
                    TOKEN, bytes([7]) + struct.pack("<Q", dep), [W(mint), W(s_.pubkey()), S(pay.pubkey())]
                )
            ],
        ),
        "mintto",
    )
    okc(
        c,
        tx2(c, kp, [et.deposit(pid, kp.pubkey(), u.pubkey(), x["m"], x["tv"], s_.pubkey(), dep)]),
        "deposit",
    )
    return kp, u.pubkey(), s_.pubkey()


mk, mu, _ = newuser(50_000_000_000)
tk, tu, tsrc = newuser(5_000_000_000)
s, i0 = newacct(c, mk, et.SIZES["SLAB"], pid)
okc(c, tx2(c, mk, [i0, et.slab_init(pid, mk.pubkey(), mu, s.pubkey())], [s]), "slab")
slab = s.pubkey()
okc(
    c,
    tx2(
        c,
        pay,
        [Instruction(pid, bytes([62]), [S(pay.pubkey()), R(x["m"]), W(x["fast"]), W(slab), S(pay.pubkey())])],
    ),
    "join",
)
okc(c, tx2(c, mk, [et.slab_fund(pid, mk.pubkey(), mu, x["m"], x["fast"], 5_000_000_000)]), "fund")
okc(
    c,
    tx2(
        c,
        mk,
        [
            et.slab_quote(
                pid,
                mk.pubkey(),
                slab,
                [(et.quote_index(0, 1, 0), 100_010, 50_000), (et.quote_index(0, 0, 0), 99_990, 50_000)],
            )
        ],
    ),
    "quote",
)
out["slab"] = et.decode_slab(acct(slab), 0)["quotes"]
okc(
    c,
    tx2(
        c,
        tk,
        [
            set_compute_unit_limit(40000),
            et.take_fast(pid, tk.pubkey(), tu, x["m"], x["fast"], [slab], et.SIDE_BID, 101_000, 1_000),
        ],
    ),
    "take",
)
fb = et.decode_fastbook(acct(x["fast"]))
out["maker_pending"] = (fb["makers"][0]["base"], fb["makers"][0]["quote"])
out["fills"] = fb["fills"]
okc(c, tx2(c, pay, [et.slab_settle(pid, mu, x["m"], x["fast"])]), "settle")
u = et.decode_user(acct(tu))
m = et.decode_market(acct(x["m"]))
out["taker"] = (u["cash"], [(p["base"], p["cost"]) for p in u["positions"]])
out["health"] = et.health(u, {x["m"]: m})
out["maker"] = [p["base"] for p in et.decode_user(acct(mu))["positions"]]
okc(
    c,
    tx2(
        c,
        tk,
        [
            set_compute_unit_limit(40000),
            et.take_fast(
                pid, tk.pubkey(), tu, x["m"], x["fast"], [slab], et.SIDE_ASK, 99_000, 1_000, reduce_only=True
            ),
        ],
    ),
    "close",
)
pda = et.vault_pda(pid, x["m"]) if not m["vault"] else None
u = et.decode_user(acct(tu))
out["after_close"] = (u["cash"], u["positions"])
print(json.dumps(out, default=str))
assert out["maker_pending"] == (1000, -100_010_000) or out["maker_pending"] == (-1000, 100_010_000), out[
    "maker_pending"
]
assert out["taker"][1] == [(1000, 100_010_000)] and out["maker"] == [-1000] and out["after_close"][1] == []
json.dump(
    dict(fast=str(x["fast"]), slab=str(slab), user=str(tu), market=str(x["m"])),
    open("/data/et/e2e/keys.json", "w"),
)
print("SDK OK")
