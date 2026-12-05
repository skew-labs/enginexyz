#include <thread>
// C++ MM bot against devnet (via devnet/rpc_proxy.py): reads the market, quotes 5x2 post-only levels around the
// stored (own-aggregate) oracle price, then replaces them (cancel decoded live orders + new quotes). Prints JSON lines.
#include "solana.hpp"
#include "encode.hpp"
#include <cstdio>
#include <fstream>
#include <map>
#include <sstream>
#include <chrono>
using namespace sol;
static std::map<std::string, std::string> cfg;
static Key K(const char* n) { return b58key(cfg.at(n)); }
static void put(Bytes& b, uint64_t v, int n = 8) { for (int i = 0; i < n; i++) b.push_back(v >> (8 * i)); }
int main(int argc, char** argv) {
  std::ifstream f(argv[1]); std::string k, v; while (f >> k >> v) cfg[k] = v;
  std::ifstream kf(cfg["payer_file"]); std::stringstream ss; ss << kf.rdbuf(); Keypair payer = Keypair::from_json64(ss.str());
  Rpc rpc; rpc.port = cfg["rpc_port"]; rpc.polls = 75; rpc.poll_us = 400000; rpc.read_commit = "processed";
  Key pid = K("program"), mkt = K("market"), usr = K("mm_user"), bsh = K("bid_shard"), ash = K("ask_shard"), orc = K("oracle");
  int rounds = std::stoi(cfg["rounds"]);
  auto opt = [&](const char* k, uint64_t d) { return cfg.count(k) ? std::stoull(cfg[k]) : d; };
  const uint64_t OFF = opt("off_ticks", 2), STEP = opt("step_ticks", 3), QTY = opt("qty", 50);
  auto m = rpc.account(mkt); auto dm = decode_market(m.data(), m.size());
  Meta P{payer.pub, true, true};
  std::vector<Meta> acc{P, {usr, false, true}, {mkt, false, false}, {bsh, false, true}, {ash, false, true}};
  for (int r = 0; r < rounds; r++) { try {
    std::vector<DecodedOrder> live;
    for (Key sk : {bsh, ash}) { auto a = rpc.account(sk); auto ds = decode_shard(a.data(), a.size()); for (auto o : ds.orders) if (o.owner == usr) { o.band = ds.side; live.push_back(o); } }
    m = rpc.account(mkt); dm = decode_market(m.data(), m.size());
    // quotes only inside the market's shard ranges (one 1000-tick shard per side); an oracle of 0 means never cranked -> crank only
    const uint64_t LO = opt("shard_lo", 0), W = opt("shard_width", 1000);
    std::vector<std::pair<int, uint64_t>> qs;
    if (dm.oracle_px > OFF + STEP * 4) for (int l = 0; l < 5; l++) for (int s = 0; s < 2; s++) {
      uint64_t px = s == 0 ? dm.oracle_px - OFF - STEP * l : dm.oracle_px + OFF + STEP * l;
      if (!cfg.count("shard_lo") || (px >= LO && px < LO + W)) qs.push_back({s, px}); }
    Bytes b{(uint8_t)spec::IX_BATCH, 0, 0, (uint8_t)live.size(), (uint8_t)qs.size()};
    for (auto& c : live) { put(b, c.id); b.push_back((uint8_t)c.band); /* side of the shard it was decoded from (devnet bug fix) */ put(b, c.price); }
    uint64_t exp = rpc.slot() + 3000;
    for (auto& [s, px] : qs) {
      Args a{s == 0, px, QTY, true, false, false, exp, 300};
      uint8_t it[spec::PLACE_ITEM_SIZE]; enc::place(it, a); b.insert(b.end(), it, it + spec::PLACE_ITEM_SIZE); }
    // Fix found on devnet: quotes were rejected with Stale (4) once the last update_oracle crank was > max_staleness
    // slots old. The bot now cranks update_oracle (permissionless, own-aggregate oracle account) in the same tx as its quotes.
    Ix crank{pid, {{mkt, false, true}, {orc, false, false}, {bsh, false, false}, {ash, false, false}}, {(uint8_t)spec::IX_SET_ORACLE}};
    auto msg = build_message(payer.pub, {set_cu_limit(100000), set_cu_price(1000), crank, Ix{pid, acc, b}}, rpc.blockhash());
    uint64_t s0 = rpc.slot(); auto t0 = std::chrono::steady_clock::now(); std::string sig; try { sig = rpc.send(sign_tx(msg, {&payer})); } catch (std::exception& ex) { if (!cfg.count("sleep_ms")) throw; std::string w = ex.what(); auto q = w.find("custom program error: 0x"); std::string code = q == std::string::npos ? (w.find("429") != std::string::npos ? "rate_limited" : "other") : w.substr(q + 22, 6);
      printf("{\"replace_rejected\":\"%s\"}\n", code.c_str()); fflush(stdout); if (code == "other") fprintf(stderr, "send rejected: %.300s\n", w.c_str()); std::this_thread::sleep_for(std::chrono::seconds(10 + rand() % 10)); continue; }
    long long cu = rpc.confirm_cu(sig); double ms = std::chrono::duration<double, std::milli>(std::chrono::steady_clock::now() - t0).count();
    printf("{\"label\":\"%s\",\"sig\":\"%s\",\"cu\":%lld,\"ms\":%.0f,\"send_slot\":%llu,\"oracle_px\":%llu}\n", live.empty() ? "C++ MM crank+batch place 10 (5 bid + 5 ask)" : "C++ MM crank+batch replace (cancel 10 + place 10)",
           sig.c_str(), cu, ms, (unsigned long long)s0, (unsigned long long)dm.oracle_px);
    fflush(stdout); if (cu < 0) { if (cfg.count("sleep_ms")) { std::this_thread::sleep_for(std::chrono::seconds(10 + rand() % 10)); continue; } return 1; }
    // regression check for the leaked-order bug: exactly the 10 new quotes rest after each round
    int n = 0; for (Key sk : {bsh, ash}) { auto a = rpc.account(sk); auto ds = decode_shard(a.data(), a.size()); for (auto& o : ds.orders) n += o.owner == usr; }
    printf("{\"mm_resting_orders\":%d}\n", n); fflush(stdout); if (n > 10) { puts("LEAKED ORDERS"); return 1; }
    printf("{\"quoted_levels\":%zu}\n", qs.size()); fflush(stdout);
    if (cfg.count("sleep_ms")) std::this_thread::sleep_for(std::chrono::milliseconds(std::stoi(cfg["sleep_ms"])));
  } catch (std::exception& ex) { if (!cfg.count("sleep_ms")) throw; fprintf(stderr, "round error (rpc), backing off: %.160s\n", ex.what()); std::this_thread::sleep_for(std::chrono::seconds(15 + rand() % 15)); } }
}
