# Status

Last updated: **6 December 2026**

| Component | Live Specification |
|---|---|
| Mainnet Venue | **65 TradFi Perpetual Markets** on Solana Mainnet (live orderbooks, 7-asset multi-collateral) |
| Devnet Venue | **38 TradFi Perpetual Markets** on Solana Devnet (`7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ`) |
| Total Catalog | **103 TradFi Perpetuals** — 78 Stocks, 12 Indices, 9 Commodities, 4 FX |
| Oracle Engine | Rust **10-venue Liquidity-Weighted Composite Oracle** + Ed25519 Pull-Oracle (`IX 98`) |
| Chart Engine | Separated **Last / Mark / Index** candles (`1m`–`1D`), Jan 2026+ Devnet backfill, continuous parity healer |
| Devnet RPC Pool | **12-lane** multi-provider Devnet RPC router with automatic failover |
| Source Repository | [github.com/skew-labs/enginexyz](https://github.com/skew-labs/enginexyz) (Apache-2.0) |
| Security Review | Internal review, Kani formal proofs (`program/src/proofs.rs`), LiteSVM SBF test suite; third-party audit pending |

## Live capabilities

- **Trading Terminal (`/trade`)**: Full-width Limit Price entry with live `BID / MID / ASK` presets, Market/Limit/Pro (`Post-only`, `IOC`, `FOK`, `Reduce-only`, `TP/SL`, `TWAP`), exact-fit Order Book with cumulative hover VWAP, collapsible top Watchlist/Movers ticker bar, and Light/Dark themes.
- **Portfolio Dashboard (`/portfolio`)**: Institutional 3-column bento layout with 14-day rolling volume modal, Tier 0–5 fee schedule modal, scoped `All / Mainnet / Devnet` equity tree, interactive `PNL / Account Value / Perps PNL` chart, and 8-tab unified ledger (`Balances`, `Positions`, `Open Orders`, `TP/SL & TWAP`, `Trade History`, `Funding History`, `Order History`, `Account Activity`) with CSV export.
- **1-Click Session Keys**: Time-bounded, withdrawal-disabled local session keys for zero-popup order entry on both Mainnet and Devnet.
- **Permissionless Percolator Markets**: Anyone can deploy an isolated-vault Devnet market via CLI with an on-chain insurance bond.

## Known limitations & roadmap

- **External Audit**: Solator's native Pinocchio Devnet program has Kani invariant proofs and LiteSVM integration coverage, but has not yet completed an independent third-party audit.
- **Percolator Liquidations**: Permissionless markets rely on their creator's keeper loop and opportunistic liquidators; Solator does not guarantee liquidation liveness for third-party Percolator markets.
- **Account Closure**: Native Devnet market accounts cannot currently be closed to reclaim rent.

## Devnet Faucet

New Devnet sessions automatically provision `$10,000` test USDC (6 decimals, zero monetary value) and gas SOL (`0.025 SOL` top-up) subject to per-wallet and per-IP rate limits.
