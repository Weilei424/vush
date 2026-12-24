//! User numbers: blocks by scenario order, the lowest free number first.

use vush_core::plan::{QueuePolicy, RateSchedule, Stage};

use super::*;

fn n(number: u32) -> NonZeroU32 {
    NonZeroU32::new(number).unwrap()
}

fn fixed(vus: u32) -> LoadModel {
    LoadModel::ClosedVus(ClosedVusLoad::Fixed {
        vus: n(vus),
        stop: ClosedStop::IterationsPerVu(NonZeroU64::MIN),
    })
}

/// A plan with one scenario per load, in order.
fn loads(loads: Vec<LoadModel>) -> Arc<WorkloadPlan> {
    let scenarios = loads
        .into_iter()
        .enumerate()
        .map(|(index, load)| Scenario {
            name: format!("s{index}"),
            load,
            ..scenario(vec![get("/a")])
        })
        .collect();
    plan(None, scenarios)
}

fn table(plan: &WorkloadPlan, scenario: usize) -> UserNumbers {
    UserNumbers::new(plan, scenario).unwrap()
}

#[test]
fn each_scenario_numbers_its_users_in_its_own_block() {
    let schedule = RateSchedule::Fixed {
        rate: "1/s".parse().unwrap(),
        duration: Duration::from_secs(1),
    };
    let ramp = [5, 0]
        .map(|to| Stage {
            to,
            over: Duration::from_secs(1),
        })
        .to_vec();
    let plan = loads(vec![
        fixed(2),
        LoadModel::ClosedVus(ClosedVusLoad::Ramping {
            start: 1,
            stages: ramp,
        }),
        LoadModel::IterationRate {
            schedule: schedule.clone(),
            max_vus: n(3),
            queue: QueuePolicy::default(),
        },
        LoadModel::RequestRate {
            schedule,
            vus: n(2),
        },
    ]);
    let all = |scenario| {
        let mut table = table(&plan, scenario);
        std::iter::from_fn(|| table.take()).collect::<Vec<_>>()
    };

    assert_eq!(all(0), vec![n(1), n(2)]);
    assert_eq!(all(1), vec![n(3), n(4), n(5), n(6), n(7)]);
    assert_eq!(all(2), vec![n(8), n(9), n(10)]);
    assert_eq!(all(3), vec![n(11), n(12)]);
}

#[test]
fn the_lowest_free_number_comes_back_first() {
    let mut t = table(&loads(vec![fixed(4)]), 0);
    assert_eq!(
        (t.take(), t.take(), t.take()),
        (Some(n(1)), Some(n(2)), Some(n(3)))
    );
    t.give_back(n(2));
    t.give_back(n(1));

    assert_eq!(
        (t.take(), t.take(), t.take()),
        (Some(n(1)), Some(n(2)), Some(n(4)))
    );
}

#[test]
fn a_full_block_has_no_number_until_one_is_given_back() {
    let mut t = table(&loads(vec![fixed(2)]), 0);
    assert_eq!((t.take(), t.take()), (Some(n(1)), Some(n(2))));
    assert_eq!(t.take(), None);
    t.give_back(n(1));

    assert_eq!(t.take(), Some(n(1)));
    assert_eq!(t.take(), None);
}

#[test]
fn a_number_never_handed_out_isnt_handed_out_twice() {
    let mut t = table(&loads(vec![fixed(2)]), 0);
    assert_eq!(t.take(), Some(n(1)));
    t.give_back(n(2));

    assert_eq!(t.take(), Some(n(2)));
    assert_eq!(t.take(), None);
}

#[test]
fn a_number_given_back_twice_is_handed_out_once() {
    let mut t = table(&loads(vec![fixed(2)]), 0);
    assert_eq!((t.take(), t.take()), (Some(n(1)), Some(n(2))));
    t.give_back(n(1));
    t.give_back(n(1));

    assert_eq!(t.take(), Some(n(1)));
    assert_eq!(t.take(), None);
}

#[test]
fn a_number_outside_the_block_changes_nothing() {
    let mut t = table(&loads(vec![fixed(2), fixed(5)]), 1);
    for outside in [1, 2, 8] {
        t.give_back(n(outside));
    }

    assert_eq!(t.take(), Some(n(3)));
}

#[test]
fn the_last_number_fits_without_allocating_the_block() {
    let plan = loads(vec![fixed(u32::MAX - 1), fixed(1)]);
    let mut last = table(&plan, 1);
    assert_eq!(last.take(), Some(n(u32::MAX)));
    assert_eq!(last.take(), None);

    assert_eq!(table(&plan, 0).take(), Some(n(1)));
}

#[test]
fn a_missing_scenario_has_no_numbers() {
    let plan = loads(vec![fixed(1)]);

    assert!(matches!(
        UserNumbers::new(&plan, 1),
        Err(RunnerError::NoScenario)
    ));
}

#[test]
fn take_first_keeps_to_the_blocks_first_numbers() {
    let plan = loads(vec![fixed(2), fixed(5)]);
    let mut numbers = table(&plan, 1);
    assert_eq!(numbers.take_first(2), Some(n(3)));
    assert_eq!(numbers.take_first(2), Some(n(4)));
    assert_eq!(numbers.take_first(2), None);
    numbers.give_back(n(3));
    assert_eq!(numbers.take_first(1), Some(n(3)));
    assert_eq!(numbers.take_first(0), None);
    let rest: Vec<_> = (0..4).map(|_| numbers.take_first(100)).collect();
    assert_eq!(rest, [Some(n(5)), Some(n(6)), Some(n(7)), None]);
}

#[test]
fn take_first_skips_a_held_number_below_its_bound() {
    let plan = loads(vec![fixed(2), fixed(5)]);
    let mut numbers = table(&plan, 1);
    let first: Vec<_> = (0..3).map(|_| numbers.take_first(3)).collect();
    assert_eq!(first, [Some(n(3)), Some(n(4)), Some(n(5))]);
    numbers.give_back(n(4));
    assert_eq!(numbers.take_first(1), None);
    assert_eq!(numbers.take_first(2), Some(n(4)));
}
