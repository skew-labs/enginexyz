// Minimal Solana client pieces for the MM bot: base58/base64, ed25519 (OpenSSL), legacy tx builder,
// JSON-RPC over plain HTTP (test-validator), and zero-copy account decoders driven by perp_spec.hpp.
#pragma once
#include <algorithm>
#include "perp_spec.hpp"
#include <openssl/evp.h>
#include <array>
#include <cstdint>
#include <cstring>
#include <string>
#include <vector>
#include <stdexcept>
#include <sys/socket.h>
#include <netdb.h>
#include <unistd.h>
namespace sol {
using Key = std::array<uint8_t, 32>;
using Bytes = std::vector<uint8_t>;
static const char* B58 = "123456789ABCDEFGHJKLMNPQRSTUVWXYZabcdefghijkmnopqrstuvwxyz";
inline std::string b58enc(const uint8_t* d, size_t n) {
  std::vector<uint8_t> t(n * 138 / 100 + 1); size_t len = 0; size_t z = 0; while (z < n && d[z] == 0) z++;
  for (size_t i = z; i < n; i++) { int c = d[i]; for (size_t j = 0; j < len; j++) { c += t[j] * 256; t[j] = c % 58; c /= 58; } while (c) { t[len++] = c % 58; c /= 58; } }
  std::string s(z, '1'); for (size_t i = 0; i < len; i++) s += B58[t[len - 1 - i]]; return s; }
inline Key b58key(const std::string& s) {
  std::vector<uint8_t> t; size_t z = 0; while (z < s.size() && s[z] == '1') z++;
  for (char ch : s) { const char* p = strchr(B58, ch); if (!p) throw std::runtime_error("b58"); int c = p - B58;
    for (auto& b : t) { c += b * 58; b = c & 255; c >>= 8; } while (c) { t.push_back(c & 255); c >>= 8; } }
  Bytes out(z, 0); out.insert(out.end(), t.rbegin(), t.rend()); if (out.size() != 32) throw std::runtime_error("key len");
  Key k; memcpy(k.data(), out.data(), 32); return k; }
inline std::string b64enc(const Bytes& d) { std::string o((d.size() + 2) / 3 * 4, 0); int n = EVP_EncodeBlock((uint8_t*)o.data(), d.data(), d.size()); o.resize(n); return o; }
inline Bytes b64dec(const std::string& s) { Bytes o(s.size() * 3 / 4 + 3); int n = EVP_DecodeBlock(o.data(), (const uint8_t*)s.data(), s.size());
  if (n < 0) throw std::runtime_error("b64"); size_t pad = 0; for (size_t i = s.size(); i > 0 && s[i - 1] == '='; i--) pad++; o.resize(n - pad); return o; }

struct Keypair { Key secret, pub; EVP_PKEY* pk = nullptr;
  static Keypair from_json64(const std::string& js) { // solana-keygen file: [64 bytes]
    Keypair k; std::vector<int> v; int cur = -1; for (char c : js) { if (isdigit(c)) cur = (cur < 0 ? 0 : cur * 10) + (c - '0'); else if (cur >= 0) { v.push_back(cur); cur = -1; } }
    if (v.size() != 64) throw std::runtime_error("keypair"); for (int i = 0; i < 32; i++) { k.secret[i] = v[i]; k.pub[i] = v[32 + i]; }
    k.pk = EVP_PKEY_new_raw_private_key(EVP_PKEY_ED25519, nullptr, k.secret.data(), 32); return k; }
  std::array<uint8_t, 64> sign(const Bytes& m) const { std::array<uint8_t, 64> s; size_t sl = 64; EVP_MD_CTX* c = EVP_MD_CTX_new();
    EVP_DigestSignInit(c, nullptr, nullptr, nullptr, pk); EVP_DigestSign(c, s.data(), &sl, m.data(), m.size()); EVP_MD_CTX_free(c); return s; }
};
struct Meta { Key key; bool signer, writable; };
struct Ix { Key program; std::vector<Meta> accounts; Bytes data; };
inline void compact(Bytes& b, size_t n) { do { uint8_t x = n & 0x7f; n >>= 7; if (n) x |= 0x80; b.push_back(x); } while (n); }
// Legacy message, single fee payer = first signer.
inline Bytes build_message(const Key& payer, const std::vector<Ix>& ixs, const Key& blockhash) {
  std::vector<Meta> ks{{payer, true, true}};
  auto add = [&](const Meta& m) { for (auto& k : ks) if (k.key == m.key) { k.signer |= m.signer; k.writable |= m.writable; return; } ks.push_back(m); };
  for (auto& ix : ixs) { for (auto& m : ix.accounts) add(m); add({ix.program, false, false}); }
  std::vector<Meta> o; for (int g = 0; g < 4; g++) for (auto& k : ks) { bool s = g < 2, w = g % 2 == 0; if (k.signer == s && k.writable == w) o.push_back(k); }
  for (size_t i = 1; i < o.size(); i++) if (o[i].key == payer) std::swap(o[0], o[i]);
  Bytes b; uint8_t ns = 0, rs = 0, ru = 0; for (auto& k : o) { if (k.signer) { ns++; if (!k.writable) rs++; } else if (!k.writable) ru++; }
  b.push_back(ns); b.push_back(rs); b.push_back(ru); compact(b, o.size()); for (auto& k : o) b.insert(b.end(), k.key.begin(), k.key.end());
  b.insert(b.end(), blockhash.begin(), blockhash.end()); compact(b, ixs.size());
  auto idx = [&](const Key& k) { for (size_t i = 0; i < o.size(); i++) if (o[i].key == k) return (uint8_t)i; throw std::runtime_error("idx"); };
  for (auto& ix : ixs) { b.push_back(idx(ix.program)); compact(b, ix.accounts.size()); for (auto& m : ix.accounts) b.push_back(idx(m.key)); compact(b, ix.data.size()); b.insert(b.end(), ix.data.begin(), ix.data.end()); }
  return b; }
inline Bytes sign_tx(const Bytes& msg, const std::vector<const Keypair*>& signers) {
  Bytes t; compact(t, signers.size()); for (auto* s : signers) { auto sg = s->sign(msg); t.insert(t.end(), sg.begin(), sg.end()); } t.insert(t.end(), msg.begin(), msg.end()); return t; }

// --- JSON-RPC (plain HTTP/1.1, localhost test-validator) ---
struct Rpc { std::string host = "127.0.0.1", port = "8899"; int polls = 200; useconds_t poll_us = 20000; std::string read_commit = "confirmed";
  std::string call(const std::string& body) {
    addrinfo h{}, *r; h.ai_socktype = SOCK_STREAM; if (getaddrinfo(host.c_str(), port.c_str(), &h, &r)) throw std::runtime_error("dns");
    int fd = socket(r->ai_family, SOCK_STREAM, 0); if (connect(fd, r->ai_addr, r->ai_addrlen)) { freeaddrinfo(r); close(fd); throw std::runtime_error("connect"); } freeaddrinfo(r);
    std::string req = "POST / HTTP/1.1\r\nHost: " + host + "\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: " + std::to_string(body.size()) + "\r\n\r\n" + body;
    for (size_t o = 0; o < req.size();) o += write(fd, req.data() + o, req.size() - o);
    std::string resp; char buf[65536]; ssize_t n; while ((n = read(fd, buf, sizeof buf)) > 0) resp.append(buf, n); close(fd);
    auto p = resp.find("\r\n\r\n"); return p == std::string::npos ? resp : resp.substr(p + 4); }
  static std::string field(const std::string& js, const std::string& k) { // crude: first "k":value
    auto p = js.find("\"" + k + "\""); if (p == std::string::npos) return ""; p = js.find(':', p) + 1; while (js[p] == ' ') p++;
    if (js[p] == '"') { auto e = js.find('"', p + 1); return js.substr(p + 1, e - p - 1); }
    if (js[p] == '[') { auto q = js.find('"', p); auto e = js.find('"', q + 1); return js.substr(q + 1, e - q - 1); }
    auto e = js.find_first_of(",}]", p); return js.substr(p, e - p); }
  Key blockhash() { return b58key(field(call(R"({"jsonrpc":"2.0","id":1,"method":"getLatestBlockhash","params":[{"commitment":"confirmed"}]})"), "blockhash")); }
  std::string send(const Bytes& tx) { auto r = call(R"({"jsonrpc":"2.0","id":1,"method":"sendTransaction","params":[")" + b64enc(tx) + R"(",{"encoding":"base64","preflightCommitment":"confirmed"}]})");
    auto s = field(r, "result"); if (s.empty()) throw std::runtime_error("send failed: " + r); return s; }
  // returns computeUnitsConsumed once confirmed (polls), or -1 on tx error
  long long confirm_cu(const std::string& sig) {
    for (int i = 0; i < polls; i++) { usleep(poll_us);
      auto r = call(R"({"jsonrpc":"2.0","id":1,"method":"getTransaction","params":[")" + sig + R"(",{"commitment":"confirmed","encoding":"json","maxSupportedTransactionVersion":0}]})");
      if (r.find("\"result\":null") != std::string::npos) continue;
      if (Rpc::field(r, "err") != "null") return -1;
      return std::stoll(field(r, "computeUnitsConsumed")); }
    throw std::runtime_error("timeout"); }
  Bytes account(const Key& k) { auto r = call(R"({"jsonrpc":"2.0","id":1,"method":"getAccountInfo","params":[")" + b58enc(k.data(), 32) + R"(",{"encoding":"base64","commitment":")" + read_commit + R"("}]})");
    if (r.find("\"data\"") == std::string::npos) throw std::runtime_error("account read failed"); return b64dec(field(r, "data")); }
  uint64_t slot() { return std::stoull(field(call(R"({"jsonrpc":"2.0","id":1,"method":"getSlot","params":[{"commitment":"confirmed"}]})"), "result")); }
};

// --- send with retry / resubmit ---
// Rebroadcasts the same signed tx (same signature => idempotent) every `rebroadcast_ms` until confirmed; if the send
// is rejected (e.g. blockhash not found / expired) or the blockhash stops being valid, rebuilds with a fresh blockhash
// (new signature) up to `max_rebuilds` times. Returns {signature, CU, attempts}; CU = -1 on a program error.
struct SendResult { std::string sig; long long cu; int sends, rebuilds; };
inline bool blockhash_valid(Rpc& rpc, const Key& bh) {
  auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"isBlockhashValid","params":[")" + b58enc(bh.data(), 32) + R"(",{"commitment":"processed"}]})");
  return r.find("\"value\":true") != std::string::npos; }
template <class Build> SendResult send_with_retry(Rpc& rpc, Build build, int max_rebuilds = 3, int rebroadcast_ms = 400, int timeout_ms = 30000,
                                                  const Key* first_blockhash = nullptr) {
  SendResult out{"", -1, 0, 0};
  for (int rb = 0; rb <= max_rebuilds; rb++) {
    Key bh = (rb == 0 && first_blockhash) ? *first_blockhash : rpc.blockhash();
    Bytes tx = build(bh); std::string b64 = b64enc(tx);
    auto snd = [&]() { out.sends++; auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"sendTransaction","params":[")" + b64 + R"(",{"encoding":"base64","skipPreflight":true,"maxRetries":0}]})");
      return Rpc::field(r, "result"); };
    std::string sig = snd(); if (sig.empty()) { out.rebuilds++; continue; }
    out.sig = sig;
    for (int t = 0; t < timeout_ms; t += 20) { usleep(20000);
      auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"getSignatureStatuses","params":[[")" + sig + R"("]]})");
      if (r.find("\"confirmationStatus\":\"confirmed\"") != std::string::npos || r.find("\"confirmationStatus\":\"finalized\"") != std::string::npos) {
        out.cu = rpc.confirm_cu(sig); return out; }
      if (t % rebroadcast_ms == 0 && t) { if (!blockhash_valid(rpc, bh)) break; snd(); } }
    out.rebuilds++;
  }
  throw std::runtime_error("send_with_retry: not confirmed");
}

// --- priority fees (ComputeBudget program) ---
inline Key compute_budget_id() { return b58key("ComputeBudget111111111111111111111111111111"); }
inline Ix set_cu_limit(uint32_t units) { Bytes d{2}; for (int i = 0; i < 4; i++) d.push_back(units >> (8 * i)); return {compute_budget_id(), {}, d}; }
inline Ix set_cu_price(uint64_t micro_lamports) { Bytes d{3}; for (int i = 0; i < 8; i++) d.push_back(micro_lamports >> (8 * i)); return {compute_budget_id(), {}, d}; }
/// getRecentPrioritizationFees over the writable accounts we lock -> pct-th percentile (micro-lamports/CU), at least `floor`.
inline uint64_t recent_priority_fee(Rpc& rpc, const std::vector<Key>& writable, int pct = 75, uint64_t floor = 1) {
  std::string ks; for (auto& k : writable) ks += (ks.empty() ? "\"" : ",\"") + b58enc(k.data(), 32) + "\"";
  auto r = rpc.call(R"({"jsonrpc":"2.0","id":1,"method":"getRecentPrioritizationFees","params":[[)" + ks + "]]}");
  std::vector<uint64_t> v; for (size_t p = 0; (p = r.find("\"prioritizationFee\":", p)) != std::string::npos;) { p += 20; v.push_back(std::stoull(r.substr(p))); }
  if (r.find("\"result\"") == std::string::npos) throw std::runtime_error("getRecentPrioritizationFees: " + r);
  if (v.empty()) return floor; std::sort(v.begin(), v.end()); return std::max(floor, v[std::min(v.size() - 1, v.size() * pct / 100)]); }

// --- websocket pubsub (RFC 6455 client, plain ws:// to the validator) ---
struct Ws { int fd = -1;
  void open(const std::string& host, const std::string& port) {
    addrinfo h{}, *r; h.ai_socktype = SOCK_STREAM; if (getaddrinfo(host.c_str(), port.c_str(), &h, &r)) throw std::runtime_error("ws dns");
    fd = socket(r->ai_family, SOCK_STREAM, 0); if (connect(fd, r->ai_addr, r->ai_addrlen)) { freeaddrinfo(r); throw std::runtime_error("ws connect"); } freeaddrinfo(r);
    Bytes nonce(16); for (auto& b : nonce) b = rand() & 255;
    std::string req = "GET / HTTP/1.1\r\nHost: " + host + ":" + port + "\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Key: " + b64enc(nonce) + "\r\nSec-WebSocket-Version: 13\r\n\r\n";
    wr(req.data(), req.size());
    std::string hdr; char ch; while (hdr.find("\r\n\r\n") == std::string::npos) { if (read(fd, &ch, 1) != 1) throw std::runtime_error("ws handshake"); hdr += ch; }
    if (hdr.find(" 101 ") == std::string::npos) throw std::runtime_error("ws upgrade: " + hdr); }
  void wr(const void* p, size_t n) { for (size_t o = 0; o < n;) { ssize_t k = write(fd, (const char*)p + o, n - o); if (k <= 0) throw std::runtime_error("ws write"); o += k; } }
  void rd_n(uint8_t* p, size_t n) { for (size_t o = 0; o < n;) { ssize_t k = read(fd, p + o, n - o); if (k <= 0) throw std::runtime_error("ws read"); o += k; } }
  void frame(uint8_t op, const std::string& s) { Bytes f{(uint8_t)(0x80 | op)}; size_t n = s.size();
    if (n < 126) f.push_back(0x80 | n); else if (n < 65536) { f.push_back(0x80 | 126); f.push_back(n >> 8); f.push_back(n & 255); }
    else { f.push_back(0x80 | 127); for (int i = 7; i >= 0; i--) f.push_back((uint64_t)n >> (8 * i)); }
    uint8_t m[4]; for (auto& x : m) x = rand() & 255; f.insert(f.end(), m, m + 4);
    for (size_t i = 0; i < n; i++) f.push_back(s[i] ^ m[i & 3]); wr(f.data(), f.size()); }
  void send_text(const std::string& s) { frame(1, s); }
  /// next complete text message (answers pings, reassembles continuation frames)
  std::string recv() { std::string msg;
    for (;;) { uint8_t h[2]; rd_n(h, 2); bool fin = h[0] & 0x80; uint8_t op = h[0] & 15; uint64_t n = h[1] & 127;
      if (n == 126) { uint8_t e[2]; rd_n(e, 2); n = (e[0] << 8) | e[1]; } else if (n == 127) { uint8_t e[8]; rd_n(e, 8); n = 0; for (auto b : e) n = (n << 8) | b; }
      std::string p(n, 0); if (n) rd_n((uint8_t*)p.data(), n);
      if (op == 9) { frame(10, p); continue; } if (op == 8) throw std::runtime_error("ws closed");
      if (op == 10) continue; msg += p; if (fin) return msg; } }
  /// accountSubscribe -> subscription id
  std::string account_subscribe(const Key& k) {
    send_text(R"({"jsonrpc":"2.0","id":7,"method":"accountSubscribe","params":[")" + b58enc(k.data(), 32) + R"(",{"encoding":"base64","commitment":"confirmed"}]})");
    for (;;) { auto m = recv(); if (m.find("\"id\":7") != std::string::npos) return Rpc::field(m, "result"); } }
  /// block for the next accountNotification -> account data
  Bytes next_account() { for (;;) { auto m = recv(); if (m.find("accountNotification") != std::string::npos) return b64dec(Rpc::field(m, "data")); } }
  ~Ws() { if (fd >= 0) close(fd); }
};

// --- account decoders (offsets from perp_spec.hpp, generated from spec/perp_spec.json) ---
template <class T> inline T rd(const uint8_t* p) { T v; memcpy(&v, p, sizeof v); return v; }
struct DecodedOrder { uint64_t id, price, qty, expiry, band; Key owner; };
struct DecodedShard { bool ok; uint64_t side, lo, width, n, nled; int64_t oi_delta, fee_accum; std::vector<DecodedOrder> orders; };
inline DecodedShard decode_shard(const uint8_t* d, size_t len) {
  DecodedShard s{}; if (len < spec::SHARD_SIZE || rd<uint64_t>(d) != spec::DISC_SHARD) return s;
  s.ok = true; s.side = rd<uint64_t>(d + spec::SHARD_SIDE_OFF); s.lo = rd<uint64_t>(d + spec::SHARD_LO_OFF); s.width = rd<uint64_t>(d + spec::SHARD_WIDTH_OFF);
  s.n = rd<uint64_t>(d + spec::SHARD_N_OFF); s.nled = rd<uint64_t>(d + spec::SHARD_NLED_OFF);
  s.oi_delta = rd<int64_t>(d + spec::SHARD_OI_LONG_DELTA_OFF); s.fee_accum = rd<int64_t>(d + spec::SHARD_FEE_ACCUM_OFF);
  if (s.n > 64) { s.ok = false; return s; }
  for (uint64_t i = 0; i < s.n; i++) { const uint8_t* o = d + spec::SHARD_ORDERS_OFF + i * spec::ORDER_SIZE; DecodedOrder x;
    x.id = rd<uint64_t>(o + spec::ORDER_ID_OFF); memcpy(x.owner.data(), o + spec::ORDER_OWNER_OFF, 32); x.price = rd<uint64_t>(o + spec::ORDER_PRICE_OFF);
    x.qty = rd<uint64_t>(o + spec::ORDER_QTY_OFF); x.expiry = rd<uint64_t>(o + spec::ORDER_EXPIRY_SLOT_OFF); x.band = rd<uint64_t>(o + spec::ORDER_BAND_BPS_OFF); s.orders.push_back(x); }
  return s; }
struct DecodedMarket { bool ok; uint64_t oracle_px, oracle_slot, oi_long; int64_t funding_index, funding_rate; };
inline DecodedMarket decode_market(const uint8_t* d, size_t len) {
  DecodedMarket m{}; if (len < spec::MARKET_SIZE || rd<uint64_t>(d) != spec::DISC_MARKET) return m;
  m.ok = true; m.oracle_px = rd<uint64_t>(d + spec::MARKET_ORACLE_PX_OFF); m.oracle_slot = rd<uint64_t>(d + spec::MARKET_ORACLE_SLOT_OFF);
  m.oi_long = rd<uint64_t>(d + spec::MARKET_OI_LONG_OFF); m.funding_index = rd<int64_t>(d + spec::MARKET_FUNDING_INDEX_OFF); m.funding_rate = rd<int64_t>(d + spec::MARKET_FUNDING_RATE_OFF); return m; }
struct DecodedUser { bool ok; int64_t cash; int64_t base[4]; uint64_t bid_open[4], ask_open[4]; };
inline DecodedUser decode_user(const uint8_t* d, size_t len) {
  DecodedUser u{}; if (len < spec::USER_SIZE || rd<uint64_t>(d) != spec::DISC_USER) return u; u.ok = true; u.cash = rd<int64_t>(d + spec::USER_CASH_OFF);
  for (int i = 0; i < 4; i++) { const uint8_t* p = d + spec::USER_POS_OFF + i * spec::POS_SIZE; u.base[i] = rd<int64_t>(p + spec::POS_BASE_OFF);
    u.bid_open[i] = rd<uint64_t>(p + spec::POS_BID_OPEN_OFF); u.ask_open[i] = rd<uint64_t>(p + spec::POS_ASK_OPEN_OFF); }
  return u; }
} // namespace sol
