# Fees

Solator applies transparent, volume-based fee tiers calculated on your **rolling 14-day notional volume** (UTC). Your current tier and daily volume breakdown are always available in **Portfolio → View Volume / View Fee Schedule**.

## Mainnet Perpetuals Fee Schedule

| Tier | Rolling 14D Volume | Taker Fee | Maker Fee |
|---|---|---|---|
| **Tier 0** | `>= $0` | `0.035%` | `0.005%` |
| **Tier 1** | `>= $5M` | `0.030%` | `0.002%` |
| **Tier 2** | `>= $25M` | `0.025%` | `0.000%` |
| **Tier 3** | `>= $100M` | `0.022%` | `-0.001%` (rebate) |
| **Tier 4** | `>= $500M` | `0.019%` | `-0.002%` (rebate) |
| **Tier 5** | `>= $2B` | `0.016%` | `-0.003%` (rebate) |

## Devnet TradFi Perpetuals Fee Schedule

| Fee Type | Rate |
|---|---|
| Taker (Tier 0 → Tier 5) | `0.050%` down to `0.025%` of notional |
| Maker (resting limit) | `0.000%` |
| Designated Market-Maker Rebate | `-0.020%` (program-level MM tier) |
| Liquidation Penalty | `0.25%` to liquidator + `0.25%` to market insurance |

## Fee routing & network cost

- **Native program fees** remain inside each market's vault and insurance accounting. In permissionless Percolator markets, the creator may claim net fees split **50% creator / 50% insurance bond** (see [Bond and fees](/docs/percolator/bond-and-fees)).
- **Solana network fees**: Every on-chain order pays standard Solana base and optional priority fees (`Standard / Fast / Turbo` selectable in Settings). Solator adds no markup on network gas.
