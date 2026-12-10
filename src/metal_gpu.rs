use std::{
    ops::RangeInclusive,
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use anyhow::{Context, Result, anyhow, ensure};
use metal::{
    Buffer, CommandQueue, CompileOptions, ComputePipelineState, Device, MTLCommandBufferStatus,
    MTLResourceOptions, MTLSize,
};
use mfc_pool_protocol::pow::{Hash, hash_nonce};
use objc::rc::autoreleasepool;
use tokio::sync::mpsc;

const BATCH_SIZE: usize = 1 << 17;

#[derive(Clone)]
pub(crate) struct GpuDevice {
    device: Device,
    pub(crate) name: String,
}

pub(crate) fn inventory() -> Result<Vec<GpuDevice>> {
    let devices = autoreleasepool(|| {
        Device::all().into_iter().map(|device| GpuDevice {
            name: device.name().to_owned(),
            device,
        }).collect::<Vec<_>>()
    });
    ensure!(!devices.is_empty(), "no Metal GPU found");
    Ok(devices)
}

pub(crate) fn list_devices() -> Result<()> {
    for (index, gpu) in inventory()?.iter().enumerate() {
        println!("{index}: {}", gpu.name);
    }
    Ok(())
}

pub(crate) struct GpuMiner {
    name: String,
    queue: CommandQueue,
    pipeline: ComputePipelineState,
    job: [u32; 19],
    found: Buffer,
    offsets: Buffer,
}

impl GpuMiner {
    pub(crate) fn new(index: usize) -> Result<Self> {
        Self::from_device(inventory()?.get(index).context("invalid Metal GPU index")?)
    }

    pub(crate) fn from_device(gpu: &GpuDevice) -> Result<Self> {
        autoreleasepool(|| {
            let device = &gpu.device;
            let library = device.new_library_with_source(
                include_str!("sha256.metal"), &CompileOptions::new(),
            ).map_err(|e| anyhow!("Metal shader compilation failed: {e}"))?;
            let function = library.get_function("search_nonces", None)
                .map_err(|e| anyhow!("missing Metal kernel: {e}"))?;
            let pipeline = device.new_compute_pipeline_state_with_function(&function)
                .map_err(|e| anyhow!("cannot create Metal pipeline: {e}"))?;
            let shared = MTLResourceOptions::StorageModeShared;
            Ok(Self {
                name: gpu.name.clone(),
                queue: device.new_command_queue(),
                pipeline,
                job: [0; 19],
                found: device.new_buffer(4, shared),
                offsets: device.new_buffer((BATCH_SIZE * 4) as u64, shared),
            })
        })
    }

    fn set_work(&mut self, pre_hash: &Hash, target: &Hash) {
        for (word, bytes) in self.job.iter_mut().zip(pre_hash.chunks_exact(4).chain(target.chunks_exact(4))) {
            *word = u32::from_be_bytes(bytes.try_into().expect("four-byte SHA-256 word"));
        }
    }

    fn batch(&mut self, first: u64, count: usize) -> Result<&[u32]> {
        assert!((1..=BATCH_SIZE).contains(&count));
        self.job[16..].copy_from_slice(&[first as u32, (first >> 32) as u32, count as u32]);
        // The previous dispatch completed synchronously. Only this miner owns the buffers.
        let counter = self.found.contents().cast::<u32>();
        unsafe { counter.write(0) };
        autoreleasepool(|| {
            let command = self.queue.new_command_buffer();
            let encoder = command.new_compute_command_encoder();
            encoder.set_compute_pipeline_state(&self.pipeline);
            encoder.set_bytes(0, std::mem::size_of_val(&self.job) as u64, self.job.as_ptr().cast());
            encoder.set_buffer(1, Some(&self.found), 0);
            encoder.set_buffer(2, Some(&self.offsets), 0);
            let width = self.pipeline.max_total_threads_per_threadgroup().min(256);
            encoder.dispatch_thread_groups(
                MTLSize::new((count as u64).div_ceil(width), 1, 1),
                MTLSize::new(width, 1, 1),
            );
            encoder.end_encoding();
            command.commit();
            command.wait_until_completed();
            ensure!(command.status() == MTLCommandBufferStatus::Completed, "Metal dispatch failed");
            Ok::<_, anyhow::Error>(())
        })?;
        // Each valid thread writes at most one offset. The returned slice borrows
        // this miner until the caller has consumed the results.
        let found = unsafe { counter.read() } as usize;
        ensure!(found <= count, "invalid Metal result count");
        Ok(unsafe { std::slice::from_raw_parts(self.offsets.contents().cast::<u32>(), found) })
    }

    pub(crate) fn search(
        &mut self,
        pre_hash: &Hash,
        target: &Hash,
        range: RangeInclusive<u64>,
        stopped: &AtomicBool,
        completed: &AtomicU64,
        send: &mpsc::Sender<u64>,
    ) -> Result<u64> {
        self.set_work(pre_hash, target);
        let mut first = *range.start();
        let end = *range.end();
        let mut hashes = 0_u64;
        while !stopped.load(Ordering::Relaxed) {
            let count = ((end - first).min((BATCH_SIZE - 1) as u64) + 1) as usize;
            let results = self.batch(first, count).context("Metal SHA-256 dispatch failed")?;
            hashes = hashes.saturating_add(count as u64);
            completed.fetch_add(count as u64, Ordering::Relaxed);
            for &offset in results {
                if stopped.load(Ordering::Relaxed) {
                    return Ok(hashes);
                }
                ensure!((offset as usize) < count, "Metal kernel returned a nonce outside the batch");
                let nonce = first + u64::from(offset);
                ensure!(hash_nonce(pre_hash, nonce) <= *target, "Metal kernel returned a hash above the target");
                if send.blocking_send(nonce).is_err() {
                    return Ok(hashes);
                }
            }
            let Some(next) = first.checked_add(count as u64).filter(|next| *next <= end) else {
                break;
            };
            first = next;
        }
        Ok(hashes)
    }
}

pub(crate) fn self_test() -> Result<()> {
    let mut gpu = GpuMiner::new(0)?;
    let pre_hash = core::array::from_fn(|i| (i as u8).wrapping_mul(29));
    let mut sparse = [u8::MAX; 32];
    sparse[0] = 0;
    let boundary = 0x0102_0304_0506_0708;
    let cases = [
        (0, BATCH_SIZE, sparse),
        (u64::from(u32::MAX) - 511, 1_031, sparse),
        (u64::MAX - 129, 130, [u8::MAX; 32]),
        (boundary, 1, hash_nonce(&pre_hash, boundary)),
    ];
    for (first, count, target) in cases {
        gpu.set_work(&pre_hash, &target);
        let mut found = gpu.batch(first, count)?.to_vec();
        found.sort_unstable();
        let expected: Vec<_> = (0..count as u32)
            .filter(|&offset| hash_nonce(&pre_hash, first + u64::from(offset)) <= target)
            .collect();
        ensure!(found == expected, "Metal SHA-256 did not match CPU results at nonce {first}");
    }
    let hashes: usize = cases.iter().map(|(_, count, _)| count).sum();
    println!("{}: Metal and CPU results match for {hashes} nonces", gpu.name);
    Ok(())
}
