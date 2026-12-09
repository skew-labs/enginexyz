> Made for Financial House on Solana.

# Security model and invariants

This is the set of rules the program enforces after the November 2026 audit rounds. Anything here is a test in
`program-tests/tests/` (suites `poc_a`, `poc_b`, `poc_c`, `review`..`review5` are the attacks that were found and are now
refused). Comments in the source may lag behind; this file and the tests are authoritative. `ARCHITECTURE.md` is the map of the modules.

## Signers and authority

- A signature counts only from an account the program does not own (`sg`). Vaults, multisigs and users are program-owned,
  so a keypair kept for one of them is no authority: it cannot withdraw from vault sub-accounts or act as a multisig alone.
- Admin actions that change prices or risk go through the timelock (`TIMELOCK_SLOTS`, ~24 h): margin ratios, admin key,
  primary oracle (`ADMIN_ORACLE`), fallback oracle, the fast-price signer (`ADMIN_FAST_SIGNER`), discovery bounds / strict
  take / session key (`ADMIN_MARKET_CFG`). Immediate admin actions only reduce risk: pause, TVL cap, OI cap, position cap,
  clearing a signer, and configuration before a market has its first price.
- A session key (delegate) may place and cancel only, within its quantity cap, counted on what rests (spline levels included).

## Order book

- A shard may be passed once per instruction. The cursor into a shard is validated against the order it points at.
- Cancel by id looks in the shard the id names (overflow shards share a price bucket).
- A resting bid above the mark (ask below it) margins the loss it would take the moment it fills, so a resting order alone
  can never leave an account bankrupt when it fills.
- A market has at most 16 shards per side and 64 in all, so "every opposite shard" always fits one instruction.

## Maker fast path

- Takes, triggers and liquidations use only the market's registered books (`Market.fast_book`), with every approved
  maker's slab passed where a third party chooses the accounts.
- Signed prices are current (≤ 2 slots), within 100 bps of the oracle, newer than the stored one, and named for the market.
- A maker's market stays cross-margined. Its locked margin is mirrored on the position (`Pos.iso_margin` of a pinned cross
  position) so liquidation and ADL refuse while any is locked; a settle returns it whenever the account is below
  maintenance without it. The quoting budget refills only from margin that initial margin leaves free.
- Every fast take, reduce-only included, needs a current oracle.

## Account views and liquidation

- Before withdraw or moving isolated margin out: every shard of each market where the account has resting orders (so all
  fills are claimed), and the registered books where it still has maker margin locked (fills settled).
- Before any liquidation or ADL judges an account: no resting orders on the judged positions (`no_resting`). The liquidated
  market's own orders are cancelled inside the liquidation; orders elsewhere are cleared first with the permissionless
  `liq_cancel` (IX 77), allowed only while the account is below maintenance and only with that market's complete view.
- `liquidate_book` is for sides without a registered FastBook. A side with one is liquidated by `liquidate_fast`, which
  fills resting orders and maker quotes in price order (all opposite shards and all makers passed), widens the shard band
  5% → 10% → 20% with the fee doubling per step, and opens the ADL window only when every maker and every shard is
  provably empty within the widest band.
- Third-party takeovers (`liquidate`) are one chunk, never more than restores maintenance. The protocol vault's takeover
  (below 2/3 of maintenance) may take the whole position.
- ADL closes lots against the top-ranked counterparty, which must have been re-scored in the same call and hold the
  opposite side; an entry that cannot be evaluated keeps its rank and blocks until it is. Each step carries only the closed
  lots' share of the target's deficit, paid from insurance, then from the counterparty up to its gain on those lots, the
  rest to `bad_debt`.
- Keeper tips come from the position's own bucket and are judged there.
- The protocol vault's takeover judges its inventory cap on the live NAV (every active sub passed), and halts on drawdown.

## Oracle, mark and funding

- The primary oracle is an OracleSet: median of independent publishers with a quorum; every member must be passed, a
  missing one is a hard error (no fallback by omission). With a fallback oracle configured, both must be passed (the
  fallback keeps its own replay floor); a single source is never applied while the divergence breaker is tripped.
- A market whose primary is a single AGG account has a single-key oracle: a jump over 5% is held until a later publish
  confirms it (within 0.5%, or further the same way), but that publish comes from the same key. Production markets use an
  OracleSet, whose median is its own guard; the deploy scripts create one per market.
- Pool and vault admins can be a Multisig account (named at creation); the creating key alone then has no power.
- The external perp price needs the set's quorum and bounded publish times.
- `agg_post` (IX 41) with a publish time no newer than the stored one lands as a no-op (nothing applied): the same replay
  protection, but an overtaken post (transactions land out of order across leaders) no longer fails the other posts and
  pushes bundled in its transaction. A future publish time (> clock + 5 s) is still an error.
- `update_oracle_soft` (IX 78) is `update_oracle` with an exact revert instead of an error: the market is the only account
  the update writes, a byte snapshot is restored on any failure (including a partially advanced fallback replay floor), so
  a publisher can bundle it with its price post without an unusable oracle sinking the post. Same accounts, same checks,
  no new authority; a non-market first account is a no-op.
- Book-derived inputs (mid, premium) are taken only from the complete book: every shard and every registered FastBook with
  all slabs; otherwise the previous sample is held. Only orders that rested at least one slot count, as impact prices
  (size behind them), never a dust best price; a crossed book is no price.
- The mid EMA credits a deviation only for slots it was present at two consecutive samples (the smaller of the two), at most
  5 slots per sample. The premium sample is clamped to ±5%. Pushers sample every ~2 s.

## The vault as a maker (2026-11-11)

Depositors' money can quote the markets: a sub-account of the vault is the maker (tests: `vault_maker.rs`).

- A vault slab's quoting authority is the vault account, which is program-owned and signs nothing, so `slab_quote`,
  `slab_kill`, `slab_fund` and `fast_join` never apply to it. Only IX 58, 59, 79-83 write it.
- Roles. Vault admin (may be a Multisig): makes the slab, approves it on a book together with the market admin, locks
  margin or raises its target, names the operator and the quote rules. Operator (a hot key): writes quotes inside the
  rules, stops and resumes them, releases margin or lowers its target, moves idle cash between the vault's own
  sub-accounts. Anyone: settles fills, stops the quotes of a halted vault. None of these moves value out of the vault.
- Quote rules, checked on every ladder a write names, as the ladder stands after the write: pegged to the book's price;
  an ask at or above it and a bid at or below it; with `q_min_edge_bps`, at least that far from it, measured on the
  ladder's reference price, which then needs a tolerance no wider than `q_max_tol_bps` (required, at most 2,000 bps);
  with `q_fresh`, the ladder's fresh-price setting. A ladder offering nothing passes.
  What the rules do not cover: an operator can still quote too tight, too large or not at all. The loss from a bad quote
  is bounded by the margin the admin locked (budget = margin / IMR between settles), not by the rules.
- The vault's value counts the margin its accounts have locked in the books (the program takes it out of their cash) and
  is refused while any of their fills is unsettled or unclaimed: `vault_nav` needs each active sub-account's complete
  view (the registered books of every market it quotes). Deposits, withdrawals, takeovers and the crank all go through
  it, so a deposit can't buy the vault below its worth and a withdrawal can't leave before a loss is booked.
- Withdrawals are paid from the idle cash of `subs[0]`. Cash locked for quoting has to be released first (admin or
  operator), and other sub-accounts' cash moved back with IX 83.
- A halted vault takes no new quotes and no more margin; what is posted can be stopped by anyone.
- Limits to know: a sub-account quotes at most 16 markets (its position slots); valuing the vault takes every active
  sub-account, its markets and their books in one transaction, which caps how many markets one vault can quote before
  the value has to be computed in steps. Quotes expire after 30 slots like any maker's: the operator re-posts them.

## The vault's value in parts (2026-11-11)

A vault that quotes every market has more accounts than one transaction can carry (a sub-account holds 16 positions; each
needs its market and its book). So the value is kept a part at a time:

- `Vault.sub_eq[i]` / `sub_slot[i]`: what sub-account i was worth, and when. Written by `vault_value` (IX 84, anyone) and
  whenever the account itself is passed to an instruction that values the vault. A part is the account's equity with
  funding settled plus its locked quoting margin, and is refused while fills wait to be settled into it (as before).
- A valuation (deposit, withdrawal, takeover, crank) takes each active account live if it is passed, otherwise its part,
  which must be at most `VAULT_VALUE_MAX_AGE_SLOTS` (75, 30 s) old. Never valued or too old: `Stale`, nothing happens.
- Cash that moves is applied to the parts on the spot: `vault_move` takes it from one part and adds it to the other,
  deposit and withdrawal adjust the cash account's. Without that, a valuation mixing a live account with a remembered one
  would lose the moved cash or count it twice (test: 10,000 would have bought the vault as if worth 4,000).
- An account with no cash and no positions drops out of the value at its next `vault_value` and returns with the first
  cash, margin or position that reaches it.

What this gives up. Whoever deposits or withdraws chooses, per account, between the live value and a part up to 30 s
old. They can therefore gain their own share of what the market did to that account's inventory inside the window, and
no more (test `a_remembered_value_can_be_off_only_by_the_markets_move_inside_its_window`: a 2% jump against a short,
a holder of a tenth leaves overpaid by a tenth of the loss, the next one out is paid at the lower value). It cannot be
repeated quickly (lockup, daily cap) and nobody can make a part older than the last time anyone valued it, so the
operator's bot valuing every account each 12 s bounds it in practice to seconds. Shrinking the constant shrinks the edge
and makes deposits depend more on that upkeep. A withdrawal priced only after it is requested would remove it; not built.

Availability: a takeover by a vault of several accounts now needs the other parts fresh (it could not pass them all
anyway). Anyone can refresh them.

## Next-price execution (2026-11-11)

A maker ladder flagged `LADDER_NEXT` never fills an immediate take. It fills only an order that was committed first, at the
price the book's signer signed for the slot `NEXT_DELAY_SLOTS` (2) after the commitment (tests: `vault_maker.rs`).

- Commitments: a next-price order (`TRIGGER_KIND_NEXT`, made with `set_trigger`) from its creation; a stop, take-profit or
  TWAP slice once a keeper arms it (`exec_trigger` with arm = 1, allowed only when it would fire). The slot is recorded in
  the trigger. While a commitment is live its trigger slot can't be replaced or cleared, and the account can't withdraw or
  move margin to an isolated position: there is no taking it back once its price is known.
- The fill needs the Ed25519-verified message `etnextpx | market | px | slot | ts` from the book's signer with exactly that
  slot, a price within `FAST_PX_MAX_DEV_BPS` of the oracle, inside the same transaction. Quotes are priced off that price,
  not the book's newest; the ladder's fresh-price setting does not apply. Whoever executes cannot choose the price.
- A commitment lapses `NEXT_EXPIRY_SLOTS` (40) after its pricing slot: a next-price order is dropped, a stop or TWAP slice
  goes back to being armable. Anyone may clear a lapsed one.
- Where a maker of the book quotes next-price only, a stop or TWAP slice can't be filled without being armed first (it
  would be routed around those quotes).
- Liquidations fill next-price ladders at the book's current price.
- Trust: the signer must sign one price a market a slot. It is the key the market admin set through the timelock, the same
  key whose prices pegged ladders already follow.
- Residual: an order can still be made to fail at its fill (margin spent elsewhere, the position cap reached); the account
  gains nothing by it except not trading. A vault whose bot stops executing leaves the choice of which commitments fill to
  the takers until its quotes expire (30 slots).

## Invariants (fuzz target `program/fuzz`)

Σ base = 0 per market; `oi_long` = Σ long base; insurance ≥ 0;
vault + bad_debt = Σ cash + Σ iso_margin (isolated positions only) + insurance + fees.

## Oracle band (2026-11-06)

The oracle's confidence — for an OracleSet the publishers' dispersion (median conf vs median deviation) — is added, in bps of
the price and capped at `BAND_MAX_BPS` = 50, to every initial and maintenance requirement (`health`, `iso_health`,
`worst_ok`, `liq_needed`). Margin tightens by itself while sources disagree or a venue is thin, and relaxes when they agree.
Equity is still valued at the mark, so bankruptcy, ADL ordering, deficits and vault NAV are unchanged; only the gates move:
opening risk needs IM + band, liquidation starts at MM + band, and a liquidation restores MM + band. `update_oracle` already
refuses a confidence above `max_conf_bps`, so the band is bounded twice. Tests: `band.rs`.

## Found by the fuzzer after next-price execution went in (2026-11-12)

`lanes` had not been run on the next-price change (commit `31ce7e7`, on devnet since 11 Nov). Seven seconds into its first run
on that code it reported "fresh-only ladder filled without a fresh signed price" (seed `seeds_lanes/liq-fresh-waived-00`).
Letting a liquidation use next-price ladders had been done by passing the same flag that tells the ladder its fill carries the
price signed for its own slot, and that flag also switched off the fresh-price rule of every other ladder. So a liquidation
could fill a maker who had asked never to be filled without a fresh signed price. Fixed: the two meanings are separate
arguments (`slab_first(.., nx, signed)`); only a next-price ladder, and only in a fill that carries a signed price, is judged
by that price. A liquidation waives nothing.

Lesson kept as a rule: a change to a fill path is not done until `lanes` has run on it.

## The signing lease (2026-11-12)

Rule: of the hosts that share a signing key, at most one is ever given a slot. `lease_claim` lets the holder only
extend its term, and lets another member start a term only in a slot after the holder's last one, from that slot on.
A host signs the price for slot s only while the lease it read (finalized) says `holder == me && since <= s <= expiry`.

- Proved for all 64-bit inputs: `lease_step_keeps_terms_apart`, `lease_step_refuses_a_second_holder` (Kani).
- Against the built program: `tests/lease.rs` (4,000 random claims by three hosts; the set of slots each was ever told
  it holds never meets another's; only the key itself can put its signing under a lease; a stranger cannot claim).
- Host side, in the operator tooling (`deploy/vault/test_lease.py`): (hosts that read late, lose claims and freeze for hundreds of slots never sign
  the same slot; a dead holder is replaced within a term; two healthy hosts do not trade the lease back and forth).
  Two mutants are caught: a chain that lets a standby in early, and a host that assumes its renewal landed.
- Not a check in the fill path. A key that ignores its lease can sign anything, as it could before the lease existed.

## The vault under the fuzzer (2026-11-12)

`fuzz_targets/vault.rs` carries its own valuation (cash + lots x mark + margin locked in the book) and checks after
every instruction: money, lots, shares, that an account holding anything is counted, that a remembered part equals the
model's figure for that slot, that the value a deposit / withdrawal / crank used is exactly live accounts plus
remembered parts inside their window, and that shares are minted and paid against the one who acts.

596,885 runs (25 minutes) without a violation. Planted bugs, each caught from the hand-made seeds:

| Planted bug | Caught by |
|---|---|
| `vault_move` forgets to move the remembered parts | moves |
| a deposit mints one share too many | price |
| a remembered part never ages | whole |
| an emptied account is dropped from the value while it still holds cash | counted |
| a withdrawal leaves the fee in the vault's recorded value | price |

## Proofs that had stopped compiling (2026-11-12)

The three `ladder_room` Kani harnesses stopped compiling when next-price fills gave `ladder_room` a seventh argument,
and nothing ran them. They are restated for it (a next-price fill is the one case the fresh-price rule does not gate)
and verify again. `deploy/ops/kani_all.sh` now collects harnesses from every source file.

