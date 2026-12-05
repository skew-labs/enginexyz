# Security

## Invariants

All on-chain state transitions enforce the following invariants inside `program/` and are pinned by the LiteSVM suites in `program-tests/` and Kani harnesses in `program/src/proofs.rs`:

- **Conservation**: vault custody balance is always `>=` the sum of all user collateral + insurance fund + unsettled maker PnL.
- **Zero-copy layout conformance**: compile-time `offset_of!` assertions in `program/src/lib.rs` pin every Rust struct offset against `perp-core/src/spec.rs` (shared with the C++ maker and SDK decoders).
- **Maker loss bound**: a maker on the fast path can fill at most `locked_margin / IMR` of notional between `slab_settle` cranks.
- **Oracle safety**: multi-publisher quorum (`OracleSet`) with confidence-interval bounds, staleness checks, circuit-breaker clamps, and continuous-time EMA discovery bounds during TradFi off-hours.
- **Upgrade governance**: `guard/` enforces an `m-of-n` timelocked multisig over program upgrade authority.

See [`docs/SECURITY.md`](docs/SECURITY.md) and [`docs/AUDIT_SCOPE.md`](docs/AUDIT_SCOPE.md) for the full threat model and test mapping.
