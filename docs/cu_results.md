> Made for Financial House on Solana.

| instruction (LiteSVM, Agave SBF runtime, perp_program.so) | CU |
|---|---|
| init_market | 2212 |
| init_rank (admin) | 324 |
| update_oracle (Pyth parse+conf+staleness, funding accrue) | 1245 |
| deposit (SPL transfer CPI) | 1539 |
| deposit (SPL transfer CPI) | 1539 |
| deposit (SPL transfer CPI) | 1539 |
| deposit (SPL transfer CPI) | 1539 |
| place 1 post-only (resting, no match) | 1887 |
| batch place 10 (5 bid + 5 ask levels) | 9373 |
| batch replace (cancel 10 + place 10) | 12656 |
| batch cancel 10 | 4594 |
| taker IOC: match 5 levels across 3 shards | 6764 |
| taker IOC: match 1 level | 2906 |
| withdraw (margin check + PDA-signed SPL CPI) | 2326 |
| batch replace + claim maker fills (3 shards w/ ledgers) | 11864 |
| update_oracle + premium/mark from full shard set (5 shards) | 3512 |
| liquidate (takeover at mark: health x2, transfer, fees) | 4936 |
| deposit (SPL transfer CPI) | 1539 |
| adl_rank (permissionless re-score) | 2203 |
| ADL (bankrupt -> on-chain ranked counterparty -> insurance) | 7910 |
| settle_funding (permissionless, 1 position) | 276 |
| aggregate OI/fees from 9 shards (crank) | 1770 |
| liquidate_book (permissionless, 1 chunk into the book, no liquidator capital) | 6184 |
| exec SL trigger on mark (keeper crank, IOC reduce-only) | 4061 |
| pull_oracle (Ed25519 single publisher, zero Pyth, zero AGG write-lock) | 1623 |
| pull_oracle (Ed25519 2-of-3 OracleSet quorum median, zero write-locks) | 2843 |
| atomic Ed25519 + pull_oracle + place (user-paid gas, 0 SOL protocol) | 3438 |
| atomic Ed25519 + pull_oracle + IOC fill (user-paid gas, 0 SOL protocol) | 4608 |
