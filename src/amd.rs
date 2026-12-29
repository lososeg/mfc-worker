use std::{
    ops::RangeInclusive,
    ptr::{null, null_mut},
    sync::{Arc, atomic::{AtomicU64, Ordering}},
    time::{Duration, Instant},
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

mod job;
mod speed;
use crate::control::{self, Pause};
#[cfg(windows)]
pub(crate) use crate::control::thermal::{State as ThermalState, NO_TEMPERATURE};
#[cfg(windows)]
type Monitor = (tokio::sync::watch::Receiver<Vec<crate::amd_telemetry::Sensors>>, usize);
use crate::{args::Limits, mining::ShareSender};
pub(crate) use speed::speed_test;
use crate::tuning::{Decision, Tuner, MIN_BATCH, MAX_BATCH, DEFAULT_LIMIT};

const AMD_VENDOR_ID: u32 = 0x1002;
#[cfg(not(windows))]
pub(crate) const NO_TEMPERATURE: &str = "warning: no fresh temperature data, continuing with load limit only";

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

    // ADL reports no PCI domain, so another GPU in any domain with the
    // same bus, device and function makes the match ambiguous.
    pub(crate) fn unique(self, all: impl Iterator<Item = Self>) -> Option<Self> {
        let key = self.adl_key()?;
        (all.filter(|p| (p.bus, p.device, p.function) == key).count() == 1).then_some(self)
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
    index: usize,
    pub(crate) batch: Option<usize>,
    pub(crate) limits: Limits,
    #[cfg(windows)]
    pub(crate) monitor: Option<Monitor>,
    #[cfg(windows)]
    pub(crate) status: Option<tokio::sync::watch::Sender<(u8, ThermalState)>>,
    pub(crate) history: Option<mpsc::Sender<String>>,
    pub(crate) name: String,
    pub(crate) pci: Option<PciAddress>,
}

pub(crate) fn inventory() -> Result<Vec<GpuDevice>> {
    let devices = devices()?.into_iter().enumerate().map(|(index, device)| {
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
        GpuDevice {
            name, device, pci, index, batch: None, history: None, limits: Limits::default(),
            #[cfg(windows)]
            monitor: None,
            #[cfg(windows)]
            status: None,
        }
    }).collect();
    Ok(devices)
}

pub(crate) struct GpuMiner {
    #[cfg(test)]
    pub(crate) after_dispatch: Option<Box<dyn FnOnce() + Send>>,
    name: String,
    index: usize,
    history: Option<mpsc::Sender<String>>,
    tuner: Tuner,
    pacer: control::Pacer,
    pause: Arc<Pause>,
    duty: u8,
    #[cfg(windows)]
    guard: control::Guard,
    #[cfg(windows)]
    monitor: Option<Monitor>,
    #[cfg(windows)]
    status: Option<tokio::sync::watch::Sender<(u8, ThermalState)>>,
    blocking_reset: bool,
    context: Context,
    capacity: usize,
    peak_capacity: usize,
    trace: bool,
    pending_job: Option<(u64, Instant, Duration)>,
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
        Self::configured(gpu, DEFAULT_LIMIT, false)
    }

    fn configured(gpu: &GpuDevice, limit: Duration, blocking_reset: bool) -> Result<Self> {
        let device = &gpu.device;
        // Reserve space for the active display and for replacing an existing buffer.
        let bytes = device.max_mem_alloc_size()?.min(device.global_mem_size()? / 2);
        let max = (bytes / 4).min(MAX_BATCH as u64) as usize;
        let capacity = gpu.batch.unwrap_or(MIN_BATCH);
        ensure!(capacity <= max, "insufficient AMD GPU memory for {capacity} offsets");
        let tuner = Tuner::new(gpu.batch, limit, max);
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
            let job = Buffer::create(&context, CL_MEM_READ_ONLY, job::WORD_COUNT, null_mut())?;
            let found = Buffer::create(&context, CL_MEM_READ_WRITE, 1, null_mut())?;
            let offsets = Buffer::create(&context, CL_MEM_WRITE_ONLY, capacity, null_mut())?;
            kernel.set_arg(0, &job.get())?;
            kernel.set_arg(2, &found.get())?;
            kernel.set_arg(3, &offsets.get())?;
            (job, found, offsets)
        };
        let miner = Self {
            #[cfg(test)]
            after_dispatch: None,
            name, kernel, queue, job, found, offsets, results: Vec::new(),
            context, tuner, capacity, peak_capacity: capacity, index: gpu.index, history: gpu.history.clone(), blocking_reset,
            trace: std::env::var_os("MFC_AMD_TIMINGS").as_deref() == Some("1".as_ref()),
            pending_job: None,
            pacer: control::Pacer::default(), pause: Arc::default(), duty: gpu.limits.load,
            #[cfg(windows)]
            guard: control::Guard::new(gpu.limits),
            #[cfg(windows)]
            monitor: gpu.monitor.clone(),
            #[cfg(windows)]
            status: gpu.status.clone(),
        };
        if gpu.batch.is_some() {
            miner.notice(format!("fixed batch {capacity}"));
        }
        Ok(miner)
    }

    pub(crate) fn job_received(&mut self, id: u64, at: Instant, wait: Duration, pause: Arc<Pause>) {
        self.pending_job = self.trace.then_some((id, at, wait));
        self.pause = pause;
        self.pacer.new_job();
    }

    // The watchdog belongs to the card, so neither a replacement job nor a
    // new connection cancels a thermal stop. Only the per-job wait is reset.
    #[cfg(windows)]
    fn refresh_limit(&mut self) {
        if self.guard.state == ThermalState::Off { return; }
        let Some((rx, slot)) = &self.monitor else { return };
        let sample = rx.borrow()[*slot];
        // The initial watch value precedes the first ADL poll. Let the GPU
        // work at the requested load while waiting for that first reading.
        if self.guard.waiting_for_poll(sample.sampled_at) { return; }
        let old = (self.duty, self.guard.state);
        self.guard.update(sample, Instant::now());
        self.duty = self.guard.load();
        let status = (self.duty, self.guard.state);
        if old == status { return; }
        if self.guard.state == ThermalState::Missing {
            self.pacer.reset();
        }
        if let Some(tx) = &self.status {
            tx.send_replace(status);
            // The live panel owns this warning. Speed tests have no panel.
            if self.guard.state == ThermalState::Missing {
                return;
            }
        }
        let hottest = self.guard.hottest.map_or_else(|| "N/A".to_string(), |v| format!("{v:.1}°C"));
        self.notice(format!("{} | hottest {hottest} | duty {}%", self.guard.state.label(), self.duty));
    }

    fn ready_to_launch(&mut self, until: Option<Instant>) -> bool {
        loop {
            #[cfg(windows)]
            self.refresh_limit();
            let now = Instant::now();
            if until.is_some_and(|end| now >= end) { return false; }
            let delay = if self.duty == 0 {
                self.pacer.reset();
                Duration::from_millis(100)
            } else {
                self.pacer.delay(now)
            };
            if delay.is_zero() { return true; }
            let delay = delay.min(Duration::from_millis(200));
            let delay = until.map_or(delay, |end| delay.min(end - now));
            if self.pause.interrupted(delay) { return false; }
        }
    }

    fn notice(&self, text: String) {
        let line = format!("GPU {} | {text}", self.index);
        if let Some(tx) = &self.history {
            let _ = tx.try_send(line);
        } else {
            println!("{line}");
        }
    }

    fn report(&self, d: Decision) {
        let batch = if d.measured_size == d.size {
            format!("batch {}", d.size)
        } else {
            format!("batch {} | measured on {}", d.size, d.measured_size)
        };
        self.notice(format!("{batch} | {:.2} MH/s | p95 {:.3} ms | {}",
            d.rate / 1e6, d.p95.as_secs_f64()*1000., d.reason));
    }

    fn resize(&mut self, count: usize) -> Result<()> {
        // In-order dispatches have already completed. Keep the old allocation and
        // binding alive until the new buffer is usable.
        let offsets = unsafe { Buffer::create(&self.context, CL_MEM_WRITE_ONLY, count, null_mut())? };
        unsafe { self.kernel.set_arg(3, &offsets.get())? };
        self.offsets = offsets;
        self.capacity = count;
        self.peak_capacity = self.peak_capacity.max(count);
        Ok(())
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    fn set_work(&mut self, pre_hash: &Hash, target: &Hash) -> Result<()> {
        let words = job::words(pre_hash, target);
        // The slice covers the whole device buffer and the transfer is blocking.
        unsafe { self.queue.enqueue_write_buffer(&mut self.job, CL_BLOCKING, 0, &words, &[])? };
        Ok(())
    }

    fn batch(&mut self, first: u64, count: usize) -> Result<Duration> {
        assert!((1..=self.capacity).contains(&count));
        let mut found = [0_u32];
        let start = Instant::now();
        // Work-item count bounds writes to offsets, even if every digest matches.
        // This in-order queue completes the kernel before the blocking read.
        unsafe {
            if self.blocking_reset {
                self.queue.enqueue_write_buffer(&mut self.found, CL_BLOCKING, 0, &found, &[])?;
            } else if let Err(error) = self.queue.enqueue_fill_buffer(&mut self.found, &[0u32], 0, 4, &[]) {
                self.blocking_reset = true;
                self.notice(format!("GPU counter reset failed ({error}), using blocking writes"));
                self.queue.enqueue_write_buffer(&mut self.found, CL_BLOCKING, 0, &found, &[])?;
            }
            self.kernel.set_arg(1, &first)?;
            let timing = self.pending_job.map(|(id, at, wait)| (id, at.elapsed(), wait));
            self.queue.enqueue_nd_range_kernel(self.kernel.get(), 1, null(), &count, null(), &[])?;
            #[cfg(test)]
            if let Some(notify) = self.after_dispatch.take() {
                notify();
            }
            if let Some((id, switch, wait)) = timing {
                self.pending_job = None;
                eprintln!("AMD_TIMING job={id} switch_us={} wait_us={}", switch.as_micros(), wait.as_micros());
            }
            self.queue.enqueue_read_buffer(&self.found, CL_BLOCKING, 0, &mut found, &[])?;
        }
        let found = found[0] as usize;
        ensure!(found <= count, "AMD kernel returned too many matching nonces");
        // Only materialize actual hits on the host, including dense jobs.
        self.results.clear();
        self.results.try_reserve(found)?;
        self.results.resize(found, 0);
        if found > 0 {
            // Results are bounded by count above and the host slice outlives the blocking read.
            unsafe { self.queue.enqueue_read_buffer(&self.offsets, CL_BLOCKING, 0, &mut self.results, &[])? };
        }
        Ok(start.elapsed())
    }

    // The offline speed test and the live worker use the same dispatch path.
    // A failed attempt never publishes offsets or advances the range.
    fn cycle(&mut self, first: u64, end: u64) -> Result<(usize, Duration)> {
        let mut rebind = false;
        loop {
            let size = self.tuner.size();
            let count = ((end - first).min((size - 1) as u64) + 1) as usize;
            let start = Instant::now();
            let attempt = if rebind || self.capacity < count {
                self.resize(size)
            } else {
                Ok(())
            }.and_then(|()| self.batch(first, count));
            match attempt {
                Ok(elapsed) => {
                    self.pacer.charge(start, elapsed, self.duty);
                    if count == size {
                        let previous = self.tuner.selected();
                        let ready = self.tuner.ready();
                        if let Some(d) = self.tuner.observe(elapsed) {
                            if self.trace || !ready || d.size != previous || d.size == MIN_BATCH {
                                self.report(d);
                            }
                            if self.capacity > d.size {
                                // Shrinking is optional. A failed shrink leaves the larger buffer valid.
                                if let Err(e) = self.resize(d.size) {
                                    self.notice(format!("retaining larger buffer: {e}"));
                                }
                            }
                        }
                    }
                    return Ok((count, elapsed));
                }
                Err(error) => {
                    let d = self.tuner.failed().with_context(|| format!("AMD batch {size}: {error:#}"))?;
                    self.notice(format!("batch {size} failed: {error:#}"));
                    self.report(d);
                    // Some drivers defer allocation to the first dispatch.
                    // Retry even a failed rebind at smaller sizes, down to MIN_BATCH.
                    rebind = self.capacity > d.size;
                }
            }
        }
    }

    pub(crate) fn search(
        &mut self,
        pre_hash: &Hash,
        target: &Hash,
        range: RangeInclusive<u64>,
        completed: &AtomicU64,
        send: &ShareSender,
    ) -> Result<u64> {
        self.set_work(pre_hash, target).context("cannot transfer the job to the AMD GPU")?;
        let mut first = *range.start();
        let end = *range.end();
        let mut hashes = 0_u64;
        while !send.stopped() && self.ready_to_launch(None) && !send.stopped() {
            let (count, _) = self.cycle(first, end).context("AMD SHA-256 dispatch failed")?;
            hashes = hashes.saturating_add(count as u64);
            completed.fetch_add(count as u64, Ordering::Relaxed);
            if !send.submit_gpu_batch(pre_hash, target, first, count, &self.results)? {
                return Ok(hashes);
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
    // Change the prefix without changing the target, then return to the first job.
    let cases = [
        (pre_hash, 0, MIN_BATCH, sparse),
        ([0; 32], u64::from(u32::MAX) - 511, 1_031, sparse),
        ([255; 32], u64::MAX - 129, 130, [u8::MAX; 32]),
        (pre_hash, boundary, 1, hash_nonce(&pre_hash, boundary)),
    ];
    for (pre_hash, first, count, target) in cases {
        gpu.set_work(&pre_hash, &target)?;
        gpu.batch(first, count)?;
        let mut found = gpu.results.clone();
        found.sort_unstable();
        let expected: Vec<_> = (0..count as u32)
            .filter(|&offset| hash_nonce(&pre_hash, first + u64::from(offset)) <= target)
            .collect();
        ensure!(found == expected, "AMD SHA-256 did not match CPU results at nonce {first}");
    }
    let hashes: usize = cases.iter().map(|(_, _, count, _)| count).sum();
    println!("{}: OpenCL and CPU results match for {hashes} nonces", gpu.name());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "requires a local AMD GPU with OpenCL"]
    fn replacing_any_prefix_byte_or_only_the_target_matches_cpu() -> Result<()> {
        let mut gpu = GpuMiner::new(0)?;
        let original = core::array::from_fn(|i| i as u8);
        let first = (1_u64 << 32) - 128;
        let fixed = [0x5a; 32];
        for i in 0..32 {
            let mut changed = original;
            changed[i] ^= 0xff;
            for (prefix, target) in [
                (original, fixed),
                (changed, fixed),
                (changed, hash_nonce(&changed, first + i as u64)),
            ] {
                gpu.set_work(&prefix, &target)?;
                gpu.batch(first, 257)?;
                gpu.results.sort_unstable();
                let expected: Vec<u32> = (0..257)
                    .filter(|&n| hash_nonce(&prefix, first + u64::from(n)) <= target)
                    .collect();
                assert_eq!(gpu.results, expected, "preHash byte {i}, target {target:?}");
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn same_bus_in_another_pci_domain_is_not_a_unique_thermal_sensor() {
        let card = PciAddress { domain: 0, bus: 1, device: 0, function: 0 };
        let other = PciAddress { domain: 1, ..card };
        assert_eq!(card.unique([card].into_iter()), Some(card));
        assert_eq!(card.unique([card, other].into_iter()), None);
        assert_eq!(other.unique([other].into_iter()), None);
    }

    #[test]
    #[ignore = "requires a local AMD GPU with OpenCL"]
    fn full_batches_and_partial_tails_match_cpu_through_u64_max() -> Result<()> {
        let mut device = inventory()?.remove(0);
        let pre = std::array::from_fn(|i| i as u8);
        let mut target = [255; 32];
        target[0] = 0;
        target[1] = 15;
        // A small partial tail after each of the three candidate sizes.
        let first = u64::MAX - (1 << 23) - 16;
        let expected: Vec<_> = (first..=u64::MAX)
            .filter(|&n| hash_nonce(&pre, n) <= target).collect();
        assert!(expected.len() > 64);
        for power in [17, 21, 22, 23] {
            let size = 1 << power;
            device.batch = Some(size);
            for blocking in [false, true] {
                let mut gpu = GpuMiner::configured(&device, DEFAULT_LIMIT, blocking)?;
                let completed = AtomicU64::new(0);
                let (tx, mut rx) = ShareSender::channel(expected.len() + 1, target);
                let result = std::thread::scope(|scope| {
                    let reader = scope.spawn(move || {
                        let mut actual = Vec::new();
                        while let Some(n) = rx.blocking_recv() { actual.push(n); }
                        actual.sort_unstable();
                        actual
                    });
                    let count = gpu.search(&pre, &target, first..=u64::MAX, &completed, &tx);
                    drop(tx);
                    (count, reader.join().unwrap())
                });
                assert_eq!(result.0?, (1 << 23) + 17);
                assert_eq!(completed.load(Ordering::Relaxed), (1 << 23) + 17);
                assert_eq!(result.1, expected);
                assert_eq!(gpu.blocking_reset, blocking);
                // Every item hits, including a partial work group at the end.
                gpu.set_work(&pre, &[255; 32])?;
                let n = size - 17;
                gpu.batch(u64::MAX - (n - 1) as u64, n)?;
                let mut seen = vec![false; n];
                assert_eq!(gpu.results.len(), n);
                for &offset in &gpu.results {
                    assert!(!std::mem::replace(&mut seen[offset as usize], true));
                }
            }
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires a local AMD GPU with OpenCL"]
    async fn missing_readings_release_a_thermal_pause_and_notify_only_the_panel() -> Result<()> {
        use crate::amd_telemetry::Sensors;
        use tokio::sync::watch;
        let (temps, monitor) = watch::channel(vec![Sensors::default()]);
        let (history, mut lines) = mpsc::channel(32);
        let mut card = inventory()?.remove(0);
        card.monitor = Some((monitor, 0));
        card.limits.load = 2;
        let (tx, panel) = watch::channel((2, ThermalState::Starting));
        card.status = Some(tx);
        card.history = Some(history);
        let mut gpu = GpuMiner::from_device(&card)?;
        gpu.set_work(&[0; 32], &[0; 32])?;
        for first in [0, 17] {
            temps.send_replace(vec![Sensors {
                temperature: Some(86.), sampled_at: Some(Instant::now()), ..Sensors::default()
            }]);
            gpu.refresh_limit();
            assert_eq!(gpu.duty, 0);
            assert_eq!(*panel.borrow(), (0, ThermalState::Cooling));
            temps.send_replace(vec![Sensors::default()]);
            for _ in 0..3 {
                gpu.refresh_limit();
                assert_eq!(gpu.duty, 2);
                assert_eq!(*panel.borrow(), (2, ThermalState::Missing));
            }
            assert!(gpu.ready_to_launch(Some(Instant::now() + Duration::from_secs(1))));
            assert_eq!(gpu.cycle(first, first + 16)?.0, 17);
        }
        while let Ok(line) = lines.try_recv() {
            assert!(!line.contains(ThermalState::Missing.label()), "{line}");
        }
        Ok(())
    }

    #[cfg(windows)]
    #[tokio::test]
    #[ignore = "requires a local AMD GPU with OpenCL"]
    async fn a_paused_card_only_resumes_the_latest_range_after_fresh_cool_samples() -> Result<()> {
        use crate::{amd_telemetry::Sensors, mining::{Backend, MiningJob}};
        use tokio::{sync::watch, time::{sleep, timeout}};

        // Only the sensor stream is simulated. The resumed job dispatches
        // 17 real work-items through the same OpenCL path as the worker.
        let sample = |t| vec![Sensors {
            temperature: Some(t), sampled_at: Some(Instant::now()), ..Sensors::default()
        }];
        let (temps, monitor) = watch::channel(sample(90.));
        let (tx, mut status) = watch::channel((2,ThermalState::Starting));
        let mut card = inventory()?.remove(0);
        card.limits.load = 2;
        card.monitor = Some((monitor,0));
        card.status = Some(tx);
        let completed = Arc::new(AtomicU64::default());
        let backend = Backend::Amd {
            gpu: Arc::new(std::sync::Mutex::new(GpuMiner::from_device(&card)?)),
            completed: completed.clone(),
        };
        temps.send_replace(sample(90.));
        let block = crate::mining::BlockTemplate { pre_hash: [42; 32], ..Default::default() };
        let job = |id, start| MiningJob::start(id, block, [255;32], start..=start+16,
            &backend, Instant::now(), Duration::ZERO);
        let first = job(1, 0);
        timeout(Duration::from_secs(2),status.changed()).await??;
        assert_eq!(*status.borrow(), (0,ThermalState::Cooling));
        assert_eq!(timeout(Duration::from_secs(1), first.finish()).await??.hashes,0);
        let mut second = job(2, 1000);
        temps.send_replace(sample(85.));
        sleep(Duration::from_millis(250)).await;
        assert_eq!(completed.load(Ordering::Relaxed),0);
        temps.send_replace(sample(84.9));
        let mut results = timeout(Duration::from_secs(2), async {
            let mut results = Vec::new();
            while let Some(nonce) = second.shares.recv().await {
                results.push(nonce);
            }
            results
        }).await?;
        results.sort_unstable();
        assert_eq!(results, (1000..=1016).collect::<Vec<_>>());
        assert_eq!(second.finish().await?.hashes,17);
        assert_eq!(completed.load(Ordering::Relaxed),17);
        Ok(())
    }
}
