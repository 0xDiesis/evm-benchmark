//! Wire encoders for Diesis exchange action batches (DXA2 and DXA3).
//!
//! DXA2 is the canonical 152B/place, 84B/cancel format accepted by
//! `submitExchangeActionsV2(bytes)`.
//!
//! DXA3 is the compact market-table wire format (`magic = "DXA3"`) aligned
//! byte-for-byte with `diesis-exchange-wire/src/dxa3.rs`:
//!
//! ```text
//! header  := "DXA3" | atomicity u8 | flags u16 | market_count u8 (1..=64)
//!            | action_count u16 (>= 1) | market_table [bytes32; market_count]
//! place   := 0x01 | market u8 | packed u8 | max_fills u8 | client_id u64
//!            | price u64 | lots u64 [| expiry u64 when GTD]
//! cancel  := 0x02 | market u8 | order_id u64
//!          | 0x03 | market u8 | client_order_id u64
//! replace := 0x04 | market u8 | packed u8 | max_fills u8 | cancel_id u64
//!            | new_client_id u64 | price u64 | lots u64 [| expiry u64 when GTD]
//! ```

use super::judged_mix::{MAKER_LOTS, TAKER_LOTS};
use super::spot_book::{self, Side};
use alloy_primitives::{B256, Bytes, U256};
use anyhow::{Result, bail, ensure};
use std::collections::HashSet;
use std::str::FromStr;

/// Wire encoding version for order-book batch transactions.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OrderBookWire {
    /// Canonical DXA2 wire format (152B place, 84B cancel).
    #[default]
    Dxa2,
    /// Compact market-table DXA3 wire format (28B place, 10B cancel, 36B replace).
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
/// DXA3 atomicity: `AtomicAll`.
pub const DXA3_ATOMICITY_ATOMIC_ALL: u8 = 0;
/// DXA3 atomicity: `ContinueOnReject`.
pub const DXA3_ATOMICITY_CONTINUE_ON_REJECT: u8 = 1;
/// DXA3 header flags bit 0: emit one `ExchangeCompactBatchLogV3` instead of per-effect logs.
pub const DXA3_FLAG_COMPACT_BATCH_LOG: u16 = 0x0001;
/// Backward-compatible alias for [`DXA3_FLAG_COMPACT_BATCH_LOG`].
pub const DXA3_FLAG_COMPACT_LOG: u16 = DXA3_FLAG_COMPACT_BATCH_LOG;
/// Largest market table one DXA3 batch can carry (canonical `dxa3.rs`).
pub const DXA3_MAX_MARKETS: usize = 64;

/// DXA3 fixed header length: magic(4) + atomicity(1) + flags(2) + market_count(1) + action_count(2).
pub const DXA3_HEADER_LEN: usize = 10;
/// DXA3 compact Place length (non-GTD): tag(1) + market(1) + packed(1) + max_fills(1) + client_id(8) + price(8) + lots(8).
pub const DXA3_PLACE_LEN: usize = 28;
/// DXA3 compact CancelByOrderId / CancelByClientOrderId length: tag(1) + market(1) + id(8).
pub const DXA3_CANCEL_LEN: usize = 10;
/// DXA3 compact CancelReplace length (non-GTD): tag(1) + market(1) + packed(1) + max_fills(1) + cancel_id(8) + new_client_id(8) + price(8) + lots(8).
pub const DXA3_CANCEL_REPLACE_LEN: usize = 36;

pub const DXA3_TAG_PLACE: u8 = 0x01;
pub const DXA3_TAG_CANCEL_ORDER_ID: u8 = 0x02;
pub const DXA3_TAG_CANCEL_CLIENT_ID: u8 = 0x03;
pub const DXA3_TAG_CANCEL_REPLACE: u8 = 0x04;

/// Canonical `place.packed` bit layout (`diesis-exchange-wire/src/dxa3.rs`):
/// - bit 0 (`0x01`): `side` (`0 = Buy`, `1 = Sell`)
/// - bits 1..=3 (`0x0e`): `tif` (`0 = GTC`, `1 = GTD`, `2 = IOC`, `3 = FOK`; `> 3` invalid)
/// - bit 4 (`0x10`): `post_only`
/// - bit 5 (`0x20`): `pricing_v1`
/// - bits 6..=7 (`0xc0`): reserved (MUST be 0)
pub const DXA3_PACKED_SIDE_SELL: u8 = 0x01;
pub const DXA3_PACKED_TIF_SHIFT: u8 = 1;
pub const DXA3_PACKED_TIF_MASK: u8 = 0x0e;
pub const DXA3_PACKED_POST_ONLY: u8 = 0x10;
pub const DXA3_PACKED_PRICING_V1: u8 = 0x20;
pub const DXA3_PACKED_RESERVED_MASK: u8 = 0xc0;

/// Canonical `replace.packed` bit 0 (`0 = OrderId`, `1 = ClientOrderId`).
/// Bits 1..=6 carry `place.packed << 1`; bit 7 MUST be 0.
pub const DXA3_REPLACE_CANCEL_BY_CLIENT: u8 = 0x01;

pub const TIF_GTC: u8 = 0;
pub const TIF_GTD: u8 = 1;
pub const TIF_IOC: u8 = 2;
pub const TIF_FOK: u8 = 3;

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
        expiry: Option<u64>,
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
    CancelReplace {
        market: B256,
        cancel_by_client: bool,
        cancel_id: u64,
        side: Side,
        price: u64,
        quantity: u64,
        post_only: bool,
        tif: u8,
        expiry: Option<u64>,
        max_fills: u16,
        pricing_v1: bool,
        new_client_id: u64,
    },
}

impl WireAction {
    pub fn market(&self) -> B256 {
        match *self {
            Self::Place { market, .. }
            | Self::CancelOrderId { market, .. }
            | Self::CancelClientOrderId { market, .. }
            | Self::CancelReplace { market, .. } => market,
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
        expiry: Option<u64>,
    },
    CancelByOrderId {
        market_idx: u8,
        order_id: u64,
    },
    CancelByClientOrderId {
        market_idx: u8,
        client_id: u64,
    },
    CancelReplace {
        market_idx: u8,
        packed_flags: u8,
        max_fills: u8,
        cancel_id: u64,
        new_client_id: u64,
        price: u64,
        qty: u64,
        expiry: Option<u64>,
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
    ensure!(len <= input.len() - 68, "calldata length exceeds payload");
    let padded = len.next_multiple_of(32);
    ensure!(input.len() == 68 + padded, "calldata length mismatch");
    ensure!(
        input[68 + len..].iter().all(|&b| b == 0),
        "nonzero ABI padding"
    );
    Ok(&input[68..68 + len])
}

/// Pack canonical DXA3 `place.packed` flags into the 6 low bits (`diesis-exchange-wire/src/dxa3.rs`).
pub fn pack_dxa3_place_flags(side: Side, tif: u8, post_only: bool, pricing_v1: bool) -> Result<u8> {
    ensure!(tif <= TIF_FOK, "invalid DXA3 time-in-force {}", tif);
    ensure!(
        !(post_only && tif >= TIF_IOC),
        "DXA3 post-only order cannot use IOC or FOK time-in-force"
    );
    let side_bit = (side as u8) & DXA3_PACKED_SIDE_SELL;
    Ok(side_bit
        | (tif << DXA3_PACKED_TIF_SHIFT)
        | (u8::from(post_only) << 4)
        | (u8::from(pricing_v1) << 5))
}

/// Pack canonical DXA3 `replace.packed` flags (`cancel_by_client | (place.packed << 1)`).
pub fn pack_dxa3_replace_flags(
    cancel_by_client: bool,
    side: Side,
    tif: u8,
    post_only: bool,
    pricing_v1: bool,
) -> Result<u8> {
    let place_packed = pack_dxa3_place_flags(side, tif, post_only, pricing_v1)?;
    Ok((place_packed << 1) | u8::from(cancel_by_client))
}

/// Validate canonical DXA3 `place.packed` bits and return `(side, tif, post_only, pricing_v1)`.
pub fn unpack_dxa3_place_flags(packed: u8) -> Result<(Side, u8, bool, bool)> {
    ensure!(
        packed & DXA3_PACKED_RESERVED_MASK == 0,
        "nonzero reserved bits in DXA3 place flags: {packed:#04x}"
    );
    let tif = (packed >> DXA3_PACKED_TIF_SHIFT) & 0x07;
    ensure!(tif <= TIF_FOK, "unknown DXA3 time-in-force {}", tif);
    let post_only = packed & DXA3_PACKED_POST_ONLY != 0;
    ensure!(
        !(post_only && tif >= TIF_IOC),
        "DXA3 post-only order cannot use IOC or FOK time-in-force"
    );
    let side = if packed & DXA3_PACKED_SIDE_SELL == 0 {
        Side::Buy
    } else {
        Side::Sell
    };
    let pricing_v1 = packed & DXA3_PACKED_PRICING_V1 != 0;
    Ok((side, tif, post_only, pricing_v1))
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
            WireAction::CancelReplace { .. } => (4u8, 188u16),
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
                expiry,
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
                wire.extend_from_slice(&expiry.unwrap_or(0).to_be_bytes());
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
            WireAction::CancelReplace {
                cancel_by_client,
                cancel_id,
                side,
                price,
                quantity,
                post_only,
                tif,
                expiry,
                max_fills,
                pricing_v1,
                new_client_id,
                ..
            } => {
                let flags = u8::from(post_only) | (u8::from(pricing_v1) << 2);
                wire.extend_from_slice(&[
                    u8::from(cancel_by_client),
                    side as u8,
                    0,
                    tif,
                    flags,
                    u8::from(new_client_id != 0),
                    0,
                    0,
                ]);
                wire.extend_from_slice(
                    B256::left_padding_from(&cancel_id.to_be_bytes()).as_slice(),
                );
                matcher_bound = matcher_bound.max(spot_book::match_precharge(u64::from(max_fills)));
                wire.extend_from_slice(&price.to_be_bytes());
                wire.extend_from_slice(&quantity.to_be_bytes());
                wire.extend_from_slice(&expiry.unwrap_or(0).to_be_bytes());
                wire.extend_from_slice(&max_fills.to_be_bytes());
                wire.extend_from_slice(&max_fills.to_be_bytes());
                let cid_word = if new_client_id != 0 {
                    B256::left_padding_from(&new_client_id.to_be_bytes())
                } else {
                    B256::ZERO
                };
                wire.extend_from_slice(cid_word.as_slice());
                wire.extend_from_slice(&[0; 32]);
            }
        }
        precharge += wire_action_precharge(action);
    }

    let input = abi_wrap_v2(&wire);
    let gas_limit = spot_book::intrinsic_gas(&input) + precharge.max(matcher_bound);
    (input, gas_limit)
}

/// Encode actions in canonical DXA3 compact market-table wire bytes (without ABI wrapper).
pub fn encode_dxa3_wire(actions: &[WireAction], atomicity: u8, flags: u16) -> Result<Vec<u8>> {
    ensure!(
        !actions.is_empty(),
        "DXA3 batch must contain at least one action"
    );
    ensure!(atomicity <= 1, "invalid DXA3 atomicity {}", atomicity);
    ensure!(
        flags & !DXA3_FLAG_COMPACT_BATCH_LOG == 0,
        "nonzero reserved DXA3 header flags {flags:#06x}"
    );
    let action_count =
        u16::try_from(actions.len()).map_err(|_| anyhow::anyhow!("DXA3 action count overflow"))?;

    // Deduplicate market IDs in canonical first-use order (1..=64, nonzero).
    let mut market_table: Vec<B256> = Vec::with_capacity(8);
    let mut market_indices: Vec<u8> = Vec::with_capacity(actions.len());
    for action in actions {
        let market = action.market();
        ensure!(market != B256::ZERO, "DXA3 market id must be nonzero");
        let idx = if let Some(pos) = market_table.iter().position(|&m| m == market) {
            pos
        } else {
            ensure!(
                market_table.len() < DXA3_MAX_MARKETS,
                "DXA3 batch exceeds {} distinct markets",
                DXA3_MAX_MARKETS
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
            WireAction::Place { expiry, .. } => {
                DXA3_PLACE_LEN + if expiry.is_some() { 8 } else { 0 }
            }
            WireAction::CancelOrderId { .. } | WireAction::CancelClientOrderId { .. } => {
                DXA3_CANCEL_LEN
            }
            WireAction::CancelReplace { expiry, .. } => {
                DXA3_CANCEL_REPLACE_LEN + if expiry.is_some() { 8 } else { 0 }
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
                expiry,
                max_fills,
                pricing_v1,
                client_id,
                compact_client_id,
                ..
            } => {
                ensure!(
                    price > 0 && quantity > 0,
                    "DXA3 place price/qty must be > 0"
                );
                if client_id == Some(B256::ZERO) {
                    bail!("DXA3 noncanonical zero client order id");
                }
                if client_id.is_some() {
                    ensure!(
                        compact_client_id != 0,
                        "DXA3 compact_client_id must be nonzero when client_id is present"
                    );
                }
                let fills = u8::try_from(max_fills)
                    .map_err(|_| anyhow::anyhow!("DXA3 max_fills exceeds u8"))?;
                if post_only {
                    ensure!(fills == 0, "DXA3 post-only place requires max_fills == 0");
                } else {
                    ensure!(fills > 0, "DXA3 executable place requires max_fills > 0");
                }
                ensure!(
                    (tif == TIF_GTD) == expiry.is_some(),
                    "DXA3 expiry must be present iff tif == GTD"
                );
                if let Some(exp) = expiry {
                    ensure!(exp > 0, "DXA3 GTD expiry must be > 0");
                }
                let packed_flags = pack_dxa3_place_flags(side, tif, post_only, pricing_v1)?;
                wire.push(DXA3_TAG_PLACE);
                wire.push(market_idx);
                wire.push(packed_flags);
                wire.push(fills);
                wire.extend_from_slice(&compact_client_id.to_be_bytes());
                wire.extend_from_slice(&price.to_be_bytes());
                wire.extend_from_slice(&quantity.to_be_bytes());
                if let Some(exp) = expiry {
                    wire.extend_from_slice(&exp.to_be_bytes());
                }
            }
            WireAction::CancelOrderId {
                compact_order_id, ..
            } => {
                ensure!(
                    compact_order_id > 0,
                    "DXA3 CancelByOrderId order_id must be > 0"
                );
                wire.push(DXA3_TAG_CANCEL_ORDER_ID);
                wire.push(market_idx);
                wire.extend_from_slice(&compact_order_id.to_be_bytes());
            }
            WireAction::CancelClientOrderId {
                compact_client_id, ..
            } => {
                ensure!(
                    compact_client_id > 0,
                    "DXA3 CancelByClientOrderId client_order_id must be > 0"
                );
                wire.push(DXA3_TAG_CANCEL_CLIENT_ID);
                wire.push(market_idx);
                wire.extend_from_slice(&compact_client_id.to_be_bytes());
            }
            WireAction::CancelReplace {
                cancel_by_client,
                cancel_id,
                side,
                price,
                quantity,
                post_only,
                tif,
                expiry,
                max_fills,
                pricing_v1,
                new_client_id,
                ..
            } => {
                ensure!(cancel_id > 0, "DXA3 CancelReplace cancel_id must be > 0");
                ensure!(
                    price > 0 && quantity > 0,
                    "DXA3 cancel-replace price/qty must be > 0"
                );
                let fills = u8::try_from(max_fills)
                    .map_err(|_| anyhow::anyhow!("DXA3 max_fills exceeds u8"))?;
                if post_only {
                    ensure!(fills == 0, "DXA3 post-only replace requires max_fills == 0");
                } else {
                    ensure!(fills > 0, "DXA3 executable replace requires max_fills > 0");
                }
                ensure!(
                    (tif == TIF_GTD) == expiry.is_some(),
                    "DXA3 expiry must be present iff tif == GTD"
                );
                if let Some(exp) = expiry {
                    ensure!(exp > 0, "DXA3 GTD expiry must be > 0");
                }
                let packed_flags =
                    pack_dxa3_replace_flags(cancel_by_client, side, tif, post_only, pricing_v1)?;
                wire.push(DXA3_TAG_CANCEL_REPLACE);
                wire.push(market_idx);
                wire.push(packed_flags);
                wire.push(fills);
                wire.extend_from_slice(&cancel_id.to_be_bytes());
                wire.extend_from_slice(&new_client_id.to_be_bytes());
                wire.extend_from_slice(&price.to_be_bytes());
                wire.extend_from_slice(&quantity.to_be_bytes());
                if let Some(exp) = expiry {
                    wire.extend_from_slice(&exp.to_be_bytes());
                }
            }
        }
    }

    Ok(wire)
}

/// Encode actions in DXA3 wire format wrapped in `submitExchangeActionsV2(bytes)` calldata,
/// setting compact-log flag bit 0 when `compact_log` is true.
pub fn encode_dxa3(actions: &[WireAction], compact_log: bool) -> Result<(Bytes, u64)> {
    let flags = if compact_log {
        DXA3_FLAG_COMPACT_BATCH_LOG
    } else {
        0
    };
    let wire = encode_dxa3_wire(actions, DXA3_ATOMICITY_CONTINUE_ON_REJECT, flags)?;
    let input = abi_wrap_v2(&wire);
    let gas_limit = if compact_log {
        compact_gas_limit(actions)
    } else {
        batch_gas_limit(&input, actions)
    };
    ensure!(
        gas_limit <= MAX_TRANSACTION_GAS,
        "DXA3 batch of {} actions needs {gas_limit} gas, more than one transaction may hold",
        actions.len()
    );
    Ok((input, gas_limit))
}

/// The most gas a Diesis transaction may declare.
const MAX_TRANSACTION_GAS: u64 = 1 << 24;

/// Gas limit of a compact batch. Its schedule charges far less, but the limit
/// also buys the exchange work the batch may do: 40,000 plus 8,000 per action,
/// where every fill past the first counts as one more action. That is 8,000 per
/// order less than the rule in the node's `docs/spec/exchange.md`, because takers
/// here allow one fill more than they can use.
fn compact_gas_limit(actions: &[WireAction]) -> u64 {
    let units: u64 = actions
        .iter()
        .map(|action| match *action {
            WireAction::Place { max_fills, .. } | WireAction::CancelReplace { max_fills, .. } => {
                u64::from(max_fills.max(1))
            }
            WireAction::CancelOrderId { .. } | WireAction::CancelClientOrderId { .. } => 1,
        })
        .sum();
    40_000 + 8_000 * units
}

/// Gas limit of a batch with ordinary receipts: the wide-batch precharge.
fn batch_gas_limit(input: &[u8], actions: &[WireAction]) -> u64 {
    let mut precharge = 10_000u64;
    let mut matcher_bound = 0u64;
    for &action in actions {
        match action {
            WireAction::Place { max_fills, .. } | WireAction::CancelReplace { max_fills, .. } => {
                matcher_bound = matcher_bound.max(spot_book::match_precharge(u64::from(max_fills)));
            }
            WireAction::CancelOrderId { .. } | WireAction::CancelClientOrderId { .. } => {}
        }
        precharge += wire_action_precharge(action);
    }
    spot_book::intrinsic_gas(input) + precharge.max(matcher_bound)
}

/// Encode a batch in the requested wire format (`Dxa2` or `Dxa3`).
pub fn encode_batch_wire(actions: &[WireAction], wire: OrderBookWire) -> Result<(Bytes, u64)> {
    match wire {
        OrderBookWire::Dxa2 => Ok(encode_dxa2(actions)),
        OrderBookWire::Dxa3 => encode_dxa3(actions, true),
    }
}

/// Strictly decode canonical DXA3 wire bytes into header, market table, and compact actions.
pub fn decode_dxa3_wire(wire: &[u8]) -> Result<DecodedDxa3Batch> {
    ensure!(
        wire.len() >= DXA3_HEADER_LEN,
        "DXA3 payload truncated header"
    );
    ensure!(&wire[..4] == DXA3_MAGIC, "invalid DXA3 magic");
    let atomicity = wire[4];
    ensure!(atomicity <= 1, "invalid DXA3 atomicity {}", atomicity);
    let flags = u16::from_be_bytes([wire[5], wire[6]]);
    ensure!(
        flags & !DXA3_FLAG_COMPACT_BATCH_LOG == 0,
        "nonzero reserved DXA3 header flags {flags:#06x}"
    );
    let market_count = usize::from(wire[7]);
    let action_count = usize::from(u16::from_be_bytes([wire[8], wire[9]]));
    ensure!(
        (1..=DXA3_MAX_MARKETS).contains(&market_count),
        "DXA3 market_count {} must be in 1..={}",
        market_count,
        DXA3_MAX_MARKETS
    );
    ensure!(action_count > 0, "DXA3 action_count must be > 0");

    let min_bytes = DXA3_HEADER_LEN + market_count * 32 + action_count * DXA3_CANCEL_LEN;
    ensure!(
        wire.len() >= min_bytes,
        "DXA3 payload shorter than minimum footprint ({} < {})",
        wire.len(),
        min_bytes
    );

    let table_end = DXA3_HEADER_LEN + market_count * 32;
    let mut market_table = Vec::with_capacity(market_count);
    let mut seen_markets = HashSet::with_capacity(market_count);
    for chunk in wire[DXA3_HEADER_LEN..table_end].as_chunks::<32>().0 {
        let market = B256::from_slice(chunk);
        ensure!(market != B256::ZERO, "DXA3 market table contains zero id");
        ensure!(
            seen_markets.insert(market),
            "DXA3 market table contains duplicate market id"
        );
        market_table.push(market);
    }

    let mut offset = table_end;
    let mut actions = Vec::with_capacity(action_count);
    let mut used_markets = 0u64;
    let mut next_first_use = 0usize;
    let mut first_use_seen = 0u64;

    for _ in 0..action_count {
        ensure!(offset + 2 <= wire.len(), "DXA3 truncated action record");
        let tag = wire[offset];
        let market_idx = wire[offset + 1];
        ensure!(
            usize::from(market_idx) < market_count,
            "DXA3 market_idx {} out of bounds (count {})",
            market_idx,
            market_count
        );
        let bit = 1u64 << market_idx;
        if first_use_seen & bit == 0 {
            ensure!(
                usize::from(market_idx) == next_first_use,
                "DXA3 market table is not in canonical first-use order (expected {}, got {})",
                next_first_use,
                market_idx
            );
            first_use_seen |= bit;
            next_first_use += 1;
        }
        used_markets |= bit;

        match tag {
            DXA3_TAG_PLACE => {
                ensure!(
                    offset + DXA3_PLACE_LEN <= wire.len(),
                    "DXA3 truncated Place action"
                );
                let packed_flags = wire[offset + 2];
                let (_, tif, post_only, _) = unpack_dxa3_place_flags(packed_flags)?;
                let max_fills = wire[offset + 3];
                if post_only {
                    ensure!(
                        max_fills == 0,
                        "DXA3 post-only Place requires max_fills == 0"
                    );
                } else {
                    ensure!(
                        max_fills > 0,
                        "DXA3 executable Place requires max_fills > 0"
                    );
                }
                let client_id =
                    u64::from_be_bytes(wire[offset + 4..offset + 12].try_into().unwrap());
                let price = u64::from_be_bytes(wire[offset + 12..offset + 20].try_into().unwrap());
                let qty = u64::from_be_bytes(wire[offset + 20..offset + 28].try_into().unwrap());
                ensure!(price > 0 && qty > 0, "DXA3 Place price and qty must be > 0");
                offset += DXA3_PLACE_LEN;
                let expiry = if tif == TIF_GTD {
                    ensure!(offset + 8 <= wire.len(), "DXA3 truncated Place GTD expiry");
                    let exp = u64::from_be_bytes(wire[offset..offset + 8].try_into().unwrap());
                    ensure!(exp > 0, "DXA3 Place GTD expiry must be > 0");
                    offset += 8;
                    Some(exp)
                } else {
                    None
                };
                actions.push(DecodedDxa3Action::Place {
                    market_idx,
                    packed_flags,
                    max_fills,
                    client_id,
                    price,
                    qty,
                    expiry,
                });
            }
            DXA3_TAG_CANCEL_ORDER_ID => {
                ensure!(
                    offset + DXA3_CANCEL_LEN <= wire.len(),
                    "DXA3 truncated CancelByOrderId action"
                );
                let order_id =
                    u64::from_be_bytes(wire[offset + 2..offset + 10].try_into().unwrap());
                ensure!(order_id > 0, "DXA3 CancelByOrderId order_id must be > 0");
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
                let client_id =
                    u64::from_be_bytes(wire[offset + 2..offset + 10].try_into().unwrap());
                ensure!(
                    client_id > 0,
                    "DXA3 CancelByClientOrderId client_order_id must be > 0"
                );
                actions.push(DecodedDxa3Action::CancelByClientOrderId {
                    market_idx,
                    client_id,
                });
                offset += DXA3_CANCEL_LEN;
            }
            DXA3_TAG_CANCEL_REPLACE => {
                ensure!(
                    offset + DXA3_CANCEL_REPLACE_LEN <= wire.len(),
                    "DXA3 truncated CancelReplace action"
                );
                let packed_flags = wire[offset + 2];
                let (_, tif, post_only, _) = unpack_dxa3_place_flags(packed_flags >> 1)?;
                let max_fills = wire[offset + 3];
                if post_only {
                    ensure!(
                        max_fills == 0,
                        "DXA3 post-only CancelReplace requires max_fills == 0"
                    );
                } else {
                    ensure!(
                        max_fills > 0,
                        "DXA3 executable CancelReplace requires max_fills > 0"
                    );
                }
                let cancel_id =
                    u64::from_be_bytes(wire[offset + 4..offset + 12].try_into().unwrap());
                ensure!(cancel_id > 0, "DXA3 CancelReplace cancel_id must be > 0");
                let new_client_id =
                    u64::from_be_bytes(wire[offset + 12..offset + 20].try_into().unwrap());
                let price = u64::from_be_bytes(wire[offset + 20..offset + 28].try_into().unwrap());
                let qty = u64::from_be_bytes(wire[offset + 28..offset + 36].try_into().unwrap());
                ensure!(
                    price > 0 && qty > 0,
                    "DXA3 CancelReplace price and qty must be > 0"
                );
                offset += DXA3_CANCEL_REPLACE_LEN;
                let expiry = if tif == TIF_GTD {
                    ensure!(
                        offset + 8 <= wire.len(),
                        "DXA3 truncated CancelReplace GTD expiry"
                    );
                    let exp = u64::from_be_bytes(wire[offset..offset + 8].try_into().unwrap());
                    ensure!(exp > 0, "DXA3 CancelReplace GTD expiry must be > 0");
                    offset += 8;
                    Some(exp)
                } else {
                    None
                };
                actions.push(DecodedDxa3Action::CancelReplace {
                    market_idx,
                    packed_flags,
                    max_fills,
                    cancel_id,
                    new_client_id,
                    price,
                    qty,
                    expiry,
                });
            }
            other => bail!("unknown DXA3 action tag {}", other),
        }
    }

    ensure!(offset == wire.len(), "DXA3 trailing bytes after actions");
    let expected_mask = if market_count == 64 {
        u64::MAX
    } else {
        (1u64 << market_count) - 1
    };
    ensure!(
        used_markets == expected_mask,
        "DXA3 market table contains unused market entry"
    );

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
        WireAction::CancelReplace {
            post_only,
            max_fills,
            pricing_v1,
            ..
        } => {
            let fills = if post_only { 0 } else { u64::from(max_fills) };
            let v1_extra = u64::from(pricing_v1) * (4 + fills * 2);
            (
                (2 * fills + 4) * 64,
                (fills + 3) * 71 + (fills + 1) * 40 + (fills + 2) * 6 + v1_extra,
                (2 * fills + 2) * L3_BYTES + 512 + fills * (512 + 2 * FEE_BYTES + FILL_BYTES),
            )
        }
    };
    radix * 50 + storage * 200 + (log_bytes + OUTCOME_BYTES) * 2
}

mod receipts;
#[cfg(test)]
pub(crate) use receipts::test_fill;
pub(crate) use receipts::verify_taker_outcomes;
pub use receipts::{
    ACTION_ACCEPTED_TOPIC, ACTION_REJECTED_TOPIC, BATCH_OUTCOME_V2_TOPIC,
    COMPACT_BATCH_LOG_V3_TOPIC, TRADE_FILL_TOPIC,
};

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
    fn dxa3_canonical_packed_flag_vectors() {
        // Canonical bitfield: side(0) | tif(1..=3) | post_only(4) | pricing_v1(5)
        assert_eq!(
            pack_dxa3_place_flags(Side::Buy, TIF_GTC, true, false).unwrap(),
            0x10
        );
        assert_eq!(
            pack_dxa3_place_flags(Side::Sell, TIF_GTC, true, false).unwrap(),
            0x11
        );
        assert_eq!(
            pack_dxa3_place_flags(Side::Buy, TIF_FOK, false, false).unwrap(),
            0x06
        );
        assert_eq!(
            pack_dxa3_place_flags(Side::Sell, TIF_FOK, false, false).unwrap(),
            0x07
        );
        assert_eq!(
            pack_dxa3_place_flags(Side::Buy, TIF_GTC, true, true).unwrap(),
            0x30
        );
        assert_eq!(
            pack_dxa3_place_flags(Side::Sell, TIF_IOC, false, true).unwrap(),
            0x25
        );
        assert_eq!(
            pack_dxa3_replace_flags(true, Side::Sell, TIF_GTD, false, true).unwrap(),
            0b0100_0111
        );
        // Post-only + IOC/FOK and tif > 3 must fail.
        assert!(pack_dxa3_place_flags(Side::Buy, TIF_IOC, true, false).is_err());
        assert!(pack_dxa3_place_flags(Side::Buy, TIF_FOK, true, false).is_err());
        assert!(pack_dxa3_place_flags(Side::Buy, 4, false, false).is_err());
    }

    #[test]
    fn dxa3_frozen_golden_bytes_match_canonical_exchange_wire() {
        // Frozen vector from diesis-exchange-wire/src/dxa3/tests.rs::wire_bytes_are_frozen.
        let market_a = B256::repeat_byte(0xa1);
        let market_b = B256::repeat_byte(0xb2);

        let one_place = encode_dxa3_wire(
            &[WireAction::Place {
                market: market_a,
                side: Side::Buy,
                price: 0x0102_0304_0506_0708,
                quantity: 9,
                take: false,
                post_only: false,
                tif: TIF_GTC,
                expiry: None,
                max_fills: 3,
                pricing_v1: false,
                client_id: Some(B256::left_padding_from(&5u64.to_be_bytes())),
                compact_client_id: 5,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();

        let mut expected = b"DXA3\x01\x00\x01\x01\x00\x01".to_vec();
        expected.extend_from_slice(market_a.as_slice());
        expected.extend_from_slice(&[0x01, 0, 0x00, 3]);
        expected.extend_from_slice(&5_u64.to_be_bytes());
        expected.extend_from_slice(&0x0102_0304_0506_0708_u64.to_be_bytes());
        expected.extend_from_slice(&9_u64.to_be_bytes());
        assert_eq!(one_place, expected);

        let replace_bytes = encode_dxa3_wire(
            &[WireAction::CancelReplace {
                market: market_b,
                cancel_by_client: true,
                cancel_id: 77,
                side: Side::Sell,
                price: 11,
                quantity: 12,
                post_only: false,
                tif: TIF_GTD,
                expiry: Some(100),
                max_fills: 255,
                pricing_v1: true,
                new_client_id: 78,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            0,
        )
        .unwrap();
        let record_off = DXA3_HEADER_LEN + 32;
        assert_eq!(
            replace_bytes[record_off..record_off + 4],
            [0x04, 0, 0b0100_0111, 255]
        );
        assert_eq!(replace_bytes.len(), DXA3_HEADER_LEN + 32 + 44);
        let decoded = decode_dxa3_wire(&replace_bytes).unwrap();
        assert_eq!(
            decoded.actions[0],
            DecodedDxa3Action::CancelReplace {
                market_idx: 0,
                packed_flags: 0b0100_0111,
                max_fills: 255,
                cancel_id: 77,
                new_client_id: 78,
                price: 11,
                qty: 12,
                expiry: Some(100),
            }
        );
    }

    #[test]
    fn dxa3_every_place_packed_flag_combination_matches_canonical_rules() {
        let market_a = B256::repeat_byte(0xa1);
        let base = encode_dxa3_wire(
            &[WireAction::Place {
                market: market_a,
                side: Side::Buy,
                price: 1000,
                quantity: 9,
                take: false,
                post_only: false,
                tif: TIF_GTC,
                expiry: None,
                max_fills: 3,
                pricing_v1: false,
                client_id: None,
                compact_client_id: 0,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();
        let record = DXA3_HEADER_LEN + 32;
        for packed in 0..=u8::MAX {
            let mut bytes = base.clone();
            bytes[record + 2] = packed;
            let tif = (packed >> 1) & 7;
            let post_only = packed & DXA3_PACKED_POST_ONLY != 0;
            if post_only {
                bytes[record + 3] = 0;
            }
            if tif == TIF_GTD {
                bytes.extend_from_slice(&9_u64.to_be_bytes());
            }
            let valid = packed & DXA3_PACKED_RESERVED_MASK == 0
                && tif <= TIF_FOK
                && !(post_only && tif >= 2);
            assert_eq!(
                decode_dxa3_wire(&bytes).is_ok(),
                valid,
                "packed {packed:#010b}"
            );
        }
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
                tif: TIF_GTC,
                expiry: None,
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
                tif: TIF_FOK,
                expiry: None,
                max_fills: 2,
                pricing_v1: true,
                client_id: None,
                compact_client_id: 0,
            },
            WireAction::Place {
                market: m0,
                side: Side::Buy,
                price: 994,
                quantity: 2,
                take: false,
                post_only: true,
                tif: TIF_GTD,
                expiry: Some(1_700_000_000),
                max_fills: 0,
                pricing_v1: false,
                client_id: None,
                compact_client_id: 0,
            },
            WireAction::CancelReplace {
                market: m1,
                cancel_by_client: false,
                cancel_id: 42,
                side: Side::Buy,
                price: 991,
                quantity: 3,
                post_only: true,
                tif: TIF_GTC,
                expiry: None,
                max_fills: 0,
                pricing_v1: false,
                new_client_id: 99,
            },
        ];

        let (calldata, gas) = encode_dxa3(&actions, true).unwrap();
        // Six actions, one of which may fill twice.
        assert_eq!(gas, 40_000 + 8_000 * 7);
        assert!(gas > spot_book::intrinsic_gas(&calldata) + 5_000 + 6 * 900);
        let wire = abi_unwrap_v2(&calldata).expect("ABI unwrap");
        let decoded = decode_dxa3_wire(wire).expect("DXA3 decode");

        assert_eq!(decoded.atomicity, DXA3_ATOMICITY_CONTINUE_ON_REJECT);
        assert_eq!(decoded.flags, DXA3_FLAG_COMPACT_BATCH_LOG);
        assert_eq!(decoded.market_table, vec![m0, m1]);
        assert_eq!(decoded.actions.len(), 6);
        assert_eq!(
            decoded.actions[0],
            DecodedDxa3Action::Place {
                market_idx: 0,
                packed_flags: 0x10, // post-only GTC buy
                max_fills: 0,
                client_id: 0x0102_0304_0506_0708,
                price: 995,
                qty: 1,
                expiry: None,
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
                packed_flags: 0x27, // sell(1) | FOK(3<<1=6) | pricing_v1(0x20)
                max_fills: 2,
                client_id: 0,
                price: 990,
                qty: 4,
                expiry: None,
            }
        );
        assert_eq!(
            decoded.actions[4],
            DecodedDxa3Action::Place {
                market_idx: 0,
                packed_flags: 0x12, // buy(0) | GTD(1<<1=2) | post_only(0x10)
                max_fills: 0,
                client_id: 0,
                price: 994,
                qty: 2,
                expiry: Some(1_700_000_000),
            }
        );
        assert_eq!(
            decoded.actions[5],
            DecodedDxa3Action::CancelReplace {
                market_idx: 1,
                packed_flags: 0x20, // cancel_by_order(0) | (post_only_gtc_buy(0x10) << 1)
                max_fills: 0,
                cancel_id: 42,
                new_client_id: 99,
                price: 991,
                qty: 3,
                expiry: None,
            }
        );
    }

    #[test]
    fn a_compact_batch_never_declares_more_gas_than_a_transaction_may_hold() {
        let cancels = |count: u64| -> Vec<WireAction> {
            (1..=count)
                .map(|i| WireAction::CancelOrderId {
                    market: B256::repeat_byte(1),
                    order_id: B256::left_padding_from(&i.to_be_bytes()),
                    compact_order_id: i,
                })
                .collect()
        };
        assert_eq!(encode_dxa3(&cancels(256), true).unwrap().1, 2_088_000);
        assert!(encode_dxa3(&cancels(2_093), true).is_err());
    }

    #[test]
    fn dxa3_market_table_enforces_64_cap_first_use_uniqueness_and_usage() {
        let make_batch = |count: u64| -> Vec<WireAction> {
            (1..=count)
                .map(|i| WireAction::CancelOrderId {
                    market: B256::left_padding_from(&i.to_be_bytes()),
                    order_id: B256::left_padding_from(&i.to_be_bytes()),
                    compact_order_id: i,
                })
                .collect()
        };

        let wire64 = encode_dxa3_wire(&make_batch(64), 1, DXA3_FLAG_COMPACT_BATCH_LOG).unwrap();
        let decoded = decode_dxa3_wire(&wire64).unwrap();
        assert_eq!(decoded.market_table.len(), 64);

        // 65 markets must return Err cleanly without panicking.
        assert!(encode_dxa3(&make_batch(65), true).is_err());

        // Non-first-use order, duplicate market, zero market, unused market must fail decode.
        let m0 = B256::repeat_byte(0x11);
        let m1 = B256::repeat_byte(0x22);
        let valid = encode_dxa3_wire(
            &[
                WireAction::CancelOrderId {
                    market: m0,
                    order_id: B256::with_last_byte(1),
                    compact_order_id: 1,
                },
                WireAction::CancelOrderId {
                    market: m1,
                    order_id: B256::with_last_byte(2),
                    compact_order_id: 2,
                },
            ],
            1,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();
        let rec = DXA3_HEADER_LEN + 64;

        let mut dup = valid.clone();
        dup.copy_within(DXA3_HEADER_LEN..DXA3_HEADER_LEN + 32, DXA3_HEADER_LEN + 32);
        assert!(decode_dxa3_wire(&dup).is_err());

        let mut zero = valid.clone();
        zero[DXA3_HEADER_LEN..DXA3_HEADER_LEN + 32].fill(0);
        assert!(decode_dxa3_wire(&zero).is_err());

        let mut unused = valid.clone();
        unused[rec + DXA3_CANCEL_LEN + 1] = 0;
        assert!(decode_dxa3_wire(&unused).is_err());

        let mut out_of_order = valid;
        out_of_order[rec + 1] = 1;
        out_of_order[rec + DXA3_CANCEL_LEN + 1] = 0;
        assert!(decode_dxa3_wire(&out_of_order).is_err());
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
                tif: TIF_GTC,
                expiry: None,
                max_fills: 0,
                pricing_v1: false,
                client_id: Some(B256::with_last_byte((i + 1) as u8)),
                compact_client_id: i + 1,
            })
            .collect();
        let (dxa2_cd, _) = encode_dxa2(&actions);
        let (dxa3_cd, _) = encode_dxa3(&actions, true).unwrap();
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
            DXA3_FLAG_COMPACT_BATCH_LOG,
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

        let mut bad_flags = valid.clone();
        bad_flags[6] = 0x03;
        assert!(decode_dxa3_wire(&bad_flags).is_err());

        let mut bad_tag = valid.clone();
        bad_tag[DXA3_HEADER_LEN + 32] = 9;
        assert!(decode_dxa3_wire(&bad_tag).is_err());

        let mut bad_market_idx = valid;
        bad_market_idx[DXA3_HEADER_LEN + 32 + 1] = 1;
        assert!(decode_dxa3_wire(&bad_market_idx).is_err());
    }

    #[test]
    fn dxa3_rejects_zero_gtd_expiry_and_zero_cancel_targets() {
        let m0 = B256::repeat_byte(0x11);

        // Zero GTD expiry on Place (encode & decode).
        assert!(
            encode_dxa3_wire(
                &[WireAction::Place {
                    market: m0,
                    side: Side::Buy,
                    price: 100,
                    quantity: 1,
                    take: false,
                    post_only: true,
                    tif: TIF_GTD,
                    expiry: Some(0),
                    max_fills: 0,
                    pricing_v1: false,
                    client_id: None,
                    compact_client_id: 0,
                }],
                DXA3_ATOMICITY_CONTINUE_ON_REJECT,
                DXA3_FLAG_COMPACT_BATCH_LOG,
            )
            .is_err()
        );
        let mut valid_gtd_place = encode_dxa3_wire(
            &[WireAction::Place {
                market: m0,
                side: Side::Buy,
                price: 100,
                quantity: 1,
                take: false,
                post_only: true,
                tif: TIF_GTD,
                expiry: Some(42),
                max_fills: 0,
                pricing_v1: false,
                client_id: None,
                compact_client_id: 0,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();
        let len = valid_gtd_place.len();
        valid_gtd_place[len - 8..].fill(0);
        assert!(decode_dxa3_wire(&valid_gtd_place).is_err());

        // Zero GTD expiry on CancelReplace (encode & decode).
        assert!(
            encode_dxa3_wire(
                &[WireAction::CancelReplace {
                    market: m0,
                    cancel_by_client: true,
                    cancel_id: 7,
                    side: Side::Sell,
                    price: 100,
                    quantity: 1,
                    post_only: true,
                    tif: TIF_GTD,
                    expiry: Some(0),
                    max_fills: 0,
                    pricing_v1: false,
                    new_client_id: 8,
                }],
                DXA3_ATOMICITY_CONTINUE_ON_REJECT,
                DXA3_FLAG_COMPACT_BATCH_LOG,
            )
            .is_err()
        );
        let mut valid_gtd_replace = encode_dxa3_wire(
            &[WireAction::CancelReplace {
                market: m0,
                cancel_by_client: true,
                cancel_id: 7,
                side: Side::Sell,
                price: 100,
                quantity: 1,
                post_only: true,
                tif: TIF_GTD,
                expiry: Some(99),
                max_fills: 0,
                pricing_v1: false,
                new_client_id: 8,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();
        let len = valid_gtd_replace.len();
        valid_gtd_replace[len - 8..].fill(0);
        assert!(decode_dxa3_wire(&valid_gtd_replace).is_err());

        // Zero cancel targets on CancelByOrderId, CancelByClientOrderId, and CancelReplace.
        assert!(
            encode_dxa3_wire(
                &[WireAction::CancelOrderId {
                    market: m0,
                    order_id: B256::ZERO,
                    compact_order_id: 0,
                }],
                DXA3_ATOMICITY_CONTINUE_ON_REJECT,
                DXA3_FLAG_COMPACT_BATCH_LOG,
            )
            .is_err()
        );
        assert!(
            encode_dxa3_wire(
                &[WireAction::CancelClientOrderId {
                    market: m0,
                    client_id: B256::ZERO,
                    compact_client_id: 0,
                }],
                DXA3_ATOMICITY_CONTINUE_ON_REJECT,
                DXA3_FLAG_COMPACT_BATCH_LOG,
            )
            .is_err()
        );
        assert!(
            encode_dxa3_wire(
                &[WireAction::CancelReplace {
                    market: m0,
                    cancel_by_client: false,
                    cancel_id: 0,
                    side: Side::Buy,
                    price: 100,
                    quantity: 1,
                    post_only: true,
                    tif: TIF_GTC,
                    expiry: None,
                    max_fills: 0,
                    pricing_v1: false,
                    new_client_id: 8,
                }],
                DXA3_ATOMICITY_CONTINUE_ON_REJECT,
                DXA3_FLAG_COMPACT_BATCH_LOG,
            )
            .is_err()
        );

        let rec = DXA3_HEADER_LEN + 32;
        let mut zero_cancel_order = encode_dxa3_wire(
            &[WireAction::CancelOrderId {
                market: m0,
                order_id: B256::with_last_byte(1),
                compact_order_id: 1,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();
        zero_cancel_order[rec + 2..rec + 10].fill(0);
        assert!(decode_dxa3_wire(&zero_cancel_order).is_err());

        let mut zero_cancel_client = encode_dxa3_wire(
            &[WireAction::CancelClientOrderId {
                market: m0,
                client_id: B256::with_last_byte(1),
                compact_client_id: 1,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();
        zero_cancel_client[rec + 2..rec + 10].fill(0);
        assert!(decode_dxa3_wire(&zero_cancel_client).is_err());

        let mut zero_replace_cancel = encode_dxa3_wire(
            &[WireAction::CancelReplace {
                market: m0,
                cancel_by_client: false,
                cancel_id: 7,
                side: Side::Buy,
                price: 100,
                quantity: 1,
                post_only: true,
                tif: TIF_GTC,
                expiry: None,
                max_fills: 0,
                pricing_v1: false,
                new_client_id: 8,
            }],
            DXA3_ATOMICITY_CONTINUE_ON_REJECT,
            DXA3_FLAG_COMPACT_BATCH_LOG,
        )
        .unwrap();
        zero_replace_cancel[rec + 4..rec + 12].fill(0);
        assert!(decode_dxa3_wire(&zero_replace_cancel).is_err());
    }
}
