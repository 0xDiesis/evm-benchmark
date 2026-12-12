//! Wire encoders for Diesis exchange action batches (DXA2 and DXA3).
//!
//! DXA2 is the canonical 152B/place, 84B/cancel format accepted by
//! `submitExchangeActionsV2(bytes)`.
//!
//! DXA3 is the compact market-table wire format (`magic = "DXA3"`) that
//! deduplicates 32-byte market IDs into a header table and encodes compact
//! 28B places and 10B cancels with optional compact receipt logging (header
//! flag bit 0).

use super::judged_mix::{MAKER_LOTS, TAKER_LOTS};
use super::spot_book::{self, Side};
use alloy_primitives::{B256, Bytes, U256};
use anyhow::{Result, bail, ensure};
use std::str::FromStr;

/// Wire encoding version for order-book batch transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OrderBookWire {
    /// Canonical DXA2 wire format (152B place, 84B cancel).
    #[default]
    Dxa2,
    /// Compact market-table DXA3 wire format (28B place, 10B cancel).
    Dxa3,
}

impl OrderBookWire {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dxa2 => "dxa2",
            Self::Dxa3 => "dxa3",
        }
    }
}

impl FromStr for OrderBookWire {
    type Err = String;

    fn from_str(s: &str) -> std::result::Result<Self, Self::Err> {
        match s.trim().to_ascii_lowercase().as_str() {
            "dxa2" => Ok(Self::Dxa2),
            "dxa3" => Ok(Self::Dxa3),
            other => Err(format!(
                "Unknown orderbook wire format '{}': expected dxa2 or dxa3",
                other
            )),
        }
    }
}

/// DXA3 4-byte magic prefix.
pub const DXA3_MAGIC: &[u8; 4] = b"DXA3";
/// DXA3 atomicity: `ContinueOnReject`.
pub const DXA3_ATOMICITY_CONTINUE_ON_REJECT: u8 = 1;
/// DXA3 header flags bit 0: emit compact batch log instead of per-action logs.
pub const DXA3_FLAG_COMPACT_LOG: u16 = 0x0001;
/// DXA3 fixed header length: magic(4) + atomicity(1) + flags(2) + market_count(1) + action_count(2).
pub const DXA3_HEADER_LEN: usize = 10;
/// DXA3 compact Place action length: tag(1) + market_idx(1) + packed_flags(1) + max_fills(1) + client_id(8) + price(8) + qty(8).
pub const DXA3_PLACE_LEN: usize = 28;
/// DXA3 compact CancelByOrderId / CancelByClientOrderId length: tag(1) + market_idx(1) + id(8).
pub const DXA3_CANCEL_LEN: usize = 10;

pub const DXA3_TAG_PLACE: u8 = 1;
pub const DXA3_TAG_CANCEL_ORDER_ID: u8 = 2;
pub const DXA3_TAG_CANCEL_CLIENT_ID: u8 = 3;

/// DXA3 `packed_flags` bit layout:
/// - bit 0 (`0x01`): side (0 = Buy, 1 = Sell)
/// - bits 1..=2 (`0x06`): time-in-force (0 = GTC, 1 = GTD, 2 = IOC, 3 = FOK)
/// - bit 3 (`0x08`): post_only
/// - bit 4 (`0x10`): reduce_only
/// - bit 5 (`0x20`): has_client_id
/// - bit 6 (`0x40`): pricing_version == 1
pub const DXA3_PACKED_SIDE_SELL: u8 = 0x01;
pub const DXA3_PACKED_TIF_SHIFT: u8 = 1;
pub const DXA3_PACKED_TIF_MASK: u8 = 0x06;
pub const DXA3_PACKED_POST_ONLY: u8 = 0x08;
pub const DXA3_PACKED_REDUCE_ONLY: u8 = 0x10;
pub const DXA3_PACKED_HAS_CLIENT_ID: u8 = 0x20;
pub const DXA3_PACKED_PRICING_V1: u8 = 0x40;

/// One order-book action ready for DXA2 or DXA3 batch encoding.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WireAction {
    Place {
        market: B256,
        side: Side,
        price: u64,
        quantity: u64,
        take: bool,
        post_only: bool,
        tif: u8,
        max_fills: u16,
        pricing_v1: bool,
        client_id: Option<B256>,
        compact_client_id: u64,
    },
    CancelOrderId {
        market: B256,
        order_id: B256,
        compact_order_id: u64,
    },
    CancelClientOrderId {
        market: B256,
        client_id: B256,
        compact_client_id: u64,
    },
}

impl WireAction {
    pub fn market(&self) -> B256 {
        match *self {
            Self::Place { market, .. }
            | Self::CancelOrderId { market, .. }
            | Self::CancelClientOrderId { market, .. } => market,
        }
    }
}

/// Decoded DXA3 action for testing and verification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DecodedDxa3Action {
    Place {
        market_idx: u8,
        packed_flags: u8,
        max_fills: u8,
        client_id: u64,
        price: u64,
        qty: u64,
    },
    CancelByOrderId {
        market_idx: u8,
        order_id: u64,
    },
    CancelByClientOrderId {
        market_idx: u8,
        client_id: u64,
    },
}

/// Decoded DXA3 batch payload for round-trip verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DecodedDxa3Batch {
    pub atomicity: u8,
    pub flags: u16,
    pub market_table: Vec<B256>,
    pub actions: Vec<DecodedDxa3Action>,
}

/// Wrap raw wire bytes (`DXA2` or `DXA3`) in `submitExchangeActionsV2(bytes)` ABI calldata.
pub fn abi_wrap_v2(wire: &[u8]) -> Bytes {
    let padded = wire.len().next_multiple_of(32);
    let mut input = Vec::with_capacity(68 + padded);
    input.extend_from_slice(&spot_book::selector("submitExchangeActionsV2(bytes)"));
    input.extend_from_slice(&U256::from(32).to_be_bytes::<32>());
    input.extend_from_slice(&U256::from(wire.len()).to_be_bytes::<32>());
    input.extend_from_slice(wire);
    input.resize(68 + padded, 0);
    Bytes::from(input)
}

/// Unwrap raw wire bytes from `submitExchangeActionsV2(bytes)` ABI calldata.
pub fn abi_unwrap_v2(input: &[u8]) -> Result<&[u8]> {
    ensure!(input.len() >= 68, "calldata shorter than ABI header");
    ensure!(
        input[..4] == spot_book::selector("submitExchangeActionsV2(bytes)"),
        "unexpected selector"
    );
    ensure!(
        U256::from_be_slice(&input[4..36]) == U256::from(32),
        "unexpected ABI bytes offset"
    );
    let len = usize::try_from(U256::from_be_slice(&input[36..68]))
        .map_err(|_| anyhow::anyhow!("ABI bytes length overflow"))?;
    let padded = len.next_multiple_of(32);
    ensure!(input.len() == 68 + padded, "calldata length mismatch");
    ensure!(
        input[68 + len..].iter().all(|&b| b == 0),
        "nonzero ABI padding"
    );
    Ok(&input[68..68 + len])
}

/// Encode actions in canonical DXA2 wire format wrapped in `submitExchangeActionsV2(bytes)`.
pub fn encode_dxa2(actions: &[WireAction]) -> (Bytes, u64) {
    let mut wire = Vec::with_capacity(12 + 152 * actions.len());
    wire.extend_from_slice(b"DXA2\x02\x01\0\0"); // V2, ContinueOnReject
    wire.extend_from_slice(
        &u16::try_from(actions.len())
            .expect("validated batch size")
            .to_be_bytes(),
    );
    wire.extend_from_slice(&[0; 2]);
    let mut precharge = 10_000u64;
    let mut matcher_bound = 0u64;

    for (index, &action) in actions.iter().enumerate() {
        let (tag, len) = match action {
            WireAction::Place { .. } => (1u8, 152u16),
            WireAction::CancelOrderId { .. } => (2u8, 84u16),
            WireAction::CancelClientOrderId { .. } => (3u8, 84u16),
        };
        wire.extend_from_slice(&[tag, 0]);
        wire.extend_from_slice(&len.to_be_bytes());
        wire.extend_from_slice(&(index as u128 + 1).to_be_bytes());
        wire.extend_from_slice(action.market().as_slice());

        match action {
            WireAction::Place {
                side,
                price,
                quantity,
                post_only,
                tif,
                max_fills,
                pricing_v1,
                client_id,
                ..
            } => {
                let flags = u8::from(post_only) | (u8::from(pricing_v1) << 2);
                wire.extend_from_slice(&[
                    side as u8,
                    0,
                    tif,
                    flags,
                    u8::from(client_id.is_some()),
                    0,
                    0,
                    0,
                ]);
                matcher_bound = matcher_bound.max(spot_book::match_precharge(u64::from(max_fills)));
                wire.extend_from_slice(&price.to_be_bytes());
                wire.extend_from_slice(&quantity.to_be_bytes());
                wire.extend_from_slice(&[0; 8]); // no expiry
                wire.extend_from_slice(&max_fills.to_be_bytes());
                wire.extend_from_slice(&max_fills.to_be_bytes()); // max price levels
                wire.extend_from_slice(client_id.unwrap_or_default().as_slice());
                wire.extend_from_slice(&[0; 32]); // no margin contribution
            }
            WireAction::CancelOrderId { order_id, .. } => {
                wire.extend_from_slice(order_id.as_slice());
            }
            WireAction::CancelClientOrderId { client_id, .. } => {
                wire.extend_from_slice(client_id.as_slice());
            }
        }
        precharge += wire_action_precharge(action);
    }

    let input = abi_wrap_v2(&wire);
    let gas_limit = spot_book::intrinsic_gas(&input) + precharge.max(matcher_bound);
    (input, gas_limit)
}

/// Encode actions in DXA3 compact market-table wire bytes (without ABI wrapper).
pub fn encode_dxa3_wire(actions: &[WireAction], atomicity: u8, flags: u16) -> Result<Vec<u8>> {
    ensure!(
        !actions.is_empty(),
        "DXA3 batch must contain at least one action"
    );
    let action_count =
        u16::try_from(actions.len()).map_err(|_| anyhow::anyhow!("DXA3 action count overflow"))?;

    // Deduplicate market IDs in order of first appearance.
    let mut market_table: Vec<B256> = Vec::with_capacity(8);
    let mut market_indices: Vec<u8> = Vec::with_capacity(actions.len());
    for action in actions {
        let market = action.market();
        let idx = if let Some(pos) = market_table.iter().position(|&m| m == market) {
            pos
        } else {
            ensure!(
                market_table.len() < usize::from(u8::MAX),
                "DXA3 batch exceeds 255 distinct markets"
            );
            let pos = market_table.len();
            market_table.push(market);
            pos
        };
        market_indices.push(idx as u8);
    }

    let body_cap: usize = actions
        .iter()
        .map(|a| match a {
            WireAction::Place { .. } => DXA3_PLACE_LEN,
            WireAction::CancelOrderId { .. } | WireAction::CancelClientOrderId { .. } => {
                DXA3_CANCEL_LEN
            }
        })
        .sum();
    let mut wire = Vec::with_capacity(DXA3_HEADER_LEN + market_table.len() * 32 + body_cap);

    wire.extend_from_slice(DXA3_MAGIC);
    wire.push(atomicity);
    wire.extend_from_slice(&flags.to_be_bytes());
    wire.push(market_table.len() as u8);
    wire.extend_from_slice(&action_count.to_be_bytes());

    for market in &market_table {
        wire.extend_from_slice(market.as_slice());
    }

    for (action, market_idx) in actions.iter().zip(market_indices) {
        match *action {
            WireAction::Place {
                side,
                price,
                quantity,
                post_only,
                tif,
                max_fills,
                pricing_v1,
                client_id,
                compact_client_id,
                ..
            } => {
                let fills = u8::try_from(max_fills)
                    .map_err(|_| anyhow::anyhow!("DXA3 max_fills exceeds u8"))?;
                let has_client_id = client_id.is_some() || compact_client_id != 0;
                let packed_flags =
                    pack_dxa3_flags(side, tif, post_only, false, has_client_id, pricing_v1);
                wire.push(DXA3_TAG_PLACE);
                wire.push(market_idx);
                wire.push(packed_flags);
                wire.push(fills);
                wire.extend_from_slice(&compact_client_id.to_be_bytes());
                wire.extend_from_slice(&price.to_be_bytes());
                wire.extend_from_slice(&quantity.to_be_bytes());
            }
            WireAction::CancelOrderId {
                compact_order_id, ..
            } => {
                wire.push(DXA3_TAG_CANCEL_ORDER_ID);
                wire.push(market_idx);
                wire.extend_from_slice(&compact_order_id.to_be_bytes());
            }
            WireAction::CancelClientOrderId {
                compact_client_id, ..
            } => {
                wire.push(DXA3_TAG_CANCEL_CLIENT_ID);
                wire.push(market_idx);
                wire.extend_from_slice(&compact_client_id.to_be_bytes());
            }
        }
    }

    Ok(wire)
}

/// Encode actions in DXA3 wire format wrapped in `submitExchangeActionsV2(bytes)` calldata,
/// setting compact-log flag bit 0 by default.
pub fn encode_dxa3(actions: &[WireAction], compact_log: bool) -> (Bytes, u64) {
    let flags = if compact_log {
        DXA3_FLAG_COMPACT_LOG
    } else {
        0
    };
    let wire = encode_dxa3_wire(actions, DXA3_ATOMICITY_CONTINUE_ON_REJECT, flags)
        .expect("validated DXA3 batch");
    let mut precharge = 10_000u64;
    let mut matcher_bound = 0u64;
    for &action in actions {
        if let WireAction::Place { max_fills, .. } = action {
            matcher_bound = matcher_bound.max(spot_book::match_precharge(u64::from(max_fills)));
        }
        precharge += wire_action_precharge(action);
    }
    let input = abi_wrap_v2(&wire);
    let gas_limit = spot_book::intrinsic_gas(&input) + precharge.max(matcher_bound);
    (input, gas_limit)
}

/// Encode a batch in the requested wire format (`Dxa2` or `Dxa3`).
pub fn encode_batch_wire(actions: &[WireAction], wire: OrderBookWire) -> (Bytes, u64) {
    match wire {
        OrderBookWire::Dxa2 => encode_dxa2(actions),
        OrderBookWire::Dxa3 => encode_dxa3(actions, true),
    }
}

/// Pack DXA3 Place flags into one compact byte.
pub const fn pack_dxa3_flags(
    side: Side,
    tif: u8,
    post_only: bool,
    reduce_only: bool,
    has_client_id: bool,
    pricing_v1: bool,
) -> u8 {
    let mut flags = (side as u8) & DXA3_PACKED_SIDE_SELL;
    flags |= (tif & 0x03) << DXA3_PACKED_TIF_SHIFT;
    if post_only {
        flags |= DXA3_PACKED_POST_ONLY;
    }
    if reduce_only {
        flags |= DXA3_PACKED_REDUCE_ONLY;
    }
    if has_client_id {
        flags |= DXA3_PACKED_HAS_CLIENT_ID;
    }
    if pricing_v1 {
        flags |= DXA3_PACKED_PRICING_V1;
    }
    flags
}

/// Decode DXA3 wire bytes into header, market table, and compact actions.
pub fn decode_dxa3_wire(wire: &[u8]) -> Result<DecodedDxa3Batch> {
    ensure!(
        wire.len() >= DXA3_HEADER_LEN,
        "DXA3 payload truncated header"
    );
    ensure!(&wire[..4] == DXA3_MAGIC, "invalid DXA3 magic");
    let atomicity = wire[4];
    ensure!(atomicity <= 1, "invalid DXA3 atomicity {}", atomicity);
    let flags = u16::from_be_bytes([wire[5], wire[6]]);
    let market_count = usize::from(wire[7]);
    let action_count = usize::from(u16::from_be_bytes([wire[8], wire[9]]));
    ensure!(market_count > 0, "DXA3 market_count must be > 0");
    ensure!(action_count > 0, "DXA3 action_count must be > 0");

    let table_end = DXA3_HEADER_LEN + market_count * 32;
    ensure!(wire.len() >= table_end, "DXA3 truncated market table");
    let mut market_table = Vec::with_capacity(market_count);
    for chunk in wire[DXA3_HEADER_LEN..table_end].as_chunks::<32>().0 {
        market_table.push(B256::from_slice(chunk));
    }

    let mut offset = table_end;
    let mut actions = Vec::with_capacity(action_count);
    for _ in 0..action_count {
        ensure!(offset < wire.len(), "DXA3 truncated action record");
        let tag = wire[offset];
        match tag {
            DXA3_TAG_PLACE => {
                ensure!(
                    offset + DXA3_PLACE_LEN <= wire.len(),
                    "DXA3 truncated Place action"
                );
                let market_idx = wire[offset + 1];
                ensure!(
                    usize::from(market_idx) < market_count,
                    "DXA3 market_idx {} out of bounds",
                    market_idx
                );
                let packed_flags = wire[offset + 2];
                let max_fills = wire[offset + 3];
                let client_id =
                    u64::from_be_bytes(wire[offset + 4..offset + 12].try_into().unwrap());
                let price = u64::from_be_bytes(wire[offset + 12..offset + 20].try_into().unwrap());
                let qty = u64::from_be_bytes(wire[offset + 20..offset + 28].try_into().unwrap());
                actions.push(DecodedDxa3Action::Place {
                    market_idx,
                    packed_flags,
                    max_fills,
                    client_id,
                    price,
                    qty,
                });
                offset += DXA3_PLACE_LEN;
            }
            DXA3_TAG_CANCEL_ORDER_ID => {
                ensure!(
                    offset + DXA3_CANCEL_LEN <= wire.len(),
                    "DXA3 truncated CancelByOrderId action"
                );
                let market_idx = wire[offset + 1];
                ensure!(
                    usize::from(market_idx) < market_count,
                    "DXA3 market_idx {} out of bounds",
                    market_idx
                );
                let order_id =
                    u64::from_be_bytes(wire[offset + 2..offset + 10].try_into().unwrap());
                actions.push(DecodedDxa3Action::CancelByOrderId {
                    market_idx,
                    order_id,
                });
                offset += DXA3_CANCEL_LEN;
            }
            DXA3_TAG_CANCEL_CLIENT_ID => {
                ensure!(
                    offset + DXA3_CANCEL_LEN <= wire.len(),
                    "DXA3 truncated CancelByClientOrderId action"
                );
                let market_idx = wire[offset + 1];
                ensure!(
                    usize::from(market_idx) < market_count,
                    "DXA3 market_idx {} out of bounds",
                    market_idx
                );
                let client_id =
                    u64::from_be_bytes(wire[offset + 2..offset + 10].try_into().unwrap());
                actions.push(DecodedDxa3Action::CancelByClientOrderId {
                    market_idx,
                    client_id,
                });
                offset += DXA3_CANCEL_LEN;
            }
            other => bail!("unknown DXA3 action tag {}", other),
        }
    }
    ensure!(offset == wire.len(), "DXA3 trailing bytes after actions");

    Ok(DecodedDxa3Batch {
        atomicity,
        flags,
        market_table,
        actions,
    })
}

/// Conservative per-action gas precharge matching `exchange-wire/src/actions_v2/admission.rs`.
pub fn wire_action_precharge(action: WireAction) -> u64 {
    const L3_BYTES: u64 = 288;
    const OUTCOME_BYTES: u64 = 256;
    const FILL_BYTES: u64 = 288;
    const FEE_BYTES: u64 = 224;
    let (radix, storage, log_bytes) = match action {
        WireAction::Place {
            take,
            post_only,
            max_fills,
            pricing_v1,
            ..
        } => {
            let fills = if post_only {
                0
            } else if take {
                u64::from(max_fills).max(TAKER_LOTS)
            } else {
                u64::from(max_fills).max(MAKER_LOTS)
            };
            let v1_extra = u64::from(pricing_v1) * (4 + fills * 2);
            (
                (2 * fills + 3) * 64,
                (fills + 2) * 71 + fills * 40 + (fills + 1) * 6 + v1_extra,
                (2 * fills + 1) * L3_BYTES + 256 + fills * (512 + 2 * FEE_BYTES + FILL_BYTES),
            )
        }
        WireAction::CancelOrderId { .. } | WireAction::CancelClientOrderId { .. } => {
            (64, 71 + 40 + 6, L3_BYTES + 256)
        }
    };
    radix * 50 + storage * 200 + (log_bytes + OUTCOME_BYTES) * 2
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wire_format_parsing() {
        assert_eq!(
            OrderBookWire::from_str("dxa2").unwrap(),
            OrderBookWire::Dxa2
        );
        assert_eq!(
            OrderBookWire::from_str("DXA3").unwrap(),
            OrderBookWire::Dxa3
        );
        assert!(OrderBookWire::from_str("dxa1").is_err());
    }

    #[test]
    fn dxa3_roundtrip_all_action_types_and_market_dedup() {
        let m0 = B256::repeat_byte(0x11);
        let m1 = B256::repeat_byte(0x22);
        let actions = vec![
            WireAction::Place {
                market: m0,
                side: Side::Buy,
                price: 995,
                quantity: 1,
                take: false,
                post_only: true,
                tif: 0,
                max_fills: 0,
                pricing_v1: false,
                client_id: Some(B256::with_last_byte(7)),
                compact_client_id: 0x0102_0304_0506_0708,
            },
            WireAction::CancelOrderId {
                market: m1,
                order_id: B256::with_last_byte(9),
                compact_order_id: 42,
            },
            WireAction::CancelClientOrderId {
                market: m0,
                client_id: B256::with_last_byte(7),
                compact_client_id: 0x0102_0304_0506_0708,
            },
            WireAction::Place {
                market: m1,
                side: Side::Sell,
                price: 990,
                quantity: 4,
                take: true,
                post_only: false,
                tif: 3, // FOK
                max_fills: 2,
                pricing_v1: true,
                client_id: None,
                compact_client_id: 0,
            },
        ];

        let (calldata, gas) = encode_dxa3(&actions, true);
        assert!(gas > 21_000);
        let wire = abi_unwrap_v2(&calldata).expect("ABI unwrap");
        let decoded = decode_dxa3_wire(wire).expect("DXA3 decode");

        assert_eq!(decoded.atomicity, DXA3_ATOMICITY_CONTINUE_ON_REJECT);
        assert_eq!(decoded.flags, DXA3_FLAG_COMPACT_LOG);
        assert_eq!(decoded.market_table, vec![m0, m1]);
        assert_eq!(decoded.actions.len(), 4);
        assert_eq!(
            decoded.actions[0],
            DecodedDxa3Action::Place {
                market_idx: 0,
                packed_flags: DXA3_PACKED_POST_ONLY | DXA3_PACKED_HAS_CLIENT_ID,
                max_fills: 0,
                client_id: 0x0102_0304_0506_0708,
                price: 995,
                qty: 1,
            }
        );
        assert_eq!(
            decoded.actions[1],
            DecodedDxa3Action::CancelByOrderId {
                market_idx: 1,
                order_id: 42,
            }
        );
        assert_eq!(
            decoded.actions[2],
            DecodedDxa3Action::CancelByClientOrderId {
                market_idx: 0,
                client_id: 0x0102_0304_0506_0708,
            }
        );
        assert_eq!(
            decoded.actions[3],
            DecodedDxa3Action::Place {
                market_idx: 1,
                packed_flags: DXA3_PACKED_SIDE_SELL
                    | (3 << DXA3_PACKED_TIF_SHIFT)
                    | DXA3_PACKED_PRICING_V1,
                max_fills: 2,
                client_id: 0,
                price: 990,
                qty: 4,
            }
        );
    }

    #[test]
    fn dxa3_achieves_large_calldata_compression_over_dxa2() {
        let market = B256::repeat_byte(0xab);
        let actions: Vec<_> = (0..128u64)
            .map(|i| WireAction::Place {
                market,
                side: Side::Buy,
                price: 995,
                quantity: 1,
                take: false,
                post_only: true,
                tif: 0,
                max_fills: 0,
                pricing_v1: false,
                client_id: Some(B256::with_last_byte(i as u8)),
                compact_client_id: i + 1,
            })
            .collect();
        let (dxa2_cd, _) = encode_dxa2(&actions);
        let (dxa3_cd, _) = encode_dxa3(&actions, true);
        let dxa2_wire = abi_unwrap_v2(&dxa2_cd).unwrap();
        let dxa3_wire = abi_unwrap_v2(&dxa3_cd).unwrap();
        assert_eq!(dxa2_wire.len(), 12 + 128 * 152);
        assert_eq!(dxa3_wire.len(), DXA3_HEADER_LEN + 32 + 128 * DXA3_PLACE_LEN);
        assert!(dxa2_wire.len() > dxa3_wire.len() * 5);
    }

    #[test]
    fn dxa3_decoder_rejects_malformed_payloads() {
        let m0 = B256::repeat_byte(0x11);
        let valid = encode_dxa3_wire(
            &[WireAction::CancelClientOrderId {
                market: m0,
                client_id: B256::with_last_byte(1),
                compact_client_id: 1,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_LOG,
        )
        .unwrap();
        assert!(decode_dxa3_wire(&valid).is_ok());
        assert!(decode_dxa3_wire(&valid[..valid.len() - 1]).is_err());

        let mut trailing = valid.clone();
        trailing.push(0);
        assert!(decode_dxa3_wire(&trailing).is_err());

        let mut bad_magic = valid.clone();
        bad_magic[3] = b'2';
        assert!(decode_dxa3_wire(&bad_magic).is_err());

        let mut bad_tag = valid.clone();
        bad_tag[DXA3_HEADER_LEN + 32] = 9;
        assert!(decode_dxa3_wire(&bad_tag).is_err());

        let mut bad_market_idx = valid;
        bad_market_idx[DXA3_HEADER_LEN + 32 + 1] = 1;
        assert!(decode_dxa3_wire(&bad_market_idx).is_err());
    }
}
