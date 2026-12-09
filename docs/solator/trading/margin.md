> Made for Financial House on Solana.

# Cross & Isolated Margin

Solator supports both **Cross Margin** (shared collateral across all 102 TradFi perpetuals) and **Isolated Margin** (ring-fenced collateral per position), enforced deterministically on-chain.

## Margin Definitions

For a position of size $q$ at Mark Price $P_{\text{mark}}$:

- **Position Notional**:
  $$N = |q| \times P_{\text{mark}}$$
- **Initial Margin Requirement (IMR)**:
  $$\text{IM} = N \times \frac{\text{IMR}_{\text{bps}}}{10{,}000}$$
  *(e.g. `5.0%` at `20×` max leverage; `10.0%` at `10×`)*
- **Maintenance Margin Requirement (MMR)**:
  $$\text{MM} = N \times \frac{\text{MMR}_{\text{bps}}}{10{,}000}$$
  *(typically `0.5 × IMR`, e.g. `2.5%` at `20×`)*
- **Oracle Confidence Buffer**: Wide external oracle dispersion dynamically adds a bounded safety margin buffer to IMR/MMR rather than deducting from user equity.

## Account Equity & Solvency Invariant

- **Mark Equity (Trading & Liquidations)**:
  $$\text{Equity} = \text{Cash} + \sum_i \text{uPnL}_i(P_{\text{mark}})$$
- **Withdrawable Equity**:
  $$\text{Equity}_{\text{withdraw}} = \text{Cash} + \sum_i \min\big(0,\; \text{uPnL}_i(P_{\text{mark}})\big)$$
  - Positive unrealized profits cannot be withdrawn until realized by closing or reducing the position, while unrealized losses are counted in full.
  - This solvency invariant keeps the protocol vault fully collateralized even through sudden earnings surprises or Monday-open gaps.

## Cross vs. Isolated Mode

| Feature | Cross Margin (Default) | Isolated Margin |
|---|---|---|
| **Collateral Pool** | Entire free account cash backs all open positions | Dedicated margin assigned solely to one market |
| **Capital Efficiency** | Maximum — profitable legs offset drawdown on hedged legs (e.g. Long `NVDA` + Short `QQQ`) | Strictly bounded max loss per trade |
| **Margin Adjustment** | Automatic from account cash | Manual margin top-up or removal per position |
