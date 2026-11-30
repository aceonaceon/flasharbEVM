#!/usr/bin/env python3
"""How does a rival arb bot win its trades? Read-only, stdlib only.

For each arb the recorder logged (CSV from rival_arbs, as for routes.py) it reads the
whole block around it and answers:
  - trigger: the last earlier tx in the same block (or the previous block) that swapped
    in one of the pools the arb used, and how many txs sit between the two (gap);
  - timeboosted: whether the arb went through Arbitrum's Timeboost express lane
    (the `timeboosted` receipt field);
  - tip: effective gas price minus the block base fee, in gwei;
  - losers: reverted txs later in the same block sent to any known bot contract
    (bots that tried and lost the race);
  - position of the arb in the block.
It also scans the Timeboost auction contract for the window to list who bought the
express lane, and flags arbs whose sender was that round's controller.

Usage: python3 -I race.py arbs.csv OUTDIR [--bots 0xa,0xb] [--per-bot 250]
"""
import argparse, collections, csv, json, os, statistics, sys

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from collect import rpc, log, AUCTION  # noqa: E402
from routes import pools_in  # noqa: E402

DEFAULT_BOTS = [
    "0x32a4e6384c44687f9061977c662949779a39e802",
    "0xe200007fb83b7916a300dfa97c00000073e2edd2",
    "0x0000007d54e3f57ff7e460380da46ae267b5b0c2",
    "0xef0df9a49025512f0d5e3b45dcc27903af984834",
]


def h2i(x):
    return int(x, 16) if isinstance(x, str) and x.startswith("0x") else (x or 0)


class Blocks:
    def __init__(self, path):
        self.path = path
        self.d = {}
        if os.path.exists(path):
            for line in open(path):
                j = json.loads(line)
                self.d[j["n"]] = j
        self.f = open(path, "a")

    def get(self, n):
        if n in self.d:
            return self.d[n]
        hdr = rpc("eth_getBlockByNumber", [hex(n), False])
        rcs = rpc("eth_getBlockReceipts", [hex(n)]) or []
        txs = []
        for rc in rcs:
            txs.append({
                "i": h2i(rc.get("transactionIndex")), "h": rc.get("transactionHash", "").lower(),
                "from": (rc.get("from") or "").lower(), "to": (rc.get("to") or "").lower(),
                "ok": h2i(rc.get("status")) == 1, "egp": h2i(rc.get("effectiveGasPrice")),
                "gas": h2i(rc.get("gasUsed")), "tb": rc.get("timeboosted"),
                "pools": [p for p, _ in pools_in(rc)],
            })
        j = {"n": n, "ts": h2i(hdr.get("timestamp")) if hdr else 0,
             "base": h2i(hdr.get("baseFeePerGas")) if hdr else 0, "txs": sorted(txs, key=lambda t: t["i"])}
        self.d[n] = j
        self.f.write(json.dumps(j) + "\n")
        self.f.flush()
        return j


def tx_block(h):
    rc = rpc("eth_getTransactionReceipt", [h])
    return h2i(rc["blockNumber"]) if rc else None


def auction_controllers(b0, b1):
    """Addresses that appear in Timeboost auction events over [b0, b1] (bidders and controllers)."""
    found = collections.Counter()
    step = 50_000
    for s in range(b0, b1 + 1, step):
        try:
            logs = rpc("eth_getLogs", [{"address": AUCTION, "fromBlock": hex(s), "toBlock": hex(min(b1, s + step - 1))}])
        except Exception as e:
            log("auction logs failed", s, e)
            continue
        for l in logs or []:
            for t in (l.get("topics") or [])[1:]:
                if t.startswith("0x000000000000000000000000"):
                    found["0x" + t[-40:]] += 1
    return found


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("arbs")
    ap.add_argument("out")
    ap.add_argument("--bots", default=",".join(DEFAULT_BOTS))
    ap.add_argument("--per-bot", type=int, default=250)
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)
    bots = [b.lower() for b in a.bots.split(",") if b]

    rows = []
    for r in csv.reader(open(a.arbs)):
        if len(r) >= 5 and r[0].startswith("0x"):
            rows.append({"tx": r[0].lower(), "bot": r[1].lower(), "profit": float(r[2]), "fee": float(r[3]), "tip": float(r[4])})
    known_bots = {r["bot"] for r in rows}
    blocks = Blocks(os.path.join(a.out, "blocks.jsonl"))
    txblk_path = os.path.join(a.out, "txblock.json")
    txblk = json.load(open(txblk_path)) if os.path.exists(txblk_path) else {}

    results = collections.defaultdict(list)
    for b in bots:
        mine = sorted([r for r in rows if r["bot"] == b], key=lambda r: -r["profit"])[: a.per_bot]
        log(f"{b}: {len(mine)} arbs")
        for k, r in enumerate(mine):
            try:
                if r["tx"] not in txblk:
                    txblk[r["tx"]] = tx_block(r["tx"])
                n = txblk[r["tx"]]
                if n is None:
                    continue
                blk = blocks.get(n)
                me = next((t for t in blk["txs"] if t["h"] == r["tx"]), None)
                if not me:
                    continue
                P = set(me["pools"])
                trig, gap, where = None, None, "none"
                for t in reversed([t for t in blk["txs"] if t["i"] < me["i"]]):
                    if t["ok"] and t["to"] != me["to"] and P & set(t["pools"]):
                        trig, gap, where = t, me["i"] - t["i"], "same"
                        break
                if trig is None:
                    prev = blocks.get(n - 1)
                    for t in reversed(prev["txs"]):
                        if t["ok"] and t["to"] != me["to"] and P & set(t["pools"]):
                            trig, where = t, "prev"
                            break
                losers = [t for t in blk["txs"] if t["i"] > me["i"] and not t["ok"] and t["to"] in known_bots]
                same_pool_after = [t for t in blk["txs"] if t["i"] > me["i"] and t["ok"] and t["to"] in known_bots and P & set(t["pools"])]
                results[b].append({
                    "tx": r["tx"], "block": n, "idx": me["i"], "ntx": len(blk["txs"]), "from": me["from"],
                    "profit": r["profit"], "tip_usd": r["tip"],
                    "tip_gwei": (me["egp"] - blk["base"]) / 1e9 if blk["base"] else None,
                    "timeboosted": me["tb"], "trigger": where, "gap": gap,
                    "trig_to": trig["to"] if trig else None, "trig_tb": trig["tb"] if trig else None,
                    "losers": len(losers), "loser_bots": sorted({t["to"] for t in losers}),
                    "later_winners_same_pool": len(same_pool_after),
                })
            except Exception as e:
                log("failed", r["tx"], e)
            if k % 50 == 0:
                log(f"  {k}/{len(mine)}")
                json.dump(txblk, open(txblk_path, "w"))
    json.dump(txblk, open(txblk_path, "w"))

    allb = [x["block"] for v in results.values() for x in v]
    ctrl = auction_controllers(min(allb), max(allb)) if allb else {}
    senders = {x["from"] for v in results.values() for x in v}

    md = ["# 對手怎麼贏", ""]
    summary = {}
    for b in bots:
        v = results.get(b, [])
        if not v:
            continue
        gaps = collections.Counter(
            "prev block" if x["trigger"] == "prev" else "no trigger" if x["trigger"] == "none"
            else "gap 1" if x["gap"] == 1 else "gap 2-3" if x["gap"] <= 3 else "gap 4+" for x in v)
        tb = sum(1 for x in v if x["timeboosted"])
        tb_known = sum(1 for x in v if x["timeboosted"] is not None)
        tg = [x["tip_gwei"] for x in v if x["tip_gwei"] is not None]
        prof_tb = sum(x["profit"] for x in v if x["timeboosted"])
        s = {
            "n": len(v), "timeboosted": tb, "timeboost_field_present": tb_known,
            "profit_share_timeboosted": round(prof_tb / max(1e-9, sum(x["profit"] for x in v)), 3),
            "trigger": dict(gaps), "median_tip_gwei": statistics.median(tg) if tg else None,
            "p90_tip_gwei": sorted(tg)[int(0.9 * (len(tg) - 1))] if tg else None,
            "avg_losers": round(sum(x["losers"] for x in v) / len(v), 2),
            "share_with_losers": round(sum(1 for x in v if x["losers"]) / len(v), 3),
            "median_pos_frac": statistics.median(x["idx"] / max(1, x["ntx"]) for x in v),
            "senders": len({x["from"] for x in v}),
            "senders_in_auction": sorted({x["from"] for x in v} & set(ctrl)),
            "trigger_contracts": collections.Counter(x["trig_to"] for x in v if x["trig_to"]).most_common(5),
            "trigger_timeboosted": sum(1 for x in v if x["trig_tb"]),
        }
        summary[b] = s
        md += [f"## {b}", "",
               f"- arbs checked: {s['n']}; distinct senders: {s['senders']}",
               f"- timeboosted (express lane): {tb}/{s['n']} (field present on {tb_known}); share of profit: {s['profit_share_timeboosted']:.0%}",
               f"- trigger: {dict(gaps)}",
               f"- tip gwei: median {s['median_tip_gwei']}, p90 {s['p90_tip_gwei']}",
               f"- reverted bot txs after it in the same block: avg {s['avg_losers']}, in {s['share_with_losers']:.0%} of its blocks",
               f"- median position in block: {s['median_pos_frac']:.2f}",
               f"- senders seen in Timeboost auction events: {s['senders_in_auction'] or 'none'}",
               f"- top trigger contracts: {s['trigger_contracts']}; triggers that were timeboosted: {s['trigger_timeboosted']}",
               ""]
    md += ["## Timeboost auction addresses in window", "", json.dumps(ctrl.most_common(10)), ""]
    json.dump({"summary": summary, "rows": results, "auction": ctrl.most_common(50)}, open(os.path.join(a.out, "race.json"), "w"), indent=1)
    open(os.path.join(a.out, "RACE.md"), "w").write("\n".join(md))
    print("\n".join(md))
    log("DONE")


if __name__ == "__main__":
    main()
