use std::sync::Arc;

use crate::{
    gpu_batch::{Driver, Miner},
    tuning::DEFAULT_BATCH,
};
use anyhow::{Context, Result, ensure};
use cudarc::{
    driver::{
        CudaContext, CudaFunction, CudaSlice, CudaStream, LaunchConfig, PushKernelArg, result, sys,
    },
    nvrtc::Ptx,
};
use mfc_pool_protocol::pow::{Hash, hash_nonce};

const THREADS: u32 = 128;

#[derive(Clone)]
pub(crate) struct Device {
    ordinal: usize,
    pub(crate) name: String,
    capability: (i32, i32),
    pub(crate) batch: Option<usize>,
    pub(crate) load: u8,
}

impl Device {
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            self.capability >= (6, 0),
            "CUDA device {} ({}) requires compute capability 6.0 or higher",
            self.ordinal,
            self.name
        );
        Ok(())
    }
}

pub(crate) fn inventory() -> Result<Vec<Device>> {
    // Querying the loader first prevents cudarc from panicking when no driver is installed.
    ensure!(
        unsafe { sys::is_culib_present() },
        "NVIDIA CUDA driver not found. Install an NVIDIA driver compatible with CUDA 12.4."
    );
    let count = CudaContext::device_count().context("could not enumerate NVIDIA CUDA devices")?;
    ensure!(count > 0, "no NVIDIA CUDA GPUs found");
    (0..count)
        .map(|ordinal| {
            use sys::CUdevice_attribute_enum::{
                CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR,
                CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR,
            };
            let device = result::device::get(ordinal)?;
            Ok(Device {
                ordinal: ordinal as usize,
                name: result::device::get_name(device)?,
                batch: Some(DEFAULT_BATCH),
                load: 100,
                capability: (
                    unsafe {
                        result::device::get_attribute(
                            device,
                            CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MAJOR,
                        )
                    }?,
                    unsafe {
                        result::device::get_attribute(
                            device,
                            CU_DEVICE_ATTRIBUTE_COMPUTE_CAPABILITY_MINOR,
                        )
                    }?,
                ),
            })
        })
        .collect()
}

pub(crate) fn list_devices() -> Result<()> {
    for device in inventory()? {
        let (major, minor) = device.capability;
        let label = if device.check().is_ok() {
            ""
        } else {
            " (unsupported)"
        };
        println!(
            "{}: {} (CUDA {major}.{minor}){label}",
            device.ordinal, device.name
        );
    }
    Ok(())
}

pub(crate) type GpuMiner = Miner<Cuda>;

pub(crate) struct Cuda {
    stream: Arc<CudaStream>,
    function: CudaFunction,
    job: CudaSlice<u32>,
    found: CudaSlice<u32>,
    offsets: Option<CudaSlice<u32>>,
    host_offsets: Vec<u32>,
}

impl GpuMiner {
    pub(crate) fn from_device(device: &Device) -> Result<Self> {
        device.check()?;
        let ctx = CudaContext::new(device.ordinal).context("could not open NVIDIA CUDA device")?;
        let code = include_str!(concat!(env!("OUT_DIR"), "/nvidia_sha256.ptx"));
        let module = ctx
            .load_module(Ptx::from_src(code))
            .context("could not load embedded CUDA kernel; check NVIDIA driver compatibility")?;
        let stream = ctx.default_stream();
        let (free, total) = ctx
            .mem_get_info()
            .context("could not query NVIDIA GPU memory")?;
        let max = free.min(total / 2) / size_of::<u32>();
        let driver = Cuda {
            function: module.load_function("mineShares")?,
            job: stream.alloc_zeros(16)?,
            found: stream.alloc_zeros(1)?,
            offsets: None,
            host_offsets: Vec::new(),
            stream,
        };
        Self::configured(driver, device.batch, device.load, max)
    }
}

impl Driver for Cuda {
    fn set_job(&mut self, pre_hash: &Hash, target: &Hash) -> Result<()> {
        // Both hashes use the same big-endian word order as SHA-256 in the kernel.
        let words: [u32; 16] = std::array::from_fn(|index| {
            let bytes = if index < 8 { pre_hash } else { target };
            let start = index % 8 * 4;
            u32::from_be_bytes(bytes[start..start + 4].try_into().unwrap())
        });
        self.stream.memcpy_htod(&words, &mut self.job)?;
        self.stream.synchronize()?;
        Ok(())
    }

    fn reserve(&mut self, capacity: usize) -> Result<()> {
        if self.offsets.as_ref().is_none_or(|buf| buf.len() < capacity) {
            self.offsets = Some(self.stream.alloc_zeros(capacity)?);
        }
        Ok(())
    }

    fn batch(&mut self, first: u64, count: usize, launched: impl FnOnce()) -> Result<&[u32]> {
        let offsets = self
            .offsets
            .as_mut()
            .context("missing CUDA result buffer")?;
        ensure!(
            (1..=offsets.len()).contains(&count),
            "invalid CUDA batch length"
        );
        let count = u32::try_from(count)?;
        self.stream.memset_zeros(&mut self.found)?;
        let launch = LaunchConfig {
            grid_dim: (count.div_ceil(THREADS), 1, 1),
            block_dim: (THREADS, 1, 1),
            shared_mem_bytes: 0,
        };
        // The launch ABI matches mineShares. A thread contributes at most one
        // result, and both the result buffer and nonce interval cover this batch.
        unsafe {
            self.stream
                .launch_builder(&self.function)
                .arg(&self.job)
                .arg(&first)
                .arg(&count)
                .arg(&mut self.found)
                .arg(&mut *offsets)
                .launch(launch)?;
        }
        launched();
        let mut found = [0_u32];
        self.stream.memcpy_dtoh(&self.found, &mut found)?;
        self.stream.synchronize()?;
        ensure!(found[0] <= count, "CUDA returned more shares than nonces");
        let hits = found[0] as usize;
        self.host_offsets.clear();
        if hits != 0 {
            // A large dispatch needs host space for hits only.
            self.host_offsets.try_reserve_exact(hits)?;
            self.host_offsets.resize(hits, 0);
            self.stream
                .memcpy_dtoh(&offsets.slice(..hits), &mut self.host_offsets[..hits])?;
            self.stream.synchronize()?;
        }
        let offsets = &self.host_offsets[..hits];
        ensure!(
            offsets.iter().all(|&offset| offset < count),
            "CUDA returned an invalid nonce offset"
        );
        Ok(offsets)
    }
}

pub(crate) fn self_test() -> Result<()> {
    let devices = inventory()?;
    let mut miner = GpuMiner::from_device(&devices[0])?;
    // Test an unaligned grid at the high end of the nonce space. The last
    // nonce's digest is also used as a target to check inclusive comparison.
    let pre_hash = std::array::from_fn(|index| index as u8);
    let count = 515_u32;
    let first = u64::MAX - u64::from(count - 1);
    for target in [[0; 32], hash_nonce(&pre_hash, u64::MAX), [u8::MAX; 32]] {
        miner.driver.set_job(&pre_hash, &target)?;
        let mut actual = miner.driver.batch(first, count as usize, || {})?.to_vec();
        actual.sort_unstable();
        let expected: Vec<_> = (0..count)
            .filter(|&offset| hash_nonce(&pre_hash, first + u64::from(offset)) <= target)
            .collect();
        ensure!(actual == expected, "CUDA matches differ from CPU SHA-256");
    }
    println!("CUDA SHA-256 self-test passed on {}", devices[0].name);
    Ok(())
}
