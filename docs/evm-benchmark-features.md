# Load generation limits

Check [execution modes](../crates/evm-benchmark/src/modes) and [configuration](../crates/evm-benchmark/src/config.rs). Sustained submission can fall behind due to timer resolution or RPC response time. Check worker headroom before attributing saturation to the chain. Batch size alone will not raise sustained worker concurrency.
