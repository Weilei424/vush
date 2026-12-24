//! The user level of a closed load over time.

use std::time::Duration;

use crate::plan::{ClosedStop, ClosedVusLoad};

/// Nanoseconds in a second.
const NANOS: u128 = 1_000_000_000;

/// The user level of a closed load over time, walked forward.
///
/// A fixed load holds its `vus` from time zero. A ramp is at `start` at time
/// zero, and each stage moves the level along a straight line from where the
/// stage before it ended to its `to`, over its `over`: by one user each time
/// the line reaches a whole number, in whole nanoseconds. A stage over `0s`
/// covers no time, so its `to` applies from its start. The level at a time is
/// the one after every stage that ends at or before it, so a level held for
/// no time is never seen. Times are kept as nanoseconds in `u128`, so no
/// product overflows and nothing is rounded.
pub(super) struct Levels {
    /// Each stage's `to` and `over` in nanoseconds. None for a fixed load.
    stages: Vec<(u32, u128)>,
    /// The stage the cursor is in: the first that ends after the last time
    /// asked about, or `stages.len()` once every stage has ended.
    index: usize,
    /// When stage `index` starts, in nanoseconds since zero.
    start: u128,
    /// The level as stage `index` starts: a fixed load's `vus`, a ramp's
    /// `start`, or the `to` of the stage before.
    from: u32,
    /// The scenario's end.
    end: Option<Duration>,
}

/// The level of a closed load at one time.
pub(super) struct Level {
    /// Users at this time.
    pub(super) users: u32,
    /// When the level may next change, as time since zero: the next whole
    /// number on a moving stage, or a holding stage's end. `None` when no
    /// change is left before the end.
    pub(super) next: Option<Duration>,
}

impl Levels {
    pub(super) fn new(load: &ClosedVusLoad) -> Self {
        match load {
            ClosedVusLoad::Fixed { vus, stop } => Self {
                stages: Vec::new(),
                index: 0,
                start: 0,
                from: vus.get(),
                end: match stop {
                    ClosedStop::Duration(duration) => Some(*duration),
                    ClosedStop::IterationsPerVu(_) => None,
                },
            },
            ClosedVusLoad::Ramping { start, stages } => {
                let stages: Vec<(u32, u128)> = stages
                    .iter()
                    .map(|stage| (stage.to, stage.over.as_nanos()))
                    .collect();
                let total = stages
                    .iter()
                    .fold(0_u128, |total, &(_, over)| total.saturating_add(over));
                Self {
                    stages,
                    index: 0,
                    start: 0,
                    from: *start,
                    end: Some(duration(total)),
                }
            }
        }
    }

    /// The scenario's end as time since zero: a fixed load's `duration`, a
    /// ramp's total `over` (saturating), or `None` for `iterations`.
    pub(super) fn end(&self) -> Option<Duration> {
        self.end
    }

    /// The level at `elapsed`, which never goes back between calls.
    ///
    /// The cursor only moves forward, past each stage once, so a walk over
    /// every stage costs time in step with the stage count, however many
    /// calls it takes.
    pub(super) fn at(&mut self, elapsed: Duration) -> Level {
        let now = elapsed.as_nanos();
        // Every stage that ends at or before `now` has applied its `to`.
        while let Some(&(to, over)) = self.stages.get(self.index) {
            let end = self.start.saturating_add(over);
            if end > now {
                break;
            }
            self.from = to;
            self.start = end;
            self.index += 1;
        }
        let Some(&(to, over)) = self.stages.get(self.index) else {
            return Level {
                users: self.from,
                next: None,
            };
        };
        let steps = u128::from(to.abs_diff(self.from));
        if steps == 0 {
            return Level {
                users: self.from,
                next: Some(duration(self.start.saturating_add(over))),
            };
        }
        // The stage ends after `now`, so `over` isn't zero and `into` is below
        // it. `steps` fits in 32 bits and `over` in 94, so neither product
        // overflows.
        let into = now.saturating_sub(self.start);
        let moved = steps * into / over;
        let from = u128::from(self.from);
        let users = if to > self.from {
            from + moved
        } else {
            from - moved
        };
        let next = ((moved + 1) * over).div_ceil(steps);
        Level {
            users: u32::try_from(users)
                .expect("a stage's level stays between its two ends, which are u32"),
            next: Some(duration(self.start.saturating_add(next))),
        }
    }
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
    use std::num::{NonZeroU32, NonZeroU64};
    use std::time::Duration;

    use super::*;
    use crate::plan::{ClosedStop, ClosedVusLoad, Stage};

    fn ms(millis: u64) -> Duration {
        Duration::from_millis(millis)
    }

    fn secs(secs: u64) -> Duration {
        Duration::from_secs(secs)
    }

    fn ramp(start: u32, stages: &[(u32, Duration)]) -> Levels {
        Levels::new(&ClosedVusLoad::Ramping {
            start,
            stages: stages
                .iter()
                .map(|&(to, over)| Stage { to, over })
                .collect(),
        })
    }

    /// The level at `elapsed`, as `(users, next)`.
    fn at(levels: &mut Levels, elapsed: Duration) -> (u32, Option<Duration>) {
        let level = levels.at(elapsed);
        (level.users, level.next)
    }

    #[test]
    fn a_rising_stage_adds_one_user_at_each_whole_number() {
        let mut levels = ramp(0, &[(10, secs(10))]);
        assert_eq!(at(&mut levels, Duration::ZERO), (0, Some(secs(1))));
        assert_eq!(at(&mut levels, ms(999)), (0, Some(secs(1))));
        assert_eq!(at(&mut levels, secs(1)), (1, Some(secs(2))));
        assert_eq!(at(&mut levels, ms(9_500)), (9, Some(secs(10))));
        assert_eq!(at(&mut levels, secs(10)), (10, None));
        assert_eq!(levels.end(), Some(secs(10)));
    }

    #[test]
    fn a_falling_stage_takes_one_user_away_at_each_whole_number() {
        let mut levels = ramp(10, &[(0, secs(10))]);
        assert_eq!(at(&mut levels, Duration::ZERO), (10, Some(secs(1))));
        assert_eq!(at(&mut levels, secs(1)), (9, Some(secs(2))));
        assert_eq!(at(&mut levels, secs(10)), (0, None));
    }

    #[test]
    fn an_uneven_stage_changes_at_the_ceiling_of_each_step() {
        let mut levels = ramp(0, &[(3, secs(10))]);
        let first = Duration::from_nanos(3_333_333_334);
        let second = Duration::from_nanos(6_666_666_667);
        assert_eq!(at(&mut levels, Duration::ZERO), (0, Some(first)));
        assert_eq!(at(&mut levels, first - Duration::from_nanos(1)).0, 0);
        assert_eq!(at(&mut levels, first), (1, Some(second)));
        assert_eq!(at(&mut levels, second - Duration::from_nanos(1)).0, 1);
        assert_eq!(at(&mut levels, second), (2, Some(secs(10))));
        assert_eq!(at(&mut levels, secs(10)), (3, None));
    }

    #[test]
    fn a_holding_stage_changes_next_at_its_end() {
        let mut levels = ramp(0, &[(4, secs(4)), (4, secs(6)), (0, secs(4))]);
        assert_eq!(at(&mut levels, secs(4)), (4, Some(secs(10))));
        assert_eq!(at(&mut levels, ms(9_999)), (4, Some(secs(10))));
        assert_eq!(at(&mut levels, secs(10)), (4, Some(secs(11))));
        assert_eq!(levels.end(), Some(secs(14)));
    }

    #[test]
    fn a_stage_over_no_time_applies_at_its_start() {
        let mut levels = ramp(0, &[(5, Duration::ZERO), (5, secs(10))]);
        assert_eq!(at(&mut levels, Duration::ZERO), (5, Some(secs(10))));
    }

    #[test]
    fn a_level_held_for_no_time_is_never_seen() {
        let mut levels = ramp(
            0,
            &[(5, Duration::ZERO), (0, Duration::ZERO), (0, secs(10))],
        );
        assert_eq!(at(&mut levels, Duration::ZERO), (0, Some(secs(10))));
    }

    #[test]
    fn a_ramp_starts_at_its_start() {
        let mut levels = ramp(3, &[(3, secs(5))]);
        assert_eq!(at(&mut levels, Duration::ZERO), (3, Some(secs(5))));
        assert_eq!(levels.end(), Some(secs(5)));
    }

    #[test]
    fn a_fixed_load_holds_its_users() {
        let vus = NonZeroU32::new(3).unwrap();
        let mut levels = Levels::new(&ClosedVusLoad::Fixed {
            vus,
            stop: ClosedStop::Duration(secs(10)),
        });
        assert_eq!(levels.end(), Some(secs(10)));
        for elapsed in [Duration::ZERO, secs(5), secs(10), secs(100)] {
            assert_eq!(at(&mut levels, elapsed), (3, None));
        }
        let counted = Levels::new(&ClosedVusLoad::Fixed {
            vus,
            stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
        });
        assert_eq!(counted.end(), None);
    }

    #[test]
    fn the_longest_stage_to_the_most_users_does_not_overflow() {
        let month = secs(720 * 3_600);
        let mut levels = ramp(0, &[(u32::MAX, month)]);
        let (users, next) = at(&mut levels, month / 2);
        assert_eq!(users, u32::MAX / 2);
        let next = next.unwrap();
        assert!(next > month / 2 && next <= month, "{next:?}");
        assert_eq!(at(&mut levels, month), (u32::MAX, None));
    }

    #[test]
    fn many_stages_are_walked_forward_once() {
        const STAGES: u32 = 100_000;
        let stages: Vec<(u32, Duration)> = (0..STAGES).map(|i| ((i + 1) % 2, ms(1))).collect();
        let mut levels = ramp(0, &stages);
        for i in 0..STAGES {
            let end = ms(u64::from(i) + 1);
            let (users, next) = at(&mut levels, end);
            assert_eq!(users, (i + 1) % 2, "at the end of stage {i}");
            let left = if i + 1 < STAGES {
                Some(end + ms(1))
            } else {
                None
            };
            assert_eq!(next, left, "at the end of stage {i}");
        }
    }
}
