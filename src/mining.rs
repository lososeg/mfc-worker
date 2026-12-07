use std::{
    num::NonZeroUsize,
    ops::RangeInclusive,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

use mfc_pool_protocol::pow::{Hash, hash_nonce};
use tokio::{
    sync::mpsc,
    task::{JoinError, JoinHandle},
};

const BATCH_SIZE: usize = 4096;

pub struct MiningJob {
    pub id: u64,
    pub shares: mpsc::Receiver<u64>,
    stopped: Arc<AtomicBool>,
    started_at: Instant,
    lanes: Vec<JoinHandle<u64>>,
}

pub(crate) struct Measurements {
    pub hashes: u64,
    pub elapsed: Duration,
}

impl MiningJob {
    pub fn start(
        id: u64,
        pre_hash: Hash,
        share_target: Hash,
        range: RangeInclusive<u64>,
        threads: NonZeroUsize,
        started_at: Instant,
    ) -> Self {
        let (send, shares) = mpsc::channel(64);
        let stopped = Arc::new(AtomicBool::new(false));
        let mut lanes = Vec::new();

        for index in 0..threads.get() {
            let Some(start) = range.start().checked_add(index as u64) else {
                break;
            };
            if start > *range.end() {
                break;
            }
            let end = *range.end();
            let stride = threads.get() as u64;
            let send = send.clone();
            let stopped = stopped.clone();
            lanes.push(tokio::task::spawn_blocking(move || {
                search(&pre_hash, &share_target, start..=end, stride, &stopped, &send)
            }));
        }

        Self {
            id,
            shares,
            stopped,
            started_at,
            lanes,
        }
    }

    pub(crate) async fn finish(mut self) -> Result<Measurements, JoinError> {
        self.stop();
        let mut hashes = 0_u64;
        for lane in std::mem::take(&mut self.lanes) {
            hashes = hashes.saturating_add(lane.await?);
        }
        Ok(Measurements {
            hashes,
            elapsed: self.started_at.elapsed(),
        })
    }

    fn stop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        // Closing the receiver also wakes threads blocked while sending a share.
        self.shares.close();
    }
}

impl Drop for MiningJob {
    fn drop(&mut self) {
        self.stop();
    }
}

fn search(
    pre_hash: &Hash,
    target: &Hash,
    range: RangeInclusive<u64>,
    stride: u64,
    stopped: &AtomicBool,
    send: &mpsc::Sender<u64>,
) -> u64 {
    let mut nonce = *range.start();
    let mut hashes = 0_u64;
    while !stopped.load(Ordering::Relaxed) {
        for _ in 0..BATCH_SIZE {
            let hash = hash_nonce(pre_hash, nonce);
            hashes = hashes.saturating_add(1);
            if hash <= *target && send.blocking_send(nonce).is_err() {
                return hashes;
            }
            let Some(next) = nonce.checked_add(stride).filter(|next| next <= range.end()) else {
                return hashes;
            };
            nonce = next;
        }
    }
    hashes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lanes_cover_the_inclusive_range_once_even_at_u64_max() {
        let first = u64::MAX - 8;
        let mut job = MiningJob::start(
            0,
            [0; 32],
            [u8::MAX; 32],
            first..=u64::MAX,
            NonZeroUsize::new(3).unwrap(),
            Instant::now(),
        );
        let mut received = Vec::new();
        while let Some(nonce) = job.shares.recv().await {
            received.push(nonce);
        }
        received.sort_unstable();
        assert_eq!(received, (first..=u64::MAX).collect::<Vec<_>>());
        assert_eq!(job.finish().await.unwrap().hashes, 9);
    }

    #[tokio::test]
    async fn counts_hashes_when_no_shares_pass_the_threshold() {
        let mut job = MiningJob::start(
            0,
            [0; 32],
            [0; 32],
            0..=9,
            NonZeroUsize::new(3).unwrap(),
            Instant::now(),
        );
        assert_eq!(job.shares.recv().await, None);
        assert_eq!(job.finish().await.unwrap().hashes, 10);
    }
}
