use anyhow::{Context, Result, anyhow, ensure};
use metal::{
    Buffer, CommandQueue, CompileOptions, ComputePipelineState, Device, DeviceRef, MTLBuffer,
    MTLCommandBufferStatus, MTLResourceOptions, MTLSize, foreign_types::ForeignType,
};
use mfc_pool_protocol::pow::{Hash, hash_nonce};
use objc::{msg_send, rc::autoreleasepool, sel, sel_impl};

use crate::{gpu_batch::{Driver, Miner}, tuning::{DEFAULT_BATCH, MIN_BATCH}};

#[derive(Clone)]
pub(crate) struct GpuDevice {
    device: Device,
    pub(crate) name: String,
    pub(crate) batch: Option<usize>,
    pub(crate) load: u8,
}

pub(crate) fn inventory() -> Result<Vec<GpuDevice>> {
    let devices = autoreleasepool(|| {
        Device::all().into_iter().map(|device| GpuDevice {
            name: device.name().to_owned(),
            batch: Some(DEFAULT_BATCH),
            load: 100,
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

pub(crate) type GpuMiner = Miner<Metal>;

pub(crate) struct Metal {
    name: String,
    device: Device,
    queue: CommandQueue,
    pipeline: ComputePipelineState,
    job: [u32; 19],
    found: Buffer,
    offsets: Option<Buffer>,
}

// The metal crate returns a non-null Buffer directly, but Metal may return
// nil under memory pressure. Check the result before taking ownership.
#[allow(unexpected_cfgs)] // objc 0.2's selector macro tests cargo-clippy.
fn shared_buffer(device: &DeviceRef, bytes: u64) -> Result<Buffer> {
    let options = MTLResourceOptions::StorageModeShared;
    let raw: *mut MTLBuffer = unsafe {
        msg_send![device, newBufferWithLength:bytes options:options]
    };
    ensure!(!raw.is_null(), "Metal could not allocate {bytes} bytes");
    // newBufferWithLength:options: returns an owned (+1) MTLBuffer.
    Ok(unsafe { Buffer::from_ptr(raw) })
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
            let bytes = device.max_buffer_length().min(device.recommended_max_working_set_size() / 2);
            let max = (bytes / size_of::<u32>() as u64) as usize;
            let driver = Metal {
                name: gpu.name.clone(),
                device: gpu.device.clone(),
                queue: device.new_command_queue(),
                pipeline,
                job: [0; 19],
                found: shared_buffer(device, 4)?,
                offsets: None,
            };
            Self::configured(driver, gpu.batch, gpu.load, max)
        })
    }
}

impl Driver for Metal {
    fn set_job(&mut self, pre_hash: &Hash, target: &Hash) -> Result<()> {
        for (word, bytes) in self.job.iter_mut().zip(pre_hash.chunks_exact(4).chain(target.chunks_exact(4))) {
            *word = u32::from_be_bytes(bytes.try_into().expect("four-byte SHA-256 word"));
        }
        Ok(())
    }

    fn reserve(&mut self, capacity: usize) -> Result<()> {
        let bytes = capacity as u64 * size_of::<u32>() as u64;
        if self.offsets.as_ref().is_none_or(|buffer| buffer.length() < bytes) {
            self.offsets = Some(shared_buffer(&self.device, bytes)?);
        }
        Ok(())
    }

    fn batch(&mut self, first: u64, count: usize, launched: impl FnOnce()) -> Result<&[u32]> {
        let offsets = self.offsets.as_ref().context("missing Metal result buffer")?;
        let capacity = offsets.length() as usize / size_of::<u32>();
        ensure!((1..=capacity).contains(&count), "invalid Metal batch length");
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
            encoder.set_buffer(2, Some(offsets), 0);
            let width = self.pipeline.max_total_threads_per_threadgroup().min(256);
            encoder.dispatch_thread_groups(
                MTLSize::new((count as u64).div_ceil(width), 1, 1),
                MTLSize::new(width, 1, 1),
            );
            encoder.end_encoding();
            command.commit();
            launched();
            command.wait_until_completed();
            ensure!(command.status() == MTLCommandBufferStatus::Completed, "Metal dispatch failed");
            Ok::<_, anyhow::Error>(())
        })?;
        // Each valid thread writes at most one offset. The returned slice borrows
        // this miner until the caller has consumed the results.
        let found = unsafe { counter.read() } as usize;
        ensure!(found <= count, "invalid Metal result count");
        Ok(unsafe { std::slice::from_raw_parts(offsets.contents().cast::<u32>(), found) })
    }
}

pub(crate) fn self_test() -> Result<()> {
    let mut gpu = GpuMiner::new(0)?;
    let pre_hash = core::array::from_fn(|i| (i as u8).wrapping_mul(29));
    let mut sparse = [u8::MAX; 32];
    sparse[0] = 0;
    let boundary = 0x0102_0304_0506_0708;
    let cases = [
        (0, MIN_BATCH, sparse),
        (u64::from(u32::MAX) - 511, 1_031, sparse),
        (u64::MAX - 129, 130, [u8::MAX; 32]),
        (boundary, 1, hash_nonce(&pre_hash, boundary)),
    ];
    for (first, count, target) in cases {
        gpu.driver.set_job(&pre_hash, &target)?;
        let mut found = gpu.driver.batch(first, count, || {})?.to_vec();
        found.sort_unstable();
        let expected: Vec<_> = (0..count as u32)
            .filter(|&offset| hash_nonce(&pre_hash, first + u64::from(offset)) <= target)
            .collect();
        ensure!(found == expected, "Metal SHA-256 did not match CPU results at nonce {first}");
    }
    let hashes: usize = cases.iter().map(|(_, count, _)| count).sum();
    println!("{}: Metal and CPU results match for {hashes} nonces", gpu.driver.name);
    Ok(())
}
