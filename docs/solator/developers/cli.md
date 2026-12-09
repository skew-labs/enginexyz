> Made for Financial House on Solana.

# REST & WebSocket API Reference

Solator provides low-latency REST endpoints and real-time WebSocket feeds for market data, historical OHLCV candles, order books, trades, and account analytics.

## 1. Markets Metadata (`GET https://www.solator.xyz/api/markets`)

Returns all 102 TradFi perpetual contracts, tick sizes, leverage limits, fee schedules, trading session bounds, and on-chain account addresses:

```bash
curl -s https://www.solator.xyz/api/markets
```

## 2. Exchange Info API (`POST https://www.solator.xyz/info`)

Query live market contexts, order books, recent trades, and user states via JSON POST:

```bash
# All 102 TradFi markets + live Mark, Index/Oracle, Mid, Funding, OI
curl -s -X POST https://www.solator.xyz/info \
  -H 'Content-Type: application/json' \
  -d '{"type":"metaAndAssetCtxs"}'

# Live L2 Order Book snapshot
curl -s -X POST https://www.solator.xyz/info \
  -H 'Content-Type: application/json' \
  -d '{"type":"l2Book","coin":"NVDA"}'

# Recent executed trades
curl -s -X POST https://www.solator.xyz/info \
  -H 'Content-Type: application/json' \
  -d '{"type":"recentTrades","coin":"NVDA"}'

# Rolling Leaderboard (window = 24h | 7d | 30d | all)
curl -s 'https://www.solator.xyz/api/leaderboard?window=30d'
```

## 3. Exchange Live WebSocket (`wss://www.solator.xyz/ws`)

Subscribe to real-time `allMids`, `l2Book`, and `trades` streams:

```json
{"method": "subscribe", "subscription": {"type": "l2Book", "coin": "NVDA"}}
{"method": "subscribe", "subscription": {"type": "trades", "coin": "NVDA"}}
{"method": "subscribe", "subscription": {"type": "allMids"}}
```

## 4. 3-Stream Historical & Live Chart API

Independently maintained `Mark`, `Last`, and `Index` OHLCV streams across all 102 markets (`1m`, `5m`, `15m`, `1h`, `4h`, `1d`):

```bash
# Historical candles: mode = mark | last | index
curl -s 'https://www.solator.xyz/chart-api/v1/candles?coin=NVDA&interval=5m&mode=mark&limit=500'

# Chart service health
curl -s 'https://www.solator.xyz/chart-api/v1/health'
```

### Live Chart WebSocket (`wss://www.solator.xyz/chart-ws`)

```json
{"method": "subscribe", "coin": "NVDA", "interval": "5m", "mode": "mark"}
```

Updates arrive as:
`{"channel":"candle","coin":"NVDA","interval":"5m","iv":300,"mode":"mark","bar":{"time":...,"open":...,"high":...,"low":...,"close":...,"volume":...}}`
