//! Bounded signing for sustained order-book runs. Ownership moves to one
//! worker per transaction. The schedule index and transaction move together.
use crate::types::SignedTxWithMetadata;
use anyhow::{Context, Result, ensure};
use tokio::sync::mpsc;

type Chunk = Vec<SignedTxWithMetadata>;

pub(super) struct SignedPool {
    current: std::vec::IntoIter<SignedTxWithMetadata>,
    queued: Option<mpsc::Receiver<Result<Chunk>>>,
    index: u32,
    remaining: usize,
}

impl SignedPool {
    pub(super) fn ready(pool: Chunk) -> Self {
        Self {
            remaining: pool.len(),
            current: pool.into_iter(),
            queued: None,
            index: 0,
        }
    }

    /// Keep at most two signed chunks queued, plus one in use and one
    /// being signed. Dropping the receiver stops the producer on early exit.
    pub(super) async fn rolling(
        total: usize,
        chunk_size: usize,
        mut sign: impl FnMut(usize) -> Result<Chunk> + Send + 'static,
    ) -> Result<Self> {
        ensure!(chunk_size > 0 && total > 0, "empty order-book schedule");
        let (sender, mut queued) = mpsc::channel(2);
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
            remaining: total,
            current: first.into_iter(),
            queued: Some(queued),
            index: 0,
        })
    }

    pub(super) async fn next(&mut self) -> Result<Option<(u32, SignedTxWithMetadata)>> {
        if self.remaining == 0 {
            return Ok(None);
        }
        if self.current.len() == 0 {
            let queued = self
                .queued
                .as_mut()
                .context("unexpected end of signed pool")?;
            self.current = queued
                .recv()
                .await
                .context("order-book signer stopped early")??
                .into_iter();
        }
        let index = self.index;
        self.index = self
            .index
            .checked_add(1)
            .context("schedule index overflow")?;
        self.remaining -= 1;
        Ok(Some((
            index,
            self.current.next().context("empty signing chunk")?,
        )))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::TransactionType;
    use alloy_primitives::{Address, B256};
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
}
