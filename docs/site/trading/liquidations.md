# Liquidations

A position is liquidated when its account's equity falls below maintenance margin.

## How

1. **Against the book.** Anyone may send the liquidation. It closes a quarter of the position at a time against the book, at prices within 5% of the mark. If the book cannot take it there, the band widens to 10% and then 20%; each wider step doubles the fee.
2. **By a liquidator.** An account with collateral in the same vault may take the position over near the mark and keep the liquidator's fee.
3. **Insurance.** If closing leaves the account below zero, the market's insurance pays the difference.
4. **Auto-deleveraging.** If the insurance cannot, the loss is settled against opposite positions in the same market, ranked, at the mark. A counterparty is never taken below its own equity.

## Fees

0.25% of the liquidated notional goes to the liquidator and the same to the market's insurance, never more than the account has left. When a liquidation is sent by a keeper against the book, the keeper receives a fifth of the fee and the insurance the rest.

## What you can do

Adding collateral or reducing the position raises your margin at once. The resting orders of an account under maintenance are cancelled in that market before it is liquidated.
