use std::time::Duration;

use anyhow::{Result, ensure};

pub(crate) const MIN_BATCH: usize = 1 << 17;
pub(crate) const DEFAULT_BATCH: usize = 1 << 23;
pub(crate) const MAX_BATCH: usize = 1 << 30;
pub(crate) const DEFAULT_LIMIT: Duration = Duration::from_millis(10);

const WARMUP: Duration = Duration::from_millis(250);
const RUN_WINDOW: Duration = Duration::from_secs(1);
const MAX_PROBE_INTERVAL: usize = 30;
const LEVELS: usize = (MAX_BATCH.ilog2() - MIN_BATCH.ilog2() + 1) as usize;
const WINDOWS: usize = 3;
const WINDOW_SIZE: usize = 20;
// Keep experiments with a large user-specified latency limit short.
const WINDOW_TIME: Duration = Duration::from_millis(250);

#[derive(Clone, Copy, Debug)]
pub(crate) struct Decision {
    pub size: usize,
    pub measured_size: usize,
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
    running_windows: usize,
    probe_interval: usize,
    slow_windows: usize,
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
            running_windows: 0,
            probe_interval: WINDOWS,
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
        // Back off only after an unchanged comparison. A new operating point
        // can move in either direction after the same number of full windows.
        self.probe_interval = match self.phase {
            Phase::Neighbors { center } if size == center => {
                (self.probe_interval * 2).min(MAX_PROBE_INTERVAL)
            }
            _ => WINDOWS,
        };
        self.size = size;
        self.phase = Phase::Running;
        self.reset_samples();
        self.running_windows = 0;
        self.slow_windows = 0;
        let score = self.scores[Self::index(size)].unwrap_or_default();
        self.warned = size == MIN_BATCH && score.p95 > self.limit;
        Decision {
            size,
            measured_size: size,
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
        self.samples.push(elapsed);
        self.window_time = self.window_time.saturating_add(elapsed);
        if self.phase == Phase::Running {
            return self.observe_running();
        }

        // Keep startup short. During rechecks give each neighbor roughly
        // one full second, so a fast size cannot win on a brief spike.
        let count = self.samples.len() - self.window_start;
        let complete = if self.phase == Phase::Initial {
            count >= WINDOW_SIZE || self.window_time >= WINDOW_TIME
        } else {
            self.window_time >= RUN_WINDOW / WINDOWS as u32
        };
        if !complete {
            return None;
        }

        let seconds = self.window_time.max(Duration::from_nanos(1)).as_secs_f64();
        self.rates.push(self.size as f64 * count as f64 / seconds);
        self.window_start = self.samples.len();
        self.window_time = Duration::ZERO;
        if self.rates.len() < WINDOWS {
            return None;
        }

        self.rates.sort_unstable_by(f64::total_cmp);
        let score = Score {
            rate: self.rates[WINDOWS / 2],
            p95: self.p95(),
        };
        self.scores[Self::index(self.size)] = Some(score);
        self.reset_samples();
        self.evaluate_probe(score)
    }

    fn p95(&mut self) -> Duration {
        let n = self.samples.len();
        *self.samples.select_nth_unstable(n - 1 - n / 20).1
    }

    fn observe_running(&mut self) -> Option<Decision> {
        if self.window_time < RUN_WINDOW {
            return None;
        }
        let rate = self.size as f64 * self.samples.len() as f64 / self.window_time.as_secs_f64();
        let p95 = self.p95();
        self.samples.clear();
        self.window_time = Duration::ZERO;
        self.running_windows = (self.running_windows + 1).min(MAX_PROBE_INTERVAL);

        if p95 > self.limit {
            self.rates.clear();
            self.slow_windows = (self.slow_windows + 1).min(WINDOWS);
            if self.slow_windows < WINDOWS {
                return None;
            }
            if self.size > MIN_BATCH {
                // Report the window that triggered the change. The previous
                // measurement of the smaller size may be minutes old.
                let measured_size = self.size;
                return Some(Decision {
                    measured_size,
                    rate,
                    p95,
                    ..self.select(measured_size / 2, "three windows above latency limit")
                });
            }
            if !self.warned {
                self.scores[Self::index(MIN_BATCH)] = Some(Score { rate, p95 });
                return Some(
                    self.select(MIN_BATCH, "warning: minimum batch exceeds latency limit"),
                );
            }
            return None;
        }

        self.warned = false;
        self.slow_windows = 0;
        // Keep a sliding sequence of consecutive compliant windows. A brief
        // slowdown must not cause a reduction or count toward a promotion.
        if self.rates.len() == WINDOWS {
            self.rates.remove(0);
        }
        self.rates.push(rate);
        if self.rates.len() < WINDOWS
            || self.running_windows < self.probe_interval
            || self.ceiling == MIN_BATCH
        {
            return None;
        }
        let mut rates = [0.0; WINDOWS];
        rates.copy_from_slice(&self.rates);
        rates.sort_unstable_by(f64::total_cmp);
        if rates[0] < 0.95 * rates[WINDOWS - 1] {
            return None;
        }
        self.scores[Self::index(self.size)] = Some(Score {
            rate: rates[WINDOWS / 2],
            p95,
        });
        self.reset_samples();
        self.phase = Phase::Neighbors { center: self.size };
        self.size = if self.size > MIN_BATCH {
            self.size / 2
        } else {
            self.size * 2
        };
        None
    }

    fn evaluate_probe(&mut self, score: Score) -> Option<Decision> {
        match self.phase {
            Phase::Fixed | Phase::Running => unreachable!(),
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

    const SLOW_MS: u64 = DEFAULT_LIMIT.as_millis() as u64 + 1;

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
        if matches!(tuner.phase, Phase::Neighbors { .. }) {
            let cycles = (RUN_WINDOW / WINDOWS as u32)
                .as_nanos()
                .div_ceil(elapsed.as_nanos());
            (0..WINDOWS as u128 * cycles).find_map(|_| tuner.observe(elapsed))
        } else {
            (0..WINDOWS).find_map(|_| window(tuner, elapsed))
        }
    }

    fn running_second(tuner: &mut Tuner, ms: u64) -> Option<Decision> {
        let cycle = Duration::from_millis(ms);
        for _ in 1..1000_u64.div_ceil(ms) {
            assert!(tuner.observe(cycle).is_none());
            assert!(tuner.phase == Phase::Running);
        }
        tuner.observe(cycle)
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
    fn nine_ms_candidate_is_eligible_by_default_but_not_with_eight_ms_override() {
        for (limit, expected) in [
            (DEFAULT_LIMIT, MIN_BATCH * 2),
            (Duration::from_millis(8), MIN_BATCH),
        ] {
            let mut tuner = Tuner::new(None, limit, MIN_BATCH * 2);
            tuner.observe(WARMUP);
            trial(&mut tuner, Duration::from_millis(5));
            let decision = trial(&mut tuner, Duration::from_millis(9)).unwrap();
            assert_eq!(decision.size, expected);
        }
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
    fn ignores_bursts_and_requires_three_consecutive_slow_seconds_per_step() {
        let mut tuner = warmed(MIN_BATCH * 2);
        let normal = Duration::from_millis(4);
        trial(&mut tuner, normal);
        assert_eq!(trial(&mut tuner, normal).unwrap().size, MIN_BATCH * 2);
        for ms in [SLOW_MS, SLOW_MS, 10, SLOW_MS, 9, SLOW_MS, SLOW_MS] {
            assert!(running_second(&mut tuner, ms).is_none());
            assert_eq!(tuner.selected(), MIN_BATCH * 2);
        }
        let d = running_second(&mut tuner, SLOW_MS).unwrap();
        assert_eq!(d.size, MIN_BATCH);
        assert_eq!(d.measured_size, MIN_BATCH * 2);
        assert_eq!(d.p95, Duration::from_millis(SLOW_MS));
        assert_eq!(tuner.ceiling(), MIN_BATCH * 2);
    }

    #[test]
    fn minimum_latency_warning_is_not_repeated_until_recovery() {
        let mut tuner = warmed(MAX_BATCH);
        let slow = DEFAULT_LIMIT + Duration::from_micros(1);
        let d = trial(&mut tuner, slow).unwrap();
        assert_eq!(d.size, MIN_BATCH);
        assert!(d.reason.contains("warning"));
        for ms in [SLOW_MS, SLOW_MS, SLOW_MS, SLOW_MS, 10, SLOW_MS, SLOW_MS] {
            assert!(running_second(&mut tuner, ms).is_none());
        }
        assert!(
            running_second(&mut tuner, SLOW_MS)
                .unwrap()
                .reason
                .contains("warning")
        );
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
    fn retests_both_neighbors_only_after_three_stable_seconds() {
        let mut tuner = warmed(MIN_BATCH * 4);
        let normal = Duration::from_millis(5);
        trial(&mut tuner, Duration::from_millis(4));
        trial(&mut tuner, normal);
        trial(&mut tuner, Duration::from_millis(10));
        for ms in [4, 5, 6, 5, 5] {
            assert!(running_second(&mut tuner, ms).is_none());
            assert_eq!(tuner.size(), MIN_BATCH * 2);
        }
        running_second(&mut tuner, 5);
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
    fn a_short_speed_spike_cannot_win_the_neighbor_comparison() {
        let mut tuner = warmed(MIN_BATCH * 2);
        trial(&mut tuner, Duration::from_millis(4));
        trial(&mut tuner, Duration::from_millis(5));
        for _ in 0..3 {
            running_second(&mut tuner, 5);
        }
        assert_eq!(tuner.size(), MIN_BATCH);
        // For the first 120 ms the smaller size appears 25% faster.
        for _ in 0..60 {
            assert!(tuner.observe(Duration::from_millis(2)).is_none());
        }
        assert_eq!(tuner.size(), MIN_BATCH);
        let result = (0..250)
            .find_map(|_| tuner.observe(Duration::from_millis(4)))
            .unwrap();
        assert_eq!(result.size, MIN_BATCH * 2);
        assert_eq!(
            tuner.measurement(MIN_BATCH).unwrap().1,
            Duration::from_millis(4)
        );
    }

    #[test]
    fn recovers_two_steps_with_fresh_scores_and_no_thirty_second_wait() {
        let mut tuner = warmed(MIN_BATCH * 4);
        for ms in [4, 5, 7] {
            trial(&mut tuner, Duration::from_millis(ms));
        }
        for size in [MIN_BATCH * 4, MIN_BATCH * 2] {
            assert_eq!(tuner.selected(), size);
            for _ in 0..2 {
                assert!(running_second(&mut tuner, SLOW_MS).is_none());
            }
            assert_eq!(running_second(&mut tuner, SLOW_MS).unwrap().size, size / 2);
        }
        for (size, ms, larger_ms) in [(MIN_BATCH, 4, 5), (MIN_BATCH * 2, 5, 7)] {
            // The previous two good windows cannot span a slow one.
            for duration in [ms, ms, SLOW_MS, ms, ms] {
                assert!(running_second(&mut tuner, duration).is_none());
                assert_eq!(tuner.size(), size);
            }
            running_second(&mut tuner, ms);
            if size > MIN_BATCH {
                assert_eq!(tuner.size(), size / 2);
                trial(&mut tuner, Duration::from_millis(4));
            }
            assert_eq!(tuner.size(), size * 2);
            assert_eq!(tuner.selected(), size);
            let decision = trial(&mut tuner, Duration::from_millis(larger_ms)).unwrap();
            assert_eq!(decision.size, size * 2);
            assert_eq!(decision.p95, Duration::from_millis(larger_ms));
        }
    }

    #[test]
    fn unchanged_probes_back_off_but_cannot_delay_a_real_downshift_or_recovery() {
        let mut tuner = warmed(MIN_BATCH * 4);
        for ms in [4, 5, SLOW_MS] {
            trial(&mut tuner, Duration::from_millis(ms));
        }
        for seconds in [3, 6, 12, 24, 30, 30] {
            for _ in 1..seconds {
                running_second(&mut tuner, 5);
                assert_eq!(tuner.size(), MIN_BATCH * 2);
            }
            running_second(&mut tuner, 5);
            assert_eq!(tuner.size(), MIN_BATCH);
            trial(&mut tuner, Duration::from_millis(4));
            let decision = trial(&mut tuner, Duration::from_millis(SLOW_MS)).unwrap();
            assert_eq!(decision.size, MIN_BATCH * 2);
        }
        for _ in 0..3 {
            running_second(&mut tuner, SLOW_MS);
        }
        assert_eq!(tuner.size(), MIN_BATCH);
        for _ in 0..3 {
            running_second(&mut tuner, 4);
        }
        assert_eq!(tuner.size(), MIN_BATCH * 2);
        assert_eq!(tuner.selected(), MIN_BATCH);
        // A probe that fails to allocate must permanently lower the ceiling.
        assert_eq!(tuner.failed().unwrap().size, MIN_BATCH);
        for _ in 0..32 {
            running_second(&mut tuner, 4);
            assert_eq!(tuner.size(), MIN_BATCH);
        }
    }

    #[test]
    fn exactly_five_percent_slow_cycles_still_meet_the_running_p95_limit() {
        let mut tuner = warmed(MIN_BATCH * 2);
        trial(&mut tuner, Duration::from_millis(4));
        trial(&mut tuner, Duration::from_millis(5));
        for _ in 0..3 {
            for _ in 0..190 {
                tuner.observe(Duration::from_millis(4));
            }
            for _ in 0..10 {
                tuner.observe(Duration::from_millis(24));
            }
        }
        assert_eq!(tuner.selected(), MIN_BATCH * 2);
        assert_eq!(
            tuner.measurement(MIN_BATCH * 2).unwrap().1,
            Duration::from_millis(4)
        );
        assert_eq!(tuner.size(), MIN_BATCH);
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
