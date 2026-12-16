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
Usage: mfc-worker-amd -name NAME -wallet ADDRESS [-pool URL] [-device INDEX[,INDEX...]|all]
       mfc-worker-amd -list-devices
       mfc-worker-amd -self-test

  -pool URL       Use wss:// for public pools (default: ws://127.0.0.1:8080/v1/work)
  -name NAME      Worker name displayed by the pool
  -wallet ADDRESS Public MFChain payout address or hex AccountId
  -device LIST    AMD GPU indices, such as 0,1, or all (default: 0)
  -list-devices   List AMD OpenCL GPUs
  -self-test      Verify GPU #0 against CPU SHA-256 without connecting to a pool
  -help, -h       Show this help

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
            let value = args
                .next()
                .filter(|value| !value.trim().is_empty() && !value.starts_with('-'))
                .with_context(|| format!("missing value for {flag}"))?;
            *slot = Some(value);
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
}
