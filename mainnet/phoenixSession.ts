"use client";
// Per-wallet local session keypair for Mainnet Phoenix One-Click Trading (on-chain positionAuthority delegation).
// Security: PositionAuthoritySwap is disabled on-chain, so the session key can ONLY trade, cancel, and set TP/SL
// — it can NEVER withdraw, transfer, or swap collateral.
// Hardening: 24h auto-TTL expiry, explicit opt-out flag respected across orders, and fresh keypair rotation on re-enable.
import { Keypair } from "@solana/web3.js";

const PREFIX = "solator:phx_oc:v1:";
const OPTOUT_PREFIX = "solator:phx_oc_optout:v1:";
export const PHOENIX_SESSION_TTL_MS = 24 * 60 * 60 * 1000;

export interface PhoenixLocalSession {
  owner: string;
  pub: string;
  secret: number[];
  armed: boolean;
  updatedAt: number;
}

export function isPhoenixOneClickOptedOut(owner?: string | null): boolean {
  if (!owner || typeof window === "undefined") return false;
  try {
    return localStorage.getItem(OPTOUT_PREFIX + owner) === "1";
  } catch {
    return false;
  }
}

export function setPhoenixOneClickOptOut(owner: string, optedOut: boolean) {
  if (!owner || typeof window === "undefined") return;
  try {
    if (optedOut) localStorage.setItem(OPTOUT_PREFIX + owner, "1");
    else localStorage.removeItem(OPTOUT_PREFIX + owner);
  } catch {}
}

export function readPhoenixSession(owner?: string | null): PhoenixLocalSession | null {
  if (!owner || typeof window === "undefined") return null;
  try {
    const raw = localStorage.getItem(PREFIX + owner);
    if (!raw) return null;
    const j = JSON.parse(raw);
    if (j?.owner === owner && typeof j?.pub === "string" && Array.isArray(j?.secret) && j.secret.length === 64) {
      const updatedAt = Number(j.updatedAt || 0);
      if (updatedAt > 0 && Date.now() - updatedAt > PHOENIX_SESSION_TTL_MS) {
        try { localStorage.removeItem(PREFIX + owner); } catch {}
        return null;
      }
      const kp = Keypair.fromSecretKey(Uint8Array.from(j.secret));
      if (kp.publicKey.toBase58() !== j.pub) {
        try { localStorage.removeItem(PREFIX + owner); } catch {}
        return null;
      }
      return {
        owner: j.owner,
        pub: j.pub,
        secret: j.secret,
        armed: Boolean(j.armed),
        updatedAt,
      };
    }
  } catch {}
  return null;
}

export function savePhoenixSession(owner: string, sess: PhoenixLocalSession | null) {
  if (typeof window === "undefined") return;
  try {
    if (sess) localStorage.setItem(PREFIX + owner, JSON.stringify(sess));
    else localStorage.removeItem(PREFIX + owner);
  } catch {}
  window.dispatchEvent(new Event("solator:phx-oc"));
}

export function rotatePendingPhoenixSession(owner: string): { sess: PhoenixLocalSession; kp: Keypair } {
  setPhoenixOneClickOptOut(owner, false);
  const kp = Keypair.generate();
  const sess: PhoenixLocalSession = {
    owner,
    pub: kp.publicKey.toBase58(),
    secret: Array.from(kp.secretKey),
    armed: false,
    updatedAt: Date.now(),
  };
  savePhoenixSession(owner, sess);
  return { sess, kp };
}

export function ensurePendingPhoenixSession(owner: string): { sess: PhoenixLocalSession; kp: Keypair } {
  const cur = readPhoenixSession(owner);
  if (cur) {
    try {
      return { sess: cur, kp: Keypair.fromSecretKey(Uint8Array.from(cur.secret)) };
    } catch {
      savePhoenixSession(owner, null);
    }
  }
  const kp = Keypair.generate();
  const sess: PhoenixLocalSession = {
    owner,
    pub: kp.publicKey.toBase58(),
    secret: Array.from(kp.secretKey),
    armed: false,
    updatedAt: Date.now(),
  };
  savePhoenixSession(owner, sess);
  return { sess, kp };
}

export function syncPhoenixSessionOnChain(owner?: string | null, onChainPosAuth?: string | null): boolean {
  if (!owner || !onChainPosAuth) return false;
  const cur = readPhoenixSession(owner);
  if (!cur) return false;
  const matched = cur.pub === onChainPosAuth;
  if (matched && !cur.armed && !isPhoenixOneClickOptedOut(owner)) {
    savePhoenixSession(owner, { ...cur, armed: true, updatedAt: Date.now() });
  } else if (!matched && cur.armed) {
    // Revoked or overwritten by another device on-chain: wipe local secret key
    savePhoenixSession(owner, null);
  }
  return matched && !isPhoenixOneClickOptedOut(owner);
}

export function getActivePhoenixSession(
  owner?: string | null,
  sub = 0,
): { pub: string; kp: Keypair } | null {
  if (!owner || sub !== 0) return null;
  if (isPhoenixOneClickOptedOut(owner)) return null;
  const cur = readPhoenixSession(owner);
  if (!cur || !cur.armed) return null;
  if (!cur.updatedAt || Date.now() - cur.updatedAt > PHOENIX_SESSION_TTL_MS) {
    savePhoenixSession(owner, null);
    return null;
  }
  try {
    return { pub: cur.pub, kp: Keypair.fromSecretKey(Uint8Array.from(cur.secret)) };
  } catch {
    return null;
  }
}
