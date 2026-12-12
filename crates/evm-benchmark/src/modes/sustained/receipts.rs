//! Read-only rolling taker receipt polling. Never retry a transaction submission.

use super::{Mix, SignedTxWithMetadata, WorkerAccounting};
use crate::generators::{orderbook_wire, spot_book};
use alloy_consensus::{Transaction, TxEnvelope};
use alloy_eips::eip2718::Decodable2718;
use alloy_primitives::{Address, B256};
use anyhow::{Result, ensure};
use serde_json::Value;
use std::{collections::VecDeque, time::Instant};

#[derive(Clone)]
pub(super) struct RollingTakerGate {
    pub(super) client: reqwest::Client,
    pub(super) read_urls: Vec<String>,
    pub(super) expected_actions_per_take: usize,
}

impl RollingTakerGate {
    pub(super) fn for_mix(
        mix: Mix,
        client: &reqwest::Client,
        read_urls: &[String],
    ) -> Option<Self> {
        // Seeded workloads can partition into entirely maker-only workers.
        let Mix::OrderBookBatch(batch_size) = mix else {
            return None;
        };
        Some(Self {
            client: client.clone(),
            read_urls: read_urls.to_vec(),
            expected_actions_per_take: usize::from(batch_size),
        })
    }
}

fn verify_taker_receipt(
    receipt: &Value,
    tx: &SignedTxWithMetadata,
    expected_actions: usize,
) -> Result<()> {
    ensure!(
        receipt["status"] == "0x1",
        "taker reverted or missing successful status"
    );
    let hash: B256 = serde_json::from_value(receipt["transactionHash"].clone())?;
    ensure!(hash == tx.hash, "wrong taker transaction hash");
    let block: B256 = serde_json::from_value(receipt["blockHash"].clone())?;
    let height = receipt["blockNumber"]
        .as_str()
        .and_then(|s| s.strip_prefix("0x"));
    ensure!(
        block != B256::ZERO
            && height.is_some_and(|s| !s.starts_with('0')
                && s.bytes().all(|b| b.is_ascii_hexdigit())
                && u64::from_str_radix(s, 16).is_ok()),
        "taker receipt has no mined block"
    );
    for (field, expected) in [("from", tx.sender), ("to", spot_book::SPOT_BOOK)] {
        if let Some(value) = receipt.get(field) {
            ensure!(
                serde_json::from_value::<Address>(value.clone())? == expected,
                "unexpected taker {field}"
            );
        }
    }
    let logs = receipt["logs"]
        .as_array()
        .ok_or_else(|| anyhow::anyhow!("missing receipt logs"))?;
    for log in logs {
        for (field, expected) in [("transactionHash", hash), ("blockHash", block)] {
            if let Some(value) = log.get(field) {
                ensure!(
                    serde_json::from_value::<B256>(value.clone())? == expected,
                    "inconsistent log {field}"
                );
            }
        }
    }
    let mut raw = tx.encoded.as_slice();
    let signed = TxEnvelope::decode_2718(&mut raw)?;
    ensure!(
        raw.is_empty() && signed.to() == Some(spot_book::SPOT_BOOK) && *signed.hash() == hash,
        "invalid signed taker"
    );
    orderbook_wire::verify_taker_outcomes(
        logs,
        tx.sender,
        orderbook_wire::abi_unwrap_v2(signed.input())?,
        expected_actions,
    )
}

/// JSON-RPC batches may arrive out of order. Commit no credit until all ids
/// have been accounted for exactly once and every non-null result is valid.
fn verified_receipts(
    body: &Value,
    pending: &VecDeque<SignedTxWithMetadata>,
    expected_actions: usize,
) -> Result<Vec<bool>> {
    let items = if pending.len() == 1 {
        std::slice::from_ref(body)
    } else {
        body.as_array()
            .ok_or_else(|| anyhow::anyhow!("missing receipt batch"))?
            .as_slice()
    };
    ensure!(items.len() == pending.len(), "incomplete receipt batch");
    let mut seen = vec![false; pending.len()];
    let mut confirmed = vec![false; pending.len()];
    for item in items {
        let id = item["id"]
            .as_u64()
            .and_then(|id| usize::try_from(id).ok())
            .filter(|&id| id < pending.len())
            .ok_or_else(|| anyhow::anyhow!("unexpected receipt id"))?;
        ensure!(
            item["jsonrpc"] == "2.0" && !seen[id],
            "duplicate or malformed receipt reply"
        );
        seen[id] = true;
        if item.get("error").is_some() {
            ensure!(
                item.get("result").is_none(),
                "receipt reply has both result and error"
            );
            continue; // Transient read error. Keep this hash pending.
        }
        let receipt = item
            .get("result")
            .ok_or_else(|| anyhow::anyhow!("missing receipt result"))?;
        if !receipt.is_null() {
            verify_taker_receipt(receipt, &pending[id], expected_actions)?;
            confirmed[id] = true;
        }
    }
    Ok(confirmed)
}

/// Poll `eth_getTransactionReceipt` for all pending taker hashes in one batched JSON-RPC
/// request (or a single request when len == 1), bounded by `std_deadline`.
///
/// Confirmed takers (`status == 0x1` + zero rejected taker actions) are popped from
/// `acct.pending_takers`, releasing replenishment credit. Reverted or rejected takers set
/// `acct.taker_halted = true`. Pending (`null`) receipts or transient read errors keep the
/// hash in `acct.pending_takers` without releasing credit.
///
/// Returns `true` if `std_deadline` expired.
pub(super) async fn poll_pending_taker_receipts(
    gate: &RollingTakerGate,
    acct: &mut WorkerAccounting,
    std_deadline: Instant,
    next_url_idx: &mut usize,
) -> bool {
    if acct.pending_takers.is_empty() || gate.read_urls.is_empty() {
        return false;
    }
    if Instant::now() >= std_deadline {
        return true;
    }

    let call = |(idx, tx): (usize, &SignedTxWithMetadata)| {
        serde_json::json!({
            "jsonrpc":"2.0", "method":"eth_getTransactionReceipt", "params":[tx.hash], "id":idx
        })
    };
    let payload = if acct.pending_takers.len() == 1 {
        call((0, &acct.pending_takers[0]))
    } else {
        Value::Array(acct.pending_takers.iter().enumerate().map(call).collect())
    };
    let run_deadline = tokio::time::Instant::from_std(std_deadline);
    let url_count = gate.read_urls.len();
    let start_idx = *next_url_idx % url_count;
    *next_url_idx = next_url_idx.wrapping_add(1);

    let mut parsed_body: Option<serde_json::Value> = None;
    for attempt in 0..url_count {
        if Instant::now() >= std_deadline {
            return true;
        }
        let url = &gate.read_urls[(start_idx + attempt) % url_count];
        let send_fut = gate.client.post(url).json(&payload).send();
        let resp = match tokio::time::timeout_at(run_deadline, send_fut).await {
            Ok(Ok(resp)) if resp.status().is_success() => resp,
            Ok(_) => continue,
            Err(_) => return true,
        };
        let json_fut = resp.json::<serde_json::Value>();
        match tokio::time::timeout_at(run_deadline, json_fut).await {
            Ok(Ok(val)) => {
                parsed_body = Some(val);
                break;
            }
            Ok(Err(_)) => continue,
            Err(_) => return true,
        }
    }

    let Some(body) = parsed_body else {
        // Transient RPC read failure: keep all takers pending without releasing credit.
        return false;
    };

    match verified_receipts(&body, &acct.pending_takers, gate.expected_actions_per_take) {
        Ok(confirmed) => {
            let mut credit = confirmed.into_iter();
            acct.pending_takers
                .retain(|_| !credit.next().expect("one result per taker"));
        }
        Err(reason) => {
            acct.taker_halted = true;
            acct.taker_halt_reason = Some(format!(
                "partition makers halted after taker receipt failure: {reason}"
            ));
        }
    }
    Instant::now() >= std_deadline
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::generators::{
        evm_mix::{EvmMixGenerator, EvmTxDescriptor},
        orderbook_wire::{self, WireAction},
        spot_book::Side,
    };
    use crate::types::TransactionType;
    use alloy_primitives::U256;
    use alloy_signer_local::PrivateKeySigner;
    use serde_json::json;

    const MARKET: B256 = B256::repeat_byte(0x11);

    pub(crate) fn signed_taker(nonce: u64, count: usize) -> SignedTxWithMetadata {
        let signer = PrivateKeySigner::from_bytes(&B256::with_last_byte(1)).unwrap();
        let action = WireAction::Place {
            market: MARKET,
            side: Side::Buy,
            price: 100,
            quantity: 2,
            take: true,
            post_only: false,
            tif: orderbook_wire::TIF_FOK,
            expiry: None,
            max_fills: 2,
            pricing_v1: false,
            client_id: None,
            compact_client_id: 0,
        };
        let (input, gas_limit) = orderbook_wire::encode_dxa2(&vec![action; count]);
        let descriptor = EvmTxDescriptor {
            to: spot_book::SPOT_BOOK,
            input,
            gas_limit,
            value: U256::ZERO,
            sender: signer.address(),
            method: TransactionType::SpotBatchTake,
        };
        EvmMixGenerator::sign_batch(&[descriptor], &signer, nonce, 1_000_000_000, 1)
            .unwrap()
            .pop()
            .unwrap()
    }

    pub(crate) fn legacy_log(sender: Address, index: usize) -> Value {
        json!({"address":spot_book::SPOT_BOOK,
            "topics":[orderbook_wire::ACTION_ACCEPTED_TOPIC, format!("0x{:032x}{:032x}",index+1,0), B256::from(U256::from(index)), MARKET],
            "data":format!("0x{:064x}{:064x}{:064x}",1, U256::from_be_slice(sender.as_slice()),index+5)})
    }

    pub(crate) fn logs(sender: Address, count: u8) -> Vec<Value> {
        let mut logs: Vec<_> = (0..count).map(|i| legacy_log(sender, i.into())).collect();
        for i in 0..count {
            logs.extend([
                orderbook_wire::test_fill(sender, MARKET, 2 * i + 1, 5 + i),
                orderbook_wire::test_fill(sender, MARKET, 2 * i + 2, 5 + i),
            ]);
        }
        logs
    }

    fn reply(tx: &SignedTxWithMetadata, id: usize) -> Value {
        json!({"jsonrpc":"2.0","id":id,"result":{
            "transactionHash":tx.hash,"blockHash":B256::repeat_byte(2),"blockNumber":"0x11","status":"0x1","from":tx.sender,"to":spot_book::SPOT_BOOK,
            "logs":logs(tx.sender,2)
        }})
    }

    #[test]
    fn only_mined_complete_taker_receipts_free_credit() {
        let pending = VecDeque::from([signed_taker(0, 2)]);
        let valid = reply(&pending[0], 0);
        let check = |v: &Value| verified_receipts(v, &pending, 2);
        assert_eq!(check(&valid).unwrap(), [true]);
        assert!(verified_receipts(&valid, &pending, 1).is_err());
        let mut absent = valid.clone();
        absent["result"] = Value::Null;
        assert_eq!(check(&absent).unwrap(), [false]);
        let read_error = json!({"id":0,"jsonrpc":"2.0","error":{"code":-32000,"message":"busy"}});
        assert_eq!(check(&read_error).unwrap(), [false]);
        for (path, bad) in [
            ("/id", json!(1)),
            ("/result/status", json!("0x0")),
            ("/result/status", json!("1")),
            ("/result/transactionHash", json!(B256::repeat_byte(9))),
            ("/result/blockHash", Value::Null),
            ("/result/blockNumber", Value::Null),
            ("/result/from", json!(Address::ZERO)),
            ("/result/logs", json!([])),
            ("/result/logs", json!([legacy_log(pending[0].sender, 0)])),
            ("/result/logs/1", legacy_log(pending[0].sender, 0)),
            ("/result/logs/1", legacy_log(Address::ZERO, 1)),
            (
                "/result/logs/1/topics/0",
                json!(orderbook_wire::ACTION_REJECTED_TOPIC),
            ),
            ("/result/logs/1/topics/1", json!(B256::ZERO)),
            ("/result/logs/1/topics/2", json!(B256::repeat_byte(0xff))),
            ("/result/logs/1/topics/3", json!(B256::ZERO)),
            ("/result/logs/0/data", json!("0xbad")),
            ("/result/logs/3/topics/2", json!(B256::with_last_byte(1))),
            ("/result/logs/3/topics/3", json!(B256::with_last_byte(6))),
            ("/result/logs/3/topics/1", json!(B256::ZERO)),
            ("/result/logs/3/data", json!("0x")),
        ] {
            let mut altered = valid.clone();
            *altered.pointer_mut(path).unwrap() = bad;
            assert!(check(&altered).is_err(), "accepted malformed {path}");
        }
        let mut altered = valid.clone();
        altered["result"]["logs"].as_array_mut().unwrap().reverse();
        assert!(check(&altered).is_err());
        let mut altered = valid.clone();
        altered["result"]["logs"][0]["removed"] = json!(true);
        assert!(check(&altered).is_err());
        let mut altered = valid;
        altered["error"] = read_error["error"].clone();
        assert!(check(&altered).is_err());
    }

    #[test]
    fn reply_order_is_arbitrary_but_ids_must_be_complete_and_unique() {
        let pending = VecDeque::from([signed_taker(0, 2), signed_taker(1, 2)]);
        let a = reply(&pending[0], 0);
        let mut b = reply(&pending[1], 1);
        let check = |v: &Value| verified_receipts(v, &pending, 2);
        assert_eq!(check(&json!([b, a])).unwrap(), [true, true]);
        assert!(check(&json!([a, a])).is_err());
        assert!(check(&json!([a])).is_err());
        b["result"]["transactionHash"] = json!(pending[0].hash);
        assert!(check(&json!([b, a])).is_err());
        b["result"] = Value::Null;
        assert_eq!(check(&json!([b, a])).unwrap(), [true, false]);
    }
}
