use crate::generators::orderbook_wire::OrderBookWire;
use crate::types::{ExecutionMode, Mix, TestMode};
use alloy_primitives::Address;
use clap::Parser;
use std::path::PathBuf;
use std::str::FromStr;
use url::Url;

/// Transaction submission method
///
/// Controls whether transactions are submitted via HTTP or WebSocket RPC.
/// HTTP provides reliable connection pooling while WebSocket may offer
/// lower latency for sustained submission rates.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubmissionMethod {
    /// Submit via HTTP RPC
    Http,
    /// Submit via WebSocket RPC
    WebSocket,
}

impl FromStr for SubmissionMethod {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "http" => Ok(SubmissionMethod::Http),
            "websocket" | "ws" => Ok(SubmissionMethod::WebSocket),
            other => Err(format!("Unknown submission method: {}", other)),
        }
    }
}

/// Maximum transactions packed into one JSON-RPC batch POST in sustained mode.
pub const MAX_RPC_BATCH_SIZE: u32 = 256;

#[derive(Parser, Debug, Clone)]
#[command(name = "evm-benchmark")]
#[command(about = "EVM load testing harness — chain-agnostic, works with any EVM-compatible chain")]
pub struct Args {
    /// HTTP RPC endpoint(s) - comma-separated for multiple endpoints with round-robin
    /// Example: http://node1:8545,http://node2:8545,http://node3:8545
    #[arg(long, default_value = "http://localhost:8545")]
    pub rpc_endpoints: String,

    /// WebSocket RPC endpoint for block tracking
    #[arg(long, default_value = "ws://localhost:8546")]
    pub ws: Url,

    /// Prometheus metrics endpoint
    #[arg(long)]
    pub metrics: Option<Url>,

    /// Validator RPC endpoints for health monitoring - comma-separated list
    /// Example: http://validator1:8545,http://validator2:8545
    #[arg(long)]
    pub validators: Option<String>,

    /// Test mode: transfer or evm
    #[arg(long, default_value = "transfer")]
    pub test: String,

    /// Execution mode: burst, sustained, or ceiling
    #[arg(long, default_value = "burst")]
    pub execution: String,

    /// EVM workload mix: default, judged, orderbook, orderbook-batch, or orderbook-batch-seeded
    #[arg(long, default_value = "default")]
    pub mix: String,

    /// Actions per order-book group. The direct mix sends each action separately.
    #[arg(long, default_value_t = crate::generators::orderbook::DEFAULT_BATCH_SIZE, value_parser = clap::value_parser!(u16).range(1..))]
    pub orderbook_batch_size: u16,

    /// Number of spot markets for order-book mixes (default: 3, max: 256).
    #[arg(long, default_value_t = crate::generators::orderbook::DEFAULT_MARKETS, value_parser = clap::value_parser!(u16).range(1..=256))]
    pub orderbook_markets: u16,

    /// Wire format for order-book batch transactions: dxa2 or dxa3.
    #[arg(long, default_value = "dxa2")]
    pub orderbook_wire: String,

    // Burst parameters
    /// Number of transactions
    #[arg(long, default_value = "10000")]
    pub txs: u32,

    /// Number of sender accounts. When BENCH_KEY is not set, generates this
    /// many deterministic keys from keccak256("bench-sender-{i}"). More senders
    /// avoids per-address tx limits on chains like Sonic (MaxTxsPerAddress=32).
    #[arg(long, default_value = "200")]
    pub senders: u32,

    /// Auto-fund sender accounts before benchmarking via a MultiSend contract.
    /// Deploys a tiny contract, then batch-funds all senders from the first key.
    /// Requires the first sender key (or BENCH_KEY) to be pre-funded on the chain.
    /// Funding is NOT counted toward TPS — the benchmark starts after all funds confirm.
    #[arg(long)]
    pub fund: bool,

    /// Number of waves in burst mode
    #[arg(long, default_value = "8")]
    pub waves: u32,

    /// Delay between waves in milliseconds (0 = no delay, maximum throughput)
    #[arg(long, default_value = "0")]
    pub wave_delay_ms: u64,

    // Sustained parameters
    /// Duration in seconds (sustained mode)
    #[arg(long, default_value = "60")]
    pub duration: u64,

    /// Target TPS (sustained/ceiling mode)
    #[arg(long, default_value = "100")]
    pub tps: u32,

    // Worker configuration
    /// Number of worker tasks
    #[arg(long, default_value = "8")]
    pub workers: u32,

    /// Batch size for RPC submission
    #[arg(long, default_value = "100")]
    pub batch_size: u32,

    /// Transactions per JSON-RPC batch POST in sustained mode (1 = single-tx requests).
    #[arg(long, default_value = "1")]
    pub rpc_batch_size: u32,

    /// Submission method: http or websocket
    #[arg(long, default_value = "http")]
    pub submission_method: String,

    /// Retry profile for transient submission failures: off, light, moderate, aggressive.
    #[arg(long, default_value = "light")]
    pub retry_profile: String,

    /// Number of additional block confirmations required before counting a tx as confirmed.
    /// Set >0 to enable finality-stress confirmation tracking.
    #[arg(long, default_value = "0")]
    pub finality_confirmations: u32,

    /// Maximum concurrent receipt reads during confirmation drain.
    #[arg(long, default_value = "4")]
    pub receipt_concurrency: u32,

    // Output
    /// JSON report output path
    #[arg(long, default_value = "report.json")]
    pub out: PathBuf,

    /// Suppress console output
    #[arg(long)]
    pub quiet: bool,

    /// Chain ID for transaction signing. Defaults to 19803 (Diesis testnet).
    /// Override to benchmark other EVM chains (e.g. 1 for Ethereum mainnet, 250 for Sonic).
    #[arg(long, default_value = "19803")]
    pub chain_id: u64,

    /// Benchmark name written to the report JSON. Useful for labelling runs
    /// from different chains when comparing results.
    #[arg(long, default_value = "evm_bench_v1")]
    pub bench_name: String,

    /// Download the latest bench-targets (chain configs, Docker compose files,
    /// scripts) from GitHub and exit. Use this when running the binary standalone
    /// without cloning the repository.
    #[arg(long)]
    pub setup: bool,

    /// Re-download bench-targets from GitHub, replacing any existing local copy.
    #[arg(long)]
    pub update_targets: bool,

    /// Git branch to download bench-targets from (used with --setup or --update-targets).
    #[arg(long, default_value = "main")]
    pub targets_branch: String,

    /// Directory containing bench-targets (chain configs, Docker compose files,
    /// scripts). Overrides the default, which looks alongside the binary or
    /// falls back to ./bench-targets in the current working directory.
    /// Can also be set via the EVM_BENCHMARK_TARGETS_DIR environment variable.
    #[arg(long, env = "EVM_BENCHMARK_TARGETS_DIR")]
    pub targets_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct Config {
    /// RPC endpoint URLs for submission (may be multiple for round-robin)
    pub rpc_urls: Vec<Url>,
    /// Primary RPC URL (first in the list, for backward compatibility)
    pub rpc: Url,
    #[allow(dead_code)]
    pub ws: Url,
    #[allow(dead_code)]
    pub metrics: Option<Url>,
    /// Validator URLs for health monitoring
    #[allow(dead_code)]
    pub validator_urls: Vec<String>,
    #[allow(dead_code)]
    pub test_mode: TestMode,
    #[allow(dead_code)]
    pub execution_mode: ExecutionMode,
    pub tx_count: u32,
    pub sender_count: u32,
    pub wave_count: u32,
    pub wave_delay_ms: u64,
    #[allow(dead_code)]
    pub duration_secs: u64,
    #[allow(dead_code)]
    pub target_tps: u32,
    pub worker_count: u32,
    pub batch_size: u32,
    /// Transactions per JSON-RPC batch POST in sustained mode (1 = single-tx requests).
    pub rpc_batch_size: u32,
    pub submission_method: SubmissionMethod,
    pub retry_profile: String,
    pub finality_confirmations: u32,
    /// Maximum concurrent receipt reads during confirmation drain.
    pub receipt_concurrency: u32,
    pub output: PathBuf,
    pub quiet: bool,
    /// Chain ID used for transaction signing.
    pub chain_id: u64,
    /// Benchmark name written to the report JSON.
    pub bench_name: String,
    /// Auto-fund sender accounts before benchmarking.
    pub fund: bool,
    /// Resolved sender private keys (populated at runtime by main, after key resolution).
    pub sender_keys: Vec<String>,
    /// Deployed ERC-20 token contract addresses (populated at runtime if EVM mode + --fund).
    pub evm_tokens: Vec<alloy_primitives::Address>,
    /// Deployed AMM pair contract addresses (populated at runtime if EVM mode + --fund).
    pub evm_pairs: Vec<alloy_primitives::Address>,
    /// Deployed NFT contract addresses (populated at runtime if EVM mode + --fund).
    pub evm_nfts: Vec<alloy_primitives::Address>,
    /// EVM workload mix.
    pub mix: Mix,
    /// Number of spot markets for `orderbook-batch`.
    pub orderbook_markets: u16,
    /// Wire encoding for `orderbook-batch` (`dxa2` or `dxa3`).
    pub orderbook_wire: OrderBookWire,
}

impl Args {
    pub fn into_config(self) -> anyhow::Result<Config> {
        self.into_config_with_env(|name| match std::env::var(name) {
            Ok(value) => Ok(Some(value)),
            Err(std::env::VarError::NotPresent) => Ok(None),
            Err(err) => Err(anyhow::anyhow!("Failed to read {}: {}", name, err)),
        })
    }

    fn into_config_with_env<F>(self, get_env: F) -> anyhow::Result<Config>
    where
        F: Fn(&str) -> anyhow::Result<Option<String>>,
    {
        if self.receipt_concurrency == 0 {
            anyhow::bail!("--receipt-concurrency must be greater than 0");
        }
        if self.batch_size == 0 {
            anyhow::bail!("--batch-size must be greater than 0");
        }
        if self.rpc_batch_size == 0 || self.rpc_batch_size > MAX_RPC_BATCH_SIZE {
            anyhow::bail!(
                "--rpc-batch-size must be between 1 and {}",
                MAX_RPC_BATCH_SIZE
            );
        }
        if self.orderbook_markets == 0
            || self.orderbook_markets > crate::generators::orderbook::MAX_MARKETS
        {
            anyhow::bail!(
                "--orderbook-markets must be between 1 and {}",
                crate::generators::orderbook::MAX_MARKETS
            );
        }
        if self.txs == 0 {
            anyhow::bail!("--txs must be greater than 0");
        }
        if self.senders == 0 {
            anyhow::bail!("--senders must be greater than 0");
        }
        if self.workers == 0 {
            anyhow::bail!("--workers must be greater than 0");
        }
        if self.waves == 0 {
            anyhow::bail!("--waves must be greater than 0");
        }

        let test_mode = match self.test.to_lowercase().as_str() {
            "transfer" => TestMode::Transfer,
            "evm" => TestMode::Evm,
            other => anyhow::bail!("Unknown test mode: {}", other),
        };

        let execution_mode = match self.execution.to_lowercase().as_str() {
            "burst" => ExecutionMode::Burst,
            "sustained" => ExecutionMode::Sustained,
            "ceiling" => ExecutionMode::Ceiling,
            other => anyhow::bail!("Unknown execution mode: {}", other),
        };

        let mix = match self.mix.to_lowercase().as_str() {
            "default" => Mix::Default,
            "judged" => Mix::Judged,
            "orderbook" => Mix::OrderBook(self.orderbook_batch_size),
            "orderbook-batch" => Mix::OrderBookBatch(self.orderbook_batch_size),
            "orderbook-batch-seeded" => Mix::OrderBookBatchSeeded(self.orderbook_batch_size),
            other => anyhow::bail!("Unknown mix: {}", other),
        };
        if mix != Mix::Default
            && (test_mode != TestMode::Evm || execution_mode != ExecutionMode::Sustained)
        {
            anyhow::bail!(
                "--mix {} requires --test evm and --execution sustained",
                self.mix
            );
        }

        let orderbook_wire =
            OrderBookWire::from_str(&self.orderbook_wire).map_err(|e| anyhow::anyhow!(e))?;
        if self.orderbook_markets != crate::generators::orderbook::DEFAULT_MARKETS
            && !matches!(mix, Mix::OrderBookBatch(_))
        {
            anyhow::bail!("--orderbook-markets != 3 requires --mix orderbook-batch");
        }
        if orderbook_wire != OrderBookWire::Dxa2 && !matches!(mix, Mix::OrderBookBatch(_)) {
            anyhow::bail!(
                "--orderbook-wire {} requires --mix orderbook-batch",
                orderbook_wire.as_str()
            );
        }
        if orderbook_wire == OrderBookWire::Dxa3
            && usize::from(self.orderbook_markets)
                > crate::generators::orderbook_wire::DXA3_MAX_MARKETS
        {
            anyhow::bail!(
                "--orderbook-markets ({}) exceeds DXA3 market table cap ({}) when using --orderbook-wire dxa3",
                self.orderbook_markets,
                crate::generators::orderbook_wire::DXA3_MAX_MARKETS
            );
        }
        let rpc_urls: Result<Vec<Url>, _> = self
            .rpc_endpoints
            .split(',')
            .map(str::trim)
            .filter(|url| !url.is_empty())
            .map(|trimmed| {
                Url::parse(trimmed)
                    .map_err(|e| anyhow::anyhow!("Invalid RPC URL '{}': {}", trimmed, e))
            })
            .collect();
        let rpc_urls = rpc_urls?;

        if rpc_urls.is_empty() {
            anyhow::bail!("At least one RPC endpoint URL is required");
        }

        let primary_rpc = rpc_urls[0].clone();

        // Parse validator URLs if provided
        let validator_urls = self
            .validators
            .map(|validators_str| {
                validators_str
                    .split(',')
                    .map(|url| url.trim().to_string())
                    .filter(|url| !url.is_empty())
                    .collect()
            })
            .unwrap_or_default();

        let submission_method =
            SubmissionMethod::from_str(&self.submission_method).map_err(|e| anyhow::anyhow!(e))?;
        let evm_tokens = parse_env_addresses("BENCH_EVM_TOKENS", get_env("BENCH_EVM_TOKENS")?)?;
        let evm_pairs = parse_env_addresses("BENCH_EVM_PAIRS", get_env("BENCH_EVM_PAIRS")?)?;
        let evm_nfts = parse_env_addresses("BENCH_EVM_NFTS", get_env("BENCH_EVM_NFTS")?)?;

        Ok(Config {
            rpc_urls,
            rpc: primary_rpc,
            ws: self.ws,
            metrics: self.metrics,
            validator_urls,
            test_mode,
            execution_mode,
            tx_count: self.txs,
            sender_count: self.senders,
            wave_count: self.waves,
            wave_delay_ms: self.wave_delay_ms,
            duration_secs: self.duration,
            target_tps: self.tps,
            worker_count: self.workers,
            batch_size: self.batch_size,
            rpc_batch_size: self.rpc_batch_size,
            submission_method,
            retry_profile: self.retry_profile,
            finality_confirmations: self.finality_confirmations,
            receipt_concurrency: self.receipt_concurrency,
            output: self.out,
            quiet: self.quiet,
            chain_id: self.chain_id,
            bench_name: self.bench_name,
            fund: self.fund,
            sender_keys: vec![],
            evm_tokens,
            evm_pairs,
            evm_nfts,
            mix,
            orderbook_markets: self.orderbook_markets,
            orderbook_wire,
        })
    }
}

fn parse_env_addresses(var_name: &str, raw: Option<String>) -> anyhow::Result<Vec<Address>> {
    raw.map(|raw| parse_address_list(var_name, &raw))
        .unwrap_or_else(|| Ok(vec![]))
}

fn parse_address_list(var_name: &str, raw: &str) -> anyhow::Result<Vec<Address>> {
    raw.split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| {
            Address::from_str(value).map_err(|err| {
                anyhow::anyhow!("Invalid address in {} '{}': {}", var_name, value, err)
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_submission_method_http_parsing() {
        let method = SubmissionMethod::from_str("http").expect("failed to parse http");
        assert_eq!(method, SubmissionMethod::Http);
    }

    #[test]
    fn test_submission_method_websocket_parsing() {
        let method = SubmissionMethod::from_str("websocket").expect("failed to parse websocket");
        assert_eq!(method, SubmissionMethod::WebSocket);
    }

    #[test]
    fn test_submission_method_ws_parsing() {
        let method = SubmissionMethod::from_str("ws").expect("failed to parse ws");
        assert_eq!(method, SubmissionMethod::WebSocket);
    }

    #[test]
    fn test_submission_method_case_insensitive() {
        let method = SubmissionMethod::from_str("HTTP").expect("failed to parse HTTP");
        assert_eq!(method, SubmissionMethod::Http);

        let method = SubmissionMethod::from_str("WebSocket").expect("failed to parse WebSocket");
        assert_eq!(method, SubmissionMethod::WebSocket);
    }

    #[test]
    fn test_submission_method_invalid() {
        let result = SubmissionMethod::from_str("invalid");
        assert!(result.is_err());
    }

    /// Helper to build an `Args` with sensible defaults for testing.
    fn make_args(rpc_endpoints: &str, submission_method: &str) -> Args {
        Args {
            rpc_endpoints: rpc_endpoints.to_string(),
            ws: url::Url::parse("ws://localhost:8546").unwrap(),
            metrics: None,
            validators: None,
            test: "transfer".to_string(),
            execution: "burst".to_string(),
            mix: "default".into(),
            orderbook_batch_size: crate::generators::orderbook::DEFAULT_BATCH_SIZE,
            orderbook_markets: crate::generators::orderbook::DEFAULT_MARKETS,
            orderbook_wire: "dxa2".into(),
            txs: 100,
            senders: 10,
            waves: 4,
            wave_delay_ms: 0,
            duration: 60,
            tps: 100,
            workers: 8,
            batch_size: 50,
            rpc_batch_size: 1,
            submission_method: submission_method.to_string(),
            retry_profile: "light".to_string(),
            finality_confirmations: 0,
            receipt_concurrency: 4,
            out: std::path::PathBuf::from("test-report.json"),
            quiet: true,
            chain_id: 19803,
            bench_name: "evm_bench_v1".to_string(),
            fund: false,
            setup: false,
            update_targets: false,
            targets_branch: "main".to_string(),
            targets_dir: None,
        }
    }

    #[test]
    fn test_args_into_config_http_method() {
        let args = make_args("http://localhost:8545", "http");
        let config = args.into_config().expect("into_config failed");
        assert_eq!(config.submission_method, SubmissionMethod::Http);
    }

    #[test]
    fn test_args_into_config_ws_method() {
        let args = make_args("http://localhost:8545", "ws");
        let config = args.into_config().expect("into_config failed");
        assert_eq!(config.submission_method, SubmissionMethod::WebSocket);
    }

    #[test]
    fn test_args_into_config_multi_endpoint() {
        let args = make_args("http://a:8545,http://b:8545", "http");
        let config = args.into_config().expect("into_config failed");
        assert_eq!(config.rpc_urls.len(), 2);
        assert_eq!(config.rpc_urls[0].host_str(), Some("a"));
        assert_eq!(config.rpc_urls[1].host_str(), Some("b"));
        // Primary RPC should be the first endpoint
        assert_eq!(config.rpc.host_str(), Some("a"));
    }

    #[test]
    fn test_args_into_config_ignores_blank_endpoints() {
        let args = make_args(" http://a:8545 , , http://b:8545 , ", "http");
        let config = args.into_config().expect("into_config failed");
        assert_eq!(config.rpc_urls.len(), 2);
        assert_eq!(config.rpc_urls[0].host_str(), Some("a"));
        assert_eq!(config.rpc_urls[1].host_str(), Some("b"));
    }

    #[test]
    fn test_args_into_config_requires_at_least_one_endpoint() {
        let args = make_args(" ,  , ", "http");
        let result = args.into_config();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("At least one RPC endpoint URL is required")
        );
    }

    #[test]
    fn test_invalid_test_mode_errors() {
        let mut args = make_args("http://localhost:8545", "http");
        args.test = "unknown".into();
        let result = args.into_config();
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Unknown test mode"), "got: {msg}");
    }

    #[test]
    fn test_invalid_execution_mode_errors() {
        let mut args = make_args("http://localhost:8545", "http");
        args.execution = "unknown".into();
        let result = args.into_config();
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Unknown execution mode"), "got: {msg}");
    }

    #[test]
    fn judged_mix_requires_evm_sustained() {
        let mut args = make_args("http://localhost:8545", "http");
        args.mix = "judged".into();
        let err = args
            .clone()
            .into_config()
            .expect_err("transfer burst refused");
        assert!(err.to_string().contains("--mix judged requires"));
        args.test = "evm".into();
        args.execution = "sustained".into();
        assert_eq!(args.into_config().expect("evm sustained").mix, Mix::Judged);
        let mut bad = make_args("http://localhost:8545", "http");
        bad.mix = "other".into();
        assert!(bad.into_config().is_err());
    }

    #[test]
    fn test_into_config_evm_test_mode() {
        let mut args = make_args("http://localhost:8545", "http");
        args.test = "evm".into();
        let config = args.into_config().unwrap();
        assert_eq!(config.test_mode, TestMode::Evm);
    }

    #[test]
    fn test_into_config_sustained_execution_mode() {
        let mut args = make_args("http://localhost:8545", "http");
        args.execution = "sustained".into();
        let config = args.into_config().unwrap();
        assert_eq!(config.execution_mode, ExecutionMode::Sustained);
    }

    #[test]
    fn test_into_config_ceiling_execution_mode() {
        let mut args = make_args("http://localhost:8545", "http");
        args.execution = "ceiling".into();
        let config = args.into_config().unwrap();
        assert_eq!(config.execution_mode, ExecutionMode::Ceiling);
    }

    #[test]
    fn test_into_config_with_validators() {
        let mut args = make_args("http://localhost:8545", "http");
        args.validators = Some("http://v1:8545,http://v2:8545".into());
        let config = args.into_config().unwrap();
        assert_eq!(config.validator_urls.len(), 2);
        assert_eq!(config.validator_urls[0], "http://v1:8545");
        assert_eq!(config.validator_urls[1], "http://v2:8545");
    }

    #[test]
    fn test_into_config_with_empty_validators() {
        let mut args = make_args("http://localhost:8545", "http");
        args.validators = Some("".into());
        let config = args.into_config().unwrap();
        assert!(config.validator_urls.is_empty());
    }

    #[test]
    fn test_into_config_preserves_all_fields() {
        let mut args = make_args("http://localhost:8545", "http");
        args.chain_id = 1;
        args.bench_name = "my_bench".into();
        args.fund = true;
        args.duration = 120;
        args.tps = 500;
        args.txs = 2000;
        args.senders = 50;
        args.waves = 16;
        args.wave_delay_ms = 50;
        args.workers = 16;
        args.batch_size = 200;
        args.receipt_concurrency = 7;
        args.quiet = false;

        let config = args.into_config().unwrap();
        assert_eq!(config.chain_id, 1);
        assert_eq!(config.bench_name, "my_bench");
        assert!(config.fund);
        assert_eq!(config.duration_secs, 120);
        assert_eq!(config.target_tps, 500);
        assert_eq!(config.tx_count, 2000);
        assert_eq!(config.sender_count, 50);
        assert_eq!(config.wave_count, 16);
        assert_eq!(config.wave_delay_ms, 50);
        assert_eq!(config.worker_count, 16);
        assert_eq!(config.batch_size, 200);
        assert_eq!(config.receipt_concurrency, 7);
        assert!(!config.quiet);
    }

    #[test]
    fn test_multi_endpoint_with_spaces() {
        let args = make_args("http://a:8545 , http://b:8545 , http://c:8545", "http");
        let config = args.into_config().unwrap();
        assert_eq!(config.rpc_urls.len(), 3);
        assert_eq!(config.rpc_urls[0].host_str(), Some("a"));
        assert_eq!(config.rpc_urls[1].host_str(), Some("b"));
        assert_eq!(config.rpc_urls[2].host_str(), Some("c"));
    }

    #[test]
    fn test_invalid_rpc_url_errors() {
        let args = make_args("not-a-url", "http");
        let result = args.into_config();
        assert!(result.is_err());
        let msg = result.unwrap_err().to_string();
        assert!(msg.contains("Invalid RPC URL"), "got: {msg}");
    }

    #[test]
    fn receipt_concurrency_is_configurable_and_rejects_zero() {
        let mut args =
            Args::try_parse_from(["evm-benchmark", "--receipt-concurrency", "2"]).unwrap();
        assert_eq!(args.receipt_concurrency, 2);
        args.receipt_concurrency = 0;
        assert!(
            args.into_config()
                .unwrap_err()
                .to_string()
                .contains("--receipt-concurrency must be greater than 0")
        );
    }

    #[test]
    fn test_batch_size_zero_errors_before_submitter_panic() {
        let mut args = make_args("http://localhost:8545", "http");
        args.batch_size = 0;

        let result = args.into_config();
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("--batch-size must be greater than 0")
        );
    }

    #[test]
    fn test_zero_count_arguments_are_rejected() {
        for (field, expected) in [
            ("txs", "--txs must be greater than 0"),
            ("senders", "--senders must be greater than 0"),
            ("workers", "--workers must be greater than 0"),
            ("waves", "--waves must be greater than 0"),
        ] {
            let mut args = make_args("http://localhost:8545", "http");
            match field {
                "txs" => args.txs = 0,
                "senders" => args.senders = 0,
                "workers" => args.workers = 0,
                "waves" => args.waves = 0,
                _ => unreachable!(),
            }

            let result = args.into_config();
            assert!(result.is_err(), "{field}=0 should fail");
            assert!(
                result.unwrap_err().to_string().contains(expected),
                "{field}=0 should mention {expected}"
            );
        }
    }

    #[test]
    fn test_evm_contract_env_vars_are_parsed() {
        let config = make_args("http://localhost:8545", "http")
            .into_config_with_env(|name| {
                Ok(match name {
                    "BENCH_EVM_TOKENS" => Some(
                        "0x0000000000000000000000000000000000000001, 0x0000000000000000000000000000000000000002"
                            .to_string(),
                    ),
                    "BENCH_EVM_PAIRS" => {
                        Some("0x0000000000000000000000000000000000000003".to_string())
                    }
                    "BENCH_EVM_NFTS" => {
                        Some("0x0000000000000000000000000000000000000004".to_string())
                    }
                    _ => None,
                })
            })
            .expect("env contract addresses should parse");

        assert_eq!(config.evm_tokens.len(), 2);
        assert_eq!(config.evm_tokens[0], Address::with_last_byte(1));
        assert_eq!(config.evm_tokens[1], Address::with_last_byte(2));
        assert_eq!(config.evm_pairs, vec![Address::with_last_byte(3)]);
        assert_eq!(config.evm_nfts, vec![Address::with_last_byte(4)]);
    }

    #[test]
    fn test_invalid_evm_contract_env_var_errors() {
        let result = make_args("http://localhost:8545", "http").into_config_with_env(|name| {
            Ok(match name {
                "BENCH_EVM_TOKENS" => Some("0xnot-an-address".to_string()),
                _ => None,
            })
        });
        assert!(result.is_err());
        assert!(
            result
                .unwrap_err()
                .to_string()
                .contains("Invalid address in BENCH_EVM_TOKENS")
        );
    }

    #[test]
    fn orderbook_scaling_and_rpc_batch_flags_parse_and_validate() {
        let args = Args::try_parse_from([
            "evm-benchmark",
            "--test",
            "evm",
            "--execution",
            "sustained",
            "--mix",
            "orderbook-batch",
            "--orderbook-markets",
            "16",
            "--orderbook-batch-size",
            "128",
            "--orderbook-wire",
            "dxa3",
            "--rpc-batch-size",
            "16",
            "--senders",
            "640",
        ])
        .unwrap();
        let config = args.into_config().unwrap();
        assert_eq!(config.orderbook_markets, 16);
        assert_eq!(config.orderbook_wire, OrderBookWire::Dxa3);
        assert_eq!(config.rpc_batch_size, 16);
        assert_eq!(config.mix, Mix::OrderBookBatch(128));
        assert_eq!(config.sender_count, 640);

        let mut zero_rpc_batch = make_args("http://localhost:8545", "http");
        zero_rpc_batch.rpc_batch_size = 0;
        assert!(
            zero_rpc_batch
                .into_config()
                .unwrap_err()
                .to_string()
                .contains("--rpc-batch-size must be between 1 and")
        );

        let mut huge_rpc_batch = make_args("http://localhost:8545", "http");
        huge_rpc_batch.rpc_batch_size = MAX_RPC_BATCH_SIZE + 1;
        assert!(huge_rpc_batch.into_config().is_err());

        let mut max_rpc_batch = make_args("http://localhost:8545", "http");
        max_rpc_batch.rpc_batch_size = MAX_RPC_BATCH_SIZE;
        assert_eq!(
            max_rpc_batch.into_config().unwrap().rpc_batch_size,
            MAX_RPC_BATCH_SIZE
        );

        let mut bad_wire_mix = make_args("http://localhost:8545", "http");
        bad_wire_mix.orderbook_wire = "dxa3".into();
        assert!(bad_wire_mix.into_config().is_err());

        let mut bad_markets_mix = make_args("http://localhost:8545", "http");
        bad_markets_mix.orderbook_markets = 16;
        assert!(bad_markets_mix.into_config().is_err());

        // DXA3 enforces canonical 64-market cap upfront; DXA2 supports up to 256.
        let mut dxa3_too_many_markets = Args::try_parse_from([
            "evm-benchmark",
            "--test",
            "evm",
            "--execution",
            "sustained",
            "--mix",
            "orderbook-batch",
            "--orderbook-markets",
            "65",
            "--orderbook-wire",
            "dxa3",
        ])
        .unwrap();
        assert!(dxa3_too_many_markets.clone().into_config().is_err());
        dxa3_too_many_markets.orderbook_markets = 64;
        assert!(dxa3_too_many_markets.clone().into_config().is_ok());
        dxa3_too_many_markets.orderbook_markets = 65;
        dxa3_too_many_markets.orderbook_wire = "dxa2".into();
        assert!(dxa3_too_many_markets.into_config().is_ok());
    }
}
