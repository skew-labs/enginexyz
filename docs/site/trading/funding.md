# Funding

Funding anchors perpetual contract prices to their underlying spot Index. When funding is positive, longs pay shorts; when negative, shorts pay longs. Funding accrues continuously and settles every hour.

## Hourly rate formula

```
premium  = (max(impact_bid - index, 0) - max(index - impact_ask, 0)) / index
8h_rate  = avg_premium + clamp(0.01% - avg_premium, -0.05%, +0.05%)
1h_rate  = clamp(8h_rate / 8, -0.50%, +0.50%)
```

- **Impact prices** measure the volume-weighted fill price for a standardized impact notional on the live order book.
- **Interest rate component**: `0.01%` per 8 hours (`0.00125%` per hour).
- **Hard clamp**: Funding never exceeds `±0.50%` per hour.

## TradFi Off-Hours Funding Damping (`0.5×`)

When an underlying TradFi exchange is closed (overnight or weekend session), the native engine applies **0.5× off-hours funding damping** (`funding_scale = 0.5`). This prevents temporary weekend book imbalances from imposing excessive carry costs before the primary cash equity or commodity market reopens.

## Continuous settlement

Markets maintain a cumulative funding index. Your position settles against the exact elapsed index delta whenever your position changes or is cranked, and every settlement appears in **Portfolio → Funding History**.
