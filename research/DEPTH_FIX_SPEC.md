# Spec: price concentrated-liquidity routes with real depth (and the real v4 fee)

Status: proposed 2026-12-06. Implementer: Codex via `delegate code` on the Mac. Reviewer: Claude.

## Why

Replay of 16 rival arbs we missed (`~/Aceon Brain/flasharb-research/replay_1206/sim_out/SIMULATE.md`):
15 were already fully profitable at the end of block n−1 (≈$470 real profit in 14h). The 7 we
cannot otherwise explain are all-major triangles on pools we track (uni v3, sushi v3, uni v4,
fee 100–3000). Our ledger had opportunities on the same pools within ±50 blocks, but our gross
for these routes was $0.41–4.01 against $6–95 real. The detector sees the gap and prices it
20–100× too low.

Two concrete causes in the code:

1. **Single-bucket cap.** `Reserves::from_cl` (src/amm.rs) caps every CL leg at the input that
   moves the price to the edge of the current tick-spacing bucket. For a 0.05% pool (spacing 10)
   that is a ~0.1% price move, so the optimal trade, and the profit, is clipped to a sliver. It
   was added to stop the opposite error (virtual reserves overstating depth), so it is a lower
   bound by design. The rivals' trades cross many ticks.
2. **v4 fee.** `events.rs` decodes the v4 `Swap` event but drops its `fee` field (word 5). The
   detector keeps the PoolKey fee from discovery. On-chain fees were 19/15, 59/47, 625/500
   (event/ledger), ~1.25× higher. Smaller effect, opposite sign (we overstate v4 profit), but
   it is a plain bug.

## Step 0: diagnose first (no behaviour change)

Add a binary `src/bin/replay_route.rs` (or a `--replay` mode). Inputs: block n−1 and a
list of 3 pool addresses. Use `eth_call` at that block to read each pool's state. For v3, read
`slot0`, `liquidity` and `fee`. For v4, read the equivalent through StateView. Print:

- gross with the current capped model (`cycle_optimum`),
- gross with the cap removed (infinite `cap_in*`),
- gross with the step-1 tick-walking model,

for the 7 routes in `SIMULATE.md` §2. Compare each against the simulated n−1 profit. Commit the
output as `research/latency/DEPTH_REPLAY.md`. **Stop here and report if tick-walking is not
within ~30% of the simulated profit for at least 5 of 7.** If it misses, the cause is
elsewhere, such as the triangle budget or best-per-pool pruning, and step 1 is the wrong fix.

## Step 1: tick-walking depth for candidate routes only

Don't fetch ticks for all 3,000 pools. Do it lazily:

- Keep the cheap capped model as the first filter. When a route's **uncapped** gross is
  ≥ `min_gross_usd` but its capped gross is below it, the route is a *candidate*.
- For each CL pool in a candidate, fetch the initialized ticks within ±N tick-spacings
  of the current tick (N = 50, configurable). Uni v3 / sushi v3 / pancake v3 use
  `tickBitmap(int16)` plus `ticks(int24).liquidityNet`. Uni v4 uses StateView `getTickBitmap` /
  `getTickLiquidity`; verify the StateView address on Arbitrum from Uniswap's deployments page.
  Algebra and Aero CL are out of scope here; keep them capped. Batch through the existing
  multicall (chunks ≤150, out-of-gas splitting already handled).
- Cache per pool, keyed by (pool, block). Invalidate on any Swap/Mint/Burn of that pool.
  Mint/Burn change liquidityNet, so they must invalidate.
- Model each leg as piecewise constant-L segments. Find the optimal input with a bounded
  golden-section or ternary search on the composed output (concave in input). 40 iterations is
  plenty. Keep the closed-form Möbius path for v2-only routes.
- Opportunity rows get a new column `depth_model` ('capped' | 'ticks') so old and new rows stay
  comparable. Bump the ledger version the same way RIVALS_VERSION is handled. Don't wipe the
  opportunity history; add the column.

RPC budget: a candidate costs at most 3 multicalls. Log the count per hour in the report.
If it exceeds ~2,000 calls/h on arb1 public RPC, raise the candidate threshold instead of
dropping the feature.

## Step 2: v4 fee from the event

Decode word 5 of the v4 `Swap` data as `fee` (uint24, pips) and carry it in `Update::Cl`
(optional field; None for v3). In the detector, when present, use it for that pool's `gamma`
and update `PoolInfo.fee_ppm`. Report changes through the existing `fee_changes` →
`ledger.set_pool_fee` path. The event fee reflects the dynamic or protocol-inclusive fee
actually charged.

## Tests

- amm: a two-segment CL leg gives the textbook output across a tick boundary. Liquidity drops
  to 0 beyond the fetched range, so profit is never overstated past ±N.
- amm: when all segments have equal L, tick-walking equals the uncapped closed form (±1e-9).
- events: v4 Swap decode returns the fee (reuse the existing synthetic-log test).
- detector: a v4 Swap with fee 625 on a pool registered at 500 updates gamma and records a fee change.
- Existing 59 tests stay green. CI must pass; don't skip or quarantine tests.

## Acceptance

1. `DEPTH_REPLAY.md`: tick-walking gross within ~30% of simulated n−1 profit on ≥5 of 7 routes.
2. After deploy, rerun `seen.py` for 24h. The "we saw it one block earlier" share of big-arb
   profit should rise well above the day-1 3–11%. That number decides build vs close.

## Not in scope

Execution, keys and contracts. Algebra/Aero tick walking. 4-hop routes.
