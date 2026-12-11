//! Matched direct and V2 spot-book workloads. Every group has one principal.
use super::evm_mix::EvmTxDescriptor;
use super::judged_mix::{
    ACTIVE_DEPTH_PER_SIDE, ACTIVE_LEVELS, Actors, Cdf, Kind, MAKER_LOTS, MARKETS,
    MAX_ACTIVE_ORDERS_PER_MARKET, MID, RESERVE_LEVELS, RESERVE_OFFSET, Rng, SEED, SeededOrder,
    Skeleton, Slot, TAKER_LOTS,
};
use super::spot_book::{self, Side};
use crate::types::TransactionType;
use alloy_primitives::{Address, B256, Bytes, U256};
use anyhow::{Result, ensure};
use std::collections::HashMap;

pub const SENDERS: usize = 400;
pub const MAKERS: usize = 320;
// Four two-fill takers need 1,792 out of 2,048 signed radix writes.
pub const DEFAULT_BATCH_SIZE: u16 = 4;
const GROUPS: [Kind; 5] = [
    Kind::SpotPlace,
    Kind::SpotPlace,
    Kind::SpotPlace,
    Kind::SpotCancel,
    Kind::SpotTake,
];

pub fn actors(addresses: &[Address]) -> Result<Actors> {
    ensure!(
        addresses.len() == SENDERS,
        "order book mixes require {SENDERS} senders"
    );
    ensure!(
        addresses
            .iter()
            .collect::<std::collections::HashSet<_>>()
            .len()
            == SENDERS,
        "order book mixes require distinct senders"
    );
    Ok(Actors {
        general: vec![],
        makers: addresses[..MAKERS].to_vec(),
        takers: addresses[MAKERS..].to_vec(),
        recipients: vec![],
        spenders: vec![],
    })
}

/// A placement and its cancel occupy consecutive sender nonces. The client ID
/// identifies the exact order, even if other accounts execute out of plan order.
/// Takers can never reach the deep price, and a failed placement cannot redirect
/// the cancel to another cycle or to a prior run on the same chain.
#[derive(Clone)]
pub(crate) struct RollingBook {
    actors: Actors,
    initial_nonces: HashMap<Address, u64>,
    market_ids: [B256; MARKETS.len()],
    markets: Cdf,
    rng: Rng,
    size: usize,
    cycle: u64,
}

impl RollingBook {
    pub(crate) fn validate_size(size: usize) -> Result<()> {
        // Even before the previous cycle's takers execute, each sender can
        // have at most one uncanceled deep group in a successful nonce chain.
        ensure!(
            size > 0
                && size
                    <= (MAX_ACTIVE_ORDERS_PER_MARKET - 2 * ACTIVE_DEPTH_PER_SIDE) / (MAKERS + 2),
            "orderbook-batch size exceeds the per-market reserve bound"
        );
        Ok(())
    }

    pub(crate) fn new(
        actors: Actors,
        initial_nonces: HashMap<Address, u64>,
        size: usize,
    ) -> Result<Self> {
        Self::validate_size(size)?;
        ensure!(
            actors.makers.len() == MAKERS
                && actors.takers.len() == SENDERS - MAKERS
                && actors
                    .makers
                    .iter()
                    .chain(&actors.takers)
                    .all(|a| initial_nonces.contains_key(a)),
            "missing order book sender or nonce"
        );
        Ok(Self {
            actors,
            initial_nonces,
            size,
            cycle: 0,
            rng: Rng::new(SEED),
            market_ids: MARKETS.map(|(base, quote, _)| spot_book::market_id(base, quote)),
            markets: Cdf::weights(MARKETS.iter().map(|m| f64::from(m.2))),
        })
    }

    /// One cycle adds two active lots per lane and takes two. The third
    /// placement is deep and is canceled once. No pre-seeded IDs are consumed.
    pub(crate) fn next_cycle(&mut self, probe: bool) -> [EvmTxDescriptor; 5] {
        let group = self.cycle as usize;
        let maker = |index: usize| self.actors.makers[(group * 3 + index) % MAKERS];
        let owner = maker(2);
        let taker = self.actors.takers[group % self.actors.takers.len()];
        let mut groups: [Vec<_>; 5] = std::array::from_fn(|_| Vec::with_capacity(self.size));
        for lane in 0..self.size {
            let market = self.market_ids[if probe {
                lane % MARKETS.len()
            } else {
                self.markets.sample(&mut self.rng)
            }];
            // Cover every market in the probe without exhausting either side
            // of the initial ladder when the requested batch is wide.
            let buy = if probe {
                (lane / MARKETS.len()).is_multiple_of(2)
            } else {
                self.rng.below(2) == 0
            };
            let (side, opposite) = if buy {
                (Side::Buy, Side::Sell)
            } else {
                (Side::Sell, Side::Buy)
            };
            let price = |level| {
                if side == Side::Buy {
                    MID - level
                } else {
                    MID + level
                }
            };
            let mut raw = [0u8; 32];
            raw[..8].copy_from_slice(b"DXABENCH");
            raw[8..16].copy_from_slice(&self.initial_nonces[&owner].to_be_bytes());
            raw[16..24].copy_from_slice(&self.cycle.to_be_bytes());
            raw[24..].copy_from_slice(&(lane as u64).to_be_bytes());
            let client_id = B256::from(raw);
            for actions in &mut groups[..2] {
                actions.push((
                    market,
                    Action::Place {
                        side,
                        take: false,
                        price: price(1 + self.rng.below(ACTIVE_LEVELS)),
                        client_id: None,
                    },
                ));
            }
            groups[2].push((
                market,
                Action::Place {
                    side,
                    take: false,
                    price: price(RESERVE_OFFSET + self.rng.below(RESERVE_LEVELS)),
                    client_id: Some(client_id),
                },
            ));
            groups[3].push((market, Action::CancelClient(client_id)));
            groups[4].push((
                market,
                Action::Place {
                    side: opposite,
                    take: true,
                    price: price(ACTIVE_LEVELS),
                    client_id: None,
                },
            ));
        }
        let senders = [maker(0), maker(1), owner, owner, taker];
        self.cycle += 1;
        std::array::from_fn(|i| {
            let (input, gas_limit) = encode_batch(&groups[i], true);
            let method = if i == 4 {
                TransactionType::SpotBatchTake
            } else {
                TransactionType::SpotBatch
            };
            descriptor(senders[i], input, gas_limit, method)
        })
    }
}

pub fn plan(count: usize, size: usize) -> Result<Skeleton> {
    ensure!(
        (1..=usize::from(u16::MAX)).contains(&size),
        "invalid group size"
    );
    let cycle = size * GROUPS.len();
    // Refuse oversized plans before allocating a slot for each offered action.
    ensure!(
        count / cycle * size <= MARKETS.len() * super::judged_mix::MAX_ACTIVE_ORDERS_PER_MARKET,
        "seeded order book exceeds the combined market caps; use orderbook-batch for sustained V2 load"
    );
    let mut rng = Rng::new(SEED);
    let markets = Cdf::weights(MARKETS.iter().map(|m| f64::from(m.2)));
    let mut slots = Vec::with_capacity(count);
    while slots.len() < count {
        let lanes: Vec<_> = (0..size)
            .map(|_| {
                let market = markets.sample(&mut rng);
                let side = if rng.below(2) == 0 {
                    Side::Buy
                } else {
                    Side::Sell
                };
                (market, side)
            })
            .collect();
        for kind in GROUPS {
            for &(market, maker_side) in &lanes {
                if slots.len() == count {
                    break;
                }
                let side = match (kind, maker_side) {
                    (Kind::SpotTake, Side::Buy) => Side::Sell,
                    (Kind::SpotTake, Side::Sell) => Side::Buy,
                    _ => maker_side,
                };
                slots.push(Slot { kind, market, side });
            }
        }
    }
    let skeleton = Skeleton { slots };
    skeleton.check_capacity()?;
    Ok(skeleton)
}

fn principal(group: usize, actors: &Actors) -> Address {
    let cycle = group / GROUPS.len();
    let role = group % GROUPS.len();
    if GROUPS[role] == Kind::SpotTake {
        actors.takers[cycle % actors.takers.len()]
    } else {
        actors.makers[(cycle * (GROUPS.len() - 1) + role) % actors.makers.len()]
    }
}

pub fn cancel_owners(
    plan: &Skeleton,
    size: usize,
    actors: &Actors,
) -> [Vec<Address>; MARKETS.len()] {
    let mut owners = std::array::from_fn(|_| Vec::new());
    for (group, slots) in plan.slots.chunks(size).enumerate() {
        for slot in slots.iter().filter(|slot| slot.kind == Kind::SpotCancel) {
            owners[slot.market].push(principal(group, actors));
        }
    }
    owners
}

pub fn bind(
    plan: &Skeleton,
    actors: &Actors,
    reserve: &[Vec<SeededOrder>],
    size: usize,
    batched: bool,
) -> Result<Vec<EvmTxDescriptor>> {
    let markets = MARKETS.map(|(base, quote, _)| spot_book::market_id(base, quote));
    let mut cancels = [0; MARKETS.len()];
    let mut rng = Rng::new(SEED ^ 0x6269_6e64);
    let mut descriptors = Vec::with_capacity(if batched {
        plan.slots.len() / size
    } else {
        plan.slots.len()
    });
    for (group, slots) in plan.slots.chunks(size).enumerate() {
        let sender = principal(group, actors);
        let mut actions = Vec::with_capacity(slots.len());
        for slot in slots {
            let action = if slot.kind == Kind::SpotCancel {
                let order = reserve
                    .get(slot.market)
                    .and_then(|market| market.get(cancels[slot.market]))
                    .ok_or_else(|| {
                        anyhow::anyhow!("missing seeded order for market {}", slot.market)
                    })?;
                cancels[slot.market] += 1;
                ensure!(
                    order.owner == sender,
                    "cancel reserve owner differs from batch principal"
                );
                Action::Cancel(order.id)
            } else {
                let take = slot.kind == Kind::SpotTake;
                let level = if take {
                    ACTIVE_LEVELS
                } else {
                    1 + rng.below(ACTIVE_LEVELS)
                };
                let price = match (take, slot.side) {
                    (true, Side::Buy) | (false, Side::Sell) => MID + level,
                    _ => MID - level,
                };
                Action::Place {
                    side: slot.side,
                    price,
                    take,
                    client_id: None,
                }
            };
            let market = markets[slot.market];
            if batched {
                actions.push((market, action));
            } else {
                let (input, gas_limit) = action.direct(market)?;
                descriptors.push(descriptor(sender, input, gas_limit, slot.kind.method()));
            }
        }
        if batched {
            let (input, gas_limit) = encode_batch(&actions, false);
            let method = if slots[0].kind == Kind::SpotTake {
                TransactionType::SpotBatchTake
            } else {
                TransactionType::SpotBatch
            };
            descriptors.push(descriptor(sender, input, gas_limit, method));
        }
    }
    Ok(descriptors)
}

fn descriptor(
    sender: Address,
    input: Bytes,
    gas_limit: u64,
    method: TransactionType,
) -> EvmTxDescriptor {
    EvmTxDescriptor {
        sender,
        to: spot_book::SPOT_BOOK,
        input,
        gas_limit,
        value: U256::ZERO,
        method,
    }
}

#[derive(Clone, Copy)]
enum Action {
    Place {
        side: Side,
        price: u64,
        take: bool,
        client_id: Option<B256>,
    },
    Cancel(B256),
    CancelClient(B256),
}

impl Action {
    fn direct(self, market: B256) -> Result<(Bytes, u64)> {
        Ok(match self {
            Self::Place {
                side,
                price,
                take: false,
                client_id: None,
            } => (
                spot_book::limit_order(market, side, price, MAKER_LOTS),
                spot_book::GAS_SPOT_PLACE,
            ),
            Self::Place {
                side,
                price,
                take: true,
                client_id: None,
            } => (
                spot_book::limit_order(market, side, price, TAKER_LOTS),
                spot_book::GAS_SPOT_TAKE,
            ),
            Self::Cancel(id) => (spot_book::cancel_order(id), spot_book::GAS_SPOT_CANCEL),
            _ => anyhow::bail!("client order ids require V2"),
        })
    }
}

fn encode_batch(actions: &[(B256, Action)], rolling: bool) -> (Bytes, u64) {
    let mut wire = Vec::with_capacity(12 + 152 * actions.len());
    wire.extend_from_slice(b"DXA2\x02\x01\0\0"); // V2, ContinueOnReject
    wire.extend_from_slice(
        &u16::try_from(actions.len())
            .expect("validated batch size")
            .to_be_bytes(),
    );
    wire.extend_from_slice(&[0; 2]);
    let mut precharge = 10_000;
    let mut matcher_bound = 0;
    for (index, &(market, action)) in actions.iter().enumerate() {
        let (tag, len) = match action {
            Action::Place { .. } => (1, 152u16),
            Action::Cancel(_) => (2, 84u16),
            Action::CancelClient(_) => (3, 84u16),
        };
        wire.extend_from_slice(&[tag, 0]);
        wire.extend_from_slice(&len.to_be_bytes());
        wire.extend_from_slice(&(index as u128 + 1).to_be_bytes());
        wire.extend_from_slice(market.as_slice());
        match action {
            Action::Place {
                side,
                price,
                take,
                client_id,
            } => {
                // Post-only makers and fill-or-kill takers keep rolling groups
                // from changing roles when validator ordering differs.
                let post_only = rolling && !take;
                let tif = if rolling && take { 3 } else { 0 };
                wire.extend_from_slice(&[
                    side as u8,
                    0,
                    tif,
                    u8::from(post_only),
                    u8::from(client_id.is_some()),
                    0,
                    0,
                    0,
                ]);
                let lots = if take { TAKER_LOTS } else { MAKER_LOTS };
                let fills = if post_only { 0 } else { lots as u16 };
                // The inner matcher independently checks order_precharge(0,
                // max_fills) against the same input gas. A singleton GTC or
                // FOK can require more gas available than batch admission.
                matcher_bound = matcher_bound.max(spot_book::match_precharge(u64::from(fills)));
                wire.extend_from_slice(&price.to_be_bytes());
                wire.extend_from_slice(&lots.to_be_bytes());
                wire.extend_from_slice(&[0; 8]); // no expiry
                wire.extend_from_slice(&fills.to_be_bytes());
                wire.extend_from_slice(&fills.to_be_bytes()); // max price levels
                wire.extend_from_slice(client_id.unwrap_or_default().as_slice());
                wire.extend_from_slice(&[0; 32]); // no margin contribution
            }
            Action::Cancel(id) | Action::CancelClient(id) => wire.extend_from_slice(id.as_slice()),
        }
        precharge += action_precharge(action, rolling);
    }
    let mut input = Vec::with_capacity(68 + wire.len().next_multiple_of(32));
    input.extend_from_slice(&spot_book::selector("submitExchangeActionsV2(bytes)"));
    input.extend_from_slice(&U256::from(32).to_be_bytes::<32>());
    input.extend_from_slice(&U256::from(wire.len()).to_be_bytes::<32>());
    input.extend_from_slice(&wire);
    input.resize(68 + wire.len().next_multiple_of(32), 0);
    let gas_limit = spot_book::intrinsic_gas(&input) + precharge.max(matcher_bound);
    (Bytes::from(input), gas_limit)
}

fn action_precharge(action: Action, rolling: bool) -> u64 {
    // Node exchange-wire actions_v2/admission.rs and precompile exchange/gas.rs.
    const L3_BYTES: u64 = 288;
    const OUTCOME_BYTES: u64 = 256;
    const FILL_BYTES: u64 = 288;
    const FEE_BYTES: u64 = 224;
    let (radix, storage, log_bytes) = match action {
        Action::Place { take, .. } => {
            let fills = if take {
                TAKER_LOTS
            } else if rolling {
                0
            } else {
                MAKER_LOTS
            };
            (
                (2 * fills + 3) * 64,
                (fills + 2) * 71 + fills * 40 + (fills + 1) * 6,
                (2 * fills + 1) * L3_BYTES + 256 + fills * (512 + 2 * FEE_BYTES + FILL_BYTES),
            )
        }
        Action::Cancel(_) | Action::CancelClient(_) => (64, 71 + 40 + 6, L3_BYTES + 256),
    };
    radix * 50 + storage * 200 + (log_bytes + OUTCOME_BYTES) * 2
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generators::judged_mix::derived_address;

    const SINGLE_WIRE: &str = concat!(
        "445841320201000000010000010000980000000000000000000000000000000111111111111111111111111111111111",
        "11111111111111111111111111111111000000000000000000000000000003e700000000000000010000000000000000",
        "000100010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        "0000000000000000000000000000000000000000",
    );
    const MIXED_WIRE: &str = concat!(
        "445841320201000000030000010000980000000000000000000000000000000111111111111111111111111111111111",
        "11111111111111111111111111111111000000000000000000000000000003e700000000000000010000000000000000",
        "000100010000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        "000000000000000000000000000000000000000002000054000000000000000000000000000000021111111111111111",
        "111111111111111111111111111111111111111111111111222222222222222222222222222222222222222222222222",
        "222222222222222201000098000000000000000000000000000000031111111111111111111111111111111111111111",
        "111111111111111111111111010000000000000000000000000003de0000000000000002000000000000000000020002",
        "000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000000",
        "00000000000000000000000000000000",
    );

    #[test]
    fn encoding_and_gas_match_node_vectors() {
        let market = B256::repeat_byte(0x11);
        let actions = [
            (
                market,
                Action::Place {
                    side: Side::Buy,
                    price: 999,
                    take: false,
                    client_id: None,
                },
            ),
            (market, Action::Cancel(B256::repeat_byte(0x22))),
            (
                market,
                Action::Place {
                    side: Side::Sell,
                    price: 990,
                    take: true,
                    client_id: None,
                },
            ),
        ];
        for (actions, wire, precharge) in [
            (&actions[..1], SINGLE_WIRE, 84248),
            (&actions[..], MIXED_WIRE, 220144),
        ] {
            let expected = alloy_primitives::hex::decode(wire).unwrap();
            let (input, gas) = encode_batch(actions, false);
            assert_eq!(input.len(), 68 + expected.len().next_multiple_of(32));
            assert_eq!(
                &input[..4],
                &spot_book::selector("submitExchangeActionsV2(bytes)")
            );
            assert_eq!(U256::from_be_slice(&input[4..36]), U256::from(32));
            assert_eq!(
                U256::from_be_slice(&input[36..68]),
                U256::from(expected.len())
            );
            assert_eq!(&input[68..68 + expected.len()], &expected);
            assert!(input[68 + expected.len()..].iter().all(|&byte| byte == 0));
            let intrinsic = 21_000
                + input
                    .iter()
                    .map(|&b| if b == 0 { 4 } else { 16 })
                    .sum::<u64>();
            assert_eq!(
                10_000
                    + actions
                        .iter()
                        .map(|(_, a)| action_precharge(*a, false))
                        .sum::<u64>(),
                precharge
            );
            assert_eq!(gas, precharge.max(85_824) + intrinsic);
        }
    }

    #[test]
    fn paired_plans_keep_the_same_actions_owners_and_prices() {
        let size = usize::from(DEFAULT_BATCH_SIZE);
        let addresses: Vec<_> = (0..SENDERS)
            .map(|i| derived_address("orderbook-test", i))
            .collect();
        let actors = actors(&addresses).unwrap();
        let plan = plan(250 * size, size).unwrap();
        assert!(bind(&plan, &actors, &[], size, false).is_err());
        for cycle in plan.slots.chunks_exact(size * 5) {
            assert_eq!(
                cycle.iter().filter(|s| s.kind == Kind::SpotPlace).count(),
                size * 3
            );
            assert_eq!(
                cycle.iter().filter(|s| s.kind == Kind::SpotCancel).count(),
                size
            );
            assert_eq!(
                cycle.iter().filter(|s| s.kind == Kind::SpotTake).count(),
                size
            );
        }
        let reserve = cancel_owners(&plan, size, &actors)
            .into_iter()
            .map(|owners| {
                owners
                    .into_iter()
                    .enumerate()
                    .map(|(i, owner)| SeededOrder {
                        owner,
                        id: B256::from(U256::from(i + 1).to_be_bytes::<32>()),
                    })
                    .collect()
            })
            .collect::<Vec<_>>();
        let direct = bind(&plan, &actors, &reserve, size, false).unwrap();
        let batch = bind(&plan, &actors, &reserve, size, true).unwrap();
        assert_eq!(batch.len() * size, direct.len());
        for (tx, direct) in batch.iter().zip(direct.chunks_exact(size)) {
            assert_eq!(
                tx.method == TransactionType::SpotBatchTake,
                direct[0].method == TransactionType::SpotTake
            );
            let mut offset = 80; // ABI header plus DXA2 header
            assert_eq!(
                u16::from_be_bytes(tx.input[76..78].try_into().unwrap()) as usize,
                size
            );
            for d in direct {
                assert_eq!(tx.sender, d.sender);
                assert_eq!(tx.to, d.to);
                let len = u16::from_be_bytes(tx.input[offset + 2..offset + 4].try_into().unwrap());
                let wire = &tx.input[offset..offset + usize::from(len)];
                match d.method {
                    TransactionType::SpotCancel => {
                        assert!(actors.makers.contains(&d.sender));
                        assert_eq!(d.gas_limit, spot_book::GAS_SPOT_CANCEL);
                        assert_eq!(&wire[52..84], &d.input[4..36]);
                    }
                    method => {
                        let take = method == TransactionType::SpotTake;
                        assert_eq!(actors.takers.contains(&d.sender), take);
                        assert_eq!(
                            d.gas_limit,
                            if take {
                                spot_book::GAS_SPOT_TAKE
                            } else {
                                spot_book::GAS_SPOT_PLACE
                            }
                        );
                        assert_eq!(&wire[20..52], &d.input[4..36]);
                        assert_eq!(wire[52], d.input[67]);
                        assert_eq!(&wire[60..68], &d.input[92..100]);
                        assert_eq!(&wire[68..76], &d.input[124..132]);
                    }
                }
                offset += usize::from(len);
            }
        }
    }

    #[test]
    fn capacity_refuses_oversized_reserves() {
        let size = usize::from(DEFAULT_BATCH_SIZE);
        let plan_at_highest_documented_load = plan(275_000, size).unwrap();
        assert!(
            plan_at_highest_documented_load
                .min_active_depth()
                .iter()
                .flatten()
                .all(|&depth| depth >= 2)
        );
        assert!(plan(1_000_000, size).is_err());
        assert!(plan(1, 0).is_err());
        assert!(RollingBook::validate_size(0).is_err());
        assert!(RollingBook::validate_size(usize::from(u16::MAX)).is_err());
    }

    fn rolling(size: usize, nonce: u64) -> RollingBook {
        let addresses: Vec<_> = (0..SENDERS)
            .map(|i| derived_address("orderbook-test", i))
            .collect();
        let actors = actors(&addresses).unwrap();
        let nonces = addresses.into_iter().map(|a| (a, nonce)).collect();
        RollingBook::new(actors, nonces, size).unwrap()
    }

    #[test]
    fn singleton_v2_orders_cover_both_admission_and_inner_matcher() {
        let [place, _, deep, _, take] = rolling(1, 7).next_cycle(false);
        let available = |tx: &EvmTxDescriptor| tx.gas_limit - spot_book::intrinsic_gas(&tx.input);
        assert_eq!(available(&place), 50_800);
        assert_eq!(available(&deep), 50_800);
        assert_eq!(available(&take), 121_272);
    }

    #[test]
    fn default_taker_batch_fits_the_development_profile() {
        let size = usize::from(DEFAULT_BATCH_SIZE);
        let take = rolling(size, 7).next_cycle(true)[4].clone();
        let payload_bytes = 12 + 152 * size;
        assert_eq!(
            U256::from_be_slice(&take.input[36..68]),
            U256::from(payload_bytes)
        );
        assert!(payload_bytes <= 16_384);
        let (radix, storage, logs) = (448 * size, 382 * size, 4_448 * size);
        assert!(radix <= 2_048 && storage <= 4_096 && logs <= 32_768);
        assert_eq!(
            take.gas_limit - spot_book::intrinsic_gas(&take.input),
            10_000 + (radix * 50 + storage * 200 + logs * 2) as u64
        );
    }

    #[test]
    fn rolling_cancels_stay_with_their_maker_beyond_the_seeded_book_cap() {
        let size = 8;
        let mut plan = rolling(size, 7);
        let mut owners = std::collections::HashSet::new();
        let mut placed = [0usize; MARKETS.len()];
        // More than 100k cancels, enough to exhaust all three seeded books.
        for cycle in 0..12_800u64 {
            let [a, b, deep, cancel, take] = plan.next_cycle(false);
            assert_eq!(deep.sender, cancel.sender);
            assert_ne!(deep.sender, take.sender);
            assert_ne!(a.sender, b.sender);
            assert_eq!(take.method, TransactionType::SpotBatchTake);
            owners.insert(cancel.sender);
            let orders = |tx: &EvmTxDescriptor, n: usize| -> [u8; 152] {
                tx.input[80 + n * 152..80 + (n + 1) * 152]
                    .try_into()
                    .unwrap()
            };
            for lane in 0..size {
                let d = orders(&deep, lane);
                let c = &cancel.input[80 + 84 * lane..80 + 84 * (lane + 1)];
                let t = orders(&take, lane);
                let market = plan
                    .market_ids
                    .iter()
                    .position(|m| m.as_slice() == &d[20..52])
                    .unwrap();
                placed[market] += 1;
                assert_eq!(d[0], 1);
                assert_eq!(&d[54..57], &[0, 1, 1]); // post-only with client ID
                assert_eq!(&d[84..88], &[0; 4]); // no fills or price levels
                assert_eq!(c[0], 3); // cancel by client ID
                assert_eq!(&c[20..52], &d[20..52]);
                assert_eq!(&c[52..84], &d[88..120]);
                assert_eq!(&d[96..104], &7u64.to_be_bytes());
                assert_eq!(&d[104..112], &cycle.to_be_bytes());
                assert_eq!(&d[112..120], &(lane as u64).to_be_bytes());
                let level =
                    |p: &[u8]| u64::from_be_bytes(p[60..68].try_into().unwrap()).abs_diff(MID);
                assert!(level(&d) >= RESERVE_OFFSET);
                for maker in [orders(&a, lane), orders(&b, lane)] {
                    assert_eq!(&maker[20..53], &d[20..53]);
                    assert_eq!(&maker[54..57], &[0, 1, 0]);
                    assert!((1..=ACTIVE_LEVELS).contains(&level(&maker)));
                }
                assert_eq!(&d[20..52], &t[20..52]);
                assert_ne!(d[52], t[52]);
                assert_eq!(&t[54..57], &[3, 0, 0]); // fill-or-kill
                assert_eq!(level(&t), ACTIVE_LEVELS);
                assert_eq!(&t[84..88], &[0, 2, 0, 2]);
            }
        }
        assert_eq!(owners.len(), MAKERS);
        assert!(placed.into_iter().max().unwrap() > MAX_ACTIVE_ORDERS_PER_MARKET);
    }

    #[test]
    fn failed_placement_never_cancels_an_older_target() {
        let mut schedule = rolling(1, 21);
        let prior = schedule.next_cycle(false)[2].clone();
        // Skip all cancellation effects. Simulate the next placement by the
        // same principal failing, leaving the first order on the book.
        for _ in 1..MAKERS {
            schedule.next_cycle(false);
        }
        let next = schedule.next_cycle(false);
        assert_eq!(next[3].sender, prior.sender);
        assert_eq!(&next[3].input[132..164], &next[2].input[168..200]);
        assert_ne!(&next[3].input[132..164], &prior.input[168..200]);
        let fresh = rolling(1, 22).next_cycle(false);
        assert_ne!(&fresh[3].input[132..164], &prior.input[168..200]);
    }
}
