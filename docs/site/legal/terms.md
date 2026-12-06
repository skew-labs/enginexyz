# Terms of Use

Last updated: **6 December 2026**

These Terms of Use ("Terms") govern your access to and use of the Solator website, trading terminal, APIs, and documentation (collectively, the "Interface") operated by Solator ("we", "us"). By connecting a wallet or using the Interface, you agree to these Terms.

## 1. Scope of the Interface (Mainnet & Devnet)

Solator provides a non-custodial web interface to decentralized perpetual futures markets on Solana:

- **Mainnet Markets (65 TradFi Perpetuals)**: Route transactions to live Solana Mainnet smart contracts using real digital assets (`USDC` and supported multi-collateral tokens). You bear full financial risk for all Mainnet positions, fees, funding payments, and liquidations.
- **Devnet Markets (38 TradFi Perpetuals & Percolator)**: Route transactions to Solana Devnet (`7AY437YN1dupEhyahmKAQ6KTRm4nVx52BdyVzTcJbuRZ`). All Devnet balances, test USDC, positions, PnL, and Devnet leaderboard points have **zero monetary value**, cannot be redeemed for real assets, and may be reset at any time.

## 2. Eligibility & Restricted Jurisdictions

You must be at least 18 years old and legally permitted to enter into these Terms. You may not use the Interface if you are located in, organized in, or a resident of any sanctioned or restricted jurisdiction, or if trading leveraged derivatives is prohibited by laws applicable to you. You are solely responsible for compliance with local tax and regulatory obligations.

## 3. Non-Custodial Access & Keys

Solator never takes custody of your funds or private keys:

- **External Wallets**: Your connected wallet signs transactions directly.
- **Embedded Sign-In (Privy)**: If you sign in via email or social account, key management is governed by Privy's terms.
- **1-Click Session Keys**: Optional session keys created in Settings live exclusively in your browser's `localStorage`, are time-bounded, and are technically restricted from initiating withdrawals.

Confirmed blockchain transactions are irreversible. We cannot reverse trades or recover lost keys.

## 4. Exchange Rules, Fees & Risk Controls

By placing orders through the Interface, you agree to the on-chain execution, margin, liquidation, funding, oracle-guard, and fee rules published in [Solator Docs](/docs/trading/markets), [Fees](/docs/trading/fees), and [Prices](/docs/trading/prices). Smart contracts execute deterministically according to on-chain state regardless of front-end display latency.

## 5. Third-Party & Percolator Markets

Permissionless Percolator markets are deployed and priced by independent third parties. Displaying a Percolator market is not an endorsement, audit, or guarantee.

## 6. No Financial, Investment, or Legal Advice

All prices, charts, funding rates, and analytics are informational only and do not constitute financial, investment, legal, or tax advice.

## 7. Prohibited Conduct

You may not:

- violate applicable law or sanctions restrictions;
- engage in wash trading, spoofing, oracle manipulation, or market abuse;
- bypass RPC rate limits, faucet limits, or attempt unauthorized access to infrastructure;
- exploit smart-contract bugs to harm other users (responsible disclosures are welcomed via GitHub).

## 8. Disclaimers & Limitation of Liability

The Interface and underlying smart contracts are provided **"AS IS"** and **"AS AVAILABLE"** without warranties of any kind. To the maximum extent permitted by law, Solator is not liable for any direct, indirect, incidental, consequential, or trading losses arising from smart-contract behavior, oracle anomalies, Solana network congestion, or third-party service outages.

## 9. Changes & Contact

We may update these Terms at any time; the date at the top reflects the latest revision. Continued use constitutes acceptance. Inquiries may be opened at [github.com/skew-labs/enginexyz/issues](https://github.com/skew-labs/enginexyz/issues).
