use std::{
    sync::{Condvar, Mutex},
    time::{Duration, Instant},
};

// One wait handle per job. Cancellation before entering the wait is sticky.
#[derive(Default)]
pub(crate) struct Pause {
    cancelled: Mutex<bool>,
    wake: Condvar,
}

impl Pause {
    pub(crate) fn cancel(&self) {
        *self.cancelled.lock().unwrap() = true;
        self.wake.notify_all();
    }

    pub(crate) fn interrupted(&self, duration: Duration) -> bool {
        let (cancelled, _) = self
            .wake
            .wait_timeout_while(self.cancelled.lock().unwrap(), duration, |cancelled| {
                !*cancelled
            })
            .unwrap();
        *cancelled
    }
}

// Charge only completed cycles. A late timer wake-up pays for part of
// the following wait. Bound that credit so idle time cannot finance a burst.
#[derive(Default)]
pub(crate) struct Pacer {
    next: Option<Instant>,
    advance_until: Option<Instant>,
    first: bool,
}

impl Pacer {
    pub(crate) fn reset(&mut self) {
        *self = Self::default();
    }

    pub(crate) fn new_job(&mut self) {
        // Allow the first dispatch on a replacement to borrow one slot.
        // Never forgive the elapsed work: frequent replacements would
        // otherwise defeat a low duty limit, including a thermal one.
        self.first = true;
    }

    pub(crate) fn charge(&mut self, start: Instant, active: Duration, load: u8) {
        if load == 100 {
            self.reset();
            return;
        }
        debug_assert!((1..100).contains(&load));
        if self.first {
            self.advance_until = self.next;
            self.first = false;
        }
        let credit = Duration::from_millis(20);
        let base = self
            .next
            .unwrap_or(start)
            .max(start.checked_sub(credit).unwrap_or(start));
        self.next = Some(base + active * 100 / u32::from(load));
    }

    pub(crate) fn delay(&self, now: Instant) -> Duration {
        let until = if self.first {
            self.advance_until
        } else {
            self.next
        };
        until.map_or(Duration::ZERO, |next| next.saturating_duration_since(now))
    }
}

#[cfg(windows)]
pub(crate) mod thermal {
    use super::*;
    use crate::args::Limits;

    pub(crate) const NO_TEMPERATURE: &str =
        "warning: no fresh temperature data, continuing with load limit only";

    pub(crate) trait Temperature {
        fn fresh_temperature(self, now: Instant) -> Option<(Instant, f64)>;
    }

    const DUTY_STEP: u8 = 2;

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum State {
        Starting,
        Off,
        Normal,
        Limited,
        Recovering,
        Cooling,
        Missing,
    }

    impl State {
        pub(crate) fn label(self) -> &'static str {
            match self {
                Self::Starting => "initializing temperature sensor",
                Self::Off => "temperature control off",
                Self::Normal => "normal",
                Self::Limited => "thermal limit",
                Self::Recovering => "recovering",
                Self::Cooling => "paused: waiting for temperature below target",
                Self::Missing => NO_TEMPERATURE,
            }
        }
    }

    pub(crate) struct Guard {
        limits: Limits,
        started: Instant,
        last: Option<Instant>,
        ceiling: u8,
        pub(crate) state: State,
        pub(crate) hottest: Option<f64>,
    }

    impl Guard {
        pub(crate) fn new(limits: Limits) -> Self {
            Self {
                limits,
                started: Instant::now(),
                last: None,
                ceiling: limits.load,
                state: if limits.max_temp.is_some() {
                    State::Starting
                } else {
                    State::Off
                },
                hottest: None,
            }
        }

        pub(crate) fn waiting_for_poll(&self, sampled_at: Option<Instant>) -> bool {
            self.state == State::Starting
                && sampled_at.is_none()
                && self.started.elapsed() < Duration::from_secs(1)
        }

        pub(crate) fn load(&self) -> u8 {
            self.ceiling
        }

        fn missing(&mut self) {
            self.state = State::Missing;
            self.hottest = None;
            self.ceiling = self.limits.load;
            self.last = None;
        }

        pub(crate) fn update(&mut self, sensors: impl Temperature, now: Instant) {
            let Some(limit) = self.limits.max_temp else {
                return;
            };
            let Some((stamp, temp)) = sensors.fresh_temperature(now) else {
                self.missing();
                return;
            };
            // Each fresh sample changes the duty at most once, regardless of batch size.
            if self.last == Some(stamp) {
                return;
            }
            self.last = Some(stamp);
            self.hottest = Some(temp);

            let limit = f64::from(limit);
            if temp > limit {
                self.ceiling = self.ceiling.saturating_sub(DUTY_STEP);
            } else if temp < limit {
                self.ceiling = (self.ceiling + DUTY_STEP).min(self.limits.load);
            }
            self.state = if self.ceiling == 0 {
                State::Cooling
            } else if self.ceiling == self.limits.load {
                State::Normal
            } else if temp < limit {
                State::Recovering
            } else {
                State::Limited
            };
        }
    }
}

#[cfg(windows)]
pub(crate) use thermal::Guard;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn timer_oversleep_counts_towards_future_breaks_and_idle_credit_is_bounded() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut pacer = Pacer::default();
        pacer.charge(start, ms(4), 50);
        assert_eq!(pacer.delay(start + ms(4)), ms(4));
        pacer.charge(start + ms(11), ms(4), 50);
        assert_eq!(pacer.delay(start + ms(15)), ms(1));
        pacer.charge(start + ms(1000), ms(4), 1);
        assert_eq!(pacer.delay(start + ms(1004)), ms(376));
        pacer.reset();
        assert_eq!(pacer.delay(start + ms(1004)), Duration::ZERO);
        pacer.charge(start, ms(8), 100);
        assert!(pacer.delay(start).is_zero());
    }

    #[test]
    fn replacement_interrupts_a_pause_but_a_job_flood_cannot_reset_the_duty_budget() {
        let start = Instant::now();
        let ms = Duration::from_millis;
        let mut pacer = Pacer::default();
        pacer.new_job();
        pacer.charge(start, ms(4), 1);
        assert_eq!(pacer.delay(start + ms(30)), ms(370));
        pacer.new_job();
        assert_eq!(pacer.delay(start + ms(30)), Duration::ZERO);
        pacer.charge(start + ms(30), ms(4), 1);
        assert_eq!(pacer.delay(start + ms(60)), ms(740));
        for i in 60..400 {
            pacer.new_job();
            assert_eq!(pacer.delay(start + ms(i)), ms(400 - i));
        }
        assert!(pacer.delay(start + ms(400)).is_zero());
    }

    #[test]
    fn cancellation_interrupts_and_cannot_be_lost_before_wait() {
        let pause = Pause::default();
        assert!(!pause.interrupted(Duration::ZERO));
        std::thread::scope(|scope| {
            let task = scope.spawn(|| pause.interrupted(Duration::from_secs(5)));
            pause.cancel();
            assert!(task.join().unwrap());
        });
        assert!(pause.interrupted(Duration::ZERO));
        assert!(!Pause::default().interrupted(Duration::ZERO));
    }

    #[cfg(all(windows, feature = "amd-opencl"))]
    mod windows {
        use super::*;
        use crate::{amd_telemetry::Sensors, args::Limits};
        use thermal::State;

        fn reading(at: Instant, temperature: f64) -> Sensors {
            Sensors {
                sampled_at: Some(at),
                temperature: Some(temperature),
                ..Sensors::default()
            }
        }

        fn feed(guard: &mut Guard, start: Instant, i: u64, c: f64) {
            let at = start + Duration::from_secs(i);
            guard.update(reading(at, c), at);
        }

        #[test]
        fn duty_changes_symmetrically_only_on_opposite_sides_of_the_target() {
            let t = Instant::now();
            let mut gpu = Guard::new(Limits::default());
            for (i, (temp, load, state)) in [
                (81., 100, State::Normal),
                (84.999, 100, State::Normal),
                (85., 100, State::Normal),
                (85.001, 98, State::Limited),
                (87., 96, State::Limited),
                (85., 96, State::Limited),
                (84.999, 98, State::Recovering),
                (85., 98, State::Limited),
                (84., 100, State::Normal),
                (70., 100, State::Normal),
            ]
            .into_iter()
            .enumerate()
            {
                feed(&mut gpu, t, i as u64, temp);
                assert_eq!((gpu.load(), gpu.state), (load, state), "temp {temp}");
            }
        }

        #[test]
        fn a_custom_limit_adjusts_only_once_per_reading_in_both_directions() {
            let t = Instant::now();
            let mut gpu = Guard::new(Limits {
                load: 63,
                max_temp: Some(80),
            });
            feed(&mut gpu, t, 0, 80.);
            assert_eq!(gpu.load(), 63);
            for _ in 0..100 {
                feed(&mut gpu, t, 1, 80.1);
            }
            assert_eq!(gpu.load(), 61);
            feed(&mut gpu, t, 2, 81.);
            assert_eq!(gpu.load(), 59);
            for _ in 0..100 {
                feed(&mut gpu, t, 3, 79.);
            }
            assert_eq!(gpu.load(), 61);
            feed(&mut gpu, t, 4, 79.);
            assert_eq!((gpu.state, gpu.load()), (State::Normal, 63));
        }

        #[test]
        fn sustained_heat_reaches_zero_and_only_the_affected_card_pauses() {
            let t = Instant::now();
            let mut first = Guard::new(Limits::default());
            let mut other = Guard::new(Limits::default());
            for i in 0..49 {
                feed(&mut first, t, i, 86.);
                feed(&mut other, t, i, 70.);
            }
            assert_eq!(first.load(), 2);
            for (i, temp) in [(49, 86.), (50, 86.), (51, 85.)] {
                feed(&mut first, t, i, temp);
                assert_eq!((first.load(), first.state), (0, State::Cooling));
            }
            assert_eq!(other.load(), 100);
            feed(&mut first, t, 52, 84.9);
            assert_eq!((first.load(), first.state), (2, State::Recovering));
            assert_eq!(other.load(), 100);
        }

        #[test]
        fn a_low_or_odd_requested_load_clamps_at_zero_and_the_requested_maximum() {
            let t = Instant::now();
            for load in [1, 2, 3, 39, 99, 100] {
                let mut gpu = Guard::new(Limits {
                    load,
                    max_temp: Some(85),
                });
                let steps = u64::from(load).div_ceil(2);
                for i in 0..steps {
                    feed(&mut gpu, t, i, 86.);
                }
                assert_eq!(gpu.load(), 0);
                for i in steps..2 * steps {
                    feed(&mut gpu, t, i, 84.);
                }
                assert_eq!((gpu.load(), gpu.state), (load, State::Normal));
            }
        }

        #[test]
        fn off_ignores_heat_sensor_loss_and_driver_flags_but_preserves_requested_load() {
            let t = Instant::now();
            for load in [1, 48, 100] {
                let mut gpu = Guard::new(Limits {
                    load,
                    max_temp: None,
                });
                for sensors in [
                    Sensors::default(),
                    Sensors {
                        hotspot: Some(109.),
                        memory_temperature: Some(101.),
                        throttling: Some(2),
                        ..reading(t, 96.)
                    },
                ] {
                    gpu.update(sensors, t);
                    assert_eq!((gpu.state, gpu.load()), (State::Off, load));
                }
            }
        }

        #[test]
        fn highest_available_temperature_drives_control_even_if_another_sensor_drops_out() {
            let t = Instant::now();
            let mut gpu = Guard::new(Limits::default());
            gpu.update(
                Sensors {
                    hotspot: Some(86.),
                    ..reading(t, 70.)
                },
                t,
            );
            assert_eq!(gpu.load(), 98);
            let next = t + Duration::from_secs(1);
            gpu.update(
                Sensors {
                    memory_temperature: Some(85.),
                    ..reading(next, 70.)
                },
                next,
            );
            assert_eq!(gpu.load(), 98);
            feed(&mut gpu, t, 2, 70.);
            assert_eq!(gpu.load(), 100);
            let next = t + Duration::from_secs(3);
            gpu.update(
                Sensors {
                    temperature: None,
                    memory_temperature: Some(86.),
                    ..reading(next, 70.)
                },
                next,
            );
            assert_eq!(gpu.load(), 98);
        }

        #[test]
        fn missing_invalid_and_stale_data_clear_limits_and_monitoring_automatically_returns() {
            let t = Instant::now();
            let mut gpu = Guard::new(Limits {
                load: 62,
                max_temp: Some(80),
            });
            for sensor in [
                Sensors::default(),
                reading(t, 0.),
                reading(t, -1.),
                reading(t, f64::NAN),
                reading(t, f64::INFINITY),
            ] {
                gpu.update(sensor, t);
                assert_eq!((gpu.state, gpu.load()), (State::Missing, 62));
            }
            feed(&mut gpu, t, 1, 81.);
            assert_eq!(gpu.load(), 60);
            gpu.update(Sensors::default(), t + Duration::from_secs(2));
            assert_eq!((gpu.state, gpu.load()), (State::Missing, 62));
            feed(&mut gpu, t, 3, 82.);
            assert_eq!(gpu.load(), 60);
            gpu.update(
                reading(t + Duration::from_secs(3), 82.),
                t + Duration::from_secs(6),
            );
            assert_eq!((gpu.state, gpu.load()), (State::Missing, 62));
            feed(&mut gpu, t, 7, 81.);
            assert_eq!(gpu.load(), 60);
            feed(&mut gpu, t, 8, 75.);
            assert_eq!((gpu.state, gpu.load()), (State::Normal, 62));
        }
    }
}
