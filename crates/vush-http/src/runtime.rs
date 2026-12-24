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
#[derive(Debug, Clone, Copy, Default)]
pub struct Tokio;

impl Timer for Tokio {
    async fn sleep(&self, duration: Duration) {
        tokio::time::sleep(duration).await;
    }

    async fn sleep_until(&self, deadline: Instant) {
        tokio::time::sleep_until(deadline.into()).await;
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
