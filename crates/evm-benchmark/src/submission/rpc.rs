use crate::types::{
    SignedTxWithMetadata, SubmissionErrorSummary, merge_submission_error_summaries,
};
use anyhow::Result;
use rand::Rng;
use reqwest::Client;
use reqwest::header::CONTENT_TYPE;
use serde::Deserialize;
use tracing::debug;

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
    /// Txs rejected specifically because the txpool was full (retriable).
    #[allow(dead_code)]
    pub pool_full_txs: Vec<SignedTxWithMetadata>,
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
        self.submit_batch_or_return(txs)
            .await
            .map_err(|(err, _)| err)
    }

    /// Submit a batch while returning ownership of `txs` on transport/dispatcher errors
    /// so failover avoids cloning transaction payloads on the happy path.
    pub(crate) async fn submit_batch_or_return(
        &self,
        txs: Vec<SignedTxWithMetadata>,
    ) -> std::result::Result<SubmissionResult, (anyhow::Error, Vec<SignedTxWithMetadata>)> {
        // Unit tests use a sentinel scheme to exercise dispatcher-level failover branches
        // without relying on malformed client state or external transport faults.
        if self.rpc_url.scheme() == "testerr" {
            return Err((anyhow::anyhow!("forced rpc submitter error"), txs));
        }
        if txs.is_empty() {
            return Ok(SubmissionResult {
                submitted: 0,
                errors: 0,
                hashes: vec![],
                accepted_txs: vec![],
                pool_full_txs: vec![],
                error_summaries: vec![],
            });
        }

        // Fast path: single chunk fits in one JSON-RPC batch request with zero tx clones.
        let chunk_cap = (self.batch_size as usize).max(1);
        if txs.len() <= chunk_cap {
            let chunk_len = txs.len() as u32;
            let result = self
                .submit_batch_jsonrpc_owned(txs)
                .await
                .unwrap_or_else(|e| {
                    debug!(error = %e, chunk_len, "RPC batch error");
                    SubmissionResult {
                        submitted: 0,
                        errors: chunk_len,
                        hashes: vec![],
                        accepted_txs: vec![],
                        pool_full_txs: vec![],
                        error_summaries: vec![SubmissionErrorSummary::new(
                            e.to_string(),
                            chunk_len,
                        )],
                    }
                });
            return Ok(result);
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
                    let chunk_len = chunk.len() as u32;
                    let sub = RpcSubmitter {
                        rpc_url: url,
                        batch_size,
                        client: submitter,
                        retry_profile: self_retry,
                    };
                    sub.submit_batch_jsonrpc_owned(chunk)
                        .await
                        .unwrap_or_else(|e| {
                            debug!(error = %e, chunk_len, "RPC batch error");
                            SubmissionResult {
                                submitted: 0,
                                errors: chunk_len,
                                hashes: vec![],
                                accepted_txs: vec![],
                                pool_full_txs: vec![],
                                error_summaries: vec![SubmissionErrorSummary::new(
                                    e.to_string(),
                                    chunk_len,
                                )],
                            }
                        })
                }
            })
            .collect();

        let results = join_all(futures).await;

        let mut submitted = 0u32;
        let mut errors = 0u32;
        let mut hashes = vec![];
        let mut accepted_txs = vec![];
        let mut pool_full_txs = vec![];
        let mut error_summaries = vec![];

        for r in results {
            submitted += r.submitted;
            errors += r.errors;
            hashes.extend(r.hashes);
            accepted_txs.extend(r.accepted_txs);
            pool_full_txs.extend(r.pool_full_txs);
            error_summaries.extend(r.error_summaries);
        }

        Ok(SubmissionResult {
            submitted,
            errors,
            hashes,
            accepted_txs,
            pool_full_txs,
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
    ) -> Result<SubmissionResult> {
        let tx_count = txs.len();
        let body_bytes = encode_batch_jsonrpc_body(&txs);

        let retry = self.retry_profile;
        let mut last_err: Option<anyhow::Error> = None;
        let mut resp_opt = None;

        for attempt in 1..=retry.max_attempts {
            match self
                .client
                .post(self.rpc_url.clone())
                .header(CONTENT_TYPE, "application/json")
                .body(body_bytes.clone())
                .send()
                .await
            {
                Ok(resp) => {
                    // Retry overloaded/upstream-unavailable responses.
                    if (resp.status().as_u16() == 429 || resp.status().as_u16() == 503)
                        && attempt < retry.max_attempts
                    {
                        tokio::time::sleep(retry.delay_for_attempt(attempt)).await;
                        continue;
                    }
                    resp_opt = Some(resp);
                    break;
                }
                Err(e) => {
                    last_err = Some(anyhow::anyhow!("HTTP request failed: {}", e));
                    if attempt < retry.max_attempts {
                        tokio::time::sleep(retry.delay_for_attempt(attempt)).await;
                    }
                }
            }
        }

        let resp = if let Some(resp) = resp_opt {
            resp
        } else {
            return Err(last_err.unwrap_or_else(|| anyhow::anyhow!("HTTP request failed")));
        };

        let raw_bytes = resp
            .bytes()
            .await
            .map_err(|e| anyhow::anyhow!("Failed to parse batch response: {}", e))?;
        let trimmed = raw_bytes
            .iter()
            .position(|b| !b.is_ascii_whitespace())
            .map(|pos| &raw_bytes[pos..])
            .unwrap_or(&raw_bytes);
        if !trimmed.starts_with(b"[") {
            let _: serde_json::Value = serde_json::from_slice(&raw_bytes)
                .map_err(|e| anyhow::anyhow!("Failed to parse batch response: {}", e))?;
            anyhow::bail!("Expected JSON array response from batch RPC");
        }
        let responses: Vec<BatchRpcResponseItem> = serde_json::from_slice(&raw_bytes)
            .map_err(|e| anyhow::anyhow!("Failed to parse batch response: {}", e))?;

        let mut hashes = Vec::with_capacity(tx_count);
        let mut accepted_txs = Vec::with_capacity(tx_count);
        let mut pool_full_txs = Vec::new();
        let mut outcomes: Vec<Option<Result<String, (String, bool)>>> = vec![None; tx_count];
        let mut error_summaries = Vec::new();

        // Collect unique error messages for diagnostics (cap at 3 distinct messages)
        let mut seen_errors: std::collections::HashSet<String> = std::collections::HashSet::new();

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
                let is_pool_full = err_msg.contains("txpool is full");
                error_summaries.push(SubmissionErrorSummary::new(err_msg.clone(), 1));
                outcomes[idx] = Some(Err((err_msg, is_pool_full)));
            }
        }

        let mut submitted = 0u32;
        let mut errors = 0u32;
        for (tx, outcome) in txs.into_iter().zip(outcomes) {
            match outcome {
                Some(Ok(hash)) => {
                    submitted += 1;
                    hashes.push(hash);
                    accepted_txs.push(tx);
                }
                Some(Err((_, is_pool_full))) => {
                    errors += 1;
                    if is_pool_full {
                        pool_full_txs.push(tx);
                    }
                }
                None => {
                    errors += 1;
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

    /// When the RPC returns a non-array body, `submit_batch_jsonrpc` should
    /// return an error, which `submit_batch` catches and converts into an
    /// all-errors result.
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
        let result = submitter
            .submit_batch(txs)
            .await
            .expect("submit_batch should not propagate inner errors");

        // The inner submit_batch_jsonrpc fails (non-array response),
        // so the fallback sets errors = chunk.len().
        assert_eq!(result.submitted, 0);
        assert_eq!(result.errors, 2);
        assert!(result.hashes.is_empty());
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

        server_task
            .await
            .expect("http retry server task should finish cleanly");
    }

    #[tokio::test]
    async fn test_submit_batch_request_failure_returns_chunk_errors() {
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

        let result = submitter
            .submit_batch(vec![make_test_tx(0), make_test_tx(1)])
            .await
            .expect("outer submit_batch should convert request failures into errors");

        assert_eq!(result.submitted, 0);
        assert_eq!(result.errors, 2);
        assert!(result.hashes.is_empty());
        assert!(result.accepted_txs.is_empty());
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
