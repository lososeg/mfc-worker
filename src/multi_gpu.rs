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
    time::{self, Instant},
};
use tokio_tungstenite::tungstenite::{
    Error as WebSocketError,
    http::{HeaderMap, Uri},
};

use crate::{
    QUICK_RETRIES,
    args::Arguments,
    connect_pool,
    console::{HISTORY_CAPACITY, HashrateWindow, rate_label, start_display},
    mining::Backend,
    pool_uri,
    progress::{Progress, State, Statistics},
    retry_delay, run_session, worker_headers,
};

#[cfg(all(
    feature = "nvidia-cuda",
    target_arch = "x86_64",
    any(windows, target_os = "linux")
))]
use crate::nvidia;
#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
use crate::amd;
#[cfg(all(windows, feature = "amd-opencl"))]
use crate::{
    amd::PciAddress,
    amd_telemetry::{self, Sensors},
    console::value,
    control::thermal::Temperature,
};

#[derive(Clone)]
enum Device {
    #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
    Metal(crate::metal_gpu::GpuDevice),
    #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
    Amd(amd::GpuDevice),
    #[cfg(all(
        feature = "nvidia-cuda",
        target_arch = "x86_64",
        any(windows, target_os = "linux")
    ))]
    Nvidia(nvidia::Device),
}

impl Device {
    fn name(&self) -> &str {
        match self {
            #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
            Self::Metal(device) => &device.name,
            #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
            Self::Amd(device) => &device.name,
            #[cfg(all(
                feature = "nvidia-cuda",
                target_arch = "x86_64",
                any(windows, target_os = "linux")
            ))]
            Self::Nvidia(device) => &device.name,
        }
    }

    fn backend(&self, completed: Arc<AtomicU64>) -> Result<Backend> {
        match self {
            #[cfg(all(target_os = "macos", feature = "metal-gpu"))]
            Self::Metal(device) => Ok(Backend::Metal {
                gpu: Arc::new(Mutex::new(crate::metal_gpu::GpuMiner::from_device(device)?)),
                completed,
            }),
            #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
            Self::Amd(device) => Ok(Backend::Amd {
                gpu: Arc::new(Mutex::new(amd::GpuMiner::from_device(device)?)),
                completed,
            }),
            #[cfg(all(
                feature = "nvidia-cuda",
                target_arch = "x86_64",
                any(windows, target_os = "linux")
            ))]
            Self::Nvidia(device) => Ok(Backend::Nvidia {
                gpu: Arc::new(Mutex::new(nvidia::GpuMiner::from_device(device)?)),
                completed,
            }),
        }
    }

    #[cfg(all(windows, feature = "amd-opencl"))]
    fn amd_pci(&self) -> Option<PciAddress> {
        match self {
            Self::Amd(device) => device.pci,
            #[cfg(all(
                feature = "nvidia-cuda",
                target_arch = "x86_64",
                any(windows, target_os = "linux")
            ))]
            Self::Nvidia(_) => None,
        }
    }
}

struct Row {
    index: usize,
    model: String,
    worker: String,
    stats: watch::Receiver<Statistics>,
    completed: Arc<AtomicU64>,
    hashrate: HashrateWindow,
    rate: f64,
    load: u8,
    #[cfg(all(windows, feature = "amd-opencl"))]
    thermal: Option<watch::Receiver<(u8, amd::ThermalState)>>,
    #[cfg(all(target_os = "linux", feature = "amd-opencl"))]
    amd_limits: Option<crate::args::Limits>,
}

#[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
pub(crate) async fn run_amd(arguments: Arguments, batch: Option<usize>, limits: crate::args::Limits) -> Result<()> {
    let inventory = amd::inventory()?.into_iter().map(|mut device| {
        device.batch = batch;
        device.limits = limits;
        Device::Amd(device)
    }).collect();
    run(arguments, inventory, "AMD").await
}

#[cfg(all(
    feature = "nvidia-cuda",
    target_arch = "x86_64",
    any(windows, target_os = "linux")
))]
pub(crate) async fn run_nvidia(arguments: Arguments) -> Result<()> {
    let inventory = nvidia::inventory()?
        .into_iter()
        .map(|mut device| {
            device.batch = arguments.batch;
            device.load = arguments.limits.load;
            Device::Nvidia(device)
        })
        .collect();
    run(arguments, inventory, "NVIDIA").await
}

#[cfg(all(target_os = "macos", feature = "metal-gpu"))]
pub(crate) async fn run_metal(arguments: Arguments) -> Result<()> {
    let inventory = crate::metal_gpu::inventory()?.into_iter().map(|mut device| {
        device.batch = arguments.batch;
        device.load = arguments.limits.load;
        Device::Metal(device)
    }).collect();
    run(arguments, inventory, "Metal").await
}

async fn run(arguments: Arguments, inventory: Vec<Device>, vendor: &'static str) -> Result<()> {
    let uri = pool_uri(&arguments.pool)?;
    let indices = arguments.devices.resolve(inventory.len())?;
    let multiple = indices.len() > 1;
    #[cfg(all(
        feature = "nvidia-cuda",
        target_arch = "x86_64",
        any(windows, target_os = "linux")
    ))]
    for &index in &indices {
        match &inventory[index] {
            Device::Nvidia(device) => device.check()?,
            #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
            Device::Amd(_) => {}
        }
    }
    #[cfg(all(windows, feature = "amd-opencl"))]
    let sensors = matches!(inventory.first(), Some(Device::Amd(_))).then(|| {
        let slots = indices
            .iter()
            .map(|&index| unique_slot(&inventory, index))
            .collect();
        amd_telemetry::monitor(slots)
    });
    let mut workers = JoinSet::new();
    let mut rows = Vec::new();
    let (history, messages) = mpsc::channel(HISTORY_CAPACITY);
    for index in indices {
        let device = inventory[index].clone();
        #[cfg(all(windows, feature = "amd-opencl"))]
        let mut thermal = None;
        #[cfg(all(target_os = "linux", feature = "amd-opencl"))]
        let mut amd_limits = None;
        #[cfg(all(any(windows, target_os = "linux"), feature = "amd-opencl"))]
        let device = match device {
            Device::Amd(mut gpu) => {
                gpu.history = Some(history.clone());
                #[cfg(target_os = "linux")]
                {
                    amd_limits = Some(gpu.limits);
                }
                #[cfg(windows)]
                if let Some(rx) = &sensors {
                    gpu.monitor = Some((rx.clone(), rows.len()));
                    let initial = if gpu.limits.max_temp.is_some() {
                        amd::ThermalState::Starting
                    } else {
                        amd::ThermalState::Off
                    };
                    let (tx, status) = watch::channel((gpu.limits.load, initial));
                    thermal = Some(status);
                    gpu.status = Some(tx);
                }
                Device::Amd(gpu)
            }
            #[cfg(all(feature = "nvidia-cuda", target_arch = "x86_64"))]
            other => other,
        };
        let worker = name_for(&arguments.name, index, multiple);
        let headers = worker_headers(&worker, &arguments.wallet)?;
        let (progress, stats) = Progress::new(multiple.then_some(index), history.clone());
        let completed = Arc::new(AtomicU64::new(0));
        rows.push(Row {
            index,
            model: device.name().to_owned(),
            worker,
            stats,
            completed: completed.clone(),
            hashrate: HashrateWindow::new(Instant::now(), 0),
            rate: 0.0,
            load: arguments.limits.load,
            #[cfg(all(windows, feature = "amd-opencl"))]
            thermal,
            #[cfg(all(target_os = "linux", feature = "amd-opencl"))]
            amd_limits,
        });
        workers.spawn(supervise(device, uri.clone(), headers, progress, completed));
    }
    drop(history);
    start_console(
        rows,
        vendor,
        #[cfg(all(windows, feature = "amd-opencl"))]
        sensors,
        messages,
    )?;
    while workers.join_next().await.is_some() {}
    Ok(())
}

#[cfg(all(windows, feature = "amd-opencl"))]
fn unique_slot(inventory: &[Device], index: usize) -> Option<PciAddress> {
    inventory[index].amd_pci()?.unique(inventory.iter().filter_map(Device::amd_pci))
}

fn name_for(base: &str, index: usize, multiple: bool) -> String {
    if multiple {
        format!("{base}-gpu{index}")
    } else {
        base.to_owned()
    }
}

async fn supervise(
    device: Device,
    uri: Uri,
    headers: HeaderMap,
    mut progress: Progress,
    completed: Arc<AtomicU64>,
) {
    let mut failures = 0;
    loop {
        progress.state(State::Initializing);
        let device = device.clone();
        let completed = completed.clone();
        let result: Result<()> = async {
            let backend = tokio::task::spawn_blocking(move || device.backend(completed))
                .await
                .context("GPU initialization thread failed")??;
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

fn start_console(
    mut rows: Vec<Row>,
    vendor: &'static str,
    #[cfg(all(windows, feature = "amd-opencl"))] sensors: Option<watch::Receiver<Vec<Sensors>>>,
    messages: mpsc::Receiver<String>,
) -> Result<()> {
    let multiple = rows.len() > 1;
    #[cfg(all(windows, feature = "amd-opencl"))]
    let started = Instant::now();
    start_display(messages, move |now| {
        for row in &mut rows {
            row.rate = row.hashrate.sample(now, row.completed.load(Ordering::Relaxed));
        }
        let total = rows.iter().map(|row| row.rate).sum();
        let mut panel = vec![format!("{vendor} GPU | Total (10s) {:>12}", rate_label(total))];
        let mut active = Vec::new();
        #[cfg(all(windows, feature = "amd-opencl"))]
        let readings = sensors.as_ref().map(watch::Receiver::borrow);
        #[cfg(all(windows, feature = "amd-opencl"))]
        let mut readings = readings.iter().flat_map(|readings| readings.iter());
        for row in &rows {
            let stats = row.stats.borrow();
            active.push(stats.job.as_ref().map_or_else(String::new, |job| {
                let prefix = if multiple {
                    format!("GPU {} | ", row.index)
                } else {
                    String::new()
                };
                format!("{prefix}{}{}", job.headline(), job.confirmed())
            }));
            let status = render_status(row, &stats, now);
            #[cfg(all(windows, feature = "amd-opencl"))]
            if let Some(thermal) = &row.thermal {
                push_amd_card(
                    &mut panel, row.index, status, *thermal.borrow(),
                    readings.next().copied().unwrap_or_default(), now, started,
                );
                continue;
            }
            #[cfg(all(target_os = "linux", feature = "amd-opencl"))]
            if let Some(limits) = row.amd_limits {
                panel.push(format!("{status} | Duty={}%", limits.load));
                if limits.max_temp.is_some() {
                    panel.push(format!("  GPU {} | {}", row.index, amd::NO_TEMPERATURE));
                }
                continue;
            }
            panel.push(format!("{status} | Duty={}%", row.load));
        }
        (active, panel)
    }).context("could not start the console thread")
}

fn render_status(row: &Row, stats: &Statistics, now: Instant) -> String {
    let state = stats.state.label(now);
    let shares = format!("+{}/-{}", stats.accepted, stats.rejected);
    format!(
        "GPU {} {} | {} | {state:<16} | {:>12} | {shares:>19}",
        row.index,
        row.model,
        row.worker,
        rate_label(row.rate),
    )
}

#[cfg(all(windows, feature = "amd-opencl"))]
fn push_amd_card(
    panel: &mut Vec<String>,
    index: usize,
    status: String,
    (duty, state): (u8, amd::ThermalState),
    sensors: Sensors,
    now: Instant,
    started: Instant,
) {
    use amd::ThermalState;
    // ADL keeps polling while the worker is idle. The last dispatch status
    // alone cannot tell us when the sensor drops out or returns.
    let initializing = state == ThermalState::Starting
        && sensors.sampled_at.is_none()
        && now.duration_since(started) < Duration::from_secs(1);
    let missing = state != ThermalState::Off
        && !initializing
        && sensors.fresh_temperature(now.into_std()).is_none();
    let mut line = format!("{status} | Duty={duty}%");
    let show_state = match state {
        ThermalState::Missing => false,
        ThermalState::Starting => initializing,
        _ => !missing,
    };
    if show_state {
        line.push(' ');
        line.push_str(state.label());
    }
    panel.push(line);
    panel.push(render_amd_sensors(sensors));
    if missing {
        panel.push(format!("  GPU {index} | {}", amd::NO_TEMPERATURE));
    }
}

#[cfg(all(windows, feature = "amd-opencl"))]
pub(crate) fn render_amd_sensors(sensors: Sensors) -> String {
    let temperature = value(sensors.temperature.map(|v| format!("{v:.1}")), "°C");
    format!(
        "  T={temperature:>7} | Hot={:>7} | Load={:>4} | Core={:>8} | Mem={:>8} | VRAM={:>8} | ASIC={:>8} | Fan={:>8} | MemT={:>7} | Throttle={}",
        value(sensors.hotspot.map(|v| format!("{v:.0}")), "°C"),
        value(sensors.load, "%"),
        value(sensors.core.map(|v| format!("{v:.0}")), "MHz"),
        value(sensors.memory.map(|v| format!("{v:.0}")), "MHz"),
        value(sensors.vram, "MB"),
        value(sensors.power.map(|v| format!("{v:.1}")), "W"),
        value(sensors.fan, "RPM"),
        value(sensors.memory_temperature.map(|v| format!("{v:.0}")), "°C"),
        value(sensors.throttling, "")
    )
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
        tests::{TEST_WALLET, accept_worker_with, job_frame, receive_worker},
    };

    #[cfg(all(windows, feature = "amd-opencl"))]
    #[test]
    fn temperature_warning_is_below_only_the_affected_card_and_clears_while_idle() {
        use amd::{NO_TEMPERATURE, ThermalState};
        let now = Instant::now();
        let started = now - Duration::from_secs(4);
        let fresh = Sensors {
            sampled_at: Some(now.into_std()),
            hotspot: Some(70.0),
            ..Sensors::default()
        };
        let stale = Sensors {
            sampled_at: Some((now - Duration::from_secs(3)).into_std()),
            ..fresh
        };
        let mut panel = Vec::new();
        for (index, state, sample) in [
            (4, ThermalState::Normal, stale),
            (2, ThermalState::Missing, fresh),
            (5, ThermalState::Off, Sensors::default()),
        ] {
            push_amd_card(&mut panel, index, format!("GPU {index}"), (63, state), sample, now, started);
        }
        assert_eq!(panel.len(), 7);
        assert_eq!(panel[1], render_amd_sensors(stale));
        assert_eq!(panel[2], format!("  GPU 4 | {NO_TEMPERATURE}"));
        assert!(panel[3].starts_with("GPU 2"));
        assert!(panel[5].contains("temperature control off"));
        assert_eq!(panel.join("\n").matches(NO_TEMPERATURE).count(), 1);
    }

    #[cfg(all(windows, feature = "amd-opencl"))]
    #[test]
    fn missing_temperature_appears_once_in_the_panel_after_the_first_poll_grace() {
        use amd::{NO_TEMPERATURE, ThermalState};
        let started = Instant::now();
        for (seconds, state, expected) in [
            (0, ThermalState::Starting, 0),
            (1, ThermalState::Starting, 1),
            (2, ThermalState::Missing, 1),
        ] {
            let mut panel = Vec::new();
            push_amd_card(
                &mut panel, 0, "GPU 0".into(), (100, state), Sensors::default(),
                started + Duration::from_secs(seconds), started,
            );
            assert_eq!(panel.join("\n").matches(NO_TEMPERATURE).count(), expected);
        }
    }

    #[test]
    fn gpu_keeps_each_jobs_nonces_and_confirmations_separate() {
        let (history, mut messages) = mpsc::channel(8);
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
    async fn device_sessions_keep_working_independently_through_a_protocol_error() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let uri: Uri = format!("ws://{}/v1/work", listener.local_addr().unwrap())
            .parse()
            .unwrap();
        let mut sessions = JoinSet::new();
        for index in 0..2 {
            let uri = uri.clone();
            let headers = worker_headers(&name_for("rig", index, true), TEST_WALLET).unwrap();
            sessions.spawn(async move {
                let (history, _messages) = mpsc::channel(8);
                let (mut progress, _) = Progress::new(Some(index), history);
                let backend = Backend::Cpu {
                    threads: NonZeroUsize::MIN, completed: Arc::default(), control: Arc::default(),
                };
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
                    assert_eq!(request.headers()[PAYOUT_ADDRESS_HEADER], TEST_WALLET);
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
            gpu0.send(Message::Text("{".into())).await.unwrap();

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
