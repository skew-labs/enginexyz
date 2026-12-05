// Fast-path market maker (C++): quotes every configured market from one slab with slab_quote (IX 63), around the market's
// on-chain mark (oracle if no mark yet), skewed against inventory (settled position + unsettled FastBook fills).
// Quotes are fire-and-forget (skipPreflight, no confirmation wait): the next refresh overwrites them anyway.
// Locks its quoting margin in auto mode at start (slab_fund amount = target = TARGET) so keepers keep it topped up.
// Pulls all quotes (slab_kill) when any market's oracle is older than stale_slots, and restores them when fresh.
// Config (key value per line): rpc_host rpc_port payer_file program user slab markets(=mkt:fast:idx,...) spread_bps step_bps
// levels size max_pos target period_ms stale_slots. Prints one JSON line per 20 refreshes. Never prints keys.
// Maker protection (optional): peg 1 quotes every ladder as an offset from the oracle, so the quotes follow each oracle update
// with no requote; tol_bps N stops a ladder once the oracle is N bps from the price it was quoted against; inv_cap N stops a
// ladder at N lots of inventory on its side, on chain; fresh_slots N fills the ladders only while the book's signed price is at
// most N slots old (pegged ladders then follow the signed price, not the posted oracle). settle_s N settles this maker's fills itself every N s (no keeper needed).
// Atomic spot hedge (optional): hedge_api (Jupiter swap API base URL), hedges = market:base_mint:quote_mint:base_dec:base_acct:
// quote_acct:px_div:base_baseline,... hedge_lots (net delta that triggers), hedge_slippage_bps. Net delta = perp inventory (lots) +
// spot base held above baseline. One v0 transaction: swap legs + assert_state on the received token balance; short = full revert.
#include "solana.hpp"
#include "hedge.hpp"
#include <chrono>
#include <cmath>
#include <cstdio>
#include <fstream>
#include <map>
#include <sstream>
#include <thread>
using namespace sol;
static std::map<std::string, std::string> cfg;
static std::string C(const char* k, const char* d = nullptr) { auto it = cfg.find(k); if (it != cfg.end()) return it->second; if (d) return d; throw std::runtime_error(std::string("config: ") + k); }
static void put(Bytes& b, uint64_t v, int n) { for (int i = 0; i < n; i++) b.push_back((uint8_t)(v >> (8 * i))); }
struct Mkt { Key market, fast; uint64_t idx; };
// getMultipleAccounts: one base64 blob per key ("" for a missing account), in order.
static std::vector<Bytes> accounts1(Rpc& rpc, const std::vector<Key>& ks);
static std::vector<Bytes> accounts(Rpc& rpc, const std::vector<Key>& ks) {  // RPC takes at most 100 keys per call
  std::vector<Bytes> out;
  for (size_t o = 0; o < ks.size(); o += 100) { auto part = accounts1(rpc, std::vector<Key>(ks.begin() + o, ks.begin() + std::min(ks.size(), o + 100))); out.insert(out.end(), part.begin(), part.end()); }
  return out; }
static std::vector<Bytes> accounts1(Rpc& rpc, const std::vector<Key>& ks) {
  std::string p; for (auto& k : ks) p += (p.empty() ? "\"" : ",\"") + b58enc(k.data(), 32) + "\"";
  auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"getMultipleAccounts","params":[[)" + p + R"(],{"encoding":"base64","commitment":"processed"}]})");
  auto v = r.find("\"value\":["); if (v == std::string::npos) throw std::runtime_error("getMultipleAccounts: " + r.substr(0, 200));
  std::vector<Bytes> out; size_t pos = v + 9;
  for (size_t i = 0; i < ks.size(); i++) {
    while (pos < r.size() && (r[pos] == ',' || r[pos] == ' ')) pos++;
    if (r.compare(pos, 4, "null") == 0) { out.push_back({}); pos += 4; continue; }
    auto d = r.find("\"data\":[\"", pos); auto e = r.find('"', d + 9); out.push_back(b64dec(r.substr(d + 9, e - d - 9)));
    int depth = 0; for (pos = r.rfind('{', d); pos < r.size(); pos++) { if (r[pos] == '{') depth++; else if (r[pos] == '}' && --depth == 0) { pos++; break; } } }
  return out; }
static std::string send_fast(Rpc& rpc, const Bytes& tx) {
  auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"sendTransaction","params":[")" + b64enc(tx) + R"(",{"encoding":"base64","skipPreflight":true,"maxRetries":0}]})");
  return Rpc::field(r, "result"); }
int main(int argc, char** argv) {
  if (argc < 2) { fprintf(stderr, "usage: fast_mm <config>\n"); return 2; }
  std::ifstream f(argv[1]); std::string k, v; while (f >> k >> v) cfg[k] = v;
  std::ifstream kf(C("payer_file")); std::stringstream ss; ss << kf.rdbuf(); Keypair me = Keypair::from_json64(ss.str());
  Rpc rpc; rpc.host = C("rpc_host", "127.0.0.1"); rpc.port = C("rpc_port", "8899"); rpc.read_commit = "processed";
  Key pid = b58key(C("program")), user = b58key(C("user")), slab = b58key(C("slab"));
  std::vector<Mkt> mk; { std::stringstream ms(C("markets")); std::string it;
    while (std::getline(ms, it, ',')) { auto a = it.find(':'), b = it.find(':', a + 1); mk.push_back({b58key(it.substr(0, a)), b58key(it.substr(a + 1, b - a - 1)), std::stoull(it.substr(b + 1))}); } }
  const double SPREAD = std::stod(C("spread_bps", "5")) / 1e4, STEP = std::stod(C("step_bps", "3")) / 1e4;
  const int LEVELS = std::stoi(C("levels", "4")); const int64_t SIZE = std::stoll(C("size", "1000")), MAXP = std::stoll(C("max_pos", "50000"));
  const int64_t TARGET = std::stoll(C("target", "0")); const int PERIOD = std::stoi(C("period_ms", "400")); const uint64_t STALE = std::stoull(C("stale_slots", "40"));
  // the oracle's publish time (not just the slot of the last update_oracle, which anyone can refresh with the same price)
  const int64_t STALE_S = std::stoll(C("stale_secs", "15"));
  const bool PEG = C("peg", "0") == "1"; const uint32_t TOL = (uint32_t)std::stoul(C("tol_bps", "0")), INVCAP0 = (uint32_t)std::stoul(C("inv_cap", "0"));
  // the on-chain inventory cap is the hard one (quotes stop at it whatever this process sees): default = max_pos
  const uint32_t INVCAP = INVCAP0 ? INVCAP0 : (uint32_t)std::min<int64_t>(MAXP, 0xffffffffll);
  const uint32_t FRESH = (uint32_t)std::stoul(C("fresh_slots", "0"));
  const int SETTLE_S = std::stoi(C("settle_s", "0")); auto settled_t = std::chrono::steady_clock::now();
  Meta ME{me.pub, true, true};
  auto build = [&](const std::vector<Ix>& ixs, const Key& bh) { return sign_tx(build_message(me.pub, ixs, bh), {&me}); };
  std::vector<bool> funded(mk.size(), false);
  if (TARGET > 0) { std::vector<Key> fk; for (auto& m : mk) fk.push_back(m.fast); auto fa = accounts(rpc, fk);  // skip books where our margin is already there
    for (size_t i = 0; i < mk.size(); i++) { const Bytes& d = fa[i]; if (d.size() < 2000) continue; uint64_t nm = rd<uint64_t>(d.data() + 48);
      for (uint64_t j = 0; j < nm && j < 8; j++) { Key uk; memcpy(uk.data(), d.data() + 80 + j * 112 + 32, 32); if (uk == user && rd<int64_t>(d.data() + 80 + j * 112 + 64) > 0) funded[i] = true; } } }
  if (TARGET > 0) for (size_t mi = 0; mi < mk.size(); mi++) { auto& m = mk[mi]; if (funded[mi]) continue;  // lock the target now; an error just means it is already locked
    Bytes d{64}; put(d, (uint64_t)TARGET, 8); put(d, (uint64_t)TARGET, 8);
    std::vector<Meta> acc{ME, {user, false, true}, {m.market, false, false}, {m.fast, false, true}};
    // no other markets: at start the account holds no positions, and 50 extra keys would not fit in a transaction
    try { auto bh = rpc.blockhash(); auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"sendTransaction","params":[")" + b64enc(build({set_cu_limit(80000), {pid, acc, d}}, bh)) + R"(",{"encoding":"base64","preflightCommitment":"processed"}]})");
      printf("{\"fund\":\"%s\"}\n", Rpc::field(r, "result").empty() ? "skipped" : "ok"); fflush(stdout); } catch (std::exception& e) { fprintf(stderr, "fund: %s\n", e.what()); } }
  struct H { Key market; std::string base_mint, quote_mint; int base_dec; Key base_acct, quote_acct; uint64_t px_div; uint64_t baseline; std::chrono::steady_clock::time_point last; };
  std::vector<H> hs; { std::stringstream hss(C("hedges", "")); std::string it;
    while (std::getline(hss, it, ',')) { std::vector<std::string> f; std::stringstream fs(it); std::string x; while (std::getline(fs, x, ':')) f.push_back(x);
      if (f.size() == 8) hs.push_back({b58key(f[0]), f[1], f[2], std::stoi(f[3]), b58key(f[4]), b58key(f[5]), std::stoull(f[6]), std::stoull(f[7]), {}}); } }
  const int64_t HEDGE_LOTS = std::stoll(C("hedge_lots", "0")); const int SLIP = std::stoi(C("hedge_slippage_bps", "50")); const std::string API = C("hedge_api", "");
  long hedges_ok = 0, hedges_reverted = 0;
  // one atomic hedge: swap |delta| and require the received token balance, else the whole transaction reverts
  auto hedge_once = [&](H& h, int64_t net_lots) {
    double per_lot = 100.0 / (double)h.px_div * std::pow(10.0, h.base_dec);  // base token units per lot
    uint64_t base_amt = (uint64_t)std::llround(std::fabs((double)net_lots) * per_lot); if (!base_amt) return;
    bool sell_base = net_lots > 0;
    uint64_t amount = base_amt;
    if (!sell_base) {  // buying base: size the quote input from a reverse quote of the base amount
      auto q = hedge::parse(hedge::http(API + "/quote?inputMint=" + h.base_mint + "&outputMint=" + h.quote_mint + "&amount=" + std::to_string(base_amt) + "&slippageBps=" + std::to_string(SLIP)));
      amount = (uint64_t)(std::stoull(q["outAmount"].s) * (1.0 + SLIP / 1e4)); }
    auto w = hedge::jupiter(API, sell_base ? h.base_mint : h.quote_mint, sell_base ? h.quote_mint : h.base_mint, amount, SLIP, me.pub);
    Key recv = sell_base ? h.quote_acct : h.base_acct; uint64_t before = hedge::token_amount(rpc, recv);
    std::vector<Ix> ixs{set_cu_limit(1'000'000), set_cu_price(std::stoull(C("cu_price", "1000")))};
    for (auto& x : w.ixs) ixs.push_back(x);
    ixs.push_back(hedge::assert_state(pid, user, {}, {{recv, before + w.out_min}}));
    auto alts = hedge::load_alts(rpc, w.alts); Key hb = rpc.blockhash();
    Bytes tx = sign_tx(hedge::build_v0(me.pub, ixs, hb, alts), {&me});
    auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"sendTransaction","params":[")" + b64enc(tx) + R"(",{"encoding":"base64","preflightCommitment":"processed"}]})");
    bool ok = !Rpc::field(r, "result").empty(); if (ok) { auto sig = Rpc::field(r, "result"); ok = rpc.confirm_cu(sig) >= 0; }
    (ok ? hedges_ok : hedges_reverted)++;
    printf("{\"hedge\":\"%s\",\"net_lots\":%lld,\"amount\":%llu,\"min_out\":%llu}\n", ok ? "done" : "reverted", (long long)net_lots, (unsigned long long)amount, (unsigned long long)w.out_min); fflush(stdout); };
  Key bh = rpc.blockhash(); auto bh_t = std::chrono::steady_clock::now(); bool killed = false; long n = 0, sent = 0, errs = 0;
  for (;;) { auto t0 = std::chrono::steady_clock::now();
    try {
      if (t0 - bh_t > std::chrono::seconds(1)) { bh = rpc.blockhash(); bh_t = t0; }
      std::vector<Key> ks; for (auto& m : mk) ks.push_back(m.market); for (auto& m : mk) ks.push_back(m.fast); ks.push_back(slab); ks.push_back(user);
      auto a = accounts(rpc, ks); uint64_t slot = rpc.slot(); const Bytes& u = a.back(); const Bytes& sd = a[a.size() - 2]; bool stale = false;
      const int64_t now_s = (int64_t)std::chrono::duration_cast<std::chrono::seconds>(std::chrono::system_clock::now().time_since_epoch()).count();
      const bool slab_killed = sd.size() >= 96 && rd<uint64_t>(sd.data() + 88) != 0;
      std::vector<std::array<uint8_t, 10>> items, sets;  // ladder settings go first in a slab_quote
      auto item = [](uint16_t ix, uint32_t a, uint32_t b) { std::array<uint8_t, 10> it{}; memcpy(it.data(), &ix, 2); memcpy(it.data() + 2, &a, 4); memcpy(it.data() + 6, &b, 4); return it; };
      for (size_t i = 0; i < mk.size(); i++) {
        const Bytes& md = a[i]; const Bytes& fd = a[mk.size() + i]; if (md.size() < 832 || fd.size() < 2000 || u.size() < 2048) { stale = true; break; }
        // stale: below the market's own limit (half of it at most), by slot and by the price's publish time
        uint64_t oslot = rd<uint64_t>(md.data() + 296), mlim = rd<uint64_t>(md.data() + 232); int64_t ots = rd<int64_t>(md.data() + 376);
        uint64_t lim = std::min<uint64_t>(STALE, mlim ? mlim / 2 : STALE);
        if (slot > oslot + lim || now_s - ots > STALE_S) { stale = true; break; }
        // quotes are centred on the oracle, never on the book-driven mark (a dust order can't walk the maker)
        const uint64_t orc = rd<uint64_t>(md.data() + 280); const uint64_t mid = orc; if (!orc) { stale = true; break; }
        for (int side = 0; side < 2; side++) { uint16_t lad = (uint16_t)(mk[i].idx << 1 | side);
          sets.push_back(item(0xC000 | lad, INVCAP, (PEG ? 1 : 0) | FRESH << 8));  // always: a ladder left pegged by an earlier run would misread fixed prices
          if (TOL) sets.push_back(item(0x8000 | lad, (uint32_t)orc, TOL)); }
        int64_t inv = 0;
        for (int p = 0; p < 16; p++) { const uint8_t* q = u.data() + 96 + p * 96; Key mkk; memcpy(mkk.data(), q, 32);
          if (mkk == Key{}) break; if (mkk == mk[i].market) inv += rd<int64_t>(q + 32); }
        uint64_t nm = rd<uint64_t>(fd.data() + 48);
        for (uint64_t j = 0; j < nm && j < 8; j++) { const uint8_t* q = fd.data() + 80 + j * 112; Key uk; memcpy(uk.data(), q + 32, 32); if (uk == user) inv += rd<int64_t>(q + 80); }
        for (auto& h : hs) if (h.market == mk[i].market && HEDGE_LOTS > 0 && !API.empty() && t0 - h.last > std::chrono::seconds(10)) {
          double per_lot = 100.0 / (double)h.px_div * std::pow(10.0, h.base_dec);
          int64_t spot_lots = (int64_t)std::llround(((double)hedge::token_amount(rpc, h.base_acct) - (double)h.baseline) / per_lot);
          int64_t net = inv + spot_lots;
          if (std::llabs(net) > HEDGE_LOTS) { h.last = t0; try { hedge_once(h, net); } catch (std::exception& e) { hedges_reverted++; fprintf(stderr, "hedge: %s\n", e.what()); } } }
        double skew = -(double)inv / (double)MAXP * SPREAD;
        for (int side = 0; side < 2; side++) { int64_t room = std::max<int64_t>(0, side == 0 ? MAXP - inv : MAXP + inv);  // max_pos is a hard cap across levels
         for (int l = 0; l < LEVELS; l++) {
          double off = SPREAD / 2 + STEP * l; double px = (double)mid * (1 + skew + (side ? off : -off));
          int64_t qty = std::min<int64_t>(SIZE, room); room -= qty;
          uint16_t ix = (uint16_t)(mk[i].idx << 4 | side << 3 | l);
          uint32_t p32 = PEG ? (uint32_t)(std::llround(px) - (int64_t)orc + (1ll << 31)) : (uint32_t)std::max(1.0, std::llround(px) * 1.0);
          items.push_back(item(ix, p32, (uint32_t)qty)); } } }
      items.insert(items.begin(), sets.begin(), sets.end());
      // the kill switch follows the slab's on-chain flag, not a local belief: a dropped kill / un-kill is simply sent again
      if (stale) { if (!slab_killed || !killed) { send_fast(rpc, build({{pid, {ME, {slab, false, true}}, Bytes{67, 1}}}, bh)); if (!killed) { printf("{\"event\":\"oracle stale, quotes off\"}\n"); fflush(stdout); } killed = true; } }
      else {
        if (slab_killed || killed) { send_fast(rpc, build({{pid, {ME, {slab, false, true}}, Bytes{67, 0}}}, bh)); killed = false; }
        for (size_t o = 0; o < items.size(); o += 90) { Bytes d{63}; for (size_t j = o; j < std::min(items.size(), o + 90); j++) d.insert(d.end(), items[j].begin(), items[j].end());
          uint32_t lim = 1500 + 60 * (uint32_t)(std::min(items.size(), o + 90) - o); auto sig = send_fast(rpc, build({set_cu_limit(lim), {pid, {ME, {slab, false, true}}, d}}, bh)); if (sig.empty()) errs++; else sent++; }
        if (SETTLE_S > 0 && t0 - settled_t > std::chrono::seconds(SETTLE_S)) { settled_t = t0;
          std::vector<Key> held;  // funding settles across every market the account holds (only those: keeps the tx small)
          for (int p = 0; p < 16; p++) { const uint8_t* q = u.data() + 96 + p * 96; Key mkk; memcpy(mkk.data(), q, 32); if (mkk == Key{}) continue; held.push_back(mkk); }
          for (auto& m : mk) { std::vector<Meta> acc{{user, false, true}, {m.market, false, false}, {m.fast, false, true}};
            for (auto& o : held) if (!(o == m.market)) acc.push_back({o, false, false});
            send_fast(rpc, build({set_cu_limit(120000), {pid, acc, Bytes{65}}}, bh)); } }
        if (++n % 20 == 0) { printf("{\"refresh\":%ld,\"quotes\":%zu,\"tx_sent\":%ld,\"send_err\":%ld,\"hedges\":%ld,\"hedges_reverted\":%ld}\n", n, items.size(), sent, errs, hedges_ok, hedges_reverted); fflush(stdout); } }
    } catch (std::exception& e) { fprintf(stderr, "err %s\n", e.what()); errs++; std::this_thread::sleep_for(std::chrono::seconds(1)); }
    auto el = std::chrono::steady_clock::now() - t0; auto w = std::chrono::milliseconds(PERIOD) - std::chrono::duration_cast<std::chrono::milliseconds>(el);
    if (w.count() > 0) std::this_thread::sleep_for(w); }
}
