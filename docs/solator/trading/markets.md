> Made for Financial House on Solana.

# Markets — 102 TradFi Perpetuals

Solator lists **102 institutional TradFi perpetual contracts** across four asset classes, combining **65 Solana Mainnet** perpetuals and **37 Solana Devnet** perpetuals in one unified terminal.

## Asset Class Breakdown

| Asset Class | Count | Representative Tickers | Max Leverage |
|---|---:|---|---:|
| **Equities (Stocks)** | **77** | `NVDA`, `TSLA`, `AAPL`, `MSFT`, `AMZN`, `GOOGL`, `META`, `AMD`, `AVGO`, `PLTR`, `TSM`, `ASML`, `COIN`, `MSTR`, `SMSN`, `SKHX`, `HYUNDAI`, `SOFTBANK`, `BABA` | Up to `20×` |
| **Indices & Baskets** | **12** | `SP500`, `QQQ`, `US30`, `US2K`, `JP225`, `KR200`, `EWY`, `MAG5`, `AI5`, `SEMI4`, `ET100`, `TWI` | Up to `20×` |
| **Commodities** | **9** | `GOLD`, `SILVER`, `COPPER`, `PLATINUM`, `PALLADIUM`, `CL`, `BRENTOIL`, `NATGAS`, `METALS`, `COMMOD4` | Up to `20×` |
| **Foreign Exchange (FX)** | **4** | `EUR`, `GBP`, `JPY`, `DXI` | Up to `20×` |
| **Total** | **102** | **65 Mainnet + 37 Devnet** | `5× – 20×` |

## Contract Specifications

- **Contract Type**: Linear USDC-margined perpetual futures (no expiry date).
- **Quote Currency**: `USD` / `USDC` (Mainnet additionally accepts 7 multi-collateral assets: `USDC`, `SOL`, `cbBTC`, `JitoSOL`, `hSOL`, `wETH`, `wHYPE`).
- **Tick Size**: Asset-appropriate precision (`$0.01` for equities & indices, `$0.10` for Gold/Oil, `0.001` for JPY, `0.0001` for EUR/GBP).
- **Trading Hours**: **24 hours / 7 days**.
  - **Regular Session (External Open)**: Mark tracks the external multi-venue composite index plus bounded 150s EMA order-book basis.
  - **Extended & Weekend Session (Internal Pricing)**: When primary cash venues close, Solator enters internal price discovery bounded within **`±5.0%`** of the last regular-session closing reference.

## Corporate Actions & Listing Policy

- **Splits & Reverse Splits**: Position quantities and entry prices adjust proportionally so notional exposure and unrealized PnL remain invariant.
- **Dividends**: Cash dividends are absorbed through the continuous funding rate and external composite index adjustment.
- **Listing Policy**: Every listed ticker is vetted with verified multi-venue composite feeds and continuous market-making coverage; unverified third-party indices and permissionless user-created pools are excluded.
