#[cfg(all(target_arch = "x86_64", any(windows, target_os = "linux")))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    mfc_worker::run_nvidia().await
}

#[cfg(not(all(target_arch = "x86_64", any(windows, target_os = "linux"))))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("mfc-worker-nvidia requires Windows or Linux x64 and an NVIDIA GPU with CUDA")
}
