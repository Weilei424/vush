//! A user: its number, its count of iterations and its own state.

use std::fmt;
use std::num::NonZeroU32;

use super::inputs::{Iteration, Scopes, UserState, Vu};
use super::report::{IterationEnd, StepSink};
use super::scenario::ScenarioRunner;
use super::step::Timer;
use crate::protocol::http::HttpExecutor;

/// What the users of one scenario share. `executor`, the users' sessions and
/// `timer` follow the rules for the caller that
/// [`ScenarioRunner::run_iteration`] gives.
pub struct Shared<'a, E: HttpExecutor, T: Timer> {
    /// The runner of the users' scenario.
    pub runner: &'a ScenarioRunner,
    /// The scenario's executor.
    pub executor: &'a E,
    /// The clock the executor reads.
    pub timer: &'a T,
    /// The values shared between users.
    pub scopes: Scopes<'a>,
}

/// One virtual user: its number (`vu.id`), how many iterations it has started
/// (`vu.iteration`) and its [`UserState`]. It runs one iteration at a time.
pub struct User<S> {
    id: NonZeroU32,
    iterations: u64,
    state: UserState<S>,
}

impl<S> User<S> {
    /// A user numbered `id` that has started no iteration and has no
    /// variables. `session` is its own, from `HttpExecutor::new_session`.
    pub fn new(id: NonZeroU32, session: S) -> Self {
        User {
            id,
            iterations: 0,
            state: UserState::new(session),
        }
    }

    /// The user's number.
    pub fn id(&self) -> NonZeroU32 {
        self.id
    }

    /// How many iterations the user has started.
    pub fn iterations(&self) -> u64 {
        self.iterations
    }

    /// The user's session and variables.
    pub fn state(&self) -> &UserState<S> {
        &self.state
    }

    /// Runs the user's next iteration of the scenario's `steps`, and gives
    /// how it ended, as [`ScenarioRunner::run_iteration`] does.
    ///
    /// The count goes up as the iteration starts, so failed and cancelled
    /// iterations count. It stops at `u64::MAX`. `&mut self` means a user
    /// runs one iteration at a time, and nothing between iterations touches
    /// its state (`persist`). Cancelling follows the runner's rule.
    pub async fn run_iteration<E: HttpExecutor<Session = S>, T: Timer, K: StepSink>(
        &mut self,
        shared: &Shared<'_, E, T>,
        sink: &mut K,
    ) -> IterationEnd {
        let vu = self.start_iteration();
        self.run_numbered(vu, shared, sink).await
    }

    /// Counts an iteration as started, and gives the numbers it runs as.
    fn start_iteration(&mut self) -> Vu {
        let vu = Vu {
            id: self.id,
            iteration: self.iterations,
        };
        self.iterations = self.iterations.saturating_add(1);
        vu
    }

    /// Runs the iteration that [`start_iteration`](Self::start_iteration)
    /// numbered `vu`.
    async fn run_numbered<E: HttpExecutor<Session = S>, T: Timer, K: StepSink>(
        &mut self,
        vu: Vu,
        shared: &Shared<'_, E, T>,
        sink: &mut K,
    ) -> IterationEnd {
        let iteration = Iteration {
            vu,
            user: &mut self.state,
            scopes: shared.scopes,
        };
        shared
            .runner
            .run_iteration(shared.executor, shared.timer, iteration, sink)
            .await
    }
}

/// Shows the number and the count, and never the state: a session holds
/// cookies and variables hold values.
impl<S> fmt::Debug for User<S> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("User")
            .field("id", &self.id)
            .field("iterations", &self.iterations)
            .finish()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_count_stops_at_u64_max() {
        let mut user = User::new(NonZeroU32::MIN, ());
        user.iterations = u64::MAX - 1;
        assert_eq!(user.start_iteration().iteration, u64::MAX - 1);
        assert_eq!(user.start_iteration().iteration, u64::MAX);
        assert_eq!(user.start_iteration().iteration, u64::MAX);
        assert_eq!(user.iterations(), u64::MAX);
    }
}
