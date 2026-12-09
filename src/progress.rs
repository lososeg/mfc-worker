use mfc_pool_protocol::{Rejection, ShareOutcome};
use tokio::{
    sync::{mpsc, watch},
    time::Instant,
};

use crate::mining::Measurements;

pub(crate) enum State {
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

impl State {
    pub(crate) fn label(&self, now: Instant) -> String {
        match self {
            Self::Initializing => "initializing".into(),
            Self::Connecting => "connecting".into(),
            Self::Waiting => "awaiting job".into(),
            Self::Mining(height) => format!("#{height}"),
            Self::Retrying {
                until, gpu_error, ..
            } => {
                let what = if *gpu_error {
                    "worker error"
                } else {
                    "offline"
                };
                let seconds = retry_seconds(*until, now);
                format!("{what} {seconds}s")
            }
        }
    }
}

fn retry_seconds(until: Instant, now: Instant) -> u64 {
    until.saturating_duration_since(now).as_secs_f64().ceil() as u64
}

pub(crate) struct Statistics {
    pub(crate) state: State,
    pub(crate) accepted: u64,
    pub(crate) rejected: u64,
    pub(crate) job: Option<JobProgress>,
    pub(crate) last_rate: Option<f64>,
}

pub(crate) struct Progress {
    stats: watch::Sender<Statistics>,
    history: mpsc::UnboundedSender<String>,
    job_prefix: String,
}

impl Progress {
    pub(crate) fn new(
        index: Option<usize>,
        history: mpsc::UnboundedSender<String>,
    ) -> (Self, watch::Receiver<Statistics>) {
        let (sender, receiver) = watch::channel(Statistics {
            state: State::Initializing,
            accepted: 0,
            rejected: 0,
            job: None,
            last_rate: None,
        });
        let job_prefix = index.map_or_else(String::new, |index| format!("GPU {index} | "));
        (
            Self {
                stats: sender,
                history,
                job_prefix,
            },
            receiver,
        )
    }

    pub(crate) fn state(&mut self, state: State) {
        if let State::Retrying {
            error,
            until,
            gpu_error,
        } = &state
        {
            let reason = if *gpu_error {
                "Ошибка воркера"
            } else {
                "Нет соединения с пулом"
            };
            let seconds = retry_seconds(*until, Instant::now());
            let error = error.replace(['\r', '\n'], " ");
            self.notice(format!(
                "{reason}. Следующая попытка через {seconds} с | {error}"
            ));
        }
        self.stats.send_modify(|stats| stats.state = state);
    }

    pub(crate) fn notice(&self, message: String) {
        let _ = self.history.send(format!("{}{message}", self.job_prefix));
    }

    fn save_job(&self, job: JobProgress) {
        let _ = self.history.send(format!(
            "{}{}{}",
            self.job_prefix,
            job.headline(),
            job.summary_details(),
        ));
    }
    pub(crate) fn start(&mut self, id: u64, height: u32, nonce_count: u128) {
        self.stats.send_modify(|stats| {
            if let Some(job) = stats.job.replace(JobProgress::new(id, height, nonce_count)) {
                self.save_job(job);
            }
            stats.state = State::Mining(height);
        });
    }

    pub(crate) fn found_share(&mut self) {
        self.stats.send_modify(|stats| {
            if let Some(job) = &mut stats.job {
                job.found_share();
            }
        });
    }

    pub(crate) fn record_result(&mut self, id: u64, outcome: ShareOutcome) {
        self.stats.send_modify(|stats| {
            match &outcome {
                ShareOutcome::Accepted { .. } => stats.accepted = stats.accepted.saturating_add(1),
                ShareOutcome::Rejected { .. } => stats.rejected = stats.rejected.saturating_add(1),
            }
            if let Some(job) = &mut stats.job {
                job.record_result(id, outcome);
            }
        });
    }

    pub(crate) fn record_measurements(&mut self, measurements: Measurements) {
        self.stats.send_modify(|stats| {
            stats.last_rate = Some(measurements.hashrate());
            if let Some(job) = &mut stats.job {
                job.record_measurements(measurements);
            }
            stats.state = State::Waiting;
        });
    }

    pub(crate) fn finish(&mut self) {
        self.stats.send_modify(|stats| {
            if let Some(job) = stats.job.take() {
                self.save_job(job);
            }
            stats.state = State::Waiting;
        });
    }
}

pub(crate) struct JobProgress {
    id: u64,
    block_height: u32,
    nonce_count: String,
    found: u64,
    accepted: u64,
    block_candidates: u64,
    rejected: u64,
    last_rejection: Option<Rejection>,
    measurements: Option<Measurements>,
}

impl JobProgress {
    pub(crate) fn new(id: u64, block_height: u32, nonce_count: u128) -> Self {
        Self {
            id,
            block_height,
            nonce_count: compact_count(nonce_count),
            found: 0,
            accepted: 0,
            block_candidates: 0,
            rejected: 0,
            last_rejection: None,
            measurements: None,
        }
    }

    pub(crate) fn found_share(&mut self) {
        self.found += 1;
    }

    pub(crate) fn record_result(&mut self, id: u64, outcome: ShareOutcome) {
        if self.id != id {
            return;
        }
        match outcome {
            ShareOutcome::Accepted {
                meets_network_target,
            } => {
                self.accepted += 1;
                if meets_network_target {
                    self.block_candidates += 1;
                }
            }
            ShareOutcome::Rejected { reason } => {
                self.rejected += 1;
                self.last_rejection = Some(reason);
            }
        }
    }

    pub(crate) fn record_measurements(&mut self, measurements: Measurements) {
        self.measurements = Some(measurements);
    }

    pub(crate) fn headline(&self) -> String {
        format!(
            "Блок #{} | Nonce: {} | Найдено шар: {}",
            self.block_height, self.nonce_count, self.found,
        )
    }

    pub(crate) fn confirmed(&self) -> String {
        format!(" | Принято: {}", self.accepted)
    }

    fn share_details(&self) -> String {
        let mut line = self.confirmed();
        if self.block_candidates > 0 {
            line.push_str(&format!(" | Кандидатов в блок: {}", self.block_candidates));
        }
        if let Some(reason) = &self.last_rejection {
            line.push_str(&format!(" | Отклонено: {} ({reason:?})", self.rejected));
        }
        line
    }

    pub(crate) fn summary_details(&self) -> String {
        let mut line = String::new();
        if let Some(measurements) = &self.measurements {
            let rate = measurements.hashrate();
            let (value, unit) = if rate >= 1e9 {
                (rate / 1e9, "GH/s")
            } else if rate >= 1e6 {
                (rate / 1e6, "MH/s")
            } else if rate >= 1e3 {
                (rate / 1e3, "kH/s")
            } else {
                (rate, "H/s")
            };
            let processed = compact_count(u128::from(measurements.hashes));
            line.push_str(&format!(
                " | Обработано nonce: {processed} | Хешрейт: {value:.2} {unit}"
            ));
        }
        line.push_str(&self.share_details());
        line
    }
}

fn compact_count(count: u128) -> String {
    if count < 1_000 {
        return count.to_string();
    }
    let mut divisor = 1_u128;
    let mut suffix = "";
    for next_suffix in ["K", "M", "B", "T", "P", "E"] {
        if count / divisor < 1_000 {
            break;
        }
        divisor *= 1_000;
        suffix = next_suffix;
    }
    let value = format!("{:.2}", count as f64 / divisor as f64);
    format!(
        "{}{suffix}",
        value.trim_end_matches('0').trim_end_matches('.')
    )
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    #[test]
    fn assigned_nonce_counts_use_compact_decimal_units() {
        assert_eq!(compact_count(999), "999");
        assert_eq!(compact_count(4_000_000), "4M");
        assert_eq!(compact_count(1 << 22), "4.19M");
        assert_eq!(compact_count(1 << 32), "4.29B");
        assert_eq!(compact_count(u128::from(u64::MAX) + 1), "18.45E");
    }

    #[test]
    fn job_summary_keeps_nonce_measurements_and_pool_confirmations() {
        let (history, mut lines) = mpsc::unbounded_channel();
        let (mut progress, stats) = Progress::new(None, history);
        progress.start(1, 123, 4_000_000);
        progress.found_share();
        progress.record_result(
            1,
            ShareOutcome::Accepted {
                meets_network_target: true,
            },
        );
        progress.record_measurements(Measurements {
            hashes: 2_500_000,
            elapsed: Duration::from_secs(2),
        });
        progress.start(2, 124, 100);

        assert_eq!(
            lines.try_recv().unwrap(),
            "Блок #123 | Nonce: 4M | Найдено шар: 1 | Обработано nonce: 2.5M | Хешрейт: 1.25 MH/s | Принято: 1 | Кандидатов в блок: 1"
        );
        assert_eq!(stats.borrow().last_rate, Some(1_250_000.0));
        assert_eq!(
            stats.borrow().job.as_ref().unwrap().confirmed(),
            " | Принято: 0"
        );
    }
}
