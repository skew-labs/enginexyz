> Made for Financial House on Solana.

# Risks & Protocol Safeguards

Trading leveraged perpetual futures carries substantial risk of capital loss. Solator mitigates systemic and operational risks through deterministic on-chain invariants, but traders must understand the following factors:

## Market & Leverage Risk
- **Liquidation Risk**: Positions up to `20×` leverage can be liquidated rapidly if Mark Price moves against your entry. Maintain excess free collateral or use **Isolated Margin** + **Stop-Loss** triggers.
- **Weekend & Earnings Gaps**: TradFi equities and commodities can gap sharply on earnings releases, macro prints, or regular-session market reopens. Discovery bounds (`±5.0%`) smooth off-hours pricing, while regular-session open prices reconverge to the live external composite.

## Smart Contract & Network Risk
- **On-Chain Execution**: Solana network congestion or RPC latency can delay transaction confirmation. Use slippage guards and appropriate priority fees during periods of high volatility.
- **Audit Status**: Solator's on-chain perpetuals program undergoes continuous automated unit and invariant verification; independent third-party security audits are scheduled ahead of full self-hosted Mainnet migration.
- **Solvency Protections**: Withdrawals strictly exclude unrealized gains until realized, backed by chunked order-book liquidation, the Insurance Fund, and Auto-Deleveraging (ADL).
