//! A runner for one scenario's steps.

use std::fmt;
use std::sync::Arc;

use super::build::{RunnerError, StepTable, build};
use crate::plan::{Scenario, WorkloadPlan};

/// One scenario of a plan, with its steps numbered and checked, ready to
/// run. It is read-only, so many users can share it.
pub struct ScenarioRunner {
    plan: Arc<WorkloadPlan>,
    index: usize,
    table: StepTable,
}

impl ScenarioRunner {
    /// Builds a runner for scenario `scenario` of `plan`. It refuses what
    /// can't run yet before any traffic is sent.
    pub fn new(plan: Arc<WorkloadPlan>, scenario: usize) -> Result<Self, RunnerError> {
        let found = plan
            .scenarios()
            .get(scenario)
            .ok_or(RunnerError::NoScenario)?;
        let table = build(found, scenario, plan.base_url())?;
        Ok(Self {
            plan,
            index: scenario,
            table,
        })
    }

    /// The plan this runner reads.
    pub fn plan(&self) -> &WorkloadPlan {
        &self.plan
    }

    /// The scenario this runner runs.
    pub fn scenario(&self) -> &Scenario {
        self.plan
            .scenarios()
            .get(self.index)
            .expect("`new` checked that the plan has this scenario")
    }
}

impl fmt::Debug for ScenarioRunner {
    /// Shows the scenario's index and how many steps were numbered, never
    /// the plan.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ScenarioRunner")
            .field("scenario", &self.index)
            .field("steps", &self.table.len())
            .finish()
    }
}
