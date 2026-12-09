#[cfg(any(windows, target_os = "linux"))]
#[tokio::main]
async fn main() -> anyhow::Result<()> {
    mfc_worker::run_amd().await
}

#[cfg(not(any(windows, target_os = "linux")))]
fn main() -> anyhow::Result<()> {
    anyhow::bail!("mfc-worker-amd requires Windows or Linux and an AMD GPU with OpenCL")
}
