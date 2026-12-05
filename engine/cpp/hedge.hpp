// Atomic spot legs for the MM: a minimal JSON reader, Jupiter swap API client (HTTPS via curl), v0 messages with address
// lookup tables, and one-transaction hedges: [compute budget] + [our perp legs] + [swap setup/swap/cleanup] + [assert_state].
// If any leg falls short (swap slippage, partial perp fill), assert_state fails and Solana reverts every leg.
#pragma once
#include "solana.hpp"
#include <cstdio>
#include <map>
#include <memory>
namespace hedge {
using namespace sol;
// ---- JSON ----
struct J { enum T { NUL, BOOL, NUM, STR, ARR, OBJ } t = NUL; bool b = false; std::string s; std::vector<J> a; std::vector<std::pair<std::string, J>> o;
  const J& operator[](const std::string& k) const { static J nul; for (auto& [kk, v] : o) if (kk == k) return v; return nul; }
  const J& operator[](size_t i) const { static J nul; return i < a.size() ? a[i] : nul; }
  bool has(const std::string& k) const { for (auto& [kk, v] : o) if (kk == k) return true; return false; } };
struct P { const std::string& x; size_t i = 0;
  void ws() { while (i < x.size() && isspace((unsigned char)x[i])) i++; }
  std::string str() { std::string r; i++; while (x[i] != '"') { if (x[i] == '\\') { i++; char c = x[i]; if (c == 'n') r += '\n'; else if (c == 'u') { r += '?'; i += 4; } else r += c; } else r += x[i]; i++; } i++; return r; }
  J val() { ws(); J v; char c = x[i];
    if (c == '{') { v.t = J::OBJ; i++; ws(); if (x[i] == '}') { i++; return v; } for (;;) { ws(); auto k = str(); ws(); i++; v.o.push_back({k, val()}); ws(); if (x[i++] == '}') break; } }
    else if (c == '[') { v.t = J::ARR; i++; ws(); if (x[i] == ']') { i++; return v; } for (;;) { v.a.push_back(val()); ws(); if (x[i++] == ']') break; } }
    else if (c == '"') { v.t = J::STR; v.s = str(); }
    else if (x.compare(i, 4, "true") == 0) { v.t = J::BOOL; v.b = true; i += 4; } else if (x.compare(i, 5, "false") == 0) { v.t = J::BOOL; i += 5; }
    else if (x.compare(i, 4, "null") == 0) { i += 4; }
    else { v.t = J::NUM; size_t s = i; while (i < x.size() && (isdigit((unsigned char)x[i]) || strchr("+-.eE", x[i]))) i++; v.s = x.substr(s, i - s); }
    return v; } };
inline J parse(const std::string& s) { P p{s}; return p.val(); }
inline std::string jstr(const std::string& s) { std::string r = "\""; for (char c : s) { if (c == '"' || c == '\\') r += '\\'; r += c; } return r + "\""; }
inline std::string dump(const J& v) {
  switch (v.t) { case J::NUL: return "null"; case J::BOOL: return v.b ? "true" : "false"; case J::NUM: return v.s; case J::STR: return jstr(v.s);
    case J::ARR: { std::string r = "["; for (size_t i = 0; i < v.a.size(); i++) r += (i ? "," : "") + dump(v.a[i]); return r + "]"; }
    case J::OBJ: { std::string r = "{"; for (size_t i = 0; i < v.o.size(); i++) r += (i ? "," : "") + jstr(v.o[i].first) + ":" + dump(v.o[i].second); return r + "}"; } }
  return "null"; }
// ---- HTTPS via curl (keeps the bot free of a TLS stack) ----
inline std::string http(const std::string& url, const std::string& post = "") {
  std::string cmd = "curl -sS --max-time 5 ";
  std::string tmp;
  if (!post.empty()) { tmp = "/tmp/hedge_body_" + std::to_string(getpid()) + ".json"; FILE* f = fopen(tmp.c_str(), "w"); fwrite(post.data(), 1, post.size(), f); fclose(f);
    cmd += "-H 'Content-Type: application/json' --data @" + tmp + " "; }
  cmd += "'" + url + "'";
  std::unique_ptr<FILE, int (*)(FILE*)> p(popen(cmd.c_str(), "r"), pclose); if (!p) throw std::runtime_error("curl");
  std::string out; char buf[8192]; size_t n; while ((n = fread(buf, 1, sizeof buf, p.get())) > 0) out.append(buf, n);
  if (!tmp.empty()) remove(tmp.c_str()); return out; }
inline Ix ix_from(const J& j) { Ix x; x.program = b58key(j["programId"].s);
  for (auto& a : j["accounts"].a) x.accounts.push_back({b58key(a["pubkey"].s), a["isSigner"].b, a["isWritable"].b}); x.data = b64dec(j["data"].s); return x; }
struct Swap { std::vector<Ix> ixs; std::vector<Key> alts; uint64_t out_min = 0, out = 0; };
/// Jupiter quote + swap-instructions (base = e.g. https://lite-api.jup.ag/swap/v1). Compute-budget instructions are dropped:
/// the caller sets one budget for the whole transaction.
inline Swap jupiter(const std::string& base, const std::string& in_mint, const std::string& out_mint, uint64_t amount, int slippage_bps, const Key& user) {
  auto q = http(base + "/quote?inputMint=" + in_mint + "&outputMint=" + out_mint + "&amount=" + std::to_string(amount) + "&slippageBps=" + std::to_string(slippage_bps));
  J qj = parse(q); if (!qj.has("outAmount")) throw std::runtime_error("quote: " + q.substr(0, 200));
  auto body = std::string("{\"quoteResponse\":") + q + ",\"userPublicKey\":\"" + b58enc(user.data(), 32) + "\",\"wrapAndUnwrapSol\":true}";
  J s = parse(http(base + "/swap-instructions", body)); if (!s.has("swapInstruction")) throw std::runtime_error("swap-instructions failed");
  Swap w; for (auto& x : s["setupInstructions"].a) w.ixs.push_back(ix_from(x)); w.ixs.push_back(ix_from(s["swapInstruction"]));
  if (s["cleanupInstruction"].t == J::OBJ) w.ixs.push_back(ix_from(s["cleanupInstruction"]));
  for (auto& a : s["addressLookupTableAddresses"].a) w.alts.push_back(b58key(a.s));
  w.out = std::stoull(qj["outAmount"].s); w.out_min = std::stoull(qj["otherAmountThreshold"].s); return w; }
// ---- v0 message with address lookup tables ----
struct Alt { Key key; std::vector<Key> addrs; };
inline std::vector<Alt> load_alts(Rpc& rpc, const std::vector<Key>& ks) { std::vector<Alt> out;
  for (auto& k : ks) { Bytes d = rpc.account(k); Alt a{k, {}}; for (size_t o = 56; o + 32 <= d.size(); o += 32) { Key x; memcpy(x.data(), d.data() + o, 32); a.addrs.push_back(x); } out.push_back(a); }
  return out; }
inline Bytes build_v0(const Key& payer, const std::vector<Ix>& ixs, const Key& bh, const std::vector<Alt>& alts) {
  std::vector<Meta> ks{{payer, true, true}}; std::vector<Key> progs;
  auto add = [&](const Meta& m) { for (auto& k : ks) if (k.key == m.key) { k.signer |= m.signer; k.writable |= m.writable; return; } ks.push_back(m); };
  for (auto& ix : ixs) { for (auto& m : ix.accounts) add(m); add({ix.program, false, false}); progs.push_back(ix.program); }
  auto is_prog = [&](const Key& k) { for (auto& p : progs) if (p == k) return true; return false; };
  // non-signer, non-program keys found in a table load through it; the rest stay static
  struct L { size_t t, i; bool w; Key k; }; std::vector<L> look; std::vector<Meta> stat;
  for (auto& k : ks) { bool done = false;
    if (!k.signer && !is_prog(k.key)) for (size_t t = 0; t < alts.size() && !done; t++) for (size_t i = 0; i < alts[t].addrs.size(); i++) if (alts[t].addrs[i] == k.key) { look.push_back({t, i, k.writable, k.key}); done = true; break; }
    if (!done) stat.push_back(k); }
  std::vector<Meta> o; for (int g = 0; g < 4; g++) for (auto& k : stat) { bool s = g < 2, w = g % 2 == 0; if (k.signer == s && k.writable == w) o.push_back(k); }
  for (size_t i = 1; i < o.size(); i++) if (o[i].key == payer) std::swap(o[0], o[i]);
  std::vector<Key> order; for (auto& k : o) order.push_back(k.key);
  for (size_t t = 0; t < alts.size(); t++) for (auto& l : look) if (l.t == t && l.w) order.push_back(l.k);
  for (size_t t = 0; t < alts.size(); t++) for (auto& l : look) if (l.t == t && !l.w) order.push_back(l.k);
  Bytes b{0x80}; uint8_t ns = 0, rs = 0, ru = 0; for (auto& k : o) { if (k.signer) { ns++; if (!k.writable) rs++; } else if (!k.writable) ru++; }
  b.push_back(ns); b.push_back(rs); b.push_back(ru); compact(b, o.size()); for (auto& k : o) b.insert(b.end(), k.key.begin(), k.key.end());
  b.insert(b.end(), bh.begin(), bh.end()); compact(b, ixs.size());
  auto idx = [&](const Key& k) { for (size_t i = 0; i < order.size(); i++) if (order[i] == k) return (uint8_t)i; throw std::runtime_error("v0 idx"); };
  for (auto& ix : ixs) { b.push_back(idx(ix.program)); compact(b, ix.accounts.size()); for (auto& m : ix.accounts) b.push_back(idx(m.key)); compact(b, ix.data.size()); b.insert(b.end(), ix.data.begin(), ix.data.end()); }
  size_t used = 0; for (size_t t = 0; t < alts.size(); t++) for (auto& l : look) if (l.t == t) { used |= (size_t)1 << t; break; }
  size_t nt = 0; for (size_t t = 0; t < alts.size(); t++) if (used >> t & 1) nt++; compact(b, nt);
  for (size_t t = 0; t < alts.size(); t++) { if (!(used >> t & 1)) continue; b.insert(b.end(), alts[t].key.begin(), alts[t].key.end());
    Bytes wi, ri; for (auto& l : look) if (l.t == t) (l.w ? wi : ri).push_back((uint8_t)l.i);
    compact(b, wi.size()); b.insert(b.end(), wi.begin(), wi.end()); compact(b, ri.size()); b.insert(b.end(), ri.begin(), ri.end()); }
  return b; }
// ---- our instructions ----
inline void put(Bytes& b, uint64_t v, int n) { for (int i = 0; i < n; i++) b.push_back((uint8_t)(v >> (8 * i))); }
/// assert_state (IX 71): user position bounds per market, token balance floors, optional equity floor.
inline Ix assert_state(const Key& pid, const Key& user, const std::vector<std::tuple<Key, int64_t, int64_t>>& mk, const std::vector<std::pair<Key, uint64_t>>& tok,
                       int64_t min_eq = INT64_MIN) {
  Ix x{pid, {{user, false, false}}, Bytes{71, (uint8_t)mk.size(), (uint8_t)tok.size()}}; put(x.data, (uint64_t)min_eq, 8);
  for (auto& [k, lo, hi] : mk) { put(x.data, (uint64_t)lo, 8); put(x.data, (uint64_t)hi, 8); x.accounts.push_back({k, false, false}); }
  for (auto& [k, m] : tok) { put(x.data, m, 8); x.accounts.push_back({k, false, false}); }
  return x; }
inline Ix take_fast(const Key& pid, const Key& auth, const Key& user, const Key& market, const Key& fast, const std::vector<Key>& slabs, int side, uint64_t limit, uint64_t qty) {
  Ix x{pid, {{auth, true, false}, {user, false, true}, {market, false, false}, {fast, false, true}}, Bytes{66, (uint8_t)side, 0, (uint8_t)slabs.size()}};
  put(x.data, limit, 8); put(x.data, qty, 8); for (auto& s : slabs) x.accounts.push_back({s, false, false}); return x; }
inline Ix update_oracle(const Key& pid, const Key& market, const Key& oracle) { return {pid, {{market, false, true}, {oracle, false, false}}, Bytes{4}}; }
inline uint64_t token_amount(Rpc& rpc, const Key& acct) { Bytes d = rpc.account(acct); return d.size() >= 72 ? rd<uint64_t>(d.data() + 64) : 0; }
}  // namespace hedge
