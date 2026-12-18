//! Keeps the product's marks for the trial in progress, stamped on the clock
//! the timeline reads.

use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use aria_bench_driver::{Admission, MarkKind, Phase, TimelineMark};
use aria_kit::marks::{self, Mark, TARGET};
use aria_kit::speaker;
use tracing::level_filters::LevelFilter;
use tracing::subscriber::Interest;
use tracing::{Event, Level, Metadata, Subscriber};
use tracing_subscriber::layer::{Context, Layer};

use crate::replay::Uptime;

/// Far more marks than a long trial emits, so a runaway emitter cannot
/// exhaust memory.
const MOST_MARKS: usize = 200_000;

/// The marks one trial kept, in time order, and how many it lost: those past
/// the cap, and those no mark could be read from.
pub(crate) struct Kept {
    pub(crate) marks: Vec<TimelineMark>,
    pub(crate) dropped: u64,
}

#[derive(Default)]
struct Buffer {
    open: bool,
    marks: Vec<TimelineMark>,
    dropped: u64,
}

/// The trial's mark buffer, shared with the layer that fills it.
#[derive(Clone, Default)]
pub(crate) struct Marks(Arc<Mutex<Buffer>>);

impl Marks {
    /// A layer that stamps each mark on `clock` and keeps it here while a
    /// trial is open.
    pub(crate) fn layer(&self, clock: Uptime) -> MarkLayer {
        MarkLayer {
            clock,
            marks: self.clone(),
        }
    }

    /// Starts keeping marks, forgetting any kept before.
    pub(crate) fn start(&self) {
        *self.buffer() = Buffer {
            open: true,
            ..Buffer::default()
        };
    }

    /// Stops keeping marks and hands over those kept since `start`.
    pub(crate) fn take(&self) -> Kept {
        let Buffer {
            mut marks, dropped, ..
        } = std::mem::take(&mut *self.buffer());
        // Threads stamp before they take the lock, so they can push out of
        // stamp order.
        marks.sort_by_key(|mark| mark.at_ns);
        Kept { marks, dropped }
    }

    /// Keeps what an event stamped `at_ns` carried: its mark, or `None` when
    /// none could be read from it.
    fn keep(&self, at_ns: u64, mark: Option<Mark>) {
        let mut buffer = self.buffer();
        if !buffer.open {
            return;
        }
        let kind = match mark {
            None => {
                buffer.dropped += 1;
                return;
            }
            Some(Mark::Requested) => MarkKind::Requested,
            Some(Mark::Dispatched) => MarkKind::Dispatched,
            Some(Mark::Running) => MarkKind::Running,
            Some(Mark::Claimed) => MarkKind::Claimed,
            Some(Mark::Admitting { admission }) => MarkKind::Admitting {
                admission: admitted(admission),
            },
            Some(Mark::Available { end }) => MarkKind::Available { end },
            Some(Mark::Finalized { segment, words }) => MarkKind::Finalized { segment, words },
            Some(Mark::Dequeued { segment }) => MarkKind::Dequeued { segment },
            Some(Mark::Released { words }) => MarkKind::Released { words },
            Some(Mark::CorrectionStarted { words }) => MarkKind::CorrectionStarted { words },
            Some(Mark::CorrectionEnded { words }) => MarkKind::CorrectionEnded { words },
            Some(Mark::Held { words }) => MarkKind::Held { words },
            Some(Mark::Sink {
                piece,
                words,
                per_word,
            }) => MarkKind::Sink {
                piece,
                words,
                per_word,
            },
            Some(Mark::PhaseTimed {
                phase,
                elapsed_ms,
                after_recording_ms,
            }) => MarkKind::PhaseTimed {
                phase: timed(phase),
                elapsed_ms,
                after_recording_ms,
            },
            Some(Mark::ExecutionTimed { elapsed_ms }) => MarkKind::ExecutionTimed { elapsed_ms },
        };
        if buffer.marks.len() < MOST_MARKS {
            buffer.marks.push(TimelineMark { at_ns, kind });
        } else {
            buffer.dropped += 1;
        }
    }

    fn buffer(&self) -> MutexGuard<'_, Buffer> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

/// Records debug events on the marks target, and nothing else.
pub(crate) struct MarkLayer {
    clock: Uptime,
    marks: Marks,
}

impl MarkLayer {
    fn keeps(metadata: &Metadata<'_>) -> bool {
        metadata.is_event() && metadata.target() == TARGET && *metadata.level() <= Level::DEBUG
    }
}

impl<S: Subscriber> Layer<S> for MarkLayer {
    fn register_callsite(&self, metadata: &'static Metadata<'static>) -> Interest {
        if Self::keeps(metadata) {
            Interest::always()
        } else {
            Interest::never()
        }
    }

    fn enabled(&self, metadata: &Metadata<'_>, _context: Context<'_, S>) -> bool {
        Self::keeps(metadata)
    }

    fn max_level_hint(&self) -> Option<LevelFilter> {
        Some(LevelFilter::DEBUG)
    }

    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        let at_ns = self.clock.now_ns();
        self.marks.keep(at_ns, Mark::from_event(event));
    }
}

const fn admitted(admission: speaker::Admission) -> Admission {
    match admission {
        speaker::Admission::OwnerOnly => Admission::OwnerOnly,
        speaker::Admission::Everyone => Admission::Everyone,
        speaker::Admission::Spoken => Admission::Spoken,
    }
}

const fn timed(phase: marks::Phase) -> Phase {
    match phase {
        marks::Phase::Recording => Phase::Recording,
        marks::Phase::Transcription => Phase::Transcription,
        marks::Phase::Delivery => Phase::Delivery,
    }
}

#[cfg(test)]
mod tests {
    use aria_kit::marks;

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn the_layer_keeps_only_debug_marks_of_an_open_trial_on_the_uptime_clock() {
        use tracing_subscriber::layer::SubscriberExt;

        let clock = Uptime::raw().unwrap();
        let kept = Marks::default();
        let subscriber = tracing_subscriber::registry().with(kept.layer(clock));

        let (before_ns, after_ns) = tracing::subscriber::with_default(subscriber, || {
            marks::dequeued(1);
            kept.start();
            let before_ns = clock.now_ns();
            marks::claimed();
            marks::dequeued(2);
            tracing::trace!(target: TARGET, "below debug");
            tracing::debug!(target: "aria::other", "another target");
            tracing::info!("no target");
            marks::sink(0, &[3, 4, 5], true);
            (before_ns, clock.now_ns())
        });
        let Kept { marks, dropped } = kept.take();

        assert_eq!(dropped, 0);
        assert_eq!(
            marks.iter().map(|mark| &mark.kind).collect::<Vec<_>>(),
            [
                &MarkKind::Claimed,
                &MarkKind::Dequeued { segment: 2 },
                &MarkKind::Sink {
                    piece: 0,
                    words: vec![3, 4, 5],
                    per_word: true,
                },
            ]
        );
        assert!(
            marks
                .iter()
                .all(|mark| (before_ns..=after_ns).contains(&mark.at_ns)),
            "{before_ns}..={after_ns}: {marks:?}"
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn the_product_sees_marks_kept_under_the_layer() {
        use tracing_subscriber::layer::SubscriberExt;

        let subscriber =
            tracing_subscriber::registry().with(Marks::default().layer(Uptime::raw().unwrap()));

        assert!(tracing::subscriber::with_default(
            subscriber,
            marks::is_enabled
        ));
    }

    #[test]
    fn marks_past_the_cap_and_events_without_a_mark_are_counted_and_the_next_trial_starts_clean() {
        let kept = Marks::default();
        kept.start();
        for at_ns in 0..=MOST_MARKS as u64 + 1 {
            kept.keep(at_ns, Some(Mark::Dequeued { segment: at_ns }));
        }
        kept.keep(0, None);

        let full = kept.take();
        kept.start();
        let next = kept.take();

        assert_eq!((full.marks.len(), full.dropped), (MOST_MARKS, 3));
        assert_eq!((next.marks.len(), next.dropped), (0, 0));
    }
}
