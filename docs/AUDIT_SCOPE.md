> Made for Financial House on Solana.

# On-chain audit scope (program 3o6baeYk…, devnet) — analysis + reduction plan

> Historical: written 2026-11-02 against an earlier, much smaller program. Current module sizes and the evidence for
> each claim are in `docs/ARCHITECTURE.md`.

Status 2026-11-02 KST: **analysis only; no program change made yet.** Every reduction below needs a program upgrade and
test rewrites, so it is planned here and not yet executed.

## Size today
| File | LOC |
|---|---|
| program/src/lib.rs | 1,599 |
| program/src/state.rs | 146 |
| **total** | **1,745** (30 `unsafe` sites, all in lib.rs; ~66 `as` casts) |

## Instructions (function LOC, from lib.rs)
| IX | Handler | LOC | Moves funds | Critical | Notes / proposal |
|---|---|---:|---|---|---|
| 13 deposit | deposit | 18 | **yes** (SPL CPI in) | yes | keep |
| 14 withdraw | withdraw (+claim, health) | 24+22+14 | **yes** (PDA-signed out) | yes | keep |
| 1/2/3 place/cancel/batch | batch, take, insert, best, fok_avail, scan_book, cancel*, consume | 116+73+26+25+26+57+43+12 | margin | yes | keep; drop unused order kinds if product drops them (peg/spline/FOK) |
| 4 update_oracle | update_oracle, read_pyth, mark_from | 98+19+12 | no (prices) | **yes** | **remove Pyth-receiver branch** (only paused legacy markets use it); drop oracle2 fallback/breaker if single own feed kept |
| 40/41 agg_init/agg_post | agg_* | 12+18 | no | **yes** (price authority) | keep; consider threshold of keepers |
| 5 liquidate / 34 liquidate_book | liquidate, liquidate_book | 64+66 | margin/insurance | yes | merge into one path (book-only) |
| 6 backstop (ADL) + 25/26 rank | adl, adl_score, adl_rank, init_rank | 83+11+24+11 | margin | yes | keep ADL or replace with insurance-only + caps |
| 20/21 triggers / TWAP | set_trigger, exec_trigger | 18+57 | margin | medium | **move TWAP/TP-SL off-chain** (keeper/session key) → −75 LOC |
| 30/31 isolated | set_isolated, iso_transfer | 16+17 | margin | medium | drop if cross-only product |
| 27/32 pools | init_pool, pool_propose | 15+… | collateral routing | yes | drop if per-market vaults stay (current devnet uses no pool) |
| 15 settle / 16 aggregate / 24 crank_claim | settle_funding_all, aggregate, crank_claim | 14+24+13 | no | low | keep (permissionless) |
| 22 admin / 28-29 timelock / 33 multisig | admin, admin_propose, admin_execute, init_multisig, auth | 13+19+23+12+10 | config | **yes** | keep minimal set; pause + caps immediate, rest timelocked |
| 23 set_tier | set_tier | 11 | fees | low | could become config-only |
| 42 set_delegate | set_delegate (+batch check) | 11 | no (place/cancel only) | yes | keep |
| 10/11/12 init | init_market, init_shard, init_user | 45+14+… | no | medium | keep |

## Proposed reduction steps (each: change → full test suite → devnet upgrade)
1. **Remove Pyth reader** (`PYTH_RECEIVER`, discriminator check, receiver branch in `read_pyth`; rename to `read_oracle`). Rewrite
   the 38 audit + 2 CU tests to create our own-feed oracle accounts (IX 40/41) instead of synthetic Pyth accounts.
   Effect: the 7 paused legacy markets would fail `update_oracle` permanently (already paused; acceptable).
2. **Drop oracle2 fallback + divergence breaker** if we commit to one own-feed per market (≈40 LOC, 2 admin ops).
3. **Move triggers/TWAP off-chain** (session-key keeper places reduce-only orders) — removes IX 20/21 (~75 LOC + state).
4. **Remove pools (IX 27/32) and isolated (IX 30/31)** if product is per-market cross margin — fewer collateral paths to audit.
5. **Merge liquidate + liquidate_book** into a single book-liquidation path.
6. **Arithmetic:** replace remaining `as` casts on prices/qty with checked conversions; keep `unsafe` only in the zero-copy loader.
7. **Upgrade authority:** after the reductions, move upgrade authority to the admin multisig with a timelock, or freeze.
8. **Off-chain (not audited):** MM vault share accounting stays off-chain until a minimal on-chain share ledger is designed
   (deposit→mint shares at NAV, withdraw queue with lockup, performance-fee high-water mark) — that would ADD audit scope.

Estimated after steps 1–5: ~1,300–1,350 LOC in lib.rs (−15–20%), 5 fewer instructions; exact numbers to be filled in after
the changes and test runs.
