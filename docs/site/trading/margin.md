# Margin & Collateral

## Mainnet 7-Asset Multi-Collateral

Solana Mainnet perpetual markets support **7 collateral assets** with risk-weighted margin valuation:

| Asset | Margin Usage |
|---|---|
| `USDC` | Primary settlement & 100% weight collateral |
| `SOL`, `JitoSOL`, `hSOL` | Liquid staked & native SOL multi-collateral |
| `cbBTC`, `wETH`, `wHYPE` | Major bridged crypto multi-collateral |

Collateral weights, free margin, margin used, and total account equity are displayed live in the Order Entry collateral panel and the **Portfolio → Balances / Equity Tree**.

## Native Devnet Program Margin Floors

| Parameter | Program Floor |
|---|---|
| Initial Margin | `>= 10%` of notional (max `10x` floor; higher caps apply to select assets) |
| Maintenance Margin | `>= 5%` of notional |

### Why the 5% floor matters

On the native program, a single oracle price update may move by at most **5%** before the jump guard holds the update for confirmation (see [Prices](/docs/trading/prices)). Setting maintenance margin at `5%` ensures an account at maintenance remains solvent across the largest single-step accepted oracle move, and initial margin is twice maintenance.

## Cross vs. Isolated Margin

- **Cross Margin (default)**: All open positions in the same margin pool share available collateral and unrealized PnL.
- **Isolated Margin**: Allocates dedicated collateral to a single position; maximum loss is strictly capped to that isolated margin balance.
- **Percolator Vault Isolation**: Each third-party Percolator market maintains its own separate on-chain token vault.

## Withdrawals

Withdrawable collateral equals `Account Equity − max(Unrealized PnL, 0) − Initial Margin Required`. Withdrawals always require your primary wallet signature and can never be executed by a 1-Click Session Key.
