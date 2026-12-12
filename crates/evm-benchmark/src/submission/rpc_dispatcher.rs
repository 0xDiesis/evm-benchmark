use crate::submission::rpc::{
    RpcBatchFailure, RpcFailureKind, RpcSubmitter, SubmissionResult, SubmitError,
};
use crate::types::SignedTxWithMetadata;
use anyhow::Result;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tracing::{debug, warn};
use url::Url;

/// Tracks health status of an RPC endpoint
#[derive(Debug, Clone)]
struct EndpointHealth {
    url: Url,
    consecutive_failures: u32,
    last_failure_time: Option<Instant>,
    is_degraded: bool,
}

impl EndpointHealth {
    fn new(url: Url) -> Self {
        EndpointHealth {
            url,
            consecutive_failures: 0,
            last_failure_time: None,
            is_degraded: false,
        }
    }

    /// Record a successful request
    fn record_success(&mut self) {
        self.consecutive_failures = 0;
        self.is_degraded = false;
    }

    /// Record a failed request
    fn record_failure(&mut self) {
        self.consecutive_failures += 1;
        self.last_failure_time = Some(Instant::now());

        if self.consecutive_failures >= 3 {
            self.is_degraded = true;
        }
    }

    /// Check if endpoint is healthy and ready for requests
    fn is_healthy(&self) -> bool {
        if !self.is_degraded {
            return true;
        }

        // Check if we should recover from degraded state (30 seconds without errors)
        if let Some(last_failure) = self.last_failure_time
            && last_failure.elapsed() > Duration::from_secs(30)
        {
            return true;
        }

        false
    }
}

/// Dispatcher for multi-RPC endpoint support with round-robin and failover
#[derive(Debug)]
pub struct RpcDispatcher {
    endpoints: Arc<Mutex<Vec<EndpointHealth>>>,
    submitters: Vec<RpcSubmitter>,
    /// Next endpoint to try. Claimed when a submission starts, so concurrent
    /// in-flight submissions spread across endpoints instead of all reading the
    /// index the last completed submission left behind.
    current_index: Arc<AtomicUsize>,
    #[allow(dead_code)]
    batch_size: u32,
}

impl RpcDispatcher {
    /// Create a new RPC dispatcher with multiple endpoints
    pub fn new(urls: Vec<Url>, batch_size: u32) -> Result<Self> {
        Self::with_retry_profile(urls, batch_size, "light")
    }

    /// Create a new RPC dispatcher with an explicit retry profile name.
    pub fn with_retry_profile(
        urls: Vec<Url>,
        batch_size: u32,
        retry_profile: &str,
    ) -> Result<Self> {
        if urls.is_empty() {
            anyhow::bail!("At least one RPC endpoint URL is required");
        }

        let mut submitters = Vec::new();
        let mut endpoints = Vec::new();

        for url in urls {
            submitters.push(RpcSubmitter::with_retry_profile(
                &url,
                batch_size,
                retry_profile,
            )?);
            endpoints.push(EndpointHealth::new(url));
        }

        Ok(RpcDispatcher {
            endpoints: Arc::new(Mutex::new(endpoints)),
            submitters,
            current_index: Arc::new(AtomicUsize::new(0)),
            batch_size,
        })
    }

    /// Create dispatcher from a single URL (backward compatible)
    #[allow(dead_code)]
    pub fn new_single(url: Url, batch_size: u32) -> Result<Self> {
        Self::new(vec![url], batch_size)
    }

    /// Submit batch with round-robin across healthy endpoints and automatic failover
    pub async fn submit_batch(&self, txs: Vec<SignedTxWithMetadata>) -> Result<SubmissionResult> {
        self.submit_batch_with_deadline(txs, None).await
    }

    /// Submit batch with round-robin failover bounded by an optional measurement deadline.
    pub async fn submit_batch_with_deadline(
        &self,
        mut txs: Vec<SignedTxWithMetadata>,
        deadline: Option<Instant>,
    ) -> Result<SubmissionResult> {
        // Get initial state without holding lock
        let (current_idx, endpoints_len) = {
            let endpoints = self.endpoints.lock().unwrap();

            if endpoints.is_empty() {
                anyhow::bail!("No RPC endpoints available");
            }

            // Find the next healthy endpoint starting from current index
            let healthy_count = endpoints.iter().filter(|e| e.is_healthy()).count();

            if healthy_count == 0 {
                anyhow::bail!("No healthy RPC endpoints available");
            }

            let current = self.current_index.fetch_add(1, Ordering::Relaxed) % endpoints.len();
            (current, endpoints.len())
        };

        let mut attempts = 0;
        let max_attempts = endpoints_len;

        // Try endpoints starting from current index
        loop {
            if deadline.is_some_and(|d| Instant::now() >= d) {
                return Err(anyhow::Error::new(SubmitError::DeadlineExceeded {
                    in_flight: false,
                    count: txs.len() as u32,
                }));
            }
            let idx = (current_idx + attempts) % endpoints_len;

            // Check if endpoint is healthy (minimal lock scope)
            {
                let endpoints = self.endpoints.lock().unwrap();
                if !endpoints[idx].is_healthy() {
                    attempts += 1;
                    if attempts >= max_attempts {
                        anyhow::bail!("All RPC endpoints are degraded or unavailable");
                    }
                    continue;
                }
            }

            // Attempt submission without cloning payloads on the happy path
            match self.submitters[idx]
                .submit_batch_or_return_with_deadline(txs, deadline)
                .await
            {
                Ok(result) => {
                    // Record success and advance index for next call
                    {
                        let mut endpoints = self.endpoints.lock().unwrap();
                        endpoints[idx].record_success();
                        let url = endpoints[idx].url.to_string();

                        debug!(
                            endpoint = url,
                            submitted = result.submitted,
                            errors = result.errors,
                            "Batch submitted successfully"
                        );
                    }
                    return Ok(result);
                }
                Err(RpcBatchFailure {
                    kind: RpcFailureKind::EndpointFailure,
                    error,
                    txs: returned_txs,
                }) => {
                    txs = returned_txs;
                    // Record failure and try next endpoint
                    {
                        let mut endpoints = self.endpoints.lock().unwrap();
                        endpoints[idx].record_failure();

                        let url = endpoints[idx].url.to_string();
                        let is_degraded = endpoints[idx].is_degraded;

                        warn!(
                            endpoint = url,
                            error = %error,
                            degraded = is_degraded,
                            "Submission failed, attempting next endpoint"
                        );
                    }

                    attempts += 1;
                    if attempts >= max_attempts {
                        anyhow::bail!("All RPC endpoints failed. Last error: {}", error);
                    }
                }
                Err(RpcBatchFailure {
                    kind: RpcFailureKind::AmbiguousTransport,
                    error,
                    ..
                }) => {
                    // Endpoint failed after the request may have reached it; mark endpoint
                    // failed and surface ambiguous error without blindly re-transmitting.
                    {
                        let mut endpoints = self.endpoints.lock().unwrap();
                        endpoints[idx].record_failure();
                        let url = endpoints[idx].url.to_string();
                        let is_degraded = endpoints[idx].is_degraded;
                        warn!(
                            endpoint = url,
                            error = %error,
                            degraded = is_degraded,
                            "Ambiguous transport failure; halting failover for this batch"
                        );
                    }
                    return Err(error);
                }
                Err(RpcBatchFailure {
                    kind: RpcFailureKind::DeadlineExceeded { .. },
                    error,
                    ..
                }) => {
                    // Never fail over or transmit again once the measurement deadline expired.
                    return Err(error);
                }
            }
        }
    }

    /// Get endpoint status for monitoring
    #[allow(dead_code)]
    pub fn get_endpoint_status(&self) -> Vec<(String, bool, u32)> {
        let endpoints = self.endpoints.lock().unwrap();
        endpoints
            .iter()
            .map(|e| (e.url.to_string(), e.is_healthy(), e.consecutive_failures))
            .collect()
    }

    /// Submit a single transaction via round-robin dispatcher
    pub async fn submit_single(&self, tx: SignedTxWithMetadata) -> Result<SubmissionResult> {
        self.submit_batch(vec![tx]).await
    }

    /// Submit a single transaction bounded by an optional measurement deadline.
    pub async fn submit_single_with_deadline(
        &self,
        tx: SignedTxWithMetadata,
        deadline: Option<Instant>,
    ) -> Result<SubmissionResult> {
        self.submit_batch_with_deadline(vec![tx], deadline).await
    }

    /// Warm up all endpoints
    pub async fn warm_up(&self, dummy_request_count: u32) -> Result<()> {
        for submitter in &self.submitters {
            submitter.warm_up(dummy_request_count).await?;
        }
        Ok(())
    }

    /// Get the number of configured endpoints
    #[allow(dead_code)]
    pub fn endpoint_count(&self) -> usize {
        self.submitters.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TransactionType;
    use alloy_primitives::B256;
    use std::time::Instant;
    use wiremock::matchers::method;
    use wiremock::{Mock, MockServer, ResponseTemplate};

    fn create_test_urls(count: usize) -> Vec<Url> {
        (0..count)
            .map(|i| {
                Url::parse(&format!("http://localhost:{}", 8545 + i))
                    .expect("Failed to parse test URL")
            })
            .collect()
    }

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

    #[test]
    fn test_dispatcher_creation_single() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let dispatcher = RpcDispatcher::new_single(url, 100).expect("Failed to create dispatcher");

        assert_eq!(dispatcher.endpoint_count(), 1);
    }

    #[test]
    fn test_dispatcher_creation_multiple() {
        let urls = create_test_urls(3);
        let dispatcher = RpcDispatcher::new(urls, 100).expect("Failed to create dispatcher");

        assert_eq!(dispatcher.endpoint_count(), 3);
    }

    #[test]
    fn test_dispatcher_rejects_empty_urls() {
        let result = RpcDispatcher::new(vec![], 100);
        assert!(result.is_err());
        assert!(result.unwrap_err().to_string().contains("At least one"));
    }

    #[test]
    fn test_dispatcher_creation_with_explicit_retry_profile() {
        let urls = create_test_urls(2);
        let dispatcher = RpcDispatcher::with_retry_profile(urls, 100, "off")
            .expect("Failed to create dispatcher");

        assert_eq!(dispatcher.endpoint_count(), 2);
    }

    #[test]
    fn test_endpoint_health_success() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let health = EndpointHealth::new(url);

        assert!(health.is_healthy());
        assert_eq!(health.consecutive_failures, 0);
    }

    #[test]
    fn test_endpoint_health_degradation() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let mut health = EndpointHealth::new(url);

        // Record failures
        health.record_failure();
        assert!(health.is_healthy());
        assert_eq!(health.consecutive_failures, 1);

        health.record_failure();
        assert!(health.is_healthy());
        assert_eq!(health.consecutive_failures, 2);

        // Third failure marks as degraded
        health.record_failure();
        assert!(!health.is_healthy());
        assert_eq!(health.consecutive_failures, 3);
        assert!(health.is_degraded);
    }

    #[test]
    fn test_endpoint_health_recovery() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let mut health = EndpointHealth::new(url);

        // Mark as degraded
        health.record_failure();
        health.record_failure();
        health.record_failure();
        assert!(!health.is_healthy());

        // Record success clears failures
        health.record_success();
        assert!(health.is_healthy());
        assert_eq!(health.consecutive_failures, 0);
        assert!(!health.is_degraded);
    }

    #[test]
    fn test_endpoint_health_timeout_recovery() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let mut health = EndpointHealth::new(url);

        // Mark as degraded
        health.record_failure();
        health.record_failure();
        health.record_failure();
        assert!(!health.is_healthy());

        // Simulate recovery timeout by manually setting last_failure_time to 31 seconds ago
        health.last_failure_time = Some(Instant::now() - Duration::from_secs(31));
        assert!(health.is_healthy());
    }

    #[test]
    fn test_get_endpoint_status() {
        let urls = create_test_urls(2);
        let dispatcher = RpcDispatcher::new(urls, 100).expect("Failed to create dispatcher");

        let status = dispatcher.get_endpoint_status();
        assert_eq!(status.len(), 2);

        // All should be healthy initially
        for (_, is_healthy, failures) in status {
            assert!(is_healthy);
            assert_eq!(failures, 0);
        }
    }

    #[tokio::test]
    async fn test_submit_batch_single_endpoint() {
        // This test will fail until the actual RPC call is mocked or integration tested
        // For now, we're testing the structure works
        let url = Url::parse("http://localhost:9999").expect("Failed to parse URL");
        let dispatcher = RpcDispatcher::new_single(url, 100).expect("Failed to create dispatcher");

        // Should have 1 endpoint
        assert_eq!(dispatcher.endpoint_count(), 1);
    }

    #[tokio::test]
    async fn test_submit_batch_rejects_missing_endpoints() {
        let dispatcher = RpcDispatcher {
            endpoints: Arc::new(Mutex::new(Vec::new())),
            submitters: Vec::new(),
            current_index: Arc::new(AtomicUsize::new(0)),
            batch_size: 1,
        };

        let err = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .err()
            .expect("missing endpoints should fail");
        assert!(err.to_string().contains("No RPC endpoints available"));
    }

    #[tokio::test]
    async fn test_submit_batch_rejects_when_all_endpoints_unhealthy() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let dispatcher = RpcDispatcher {
            endpoints: Arc::new(Mutex::new(vec![EndpointHealth {
                url: url.clone(),
                consecutive_failures: 3,
                last_failure_time: Some(Instant::now()),
                is_degraded: true,
            }])),
            submitters: vec![RpcSubmitter::new(&url, 100).expect("submitter should build")],
            current_index: Arc::new(AtomicUsize::new(0)),
            batch_size: 100,
        };

        let err = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .err()
            .expect("all unhealthy endpoints should fail");
        assert!(
            err.to_string()
                .contains("No healthy RPC endpoints available")
        );
    }

    #[tokio::test]
    async fn test_submit_batch_skips_degraded_endpoint_and_uses_next_healthy() {
        let mock_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xaaaa"}
            ])))
            .mount(&mock_server)
            .await;

        let unhealthy_url = Url::parse("http://127.0.0.1:9").expect("Failed to parse URL");
        let healthy_url = Url::parse(&mock_server.uri()).expect("Failed to parse mock URL");
        let dispatcher = RpcDispatcher {
            endpoints: Arc::new(Mutex::new(vec![
                EndpointHealth {
                    url: unhealthy_url.clone(),
                    consecutive_failures: 3,
                    last_failure_time: Some(Instant::now()),
                    is_degraded: true,
                },
                EndpointHealth::new(healthy_url.clone()),
            ])),
            submitters: vec![
                RpcSubmitter::new(&unhealthy_url, 100).expect("submitter should build"),
                RpcSubmitter::new(&healthy_url, 100).expect("submitter should build"),
            ],
            current_index: Arc::new(AtomicUsize::new(0)),
            batch_size: 100,
        };

        let result = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .expect("dispatcher should skip degraded endpoint");

        assert_eq!(result.submitted, 1);
        assert_eq!(dispatcher.current_index.load(Ordering::Relaxed), 1);
    }

    #[tokio::test]
    async fn test_concurrent_submissions_spread_across_endpoints() {
        // Slow endpoints keep every submission in flight at once; each must
        // still claim its own endpoint rather than the index a completed
        // submission would have left behind.
        let mut servers = Vec::new();
        for _ in 0..4 {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(
                    ResponseTemplate::new(200)
                        .set_delay(Duration::from_millis(200))
                        .set_body_json(serde_json::json!([
                            {"jsonrpc": "2.0", "id": 0, "result": "0xaaaa"}
                        ])),
                )
                .mount(&server)
                .await;
            servers.push(server);
        }
        let urls = servers
            .iter()
            .map(|server| Url::parse(&server.uri()).expect("mock URL"))
            .collect();
        let dispatcher = Arc::new(RpcDispatcher::new(urls, 1).expect("dispatcher"));

        let submissions = (0..8u64).map(|i| {
            let dispatcher = dispatcher.clone();
            tokio::spawn(async move { dispatcher.submit_batch(vec![make_test_tx(i)]).await })
        });
        for submission in submissions.collect::<Vec<_>>() {
            submission.await.expect("task").expect("submission");
        }

        for server in &servers {
            let received = server.received_requests().await.expect("recording on");
            assert_eq!(received.len(), 2, "requests per endpoint");
        }
    }

    #[tokio::test]
    async fn test_submit_batch_returns_last_error_after_failures() {
        let url = Url::parse("testerr://forced").expect("Failed to parse URL");
        let dispatcher = RpcDispatcher::new_single(url.clone(), 100).expect("Failed to create");

        let err = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .err()
            .expect("single failing endpoint should bubble final error");
        assert!(err.to_string().contains("All RPC endpoints failed"));

        let status = dispatcher.get_endpoint_status();
        assert_eq!(status[0].0, url.to_string());
        assert_eq!(status[0].2, 1);
    }

    #[test]
    fn test_round_robin_index_advance() {
        let urls = create_test_urls(3);
        let dispatcher = RpcDispatcher::new(urls, 100).expect("Failed to create dispatcher");

        // Check that index advances properly
        let idx = dispatcher.current_index.load(Ordering::Relaxed);
        assert!(idx < 3);
    }

    #[test]
    fn test_new_single_creates_one_endpoint() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let dispatcher = RpcDispatcher::new_single(url.clone(), 50).expect("Failed to create");
        assert_eq!(dispatcher.endpoint_count(), 1);

        let status = dispatcher.get_endpoint_status();
        assert_eq!(status.len(), 1);
        assert_eq!(status[0].0, url.to_string());
        assert!(status[0].1); // healthy
        assert_eq!(status[0].2, 0); // zero failures
    }

    #[test]
    fn test_endpoint_count_returns_correct_value() {
        for count in [1, 2, 5, 10] {
            let urls = create_test_urls(count);
            let dispatcher = RpcDispatcher::new(urls, 100).expect("Failed to create dispatcher");
            assert_eq!(dispatcher.endpoint_count(), count);
        }
    }

    #[test]
    fn test_endpoint_health_degradation_and_recovery_cycles() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let mut health = EndpointHealth::new(url);

        // Cycle 1: degrade then recover
        health.record_failure();
        health.record_failure();
        health.record_failure();
        assert!(!health.is_healthy());
        assert_eq!(health.consecutive_failures, 3);

        health.record_success();
        assert!(health.is_healthy());
        assert_eq!(health.consecutive_failures, 0);

        // Cycle 2: degrade again then recover
        health.record_failure();
        assert!(health.is_healthy()); // only 1 failure
        health.record_failure();
        health.record_failure();
        assert!(!health.is_healthy());

        health.record_success();
        assert!(health.is_healthy());
        assert!(!health.is_degraded);

        // Cycle 3: partial failures, never degraded
        health.record_failure();
        health.record_failure();
        assert!(health.is_healthy()); // 2 < 3 threshold
        health.record_success();
        assert!(health.is_healthy());
        assert_eq!(health.consecutive_failures, 0);
    }

    #[test]
    fn test_endpoint_health_five_failures_then_recovery() {
        let url = Url::parse("http://localhost:8545").expect("Failed to parse URL");
        let mut health = EndpointHealth::new(url);

        // Record 5 consecutive failures
        for _ in 0..5 {
            health.record_failure();
        }
        assert_eq!(health.consecutive_failures, 5);
        assert!(health.is_degraded);
        assert!(!health.is_healthy());

        // Single success fully recovers
        health.record_success();
        assert!(health.is_healthy());
        assert_eq!(health.consecutive_failures, 0);
        assert!(!health.is_degraded);
    }

    #[tokio::test]
    async fn test_failover_on_real_http_503_and_non_array_errors() {
        let failing_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503).set_body_string("service unavailable"))
            .mount(&failing_server)
            .await;

        let healthy_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0x1234"}
            ])))
            .mount(&healthy_server)
            .await;

        let urls = vec![
            Url::parse(&failing_server.uri()).unwrap(),
            Url::parse(&healthy_server.uri()).unwrap(),
        ];
        let dispatcher = RpcDispatcher::with_retry_profile(urls, 10, "off").unwrap();

        let result = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .expect("must fail over from HTTP 503 endpoint to healthy endpoint");
        assert_eq!(result.submitted, 1);
        assert_eq!(result.hashes, vec!["0x1234"]);

        let status = dispatcher.get_endpoint_status();
        assert_eq!(
            status[0].2, 1,
            "failing endpoint must have failure recorded"
        );
        assert_eq!(status[1].2, 0, "healthy endpoint must remain healthy");
    }

    #[tokio::test]
    async fn test_failover_on_connection_refused() {
        let dead = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dead_addr = dead.local_addr().unwrap();
        drop(dead);

        let healthy_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0xabcd"}
            ])))
            .mount(&healthy_server)
            .await;

        let urls = vec![
            Url::parse(&format!("http://{dead_addr}")).unwrap(),
            Url::parse(&healthy_server.uri()).unwrap(),
        ];
        let dispatcher = RpcDispatcher::with_retry_profile(urls, 10, "off").unwrap();
        let result = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .expect("must fail over from closed port to healthy endpoint");
        assert_eq!(result.submitted, 1);
        assert_eq!(dispatcher.get_endpoint_status()[0].2, 1);
    }

    #[tokio::test]
    async fn test_ambiguous_midflight_drop_records_failure_without_blind_failover() {
        use tokio::io::AsyncReadExt;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let drop_server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buf = [0u8; 4096];
            // Read request bytes then drop socket abruptly without replying.
            let _ = stream.read(&mut buf).await;
            drop(stream);
        });

        let backup_server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0x9999"}
            ])))
            .mount(&backup_server)
            .await;

        let urls = vec![
            Url::parse(&format!("http://{addr}")).unwrap(),
            Url::parse(&backup_server.uri()).unwrap(),
        ];
        let dispatcher = RpcDispatcher::with_retry_profile(urls, 10, "off").unwrap();
        let err = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .err()
            .expect("mid-flight disconnect must surface ambiguous transport error");
        drop_server.await.unwrap();

        assert!(
            matches!(
                err.downcast_ref::<SubmitError>(),
                Some(SubmitError::AmbiguousTransport { count: 1, .. })
            ),
            "expected AmbiguousTransport, got {err:?}"
        );
        assert_eq!(dispatcher.get_endpoint_status()[0].2, 1);
        assert!(
            backup_server.received_requests().await.unwrap().is_empty(),
            "ambiguous mid-flight request must not blindly double-submit to backup endpoint"
        );
    }

    #[tokio::test]
    async fn test_malformed_2xx_response_marks_endpoint_unhealthy_without_failover() {
        let bad_2xx = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_string("not-json-array"))
            .mount(&bad_2xx)
            .await;

        let backup = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!([
                {"jsonrpc": "2.0", "id": 0, "result": "0x5555"}
            ])))
            .mount(&backup)
            .await;

        let urls = vec![
            Url::parse(&bad_2xx.uri()).unwrap(),
            Url::parse(&backup.uri()).unwrap(),
        ];
        let dispatcher = RpcDispatcher::with_retry_profile(urls, 10, "off").unwrap();
        let err = dispatcher
            .submit_batch(vec![make_test_tx(0)])
            .await
            .err()
            .expect("malformed HTTP 2xx must surface AmbiguousTransport");
        assert!(matches!(
            err.downcast_ref::<SubmitError>(),
            Some(SubmitError::AmbiguousTransport { count: 1, .. })
        ));
        assert_eq!(dispatcher.get_endpoint_status()[0].2, 1);
        assert!(
            backup.received_requests().await.unwrap().is_empty(),
            "HTTP 2xx malformed response must not trigger blind failover retransmission"
        );
    }
}
