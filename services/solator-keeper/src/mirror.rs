//! In-memory real-time on-chain state mirror with reverse market indices.
//!
//! Bootstrapped via `getMultipleAccounts` / `getProgramAccounts`, continuously updated
//! in-place by WebSocket `accountSubscribe` / `programSubscribe`, and reconciled periodically
//! so price moves re-evaluate only the users & trigger books exposed to the moved market.

use crate::layout::{MarketSnapshot, ParsedUser, Pubkey, TriggerBookParsed, ZERO_KEY};
use std::collections::{HashMap, HashSet};

#[derive(Default)]
pub struct StateMirror {
    pub markets: HashMap<Pubkey, MarketSnapshot>,
    pub users: HashMap<Pubkey, ParsedUser>,
    pub users_by_market: HashMap<Pubkey, HashSet<Pubkey>>,
    pub trigger_books: HashMap<Pubkey, TriggerBookParsed>,
    pub user_to_tb: HashMap<Pubkey, Pubkey>,
    pub tbs_by_market: HashMap<Pubkey, HashSet<Pubkey>>,
}

impl StateMirror {
    pub fn upsert_market(&mut self, snap: MarketSnapshot) -> bool {
        let changed = self
            .markets
            .get(&snap.market)
            .map(|prev| {
                prev.mark_px != snap.mark_px
                    || prev.oracle_px != snap.oracle_px
                    || prev.funding_index != snap.funding_index
                    || prev.mmr_bps != snap.mmr_bps
                    || prev.imr_bps != snap.imr_bps
                    || prev.oracle_conf != snap.oracle_conf
            })
            .unwrap_or(true);
        self.markets.insert(snap.market, snap);
        changed
    }

    pub fn upsert_user(&mut self, user: ParsedUser) {
        let pk = user.pubkey;
        // Remove previous reverse-index entries for this user
        if let Some(prev) = self.users.remove(&pk) {
            for p in &prev.positions {
                if let Some(set) = self.users_by_market.get_mut(&p.market) {
                    set.remove(&pk);
                }
            }
        }
        if !user.positions.is_empty() {
            for p in &user.positions {
                self.users_by_market
                    .entry(p.market)
                    .or_default()
                    .insert(pk);
            }
            self.users.insert(pk, user);
        }
    }

    pub fn remove_user(&mut self, pk: &Pubkey) {
        if let Some(prev) = self.users.remove(pk) {
            for p in &prev.positions {
                if let Some(set) = self.users_by_market.get_mut(&p.market) {
                    set.remove(pk);
                }
            }
        }
    }

    pub fn replace_all_users(&mut self, users: Vec<ParsedUser>) {
        self.users.clear();
        self.users_by_market.clear();
        for u in users {
            self.upsert_user(u);
        }
    }

    pub fn upsert_trigger_book(&mut self, tb: TriggerBookParsed) {
        let pk = tb.pubkey;
        if let Some(prev) = self.trigger_books.remove(&pk) {
            for e in &prev.entries {
                if let Some(set) = self.tbs_by_market.get_mut(&e.market) {
                    set.remove(&pk);
                }
            }
        }
        if tb.user != ZERO_KEY {
            self.user_to_tb.insert(tb.user, pk);
        }
        for e in &tb.entries {
            self.tbs_by_market.entry(e.market).or_default().insert(pk);
        }
        self.trigger_books.insert(pk, tb);
    }

    pub fn replace_all_trigger_books(&mut self, tbs: Vec<TriggerBookParsed>) {
        self.trigger_books.clear();
        self.tbs_by_market.clear();
        self.user_to_tb.clear();
        for tb in tbs {
            self.upsert_trigger_book(tb);
        }
    }

    /// Return all users that currently hold exposure in any market in `dirty_markets`
    /// (or all active users if `dirty_markets` is empty).
    pub fn affected_users(&self, dirty_markets: &[Pubkey]) -> Vec<Pubkey> {
        if dirty_markets.is_empty() {
            return self.users.keys().copied().collect();
        }
        let mut seen = HashSet::new();
        for mk in dirty_markets {
            if let Some(set) = self.users_by_market.get(mk) {
                for &u in set {
                    seen.insert(u);
                }
            }
        }
        seen.into_iter().collect()
    }

    /// Return all trigger books referencing any market in `dirty_markets`
    /// (or all trigger books if `dirty_markets` is empty).
    pub fn affected_trigger_books(&self, dirty_markets: &[Pubkey]) -> Vec<Pubkey> {
        if dirty_markets.is_empty() {
            return self.trigger_books.keys().copied().collect();
        }
        let mut seen = HashSet::new();
        for mk in dirty_markets {
            if let Some(set) = self.tbs_by_market.get(mk) {
                for &tb in set {
                    seen.insert(tb);
                }
            }
        }
        seen.into_iter().collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::layout::{Position, TriggerEntryParsed};

    fn k(b: u8) -> Pubkey {
        let mut out = [0u8; 32];
        out[0] = b;
        out
    }

    #[test]
    fn maintains_reverse_indices_across_upserts_and_closes() {
        let mut m = StateMirror::default();
        let u1 = k(1);
        let mk_a = k(10);
        let mk_b = k(20);

        m.upsert_user(ParsedUser {
            pubkey: u1,
            cash: 100,
            positions: vec![Position {
                market: mk_a,
                base: 5,
                funding_snap: 0,
                bid_open: 0,
                ask_open: 0,
                cost: 500,
                iso_margin: 0,
                flags: 0,
            }],
        });
        assert_eq!(m.affected_users(&[mk_a]), vec![u1]);
        assert!(m.affected_users(&[mk_b]).is_empty());

        // Move user from mk_a to mk_b -> mk_a index must be cleaned
        m.upsert_user(ParsedUser {
            pubkey: u1,
            cash: 100,
            positions: vec![Position {
                market: mk_b,
                base: -3,
                funding_snap: 0,
                bid_open: 0,
                ask_open: 0,
                cost: -300,
                iso_margin: 0,
                flags: 0,
            }],
        });
        assert!(m.affected_users(&[mk_a]).is_empty());
        assert_eq!(m.affected_users(&[mk_b]), vec![u1]);

        // Close all positions -> evicted from active users map
        m.upsert_user(ParsedUser {
            pubkey: u1,
            cash: 100,
            positions: vec![],
        });
        assert!(m.users.is_empty());
        assert!(m.affected_users(&[mk_b]).is_empty());

        // TriggerBook indexing
        let tb1 = k(50);
        m.upsert_trigger_book(TriggerBookParsed {
            pubkey: tb1,
            user: u1,
            entries: vec![TriggerEntryParsed {
                slot_idx: 0,
                market: mk_a,
                trigger_px: 100,
                limit_px: 0,
                qty: 1,
                expiry_slot: 0,
                kind: 0,
                side: 1,
                reduce_only: 1,
            }],
        });
        assert_eq!(m.user_to_tb.get(&u1), Some(&tb1));
        assert_eq!(m.affected_trigger_books(&[mk_a]), vec![tb1]);
    }
}
