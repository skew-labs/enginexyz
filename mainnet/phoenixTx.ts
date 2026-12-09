// Direct Non-Custodial Mainnet Phoenix Perpetuals Transaction Builder (@ellipsis-labs/rise + perp-api.phoenix.trade).
// Uses configured Solana Mainnet RPC (local Agave node recommended, with automatic 429 failover); feePayer === user wallet (100% non-custodial).
import {
  AddressLookupTableAccount,
  ComputeBudgetProgram,
  PublicKey,
  SystemProgram,
  Transaction,
  TransactionInstruction,
  TransactionMessage,
  VersionedTransaction,
} from "@solana/web3.js";
import { AccountRole } from "@solana/kit";
import * as venue from "@ellipsis-labs/rise";
import { TIP_SWQOS, pickHeliusTip } from "./phoenixSender";
import { verifyMainnetTx } from "./mainnetTxVerify";
import {
  MAINNET_USDC_MINT,
  getCachedMainnetBlockhash,
  getHealthyMainnetRpcUrl,
  getPhoenixMarketsMap,
  mainnetRpc,
  mainnetRpcRaw,
} from "./phoenix";

const PHOENIX_API_URL = (process.env.PHOENIX_PERP_API_URL || "https://perp-api.phoenix.trade").replace(/\/$/, "");
const PHOENIX_MAINNET_ALT = new PublicKey("9s9wVKWUxsawPPEHwKaTuK7SKnfLSrxDRyVdRshuwwsi");
const SOL_MINT = "So11111111111111111111111111111111111111112";
const REGISTER_MIN_LAMPORTS = 29_000_000n;
const SOL_FEE_RESERVE = 2_000_000n;

const COLLATERAL_DECIMALS = new Map<string, { symbol: string; decimals: number }>([
  [MAINNET_USDC_MINT, { symbol: "USDC", decimals: 6 }],
  [SOL_MINT, { symbol: "SOL", decimals: 9 }],
  ["SOL", { symbol: "SOL", decimals: 9 }],
  ["cbbtcf3aa214zXHbiAZQwf4122FBYbraNdFqgw4iMij", { symbol: "cbBTC", decimals: 8 }],
  ["J1toso1uCk3RLmjorhTtrVwY9HJ7X8V9yYac6Y7kGCPn", { symbol: "JitoSOL", decimals: 9 }],
  ["he1iusmfkpAdwvxLNGV8Y1iSbj4rUy6yMhEA3fotn9A", { symbol: "hSOL", decimals: 9 }],
  ["7vfCXTUXx5WJV5JADk17DUJ4ksgau7utNKj4b963voxs", { symbol: "wETH", decimals: 8 }],
  ["98sMhvDwXj1RQi5c5Mndm3vPe9cBqPrbLaufMXFNMh5g", { symbol: "wHYPE", decimals: 9 }],
]);

function parsePosNum(v: unknown, max = 1e12): number | null {
  const n = Number(v);
  return Number.isFinite(n) && n > 0 && n < max ? n : null;
}

function parsePosAtoms(v: unknown): bigint | null {
  if (typeof v !== "string" && typeof v !== "number") return null;
  const s = String(v).trim();
  if (!/^\d{1,18}$/.test(s)) return null;
  const bi = BigInt(s);
  return bi > 0n ? bi : null;
}

const g = globalThis as any;

function getClient(): any {
  if (!g.__solatorRiseClient) {
    const rpcUrl = getHealthyMainnetRpcUrl();
    g.__solatorRiseClient = venue.createPhoenixClient({
      apiUrl: PHOENIX_API_URL,
      rpcUrl,
      ws: false,
      exchangeMetadata: {
        rpc: { url: rpcUrl, enabled: true, pollIntervalMs: 0, ttlMs: 30 * 60_000 },
      },
    });
  }
  return g.__solatorRiseClient;
}

async function ensureReady(): Promise<any> {
  const client = getClient();
  if (!g.__solatorRiseReady) {
    g.__solatorRiseReady = client.exchange.ready().catch((e: any) => {
      g.__solatorRiseReady = null;
      throw e;
    });
  }
  await g.__solatorRiseReady;
  return client;
}

function ixClient(client: any) {
  return {
    addresses: {
      phoenixProgramAddress: venue.PHOENIX_PROGRAM_ADDRESS,
      logAuthorityAddress: venue.PHOENIX_LOG_AUTHORITY_ADDRESS,
      globalConfigurationAddress: venue.PHOENIX_GLOBAL_CONFIGURATION_ADDRESS,
      usdcMintAddress: venue.USDC_MINT_ADDRESS,
      emberStateAddress: venue.EMBER_STATE_ADDRESS,
    },
    exchange: client.exchange,
    fetchAccount: async (address: string) => {
      const r = await mainnetRpc<{ value?: { data?: [string, string] } }>("getAccountInfo", [
        String(address),
        { encoding: "base64", commitment: "confirmed" },
      ]);
      if (!r?.value?.data?.[0]) throw new Error("account not found " + address);
      return { data: new Uint8Array(Buffer.from(r.value.data[0], "base64")) };
    },
  };
}

function toIx(ix: any): TransactionInstruction {
  return new TransactionInstruction({
    programId: new PublicKey(ix.programAddress || ix.programId),
    keys: (ix.accounts || ix.keys || []).map((a: any) => ({
      pubkey: new PublicKey(a.address || a.pubkey),
      isSigner:
        a.role === AccountRole.READONLY_SIGNER ||
        a.role === AccountRole.WRITABLE_SIGNER ||
        a.isSigner === true,
      isWritable:
        a.role === AccountRole.WRITABLE ||
        a.role === AccountRole.WRITABLE_SIGNER ||
        a.isWritable === true,
    })),
    data: Buffer.from(ix.data),
  });
}

async function getPhoenixAlts(): Promise<AddressLookupTableAccount[]> {
  if (g.__solatorPhxAlts && Date.now() - g.__solatorPhxAlts.at < 300_000) {
    return g.__solatorPhxAlts.alts;
  }
  try {
    const r = await mainnetRpc<{ value?: { data?: [string, string] } }>("getAccountInfo", [
      PHOENIX_MAINNET_ALT.toBase58(),
      { encoding: "base64", commitment: "confirmed" },
    ]);
    if (r?.value?.data?.[0]) {
      const state = AddressLookupTableAccount.deserialize(Buffer.from(r.value.data[0], "base64"));
      const alts = [new AddressLookupTableAccount({ key: PHOENIX_MAINNET_ALT, state })];
      g.__solatorPhxAlts = { at: Date.now(), alts };
      return alts;
    }
  } catch {}
  return g.__solatorPhxAlts?.alts ?? [];
}

async function getBlockhash(commitment: "confirmed" | "finalized" = "confirmed"): Promise<string> {
  const { blockhash } = await getCachedMainnetBlockhash(commitment, 1500);
  return blockhash;
}

async function getPriorityMicroLamports(): Promise<number> {
  const hit = g.__solatorPrioFee;
  if (hit && Date.now() - hit.at < 5000) return hit.fee;
  if (g.__solatorPrioInflight) return g.__solatorPrioInflight;
  g.__solatorPrioInflight = (async () => {
    try {
      const rows = await mainnetRpc<Array<{ prioritizationFee?: number }>>("getRecentPrioritizationFees", [
        ["EMBERpYNE6ehWmXymZZS2skiFmCa9V5dp14e1iduM5qy"],
      ]);
      if (Array.isArray(rows) && rows.length) {
        const vals = rows.map((x) => Number(x?.prioritizationFee ?? 0)).filter((n) => n > 0).sort((a, b) => a - b);
        const p75 = vals.length ? vals[Math.floor(vals.length * 0.75)] : 50_000;
        const fee = Math.min(250_000, Math.max(35_000, Math.round(p75 * 1.25)));
        g.__solatorPrioFee = { at: Date.now(), fee };
        return fee;
      }
    } catch {}
    const fallback = hit?.fee ?? 100_000;
    g.__solatorPrioFee = { at: Date.now(), fee: fallback };
    return fallback;
  })().finally(() => { g.__solatorPrioInflight = null; });
  return g.__solatorPrioInflight;
}

async function traderSubExists(authority: string, subaccountIndex = 0): Promise<boolean> {
  const subKey = `${authority}:${subaccountIndex}`;
  const subCache: Map<string, number> = (g.__solatorSubExists ??= new Map());
  const subHit = subCache.get(subKey);
  if (subHit && Date.now() - subHit < 60_000) return true;
  try {
    const addr = await venue.getPhoenixTraderSubaccountAddress({
      authority: authority as any,
      traderPdaIndex: 0,
      subaccountIndex,
    });
    const res = await mainnetRpcRaw<{ value?: { lamports?: number } | null }>("getAccountInfo", [
      String(addr),
      { encoding: "base64", commitment: "confirmed" },
    ]);
    if (!res.error) {
      const ok = Boolean(res.result?.value && (res.result.value.lamports ?? 0) > 0);
      if (ok) subCache.set(subKey, Date.now());
      return ok;
    }
  } catch {}
  if (subaccountIndex === 0) {
    try {
      const r = await fetch(`${PHOENIX_API_URL}/v1/trader/state/${encodeURIComponent(authority)}?traderPdaIndex=0`, {
        cache: "no-store",
        signal: AbortSignal.timeout(4000),
      });
      if (r.ok) {
        const j = await r.json();
        const st = j?.snapshot?.capabilities?.state;
        return Boolean(j?.snapshot && st && st !== "uninitialized");
      }
    } catch {}
  }
  return false;
}

function readableSimError(err: any, logs: string[] = []): string {
  const text = [String(err ? JSON.stringify(err) : ""), ...logs].join("\n");
  if (/insufficient funds|0x1\b/i.test(text)) return "Insufficient SOL or token balance in your wallet for this transaction.";
  if (/Insufficient.*collateral|0x5004|MarginInsufficient/i.test(text)) return "Insufficient margin collateral for this order size. Lower size or deposit more collateral.";
  if (/TraderNotFound|AccountNotInitialized|0xbc4/i.test(text)) return "Activate your Mainnet margin account first.";
  if (/price band|slippage/i.test(text)) return "Price moved past your slippage limit. Increase slippage or try again.";
  if (/min.*lot|zero.*lot|OrderSize/i.test(text)) return "Order size is below the minimum lot size for this market.";
  const lastLog = logs.filter((l) => /^Program log: /.test(l) && !/Instruction:|invoke|consumed|success/i.test(l)).pop();
  if (lastLog) return lastLog.replace(/^Program log: /, "").slice(0, 140);
  return "Mainnet simulation failed. Check margin balance and order size.";
}


async function buildAutoDelegateIxs(
  client: any,
  authority: string,
  session: string,
): Promise<{ rawIxs: any[]; extraIxs: TransactionInstruction[] } | null> {
  if (!/^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(session) || session === authority) return null;
  try {
    const [sessBal, authBal] = await Promise.all([
      mainnetRpc<{ value?: number }>("getBalance", [session, { commitment: "confirmed" }]).catch(() => null),
      mainnetRpc<{ value?: number }>("getBalance", [authority, { commitment: "confirmed" }]).catch(() => null),
    ]);
    const haveSess = Number(sessBal?.value ?? 0);
    const haveAuth = Number(authBal?.value ?? 0);
    const topUp = Math.max(0, 2_500_000 - haveSess);
    // Only auto-bundle delegation if wallet has enough SOL for gas funding + rent reserve
    if (topUp > 0 && haveAuth < topUp + 1_200_000) return null;
    const rawIxs: any[] = [
      await venue.buildUpdateTraderPreferenceBits({
        traderWallet: authority as any,
        traderPdaIndex: 0,
        traderSubaccountIndex: 0,
        toggles: [{ target: venue.TraderPreferenceToggleTarget.PositionAuthoritySwap, set: false }],
      }),
      await client.ixs.buildDelegateTrader({
        traderWallet: authority,
        traderPdaIndex: 0,
        traderSubaccountIndex: 0,
        newPositionAuthority: session,
      }),
    ];
    const extraIxs: TransactionInstruction[] = [];
    if (topUp >= 1_000_000) {
      extraIxs.push(
        SystemProgram.transfer({
          fromPubkey: new PublicKey(authority),
          toPubkey: new PublicKey(session),
          lamports: topUp,
        }),
      );
    }
    return { rawIxs, extraIxs };
  } catch {
    return null;
  }
}

async function packV0(
  authority: string,
  rawIxs: any[],
  extraIxs: TransactionInstruction[] = [],
): Promise<{ ok: true; tx: string } | { ok: false; message: string }> {
  const ixs = [...rawIxs.map(toIx), ...extraIxs];
  const payer = new PublicKey(authority);
  if (ixs.some((ix) => ix.keys.some((k) => k.isSigner && !k.pubkey.equals(payer)))) {
    return { ok: false, message: "Unexpected signer in Phoenix instructions." };
  }
  const [recentBlockhash, alts, prioFee] = await Promise.all([
    getBlockhash("confirmed"),
    getPhoenixAlts(),
    getPriorityMicroLamports(),
  ]);
  const swqosTipIx = SystemProgram.transfer({
    fromPubkey: payer,
    toPubkey: new PublicKey(pickHeliusTip()),
    lamports: TIP_SWQOS,
  });
  const ixsWithTip = [...ixs, swqosTipIx];

  const simMsg = new TransactionMessage({
    payerKey: payer,
    recentBlockhash,
    instructions: [
      ComputeBudgetProgram.setComputeUnitLimit({ units: 1_100_000 }),
      ComputeBudgetProgram.setComputeUnitPrice({ microLamports: prioFee }),
      ...ixsWithTip,
    ],
  }).compileToV0Message(alts);
  const simTx = new VersionedTransaction(simMsg);
  const simB64 = Buffer.from(simTx.serialize()).toString("base64");

  let units = 380_000;
  try {
    const simRes = await mainnetRpcRaw<{ value?: { err?: any; logs?: string[]; unitsConsumed?: number } }>(
      "simulateTransaction",
      [simB64, { encoding: "base64", sigVerify: false, replaceRecentBlockhash: true, commitment: "confirmed" }],
    );
    const val = simRes.result?.value;
    if (val?.err) {
      return { ok: false, message: readableSimError(val.err, val.logs || []) };
    }
    if (val?.unitsConsumed && val.unitsConsumed > 0) {
      units = Math.min(1_200_000, Math.max(120_000, Math.ceil(val.unitsConsumed * 1.25)));
    }
  } catch {}

  const finalMsg = new TransactionMessage({
    payerKey: payer,
    recentBlockhash,
    instructions: [
      ComputeBudgetProgram.setComputeUnitLimit({ units }),
      ComputeBudgetProgram.setComputeUnitPrice({ microLamports: prioFee }),
      ...ixsWithTip,
    ],
  }).compileToV0Message(alts);
  const finalTx = new VersionedTransaction(finalMsg);
  return { ok: true, tx: Buffer.from(finalTx.serialize()).toString("base64") };
}


const conditionalReadyCache = new Map<string, number>();

async function conditionalAccountIx(
  client: any,
  authority: string,
  sub: number,
  positionAuthority?: string,
  payer?: string,
) {
  const key = authority + ":" + sub;
  if (Date.now() - (conditionalReadyCache.get(key) || 0) < 300_000) return null;
  const trader = await client.pda.getTraderAddress({ authority, traderPdaIndex: 0, subaccountIndex: sub });
  const addr = await client.pda.getConditionalOrdersAddress({ traderAccount: trader });
  const info = await mainnetRpc<{ value?: any }>("getAccountInfo", [
    String(addr),
    { encoding: "base64", dataSlice: { offset: 0, length: 0 }, commitment: "confirmed" },
  ]).catch(() => null);
  if (info?.value) {
    conditionalReadyCache.set(key, Date.now());
    return null;
  }
  return client.ixs.buildCreateConditionalOrdersAccount({
    authority,
    ...(positionAuthority ? { positionAuthority } : {}),
    payer: payer || authority,
    traderPdaIndex: 0,
    traderSubaccountIndex: sub,
  });
}

async function cancelExitsIxs(
  client: any,
  authority: string,
  symbol: string,
  sub: number,
  positionAuthority?: string,
) {
  const ids = new Set<number>();
  try {
    const market = client.exchange.market(symbol);
    if (market && Number.isInteger(market.assetId)) {
      const trader = await client.pda.getTraderAddress({ authority, traderPdaIndex: 0, subaccountIndex: sub });
      const collAddr = await client.pda.getConditionalOrdersAddress({ traderAccount: trader });
      const info = await mainnetRpc<{ value?: { data?: [string, string] } }>("getAccountInfo", [
        String(collAddr),
        { encoding: "base64", commitment: "confirmed" },
      ]);
      if (info?.value?.data?.[0]) {
        const decoded: any = venue.decodeConditionalOrderCollection(
          new Uint8Array(Buffer.from(info.value.data[0], "base64")),
        );
        const list = decoded?.orders || [];
        for (let idx = 0; idx < list.length; idx++) {
          const o = list[idx];
          if (!o || Number(o.assetId) !== market.assetId) continue;
          const ag = o.greaterTriggerOrder?.isActive && String(o.greaterTriggerOrder.triggerPrice || "0") !== "0";
          const al = o.lessTriggerOrder?.isActive && String(o.lessTriggerOrder.triggerPrice || "0") !== "0";
          if (ag || al) ids.add(idx);
        }
      }
    }
  } catch {}
  const out: any[] = [];
  for (const idx of [...ids].slice(0, 6)) {
    out.push(
      await venue.buildCancelConditionalOrder(
        { authority: authority as any, ...(positionAuthority ? { positionAuthority: positionAuthority as any } : {}), symbol: symbol as any, conditionalOrderIndex: idx, disableFirst: true, disableSecond: true },
        ixClient(client),
        0,
        sub,
      ),
    );
  }
  return out;
}

async function priceToTicks(client: any, symbol: string, side: any, priceUsd: number) {
  const m = client.exchange.market(symbol);
  const lotDec = Number(m?.baseLotsDecimals ?? 2);
  const minUnits = (10 ** -lotDec).toFixed(Math.max(0, lotDec));
  const pkt = await client.orderPackets.buildLimitOrderPacket({
    symbol,
    side,
    priceUsd: priceUsd.toFixed(6).replace(/\.?0+$/, ""),
    baseUnits: minUnits,
    orderFlags: venue.OrderFlags.None,
  });
  return pkt.priceInTicks;
}

function makeCondTrigger(
  direction: any,
  tradeSide: any,
  triggerPrice: any,
  slippageBps: number,
  limitExecTicks?: any,
) {
  if (limitExecTicks != null) {
    return {
      triggerDirection: direction,
      tradeSide,
      orderKind: venue.StopLossOrderKind.Limit,
      triggerPrice,
      executionPrice: limitExecTicks,
    };
  }
  return {
    triggerDirection: direction,
    tradeSide,
    orderKind: venue.StopLossOrderKind.IOC,
    triggerPrice,
    slippageBps,
  };
}

export async function buildDirectPhoenixTx(body: Record<string, any>): Promise<{ status: number; payload: Record<string, any> }> {
  const kind = String(body?.kind || "");
  const authority = String(body?.authority || "").trim();
  if (!authority) return { status: 400, payload: { ok: false, message: "Missing wallet authority." } };

  // 1. Register Trader PDA (first-time Phoenix Mainnet margin account activation)
  if (kind === "register") {
    if (await traderSubExists(authority, 0)) {
      return { status: 200, payload: { ok: true, already: true, confirmed: true } };
    }
    const balRes = await mainnetRpc<{ value?: number }>("getBalance", [authority, { commitment: "confirmed" }]).catch(() => null);
    const lamports = BigInt(balRes?.value ?? 0);
    if (lamports < REGISTER_MIN_LAMPORTS) {
      return {
        status: 400,
        payload: {
          ok: false,
          code: "low_sol_rent",
          message: `One-time Solana Account Rent (Refundable): ~0.028 SOL (~$1.7) needed to activate your Phoenix Mainnet margin account (have ${(Number(lamports) / 1e9).toFixed(4)} SOL). Deposit 0.035 SOL or $5+ USDC.`,
        },
      };
    }
    const [r, regHash] = await Promise.all([
      fetch(`${PHOENIX_API_URL}/v1/exchange/build-register-ixs`, {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: JSON.stringify({ traderAuthority: authority, txFeePayer: authority }),
        cache: "no-store",
        signal: AbortSignal.timeout(15_000),
      }),
      getBlockhash("finalized"),
    ]);
    const j = await r.json().catch(() => ({}));
    if (!r.ok || !Array.isArray(j?.instructions) || !j.instructions.length || j.instructions.length > 12) {
      return {
        status: r.status >= 400 ? r.status : 502,
        payload: { ok: false, message: String(j?.message || j?.error || "Unable to prepare Mainnet account activation.") },
      };
    }
    const regTx = new Transaction({ feePayer: new PublicKey(authority), recentBlockhash: regHash });
    regTx.add(ComputeBudgetProgram.setComputeUnitLimit({ units: 160_000 }));
    regTx.add(ComputeBudgetProgram.setComputeUnitPrice({ microLamports: 150_000 }));
    for (const ix of j.instructions) regTx.add(toIx(ix));
    const regChk = verifyMainnetTx(regTx, {
      expectedFeePayer: authority,
      userAuthority: authority,
      maxSolOutLamports: 60_000_000,
    });
    if (!regChk.ok) {
      console.error("[phoenixTx] rejected unsafe upstream register tx:", regChk.reason);
      return {
        status: 502,
        payload: { ok: false, message: "Mainnet registration instructions failed safety verification." },
      };
    }
    const tx = regTx.serialize({ requireAllSignatures: false, verifySignatures: false }).toString("base64");
    return { status: 200, payload: { ok: true, tx, needsCosign: true } };
  }

  // 2. Submit user-signed registration TX for Phoenix onboarder co-signature
  if (kind === "submit-account") {
    const signed = String(body?.tx || "");
    if (signed.length < 32) return { status: 400, payload: { ok: false, message: "Invalid signed registration transaction." } };
    const r = await fetch(`${PHOENIX_API_URL}/v1/exchange/send-register-ixs`, {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ traderAuthority: authority, txFeePayer: authority, transaction: signed }),
      cache: "no-store",
      signal: AbortSignal.timeout(20_000),
    });
    const j = await r.json().catch(() => ({}));
    if (!r.ok) {
      if (await traderSubExists(authority, 0)) {
        return { status: 200, payload: { ok: true, already: true, confirmed: true } };
      }
      return {
        status: r.status >= 400 ? r.status : 502,
        payload: { ok: false, message: String(j?.message || j?.error || "Mainnet account activation failed.") },
      };
    }
    return { status: 200, payload: { ok: true, sig: j?.signature || j?.txSignature || "registered", confirmed: true } };
  }

  const client = await ensureReady();
  const ixc = ixClient(client);

  // 3. Deposit (USDC, SOL, cbBTC, JitoSOL, hSOL, wETH, wHYPE)
  if (kind === "deposit" || kind === "deposit-sol") {
    const amount = parsePosNum(body?.amount);
    if (amount === null) return { status: 400, payload: { ok: false, message: "Enter a valid deposit amount." } };
    if (!(await traderSubExists(authority, 0))) {
      return {
        status: 409,
        payload: { ok: false, needsRegister: true, message: "Activate your Mainnet Phoenix margin account before depositing." },
      };
    }
    const assetMint = kind === "deposit-sol" ? SOL_MINT : String(body?.asset || MAINNET_USDC_MINT).trim();
    const meta = COLLATERAL_DECIMALS.get(assetMint) || COLLATERAL_DECIMALS.get(assetMint.toUpperCase());
    if (!meta) {
      return { status: 400, payload: { ok: false, message: `Unsupported collateral mint: ${assetMint}` } };
    }
    const toAtomsFloor = (v: number, dec: number) => BigInt(Math.floor(Number((v * 10 ** dec).toFixed(4))));

    let builtIxs: any[] = [];
    if (assetMint === MAINNET_USDC_MINT) {
      const atoms = toAtomsFloor(amount, 6);
      if (atoms <= 0n) return { status: 400, payload: { ok: false, message: "Deposit amount too small." } };
      const built = await venue.buildDepositFlow({ authority: authority as any, amount: atoms }, ixc);
      builtIxs = built?.instructions || [];
    } else if (assetMint === SOL_MINT || assetMint.toUpperCase() === "SOL") {
      const lamports = toAtomsFloor(amount, 9);
      if (lamports <= 0n) return { status: 400, payload: { ok: false, message: "Deposit amount too small." } };
      const balRes = await mainnetRpc<{ value?: number }>("getBalance", [authority, { commitment: "confirmed" }]).catch(() => null);
      const walletLamports = BigInt(balRes?.value ?? 0);
      if (walletLamports < lamports + SOL_FEE_RESERVE) {
        return { status: 400, payload: { ok: false, message: "Not enough SOL in your wallet: keep at least 0.002 SOL for network fees." } };
      }
      const built = await venue.buildNativeSolDepositFlow({ authority: authority as any, lamports }, ixc);
      builtIxs = built?.instructions || [];
    } else {
      const atoms = toAtomsFloor(amount, meta.decimals);
      if (atoms <= 0n) return { status: 400, payload: { ok: false, message: "Deposit amount too small." } };
      const built = await venue.buildSpotDepositFlow(
        { authority: authority as any, mint: assetMint as any, amount: atoms },
        ixc,
      );
      builtIxs = built?.instructions || [];
    }
    if (!builtIxs.length) {
      return { status: 500, payload: { ok: false, message: `Could not build Mainnet ${meta.symbol} deposit instructions.` } };
    }
    const packed = await packV0(authority, builtIxs);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  // 4. Withdraw USDC
  if (kind === "withdraw") {
    const amount = parsePosNum(body?.amount);
    if (amount === null) return { status: 400, payload: { ok: false, message: "Enter a valid withdraw amount." } };
    const built = await venue.buildWithdrawFlow(
      { authority: authority as any, amount: BigInt(Math.floor(amount * 1e6)) },
      ixc,
    );
    const builtIxs = built?.instructions || [];
    if (!builtIxs.length) return { status: 500, payload: { ok: false, message: "Could not build Mainnet withdrawal." } };
    const packed = await packV0(authority, builtIxs);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  // 4b. One-Click Trading delegation (subaccount 0, PositionAuthoritySwap locked OFF for safety)
  if (kind === "delegate") {
    const session = String(body?.session || "").trim();
    if (!/^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(session)) {
      return { status: 400, payload: { ok: false, message: "Invalid One-Click session key." } };
    }
    if (!(await traderSubExists(authority, 0))) {
      return { status: 409, payload: { ok: false, needsRegister: true, message: "Activate your Mainnet Phoenix margin account first." } };
    }
    const ixs: any[] = [
      await venue.buildUpdateTraderPreferenceBits({
        traderWallet: authority as any,
        traderPdaIndex: 0,
        traderSubaccountIndex: 0,
        toggles: [{ target: venue.TraderPreferenceToggleTarget.PositionAuthoritySwap, set: false }],
      }),
      await client.ixs.buildDelegateTrader({
        traderWallet: authority,
        traderPdaIndex: 0,
        traderSubaccountIndex: 0,
        newPositionAuthority: session,
      }),
    ];
    const extraIxs: TransactionInstruction[] = [];
    const reqFund = Math.max(0, Math.min(20_000_000, Math.floor(Number(body?.fundLamports ?? 3_000_000))));
    if (reqFund > 0) {
      const [sessBal, authBal] = await Promise.all([
        mainnetRpc<{ value?: number }>("getBalance", [session, { commitment: "confirmed" }]).catch(() => null),
        mainnetRpc<{ value?: number }>("getBalance", [authority, { commitment: "confirmed" }]).catch(() => null),
      ]);
      const haveSess = Number(sessBal?.value ?? 0);
      const haveAuth = Number(authBal?.value ?? 0);
      const topUp = Math.max(0, reqFund - haveSess);
      if (haveSess < 1_000_000 && haveAuth < 2_500_000) {
        return {
          status: 400,
          payload: {
            ok: false,
            message: `Keep at least 0.003 SOL in your Mainnet wallet to fund 1-Click gas (current: ${(haveAuth / 1e9).toFixed(4)} SOL).`,
          },
        };
      }
      const effTopUp = Math.min(topUp, Math.max(0, haveAuth - 1_200_000));
      if (effTopUp >= 1_000_000) {
        extraIxs.push(
          SystemProgram.transfer({
            fromPubkey: new PublicKey(authority),
            toPubkey: new PublicKey(session),
            lamports: effTopUp,
          }),
        );
      }
    }
    const packed = await packV0(authority, ixs, extraIxs);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  if (kind === "undelegate") {
    const ixs: any[] = [
      await client.ixs.buildDelegateTrader({
        traderWallet: authority,
        traderPdaIndex: 0,
        traderSubaccountIndex: 0,
        newPositionAuthority: authority,
      }),
    ];
    const packed = await packV0(authority, ixs);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  // 5. Orders: market, limit, stop, bracket, replace, cancel, close-all
  const symbol = String(body?.symbol || "").replace(/-USDC$/i, "").trim().toUpperCase();
  const marketMeta = symbol ? client.exchange.market(symbol) : null;
  const isIso = Boolean(body?.margin === "isolated" || marketMeta?.isolatedOnly || Number(body?.subaccount) > 0);
  const sub = isIso ? Math.max(1, Math.min(100, Math.floor(Number(body?.subaccount) || 1))) : 0;
  const side = String(body?.side || "buy").toLowerCase() === "sell" ? venue.Side.Ask : venue.Side.Bid;
  const flags = body?.reduceOnly ? venue.OrderFlags.ReduceOnly : venue.OrderFlags.None;

  // Optional zero-popup One-Click delegated positionAuthority + feePayer (subaccount 0 only)
  const parsedFundingAtoms = !body?.reduceOnly ? parsePosAtoms(body?.funding?.atoms) : null;
  if (!body?.reduceOnly && body?.funding?.atoms != null && String(body.funding.atoms) !== "0" && parsedFundingAtoms === null) {
    return { status: 400, payload: { ok: false, message: "Invalid funding amount." } };
  }
  const hasFunding = parsedFundingAtoms !== null;
  const rawPosAuth = typeof body?.positionAuthority === "string" ? body.positionAuthority.trim() : "";
  const posAuth = !hasFunding && sub === 0 && /^[1-9A-HJ-NP-Za-km-z]{32,44}$/.test(rawPosAuth) && rawPosAuth !== authority ? rawPosAuth : undefined;
  const payer = posAuth && body?.feePayer === posAuth ? posAuth : authority;
  if (posAuth && payer === posAuth) {
    const sb = await mainnetRpc<{ value?: number }>("getBalance", [posAuth, { commitment: "confirmed" }]).catch(() => null);
    if (sb && Number(sb.value ?? 0) < 400_000) {
      return {
        status: 409,
        payload: { ok: false, code: "session_low_sol", message: "One-Click session key needs SOL for fees. Re-enable 1-Click or sign with wallet." },
      };
    }
  }
  const authOpt = posAuth ? { positionAuthority: posAuth } : {};
  const autoDelRaw = !posAuth && sub === 0 && typeof body?.autoDelegateSession === "string" ? body.autoDelegateSession.trim() : "";
  const usedSession = Boolean(posAuth && payer === posAuth);
  const packWithAutoDel = async (rawIxs: any[], extraIxs: TransactionInstruction[] = []) => {
    if (autoDelRaw && payer === authority) {
      const del = await buildAutoDelegateIxs(client, authority, autoDelRaw);
      if (del) {
        const bundled = await packV0(payer, [...rawIxs, ...del.rawIxs], [...extraIxs, ...del.extraIxs]);
        if (bundled.ok) return { ...bundled, autoDelegated: true, usedSession: false };
      }
    }
    const res = await packV0(payer, rawIxs, extraIxs);
    return res.ok ? { ...res, usedSession } : res;
  };

  if (kind === "market" || kind === "limit" || kind === "stop") {
    if (!(await traderSubExists(authority, 0))) {
      return {
        status: 409,
        payload: { ok: false, needsRegister: true, message: "Activate your Mainnet Phoenix margin account first." },
      };
    }
    const qty = parsePosNum(body?.quantity);
    if (qty === null) return { status: 400, payload: { ok: false, message: "Enter a valid order size." } };
    if (!marketMeta) return { status: 400, payload: { ok: false, message: `Market ${symbol} not available on Phoenix Mainnet.` } };

    const lotDec = Number(marketMeta.baseLotsDecimals ?? 2);
    const minLot = 10 ** -lotDec;
    const minLotStr = minLot.toFixed(Math.max(0, lotDec));

    // Resolve reliable live mark price
    let mark = parsePosNum(body?.mark) ?? parsePosNum(body?.price) ?? 0;
    if (!(mark > 0)) {
      const pmap = await getPhoenixMarketsMap().catch(() => new Map());
      mark = Number(pmap.get(symbol)?.mark ?? 0);
    }

    const orderIxs: any[] = [];

    // Atomic JIT USDC funding into parent subaccount 0 if requested
    if (parsedFundingAtoms !== null) {
      const f = await venue.buildDepositFlow({ authority: authority as any, amount: parsedFundingAtoms }, ixc);
      if (f?.instructions?.length) orderIxs.push(...f.instructions);
    }

    // Isolated margin subaccount setup + collateral transfer when trading Isolated
    if (isIso) {
      const subExists = await traderSubExists(authority, sub);
      if (!subExists) {
        orderIxs.push(
          await client.ixs.buildRegisterTrader({
            authority,
            marginType: venue.MarginType.Isolated,
            traderPdaIndex: 0,
            traderSubaccountIndex: sub,
          }),
        );
      }
      orderIxs.push(
        await client.ixs.buildSyncParentToChild({
          traderWallet: authority,
          traderPdaIndex: 0,
          traderSubaccountIndex: sub,
        }),
      );
      if (!body?.reduceOnly && kind !== "stop") {
        const ref = kind === "limit" ? Number(body?.price || mark) : mark;
        const lev = Math.max(1, Math.min(Number(body?.leverage) || 5, 100));
        const desiredAtoms = BigInt(Math.max(10_000, Math.ceil(((qty * ref) / lev) * 1.03 * 1e6)));
        // Net against collateral already inside subaccount `sub` and cap at subaccount 0 + JIT deposit so we never overshoot.
        let subExistingAtoms = 0n;
        let sub0AvailAtoms = parsedFundingAtoms ?? 0n;
        try {
          const [sub0Addr, subAddr] = await Promise.all([
            venue.getPhoenixTraderSubaccountAddress({ authority: authority as any, traderPdaIndex: 0, subaccountIndex: 0 }),
            venue.getPhoenixTraderSubaccountAddress({ authority: authority as any, traderPdaIndex: 0, subaccountIndex: sub }),
          ]);
          const infos = await mainnetRpc<{ value?: Array<{ data?: [string, string] } | null> }>("getMultipleAccounts", [
            [String(sub0Addr), String(subAddr)],
            { encoding: "base64", commitment: "confirmed" },
          ]);
          const b0 = infos?.value?.[0]?.data?.[0];
          const bSub = infos?.value?.[1]?.data?.[0];
          if (b0) {
            const d0: any = venue.decodeTrader(new Uint8Array(Buffer.from(b0, "base64")));
            const q0 = BigInt(Math.max(0, Math.floor(Number(d0?.state?.quoteLotCollateral ?? 0))));
            sub0AvailAtoms += q0;
          }
          if (bSub) {
            const dSub: any = venue.decodeTrader(new Uint8Array(Buffer.from(bSub, "base64")));
            subExistingAtoms = BigInt(Math.max(0, Math.floor(Number(dSub?.state?.quoteLotCollateral ?? 0))));
          }
        } catch {}
        const netNeed = desiredAtoms > subExistingAtoms ? desiredAtoms - subExistingAtoms : 0n;
        const transferAmt = sub0AvailAtoms > 0n && netNeed > sub0AvailAtoms ? sub0AvailAtoms : netNeed;
        if (transferAmt >= 10_000n) {
          orderIxs.push(
            await client.ixs.buildTransferCollateral({
              authority,
              traderPdaIndex: 0,
              srcSubaccountIndex: 0,
              dstSubaccountIndex: sub,
              amount: transferAmt,
            }),
          );
        }
      }
    }

    const reqTp = !body?.reduceOnly && Number(body?.takeProfit) > 0 ? Number(body.takeProfit) : 0;
    const reqSl = !body?.reduceOnly && Number(body?.stopLoss) > 0 ? Number(body.stopLoss) : 0;

    if (kind === "stop") {
      const trigPx = Number(body?.triggerPrice || body?.price || 0);
      if (!(trigPx > 0)) return { status: 400, payload: { ok: false, message: "Enter a valid trigger price." } };
      const isTake = Boolean(body?.takeProfit) || String(body?.triggerType || "") === "take_profit";
      const greater = isTake ? side === venue.Side.Ask : side === venue.Side.Bid;
      if (mark > 0) {
        if (greater && trigPx <= mark) {
          return { status: 400, payload: { ok: false, message: `Trigger price ($${trigPx}) must be above live Mark ($${mark.toFixed(2)}).` } };
        }
        if (!greater && trigPx >= mark) {
          return { status: 400, payload: { ok: false, message: `Trigger price ($${trigPx}) must be below live Mark ($${mark.toFixed(2)}).` } };
        }
      }
      const createIx = await conditionalAccountIx(client, authority, sub, posAuth, payer);
      if (createIx) orderIxs.push(createIx);
      const direction = greater ? venue.Direction.GreaterThan : venue.Direction.LessThan;
      const trigTicks = await priceToTicks(client, symbol, side, trigPx);
      const limPx = Number(body?.limitPrice || body?.price || 0);
      const isLimKind = limPx > 0 || String(body?.orderType || "").includes("limit");
      const limTicks = isLimKind ? await priceToTicks(client, symbol, side, limPx > 0 ? limPx : trigPx) : undefined;
      const trig = makeCondTrigger(direction, side, trigTicks, isTake ? 200 : 500, limTicks);
      const reqPct = Number(body?.sizePercent);
      const sizePercent = Number.isFinite(reqPct) && reqPct >= 1 && reqPct <= 100 ? Math.round(reqPct) : 100;
      orderIxs.push(
        await client.ixs.buildPlacePositionConditionalOrder({
          authority,
          ...authOpt,
          payer,
          symbol,
          traderPdaIndex: 0,
          traderSubaccountIndex: sub,
          greaterTriggerOrder: direction === venue.Direction.GreaterThan ? trig : null,
          lessTriggerOrder: direction === venue.Direction.LessThan ? trig : null,
          sizePercent,
        }),
      );
    } else if (kind === "market" || String(body?.tif || "").toLowerCase() === "ioc") {
      if (!(mark > 0)) return { status: 400, payload: { ok: false, message: "Missing live reference price for this market." } };
      const slip = Math.min(0.05, Math.max(0.0025, Number(body?.slippage) || 0.01));
      const limitPx =
        kind === "limit" && Number(body?.price) > 0
          ? Number(body.price)
          : side === venue.Side.Bid
            ? mark * (1 + slip)
            : mark * (1 - slip);
      const baseUnitsStr = qty.toFixed(8).replace(/\.?0+$/, "");
      const packet = await client.orderPackets.buildMarketOrderPacket({
        symbol,
        side,
        baseUnits: baseUnitsStr,
        minBaseUnitsToFill: 0,
        priceLimitUsd: limitPx.toFixed(6).replace(/\.?0+$/, ""),
        orderFlags: flags,
      });
      if (!(Number(packet?.numBaseLots) > 0)) {
        return {
          status: 400,
          payload: {
            ok: false,
            message: `Order size too small: minimum for ${symbol} is ${minLotStr} ${symbol} (~$${(minLot * mark).toFixed(2)}).`,
          },
        };
      }
      if (reqTp > 0 || reqSl > 0) {
        const isLong = side === venue.Side.Bid;
        if (reqTp > 0 && (isLong ? reqTp <= mark : reqTp >= mark)) {
          return { status: 400, payload: { ok: false, message: isLong ? "Take profit must be above current price." : "Take profit must be below current price." } };
        }
        if (reqSl > 0 && (isLong ? reqSl >= mark : reqSl <= mark)) {
          return { status: 400, payload: { ok: false, message: isLong ? "Stop loss must be below current price." : "Stop loss must be above current price." } };
        }
        const createIx = await conditionalAccountIx(client, authority, sub, posAuth, payer);
        if (createIx) orderIxs.push(createIx);
      }
      orderIxs.push(
        await client.ixs.buildPlaceMarketOrder({
          authority,
          ...authOpt,
          symbol,
          orderPacket: packet,
          traderPdaIndex: 0,
          traderSubaccountIndex: sub,
        }),
      );
      if (reqTp > 0 || reqSl > 0) {
        const isLong = side === venue.Side.Bid;
        const exitSide = isLong ? venue.Side.Ask : venue.Side.Bid;
        const tpT =
          reqTp > 0
            ? makeCondTrigger(
                isLong ? venue.Direction.GreaterThan : venue.Direction.LessThan,
                exitSide,
                await priceToTicks(client, symbol, exitSide, reqTp),
                200,
              )
            : null;
        const slT =
          reqSl > 0
            ? makeCondTrigger(
                isLong ? venue.Direction.LessThan : venue.Direction.GreaterThan,
                exitSide,
                await priceToTicks(client, symbol, exitSide, reqSl),
                500,
              )
            : null;
        orderIxs.push(
          await client.ixs.buildPlacePositionConditionalOrder({
            authority,
            ...authOpt,
            payer,
            symbol,
            traderPdaIndex: 0,
            traderSubaccountIndex: sub,
            greaterTriggerOrder: isLong ? tpT : slT,
            lessTriggerOrder: isLong ? slT : tpT,
            sizePercent: 100,
          }),
        );
      }
    } else {
      const px = parsePosNum(body?.price);
      if (px === null) return { status: 400, payload: { ok: false, message: "Enter a valid limit price." } };
      const baseUnitsStr = qty.toFixed(8).replace(/\.?0+$/, "");
      const packet = await client.orderPackets.buildLimitOrderPacket({
        symbol,
        side,
        priceUsd: px.toFixed(6).replace(/\.?0+$/, ""),
        baseUnits: baseUnitsStr,
        orderFlags: flags,
      });
      if (!(Number(packet?.numBaseLots) > 0)) {
        return {
          status: 400,
          payload: {
            ok: false,
            message: `Order size too small: minimum for ${symbol} is ${minLotStr} ${symbol} (~$${(minLot * px).toFixed(2)}).`,
          },
        };
      }
      const tif = String(body?.tif || "gtc").toLowerCase();
      if (reqTp > 0 || reqSl > 0) {
        const isLong = side === venue.Side.Bid;
        if (reqTp > 0 && (isLong ? reqTp <= px : reqTp >= px)) {
          return { status: 400, payload: { ok: false, message: isLong ? "Take profit must be above limit price." : "Take profit must be below limit price." } };
        }
        if (reqSl > 0 && (isLong ? reqSl >= px : reqSl <= px)) {
          return { status: 400, payload: { ok: false, message: isLong ? "Stop loss must be below limit price." : "Stop loss must be above limit price." } };
        }
        const createIx = await conditionalAccountIx(client, authority, sub, posAuth, payer);
        if (createIx) orderIxs.push(createIx);
        const exitSide = isLong ? venue.Side.Ask : venue.Side.Bid;
        const tpT =
          reqTp > 0
            ? makeCondTrigger(
                isLong ? venue.Direction.GreaterThan : venue.Direction.LessThan,
                exitSide,
                await priceToTicks(client, symbol, exitSide, reqTp),
                200,
              )
            : null;
        const slT =
          reqSl > 0
            ? makeCondTrigger(
                isLong ? venue.Direction.LessThan : venue.Direction.GreaterThan,
                exitSide,
                await priceToTicks(client, symbol, exitSide, reqSl),
                500,
              )
            : null;
        const tagged = { __kind: tif === "post" || tif === "alo" ? "PostOnly" : "Limit", ...packet };
        orderIxs.push(
          await client.ixs.buildPlaceLimitOrderWithConditionals({
            authority,
            ...authOpt,
            payer,
            symbol,
            orderPacket: tagged,
            greaterTriggerOrder: isLong ? tpT : slT,
            lessTriggerOrder: isLong ? slT : tpT,
            traderPdaIndex: 0,
            traderSubaccountIndex: sub,
          }),
        );
      } else if (tif === "post" || tif === "alo") {
        orderIxs.push(
          await client.ixs.buildPlacePostOnlyOrder({
            authority,
            ...authOpt,
            symbol,
            orderPacket: packet,
            traderPdaIndex: 0,
            traderSubaccountIndex: sub,
          }),
        );
      } else {
        orderIxs.push(
          await client.ixs.buildPlaceLimitOrder({
            authority,
            ...authOpt,
            symbol,
            orderPacket: packet,
            traderPdaIndex: 0,
            traderSubaccountIndex: sub,
          }),
        );
      }
    }

    const packed = await packWithAutoDel(orderIxs);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  if (kind === "bracket") {
    if (!symbol || !marketMeta) return { status: 400, payload: { ok: false, message: "Missing market symbol." } };
    const tp = Number(body?.takeProfit || 0);
    const sl = Number(body?.stopLoss || 0);
    const clear = Boolean(body?.clear);
    if (!(tp > 0) && !(sl > 0) && !clear) {
      return { status: 400, payload: { ok: false, message: "Set a take-profit or stop-loss price." } };
    }
    // side is the open position side ("long"/"buy" -> Bid, "short"/"sell" -> Ask); exits trade the opposite side
    const isLong = side === venue.Side.Bid;
    const exitSide = isLong ? venue.Side.Ask : venue.Side.Bid;
    const ixs: any[] = await cancelExitsIxs(client, authority, symbol, sub, posAuth);
    if (tp > 0 || sl > 0) {
      const createIx = await conditionalAccountIx(client, authority, sub, posAuth, payer);
      if (createIx) ixs.unshift(createIx);
      const tpIsLim = String(body?.tpOrderType || "market").toLowerCase() === "limit";
      const slIsLim = String(body?.slOrderType || "market").toLowerCase() === "limit";
      const tpExecUsd = Number(body?.tpLimitPrice || 0) > 0 ? Number(body.tpLimitPrice) : tp;
      const slExecUsd = Number(body?.slLimitPrice || 0) > 0 ? Number(body.slLimitPrice) : sl;
      const tpT =
        tp > 0
          ? makeCondTrigger(
              isLong ? venue.Direction.GreaterThan : venue.Direction.LessThan,
              exitSide,
              await priceToTicks(client, symbol, exitSide, tp),
              200,
              tpIsLim ? await priceToTicks(client, symbol, exitSide, tpExecUsd) : undefined,
            )
          : null;
      const slT =
        sl > 0
          ? makeCondTrigger(
              isLong ? venue.Direction.LessThan : venue.Direction.GreaterThan,
              exitSide,
              await priceToTicks(client, symbol, exitSide, sl),
              500,
              slIsLim ? await priceToTicks(client, symbol, exitSide, slExecUsd) : undefined,
            )
          : null;
      ixs.push(
        await client.ixs.buildPlacePositionConditionalOrder({
          authority,
          ...authOpt,
          payer,
          symbol,
          traderPdaIndex: 0,
          traderSubaccountIndex: sub,
          greaterTriggerOrder: isLong ? tpT : slT,
          lessTriggerOrder: isLong ? slT : tpT,
          sizePercent: 100,
        }),
      );
    }
    if (!ixs.length) return { status: 400, payload: { ok: false, message: "No active TP/SL orders to clear." } };
    const packed = await packWithAutoDel(ixs);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  if (kind === "replace") {
    if (!symbol || !marketMeta) return { status: 400, payload: { ok: false, message: "Missing market symbol." } };
    const oldPx = parsePosNum(body?.oldPrice) ?? 0;
    const newPx = parsePosNum(body?.price);
    const qty = parsePosNum(body?.quantity);
    const seq = body?.orderId != null ? String(body.orderId) : "";
    if (newPx === null || qty === null) return { status: 400, payload: { ok: false, message: "Enter valid price and size." } };
    const ixs: any[] = [];
    if (oldPx > 0 && seq) {
      ixs.push(
        await client.ixs.buildCancelOrdersById({
          authority,
          ...authOpt,
          symbol,
          orders: [{ priceInTicks: await priceToTicks(client, symbol, side, oldPx), orderSequenceNumber: seq }],
          traderPdaIndex: 0,
          traderSubaccountIndex: sub,
        }),
      );
    } else {
      ixs.push(await client.ixs.buildCancelAll({ authority, ...authOpt, symbol, traderPdaIndex: 0, traderSubaccountIndex: sub }));
    }
    const packet = await client.orderPackets.buildLimitOrderPacket({
      symbol,
      side,
      priceUsd: newPx.toFixed(6).replace(/\.?0+$/, ""),
      baseUnits: qty.toFixed(8).replace(/\.?0+$/, ""),
      orderFlags: flags,
    });
    ixs.push(
      await client.ixs.buildPlaceLimitOrder({
        authority,
        ...authOpt,
        symbol,
        orderPacket: packet,
        traderPdaIndex: 0,
        traderSubaccountIndex: sub,
      }),
    );
    const packed = await packWithAutoDel(ixs);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  if (kind === "cancel" || kind === "close-all") {
    if (!symbol) return { status: 400, payload: { ok: false, message: "Missing market symbol." } };
    let cancelIx: any;
    if (kind === "cancel" && body?.orderId && Number(body?.price) > 0) {
      cancelIx = await client.ixs.buildCancelOrdersById({
        authority,
        ...authOpt,
        symbol,
        orders: [{ priceInTicks: await priceToTicks(client, symbol, side, Number(body.price)), orderSequenceNumber: String(body.orderId) }],
        traderPdaIndex: 0,
        traderSubaccountIndex: sub,
      });
    } else {
      cancelIx = await client.ixs.buildCancelAll({
        authority,
        ...authOpt,
        symbol,
        traderPdaIndex: 0,
        traderSubaccountIndex: sub,
      });
    }
    const packed = await packWithAutoDel([cancelIx]);
    return { status: packed.ok ? 200 : 400, payload: packed };
  }

  return { status: 400, payload: { ok: false, message: `Unsupported Mainnet action: ${kind}` } };
}
