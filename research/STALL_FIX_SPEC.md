# Fix: one bad batch must never freeze a chain's recorder

## Symptom (2026-12-04)
- base stuck since 2026-11-30 13:04Z on from=64267436 to=64267935: `-32003 out of gas: gas required exceeds: 50000000`.
- bsc stuck since 2026-12-03 05:28Z on from=137134002 to=137134026: `-32000 out of gas`.
- eth stuck since 2026-11-28 00:17Z on from=26510083 to=26511082: HTTP 403 "Archive requests require a personal token" (the range is now too old for a non-archive public node).
- `run()` in src/main.rs retries a failed `process(span)` forever with the same span, so the chain never advances.

## Root causes
1. `Rpc::multicall` (src/rpc.rs) sends chunks of 150 calls through Multicall3 `aggregate3` with allowFailure. A single call that burns all forwarded gas (e.g. a weird token's `symbol()`/`decimals()`, or a fake pool) makes the whole eth_call exceed the RPC gas cap, so the entire chunk errors instead of that one call returning `None`.
2. `run()` has no escape hatch: any persistent error on a span blocks all later blocks.

## Required changes (Rust, keep style of the codebase)
A. `src/rpc.rs` `multicall`: if a chunk's eth_call fails with an error whose message contains "out of gas" or "gas required exceeds" (case-insensitive), split the chunk in half and retry each half recursively; a single call that still fails that way yields `None` for that call. Other errors propagate as today. Add a `fn is_out_of_gas(msg: &str) -> bool` with a unit test. (Recursion over async: use an explicit work stack/queue of index ranges, not async recursion.)
B. `src/main.rs` `run()`: count consecutive failures of the same `next` (span start). After 5 consecutive failures:
   - if the span is wider than 1 block, halve `to` (retry a narrower span: next..=next+(to-next)/2);
   - once the span is a single block and it still fails 5 times, OR the failure message contains "archive" (case-insensitive), skip ahead: record the skipped range as coverage with `recording=false` and `events=0` (so reports exclude it), log `warn!(from, to, error, "skipping span after repeated failures")`, set `last_block`, and continue from `to+1`. For "archive" errors, skip directly to `latest - 1` (the node cannot serve old blocks anyway) and set `self.det.recording = false` with the normal warm-up (`warm_until = to_ts + warmup_minutes*60`) because pool state is now stale.
   - reset the failure counter whenever a span succeeds.
   Keep the existing max_log_range logic; the narrowing above is per stuck span only.
C. Tests: unit test `is_out_of_gas`; a test for the skip decision if you factor it into a pure function (recommended: `fn next_action(fails: u32, from: u64, to: u64, err: &str) -> Action { Retry, Narrow(u64), Skip(u64) }`).
D. `cargo test --locked` must pass; `cargo build --release --locked` must succeed. No new dependencies. No config changes required.

Deliver as a unified diff against branch `claude/project-thread-wjk53t` (github.com/aceonaceon/flasharbEVM).
