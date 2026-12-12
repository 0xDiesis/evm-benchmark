//! Bounded signing for sustained order-book runs. Ownership moves to one
//! worker per transaction or per disjoint partition. The schedule index and
//! transaction move together.
use crate::types::SignedTxWithMetadata;
use anyhow::{Context, Result, ensure};
use std::time::Duration;
use tokio::sync::mpsc;

type Chunk = Vec<SignedTxWithMetadata>;

enum ScheduleIndex {
    /// Explicit global schedule indices paired with each pre-signed transaction.
    Explicit(std::vec::IntoIter<(u32, SignedTxWithMetadata)>),
    /// Deterministic strided schedule computed locally per worker partition with zero contention.
    Strided {
        current: std::vec::IntoIter<SignedTxWithMetadata>,
        queued: Option<mpsc::Receiver<Result<Chunk>>>,
        local_idx: u32,
        worker_idx: u32,
        worker_count: u32,
        batch_group: u32,
        remaining: usize,
    },
}

/// Exact number of transactions owned by `worker_idx` out of `total` under the
/// strided batch schedule `(batch_num * worker_count + worker_idx) * batch_group + in_batch`.
pub(super) fn partition_tx_count(
    total: usize,
    worker_count: usize,
    worker_idx: usize,
    batch_group: usize,
) -> usize {
    if worker_count == 0 || worker_idx >= worker_count || batch_group == 0 {
        return 0;
    }
    let round = worker_count.saturating_mul(batch_group);
    if round == 0 {
        return 0;
    }
    let full_rounds = total / round;
    let rem = total % round;
    let start = worker_idx.saturating_mul(batch_group);
    let extra = rem.saturating_sub(start).min(batch_group);
    full_rounds
        .saturating_mul(batch_group)
        .saturating_add(extra)
}

fn strided_global_index(
    local: u32,
    worker_idx: u32,
    worker_count: u32,
    batch_group: u32,
) -> Option<u32> {
    let batch_num = local / batch_group;
    let in_batch = local % batch_group;
    batch_num
        .checked_mul(worker_count)?
        .checked_add(worker_idx)?
        .checked_mul(batch_group)?
        .checked_add(in_batch)
}

pub(super) struct SignedPool {
    inner: ScheduleIndex,
}

impl SignedPool {
    #[cfg_attr(not(test), allow(dead_code))]
    pub(super) fn ready(pool: Chunk) -> Self {
        let remaining = pool.len();
        Self {
            inner: ScheduleIndex::Strided {
                current: pool.into_iter(),
                queued: None,
                local_idx: 0,
                worker_idx: 0,
                worker_count: 1,
                batch_group: 1,
                remaining,
            },
        }
    }

    /// Create an owned per-worker pool with explicit global schedule indices.
    pub(super) fn ready_indexed(pool: Vec<(u32, SignedTxWithMetadata)>) -> Self {
        Self {
            inner: ScheduleIndex::Explicit(pool.into_iter()),
        }
    }

    /// Keep bounded signed chunks queued in a background task. Dropping the
    /// receiver stops the producer on early exit.
    #[allow(dead_code)]
    pub(super) async fn rolling(
        total: usize,
        chunk_size: usize,
        sign: impl FnMut(usize) -> Result<Chunk> + Send + 'static,
    ) -> Result<Self> {
        Self::rolling_strided(total, chunk_size, 0, 1, 1, sign).await
    }

    /// Per-partition rolling signer with deterministic global schedule indices and
    /// bounded lookahead buffering (`4` chunks).
    ///
    /// Signs the initial chunk in a single short `spawn_blocking` call, then runs an
    /// async refill task that awaits channel capacity (`sender.reserve().await`) BEFORE
    /// entering `spawn_blocking` per chunk so no blocking thread is ever held while
    /// waiting on a consumer — preventing blocking-pool exhaustion and deadlocks at
    /// arbitrary partition counts.
    pub(super) async fn rolling_strided<F>(
        total: usize,
        chunk_size: usize,
        worker_idx: u32,
        worker_count: u32,
        batch_group: u32,
        sign: F,
    ) -> Result<Self>
    where
        F: FnMut(usize) -> Result<Chunk> + Send + 'static,
    {
        ensure!(chunk_size > 0 && total > 0, "empty order-book schedule");
        ensure!(
            worker_count > 0 && worker_idx < worker_count && batch_group > 0,
            "invalid worker partition schedule"
        );
        let first_count = total.min(chunk_size);
        let (first, sign) = tokio::task::spawn_blocking(move || -> Result<(Chunk, F)> {
            let mut sign = sign;
            let chunk = sign(first_count)?;
            ensure!(
                chunk.len() == first_count,
                "incomplete order-book signing chunk"
            );
            Ok((chunk, sign))
        })
        .await
        .context("order-book signer task panicked")??;

        let queued = if first_count < total {
            let (sender, rx) = mpsc::channel(4);
            tokio::spawn(async move {
                let mut produced = first_count;
                let mut sign_opt = Some(sign);
                while produced < total {
                    // Hold zero blocking threads while waiting for consumer headroom.
                    let Ok(permit) = sender.reserve().await else {
                        break;
                    };
                    let count = (total - produced).min(chunk_size);
                    let mut f = sign_opt.take().expect("signer available");
                    let signed = tokio::task::spawn_blocking(move || {
                        let res = f(count).and_then(|chunk| {
                            ensure!(chunk.len() == count, "incomplete order-book signing chunk");
                            Ok(chunk)
                        });
                        (res, f)
                    })
                    .await;
                    match signed {
                        Ok((Ok(chunk), f)) => {
                            sign_opt = Some(f);
                            produced += count;
                            permit.send(Ok(chunk));
                        }
                        Ok((Err(err), _)) => {
                            permit.send(Err(err));
                            break;
                        }
                        Err(join_err) => {
                            permit.send(Err(anyhow::anyhow!(
                                "order-book signer task panicked: {join_err}"
                            )));
                            break;
                        }
                    }
                }
            });
            Some(rx)
        } else {
            None
        };

        Ok(Self {
            inner: ScheduleIndex::Strided {
                remaining: total,
                current: first.into_iter(),
                queued,
                local_idx: 0,
                worker_idx,
                worker_count,
                batch_group,
            },
        })
    }

    pub(super) async fn next(&mut self) -> Result<Option<(u32, SignedTxWithMetadata)>> {
        match &mut self.inner {
            ScheduleIndex::Explicit(iter) => Ok(iter.next()),
            ScheduleIndex::Strided {
                current,
                queued,
                local_idx,
                worker_idx,
                worker_count,
                batch_group,
                remaining,
            } => {
                if *remaining == 0 {
                    return Ok(None);
                }
                if current.len() == 0 {
                    let rx = queued.as_mut().context("unexpected end of signed pool")?;
                    *current = rx
                        .recv()
                        .await
                        .context("order-book signer stopped early")??
                        .into_iter();
                }
                let local = *local_idx;
                let global_idx =
                    strided_global_index(local, *worker_idx, *worker_count, *batch_group)
                        .context("schedule index overflow")?;
                *local_idx = local.checked_add(1).context("schedule index overflow")?;
                *remaining -= 1;
                Ok(Some((
                    global_idx,
                    current.next().context("empty signing chunk")?,
                )))
            }
        }
    }

    /// Pop up to `max_batch` scheduled transactions from this pool in order.
    pub(super) async fn next_batch(
        &mut self,
        max_batch: usize,
    ) -> Result<Vec<(u32, SignedTxWithMetadata)>> {
        let want = max_batch.max(1);
        let mut batch = Vec::with_capacity(want);
        while batch.len() < want {
            match self.next().await? {
                Some(item) => batch.push(item),
                None => break,
            }
        }
        Ok(batch)
    }

    /// Count how many unconsumed scheduled transactions in this pool still fall
    /// strictly inside `duration` at `target_tps` without blocking on background signing.
    pub(super) fn remaining_in_window(
        &self,
        duration: Duration,
        target_tps: f64,
        offset_fn: fn(u32, f64) -> Duration,
    ) -> u32 {
        match &self.inner {
            ScheduleIndex::Explicit(iter) => iter
                .as_slice()
                .iter()
                .take_while(|(idx, _)| offset_fn(*idx, target_tps) < duration)
                .count()
                .min(u32::MAX as usize) as u32,
            ScheduleIndex::Strided {
                local_idx,
                worker_idx,
                worker_count,
                batch_group,
                remaining,
                ..
            } => {
                if *remaining == 0 {
                    return 0;
                }
                // `strided_global_index` is strictly monotonic in `local`, so binary search
                // finds the exact count of remaining items with `offset < duration` in O(log N).
                let start = *local_idx as usize;
                let mut lo = 0usize;
                let mut hi = *remaining;
                while lo < hi {
                    let mid = lo + (hi - lo) / 2;
                    let in_window = u32::try_from(start + mid)
                        .ok()
                        .and_then(|local| {
                            strided_global_index(local, *worker_idx, *worker_count, *batch_group)
                        })
                        .is_some_and(|global| offset_fn(global, target_tps) < duration);
                    if in_window {
                        lo = mid + 1;
                    } else {
                        hi = mid;
                    }
                }
                lo.min(u32::MAX as usize) as u32
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TransactionType;
    use alloy_primitives::{Address, B256};
    use std::collections::BTreeSet;
    use std::time::Instant;

    fn tx(nonce: u64) -> SignedTxWithMetadata {
        SignedTxWithMetadata {
            hash: B256::ZERO,
            encoded: vec![],
            sender: Address::ZERO,
            gas_limit: 1,
            nonce,
            method: TransactionType::SpotBatch,
            submit_time: Instant::now(),
        }
    }

    #[tokio::test]
    async fn chunks_keep_indices_and_report_signing_failures() {
        let mut nonce = 0;
        let mut pool = SignedPool::rolling(103, 7, move |count| {
            Ok((0..count)
                .map(|_| {
                    nonce += 1;
                    tx(nonce)
                })
                .collect())
        })
        .await
        .unwrap();
        for i in 0..103 {
            let (index, tx) = pool.next().await.unwrap().unwrap();
            assert_eq!(index, i);
            assert_eq!(tx.nonce, u64::from(i) + 1);
        }
        assert!(pool.next().await.unwrap().is_none());
        let mut pool = SignedPool::rolling(3, 2, |count| {
            ensure!(count == 2, "failed signing");
            Ok(vec![tx(1), tx(2)])
        })
        .await
        .unwrap();
        for _ in 0..2 {
            assert!(pool.next().await.unwrap().is_some());
        }
        assert!(pool.next().await.is_err());
    }

    #[tokio::test]
    async fn strided_partitions_cover_every_global_index_once_without_gaps() {
        for (total, workers, batch_group) in [(50, 4, 16), (103, 7, 1), (1000, 16, 16), (3, 4, 1)] {
            let mut seen = BTreeSet::new();
            for w in 0..workers {
                let count = partition_tx_count(total, workers, w, batch_group);
                if count == 0 {
                    continue;
                }
                let mut pool = SignedPool::rolling_strided(
                    count,
                    7,
                    w as u32,
                    workers as u32,
                    batch_group as u32,
                    |n| Ok((0..n).map(|i| tx(i as u64)).collect()),
                )
                .await
                .unwrap();
                let mut got = 0;
                loop {
                    let batch = pool.next_batch(batch_group).await.unwrap();
                    if batch.is_empty() {
                        break;
                    }
                    for (idx, _) in batch {
                        assert!(seen.insert(idx), "duplicate global index {idx}");
                        got += 1;
                    }
                }
                assert_eq!(got, count);
            }
            assert_eq!(seen.len(), total);
            assert_eq!(
                seen.into_iter().collect::<Vec<_>>(),
                (0..total as u32).collect::<Vec<_>>()
            );
        }
    }

    #[test]
    fn high_partition_count_does_not_deadlock_small_tokio_blocking_pool() {
        // Deliberately constrain Tokio's blocking pool to 2 threads while creating
        // 32 multi-chunk rolling partitions concurrently. Long-lived blocking loops
        // parked on `blocking_send` would immediately deadlock here.
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .max_blocking_threads(2)
            .enable_time()
            .build()
            .unwrap();

        rt.block_on(async {
            let fut = async {
                let mut init = Vec::new();
                for w in 0..32u32 {
                    init.push(SignedPool::rolling_strided(40, 4, w, 32, 4, |n| {
                        Ok((0..n).map(|i| tx(i as u64)).collect())
                    }));
                }
                let mut pools = futures::future::try_join_all(init).await.unwrap();
                assert_eq!(pools.len(), 32);
                for pool in &mut pools {
                    let mut count = 0usize;
                    while pool.next().await.unwrap().is_some() {
                        count += 1;
                    }
                    assert_eq!(count, 40);
                }
            };
            tokio::time::timeout(Duration::from_secs(5), fut)
                .await
                .expect("32 partitions must complete without deadlocking 2 blocking threads");
        });
    }
}
