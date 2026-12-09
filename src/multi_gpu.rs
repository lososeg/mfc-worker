use std::{
    io::{self, IsTerminal, Write},
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use anyhow::{Context, Result};
use crossterm::{
    cursor, queue,
    style::Print,
    terminal::{self, Clear, ClearType},
};
use mfc_pool_protocol::ShareOutcome;
use tokio::{
    sync::watch,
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
    mining::{Backend, Measurements},
    pool_uri,
    progress::SessionProgress,
    retry_delay, run_session, worker_headers,
};

enum State {
    Initializing,
    Connecting,
    Waiting,
    Mining(u32),
    Retrying {
        until: Instant,
        gpu_error: bool,
        error: String,
    },
}

struct Statistics {
    state: State,
    accepted: u64,
    rejected: u64,
}

struct GpuProgress(watch::Sender<Statistics>);

impl GpuProgress {
    fn new() -> (Self, watch::Receiver<Statistics>) {
        let (sender, receiver) = watch::channel(Statistics {
            state: State::Initializing,
            accepted: 0,
            rejected: 0,
        });
        (Self(sender), receiver)
    }

    fn state(&mut self, state: State) {
        self.0.send_modify(|stats| stats.state = state);
    }
}

impl SessionProgress for GpuProgress {
    fn start(&mut self, _id: u64, height: u32, _nonce_count: u128) -> io::Result<()> {
        self.state(State::Mining(height));
        Ok(())
    }

    fn found_share(&mut self) -> io::Result<()> {
        Ok(())
    }

    fn record_result(&mut self, _id: u64, outcome: ShareOutcome) {
        self.0.send_modify(|stats| match outcome {
            ShareOutcome::Accepted { .. } => stats.accepted = stats.accepted.saturating_add(1),
            ShareOutcome::Rejected { .. } => stats.rejected = stats.rejected.saturating_add(1),
        });
    }

    fn record_measurements(&mut self, _measurements: Measurements) {
        self.state(State::Waiting);
    }

    fn finish(&mut self) -> io::Result<()> {
        self.idle()
    }

    fn idle(&mut self) -> io::Result<()> {
        self.state(State::Waiting);
        Ok(())
    }
}

struct Row {
    index: usize,
    model: String,
    worker: String,
    stats: watch::Receiver<Statistics>,
    completed: Arc<AtomicU64>,
    previous: u64,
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
    for index in indices {
        let device = inventory[index].clone();
        let worker = name_for(&arguments.name, index, multiple);
        let headers = worker_headers(&worker, &arguments.wallet)?;
        let (progress, stats) = GpuProgress::new();
        let completed = Arc::new(AtomicU64::new(0));
        rows.push(Row {
            index,
            model: device.name.clone(),
            worker,
            stats,
            completed: completed.clone(),
            previous: 0,
        });
        workers.spawn(supervise(device, uri.clone(), headers, progress, completed));
    }
    render(rows, sensors).await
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
    mut progress: GpuProgress,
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
    progress: &mut GpuProgress,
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

async fn render(mut rows: Vec<Row>, sensors: watch::Receiver<Vec<Sensors>>) -> Result<()> {
    let mut output = io::stdout();
    let mut timer = time::interval(Duration::from_secs(1));
    timer.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let mut lines = 0;
    let mut polls = 0;
    let mut previous = Instant::now();
    loop {
        timer.tick().await;
        polls += 1;
        let now = Instant::now();
        let elapsed = now
            .saturating_duration_since(previous)
            .as_secs_f64()
            .max(0.001);
        previous = now;
        let current = sensors.borrow().clone();
        let mut total = 0.0;
        let mut snapshot = Vec::with_capacity(rows.len() + 1);
        for (row, sensor) in rows.iter_mut().zip(current) {
            let hashes = row.completed.load(Ordering::Relaxed);
            let rate = hashes.wrapping_sub(row.previous) as f64 / elapsed;
            row.previous = hashes;
            total += rate;
            snapshot.push(render_row(row, sensor, rate, now));
        }
        snapshot.insert(0, format!("AMD GPU | Total {}", rate_label(total)));
        let screen = if output.is_terminal() {
            terminal::size().ok().filter(|&(width, _)| width >= 35)
        } else {
            None
        };
        let frame = screen.and_then(|(width, height)| {
            let frame = wrap_rows(&snapshot, usize::from(width) - 1);
            (frame.len() < usize::from(height) && lines < height).then_some(frame)
        });
        if let Some(frame) = frame {
            let current_lines = frame.len() as u16;
            if lines > 0 {
                queue!(output, cursor::MoveUp(lines))?;
            }
            for index in 0..lines.max(current_lines) {
                queue!(
                    output,
                    cursor::MoveToColumn(0),
                    Clear(ClearType::CurrentLine)
                )?;
                if let Some(line) = frame.get(usize::from(index)) {
                    queue!(output, Print(line))?;
                }
                queue!(output, Print("\r\n"))?;
            }
            if current_lines < lines {
                queue!(output, cursor::MoveUp(lines - current_lines))?;
            }
            lines = current_lines;
        } else if polls == 1 || polls % 10 == 0 {
            for line in snapshot {
                writeln!(output, "{line}")?;
            }
            lines = 0;
        } else {
            continue;
        }
        output.flush()?;
    }
}

fn render_row(row: &Row, sensors: Sensors, rate: f64, now: Instant) -> String {
    let stats = row.stats.borrow();
    let (state, error) = match &stats.state {
        State::Initializing => ("initializing".into(), None),
        State::Connecting => ("connecting".into(), None),
        State::Waiting => ("awaiting job".into(), None),
        State::Mining(height) => (format!("#{height}"), None),
        State::Retrying {
            until,
            gpu_error,
            error,
        } => {
            let what = if *gpu_error {
                "worker error"
            } else {
                "offline"
            };
            let seconds = until.saturating_duration_since(now).as_secs_f64().ceil() as u64;
            (format!("{what} {seconds}s"), Some(error.as_str()))
        }
    };
    let temperature = value(sensors.temperature.map(|v| format!("{v:.1}")), "°C");
    let mut line = format!(
        "GPU {} {} | {} | {state} | {} | +{}/-{} | T={temperature}",
        row.index,
        row.model,
        row.worker,
        rate_label(rate),
        stats.accepted,
        stats.rejected
    );
    line.push_str(&format!(
        " | Hot={} | Load={} | Core={} | Mem={} | VRAM={} | ASIC={} | Fan={}",
        value(sensors.hotspot.map(|v| format!("{v:.0}")), "°C"),
        value(sensors.load, "%"),
        value(sensors.core.map(|v| format!("{v:.0}")), "MHz"),
        value(sensors.memory.map(|v| format!("{v:.0}")), "MHz"),
        value(sensors.vram, "MB"),
        value(sensors.power.map(|v| format!("{v:.1}")), "W"),
        value(sensors.fan, "RPM")
    ));
    if let Some(error) = error {
        line.push_str(&format!(" | {}", error.replace(['\r', '\n'], " ")));
    }
    line
}

fn value<T: std::fmt::Display>(data: Option<T>, unit: &str) -> String {
    data.map_or_else(|| "N/A".into(), |value| format!("{value}{unit}"))
}

fn wrap_rows(rows: &[String], width: usize) -> Vec<String> {
    let mut lines = Vec::new();
    for row in rows {
        let mut line = String::new();
        for field in row.split(" | ") {
            let field: String = field
                .chars()
                .map(|c| {
                    if c == '°' || (c.is_ascii() && !c.is_control()) {
                        c
                    } else {
                        '?'
                    }
                })
                .collect();
            if !line.is_empty() {
                if line.chars().count() + 3 + field.chars().count() <= width {
                    line.push_str(" | ");
                } else {
                    lines.push(std::mem::replace(&mut line, String::from("  ")));
                }
            }
            for c in field.chars() {
                if line.chars().count() == width {
                    lines.push(std::mem::replace(&mut line, String::from("  ")));
                }
                line.push(c);
            }
        }
        lines.push(line);
    }
    lines
}

fn rate_label(rate: f64) -> String {
    for (scale, unit) in [(1e9, "GH/s"), (1e6, "MH/s"), (1e3, "kH/s")] {
        if rate >= scale {
            return format!("{:.2}{unit}", rate / scale);
        }
    }
    format!("{rate:.0}H/s")
}

#[cfg(test)]
mod tests {
    use std::num::NonZeroUsize;

    use futures_util::SinkExt;
    use mfc_pool_protocol::{WORKER_HEADER, WorkerMessage};
    use tokio::net::TcpListener;
    use tokio_tungstenite::tungstenite::Message;

    use super::*;
    use crate::{
        PAYOUT_ADDRESS_HEADER,
        tests::{accept_worker_with, job_frame, receive_worker},
    };

    #[test]
    fn console_wraps_without_discarding_sensor_values() {
        let rows = vec!["GPU 0 AMD Radeon RX 480 | T=70.0°C | Hot=N/A | Fan=2216RPM".into()];
        assert_eq!(
            wrap_rows(&rows, 35),
            [
                "GPU 0 AMD Radeon RX 480 | T=70.0°C",
                "  Hot=N/A | Fan=2216RPM"
            ]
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
                let (mut progress, _) = GpuProgress::new();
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
