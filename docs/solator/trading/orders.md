> Made for Financial House on Solana.

# Order Types & Matching Engine

Solator matches orders via a strict **Price-Time Priority (FIFO)** Central Limit Order Book (CLOB):

1. **Price Priority**: Better-priced orders always execute first (highest bid, lowest ask).
2. **Time Priority**: At the same price level, earlier resting orders fill ahead of later arrivals.
3. **Priority-Preserving Size Reduction**: Decreasing the size of an existing resting order at the same price preserves its FIFO queue position; increasing size or changing price resets queue priority.

## Supported Order Types

| Order Type | Execution Behavior | Use Case |
|---|---|---|
| **Market (IOC)** | Immediately sweeps the opposite book up to the slippage guard; unfilled remainder cancels | Instant entry/exit with bounded slippage |
| **Limit (GTC)** | Rests in the FIFO queue at the specified tick price until filled or canceled | Precision entry and maker fee rebates |
| **Post-Only (ALO)** | Guaranteed to rest as a maker order; rejects if it would cross the spread | Zero taker fee exposure for makers |
| **IOC (Immediate-or-Cancel)** | Fills available liquidity at or better than limit price; cancels remainder | Sweeping top levels without leaving resting orders |
| **FOK (Fill-or-Kill)** | Either fills 100% atomically or reverts with zero partial fill | Atomic block execution |
| **Reduce-Only** | Strictly reduces existing position size; never flips net direction | Safe profit-taking and risk reduction |
| **TP / SL Triggers** | Conditional triggers evaluated against **Mark Price** (not noisy single trade prints) | Automated stop-loss and take-profit protection |
| **TWAP** | Slices large orders across fixed time intervals | Minimizing market impact |

## Self-Trade Prevention (STP)

Orders from the same account never match against each other. If an incoming aggressive order would cross against the trader's own resting quote, the resting side is canceled automatically before matching continues through the book.
