//! The arrival times of a rate schedule.
//!
//! The count `A(t)` is the area under the rate from time zero. Arrival `k`,
//! from 1, is at `s_k = inf { t : A(t) > k − 1 }`, rounded up to a whole
//! nanosecond, so none comes early, and only arrivals before the end exist.
//! A fixed `10/s` over `1s` makes 10 arrivals, at 0, 100, …, 900 ms. A ramp
//! from `0/s` to `10/s` over `1s` makes 5, at 0, about 447, 632, 775 and
//! 894 ms. `iteration_rate` starts an iteration at each arrival, and P5.3
//! builds `request_rate` turns from the same times.
//!
//! All arithmetic is in integers. Rates are kept as counts per hour, which
//! every unit converts to exactly, and counts between whole numbers as
//! remainders over `2H`, where `H` is the nanoseconds in an hour.

use std::time::Duration;

use super::wide::Wide;
use crate::plan::{MAX_DURATION, Rate, RateSchedule, RateUnit};

/// Nanoseconds in a second.
const NANOS: u128 = 1_000_000_000;

/// Nanoseconds in an hour, `H`.
const HOUR: u128 = 3_600 * NANOS;

/// When each arrival of a [`RateSchedule`] is due.
///
/// The count `A(t)` is the area under the rate from time zero. Arrival `k`,
/// from 1, is at `inf { t : A(t) > k − 1 }`, rounded up to a whole
/// nanosecond, and only arrivals before the end exist. Times are measured
/// from time zero, and calls can come in any order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Schedule {
    /// The stages that cover time, in order.
    segments: Vec<Segment>,
    /// The schedule's end in nanoseconds.
    end: u128,
    /// The arrivals before the end.
    total: u128,
}

/// A count of arrivals that need not be whole: `whole + rem / 2H`, with
/// `rem < 2H`. The derived order is the numeric one.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord)]
struct Count {
    whole: u128,
    rem: u128,
}

/// A stage that covers time, with the rate moving along a straight line.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Segment {
    /// When it starts, in nanoseconds since zero.
    start: u128,
    /// Its length `T` in nanoseconds: above zero, at most [`MAX_DURATION`].
    over: u128,
    /// The rate per hour as it starts, below 2⁷⁶.
    a: u128,
    /// The rate per hour as it ends, below 2⁷⁶.
    b: u128,
    /// The count as it starts.
    before: Count,
    /// The count as it ends.
    after: Count,
}

impl Segment {
    /// `D = 2H·T`, below 2⁹⁶: what `N(x)` is divided by to give a count.
    fn divisor(&self) -> u128 {
        2 * HOUR * self.over
    }

    /// `R·T`: the remainder of the count as the stage starts, over `D`.
    fn carried(&self) -> u128 {
        self.before.rem * self.over
    }

    /// `N(x)`: `D` times the count the stage adds in its first `x`
    /// nanoseconds, for `x ≤ T`.
    fn area(&self, x: u128) -> Wide {
        let level = Wide::product(2 * self.a, self.over * x);
        if self.b >= self.a {
            level.add(Wide::product(self.b - self.a, x * x))
        } else {
            level.sub(Wide::product(self.a - self.b, x * x))
        }
    }
}

impl Schedule {
    /// The arrival times of `schedule`.
    ///
    /// # Panics
    ///
    /// When a fixed `duration` or a stage's `over` is above [`MAX_DURATION`],
    /// which a validated plan never has.
    pub fn new(schedule: &RateSchedule) -> Schedule {
        match schedule {
            RateSchedule::Fixed { rate, duration } => {
                let rate = per_hour(*rate);
                Self::build(rate, [(rate, *duration)])
            }
            RateSchedule::Ramping { start, stages } => Self::build(
                per_hour(*start),
                stages.iter().map(|stage| (per_hour(stage.to), stage.over)),
            ),
        }
    }

    /// The schedule that is at `rate` at time zero and moves through
    /// `stages`, each a rate per hour to reach and the time to reach it.
    fn build(mut rate: u128, stages: impl IntoIterator<Item = (u128, Duration)>) -> Schedule {
        let mut segments = Vec::new();
        let mut end = 0_u128;
        let mut count = Count::default();
        for (to, over) in stages {
            assert!(
                over <= MAX_DURATION,
                "a plan's durations are at most MAX_DURATION"
            );
            let over = over.as_nanos();
            // A stage over no time moves the rate and adds no count.
            if over > 0 {
                let (whole, rem) = Wide::product(rate + to, over).div_rem(2 * HOUR);
                let rem = count.rem + rem;
                let after = Count {
                    whole: count.whole + whole + rem / (2 * HOUR),
                    rem: rem % (2 * HOUR),
                };
                segments.push(Segment {
                    start: end,
                    over,
                    a: rate,
                    b: to,
                    before: count,
                    after,
                });
                count = after;
                end = end.saturating_add(over);
            }
            rate = to;
        }
        let mut schedule = Schedule {
            segments,
            end,
            total: 0,
        };
        // The arrivals before the end are those due by its last nanosecond.
        if end > 0 {
            schedule.total = schedule.count_by(end - 1);
        }
        schedule
    }

    /// The schedule's end as time since zero: a fixed rate's `duration`, or
    /// the stages' total `over`, saturating at [`Duration::MAX`].
    pub fn end(&self) -> Duration {
        duration(self.end)
    }

    /// How many arrivals are scheduled before the end.
    pub fn total(&self) -> u128 {
        self.total
    }

    /// How many arrivals are scheduled at or before `elapsed`, at most
    /// [`total`](Self::total).
    pub fn due_by(&self, elapsed: Duration) -> u128 {
        let now = elapsed.as_nanos();
        if now >= self.end {
            self.total
        } else {
            self.count_by(now).min(self.total)
        }
    }

    /// When arrival `k`, from 1, is scheduled, as time since zero. `None`
    /// when `k` is zero or above [`total`](Self::total).
    pub fn time_of(&self, k: u128) -> Option<Duration> {
        if k == 0 || k > self.total {
            return None;
        }
        let passed = Count {
            whole: k - 1,
            rem: 0,
        };
        // The first stage that takes the count above `k − 1`. The rate isn't
        // zero throughout it, so the count rises all the way through it.
        let index = self
            .segments
            .partition_point(|segment| segment.after <= passed);
        let segment = &self.segments[index];
        // `N(x)` has to reach what is left of `k − 1`. The count before the
        // stage is at most `k − 1`, so nothing here is negative.
        let goal = Wide::product(k - 1 - segment.before.whole, segment.divisor())
            .sub(Wide::from(segment.carried()));
        let (mut low, mut high) = (0, segment.over);
        while low < high {
            let middle = low + (high - low) / 2;
            if segment.area(middle) >= goal {
                high = middle;
            } else {
                low = middle + 1;
            }
        }
        Some(duration(segment.start + low))
    }

    /// The arrivals due by `now` nanoseconds, which is before the end:
    /// `⌈A(now)⌉`, or one more when `A(now)` is whole and the rate is above
    /// zero just after.
    fn count_by(&self, now: u128) -> u128 {
        // The last stage that starts at or before `now`. The first starts at
        // zero, and `now` is before the end, so it holds `now`.
        let index = self
            .segments
            .partition_point(|segment| segment.start <= now)
            - 1;
        let segment = &self.segments[index];
        let (whole, rem) = Wide::from(segment.carried())
            .add(segment.area(now - segment.start))
            .div_rem(segment.divisor());
        // `now` is before the stage's end, so the rate just after it is zero
        // only when both of the stage's rates are.
        let more = rem != 0 || segment.a != 0 || segment.b != 0;
        segment.before.whole + whole + u128::from(more)
    }
}

/// `rate` as a count per hour, which is exact and below 2⁷⁶.
fn per_hour(rate: Rate) -> u128 {
    let factor = match rate.per {
        RateUnit::Second => 3_600,
        RateUnit::Minute => 60,
        RateUnit::Hour => 1,
    };
    u128::from(rate.count) * factor
}

/// `nanos` as a duration, or the longest duration when it is longer.
fn duration(nanos: u128) -> Duration {
    u64::try_from(nanos / NANOS).map_or(Duration::MAX, |secs| {
        // The remainder is below a second's nanoseconds, so it fits.
        Duration::new(secs, (nanos % NANOS) as u32)
    })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;
    use std::time::Duration;

    use super::*;
    use crate::plan::{MAX_DURATION, Rate, RateSchedule, Stage};

    const ZERO: Duration = Duration::ZERO;

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    fn rate(text: &str) -> Rate {
        text.parse().unwrap()
    }

    fn fixed(text: &str, duration: Duration) -> Schedule {
        Schedule::new(&RateSchedule::Fixed {
            rate: rate(text),
            duration,
        })
    }

    fn ramp(start: &str, stages: &[(&str, Duration)]) -> Schedule {
        Schedule::new(&RateSchedule::Ramping {
            start: rate(start),
            stages: stages
                .iter()
                .map(|&(to, over)| Stage { to: rate(to), over })
                .collect(),
        })
    }

    #[test]
    fn a_fixed_rate_makes_rate_times_duration() {
        let s = fixed("10/s", secs(1));
        assert_eq!(s.total(), 10);
        assert_eq!(
            (1..=10).map(|k| s.time_of(k).unwrap()).collect::<Vec<_>>(),
            (0..10).map(|i| ms(100 * i)).collect::<Vec<_>>()
        );
        assert_eq!(s.time_of(11), None);
        assert_eq!(s.time_of(0), None);
        assert_eq!(
            [0, 99, 100, 999, 5_000].map(|t| s.due_by(ms(t))),
            [1, 1, 2, 10, 10]
        );
        assert_eq!(s.end(), secs(1));
    }

    #[test]
    fn a_ramp_from_zero_makes_its_area() {
        let s = ramp("0/s", &[("10/s", secs(1))]);
        assert_eq!(s.total(), 5);
        let times: Vec<u128> = (1..=5).map(|k| s.time_of(k).unwrap().as_nanos()).collect();
        assert_eq!(
            times,
            [0, 447_213_596, 632_455_533, 774_596_670, 894_427_191]
        );
    }

    #[test]
    fn a_stretch_at_zero_makes_nothing() {
        let s = ramp(
            "10/s",
            &[
                ("10/s", secs(1)),
                ("0/s", ZERO),
                ("0/s", secs(1)),
                ("10/s", ZERO),
                ("10/s", secs(1)),
            ],
        );
        assert_eq!(s.total(), 20);
        assert_eq!(s.time_of(10), Some(ms(900)));
        assert_eq!(s.time_of(11), Some(secs(2)));
        assert_eq!([1_500, 1_999, 2_000].map(|t| s.due_by(ms(t))), [10, 10, 11]);
    }

    #[test]
    fn a_jump_adds_nothing() {
        let jumped = ramp("0/s", &[("10/s", ZERO), ("10/s", secs(1))]);
        let plain = fixed("10/s", secs(1));
        assert_eq!(
            (1..=10).map(|k| jumped.time_of(k)).collect::<Vec<_>>(),
            (1..=10).map(|k| plain.time_of(k)).collect::<Vec<_>>()
        );
        assert_eq!(jumped.total(), 10);
    }

    #[test]
    fn a_jump_between_rates_carries_the_count() {
        let s = ramp(
            "60/m",
            &[("60/m", ms(1_500)), ("4/s", ZERO), ("4/s", secs(1))],
        );
        assert_eq!(s.total(), 6);
        assert_eq!(
            (1..=6).map(|k| s.time_of(k).unwrap()).collect::<Vec<_>>(),
            [ZERO, secs(1), ms(1_625), ms(1_875), ms(2_125), ms(2_375)]
        );
    }

    #[test]
    fn rates_in_other_units_are_exact() {
        assert_eq!(fixed("60/m", secs(2)).total(), 2);
        assert_eq!(fixed("3600/h", secs(2)).time_of(2), Some(secs(1)));
        let hourly = fixed("5/h", secs(3_600));
        assert_eq!(
            (1..=5)
                .map(|k| hourly.time_of(k).unwrap())
                .collect::<Vec<_>>(),
            [0, 12, 24, 36, 48].map(|m| secs(60 * m))
        );
        assert_eq!(hourly.total(), 5);
    }

    #[test]
    fn the_largest_rate_never_overflows() {
        let days = MAX_DURATION;
        let max = format!("{}/s", u64::MAX);
        let s = fixed(&max, days);
        assert_eq!(s.total(), 47_813_960_639_055_139_339_335_927);
        assert_eq!(s.time_of(2), Some(Duration::from_nanos(1)));
        assert_eq!(s.due_by(Duration::from_nanos(1)), 18_446_744_074);
        assert!(s.time_of(s.total()).unwrap() < days);
        assert_eq!(fixed(&max, secs(1)).total(), 18_446_744_055_262_807_542);
        assert_eq!(
            ramp("0/s", &[(&max, days)]).total(),
            23_906_980_319_527_560_446_295_927
        );
        assert_eq!(
            ramp(&max, &[("0/s", days)]).total(),
            23_906_980_319_527_578_893_040_000
        );
    }

    #[test]
    fn flat_rates_match_the_closed_form() {
        // t_k = ⌈(k − 1) · 10⁹ / r⌉ ns for a flat r per second.
        for r in [1_u128, 3, 7, 10, 999, 1_000_000_007] {
            let s = fixed(&format!("{r}/s"), secs(2));
            for k in (1..=s.total()).step_by(usize::try_from(s.total() / 50 + 1).unwrap()) {
                assert_eq!(
                    s.time_of(k).unwrap().as_nanos(),
                    ((k - 1) * 1_000_000_000).div_ceil(r),
                    "{r}/s, {k}"
                );
            }
        }
    }

    #[test]
    fn ramps_from_zero_match_the_square_root() {
        for r in [1_u128, 10, 1_000] {
            for over in [secs(1), secs(7)] {
                let s = ramp("0/s", &[(&format!("{r}/s"), over)]);
                assert!(s.total() > 0);
                for k in 1..=s.total() {
                    // The smallest t in ns with r·t² ≥ 2·T·(k − 1)·10⁹.
                    let goal = 2 * over.as_nanos() * (k - 1) * 1_000_000_000;
                    let mut t = (goal / r).isqrt();
                    while r * t * t < goal {
                        t += 1;
                    }
                    while t > 0 && r * (t - 1) * (t - 1) >= goal {
                        t -= 1;
                    }
                    assert_eq!(
                        s.time_of(k).unwrap().as_nanos(),
                        t,
                        "{r}/s over {over:?}, {k}"
                    );
                }
            }
        }
    }

    #[test]
    fn arrivals_never_come_early() {
        let nanosecond = Duration::from_nanos(1);
        let max = format!("{}/s", u64::MAX);
        let schedules = [
            fixed("10/s", secs(1)),
            fixed("7/m", secs(3_600)),
            ramp("0/s", &[("10/s", secs(1))]),
            ramp("10/s", &[("0/s", secs(1))]),
            ramp(
                "60/m",
                &[("60/m", ms(1_500)), ("4/s", ZERO), ("4/s", secs(1))],
            ),
            fixed(&max, MAX_DURATION),
            ramp("0/s", &[(&max, MAX_DURATION)]),
            ramp(&max, &[("0/s", MAX_DURATION)]),
        ];
        for s in &schedules {
            let total = s.total();
            let arrivals: BTreeSet<u128> = (1..=50)
                .chain((0..50).map(|i| total.saturating_sub(i)))
                .chain((0..50).map(|i| 1 + (total - 1) * i / 49))
                .filter(|k| (1..=total).contains(k))
                .collect();
            for k in arrivals {
                let time = s.time_of(k).unwrap();
                assert!(s.due_by(time) >= k, "{s:?}, {k}");
                assert!(
                    time == ZERO || s.due_by(time - nanosecond) < k,
                    "{s:?}, {k}"
                );
            }
            assert_eq!(s.due_by(s.end() - nanosecond), total, "{s:?}");
            assert_eq!(s.due_by(s.end()), total, "{s:?}");
        }
    }
}
