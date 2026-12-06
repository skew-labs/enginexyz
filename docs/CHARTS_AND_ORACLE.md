# Charts & 10-Venue Composite Oracle Architecture

**Updated:** 6 December 2026

## 1. Separated 3-Mode Chart Engine (`Last | Mark | Index`)

Solator strictly isolates three independent candle streams across every timeframe (`1m`, `5m`, `15m`, `1h`, `4h`, `1D`) so execution prints, mark-to-market risk prices, and underlying spot indices never cross-contaminate:

| Chart Mode | Mainnet Source (65 Markets) | Devnet Source (38 TradFi Markets) |
|---|---|---|
| **Last** | Live Mainnet trade candle prints (`phoenix:{SYM}`) | Live Devnet execution & composite print stream |
| **Mark** | Real venue `markOpen..markClose` candles (`phoenix_mark:{SYM}`) | On-chain Mark calculation (median of Index, Book Mid, smoothed basis within `±5%`) |
| **Index** | Underlying external spot/reference index (`phoenix_index:{SYM}`) | Rust 10-venue Liquidity-Weighted Composite Oracle stream |

### Anti-Bleed & Continuity Guarantees
- **Isolated API Cache:** `solator-api` caches candle series keyed strictly by `(symbol, interval_secs, mode)` with no fallback blending across modes.
- **Weekend Index Continuity:** When cash markets are closed on weekends and a narrow `startTime` window yields no new spot prints, the index endpoint serves the latest valid session window cleanly without injecting synthetic flat bars or price spikes.
- **No Cross-Mode WebSocket Bleed:** The frontend chart stream ignores trade tick updates when viewing `Mark` or `Index` mode, ensuring each mode renders its true historical and live series.

---

## 2. Rust 10-Venue Liquidity-Weighted Composite Oracle (Devnet TradFi)

All 37 Devnet TradFi markets are priced continuously by Solator's multi-venue Rust oracle engine:

1. **10-Venue Ingestion:** Pulls real-time quotes across 10 independent market-data and liquidity venues in parallel.
2. **Liquidity-Weighted Trimmed Median:** Weights active venues by liquidity reliability and rejects stale ticks (`> freshness threshold`) and outlier prints (`> confidence band`).
3. **Zero-Pyth Ed25519 Pull-Oracle (`IX 98`):** Signs compact oracle attestations verifiable natively inside Solana transactions via Ed25519 signature verification without Pyth account dependencies.
4. **Auction Step Guard:** Smooths large cash-market open/reopen gaps across bounded steps to protect positions against single-tick liquidation wicks.

---

## 3. January 2026+ Historical Backfill & Continuous Parity Healer

- **Full Historical Continuity:** Every Devnet TradFi market (`1m`, `5m`, `15m`, `1h`, `4h`, `1D`) is backfilled from **January 2026** and stitched directly to live composite oracle bars with persistent on-disk cache state.
- **Automated Parity Healer (`solator-chart-healer`):** Runs on a 90-second verification loop comparing Mainnet candles against upstream venue ground truth and verifying Devnet OHLCV integrity, automatically repairing drifted bars with zero manual intervention.

---

## 4. 12-Lane Multi-Provider Devnet RPC Router

Devnet transaction submission and account reads are routed through a 12-lane egress pool (`4` independent egress IPs × `3` public Devnet RPC providers) with dedicated `sendTransaction` lane share (`25%` capacity, `8` in-flight cap), preventing single-provider rate-limit stalls (`-32005`) while maintaining real-time order execution and pegged market-making across all 37 Devnet markets.
