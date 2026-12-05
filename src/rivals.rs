//! Realized rival arbitrage: what other bots actually earned, read from their receipts.
//!
//! The opportunity detector models prices and can be wrong (phantom gaps, missing
//! venues, multi-hop routes it cannot see). A receipt cannot be wrong: the token
//! Transfer logs say exactly what the bot's contract and its payout address gained,
//! and the gas fields say what it paid to land. This module picks candidate txs
//! (two or more swaps in one tx) from the logs we already fetch, and turns one raw
//! JSON receipt into a [`RivalArb`] when the tx was a profitable cycle.

use crate::events::{SWAP_PANCAKE_V3, SWAP_V3, SWAP_V4, SYNC_U256, SYNC_V2};
use crate::price::Oracle;
use alloy::primitives::{b256, Address, B256, U256};
use alloy::rpc::types::Log;
use std::collections::{BTreeMap, HashMap, HashSet};
use std::str::FromStr;

/// Transfer(address,address,uint256)
pub const TRANSFER: B256 = b256!("ddf252ad1be2c89b69c2b068fc378daa952ba7f163c4a11628f55a4df523b3ef");
/// Swap(bytes32,address,address,uint256,uint256): Balancer v2 Vault.
pub const SWAP_BALANCER: B256 = b256!("2170c741c41531aec20e7c107c24eecfdd15e69c9bb0a8dd37b1840b9e0b207b");

/// One tx worth looking at: it touched at least two pools.
#[derive(Debug, Clone, PartialEq)]
pub struct Candidate {
    pub tx: B256,
    pub block: u64,
    pub tx_index: u64,
    pub swaps: u32,
    /// Venue tags in log order, e.g. "v3,v2,v4".
    pub venues: String,
}

fn venue(t0: B256) -> Option<&'static str> {
    if t0 == SWAP_V3 {
        Some("v3")
    } else if t0 == SWAP_PANCAKE_V3 {
        Some("pcs3")
    } else if t0 == SYNC_V2 || t0 == SYNC_U256 {
        Some("v2")
    } else if t0 == SWAP_V4 {
        Some("v4")
    } else {
        None
    }
}

/// Txs with two or more swaps, from the pool logs of one block range.
pub fn candidates(logs: &[Log]) -> Vec<Candidate> {
    let mut by_tx: BTreeMap<(u64, u64), Candidate> = BTreeMap::new();
    for l in logs {
        let Some(t0) = l.topics().first() else { continue };
        let Some(v) = venue(*t0) else { continue };
        let (Some(tx), Some(block), Some(idx)) = (l.transaction_hash, l.block_number, l.transaction_index) else {
            continue;
        };
        let c = by_tx.entry((block, idx)).or_insert(Candidate { tx, block, tx_index: idx, swaps: 0, venues: String::new() });
        c.swaps += 1;
        if !c.venues.is_empty() {
            c.venues.push(',');
        }
        c.venues.push_str(v);
    }
    by_tx.into_values().filter(|c| c.swaps >= 2).collect()
}

/// What one rival tx earned and paid.
#[derive(Debug, Clone, PartialEq)]
pub struct RivalArb {
    pub tx: B256,
    pub block: u64,
    pub tx_index: u64,
    pub from: Address,
    /// The contract the EOA called (the bot).
    pub to: Address,
    /// Where the bot sent its profit, when it does not keep it.
    pub payout: Option<Address>,
    pub swaps: u32,
    pub venues: String,
    pub gas_used: u64,
    pub effective_gas_price: u128,
    pub profit_usd: f64,
    pub fee_usd: f64,
    pub tip_usd: f64,
    /// Tokens with a positive delta we could not price (profit is understated).
    pub unpriced: u32,
}

fn hex_u128(v: Option<&serde_json::Value>) -> Option<u128> {
    u128::from_str_radix(v?.as_str()?.trim_start_matches("0x"), 16).ok()
}

fn addr(v: Option<&serde_json::Value>) -> Option<Address> {
    Address::from_str(v?.as_str()?).ok()
}

fn topic_addr(t: &str) -> Option<Address> {
    let b = B256::from_str(t).ok()?;
    Some(Address::from_word(b))
}

/// Read one raw JSON receipt. Returns None when the tx failed, was not a contract
/// call, or was not a cycle that left the bot with more of something and less of nothing
/// (an ordinary multi-hop user swap spends one token to get another).
/// Bump when `analyze` changes what counts as an arb; rows recorded under an older rule are
/// dropped at startup so the report never mixes the two.
pub const RIVALS_VERSION: &str = "3";

pub fn analyze(rc: &serde_json::Value, cand: &Candidate, base_fee: u128, oracle: &Oracle, weth: Address) -> Option<RivalArb> {
    if hex_u128(rc.get("status")) != Some(1) {
        return None;
    }
    let from = addr(rc.get("from"))?;
    let to = addr(rc.get("to"))?;
    let logs = rc.get("logs")?.as_array()?;

    let mut emitters = HashSet::new();
    let mut loggers = HashSet::new(); // every contract that emitted a log in this tx
    let mut managers = HashSet::new(); // v4 PoolManagers: they emit Swap and pay out via take()
    let mut transfers = Vec::new();
    for l in logs {
        let topics: Vec<&str> = l.get("topics")?.as_array()?.iter().filter_map(|t| t.as_str()).collect();
        let Some(t0) = topics.first().and_then(|t| B256::from_str(t).ok()) else { continue };
        let emitter = addr(l.get("address"))?;
        loggers.insert(emitter);
        if venue(t0).is_some() || t0 == SWAP_BALANCER {
            emitters.insert(emitter);
        }
        if t0 == SWAP_V4 {
            managers.insert(emitter);
        }
        if t0 == TRANSFER && topics.len() == 3 {
            let data = l.get("data")?.as_str()?.trim_start_matches("0x");
            let amount = U256::from_str_radix(if data.is_empty() { "0" } else { data }, 16).ok()?;
            transfers.push((emitter, topic_addr(topics[1])?, topic_addr(topics[2])?, amount));
        }
    }

    // A payout address: paid by the bot contract, never pays anyone itself, and emits no
    // log. A venue we don't decode (Curve, Aave, a settlement contract) emits its own events
    // or sends tokens back; taking it for the payout booked what the bot paid it as profit
    // (live data 2026-12-05: a v3 -> v4 -> Curve cycle netting ~$58 was recorded as $4,980).
    let senders: HashSet<Address> = transfers.iter().map(|(_, f, _, _)| *f).collect();
    let mut paid: HashMap<Address, u32> = HashMap::new();
    for (_, f, t, _) in &transfers {
        if *f == to
            && *t != Address::ZERO
            && *t != from
            && !emitters.contains(t)
            && !loggers.contains(t)
            && !senders.contains(t)
        {
            *paid.entry(*t).or_default() += 1;
        }
    }
    let payout = paid.into_iter().max_by_key(|(_, n)| *n).map(|(a, _)| a);
    let mut set = vec![to, from];
    if let Some(p) = payout {
        set.push(p);
    }
    let inside = |a: &Address| set.contains(a);

    // Net token flow into the bot's side. A WETH burn (unwrap) counts as an outflow and a
    // mint (wrap) as an inflow: the native ETH usually goes to or comes from a v4 PoolManager
    // settle/take that emits no Transfer. Treating a burn as "kept" overstated profit badly
    // (a 0.083 WETH -> 136 USDC single swap read as $136 profit). This errs low instead.
    //
    // An arb is a closed loop: every token it ends up with more of, it also paid out in the
    // same tx, and it got back less than double what it paid. Without that, gains whose cost
    // is invisible in Transfer logs pass as profit: native ETH sent as msg.value to a router
    // or aggregator, or an LP withdrawing a position (live data 2026-11-29: the Uniswap v3
    // position manager, the LI.FI router and one $6.2k "arb" were all of this kind). The one
    // exception is a token paid out by a v4 PoolManager: flash accounting nets the deltas
    // inside the manager, so an arb may only take() its profit and never transfer it in.
    let mut net: HashMap<Address, (U256, U256, bool)> = HashMap::new(); // (in, out, in only via v4 take)
    for (token, f, t, amt) in &transfers {
        let e = net.entry(*token).or_insert((U256::ZERO, U256::ZERO, true));
        if inside(t) && !inside(f) {
            e.0 += *amt;
            e.2 &= managers.contains(f);
        } else if inside(f) && !inside(t) {
            e.1 += *amt;
        }
    }
    let mut profit_usd = 0.0;
    let mut unpriced = 0;
    let mut gained = false;
    for (token, (i, o, v4_take)) in &net {
        if o > i {
            return None; // spent a token: a swap, not an arb
        }
        if i > o && !v4_take && (o.is_zero() || *i - *o > *o) {
            return None; // a gain with no matching outlay: the cost was paid somewhere we can't see
        }
        if i > o {
            gained = true;
            let d = crate::events::u256_to_f64(*i - *o);
            match oracle.usd(*token, d) {
                Some(u) => profit_usd += u,
                None => unpriced += 1,
            }
        }
    }
    if !gained {
        return None;
    }

    let gas_used = hex_u128(rc.get("gasUsed"))? as u64;
    let egp = hex_u128(rc.get("effectiveGasPrice")).unwrap_or(base_fee);
    let usd = |wei: f64| oracle.usd(weth, wei).unwrap_or(0.0);
    let fee_usd = usd(egp as f64 * gas_used as f64);
    let tip_usd = usd(egp.saturating_sub(base_fee) as f64 * gas_used as f64);
    Some(RivalArb {
        tx: cand.tx,
        block: cand.block,
        tx_index: cand.tx_index,
        from,
        to,
        payout,
        swaps: cand.swaps,
        venues: cand.venues.clone(),
        gas_used,
        effective_gas_price: egp,
        profit_usd,
        fee_usd,
        tip_usd,
        unpriced,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::{Bytes, LogData};
    use serde_json::json;

    fn pad(a: &str) -> String {
        format!("0x{:0>64}", a.trim_start_matches("0x"))
    }

    const BOT: &str = "0x00000000000000000000000000000000000000b0";
    const EOA: &str = "0x00000000000000000000000000000000000000e0";
    const PAY: &str = "0x00000000000000000000000000000000000000f0";
    const POOL1: &str = "0x0000000000000000000000000000000000000101";
    const POOL2: &str = "0x0000000000000000000000000000000000000102";
    const USDC: &str = "0xaf88d065e77c8cc2239327c5edb3a432268e5831";
    const WETH: &str = "0x82af49447d8a07e3bd95bd0d56f35241523fbab1";

    fn transfer(token: &str, f: &str, t: &str, amt: u64) -> serde_json::Value {
        json!({"address": token, "topics": [format!("{TRANSFER:#x}"), pad(f), pad(t)], "data": format!("0x{amt:064x}")})
    }
    fn swap(pool: &str) -> serde_json::Value {
        json!({"address": pool, "topics": [format!("{SWAP_V3:#x}"), pad(BOT), pad(BOT)], "data": "0x"})
    }
    fn oracle() -> Oracle {
        Oracle::new(WETH.parse().unwrap(), vec![USDC.parse().unwrap()])
    }
    fn cand() -> Candidate {
        Candidate { tx: B256::repeat_byte(7), block: 10, tx_index: 2, swaps: 2, venues: "v3,v3".into() }
    }
    fn receipt(logs: Vec<serde_json::Value>) -> serde_json::Value {
        json!({"status": "0x1", "from": EOA, "to": BOT, "gasUsed": "0x186a0", "effectiveGasPrice": "0x3b9aca00", "logs": logs})
    }

    #[test]
    fn topics_match_signatures() {
        use alloy::primitives::keccak256;
        assert_eq!(keccak256("Transfer(address,address,uint256)"), TRANSFER);
        assert_eq!(keccak256("Swap(bytes32,address,address,uint256,uint256)"), SWAP_BALANCER);
    }

    #[test]
    fn cycle_with_payout_is_an_arb() {
        // USDC -> pool1 -> WETH -> pool2 -> USDC, 5 USDC profit forwarded to PAY.
        let rc = receipt(vec![
            transfer(USDC, BOT, POOL1, 100_000_000),
            transfer(WETH, POOL1, BOT, 1_000),
            swap(POOL1),
            transfer(WETH, BOT, POOL2, 1_000),
            transfer(USDC, POOL2, BOT, 105_000_000),
            swap(POOL2),
            transfer(USDC, BOT, PAY, 5_000_000),
        ]);
        let a = analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).unwrap();
        assert_eq!(a.payout, Some(PAY.parse().unwrap()));
        assert!((a.profit_usd - 5.0).abs() < 1e-9, "{}", a.profit_usd);
        assert_eq!(a.unpriced, 0);
        assert_eq!(a.to, BOT.parse::<Address>().unwrap());
    }

    #[test]
    fn undecoded_venue_is_not_the_payout() {
        // USDC -> pool1 -> WETH -> CURVE -> USDC: Curve emits its own event, not a Swap we
        // decode. Paying it must stay an outflow; the profit is the 2 USDC the bot keeps.
        const CURVE: &str = "0x0000000000000000000000000000000000000c0e";
        let rc = receipt(vec![
            transfer(USDC, BOT, POOL1, 100_000_000),
            transfer(WETH, POOL1, BOT, 1_000),
            swap(POOL1),
            transfer(WETH, BOT, CURVE, 1_000),
            json!({"address": CURVE, "topics": [pad("0xabc")], "data": "0x"}),
            transfer(USDC, CURVE, BOT, 102_000_000),
        ]);
        let a = analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).unwrap();
        assert_eq!(a.payout, None);
        assert!((a.profit_usd - 2.0).abs() < 1e-9, "{}", a.profit_usd);
    }

    #[test]
    fn user_multi_hop_swap_is_not_an_arb() {
        // Router spends the user's USDC and delivers WETH: the user side loses USDC.
        let rc = receipt(vec![
            transfer(USDC, EOA, POOL1, 100_000_000),
            swap(POOL1),
            transfer(WETH, POOL2, EOA, 1_000),
            swap(POOL2),
        ]);
        assert!(analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).is_none());
    }

    #[test]
    fn unwrap_to_pay_native_is_an_outflow() {
        // Bot unwraps WETH (burn to 0x0) to pay a v4 PoolManager in native ETH and gets USDC:
        // a one-way trade, not a profit.
        let rc = receipt(vec![
            transfer(WETH, BOT, "0x0000000000000000000000000000000000000000", 83_000),
            swap(POOL1),
            transfer(USDC, POOL1, BOT, 136_000_000),
            swap(POOL2),
        ]);
        assert!(analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).is_none());
    }

    #[test]
    fn gain_without_outlay_is_not_an_arb() {
        // Router paid in native ETH (msg.value, no Transfer) delivers USDC to the user; an LP
        // withdrawal looks the same. Both used to read as pure profit.
        let rc = receipt(vec![
            swap(POOL1),
            transfer(WETH, POOL1, POOL2, 1_000),
            swap(POOL2),
            transfer(USDC, POOL2, EOA, 3_000_000_000),
        ]);
        assert!(analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).is_none());
    }

    #[test]
    fn gain_larger_than_outlay_is_not_an_arb() {
        // Pays 1 USDC, gets 50 back: something other than the swaps paid for it.
        let rc = receipt(vec![
            transfer(USDC, BOT, POOL1, 1_000_000),
            swap(POOL1),
            swap(POOL2),
            transfer(USDC, POOL2, BOT, 50_000_000),
        ]);
        assert!(analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).is_none());
    }

    #[test]
    fn v4_take_of_net_profit_is_an_arb() {
        // Two v4 swaps settle inside the PoolManager; the bot only take()s 2 USDC of profit.
        let pm = "0x0000000000000000000000000000000000000400";
        let v4 = |id: u8| json!({"address": pm, "topics": [format!("{SWAP_V4:#x}"), format!("0x{:064x}", id), pad(BOT)], "data": "0x"});
        let rc = receipt(vec![v4(1), v4(2), transfer(USDC, pm, BOT, 2_000_000)]);
        let a = analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).unwrap();
        assert!((a.profit_usd - 2.0).abs() < 1e-9, "{}", a.profit_usd);
    }

    #[test]
    fn failed_tx_is_skipped() {
        let mut rc = receipt(vec![]);
        rc["status"] = json!("0x0");
        assert!(analyze(&rc, &cand(), 0, &oracle(), WETH.parse().unwrap()).is_none());
    }

    #[test]
    fn candidates_need_two_swaps() {
        let mk = |idx: u64, t0: B256| Log {
            inner: alloy::primitives::Log {
                address: Address::ZERO,
                data: LogData::new_unchecked(vec![t0], Bytes::new()),
            },
            block_hash: None,
            block_number: Some(5),
            block_timestamp: None,
            transaction_hash: Some(B256::repeat_byte(idx as u8)),
            transaction_index: Some(idx),
            log_index: Some(0),
            removed: false,
        };
        let logs = vec![mk(1, SWAP_V3), mk(1, SWAP_V4), mk(2, SYNC_V2), mk(3, B256::ZERO), mk(3, SWAP_V3)];
        let c = candidates(&logs);
        assert_eq!(c.len(), 1);
        assert_eq!(c[0].tx_index, 1);
        assert_eq!(c[0].venues, "v3,v4");
    }
}
