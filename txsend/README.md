> Made for Financial House on Solana.

# txsend — land transactions faster

Local JSON-RPC proxy (default `127.0.0.1:8897`). `sendTransaction` is sent straight to the TPU (QUIC) of the leaders of the
next `FANOUT` slots and, as a backstop, forwarded with `skipPreflight` to every healthy upstream RPC that takes sends; every
other method is forwarded unchanged through a health-routed pool of upstream endpoints, so a client only changes its RPC
URL. Leader schedule from `getSlotLeaders` (1000 slots, refreshed when <200 remain) and `tpu_quic` sockets from
`getClusterNodes` (5 min), both through the pool; current slot from the upstream `slotSubscribe` stream (polling fallback
through the pool). Never logs request bodies; upstream URLs are only printed redacted (no query string, no credentials, no
long path segment — wherever a provider key may sit).

## Upstream pool (`src/pool.rs`)

- **Health.** Every endpoint is probed every `HEALTH_MS` with `getSlot` (processed): latency EWMA, last slot, consecutive
  failures. It is skipped while it has 2+ consecutive failures, is more than `LAG_SLOTS` behind the best slot in the pool,
  or sits in a penalty window. HTTP 429, a JSON-RPC error code -32005 / -32029 / 429, or an error message about a rate
  limit / "too many" / "busy" opens a penalty window of 1 s, doubling up to 30 s while such answers keep coming
  (`Retry-After` is honoured up to 30 s); the request that hit it is served by the next endpoint.
- **Rate.** Each endpoint has a token bucket of `rps` requests per second (burst: one second's worth). A token is taken
  before anything leaves — reads, backstop sends, health probes, slot polls; a batch costs its length. An endpoint without
  a token is passed over, and when no endpoint has one the client gets `no upstream available` at once: a limit is never
  exceeded to serve a burst.
- **Routing.** Reads go to the healthy endpoint with the lowest `w`, then the lowest latency, that has a token. If it has
  not answered within `HEDGE_MS`, the next one is asked too and the first usable answer wins. An error or a timeout
  (`TRY_MS` per try) moves on to the next endpoint; each is tried once, then the client gets HTTP 502 with
  `{"code":-32000,"message":"no upstream available"}` and its own id. A batch (JSON array) travels whole to one endpoint.
  Non-idempotent calls (`send*`, `requestAirdrop`, also inside a batch) are never hedged and go to another endpoint only
  when the first certainly did not execute them (connection refused, or a rate-limit rejection).
- **Stats.** The stats line carries `hedged`, `failovers` and `upstreams: [{url, healthy, latency_ms, slot, ok, err,
  rate_limited, penalty_s, fails, rps, w, send}]`; health changes are logged as `upstream <url>: ok -> lagging`.

## Env

| Variable | Default | Meaning |
|---|---|---|
| `UPSTREAMS` | — | comma-separated endpoints, each `url[\|rps=N][\|w=N][\|send=0\|1]`: `rps` token-bucket rate (default 8; 200 for a `127.x` / `localhost` URL), `w` preference, lower is preferred (default 1), `send=0` keeps it out of the sendTransaction backstop |
| `UPSTREAM` \| `RPC` | `http://127.0.0.1:8896` | used when `UPSTREAMS` is unset: one endpoint, same item syntax (`https://…\|rps=50`) |
| `UPSTREAM_WS` \| `WS` | first upstream, `http`→`ws` | slot stream (`slotSubscribe`) |
| `HEALTH_MS` | 2000 | probe period per endpoint |
| `LAG_SLOTS` | 25 | slots behind the pool's best before an endpoint is skipped |
| `HEDGE_MS` | 120 | race a second endpoint after this long without an answer; 0 = off |
| `TRY_MS` | 2500 | per-try timeout before moving to the next endpoint |
| `LISTEN` | `127.0.0.1:8897` | |
| `FANOUT` | 8 | leader slots covered by a TPU send |
| `ALSO_RPC` | 1 | 1 = also forward `sendTransaction` to the upstreams |
| `STATS` | — | file for the JSON stats line (every 60 s, also printed): slot, slot source, sent, tpu_ok/err, no_leader, fwd/err, targets, pool |

A single remote `UPSTREAM` without `rps=` is now held to 8 requests/s: give a paid endpoint its real allowance
(`UPSTREAM='https://…|rps=50'`). Set `HEDGE_MS` above the usual latency of the preferred endpoint, or every read is sent
twice. `TRY_MS` also bounds slow methods (`getProgramAccounts`): raise it if clients use them through txsend.

**Spreading over several source IPs.** A limit of a free endpoint counts per source IP, and each server's txsend leaves
from that server's own address. So on every server, list the provider endpoints with the `rps` that one IP is allowed,
and add the other servers' RPC pools as further endpoints with a higher `w`: what does not fit this server's buckets
overflows to a peer and reaches the provider from the peer's IP, inside the peer's own buckets.

    UPSTREAMS='http://127.0.0.1:8896|w=0,https://api.mainnet.solana.com|rps=8|w=1,http://127.0.0.1:8896|rps=20|w=2'

The token buckets keep each endpoint's limit: a request is only sent to an endpoint that has a token (8 requests/s with a
burst of 8 stays under 100 requests / 10 s, probes included), and a peer's `rps` should be what that peer can spare. The
public Solana endpoints also allow only 40 requests / 10 s of one method per IP: give them `rps=3` when the traffic is
mostly a single method. Two
txsend instances may list each other: forwarded requests carry an `x-txsend-hop` counter, a request is forwarded at most
twice and a relayed transaction goes to the leaders but is not relayed on.

Build: `cd txsend && cargo build --release` (toolchain pinned in rust-toolchain.toml; glibc ≥ 2.34). Tests: `cargo test`
(the pool against local mock upstreams; no network, no TPU). Run as a systemd unit (e.g. `solator-txsend`) behind local RPC/keeper services.
