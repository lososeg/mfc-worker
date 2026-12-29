use std::{thread, time::Duration};

use tokio::sync::watch;

#[cfg(any(target_os = "linux", target_os = "android"))]
#[path = "cpu_telemetry/unix.rs"]
mod platform;
#[cfg(target_os = "macos")]
#[path = "cpu_telemetry/macos.rs"]
mod platform;
#[cfg(windows)]
#[path = "cpu_telemetry/windows.rs"]
mod platform;

#[derive(Clone, Copy, Default)]
pub(crate) struct Sensors {
    #[cfg(windows)]
    pub(crate) sampled_at: Option<std::time::Instant>,
    pub(crate) cpu_temperature: Option<f64>,
    pub(crate) load: Option<f64>,
    pub(crate) clock_mhz: Option<u64>,
    pub(crate) memory_percent: Option<f64>,
    #[cfg(windows)]
    pub(crate) thermal_zone: Option<f64>,
    #[cfg(target_os = "android")]
    pub(crate) battery_temperature: Option<f64>,
    #[cfg(target_os = "android")]
    pub(crate) battery_percent: Option<u64>,
    #[cfg(target_os = "android")]
    pub(crate) thermal_status: Option<&'static str>,
}

#[cfg(windows)]
impl crate::control::thermal::Temperature for Sensors {
    fn fresh_temperature(self, now: std::time::Instant) -> Option<(std::time::Instant, f64)> {
        let stamp = self.sampled_at?;
        if now.saturating_duration_since(stamp) >= Duration::from_secs(3) {
            return None;
        }
        // Generic ACPI zones are not processor temperatures.
        let temp = self.cpu_temperature.and_then(valid_temperature).filter(|c| *c > 0.)?;
        Some((stamp, temp))
    }
}

pub(crate) fn monitor() -> watch::Receiver<Sensors> {
    let (sender, receiver) = watch::channel(Sensors::default());
    #[cfg(any(windows, target_os = "linux", target_os = "android", target_os = "macos"))]
    thread::spawn(move || {
        let mut monitor = platform::Monitor::default();
        while !sender.is_closed() {
            let sample = monitor.sample();
            if sender.send(sample).is_err() {
                break;
            }
            thread::sleep(Duration::from_secs(if cfg!(windows) { 1 } else { 2 }));
        }
    });
    #[cfg(not(any(windows, target_os = "linux", target_os = "android", target_os = "macos")))]
    drop(sender);
    receiver
}

#[derive(Clone, Copy)]
struct CpuTimes {
    busy: u64,
    idle: u64,
}

impl CpuTimes {
    fn load_since(self, previous: Self) -> Option<f64> {
        let busy = self.busy.checked_sub(previous.busy)?;
        let idle = self.idle.checked_sub(previous.idle)?;
        let total = busy.checked_add(idle)?;
        (total > 0).then(|| busy as f64 * 100.0 / total as f64)
    }
}

fn valid_temperature(value: f64) -> Option<f64> {
    (-40.0..=150.0).contains(&value).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn usage_uses_counter_deltas_and_rejects_stale_counters() {
        let start = CpuTimes {
            busy: 100,
            idle: 1_000,
        };
        assert_eq!(
            CpuTimes {
                busy: 115,
                idle: 1_005
            }
            .load_since(start),
            Some(75.0)
        );
        assert_eq!(start.load_since(start), None);
        assert_eq!(
            CpuTimes {
                busy: 99,
                idle: 2_000
            }
            .load_since(start),
            None
        );
    }
}
