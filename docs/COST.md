# What the exchange costs to run, and how that stops depending on the clock

On 12 Nov 2026 the devnet deployment (152 markets) spent 0.30 SOL an hour with nobody trading: 0.17 by the market
maker, 0.13 by the price publishers. On mainnet that is about 7 SOL a day before priority fees. The cost has one
shape: **something is re-sent because time passed, not because anything changed.** This file says, item by item,
what the program already allows, what was added, and what is still to be designed. Nothing here is deployed until
the owner says so.

## 1. Quotes that follow the price (the market maker: 0.17 SOL/h)

**Today.** `hl_mirror_mm.py` writes every level of 128 markets as an absolute price every 3 seconds: 2,304 quote
items in 27 transactions, whether or not anything moved.

**What the program already had.** A ladder flagged `LADDER_PEG` holds offsets: a level's price is
`oracle + px - QUOTE_PEG_BIAS` (`quote.rs: qpx`), where the oracle is the book's signed price when one is fresh and
the market's otherwise. `ref_px / tol_bps`, `inv_max` and `LADDER_FRESH` protect such a ladder. So the price can move
a maker's quotes with no transaction from the maker. Tests: `pegged_quotes_follow_the_oracle`,
`a_signed_price_moves_pegged_quotes_before_the_oracle`.

**What was missing.** A quote is usable for `QUOTE_MAX_AGE_SLOTS` (30 slots, 12 s) after it was written; that is the
dead-man's switch for a maker that stops. A pegged quote whose shape never changes still had to be re-sent every
12 seconds, and a re-quote starts a new generation, which hands back whatever takers had already used of a level.

**Added: `slab_touch` (IX 87).** Stamps every live quote of the given slabs with the current slot and writes nothing
else: price, size and generation stay, so used size stays used and no ladder check is needed. One signer, any number
of that signer's slabs. 12,541 CU for a full slab (2,304 live levels possible). The 30-slot limit is unchanged, the
take path is unchanged (not one instruction of it), a killed slab stays killed, and the vault's slabs cannot be
touched by its operator because their authority is the vault. Test: `a_touch_keeps_quotes_alive_and_changes_nothing_else`.

**The bot (`mm/hl_mirror_mm.py`, `PEG=1`).** It writes pegged ladders (a level's offset is its distance in ticks
from the price between the two best levels, the same number taken from both sides, so the spread and every gap are
what Hyperliquid's are), re-sends a market's ladder only when a level has moved 1 bp of the price (never less than a
tick) or a size has changed by more than 20% (`DRIFT_BPS`, `SIZE_DRIFT`), and otherwise keeps it alive. Until the
program on chain has `slab_touch`, keeping alive is a re-send of the unchanged ladder every `REFRESH_S` (6 s, the
interval the bot already used for unchanged chunks); with it (`TOUCH=1`) it is one transaction for all slabs every
`TOUCH_S` (4 s). Tests: `mm/test_hl_mirror_peg.py`. On devnet since 12 Nov 18:04 KST with `TOUCH=0`
(`et-hlmm.service.d/peg.conf`; delete it to go back).

What changes for a trader: the maker's quotes are now centred on **our** oracle, not on Hyperliquid's mid. They are as
accurate as the oracle on chain (publisher A posts on a 5 bp move or every 20 s) or as the book's signed price when
the taker's transaction brings one. Before, they were Hyperliquid's own prices at most 3 s old.

The vault's own quotes (25 markets, 150-slot life) are a separate, smaller case: a keep-alive for them has to live
under the vault's quote rules.

## 2. A price that arrives with the trade (the publishers: 0.13 SOL/h)

**Today.** Publisher A posts all 152 prices, B and C the 50 OracleSet markets, every few seconds, because a take is
refused once the market's oracle is older than `MAX_STALENESS_SLOTS` (3 slots; a market may carry its own limit).

**What the program already has.** Two ways for a transaction to bring a price: the book's signed price
(`signed_px.rs`: an Ed25519 instruction in the same transaction; bounded by the oracle, used for pegged quotes and
tolerance) and next-price execution (the fill is priced by a price signed for its own slot). Neither replaces the
market's oracle for margin, liquidation or funding.

**What the program already had, read properly.** `update_oracle` is permissionless: anyone may push a feed's
price into a market. What costs money is the step before it: `agg_post`, where the publisher signs a *transaction*
to write its feed, every few seconds, for every market, in case somebody trades.

**Added: `agg_post_signed` (IX 89).** The publisher signs the *values* off chain (Ed25519 over `AGG_SIG_MAGIC`, the
feed's address and the same bytes `agg_post` takes); whoever needs the price puts that signature in an Ed25519
instruction right before this one, and the feed is written exactly as `agg_post` writes it (the two share one
function; `agg_post` itself compiles to the same machine code as before). Same checks: the feed's own key, price
above zero, not ahead of the clock, the jump limit, and a value no newer than the stored one changes nothing. One
added, because the bringer and not the publisher now chooses the moment: the value must be at most
`AGG_SIGNED_MAX_AGE_SECS` (2 s) old, so nobody can sit on a signed price until it is favourable. Several feeds in
one instruction, each with its own signature in the same Ed25519 instruction: what a two-of-three market needs.
Every feed passed must find its signature, or the transaction fails. Test: `a_signed_price_is_brought_by_anyone`
(wrong signer, wrong feed, wrong magic, wrong length, signature not right before, offsets into another instruction,
too old, ahead of the clock, replay, jump limit, two feeds with one signature).

So a taker's transaction can be: Ed25519 (the publishers' signatures) + `agg_post_signed` + `update_oracle_soft` +
the take. The taker pays for the price it uses.

**What this does to trust.** Nothing about *who* is trusted changes: a feed still only takes values signed by its
own publisher key, and a two-of-three market still needs two of them. What changes is *when*: today a publisher
decides when its price lands; with a brought price the taker picks any value the publishers signed in the last two
seconds that is newer than what the feed holds. That is the latency every pull oracle has. It is bounded here by the
two seconds, by the feed only ever moving forward in time, and for anything that must not be picked off by
next-price execution, which this does not touch.

**On devnet since 12 Nov, 21:33 KST.** The program with `agg_post_signed` is on chain (build `f51fc3b42f304463`,
slot 521,463,633). Publisher A's keeper writes the 152 values it posts, signed, to `/run/etpx/et_signed.json` twice
a second (`SIGNED_OUT`; signatures only). `deploy/vault/brought_price_e2e.py` sends one transaction signed and paid
by a key that is not the publisher: POPCAT's feed went from publish time ...781 to ...788 and TRUMP's from ...788 to
...790, each with the signed price. One of three attempts was refused as older than two seconds.

**What that taught, and who this is for.** A person approving an order in a wallet takes longer than two seconds,
so a wallet-signed order cannot carry a price that fresh, and a longer window is the window a taker would game.
`agg_post_signed` is therefore for programs: a liquidator, a trigger crank, an arbitrage bot, anyone who trades by
API. For a person at the terminal the price has to be on chain already when the order arrives, which is item 3.

## 3. Post where somebody is, not everywhere

**Measured (12 Nov).** Publisher A sends 3.85 transactions a second, 6.2 feeds each: every market is posted about
every 6 s. Its heartbeat is 20 s, so most posts are the 5 bp threshold firing, on 152 markets, most of which nobody
is looking at. Every market allows an oracle 150 slots (60 s) and 120 s old. `Market.oi_long` reads 0 everywhere
(it is folded in lazily from shards and the fast path does not pass through them), so it cannot say where the
positions are.

**Design.** A market is *watched* when a terminal has it open, when an account holds a position, a resting order or
a trigger on it, or for a minute after its last fill. Watched markets are posted as now (5 bp, 20 s). The others are
posted on a 25 bp move or every 45 s, inside the 60 s the program allows, so a first trade on one never finds a
price the program refuses, and they still ride for free in the spare room of transactions that are sent anyway.
1. The terminal tells the backend which market it shows (one request every 10 s while open); the backend keeps the
   set and serves it.
2. One job per publisher host builds the watched set every 2 s: that list, plus the markets found in user accounts
   (positions, orders, triggers) by a scan every 30 s. If the job's file is older than 30 s every market counts as
   watched: failing safe costs SOL, not prices.
3. `keeper_fast.py` takes its threshold and heartbeat per market from that set.
Not built: it spans the terminal, the backend and three keeper hosts, and the scan of user accounts is new code on
the price path. It is the next piece, and the largest saving left (the publishers are 0.13 of the 0.21 SOL an hour).

## Two smaller designs

**A keep-alive for the vault's quotes.** The vault's slabs belong to the vault, so `slab_touch` rightly refuses its
operator. `vault_touch`: accs operator(s), vault, slab(w); the operator check `vault_quote` uses, and the same stamp.
Nothing a quote rule looks at changes (prices, sizes and the ladder's settings stay), so the rules need not be run
again. The vault's key spends 0.016 SOL an hour; this is worth doing with the next program change, not on its own.

**Closing a shard.** With `shard_move` no rent is paid twice; a close would give back the rent of shards a market
no longer needs at all. It needs (1) the payer recorded in the shard (16 spare bytes are not there: the layout
grows, or the rent goes to the market's insurance account, which needs no new field), and (2) the market to know
which numbers are gone: liquidation and the complete-view checks expect every number below `n_shards`. A 64-bit
`closed` mask in the market (shards are capped at 64) and `seen | closed == all` in those two places. A market's
layout change is a migration; not before there is a market that has too many shards.

## 4. Rent that is not paid twice

A resting-order shard costs 0.052 SOL of rent and the program has no instruction that closes one. On 12 Nov a timer
that re-centred shards on the current price did it by creating new ones: a hundred of them (5.2 SOL) before it was
stopped, and a market can only ever have 64.

**Added: `shard_move` (IX 88).** The market's admin moves an *empty* shard (no resting order, no fill waiting to be
claimed) to another price range. Its side, number, order sequence and accumulators stay, so the market's counts and
every complete view are unchanged and no order id is issued twice. Re-centring a market now costs a transaction fee
and no rent. Test: `an_empty_shard_moves_to_where_the_price_went`.

**Still to do.** The re-centring job (`et-shard-recenter`, stopped) must move the emptiest far shard instead of
creating one. A true close that returns the rent is a separate design: a shard does not record who paid for it, and
liquidation checks shard numbers as an unbroken range (`(1 << n_shards) - 1`), so a closed number would need a place
in the market's layout. With `shard_move` the rent already paid is reused, which is what the job needed.

## Order

Done: 1 (the market maker spends a fifth of what it did), 2's instruction (on chain, proven with a real
transaction), 4's `shard_move` (shards follow the price for a fee). Next: 3, the watched set, which is where the
remaining cost is. Then `vault_touch` with the next program change.
