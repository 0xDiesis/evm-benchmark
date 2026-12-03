//! Matched direct and V2 spot-book workloads. Every group has one principal.
use super::evm_mix::EvmTxDescriptor;
use super::judged_mix::{
    ACTIVE_LEVELS, Actors, Cdf, Kind, MAKER_LOTS, MARKETS, MID, Rng, SEED, SeededOrder, Skeleton,
    Slot, TAKER_LOTS,
};
use super::spot_book::{self, Side};
use crate::types::TransactionType;
use alloy_primitives::{Address, B256, Bytes, U256};
use anyhow::{Result, ensure};

pub const SENDERS: usize = 400;
pub const MAKERS: usize = 320;
pub const DEFAULT_BATCH_SIZE: u16 = 8;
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
    Ok(Actors {
        general: vec![],
        makers: addresses[..MAKERS].to_vec(),
        takers: addresses[MAKERS..].to_vec(),
        recipients: vec![],
        spenders: vec![],
    })
}

pub fn plan(count: usize, size: usize) -> Result<Skeleton> {
    let cycle = size * GROUPS.len();
    // Refuse oversized plans before allocating a slot for each offered action.
    ensure!(
        count / cycle * size <= MARKETS.len() * super::judged_mix::MAX_ACTIVE_ORDERS_PER_MARKET,
        "order book cancel reserve exceeds the combined market caps; shorten the run or lower the rate"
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
                let order = reserve[slot.market][cancels[slot.market]];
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
                }
            };
            let market = markets[slot.market];
            if batched {
                actions.push((market, action));
            } else {
                let (input, gas_limit) = action.direct(market);
                descriptors.push(descriptor(sender, input, gas_limit, slot.kind.method()));
            }
        }
        if batched {
            let (input, gas_limit) = encode_batch(&actions);
            descriptors.push(descriptor(
                sender,
                input,
                gas_limit,
                TransactionType::SpotBatch,
            ));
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
    Place { side: Side, price: u64, take: bool },
    Cancel(B256),
}

impl Action {
    fn direct(self, market: B256) -> (Bytes, u64) {
        match self {
            Self::Place {
                side,
                price,
                take: false,
            } => (
                spot_book::limit_order(market, side, price, MAKER_LOTS),
                spot_book::GAS_SPOT_PLACE,
            ),
            Self::Place {
                side,
                price,
                take: true,
            } => (
                spot_book::limit_order(market, side, price, TAKER_LOTS),
                spot_book::GAS_SPOT_TAKE,
            ),
            Self::Cancel(id) => (spot_book::cancel_order(id), spot_book::GAS_SPOT_CANCEL),
        }
    }
}

fn encode_batch(actions: &[(B256, Action)]) -> (Bytes, u64) {
    let mut wire = b"DXA2\x02\x01\0\0".to_vec(); // V2, ContinueOnReject
    wire.extend_from_slice(
        &u16::try_from(actions.len())
            .expect("validated batch size")
            .to_be_bytes(),
    );
    wire.extend_from_slice(&[0; 2]);
    let mut precharge = 10_000;
    for (index, &(market, action)) in actions.iter().enumerate() {
        let (tag, len) = match action {
            Action::Place { .. } => (1, 152u16),
            Action::Cancel(_) => (2, 84u16),
        };
        wire.extend_from_slice(&[tag, 0]);
        wire.extend_from_slice(&len.to_be_bytes());
        wire.extend_from_slice(&(index as u128 + 1).to_be_bytes());
        wire.extend_from_slice(market.as_slice());
        match action {
            Action::Place { side, price, take } => {
                wire.extend_from_slice(&[side as u8, 0, 0, 0, 0, 0, 0, 0]); // limit, GTC, legacy pricing, cross
                let lots = if take { TAKER_LOTS } else { MAKER_LOTS };
                let fills = lots as u16;
                wire.extend_from_slice(&price.to_be_bytes());
                wire.extend_from_slice(&lots.to_be_bytes());
                wire.extend_from_slice(&[0; 8]); // no expiry
                wire.extend_from_slice(&fills.to_be_bytes());
                wire.extend_from_slice(&fills.to_be_bytes()); // max price levels
                wire.extend_from_slice(&[0; 64]); // absent optional fields
            }
            Action::Cancel(id) => wire.extend_from_slice(id.as_slice()),
        }
        precharge += action_precharge(action);
    }
    let mut input = spot_book::selector("submitExchangeActionsV2(bytes)").to_vec();
    input.extend_from_slice(&U256::from(32).to_be_bytes::<32>());
    input.extend_from_slice(&U256::from(wire.len()).to_be_bytes::<32>());
    input.extend_from_slice(&wire);
    input.resize(68 + wire.len().next_multiple_of(32), 0);
    let gas_limit = spot_book::intrinsic_gas(&input) + precharge;
    (Bytes::from(input), gas_limit)
}

fn action_precharge(action: Action) -> u64 {
    // Node exchange-wire actions_v2/admission.rs and precompile exchange/gas.rs.
    const L3_BYTES: u64 = 288;
    const OUTCOME_BYTES: u64 = 256;
    const FILL_BYTES: u64 = 288;
    const FEE_BYTES: u64 = 224;
    let (radix, storage, log_bytes) = match action {
        Action::Place { take, .. } => {
            let fills = if take { TAKER_LOTS } else { MAKER_LOTS };
            (
                (2 * fills + 3) * 64,
                (fills + 2) * 71 + fills * 40 + (fills + 1) * 6,
                (2 * fills + 1) * L3_BYTES + 256 + fills * (512 + 2 * FEE_BYTES + FILL_BYTES),
            )
        }
        Action::Cancel(_) => (64, 71 + 40 + 6, L3_BYTES + 256),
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
                },
            ),
            (market, Action::Cancel(B256::repeat_byte(0x22))),
            (
                market,
                Action::Place {
                    side: Side::Sell,
                    price: 990,
                    take: true,
                },
            ),
        ];
        for (actions, wire, precharge) in [
            (&actions[..1], SINGLE_WIRE, 84248),
            (&actions[..], MIXED_WIRE, 220144),
        ] {
            let expected = alloy_primitives::hex::decode(wire).unwrap();
            let (input, gas) = encode_batch(actions);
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
            assert_eq!(gas, precharge + intrinsic);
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
    }
}
