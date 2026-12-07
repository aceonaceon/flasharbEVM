//! Initialized ticks for candidate routes. Pool state comes from ordered logs.
//! Both multicall stages read the same block. Each complete range is reusable
//! until the next state change of its pool or the next block.

use crate::amm::{ClState, TickRange};
use crate::config::{Config, FactoryKind};
use crate::events::{signed_net, u256_to_f64, PoolEvent, Update};
use crate::ledger::PoolRow;
use crate::rpc::Rpc;
use alloy::primitives::{Address, Bytes, B256, U256};
use anyhow::Result;
use std::collections::HashMap;

#[derive(Clone, Copy, Debug)]
pub enum Target {
    V3(Address),
    V4 { view: Address, id: B256 },
}

#[derive(Clone, Copy)]
enum Read {
    Slot0,
    Liquidity,
    Bitmap(i32),
    Tick(i32),
}

impl Target {
    pub fn for_pool(row: &PoolRow, cfg: &Config) -> Option<Self> {
        if !row.verified || !row.info.is_cl || row.info.tick_spacing <= 0 {
            return None;
        }
        if row.info.venue == "uniswap_v4" && Some(row.factory) == cfg.v4.pool_manager {
            // The full verified PoolId is stored in the discovery note on disk.
            let id = row.note.strip_prefix("v4 ")?.split(';').next()?.parse().ok()?;
            return Some(Self::V4 { view: cfg.v4.state_view?, id });
        }
        let univ3 = cfg.factory(row.factory).map_or_else(
            || row.info.venue.starts_with("other_v3_"),
            |f| f.kind == FactoryKind::Univ3,
        );
        univ3.then_some(Self::V3(row.info.address))
    }

    fn call(self, read: Read) -> (Address, Bytes) {
        let (v3, v4, index): (u32, u32, Option<i32>) = match read {
            Read::Slot0 => (0x3850c7bd, 0xc815641c, None),
            Read::Liquidity => (0x1a686502, 0xfa6793d5, None),
            Read::Bitmap(word) => (0x5339c296, 0x1c7ccb4c, Some(word)),
            Read::Tick(tick) => (0xf30dba93, 0xcaedab54, Some(tick)),
        };
        let (to, mut data) = match self {
            Self::V3(pool) => (pool, v3.to_be_bytes().to_vec()),
            Self::V4 { view, id } => {
                let mut data = v4.to_be_bytes().to_vec();
                data.extend_from_slice(id.as_slice());
                (view, data)
            }
        };
        if let Some(index) = index {
            let mut arg = [if index < 0 { 0xff } else { 0 }; 32];
            arg[28..].copy_from_slice(&index.to_be_bytes());
            data.extend_from_slice(&arg);
        }
        (to, data.into())
    }
}

pub struct Request {
    pub pool: Address,
    pub target: Target,
    pub state: ClState,
    pub spacing: i32,
}

struct Pending {
    request: Request,
    range: TickRange,
    check_state: bool,
    valid: bool,
}

#[derive(Clone, Copy)]
struct Change {
    tx: u64,
    lower: i32,
    upper: i32,
    delta: i128,
}

#[derive(Default)]
pub struct TickBook {
    pub targets: HashMap<Address, Target>,
    block: Option<u64>,
    ranges: HashMap<Address, Option<TickRange>>,
    last_update: HashMap<(u64, Address), u64>,
    changes: HashMap<(u64, Address), Vec<Change>>,
}

impl TickBook {
    pub fn prepare_batch(&mut self, events: &[PoolEvent]) {
        self.changes.clear();
        self.last_update.clear();
        for ev in events {
            if !self.targets.contains_key(&ev.pool) { continue; }
            self.last_update.insert((ev.block, ev.pool), ev.tx_index);
            if let Update::Liquidity { lower, upper, delta } = ev.update {
                self.changes.entry((ev.block, ev.pool)).or_default().push(Change { tx: ev.tx_index, lower, upper, delta });
            }
        }
    }

    pub fn invalidate(&mut self, pool: Address) {
        self.ranges.remove(&pool);
    }

    pub fn range(&self, pool: Address) -> Option<&TickRange> {
        self.ranges.get(&pool)?.as_ref()
    }

    pub async fn load(&mut self, rpc: Option<&Rpc>, block: u64, tx: u64, n: u32, requests: Vec<Request>) {
        if self.block != Some(block) {
            self.ranges.clear();
            self.block = Some(block);
        }
        let mut pending = Vec::new();
        for request in requests {
            if self.ranges.contains_key(&request.pool) { continue; }
            // Cache incomplete reads too, so other rotations don't retry a bad pool.
            self.ranges.insert(request.pool, None);
            let radius = i64::from(n) * i64::from(request.spacing);
            let low = (i64::from(request.state.tick) - radius).max(-887272) as i32;
            let high = (i64::from(request.state.tick) + radius).min(887272) as i32;
            // slot0/liquidity are end-of-block reads. Verify them against the
            // event state only once this pool has reached its last tx in the block.
            let check_state = self.last_update.get(&(block, request.pool)).is_none_or(|last| *last <= tx);
            pending.push(Pending { request, check_state, range: TickRange { low, high, ..Default::default() }, valid: true });
        }
        let Some(rpc) = rpc else { return };
        if pending.is_empty() { return; }
        if let Err(e) = fetch(rpc, block, &mut pending).await {
            tracing::warn!(block, error = %e, "tick multicall failed");
            return;
        }
        for mut p in pending {
            if !p.valid { continue; }
            if let Some(changes) = self.changes.get(&(block, p.request.pool)) {
                // eth_call sees end-of-block. Undo later transactions in reverse
                // order, including boundaries a later burn removed from the bitmap.
                if !rewind(&mut p.range, changes, tx) { continue; }
            }
            self.ranges.insert(p.request.pool, Some(p.range));
        }
    }
}

fn rewind(range: &mut TickRange, changes: &[Change], tx: u64) -> bool {
    for c in changes.iter().rev().take_while(|c| c.tx > tx) {
        for (tick, lower) in [(c.lower, true), (c.upper, false)] {
            if tick <= range.low || tick >= range.high { continue; }
            let net = range.net.entry(tick).or_default();
            let Some(value) = (if lower { net.checked_sub(c.delta) } else { net.checked_add(c.delta) }) else {
                return false;
            };
            *net = value;
        }
    }
    true
}

async fn fetch(rpc: &Rpc, block: u64, pending: &mut [Pending]) -> Result<()> {
    let mut indices = Vec::new();
    let mut calls = Vec::new();
    let checks: Vec<usize> = (0..pending.len()).filter(|&i| pending[i].check_state).collect();
    for &i in &checks {
        let target = pending[i].request.target;
        calls.extend([target.call(Read::Slot0), target.call(Read::Liquidity)]);
    }
    for (i, p) in pending.iter().enumerate() {
        let spacing = p.request.spacing;
        // At the window edges no liquidityNet is consumed. At the default
        // radius this leaves at most 100 tick reads per pool (300 per triangle).
        let first = p.range.low.div_euclid(spacing) + 1;
        let last = (p.range.high - 1).div_euclid(spacing);
        if first > last { continue; }
        for word in first.div_euclid(256)..=last.div_euclid(256) {
            indices.push((i, word, first, last));
            calls.push(p.request.target.call(Read::Bitmap(word)));
        }
    }
    let mut words = rpc.tick_multicall(calls, block).await?.into_iter();
    for i in checks {
        // Multicall verifies result counts and preserves order through splits.
        let slot = words.next().flatten();
        let liquidity = words.next().flatten();
        let actual = slot.as_ref().zip(liquidity.as_ref())
            .and_then(|(s, l)| read_state(s, l));
        let expected = pending[i].request.state;
        pending[i].valid = actual.is_some_and(|s| s.tick == expected.tick &&
            s.sqrt_price_x96 == expected.sqrt_price_x96 && s.liquidity == expected.liquidity);
    }
    let mut calls = Vec::new();
    let mut ticks = Vec::new();
    for ((i, word, first, last), raw) in indices.into_iter().zip(words) {
        let p = &mut pending[i];
        let Some(raw) = raw.filter(|v| v.len() == 32) else {
            p.valid = false;
            continue;
        };
        if !p.valid { continue; }
        let bits = U256::from_be_slice(&raw);
        for tick in initialized_ticks(bits, word, first, last, p.request.spacing) {
            ticks.push((i, tick));
            calls.push(p.request.target.call(Read::Tick(tick)));
        }
    }
    for ((i, tick), raw) in ticks.into_iter().zip(rpc.tick_multicall(calls, block).await?) {
        let p = &mut pending[i];
        if let Some(net) = raw.as_ref().and_then(|raw| decode_tick(raw)) {
            p.range.net.insert(tick, net);
        } else {
            p.valid = false;
        }
    }
    Ok(())
}

fn initialized_ticks(bits: U256, word: i32, first: i32, last: i32, spacing: i32) -> impl Iterator<Item = i32> {
    (first.max(word * 256)..=last.min(word * 256 + 255))
        .filter(move |&compressed| bits.bit(compressed.rem_euclid(256) as usize))
        .map(move |compressed| compressed * spacing)
}

fn read_state(slot: &[u8], liquidity: &[u8]) -> Option<ClState> {
    Some(ClState {
        sqrt_price_x96: u256_to_f64(U256::from_be_slice(slot.get(..32)?)),
        tick: i32::try_from(signed_net(slot.get(32..64)?)?).ok()?,
        liquidity: u128::try_from(U256::from_be_slice(liquidity.get(..32)?)).ok()?,
    })
}

fn decode_tick(raw: &[u8]) -> Option<i128> {
    let gross = u128::try_from(U256::from_be_slice(raw.get(..32)?)).ok()?;
    let net = signed_net(raw.get(32..64)?)?;
    (gross > 0 && net.unsigned_abs() <= gross).then_some(net)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy::primitives::keccak256;

    #[test]
    fn bitmap_and_net_decode_negative_ticks_without_extending_the_window() {
        let bits = U256::from(3) << 254 | U256::from(1);
        assert_eq!(initialized_ticks(bits, -1, -2, 0, 10).collect::<Vec<_>>(), [-20, -10]);
        assert_eq!(initialized_ticks(U256::from(3), 0, -2, 0, 10).collect::<Vec<_>>(), [0]);
        let mut raw = U256::from(10).to_be_bytes::<32>().to_vec();
        raw.extend_from_slice(&[0xff; 32]);
        assert_eq!(decode_tick(&raw), Some(-1));
        raw[32] = 0;
        assert!(decode_tick(&raw).is_none());
    }

    #[test]
    fn v3_and_stateview_calldata_use_signed_indices_and_full_id() {
        let view = Address::repeat_byte(1);
        let id = B256::repeat_byte(2);
        for (read, v3, v4, signed) in [
            (Read::Slot0, "slot0()", "getSlot0(bytes32)", false),
            (Read::Liquidity, "liquidity()", "getLiquidity(bytes32)", false),
            (Read::Bitmap(-1), "tickBitmap(int16)", "getTickBitmap(bytes32,int16)", true),
            (Read::Tick(-1), "ticks(int24)", "getTickLiquidity(bytes32,int24)", true),
        ] {
            for (target, sig, offset) in [(Target::V3(view), v3, 4), (Target::V4 { view, id }, v4, 36)] {
                let (to, data) = target.call(read);
                assert_eq!(to, view);
                assert_eq!(&data[..4], &keccak256(sig)[..4]);
                if offset == 36 { assert_eq!(&data[4..36], id.as_slice()); }
                assert_eq!(data.len(), offset + if signed { 32 } else { 0 });
                if signed { assert_eq!(&data[offset..], &[0xff; 32]); }
            }
        }
    }

    #[tokio::test]
    async fn candidate_gate_cache_and_opportunity_use_the_same_route() {
        use crate::detector::{Detector, PoolInfo};
        use crate::price::Oracle;
        use std::path::Path;

        let cfg = Config::load(Path::new(concat!(env!("CARGO_MANIFEST_DIR"), "/config.toml"))).unwrap();
        let (a, b) = (Address::repeat_byte(1), Address::repeat_byte(2));
        let (p, q) = (Address::repeat_byte(3), Address::repeat_byte(4));
        let event = |pool, tick: i32, tx| PoolEvent {
            block: 1, tx_index: tx, tx_hash: B256::ZERO, log_index: 0, pool, v4: None,
            update: Update::Cl {
                sqrt_price_x96: 2f64.powi(96) * (0.0001_f64.ln_1p() * (tick as f64 + 0.4) / 2.0).exp(),
                liquidity: 1_000_000_000_000_000, tick, fee: None, sender: Address::ZERO,
            },
        };
        // Capped gross < $400, full-range gross > $12,000. Only the middle
        // threshold should request a range, even when the reader is unavailable.
        for (threshold, candidate, opens) in [(1.0, false, true), (1000.0, true, false), (20000.0, false, false)] {
            let mut detect = cfg.detect.clone();
            detect.min_gross_usd = threshold;
            let mut d = Detector::new(detect, Oracle::new(Address::ZERO, vec![a, b]), vec![a, b]);
            for (pool, tick) in [(p, 0), (q, 100)] {
                d.add_pool(PoolInfo {
                    address: pool, venue: "uniswap_v3".into(), token0: a, token1: b,
                    fee_ppm: 0, is_cl: true, tick_spacing: 1, inverted: false,
                });
                d.ticks.targets.insert(pool, Target::V3(pool));
                d.on_event(&event(pool, tick, 0), None).await;
            }
            d.finish_tx(None).await;
            assert_eq!(d.ticks.ranges.contains_key(&p), candidate);
            assert_eq!(d.open_count(), usize::from(opens));
            if !candidate { continue; }

            d.on_event(&event(p, 0, 1), None).await;
            for (pool, tick) in [(p, 0), (q, 100)] {
                d.ticks.ranges.insert(pool, Some(TickRange { low: tick - 50, high: tick + 50, ..Default::default() }));
            }
            d.finish_tx(None).await;
            assert_eq!(d.open_count(), 1);
            for delta in [1, -1] {
                d.on_event(&PoolEvent {
                    update: Update::Liquidity { lower: -10, upper: 10, delta }, ..event(p, 0, 2)
                }, None).await;
                assert!(d.ticks.range(p).is_none());
                assert!(d.ticks.range(q).is_some());
                d.ticks.ranges.insert(p, Some(TickRange::default()));
            }
            d.on_event(&event(q, 0, 2), None).await;
            assert!(d.ticks.range(q).is_none());
            let done = d.finish_tx(None).await;
            assert_eq!(done.len(), 1);
            assert_eq!(done[0].depth_model, "ticks");
            assert!(done[0].gross_usd > 12000.0);
            d.ticks.load(None, 2, 0, 50, Vec::new()).await;
            assert!(d.ticks.ranges.is_empty());
        }
    }

    #[test]
    fn later_liquidity_changes_are_rewound_even_if_the_tick_was_cleared() {
        let mut range = TickRange { low: -100, high: 100, ..Default::default() };
        let changes = [
            Change { tx: 3, lower: -10, upper: 10, delta: 100 },
            Change { tx: 4, lower: -10, upper: 10, delta: -100 },
        ];
        assert!(rewind(&mut range, &changes, 3));
        assert_eq!(range.net[&-10], 100);
        assert_eq!(range.net[&10], -100);
    }
}
