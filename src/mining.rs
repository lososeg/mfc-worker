use std::{
    num::NonZeroUsize,
    ops::RangeInclusive,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
    time::{Duration, Instant},
};

use mfc_pool_protocol::pow::{Hash, hash_nonce};
use tokio::{
    sync::mpsc,
    task::JoinHandle,
};

const BATCH_SIZE: usize = 4096;

pub(crate) enum Backend {
    Cpu { threads: NonZeroUsize, completed: Arc<AtomicU64> },
    #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
    Metal {
        gpu: Arc<std::sync::Mutex<crate::metal_gpu::GpuMiner>>,
        completed: Arc<AtomicU64>,
    },
    #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
    Amd {
        gpu: Arc<std::sync::Mutex<crate::amd::GpuMiner>>,
        completed: Arc<AtomicU64>,
    },
    #[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux")))]
    Nvidia {
        gpu: Arc<std::sync::Mutex<crate::nvidia::GpuMiner>>,
        completed: Arc<AtomicU64>,
    },
}

pub struct MiningJob {
    pub id: u64,
    pub shares: mpsc::Receiver<u64>,
    stopped: Arc<AtomicBool>,
    started_at: Instant,
    lanes: Vec<JoinHandle<anyhow::Result<u64>>>,
    #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
    amd_wait: Option<Arc<crate::amd::Pause>>,
}

pub(crate) struct Measurements {
    pub hashes: u64,
    pub elapsed: Duration,
}

impl Measurements {
    pub(crate) fn hashrate(&self) -> f64 {
        if self.elapsed.is_zero() {
            0.0
        } else {
            self.hashes as f64 / self.elapsed.as_secs_f64()
        }
    }
}

impl MiningJob {
    pub fn start(
        id: u64,
        pre_hash: Hash,
        share_target: Hash,
        range: RangeInclusive<u64>,
        backend: &Backend,
        started_at: Instant,
        _range_wait: Duration,
    ) -> Self {
        let (send, shares) = mpsc::channel(64);
        let stopped = Arc::new(AtomicBool::new(false));
        let mut lanes = Vec::new();
        #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
        let mut amd_wait = None;

        match backend {
            Backend::Cpu { threads, completed } => {
                let stride = threads.get() as u64;
                let end = *range.end();
                for index in 0..stride {
                    let Some(start) = range.start().checked_add(index).filter(|start| *start <= end) else {
                        break;
                    };
                    let send = send.clone();
                    let stopped = stopped.clone();
                    let completed = completed.clone();
                    lanes.push(tokio::task::spawn_blocking(move || {
                        Ok(search(&pre_hash, &share_target, start..=end, stride, &stopped, &completed, &send))
                    }));
                }
            }
            #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
            Backend::Metal { gpu, completed } => {
                let gpu = gpu.clone();
                let stopped = stopped.clone();
                let completed = completed.clone();
                lanes.push(tokio::task::spawn_blocking(move || {
                    let mut gpu = gpu.lock().map_err(|_| anyhow::anyhow!("Metal GPU miner lock is poisoned"))?;
                    gpu.search(&pre_hash, &share_target, range, &stopped, &completed, &send)
                }));
            }
            #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
            Backend::Amd { gpu, completed } => {
                let pause = Arc::new(crate::amd::Pause::default());
                amd_wait = Some(pause.clone());
                let gpu = gpu.clone();
                let stopped = stopped.clone();
                let completed = completed.clone();
                lanes.push(tokio::task::spawn_blocking(move || {
                    let mut gpu = gpu.lock().map_err(|_| anyhow::anyhow!("AMD GPU miner lock is poisoned"))?;
                    gpu.job_received(id, started_at, _range_wait, pause);
                    gpu.search(&pre_hash, &share_target, range, &stopped, &completed, &send)
                }));
            }
            #[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux")))]
            Backend::Nvidia { gpu, completed } => {
                let (gpu, completed, stopped) = (gpu.clone(), completed.clone(), stopped.clone());
                lanes.push(tokio::task::spawn_blocking(move || {
                    let mut gpu = gpu.lock().map_err(|_| anyhow::anyhow!("NVIDIA GPU miner lock is poisoned"))?;
                    gpu.search(&pre_hash, &share_target, range, &stopped, &completed, &send)
                }));
            }
        }

        Self {
            id,
            shares,
            stopped,
            started_at,
            lanes,
            #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
            amd_wait,
        }
    }

    /// Stop new launches while keeping the bounded receiver open for any
    /// pending results of the last AMD dispatch on this same template.
    #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
    pub(crate) async fn final_candidate(&mut self, pre_hash: &Hash, target: &Hash) -> Option<u64> {
        self.cancel_dispatches();
        while let Some(nonce) = self.shares.recv().await {
            if hash_nonce(pre_hash, nonce) <= *target {
                return Some(nonce);
            }
        }
        None
    }

    pub(crate) async fn finish(mut self) -> anyhow::Result<Measurements> {
        self.stop();
        let mut hashes = 0_u64;
        for lane in std::mem::take(&mut self.lanes) {
            hashes = hashes.saturating_add(lane.await??);
        }
        Ok(Measurements {
            hashes,
            elapsed: self.started_at.elapsed(),
        })
    }

    fn cancel_dispatches(&mut self) {
        self.stopped.store(true, Ordering::Relaxed);
        #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
        if let Some(wait) = self.amd_wait.take() {
            wait.cancel();
        }
    }

    fn stop(&mut self) {
        self.cancel_dispatches();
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
    completed: &AtomicU64,
    send: &mpsc::Sender<u64>,
) -> u64 {
    let mut nonce = *range.start();
    let mut hashes = 0_u64;
    let mut reported = 0;
    'search: while !stopped.load(Ordering::Relaxed) {
        for _ in 0..BATCH_SIZE {
            let hash = hash_nonce(pre_hash, nonce);
            hashes = hashes.saturating_add(1);
            if hash <= *target && send.blocking_send(nonce).is_err() {
                break 'search;
            }
            let Some(next) = nonce.checked_add(stride).filter(|next| next <= range.end()) else {
                break 'search;
            };
            nonce = next;
        }
        completed.fetch_add(hashes - reported, Ordering::Relaxed);
        reported = hashes;
    }
    completed.fetch_add(hashes - reported, Ordering::Relaxed);
    hashes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
    #[tokio::test]
    async fn same_template_replacement_drains_last_batch_for_a_network_solution() {
        let pre = [42; 32];
        let (tx, shares) = mpsc::channel(1);
        let stopped = Arc::new(AtomicBool::new(false));
        let signal = stopped.clone();
        let mut nonces = [10, 11];
        nonces.sort_by_key(|&n| hash_nonce(&pre, n));
        let [block, ordinary] = nonces;
        let lane = tokio::spawn(async move {
            // Deliver one in-flight result after the worker has requested cancellation.
            while !signal.load(Ordering::Relaxed) {
                tokio::task::yield_now().await;
            }
            tx.send(ordinary).await.unwrap();
            tx.send(block).await.unwrap();
            Ok(2)
        });
        let mut job = MiningJob {
            id: 1, shares, stopped, started_at: Instant::now(), lanes: vec![lane], amd_wait: None,
        };
        let result = tokio::time::timeout(Duration::from_secs(2),
            job.final_candidate(&pre, &hash_nonce(&pre, block))).await.unwrap();
        assert_eq!(result, Some(block));
        assert_eq!(job.finish().await.unwrap().hashes, 2);
    }

    #[tokio::test]
    async fn lanes_cover_the_inclusive_range_once_even_at_u64_max() {
        let first = u64::MAX - 8;
        let mut job = MiningJob::start(
            0,
            [0; 32],
            [u8::MAX; 32],
            first..=u64::MAX,
            &Backend::Cpu { threads: NonZeroUsize::new(3).unwrap(), completed: Arc::default() },
            Instant::now(),
            Duration::ZERO,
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
        let completed = Arc::new(AtomicU64::new(5));
        let mut job = MiningJob::start(
            0,
            [0; 32],
            [0; 32],
            0..=9,
            &Backend::Cpu { threads: NonZeroUsize::new(3).unwrap(), completed: completed.clone() },
            Instant::now(),
            Duration::ZERO,
        );
        assert_eq!(job.shares.recv().await, None);
        assert_eq!(job.finish().await.unwrap().hashes, 10);
        assert_eq!(completed.load(Ordering::Relaxed), 15);
    }
}
