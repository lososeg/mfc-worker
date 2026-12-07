use std::{
    env,
    future::pending,
    io::{self, IsTerminal, Write},
    num::NonZeroUsize,
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result, anyhow, ensure};
use futures_util::{SinkExt, StreamExt};
use mfc_pool_protocol::{
    ServerMessage, WORKER_HEADER, WorkerMessage,
    pow::decode_hash,
};
use tokio::{
    net::TcpStream,
    time::{error::Elapsed, interval_at, sleep_until, timeout, Instant, MissedTickBehavior},
};
use tokio_tungstenite::{
    MaybeTlsStream, WebSocketStream, connect_async,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{HeaderMap, Uri},
    },
};

mod args;
mod mining;
mod progress;

use mining::MiningJob;
use progress::Progress;

const PAYOUT_ADDRESS_HEADER: &str = "x-payout-address";
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const QUICK_RETRIES: u8 = 5;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_PAYLOAD: &[u8] = b"mfc-worker";
type PoolSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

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

    let uri: Uri = pool.parse().context("invalid -pool WebSocket URL")?;
    ensure!(
        matches!(uri.scheme_str(), Some("ws" | "wss")) && uri.host().is_some(),
        "invalid -pool WebSocket URL",
    );
    let mut headers = HeaderMap::new();
    headers.insert(
        PAYOUT_ADDRESS_HEADER,
        wallet.parse().context("invalid -wallet header value")?,
    );
    headers.insert(
        WORKER_HEADER,
        worker.parse().context("invalid -name header value")?,
    );

    let stdout = io::stdout();
    let interactive = stdout.is_terminal();
    let mut progress = Progress::new(stdout, interactive);
    let mut retries = 0;

    loop {
        let attempted_at = Instant::now();
        let (reason, retry_from) = match connect_pool(&uri, &headers).await {
            Ok(socket) => {
                retries = 0;
                tracing::info!(worker, threads = threads.get(), "Connected to pool");
                let reason = run_session(socket, threads, &mut progress).await?;
                (reason, Instant::now())
            }
            Err(error) if matches!(error.downcast_ref::<WebSocketError>(), Some(WebSocketError::Url(_))) => {
                return Err(error);
            }
            Err(error) => (error, if retries == 0 { Instant::now() } else { attempted_at }),
        };
        let next_retry = retry_from + retry_delay(retries);
        retries = (retries + 1).min(QUICK_RETRIES);
        let remaining = next_retry.saturating_duration_since(Instant::now());
        tracing::warn!(
            reason = %format_args!("{reason:#}"),
            "Нет соединения с пулом. Следующая попытка через {} с",
            remaining.as_secs_f64().ceil() as u64,
        );
        sleep_until(next_retry).await;
    }
}

fn retry_delay(queued_retries: u8) -> Duration {
    Duration::from_secs(if queued_retries < QUICK_RETRIES { 10 } else { 60 })
}

async fn connect_pool(uri: &Uri, headers: &HeaderMap) -> Result<PoolSocket> {
    let mut request = uri.into_client_request().context("invalid -pool WebSocket URL")?;
    request.headers_mut().extend(headers.clone());
    let (socket, _) = timeout(SOCKET_TIMEOUT, connect_async(request))
        .await
        .context("pool connection timed out")?
        .context("could not connect to the pool")?;
    Ok(socket)
}

async fn run_session(
    mut socket: PoolSocket,
    threads: NonZeroUsize,
    progress: &mut Progress<impl Write>,
) -> Result<anyhow::Error> {
    let mut active = None;
    let mut heartbeat = interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut awaiting_pong = false;
    let session: Result<anyhow::Error> = async {
        loop {
            tokio::select! {
                biased;
                message = socket.next() => match message.transpose()? {
                    Some(Message::Text(text)) => match serde_json::from_str::<ServerMessage>(&text)? {
                        ServerMessage::Job { job_id, block_height, template, nonce, share_target } => {
                            let received_at = StdInstant::now();
                            finish_active_job(&mut active, progress).await?;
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
                            finish_active_job(&mut active, progress).await?;
                            progress.finish()?;
                            tracing::info!("Waiting for an active template");
                        }
                        ServerMessage::ShareResult { job_id, outcome, .. } => {
                            progress.record_result(job_id, outcome);
                        }
                    },
                    Some(Message::Close(_)) | None => break Ok(anyhow!("pool closed the connection")),
                    Some(Message::Pong(payload)) if payload.as_ref() == HEARTBEAT_PAYLOAD => {
                        awaiting_pong = false;
                    }
                    Some(_) => {}
                },
                _ = heartbeat.tick() => {
                    if awaiting_pong {
                        break Ok(anyhow!("pool did not answer the WebSocket ping"));
                    }
                    timeout(SOCKET_TIMEOUT, socket.send(Message::Ping(HEARTBEAT_PAYLOAD.into()))).await??;
                    awaiting_pong = true;
                }
                (job_id, share) = next_share(&mut active) => {
                    let message = match share {
                        Some(nonce) => {
                            progress.found_share()?;
                            WorkerMessage::SubmitShare { job_id, nonce: nonce.to_string() }
                        }
                        None => {
                            finish_active_job(&mut active, progress).await?;
                            WorkerMessage::NextRange { job_id }
                        }
                    };
                    let message = Message::Text(serde_json::to_string(&message)?.into());
                    timeout(SOCKET_TIMEOUT, socket.send(message)).await??;
                }
            }
        }
    }.await;
    let mining_result = finish_active_job(&mut active, progress).await;
    let output_result = progress.finish();
    let reason = match session {
        Ok(reason) => reason,
        Err(error) if error.is::<WebSocketError>() || error.is::<Elapsed>() => error,
        Err(error) => return Err(error),
    };
    mining_result?;
    output_result.context("could not write final job progress")?;
    Ok(reason)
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

#[cfg(test)]
mod tests {
    use tokio::net::TcpListener;
    use tokio_tungstenite::accept_async;

    use super::*;

    #[test]
    fn retries_at_ten_second_intervals_five_times_then_once_a_minute() {
        let intervals: Vec<u64> = (0..8).map(|count| retry_delay(count).as_secs()).collect();
        assert_eq!(intervals, vec![10, 10, 10, 10, 10, 60, 60, 60]);
    }

    #[tokio::test]
    async fn a_closed_connection_and_a_socket_reset_both_allow_another_attempt() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ws://{}/v1/work", listener.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move {
            for graceful in [true, false] {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = accept_async(tcp).await.unwrap();
                if graceful {
                    socket.send(Message::Close(None)).await.unwrap();
                }
            }
        });

        let mut progress = Progress::new(Vec::new(), false);
        for _ in 0..2 {
            let socket = connect_pool(&uri, &HeaderMap::new()).await.unwrap();
            timeout(SOCKET_TIMEOUT, run_session(socket, NonZeroUsize::MIN, &mut progress))
                .await
                .expect("worker did not notice the disconnect")
                .expect("socket failure should allow another attempt");
        }
        server.await.unwrap();
    }
}
