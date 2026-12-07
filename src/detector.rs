//! Opportunity detector. Tick reads are deferred until a route clears the uncapped filter.
//!
//! Events are applied in chain order. Pairs are only evaluated at transaction
//! boundaries: a multi-hop router trade moves several pools inside one tx, and
//! the intermediate states would otherwise look like fake price gaps.
//!
//! An opportunity opens when two verified pools of the same pair, or three pools
//! that form a triangle (A/B, B/C, C/A with C a major token), show a gross
//! arbitrage profit (after every swap fee) above `min_gross_usd`. It closes at
//! the first transaction after which the profit falls below half that level.
//! The closing transaction is classified as:
//! - `Arb`: it touched both pools, i.e. someone else took the arbitrage;
//! - `Organic`: ordinary flow moved one pool back;
//! - `Stale`: still open after `STALE_BLOCKS` (tick-range limits, a bad token, etc.).

use crate::amm::{best_arb, cycle_optimum, gap_pct, tick_optimum, ClState, Leg, Reserves, Walk};
use crate::config::DetectCfg;
use crate::depth::{Request, TickBook};
use crate::rpc::Rpc;
use crate::events::{PoolEvent, Update};
use crate::price::Oracle;
use alloy::primitives::{Address, B256};
use std::collections::{HashMap, HashSet};

/// About 10 minutes of Arbitrum blocks; the default for `detect.stale_blocks`.
pub const STALE_BLOCKS: u64 = 2_400;

/// Most triangles evaluated per transaction, so a tx touching a WETH pool can't stall a batch.
const MAX_TRIANGLES_PER_TX: usize = 4_000;

/// Pools of an opportunity, sorted; a two-pool one has `Address::ZERO` in the last slot.
type Key = [Address; 3];

#[derive(Debug, Clone)]
pub struct PoolInfo {
    pub address: Address,
    pub venue: String,
    pub token0: Address,
    pub token1: Address,
    pub fee_ppm: u32,
    pub is_cl: bool,
    /// CL pools only; 0 when unknown (treated as one tick, the conservative case).
    pub tick_spacing: i32,
    /// The pool's own token order is the reverse of (token0, token1). Only for v4 pools in
    /// native ETH: ETH (address 0) is filed as WETH, which can sort after the other token.
    pub inverted: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseKind {
    Arb,
    Organic,
    Stale,
}

impl CloseKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Arb => "arb",
            Self::Organic => "organic",
            Self::Stale => "stale",
        }
    }
}

#[derive(Debug, Clone)]
pub struct Opportunity {
    pub pool_a: Address,
    pub pool_b: Address,
    /// Third pool of a triangle; None for a two-pool opportunity.
    pub pool_c: Option<Address>,
    pub venue_a: String,
    pub venue_b: String,
    pub venue_c: Option<String>,
    pub token0: Address,
    pub token1: Address,
    /// Third token of a triangle.
    pub token2: Option<Address>,
    pub major: bool,
    pub open_block: u64,
    pub open_tx: B256,
    /// Model used for the opening gross. The peak can reflect later observations.
    pub depth_model: &'static str,
    pub gross_usd: f64,
    pub peak_usd: f64,
    pub gap_pct: f64,
    pub suspect: bool,
    pub min_depth_usd: f64,
    pub close_block: u64,
    pub close_tx: Option<B256>,
    pub close_kind: CloseKind,
    pub closer_sender: Option<Address>,
}

impl Opportunity {
    pub fn delay_blocks(&self) -> u64 {
        self.close_block.saturating_sub(self.open_block)
    }
    pub fn hops(&self) -> u8 {
        if self.pool_c.is_some() {
            3
        } else {
            2
        }
    }
    pub fn same_block(&self) -> bool {
        self.close_kind != CloseKind::Stale && self.close_block == self.open_block
    }
}

#[derive(Clone, Copy)]
struct Quote {
    usd: f64,
    model: &'static str,
}

impl Quote {
    fn capped(usd: f64) -> Self {
        Self { usd, model: "capped" }
    }
}

struct Open {
    opp: Opportunity,
}

struct CurrentTx {
    block: u64,
    tx_index: u64,
    hash: B256,
    pools: Vec<Address>,
    /// Liquidity-only updates reprice a route but do not identify an arbitrage taker.
    traded: HashSet<Address>,
    senders: HashMap<Address, Address>,
}

pub struct Detector {
    cfg: DetectCfg,
    majors: HashSet<Address>,
    pools: HashMap<Address, PoolInfo>,
    state: HashMap<Address, Reserves>,
    cl: HashMap<Address, ClState>,
    pub ticks: TickBook,
    charged_fees: HashMap<Address, u32>,
    by_pair: HashMap<(Address, Address), Vec<Address>>,
    by_token: HashMap<Address, Vec<Address>>,
    open: HashMap<Key, Open>,
    pub oracle: Oracle,
    cur: Option<CurrentTx>,
    /// When false, state and prices are updated but no opportunity is opened (warm-up).
    pub recording: bool,
    last_block: u64,
    /// v2 pools whose fee is a guess from config: measure it from their swaps.
    measure_fee: HashMap<Address, Vec<f64>>,
    /// Fees measured and applied since the caller last drained this (pool, fee_ppm).
    pub fee_changes: Vec<(Address, u32)>,
}

/// Swaps needed before a measured fee replaces the guessed one.
const FEE_SAMPLES: usize = 5;

impl Detector {
    pub fn new(cfg: DetectCfg, oracle: Oracle, majors: Vec<Address>) -> Self {
        Self {
            cfg,
            majors: majors.into_iter().collect(),
            pools: HashMap::new(),
            state: HashMap::new(),
            cl: HashMap::new(),
            ticks: TickBook::default(),
            charged_fees: HashMap::new(),
            by_pair: HashMap::new(),
            by_token: HashMap::new(),
            open: HashMap::new(),
            oracle,
            cur: None,
            recording: true,
            last_block: 0,
            measure_fee: HashMap::new(),
            fee_changes: Vec::new(),
        }
    }

    /// Measure this v2 pool's fee from its next swaps instead of trusting the configured one.
    pub fn measure_fee(&mut self, pool: Address) {
        self.measure_fee.entry(pool).or_default();
    }

    /// Fee implied by one v2 swap, from the post-swap reserves already applied by its Sync:
    /// out = y g in / (x + g in) on the pre-swap reserves, so g = out x / (in (y - out)).
    fn on_v2_swap(&mut self, pool: Address, in0: f64, in1: f64, out0: f64, out1: f64) {
        let Some(r) = self.state.get(&pool) else { return };
        let (x_post, y_post, dx, dy) = match (in0 > 0.0, in1 > 0.0) {
            (true, false) if out1 > 0.0 && out0 == 0.0 => (r.r0, r.r1, in0, out1),
            (false, true) if out0 > 0.0 && out1 == 0.0 => (r.r1, r.r0, in1, out0),
            _ => return, // flash swap or two-sided: no clean reading
        };
        let (x, y) = (x_post - dx, y_post + dy);
        if !(x > 0.0) || !(y > dy) || dx < 1e3 {
            return;
        }
        let g = dy * x / (dx * (y - dy));
        if !(0.9..=1.0).contains(&g) {
            return; // fee-on-transfer token or a donation: not a fee reading
        }
        let Some(samples) = self.measure_fee.get_mut(&pool) else { return };
        samples.push(g);
        if samples.len() < FEE_SAMPLES {
            return;
        }
        let mut s = std::mem::take(samples);
        self.measure_fee.remove(&pool);
        s.sort_by(|a, b| a.total_cmp(b));
        let fee = (((1.0 - s[s.len() / 2]) * 1e6 / 10.0).round() * 10.0) as u32;
        if let Some(info) = self.pools.get_mut(&pool) {
            if fee.abs_diff(info.fee_ppm) > 100 {
                info.fee_ppm = fee;
                if let Some(r) = self.state.get_mut(&pool) {
                    r.gamma = crate::amm::gamma(fee);
                }
            }
            self.fee_changes.push((pool, fee));
        }
    }

    pub fn add_pool(&mut self, info: PoolInfo) {
        let key = (info.token0, info.token1);
        let list = self.by_pair.entry(key).or_default();
        if !list.contains(&info.address) {
            list.push(info.address);
        }
        for t in [info.token0, info.token1] {
            let list = self.by_token.entry(t).or_default();
            if !list.contains(&info.address) {
                list.push(info.address);
            }
        }
        self.pools.insert(info.address, info);
    }

    pub fn open_count(&self) -> usize {
        self.open.len()
    }

    /// Apply one event. Returns opportunities that finished as a result.
    pub async fn on_event(&mut self, ev: &PoolEvent, rpc: Option<&Rpc>) -> Vec<Opportunity> {
        let mut done = Vec::new();
        let Some(info) = self.pools.get(&ev.pool) else { return done };
        let is_cl_event = matches!(ev.update, Update::Cl { .. } | Update::Liquidity { .. });
        if info.is_cl != is_cl_event { return done; }
        let (fee, ts, inverted) = (info.fee_ppm, info.tick_spacing, info.inverted);
        if let Update::V2Swap { in0, in1, out0, out1 } = ev.update {
            if self.measure_fee.contains_key(&ev.pool) {
                self.on_v2_swap(ev.pool, in0, in1, out0, out1);
            }
            return done;
        }
        let same_tx = matches!(&self.cur, Some(c) if c.block == ev.block && c.tx_index == ev.tx_index);
        if !same_tx {
            done.extend(self.finish_tx(rpc).await);
            if ev.block != self.last_block {
                done.extend(self.expire(ev.block));
                self.last_block = ev.block;
            }
            self.cur = Some(CurrentTx {
                block: ev.block,
                tx_index: ev.tx_index,
                hash: ev.tx_hash,
                pools: Vec::new(),
                traded: HashSet::new(),
                senders: HashMap::new(),
            });
        }
        let reserves = match ev.update {
            Update::Cl { sqrt_price_x96, liquidity, tick, fee: charged, .. } => {
                self.ticks.invalidate(ev.pool);
                let cl = ClState { sqrt_price_x96, liquidity, tick };
                if let Some(fee) = charged { self.charged_fees.insert(ev.pool, fee); }
                self.cl.insert(ev.pool, cl);
                cl.reserves(charged.unwrap_or(fee), ts)
            }
            Update::Liquidity { lower, upper, delta } => {
                self.ticks.invalidate(ev.pool);
                let Some(cl) = self.cl.get_mut(&ev.pool) else { return done };
                if (lower..upper).contains(&cl.tick) {
                    let Some(liquidity) = cl.liquidity.checked_add_signed(delta) else {
                        self.cl.remove(&ev.pool);
                        self.state.remove(&ev.pool);
                        return done;
                    };
                    cl.liquidity = liquidity;
                }
                cl.reserves(self.charged_fees.get(&ev.pool).copied().unwrap_or(fee), ts)
            }
            Update::V2 { r0, r1 } => Reserves::from_v2(r0, r1, fee),
            Update::V2Swap { .. } => unreachable!("handled above"),
        }
        .map(|r| if inverted { r.flipped() } else { r });
        match reserves {
            Some(r) => {
                self.state.insert(ev.pool, r);
            }
            None => {
                self.state.remove(&ev.pool);
            }
        }
        let cur = self.cur.as_mut().expect("set above");
        if !cur.pools.contains(&ev.pool) {
            cur.pools.push(ev.pool);
        }
        if !matches!(ev.update, Update::Liquidity { .. }) {
            cur.traded.insert(ev.pool);
        }
        if let Update::Cl { sender, .. } = ev.update {
            cur.senders.entry(ev.pool).or_insert(sender);
        }
        done
    }

    /// Flush the pending transaction (call at the end of a batch of logs).
    pub async fn finish_tx(&mut self, rpc: Option<&Rpc>) -> Vec<Opportunity> {
        let Some(cur) = self.cur.take() else { return Vec::new() };
        // Prices first, so this tx's own moves are valued consistently.
        for p in &cur.pools {
            if let (Some(info), Some(r)) = (self.pools.get(p), self.state.get(p)) {
                self.oracle.observe(*p, info.token0, info.token1, r);
            }
        }
        let mut done = Vec::new();
        let mut seen = HashSet::new();
        for p in &cur.pools {
            let Some(info) = self.pools.get(p) else { continue };
            let siblings = self.by_pair.get(&(info.token0, info.token1)).cloned().unwrap_or_default();
            for q in siblings {
                if q == *p {
                    continue;
                }
                let key = if *p < q { [*p, q, Address::ZERO] } else { [q, *p, Address::ZERO] };
                if !seen.insert(key) {
                    continue;
                }
                if let Some(o) = self.evaluate(key, &cur, rpc).await {
                    done.push(o);
                }
            }
        }
        // Triangles through each touched pool: p = (a, b), q = (b, c), r = (c, a), c a major.
        // Many triangles share one dislocation (every route through the moved pool sees it), so
        // per touched pool only the most profitable new one is opened; open ones are all tracked.
        let mut budget = MAX_TRIANGLES_PER_TX;
        let mut best_new: Vec<(Key, Quote)> = Vec::new();
        'tri: for p in &cur.pools {
            let mut best: Option<(Key, Quote)> = None;
            let Some(ip) = self.pools.get(p) else { continue };
            for (a, b) in [(ip.token0, ip.token1), (ip.token1, ip.token0)] {
                let rs = self.by_token.get(&a).cloned().unwrap_or_default();
                for r in rs {
                    if r == *p {
                        continue;
                    }
                    let Some(ir) = self.pools.get(&r) else { continue };
                    let c = if ir.token0 == a { ir.token1 } else { ir.token0 };
                    if c == b || !self.majors.contains(&c) {
                        continue;
                    }
                    let pair = if b < c { (b, c) } else { (c, b) };
                    let qs = self.by_pair.get(&pair).cloned().unwrap_or_default();
                    for q in qs {
                        if q == *p || q == r {
                            continue;
                        }
                        let mut key = [*p, q, r];
                        key.sort();
                        if !seen.insert(key) {
                            continue;
                        }
                        let gross = self.gross_tri(&key, &cur, rpc).await;
                        if self.open.contains_key(&key) {
                            done.extend(self.update_open(key, gross.map(|q| q.usd), &cur));
                        } else if let Some(g) = gross {
                            if best.is_none_or(|(_, b)| g.usd > b.usd) {
                                best = Some((key, g));
                            }
                        }
                        budget -= 1;
                        if budget == 0 {
                            best_new.extend(best);
                            break 'tri;
                        }
                    }
                }
            }
            best_new.extend(best);
        }
        for (key, g) in best_new {
            if !self.open.contains_key(&key) {
                self.open_tri(key, g, &cur);
            }
        }
        // Open triangles whose pools moved but weren't reached above (budget) still get re-checked.
        let touched: Vec<Key> = self
            .open
            .keys()
            .filter(|k| k[2] != Address::ZERO && !seen.contains(*k) && k.iter().any(|x| cur.pools.contains(x)))
            .copied()
            .collect();
        for key in touched {
            let gross = self.gross_tri(&key, &cur, rpc).await;
            done.extend(self.update_open(key, gross.map(|q| q.usd), &cur));
        }
        done
    }

    async fn evaluate(&mut self, key: Key, cur: &CurrentTx, rpc: Option<&Rpc>) -> Option<Opportunity> {
        let (a, b) = (key[0], key[1]);
        let (ra, rb) = (self.state.get(&a).copied(), self.state.get(&b).copied());
        let gross = match (ra, rb) {
            (Some(ra), Some(rb)) => self.pair_quote(a, b, &ra, &rb, cur, rpc).await,
            _ => None,
        };
        if self.open.contains_key(&key) {
            return self.update_open(key, gross.map(|q| q.usd), cur);
        } else {
            let quote = gross?;
            let g = quote.usd;
            if !self.recording || g < self.cfg.min_gross_usd {
                return None;
            }
            let (ra, rb) = (ra?, rb?);
            let (ia, ib) = (self.pools.get(&a)?, self.pools.get(&b)?);
            let depth_a = self.oracle.pool_depth_usd(ia.token0, ia.token1, &ra)?;
            let depth_b = self.oracle.pool_depth_usd(ib.token0, ib.token1, &rb)?;
            let min_depth = depth_a.min(depth_b);
            if min_depth < self.cfg.min_pool_liquidity_usd {
                return None;
            }
            let gap = gap_pct(&ra, &rb);
            let opp = Opportunity {
                pool_a: a,
                pool_b: b,
                pool_c: None,
                venue_a: ia.venue.clone(),
                venue_b: ib.venue.clone(),
                venue_c: None,
                token0: ia.token0,
                token1: ia.token1,
                token2: None,
                major: self.majors.contains(&ia.token0) && self.majors.contains(&ia.token1),
                open_block: cur.block,
                open_tx: cur.hash,
                depth_model: quote.model,
                gross_usd: g,
                peak_usd: g,
                gap_pct: gap,
                suspect: gap > self.cfg.suspect_gap_pct,
                min_depth_usd: min_depth,
                close_block: 0,
                close_tx: None,
                close_kind: CloseKind::Stale,
                closer_sender: None,
            };
            self.open.insert(key, Open { opp });
            None
        }
    }

    /// Keep an open opportunity open (tracking its peak) or close it, classifying the closer.
    fn update_open(&mut self, key: Key, gross: Option<f64>, cur: &CurrentTx) -> Option<Opportunity> {
        let close_level = self.cfg.min_gross_usd * 0.5;
        let open = self.open.get_mut(&key)?;
        match gross {
            Some(g) if g >= close_level => {
                open.opp.peak_usd = open.opp.peak_usd.max(g);
                None
            }
            _ => {
                let mut opp = self.open.remove(&key).unwrap().opp;
                let pools: Vec<Address> = key.iter().copied().filter(|p| *p != Address::ZERO).collect();
                let touched_all = pools.iter().all(|p| cur.traded.contains(p));
                opp.close_block = cur.block;
                opp.close_tx = Some(cur.hash);
                opp.close_kind = if touched_all { CloseKind::Arb } else { CloseKind::Organic };
                opp.closer_sender = pools.iter().find_map(|p| cur.senders.get(p)).copied();
                Some(opp)
            }
        }
    }

    /// The three tokens of a triangle and, for each start token, the two cycle directions
    /// as (pool, token in) legs. None if the pools don't form a triangle.
    fn triangle(&self, key: &Key) -> Option<(Vec<Address>, Vec<[(Address, Address); 3]>)> {
        let infos: Vec<&PoolInfo> = key.iter().map(|p| self.pools.get(p)).collect::<Option<_>>()?;
        let mut tokens: Vec<Address> = Vec::new();
        for i in &infos {
            for t in [i.token0, i.token1] {
                if !tokens.contains(&t) {
                    tokens.push(t);
                }
            }
        }
        if tokens.len() != 3 {
            return None;
        }
        let other = |i: &PoolInfo, t: Address| if i.token0 == t { i.token1 } else { i.token0 };
        let mut routes = Vec::new();
        for s in &tokens {
            let first: Vec<usize> = (0..3).filter(|&k| infos[k].token0 == *s || infos[k].token1 == *s).collect();
            if first.len() != 2 {
                return None;
            }
            for &k1 in &first {
                let u = other(infos[k1], *s);
                let k2 = (0..3).find(|&k| k != k1 && (infos[k].token0 == u || infos[k].token1 == u))?;
                let w = other(infos[k2], u);
                let k3 = (0..3).find(|&k| k != k1 && k != k2)?;
                routes.push([(key[k1], *s), (key[k2], u), (key[k3], w)]);
            }
        }
        Some((tokens, routes))
    }

    async fn pair_quote(
        &mut self, a: Address, b: Address, ra: &Reserves, rb: &Reserves, cur: &CurrentTx, rpc: Option<&Rpc>,
    ) -> Option<Quote> {
        let capped = self.gross_usd(a, ra, rb).map(Quote::capped);
        if !self.recording || capped.is_some_and(|q| q.usd >= self.cfg.min_gross_usd)
            || !(self.ticks.targets.contains_key(&a) || self.ticks.targets.contains_key(&b)) {
            return capped;
        }
        let info = self.pools.get(&a)?;
        let (t0, t1) = (info.token0, info.token1);
        let routes = [
            [(a, t0), (b, t1)], [(a, t1), (b, t0)],
            [(b, t0), (a, t1)], [(b, t1), (a, t0)],
        ];
        self.quote_routes(&routes, cur, rpc).await.or(capped)
    }

    async fn gross_tri(&mut self, key: &Key, cur: &CurrentTx, rpc: Option<&Rpc>) -> Option<Quote> {
        let (_, routes) = self.triangle(key)?;
        self.quote_routes(&routes, cur, rpc).await
    }

    /// All rotations of one pool set share the same tick reads. Finish the
    /// cheap pass across start tokens before deciding whether to issue any RPC.
    async fn quote_routes<const N: usize>(
        &mut self, routes: &[[(Address, Address); N]], cur: &CurrentTx, rpc: Option<&Rpc>,
    ) -> Option<Quote> {
        let mut best: Option<Quote> = None;
        let mut candidates = Vec::new();
        let first = routes.first()?;
        let eligible = self.recording && first.iter().any(|(p, _)| self.ticks.targets.contains_key(p));
        let threshold = self.cfg.min_tick_candidate_usd.unwrap_or(0.0).max(self.cfg.min_gross_usd);
        for route in routes {
            let Some(usd) = self.oracle.usd_per_raw(route[0].1) else { continue };
            let legs: Vec<Leg> = route.iter().map(|(p, token)| {
                Some(Leg::of(self.state.get(p)?, self.pools.get(p)?.token0 == *token))
            }).collect::<Option<_>>()?;
            if let Some((_, profit)) = cycle_optimum(&legs) {
                let gross = profit * usd;
                if best.is_none_or(|q| gross > q.usd) { best = Some(Quote::capped(gross)); }
            }
            if !eligible || best.is_some_and(|q| q.usd >= self.cfg.min_gross_usd) { continue; }
            let mut free = legs.clone();
            for (leg, (p, _)) in free.iter_mut().zip(route) {
                if self.ticks.targets.contains_key(p) { leg.cap = f64::INFINITY; }
            }
            if cycle_optimum(&free).is_some_and(|(_, p)| p * usd >= threshold) {
                candidates.push((route, legs, usd));
            }
        }
        if candidates.is_empty() || best.is_some_and(|q| q.usd >= self.cfg.min_gross_usd) {
            return best;
        }
        let requests = first.iter().filter_map(|&(pool, _)| {
            let target = *self.ticks.targets.get(&pool)?;
            Some(Request { pool, target, state: self.cl[&pool], spacing: self.pools[&pool].tick_spacing })
        }).collect();
        self.ticks.load(rpc, cur.block, cur.tx_index, self.cfg.tick_spacings, requests).await;
        for (route, legs, usd) in candidates {
            let mut walks = Vec::with_capacity(N);
            for (&(p, token), leg) in route.iter().zip(legs) {
                if self.ticks.targets.contains_key(&p) {
                    let Some(range) = self.ticks.range(p) else { return best };
                    let pool = &self.pools[&p];
                    let zero_in = (token == pool.token0) != pool.inverted;
                    let Some(walk) = Walk::from_ticks(self.cl[&p], range, zero_in, leg.gamma) else { return best };
                    walks.push(walk);
                } else {
                    walks.push(Walk::capped(leg));
                }
            }
            if let Some((_, profit)) = tick_optimum(&walks) {
                let gross = profit * usd;
                if best.is_none_or(|q| gross > q.usd) {
                    best = Some(Quote { usd: gross, model: "ticks" });
                }
            }
        }
        best
    }

    /// Open a triangle seen at `g` USD gross, if it clears the bars a pair has to clear.
    fn open_tri(&mut self, key: Key, quote: Quote, cur: &CurrentTx) -> Option<()> {
        let g = quote.usd;
        if !self.recording || g < self.cfg.min_gross_usd {
            return None;
        }
        let mut min_depth = f64::INFINITY;
        let mut venues = Vec::new();
        for p in &key {
            let (i, r) = (self.pools.get(p)?, self.state.get(p)?);
            min_depth = min_depth.min(self.oracle.pool_depth_usd(i.token0, i.token1, r)?);
            venues.push(i.venue.clone());
        }
        if min_depth < self.cfg.min_pool_liquidity_usd {
            return None;
        }
        let (tokens, routes) = self.triangle(&key)?;
        // Gap: how far the round-trip mid price is from 1, in the first route's direction.
        let rate: f64 = routes[0]
            .iter()
            .map(|(p, t_in)| {
                let r = self.state.get(p).map(|r| r.price()).unwrap_or(1.0);
                if self.pools.get(p).map(|i| i.token0 == *t_in).unwrap_or(true) { r } else { 1.0 / r }
            })
            .product();
        let gap = (rate - 1.0).abs().max((1.0 / rate - 1.0).abs()) * 100.0;
        let opp = Opportunity {
            pool_a: key[0],
            pool_b: key[1],
            pool_c: Some(key[2]),
            venue_a: venues[0].clone(),
            venue_b: venues[1].clone(),
            venue_c: Some(venues[2].clone()),
            token0: tokens[0],
            token1: tokens[1],
            token2: Some(tokens[2]),
            major: tokens.iter().all(|t| self.majors.contains(t)),
            open_block: cur.block,
            open_tx: cur.hash,
            depth_model: quote.model,
            gross_usd: g,
            peak_usd: g,
            gap_pct: gap,
            suspect: gap > self.cfg.suspect_gap_pct,
            min_depth_usd: min_depth,
            close_block: 0,
            close_tx: None,
            close_kind: CloseKind::Stale,
            closer_sender: None,
        };
        self.open.insert(key, Open { opp });
        Some(())
    }

    fn gross_usd(&self, a: Address, ra: &Reserves, rb: &Reserves) -> Option<f64> {
        let info = self.pools.get(&a)?;
        let arb = best_arb(ra, rb).or_else(|| best_arb(rb, ra))?;
        let token = if arb.profit_token == 0 { info.token0 } else { info.token1 };
        self.oracle.usd(token, arb.profit)
    }

    fn expire(&mut self, block: u64) -> Vec<Opportunity> {
        let stale: Vec<_> = self
            .open
            .iter()
            .filter(|(_, o)| block.saturating_sub(o.opp.open_block) > self.cfg.stale_blocks)
            .map(|(k, _)| *k)
            .collect();
        stale
            .into_iter()
            .filter_map(|k| self.open.remove(&k))
            .map(|o| {
                let mut opp = o.opp;
                opp.close_block = block;
                opp.close_kind = CloseKind::Stale;
                opp
            })
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn addr(n: u8) -> Address {
        Address::repeat_byte(n)
    }
    const WETH: u8 = 1;
    const USDC: u8 = 2;
    const TOK: u8 = 3;

    fn cfg() -> DetectCfg {
        DetectCfg {
            min_gross_usd: 0.15,
            tick_spacings: 50,
            min_tick_candidate_usd: None,
            gas_cost_usd: 0.03,
            suspect_gap_pct: 30.0,
            min_pool_liquidity_usd: 1000.0,
            max_closer_tx_lookups: 10,
            stale_blocks: STALE_BLOCKS,
            fail_cost_usd: 0.0,
        }
    }

    fn det() -> Detector {
        let mut d = Detector::new(cfg(), Oracle::new(addr(WETH), vec![addr(USDC)]), vec![addr(WETH), addr(USDC)]);
        // Two TOK/USDC v2 pools (TOK 18 dec, USDC 6 dec), 0.3% fee each.
        for (p, venue) in [(10u8, "uni"), (11u8, "aero")] {
            d.add_pool(PoolInfo {
                address: addr(p),
                venue: venue.into(),
                token0: addr(TOK),
                token1: addr(USDC),
                fee_ppm: 3000,
                is_cl: false, tick_spacing: 0, inverted: false
            });
        }
        d
    }

    fn sync(block: u64, txi: u64, pool: u8, r0: f64, r1: f64) -> PoolEvent {
        PoolEvent {
            block,
            tx_index: txi,
            log_index: 0,
            tx_hash: B256::repeat_byte((block * 10 + txi) as u8),
            pool: addr(pool),
            update: Update::V2 { r0, r1 },
            v4: None,
        }
    }

    // 10,000 TOK vs 10,000 USDC => $1 per TOK, $20k depth.
    const BAL: (f64, f64) = (10_000e18, 10_000e6);

    #[tokio::test]
    async fn opens_on_gap_and_classifies_arb_close() {
        let mut d = det();
        assert!(d.on_event(&sync(1, 0, 10, BAL.0, BAL.1), None).await.is_empty());
        assert!(d.on_event(&sync(1, 1, 11, BAL.0, BAL.1), None).await.is_empty());
        // A big buy on pool 11 pushes TOK to ~$1.02 there.
        d.on_event(&sync(2, 0, 11, 9_900e18, 10_101e6), None).await;
        assert!(d.finish_tx(None).await.is_empty());
        assert_eq!(d.open_count(), 1);
        // Next block, one tx touches both pools and restores parity.
        assert!(d.on_event(&sync(3, 0, 10, 9_950e18, 10_050e6), None).await.is_empty());
        assert!(d.on_event(&sync(3, 0, 11, 9_950e18, 10_050e6), None).await.is_empty());
        let done = d.finish_tx(None).await;
        assert_eq!(done.len(), 1);
        let o = &done[0];
        assert_eq!(o.close_kind, CloseKind::Arb);
        assert_eq!(o.delay_blocks(), 1);
        assert!(!o.same_block());
        assert!(!o.major);
        assert!(o.gross_usd > 0.15 && o.gross_usd < 50.0, "gross {}", o.gross_usd);
    }

    #[tokio::test]
    async fn intra_tx_moves_are_not_opportunities() {
        let mut d = det();
        d.on_event(&sync(1, 0, 10, BAL.0, BAL.1), None).await;
        d.on_event(&sync(1, 1, 11, BAL.0, BAL.1), None).await;
        // A router moves pool 11 then pool 10 by the same amount in ONE tx.
        d.on_event(&sync(2, 0, 11, 9_900e18, 10_101e6), None).await;
        d.on_event(&sync(2, 0, 10, 9_900e18, 10_101e6), None).await;
        d.finish_tx(None).await;
        assert_eq!(d.open_count(), 0);
    }

    #[tokio::test]
    async fn organic_close_and_same_block() {
        let mut d = det();
        d.on_event(&sync(1, 0, 10, BAL.0, BAL.1), None).await;
        d.on_event(&sync(1, 1, 11, BAL.0, BAL.1), None).await;
        d.on_event(&sync(2, 0, 11, 9_900e18, 10_101e6), None).await;
        // Same block, a seller pushes pool 11 back: organic, same block.
        let done = d.on_event(&sync(2, 1, 11, BAL.0, BAL.1), None).await;
        let mut done = done;
        done.extend(d.finish_tx(None).await);
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].close_kind, CloseKind::Organic);
        assert!(done[0].same_block());
    }

    #[tokio::test]
    async fn warmup_records_nothing_and_stale_expires() {
        let mut d = det();
        d.recording = false;
        d.on_event(&sync(1, 0, 10, BAL.0, BAL.1), None).await;
        d.on_event(&sync(1, 1, 11, 9_900e18, 10_101e6), None).await;
        d.finish_tx(None).await;
        assert_eq!(d.open_count(), 0);

        d.recording = true;
        d.on_event(&sync(2, 0, 11, 9_890e18, 10_111e6), None).await;
        d.finish_tx(None).await;
        assert_eq!(d.open_count(), 1);
        let done = d.on_event(&sync(2 + STALE_BLOCKS + 1, 0, 10, BAL.0, BAL.1), None).await;
        assert!(done.iter().any(|o| o.close_kind == CloseKind::Stale));
    }

    #[tokio::test]
    async fn shallow_pools_are_ignored() {
        let mut d = det();
        d.on_event(&sync(1, 0, 10, 100e18, 100e6), None).await; // $200 depth
        d.on_event(&sync(1, 1, 11, 90e18, 111e6), None).await;
        d.finish_tx(None).await;
        assert_eq!(d.open_count(), 0);
    }

    #[tokio::test]
    async fn triangle_opens_once_and_closes_as_arb() {
        let mut d = det();
        // WETH/TOK (pool 20) and WETH/USDC (pool 30) complete TOK/USDC/WETH triangles with 10 and 11.
        for (p, t1) in [(20u8, TOK), (30u8, USDC)] {
            d.add_pool(PoolInfo {
                address: addr(p),
                venue: "uni".into(),
                token0: addr(WETH),
                token1: addr(t1),
                fee_ppm: 500,
                is_cl: false,
                tick_spacing: 0,
                inverted: false,
            });
        }
        // $2000 WETH, $1 TOK everywhere.
        d.on_event(&sync(1, 0, 30, 10e18, 20_000e6), None).await;
        d.on_event(&sync(1, 1, 10, BAL.0, BAL.1), None).await;
        d.on_event(&sync(1, 2, 11, BAL.0, BAL.1), None).await;
        d.on_event(&sync(1, 3, 20, 10e18, 20_000e18), None).await;
        d.finish_tx(None).await;
        assert_eq!(d.open_count(), 0);
        // TOK gets 5% cheaper in WETH terms on pool 20 only: one triangle opens (best of 10/11).
        d.on_event(&sync(2, 0, 20, 10.25e18, 20_500e18 * 1.025), None).await;
        d.finish_tx(None).await;
        assert_eq!(d.open_count(), 1, "one dislocation, one opportunity");
        // A bot trades through all three pools of that triangle and restores parity.
        let key = *d.open.keys().next().unwrap();
        for (i, p) in key.iter().enumerate() {
            let (r0, r1) = match p.0[0] {
                20 => (10e18, 20_000e18),
                30 => (10e18, 20_000e6),
                _ => BAL,
            };
            d.on_event(&PoolEvent { log_index: i as u64, ..sync(3, 0, p.0[0], r0, r1) }, None).await;
        }
        let done = d.finish_tx(None).await;
        assert_eq!(done.len(), 1);
        assert_eq!(done[0].hops(), 3);
        assert_eq!(done[0].close_kind, CloseKind::Arb);
        assert!(done[0].gross_usd > 0.15 && done[0].gross_usd < 50.0, "{}", done[0].gross_usd);
        assert!(!done[0].major);
    }

    #[tokio::test]
    async fn v4_total_fee_only_changes_that_pools_pricing() {
        let mut d = det();
        let p = addr(10);
        let info = d.pools.get_mut(&p).unwrap();
        info.venue = "uniswap_v4".into();
        info.is_cl = true;
        info.fee_ppm = 500;
        info.tick_spacing = 10;
        let mut ev = sync(1, 0, 10, 0.0, 0.0);
        ev.v4 = Some((B256::repeat_byte(10), addr(99)));
        ev.update = Update::Cl {
            sqrt_price_x96: 2f64.powi(96), liquidity: 10_000, tick: 0,
            fee: Some(625), sender: addr(8),
        };
        d.on_event(&sync(1, 0, 11, BAL.0, BAL.1), None).await;
        d.on_event(&ev, None).await;
        assert_eq!(d.state[&p].gamma, crate::amm::gamma(625));
        assert_eq!(d.state[&addr(11)].gamma, crate::amm::gamma(3000));
        ev.update = Update::Liquidity { lower: -10, upper: 10, delta: 500 };
        d.on_event(&ev, None).await;
        assert_eq!(d.cl[&p].liquidity, 10_500);
        assert_eq!(d.state[&p].gamma, crate::amm::gamma(625));
        assert_eq!(d.pools[&p].fee_ppm, 500);
        assert!(d.fee_changes.is_empty());
    }

    #[tokio::test]
    async fn guessed_v2_fee_is_replaced_by_the_measured_one() {
        let mut d = det();
        d.measure_fee(addr(10));
        let (mut x, mut y) = BAL;
        for i in 0..FEE_SAMPLES as u64 {
            // Sell 10 TOK into a pool that really charges 0.25%.
            let dx = 10e18;
            let dy = (y * 0.9975 * dx / (x + 0.9975 * dx)).floor();
            x += dx;
            y -= dy;
            d.on_event(&sync(2 + i, 0, 10, x, y), None).await;
            d.on_event(&PoolEvent {
                log_index: 1,
                update: Update::V2Swap { in0: dx, in1: 0.0, out0: 0.0, out1: dy },
                ..sync(2 + i, 0, 10, 0.0, 0.0)
            }, None).await;
        }
        assert_eq!(d.fee_changes, vec![(addr(10), 2500)]);
        assert_eq!(d.pools[&addr(10)].fee_ppm, 2500);
        assert!((d.state[&addr(10)].gamma - 0.9975).abs() < 1e-12);
    }

    #[tokio::test]
    async fn unknown_pools_are_ignored() {
        let mut d = det();
        assert!(d.on_event(&sync(1, 0, 99, BAL.0, BAL.1), None).await.is_empty());
        assert!(d.finish_tx(None).await.is_empty());
    }
}
