#!/opt/everytick-venv/bin/python
"""
Zero-Pyth Pull-Oracle Ed25519 Signer Service (/opt/et-restore/aggregator/pull_signer.py).

Serves fresh Ed25519-signed 72-byte `etpull01` packets on demand over local HTTP (:8789)
backed by our 9-venue Rust multi-oracle + trade.xyz-parity TradFi composite (/run/etpx/tradfi_composite.json
and /run/etpx/et_fair.json). Traders, liquidators, and cranks prepend the returned Ed25519 + IX_PULL_ORACLE
instructions to their own transactions so protocol oracle gas spend approaches 0 SOL.
"""
import base64
import json
import os
import struct
import sys
import time
import urllib.parse
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

from solders.keypair import Keypair
from solders.pubkey import Pubkey

if "/opt/solator/lib" not in sys.path:
    sys.path.insert(0, "/opt/solator/lib")
try:
    from tradfi_engine import tradfi_venue_regime
except Exception:
    tradfi_venue_regime = lambda _b: ("regular", 1.0, 1.5, 1.0)

PULL_PX_MAGIC = b"etpull01"
IX_PULL_ORACLE = 98
PULL_FLAG_CLOSED = 1 << 0
PULL_FLAG_AUCTION = 1 << 1

BIND_HOST = os.environ.get("PULL_BIND_HOST", "127.0.0.1")
BIND_PORT = int(os.environ.get("PULL_BIND_PORT", "8789"))
STATE_PATH = Path(os.environ.get("STATE_JSON", "/opt/et-restore/devnet/state-v2.json"))
FAIR_PATH = Path(os.environ.get("FAIR_FILE", "/run/etpx/et_fair.json"))
COMP_PATH = Path(os.environ.get("COMP_FILE", "/run/etpx/tradfi_composite.json"))
KEY_PATH = os.environ.get("PULL_SIGNER_KEY", "/opt/et-restore/keys/keeper.json")

CRYPTO_BASES = {
    "BTC", "ETH", "SOL", "HYPE", "XRP", "BNB", "DOGE", "SUI", "AVAX", "LINK", "AAVE",
    "ADA", "LTC", "UNI", "ARB", "OP", "APT", "NEAR", "INJ", "TIA", "SEI", "WIF", "JUP",
}


def load_keypair(path: str) -> Keypair:
    if path and os.path.exists(path):
        raw = json.loads(Path(path).read_text(encoding="utf-8"))
        return Keypair.from_bytes(bytes(raw))
    return Keypair()


KP = load_keypair(KEY_PATH)
PUBKEY_BYTES = bytes(KP.pubkey())
PUBKEY_STR = str(KP.pubkey())


def load_markets():
    if not STATE_PATH.exists():
        return {}
    st = json.loads(STATE_PATH.read_text(encoding="utf-8"))
    mkts = st.get("markets") or {}
    out = {}
    items = mkts.items() if isinstance(mkts, dict) else [(m.get("symbol") or m.get("base"), m) for m in mkts]
    for k, v in items:
        if not k or not isinstance(v, dict):
            continue
        base = str(k).replace("-USDC", "").replace("xyz:", "").upper()
        m_pk = v.get("market") or (v.get("accounts") or {}).get("market")
        o_pk = v.get("oracle") or (v.get("accounts") or {}).get("oracle")
        if m_pk:
            out[base] = {"symbol": f"{base}-USDC", "base": base, "market": m_pk, "oracle": o_pk}
    return out


MARKETS = load_markets()


def build_ed25519_ix_data(pubkey_bytes: bytes, sig_bytes: bytes, msg_bytes: bytes) -> bytes:
    """Self-contained Solana Ed25519SigVerify precompile instruction payload (1 signature)."""
    hdr_len = 16  # 2B header + 14B offsets
    pk_off = hdr_len
    sig_off = pk_off + 32
    msg_off = sig_off + 64
    hdr = struct.pack(
        "<BBHHHHHHH",
        1, 0,
        sig_off, 0xFFFF,
        pk_off, 0xFFFF,
        msg_off, len(msg_bytes), 0xFFFF,
    )
    return hdr + pubkey_bytes + sig_bytes + msg_bytes


def read_live_price(base: str):
    """Read zero-Pyth consensus (px_usd, conf_usd, source) from tradfi_composite.json or et_fair.json."""
    now = time.time()
    if COMP_PATH.exists() and (now - COMP_PATH.stat().st_mtime) <= 20.0:
        try:
            comp = json.loads(COMP_PATH.read_text(encoding="utf-8")).get("markets") or {}
            if base in comp and float(comp[base].get("oracle") or 0) > 0:
                px = float(comp[base]["oracle"])
                raw = float(comp[base].get("raw") or px)
                conf = max(px * 0.0005, abs(raw - px) * 0.5)
                return px, conf, str(comp[base].get("source") or "tradfi-composite")
        except Exception:
            pass
    if FAIR_PATH.exists() and (now - FAIR_PATH.stat().st_mtime) <= 20.0:
        try:
            fair = json.loads(FAIR_PATH.read_text(encoding="utf-8"))
            if base in fair and isinstance(fair[base], list) and float(fair[base][0]) > 0:
                px = float(fair[base][0])
                conf = float(fair[base][1]) if len(fair[base]) > 1 else px * 0.0005
                return px, conf, "et-multi-venue-fair"
        except Exception:
            pass
    return None, None, None


def compute_tradfi_flags(base: str) -> int:
    if base in CRYPTO_BASES:
        return 0
    mode = tradfi_venue_regime(base)[0]
    flags = 0
    if any(k in mode for k in ("weekend", "holiday", "closed", "offhours", "overnight", "halt")):
        flags |= PULL_FLAG_CLOSED
    if "open_auction" in mode:
        flags |= PULL_FLAG_AUCTION
    return flags


def sign_pull_packet(base: str):
    m = MARKETS.get(base)
    if not m:
        return None, "unknown_market"
    px, conf, source = read_live_price(base)
    if not px or px <= 0:
        return None, "price_unavailable"
    now_s = int(time.time())
    px_raw = int(round(px * 1e8))
    conf_raw = max(1, int(round(conf * 1e8)))
    flags = compute_tradfi_flags(base)
    seq = now_s & 0xFFFFFFFF
    mk_bytes = bytes(Pubkey.from_string(m["market"]))
    msg = struct.pack("<8s32sqQqII", PULL_PX_MAGIC, mk_bytes, px_raw, conf_raw, now_s, flags, seq)
    assert len(msg) == 72
    sig = bytes(KP.sign_message(msg))
    ed_ix = build_ed25519_ix_data(PUBKEY_BYTES, sig, msg)
    return {
        "symbol": m["symbol"],
        "market": m["market"],
        "oracle": m["oracle"],
        "signer": PUBKEY_STR,
        "price_usd": px,
        "conf_usd": conf,
        "px_raw": px_raw,
        "conf_raw": conf_raw,
        "publish_time": now_s,
        "flags": flags,
        "session_closed": bool(flags & PULL_FLAG_CLOSED),
        "open_auction": bool(flags & PULL_FLAG_AUCTION),
        "source": source,
        "zero_pyth": True,
        "msg_b64": base64.b64encode(msg).decode(),
        "sig_b64": base64.b64encode(sig).decode(),
        "ed25519_ix_b64": base64.b64encode(ed_ix).decode(),
        "pull_ix_tag": IX_PULL_ORACLE,
    }, None


class Handler(BaseHTTPRequestHandler):
    def log_message(self, fmt, *args):
        pass

    def _send(self, code: int, obj: dict):
        body = json.dumps(obj).encode("utf-8")
        self.send_response(code)
        self.send_header("Content-Type", "application/json")
        self.send_header("Cache-Control", "no-store")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def do_GET(self):
        u = urllib.parse.urlparse(self.path)
        if u.path == "/health":
            return self._send(200, {
                "ok": True,
                "signer": PUBKEY_STR,
                "markets": len(MARKETS),
                "zero_pyth": True,
                "ts": int(time.time()),
            })
        if u.path == "/pull":
            qs = urllib.parse.parse_qs(u.query)
            raw_m = (qs.get("market") or qs.get("symbol") or [""])[0]
            base = raw_m.replace("-USDC", "").replace("xyz:", "").strip().upper()
            pkt, err = sign_pull_packet(base)
            if err:
                return self._send(404 if err == "unknown_market" else 503, {"error": err})
            return self._send(200, pkt)
        return self._send(404, {"error": "not_found"})


def main():
    srv = ThreadingHTTPServer((BIND_HOST, BIND_PORT), Handler)
    print(json.dumps({"event": "pull_signer_start", "bind": f"{BIND_HOST}:{BIND_PORT}", "signer": PUBKEY_STR, "markets": len(MARKETS)}), flush=True)
    srv.serve_forever()


if __name__ == "__main__":
    main()
