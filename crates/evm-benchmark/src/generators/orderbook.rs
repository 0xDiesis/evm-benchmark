//! Matched direct, V2, and V3 (DXA3) spot-book workloads. Every group has one principal.
use super::evm_mix::EvmTxDescriptor;
use super::judged_mix::{
    ACTIVE_DEPTH_PER_SIDE, ACTIVE_LEVELS, Actors, Cdf, Kind, MAKER_LOTS, MARKETS,
    MAX_ACTIVE_ORDERS_PER_MARKET, MID, RESERVE_LEVELS, RESERVE_OFFSET, Rng, SEED, SeededOrder,
    Skeleton, Slot, TAKER_LOTS,
};
use super::orderbook_wire::{
    DXA3_MAX_MARKETS, OrderBookWire, WireAction, encode_batch_wire, encode_dxa2,
    wire_action_precharge,
};
use super::spot_book::{self, Side};
use crate::types::TransactionType;
use alloy_primitives::{Address, B256, Bytes, U256};
use anyhow::{Result, ensure};
use std::collections::{HashMap, HashSet, VecDeque};

pub const SENDERS: usize = 400;
pub const MAKERS: usize = 320;
// A two-lot taker can empty two maker levels and its own. DXA2 bounds
// price levels by fills and DXA3 uses the same field for both limits.
// This reserves matcher work only. Receipts still require two actual fills.
const TAKER_MATCH_BOUND: u16 = TAKER_LOTS as u16 + 1;
// Three such takers reserve 1,728 of 2,048 signed radix writes.
pub const DEFAULT_BATCH_SIZE: u16 = 3;
/// Default market count for order-book mixes (preserves the 3 legacy v0 markets).
pub const DEFAULT_MARKETS: u16 = MARKETS.len() as u16;
/// Maximum spot markets supported by the Diesis exchange precompile (`MAX_EXCHANGE_MARKETS`).
pub const MAX_MARKETS: u16 = 256;
/// Default number of cycles between deep placement and its paired cancel in decoupled mode.
pub const DEFAULT_CANCEL_DELAY: usize = 4;
/// Maximum number of cycles a partition's makers may advance ahead of accepted paired takers
/// before the sustained worker halts further maker replenishment.
pub const MAX_ACTIVE_SKEW_CYCLES: usize = 4;
/// Maximum `SpotBatch` transactions emitted per 5-tx rolling cycle
/// (2 active places + 1 deep place + 1 deep cancel).
pub const MAX_SPOT_BATCHES_PER_CYCLE: usize = 4;

/// Worst-case active-maker skew cycles allowed per partition for a given JSON-RPC batch size:
/// the configured unaccepted-taker skew window plus one in-flight RPC batch that could contain
/// accepted makers alongside failing takers before the partition halts.
pub const fn active_skew_cycles_cap(rpc_batch_size: usize) -> usize {
    let b = if rpc_batch_size == 0 {
        1
    } else {
        rpc_batch_size
    };
    // Warmup cycles emit 4 txs (2 active places + 1 deep place + 1 take); steady cycles emit 5.
    // One in-flight RPC batch of `b` txs therefore contains at most `b.div_ceil(4)` active cycles.
    MAX_ACTIVE_SKEW_CYCLES + b.div_ceil(4)
}

const GROUPS: [Kind; 5] = [
    Kind::SpotPlace,
    Kind::SpotPlace,
    Kind::SpotPlace,
    Kind::SpotCancel,
    Kind::SpotTake,
];

/// Immutable spot market specification used by multi-market order-book workloads.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MarketSpec {
    pub base: Address,
    pub quote: Address,
    pub weight: u32,
    /// Pricing version: `0` = legacy `createSpotMarket`, `1` = `createSpotMarketV1`.
    pub pricing_version: u8,
    /// Quantity denominator (`1` for v0; `>= 1` for v1 with `lot_size = denominator`).
    pub denominator: u64,
}

impl MarketSpec {
    pub fn market_id(&self) -> B256 {
        if self.pricing_version == 1 {
            spot_book::priced_market_id(self.base, self.quote, self.denominator)
        } else {
            spot_book::market_id(self.base, self.quote)
        }
    }

    pub fn maker_lots(&self) -> u64 {
        MAKER_LOTS * self.denominator
    }

    pub fn taker_lots(&self) -> u64 {
        TAKER_LOTS * self.denominator
    }

    pub fn is_pricing_v1(&self) -> bool {
        self.pricing_version == 1
    }
}

/// Build `count` distinct spot market specifications (`1..=256`).
///
/// `count == 3` returns the exact legacy 3 v0 markets with their 40/35/25 weights.
/// `count > 3` keeps the 3 legacy v0 markets and adds distinct v1 markets over the
/// supported settlement tokens (`WDS`, `STDS`, `TEST_USD`) using increasing
/// denominators, with uniform weights across all markets for parallel lane spread.
pub fn market_specs(count: usize) -> Result<Vec<MarketSpec>> {
    ensure!(
        (1..=usize::from(MAX_MARKETS)).contains(&count),
        "order-book market count must be between 1 and {MAX_MARKETS}, got {count}"
    );
    if count <= MARKETS.len() {
        return Ok(MARKETS[..count]
            .iter()
            .map(|&(base, quote, weight)| MarketSpec {
                base,
                quote,
                weight,
                pricing_version: 0,
                denominator: 1,
            })
            .collect());
    }

    let mut specs = Vec::with_capacity(count);
    for &(base, quote, _) in &MARKETS {
        specs.push(MarketSpec {
            base,
            quote,
            weight: 1,
            pricing_version: 0,
            denominator: 1,
        });
    }
    for idx in MARKETS.len()..count {
        let pair_idx = (idx - MARKETS.len()) % MARKETS.len();
        let denominator = ((idx - MARKETS.len()) / MARKETS.len() + 1) as u64;
        let (base, quote, _) = MARKETS[pair_idx];
        specs.push(MarketSpec {
            base,
            quote,
            weight: 1,
            pricing_version: 1,
            denominator,
        });
    }
    Ok(specs)
}

/// Legacy pinned 400-sender split (320 makers, 80 takers) used by `orderbook` and
/// `orderbook-batch-seeded`.
pub fn actors(addresses: &[Address]) -> Result<Actors> {
    ensure!(
        addresses.len() == SENDERS,
        "order book mixes require {SENDERS} senders"
    );
    ensure!(
        addresses.iter().collect::<HashSet<_>>().len() == SENDERS,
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

/// Scalable sender split for `orderbook-batch`: accepts any distinct population `>= 5`
/// with an 80% maker / 20% taker split (exact 320 / 80 at 400 senders).
pub fn actors_scaled(addresses: &[Address]) -> Result<Actors> {
    ensure!(
        addresses.len() >= 5,
        "orderbook-batch requires at least 5 distinct senders, got {}",
        addresses.len()
    );
    ensure!(
        addresses.iter().collect::<HashSet<_>>().len() == addresses.len(),
        "order book mixes require distinct senders"
    );
    let makers_count = ((addresses.len() * 4) / 5).max(3).min(addresses.len() - 1);
    Ok(Actors {
        general: vec![],
        makers: addresses[..makers_count].to_vec(),
        takers: addresses[makers_count..].to_vec(),
        recipients: vec![],
        spenders: vec![],
    })
}

/// Active ladder depth seeded per side per market for `orderbook-batch`.
/// Preserves `ACTIVE_DEPTH_PER_SIDE` (64) for legacy 3-market small batches and scales
/// with batch size so wide FOK taker batches (64..=256) never starve on a race.
pub fn rolling_active_depth_per_side(batch_size: usize, market_count: usize) -> usize {
    if market_count <= MARKETS.len() && batch_size <= 32 {
        ACTIVE_DEPTH_PER_SIDE
    } else {
        ACTIVE_DEPTH_PER_SIDE.max((batch_size * 2).min(1024))
    }
}

/// SplitMix64 finalizer — a full 64-bit bijection used to mix all 64 bits of
/// initial nonce entropy into compact DXA3 client order identifiers.
const fn splitmix64(mut x: u64) -> u64 {
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    x
}

/// Derive a guaranteed-nonzero compact 64-bit client order ID with full 64-bit
/// `init_nonce` avalanche and bijective collision freedom within a run.
pub fn compact_client_id(init_nonce: u64, partition_id: u16, cycle: u64, lane: usize) -> u64 {
    let epoch_mask = splitmix64(init_nonce.wrapping_add(0x9e37_79b9_7f4a_7c15))
        ^ splitmix64(u64::from(partition_id).wrapping_mul(0x517c_c1b7_2722_0a95));
    // Reserve bit 63 for the zero-avoidance fallback so within-run sequences
    // (cycle < 2^47, lane < 65,536) are strictly injective through splitmix64.
    let seq = ((cycle & 0x0000_7FFF_FFFF_FFFF) << 16) | ((lane as u64) & 0xFFFF);
    let mixed = splitmix64(seq ^ epoch_mask);
    if mixed != 0 {
        mixed
    } else {
        splitmix64((seq | (1u64 << 63)) ^ epoch_mask)
    }
}

/// Assign market specs across `partitions` workers.
///
/// - Weighted legacy market sets (such as default 3 markets with 40/35/25 weights)
///   keep all markets on every partition so the exact historical distribution is
///   preserved regardless of worker count; capacity validation counts all `partitions`
///   as targeting every market.
/// - Uniform market sets (`count == 1` or `count > 3`) assign disjoint market subsets
///   when `specs.len() >= partitions`, or round-robin single markets when `partitions > specs.len()`.
pub fn assign_partition_specs(specs: &[MarketSpec], partitions: usize) -> Vec<Vec<MarketSpec>> {
    let p = partitions.max(1);
    if specs.is_empty() {
        return vec![Vec::new(); p];
    }
    let is_weighted = specs.iter().any(|s| s.weight != specs[0].weight);
    if is_weighted {
        return vec![specs.to_vec(); p];
    }
    if specs.len() >= p {
        let mut assigned = vec![Vec::new(); p];
        for (m, &spec) in specs.iter().enumerate() {
            assigned[m % p].push(spec);
        }
        assigned
    } else {
        (0..p).map(|idx| vec![specs[idx % specs.len()]]).collect()
    }
}

/// Exact maximum number of partitions that can target any single market under `part_specs`.
pub fn max_partitions_per_market(part_specs: &[Vec<MarketSpec>]) -> usize {
    let mut counts: HashMap<B256, usize> = HashMap::new();
    for specs in part_specs {
        for spec in specs {
            *counts.entry(spec.market_id()).or_insert(0) += 1;
        }
    }
    counts.into_values().max().unwrap_or(1)
}

/// Number of deep makers carved out of `makers_in_partition` in decoupled mode.
pub(crate) fn deep_maker_count(makers_in_partition: usize) -> usize {
    if makers_in_partition < 4 {
        0
    } else {
        (makers_in_partition / 3).max(2)
    }
}

/// Exact transaction counts emitted by one [`RollingStream`] partition of length
/// `total_txs` with configured `cancel_delay`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PlannedRollingCounts {
    pub place_txs: usize,
    pub cancel_txs: usize,
    pub take_txs: usize,
}

impl PlannedRollingCounts {
    pub fn add_assign(&mut self, other: Self) {
        self.place_txs += other.place_txs;
        self.cancel_txs += other.cancel_txs;
        self.take_txs += other.take_txs;
    }

    pub fn total(&self) -> usize {
        self.place_txs + self.cancel_txs + self.take_txs
    }
}

/// Compute the exact `(place_txs, cancel_txs, take_txs)` emitted by `RollingStream`
/// for any `total_txs` and `cancel_delay` (mirrors `RollingStream::refill_buffer` exactly).
pub fn planned_rolling_tx_counts(total_txs: usize, _cancel_delay: usize) -> PlannedRollingCounts {
    let max_cycles = total_txs / 5;
    let tail = total_txs % 5;
    // Full 5-tx cycles (both legacy and decoupled warmup+steady+wind-down) emit exactly
    // `3 * max_cycles` Place, `max_cycles` Cancel, and `max_cycles` Take.
    // Sub-cycle tails never emit an unpaired deep placement:
    //   1 => [Place]
    //   2 => [DeepPlace, DeepCancel]
    //   3 => [Place, Place, Take]
    //   4 => [Place, Place, Take, Place]
    let (tail_place, tail_cancel, tail_take) = match tail {
        0 => (0, 0, 0),
        1 => (1, 0, 0),
        2 => (1, 1, 0),
        3 => (2, 0, 1),
        4 => (3, 0, 1),
        _ => unreachable!(),
    };
    PlannedRollingCounts {
        place_txs: max_cycles * 3 + tail_place,
        cancel_txs: max_cycles + tail_cancel,
        take_txs: max_cycles + tail_take,
    }
}

/// Choose a safe cancel-delay window `W` (cycles between deep place and its cancel)
/// for a partition so that every 5-tx cycle has 5 distinct senders and peak active orders
/// stay strictly below `MAX_ACTIVE_ORDERS_PER_MARKET` even under taker stall/failure.
pub fn recommended_cancel_delay(
    makers_in_partition: usize,
    batch_size: usize,
    market_count: usize,
    partitions_on_market: usize,
    rpc_batch_size: usize,
) -> usize {
    if makers_in_partition < 4 || batch_size == 0 || partitions_on_market == 0 {
        return 0;
    }
    let deep_makers = deep_maker_count(makers_in_partition);
    let max_by_makers = deep_makers.saturating_sub(1);
    let active_depth = rolling_active_depth_per_side(batch_size, market_count);
    let active_batches_per_part = 2usize.saturating_mul(active_skew_cycles_cap(rpc_batch_size));
    let active_skew_orders = partitions_on_market
        .saturating_mul(active_batches_per_part)
        .saturating_mul(batch_size);
    let headroom = MAX_ACTIVE_ORDERS_PER_MARKET
        .saturating_sub(2 * active_depth)
        .saturating_sub(active_skew_orders);
    let denom = partitions_on_market.saturating_mul(batch_size);
    if denom == 0 {
        return 0;
    }
    let max_by_capacity = (headroom / denom).saturating_sub(1);
    DEFAULT_CANCEL_DELAY.min(max_by_makers).min(max_by_capacity)
}

/// Configuration for a scaled / partitioned [`RollingBook`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RollingBookConfig {
    pub batch_size: usize,
    pub wire: OrderBookWire,
    /// Cycles between placing a deep order batch and canceling it (`0` = same-cycle legacy).
    pub cancel_delay: usize,
    /// Disjoint partition identifier (`0..partition_count`).
    pub partition_id: u16,
}

impl RollingBookConfig {
    pub fn legacy(batch_size: usize) -> Self {
        Self {
            batch_size,
            wire: OrderBookWire::Dxa2,
            cancel_delay: 0,
            partition_id: 0,
        }
    }
}

#[derive(Clone)]
struct PendingDeepCancel {
    owner: Address,
    targets: Vec<(MarketSpec, B256, u64)>,
}

/// A steady-state order-book generator that pairs deep placements and cancels by client ID.
///
/// In legacy mode (`cancel_delay == 0`), a placement and its cancel occupy consecutive
/// sender nonces in the same 5-tx cycle.
///
/// In decoupled mode (`cancel_delay >= 1`), makers are split into disjoint active and deep
/// sets and a deep batch placed in cycle `c` is canceled `W` cycles later by the same owner,
/// giving 5 distinct senders per cycle, zero adjacent duplicate-sender conflicts in parallel
/// execution windows, and a strictly bounded active order count `<< 32,768` per market.
#[derive(Clone)]
pub(crate) struct RollingBook {
    active_makers: Vec<Address>,
    deep_makers: Vec<Address>,
    takers: Vec<Address>,
    /// Legacy combined makers list (used only when `cancel_delay == 0`).
    legacy_makers: Vec<Address>,
    initial_nonces: HashMap<Address, u64>,
    market_specs: Vec<MarketSpec>,
    #[cfg(test)]
    market_ids: Vec<B256>,
    markets: Cdf,
    uniform_markets: bool,
    rng: Rng,
    size: usize,
    wire: OrderBookWire,
    cancel_delay: usize,
    partition_id: u16,
    cycle: u64,
    pending_cancels: VecDeque<PendingDeepCancel>,
}

impl RollingBook {
    /// Legacy single-partition capacity validation (3 markets, 320 makers, `cancel_delay == 0`).
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn validate_size(size: usize) -> Result<()> {
        let active_batches = 2usize.saturating_mul(active_skew_cycles_cap(1));
        ensure!(
            size > 0
                && size
                    <= (MAX_ACTIVE_ORDERS_PER_MARKET - 2 * ACTIVE_DEPTH_PER_SIDE)
                        / (MAKERS + active_batches),
            "orderbook-batch size exceeds the per-market reserve bound"
        );
        Ok(())
    }

    /// Sound per-market active-order capacity check across concrete worker partitions.
    ///
    /// Accounts for:
    /// - seeded active ladders (`2 * active_depth`),
    /// - worst-case uncanceled deep placements per partition (`makers` in legacy mode or
    ///   `deep_maker_count(makers).max(delay + 1)` in decoupled mode, since every deep maker
    ///   strictly alternates Place/Cancel on its own nonce chain), and
    /// - worst-case unconsumed active maker placements ahead of takers (`2 * active_skew_cap`
    ///   per partition targeting the market, enforced at runtime by `sustained.rs` halting a
    ///   partition's makers on taker failure/ambiguity or skew exceeding `MAX_ACTIVE_SKEW_CYCLES`).
    pub(crate) fn validate_partitioned(
        size: usize,
        market_count: usize,
        part_specs: &[Vec<MarketSpec>],
        part_maker_counts: &[usize],
        part_delays: &[usize],
        rpc_batch_size: usize,
    ) -> Result<()> {
        ensure!(
            size > 0 && size <= usize::from(u16::MAX),
            "orderbook-batch size must be in 1..={}",
            u16::MAX
        );
        ensure!(
            (1..=usize::from(MAX_MARKETS)).contains(&market_count),
            "order-book market count must be in 1..={MAX_MARKETS}"
        );
        ensure!(
            !part_specs.is_empty()
                && part_specs.len() == part_maker_counts.len()
                && part_specs.len() == part_delays.len(),
            "partition metadata mismatch"
        );
        let active_depth = rolling_active_depth_per_side(size, market_count);
        let active_skew_cap = active_skew_cycles_cap(rpc_batch_size);
        let active_batches = 2usize.saturating_mul(active_skew_cap);
        let mut market_batches: HashMap<B256, usize> = HashMap::new();

        for p in 0..part_specs.len() {
            let makers = part_maker_counts[p];
            let delay = part_delays[p];
            let deep_batches = if delay == 0 {
                // Legacy same-cycle mode: every maker can hold at most 1 uncanceled deep batch
                // before its nonce+1 cancel executes (or halts on cancel failure).
                makers
            } else {
                // Decoupled mode: each deep maker strictly alternates Place/Cancel on its own
                // nonce chain, holding <= 1 uncanceled deep batch (and >= delay + 1 in order).
                deep_maker_count(makers).max(delay + 1)
            };
            let part_total_batches = deep_batches.saturating_add(active_batches);
            for spec in &part_specs[p] {
                let entry = market_batches.entry(spec.market_id()).or_insert(0);
                *entry = entry.saturating_add(part_total_batches);
            }
        }

        let max_batches_on_any_market = market_batches.into_values().max().unwrap_or(0);
        let peak_per_market =
            (2 * active_depth).saturating_add(max_batches_on_any_market.saturating_mul(size));
        ensure!(
            peak_per_market <= MAX_ACTIVE_ORDERS_PER_MARKET,
            "orderbook-batch worst-case active orders/market ({peak_per_market}) exceeds cap ({MAX_ACTIVE_ORDERS_PER_MARKET}) for batch={size}, markets={market_count}, partitions={}, rpc_batch={rpc_batch_size}",
            part_specs.len()
        );
        Ok(())
    }

    /// Capacity validation helper for uniform or legacy scaled configurations.
    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn validate_scaled(
        size: usize,
        market_count: usize,
        partitions: usize,
        cancel_delay: usize,
        rpc_batch_size: usize,
    ) -> Result<()> {
        ensure!(partitions > 0, "partition count must be > 0");
        let specs = market_specs(market_count)?;
        let part_specs = assign_partition_specs(&specs, partitions);
        let makers_per_part = (MAKERS / partitions).max(if cancel_delay > 0 { 4 } else { 3 });
        let part_makers = vec![makers_per_part; partitions];
        let part_delays = vec![cancel_delay; partitions];
        Self::validate_partitioned(
            size,
            market_count,
            &part_specs,
            &part_makers,
            &part_delays,
            rpc_batch_size,
        )
    }

    /// Legacy constructor (3 markets, 400 senders, DXA2, `cancel_delay == 0`).
    #[cfg_attr(not(test), allow(dead_code))]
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
        let specs = market_specs(MARKETS.len())?;
        Self::new_scaled(
            actors,
            initial_nonces,
            specs,
            RollingBookConfig::legacy(size),
        )
    }

    /// Scaled constructor supporting arbitrary market subsets, large batches,
    /// decoupled nonce cancel rings, disjoint worker partitions, and DXA2/DXA3 wire formats.
    pub(crate) fn new_scaled(
        actors: Actors,
        initial_nonces: HashMap<Address, u64>,
        specs: Vec<MarketSpec>,
        config: RollingBookConfig,
    ) -> Result<Self> {
        ensure!(config.batch_size > 0, "batch size must be > 0");
        ensure!(!specs.is_empty(), "at least one spot market is required");
        if config.wire == OrderBookWire::Dxa3 {
            ensure!(
                specs.len() <= DXA3_MAX_MARKETS,
                "DXA3 wire supports at most {DXA3_MAX_MARKETS} markets per batch, got {}",
                specs.len()
            );
        }
        ensure!(
            actors.makers.len() >= 3 && !actors.takers.is_empty(),
            "rolling order book partition needs at least 3 makers and 1 taker, got {} makers and {} takers",
            actors.makers.len(),
            actors.takers.len()
        );
        ensure!(
            actors
                .makers
                .iter()
                .chain(&actors.takers)
                .all(|a| initial_nonces.contains_key(a)),
            "missing order book sender or nonce"
        );
        let (active_makers, deep_makers, cancel_delay) =
            if config.cancel_delay > 0 && actors.makers.len() >= 4 {
                let deep_count = deep_maker_count(actors.makers.len());
                let active_count = actors.makers.len() - deep_count;
                let active = actors.makers[..active_count].to_vec();
                let deep = actors.makers[active_count..].to_vec();
                let clamped_delay = config.cancel_delay.min(deep.len().saturating_sub(1));
                (active, deep, clamped_delay)
            } else {
                (actors.makers.clone(), actors.makers.clone(), 0)
            };

        #[cfg(test)]
        let market_ids: Vec<B256> = specs.iter().map(MarketSpec::market_id).collect();
        let uniform_markets = specs.iter().all(|s| s.weight == specs[0].weight);
        let markets = Cdf::weights(specs.iter().map(|m| f64::from(m.weight)));
        let seed = if config.partition_id == 0 {
            SEED
        } else {
            SEED ^ u64::from(config.partition_id).wrapping_mul(0x9e37_79b9_7f4a_7c15)
        };

        Ok(Self {
            active_makers,
            deep_makers,
            takers: actors.takers,
            legacy_makers: actors.makers,
            initial_nonces,
            market_specs: specs,
            #[cfg(test)]
            market_ids,
            markets,
            uniform_markets,
            rng: Rng::new(seed),
            size: config.batch_size,
            wire: config.wire,
            cancel_delay,
            partition_id: config.partition_id,
            cycle: 0,
            pending_cancels: VecDeque::with_capacity(cancel_delay + 1),
        })
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub(crate) fn cancel_delay(&self) -> usize {
        self.cancel_delay
    }

    fn make_client_ids(&self, owner: Address, cycle: u64, lane: usize) -> (B256, u64) {
        let init_nonce = self.initial_nonces[&owner];
        let mut raw = [0u8; 32];
        raw[..8].copy_from_slice(b"DXABENCH");
        raw[8..16].copy_from_slice(&init_nonce.to_be_bytes());
        let tagged_cycle = (u64::from(self.partition_id) << 48) | (cycle & 0x0000_FFFF_FFFF_FFFF);
        raw[16..24].copy_from_slice(&tagged_cycle.to_be_bytes());
        raw[24..].copy_from_slice(&(lane as u64).to_be_bytes());
        let compact = compact_client_id(init_nonce, self.partition_id, cycle, lane);
        (B256::from(raw), compact)
    }

    fn sample_market(&mut self, lane: usize, probe: bool) -> MarketSpec {
        let idx = if probe || self.uniform_markets {
            if probe {
                lane % self.market_specs.len()
            } else {
                (lane + self.cycle as usize) % self.market_specs.len()
            }
        } else {
            self.markets.sample(&mut self.rng)
        };
        self.market_specs[idx]
    }

    fn encode_group(
        &self,
        actions: &[WireAction],
        method: TransactionType,
        sender: Address,
    ) -> EvmTxDescriptor {
        let (input, gas_limit) =
            encode_batch_wire(actions, self.wire).expect("pre-validated rolling batch invariants");
        descriptor(sender, input, gas_limit, method)
    }

    /// Build a stateless 5-tx preflight probe cycle covering all configured markets.
    pub(crate) fn probe_cycle(&self) -> [EvmTxDescriptor; 5] {
        let mut copy = self.clone();
        copy.cancel_delay = 0;
        copy.next_cycle(true)
    }

    /// One legacy 5-tx cycle: adds two active lots per lane, takes two, and pairs a deep
    /// placement with its cancel on the same maker in the same cycle.
    pub(crate) fn next_cycle(&mut self, probe: bool) -> [EvmTxDescriptor; 5] {
        let group = self.cycle as usize;
        let maker_count = self.legacy_makers.len();
        let maker0 = self.legacy_makers[(group * 3) % maker_count];
        let maker1 = self.legacy_makers[(group * 3 + 1) % maker_count];
        let owner = self.legacy_makers[(group * 3 + 2) % maker_count];
        let taker = self.takers[group % self.takers.len()];
        let senders = [maker0, maker1, owner, owner, taker];
        let mut groups: [Vec<WireAction>; 5] =
            std::array::from_fn(|_| Vec::with_capacity(self.size));

        for lane in 0..self.size {
            let spec = self.sample_market(lane, probe);
            let market = spec.market_id();
            let buy = if probe {
                (lane / self.market_specs.len()).is_multiple_of(2)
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
            let (client_id, compact_id) = self.make_client_ids(owner, self.cycle, lane);
            let maker_qty = spec.maker_lots();
            let taker_qty = spec.taker_lots();
            let pricing_v1 = spec.is_pricing_v1();

            for actions in &mut groups[..2] {
                actions.push(WireAction::Place {
                    market,
                    side,
                    price: price(1 + self.rng.below(ACTIVE_LEVELS)),
                    quantity: maker_qty,
                    take: false,
                    post_only: true,
                    tif: 0,
                    expiry: None,
                    max_fills: 0,
                    pricing_v1,
                    client_id: None,
                    compact_client_id: 0,
                });
            }
            groups[2].push(WireAction::Place {
                market,
                side,
                price: price(RESERVE_OFFSET + self.rng.below(RESERVE_LEVELS)),
                quantity: maker_qty,
                take: false,
                post_only: true,
                tif: 0,
                expiry: None,
                max_fills: 0,
                pricing_v1,
                client_id: Some(client_id),
                compact_client_id: compact_id,
            });
            groups[3].push(WireAction::CancelClientOrderId {
                market,
                client_id,
                compact_client_id: compact_id,
            });
            groups[4].push(WireAction::Place {
                market,
                side: opposite,
                price: price(ACTIVE_LEVELS),
                quantity: taker_qty,
                take: true,
                post_only: false,
                tif: 3, // FOK
                expiry: None,
                max_fills: TAKER_MATCH_BOUND,
                pricing_v1,
                client_id: None,
                compact_client_id: 0,
            });
        }
        self.cycle += 1;
        std::array::from_fn(|i| {
            let method = if i == 4 {
                TransactionType::SpotBatchTake
            } else {
                TransactionType::SpotBatch
            };
            self.encode_group(&groups[i], method, senders[i])
        })
    }

    /// Generate the active-maker pair + deep placement + taker for one decoupled cycle,
    /// pushing the deep placement onto `pending_cancels`. If `pending_cancels` has reached
    /// `cancel_delay`, pops the oldest deep batch and emits its cancel tx as well.
    fn next_decoupled_cycle(&mut self, out: &mut Vec<EvmTxDescriptor>) {
        let c = self.cycle as usize;
        let maker_a = self.active_makers[(c * 2) % self.active_makers.len()];
        let maker_b = self.active_makers[(c * 2 + 1) % self.active_makers.len()];
        let deep_owner = self.deep_makers[c % self.deep_makers.len()];
        let taker = self.takers[c % self.takers.len()];

        let mut place_a = Vec::with_capacity(self.size);
        let mut place_b = Vec::with_capacity(self.size);
        let mut deep_place = Vec::with_capacity(self.size);
        let mut take_actions = Vec::with_capacity(self.size);
        let mut targets = Vec::with_capacity(self.size);

        for lane in 0..self.size {
            let spec = self.sample_market(lane, false);
            let market = spec.market_id();
            let buy = self.rng.below(2) == 0;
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
            let (client_id, compact_id) = self.make_client_ids(deep_owner, self.cycle, lane);
            let maker_qty = spec.maker_lots();
            let taker_qty = spec.taker_lots();
            let pricing_v1 = spec.is_pricing_v1();

            place_a.push(WireAction::Place {
                market,
                side,
                price: price(1 + self.rng.below(ACTIVE_LEVELS)),
                quantity: maker_qty,
                take: false,
                post_only: true,
                tif: 0,
                expiry: None,
                max_fills: 0,
                pricing_v1,
                client_id: None,
                compact_client_id: 0,
            });
            place_b.push(WireAction::Place {
                market,
                side,
                price: price(1 + self.rng.below(ACTIVE_LEVELS)),
                quantity: maker_qty,
                take: false,
                post_only: true,
                tif: 0,
                expiry: None,
                max_fills: 0,
                pricing_v1,
                client_id: None,
                compact_client_id: 0,
            });
            deep_place.push(WireAction::Place {
                market,
                side,
                price: price(RESERVE_OFFSET + self.rng.below(RESERVE_LEVELS)),
                quantity: maker_qty,
                take: false,
                post_only: true,
                tif: 0,
                expiry: None,
                max_fills: 0,
                pricing_v1,
                client_id: Some(client_id),
                compact_client_id: compact_id,
            });
            take_actions.push(WireAction::Place {
                market,
                side: opposite,
                price: price(ACTIVE_LEVELS),
                quantity: taker_qty,
                take: true,
                post_only: false,
                tif: 3, // FOK
                expiry: None,
                max_fills: TAKER_MATCH_BOUND,
                pricing_v1,
                client_id: None,
                compact_client_id: 0,
            });
            targets.push((spec, client_id, compact_id));
        }

        // Pop the oldest pending cancel BEFORE pushing the new deep batch so
        // steady-state ring depth stays constant at `cancel_delay`.
        let ready_cancel = if self.pending_cancels.len() >= self.cancel_delay {
            self.pending_cancels.pop_front()
        } else {
            None
        };
        self.pending_cancels.push_back(PendingDeepCancel {
            owner: deep_owner,
            targets,
        });
        self.cycle += 1;

        out.push(self.encode_group(&place_a, TransactionType::SpotBatch, maker_a));
        out.push(self.encode_group(&place_b, TransactionType::SpotBatch, maker_b));
        if let Some(cancel) = ready_cancel {
            out.push(self.encode_pending_cancel(&cancel));
        }
        out.push(self.encode_group(&deep_place, TransactionType::SpotBatch, deep_owner));
        out.push(self.encode_group(&take_actions, TransactionType::SpotBatchTake, taker));
    }

    fn encode_pending_cancel(&self, cancel: &PendingDeepCancel) -> EvmTxDescriptor {
        let actions: Vec<WireAction> = cancel
            .targets
            .iter()
            .map(
                |&(spec, client_id, compact_id)| WireAction::CancelClientOrderId {
                    market: spec.market_id(),
                    client_id,
                    compact_client_id: compact_id,
                },
            )
            .collect();
        self.encode_group(&actions, TransactionType::SpotBatch, cancel.owner)
    }

    /// Generate a balanced 3-tx active-only cycle `[place_a, place_b, take]` (net 0 active change)
    /// used only for tiny sub-cycle tails after draining all pending cancels.
    fn next_active_tail(&mut self, count: usize, out: &mut Vec<EvmTxDescriptor>) {
        if count == 0 {
            return;
        }
        let c = self.cycle as usize;
        let maker_a = self.active_makers[(c * 2) % self.active_makers.len()];
        let maker_b = self.active_makers[(c * 2 + 1) % self.active_makers.len()];
        let taker = self.takers[c % self.takers.len()];

        let mut place_a = Vec::with_capacity(self.size);
        let mut place_b = Vec::with_capacity(self.size);
        let mut take_actions = Vec::with_capacity(self.size);

        for lane in 0..self.size {
            let spec = self.sample_market(lane, false);
            let market = spec.market_id();
            let buy = self.rng.below(2) == 0;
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
            let maker_qty = spec.maker_lots();
            let taker_qty = spec.taker_lots();
            let pricing_v1 = spec.is_pricing_v1();

            place_a.push(WireAction::Place {
                market,
                side,
                price: price(1 + self.rng.below(ACTIVE_LEVELS)),
                quantity: maker_qty,
                take: false,
                post_only: true,
                tif: 0,
                expiry: None,
                max_fills: 0,
                pricing_v1,
                client_id: None,
                compact_client_id: 0,
            });
            place_b.push(WireAction::Place {
                market,
                side,
                price: price(1 + self.rng.below(ACTIVE_LEVELS)),
                quantity: maker_qty,
                take: false,
                post_only: true,
                tif: 0,
                expiry: None,
                max_fills: 0,
                pricing_v1,
                client_id: None,
                compact_client_id: 0,
            });
            take_actions.push(WireAction::Place {
                market,
                side: opposite,
                price: price(ACTIVE_LEVELS),
                quantity: taker_qty,
                take: true,
                post_only: false,
                tif: 3,
                expiry: None,
                max_fills: TAKER_MATCH_BOUND,
                pricing_v1,
                client_id: None,
                compact_client_id: 0,
            });
        }
        self.cycle += 1;

        let txs = [
            self.encode_group(&place_a, TransactionType::SpotBatch, maker_a),
            self.encode_group(&place_b, TransactionType::SpotBatch, maker_b),
            self.encode_group(&take_actions, TransactionType::SpotBatchTake, taker),
        ];
        out.extend(txs.into_iter().take(count));
    }

    /// Generate a self-canceling 2-tx deep pair `[deep_place, matching_cancel]` on the same
    /// owner (net 0 active orders, zero orphaned deep placements) for 2-tx sub-cycle tails.
    fn next_deep_pair(&mut self, out: &mut Vec<EvmTxDescriptor>) {
        let c = self.cycle as usize;
        let deep_owner = self.deep_makers[c % self.deep_makers.len()];
        let mut deep_place = Vec::with_capacity(self.size);
        let mut deep_cancel = Vec::with_capacity(self.size);

        for lane in 0..self.size {
            let spec = self.sample_market(lane, false);
            let market = spec.market_id();
            let side = if self.rng.below(2) == 0 {
                Side::Buy
            } else {
                Side::Sell
            };
            let level = RESERVE_OFFSET + self.rng.below(RESERVE_LEVELS);
            let price = if side == Side::Buy {
                MID - level
            } else {
                MID + level
            };
            let (client_id, compact_id) = self.make_client_ids(deep_owner, self.cycle, lane);
            deep_place.push(WireAction::Place {
                market,
                side,
                price,
                quantity: spec.maker_lots(),
                take: false,
                post_only: true,
                tif: 0,
                expiry: None,
                max_fills: 0,
                pricing_v1: spec.is_pricing_v1(),
                client_id: Some(client_id),
                compact_client_id: compact_id,
            });
            deep_cancel.push(WireAction::CancelClientOrderId {
                market,
                client_id,
                compact_client_id: compact_id,
            });
        }
        self.cycle += 1;

        out.push(self.encode_group(&deep_place, TransactionType::SpotBatch, deep_owner));
        out.push(self.encode_group(&deep_cancel, TransactionType::SpotBatch, deep_owner));
    }

    /// Turn this `RollingBook` into a finite stream producing exactly `total_txs` descriptors.
    ///
    /// In decoupled mode (`cancel_delay >= 1`), the stream warms up `W` deep batches, runs
    /// steady-state 5-tx cycles with 5 distinct senders per cycle, and flushes all `W`
    /// pending cancels at wind-down so zero deep orders remain uncanceled. Sub-cycle tails
    /// (`total_txs % 5 != 0`, including short `< 5` partitions) never emit an unpaired deep
    /// placement.
    pub(crate) fn into_stream(mut self, total_txs: usize) -> RollingStream {
        // Clamp delay if the entire partition has fewer than `5 * cancel_delay` txs.
        let max_cycles = total_txs / 5;
        if self.cancel_delay > 0 && max_cycles < self.cancel_delay {
            self.cancel_delay = max_cycles;
        }
        RollingStream {
            book: self,
            remaining: total_txs,
            buffer: VecDeque::new(),
        }
    }
}

/// Exact-length descriptor stream for one [`RollingBook`] partition.
pub(crate) struct RollingStream {
    book: RollingBook,
    remaining: usize,
    buffer: VecDeque<EvmTxDescriptor>,
}

impl RollingStream {
    /// Produce the next `count` descriptors (capped at remaining).
    pub(crate) fn take_chunk(&mut self, count: usize) -> Vec<EvmTxDescriptor> {
        let want = count.min(self.remaining);
        let mut out = Vec::with_capacity(want);
        while out.len() < want {
            if let Some(tx) = self.buffer.pop_front() {
                out.push(tx);
                self.remaining -= 1;
                continue;
            }
            self.refill_buffer();
            if self.buffer.is_empty() {
                break;
            }
        }
        out
    }

    /// Emit a zero-orphan sub-cycle tail (`remaining` in `1..=4`):
    /// - `1` => `[place_a]`
    /// - `2` => `[deep_place, matching_cancel]`
    /// - `3` => `[place_a, place_b, take]`
    /// - `4` => `[place_a, place_b, take]` (leaving `remaining == 1` for the next refill)
    fn emit_balanced_tail(&mut self) {
        let mut batch = Vec::with_capacity(3);
        if self.remaining == 2 {
            self.book.next_deep_pair(&mut batch);
        } else {
            let tail = self.remaining.min(3);
            self.book.next_active_tail(tail, &mut batch);
        }
        self.buffer.extend(batch);
    }

    fn refill_buffer(&mut self) {
        if self.remaining == 0 {
            return;
        }
        if self.book.cancel_delay == 0 {
            if self.remaining >= 5 {
                let cycle = self.book.next_cycle(false);
                self.buffer.extend(cycle);
            } else {
                self.emit_balanced_tail();
            }
            return;
        }

        let pending = self.book.pending_cancels.len();
        let next_cycle_len = if pending >= self.book.cancel_delay {
            5
        } else {
            4
        };
        let next_pending_after = (pending + 1).min(self.book.cancel_delay);

        // Emit another cycle only if we still have room to drain all pending cancels afterward.
        if self.remaining >= next_cycle_len + next_pending_after {
            let mut batch = Vec::with_capacity(5);
            self.book.next_decoupled_cycle(&mut batch);
            self.buffer.extend(batch);
        } else if let Some(cancel) = self.book.pending_cancels.pop_front() {
            self.buffer
                .push_back(self.book.encode_pending_cancel(&cancel));
        } else {
            self.emit_balanced_tail();
        }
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

/// Encode a single post-only V2 seed placement for a pricing-v1 market.
pub(crate) fn encode_seed_v1_place(
    spec: MarketSpec,
    side: Side,
    price: u64,
    sender: Address,
) -> EvmTxDescriptor {
    let action = WireAction::Place {
        market: spec.market_id(),
        side,
        price,
        quantity: spec.maker_lots(),
        take: false,
        post_only: true,
        tif: 0,
        expiry: None,
        max_fills: 0,
        pricing_v1: spec.is_pricing_v1(),
        client_id: None,
        compact_client_id: 0,
    };
    let (input, gas_limit) = encode_dxa2(&[action]);
    descriptor(sender, input, gas_limit, TransactionType::SpotBatch)
}

/// Encode a batch of post-only V2 seed placements (for fast multi-market setup).
pub(crate) fn encode_seed_v2_batch(
    entries: &[(MarketSpec, Side, u64)],
    sender: Address,
) -> EvmTxDescriptor {
    let actions: Vec<WireAction> = entries
        .iter()
        .map(|&(spec, side, price)| WireAction::Place {
            market: spec.market_id(),
            side,
            price,
            quantity: spec.maker_lots(),
            take: false,
            post_only: true,
            tif: 0,
            expiry: None,
            max_fills: 0,
            pricing_v1: spec.is_pricing_v1(),
            client_id: None,
            compact_client_id: 0,
        })
        .collect();
    let (input, gas_limit) = encode_dxa2(&actions);
    descriptor(sender, input, gas_limit, TransactionType::SpotBatch)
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

    fn into_wire(self, market: B256, rolling: bool) -> WireAction {
        match self {
            Self::Place {
                side,
                price,
                take,
                client_id,
            } => {
                let post_only = rolling && !take;
                let tif = if rolling && take { 3 } else { 0 };
                let quantity = if take { TAKER_LOTS } else { MAKER_LOTS };
                let max_fills = if take {
                    TAKER_MATCH_BOUND
                } else if post_only {
                    0
                } else {
                    MAKER_LOTS as u16
                };
                WireAction::Place {
                    market,
                    side,
                    price,
                    quantity,
                    take,
                    post_only,
                    tif,
                    expiry: None,
                    max_fills,
                    pricing_v1: false,
                    client_id,
                    compact_client_id: 0,
                }
            }
            Self::Cancel(order_id) => WireAction::CancelOrderId {
                market,
                order_id,
                compact_order_id: 0,
            },
        }
    }
}

fn encode_batch(actions: &[(B256, Action)], rolling: bool) -> (Bytes, u64) {
    let wire_actions: Vec<WireAction> = actions
        .iter()
        .map(|&(market, action)| action.into_wire(market, rolling))
        .collect();
    encode_dxa2(&wire_actions)
}

#[allow(dead_code)]
fn action_precharge(action: Action, rolling: bool) -> u64 {
    wire_action_precharge(action.into_wire(B256::ZERO, rolling))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::generators::judged_mix::derived_address;
    use crate::generators::orderbook_wire::{
        DXA3_FLAG_COMPACT_LOG, DecodedDxa3Action, abi_unwrap_v2, decode_dxa3_wire,
    };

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
        "111111111111111111111111010000000000000000000000000003de0000000000000002000000000000000000030003",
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
            (&actions[..], MIXED_WIRE, 253592),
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
                        let bound = if take { 3 } else { 1 };
                        assert_eq!(&wire[84..88], &[0, bound, 0, bound]);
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
        assert_eq!(available(&take), 156_720);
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
        let (radix, storage, logs) = (576 * size, 499 * size, 6_272 * size);
        assert!(radix <= 2_048 && storage <= 4_096 && logs <= 32_768);
        assert!(radix + 576 > 2_048);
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
                assert_eq!(&t[68..76], &2u64.to_be_bytes());
                assert_eq!(&t[84..88], &[0, 3, 0, 3]);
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

    #[test]
    fn market_specs_scales_to_32_plus_distinct_markets_and_preserves_legacy_3() {
        let legacy = market_specs(3).unwrap();
        assert_eq!(legacy.len(), 3);
        assert_eq!(
            legacy.iter().map(|m| m.weight).collect::<Vec<_>>(),
            vec![40, 35, 25]
        );
        assert!(legacy.iter().all(|m| m.pricing_version == 0));

        let wide = market_specs(32).unwrap();
        assert_eq!(wide.len(), 32);
        let ids: HashSet<B256> = wide.iter().map(MarketSpec::market_id).collect();
        assert_eq!(ids.len(), 32, "all 32 markets must have unique IDs");
        assert!(wide[..3].iter().all(|m| m.pricing_version == 0));
        assert!(
            wide[3..]
                .iter()
                .all(|m| m.pricing_version == 1 && m.denominator >= 1)
        );
        assert!(market_specs(0).is_err());
        assert!(market_specs(257).is_err());
    }

    #[test]
    fn decoupled_rolling_stream_has_distinct_senders_bounded_orders_and_zero_exhaustion() {
        // 16 markets, batch=128, 32 senders per partition (25 makers, 7 takers), DXA3 wire.
        let size = 128usize;
        let specs = market_specs(16).unwrap();
        RollingBook::validate_scaled(size, 16, 16, DEFAULT_CANCEL_DELAY, 16).unwrap();
        let addresses: Vec<_> = (0..32)
            .map(|i| derived_address("decoupled-part", i))
            .collect();
        let part_actors = actors_scaled(&addresses).unwrap();
        let nonces: HashMap<_, _> = addresses.into_iter().map(|a| (a, 10)).collect();
        let book = RollingBook::new_scaled(
            part_actors,
            nonces,
            vec![specs[3]], // v1 market
            RollingBookConfig {
                batch_size: size,
                wire: OrderBookWire::Dxa3,
                cancel_delay: DEFAULT_CANCEL_DELAY,
                partition_id: 3,
            },
        )
        .unwrap();
        assert_eq!(book.cancel_delay(), DEFAULT_CANCEL_DELAY);

        // Run 400 cycles = 2,000 txs = 256,000 actions (8x the per-market cap).
        let total_txs = 2_000usize;
        let mut stream = book.into_stream(total_txs);
        let mut txs = Vec::with_capacity(total_txs);
        while txs.len() < total_txs {
            let chunk = stream.take_chunk(64);
            assert!(!chunk.is_empty());
            txs.extend(chunk);
        }
        assert_eq!(txs.len(), total_txs);

        // Verify steady-state 5-tx cycles have 5 distinct senders, every cancel matches
        // a previously placed deep order from the SAME sender, and live deep orders
        // stay strictly bounded <= cancel_delay * size.
        let mut live_deep: HashSet<(Address, B256, u64)> = HashSet::new();
        let mut peak_deep = 0usize;
        let mut total_cancels = 0usize;
        let mut total_places = 0usize;
        let mut total_takes = 0usize;

        for tx in &txs {
            let wire = abi_unwrap_v2(&tx.input).unwrap();
            let decoded = decode_dxa3_wire(wire).unwrap();
            assert_eq!(decoded.flags, DXA3_FLAG_COMPACT_LOG);
            assert_eq!(decoded.actions.len(), size);
            for action in decoded.actions {
                match action {
                    DecodedDxa3Action::Place {
                        market_idx,
                        client_id,
                        qty,
                        max_fills,
                        ..
                    } => {
                        if tx.method == TransactionType::SpotBatchTake {
                            assert_eq!((qty, max_fills), (2, 3));
                            total_takes += 1;
                        } else {
                            assert_eq!((qty, max_fills), (1, 0));
                            total_places += 1;
                            if client_id != 0 {
                                let market = decoded.market_table[usize::from(market_idx)];
                                assert!(
                                    live_deep.insert((tx.sender, market, client_id)),
                                    "duplicate deep client_id"
                                );
                                peak_deep = peak_deep.max(live_deep.len());
                            }
                        }
                    }
                    DecodedDxa3Action::CancelByClientOrderId {
                        market_idx,
                        client_id,
                    } => {
                        let market = decoded.market_table[usize::from(market_idx)];
                        assert!(
                            live_deep.remove(&(tx.sender, market, client_id)),
                            "cancel targeted unknown or wrong-owner client_id"
                        );
                        total_cancels += 1;
                    }
                    DecodedDxa3Action::CancelByOrderId { .. }
                    | DecodedDxa3Action::CancelReplace { .. } => {
                        panic!("rolling book uses Place and CancelByClientOrderId");
                    }
                }
            }
        }

        // Check distinct senders in every steady-state 5-tx window after 4*4=16 warmup txs.
        let steady_start = 4 * DEFAULT_CANCEL_DELAY;
        let steady_end = total_txs - DEFAULT_CANCEL_DELAY;
        for cycle_txs in txs[steady_start..steady_end].as_chunks::<5>().0 {
            let unique: HashSet<Address> = cycle_txs.iter().map(|t| t.sender).collect();
            assert_eq!(
                unique.len(),
                5,
                "every decoupled 5-tx cycle must use 5 distinct senders"
            );
        }

        assert!(
            live_deep.is_empty(),
            "wind-down must cancel every remaining deep order, left {}",
            live_deep.len()
        );
        assert_eq!(peak_deep, DEFAULT_CANCEL_DELAY * size);
        assert!(peak_deep < MAX_ACTIVE_ORDERS_PER_MARKET);
        assert_eq!(total_cancels, (total_txs / 5) * size);
        assert_eq!(total_takes, (total_txs / 5) * size);
        assert_eq!(total_places, (total_txs / 5) * 3 * size);
    }

    #[test]
    fn decoupled_stream_handles_non_multiple_of_five_lengths_exactly() {
        let specs = market_specs(16).unwrap();
        let addresses: Vec<_> = (0..20).map(|i| derived_address("tail-part", i)).collect();
        let part_actors = actors_scaled(&addresses).unwrap();
        let nonces: HashMap<_, _> = addresses.into_iter().map(|a| (a, 0)).collect();
        for total in [1usize, 2, 3, 4, 5, 19, 20, 21, 22, 23, 24, 25, 103] {
            let book = RollingBook::new_scaled(
                part_actors.clone(),
                nonces.clone(),
                vec![specs[0]],
                RollingBookConfig {
                    batch_size: 4,
                    wire: OrderBookWire::Dxa2,
                    cancel_delay: 4,
                    partition_id: 0,
                },
            )
            .unwrap();
            let mut stream = book.into_stream(total);
            let txs = stream.take_chunk(total + 10);
            assert_eq!(txs.len(), total, "exact length for total={total}");
        }
    }

    #[test]
    fn compact_client_ids_mix_full_64bit_nonce_entropy_without_collisions() {
        let mut across_epochs = HashSet::new();
        for nonce in [
            0u64,
            1,
            65_536,
            65_537,
            1 << 32,
            (1 << 32) + 65_536,
            1 << 48,
            u64::MAX,
        ] {
            let id = compact_client_id(nonce, 0, 7, 3);
            assert_ne!(id, 0);
            assert!(
                across_epochs.insert(id),
                "compact client id collided at initial nonce {nonce}"
            );
        }

        let mut within_run = HashSet::new();
        for cycle in 0..200u64 {
            for lane in 0..128usize {
                let id = compact_client_id(0x1234_5678_9abc_def0, 5, cycle, lane);
                assert_ne!(id, 0);
                assert!(within_run.insert(id));
            }
        }
    }

    #[test]
    fn planned_rolling_counts_match_emitted_actions_for_all_short_and_long_lengths() {
        let specs = market_specs(4).unwrap();
        let addresses: Vec<_> = (0..24).map(|i| derived_address("count-test", i)).collect();
        let part_actors = actors_scaled(&addresses).unwrap();
        let nonces: HashMap<_, _> = addresses.into_iter().map(|a| (a, 5)).collect();

        for delay in [0usize, 1, 2, 4] {
            for total in 1..=35usize {
                let book = RollingBook::new_scaled(
                    part_actors.clone(),
                    nonces.clone(),
                    vec![specs[0]],
                    RollingBookConfig {
                        batch_size: 2,
                        wire: OrderBookWire::Dxa3,
                        cancel_delay: delay,
                        partition_id: 0,
                    },
                )
                .unwrap();
                let actual_delay = book.cancel_delay();
                let expected = planned_rolling_tx_counts(total, actual_delay);
                assert_eq!(expected.total(), total);

                let mut stream = book.into_stream(total);
                let txs = stream.take_chunk(total + 5);
                assert_eq!(txs.len(), total);

                let mut place_txs = 0usize;
                let mut cancel_txs = 0usize;
                let mut take_txs = 0usize;
                let mut live_deep: HashSet<(Address, B256, u64)> = HashSet::new();
                for tx in txs {
                    let wire = abi_unwrap_v2(&tx.input).unwrap();
                    let decoded = decode_dxa3_wire(wire).unwrap();
                    match decoded.actions[0] {
                        DecodedDxa3Action::CancelByClientOrderId { .. } => cancel_txs += 1,
                        DecodedDxa3Action::Place { .. } => {
                            if tx.method == TransactionType::SpotBatchTake {
                                take_txs += 1;
                            } else {
                                place_txs += 1;
                            }
                        }
                        other => panic!("unexpected action {other:?}"),
                    }
                    for action in decoded.actions {
                        match action {
                            DecodedDxa3Action::Place {
                                market_idx,
                                client_id,
                                ..
                            } if tx.method != TransactionType::SpotBatchTake && client_id != 0 => {
                                let market = decoded.market_table[usize::from(market_idx)];
                                assert!(
                                    live_deep.insert((tx.sender, market, client_id)),
                                    "duplicate deep client_id for delay={delay}, total={total}"
                                );
                            }
                            DecodedDxa3Action::CancelByClientOrderId {
                                market_idx,
                                client_id,
                            } => {
                                let market = decoded.market_table[usize::from(market_idx)];
                                assert!(
                                    live_deep.remove(&(tx.sender, market, client_id)),
                                    "cancel targeted missing deep order for delay={delay}, total={total}"
                                );
                            }
                            _ => {}
                        }
                    }
                }
                assert!(
                    live_deep.is_empty(),
                    "orphaned {} deep orders for delay={delay}, total={total}",
                    live_deep.len()
                );
                assert_eq!(
                    PlannedRollingCounts {
                        place_txs,
                        cancel_txs,
                        take_txs,
                    },
                    expected,
                    "mismatch for delay={delay}, total={total}"
                );
            }
        }
    }

    #[test]
    fn weighted_three_markets_keep_40_35_25_distribution_and_honest_capacity_bounds() {
        let specs = market_specs(3).unwrap();
        let ids: Vec<B256> = specs.iter().map(MarketSpec::market_id).collect();
        for partitions in [1usize, 2, 3, 8] {
            let assigned = assign_partition_specs(&specs, partitions);
            assert_eq!(assigned.len(), partitions);
            assert_eq!(max_partitions_per_market(&assigned), partitions);
            // Weighted 3-market assignment preserves all 3 weighted markets on every partition.
            let addresses: Vec<_> = (0..400).map(|i| derived_address("w3", i)).collect();
            let all_actors = actors_scaled(&addresses).unwrap();
            let nonces: HashMap<_, _> = addresses.into_iter().map(|a| (a, 0)).collect();
            let mut counts = [0usize; 3];
            for (p, p_specs) in assigned.iter().enumerate() {
                let p_makers: Vec<_> = all_actors
                    .makers
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i % partitions == p)
                    .map(|(_, &a)| a)
                    .collect();
                let p_takers: Vec<_> = all_actors
                    .takers
                    .iter()
                    .enumerate()
                    .filter(|(i, _)| i % partitions == p)
                    .map(|(_, &a)| a)
                    .collect();
                let p_actors = Actors {
                    general: vec![],
                    makers: p_makers,
                    takers: p_takers,
                    recipients: vec![],
                    spenders: vec![],
                };
                let mut book = RollingBook::new_scaled(
                    p_actors,
                    nonces.clone(),
                    p_specs.clone(),
                    RollingBookConfig {
                        batch_size: 4,
                        wire: OrderBookWire::Dxa3,
                        cancel_delay: 4,
                        partition_id: p as u16,
                    },
                )
                .unwrap();
                for _ in 0..200 {
                    let tx = &book.next_cycle(false)[0];
                    let decoded = decode_dxa3_wire(abi_unwrap_v2(&tx.input).unwrap()).unwrap();
                    for action in decoded.actions {
                        if let DecodedDxa3Action::Place { market_idx, .. } = action {
                            let m = decoded.market_table[usize::from(market_idx)];
                            let pos = ids.iter().position(|&id| id == m).unwrap();
                            counts[pos] += 1;
                        }
                    }
                }
            }
            let total: usize = counts.iter().sum();
            let shares: Vec<f64> = counts.iter().map(|&c| c as f64 / total as f64).collect();
            assert!(
                (shares[0] - 0.40).abs() < 0.05
                    && (shares[1] - 0.35).abs() < 0.05
                    && (shares[2] - 0.25).abs() < 0.05,
                "partitions={partitions} drifted from 40/35/25: shares={shares:?}"
            );
        }

        // Overloaded weighted 3-market run with 16 partitions, 320 makers (20/part, deep_cap=6),
        // rpc_batch=16 (active_skew_cap=8 => 16 active batches/part), batch=128 MUST be rejected:
        // 2*256 + 16*(6 + 16)*128 = 45,568 > 32,768.
        let part_specs_16 = assign_partition_specs(&specs, 16);
        let part_makers_16 = vec![20usize; 16];
        let part_delays_16 = vec![4usize; 16];
        assert!(
            RollingBook::validate_partitioned(
                128,
                3,
                &part_specs_16,
                &part_makers_16,
                &part_delays_16,
                16
            )
            .is_err()
        );
        // Same 16 partitions with batch=64 fits cleanly:
        // 2*128 + 16*(6 + 16)*64 = 22,784 <= 32,768.
        assert!(
            RollingBook::validate_partitioned(
                64,
                3,
                &part_specs_16,
                &part_makers_16,
                &part_delays_16,
                16
            )
            .is_ok()
        );
        // Larger rpc_batch_size increases worst-case in-flight skew and must reject when over cap:
        // 16*(6 + 2*(4 + 16))*64 = 16*46*64 = 47,104 > 32,768.
        assert!(
            RollingBook::validate_partitioned(
                64,
                3,
                &part_specs_16,
                &part_makers_16,
                &part_delays_16,
                64
            )
            .is_err()
        );
    }
}
