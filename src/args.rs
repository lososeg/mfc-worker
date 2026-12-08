use std::num::NonZeroUsize;

use anyhow::{Context, Result, bail, ensure};
use mfc_pool_protocol::WORK_PATH;

pub const HELP: &str = "\
Usage: mfc-worker -name NAME -wallet ADDRESS [-pool URL] [-threads COUNT]

  -pool URL       Pool WebSocket URL (default: ws://127.0.0.1:8080/v1/work)
  -name NAME      Worker name displayed by the pool
  -wallet ADDRESS Public MFChain payout address or hex AccountId
  -threads COUNT  Number of CPU mining threads (default: 1)
  -help, -h       Show this help

Double-dash option names are also accepted.
";

#[cfg(all(windows, feature = "amd-opencl"))]
pub const AMD_HELP: &str = "\
Usage: mfc-worker-amd -name NAME -wallet ADDRESS [-pool URL] [-device INDEX]
       mfc-worker-amd -list-devices
       mfc-worker-amd -self-test

  -pool URL       Pool WebSocket URL (default: ws://127.0.0.1:8080/v1/work)
  -name NAME      Worker name displayed by the pool
  -wallet ADDRESS Public MFChain payout address or hex AccountId
  -device INDEX   AMD GPU number (default: 0)
  -list-devices   List AMD OpenCL GPUs
  -self-test      Verify GPU #0 against CPU SHA-256 without connecting to a pool
  -help, -h       Show this help

Double-dash option names are also accepted.
";

pub struct Arguments {
    pub pool: String,
    pub name: String,
    pub wallet: String,
    pub threads: NonZeroUsize,
    #[cfg(all(windows, feature = "amd-opencl"))]
    pub device: usize,
}

impl Arguments {
    pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Self>> {
        Self::parse_for(args, false)
    }

    #[cfg(all(windows, feature = "amd-opencl"))]
    pub fn parse_amd(args: impl IntoIterator<Item = String>) -> Result<Option<Self>> {
        Self::parse_for(args, true)
    }

    fn parse_for(args: impl IntoIterator<Item = String>, amd: bool) -> Result<Option<Self>> {
        let (mut pool, mut name, mut wallet, mut parallelism) = (None, None, None, None);
        let mut args = args.into_iter();
        while let Some(flag) = args.next() {
            let slot = match flag.as_str() {
                "-pool" | "--pool" => &mut pool,
                "-name" | "--name" => &mut name,
                "-wallet" | "--wallet" => &mut wallet,
                "-threads" | "--threads" if !amd => &mut parallelism,
                #[cfg(all(windows, feature = "amd-opencl"))]
                "-device" | "--device" if amd => &mut parallelism,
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

        let threads = if amd {
            NonZeroUsize::MIN
        } else {
            parallelism.as_deref().map(str::parse).transpose()
                .context("-threads must be a positive integer")?
                .unwrap_or(NonZeroUsize::MIN)
        };

        Ok(Some(Self {
            pool: pool.unwrap_or_else(|| format!("ws://127.0.0.1:8080{WORK_PATH}")),
            name: name.context("-name is required")?,
            wallet: wallet.context("-wallet is required")?,
            threads,
            #[cfg(all(windows, feature = "amd-opencl"))]
            device: if amd {
                parallelism.as_deref().map(str::parse).transpose()
                    .context("-device must be a non-negative integer")?
                    .unwrap_or(0)
            } else {
                0
            },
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
}
