use std::{
    env,
    future::pending,
    io::{self, IsTerminal, Write},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use mfc_pool_protocol::{
    ServerMessage, WORKER_HEADER, WorkerMessage,
    pow::decode_hash,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

mod args;
mod mining;
mod progress;

use mining::MiningJob;
use progress::Progress;

const PAYOUT_ADDRESS_HEADER: &str = "x-payout-address";

#[tokio::main]
async fn main() -> Result<()> {
    let Some(args::Arguments {
        pool,
        name: worker,
        wallet,
        threads,
    }) = args::Arguments::parse(env::args().skip(1)).context("Run mfc-worker -help for usage")?
    else {
        print!("{}", args::HELP);
        return Ok(());
    };
    tracing_subscriber::fmt::init();

    let mut request = pool.into_client_request().context("invalid -pool WebSocket URL")?;
    request.headers_mut().insert(
        PAYOUT_ADDRESS_HEADER,
        wallet.parse().context("invalid -wallet header value")?,
    );
    request.headers_mut().insert(
        WORKER_HEADER,
        worker.parse().context("invalid -name header value")?,
    );

    let (mut socket, _) = tokio::time::timeout(Duration::from_secs(5), connect_async(request))
        .await?
        .context("could not connect to the pool")?;
    tracing::info!(worker, threads = threads.get(), "Connected to pool");
    let stdout = io::stdout();
    let interactive = stdout.is_terminal();
    let mut progress = Progress::new(stdout, interactive);
    let mut active = None;
    let session: Result<()> = async {
        loop {
            tokio::select! {
                biased;
                message = socket.next() => match message.transpose()? {
                    Some(Message::Text(text)) => match serde_json::from_str::<ServerMessage>(&text)? {
                        ServerMessage::Job { job_id, block_height, template, nonce, share_target } => {
                            let received_at = Instant::now();
                            finish_active_job(&mut active, &mut progress).await?;
                            let start: u64 = nonce.start.parse().context("invalid range start")?;
                            let end: u64 = nonce.end_inclusive.parse().context("invalid range end")?;
                            ensure!(start <= end, "pool returned an empty nonce range");
                            active = Some(MiningJob::start(
                                job_id, decode_hash(&template.pre_hash)?, decode_hash(&share_target)?,
                                start..=end, threads, received_at,
                            ));
                            progress.start(job_id, block_height)?;
                        }
                        ServerMessage::Idle => {
                            finish_active_job(&mut active, &mut progress).await?;
                            progress.finish()?;
                            tracing::info!("Waiting for an active template");
                        }
                        ServerMessage::ShareResult { job_id, outcome, .. } => {
                            progress.record_result(job_id, outcome);
                        }
                    },
                    Some(Message::Close(_)) | None => break,
                    Some(_) => {}
                },
                (job_id, share) = next_share(&mut active) => {
                    let message = match share {
                        Some(nonce) => {
                            progress.found_share()?;
                            WorkerMessage::SubmitShare { job_id, nonce: nonce.to_string() }
                        }
                        None => {
                            finish_active_job(&mut active, &mut progress).await?;
                            WorkerMessage::NextRange { job_id }
                        }
                    };
                    let message = Message::Text(serde_json::to_string(&message)?.into());
                    tokio::time::timeout(Duration::from_secs(5), socket.send(message)).await??;
                }
            }
        }
        Ok(())
    }.await;
    let mining_result = finish_active_job(&mut active, &mut progress).await;
    let output_result = progress.finish();
    session?;
    mining_result?;
    output_result.context("could not write final job progress")
}

async fn finish_active_job(
    active: &mut Option<MiningJob>,
    progress: &mut Progress<impl Write>,
) -> Result<()> {
    if let Some(job) = active.take() {
        let measurements = job.finish().await.context("mining thread failed")?;
        progress.record_measurements(measurements);
    }
    Ok(())
}

async fn next_share(active: &mut Option<MiningJob>) -> (u64, Option<u64>) {
    match active {
        Some(job) => (job.id, job.shares.recv().await),
        None => pending().await,
    }
}
