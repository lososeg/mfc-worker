use super::Sensors;

#[derive(Default)]
pub(super) struct Monitor {
    system: sysinfo::System,
    sampled: bool,
}

impl Monitor {
    pub(super) fn sample(&mut self) -> Sensors {
        self.system.refresh_cpu_usage();
        self.system.refresh_memory();
        let total = self.system.total_memory();
        // CPU usage is a delta. The first refresh only establishes a baseline.
        let load = self.sampled.then(|| f64::from(self.system.global_cpu_usage()));
        self.sampled = true;
        Sensors {
            load,
            memory_percent: (total > 0).then(|| self.system.used_memory() as f64 * 100.0 / total as f64),
            ..Sensors::default()
        }
    }
}
