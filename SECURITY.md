# Security

Program invariants enforced in `program/` and verified in `program-tests/` and `program/src/proofs.rs`:

- **Conservation**: vault token custody balance is always `>=` the sum of user collateral, insurance fund, and unsettled maker PnL.
- **Layout conformance**: compile-time `offset_of!` checks in `program/src/lib.rs` pin struct offsets against `perp-core/src/spec.rs`.
- **Maker loss bound**: fast-path fills are bounded by `locked_margin / IMR` between `slab_settle` cranks.
- **Oracle bounds**: quorum median checks, confidence intervals, staleness checks, and off-hours discovery clamping.
- **Upgrade governance**: `guard/` enforces an `m-of-n` timelocked multisig over program upgrade authority.

See [`docs/SECURITY.md`](docs/SECURITY.md) and [`docs/AUDIT_SCOPE.md`](docs/AUDIT_SCOPE.md).
