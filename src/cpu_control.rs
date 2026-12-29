use std::{
    sync::{
        Mutex, MutexGuard,
        atomic::{AtomicU8, Ordering},
    },
    time::{Duration, Instant},
};

use crate::{args::Limits, control::Pacer, cpu_hash::CpuHash, mining::ShareSender};
#[cfg(windows)]
use crate::{
    control::{Guard, thermal::State},
    cpu_telemetry::Sensors,
};

// One temperature limit for the package, one active-time budget per mining
// thread. Both survive a job replacement or a pool reconnect.
pub(crate) struct CpuControl {
    pub(crate) batch: usize,
    pub(crate) hash: CpuHash,
    duty: AtomicU8,
    pacers: Vec<Mutex<Pacer>>,
    #[cfg(windows)]
    guard: Mutex<Guard>,
}

impl CpuControl {
    pub(crate) fn new(threads: usize, batch: usize, limits: Limits, hash: CpuHash) -> Self {
        Self {
            batch,
            hash,
            duty: AtomicU8::new(limits.load),
            pacers: (0..threads).map(|_| Mutex::default()).collect(),
            #[cfg(windows)]
            guard: Mutex::new(Guard::new(limits)),
        }
    }

    pub(crate) fn pacer(&self, lane: usize) -> MutexGuard<'_, Pacer> {
        self.pacers[lane].lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn ready(&self, pacer: &mut Pacer, send: &ShareSender) -> Option<u8> {
        const RECHECK: Duration = Duration::from_millis(100);
        while !send.stopped() {
            let duty = self.duty.load(Ordering::Relaxed);
            if duty == 100 {
                return Some(duty);
            }
            let delay = if duty == 0 {
                pacer.reset();
                RECHECK
            } else {
                let delay = pacer.delay(Instant::now());
                if delay.is_zero() {
                    return Some(duty);
                }
                delay.min(RECHECK)
            };
            if send.wait(delay) {
                break;
            }
        }
        None
    }

    #[cfg(windows)]
    fn update(&self, sample: Sensors, now: Instant, trace: bool) {
        let mut guard = self.guard.lock().unwrap();
        if guard.waiting_for_poll(sample.sampled_at) {
            return;
        }
        guard.update(sample, now);
        self.duty.store(guard.load(), Ordering::Relaxed);
        if trace {
            let (temp, duty) = (guard.hottest, guard.load());
            drop(guard);
            let temp = temp.map_or_else(|| "NA".to_string(), |t| format!("{t:.1}"));
            eprintln!("CPU_THERMAL temp={temp} duty={duty}");
        }
    }

    #[cfg(windows)]
    pub(crate) fn monitor(
        self: &std::sync::Arc<Self>,
        mut sensors: tokio::sync::watch::Receiver<Sensors>,
    ) {
        if self.guard.lock().unwrap().state == State::Off {
            return;
        }
        let control = std::sync::Arc::downgrade(self);
        let trace = std::env::var_os("MFC_CPU_TIMINGS").as_deref() == Some("1".as_ref());
        tokio::spawn(async move {
            // Recheck freshness even when a WMI query stalls.
            loop {
                let Some(cpu) = control.upgrade() else { break };
                cpu.update(*sensors.borrow_and_update(), Instant::now(), trace);
                drop(cpu);
                if let Ok(Err(_)) =
                    tokio::time::timeout(Duration::from_millis(1100), sensors.changed()).await
                {
                    if let Some(cpu) = control.upgrade() {
                        cpu.update(Sensors::default(), Instant::now(), trace);
                    }
                    break;
                }
            }
        });
    }

    pub(crate) fn append_status(&self, panel: &mut Vec<String>) {
        let duty = self.duty.load(Ordering::Relaxed);
        let line = format!("Batch={} | Duty={duty}%", self.batch);
        #[cfg(windows)]
        let line = format!("{line} | {}", self.guard.lock().unwrap().state.label());
        panel.push(line);
    }
}

#[cfg(test)]
impl Default for CpuControl {
    fn default() -> Self {
        Self::new(
            4,
            crate::args::DEFAULT_CPU_BATCH,
            Limits::default(),
            CpuHash::Sha2,
        )
    }
}

#[cfg(all(test, windows))]
mod tests {
    use super::*;
    use crate::mining::{Backend, BlockTemplate, MiningJob};
    use std::{num::NonZeroUsize, sync::Arc};
    use tokio::time::timeout;

    fn reading(at: Instant, temp: f64) -> Sensors {
        Sensors {
            sampled_at: Some(at),
            cpu_temperature: Some(temp),
            ..Sensors::default()
        }
    }

    #[test]
    fn one_change_per_sample_across_threads_and_warning_only_for_missing_cpu_temperature() {
        let cpu = CpuControl::new(
            8,
            512,
            Limits {
                load: 75,
                max_temp: Some(85),
            },
            CpuHash::Sha2,
        );
        let start = Instant::now();
        for (i, (temp, expected)) in [
            (86., 73),
            (85., 73),
            (87., 71),
            (84., 73),
            (80., 75),
            (80., 75),
        ]
        .into_iter()
        .enumerate()
        {
            let now = start + Duration::from_secs(i as u64);
            for _ in 0..8 {
                cpu.update(reading(now, temp), now, false);
                assert_eq!(cpu.duty.load(Ordering::Relaxed), expected);
            }
        }
        let now = start + Duration::from_secs(6);
        for sample in [
            Sensors {
                thermal_zone: Some(100.),
                sampled_at: Some(now),
                ..Sensors::default()
            },
            reading(now - Duration::from_secs(3), 99.),
            reading(now, 0.),
            reading(now, f64::NAN),
        ] {
            cpu.update(reading(now, 95.), now, false);
            cpu.update(sample, now, false);
            let mut panel = Vec::new();
            cpu.append_status(&mut panel);
            assert!(panel[0].contains("Duty=75%"));
            assert!(panel[0].contains("warning: no fresh temperature"));
        }
        cpu.update(reading(now, 91.), now, false);
        assert_eq!(cpu.duty.load(Ordering::Relaxed), 73);
        let mut panel = Vec::new();
        cpu.append_status(&mut panel);
        assert!(!panel[0].contains("warning"));
    }

    #[test]
    fn temperature_off_keeps_requested_cpu_load_without_warnings() {
        let cpu = CpuControl::new(
            1,
            4096,
            Limits {
                load: 62,
                max_temp: None,
            },
            CpuHash::Sha2,
        );
        let now = Instant::now();
        for sample in [Sensors::default(), reading(now, 110.)] {
            cpu.update(sample, now, false);
            assert_eq!(cpu.duty.load(Ordering::Relaxed), 62);
            assert_eq!(cpu.guard.lock().unwrap().state, State::Off);
        }
    }

    #[tokio::test]
    async fn paused_cpu_yields_to_replacement_and_resumes_only_the_latest_range() {
        let control = Arc::new(CpuControl::new(
            8,
            64,
            Limits {
                load: 2,
                max_temp: Some(85),
            },
            CpuHash::Prefix8,
        ));
        let now = Instant::now();
        control.update(reading(now, 86.), now, false);
        assert_eq!(control.duty.load(Ordering::Relaxed), 0);
        let backend = Backend::Cpu {
            threads: NonZeroUsize::new(8).unwrap(),
            completed: Arc::default(),
            control: control.clone(),
        };
        let template = BlockTemplate::default();
        let job = |id, first| {
            MiningJob::start(
                id,
                template,
                [255; 32],
                first..=first + 15,
                &backend,
                Instant::now(),
                Duration::ZERO,
            )
        };
        timeout(Duration::from_secs(3), async {
            let mut first = job(1, 0);
            assert!(
                timeout(Duration::from_millis(30), first.shares.recv())
                    .await
                    .is_err()
            );
            assert_eq!(first.final_candidate(&template).await, None);
            assert_eq!(first.finish().await.unwrap().hashes, 0);
            let mut second = job(2, 16);
            let at = now + Duration::from_secs(1);
            control.update(reading(at, 85.), at, false);
            assert_eq!(control.duty.load(Ordering::Relaxed), 0);
            let at = at + Duration::from_secs(1);
            control.update(reading(at, 84.), at, false);
            let mut results = vec![];
            while let Some(nonce) = second.shares.recv().await {
                results.push(nonce);
            }
            results.sort_unstable();
            assert_eq!(results, (16..=31).collect::<Vec<_>>());
            assert_eq!(second.finish().await.unwrap().hashes, 16);
        })
        .await
        .unwrap();
    }
}
