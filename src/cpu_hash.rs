//! Resolve the CPU hash implementation once, before connecting to a pool.
use std::str::FromStr;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum CpuHash {
    Sha2,
    Prefix8,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum Mode {
    #[default]
    Auto,
    Fixed(CpuHash),
}

impl FromStr for Mode {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> anyhow::Result<Self> {
        match value {
            "auto" => Ok(Self::Auto),
            "sha2" => Ok(Self::Fixed(CpuHash::Sha2)),
            "prefix8" => Ok(Self::Fixed(CpuHash::Prefix8)),
            _ => anyhow::bail!("-cpu-hash must be auto, sha2 or prefix8"),
        }
    }
}

impl Mode {
    fn resolve(self, accelerated: bool) -> CpuHash {
        match self {
            Self::Fixed(hash) => hash,
            Self::Auto if accelerated => CpuHash::Sha2,
            Self::Auto => CpuHash::Prefix8,
        }
    }

    pub(crate) fn detect(self) -> (CpuHash, String) {
        let (instruction, available) = acceleration();
        let hash = self.resolve(available);
        let name = match hash {
            CpuHash::Sha2 => "sha2",
            CpuHash::Prefix8 => "prefix8",
        };
        let mode = if self == Self::Auto { "auto" } else { "manual" };
        let status = if available {
            "available"
        } else {
            "unavailable"
        };
        (
            hash,
            format!("CPU hash={name} | Mode={mode} | {instruction} {status}"),
        )
    }
}

// Match the feature checks in sha2 0.10. The ARM64 dependency must enable asm.
#[cfg(any(target_arch = "x86", target_arch = "x86_64"))]
fn acceleration() -> (&'static str, bool) {
    let available = std::is_x86_feature_detected!("sha")
        && std::is_x86_feature_detected!("sse2")
        && std::is_x86_feature_detected!("ssse3")
        && std::is_x86_feature_detected!("sse4.1");
    ("SHA-NI", available)
}

#[cfg(target_arch = "aarch64")]
fn acceleration() -> (&'static str, bool) {
    ("ARM SHA2", std::arch::is_aarch64_feature_detected!("sha2"))
}

#[cfg(not(any(target_arch = "x86", target_arch = "x86_64", target_arch = "aarch64")))]
fn acceleration() -> (&'static str, bool) {
    ("SHA acceleration", false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn automatic_selection_and_overrides_cover_both_capabilities() {
        assert_eq!(Mode::Auto.resolve(true), CpuHash::Sha2);
        assert_eq!(Mode::Auto.resolve(false), CpuHash::Prefix8);
        for hash in [CpuHash::Sha2, CpuHash::Prefix8] {
            for accelerated in [true, false] {
                assert_eq!(Mode::Fixed(hash).resolve(accelerated), hash);
            }
        }
    }
}
