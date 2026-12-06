use std::{env, future::pending, time::Duration};

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use mfc_pool_protocol::{
    Rejection, ServerMessage, ShareOutcome, WORKER_HEADER, WorkerMessage,
    pow::decode_hash,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest},
};

mod args;
mod mining;

use mining::MiningJob;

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
    let mut active = None;
    loop {
        tokio::select! {
            biased;
            message = socket.next() => match message.transpose()? {
                Some(Message::Text(text)) => match serde_json::from_str::<ServerMessage>(&text)? {
                    ServerMessage::Job { job_id, template, nonce, share_target } => {
                        drop(active.take());
                        let start: u64 = nonce.start.parse().context("invalid range start")?;
                        let end: u64 = nonce.end_inclusive.parse().context("invalid range end")?;
                        ensure!(start <= end, "pool returned an empty nonce range");
                        active = Some(MiningJob::start(
                            job_id, decode_hash(&template.pre_hash)?, decode_hash(&share_target)?,
                            start..=end, threads,
                        ));
                        tracing::info!(job_id, start, end, "Mining job");
                    }
                    ServerMessage::Idle => {
                        active = None;
                        tracing::info!("Waiting for an active template");
                    }
                    ServerMessage::ShareResult { job_id, nonce, outcome } => match outcome {
                        ShareOutcome::Accepted { meets_network_target } => {
                            tracing::info!(job_id, %nonce, meets_network_target, "Share accepted");
                        }
                        ShareOutcome::Rejected { reason: Rejection::StaleJob } => {
                            tracing::debug!(job_id, %nonce, "Share arrived after the job expired");
                        }
                        ShareOutcome::Rejected { reason } => {
                            tracing::warn!(job_id, %nonce, ?reason, "Share rejected");
                        }
                    },
                },
                Some(Message::Close(_)) | None => break,
                Some(_) => {}
            },
            (job_id, share) = next_share(&mut active) => {
                let message = match share {
                    Some(nonce) => WorkerMessage::SubmitShare { job_id, nonce: nonce.to_string() },
                    None => {
                        active = None;
                        WorkerMessage::NextRange { job_id }
                    }
                };
                let message = Message::Text(serde_json::to_string(&message)?.into());
                tokio::time::timeout(Duration::from_secs(5), socket.send(message)).await??;
            }
        }
    }
    Ok(())
}

async fn next_share(active: &mut Option<MiningJob>) -> (u64, Option<u64>) {
    match active {
        Some(job) => (job.id, job.shares.recv().await),
        None => pending().await,
    }
}
