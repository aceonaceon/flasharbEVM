//! Pool math used by the detector.
//!
//! Every pool is reduced to "virtual reserves" (x, y) in raw token units:
//! - v2 pools: the actual reserves from the Sync event.
//! - concentrated-liquidity pools: x = L / sqrtP, y = L * sqrtP, which is exact
//!   only while the price stays inside the current tick-spacing bucket. Outside
//!   it L is unknown (often far smaller), so each CL pool also carries the most
//!   it can absorb before leaving the bucket, and trades are capped there. That
//!   makes CL profits a lower bound instead of a (sometimes wild) overestimate.
//!
//! Constant-product legs compose into a single Möbius map. Candidate CL routes
//! can instead use initialized tick ranges and a bounded search on composed output.

/// Virtual reserves plus the fraction of input that survives the fee (gamma = 1 - fee).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Reserves {
    pub r0: f64,
    pub r1: f64,
    pub gamma: f64,
    /// Largest token0 input (before fee) the pool is known to absorb at this L.
    pub cap_in0: f64,
    /// Largest token1 input (before fee) the pool is known to absorb at this L.
    pub cap_in1: f64,
}

impl Reserves {
    #[cfg(test)]
    /// `tick_spacing` <= 0 means unknown: assume a single tick (most conservative).
    pub fn from_cl(sqrt_price_x96: f64, liquidity: f64, fee_ppm: u32, tick_spacing: i32) -> Option<Self> {
        let sqrt_p = sqrt_price_x96 / 2f64.powi(96);
        let tick = (2.0 * sqrt_p.ln() / 0.0001_f64.ln_1p()).floor() as i32;
        ClState { sqrt_price_x96, tick, liquidity: liquidity as u128 }.reserves(fee_ppm, tick_spacing)
    }

    pub fn from_v2(r0: f64, r1: f64, fee_ppm: u32) -> Option<Self> {
        if !(r0 > 0.0) || !(r1 > 0.0) {
            return None;
        }
        Some(Self { r0, r1, gamma: gamma(fee_ppm), cap_in0: f64::INFINITY, cap_in1: f64::INFINITY })
    }

    /// The same pool seen with token0 and token1 swapped.
    pub fn flipped(self) -> Self {
        Self { r0: self.r1, r1: self.r0, gamma: self.gamma, cap_in0: self.cap_in1, cap_in1: self.cap_in0 }
    }

    /// Price of token0 in token1 raw units.
    pub fn price(&self) -> f64 {
        self.r1 / self.r0
    }

    #[cfg(test)]
    /// Output for `dx` of input on a constant-product curve.
    pub fn out(&self, input_reserve: f64, output_reserve: f64, dx: f64) -> f64 {
        let x = self.gamma * dx;
        output_reserve * x / (input_reserve + x)
    }
}

pub fn gamma(fee_ppm: u32) -> f64 {
    1.0 - fee_ppm as f64 / 1_000_000.0
}

/// Which token the arbitrage starts and ends in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Dir {
    /// token1 -> P -> token0 -> Q -> token1 (buy token0 on P, sell on Q); profit in token1.
    BuyOnPSellOnQProfit1,
    /// token0 -> P -> token1 -> Q -> token0 (sell token0 on P... i.e. buy token1 on P); profit in token0.
    BuyOnPSellOnQProfit0,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Arb {
    pub dir: Dir,
    pub amount_in: f64,
    /// Profit in raw units of the start token.
    pub profit: f64,
    /// 0 or 1: the token the profit is denominated in.
    pub profit_token: u8,
}

/// Closed-form optimum for two chained constant-product legs.
/// Leg 1: input reserve `y1`, output reserve `x1`, fee factor `g1`.
/// Leg 2: input reserve `x2`, output reserve `y2`, fee factor `g2`.
/// out(d) = a d / (b + c d) with a = g1 g2 x1 y2, b = x2 y1, c = g1 (x2 + g2 x1).
/// Profit out(d) - d peaks at d* = (sqrt(ab) - b) / c with value (sqrt(a) - sqrt(b))^2 / c.
pub fn two_leg_optimum(y1: f64, x1: f64, g1: f64, x2: f64, y2: f64, g2: f64) -> Option<(f64, f64)> {
    let a = g1 * g2 * x1 * y2;
    let b = x2 * y1;
    let c = g1 * (x2 + g2 * x1);
    if !(a > b) || !(c > 0.0) {
        return None;
    }
    let d = ((a * b).sqrt() - b) / c;
    let profit = (a.sqrt() - b.sqrt()).powi(2) / c;
    if d > 0.0 && profit > 0.0 && profit.is_finite() {
        Some((d, profit))
    } else {
        None
    }
}

/// The two-leg optimum, with the input limited so neither leg leaves the range
/// where its reserves are known (`cap1` on leg 1's input, `cap2` on leg 2's input).
/// Profit is concave in the input, so the capped point is the best feasible one.
#[allow(clippy::too_many_arguments)]
pub fn two_leg_capped(
    y1: f64, x1: f64, g1: f64, cap1: f64,
    x2: f64, y2: f64, g2: f64, cap2: f64,
) -> Option<(f64, f64)> {
    let (d_opt, p_opt) = two_leg_optimum(y1, x1, g1, x2, y2, g2)?;
    // Leg 1 output o = x1 g1 d / (y1 + g1 d); inverting at o = cap2 bounds d.
    let d_cap2 = if cap2 >= x1 { f64::INFINITY } else { y1 * cap2 / (g1 * (x1 - cap2)) };
    let d_max = cap1.min(d_cap2);
    if d_opt <= d_max {
        return Some((d_opt, p_opt));
    }
    let d = d_max;
    let o1 = x1 * g1 * d / (y1 + g1 * d);
    let o2 = y2 * g2 * o1 / (x2 + g2 * o1);
    let profit = o2 - d;
    (d > 0.0 && profit > 0.0 && profit.is_finite()).then_some((d, profit))
}

/// Best arbitrage between two pools of the same pair, if any.
pub fn best_arb(p: &Reserves, q: &Reserves) -> Option<Arb> {
    // Profit in token1: token1 into P (input r1p, output r0p), token0 into Q (input r0q, output r1q).
    let a1 = two_leg_capped(p.r1, p.r0, p.gamma, p.cap_in1, q.r0, q.r1, q.gamma, q.cap_in0).map(|(d, pr)| Arb {
        dir: Dir::BuyOnPSellOnQProfit1,
        amount_in: d,
        profit: pr,
        profit_token: 1,
    });
    // Profit in token0: token0 into P (input r0p, output r1p), token1 into Q (input r1q, output r0q).
    let a0 = two_leg_capped(p.r0, p.r1, p.gamma, p.cap_in0, q.r1, q.r0, q.gamma, q.cap_in1).map(|(d, pr)| Arb {
        dir: Dir::BuyOnPSellOnQProfit0,
        amount_in: d,
        profit: pr,
        profit_token: 0,
    });
    // At most one direction can be profitable when fees are non-negative, but be safe.
    match (a1, a0) {
        (Some(x), Some(y)) => Some(if x.profit >= y.profit { x } else { y }),
        (x, y) => x.or(y),
    }
}

/// One constant-product leg of a cycle: reserves on the input and output side, fee factor,
/// and the most input the leg is known to absorb (see `Reserves::cap_in0`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Leg {
    pub x_in: f64,
    pub y_out: f64,
    pub gamma: f64,
    pub cap: f64,
}

impl Leg {
    /// The leg through `r` that takes token0 in (`zero_in`) or token1 in.
    pub fn of(r: &Reserves, zero_in: bool) -> Self {
        if zero_in {
            Self { x_in: r.r0, y_out: r.r1, gamma: r.gamma, cap: r.cap_in0 }
        } else {
            Self { x_in: r.r1, y_out: r.r0, gamma: r.gamma, cap: r.cap_in1 }
        }
    }
}

/// Optimal input and profit for any chain of constant-product legs that ends in the
/// start token. Each leg maps d to y g d / (x + g d); composed, the chain is still
/// out(d) = a d / (b + c d), so the closed form of `two_leg_optimum` applies:
/// leg (x, y, g) turns (a, b, c) into (y g a, x b, x c + g a), starting from (1, 1, 0).
/// The input is then capped so no leg is pushed past what it is known to absorb:
/// the prefix map before leg i inverts to d = b o / (a - c o) at o = cap_i.
pub fn cycle_optimum(legs: &[Leg]) -> Option<(f64, f64)> {
    let (mut a, mut b, mut c) = (1.0f64, 1.0f64, 0.0f64);
    let mut d_max = f64::INFINITY;
    for l in legs {
        if !(l.x_in > 0.0 && l.y_out > 0.0 && l.gamma > 0.0) {
            return None;
        }
        if l.cap.is_finite() {
            let lim = if a > c * l.cap { b * l.cap / (a - c * l.cap) } else { f64::INFINITY };
            d_max = d_max.min(lim);
        }
        let (na, nb, nc) = (l.y_out * l.gamma * a, l.x_in * b, l.x_in * c + l.gamma * a);
        // Keep the numbers in range; the map is unchanged by a common scale.
        let s = na.max(nb).max(nc);
        (a, b, c) = (na / s, nb / s, nc / s);
    }
    if !(a > b) || !(c > 0.0) {
        return None;
    }
    let d_opt = ((a * b).sqrt() - b) / c;
    let d = d_opt.min(d_max);
    let profit = a * d / (b + c * d) - d;
    (d > 0.0 && profit > 0.0 && profit.is_finite()).then_some((d, profit))
}

/// The active side of an initialized tick is given by the event tick. At an
/// exact boundary it cannot be inferred from the square-root price alone.
#[derive(Clone, Copy, Debug)]
pub struct ClState {
    pub sqrt_price_x96: f64,
    pub liquidity: u128,
    pub tick: i32,
}

impl ClState {
    pub fn reserves(self, fee_ppm: u32, tick_spacing: i32) -> Option<Reserves> {
        let sqrt_p = self.sqrt_price_x96 / 2f64.powi(96);
        let g = gamma(fee_ppm);
        if !(sqrt_p > 0.0 && self.liquidity > 0 && g > 0.0) { return None; }
        let liquidity = self.liquidity as f64;
        let spacing = tick_spacing.max(1);
        let low = self.tick.div_euclid(spacing) * spacing;
        let sqrt_lo = sqrt_at(low.max(-887272));
        let sqrt_hi = sqrt_at((low + spacing).min(887272));
        Some(Reserves {
            r0: liquidity / sqrt_p,
            r1: liquidity * sqrt_p,
            gamma: g,
            cap_in0: (liquidity * (sqrt_p - sqrt_lo) / (sqrt_lo * sqrt_p)).max(0.0) / g,
            cap_in1: (liquidity * (sqrt_hi - sqrt_p)).max(0.0) / g,
        })
    }
}

fn sqrt_at(tick: i32) -> f64 {
    (0.0001_f64.ln_1p() * (tick as f64 / 2.0)).exp()
}

#[derive(Default, Debug)]
pub struct TickRange {
    pub low: i32,
    pub high: i32,
    pub net: std::collections::BTreeMap<i32, i128>,
}

/// Each segment's cap is in after-fee input units. A walk charges the fee once.
struct Segment {
    x_in: f64,
    y_out: f64,
    cap: f64,
}

pub struct Walk {
    segments: Vec<Segment>,
    gamma: f64,
}

impl Walk {
    pub fn capped(leg: Leg) -> Self {
        let segment = Segment { x_in: leg.x_in, y_out: leg.y_out, cap: leg.cap * leg.gamma };
        Self { segments: vec![segment], gamma: leg.gamma }
    }

    pub fn from_ticks(state: ClState, range: &TickRange, zero_in: bool, gamma: f64) -> Option<Self> {
        let edge = if zero_in { range.low } else { range.high };
        let mut walk = Self { segments: Vec::new(), gamma };
        let mut price = state.sqrt_price_x96 / 2f64.powi(96);
        let mut liquidity = state.liquidity;
        let mut cross = |tick: i32, delta: i128| -> Option<()> {
            let end = sqrt_at(tick);
            let has_width = if zero_in { end < price } else { end > price };
            if liquidity > 0 && has_width {
                walk.segments.push(Self::segment(price, end, liquidity as f64, zero_in));
            }
            // liquidityNet is added going right, subtracted going left.
            if (delta >= 0) != zero_in {
                liquidity = liquidity.checked_add(delta.unsigned_abs())?;
            } else {
                liquidity = liquidity.checked_sub(delta.unsigned_abs())?;
            }
            price = end;
            Some(())
        };
        if zero_in {
            for (&tick, &net) in range.net.range(..=state.tick).rev() {
                if tick <= edge { break; }
                cross(tick, net)?;
            }
        } else {
            for (&tick, &net) in range.net.range((state.tick + 1)..) {
                if tick >= edge { break; }
                cross(tick, net)?;
            }
        }
        cross(edge, 0)?;
        Some(walk)
    }

    fn segment(start: f64, end: f64, l: f64, zero_in: bool) -> Segment {
        let (x_in, y_out, cap) = if zero_in {
            (l / start, l * start, l * (start - end) / (start * end))
        } else {
            (l * start, l / start, l * (end - start))
        };
        Segment { x_in, y_out, cap }
    }

    fn out(&self, amount: f64) -> f64 {
        let mut remaining = self.gamma * amount;
        let mut out = 0.0;
        for s in &self.segments {
            let used = remaining.min(s.cap);
            out += s.y_out * used / (s.x_in + used);
            if remaining <= used { break; }
            remaining -= used;
        }
        out
    }
}

pub fn tick_optimum(walks: &[Walk]) -> Option<(f64, f64)> {
    let first = walks.first()?;
    let mut hi = first.segments.iter().map(|s| s.cap).sum::<f64>() / first.gamma;
    if hi.is_infinite() {
        // V2 first: later legs cannot beat their initial marginal rates.
        // Beyond this input even that optimistic output cannot cover the input.
        let s = first.segments.first()?;
        let mut rate = 1.0;
        for w in &walks[1..] {
            let seg = w.segments.first()?;
            rate *= w.gamma * (seg.y_out / seg.x_in);
        }
        let max_out = walks[1..].iter().fold(s.y_out, |amount, w| w.out(amount));
        hi = (s.y_out * rate - s.x_in / first.gamma).min(max_out);
    }
    if !(hi > 0.0 && hi.is_finite()) { return None; }
    let profit = |d| walks.iter().fold(d, |amount, w| w.out(amount)) - d;
    let ratio = (5f64.sqrt() - 1.0) / 2.0;
    let mut lo = 0.0;
    let (mut x, mut y) = (hi * (1.0 - ratio), hi * ratio);
    let (mut px, mut py) = (profit(x), profit(y));
    let mut best = (hi, profit(hi));
    for _ in 0..60 {
        for (d, p) in [(x, px), (y, py)] {
            if p > best.1 { best = (d, p); }
        }
        if px < py {
            (lo, x, px) = (x, y, py);
            y = lo + ratio * (hi - lo);
            py = profit(y);
        } else {
            (hi, y, py) = (y, x, px);
            x = hi - ratio * (hi - lo);
            px = profit(x);
        }
    }
    for (d, p) in [(x, px), (y, py)] {
        if p > best.1 { best = (d, p); }
    }
    (best.1 > 0.0 && best.1.is_finite()).then_some(best)
}

/// Relative price gap between two pools, in percent.
pub fn gap_pct(p: &Reserves, q: &Reserves) -> f64 {
    let (a, b) = (p.price(), q.price());
    ((a / b) - 1.0).abs() * 100.0
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn two_segment_crossing_stops_at_fetched_edge() {
        let walk = Walk {
            segments: vec![Walk::segment(1.0, 2.0, 6.0, false), Walk::segment(2.0, 3.0, 12.0, false)],
            gamma: 0.99,
        };
        assert!((walk.out(12.0 / 0.99) - 4.2).abs() < 1e-12);
        assert!((walk.out(1e12) - 5.0).abs() < 1e-12);
    }

    #[test]
    fn constant_liquidity_walk_matches_closed_form() {
        let state = ClState { sqrt_price_x96: 2f64.powi(96), liquidity: 100_000, tick: 0 };
        let range = TickRange { low: -300, high: 300, net: [(-10, 0), (10, 0)].into_iter().collect() };
        for zero_in in [true, false] {
            let walk = Walk::from_ticks(state, &range, zero_in, 0.9995).unwrap();
            let amount = 400.0;
            let net = amount * 0.9995;
            let expected = 100_000.0 * net / (100_000.0 + net);
            assert!((walk.out(amount) / expected - 1.0).abs() < 1e-9);
        }
        // Deliberately put v2 first to exercise its finite search bound.
        let v2 = Leg::of(&Reserves::from_v2(100_000.0, 102_000.0, 100).unwrap(), true);
        let cl = Leg { x_in: 100_000.0, y_out: 100_000.0, gamma: 0.9995, cap: f64::INFINITY };
        let walks = [Walk::capped(v2), Walk::from_ticks(state, &range, false, cl.gamma).unwrap()];
        let (_, expected) = cycle_optimum(&[v2, cl]).unwrap();
        assert!((tick_optimum(&walks).unwrap().1 / expected - 1.0).abs() < 1e-9);
    }

    #[test]
    fn boundary_tick_selects_active_side_and_signed_liquidity() {
        let state = ClState { sqrt_price_x96: 2f64.powi(96), liquidity: 20_000, tick: -1 };
        let range = TickRange { low: -5, high: 3, net: [(-2, -10000), (0, 10000)].into_iter().collect() };
        let right = Walk::from_ticks(state, &range, false, 1.0).unwrap();
        let left = Walk::from_ticks(state, &range, true, 1.0).unwrap();
        assert_eq!(right.segments.len(), 1);
        assert_eq!(right.segments[0].x_in, 30_000.0);
        assert_eq!(left.segments.len(), 2);
        assert_eq!(left.segments[1].x_in, 30_000.0 / sqrt_at(-2));
        let expected = 30_000.0 * (1.0 - 1.0 / sqrt_at(3));
        assert!((right.out(1e15) - expected).abs() < 1e-10);
    }

    #[test]
    fn flipped_pool_quotes_the_same_trades() {
        let r = Reserves::from_cl(2f64.powi(96) * 1.3, 1e18, 500, 10).unwrap();
        let f = r.flipped();
        assert_eq!((f.r0, f.r1, f.cap_in0, f.cap_in1), (r.r1, r.r0, r.cap_in1, r.cap_in0));
        assert_eq!(Leg::of(&r, true), Leg::of(&f, false));
    }

    #[test]
    fn cycle_of_two_matches_closed_form() {
        let p = Reserves::from_v2(1_000.0, 2_000_000.0, 3000).unwrap();
        let q = Reserves::from_v2(1_000.0, 2_100_000.0, 3000).unwrap();
        // token1 into P, token0 into Q: the same route as best_arb's "profit in token1".
        let (d, pr) = cycle_optimum(&[Leg::of(&p, false), Leg::of(&q, true)]).unwrap();
        let a = best_arb(&p, &q).unwrap();
        assert!((pr - a.profit).abs() / a.profit < 1e-9, "{pr} vs {}", a.profit);
        assert!((d - a.amount_in).abs() / a.amount_in < 1e-9);
    }

    #[test]
    fn triangle_profit_is_found_and_capped() {
        // A/B at 1:2, B/C at 1:3, C/A at 1:0.2 -> one unit of A comes back as 1.2 A before fees.
        let ab = Reserves::from_v2(1e6, 2e6, 500).unwrap();
        let bc = Reserves::from_v2(2e6, 6e6, 500).unwrap();
        let ca = Reserves::from_v2(6e6, 1.2e6, 500).unwrap();
        let legs = [Leg::of(&ab, true), Leg::of(&bc, true), Leg::of(&ca, true)];
        let (d, pr) = cycle_optimum(&legs).unwrap();
        // Check against a brute-force walk of the same chain.
        let walk = |d: f64| legs.iter().fold(d, |x, l| l.y_out * l.gamma * x / (l.x_in + l.gamma * x)) - d;
        assert!((walk(d) - pr).abs() < 1e-6 * pr);
        assert!(walk(d * 0.9) < pr && walk(d * 1.1) < pr);
        // The reverse direction loses money.
        assert!(cycle_optimum(&[Leg::of(&ca, false), Leg::of(&bc, false), Leg::of(&ab, false)]).is_none());
        // A cap on the middle leg's input limits the trade.
        let mut capped = legs;
        capped[1].cap = 1_000.0;
        let (d2, pr2) = cycle_optimum(&capped).unwrap();
        assert!(d2 < d && pr2 < pr);
        let first_out = legs[0].y_out * legs[0].gamma * d2 / (legs[0].x_in + legs[0].gamma * d2);
        assert!((first_out - 1_000.0).abs() < 1e-6);
    }

    fn brute(p: &Reserves, q: &Reserves, profit_token: u8) -> f64 {
        // Scan the input amount on a log grid and take the best simulated profit.
        let mut best = 0.0f64;
        let cap = if profit_token == 1 { p.r1 } else { p.r0 };
        let mut d = cap * 1e-9;
        while d < cap {
            let profit = if profit_token == 1 {
                let got0 = p.out(p.r1, p.r0, d);
                q.out(q.r0, q.r1, got0) - d
            } else {
                let got1 = p.out(p.r0, p.r1, d);
                q.out(q.r1, q.r0, got1) - d
            };
            best = best.max(profit);
            d *= 1.0005;
        }
        best
    }

    #[test]
    fn no_arb_when_prices_equal() {
        let p = Reserves::from_v2(1e6, 2e6, 3000).unwrap();
        let q = Reserves::from_v2(5e6, 1e7, 500).unwrap();
        assert!(best_arb(&p, &q).is_none());
    }

    #[test]
    fn no_arb_inside_fee_band() {
        // 0.5% gap but 0.3% + 0.3% fees.
        let p = Reserves::from_v2(1e6, 1e6, 3000).unwrap();
        let q = Reserves::from_v2(1e6, 1.005e6, 3000).unwrap();
        assert!(best_arb(&p, &q).is_none());
    }

    #[test]
    fn closed_form_matches_brute_force_both_directions() {
        // token0 cheap on P (price 1.0) vs Q (price 1.05): buy token0 on P, profit in token1.
        let p = Reserves::from_v2(1e6, 1e6, 3000).unwrap();
        let q = Reserves::from_v2(2e6, 2.1e6, 500).unwrap();
        let arb = best_arb(&p, &q).unwrap();
        assert_eq!(arb.profit_token, 1);
        let b = brute(&p, &q, 1);
        assert!((arb.profit - b).abs() / b < 1e-3, "closed {} brute {}", arb.profit, b);

        // Reverse: token0 expensive on P.
        let arb2 = best_arb(&q, &p).unwrap();
        assert_eq!(arb2.profit_token, 0);
        let b2 = brute(&q, &p, 0);
        assert!((arb2.profit - b2).abs() / b2 < 1e-3, "closed {} brute {}", arb2.profit, b2);
    }

    #[test]
    fn cl_virtual_reserves_reproduce_price() {
        // sqrtPriceX96 for price 4.0 (token1 per token0) is 2 * 2^96.
        let s = 2.0 * 2f64.powi(96);
        let r = Reserves::from_cl(s, 1e18, 500, 10).unwrap();
        assert!((r.price() - 4.0).abs() < 1e-9);
        assert!((r.r0 * r.r1 - 1e36).abs() / 1e36 < 1e-9); // x*y = L^2
    }

    #[test]
    fn cl_caps_stop_at_bucket_edge() {
        let s = 2.0 * 2f64.powi(96); // price 4.0, tick ~13863
        let l = 1e18;
        let r = Reserves::from_cl(s, l, 0, 60).unwrap();
        // Pushing token1 in by exactly the cap must land on the bucket's top edge (a multiple of 60).
        let sqrt_after = 2.0 + r.cap_in1 / l;
        let tick_after = (sqrt_after * sqrt_after).ln() / 1.0001f64.ln();
        assert!((tick_after / 60.0 - (tick_after / 60.0).round()).abs() < 1e-6, "tick {tick_after}");
        assert!(r.cap_in0 > 0.0 && r.cap_in1 > 0.0);
        // Wider spacing means more room.
        let wide = Reserves::from_cl(s, l, 0, 200).unwrap();
        assert!(wide.cap_in0 + wide.cap_in1 > r.cap_in0 + r.cap_in1);
    }

    #[test]
    fn capped_profit_is_never_above_uncapped() {
        let s = 2.0 * 2f64.powi(96);
        let p = Reserves::from_cl(s, 1e20, 500, 1).unwrap();
        let q = Reserves::from_cl(s * 1.02, 1e20, 500, 1).unwrap(); // ~4% price gap
        let capped = best_arb(&p, &q).unwrap();
        let mut p_inf = p;
        let mut q_inf = q;
        for r in [&mut p_inf, &mut q_inf] {
            r.cap_in0 = f64::INFINITY;
            r.cap_in1 = f64::INFINITY;
        }
        let free = best_arb(&p_inf, &q_inf).unwrap();
        assert!(capped.profit > 0.0);
        assert!(capped.profit < free.profit * 0.1, "capped {} free {}", capped.profit, free.profit);
    }

    #[test]
    fn rejects_degenerate_state() {
        assert!(Reserves::from_cl(0.0, 1e18, 500, 10).is_none());
        assert!(Reserves::from_cl(1e20, 0.0, 500, 10).is_none());
        assert!(Reserves::from_v2(0.0, 1.0, 3000).is_none());
    }
}
