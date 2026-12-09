use std::io::{self, Write};

use mfc_pool_protocol::{Rejection, ShareOutcome};

use crate::mining::Measurements;

pub(crate) trait SessionProgress {
    fn start(&mut self, id: u64, block_height: u32, nonce_count: u128) -> io::Result<()>;
    fn found_share(&mut self) -> io::Result<()>;
    fn record_result(&mut self, job_id: u64, outcome: ShareOutcome);
    fn record_measurements(&mut self, measurements: Measurements);
    fn finish(&mut self) -> io::Result<()>;
    fn idle(&mut self) -> io::Result<()>;
}

pub struct Progress<W: Write> {
    output: W,
    interactive: bool,
    job: Option<JobProgress>,
}

struct JobProgress {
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

impl<W: Write> Progress<W> {
    pub fn new(output: W, interactive: bool) -> Self {
        Self {
            output,
            interactive,
            job: None,
        }
    }
}

impl<W: Write> SessionProgress for Progress<W> {
    fn start(&mut self, id: u64, block_height: u32, nonce_count: u128) -> io::Result<()> {
        self.finish()?;

        let job = JobProgress {
            id,
            block_height,
            nonce_count: compact_count(nonce_count),
            found: 0,
            accepted: 0,
            block_candidates: 0,
            rejected: 0,
            last_rejection: None,
            measurements: None,
        };
        if self.interactive {
            job.write_line(&mut self.output)?;
            self.output.flush()?;
        }
        self.job = Some(job);
        Ok(())
    }

    fn found_share(&mut self) -> io::Result<()> {
        if let Some(job) = &mut self.job {
            job.found += 1;
            if self.interactive {
                // The prefix is constant and the count only grows within this line.
                write!(self.output, "\r")?;
                job.write_line(&mut self.output)?;
                self.output.flush()?;
            }
        }
        Ok(())
    }

    fn record_result(&mut self, job_id: u64, outcome: ShareOutcome) {
        let Some(job) = self.job.as_mut().filter(|job| job.id == job_id) else {
            return;
        };
        match outcome {
            ShareOutcome::Accepted { meets_network_target } => {
                job.accepted += 1;
                if meets_network_target {
                    job.block_candidates += 1;
                }
            }
            ShareOutcome::Rejected { reason } => {
                job.rejected += 1;
                job.last_rejection = Some(reason);
            }
        }
    }

    fn record_measurements(&mut self, measurements: Measurements) {
        if let Some(job) = &mut self.job {
            job.measurements = Some(measurements);
        }
    }

    fn finish(&mut self) -> io::Result<()> {
        let Some(job) = self.job.take() else {
            return Ok(());
        };
        if !self.interactive {
            job.write_line(&mut self.output)?;
        }
        if let Some(measurements) = job.measurements {
            let seconds = measurements.elapsed.as_secs_f64();
            let rate = if seconds > 0.0 {
                measurements.hashes as f64 / seconds
            } else {
                0.0
            };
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
            write!(self.output, " | Обработано nonce: {processed} | Хешрейт: {value:.2} {unit}")?;
        }
        write!(self.output, " | Принято: {}", job.accepted)?;
        if job.block_candidates > 0 {
            write!(self.output, " | Кандидатов в блок: {}", job.block_candidates)?;
        }
        if let Some(reason) = job.last_rejection {
            write!(self.output, " | Отклонено: {} ({reason:?})", job.rejected)?;
        }
        writeln!(self.output)?;
        self.output.flush()
    }

    fn idle(&mut self) -> io::Result<()> {
        self.finish()?;
        tracing::info!("Waiting for an active template");
        Ok(())
    }
}

impl<W: Write> Drop for Progress<W> {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

impl JobProgress {
    fn write_line(&self, output: &mut impl Write) -> io::Result<()> {
        write!(
            output,
            "Блок #{} | Nonce: {} | Найдено шар: {}",
            self.block_height, self.nonce_count, self.found,
        )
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
    format!("{}{suffix}", value.trim_end_matches('0').trim_end_matches('.'))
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
    fn interactive_jobs_rewrite_the_current_line() {
        let mut output = Vec::new();
        {
            let mut progress = Progress::new(&mut output, true);
            progress.start(1, 123, 4_000_000).unwrap();
            progress.found_share().unwrap();
            progress.record_result(1, ShareOutcome::Accepted { meets_network_target: false });
            progress.record_measurements(Measurements { hashes: 2_500_000, elapsed: Duration::from_secs(2) });
            progress.start(2, 124, 100).unwrap();
            progress.found_share().unwrap();
            progress.record_result(1, ShareOutcome::Rejected { reason: Rejection::StaleJob });
            progress.record_measurements(Measurements { hashes: 100, elapsed: Duration::from_secs(2) });
        }

        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "Блок #123 | Nonce: 4M | Найдено шар: 0",
                "\rБлок #123 | Nonce: 4M | Найдено шар: 1 | Обработано nonce: 2.5M | Хешрейт: 1.25 MH/s | Принято: 1\n",
                "Блок #124 | Nonce: 100 | Найдено шар: 0",
                "\rБлок #124 | Nonce: 100 | Найдено шар: 1 | Обработано nonce: 100 | Хешрейт: 50.00 H/s | Принято: 0\n",
            ),
        );
    }

    #[test]
    fn redirected_output_has_one_summary_per_job() {
        let mut output = Vec::new();
        {
            let mut progress = Progress::new(&mut output, false);
            progress.start(1, 123, 10_000).unwrap();
            progress.found_share().unwrap();
            progress.found_share().unwrap();
            progress.record_result(1, ShareOutcome::Accepted { meets_network_target: true });
            progress.record_result(1, ShareOutcome::Rejected { reason: Rejection::Duplicate });
            progress.record_measurements(Measurements { hashes: 2400, elapsed: Duration::from_secs(2) });
            progress.finish().unwrap();
        }

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Блок #123 | Nonce: 10K | Найдено шар: 2 | Обработано nonce: 2.4K | Хешрейт: 1.20 kH/s | Принято: 1 | Кандидатов в блок: 1 | Отклонено: 1 (Duplicate)\n",
        );
    }
}
