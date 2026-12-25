//! Tokio as core's clock and spawner.

use std::time::{Duration, Instant};

use vush_core::runner::{Spawn, Timer};

/// Tokio for core's runner and schedulers: the [`Timer`] they read and sleep
/// on, and the [`Spawn`] that starts their tasks.
///
/// Its clock is tokio's (`tokio::time`), so a paused test clock moves it. It
/// is the clock [`Executor`](crate::Executor) reads, so a deadline set on it
/// is one the executor keeps to. Its sleeps and `spawn` must run inside a
/// Tokio runtime, as `send` must.
///
/// Tokio's timer rounds a deadline up to its next millisecond, one that has
/// passed too, so a wait that is over as it starts doesn't use the timer: a
/// deadline that has been reached, or a zero `duration`, completes at once.
/// Such a wait still spends from the task's cooperative budget, so a loop of
/// them yields to the runtime once the budget is spent.
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokio;

impl Timer for Tokio {
    async fn sleep(&self, duration: Duration) {
        match self.now().checked_add(duration) {
            Some(deadline) => self.sleep_until(deadline).await,
            // Past what the clock can hold, which tokio's own `sleep` takes.
            None => tokio::time::sleep(duration).await,
        }
    }

    async fn sleep_until(&self, deadline: Instant) {
        if deadline <= self.now() {
            tokio::task::consume_budget().await;
        } else {
            tokio::time::sleep_until(deadline.into()).await;
        }
    }

    fn now(&self) -> Instant {
        tokio::time::Instant::now().into_std()
    }
}

impl Spawn for Tokio {
    /// Spawns `task` with `tokio::spawn` and drops the handle, so it runs on
    /// its own.
    fn spawn<F>(&self, task: F)
    where
        F: Future<Output = ()> + Send + 'static,
    {
        tokio::spawn(task);
    }
}

#[cfg(test)]
mod tests {
    use std::pin::pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Waker};

    use super::*;

    /// Polls `future` once, and gives what that poll returned.
    fn first_poll<F: Future>(future: F) -> Poll<F::Output> {
        pin!(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    /// Moves a paused clock to half a millisecond past one of tokio's timer
    /// ticks. On a tick, rounding a deadline up to the next one costs nothing.
    async fn between_ticks() {
        tokio::time::advance(Duration::from_micros(10_500)).await;
    }

    #[tokio::test(start_paused = true)]
    async fn a_passed_deadline_completes_at_once() {
        between_ticks().await;
        let now = Tokio.now();
        let deadline = now - Duration::from_micros(100);

        assert_eq!(first_poll(Tokio.sleep_until(deadline)), Poll::Ready(()));
        assert_eq!(Tokio.now(), now);
    }

    #[tokio::test(start_paused = true)]
    async fn a_zero_sleep_completes_at_once() {
        between_ticks().await;
        let now = Tokio.now();

        assert_eq!(first_poll(Tokio.sleep(Duration::ZERO)), Poll::Ready(()));
        assert_eq!(Tokio.now(), now);
    }

    /// Tokio's timer rounds a deadline up to its next millisecond.
    #[tokio::test(start_paused = true)]
    async fn a_deadline_ahead_is_waited_for() {
        let tick = Duration::from_millis(1);
        let wait = Duration::from_micros(5_100);

        let start = Tokio.now();
        Tokio.sleep_until(start + wait).await;
        let waited = Tokio.now() - start;
        assert!((wait..=wait + tick).contains(&waited), "{waited:?}");

        let start = Tokio.now();
        Tokio.sleep(wait).await;
        let waited = Tokio.now() - start;
        assert!((wait..=wait + tick).contains(&waited), "{waited:?}");
    }

    /// A loop of waits that are all over still lets other tasks run.
    #[tokio::test]
    async fn passed_deadlines_in_a_loop_yield() {
        let ran = Arc::new(AtomicBool::new(false));
        let flag = ran.clone();
        tokio::spawn(async move { flag.store(true, Ordering::SeqCst) });

        let deadline = Tokio.now();
        let mut waits = 0;
        while !ran.load(Ordering::SeqCst) && waits < 100_000 {
            Tokio.sleep_until(deadline).await;
            waits += 1;
        }
        assert!(ran.load(Ordering::SeqCst), "no other task ran");
    }
}
