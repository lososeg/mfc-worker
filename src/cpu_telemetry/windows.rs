use std::{
    mem::{size_of, size_of_val},
    ptr::null_mut,
    time::{Duration, Instant},
};

use serde::Deserialize;
use windows_sys::Win32::{
    Foundation::FILETIME,
    System::{
        Power::{CallNtPowerInformation, ProcessorInformation},
        SystemInformation::{GetSystemInfo, GlobalMemoryStatusEx, MEMORYSTATUSEX, SYSTEM_INFO},
        Threading::GetSystemTimes,
    },
};
use wmi::WMIConnection;

use super::{CpuTimes, Sensors, valid_temperature};

#[derive(Default)]
pub(super) struct Monitor {
    previous: Option<CpuTimes>,
    last_temperature_poll: Option<Instant>,
    temperatures: (Option<f64>, Option<f64>),
}

impl Monitor {
    pub(super) fn sample(&mut self) -> Sensors {
        let load = system_times().and_then(|current| {
            self.previous
                .replace(current)
                .and_then(|last| current.load_since(last))
        });
        if self
            .last_temperature_poll
            .is_none_or(|last| last.elapsed() >= Duration::from_secs(10))
        {
            self.temperatures = temperatures();
            self.last_temperature_poll = Some(Instant::now());
        }
        Sensors {
            cpu_temperature: self.temperatures.0,
            thermal_zone: self.temperatures.1,
            load,
            clock_mhz: clock(),
            memory_percent: memory_percent(),
        }
    }
}

fn system_times() -> Option<CpuTimes> {
    let mut idle = FILETIME::default();
    let mut kernel = FILETIME::default();
    let mut user = FILETIME::default();
    if unsafe { GetSystemTimes(&mut idle, &mut kernel, &mut user) } == 0 {
        return None;
    }
    let ticks =
        |time: FILETIME| (u64::from(time.dwHighDateTime) << 32) | u64::from(time.dwLowDateTime);
    let idle = ticks(idle);
    // GetSystemTimes includes idle time in the kernel counter.
    let busy = ticks(kernel).checked_sub(idle)?.checked_add(ticks(user))?;
    Some(CpuTimes { busy, idle })
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct ProcessorPowerInfo {
    number: u32,
    max_mhz: u32,
    current_mhz: u32,
    mhz_limit: u32,
    max_idle_state: u32,
    current_idle_state: u32,
}

fn clock() -> Option<u64> {
    let mut info = SYSTEM_INFO::default();
    unsafe { GetSystemInfo(&mut info) };
    let mut cpus = vec![ProcessorPowerInfo::default(); info.dwNumberOfProcessors as usize];
    if cpus.is_empty() {
        return None;
    }
    let buffer_len = u32::try_from(size_of_val(cpus.as_slice())).ok()?;
    let result = unsafe {
        CallNtPowerInformation(
            ProcessorInformation,
            null_mut(),
            0,
            cpus.as_mut_ptr().cast(),
            buffer_len,
        )
    };
    if result != 0 {
        return None;
    }
    cpus.iter()
        .map(|cpu| cpu.current_mhz)
        .filter(|&mhz| mhz > 0)
        .max()
        .map(u64::from)
}

fn memory_percent() -> Option<f64> {
    let mut status = MEMORYSTATUSEX {
        dwLength: size_of::<MEMORYSTATUSEX>() as u32,
        ..Default::default()
    };
    (unsafe { GlobalMemoryStatusEx(&mut status) } != 0).then_some(f64::from(status.dwMemoryLoad))
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct HardwareTemperature {
    parent: String,
    value: Option<f64>,
}

#[derive(Deserialize)]
#[serde(rename_all = "PascalCase")]
struct AcpiTemperature {
    instance_name: String,
    current_temperature: u32,
}

fn temperatures() -> (Option<f64>, Option<f64>) {
    let sensor = ["ROOT\\LibreHardwareMonitor", "ROOT\\OpenHardwareMonitor"]
        .iter()
        .find_map(|namespace| {
            let wmi = WMIConnection::with_namespace_path(namespace).ok()?;
            let sensors = wmi
                .raw_query::<HardwareTemperature>(
                    "SELECT Parent, Value FROM Sensor WHERE SensorType = 'Temperature'",
                )
                .ok()?;
            sensors
                .into_iter()
                .filter(|sensor| {
                    ["/intelcpu/", "/amdcpu/", "/cpu/"]
                        .iter()
                        .any(|prefix| sensor.parent.starts_with(prefix))
                })
                .filter_map(|sensor| sensor.value.and_then(valid_temperature))
                .max_by(f64::total_cmp)
        });
    let zones = WMIConnection::with_namespace_path("ROOT\\WMI")
        .ok()
        .and_then(|wmi| {
            wmi.raw_query::<AcpiTemperature>(
                "SELECT InstanceName, CurrentTemperature FROM MSAcpi_ThermalZoneTemperature",
            )
            .ok()
        })
        .unwrap_or_default();
    let (mut cpu_zone, mut other_zone) = (None, None);
    for zone in zones {
        if let Some(temp) = valid_temperature(f64::from(zone.current_temperature) / 10.0 - 273.15) {
            let reading = if zone.instance_name.to_ascii_lowercase().contains("cpu") {
                &mut cpu_zone
            } else {
                &mut other_zone
            };
            *reading = Some(reading.map_or(temp, |previous: f64| previous.max(temp)));
        }
    }
    (sensor.or(cpu_zone), other_zone)
}
