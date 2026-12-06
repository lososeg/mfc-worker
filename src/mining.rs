use std::{
    num::NonZeroUsize,
    ops::RangeInclusive,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
};

use mfc_pool_protocol::pow::{Hash, hash_nonce};
use tokio::sync::mpsc;

const BATCH_SIZE: usize = 4096;

pub struct MiningJob {
    pub id: u64,
    pub shares: mpsc::Receiver<u64>,
    stopped: Arc<AtomicBool>,
}

impl MiningJob {
    pub fn start(
        id: u64,
        pre_hash: Hash,
        share_target: Hash,
        range: RangeInclusive<u64>,
        threads: NonZeroUsize,
    ) -> Self {
        let (send, shares) = mpsc::channel(64);
        let stopped = Arc::new(AtomicBool::new(false));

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
            tokio::task::spawn_blocking(move || {
                search(&pre_hash, &share_target, start..=end, stride, &stopped, &send);
            });
        }

        Self { id, shares, stopped }
    }
}

impl Drop for MiningJob {
    fn drop(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        self.shares.close();
    }
}

fn search(
    pre_hash: &Hash,
    target: &Hash,
    range: RangeInclusive<u64>,
    stride: u64,
    stopped: &AtomicBool,
    send: &mpsc::Sender<u64>,
) {
    let mut nonce = *range.start();
    while !stopped.load(Ordering::Relaxed) {
        for _ in 0..BATCH_SIZE {
            if hash_nonce(pre_hash, nonce) <= *target && send.blocking_send(nonce).is_err() {
                return;
            }
            let Some(next) = nonce.checked_add(stride).filter(|next| next <= range.end()) else {
                return;
            };
            nonce = next;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lanes_cover_the_inclusive_range_once_even_at_u64_max() {
        let first = u64::MAX - 8;
        let mut job = MiningJob::start(
            0, [0; 32], [u8::MAX; 32], first..=u64::MAX, NonZeroUsize::new(3).unwrap(),
        );
        let mut received = Vec::new();
        while let Some(nonce) = job.shares.recv().await {
            received.push(nonce);
        }
        received.sort_unstable();
        assert_eq!(received, (first..=u64::MAX).collect::<Vec<_>>());
    }
}
