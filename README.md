# root-tbw

Reward sharing for IceRoot validators, paid exactly as the network measures it.

On IceRoot a validator declares its sharing terms on chain with a `SHARE_DECLARE` transaction
(sent from your wallet): the share for voters, the interval (1 or 7 days) and the payout address.
Consensus pays nothing. The indexer measures, interval by interval, what every voter was owed
and what the payout address actually paid them, and the validators portal shows any shortfall.

root-tbw closes that loop. After each interval it asks the indexer what every voter is owed
and how much the network already credits them. It then pays the difference from the payout
address within the grace window, so the network shows no shortfall. It never declares terms
itself, and it has no share setting of its own: the declaration decides everything.

- **Split votes, handled by the network's own figures.** A voter splits a vote over 20 to 53
  validators, and the weight that reaches you changes with their balance in every round. root-tbw
  does not recompute that; it pays the network's `expected` figure for each voter.
- **Exact amounts.** ROOT has 18 decimals and every amount is kept in base units. A voter is paid
  exactly what is missing, so nothing is paid twice and nothing is left over.
- **Safe sending.** Each transfer carries up to 256 voters. Every transaction is signed and stored
  under its own nonce before it is sent; resending reuses the same nonce, so no voter can be paid
  twice. A fee floor that rises gets a re-signed transaction at the same nonce.
- **Shadow mode** checks every interval and records every payout without sending anything.

## Install (Ubuntu 22.04 / 24.04 / 26.04)

Run as the account that should own root-tbw (not root):

```bash
curl -fsSL https://raw.githubusercontent.com/geopsllc/root-tbw/main/install.sh | bash
```

The installer asks for the validator name, the API, an optional keep address and the payout
memo. It also asks for the 24-word recovery phrase of the payout address your declaration names,
which is usually the validator account itself. It then initialises the database, runs a check and
starts the systemd service in shadow mode. Options: `--rootless`, `--from-source`,
`--settle-open-window`, `--no-service`, `-y`. Run it again (or `root-tbw upgrade`) to upgrade.

root-tbw reads its history from an indexer next to the node API (port 17670 beside a node's
17669, or `/indexer/api` on the public gateway). The installer offers the local node only when its
indexer answers too, otherwise the public gateway, and it refuses an API without one. If the
database cannot be initialised on a fresh install, the config that run wrote is removed again
(a secret file with a phrase is kept), so running the installer again starts clean.

## Going live

1. Declare your terms from the wallet: share, 1 or 7 days, payout address. They take effect at
   the first interval start at least 24 hours after the block. The declaration costs 25 ROOT.
2. Fund the payout address.
3. Put its phrase in `~/.root-tbw/secret.toml` (`phrase = "..."`, chmod 600).
4. Set `enabled = true` under `[payout]`, then run `root-tbw check` and `root-tbw reload`.

## Commands

```
root-tbw status [--json]           terms, current interval, sync, payouts in flight (--json for monitoring)
root-tbw intervals [ID]            intervals and how they were settled, or one voter by voter
root-tbw voters [--all]            voters now, with what they were owed and credited
root-tbw blocks [-n 50]            your blocks and their forger payouts
root-tbw payouts [ID]              payout history, or one payout in detail
root-tbw settle-now                check the ended intervals now (skips payout.delay_minutes, not finality)
root-tbw check                     config, API, terms and secret; changes nothing
root-tbw logs -f | start | stop | restart | reload | upgrade
```

## Config

`~/.root-tbw/config.toml`; every option is in [config.example.toml](config.example.toml). The
config holds only the API, the validator name, the memo and a few safety limits (`max_fee`,
`min_amount`, `delay_minutes`). `keep_address` receives the rest of each interval's pool (pool −
owed − fees) when the payout address is the validator account. With `sweep` (on by default),
every payout sends it everything the validator account holds beyond what voters are still owed,
since a validator account cannot vote. `status --json` shows about how much that is now, keep
included and before fees, as `sweep_now` (updated every 10 minutes by the running service).

## How an interval is settled

See [DESIGN.md](DESIGN.md). In short, for each interval of your terms:

1. It waits until a block at or after the interval's end is final and indexed, so no block can be
   added to the interval any more, plus `delay_minutes` (default 0).
2. It reads the interval from `/validator/sharing`: pool, owed, expected and credited. Nothing
   is paid unless the terms match the declaration, owed is the declared share of the pool, and
   the pool equals the sum of your forged blocks' forger payouts in the interval.
3. It reads every voter's line (expected, credited) from `/validator/sharing/voters`, 100 a
   request, also for voters who have since moved their vote. The lines must add up to the
   interval's total. Your indexer needs Heartwood 0.2.4 or later.
4. It pays `expected − credited` to each voter from the payout address. It waits for
   confirmation and for the indexer to catch up, then checks again. It tops up at most twice.

## License

MIT
