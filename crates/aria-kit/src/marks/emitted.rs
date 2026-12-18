use std::fmt;
use std::time::Duration;

use tracing::field::{Field, Visit};

#[cfg(all(feature = "silero", not(target_family = "wasm")))]
use crate::speaker::Admission;

use super::TARGET;

/// Whether a subscriber keeps marks here.
pub fn is_enabled() -> bool {
    tracing::event_enabled!(target: TARGET, tracing::Level::DEBUG)
}

/// Which mark an event is, as its `mark` field spells it.
#[derive(Clone, Copy)]
enum Name {
    Requested,
    Dispatched,
    Running,
    Claimed,
    #[cfg(all(feature = "silero", not(target_family = "wasm")))]
    Admitting,
    Available,
    Finalized,
    Dequeued,
    Released,
    CorrectionStarted,
    CorrectionEnded,
    Held,
    Sink,
    PhaseTimed,
    ExecutionTimed,
}

impl Name {
    const ALL: &[Self] = &[
        Self::Requested,
        Self::Dispatched,
        Self::Running,
        Self::Claimed,
        #[cfg(all(feature = "silero", not(target_family = "wasm")))]
        Self::Admitting,
        Self::Available,
        Self::Finalized,
        Self::Dequeued,
        Self::Released,
        Self::CorrectionStarted,
        Self::CorrectionEnded,
        Self::Held,
        Self::Sink,
        Self::PhaseTimed,
        Self::ExecutionTimed,
    ];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Requested => "requested",
            Self::Dispatched => "dispatched",
            Self::Running => "running",
            Self::Claimed => "claimed",
            #[cfg(all(feature = "silero", not(target_family = "wasm")))]
            Self::Admitting => "admitting",
            Self::Available => "available",
            Self::Finalized => "finalized",
            Self::Dequeued => "dequeued",
            Self::Released => "released",
            Self::CorrectionStarted => "correction_started",
            Self::CorrectionEnded => "correction_ended",
            Self::Held => "held",
            Self::Sink => "sink",
            Self::PhaseTimed => "phase_timed",
            Self::ExecutionTimed => "execution_timed",
        }
    }
}

/// A part of a press the pipeline times itself and logs as a completed
/// dictation stage. Not a bench stage.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    Recording,
    Transcription,
    Delivery,
}

impl Phase {
    const ALL: [Self; 3] = [Self::Recording, Self::Transcription, Self::Delivery];

    const fn as_str(self) -> &'static str {
        match self {
            Self::Recording => "recording",
            Self::Transcription => "transcription",
            Self::Delivery => "delivery",
        }
    }
}

#[cfg(all(feature = "silero", not(target_family = "wasm")))]
const ADMISSIONS: [Admission; 3] = [Admission::OwnerOnly, Admission::Everyone, Admission::Spoken];

#[cfg(all(feature = "silero", not(target_family = "wasm")))]
const fn admission_name(admission: Admission) -> &'static str {
    match admission {
        Admission::OwnerOnly => "owner_only",
        Admission::Everyone => "everyone",
        Admission::Spoken => "spoken",
    }
}

/// One mark, as its emitter wrote it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Mark {
    /// The daemon decoded a request to dictate.
    Requested,
    /// The daemon's dictation actor took a press to run.
    Dispatched,
    /// A press's blocking job started.
    Running,
    /// A press claimed the microphone and its executor accepted it.
    Claimed,
    /// The press's words pass under `admission`. Under
    /// [`Admission::OwnerOnly`], the owner's tracker is ready by then.
    #[cfg(all(feature = "silero", not(target_family = "wasm")))]
    Admitting { admission: Admission },
    /// Readers can read the recording through `end`, in samples.
    Available { end: u64 },
    /// The decoder finalized `segment`, holding `words`.
    Finalized { segment: u64, words: Vec<u32> },
    /// `segment` left the hearing queue.
    Dequeued { segment: u64 },
    /// The gate released `words`.
    Released { words: Vec<u32> },
    /// A correction pass started on `words`.
    CorrectionStarted { words: Vec<u32> },
    /// The correction pass on `words` ended.
    CorrectionEnded { words: Vec<u32> },
    /// `words` wait for more context before correction can finish them.
    Held { words: Vec<u32> },
    /// Text written from `words` reached the first sink as `piece`.
    /// `per_word` says whether `words` pair one for one, in order, with the
    /// words correction started from; false once a rewrite merged them, so
    /// no word of `piece` can be told from another by its source.
    Sink {
        piece: u64,
        words: Vec<u32>,
        per_word: bool,
    },
    /// The pipeline timed `phase` as it logs it: how long the phase took,
    /// and how long after the recording ended it finished.
    PhaseTimed {
        phase: Phase,
        elapsed_ms: u64,
        after_recording_ms: Option<u64>,
    },
    /// The press's execution ended `elapsed_ms` after it began, as the
    /// pipeline logs it.
    ExecutionTimed { elapsed_ms: u64 },
}

impl Mark {
    /// The mark `event` carries. `None` for an event no emitter here wrote.
    pub fn from_event(event: &tracing::Event<'_>) -> Option<Self> {
        if event.metadata().target() != TARGET {
            return None;
        }
        let mut fields = Fields::default();
        event.record(&mut fields);
        Some(match fields.mark? {
            Name::Requested => Self::Requested,
            Name::Dispatched => Self::Dispatched,
            Name::Running => Self::Running,
            Name::Claimed => Self::Claimed,
            #[cfg(all(feature = "silero", not(target_family = "wasm")))]
            Name::Admitting => Self::Admitting {
                admission: fields.admission?,
            },
            Name::Available => Self::Available { end: fields.end? },
            Name::Finalized => Self::Finalized {
                segment: fields.segment?,
                words: fields.words?,
            },
            Name::Dequeued => Self::Dequeued {
                segment: fields.segment?,
            },
            Name::Released => Self::Released {
                words: fields.words?,
            },
            Name::CorrectionStarted => Self::CorrectionStarted {
                words: fields.words?,
            },
            Name::CorrectionEnded => Self::CorrectionEnded {
                words: fields.words?,
            },
            Name::Held => Self::Held {
                words: fields.words?,
            },
            Name::Sink => Self::Sink {
                piece: fields.piece?,
                words: fields.words?,
                per_word: fields.per_word?,
            },
            Name::PhaseTimed => Self::PhaseTimed {
                phase: fields.phase?,
                elapsed_ms: fields.elapsed_ms?,
                after_recording_ms: fields.after_recording_ms,
            },
            Name::ExecutionTimed => Self::ExecutionTimed {
                elapsed_ms: fields.elapsed_ms?,
            },
        })
    }
}

/// Emits [`Mark::Requested`].
pub fn requested() {
    tracing::debug!(target: TARGET, mark = Name::Requested.as_str());
}

/// Emits [`Mark::Dispatched`].
pub fn dispatched() {
    tracing::debug!(target: TARGET, mark = Name::Dispatched.as_str());
}

/// Emits [`Mark::Running`].
pub fn running() {
    tracing::debug!(target: TARGET, mark = Name::Running.as_str());
}

/// Emits [`Mark::Claimed`].
pub fn claimed() {
    tracing::debug!(target: TARGET, mark = Name::Claimed.as_str());
}

/// Emits [`Mark::Admitting`].
#[cfg(all(feature = "silero", not(target_family = "wasm")))]
pub fn admitting(admission: Admission) {
    tracing::debug!(
        target: TARGET,
        mark = Name::Admitting.as_str(),
        admission = admission_name(admission),
    );
}

/// Emits [`Mark::Available`].
pub(crate) fn available(end: u64) {
    tracing::debug!(target: TARGET, mark = Name::Available.as_str(), end);
}

/// Emits [`Mark::Finalized`].
pub(crate) fn finalized(segment: u64, words: &[u32]) {
    tracing::debug!(
        target: TARGET,
        mark = Name::Finalized.as_str(),
        segment,
        words = %Words(words),
    );
}

/// Emits [`Mark::Dequeued`].
pub fn dequeued(segment: u64) {
    tracing::debug!(target: TARGET, mark = Name::Dequeued.as_str(), segment);
}

/// Emits [`Mark::Released`].
#[cfg(any(test, all(feature = "silero", not(target_family = "wasm"))))]
pub(crate) fn released(words: &[u32]) {
    tracing::debug!(target: TARGET, mark = Name::Released.as_str(), words = %Words(words));
}

/// Emits [`Mark::CorrectionStarted`].
pub(crate) fn correction_started(words: &[u32]) {
    tracing::debug!(
        target: TARGET,
        mark = Name::CorrectionStarted.as_str(),
        words = %Words(words),
    );
}

/// Emits [`Mark::CorrectionEnded`].
pub(crate) fn correction_ended(words: &[u32]) {
    tracing::debug!(
        target: TARGET,
        mark = Name::CorrectionEnded.as_str(),
        words = %Words(words),
    );
}

/// Emits [`Mark::Held`].
pub(crate) fn held(words: &[u32]) {
    tracing::debug!(target: TARGET, mark = Name::Held.as_str(), words = %Words(words));
}

/// Emits [`Mark::Sink`].
pub fn sink(piece: u64, words: &[u32], per_word: bool) {
    tracing::debug!(
        target: TARGET,
        mark = Name::Sink.as_str(),
        piece,
        words = %Words(words),
        per_word,
    );
}

/// Emits [`Mark::PhaseTimed`].
pub fn phase_timed(phase: Phase, elapsed: Duration, after_recording: Option<Duration>) {
    tracing::debug!(
        target: TARGET,
        mark = Name::PhaseTimed.as_str(),
        phase = phase.as_str(),
        elapsed_ms = millis(elapsed),
        after_recording_ms = after_recording.map(millis),
    );
}

/// Emits [`Mark::ExecutionTimed`].
pub fn execution_timed(elapsed: Duration) {
    tracing::debug!(
        target: TARGET,
        mark = Name::ExecutionTimed.as_str(),
        elapsed_ms = millis(elapsed),
    );
}

/// Whole milliseconds, as the pipeline logs them.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

/// What one event's fields hold, each read as its emitter wrote it.
#[derive(Default)]
struct Fields {
    mark: Option<Name>,
    #[cfg(all(feature = "silero", not(target_family = "wasm")))]
    admission: Option<Admission>,
    phase: Option<Phase>,
    end: Option<u64>,
    segment: Option<u64>,
    piece: Option<u64>,
    elapsed_ms: Option<u64>,
    after_recording_ms: Option<u64>,
    per_word: Option<bool>,
    words: Option<Vec<u32>>,
}

impl Visit for Fields {
    fn record_u64(&mut self, field: &Field, value: u64) {
        match field.name() {
            "end" => self.end = Some(value),
            "segment" => self.segment = Some(value),
            "piece" => self.piece = Some(value),
            "elapsed_ms" => self.elapsed_ms = Some(value),
            "after_recording_ms" => self.after_recording_ms = Some(value),
            _ => {}
        }
    }

    fn record_bool(&mut self, field: &Field, value: bool) {
        if field.name() == "per_word" {
            self.per_word = Some(value);
        }
    }

    fn record_str(&mut self, field: &Field, value: &str) {
        match field.name() {
            "mark" => {
                self.mark = Name::ALL
                    .iter()
                    .copied()
                    .find(|name| name.as_str() == value);
            }
            "phase" => self.phase = Phase::ALL.into_iter().find(|phase| phase.as_str() == value),
            #[cfg(all(feature = "silero", not(target_family = "wasm")))]
            "admission" => {
                self.admission = ADMISSIONS
                    .into_iter()
                    .find(|&admission| admission_name(admission) == value);
            }
            _ => {}
        }
    }

    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        if field.name() == "words" {
            self.words = parse_words(&format!("{value:?}"));
        }
    }
}

/// Word ordinals as a field value: runs of consecutive ordinals as `a-b`,
/// separated by commas, so a segment's words take a few bytes.
struct Words<'a>(&'a [u32]);

impl fmt::Display for Words<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut rest = self.0;
        let mut first = true;
        while let Some((&start, tail)) = rest.split_first() {
            let run = tail
                .iter()
                .zip(start + 1..)
                .take_while(|(word, next)| **word == *next)
                .count();
            if !first {
                f.write_str(",")?;
            }
            first = false;
            match run {
                0 => write!(f, "{start}")?,
                _ => write!(
                    f,
                    "{start}-{}",
                    start + u32::try_from(run).unwrap_or(u32::MAX)
                )?,
            }
            rest = &tail[run..];
        }
        Ok(())
    }
}

/// The most ordinals [`parse_words`] expands one field into: hours of
/// speech, far past any segment or pass, so a corrupt field can't make its
/// reader allocate gigabytes.
const MAX_WORDS: usize = 1 << 16;

/// Reads a [`Words`] field back. `None` for anything it could not have
/// written, and for a field naming more than `MAX_WORDS` ordinals.
fn parse_words(field: &str) -> Option<Vec<u32>> {
    let mut words = Vec::new();
    if field.is_empty() {
        return Some(words);
    }
    for run in field.split(',') {
        let (start, end): (u32, u32) = match run.split_once('-') {
            Some((start, end)) => (start.parse().ok()?, end.parse().ok()?),
            None => {
                let word = run.parse().ok()?;
                (word, word)
            }
        };
        if end < start || words.last().is_some_and(|&last| start <= last) {
            return None;
        }
        let count = usize::try_from(end - start).ok()?.saturating_add(1);
        if words.len().saturating_add(count) > MAX_WORDS {
            return None;
        }
        words.extend(start..=end);
    }
    Some(words)
}

/// A subscriber that keeps marks as the bench does, for tests to scope.
#[cfg(test)]
#[derive(Clone)]
pub(crate) struct Keeping {
    level: tracing::Level,
    read: std::sync::Arc<std::sync::Mutex<Vec<Option<Mark>>>>,
}

#[cfg(test)]
impl Keeping {
    pub(crate) fn new(level: tracing::Level) -> Self {
        Self {
            level,
            read: std::sync::Arc::default(),
        }
    }

    /// What [`Mark::from_event`] made of each event kept so far.
    fn read(&self) -> Vec<Option<Mark>> {
        self.read.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl tracing::Subscriber for Keeping {
    // Asked at every callsite, a subscriber scoped to one test's thread
    // never turns marks on for another's.
    fn register_callsite(
        &self,
        _: &'static tracing::Metadata<'static>,
    ) -> tracing::subscriber::Interest {
        tracing::subscriber::Interest::sometimes()
    }

    fn enabled(&self, metadata: &tracing::Metadata<'_>) -> bool {
        metadata.target() == TARGET && *metadata.level() <= self.level
    }

    fn new_span(&self, _: &tracing::span::Attributes<'_>) -> tracing::span::Id {
        tracing::span::Id::from_u64(1)
    }

    fn record(&self, _: &tracing::span::Id, _: &tracing::span::Record<'_>) {}

    fn record_follows_from(&self, _: &tracing::span::Id, _: &tracing::span::Id) {}

    fn event(&self, event: &tracing::Event<'_>) {
        self.read.lock().unwrap().push(Mark::from_event(event));
    }

    fn enter(&self, _: &tracing::span::Id) {}

    fn exit(&self, _: &tracing::span::Id) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn word_ordinals_round_trip_as_runs() {
        for words in [vec![], vec![4], vec![3, 4, 5, 7], vec![0, 2, 3, 9, 10]] {
            let field = Words(&words).to_string();
            assert_eq!(parse_words(&field), Some(words));
        }
        assert_eq!(Words(&[3, 4, 5, 7]).to_string(), "3-5,7");
        for bad in ["5-3", "3,3", "4,2", "x", "1-"] {
            assert_eq!(parse_words(bad), None, "{bad}");
        }
    }

    #[test]
    fn a_field_naming_more_words_than_the_cap_is_refused() {
        let last = u32::try_from(MAX_WORDS).unwrap() - 1;
        assert_eq!(
            parse_words(&format!("0-{last}")).map(|words| words.len()),
            Some(MAX_WORDS)
        );
        for bad in [
            format!("0-{}", last + 1),
            format!("0-{last},{}", last + 2),
            "0-4294967295".to_owned(),
        ] {
            assert_eq!(parse_words(&bad), None, "{bad}");
        }
    }

    #[test]
    fn marks_are_enabled_only_where_a_subscriber_keeps_them() {
        assert!(!is_enabled());
        let kept = |level| tracing::subscriber::with_default(Keeping::new(level), is_enabled);
        assert!(kept(tracing::Level::DEBUG));
        assert!(!kept(tracing::Level::INFO));
    }

    #[test]
    fn every_emitter_writes_an_event_that_reads_back_as_its_mark() {
        let keeping = Keeping::new(tracing::Level::DEBUG);

        tracing::subscriber::with_default(keeping.clone(), || {
            requested();
            dispatched();
            running();
            claimed();
            #[cfg(all(feature = "silero", not(target_family = "wasm")))]
            {
                admitting(Admission::OwnerOnly);
                admitting(Admission::Everyone);
            }
            available(4_800);
            finalized(1, &[3, 4, 5, 7]);
            dequeued(1);
            released(&[3, 4]);
            correction_started(&[3, 4, 5]);
            correction_ended(&[3, 4, 5]);
            held(&[5]);
            sink(2, &[3, 4], true);
            sink(3, &[], false);
            phase_timed(Phase::Recording, Duration::from_millis(9_000), None);
            phase_timed(
                Phase::Transcription,
                Duration::from_millis(9_300),
                Some(Duration::from_millis(300)),
            );
            execution_timed(Duration::from_millis(9_310));
        });

        assert_eq!(
            keeping.read(),
            [
                Mark::Requested,
                Mark::Dispatched,
                Mark::Running,
                Mark::Claimed,
                #[cfg(all(feature = "silero", not(target_family = "wasm")))]
                Mark::Admitting {
                    admission: Admission::OwnerOnly,
                },
                #[cfg(all(feature = "silero", not(target_family = "wasm")))]
                Mark::Admitting {
                    admission: Admission::Everyone,
                },
                Mark::Available { end: 4_800 },
                Mark::Finalized {
                    segment: 1,
                    words: vec![3, 4, 5, 7],
                },
                Mark::Dequeued { segment: 1 },
                Mark::Released { words: vec![3, 4] },
                Mark::CorrectionStarted {
                    words: vec![3, 4, 5],
                },
                Mark::CorrectionEnded {
                    words: vec![3, 4, 5],
                },
                Mark::Held { words: vec![5] },
                Mark::Sink {
                    piece: 2,
                    words: vec![3, 4],
                    per_word: true,
                },
                Mark::Sink {
                    piece: 3,
                    words: Vec::new(),
                    per_word: false,
                },
                Mark::PhaseTimed {
                    phase: Phase::Recording,
                    elapsed_ms: 9_000,
                    after_recording_ms: None,
                },
                Mark::PhaseTimed {
                    phase: Phase::Transcription,
                    elapsed_ms: 9_300,
                    after_recording_ms: Some(300),
                },
                Mark::ExecutionTimed { elapsed_ms: 9_310 },
            ]
            .map(Some)
        );
    }

    #[test]
    fn an_event_no_emitter_wrote_reads_as_no_mark() {
        let keeping = Keeping::new(tracing::Level::DEBUG);

        tracing::subscriber::with_default(keeping.clone(), || {
            tracing::debug!(target: TARGET, "no mark");
            tracing::debug!(target: TARGET, mark = "unlisted", segment = 1_u64);
            tracing::debug!(target: TARGET, mark = "finalized", segment = 1_u64);
            tracing::debug!(target: TARGET, mark = "released", words = %"5-3");
            tracing::debug!(target: TARGET, mark = "admitting", admission = "nobody");
            tracing::debug!(target: TARGET, mark = "phase_timed", phase = "recording");
        });

        assert_eq!(keeping.read(), [None, None, None, None, None, None]);
    }
}
