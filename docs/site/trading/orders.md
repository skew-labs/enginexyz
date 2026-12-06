# Order types & execution rules

| Order Type | Execution Rule |
|---|---|
| **Market** | Executes immediately against resting book & maker slab liquidity up to the configured slippage tolerance (`1.8%` protective cushion on Devnet). Any unfilled remainder cancels immediately. |
| **Limit** | Rests on the order book at your specified price until filled or cancelled. Supports one-click `BID`, `MID`, and `ASK` price fills and `Alt + Click` directly on the chart. |
| **Post-only** | Enforces maker-only placement; rejects or slides behind the opposite touch instead of crossing the spread. |
| **Immediate-or-Cancel (IOC)** | Fills available size at the limit price or better and cancels any unfilled remainder immediately. |
| **Fill-or-Kill (FOK)** | Executes the entire requested quantity immediately at the limit price or better, or reverts atomically. |
| **Reduce-only** | Strictly reduces an existing open position; cannot flip direction or increase net exposure. |
| **Take-Profit / Stop-Loss (TP/SL)** | Triggers when the reference price crosses the trigger threshold. Market TP/SL exits are bounded within `10%` of mark to guard against extreme book sweeps. |
| **TWAP** | Splits a parent order into time-sliced child executions over a fixed schedule. |

## Hybrid matching on the native CLOB

A Devnet taker transaction atomically sweeps **both** liquidity layers in a single Solana transaction:

1. **FastBook / Maker Slabs**: Pegged multi-level maker quotes updated continuously against the Rust 10-venue composite oracle.
2. **Resting Shards**: User-submitted resting limit orders (up to 64 orders per shard). Deferred maker fills are credited automatically on the account's next interaction or keeper crank.

## One-Click Session Keys

Enabling **1-Click Trading** in Settings generates an ephemeral Ed25519 session key strictly in your browser's `localStorage` and delegates time-bounded order-placement and cancellation authority:

- **Mainnet & Devnet supported**: Eliminates repeated wallet popups during active trading.
- **Strictly non-custodial**: Session keys **cannot** withdraw collateral or transfer funds out of your wallet. Revoke anytime in Settings.
