# Portfolio & Trading Terminal Specification

**Updated:** 6 December 2026  
**Live Routes:** `/trade`, `/portfolio`, `/leaderboard`, `/points`, `/docs`, `/terms`, `/privacy`, `/changelog`, `/support`

## 1. Institutional Portfolio Dashboard (`/portfolio`)

Modeled on a high-density 3-column bento + full-width multi-tab ledger specification (`1440×900` desktop baseline, responsive down to mobile, full Dark & Light mode parity):

- **Top 3-Column Bento Grid (`0.88fr : 1.12fr : 2fr`, `266px` aligned height):**
  1. **Column 1 — Volume & Fees:**
     - `14 Day Volume` card with **View Volume** modal (daily UTC Mainnet vs. Devnet breakdown).
     - `Fees (Taker / Maker)` card (`Perps 0.035% / 0.005%`, `Devnet 0.050% / 0.000%`) with **View Fee Schedule** modal (`Tier 0`–`Tier 5`).
  2. **Column 2 — Account & Equity Tree:**
     - Inline `Accounts` (`All`, `Mainnet`, `Devnet`) and `Period` (`24 Hours`, `7 Days`, `30 Days`, `All-Time`) selectors.
     - `PNL`, `Volume`, `Equity` summary with indented hairline breakdown (`Spot Equity`, `Mainnet Perps`, `Devnet Perps`, `uPNL`, `Margin Used`, `Available Margin`).
  3. **Column 3 — Interactive Performance Chart:**
     - `Chart` mode selector (`PNL`, `Account Value`, `Perps PNL`), dynamic Y-axis dollar ticks, period-scaled X-axis dates, right-end live value marker, and interactive mouseover crosshair tooltip.
- **Bottom Full-Width 8-Tab Unified Ledger:**
  - `Balances`, `Positions` *(default, sortable by Position Value)*, `Open Orders`, `TP/SL & TWAP`, `Trade History`, `Funding History`, `Order History`, `Account Activity`.
  - Unifies live Solana Mainnet account state with persistent Devnet trade/order history (`solator:devhist:v1:<owner>`) and on-chain fills, with one-click CSV export and network-aware Solscan transaction links.

## 2. Trading Terminal Ergonomics (`/trade`)

- **Top Navigation Watchlist Ticker Bar Toggle:** Users can hide or restore the top `★ Watch / Movers` ticker strip with a single click (`×` / `Ticker` button in the nav bar or **Show top ticker bar** in Settings, persisted in `localStorage`).
- **Spacious Order Entry:** Full-width Limit Price input paired with a dedicated 3-column live `BID | MID | ASK` quick-fill bar and `Alt + Click` chart price selection.
- **Exact-Fit Order Book:** `ResizeObserver` computes exact integer visible ask/bid row counts from live spread, row height, and flex gap measurements, eliminating top/bottom row clipping at every viewport height.
- **Privacy & Theme Parity:** Global Light/Dark theme switch (`data-theme`) and Hide Balances privacy blur (`data-privacy`) synchronized across all pages.
