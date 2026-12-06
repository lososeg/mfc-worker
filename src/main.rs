use std::{env, future::pending, num::NonZeroUsize, time::Duration};

use anyhow::{Context, Result, ensure};
use futures_util::{SinkExt, StreamExt};
use mfc_pool_protocol::{
    Rejection, ServerMessage, ShareOutcome, WORK_PATH, WORKER_HEADER, WorkerMessage,
    pow::decode_hash,
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::{Message, client::IntoClientRequest, http::header},
};

mod mining;

use mining::MiningJob;

#[tokio::main]
async fn main() -> Result<()> {
    tracing_subscriber::fmt::init();

    let url = env::var("MFC_POOL_URL").unwrap_or_else(|_| format!("ws://127.0.0.1:8080{WORK_PATH}"));
    let worker = env::var("MFC_WORKER_NAME").context("set MFC_WORKER_NAME")?;
    let token = env::var("MFC_WORKER_TOKEN").context("set MFC_WORKER_TOKEN")?;
    let threads: NonZeroUsize = env::var("MFC_WORKER_THREADS")
        .unwrap_or_else(|_| "1".into())
        .parse()
        .context("MFC_WORKER_THREADS must be a positive integer")?;
    let mut request = url.into_client_request().context("invalid pool WebSocket URL")?;
    let mut authorization = format!("Bearer {token}").parse::<header::HeaderValue>()?;
    authorization.set_sensitive(true);
    request.headers_mut().insert(header::AUTHORIZATION, authorization);
    request.headers_mut().insert(WORKER_HEADER, worker.parse()?);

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
