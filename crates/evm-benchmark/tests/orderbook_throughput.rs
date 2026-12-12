//! High-throughput local mock HTTP JSON-RPC sink integration tests for the
//! upgraded partitioned `sustained` order-book driver (DXA2 & DXA3).
//!
//! Verifies:
//! - >= 200,000 offered actions/sec in release builds (and high throughput in debug),
//! - JSON-RPC batching (`--rpc-batch-size`),
//! - 16 parallel markets (v0 + v1), large batches (64 / 128),
//! - strict per-sender monotonic nonces with zero gaps or out-of-order arrivals,
//! - disjoint per-worker sender ownership,
//! - zero cancel exhaustion and strictly bounded live deep orders per market (< 32,768).

use alloy_consensus::{SignableTransaction, Transaction, TxEnvelope};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256, U256, keccak256};
use alloy_signer_local::PrivateKeySigner;
use evm_benchmark::Config;
use evm_benchmark::config::SubmissionMethod;
use evm_benchmark::generators::judged_mix::{MAX_ACTIVE_ORDERS_PER_MARKET, TAKER_LOTS};
use evm_benchmark::generators::orderbook;
use evm_benchmark::generators::orderbook_wire::{
    ACTION_ACCEPTED_TOPIC, COMPACT_BATCH_LOG_V3_TOPIC, DXA3_FLAG_COMPACT_BATCH_LOG,
    DXA3_PACKED_POST_ONLY, DXA3_PACKED_SIDE_SELL, DecodedDxa3Action, OrderBookWire,
    TRADE_FILL_TOPIC, abi_unwrap_v2, decode_dxa3_wire,
};
use evm_benchmark::generators::spot_book;
use evm_benchmark::modes::run_sustained;
use evm_benchmark::types::{ExecutionMode, Mix, TestMode};
use parking_lot::Mutex;
use serde::Deserialize;
use std::collections::{HashMap, HashSet};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};

/// Serialize throughput tests so each test gets dedicated CPU cores during its timed load window.
static THROUGHPUT_LOCK: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();

fn throughput_lock() -> &'static tokio::sync::Mutex<()> {
    THROUGHPUT_LOCK.get_or_init(|| tokio::sync::Mutex::new(()))
}

#[derive(Deserialize)]
struct BatchRpcCall {
    method: String,
    id: usize,
    params: Vec<String>,
}

#[derive(Default)]
struct RecordedBatch {
    conn_id: usize,
    seq: u64,
    raw_txs: Vec<Vec<u8>>,
}

struct MockSinkState {
    setup_nonces: Mutex<HashMap<Address, u64>>,
    taker_envelopes: Mutex<HashMap<B256, Arc<TxEnvelope>>>,
    taker_reads: AtomicUsize,
    setup_hashes: Mutex<HashSet<B256>>,
    seeded_markets: Mutex<HashSet<B256>>,
    created_market_calls: AtomicUsize,
    load_hashes: Mutex<Vec<B256>>,
    recorded_batches: Mutex<Vec<RecordedBatch>>,
    seq: AtomicU64,
    next_conn_id: AtomicUsize,
    rpc_batch_posts: AtomicUsize,
    max_rpc_batch_len: AtomicUsize,
    expected_batch_size: usize,
    reject_dxa3_takers: AtomicBool,
}

impl MockSinkState {
    fn new(expected_batch_size: usize) -> Self {
        Self {
            setup_nonces: Mutex::new(HashMap::new()),
            taker_envelopes: Mutex::default(),
            taker_reads: AtomicUsize::new(0),
            setup_hashes: Mutex::new(HashSet::new()),
            seeded_markets: Mutex::new(HashSet::new()),
            created_market_calls: AtomicUsize::new(0),
            load_hashes: Mutex::new(Vec::new()),
            recorded_batches: Mutex::new(Vec::new()),
            seq: AtomicU64::new(0),
            next_conn_id: AtomicUsize::new(0),
            rpc_batch_posts: AtomicUsize::new(0),
            max_rpc_batch_len: AtomicUsize::new(0),
            expected_batch_size,
            reject_dxa3_takers: AtomicBool::new(false),
        }
    }
}

async fn read_http_request(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Option<Vec<u8>> {
    let mut tmp = [0u8; 16 * 1024];
    let header_end = loop {
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break pos + 4;
        }
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    };

    let headers_str = std::str::from_utf8(&buf[..header_end]).ok()?;
    let content_len = headers_str
        .lines()
        .find_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .unwrap_or(0);

    let total_len = header_end + content_len;
    while buf.len() < total_len {
        match stream.read(&mut tmp).await {
            Ok(0) | Err(_) => return None,
            Ok(n) => buf.extend_from_slice(&tmp[..n]),
        }
    }

    let body = buf[header_end..total_len].to_vec();
    buf.drain(..total_len);
    Some(body)
}

async fn write_http_json(stream: &mut TcpStream, body: &[u8]) -> std::io::Result<()> {
    let header = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: keep-alive\r\n\r\n",
        body.len()
    );
    stream.write_all(header.as_bytes()).await?;
    stream.write_all(body).await?;
    Ok(())
}

fn probe_v2_return_hex(data_hex: &str, expected_size: usize) -> String {
    let raw = hex::decode(data_hex.trim_start_matches("0x")).unwrap_or_default();
    let is_cancel_probe = abi_unwrap_v2(&raw)
        .map(|wire| {
            if wire.starts_with(b"DXA3") {
                decode_dxa3_wire(wire)
                    .map(|b| {
                        matches!(
                            b.actions.first(),
                            Some(DecodedDxa3Action::CancelByClientOrderId { .. })
                        )
                    })
                    .unwrap_or(false)
            } else if wire.starts_with(b"DXA2") && wire.len() > 12 {
                wire[12] == 3
            } else {
                false
            }
        })
        .unwrap_or(false);

    let (accepted, rejected) = if is_cancel_probe {
        (0u64, expected_size as u64)
    } else {
        (expected_size as u64, 0u64)
    };
    let mut out = [0u8; 96];
    out[32..64].copy_from_slice(&U256::from(accepted).to_be_bytes::<32>());
    out[64..96].copy_from_slice(&U256::from(rejected).to_be_bytes::<32>());
    format!("0x{}", hex::encode(out))
}

fn recover_legacy_sender(envelope: &TxEnvelope) -> Address {
    let TxEnvelope::Legacy(signed) = envelope else {
        panic!("expected signed legacy transaction");
    };
    signed
        .signature()
        .recover_address_from_prehash(&signed.tx().signature_hash())
        .expect("valid secp256k1 signature")
}

fn handle_single_rpc(body: &[u8], state: &MockSinkState) -> Vec<u8> {
    let req: serde_json::Value = serde_json::from_slice(body).expect("valid single JSON-RPC");
    let id = req.get("id").cloned().unwrap_or(serde_json::json!(1));
    let method = req
        .get("method")
        .and_then(|v| v.as_str())
        .unwrap_or_default();

    let resp = match method {
        "eth_blockNumber" => {
            let has_load = !state.load_hashes.lock().is_empty();
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": if has_load { "0x11" } else { "0x10" }
            })
        }
        "eth_gasPrice" => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": "0x3b9aca00"
        }),
        "eth_getTransactionCount" => {
            let addr_str = req["params"][0].as_str().unwrap_or_default();
            let addr = Address::from_str(addr_str).expect("valid address");
            let nonce = state.setup_nonces.lock().get(&addr).copied().unwrap_or(0);
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": format!("0x{nonce:x}")
            })
        }
        "eth_call" => {
            let to = req["params"][0]["to"].as_str().unwrap_or_default();
            let to_addr = Address::from_str(to).unwrap_or(Address::ZERO);
            if to_addr == spot_book::SPOT_BOOK {
                let data = req["params"][0]["data"].as_str().unwrap_or_default();
                let res = probe_v2_return_hex(data, state.expected_batch_size);
                serde_json::json!({"jsonrpc": "2.0", "id": id, "result": res})
            } else {
                // createSpotMarket / createSpotMarketV1 preflight succeeds.
                serde_json::json!({
                    "jsonrpc": "2.0",
                    "id": id,
                    "result": format!("{:?}", B256::with_last_byte(1))
                })
            }
        }
        "eth_sendRawTransaction" => {
            let raw_hex = req["params"][0].as_str().unwrap_or_default();
            let raw = hex::decode(raw_hex.trim_start_matches("0x")).expect("valid raw tx hex");
            let hash = keccak256(&raw);
            let envelope =
                TxEnvelope::decode_2718(&mut raw.as_slice()).expect("valid EIP-2718 setup tx");
            let sender = recover_legacy_sender(&envelope);
            if envelope.to() == Some(spot_book::MARKETS) {
                state.created_market_calls.fetch_add(1, Ordering::Relaxed);
            } else if envelope.to() == Some(spot_book::SPOT_BOOK) {
                let input = envelope.input();
                if let Ok(wire) = abi_unwrap_v2(input)
                    && wire.starts_with(b"DXA2")
                    && wire.len() >= 12
                {
                    let count = u16::from_be_bytes([wire[8], wire[9]]) as usize;
                    let mut off = 12;
                    for _ in 0..count {
                        let rec_len = u16::from_be_bytes([wire[off + 2], wire[off + 3]]) as usize;
                        let market = B256::from_slice(&wire[off + 20..off + 52]);
                        state.seeded_markets.lock().insert(market);
                        off += rec_len;
                    }
                } else if input.len() >= 36 {
                    // Direct submitLimitOrder(bytes32 marketId, ...)
                    state
                        .seeded_markets
                        .lock()
                        .insert(B256::from_slice(&input[4..36]));
                }
            }
            let mut nonces = state.setup_nonces.lock();
            let next = nonces.entry(sender).or_insert(0);
            *next = (*next).max(envelope.nonce() + 1);
            state.setup_hashes.lock().insert(hash);
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": format!("{hash:?}")
            })
        }
        "eth_getTransactionReceipt" => {
            let hash = req["params"][0].as_str().unwrap();
            serde_json::json!({"jsonrpc":"2.0","id":id,"result":receipt(state,hash)})
        }
        "eth_getBlockReceipts" => serde_json::json!({
            "jsonrpc": "2.0",
            "id": id,
            "result": []
        }),
        "eth_getBlockByNumber" => {
            let hashes: Vec<String> = state
                .load_hashes
                .lock()
                .iter()
                .map(|h| format!("{h:?}"))
                .collect();
            serde_json::json!({
                "jsonrpc": "2.0",
                "id": id,
                "result": {
                    "number": "0x11",
                    "hash": format!("{:?}", B256::repeat_byte(0xab)),
                    "transactions": hashes
                }
            })
        }
        other => panic!("unexpected mock JSON-RPC method: {other}"),
    };
    serde_json::to_vec(&resp).unwrap()
}

fn receipt(state: &MockSinkState, hash_str: &str) -> serde_json::Value {
    let hash = B256::from_str(hash_str).unwrap();
    // Model a node acknowledging admission first. Build the matching receipt
    // only when queried and never hold the shared lock while serializing it.
    let taker = state.taker_envelopes.lock().get(&hash).cloned();
    if let Some(taker) = taker {
        state.taker_reads.fetch_add(1, Ordering::Relaxed);
        return simulated_taker_receipt(&taker, hash);
    }
    if !state.setup_hashes.lock().contains(&hash) && !state.load_hashes.lock().contains(&hash) {
        return serde_json::Value::Null;
    }
    serde_json::json!({"transactionHash":hash,"blockNumber":"0x11","blockHash":B256::repeat_byte(0xab),
        "transactionIndex":"0x0","gasUsed":"0x5208","cumulativeGasUsed":"0x5208","status":"0x1",
        "from": Address::ZERO, "to":spot_book::SPOT_BOOK,"logs":[]})
}

fn scalar(data: &mut Vec<u8>, x: u64) {
    if x < 128 {
        data.push(x as u8);
        return;
    }
    let bytes = x.to_be_bytes();
    let significant = &bytes[(x.leading_zeros() / 8) as usize..];
    data.push(128 + significant.len() as u8);
    data.extend_from_slice(significant);
}

// Independent, contiguous reference encoding of the frozen exchange frame.
// Each synthetic taker fills two equal maker orders at its limit price.
fn matched_compact_log(wire: &[u8], principal: Address) -> serde_json::Value {
    let decoded = decode_dxa3_wire(wire).unwrap();
    let mut frame = b"\0\x20DIESIS\0EXCHANGE_ACTION_RESULT\0V2".to_vec();
    frame.extend_from_slice(&(wire.len() as u32).to_be_bytes());
    frame.extend_from_slice(wire);
    frame.extend_from_slice(&wire[8..10]);
    let mut data = vec![1];
    data.extend_from_slice(&[0; 32]);
    data.extend_from_slice(&wire[7..10 + 32 * decoded.market_table.len()]);
    for (i, action) in decoded.actions.into_iter().enumerate() {
        let DecodedDxa3Action::Place {
            market_idx,
            packed_flags,
            price,
            qty,
            client_id,
            ..
        } = action
        else {
            panic!("expected taker")
        };
        let order = i as u64 * 3 + 3;
        frame.extend_from_slice(&(i as u16).to_be_bytes());
        frame.extend_from_slice(&[1, 0, 0, 0]);
        frame.extend_from_slice(&U256::from(order).to_be_bytes::<32>());
        data.extend_from_slice(&[
            0x41 | ((packed_flags & DXA3_PACKED_SIDE_SELL) << 4),
            market_idx,
        ]);
        for value in [order, price, qty, client_id, 0, 2] {
            scalar(&mut data, value);
        }
        assert!(qty.is_multiple_of(2));
        for maker_id in [order - 2, order - 1] {
            data.push(0);
            data.extend_from_slice(Address::with_last_byte(7).as_slice());
            for value in [maker_id, price, qty / 2, 0, 0, 0] {
                scalar(&mut data, value);
            }
        }
    }
    data[1..33].copy_from_slice(keccak256(frame).as_slice());
    serde_json::json!({"address":spot_book::SPOT_BOOK,"topics":[COMPACT_BATCH_LOG_V3_TOPIC,principal.into_word()],
        "data":format!("0x{}",hex::encode(data))})
}

fn taker_envelope(raw: &[u8]) -> Option<TxEnvelope> {
    let envelope = TxEnvelope::decode_2718(&mut &raw[..]).unwrap();
    let wire = abi_unwrap_v2(envelope.input()).unwrap();
    let v3 = wire.starts_with(b"DXA3");
    if v3 {
        let start = 10 + 32 * usize::from(wire[7]);
        if wire[start] != 1 || wire[start + 2] & DXA3_PACKED_POST_ONLY != 0 {
            return None;
        }
    } else if wire[12] != 1 || wire[12 + 55] & 1 != 0 {
        return None;
    }
    Some(envelope)
}

fn simulated_taker_receipt(envelope: &TxEnvelope, hash: B256) -> serde_json::Value {
    let wire = abi_unwrap_v2(envelope.input()).unwrap();
    let sender = recover_legacy_sender(envelope);
    let logs = if wire.starts_with(b"DXA3") {
        vec![matched_compact_log(wire, sender)]
    } else {
        let (actions, tail) = wire[12..].as_chunks::<152>();
        assert!(tail.is_empty());
        let mut logs = Vec::with_capacity(actions.len() * 3);
        for (i, action) in actions.iter().enumerate() {
            let market = B256::from_slice(&action[20..52]);
            let qty = u64::from_be_bytes(action[68..76].try_into().unwrap());
            let order = 3 * i as u64 + 3;
            let order_topic = B256::from(U256::from(order));
            for maker_id in [order - 2, order - 1] {
                let mut fill = [0; 160];
                fill[31] = 7;
                fill[44..64].copy_from_slice(sender.as_slice());
                fill[95] = action[52];
                fill[120..128].copy_from_slice(&action[60..68]);
                fill[152..160].copy_from_slice(&(qty / 2).to_be_bytes());
                let maker = B256::from(U256::from(maker_id));
                logs.push(serde_json::json!({
                    "address":spot_book::SPOT_BOOK,
                    "topics":[TRADE_FILL_TOPIC,market,maker,order_topic],
                    "data":format!("0x{}",hex::encode(fill))
                }));
            }
            let mut client = [0; 32];
            client[..16].copy_from_slice(&action[4..20]);
            let mut data = [0; 96];
            data[31] = 1;
            data[44..64].copy_from_slice(sender.as_slice());
            data[88..].copy_from_slice(&order.to_be_bytes());
            logs.push(serde_json::json!({
                "address":spot_book::SPOT_BOOK,
                "topics":[ACTION_ACCEPTED_TOPIC,B256::from(client),B256::from(U256::from(i)),market],
                "data":format!("0x{}",hex::encode(data))
            }));
        }
        logs
    };
    serde_json::json!({
        "transactionHash":hash,"blockNumber":"0x11","blockHash":B256::repeat_byte(0xab),
        "status":"0x1","from":sender,"to":spot_book::SPOT_BOOK,"gasUsed":"0x5208","logs":logs
    })
}

fn handle_batch_rpc(body: &[u8], conn_id: usize, state: &MockSinkState) -> Vec<u8> {
    let calls: Vec<BatchRpcCall> =
        serde_json::from_slice(body).expect("valid JSON-RPC batch array");
    if calls
        .iter()
        .all(|call| call.method == "eth_getTransactionReceipt")
    {
        let replies: Vec<_> = calls
            .iter()
            .rev()
            .map(|call| {
                serde_json::json!({
                    "jsonrpc":"2.0","id":call.id,"result":receipt(state,&call.params[0])
                })
            })
            .collect();
        return serde_json::to_vec(&replies).unwrap();
    }
    assert!(
        calls
            .iter()
            .all(|call| call.method == "eth_sendRawTransaction")
    );
    let len = calls.len();
    let reject_takers = state.reject_dxa3_takers.load(Ordering::Relaxed);
    state.rpc_batch_posts.fetch_add(1, Ordering::Relaxed);
    state.max_rpc_batch_len.fetch_max(len, Ordering::Relaxed);

    let mut raw_txs = Vec::with_capacity(len);
    let mut hashes = Vec::with_capacity(len);
    let mut out = Vec::with_capacity(2 + len * 110);
    out.push(b'[');
    for (pos, call) in calls.into_iter().enumerate() {
        if pos > 0 {
            out.push(b',');
        }
        let raw_hex = call.params[0].trim_start_matches("0x");
        let raw = hex::decode(raw_hex).expect("valid batch raw tx hex");
        let hash = keccak256(&raw);
        let taker = taker_envelope(&raw);
        if reject_takers && taker.is_some() {
            use std::io::Write;
            write!(
                out,
                r#"{{"jsonrpc":"2.0","id":{},"error":{{"code":-32000,"message":"simulated taker rejection"}}}}"#,
                call.id
            )
            .unwrap();
            continue;
        }
        if let Some(envelope) = taker {
            assert!(
                state
                    .taker_envelopes
                    .lock()
                    .insert(hash, Arc::new(envelope))
                    .is_none(),
                "duplicate taker submission"
            );
        }
        raw_txs.push(raw);
        hashes.push(hash);

        use std::io::Write;
        write!(
            out,
            r#"{{"jsonrpc":"2.0","id":{},"result":"{hash:?}"}}"#,
            call.id
        )
        .unwrap();
    }
    out.push(b']');

    if !raw_txs.is_empty() {
        let seq = state.seq.fetch_add(1, Ordering::Relaxed);
        state.load_hashes.lock().extend(hashes);
        state.recorded_batches.lock().push(RecordedBatch {
            conn_id,
            seq,
            raw_txs,
        });
    }
    out
}

async fn start_mock_sink(
    expected_batch_size: usize,
) -> (url::Url, Arc<MockSinkState>, tokio::task::JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let state = Arc::new(MockSinkState::new(expected_batch_size));
    let state_for_server = Arc::clone(&state);

    let handle = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                break;
            };
            let _ = stream.set_nodelay(true);
            let conn_id = state_for_server
                .next_conn_id
                .fetch_add(1, Ordering::Relaxed);
            let state = Arc::clone(&state_for_server);
            tokio::spawn(async move {
                let mut buf = Vec::with_capacity(64 * 1024);
                while let Some(body) = read_http_request(&mut stream, &mut buf).await {
                    let trimmed = body
                        .iter()
                        .position(|b| !b.is_ascii_whitespace())
                        .map(|p| &body[p..])
                        .unwrap_or(&body);
                    let resp = if trimmed.starts_with(b"[") {
                        handle_batch_rpc(trimmed, conn_id, &state)
                    } else {
                        handle_single_rpc(trimmed, &state)
                    };
                    if write_http_json(&mut stream, &resp).await.is_err() {
                        break;
                    }
                }
            });
        }
    });

    let url = url::Url::parse(&format!("http://{addr}")).unwrap();
    (url, state, handle)
}

fn sender_keys(count: usize) -> Vec<String> {
    (1..=count).map(|i| format!("0x{i:064x}")).collect()
}

struct VerificationSummary {
    total_txs: usize,
    total_actions: usize,
    total_cancels: usize,
    distinct_markets: usize,
    peak_deep_per_market: usize,
    peak_total_active_per_market: usize,
    min_active_side_depth: usize,
    distinct_senders: usize,
}

fn verify_recorded_stream(
    state: &MockSinkState,
    expected_batch_size: usize,
    expected_markets: usize,
    expected_wire: OrderBookWire,
) -> VerificationSummary {
    let setup_nonces = state.setup_nonces.lock().clone();
    let seeded_depth =
        orderbook::rolling_active_depth_per_side(expected_batch_size, expected_markets);
    let mut batches = std::mem::take(&mut *state.recorded_batches.lock());
    batches.sort_by_key(|b| b.seq);

    let mut expected_nonce: HashMap<Address, u64> = setup_nonces;
    let mut sender_conn: HashMap<Address, usize> = HashMap::new();
    let mut live_deep_dxa2: HashSet<(Address, B256, B256)> = HashSet::new();
    let mut live_deep_dxa3: HashSet<(Address, B256, u64)> = HashSet::new();
    let mut live_deep_per_market: HashMap<B256, usize> = HashMap::new();
    let mut live_active_per_side: HashMap<(B256, u8), usize> = HashMap::new();
    let mut peak_deep_per_market = 0usize;
    let mut peak_total_active_per_market = 2 * seeded_depth;
    let mut min_active_side_depth = seeded_depth;
    let mut markets_seen: HashSet<B256> = HashSet::new();
    let mut total_txs = 0usize;
    let mut total_actions = 0usize;
    let mut total_cancels = 0usize;

    let track_total = |market: B256,
                       deep: &HashMap<B256, usize>,
                       active: &mut HashMap<(B256, u8), usize>,
                       peak_total: &mut usize| {
        let buy = *active.entry((market, 0)).or_insert(seeded_depth);
        let sell = *active.entry((market, 1)).or_insert(seeded_depth);
        let d = deep.get(&market).copied().unwrap_or(0);
        *peak_total = (*peak_total).max(buy + sell + d);
    };

    for batch in batches {
        for raw in batch.raw_txs {
            let envelope = TxEnvelope::decode_2718(&mut raw.as_slice()).expect("valid signed tx");
            let sender = recover_legacy_sender(&envelope);
            let nonce = envelope.nonce();

            // Verify disjoint worker/connection ownership per sender.
            if let Some(&prev_conn) = sender_conn.get(&sender) {
                assert_eq!(
                    prev_conn, batch.conn_id,
                    "sender {sender:?} sent over multiple connections ({prev_conn} vs {})",
                    batch.conn_id
                );
            } else {
                sender_conn.insert(sender, batch.conn_id);
            }

            // Verify strict monotonic nonce (+1, zero gaps, zero out-of-order arrivals).
            let exp = expected_nonce.entry(sender).or_insert(0);
            assert_eq!(
                nonce, *exp,
                "out-of-order or gapped nonce for {sender:?}: expected {}, got {nonce}",
                *exp
            );
            *exp += 1;

            let wire = abi_unwrap_v2(envelope.input()).expect("valid V2 ABI wrapper");
            match expected_wire {
                OrderBookWire::Dxa3 => {
                    let decoded = decode_dxa3_wire(wire).expect("valid DXA3 batch");
                    assert_eq!(decoded.flags, DXA3_FLAG_COMPACT_BATCH_LOG);
                    assert_eq!(decoded.actions.len(), expected_batch_size);
                    total_actions += decoded.actions.len();
                    for action in decoded.actions {
                        match action {
                            DecodedDxa3Action::Place {
                                market_idx,
                                packed_flags,
                                client_id,
                                ..
                            } => {
                                let market = decoded.market_table[usize::from(market_idx)];
                                markets_seen.insert(market);
                                let side = packed_flags & DXA3_PACKED_SIDE_SELL;
                                let post_only = packed_flags & DXA3_PACKED_POST_ONLY != 0;
                                if client_id != 0 {
                                    assert!(
                                        live_deep_dxa3.insert((sender, market, client_id)),
                                        "duplicate deep client_id in DXA3"
                                    );
                                    let count = live_deep_per_market.entry(market).or_insert(0);
                                    *count += 1;
                                    peak_deep_per_market = peak_deep_per_market.max(*count);
                                } else if post_only {
                                    let side_count = live_active_per_side
                                        .entry((market, side))
                                        .or_insert(seeded_depth);
                                    *side_count += 1;
                                } else {
                                    // Crossing FOK taker consumes TAKER_LOTS resting orders on opposite side.
                                    let opp_side = 1 - side;
                                    let side_count = live_active_per_side
                                        .entry((market, opp_side))
                                        .or_insert(seeded_depth);
                                    assert!(
                                        *side_count >= TAKER_LOTS as usize,
                                        "active book starved on market {market:?} side {opp_side}"
                                    );
                                    *side_count -= TAKER_LOTS as usize;
                                    min_active_side_depth = min_active_side_depth.min(*side_count);
                                }
                                track_total(
                                    market,
                                    &live_deep_per_market,
                                    &mut live_active_per_side,
                                    &mut peak_total_active_per_market,
                                );
                            }
                            DecodedDxa3Action::CancelByClientOrderId {
                                market_idx,
                                client_id,
                            } => {
                                let market = decoded.market_table[usize::from(market_idx)];
                                markets_seen.insert(market);
                                assert!(
                                    live_deep_dxa3.remove(&(sender, market, client_id)),
                                    "cancel exhausted or missing deep target for {sender:?}"
                                );
                                let count = live_deep_per_market.entry(market).or_insert(0);
                                *count -= 1;
                                total_cancels += 1;
                            }
                            DecodedDxa3Action::CancelByOrderId { .. }
                            | DecodedDxa3Action::CancelReplace { .. } => {
                                panic!("unexpected action in rolling mode");
                            }
                        }
                    }
                }
                OrderBookWire::Dxa2 => {
                    assert_eq!(&wire[..4], b"DXA2");
                    let action_count = u16::from_be_bytes([wire[8], wire[9]]) as usize;
                    assert_eq!(action_count, expected_batch_size);
                    total_actions += action_count;
                    let mut off = 12usize;
                    for _ in 0..action_count {
                        let tag = wire[off];
                        let rec_len = u16::from_be_bytes([wire[off + 2], wire[off + 3]]) as usize;
                        let rec = &wire[off..off + rec_len];
                        let market = B256::from_slice(&rec[20..52]);
                        markets_seen.insert(market);
                        match tag {
                            1 => {
                                let side = rec[52];
                                let post_only = rec[55] & 0x01 != 0;
                                let has_cid = rec[56] != 0;
                                if has_cid {
                                    let cid = B256::from_slice(&rec[88..120]);
                                    assert!(
                                        live_deep_dxa2.insert((sender, market, cid)),
                                        "duplicate deep client_id in DXA2"
                                    );
                                    let count = live_deep_per_market.entry(market).or_insert(0);
                                    *count += 1;
                                    peak_deep_per_market = peak_deep_per_market.max(*count);
                                } else if post_only {
                                    let side_count = live_active_per_side
                                        .entry((market, side))
                                        .or_insert(seeded_depth);
                                    *side_count += 1;
                                } else {
                                    let opp_side = 1 - side;
                                    let side_count = live_active_per_side
                                        .entry((market, opp_side))
                                        .or_insert(seeded_depth);
                                    assert!(
                                        *side_count >= TAKER_LOTS as usize,
                                        "active book starved on market {market:?} side {opp_side}"
                                    );
                                    *side_count -= TAKER_LOTS as usize;
                                    min_active_side_depth = min_active_side_depth.min(*side_count);
                                }
                                track_total(
                                    market,
                                    &live_deep_per_market,
                                    &mut live_active_per_side,
                                    &mut peak_total_active_per_market,
                                );
                            }
                            3 => {
                                let cid = B256::from_slice(&rec[52..84]);
                                assert!(
                                    live_deep_dxa2.remove(&(sender, market, cid)),
                                    "cancel exhausted or missing deep target for {sender:?}"
                                );
                                let count = live_deep_per_market.entry(market).or_insert(0);
                                *count -= 1;
                                total_cancels += 1;
                            }
                            other => panic!("unexpected DXA2 tag {other}"),
                        }
                        off += rec_len;
                    }
                }
            }
            total_txs += 1;
        }
    }

    assert!(
        peak_deep_per_market < MAX_ACTIVE_ORDERS_PER_MARKET,
        "peak deep orders per market {peak_deep_per_market} must stay well below {MAX_ACTIVE_ORDERS_PER_MARKET}"
    );
    assert!(
        peak_total_active_per_market < MAX_ACTIVE_ORDERS_PER_MARKET,
        "peak TOTAL active orders per market {peak_total_active_per_market} must stay below {MAX_ACTIVE_ORDERS_PER_MARKET}"
    );

    VerificationSummary {
        total_txs,
        total_actions,
        total_cancels,
        distinct_markets: markets_seen.len(),
        peak_deep_per_market,
        peak_total_active_per_market,
        min_active_side_depth,
        distinct_senders: sender_conn.len(),
    }
}

#[allow(clippy::too_many_arguments)]
fn make_orderbook_config(
    rpc_url: url::Url,
    senders: usize,
    workers: u32,
    markets: u16,
    batch_size: u16,
    rpc_batch_size: u32,
    wire: OrderBookWire,
    target_tps: u32,
    duration_secs: u64,
    label: &str,
) -> Config {
    let out = std::env::temp_dir().join(format!(
        "orderbook-throughput-{label}-{}.json",
        std::process::id()
    ));
    let keys = sender_keys(senders);
    // Sanity-check key 0 is DEV_GOVERNANCE.
    let first = PrivateKeySigner::from_str(&keys[0]).unwrap().address();
    assert_eq!(first, evm_benchmark::modes::judged::DEV_GOVERNANCE);
    Config {
        rpc_urls: vec![rpc_url.clone()],
        rpc: rpc_url,
        ws: url::Url::parse("ws://127.0.0.1:19998").unwrap(),
        metrics: None,
        validator_urls: vec![],
        test_mode: TestMode::Evm,
        execution_mode: ExecutionMode::Sustained,
        tx_count: 0,
        sender_count: senders as u32,
        wave_count: 0,
        wave_delay_ms: 0,
        duration_secs,
        target_tps,
        worker_count: workers,
        batch_size: rpc_batch_size,
        rpc_batch_size,
        submission_method: SubmissionMethod::Http,
        retry_profile: "off".to_string(),
        finality_confirmations: 0,
        receipt_concurrency: 4,
        output: out,
        quiet: true,
        chain_id: 19803,
        bench_name: format!("orderbook_{label}"),
        fund: false,
        sender_keys: keys,
        evm_tokens: vec![],
        evm_pairs: vec![],
        evm_nfts: vec![],
        mix: Mix::OrderBookBatch(batch_size),
        orderbook_markets: markets,
        orderbook_wire: wire,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sustained_orderbook_16_markets_dxa3_high_throughput_and_monotonic_nonces() {
    let _guard = throughput_lock().lock().await;
    let batch_size: u16 = 128;
    let markets: u16 = 16;
    let rpc_batch_size: u32 = 16;
    let workers: u32 = 16;
    let senders: usize = 256; // 16 senders/market (12 makers + 4 takers per partition)
    // Release targets 409,600 offered actions/s (3,200 tx/s * 128 actions/tx);
    // debug builds run unoptimized k256/keccak/hex so pace the 256-tx correctness
    // run over 4s (250ms/batch) so no final in-flight HTTP batch hits the hard deadline.
    let target_tps: u32 = if cfg!(debug_assertions) { 64 } else { 3_200 };
    let duration_secs: u64 = if cfg!(debug_assertions) { 4 } else { 3 };

    let (rpc_url, state, server) = start_mock_sink(usize::from(batch_size)).await;
    let config = make_orderbook_config(
        rpc_url,
        senders,
        workers,
        markets,
        batch_size,
        rpc_batch_size,
        OrderBookWire::Dxa3,
        target_tps,
        duration_secs,
        "dxa3",
    );
    let mix_path = config.output.with_file_name("orderbook-mix.json");

    let (result, _) = run_sustained(&config)
        .await
        .expect("sustained DXA3 run must succeed");
    server.abort();
    let _ = std::fs::remove_file(&mix_path);

    let load_secs = (result.load_duration_ms as f64 / 1000.0).max(0.001);
    let offered_actions = state.load_hashes.lock().len() as u64 * u64::from(batch_size);
    let offered_actions_per_sec = offered_actions as f64 / load_secs;
    let summary = verify_recorded_stream(
        &state,
        usize::from(batch_size),
        usize::from(markets),
        OrderBookWire::Dxa3,
    );

    eprintln!(
        "[DXA3 16m batch=128 rpc_batch=16] attempted={} sent={} confirmed={} errors={} load_ms={} offered_actions/s={:.0} rpc_posts={} max_rpc_batch={} cancels={} peak_deep/market={} peak_total_active/market={} min_active_side={} markets={} senders={}",
        result.attempted,
        result.sent,
        result.confirmed,
        result.errors,
        result.load_duration_ms,
        offered_actions_per_sec,
        state.rpc_batch_posts.load(Ordering::Relaxed),
        state.max_rpc_batch_len.load(Ordering::Relaxed),
        summary.total_cancels,
        summary.peak_deep_per_market,
        summary.peak_total_active_per_market,
        summary.min_active_side_depth,
        summary.distinct_markets,
        summary.distinct_senders,
    );

    if !cfg!(debug_assertions) {
        assert!(
            state.taker_reads.load(Ordering::Relaxed) > 0,
            "no mined taker credit exercised"
        );
    }
    assert_eq!(
        result.errors, 0,
        "zero submission errors: {:?}",
        result.submission_errors
    );
    assert_eq!(result.pool_full_errors, 0);
    assert_eq!(result.ambiguous_errors, 0);
    assert_eq!(result.deadline_aborted, 0);
    assert_eq!(
        u64::from(result.attempted),
        u64::from(target_tps) * duration_secs
    );
    assert_eq!(result.sent, result.attempted);
    assert_eq!(result.confirmed, result.sent);
    assert_eq!(summary.total_txs, result.sent as usize);
    assert_eq!(summary.total_actions, offered_actions as usize);
    assert_eq!(summary.distinct_markets, usize::from(markets));
    assert!(summary.total_cancels > 0, "cancels must execute");
    assert_eq!(
        state.max_rpc_batch_len.load(Ordering::Relaxed),
        rpc_batch_size as usize,
        "RPC batching must pack up to rpc_batch_size txs per HTTP POST"
    );

    if !cfg!(debug_assertions) {
        assert!(
            offered_actions_per_sec >= 200_000.0,
            "expected >= 200000 offered actions/s in release, got {offered_actions_per_sec:.0}"
        );
    } else {
        assert!(
            offered_actions_per_sec > 0.0,
            "expected positive offered actions/s in debug"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 8)]
async fn sustained_orderbook_16_markets_dxa2_batch_64_high_throughput() {
    let _guard = throughput_lock().lock().await;
    let batch_size: u16 = 64;
    let markets: u16 = 16;
    let rpc_batch_size: u32 = 16;
    let workers: u32 = 16;
    let senders: usize = 256;
    // Release targets 212,992 offered actions/s (3,328 tx/s * 64 actions/tx; exact multiple of
    // 16 workers * 16 rpc_batch_size so every worker finishes cleanly ahead of the 3s deadline);
    // Debug simulates three full ABI logs per taker action. Give each
    // unoptimized 16-tx post 500ms while keeping the same 256 submissions.
    let target_tps: u32 = if cfg!(debug_assertions) { 32 } else { 3_328 };
    let duration_secs: u64 = if cfg!(debug_assertions) { 8 } else { 3 };

    let (rpc_url, state, server) = start_mock_sink(usize::from(batch_size)).await;
    let config = make_orderbook_config(
        rpc_url,
        senders,
        workers,
        markets,
        batch_size,
        rpc_batch_size,
        OrderBookWire::Dxa2,
        target_tps,
        duration_secs,
        "dxa2",
    );
    let mix_path = config.output.with_file_name("orderbook-mix.json");

    let (result, _) = run_sustained(&config)
        .await
        .expect("sustained DXA2 run must succeed");
    server.abort();
    let _ = std::fs::remove_file(&mix_path);

    let load_secs = (result.load_duration_ms as f64 / 1000.0).max(0.001);
    let offered_actions = state.load_hashes.lock().len() as u64 * u64::from(batch_size);
    let offered_actions_per_sec = offered_actions as f64 / load_secs;
    let summary = verify_recorded_stream(
        &state,
        usize::from(batch_size),
        usize::from(markets),
        OrderBookWire::Dxa2,
    );

    eprintln!(
        "[DXA2 16m batch=64 rpc_batch=16] attempted={} sent={} confirmed={} errors={} load_ms={} offered_actions/s={:.0} rpc_posts={} max_rpc_batch={} cancels={} peak_deep/market={} peak_total_active/market={} min_active_side={} markets={} senders={}",
        result.attempted,
        result.sent,
        result.confirmed,
        result.errors,
        result.load_duration_ms,
        offered_actions_per_sec,
        state.rpc_batch_posts.load(Ordering::Relaxed),
        state.max_rpc_batch_len.load(Ordering::Relaxed),
        summary.total_cancels,
        summary.peak_deep_per_market,
        summary.peak_total_active_per_market,
        summary.min_active_side_depth,
        summary.distinct_markets,
        summary.distinct_senders,
    );

    if !cfg!(debug_assertions) {
        assert!(
            state.taker_reads.load(Ordering::Relaxed) > 0,
            "no mined taker credit exercised"
        );
    }
    assert_eq!(
        result.errors, 0,
        "zero submission errors: {:?}",
        result.submission_errors
    );
    assert_eq!(result.pool_full_errors, 0);
    assert_eq!(result.ambiguous_errors, 0);
    assert_eq!(result.deadline_aborted, 0);
    assert_eq!(
        u64::from(result.attempted),
        u64::from(target_tps) * duration_secs
    );
    assert_eq!(result.sent, result.attempted);
    assert_eq!(result.confirmed, result.sent);
    assert_eq!(summary.total_txs, result.sent as usize);
    assert_eq!(summary.total_actions, offered_actions as usize);
    assert_eq!(summary.distinct_markets, usize::from(markets));
    assert!(summary.total_cancels > 0, "cancels must execute");
    assert_eq!(
        state.max_rpc_batch_len.load(Ordering::Relaxed),
        rpc_batch_size as usize
    );

    if !cfg!(debug_assertions) {
        assert!(
            offered_actions_per_sec >= 200_000.0,
            "expected >= 200000 offered actions/s in release, got {offered_actions_per_sec:.0}"
        );
    } else {
        assert!(
            offered_actions_per_sec > 0.0,
            "expected positive offered actions/s in debug"
        );
    }
}

#[test]
fn market_specs_and_orderbook_bounds_support_32_markets_batch_256() {
    let specs = orderbook::market_specs(32).unwrap();
    assert_eq!(specs.len(), 32);
    let delay = orderbook::recommended_cancel_delay(16, 256, 32, 1, 16);
    assert!(
        delay >= 4,
        "expected decoupled cancel delay >= 4, got {delay}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_and_two_market_setup_only_creates_and_seeds_requested_markets() {
    let _guard = throughput_lock().lock().await;
    for markets in [1u16, 2u16] {
        let batch_size: u16 = 4;
        let (rpc_url, state, server) = start_mock_sink(usize::from(batch_size)).await;
        let config = make_orderbook_config(
            rpc_url,
            20,
            2,
            markets,
            batch_size,
            2,
            OrderBookWire::Dxa3,
            20,
            1,
            &format!("m{markets}"),
        );
        let mix_path = config.output.with_file_name("orderbook-mix.json");

        let (result, _) = run_sustained(&config)
            .await
            .expect("1/2 market sustained run must succeed");
        server.abort();
        let _ = std::fs::remove_file(&mix_path);

        assert_eq!(result.errors, 0);
        assert_eq!(
            state.created_market_calls.load(Ordering::Relaxed),
            usize::from(markets),
            "must create only {markets} market(s)"
        );
        let expected_ids: HashSet<B256> = orderbook::market_specs(usize::from(markets))
            .unwrap()
            .into_iter()
            .map(|s| s.market_id())
            .collect();
        let seeded = state.seeded_markets.lock().clone();
        assert_eq!(
            seeded, expected_ids,
            "must seed ONLY the {markets} requested market(s)"
        );
        let summary = verify_recorded_stream(
            &state,
            usize::from(batch_size),
            usize::from(markets),
            OrderBookWire::Dxa3,
        );
        assert_eq!(summary.distinct_markets, usize::from(markets));
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn weighted_three_markets_with_eight_workers_keeps_bounded_total_orders() {
    let _guard = throughput_lock().lock().await;
    let batch_size: u16 = 16;
    let markets: u16 = 3;
    let (rpc_url, state, server) = start_mock_sink(usize::from(batch_size)).await;
    let config = make_orderbook_config(
        rpc_url,
        64,
        8,
        markets,
        batch_size,
        4,
        OrderBookWire::Dxa3,
        80,
        1,
        "w3p8",
    );
    let mix_path = config.output.with_file_name("orderbook-mix.json");

    let (result, _) = run_sustained(&config)
        .await
        .expect("weighted 3-market 8-worker run must succeed");
    server.abort();
    let _ = std::fs::remove_file(&mix_path);

    assert_eq!(result.errors, 0);
    let summary = verify_recorded_stream(
        &state,
        usize::from(batch_size),
        usize::from(markets),
        OrderBookWire::Dxa3,
    );
    assert_eq!(summary.distinct_markets, 3);
    assert!(summary.peak_total_active_per_market < MAX_ACTIVE_ORDERS_PER_MARKET);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn failing_taker_halts_partition_makers_and_bounds_total_active_orders() {
    let _guard = throughput_lock().lock().await;
    let batch_size: u16 = 16;
    let markets: u16 = 1;
    let rpc_batch_size: u32 = 4;
    let (rpc_url, state, server) = start_mock_sink(usize::from(batch_size)).await;
    state.reject_dxa3_takers.store(true, Ordering::Relaxed);
    let config = make_orderbook_config(
        rpc_url,
        32,
        2,
        markets,
        batch_size,
        rpc_batch_size,
        OrderBookWire::Dxa3,
        100,
        2,
        "taker-fail",
    );
    let mix_path = config.output.with_file_name("orderbook-mix.json");

    let (result, _) = run_sustained(&config)
        .await
        .expect("sustained run should complete cleanly when takers fail");
    server.abort();
    let _ = std::fs::remove_file(&mix_path);

    // 200 scheduled txs across 2 partitions; each partition's first 4-tx warmup batch has
    // 3 SpotBatch makers + 1 rejected SpotBatchTake, so makers halt after 6 accepted txs total!
    assert_eq!(
        result.sent, 6,
        "both partitions must halt after first failing taker"
    );
    assert!(result.errors >= 194);
    assert!(
        result
            .submission_errors
            .iter()
            .any(|e| e.message.contains("taker failure or ambiguity")),
        "expected taker-halted summary, got {:?}",
        result.submission_errors
    );
    let summary = verify_recorded_stream(
        &state,
        usize::from(batch_size),
        usize::from(markets),
        OrderBookWire::Dxa3,
    );
    assert_eq!(summary.total_txs, 6);
    let seeded_depth = orderbook::rolling_active_depth_per_side(usize::from(batch_size), 1);
    let active_skew_cap = orderbook::active_skew_cycles_cap(rpc_batch_size as usize);
    // 2 partitions x (seeded_depth*2 + (deep_cap + 2*active_skew_cap)*batch_size)
    let validated_upper =
        2 * seeded_depth + 2 * (4 + 2 * active_skew_cap) * usize::from(batch_size);
    assert!(
        summary.peak_total_active_per_market <= validated_upper
            && summary.peak_total_active_per_market < MAX_ACTIVE_ORDERS_PER_MARKET,
        "peak_total_active={} exceeded validated bound {}",
        summary.peak_total_active_per_market,
        validated_upper
    );
}
