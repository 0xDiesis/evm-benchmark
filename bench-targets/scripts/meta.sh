#!/usr/bin/env bash
# meta.sh — sourced by benchmark scripts to generate run metadata.
# Usage: source this file, then call generate_meta <output_path> <chain> <mode> <env> <tag>

META_SCRIPT_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
BENCH_REPO_DIR="$(cd "${META_SCRIPT_DIR}/../.." && pwd)"
HARNESS_CARGO="${BENCH_REPO_DIR}/crates/evm-benchmark/Cargo.toml"

generate_meta() {
    local output_path="$1" chain="$2" mode="$3" env="$4" tag="$5"

    local git_sha git_branch harness_version
    git_sha="$(git -C "${BENCH_REPO_DIR}" rev-parse HEAD 2>/dev/null || echo "unknown")"
    git_branch="$(git -C "${BENCH_REPO_DIR}" branch --show-current 2>/dev/null || echo "unknown")"
    harness_version="$(sed -n 's/^version *= *"\(.*\)"/\1/p' "${HARNESS_CARGO}" 2>/dev/null | head -1)"

    # A Diesis fleet started by fleet.py records how its validators run (file-log level, outcome
    # rule); "{}" when the fleet was started some other way.
    local fleet_provenance="{}"
    if [[ "${chain}" == "diesis" ]]; then
        local results_base="${RESULTS_BASE:-${BENCH_RESULTS_BASE:-${BENCH_REPO_DIR}/bench-targets/results}}"
        fleet_provenance="$(BENCH_RESULTS_BASE="${results_base}" python3 \
            "${BENCH_REPO_DIR}/bench-targets/chains/diesis/fleet.py" provenance 2>/dev/null || echo '{}')"
    fi

    BENCH_META_FLEET_PROVENANCE="${fleet_provenance}" python3 -c "
import json, os, subprocess, platform

def env_or(key, default):
    return os.environ.get(key, default)

def env_first(keys, default):
    for key in keys:
        value = os.environ.get(key)
        if value not in (None, ''):
            return value
    return default

# --- chain config ---
chain_config = {}
if '${chain}' == 'diesis':
    chain_config = {
        'profile':                 env_or('E2E_PROFILE',               ''),
        'block_period':            env_or('E2E_BLOCK_PERIOD',          '100ms'),
        'ordering_window':         env_or('E2E_ORDERING_WINDOW',       '15ms'),
        'min_round_delay':         env_or('E2E_MIN_ROUND_DELAY',       '10ms'),
        'leader_timeout':          env_or('E2E_LEADER_TIMEOUT',        ''),
        'max_block_txs':           int(env_or('E2E_MAX_BLOCK_TX_COUNT', '5000')),
        'max_execution_lag':       int(env_or('E2E_MAX_EXECUTION_LAG', '32')),
        'max_proposal_txs':        int(env_or('E2E_MAX_PROPOSAL_TX_COUNT',  '2048')),
        'max_proposal_bytes':      int(env_or('E2E_MAX_PROPOSAL_BYTES',  '524288')),
        'referenced_payloads':      env_or('E2E_REFERENCED_PAYLOADS',  'false'),
        'max_payload_batches':      int(env_or('E2E_MAX_PAYLOAD_BATCHES', '8192')),
        'max_gas_per_proposal':    int(env_or('E2E_MAX_GAS_PER_PROPOSAL', '30000000')),
        'tx_selection_mode':        env_or('E2E_TX_SELECTION_MODE', 'adaptive-partitioned'),
        'tx_source_lookahead_multiplier': int(env_or('E2E_TX_SOURCE_LOOKAHEAD_MULTIPLIER', '8')),
        'tx_source_max_scan':       int(env_or('E2E_TX_SOURCE_MAX_SCAN', '32768')),
        'tx_partition_fallback_fill': env_or('E2E_TX_PARTITION_FALLBACK_FILL', 'true'),
        'propagation_delay_stop_threshold': int(env_or('E2E_PROPAGATION_DELAY_STOP_THRESHOLD', '40')),
        'dag_inbound_burst_drain_limit': int(env_or('E2E_DAG_INBOUND_BURST_DRAIN_LIMIT', '128')),
        'dag_validator_inbound_channel_capacity': int(env_or('E2E_DAG_VALIDATOR_INBOUND_CHANNEL_CAPACITY', '2048')),
        'dag_nonvalidator_inbound_channel_capacity': int(env_or('E2E_DAG_NONVALIDATOR_INBOUND_CHANNEL_CAPACITY', '8192')),
        'dag_peer_event_channel_capacity': int(env_or('E2E_DAG_PEER_EVENT_CHANNEL_CAPACITY', '1024')),
        'dag_peer_command_channel_capacity': int(env_or('E2E_DAG_PEER_COMMAND_CHANNEL_CAPACITY', '1024')),
        'quic_hedge_rlpx_min_bytes': int(env_first(['E2E_QUIC_HEDGE_RLPX_MIN_BYTES', 'DIESIS_QUIC_HEDGE_RLPX_MIN_BYTES'], '65536')),
        'quic_hedge_rlpx_broadcast_min_bytes': int(env_first(['E2E_QUIC_HEDGE_RLPX_BROADCAST_MIN_BYTES', 'DIESIS_QUIC_HEDGE_RLPX_BROADCAST_MIN_BYTES'], '0')),
        'parallel_execution':      env_or('E2E_MPT_PARALLEL_EXECUTION', 'false'),
        'fec_enabled':             env_or('E2E_FEC_ENABLED',           'true'),
        'fec_redundancy_ratio':    env_or('E2E_FEC_REDUNDANCY_RATIO',  '0.33'),
        'fec_min_message_size':    int(env_or('E2E_FEC_MIN_MESSAGE_SIZE', '1024')),
        'fec_target_data_shreds':  int(env_or('E2E_FEC_TARGET_DATA_SHREDS', '16')),
        'fec_max_groups_per_peer':  int(env_or('E2E_FEC_MAX_GROUPS_PER_PEER', '512')),
        'fec_max_concurrent_shred_sends_per_peer': int(env_or('E2E_FEC_MAX_CONCURRENT_SHRED_SENDS_PER_PEER', '16')),
        'txpool_max_account_slots': int(env_or('E2E_TXPOOL_MAX_ACCOUNT_SLOTS', '5000')),
    }
    try:
        provenance = json.loads(os.environ.get('BENCH_META_FLEET_PROVENANCE') or '{}')
    except ValueError:
        provenance = {}
    chain_config['validator_file_log_filter'] = provenance.get('file_log_filter')
    chain_config['validator_file_log_filter_source'] = provenance.get('file_log_filter_source')
    chain_config['outcome_signature_rule'] = provenance.get('outcome_signature_rule')
else:
    chain_config = {
        'chain': '${chain}',
        'node_count': int(env_or('E2E_NODE_COUNT', '1')),
    }

# --- bench params ---
bench_params = {
    'txs':        int(env_or('BENCH_TXS',        '2000')),
    'senders':    int(env_or('BENCH_SENDERS',     '200')),
    'batch_size': int(env_or('BENCH_BATCH_SIZE',  '200')),
    'workers':    int(env_or('BENCH_WORKERS',     '8')),
    'tps':        int(env_or('BENCH_TPS',         '200')),
    'duration':   int(env_or('BENCH_DURATION',    '30')),
    'finality_confirmations': int(env_or('BENCH_FINALITY_CONFIRMATIONS', '0')),
    'latency_basis': env_or('BENCH_LATENCY_BASIS', 'submit_to_first_receipt'),
    'test_mode':  env_or('BENCH_TEST_MODE',   'transfer'),
    'mix':        env_or('BENCH_MIX',         'default'),
    'prometheus_after_settle_secs': float(env_or('BENCH_PROMETHEUS_AFTER_SETTLE_SECS', '5')),
}

# --- system info ---
uname_s = platform.system()
uname_m = platform.machine()

try:
    cpus = int(subprocess.check_output(['nproc'], stderr=subprocess.DEVNULL).strip())
except Exception:
    try:
        cpus = int(subprocess.check_output(
            ['sysctl', '-n', 'hw.ncpu'], stderr=subprocess.DEVNULL).strip())
    except Exception:
        cpus = 0

try:
    with open('/proc/meminfo') as f:
        for line in f:
            if line.startswith('MemTotal'):
                mem_kb = int(line.split()[1])
                memory_gb = round(mem_kb / 1024 / 1024, 1)
                break
        else:
            raise FileNotFoundError
except Exception:
    try:
        mem_bytes = int(subprocess.check_output(
            ['sysctl', '-n', 'hw.memsize'], stderr=subprocess.DEVNULL).strip())
        memory_gb = round(mem_bytes / 1024**3, 1)
    except Exception:
        memory_gb = 0

system_info = {
    'os':        uname_s,
    'arch':      uname_m,
    'cpus':      cpus,
    'memory_gb': memory_gb,
}

# --- assemble ---
from datetime import datetime, timezone
meta = {
    'timestamp':       datetime.now(timezone.utc).strftime('%Y-%m-%dT%H:%M:%SZ'),
    'chain':           '${chain}',
    'mode':            '${mode}',
    'env':             '${env}',
    'tag':             '${tag}',
    'git_sha':         '${git_sha}',
    'git_branch':      '${git_branch}',
    'harness_version': '${harness_version}',
    'chain_config':    chain_config,
    'bench_params':    bench_params,
    'system':          system_info,
}

with open('${output_path}', 'w') as f:
    json.dump(meta, f, indent=2)
    f.write('\n')
"
    echo "Wrote metadata to ${output_path}"
}
