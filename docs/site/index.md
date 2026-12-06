# What Solator is

Solator is a Solana-native TradFi perpetual futures exchange unifying **103 Traditional Finance perpetual markets** across Equities (78), Indices (12), Commodities (9), and FX (4) in a single non-custodial trading terminal.

## Hybrid execution architecture

Solator operates two complementary on-chain venues under one unified interface and portfolio:

- **Solana Mainnet TradFi Perpetuals (65 markets).** Live Mainnet orderbook execution settled on Solana Mainnet with **7-asset multi-collateral margin** (`USDC`, `SOL`, `cbBTC`, `JitoSOL`, `hSOL`, `wETH`, `wHYPE`), volume-tiered fees (`0.035% Taker / 0.005% Maker` at Tier 0), separated `Last / Mark / Index` chart streams, and delegated 1-Click Session Keys.
- **Solana Devnet TradFi Perpetuals (38 markets).** Powered by Solator's open-source Pinocchio on-chain CLOB (`7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ`), backed by a **Rust 10-venue Liquidity-Weighted Composite Oracle Engine**, zero-Pyth Ed25519 Pull-Oracle (`IX 98`), 12-lane multi-RPC submission pool, and historical OHLCV continuity from January 2026 onward.

## Core properties

- **Non-custodial.** Collateral sits in on-chain program vaults. Browser-local 1-Click Session Keys can only place or cancel orders within bounded parameters and can never initiate withdrawals.
- **24/7 TradFi pricing.** Equities, indices, commodities, and FX remain tradable around the clock. During extended and weekend sessions, session-aware oracle bounds (`±5.0%`) and off-hours `0.5x` funding damping protect traders against thin off-hours prints (see [Prices](/docs/trading/prices)).
- **Unified Portfolio.** Track 14-day rolling volume, fee tier schedule, scoped Mainnet/Devnet equity breakdown, interactive PnL & Account Value charts, positions, orders, funding, and CSV-exportable history at `/portfolio`.
- **Open to builders.** Anyone can launch an isolated perpetual market on Devnet via the permissionless Percolator architecture (see [Markets opened by anyone](/docs/percolator/overview)).

## Open-source engine

The on-chain Pinocchio program, Rust multi-venue oracle aggregator, QUIC TPU fan-out proxy, keeper, and Kani formal verification proofs are published under Apache-2.0 at [github.com/skew-labs/enginexyz](https://github.com/skew-labs/enginexyz).

> Mainnet markets trade real digital assets with leveraged liquidation risk; Devnet markets use test USDC with zero monetary value. Read [Status](/docs/status), [Fees](/docs/trading/fees), and [Risks](/docs/risks) before trading.
