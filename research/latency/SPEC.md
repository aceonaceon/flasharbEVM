# Latency probe: how far behind the winning arb bots are we?

Goal: measure, from a given host, how much time a rival bot needs between a trigger
transaction appearing on the Arbitrum sequencer feed and its own arb transaction appearing
on the same feed, and compare that with our own round trip to the sequencer. Read-only:
no keys, no signing, nothing sent on-chain.

Constraints
- Python 3, standard library only (no pip). Run with `python3 -I`.
- Keccak-256 is NOT hashlib.sha3_256; include a small pure-Python keccak-256.
- Two scripts in this folder: `feedprobe.py` (records) and `latency.py` (analyses).
- `latency.py` may import from `../bots/collect.py` (rpc, log) and `../bots/routes.py`
  (pools_in) via sys.path, like `../bots/race.py` does.

## feedprobe.py — record the feed

Usage: `python3 -I feedprobe.py OUTDIR [--minutes 360] [--feed wss://arb1.arbitrum.io/feed]`

1. Minimal WebSocket client over `socket` + `ssl` (honour HTTPS_PROXY only if set; normally
   direct). Client handshake with Sec-WebSocket-Key, no extensions/compression. Handle text
   frames, continuation frames, ping -> masked pong, close. Reconnect with backoff on any
   error; log reconnects.
2. Each feed message is JSON:
   `{"version":1,"messages":[{"sequenceNumber":N,"message":{"message":{"header":{"kind":3,...},"l2Msg":"<base64>"},...}}]}`
   (other top-level fields, e.g. confirmedSequenceNumberMessage, may appear: ignore them.)
   Record `t = time.time_ns()` once per received WebSocket message, before parsing.
3. For header kind 3 (L2 message), base64-decode l2Msg. First byte = L2 kind:
   - 4 (SignedTx): rest is the signed tx bytes; tx hash = keccak256(rest).
   - 3 (Batch): rest is a sequence of [8-byte big-endian length][sub-message]; each
     sub-message starts with its own kind byte; recurse.
   - anything else: skip.
4. From the tx bytes decode `to` (RLP): legacy (first byte >= 0xc0) list item 3;
   typed 0x01 item 4; 0x02 and 0x04 item 5; other types: to = "". Also decode the
   priority fee for 0x02 (item 2) in wei.
5. Append one line per tx to OUTDIR/feed.jsonl:
   `{"t": <ns>, "seq": N, "h": "0x..", "to": "0x..", "tip": <wei or null>}`
   Flush every second. Rotate nothing; expect ~100 MB per 6 h.
6. Every 60 s, measure our round trip to the sequencer endpoint
   `https://arb1-sequencer.arbitrum.io/rpc`: TCP connect time, TLS handshake time, and the
   time of one `eth_chainId` POST on a fresh connection and on a kept-alive connection.
   Append to OUTDIR/rtt.jsonl `{"t":..,"tcp_ms":..,"tls_ms":..,"cold_ms":..,"warm_ms":..}`.
7. Log a status line to stderr every 60 s (messages, txs, reconnects). Stop after --minutes.
8. Self-test: `python3 -I feedprobe.py --selftest` checks keccak256(b"") ==
   c5d2460186f7233c927e7db2dcc703c0e500b653ca82273b7bfad8045d85a470, decodes a hand-built
   legacy and a hand-built type-2 tx, and parses a hand-built batch of two SignedTx.

## latency.py — analyse

Usage: `python3 -I latency.py OUTDIR [--bots 0xa,0xb,...]`
Default bots: 0x32a4e6384c44687f9061977c662949779a39e802,
0xe200007fb83b7916a300dfa97c00000073e2edd2, 0x0000007d54e3f57ff7e460380da46ae267b5b0c2,
0xef0df9a49025512f0d5e3b45dcc27903af984834.

1. Load feed.jsonl into {hash: t}. Rival txs = lines whose `to` is a bot.
2. For each rival tx (cap 400 per bot, spread evenly over the window): get its receipt
   (block, status, pools via routes.pools_in) and the block's receipts
   (eth_getBlockReceipts; cache blocks to OUTDIR/blocks.jsonl as race.py does).
3. Trigger = last earlier successful tx in the same block, not sent to the same contract,
   sharing a pool (same rule as race.py). If none in the block, use the last tx of the
   previous block as the reference ("prev").
4. delta_ms = (t[rival] - t[trigger]) / 1e6, if both hashes are in the feed.
5. Report per bot, separately for successful (winners) and reverted (losers) txs:
   count, median, p10, p90 of delta_ms, split by same-block vs prev.
   Also: for blocks where one bot won and other bots' txs reverted on the same pools,
   the gap between the winner's arrival and the first loser's arrival.
6. Report our RTT from rtt.jsonl: median/p90 of tcp, tls, cold, warm.
7. Bottom line: "to beat the median winner we must react and deliver within X ms of the
   trigger reaching us; our send path alone takes ~warm_ms/2". Write LATENCY.md and
   latency.json in OUTDIR, and print LATENCY.md.

Delivery: the two scripts plus a short README section in this file on how to run them.
