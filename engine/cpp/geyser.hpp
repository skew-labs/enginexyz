// Geyser gRPC feed for the bot. The gRPC/HTTP2/protobuf transport lives in the Rust sidecar
// (../geyser-sidecar, tonic) — the bot spawns it and parses its line protocol over a pipe:
//   A <slot> <pubkey_hex> <write_version> <data_hex>   |   S <slot>
// Verified ONLY against the local mock server (mock_geyser); not tested against a real provider.
#pragma once
#include <cstdio>
#include <cstdint>
#include <string>
#include <vector>
#include <functional>
#include <unordered_map>
namespace geyser {
struct AccountUpdate { uint64_t slot, write_version; std::string pubkey_hex; std::vector<uint8_t> data; };
inline int hv(char c) { return c <= '9' ? c - '0' : (c | 32) - 'a' + 10; }
inline bool unhex(const std::string& s, std::vector<uint8_t>& o) { if (s.size() & 1) return false; o.resize(s.size() / 2);
  for (size_t i = 0; i < o.size(); i++) o[i] = hv(s[2 * i]) << 4 | hv(s[2 * i + 1]); return true; }
// Parses one sidecar line. Returns 'A', 'S', or 0 on malformed input.
inline char parse_line(const std::string& l, AccountUpdate& a, uint64_t& slot) {
  if (l.size() > 2 && l[0] == 'S' && l[1] == ' ') { slot = std::stoull(l.substr(2)); return 'S'; }
  if (l.size() < 2 || l[0] != 'A' || l[1] != ' ') return 0;
  size_t p1 = l.find(' ', 2), p2 = l.find(' ', p1 + 1), p3 = l.find(' ', p2 + 1);
  if (p1 == std::string::npos || p2 == std::string::npos || p3 == std::string::npos) return 0;
  a.slot = std::stoull(l.substr(2, p1 - 2)); a.pubkey_hex = l.substr(p1 + 1, p2 - p1 - 1);
  a.write_version = std::stoull(l.substr(p2 + 1, p3 - p2 - 1));
  std::string d = l.substr(p3 + 1); while (!d.empty() && (d.back() == '\n' || d.back() == '\r')) d.pop_back();
  return unhex(d, a.data) ? 'A' : 0; }
// Runs the sidecar and dispatches updates; drops stale (older write_version) updates per account.
struct Feed {
  std::unordered_map<std::string, uint64_t> last_wv; uint64_t slot = 0, dropped = 0;
  int run(const std::string& cmd, const std::function<void(const AccountUpdate&)>& on_acc) {
    FILE* f = popen(cmd.c_str(), "r"); if (!f) return -1;
    std::string line; char buf[65536]; AccountUpdate a; uint64_t s;
    while (fgets(buf, sizeof buf, f)) { line += buf; if (line.empty() || line.back() != '\n') continue;
      char k = parse_line(line, a, s); line.clear();
      if (k == 'S') slot = s;
      else if (k == 'A') { auto& w = last_wv[a.pubkey_hex]; if (a.write_version <= w && w) { dropped++; continue; } w = a.write_version; on_acc(a); } }
    return pclose(f); }
};
} // namespace geyser
