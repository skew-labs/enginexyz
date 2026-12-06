# Privacy Policy

Last updated: **6 December 2026**

This Privacy Policy explains what information the Solator interface ("Site") processes, how it is stored, and which third-party infrastructure providers participate in serving requests.

## Summary

- **Wallet-first**: You can trade without providing a name, email, or personal identity document.
- **Zero ad trackers**: Solator runs no third-party advertising pixels, behavioral trackers, or data brokers.
- **Public ledgers**: Every transaction confirmed on Solana Mainnet or Devnet is permanently public on-chain.

## Data categories

| Category | When Processed | Storage & Handling |
|---|---|---|
| Wallet public address | On wallet connect / session load | Sent to our API gateway and Solana RPCs to fetch balances, positions, orders, and build transactions. |
| On-chain transactions | When you sign & submit | Broadcast publicly and permanently to Solana Mainnet or Devnet. |
| Email / social label | Only if you choose Privy login | Managed by Privy under Privy's privacy policy; displayed client-side and not persisted in Solator databases. |
| Network metadata (IP, User-Agent, route) | On HTTP/WS requests | Processed transiently by CloudFront CDN, Nginx edge proxies, and API servers for DDoS mitigation and rate limiting. |
| Faucet anti-abuse keys (wallet + IP) | On Devnet faucet claim | Kept transiently in memory up to 24 hours to enforce fair rate limits. |
| Browser preferences & local cache | During site usage | Stored **only** in your browser `localStorage` (Light/Dark theme, panel widths, top ticker bar toggle, watchlist, chart drawings, Devnet local trade/order history cache). |
| Local 1-Click Session / Instant Devnet keys | When enabled by you | Generated and stored **exclusively** in your browser `localStorage`; never transmitted to Solator servers. |

## Third-party infrastructure

- **Solana Mainnet & Devnet validators / RPC providers**
- **AWS CloudFront & edge hosting** (CDN delivery and security filtering)
- **Privy** (optional email/social embedded wallet authentication)
- **Upstream market-data & oracle venues** (read-only public price feeds; no user data is shared with price venues)

## Retention & user controls

- Clear site data / `localStorage` in your browser at any time to delete all local preferences, cached Devnet history, and session keys.
- On-chain Solana transactions cannot be altered or deleted by Solator.
- The Site is intended solely for users aged 18 and older.

## Contact

For privacy requests, open a placeholder notice at [github.com/skew-labs/enginexyz/issues](https://github.com/skew-labs/enginexyz/issues) (do not post personal data publicly) and we will provide a private channel.
