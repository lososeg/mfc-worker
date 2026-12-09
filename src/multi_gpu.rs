use std::{
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use tokio::{
    sync::{mpsc, watch},
    task::JoinSet,
    time::{self, Instant, MissedTickBehavior},
};
use tokio_tungstenite::tungstenite::{
    Error as WebSocketError,
    http::{HeaderMap, Uri},
};

use crate::{
    QUICK_RETRIES,
    amd::{self, GpuDevice, GpuMiner, PciAddress},
    amd_telemetry::{self, Sensors},
    args::Arguments,
    connect_pool,
    console::{Display, rate_label, value},
    mining::Backend,
    pool_uri,
    progress::{Progress, State, Statistics},
    retry_delay, run_session, worker_headers,
};

struct Row {
    index: usize,
    model: String,
    worker: String,
    stats: watch::Receiver<Statistics>,
    completed: Arc<AtomicU64>,
    previous: u64,
    rate: f64,
}

pub(crate) async fn run(arguments: Arguments) -> Result<()> {
    let uri = pool_uri(&arguments.pool)?;
    let inventory = amd::inventory()?;
    let indices = arguments.devices.resolve(inventory.len())?;
    let multiple = indices.len() > 1;
    let slots = indices
        .iter()
        .map(|&index| unique_slot(&inventory, index))
        .collect();
    let sensors = amd_telemetry::monitor(slots);
    let mut workers = JoinSet::new();
    let mut rows = Vec::new();
    let (history, messages) = mpsc::unbounded_channel();
    for index in indices {
        let device = inventory[index].clone();
        let worker = name_for(&arguments.name, index, multiple);
        let headers = worker_headers(&worker, &arguments.wallet)?;
        let (progress, stats) = Progress::new(multiple.then_some(index), history.clone());
        let completed = Arc::new(AtomicU64::new(0));
        rows.push(Row {
            index,
            model: device.name.clone(),
            worker,
            stats,
            completed: completed.clone(),
            previous: 0,
            rate: 0.0,
        });
        workers.spawn(supervise(device, uri.clone(), headers, progress, completed));
    }
    drop(history);
    render(rows, sensors, messages).await
}

fn unique_slot(inventory: &[GpuDevice], index: usize) -> Option<PciAddress> {
    // ADL does not provide a PCI domain. Avoid assigning a sensor when BDF is ambiguous.
    let address = inventory[index].pci?;
    let key = address.adl_key()?;
    (inventory
        .iter()
        .filter_map(|device| device.pci)
        .filter(|pci| (pci.bus, pci.device, pci.function) == key)
        .count()
        == 1)
        .then_some(address)
}

fn name_for(base: &str, index: usize, multiple: bool) -> String {
    if multiple {
        format!("{base}-gpu{index}")
    } else {
        base.to_owned()
    }
}

async fn supervise(
    device: GpuDevice,
    uri: Uri,
    headers: HeaderMap,
    mut progress: Progress,
    completed: Arc<AtomicU64>,
) {
    let mut failures = 0;
    loop {
        progress.state(State::Initializing);
        let device = device.clone();
        let result: Result<()> = async {
            let gpu = tokio::task::spawn_blocking(move || GpuMiner::from_device(&device))
                .await
                .context("AMD initialization thread failed")??;
            let backend = Backend::Amd {
                gpu: Arc::new(Mutex::new(gpu)),
                completed: completed.clone(),
            };
            drive_device(&uri, &headers, &backend, &mut progress, retry_delay).await
        }
        .await;
        let Err(error) = result else { return };
        let next = Instant::now() + retry_delay(failures);
        failures = (failures + 1).min(QUICK_RETRIES);
        progress.state(State::Retrying {
            until: next,
            gpu_error: true,
            error: format!("{error:#}"),
        });
        time::sleep_until(next).await;
    }
}

async fn drive_device(
    uri: &Uri,
    headers: &HeaderMap,
    backend: &Backend,
    progress: &mut Progress,
    delay: fn(u8) -> Duration,
) -> Result<()> {
    let mut retries = 0;
    loop {
        progress.state(State::Connecting);
        let attempted = Instant::now();
        let (error, since) = match connect_pool(uri, headers).await {
            Ok(socket) => {
                progress.state(State::Waiting);
                retries = 0;
                (
                    run_session(socket, backend, progress).await?,
                    Instant::now(),
                )
            }
            Err(error)
                if matches!(
                    error.downcast_ref::<WebSocketError>(),
                    Some(WebSocketError::Url(_))
                ) =>
            {
                return Err(error);
            }
            Err(error) => (
                error,
                if retries == 0 {
                    Instant::now()
                } else {
                    attempted
                },
            ),
        };
        let until = since + delay(retries);
        retries = (retries + 1).min(QUICK_RETRIES);
        progress.state(State::Retrying {
            until,
            gpu_error: false,
            error: format!("{error:#}"),
        });
        time::sleep_until(until).await;
    }
}

async fn render(
    mut rows: Vec<Row>,
    sensors: watch::Receiver<Vec<Sensors>>,
    mut messages: mpsc::UnboundedReceiver<String>,
) -> Result<()> {
    let mut display = Display::new();
    let multiple = rows.len() > 1;
    let mut timer = time::interval(Duration::from_millis(200));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut last_sample = Instant::now();
    loop {
        timer.tick().await;
        let now = Instant::now();
        let elapsed = now.saturating_duration_since(last_sample);
        if elapsed >= Duration::from_secs(1) {
            for row in &mut rows {
                let hashes = row.completed.load(Ordering::Relaxed);
                row.rate = hashes.wrapping_sub(row.previous) as f64 / elapsed.as_secs_f64();
                row.previous = hashes;
            }
            last_sample = now;
        }
        let total = rows.iter().map(|row| row.rate).sum();
        let mut panel = vec![format!("AMD GPU | Total {:>12}", rate_label(total))];
        let mut active = Vec::new();
        for (row, sensor) in rows.iter().zip(sensors.borrow().iter()) {
            let stats = row.stats.borrow();
            active.push(stats.job.as_ref().map_or_else(String::new, |job| {
                let prefix = if multiple {
                    format!("GPU {} | ", row.index)
                } else {
                    String::new()
                };
                format!("{prefix}{}{}", job.headline(), job.confirmed())
            }));
            panel.extend(render_row(row, &stats, *sensor, now));
        }
        display.refresh(now, &active, &panel, &mut messages)?;
    }
}

fn render_row(row: &Row, stats: &Statistics, sensors: Sensors, now: Instant) -> [String; 2] {
    let state = stats.state.label(now);
    let temperature = value(sensors.temperature.map(|v| format!("{v:.1}")), "°C");
    let shares = format!("+{}/-{}", stats.accepted, stats.rejected);
    let status = format!(
        "GPU {} {} | {} | {state:<16} | {:>12} | {shares:>19}",
        row.index,
        row.model,
        row.worker,
        rate_label(row.rate),
    );
    let readings = format!(
        "  T={temperature:>7} | Hot={:>7} | Load={:>4} | Core={:>8} | Mem={:>8} | VRAM={:>8} | ASIC={:>8} | Fan={:>8}",
        value(sensors.hotspot.map(|v| format!("{v:.0}")), "°C"),
        value(sensors.load, "%"),
        value(sensors.core.map(|v| format!("{v:.0}")), "MHz"),
        value(sensors.memory.map(|v| format!("{v:.0}")), "MHz"),
        value(sensors.vram, "MB"),
        value(sensors.power.map(|v| format!("{v:.1}")), "W"),
        value(sensors.fan, "RPM")
    );
    [status, readings]
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use crate::mining::Measurements;
    use futures_util::SinkExt;
    use mfc_pool_protocol::{ShareOutcome, WORKER_HEADER, WorkerMessage};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::{
        PAYOUT_ADDRESS_HEADER,
        tests::{accept_worker_with, job_frame, receive_worker},
    };

    #[test]
    fn gpu_keeps_each_jobs_nonces_and_confirmations_separate() {
        let (history, mut messages) = mpsc::unbounded_channel();
        let (mut gpu, stats) = Progress::new(Some(1), history);
        gpu.start(1, 100, 4_000_000);
        gpu.found_share();
        gpu.record_measurements(Measurements {
            hashes: 2_000_000,
            elapsed: Duration::from_secs(2),
        });
        gpu.record_result(
            1,
            ShareOutcome::Accepted {
                meets_network_target: false,
            },
        );
        assert_eq!(
            stats.borrow().job.as_ref().unwrap().confirmed(),
            " | Принято: 1"
        );

        gpu.start(2, 101, 100);
        gpu.record_result(
            1,
            ShareOutcome::Accepted {
                meets_network_target: false,
            },
        );
        assert_eq!(
            stats.borrow().job.as_ref().unwrap().confirmed(),
            " | Принято: 0"
        );
        assert_eq!(
            messages.try_recv().unwrap(),
            "GPU 1 | Блок #100 | Nonce: 4M | Найдено шар: 1 | Обработано nonce: 2M | Хешрейт: 1.00 MH/s | Принято: 1",
        );
        gpu.finish();
        assert_eq!(
            messages.try_recv().unwrap(),
            "GPU 1 | Блок #101 | Nonce: 100 | Найдено шар: 0 | Принято: 0",
        );
    }

    #[tokio::test]
    async fn device_sessions_keep_working_independently_through_a_disconnect() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Uri = format!("ws://{}/v1/work", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let mut sessions = JoinSet::new();
        for index in 0..2 {
            let uri = uri.clone();
            let headers = worker_headers(&name_for("rig", index, true), "public-wallet").unwrap();
            sessions.spawn(async move {
                let (history, _messages) = mpsc::unbounded_channel();
                let (mut progress, _) = Progress::new(Some(index), history);
                let backend = Backend::Cpu(NonZeroUsize::MIN);
                drive_device(&uri, &headers, &backend, &mut progress, |_| {
                    Duration::from_millis(50)
                })
                .await
                .unwrap();
            });
        }
        time::timeout(Duration::from_secs(5), async {
            let accept = || async {
                let (tcp, _) = listener.accept().await.unwrap();
                let mut name = String::new();
                let socket = accept_worker_with(tcp, |request| {
                    assert_eq!(request.headers()[PAYOUT_ADDRESS_HEADER], "public-wallet");
                    name = request.headers()[WORKER_HEADER]
                        .to_str()
                        .unwrap()
                        .to_owned();
                })
                .await;
                (name, socket)
            };
            let first = accept().await;
            let second = accept().await;
            let ((name0, mut gpu0), (name1, mut gpu1)) = if first.0 == "rig-gpu0" {
                (first, second)
            } else {
                (second, first)
            };
            assert_eq!(name0, "rig-gpu0");
            assert_eq!(name1, "rig-gpu1");
            gpu0.send(Message::Close(None)).await.unwrap();
            drop(gpu0);

            let target = format!("0x{}", "ff".repeat(32));
            gpu1.send(job_frame(2, "20", "20", &target)).await.unwrap();
            assert!(matches!(receive_worker(&mut gpu1).await,
                WorkerMessage::SubmitShare { job_id: 2, nonce } if nonce == "20"));
            let (name, mut recovered) = accept().await;
            assert_eq!(name, "rig-gpu0");
            recovered
                .send(job_frame(3, "30", "30", &target))
                .await
                .unwrap();
            assert!(matches!(receive_worker(&mut recovered).await,
                WorkerMessage::SubmitShare { job_id: 3, nonce } if nonce == "30"));
        })
        .await
        .unwrap();
    }
}
