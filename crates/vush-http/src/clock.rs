//! The clocks vush-http reads.
//!
//! A hop's deadline and timings are on tokio's clock ([`now`], [`since`]),
//! read on the hop's runtime, as its timers are. The deadline comes from
//! core as it is, an instant on the clock of the timer core runs the
//! executor with, and `send` caps it at 30 days after the hop's start. So
//! that timer must read tokio's clock too, as [`now`] does; std's clock
//! would put the two apart on a runtime whose clock a test paused. A
//! connect's setup times and a connection's write-stall limit are on tokio's
//! clock too, read on the runtime the connect runs on, that of the hop that
//! started it, as their timers are. So a test that pauses a runtime's clock
//! moves each read with its timers. A pool's idle times are on std's clock
//! ([`pool_now`]): a pool can serve hops on several runtimes, and a clock
//! paused on one of them would otherwise age or freshen connections the
//! others return. Outside a runtime whose clock a test paused, tokio's clock
//! is std's, so the two agree.

use std::time::{Duration, Instant};

/// Now, on tokio's clock.
pub(crate) fn now() -> Instant {
    tokio::time::Instant::now().into_std()
}

/// Now, for a pool's idle times: on std's clock, which every runtime shares.
pub(crate) fn pool_now() -> Instant {
    Instant::now()
}

/// The time from `start` to now, on tokio's clock, or zero if `start` is
/// later. `Instant::elapsed` reads std's clock, which a paused clock doesn't
/// move.
pub(crate) fn since(start: Instant) -> Duration {
    now().saturating_duration_since(start)
}

#[cfg(test)]
pub(crate) use frozen::Frozen;

#[cfg(test)]
mod frozen {
    use std::io::Write as _;
    use std::sync::mpsc::{self, RecvTimeoutError};
    use std::time::Duration;

    use tokio::runtime::{Handle, RuntimeFlavor};

    /// How long a test may hold the clock frozen, in real time, before its
    /// watchdog aborts the test process.
    const WATCHDOG: Duration = Duration::from_secs(60);

    /// Holds a paused clock still for a test on a `current_thread` runtime
    /// started paused, from [`Frozen::new`] until it drops.
    ///
    /// A paused clock moves on by itself: whenever the runtime has no task
    /// ready, tokio advances it to the next timer, even while loopback I/O
    /// is still on its way, so a deadline could still beat the I/O. A
    /// blocking task stops that (tokio's "Preventing auto-advance"), and a
    /// `Frozen` keeps one running, so the clock moves only with
    /// `tokio::time::advance`. The test advances only once it has seen what
    /// must come first.
    ///
    /// Timers then fire only on an advance, so a `tokio::time::timeout`
    /// guard can't end a hang. The blocking task is the watchdog instead: if
    /// the `Frozen` is still alive after [`WATCHDOG`] of real time, it names
    /// the test's thread on stderr and aborts the process, so a hang fails
    /// the run rather than stalls it.
    pub(crate) struct Frozen {
        _release: mpsc::Sender<()>,
    }

    impl Frozen {
        /// Starts the blocking task. Call it first in the test.
        pub(crate) fn new() -> Self {
            assert_eq!(
                Handle::current().runtime_flavor(),
                RuntimeFlavor::CurrentThread,
                "only a current_thread runtime's clock can be frozen"
            );
            let test = std::thread::current()
                .name()
                .unwrap_or("an unnamed thread")
                .to_owned();
            let (release, released) = mpsc::channel::<()>();
            tokio::task::spawn_blocking(move || {
                // The sender drops with the `Frozen`, which ends the wait.
                if released.recv_timeout(WATCHDOG) == Err(RecvTimeoutError::Timeout) {
                    // Straight to stderr: the test harness keeps what
                    // `eprintln!` prints, and the abort would lose it.
                    let _ = writeln!(
                        std::io::stderr(),
                        "{test}: the clock was still frozen after {WATCHDOG:?} of real \
                         time, so the test hangs; aborting"
                    );
                    std::process::abort();
                }
            });
            Self { _release: release }
        }
    }
}
