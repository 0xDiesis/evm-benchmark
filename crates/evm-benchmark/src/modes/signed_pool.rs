//! Bounded signing for sustained order-book runs. Ownership moves to one
//! worker per transaction or per disjoint partition. The schedule index and
//! transaction move together.
use crate::types::SignedTxWithMetadata;
use anyhow::{Context, Result, ensure};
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

    /// Keep bounded signed chunks queued in a background thread. Dropping the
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
    /// bounded lookahead buffering (`4` chunks) so workers never stall on chunk boundaries.
    pub(super) async fn rolling_strided(
        total: usize,
        chunk_size: usize,
        worker_idx: u32,
        worker_count: u32,
        batch_group: u32,
        mut sign: impl FnMut(usize) -> Result<Chunk> + Send + 'static,
    ) -> Result<Self> {
        ensure!(chunk_size > 0 && total > 0, "empty order-book schedule");
        ensure!(
            worker_count > 0 && worker_idx < worker_count && batch_group > 0,
            "invalid worker partition schedule"
        );
        let (sender, mut queued) = mpsc::channel(4);
        tokio::task::spawn_blocking(move || {
            for start in (0..total).step_by(chunk_size) {
                if sender.is_closed() {
                    break;
                }
                let count = (total - start).min(chunk_size);
                let chunk = sign(count).and_then(|chunk| {
                    ensure!(chunk.len() == count, "incomplete order-book signing chunk");
                    Ok(chunk)
                });
                let failed = chunk.is_err();
                if sender.blocking_send(chunk).is_err() || failed {
                    break;
                }
            }
        });
        let first = queued
            .recv()
            .await
            .context("signer stopped before first chunk")??;
        Ok(Self {
            inner: ScheduleIndex::Strided {
                remaining: total,
                current: first.into_iter(),
                queued: Some(queued),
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
                let batch_num = local / *batch_group;
                let in_batch = local % *batch_group;
                let global_idx = batch_num
                    .checked_mul(*worker_count)
                    .and_then(|v| v.checked_add(*worker_idx))
                    .and_then(|v| v.checked_mul(*batch_group))
                    .and_then(|v| v.checked_add(in_batch))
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
}
