//! The stream gate in front of each HTTP/2 connection.
//!
//! Its count is the number of streams Vush has open on the connection: from
//! the moment a hop takes a slot, which it does in the same poll as it hands
//! h2 its request, until the hop drops the slot, after the stream's last h2
//! handle. Takes granted but not yet polled count too. A hop takes a slot
//! only while the count is below the server's limit, so h2 never has to
//! hold a request until a stream that ended normally frees. A stream that
//! ends with a reset, because its hop ended early or the server answered
//! before the upload was done, stays counted in h2 until the connection's
//! task writes the reset, so a request handed over just after waits for
//! that write, which h2 makes only while the socket has room, never for the
//! server to free a stream.
//!
//! - **Taking.** [`Gate::take`] joins the queue at once, so takes are served
//!   in the order they were made, whatever the order of their polls. A take
//!   is granted when it is made only while the count is below the limit and
//!   no take made before it waits.
//! - **Freeing.** A slot dropped, or a granted take dropped before its poll,
//!   goes straight to the take that has waited longest, so the count doesn't
//!   change.
//! - **Limits.** [`Gate::set_limit`] grants waiting takes while the count is
//!   below the new limit. A limit lowered below the count withdraws the
//!   grants of takes not yet polled, the newest first, until the count is
//!   down to the limit or no grant is left. A withdrawn take keeps its place
//!   in the queue, waits from its next poll, and is granted again in turn,
//!   when a slot frees or the limit rises. Slots already held can't be
//!   withdrawn, so a request handed to h2 just before a `SETTINGS` lowered
//!   the limit is past the gate: h2 holds it until a stream frees, and can
//!   send it after its hop ended. A lowered limit grants nothing until the
//!   count falls below it.
//! - **Closing.** [`Gate::close`] gives every take, waiting or made later,
//!   [`Closed`]. Slots already held still free.
//! - **Order.** Grants go to the oldest takes first and are withdrawn from
//!   the newest first, and a take leaves the queue without reordering it,
//!   so the granted takes are always the queue's first ones. The gate
//!   counts them, so a grant starts after them and a withdrawal walks back
//!   from them. Granting a take never walks the takes granted before it,
//!   so takes made in a row, as the pool makes them under its lock for the
//!   hops that waited on a connect, cost no more each as more are granted.
//! - **Idle.** The gate is idle while no slot is held and no take waits in
//!   its queue, whether granted, withdrawn or not yet granted, and
//!   [`Gate::idle_since`] gives when it last became so. A gate with takes
//!   waiting is busy even while its server allows no stream, as a new
//!   connection's allows none until the server's first `SETTINGS`. So the
//!   pool's idle timeout closes only connections no hop uses or waits on,
//!   and the hops' own deadlines bound how long they wait.
//!   [`Gate::poll_idle`] waits for the gate to be idle: its waker is woken
//!   when the gate becomes so, after the last slot or take, whatever order
//!   h2's own handles drop in.
//!
//! It is built on a std mutex, held only to change the count and the queue,
//! never across an `.await`. Withdrawal and polling both run under it, so a
//! take is withdrawn or polled into its slot, never both. Wakers are woken
//! after it is released.

use std::collections::VecDeque;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{Context, Poll, Waker};
use std::time::Instant;

/// The gate's queue and count.
pub(crate) struct Gate {
    state: Mutex<State>,
}

/// What a take gives once its gate is closed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Closed;

/// The gate's state. Its invariant: the takes in `queue` that are granted
/// are exactly its first `granted`, and every take after them waits. Grants
/// go oldest first, withdrawals newest first, and a take leaves without
/// reordering the queue, so every change keeps it.
struct State {
    /// The most slots that may be held, the server's limit.
    limit: usize,
    /// Slots held, and takes granted but not yet polled.
    open: usize,
    /// The takes granted but not yet polled, which are the queue's first
    /// ones. They are counted in `open` too.
    granted: usize,
    closed: bool,
    /// The ID of the next take.
    next: u64,
    /// Takes not yet done, in the order they were made, so in ID order.
    queue: VecDeque<Entry>,
    /// When the gate last became idle, with no slot held and no take in the
    /// queue, or when it was made. `None` while it is busy.
    idle_since: Option<Instant>,
    /// The waker of the last `Pending` [`Gate::poll_idle`], woken when the
    /// gate next becomes idle.
    idle_waker: Option<Waker>,
}

struct Entry {
    id: u64,
    /// Counted in `open`: the take gets its slot when it is next polled,
    /// unless a lowered limit withdraws the grant first.
    granted: bool,
    /// The waker of the take's last `Pending` poll.
    waker: Option<Waker>,
}

impl Gate {
    /// A gate that lets `limit` slots be held at once.
    pub(crate) fn new(limit: usize) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                limit,
                open: 0,
                granted: 0,
                closed: false,
                next: 0,
                queue: VecDeque::new(),
                idle_since: Some(crate::clock::pool_now()),
                idle_waker: None,
            }),
        })
    }

    /// Joins the queue, now. The take is granted at once if the count is
    /// below the limit and no earlier take waits.
    pub(crate) fn take(self: &Arc<Self>) -> Take {
        let mut state = self.lock();
        let id = state.next;
        state.next += 1;
        state.queue.push_back(Entry {
            id,
            granted: false,
            waker: None,
        });
        // It is granted now if it can be. No waker is due: no take made
        // before it waits, or it couldn't be granted.
        let woken = state.admit();
        drop(state);
        wake(woken);
        Take {
            gate: self.clone(),
            id: Some(id),
        }
    }

    /// Sets the limit. A limit below the count withdraws grants not yet
    /// polled, the newest first, until the count is down to it. Then it
    /// grants waiting takes while the count is below it.
    pub(crate) fn set_limit(&self, limit: usize) {
        let mut state = self.lock();
        if state.limit == limit {
            return;
        }
        state.limit = limit;
        state.withdraw();
        let woken = state.admit();
        drop(state);
        wake(woken);
    }

    /// Closes the gate: every take, waiting or made later, gives [`Closed`].
    pub(crate) fn close(&self) {
        let mut state = self.lock();
        state.closed = true;
        let woken: Vec<Waker> = state
            .queue
            .iter_mut()
            .filter_map(|entry| entry.waker.take())
            .collect();
        drop(state);
        wake(woken);
    }

    /// The slots held, with the takes granted but not yet polled.
    #[cfg(test)]
    pub(crate) fn open(&self) -> usize {
        self.lock().open
    }

    /// How many takes the gate has made.
    #[cfg(test)]
    pub(crate) fn takes(&self) -> u64 {
        self.lock().next
    }

    /// Panics unless the granted takes are exactly the queue's first
    /// `granted`, every take after them waits, and `open` counts them.
    #[cfg(test)]
    fn check(&self) {
        let state = self.lock();
        let prefix = state.queue.iter().take_while(|entry| entry.granted).count();
        assert_eq!(prefix, state.granted, "the granted takes lead the queue");
        assert!(
            state.queue.iter().skip(prefix).all(|entry| !entry.granted),
            "no take after the granted ones is granted"
        );
        assert!(state.granted <= state.open, "`open` counts the grants");
    }

    /// When the gate last became idle, with no slot held and no take
    /// waiting, or when it was made, or `None` while it is busy.
    pub(crate) fn idle_since(&self) -> Option<Instant> {
        self.lock().idle_since
    }

    /// Ready while the gate is idle. While it is busy, it keeps the waker,
    /// in place of the last one kept, and wakes it once the gate becomes
    /// idle.
    pub(crate) fn poll_idle(&self, cx: &mut Context<'_>) -> Poll<()> {
        let mut state = self.lock();
        if state.idle_since.is_some() {
            return Poll::Ready(());
        }
        match &mut state.idle_waker {
            Some(waker) => waker.clone_from(cx.waker()),
            none => *none = Some(cx.waker().clone()),
        }
        Poll::Pending
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl State {
    /// Grants the takes that have waited longest while the count is below
    /// the limit, and gives their wakers. A closed gate grants nothing. The
    /// takes waiting start after the granted ones, so it starts there.
    fn admit(&mut self) -> Vec<Waker> {
        let mut woken = Vec::new();
        if !self.closed {
            for entry in self.queue.range_mut(self.granted..) {
                if self.open >= self.limit {
                    break;
                }
                entry.granted = true;
                self.open += 1;
                self.granted += 1;
                woken.extend(entry.waker.take());
            }
        }
        woken.extend(self.track_idle());
        woken
    }

    /// Withdraws the grants of takes not yet polled, the newest first, while
    /// the count is above the limit. Each keeps its place in the queue, and
    /// its next poll waits. Its waker was taken when it was granted, so it
    /// has none to give. The granted takes come first, so it walks back
    /// from the last of them. The withdrawn takes wait in the queue, so the
    /// gate stays busy, and `idle_since` stays right.
    fn withdraw(&mut self) {
        for entry in self.queue.range_mut(..self.granted).rev() {
            if self.open <= self.limit {
                break;
            }
            entry.granted = false;
            self.open -= 1;
            self.granted -= 1;
        }
    }

    /// Frees one counted slot, which goes to the take that has waited
    /// longest, and gives that take's waker.
    fn release(&mut self) -> Vec<Waker> {
        self.open -= 1;
        self.admit()
    }

    /// Takes the take `id` out of the queue. A grant it held goes to the
    /// take that has waited longest, whose waker it gives. So does the
    /// waker of [`Gate::poll_idle`], if the gate becomes idle.
    fn leave(&mut self, id: u64) -> Vec<Waker> {
        let granted = self
            .queue
            .binary_search_by_key(&id, |entry| entry.id)
            .ok()
            .and_then(|at| self.queue.remove(at))
            .is_some_and(|entry| entry.granted);
        let mut woken = if granted {
            self.granted -= 1;
            self.release()
        } else {
            Vec::new()
        };
        woken.extend(self.track_idle());
        woken
    }

    /// Keeps `idle_since` right after the count or the queue changed. The
    /// gate is busy while a slot is held, or a take waits in the queue,
    /// granted or not, and idle from the moment neither is so. It gives the
    /// waker of [`Gate::poll_idle`] when the gate has just become idle.
    fn track_idle(&mut self) -> Option<Waker> {
        if self.open > 0 || !self.queue.is_empty() {
            self.idle_since = None;
            return None;
        }
        if self.idle_since.is_some() {
            return None;
        }
        self.idle_since = Some(crate::clock::pool_now());
        self.idle_waker.take()
    }
}

fn wake(wakers: Vec<Waker>) {
    for waker in wakers {
        waker.wake();
    }
}

/// A place in a gate's queue, from [`Gate::take`]. It gives a [`Slot`] once
/// granted, or [`Closed`]. Dropped before then, it leaves the queue, and a
/// slot it was granted goes to the next take.
pub(crate) struct Take {
    gate: Arc<Gate>,
    /// `None` once the take is done.
    id: Option<u64>,
}

impl Future for Take {
    type Output = Result<Slot, Closed>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<Slot, Closed>> {
        let Some(id) = self.id else {
            return Poll::Ready(Err(Closed));
        };
        let mut state = self.gate.lock();
        if state.closed {
            // A closed gate grants nothing, so a freed slot wakes no take,
            // but the gate may become idle.
            let woken = state.leave(id);
            drop(state);
            wake(woken);
            self.id = None;
            return Poll::Ready(Err(Closed));
        }
        let at = state
            .queue
            .binary_search_by_key(&id, |entry| entry.id)
            .expect("a waiting take is in its gate's queue");
        let entry = &mut state.queue[at];
        if entry.granted {
            // Its grant becomes the slot, still counted, so the gate stays
            // busy, and `idle_since` stays right.
            state.queue.remove(at);
            state.granted -= 1;
            drop(state);
            self.id = None;
            return Poll::Ready(Ok(Slot {
                gate: self.gate.clone(),
            }));
        }
        match &mut entry.waker {
            Some(waker) => waker.clone_from(cx.waker()),
            none => *none = Some(cx.waker().clone()),
        }
        Poll::Pending
    }
}

impl Drop for Take {
    fn drop(&mut self) {
        let Some(id) = self.id else {
            return;
        };
        let mut state = self.gate.lock();
        // A slot it was granted goes to the next take, as a held slot would.
        let woken = state.leave(id);
        drop(state);
        wake(woken);
    }
}

/// One of a gate's slots, held for one stream. Dropping it frees the slot
/// for the take that has waited longest.
pub(crate) struct Slot {
    gate: Arc<Gate>,
}

impl Drop for Slot {
    fn drop(&mut self) {
        let woken = self.gate.lock().release();
        wake(woken);
    }
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::task::{Context, Poll, Wake, Waker};
    use std::time::Instant;

    use super::*;

    fn poll_once<F: Future + Unpin>(future: &mut F) -> Poll<F::Output> {
        Pin::new(future).poll(&mut Context::from_waker(Waker::noop()))
    }

    /// The slot `take` gives at once.
    fn slot(take: &mut Take) -> Slot {
        match poll_once(take) {
            Poll::Ready(Ok(slot)) => slot,
            Poll::Ready(Err(Closed)) => panic!("the gate is closed"),
            Poll::Pending => panic!("the take waits"),
        }
    }

    #[test]
    fn a_slot_is_free_below_the_limit() {
        let gate = Gate::new(2);
        let _one = slot(&mut gate.take());
        let _two = slot(&mut gate.take());
        assert!(poll_once(&mut gate.take()).is_pending());
        assert_eq!(gate.open(), 2);
    }

    #[test]
    fn a_freed_slot_goes_to_the_first_waiter() {
        let gate = Gate::new(1);
        let held = slot(&mut gate.take());
        let (mut w1, mut w2) = (gate.take(), gate.take());
        assert!(poll_once(&mut w1).is_pending());
        assert!(poll_once(&mut w2).is_pending());
        drop(held);
        assert_eq!(gate.open(), 1, "the slot went straight to w1");
        let _s1 = slot(&mut w1);
        assert!(poll_once(&mut w2).is_pending());
    }

    #[test]
    fn a_new_taker_never_jumps_the_queue() {
        let gate = Gate::new(1);
        let held = slot(&mut gate.take());
        let mut w1 = gate.take();
        assert!(poll_once(&mut w1).is_pending());
        drop(held);
        let mut late = gate.take();
        assert!(poll_once(&mut late).is_pending(), "w1 has the slot");
        let _s1 = slot(&mut w1);
        assert!(poll_once(&mut late).is_pending());
    }

    /// The pool relies on this: it makes the takes of the hops that waited
    /// on a connect in the order they waited.
    #[test]
    fn takes_queue_in_the_order_they_were_made() {
        let gate = Gate::new(1);
        let held = slot(&mut gate.take());
        let (mut w1, mut w2) = (gate.take(), gate.take());
        assert!(poll_once(&mut w2).is_pending());
        drop(held);
        assert!(poll_once(&mut w2).is_pending(), "w1 was made first");
        let _s1 = slot(&mut w1);
    }

    #[test]
    fn a_waiter_dropped_after_its_grant_passes_the_slot_on() {
        let gate = Gate::new(1);
        let held = slot(&mut gate.take());
        let (mut w1, mut w2) = (gate.take(), gate.take());
        assert!(poll_once(&mut w1).is_pending());
        assert!(poll_once(&mut w2).is_pending());
        drop(held);
        drop(w1);
        let _s2 = slot(&mut w2);
        assert_eq!(gate.open(), 1);
    }

    #[test]
    fn a_dropped_waiter_leaves_the_queue() {
        let gate = Gate::new(1);
        let held = slot(&mut gate.take());
        let (mut w1, mut w2) = (gate.take(), gate.take());
        assert!(poll_once(&mut w1).is_pending());
        assert!(poll_once(&mut w2).is_pending());
        drop(w1);
        drop(held);
        let _s2 = slot(&mut w2);
        assert_eq!(gate.open(), 1);
    }

    #[test]
    fn a_raised_limit_admits_waiters() {
        let gate = Gate::new(1);
        let _held = slot(&mut gate.take());
        let mut w1 = gate.take();
        assert!(poll_once(&mut w1).is_pending());
        gate.set_limit(2);
        let _s1 = slot(&mut w1);
        assert_eq!(gate.open(), 2);
    }

    #[test]
    fn a_lowered_limit_admits_no_one_until_the_count_falls_below_it() {
        let gate = Gate::new(3);
        let (a, b, c) = (
            slot(&mut gate.take()),
            slot(&mut gate.take()),
            slot(&mut gate.take()),
        );
        let mut waiter = gate.take();
        assert!(poll_once(&mut waiter).is_pending());
        gate.set_limit(1);
        drop((a, b));
        assert!(poll_once(&mut waiter).is_pending());
        drop(c);
        let _slot = slot(&mut waiter);
        assert_eq!(gate.open(), 1);
    }

    /// A waker that records that it was woken.
    #[derive(Default)]
    struct Woken(AtomicBool);

    impl Wake for Woken {
        fn wake(self: Arc<Self>) {
            self.0.store(true, Ordering::SeqCst);
        }
    }

    /// Codex's reproduction. Of a limit of two, one slot is held and one take
    /// is granted but not yet polled. Lowering the limit to one withdraws
    /// that grant: the take waits, and its waker is kept, until the held
    /// slot frees.
    #[test]
    fn a_lowered_limit_withdraws_a_grant_not_yet_taken() {
        let gate = Gate::new(2);
        let held = slot(&mut gate.take());
        let mut granted = gate.take();
        assert_eq!(gate.open(), 2, "granted when made");

        gate.set_limit(1);
        let woken = Arc::new(Woken::default());
        let polled =
            Pin::new(&mut granted).poll(&mut Context::from_waker(&Waker::from(woken.clone())));
        assert!(polled.is_pending(), "the grant was withdrawn");
        assert_eq!(gate.open(), 1);

        drop(held);
        assert!(woken.0.load(Ordering::SeqCst), "the freed slot wakes it");
        let _slot = slot(&mut granted);
        assert_eq!(gate.open(), 1);
    }

    /// Withdrawn grants keep their places, and are granted again in the order
    /// the takes were made, one per freed slot.
    #[test]
    fn withdrawn_grants_are_granted_again_in_order() {
        let gate = Gate::new(3);
        let held = slot(&mut gate.take());
        let (mut g1, mut g2) = (gate.take(), gate.take());
        let mut queued = gate.take();
        assert_eq!(gate.open(), 3, "g1 and g2 were granted when made");

        gate.set_limit(1);
        assert_eq!(gate.open(), 1, "both grants were withdrawn");
        for take in [&mut g2, &mut g1, &mut queued] {
            assert!(poll_once(take).is_pending());
        }

        drop(held);
        assert!(poll_once(&mut g2).is_pending(), "g1 was made first");
        assert!(poll_once(&mut queued).is_pending());
        let s1 = slot(&mut g1);
        drop(s1);
        assert!(poll_once(&mut queued).is_pending(), "g2 was made first");
        let s2 = slot(&mut g2);
        drop(s2);
        let _s3 = slot(&mut queued);
        assert_eq!(gate.open(), 1);
    }

    /// A limit lowered and then raised again grants a withdrawn take anew.
    #[test]
    fn a_raised_limit_grants_a_withdrawn_take_again() {
        let gate = Gate::new(2);
        let _held = slot(&mut gate.take());
        let mut granted = gate.take();
        gate.set_limit(1);
        assert!(poll_once(&mut granted).is_pending());

        gate.set_limit(2);
        let _slot = slot(&mut granted);
        assert_eq!(gate.open(), 2);
    }

    /// Slots already held stay held when the limit falls below them. Only
    /// grants not yet polled are withdrawn.
    #[test]
    fn a_lowered_limit_leaves_held_slots_held() {
        let gate = Gate::new(2);
        let (one, two) = (slot(&mut gate.take()), slot(&mut gate.take()));
        gate.set_limit(1);
        assert_eq!(gate.open(), 2);
        let mut waiter = gate.take();
        drop(one);
        assert!(
            poll_once(&mut waiter).is_pending(),
            "the count is at the limit"
        );
        drop(two);
        let _slot = slot(&mut waiter);
    }

    #[test]
    fn closing_wakes_every_waiter_with_closed() {
        let gate = Gate::new(2);
        let held = slot(&mut gate.take());
        // Granted when made, and not yet polled.
        let mut granted = gate.take();
        let woken = Arc::new(Woken::default());
        let mut queued = gate.take();
        let polled =
            Pin::new(&mut queued).poll(&mut Context::from_waker(&Waker::from(woken.clone())));
        assert!(polled.is_pending());

        gate.close();
        assert!(woken.0.load(Ordering::SeqCst), "closing wakes the waiter");
        for take in [&mut granted, &mut queued, &mut gate.take()] {
            assert!(matches!(poll_once(take), Poll::Ready(Err(Closed))));
        }
        assert_eq!(gate.open(), 1, "the held slot");
        drop(held);
        assert_eq!(gate.open(), 0);
    }

    /// Codex's case: a new connection's gate, at 0 until the server's first
    /// `SETTINGS`, with a hop's take queued. No slot is open, but the take
    /// waits, so the gate isn't idle. It is from the moment the take leaves.
    #[test]
    fn a_queued_take_keeps_the_gate_busy() {
        let gate = Gate::new(0);
        assert!(gate.idle_since().is_some(), "a new gate is idle");
        let mut queued = gate.take();
        assert!(poll_once(&mut queued).is_pending());
        assert_eq!(gate.open(), 0);
        assert_eq!(gate.idle_since(), None, "a take waits");

        let before = Instant::now();
        drop(queued);
        assert!(gate.idle_since().is_some_and(|since| since >= before));
    }

    /// A take that waits on a closed gate is busy until its poll gives
    /// [`Closed`] and takes it out of the queue.
    #[test]
    fn a_take_polled_closed_leaves_the_gate_idle() {
        let gate = Gate::new(0);
        let mut queued = gate.take();
        gate.close();
        assert_eq!(gate.idle_since(), None, "the take is still queued");
        let before = Instant::now();
        assert!(matches!(poll_once(&mut queued), Poll::Ready(Err(Closed))));
        assert!(gate.idle_since().is_some_and(|since| since >= before));
    }

    /// A take whose grant a lowered limit withdrew has no slot open, but it
    /// still waits in the queue, so the gate stays busy until it leaves.
    #[test]
    fn a_withdrawn_take_keeps_the_gate_busy() {
        let gate = Gate::new(1);
        let mut granted = gate.take();
        assert_eq!(gate.idle_since(), None);
        gate.set_limit(0);
        assert_eq!(gate.open(), 0, "the grant was withdrawn");
        assert_eq!(gate.idle_since(), None, "the withdrawn take waits");
        assert!(poll_once(&mut granted).is_pending());
        assert_eq!(gate.idle_since(), None);

        gate.set_limit(1);
        let slot = slot(&mut granted);
        assert_eq!(gate.idle_since(), None, "its slot is held");
        let before = Instant::now();
        drop(slot);
        assert!(gate.idle_since().is_some_and(|since| since >= before));
    }

    /// A slot freed to a queued take is granted to it, so the gate stays
    /// busy while that take holds the grant and then its slot. It is idle
    /// once that slot frees with no one queued.
    #[test]
    fn a_granted_take_keeps_the_gate_busy_until_its_slot_frees() {
        let gate = Gate::new(1);
        let held = slot(&mut gate.take());
        let mut queued = gate.take();
        assert!(poll_once(&mut queued).is_pending());
        drop(held);
        assert_eq!(gate.idle_since(), None, "granted, not yet polled");
        let consumed = slot(&mut queued);
        assert_eq!(gate.idle_since(), None, "its slot is held");
        let before = Instant::now();
        drop(consumed);
        assert!(gate.idle_since().is_some_and(|since| since >= before));
    }

    /// Ruling R86: the gate counts its granted takes, which are always the
    /// queue's first ones, so a grant never walks them. Every way the queue
    /// and the grants change keeps that, checked after each step: takes
    /// under a high limit, a lowered limit that withdraws grants, a raised
    /// limit, a granted take dropped before its poll, granted takes polled
    /// out of order, a waiting take dropped, and a closed gate.
    #[test]
    fn the_granted_takes_are_always_the_queues_first() {
        let gate = Gate::new(100);
        let mut takes: Vec<Take> = (0..6).map(|_| gate.take()).collect();
        gate.check();
        assert_eq!(gate.open(), 6, "all six granted when made");

        // Polled out of order: the fourth, then the second.
        let s3 = slot(&mut takes[3]);
        gate.check();
        let s1 = slot(&mut takes[1]);
        gate.check();
        assert_eq!(gate.open(), 6, "two slots, four grants");

        // A lower limit withdraws the newest grants: the sixth and fifth.
        gate.set_limit(4);
        gate.check();
        assert_eq!(gate.open(), 4);
        for i in [4, 5] {
            assert!(poll_once(&mut takes[i]).is_pending(), "take {i}");
            gate.check();
        }
        let mut late = gate.take();
        gate.check();
        assert!(poll_once(&mut late).is_pending());

        // A granted take dropped before its poll passes its grant to the
        // fifth, which waited longest.
        drop(takes.remove(0));
        gate.check();
        assert_eq!(gate.open(), 4);

        // A waiting take dropped: the sixth, now at index 4.
        drop(takes.remove(4));
        gate.check();

        // A raised limit grants the waiting ones in turn: `late` now.
        gate.set_limit(5);
        gate.check();
        assert_eq!(gate.open(), 5);
        let s_late = slot(&mut late);
        gate.check();

        // The rest: the third, the fifth (now index 3), and the slots.
        let s2 = slot(&mut takes[1]);
        gate.check();
        let s4 = slot(&mut takes[3]);
        gate.check();
        drop((s1, s3));
        gate.check();

        // Granted and waiting takes on a closed gate.
        gate.set_limit(4);
        gate.check();
        let (mut granted, mut queued) = (gate.take(), gate.take());
        gate.check();
        assert_eq!(gate.open(), 4, "one granted, one waits");
        gate.close();
        gate.check();
        for take in [&mut queued, &mut granted] {
            assert!(matches!(poll_once(take), Poll::Ready(Err(Closed))));
            gate.check();
        }
        drop((s2, s4, s_late));
        gate.check();
        assert_eq!(gate.open(), 0);
    }

    #[test]
    fn the_gate_is_idle_from_the_end_of_its_last_slot() {
        let gate = Gate::new(2);
        assert!(gate.idle_since().is_some(), "a new gate is idle");
        let one = slot(&mut gate.take());
        let two = slot(&mut gate.take());
        assert_eq!(gate.idle_since(), None);
        drop(one);
        assert_eq!(gate.idle_since(), None, "a slot is still held");
        let before = Instant::now();
        drop(two);
        assert!(gate.idle_since().is_some_and(|since| since >= before));
    }

    /// Polls `gate`'s [`Gate::poll_idle`] once with `woken`'s waker.
    fn poll_idle(gate: &Gate, woken: &Arc<Woken>) -> Poll<()> {
        gate.poll_idle(&mut Context::from_waker(&Waker::from(woken.clone())))
    }

    /// Ruling R94. `poll_idle` is ready on an idle gate. On a busy one it
    /// keeps its waker, which nothing wakes while the gate stays busy, and
    /// which the end of the last slot wakes.
    #[test]
    fn the_end_of_the_last_slot_wakes_the_idle_waiter() {
        let gate = Gate::new(2);
        let woken = Arc::new(Woken::default());
        assert!(poll_idle(&gate, &woken).is_ready(), "a new gate is idle");

        let one = slot(&mut gate.take());
        let two = slot(&mut gate.take());
        assert!(poll_idle(&gate, &woken).is_pending());
        drop(one);
        assert!(!woken.0.load(Ordering::SeqCst), "a slot is still held");
        assert!(poll_idle(&gate, &woken).is_pending());
        drop(two);
        assert!(woken.0.load(Ordering::SeqCst), "the last slot wakes it");
        assert!(poll_idle(&gate, &woken).is_ready());
    }

    /// Ruling R94. Every way a gate becomes idle wakes the idle waiter: a
    /// queued take dropped, a take polled on a closed gate, and a granted
    /// take dropped before its poll. A freed slot that goes to a queued take
    /// leaves the gate busy and wakes nothing, and only the newest waker is
    /// kept.
    #[test]
    fn each_way_to_idle_wakes_the_idle_waiter() {
        let gate = Gate::new(0);
        let mut queued = gate.take();
        assert!(poll_once(&mut queued).is_pending());
        let woken = Arc::new(Woken::default());
        assert!(poll_idle(&gate, &woken).is_pending());
        drop(queued);
        assert!(woken.0.load(Ordering::SeqCst), "a queued take dropped");

        let mut queued = gate.take();
        assert!(poll_once(&mut queued).is_pending());
        let woken = Arc::new(Woken::default());
        assert!(poll_idle(&gate, &woken).is_pending());
        gate.close();
        assert!(!woken.0.load(Ordering::SeqCst), "the take is still queued");
        assert!(matches!(poll_once(&mut queued), Poll::Ready(Err(Closed))));
        assert!(woken.0.load(Ordering::SeqCst), "a take polled closed");

        let gate = Gate::new(1);
        let held = slot(&mut gate.take());
        let mut queued = gate.take();
        assert!(poll_once(&mut queued).is_pending());
        let stale = Arc::new(Woken::default());
        assert!(poll_idle(&gate, &stale).is_pending());
        let woken = Arc::new(Woken::default());
        assert!(poll_idle(&gate, &woken).is_pending());
        drop(held);
        assert!(!woken.0.load(Ordering::SeqCst), "the slot went to the take");
        drop(queued);
        assert!(woken.0.load(Ordering::SeqCst), "a granted take dropped");
        assert!(!stale.0.load(Ordering::SeqCst), "only the newest is kept");
    }
}
