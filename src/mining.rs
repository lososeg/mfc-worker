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

use crate::{control::Pause, cpu_control::CpuControl, cpu_hash::CpuHash};

// Share difficulty and the assigned nonce range can change without changing
// the block. Keep the identity on the job so it cannot survive a disconnect.
#[derive(Clone, Copy, PartialEq, Eq)]
#[cfg_attr(test, derive(Default))]
pub(crate) struct BlockTemplate {
    pub height: u32,
    pub parent: Hash,
    pub pre_hash: Hash,
    pub target: Hash,
    pub not_before: u64,
}

#[derive(Clone)]
pub(crate) struct ShareSender {
    tx: mpsc::Sender<u64>,
    stopped: Arc<AtomicBool>,
    pause: Arc<Pause>,
    network_target: Hash,
}

impl ShareSender {
    pub(crate) fn channel(capacity: usize, network_target: Hash) -> (Self, mpsc::Receiver<u64>) {
        let (tx, rx) = mpsc::channel(capacity);
        (Self { tx, stopped: Arc::default(), pause: Arc::default(), network_target }, rx)
    }

    pub(crate) fn stopped(&self) -> bool {
        self.stopped.load(Ordering::Relaxed)
    }

    pub(crate) fn wait(&self, duration: Duration) -> bool {
        self.pause.interrupted(duration)
    }

    fn submit(&self, nonce: u64, hash: &Hash) -> bool {
        // Once new launches stop, keep only network solutions from the
        // in-flight batch. A hard cancellation also closes the receiver.
        if self.stopped() && hash > &self.network_target {
            return !self.tx.is_closed();
        }
        self.tx.blocking_send(nonce).is_ok()
    }

    #[cfg(any(test, feature = "amd-opencl", feature = "nvidia-cuda", feature = "metal-gpu"))]
    pub(crate) fn submit_gpu_batch(
        &self,
        pre_hash: &Hash,
        share_target: &Hash,
        first: u64,
        count: usize,
        offsets: &[u32],
    ) -> anyhow::Result<bool> {
        for &offset in offsets {
            if self.tx.is_closed() {
                return Ok(false);
            }
            anyhow::ensure!((offset as usize) < count, "GPU returned a nonce outside the batch");
            let nonce = first + u64::from(offset);
            let hash = hash_nonce(pre_hash, nonce);
            anyhow::ensure!(hash <= *share_target, "GPU share for nonce {nonce} failed CPU verification");
            if !self.submit(nonce, &hash) {
                return Ok(false);
            }
        }
        Ok(true)
    }
}

pub(crate) enum Backend {
    Cpu { threads: NonZeroUsize, completed: Arc<AtomicU64>, control: Arc<CpuControl> },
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
    block: BlockTemplate,
    stopped: Arc<AtomicBool>,
    started_at: Instant,
    lanes: Vec<JoinHandle<anyhow::Result<u64>>>,
    pause: Arc<Pause>,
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
        block: BlockTemplate,
        share_target: Hash,
        range: RangeInclusive<u64>,
        backend: &Backend,
        started_at: Instant,
        _range_wait: Duration,
    ) -> Self {
        let pre_hash = block.pre_hash;
        let (send, shares) = ShareSender::channel(64, block.target);
        let stopped = send.stopped.clone();
        let mut lanes = Vec::new();
        let pause = send.pause.clone();

        match backend {
            Backend::Cpu { threads, completed, control } => {
                // Prepare the job once, then dispatch before each lane's nonce loop.
                let prepared = match control.hash {
                    CpuHash::Sha2 => None,
                    CpuHash::Prefix8 => Some(crate::sha256_prefix::prepare(&pre_hash)),
                };
                let stride = threads.get() as u64;
                let end = *range.end();
                for index in 0..stride {
                    let Some(start) = range.start().checked_add(index).filter(|start| *start <= end) else {
                        break;
                    };
                    let send = send.clone();
                    let completed = completed.clone();
                    let control = control.clone();
                    lanes.push(tokio::task::spawn_blocking(move || {
                        let mut pacer = control.pacer(index as usize);
                        pacer.new_job();
                        Ok(match prepared {
                            Some(digest) => search(digest, &share_target, start..=end, stride,
                                &completed, &send, &control, &mut pacer),
                            None => search(|nonce| hash_nonce(&pre_hash, nonce), &share_target, start..=end,
                                stride, &completed, &send, &control, &mut pacer),
                        })
                    }));
                }
            }
            #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
            Backend::Metal { gpu, completed } => {
                let gpu = gpu.clone();
                let completed = completed.clone();
                lanes.push(tokio::task::spawn_blocking(move || {
                    let mut gpu = gpu.lock().map_err(|_| anyhow::anyhow!("Metal GPU miner lock is poisoned"))?;
                    gpu.search(&pre_hash, &share_target, range, &completed, &send)
                }));
            }
            #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
            Backend::Amd { gpu, completed } => {
                let gpu = gpu.clone();
                let completed = completed.clone();
                lanes.push(tokio::task::spawn_blocking(move || {
                    let mut gpu = gpu.lock().map_err(|_| anyhow::anyhow!("AMD GPU miner lock is poisoned"))?;
                    gpu.job_received(id, started_at, _range_wait, send.pause.clone());
                    gpu.search(&pre_hash, &share_target, range, &completed, &send)
                }));
            }
            #[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux")))]
            Backend::Nvidia { gpu, completed } => {
                let (gpu, completed) = (gpu.clone(), completed.clone());
                lanes.push(tokio::task::spawn_blocking(move || {
                    let mut gpu = gpu.lock().map_err(|_| anyhow::anyhow!("NVIDIA GPU miner lock is poisoned"))?;
                    gpu.search(&pre_hash, &share_target, range, &completed, &send)
                }));
            }
        }

        Self {
            id,
            shares,
            block,
            stopped,
            started_at,
            lanes,
            pause,
        }
    }

    /// Drain before joining the lanes: a producer can be blocked on a full
    /// queue, and its last batch may still contain a block solution.
    pub(crate) async fn final_candidate(&mut self, next: &BlockTemplate) -> Option<u64> {
        if self.block != *next {
            return None;
        }
        self.cancel_dispatches();
        while let Some(nonce) = self.shares.recv().await {
            if hash_nonce(&self.block.pre_hash, nonce) <= self.block.target {
                self.shares.close();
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
        self.pause.cancel();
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
    digest: impl Fn(u64) -> Hash,
    target: &Hash,
    range: RangeInclusive<u64>,
    stride: u64,
    completed: &AtomicU64,
    send: &ShareSender,
    control: &CpuControl,
    pacer: &mut crate::control::Pacer,
) -> u64 {
    let mut nonce = *range.start();
    let mut hashes = 0_u64;
    while let Some(duty) = control.ready(pacer, send) {
        let started = Instant::now();
        let before = hashes;
        let mut finished = false;
        for _ in 0..control.batch {
            let hash = digest(nonce);
            hashes = hashes.saturating_add(1);
            if hash <= *target && !send.submit(nonce, &hash) {
                finished = true;
                break;
            }
            let Some(next) = nonce.checked_add(stride).filter(|next| next <= range.end()) else {
                finished = true;
                break;
            };
            nonce = next;
        }
        pacer.charge(started, started.elapsed(), duty);
        completed.fetch_add(hashes - before, Ordering::Relaxed);
        if finished {
            break;
        }
    }
    hashes
}

#[cfg(test)]
pub(crate) mod replacement_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn lanes_cover_the_inclusive_range_once_even_at_u64_max() {
        let first = u64::MAX - 8;
        let mut job = MiningJob::start(
            0,
            BlockTemplate::default(),
            [u8::MAX; 32],
            first..=u64::MAX,
            &Backend::Cpu { threads: NonZeroUsize::new(3).unwrap(), completed: Arc::default(), control: Arc::default() },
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
            BlockTemplate::default(),
            [0; 32],
            0..=9,
            &Backend::Cpu { threads: NonZeroUsize::new(3).unwrap(), completed: completed.clone(), control: Arc::default() },
            Instant::now(),
            Duration::ZERO,
        );
        assert_eq!(job.shares.recv().await, None);
        assert_eq!(job.finish().await.unwrap().hashes, 10);
        assert_eq!(completed.load(Ordering::Relaxed), 15);
    }
}
