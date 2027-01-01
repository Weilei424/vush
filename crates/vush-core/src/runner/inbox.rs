//! The inbox that a scheduler's run and its users' tasks share: the users'
//! news, and the waker of the run's latest poll, behind one lock.
//!
//! No waker is cloned, woken or dropped while the lock is held. A waker's own
//! code can end a user's task, as a runtime's waker can free a task as its
//! last copy drops, and the task's guard takes the lock to post its end. So
//! each method here makes its copy of a waker before it takes the lock, or
//! takes a waker out under the lock and wakes or drops it after.

use std::future::poll_fn;
use std::mem;
use std::num::NonZeroU32;
use std::pin::pin;
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::task::{Poll, Waker};

/// The users' news since the run last looked, and the run's waker.
pub(super) struct Inbox<T>(Mutex<Held<T>>);

struct Held<T> {
    /// The news, in the order it was posted.
    list: Vec<T>,
    /// The waker of the run's latest poll, while it waits.
    waker: Option<Waker>,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Inbox(Mutex::new(Held {
            list: Vec::new(),
            waker: None,
        }))
    }
}

impl<T> Inbox<T> {
    /// The inbox, also after a thread panicked holding it: every change to
    /// it is a single push, swap or take.
    fn lock(&self) -> MutexGuard<'_, Held<T>> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Posts `news`, and wakes the run, outside the lock.
    pub(super) fn post(&self, news: T) {
        let waker = {
            let mut held = self.lock();
            held.list.push(news);
            held.waker.take()
        };
        if let Some(waker) = waker {
            waker.wake();
        }
    }

    /// Takes the news: swaps the inbox's list for `list`, which the caller
    /// has emptied, so the inbox keeps its room.
    pub(super) fn swap(&self, list: &mut Vec<T>) {
        mem::swap(list, &mut self.lock().list);
    }

    /// Drops the run's waker, outside the lock, once nothing polls the run
    /// any more.
    pub(super) fn drop_waker(&self) {
        let waker = self.lock().waker.take();
        drop(waker);
    }

    /// Waits until the inbox holds news, or until `sleep` completes when
    /// there is one. Each poll leaves its own waker for the users, so news
    /// never wakes a waker from an earlier poll.
    ///
    /// The waker is copied, and the one it replaces dropped, outside the
    /// lock. The check for news and the store of the new waker share one
    /// hold of the lock, so no news falls between them.
    pub(super) async fn wait<F: Future<Output = ()>>(&self, sleep: Option<F>) {
        let mut sleep = pin!(sleep);
        poll_fn(|context| {
            let fresh = context.waker().clone();
            let old = {
                let mut held = self.lock();
                if !held.list.is_empty() {
                    return Poll::Ready(());
                }
                held.waker.replace(fresh)
            };
            drop(old);
            match sleep.as_mut().as_pin_mut() {
                Some(sleep) => sleep.poll(context),
                None => Poll::Pending,
            }
        })
        .await;
    }
}

/// How one user's task ended, as far as it got.
#[derive(Clone, Copy)]
pub(super) struct Ending {
    /// The user's number.
    pub(super) id: NonZeroU32,
    /// Whether the task returned: the user's hooks and its iterations, as
    /// far as it runs them. The user's session and sinks drop after it is
    /// set.
    pub(super) returned: bool,
    /// Whether the user's `vu_setup` failed, set as the hook ends.
    pub(super) setup_failed: bool,
    /// Whether the user's `vu_teardown` failed, set as the hook ends.
    pub(super) teardown_failed: bool,
}

impl Ending {
    /// The ending of user `id`'s task before it has got anywhere.
    pub(super) fn new(id: NonZeroU32) -> Self {
        Ending {
            id,
            returned: false,
            setup_failed: false,
            teardown_failed: false,
        }
    }
}
