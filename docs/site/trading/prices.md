# Prices, Oracles & Chart Modes

Solator strictly separates three independent price feeds across both execution and charting (`Last | Mark | Index` selector on `/trade`):

| Feed | Definition | Primary Use |
|---|---|---|
| **Last** | Live executed trade prints (Mainnet trade candles; Devnet execution/oracle prints) | Trade tape, execution charts |
| **Mark** | Median of `Index`, `Book Mid`, and `Index + EMA(Book Mid − Index)`, clamped within `±5%` of `Index` | Unrealized PnL, margin health, liquidations |
| **Index** | Underlying external spot/reference price | Funding premium, oracle anchor |

> Each chart mode (`Last`, `Mark`, `Index`) is stored and streamed in its own isolated candle pipeline (`1m`, `5m`, `15m`, `1h`, `4h`, `1D`) with zero cross-mode blending.

## Rust 10-Venue Liquidity-Weighted Composite Oracle (Devnet TradFi)

All 37 Devnet TradFi markets are priced by Solator's dedicated Rust multi-venue oracle engine:

1. **10-venue aggregation**: Continuously ingests real-time quotes across 10 independent market-data and liquidity venues, rejecting stale ticks and statistical outliers via liquidity-weighted trimmed median.
2. **Zero-Pyth Ed25519 Pull-Oracle (`IX 98`)**: Cryptographically signed oracle attestations can be verified directly inside Solana transactions without external Pyth feed dependencies.
3. **Historical Continuity & Parity Healing**: Devnet TradFi charts carry full historical OHLCV data from **January 2026** seamlessly stitched into the live composite oracle stream, monitored every 90 seconds by an automated parity healer.

## On-Chain Oracle Guards

| Guard | Enforcement Rule |
|---|---|
| **Freshness** | If the oracle age exceeds the market's freshness limit (120s for listed markets), new risk-increasing orders pause while reduce-only closes, cancels, and withdrawals remain enabled. |
| **Confidence** | Feeds whose reported uncertainty exceeds `1.0%` of price are rejected. |
| **Single-Post Jump Guard** | A single update moving more than `5.0%` is held for confirmation before new risk opens. |
| **Auction / Reopen Step Guard** | Smoothly steps large overnight or weekend cash-market opening gaps to prevent spurious liquidation wicks. |
| **Extended / Weekend Bounds** | During off-hours and weekends, mark/book pricing is bounded within **`±5.0%`** of the last primary-session reference anchor. |
