> Made for Financial House on Solana.

# On-Chain Program Reference

Solator's native Solana perpetuals engine runs fully on-chain with deterministic fixed-point risk checks, self-custodied user margin accounts, and Price-Time Priority (FIFO) order matching.

## Deployment Addresses (Solana Devnet v3)

| Field | Address |
|---|---|
| **Program ID** | `GzQXmUPcMQpRPvWs5XzVP72bfD5Hm9jnM9ZWNs49MPJz` |
| **Collateral Mint (Devnet USDC)** | `2LM7NvaGvw8fGzAdwBETf3RrodyfTVck4Wk2UgZF2g7R` |
| **Live On-Chain Markets** | All 37 Devnet TradFi perpetuals (discoverable via `GET /api/markets`) |

## Discovering Market & Order Book Accounts

Every active market's on-chain `market` and `gridBook` public keys are published dynamically via the Markets API:

```bash
curl -s https://www.solator.xyz/api/markets \
  | jq '.markets[] | select(.gridBook != null) | {symbol, market, gridBook}'
```

You can also inspect any market's **Program ID**, **Market Account**, and **Order Book Account** directly inside the trading terminal under the **Details** tab.

## Core On-Chain Capabilities

- **Self-Custodied Margin Accounts**: User collateral, open positions, realized PnL, and funding accruals live on-chain under the user's signer authority.
- **Deterministic CLOB Matching**: Supports aggressive Market / IOC / FOK execution, resting Limit / Post-Only orders, in-place priority-preserving size reductions, and atomic cancellations.
- **Atomic Risk & Liquidation Engine**: Initial margin, maintenance margin, funding settlement, partial order-book liquidations, insurance fund backstop, and ADL ranking are all enforced deterministically on-chain.
- **Verification**: All transactions and account states can be independently verified on Solana Explorer (`devnet`) using the Program ID and market account addresses above.
