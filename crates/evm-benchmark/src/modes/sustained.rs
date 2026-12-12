use super::signed_pool::SignedPool;
use crate::config::Config;
use crate::generators::evm_mix::EvmMixGenerator;
use crate::metrics::MetricsExporter;
use crate::signing::BatchSigner;
use crate::submission::rpc::SubmitError;
use crate::submission::{BlockTracker, LatencyTracker, Submitter};
use crate::types::{
    Mix, SignedTxWithMetadata, SubmissionErrorSummary, SustainedResult, TestMode, TransactionType,
    WindowEntry, benchmark_validity, merge_submission_error_summaries,
};
use alloy_primitives::{Address, B256, U256};
use alloy_signer_local::PrivateKeySigner;
use anyhow::Result;
use std::collections::{HashSet, VecDeque};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};
use tokio::sync::Mutex;

fn actual_tps(confirmed: u32, total_duration: Duration) -> f32 {
    if total_duration.as_secs_f32() > 0.0 {
        confirmed as f32 / total_duration.as_secs_f32()
    } else {
        0.0
    }
}

fn timeline_tps(confirmed: u32, elapsed_secs: f64) -> f64 {
    if elapsed_secs > 0.0 {
        confirmed as f64 / elapsed_secs
    } else {
        0.0
    }
}

fn signer_transaction_count(total_txs: usize, signer_count: usize, signer_idx: usize) -> usize {
    if signer_count == 0 || signer_idx >= signer_count {
        return 0;
    }

    let base = total_txs / signer_count;
    let extra = total_txs % signer_count;
    base + usize::from(signer_idx < extra)
}

/// Pre-signed pool size as a multiple of `tps * duration`. Workers skip missed
/// ticks, so they never consume more than about `tps * duration` transactions;
/// `BENCH_PRESIGN_HEADROOM` (for example 1.2) trims the default 5x, which at
/// thousands of TPS over long runs costs minutes of signing and gigabytes of memory.
fn presign_headroom() -> f64 {
    parse_presign_headroom(std::env::var("BENCH_PRESIGN_HEADROOM").ok().as_deref())
}

fn parse_presign_headroom(value: Option<&str>) -> f64 {
    value
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite() && *value >= 1.0)
        .unwrap_or(5.0)
}

fn presign_tx_count(target_tps: usize, duration_secs: u64, headroom: f64) -> usize {
    let base = target_tps.saturating_mul(duration_secs as usize) as f64;
    ((base * headroom).ceil() as usize).max(1000)
}

/// Accepted transactions with their submission wall-clock time, used by
/// shared-schedule unit tests; production workers buffer locally and merge on exit.
#[allow(dead_code)]
type SubmitLog = Arc<std::sync::Mutex<Vec<(B256, u64, TransactionType)>>>;

fn unix_micros(time: SystemTime) -> u64 {
    time.duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_micros() as u64)
        .unwrap_or(0)
}

/// Write every accepted transaction's hash, wall-clock submit time and method.
/// The Diesis observer joins it with the chain's blocks and receipts.
fn write_submit_log(
    path: &std::path::Path,
    entries: &[(B256, u64, TransactionType)],
) -> std::io::Result<()> {
    use std::io::Write;
    let mut out = std::io::BufWriter::new(std::fs::File::create(path)?);
    writeln!(out, "hash,submit_unix_us,method")?;
    for (hash, micros, method) in entries {
        writeln!(out, "{hash:?},{micros},{method:?}")?;
    }
    out.flush()
}

/// Send offset of transaction `index` in an evenly spaced schedule.
///
/// Every worker takes its transactions from one shared schedule, so the offered
/// load is one transaction per `1 / target_tps` regardless of the worker count.
/// Independent per-worker timers started together and sent one volley of
/// `worker_count` transactions per period.
fn dispatch_offset(index: u32, target_tps: f64) -> Duration {
    if index == 0 {
        return Duration::ZERO;
    }
    if !target_tps.is_finite() || target_tps <= 0.0 {
        return Duration::from_secs(u64::from(index));
    }
    Duration::try_from_secs_f64(f64::from(index) / target_tps).unwrap_or(Duration::MAX)
}

// Keep each sender's nonce order while exposing the whole sender set at the
// start of the timed run, even when only part of the headroom pool is consumed.
fn interleave_sender_batches<T>(batches: Vec<Vec<T>>) -> Vec<T> {
    let total = batches.iter().map(Vec::len).sum();
    let mut batches: Vec<_> = batches.into_iter().map(Vec::into_iter).collect();
    let mut interleaved = Vec::with_capacity(total);
    while interleaved.len() < total {
        for batch in &mut batches {
            if let Some(tx) = batch.next() {
                interleaved.push(tx);
            }
        }
    }
    interleaved
}

fn log_analysis_result(quiet: bool, analysis_ascii: Result<String>) {
    match analysis_ascii {
        Ok(ascii) => {
            if !quiet {
                println!("\n{}", ascii);
            }
        }
        Err(e) => {
            if !quiet {
                eprintln!("Warning: Analytics pipeline failed: {}", e);
            }
        }
    }
}

fn read_rpc_urls(config: &Config) -> Vec<url::Url> {
    if let Ok(raw) = std::env::var("BENCH_READ_RPC") {
        let parsed: Vec<url::Url> = raw
            .split(',')
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter_map(|s| url::Url::parse(s).ok())
            .collect();
        if !parsed.is_empty() {
            return parsed;
        }
    }
    if config.rpc_urls.is_empty() {
        vec![config.rpc.clone()]
    } else {
        config.rpc_urls.clone()
    }
}

async fn run_block_tracker_task(
    ws_url: url::Url,
    rpc_url: url::Url,
    rpc_urls: Vec<url::Url>,
    tracker: Arc<LatencyTracker>,
    finality_confirmations: u32,
    tracker_run_duration: Duration,
) {
    let block_tracker = BlockTracker::with_finality_urls(
        ws_url,
        rpc_url,
        rpc_urls,
        tracker,
        finality_confirmations,
    );
    let _ = block_tracker.run(tracker_run_duration).await;
}

/// One submitter per worker, each with its own connections.
///
/// A shared HTTP pool hands out its most recently used connection, so evenly
/// spaced sends would all travel over a few sockets and hit a node's
/// per-connection rate limit. Separate submitters act as separate clients.
/// Their first endpoints are staggered so the endpoints share the load.
fn worker_submitters(config: &Config, workers: usize) -> Result<Vec<Arc<Submitter>>> {
    let effective_batch = config.batch_size.max(config.rpc_batch_size).max(1);
    (0..workers)
        .map(|worker| {
            let mut urls = config.rpc_urls.clone();
            let first = worker % urls.len().max(1);
            urls.rotate_left(first);
            Submitter::with_retry_profile(
                urls,
                &config.ws,
                effective_batch,
                config.submission_method,
                &config.retry_profile,
            )
            .map(Arc::new)
        })
        .collect()
}

/// A stalled rolling partition can miss scheduled sends without ever making
/// a failing RPC call. Do not present the accepted prefix as a complete run.
fn with_rolling_deadline(
    validity: (bool, Option<String>),
    mix: Mix,
    deadline_aborted: u32,
) -> (bool, Option<String>) {
    if !matches!(mix, Mix::OrderBookBatch(_)) || deadline_aborted == 0 {
        return validity;
    }
    let missed = format!("{deadline_aborted} scheduled rolling transactions missed the deadline");
    let reason = match validity.1 {
        Some(reason) => format!("{reason}; {missed}"),
        None => missed,
    };
    (false, Some(reason))
}

/// Run sustained mode benchmark at target TPS for specified duration.
///
/// Returns `(SustainedResult, effective_gas_price_wei)`.
///
/// # Strategy
/// - Sign transactions ahead of submission. The rolling order book uses
///   a bounded background signer.
/// - Interleave senders on one shared schedule with absolute send deadlines.
/// - BlockTracker is kept alive through the post-run confirmation wait.
/// - Timeline task captures per-second metrics.
pub async fn run_sustained(config: &Config) -> Result<(SustainedResult, u128)> {
    let server_metrics_before = super::scrape_server_metrics_before(config).await;
    let health_monitor = super::start_health_monitor(config)?;
    let worker_count = (config.worker_count as usize).max(1);
    let submitters = worker_submitters(config, worker_count)?;
    let tracker = Arc::new(LatencyTracker::new());
    let metrics = Arc::new(MetricsExporter::new()?);

    // Open every worker's connections before the load starts.
    futures::future::try_join_all(submitters.iter().map(|s| s.warm_up(1))).await?;

    // Resolve sender keys — supports multiple comma-separated keys in BENCH_KEY
    let sender_keys = if config.sender_keys.is_empty() {
        crate::funding::resolve_sender_keys(config.sender_count)
    } else {
        config.sender_keys.clone()
    };
    let num_keys = sender_keys.len();

    let client = reqwest::Client::builder()
        .pool_max_idle_per_host(200)
        .build()
        .unwrap_or_default();

    // Fetch gas price from chain (2x safety margin)
    let gas_price = crate::funding::fetch_gas_price(&client, config.rpc.as_str()).await?;

    let duration = Duration::from_secs(config.duration_secs);
    let target_tps = config.target_tps as usize;

    // A rolling schedule signs bounded chunks. Never sign headroom beyond
    // the last scheduled send or truncate a larger pool to a u32 index.
    let total_txs = if matches!(config.mix, Mix::OrderBookBatch(_)) {
        target_tps
            .checked_mul(usize::try_from(config.duration_secs)?)
            .ok_or_else(|| anyhow::anyhow!("order book schedule size overflow"))?
    } else {
        presign_tx_count(target_tps, config.duration_secs, presign_headroom())
    };
    anyhow::ensure!(
        (1..=u32::MAX as usize).contains(&total_txs),
        "invalid sustained transaction count"
    );
    let submit_log_path = std::env::var_os("BENCH_SUBMIT_LOG").map(std::path::PathBuf::from);
    let record_submit_log = submit_log_path.is_some();

    if !config.quiet {
        println!(
            "Preparing {} txs across {} senders for {}s @ {} TPS (gas: {} gwei, rpc_batch: {})...",
            total_txs,
            num_keys,
            config.duration_secs,
            target_tps,
            gas_price / 1_000_000_000,
            config.rpc_batch_size
        );
    }

    // Partition senders disjointly across workers so every worker drains its
    // own uncontended queue and maintains strict monotonic per-sender nonces.
    let worker_pools = if config.mix != Mix::Default {
        let (pools, record) = super::judged::prepare_partitioned(
            config,
            &client,
            &sender_keys,
            gas_price,
            total_txs,
            worker_count,
        )
        .await?;
        let filename = if config.mix == Mix::Judged {
            "judged-mix.json"
        } else {
            "orderbook-mix.json"
        };
        let path = config.output.with_file_name(filename);
        std::fs::write(&path, serde_json::to_vec_pretty(&record)?)
            .map_err(|e| anyhow::anyhow!("Failed to write {}: {}", path.display(), e))?;
        pools
    } else {
        let recipient = Address::with_last_byte(0x42);
        let mut sender_batches = Vec::new();
        let evm_contracts = if config.test_mode == TestMode::Evm {
            Some(super::evm_contracts(config)?)
        } else {
            None
        };

        for (i, key) in sender_keys.iter().enumerate() {
            let count = signer_transaction_count(total_txs, num_keys, i);
            if count == 0 {
                continue;
            }

            let signer = PrivateKeySigner::from_str(key)
                .map_err(|e| anyhow::anyhow!("Failed to parse sender key {}: {}", i, e))?;
            let account = signer.address();

            let nonce_payload = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "eth_getTransactionCount",
                "params": [format!("{:?}", account), "pending"],
                "id": 1
            });
            let resp = client
                .post(config.rpc.as_str())
                .json(&nonce_payload)
                .send()
                .await?;
            let result: serde_json::Value = resp.json().await?;
            let nonce_hex = result
                .get("result")
                .and_then(|r| r.as_str())
                .ok_or_else(|| anyhow::anyhow!("Failed to get nonce for sender {}", i))?;
            let nonce = u64::from_str_radix(nonce_hex.trim_start_matches("0x"), 16)?;

            let signed = if let Some(ref contracts) = evm_contracts {
                let mut generator = EvmMixGenerator::new(
                    contracts.clone(),
                    super::evm_mix_config(contracts),
                    vec![account],
                    config.chain_id,
                )
                .map_err(|e| anyhow::anyhow!("Failed to create EVM generator: {}", e))?;
                let descs = generator.generate_batch(count);
                EvmMixGenerator::sign_batch(&descs, &signer, nonce, gas_price, config.chain_id)
                    .map_err(|e| {
                        anyhow::anyhow!("EVM pre-signing failed for sender {}: {}", i, e)
                    })?
            } else {
                let tx_data: Vec<(Address, U256)> =
                    (0..count).map(|_| (recipient, U256::from(1u32))).collect();
                let batch_signer =
                    BatchSigner::new_with_gas_price(signer, nonce, gas_price, config.chain_id);
                batch_signer
                    .sign_batch_parallel(tx_data)
                    .map_err(|e| anyhow::anyhow!("Pre-signing failed for sender {}: {}", i, e))?
            };
            sender_batches.push(signed);
        }

        let interleaved = interleave_sender_batches(sender_batches);
        super::judged::partition_presigned_by_sender(interleaved, worker_count)
    };

    if !config.quiet {
        println!(
            "Signed transactions ready across {} worker partition(s). Starting benchmark...",
            worker_pools.len()
        );
    }

    let timeline = Arc::new(Mutex::new(Vec::<WindowEntry>::new()));
    let attempted_count = Arc::new(AtomicU32::new(0));
    let sent_count = Arc::new(AtomicU32::new(0));
    let error_count = Arc::new(AtomicU32::new(0));

    // Spawn block tracker. Kept alive through the post-run confirmation wait —
    // do NOT abort it until after the wait loop.
    let read_urls = read_rpc_urls(config);
    let read_url_strings: Vec<String> = read_urls.iter().map(|u| u.as_str().to_string()).collect();
    let max_wait = super::confirmation_wait_duration(30);
    let mut last_scanned_block =
        super::burst::rpc_latest_block_number(&client, read_url_strings[0].as_str())
            .await
            .unwrap_or(0);
    let scan_floor_block = last_scanned_block.saturating_add(1);
    let tracker_run_duration = max_wait + Duration::from_secs(config.duration_secs);
    let tracker_clone = tracker.clone();
    let ws_url = config.ws.clone();
    let rpc_url = read_urls[0].clone();
    let finality_confirmations = config.finality_confirmations;
    let tracker_handle = tokio::spawn(run_block_tracker_task(
        ws_url,
        rpc_url,
        read_urls.clone(),
        tracker_clone,
        finality_confirmations,
        tracker_run_duration,
    ));

    // Spawn one lock-free worker task per disjoint signed pool partition.
    let rolling_taker_gate = RollingTakerGate::for_mix(config.mix, &client, &read_url_strings);
    let rpc_batch_size = (config.rpc_batch_size as usize).max(1);
    let start = Instant::now();
    let mut handles = Vec::with_capacity(worker_pools.len());
    for (pool, dispatcher) in worker_pools.into_iter().zip(submitters) {
        let tracker = tracker.clone();
        let attempted_count = attempted_count.clone();
        let sent_count = sent_count.clone();
        let error_count = error_count.clone();
        let metrics = metrics.clone();
        let rolling_taker_gate = rolling_taker_gate.clone();

        let handle = tokio::spawn(async move {
            run_partitioned_worker(
                dispatcher,
                tracker,
                attempted_count,
                sent_count,
                error_count,
                metrics,
                duration,
                target_tps as f64,
                start,
                pool,
                rpc_batch_size,
                record_submit_log,
                rolling_taker_gate,
            )
            .await
        });
        handles.push(handle);
    }

    // Timeline update task
    let tracker_clone = tracker.clone();
    let timeline_for_task = timeline.clone();
    let timeline_start = Instant::now();
    let metrics_clone = metrics.clone();
    let timeline_handle = tokio::spawn(async move {
        update_timeline(
            timeline_start,
            duration,
            timeline_for_task,
            tracker_clone,
            metrics_clone,
        )
        .await;
    });

    // Wait for all workers to complete and merge per-worker logs/errors lock-free.
    let workers = futures::future::join_all(handles).await;
    timeline_handle.abort();
    let mut merged_submit_log: Vec<(B256, u64, TransactionType)> = Vec::new();
    let mut merged_errors: Vec<SubmissionErrorSummary> = Vec::new();
    let mut pool_full_errors = 0u32;
    let mut ambiguous_errors = 0u32;
    let mut deadline_aborted = 0u32;
    for completion in workers {
        match completion.map_err(anyhow::Error::from).and_then(|r| r) {
            Ok(output) => {
                merged_submit_log.extend(output.submit_log);
                merged_errors.extend(output.errors);
                pool_full_errors = pool_full_errors.saturating_add(output.pool_full_errors);
                ambiguous_errors = ambiguous_errors.saturating_add(output.ambiguous_errors);
                deadline_aborted = deadline_aborted.saturating_add(output.deadline_aborted);
            }
            Err(error) => {
                tracker_handle.abort();
                return Err(error);
            }
        }
    }
    let load_duration = start.elapsed();
    if let Some(path) = &submit_log_path {
        write_submit_log(path, &merged_submit_log)
            .map_err(|e| anyhow::anyhow!("Failed to write submit log {}: {}", path.display(), e))?;
    }

    // Wait for remaining confirmations. Poll eth_getTransactionReceipt directly
    // (same approach as burst mode) for reliable confirmation tracking. The
    // BlockTracker (WS newHeads) is kept alive as a backup but receipt polling
    // catches txs that the WS subscription misses.
    let confirm_start = Instant::now();
    let confirm_deadline = confirm_start + max_wait;
    while confirm_start.elapsed() < max_wait && tracker.pending_count() > 0 {
        metrics.set_pending_transactions(tracker.pending_count() as i64);
        super::burst::poll_new_block_inclusions_across(
            &client,
            &read_url_strings,
            &tracker,
            &mut last_scanned_block,
            scan_floor_block,
            config.finality_confirmations,
            confirm_deadline,
        )
        .await;
        if super::burst::should_poll_receipts(tracker.pending_count()) {
            super::burst::poll_pending_receipts_across(
                &client,
                &read_url_strings,
                &tracker,
                config.finality_confirmations,
                config.receipt_concurrency,
            )
            .await;
        }
        let pending_sleep_ms = u64::from(tracker.pending_count() > 0) * 25;
        tokio::time::sleep(Duration::from_millis(pending_sleep_ms)).await;
    }
    super::burst::poll_new_block_inclusions_across(
        &client,
        &read_url_strings,
        &tracker,
        &mut last_scanned_block,
        scan_floor_block,
        config.finality_confirmations,
        Instant::now() + super::burst::FINAL_INCLUSION_SCAN_GRACE,
    )
    .await;

    // Now abort the block tracker
    tracker_handle.abort();

    let total_duration = start.elapsed();
    let attempted = attempted_count.load(Ordering::Acquire);
    let sent = sent_count.load(Ordering::Acquire);
    let confirmed = tracker.confirmed_count();
    let pending = tracker.pending_count();
    let errors = error_count.load(Ordering::Acquire);
    let stats = tracker.statistics();
    let submission_errors = merge_submission_error_summaries(merged_errors);
    let outcomes = tracker.outcome_counts();
    let validity = crate::types::with_revert_reason(
        benchmark_validity(attempted, sent, errors, confirmed, pending),
        outcomes,
    );

    let (valid, invalid_reason) = with_rolling_deadline(validity, config.mix, deadline_aborted);
    let actual_tps = actual_tps(confirmed, total_duration);

    metrics.set_pending_transactions(pending as i64);
    metrics.set_current_tps(actual_tps as f64);
    metrics.inc_transactions_confirmed(confirmed as u64);

    let timeline_vec = timeline.lock().await.clone();

    let result = SustainedResult {
        attempted,
        sent,
        accepted: sent,
        confirmed,
        pending,
        errors,
        pool_full_errors,
        ambiguous_errors,
        deadline_aborted,
        outcomes,
        valid,
        invalid_reason,
        submission_errors,
        load_duration_ms: load_duration.as_millis() as u64,
        confirm_wait_ms: confirm_start.elapsed().as_millis() as u64,
        duration_ms: total_duration.as_millis() as u64,
        actual_tps,
        latency: stats,
        timeline: timeline_vec,
        server_metrics: super::scrape_server_metrics_after(config, server_metrics_before.as_ref())
            .await,
        per_method: if config.test_mode == TestMode::Evm {
            Some(tracker.per_method_statistics())
        } else {
            None
        },
        validator_health: super::validator_health_snapshot(health_monitor.as_ref()),
    };

    // Run analytics pipeline on benchmark results
    let burst_equiv = result.to_burst_result();
    let analysis_ascii = crate::analytics::run_analysis(
        "sustained-benchmark",
        "sustained",
        &burst_equiv,
        None,
        None,
    )
    .await
    .map(|analytics_report| analytics_report.reports.ascii);
    log_analysis_result(config.quiet, analysis_ascii);

    Ok((result, gas_price))
}

struct WorkerOutput {
    submit_log: Vec<(B256, u64, TransactionType)>,
    errors: Vec<SubmissionErrorSummary>,
    pool_full_errors: u32,
    ambiguous_errors: u32,
    deadline_aborted: u32,
}

mod receipts;
use receipts::{RollingTakerGate, poll_pending_taker_receipts};

#[derive(Default)]
struct WorkerAccounting {
    submit_log: Vec<(B256, u64, TransactionType)>,
    errors: Vec<SubmissionErrorSummary>,
    pool_full_errors: u32,
    ambiguous_errors: u32,
    deadline_aborted: u32,
    blocked_senders: HashSet<Address>,
    /// Set once any `SpotBatchTake` in this rolling partition fails RPC, is rejected, becomes
    /// ambiguous, is skipped due to a blocked taker sender, mines reverted (`status != 0x1`),
    /// mines with rejected/invalid taker outcomes, or maker replenishment hits a taker-less stall.
    taker_halted: bool,
    taker_halt_reason: Option<String>,
    /// RPC-accepted `SpotBatchTake` transactions awaiting on-chain receipt confirmation.
    pending_takers: VecDeque<SignedTxWithMetadata>,
    /// Accepted `SpotBatch` txs not yet paired with an accepted `SpotBatchTake` in this partition.
    unpaired_since_taker: usize,
}

const MAX_UNPAIRED_SPOT_BATCHES: usize = crate::generators::orderbook::MAX_ACTIVE_SKEW_CYCLES
    * crate::generators::orderbook::MAX_SPOT_BATCHES_PER_CYCLE;
const TAKER_RECEIPT_POLL_INTERVAL: Duration = Duration::from_millis(10);

fn is_spot_method(method: TransactionType) -> bool {
    matches!(
        method,
        TransactionType::SpotPlace
            | TransactionType::SpotCancel
            | TransactionType::SpotTake
            | TransactionType::SpotBatch
            | TransactionType::SpotBatchTake
    )
}

fn is_spot_batch_method(method: TransactionType) -> bool {
    matches!(
        method,
        TransactionType::SpotBatch | TransactionType::SpotBatchTake
    )
}

enum PreparedBatch {
    Dispatch(Vec<SignedTxWithMetadata>),
    Skip,
    DeadlineExpired,
}

/// Filter and (for rolling workloads) receipt-gate a worker batch before dispatch to preserve
/// per-sender nonce integrity and on-chain-confirmed active-order bounds.
#[allow(clippy::too_many_arguments)]
async fn prepare_partition_batch(
    in_window: Vec<SignedTxWithMetadata>,
    rpc_batch_size: usize,
    rolling_taker_gate: Option<&RollingTakerGate>,
    std_deadline: Instant,
    next_url_idx: &mut usize,
    acct: &mut WorkerAccounting,
    attempted_count: &AtomicU32,
    error_count: &AtomicU32,
    metrics: &MetricsExporter,
) -> PreparedBatch {
    let mut candidates = Vec::with_capacity(in_window.len());
    let mut skipped_blocked = 0u32;
    for tx in in_window {
        if acct.blocked_senders.contains(&tx.sender) {
            skipped_blocked += 1;
            if rolling_taker_gate.is_some() && tx.method == TransactionType::SpotBatchTake {
                acct.taker_halted = true;
                acct.taker_halt_reason.get_or_insert_with(|| {
                    "partition makers halted after taker failure or ambiguity".to_string()
                });
            }
        } else {
            candidates.push(tx);
        }
    }

    let record_blocked = |skipped: u32, acct: &mut WorkerAccounting| {
        if skipped > 0 {
            attempted_count.fetch_add(skipped, Ordering::Relaxed);
            error_count.fetch_add(skipped, Ordering::Relaxed);
            metrics.inc_transactions_failed(skipped as u64);
            acct.errors.push(SubmissionErrorSummary::new(
                "sender halted after rejected or ambiguous nonce",
                skipped,
            ));
        }
    };

    let Some(gate) = rolling_taker_gate else {
        // Non-rolling / seeded workloads: preserve sender nonce integrity only, never apply
        // rolling active-order skew gating.
        record_blocked(skipped_blocked, acct);
        return if candidates.is_empty() {
            PreparedBatch::Skip
        } else {
            PreparedBatch::Dispatch(candidates)
        };
    };

    let cand_makers = candidates
        .iter()
        .filter(|tx| tx.method == TransactionType::SpotBatch)
        .count();
    let cand_takers = candidates
        .iter()
        .filter(|tx| tx.method == TransactionType::SpotBatchTake)
        .count();
    let max_cycles = crate::generators::orderbook::active_skew_cycles_cap(rpc_batch_size);
    let periodic_poll_threshold = (crate::generators::orderbook::MAX_ACTIVE_SKEW_CYCLES / 2).max(1);

    let needs_credit = |acct: &WorkerAccounting| -> bool {
        if cand_makers == 0 {
            return false;
        }
        if cand_takers == 0 && acct.pending_takers.is_empty() {
            return acct.unpaired_since_taker.saturating_add(cand_makers)
                > MAX_UNPAIRED_SPOT_BATCHES;
        }
        let new_pending = acct.pending_takers.len().saturating_add(cand_takers);
        let new_unpaired = if cand_takers == 0 {
            acct.unpaired_since_taker.saturating_add(cand_makers)
        } else {
            candidates
                .iter()
                .rev()
                .take_while(|tx| tx.method != TransactionType::SpotBatchTake)
                .filter(|tx| tx.method == TransactionType::SpotBatch)
                .count()
        };
        let projected_cycles = new_pending.saturating_add(
            new_unpaired.div_ceil(crate::generators::orderbook::MAX_SPOT_BATCHES_PER_CYCLE),
        );
        projected_cycles > max_cycles
    };

    // Poll pending taker receipts periodically (every MAX_ACTIVE_SKEW_CYCLES / 2 takers) or
    // whenever this batch needs on-chain taker confirmation credit.
    if !acct.taker_halted
        && !acct.pending_takers.is_empty()
        && (acct.pending_takers.len() >= periodic_poll_threshold || needs_credit(acct))
        && poll_pending_taker_receipts(gate, acct, std_deadline, next_url_idx).await
    {
        record_blocked(skipped_blocked, acct);
        acct.deadline_aborted = acct
            .deadline_aborted
            .saturating_add(candidates.len() as u32);
        return PreparedBatch::DeadlineExpired;
    }

    // While pending takers have not yet confirmed on-chain and this batch would exceed the
    // validated active-order skew cap, wait and re-poll until credit frees up, a receipt fails,
    // or the measurement deadline expires.
    while !acct.taker_halted && needs_credit(acct) && !acct.pending_takers.is_empty() {
        let now = Instant::now();
        if now >= std_deadline {
            record_blocked(skipped_blocked, acct);
            acct.deadline_aborted = acct
                .deadline_aborted
                .saturating_add(candidates.len() as u32);
            return PreparedBatch::DeadlineExpired;
        }
        let wake = (now + TAKER_RECEIPT_POLL_INTERVAL).min(std_deadline);
        tokio::time::sleep_until(wake.into()).await;
        if poll_pending_taker_receipts(gate, acct, std_deadline, next_url_idx).await {
            record_blocked(skipped_blocked, acct);
            acct.deadline_aborted = acct
                .deadline_aborted
                .saturating_add(candidates.len() as u32);
            return PreparedBatch::DeadlineExpired;
        }
    }

    let mut batch_txs = Vec::with_capacity(candidates.len());
    let mut skipped_taker_halted = 0u32;
    let mut skipped_taker_stall = 0u32;

    if acct.taker_halted {
        for tx in candidates {
            if is_spot_batch_method(tx.method) {
                skipped_taker_halted += 1;
            } else {
                batch_txs.push(tx);
            }
        }
    } else if needs_credit(acct) {
        // Pending taker queue is empty yet makers exceed the skew cap (taker-less stall).
        let taker_credit =
            cand_takers.saturating_mul(crate::generators::orderbook::MAX_SPOT_BATCHES_PER_CYCLE);
        let mut maker_budget = MAX_UNPAIRED_SPOT_BATCHES
            .saturating_add(taker_credit)
            .saturating_sub(acct.unpaired_since_taker);
        for tx in candidates {
            if tx.method == TransactionType::SpotBatch {
                if maker_budget > 0 {
                    maker_budget -= 1;
                    batch_txs.push(tx);
                } else {
                    skipped_taker_stall += 1;
                }
            } else {
                batch_txs.push(tx);
            }
        }
        acct.taker_halted = true;
        acct.taker_halt_reason
            .get_or_insert_with(|| "partition makers halted after taker stall".to_string());
    } else {
        batch_txs = candidates;
    }

    record_blocked(skipped_blocked, acct);
    if skipped_taker_halted > 0 {
        attempted_count.fetch_add(skipped_taker_halted, Ordering::Relaxed);
        error_count.fetch_add(skipped_taker_halted, Ordering::Relaxed);
        metrics.inc_transactions_failed(skipped_taker_halted as u64);
        let reason = acct
            .taker_halt_reason
            .as_deref()
            .unwrap_or("partition makers halted after taker failure or ambiguity");
        acct.errors
            .push(SubmissionErrorSummary::new(reason, skipped_taker_halted));
    }
    if skipped_taker_stall > 0 {
        attempted_count.fetch_add(skipped_taker_stall, Ordering::Relaxed);
        error_count.fetch_add(skipped_taker_stall, Ordering::Relaxed);
        metrics.inc_transactions_failed(skipped_taker_stall as u64);
        acct.errors.push(SubmissionErrorSummary::new(
            "partition makers halted after taker stall",
            skipped_taker_stall,
        ));
    }

    if batch_txs.is_empty() {
        PreparedBatch::Skip
    } else {
        PreparedBatch::Dispatch(batch_txs)
    }
}

/// Record outcomes from one single-tx or batched RPC dispatch.
///
/// Returns `Ok(true)` if the measurement deadline expired and the worker must stop.
#[allow(clippy::too_many_arguments)]
fn record_partitioned_outcome(
    batch_txs: &[(Address, TransactionType)],
    submit_time: Instant,
    submit_wall: SystemTime,
    outcome: Result<crate::submission::rpc::SubmissionResult>,
    tracker: &LatencyTracker,
    attempted_count: &AtomicU32,
    sent_count: &AtomicU32,
    error_count: &AtomicU32,
    metrics: &MetricsExporter,
    record_submit_log: bool,
    enforce_rolling_taker_gate: bool,
    acct: &mut WorkerAccounting,
) -> Result<bool> {
    let batch_len = batch_txs.len() as u32;
    let expected_takers = batch_txs
        .iter()
        .filter(|(_, method)| *method == TransactionType::SpotBatchTake)
        .count();
    match outcome {
        Ok(result) => {
            let attempted_in_batch = batch_len.saturating_sub(
                result
                    .deadline_aborted
                    .saturating_sub(result.ambiguous_errors),
            );
            attempted_count.fetch_add(attempted_in_batch, Ordering::Relaxed);
            let accepted = result.accepted_txs.len() as u32;
            let actual_submit_time = result.dispatched_at.unwrap_or(submit_time);
            let actual_submit_wall = result.dispatched_wall.unwrap_or(submit_wall);
            if accepted > 0 {
                if result
                    .accepted_txs
                    .iter()
                    .any(|tx| is_spot_method(tx.method))
                {
                    anyhow::ensure!(
                        result.hashes.len() == result.accepted_txs.len()
                            && result.accepted_txs.iter().zip(&result.hashes).all(
                                |(tx, reply_hash)| {
                                    !is_spot_method(tx.method)
                                        || reply_hash.parse::<B256>().ok() == Some(tx.hash)
                                }
                            ),
                        "RPC returned the wrong hash for a spot order transaction"
                    );
                }
                for tx in &result.accepted_txs {
                    tracker.record_submit_at(
                        tx.hash,
                        tx.nonce,
                        tx.sender,
                        tx.gas_limit,
                        tx.method,
                        actual_submit_time,
                    );
                }
                if record_submit_log {
                    let micros = unix_micros(actual_submit_wall);
                    acct.submit_log.extend(
                        result
                            .accepted_txs
                            .iter()
                            .map(|tx| (tx.hash, micros, tx.method)),
                    );
                }
                metrics.inc_transactions_submitted(accepted as u64);
                sent_count.fetch_add(accepted, Ordering::Relaxed);
            }
            if enforce_rolling_taker_gate {
                let mut accepted_takers = 0usize;
                for tx in result.accepted_txs {
                    match tx.method {
                        TransactionType::SpotBatch => acct.unpaired_since_taker += 1,
                        TransactionType::SpotBatchTake => {
                            accepted_takers += 1;
                            acct.unpaired_since_taker = 0;
                            acct.pending_takers.push_back(tx);
                        }
                        _ => {}
                    }
                }
                if accepted_takers != expected_takers {
                    acct.taker_halted = true;
                    acct.taker_halt_reason.get_or_insert_with(|| {
                        "partition makers halted after taker failure or ambiguity".to_string()
                    });
                }
            }
            if !result.pool_full_txs.is_empty() {
                acct.pool_full_errors = acct
                    .pool_full_errors
                    .saturating_add(result.pool_full_txs.len() as u32);
            }
            if result.ambiguous_errors > 0 {
                acct.ambiguous_errors = acct
                    .ambiguous_errors
                    .saturating_add(result.ambiguous_errors);
            }
            if result.deadline_aborted > 0 {
                acct.deadline_aborted = acct
                    .deadline_aborted
                    .saturating_add(result.deadline_aborted);
            }
            if !result.failed_senders.is_empty() {
                acct.blocked_senders.extend(result.failed_senders);
            }
            if result.errors > 0 {
                metrics.inc_transactions_failed(result.errors as u64);
                error_count.fetch_add(result.errors, Ordering::Relaxed);
                acct.errors.extend(result.error_summaries);
            }
            Ok(result.deadline_aborted > 0)
        }
        Err(e) => match e.downcast_ref::<SubmitError>() {
            Some(SubmitError::DeadlineExceeded {
                in_flight: false,
                count,
            }) => {
                // Aborted before transmitting over the wire: never counted as accepted or sent.
                acct.deadline_aborted = acct.deadline_aborted.saturating_add(*count);
                Ok(true)
            }
            Some(SubmitError::DeadlineExceeded {
                in_flight: true,
                count,
            }) => {
                attempted_count.fetch_add(*count, Ordering::Relaxed);
                metrics.inc_transactions_failed(*count as u64);
                error_count.fetch_add(*count, Ordering::Relaxed);
                acct.ambiguous_errors = acct.ambiguous_errors.saturating_add(*count);
                acct.deadline_aborted = acct.deadline_aborted.saturating_add(*count);
                acct.blocked_senders
                    .extend(batch_txs.iter().map(|(sender, _)| *sender));
                if enforce_rolling_taker_gate && expected_takers > 0 {
                    acct.taker_halted = true;
                    acct.taker_halt_reason.get_or_insert_with(|| {
                        "partition makers halted after taker failure or ambiguity".to_string()
                    });
                }
                acct.errors
                    .push(SubmissionErrorSummary::new(e.to_string(), *count));
                Ok(true)
            }
            Some(SubmitError::AmbiguousTransport { count, .. }) => {
                attempted_count.fetch_add(*count, Ordering::Relaxed);
                metrics.inc_transactions_failed(*count as u64);
                error_count.fetch_add(*count, Ordering::Relaxed);
                acct.ambiguous_errors = acct.ambiguous_errors.saturating_add(*count);
                acct.blocked_senders
                    .extend(batch_txs.iter().map(|(sender, _)| *sender));
                if enforce_rolling_taker_gate && expected_takers > 0 {
                    acct.taker_halted = true;
                    acct.taker_halt_reason.get_or_insert_with(|| {
                        "partition makers halted after taker failure or ambiguity".to_string()
                    });
                }
                acct.errors
                    .push(SubmissionErrorSummary::new(e.to_string(), *count));
                Ok(false)
            }
            _ => {
                attempted_count.fetch_add(batch_len, Ordering::Relaxed);
                metrics.inc_transactions_failed(batch_len as u64);
                error_count.fetch_add(batch_len, Ordering::Relaxed);
                acct.blocked_senders
                    .extend(batch_txs.iter().map(|(sender, _)| *sender));
                if enforce_rolling_taker_gate && expected_takers > 0 {
                    acct.taker_halted = true;
                    acct.taker_halt_reason.get_or_insert_with(|| {
                        "partition makers halted after taker failure or ambiguity".to_string()
                    });
                }
                acct.errors
                    .push(SubmissionErrorSummary::new(e.to_string(), batch_len));
                Ok(false)
            }
        },
    }
}

#[allow(clippy::too_many_arguments, dead_code)]
fn record_submission_outcome(
    batch_len: u32,
    submit_time: Instant,
    submit_wall: SystemTime,
    outcome: Result<crate::submission::rpc::SubmissionResult>,
    tracker: &LatencyTracker,
    sent_count: &AtomicU32,
    error_count: &AtomicU32,
    metrics: &MetricsExporter,
    record_submit_log: bool,
    local_submit_log: &mut Vec<(B256, u64, TransactionType)>,
    local_errors: &mut Vec<SubmissionErrorSummary>,
) -> Result<()> {
    match outcome {
        Ok(result) => {
            let accepted = result.accepted_txs.len() as u32;
            let actual_submit_time = result.dispatched_at.unwrap_or(submit_time);
            let actual_submit_wall = result.dispatched_wall.unwrap_or(submit_wall);
            if accepted > 0 {
                if result
                    .accepted_txs
                    .iter()
                    .any(|tx| is_spot_method(tx.method))
                {
                    anyhow::ensure!(
                        result.hashes.len() == result.accepted_txs.len()
                            && result.accepted_txs.iter().zip(&result.hashes).all(
                                |(tx, reply_hash)| {
                                    !is_spot_method(tx.method)
                                        || reply_hash.parse::<B256>().ok() == Some(tx.hash)
                                }
                            ),
                        "RPC returned the wrong hash for a spot order transaction"
                    );
                }
                for tx in &result.accepted_txs {
                    tracker.record_submit_at(
                        tx.hash,
                        tx.nonce,
                        tx.sender,
                        tx.gas_limit,
                        tx.method,
                        actual_submit_time,
                    );
                }
                if record_submit_log {
                    let micros = unix_micros(actual_submit_wall);
                    local_submit_log.extend(
                        result
                            .accepted_txs
                            .iter()
                            .map(|tx| (tx.hash, micros, tx.method)),
                    );
                }
                metrics.inc_transactions_submitted(accepted as u64);
                sent_count.fetch_add(accepted, Ordering::Relaxed);
            }
            if result.errors > 0 {
                metrics.inc_transactions_failed(result.errors as u64);
                error_count.fetch_add(result.errors, Ordering::Relaxed);
                local_errors.extend(result.error_summaries);
            }
        }
        Err(e) => {
            metrics.inc_transactions_failed(batch_len as u64);
            error_count.fetch_add(batch_len, Ordering::Relaxed);
            local_errors.push(SubmissionErrorSummary::new(e.to_string(), batch_len));
        }
    }
    Ok(())
}

/// Lock-free worker draining an owned disjoint [`SignedPool`] partition with optional
/// JSON-RPC batching (`rpc_batch_size > 1`), deadline-bounded RPC dispatch/retries,
/// per-sender nonce integrity on rejections, and local log/error buffering.
#[allow(clippy::too_many_arguments)]
async fn run_partitioned_worker(
    dispatcher: Arc<Submitter>,
    tracker: Arc<LatencyTracker>,
    attempted_count: Arc<AtomicU32>,
    sent_count: Arc<AtomicU32>,
    error_count: Arc<AtomicU32>,
    metrics: Arc<MetricsExporter>,
    duration: Duration,
    target_tps: f64,
    start: Instant,
    mut pool: SignedPool,
    rpc_batch_size: usize,
    record_submit_log: bool,
    rolling_taker_gate: Option<RollingTakerGate>,
) -> Result<WorkerOutput> {
    let mut acct = WorkerAccounting::default();
    let batch_size = rpc_batch_size.max(1);
    let enforce_rolling_taker_gate = rolling_taker_gate.is_some();
    let mut next_receipt_url_idx = 0usize;

    let std_deadline = start + duration;
    let run_deadline = tokio::time::Instant::from_std(std_deadline);

    if batch_size == 1 {
        loop {
            let next = match tokio::time::timeout_at(run_deadline, pool.next()).await {
                Ok(res) => res?,
                Err(_) => break,
            };
            let Some((idx, signed_tx)) = next else {
                break;
            };
            let offset = dispatch_offset(idx, target_tps);
            if offset >= duration {
                break;
            }
            if Instant::now() >= std_deadline {
                acct.deadline_aborted = acct.deadline_aborted.saturating_add(1);
                break;
            }
            let signed_tx = match prepare_partition_batch(
                vec![signed_tx],
                batch_size,
                rolling_taker_gate.as_ref(),
                std_deadline,
                &mut next_receipt_url_idx,
                &mut acct,
                &attempted_count,
                &error_count,
                &metrics,
            )
            .await
            {
                PreparedBatch::Dispatch(mut v) => match v.pop() {
                    Some(tx) => tx,
                    None => continue,
                },
                PreparedBatch::Skip => continue,
                PreparedBatch::DeadlineExpired => break,
            };

            // Read outstanding receipts during the gap between scheduled sends.
            // Only dispatch at or after the original slot and within the same deadline.
            let scheduled = start + offset;
            if scheduled > Instant::now() {
                tokio::time::sleep_until(scheduled.into()).await;
            }
            if Instant::now() >= std_deadline {
                acct.deadline_aborted = acct.deadline_aborted.saturating_add(1);
                break;
            }
            let tx_info = [(signed_tx.sender, signed_tx.method)];
            let submit_time = Instant::now();
            let submit_wall = SystemTime::now();
            let outcome = dispatcher
                .submit_single_with_deadline(signed_tx, Some(std_deadline))
                .await;
            let expired = record_partitioned_outcome(
                &tx_info,
                submit_time,
                submit_wall,
                outcome,
                &tracker,
                &attempted_count,
                &sent_count,
                &error_count,
                &metrics,
                record_submit_log,
                enforce_rolling_taker_gate,
                &mut acct,
            )?;
            if expired {
                break;
            }
        }
    } else {
        loop {
            // A timeout can interrupt next_batch after it consumed only part
            // of the batch. Snapshot the in-window count before that await.
            let before = if enforce_rolling_taker_gate {
                pool.remaining_in_window(duration, target_tps, dispatch_offset)
            } else {
                0
            };
            let items =
                match tokio::time::timeout_at(run_deadline, pool.next_batch(batch_size)).await {
                    Ok(res) => res?,
                    Err(_) => {
                        let after = pool.remaining_in_window(duration, target_tps, dispatch_offset);
                        acct.deadline_aborted = acct
                            .deadline_aborted
                            .saturating_add(before.saturating_sub(after));
                        break;
                    }
                };
            if items.is_empty() {
                break;
            }
            let first_offset = dispatch_offset(items[0].0, target_tps);
            if first_offset >= duration {
                break;
            }
            let in_window: Vec<_> = items
                .into_iter()
                .filter(|(idx, _)| dispatch_offset(*idx, target_tps) < duration)
                .map(|(_, tx)| tx)
                .collect();
            if in_window.is_empty() {
                break;
            }
            if Instant::now() >= std_deadline {
                acct.deadline_aborted =
                    acct.deadline_aborted.saturating_add(in_window.len() as u32);
                break;
            }

            // Preserve sender nonce integrity and (in rolling mode) on-chain taker-confirmed
            // active-order bounds.
            let batch_txs = match prepare_partition_batch(
                in_window,
                batch_size,
                rolling_taker_gate.as_ref(),
                std_deadline,
                &mut next_receipt_url_idx,
                &mut acct,
                &attempted_count,
                &error_count,
                &metrics,
            )
            .await
            {
                PreparedBatch::Dispatch(txs) => txs,
                PreparedBatch::Skip => continue,
                PreparedBatch::DeadlineExpired => break,
            };

            // Read outstanding receipts during the gap between scheduled sends.
            // Only dispatch at or after the original slot and within the same deadline.
            let scheduled = start + first_offset;
            if scheduled > Instant::now() {
                tokio::time::sleep_until(scheduled.into()).await;
            }
            if Instant::now() >= std_deadline {
                acct.deadline_aborted =
                    acct.deadline_aborted.saturating_add(batch_txs.len() as u32);
                break;
            }
            let batch_info: Vec<(Address, TransactionType)> =
                batch_txs.iter().map(|tx| (tx.sender, tx.method)).collect();
            let submit_time = Instant::now();
            let submit_wall = SystemTime::now();
            let outcome = dispatcher
                .submit_batch_with_deadline(batch_txs, Some(std_deadline))
                .await;
            let expired = record_partitioned_outcome(
                &batch_info,
                submit_time,
                submit_wall,
                outcome,
                &tracker,
                &attempted_count,
                &sent_count,
                &error_count,
                &metrics,
                record_submit_log,
                enforce_rolling_taker_gate,
                &mut acct,
            )?;
            if expired {
                break;
            }
        }
    }

    // Account for any scheduled in-window transactions left unsent in the pool at deadline.
    let unsent_in_window = pool.remaining_in_window(duration, target_tps, dispatch_offset);
    if unsent_in_window > 0 {
        acct.deadline_aborted = acct.deadline_aborted.saturating_add(unsent_in_window);
    }

    Ok(WorkerOutput {
        submit_log: acct.submit_log,
        errors: acct.errors,
        pool_full_errors: acct.pool_full_errors,
        ambiguous_errors: acct.ambiguous_errors,
        deadline_aborted: acct.deadline_aborted,
    })
}

/// Worker: claims the next pre-signed tx from a shared pool and submits it at its scheduled time.
///
/// Retained for shared-schedule tests; buffers logs and errors locally and flushes once on exit.
#[allow(clippy::too_many_arguments, dead_code)]
async fn run_worker(
    dispatcher: Arc<Submitter>,
    tracker: Arc<LatencyTracker>,
    attempted_count: Arc<AtomicU32>,
    sent_count: Arc<AtomicU32>,
    error_count: Arc<AtomicU32>,
    submission_errors: Arc<Mutex<Vec<SubmissionErrorSummary>>>,
    metrics: Arc<MetricsExporter>,
    duration: Duration,
    target_tps: f64,
    start: Instant,
    pre_signed: Arc<Mutex<SignedPool>>,
    submit_log: Option<SubmitLog>,
) -> Result<()> {
    let record_submit_log = submit_log.is_some();
    let mut local_submit_log = Vec::new();
    let mut local_errors = Vec::new();
    let mut result = Ok(());

    loop {
        let next = pre_signed.lock().await.next().await?;
        let Some((idx, signed_tx)) = next else {
            break;
        };
        let offset = dispatch_offset(idx, target_tps);
        if offset >= duration {
            break;
        }
        let deadline = start + offset;
        if deadline > Instant::now() {
            tokio::time::sleep_until(deadline.into()).await;
        }
        if start.elapsed() >= duration {
            break;
        }

        attempted_count.fetch_add(1, Ordering::Relaxed);
        let submit_time = Instant::now();
        let submit_wall = SystemTime::now();
        let outcome = dispatcher.submit_single(signed_tx).await;
        if let Err(err) = record_submission_outcome(
            1,
            submit_time,
            submit_wall,
            outcome,
            &tracker,
            &sent_count,
            &error_count,
            &metrics,
            record_submit_log,
            &mut local_submit_log,
            &mut local_errors,
        ) {
            result = Err(err);
            break;
        }
    }

    if let Some(log) = submit_log
        && !local_submit_log.is_empty()
    {
        log.lock().unwrap().extend(local_submit_log);
    }
    if !local_errors.is_empty() {
        submission_errors.lock().await.extend(local_errors);
    }
    result
}

/// Timeline task: captures per-second metrics snapshot.
async fn update_timeline(
    start: Instant,
    duration: Duration,
    timeline: Arc<Mutex<Vec<WindowEntry>>>,
    tracker: Arc<LatencyTracker>,
    metrics: Arc<MetricsExporter>,
) {
    let mut second_idx = 0u32;
    let mut interval = tokio::time::interval(Duration::from_secs(1));
    interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    while start.elapsed() < duration {
        interval.tick().await;

        let confirmed = tracker.confirmed_count();
        let pending = tracker.pending_count();
        let stats = tracker.statistics();
        let tps = timeline_tps(confirmed, start.elapsed().as_secs_f64());

        metrics.set_pending_transactions(pending as i64);
        metrics.set_current_tps(tps);

        let mut tl = timeline.lock().await;
        tl.push(WindowEntry {
            second: second_idx,
            sent: pending + confirmed,
            confirmed,
            latency_p50: stats.p50,
        });

        second_idx += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{Config, SubmissionMethod};
    use crate::types::SignedTxWithMetadata;
    use crate::types::{ExecutionMode, TestMode};
    use alloy_primitives::B256;
    use prometheus::Registry;
    use std::sync::atomic::Ordering;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, Request, ResponseTemplate};

    fn sample_signed_tx(nonce: u64) -> SignedTxWithMetadata {
        SignedTxWithMetadata {
            hash: B256::with_last_byte(nonce as u8),
            encoded: vec![nonce as u8, 0xaa],
            nonce,
            gas_limit: 21_000,
            sender: Address::with_last_byte(0x44),
            submit_time: Instant::now(),
            method: TransactionType::SimpleTransfer,
        }
    }

    fn test_metrics() -> Arc<MetricsExporter> {
        Arc::new(MetricsExporter::with_registry(Registry::new()).unwrap())
    }

    fn make_submitter(rpc_url: &str) -> Arc<Submitter> {
        Arc::new(
            Submitter::with_retry_profile(
                vec![url::Url::parse(rpc_url).unwrap()],
                &url::Url::parse("ws://127.0.0.1:19998").unwrap(),
                10,
                SubmissionMethod::Http,
                "off",
            )
            .unwrap(),
        )
    }

    fn null_receipt_response() -> serde_json::Value {
        serde_json::json!({
            "jsonrpc": "2.0",
            "id": 1,
            "result": null
        })
    }

    fn unexpected_test_rpc_method(method: &str) -> ! {
        panic!("unexpected rpc method: {method}");
    }

    fn sustained_success_rpc_response(method: &str, body: &serde_json::Value) -> serde_json::Value {
        match method {
            "eth_blockNumber" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x8"
            }),
            "eth_gasPrice" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x3b9aca00"
            }),
            "eth_getTransactionCount" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x0"
            }),
            "eth_getBlockReceipts" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": []
            }),
            "eth_getTransactionReceipt" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": {
                    "transactionHash": body["params"][0].as_str().unwrap_or_default(),
                    "blockNumber": "0x1",
                    "blockHash": "0x0000000000000000000000000000000000000000000000000000000000000abc",
                    "transactionIndex": "0x0",
                    "gasUsed": "0x5208",
                    "cumulativeGasUsed": "0x5208",
                    "status": "0x1",
                    "from": "0x0000000000000000000000000000000000000000",
                    "to": "0x0000000000000000000000000000000000000042",
                    "logs": []
                }
            }),
            other => unexpected_test_rpc_method(other),
        }
    }

    fn sustained_retrying_receipt_rpc_response(
        method: &str,
        body: &serde_json::Value,
        receipt_call_idx: u32,
    ) -> serde_json::Value {
        match method {
            "eth_blockNumber" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x8"
            }),
            "eth_gasPrice" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x3b9aca00"
            }),
            "eth_getTransactionCount" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x0"
            }),
            "eth_getBlockReceipts" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": []
            }),
            "eth_getTransactionReceipt" => {
                if receipt_call_idx == 0 {
                    null_receipt_response()
                } else {
                    serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 1,
                        "result": {
                            "transactionHash": body["params"][0].as_str().unwrap_or_default(),
                            "blockNumber": "0x1",
                            "blockHash": "0x0000000000000000000000000000000000000000000000000000000000000abc",
                            "transactionIndex": "0x0",
                            "gasUsed": "0x5208",
                            "cumulativeGasUsed": "0x5208",
                            "status": "0x1",
                            "from": "0x0000000000000000000000000000000000000000",
                            "to": "0x0000000000000000000000000000000000000042",
                            "logs": []
                        }
                    })
                }
            }
            other => unexpected_test_rpc_method(other),
        }
    }

    fn sustained_missing_nonce_rpc_response(method: &str) -> serde_json::Value {
        match method {
            "eth_blockNumber" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x4"
            }),
            "eth_gasPrice" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x3b9aca00"
            }),
            "eth_getTransactionCount" => serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "error": {"code": -32000, "message": "missing nonce"}
            }),
            other => unexpected_test_rpc_method(other),
        }
    }

    fn sustained_test_config(rpc_url: &str) -> Config {
        let rpc = url::Url::parse(rpc_url).unwrap();
        Config {
            rpc_urls: vec![rpc.clone()],
            rpc,
            ws: url::Url::parse("ws://127.0.0.1:19998").unwrap(),
            metrics: None,
            validator_urls: vec![],
            test_mode: TestMode::Transfer,
            execution_mode: ExecutionMode::Sustained,
            tx_count: 0,
            sender_count: 1,
            wave_count: 0,
            wave_delay_ms: 0,
            duration_secs: 1,
            target_tps: 2,
            worker_count: 1,
            batch_size: 10,
            rpc_batch_size: 1,
            submission_method: SubmissionMethod::Http,
            retry_profile: "off".to_string(),
            finality_confirmations: 0,
            receipt_concurrency: 4,
            output: std::path::PathBuf::from("sustained-test.json"),
            quiet: true,
            chain_id: 1,
            bench_name: "sustained-test".to_string(),
            fund: false,
            sender_keys: vec![],
            evm_tokens: vec![],
            evm_pairs: vec![],
            evm_nfts: vec![],
            mix: Default::default(),
            orderbook_markets: crate::generators::orderbook::DEFAULT_MARKETS,
            orderbook_wire: Default::default(),
        }
    }

    fn rpc_method(request: &Request) -> Option<String> {
        let body: serde_json::Value = serde_json::from_slice(&request.body).ok()?;
        body.get("method")
            .and_then(|v| v.as_str())
            .map(ToOwned::to_owned)
    }

    #[test]
    fn dispatch_schedule_is_even_at_the_judged_rate() {
        // 2,500 TPS is 25 transactions in every 10 ms bucket, whatever the worker count.
        let mut buckets = std::collections::BTreeMap::new();
        for index in 0..25_000u32 {
            *buckets
                .entry((dispatch_offset(index, 2_500.0).as_nanos() + 500) / 10_000_000)
                .or_insert(0u32) += 1;
        }
        assert_eq!(buckets.len(), 1_000);
        assert!(buckets.values().all(|count| *count == 25), "{buckets:?}");
    }

    #[test]
    fn dispatch_schedule_handles_rates_without_a_period() {
        assert_eq!(dispatch_offset(0, 0.0), Duration::ZERO);
        for rate in [0.0, -1.0, f64::NAN, f64::INFINITY] {
            assert_eq!(dispatch_offset(3, rate), Duration::from_secs(3));
        }
        assert_eq!(dispatch_offset(1, 0.5), Duration::from_secs(2));
        assert_eq!(dispatch_offset(1, f64::MIN_POSITIVE), Duration::MAX);
    }

    #[tokio::test]
    async fn concurrent_workers_share_one_send_schedule() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xabc"}
            ])))
            .mount(&mock_server)
            .await;
        let pool = Arc::new(Mutex::new(SignedPool::ready(
            (0..200).map(sample_signed_tx).collect(),
        )));
        let log: SubmitLog = Arc::new(std::sync::Mutex::new(Vec::new()));
        let submitter = make_submitter(&mock_server.uri());
        let start = Instant::now();
        let mut workers = Vec::new();
        for _ in 0..64 {
            workers.push(tokio::spawn(run_worker(
                submitter.clone(),
                Arc::new(LatencyTracker::new()),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU32::new(0)),
                Arc::new(AtomicU32::new(0)),
                Arc::new(Mutex::new(Vec::new())),
                test_metrics(),
                Duration::from_millis(500),
                100.0,
                start,
                pool.clone(),
                Some(log.clone()),
            )));
        }
        for worker in workers {
            worker.await.unwrap().unwrap();
        }
        // 100 TPS for 500 ms is 50 sends; unsynchronized workers would send 64 at once.
        let mut sent: Vec<u64> = log.lock().unwrap().iter().map(|entry| entry.1).collect();
        sent.sort_unstable();
        assert!((40..=50).contains(&sent.len()), "sent {}", sent.len());
        let spread = sent[sent.len() - 1] - sent[0];
        assert!(spread >= 400_000, "sends spanned only {spread} us");
    }

    #[tokio::test]
    async fn test_sustained_mode_basic() {
        let rpc_url = url::Url::parse("http://localhost:8545").unwrap();
        let config = Config {
            rpc_urls: vec![rpc_url.clone()],
            rpc: rpc_url,
            ws: url::Url::parse("ws://localhost:8546").unwrap(),
            metrics: None,
            validator_urls: vec![],
            test_mode: crate::types::TestMode::Transfer,
            execution_mode: crate::types::ExecutionMode::Sustained,
            tx_count: 0,
            sender_count: 0,
            wave_count: 0,
            wave_delay_ms: 0,
            duration_secs: 5,
            target_tps: 50,
            worker_count: 2,
            batch_size: 100,
            rpc_batch_size: 1,
            submission_method: crate::config::SubmissionMethod::Http,
            retry_profile: "light".to_string(),
            finality_confirmations: 0,
            receipt_concurrency: 4,
            output: std::path::PathBuf::from("test.json"),
            quiet: true,
            chain_id: 1,
            bench_name: "test".to_string(),
            fund: false,
            sender_keys: vec![],
            evm_tokens: vec![],
            evm_pairs: vec![],
            evm_nfts: vec![],
            mix: Default::default(),
            orderbook_markets: crate::generators::orderbook::DEFAULT_MARKETS,
            orderbook_wire: Default::default(),
        };
        let _ = config;
    }

    /// Verify pre-signing produces the correct nonce sequence.
    #[test]
    fn test_presign_nonce_sequence() {
        use crate::signing::BatchSigner;
        use alloy_primitives::{Address, U256};
        use alloy_signer_local::PrivateKeySigner;
        use std::str::FromStr;

        let key = "0x0000000000000000000000000000000000000000000000000000000000000001";
        let signer = PrivateKeySigner::from_str(key).unwrap();
        let batch = BatchSigner::new(signer, 42, 1);
        let txs: Vec<(Address, U256)> = (0..5)
            .map(|_| (Address::with_last_byte(0x42), U256::from(1u32)))
            .collect();
        let signed = batch.sign_batch_parallel(txs).unwrap();
        assert_eq!(signed.len(), 5);
        for (i, tx) in signed.iter().enumerate() {
            assert_eq!(tx.nonce, 42 + i as u64);
        }
    }

    #[test]
    fn test_window_entry_creation_and_field_access() {
        let entry = WindowEntry {
            second: 5,
            sent: 100,
            confirmed: 90,
            latency_p50: 42,
        };
        assert_eq!(entry.second, 5);
        assert_eq!(entry.sent, 100);
        assert_eq!(entry.confirmed, 90);
        assert_eq!(entry.latency_p50, 42);
    }

    #[test]
    fn test_sustained_result_to_burst_result_preserves_fields() {
        use crate::types::{LatencyStats, SustainedResult};

        let sustained = SustainedResult {
            attempted: 510,
            sent: 500,
            accepted: 500,
            confirmed: 480,
            pending: 10,
            pool_full_errors: 0,
            ambiguous_errors: 0,
            deadline_aborted: 0,
            outcomes: Default::default(),
            errors: 10,
            valid: false,
            invalid_reason: Some("10 transaction submissions failed".into()),
            submission_errors: vec![SubmissionErrorSummary::new("rpc rejected tx", 10)],
            load_duration_ms: 5000,
            confirm_wait_ms: 0,
            duration_ms: 5000,
            actual_tps: 96.0,
            latency: LatencyStats {
                p50: 25,
                p95: 50,
                p99: 75,
                min: 5,
                max: 200,
                avg: 35,
            },
            timeline: vec![],
            server_metrics: None,
            per_method: None,
            validator_health: None,
        };

        let burst = sustained.to_burst_result();
        // Core fields map correctly
        assert_eq!(burst.submitted, 500);
        assert_eq!(burst.confirmed, 480);
        assert_eq!(burst.pending, 10);
        // load_duration_ms maps to submit_ms
        assert_eq!(burst.submit_ms, 5000);
        // confirm_wait_ms maps to confirm_ms
        assert_eq!(burst.confirm_ms, 0);
        // sign_ms is 0 (pre-signed)
        assert_eq!(burst.sign_ms, 0);
        // TPS values
        assert_eq!(burst.submitted_tps, 100.0);
        assert_eq!(burst.confirmed_tps, 96.0);
        // Latency stats preserved
        assert_eq!(burst.latency.p50, 25);
        assert_eq!(burst.latency.p99, 75);
        assert_eq!(burst.failed, 10);
        assert!(!burst.valid);
    }

    #[test]
    fn test_sender_pool_uses_every_sender_before_next_nonce() {
        let batches = vec![vec![(0, 7), (0, 8), (0, 9)], vec![(1, 2), (1, 3)], vec![]];
        assert_eq!(
            interleave_sender_batches(batches),
            vec![(0, 7), (1, 2), (0, 8), (1, 3), (0, 9)]
        );
        assert!(interleave_sender_batches::<u64>(vec![]).is_empty());
        assert!(interleave_sender_batches::<u64>(vec![vec![], vec![]]).is_empty());
    }

    // ── Pre-signing pool sizing ──────────────────────────────────────────

    /// Total pre-signed tx count: 5x target to have headroom.
    #[test]
    fn test_presign_pool_size_calculation() {
        assert_eq!(presign_tx_count(100, 10, 5.0), 5000);
    }

    #[test]
    fn test_presign_headroom_is_configurable() {
        assert_eq!(parse_presign_headroom(None), 5.0);
        assert_eq!(parse_presign_headroom(Some("1.2")), 1.2);
        assert_eq!(parse_presign_headroom(Some("0.5")), 5.0);
        assert_eq!(parse_presign_headroom(Some("nan")), 5.0);
        assert_eq!(presign_tx_count(3000, 660, 1.2), 2_376_000);
    }

    #[test]
    fn test_submit_log_writes_hash_and_micros() {
        let path =
            std::env::temp_dir().join(format!("evm-bench-submit-log-{}.csv", std::process::id()));
        write_submit_log(
            &path,
            &[(
                B256::with_last_byte(7),
                1_795_000_000_123_456,
                TransactionType::ERC20Transfer,
            )],
        )
        .expect("write");
        let text = std::fs::read_to_string(&path).expect("read");
        assert_eq!(
            text,
            format!(
                "hash,submit_unix_us,method\n{:?},1795000000123456,ERC20Transfer\n",
                B256::with_last_byte(7)
            )
        );
        let _ = std::fs::remove_file(&path);
    }

    /// Small run: floor of 1000 txs.
    #[test]
    fn test_presign_pool_minimum_size() {
        assert_eq!(presign_tx_count(1, 1, 5.0), 1000);
    }

    /// Per-key distribution must assign exactly the requested total.
    #[test]
    fn test_per_key_tx_distribution() {
        let total_txs = 1000usize;
        let num_keys = 3usize;
        let counts: Vec<_> = (0..num_keys)
            .map(|idx| signer_transaction_count(total_txs, num_keys, idx))
            .collect();

        assert_eq!(counts, vec![334, 333, 333]);
        assert_eq!(counts.iter().sum::<usize>(), total_txs);
    }

    #[test]
    fn test_signer_transaction_count_many_signers_no_underflow() {
        let total_txs = 75_000usize;
        let signer_count = 400usize;
        let counts: Vec<_> = (0..signer_count)
            .map(|idx| signer_transaction_count(total_txs, signer_count, idx))
            .collect();

        assert_eq!(counts.iter().sum::<usize>(), total_txs);
        assert_eq!(counts[0], 188);
        assert_eq!(counts[199], 188);
        assert_eq!(counts[200], 187);
        assert_eq!(counts[399], 187);
    }

    #[test]
    fn test_signer_transaction_count_more_signers_than_transactions() {
        let counts: Vec<_> = (0..5)
            .map(|idx| signer_transaction_count(3, 5, idx))
            .collect();

        assert_eq!(counts, vec![1, 1, 1, 0, 0]);
        assert_eq!(counts.iter().sum::<usize>(), 3);
    }

    // ── TPS distribution across workers ──────────────────────────────────

    /// Actual TPS: confirmed / duration.
    #[test]
    fn test_actual_tps_calculation() {
        let confirmed = 450u32;
        let total_duration_secs = 10.0f32;
        let actual_tps = confirmed as f32 / total_duration_secs;
        assert!((actual_tps - 45.0).abs() < 0.01);
    }

    /// Zero duration yields 0 TPS (guarded by > 0 check).
    #[test]
    fn test_actual_tps_zero_duration() {
        assert_eq!(actual_tps(100, Duration::ZERO), 0.0);
    }

    // ── WindowEntry timeline ─────────────────────────────────────────────

    /// Timeline entries capture per-second state snapshots.
    #[test]
    fn test_window_entry_timeline_sequence() {
        let mut timeline = Vec::new();
        for s in 0..5u32 {
            timeline.push(WindowEntry {
                second: s,
                sent: s * 100 + 50,
                confirmed: s * 95,
                latency_p50: 30 + s as u64,
            });
        }
        assert_eq!(timeline.len(), 5);
        assert_eq!(timeline[0].second, 0);
        assert_eq!(timeline[4].second, 4);
        assert_eq!(timeline[2].sent, 250);
        assert_eq!(timeline[3].confirmed, 285);
    }

    /// TPS from timeline: confirmed at second N / elapsed seconds.
    #[test]
    fn test_timeline_tps_from_entries() {
        assert!((timeline_tps(500, 5.0) - 100.0).abs() < 0.01);
    }

    // ── SustainedResult construction ─────────────────────────────────────

    /// SustainedResult tracks errors separately from pending.
    #[test]
    fn test_sustained_result_error_tracking() {
        let result = SustainedResult {
            attempted: 1000,
            sent: 950,
            accepted: 950,
            confirmed: 900,
            pending: 50,
            pool_full_errors: 50,
            ambiguous_errors: 0,
            deadline_aborted: 0,
            outcomes: Default::default(),
            errors: 50,
            valid: false,
            invalid_reason: Some("50 transaction submissions failed".into()),
            submission_errors: vec![SubmissionErrorSummary::new("txpool is full", 50)],
            load_duration_ms: 10_000,
            confirm_wait_ms: 0,
            duration_ms: 10_000,
            actual_tps: 90.0,
            latency: crate::types::LatencyStats {
                p50: 20,
                p95: 50,
                p99: 80,
                min: 5,
                max: 150,
                avg: 25,
            },
            timeline: vec![],
            server_metrics: None,
            per_method: None,
            validator_health: None,
        };
        // sent tracks accepted submissions; attempted includes accepted + errors.
        assert_eq!(result.sent, result.confirmed + result.pending);
        assert_eq!(result.attempted, result.sent + result.errors);
    }

    /// to_burst_result preserves latency stats.
    #[test]
    fn test_to_burst_result_latency_preservation() {
        let result = SustainedResult {
            attempted: 105,
            sent: 100,
            accepted: 100,
            confirmed: 90,
            pending: 5,
            pool_full_errors: 0,
            ambiguous_errors: 0,
            deadline_aborted: 0,
            outcomes: Default::default(),
            errors: 5,
            valid: false,
            invalid_reason: Some("5 transaction submissions failed".into()),
            submission_errors: vec![SubmissionErrorSummary::new("rpc rejected tx", 5)],
            load_duration_ms: 5000,
            confirm_wait_ms: 0,
            duration_ms: 5000,
            actual_tps: 18.0,
            latency: crate::types::LatencyStats {
                p50: 42,
                p95: 100,
                p99: 200,
                min: 3,
                max: 500,
                avg: 55,
            },
            timeline: vec![],
            server_metrics: None,
            per_method: None,
            validator_health: None,
        };
        let burst = result.to_burst_result();
        assert_eq!(burst.latency.p50, 42);
        assert_eq!(burst.latency.p95, 100);
        assert_eq!(burst.latency.p99, 200);
        assert_eq!(burst.latency.min, 3);
        assert_eq!(burst.latency.max, 500);
        assert_eq!(burst.latency.avg, 55);
    }

    // ── Worker count distribution ────────────────────────────────────────

    /// Worker count must be at least 1 even if config says 0.
    #[test]
    fn test_worker_count_minimum_one() {
        let worker_count = (0u32 as usize).max(1);
        assert_eq!(worker_count, 1);
    }

    #[tokio::test]
    async fn test_run_block_tracker_task_returns_after_ws_failure() {
        let http_url = url::Url::parse("http://127.0.0.1:1").unwrap();
        run_block_tracker_task(
            url::Url::parse("ws://127.0.0.1:1").unwrap(),
            http_url.clone(),
            vec![http_url],
            Arc::new(LatencyTracker::new()),
            0,
            Duration::from_millis(1),
        )
        .await;
    }

    #[tokio::test]
    async fn workers_send_over_their_own_connections() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let config = sustained_test_config(&format!("http://{}", listener.local_addr().unwrap()));
        let connections = Arc::new(AtomicU32::new(0));
        let accepted = Arc::clone(&connections);
        let server = tokio::spawn(async move {
            loop {
                let (mut stream, _) = listener.accept().await.unwrap();
                accepted.fetch_add(1, Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = [0; 4096];
                    while stream.read(&mut request).await.is_ok_and(|n| n > 0) {
                        let body = r#"{"jsonrpc":"2.0","id":1,"result":"0x1"}"#;
                        let response = format!(
                            "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                            body.len()
                        );
                        stream.write_all(response.as_bytes()).await.unwrap();
                    }
                });
            }
        });

        // Sequential requests through one shared pool would reuse one connection.
        for submitter in worker_submitters(&config, 4).unwrap() {
            submitter.warm_up(1).await.unwrap();
        }
        assert_eq!(connections.load(Ordering::SeqCst), 4);
        server.abort();
    }

    #[tokio::test]
    async fn test_run_worker_submits_one_tx_and_stops_when_duration_expires() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xabc"}
            ])))
            .expect(1)
            .mount(&mock_server)
            .await;

        let tracker = Arc::new(LatencyTracker::new());
        let attempted_count = Arc::new(AtomicU32::new(0));
        let sent_count = Arc::new(AtomicU32::new(0));
        let error_count = Arc::new(AtomicU32::new(0));
        let submission_errors = Arc::new(Mutex::new(Vec::new()));

        run_worker(
            make_submitter(&mock_server.uri()),
            tracker.clone(),
            attempted_count.clone(),
            sent_count.clone(),
            error_count.clone(),
            submission_errors.clone(),
            test_metrics(),
            Duration::from_secs(1),
            0.0,
            Instant::now() - Duration::from_millis(999),
            Arc::new(Mutex::new(SignedPool::ready(vec![sample_signed_tx(0)]))),
            None,
        )
        .await
        .unwrap();

        assert_eq!(attempted_count.load(Ordering::SeqCst), 1);
        assert_eq!(sent_count.load(Ordering::SeqCst), 1);
        assert_eq!(error_count.load(Ordering::SeqCst), 0);
        assert_eq!(tracker.pending_count(), 1);
    }

    #[tokio::test]
    async fn wrong_orderbook_reply_hash_cannot_count_as_rpc_acceptance() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": format!("{:?}", B256::ZERO)}
            ])))
            .mount(&server)
            .await;
        let mut tx = sample_signed_tx(1);
        tx.method = TransactionType::SpotBatch;
        tx.hash = B256::with_last_byte(1);
        let accepted = Arc::new(AtomicU32::new(0));
        let result = run_worker(
            make_submitter(&server.uri()),
            Arc::new(LatencyTracker::new()),
            Arc::new(AtomicU32::new(0)),
            accepted.clone(),
            Arc::new(AtomicU32::new(0)),
            Arc::new(Mutex::new(Vec::new())),
            test_metrics(),
            Duration::from_secs(1),
            100.0,
            Instant::now(),
            Arc::new(Mutex::new(SignedPool::ready(vec![tx]))),
            None,
        )
        .await;
        assert!(result.unwrap_err().to_string().contains("wrong hash"));
        assert_eq!(accepted.load(Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn test_run_worker_records_submission_errors() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {
                    "jsonrpc": "2.0",
                    "id": 0,
                    "error": {"code": -32000, "message": "txpool full"}
                }
            ])))
            .expect(1)
            .mount(&mock_server)
            .await;

        let sent_count = Arc::new(AtomicU32::new(0));
        let error_count = Arc::new(AtomicU32::new(0));
        let attempted_count = Arc::new(AtomicU32::new(0));
        let submission_errors = Arc::new(Mutex::new(Vec::new()));

        run_worker(
            make_submitter(&mock_server.uri()),
            Arc::new(LatencyTracker::new()),
            attempted_count.clone(),
            sent_count.clone(),
            error_count.clone(),
            submission_errors.clone(),
            test_metrics(),
            Duration::from_secs(1),
            100.0,
            Instant::now() - Duration::from_millis(999),
            Arc::new(Mutex::new(SignedPool::ready(vec![sample_signed_tx(1)]))),
            None,
        )
        .await
        .unwrap();

        assert_eq!(attempted_count.load(Ordering::SeqCst), 1);
        assert_eq!(sent_count.load(Ordering::SeqCst), 0);
        assert_eq!(error_count.load(Ordering::SeqCst), 1);
        assert_eq!(submission_errors.lock().await[0].message, "txpool full");
    }

    #[tokio::test]
    async fn test_run_worker_records_transport_errors() {
        let tracker = Arc::new(LatencyTracker::new());
        let attempted_count = Arc::new(AtomicU32::new(0));
        let sent_count = Arc::new(AtomicU32::new(0));
        let error_count = Arc::new(AtomicU32::new(0));
        let submission_errors = Arc::new(Mutex::new(Vec::new()));

        run_worker(
            make_submitter("testerr://forced"),
            tracker.clone(),
            attempted_count.clone(),
            sent_count.clone(),
            error_count.clone(),
            submission_errors.clone(),
            test_metrics(),
            Duration::from_secs(1),
            100.0,
            Instant::now() - Duration::from_millis(999),
            Arc::new(Mutex::new(SignedPool::ready(vec![sample_signed_tx(9)]))),
            None,
        )
        .await
        .unwrap();

        assert_eq!(attempted_count.load(Ordering::SeqCst), 1);
        assert_eq!(sent_count.load(Ordering::SeqCst), 0);
        assert_eq!(error_count.load(Ordering::SeqCst), 1);
        assert_eq!(tracker.pending_count(), 0);
        assert_eq!(submission_errors.lock().await.len(), 1);
    }

    #[tokio::test]
    async fn test_run_worker_exits_cleanly_when_presigned_pool_is_empty() {
        let tracker = Arc::new(LatencyTracker::new());
        let attempted_count = Arc::new(AtomicU32::new(0));
        let sent_count = Arc::new(AtomicU32::new(0));
        let error_count = Arc::new(AtomicU32::new(0));
        let submission_errors = Arc::new(Mutex::new(Vec::new()));

        run_worker(
            make_submitter("http://127.0.0.1:19999"),
            tracker.clone(),
            attempted_count.clone(),
            sent_count.clone(),
            error_count.clone(),
            submission_errors.clone(),
            test_metrics(),
            Duration::from_secs(1),
            100.0,
            Instant::now() - Duration::from_millis(999),
            Arc::new(Mutex::new(SignedPool::ready(vec![]))),
            None,
        )
        .await
        .unwrap();

        assert_eq!(attempted_count.load(Ordering::SeqCst), 0);
        assert_eq!(sent_count.load(Ordering::SeqCst), 0);
        assert_eq!(error_count.load(Ordering::SeqCst), 0);
        assert_eq!(tracker.pending_count(), 0);
    }

    #[tokio::test]
    async fn test_update_timeline_records_snapshot_from_tracker_state() {
        let tracker = Arc::new(LatencyTracker::new());
        let first = B256::with_last_byte(1);
        let second = B256::with_last_byte(2);
        tracker.record_submit(
            first,
            0,
            Address::default(),
            21_000,
            TransactionType::SimpleTransfer,
        );
        tracker.record_submit(
            second,
            1,
            Address::default(),
            21_000,
            TransactionType::SimpleTransfer,
        );
        tracker.on_block_inclusion(first, Instant::now());

        let timeline = Arc::new(Mutex::new(Vec::new()));
        update_timeline(
            Instant::now(),
            Duration::from_secs(1),
            timeline.clone(),
            tracker,
            test_metrics(),
        )
        .await;

        let timeline = timeline.lock().await.clone();
        assert!(!timeline.is_empty());
        assert_eq!(timeline[0].second, 0);
        assert_eq!(timeline[0].sent, 2);
        assert_eq!(timeline[0].confirmed, 1);
    }

    #[tokio::test]
    async fn test_run_sustained_end_to_end_confirms_submitted_transactions() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(|request: &Request| {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).expect("valid rpc body");

                if let Some(items) = body.as_array() {
                    let results: Vec<_> = items
                        .iter()
                        .enumerate()
                        .map(|(idx, _)| {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": idx,
                                "result": format!("0xsustained{idx:02x}"),
                            })
                        })
                        .collect();
                    return ResponseTemplate::new(200).set_body_json(results);
                }

                let method = rpc_method(request).expect("rpc method");
                let response = sustained_success_rpc_response(method.as_str(), &body);
                ResponseTemplate::new(200).set_body_json(response)
            })
            .mount(&mock_server)
            .await;

        let config = sustained_test_config(&mock_server.uri());
        let (result, gas_price) = run_sustained(&config)
            .await
            .expect("sustained run succeeds");

        assert_eq!(gas_price, 2_000_000_000);
        assert!(result.sent >= 1, "expected at least one submitted tx");
        assert_eq!(result.confirmed, result.sent);
        assert_eq!(result.pending, 0);
        assert_eq!(result.errors, 0);
        assert!(
            !result.timeline.is_empty(),
            "timeline should capture at least one snapshot"
        );
    }

    #[tokio::test]
    async fn test_run_sustained_evm_mode_uses_per_method_tracking() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(|request: &Request| {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).expect("valid rpc body");

                if let Some(items) = body.as_array() {
                    let results: Vec<_> = items
                        .iter()
                        .enumerate()
                        .map(|(idx, _)| {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": idx,
                                "result": format!("0xevmsustained{idx:02x}"),
                            })
                        })
                        .collect();
                    return ResponseTemplate::new(200).set_body_json(results);
                }

                let method = rpc_method(request).expect("rpc method");
                let response = sustained_success_rpc_response(method.as_str(), &body);
                ResponseTemplate::new(200).set_body_json(response)
            })
            .mount(&mock_server)
            .await;

        let mut config = sustained_test_config(&mock_server.uri());
        config.test_mode = TestMode::Evm;
        config.target_tps = 1;
        config.duration_secs = 1;
        config.sender_keys = vec![format!("0x{:064x}", 1)];
        config.evm_tokens = vec![Address::with_last_byte(1)];
        config.evm_nfts = vec![Address::with_last_byte(2)];

        let (result, _) = run_sustained(&config)
            .await
            .expect("sustained EVM run should succeed");

        assert!(result.sent >= 1);
        assert_eq!(result.confirmed, result.sent);
        let per_method = result.per_method.expect("EVM run should report methods");
        let counted = per_method.values().map(|stats| stats.count).sum::<u32>();
        assert_eq!(counted, result.sent);
        assert!(
            per_method.keys().any(|method| method != "SimpleTransfer"),
            "expected EVM method mix, got {per_method:?}"
        );
    }

    #[tokio::test]
    async fn test_run_sustained_quiet_false_uses_multi_sender_distribution_and_receipt_retry() {
        let mock_server = MockServer::start().await;
        let receipt_count = Arc::new(AtomicU32::new(0));
        let receipt_count_for_mock = receipt_count.clone();

        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).expect("valid rpc body");

                if let Some(items) = body.as_array() {
                    let results: Vec<_> = items
                        .iter()
                        .enumerate()
                        .map(|(idx, _)| {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": idx,
                                "result": format!("0xmulti{idx:02x}"),
                            })
                        })
                        .collect();
                    return ResponseTemplate::new(200).set_body_json(results);
                }

                let method = rpc_method(request).expect("rpc method");
                let response = sustained_retrying_receipt_rpc_response(
                    method.as_str(),
                    &body,
                    receipt_count_for_mock.fetch_add(1, Ordering::SeqCst),
                );
                ResponseTemplate::new(200).set_body_json(response)
            })
            .mount(&mock_server)
            .await;

        let mut config = sustained_test_config(&mock_server.uri());
        config.quiet = false;
        config.sender_count = 3;
        config.target_tps = 1;
        config.duration_secs = 1;

        let (result, gas_price) = run_sustained(&config)
            .await
            .expect("sustained run succeeds");

        assert_eq!(gas_price, 2_000_000_000);
        assert!(result.sent >= 1);
        assert_eq!(result.confirmed, result.sent);
        assert_eq!(result.pending, 0);
        assert!(receipt_count.load(Ordering::SeqCst) >= 2);
    }

    #[tokio::test]
    async fn test_run_sustained_errors_when_submitter_creation_fails() {
        let mut config = sustained_test_config("http://127.0.0.1:8545");
        config.rpc_urls = vec![];

        let err = run_sustained(&config)
            .await
            .expect_err("missing rpc_urls should fail submitter creation");
        assert!(err.to_string().contains("At least one"));
    }

    #[tokio::test]
    async fn test_run_sustained_errors_when_nonce_response_is_missing() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(|request: &Request| {
                let method = rpc_method(request).expect("rpc method");
                let response = sustained_missing_nonce_rpc_response(method.as_str());
                ResponseTemplate::new(200).set_body_json(response)
            })
            .mount(&mock_server)
            .await;

        let config = sustained_test_config(&mock_server.uri());
        let err = run_sustained(&config)
            .await
            .expect_err("missing nonce result should fail");
        assert!(err.to_string().contains("Failed to get nonce for sender 0"));
    }

    #[test]
    fn test_actual_tps_and_timeline_tps_zero_paths() {
        assert_eq!(actual_tps(100, Duration::ZERO), 0.0);
        assert_eq!(timeline_tps(100, 0.0), 0.0);
    }

    #[test]
    fn test_log_analysis_result_handles_ok_and_err_paths() {
        log_analysis_result(false, Ok("ascii report".to_string()));
        log_analysis_result(false, Err(anyhow::anyhow!("boom")));
    }

    #[test]
    #[should_panic(expected = "unexpected rpc method")]
    fn test_unexpected_test_rpc_method_panics() {
        unexpected_test_rpc_method("eth_chainId");
    }

    #[test]
    #[should_panic(expected = "unexpected rpc method")]
    fn test_sustained_success_rpc_response_panics_on_unexpected_method() {
        sustained_success_rpc_response("eth_chainId", &serde_json::json!({}));
    }

    #[test]
    #[should_panic(expected = "unexpected rpc method")]
    fn test_sustained_retrying_receipt_rpc_response_panics_on_unexpected_method() {
        sustained_retrying_receipt_rpc_response("eth_chainId", &serde_json::json!({}), 0);
    }

    #[test]
    fn test_sustained_retrying_receipt_rpc_response_returns_null_first() {
        let response = sustained_retrying_receipt_rpc_response(
            "eth_getTransactionReceipt",
            &serde_json::json!({"params": ["0xabc"]}),
            0,
        );
        assert!(
            response
                .get("result")
                .is_some_and(serde_json::Value::is_null)
        );
    }

    #[test]
    #[should_panic(expected = "unexpected rpc method")]
    fn test_sustained_missing_nonce_rpc_response_panics_on_unexpected_method() {
        sustained_missing_nonce_rpc_response("eth_chainId");
    }

    #[tokio::test]
    async fn partitioned_worker_uses_jsonrpc_batching_and_validates_spot_hashes() {
        let server = MockServer::start().await;
        let txs: Vec<SignedTxWithMetadata> = (1..=8u64)
            .map(|n| {
                let mut tx = sample_signed_tx(n);
                tx.method = TransactionType::SpotBatch;
                tx.hash = B256::with_last_byte(n as u8);
                tx
            })
            .collect();
        let expected_hashes: Vec<String> = txs.iter().map(|t| format!("{:?}", t.hash)).collect();

        let batch_counter = Arc::new(AtomicU32::new(0));
        let counter_for_mock = batch_counter.clone();
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let items = body.as_array().expect("JSON-RPC batch array");
                assert_eq!(items.len(), 4, "expected rpc_batch_size=4 per HTTP POST");
                let batch_idx = counter_for_mock.fetch_add(1, Ordering::Relaxed) as usize;
                let responses: Vec<_> = (0..items.len())
                    .map(|i| {
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": i,
                            "result": expected_hashes[batch_idx * 4 + i],
                        })
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(responses)
            })
            .mount(&server)
            .await;

        let tracker = Arc::new(LatencyTracker::new());
        let attempted = Arc::new(AtomicU32::new(0));
        let sent = Arc::new(AtomicU32::new(0));
        let errors = Arc::new(AtomicU32::new(0));
        let output = run_partitioned_worker(
            make_submitter(&server.uri()),
            tracker.clone(),
            attempted.clone(),
            sent.clone(),
            errors.clone(),
            test_metrics(),
            Duration::from_secs(5),
            10_000.0,
            Instant::now(),
            SignedPool::ready(txs),
            4,
            true,
            None,
        )
        .await
        .unwrap();

        assert_eq!(batch_counter.load(Ordering::Relaxed), 2);
        assert_eq!(attempted.load(Ordering::Acquire), 8);
        assert_eq!(sent.load(Ordering::Acquire), 8);
        assert_eq!(errors.load(Ordering::Acquire), 0);
        assert_eq!(tracker.pending_count(), 8);
        assert_eq!(output.submit_log.len(), 8);
        assert!(output.errors.is_empty());
        assert_eq!(output.pool_full_errors, 0);
        assert_eq!(output.ambiguous_errors, 0);
        assert_eq!(output.deadline_aborted, 0);
    }

    #[tokio::test]
    async fn partitioned_worker_tracks_pool_full_and_halts_sender_nonces() {
        let server = MockServer::start().await;
        let sender_a = Address::with_last_byte(0xaa);
        let sender_b = Address::with_last_byte(0xbb);

        let mk = |sender: Address, nonce: u64, byte: u8| {
            let mut tx = sample_signed_tx(nonce);
            tx.sender = sender;
            tx.hash = B256::with_last_byte(byte);
            tx
        };
        let txs = vec![
            mk(sender_a, 1, 1),
            mk(sender_b, 1, 2),
            mk(sender_a, 2, 3),
            mk(sender_b, 2, 4),
        ];

        let calls = Arc::new(AtomicU32::new(0));
        let calls_for_mock = calls.clone();
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let items = body.as_array().expect("JSON-RPC batch array");
                let call_idx = calls_for_mock.fetch_add(1, Ordering::Relaxed);
                if call_idx == 0 {
                    // Reject sender_a:1 with txpool is full, accept sender_b:1.
                    assert_eq!(items.len(), 2);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([
                        {"jsonrpc": "2.0", "id": 0, "error": {"code": -32000, "message": "txpool is full"}},
                        {"jsonrpc": "2.0", "id": 1, "result": format!("{:?}", B256::with_last_byte(2))}
                    ]))
                } else {
                    // Sender A must be halted so ONLY sender_b:2 is transmitted (zero nonce gap).
                    assert_eq!(items.len(), 1);
                    ResponseTemplate::new(200).set_body_json(serde_json::json!([
                        {"jsonrpc": "2.0", "id": 0, "result": format!("{:?}", B256::with_last_byte(4))}
                    ]))
                }
            })
            .mount(&server)
            .await;

        let tracker = Arc::new(LatencyTracker::new());
        let attempted = Arc::new(AtomicU32::new(0));
        let sent = Arc::new(AtomicU32::new(0));
        let errors = Arc::new(AtomicU32::new(0));
        let output = run_partitioned_worker(
            make_submitter(&server.uri()),
            tracker.clone(),
            attempted.clone(),
            sent.clone(),
            errors.clone(),
            test_metrics(),
            Duration::from_secs(5),
            10_000.0,
            Instant::now(),
            SignedPool::ready(txs),
            2,
            false,
            None,
        )
        .await
        .unwrap();

        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(attempted.load(Ordering::Acquire), 4);
        assert_eq!(sent.load(Ordering::Acquire), 2);
        assert_eq!(errors.load(Ordering::Acquire), 2);
        assert_eq!(output.pool_full_errors, 1);
        assert_eq!(output.ambiguous_errors, 0);
        assert_eq!(output.deadline_aborted, 0);
    }

    #[tokio::test]
    async fn partitioned_worker_bounds_inflight_rpc_by_deadline_and_counts_missed_txs() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_delay(Duration::from_millis(500))
                    .set_body_json(serde_json::json!([
                        {"jsonrpc": "2.0", "id": 0, "result": "0x01"},
                        {"jsonrpc": "2.0", "id": 1, "result": "0x02"}
                    ])),
            )
            .mount(&server)
            .await;

        let txs: Vec<_> = (1..=8u64).map(sample_signed_tx).collect();
        let tracker = Arc::new(LatencyTracker::new());
        let attempted = Arc::new(AtomicU32::new(0));
        let sent = Arc::new(AtomicU32::new(0));
        let errors = Arc::new(AtomicU32::new(0));
        let started = Instant::now();
        let output = run_partitioned_worker(
            make_submitter(&server.uri()),
            tracker,
            attempted.clone(),
            sent.clone(),
            errors.clone(),
            test_metrics(),
            Duration::from_millis(60),
            10_000.0,
            started,
            SignedPool::ready(txs),
            2,
            false,
            None,
        )
        .await
        .unwrap();

        assert!(
            started.elapsed() < Duration::from_millis(300),
            "worker must abort at deadline instead of waiting for 500ms server delay"
        );
        assert_eq!(sent.load(Ordering::Acquire), 0);
        assert_eq!(attempted.load(Ordering::Acquire), 2);
        assert_eq!(errors.load(Ordering::Acquire), 2);
        assert_eq!(output.ambiguous_errors, 2);
        // 2 in-flight aborted + 6 remaining in-window scheduled txs.
        assert_eq!(output.deadline_aborted, 8);
    }

    #[tokio::test]
    async fn partitioned_worker_halts_makers_after_taker_failure() {
        let server = MockServer::start().await;
        // 5 cycles x 5 txs (4 SpotBatch + 1 SpotBatchTake per cycle) = 25 txs.
        let mut txs = Vec::with_capacity(25);
        for cycle in 0..5u64 {
            for step in 0..5u64 {
                let idx = cycle * 5 + step;
                let mut tx = sample_signed_tx(cycle + 1);
                tx.sender = Address::with_last_byte((step as u8) + 1);
                tx.hash = B256::with_last_byte((idx as u8) + 1);
                tx.method = if step == 4 {
                    TransactionType::SpotBatchTake
                } else {
                    TransactionType::SpotBatch
                };
                txs.push(tx);
            }
        }
        let hashes: Vec<B256> = txs.iter().map(|tx| tx.hash).collect();

        let calls = Arc::new(AtomicU32::new(0));
        let calls_for_mock = calls.clone();
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let items = body.as_array().expect("JSON-RPC batch array");
                let call_idx = calls_for_mock.fetch_add(1, Ordering::Relaxed);
                assert_eq!(items.len(), 5);
                let base = (call_idx as usize) * 5;
                if call_idx == 0 {
                    // Cycle 0: all 4 makers and 1 taker accepted.
                    let resp: Vec<_> = (0..5)
                        .map(|i| {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": i,
                                "result": format!("{:?}", hashes[base + i])
                            })
                        })
                        .collect();
                    ResponseTemplate::new(200).set_body_json(resp)
                } else {
                    // Cycle 1: 4 makers accepted, taker (id=4) rejected!
                    let mut resp: Vec<_> = (0..4)
                        .map(|i| {
                            serde_json::json!({
                                "jsonrpc": "2.0",
                                "id": i,
                                "result": format!("{:?}", hashes[base + i])
                            })
                        })
                        .collect();
                    resp.push(serde_json::json!({
                        "jsonrpc": "2.0",
                        "id": 4,
                        "error": {"code": -32000, "message": "taker rejected"}
                    }));
                    ResponseTemplate::new(200).set_body_json(resp)
                }
            })
            .mount(&server)
            .await;

        let tracker = Arc::new(LatencyTracker::new());
        let attempted = Arc::new(AtomicU32::new(0));
        let sent = Arc::new(AtomicU32::new(0));
        let errors = Arc::new(AtomicU32::new(0));
        let output = run_partitioned_worker(
            make_submitter(&server.uri()),
            tracker,
            attempted.clone(),
            sent.clone(),
            errors.clone(),
            test_metrics(),
            Duration::from_secs(5),
            10_000.0,
            Instant::now(),
            SignedPool::ready(txs),
            5,
            false,
            Some(RollingTakerGate {
                client: reqwest::Client::new(),
                read_urls: vec![server.uri()],
                expected_actions_per_take: 1,
            }),
        )
        .await
        .unwrap();

        // Only cycles 0 and 1 hit the wire; cycles 2..4 (15 txs) are halted locally.
        assert_eq!(calls.load(Ordering::Relaxed), 2);
        assert_eq!(attempted.load(Ordering::Acquire), 25);
        assert_eq!(sent.load(Ordering::Acquire), 9);
        assert_eq!(errors.load(Ordering::Acquire), 16);
        assert!(
            output
                .errors
                .iter()
                .any(|e| e.message.contains("taker failure or ambiguity")),
            "expected taker-halted error summary, got {:?}",
            output.errors
        );
    }

    #[tokio::test]
    async fn partitioned_worker_halts_makers_when_takers_stall() {
        for rpc_batch_size in [1usize, 4usize] {
            let server = MockServer::start().await;
            // 30 maker-only SpotBatch txs with zero takers (simulates stalled taker stream).
            let txs: Vec<_> = (0..30u64)
                .map(|i| {
                    let mut tx = sample_signed_tx(i / 4 + 1);
                    tx.sender = Address::with_last_byte(((i % 4) as u8) + 0x10);
                    tx.hash = B256::with_last_byte((i as u8) + 1);
                    tx.method = TransactionType::SpotBatch;
                    tx
                })
                .collect();
            let hashes: Vec<B256> = txs.iter().map(|tx| tx.hash).collect();

            let accepted_wire_txs = Arc::new(AtomicU32::new(0));
            let accepted_for_mock = accepted_wire_txs.clone();
            Mock::given(method("POST"))
                .respond_with(move |request: &Request| {
                    let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                    if let Some(items) = body.as_array() {
                        let start_idx = accepted_for_mock
                            .fetch_add(items.len() as u32, Ordering::Relaxed)
                            as usize;
                        let resp: Vec<_> = (0..items.len())
                            .map(|i| {
                                serde_json::json!({
                                    "jsonrpc": "2.0",
                                    "id": i,
                                    "result": format!("{:?}", hashes[start_idx + i])
                                })
                            })
                            .collect();
                        ResponseTemplate::new(200).set_body_json(resp)
                    } else {
                        let idx = accepted_for_mock.fetch_add(1, Ordering::Relaxed) as usize;
                        ResponseTemplate::new(200).set_body_json(serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": 1,
                            "result": format!("{:?}", hashes[idx])
                        }))
                    }
                })
                .mount(&server)
                .await;

            let tracker = Arc::new(LatencyTracker::new());
            let attempted = Arc::new(AtomicU32::new(0));
            let sent = Arc::new(AtomicU32::new(0));
            let errors = Arc::new(AtomicU32::new(0));
            let output = run_partitioned_worker(
                make_submitter(&server.uri()),
                tracker,
                attempted.clone(),
                sent.clone(),
                errors.clone(),
                test_metrics(),
                Duration::from_secs(5),
                10_000.0,
                Instant::now(),
                SignedPool::ready(txs),
                rpc_batch_size,
                false,
                Some(RollingTakerGate {
                    client: reqwest::Client::new(),
                    read_urls: vec![server.uri()],
                    expected_actions_per_take: 1,
                }),
            )
            .await
            .unwrap();

            assert_eq!(
                accepted_wire_txs.load(Ordering::Relaxed) as usize,
                MAX_UNPAIRED_SPOT_BATCHES,
                "rpc_batch_size={rpc_batch_size} must halt makers strictly at skew cap"
            );
            assert_eq!(
                sent.load(Ordering::Acquire) as usize,
                MAX_UNPAIRED_SPOT_BATCHES
            );
            assert_eq!(attempted.load(Ordering::Acquire), 30);
            assert_eq!(
                errors.load(Ordering::Acquire) as usize,
                30 - MAX_UNPAIRED_SPOT_BATCHES
            );
            assert!(
                output
                    .errors
                    .iter()
                    .any(|e| e.message.contains("taker stall")),
                "expected taker stall summary for rpc_batch_size={rpc_batch_size}, got {:?}",
                output.errors
            );
        }
    }

    #[tokio::test]
    async fn seeded_five_worker_schedule_never_triggers_rolling_skew_gate() {
        let server = MockServer::start().await;
        // 5 workers on a seeded 5-role schedule: 4 maker-only workers with 25 SpotBatch txs each
        // (> MAX_UNPAIRED_SPOT_BATCHES = 16) + 1 taker worker with 25 SpotBatchTake txs.
        let mut all_txs = Vec::with_capacity(125);
        for cycle in 0..25u64 {
            for role in 0..5u64 {
                let mut tx = sample_signed_tx(cycle + 1);
                tx.sender = Address::with_last_byte((role as u8) + 0x20);
                let index = cycle * 5 + role + 1;
                tx.hash = B256::left_padding_from(&index.to_be_bytes());
                tx.encoded = index.to_be_bytes().to_vec();
                tx.method = if role == 4 {
                    TransactionType::SpotBatchTake
                } else {
                    TransactionType::SpotBatch
                };
                all_txs.push(tx);
            }
        }
        let by_raw: std::collections::HashMap<String, B256> = all_txs
            .iter()
            .map(|tx| (format!("0x{}", hex::encode(&tx.encoded)), tx.hash))
            .collect();
        let by_raw = Arc::new(by_raw);
        let by_raw_mock = by_raw.clone();

        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                let body: serde_json::Value = serde_json::from_slice(&request.body).unwrap();
                let items = body.as_array().expect("JSON-RPC batch array");
                let resp: Vec<_> = items
                    .iter()
                    .map(|item| {
                        let raw = item["params"][0].as_str().unwrap();
                        let hash = by_raw_mock[raw];
                        serde_json::json!({
                            "jsonrpc": "2.0",
                            "id": item["id"],
                            "result": format!("{:?}", hash)
                        })
                    })
                    .collect();
                ResponseTemplate::new(200).set_body_json(resp)
            })
            .mount(&server)
            .await;

        let pools = super::super::judged::partition_presigned_by_sender(all_txs, 5);
        assert_eq!(pools.len(), 5);

        let tracker = Arc::new(LatencyTracker::new());
        let attempted = Arc::new(AtomicU32::new(0));
        let sent = Arc::new(AtomicU32::new(0));
        let errors = Arc::new(AtomicU32::new(0));
        let metrics = test_metrics();
        let start = Instant::now();

        let mut handles = Vec::new();
        for pool in pools {
            handles.push(tokio::spawn(run_partitioned_worker(
                make_submitter(&server.uri()),
                tracker.clone(),
                attempted.clone(),
                sent.clone(),
                errors.clone(),
                metrics.clone(),
                Duration::from_secs(5),
                10_000.0,
                start,
                pool,
                4,
                false,
                RollingTakerGate::for_mix(
                    Mix::OrderBookBatchSeeded(1),
                    &reqwest::Client::new(),
                    &[server.uri()],
                ),
            )));
        }
        for handle in handles {
            let output = handle.await.unwrap().unwrap();
            assert!(
                output.errors.is_empty(),
                "unexpected errors: {:?}",
                output.errors
            );
            assert_eq!(output.deadline_aborted, 0);
        }

        assert_eq!(attempted.load(Ordering::Acquire), 125);
        assert_eq!(sent.load(Ordering::Acquire), 125);
        assert_eq!(errors.load(Ordering::Acquire), 0);
    }

    #[derive(Clone, Copy)]
    enum TakerResult {
        Mined,
        Pending,
        Reverted,
        Rejected,
    }

    #[tokio::test]
    async fn partitioned_worker_waits_for_pending_taker_receipt_then_releases_credit() {
        run_taker_case(TakerResult::Mined).await;
    }

    #[tokio::test]
    async fn receipt_stall_aborts_only_unsent_transactions_and_invalidates_rolling_run() {
        run_taker_case(TakerResult::Pending).await;
    }

    #[tokio::test]
    async fn reverted_or_rejected_taker_stops_rolling_partition_without_resubmission() {
        run_taker_case(TakerResult::Reverted).await;
        run_taker_case(TakerResult::Rejected).await;
    }

    async fn run_taker_case(outcome: TakerResult) {
        let server = MockServer::start().await;
        // 8 cycles x 5 txs (4 SpotBatch + 1 SpotBatchTake per cycle) = 40 txs, rpc_batch=5.
        // active_skew_cycles_cap(5) = 4 + 2 = 6 cycles; cycles 6..7 require on-chain receipt credit.
        let mut txs = Vec::with_capacity(40);
        for cycle in 0..8u64 {
            for step in 0..5u64 {
                let idx = cycle * 5 + step;
                let mut tx = sample_signed_tx(cycle + 1);
                tx.sender = Address::with_last_byte((step as u8) + 1);
                tx.hash = B256::with_last_byte((idx as u8) + 1);
                tx.encoded = (idx as u32 + 1).to_be_bytes().to_vec();
                if step == 4 {
                    tx = receipts::tests::signed_taker(cycle, 1);
                } else {
                    tx.method = TransactionType::SpotBatch;
                }
                txs.push(tx);
            }
        }
        let by_raw: Arc<std::collections::HashMap<String, B256>> = Arc::new(
            txs.iter()
                .map(|tx| (format!("0x{}", hex::encode(&tx.encoded)), tx.hash))
                .collect(),
        );

        let mut logs = receipts::tests::logs(txs[4].sender, 1);
        if matches!(outcome, TakerResult::Rejected) {
            logs.truncate(1);
            let log = &mut logs[0];
            log["topics"][0] =
                serde_json::json!(crate::generators::orderbook_wire::ACTION_REJECTED_TOPIC);
            log["data"] = serde_json::json!(format!(
                "0x{:064x}{:064x}{:064x}{:064x}",
                1,
                U256::from_be_slice(txs[4].sender.as_slice()),
                9,
                0
            ));
        }
        let receipt_polls = Arc::new(AtomicU32::new(0));
        let polls = receipt_polls.clone();
        let sent_hashes = Arc::new(std::sync::Mutex::new(HashSet::new()));
        let observed = sent_hashes.clone();
        Mock::given(method("POST"))
            .respond_with(move |request: &Request| {
                use serde_json::{Value,json};
                let items:Vec<Value> = serde_json::from_slice(&request.body).unwrap();
                let read = items[0]["method"] == "eth_getTransactionReceipt";
                // Let six cycles fill the outstanding window and force a re-poll at its cap.
                let poll = if read {
                    let n=polls.fetch_add(1,Ordering::Relaxed);
                    if n >= 4 {assert_eq!(observed.lock().unwrap().len(),30);}
                    n
                } else {0};
                let replies:Vec<_>=items.iter().rev().map(|item|{
                    let result=if read {
                        if poll<5 || matches!(outcome,TakerResult::Pending) {Value::Null}
                        else {
                            let status=if matches!(outcome,TakerResult::Reverted) {"0x0"} else {"0x1"};
                            json!({"status":status,"transactionHash":item["params"][0],"blockNumber":"0x11","blockHash":B256::repeat_byte(0xab),"logs":logs})
                        }
                    } else {
                        assert_eq!(item["method"],"eth_sendRawTransaction");
                        let hash = by_raw[item["params"][0].as_str().unwrap()];
                        assert!(observed.lock().unwrap().insert(hash),"duplicate send");
                        json!(hash)
                    };
                    json!({"jsonrpc":"2.0","id":item["id"],"result":result})
                }).collect();
                ResponseTemplate::new(200).set_body_json(replies)
            }).mount(&server).await;
        let tracker = Arc::new(LatencyTracker::new());
        let attempted = Arc::new(AtomicU32::new(0));
        let sent = Arc::new(AtomicU32::new(0));
        let errors = Arc::new(AtomicU32::new(0));
        let output = run_partitioned_worker(
            make_submitter(&server.uri()),
            tracker,
            attempted.clone(),
            sent.clone(),
            errors.clone(),
            test_metrics(),
            if matches!(outcome, TakerResult::Pending) {
                Duration::from_millis(500)
            } else {
                Duration::from_secs(5)
            },
            10_000.0,
            Instant::now(),
            SignedPool::ready(txs),
            5,
            false,
            Some(RollingTakerGate {
                client: reqwest::Client::new(),
                read_urls: vec![server.uri()],
                expected_actions_per_take: 1,
            }),
        )
        .await
        .unwrap();

        assert!(
            receipt_polls.load(Ordering::Relaxed) >= 6,
            "expected receipt polling while pending"
        );
        let expected = match outcome {
            TakerResult::Mined => (40, 40, 0, 0),
            TakerResult::Pending => {
                let base = benchmark_validity(30, 30, 0, 30, 0);
                assert!(
                    !with_rolling_deadline(
                        base.clone(),
                        Mix::OrderBookBatch(1),
                        output.deadline_aborted
                    )
                    .0
                );
                assert_eq!(
                    with_rolling_deadline(
                        base.clone(),
                        Mix::OrderBookBatchSeeded(1),
                        output.deadline_aborted
                    ),
                    base
                );
                (30, 30, 0, 10)
            }
            TakerResult::Reverted | TakerResult::Rejected => {
                assert!(
                    output
                        .errors
                        .iter()
                        .any(|e| e.message.contains("taker receipt failure"))
                );
                (40, 30, 10, 0)
            }
        };
        assert_eq!(
            (
                attempted.load(Ordering::Acquire),
                sent.load(Ordering::Acquire),
                errors.load(Ordering::Acquire),
                output.deadline_aborted
            ),
            expected
        );
        assert_eq!(sent_hashes.lock().unwrap().len(), expected.1 as usize);
        assert_eq!(output.ambiguous_errors, 0);
    }
}
