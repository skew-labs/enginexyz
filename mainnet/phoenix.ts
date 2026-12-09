// Server-side bridge for Mainnet Phoenix Perps (Flight) market catalog, books, accounts, and Solana Mainnet RPC.
// Runs strictly server-side so browser clients talk only to same-origin /api/phoenix/*.
import { PublicKey } from "@solana/web3.js";

const UPSTREAM = (process.env.PHOENIX_UPSTREAM_ORIGIN || "").replace(/\/$/, "");
export const MAINNET_USDC_MINT = "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v";
const TOKEN_PROG = new PublicKey("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const ATA_PROG = new PublicKey("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

export const MAINNET_RPC_URLS = Array.from(
  new Set(
    [
      process.env.SOLANA_MAINNET_RPC,
      process.env.NEXT_PUBLIC_MAINNET_RPC,
      "https://solana-rpc.publicnode.com",
      "https://api.mainnet-beta.solana.com",
    ].filter((x): x is string => Boolean(x && x.trim())),
  ),
);
const rpcCooldownUntil = new Map<string, number>();

export function getHealthyMainnetRpcUrl(): string {
  const now = Date.now();
  for (const u of MAINNET_RPC_URLS) {
    if ((rpcCooldownUntil.get(u) ?? 0) <= now) return u;
  }
  return "https://solana-rpc.publicnode.com";
}

export const PHOENIX_ALIASES: Record<string, string> = {
  CL: "WTIOIL",
  EUR: "EURUSD",
  GBP: "GBPUSD",
  JPY: "USDJPY",
  SP500: "SPY",
  SKHX: "SKHY",
};

export interface PhoenixMarketMeta {
  symbol: string;
  name?: string;
  category?: string;
  maxLeverage?: number;
  mark?: number | null;
  oracle?: number | null;
  mid?: number | null;
  volume?: number | null;
  openInterest?: number | null;
  takerFee?: number | null;
  makerFee?: number | null;
  postOnly?: boolean;
  isolatedOnly?: boolean;
  funding?: number | null;
  maintenanceBps?: number | null;
  session?: string | null;
  hours?: any;
  dp?: number | null;
  tick?: number | null;
  baseLotsDecimals?: number | null;
  logo?: string | null;
  change?: number | null;
  prev?: number | null;
  marketPubkey?: string | null;
  fundingInterval?: number | null;
  tags?: string[] | null;
}

let mktCache: { at: number; bySym: Map<string, PhoenixMarketMeta>; list: PhoenixMarketMeta[] } | null = null;
let mktInflight: Promise<Map<string, PhoenixMarketMeta>> | null = null;

export async function getPhoenixMarketsMap(): Promise<Map<string, PhoenixMarketMeta>> {
  if (!UPSTREAM) return mktCache?.bySym ?? new Map();
  const age = mktCache ? Date.now() - mktCache.at : Infinity;
  if (mktCache && age < 2_000) return mktCache.bySym;
  if (mktCache && age < 60_000) {
    if (!mktInflight) {
      mktInflight = (async () => {
        try {
          const r = await fetch(`${UPSTREAM}/api/live/markets`, { cache: "no-store", signal: AbortSignal.timeout(3500) });
          if (r.ok) {
            const j = await r.json();
            const arr: PhoenixMarketMeta[] = Array.isArray(j?.markets) ? j.markets : Array.isArray(j) ? j : [];
            const bySym = new Map<string, PhoenixMarketMeta>();
            for (const m of arr) if (m?.symbol) bySym.set(String(m.symbol).toUpperCase(), m);
            if (bySym.size > 0) mktCache = { at: Date.now(), bySym, list: arr };
          }
        } catch {} finally { mktInflight = null; }
        return mktCache?.bySym ?? new Map();
      })();
    }
    return mktCache.bySym;
  }
  if (!mktInflight) {
    mktInflight = (async () => {
      try {
        const r = await fetch(`${UPSTREAM}/api/live/markets`, {
          cache: "no-store",
          signal: AbortSignal.timeout(4500),
        });
        if (!r.ok) return mktCache?.bySym ?? new Map();
        const j = await r.json();
        const arr: PhoenixMarketMeta[] = Array.isArray(j?.markets) ? j.markets : Array.isArray(j) ? j : [];
        const bySym = new Map<string, PhoenixMarketMeta>();
        for (const m of arr) {
          if (m?.symbol) bySym.set(String(m.symbol).toUpperCase(), m);
        }
        if (bySym.size > 0) {
          mktCache = { at: Date.now(), bySym, list: arr };
        }
        return mktCache?.bySym ?? bySym;
      } catch {
        return mktCache?.bySym ?? new Map();
      } finally {
        mktInflight = null;
      }
    })();
  }
  return mktInflight;
}

export async function getPhoenixMarketsList(): Promise<PhoenixMarketMeta[]> {
  await getPhoenixMarketsMap();
  return mktCache?.list ?? [];
}

export function resolvePhoenixSymbol(base: string, map: Map<string, PhoenixMarketMeta>): PhoenixMarketMeta | null {
  const raw = base.replace(/-USDC$/i, "").trim();
  const up = raw.toUpperCase();
  const candidates = [up, PHOENIX_ALIASES[up]].filter(Boolean) as string[];
  for (const c of candidates) {
    const hit = map.get(c);
    if (hit) return hit;
  }
  return null;
}

export async function mainnetRpcRaw<T = any>(
  method: string,
  params: any[],
): Promise<{ result: T | null; error?: string }> {
  let lastErr = "mainnet_rpc_unavailable";
  const now = Date.now();
  const ordered = [
    ...MAINNET_RPC_URLS.filter((u) => (rpcCooldownUntil.get(u) ?? 0) <= now),
    ...MAINNET_RPC_URLS.filter((u) => (rpcCooldownUntil.get(u) ?? 0) > now),
  ];
  for (const url of ordered) {
    try {
      const r = await fetch(url, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ jsonrpc: "2.0", id: 1, method, params }),
        cache: "no-store",
        signal: AbortSignal.timeout(6500),
      });
      if (r.status === 429 || r.status === 402 || r.status === 403) {
        rpcCooldownUntil.set(url, Date.now() + 180_000);
        lastErr = `HTTP ${r.status}`;
        continue;
      }
      if (!r.ok) {
        if (r.status >= 500) rpcCooldownUntil.set(url, Date.now() + 30_000);
        lastErr = `HTTP ${r.status}`;
        continue;
      }
      const j = await r.json();
      if (j?.error) {
        const msg = String(j.error?.message || JSON.stringify(j.error));
        lastErr = msg;
        if (j.error?.code === -32429 || /rate limit|max usage|too many|limit reached/i.test(msg)) {
          rpcCooldownUntil.set(url, Date.now() + 180_000);
          continue;
        }
        return { result: null, error: lastErr };
      }
      return { result: (j?.result ?? null) as T | null };
    } catch (e: any) {
      rpcCooldownUntil.set(url, Date.now() + 30_000);
      lastErr = e?.message || "rpc_fetch_failed";
    }
  }
  return { result: null, error: lastErr };
}

export async function mainnetRpc<T = any>(method: string, params: any[]): Promise<T | null> {
  const { result } = await mainnetRpcRaw<T>(method, params);
  return result;
}

export const PHOENIX_COLLATERAL_ASSETS = [
  { symbol: "USDC", mint: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v", decimals: 6, weightPct: 100 },
  { symbol: "SOL", mint: "SOL", decimals: 9, weightPct: 80 },
  { symbol: "cbBTC", mint: "cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij", decimals: 8, weightPct: 80 },
  { symbol: "hSOL", mint: "he1iusmfkpAdwvxLNGV8Y1iSbj4rUy6yMhEA3fotn9A", decimals: 9, weightPct: 80 },
  { symbol: "JitoSOL", mint: "J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn", decimals: 9, weightPct: 80 },
  { symbol: "wETH", mint: "7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs", decimals: 8, weightPct: 75 },
  { symbol: "wHYPE", mint: "98sMhvDwXj1RQi5c5Mndm3vPe9cBqPrbLaufMXFNMh5g", decimals: 9, weightPct: 65 },
] as const;

const SPL_COLLATERAL = PHOENIX_COLLATERAL_ASSETS.filter((a) => a.mint !== "SOL");
export const PHOENIX_COLLATERAL_MINTS = new Map<string, (typeof PHOENIX_COLLATERAL_ASSETS)[number]>(
  SPL_COLLATERAL.map((a) => [a.mint, a]),
);

type SpotBalResult = { usdc: number; sol: number; spotTokens: Record<string, number>; ok: boolean };
const balCache: Map<string, { at: number; data: SpotBalResult }> = ((globalThis as any).__solatorBalCache ??= new Map());
const balInflight: Map<string, Promise<SpotBalResult>> = ((globalThis as any).__solatorBalInflight ??= new Map());

export async function readMainnetCollateralBalances(owner: string): Promise<SpotBalResult> {
  const hit = balCache.get(owner);
  if (hit && Date.now() - hit.at < 1500) return hit.data;
  const pending = balInflight.get(owner);
  if (pending) return pending;

  const work = (async (): Promise<SpotBalResult> => {
    try {
      const ownerPk = new PublicKey(owner);
      const ataKeys = SPL_COLLATERAL.map(
        (a) =>
          PublicKey.findProgramAddressSync(
            [ownerPk.toBuffer(), TOKEN_PROG.toBuffer(), new PublicKey(a.mint).toBuffer()],
            ATA_PROG,
          )[0].toBase58(),
      );
      // Single ultra-light Mainnet RPC call for SOL + all 6 SPL collateral ATAs
      const res = await mainnetRpc<{ value?: any[] }>("getMultipleAccounts", [
        [owner, ...ataKeys],
        { encoding: "jsonParsed", commitment: "confirmed" },
      ]);
      const vals = Array.isArray(res?.value) ? res.value : null;
      if (!vals) {
        return hit ? { ...hit.data, ok: false } : { usdc: 0, sol: 0, spotTokens: {}, ok: false };
      }
      const spotTokens: Record<string, number> = {};
      const lamports = Number(vals[0]?.lamports ?? 0);
      const sol = Number.isFinite(lamports) && lamports > 0 ? lamports / 1e9 : 0;
      if (sol > 0) spotTokens.SOL = sol;

      let usdc = 0;
      for (let i = 0; i < SPL_COLLATERAL.length; i++) {
        const meta = SPL_COLLATERAL[i];
        const info = vals[i + 1]?.data?.parsed?.info;
        const amt = Number(info?.tokenAmount?.uiAmount ?? 0);
        if (Number.isFinite(amt) && amt > 0) {
          spotTokens[meta.symbol] = amt;
          if (meta.symbol === "USDC") usdc += amt;
        }
      }
      // Fallback: if standard USDC ATA is empty, check all SPL USDC accounts owned by this wallet (e.g. legacy non-ATA Phantom/Ledger accounts)
      if (usdc === 0) {
        try {
          const fallbackRes = await mainnetRpc<{ value?: any[] }>("getTokenAccountsByOwner", [
            owner,
            { mint: MAINNET_USDC_MINT },
            { encoding: "jsonParsed", commitment: "confirmed" },
          ]);
          const accs = Array.isArray(fallbackRes?.value) ? fallbackRes.value : [];
          for (const a of accs) {
            const amt = Number(a?.account?.data?.parsed?.info?.tokenAmount?.uiAmount ?? 0);
            if (Number.isFinite(amt) && amt > 0) usdc += amt;
          }
          if (usdc > 0) spotTokens.USDC = usdc;
        } catch {}
      }
      const out: SpotBalResult = { usdc, sol, spotTokens, ok: true };
      balCache.set(owner, { at: Date.now(), data: out });
      if (balCache.size > 400) {
        const firstKey = balCache.keys().next().value;
        if (firstKey) balCache.delete(firstKey);
      }
      return out;
    } catch {
      return hit ? { ...hit.data, ok: false } : { usdc: 0, sol: 0, spotTokens: {}, ok: false };
    } finally {
      balInflight.delete(owner);
    }
  })();

  balInflight.set(owner, work);
  return work;
}

export async function readMainnetSpotBalances(owner: string): Promise<{ usdc: number; sol: number }> {
  const { usdc, sol } = await readMainnetCollateralBalances(owner);
  return { usdc, sol };
}


const bhCache: Map<string, { at: number; blockhash: string; lastValidBlockHeight: number }> = ((globalThis as any).__solatorBhCache ??= new Map());
const bhInflight: Map<string, Promise<{ blockhash: string; lastValidBlockHeight: number }>> = ((globalThis as any).__solatorBhInflight ??= new Map());

export async function getCachedMainnetBlockhash(
  commitment: "confirmed" | "finalized" = "confirmed",
  maxAgeMs = 1500,
): Promise<{ blockhash: string; lastValidBlockHeight: number }> {
  const hit = bhCache.get(commitment);
  if (hit && Date.now() - hit.at < maxAgeMs) {
    return { blockhash: hit.blockhash, lastValidBlockHeight: hit.lastValidBlockHeight };
  }
  const existing = bhInflight.get(commitment);
  if (existing) return existing;
  const p = (async () => {
    const r = await mainnetRpc<{ value?: { blockhash?: string; lastValidBlockHeight?: number } }>(
      "getLatestBlockhash",
      [{ commitment }],
    );
    if (!r?.value?.blockhash) {
      if (hit && Date.now() - hit.at < 15_000) {
        return { blockhash: hit.blockhash, lastValidBlockHeight: hit.lastValidBlockHeight };
      }
      throw new Error("Unable to fetch Mainnet blockhash.");
    }
    const out = { blockhash: r.value.blockhash, lastValidBlockHeight: r.value.lastValidBlockHeight ?? 0 };
    bhCache.set(commitment, { at: Date.now(), ...out });
    return out;
  })().finally(() => bhInflight.delete(commitment));
  bhInflight.set(commitment, p);
  return p;
}

export { UPSTREAM as PHOENIX_UPSTREAM };
