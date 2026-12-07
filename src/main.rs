//! flasharb-shadow: records Arbitrum DEX arbitrage opportunities and who took
//! them. It never signs or sends a transaction and holds no keys.

mod amm;
mod config;
mod dashboard;
mod detector;
mod depth;
mod events;
mod ledger;
mod pools;
mod price;
mod report;
mod rivals;
mod rpc;
mod web;

use alloy::primitives::{Address, B256};
use anyhow::Result;
use clap::{Parser, Subcommand};
use config::Config;
use detector::{CloseKind, Detector};
use depth::Target;
use ledger::{BlockStats, CloserTx, Ledger, PoolRow};
use price::Oracle;
use rpc::Rpc;
use std::collections::{HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tracing::{info, warn};

#[derive(Parser)]
#[command(version, about = "FlashArb shadow recorder (records only, never sends)")]
struct Cli {
    #[arg(long, default_value = "config.toml")]
    config: PathBuf,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Follow the chain and record opportunities (default).
    Run,
    /// Serve only the dashboard over an existing ledger (no chain access).
    Serve,
    /// Print the markdown report from the ledger.
    Report {
        #[arg(long)]
        out: Option<PathBuf>,
    },
}

/// A block range with the timestamps of its ends, used to date opportunities.
#[derive(Debug, Clone, Copy)]
struct BlockSpan {
    from: u64,
    to: u64,
    from_ts: u64,
    to_ts: u64,
}

impl BlockSpan {
    /// Linear interpolation between the two end timestamps (Arbitrum block times are near-constant).
    fn ts_of(&self, block: u64) -> u64 {
        if self.to <= self.from || self.to_ts <= self.from_ts {
            return self.to_ts;
        }
        let b = block.clamp(self.from, self.to) - self.from;
        self.from_ts + (self.to_ts - self.from_ts) * b / (self.to - self.from)
    }
}

/// Classify pools in batches of this size.
const RESOLVE_BATCH: usize = 100;
/// Competitor tx lookups per loop iteration.
const ENRICH_PER_LOOP: usize = 3;
/// Rival receipts read per loop; the hourly budget in config is the real limit.
const RIVALS_PER_LOOP: usize = 2;

fn now_secs() -> i64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs() as i64).unwrap_or(0)
}

/// What to do after `fails` consecutive failures of the span `from..=to`.
#[derive(Debug, PartialEq, Eq)]
enum Action {
    Retry,
    /// Retry a narrower span ending here.
    Narrow(u64),
    /// Give up on blocks up to here and move on.
    Skip { to: u64, archive: bool },
}

/// A batch that keeps failing must never freeze the chain: narrow it down to one
/// block, then skip that block. A node that refuses old blocks ("archive") never
/// will serve them, so jump to the head instead.
fn next_action(fails: u32, from: u64, to: u64, latest: u64, err: &str) -> Action {
    if fails < MAX_BATCH_FAILS {
        return Action::Retry;
    }
    if err.to_ascii_lowercase().contains("archive") {
        return if from < latest { Action::Skip { to: latest - 1, archive: true } } else { Action::Retry };
    }
    if from < to {
        Action::Narrow(from + (to - from) / 2)
    } else {
        Action::Skip { to, archive: false }
    }
}

const MAX_BATCH_FAILS: u32 = 5;

#[cfg(test)]
mod tests {
    use super::{next_action, Action, BlockSpan};

    #[test]
    fn repeated_failures_narrow_then_skip_one_block() {
        assert_eq!(next_action(4, 10, 14, 20, "timeout"), Action::Retry);
        assert_eq!(next_action(5, 10, 14, 20, "timeout"), Action::Narrow(12));
        assert_eq!(next_action(5, 10, 11, 20, "timeout"), Action::Narrow(10));
        assert_eq!(next_action(4, 10, 10, 20, "timeout"), Action::Retry);
        assert_eq!(next_action(5, 10, 10, 20, "timeout"), Action::Skip { to: 10, archive: false });
    }

    #[test]
    fn archive_errors_jump_to_the_head() {
        let err = "HTTP 403: Archive requests require a personal token";
        assert_eq!(next_action(4, 10, 12, 20, err), Action::Retry);
        assert_eq!(next_action(5, 10, 12, 20, err), Action::Skip { to: 19, archive: true });
        assert_eq!(next_action(5, 20, 20, 20, err), Action::Retry);
    }

    #[test]
    fn block_span_interpolates() {
        let s = BlockSpan { from: 100, to: 200, from_ts: 1_000, to_ts: 1_025 };
        assert_eq!(s.ts_of(100), 1_000);
        assert_eq!(s.ts_of(200), 1_025);
        assert_eq!(s.ts_of(140), 1_010);
        assert_eq!(s.ts_of(50), 1_000);
        let one = BlockSpan { from: 5, to: 5, from_ts: 9, to_ts: 10 };
        assert_eq!(one.ts_of(5), 10);
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let cli = Cli::parse();
    let cfg = Config::load(&cli.config)?;
    match cli.cmd.unwrap_or(Cmd::Run) {
        Cmd::Report { out } => {
            let ledger = Ledger::open(cfg.run.db_path.as_ref())?;
            let md = report::render(&ledger.conn, &cfg)?;
            match out {
                Some(p) => std::fs::write(p, md)?,
                None => println!("{md}"),
            }
            Ok(())
        }
        Cmd::Serve => {
            Ledger::open(cfg.run.db_path.as_ref())?;
            let (bind, db) = (cfg.web.bind.clone(), PathBuf::from(&cfg.run.db_path));
            web::serve(&bind, db, cfg).await
        }
        Cmd::Run => run(cfg).await,
    }
}

struct Runner {
    cfg: Config,
    rpc: Rpc,
    ledger: Ledger,
    det: Detector,
    /// Every pool we've classified (verified or not), so we never ask twice.
    classified: HashSet<Address>,
    /// Factory of each rejected pool, for the "unknown factories" table.
    rejected_factory: HashMap<Address, Address>,
    enrich_queue: VecDeque<(i64, B256)>,
    enrich_done: u64,
    base_fee_cache: HashMap<u64, u128>,
    rivals: RivalSampler,
}

/// Picks which multi-swap txs get a receipt read, within an hourly budget.
/// Sampling is by tx hash at a rate set from last hour's volume, so every
/// part of the hour is equally likely to be sampled and totals can be scaled up.
struct RivalSampler {
    queue: VecDeque<(rivals::Candidate, i64)>,
    hour: i64,
    rate: f64,
    seen: u64,
    sampled: u64,
    arbs: u64,
    last_tick: i64,
}

impl RivalSampler {
    fn new() -> Self {
        Self { queue: VecDeque::new(), hour: 0, rate: 1.0, seen: 0, sampled: 0, arbs: 0, last_tick: 0 }
    }

    /// Hash-based coin flip: the first 8 bytes of the tx hash as a fraction of u64::MAX.
    fn keep(tx: &B256, rate: f64) -> bool {
        let x = u64::from_be_bytes(tx.0[..8].try_into().unwrap()) as f64 / u64::MAX as f64;
        x < rate
    }
}

fn register_pool(det: &mut Detector, row: PoolRow, cfg: &Config) {
    if row.note.starts_with("fee from config") {
        det.measure_fee(row.info.address);
    }
    if let Some(target) = Target::for_pool(&row, cfg) {
        det.ticks.targets.insert(row.info.address, target);
    }
    det.add_pool(row.info);
}

async fn run(cfg: Config) -> Result<()> {
    let rpc = Rpc::new(&cfg.rpc)?;
    let ledger = Ledger::open(cfg.run.db_path.as_ref())?;
    let oracle = Oracle::new(cfg.tokens.weth, cfg.tokens.stables.clone()).with_stables18(cfg.tokens.stables18.clone());
    let mut det = Detector::new(cfg.detect.clone(), oracle, cfg.tokens.majors.clone());
    let want = pools::CLASSIFIER_VERSION.to_string();
    let have = ledger.meta("classifier_version")?;
    if have.as_deref() != Some(want.as_str()) {
        if ledger.last_block()?.is_some() {
            // Keep the old numbers for comparison before wiping them.
            let old = have.unwrap_or_else(|| "0".into());
            let backup = PathBuf::from(&cfg.run.db_path).with_file_name(format!("ledger.v{old}.sqlite"));
            if !backup.exists() {
                match ledger.conn.execute("VACUUM INTO ?1", [backup.to_string_lossy().as_ref()]) {
                    Ok(_) => info!(path = %backup.display(), "old ledger saved"),
                    Err(e) => warn!(error = %e, "could not save the old ledger"),
                }
            }
            warn!(version = %want, "detection rules changed: rebuilding the ledger from scratch");
        }
        ledger.reset()?;
        ledger.set_meta("classifier_version", &want)?;
    }
    if ledger.meta("depth_version")?.as_deref() != Some(ledger::DEPTH_VERSION) {
        ledger.set_meta("depth_version", ledger::DEPTH_VERSION)?;
    }
    if ledger.meta("rivals_version")?.as_deref() != Some(rivals::RIVALS_VERSION) {
        // Rival rows are only a sample of the last hours; drop ones judged by an older rule.
        ledger.clear_rivals()?;
        ledger.set_meta("rivals_version", rivals::RIVALS_VERSION)?;
    }
    let mut classified = HashSet::new();
    let mut rejected_factory = HashMap::new();
    let configured: HashSet<Address> = cfg.factories.iter().map(|f| f.address).collect();
    for row in ledger.load_pools()? {
        // A pool rejected only because its factory was not configured yet gets
        // classified again now that it is (e.g. PancakeSwap v3 added later).
        if !row.verified && configured.contains(&row.factory) {
            continue;
        }
        classified.insert(row.info.address);
        if row.verified {
            register_pool(&mut det, row, &cfg);
        } else {
            rejected_factory.insert(row.info.address, row.factory);
        }
    }
    let enrich_done = ledger.closer_tx_count()?;
    if cfg.web.enabled {
        let (bind, db, c) = (cfg.web.bind.clone(), PathBuf::from(&cfg.run.db_path), cfg.clone());
        tokio::spawn(async move {
            if let Err(e) = web::serve(&bind, db, c).await {
                warn!(error = %e, "dashboard stopped");
            }
        });
    }
    info!(pools = classified.len(), "loaded pool registry");
    let mut r = Runner {
        cfg,
        rpc,
        ledger,
        det,
        classified,
        rejected_factory,
        enrich_queue: VecDeque::new(),
        enrich_done,
        base_fee_cache: HashMap::new(),
        rivals: RivalSampler::new(),
    };
    r.main_loop().await
}

impl Runner {
    async fn start_block(&self, latest: u64) -> Result<u64> {
        if let Some(b) = self.ledger.last_block()? {
            return Ok(b + 1);
        }
        if self.cfg.run.backfill_hours == 0 {
            return Ok(latest);
        }
        let now = self.rpc.block_timestamp(latest).await?;
        let ts = now.saturating_sub(self.cfg.run.backfill_hours * 3600);
        match self.rpc.block_at_or_after(ts, latest).await {
            Ok(b) => {
                info!(from = b, hours = self.cfg.run.backfill_hours, "backfilling");
                Ok(b)
            }
            // Free RPCs often refuse old blocks; start live rather than crash-loop.
            Err(e) => {
                warn!(error = %e, "backfill start not found, starting from the chain head");
                Ok(latest)
            }
        }
    }

    async fn main_loop(&mut self) -> Result<()> {
        let latest = self.rpc.block_number().await?;
        let mut next = self.start_block(latest).await?;
        // In-memory state is empty after every start, so warm up before recording.
        let start_ts = self.rpc.block_timestamp(next).await?;
        let warmup = self.cfg.run.warmup_minutes * 60;
        let mut warm_until = start_ts + warmup;
        self.det.recording = false;
        let mut prev_ts = start_ts;
        let mut retry_to: Option<u64> = None;
        let mut fails = 0u32;
        let mut last_log = std::time::Instant::now();
        let mut last_report = std::time::Instant::now();
        let poll = Duration::from_millis(self.cfg.run.poll_ms);
        let stop = tokio::signal::ctrl_c();
        tokio::pin!(stop);

        loop {
            let latest = tokio::select! {
                _ = &mut stop => { info!("shutting down"); return Ok(()); }
                b = self.rpc.block_number() => match b {
                    Ok(b) => b,
                    Err(e) => {
                        // Never let a transient RPC failure end the process: a restart
                        // forgets every open opportunity and re-warms for 10 minutes.
                        warn!(error = %e, "blockNumber failed, retrying");
                        tokio::time::sleep(Duration::from_secs(10)).await;
                        continue;
                    }
                },
            };
            if next > latest {
                self.enrich().await;
                self.read_rivals().await;
                tokio::time::sleep(poll).await;
                continue;
            }
            web::CHAIN_HEAD.store(latest, std::sync::atomic::Ordering::Relaxed);
            let max_to = next.saturating_add(self.cfg.rpc.max_log_range.saturating_sub(1));
            let to = latest.min(retry_to.unwrap_or(max_to)).max(next);
            let result = match self.rpc.block_timestamp(to).await {
                Ok(to_ts) => {
                    let span = BlockSpan { from: next, to, from_ts: prev_ts, to_ts };
                    self.process(span).await.map(|n| (to_ts, n))
                }
                Err(e) => Err(e),
            };
            let (to, to_ts, recording, n_events) = match result {
                Ok((to_ts, n)) => (to, to_ts, self.det.recording, n),
                Err(e) => {
                    fails += 1;
                    match next_action(fails, next, to, latest, &e.to_string()) {
                        Action::Retry => {
                            retry_to = Some(to);
                            warn!(error = %e, from = next, to, fails, "batch failed, retrying");
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            continue;
                        }
                        Action::Narrow(end) => {
                            retry_to = Some(end);
                            fails = 0;
                            warn!(error = %e, from = next, to, retry_to = end, "batch keeps failing, retrying a narrower span");
                            continue;
                        }
                        Action::Skip { to: end, archive } => {
                            let end_ts = self.rpc.block_timestamp(end).await.unwrap_or(prev_ts);
                            // Pool state missed these blocks: warm up again before recording.
                            self.det.recording = false;
                            warm_until = end_ts + warmup;
                            warn!(error = %e, from = next, to = end, archive, "skipping span after repeated failures");
                            (end, end_ts, false, 0)
                        }
                    }
                }
            };
            fails = 0;
            retry_to = None;
            self.ledger.add_coverage(next, to, prev_ts, to_ts, recording, n_events)?;
            self.ledger.set_last_block(to)?;
            prev_ts = to_ts;
            web::LAST_TS.store(to_ts, std::sync::atomic::Ordering::Relaxed);
            web::RECORDING.store(self.det.recording, std::sync::atomic::Ordering::Relaxed);
            if !self.det.recording && to_ts >= warm_until {
                self.det.recording = true;
                info!(block = to, "warm-up done, recording");
            }
            next = to + 1;
            self.enrich().await;
            self.read_rivals().await;

            if last_log.elapsed() > Duration::from_secs(60) {
                info!(
                    block = to,
                    behind = latest.saturating_sub(to),
                    pools = self.classified.len(),
                    open = self.det.open_count(),
                    "progress"
                );
                last_log = std::time::Instant::now();
            }
            if last_report.elapsed() > Duration::from_secs(3600) {
                self.write_report();
                last_report = std::time::Instant::now();
            }
        }
    }

    fn write_report(&self) {
        let path = PathBuf::from(&self.cfg.run.db_path).with_file_name("report.md");
        match report::render(&self.ledger.conn, &self.cfg).map(|md| std::fs::write(&path, md)) {
            Ok(Ok(())) => info!(path = %path.display(), "report written"),
            Ok(Err(e)) => warn!(error = %e, "report write failed"),
            Err(e) => warn!(error = %e, "report render failed"),
        }
    }

    /// Fetch, classify, detect and record one block range. Returns the number of events.
    async fn process(&mut self, span: BlockSpan) -> Result<u64> {
        let topics = events::log_topics(self.cfg.rivals.enabled || self.cfg.v4.enabled());
        let logs = self.rpc.pool_logs(span.from, span.to, &topics).await?;
        // v4 swaps count only when v4 is on and the log really comes from the PoolManager.
        let pm = self.cfg.v4.pool_manager.filter(|_| self.cfg.v4.enabled());
        let mut evs: Vec<_> = logs
            .iter()
            .filter_map(events::decode)
            .filter(|e| e.v4.is_none_or(|(_, emitter)| Some(emitter) == pm))
            .collect();
        evs.sort_by_key(|e| (e.block, e.tx_index, e.log_index));

        let mut v4_ids: Vec<B256> = Vec::new();
        let unknown: Vec<Address> = {
            let mut seen = HashSet::new();
            evs.iter()
                .filter(|e| !matches!(e.update, events::Update::Liquidity { .. }))
                .filter(|e| !self.classified.contains(&e.pool) && seen.insert(e.pool))
                .filter_map(|e| match e.v4 {
                    Some((id, _)) => {
                        v4_ids.push(id);
                        None
                    }
                    None => Some(e.pool),
                })
                .collect()
        };
        for chunk in v4_ids.chunks(RESOLVE_BATCH) {
            for row in pools::resolve_v4(&self.rpc, &self.cfg, chunk).await? {
                self.ledger.upsert_pool(&row)?;
                self.classified.insert(row.info.address);
                if row.verified {
                    register_pool(&mut self.det, row, &self.cfg);
                } else {
                    self.rejected_factory.insert(row.info.address, row.factory);
                }
            }
        }
        for chunk in unknown.chunks(RESOLVE_BATCH) {
            for row in pools::resolve(&self.rpc, &self.cfg, chunk).await? {
                self.ledger.upsert_pool(&row)?;
                self.classified.insert(row.info.address);
                if row.verified {
                    register_pool(&mut self.det, row, &self.cfg);
                } else {
                    self.rejected_factory.insert(row.info.address, row.factory);
                }
            }
        }

        // Sample rivals only after pool resolution succeeded: a failure replays these logs.
        if self.cfg.rivals.enabled && self.det.recording {
            self.queue_rivals(&logs, &span)?;
        }
        let mut unknown_counts: HashMap<Address, u64> = HashMap::new();
        let mut finished = Vec::new();
        self.det.ticks.prepare_batch(&evs);
        for ev in &evs {
            if let Some(f) = self.rejected_factory.get(&ev.pool) {
                if ev.v4.is_none() {
                    *unknown_counts.entry(*f).or_default() += 1;
                }
                continue;
            }
            finished.extend(self.det.on_event(ev, Some(&self.rpc)).await);
        }
        // `to` is a whole block, so the last tx is complete.
        finished.extend(self.det.finish_tx(Some(&self.rpc)).await);

        let now = now_secs();
        for (hour, calls) in self.rpc.take_tick_calls() {
            self.ledger.bump_tick_calls(hour, calls)?;
        }
        let tx = self.ledger.conn.unchecked_transaction()?;
        for (pool, fee) in std::mem::take(&mut self.det.fee_changes) {
            self.ledger.set_pool_fee(pool, fee)?;
        }
        for o in &finished {
            let id = self.ledger.insert_opportunity(o, now, span.ts_of(o.open_block) as i64)?;
            let wanted = self.enrich_done + self.enrich_queue.len() as u64;
            if o.close_kind == CloseKind::Arb && !o.suspect && wanted < self.cfg.detect.max_closer_tx_lookups {
                if let Some(h) = o.close_tx {
                    self.enrich_queue.push_back((id, h));
                }
            }
        }
        for (f, n) in unknown_counts {
            if f != Address::ZERO {
                self.ledger.bump_unknown_factory(f, n)?;
            }
        }
        tx.commit()?;
        Ok(evs.len() as u64)
    }

    /// Sample this range's multi-swap txs for receipt reads, and roll the hourly counters.
    fn queue_rivals(&mut self, logs: &[alloy::rpc::types::Log], span: &BlockSpan) -> Result<()> {
        let budget = self.cfg.rivals.max_lookups_per_hour.max(1) as f64;
        let r = &mut self.rivals;
        let hour = span.to_ts as i64 / 3600;
        if hour != r.hour {
            if r.hour != 0 {
                self.ledger.bump_rival_sampling(r.hour, r.seen, r.sampled, r.arbs, r.rate)?;
                // Aim the next hour at ~90% of the budget given this hour's volume.
                r.rate = if r.seen == 0 { 1.0 } else { (0.9 * budget / r.seen as f64).min(1.0) };
            }
            r.hour = hour;
            r.seen = 0;
            r.sampled = 0;
            r.arbs = 0;
        }
        for c in rivals::candidates(logs) {
            r.seen += 1;
            let room = (r.sampled as f64) < budget && r.queue.len() < 2_000;
            if room && RivalSampler::keep(&c.tx, r.rate) {
                r.sampled += 1;
                let ts = span.ts_of(c.block) as i64;
                r.queue.push_back((c, ts));
            }
        }
        // Native token price (`tokens.weth`) about once a minute, for the volatility side.
        let ts = span.to_ts as i64;
        if ts - r.last_tick >= 60 {
            if let Some(p) = self.det.oracle.usd_per_raw(self.cfg.tokens.weth) {
                self.ledger.insert_price_tick(ts, p * 1e18)?;
                r.last_tick = ts;
            }
        }
        Ok(())
    }

    async fn base_fee(&mut self, block: u64) -> Result<u128> {
        if let Some(b) = self.base_fee_cache.get(&block) {
            return Ok(*b);
        }
        let b = self.rpc.block(block).await?.header.base_fee_per_gas.unwrap_or(0) as u128;
        if self.base_fee_cache.len() > 10_000 {
            self.base_fee_cache.clear();
        }
        self.base_fee_cache.insert(block, b);
        Ok(b)
    }

    /// Read a few sampled rival receipts and record the profitable cycles.
    async fn read_rivals(&mut self) {
        for _ in 0..RIVALS_PER_LOOP {
            let Some((c, ts)) = self.rivals.queue.pop_front() else { return };
            match self.read_rival(&c, ts).await {
                Ok(true) => self.rivals.arbs += 1,
                Ok(false) => {}
                Err(e) => warn!(error = %e, tx = %c.tx, "rival receipt lookup failed"),
            }
        }
    }

    async fn read_rival(&mut self, c: &rivals::Candidate, ts: i64) -> Result<bool> {
        let Some(rc) = self.rpc.raw_receipt(c.tx).await? else { return Ok(false) };
        let base_fee = self.base_fee(c.block).await?;
        match rivals::analyze(&rc, c, base_fee, &self.det.oracle, self.cfg.tokens.weth) {
            Some(a) => {
                // A tx that sent native ETH paid for its gain in a way Transfer logs don't show
                // (typically a user swap through a router, settled in a v4 PoolManager).
                if !self.rpc.tx_value(c.tx).await?.unwrap_or_default().is_zero() {
                    return Ok(false);
                }
                self.ledger.insert_rival_arb(&a, ts)?;
                Ok(true)
            }
            None => Ok(false),
        }
    }

    /// Look up a few competitor arbitrage txs: who sent them and what they paid.
    async fn enrich(&mut self) {
        for _ in 0..ENRICH_PER_LOOP {
            let Some((opp_id, hash)) = self.enrich_queue.pop_front() else { return };
            match self.enrich_one(opp_id, hash).await {
                Ok(()) => self.enrich_done += 1,
                Err(e) => warn!(error = %e, tx = %hash, "closer lookup failed"),
            }
        }
    }

    async fn enrich_one(&mut self, opp_id: i64, hash: B256) -> Result<()> {
        let Some((from, rc)) = self.rpc.tx_and_receipt(hash).await? else { return Ok(()) };
        let block = rc.block_number.unwrap_or_default();
        let base_fee = self.base_fee(block).await?;
        let egp = rc.effective_gas_price;
        let gas = rc.gas_used;
        let priority_wei = egp.saturating_sub(base_fee) as f64 * gas as f64;
        let total_wei = egp as f64 * gas as f64;
        let weth = self.cfg.tokens.weth;
        let usd = |wei: f64| self.det.oracle.usd(weth, wei).unwrap_or(0.0);
        self.ledger.insert_closer_tx(&CloserTx {
            tx: hash,
            opp_id,
            from,
            gas_used: gas,
            effective_gas_price: egp,
            base_fee,
            priority_usd: usd(priority_wei),
            total_fee_usd: usd(total_wei),
        })?;
        // How many other attempts failed in the same block? Best effort: some RPCs lack this method.
        if !self.ledger.has_block_stats(block)? {
            match self.rpc.block_receipts(block).await {
                Ok(Some(rcs)) => {
                    let stats = BlockStats::tally(block, rcs);
                    self.ledger.insert_block_stats(&stats)?;
                }
                Ok(None) => {}
                Err(e) => warn!(error = %e, block, "block receipts lookup failed"),
            }
        }
        Ok(())
    }
}
