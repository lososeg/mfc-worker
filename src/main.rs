#[tokio::main]
async fn main() -> anyhow::Result<()> {
    mfc_worker::run_cpu().await
}
