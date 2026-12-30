use std::{
    env,
    fmt,
    future::pending,
    ops::RangeInclusive,
    sync::{Arc, atomic::{AtomicU64, Ordering}},
    time::{Duration, Instant as StdInstant},
};

use anyhow::{Context, Result, anyhow, ensure};
use futures_util::{SinkExt, StreamExt};
use mfc_pool_protocol::{
    ServerMessage, WORKER_HEADER, WORK_SUBPROTOCOL, WorkerMessage,
    address::decode_account,
    pow::decode_hash,
};
use tokio::{
    net::TcpStream,
    sync::mpsc,
    time::{error::Elapsed, interval_at, sleep_until, timeout, Instant, MissedTickBehavior},
};
use tokio_tungstenite::{
    Connector, MaybeTlsStream, WebSocketStream, connect_async_tls_with_config,
    tungstenite::{
        Error as WebSocketError, Message,
        client::IntoClientRequest,
        http::{HeaderMap, HeaderValue, Uri, header::SEC_WEBSOCKET_PROTOCOL},
    },
};

mod args;
mod console;
mod control;
mod cpu_control;
mod cpu_hash;
mod cpu_telemetry;
#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
mod amd;
#[cfg(all(windows, feature = "amd-opencl"))]
mod amd_telemetry;
#[cfg(all(target_os = "macos", feature = "metal-gpu"))]
mod metal_gpu;
mod mining;
mod sha256_prefix;
#[cfg(any(test, all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
mod sha256_job;
#[cfg(any(test, all(target_os = "macos", feature = "metal-gpu"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
mod gpu_batch;
#[cfg(any(test, all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
mod tuning;
#[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
mod multi_gpu;
#[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux")))]
mod nvidia;
mod progress;

use console::{HISTORY_CAPACITY, HashrateWindow, rate_label, start_display, value};
use mining::{Backend, BlockTemplate, MiningJob};
use progress::{Progress, State};

const PAYOUT_ADDRESS_HEADER: &str = "x-payout-address";
// Keep in sync with mfc-pool's header validation.
const MAX_WORKER_NAME_BYTES: usize = 64;
const SOCKET_TIMEOUT: Duration = Duration::from_secs(5);
const QUICK_RETRIES: u8 = 5;
const HEARTBEAT_INTERVAL: Duration = Duration::from_secs(15);
const HEARTBEAT_PAYLOAD: &[u8] = b"mfc-worker";
type PoolSocket = WebSocketStream<MaybeTlsStream<TcpStream>>;

fn worker_command(version: &str) -> Option<Vec<String>> {
    let command: Vec<_> = env::args().skip(1).collect();
    if args::version_requested(&command) {
        println!("{version}");
        return None;
    }
    Some(command)
}

pub async fn run_cpu() -> Result<()> {
    let Some(command) = worker_command(env!("MFC_CPU_VERSION")) else { return Ok(()) };
    let Some(arguments) = args::Arguments::parse(command).context("Run mfc-worker -help for usage")? else {
        print!("{}", args::HELP);
        return Ok(());
    };
    run(arguments).await
}

#[cfg(all(target_os = "macos", feature = "metal-gpu"))]
pub async fn run_metal() -> Result<()> {
    let Some(command) = worker_command(env!("MFC_METAL_VERSION")) else { return Ok(()) };
    if let [flag] = command.as_slice() {
        match flag.as_str() {
            "-list-devices" | "--list-devices" => return metal_gpu::list_devices(),
            "-self-test" | "--self-test" => return metal_gpu::self_test(),
            _ => {}
        }
    }
    let Some(arguments) = args::Arguments::parse_gpu(command).context("Run mfc-worker-metal -help for usage")? else {
        print!("{}", args::METAL_HELP);
        return Ok(());
    };
    multi_gpu::run_metal(arguments).await
}

#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
pub async fn run_amd() -> Result<()> {
    let Some(command) = worker_command(env!("MFC_AMD_VERSION")) else { return Ok(()) };
    if let [flag] = command.as_slice() {
        match flag.as_str() {
            "-list-devices" | "--list-devices" => return amd::list_devices(),
            "-self-test" | "--self-test" => return amd::self_test(),
            _ => {}
        }
    }
    let Some(command) = args::parse_amd(command).context("Run mfc-worker-amd -help for usage")? else {
        print!("{}", args::AMD_HELP);
        return Ok(());
    };
    match command {
        args::AmdCommand::Mine(arguments, batch, limits) => multi_gpu::run_amd(arguments, batch, limits).await,
        args::AmdCommand::SpeedTest { devices, batch, limits, seconds, limit_ms, blocking_reset } =>
            amd::speed_test(devices, batch, limits, seconds, limit_ms, blocking_reset),
    }
}

#[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux")))]
pub async fn run_nvidia() -> Result<()> {
    let Some(command) = worker_command(env!("MFC_NVIDIA_VERSION")) else { return Ok(()) };
    if let [flag] = command.as_slice() {
        match flag.as_str() {
            "-list-devices" | "--list-devices" => return nvidia::list_devices(),
            "-self-test" | "--self-test" => return nvidia::self_test(),
            _ => {}
        }
    }
    let Some(arguments) =
        args::Arguments::parse_gpu(command).context("Run mfc-worker-nvidia -help for usage")?
    else {
        print!("{}", args::NVIDIA_HELP);
        return Ok(());
    };
    multi_gpu::run_nvidia(arguments).await
}

fn pool_uri(pool: &str) -> Result<Uri> {
    let uri: Uri = pool.parse().context("invalid -pool WebSocket URL")?;
    ensure!(
        matches!(uri.scheme_str(), Some("ws" | "wss")) && uri.host().is_some(),
        "invalid -pool WebSocket URL",
    );
    Ok(uri)
}

fn worker_headers(worker: &str, wallet: &str) -> Result<HeaderMap> {
    ensure!(worker.len() <= MAX_WORKER_NAME_BYTES && !worker.trim().is_empty()
        && worker.bytes().all(|byte| byte.is_ascii_graphic() || byte == b' '),
        "-name must be nonblank and at most {MAX_WORKER_NAME_BYTES} printable ASCII bytes including any GPU suffix");
    ensure!(decode_account(wallet).is_some(),
        "-wallet must be a public MFChain address or a 0x-prefixed 32-byte AccountId");
    let mut headers = HeaderMap::new();
    headers.insert(
        PAYOUT_ADDRESS_HEADER,
        wallet.parse().context("invalid -wallet header value")?,
    );
    headers.insert(
        WORKER_HEADER,
        worker.parse().context("invalid -name header value")?,
    );
    Ok(headers)
}

async fn run(arguments: args::Arguments) -> Result<()> {
    let args::Arguments { pool, name: worker, wallet, threads, cpu_hash, batch, limits, .. } = arguments;
    let (hash, hash_status) = cpu_hash.detect();
    let completed = Arc::new(AtomicU64::new(0));
    let control = Arc::new(cpu_control::CpuControl::new(
        threads.get(), batch.context("CPU requires a fixed batch")?, limits, hash,
    ));
    let backend = Backend::Cpu { threads, completed: completed.clone(), control: control.clone() };
    let uri = pool_uri(&pool)?;
    let headers = worker_headers(&worker, &wallet)?;
    let (history, messages) = mpsc::channel(HISTORY_CAPACITY);
    let (mut progress, stats) = Progress::new(None, history);
    let sensors = cpu_telemetry::monitor();
    #[cfg(windows)]
    control.monitor(sensors.clone());
    let mut hashrate = HashrateWindow::new(Instant::now(), 0);
    start_display(messages, move |now| {
        let stats = stats.borrow();
        let active = vec![stats.job.as_ref().map_or_else(String::new, |job| {
            format!("{}{}", job.headline(), job.confirmed())
        })];
        let rate = hashrate.sample(now, completed.load(Ordering::Relaxed));
        let mut panel = cpu_panel(&worker, threads.get(), &stats, *sensors.borrow(), now, rate);
        panel.push(hash_status.clone());
        control.append_status(&mut panel);
        (active, panel)
    }).context("could not start the console thread")?;
    drive_cpu(&uri, &headers, &backend, &mut progress, retry_delay).await
}

async fn drive_cpu(
    uri: &Uri,
    headers: &HeaderMap,
    backend: &Backend,
    progress: &mut Progress,
    delay: fn(u8) -> Duration,
) -> Result<()> {
    let mut retries = 0;
    loop {
        progress.state(State::Connecting);
        let attempted_at = Instant::now();
        let (reason, retry_from) = match connect_pool(uri, headers).await {
            Ok(socket) => {
                retries = 0;
                progress.state(State::Waiting);
                progress.notice(String::from("Connected to pool"));
                let reason = run_session(socket, backend, progress).await?;
                (reason, Instant::now())
            }
            Err(error) if matches!(error.downcast_ref::<WebSocketError>(), Some(WebSocketError::Url(_))) => {
                return Err(error);
            }
            Err(error) => (error, if retries == 0 { Instant::now() } else { attempted_at }),
        };
        let next_retry = retry_from + delay(retries);
        retries = (retries + 1).min(QUICK_RETRIES);
        progress.state(State::Retrying {
            until: next_retry,
            gpu_error: false,
            error: format!("{reason:#}"),
        });
        sleep_until(next_retry).await;
    }
}

fn cpu_panel(
    worker: &str,
    threads: usize,
    stats: &progress::Statistics,
    readings: cpu_telemetry::Sensors,
    now: Instant,
    rate: f64,
) -> Vec<String> {
    let state = stats.state.label(now);
    let shares = format!("+{}/-{}", stats.accepted, stats.rejected);
    let hashrate = rate_label(rate);
    let status = format!("CPU | {worker} | Threads={threads} | {state:<16} | 10s={hashrate:>12} | {shares:>19}");
    let measurements = format!(
        "T CPU={:>7} | Load={:>4} | Clock={:>8} | RAM={:>4}",
        value(readings.cpu_temperature.map(|c| format!("{c:.1}")), "°C"),
        value(readings.load.map(|percent| format!("{percent:.0}")), "%"),
        value(readings.clock_mhz, "MHz"),
        value(readings.memory_percent.map(|percent| format!("{percent:.0}")), "%"),
    );
    #[cfg(windows)]
    {
        let zone = value(readings.thermal_zone.map(|c| format!("{c:.1}")), "°C");
        vec![status, format!("{measurements} | ACPI zone={zone:>7}")]
    }
    #[cfg(target_os = "android")]
    {
        let temperature = value(readings.battery_temperature.map(|c| format!("{c:.1}")), "°C");
        let charge = value(readings.battery_percent, "%");
        let thermal = readings.thermal_status.unwrap_or("N/A");
        vec![
            status,
            measurements,
            format!("Battery T={temperature:>7} | Charge={charge:>4} | Thermal={thermal:<9}"),
        ]
    }
    #[cfg(not(any(windows, target_os = "android")))]
    vec![status, measurements]
}

fn retry_delay(queued_retries: u8) -> Duration {
    Duration::from_secs(if queued_retries < QUICK_RETRIES { 10 } else { 60 })
}

async fn connect_pool(uri: &Uri, headers: &HeaderMap) -> Result<PoolSocket> {
    connect_pool_with_tls(uri, headers, None).await
}

async fn connect_pool_with_tls(
    uri: &Uri,
    headers: &HeaderMap,
    connector: Option<Connector>,
) -> Result<PoolSocket> {
    let mut request = uri.into_client_request().context("invalid -pool WebSocket URL")?;
    request.headers_mut().extend(headers.clone());
    request.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(WORK_SUBPROTOCOL));
    let (socket, response) = timeout(
        SOCKET_TIMEOUT,
        connect_async_tls_with_config(request, None, false, connector),
    )
    .await
    .context("pool connection timed out")?
    .context("could not connect to the pool")?;
    ensure!(
        response.headers().get(SEC_WEBSOCKET_PROTOCOL).is_some_and(|value| value == WORK_SUBPROTOCOL),
        "pool did not negotiate {WORK_SUBPROTOCOL}",
    );
    Ok(socket)
}

#[derive(Debug)]
struct InvalidPoolMessage;

impl fmt::Display for InvalidPoolMessage {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("invalid pool message")
    }
}

fn parse_nonce_range(start: &str, end: &str) -> Result<RangeInclusive<u64>> {
    let start = start.parse().context("invalid range start")?;
    let end = end.parse().context("invalid range end")?;
    ensure!(start <= end, "pool returned an empty nonce range");
    Ok(start..=end)
}

async fn run_session(
    mut socket: PoolSocket,
    backend: &Backend,
    progress: &mut Progress,
) -> Result<anyhow::Error> {
    let mut active: Option<MiningJob> = None;
    let mut requested_at: Option<StdInstant> = None;
    let mut heartbeat = interval_at(Instant::now() + HEARTBEAT_INTERVAL, HEARTBEAT_INTERVAL);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Delay);
    let mut awaiting_pong = false;
    let session: Result<anyhow::Error> = async {
        loop {
            tokio::select! {
                biased;
                message = socket.next() => match message.transpose()? {
                    Some(Message::Text(text)) => match serde_json::from_str::<ServerMessage>(&text)
                        .context(InvalidPoolMessage)?
                    {
                        ServerMessage::Job { job_id, block_height, template, nonce, share_target } => {
                            let received_at = StdInstant::now();
                            let range = parse_nonce_range(&nonce.start, &nonce.end_inclusive)
                                .context(InvalidPoolMessage)?;
                            let block = BlockTemplate {
                                height: block_height,
                                parent: decode_hash(&template.best_hash)
                                    .context("invalid best hash").context(InvalidPoolMessage)?,
                                pre_hash: decode_hash(&template.pre_hash)
                                    .context("invalid pre-hash").context(InvalidPoolMessage)?,
                                target: decode_hash(&template.target)
                                    .context("invalid network target").context(InvalidPoolMessage)?,
                                not_before: template.not_before,
                            };
                            let share_target = decode_hash(&share_target)
                                .context("invalid share target").context(InvalidPoolMessage)?;
                            let nonce_count = u128::from(*range.end()) - u128::from(*range.start()) + 1;
                            // On a difficulty change the pool can still accept a block
                            // from the previous range, under its original job ID.
                            if let Some(job) = active.as_mut()
                                && let Some(nonce) = job.final_candidate(&block).await
                            {
                                progress.found_share();
                                send_worker_message(&mut socket, WorkerMessage::SubmitShare {
                                    job_id: job.id, nonce: nonce.to_string(),
                                }).await?;
                            }
                            if let Some(stats) = finish_active_job(&mut active, progress).await? {
                                send_worker_message(&mut socket, stats).await?;
                            }
                            active = Some(MiningJob::start(
                                job_id, block, share_target, range, backend, received_at,
                                requested_at.take().map(|t| received_at.saturating_duration_since(t)).unwrap_or_default(),
                            ));
                            progress.start(job_id, block_height, nonce_count);
                        }
                        ServerMessage::Idle => {
                            requested_at = None;
                            if let Some(stats) = finish_active_job(&mut active, progress).await? {
                                send_worker_message(&mut socket, stats).await?;
                            }
                            progress.finish();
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
                            progress.found_share();
                            WorkerMessage::SubmitShare { job_id, nonce: nonce.to_string() }
                        }
                        None => {
                            if let Some(stats) = finish_active_job(&mut active, progress).await? {
                                send_worker_message(&mut socket, stats).await?;
                            }
                            requested_at = Some(StdInstant::now());
                            WorkerMessage::NextRange { job_id }
                        }
                    };
                    send_worker_message(&mut socket, message).await?;
                }
            }
        }
    }.await;
    let mining_result = finish_active_job(&mut active, progress).await;
    progress.finish();
    let reason = match session {
        Ok(reason) => reason,
        Err(error) if error.is::<WebSocketError>() || error.is::<Elapsed>() || error.is::<InvalidPoolMessage>() => error,
        Err(error) => return Err(error),
    };
    mining_result?;
    Ok(reason)
}

async fn finish_active_job(
    active: &mut Option<MiningJob>,
    progress: &mut Progress,
) -> Result<Option<WorkerMessage>> {
    if let Some(job) = active.take() {
        let job_id = job.id;
        let measurements = job.finish().await.context("mining thread failed")?;
        let stats = WorkerMessage::JobStats {
            job_id,
            hashes: measurements.hashes,
            elapsed_ms: u64::try_from(measurements.elapsed.as_millis()).unwrap_or(u64::MAX).max(1),
        };
        progress.record_measurements(measurements);
        return Ok(Some(stats));
    }
    Ok(None)
}

async fn send_worker_message(socket: &mut PoolSocket, message: WorkerMessage) -> Result<()> {
    let message = Message::Text(serde_json::to_string(&message)?.into());
    timeout(SOCKET_TIMEOUT, socket.send(message)).await??;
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
    use tokio_tungstenite::{
        accept_hdr_async,
        tungstenite::handshake::server::{Request, Response},
    };

    use super::*;

    pub(super) const TEST_WALLET: &str = "tmfcx1qr0q6mcy33zau35pvz8qnt87z02mzmrp04ehd7n0d4m67rg8c4axwyt737x";

    #[test]
    fn worker_name_header_validates_the_full_name_including_a_gpu_suffix() {
        let at_limit = format!("{}-gpu0", "w".repeat(59));
        let above_limit = format!("{}-gpu0", "w".repeat(60));
        let headers = worker_headers(&at_limit, TEST_WALLET).unwrap();
        assert_eq!(headers[WORKER_HEADER].to_str().unwrap(), at_limit);
        for invalid in ["", " ", "rig\t1", "машина", &above_limit] {
            assert!(worker_headers(invalid, TEST_WALLET).is_err());
        }
    }

    #[test]
    fn worker_headers_only_include_valid_public_wallets() {
        let mainnet = "mfcx1qr0q6mcy33zau35pvz8qnt87z02mzmrp04ehd7n0d4m67rg8c4axwm22jed";
        let hex_account = "0xde0d6f048c45de4681608e09acfe13d5b16c617d7376fa6f6d77af0d07c57a67";
        for valid in [mainnet, TEST_WALLET, hex_account] {
            let headers = worker_headers("rig", valid).unwrap();
            assert_eq!(headers[PAYOUT_ADDRESS_HEADER], valid);
        }

        let invalid_checksum = format!("{}q", &mainnet[..mainnet.len() - 1]);
        let uppercase = mainnet.to_ascii_uppercase();
        for invalid in ["example private recovery words", "0x1234", &invalid_checksum, &uppercase] {
            let error = worker_headers("rig", invalid).unwrap_err().to_string();
            assert!(error.starts_with("-wallet must be a public MFChain address"));
            assert!(!error.contains(invalid));
        }
    }

    #[tokio::test]
    async fn cpu_submits_shares_while_console_flush_is_blocked() {
        use std::io::{self, Write};
        use tokio::sync::oneshot;

        struct BlockedOutput(Option<(oneshot::Sender<()>, oneshot::Receiver<()>)>);
        impl Write for BlockedOutput {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                if let Some((entered, release)) = self.0.take() {
                    let _ = entered.send(());
                    let _ = release.blocking_recv();
                }
                Ok(())
            }
        }

        let (history, messages) = mpsc::channel(1);
        let (mut progress, _) = Progress::new(None, history.clone());
        let (entered, blocked) = oneshot::channel();
        let (release, released) = oneshot::channel();
        console::start_display_with(messages, |_| (Vec::new(), Vec::new()), move || {
            console::Display::redirected(BlockedOutput(Some((entered, released))))
        }).unwrap();
        timeout(SOCKET_TIMEOUT, blocked).await.unwrap().unwrap();
        progress.notice("queued while stdout is blocked".into());
        assert_eq!(history.capacity(), 0);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ws://{}/v1/work", listener.local_addr().unwrap()).parse().unwrap();
        let headers = worker_headers("rig", TEST_WALLET).unwrap();
        let backend = Backend::Cpu { threads: std::num::NonZeroUsize::MIN, completed: Arc::default(), control: Arc::default() };
        let worker = drive_cpu(&uri, &headers, &backend, &mut progress, retry_delay);
        let pool = async {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = accept_worker(tcp).await;
            let target = format!("0x{}", "ff".repeat(32));
            socket.send(job_frame(1, "42", "42", &target)).await.unwrap();
            assert!(matches!(receive_worker(&mut socket).await,
                WorkerMessage::SubmitShare { job_id: 1, nonce } if nonce == "42"));
            assert!(matches!(receive_worker(&mut socket).await, WorkerMessage::JobStats { job_id: 1, .. }));
            assert!(matches!(receive_worker(&mut socket).await, WorkerMessage::NextRange { job_id: 1 }));
        };
        timeout(SOCKET_TIMEOUT, async {
            tokio::select! {
                result = worker => panic!("worker stopped while stdout was blocked: {result:?}"),
                () = pool => {}
            }
        }).await.expect("blocked stdout stalled the worker connection");
        assert_eq!(history.capacity(), 0);
        release.send(()).unwrap();
    }

    fn loopback_tls() -> (tokio_rustls::TlsAcceptor, Connector) {
        use rustls::{ClientConfig, RootCertStore, ServerConfig, pki_types::PrivatePkcs8KeyDer};
        use std::sync::Arc;

        let rcgen::CertifiedKey { cert, signing_key } =
            rcgen::generate_simple_self_signed(vec![String::from("localhost")]).unwrap();
        let mut roots = RootCertStore::empty();
        roots.add(cert.der().clone()).unwrap();
        let server = ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(
                vec![cert.der().clone()],
                PrivatePkcs8KeyDer::from(signing_key.serialize_der()).into(),
            )
            .unwrap();
        let client = ClientConfig::builder()
            .with_root_certificates(roots)
            .with_no_client_auth();
        (tokio_rustls::TlsAcceptor::from(Arc::new(server)), Connector::Rustls(Arc::new(client)))
    }

    #[tokio::test]
    async fn exchanges_a_job_and_an_accepted_share_over_wss() {
        let (tls, trusted) = loopback_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let uri = pool_uri(&format!("wss://localhost:{port}/v1/work")).unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let stream = tls.accept(tcp).await.unwrap();
            let mut socket = accept_worker_with(stream, |request| {
                assert_eq!(request.uri().path(), mfc_pool_protocol::WORK_PATH);
                assert_eq!(request.headers()[WORKER_HEADER], "tls-worker");
                assert_eq!(request.headers()[PAYOUT_ADDRESS_HEADER], TEST_WALLET);
            }).await;
            let target = format!("0x{}", "ff".repeat(32));
            socket.send(job_frame(7, "42", "42", &target)).await.unwrap();
            assert!(matches!(receive_worker(&mut socket).await,
                WorkerMessage::SubmitShare { job_id: 7, nonce } if nonce == "42"));
            let accepted = ServerMessage::ShareResult {
                job_id: 7,
                nonce: "42".into(),
                outcome: mfc_pool_protocol::ShareOutcome::Accepted { meets_network_target: false },
            };
            socket.send(Message::Text(serde_json::to_string(&accepted).unwrap().into())).await.unwrap();
            socket.send(Message::Close(None)).await.unwrap();
        });

        let headers = worker_headers("tls-worker", TEST_WALLET).unwrap();
        let socket = connect_pool_with_tls(&uri, &headers, Some(trusted)).await.unwrap();
        let (history, _messages) = mpsc::channel(8);
        let (mut progress, stats) = Progress::new(None, history);
        let backend = Backend::Cpu { threads: std::num::NonZeroUsize::MIN, completed: Arc::default(), control: Arc::default() };
        timeout(SOCKET_TIMEOUT, run_session(socket, &backend, &mut progress))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stats.borrow().accepted, 1);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_untrusted_and_mismatched_wss_certificates() {
        let (tls, trusted) = loopback_tls();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            for _ in 0..2 {
                let (tcp, _) = listener.accept().await.unwrap();
                assert!(tls.accept(tcp).await.is_err());
            }
        });

        let headers = HeaderMap::new();
        let localhost = pool_uri(&format!("wss://localhost:{port}/v1/work")).unwrap();
        let wrong_host = pool_uri(&format!("wss://127.0.0.1:{port}/v1/work")).unwrap();
        let untrusted = connect_pool(&localhost, &headers).await.unwrap_err();
        let wrong_name = connect_pool_with_tls(&wrong_host, &headers, Some(trusted))
            .await
            .unwrap_err();
        for error in [untrusted, wrong_name] {
            let Some(WebSocketError::Io(error)) = error.downcast_ref::<WebSocketError>() else {
                panic!("expected a TLS connection error: {error:#}");
            };
            let certificate_error = error
                .get_ref()
                .and_then(|error| error.downcast_ref::<rustls::Error>());
            assert!(matches!(certificate_error, Some(rustls::Error::InvalidCertificate(_))));
        }
        server.await.unwrap();
    }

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
                let mut socket = accept_worker(tcp).await;
                if graceful {
                    socket.send(Message::Close(None)).await.unwrap();
                }
            }
        });

        let (messages, _output) = mpsc::channel(8);
        let (mut progress, _) = Progress::new(None, messages);
        for _ in 0..2 {
            let socket = connect_pool(&uri, &HeaderMap::new()).await.unwrap();
            let backend = Backend::Cpu { threads: std::num::NonZeroUsize::MIN, completed: Arc::default(), control: Arc::default() };
            timeout(SOCKET_TIMEOUT, run_session(socket, &backend, &mut progress))
                .await
                .expect("worker did not notice the disconnect")
                .expect("socket failure should allow another attempt");
        }
        server.await.unwrap();
    }

    #[tokio::test]
    async fn cpu_reconnects_after_invalid_pool_messages_and_submits_work() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ws://{}/v1/work", listener.local_addr().unwrap()).parse().unwrap();
        let (messages, _output) = mpsc::channel(8);
        let (mut progress, _) = Progress::new(None, messages);
        let headers = HeaderMap::new();
        let backend = Backend::Cpu { threads: std::num::NonZeroUsize::MIN, completed: Arc::default(), control: Arc::default() };
        let worker = drive_cpu(&uri, &headers, &backend, &mut progress, |_| Duration::from_millis(10));
        let pool = async {
            let target = format!("0x{}", "ff".repeat(32));
            let invalid_messages = [
                Message::Text("{".into()),
                job_frame(2, "invalid", "1", &target),
                job_frame(3, "2", "1", &target),
                job_frame(4, "0", "1", "invalid"),
            ];
            for invalid in invalid_messages {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut socket = accept_worker(tcp).await;
                socket.send(mock_job(1, "4294967295")).await.unwrap();
                socket.send(invalid).await.unwrap();
                // Keep the pool socket open until the worker ends this session itself.
                assert!(matches!(socket.next().await, None | Some(Err(_))));
            }

            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = accept_worker(tcp).await;
            socket.send(job_frame(5, "42", "42", &target)).await.unwrap();
            assert!(matches!(receive_worker(&mut socket).await,
                WorkerMessage::SubmitShare { job_id: 5, nonce } if nonce == "42"));
        };

        timeout(SOCKET_TIMEOUT, async {
            tokio::select! {
                result = worker => panic!("worker stopped instead of reconnecting: {result:?}"),
                () = pool => {}
            }
        }).await.expect("CPU worker did not resume mining");
    }

    #[tokio::test]
    async fn reports_exhausted_and_replaced_jobs_even_when_no_shares_are_found() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ws://{}/v1/work", listener.local_addr().unwrap()).parse().unwrap();
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = accept_worker(tcp).await;
            socket.send(mock_job(1, "9")).await.unwrap();
            assert!(matches!(receive_worker(&mut socket).await,
                WorkerMessage::JobStats { job_id: 1, hashes: 10, elapsed_ms: 1.. }));
            assert!(matches!(receive_worker(&mut socket).await, WorkerMessage::NextRange { job_id: 1 }));

            socket.send(mock_job(2, "4294967295")).await.unwrap();
            socket.send(mock_job(3, "4294967295")).await.unwrap();
            assert!(matches!(receive_worker(&mut socket).await,
                WorkerMessage::JobStats { job_id: 2, elapsed_ms: 1.., .. }));
            socket.send(Message::Close(None)).await.unwrap();
        });

        let (messages, _output) = mpsc::channel(8);
        let (mut progress, _) = Progress::new(None, messages);
        let socket = connect_pool(&uri, &HeaderMap::new()).await.unwrap();
        let backend = Backend::Cpu { threads: std::num::NonZeroUsize::MIN, completed: Arc::default(), control: Arc::default() };
        timeout(SOCKET_TIMEOUT, run_session(socket, &backend, &mut progress))
            .await.unwrap().unwrap();
        server.await.unwrap();
    }

    #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
    #[tokio::test]
    #[ignore = "requires a local Metal GPU"]
    async fn metal_shares_and_next_range_reach_the_pool() {
        let gpu = metal_gpu::GpuMiner::new(0).unwrap();
        let backend = Backend::Metal {
            gpu: std::sync::Arc::new(std::sync::Mutex::new(gpu)),
            completed: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        gpu_shares_and_next_range_reach_the_pool(backend).await;
    }

    #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
    #[tokio::test]
    #[ignore = "requires a local AMD GPU with OpenCL"]
    async fn amd_shares_and_next_range_reach_the_pool() {
        let gpu = amd::GpuMiner::new(0).unwrap();
        let backend = Backend::Amd {
            gpu: std::sync::Arc::new(std::sync::Mutex::new(gpu)),
            completed: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        gpu_shares_and_next_range_reach_the_pool(backend).await;
    }

    #[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux")))]
    #[tokio::test]
    #[ignore = "requires a local NVIDIA GPU with CUDA"]
    async fn nvidia_shares_and_next_range_reach_the_pool() {
        let devices = nvidia::inventory().unwrap();
        let gpu = nvidia::GpuMiner::from_device(&devices[0]).unwrap();
        let backend = Backend::Nvidia {
            gpu: std::sync::Arc::new(std::sync::Mutex::new(gpu)),
            completed: std::sync::Arc::new(std::sync::atomic::AtomicU64::new(0)),
        };
        gpu_shares_and_next_range_reach_the_pool(backend).await;
    }

    #[cfg(any(all(target_os = "macos", feature = "metal-gpu"), all(any(windows, target_os = "linux"), feature = "amd-opencl"), all(feature = "nvidia-cuda", target_arch = "x86_64", any(windows, target_os = "linux"))))]
    async fn gpu_shares_and_next_range_reach_the_pool(backend: Backend) {
        mining::replacement_tests::check_in_flight_solution(&backend).await;
        mining::replacement_tests::check_queued_solution(&backend).await;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri = format!("ws://{}/v1/work", listener.local_addr().unwrap()).parse().unwrap();
        let first = u64::MAX - 7;
        let server = tokio::spawn(async move {
            let (tcp, _) = listener.accept().await.unwrap();
            let mut socket = accept_worker(tcp).await;
            socket.send(job_frame(1, &first.to_string(), &u64::MAX.to_string(), &format!("0x{}", "ff".repeat(32))))
                .await.unwrap();
            let mut nonces = Vec::new();
            for _ in 0..8 {
                let WorkerMessage::SubmitShare { job_id: 1, nonce } = receive_worker(&mut socket).await else {
                    panic!("expected a GPU share for job 1");
                };
                nonces.push(nonce.parse::<u64>().unwrap());
            }
            nonces.sort_unstable();
            assert_eq!(nonces, (first..=u64::MAX).collect::<Vec<_>>());
            assert!(matches!(receive_worker(&mut socket).await,
                WorkerMessage::JobStats { job_id: 1, hashes: 8, elapsed_ms: 1.. }));
            assert!(matches!(receive_worker(&mut socket).await, WorkerMessage::NextRange { job_id: 1 }));
            socket.send(Message::Close(None)).await.unwrap();
        });
        let (messages, _output) = mpsc::channel(8);
        let (mut progress, _) = Progress::new(None, messages);
        let socket = connect_pool(&uri, &HeaderMap::new()).await.unwrap();
        timeout(SOCKET_TIMEOUT, run_session(socket, &backend, &mut progress)).await.unwrap().unwrap();
        server.await.unwrap();
    }

    async fn accept_worker(tcp: TcpStream) -> WebSocketStream<TcpStream> {
        accept_worker_with(tcp, |_| {}).await
    }

    pub(super) async fn accept_worker_with<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        stream: S,
        inspect: impl FnOnce(&Request) + Unpin,
    ) -> WebSocketStream<S> {
        accept_hdr_async(stream, |request: &Request, mut response: Response| {
            assert_eq!(request.headers()[SEC_WEBSOCKET_PROTOCOL], WORK_SUBPROTOCOL);
            inspect(request);
            response.headers_mut().insert(SEC_WEBSOCKET_PROTOCOL, HeaderValue::from_static(WORK_SUBPROTOCOL));
            Ok(response)
        }).await.unwrap()
    }

    pub(super) async fn receive_worker<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Unpin>(
        socket: &mut WebSocketStream<S>,
    ) -> WorkerMessage {
        let message = socket.next().await.unwrap().unwrap();
        serde_json::from_str(message.to_text().unwrap()).unwrap()
    }

    fn mock_job(id: u64, end: &str) -> Message {
        job_frame(id, "0", end, &format!("0x{}", "00".repeat(32)))
    }

    pub(super) fn job_frame(id: u64, start: &str, end: &str, share_target: &str) -> Message {
        let zero = format!("0x{}", "00".repeat(32));
        let frame = serde_json::json!({
            "type": "job", "jobId": id, "blockHeight": 1,
            "template": {"bestHash": zero, "preHash": zero, "target": zero, "notBefore": 0},
            "nonce": {"start": start, "endInclusive": end},
            "shareTarget": share_target,
        });
        Message::Text(frame.to_string().into())
    }
}
