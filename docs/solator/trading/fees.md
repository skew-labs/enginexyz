> Made for Financial House on Solana.

# Fees & Volume Tiers

Solator uses a transparent, volume-tiered maker/taker fee schedule evaluated over a rolling **14-day notional volume** window.

## Fee Schedule (Tier 0 – Tier 5)

| Tier | 14-Day Rolling Volume | Taker Fee | Maker Fee / Rebate |
|---|---|---:|---:|
| **Tier 0** | `< $5M` | `0.035%` (`3.5 bps`) | `0.005%` (`0.5 bps`) |
| **Tier 1** | `≥ $5M` | `0.030%` (`3.0 bps`) | `0.002%` (`0.2 bps`) |
| **Tier 2** | `≥ $25M` | `0.025%` (`2.5 bps`) | `0.000%` (`0.0 bps`) |
| **Tier 3** | `≥ $100M` | `0.020%` (`2.0 bps`) | `-0.002%` (`-0.2 bps` rebate) |
| **Tier 4** | `≥ $500M` | `0.018%` (`1.8 bps`) | `-0.004%` (`-0.4 bps` rebate) |
| **Tier 5 (DMM)** | `≥ $2B` / Designated MM | `0.015%` (`1.5 bps`) | `-0.005%` (`-0.5 bps` rebate) |

## Fee Mechanics

- **Real-Time Tracking**: View your rolling 14-day volume, current tier, and fee breakdown directly inside `/portfolio`.
- **Maker Rebates**: Qualified maker rebates are credited automatically on fill settlement and strictly bounded below taker fees so protocol fee accounting remains non-negative.
- **No Deposit / Withdrawal Fees**: Solator charges zero protocol fees on USDC deposits or withdrawals (standard Solana network transaction fees apply).
