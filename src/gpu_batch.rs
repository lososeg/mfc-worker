//! CUDA and Metal share the same batch boundaries, timing and cancellation rules.
use std::{
    ops::RangeInclusive,
    sync::atomic::{AtomicU64, Ordering},
    time::Instant,
};

use anyhow::{Context, Result, ensure};
use mfc_pool_protocol::pow::Hash;

use crate::{
    control::Pacer,
    mining::ShareSender,
    tuning::{DEFAULT_LIMIT, MAX_BATCH, MIN_BATCH, Tuner},
};

pub(crate) trait Driver {
    fn set_job(&mut self, pre_hash: &Hash, target: &Hash) -> Result<()>;
    fn reserve(&mut self, capacity: usize) -> Result<()>;
    fn batch(&mut self, first: u64, count: usize, launched: impl FnOnce()) -> Result<&[u32]>;
}

pub(crate) struct Miner<D> {
    pub(crate) driver: D,
    #[cfg(test)]
    pub(crate) after_dispatch: Option<Box<dyn FnOnce() + Send>>,
    tuner: Tuner,
    pacer: Pacer,
    load: u8,
}

impl<D: Driver> Miner<D> {
    pub(crate) fn configured(
        mut driver: D,
        batch: Option<usize>,
        load: u8,
        max: usize,
    ) -> Result<Self> {
        let max = max.min(MAX_BATCH);
        ensure!(
            max >= MIN_BATCH,
            "insufficient GPU memory for the minimum batch"
        );
        if let Some(size) = batch {
            ensure!(size <= max, "insufficient GPU memory for {size} offsets");
        }
        let tuner = Tuner::new(batch, DEFAULT_LIMIT, max);
        driver.reserve(tuner.size())?;
        Ok(Self {
            driver,
            #[cfg(test)]
            after_dispatch: None,
            tuner,
            pacer: Pacer::default(),
            load,
        })
    }

    pub(crate) fn search(
        &mut self,
        pre_hash: &Hash,
        target: &Hash,
        range: RangeInclusive<u64>,
        completed: &AtomicU64,
        shares: &ShareSender,
    ) -> Result<u64> {
        let (mut first, end) = range.into_inner();
        let mut hashes = 0_u64;
        self.driver.set_job(pre_hash, target)?;
        self.pacer.new_job();
        while first <= end && !shares.stopped() {
            let delay = self.pacer.delay(Instant::now());
            if !delay.is_zero() && shares.wait(delay) {
                break;
            }
            let size = self.tuner.size();
            let count = ((end - first).min((size - 1) as u64) + 1) as usize;
            // Only a failed allocation can be retried safely. Never skip or
            // advance a range if the current buffer could not be grown.
            if let Err(error) = self.driver.reserve(count) {
                self.tuner
                    .failed()
                    .with_context(|| format!("GPU batch {size}: {error:#}"))?;
                continue;
            }
            if shares.stopped() {
                break;
            }
            let start = Instant::now();
            let offsets = self.driver.batch(first, count, || {
                #[cfg(test)]
                if let Some(notify) = self.after_dispatch.take() {
                    notify();
                }
            })?;
            let elapsed = start.elapsed();
            self.pacer.charge(start, elapsed, self.load);
            if count == size {
                self.tuner.observe(elapsed);
            }
            hashes = hashes.saturating_add(count as u64);
            completed.fetch_add(count as u64, Ordering::Relaxed);
            // Even after cancellation a just-finished command can contain
            // a network solution belonging to the previous assignment.
            if !shares.submit_gpu_batch(pre_hash, target, first, count, offsets)? {
                break;
            }
            let Some(next) = first.checked_add(count as u64) else {
                break;
            };
            first = next;
        }
        Ok(hashes)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tuning::DEFAULT_BATCH;
    use std::time::Duration;

    #[derive(Default)]
    struct FakeDriver {
        capacity: usize,
        launches: Vec<(u64, usize)>,
    }

    impl Driver for FakeDriver {
        fn set_job(&mut self, _: &Hash, _: &Hash) -> Result<()> {
            Ok(())
        }

        fn reserve(&mut self, capacity: usize) -> Result<()> {
            ensure!(capacity <= DEFAULT_BATCH, "out of memory");
            self.capacity = self.capacity.max(capacity);
            Ok(())
        }

        fn batch(&mut self, first: u64, count: usize, launched: impl FnOnce()) -> Result<&[u32]> {
            assert!(count <= self.capacity);
            self.launches.push((first, count));
            launched();
            Ok(&[])
        }
    }

    #[test]
    fn fixed_gpu_batch_includes_the_tail_at_u64_max() {
        let mut miner =
            Miner::configured(FakeDriver::default(), Some(DEFAULT_BATCH), 100, MAX_BATCH).unwrap();
        let first = u64::MAX - DEFAULT_BATCH as u64 - 16;
        let completed = AtomicU64::new(0);
        let (shares, _rx) = ShareSender::channel(1, [0; 32]);
        let hashes = miner
            .search(&[0; 32], &[0; 32], first..=u64::MAX, &completed, &shares)
            .unwrap();
        assert_eq!(hashes, DEFAULT_BATCH as u64 + 17);
        assert_eq!(completed.load(Ordering::Relaxed), hashes);
        assert_eq!(
            miner.driver.launches,
            [(first, DEFAULT_BATCH), (u64::MAX - 16, 17)]
        );
    }

    #[test]
    fn limited_duty_paces_the_next_launch_without_changing_the_batch() {
        let mut miner =
            Miner::configured(FakeDriver::default(), Some(MIN_BATCH), 25, MAX_BATCH).unwrap();
        let (shares, _rx) = ShareSender::channel(1, [0; 32]);
        // Simulate active GPU time. A 4 ms command at 25% duty consumes
        // at least 16 ms before this job's second launch, including the wait.
        miner.after_dispatch = Some(Box::new(|| std::thread::sleep(Duration::from_millis(4))));
        let started = Instant::now();
        miner
            .search(
                &[0; 32],
                &[0; 32],
                0..=MIN_BATCH as u64,
                &AtomicU64::new(0),
                &shares,
            )
            .unwrap();
        assert!(started.elapsed() >= Duration::from_millis(16));
        assert_eq!(
            miner.driver.launches,
            [(0, MIN_BATCH), (MIN_BATCH as u64, 1)]
        );
    }

    #[test]
    fn auto_retries_a_failed_growth_without_losing_or_repeating_nonces() {
        let mut miner = Miner::configured(FakeDriver::default(), None, 100, MAX_BATCH).unwrap();
        for _ in 0..1000 {
            if miner.tuner.size() > DEFAULT_BATCH {
                break;
            }
            miner.tuner.observe(Duration::from_millis(2));
        }
        assert_eq!(miner.tuner.size(), DEFAULT_BATCH * 2);
        let (shares, _rx) = ShareSender::channel(1, [0; 32]);
        let count = DEFAULT_BATCH as u64 + 3;
        let hashes = miner
            .search(&[0; 32], &[0; 32], 1..=count, &AtomicU64::new(0), &shares)
            .unwrap();
        assert_eq!(hashes, count);
        assert_eq!(miner.driver.launches, [(1, DEFAULT_BATCH), (count - 2, 3)]);
        assert_eq!(miner.tuner.ceiling(), DEFAULT_BATCH);
        assert!(
            Miner::configured(
                FakeDriver::default(),
                Some(DEFAULT_BATCH * 2),
                100,
                MAX_BATCH
            )
            .is_err()
        );
        assert!(
            Miner::configured(FakeDriver::default(), Some(DEFAULT_BATCH), 100, MIN_BATCH).is_err()
        );
    }
}
