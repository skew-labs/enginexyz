> Made for Financial House on Solana.

# Solator (`enginexyz`)

Non-custodial perpetual futures engine and execution infrastructure on Solana for 24/7 traditional-asset markets across **108 live markets** (65 Mainnet + 43 Devnet: equities, Pre-IPO, indices, commodities, and FX).

The repository is intentionally focused on **protocol and systems code** (no frontend UI or proprietary MM strategy bloat): the `#![no_std]` Pinocchio Solana program, Agave LiteSVM invariant and CU test suites, the Mainnet non-custodial transaction builder and SWQoS/Jito relay, and Rust exchange/keeper/RPC services.

## Architecture & Layout

| Path | Description |
|---|---|
| `program/` | On-chain Solana perpetuals program (`perp-program`): margin, funding, `FastBook` pegged quote path, `GridBook` zero-copy CLOB (`IX 99..106`, worst-price eviction), 64-slot `TriggerBook` (`IX 107..110`), 128-market `OracleHub` (`IX 111..113, 115`), dynamic `UserPosExt` (`IX 114`, up to 64 unified cross-margin positions), permissionless `IX_GRID_LIQUIDATE` (`IX 116`), `PegBook` zero-cancel oracle-anchored hybrid CLOB (`IX 117..119`), multi-asset RWA/equity collateral engine (`IX 120..126`: Token-2022 `ScaledUiAmount`/`Pausable`, delta-neutral short offset, `Pausable`-immune book-entry `IX_COLLAT_CONVERT`), and 64-position `IX_ADL_RANK` / `IX_ADL`. |
| `perp-core/` | Shared wire spec, instruction discriminators, account layouts, and fixed-point constants. |
| `program-tests/` | Agave LiteSVM integration tests, solvency/liquidation/ADL invariant suites, and CU benchmarks (`tests/grid_book.rs`, `tests/peg_book.rs`, `tests/rwa_collat.rs`, `tests/unified_account.rs`, `tests/ottersec_wave3.rs`). |
| `mainnet/` | Pure TypeScript Mainnet non-custodial transaction builder (`feePayer === userWallet`, swap-off delegated 1-click sessions), RPC failover pool, and dual-region Helius SWQoS + Jito + multi-RPC parallel relay. |
| `services/solator-api/` | Rust API gateway, zero-copy `GridBook` / `User` account decoders, real-time Devnet WebSocket `programSubscribe` mirror with automatic polling fallback, 10-venue TradFi composite oracle aggregator, and Mainnet orderbook sync. |
| `services/solator-keeper/` | Event-driven 8-worker Rust keeper binary (`v2.1`): real-time 4-sub Solana WebSocket `StateMirror` with reverse market indices, exact funding/resting-order/oracle-band margin math, atomic `[IX_HUB_UPSERT_BATCH, IX_GRID_LIQUIDATE]` 1-TX bundling, MTU-packed multi-IX `IX_GRID_CLAIM` (up to 6/TX) & `IX_TRIG_BOOK_EXEC` (up to 4/TX with solo fallback), dynamic priority fees, parallel SWQoS/Jito fan-out, and confirmation tracker with automatic `UseAdl`/`NoFill` -> `IX_ADL` escalation. |
| `services/solator-rpc-proxy/` | Multi-lane Solana RPC proxy with per-EIP rate pacing, singleflight read deduplication, and RAII cancellation guards. |
| `txsend/` | Direct QUIC TPU transaction sender. |
| `guard/`, `sidecar/` | Upgrade-authority timelock guard and local QUIC TPU relay (`tpu_relay`). |
| `sdk/` | TypeScript and Python client SDKs. |
| `docs/` | Architecture, security invariants, fast path, order rules, liquidations, compute benchmarks, and exchange docs (`docs/solator/`). |

## Deployment (Solana Devnet)

- Program ID: `GzQXmUPcMQpRPvWs5XzVP72bfD5Hm9jnM9ZWNs49MPJz`
- Collateral mint (Devnet USDC): `2LM7NvaGvw8fGzAdwBETf3RrodyfTVck4Wk2UgZF2g7R`
- On-chain `GridBook` layout: `68,736` bytes per market (`1,024`-tick modulo ring, 2-tier bitmap, `512`-order pool with worst-price eviction, `8` reserved MM slots of `16` levels each) across 43 Devnet markets.
- Live `PegBook` (Zero-Cancel Hybrid CLOB): `1,168` bytes per market across 43/43 Devnet markets (`SOLPEG01` Ed25519 signer `HhKsGqyftSwmJ1Lwvwo2D4tRBvVczVZZxRLF7jDB8aRa`, 4-tier parametric MM curves with intra-slot Avellaneda-Stoikov skew and volatility widening).
- Live `OracleHub`: `HndbsT4f98XrDx2F88qSQkUhuHt3VJpVRgoKfhNhHV5w` (`8,248` bytes, 43/43 Devnet markets indexed in 1 read-only account).
- Live Multi-Asset RWA `CollateralRegistry`: `8VH2YJR6dGaEpwqs2UE6wazn4RmqWFCqFtsytG6vB8kX` (`976` bytes; Token-2022 `SPYx` `GR93jBzpTBtUXQeQeH1FtpvuQczafnasjkuNwD7nYcFj` with `ScaledUiAmount=1.007474x`, `GLDx` `AjLGQwi1aEUhaWMeABxPKrVioXAZJUhm8oisjRsUvLNj`).

## Build & Test

```bash
./build.sh
./test.sh

# Unified 64-position margin, TriggerBook, IX_GRID_LIQUIDATE (116) & ADL LiteSVM suite
(cd program-tests && cargo test --test unified_account -- --nocapture)

# GridBook, PegBook & Multi-Asset RWA Collateral LiteSVM suites
(cd program-tests && cargo test --test grid_book --test peg_book --test rwa_collat -- --nocapture)

# Rust services
(cd services/solator-api && cargo test)
(cd services/solator-keeper && cargo test)
```

## Documentation

Start with [`docs/ARCHITECTURE.md`](docs/ARCHITECTURE.md) for the account model and write-lock layout, [`docs/SECURITY.md`](docs/SECURITY.md) for on-chain invariants, [`docs/FAST_PATH.md`](docs/FAST_PATH.md) for the pegged quote path, [`docs/solator/trading/liquidations.md`](docs/solator/trading/liquidations.md) for the three-stage liquidation waterfall, and [`mainnet/README.md`](mainnet/README.md) for the Mainnet non-custodial execution stack.
