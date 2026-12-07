//! Thin JSON-RPC layer over alloy: rate limiting, retries, adaptive eth_getLogs
//! and Multicall3 batching. Read-only: there is no signer anywhere in this crate.

use crate::config::RpcCfg;

use alloy::primitives::{address, Address, Bytes, B256, U256};
use alloy::providers::{DynProvider, Provider, ProviderBuilder};
use alloy::rpc::types::{Block, Filter, Log, TransactionReceipt, TransactionRequest};
use alloy::sol;
use alloy::sol_types::SolCall;
use anyhow::{anyhow, Result};
use std::time::Duration;
use tokio::sync::Mutex;
use tokio::time::{sleep, Instant};
use tracing::{debug, warn};

/// RPC calls that failed (before retry). Shown on the dashboard.
pub static RPC_ERRORS: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

const MAX_GAP: Duration = Duration::from_secs(2);

pub const MULTICALL3: Address = address!("cA11bde05977b3631167028862bE2a173976CA11");
const MULTICALL_CHUNK: usize = 150;

sol! {
    struct Call3 { address target; bool allowFailure; bytes callData; }
    struct Result3 { bool success; bytes returnData; }
    function aggregate3(Call3[] calldata calls) external payable returns (Result3[] memory returnData);
}

pub struct Rpc {
    provider: DynProvider,
    tick_calls: std::sync::Mutex<std::collections::BTreeMap<i64, u64>>,
    min_gap: Duration,
    /// Current spacing between calls: grows on 429, shrinks back on success (like TCP AIMD).
    gap: Mutex<Duration>,
    timeout: Duration,
    next_slot: Mutex<Instant>,
    log_range: Mutex<u64>,
    max_log_range: u64,
}

/// The provider is asking us to slow down (HTTP 429 or a JSON-RPC rate-limit error).
/// Checked before `is_range_error`, because "Too Many Requests" would otherwise
/// look like "too many results" and skip the retry.
fn is_rate_limited(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    ["429", "too many requests", "rate limit", "rate-limit", "ratelimit", "-32005"].iter().any(|k| m.contains(k))
}

/// Errors that retrying cannot fix: the node refuses old data without a paid
/// token, or its answer does not decode. Fail fast instead of backing off for minutes.
fn is_permanent(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    ["archive", "personal token", "deserialization error", "unknown variant", "not whitelisted", "not allowed", "-32601"].iter().any(|k| m.contains(k))
}

fn is_out_of_gas(msg: &str) -> bool {
    let m = msg.to_ascii_lowercase();
    m.contains("out of gas") || m.contains("gas required exceeds")
}

/// Errors that mean "ask for fewer blocks", as phrased by common RPC providers.
fn is_range_error(msg: &str) -> bool {
    if is_rate_limited(msg) {
        return false;
    }
    let m = msg.to_ascii_lowercase();
    ["range", "too many", "limit", "exceed", "10000", "response size", "query returned more"]
        .iter()
        .any(|k| m.contains(k))
}

impl Rpc {
    pub fn new(cfg: &RpcCfg) -> Result<Self> {
        let url = cfg.url.parse()?;
        let provider = ProviderBuilder::new().connect_http(url).erased();
        Ok(Self {
            provider,
            tick_calls: Default::default(),
            timeout: Duration::from_secs(cfg.timeout_sec.max(1)),
            min_gap: Duration::from_secs_f64(1.0 / cfg.max_rps.max(1) as f64),
            gap: Mutex::new(Duration::from_secs_f64(1.0 / cfg.max_rps.max(1) as f64)),
            next_slot: Mutex::new(Instant::now()),
            log_range: Mutex::new(cfg.initial_log_range.max(1)),
            max_log_range: cfg.max_log_range.max(1),
        })
    }

    async fn throttle(&self) {
        let wait_until = {
            let mut slot = self.next_slot.lock().await;
            let now = Instant::now();
            let start = (*slot).max(now);
            *slot = start + *self.gap.lock().await;
            start
        };
        tokio::time::sleep_until(wait_until).await;
    }

    /// Rate limited: double the spacing and pause every caller for `pause`.
    async fn slow_down(&self, pause: Duration) {
        let gap = {
            let mut g = self.gap.lock().await;
            *g = (*g * 2).min(MAX_GAP);
            *g
        };
        let mut slot = self.next_slot.lock().await;
        *slot = (*slot).max(Instant::now() + pause);
        warn!(gap_ms = gap.as_millis() as u64, pause_s = pause.as_secs(), "rpc rate limited, slowing down");
    }

    /// Success: creep back toward the configured rate.
    async fn speed_up(&self) {
        let mut g = self.gap.lock().await;
        if *g > self.min_gap {
            *g = (g.mul_f64(0.97)).max(self.min_gap);
        }
    }

    async fn retry<T, F, Fut>(&self, what: &str, mut f: F) -> Result<T>
    where
        F: FnMut() -> Fut,
        Fut: std::future::Future<Output = Result<T>>,
    {
        let mut delay = Duration::from_millis(500);
        let mut last = None;
        for attempt in 0..10 {
            self.throttle().await;
            let res = match tokio::time::timeout(self.timeout, f()).await {
                Ok(r) => r,
                Err(_) => Err(anyhow!("{what}: timed out")),
            };
            match res {
                Ok(v) => {
                    self.speed_up().await;
                    return Ok(v);
                }
                Err(e) => {
                    let msg = e.to_string();
                    if is_range_error(&msg) || is_permanent(&msg) || (what == "eth_call" && is_out_of_gas(&msg)) {
                        RPC_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        return Err(e);
                    }
                    if is_rate_limited(&msg) {
                        delay = delay.max(Duration::from_secs(2));
                        self.slow_down(delay).await;
                    }
                    RPC_ERRORS.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    debug!(what, attempt, error = %msg, "rpc retry");
                    last = Some(e);
                    sleep(delay).await;
                    delay = (delay * 2).min(Duration::from_secs(60));
                }
            }
        }
        Err(last.unwrap_or_else(|| anyhow!("{what}: retries exhausted")))
    }

    pub async fn block_number(&self) -> Result<u64> {
        self.retry("blockNumber", || async { Ok(self.provider.get_block_number().await?) }).await
    }

    pub async fn block(&self, n: u64) -> Result<Block> {
        self.retry("getBlock", || async {
            self.provider
                .get_block_by_number(n.into())
                .await?
                .ok_or_else(|| anyhow!("block {n} not found"))
        })
        .await
    }

    pub async fn block_timestamp(&self, n: u64) -> Result<u64> {
        Ok(self.block(n).await?.header.timestamp)
    }

    /// Find the first block at or after `ts`. Only touches recent blocks: block 1 is
    /// often pruned or behind an archive paywall on free RPCs (and missing on Optimism).
    pub async fn block_at_or_after(&self, ts: u64, latest: u64) -> Result<u64> {
        let head_ts = self.block_timestamp(latest).await?;
        if ts >= head_ts {
            return Ok(latest);
        }
        let k = latest.min(1_000).max(1);
        let back_ts = self.block_timestamp(latest - k).await?;
        let block_time = ((head_ts.saturating_sub(back_ts)) as f64 / k as f64).max(0.05);
        // Overshoot the estimate, then widen until the lower bound is old enough.
        let mut dist = ((head_ts - ts) as f64 / block_time * 1.2) as u64 + 10;
        let mut lo;
        loop {
            lo = latest.saturating_sub(dist);
            if lo == 0 || self.block_timestamp(lo).await? < ts {
                break;
            }
            dist *= 2;
        }
        let mut hi = latest;
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            if self.block_timestamp(mid).await? < ts {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        Ok(lo)
    }

    /// All tracked pool logs in [from, to], splitting the range when the provider objects.
    pub async fn pool_logs(&self, from: u64, to: u64, topics: &[B256]) -> Result<Vec<Log>> {
        let mut out = Vec::new();
        let mut start = from;
        while start <= to {
            let range = *self.log_range.lock().await;
            let end = (start + range - 1).min(to);
            let filter = Filter::new().from_block(start).to_block(end).event_signature(topics.to_vec());
            let res = self
                .retry("getLogs", || async { Ok(self.provider.get_logs(&filter).await?) })
                .await;
            match res {
                Ok(logs) => {
                    let n = logs.len();
                    out.extend(logs);
                    start = end + 1;
                    let mut r = self.log_range.lock().await;
                    if n < 2_000 && *r < self.max_log_range {
                        *r = (*r * 2).min(self.max_log_range);
                    }
                }
                Err(e) if is_range_error(&e.to_string()) && range > 1 => {
                    let mut r = self.log_range.lock().await;
                    *r = (range / 2).max(1);
                    warn!(new_range = *r, "getLogs range reduced");
                }
                Err(e) => return Err(e),
            }
        }
        Ok(out)
    }

    pub fn take_tick_calls(&self) -> std::collections::BTreeMap<i64, u64> {
        std::mem::take(&mut *self.tick_calls.lock().expect("tick call counter"))
    }

    async fn call(&self, to: Address, data: Bytes, tick_block: Option<u64>) -> Result<Bytes> {
        let tx = TransactionRequest::default().to(to).input(data.into());
        self.retry("eth_call", || {
            let tx = tx.clone();
            async move {
                let call = self.provider.call(tx);
                if let Some(block) = tick_block {
                    let hour = crate::now_secs() / 3600;
                    *self.tick_calls.lock().expect("tick call counter").entry(hour).or_default() += 1;
                    Ok(call.block(block.into()).await?)
                } else {
                    Ok(call.await?)
                }
            }
        })
        .await
    }

    /// Batch view calls through Multicall3, in input order. Each result is None if that
    /// call reverted. A chunk that blows the node's gas cap is split until the offending
    /// call is alone, and that call alone yields None.
    pub async fn multicall(&self, calls: Vec<(Address, Bytes)>) -> Result<Vec<Option<Bytes>>> {
        self.multicall_at(calls, None).await
    }

    pub async fn tick_multicall(&self, calls: Vec<(Address, Bytes)>, block: u64) -> Result<Vec<Option<Bytes>>> {
        self.multicall_at(calls, Some(block)).await
    }

    async fn multicall_at(&self, calls: Vec<(Address, Bytes)>, tick_block: Option<u64>) -> Result<Vec<Option<Bytes>>> {
        let mut out = Vec::with_capacity(calls.len());
        for chunk in calls.chunks(MULTICALL_CHUNK) {
            let mut ranges = vec![(0, chunk.len())];
            while let Some((start, end)) = ranges.pop() {
                let req = aggregate3Call {
                    calls: chunk[start..end]
                        .iter()
                        .map(|(t, d)| Call3 { target: *t, allowFailure: true, callData: d.clone() })
                        .collect(),
                };
                let raw = match self.call(MULTICALL3, req.abi_encode().into(), tick_block).await {
                    Ok(raw) => raw,
                    Err(e) if is_out_of_gas(&e.to_string()) => {
                        if end - start == 1 {
                            out.push(None);
                        } else {
                            let mid = start + (end - start) / 2;
                            // LIFO: the left half is popped first, so results stay in order.
                            ranges.push((mid, end));
                            ranges.push((start, mid));
                        }
                        continue;
                    }
                    Err(e) => return Err(e),
                };
                let results = aggregate3Call::abi_decode_returns(&raw)?;
                if results.len() != end - start {
                    return Err(anyhow!("multicall returned {} results for {} calls", results.len(), end - start));
                }
                out.extend(results.into_iter().map(|r| r.success.then_some(r.returnData)));
            }
        }
        Ok(out)
    }

    pub async fn tx_and_receipt(&self, hash: B256) -> Result<Option<(Address, TransactionReceipt)>> {
        let receipt = self
            .retry("getReceipt", || async { Ok(self.provider.get_transaction_receipt(hash).await?) })
            .await?;
        Ok(receipt.map(|r| (r.from, r)))
    }

    /// One receipt as plain JSON (chain-specific tx types break alloy's typed receipt).
    pub async fn raw_receipt(&self, hash: B256) -> Result<Option<serde_json::Value>> {
        self.retry("getReceipt", || async {
            Ok(self.provider.raw_request("eth_getTransactionReceipt".into(), (format!("{hash:#x}"),)).await?)
        })
        .await
    }

    /// Native value a tx sent (`msg.value`), read as plain JSON for the same reason as below.
    pub async fn tx_value(&self, hash: B256) -> Result<Option<U256>> {
        let raw: Option<serde_json::Value> = self
            .retry("getTransaction", || async {
                Ok(self.provider.raw_request("eth_getTransactionByHash".into(), (format!("{hash:#x}"),)).await?)
            })
            .await?;
        Ok(raw.and_then(|t| t.get("value")?.as_str().and_then(|v| U256::from_str_radix(v.trim_start_matches("0x"), 16).ok())))
    }

    /// Every receipt in one block, as (succeeded, emitted_logs, gas_used). Read as plain
    /// JSON because chain-specific tx types (Arbitrum 0x6a, OP-stack 0x7e) do not decode
    /// into alloy's Ethereum receipt type.
    pub async fn block_receipts(&self, n: u64) -> Result<Option<Vec<(bool, bool, u64)>>> {
        let raw: Option<Vec<serde_json::Value>> = self
            .retry("getBlockReceipts", || async {
                Ok(self.provider.raw_request("eth_getBlockReceipts".into(), (format!("{n:#x}"),)).await?)
            })
            .await?;
        Ok(raw.map(|v| v.iter().map(receipt_summary).collect()))
    }
}

fn hex_u64(v: &serde_json::Value) -> Option<u64> {
    u64::from_str_radix(v.as_str()?.trim_start_matches("0x"), 16).ok()
}

/// (succeeded, emitted_logs, gas_used) from one JSON receipt. Pre-Byzantium
/// receipts have no status; count those as succeeded.
fn receipt_summary(r: &serde_json::Value) -> (bool, bool, u64) {
    let ok = r.get("status").and_then(hex_u64).map_or(true, |s| s == 1);
    let logs = r.get("logs").and_then(|l| l.as_array()).is_some_and(|l| !l.is_empty());
    (ok, logs, r.get("gasUsed").and_then(hex_u64).unwrap_or(0))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn multicall_gas_errors_are_recognised() {
        assert!(is_out_of_gas("-32000 OUT OF GAS"));
        assert!(is_out_of_gas("Gas required EXCEEDS: 50000000"));
        assert!(!is_out_of_gas("execution reverted"));
        assert!(!is_out_of_gas("HTTP 429: rate limit exceeded"));
    }

    #[test]
    fn receipts_of_any_tx_type_are_read() {
        let v: serde_json::Value = serde_json::json!([
            {"type":"0x6a","status":"0x1","gasUsed":"0x0","logs":[]},
            {"type":"0x7e","status":"0x0","gasUsed":"0x5208","logs":[]},
            {"type":"0x2","status":"0x1","gasUsed":"0x10","logs":[{"address":"0x00"}]}
        ]);
        let got: Vec<_> = v.as_array().unwrap().iter().map(receipt_summary).collect();
        assert_eq!(got, vec![(true, false, 0), (false, false, 21_000), (true, true, 16)]);
    }

    #[test]
    fn archive_refusals_are_not_retried() {
        assert!(is_permanent("HTTP error 403 with body: Archive requests require a personal token"));
        assert!(is_permanent("deserialization error: unknown variant `0x6a`"));
        assert!(is_permanent("-32601 rpc method is not whitelisted"));
        assert!(!is_permanent("HTTP error 429"));
    }

    #[test]
    fn range_errors_are_recognised() {
        assert!(is_range_error("query returned more than 10000 results"));
        assert!(is_range_error("block range too large"));
        assert!(is_range_error("Log response size exceeded"));
        assert!(!is_range_error("connection reset by peer"));
    }

    #[test]
    fn rate_limits_are_not_range_errors() {
        let m = r#"HTTP error 429 with body: {"jsonrpc":"2.0","error":{"code":429,"message":"Too Many Requests"}}"#;
        assert!(is_rate_limited(m));
        assert!(!is_range_error(m));
        assert!(is_rate_limited("daily request rate limit exceeded"));
        assert!(!is_rate_limited("block range too large"));
    }
}
