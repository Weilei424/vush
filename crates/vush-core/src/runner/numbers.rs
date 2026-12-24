//! The user numbers of a scenario.

use std::collections::BTreeSet;
use std::num::NonZeroU32;

use super::build::RunnerError;
use crate::plan::WorkloadPlan;

/// The user numbers of one scenario, one table for each.
///
/// Users are numbered across a run in blocks by scenario order, each block
/// the size of its scenario's peak user count, and a new user takes the lowest
/// free number in its block. The table's memory follows the users that
/// existed, not the size of the block.
#[derive(Debug)]
pub struct UserNumbers {
    /// The block's first number.
    first: u32,
    /// How many numbers the block holds.
    size: u32,
    /// The lowest number never handed out. It is wider than a number so that
    /// it can move past a block that ends at `u32::MAX`.
    next: u64,
    /// The numbers handed out and given back since.
    free: BTreeSet<u32>,
}

impl UserNumbers {
    /// The table of the scenario at index `scenario` of `plan`, with every
    /// number of its block free. The block's first number was worked out when
    /// the plan was built, so building a table doesn't look at the scenarios
    /// before it.
    pub fn new(plan: &WorkloadPlan, scenario: usize) -> Result<Self, RunnerError> {
        let own = plan
            .scenarios()
            .get(scenario)
            .ok_or(RunnerError::NoScenario)?;
        let first = plan
            .first_user_number(scenario)
            .ok_or(RunnerError::NoScenario)?;
        Ok(Self {
            first,
            size: own.load.peak_users(),
            next: u64::from(first),
            free: BTreeSet::new(),
        })
    }

    /// Hands out the lowest free number of the block, or `None` when every
    /// number is taken.
    pub fn take(&mut self) -> Option<NonZeroU32> {
        self.take_first(self.size)
    }

    /// Hands out the lowest free number among the block's first `count`, or
    /// `None` when those are all taken. A `count` past the block's size acts as
    /// the size.
    ///
    /// The bound is on which numbers can be handed out, not on how many are
    /// held: a number held past it doesn't count against it. It costs O(log n)
    /// as [`take`](Self::take) does, and the table's memory still follows the
    /// users that existed.
    pub fn take_first(&mut self, count: u32) -> Option<NonZeroU32> {
        let bound = u64::from(self.first) + u64::from(count.min(self.size));
        // Every number given back is below `next`, so the first of them, if
        // there is one, is the lowest free number.
        let number = match self.free.first() {
            Some(&number) if u64::from(number) < bound => {
                self.free.pop_first();
                number
            }
            None if self.next < bound => {
                let number = u32::try_from(self.next).expect(
                    "WorkloadPlan::new keeps every block's last number \
                     within u32::MAX",
                );
                self.next += 1;
                number
            }
            _ => return None,
        };
        Some(NonZeroU32::new(number).expect("a block starts at 1 or later"))
    }

    /// Frees `id` for a later [`take`](Self::take). A number this table hasn't
    /// handed out, or that is free already, changes nothing.
    ///
    /// Only the user that holds a number gives it back, once, after that user
    /// is gone. The table can't tell a late give-back from a right one: giving
    /// back a number that has since been handed out again frees it for a second
    /// user.
    pub fn give_back(&mut self, id: NonZeroU32) {
        let id = id.get();
        if id >= self.first && u64::from(id) < self.next {
            self.free.insert(id);
        }
    }
}
