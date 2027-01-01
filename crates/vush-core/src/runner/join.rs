//! The join: futures of one type, run side by side inside one future, each
//! with a waker of its own, so a wake polls only the futures that woke.
//!
//! A poll of the join polls only the futures queued as it began, each at
//! most once, in the order they woke. A wake during the poll queues its
//! future for the next poll, unless it is queued already. The poll ends right
//! after a future that woke itself during its own poll, so a yield is never
//! undone. A hook yields before a step once the steps it has started are a
//! positive multiple of 16, so one of exactly 16 steps never yields, and a
//! closed scheduler yields after every 1,024 starts. Both yield by waking
//! themselves. A join that drained its
//! queue would poll a yielding future again at once.
//!
//! The join alone doesn't bound how much one poll of the run does. A woken
//! future that ends its poll without waking itself lets the poll go on, so
//! one poll can hold about one batch per woken scenario. The run's bound of
//! 1,024 starts a poll comes from the stop after a self-wake together with
//! the count of starts the run's schedulers share: each yields before a start
//! once that count reaches 1,024, and the coordinator sets it to 0 as each of
//! its polls begins.
//!
//! When it stops, the join returns `Pending` without waking its caller: the
//! wake that queued the future again already woke the caller's waker, which
//! the join stored as the poll began. Every wake that queues a future wakes
//! the stored waker, so none is lost.
//!
//! No waker is cloned, woken or dropped while the queue is held. A waker's
//! own code can wake one of the join's futures, and so take the queue: a
//! runtime's waker, for one, can run code as its last copy drops. So the
//! queue keeps the caller's waker behind an `Arc`, which a future's wake
//! copies under the lock and wakes after it, and a poll that brings a new
//! waker drops the old one after letting the queue go.
//!
//! Only the join owns the queue. Each future's waker points at it weakly,
//! so a caller's waker that holds one of them makes no cycle, and the
//! caller's waker drops with the join, or later while wakes on other
//! threads hold the queue. Each wake that reaches the queue holds it until
//! it returns, and queues its future and wakes the caller's waker as usual,
//! so wakes that overlap the join's drop keep the queue until the last of
//! them returns. A wake that begins after the queue is gone does nothing.

use std::collections::VecDeque;
use std::mem;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::task::{Context, Poll, Wake, Waker};

/// Futures of one type, run side by side inside one future, each with a
/// waker of its own.
pub(super) struct Join<F: Future> {
    /// Each future, boxed and pinned until it ends.
    futures: Vec<Option<Pin<Box<F>>>>,
    /// Each future's output, once it has ended.
    outputs: Vec<Option<F::Output>>,
    /// How many futures have not ended.
    left: usize,
    /// Each future's own waker, built once.
    wakers: Vec<Waker>,
    /// The futures that woke, which every waker shares.
    woken: Arc<Woken>,
}

/// The join never pins its outputs, and its futures are boxed, so moving it
/// moves none of them.
impl<F: Future> Unpin for Join<F> {}

impl<F: Future> Join<F> {
    /// A join of `futures`, every one of them queued, in order, for the
    /// first poll.
    pub(super) fn new(futures: impl IntoIterator<Item = F>) -> Self {
        let futures: Vec<_> = futures
            .into_iter()
            .map(|future| Some(Box::pin(future)))
            .collect();
        let count = futures.len();
        let woken = Arc::new(Woken(Mutex::new(Queue {
            order: (0..count).collect(),
            queued: vec![true; count],
            parent: Arc::new(Waker::noop().clone()),
        })));
        let wakers = (0..count)
            .map(|index| {
                Waker::from(Arc::new(Slot {
                    index,
                    woken: Arc::downgrade(&woken),
                }))
            })
            .collect();
        Self {
            futures,
            outputs: (0..count).map(|_| None).collect(),
            left: count,
            wakers,
            woken,
        }
    }
}

impl<F: Future> Future for Join<F> {
    /// Each future's output, in the order `new` was given them.
    type Output = Vec<F::Output>;

    /// Polls, in the order they woke, the futures queued as the poll began,
    /// each at most once, and stops after one that woke again during its
    /// poll (see the module doc).
    fn poll(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<Self::Output> {
        let join = &mut *self;
        let turns = join.woken.turns(context.waker());
        for _ in 0..turns {
            // Only the join takes from the queue, so it holds `turns` at least.
            let Some(index) = join.woken.pop() else {
                break;
            };
            let Some(future) = join.futures[index].as_mut() else {
                continue;
            };
            match future
                .as_mut()
                .poll(&mut Context::from_waker(&join.wakers[index]))
            {
                Poll::Ready(output) => {
                    join.futures[index] = None;
                    join.outputs[index] = Some(output);
                    join.left -= 1;
                }
                Poll::Pending if join.woken.lock().queued[index] => return Poll::Pending,
                Poll::Pending => {}
            }
        }
        if join.left > 0 {
            return Poll::Pending;
        }
        Poll::Ready(join.outputs.iter_mut().filter_map(Option::take).collect())
    }
}

/// The futures that woke, and the waker to tell, which the join and every
/// future's waker share.
struct Woken(Mutex<Queue>);

/// What `Woken` guards.
struct Queue {
    /// The index of each future that woke, in the order they woke, once each.
    order: VecDeque<usize>,
    /// Whether each future's index is in `order`.
    queued: Vec<bool>,
    /// The waker of the join's latest poll. The `Arc` lets a wake copy it
    /// under the lock without running the waker's own code there.
    parent: Arc<Waker>,
}

impl Woken {
    /// The queue, also after a panic while it was held: every change to it
    /// leaves it whole.
    fn lock(&self) -> MutexGuard<'_, Queue> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Makes `waker` the one every later wake tells, and gives how many
    /// futures are queued then. A waker that wakes the same task as the one
    /// stored is kept. A new one is copied, and the old one dropped, outside
    /// the lock. A wake between the two locks tells the old waker, and the
    /// future it queues is counted, since the count is read after the new
    /// waker is stored.
    fn turns(&self, waker: &Waker) -> usize {
        {
            let queue = self.lock();
            if queue.parent.will_wake(waker) {
                return queue.order.len();
            }
        }
        let fresh = Arc::new(waker.clone());
        let (old, turns) = {
            let mut queue = self.lock();
            let old = mem::replace(&mut queue.parent, fresh);
            (old, queue.order.len())
        };
        drop(old);
        turns
    }

    /// Takes the index of the future that woke first, if any.
    fn pop(&self) -> Option<usize> {
        let mut queue = self.lock();
        let index = queue.order.pop_front()?;
        queue.queued[index] = false;
        Some(index)
    }
}

/// One future's waker: it queues the future's index.
struct Slot {
    /// The future's place in the join.
    index: usize,
    /// The queue it goes on. Only the join owns it: the waker the queue
    /// keeps can hold a future's waker, and an owning one would make a
    /// cycle that keeps both after the join drops.
    woken: Weak<Woken>,
}

impl Wake for Slot {
    fn wake(self: Arc<Self>) {
        self.wake_by_ref();
    }

    /// Queues the future unless it is queued already, and only then wakes
    /// the join's latest waker, after the lock is let go. Its copy is the
    /// `Arc`'s, so neither the copy nor its drop runs the waker's code under
    /// the lock. Its upgraded `Arc` keeps the queue while it runs, so a wake
    /// that reaches the queue as the join drops still queues the future and
    /// wakes the caller's waker. The queue drops as the last such wake
    /// returns, and a wake that starts after that does nothing.
    fn wake_by_ref(self: &Arc<Self>) {
        let Some(woken) = self.woken.upgrade() else {
            return;
        };
        let parent = {
            let mut queue = woken.lock();
            if queue.queued[self.index] {
                return;
            }
            queue.queued[self.index] = true;
            queue.order.push_back(self.index);
            Arc::clone(&queue.parent)
        };
        parent.wake_by_ref();
    }
}

#[cfg(test)]
mod tests {
    use std::future::poll_fn;
    use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
    use std::sync::mpsc;
    use std::thread;
    use std::time::Duration;

    use super::*;
    use crate::runner::walk::Yield;

    /// What a test and one of its probes share.
    #[derive(Default)]
    struct Seen {
        /// How many times the probe was polled.
        polls: AtomicU32,
        /// Whether the probe is ready on its next poll.
        ready: AtomicBool,
        /// The waker of the probe's latest poll.
        waker: Mutex<Option<Waker>>,
        /// Another probe, whose latest waker this one wakes during its next
        /// poll.
        wakes: Mutex<Option<Arc<Seen>>>,
    }

    /// A future that counts its polls, notes its index in a poll order its
    /// probes share, keeps its latest waker, and is ready with its index once
    /// its flag is set.
    struct Probe {
        index: usize,
        seen: Arc<Seen>,
        order: Arc<Mutex<Vec<usize>>>,
    }

    impl Future for Probe {
        type Output = usize;

        fn poll(self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<usize> {
            self.seen.polls.fetch_add(1, Ordering::Relaxed);
            self.order.lock().unwrap().push(self.index);
            *self.seen.waker.lock().unwrap() = Some(context.waker().clone());
            let other = self.seen.wakes.lock().unwrap().take();
            if let Some(other) = other {
                let waker = other.waker.lock().unwrap();
                waker
                    .as_ref()
                    .expect("the other probe was polled")
                    .wake_by_ref();
            }
            if self.seen.ready.load(Ordering::Relaxed) {
                Poll::Ready(self.index)
            } else {
                Poll::Pending
            }
        }
    }

    /// What a test reads of its probes, and how it wakes them.
    struct Probes {
        seen: Vec<Arc<Seen>>,
        order: Arc<Mutex<Vec<usize>>>,
    }

    impl Probes {
        /// `count` probes, numbered from 0, and the join of them.
        fn join(count: usize) -> (Self, Join<Probe>) {
            let order = Arc::default();
            let seen: Vec<Arc<Seen>> = (0..count).map(|_| Arc::default()).collect();
            let probes = seen.iter().enumerate().map(|(index, seen)| Probe {
                index,
                seen: Arc::clone(seen),
                order: Arc::clone(&order),
            });
            let join = Join::new(probes.collect::<Vec<_>>());
            (Self { seen, order }, join)
        }

        /// How many times each probe was polled.
        fn polls(&self) -> Vec<u32> {
            self.seen
                .iter()
                .map(|seen| seen.polls.load(Ordering::Relaxed))
                .collect()
        }

        /// The indices of the probes polled so far, in the order polled.
        fn order(&self) -> Vec<usize> {
            self.order.lock().unwrap().clone()
        }

        /// Wakes probe `index`'s latest waker.
        fn wake(&self, index: usize) {
            let waker = self.seen[index].waker.lock().unwrap();
            waker.as_ref().expect("the probe was polled").wake_by_ref();
        }

        /// Makes probe `waker` wake probe `woken`'s latest waker during its
        /// next poll.
        fn wake_on_poll(&self, waker: usize, woken: usize) {
            *self.seen[waker].wakes.lock().unwrap() = Some(Arc::clone(&self.seen[woken]));
        }

        /// Makes every probe ready on its next poll.
        fn ready(&self) {
            for seen in &self.seen {
                seen.ready.store(true, Ordering::Relaxed);
            }
        }
    }

    /// A parent waker that counts its wakes.
    #[derive(Default)]
    struct Parent(AtomicU32);

    impl Parent {
        /// How many times the parent was woken.
        fn wakes(&self) -> u32 {
            self.0.load(Ordering::Relaxed)
        }
    }

    impl Wake for Parent {
        fn wake(self: Arc<Self>) {
            self.wake_by_ref();
        }

        fn wake_by_ref(self: &Arc<Self>) {
            self.0.fetch_add(1, Ordering::Relaxed);
        }
    }

    /// Polls `join` once with `parent`'s waker. It takes a join of any
    /// future, so it also checks that a join is `Unpin` whatever it holds.
    fn poll<F: Future>(join: &mut Join<F>, parent: &Arc<Parent>) -> Poll<Vec<F::Output>> {
        let waker = Waker::from(Arc::clone(parent));
        Pin::new(join).poll(&mut Context::from_waker(&waker))
    }

    fn assert_send<T: Send>(_: &T) {}

    #[test]
    fn an_empty_join_is_ready_at_once() {
        let mut join = Join::new(Vec::<Probe>::new());
        assert_eq!(poll(&mut join, &Arc::default()), Poll::Ready(vec![]));
    }

    #[test]
    fn each_future_is_polled_only_when_its_own_waker_wakes() {
        let parent = Arc::default();
        let (probes, mut join) = Probes::join(16);
        assert_send(&join);
        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(probes.polls(), vec![1; 16]);

        probes.wake(5);
        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        let mut polls = vec![1; 16];
        polls[5] = 2;
        assert_eq!(probes.polls(), polls);

        probes.ready();
        for index in 0..16 {
            probes.wake(index);
        }
        assert_eq!(
            poll(&mut join, &parent),
            Poll::Ready((0..16).collect::<Vec<_>>()),
        );
    }

    #[test]
    fn woken_futures_are_polled_in_the_order_they_woke() {
        let parent = Arc::default();
        let (probes, mut join) = Probes::join(3);
        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(probes.order(), [0, 1, 2]);

        probes.wake(2);
        probes.wake(0);
        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(probes.order(), [0, 1, 2, 2, 0]);
    }

    /// `a` yields as the walk and the closed scheduler do, with their own
    /// `Yield`, so the join keeps their yields.
    #[test]
    fn a_future_that_wakes_itself_ends_the_poll() {
        let b_polls = Arc::new(AtomicU32::new(0));
        let polls = Arc::clone(&b_polls);
        let a: Pin<Box<dyn Future<Output = usize>>> = Box::pin(async {
            Yield::default().await;
            0
        });
        let b: Pin<Box<dyn Future<Output = usize>>> = Box::pin(poll_fn(move |_| {
            polls.fetch_add(1, Ordering::Relaxed);
            Poll::Ready(1)
        }));
        let parent = Arc::<Parent>::default();
        let mut join = Join::new([a, b]);

        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(parent.wakes(), 1);
        assert_eq!(b_polls.load(Ordering::Relaxed), 0);

        assert_eq!(poll(&mut join, &parent), Poll::Ready(vec![0, 1]));
    }

    /// Probe 1 wakes probe 0, which this poll has polled already. Probe 0
    /// waits for the next poll, as one poll polls each woken future at most
    /// once, and the wake still reaches the parent.
    #[test]
    fn a_future_woken_during_the_poll_waits_for_the_next() {
        let parent = Arc::<Parent>::default();
        let (probes, mut join) = Probes::join(2);
        probes.wake_on_poll(1, 0);

        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(probes.polls(), [1, 1]);
        assert_eq!(parent.wakes(), 1);

        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(probes.polls(), [2, 1]);
        assert_eq!(probes.order(), [0, 1, 0]);
    }

    /// Probe 0 wakes itself and ends in one poll, so its index stays queued.
    /// The next poll skips it and goes on to probe 1.
    #[test]
    fn a_queued_future_that_has_ended_is_skipped() {
        let parent = Arc::<Parent>::default();
        let (probes, mut join) = Probes::join(2);
        probes.wake_on_poll(0, 0);
        probes.seen[0].ready.store(true, Ordering::Relaxed);
        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(probes.polls(), [1, 1]);

        probes.ready();
        probes.wake(1);
        assert_eq!(poll(&mut join, &parent), Poll::Ready(vec![0, 1]));
        assert_eq!(probes.polls(), [1, 2]);
    }

    #[test]
    fn a_second_wake_before_the_poll_wakes_the_parent_once() {
        let parent = Arc::<Parent>::default();
        let (probes, mut join) = Probes::join(2);
        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(parent.wakes(), 0);

        probes.wake(0);
        probes.wake(0);
        assert_eq!(parent.wakes(), 1);
        assert_eq!(poll(&mut join, &parent), Poll::Pending);
        assert_eq!(probes.polls(), [2, 1]);
    }

    /// A waker that wakes another as it is woken, and as its last copy
    /// drops, as a runtime's waker can run code then.
    struct WakesOnDrop(Mutex<Option<Waker>>);

    impl Wake for WakesOnDrop {
        fn wake(self: Arc<Self>) {
            if let Some(woken) = self.0.lock().unwrap().as_ref() {
                woken.wake_by_ref();
            }
        }
    }

    impl Drop for WakesOnDrop {
        fn drop(&mut self) {
            let woken = self.0.lock().unwrap().take();
            if let Some(woken) = woken {
                woken.wake();
            }
        }
    }

    #[test]
    fn a_parent_waker_that_wakes_a_future_as_it_drops_runs_unlocked() {
        // On a thread of its own, so that a deadlock fails the test instead
        // of hanging it. The wait is a guard, not a timing.
        let (done, finished) = mpsc::channel();
        thread::spawn(move || {
            let parent = Arc::<Parent>::default();
            let (probes, mut join) = Probes::join(2);
            assert_eq!(poll(&mut join, &parent), Poll::Pending);
            let woken = probes.seen[0].waker.lock().unwrap().clone();
            let dropping = Waker::from(Arc::new(WakesOnDrop(Mutex::new(woken))));
            let polled = Pin::new(&mut join).poll(&mut Context::from_waker(&dropping));
            assert_eq!(polled, Poll::Pending);
            // The join holds the only copy left. The next poll's waker takes
            // its place, and dropping it wakes probe 0, which takes the
            // queue's lock.
            drop(dropping);
            assert_eq!(poll(&mut join, &parent), Poll::Pending);
            assert_eq!(parent.wakes(), 1);
            assert_eq!(poll(&mut join, &parent), Poll::Pending);
            assert_eq!(probes.polls(), [2, 1]);
            done.send(()).unwrap();
        });
        finished
            .recv_timeout(Duration::from_secs(10))
            .expect("the join ended its poll");
    }

    #[test]
    fn a_dropped_join_lets_go_of_a_parent_waker_that_holds_its_futures_waker() {
        let (probes, mut join) = Probes::join(2);
        let parent = Arc::new(WakesOnDrop(Mutex::new(None)));
        let watch = Arc::downgrade(&parent);
        let waker = Waker::from(parent);
        let polled = Pin::new(&mut join).poll(&mut Context::from_waker(&waker));
        assert_eq!(polled, Poll::Pending);
        // The parent the join keeps holds probe 0's waker, which points
        // back at the join's queue.
        let woken = probes.seen[0].waker.lock().unwrap().clone();
        *watch.upgrade().unwrap().0.lock().unwrap() = woken;
        drop(waker);
        drop(join);
        drop(probes);
        assert!(watch.upgrade().is_none(), "the parent waker was kept");
    }
}
