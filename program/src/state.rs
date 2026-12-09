//! Zero-copy fixed-size account layouts. All fields u64/i64/[u8;32] (8-byte aligned, no padding).
//! Mirrored in mm-bot/accounts.hpp (decoder); offsets checked by tests.
pub type Key = [u8; 32];
pub const DISC_MARKET: u64 = 0x504552504d4b5401; // "PERPMKT\x01"
pub const DISC_SHARD: u64 = 0x5045525053485201;
pub const DISC_USER: u64 = 0x5045525055535201;
pub const DISC_INS: u64 = 0x50455250494e5301;
pub const DISC_RANK: u64 = 0x5045525052414e01;
pub const DISC_POOL: u64 = 0x50455250504f4f01;
pub const RANK_N: usize = 8;
pub const MAX_ORDERS: usize = 64;
pub const MAX_LEDGER: usize = 32;
pub const MAX_TRIGGERS: usize = 4;
pub const MAX_POS: usize = 16;

#[repr(C)]
pub struct Market {
    pub disc: u64,
    pub admin: Key,
    pub mint: Key,
    pub vault: Key,
    pub insurance: Key,
    pub oracle: Key,
    pub feed_id: Key,
    pub vault_bump: u64,
    pub bucket_width: u64,
    pub imr_bps: u64,
    pub mmr_bps: u64,
    pub max_staleness_slots: u64,
    pub max_conf_bps: u64,
    pub max_age_secs: u64,
    pub expo: i64,
    pub px_mul: i64,
    pub px_div: i64,
    pub oracle_px: u64,
    pub oracle_conf: u64,
    pub oracle_slot: u64,
    pub funding_index: i64,
    pub funding_rate: i64,
    pub funding_slot: u64,
    /// Long open interest, aggregated LAZILY from shard counters (not written per trade).
    pub oi_long: u64,
    pub max_oi: u64,
    pub fees: i64,
    /// admin: 1 = paused (no new risk/deposits; cancels, reduce-only, withdraw, liquidation still work)
    /// event_seq: slot of the last book sample (mark EMA weight); the name is kept for the layout
    pub paused: u64,
    pub tvl_cap: u64,
    pub event_seq: u64,
    /// AUDIT L-4: Pyth publish_time of the stored price (freshness checked at use time, monotonic updates)
    pub oracle_ts: i64,
    /// optional second oracle (PriceUpdateV2, own feed id) used as fallback / divergence circuit breaker
    pub oracle2: Key,
    pub feed_id2: Key,
    pub oracle2_px: u64,
    /// shards created (order ids are shard_no << 40 | seq, AUDIT L-3)
    pub n_shards: u64,
    /// on-chain ADL ranking account (AUDIT M-5); bad debt not absorbable by insurance/counterparty
    pub adl_rank: Key,
    pub bad_debt: i64,
    /// funding v4: remainder (quote*ppb*slots), premium TWAP accumulator, last sample, period start/len, impact notional
    pub funding_rem: i64,
    pub prem_acc: i64,
    pub prem_slots: u64,
    pub prem_last: i64,
    pub period_start: u64,
    pub funding_period: u64,
    pub impact_notional: u64,
    /// mark = median(oracle, oracle + EMA(mid - oracle), mid)
    pub mark_px: u64,
    pub mark_ema: i64,
    /// collateral pool (zero = market-owned vault); PDA seed key for the vault authority
    pub pool: Key,
    pub vault_seed: Key,
    /// per-account max |position| (lots), 0 = none
    pub max_position: u64,
    /// timelocked admin change: op, value, earliest slot, key (new admin / oracle2)
    pub pending_op: u64,
    pub pending_val: u64,
    pub pending_eta: u64,
    pub pending_key: Key,
    /// resting-book shards per side; strict_take = 1 makes takers prove they saw every opposite shard
    pub n_side: [u64; 2],
    pub strict_take: u64,
    /// discovery bounds: mark stays within bound_ref +- bound_bps; while closed the reference re-anchors up to bound_max times per direction
    pub bound_ref: u64,
    pub bound_bps: u64,
    pub bound_thresh_bps: u64,
    pub bound_max: u64,
    pub bound_up: u64,
    pub bound_dn: u64,
    /// 0 = external market open, 1 = closed (internal pricing)
    pub session: u64,
    /// external perp consensus price and its publish time
    pub ext_px: u64,
    pub ext_ts: i64,
    /// key allowed to flip `session` (the keeper), besides the admin
    pub session_auth: Key,
    /// The market's FastBooks: [0] takes sells (makers' bids), [1] takes buys (makers' asks); a both-sides book sits in both.
    /// One book per side, registered by the admin (fast_init / fast_register); every fast path uses exactly these.
    pub fast_book: [Key; 2],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Order {
    pub id: u64,
    pub owner: Key,
    pub price: u64,
    pub qty: u64,
    pub expiry_slot: u64,
    pub band_bps: u64,
    /// client order id
    pub cid: u64,
    /// kind (bits 0-7) | maker rebate bps snapshot (8-15) | spline levels n (16-23) | current level (24-31)
    pub meta: u64,
    /// peg: a1 offset, a2 min, a3 max. spline: a1 step, a2 base qty, a3 qty step.
    pub a1: i64,
    pub a2: u64,
    pub a3: u64,
    pub lvl_left: u64,
}

/// Maker fills owed to a user account; claimed lazily when the maker touches the shard.
#[repr(C)]
#[derive(Clone, Copy)]
/// `fund` = sum over the unclaimed fills of (signed lots x the market's funding index at the fill). The lots wait here until the
/// owner's next claim; the claim uses it so they pay or receive funding from their fill on, not from whenever the owner's
/// position was last settled. (Maker volume is |base|: a shard is one side, so every fill has the same sign.)
pub struct Ledger {
    pub owner: Key,
    pub base: i64,
    pub quote: i64,
    pub open_reduce: u64,
    pub fund: i64,
    pub n_closed: u64,
}

#[repr(C)]
pub struct Shard {
    pub disc: u64,
    pub market: Key,
    pub side: u64,
    pub lo: u64,
    pub width: u64,
    pub seq: u64,
    pub n: u64,
    pub nled: u64,
    /// Per-shard accumulators (moved off the Market write path).
    pub oi_long_delta: i64,
    pub fee_accum: i64,
    /// per-market shard number (high bits of order ids)
    pub shard_no: u64,
    pub orders: [Order; MAX_ORDERS],
    pub ledger: [Ledger; MAX_LEDGER],
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct Pos {
    pub market: Key,
    pub base: i64,
    pub funding_snap: i64,
    pub bid_open: u64,
    pub ask_open: u64,
    /// resting orders + unclaimed closed orders in this market (cap MAX_OPEN_ORDERS_PER_MARKET bounds shards a liquidator must pass)
    pub n_orders: u64,
    /// net quote paid since the position was opened (PnL = base*mark - cost); reset when flat. ADL ranking.
    pub cost: i64,
    /// isolated margin allocated to this position (flags & POS_FLAG_ISOLATED)
    pub iso_margin: i64,
    pub flags: u64,
}

/// TP/SL (reduce-only, one-shot) or TWAP (slice every `interval` slots); executed by a permissionless keeper.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Trigger {
    pub market: Key,
    pub kind: u64,
    pub side: u64,
    pub trigger_px: u64,
    pub limit_px: u64,
    pub qty: u64,
    pub tip: u64,
    pub interval: u64,
    pub next_slot: u64,
    pub slices_left: u64,
}

#[repr(C)]
pub struct User {
    pub disc: u64,
    pub authority: Key,
    pub cash: i64,
    pub tier: u64,
    pub maker_volume: u64,
    /// collateral vault this account is bound to (set on first deposit). Cash is only valid against this vault.
    pub home_vault: Key,
    pub pos: [Pos; MAX_POS],
    pub triggers: [Trigger; MAX_TRIGGERS],
}

#[repr(C)]
pub struct Insurance {
    pub disc: u64,
    pub market: Key,
    pub balance: i64,
    /// OI change from liquidation takeovers (folded by `aggregate`, keeps Market read-only in liquidate)
    pub oi_long_delta: i64,
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct RankEntry {
    pub user: Key,
    pub score: i64,
}
/// ADL queue: top RANK_N profitable+leveraged accounts per side (0 = long, 1 = short), score desc.
#[repr(C)]
pub struct Rank {
    pub disc: u64,
    pub market: Key,
    pub n_long: u64,
    pub n_short: u64,
    pub entries: [RankEntry; 2 * RANK_N],
}

/// Pooled collateral: one vault shared by admin-approved markets (cross-margin across markets).
#[repr(C)]
pub struct Pool {
    pub disc: u64,
    pub admin: Key,
    pub mint: Key,
    pub vault: Key,
    pub vault_bump: u64,
    pub n_markets: u64,
    /// AUDIT N-6: market admission is timelocked (pool_propose -> init_market after eta) and exposure-capped
    pub pending_market: Key,
    pub pending_eta: u64,
    pub max_market_oi: u64,
}
/// m-of-n admin: a market/pool admin key may be the address of this account; signers among keys authorize.
#[repr(C)]
pub struct Multisig {
    pub disc: u64,
    pub m: u64,
    pub n: u64,
    pub keys: [Key; 8],
}
pub const DISC_MULTISIG: u64 = 0x504552504d534701;
pub const MULTISIG_SIZE: usize = core::mem::size_of::<Multisig>();

pub const MARKET_SIZE: usize = core::mem::size_of::<Market>();
pub const SHARD_SIZE: usize = core::mem::size_of::<Shard>();
pub const USER_SIZE: usize = core::mem::size_of::<User>();
pub const INS_SIZE: usize = core::mem::size_of::<Insurance>();
pub const RANK_SIZE: usize = core::mem::size_of::<Rank>();
pub const POOL_SIZE: usize = core::mem::size_of::<Pool>();
pub const ORDER_SIZE: usize = core::mem::size_of::<Order>();
pub const SHARD_ORDERS_OFF: usize = core::mem::offset_of!(Shard, orders);
pub const SHARD_N_OFF: usize = core::mem::offset_of!(Shard, n);
pub const MARKET_ORACLE_PX_OFF: usize = core::mem::offset_of!(Market, oracle_px);
pub const MARKET_ORACLE_SLOT_OFF: usize = core::mem::offset_of!(Market, oracle_slot);

/// Keeper-posted aggregated price (our own oracle; no Pyth). Byte layout mirrors PriceUpdateV2's price fields so the
/// same reader handles both: [0..8] disc, [8..40] authority (sole updater), [40] 1, [41..73] feed id, 73 price i64,
/// 81 conf u64, 89 expo i32, 93 publish_time i64, 101 prev_publish_time, 109 max_jump_bps, 117 n_sources, 125 posts.
pub const AGG_DISC: [u8; 8] = *b"PERPAGG\x01";
pub const AGG_SIZE: usize = 160;
/// Multi-publisher oracle: up to OSET_MAX AGG accounts (one per independent publisher) for one feed. Layout: disc[8],
/// n u8, quorum u8, pad[6], members [Key; OSET_MAX]. A market whose oracle is an OracleSet prices at the members' median.
pub const OSET_DISC: [u8; 8] = *b"PERPOSET";
pub const OSET_MAX: usize = 8;
pub const OSET_SIZE: usize = 16 + 32 * OSET_MAX;
pub const DISC_DELEGATE: u64 = 0x5045525044454c01; // "PERPDEL\x01"
/// Session key / one-click trading: `delegate` may place and cancel orders for `user` until `expiry_slot`,
/// each order qty <= `max_qty`. It can never withdraw, transfer, change margin mode or set triggers (those stay authority-only).
#[repr(C)]
pub struct Delegate {
    pub disc: u64,
    pub user: Key,
    pub delegate: Key,
    pub expiry_slot: u64,
    pub max_qty: u64,
}
pub const DELEGATE_SIZE: usize = core::mem::size_of::<Delegate>();

// ---------- fast quote path ----------
pub const DISC_SLAB: u64 = 0x50455250534c4201; // "PERPSLB\x01"
pub const DISC_FAST: u64 = 0x5045525046415301; // "PERPFAS\x01" (single/legacy signer)
pub const DISC_FAST_LEASE: u64 = 0x5045525046415302; // "PERPFAS\x02" (mandatory on-chain Lease)
pub const DISC_FAST_QUORUM: u64 = 0x5045525046415303; // "PERPFAS\x03" (mandatory on-chain PxQuorum)
pub const SLAB_QUOTES: usize = 2048;
pub const SLAB_LEVELS: usize = 8;
pub const FAST_MAKERS: usize = 8;
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Quote {
    pub px: u32,
    pub qty: u32,
    pub gen: u32,
    pub slot: u32,
}
pub const SLAB_LADDERS: usize = SLAB_QUOTES / SLAB_LEVELS;
/// A maker's protection for one ladder (market, side). ref_px / tol_bps: the ladder stops filling once the oracle is more than
/// tol_bps away from the oracle price the maker quoted against (0 = off). inv_max: the ladder stops filling once the maker's
/// inventory in this market would pass inv_max lots long (bid ladder) or short (ask ladder) (0 = off). flags: spec::LADDER_PEG.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Ladder {
    pub ref_px: u32,
    pub tol_bps: u16,
    pub flags: u16,
    pub inv_max: u32,
    pub _r1: u32,
}
/// A maker's quotes for every market: written by the maker alone, read by takers. Index = market idx << 4 | side << 3 | level.
#[repr(C)]
pub struct Slab {
    pub disc: u64,
    pub authority: Key,
    pub user: Key,
    pub gen: u64,
    pub count: u64,
    pub kill: u64,
    pub quotes: [Quote; SLAB_QUOTES],
    pub lad: [Ladder; SLAB_LADDERS],
    /// Market each quote block (FastBook idx) belongs to, written when the admin approves the slab on a book. Takes check it,
    /// so a block quoted for one market can never fill on another market's book that happens to use the same idx.
    pub idx_market: [Key; SLAB_IDX],
}
pub const SLAB_IDX: usize = SLAB_QUOTES / (2 * SLAB_LEVELS);
#[repr(C)]
#[derive(Clone, Copy)]
pub struct Used {
    pub gen: u32,
    pub qty: u32,
}
/// Margin locked for quoting here, the notional it may still fill, and fills not yet moved to the maker's User.
#[repr(C)]
#[derive(Clone, Copy)]
/// target > 0: auto mode, settle moves margin toward target from free collateral and hands it back when the account needs it.
/// `fund` = sum over the unsettled fills of (signed lots x the funding index at the fill), used by the settle the same way as
/// Ledger.fund. The maker's unsettled volume (lots) lives in the high 48 bits of its MakerExt.rebate_bps.
pub struct FastMaker {
    pub slab: Key,
    pub user: Key,
    pub margin: i64,
    pub budget: i64,
    pub base: i64,
    pub quote: i64,
    pub fund: i64,
    pub target: i64,
}
/// Copied from the maker's User at every settle / fund: its position in this market (inventory = inv0 + unsettled base) and
/// its maker rebate in bps.
#[repr(C)]
#[derive(Clone, Copy)]
pub struct MakerExt {
    pub inv0: i64,
    /** low 16 bits: rebate in bps; high 48: lots filled since the last settle */
    pub rebate_bps: u64,
}
/// Per-market fill state: takers write here, so quotes and fills never contend on a write lock.
#[repr(C)]
pub struct FastBook {
    pub disc: u64,
    pub market: Key,
    pub idx: u64,
    pub n: u64,
    pub oi_long_delta: i64,
    pub fee_accum: i64,
    pub fills: u64,
    pub makers: [FastMaker; FAST_MAKERS],
    pub used: [[Used; 2 * SLAB_LEVELS]; FAST_MAKERS],
    /// 0 = both sides; 1 = makers' bids only (sellers write here); 2 = makers' asks only (buyers write here).
    /// A split market has one book per side, so buys and sells never contend for the same write lock.
    pub side: u64,
    pub ext: [MakerExt; FAST_MAKERS],
    /// key whose signed prices this book takes (zero = none) and the newest one seen: price, signer's slot, signer's ms clock
    pub px_signer: Key,
    pub fast_px: u64,
    pub fast_slot: u64,
    pub fast_ts: u64,
}
pub const SLAB_SIZE: usize = core::mem::size_of::<Slab>();
pub const FAST_SIZE: usize = core::mem::size_of::<FastBook>();

// ---------- HLP-style vault ----------
pub const DISC_VAULT: u64 = 0x5045525056415501; // "PERPVAU\x01"
pub const DISC_VDEP: u64 = 0x5045525056445001; // "PERPVDP\x01"
pub const DISC_VLINK: u64 = 0x50455250564c4b01; // "PERPVLK\x01"
pub const VAULT_SUBS: usize = 32;
/// Liquidity, insurance and liquidation takeover in one pool. Positions sit in program-controlled User sub-accounts
/// (authority = this account); subs[0] holds the idle cash. Sub-accounts in `active` must be passed to price the vault.
#[repr(C)]
pub struct Vault {
    pub disc: u64,
    pub admin: Key,
    pub token_vault: Key,
    pub shares: u64,
    pub nav: i64,
    pub peak_nav: i64,
    pub nav_slot: u64,
    pub lockup_slots: u64,
    pub day_cap_bps: u64,
    pub perf_bps: u64,
    pub dd_bps: u64,
    pub halted: u64,
    pub day_start: u64,
    pub day_out: i64,
    pub active: u64,
    pub n_subs: u64,
    pub subs: [Key; VAULT_SUBS],
    /// The vault as a maker. `operator` (zero = none) is the hot key that writes the quotes of the vault's slabs and nothing
    /// else: it can never move value out. Every quote it writes must be pegged to the book's price and on its own side of it
    /// (an ask at or above, a bid at or below), and, when the admin asks for it:
    /// q_min_edge_bps: at least this far from the price, measured on the ladder's reference price (the ladder then needs a
    /// tolerance, at most q_max_tol_bps when that is set, so the reference stays near the price);
    /// q_fresh != 0: the ladder fills only against a recent signed price.
    pub operator: Key,
    pub q_min_edge_bps: u64,
    pub q_max_tol_bps: u64,
    pub q_fresh: u64,
    /// The vault's value, kept in parts. A vault that quotes many markets has more accounts than one transaction can carry,
    /// so each sub-account is valued on its own (vault_value, or whenever it is passed to an instruction that values the
    /// vault): `sub_eq` is what it was worth at slot `sub_slot`. A deposit or withdrawal may use a part instead of the
    /// account itself only while it is at most VAULT_VALUE_MAX_AGE_SLOTS old. Cash moved between sub-accounts, deposited
    /// or withdrawn is applied to the parts on the spot, so a part is only ever out of date by what the market did since.
    pub sub_eq: [i64; VAULT_SUBS],
    pub sub_slot: [u64; VAULT_SUBS],
}
#[repr(C)]
pub struct VaultDeposit {
    pub disc: u64,
    pub vault: Key,
    pub owner: Key,
    pub shares: u64,
    pub unlock_slot: u64,
    pub basis: i64,
}
/// Markets the vault may take positions in, with an inventory cap as bps of NAV.
#[repr(C)]
pub struct VaultLink {
    pub disc: u64,
    pub vault: Key,
    pub market: Key,
    pub cap_bps: u64,
}
pub const VAULT_SIZE: usize = core::mem::size_of::<Vault>();
pub const VDEP_SIZE: usize = core::mem::size_of::<VaultDeposit>();
pub const VLINK_SIZE: usize = core::mem::size_of::<VaultLink>();

// ---------- signing lease ----------
pub const DISC_LEASE: u64 = 0x504552504c534501; // "PERPLSE\x01"
pub const LEASE_MEMBERS: usize = 4;
/// Which host of a signing key may sign for a slot (spec::IX_LEASE_INIT). `members[holder]` holds the slots
/// `since..=expiry`; `term` counts how many times the lease changed hands or was taken again after running out.
#[repr(C)]
pub struct Lease {
    pub disc: u64,
    pub key: Key,
    pub members: [Key; LEASE_MEMBERS],
    pub n: u64,
    pub holder: u64,
    pub since: u64,
    pub expiry: u64,
    pub term: u64,
}
pub const LEASE_SIZE: usize = core::mem::size_of::<Lease>();

// ---------- Decentralized Next-Price Signer Quorum ----------
pub const DISC_PX_QUORUM: u64 = 0x5045525050585101; // "PERPPXQ\x01"
pub const PX_QUORUM_MAX: usize = 8;

/// k-of-n independent off-chain price signers. Median of >= `quorum` distinct non-slashed members with dispersion
/// <= `max_disp_bps` eliminates single-signer centralization; provable equivocation permanently sets a member bit in `slashed`.
#[repr(C)]
pub struct PxQuorum {
    pub disc: u64,
    pub admin: Key,
    pub members: [Key; PX_QUORUM_MAX],
    pub n: u64,
    pub quorum: u64,
    pub max_disp_bps: u64,
    pub slashed: u64,
}
pub const PX_QUORUM_SIZE: usize = core::mem::size_of::<PxQuorum>();

// ---------- Scalable Paged Liquidity Index (BookIndex) ----------
pub const DISC_BOOK_INDEX: u64 = 0x5045525042495801; // "PERPBIX\x01"
pub const BOOK_INDEX_CAP: usize = 64;

/// Permissionless read-only paged liquidity snapshot for one side of a market (shards + optional FastBook slabs).
/// Enables O(1)-account liquidations, triggers, and ADL proofs even when a market scales to 64 shards and many slabs:
/// omitted shards/slabs are proven freshly scanned with no price better than `worst_fill_px` (with oracle-drift margin).
#[repr(C)]
pub struct BookIndex {
    pub disc: u64,
    pub market: Key,
    pub fast_book: Key,
    /// 0 = resting bids / makers bids (sells hit), 1 = resting asks / makers asks (buys hit)
    pub side: u64,
    /// Reference book/oracle price at the most recent scan (used to bound pegged drift across slots)
    pub ref_px: u64,
    /// Bitmask of verified shard numbers (`shard_no < 64`) on `side` of `market`. Complete iff popcount == m.n_side[side].
    pub known_shards: u64,
    /// Bitmask of verified maker indices (`mi < 64`) on `fast_book`.
    pub known_slabs: u64,
    /// Bitmask of maker indices whose slab quote block was unregistered for `market` at scan time.
    pub unreg_slabs: u64,
    /// Bitmask of maker indices whose ladder had `LADDER_NEXT` set at scan time.
    pub next_slabs: u64,
    /// Bitmask of maker indices whose ladder required a fresh signed price at scan time.
    pub fresh_slabs: u64,
    /// Best live price per shard (0 = empty / no live order within band) and slot verified.
    pub shard_best: [u64; BOOK_INDEX_CAP],
    pub shard_slot: [u64; BOOK_INDEX_CAP],
    /// Per-shard oracle price at scan time (prevents global ref_px overwrite bypass).
    pub shard_ref_px: [u64; BOOK_INDEX_CAP],
    /// Best live quote price per maker slab (0 = empty / killed / stale / no budget) and slot verified.
    pub slab_best: [u64; BOOK_INDEX_CAP],
    pub slab_slot: [u64; BOOK_INDEX_CAP],
    /// Per-slab book price at scan time (prevents global ref_px overwrite bypass).
    pub slab_ref_px: [u64; BOOK_INDEX_CAP],
}
pub const BOOK_INDEX_SIZE: usize = core::mem::size_of::<BookIndex>();

// ---------- Optional User Trailing Active-Shard Extension (UserExt) ----------
pub const USER_EXT_MAGIC: u64 = 0x5045525055585401; // "PERPUXT\x01"

/// Trailing zero-copy extension stored immediately after `User` (at byte offset `USER_SIZE`) when a `User` account
/// is allocated or resized to `USER_EXT_SIZE`. Maps each active market key to its exact 64-bit active-shard mask
/// (independent of `User.pos` slot ordering so `gc_pos` swaps can never desync it).
#[repr(C)]
pub struct UserExt {
    pub magic: u64,
    pub markets: [Key; MAX_POS],
    pub shard_mask: [u64; MAX_POS],
}
pub const USER_EXT_SIZE: usize = USER_SIZE + core::mem::size_of::<UserExt>();
