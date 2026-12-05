# Did our detector see the rivals' big arbs a block earlier? (48 h test)

Read-only Python 3, stdlib only, run with `python3 -I`. Script: `research/latency/seen.py`.
Usage: `python3 -I seen.py LEDGER.sqlite OUTDIR [--since 2026-12-04T12:40:00Z] [--until ...] [--top 0.05]`
Open the ledger with `sqlite3.connect("file:...?mode=ro", uri=True)`. Arbitrum ledger only.
It may import `rpc`, `log` from `../bots/collect.py` and `pools_in` from `../bots/routes.py` via sys.path.

## Inputs (schema in src/ledger.rs)
- `rival_arbs(tx, block, tx_index, ts, bot, profit_usd, fee_usd, tip_usd, unpriced, ...)`: sampled realised rival arbs.
- `opportunities(id, pool_a, pool_b, pool_c, hops, open_block, open_tx, gross_usd, peak_usd, suspect, close_block, close_tx, close_kind, same_block, delay_blocks, open_ts, ...)`: our detector's opportunities, written when they close. `pool_c` may be NULL/'' for 2-pool ones.
- `coverage(from_block, to_block, recording, ...)`: only blocks inside a `recording=1` span count.

## Method
1. Window: rival_arbs with `ts` in [since, until), `unpriced=0`, block inside recording coverage. Rank by `profit_usd`; "big" = top `--top` fraction (default 5%) by profit, plus report the share of total rival profit they hold.
2. Direct match (no RPC): an opportunity with `close_tx = rival.tx` (case-insensitive) means our detector had that gap open and the rival closed it. Classify:
   - `earlier`: `open_block < rival.block` (we saw it at least one block before; reachable by a next-block bot),
   - `same`: `open_block == rival.block` (opened by a tx in the same block; only a same-block/CEX bot gets it),
   - `missed`: no opportunity closed by that tx.
   Use the opportunity with the largest `peak_usd` if several match; ignore `suspect=1` ones but count them separately.
3. For `missed` big arbs, explain why: fetch the receipt (`eth_getTransactionReceipt`), take its pools with `routes.pools_in` (v4 keys `v4:<poolId>` map to our synthetic address = `0x` + last 40 hex chars of the pool id), then check against `pools` table: all pools known & verified → "known pools, not detected (model/threshold)"; some pool unknown or unverified → "untracked pool"; and count hops (number of pools) → "4+ hops" bucket.
4. Output per bot and overall, for big arbs and for all arbs:
   count, profit sum, % earlier / same / missed (by count and by profit), our `peak_usd` vs their `profit_usd` (median ratio), and the missed-reason breakdown.
5. Verdict line from the big-arb profit share in `earlier`: ≥50% "BUILD", <20% "CLOSE", otherwise "UNCLEAR".
6. Write `SEEN.md` and `seen.json` to OUTDIR; print SEEN.md.

## Self-test
`python3 -I seen.py --selftest` builds an in-memory sqlite with a few rows covering earlier/same/missed/suspect and checks the classification and verdict, without network.
