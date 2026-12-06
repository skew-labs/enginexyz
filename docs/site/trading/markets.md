# Markets

Solator lists **103 TradFi perpetual futures** across four asset classes, combining **65 Solana Mainnet** markets and **38 Solana Devnet** markets in a single market selector (`/` or `⌘K`).

## Catalog breakdown

| Category | Count | Representative Symbols |
|---|---|---|
| Stocks | 78 | `NVDA`, `TSLA`, `AAPL`, `MSFT`, `GOOGL`, `AMZN`, `META`, `AMD`, `PLTR`, `COIN`, `MSTR`, `SMSN`, `HYUNDAI`, `SOFTBANK` |
| Indices | 12 | `SP500`, `QQQ`, `US30`, `US2K`, `KR200`, `JP225`, `XYZ100`, `TQQQ`, `ET100`, `MAG5`, `AI5`, `SEMI4` |
| Commodities | 9 | `GOLD`, `SILVER`, `CL`, `BRENTOIL`, `NATGAS`, `COPPER`, `PLATINUM`, `PALLADIUM`, `HO` |
| FX | 4 | `EUR`, `JPY`, `GBP`, `DXI` |

## Venue routing

- **Mainnet Markets (65)**: Settled in real USDC and supported multi-collateral assets on Solana Mainnet. Identified by live Mainnet liquidity and 7-asset collateral support.
- **Devnet TradFi Markets (38)**: Settled in test USDC on Solana Devnet (`7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ`), quoted continuously by multi-bot pegged market makers against Solator's Rust 10-venue composite oracle.

## Contract units

- **Tick size (price step)**: Calibrated per market (~5 significant digits; e.g., `$0.01` for equities near `$100–$500`, `$0.10`–`$1.00` for major indices).
- **Lot size**: On the native Devnet program, one lot at one price step equals `$0.000001` (`lot = 0.000001 / tick`). Minimum notional order is `$0.001`.

## Trading hours & session bounds

Perpetual contracts trade **24 hours a day, 7 days a week**. When an underlying traditional exchange is in pre-market, after-hours, or weekend closure:

- Session status (`Regular`, `Extended`, `Weekend / Closed`) is displayed in the terminal header.
- Oracle price discovery applies **±5.0% session bounds** around the reference anchor and **0.5× off-hours funding damping** to prevent thin off-hours dislocations. See [Prices](/docs/trading/prices).

## Native Devnet account limits

| Limit | Value |
|---|---|
| Simultaneous open positions per vault account | 16 |
| Resting limit orders per market | 16 |
| Conditional triggers (`TP/SL`, `TWAP`) per account | 4 |

## Permissionless Percolator markets

Third-party Devnet markets deployed under **Percolator** maintain strictly isolated vaults and creator-supplied price feeds. They are isolated from the curated TradFi catalog and search tabs. Read [How they are listed](/docs/percolator/listing) before interacting with one.
