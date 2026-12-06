# CLI reference

```bash
solator market create <TICKER> --price <usd> [--dex <abc>] [--cap <usd>] [--fresh 1m|10m|1h]
                      [--tick finer|coarser] [--mint <address>] [--bond <usd>] [--out <dir>]
solator market show <market>
solator market list [--mine]
solator market pause <market>
solator market resume <market>
solator market cap <market> <usd>

solator price post <market> <usd>
solator price run <market> --from url:<http url> [--json a.b.c]
solator price run <market> --from cmd:"<shell command>"
                  [--min-move <bps>] [--heartbeat <seconds>] [--every <seconds>]

solator bond add <market> <usd> [--from <token account>]
solator fees claim <market> [--to <token account>]

solator liquidate run <market> [--earn [<account>]] [--every <seconds>] [--once]
```

Source code and TypeScript/Python SDKs live in [github.com/skew-labs/enginexyz](https://github.com/skew-labs/enginexyz) (`sdk/`).

## Global options

| Option | Default |
|---|---|
| `--url <rpc>` | `https://api.devnet.solana.com` |
| `--keypair <file>` | `~/.config/solana/id.json` |

Override the target program or collateral mint via `SOLATOR_PROGRAM` and `SOLATOR_MINT`.

## Operational notes

- Transactions are signed once and re-submitted identically until confirmed or blockhash-expired, preventing duplicate intents on timeout.
- `price run` validates that `--heartbeat` is strictly shorter than the market's freshness window and cranks deferred shard fills each cycle.
- `liquidate run` simulates every candidate liquidation before submission so rejected checks consume zero SOL; `--earn` routes the liquidator's fee share to your trading account.
- Public Devnet endpoints enforce strict per-IP rate limits; for production-grade Percolator keepers, supply a dedicated RPC URL via `--url`.
