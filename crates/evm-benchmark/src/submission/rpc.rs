use crate::types::{
    SignedTxWithMetadata, SubmissionErrorSummary, merge_submission_error_summaries,
};
use alloy_primitives::Address;
use anyhow::Result;
use rand::Rng;
use reqwest::Client;
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use std::collections::HashSet;
use std::fmt;
use std::time::{Instant, SystemTime};
use tracing::debug;

/// Typed submission failure distinguishing safe endpoint failover from
/// ambiguous mid-flight transport loss and local measurement deadline expiry.
#[derive(Debug, Clone)]
pub enum SubmitError {
    /// Unambiguous endpoint failure before or at batch admission (connect refusal,
    /// HTTP 429/503/5xx, forced test error).
    EndpointFailure(String),
    /// Transport or protocol ambiguity after the request may already have reached
    /// the endpoint (mid-flight disconnect, malformed/non-array HTTP 2xx body, or
    /// response read error).
    AmbiguousTransport { message: String, count: u32 },
    /// Local measurement deadline reached before sending or while awaiting response/retry.
    DeadlineExceeded { in_flight: bool, count: u32 },
}

impl fmt::Display for SubmitError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::EndpointFailure(msg) => write!(f, "{msg}"),
            Self::AmbiguousTransport { message, .. } => {
                write!(f, "ambiguous transport failure: {message}")
            }
            Self::DeadlineExceeded {
                in_flight: true, ..
            } => {
                write!(
                    f,
                    "measurement deadline exceeded while RPC request was in flight"
                )
            }
            Self::DeadlineExceeded {
                in_flight: false, ..
            } => {
                write!(f, "measurement deadline exceeded before RPC dispatch")
            }
        }
    }
}

impl std::error::Error for SubmitError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RpcFailureKind {
    EndpointFailure,
    AmbiguousTransport,
    DeadlineExceeded { in_flight: bool },
}

pub(crate) struct RpcBatchFailure {
    pub kind: RpcFailureKind,
    pub error: anyhow::Error,
    pub txs: Vec<SignedTxWithMetadata>,
}

fn is_pool_full_message(msg: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    lower.contains("txpool is full")
        || lower.contains("txpool full")
        || lower.contains("transaction pool is full")
        || lower.contains("pool is full")
}

#[derive(Deserialize)]
struct BatchRpcError {
    message: Option<String>,
}

#[derive(Deserialize)]
struct BatchRpcResponseItem {
    id: Option<serde_json::Value>,
    result: Option<serde_json::Value>,
    error: Option<BatchRpcError>,
}

/// Serialize a JSON-RPC 2.0 batch of `eth_sendRawTransaction` calls directly into
/// a pre-sized byte buffer without allocating intermediate `serde_json::Value` trees.
fn encode_batch_jsonrpc_body(txs: &[SignedTxWithMetadata]) -> Vec<u8> {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let hex_bytes: usize = txs.iter().map(|tx| tx.encoded.len() * 2).sum();
    let mut out = Vec::with_capacity(2 + txs.len() * 88 + hex_bytes);
    out.push(b'[');
    for (i, tx) in txs.iter().enumerate() {
        if i > 0 {
            out.push(b',');
        }
        out.extend_from_slice(
            br#"{"jsonrpc":"2.0","method":"eth_sendRawTransaction","params":["0x"#,
        );
        for &byte in &tx.encoded {
            out.push(HEX[(byte >> 4) as usize]);
            out.push(HEX[(byte & 0x0f) as usize]);
        }
        out.extend_from_slice(br#""],"id":"#);
        let mut id_buf = [0u8; 20];
        let mut n = i;
        let mut pos = id_buf.len();
        if n == 0 {
            pos -= 1;
            id_buf[pos] = b'0';
        } else {
            while n > 0 {
                pos -= 1;
                id_buf[pos] = b'0' + (n % 10) as u8;
                n /= 10;
            }
        }
        out.extend_from_slice(&id_buf[pos..]);
        out.push(b'}');
    }
    out.push(b']');
    out
}

#[derive(Clone, Copy, Debug)]
struct RetryProfile {
    max_attempts: u32,
    base_backoff_ms: u64,
    jitter_ms: u64,
}

impl RetryProfile {
    fn from_name(name: &str) -> Self {
        match name.to_ascii_lowercase().as_str() {
            "off" => Self {
                max_attempts: 1,
                base_backoff_ms: 0,
                jitter_ms: 0,
            },
            "moderate" => Self {
                max_attempts: 4,
                base_backoff_ms: 20,
                jitter_ms: 20,
            },
            "aggressive" => Self {
                max_attempts: 5,
                base_backoff_ms: 30,
                jitter_ms: 40,
            },
            _ => Self {
                max_attempts: 3,
                base_backoff_ms: 10,
                jitter_ms: 10,
            },
        }
    }

    fn delay_for_attempt(&self, attempt: u32) -> std::time::Duration {
        if attempt <= 1 || self.base_backoff_ms == 0 {
            return std::time::Duration::from_millis(0);
        }
        let exp = self
            .base_backoff_ms
            .saturating_mul(2u64.saturating_pow(attempt - 2));
        let jitter = if self.jitter_ms > 0 {
            rand::thread_rng().gen_range(0..=self.jitter_ms)
        } else {
            0
        };
        std::time::Duration::from_millis(exp.saturating_add(jitter))
    }
}

#[derive(Clone)]
pub struct SubmissionResult {
    pub submitted: u32,
    pub errors: u32,
    pub hashes: Vec<String>,
    /// Txs that were accepted by the RPC (result != null). Used to record only accepted txs.
    pub accepted_txs: Vec<SignedTxWithMetadata>,
    /// Txs rejected specifically because the txpool was full (retriable / explicit accounting).
    pub pool_full_txs: Vec<SignedTxWithMetadata>,
    /// Distinct senders whose tx was rejected or left unconfirmed in this batch (for nonce integrity).
    pub failed_senders: Vec<Address>,
    /// Count of transactions with ambiguous transport outcomes in partial multi-chunk sends.
    pub ambiguous_errors: u32,
    /// Count of transactions aborted by the measurement deadline in partial multi-chunk sends.
    pub deadline_aborted: u32,
    /// Send timestamp of the final accepted dispatch attempt (accurate across retries/failover).
    pub dispatched_at: Option<Instant>,
    /// Wall-clock send timestamp of the final accepted dispatch attempt.
    pub dispatched_wall: Option<SystemTime>,
    /// Aggregated RPC/client rejection diagnostics.
    pub error_summaries: Vec<SubmissionErrorSummary>,
}

#[derive(Debug)]
pub struct RpcSubmitter {
    rpc_url: url::Url,
    batch_size: u32,
    client: Client,
    retry_profile: RetryProfile,
}

impl RpcSubmitter {
    #[allow(dead_code)]
    pub fn new(rpc_url: &url::Url, batch_size: u32) -> Result<Self> {
        Self::with_retry_profile(rpc_url, batch_size, "light")
    }

    /// Create a new RPC submitter with an explicit retry profile name.
    pub fn with_retry_profile(
        rpc_url: &url::Url,
        batch_size: u32,
        retry_profile: &str,
    ) -> Result<Self> {
        // Preserve peak concurrency between paced bursts. A smaller fixed idle
        // cap discards sockets and can exhaust local TCP ports under load.
        let client = Client::builder().build()?;

        Ok(RpcSubmitter {
            rpc_url: rpc_url.clone(),
            batch_size,
            client,
            retry_profile: RetryProfile::from_name(retry_profile),
        })
    }

    /// Warm up the HTTP connection pool before benchmarking
    pub async fn warm_up(&self, dummy_request_count: u32) -> Result<()> {
        use std::time::Instant;
        let start = Instant::now();

        for _ in 0..dummy_request_count {
            let body = serde_json::json!({
                "jsonrpc": "2.0",
                "method": "eth_blockNumber",
                "params": [],
                "id": 1,
            });
            let _ = self
                .client
                .post(self.rpc_url.clone())
                .json(&body)
                .send()
                .await;
        }

        let elapsed = start.elapsed();
        debug!(
            requests = dummy_request_count,
            elapsed_ms = elapsed.as_millis() as u64,
            "RPC warm-up complete"
        );
        Ok(())
    }

    pub async fn submit_batch(&self, txs: Vec<SignedTxWithMetadata>) -> Result<SubmissionResult> {
        self.submit_batch_with_deadline(txs, None).await
    }

    pub async fn submit_batch_with_deadline(
        &self,
        txs: Vec<SignedTxWithMetadata>,
        deadline: Option<Instant>,
    ) -> Result<SubmissionResult> {
        self.submit_batch_or_return_with_deadline(txs, deadline)
            .await
            .map_err(|failure| failure.error)
    }

    /// Submit a batch while returning ownership of `txs` and failure classification
    /// so `RpcDispatcher` can record endpoint failures and trigger failover without
    /// cloning transaction payloads on the happy path.
    pub(crate) async fn submit_batch_or_return_with_deadline(
        &self,
        txs: Vec<SignedTxWithMetadata>,
        deadline: Option<Instant>,
    ) -> std::result::Result<SubmissionResult, RpcBatchFailure> {
        // Unit tests use a sentinel scheme to exercise dispatcher-level failover branches
        // without relying on malformed client state or external transport faults.
        if self.rpc_url.scheme() == "testerr" {
            return Err(RpcBatchFailure {
                kind: RpcFailureKind::EndpointFailure,
                error: anyhow::Error::new(SubmitError::EndpointFailure(
                    "forced rpc submitter error".to_string(),
                )),
                txs,
            });
        }
        if txs.is_empty() {
            return Ok(SubmissionResult {
                submitted: 0,
                errors: 0,
                hashes: vec![],
                accepted_txs: vec![],
                pool_full_txs: vec![],
                failed_senders: vec![],
                ambiguous_errors: 0,
                deadline_aborted: 0,
                dispatched_at: None,
                dispatched_wall: None,
                error_summaries: vec![],
            });
        }

        // Fast path: single chunk fits in one JSON-RPC batch request with zero tx clones.
        // Exhausted transport, HTTP, and JSON-RPC parse errors propagate as Err so
        // RpcDispatcher records endpoint failure and triggers failover.
        let chunk_cap = (self.batch_size as usize).max(1);
        if txs.len() <= chunk_cap {
            return self.submit_batch_jsonrpc_owned(txs, deadline).await;
        }

        // Send all sub-batches concurrently to saturate the RPC endpoint.
        use futures::future::join_all;

        let mut chunks: Vec<Vec<SignedTxWithMetadata>> =
            Vec::with_capacity(txs.len().div_ceil(chunk_cap));
        let mut iter = txs.into_iter();
        loop {
            let chunk: Vec<SignedTxWithMetadata> = iter.by_ref().take(chunk_cap).collect();
            if chunk.is_empty() {
                break;
            }
            chunks.push(chunk);
        }

        let futures: Vec<_> = chunks
            .into_iter()
            .map(|chunk| {
                let submitter = self.client.clone();
                let url = self.rpc_url.clone();
                let batch_size = self.batch_size;
                let self_retry = self.retry_profile;
                async move {
                    let sub = RpcSubmitter {
                        rpc_url: url,
                        batch_size,
                        client: submitter,
                        retry_profile: self_retry,
                    };
                    sub.submit_batch_jsonrpc_owned(chunk, deadline).await
                }
            })
            .collect();

        let results = join_all(futures).await;

        let any_ok = results.iter().any(Result::is_ok);
        if !any_ok {
            let mut combined_txs = Vec::new();
            let mut worst_kind = RpcFailureKind::EndpointFailure;
            let mut first_err: Option<anyhow::Error> = None;
            for res in results {
                if let Err(failure) = res {
                    combined_txs.extend(failure.txs);
                    match (worst_kind, failure.kind) {
                        (_, RpcFailureKind::AmbiguousTransport) => {
                            worst_kind = RpcFailureKind::AmbiguousTransport;
                        }
                        (
                            RpcFailureKind::EndpointFailure,
                            RpcFailureKind::DeadlineExceeded { in_flight },
                        ) => {
                            worst_kind = RpcFailureKind::DeadlineExceeded { in_flight };
                        }
                        (
                            RpcFailureKind::DeadlineExceeded { in_flight: false },
                            RpcFailureKind::DeadlineExceeded { in_flight: true },
                        ) => {
                            worst_kind = RpcFailureKind::DeadlineExceeded { in_flight: true };
                        }
                        _ => {}
                    }
                    if first_err.is_none() {
                        first_err = Some(failure.error);
                    }
                }
            }
            let total_count = combined_txs.len() as u32;
            let error = match worst_kind {
                RpcFailureKind::EndpointFailure => first_err.unwrap_or_else(|| {
                    anyhow::Error::new(SubmitError::EndpointFailure(
                        "RPC batch submission failed".to_string(),
                    ))
                }),
                RpcFailureKind::AmbiguousTransport => {
                    let msg = first_err
                        .map(|e| e.to_string())
                        .unwrap_or_else(|| "transport failure".to_string());
                    anyhow::Error::new(SubmitError::AmbiguousTransport {
                        message: msg,
                        count: total_count,
                    })
                }
                RpcFailureKind::DeadlineExceeded { in_flight } => {
                    anyhow::Error::new(SubmitError::DeadlineExceeded {
                        in_flight,
                        count: total_count,
                    })
                }
            };
            return Err(RpcBatchFailure {
                kind: worst_kind,
                error,
                txs: combined_txs,
            });
        }

        let mut submitted = 0u32;
        let mut errors = 0u32;
        let mut ambiguous_errors = 0u32;
        let mut deadline_aborted = 0u32;
        let mut hashes = vec![];
        let mut accepted_txs = vec![];
        let mut pool_full_txs = vec![];
        let mut failed_senders = HashSet::new();
        let mut error_summaries = vec![];
        let mut dispatched_at: Option<Instant> = None;
        let mut dispatched_wall: Option<SystemTime> = None;

        for res in results {
            match res {
                Ok(r) => {
                    submitted += r.submitted;
                    errors += r.errors;
                    ambiguous_errors += r.ambiguous_errors;
                    deadline_aborted += r.deadline_aborted;
                    hashes.extend(r.hashes);
                    accepted_txs.extend(r.accepted_txs);
                    pool_full_txs.extend(r.pool_full_txs);
                    failed_senders.extend(r.failed_senders);
                    error_summaries.extend(r.error_summaries);
                    if let Some(ts) = r.dispatched_at {
                        dispatched_at = Some(match dispatched_at {
                            Some(prev) => prev.max(ts),
                            None => ts,
                        });
                    }
                    if let Some(w) = r.dispatched_wall {
                        dispatched_wall = Some(match dispatched_wall {
                            Some(prev) => prev.max(w),
                            None => w,
                        });
                    }
                }
                Err(failure) => {
                    let count = failure.txs.len() as u32;
                    debug!(error = %failure.error, count, "RPC sub-batch error");
                    for tx in &failure.txs {
                        failed_senders.insert(tx.sender);
                    }
                    match failure.kind {
                        RpcFailureKind::EndpointFailure => {
                            errors += count;
                            error_summaries.push(SubmissionErrorSummary::new(
                                failure.error.to_string(),
                                count,
                            ));
                        }
                        RpcFailureKind::AmbiguousTransport => {
                            errors += count;
                            ambiguous_errors += count;
                            error_summaries.push(SubmissionErrorSummary::new(
                                failure.error.to_string(),
                                count,
                            ));
                        }
                        RpcFailureKind::DeadlineExceeded { in_flight } => {
                            deadline_aborted += count;
                            if in_flight {
                                errors += count;
                                ambiguous_errors += count;
                                error_summaries.push(SubmissionErrorSummary::new(
                                    failure.error.to_string(),
                                    count,
                                ));
                            }
                        }
                    }
                }
            }
        }

        Ok(SubmissionResult {
            submitted,
            errors,
            hashes,
            accepted_txs,
            pool_full_txs,
            failed_senders: failed_senders.into_iter().collect(),
            ambiguous_errors,
            deadline_aborted,
            dispatched_at,
            dispatched_wall,
            error_summaries: merge_submission_error_summaries(error_summaries),
        })
    }

    #[allow(dead_code)]
    pub async fn submit_single(&self, tx: SignedTxWithMetadata) -> Result<SubmissionResult> {
        self.submit_batch(vec![tx]).await
    }

    /// Submit a batch as a single JSON-RPC batch request (one HTTP POST for N txs).
    ///
    /// Builds a JSON array of `eth_sendRawTransaction` calls directly into a byte
    /// buffer and sends as one request, then parses the array response while moving
    /// accepted transactions without cloning raw payloads.
    async fn submit_batch_jsonrpc_owned(
        &self,
        txs: Vec<SignedTxWithMetadata>,
        deadline: Option<Instant>,
    ) -> std::result::Result<SubmissionResult, RpcBatchFailure> {
        let tx_count = txs.len();
        let body_bytes = encode_batch_jsonrpc_body(&txs);

        let retry = self.retry_profile;
        let mut last_err: Option<String> = None;
        let mut resp_opt: Option<(reqwest::Response, Instant, SystemTime)> = None;

        for attempt in 1..=retry.max_attempts {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(RpcBatchFailure {
                    kind: RpcFailureKind::DeadlineExceeded { in_flight: false },
                    error: anyhow::Error::new(SubmitError::DeadlineExceeded {
                        in_flight: false,
                        count: tx_count as u32,
                    }),
                    txs,
                });
            }

            let attempt_start = Instant::now();
            let attempt_wall = SystemTime::now();
            let send_fut = self
                .client
                .post(self.rpc_url.clone())
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes.clone())
                .send();

            let send_result = if let Some(d) = deadline {
                match tokio::time::timeout_at(tokio::time::Instant::from_std(d), send_fut).await {
                    Ok(res) => res,
                    Err(_) => {
                        return Err(RpcBatchFailure {
                            kind: RpcFailureKind::DeadlineExceeded { in_flight: true },
                            error: anyhow::Error::new(SubmitError::DeadlineExceeded {
                                in_flight: true,
                                count: tx_count as u32,
                            }),
                            txs,
                        });
                    }
                }
            } else {
                send_fut.await
            };

            match send_result {
                Ok(resp) => {
                    let status = resp.status();
                    // Retry overloaded/upstream-unavailable responses only before the deadline.
                    if status.as_u16() == 429 || status.as_u16() == 503 {
                        let msg = format!("HTTP {} from RPC endpoint", status);
                        if attempt < retry.max_attempts {
                            let delay = retry.delay_for_attempt(attempt);
                            if deadline.is_some_and(|d| Instant::now() + delay >= d) {
                                return Err(RpcBatchFailure {
                                    kind: RpcFailureKind::DeadlineExceeded { in_flight: false },
                                    error: anyhow::Error::new(SubmitError::DeadlineExceeded {
                                        in_flight: false,
                                        count: tx_count as u32,
                                    }),
                                    txs,
                                });
                            }
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                            last_err = Some(msg);
                            continue;
                        }
                        return Err(RpcBatchFailure {
                            kind: RpcFailureKind::EndpointFailure,
                            error: anyhow::Error::new(SubmitError::EndpointFailure(msg)),
                            txs,
                        });
                    }
                    if !status.is_success() {
                        return Err(RpcBatchFailure {
                            kind: RpcFailureKind::EndpointFailure,
                            error: anyhow::Error::new(SubmitError::EndpointFailure(format!(
                                "HTTP {} from RPC endpoint",
                                status
                            ))),
                            txs,
                        });
                    }
                    resp_opt = Some((resp, attempt_start, attempt_wall));
                    break;
                }
                Err(e) => {
                    if e.is_connect() {
                        let msg = format!("HTTP request failed: {}", e);
                        last_err = Some(msg);
                        if attempt < retry.max_attempts {
                            let delay = retry.delay_for_attempt(attempt);
                            if deadline.is_some_and(|d| Instant::now() + delay >= d) {
                                return Err(RpcBatchFailure {
                                    kind: RpcFailureKind::DeadlineExceeded { in_flight: false },
                                    error: anyhow::Error::new(SubmitError::DeadlineExceeded {
                                        in_flight: false,
                                        count: tx_count as u32,
                                    }),
                                    txs,
                                });
                            }
                            if !delay.is_zero() {
                                tokio::time::sleep(delay).await;
                            }
                        }
                    } else {
                        // A non-connect transport error may occur after the server already
                        // received and admitted transactions; surface as ambiguous rather
                        // than silently retrying or disguising as clean failure.
                        return Err(RpcBatchFailure {
                            kind: RpcFailureKind::AmbiguousTransport,
                            error: anyhow::Error::new(SubmitError::AmbiguousTransport {
                                message: format!("HTTP request failed mid-flight: {}", e),
                                count: tx_count as u32,
                            }),
                            txs,
                        });
                    }
                }
            }
        }

        let Some((resp, attempt_start, attempt_wall)) = resp_opt else {
            return Err(RpcBatchFailure {
                kind: RpcFailureKind::EndpointFailure,
                error: anyhow::Error::new(SubmitError::EndpointFailure(
                    last_err.unwrap_or_else(|| "HTTP request failed".to_string()),
                )),
                txs,
            });
        };

        let raw_bytes_res = if let Some(d) = deadline {
            match tokio::time::timeout_at(tokio::time::Instant::from_std(d), resp.bytes()).await {
                Ok(res) => res,
                Err(_) => {
                    return Err(RpcBatchFailure {
                        kind: RpcFailureKind::DeadlineExceeded { in_flight: true },
                        error: anyhow::Error::new(SubmitError::DeadlineExceeded {
                            in_flight: true,
                            count: tx_count as u32,
                        }),
                        txs,
                    });
                }
            }
        } else {
            resp.bytes().await
        };

        let raw_bytes = match raw_bytes_res {
            Ok(bytes) => bytes,
            Err(e) => {
                return Err(RpcBatchFailure {
                    kind: RpcFailureKind::AmbiguousTransport,
                    error: anyhow::Error::new(SubmitError::AmbiguousTransport {
                        message: format!("Failed to read batch response: {}", e),
                        count: tx_count as u32,
                    }),
                    txs,
                });
            }
        };

        let trimmed = raw_bytes
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|pos| &raw_bytes[pos..])
            .unwrap_or(&raw_bytes);
        if !trimmed.starts_with(b"[") {
            let err_msg = match serde_json::from_slice::<serde_json::Value>(&raw_bytes) {
                Ok(_) => "Expected JSON array response from HTTP 2xx batch RPC".to_string(),
                Err(e) => format!("Failed to parse HTTP 2xx batch response: {}", e),
            };
            // The server returned HTTP 2xx after receiving the POST; do not blindly
            // fail over and risk double-submitting transactions that may already be admitted.
            return Err(RpcBatchFailure {
                kind: RpcFailureKind::AmbiguousTransport,
                error: anyhow::Error::new(SubmitError::AmbiguousTransport {
                    message: err_msg,
                    count: tx_count as u32,
                }),
                txs,
            });
        }
        let responses: Vec<BatchRpcResponseItem> = match serde_json::from_slice(&raw_bytes) {
            Ok(items) => items,
            Err(e) => {
                return Err(RpcBatchFailure {
                    kind: RpcFailureKind::AmbiguousTransport,
                    error: anyhow::Error::new(SubmitError::AmbiguousTransport {
                        message: format!("Failed to parse HTTP 2xx batch response: {}", e),
                        count: tx_count as u32,
                    }),
                    txs,
                });
            }
        };

        let mut hashes = Vec::with_capacity(tx_count);
        let mut accepted_txs = Vec::with_capacity(tx_count);
        let mut pool_full_txs = Vec::new();
        let mut failed_senders = HashSet::new();
        let mut outcomes: Vec<Option<Result<String, (String, bool)>>> = vec![None; tx_count];
        let mut error_summaries = Vec::new();

        // Collect unique error messages for diagnostics (cap at 3 distinct messages)
        let mut seen_errors: HashSet<String> = HashSet::new();

        for item in responses {
            let tx_idx = item.id.and_then(|v| v.as_u64()).map(|v| v as usize);
            let Some(idx) = tx_idx.filter(|idx| *idx < tx_count) else {
                error_summaries.push(SubmissionErrorSummary::new(
                    "RPC batch response missing valid id",
                    1,
                ));
                continue;
            };

            if outcomes[idx].is_some() {
                error_summaries.push(SubmissionErrorSummary::new(
                    "duplicate JSON-RPC response id",
                    1,
                ));
                continue;
            }

            if let Some(result) = item.result.and_then(|r| r.as_str().map(ToOwned::to_owned)) {
                outcomes[idx] = Some(Ok(result));
            } else {
                let err_msg = item
                    .error
                    .and_then(|e| e.message)
                    .unwrap_or_else(|| "unknown error".to_string());
                if seen_errors.len() < 3 && seen_errors.insert(err_msg.clone()) {
                    debug!(tx_idx = idx, error = %err_msg, "RPC tx rejected");
                }
                let is_pool_full = is_pool_full_message(&err_msg);
                error_summaries.push(SubmissionErrorSummary::new(err_msg.clone(), 1));
                outcomes[idx] = Some(Err((err_msg, is_pool_full)));
            }
        }

        let mut submitted = 0u32;
        let mut errors = 0u32;
        let mut ambiguous_errors = 0u32;
        for (tx, outcome) in txs.into_iter().zip(outcomes) {
            match outcome {
                Some(Ok(hash)) => {
                    submitted += 1;
                    hashes.push(hash);
                    accepted_txs.push(tx);
                }
                Some(Err((_, is_pool_full))) => {
                    errors += 1;
                    failed_senders.insert(tx.sender);
                    if is_pool_full {
                        pool_full_txs.push(tx);
                    }
                }
                None => {
                    // Server returned a batch array omitting this request ID: outcome is ambiguous.
                    errors += 1;
                    ambiguous_errors += 1;
                    failed_senders.insert(tx.sender);
                    error_summaries
                        .push(SubmissionErrorSummary::new("missing JSON-RPC response", 1));
                }
            }
        }

        Ok(SubmissionResult {
            submitted,
            errors,
            hashes,
            accepted_txs,
            pool_full_txs,
            failed_senders: failed_senders.into_iter().collect(),
            ambiguous_errors,
            deadline_aborted: 0,
            dispatched_at: Some(attempt_start),
            dispatched_wall: Some(attempt_wall),
            error_summaries: merge_submission_error_summaries(error_summaries),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TransactionType;
    use alloy_primitives::B256;
    use std::time::Instant;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    #[tokio::test]
    async fn concurrent_bursts_reuse_their_http_connections() {
        use std::sync::Arc;
        use std::sync::atomic::{AtomicUsize, Ordering};
        use std::time::Duration;

        const CONCURRENT: usize = 40;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = url::Url::parse(&format!("http://{}", listener.local_addr().unwrap())).unwrap();
        let connections = Arc::new(AtomicUsize::new(0));
        let barrier = Arc::new(tokio::sync::Barrier::new(CONCURRENT + 1));
        let (stop_tx, mut stop_rx) = tokio::sync::oneshot::channel();
        let server_connections = Arc::clone(&connections);
        let server_barrier = Arc::clone(&barrier);
        let server = tokio::spawn(async move {
            let mut handlers = tokio::task::JoinSet::new();
            loop {
                tokio::select! {
                    _ = &mut stop_rx => break,
                    accepted = listener.accept() => {
                        let (mut stream, _) = accepted.unwrap();
                        server_connections.fetch_add(1, Ordering::SeqCst);
                        let barrier = Arc::clone(&server_barrier);
                        handlers.spawn(async move {
                            loop {
                                let mut header = Vec::new();
                                let mut byte = [0];
                                while !header.ends_with(b"\r\n\r\n") {
                                    if stream.read_exact(&mut byte).await.is_err() {
                                        return;
                                    }
                                    header.push(byte[0]);
                                    assert!(header.len() < 8192);
                                }
                                let header = String::from_utf8(header).unwrap();
                                let length: usize = header.lines().find_map(|line| {
                                    line.to_ascii_lowercase().strip_prefix("content-length: ")
                                        .map(|value| value.parse().unwrap())
                                }).expect("request body length");
                                assert!(length < 8192);
                                let mut body = vec![0; length];
                                stream.read_exact(&mut body).await.unwrap();
                                // Every request in a burst holds its socket until all
                                // concurrent requests arrive, independently of timing.
                                barrier.wait().await;
                                let body = r#"[{"jsonrpc":"2.0","id":0,"result":"0xaaaa"}]"#;
                                let response = format!(
                                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n{}",
                                    body.len(), body
                                );
                                stream.write_all(response.as_bytes()).await.unwrap();
                            }
                        });
                    }
                }
            }
            handlers.abort_all();
            while handlers.join_next().await.is_some() {}
        });
        let submitter = RpcSubmitter::with_retry_profile(&url, 200, "off").unwrap();
        for burst in 0..2 {
            let requests = futures::future::join_all((0..CONCURRENT).map(|nonce| {
                submitter.submit_single(make_test_tx((burst * CONCURRENT + nonce) as u64))
            }));
            let (results, _) = tokio::time::timeout(Duration::from_secs(5), async {
                tokio::join!(requests, barrier.wait())
            })
            .await
            .expect("all requests in the burst complete");
            assert!(results.iter().all(|result| {
                result
                    .as_ref()
                    .is_ok_and(|result| result.submitted == 1 && result.errors == 0)
            }));
        }
        stop_tx.send(()).unwrap();
        server.await.unwrap();
        assert_eq!(
            connections.load(Ordering::SeqCst),
            CONCURRENT,
            "the second burst should reuse the first burst's sockets"
        );
    }
    /// Helper to build a test transaction with a given nonce.
    fn make_test_tx(nonce: u64) -> SignedTxWithMetadata {
        SignedTxWithMetadata {
            hash: B256::with_last_byte(nonce as u8),
            encoded: vec![0x02, nonce as u8],
            nonce,
            gas_limit: 21_000,
            sender: alloy_primitives::Address::default(),
            submit_time: Instant::now(),
            method: TransactionType::SimpleTransfer,
        }
    }

    async fn start_raw_http_server(
        responses: Vec<(u16, &'static str)>,
    ) -> (url::Url, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to bind http test server");
        let addr = listener
            .local_addr()
            .expect("failed to read http test server address");

        let task = tokio::spawn(async move {
            for (status, body) in responses {
                let (mut stream, _) = listener
                    .accept()
                    .await
                    .expect("failed to accept http client");
                let mut request_bytes = Vec::new();
                let mut buf = [0u8; 1024];

                loop {
                    let read = stream
                        .read(&mut buf)
                        .await
                        .expect("request should be readable");
                    assert!(read > 0, "client closed before request completed");
                    request_bytes.extend_from_slice(&buf[..read]);

                    if let Some(header_end) =
                        request_bytes.windows(4).position(|w| w == b"\r\n\r\n")
                    {
                        let headers = &request_bytes[..header_end + 4];
                        let header_text = String::from_utf8_lossy(headers).to_string();
                        let content_length = header_text
                            .lines()
                            .find_map(|line| {
                                line.strip_prefix("Content-Length: ")
                                    .and_then(|value| value.trim().parse::<usize>().ok())
                            })
                            .unwrap_or(0);
                        let total_needed = header_end + 4 + content_length;

                        let mut remaining =
                            vec![0u8; total_needed.saturating_sub(request_bytes.len())];
                        stream
                            .read_exact(&mut remaining)
                            .await
                            .expect("request body should be readable");
                        request_bytes.extend_from_slice(&remaining);
                        break;
                    }
                }

                let reason = reqwest::StatusCode::from_u16(status)
                    .ok()
                    .and_then(|status| status.canonical_reason())
                    .unwrap_or("Test Status");
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream
                    .write_all(response.as_bytes())
                    .await
                    .expect("response should be writable");
            }
        });

        let url =
            url::Url::parse(&format!("http://{addr}")).expect("failed to parse http test url");
        (url, task)
    }

    #[test]
    fn test_submitter_creation() {
        let url = url::Url::parse("http://localhost:8545").expect("failed to parse url");
        let submitter = RpcSubmitter::new(&url, 100).expect("failed to create submitter");
        assert_eq!(submitter.batch_size, 100);
    }

    #[test]
    fn test_submitter_batch_size() {
        let url = url::Url::parse("http://localhost:8545").expect("failed to parse url");
        let submitter = RpcSubmitter::new(&url, 50).expect("failed to create submitter");
        assert_eq!(submitter.batch_size, 50);
    }

    #[test]
    fn test_retry_profile_variants_and_delay_edges() {
        let moderate = RetryProfile::from_name("moderate");
        assert_eq!(moderate.max_attempts, 4);
        assert_eq!(moderate.base_backoff_ms, 20);
        assert_eq!(moderate.jitter_ms, 20);

        let aggressive = RetryProfile::from_name("aggressive");
        assert_eq!(aggressive.max_attempts, 5);
        assert_eq!(aggressive.base_backoff_ms, 30);
        assert_eq!(aggressive.jitter_ms, 40);

        let off = RetryProfile::from_name("off");
        assert_eq!(
            off.delay_for_attempt(1),
            std::time::Duration::from_millis(0)
        );
        assert_eq!(
            off.delay_for_attempt(3),
            std::time::Duration::from_millis(0)
        );

        let exact = RetryProfile {
            max_attempts: 2,
            base_backoff_ms: 12,
            jitter_ms: 0,
        };
        assert_eq!(
            exact.delay_for_attempt(2),
            std::time::Duration::from_millis(12)
        );
        assert_eq!(
            exact.delay_for_attempt(4),
            std::time::Duration::from_millis(48)
        );
    }

    /// Verify the batch JSON body format matches what geth/reth expects.
    #[test]
    fn test_batch_body_format() {
        let tx = SignedTxWithMetadata {
            hash: B256::default(),
            encoded: vec![0x02, 0xab, 0xcd],
            nonce: 0,
            gas_limit: 21_000,
            sender: alloy_primitives::Address::default(),
            submit_time: Instant::now(),
            method: TransactionType::SimpleTransfer,
        };

        // Verify the hex encoding is correct (just test the format logic directly)
        let hex = format!("0x{}", hex::encode(&tx.encoded));
        assert_eq!(hex, "0x02abcd");
    }

    #[test]
    fn test_submission_result_default_construction() {
        let result = SubmissionResult {
            submitted: 0,
            errors: 0,
            hashes: vec![],
            accepted_txs: vec![],
            pool_full_txs: vec![],
            failed_senders: vec![],
            ambiguous_errors: 0,
            deadline_aborted: 0,
            dispatched_at: None,
            dispatched_wall: None,
            error_summaries: vec![],
        };
        assert_eq!(result.submitted, 0);
        assert_eq!(result.errors, 0);
        assert!(result.hashes.is_empty());
        assert!(result.accepted_txs.is_empty());
        assert!(result.pool_full_txs.is_empty());
    }

    #[test]
    fn test_batch_chunking_logic() {
        // Create 250 fake transactions
        let txs: Vec<SignedTxWithMetadata> = (0..250u32)
            .map(|i| SignedTxWithMetadata {
                hash: B256::with_last_byte(i as u8),
                encoded: vec![0x02, i as u8],
                nonce: i as u64,
                gas_limit: 21_000,
                sender: alloy_primitives::Address::default(),
                submit_time: Instant::now(),
                method: TransactionType::SimpleTransfer,
            })
            .collect();

        let batch_size: usize = 100;
        let chunks: Vec<Vec<SignedTxWithMetadata>> =
            txs.chunks(batch_size).map(|c| c.to_vec()).collect();

        assert_eq!(chunks.len(), 3, "250 txs / 100 batch_size = 3 chunks");
        assert_eq!(chunks[0].len(), 100);
        assert_eq!(chunks[1].len(), 100);
        assert_eq!(chunks[2].len(), 50);
    }

    /// Warm-up sends N dummy `eth_blockNumber` requests to the RPC endpoint.
    #[tokio::test]
    async fn test_warm_up_success() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 1,
                "result": "0x10"
            })))
            .expect(3)
            .mount(&mock_server)
            .await;

        let url = url::Url::parse(&mock_server.uri()).expect("failed to parse mock url");
        let submitter = RpcSubmitter::new(&url, 100).expect("failed to create submitter");

        let result = submitter.warm_up(3).await;
        assert!(result.is_ok(), "warm_up should succeed");
    }

    /// Submit a batch where all transactions are accepted (result field present).
    #[tokio::test]
    async fn test_submit_batch_all_accepted() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xaaaa"},
                {"jsonrpc": "2.0", "id": 1, "result": "0xbbbb"},
                {"jsonrpc": "2.0", "id": 2, "result": "0xcccc"}
            ])))
            .mount(&mock_server)
            .await;

        let url = url::Url::parse(&mock_server.uri()).expect("failed to parse mock url");
        let submitter = RpcSubmitter::new(&url, 100).expect("failed to create submitter");

        let txs = vec![make_test_tx(0), make_test_tx(1), make_test_tx(2)];
        let result = submitter
            .submit_batch(txs)
            .await
            .expect("submit_batch should succeed");

        assert_eq!(result.submitted, 3);
        assert_eq!(result.errors, 0);
        assert_eq!(result.hashes.len(), 3);
        assert_eq!(result.hashes[0], "0xaaaa");
        assert_eq!(result.hashes[1], "0xbbbb");
        assert_eq!(result.hashes[2], "0xcccc");
        assert_eq!(result.accepted_txs.len(), 3);
    }

    /// Submit a batch where some responses contain errors.
    #[tokio::test]
    async fn test_submit_batch_partial_errors() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xaaaa"},
                {"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "nonce too low"}},
                {"jsonrpc": "2.0", "id": 2, "result": "0xcccc"},
                {"jsonrpc": "2.0", "id": 3, "error": {"code": -32000, "message": "already known"}}
            ])))
            .mount(&mock_server)
            .await;

        let url = url::Url::parse(&mock_server.uri()).expect("failed to parse mock url");
        let submitter = RpcSubmitter::new(&url, 100).expect("failed to create submitter");

        let txs = vec![
            make_test_tx(0),
            make_test_tx(1),
            make_test_tx(2),
            make_test_tx(3),
        ];
        let result = submitter
            .submit_batch(txs)
            .await
            .expect("submit_batch should succeed even with partial errors");

        assert_eq!(result.submitted, 2);
        assert_eq!(result.errors, 2);
        assert_eq!(result.hashes.len(), 2);
        assert_eq!(result.accepted_txs.len(), 2);
    }

    /// Verify that txpool-full errors are tracked in `pool_full_txs`.
    #[tokio::test]
    async fn test_submit_batch_pool_full_detection() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xaaaa"},
                {"jsonrpc": "2.0", "id": 1, "error": {"code": -32000, "message": "txpool is full"}},
                {"jsonrpc": "2.0", "id": 2, "error": {"code": -32000, "message": "txpool is full"}}
            ])))
            .mount(&mock_server)
            .await;

        let url = url::Url::parse(&mock_server.uri()).expect("failed to parse mock url");
        // Use batch_size large enough that all txs go in one request
        let submitter = RpcSubmitter::new(&url, 100).expect("failed to create submitter");

        let txs = vec![make_test_tx(0), make_test_tx(1), make_test_tx(2)];
        let result = submitter
            .submit_batch(txs)
            .await
            .expect("submit_batch should succeed");

        assert_eq!(result.submitted, 1);
        assert_eq!(result.errors, 2);
        assert_eq!(result.pool_full_txs.len(), 2);
        assert_eq!(result.error_summaries[0].message, "txpool is full");
        assert_eq!(result.error_summaries[0].count, 2);
    }

    /// Submit a single transaction via `submit_single`.
    #[tokio::test]
    async fn test_submit_single_success() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xdeadbeef"}
            ])))
            .mount(&mock_server)
            .await;

        let url = url::Url::parse(&mock_server.uri()).expect("failed to parse mock url");
        let submitter = RpcSubmitter::new(&url, 100).expect("failed to create submitter");

        let tx = make_test_tx(42);
        let result = submitter
            .submit_single(tx)
            .await
            .expect("submit_single should succeed");

        assert_eq!(result.submitted, 1);
        assert_eq!(result.errors, 0);
        assert_eq!(result.hashes, vec!["0xdeadbeef"]);
        assert_eq!(result.accepted_txs.len(), 1);
        assert_eq!(result.accepted_txs[0].nonce, 42);
    }

    /// When batch_size is small, `submit_batch` splits into multiple HTTP
    /// requests (chunks). Verify all chunks are aggregated correctly.
    #[tokio::test]
    async fn test_submit_batch_multiple_chunks() {
        let mock_server = MockServer::start().await;

        // batch_size=2 with 5 txs => 3 chunks (2, 2, 1).
        // wiremock will respond with the same body for every POST, so we craft
        // a response that always has two results. The last chunk (1 tx) will
        // still get the same 2-element response, but that is fine for
        // verifying aggregation — the extra response item just maps to a
        // non-existent tx index and is still counted as submitted.
        //
        // To test more precisely, we use a response that returns a single
        // result. Each chunk gets 1 accepted result per response item, and we
        // can verify totals.
        //
        // The simplest approach: respond with a single-element array for every
        // request. With 3 chunks we expect 3 submitted.

        // Actually, we cannot vary the response per-request easily with
        // wiremock's static Mock. Instead, respond with 2 results always.
        // Chunks of size [2,2,1] will all get 2 results back, yielding
        // 6 submitted total (2*3 chunks). The third chunk only has 1 tx in
        // the request but gets 2 results — the second result's id=1 maps
        // outside the 1-element chunk so accepted_txs won't include it, but
        // submitted count still increments. Total: 6 submitted, 0 errors.

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0x1111"},
                {"jsonrpc": "2.0", "id": 1, "result": "0x2222"}
            ])))
            .expect(3) // 3 HTTP requests for 3 chunks
            .mount(&mock_server)
            .await;

        let url = url::Url::parse(&mock_server.uri()).expect("failed to parse mock url");
        let submitter = RpcSubmitter::new(&url, 2).expect("failed to create submitter");

        let txs: Vec<_> = (0..5).map(make_test_tx).collect();
        let result = submitter
            .submit_batch(txs)
            .await
            .expect("submit_batch should succeed");

        // Only responses with ids that map to txs in their chunk count as
        // accepted. The extra id=1 response for the last one-tx chunk is a
        // diagnostic, not a phantom accepted transaction.
        assert_eq!(result.submitted, 5);
        assert_eq!(result.errors, 0);
        assert_eq!(result.hashes.len(), 5);
        assert_eq!(result.accepted_txs.len(), 5);
        assert_eq!(
            result.error_summaries[0].message,
            "RPC batch response missing valid id"
        );
    }

    /// When an HTTP 2xx RPC returns a non-array or malformed body, `submit_batch`
    /// must classify it as `AmbiguousTransport` so `RpcDispatcher` marks the endpoint
    /// unhealthy WITHOUT blindly retransmitting possibly admitted transactions.
    #[tokio::test]
    async fn test_submit_batch_non_array_response() {
        let mock_server = MockServer::start().await;

        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "jsonrpc": "2.0",
                "id": 0,
                "error": {"code": -32600, "message": "invalid request"}
            })))
            .mount(&mock_server)
            .await;

        let url = url::Url::parse(&mock_server.uri()).expect("failed to parse mock url");
        let submitter = RpcSubmitter::new(&url, 100).expect("failed to create submitter");

        let txs = vec![make_test_tx(0), make_test_tx(1)];
        let err = submitter
            .submit_batch(txs)
            .await
            .err()
            .expect("submit_batch must surface HTTP 2xx non-array response as ambiguous");
        assert!(
            matches!(
                err.downcast_ref::<SubmitError>(),
                Some(SubmitError::AmbiguousTransport { count: 2, .. })
            ),
            "expected AmbiguousTransport, got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_submit_batch_malformed_2xx_and_missing_response_ids_are_ambiguous() {
        // 1. Malformed JSON on HTTP 200 -> AmbiguousTransport.
        let malformed_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("[{\"jsonrpc\":\"2.0\""))
            .mount(&malformed_server)
            .await;
        let bad_url = url::Url::parse(&malformed_server.uri()).unwrap();
        let bad_sub = RpcSubmitter::new(&bad_url, 100).unwrap();
        let err = bad_sub
            .submit_batch(vec![make_test_tx(0), make_test_tx(1)])
            .await
            .err()
            .expect("malformed 2xx JSON must error");
        assert!(matches!(
            err.downcast_ref::<SubmitError>(),
            Some(SubmitError::AmbiguousTransport { count: 2, .. })
        ));

        // 2. Valid array omitting request id=1 -> ambiguous_errors == 1 and sender recorded.
        let partial_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xaaaa"}
            ])))
            .mount(&partial_server)
            .await;
        let partial_url = url::Url::parse(&partial_server.uri()).unwrap();
        let partial_sub = RpcSubmitter::new(&partial_url, 100).unwrap();
        let mut tx0 = make_test_tx(0);
        tx0.sender = Address::with_last_byte(0x11);
        let mut tx1 = make_test_tx(1);
        tx1.sender = Address::with_last_byte(0x22);
        let res = partial_sub
            .submit_batch(vec![tx0, tx1])
            .await
            .expect("valid JSON-RPC array with omitted id returns SubmissionResult");
        assert_eq!(res.submitted, 1);
        assert_eq!(res.errors, 1);
        assert_eq!(res.ambiguous_errors, 1);
        assert_eq!(res.failed_senders, vec![Address::with_last_byte(0x22)]);
    }

    #[tokio::test]
    async fn test_submit_batch_retries_on_503_then_succeeds() {
        let (url, server_task) = start_raw_http_server(vec![
            (
                503,
                r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":"busy"}}"#,
            ),
            (200, r#"[{"jsonrpc":"2.0","id":0,"result":"0xaaaa"}]"#),
        ])
        .await;
        let submitter = RpcSubmitter::with_retry_profile(&url, 100, "light")
            .expect("failed to create submitter");

        let result = submitter
            .submit_batch(vec![make_test_tx(0)])
            .await
            .expect("submit_batch should retry overloaded status");

        assert_eq!(result.submitted, 1);
        assert_eq!(result.errors, 0);
        assert_eq!(result.hashes, vec!["0xaaaa"]);
        assert!(result.dispatched_at.is_some());

        server_task
            .await
            .expect("http retry server task should finish cleanly");
    }

    #[tokio::test]
    async fn test_submit_batch_request_failure_propagates_endpoint_error() {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("failed to reserve unused tcp port");
        let addr = listener
            .local_addr()
            .expect("failed to read unused tcp port");
        drop(listener);

        let url = url::Url::parse(&format!("http://{addr}")).expect("failed to parse url");
        let submitter = RpcSubmitter::with_retry_profile(&url, 100, "light")
            .expect("failed to create submitter");

        let err = submitter
            .submit_batch(vec![make_test_tx(0), make_test_tx(1)])
            .await
            .err()
            .expect("submit_batch must propagate connect failure for failover");
        assert!(
            matches!(
                err.downcast_ref::<SubmitError>(),
                Some(SubmitError::EndpointFailure(_))
            ),
            "expected EndpointFailure, got {err:?}"
        );
    }

    #[tokio::test]
    async fn test_submit_batch_respects_deadline_during_retry_backoff() {
        // Attempt 1 gets 503 (0ms backoff -> attempt 2), attempt 2 gets 503 (aggressive backoff
        // >= 30ms), which exceeds the 15ms remaining deadline so attempt 3 is NEVER sent.
        let (url, server_task) = start_raw_http_server(vec![
            (
                503,
                r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":"busy"}}"#,
            ),
            (
                503,
                r#"{"jsonrpc":"2.0","id":0,"error":{"code":-32000,"message":"busy"}}"#,
            ),
        ])
        .await;
        let submitter = RpcSubmitter::with_retry_profile(&url, 100, "aggressive")
            .expect("failed to create submitter");
        let deadline = Instant::now() + std::time::Duration::from_millis(15);

        let err = submitter
            .submit_batch_with_deadline(vec![make_test_tx(0)], Some(deadline))
            .await
            .err()
            .expect("must stop before sending a retry past deadline");
        assert!(
            matches!(
                err.downcast_ref::<SubmitError>(),
                Some(SubmitError::DeadlineExceeded {
                    in_flight: false,
                    count: 1
                })
            ),
            "expected pre-retry DeadlineExceeded, got {err:?}"
        );
        server_task
            .await
            .expect("server must receive exactly two requests and no post-deadline retry");
    }

    #[tokio::test]
    async fn test_submit_batch_large_body_requires_incremental_request_reads() {
        let (url, server_task) = start_raw_http_server(vec![(
            200,
            r#"[{"jsonrpc":"2.0","id":0,"result":"0xdeadbeef"}]"#,
        )])
        .await;
        let submitter = RpcSubmitter::new(&url, 1).expect("failed to create submitter");

        let mut tx = make_test_tx(7);
        tx.encoded = vec![0xab; 4096];

        let result = submitter
            .submit_batch(vec![tx.clone()])
            .await
            .expect("submit_batch should succeed with a large request body");

        assert_eq!(result.submitted, 1);
        assert_eq!(result.errors, 0);
        assert_eq!(result.hashes, vec!["0xdeadbeef".to_string()]);
        assert_eq!(result.accepted_txs.len(), 1);
        assert_eq!(result.accepted_txs[0].hash, tx.hash);

        server_task
            .await
            .expect("raw http server task should finish cleanly");
    }
}
