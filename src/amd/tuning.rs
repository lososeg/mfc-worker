use std::time::Duration;

use anyhow::{Result, ensure};

pub(crate) const MIN_BATCH: usize = 1 << 17;
pub(crate) const DEFAULT_BATCH: usize = 1 << 23;
pub(crate) const MAX_BATCH: usize = 1 << 30;
pub(crate) const DEFAULT_LIMIT: Duration = Duration::from_millis(8);

const WARMUP: Duration = Duration::from_millis(250);
const RECHECK: Duration = Duration::from_secs(30);
const LEVELS: usize = (MAX_BATCH.ilog2() - MIN_BATCH.ilog2() + 1) as usize;
const WINDOWS: usize = 3;
const WINDOW_SIZE: usize = 20;
// Keep experiments with a large user-specified latency limit short.
const WINDOW_TIME: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Decision {
    pub size: usize,
    pub rate: f64,
    pub p95: Duration,
    pub reason: &'static str,
}

#[derive(Clone, Copy, Debug, Default)]
struct Score {
    rate: f64,
    p95: Duration,
}

#[derive(Clone, Copy, PartialEq)]
enum Phase {
    Fixed,
    Initial,
    Running,
    Neighbors { center: usize },
}

// Each GPU owns its tuner. All clocks below count only completed full batches.
pub(crate) struct Tuner {
    size: usize,
    ceiling: usize,
    limit: Duration,
    phase: Phase,
    warmup: Duration,
    since_check: Duration,
    slow_windows: u8,
    warned: bool,
    scores: [Option<Score>; LEVELS],
    samples: Vec<Duration>,
    window_start: usize,
    window_time: Duration,
    rates: Vec<f64>,
}

impl Tuner {
    pub(crate) fn new(fixed: Option<usize>, limit: Duration, max: usize) -> Self {
        Self {
            size: fixed.unwrap_or(MIN_BATCH),
            ceiling: 1 << max.clamp(MIN_BATCH, MAX_BATCH).ilog2(),
            limit,
            phase: if fixed.is_some() {
                Phase::Fixed
            } else {
                Phase::Initial
            },
            warmup: WARMUP,
            since_check: Duration::ZERO,
            slow_windows: 0,
            warned: false,
            scores: [None; LEVELS],
            samples: Vec::with_capacity(WINDOW_SIZE * WINDOWS),
            window_start: 0,
            window_time: Duration::ZERO,
            rates: Vec::with_capacity(WINDOWS),
        }
    }

    pub(crate) fn size(&self) -> usize {
        self.size
    }

    /// A temporary neighbor probe is not a new operating point.
    pub(crate) fn selected(&self) -> usize {
        match self.phase {
            Phase::Neighbors { center } => center,
            _ => self.size,
        }
    }

    pub(crate) fn ceiling(&self) -> usize {
        self.ceiling
    }

    pub(crate) fn ready(&self) -> bool {
        self.phase != Phase::Initial
    }

    pub(crate) fn measurement(&self, size: usize) -> Option<(f64, Duration)> {
        if !(MIN_BATCH..=MAX_BATCH).contains(&size) || !size.is_power_of_two() {
            return None;
        }
        self.scores[Self::index(size)].map(|score| (score.rate, score.p95))
    }

    fn index(size: usize) -> usize {
        (size.ilog2() - MIN_BATCH.ilog2()) as usize
    }

    fn reset_samples(&mut self) {
        self.samples.clear();
        self.rates.clear();
        self.window_start = 0;
        self.window_time = Duration::ZERO;
    }

    fn select(&mut self, size: usize, reason: &'static str) -> Decision {
        self.size = size;
        self.phase = Phase::Running;
        self.reset_samples();
        self.since_check = Duration::ZERO;
        self.slow_windows = 0;
        let score = self.scores[Self::index(size)].unwrap_or_default();
        self.warned = size == MIN_BATCH && score.p95 > self.limit;
        Decision {
            size,
            rate: score.rate,
            p95: score.p95,
            reason,
        }
    }

    pub(crate) fn failed(&mut self) -> Result<Decision> {
        ensure!(
            self.phase != Phase::Fixed,
            "fixed AMD batch {} failed",
            self.size
        );
        ensure!(
            self.size > MIN_BATCH,
            "minimum AMD batch {MIN_BATCH} failed"
        );
        // Don't retry a failed allocation on every periodic probe.
        self.ceiling = self.size / 2;
        Ok(self.select(self.ceiling, "batch failed, reduced maximum"))
    }

    pub(crate) fn observe(&mut self, elapsed: Duration) -> Option<Decision> {
        if self.phase == Phase::Fixed {
            return None;
        }
        if !self.warmup.is_zero() {
            self.warmup = self.warmup.saturating_sub(elapsed);
            return None;
        }
        if self.phase == Phase::Running {
            self.since_check = self.since_check.saturating_add(elapsed);
        }
        self.samples.push(elapsed);
        self.window_time = self.window_time.saturating_add(elapsed);
        let count = self.samples.len() - self.window_start;
        if count < WINDOW_SIZE && self.window_time < WINDOW_TIME {
            return None;
        }

        if self.phase == Phase::Running {
            // Nearest-rank p95 exceeds the limit iff more than 5% of samples do.
            let slow = self.samples[self.window_start..]
                .iter()
                .filter(|&&t| t > self.limit)
                .count();
            if slow > count / 20 {
                self.slow_windows = (self.slow_windows + 1).min(2);
                if self.slow_windows == 2 && self.size > MIN_BATCH {
                    return Some(self.select(self.size / 2, "two windows above latency limit"));
                }
            } else {
                self.slow_windows = 0;
            }
        }

        let seconds = self.window_time.max(Duration::from_nanos(1)).as_secs_f64();
        self.rates.push(self.size as f64 * count as f64 / seconds);
        self.window_start = self.samples.len();
        self.window_time = Duration::ZERO;
        if self.rates.len() < WINDOWS {
            return None;
        }

        self.rates.sort_unstable_by(f64::total_cmp);
        let stable = self.rates[0] >= 0.95 * self.rates[WINDOWS - 1];
        self.samples.sort_unstable();
        let n = self.samples.len();
        let score = Score {
            rate: self.rates[WINDOWS / 2],
            p95: self.samples[n - 1 - n / 20],
        };
        self.scores[Self::index(self.size)] = Some(score);
        self.reset_samples();
        self.evaluate(score, stable)
    }

    fn evaluate(&mut self, score: Score, stable: bool) -> Option<Decision> {
        match self.phase {
            Phase::Fixed => unreachable!(),
            Phase::Initial => {
                if score.p95 <= self.limit && self.size < self.ceiling() {
                    self.size *= 2;
                    return None;
                }
                match self.best(MIN_BATCH, self.size) {
                    Some(size) => Some(self.select(size, "initial tuning complete")),
                    None => {
                        Some(self.select(MIN_BATCH, "warning: minimum batch exceeds latency limit"))
                    }
                }
            }
            Phase::Running => {
                if score.p95 > self.limit {
                    if self.size == MIN_BATCH && self.slow_windows == 2 && !self.warned {
                        return Some(
                            self.select(MIN_BATCH, "warning: minimum batch exceeds latency limit"),
                        );
                    }
                    return None;
                }
                self.warned = false;
                if stable
                    && self.slow_windows == 0
                    && self.since_check >= RECHECK
                    && self.ceiling() > MIN_BATCH
                {
                    self.phase = Phase::Neighbors { center: self.size };
                    self.size = if self.size > MIN_BATCH {
                        self.size / 2
                    } else {
                        self.size * 2
                    };
                }
                None
            }
            Phase::Neighbors { center } => {
                if self.size < center && center < self.ceiling() && score.p95 <= self.limit {
                    self.size = center * 2;
                    return None;
                }
                // Only the center and neighbors measured in this pass participate.
                let size = self
                    .best((center / 2).max(MIN_BATCH), self.size.max(center))
                    .unwrap_or(center);
                Some(self.select(size, "neighbor comparison"))
            }
        }
    }

    fn best(&self, low: usize, high: usize) -> Option<usize> {
        let mut candidates = (Self::index(low)..=Self::index(high)).filter_map(|i| {
            self.scores[i]
                .filter(|s| s.p95 <= self.limit)
                .map(|s| (MIN_BATCH << i, s.rate))
        });
        let best = candidates.clone().map(|(_, rate)| rate).reduce(f64::max)?;
        // Allow for rounding when two independently calculated rates meet the exact 98% boundary.
        let threshold = best * 0.98;
        candidates
            .find(|&(_, rate)| threshold - rate <= 4.0 * f64::EPSILON * best)
            .map(|(size, _)| size)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn warmed(max: usize) -> Tuner {
        let mut tuner = Tuner::new(None, DEFAULT_LIMIT, max);
        assert!(!tuner.ready());
        assert!(tuner.observe(WARMUP).is_none());
        assert_eq!(tuner.size(), MIN_BATCH);
        assert!(tuner.measurement(MIN_BATCH).is_none());
        tuner
    }

    fn window(tuner: &mut Tuner, elapsed: Duration) -> Option<Decision> {
        (0..WINDOW_SIZE).find_map(|_| tuner.observe(elapsed))
    }

    fn trial(tuner: &mut Tuner, elapsed: Duration) -> Option<Decision> {
        (0..WINDOWS).find_map(|_| window(tuner, elapsed))
    }

    // Four slow batches and sixteen faster batches per window.
    fn distribution(tuner: &mut Tuner, mean: Duration, p95: Duration) -> Option<Decision> {
        let fast = (mean * 5 - p95) / 4;
        (0..WINDOWS * WINDOW_SIZE).find_map(|i| tuner.observe(if i % 5 == 0 { p95 } else { fast }))
    }

    #[test]
    fn two_devices_stay_fixed_by_default_and_tune_independently_with_auto() {
        for (suffix, auto) in [("", false), (" -gpu-batch auto", true)] {
            let line = format!("-name rig -wallet account -device all{suffix}");
            let Some(crate::args::AmdCommand::Mine(args, fixed, _)) =
                crate::args::parse_amd(line.split_whitespace().map(str::to_owned).collect())
                    .unwrap()
            else {
                panic!("expected mining command")
            };
            let mut devices = args.devices.resolve(2).unwrap().into_iter().map(|_| {
                let mut tuner = Tuner::new(fixed, DEFAULT_LIMIT, MAX_BATCH);
                tuner.observe(WARMUP);
                tuner
            });
            let (mut fast, mut slow) = (devices.next().unwrap(), devices.next().unwrap());
            if auto {
                simulate_pair(fast, slow);
            } else {
                for (tuner, ms) in [(&mut fast, 7), (&mut slow, 12)] {
                    assert!(tuner.ready());
                    assert!(trial(tuner, Duration::from_millis(ms)).is_none());
                    assert_eq!(tuner.size(), 8_388_608);
                }
            }
        }
    }

    fn simulate_pair(mut fast: Tuner, mut slow: Tuner) {
        for (mean, tail) in [
            (329, 440),
            (450, 550),
            (650, 770),
            (1100, 1300),
            (1881, 2100),
            (3438, 3670),
        ] {
            for tuner in [&mut fast, &mut slow] {
                assert!(
                    distribution(
                        tuner,
                        Duration::from_micros(mean),
                        Duration::from_micros(tail)
                    )
                    .is_none()
                );
            }
        }
        let mean = Duration::from_micros(6642);
        assert!(distribution(&mut fast, mean, Duration::from_micros(6900)).is_none());
        let a = distribution(&mut slow, mean, Duration::from_millis(12)).unwrap();
        assert_eq!((a.size, a.p95), (1 << 22, Duration::from_micros(3670)));
        assert!(slow.ready() && !fast.ready());
        assert_eq!(
            slow.measurement(1 << 23).unwrap().1,
            Duration::from_millis(12)
        );
        assert!(slow.measurement(1 << 24).is_none());
        let b = trial(&mut fast, Duration::from_millis(12)).unwrap();
        assert_eq!((b.size, b.p95), (1 << 23, Duration::from_micros(6900)));
        assert!((b.rate - 1_263_000_000.0).abs() < 1_000_000.0);
        assert!(fast.ready());
        assert_eq!(slow.size(), 1 << 22);
    }

    #[test]
    fn both_limits_are_inclusive_and_the_smallest_qualifying_size_wins() {
        let second = Duration::from_micros(7840);
        let tick = Duration::from_nanos(1);
        for (p95, larger_time, selected) in [
            (DEFAULT_LIMIT, second, MIN_BATCH),
            (DEFAULT_LIMIT, second - tick, MIN_BATCH * 2),
            (DEFAULT_LIMIT, DEFAULT_LIMIT, MIN_BATCH),
        ] {
            let mut tuner = warmed(MIN_BATCH * 2);
            assert!(distribution(&mut tuner, Duration::from_millis(4), p95).is_none());
            assert_eq!(trial(&mut tuner, larger_time).unwrap().size, selected);
        }
        let mut tuner = warmed(MIN_BATCH * 2);
        trial(&mut tuner, Duration::from_millis(6));
        let decision = trial(&mut tuner, DEFAULT_LIMIT + tick).unwrap();
        assert_eq!(decision.size, MIN_BATCH);
    }

    #[test]
    fn uses_median_rate_and_nearest_rank_p95_across_all_windows() {
        let mut tuner = warmed(MIN_BATCH);
        window(&mut tuner, Duration::from_millis(1));
        window(&mut tuner, Duration::from_millis(2));
        for _ in 0..17 {
            tuner.observe(Duration::from_millis(3));
        }
        let d = (0..3)
            .find_map(|_| tuner.observe(Duration::from_millis(11)))
            .unwrap();
        assert_eq!(d.p95, Duration::from_millis(3));
        assert_eq!(d.rate, MIN_BATCH as f64 / 0.002);
    }

    #[test]
    fn ignores_an_isolated_slow_window_then_downshifts_after_two_in_a_row() {
        let mut tuner = warmed(MIN_BATCH * 2);
        let normal = Duration::from_millis(4);
        let slow = Duration::from_millis(9);
        trial(&mut tuner, normal);
        assert_eq!(trial(&mut tuner, normal).unwrap().size, MIN_BATCH * 2);
        assert!(window(&mut tuner, slow).is_none());
        assert!(window(&mut tuner, normal).is_none());
        assert!(window(&mut tuner, slow).is_none());
        let d = window(&mut tuner, slow).unwrap();
        assert_eq!(d.size, MIN_BATCH);
        assert_eq!(d.p95, normal);
        assert_eq!(tuner.ceiling(), MIN_BATCH * 2);
    }

    #[test]
    fn minimum_latency_warning_is_not_repeated_until_recovery() {
        let mut tuner = warmed(MAX_BATCH);
        let slow = DEFAULT_LIMIT + Duration::from_micros(1);
        let d = trial(&mut tuner, slow).unwrap();
        assert_eq!(d.size, MIN_BATCH);
        assert!(d.reason.contains("warning"));
        assert!(trial(&mut tuner, slow).is_none());
        assert!(trial(&mut tuner, DEFAULT_LIMIT).is_none());
        assert!(trial(&mut tuner, slow).unwrap().reason.contains("warning"));
    }

    #[test]
    fn allocation_failure_disables_larger_sizes_on_this_device_only() {
        let mut first = warmed(MAX_BATCH);
        let second = warmed(MAX_BATCH);
        assert!(first.failed().is_err());
        trial(&mut first, Duration::from_millis(2));
        trial(&mut first, Duration::from_millis(3));
        assert_eq!(first.size(), MIN_BATCH * 4);
        first.observe(Duration::from_millis(1));
        assert_eq!(first.failed().unwrap().size, MIN_BATCH * 2);
        assert!(first.ready());
        assert_eq!(first.ceiling(), MIN_BATCH * 2);
        assert_eq!(second.ceiling(), MAX_BATCH);
        assert_eq!(first.failed().unwrap().size, MIN_BATCH);
        assert!(first.failed().is_err());
    }

    #[test]
    fn fixed_size_does_not_adapt_or_silently_fall_back() {
        let mut tuner = Tuner::new(Some(8_388_608), DEFAULT_LIMIT, MAX_BATCH);
        assert!(tuner.ready());
        for _ in 0..500 {
            assert!(tuner.observe(Duration::from_secs(1)).is_none());
        }
        assert!(tuner.failed().is_err());
        assert_eq!(tuner.size(), 8_388_608);
    }

    #[test]
    fn retests_both_neighbors_only_after_stable_work_and_resets_the_timer() {
        let mut tuner = warmed(MIN_BATCH * 4);
        let normal = Duration::from_millis(5);
        trial(&mut tuner, Duration::from_millis(4));
        trial(&mut tuner, normal);
        trial(&mut tuner, Duration::from_millis(10));
        // 99 trials at 300 ms, then an unstable trial that crosses 30 s.
        for _ in 0..99 {
            assert!(trial(&mut tuner, normal).is_none());
            assert_eq!(tuner.size(), MIN_BATCH * 2);
        }
        for ms in [4, 5, 6] {
            window(&mut tuner, Duration::from_millis(ms));
        }
        assert_eq!(tuner.size(), MIN_BATCH * 2);
        trial(&mut tuner, normal);
        assert!(tuner.ready());
        assert_eq!(tuner.size(), MIN_BATCH);
        assert_eq!(tuner.selected(), MIN_BATCH * 2);
        trial(&mut tuner, Duration::from_millis(4));
        assert_eq!(tuner.size(), MIN_BATCH * 4);
        assert_eq!(tuner.selected(), MIN_BATCH * 2);
        assert_eq!(
            trial(&mut tuner, Duration::from_millis(7)).unwrap().size,
            MIN_BATCH * 4
        );
        assert!(trial(&mut tuner, Duration::from_millis(7)).is_none());
        assert_eq!(tuner.size(), MIN_BATCH * 4);
    }

    #[test]
    fn long_cycles_do_not_require_sixty_samples_and_non_power_of_two_max_is_rounded_down() {
        let mut tuner = Tuner::new(None, Duration::from_secs(1), MIN_BATCH * 2 - 1);
        assert_eq!(tuner.ceiling(), MIN_BATCH);
        tuner.observe(WARMUP);
        let d = (0..WINDOWS)
            .find_map(|_| tuner.observe(Duration::from_secs(1)))
            .unwrap();
        assert_eq!(d.p95, Duration::from_secs(1));
        assert!(!d.reason.contains("warning"));
        assert!(tuner.measurement(0).is_none());
        assert!(tuner.measurement(MIN_BATCH + 1).is_none());
    }
}
