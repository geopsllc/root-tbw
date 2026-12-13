# root-tbw design

## Why root-tbw does not compute its own allocation

A reward-sharing tool could compute each voter's part of every block from the voter's
balance. On IceRoot that would be the wrong target, for two reasons:

1. **The network already measures sharing.** The indexer (heartwood-core `docs/spec/indexer.md`,
   section 6) works out for every interval of the declared terms what each voter is owed and
   what the payout address paid them. The validators portal shows the result. Any other formula,
   however reasonable, shows up there as a shortfall or as an overpayment.
2. **Split votes make a local copy expensive and fragile.** A vote names 20 to 53 validators,
   each with 1 to 500 basis points, summing to 10,000 (`votes.md`). A voter's weight for one
   validator is its share of the voter's *liquid* balance at each round snapshot:
   `floor(B × p / 10000)`, with the leftover base units going one each to the first entries in
   name order. An account above 5% of supply carries no weight at all. Reproducing this needs
   every voter's balance at every snapshot, which means following every transfer they make, for
   any number of other validators' voters.

So root-tbw treats the network's figures as the truth and pays what is missing.

## The measurement (indexer.md section 6), as root-tbw uses it

- **Terms.** A `SHARE_DECLARE` (share bp, 1 or 7 days, payout address P) in a block at protocol
  time τ takes effect at `e = ceil((τ + 86400) / D) × D`, the first start of its own grid at least
  24 h later. Protocol time is seconds since the network epoch. root-tbw reads the timeline from
  `/validator/terms` and checks the indexer's `effective_from_seconds` against its own
  computation (`terms.rs`, tested with the spec's examples).
- **Intervals.** `[c, c + D)` follow each other under the terms in force at their start
  (`terms::ended`, the cursor algorithm of 6.2).
- **Pool and owed.** `pool` = the sum of `forger_payout` of the validator's blocks in the interval
  (reward − donations + fee − burned fees); `owed = floor(pool × bp / 10000)`.
- **Expected.** `expected_A = floor(owed × (1/R) × Σ_r w_{A,r} / W_r)` over the R round
  snapshots in the interval. This is where split votes, balance changes and the 5% rule enter.
  root-tbw reads it per voter from `/validator/sharing` with `voter`.
- **Credit.** A payment is a ROOT output of a TRANSFER from P to the voter. It counts for every
  interval whose receipt window `[s, s + 2D)` contains its block time, the oldest interval first,
  and each interval takes at most the voter's expected share. Anything beyond that is credited
  to nobody.

## Settling

Each poll the service:

1. **Resolves transactions in flight.** A transaction counts as confirmed once it has
   `confirmations`. One that has left the pool is resent every 180 s. If the relay shows its
   nonce used but the indexer does not show our transaction within 10 minutes, the slot is
   marked failed. A `fee_too_low` refusal gets a re-signed transaction at the same nonce.
2. **Follows the chain** through the indexer: its forged blocks (for the pool check and the
   `blocks` table), votes that name it (who could have carried weight, and from when), and every
   10 minutes the terms. Once an hour the stored voters are compared with the relay's
   `/validator/voters`. An account that is gone gets the time of the vote that dropped the
   validator. Every indexer answer says the block it was made at; when that is below the height
   asked for (an instance behind the gateway lagging), only that far counts as read.
3. **Settles intervals.** It waits while a transaction is in flight, or while the indexer has
   not reached the last payout's block, and it uses no `/validator/sharing` answer made below
   that block, whose `credited` might not include the payout yet. Ended intervals inside their window and past
   `delay_minutes` are due, where "now" is the earlier of the indexer's height and the relay's
   last final block (`finalized_height`): an interval is only settled once a block at or after
   its end is final and indexed; each is asked about at most once every 5 minutes.
   - The interval figures come from `/validator/sharing`. Nothing is paid, and the reason is
     recorded on the interval, if the indexer's terms differ from the declaration, if its numbers
     do not add up (`owed ≠ floor(pool × bp / 10000)`, `expected > owed`), or if its pool differs
     from the sum of the validator's forged blocks in the interval. Before that last refusal, the blocks
     are read again once, in case a block was reverted since they were stored. The pool check is
     skipped only when root-tbw's block history starts inside the interval, as it can just after
     `init`.
   - `credited ≥ expected`: the interval is **settled**, and no voter needs to be asked.
   - Otherwise every candidate voter is asked once: first vote before the interval's end, and no
     departure before its start. Lines come back for all due intervals at once. The amount due
     is `Σ (expected − credited)` over those intervals. One payment covers several overlapping
     intervals correctly, because credit fills them oldest first, each up to its expected share.
   - If the candidates' expected shares add up to less than the interval's `expected`, some
     voter is unknown: this is logged and the vote history is read again.
   - Voters below `min_amount` are left out.
   - **Keep:** if `keep_address` is set and P is the validator account, the interval's
     `pool − owed`, minus fees, goes to it once, merged into its voter output if it also votes.
     With `sweep` (default on), that output is instead the account's balance minus this
     payout's voter payments, minus the fees, minus a reserve: for every unsettled interval paid
     from the account (ended or running), the voters' share less what the network shows
     credited (for an interval being paid, what the network expects beyond this payout), plus
     the voters' share of one more block not indexed yet. If the block history cannot cover an
     interval, only the keep is sent.
   - **Live mode:** transfers of up to 256 outputs, each within `max_fee`, are signed for
     consecutive nonces of P and stored before they are sent. **Shadow mode:** the payout is
     only recorded.
4. **Top-ups.** After a payout is confirmed and indexed, the interval is checked again. Usually
   it is now settled. Otherwise the remaining gap is paid, up to 3 payouts per interval, after
   which the interval is marked **short**. An interval whose window would close within 15
   minutes is marked **late** instead of paid.

## Boundaries

- root-tbw never sends a `SHARE_DECLARE`. Terms are declared from the wallet.
- The secret is the recovery phrase of the payout address P. Payments only count when they
  come from P, so the service will not pay if the phrase belongs to another address.
- `init` starts with the intervals that end after it. `--settle-open-window` also takes the one
  whose window is still open.
- Testnet is pinned by chain id and genesis hash; devnet is accepted for testing. The indexer
  must follow the same chain as the relay.

## Storage

SQLite (`root-tbw.db`, WAL). Amounts are decimal text in base units (they exceed 64 bits).

| Table | Holds |
|---|---|
| `blocks` | forged blocks: height, time, reward, fee, forger payout |
| `voters` | every account whose vote named the validator: first vote, departure |
| `terms` | the declarations |
| `intervals` | per interval: terms, the network's pool / owed / expected / credited, status, payout rounds |
| `lines` | per interval and voter: expected, credited (network), sent (root-tbw) |
| `payouts`, `payout_items` | what was paid, to whom |
| `slots` | one per nonce: the signed transaction, its status, resends |
| `commands` | `settle-now` from the CLI to the service |
