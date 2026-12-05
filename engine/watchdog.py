#!/usr/bin/env python3
"""
Solator Self-Healing Liveness Watchdog Engine (/opt/solator/bin/solator_watchdog.py)

Detects BOTH hard crashes AND silent liveness stalls (frozen oracle feeds, unpriced markets,
chain_age_s drift, stale quote ladders, frozen chart bridge, dead local HTTP/RPC endpoints)
and auto-recovers affected units with 2-strike hysteresis, exponential cooldown, hourly
circuit-breaker caps, atomic JSON telemetry (/run/etpx/watchdog_status.json), and JSONL
incident logs (/var/log/solator-watchdog.jsonl).

Role modes:
  - WATCHDOG_ROLE=et-web  : supervises full TradFi + UI stack on Tokyo et-web
  - WATCHDOG_ROLE=et-node : supervises ONLY solator-ui.service on Frankfurt et-node
                            (NEVER touches everytick/rvbot/everytick-maker/agave-rpc!)
"""
import json
import os
import re
import socket
import subprocess
import time
import urllib.request
from pathlib import Path

ROLE = os.environ.get("WATCHDOG_ROLE", "et-web")
INTERVAL_S = float(os.environ.get("WATCHDOG_INTERVAL_S", "15"))
STRIKES_TO_RESTART = int(os.environ.get("WATCHDOG_STRIKES", "2"))
BASE_COOLDOWN_S = float(os.environ.get("WATCHDOG_COOLDOWN_S", "45"))
MAX_COOLDOWN_S = float(os.environ.get("WATCHDOG_MAX_COOLDOWN_S", "300"))
MAX_RESTARTS_PER_HR = int(os.environ.get("WATCHDOG_MAX_HR", "8"))

STATUS_PATH = Path(os.environ.get("WATCHDOG_STATUS_PATH", "/run/etpx/watchdog_status.json"))
LOG_PATH = Path(os.environ.get("WATCHDOG_LOG_PATH", "/var/log/solator-watchdog.jsonl"))

STATE = {}  # unit -> {"strikes": int, "cooldown_s": float, "last_restart": float, "restarts_hr": [ts], "healthy_since": float}


def sh(cmd, timeout=6):
    r = subprocess.run(cmd, capture_output=True, text=True, timeout=timeout)
    return r.returncode, r.stdout.strip(), r.stderr.strip()


def unit_active(unit: str) -> bool:
    rc, out, _ = sh(["systemctl", "is-active", unit], timeout=4)
    return rc == 0 and out == "active"


def unit_uptime_s(unit: str) -> float:
    rc, out, _ = sh(["systemctl", "show", "-p", "ActiveEnterTimestampMonotonic", "--value", unit], timeout=4)
    if rc != 0 or not out.isdigit():
        return 9999.0
    enter_us = int(out)
    if enter_us <= 0:
        return 0.0
    mono_us = int(time.monotonic() * 1_000_000)
    return max(0.0, (mono_us - enter_us) / 1_000_000.0)


def tcp_ok(host: str, port: int, timeout=2.0) -> bool:
    try:
        with socket.create_connection((host, port), timeout=timeout):
            return True
    except Exception:
        return False


def http_json(url: str, timeout=3.0):
    req = urllib.request.Request(url, headers={"user-agent": "solator-watchdog"})
    with urllib.request.urlopen(req, timeout=timeout) as r:
        if r.status != 200:
            raise RuntimeError(f"http_{r.status}")
        return json.loads(r.read().decode("utf-8"))


def file_age_s(path: str) -> float:
    p = Path(path)
    if not p.exists():
        return 999999.0
    return max(0.0, time.time() - p.stat().st_mtime)


def last_journal_lines(unit: str, n: int = 8):
    rc, out, _ = sh(["journalctl", "-u", unit, "-n", str(n), "--no-pager", "-o", "cat"], timeout=5)
    return out.splitlines() if rc == 0 and out else []


# ---- Per-Service Deep Liveness Probes (return (ok: bool, detail: str)) ----

def probe_rust_oracle():
    if not unit_active("everytick-oracle-dry.service"):
        return False, "unit_not_active"
    try:
        d = http_json("http://127.0.0.1:8787/prices", timeout=2.5)
        ms = d.get("markets") or []
        ok_n = sum(1 for m in ms if m.get("status") == "ok" and float(m.get("price") or 0) > 0)
        if len(ms) < 110 or ok_n < 90:
            return False, f"low_coverage total={len(ms)} ok={ok_n}"
        ages = sorted(int(m.get("age_ms") or 0) for m in ms if m.get("status") == "ok")
        p50 = ages[len(ages) // 2] if ages else 99999
        if p50 > 10000:
            return False, f"stale_median age_ms={p50}"
        return True, f"ok total={len(ms)} ok={ok_n} p50={p50}ms"
    except Exception as e:
        return False, f"http_err:{str(e)[:80]}"


def probe_keeper():
    if not unit_active("et-live-keeper.service"):
        return False, "unit_not_active"
    up = unit_uptime_s("et-live-keeper.service")
    if up < 45:
        return True, f"warmup {int(up)}s"
    comp_age = file_age_s("/run/etpx/tradfi_composite.json")
    fair_age = file_age_s("/run/etpx/et_fair.json")
    if comp_age > 25:
        return False, f"tradfi_composite_stale {comp_age:.1f}s"
    if fair_age > 30:
        return False, f"et_fair_stale {fair_age:.1f}s"
    # Parse latest structured JSON heartbeat from journalctl
    lines = last_journal_lines("et-live-keeper.service", 12)
    hb = None
    for line in reversed(lines):
        if line.startswith("{") and '"chain_age_s"' in line:
            try:
                hb = json.loads(line)
                break
            except Exception:
                pass
    if hb:
        hb_age = time.time() - float(hb.get("t") or 0)
        if hb_age > 90:
            return False, f"heartbeat_frozen {hb_age:.0f}s"
        unp = hb.get("unpriced") or []
        max_chain = float((hb.get("chain_age_s") or {}).get("max") or 0)
        tx_pct = float(hb.get("tx_success_pct") or 100.0)
        if len(unp) > 2:
            return False, f"unpriced_markets={len(unp)}:{unp[:4]}"
        if max_chain > 120.0:
            return False, f"chain_age_max={max_chain:.1f}s"
        if tx_pct < 70.0 and int(hb.get("txs") or 0) > 20:
            return False, f"low_tx_success={tx_pct:.1f}%"
        return True, f"priced={hb.get('priced')}/{hb.get('markets')} max_age={max_chain:.1f}s tx={tx_pct:.1f}%"
    return True, f"files_fresh comp={comp_age:.1f}s fair={fair_age:.1f}s"


def probe_hlmm():
    if not unit_active("et-hlmm.service"):
        return False, "unit_not_active"
    up = unit_uptime_s("et-hlmm.service")
    if up < 30:
        return True, f"warmup {int(up)}s"
    mids_age = file_age_s("/run/etpx/hl_mids.json")
    if mids_age > 35:
        return False, f"hl_mids_stale {mids_age:.1f}s"
    cache_age = file_age_s("/opt/et-restore/mm2/hl_book_cache_v2.json")
    if cache_age > 180:
        return False, f"book_cache_stale {cache_age:.0f}s"
    return True, f"ok mids_age={mids_age:.1f}s cache_age={cache_age:.0f}s"


def probe_multi_mm():
    if not unit_active("et-multi-mm.service"):
        return False, "unit_not_active"
    up = unit_uptime_s("et-multi-mm.service")
    if up < 30:
        return True, f"warmup {int(up)}s"
    # Verify recent journal output within 120s
    rc, out, _ = sh(["journalctl", "-u", "et-multi-mm.service", "--since", "120 seconds ago", "-n", "1", "--no-pager", "-o", "cat"], timeout=4)
    if rc == 0 and not out:
        return False, "no_heartbeat_120s"
    return True, "ok"


def probe_chart_bridge():
    if not unit_active("solator-chart-bridge.service"):
        return False, "unit_not_active"
    try:
        d = http_json("http://127.0.0.1:19991/health", timeout=3.0)
        if not d.get("ok"):
            return False, f"health_not_ok:{d}"
        n_syms = int(d.get("oracle_syms") or 0)
        if n_syms < 100:
            return False, f"oracle_syms_low={n_syms}"
        return True, f"ok syms={n_syms} cached={d.get('cached', 0)}"
    except Exception as e:
        return False, f"http_err:{str(e)[:80]}"


def probe_solator_ui():
    if not unit_active("solator-ui.service"):
        return False, "unit_not_active"
    url = "http://127.0.0.1:3200/api/phoenix/send?stats=1" if ROLE == "et-node" else "http://127.0.0.1:3200/api/markets"
    try:
        d = http_json(url, timeout=4.0)
        if ROLE == "et-web":
            n = len(d.get("markets") or d) if isinstance(d, (dict, list)) else 0
            if n < 50:
                return False, f"markets_low={n}"
            return True, f"ok markets={n}"
        return True, f"ok region={d.get('region', 'fra')}"
    except Exception as e:
        return False, f"http_err:{str(e)[:80]}"


def probe_unit_and_port(unit: str, port: int = 0):
    if not unit_active(unit):
        return False, "unit_not_active"
    if port and not tcp_ok("127.0.0.1", port, timeout=2.0):
        return False, f"port_{port}_closed"
    return True, f"ok{f' :{port}' if port else ''}"


def get_checks():
    if ROLE == "et-node":
        # Strictly isolate to solator-ui.service on Frankfurt trading host (NEVER touch money-path services!)
        return [("solator-ui.service", probe_solator_ui)]
    return [
        ("everytick-oracle-dry.service", probe_rust_oracle),
        ("et-live-keeper.service", probe_keeper),
        ("et-hlmm.service", probe_hlmm),
        ("et-multi-mm.service", probe_multi_mm),
        ("solator-chart-bridge.service", probe_chart_bridge),
        ("solator-pull-oracle.service", lambda: probe_unit_and_port("solator-pull-oracle.service", 8789)),
        ("solator-jit-engine.service", lambda: probe_unit_and_port("solator-jit-engine.service", 8910)),
        ("et-rpc-proxy.service", lambda: probe_unit_and_port("et-rpc-proxy.service", 8898)),
        ("et-txsend2.service", lambda: probe_unit_and_port("et-txsend2.service", 8897)),
        ("et-crank2.service", lambda: probe_unit_and_port("et-crank2.service", 0)),
        ("solator-vault-standby.service", lambda: probe_unit_and_port("solator-vault-standby.service", 0)),
        ("solator-ui.service", probe_solator_ui),
    ]


def log_incident(event: dict):
    try:
        LOG_PATH.parent.mkdir(parents=True, exist_ok=True)
        with open(LOG_PATH, "a", encoding="utf-8") as f:
            f.write(json.dumps(event) + "\n")
    except Exception:
        pass
    print(json.dumps(event), flush=True)


def run_once():
    now = time.time()
    report = {"ts": round(now, 3), "role": ROLE, "healthy": True, "services": {}}
    for unit, fn in get_checks():
        st = STATE.setdefault(unit, {
            "strikes": 0, "cooldown_s": BASE_COOLDOWN_S,
            "last_restart": 0.0, "restarts_hr": [], "healthy_since": now, "total_restarts": 0,
        })
        st["restarts_hr"] = [t for t in st["restarts_hr"] if now - t < 3600.0]
        ok, detail = fn()
        action = "none"
        if ok:
            if st["strikes"] > 0:
                log_incident({"ts": round(now, 3), "event": "recovered", "unit": unit, "detail": detail})
            st["strikes"] = 0
            if now - st["healthy_since"] > 600.0:
                st["cooldown_s"] = BASE_COOLDOWN_S
        else:
            report["healthy"] = False
            st["strikes"] += 1
            st["healthy_since"] = now
            if st["strikes"] >= STRIKES_TO_RESTART:
                since_last = now - st["last_restart"]
                if len(st["restarts_hr"]) >= MAX_RESTARTS_PER_HR:
                    action = "circuit_open_max_hr"
                    log_incident({"ts": round(now, 3), "event": "circuit_open", "unit": unit, "reason": detail, "restarts_hr": len(st["restarts_hr"])})
                elif since_last < st["cooldown_s"]:
                    action = f"cooldown_{int(st['cooldown_s'] - since_last)}s"
                else:
                    rc, _, err = sh(["systemctl", "restart", unit], timeout=15)
                    st["last_restart"] = now
                    st["restarts_hr"].append(now)
                    st["total_restarts"] += 1
                    st["strikes"] = 0
                    st["cooldown_s"] = min(MAX_COOLDOWN_S, st["cooldown_s"] * 2.0)
                    action = "restarted" if rc == 0 else f"restart_failed:{err[:60]}"
                    log_incident({
                        "ts": round(now, 3), "event": "auto_restart", "unit": unit,
                        "reason": detail, "rc": rc, "next_cooldown_s": st["cooldown_s"],
                        "total_restarts": st["total_restarts"],
                    })
        report["services"][unit] = {
            "ok": ok, "detail": detail, "strikes": st["strikes"],
            "restarts_1h": len(st["restarts_hr"]), "total_restarts": st["total_restarts"],
            "action": action,
        }
    try:
        STATUS_PATH.parent.mkdir(parents=True, exist_ok=True)
        tmp = str(STATUS_PATH) + ".tmp"
        with open(tmp, "w", encoding="utf-8") as f:
            json.dump(report, f, indent=2)
        os.replace(tmp, STATUS_PATH)
    except Exception:
        pass
    return report


def main():
    log_incident({"ts": round(time.time(), 3), "event": "watchdog_start", "role": ROLE, "interval_s": INTERVAL_S})
    while True:
        try:
            run_once()
        except Exception as e:
            log_incident({"ts": round(time.time(), 3), "event": "loop_error", "err": repr(e)[:160]})
        time.sleep(INTERVAL_S)


if __name__ == "__main__":
    main()
