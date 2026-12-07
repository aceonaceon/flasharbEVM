#!/usr/bin/env python3
"""Step 0 historical CL depth replay. Run with LEDGER.sqlite OUTMD or --selftest."""
import argparse
from contextlib import closing
from dataclasses import dataclass, replace
from decimal import Decimal
from functools import lru_cache
import io
import json
import math
from pathlib import Path
import re
import sqlite3
import sys

WORK = Path(__file__).resolve().parents[3] / "replay_1206"
sys.dont_write_bytecode = True
sys.path.insert(0, str(WORK))
import replay  # CachedRPC and the existing binary64 port of amm.rs

ENDPOINTS = ("https://arb1.arbitrum.io/rpc", "https://arbitrum.drpc.org",
             "https://arbitrum-one-rpc.publicnode.com")
MAX_TICK = 887272
Q96 = 2**96
MASK256 = 2**256 - 1



_SIM_CACHE = {}


def simulate_read(to, data, tag, endpoint="https://arb1.arbitrum.io/rpc"):
    """Read-only state call through eth_simulateV1 (no signing, nothing sent)."""
    import json as _json, time as _time, urllib.request as _ur
    key = (to, data, tag)
    if key in _SIM_CACHE:
        return _SIM_CACHE[key]
    body = _json.dumps({"jsonrpc": "2.0", "id": 1, "method": "eth_simulateV1", "params": [
        {"blockStateCalls": [{"calls": [{"to": to, "data": data}]}], "validation": False}, tag]}).encode()
    last = None
    for attempt in range(6):
        try:
            req = _ur.Request(endpoint, body, {"Content-Type": "application/json", "User-Agent": "python-rpc-client"})
            reply = _json.load(_ur.urlopen(req, timeout=30, context=__import__("ssl").create_default_context(cafile="/etc/ssl/cert.pem")))
        except OSError as exc:
            last = str(exc); _time.sleep(1.5 * (attempt + 1)); continue
        if "error" in reply:
            last = str(reply["error"]); _time.sleep(1.5 * (attempt + 1)); continue
        call = reply["result"][0]["calls"][0]
        if call.get("status") not in ("0x1", 1, "1"):
            raise ValueError(f"simulateV1 call failed: {call.get('error')}")
        _SIM_CACHE[key] = call["returnData"]
        return call["returnData"]
    raise ValueError(f"simulateV1 unavailable: {last}")


def event_float(word):
    """Match events.rs::u256_to_f64, including each limb's rounding."""
    value = 0.0
    for shift in range(0, 256, 64):
        value += float((word >> shift) & (2**64 - 1)) * 2.0**shift
    return value


@lru_cache(maxsize=8192)
def sqrt_at(tick):
    return float((Decimal("1.0001") ** tick).sqrt())


def bitmap_ticks(bitmap, word, spacing, low, high):
    while bitmap:
        bit = bitmap & -bitmap
        tick = (256 * word + bit.bit_length() - 1) * spacing
        if low <= tick <= high:
            yield tick
        bitmap ^= bit


@dataclass
class Pool:
    key: str
    venue: str
    ledger_fee: int
    fee: int
    spacing: int
    sqrt_x96: int
    liquidity: int
    tick: int
    low: int
    high: int
    net: dict


def read_pool(db, client, key, tag, n_spacings):
    v4 = key.startswith("v4:")
    if not re.fullmatch(r"v4:0x[0-9a-f]{64}" if v4 else r"0x[0-9a-f]{40}", key):
        raise ValueError(f"invalid pool identifier {key}")
    address = "0x" + key[-40:]
    row = db.execute("SELECT fee_ppm, tick_spacing, is_cl, venue FROM pools "
                     "WHERE address = ? COLLATE NOCASE", (address,)).fetchone()
    if row is None or row[2] != 1 or (row[3] == "uniswap_v4") != v4:
        raise ValueError(f"missing or inconsistent CL ledger row for {key}")
    ledger_fee, spacing, _, venue = row

    def call(selector, arg=None, minimum=1):
        data = "0x" + selector + (key[5:] if v4 else "")
        if arg is not None:
            data += f"{arg & MASK256:064x}"
        to = replay.STATE_VIEW if v4 else address
        try:
            return replay.words(client.value("eth_call", [{"to": to, "data": data}, tag]), minimum)
        except ValueError as exc:
            # arb1 serves some old states to eth_simulateV1 that eth_call reports as unavailable.
            if "historical state" not in str(exc):
                raise ValueError(f"{key} at {tag}, selector {selector}, argument {arg}: {exc}") from exc
            try:
                return replay.words(simulate_read(to, data, tag), minimum)
            except ValueError as exc2:
                raise ValueError(f"{key} at {tag}, selector {selector}, argument {arg}: {exc2}") from exc2

    if v4:
        sqrt_x96, raw_tick, _, lp_fee = call("c815641c", minimum=4)[:4]  # getSlot0
        fee = lp_fee or ledger_fee
        liquidity = call("fa6793d5")[0]  # getLiquidity
    else:
        sqrt_x96, raw_tick = call("3850c7bd", minimum=2)[:2]  # slot0
        liquidity = call("1a686502")[0]
        fee = call("ddca3f43")[0]
        spacing = replay.signed(call("d0c93a7c")[0])
    tick = replay.signed(raw_tick)
    if not (-MAX_TICK <= tick <= MAX_TICK and 0 < spacing < 2**23
            and 0 < sqrt_x96 < 2**160 and liquidity < 2**128 and 0 <= fee < 1_000_000):
        raise ValueError(f"invalid CL state for {key} at {tag}")

    low = max(-MAX_TICK, tick - n_spacings * spacing)
    high = min(MAX_TICK, tick + n_spacings * spacing)
    # Bitmap positions are signed floor divisions, including for negative ticks.
    first = -(-low // spacing)
    net = {}
    for word in range(first // 256, (high // spacing) // 256 + 1):
        bitmap = call("1c7ccb4c" if v4 else "5339c296", word)[0]
        for initialized in bitmap_ticks(bitmap, word, spacing, low, high):
            gross, raw_net = call("caedab54" if v4 else "f30dba93", initialized, 2)[:2]
            delta = replay.signed(raw_net)
            if not (0 < gross < 2**128 and -2**127 <= delta < 2**127 and abs(delta) <= gross):
                raise ValueError(f"invalid initialized tick {initialized} for {key} at {tag}")
            net[initialized] = delta
    return Pool(key, venue, ledger_fee, fee, spacing, sqrt_x96, liquidity, tick, low, high, net)


@dataclass(frozen=True)
class Segment:
    x: float
    y: float
    capacity: float

    @classmethod
    def between(cls, start, end, liquidity, zero_in):
        # Capacities are after fee. The difference form avoids subtracting reciprocals.
        if zero_in:
            return cls(liquidity / start, liquidity * start,
                       liquidity * (start - end) / (start * end))
        return cls(liquidity * start, liquidity / start, liquidity * (end - start))

    def out(self, net_input):
        return self.y * net_input / (self.x + net_input)


@dataclass
class Walk:
    segments: list
    gamma: float

    @classmethod
    def from_pool(cls, p, zero_in):
        price = p.sqrt_x96 / Q96
        liquidity = p.liquidity
        # slot0.tick encodes the active side at an exact boundary. On the way
        # down cross ticks <= tick, on the way up cross only ticks > tick.
        ticks = sorted((t for t in p.net if (t <= p.tick) == zero_in), reverse=zero_in)
        edge = p.low if zero_in else p.high
        segments = []
        for tick in [*ticks, edge]:
            end = sqrt_at(tick)
            if liquidity and (end < price if zero_in else end > price):
                segments.append(Segment.between(price, end, liquidity, zero_in))
            if tick == edge:
                break
            liquidity += (-1 if zero_in else 1) * p.net[tick]
            if not 0 <= liquidity < 2**128:
                raise ValueError(f"inconsistent liquidity at {p.key} tick {tick}")
            price = end
        return cls(segments, 1 - p.fee / 1e6)

    def out(self, amount):
        remaining = amount * self.gamma
        total = 0.
        for seg in self.segments:
            used = min(remaining, seg.capacity)
            total += seg.out(used)
            if used >= remaining:
                break
            remaining -= used
        return total  # beyond the last fetched boundary there is no more output


def tick_optimum(walks):
    def profit(d):
        out = d
        for walk in walks:
            out = walk.out(out)
        return out - d

    lo = 0.
    hi = sum(s.capacity for s in walks[0].segments) / walks[0].gamma
    ratio = (math.sqrt(5.) - 1.) / 2.
    x, y = hi * (1. - ratio), hi * ratio
    px, py = profit(x), profit(y)
    best = max(0., profit(hi))
    for _ in range(60):
        best = max(best, px, py)
        if px < py:
            lo, x, px = x, y, py
            y = lo + ratio * (hi - lo)
            py = profit(y)
        else:
            hi, y, py = y, x, px
            x = hi - ratio * (hi - lo)
            px = profit(x)
    return max(best, px, py)


def load_routes():
    simulations = json.loads((WORK / "sim_out/simulate.json").read_text())
    replay_rows = json.loads((WORK / "out/replay.json").read_text())["rows"]
    rows = {r["tx"]: r for r in replay_rows}
    sims = {r["tx"]: r for r in simulations["simulations"]}
    selected = simulations["unexplained"]
    if len(selected) != 7 or len({r["tx"] for r in selected}) != 7:
        raise ValueError("expected seven distinct unexplained transactions")
    routes = []
    for case in selected:
        tx = case["tx"]
        r, sim = rows[tx], sims[tx]
        route = r["route"]
        if not (r["block"] == case["block"] == sim["block"] and r["block"] > 0
                and len(route) == len(case["pools"]) == 3
                and len({leg["pool"] for leg in route}) == 3):
            raise ValueError(f"block or triangle mismatch for {tx}")
        for i, (leg, proof) in enumerate(zip(route, case["pools"])):
            if (type(leg["zero_in"]) is not bool
                    or any(leg[k] != proof[k] for k in ("pool", "token_in", "token_out", "zero_in"))
                    or leg["token_out"] != route[(i + 1) % len(route)]["token_in"]):
                raise ValueError(f"route order or direction mismatch for {tx}, leg {i+1}")
        routes.append((r, sim))
    return routes


def model(route, pools, mark):
    legs, walks = [], []
    for h, p in zip(route, pools):
        zero_in = h["zero_in"]
        if p.liquidity:
            r = replay.Reserves.cl(event_float(p.sqrt_x96), event_float(p.liquidity),
                                   p.fee, p.spacing)
            legs.append(replay.Leg.of(r, zero_in))
        walks.append(Walk.from_pool(p, zero_in))

    # Rust drops the closed-form route when any leg has no active reserves.
    capped = uncapped = 0.
    if len(legs) == len(route):
        capped = (replay.cycle_optimum(legs) or (0., 0.))[1]
        uncapped = (replay.cycle_optimum([replace(l, cap=math.inf) for l in legs]) or (0., 0.))[1]
    # Price one raw start unit along this route at the first anchored token.
    anchors = replay.anchors(Decimal(str(mark)))
    exchange = 1.
    for hop, pool in zip(route, pools):
        token = hop["token_in"]
        if token in anchors:
            usd = exchange * float(anchors[token][0])
            if not math.isfinite(usd) or usd <= 0:
                raise ValueError("invalid route USD mark")
            return capped * usd, uncapped * usd, tick_optimum(walks) * usd
        spot = (pool.sqrt_x96 / Q96) ** 2
        exchange *= spot if hop["zero_in"] else 1 / spot
    raise ValueError("route has no USD anchor")


def report(db, client, n_spacings, routes):
    lines = ["# Step 0 depth replay", "",
             "Python port of the Rust AMM model. All three gross figures are USD after swap fees, "
             "before gas, on the rival’s directed route at the end of block n−1.",
             f"Ticks use ±{n_spacings} spacings from slot0.tick, zero depth outside that range, "
             "and 60 golden-section iterations. Fee pairs show ledger / modeled charged fee in ppm. "
             "V3 uses fee(). V4 uses slot0.lpFee, falling back to the ledger when zero. "
             "The v4 protocol fee is excluded by this convention.",
             "WETH uses the transaction’s replay ETH/USD mark. Stables use $1. Other start tokens "
             "use the route spot price to the first USD anchor.", "",
             "| Tx | Block n−1 | Ordered pools · direction · fees (ledger / charged) | Sim n−1 USD "
             "| Capped USD | Uncapped USD | Ticks USD | Ticks/sim | Within 30%? |",
             "|---|---:|---|---:|---:|---:|---:|---:|---|"]
    hits = 0
    for r, sim in routes:
        route, block = r["route"], r["block"] - 1
        pools = [read_pool(db, client, h["pool"], hex(block), n_spacings) for h in route]
        capped, free, ticks = model(route, pools, r["eth_usd"])
        sim_usd = sim["profit_n1_usd"]
        comparable = sim["status"] == "success" and sim_usd is not None and sim_usd > 0
        ratio = ticks / sim_usd if comparable else None
        hit = comparable and 0.70 <= ratio <= 1.30
        hits += hit
        fees = "<br>".join(f"{p.venue} `{p.key}` {'0→1' if h['zero_in'] else '1→0'} "
                           f"{p.ledger_fee} / {p.fee}" for h, p in zip(route, pools))
        sim_label = f"{sim_usd:.4f}" if sim_usd is not None else f"N/A ({sim['status']})"
        ratio_label = f"{ratio:.4f}×" if comparable else "N/A"
        verdict = ("yes" if hit else "no") if comparable else "N/A"
        lines.append(f"| {r['tx'][:12]} | {block} | {fees} | {sim_label} | {capped:.4f} | "
                     f"{free:.4f} | {ticks:.4f} | {ratio_label} | {verdict} |")
    lines += ["", f"within 30% on {hits} of 7", "",
              "Verdict: continue to Step 1." if hits >= 5 else "Verdict: stop at Step 0."]
    return "\n".join(lines) + "\n"


def selftest():
    def close(a, b):
        assert math.isclose(a, b, rel_tol=1e-9), (a, b)

    for zero_in, end in ((True, 1.), (False, 3.)):
        r = replay.Reserves.cl(2. * Q96, 120., 500, 60)
        leg = replay.Leg.of(r, zero_in)
        walk = Walk([Segment.between(2., end, 120., zero_in)], leg.gamma)
        for amount in (0.001, 1., 20.):
            close(walk.out(amount), leg.y * leg.gamma * amount / (leg.x + leg.gamma * amount))
    print("PASS single-segment CL vs uncapped (both directions, rtol=1e-9)")

    # Up 1 -> 2 at L=6 costs 6 and pays 3. Next 6 at L=12
    # moves 2 -> 2.5 and pays 12*(1/2 - 1/2.5) = 1.2.
    walk = Walk([Segment.between(1., 2., 6., False),
                 Segment.between(2., 3., 12., False)], .99)
    close(walk.out(12 / .99), 4.2)
    print("PASS two-segment textbook crossing")
    close(walk.out(1e12), 5.)
    print("PASS zero depth beyond fetched range")

    lower = replay.Reserves.cl(2. * Q96, 1e18, 0, 60)
    close(lower.cap1, 1e18 * (1.0001**(13920 / 2) - 2.))
    close(lower.cap0, 1e18 * (1 / 1.0001**(13860 / 2) - .5))
    legs = [replay.Leg.of(replay.Reserves.cl(p * Q96, 1e20, 500, 1), z)
            for p, z in ((2., False), (2.04, True))]
    d, capped = replay.cycle_optimum(legs)
    _, free = replay.cycle_optimum([replace(l, cap=math.inf) for l in legs])
    assert 0 < capped < .1 * free and d <= legs[0].cap
    print("PASS amm.rs bucket caps and capped optimum")
    assert list(bitmap_ticks(1 | (1 << 254) | (1 << 255), -1, 10, -25, 0)) == [-20, -10]
    assert list(bitmap_ticks(3, 0, 10, -10, 0)) == [0]
    print("PASS signed bitmap words and range edges")

    # At tick 0 exactly, slot0.tick == -1 places the current L on its left.
    # A rightward swap crosses tick 0 before consuming any input. Exercise
    # both ABIs through CachedRPC, including negative tick calldata and net.
    tag = "0x123"
    v3, v4 = "0x" + "12" * 20, "v4:0x" + "34" * 32
    lp_fee = 625

    def fixture(endpoint, method, params):
        assert endpoint == "fixture" and method == "eth_call" and params[1] == tag
        to, data = params[0]["to"], params[0]["data"]
        selector, args = data[2:10], data[10:]
        is_v4 = to == replay.STATE_VIEW
        if is_v4:
            assert args[:64] == v4[5:]
            args = args[64:]
        else:
            assert to == v3
        if selector == ("c815641c" if is_v4 else "3850c7bd"):
            values = [Q96, -1, 123, lp_fee] if is_v4 else [Q96, -1]
        elif selector == ("fa6793d5" if is_v4 else "1a686502"):
            values = [20000]
        elif selector == "ddca3f43" and not is_v4:
            values = [100]
        elif selector == "d0c93a7c" and not is_v4:
            values = [1]
        elif selector == ("1c7ccb4c" if is_v4 else "5339c296"):
            values = [{-1: 1 << 254, 0: 1}[replay.signed(int(args, 16))]]
        elif selector == ("caedab54" if is_v4 else "f30dba93"):
            values = [10000, {-2: -10000, 0: 10000}[replay.signed(int(args, 16))]]
        else:
            raise AssertionError(data)
        return {"result": "0x" + "".join(f"{v & MASK256:064x}" for v in values)}

    with closing(sqlite3.connect(":memory:")) as db:
        db.execute("CREATE TABLE pools(address, fee_ppm, tick_spacing, is_cl, venue)")
        db.executemany("INSERT INTO pools VALUES (?, 500, 1, 1, ?)",
                       [(v3, "sushi_v3"), ("0x" + v4[-40:], "uniswap_v4")])
        for key, expected in ((v3, 100), (v4, 625), (v4, 500)):
            if expected == 500:
                lp_fee = 0
            rpc = replay.CachedRPC(io.StringIO(), fixture, ["fixture"])
            p = read_pool(db, rpc, key, tag, 4)
            assert p.net == {-2: -10000, 0: 10000} and p.fee == expected
            right = Walk.from_pool(p, False)
            left = Walk.from_pool(p, True)
            assert len(right.segments) == 1 and len(left.segments) == 2
            close(right.segments[0].x, 30000)
            close(left.segments[1].x, 30000 / sqrt_at(-2))
    print("PASS injected v3/v4 reads, fee fallback and signed tick crossings")

    walks = [Walk([Segment.between(a, b, 10000, z)], .9995)
             for a, b, z in ((1., 2., False), (1.1, .8, True))]
    legs = [replay.Leg(w.segments[0].x, w.segments[0].y, w.gamma, math.inf) for w in walks]
    close(tick_optimum(walks), replay.cycle_optimum(legs)[1])
    print("PASS golden-section optimum vs analytic cycle profit")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("ledger", metavar="LEDGER.sqlite", nargs="?", type=Path)
    parser.add_argument("out", metavar="OUTMD", nargs="?", type=Path)
    parser.add_argument("--n-spacings", type=int, default=50)
    parser.add_argument("--selftest", action="store_true")
    args = parser.parse_args()
    if args.selftest:
        selftest()
        return
    if args.ledger is None or args.out is None or args.n_spacings < 1:
        parser.error("supply LEDGER.sqlite OUTMD and a positive --n-spacings")
    if args.out.resolve() == args.ledger.resolve():
        parser.error("OUTMD must differ from the ledger")
    routes = load_routes()
    # Seed from the original historical cache. New reads stay in memory so the
    # source run is read-only and the requested Markdown is the only output.
    cache = WORK / "out/rpc_cache.jsonl"
    with io.StringIO(cache.read_text() if cache.exists() else "") as stream:
        client = replay.CachedRPC(stream, endpoints=ENDPOINTS)
        with closing(replay.open_ledger(args.ledger)) as db:
            body = report(db, client, args.n_spacings, routes)
    args.out.write_text(body, encoding="utf-8")
    print(body.split("\n\n")[-2], body.split("\n\n")[-1].strip(), sep="\n")


if __name__ == "__main__":
    try:
        main()
    except (OSError, sqlite3.Error, ValueError, KeyError) as error:
        sys.exit(f"depth_replay: {error}")
