"use client";
// Client execution bridge for Mainnet markets (silent zero-popup signing + 1-TX auto-deposit).
import { Buffer } from "buffer";
import { Keypair, PublicKey, SystemProgram, Transaction, TransactionInstruction, VersionedTransaction } from "@solana/web3.js";
import {
  ensurePendingPhoenixSession,
  getActivePhoenixSession,
  isPhoenixOneClickOptedOut,
  readPhoenixSession,
  rotatePendingPhoenixSession,
  savePhoenixSession,
  setPhoenixOneClickOptOut,
  syncPhoenixSessionOnChain,
} from "./phoenixSession";
import { verifyMainnetTx } from "./mainnetTxVerify";

export interface WalletSigner {
  publicKey: PublicKey | null;
  embedded?: boolean;
  signTransaction?: <T extends Transaction | VersionedTransaction>(
    tx: T,
    opts?: { chain?: "mainnet" | "devnet"; silent?: boolean },
  ) => Promise<T>;
  signExternalTransaction?: <T extends Transaction | VersionedTransaction>(
    tx: T,
    opts?: { chain?: "mainnet" | "devnet"; silent?: boolean },
  ) => Promise<T>;
}
type W = WalletSigner;

export const MAINNET_USDC_MINT = new PublicKey("EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v");
const TOKEN_PROG = new PublicKey("TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA");
const ATA_PROG = new PublicKey("ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL");

export interface PhoenixPosition {
  symbol: string;
  side: "long" | "short";
  size: number;
  entry: number;
  mark: number;
  value: number;
  pnl: number;
  liq: number | null;
  margin: number;
  leverage: number;
  subaccount?: number;
  isolated?: boolean;
  takeProfit?: number | null;
  stopLoss?: number | null;
  tpOrderType?: "market" | "limit";
  slOrderType?: "market" | "limit";
  tpLimitPrice?: number | null;
  slLimitPrice?: number | null;
}

export interface PhoenixOrder {
  id: string;
  symbol: string;
  side: string;
  price: number;
  size: number;
  reduceOnly: boolean;
  subaccount?: number;
}

export interface PhoenixCollateralRow {
  symbol: string;
  mint: string;
  weightPct: number;
  spotQty: number;
  marginQty: number;
  totalQty: number;
  priceUsd: number;
  usdValue: number;
  collateralValueUsd: number;
}

export interface PhoenixAccount {
  authority: string;
  exists: boolean;
  positionAuthority?: string | null;
  spotUsdc: number;
  sol: number;
  freeMarginUsd: number;
  marginEquityUsd: number;
  marginUsedUsd?: number;
  unrealizedPnlUsd?: number;
  notionalUsd?: number;
  availableUsd: number;
  totalEquityUsd: number;
  collateralBalances?: PhoenixCollateralRow[];
  positions: PhoenixPosition[];
  orders: PhoenixOrder[];
  conditionals?: any[];
  orderHistory?: any[];
  trades?: any[];
  funding?: any[];
  collateralHistory?: any[];
  liquidations?: any[];
}

export async function fetchPhoenixAccount(
  authority: string,
  opts?: { spotOnly?: boolean; freshHistory?: boolean; signal?: AbortSignal },
): Promise<PhoenixAccount | null> {
  try {
    const qs = `authority=${encodeURIComponent(authority)}${opts?.spotOnly ? "&spotOnly=1" : ""}${opts?.freshHistory ? "&freshHistory=1" : ""}`;
    const r = await fetch(`/api/phoenix/account?${qs}`, { cache: "no-store", signal: opts?.signal });
    if (!r.ok) return null;
    const j = await r.json();
    if (!j || j.error) return null;
    if (j?.authority && j?.positionAuthority) {
      syncPhoenixSessionOnChain(j.authority, j.positionAuthority);
    }
    return j as PhoenixAccount;
  } catch {
    return null;
  }
}

export function deserializeAnyTx(b64: string): Transaction | VersionedTransaction {
  const raw = Buffer.from(b64, "base64");
  try {
    return Transaction.from(raw);
  } catch {
    return VersionedTransaction.deserialize(raw);
  }
}

export function serializeAnyTx(tx: Transaction | VersionedTransaction): string {
  const bytes = "version" in tx ? tx.serialize() : tx.serialize({ requireAllSignatures: false, verifySignatures: false });
  return Buffer.from(bytes).toString("base64");
}

export async function signAndBroadcastMainnet(
  wallet: W,
  txB64: string,
  opts?: {
    external?: boolean;
    sessionKp?: Keypair | null;
    requireConfirmed?: boolean;
    verify?: {
      expectedFeePayer?: string;
      allowSolTransfer?: boolean;
      maxSolOutLamports?: number;
    };
  },
): Promise<{ sig: string; status?: string }> {
  const tx = deserializeAnyTx(txB64);
  const expectedFeePayer =
    opts?.verify?.expectedFeePayer ??
    (opts?.sessionKp
      ? opts.sessionKp.publicKey.toBase58()
      : !opts?.external
        ? wallet.publicKey?.toBase58()
        : undefined);
  const vChk = verifyMainnetTx(tx, {
    expectedFeePayer,
    userAuthority: !opts?.external ? wallet.publicKey?.toBase58() : undefined,
    allowSolTransfer: opts?.verify?.allowSolTransfer,
    maxSolOutLamports: opts?.verify?.maxSolOutLamports,
  });
  if (!vChk.ok) {
    throw new Error(`Security check blocked Mainnet transaction: ${vChk.reason}`);
  }
  let signed: Transaction | VersionedTransaction;
  if (opts?.sessionKp) {
    // Zero-popup Mainnet One-Click local session signing (0ms, no wallet popup!)
    if ("version" in tx) tx.sign([opts.sessionKp]);
    else tx.partialSign(opts.sessionKp);
    signed = tx;
  } else {
    const signer = opts?.external ? wallet.signExternalTransaction : wallet.signTransaction;
    if (!signer) throw new Error("Wallet signing is not available.");
    signed = opts?.external
      ? await signer(tx)
      : await wallet.signTransaction!(tx, { chain: "mainnet", silent: true });
  }
  const signedB64 = serializeAnyTx(signed);

  const waitMs = opts?.requireConfirmed ? 9000 : 2500;
  const r = await fetch("/api/phoenix/send", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ tx: signedB64, wait: waitMs, until: "confirmed" }),
  });
  const j = await r.json().catch(() => ({}));
  if (!r.ok || j?.error || j?.status === "expired") {
    throw new Error(String(j?.error || (j?.status === "expired" ? "Transaction expired before confirmation." : "Mainnet broadcast failed")));
  }
  const sig = String(j?.signature || j?.sig || "");
  if (!sig) throw new Error("No signature returned");
  return { sig, status: j?.status };
}


async function postOrderWithSession(
  wallet: W,
  authority: string,
  subaccount: number,
  payload: Record<string, any>,
): Promise<{ sig: string; status?: string }> {
  const activeSess = getActivePhoenixSession(authority, subaccount);
  const optedOut = isPhoenixOneClickOptedOut(authority);
  const hasFunding = Number(payload?.funding?.atoms ?? 0) > 0 || Number(payload?.deficitUsd ?? 0) >= 0.01;
  let sess = hasFunding ? null : activeSess;
  const pendingAuto = !activeSess && !optedOut && subaccount === 0 ? ensurePendingPhoenixSession(authority).sess : null;
  const callOnce = async (useSess: { pub: string; kp: Keypair } | null, autoDelPub?: string | null) => {
    const bodyStr = JSON.stringify({
      ...payload,
      authority,
      subaccount,
      ...(useSess
        ? { positionAuthority: useSess.pub, feePayer: useSess.pub }
        : autoDelPub
          ? { autoDelegateSession: autoDelPub }
          : {}),
    });
    let r = await fetch("/api/phoenix/order", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: bodyStr,
    });
    if (r.status === 502 || r.status === 503 || r.status === 504) {
      await new Promise((res) => setTimeout(res, 700));
      r = await fetch("/api/phoenix/order", {
        method: "POST",
        headers: { "content-type": "application/json" },
        body: bodyStr,
      });
    }
    const j = await r.json().catch(() => ({}));
    return { r, j };
  };
  let { r, j } = await callOnce(sess, pendingAuto?.pub);
  if (j?.needsRegister) {
    await ensurePhoenixRegistered(wallet, authority);
    ({ r, j } = await callOnce(sess, pendingAuto?.pub));
  }
  if ((!r.ok || !j?.tx) && j?.code === "session_low_sol" && sess) {
    const cur = readPhoenixSession(authority);
    if (cur) savePhoenixSession(authority, { ...cur, armed: false });
    sess = null;
    ({ r, j } = await callOnce(null));
  }
  if (!r.ok || !j?.tx) {
    throw new Error(String(j?.message || j?.error || "Unable to build Mainnet order."));
  }
  try {
    // Security [A-H2]: never silently escalate a session-key request to main-wallet silent signing!
    if (sess && j?.usedSession === false) {
      throw new Error("1-Click session was not applied to this transaction. Please retry with your wallet.");
    }
    const useSessKp = sess?.kp ?? null;
    const out = await signAndBroadcastMainnet(wallet, j.tx, {
      sessionKp: useSessKp,
      verify: {
        expectedFeePayer: useSessKp ? useSessKp.publicKey.toBase58() : authority,
      },
    });
    if (!sess && pendingAuto && j?.autoDelegated) {
      savePhoenixSession(authority, { ...pendingAuto, armed: true, updatedAt: Date.now() });
      try { window.dispatchEvent(new Event("solator:oneclick-changed")); } catch {}
    }
    return out;
  } catch (err: any) {
    // Security [A-H1]: if delegated key was revoked on-chain, wipe local session secret and do NOT silently re-delegate.
    if (sess && /unauthorized|signer|authority|600|custom program error/i.test(String(err?.message || ""))) {
      savePhoenixSession(authority, null);
      try { window.dispatchEvent(new Event("solator:oneclick-changed")); } catch {}
      throw new Error("1-Click session expired or revoked on-chain. Re-enable 1-Click or submit the order again.");
    }
    throw err;
  }
}

export async function enablePhoenixOneClick(wallet: W): Promise<{ sig: string; sessionPub: string }> {
  const authority = wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your wallet first.");
  const { sess } = rotatePendingPhoenixSession(authority);
  const buildReq = async () => {
    const r = await fetch("/api/phoenix/order", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({ kind: "delegate", authority, session: sess.pub, fundLamports: 3_000_000 }),
    });
    const j = await r.json().catch(() => ({}));
    return { r, j };
  };
  let { r, j } = await buildReq();
  if (j?.needsRegister) {
    await ensurePhoenixRegistered(wallet, authority);
    ({ r, j } = await buildReq());
  }
  if (!r.ok || !j?.tx) throw new Error(String(j?.message || j?.error || "Unable to enable 1-Click trading."));
  const res = await signAndBroadcastMainnet(wallet, j.tx, { verify: { expectedFeePayer: authority } });
  savePhoenixSession(authority, { ...sess, armed: true, updatedAt: Date.now() });
  try { window.dispatchEvent(new Event("solator:oneclick-changed")); } catch {}
  return { sig: res.sig, sessionPub: sess.pub };
}

export async function disablePhoenixOneClick(wallet: W): Promise<{ sig: string }> {
  const authority = wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your wallet first.");
  const r = await fetch("/api/phoenix/order", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ kind: "undelegate", authority }),
  });
  const j = await r.json().catch(() => ({}));
  if (!r.ok || !j?.tx) throw new Error(String(j?.message || j?.error || "Unable to disable 1-Click trading."));
  const res = await signAndBroadcastMainnet(wallet, j.tx, { verify: { expectedFeePayer: authority } });
  // Wipe local secret key completely and persist explicit opt-out so future orders do not auto-re-delegate
  savePhoenixSession(authority, null);
  setPhoenixOneClickOptOut(authority, true);
  try { window.dispatchEvent(new Event("solator:oneclick-changed")); } catch {}
  return { sig: res.sig };
}

export async function executePhoenixOrder(params: {
  wallet: W;
  symbol: string;
  side: "buy" | "sell";
  orderType: "market" | "limit";
  quantity: number;
  markPrice: number;
  limitPrice?: number;
  leverage: number;
  marginMode?: "cross" | "isolated";
  subaccount?: number;
  slippageBps?: number;
  reduceOnly?: boolean;
  tif?: "gtc" | "ioc" | "alo";
  freeMarginUsd?: number;
  spotUsdc?: number;
  takeProfit?: number;
  stopLoss?: number;
}): Promise<{ sig: string; ms: number }> {
  const { wallet } = params;
  const authority = wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your wallet first.");
  const t0 = performance.now();

  const estNotional = params.quantity * (params.limitPrice || params.markPrice || 0);
  const reqMargin = estNotional / Math.max(1, params.leverage);
  const free = Math.max(0, params.freeMarginUsd ?? 0);
  const spotUsdc = Math.max(0, params.spotUsdc ?? 0);
  // Atomic 1-tx JIT USDC funding: when free perp margin is below required margin (+15% fee/slippage buffer)
  // and trading wallet holds spot USDC, prepend deposit in the exact same Solana v0 transaction.
  // For Privy embedded trading wallets (dedicated to Solator), sweep full spotUsdc so subsequent orders run on
  // 1-Click delegated session keys without re-funding; for external wallets, sweep only the exact deficit + 15%.
  const rawNeed =
    !params.reduceOnly && spotUsdc >= 0.01 && free < reqMargin * 1.15
      ? wallet.embedded
        ? spotUsdc
        : Math.min(spotUsdc, Math.max(0.01, reqMargin * 1.15 - free))
      : 0;
  const fundingAtoms =
    rawNeed >= 0.01 ? Math.min(Math.floor(spotUsdc * 1e6), Math.ceil(rawNeed * 1e6)) : 0;

  const sub = params.subaccount ?? (params.marginMode === "isolated" ? 1 : 0);
  const res = await postOrderWithSession(wallet, authority, sub, {
    kind: params.orderType,
    symbol: params.symbol,
    margin: params.marginMode === "isolated" ? "isolated" : "cross",
    side: params.side,
    quantity: params.quantity,
    mark: params.markPrice,
    ...(params.orderType === "limit" && params.limitPrice ? { price: params.limitPrice, tif: params.tif || "gtc" } : {}),
    slippage: (params.slippageBps ?? 75) / 10_000,
    leverage: params.leverage,
    reduceOnly: Boolean(params.reduceOnly),
    ...(fundingAtoms > 0
      ? { funding: { asset: "EPjFWdd5AufqSSqeM2qN1xzybapC8G4wEGGkZwyTDt1v", atoms: String(fundingAtoms) } }
      : {}),
    ...(params.takeProfit && params.takeProfit > 0 ? { takeProfit: params.takeProfit } : {}),
    ...(params.stopLoss && params.stopLoss > 0 ? { stopLoss: params.stopLoss } : {}),
  });
  return { sig: res.sig, ms: Math.round(performance.now() - t0) };
}

export async function executePhoenixStopOrder(params: {
  wallet: W;
  symbol: string;
  side: "buy" | "sell";
  orderType: "stop_limit" | "stop_market" | "take_limit" | "take_market";
  quantity: number;
  triggerPrice: number;
  limitPrice?: number;
  triggerBy?: "mark" | "oracle";
  leverage: number;
  marginMode?: "cross" | "isolated";
  subaccount?: number;
  reduceOnly?: boolean;
  tif?: "gtc" | "ioc" | "alo";
}): Promise<{ sig: string; ms: number }> {
  const authority = params.wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your account first.");
  const t0 = performance.now();
  const isLimit = params.orderType === "stop_limit" || params.orderType === "take_limit";
  const isTake = params.orderType === "take_limit" || params.orderType === "take_market";
  const sub = params.subaccount ?? (params.marginMode === "isolated" ? 1 : 0);
  const res = await postOrderWithSession(params.wallet, authority, sub, {
    kind: "stop",
    symbol: params.symbol,
    margin: params.marginMode === "isolated" ? "isolated" : "cross",
    side: params.side,
    quantity: params.quantity,
    triggerPrice: params.triggerPrice,
    triggerType: isTake ? "take_profit" : "stop_loss",
    triggerBy: params.triggerBy ?? "mark",
    ...(isLimit && params.limitPrice ? { price: params.limitPrice, tif: params.tif ?? "gtc" } : {}),
    leverage: params.leverage,
    reduceOnly: Boolean(params.reduceOnly),
  });
  return { sig: res.sig, ms: Math.round(performance.now() - t0) };
}

export async function executePhoenixScaleOrders(params: {
  wallet: W;
  symbol: string;
  side: "buy" | "sell";
  totalQty: number;
  startPrice: number;
  endPrice: number;
  count: number;
  sizeSkew: number;
  markPrice: number;
  leverage: number;
  marginMode?: "cross" | "isolated";
  subaccount?: number;
  reduceOnly?: boolean;
  tif?: "gtc" | "ioc" | "alo";
  freeMarginUsd?: number;
  spotUsdc?: number;
}): Promise<{ sigs: string[]; ms: number }> {
  const t0 = performance.now();
  const n = Math.max(2, Math.min(20, Math.round(params.count)));
  const skew = Math.max(0.2, Math.min(5, params.sizeSkew || 1));
  const weights = Array.from({ length: n }, (_, i) => 1 + (skew - 1) * (i / (n - 1)));
  const wSum = weights.reduce((a, b) => a + b, 0);
  const sigs: string[] = [];
  for (let i = 0; i < n; i++) {
    const px = params.startPrice + (params.endPrice - params.startPrice) * (i / (n - 1));
    const qty = params.totalQty * (weights[i] / wSum);
    const res = await executePhoenixOrder({
      wallet: params.wallet,
      symbol: params.symbol,
      side: params.side,
      orderType: "limit",
      quantity: qty,
      markPrice: params.markPrice,
      limitPrice: px,
      leverage: params.leverage,
      marginMode: params.marginMode,
      subaccount: params.subaccount,
      reduceOnly: params.reduceOnly,
      tif: params.tif ?? "gtc",
      freeMarginUsd: i === 0 ? params.freeMarginUsd : undefined,
      spotUsdc: i === 0 ? params.spotUsdc : undefined,
    });
    sigs.push(res.sig);
  }
  return { sigs, ms: Math.round(performance.now() - t0) };
}

export async function closePhoenixPosition(params: {
  wallet: W;
  pos: PhoenixPosition;
  size?: number;
}): Promise<{ sig: string }> {
  const authority = params.wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your account first.");
  const sub = params.pos.subaccount ?? (params.pos.isolated ? 1 : 0);
  const res = await postOrderWithSession(params.wallet, authority, sub, {
    kind: "market",
    symbol: params.pos.symbol,
    margin: params.pos.isolated ? "isolated" : "cross",
    side: params.pos.side === "long" ? "sell" : "buy",
    quantity: params.size ?? params.pos.size,
    mark: params.pos.mark || params.pos.entry,
    slippage: 0.015,
    reduceOnly: true,
  });
  return { sig: res.sig };
}

async function ensurePhoenixRegistered(wallet: W, authority: string): Promise<void> {
  const regR = await fetch("/api/phoenix/order", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ kind: "register", authority }),
  });
  const regJ = await regR.json().catch(() => ({}));
  if (regR.ok && regJ?.already) return;
  if (!regR.ok || !regJ?.tx) {
    throw new Error(String(regJ?.message || regJ?.error || "Unable to activate Mainnet Phoenix margin account."));
  }
  const txObj = deserializeAnyTx(regJ.tx);
  const regChk = verifyMainnetTx(txObj, {
    expectedFeePayer: authority,
    userAuthority: authority,
    maxSolOutLamports: 60_000_000,
  });
  if (!regChk.ok) {
    throw new Error(`Security check blocked registration transaction: ${regChk.reason}`);
  }
  if (!wallet.signTransaction) throw new Error("Connected wallet cannot sign Mainnet transactions.");
  const signed = await wallet.signTransaction(txObj, { chain: "mainnet", silent: true });
  const signedB64 = serializeAnyTx(signed);
  const subR = await fetch("/api/phoenix/order", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ kind: "submit-account", authority, tx: signedB64 }),
  });
  const subJ = await subR.json().catch(() => ({}));
  if (!subR.ok) {
    throw new Error(String(subJ?.message || subJ?.error || "Mainnet margin account activation failed."));
  }
}

export async function depositPhoenixMargin(params: {
  wallet: W;
  assetMint: string;
  amount: number;
}): Promise<{ sig: string }> {
  const authority = params.wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your wallet first.");
  const buildDep = async () => {
    const r = await fetch("/api/phoenix/order", {
      method: "POST",
      headers: { "content-type": "application/json" },
      body: JSON.stringify({
        kind: "deposit",
        authority,
        subaccount: 0,
        asset: params.assetMint,
        amount: params.amount,
      }),
    });
    const j = await r.json().catch(() => ({}));
    return { r, j };
  };
  let { r, j } = await buildDep();
  if (j?.needsRegister) {
    await ensurePhoenixRegistered(params.wallet, authority);
    ({ r, j } = await buildDep());
  }
  if (!r.ok || !j?.tx) {
    throw new Error(String(j?.message || j?.error || "Unable to build Mainnet deposit transaction."));
  }
  const isSolDeposit =
    params.assetMint === "SOL" || params.assetMint === "So11111111111111111111111111111111111111112";
  return await signAndBroadcastMainnet(params.wallet, j.tx, {
    verify: { expectedFeePayer: authority, allowSolTransfer: isSolDeposit },
  });
}

export async function withdrawPhoenixMargin(params: {
  wallet: W;
  amountUsdc: number;
}): Promise<{ sig: string }> {
  const authority = params.wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your account first.");
  const r = await fetch("/api/phoenix/order", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({
      kind: "withdraw",
      authority,
      subaccount: 0,
      asset: MAINNET_USDC_MINT.toBase58(),
      amount: params.amountUsdc,
    }),
  });
  const j = await r.json().catch(() => ({}));
  if (!r.ok || !j?.tx) throw new Error(String(j?.message || j?.error || "Unable to withdraw margin."));
  return await signAndBroadcastMainnet(params.wallet, j.tx, {
    verify: { expectedFeePayer: authority },
  });
}

/** Build & send a Mainnet SPL USDC transfer (e.g. from connected Phantom into embedded trading account, or withdraw out). */
export async function transferMainnetUsdc(params: {
  wallet: W;
  from: PublicKey;
  to: PublicKey;
  amountUsdc: number;
  useExternalSigner?: boolean;
}): Promise<{ sig: string }> {
  if (!Number.isFinite(params.amountUsdc) || params.amountUsdc <= 0 || params.amountUsdc > 1e9) {
    throw new Error("Enter a valid USDC amount.");
  }
  const bhRes = await fetch("/api/phoenix/send", { cache: "no-store" });
  const bhJson = await bhRes.json().catch(() => ({}));
  if (!bhRes.ok || !bhJson?.blockhash) throw new Error("Mainnet RPC unavailable.");

  const [srcAta] = PublicKey.findProgramAddressSync(
    [params.from.toBuffer(), TOKEN_PROG.toBuffer(), MAINNET_USDC_MINT.toBuffer()],
    ATA_PROG,
  );
  const [dstAta] = PublicKey.findProgramAddressSync(
    [params.to.toBuffer(), TOKEN_PROG.toBuffer(), MAINNET_USDC_MINT.toBuffer()],
    ATA_PROG,
  );

  // CreateIdempotent Associated Token Account instruction (opcode 1)
  const createAtaIx = new TransactionInstruction({
    programId: ATA_PROG,
    keys: [
      { pubkey: params.from, isSigner: true, isWritable: true },
      { pubkey: dstAta, isSigner: false, isWritable: true },
      { pubkey: params.to, isSigner: false, isWritable: false },
      { pubkey: MAINNET_USDC_MINT, isSigner: false, isWritable: false },
      { pubkey: new PublicKey("11111111111111111111111111111111"), isSigner: false, isWritable: false },
      { pubkey: TOKEN_PROG, isSigner: false, isWritable: false },
    ],
    data: Buffer.from([1]),
  });

  // SPL Token TransferChecked (opcode 12, amount u64 LE, decimals u8 = 6)
  const atoms = BigInt(Math.floor(params.amountUsdc * 1_000_000));
  if (atoms <= 0n) throw new Error("Amount too small.");
  const data = Buffer.alloc(10);
  data[0] = 12;
  data.writeBigUInt64LE(atoms, 1);
  data[9] = 6;
  const xferIx = new TransactionInstruction({
    programId: TOKEN_PROG,
    keys: [
      { pubkey: srcAta, isSigner: false, isWritable: true },
      { pubkey: MAINNET_USDC_MINT, isSigner: false, isWritable: false },
      { pubkey: dstAta, isSigner: false, isWritable: true },
      { pubkey: params.from, isSigner: true, isWritable: false },
    ],
    data,
  });

  const tx = new Transaction().add(createAtaIx, xferIx);
  tx.feePayer = params.from;
  tx.recentBlockhash = bhJson.blockhash;
  const b64 = tx.serialize({ requireAllSignatures: false, verifySignatures: false }).toString("base64");
  return await signAndBroadcastMainnet(params.wallet, b64, {
    external: params.useExternalSigner,
    requireConfirmed: true,
    verify: { expectedFeePayer: params.from.toBase58() },
  });
}

export async function transferMainnetAsset(params: {
  wallet: W;
  from: PublicKey;
  to: PublicKey;
  assetMint: string;
  decimals: number;
  amount: number;
  useExternalSigner?: boolean;
}): Promise<{ sig: string }> {
  if (!Number.isFinite(params.amount) || params.amount <= 0 || params.amount > 1e9) {
    throw new Error("Enter a valid transfer amount.");
  }
  if (params.assetMint === MAINNET_USDC_MINT.toBase58()) {
    return await transferMainnetUsdc({
      wallet: params.wallet,
      from: params.from,
      to: params.to,
      amountUsdc: params.amount,
      useExternalSigner: params.useExternalSigner,
    });
  }
  const bhRes = await fetch("/api/phoenix/send", { cache: "no-store" });
  const bhJson = await bhRes.json().catch(() => ({}));
  if (!bhRes.ok || !bhJson?.blockhash) throw new Error("Mainnet RPC unavailable.");

  const tx = new Transaction();
  if (params.assetMint === "SOL") {
    const lamports = Math.floor(params.amount * 1e9);
    if (lamports <= 0) throw new Error("Amount too small.");
    tx.add(
      SystemProgram.transfer({
        fromPubkey: params.from,
        toPubkey: params.to,
        lamports,
      }),
    );
  } else {
    const mintPk = new PublicKey(params.assetMint);
    const [srcAta] = PublicKey.findProgramAddressSync(
      [params.from.toBuffer(), TOKEN_PROG.toBuffer(), mintPk.toBuffer()],
      ATA_PROG,
    );
    const [dstAta] = PublicKey.findProgramAddressSync(
      [params.to.toBuffer(), TOKEN_PROG.toBuffer(), mintPk.toBuffer()],
      ATA_PROG,
    );
    tx.add(
      new TransactionInstruction({
        programId: ATA_PROG,
        keys: [
          { pubkey: params.from, isSigner: true, isWritable: true },
          { pubkey: dstAta, isSigner: false, isWritable: true },
          { pubkey: params.to, isSigner: false, isWritable: false },
          { pubkey: mintPk, isSigner: false, isWritable: false },
          { pubkey: new PublicKey("11111111111111111111111111111111"), isSigner: false, isWritable: false },
          { pubkey: TOKEN_PROG, isSigner: false, isWritable: false },
        ],
        data: Buffer.from([1]),
      }),
    );
    const atoms = BigInt(Math.floor(Number((params.amount * 10 ** params.decimals).toFixed(4))));
  if (atoms <= 0n) throw new Error("Amount too small.");
    const data = Buffer.alloc(10);
    data[0] = 12;
    data.writeBigUInt64LE(atoms, 1);
    data[9] = params.decimals;
    tx.add(
      new TransactionInstruction({
        programId: TOKEN_PROG,
        keys: [
          { pubkey: srcAta, isSigner: false, isWritable: true },
          { pubkey: mintPk, isSigner: false, isWritable: false },
          { pubkey: dstAta, isSigner: false, isWritable: true },
          { pubkey: params.from, isSigner: true, isWritable: false },
        ],
        data,
      }),
    );
  }
  tx.feePayer = params.from;
  tx.recentBlockhash = bhJson.blockhash;
  const b64 = tx.serialize({ requireAllSignatures: false, verifySignatures: false }).toString("base64");
  return await signAndBroadcastMainnet(params.wallet, b64, {
    external: params.useExternalSigner,
    requireConfirmed: true,
    verify: {
      expectedFeePayer: params.from.toBase58(),
      allowSolTransfer: params.assetMint === "SOL",
    },
  });
}

export async function cancelPhoenixOrder(opts: {
  wallet: W;
  symbol: string;
  orderId: string;
  price?: number;
  side?: string;
  subaccount?: number;
}): Promise<string> {
  const authority = opts.wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect account first.");
  const res = await postOrderWithSession(opts.wallet, authority, opts.subaccount ?? 0, {
    kind: "cancel",
    symbol: opts.symbol,
    orderId: opts.orderId,
    ...(opts.price ? { price: opts.price } : {}),
    ...(opts.side ? { side: opts.side } : {}),
  });
  return res.sig;
}

export async function setPhoenixBracket(params: {
  wallet: W;
  pos: PhoenixPosition;
  takeProfit?: number | null;
  stopLoss?: number | null;
  tpOrderType?: "market" | "limit";
  tpLimitPrice?: number | null;
  slOrderType?: "market" | "limit";
  slLimitPrice?: number | null;
  clear?: boolean;
}): Promise<{ sig: string }> {
  const authority = params.wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your wallet first.");
  const sub = params.pos.subaccount ?? (params.pos.isolated ? 1 : 0);
  const res = await postOrderWithSession(params.wallet, authority, sub, {
    kind: "bracket",
    symbol: params.pos.symbol,
    margin: params.pos.isolated ? "isolated" : "cross",
    side: params.pos.side === "long" ? "buy" : "sell",
    ...(params.takeProfit && params.takeProfit > 0 ? { takeProfit: params.takeProfit } : {}),
    ...(params.stopLoss && params.stopLoss > 0 ? { stopLoss: params.stopLoss } : {}),
    ...(params.tpOrderType ? { tpOrderType: params.tpOrderType } : {}),
    ...(params.tpLimitPrice && params.tpLimitPrice > 0 ? { tpLimitPrice: params.tpLimitPrice } : {}),
    ...(params.slOrderType ? { slOrderType: params.slOrderType } : {}),
    ...(params.slLimitPrice && params.slLimitPrice > 0 ? { slLimitPrice: params.slLimitPrice } : {}),
    ...(params.clear ? { clear: true } : {}),
  });
  return { sig: res.sig };
}

export async function replacePhoenixOrder(params: {
  wallet: W;
  order: PhoenixOrder;
  newPrice: number;
  subaccount?: number;
}): Promise<{ sig: string }> {
  const authority = params.wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your wallet first.");
  const isSell = /ask|sell|short/i.test(params.order.side);
  const res = await postOrderWithSession(params.wallet, authority, params.subaccount ?? params.order.subaccount ?? 0, {
    kind: "replace",
    symbol: params.order.symbol,
    side: isSell ? "sell" : "buy",
    orderId: params.order.id,
    oldPrice: params.order.price,
    price: params.newPrice,
    quantity: params.order.size,
    reduceOnly: Boolean(params.order.reduceOnly),
  });
  return { sig: res.sig };
}


export async function activateMainnetWithUsdc(
  wallet: W,
  targetSol = 0.036,
): Promise<{ swapSig: string; inUsdc: number; outSol: number }> {
  const authority = wallet.publicKey?.toBase58();
  if (!authority) throw new Error("Connect your wallet first.");
  if (!wallet.signTransaction) throw new Error("Wallet does not support transaction signing.");

  const qr = await fetch("/api/phoenix/auto-sol", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ action: "quote", authority, targetSol }),
  });
  const qj = await qr.json().catch(() => ({}));
  if (!qr.ok || !qj?.ok || !qj?.transaction || !qj?.requestId) {
    throw new Error(String(qj?.message || "Unable to quote gasless USDC-to-SOL conversion."));
  }

  const unsignedTx = deserializeAnyTx(qj.transaction);
  const maxUsdcAtoms = BigInt(Math.ceil((Number(qj.inUsdc || 25) * 1.05) * 1e6));
  const swapChk = verifyMainnetTx(unsignedTx, {
    allowJupiter: true,
    forbidFeePayer: authority,
    userAuthority: authority,
    maxSplOutAtoms: maxUsdcAtoms,
  });
  if (!swapChk.ok) {
    throw new Error(`Security check blocked gasless swap transaction: ${swapChk.reason}`);
  }
  const signedTx = await wallet.signTransaction(unsignedTx, { chain: "mainnet", silent: true });
  const signedB64 = serializeAnyTx(signedTx);

  const er = await fetch("/api/phoenix/auto-sol", {
    method: "POST",
    headers: { "content-type": "application/json" },
    body: JSON.stringify({ action: "execute", requestId: qj.requestId, signedTransaction: signedB64 }),
  });
  const ej = await er.json().catch(() => ({}));
  if (!er.ok || !ej?.ok) {
    throw new Error(String(ej?.message || "Gasless USDC-to-SOL swap failed."));
  }

  // Poll local Agave RPC until swapped SOL lands (>= 0.029 SOL) before registering Phoenix margin account
  for (let i = 0; i < 10; i++) {
    await new Promise((res) => setTimeout(res, i === 0 ? 700 : 800));
    const check = await fetchPhoenixAccount(authority, { spotOnly: true }).catch(() => null);
    if (check && (check.sol ?? 0) >= 0.029) break;
  }
  await ensurePhoenixRegistered(wallet, authority);
  return {
    swapSig: String(ej.sig || ""),
    inUsdc: Number(qj.inUsdc || 0),
    outSol: Number(qj.outSol || 0),
  };
}
