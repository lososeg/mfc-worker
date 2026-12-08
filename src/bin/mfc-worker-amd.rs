#[cfg(windows)]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    mfc_worker::run_amd().await
}

#[cfg(not(windows))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("mfc-worker-amd requires Windows and an AMD GPU with OpenCL")
}
