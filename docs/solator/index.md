> Made for Financial House on Solana.

# What Solator Is

Solator is an institutional, **24/7 TradFi Perpetuals Exchange on Solana**, purpose-built for continuous price discovery across global equities, equity indices, commodities, and foreign exchange.

Solator combines a deterministic on-chain Central Limit Order Book (**CLOB**), a **3-Stream Chart Engine** (`Mark / Last / Index`), and a low-latency **Liquidity-Weighted Composite Oracle** so traders can access 102 real-world perpetual markets around the clock—including overnight, pre-market, after-hours, and weekend sessions.

## Core Architecture

| Layer | Component | Role |
|---|---|---|
| **Trading Terminal** | Web Workstation (`www.solator.xyz`) | Institutional terminal with 3-mode charting (`Mark / Last / Index`), real-time L2 order book, order entry, and unified portfolio ledger |
| **Exchange API & Streams** | REST `/info` & WebSocket `/ws` | Real-time L2 order books, executed trades, market statistics, account state, and rolling leaderboards |
| **3-Stream Chart Engine** | REST `/chart-api` & WebSocket `/chart-ws` | Independently maintained `Mark`, `Last`, and `Index` OHLCV streams with continuous off-hours mark tracking |
| **On-Chain Matching Engine** | Solana Perpetuals Program (`GzQXmUPc...`) | Non-custodial on-chain CLOB with strict Price-Time Priority (FIFO), deterministic risk checks, and USDC settlement |
| **Composite Oracle** | Liquidity-Weighted Multi-Venue Oracle | Outlier-filtered external reference pricing with bounded off-hours internal price discovery |

## Key Properties

- **100% TradFi Focus (102 Perpetuals)**: 77 Stocks, 12 Indices, 9 Commodities, and 4 FX markets—curated listings with continuous institutional liquidity.
- **Unified Cross-Margin & Isolated Margin**: Trade equities, indices, gold, oil, and FX from a single collateral account with portfolio-level margin offsets or per-position isolated risk.
- **24/7 Continuous Mark Pricing**: Even when NYSE, NASDAQ, CME, or KRX cash venues close, Solator transitions smoothly into bounded internal price discovery (`±5.0%` discovery band) with continuous exponential damping.
- **Non-Custodial Solvency Invariant**: Unrealized positive PnL is junior to realized collateral and cannot be withdrawn prior to settlement, preventing unbacked collateral drain during earnings or weekend gaps.
