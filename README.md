# enginexyz (Solator)

Perpetual futures orderbook, multi-venue TradFi oracle engine, and exchange rulebooks for **Solator** (`https://www.solator.xyz`) on Solana.

### Documentation & Exchange Rulebooks

Architecture, execution rules, oracle specifications, and live site documentation are maintained under [`docs/`](docs/):

- **[Exchange Rulebook (규정집)](docs/EXCHANGE_RULES.md)** — 102 TradFi markets (`65 Mainnet` + `37 Devnet`), Tier 0–5 fee schedule, 7-asset multi-collateral & margin floors, liquidations/ADL, funding, and legal summaries
- **[Architecture](docs/ARCHITECTURE.md)** — Pinocchio zero-copy program design, account layouts, and safety invariants
- **[Fast Path (`Slab` & `FastBook`)](docs/FAST_PATH.md)** — Pegged maker slabs and atomic hybrid matching
- **[Order Rules](docs/ORDER_RULES.md)** — Matching priority, flags (`POST_ONLY`, `REDUCE_ONLY`, `IOC`, `FOK`, `ALO_SLIDE`, `IF_CANCELLED`), triggers, TWAP, and off-hours funding damping
- **[Charts & 10-Venue Composite Oracle](docs/CHARTS_AND_ORACLE.md)** — Separated `Last / Mark / Index` chart engine, Rust 10-venue Liquidity-Weighted Composite Oracle, Ed25519 Pull-Oracle (`IX 98`), Jan 2026+ OHLCV backfill, and continuous parity healer
- **[Portfolio & Terminal Specification](docs/PORTFOLIO_AND_UI.md)** — Institutional 3-column bento Portfolio dashboard, Order Entry BBO presets, exact-fit Order Book, and top ticker visibility controls
- **[Web Docs & Legal Mirror](docs/site/index.md)** — Canonical source for `/docs`, `/terms`, `/privacy`, `/changelog`, and `/support`
- **[Compute Unit Benchmarks](docs/cu_results.md)** — LiteSVM SBF instruction CU measurements

### Licensing

Apache License 2.0, available in [`LICENSE`](LICENSE).

### Security

Invariants, Kani formal verification harnesses, and audit scope are described in [`SECURITY.md`](SECURITY.md) and [`docs/SECURITY.md`](docs/SECURITY.md).

### Program Components

- `program/`: on-chain program (`pinocchio`, zero-copy state, Kani harnesses in `src/proofs.rs`)
- `perp-core/`: shared account layouts, offsets, and instruction discriminators (`spec.rs`)
- `program-tests/`: LiteSVM SBF integration and CU benchmark suites
- `guard/`: timelocked `m-of-n` upgrade authority multisig
- `aggregator/`: multi-venue TradFi oracle aggregator and zero-Pyth Ed25519 pull-oracle signer (`IX 98`)
- `engine/`: pegged market maker (`hl_mirror_mm.py`, `multi_maker_mm.py`), C++20 reference engine, and venue session profiles
- `keeper/`: event-driven crank for liquidations, triggers, and `slab_settle`
- `txsend/`: QUIC TPU transaction fan-out proxy
- `sidecar/`: Yellowstone gRPC subscriber
- `watchdog/`: liveness supervisor
- `sdk/`: TypeScript and Python clients

### Building and Testing Locally

To build the on-chain program and host binaries:

```bash
./build.sh
```

To run the LiteSVM and unit test suite:

```bash
./test.sh
```
