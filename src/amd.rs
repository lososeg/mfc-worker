use std::{
    ops::RangeInclusive,
    ptr::{null, null_mut},
    sync::atomic::{AtomicBool, AtomicU64, Ordering},
};

use anyhow::{Context as _, Result, anyhow, ensure};
use mfc_pool_protocol::pow::{Hash, hash_nonce};
use opencl3::{
    command_queue::CommandQueue,
    context::Context,
    device::{CL_DEVICE_TYPE_GPU, Device},
    error_codes::CL_DEVICE_NOT_FOUND,
    kernel::Kernel,
    memory::{Buffer, CL_MEM_READ_ONLY, CL_MEM_READ_WRITE, CL_MEM_WRITE_ONLY, ClMem},
    platform::get_platforms,
    program::Program,
    types::CL_BLOCKING,
};
use tokio::sync::mpsc;

const AMD_VENDOR_ID: u32 = 0x1002;
// Bound individual dispatches so a new job can interrupt mining between batches.
const BATCH_SIZE: usize = 1 << 17;

fn devices() -> Result<Vec<Device>> {
    let mut devices = Vec::new();
    for platform in get_platforms().context("cannot enumerate OpenCL platforms, check the AMD graphics driver")? {
        let ids = match platform.get_devices(CL_DEVICE_TYPE_GPU) {
            Ok(ids) => ids,
            Err(error) if error.0 == CL_DEVICE_NOT_FOUND => continue,
            Err(error) => return Err(error).context("cannot enumerate OpenCL GPUs"),
        };
        for id in ids {
            let device = Device::new(id);
            if device.vendor_id().ok() == Some(AMD_VENDOR_ID)
                && device.available().unwrap_or(false)
                && device.compiler_available().unwrap_or(false)
            {
                devices.push(device);
            }
        }
    }
    ensure!(!devices.is_empty(), "no available AMD GPU with an OpenCL compiler, check the AMD graphics driver");
    Ok(devices)
}

fn name(device: &Device) -> Result<String> {
    device.board_name_amd().or_else(|_| device.name()).context("cannot read AMD GPU name")
}

pub(crate) fn list_devices() -> Result<()> {
    for (index, device) in inventory()?.iter().enumerate() {
        match device.pci {
            Some(pci) => println!("{index}: {} (PCI {pci})", device.name),
            None => println!("{index}: {}", device.name),
        }
    }
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub(crate) struct PciAddress {
    domain: u32,
    pub(crate) bus: u8,
    pub(crate) device: u8,
    pub(crate) function: u8,
}

#[cfg(windows)]
impl PciAddress {
    pub(crate) fn adl_key(self) -> Option<(u8, u8, u8)> {
        (self.domain == 0).then_some((self.bus, self.device, self.function))
    }
}

impl std::fmt::Display for PciAddress {
    fn fmt(&self, output: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(output, "{:04x}:{:02x}:{:02x}.{:x}", self.domain, self.bus, self.device, self.function)
    }
}

#[derive(Clone)]
pub(crate) struct GpuDevice {
    device: Device,
    pub(crate) name: String,
    pub(crate) pci: Option<PciAddress>,
}

pub(crate) fn inventory() -> Result<Vec<GpuDevice>> {
    let devices = devices()?.into_iter().map(|device| {
        let pci = if let Ok(pci) = device.pcibusinfokhr_intel() {
            match (pci.pci_bus, pci.pci_device, pci.pci_function) {
                (0..=255, 0..=31, 0..=7) => Some(PciAddress {
                    domain: pci.pci_domain,
                    bus: pci.pci_bus as u8,
                    device: pci.pci_device as u8,
                    function: pci.pci_function as u8,
                }),
                _ => None,
            }
        } else {
            device.topology_amd().ok().map(|pci| PciAddress {
                domain: 0, bus: pci.bus, device: pci.device, function: pci.function,
            })
        }.filter(|pci| pci.device <= 31 && pci.function <= 7);
        let name = name(&device).unwrap_or_else(|_| String::from("AMD GPU"));
        GpuDevice { name, device, pci }
    }).collect();
    Ok(devices)
}

pub(crate) struct GpuMiner {
    name: String,
    kernel: Kernel,
    queue: CommandQueue,
    job: Buffer<u32>,
    found: Buffer<u32>,
    offsets: Buffer<u32>,
    results: Vec<u32>,
}

impl GpuMiner {
    pub(crate) fn new(index: usize) -> Result<Self> {
        Self::from_device(inventory()?.get(index).context("invalid AMD GPU index, run -list-devices")?)
    }

    pub(crate) fn from_device(gpu: &GpuDevice) -> Result<Self> {
        let device = &gpu.device;
        ensure!(device.endian_little()?, "the AMD GPU must use little-endian OpenCL buffers");
        let name = gpu.name.clone();
        let context = Context::from_device(device).context("cannot create AMD OpenCL context")?;
        // The OpenCL 1.2 queue API works with older AMD drivers too.
        #[allow(deprecated)]
        let queue = CommandQueue::create_default(&context, 0).context("cannot create AMD OpenCL queue")?;
        let program = Program::create_and_build_from_source(&context, include_str!("sha256.cl"), "-cl-std=CL1.2")
            .map_err(|log| anyhow!("cannot build the AMD SHA-256 kernel: {log}"))?;
        let kernel = Kernel::create(&program, "search_nonces").context("cannot create the AMD SHA-256 kernel")?;
        // No host pointer is supplied. All buffers and the kernel belong to this context.
        let (job, found, offsets) = unsafe {
            let job = Buffer::create(&context, CL_MEM_READ_ONLY, 16, null_mut())?;
            let found = Buffer::create(&context, CL_MEM_READ_WRITE, 1, null_mut())?;
            let offsets = Buffer::create(&context, CL_MEM_WRITE_ONLY, BATCH_SIZE, null_mut())?;
            kernel.set_arg(0, &job.get())?;
            kernel.set_arg(2, &found.get())?;
            kernel.set_arg(3, &offsets.get())?;
            (job, found, offsets)
        };
        Ok(Self { name, kernel, queue, job, found, offsets, results: vec![0; BATCH_SIZE] })
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    fn set_work(&mut self, pre_hash: &Hash, target: &Hash) -> Result<()> {
        let mut words = [0_u32; 16];
        for (word, bytes) in words.iter_mut().zip(pre_hash.chunks_exact(4).chain(target.chunks_exact(4))) {
            *word = u32::from_be_bytes(bytes.try_into().expect("four-byte SHA-256 word"));
        }
        // The slice covers the whole device buffer and the transfer is blocking.
        unsafe { self.queue.enqueue_write_buffer(&mut self.job, CL_BLOCKING, 0, &words, &[])? };
        Ok(())
    }

    fn batch(&mut self, first: u64, count: usize) -> Result<&[u32]> {
        assert!((1..=BATCH_SIZE).contains(&count));
        let mut found = [0_u32];
        // Work-item count bounds writes to offsets, even if every digest matches.
        // This in-order queue completes the kernel before the blocking read.
        unsafe {
            self.queue.enqueue_write_buffer(&mut self.found, CL_BLOCKING, 0, &found, &[])?;
            self.kernel.set_arg(1, &first)?;
            self.queue.enqueue_nd_range_kernel(self.kernel.get(), 1, null(), &count, null(), &[])?;
            self.queue.enqueue_read_buffer(&self.found, CL_BLOCKING, 0, &mut found, &[])?;
        }
        let found = found[0] as usize;
        ensure!(found <= count, "AMD kernel returned too many matching nonces");
        let results = &mut self.results[..found];
        if found > 0 {
            // Results are bounded by count above and the host slice outlives the blocking read.
            unsafe { self.queue.enqueue_read_buffer(&self.offsets, CL_BLOCKING, 0, results, &[])? };
        }
        Ok(results)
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
        self.set_work(pre_hash, target).context("cannot transfer the job to the AMD GPU")?;
        let mut first = *range.start();
        let end = *range.end();
        let mut hashes = 0_u64;
        while !stopped.load(Ordering::Relaxed) {
            let count = ((end - first).min((BATCH_SIZE - 1) as u64) + 1) as usize;
            let results = self.batch(first, count).context("AMD SHA-256 dispatch failed")?;
            hashes = hashes.saturating_add(count as u64);
            completed.fetch_add(count as u64, Ordering::Relaxed);
            for &offset in results {
                if stopped.load(Ordering::Relaxed) {
                    return Ok(hashes);
                }
                ensure!((offset as usize) < count, "AMD kernel returned a nonce outside the batch");
                let nonce = first + u64::from(offset);
                ensure!(hash_nonce(pre_hash, nonce) <= *target, "AMD kernel returned a hash above the target");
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
        gpu.set_work(&pre_hash, &target)?;
        let mut found = gpu.batch(first, count)?.to_vec();
        found.sort_unstable();
        let expected: Vec<_> = (0..count as u32)
            .filter(|&offset| hash_nonce(&pre_hash, first + u64::from(offset)) <= target)
            .collect();
        ensure!(found == expected, "AMD SHA-256 did not match CPU results at nonce {first}");
    }
    let hashes: usize = cases.iter().map(|(_, count, _)| count).sum();
    println!("{}: OpenCL and CPU results match for {hashes} nonces", gpu.name());
    Ok(())
}
