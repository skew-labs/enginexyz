> Made for Financial House on Solana.

# System Status & Endpoints

Solator operates on a globally distributed, service-isolated infrastructure separating market data, historical charting, and on-chain Solana execution.

## Public API & Stream Endpoints

- **Web Terminal**: `https://www.solator.xyz/trade`
- **Markets Catalog**: `GET https://www.solator.xyz/api/markets`
- **Exchange Info API**: `POST https://www.solator.xyz/info`
- **Exchange Live WebSocket**: `wss://www.solator.xyz/ws`
- **Chart Historical API**: `GET https://www.solator.xyz/chart-api/v1/candles`
- **Chart Health Check**: `GET https://www.solator.xyz/chart-api/v1/health`
- **Chart Live WebSocket**: `wss://www.solator.xyz/chart-ws`

## On-Chain Networks

- **Solana Mainnet**: 65 TradFi perpetual markets with multi-collateral support (`USDC`, `SOL`, `cbBTC`, `JitoSOL`, `hSOL`, `wETH`, `wHYPE`).
- **Solana Devnet (v3)**: 37 TradFi perpetual markets running on Solator's native on-chain CLOB program:
  - **Program ID**: `GzQXmUPcMQpRPvWs5XzVP72bfD5Hm9jnM9ZWNs49MPJz`
  - **Collateral Mint (Devnet USDC)**: `2LM7NvaGvw8fGzAdwBETf3RrodyfTVck4Wk2UgZF2g7R`
