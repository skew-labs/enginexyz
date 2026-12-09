// Ultra-Low-Latency Mainnet Transaction Relay (SWQoS / Jito / Multi-RPC fanout).
// Dual-region Helius SWQoS (Frankfurt + Tokyo) + Jito Block Engine + Multi-RPC skipPreflight fanout.
// 40ms first watch, 25ms local / 120ms remote polling, 200ms rebroadcast until confirmed or 20s timeout.
// Security hardening: strict wire signature & allowlisted program inspection before fanout, timer cleanup on eviction,
// and bounded concurrent pending watch loops.
import { VersionedTransaction } from "@solana/web3.js";
import bs58 from "bs58";
import { MAINNET_RPC_URLS, mainnetRpc } from "./phoenix";
import { BASE_ALLOWED_PROGRAMS } from "./mainnetTxVerify";

export const HELIUS_TIP_ACCOUNTS = [
  "4ACfpUFoaSD9bfPdeu6DBt89gB6ENTeHBXCAi87NhDEE",
  "D2L6yPZ2FmmmTKPgzaMKdhu6EWZcTpLy1Vhx8uvZe7NZ",
  "9bnz4RShgq1hAnLnZbP8kbgBg1kEmcJBYQq3gQbmnSta",
  "5VY91ws6B2hMmBFRsXkoAAdsPHBJwRfBht4DXox3xkwn",
  "2nyhqdwKcJZR2vcqCyrYsaPVdAnFoJjiksCXJ7hfEYgD",
  "2q5pghRs6arqVjRvT5gfgWfWcHWmw1ZuCzphgd5KfWGJ",
  "wyvPkWjVZz1M8fHQnMMCDTQDbkManefNNhweYk5WkcF",
  "3KCKozbAaF75qEU33jtzozcJ29yJuaLJTy2jFdzUY8bT",
  "4vieeGHPYPG2MmyPRcYjdiDmmhN3ww7hsFNap8pVN3Ey",
  "4TQLFNWK8AovT1gFvda5jfw2oJeRMKEmw7aH6MGBJ3or",
];

export const JITO_TIP_ACCOUNTS = [
  "96gYZGLnJYVFmbjzopPSU6QiEV5fGqZNyN9nmNhvrZU5",
  "HFqU5x63VTqvQss8hp11i4wVV8bD44PvwucfZ2bU7gRe",
  "Cw8CFyM9FkoMi7K7Crf6HNQqf4uEMzpKw6QNghXLvLkY",
  "ADaUMid9yfUytqMBgopwjb2DTLSokTSzL1zt6iGPaS49",
  "DfXygSm4jCyNCybVYYK6DwvWqjKee8pbDmJGcLWNDXjh",
  "ADuUkR4vqLUMWXxW9gh6D6L8pMSawimctcNZ5pGwDcEt",
  "DttWaMuVvTiduZRnguLF7jNxTgiMBZ1hyAumKUiL2KRL",
  "3AVi9Tg9Uo68tJfuvoKvqKNWKkC5wPdSSdeBnizKZ6jT",
];

export const TIP_SWQOS = 5_000;
export const TIP_DUAL = 200_000;
export const pickHeliusTip = () => HELIUS_TIP_ACCOUNTS[Math.floor(Math.random() * HELIUS_TIP_ACCOUNTS.length)];

const HELIUS_TIPS = new Set(HELIUS_TIP_ACCOUNTS);
const JITO_TIPS = new Set(JITO_TIP_ACCOUNTS);

const SENDER_URLS = (
  process.env.HELIUS_SENDER_URLS ||
  "http://fra-sender.helius-rpc.com/fast?mev-protect=true,http://tyo-sender.helius-rpc.com/fast?mev-protect=true"
)
  .split(",")
  .map((s) => s.trim())
  .filter(Boolean);

const JITO_URLS = (
  process.env.JITO_TX_URLS ||
  "https://frankfurt.mainnet.block-engine.jito.wtf/api/v1/transactions,https://tokyo.mainnet.block-engine.jito.wtf/api/v1/transactions"
)
  .split(",")
  .map((s) => s.trim())
  .filter(Boolean);

const IS_LOCAL_AGAVE = MAINNET_RPC_URLS.some((u) => u.includes("127.0.0.1:8899") || u.includes("localhost:8899"));
const FIRST_WATCH_MS = Number(process.env.SEND_FIRST_WATCH_MS || (IS_LOCAL_AGAVE ? 40 : 120));
const WATCH_MS = Number(process.env.SEND_WATCH_MS || (IS_LOCAL_AGAVE ? 25 : 120));
const WATCH_FOR_MS = 4000;
const REBROADCAST_MS = Number(process.env.SEND_REBROADCAST_MS || 200);
const TIMEOUT_MS = Number(process.env.SEND_TIMEOUT_MS || 20_000);
const MAX_ACTIVE_PENDING = Number(process.env.SEND_MAX_PENDING || 120);
export const SOLATOR_REGION = process.env.SOLATOR_REGION || (IS_LOCAL_AGAVE ? "eu-central-1" : "ap-northeast-1");

export interface SendRecord {
  sig: string;
  receivedAt: number;
  status: "pending" | "confirmed" | "failed" | "expired";
  landedAt?: number;
  landedMs?: number;
  confirmedAt?: number;
  latencyMs?: number;
  sends: number;
  err?: any;
  reason?: string;
}

export function inspectWire(b64: string): {
  sig: string | null;
  heliusTip: number;
  jitoTip: number;
  allowed: boolean;
  rejectReason?: string;
} {
  try {
    const raw = Buffer.from(b64, "base64");
    if (raw.length < 64 || raw.length > 1644) {
      return { sig: null, heliusTip: 0, jitoTip: 0, allowed: false, rejectReason: "invalid_tx_size" };
    }
    const tx = VersionedTransaction.deserialize(raw);
    const sigBytes = tx.signatures?.[0];
    const sig = sigBytes && sigBytes.length === 64 && sigBytes.some((b) => b !== 0) ? bs58.encode(sigBytes) : null;
    if (!sig) {
      return { sig: null, heliusTip: 0, jitoTip: 0, allowed: false, rejectReason: "missing_tx_signature" };
    }
    const keys = tx.message.staticAccountKeys.map((k) => k.toBase58());
    const ixs = tx.message.compiledInstructions;
    if (!ixs.length || ixs.length > 32) {
      return { sig: null, heliusTip: 0, jitoTip: 0, allowed: false, rejectReason: "invalid_ix_count" };
    }
    let heliusTip = 0;
    let jitoTip = 0;
    for (const ix of ixs) {
      const prog = keys[ix.programIdIndex];
      if (!prog || !BASE_ALLOWED_PROGRAMS.has(prog)) {
        return { sig: null, heliusTip: 0, jitoTip: 0, allowed: false, rejectReason: "unsupported_program" };
      }
      if (prog !== "11111111111111111111111111111111" || ix.data.length < 12 || ix.data[0] !== 2) continue;
      const to = keys[ix.accountKeyIndexes[1]];
      const lamports = Number(Buffer.from(ix.data).readBigUInt64LE(4));
      if (!to) continue;
      if (HELIUS_TIPS.has(to)) heliusTip += lamports;
      if (JITO_TIPS.has(to)) jitoTip += lamports;
    }
    return { sig, heliusTip, jitoTip, allowed: true };
  } catch {
    return { sig: null, heliusTip: 0, jitoTip: 0, allowed: false, rejectReason: "malformed_tx" };
  }
}

async function postJsonRpc(url: string, payload: string, timeoutMs = 2500): Promise<boolean> {
  try {
    const r = await fetch(url, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: payload,
      signal: AbortSignal.timeout(timeoutMs),
    });
    if (!r.ok) return false;
    const j = await r.json().catch(() => null);
    if (j && typeof j === "object" && "error" in j && j.error) return false;
    return true;
  } catch {
    return false;
  }
}

class PhoenixSender {
  recs = new Map<string, SendRecord>();
  stopFns = new Map<string, () => void>();
  waiters = new Map<string, Set<() => void>>();
  landed: number[] = [];
  confirmed: number[] = [];
  routeStats = { swqos: 0, swqosErr: 0, jito: 0, rpcFanout: 0 };

  private wake(sig: string) {
    const set = this.waiters.get(sig);
    if (!set) return;
    for (const fn of set) fn();
    if (this.recs.get(sig)?.status !== "pending") this.waiters.delete(sig);
  }

  private fanout(b64: string, heliusTip: number, jitoTip: number, rec: SendRecord) {
    const rpcBody = JSON.stringify({
      jsonrpc: "2.0",
      id: 1,
      method: "sendTransaction",
      params: [b64, { encoding: "base64", skipPreflight: true, maxRetries: 0 }],
    });
    // 1. Dual-region Helius SWQoS fanout (FRA + TYO) when carrying >= 5k lamport Helius tip
    if (heliusTip >= TIP_SWQOS) {
      for (const base of SENDER_URLS) {
        const u = heliusTip < TIP_DUAL ? base + (base.includes("?") ? "&" : "?") + "swqos_only=true" : base;
        void postJsonRpc(u, rpcBody, 2500).then((ok) => {
          if (ok) this.routeStats.swqos++;
          else this.routeStats.swqosErr++;
        });
      }
    }
    // 2. Dual-region Jito Block Engine fanout when carrying Jito tip
    if (jitoTip >= 1_000) {
      for (const ju of JITO_URLS) {
        void postJsonRpc(ju, rpcBody, 2500).then((ok) => {
          if (ok) this.routeStats.jito++;
        });
      }
    }
    // 3. Multi-RPC parallel broadcast (local Agave 1ms node first + backup public RPCs)
    rec.sends++;
    for (const url of MAINNET_RPC_URLS) {
      void postJsonRpc(url, rpcBody, 3000).then((ok) => {
        if (ok) this.routeStats.rpcFanout++;
      });
    }
  }

  async submit(b64: string, waitMs = 6000): Promise<{ ok: true; rec: SendRecord } | { ok: false; error: string; sig?: string }> {
    const inspected = inspectWire(b64);
    if (!inspected.allowed || !inspected.sig) {
      return { ok: false, error: inspected.rejectReason || "invalid_transaction" };
    }
    const { sig, heliusTip, jitoTip } = inspected;

    const existing = this.recs.get(sig);
    if (existing) {
      if (existing.status === "pending" && waitMs > 0) await this.waitFor(sig, waitMs);
      return { ok: true, rec: existing };
    }

    if (this.stopFns.size >= MAX_ACTIVE_PENDING) {
      return { ok: false, error: "relay_busy", sig };
    }

    const rec: SendRecord = {
      sig,
      receivedAt: Date.now(),
      status: "pending",
      sends: 0,
    };
    this.recs.set(sig, rec);
    if (this.recs.size > 500) {
      const oldest = this.recs.keys().next().value;
      if (oldest) {
        this.stopFns.get(oldest)?.();
        this.stopFns.delete(oldest);
        this.wake(oldest);
        this.waiters.delete(oldest);
        this.recs.delete(oldest);
      }
    }

    // Immediate parallel fanout across FRA+TYO SWQoS + Jito + local Agave + multi-RPC!
    this.fanout(b64, heliusTip, jitoTip, rec);

    let looking = false;
    let watch: ReturnType<typeof setInterval> | null = null;
    let tick: ReturnType<typeof setInterval> | null = null;
    let startWatch: ReturnType<typeof setTimeout> | null = null;

    const stopTimers = () => {
      if (startWatch) { clearTimeout(startWatch); startWatch = null; }
      if (watch) { clearInterval(watch); watch = null; }
      if (tick) { clearInterval(tick); tick = null; }
      this.stopFns.delete(sig);
    };
    this.stopFns.set(sig, stopTimers);

    const look = async () => {
      if (rec.status !== "pending" || looking) return;
      looking = true;
      try {
        const st = await mainnetRpc<{ value?: ({ confirmationStatus?: string; err?: any } | null)[] }>(
          "getSignatureStatuses",
          [[sig], { searchTransactionHistory: false }],
        );
        const v = st?.value?.[0];
        if (!v) return;
        const now = Date.now();
        if (rec.landedAt == null) {
          rec.landedAt = now;
          rec.landedMs = now - rec.receivedAt;
          this.landed.push(rec.landedMs);
          if (this.landed.length > 500) this.landed.shift();
        }
        if (v.err) {
          rec.status = "failed";
          rec.err = v.err;
          rec.confirmedAt = now;
          rec.latencyMs = now - rec.receivedAt;
          rec.reason = `Transaction failed on-chain: ${JSON.stringify(v.err)}`;
          stopTimers();
          this.wake(sig);
          return;
        }
        if (v.confirmationStatus === "confirmed" || v.confirmationStatus === "finalized") {
          rec.status = "confirmed";
          rec.confirmedAt = now;
          rec.latencyMs = now - rec.receivedAt;
          this.confirmed.push(rec.latencyMs);
          if (this.confirmed.length > 500) this.confirmed.shift();
          stopTimers();
          this.wake(sig);
        }
      } catch {
      } finally {
        looking = false;
      }
    };

    startWatch = setTimeout(() => {
      startWatch = null;
      if (rec.status !== "pending") return;
      void look();
      watch = setInterval(() => {
        if (rec.status !== "pending" || Date.now() - rec.receivedAt > WATCH_FOR_MS) {
          if (watch) { clearInterval(watch); watch = null; }
          return;
        }
        void look();
      }, WATCH_MS);
      watch.unref?.();
    }, FIRST_WATCH_MS);
    startWatch.unref?.();

    tick = setInterval(() => {
      if (rec.status !== "pending") { stopTimers(); return; }
      if (Date.now() - rec.receivedAt > TIMEOUT_MS) {
        rec.status = "expired";
        rec.reason = "Transaction expired before confirmation.";
        stopTimers();
        this.wake(sig);
        return;
      }
      this.fanout(b64, heliusTip, jitoTip, rec);
      void look();
    }, REBROADCAST_MS);
    tick.unref?.();

    if (waitMs > 0) {
      await this.waitFor(sig, Math.min(waitMs, TIMEOUT_MS));
    }
    return { ok: true, rec };
  }

  private waitFor(sig: string, ms: number): Promise<void> {
    const rec = this.recs.get(sig);
    if (!rec || rec.status !== "pending") return Promise.resolve();
    return new Promise<void>((resolve) => {
      const done = () => {
        clearTimeout(t);
        this.waiters.get(sig)?.delete(done);
        resolve();
      };
      const t = setTimeout(done, ms);
      t.unref?.();
      let set = this.waiters.get(sig);
      if (!set) { set = new Set(); this.waiters.set(sig, set); }
      set.add(done);
    });
  }

  stats() {
    const q = (arr: number[], p: number) => {
      if (!arr.length) return null;
      const s = [...arr].sort((a, b) => a - b);
      return s[Math.min(s.length - 1, Math.floor(p * s.length))];
    };
    return {
      region: SOLATOR_REGION,
      localAgave: IS_LOCAL_AGAVE,
      senderEndpoints: SENDER_URLS.length,
      jitoEndpoints: JITO_URLS.length,
      rpcEndpoints: MAINNET_RPC_URLS.length,
      activePending: this.stopFns.size,
      firstWatchMs: FIRST_WATCH_MS,
      watchMs: WATCH_MS,
      rebroadcastMs: REBROADCAST_MS,
      confirmed: { n: this.confirmed.length, p50: q(this.confirmed, 0.5), p90: q(this.confirmed, 0.9) },
      landed: { n: this.landed.length, p50: q(this.landed, 0.5), p90: q(this.landed, 0.9) },
      routes: this.routeStats,
    };
  }
}

const g = globalThis as unknown as { __solatorPhxSender?: PhoenixSender };
export const phoenixSender = () => (g.__solatorPhxSender ??= new PhoenixSender());
