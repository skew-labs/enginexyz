> Made for Financial House on Solana.

# Security

Program invariants enforced in `program/` and verified in `program-tests/` and `program/src/proofs.rs`:

- **Conservation**: vault token custody balance is always `>=` the sum of user collateral, insurance fund, and unsettled maker PnL.
- **Layout conformance**: compile-time `offset_of!` checks in `program/src/lib.rs` pin struct offsets against `perp-core/src/spec.rs`.
- **Maker loss bound**: fast-path fills are bounded by `locked_margin / IMR` between `slab_settle` cranks.
- **Oracle bounds**: quorum median checks, confidence intervals, staleness checks, and off-hours discovery clamping.
- **Upgrade governance**: `guard/` enforces an `m-of-n` timelocked multisig over program upgrade authority.
- **Unified v3/v3.2 `GridBook`, `OracleHub` & `TriggerBook` hardening** (`program-tests/tests/ottersec_wave3.rs`):
  - `sg()` / `auth()` program-owned signer rejection across all v3/v3.2 entrypoints; `OracleHub` strictly requires `hub.authority == m.admin`, `MIN_IMR_BPS`/`MIN_MMR_BPS` bounds, and a 150-slot freshness window.
  - Legacy 16-position entrypoints fail closed when `UserPosExt` (`16..63`) holds active positions; `user_expand_pos` refuses to initialize an empty `shard_mask` while legacy shard orders exist.
  - `POS_GRID_ACTIVE` + `verify_grid_withdraw` reserve resting `GridBook` order IMR and block unsettled-fill withdrawals; `reduce_only` blocks solvent bad-debt dumps; `trig_book_exec` caps market trigger slippage to ±5%; `grid_close` verifies empty state and truncates via `resize(0)`.
  - `pull_oracle` enforces `PAUSED_BREAKER`, `oracle2` non-bypass, single-source jump protection, and quorum/`session_auth` session gating.
- **Mainnet Execution & Off-Chain Service Hardening**:
  - `mainnet/mainnetTxVerify.ts` verifies program allowlists, ALT keys, fee payers, SPL authority-mutation blocks, and SOL outflow caps before any silent signing or SWQoS relay (`mainnet/phoenixClient.ts`, `mainnet/phoenixSender.ts`).
  - `services/solator-api`, `services/solator-rpc-proxy`, and `services/solator-keeper` enforce header-only constant-time auth, RPC method allowlists, bounded WS/channel/cache/cooldown limits, oracle jump/staleness guards, and exact binary layout offsets.

See [`docs/SECURITY.md`](docs/SECURITY.md) and [`docs/AUDIT_SCOPE.md`](docs/AUDIT_SCOPE.md).
