# Solator Exchange Rulebook

**Effective Date:** 6 December 2026  
**Live Interface:** `https://www.solator.xyz`  
**Native Devnet Program:** `7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ`

---

## 1. Market Catalog (103 TradFi Perpetual Markets)

Solator lists **103 Traditional Finance perpetual futures** spanning four asset classes across two execution venues:

| Category | Markets | Representative Symbols |
|---|---|---|
| **Stocks** | 78 | `NVDA`, `TSLA`, `AAPL`, `MSFT`, `GOOGL`, `AMZN`, `META`, `AMD`, `PLTR`, `COIN`, `MSTR`, `SMSN`, `HYUNDAI`, `SOFTBANK` |
| **Indices** | 12 | `SP500`, `QQQ`, `US30`, `US2K`, `KR200`, `JP225`, `XYZ100`, `TQQQ`, `ET100`, `MAG5`, `AI5`, `SEMI4` |
| **Commodities** | 9 | `GOLD`, `SILVER`, `CL`, `BRENTOIL`, `NATGAS`, `COPPER`, `PLATINUM`, `PALLADIUM`, `HO` |
| **FX** | 4 | `EUR`, `JPY`, `GBP`, `DXI` |

### Execution Venues
- **Solana Mainnet Venue (65 markets):** Live Mainnet orderbooks settled in real `USDC` and 7-asset multi-collateral (`USDC`, `SOL`, `cbBTC`, `JitoSOL`, `hSOL`, `wETH`, `wHYPE`).
- **Solana Devnet Venue (38 markets):** Solator's native Pinocchio on-chain CLOB (`7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ`), backed by test USDC (zero monetary value) and priced by Solator's Rust 10-venue Liquidity-Weighted Composite Oracle.

---

## 2. Fee Schedule

Fee tiers are evaluated on **rolling 14-day notional volume (UTC)** and are inspectable live at `/portfolio` (**View Volume** / **View Fee Schedule**).

### Mainnet Perpetuals

| Tier | Rolling 14D Volume | Taker Fee | Maker Fee |
|---|---|---|---|
| **Tier 0** | `>= $0` | `0.035%` | `0.005%` |
| **Tier 1** | `>= $5M` | `0.030%` | `0.002%` |
| **Tier 2** | `>= $25M` | `0.025%` | `0.000%` |
| **Tier 3** | `>= $100M` | `0.022%` | `-0.001%` (rebate) |
| **Tier 4** | `>= $500M` | `0.019%` | `-0.002%` (rebate) |
| **Tier 5** | `>= $2B` | `0.016%` | `-0.003%` (rebate) |

### Devnet TradFi Perpetuals

| Fee Type | Rate |
|---|---|
| Taker (Tier 0 → Tier 5) | `0.050%` → `0.025%` |
| Maker (resting limit) | `0.000%` |
| Designated Market-Maker Tier | `-0.020%` rebate |
| Liquidation Fee | `0.25%` liquidator + `0.25%` market insurance |

---

## 3. Margin, Collateral & Withdrawals

- **Mainnet 7-Asset Multi-Collateral:** `USDC`, `SOL`, `JitoSOL`, `hSOL`, `cbBTC`, `wETH`, `wHYPE` with risk-weighted margin valuation.
- **Native Devnet Program Floors:** Initial margin floor **`>= 10%`** (`<= 10×` baseline floor), maintenance margin floor **`>= 5%`**, aligned to the `5%` single-post oracle jump guard.
- **Cross & Isolated Modes:** Cross margin pools account equity across open positions; isolated margin caps maximum loss to the position's assigned margin.
- **Withdrawable Margin:** `Account Equity − max(Unrealized PnL, 0) − Initial Margin Required`. Withdrawals always require primary wallet signing and can never be executed by a delegated 1-Click Session Key.

---

## 4. Funding & Off-Hours Rules

```text
premium  = (max(impact_bid - index, 0) - max(index - impact_ask, 0)) / index
8h_rate  = avg_premium + clamp(0.01% - avg_premium, -0.05%, +0.05%)
1h_rate  = clamp(8h_rate / 8, -0.50%, +0.50%)
```

- **Hourly settlement:** Accrued continuously via cumulative funding index; settled on position update or keeper crank.
- **TradFi Off-Hours `0.5×` Funding Damping:** During overnight and weekend traditional exchange closures, funding accrual is damped by `0.5×` to prevent thin off-hours orderbook skew from distorting carry costs.
- **Extended & Weekend Oracle Bounds:** Mark and book discovery are clamped within **`±5.0%`** of the last primary-session reference anchor during closed cash-market sessions.

---

## 5. Liquidations & Auto-Deleveraging (ADL)

1. **Pre-liquidation cancel:** Resting orders in the distressed market are cancelled first to free margin.
2. **Partial book liquidation:** Closes `25%` per step against the order book within a `5%` mark band, widening to `10%` and `20%` if insufficient depth exists (doubling penalty per wider tier).
3. **Liquidator takeover:** Any solvent account sharing the vault may absorb the distressed position near mark.
4. **Insurance & ADL:** Bad debt draws from the market's insurance fund first; any remaining shortfall is socialized via ranked Auto-Deleveraging against opposing profitable positions at mark price.

---

## 6. Risk Controls, Terms & Privacy

- **Non-Custodial Isolation:** Private keys, Instant Devnet keys, and 1-Click Session Keys stay exclusively in client wallets or browser `localStorage`.
- **Prohibited Conduct:** Wash trading, spoofing, oracle manipulation, faucet/RPC limit bypasses, and access from sanctioned jurisdictions are strictly prohibited.
- Full web legal texts are maintained in [`docs/site/legal/terms.md`](site/legal/terms.md), [`docs/site/legal/privacy.md`](site/legal/privacy.md), and [`docs/site/risks.md`](site/risks.md).
