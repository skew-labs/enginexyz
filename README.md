# enginexyz

Perpetual futures orderbook and oracle engine on Solana.

### Documentation

Architecture and instruction specs are available under [`docs/`](docs/):

- [Architecture](docs/ARCHITECTURE.md)
- [Fast Path (`Slab` & `FastBook`)](docs/FAST_PATH.md)
- [Order Rules](docs/ORDER_RULES.md)
- [Compute Unit Benchmarks](docs/cu_results.md)

### Licensing

Apache License 2.0, available in [`LICENSE`](LICENSE).

### Security

Invariants and audit scope are described in [`SECURITY.md`](SECURITY.md) and [`docs/SECURITY.md`](docs/SECURITY.md).

### Program Components

- `program/`: on-chain program (`pinocchio`, zero-copy state, Kani harnesses in `src/proofs.rs`)
- `perp-core/`: shared account layouts, offsets, and instruction discriminators (`spec.rs`)
- `program-tests/`: LiteSVM SBF integration and CU benchmark suites
- `guard/`: timelocked `m-of-n` upgrade authority multisig
- `aggregator/`: multi-venue oracle aggregator and Ed25519 pull-oracle signer
- `engine/`: pegged market maker (`hl_mirror_mm.py`, `multi_maker_mm.py`), C++20 reference engine, and venue session profiles
- `keeper/`: event-driven crank for liquidations, triggers, and `slab_settle`
- `txsend/`: QUIC TPU transaction fan-out proxy
- `sidecar/`: Yellowstone gRPC subscriber
- `watchdog/`: liveness supervisor
- `sdk/`: TypeScript and Python clients

### Building and Testing Locally

To build the on-chain program and host binaries, run:

```
./build.sh
```

To run the test suite, run:

```
./test.sh
```
