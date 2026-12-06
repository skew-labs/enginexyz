# The program

| | |
|---|---|
| Address | `7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ` (Solana Devnet) |
| Repository | [github.com/skew-labs/enginexyz](https://github.com/skew-labs/enginexyz) (Apache-2.0) |
| Framework | `pinocchio` (zero-copy `no_std` Rust, no Anchor overhead) |
| Formal Proofs | Kani bounded model-checking harnesses (`program/src/proofs.rs`) + LiteSVM SBF test suite |

## Core accounts

| Account | Bytes | Purpose |
|---|---|---|
| `Market` | 896 | Market parameters, oracle price, funding index, OI caps, timelocked pending proposals |
| `Insurance` | 56 | Per-market insurance reserve |
| `User` | 2,048 | Collateral balance, up to 16 positions, up to 4 conditional triggers; bound to one vault |
| `Shard` | 10,096 | Up to 64 resting limit orders for one side/price band + deferred fill queue |
| `FastBook` | 2,192 | Registered maker slabs quoting a market |
| `Slab` | 41,056 | Single market maker's multi-market quote table |
| `Feed` | 160 | Single oracle publisher price slot |
| `Rank` | 696 | Auto-deleveraging priority queue |
| `Pool` | 168 | Shared multi-market collateral vault |

Every instruction starts with a 1-byte little-endian opcode tag.

## Key instructions

| Tag | Name | Signer / Access |
|---|---|---|
| `1` | `place` | Account owner or delegated 1-Click session key |
| `2` | `cancel` | Account owner or delegated 1-Click session key |
| `4` | `update_oracle` | Permissionless |
| `6` | `backstop` | Permissionless ADL for insolvent accounts |
| `10` | `init_market` | Permissionless (isolated) or pool admin |
| `11` | `init_shard` | Market admin |
| `12` | `init_user` | Permissionless (self) |
| `13` | `deposit` | Account owner |
| `14` | `withdraw` | Account owner (never callable by session key) |
| `16` | `aggregate` | Permissionless multi-feed median update |
| `22` | `admin` | Market admin (pause & OI caps) |
| `24` | `crank_claim` | Permissionless deferred fill settlement |
| `26` | `init_rank` | Market admin |
| `28` / `29` | `admin_propose` / `admin_execute` | Timelocked parameter governance |
| `34` | `liquidate_book` | Permissionless partial book liquidation |
| `40` / `41` | `agg_init` / `agg_post` | Oracle publisher |
| `61` / `66` | `fast_init` / `take_fast` | FastBook init / taker execution against maker slabs |
| `70` | `liquidate_fast` | Permissionless liquidation against maker slabs |
| `89` | `agg_post_signed` | Permissionless signed oracle post |
| `90` / `91` | `ins_fund` / `fee_claim` | Insurance top-up / Percolator fee claim |
| `98` | `agg_post_ed25519` | Zero-Pyth Ed25519 Pull-Oracle verification |

## Discovering Percolator markets

Filter 896-byte program accounts where the 32-byte `pool` field at offset `576` is all zeros. The market ticker (`dex:TICKER/USD`) is stored as zero-padded ASCII at offset `168`.
