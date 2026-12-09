> Made for Financial House on Solana.

| order-type instruction (LiteSVM, Agave 4.3 SBF runtime, perp_program.so) | CU |
|---|---|
| init_market | 2212 |
| init_rank (admin) | 324 |
| set_tier (admin: MM tier 1 = rebate) | 290 |
| discrete: place 10 orders (5 bid + 5 ask levels) | 9313 |
| discrete: replace by cid (cancel 10 + place 10) | 12549 |
| discrete: cancel 10 by cid | 4552 |
| spline: place 2 ladders (=10 levels) | 3081 |
| spline: replace by cid (cancel 2 + place 2 ladders) | 3610 |
| spline: cancel 2 ladders by cid | 1492 |
| taker IOC sweep 5 discrete levels (3 shards) | 6848 |
| taker IOC sweep 5 spline levels (1 shard) | 7020 |
| place oracle-peg ask (offset +15, min/max band) | 1818 |
| taker IOC vs peg (lazy reprice) | 3067 |
| ALO crossing (skipped, tx ok) | 1860 |
| ALO slide (re-priced to best ask - 1 tick) | 1754 |
| FOK unfilled in batch (skipped, rest of batch runs) | 3553 |
| FOK filled | 3296 |
| STP decrement (no fill, both reduced) | 2511 |
| STP cancel-newest (taker dropped) | 2322 |
| set_trigger SL (reduce-only) | 467 |
| exec SL trigger (keeper crank, IOC reduce-only) | 8147 |
| exec TWAP slice (1/3, sell 10) | 6143 |
| admin pause | 255 |
| paused: reduce-only allowed | 1393 |
| deposit under TVL cap (cap check + CPI) | 1543 |
| liquidate (cancel target resting orders + close) | 7115 |
| crank_claim (1 shard -> 1 maker) | 228 |
