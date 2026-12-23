//! Load models: how a scenario's work is generated over time.

use std::num::{NonZeroU32, NonZeroU64};
use std::time::Duration;

use super::value::Rate;

/// How a scenario generates load. The three models are distinct.
#[derive(Debug, Clone, PartialEq)]
pub enum LoadModel {
    /// A set of virtual users, each looping over the steps.
    ClosedVus(ClosedVusLoad),
    /// Iterations start at a rate, whatever the users are doing.
    IterationRate {
        schedule: RateSchedule,
        max_vus: NonZeroU32,
        queue: QueuePolicy,
    },
    /// Physical HTTP request starts are paced at a rate.
    RequestRate {
        schedule: RateSchedule,
        /// The users generating the requests.
        vus: NonZeroU32,
    },
}

impl LoadModel {
    /// The most users the model can have at once.
    pub fn peak_users(&self) -> u32 {
        match self {
            Self::ClosedVus(ClosedVusLoad::Fixed { vus, .. }) => vus.get(),
            Self::ClosedVus(ClosedVusLoad::Ramping { start, stages }) => {
                stages.iter().fold(*start, |peak, stage| peak.max(stage.to))
            }
            Self::IterationRate { max_vus, .. } => max_vus.get(),
            Self::RequestRate { vus, .. } => vus.get(),
        }
    }
}

/// A closed-model load: the number of users is set, not the rate.
#[derive(Debug, Clone, PartialEq)]
pub enum ClosedVusLoad {
    Fixed {
        vus: NonZeroU32,
        stop: ClosedStop,
    },
    Ramping {
        /// The user count at time zero.
        start: u32,
        stages: Vec<Stage<u32>>,
    },
}

/// When a fixed closed-model load stops.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ClosedStop {
    Duration(Duration),
    /// Iterations each user runs before stopping.
    IterationsPerVu(NonZeroU64),
}

/// A rate over time, for the iteration-rate and request-rate models.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum RateSchedule {
    Fixed {
        rate: Rate,
        duration: Duration,
    },
    Ramping {
        /// The rate at time zero.
        start: Rate,
        stages: Vec<Stage<Rate>>,
    },
}

/// One ramp stage: move to `to` over `over`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stage<T> {
    pub to: T,
    pub over: Duration,
}

/// The bounded queue of iteration arrivals that no user has picked up yet.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QueuePolicy {
    /// A full queue drops the newest arrival.
    pub capacity: NonZeroU32,
    /// Work waiting longer than this expires and never runs late.
    pub max_wait: Duration,
}

impl Default for QueuePolicy {
    fn default() -> Self {
        Self {
            capacity: NonZeroU32::new(1000).expect("1000 is not zero"),
            max_wait: Duration::from_secs(1),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queue_policy_default_matches_schema() {
        assert_eq!(
            QueuePolicy::default(),
            QueuePolicy {
                capacity: NonZeroU32::new(1000).unwrap(),
                max_wait: Duration::from_secs(1)
            }
        );
    }

    fn non_zero(n: u32) -> NonZeroU32 {
        NonZeroU32::new(n).unwrap()
    }

    fn ramp(start: u32, to: &[u32]) -> LoadModel {
        LoadModel::ClosedVus(ClosedVusLoad::Ramping {
            start,
            stages: to
                .iter()
                .map(|&to| Stage {
                    to,
                    over: Duration::from_secs(1),
                })
                .collect(),
        })
    }

    #[test]
    fn each_model_has_a_peak() {
        let schedule = RateSchedule::Fixed {
            rate: "1/s".parse().unwrap(),
            duration: Duration::from_secs(1),
        };
        let fixed = LoadModel::ClosedVus(ClosedVusLoad::Fixed {
            vus: non_zero(7),
            stop: ClosedStop::Duration(Duration::from_secs(1)),
        });
        let arrivals = LoadModel::IterationRate {
            schedule: schedule.clone(),
            max_vus: non_zero(3),
            queue: QueuePolicy::default(),
        };
        let paced = LoadModel::RequestRate {
            schedule,
            vus: non_zero(4),
        };
        assert_eq!(fixed.peak_users(), 7);
        assert_eq!(ramp(1, &[5, 0]).peak_users(), 5);
        assert_eq!(arrivals.peak_users(), 3);
        assert_eq!(paced.peak_users(), 4);
    }

    #[test]
    fn a_ramps_start_can_be_its_peak() {
        assert_eq!(ramp(10, &[5, 0]).peak_users(), 10);
    }
}
