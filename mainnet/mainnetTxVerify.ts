// Client & server Solana Mainnet transaction safety verifier.
// Inspects every top-level instruction BEFORE silent signing or relay submission to prevent
// compromised-upstream / MITM blind-signing drains (SPL SetAuthority/Approve, unknown programs, SOL drain).
import { Transaction, VersionedTransaction } from "@solana/web3.js";

export const SYSTEM_PROGRAM_ID = "11111111111111111111111111111111";
export const COMPUTE_BUDGET_PROGRAM_ID = "ComputeBudget111111111111111111111111111111";
export const SPL_TOKEN_PROGRAM_ID = "TokenkegQfeZyiNwAJbNbGKPFXCWuBvf9Ss623VQ5DA";
export const SPL_TOKEN_2022_PROGRAM_ID = "TokenzQdBNbLqP5VEhdkAS6EPFLC1PHnBqCXEpPxuEb";
export const ATA_PROGRAM_ID = "ATokenGPvbdGVxr1b2hvZbsiqW5xWH25efTNsLJA8knL";
export const MEMO_V1_PROGRAM_ID = "Memo1UhkJRfHyvLMcVucJwxXeuD728EqVDDwQDxFMNo";
export const MEMO_V2_PROGRAM_ID = "MemoSq4gqABAXKb96qnH8TysNcWxMyWCqXgDLGmfcHr";
export const PHOENIX_PERPS_PROGRAM_ID = "EtrnLzgbS7nMMy5fbD42kXiUzGg8XQzJ972Xtk1cjWih";
export const PHOENIX_MAINNET_ALT_ADDR = "9s9wVKWUxsawPPEHwKaTuK7SKnfLSrxDRyVdRshuwwsi";

export const BASE_ALLOWED_PROGRAMS = new Set<string>([
  SYSTEM_PROGRAM_ID,
  COMPUTE_BUDGET_PROGRAM_ID,
  SPL_TOKEN_PROGRAM_ID,
  SPL_TOKEN_2022_PROGRAM_ID,
  ATA_PROGRAM_ID,
  MEMO_V1_PROGRAM_ID,
  MEMO_V2_PROGRAM_ID,
  PHOENIX_PERPS_PROGRAM_ID,
]);

// SPL Token / Token-2022 dangerous opcodes that can hijack or delegate user token accounts
const FORBIDDEN_SPL_OPCODES = new Set<number>([
  4,  // Approve
  6,  // SetAuthority
  13, // ApproveChecked
]);

// SystemProgram dangerous opcodes (u32 LE) that can reassign account ownership
const FORBIDDEN_SYSTEM_OPCODES = new Set<number>([
  1,  // Assign
  8,  // Allocate
  9,  // AllocateWithSeed
  10, // AssignWithSeed
]);

export interface VerifyMainnetTxOpts {
  expectedFeePayer?: string;
  forbidFeePayer?: string;
  userAuthority?: string;
  allowJupiter?: boolean;
  allowSolTransfer?: boolean;
  maxSolOutLamports?: number;
  maxSplOutAtoms?: bigint;
  requireExpectedAltOnly?: boolean;
}

interface NormalizedIx {
  programId: string;
  accountKeys: (string | null)[];
  data: Uint8Array;
}

function readU32LE(buf: Uint8Array, offset: number): number {
  return (
    (buf[offset] |
      (buf[offset + 1] << 8) |
      (buf[offset + 2] << 16) |
      (buf[offset + 3] << 24)) >>>
    0
  );
}

function readU64LE(buf: Uint8Array, offset: number): bigint {
  let val = 0n;
  for (let i = 0; i < 8; i++) {
    val |= BigInt(buf[offset + i]) << BigInt(i * 8);
  }
  return val;
}

function extractTxStructure(tx: Transaction | VersionedTransaction): {
  feePayer: string | null;
  ixs: NormalizedIx[];
  altKeys: string[];
} {
  if ("version" in tx) {
    const msg = tx.message;
    const staticKeys = msg.staticAccountKeys.map((k) => k.toBase58());
    const feePayer = staticKeys[0] ?? null;
    const altKeys =
      "addressTableLookups" in msg && Array.isArray(msg.addressTableLookups)
        ? msg.addressTableLookups.map((l) => l.accountKey.toBase58())
        : [];
    const ixs: NormalizedIx[] = [];
    for (const cix of msg.compiledInstructions) {
      const programId = staticKeys[cix.programIdIndex];
      if (!programId) {
        throw new Error("Transaction instruction references out-of-range programIdIndex.");
      }
      const accountKeys = cix.accountKeyIndexes.map((idx) => staticKeys[idx] ?? null);
      ixs.push({ programId, accountKeys, data: cix.data });
    }
    return { feePayer, ixs, altKeys };
  }
  const feePayer = tx.feePayer ? tx.feePayer.toBase58() : null;
  const ixs: NormalizedIx[] = tx.instructions.map((ix) => ({
    programId: ix.programId.toBase58(),
    accountKeys: ix.keys.map((k) => k.pubkey.toBase58()),
    data: ix.data,
  }));
  return { feePayer, ixs, altKeys: [] };
}

export function verifyMainnetTx(
  tx: Transaction | VersionedTransaction,
  opts: VerifyMainnetTxOpts = {},
): { ok: true } | { ok: false; reason: string } {
  let feePayer: string | null;
  let ixs: NormalizedIx[];
  let altKeys: string[];
  try {
    ({ feePayer, ixs, altKeys } = extractTxStructure(tx));
  } catch (e: any) {
    return { ok: false, reason: String(e?.message || "Malformed transaction structure.") };
  }

  if (!feePayer) {
    return { ok: false, reason: "Missing transaction feePayer." };
  }
  if (opts.expectedFeePayer && feePayer !== opts.expectedFeePayer) {
    return { ok: false, reason: `Unexpected feePayer (${feePayer.slice(0, 8)} != ${opts.expectedFeePayer.slice(0, 8)}).` };
  }
  if (opts.forbidFeePayer && feePayer === opts.forbidFeePayer) {
    return { ok: false, reason: "Transaction unexpectedly sets user wallet as feePayer." };
  }
  if (!ixs.length || ixs.length > 32) {
    return { ok: false, reason: `Invalid instruction count (${ixs.length}).` };
  }

  const checkAltOnly = opts.requireExpectedAltOnly ?? !opts.allowJupiter;
  if (checkAltOnly && altKeys.some((k) => k !== PHOENIX_MAINNET_ALT_ADDR)) {
    return { ok: false, reason: "Transaction references an unverified Address Lookup Table." };
  }

  const maxSolOut = opts.maxSolOutLamports ?? 60_000_000; // 0.06 SOL default cap (covers rent 0.029 + 1-click topup + tip)
  let totalSolOut = 0n;
  let totalSplOut = 0n;

  for (const ix of ixs) {
    if (!opts.allowJupiter && !BASE_ALLOWED_PROGRAMS.has(ix.programId)) {
      return { ok: false, reason: `Blocked unverified Mainnet program: ${ix.programId.slice(0, 12)}...` };
    }

    // 1. SPL Token / Token-2022 checks
    if (ix.programId === SPL_TOKEN_PROGRAM_ID || ix.programId === SPL_TOKEN_2022_PROGRAM_ID) {
      if (ix.data.length >= 1) {
        const op = ix.data[0];
        if (FORBIDDEN_SPL_OPCODES.has(op)) {
          return { ok: false, reason: `Blocked dangerous SPL Token instruction (opcode ${op}).` };
        }
        if (opts.maxSplOutAtoms != null && opts.userAuthority) {
          // Transfer (opcode 3): keys [src, dst, authority], amount u64 LE @ 1
          if (op === 3 && ix.data.length >= 9 && ix.accountKeys[2] === opts.userAuthority) {
            totalSplOut += readU64LE(ix.data, 1);
          }
          // TransferChecked (opcode 12): keys [src, mint, dst, authority], amount u64 LE @ 1
          if (op === 12 && ix.data.length >= 10 && ix.accountKeys[3] === opts.userAuthority) {
            totalSplOut += readU64LE(ix.data, 1);
          }
        }
      }
    }

    // 2. System Program checks
    if (ix.programId === SYSTEM_PROGRAM_ID && ix.data.length >= 4) {
      const sysOp = readU32LE(ix.data, 0);
      if (FORBIDDEN_SYSTEM_OPCODES.has(sysOp)) {
        if (!opts.userAuthority || ix.accountKeys[0] === opts.userAuthority) {
          return { ok: false, reason: `Blocked dangerous SystemProgram instruction (opcode ${sysOp}).` };
        }
      }
      // SystemProgram.Transfer (opcode 2): keys [from, to], lamports u64 LE @ 4
      if (sysOp === 2 && ix.data.length >= 12) {
        const from = ix.accountKeys[0];
        const lamports = readU64LE(ix.data, 4);
        if (opts.allowJupiter && opts.userAuthority && from === opts.userAuthority && lamports > 0n) {
          return { ok: false, reason: "Gasless swap unexpectedly transfers SOL out of user wallet." };
        }
        if (!opts.allowSolTransfer && (!opts.userAuthority || from === opts.userAuthority)) {
          totalSolOut += lamports;
        }
      }
      // SystemProgram.CreateAccount (opcode 0): keys [from, newAccount], lamports u64 LE @ 4
      if (sysOp === 0 && ix.data.length >= 12) {
        const from = ix.accountKeys[0];
        const lamports = readU64LE(ix.data, 4);
        if (!opts.allowSolTransfer && (!opts.userAuthority || from === opts.userAuthority)) {
          totalSolOut += lamports;
        }
      }
    }
  }

  if (!opts.allowSolTransfer && totalSolOut > BigInt(maxSolOut)) {
    return {
      ok: false,
      reason: `Blocked excessive SOL outflow (${(Number(totalSolOut) / 1e9).toFixed(4)} SOL > cap ${(maxSolOut / 1e9).toFixed(4)} SOL).`,
    };
  }
  if (opts.maxSplOutAtoms != null && totalSplOut > opts.maxSplOutAtoms) {
    return {
      ok: false,
      reason: `Blocked excessive token outflow (${totalSplOut.toString()} atoms > cap ${opts.maxSplOutAtoms.toString()}).`,
    };
  }

  return { ok: true };
}
