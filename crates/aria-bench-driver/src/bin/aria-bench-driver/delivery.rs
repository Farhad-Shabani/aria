//! Delivery for latency jobs: every insertion call a press makes, and the
//! barrier that keeps the bench's field in step with each trial.
//!
//! Over stdin and stdout, in the grammar of [`BarrierLine`], once and then
//! for each trial:
//!
//! ```text
//! driver: barrier version V       the barrier version it speaks
//!
//! driver: barrier ready N         bench resets the field
//! bench:  barrier go N P          driver runs the press, typing only into process P
//! driver: barrier posted N H L    H is the SHA-256 of the text it posted, L its UTF-16 length
//! bench:  barrier sealed N        the field held that text, and its edits are kept
//! driver: N                       progress, as for every job
//! ```
//!
//! Text never crosses stdout.

use std::io::{self, BufRead, Read, Write};
use std::sync::{Arc, Mutex, PoisonError};

use aria_bench_driver::{
    AttemptOutcome, BARRIER_VERSION, BarrierLine, PlacedPiece, PostedDigest, TimelineAttempt,
};
use aria_platform::delivery::{DeliveryError, DeliveryOutcome};
use aria_voice::dictation::{Attempt, DeliveryWatch};

use crate::replay::Uptime;

/// The longest line the bench sends: the frame, `go`, a trial number and a
/// process ID, with spaces between.
const MAX_LINE: u64 = 64;

/// One trial's insertion calls, each with when it ran, what the product laid
/// out in it and how it ended. Clones share the record.
#[derive(Clone)]
pub(crate) struct Attempts {
    clock: Uptime,
    made: Arc<Mutex<Vec<TimelineAttempt>>>,
    /// The process a field trial may type into: the bench's target.
    target: Option<u32>,
}

impl Attempts {
    pub(crate) fn new(clock: Uptime) -> Self {
        Self {
            clock,
            made: Arc::default(),
            target: None,
        }
    }

    /// Refuses every effect on a target other than process `pid`.
    pub(crate) fn with_target(self, pid: u32) -> Self {
        Self {
            target: Some(pid),
            ..self
        }
    }

    /// Every call recorded so far, in order.
    pub(crate) fn take(&self) -> Vec<TimelineAttempt> {
        std::mem::take(&mut *self.made.lock().unwrap_or_else(PoisonError::into_inner))
    }
}

impl DeliveryWatch for Attempts {
    fn admit(&self, process: Option<u32>) -> Result<(), DeliveryError> {
        match self.target {
            Some(pid) if process != Some(pid) => Err(DeliveryError::TargetChanged),
            _ => Ok(()),
        }
    }

    fn now_ns(&self) -> u64 {
        self.clock.now_ns()
    }

    fn record(&self, attempt: Attempt<'_>) {
        let outcome = match attempt.outcome {
            Ok(DeliveryOutcome::Inserted) => AttemptOutcome::Inserted,
            Ok(DeliveryOutcome::Copied) => AttemptOutcome::Copied,
            Err(error) => AttemptOutcome::Refused(error.to_string()),
        };
        let layout = attempt
            .layout
            .iter()
            .map(|placed| PlacedPiece {
                piece: placed.piece,
                bytes: placed.bytes.clone(),
            })
            .collect();
        self.made
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .push(TimelineAttempt {
                start_ns: attempt.started_ns,
                end_ns: attempt.ended_ns,
                text: attempt.text.to_owned(),
                layout: Some(layout),
                outcome,
            });
    }
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum BarrierError {
    #[error("the barrier failed: {0}")]
    Io(#[from] io::Error),
    #[error("the bench closed the barrier while `{0}` was due")]
    Closed(String),
    #[error("the bench sent {found:?} while `{expected}` was due")]
    Unexpected { expected: String, found: String },
}

/// The driver's end of the barrier. Writes go to the progress stream, so a
/// field job's stdout holds barrier lines between its progress lines.
pub(crate) struct Barrier<R> {
    input: R,
}

impl<R: BufRead> Barrier<R> {
    /// Announces the barrier version on `out`, before any trial.
    pub(crate) fn open(input: R, out: &mut impl Write) -> io::Result<Self> {
        say(
            out,
            BarrierLine::Version {
                version: BARRIER_VERSION,
            },
        )?;
        Ok(Self { input })
    }

    /// Waits until the bench has reset its field for `trial`, and returns
    /// the process the trial may type into.
    pub(crate) fn ready(&mut self, out: &mut impl Write, trial: u64) -> Result<u32, BarrierError> {
        say(out, BarrierLine::Ready { trial })?;
        self.expect(&format!("barrier go {trial} PID"), |line| match line {
            BarrierLine::Go { trial: found, pid } if found == trial => Some(pid),
            _ => None,
        })
    }

    /// Waits until the bench's field holds `text`.
    pub(crate) fn posted(
        &mut self,
        out: &mut impl Write,
        trial: u64,
        text: &str,
    ) -> Result<(), BarrierError> {
        let digest = PostedDigest::from_text(text);
        say(out, BarrierLine::Posted { trial, digest })?;
        self.expect(&BarrierLine::Sealed { trial }.to_string(), |line| {
            (line == BarrierLine::Sealed { trial }).then_some(())
        })
    }

    /// Reads the next line, which `due` takes when it is the one expected.
    fn expect<T>(
        &mut self,
        expected: &str,
        due: impl FnOnce(BarrierLine) -> Option<T>,
    ) -> Result<T, BarrierError> {
        let mut line = Vec::new();
        self.input
            .by_ref()
            .take(MAX_LINE)
            .read_until(b'\n', &mut line)?;
        let unexpected = |found: &[u8]| BarrierError::Unexpected {
            expected: expected.to_owned(),
            found: String::from_utf8_lossy(found).into_owned(),
        };
        let Some(text) = line.strip_suffix(b"\n") else {
            return Err(if line.is_empty() {
                BarrierError::Closed(expected.to_owned())
            } else {
                unexpected(&line)
            });
        };
        std::str::from_utf8(text)
            .ok()
            .and_then(|text| text.parse().ok())
            .and_then(due)
            .ok_or_else(|| unexpected(text))
    }
}

fn say(out: &mut impl Write, line: BarrierLine) -> io::Result<()> {
    writeln!(out, "{line}")?;
    out.flush()
}

#[cfg(test)]
mod tests {
    use aria_voice::dictation::Placed;

    use super::*;

    #[cfg(target_os = "macos")]
    #[test]
    fn each_attempt_is_kept_with_its_outcome_and_layout() {
        let attempts = Attempts::new(Uptime::raw().unwrap());
        let placed = Placed {
            piece: 3,
            bytes: 0..2,
        };
        let refused = DeliveryError::TargetChanged;
        for (text, layout, outcome) in [
            (
                "hé🙂",
                std::slice::from_ref(&placed),
                Ok(DeliveryOutcome::Inserted),
            ),
            (" world", &[][..], Err(&refused)),
            ("copied", &[][..], Ok(DeliveryOutcome::Copied)),
        ] {
            attempts.record(Attempt {
                started_ns: attempts.now_ns(),
                ended_ns: attempts.now_ns(),
                text,
                layout,
                outcome,
            });
        }

        let attempts = attempts.take();
        let kept: Vec<_> = attempts
            .iter()
            .map(|attempt| (attempt.text.as_str(), &attempt.outcome, &attempt.layout))
            .collect();
        let laid_out = Some(vec![PlacedPiece {
            piece: 3,
            bytes: 0..2,
        }]);
        assert_eq!(
            kept,
            [
                ("hé🙂", &AttemptOutcome::Inserted, &laid_out),
                (
                    " world",
                    &AttemptOutcome::Refused(refused.to_string()),
                    &Some(Vec::new())
                ),
                ("copied", &AttemptOutcome::Copied, &Some(Vec::new())),
            ]
        );
        assert!(
            attempts
                .windows(2)
                .all(|pair| pair[0].end_ns <= pair[1].start_ns)
        );
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn a_field_trial_admits_only_the_benchs_process() {
        let clock = Uptime::raw().unwrap();
        let field = Attempts::new(clock).with_target(42);
        let memory = Attempts::new(clock);

        for process in [Some(41), None] {
            assert!(matches!(
                field.admit(process),
                Err(DeliveryError::TargetChanged)
            ));
            assert!(memory.admit(process).is_ok());
        }
        assert!(field.admit(Some(42)).is_ok());
    }

    #[test]
    fn a_trial_waits_for_go_and_reports_its_posts_by_digest() {
        let mut out = Vec::new();
        let mut barrier =
            Barrier::open(&b"barrier go 3 77\nbarrier sealed 3\n"[..], &mut out).unwrap();

        let pid = barrier.ready(&mut out, 3).unwrap();
        barrier.posted(&mut out, 3, "hé🙂").unwrap();

        assert_eq!(pid, 77);
        let posted = BarrierLine::Posted {
            trial: 3,
            digest: PostedDigest::from_text("hé🙂"),
        };
        assert_eq!(
            String::from_utf8(out).unwrap(),
            format!("barrier version {BARRIER_VERSION}\nbarrier ready 3\n{posted}\n")
        );
    }

    #[test]
    fn another_trial_a_stray_line_or_a_closed_bench_breaks_the_barrier() {
        let mut out = Vec::new();
        for (input, broken) in [
            (&b"barrier go 4 77\n"[..], "another trial"),
            (b"barrier go 3\n", "a go without a target"),
            (b"barrier sealed 3\n", "a stray line"),
            (b"go 3 77\n", "an unframed line"),
            (b"", "a closed bench"),
            (b"barrier go 3 77", "a cut-off line"),
        ] {
            let refused = Barrier::open(input, &mut out).unwrap().ready(&mut out, 3);
            assert!(refused.is_err(), "{broken}");
        }
        assert!(matches!(
            Barrier::open(&b""[..], &mut out)
                .unwrap()
                .ready(&mut out, 3),
            Err(BarrierError::Closed(_))
        ));
    }
}
