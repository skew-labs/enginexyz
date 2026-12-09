> Made for Financial House on Solana.

# Continuous Funding Rate

Perpetual contracts have no expiration date. Solator uses a **continuous hourly-accrued funding mechanism** to keep perpetual prices anchored to the underlying Index Price.

## Funding Rate Formula

At each funding interval, the **Premium Index** measures the order-book impact price relative to the Index Price:

$$\text{Premium} = \frac{\max(0,\; \text{ImpactBid} - P_{\text{index}}) - \max(0,\; P_{\text{index}} - \text{ImpactAsk})}{P_{\text{index}}}$$

The 8-hour funding rate $F_{8h}$ combines the time-weighted average premium ($\text{TWAP}(\text{Premium})$) with a baseline interest rate component ($I = 0.01\%$ per 8h):

$$F_{8h} = \text{TWAP}(\text{Premium}) + \operatorname{clamp}\big(I - \text{TWAP}(\text{Premium}),\; -0.05\%,\; +0.05\%\big)$$

## Accrual & Off-Hours Damping

- **Direction**: When $F > 0$ (perpetual trades above index), **Longs pay Shorts**. When $F < 0$ (perpetual trades below index), **Shorts pay Longs**.
- **Continuous Settlement**: Funding accrues continuously into a per-market global funding index and settles automatically into each account's collateral balance whenever a position is modified or settled.
- **Off-Hours & Weekend Damping**: During external market closures, funding rates are damped (`0.5×`) and clamped to prevent punitive carry costs while primary cash markets are closed.
- **No Protocol Cut**: 100% of funding payments transfer peer-to-peer between longs and shorts.
