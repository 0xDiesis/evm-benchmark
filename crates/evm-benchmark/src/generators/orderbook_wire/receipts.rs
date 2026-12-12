//! Validate replenishment credit against the submitted fill-or-kill calldata.
//! Only the rolling benchmark's accepted place outcomes can free credit.

use super::*;
use alloy_primitives::{Address, Keccak256, b256};
use serde_json::Value;

/// Canonical spot-book receipt log topics aligned with `diesis-exchange-wire/src/logs_v2.rs`.
pub const TRADE_FILL_TOPIC: B256 =
    b256!("74eea602401da7376b8e69a8401c0164dea612f7370c6d2ed8f016e86b19e5e2");
pub const L3_MUTATION_TOPIC: B256 =
    b256!("083d99cea649c1d115fc1f70b8045c9b198634bd9b286cc43a595e2f5328fbdd");
pub const ACTION_ACCEPTED_TOPIC: B256 =
    b256!("3ca6ab0c0316f6313bc20abbc2dc769133834b25425e93a865b9ef0892d83e2f");
pub const ACTION_REJECTED_TOPIC: B256 =
    b256!("919a92f6cab2e02a0599f1c76ab564597ac54873d064ae7b21c5ba8a8744d958");
/// `keccak256("ExchangeBatchOutcomeV2(bytes)")`
pub const BATCH_OUTCOME_V2_TOPIC: B256 =
    b256!("a6e41da504cff22a0297bb972d2a68ea59f288888392648e82c2d5df406cbca4");
/// `keccak256("ExchangeCompactBatchLogV3(bytes)")`
pub const COMPACT_BATCH_LOG_V3_TOPIC: B256 =
    b256!("ebafe34eb89bf1aa0980ec0fbf36f98a17902dd08f6f7dd1ce843b8f46249446");

fn read_v3_scalar_u64(raw: &[u8], pos: &mut usize, max_bytes: usize) -> Result<u64> {
    let bytes = read_v3_scalar_bytes(raw, pos, max_bytes)?;
    ensure!(bytes.len() <= 8, "V3 scalar overflows u64");
    let mut val = 0u64;
    for &b in bytes {
        val = (val << 8) | u64::from(b);
    }
    Ok(val)
}

fn read_v3_scalar_u256(raw: &[u8], pos: &mut usize, max_bytes: usize) -> Result<U256> {
    let bytes = read_v3_scalar_bytes(raw, pos, max_bytes)?;
    Ok(U256::from_be_slice(bytes))
}

fn read_v3_scalar_bytes<'a>(raw: &'a [u8], pos: &mut usize, max_bytes: usize) -> Result<&'a [u8]> {
    ensure!(*pos < raw.len(), "truncated V3 scalar");
    let first = raw[*pos];
    if first < 0x80 {
        let slice = &raw[*pos..*pos + 1];
        *pos += 1;
        return Ok(slice);
    }
    *pos += 1;
    let len = usize::from(first - 0x80);
    ensure!(
        len > 0 && len <= max_bytes && *pos + len <= raw.len(),
        "non-canonical or truncated V3 scalar length {len}"
    );
    let chunk = &raw[*pos..*pos + len];
    *pos += len;
    ensure!(
        chunk[0] != 0 && (len > 1 || chunk[0] >= 0x80),
        "non-canonical V3 scalar encoding"
    );
    Ok(chunk)
}

fn read_v3_place(
    raw: &[u8],
    pos: &mut usize,
    price: u64,
    qty: u64,
    client_id: u64,
    max_fills: u8,
) -> Result<u64> {
    let order_id = read_v3_scalar_u64(raw, pos, 8)?;
    let price_ticks = read_v3_scalar_u64(raw, pos, 8)?;
    let placed_lots = read_v3_scalar_u64(raw, pos, 8)?;
    let actual_client_id = read_v3_scalar_u256(raw, pos, 32)?;
    ensure!(
        order_id > 0 && price_ticks > 0 && placed_lots > 0,
        "zero field in V3 place outcome"
    );
    ensure!(
        price_ticks == price && placed_lots == qty && actual_client_id == U256::from(client_id),
        "V3 placement differs from submitted action"
    );
    let resting_lots = read_v3_scalar_u64(raw, pos, 8)?;
    let effect_count = read_v3_scalar_u64(raw, pos, 2)? as usize;
    ensure!(
        raw.len().saturating_sub(*pos) >= effect_count.saturating_mul(24),
        "truncated V3 match effects"
    );
    let mut unfilled = placed_lots;
    let mut first_maker = None;
    let mut fills = 0usize;
    for _ in 0..effect_count {
        ensure!(unfilled > 0, "V3 match effect after complete fill");
        ensure!(*pos + 21 <= raw.len(), "truncated V3 effect header");
        let kind = raw[*pos];
        *pos += 1;
        let maker = &raw[*pos..*pos + 20];
        *pos += 20;
        let maker_order_id = read_v3_scalar_u64(raw, pos, 8)?;
        let eff_price = read_v3_scalar_u64(raw, pos, 8)?;
        let eff_lots = read_v3_scalar_u64(raw, pos, 8)?;
        ensure!(
            maker.iter().any(|&b| b != 0) && maker_order_id > 0 && eff_price > 0 && eff_lots > 0,
            "zero maker field in V3 match effect"
        );
        ensure!(maker_order_id != order_id, "order matched itself");
        match kind {
            0 => {
                ensure!(
                    Some(maker_order_id) != first_maker,
                    "repeated V3 maker order"
                );
                first_maker = Some(maker_order_id);
                fills += 1;
                ensure!(
                    fills <= usize::from(max_fills),
                    "V3 taker exceeded fill bound"
                );
                let maker_remaining = read_v3_scalar_u64(raw, pos, 8)?;
                let _maker_fee = read_v3_scalar_u256(raw, pos, 32)?;
                let _taker_fee = read_v3_scalar_u256(raw, pos, 32)?;
                ensure!(eff_lots <= unfilled, "V3 fill exceeds placement");
                unfilled -= eff_lots;
                ensure!(
                    !(maker_remaining > 0 && unfilled > 0),
                    "non-exhausting V3 fill"
                );
            }
            1 => {
                // Expired maker pruned while matching; does not consume taker quantity.
            }
            other => bail!("unknown V3 match effect kind {other}"),
        }
    }
    ensure!(
        resting_lots == 0 && unfilled == 0 && fills == 2,
        "incomplete V3 fill-or-kill taker"
    );
    Ok(order_id)
}

fn decode_hex_field(s: &str) -> Result<Vec<u8>> {
    let hex_str = s
        .strip_prefix("0x")
        .ok_or_else(|| anyhow::anyhow!("missing 0x prefix"))?;
    ensure!(hex_str.len() % 2 == 0, "odd-length hex string");
    hex::decode(hex_str).map_err(|e| anyhow::anyhow!("invalid hex: {e}"))
}

/// The exchange hashes the original batch and the ordered outcome frames. For
/// accepted places the tag is one and both the rejection bit and reason are zero.
fn accepted_commitment(wire: &[u8], count: u16, ids: impl Iterator<Item = B256>) -> B256 {
    let mut hash = Keccak256::new();
    hash.update(32u16.to_be_bytes());
    hash.update(b"DIESIS\0EXCHANGE_ACTION_RESULT\0V2");
    hash.update((wire.len() as u32).to_be_bytes());
    hash.update(wire);
    hash.update(count.to_be_bytes());
    for (index, id) in ids.enumerate() {
        let mut frame = [0; 38];
        frame[..2].copy_from_slice(&(index as u16).to_be_bytes());
        frame[2] = DXA3_TAG_PLACE;
        frame[6..].copy_from_slice(id.as_slice());
        hash.update(frame);
    }
    hash.finalize()
}

fn verify_v3(raw: &[u8], wire: &[u8], count: u16) -> Result<()> {
    let batch = decode_dxa3_wire(wire)?;
    ensure!(
        batch.flags == DXA3_FLAG_COMPACT_BATCH_LOG,
        "unexpected compact log flag"
    );
    ensure!(raw.len() >= 36 && raw[0] == 1, "invalid V3 header");
    ensure!(
        raw[33..36] == wire[7..10],
        "V3 market or action count mismatch"
    );
    let table_len = batch.market_table.len() * 32;
    let mut pos = 36 + table_len;
    ensure!(
        raw.get(36..pos) == Some(&wire[10..10 + table_len]),
        "V3 market table mismatch"
    );
    let mut ids = Vec::with_capacity(batch.actions.len());
    let mut unique = HashSet::with_capacity(batch.actions.len());
    for action in batch.actions {
        let DecodedDxa3Action::Place {
            market_idx,
            packed_flags,
            price,
            qty,
            client_id,
            max_fills,
            ..
        } = action
        else {
            bail!("unexpected taker action")
        };
        let (side, tif, post_only, _) = unpack_dxa3_place_flags(packed_flags)?;
        ensure!(tif == TIF_FOK && !post_only, "expected FOK taker");
        let matched_place = 0x41 | ((side as u8) << 4);
        ensure!(
            raw.get(pos..pos + 2) == Some([matched_place, market_idx].as_slice()),
            "rejected or mismatched V3 taker placement"
        );
        pos += 2;
        let order = read_v3_place(raw, &mut pos, price, qty, client_id, max_fills)?;
        ensure!(unique.insert(order), "duplicate V3 taker order");
        ids.push(B256::left_padding_from(&order.to_be_bytes()));
    }
    ensure!(pos == raw.len(), "trailing V3 log data");
    ensure!(
        accepted_commitment(wire, count, ids.into_iter()) == raw[1..33],
        "V3 result commitment mismatch"
    );
    Ok(())
}

fn verify_v2(raw: &[u8], wire: &[u8], count: u16, principal: Address) -> Result<Vec<B256>> {
    ensure!(
        raw.len() == 54 + 35 * usize::from(count) && raw[52..54] == count.to_be_bytes(),
        "V2 outcome count mismatch"
    );
    ensure!(raw[32..52] == principal[..], "V2 principal mismatch");
    let records = raw[54..].as_chunks::<35>().0.iter();
    for record in records.clone() {
        ensure!(
            record[..3] == [1, 0, 0] && record[3..] != [0; 32],
            "rejected or invalid V2 taker placement"
        );
    }
    let ids: Vec<_> = records.map(|r| B256::from_slice(&r[3..])).collect();
    ensure!(
        accepted_commitment(wire, count, ids.iter().copied()) == raw[..32],
        "V2 result commitment mismatch"
    );
    Ok(ids)
}

// Legacy and compact V2 outcomes share separate TradeFill events. Both must
// consume the same two distinct maker orders required by the fleet observer.
struct Fill {
    market: B256,
    maker: B256,
    taker: B256,
    side: u8,
    price: u64,
    lots: u64,
}

fn verify_fills(wire: &[u8], ids: &[B256], fills: &[Fill]) -> Result<()> {
    ensure!(fills.len() == ids.len() * 2, "incomplete V2 taker fills");
    let mut seen = HashSet::with_capacity(ids.len());
    for ((action, id), [a, b]) in wire[12..]
        .as_chunks::<152>()
        .0
        .iter()
        .zip(ids)
        .zip(fills.as_chunks::<2>().0)
    {
        ensure!(
            seen.insert(id) && a.maker != b.maker,
            "duplicate taker or maker order id"
        );
        let price = u64::from_be_bytes(action[60..68].try_into()?);
        let qty = u64::from_be_bytes(action[68..76].try_into()?);
        ensure!(
            a.lots.checked_add(b.lots) == Some(qty),
            "partial V2 taker fill"
        );
        for fill in [a, b] {
            ensure!(
                fill.market == action[20..52]
                    && fill.taker == *id
                    && fill.maker != *id
                    && fill.maker != B256::ZERO
                    && fill.side == action[52]
                    && fill.price > 0
                    && fill.lots > 0
                    && if fill.side == 0 {
                        fill.price <= price
                    } else {
                        fill.price >= price
                    },
                "V2 fill differs from signed placement"
            );
        }
    }
    Ok(())
}

pub(crate) fn verify_taker_outcomes(
    logs: &[Value],
    principal: Address,
    wire: &[u8],
    expected_actions: usize,
) -> Result<()> {
    ensure!(wire.len() >= 10, "truncated taker batch");
    let count = u16::from_be_bytes([wire[8], wire[9]]);
    ensure!(
        count != 0 && usize::from(count) == expected_actions,
        "signed taker action count mismatch"
    );
    let v3 = wire.starts_with(DXA3_MAGIC);
    if !v3 {
        ensure!(
            wire.starts_with(b"DXA2") && wire.len() == 12 + 152 * expected_actions,
            "invalid DXA2 taker batch"
        );
        for action in wire[12..].as_chunks::<152>().0 {
            ensure!(
                action[0] == 1 && action[54] == TIF_FOK && action[55] & 1 == 0,
                "expected DXA2 FOK place"
            );
        }
    }
    let mut ids = Vec::new();
    let mut fills = Vec::new();
    let mut compact = false;
    for log in logs {
        let addr: Address = serde_json::from_value(log["address"].clone())?;
        if addr != spot_book::SPOT_BOOK {
            continue;
        }
        ensure!(
            log.get("removed").is_none_or(|r| r == false),
            "removed spot-book log"
        );
        let topics = log["topics"]
            .as_array()
            .ok_or_else(|| anyhow::anyhow!("missing topics"))?;
        ensure!(
            (1..=4).contains(&topics.len()),
            "invalid spot-book log topic count"
        );
        let topic = |i: usize| -> Result<B256> {
            let text = topics
                .get(i)
                .and_then(Value::as_str)
                .ok_or_else(|| anyhow::anyhow!("missing topic"))?;
            ensure!(text.starts_with("0x"), "invalid topic");
            Ok(text.parse()?)
        };
        let raw = decode_hex_field(
            log["data"]
                .as_str()
                .ok_or_else(|| anyhow::anyhow!("missing log data"))?,
        )?;
        match topic(0)? {
            COMPACT_BATCH_LOG_V3_TOPIC => {
                ensure!(
                    v3 && !compact && topics.len() == 2 && topic(1)? == principal.into_word(),
                    "duplicate or unexpected V3 compact outcome"
                );
                verify_v3(&raw, wire, count)?;
                compact = true;
            }
            BATCH_OUTCOME_V2_TOPIC => {
                ensure!(
                    !v3 && !compact && ids.is_empty() && topics.len() == 1,
                    "duplicate or unexpected V2 compact outcome"
                );
                ids = verify_v2(&raw, wire, count, principal)?;
                compact = true;
            }
            ACTION_ACCEPTED_TOPIC => {
                let accepted = ids.len();
                ensure!(
                    !v3 && !compact
                        && accepted < expected_actions
                        && topics.len() == 4
                        && raw.len() == 96,
                    "invalid legacy taker outcome"
                );
                let offset = 12 + accepted * 152;
                let mut client = [0; 32];
                client[..16].copy_from_slice(&wire[offset + 4..offset + 20]);
                ensure!(
                    topic(1)? == client
                        && topic(2)? == B256::from(U256::from(accepted))
                        && topic(3)? == wire[offset + 20..offset + 52],
                    "legacy action id, index or market mismatch"
                );
                ensure!(
                    raw[..32] == U256::from(1).to_be_bytes::<32>()
                        && raw[32..64] == principal.into_word()[..]
                        && raw[64..] != [0; 32],
                    "invalid legacy place tag, principal or order id"
                );
                ids.push(B256::from_slice(&raw[64..]));
            }
            ACTION_REJECTED_TOPIC => bail!("rejected legacy taker action"),
            TRADE_FILL_TOPIC => {
                ensure!(
                    !v3 && topics.len() == 4
                        && raw.len() == 160
                        && fills.len() < expected_actions * 2,
                    "unexpected or malformed V2 fill"
                );
                ensure!(
                    raw[..12] == [0; 12]
                        && raw[12..32] != [0; 20]
                        && raw[32..64] == principal.into_word()[..]
                        && raw[64..95] == [0; 31]
                        && raw[96..120] == [0; 24]
                        && raw[128..152] == [0; 24],
                    "bad V2 fill ABI or principal"
                );
                fills.push(Fill {
                    market: topic(1)?,
                    maker: topic(2)?,
                    taker: topic(3)?,
                    side: raw[95],
                    price: u64::from_be_bytes(raw[120..128].try_into()?),
                    lots: u64::from_be_bytes(raw[152..160].try_into()?),
                });
            }
            L3_MUTATION_TOPIC => {
                ensure!(
                    !v3 && topics.len() == 4 && raw.len() == 160,
                    "unexpected or malformed legacy effect"
                );
                for index in 1..4 {
                    topic(index)?;
                }
            }
            // DXA2 also emits OrderPlaced, OrderFilled and fee events. They convey no credit.
            _ => ensure!(!v3, "unexpected event in compact receipt"),
        }
    }
    if v3 {
        ensure!(compact, "missing compact taker outcome");
    } else {
        ensure!(ids.len() == expected_actions, "missing taker outcomes");
        verify_fills(wire, &ids, &fills)?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) fn test_fill(principal: Address, market: B256, maker: u8, taker: u8) -> Value {
    let mut data = [0; 160];
    data[31] = 7;
    data[44..64].copy_from_slice(principal.as_slice());
    data[127] = 100;
    data[159] = 1;
    serde_json::json!({"address":spot_book::SPOT_BOOK,"topics":[TRADE_FILL_TOPIC,market,B256::with_last_byte(maker),B256::with_last_byte(taker)],"data":format!("0x{}",hex::encode(data))})
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const OWNER: Address = Address::repeat_byte(0x11);
    const MARKET: B256 = B256::repeat_byte(0x22);

    fn taker() -> WireAction {
        WireAction::Place {
            market: MARKET,
            side: Side::Buy,
            price: 100,
            quantity: 2,
            take: true,
            post_only: false,
            tif: TIF_FOK,
            expiry: None,
            max_fills: 2,
            pricing_v1: false,
            client_id: None,
            compact_client_id: 0,
        }
    }

    fn event(data: &[u8], v3: bool) -> Value {
        let topics = if v3 {
            vec![COMPACT_BATCH_LOG_V3_TOPIC, OWNER.into_word()]
        } else {
            vec![BATCH_OUTCOME_V2_TOPIC]
        };
        json!({"address":spot_book::SPOT_BOOK,"topics":topics,"data":format!("0x{}",hex::encode(data))})
    }

    #[test]
    fn compact_outcomes_bind_principal_commitment_count_and_fill() {
        assert_eq!(
            COMPACT_BATCH_LOG_V3_TOPIC,
            alloy_primitives::keccak256("ExchangeCompactBatchLogV3(bytes)")
        );
        assert_eq!(
            BATCH_OUTCOME_V2_TOPIC,
            alloy_primitives::keccak256("ExchangeBatchOutcomeV2(bytes)")
        );
        for v3 in [false, true] {
            let wire_type = if v3 {
                OrderBookWire::Dxa3
            } else {
                OrderBookWire::Dxa2
            };
            let (calldata, _) = encode_batch_wire(&[taker()], wire_type).unwrap();
            let wire = abi_unwrap_v2(&calldata).unwrap();
            let order = B256::with_last_byte(3);
            let mut raw = if v3 { vec![1] } else { vec![] };
            raw.extend_from_slice(accepted_commitment(wire, 1, std::iter::once(order)).as_slice());
            if v3 {
                raw.extend_from_slice(&[1, 0, 1]);
                raw.extend_from_slice(MARKET.as_slice());
                raw.extend_from_slice(&[0x41, 0, 3, 100, 2, 0, 0, 2]);
                for maker in [1, 2] {
                    raw.push(0);
                    raw.extend_from_slice(Address::with_last_byte(1).as_slice());
                    raw.extend_from_slice(&[maker, 100, 1, 0, 0, 0]);
                }
            } else {
                raw.extend_from_slice(OWNER.as_slice());
                raw.extend_from_slice(&[0, 1, 1, 0, 0]);
                raw.extend_from_slice(order.as_slice());
            }
            let check = |data: &[u8]| {
                let mut logs = vec![event(data, v3)];
                if !v3 {
                    logs.extend([
                        test_fill(OWNER, MARKET, 1, 3),
                        test_fill(OWNER, MARKET, 2, 3),
                    ]);
                }
                verify_taker_outcomes(&logs, OWNER, wire, 1)
            };
            check(&raw).unwrap();
            let log = event(&raw, v3);
            assert!(
                verify_taker_outcomes(std::slice::from_ref(&log), Address::ZERO, wire, 1).is_err()
            );
            assert!(verify_taker_outcomes(&[log.clone(), log], OWNER, wire, 1).is_err());
            for len in 0..raw.len() {
                assert!(check(&raw[..len]).is_err());
            }
            let corruptions: &[(usize, u8)] = if v3 {
                // commitment, count, market, rejection, bad side, unmatched, malformed
                // scalar, price, quantity, resting lots, incomplete fill, unknown effect.
                &[
                    (1, 0xff),
                    (35, 0),
                    (36, 0),
                    (68, 0x19),
                    (68, 0x51),
                    (68, 1),
                    (70, 0x80),
                    (71, 101),
                    (72, 3),
                    (74, 1),
                    (99, 2),
                    (124, 1),
                    (76, 3),
                ]
            } else {
                &[(0, 0xff), (32, 0), (53, 0), (54, 2), (56, 9), (88, 0)]
            };
            for &(index, byte) in corruptions {
                let mut bad = raw.clone();
                bad[index] = byte;
                assert!(check(&bad).is_err(), "accepted corrupt byte {index}");
            }
            raw.push(0);
            assert!(check(&raw).is_err());
        }
    }
}
