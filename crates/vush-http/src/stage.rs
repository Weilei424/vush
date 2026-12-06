//! Which stage a hop is in, so a timeout can report where it struck.
//!
//! `exchange` owns each hop's marker, as a local of its own future, and lends
//! the pool a borrow, so the marker needs no allocation of its own. The
//! marker starts at `connect` once `prepare` is done, and moves to `headers`
//! when the pool hands the hop's request to a connection: under HTTP/1.1 when
//! it hands hyper the request, and under HTTP/2 when h2 takes it. It moves to
//! `body` when the head arrives.
//!
//! The HTTP/1.1 move comes at the hand-over, the last point Vush controls,
//! because hyper may commit to the request at any moment after, on its
//! connection's own task, unseen. So `connect` means the request is known
//! unsent, and `headers` that it was handed over and may have been sent. A
//! hop that runs out of time after the hand-over, before hyper took the
//! request, is in `headers` though hyper then drops the request unsent: an
//! over-count, never an under-count.
//!
//! A marker moves forward, in the order `prepare`, `connect`, `headers`,
//! `body`, with one exception: a request a connection hands back unsent takes
//! the hop from `headers` back to `connect` (see [`StageMarker::unsent`]).
//! Every move is made on the hop's own task, so that move back can't race
//! with another.

use std::sync::atomic::{AtomicU8, Ordering};

use vush_core::protocol::FailureStage;

/// A hop's current stage. It only moves forward, except through
/// [`StageMarker::unsent`].
pub(crate) struct StageMarker(AtomicU8);

impl StageMarker {
    /// A marker in `prepare`.
    pub(crate) fn new() -> Self {
        Self(AtomicU8::new(encode(FailureStage::Prepare)))
    }

    /// Moves to `stage`, unless the marker is already past it.
    pub(crate) fn set(&self, stage: FailureStage) {
        self.0.fetch_max(encode(stage), Ordering::Relaxed);
    }

    /// Moves `headers` back to `connect`, and leaves every other stage
    /// where it is. Called only from the hop's own task, for a request a
    /// connection handed back unsent, so the hop's request is known unsent
    /// again.
    pub(crate) fn unsent(&self) {
        let _ = self.0.compare_exchange(
            encode(FailureStage::Headers),
            encode(FailureStage::Connect),
            Ordering::Relaxed,
            Ordering::Relaxed,
        );
    }

    pub(crate) fn get(&self) -> FailureStage {
        match self.0.load(Ordering::Relaxed) {
            0 => FailureStage::Prepare,
            1 => FailureStage::Connect,
            2 => FailureStage::Headers,
            _ => FailureStage::Body,
        }
    }
}

/// Stages in the order a hop goes through them.
fn encode(stage: FailureStage) -> u8 {
    match stage {
        FailureStage::Prepare => 0,
        FailureStage::Connect => 1,
        FailureStage::Headers => 2,
        FailureStage::Body => 3,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_marker_starts_in_prepare_and_keeps_each_stage() {
        let marker = StageMarker::new();
        assert_eq!(marker.get(), FailureStage::Prepare);
        for stage in FailureStage::ALL {
            marker.set(stage);
            assert_eq!(marker.get(), stage);
        }
    }

    #[test]
    fn a_marker_never_moves_backwards() {
        let marker = StageMarker::new();
        marker.set(FailureStage::Headers);
        for earlier in [FailureStage::Connect, FailureStage::Prepare] {
            marker.set(earlier);
            assert_eq!(marker.get(), FailureStage::Headers, "{earlier:?}");
        }
        marker.set(FailureStage::Body);
        assert_eq!(marker.get(), FailureStage::Body);
    }

    #[test]
    fn unsent_takes_headers_back_to_connect() {
        let marker = StageMarker::new();
        marker.set(FailureStage::Headers);
        marker.unsent();
        assert_eq!(marker.get(), FailureStage::Connect);
        marker.set(FailureStage::Headers);
        assert_eq!(marker.get(), FailureStage::Headers, "it moves on again");
    }

    #[test]
    fn unsent_leaves_every_other_stage_alone() {
        for stage in [
            FailureStage::Prepare,
            FailureStage::Connect,
            FailureStage::Body,
        ] {
            let marker = StageMarker::new();
            marker.set(stage);
            marker.unsent();
            assert_eq!(marker.get(), stage);
        }
    }
}
