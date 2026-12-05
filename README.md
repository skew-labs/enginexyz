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
- **24/7 TradFi oracle & quoting**: during primary-exchange closures (NYSE/NASDAQ, CME Globex, KRX, TSE, TWSE, FX), index and equity prices transition cleanly from external feeds to multi-component factor composites gated by continuous-time EMA smoothing and `±1/maxLev` discovery bounds.
- **Self-healing liveness (`watchdog/`)**: monitors data freshness (`tradfi_composite`, `chain_age_s`, `unpriced == 0`, quote-ladder age, local HTTP/TCP health) rather than process PID alone, auto-recovering silent stalls within 30s without flapping.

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
