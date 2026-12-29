use std::num::NonZeroUsize;

use anyhow::{Context, Result, bail, ensure};
use mfc_pool_protocol::WORK_PATH;

const MAX_CPU_THREADS: usize = 256;

pub const HELP: &str = "\
Usage: mfc-worker -name NAME -wallet ADDRESS [-pool URL] [-threads COUNT]

  -pool URL       Use wss:// for public pools (default: ws://127.0.0.1:8080/v1/work)
  -name NAME      Worker name displayed by the pool
  -wallet ADDRESS Public MFChain payout address or hex AccountId
  -threads COUNT  Number of CPU mining threads, 1 to 256 (default: 1)
  -help, -h       Show this help

Double-dash option names are also accepted.
";

#[cfg(all(target_os = "macos", feature = "metal-gpu"))]
pub const METAL_HELP: &str = "\
Usage: mfc-worker-metal -name NAME -wallet ADDRESS [-pool URL] [-device INDEX[,INDEX...]|all]
       mfc-worker-metal -list-devices
       mfc-worker-metal -self-test

  -pool URL       Use wss:// for public pools (default: ws://127.0.0.1:8080/v1/work)
  -name NAME      Worker name displayed by the pool
  -wallet ADDRESS Public MFChain payout address or hex AccountId
  -device LIST    Metal GPU indices, such as 0,1, or all (default: 0)
  -list-devices   List Metal GPUs
  -self-test      Verify GPU #0 against CPU SHA-256 without connecting to a pool
  -help, -h       Show this help

Double-dash option names are also accepted.
";

#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
pub const AMD_HELP: &str = "\
Usage: mfc-worker-amd -name NAME -wallet ADDRESS [-pool URL] [-device LIST] [-gpu-batch auto|N]
                      [-gpu-load PERCENT] [-max-temp C|off]
       mfc-worker-amd -speed-test [-device LIST] [-gpu-batch auto|N] [-seconds N]
                      [-gpu-load PERCENT] [-max-temp C|off] [-batch-limit-ms N] [-blocking-reset]
       mfc-worker-amd -list-devices
       mfc-worker-amd -self-test

  -pool URL       Use wss:// for public pools (default: ws://127.0.0.1:8080/v1/work)
  -name NAME      Worker name displayed by the pool
  -wallet ADDRESS Public MFChain payout address or hex AccountId
  -device LIST    AMD GPU indices, such as 0,1, or all (default: 0)
  -gpu-batch SIZE Fixed nonces per launch (default: 8388608). Use a power of two
                  from 131072 to 1073741824 or auto to tune each GPU independently.
                  Auto selects the smallest batch reaching at least 98% of the
                  best eligible rate on that GPU (p95 batch time up to 10 ms)
  -gpu-load PERCENT  Target active time per GPU, 1 to 100 percent (default: 100)
  -max-temp C|off    GPU temperature target, 40 to 90 °C (default: 85).
                     Above target, reduce duty by 2 percentage points per
                     fresh reading (~1/s). Below target, add 2 points up to
                     -gpu-load. At target, hold duty. At 0%, pause until cooler.
                     Use off to disable the worker's temperature control.
                     Linux runs without temperature control. The default and
                     numeric settings produce a warning on Linux.
  -list-devices   List AMD OpenCL GPUs
  -self-test      Verify GPU #0 against CPU SHA-256 without connecting to a pool
  -speed-test     Measure selected GPUs locally without a pool or wallet
  -help, -h       Show this help

Speed test only:
  -seconds N         Measurement duration in seconds, 1 to 3600 (default: 60)
  -batch-limit-ms N  p95 limit in ms, 1 to 1000 (default: 10). Requires -gpu-batch auto.
  -blocking-reset    Reset the result counter with a blocking write for comparison

Double-dash option names are also accepted.
";

#[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux")))]
pub const NVIDIA_HELP: &str = "\
Usage: mfc-worker-nvidia -name NAME -wallet ADDRESS [-pool URL] [-device INDEX[,INDEX...]|all]
       mfc-worker-nvidia -list-devices
       mfc-worker-nvidia -self-test

  -pool URL       Use wss:// for public pools (default: ws://127.0.0.1:8080/v1/work)
  -name NAME      Worker name displayed by the pool
  -wallet ADDRESS Public MFChain payout address or hex AccountId
  -device LIST    NVIDIA CUDA GPU indices, such as 0,1, or all (default: 0)
  -list-devices   List visible CUDA devices and their compute capability
  -self-test      Verify GPU #0 against CPU SHA-256 without connecting to a pool
  -help, -h       Show this help

Double-dash option names are also accepted.
";

pub struct Arguments {
    pub pool: String,
    pub name: String,
    pub wallet: String,
    pub threads: NonZeroUsize,
    #[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
    pub devices: DeviceSelection,
}

#[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
pub(crate) enum DeviceSelection {
    All,
    Indices(Vec<usize>),
}

#[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
impl DeviceSelection {
    fn parse(value: &str) -> Result<Self> {
        if value.eq_ignore_ascii_case("all") {
            return Ok(Self::All);
        }
        let mut indices = Vec::new();
        for index in value.split(',') {
            let index = index.trim().parse::<usize>().context("-device expects non-negative indices or all")?;
            ensure!(!indices.contains(&index), "duplicate GPU index {index}");
            indices.push(index);
        }
        Ok(Self::Indices(indices))
    }

    pub(crate) fn resolve(self, count: usize) -> Result<Vec<usize>> {
        ensure!(count > 0, "no GPUs to select");
        match self {
            Self::All => Ok((0..count).collect()),
            Self::Indices(indices) => {
                if let Some(index) = indices.iter().find(|&&index| index >= count) {
                    bail!("invalid GPU index {index}, run -list-devices");
                }
                Ok(indices)
            }
        }
    }
}

fn option_value(args: &mut impl Iterator<Item = String>, flag: &str) -> Result<String> {
    args.next()
        .filter(|value| !value.trim().is_empty() && !value.starts_with('-'))
        .with_context(|| format!("missing value for {flag}"))
}

impl Arguments {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Self>> {
        Self::parse_for(args, false)
    }

    #[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
    pub fn parse_gpu(args: impl IntoIterator<Item = String>) -> Result<Option<Self>> {
        Self::parse_for(args, true)
    }

    fn parse_for(args: impl IntoIterator<Item = String>, gpu: bool) -> Result<Option<Self>> {
        let (mut pool, mut name, mut wallet, mut parallelism) = (None, None, None, None);
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let slot = match flag.as_str() {
                "-pool" | "--pool" => &mut pool,
                "-name" | "--name" => &mut name,
                "-wallet" | "--wallet" => &mut wallet,
                "-threads" | "--threads" if !gpu => &mut parallelism,
                #[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
                "-device" | "--device" if gpu => &mut parallelism,
                "-h" | "-help" | "--help" => return Ok(None),
                _ => bail!("unknown argument: {flag}"),
            };
            ensure!(slot.is_none(), "argument specified more than once: {flag}");
            *slot = Some(option_value(&mut args, &flag)?);
        }

        let threads = if gpu {
            NonZeroUsize::MIN
        } else {
            parallelism.as_deref().map(str::parse).transpose()
                .context("-threads must be a positive integer")?
                .unwrap_or(NonZeroUsize::MIN)
        };
        ensure!(threads.get() <= MAX_CPU_THREADS, "-threads must be between 1 and {MAX_CPU_THREADS}");

        Ok(Some(Self {
            pool: pool.unwrap_or_else(|| format!("ws://127.0.0.1:8080{WORK_PATH}")),
            name: name.context("-name is required")?,
            wallet: wallet.context("-wallet is required")?,
            threads,
            #[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
            devices: DeviceSelection::parse(if gpu { parallelism.as_deref().unwrap_or("0") } else { "0" })?,
        }))
    }
}

#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct AmdLimits {
    pub(crate) load: u8,
    pub(crate) max_temp: Option<u8>,
}

#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
impl Default for AmdLimits {
    fn default() -> Self {
        Self { load: 100, max_temp: Some(85) }
    }
}

#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
pub(crate) enum AmdCommand {
    Mine(Arguments, Option<usize>, AmdLimits),
    SpeedTest {
        devices: DeviceSelection,
        batch: Option<usize>,
        limits: AmdLimits,
        seconds: u64,
        limit_ms: u64,
        blocking_reset: bool,
    },
}

#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
pub(crate) fn parse_amd(command: Vec<String>) -> Result<Option<AmdCommand>> {
    use crate::amd::tuning::{DEFAULT_BATCH, DEFAULT_LIMIT, MAX_BATCH, MIN_BATCH};

    fn setting<T: std::str::FromStr + std::fmt::Display + Ord>(
        value: Option<String>, flag: &str, default: T, min: T, max: T,
    ) -> Result<T> {
        let Some(value) = value else { return Ok(default) };
        value.parse::<T>().ok()
            .filter(|n| !value.starts_with('+') && n >= &min && n <= &max)
            .with_context(|| format!("{flag} must be an integer between {min} and {max}"))
    }

    let mut args = command.into_iter();
    let mut mining = Vec::new();
    let (mut device, mut batch, mut seconds, mut limit_ms) = (None, None, None, None);
    let (mut load, mut max_temp) = (None, None);
    let (mut speed_test, mut blocking_reset) = (false, false);
    while let Some(flag) = args.next() {
        let slot = match flag.as_str() {
            "-h" | "-help" | "--help" => return Ok(None),
            "-speed-test" | "--speed-test" => {
                ensure!(!speed_test, "argument specified more than once: {flag}");
                speed_test = true;
                continue;
            }
            "-blocking-reset" | "--blocking-reset" => {
                ensure!(!blocking_reset, "argument specified more than once: {flag}");
                blocking_reset = true;
                continue;
            }
            "-device" | "--device" => &mut device,
            "-gpu-batch" | "--gpu-batch" => &mut batch,
            "-gpu-load" | "--gpu-load" => &mut load,
            "-max-temp" | "--max-temp" => &mut max_temp,
            "-seconds" | "--seconds" => &mut seconds,
            "-batch-limit-ms" | "--batch-limit-ms" => &mut limit_ms,
            "-pool" | "--pool" | "-name" | "--name" | "-wallet" | "--wallet" => {
                // Consume pairs together so an intervening AMD flag cannot hide a missing value.
                let value = option_value(&mut args, &flag)?;
                mining.extend([flag, value]);
                continue;
            }
            _ => bail!("unknown argument: {flag}"),
        };
        ensure!(slot.is_none(), "argument specified more than once: {flag}");
        *slot = Some(option_value(&mut args, &flag)?);
    }

    let defaults = AmdLimits::default();
    let limits = AmdLimits {
        load: setting(load, "-gpu-load", defaults.load, 1, 100)?,
        max_temp: match max_temp.as_deref() {
            None => defaults.max_temp,
            Some("off") => None,
            Some(value) => Some(value.parse::<u8>().ok()
                .filter(|n| !value.starts_with('+') && (40..=90).contains(n))
                .context("-max-temp must be off or an integer between 40 and 90")?),
        },
    };
    let batch = match batch.as_deref() {
        None => Some(DEFAULT_BATCH),
        Some("auto") => None,
        Some(value) => Some(value.parse::<usize>().ok()
            .filter(|n| !value.starts_with('+') && n.is_power_of_two() && (MIN_BATCH..=MAX_BATCH).contains(n))
            .with_context(|| format!("-gpu-batch must be auto or a power of two between {MIN_BATCH} and {MAX_BATCH}"))?),
    };
    if speed_test {
        ensure!(mining.is_empty(), "-speed-test cannot be combined with -pool, -name or -wallet");
        ensure!(batch.is_none() || limit_ms.is_none(), "-batch-limit-ms requires -gpu-batch auto");
        return Ok(Some(AmdCommand::SpeedTest {
            devices: DeviceSelection::parse(device.as_deref().unwrap_or("0"))?,
            batch,
            limits,
            seconds: setting(seconds, "-seconds", 60, 1, 3600)?,
            limit_ms: setting(limit_ms, "-batch-limit-ms", DEFAULT_LIMIT.as_millis() as u64, 1, 1000)?,
            blocking_reset,
        }));
    }

    ensure!(seconds.is_none() && limit_ms.is_none() && !blocking_reset,
        "-seconds, -batch-limit-ms and -blocking-reset require -speed-test");
    if let Some(device) = device {
        mining.extend(["-device".into(), device]);
    }
    Ok(Arguments::parse_gpu(mining)?.map(|args| AmdCommand::Mine(args, batch, limits)))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accepts_single_and_double_dash_options() {
        let args = Arguments::parse([
            "-pool", "ws://pool:8080/v1/work", "--name", "rig-1", "-wallet", "account", "--threads", "4",
        ].map(String::from)).unwrap().unwrap();
        assert_eq!(args.pool, "ws://pool:8080/v1/work");
        assert_eq!(args.name, "rig-1");
        assert_eq!(args.wallet, "account");
        assert_eq!(args.threads.get(), 4);
    }

    #[test]
    fn defaults_to_a_local_pool_and_one_thread() {
        let args = Arguments::parse(["-name", "rig", "-wallet", "account"].map(String::from))
            .unwrap().unwrap();
        assert_eq!(args.pool, "ws://127.0.0.1:8080/v1/work");
        assert_eq!(args.threads.get(), 1);
    }

    #[test]
    fn recognizes_help_and_rejects_incomplete_or_invalid_options() {
        assert!(Arguments::parse(["-help"].map(String::from)).unwrap().is_none());
        assert!(Arguments::parse(["-name", "rig"].map(String::from)).is_err());
        assert!(Arguments::parse(["-name", "-wallet", "account"].map(String::from)).is_err());
        assert!(Arguments::parse(["-name", "rig", "-wallet", "account", "-threads", "0"].map(String::from)).is_err());
    }

    #[test]
    fn accepts_the_thread_limit_and_rejects_values_above_it() {
        let parse = |count: usize| {
            let mut args = ["-name", "rig", "-wallet", "account", "-threads"].map(String::from).to_vec();
            args.push(count.to_string());
            Arguments::parse(args)
        };
        assert_eq!(parse(MAX_CPU_THREADS).unwrap().unwrap().threads.get(), MAX_CPU_THREADS);
        assert!(parse(MAX_CPU_THREADS + 1).is_err());
    }

    #[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
    #[test]
    fn selects_gpu_devices_and_rejects_invalid_ranges() {
        assert_eq!(DeviceSelection::parse("all").unwrap().resolve(2).unwrap(), [0, 1]);
        assert_eq!(DeviceSelection::parse("2,0").unwrap().resolve(3).unwrap(), [2, 0]);
        assert!(DeviceSelection::parse("0,2").unwrap().resolve(2).is_err());
        assert!(DeviceSelection::parse("all").unwrap().resolve(0).is_err());
        for invalid in ["0,0", "0,", "x", "-1"] {
            assert!(DeviceSelection::parse(invalid).is_err());
        }
    }

    #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
    mod amd {
        use super::*;

        fn parse(line: &str) -> Result<Option<AmdCommand>> {
            parse_amd(line.split_whitespace().map(String::from).collect())
        }

        #[test]
        fn mining_defaults_to_fixed_batches_and_accepts_explicit_auto() {
            for (suffix, expected) in [("", Some(8_388_608)), (" --gpu-batch auto", None)] {
                let command = format!("-name rig --wallet account -device all{suffix}");
                let Some(AmdCommand::Mine(args, batch, limits)) = parse(&command).unwrap() else { panic!() };
                assert_eq!(batch, expected);
                assert_eq!(limits, AmdLimits { load: 100, max_temp: Some(85) });
                assert_eq!(args.devices.resolve(2).unwrap(), [0, 1]);
                assert_eq!(args.name, "rig");
                assert_eq!(args.wallet, "account");
                assert_eq!(args.pool, "ws://127.0.0.1:8080/v1/work");
            }
            assert!(parse("--help").unwrap().is_none());
        }

        #[test]
        fn accepts_fixed_batch_sizes_including_both_bounds() {
            for size in [131072, 8388608, 1073741824] {
                let line = format!("-gpu-batch {size} --device 2,0 -name rig -wallet account");
                let Some(AmdCommand::Mine(args, Some(batch), _)) = parse(&line).unwrap() else { panic!() };
                assert_eq!(batch, size);
                assert_eq!(args.devices.resolve(3).unwrap(), [2, 0]);
            }
            for value in ["0", "65536", "131073", "2147483648", "2^23", "-1", "+131072", "8388608.0"] {
                assert!(parse(&format!("-speed-test -gpu-batch {value}")).is_err(), "{value}");
            }
        }

        #[test]
        fn speed_test_has_local_defaults_and_accepts_options_in_any_order() {
            let Some(AmdCommand::SpeedTest {
                devices, batch: Some(8_388_608), limits, seconds: 60, limit_ms: 10, blocking_reset: false,
            }) = parse("-speed-test").unwrap() else { panic!() };
            assert_eq!(devices.resolve(2).unwrap(), [0]);
            assert_eq!(limits, AmdLimits { load: 100, max_temp: Some(85) });

            assert!(matches!(parse("-speed-test -gpu-batch auto").unwrap(),
                Some(AmdCommand::SpeedTest { batch: None, limit_ms: 10, .. })));
            assert!(matches!(parse("-speed-test -gpu-batch auto -batch-limit-ms 8").unwrap(),
                Some(AmdCommand::SpeedTest { batch: None, limit_ms: 8, .. })));

            let line = "--seconds 3600 -device all --batch-limit-ms 1000 --speed-test -gpu-batch auto";
            let Some(AmdCommand::SpeedTest {
                devices, batch: None, seconds: 3600, limit_ms: 1000, blocking_reset: false, ..
            }) = parse(line).unwrap() else { panic!() };
            assert_eq!(devices.resolve(2).unwrap(), [0, 1]);

            assert!(matches!(parse("-speed-test -seconds 1 -gpu-batch auto -batch-limit-ms 1").unwrap(),
                Some(AmdCommand::SpeedTest { seconds: 1, limit_ms: 1, .. })));
            let line = "-speed-test --device 0,1 --gpu-batch 131072 --blocking-reset";
            let Some(AmdCommand::SpeedTest {
                devices, batch: Some(131072), blocking_reset: true, ..
            }) = parse(line).unwrap() else { panic!() };
            assert_eq!(devices.resolve(2).unwrap(), [0, 1]);
        }

        #[test]
        fn gpu_load_applies_to_mining_and_speed_tests() {
            for load in [1, 75, 100] {
                let line = format!("-name rig -gpu-load {load} -wallet account -device all");
                let Some(AmdCommand::Mine(_, Some(8_388_608), limits)) = parse(&line).unwrap() else { panic!() };
                assert_eq!(limits, AmdLimits { load, max_temp: Some(85) });
                let line = format!("--gpu-load {load} -speed-test -gpu-batch 8388608");
                assert!(matches!(parse(&line).unwrap(),
                    Some(AmdCommand::SpeedTest { limits: actual, .. }) if actual == limits));
            }
            for value in ["0", "101", "256", "+1", "-1", "80%", "1.5", "auto", "--device 0", ""] {
                assert!(parse(&format!("-speed-test -gpu-load {value}")).is_err(), "{value}");
            }
            assert!(parse("-name rig -wallet account -gpu-load 90 --gpu-load 80").is_err());
            assert!(parse("-speed-test -max-temp 85 --max-temp 86").is_err());
            assert!(parse("-speed-test -max-temp --gpu-load 70").is_err());
        }

        #[test]
        fn batch_selection_is_independent_of_load_and_temperature_in_both_modes() {
            for (batch, expected) in [
                ("", Some(8_388_608)),
                ("-gpu-batch 4194304", Some(4_194_304)),
                ("-gpu-batch auto", None),
            ] {
                for (temp, max_temp) in [("78", Some(78)), ("off", None)] {
                    let flags = format!("{batch} -max-temp {temp} -gpu-load 39");
                    let limits = AmdLimits { load: 39, max_temp };
                    let live = parse(&format!("-name rig -wallet account {flags}")).unwrap();
                    let test = parse(&format!("-speed-test {flags}")).unwrap();
                    assert!(matches!(live, Some(AmdCommand::Mine(_, b, l)) if (b, l) == (expected, limits)));
                    assert!(matches!(test, Some(AmdCommand::SpeedTest { batch: b, limits: l, .. })
                        if (b, l) == (expected, limits)));
                }
            }
        }

        #[test]
        fn temperature_limit_is_inclusive_and_independent_of_load() {
            for max_temp in [40, 75, 85, 90] {
                let line = format!("-max-temp {max_temp} -name rig -wallet account");
                let Some(AmdCommand::Mine(_, _, limits)) = parse(&line).unwrap() else { panic!() };
                assert_eq!(limits, AmdLimits { load: 100, max_temp: Some(max_temp) });
                let line = format!("-speed-test --max-temp {max_temp} -gpu-load 65");
                let Some(AmdCommand::SpeedTest { limits, .. }) = parse(&line).unwrap() else { panic!() };
                assert_eq!(limits, AmdLimits { load: 65, max_temp: Some(max_temp) });
            }
            for value in ["0", "39", "91", "256", "85C", "80.5", "+80", "false", ""] {
                assert!(parse(&format!("-speed-test -max-temp {value}")).is_err(), "{value}");
            }
        }

        #[test]
        fn explicit_off_disables_temperature_control_without_changing_gpu_load() {
            for flag in ["-max-temp", "--max-temp"] {
                let line = format!("-name rig -wallet account {flag} off -gpu-load 70");
                let Some(AmdCommand::Mine(_, _, limits)) = parse(&line).unwrap() else { panic!() };
                assert_eq!(limits, AmdLimits { load: 70, max_temp: None });
                let line = format!("{flag} off -speed-test");
                let Some(AmdCommand::SpeedTest { limits, .. }) = parse(&line).unwrap() else { panic!() };
                assert_eq!(limits, AmdLimits { load: 100, max_temp: None });
            }
            assert!(parse("-speed-test -max-temp off --max-temp 85").is_err());
            assert!(parse("-speed-test --max-temp off -max-temp off").is_err());
        }

        #[test]
        fn rejects_incompatible_or_malformed_amd_options() {
            for option in ["-seconds 60", "--batch-limit-ms 8", "-blocking-reset"] {
                assert!(parse(&format!("-name rig -wallet account {option}")).is_err(), "{option}");
            }
            for option in [
                "-pool ws://localhost", "-wallet account", "-name rig", "-threads 2",
                "-seconds 0", "-seconds 3601", "-seconds 1.5", "-batch-limit-ms 8",
                "-gpu-batch auto -batch-limit-ms 0", "-gpu-batch auto --batch-limit-ms 1001",
                "-gpu-batch 131072 -batch-limit-ms 8", "-device 0,0", "--speed-test",
                "-blocking-reset --blocking-reset", "-gpu-batch auto --gpu-batch 131072",
                "-seconds 1 --seconds 2", "-device all --device 0", "-gpu-batch", "-seconds --blocking-reset",
            ] {
                assert!(parse(&format!("-speed-test {option}")).is_err(), "{option}");
            }
            let error = parse("-name --gpu-batch auto rig -wallet account").err().unwrap();
            assert_eq!(error.to_string(), "missing value for -name");
            assert!(parse("-wallet account -name rig -gpu-batch --device 0").is_err());
            assert!(Arguments::parse_gpu(["-name", "rig", "-wallet", "account", "-gpu-batch", "auto"]
                .map(String::from)).is_err());
        }
    }
}
