// C++ mirror of perp-core (matching incl. peg/spline/ALO-slide/FOK/STP/cid, margin, funding,
// liquidation, TP/SL/TWAP triggers), constants from perp_spec.hpp. Used for conformance and the
// bot's local fill/margin simulation. Not the hot path. Not mirrored: backstop/ADL (on-chain ranked queue; see program + perp-core).
#pragma once
#include "perp_spec.hpp"
#include <vector>
#include <algorithm>
#include <cstdint>
using i128 = __int128; using u64 = uint64_t;
struct Ord { u64 id; uint32_t owner; bool bid; u64 price, qty, expiry; uint16_t band; u64 cid; uint8_t kind; int64_t a1; u64 a2, a3, level, lvl_left, rebate; };
struct Pos { int64_t base = 0; i128 snap = 0; u64 bid_open = 0, ask_open = 0; bool iso = false; i128 iso_m = 0; };
struct Trig { u64 kind = 0; bool bid = false; u64 trigger_px = 0, limit_px = 0, qty = 0, tip = 0, interval = 0, next_slot = 0, slices_left = 0; };
struct Acct { i128 cash = 0; Pos p; size_t tier = 0; Trig trig[4]; };
struct Args { bool bid; u64 price, qty; bool post_only, reduce_only, ioc; u64 expiry; uint16_t band;
  bool fok = false, alo_slide = false; uint8_t stp = 0, kind = 0; u64 cid = 0; int64_t a1 = 0; u64 a2 = 0, a3 = 0; };
static inline i128 bps_up(i128 x, u64 b) { return (x * (i128)b + 9999) / 10000; }
static inline i128 bps_dn(i128 x, u64 b) { return x * (i128)b / 10000; }
static inline i128 iabs(i128 x) { return x < 0 ? -x : x; }
static inline u64 peg_price(u64 oracle, int64_t off, u64 lo, u64 hi) { i128 p = (i128)oracle + off;
  if (lo && p < (i128)lo) p = lo; if (hi && p > (i128)hi) p = hi; if (p < (i128)spec::TICK_SIZE) return spec::TICK_SIZE; return (u64)p / spec::TICK_SIZE * spec::TICK_SIZE; }
static inline u64 spline_px(bool bid, u64 p0, int64_t step, u64 lvl) { u64 d = (u64)(step < 0 ? -step : step) * lvl;
  if (bid) { u64 r = p0 > d ? p0 - d : 0; return std::max<u64>(r, spec::TICK_SIZE); } return p0 + d; }
static inline u64 spline_total(u64 base, u64 qs, u64 n) { return base * n + qs * (n * (n ? n - 1 : 0) / 2); }
static inline u64 top_qty(const Ord& o) { return o.kind == spec::KIND_SPLINE ? o.lvl_left : o.qty; }
static inline void consume(Ord& o, u64 f) { o.qty -= f;
  if (o.kind == spec::KIND_SPLINE) { o.lvl_left -= f; if (!o.lvl_left && o.qty) { o.level++; o.lvl_left = std::min(o.a2 + o.a3 * o.level, o.qty); } } }
struct Engine {
  std::vector<Ord> bids, asks;
  std::vector<Acct> acc; u64 next_id = 1, oracle, oracle_slot = 0, slot = 0, fslot = 0;
  i128 mema = 0; u64 mark;
  i128 findex = 0, frate = 0, frem = 0, pacc = 0, plast = 0, insurance = 0, fees = 0; bool paused = false;
  u64 pslots = 0, pstart = 0, period = spec::FUNDING_PERIOD_SLOTS, impact = spec::FUNDING_IMPACT_NOTIONAL;
  explicit Engine(u64 o) : oracle(o), mark(o) {}
  u64 eff(const Ord& o) const { if (o.kind == spec::KIND_PEG) return peg_price(oracle, o.a1, o.a2, o.a3);
    if (o.kind == spec::KIND_SPLINE) return spline_px(o.bid, o.price, o.a1, o.level); return o.price; }
  int best(bool bid) const { auto& v = bid ? bids : asks; int b = -1; u64 bp = 0, bi = 0;
    for (size_t i = 0; i < v.size(); i++) { u64 p = eff(v[i]);
      if (b < 0 || (bid ? (p > bp || (p == bp && v[i].id < bi)) : (p < bp || (p == bp && v[i].id < bi)))) { b = (int)i; bp = p; bi = v[i].id; } }
    return b; }
  bool stale() const { return slot > oracle_slot + spec::MAX_STALENESS_SLOTS; }
  // isolated margin (same rules as perp-core / program POS_ISO): the position's cash flows go to iso_m
  void credit(uint32_t u, i128 d) { auto& a = acc[u]; if (a.p.iso) a.p.iso_m += d; else a.cash += d; }
  void settle(uint32_t u) { auto& a = acc[u]; credit(u, -((i128)a.p.base * (findex - a.p.snap))); a.p.snap = findex; }
  i128 iso_equity(uint32_t u) const { auto& a = acc[u]; return a.p.iso_m + (i128)a.p.base * (i128)mark - (i128)a.p.base * (findex - a.p.snap); }
  i128 pos_req(const Pos& p, bool init) const { i128 b = p.base;
    i128 w = init ? std::max(iabs(b + (i128)p.bid_open), iabs(b - (i128)p.ask_open)) : iabs(b);
    return bps_up(w * (i128)mark, init ? spec::IMR_BPS : spec::MMR_BPS); }
  i128 pequity(uint32_t u) const { return acc[u].p.iso ? iso_equity(u) : equity(u); }
  i128 preq(uint32_t u, bool init) const { return acc[u].p.iso ? pos_req(acc[u].p, init) : req(u, init); }
  bool set_isolated(uint32_t u, bool on) { auto& a = acc[u]; auto& p = a.p;
    if (p.base || p.bid_open || p.ask_open) return false;
    if (on) p.iso = true; else { p.iso = false; a.cash += p.iso_m; p.iso_m = 0; } return true; }
  bool iso_transfer(uint32_t u, i128 amt) { if (!acc[u].p.iso || stale()) return false; settle(u);
    auto& a = acc[u]; i128 c0 = a.cash, m0 = a.p.iso_m; a.cash -= amt; a.p.iso_m += amt;
    bool ok = amt > 0 ? (a.cash >= 0 && equity(u) >= req(u, true)) : (a.p.iso_m >= 0 && iso_equity(u) >= pos_req(a.p, true));
    if (!ok) { a.cash = c0; a.p.iso_m = m0; } return ok; }
  i128 equity(uint32_t u) const { auto& a = acc[u];
    if (a.p.iso) return a.cash;
    return a.cash + (i128)a.p.base * (i128)mark - (i128)a.p.base * (findex - a.p.snap); }
  i128 req(uint32_t u, bool init) const { if (acc[u].p.iso) return 0; return pos_req(acc[u].p, init); }
  bool liquidatable(uint32_t u) const { return equity(u) < req(u, false) || (acc[u].p.iso && iso_equity(u) < pos_req(acc[u].p, false)); }
  bool liquidatable_in(uint32_t u) const { return pequity(u) < preq(u, false); }
  static i128 clampi(i128 x, i128 lo, i128 hi) { return x < lo ? lo : x > hi ? hi : x; }
  static i128 rate_from(i128 acc_, u64 n) { i128 avg = n ? acc_ / (i128)n : 0;
    i128 f8 = avg + clampi((i128)spec::FUNDING_INTEREST_8H_PPB - avg, -(i128)spec::FUNDING_PREMIUM_CLAMP_8H_PPB, (i128)spec::FUNDING_PREMIUM_CLAMP_8H_PPB);
    return clampi(f8 / (i128)spec::FUNDING_HOURS_PER_8H, -(i128)spec::FUNDING_MAX_RATE_HOURLY_PPB, (i128)spec::FUNDING_MAX_RATE_HOURLY_PPB); }
  bool impact_px(bool bid, u64& out) const { auto& v = bid ? bids : asks; std::vector<std::pair<u64, u64>> c;
    for (auto& o : v) { if (o.expiry && slot > o.expiry) continue; u64 p = eff(o);
      if (bid ? p <= oracle : p >= oracle) continue;
      if (o.band && iabs((i128)p - (i128)oracle) * 10000 > (i128)oracle * o.band) continue;
      c.push_back({p, top_qty(o)}); }
    std::stable_sort(c.begin(), c.end(), [&](auto& a, auto& b) { return bid ? a.first > b.first : a.first < b.first; });
    { std::vector<std::pair<u64, u64>> lv; for (auto& x : c) { if (!lv.empty() && lv.back().first == x.first) { u64 s = lv.back().second + x.second; lv.back().second = s < x.second ? ~0ull : s; } else lv.push_back(x); }
      if (lv.size() > spec::IMPACT_MAX_LEVELS) lv.resize(spec::IMPACT_MAX_LEVELS); c.swap(lv); }
    unsigned __int128 an = 0, aq = 0, n = impact;
    for (auto& [p, q] : c) { unsigned __int128 left = n - an, need = (left + p - 1) / p, t = (unsigned __int128)q < need ? q : need;
      an += t * p; aq += t; if (an >= n) { out = (u64)(an / aq); return true; } }
    return false; }
  void set_oracle(u64 px) {
    u64 ds = slot > fslot ? slot - fslot : 0;
    if (ds && frate && oracle) { i128 num = frate * (i128)oracle * (i128)ds + frem, den = (i128)spec::FUNDING_PPB * (i128)period;
      i128 q = num / den, r = num % den; if (r < 0) { q -= 1; r += den; } findex += q; frem = r; }
    pacc += plast * (i128)ds; pslots += ds;
    if (slot >= pstart + period) { frate = rate_from(pacc, pslots); pacc = 0; pslots = 0; pstart = slot; }
    fslot = slot; oracle = px; oracle_slot = slot;
    u64 ib = 0, ia = 0; bool hb = impact_px(true, ib), ha = impact_px(false, ia);
    i128 up = hb && ib > px ? (i128)(ib - px) : 0, dn = ha && ia < px ? (i128)(px - ia) : 0;
    plast = (up - dn) * (i128)spec::FUNDING_PPB / (i128)px;
    int bb = best(true), ba = best(false); bool hm = bb >= 0 && ba >= 0; u64 mid = hm ? (eff(bids[bb]) + eff(asks[ba])) / 2 : px;
    i128 s = hm ? (i128)mid - (i128)px : 0, w = (i128)std::min<u64>(ds, spec::MARK_EMA_SLOTS);
    mema = mema + (s - mema) * w / (i128)spec::MARK_EMA_SLOTS;
    i128 A = px, B = (i128)px + mema, C = mid, med = std::max(std::min(A, B), std::min(std::max(A, B), C));
    i128 band = (i128)px * spec::MARK_CLAMP_BPS / 10000, lo = std::max<i128>((i128)px - band, 1), hi = (i128)px + band;
    mark = (u64)(med < lo ? lo : med > hi ? hi : med); }
  void release(const Ord& o, u64 q) { auto& p = acc[o.owner].p; (o.bid ? p.bid_open : p.ask_open) -= q; }
  void insert(const Ord& o) { auto& v = o.bid ? bids : asks; v.push_back(o); }
  bool cancel(uint32_t u, u64 id) {
    for (auto* v : {&bids, &asks}) for (size_t i = 0; i < v->size(); i++) if ((*v)[i].id == id) {
      if ((*v)[i].owner != u) return false; Ord o = (*v)[i]; v->erase(v->begin() + i); release(o, o.qty); return true; }
    return false; }
  bool cancel_cid(uint32_t u, u64 cid) { if (!cid) return false; u64 best_id = 0; bool f = false;
    for (auto* v : {&bids, &asks}) for (auto& o : *v) if (o.owner == u && o.cid == cid && (!f || o.id < best_id)) { best_id = o.id; f = true; }
    return f && cancel(u, best_id); }
  void fill(uint32_t t, uint32_t m, bool tbid, u64 px, u64 q, u64 rebate) {
    i128 n = (i128)px * (i128)q; int s = tbid ? 1 : -1;
    i128 tf = bps_up(n, spec::TIERS[acc[t].tier].taker_bps), mr = bps_dn(n, rebate);
    acc[t].p.base += s * (int64_t)q; credit(t, -(s * n + tf));
    acc[m].p.base -= s * (int64_t)q; credit(m, s * n + mr); fees += tf - mr; }
  u64 match(uint32_t u, bool bid, u64 limit, u64 qty, u64 stp, bool& abort) {
    auto& opp = bid ? asks : bids; abort = false;
    while (qty > 0) { int i = best(!bid); if (i < 0) break;
      Ord o = opp[i]; u64 px = eff(o);
      if (!(bid ? px <= limit : px >= limit)) break;
      bool exp = o.expiry != 0 && slot > o.expiry;
      bool off = o.band != 0 && iabs((i128)px - (i128)oracle) * 10000 > (i128)oracle * o.band;
      if (exp || off || (o.owner == u && stp == spec::STP_CANCEL_OLDEST)) { opp.erase(opp.begin() + i); release(o, o.qty); continue; }
      if (o.owner == u) { if (stp == spec::STP_CANCEL_NEWEST) { abort = true; return qty; }
        u64 d = std::min(qty, top_qty(o)); qty -= d; consume(o, d); release(o, d);
        if (!o.qty) opp.erase(opp.begin() + i); else opp[i] = o; continue; }
      settle(o.owner); u64 f = std::min(qty, top_qty(o)); fill(u, o.owner, bid, px, f, o.rebate); release(o, f);
      qty -= f; consume(o, f); if (!o.qty) opp.erase(opp.begin() + i); else opp[i] = o; }
    return qty; }
  // returns -1 err, 0 ok-no-rest, 1 ok-rested
  int place(uint32_t u, Args a) {
    if (!a.qty || (!a.price && a.kind != spec::KIND_PEG) || a.kind > spec::KIND_SPLINE) return -1;
    if (a.kind != spec::KIND_LIMIT && (a.reduce_only || a.ioc || a.fok)) return -1;
    if (a.kind == spec::KIND_SPLINE && (!a.a2 || a.a2 > spec::MAX_SPLINE_LEVELS || a.a1 <= 0)) return -1;
    if (a.kind != spec::KIND_LIMIT) a.post_only = true;
    settle(u); int64_t base = acc[u].p.base;
    if (a.reduce_only) { u64 room = (a.bid && base < 0) ? (u64)(-base) : (!a.bid && base > 0) ? (u64)base : 0;
      a.qty = std::min(a.qty, room); a.ioc = true; if (!a.qty) return 0; }
    else { if (paused) return -1; if (stale()) return -1; }
    if (a.fok) a.ioc = true;
    if (a.kind == spec::KIND_PEG) a.price = peg_price(oracle, a.a1, a.a2, a.a3);
    int bi = best(!a.bid); u64 bo = bi >= 0 ? eff((a.bid ? asks : bids)[bi]) : 0;
    bool crosses = bi >= 0 && (a.bid ? bo <= a.price : bo >= a.price);
    if (a.post_only && crosses) { if (!a.alo_slide || a.kind == spec::KIND_PEG) return -1;
      a.price = a.bid ? (bo > spec::TICK_SIZE ? bo - spec::TICK_SIZE : 0) : bo + spec::TICK_SIZE; if (!a.price) return -1; crosses = false; }
    u64 total = a.kind == spec::KIND_SPLINE ? spline_total(a.qty, a.a3, a.a2) : a.qty;
    if (!a.reduce_only) { auto& p = acc[u].p; (a.bid ? p.bid_open : p.ask_open) += total;
      bool ok = pequity(u) >= preq(u, true); (a.bid ? p.bid_open : p.ask_open) -= total; if (!ok) return -1; }
    Engine* snap = a.fok ? new Engine(*this) : nullptr; bool abort = false;
    u64 left = crosses ? match(u, a.bid, a.price, a.qty, a.stp, abort) : a.qty;
    if (snap) { if (left) { *this = *snap; delete snap; return -1; } delete snap; }
    if (!left || a.ioc || abort) return 0;
    u64 rest = a.kind == spec::KIND_SPLINE ? total : left;
    (a.bid ? acc[u].p.bid_open : acc[u].p.ask_open) += rest;
    bool sp = a.kind == spec::KIND_SPLINE;
    insert(Ord{next_id++, u, a.bid, a.price, rest, a.expiry, a.band, a.cid, a.kind, a.a1, sp ? a.qty : a.a2, a.a3, 0, sp ? a.qty : 0, spec::TIERS[acc[u].tier].maker_rebate_bps}); return 1; }
  // Takeover liquidation (AUDIT M-6): liquidator assumes min(|base|, maxq) at the protocol price; fixed fee.
  u64 liq_px() const { return mark; }
  bool liquidate(uint32_t liq, uint32_t u, u64 maxq) {
    if (stale() || liq == u) return false; Engine snap = *this; settle(u); settle(liq);
    if (!liquidatable_in(u) || acc[liq].p.iso) { *this = snap; return false; }
    std::vector<u64> ids; for (auto* v : {&bids, &asks}) for (auto& o : *v) ids.push_back(o.id);
    std::sort(ids.begin(), ids.end()); for (u64 id : ids) cancel(u, id);
    int64_t base = acc[u].p.base; if (!base) return true;
    u64 q = std::min((u64)(base < 0 ? -base : base), maxq); int64_t s = base > 0 ? 1 : -1; i128 n = (i128)q * (i128)liq_px();
    acc[u].p.base -= s * (int64_t)q; credit(u, s * n); acc[liq].p.base += s * (int64_t)q; acc[liq].cash -= s * n;
    i128 e = pequity(u); i128 fee = std::min(bps_dn(n, spec::LIQ_FEE_BPS), (e > 0 ? e : 0) / 2);
    credit(u, -2 * fee); acc[liq].cash += fee; insurance += fee;
    if (e < 0) { if (-e > (insurance > 0 ? insurance : 0)) { *this = snap; return false; } if (acc[u].p.base == 0) { insurance += e; credit(u, -e); } }
    if (equity(liq) < req(liq, true)) { *this = snap; return false; }
    return true; }
  // Book liquidation (no liquidator capital): one reduce-only IOC chunk at mark -/+ LIQ_BOOK_BAND_BPS, fee -> insurance.
  static u64 liq_chunk(u64 ab) { unsigned __int128 c = ((unsigned __int128)ab * spec::LIQ_BOOK_CHUNK_BPS + 9999) / 10000; return c ? (u64)c : 1; }
  long long liquidate_book(uint32_t u, u64 maxq) {
    if (stale()) return -1; Engine snap = *this; settle(u);
    if (!liquidatable_in(u)) { *this = snap; return -1; }
    std::vector<u64> ids; for (auto* v : {&bids, &asks}) for (auto& o : *v) ids.push_back(o.id);
    std::sort(ids.begin(), ids.end()); for (u64 id : ids) cancel(u, id);
    int64_t base = acc[u].p.base; if (!base) { *this = snap; return -1; }
    u64 ab = (u64)(base < 0 ? -base : base); u64 q = std::min(std::min(ab, maxq), liq_chunk(ab));
    if (!q) { *this = snap; return -1; }
    u64 mk = liq_px(); bool bid = base < 0; u64 filled = 0, step = 0;
    for (; step < spec::LIQ_BOOK_BAND_STEPS; step++) { // V6-1 band escalation, fee x2 per step
      u64 band = mk * (spec::LIQ_BOOK_BAND_BPS << step) / 10000; u64 lim = bid ? mk + band : std::max<u64>(mk > band ? mk - band : 0, 1);
      bool abort = false; u64 left = match(u, bid, lim, q, spec::STP_CANCEL_OLDEST, abort); filled = q - left; if (filled) break; }
    if (!filled) { *this = snap; return -1; }
    i128 e = pequity(u); i128 n = (i128)filled * (i128)mk; i128 fee = std::min(bps_dn(n, spec::LIQ_FEE_BPS << step), e > 0 ? e : (i128)0);
    credit(u, -fee); insurance += fee;
    if (e < 0) { if (-e > (insurance > 0 ? insurance : 0)) { *this = snap; return -1; } if (acc[u].p.base == 0) { insurance += e; credit(u, -e); } }
    return (long long)filled; }
  bool set_trigger(uint32_t u, int s, Trig t) { u64 k = t.kind & 0xff; if (s >= 4 || (t.kind >> 10) || k > spec::TRIGGER_KIND_TWAP || (k == spec::TRIGGER_KIND_TWAP && (!t.slices_left || !t.interval))) return false; acc[u].trig[s] = t; return true; }
  // returns filled qty or -1
  long long exec_trigger(uint32_t k, uint32_t u, int s) {
    Trig t = acc[u].trig[s]; if (!t.kind || stale()) return -1; u64 k8 = t.kind & 0xff;
    auto thr = [&](u64 px) { return k8 == spec::TRIGGER_KIND_TP ? (t.bid ? px <= t.trigger_px : px >= t.trigger_px)
              : k8 == spec::TRIGGER_KIND_SL ? (t.bid ? px >= t.trigger_px : px <= t.trigger_px) : false; };
    bool fire = k8 == spec::TRIGGER_KIND_TWAP ? slot >= t.next_slot
              : (t.kind & spec::TRIGGER_KIND_FLAG_MARK) ? (thr(mark) && (!(t.kind & spec::TRIGGER_KIND_FLAG_CONFIRM_ORACLE) || thr(oracle))) : thr(oracle);
    if (!fire) return -1;
    bool twap = k8 == spec::TRIGGER_KIND_TWAP; u64 qty = twap ? t.qty / t.slices_left : t.qty;
    int64_t b0 = acc[u].p.base;
    Args a{t.bid, t.limit_px, std::max<u64>(qty, 1), false, !twap, true, 0, 0};
    int r = place(u, a);
    int64_t b1 = acc[u].p.base; u64 filled = (u64)(b1 > b0 ? b1 - b0 : b0 - b1);
    Trig& tr = acc[u].trig[s];
    if (twap) { tr.qty -= std::min(qty, tr.qty); tr.slices_left--; tr.next_slot = slot + t.interval; if (!tr.slices_left) tr = Trig{}; } else tr = Trig{};
    if (r < 0) return -1;
    i128 tip = std::min<u64>(t.tip, spec::MAX_KEEPER_TIP); acc[u].cash -= tip; acc[k].cash += tip; return (long long)filled; }
};
