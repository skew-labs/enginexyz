# enginexyz

`enginexyz` is a fully on-chain perpetual futures orderbook, multi-venue TradFi/crypto oracle aggregator, and ultra-low-latency execution engine on Solana.

The on-chain program is written in `no_std` Rust on [`pinocchio`](https://github.com/anza-xyz/pinocchio) with zero-copy account layouts shared across the program, C++ maker, and SDKs. Makers quote into per-maker `Slab` accounts while takers match against a per-market `FastBook`, separating quote and fill write locks so quoting never contends with taker execution.

### Compute Units (Agave SBF / LiteSVM)

| Instruction | CU | Notes |
|---|---:|---|
| `take_fast` (1 fill, 1 maker) | 2,235 | IOC against maker `Slab` + `FastBook` |
| `take_fast` (1 fill, 8 makers) | 3,882 | Best-price sweep across 8 competing makers |
| `take_fast_batch` (10 takers) | 2,056 / taker | Single relayer tx via session delegates |
| `slab_quote` (95 ladder items) | 3,018 | Pegged (`LADDER_PEG`) multi-market quote write |
| `place` (1 post-only resting) | 1,887 | Sharded resting orderbook (`GTC`/`ALO`/`PEG`/`SPLINE`) |
| `batch place` (10 levels) | 9,373 | 5 bid + 5 ask resting levels |
| `update_oracle` | 1,245 | Quorum check, mark EMA, lazy funding accrual |
| `pull_oracle` (1-of-1 Ed25519) | 1,623 | User/bot-paid pull, zero Pyth, zero `AGG` write lock |
| `pull_oracle` (2-of-3 `OracleSet`) | 2,843 | Decentralized quorum median, zero oracle write locks |
| `Ed25519 + pull_oracle + place` | 3,438 | Atomic trader-paid oracle pull + resting order |
| `Ed25519 + pull_oracle + IOC fill` | 4,608 | Atomic trader-paid oracle pull + taker fill |
| `liquidate` | 7,115 | Cancel resting orders + partial chunk close |
| `crank_claim` | 228 | Permissionless maker settlement |

Full instruction profiles: [`docs/cu_results.md`](docs/cu_results.md) and [`docs/cu_order_types.md`](docs/cu_order_types.md).

### Repository Layout

| Path | Description |
|---|---|
| `program/` | On-chain perp program (`perp-program`, `pinocchio` 0.12, zero-copy, Kani proofs in `src/proofs.rs`, fuzz targets in `fuzz/`). |
| `perp-core/` | `spec.rs` — single source of truth for account sizes, field offsets, discriminators, and protocol constants. |
| `program-tests/` | LiteSVM Agave SBF integration, CU profiling, audit regression, and exploit PoC suites. |
| `guard/` | `m-of-n` timelocked multisig program for upgrade authority governance. |
| `txsend/` | Local JSON-RPC proxy that fans `sendTransaction` straight to upcoming slot leaders over QUIC TPU with health-routed RPC fallback. |
| `sidecar/` | Yellowstone gRPC subscriber and TPU latency instrumentation. |
| `watchdog/` | Zero-dependency Rust self-healing liveness supervisor (2-strike hysteresis, exponential cooldown, hourly circuit breaker). |
| `aggregator/` | Zero-Pyth multi-venue oracle aggregator (`keeper_fast.py`, `aggregate.py`, `cex.py`) with continuous-time EMA (`dt_eff = min(dt, tau/10)`) and discovery-bound clamping for closed TradFi sessions. |
| `engine/` | DST-aware global venue microstructure profiles (`tradfi_engine.py`), event-driven pegged market makers (`hl_mirror_mm.py`, `multi_maker_mm.py`), C++20 fast maker (`engine/cpp/`), and systemd liveness watchdog. |
| `keeper/` | Event-driven crank for liquidations, TP/SL/TWAP triggers, and `slab_settle`. |
| `sdk/` | Python and TypeScript instruction builders and zero-copy account decoders. |
| `docs/` | [`ARCHITECTURE.md`](docs/ARCHITECTURE.md), [`FAST_PATH.md`](docs/FAST_PATH.md), [`SECURITY.md`](docs/SECURITY.md), [`ORDER_RULES.md`](docs/ORDER_RULES.md), [`COST.md`](docs/COST.md). |

### Architecture Notes

- **Write-lock separation (`Slab` vs `FastBook`)**: makers write exclusively to their own `32,864 B` `Slab` (`2,048` slots, 8 levels/side); takers and settlement write to the `2,000 B` `FastBook`. Pegged ladders (`LADDER_PEG`) track oracle moves on-chain without rewriting levels; `slab_touch` (`IX 87`) refreshes TTL in a single heartbeat tx.
- **Zero-Pyth Pull-Oracle (`IX_PULL_ORACLE = 98`, ~0 SOL protocol spend)**: traders, liquidators, and settlement cranks prepend an `Ed25519SigVerify` instruction carrying signed 72-byte `etpull01` packets (`aggregator/pull_signer.py`) before `pull_oracle` + `take_fast` / `place` / `liquidate`. Supports both single-publisher `AGG` and decentralized `k-of-n` `OracleSet` quorums with zero write locks on oracle accounts and idempotent same-slot concurrent pulls.
- **TradFi-native on-chain risk & funding**: during primary-exchange closures (`PULL_FLAG_CLOSED` / `session == 1`), on-chain funding accrual automatically scales by `0.5x`, mark prices stay clamped inside `±bound_bps` discovery bounds with controlled re-anchoring, and opening-auction prints (`PULL_FLAG_AUCTION`) are guarded by a `150 bps` single-pull step breaker.
- **Self-healing liveness (`watchdog/`)**: monitors data freshness (`tradfi_composite`, `chain_age_s`, `unpriced == 0`, quote-ladder age, pull-signer `:8789`, local HTTP/TCP health) rather than process PID alone, auto-recovering silent stalls within 30s without flapping.

### Building and Testing

```sh
./build.sh
./test.sh
```

To verify formal fast-path invariants with Kani:

```sh
cd program && cargo kani --harness <harness_name>
```

### Licensing

Licensed under the Apache License, Version 2.0 ([`LICENSE`](LICENSE)).
