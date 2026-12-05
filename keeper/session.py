"""Flip market sessions (open / closed) on the v2 program: external prices rule while open, discovery bounds while closed.
Env: RPC, PROGRAM_ID, KEEPER_KEY, MARKETS (json: [{market, tab}]). Holidays are not modelled yet; add them before mainnet.
"""

import json, os, time, base64, urllib.request, datetime, zoneinfo
from solders.keypair import Keypair
from solders.pubkey import Pubkey
from solders.instruction import Instruction, AccountMeta
from solders.message import MessageV0
from solders.transaction import VersionedTransaction
from solders.hash import Hash

RPC = os.environ.get("RPC", "http://127.0.0.1:8899")
PID = Pubkey.from_string(os.environ["PROGRAM_ID"])
kp = Keypair.from_json(open(os.environ["KEEPER_KEY"]).read())
NY = zoneinfo.ZoneInfo("America/New_York")


def rpc(m, p):
    q = urllib.request.Request(
        RPC,
        json.dumps({"jsonrpc": "2.0", "id": 1, "method": m, "params": p}).encode(),
        {"Content-Type": "application/json"},
    )
    return json.load(urllib.request.urlopen(q, timeout=20))["result"]


def closed(tab, now=None):
    """Crypto never closes. Stocks and indices: Mon-Fri 09:30-16:00 NY. FX and commodities: Sun 17:00 - Fri 17:00 NY."""
    t = (now or datetime.datetime.now(NY)).astimezone(NY)
    wd, m = t.weekday(), t.hour * 60 + t.minute
    if tab in ("Crypto",):
        return False
    if tab in ("FX", "Commodities", "Forex"):
        return wd == 5 or (wd == 4 and m >= 1020) or (wd == 6 and m < 1020)
    return wd >= 5 or m < 570 or m >= 960


def main():
    """The on-chain Market.session is read every loop and resent while it differs from the schedule: a dropped transaction is
    retried, and nothing is assumed from having sent."""
    ms = json.load(open(os.environ["MARKETS"]))
    keys = [x["market"] for x in ms]
    while True:
        try:
            vals = rpc("getMultipleAccounts", [keys, {"encoding": "base64", "commitment": "confirmed"}])[
                "value"
            ]
            bh = None
            for x, v in zip(ms, vals):
                if not v:
                    continue
                have = int.from_bytes(base64.b64decode(v["data"][0])[776:784], "little")
                want = 1 if closed(x.get("tab", "")) else 0
                if have == want:
                    continue
                if bh is None:
                    bh = Hash.from_string(
                        rpc("getLatestBlockhash", [{"commitment": "confirmed"}])["value"]["blockhash"]
                    )
                ix = Instruction(
                    PID,
                    bytes([68, want]),
                    [
                        AccountMeta(kp.pubkey(), True, True),
                        AccountMeta(Pubkey.from_string(x["market"]), False, True),
                    ],
                )
                t = VersionedTransaction(MessageV0.try_compile(kp.pubkey(), [ix], [], bh), [kp])
                rpc(
                    "sendTransaction",
                    [base64.b64encode(bytes(t)).decode(), {"encoding": "base64", "maxRetries": 3}],
                )
                print("session", x["market"][:8], have, "->", want, flush=True)
        except Exception as e:
            print("session err", repr(e)[:120], flush=True)
        time.sleep(30)


if __name__ == "__main__":
    main()
