use std::io::{self, Write};

use mfc_pool_protocol::{Rejection, ShareOutcome};

pub struct Progress<W: Write> {
    output: W,
    interactive: bool,
    job: Option<JobProgress>,
}

struct JobProgress {
    id: u64,
    parent: String,
    found: u64,
    accepted: u64,
    block_candidates: u64,
    rejected: u64,
    last_rejection: Option<Rejection>,
}

impl<W: Write> Progress<W> {
    pub fn new(output: W, interactive: bool) -> Self {
        Self {
            output,
            interactive,
            job: None,
        }
    }

    pub fn start(&mut self, id: u64, parent_hash: &str) -> io::Result<()> {
        self.finish()?;
        let parent = parent_hash
            .get(..10)
            .filter(|prefix| {
                prefix
                    .strip_prefix("0x")
                    .is_some_and(|hash| hash.bytes().all(|byte| byte.is_ascii_hexdigit()))
            })
            .unwrap_or("?")
            .to_owned();

        let job = JobProgress {
            id,
            parent,
            found: 0,
            accepted: 0,
            block_candidates: 0,
            rejected: 0,
            last_rejection: None,
        };
        if self.interactive {
            job.write_line(&mut self.output)?;
            self.output.flush()?;
        }
        self.job = Some(job);
        Ok(())
    }

    pub fn found_share(&mut self) -> io::Result<()> {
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

    pub fn record_result(&mut self, job_id: u64, outcome: ShareOutcome) {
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

    pub fn finish(&mut self) -> io::Result<()> {
        let Some(job) = self.job.take() else {
            return Ok(());
        };
        if !self.interactive {
            job.write_line(&mut self.output)?;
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
            "Задание #{} | После блока {} | Найдено шар: {}",
            self.id, self.parent, self.found,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn interactive_jobs_rewrite_the_current_line() {
        let mut output = Vec::new();
        {
            let mut progress = Progress::new(&mut output, true);
            progress.start(1, "0x1234567890").unwrap();
            progress.found_share().unwrap();
            progress.record_result(1, ShareOutcome::Accepted { meets_network_target: false });
            progress.start(2, "0xabcdef0123").unwrap();
            progress.found_share().unwrap();
            progress.record_result(1, ShareOutcome::Rejected { reason: Rejection::StaleJob });
        }

        assert_eq!(
            String::from_utf8(output).unwrap(),
            concat!(
                "Задание #1 | После блока 0x12345678 | Найдено шар: 0",
                "\rЗадание #1 | После блока 0x12345678 | Найдено шар: 1 | Принято: 1\n",
                "Задание #2 | После блока 0xabcdef01 | Найдено шар: 0",
                "\rЗадание #2 | После блока 0xabcdef01 | Найдено шар: 1 | Принято: 0\n",
            ),
        );
    }

    #[test]
    fn redirected_output_has_one_summary_per_job() {
        let mut output = Vec::new();
        {
            let mut progress = Progress::new(&mut output, false);
            progress.start(1, "0x1234567890").unwrap();
            progress.found_share().unwrap();
            progress.found_share().unwrap();
            progress.record_result(1, ShareOutcome::Accepted { meets_network_target: true });
            progress.record_result(1, ShareOutcome::Rejected { reason: Rejection::Duplicate });
            progress.finish().unwrap();
        }

        assert_eq!(
            String::from_utf8(output).unwrap(),
            "Задание #1 | После блока 0x12345678 | Найдено шар: 2 | Принято: 1 | Кандидатов в блок: 1 | Отклонено: 1 (Duplicate)\n",
        );
    }
}
