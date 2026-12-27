//! How one chat job ends early. A cancel lands only while the job is open:
//! once it starts typing, it types its text whole, since stopping midway
//! would leave part of it in the document. A note that is being saved is
//! saved.

use std::sync::Arc;
use std::sync::atomic::{AtomicU8, Ordering};

use aria_kit::cancel::CancelToken;
use tokio_util::sync::CancellationToken;

use super::super::operation::operation_cancellation;

#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
enum Settlement {
    Open,
    Cancelled,
    Committed,
}

/// Who came first: a cancel, or the job's last step. A note shares it with its
/// run, so a cancel lands even before the job has its control.
#[derive(Clone)]
pub(in crate::daemon) struct JobEnd(Arc<AtomicU8>);

impl Default for JobEnd {
    fn default() -> Self {
        Self(Arc::new(AtomicU8::new(Settlement::Open as u8)))
    }
}

impl JobEnd {
    /// Ends the job. `true` only when this call ended it: `false` once it
    /// was cancelled or committed.
    pub(in crate::daemon) fn cancel(&self) -> bool {
        self.settle(Settlement::Cancelled)
    }

    pub(in crate::daemon) fn was_cancelled(&self) -> bool {
        self.is(Settlement::Cancelled)
    }

    fn is(&self, settlement: Settlement) -> bool {
        self.0.load(Ordering::Acquire) == settlement as u8
    }

    fn settle(&self, settlement: Settlement) -> bool {
        self.0
            .compare_exchange(
                Settlement::Open as u8,
                settlement as u8,
                Ordering::AcqRel,
                Ordering::Acquire,
            )
            .is_ok()
    }
}

/// The one owner of a chat job's cancel. The actor and the hotkey tap both
/// end a job through it.
pub(in crate::daemon) struct JobControl {
    end: JobEnd,
    /// What the job's blocking stages check: this control's cancel, the
    /// caller's, or the daemon's shutdown.
    cancellation: CancelToken,
}

impl JobControl {
    pub(in crate::daemon) fn new(
        end: JobEnd,
        caller: CancelToken,
        shutdown: CancellationToken,
    ) -> Self {
        let cancelled = {
            let end = end.clone();
            CancelToken::from_fn(move || end.was_cancelled() || caller.is_cancelled())
        };
        Self {
            end,
            cancellation: operation_cancellation(cancelled, shutdown),
        }
    }

    #[cfg(test)]
    pub(in crate::daemon) fn never() -> Self {
        Self::new(
            JobEnd::default(),
            CancelToken::never(),
            CancellationToken::new(),
        )
    }

    pub(in crate::daemon) fn cancellation(&self) -> &CancelToken {
        &self.cancellation
    }

    /// Whether a cancel can still end the job.
    pub(in crate::daemon) fn is_open(&self) -> bool {
        self.end.is(Settlement::Open)
    }

    /// Whether it was ended here, rather than by the caller or the daemon's
    /// shutdown.
    pub(in crate::daemon) fn was_cancelled(&self) -> bool {
        self.end.was_cancelled()
    }

    /// See [`JobEnd::cancel`].
    pub(in crate::daemon) fn cancel(&self) -> bool {
        self.end.cancel()
    }

    /// Closes the job to a cancel before it types, or before it saves a note.
    /// `false` when it was cancelled first.
    pub(in crate::daemon) fn commit(&self) -> bool {
        self.end.settle(Settlement::Committed) || self.end.is(Settlement::Committed)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_job_settles_once() {
        let cancelled = JobControl::never();
        assert!(cancelled.cancel());
        assert!(!cancelled.cancel(), "it was ended already");
        assert!(!cancelled.commit(), "a cancelled job types nothing");
        assert!(cancelled.cancellation().is_cancelled());

        let typing = JobControl::never();
        assert!(typing.commit());
        assert!(typing.commit(), "it may check again before each step");
        assert!(!typing.cancel(), "typing goes on to the end");
        assert!(!typing.is_open());
        assert!(!typing.cancellation().is_cancelled());
    }

    #[test]
    fn the_caller_still_stops_a_committed_job() {
        let caller = CancelToken::new();
        let control = JobControl::new(JobEnd::default(), caller.clone(), CancellationToken::new());
        assert!(control.commit());

        caller.cancel();

        assert!(control.cancellation().is_cancelled());
    }

    #[test]
    fn shutdown_still_stops_a_committed_job() {
        let shutdown = CancellationToken::new();
        let control = JobControl::new(JobEnd::default(), CancelToken::never(), shutdown.clone());
        assert!(control.commit());

        shutdown.cancel();

        assert!(control.cancellation().is_cancelled());
    }
}
