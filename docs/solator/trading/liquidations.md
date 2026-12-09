> Made for Financial House on Solana.

# Liquidations, Insurance Fund & ADL

Liquidations on Solator are triggered strictly by **Mark Price** (never a single aberrant trade print) and execute deterministically on-chain across unified `0..64` position accounts (`UserPosExt`) evaluated in O(1) via `OracleHub`.

## Liquidation Trigger

An account (Cross) or position (Isolated) becomes liquidatable when:

$$\text{Equity}(P_{\text{mark}}) < \text{Maintenance Margin (MMR)}$$

Before health is judged, pending GridBook maker fills (both MM slots and general maker ledger entries) and accrued funding are materialized into the target account so unrealized PnL cannot be concealed.

## Three-Stage On-Chain Waterfall

### Stage 1 — Permissionless GridBook Liquidation (`IX_GRID_LIQUIDATE = 116`)
- **Pre-Match Cleanup:** Cancels all resting general limit orders owned by the underwater account on the target `GridBook` to prevent post-liquidation zombie fills.
- **Chunked Escalating Band Execution:** Reduces the position in bounded chunks (`liq_chunk` ∩ `liq_needed`) against the live `GridBook` across escalating mark-price bands (**5% → 10% → 20%**) with inline self-trade prevention (`ord.owner == target`). Each wider band doubles the liquidation penalty fee (`LIQ_FEE_BPS << step`), split deterministically between the keeper (`LIQ_KEEPER_SHARE_BPS`) and the Insurance Fund.
- **Ghost Trigger Cleanup:** When a position is reduced to flat (`base == 0`), any active `TriggerBook` TP/SL slots for that market are cleared atomically if passed in remaining accounts.

### Stage 2 — Direct Takeover & Insurance Fund Backstop (`IX_LIQUIDATE`)
- Permissionless liquidators—including accounts holding up to **64 unified positions** across `UserPosExt`—can directly absorb underwater exposure at $P_{\text{mark}}$ with single-`OracleHub` initial-margin verification.
- On full close with negative residual equity, the shortfall is absorbed directly by the **Insurance Fund**. If the deficit exceeds `insurance.balance`, execution returns `E::UseAdl`.

### Stage 3 — Auto-Deleveraging (`IX_ADL_RANK` + `IX_ADL`)
- Activated when no GridBook liquidity exists within the widest (`20%`) band (`POS_FLAG_ADL_ELIGIBLE` + `EVENTS_LIQ_NOFILL`) or when the Insurance Fund cannot cover a bankruptcy deficit.
- Opposite-side counterparties across `0..64` unified positions are ranked by:

$$\text{Score} = \frac{\text{Unrealized PnL}}{\text{Equity}} \times \frac{|\text{Notional}|}{\text{Equity}}$$

- The highest-ranked profitable leveraged counterparty is deleveraged at $P_{\text{mark}}$; any deficit beyond insurance is capped by the counterparty's realized gain and equity so a solvent counterparty can never be forced into bankruptcy.
