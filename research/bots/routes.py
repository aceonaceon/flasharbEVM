#!/usr/bin/env python3
"""Where do rival arbitrage bots make their money? Read-only, stdlib only.

Input: a CSV exported from the recorder's ledger (no header):
    tx,bot,profit_usd,fee_usd,tip_usd,ts
e.g.  sqlite3 -readonly -csv ledger.sqlite \
        "SELECT tx,bot,profit_usd,fee_usd,tip_usd,ts FROM rival_arbs" > arbs.csv
Optional: a one-column CSV of pool addresses the recorder already tracks
    sqlite3 -readonly -csv ledger.sqlite "SELECT address FROM pools WHERE verified=1" > pools.csv

For every arb it reads the receipt and finds the pools that swapped, then for each pool
its factory (= which DEX), tokens and fee. Output: JSON with per-bot breakdowns and a
Markdown summary: which DEXes and tokens carry the profit, which pools are contested by
several bots, and how much of it sits in pools our recorder does not track yet.

Usage: python3 -I routes.py arbs.csv OUTDIR [--pools pools.csv] [--bots 0xa,0xb]
"""
import argparse, collections, csv, json, os, sys, time

sys.path.insert(0, os.path.dirname(os.path.abspath(__file__)))
from collect import rpc, log  # noqa: E402  (same throttled, multi-endpoint JSON-RPC)

SWAP_V3 = "0xc42079f94a6350d7e6235f29174924f928cc2ac818eb64fed8004e115fbcca67"  # also Algebra
SWAP_PCS3 = "0x19b47279256b2a23a1665c810c8d55a1758940ee09377d4f8d26497a3577dc83"
SWAP_V2 = "0xd78ad95fa46c994b6551d0da85fc275fe613ce37657fb8d5e3d130840159d822"
SYNC_V2 = "0x1c411e9a96e071241c2f21f7726b17ae89e3cab4c78be50e062b03a9fffbbad1"
SYNC_U256 = "0xcf2aa50876cdfbb541206f89af0ee78d44a2abf8d328e37fa4917f982149848a"
SWAP_V4 = "0x40e9cecb9f5f1f1c5b9c97dec2917b7ee92e57ba5563708daca94dd84ad7112f"
SWAP_BAL = "0x2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b"
TRANSFER = "0xddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef"
POOL_TOPICS = {SWAP_V3: "v3", SWAP_PCS3: "pcs3", SWAP_V2: "v2", SYNC_V2: "v2", SYNC_U256: "v2", SWAP_BAL: "balancer"}

FACTORIES = {  # Arbitrum One; the recorder's config.toml plus a few common ones
    "0x1f98431c8ad98523631ae4a59f267346ea31f984": "uniswap_v3",
    "0x0bfbcf9fa4f9c56b0f40a671ad40e0805a091865": "pancake_v3",
    "0x1af415a1eba07a4986a52b6f2e7de7003d82231e": "sushi_v3",
    "0x1a3c9b1d2f0529d97f2afc5136cc23e58f1fd35b": "camelot_v3",
    "0x88a60ee77392577c355c0acb2a8d476d5a4ec03a": "aero_cl",
    "0xf1d7cc64fb4452f05c498126312ebe29f30fbcf9": "uniswap_v2",
    "0xc35dadb65012ec5796536bd9864ed8773abc74c4": "sushi_v2",
    "0x6eccab422d763ac031210895c81787e87b43a652": "camelot_v2",
    "0x8e6a9fcd1d638cc760ffba397605fe3355de76d2": "aero_v2_volatile",
    "0x02a84c1b3bbd7401a5f7fa98a384ebc70bb5749e": "pancake_v2",
}
TRACKED_FACTORIES = {"uniswap_v3", "pancake_v3", "sushi_v3", "camelot_v3", "aero_cl",
                     "uniswap_v2", "sushi_v2", "camelot_v2", "aero_v2_volatile"}
MAJORS = {
    "0x82af49447d8a07e3bd95bd0d56f35241523fbab1": "WETH",
    "0xaf88d065e77c8cc2239327c5edb3a432268e5831": "USDC",
    "0xff970a61a04b1ca14834a43f5de4533ebddb5cc8": "USDC.e",
    "0xfd086bc7cd5c481dcc9c85ebe478a1c0b69fcbb9": "USDT",
    "0x912ce59144191c1204e64559fe8253a0e49e6548": "ARB",
    "0x2f2a2543b76a4166549f7aab2e75bef0aefc5b0f": "WBTC",
}


def call(to, sel):
    try:
        return rpc("eth_call", [{"to": to, "data": sel}, "latest"], tries=3)
    except Exception:
        return None


def word_addr(h):
    return ("0x" + h[-40:]).lower() if h and len(h) >= 66 else None


def decode_str(h):
    if not h or h == "0x":
        return None
    b = bytes.fromhex(h[2:])
    try:
        if len(b) >= 96:  # dynamic string
            n = int.from_bytes(b[32:64], "big")
            return b[64:64 + n].decode("utf-8", "replace").strip("\x00") or None
        return b.rstrip(b"\x00").decode("utf-8", "replace") or None  # bytes32
    except Exception:
        return None


class Meta:
    def __init__(self, path):
        self.path = path
        self.d = json.load(open(path)) if os.path.exists(path) else {"pools": {}, "tokens": {}}

    def save(self):
        json.dump(self.d, open(self.path, "w"))

    def token(self, t):
        if t in MAJORS:
            return MAJORS[t]
        if t not in self.d["tokens"]:
            self.d["tokens"][t] = decode_str(call(t, "0x95d89b41")) or t[:10]
        return self.d["tokens"][t]

    def pool(self, p):
        if p not in self.d["pools"]:
            fac = word_addr(call(p, "0xc45a0155"))
            t0, t1 = word_addr(call(p, "0x0dfe1681")), word_addr(call(p, "0xd21220a7"))
            fee = call(p, "0xddca3f43")
            self.d["pools"][p] = {
                "factory": fac,
                "dex": FACTORIES.get(fac or "", ("other:" + fac[:10]) if fac else "unknown"),
                "t0": t0, "t1": t1,
                "fee": int(fee, 16) if fee and len(fee) >= 66 else None,
            }
        return self.d["pools"][p]


def pools_in(rc):
    """[(pool_key, kind)] in log order; v4 pools are keyed 'v4:<poolId>'."""
    out = []
    for l in rc.get("logs", []):
        tp = l.get("topics") or []
        if not tp:
            continue
        t0 = tp[0].lower()
        if t0 == SWAP_V4 and len(tp) > 1:
            out.append(("v4:" + tp[1].lower(), "v4"))
        elif t0 in POOL_TOPICS:
            k = l["address"].lower()
            if not out or out[-1][0] != k:  # v2 emits Sync then Swap: count once
                out.append((k, POOL_TOPICS[t0]))
    return out


def v4_tokens(rc):
    """Tokens moved in or out of a v4 PoolManager in this tx (v4 pools hide their currencies)."""
    pms = {l["address"].lower() for l in rc.get("logs", []) if (l.get("topics") or [""])[0].lower() == SWAP_V4}
    toks = set()
    for l in rc.get("logs", []):
        tp = l.get("topics") or []
        if len(tp) == 3 and tp[0].lower() == TRANSFER:
            if word_addr(tp[1]) in pms or word_addr(tp[2]) in pms:
                toks.add(l["address"].lower())
    return toks


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("arbs")
    ap.add_argument("out")
    ap.add_argument("--pools", help="CSV of pool addresses the recorder tracks")
    ap.add_argument("--bots", default="", help="comma list; default = top 5 by net")
    ap.add_argument("--max", type=int, default=6000, help="max receipts to read")
    a = ap.parse_args()
    os.makedirs(a.out, exist_ok=True)

    rows = []
    for r in csv.reader(open(a.arbs)):
        if len(r) >= 5 and r[0].startswith("0x"):
            rows.append({"tx": r[0].lower(), "bot": r[1].lower(), "profit": float(r[2]), "fee": float(r[3]),
                         "tip": float(r[4]), "ts": int(r[5]) if len(r) > 5 and r[5] else 0})
    tracked = set()
    if a.pools and os.path.exists(a.pools):
        tracked = {r[0].lower() for r in csv.reader(open(a.pools)) if r and r[0].startswith("0x")}
    by_bot = collections.defaultdict(list)
    for r in rows:
        by_bot[r["bot"]].append(r)
    net = {b: sum(x["profit"] - x["fee"] for x in v) for b, v in by_bot.items()}
    bots = [b.lower() for b in a.bots.split(",") if b] or sorted(net, key=net.get, reverse=True)[:5]
    log(f"{len(rows)} arbs, {len(by_bot)} bots; focus {bots}")

    cache_path = os.path.join(a.out, "receipts.jsonl")
    seen = {}
    if os.path.exists(cache_path):
        for line in open(cache_path):
            j = json.loads(line)
            seen[j["tx"]] = j
    # Read the focus bots first, then the rest (needed for "who else hits this pool").
    order = sorted(rows, key=lambda r: (r["bot"] not in bots, -r["profit"]))[: a.max]
    with open(cache_path, "a") as f:
        for i, r in enumerate(order):
            if r["tx"] in seen:
                continue
            try:
                rc = rpc("eth_getTransactionReceipt", [r["tx"]])
            except Exception as e:
                log("receipt failed", r["tx"], e)
                continue
            if not rc:
                continue
            j = {"tx": r["tx"], "pools": pools_in(rc), "v4tok": sorted(v4_tokens(rc))}
            seen[r["tx"]] = j
            f.write(json.dumps(j) + "\n")
            if i % 200 == 0:
                log(f"receipts {i}/{len(order)}")

    meta = Meta(os.path.join(a.out, "meta.json"))
    pool_bots = collections.defaultdict(set)
    for r in rows:
        for p, _ in seen.get(r["tx"], {}).get("pools", []):
            pool_bots[p].add(r["bot"])
    focus_pools = {p for r in rows if r["bot"] in bots for p, _ in seen.get(r["tx"], {}).get("pools", [])}
    for i, p in enumerate(sorted(focus_pools)):
        if not p.startswith("v4:"):
            meta.pool(p)
        if i % 100 == 0:
            log(f"pool meta {i}/{len(focus_pools)}")
            meta.save()
    meta.save()

    def label(p):
        if p.startswith("v4:"):
            return "uniswap_v4", p[:14], None
        m = meta.d["pools"].get(p, {})
        pair = "/".join(meta.token(t) for t in (m.get("t0"), m.get("t1")) if t)
        return m.get("dex", "unknown"), pair, m.get("fee")

    report = {"window": [min(r["ts"] for r in rows), max(r["ts"] for r in rows)] if rows else None, "bots": {}}
    md = ["# 對手在哪裡賺錢", ""]
    for b in bots:
        v = [r for r in by_bot.get(b, []) if r["tx"] in seen]
        dex = collections.Counter(); dex_n = collections.Counter()
        tok = collections.Counter(); route = collections.Counter(); route_p = collections.Counter()
        pools = collections.Counter(); pools_n = collections.Counter()
        untracked = 0.0; hops = collections.Counter(); solo = 0.0
        for r in v:
            ps = seen[r["tx"]]["pools"]
            if not ps:
                continue
            netp = r["profit"] - r["fee"]
            share = netp / len(ps)
            hops[len(ps)] += 1
            labels = []
            for p, kind in ps:
                d, pair, fee = label(p)
                dex[d] += share; dex_n[d] += 1
                pools[(p, d, pair, fee)] += share; pools_n[(p, d, pair, fee)] += 1
                labels.append(d)
                if not p.startswith("v4:") and p not in tracked and d.split(":")[0] not in TRACKED_FACTORIES:
                    untracked += share
                elif p.startswith("v4:"):
                    untracked += share  # the recorder does not price v4 pools
                if len(pool_bots[p]) == 1:
                    solo += share
                for t in (meta.d["pools"].get(p, {}).get("t0"), meta.d["pools"].get(p, {}).get("t1")):
                    if t and t not in MAJORS:
                        tok[meta.token(t)] += share
            for t in seen[r["tx"]].get("v4tok", []):
                if t not in MAJORS:
                    tok[meta.token(t)] += netp / max(1, len(seen[r["tx"]]["v4tok"]))
            sig = " > ".join(labels)
            route[sig] += netp; route_p[sig] += 1
        tot = sum(r["profit"] - r["fee"] for r in v) or 1e-9
        gross = sum(r["profit"] for r in v); tip = sum(r["tip"] for r in v)
        top_pools = [{"pool": p, "dex": d, "pair": pair, "fee": fee, "net": round(s, 2), "n": pools_n[(p, d, pair, fee)],
                      "other_bots": len(pool_bots[p]) - 1}
                     for (p, d, pair, fee), s in pools.most_common(15)]
        report["bots"][b] = {
            "n": len(v), "gross": round(gross, 2), "net": round(tot, 2), "tip_share": round(tip / gross, 3) if gross else None,
            "hops": dict(hops), "dex_net": {k: round(s, 2) for k, s in dex.most_common()},
            "dex_n": dict(dex_n), "tokens_net": {k: round(s, 2) for k, s in tok.most_common(15)},
            "routes": [{"route": k, "net": round(s, 2), "n": route_p[k]} for k, s in route.most_common(10)],
            "top_pools": top_pools, "net_untracked_share": round(untracked / tot, 3),
            "net_in_solo_pools_share": round(solo / tot, 3),
        }
        R = report["bots"][b]
        md += [f"## {b}", "",
               f"{R['n']} arbs, gross ${R['gross']}, net ${R['net']}, tip share {R['tip_share']}. "
               f"Hops {R['hops']}. Net in pools we don't track (incl. v4): {R['net_untracked_share']:.0%}. "
               f"Net in pools no other bot hit: {R['net_in_solo_pools_share']:.0%}.", "",
               "| DEX | net $ | swaps |", "|---|---|---|"]
        md += [f"| {k} | {s:.2f} | {dex_n[k]} |" for k, s in dex.most_common(8)]
        md += ["", "| non-major token | net $ |", "|---|---|"]
        md += [f"| {k} | {s:.2f} |" for k, s in tok.most_common(10)]
        md += ["", "| route | net $ | n |", "|---|---|---|"]
        md += [f"| {x['route']} | {x['net']} | {x['n']} |" for x in R["routes"][:6]]
        md += ["", "| pool | dex | pair | fee | net $ | n | other bots |", "|---|---|---|---|---|---|---|"]
        md += [f"| {x['pool'][:12]} | {x['dex']} | {x['pair']} | {x['fee']} | {x['net']} | {x['n']} | {x['other_bots']} |"
               for x in top_pools[:10]]
        md.append("")
    json.dump(report, open(os.path.join(a.out, "routes.json"), "w"), indent=1)
    open(os.path.join(a.out, "ROUTES.md"), "w").write("\n".join(md))
    print("\n".join(md))
    log("DONE")


if __name__ == "__main__":
    main()
