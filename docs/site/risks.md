# Risks

Last updated: **6 December 2026**

Trading perpetual futures involves substantial risk of loss and is not suitable for every participant. Read every section below carefully before depositing funds or placing orders.

## 1. Mainnet real-asset & leverage risk

- **Capital loss.** Solator's **65 Solana Mainnet TradFi Perpetuals** settle in real USDC and supported multi-collateral assets (`SOL`, `cbBTC`, `JitoSOL`, `hSOL`, `wETH`, `wHYPE`). Leveraged positions can lose their entire deposited collateral rapidly during sharp price moves.
- **Multi-collateral volatility.** Non-stablecoin collateral fluctuates in USD value; a simultaneous drop in collateral price and adverse position move accelerates liquidation.

## 2. Devnet test-network risk

- **Zero monetary value.** Solator's **37 Devnet TradFi Perpetuals** and Percolator markets use test USDC on Solana Devnet with zero monetary value. Devnet state may be upgraded, paused, or reset without prior notice.
- **Audit status.** Solator's native Pinocchio Devnet program includes internal reviews, Kani formal invariant proofs, and LiteSVM integration tests, but **has not yet completed an external third-party security audit**.
- **Upgrade authority.** Program upgrades are governed by timelocked multisig controls (`guard/`), though Devnet deployments may be iterated rapidly during engineering releases.

## 3. Oracle & off-hours TradFi pricing risk

- **External market closures.** Equities, indices, and commodities close overnight and on weekends. During closed sessions, pricing relies on live order-book discovery clamped within `±5.0%` bounds; thin off-hours liquidity can cause sharp moves within that band.
- **Reopen gaps.** When cash markets reopen, opening gaps can trigger liquidations or auto-deleveraging even with step guards enabled.
- **Feed failures.** Although Devnet TradFi uses a 10-venue composite oracle, extreme upstream outages or corrupted prints could pause new orders or distort mark prices.

## 4. Liquidation & Auto-Deleveraging (ADL)

- Accounts falling below maintenance margin are partially or fully liquidated with a liquidation penalty.
- If a bankrupt position exhausts a market's insurance reserve, profitable opposing positions may be reduced at mark price via Auto-Deleveraging (ADL).

## 5. Permissionless Percolator markets

- Third-party Percolator markets are created and priced by external keys that Solator does not vet, endorse, or insure. A malicious or offline creator can halt pricing or cause unexpected liquidations.

## 6. Network & client-side key risk

- **Solana congestion.** Network congestion or downtime can delay order placement, cancellations, margin top-ups, and liquidations.
- **Browser storage.** 1-Click Session Keys and Instant Devnet keys reside in your local browser storage. Anyone with access to your unlocked browser profile can submit orders via an active session key until it expires or is revoked.
