use std::{
    fs,
    path::{Path, PathBuf},
};

use super::{CpuTimes, Sensors, valid_temperature};

#[cfg(target_os = "android")]
#[path = "android.rs"]
mod android;

#[derive(Default)]
pub(super) struct Monitor {
    previous: Option<CpuTimes>,
    #[cfg(target_os = "android")]
    thermal: Option<android::ThermalMonitor>,
    #[cfg(target_os = "android")]
    thermal_checked: bool,
}

impl Monitor {
    pub(super) fn sample(&mut self) -> Sensors {
        let load = fs::read_to_string("/proc/stat")
            .ok()
            .and_then(|text| cpu_times(&text))
            .and_then(|current| {
                self.previous
                    .replace(current)
                    .and_then(|last| current.load_since(last))
            });
        let clock_mhz = children("/sys/devices/system/cpu/cpufreq", "policy")
            .filter_map(|path| number::<u64>(path.join("scaling_cur_freq")))
            .filter(|&khz| khz > 0)
            .max()
            .map(|khz| khz / 1_000);
        let readings = Sensors {
            cpu_temperature: cpu_temperature(),
            load,
            clock_mhz,
            memory_percent: fs::read_to_string("/proc/meminfo")
                .ok()
                .and_then(|text| memory_percent(&text)),
            ..Sensors::default()
        };
        #[cfg(target_os = "android")]
        let readings = {
            let mut readings = readings;
            if !self.thermal_checked {
                self.thermal = android::ThermalMonitor::open();
                self.thermal_checked = true;
            }
            readings.thermal_status = self
                .thermal
                .as_ref()
                .and_then(android::ThermalMonitor::status);
            let battery = children("/sys/class/power_supply", "").find(|path| {
                fs::read_to_string(path.join("type")).is_ok_and(|value| value.trim() == "Battery")
            });
            if let Some(battery) = battery {
                readings.battery_temperature = number::<f64>(battery.join("temp"))
                    .and_then(|value| valid_temperature(value / 10.0));
                readings.battery_percent =
                    number::<u64>(battery.join("capacity")).filter(|&value| value <= 100);
            }
            readings
        };
        readings
    }
}

fn cpu_times(text: &str) -> Option<CpuTimes> {
    let mut fields = text.lines().next()?.split_whitespace();
    if fields.next()? != "cpu" {
        return None;
    }
    // guest/guest_nice are already included in user/nice.
    let mut times = fields.take(8).map(str::parse::<u64>);
    let [user, nice, system, idle] = std::array::from_fn(|_| times.next());
    let busy = user?.ok()? + nice?.ok()? + system?.ok()?;
    let idle = idle?.ok()? + times.next().transpose().ok()?.unwrap_or(0);
    let other_busy = times
        .try_fold(0, |total, tick| tick.map(|tick| total + tick))
        .ok()?;
    Some(CpuTimes {
        busy: busy + other_busy,
        idle,
    })
}

fn memory_percent(text: &str) -> Option<f64> {
    let field = |name| {
        text.lines().find_map(|line| {
            line.strip_prefix(name)?
                .split_whitespace()
                .next()?
                .parse::<u64>()
                .ok()
        })
    };
    let total = field("MemTotal:")?;
    let available = field("MemAvailable:")?;
    (total > 0 && available <= total).then(|| (total - available) as f64 * 100.0 / total as f64)
}

fn cpu_temperature() -> Option<f64> {
    let zone_temperatures = children("/sys/class/thermal", "thermal_zone").filter_map(|path| {
        let label = fs::read_to_string(path.join("type")).ok()?;
        cpu_zone(label.trim())
            .then(|| number::<f64>(path.join("temp")))
            .flatten()
    });
    let hwmon_temperatures = children("/sys/class/hwmon", "hwmon")
        .filter(|path| {
            fs::read_to_string(path.join("name"))
                .is_ok_and(|name| matches!(name.trim(), "coretemp" | "k10temp" | "zenpower"))
        })
        .flat_map(|path| children(path, "temp"))
        .filter(|path| {
            path.file_name()
                .is_some_and(|name| name.to_string_lossy().ends_with("_input"))
        })
        .filter_map(number::<f64>);
    zone_temperatures
        .chain(hwmon_temperatures)
        .filter_map(|millidegrees| valid_temperature(millidegrees / 1_000.0))
        .max_by(f64::total_cmp)
}

fn cpu_zone(label: &str) -> bool {
    let label = label.to_ascii_lowercase();
    matches!(
        label.as_str(),
        "x86_pkg_temp" | "cpu" | "cpu-thermal" | "cpu_thermal"
    ) || ["cpu", "cpuss"].iter().any(|prefix| {
        label.strip_prefix(prefix).is_some_and(|suffix| {
            suffix.starts_with(['-', '_']) || suffix.starts_with(|c: char| c.is_ascii_digit())
        })
    })
}

fn children(path: impl AsRef<Path>, prefix: &'static str) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(path)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(move |entry| entry.file_name().to_string_lossy().starts_with(prefix))
        .map(|entry| entry.path())
}

fn number<T: std::str::FromStr>(path: impl AsRef<Path>) -> Option<T> {
    fs::read_to_string(path).ok()?.trim().parse().ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cpu_load_ignores_guest_ticks_and_counts_io_wait_as_idle() {
        let first = cpu_times("cpu 100 20 30 400 0 10 10 0 0 0\n").unwrap();
        let next = cpu_times("cpu 110 20 40 410 10 10 10 0 10 0\n").unwrap();
        assert_eq!(next.load_since(first), Some(50.0));
        assert!(cpu_times("cpu 1 2").is_none());
    }

    #[test]
    fn sensor_labels_keep_battery_and_gpu_out_of_cpu_temperature() {
        assert!(cpu_zone("cpu0-thermal"));
        assert!(cpu_zone("x86_pkg_temp"));
        assert!(!cpu_zone("Battery"));
        assert!(!cpu_zone("gpu-thermal"));
        assert_eq!(
            memory_percent("MemTotal: 800 kB\nMemAvailable: 200 kB\n"),
            Some(75.0)
        );
    }
}
