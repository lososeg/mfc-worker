use std::{
    ops::RangeInclusive,
    sync::{
        Arc,
        atomic::{AtomicBool, AtomicU64, Ordering},
    },
};

use anyhow::{Context, Result, ensure};
use cudarc::{
    driver::{
        CudaContext, CudaFunction, CudaSlice, CudaStream, LaunchConfig, PushKernelArg, result, sys,
    },
    nvrtc::Ptx,
};
use mfc_pool_protocol::pow::{Hash, hash_nonce};
use tokio::sync::mpsc;

const BATCH_SIZE: u32 = 1 << 20;
const THREADS: u32 = 128;

#[derive(Clone)]
pub(crate) struct Device {
    ordinal: usize,
    pub(crate) name: String,
    capability: (i32, i32),
}

impl Device {
    pub(crate) fn check(&self) -> Result<()> {
        ensure!(
            self.capability >= (5, 0),
            "CUDA device {} ({}) requires compute capability 5.0 or higher",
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

pub(crate) struct GpuMiner {
    stream: Arc<CudaStream>,
    function: CudaFunction,
    job: CudaSlice<u32>,
    found: CudaSlice<u32>,
    offsets: CudaSlice<u32>,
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
        Ok(Self {
            function: module.load_function("mineShares")?,
            job: stream.alloc_zeros(16)?,
            found: stream.alloc_zeros(1)?,
            offsets: stream.alloc_zeros(BATCH_SIZE as usize)?,
            host_offsets: vec![0; BATCH_SIZE as usize],
            stream,
        })
    }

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

    fn batch(&mut self, first: u64, count: u32) -> Result<&[u32]> {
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
                .arg(&mut self.offsets)
                .launch(launch)?;
        }
        let mut found = [0_u32];
        self.stream.memcpy_dtoh(&self.found, &mut found)?;
        self.stream.synchronize()?;
        ensure!(found[0] <= count, "CUDA returned more shares than nonces");
        let hits = found[0] as usize;
        if hits != 0 {
            self.stream
                .memcpy_dtoh(&self.offsets.slice(..hits), &mut self.host_offsets[..hits])?;
            self.stream.synchronize()?;
        }
        let offsets = &self.host_offsets[..hits];
        ensure!(
            offsets.iter().all(|&offset| offset < count),
            "CUDA returned an invalid nonce offset"
        );
        Ok(offsets)
    }

    pub(crate) fn search(
        &mut self,
        pre_hash: &Hash,
        target: &Hash,
        range: RangeInclusive<u64>,
        stopped: &AtomicBool,
        completed: &AtomicU64,
        shares: &mpsc::Sender<u64>,
    ) -> Result<u64> {
        let (mut first, end) = range.into_inner();
        let mut hashes = 0_u64;
        self.set_job(pre_hash, target)?;
        while first <= end && !stopped.load(Ordering::Relaxed) {
            let count = (end - first).min(u64::from(BATCH_SIZE - 1)) as u32 + 1;
            let offsets = self.batch(first, count)?;
            hashes = hashes.saturating_add(u64::from(count));
            completed.fetch_add(u64::from(count), Ordering::Relaxed);
            for &offset in offsets {
                let nonce = first + u64::from(offset);
                if stopped.load(Ordering::Relaxed) {
                    return Ok(hashes);
                }
                ensure!(
                    hash_nonce(pre_hash, nonce) <= *target,
                    "CUDA share for nonce {nonce} failed CPU verification"
                );
                if shares.blocking_send(nonce).is_err() {
                    return Ok(hashes);
                }
            }
            let Some(next) = first.checked_add(u64::from(count)) else {
                break;
            };
            first = next;
        }
        Ok(hashes)
    }
}

pub(crate) fn self_test() -> Result<()> {
    let devices = inventory()?;
    let mut miner = GpuMiner::from_device(&devices[0])?;
    // Test an unaligned grid at the high end of the nonce space. The last
    // nonce's digest is also used as a target to check inclusive comparison.
    let pre_hash = std::array::from_fn(|index| index as u8);
    let count = 515;
    let first = u64::MAX - u64::from(count - 1);
    for target in [[0; 32], hash_nonce(&pre_hash, u64::MAX), [u8::MAX; 32]] {
        miner.set_job(&pre_hash, &target)?;
        let mut actual = miner.batch(first, count)?.to_vec();
        actual.sort_unstable();
        let expected: Vec<_> = (0..count)
            .filter(|&offset| hash_nonce(&pre_hash, first + u64::from(offset)) <= target)
            .collect();
        ensure!(actual == expected, "CUDA matches differ from CPU SHA-256");
    }
    println!("CUDA SHA-256 self-test passed on {}", devices[0].name);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::Device;

    #[test]
    fn compute_capability_starts_at_maxwell() {
        let device = |capability| Device {
            ordinal: 0,
            name: "test".into(),
            capability,
        };

        assert!(device((3, 7)).check().is_err());
        assert!(device((5, 0)).check().is_ok());
        assert!(device((5, 2)).check().is_ok());
        assert!(device((6, 0)).check().is_ok());
    }
}
