use super::{GpuMiner, MIN_BATCH, inventory};
use crate::args::{AmdLimits, DeviceSelection};
use anyhow::{Result, ensure};
use std::time::{Duration, Instant};

pub(crate) fn speed_test(
    devices: DeviceSelection,
    batch: Option<usize>,
    limits: AmdLimits,
    seconds: u64,
    limit_ms: u64,
    blocking_reset: bool,
) -> Result<()> {
    let cards = inventory()?;
    for index in devices.resolve(cards.len())? {
        let mut card = cards[index].clone();
        card.batch = batch;
        card.limits = limits;
        println!(
            "GPU {index} | {} | OpenCL driver {} | {} | reset={}",
            card.name,
            card.device.driver_version()?,
            if batch.is_some() {
                "fixed".to_owned()
            } else {
                format!("auto limit={limit_ms}ms")
            },
            if blocking_reset { "blocking" } else { "fill" }
        );
        #[cfg(windows)]
        let sensors = crate::amd_telemetry::monitor(vec![
            card.pci
                .and_then(|pci| pci.unique(cards.iter().filter_map(|card| card.pci))),
        ]);
        #[cfg(windows)]
        {
            card.monitor = Some((sensors.clone(), 0));
        }
        match limits.max_temp {
            Some(limit) => println!("GPU {index} | max temperature {limit}°C"),
            None => println!("GPU {index} | temperature control off"),
        }
        println!("GPU {index} | requested duty {}%", limits.load);
        #[cfg(target_os = "linux")]
        if limits.max_temp.is_some() {
            println!("GPU {index} | {}", super::NO_TEMPERATURE);
        }
        let mut gpu = GpuMiner::configured(&card, Duration::from_millis(limit_ms), blocking_reset)?;
        gpu.set_work(&std::array::from_fn(|i| i as u8), &[0; 32])?;
        let mut first = 0_u64;
        let warmup = Instant::now();
        while !gpu.tuner.ready() || warmup.elapsed() < Duration::from_secs(2) {
            if !gpu.ready_to_launch(Some(Instant::now() + Duration::from_secs(30))) {
                ensure!(
                    gpu.duty > 0,
                    "GPU {index} still cooling after 30 s of warm-up"
                );
                continue;
            }
            let (count, _) = gpu.cycle(first, u64::MAX)?;
            first += count as u64;
        }
        for power in MIN_BATCH.ilog2()..=gpu.tuner.ceiling().ilog2() {
            let size = 1usize << power;
            if let Some((rate, p95)) = gpu.tuner.measurement(size) {
                println!(
                    "GPU {index} | candidate={size} MH/s={:.2} p95_ms={:.3}",
                    rate / 1e6,
                    p95.as_secs_f64() * 1000.
                );
            }
        }
        let initial = gpu.tuner.selected();
        let start_nonce = first;
        let mut samples = Vec::new();
        let duration = Duration::from_secs(seconds);
        let start = Instant::now();
        let interval = Duration::from_secs(if gpu.trace { 1 } else { 10 });
        let mut next = interval;
        let mut last = Duration::ZERO;
        let mut last_nonce = first;
        let mut busy = Duration::ZERO;
        let mut last_busy = Duration::ZERO;
        while start.elapsed() < duration {
            if gpu.ready_to_launch(Some(start + duration.min(next))) {
                let (count, elapsed) = gpu.cycle(first, u64::MAX)?;
                ensure!(
                    gpu.results.is_empty(),
                    "unexpected result in the zero-target speed test"
                );
                first += count as u64;
                samples.push(elapsed);
                busy += elapsed;
            }
            let time = start.elapsed();
            if time >= next {
                #[cfg(windows)]
                let extra = crate::multi_gpu::render_amd_sensors(sensors.borrow()[0]);
                #[cfg(not(windows))]
                let extra = "";
                println!(
                    "GPU {index} | {:.0}s {:.2} MH/s | batch {} | interval_MHs={:.2} duty={} busy_pct={:.2} {extra}",
                    time.as_secs_f64(),
                    (first - start_nonce) as f64 / time.as_secs_f64() / 1e6,
                    gpu.tuner.selected(),
                    (first - last_nonce) as f64 / (time - last).as_secs_f64() / 1e6,
                    gpu.duty,
                    100.0 * (busy - last_busy).as_secs_f64() / (time - last).as_secs_f64()
                );
                last_nonce = first;
                last = time;
                last_busy = busy;
                while next <= time {
                    next += interval;
                }
            }
        }
        let elapsed = start.elapsed().as_secs_f64();
        let hashes = first - start_nonce;
        ensure!(
            !samples.is_empty(),
            "GPU {index} completed no cycles during measurement"
        );
        samples.sort_unstable();
        let quantile =
            |pct: usize| samples[(samples.len() * pct).div_ceil(100) - 1].as_secs_f64() * 1000.;
        println!(
            "GPU {index} | RESULT initial={initial} batch={} nonces={hashes} seconds={elapsed:.6} MH/s={:.2} p50_ms={:.3} p95_ms={:.3} samples={} offsets_MiB={:.2} peak_buffer_MiB={:.2} busy_pct={:.2} reset={}",
            gpu.tuner.selected(),
            hashes as f64 / elapsed / 1e6,
            quantile(50),
            quantile(95),
            samples.len(),
            gpu.capacity as f64 / 262144.,
            gpu.peak_capacity as f64 / 262144.,
            busy.as_secs_f64() * 100. / elapsed,
            if gpu.blocking_reset {
                "blocking"
            } else {
                "fill"
            }
        );
    }
    Ok(())
}
