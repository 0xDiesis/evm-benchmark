//! Setup and pre-signing for the judged mix (sustained mode).
//!
//! Before the measured load starts this funds the order-book traders, creates
//! the pinned spot markets (idempotently), gives general senders ERC-20
//! balances, seeds every book (an active ladder per side and the deep orders
//! the plan's cancels target) and records the seeded orders' ids from their
//! receipts. Setup transactions are sent in waves that respect per-account pool
//! slots, and every one must succeed. The measured pool is then signed in plan
//! order with each sender's nonces in sequence.

use super::signed_pool::{SignedPool, partition_tx_count};
use crate::config::{Config, MAX_RPC_BATCH_SIZE};
use crate::generators::evm_mix::EvmTxDescriptor;
use crate::generators::judged_mix::{
    self, ACTIVE_DEPTH_PER_SIDE, ACTIVE_LEVELS, Actors, Contracts, MAKER_LOTS, MARKETS, MID,
    RESERVE_LEVELS, RESERVE_OFFSET, SeededOrder, Skeleton,
};
use crate::generators::orderbook::{self, MarketSpec, PlannedRollingCounts, RollingBookConfig};
use crate::generators::orderbook_wire::{DXA3_MAX_MARKETS, OrderBookWire};
use crate::generators::spot_book::{self, Side};
use crate::types::{Mix, SignedTxWithMetadata, TransactionType};
use alloy_consensus::{SignableTransaction, TxLegacy};
use alloy_eips::eip2718::Encodable2718;
use alloy_network::TxSignerSync;
use alloy_primitives::{Address, B256, Bytes, TxKind, U256, address};
use alloy_signer_local::PrivateKeySigner;
use anyhow::{Context, Result};
use futures::stream::{self, StreamExt};
use serde_json::{Value, json};
use std::collections::HashMap;
use std::str::FromStr;
use std::time::{Duration, Instant};

/// Development governance owner and TEST-USD / stDS holder in `diesis-dev`
/// genesis (private key 0x01, the first bench key).
pub const DEV_GOVERNANCE: Address = address!("7E5F4552091A69125d5DfCb7b8C2659029395Bdf");
/// Per-trader settlement deposits; orders lock at most a few thousand raw units.
const DEPOSIT_WDS: u64 = 1_000_000_000_000_000; // 0.001 DS
const DEPOSIT_STDS: u64 = 1_000_000_000_000_000;
const DEPOSIT_TEST_USD: u64 = 1_000_000_000; // 1,000 TEST-USD
/// ERC-20 balance minted to each general sender per token.
const ERC20_HOLDING: u128 = 1_000_000_000_000_000_000_000_000;
/// Setup gas: generous fixed limits; setup is not measured.
const SETUP_GAS: u64 = 500_000;
/// Setup transactions in flight per account (the e2e pool allows 256).
const SETUP_INFLIGHT_PER_SENDER: usize = 64;
const SETUP_RECEIPT_TIMEOUT: Duration = Duration::from_secs(180);
/// Concurrent setup reads and sends, spread over every endpoint; the node caps
/// concurrent reads per endpoint and refuses the excess with -32005.
const SETUP_READ_CONCURRENCY: usize = 16;
const SETUP_SEND_CONCURRENCY: usize = 32;

/// One transaction to sign: who sends it and what it does.
#[derive(Clone, Debug)]
pub struct Planned {
    pub desc: EvmTxDescriptor,
}

/// Build partitioned per-worker signed pools for `total` transactions.
///
/// Each returned [`SignedPool`] owns a disjoint set of senders so workers run
/// without shared pool lock contention while maintaining strict monotonic
/// per-sender nonces.
pub(super) async fn prepare_partitioned(
    config: &Config,
    client: &reqwest::Client,
    sender_keys: &[String],
    gas_price: u128,
    total: usize,
    worker_count: usize,
) -> Result<(Vec<SignedPool>, Value)> {
    let started = Instant::now();
    let signers: Vec<PrivateKeySigner> = sender_keys
        .iter()
        .map(|k| PrivateKeySigner::from_str(k).context("parse sender key"))
        .collect::<Result<_>>()?;
    let addresses: Vec<Address> = signers.iter().map(|s| s.address()).collect();
    anyhow::ensure!(
        addresses.first() == Some(&DEV_GOVERNANCE),
        "the judged mix needs the development governance key 0x01 first in BENCH_KEY (it creates markets and holds TEST-USD/stDS)"
    );
    let rolling = matches!(config.mix, Mix::OrderBookBatch(_));
    anyhow::ensure!(
        (1..=MAX_RPC_BATCH_SIZE).contains(&config.rpc_batch_size),
        "--rpc-batch-size must be between 1 and {MAX_RPC_BATCH_SIZE}, got {}",
        config.rpc_batch_size
    );
    let market_count = if rolling {
        usize::from(config.orderbook_markets)
    } else {
        MARKETS.len()
    };
    let specs = orderbook::market_specs(market_count)?;
    if rolling && config.orderbook_wire == OrderBookWire::Dxa3 {
        anyhow::ensure!(
            specs.len() <= DXA3_MAX_MARKETS,
            "--orderbook-markets ({}) exceeds DXA3 market table cap ({})",
            specs.len(),
            DXA3_MAX_MARKETS
        );
    }

    struct RollingPartitionPlan {
        partitions: usize,
        rpc_batch_group: usize,
        chunk_size: usize,
        part_makers: Vec<Vec<Address>>,
        part_takers: Vec<Vec<Address>>,
        part_specs: Vec<Vec<MarketSpec>>,
        part_delays: Vec<usize>,
    }

    let mut rolling_plan: Option<RollingPartitionPlan> = None;
    let (actors, contracts, skeleton, group_size, batched) = match config.mix {
        Mix::OrderBook(size) | Mix::OrderBookBatch(size) | Mix::OrderBookBatchSeeded(size) => {
            let batched = !matches!(config.mix, Mix::OrderBook(_));
            let size = usize::from(size);
            let count = if batched {
                total.checked_mul(size).context("action count overflow")?
            } else {
                total
            };
            let parsed_actors = if rolling {
                orderbook::actors_scaled(&addresses)?
            } else {
                orderbook::actors(&addresses)?
            };
            let skeleton = if rolling {
                // Compute and validate the exact concrete partition plan BEFORE any setup writes.
                let max_decoupled =
                    (parsed_actors.makers.len() / 4).min(parsed_actors.takers.len());
                let max_legacy = (parsed_actors.makers.len() / 3).min(parsed_actors.takers.len());
                let max_partitions = if max_decoupled >= 1 {
                    max_decoupled
                } else {
                    max_legacy
                }
                .max(1);
                let partitions = worker_count.clamp(1, max_partitions).min(total.max(1));
                let rpc_batch_group = (config.rpc_batch_size as usize).max(1);
                let min_chunk = rpc_batch_group.saturating_mul(4).clamp(16, 1_024);
                let chunk_size = (8_192 / size.max(1)).clamp(min_chunk, 1_024);

                let mut part_makers: Vec<Vec<Address>> = vec![Vec::new(); partitions];
                for (i, &maker) in parsed_actors.makers.iter().enumerate() {
                    part_makers[i % partitions].push(maker);
                }
                let mut part_takers: Vec<Vec<Address>> = vec![Vec::new(); partitions];
                for (i, &taker) in parsed_actors.takers.iter().enumerate() {
                    part_takers[i % partitions].push(taker);
                }
                let part_specs = orderbook::assign_partition_specs(&specs, partitions);
                let max_parts_per_market = orderbook::max_partitions_per_market(&part_specs);
                let part_maker_counts: Vec<usize> = part_makers.iter().map(Vec::len).collect();
                let part_delays: Vec<usize> = part_maker_counts
                    .iter()
                    .map(|&m_cnt| {
                        orderbook::recommended_cancel_delay(
                            m_cnt,
                            size,
                            specs.len(),
                            max_parts_per_market,
                            rpc_batch_group,
                        )
                    })
                    .collect();
                orderbook::RollingBook::validate_partitioned(
                    size,
                    specs.len(),
                    &part_specs,
                    &part_maker_counts,
                    &part_delays,
                    rpc_batch_group,
                )?;
                rolling_plan = Some(RollingPartitionPlan {
                    partitions,
                    rpc_batch_group,
                    chunk_size,
                    part_makers,
                    part_takers,
                    part_specs,
                    part_delays,
                });
                // Seed only the active ladder. Deep targets are created by the load.
                Skeleton { slots: vec![] }
            } else {
                orderbook::plan(count, size)?
            };
            (
                parsed_actors,
                Contracts {
                    tokens: vec![],
                    nfts: vec![],
                },
                skeleton,
                size,
                batched,
            )
        }
        _ => {
            anyhow::ensure!(
                config.evm_tokens.len() >= judged_mix::TOKEN_COUNT
                    && config.evm_nfts.len() >= judged_mix::NFT_COUNT,
                "the judged mix needs {} ERC-20 and {} NFT contracts (deploy with --fund), got {} and {}",
                judged_mix::TOKEN_COUNT,
                judged_mix::NFT_COUNT,
                config.evm_tokens.len(),
                config.evm_nfts.len()
            );
            (
                Actors::from_senders(&addresses)?,
                Contracts {
                    tokens: config.evm_tokens[..judged_mix::TOKEN_COUNT].to_vec(),
                    nfts: config.evm_nfts[..judged_mix::NFT_COUNT].to_vec(),
                },
                Skeleton::new(total, judged_mix::SEED),
                0,
                false,
            )
        }
    };
    skeleton.check_capacity()?;
    let cancels = skeleton.cancels_per_market();

    let keyring: HashMap<Address, PrivateKeySigner> = addresses
        .iter()
        .copied()
        .zip(signers.iter().cloned())
        .collect();
    let mut sender = SetupSender::new(client.clone(), config, keyring.clone(), gas_price);

    let created =
        create_markets_for_specs(&mut sender, client, config.rpc.as_str(), &specs).await?;
    sender
        .run(
            "fund traders and mint holdings",
            funding_batch(&actors, &contracts),
        )
        .await?;
    sender
        .run("trader deposits", deposit_batch(&actors))
        .await?;
    let active_depth = if rolling {
        orderbook::rolling_active_depth_per_side(group_size, specs.len())
    } else {
        ACTIVE_DEPTH_PER_SIDE
    };
    let (seeds, reserve_slots) =
        if rolling && (specs.len() != MARKETS.len() || active_depth > ACTIVE_DEPTH_PER_SIDE) {
            (
                seed_rolling_markets(&actors, &specs, active_depth, group_size),
                Vec::new(),
            )
        } else {
            let cancel_owners =
                (group_size != 0).then(|| orderbook::cancel_owners(&skeleton, group_size, &actors));
            seed_batch_with_owners(&actors, &cancels, cancel_owners.as_ref())
        };
    let receipts = sender.run("seed books", seeds).await?;
    let reserve = collect_reserve(&reserve_slots, &receipts)?;
    let nonces = sender.pending_nonces(&addresses).await?;
    if rolling {
        let probe_book = orderbook::RollingBook::new_scaled(
            actors.clone(),
            nonces.clone(),
            specs.clone(),
            RollingBookConfig {
                batch_size: group_size,
                wire: config.orderbook_wire,
                cancel_delay: 0,
                partition_id: 0,
            },
        )?;
        let probes = probe_book.probe_cycle();
        for (index, tx) in probes.iter().enumerate() {
            // eth_call is stateless. The cancel probe must reject every
            // target because the preceding place probe did not commit.
            probe_v2(config, client, tx, group_size, index == 3).await?;
        }

        let mut plan = rolling_plan.expect("rolling partition plan validated upfront");
        let partitions = plan.partitions;
        let rpc_batch_group = plan.rpc_batch_group;
        let chunk_size = plan.chunk_size;

        let mut cancel_delays = Vec::with_capacity(partitions);
        let mut planned_counts = PlannedRollingCounts::default();
        let mut pool_futures = Vec::with_capacity(partitions);
        let chain_id = config.chain_id;

        for p in 0..partitions {
            let part_total = partition_tx_count(total, partitions, p, rpc_batch_group);
            if part_total == 0 {
                continue;
            }
            let makers = std::mem::take(&mut plan.part_makers[p]);
            let takers = std::mem::take(&mut plan.part_takers[p]);
            let delay = plan.part_delays[p];

            let mut part_nonces = HashMap::with_capacity(makers.len() + takers.len());
            let mut part_keyring = HashMap::with_capacity(makers.len() + takers.len());
            for addr in makers.iter().chain(&takers) {
                part_nonces.insert(*addr, nonces[addr]);
                part_keyring.insert(*addr, keyring[addr].clone());
            }
            let part_actors = Actors {
                general: vec![],
                makers,
                takers,
                recipients: vec![],
                spenders: vec![],
            };
            let book = orderbook::RollingBook::new_scaled(
                part_actors,
                part_nonces.clone(),
                plan.part_specs[p].clone(),
                RollingBookConfig {
                    batch_size: group_size,
                    wire: config.orderbook_wire,
                    cancel_delay: delay,
                    partition_id: u16::try_from(p).context("partition id overflow")?,
                },
            )?;
            let effective_delay = book.cancel_delay();
            cancel_delays.push(effective_delay);
            planned_counts.add_assign(orderbook::planned_rolling_tx_counts(
                part_total,
                effective_delay,
            ));
            let mut stream = book.into_stream(part_total);
            pool_futures.push(SignedPool::rolling_strided(
                part_total,
                chunk_size,
                p as u32,
                partitions as u32,
                rpc_batch_group as u32,
                move |count| {
                    let chunk = stream.take_chunk(count);
                    sign_chunk(&chunk, &part_keyring, &mut part_nonces, gas_price, chain_id)
                },
            ));
        }

        let pools = futures::future::try_join_all(pool_futures).await?;
        let market_records: Vec<Value> = specs
            .iter()
            .map(|spec| {
                json!({
                    "base": format!("{:?}", spec.base),
                    "quote": format!("{:?}", spec.quote),
                    "weight": spec.weight,
                    "pricing_version": spec.pricing_version,
                    "denominator": spec.denominator,
                    "id": format!("{:?}", spec.market_id()),
                })
            })
            .collect();
        let min_delay = cancel_delays.iter().copied().min().unwrap_or(0);
        let record = json!({
            "mix": {
                "name": "orderbook-batch", "seed": format!("{:#x}", judged_mix::SEED),
                "senders": {"total": addresses.len(), "makers": actors.makers.len(), "takers": actors.takers.len()},
                "markets": market_records,
                "market_count": specs.len(),
                "wire": config.orderbook_wire.as_str(),
                "book": judged_mix::spec_summary()["book"],
                "cancel_target": "nonce-ordered client ID",
                "cancel_delay_cycles": min_delay,
                "partitions": pools.len(),
                "rpc_batch_size": config.rpc_batch_size,
                "maker_policy": "post-only", "taker_policy": "fill-or-kill",
            },
            "group_size": group_size, "actions_per_transaction": group_size, "planned_transactions": total,
            "planned_actions": total * group_size, "signing_chunk_transactions": chunk_size,
            "planned_by_action": {
                "SpotPlace": planned_counts.place_txs * group_size,
                "SpotCancel": planned_counts.cancel_txs * group_size,
                "SpotTake": planned_counts.take_txs * group_size,
            },
            "markets_created": created,
            "seeded": {
                "cancel_targets_per_market": vec![0usize; specs.len()],
                "active_per_side_per_market": active_depth,
            },
            "setup_transactions": sender.sent, "setup_seconds": started.elapsed().as_secs_f64(),
        });
        return Ok((pools, record));
    }

    let descs = if group_size == 0 {
        skeleton.bind(&actors, &contracts, &reserve, judged_mix::SEED)?
    } else {
        orderbook::bind(&skeleton, &actors, &reserve, group_size, batched)?
    };
    if batched {
        probe_v2_limits(config, client, &descs, &skeleton, group_size).await?;
    }
    let pool = sign_in_plan_order(&descs, &keyring, &nonces, gas_price, config.chain_id)?;
    let pools = partition_presigned_by_sender(pool, worker_count.max(1));

    let mut planned: HashMap<String, usize> = HashMap::new();
    for d in &descs {
        *planned.entry(format!("{:?}", d.method)).or_default() += 1;
    }
    let mut record = json!({
        "mix": judged_mix::spec_summary(),
        "planned_transactions": total,
        "planned_by_type": planned,
        "declared_gas_per_1000": judged_mix::declared_gas_per(1_000),
        "markets_created": created,
        "seeded": {
            "cancel_targets_per_market": cancels,
            "active_per_side_per_market": ACTIVE_DEPTH_PER_SIDE,
            "peak_active_orders_plan_order": skeleton.peak_active_orders(),
            "min_active_depth_plan_order": skeleton.min_active_depth(),
        },
        "setup_transactions": sender.sent,
        "setup_seconds": started.elapsed().as_secs_f64(),
    });
    if group_size != 0 {
        let mix = if batched {
            "orderbook-batch-seeded"
        } else {
            "orderbook"
        };
        let mut spec = judged_mix::spec_summary();
        spec["name"] = json!(mix);
        spec["senders"] = json!({"total": orderbook::SENDERS, "makers": orderbook::MAKERS, "takers": orderbook::SENDERS - orderbook::MAKERS});
        spec["kind_counts_per_group_cycle"] =
            json!({"SpotPlace": 3 * group_size, "SpotCancel": group_size, "SpotTake": group_size});
        for key in [
            "schedule_block",
            "kind_counts_per_block",
            "tokens",
            "nfts",
            "recipients",
            "approvals",
            "gas_limits",
        ] {
            spec.as_object_mut()
                .expect("mix spec is an object")
                .remove(key);
        }
        record["mix"] = spec;
        record["group_size"] = json!(group_size);
        record["actions_per_transaction"] = json!(if batched { group_size } else { 1 });
        record["planned_actions"] = json!(skeleton.slots.len());
        record["planned_by_action"] = json!({
            "SpotPlace": skeleton.slots.iter().filter(|slot| slot.kind == judged_mix::Kind::SpotPlace).count(),
            "SpotCancel": cancels.iter().sum::<usize>(),
            "SpotTake": skeleton.slots.iter().filter(|slot| slot.kind == judged_mix::Kind::SpotTake).count()
        });
        record
            .as_object_mut()
            .expect("run record is an object")
            .remove("declared_gas_per_1000");
    }
    Ok((pools, record))
}

/// Partition pre-signed transactions across workers by sender so each sender's
/// transactions remain in strict monotonic nonce order on a single worker while
/// preserving every transaction's global schedule index.
pub(super) fn partition_presigned_by_sender(
    txs: Vec<SignedTxWithMetadata>,
    worker_count: usize,
) -> Vec<SignedPool> {
    let workers = worker_count.max(1);
    let mut sender_to_worker: HashMap<Address, usize> = HashMap::new();
    let mut buckets: Vec<Vec<(u32, SignedTxWithMetadata)>> = vec![Vec::new(); workers];
    for (idx, tx) in txs.into_iter().enumerate() {
        let next_id = sender_to_worker.len();
        let w = *sender_to_worker
            .entry(tx.sender)
            .or_insert_with(|| next_id % workers);
        buckets[w].push((idx as u32, tx));
    }
    buckets
        .into_iter()
        .filter(|b| !b.is_empty())
        .map(SignedPool::ready_indexed)
        .collect()
}

async fn probe_v2_limits(
    config: &Config,
    client: &reqwest::Client,
    descs: &[EvmTxDescriptor],
    skeleton: &Skeleton,
    group_size: usize,
) -> Result<()> {
    // The enabled V2 limits come from the chain's signed configuration.
    // Within each kind the action count and admission work are constant.
    // Select the descriptor that touches the most markets.
    use std::collections::BTreeMap;
    let mut probes: BTreeMap<usize, (usize, &EvmTxDescriptor)> = BTreeMap::new();
    for (tx, slots) in descs.iter().zip(skeleton.slots.chunks(group_size)) {
        let kind = slots[0].kind as usize;
        let markets = slots
            .iter()
            .fold(0u8, |mask, slot| mask | (1 << slot.market))
            .count_ones() as usize;
        if probes
            .get(&kind)
            .is_none_or(|(previous, _)| markets > *previous)
        {
            probes.insert(kind, (markets, tx));
        }
    }
    for (_, tx) in probes.into_values() {
        probe_v2(config, client, tx, group_size, false).await?;
    }
    Ok(())
}

async fn probe_v2(
    config: &Config,
    client: &reqwest::Client,
    tx: &EvmTxDescriptor,
    size: usize,
    missing_targets: bool,
) -> Result<()> {
    let result = rpc_call(
        client,
        config.rpc.as_str(),
        "eth_call",
        json!([{
            "from": format!("{:?}", tx.sender), "to": format!("{:?}", tx.to),
            "data": format!("{}", tx.input), "gas": format!("{:#x}", tx.gas_limit),
        }, "latest"]),
    )
    .await
    .context(
        "V2 spot batch preflight failed; check chain activation, selected limits and batch size",
    )?;
    check_v2_result(&result, size, missing_targets)
}

fn check_v2_result(result: &Value, size: usize, missing_targets: bool) -> Result<()> {
    let data = hex::decode(
        result
            .as_str()
            .and_then(|v| v.strip_prefix("0x"))
            .context("V2 preflight returned no hex result")?,
    )?;
    anyhow::ensure!(data.len() == 96, "V2 preflight expected a 96-byte result");
    let accepted = U256::from_be_slice(&data[32..64]);
    let rejected = U256::from_be_slice(&data[64..]);
    let expected = if missing_targets {
        (0, size)
    } else {
        (size, 0)
    };
    anyhow::ensure!(
        (accepted, rejected) == (U256::from(expected.0), U256::from(expected.1)),
        "V2 preflight expected {} accepted and {} rejected, got {accepted} accepted and {rejected} rejected",
        expected.0,
        expected.1
    );
    Ok(())
}

/// Create each market unless it already exists (a reused chain).
async fn create_markets_for_specs(
    sender: &mut SetupSender,
    client: &reqwest::Client,
    rpc: &str,
    specs: &[MarketSpec],
) -> Result<Vec<String>> {
    let mut batch = Vec::new();
    let mut created = Vec::new();
    for spec in specs {
        let data = if spec.is_pricing_v1() {
            spot_book::create_spot_market_v1(
                spec.base,
                spec.quote,
                1,
                spec.denominator,
                spec.denominator,
            )
        } else {
            spot_book::create_spot_market(spec.base, spec.quote, 1, 1)
        };
        let probe = rpc_call(
            client,
            rpc,
            "eth_call",
            json!([{"from": format!("{DEV_GOVERNANCE:?}"), "to": format!("{:?}", spot_book::MARKETS),
                    "data": format!("{data}"), "gas": format!("{SETUP_GAS:#x}")}, "latest"]),
        )
        .await;
        match probe {
            Ok(_) => {
                created.push(format!("{:?}", spec.market_id()));
                batch.push(call(DEV_GOVERNANCE, spot_book::MARKETS, data, U256::ZERO));
            }
            Err(e) if e.to_string().contains("already exists") => {}
            Err(e) => return Err(e.context("createSpotMarket preflight")),
        }
    }
    sender.run("create markets", batch).await?;
    Ok(created)
}

fn call(sender: Address, to: Address, input: Bytes, value: U256) -> Planned {
    Planned {
        desc: EvmTxDescriptor {
            to,
            input,
            gas_limit: SETUP_GAS,
            value,
            sender,
            method: TransactionType::SimpleTransfer,
        },
    }
}

/// TEST-USD and stDS from the governance key to every order-book trader, and
/// each general sender's own mint of every token.
fn funding_batch(actors: &Actors, contracts: &Contracts) -> Vec<Planned> {
    let mut batch = Vec::new();
    for trader in actors.makers.iter().chain(&actors.takers) {
        for (token, amount) in [
            (spot_book::TEST_USD, DEPOSIT_TEST_USD),
            (spot_book::STDS, DEPOSIT_STDS),
        ] {
            batch.push(call(
                DEV_GOVERNANCE,
                token,
                spot_book::erc20_transfer(*trader, U256::from(amount)),
                U256::ZERO,
            ));
        }
    }
    for holder in &actors.general {
        for token in &contracts.tokens {
            let mut data = spot_book::selector("mint(address,uint256)").to_vec();
            data.extend_from_slice(&U256::from_be_slice(holder.as_slice()).to_be_bytes::<32>());
            data.extend_from_slice(&U256::from(ERC20_HOLDING).to_be_bytes::<32>());
            batch.push(call(*holder, *token, Bytes::from(data), U256::ZERO));
        }
    }
    batch
}

/// Each trader wraps DS and deposits WDS, stDS and TEST-USD into settlement.
fn deposit_batch(actors: &Actors) -> Vec<Planned> {
    let mut batch = Vec::new();
    for trader in actors.makers.iter().chain(&actors.takers) {
        batch.push(call(
            *trader,
            spot_book::WDS,
            spot_book::wrap_deposit(),
            U256::from(DEPOSIT_WDS),
        ));
        for (token, amount) in [
            (spot_book::WDS, DEPOSIT_WDS),
            (spot_book::STDS, DEPOSIT_STDS),
            (spot_book::TEST_USD, DEPOSIT_TEST_USD),
        ] {
            batch.push(call(
                *trader,
                spot_book::SETTLEMENT,
                spot_book::settlement_deposit(token, U256::from(amount)),
                U256::ZERO,
            ));
        }
    }
    batch
}

/// The seeded books: per market an active ladder of [`ACTIVE_DEPTH_PER_SIDE`]
/// orders per side over the active levels, then the deep cancel targets,
/// alternating sides over the reserve levels. Owners rotate over the makers.
/// Returns the batch and, for each reserve order, `(market, batch index)`.
pub fn seed_batch(
    actors: &Actors,
    cancels: &[usize; MARKETS.len()],
) -> (Vec<Planned>, Vec<(usize, usize)>) {
    seed_batch_with_owners(actors, cancels, None)
}

fn seed_batch_with_owners(
    actors: &Actors,
    cancels: &[usize; MARKETS.len()],
    owners: Option<&[Vec<Address>; MARKETS.len()]>,
) -> (Vec<Planned>, Vec<(usize, usize)>) {
    let mut batch = Vec::new();
    let mut reserve = Vec::new();
    let mut owner = 0usize;
    let mut next_owner = || {
        let maker = actors.makers[owner % actors.makers.len()];
        owner += 1;
        maker
    };
    for (m, (base, quote, _)) in MARKETS.iter().enumerate() {
        let market = spot_book::market_id(*base, *quote);
        for i in 0..ACTIVE_DEPTH_PER_SIDE as u64 {
            let level = 1 + i % ACTIVE_LEVELS;
            for (side, price) in [(Side::Buy, MID - level), (Side::Sell, MID + level)] {
                let order = spot_book::limit_order(market, side, price, MAKER_LOTS);
                batch.push(seed_call(next_owner(), order));
            }
        }
        for i in 0..cancels[m] as u64 {
            let level = RESERVE_OFFSET + (i / 2) % RESERVE_LEVELS;
            let (side, price) = if i % 2 == 0 {
                (Side::Buy, MID - level)
            } else {
                (Side::Sell, MID + level)
            };
            reserve.push((m, batch.len()));
            let order = spot_book::limit_order(market, side, price, MAKER_LOTS);
            let maker = owners.map_or_else(&mut next_owner, |owners| owners[m][i as usize]);
            batch.push(seed_call(maker, order));
        }
    }
    (batch, reserve)
}

fn seed_call(owner: Address, order: Bytes) -> Planned {
    Planned {
        desc: EvmTxDescriptor {
            to: spot_book::SPOT_BOOK,
            input: order,
            gas_limit: spot_book::GAS_SPOT_PLACE,
            value: U256::ZERO,
            sender: owner,
            method: TransactionType::SpotPlace,
        },
    }
}

/// Seed active ladders across arbitrary v0 and v1 markets using post-only V2 batches.
fn seed_rolling_markets(
    actors: &Actors,
    specs: &[MarketSpec],
    active_depth_per_side: usize,
    group_size: usize,
) -> Vec<Planned> {
    let chunk_cap = group_size.clamp(1, 32);
    let mut batch = Vec::new();
    let mut owner_idx = 0usize;
    let mut next_owner = || {
        let maker = actors.makers[owner_idx % actors.makers.len()];
        owner_idx += 1;
        maker
    };
    for &spec in specs {
        let mut entries = Vec::with_capacity(active_depth_per_side * 2);
        for i in 0..active_depth_per_side as u64 {
            let level = 1 + i % ACTIVE_LEVELS;
            entries.push((spec, Side::Buy, MID - level));
            entries.push((spec, Side::Sell, MID + level));
        }
        for chunk in entries.chunks(chunk_cap) {
            let desc = if chunk.len() == 1 {
                let (s, side, price) = chunk[0];
                orderbook::encode_seed_v1_place(s, side, price, next_owner())
            } else {
                orderbook::encode_seed_v2_batch(chunk, next_owner())
            };
            batch.push(Planned { desc });
        }
    }
    batch
}

/// Seeded cancel targets per market, from the seed receipts' `OrderPlaced` logs.
pub fn collect_reserve(
    slots: &[(usize, usize)],
    receipts: &[SetupReceipt],
) -> Result<Vec<Vec<SeededOrder>>> {
    let mut reserve = vec![Vec::new(); MARKETS.len()];
    for (market, index) in slots {
        let receipt = &receipts[*index];
        let id = receipt
            .order_id
            .ok_or_else(|| anyhow::anyhow!("seeded order {index} has no OrderPlaced log"))?;
        reserve[*market].push(SeededOrder {
            id,
            owner: receipt.sender,
        });
    }
    Ok(reserve)
}

/// Sign descriptors in plan order, each sender's transactions taking its
/// nonces in sequence from `nonces`.
pub fn sign_in_plan_order(
    descs: &[EvmTxDescriptor],
    keyring: &HashMap<Address, PrivateKeySigner>,
    nonces: &HashMap<Address, u64>,
    gas_price: u128,
    chain_id: u64,
) -> Result<Vec<SignedTxWithMetadata>> {
    sign_chunk(descs, keyring, &mut nonces.clone(), gas_price, chain_id)
}

fn sign_chunk(
    descs: &[EvmTxDescriptor],
    keyring: &HashMap<Address, PrivateKeySigner>,
    next: &mut HashMap<Address, u64>,
    gas_price: u128,
    chain_id: u64,
) -> Result<Vec<SignedTxWithMetadata>> {
    use rayon::prelude::*;
    let assigned: Vec<u64> = descs
        .iter()
        .map(|d| {
            let n = next.get_mut(&d.sender).context("missing sender nonce")?;
            let nonce = *n;
            *n = n.checked_add(1).context("sender nonce exhausted")?;
            Ok(nonce)
        })
        .collect::<Result<_>>()?;
    descs
        .par_iter()
        .zip(assigned.par_iter())
        .map(|(desc, nonce)| {
            let signer = keyring
                .get(&desc.sender)
                .ok_or_else(|| anyhow::anyhow!("no key for sender {:?}", desc.sender))?;
            let mut tx = TxLegacy {
                chain_id: Some(chain_id),
                nonce: *nonce,
                gas_price,
                gas_limit: desc.gas_limit,
                to: TxKind::Call(desc.to),
                value: desc.value,
                input: desc.input.clone(),
            };
            let sig = signer.sign_transaction_sync(&mut tx)?;
            let envelope = alloy_consensus::TxEnvelope::from(tx.into_signed(sig));
            Ok(SignedTxWithMetadata {
                hash: *envelope.hash(),
                encoded: envelope.encoded_2718().to_vec(),
                nonce: *nonce,
                gas_limit: desc.gas_limit,
                sender: desc.sender,
                submit_time: Instant::now(),
                method: desc.method,
            })
        })
        .collect()
}

/// Receipt facts setup needs.
#[derive(Clone, Debug)]
pub struct SetupReceipt {
    pub sender: Address,
    pub order_id: Option<B256>,
}

/// Sends setup batches in waves and requires every receipt to succeed.
struct SetupSender {
    client: reqwest::Client,
    /// Every RPC endpoint; setup spreads reads and sends over them.
    urls: Vec<String>,
    chain_id: u64,
    gas_price: u128,
    keyring: HashMap<Address, PrivateKeySigner>,
    /// A different RPC peer may still lag behind a successful setup wave.
    nonce_floor: HashMap<Address, u64>,
    sent: usize,
    quiet: bool,
}

impl SetupSender {
    fn new(
        client: reqwest::Client,
        config: &Config,
        keyring: HashMap<Address, PrivateKeySigner>,
        gas_price: u128,
    ) -> Self {
        SetupSender {
            client,
            urls: config.rpc_urls.iter().map(|u| u.to_string()).collect(),
            chain_id: config.chain_id,
            gas_price,
            keyring,
            nonce_floor: HashMap::new(),
            sent: 0,
            quiet: config.quiet,
        }
    }

    async fn pending_nonces(&self, senders: &[Address]) -> Result<HashMap<Address, u64>> {
        let (client, urls) = (&self.client, &self.urls);
        let results: Vec<Result<(Address, u64)>> =
            stream::iter(senders.iter().copied().enumerate())
                .map(|(i, a)| async move {
                    let rpc = urls[i % urls.len()].as_str();
                    let v = rpc_call(
                        client,
                        rpc,
                        "eth_getTransactionCount",
                        json!([format!("{a:?}"), "pending"]),
                    )
                    .await?;
                    Ok((
                        a,
                        hex_u64(&v)?.max(self.nonce_floor.get(&a).copied().unwrap_or(0)),
                    ))
                })
                .buffer_unordered(SETUP_READ_CONCURRENCY)
                .collect()
                .await;
        results.into_iter().collect()
    }

    /// Sign and send `batch`, at most [`SETUP_INFLIGHT_PER_SENDER`] per account
    /// per wave, and return one receipt per transaction in batch order.
    async fn run(&mut self, label: &str, batch: Vec<Planned>) -> Result<Vec<SetupReceipt>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let started = Instant::now();
        let senders: Vec<Address> = {
            let mut s: Vec<Address> = batch.iter().map(|p| p.desc.sender).collect();
            s.sort();
            s.dedup();
            s
        };
        let nonces = self.pending_nonces(&senders).await?;
        let descs: Vec<EvmTxDescriptor> = batch.iter().map(|p| p.desc.clone()).collect();
        let signed = sign_in_plan_order(
            &descs,
            &self.keyring,
            &nonces,
            self.gas_price,
            self.chain_id,
        )?;
        // Waves: the k-th transaction of each sender goes in wave k / inflight.
        let mut seen: HashMap<Address, usize> = HashMap::new();
        let mut waves: Vec<Vec<usize>> = Vec::new();
        for (i, tx) in signed.iter().enumerate() {
            let k = seen.entry(tx.sender).or_insert(0);
            let wave = *k / SETUP_INFLIGHT_PER_SENDER;
            *k += 1;
            if waves.len() <= wave {
                waves.resize_with(wave + 1, Vec::new);
            }
            waves[wave].push(i);
        }
        let mut receipts: Vec<Option<SetupReceipt>> = vec![None; signed.len()];
        let (client, urls) = (&self.client, &self.urls);
        for wave in waves {
            let sends: Vec<Result<()>> = stream::iter(wave.iter().copied())
                .map(|i| {
                    let raw = format!("0x{}", hex::encode(&signed[i].encoded));
                    let expected = signed[i].hash;
                    let rpc = urls[i % urls.len()].as_str();
                    async move {
                        let response = rpc_call(client, rpc, "eth_sendRawTransaction", json!([raw]))
                            .await
                            .with_context(|| format!("{label}: send {i}"))?;
                        anyhow::ensure!(
                            response.as_str().and_then(|h| h.parse::<B256>().ok()) == Some(expected),
                            "{label}: RPC returned the wrong transaction hash for setup transaction {i}"
                        );
                        Ok(())
                    }
                })
                .buffer_unordered(SETUP_SEND_CONCURRENCY)
                .collect()
                .await;
            sends.into_iter().collect::<Result<Vec<()>>>()?;
            let deadline = Instant::now() + SETUP_RECEIPT_TIMEOUT;
            let mut waiting = wave;
            while !waiting.is_empty() {
                anyhow::ensure!(
                    Instant::now() < deadline,
                    "{label}: {} receipts missing after {}s",
                    waiting.len(),
                    SETUP_RECEIPT_TIMEOUT.as_secs()
                );
                tokio::time::sleep(Duration::from_millis(250)).await;
                let polled: Vec<(usize, Result<Option<Value>>)> =
                    stream::iter(waiting.iter().copied())
                        .map(|i| {
                            let hash = format!("{:?}", signed[i].hash);
                            let rpc = urls[i % urls.len()].as_str();
                            async move {
                                let r = rpc_call(
                                    client,
                                    rpc,
                                    "eth_getTransactionReceipt",
                                    json!([hash]),
                                )
                                .await
                                .map(|v| (!v.is_null()).then_some(v));
                                (i, r)
                            }
                        })
                        .buffer_unordered(SETUP_READ_CONCURRENCY)
                        .collect()
                        .await;
                let mut still = Vec::new();
                for (i, result) in polled {
                    match result? {
                        None => still.push(i),
                        Some(receipt) => {
                            anyhow::ensure!(
                                receipt
                                    .get("transactionHash")
                                    .and_then(Value::as_str)
                                    .and_then(|h| h.parse::<B256>().ok())
                                    == Some(signed[i].hash),
                                "{label}: received the wrong setup receipt for transaction {i}"
                            );
                            let status = receipt.get("status").and_then(Value::as_str);
                            anyhow::ensure!(
                                status == Some("0x1"),
                                "{label}: setup transaction {i} ({:?} from {:?}) reverted",
                                descs[i].to,
                                descs[i].sender
                            );
                            receipts[i] = Some(SetupReceipt {
                                sender: descs[i].sender,
                                order_id: order_id_from_receipt(&receipt),
                            });
                        }
                    }
                }
                waiting = still;
            }
        }
        self.sent += signed.len();
        for tx in &signed {
            self.nonce_floor.insert(tx.sender, tx.nonce + 1);
        }
        if !self.quiet {
            println!(
                "judged setup: {label}: {} transactions in {:.1}s",
                signed.len(),
                started.elapsed().as_secs_f64()
            );
        }
        Ok(receipts
            .into_iter()
            .map(|r| r.expect("every receipt read"))
            .collect())
    }
}

/// The `OrderPlaced` order id in a receipt, if any.
pub fn order_id_from_receipt(receipt: &Value) -> Option<B256> {
    receipt.get("logs")?.as_array()?.iter().find_map(|log| {
        let address = Address::from_str(log.get("address")?.as_str()?).ok()?;
        let topics: Vec<B256> = log
            .get("topics")?
            .as_array()?
            .iter()
            .filter_map(|t| B256::from_str(t.as_str()?).ok())
            .collect();
        spot_book::order_placed_id(address, &topics)
    })
}

/// One JSON-RPC call. Node rate-limit refusals (`-32005`, e.g. "read
/// concurrency limit exceeded") are retried with backoff; other errors return.
async fn rpc_call(
    client: &reqwest::Client,
    url: &str,
    method: &str,
    params: Value,
) -> Result<Value> {
    let body = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    let mut delay = Duration::from_millis(50);
    let mut attempt = 0;
    loop {
        let response: Value = client.post(url).json(&body).send().await?.json().await?;
        match response.get("error") {
            Some(error) if is_rate_limited(error) && attempt < RPC_RATE_LIMIT_RETRIES => {
                attempt += 1;
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(2));
            }
            Some(error) => anyhow::bail!("{method}: {error}"),
            None => return Ok(response.get("result").cloned().unwrap_or(Value::Null)),
        }
    }
}

const RPC_RATE_LIMIT_RETRIES: u32 = 12;

fn is_rate_limited(error: &Value) -> bool {
    error.get("code").and_then(Value::as_i64) == Some(-32005)
        || error
            .get("message")
            .and_then(Value::as_str)
            .is_some_and(|m| m.contains("limit exceeded"))
}

fn hex_u64(v: &Value) -> Result<u64> {
    let s = v
        .as_str()
        .ok_or_else(|| anyhow::anyhow!("expected hex string, got {v}"))?;
    Ok(u64::from_str_radix(s.trim_start_matches("0x"), 16)?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generators::judged_mix::{SENDERS, derived_address};

    fn actors() -> Actors {
        let senders: Vec<Address> = (0..SENDERS).map(|i| derived_address("s", i)).collect();
        Actors::from_senders(&senders).expect("actors")
    }

    #[test]
    fn node_rate_limit_refusals_are_retried() {
        assert!(is_rate_limited(
            &json!({"code": -32005, "message": "read concurrency limit exceeded"})
        ));
        assert!(!is_rate_limited(
            &json!({"code": -32000, "message": "nonce too low"})
        ));
    }

    #[tokio::test]
    async fn pending_nonce_never_rewinds_after_successful_setup() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(
                {"jsonrpc": "2.0", "id": 1, "result": "0x5"}
            )))
            .mount(&server)
            .await;
        let peers = [Address::with_last_byte(1), Address::with_last_byte(2)];
        let setup = SetupSender {
            client: reqwest::Client::new(),
            urls: vec![server.uri()],
            chain_id: 19803,
            gas_price: 1,
            keyring: HashMap::new(),
            nonce_floor: HashMap::from([(peers[0], 9), (peers[1], 3)]),
            sent: 0,
            quiet: true,
        };
        let next = setup.pending_nonces(&peers).await.unwrap();
        assert_eq!(next[&peers[0]], 9);
        assert_eq!(next[&peers[1]], 5);
    }

    #[tokio::test]
    async fn rpc_call_retries_a_rate_limited_read() {
        use wiremock::matchers::method;
        use wiremock::{Mock, MockServer, ResponseTemplate};
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(200).set_body_json(json!(
                {"jsonrpc": "2.0", "id": 1, "error": {"code": -32005, "message": "read concurrency limit exceeded"}})))
            .up_to_n_times(2)
            .mount(&server)
            .await;
        Mock::given(method("POST"))
            .respond_with(
                ResponseTemplate::new(200)
                    .set_body_json(json!({"jsonrpc": "2.0", "id": 1, "result": "0x7"})),
            )
            .mount(&server)
            .await;
        let v = rpc_call(
            &reqwest::Client::new(),
            &server.uri(),
            "eth_getTransactionCount",
            json!([]),
        )
        .await
        .expect("retried");
        assert_eq!(hex_u64(&v).expect("hex"), 7);
    }

    #[test]
    fn seeded_books_rest_active_ladders_and_deep_cancel_targets() {
        let actors = actors();
        let cancels = [7, 5, 3];
        let (batch, reserve) = seed_batch(&actors, &cancels);
        assert_eq!(batch.len(), 3 * 2 * ACTIVE_DEPTH_PER_SIDE + 15);
        assert_eq!(reserve.len(), 15);
        let makers: std::collections::HashSet<_> = actors.makers.iter().collect();
        for (i, p) in batch.iter().enumerate() {
            assert!(makers.contains(&p.desc.sender));
            assert_eq!(p.desc.to, spot_book::SPOT_BOOK);
            let side = p.desc.input[4 + 63];
            let price = U256::from_be_slice(&p.desc.input[68..100]).to::<u64>();
            let deep = reserve.iter().any(|(_, idx)| *idx == i);
            let distance = price.abs_diff(MID);
            if deep {
                assert!((RESERVE_OFFSET..RESERVE_OFFSET + RESERVE_LEVELS).contains(&distance));
            } else {
                assert!((1..=ACTIVE_LEVELS).contains(&distance));
            }
            // Bids below the mid, asks above: the seeded book never crosses.
            assert_eq!(side == 0, price < MID);
        }
        let per_market: Vec<usize> = (0..3)
            .map(|m| reserve.iter().filter(|(market, _)| *market == m).count())
            .collect();
        assert_eq!(per_market, vec![7, 5, 3]);
    }

    #[test]
    fn reserve_ids_come_from_order_placed_logs() {
        let receipt = json!({"status": "0x1", "logs": [
            {"address": format!("{:?}", spot_book::SPOT_BOOK),
             "topics": [format!("{:?}", spot_book::order_placed_topic()),
                        format!("{:?}", B256::with_last_byte(42)),
                        format!("{:?}", B256::ZERO), format!("{:?}", B256::ZERO)]}]});
        assert_eq!(
            order_id_from_receipt(&receipt),
            Some(B256::with_last_byte(42))
        );
        let owner = Address::with_last_byte(5);
        let receipts = vec![SetupReceipt {
            sender: owner,
            order_id: order_id_from_receipt(&receipt),
        }];
        let reserve = collect_reserve(&[(1, 0)], &receipts).expect("reserve");
        assert_eq!(
            reserve[1],
            vec![SeededOrder {
                id: B256::with_last_byte(42),
                owner
            }]
        );
        let missing = vec![SetupReceipt {
            sender: owner,
            order_id: None,
        }];
        assert!(collect_reserve(&[(0, 0)], &missing).is_err());
    }

    #[test]
    fn rolling_cancel_follows_the_same_makers_nonce_across_signing_chunks() {
        let keyring: HashMap<_, _> = (1..=orderbook::SENDERS)
            .map(|id| {
                let signer = PrivateKeySigner::from_str(&format!("0x{id:064x}")).unwrap();
                (signer.address(), signer)
            })
            .collect();
        let senders: Vec<_> = keyring.keys().copied().collect();
        let mut cursors = senders
            .iter()
            .copied()
            .map(|a| (a, 41))
            .collect::<HashMap<_, _>>();
        let mut plan =
            orderbook::RollingBook::new(orderbook::actors(&senders).unwrap(), cursors.clone(), 4)
                .unwrap();
        let descs = [plan.next_cycle(false), plan.next_cycle(false)].concat();
        let mut signed = Vec::new();
        for chunk in descs.chunks(3) {
            signed.extend(sign_chunk(chunk, &keyring, &mut cursors, 1, 19803).unwrap());
        }
        let (cycles, tail) = signed.as_chunks::<5>();
        assert_eq!(cycles.len(), 2);
        assert!(tail.is_empty());
        for cycle in cycles {
            assert_eq!(cycle[2].sender, cycle[3].sender);
            assert_eq!(cycle[2].nonce + 1, cycle[3].nonce);
            assert_eq!(cycle[2].nonce, 41);
            assert_ne!(cycle[2].hash, cycle[3].hash);
        }
    }

    #[test]
    fn signing_keeps_plan_order_and_per_sender_nonce_sequence() {
        let a = PrivateKeySigner::from_str(&format!("0x{:064x}", 11)).expect("key");
        let b = PrivateKeySigner::from_str(&format!("0x{:064x}", 12)).expect("key");
        let keyring: HashMap<Address, PrivateKeySigner> =
            [(a.address(), a.clone()), (b.address(), b.clone())]
                .into_iter()
                .collect();
        let nonces: HashMap<Address, u64> =
            [(a.address(), 5), (b.address(), 0)].into_iter().collect();
        let descs: Vec<EvmTxDescriptor> = [
            a.address(),
            b.address(),
            a.address(),
            a.address(),
            b.address(),
        ]
        .into_iter()
        .map(|sender| call(sender, Address::with_last_byte(1), Bytes::new(), U256::ZERO).desc)
        .collect();
        let signed = sign_in_plan_order(&descs, &keyring, &nonces, 1, 19803).expect("sign");
        let seq: Vec<(Address, u64)> = signed.iter().map(|t| (t.sender, t.nonce)).collect();
        assert_eq!(
            seq,
            vec![
                (a.address(), 5),
                (b.address(), 0),
                (a.address(), 6),
                (a.address(), 7),
                (b.address(), 1)
            ]
        );
        let mut cursor = nonces.clone();
        let mut chunked = Vec::new();
        for chunk in descs.chunks(2) {
            chunked.extend(sign_chunk(chunk, &keyring, &mut cursor, 1, 19803).unwrap());
        }
        assert!(
            signed
                .iter()
                .zip(&chunked)
                .all(|(left, right)| left.hash == right.hash)
        );
        assert!(sign_chunk(&descs, &keyring, &mut HashMap::new(), 1, 19803).is_err());
        cursor.insert(a.address(), u64::MAX);
        assert!(sign_chunk(&descs, &keyring, &mut cursor, 1, 19803).is_err());
    }

    #[test]
    fn preflight_distinguishes_accepted_actions_from_successful_calls() {
        let result = |accepted: u8, rejected: u8| {
            let mut data = [0u8; 96];
            data[63] = accepted;
            data[95] = rejected;
            json!(format!("0x{}", hex::encode(data)))
        };
        assert!(check_v2_result(&result(8, 0), 8, false).is_ok());
        assert!(check_v2_result(&result(0, 8), 8, true).is_ok());
        assert!(check_v2_result(&result(7, 1), 8, false).is_err());
        assert!(check_v2_result(&result(1, 7), 8, true).is_err());
        assert!(check_v2_result(&result(0, 0), 8, false).is_err());
        assert!(check_v2_result(&json!("0xno"), 8, false).is_err());
    }

    #[test]
    fn setup_batches_fund_and_deposit_every_order_book_trader() {
        let actors = actors();
        let contracts = Contracts {
            tokens: (0..judged_mix::TOKEN_COUNT)
                .map(|i| derived_address("t", i))
                .collect(),
            nfts: vec![],
        };
        let funding = funding_batch(&actors, &contracts);
        let traders = actors.makers.len() + actors.takers.len();
        assert_eq!(
            funding.len(),
            traders * 2 + actors.general.len() * judged_mix::TOKEN_COUNT
        );
        assert!(
            funding[..traders * 2]
                .iter()
                .all(|p| p.desc.sender == DEV_GOVERNANCE)
        );
        let deposits = deposit_batch(&actors);
        assert_eq!(deposits.len(), traders * 4);
        assert_eq!(deposits[0].desc.value, U256::from(DEPOSIT_WDS));
    }
}
