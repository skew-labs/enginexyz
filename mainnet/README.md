> Made for Financial House on Solana.

# Mainnet Non-Custodial Execution Layer (`mainnet/`)

Pure TypeScript transaction-building, delegated session-key, and ultra-low-latency multi-path relay modules for **Solator Mainnet**—decoupled from any UI framework.

## Security Invariants

1. **Strict Non-Custodial Authority (`feePayer === userWallet`):** Every deposit, withdrawal, order placement, cancel, and close transaction is constructed for the user's own wallet authority and signed directly on the client. No shared protocol custody vault or server-held user private keys exist anywhere in the stack.
2. **Swap-Off Scoped 1-Click Delegation:** Ephemeral browser session keys (`phoenixSession.ts`) are scoped exclusively to position execution with swap authority explicitly disabled on-chain, preventing collateral redirection or unauthorized transfers.
3. **Wire-Level Tip Inspection & Multi-Path Landing (`phoenixSender.ts`):** Signed `VersionedTransaction` payloads are deserialized and inspected at the wire level (`inspectWire`) to route deterministically across:
   - Dual-region Helius SWQoS (`fra` + `tyo`, `swqos_only` vs dual-tip routing)
   - Jito Block Engine (`frankfurt` + `tokyo`)
   - Parallel multi-RPC `skipPreflight` fanout with adaptive local (`25ms`) / remote (`120ms`) landing watch and `200ms` rebroadcast loop

## Modules

| File | Responsibility |
|---|---|
| `phoenixTx.ts` | Non-custodial Mainnet transaction builder (`@ellipsis-labs/rise`, Address Lookup Tables, multi-collateral deposits/withdrawals, limit/market/conditional orders, swap-off delegation). |
| `phoenixSender.ts` | Wire-level tip inspection, dual-region SWQoS + Jito + multi-RPC parallel fanout, landing tracker, and bounded rebroadcast loop. |
| `phoenix.ts` | Mainnet RPC pool with automatic 429 cooldown failover, cached blockhash/market metadata, and SPL/SOL wallet balance readers. |
| `phoenixClient.ts` | Client-side non-custodial signing bridge and 1-TX auto-deposit execution flow (`WalletSigner` interface). |
| `phoenixSession.ts` | Ephemeral delegated session key generation and on-chain authority synchronization. |

## Configuration (Environment Variables)

- `SOLANA_MAINNET_RPC` — Primary Solana Mainnet RPC endpoint (local Agave node recommended; automatic failover to public RPCs).
- `PHOENIX_UPSTREAM_ORIGIN` — Optional upstream Phoenix market-data bridge origin (no hardcoded fallback).
- `PHOENIX_PERP_API_URL` — Venue API endpoint (defaults to `https://perp-api.phoenix.trade`).
- `HELIUS_SENDER_URLS` — Comma-separated Helius SWQoS sender URLs.
- `JITO_TX_URLS` — Comma-separated Jito Block Engine transaction endpoints.
