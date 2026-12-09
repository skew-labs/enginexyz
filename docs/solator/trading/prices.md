> Made for Financial House on Solana.

# Mark Price, Index Price & 3-Stream Charting

Solator strictly separates **Index (Underlier) Price**, **Mark Price**, and **Last Price** across risk calculations, liquidations, funding, and charting.

## 1. Index Price ($P_{\text{index}}$)

The **Index Price** represents the external fair value of the underlying TradFi asset:
- Derived from Solator's **Liquidity-Weighted Composite Oracle**, aggregating institutional equity, futures, ETF, and FX reference venues.
- Outlier venues deviating beyond the confidence threshold are excluded before computing the weighted median.
- Serves as the anchor for Mark Price and Funding Rate calculation.

## 2. Mark Price ($P_{\text{mark}}$)

**Mark Price** governs **Unrealized PnL, Margin Health, Liquidations, and TP/SL Triggers**, protecting traders from localized order-book wicks:

$$P_{\text{mark}} = \operatorname{Median}\Big(P_{\text{eff\_index}},\; P_{\text{eff\_index}} + \operatorname{EMA}_{150\text{s}}(P_{\text{mid}} - P_{\text{eff\_index}}),\; \operatorname{Median}(P_{\text{bid}}, P_{\text{ask}}, P_{\text{last}})\Big)$$

Where:
- $P_{\text{eff\_index}}$ is the effective reference index (equal to $P_{\text{index}}$ during regular sessions).
- $P_{\text{mid}} = (P_{\text{bid}} + P_{\text{ask}}) / 2$ is the order-book mid-price.
- $P_{\text{bid}}, P_{\text{ask}}, P_{\text{last}}$ are the Best Bid, Best Ask, and Last Traded Price.
- $\operatorname{EMA}_{150\text{s}}$ is the 150-second exponential moving average of the perpetual basis.

### Weekend & Off-Hours Stale-Index Discovery (IPD-EMA)
When primary cash markets (NYSE, NASDAQ, CME, KRX) are closed and $P_{\text{index}}$ remains static for $>120\text{s}$, Solator activates bounded **Internal Price Discovery** ($\tau = 1800\text{s}, c = 0.1$):
- Order-book pressure ($P_{\text{mid}} - P_{\text{anchor}}$) smoothly updates the effective anchor with exponential decay $\beta = e^{-\Delta t^* / \tau}$, clamped strictly within **`±5.0%`** discovery bounds around the last external close.
- When regular cash markets reopen, the anchor smoothly reconverges to the live external composite index without artificial liquidation spikes.

## 3. Last Price ($P_{\text{last}}$)

The **Last Price** is strictly the price of the most recent executed trade on the order book, paired with real executed trade volume.

## 4. Three-Stream Charting (`Mark / Last / Index`)

Traders can switch seamlessly between three independently maintained OHLCV series across 6 intervals (`1m`, `5m`, `15m`, `1h`, `4h`, `1D`):

| Chart Mode | Series Definition | Continuity & Volume Rules |
|---|---|---|
| **`Mark`** (Default) | 1s real-time Mark Price series | Continuous `open[t] = close[t-1]` bar chaining across off-hours and weekends |
| **`Last`** | Executed trade prints | Displays real executed trade volume; zero-volume carry-forward bars excluded |
| **`Index`** | External composite underlier index | Tracks the underlying spot/futures reference price across all 102 markets |
