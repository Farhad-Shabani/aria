//! Hears one recording. The decoder runs on one thread; the speech detector
//! and the tracker run on another, ahead of it. Local streams skip audio
//! before the first speech (and agreement streams skip long gaps between
//! utterances); local whole-recording decodes keep short openings and skip
//! longer leading silence; server decodes read the whole recording.
//! The gate decides on the caller's thread whenever either moves, so a word
//! is released as soon as its turn is judged rather than at the decoder's
//! next step.

mod board;
mod decoder;
mod saved;
mod turns;

use std::borrow::Borrow;
use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::thread::Scope;
use std::time::{Duration, Instant};

use aria_kit::audio::{RecordingReader, canonical_duration, canonical_samples};
use aria_kit::backend::BackendError;
use aria_kit::cancel::CancelToken;
use aria_kit::speaker::{
    Admission, Decision, Gate, GateOutcome, Released, SpeakerTracker, Timeline, TurnFeed,
};
use aria_kit::transcription::{Heard, HeardUpdate};
use aria_kit::voice_activity::{LEAD_IN_FRAMES, SpeechMap, VoiceActivityDetector};

use crate::stt::{Operation, Recognizer, Transcript, TranscriptionError};
pub(crate) use board::Board;
use board::Wake;
use decoder::DecodeThread;
pub(crate) use saved::{Utterances, decode_saved};
use turns::TurnThread;
pub(crate) use turns::{Snapshot, TrackingError};

/// Names the hearing as the backend when its own decoder thread fails.
const BACKEND: &str = "hearing";

#[derive(Debug, thiserror::Error)]
pub(crate) enum HearingError {
    #[error(transparent)]
    Transcription(TranscriptionError),
    #[error(transparent)]
    Tracking(TrackingError),
}

#[cfg_attr(
    feature = "latency-bench",
    expect(
        clippy::large_enum_variant,
        reason = "word ordinals grow segments only in benchmark builds"
    )
)]
pub(crate) enum Event {
    /// The walk judged more of the recording. Only a hearing with a
    /// tracker has one.
    Timeline(Arc<Timeline>),
    Released(Released),
    /// The provisional text to show, empty to hide it.
    Preview(String),
    /// A wake that decided nothing new. A caller with work of its own, such
    /// as text waiting for its field, gets a turn during silence.
    Idle,
}

/// Whether the speaker paused long enough to release held words.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Pause {
    Heard,
    NotYet,
    /// No usable speech map, and every word is out.
    Unjudged,
}

/// Whether any word is still undecided at the gate or queued as released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Words {
    Out,
    Waiting,
}

fn words(gate: &Gate, events: &VecDeque<Event>) -> Words {
    let queued = events
        .iter()
        .any(|event| matches!(event, Event::Released(_)));
    match gate.has_undecided_words() || queued {
        true => Words::Waiting,
        false => Words::Out,
    }
}

pub(crate) struct Ended {
    pub(crate) transcript: Result<Transcript, TranscriptionError>,
    /// What hearing still owed once it ended: the walk's last timeline,
    /// which may land after the decoder's last update, then what the gate
    /// let out.
    pub(crate) events: Vec<Event>,
    /// Every word typed was the owner's, judged on a whole recording.
    pub(crate) own_voice: bool,
    /// The gate dropped a segment, so the recording can hold words that are in
    /// neither `events` nor any event before.
    pub(crate) has_dropped_words: bool,
}

#[derive(Clone, Copy)]
pub(crate) enum LeadingSilence {
    Skip,
    KeepShort,
}

pub(crate) struct Decoding<'scope, T> {
    pub(crate) operation: Operation<'scope, T>,
    pub(crate) recording: &'scope mut RecordingReader,
    pub(crate) previews: bool,
    pub(crate) leading: LeadingSilence,
}

fn lead_in<V: VoiceActivityDetector>() -> u64 {
    (LEAD_IN_FRAMES * V::FRAME_SAMPLES) as u64
}

// Decoding across short pauses preserves context for the next utterance.
const SKIPPED_GAP: u64 = canonical_samples(Duration::from_secs(3));

struct Phrase {
    start: u64,
    end: Option<u64>,
}

fn phrases(speech: &SpeechMap, from: u64) -> impl Iterator<Item = Phrase> {
    let mut utterances = speech.utterances_after(from).peekable();
    std::iter::from_fn(move || {
        let first = utterances.next()?;
        let mut end = first.end();
        while let Some(at) = end
            && let Some(next) = utterances.next_if(|next| next.start() - at < SKIPPED_GAP)
        {
            end = next.end();
        }
        Some(Phrase {
            start: first.start(),
            end,
        })
    })
}

fn start_with_lead_in(start: u64, lead_in: u64, earliest: u64) -> u64 {
    start.saturating_sub(lead_in).max(earliest)
}

/// Tracks speakers during capture so decoding can wait for the owner's turns.
/// `heard` may miss intermediate timelines or see one twice.
/// On success it always sees the final timeline.
pub(crate) fn hear_to_end<V, K>(
    feed: TurnFeed<V, K>,
    cancel: &CancelToken,
    mut heard: impl FnMut(&Timeline),
) -> Result<(Arc<Timeline>, Utterances), HearingError>
where
    V: VoiceActivityDetector + Send,
    K: SpeakerTracker + Send,
{
    std::thread::scope(|scope| {
        let board = Board::new();
        let walk = TurnThread::spawn(scope, feed, None, cancel, &board)
            .map_err(|error| HearingError::Tracking(owner_walk_failed(error)))?;
        // The walk ends with capture. A tracker that fails once someone
        // spoke ends the press early; before that, it may still be NoSpeech.
        loop {
            let (snapshot, ended) = board.next_snapshot();
            if let Some(timeline) = &snapshot.timeline {
                heard(timeline);
            }
            if snapshot.tracking_failed() && held_speech(&snapshot.speech) {
                return Err(HearingError::Tracking(TrackingError::Failed));
            }
            if ended.is_some() {
                break;
            }
        }
        let snapshot = walk.finish().map_err(HearingError::Tracking)?;
        let timeline = verdict(
            Some(&snapshot.speech),
            snapshot.timeline,
            Admission::OwnerOnly,
        )?;
        let timeline = timeline.expect("an owner-only verdict keeps its timeline");
        Ok((timeline, Utterances::heard_by::<V>(snapshot.speech)))
    })
}

pub(crate) fn hear_saved<V: VoiceActivityDetector, K: SpeakerTracker>(
    mut feed: TurnFeed<V, K>,
    admission: Admission,
    cancel: &CancelToken,
) -> Result<(Option<Timeline>, Utterances), HearingError> {
    let stopped = || {
        cancel
            .is_cancelled()
            .then_some(HearingError::Tracking(TrackingError::Cancelled))
    };
    // Paced in pieces, so a long recording is never scored in one step
    // between two cancel checks.
    let piece = canonical_samples(turns::PIECE);
    let mut through = feed.held_from();
    loop {
        if let Some(error) = stopped() {
            return Err(error);
        }
        through += piece;
        if !feed.hear_through(through) {
            break;
        }
    }
    if let Some(error) = stopped() {
        return Err(error);
    }
    feed.hear_rest();
    let timeline = verdict(Some(feed.speech()), feed.timeline(), admission)?.cloned();
    let speech = Arc::new(feed.speech().clone());
    Ok((timeline, Utterances::heard_by::<V>(speech)))
}

/// How a hearing ends once all of it is heard. Under spoken admission it
/// never fails: the gate drops what has no speech under it, and a broken
/// timeline only leaves voices unlabeled. Otherwise a recording without speech
/// is `NoSpeech`, whatever became of its voices. Then, under owner-only
/// admission, a missing or broken timeline fails it: none of the owner's
/// words can be judged. `speech` is `None` when no detector ran, which
/// counts as speech. Under admission of everyone, no timeline comes back.
fn verdict<T: Borrow<Timeline>>(
    speech: Option<&SpeechMap>,
    timeline: Option<T>,
    admission: Admission,
) -> Result<Option<T>, HearingError> {
    if admission != Admission::Spoken && speech.is_some_and(|speech| !held_speech(speech)) {
        return Err(HearingError::Transcription(TranscriptionError::NoSpeech));
    }
    match admission {
        Admission::Everyone => Ok(None),
        Admission::Spoken => Ok(timeline),
        Admission::OwnerOnly => match timeline {
            Some(timeline) if !timeline.borrow().is_broken() => Ok(Some(timeline)),
            _ => Err(HearingError::Tracking(TrackingError::Failed)),
        },
    }
}

/// Without its thread nothing can be judged, so none of the owner's words
/// pass.
fn owner_walk_failed(error: std::io::Error) -> TrackingError {
    tracing::error!(%error, "the turn thread did not start");
    TrackingError::Spawn(error)
}

/// Whether `speech` holds speech before `at`. A decoder can name words in
/// silence that look like real ones, so the audio decides. A map that could
/// not be judged counts as speech: losing words is worse than letting words
/// decoded from silence through.
fn held_speech_before(speech: &SpeechMap, at: u64) -> bool {
    if speech.is_broken() {
        tracing::warn!("the recording could not be judged for speech; its words pass");
        return true;
    }
    speech.speech_before(at) > 0
}

fn resumptions(
    speech: &SpeechMap,
    window: Range<u64>,
    wait: Duration,
) -> impl Iterator<Item = u64> {
    let wait = canonical_samples(wait);
    speech
        .utterances_after(window.start)
        .map(|utterance| utterance.start())
        .take_while(move |&at| at < window.end)
        .filter(move |&at| {
            at >= window.start
                && speech.speech_from().is_some_and(|first| first < at)
                && at
                    .checked_sub(wait)
                    .is_some_and(|start| speech.speech(&(start..at)) == 0)
        })
}

pub(crate) struct PhraseReader<'a> {
    board: &'a Board,
    checked_to: Option<u64>,
}

impl<'a> PhraseReader<'a> {
    pub(crate) fn new(board: &'a Board) -> Self {
        Self {
            board,
            checked_to: None,
        }
    }

    pub(crate) fn for_each<E>(
        &mut self,
        heard: Heard,
        mut deliver: impl FnMut(Heard, bool) -> Result<(), E>,
    ) -> Result<(), E> {
        let Some(wait) = self.board.pause else {
            return deliver(heard, false);
        };
        let Some(speech) = self.board.speech() else {
            return deliver(heard, false);
        };
        let window = heard.segment.span().unwrap_or_else(|| heard.window.clone());
        let first = heard
            .segment
            .word_sources()
            .and_then(|mut words| words.next());
        let from = self.checked_to.unwrap_or(window.start);
        let follows_words = self.checked_to.is_some();
        let end = if first.is_some() {
            // An instantaneous last word can sit exactly at the span's end.
            window.end.saturating_add(1)
        } else {
            window.end
        };
        let mut pauses = resumptions(&speech, from..end, wait).peekable();
        self.checked_to = Some(from.max(window.end));
        if pauses.peek().is_none() {
            return deliver(heard, false);
        }
        if first.is_none() {
            // Untimed windows can include every earlier decode. Only newly
            // covered speech on both sides leaves the cut inside these words.
            let start = window.start.max(from);
            if !pauses.any(|at| start < at && speech.speech(&(start..at)) > 0) {
                return deliver(heard, follows_words);
            }
        }
        let mut checked_end = window.end;
        let mut advance = |word: &Range<u64>| {
            // Closing silence still belongs to the earlier utterance. A
            // word opening in the next one's lead-in belongs to that one.
            let at = speech
                .utterances_after(word.start)
                .next()
                .filter(|utterance| utterance.start() < word.end)
                .map_or(word.start, |utterance| word.start.max(utterance.start()));
            let mut crossed = false;
            while let Some(pause) = pauses.next_if(|&pause| pause <= at) {
                crossed = true;
                // Only a consumed resumption excludes the endpoint from the next snapshot.
                checked_end = checked_end.max(pause.saturating_add(1));
            }
            // A word can run past the next pause without starting a new phrase.
            let next = pauses.peek().copied();
            self.checked_to = Some(next.unwrap_or(checked_end));
            (crossed, next.is_some())
        };
        let after_pause = if let Some(first) = first {
            let (crossed, more) = advance(first);
            if !more {
                return deliver(heard, follows_words && crossed);
            }
            follows_words && crossed
        } else {
            follows_words
        };
        let parts = heard.segment.split_by_source(|_, right| advance(right).0);
        for (index, segment) in parts.enumerate() {
            let span = segment.span().filter(|_| heard.span.is_some());
            let window = span.clone().unwrap_or_else(|| heard.window.clone());
            deliver(
                Heard {
                    segment,
                    span,
                    window,
                },
                after_pause || index != 0,
            )?;
        }
        Ok(())
    }
}

/// Requires decoding to reach the silence window and the speech map to cover
/// `decoded_to`.
fn paused(speech: Option<&SpeechMap>, decoded_to: u64, words: Words, wait: Duration) -> Pause {
    if words == Words::Waiting {
        return Pause::NotYet;
    }
    let Some(speech) = speech.filter(|speech| !speech.is_broken()) else {
        return Pause::Unjudged;
    };
    let reached = speech.reached();
    let Some(silent_from) = reached.checked_sub(canonical_samples(wait)) else {
        return Pause::NotYet;
    };
    if (silent_from..=reached).contains(&decoded_to) && speech.speech(&(silent_from..reached)) == 0
    {
        Pause::Heard
    } else {
        Pause::NotYet
    }
}

fn held_speech(speech: &SpeechMap) -> bool {
    if held_speech_before(speech, speech.reached()) {
        return true;
    }
    tracing::info!("no speech detected in the recording; its words are dropped");
    false
}

pub(crate) struct Hearing<'scope> {
    board: Arc<Board>,
    decoder: DecodeThread<'scope>,
    turns: Option<TurnThread<'scope>>,
    gate: Gate,
    events: VecDeque<Event>,
    /// Whether speech was heard before `decoded_to`. Words finalized before it
    /// were decoded from silence.
    spoken: bool,
    unspoken: usize,
    has_dropped_words: bool,
    trusted: Vec<String>,
    /// The last timeline shown, so each one shows once.
    shown: Option<Arc<Timeline>>,
    /// The decoder has sent its last update.
    done: bool,
    /// The earliest audio the decoder may still send a segment from.
    retained_from: u64,
    decoded_to: u64,
    pending: bool,
    /// No later words start before here. When the engine gives words no times,
    /// this is only the start of their audio.
    finalized_to: u64,
}

impl<'scope> Hearing<'scope> {
    /// Starts both threads on `board`. `admission` decides which words the
    /// gate releases. `cancel` is the board's token the decoder's operation
    /// started with.
    pub(crate) fn start<'env, T, V, K>(
        scope: &'scope Scope<'scope, 'env>,
        decoding: Decoding<'scope, T>,
        feed: Option<TurnFeed<V, K>>,
        admission: Admission,
        board: &Arc<Board>,
        cancel: &CancelToken,
    ) -> Result<Self, HearingError>
    where
        T: Recognizer,
        V: VoiceActivityDetector + Send + 'scope,
        K: SpeakerTracker + Send + 'scope,
    {
        let from = feed
            .as_ref()
            .map_or(decoding.recording.held_from(), TurnFeed::held_from);
        // Only the owner's words wait for their turns. Otherwise a tracker
        // that falls behind costs labels, not words.
        let max_lag = match admission {
            Admission::OwnerOnly => None,
            Admission::Everyone | Admission::Spoken => Some(turns::MAX_LABELING_LAG),
        };
        let turns = match feed {
            Some(feed) => {
                match TurnThread::spawn(scope, feed, max_lag, cancel, board) {
                    Ok(turns) => Some(turns),
                    Err(error) if admission == Admission::OwnerOnly => {
                        return Err(HearingError::Tracking(owner_walk_failed(error)));
                    }
                    // The speech check fails open: every word still goes out.
                    Err(error) => {
                        tracing::warn!(%error, "the turn thread did not start; speech goes unchecked");
                        None
                    }
                }
            }
            None => None,
        };
        // Only a walk can say where speech starts.
        let lead_in = turns.is_some().then_some(lead_in::<V>());
        let decoder = DecodeThread::spawn(
            scope,
            decoding.operation,
            decoding.recording,
            decoding.previews,
            lead_in,
            decoding.leading,
            Arc::clone(board),
        )
        .map_err(|error| {
            tracing::error!(%error, "the decoder thread did not start");
            HearingError::Transcription(TranscriptionError::Inference {
                backend: BACKEND,
                source: BackendError::engine(error),
            })
        })?;
        Ok(Self {
            board: Arc::clone(board),
            decoder,
            // Under spoken admission the gate drops segments with no
            // speech under them, so none are unspoken.
            spoken: admission == Admission::Spoken,
            turns,
            gate: Gate::new(admission, from),
            events: VecDeque::new(),
            unspoken: 0,
            has_dropped_words: false,
            trusted: Vec::new(),
            shown: None,
            done: false,
            retained_from: from,
            decoded_to: from,
            pending: false,
            finalized_to: from,
        })
    }

    /// The next thing to act on, waiting until something happens. `None`
    /// once the decoder is done: what is still held comes with [`Self::finish`].
    pub(crate) fn next(&mut self) -> Result<Option<Event>, HearingError> {
        self.next_until(None)
    }

    /// Like [`Self::next`], giving [`Event::Idle`] once `deadline` passes
    /// with nothing else to act on.
    pub(crate) fn next_until(
        &mut self,
        deadline: Option<Instant>,
    ) -> Result<Option<Event>, HearingError> {
        loop {
            if let Some(event) = self.events.pop_front() {
                return Ok(Some(event));
            }
            if self.done {
                return Ok(None);
            }
            match self.board.next_wake(deadline) {
                Wake::Decoded(decoded) => {
                    if let Some(update) = decoded.update {
                        self.take(update, decoded.decoded_to)?;
                    }
                    self.retained_from = decoded.retained_from;
                    self.decoded_to = decoded.decoded_to;
                    self.pending = decoded.pending;
                }
                Wake::Snapshot => {}
                Wake::DecoderDone => self.done = true,
                Wake::Due => return Ok(Some(Event::Idle)),
            }
            let snapshot = self.turns.is_some().then(|| self.board.snapshot());
            // Queued ahead of what the gate releases, so whose voice it is
            // shows before their words do. A word that woke this thread may
            // have waited on a timeline the walk published meanwhile.
            if let Some(timeline) = snapshot
                .as_ref()
                .and_then(|snapshot| snapshot.timeline.clone())
                && !self
                    .shown
                    .as_ref()
                    .is_some_and(|shown| Arc::ptr_eq(shown, &timeline))
            {
                self.shown = Some(Arc::clone(&timeline));
                self.events.push_back(Event::Timeline(timeline));
            }
            if self.gate.admission() == Admission::OwnerOnly
                && snapshot.as_ref().is_some_and(Snapshot::tracking_failed)
            {
                return Err(HearingError::Tracking(TrackingError::Failed));
            }
            self.decide(snapshot.as_ref());
            self.forget_decided();
            if self.events.is_empty() && !self.done {
                return Ok(Some(Event::Idle));
            }
        }
    }

    pub(crate) fn pause(&self) -> Pause {
        let Some(wait) = self.board.pause else {
            return Pause::NotYet;
        };
        if self.pending {
            return Pause::NotYet;
        }
        let snapshot = self.turns.as_ref().map(|_| self.board.snapshot());
        let speech = snapshot.as_ref().map(|snapshot| &*snapshot.speech);
        paused(
            speech,
            self.decoded_to,
            words(&self.gate, &self.events),
            wait,
        )
    }

    /// The longest the recording has gone without speech, as far as the
    /// speech detector has scored. `None` without a working speech map.
    /// `spoken_to` is where speech in the session's other recording last ended.
    pub(crate) fn longest_quiet(&self, spoken_to: Option<u64>) -> Option<Duration> {
        let speech = self.speech()?;
        let quiet = match spoken_to {
            None => speech.longest_quiet(),
            Some(spoken_to) => speech
                .reached()
                .saturating_sub(spoken_to.max(speech.quiet_from())),
        };
        Some(canonical_duration(quiet))
    }

    pub(crate) fn spoken_to(&self) -> Option<u64> {
        self.speech().map(|speech| speech.quiet_from())
    }

    /// No segment still to come starts before here.
    pub(crate) fn settled_to(&self) -> u64 {
        let undecided = self.gate.undecided_from().unwrap_or(u64::MAX);
        let queued = self.events.iter().filter_map(|event| match event {
            Event::Released(released) => Some(released.heard.window.start),
            Event::Timeline(_) | Event::Preview(_) | Event::Idle => None,
        });
        let undecided = queued.fold(undecided, u64::min);
        // The decoder keeps audio long after its words are final.
        let known_to = self.retained_from.max(self.finalized_to);
        let unheard = self.speech().map_or(known_to, |speech| {
            let next = speech.utterance_after(known_to);
            next.map_or(speech.reached(), |next| next.start())
        });
        undecided.min(unheard.max(known_to))
    }

    fn speech(&self) -> Option<Arc<SpeechMap>> {
        self.turns.as_ref()?;
        let speech = self.board.snapshot().speech;
        (!speech.is_broken()).then_some(speech)
    }

    /// Waits for both threads, and decides what is still held.
    pub(crate) fn finish(self) -> Result<Ended, HearingError> {
        let Self {
            decoder,
            turns,
            mut gate,
            unspoken,
            has_dropped_words,
            trusted,
            ..
        } = self;
        let transcript = decoder.finish().unwrap_or_else(|| {
            Err(TranscriptionError::Inference {
                backend: BACKEND,
                source: BackendError::Engine("the decoder panicked".into()),
            })
        });
        // Joining the walk before capture ends can wait forever. Only a
        // dispute deferred to EOF still owes the gate its final snapshot.
        let transcript = match transcript {
            Err(error) if !error.was_deferred_to_end() => {
                return Err(HearingError::Transcription(error));
            }
            result => result,
        };
        let admission = gate.admission();
        let snapshot = match turns {
            Some(turns) if admission == Admission::OwnerOnly => Some(turns.finish()),
            Some(turns) => Some(turns.finish_speech()),
            None => None,
        }
        .transpose()
        .map_err(HearingError::Tracking)?;
        let last = snapshot
            .as_ref()
            .and_then(|snapshot| snapshot.timeline.clone());
        let speech = snapshot.as_ref().map(|snapshot| &*snapshot.speech);
        let timeline = verdict(speech, last.as_deref(), admission)?;
        let (decision, own_voice) = match (admission, timeline) {
            (Admission::OwnerOnly, Some(timeline)) => {
                (gate.decide(timeline, speech), timeline.admitted_is_owner())
            }
            // What waited for the speech map to reach it goes out now.
            (Admission::Spoken, timeline) => {
                let unheard = Timeline::default();
                let timeline = timeline.unwrap_or(&unheard);
                (gate.decide(timeline, speech), false)
            }
            (Admission::OwnerOnly | Admission::Everyone, _) => (Decision::default(), false),
        };
        let transcript = match gate.finish() {
            GateOutcome::Unresolved | GateOutcome::MixedWithReleased => {
                Err(TranscriptionError::incomplete(None))
            }
            GateOutcome::MixedOnly => transcript.and(Err(TranscriptionError::NoSpeech)),
            GateOutcome::Complete if unspoken > 0 && transcript.is_ok() => {
                tracing::debug!(
                    segments = unspoken,
                    "segments decoded before speech was heard dropped"
                );
                Ok(Transcript::new(trusted.join(" ")).map_err(HearingError::Transcription)?)
            }
            GateOutcome::Complete => transcript,
        };
        let events = last
            .map(Event::Timeline)
            .into_iter()
            .chain(decision.released.into_iter().map(Event::Released))
            .collect();
        Ok(Ended {
            transcript,
            events,
            own_voice,
            has_dropped_words: has_dropped_words || !decision.dropped.is_empty(),
        })
    }

    fn take(&mut self, update: HeardUpdate, decoded_to: u64) -> Result<(), HearingError> {
        // Owner words wait for turns through `decoded_to`, so previews are
        // never judged on stale turns. Names never wait.
        if self.gate.admission() == Admission::OwnerOnly
            && let Some(turns) = &self.turns
        {
            turns
                .heard_through(decoded_to)
                .map_err(HearingError::Tracking)?;
        }
        if !self.spoken {
            self.spoken = self.spoken_by(decoded_to)?;
        }
        match update {
            HeardUpdate::Finalized(_) if !self.spoken => self.unspoken += 1,
            HeardUpdate::Provisional { .. } if !self.spoken => {}
            HeardUpdate::Finalized(heard) => {
                let end = heard
                    .span
                    .as_ref()
                    .map_or(heard.window.start, |span| span.end);
                self.finalized_to = self.finalized_to.max(end);
                // Read only to rebuild a transcript that started with words decoded from silence.
                if self.unspoken > 0 {
                    self.trusted.push(heard.segment.as_str().to_owned());
                }
                self.gate.hold(heard);
            }
            HeardUpdate::Provisional {
                text,
                source_window,
            } => self.gate.propose(text, source_window, decoded_to),
        }
        Ok(())
    }

    fn spoken_by(&self, decoded_to: u64) -> Result<bool, HearingError> {
        let Some(turns) = &self.turns else {
            return Ok(true);
        };
        let speech = turns
            .speech_through(decoded_to)
            .map_err(HearingError::Tracking)?;
        Ok(held_speech_before(&speech, decoded_to))
    }

    /// Without a tracker, an empty timeline names nobody.
    fn decide(&mut self, snapshot: Option<&Snapshot>) {
        let unheard = Timeline::default();
        let timeline = snapshot
            .and_then(|snapshot| snapshot.timeline.as_deref())
            .unwrap_or(&unheard);
        let speech = snapshot.map(|snapshot| &*snapshot.speech);
        let decision = self.gate.decide(timeline, speech);
        self.has_dropped_words |= !decision.dropped.is_empty();
        if let Some(preview) = decision.preview {
            self.events.push_back(Event::Preview(preview));
        }
        self.events
            .extend(decision.released.into_iter().map(Event::Released));
    }

    /// Lets the walk forget audio before both the oldest held segment and
    /// the decoder's retained audio. Only a system transcription forgets.
    fn forget_decided(&self) {
        if self.gate.admission() == Admission::Spoken && self.turns.is_some() {
            let undecided = self.gate.undecided_from().unwrap_or(u64::MAX);
            self.board.decided_before(undecided.min(self.retained_from));
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;
    use std::sync::mpsc::{Receiver, channel};
    use std::time::{Duration, Instant};

    use aria_kit::audio::Recording;
    use aria_kit::speaker::{LevelSegmenter, VoiceprintTracker};
    use aria_kit::transcription::{
        OperationSource, OperationStep, TranscriptSegment, TranscriptUpdate,
    };
    use aria_kit::voice_activity::SpeechDetector;

    use super::*;
    use crate::dictation::testing::{Loud, Operations};
    use crate::speaker::testing::{OWN, Voice, diarizer, tracker};
    use crate::stt::{Language, Streaming, Transcription};

    const SECOND: u64 = 16_000;

    /// Starts a hearing of `recording` under `admission`, decoded by
    /// `recognizer`, with `tracker` judging voices, and hands it to `act`.
    fn hearing<R>(
        recognizer: impl Recognizer,
        mut recording: RecordingReader,
        tracker: Option<VoiceprintTracker<'_, Voice, LevelSegmenter>>,
        admission: Admission,
        act: impl FnOnce(Hearing<'_>) -> R,
    ) -> R {
        let transcription = Transcription::<_, Streaming>::delegated(recognizer);
        let speech = SpeechDetector::new(Loud, recording.held_from());
        let feed = TurnFeed::start(&mut recording, speech, tracker);
        let board = Board::new();
        let cancel = board.token(|| false);
        let operation = transcription
            .start_with(&Language::Automatic, &cancel)
            .unwrap();
        std::thread::scope(|scope| {
            let decoding = Decoding {
                operation,
                recording: &mut recording,
                previews: false,
                leading: LeadingSilence::Skip,
            };
            let hearing =
                Hearing::start(scope, decoding, Some(feed), admission, &board, &cancel).unwrap();
            act(hearing)
        })
    }

    /// Finalizes "hello" at once, then stalls until `go_on` says to.
    fn stalling(go_on: Receiver<()>) -> impl Recognizer {
        let go_on = Mutex::new(Some(go_on));
        Operations(move |_: &CancelToken| {
            let go_on = go_on.lock().unwrap().take().expect("one operation");
            let mut step = 0;
            OperationSource::new("stalling", move |_, _| {
                step += 1;
                if step == 1 {
                    // Decoded up to the word's end: its turn is not stable there.
                    let word = SECOND..3 * SECOND / 2;
                    let hello = TranscriptSegment::new("hello", Some(word.clone()))?
                        .with_word_spans(vec![word.clone()])?;
                    return Ok(OperationStep::Update {
                        update: TranscriptUpdate::Finalized(hello),
                        retained_from: 0,
                        decoded_to: word.end,
                        completed: None,
                    });
                }
                let _ = go_on.recv();
                Ok(OperationStep::Complete {
                    transcript: Transcript::new("hello")?,
                    retained_from: 0,
                    decoded_to: 3 * SECOND,
                })
            })
        })
    }

    #[test]
    fn an_owner_word_is_released_while_the_decoder_stalls() {
        let (go_on, waiting) = channel();
        let (recording, mut writer) = Recording::open();
        writer.push(&[0.5; 3 * SECOND as usize]);
        let mut diarizer = diarizer(Voice(OWN));
        let started = Instant::now();
        let unblock = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            let _ = go_on.send(());
        });

        hearing(
            stalling(waiting),
            recording,
            Some(tracker(&mut diarizer, 0)),
            Admission::OwnerOnly,
            |mut hearing| {
                let mut ring_first = false;
                let released = loop {
                    match hearing.next().unwrap() {
                        Some(Event::Timeline(_)) => ring_first = true,
                        Some(Event::Released(released)) => break released,
                        Some(Event::Idle) => {}
                        Some(Event::Preview(_)) | None => panic!("the word is released"),
                    }
                };
                assert!(ring_first, "whose voice it is shows before the words");
                assert_eq!(released.heard.segment.as_str(), "hello");
                assert!(
                    started.elapsed() < Duration::from_secs(2),
                    "released before the decoder's next step"
                );

                writer.finish();
                while hearing.next().unwrap().is_some() {}
                assert!(hearing.finish().unwrap().own_voice);
            },
        );
        unblock.join().unwrap();
    }

    const WAIT: Duration = Duration::from_millis(1500);

    /// A speech map with one loud or quiet second per entry.
    fn speech(seconds: &[bool]) -> SpeechMap {
        let mut detector = SpeechDetector::new(Loud, 0);
        for &loud in seconds {
            let level = if loud { 0.5 } else { 0.0 };
            detector.hear(&[level; SECOND as usize]).unwrap();
        }
        detector.map().clone()
    }

    fn phrase_board(speech: SpeechMap) -> Arc<Board> {
        let board = Board::with_pause(Some(WAIT));
        board.start_walk(
            RecordingReader::from_samples(&[]).waker(),
            Snapshot {
                speech: Arc::new(speech),
                timeline: None,
            },
        );
        board
    }

    fn timed(text: &str, spans: Vec<Range<u64>>) -> Heard {
        let window = spans.iter().map(|span| span.start).min().unwrap()
            ..spans.iter().map(|span| span.end).max().unwrap();
        Heard {
            segment: TranscriptSegment::new(text, Some(window.clone()))
                .unwrap()
                .with_word_spans(spans)
                .unwrap(),
            span: Some(window.clone()),
            window,
        }
    }

    #[test]
    fn a_word_in_closing_silence_stays_before_the_pause_and_a_lead_in_opens_the_next_phrase() {
        let board = phrase_board(speech(&[true, false, false, true]));
        let resumed = 3 * SECOND;
        let first_utterance = board.snapshot().speech.utterance_after(0).unwrap();
        let closed = first_utterance.end().unwrap();
        let late = SECOND + 240..SECOND + 480;
        let opening = resumed - 2_048..resumed + 800;
        let next = resumed + 800..resumed + 1_600;
        for updates in [
            vec![timed(
                "last first next",
                vec![late.clone(), opening.clone(), next.clone()],
            )],
            vec![timed(
                "last first next",
                vec![closed..opening.start, opening.clone(), next.clone()],
            )],
            vec![
                timed("last", std::iter::once(late.start..opening.end).collect()),
                timed("first next", vec![opening.clone(), next.clone()]),
            ],
            vec![
                timed("last", vec![late]),
                timed("first", vec![opening]),
                timed("next", vec![next]),
            ],
        ] {
            let mut phrases = PhraseReader::new(&board);
            let mut words = Vec::new();
            for heard in updates {
                phrases
                    .for_each(heard, |heard, after_pause| {
                        for (index, word) in heard.segment.as_str().split_whitespace().enumerate() {
                            words.push((word.to_owned(), index == 0 && after_pause));
                        }
                        Ok::<_, ()>(())
                    })
                    .unwrap();
            }
            assert_eq!(
                words,
                [
                    ("last".into(), false),
                    ("first".into(), true),
                    ("next".into(), false)
                ]
            );
        }
    }

    fn push_phrases(
        reader: &mut PhraseReader<'_>,
        heard: Heard,
        phrases: &mut Vec<(String, bool)>,
    ) {
        reader
            .for_each(heard, |heard, after_pause| {
                phrases.push((heard.segment.into_text(), after_pause));
                Ok::<_, ()>(())
            })
            .unwrap();
    }

    #[test]
    fn an_instantaneous_opener_at_the_segment_end_crosses_the_pause_once() {
        let board = phrase_board(speech(&[true, false, false, true]));
        let resumed = 3 * SECOND;
        let late = resumed - 800..resumed;
        let next = resumed..resumed + 800;
        let mut reader = PhraseReader::new(&board);
        let mut phrases = Vec::new();
        for heard in [
            timed("late first", vec![late, resumed..resumed]),
            timed("next", vec![next]),
        ] {
            push_phrases(&mut reader, heard, &mut phrases);
        }
        assert_eq!(
            phrases,
            [
                ("late".into(), false),
                ("first".into(), true),
                ("next".into(), false),
            ]
        );
    }

    #[test]
    fn a_new_snapshot_can_reveal_a_pause_at_the_previous_segment_end() {
        let board = phrase_board(speech(&[true, false, false, true, false, false]));
        let end = 6 * SECOND;
        let mut reader = PhraseReader::new(&board);
        let mut phrases = Vec::new();
        let before = 0..SECOND;
        let middle = 3 * SECOND..end;
        push_phrases(&mut reader, timed("before", vec![before]), &mut phrases);
        push_phrases(&mut reader, timed("middle", vec![middle]), &mut phrases);
        board.publish(Snapshot {
            speech: Arc::new(speech(&[true, false, false, true, false, false, true])),
            timeline: None,
        });
        push_phrases(
            &mut reader,
            timed("after pair", vec![end..end + 800, 0..end + 800]),
            &mut phrases,
        );
        assert_eq!(
            phrases,
            [
                ("before".into(), false),
                ("middle".into(), true),
                ("after pair".into(), true),
            ]
        );
    }

    #[test]
    fn overlapping_untimed_windows_cross_each_pause_once_without_retiming_the_audio() {
        let board = phrase_board(speech(&[
            true, false, false, true, true, false, false, true,
        ]));
        let mut reader = PhraseReader::new(&board);
        let mut phrases = Vec::new();
        for (text, window) in [
            ("before", 0..SECOND),
            ("first pair", 0..4 * SECOND),
            ("late", 0..4 * SECOND),
            ("still together", SECOND..5 * SECOND),
            ("another pair", 0..8 * SECOND),
        ] {
            let heard = Heard {
                segment: TranscriptSegment::new(text, None)
                    .unwrap()
                    .with_source_window(window.clone())
                    .unwrap(),
                span: None,
                window: window.clone(),
            };
            reader
                .for_each(heard, |heard, after_pause| {
                    assert_eq!(heard.window, window);
                    assert!(heard.span.is_none());
                    phrases.push((heard.segment.into_text(), after_pause));
                    Ok::<_, ()>(())
                })
                .unwrap();
        }
        assert_eq!(
            phrases,
            [
                ("before".into(), false),
                ("first pair".into(), true),
                ("late".into(), false),
                ("still together".into(), false),
                ("another pair".into(), true),
            ]
        );
    }

    #[test]
    fn held_words_wait_while_speech_goes_on() {
        let map = speech(&[true, true, true]);
        assert_eq!(
            paused(Some(&map), 3 * SECOND, Words::Out, WAIT),
            Pause::NotYet
        );
    }

    #[test]
    fn a_pause_in_the_audio_releases_held_words() {
        let map = speech(&[true, false, false]);
        assert_eq!(
            paused(Some(&map), 3 * SECOND, Words::Out, WAIT),
            Pause::Heard
        );
    }

    #[test]
    fn a_decoder_behind_the_pause_keeps_words_held() {
        let map = speech(&[true, false, false]);
        assert_eq!(paused(Some(&map), SECOND, Words::Out, WAIT), Pause::NotYet);
    }

    #[test]
    fn a_pause_ahead_of_a_capped_decoder_keeps_words_held() {
        use aria_kit::transcription::{Cadence, Hypothesis, TimedWord};
        use std::sync::atomic::{AtomicUsize, Ordering};

        use crate::dictation::testing::Hypotheses;

        let (release_next, wait_next) = channel();
        let wait_next = Mutex::new(Some(wait_next));
        let calls = AtomicUsize::new(0);
        let recognizer = Hypotheses(move |_window: &[f32]| {
            let call = calls.fetch_add(1, Ordering::Relaxed);
            if call == 0 {
                return Ok(Hypothesis::with_words(
                    "aria",
                    vec![TimedWord {
                        start: 0.1,
                        end: 0.5,
                    }],
                ));
            }
            if call == 1
                && let Some(wait) = wait_next.lock().unwrap().take()
            {
                let _ = wait.recv();
            }
            Ok(Hypothesis::with_words(
                "hyphen kit",
                vec![
                    TimedWord {
                        start: 0.1,
                        end: 0.4,
                    },
                    TimedWord {
                        start: 0.45,
                        end: 0.7,
                    },
                ],
            ))
        });

        let mut samples = vec![0.5; 2 * SECOND as usize];
        samples.extend(vec![0.0; 2 * SECOND as usize]);
        let mut recording = RecordingReader::from_samples(&samples);
        let speech = SpeechDetector::new(Loud, recording.held_from());
        let feed = TurnFeed::start(
            &mut recording,
            speech,
            None::<VoiceprintTracker<'_, Voice, LevelSegmenter>>,
        );
        let board = Board::with_pause(Some(WAIT));
        let cancel = board.token(|| false);
        let transcription = Transcription::agreement(Cadence::from_millis(500, 1_000), recognizer);
        let operation = transcription
            .start_with(&Language::Automatic, &cancel)
            .unwrap();

        std::thread::scope(|scope| {
            let decoding = Decoding {
                operation,
                recording: &mut recording,
                previews: false,
                leading: LeadingSilence::Skip,
            };
            let mut hearing = Hearing::start(
                scope,
                decoding,
                Some(feed),
                Admission::Everyone,
                &board,
                &cancel,
            )
            .unwrap();
            // Drop before `hearing` on panic so the decoder unblocks before joining.
            let release_next = release_next;

            let mut released_aria = false;
            loop {
                match hearing.next().unwrap() {
                    Some(Event::Released(released))
                        if released.heard.segment.as_str() == "aria" =>
                    {
                        released_aria = true;
                    }
                    Some(_) => {}
                    None => panic!("decoder finished before being unblocked"),
                }
                if released_aria && board.snapshot().speech.reached() == 4 * SECOND {
                    break;
                }
            }

            assert_eq!(hearing.pause(), Pause::NotYet);

            let _ = release_next.send(());
            while hearing.next().unwrap().is_some() {}
            assert_eq!(hearing.pause(), Pause::Heard);
            hearing.finish().unwrap();
        });
    }

    #[test]
    fn a_pause_is_heard_once_the_decoder_only_waits_for_more_speech() {
        use aria_kit::transcription::Cadence;

        use crate::dictation::testing::{Hypotheses, timed};

        let (mut recording, mut writer) = Recording::open();
        let feed = TurnFeed::start(
            &mut recording,
            SpeechDetector::new(Loud, 0),
            None::<VoiceprintTracker<'_, Voice, LevelSegmenter>>,
        );
        let recognizer = Hypotheses(|_: &[f32]| Ok(timed("twenty", &[(0.1, 0.9)])));
        let board = Board::with_pause(Some(WAIT));
        let cancel = board.token(|| false);
        let transcription = Transcription::agreement(Cadence::from_millis(500, 20_000), recognizer);
        let operation = transcription
            .start_with(&Language::Automatic, &cancel)
            .unwrap();

        std::thread::scope(|scope| {
            let decoding = Decoding {
                operation,
                recording: &mut recording,
                previews: false,
                leading: LeadingSilence::Skip,
            };
            let mut hearing = Hearing::start(
                scope,
                decoding,
                Some(feed),
                Admission::Everyone,
                &board,
                &cancel,
            )
            .unwrap();
            writer.push(&[0.5; SECOND as usize]);
            writer.push(&[0.0; 6 * SECOND as usize]);

            let deadline = Instant::now() + Duration::from_secs(10);
            let mut said = Vec::new();
            while hearing.pause() != Pause::Heard {
                assert!(Instant::now() < deadline, "no pause heard after {said:?}");
                if let Some(Event::Released(released)) = hearing.next_until(Some(deadline)).unwrap()
                {
                    said.push(released.heard.segment.into_text());
                }
            }
            assert_eq!(said, ["twenty"]);
            writer.finish();
        });
    }

    #[test]
    fn a_speech_map_behind_the_decoder_keeps_words_held() {
        let map = speech(&[true, false, false]);
        assert_eq!(
            paused(Some(&map), 4 * SECOND, Words::Out, WAIT),
            Pause::NotYet
        );
    }

    #[test]
    fn undecided_words_keep_words_held_through_a_pause() {
        let map = speech(&[true, false, false]);
        assert_eq!(
            paused(Some(&map), 3 * SECOND, Words::Waiting, WAIT),
            Pause::NotYet
        );
    }

    #[test]
    fn a_released_segment_still_queued_keeps_words_waiting() {
        let gate = Gate::new(Admission::Everyone, 0);
        let segment = TranscriptSegment::new("hyphen kit", Some(0..SECOND)).unwrap();
        let released = Released {
            heard: Heard {
                segment,
                span: Some(0..SECOND),
                window: 0..SECOND,
            },
            speaker: None,
            embedding: None,
        };
        let mut events = VecDeque::from([Event::Preview(String::new()), Event::Idle]);
        assert_eq!(words(&gate, &events), Words::Out);
        events.push_back(Event::Released(released));
        assert_eq!(words(&gate, &events), Words::Waiting);
    }

    #[test]
    fn a_broken_speech_map_leaves_the_pause_unjudged() {
        let mut map = speech(&[true, false, false]);
        map.break_off();
        assert_eq!(
            paused(Some(&map), 3 * SECOND, Words::Out, WAIT),
            Pause::Unjudged
        );
    }

    #[test]
    fn silence_still_gives_the_caller_a_turn_without_a_tracker() {
        let (go_on, waiting) = channel();
        let (recording, mut writer) = Recording::open();
        writer.push(&[0.5; 3 * SECOND as usize]);
        // Without idle wakes the caller would see nothing until this fires.
        let unblock = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_secs(3));
            let _ = go_on.send(());
        });

        hearing(
            stalling(waiting),
            recording,
            None,
            Admission::Everyone,
            |mut hearing| {
                while !matches!(hearing.next().unwrap(), Some(Event::Released(_))) {}
                let end = 3 * SECOND / 2;
                assert!(hearing.settled_to() >= end, "though its audio is kept");
                // The decoder stalls; quiet audio keeps arriving, as a live
                // microphone's does.
                writer.push(&[0.0; SECOND as usize]);
                let idled = loop {
                    match hearing.next().unwrap() {
                        Some(Event::Idle) => break true,
                        Some(_) => {}
                        None => break false,
                    }
                };
                assert!(idled, "a wake with nothing new reaches the caller");

                writer.finish();
                while hearing.next().unwrap().is_some() {}
            },
        );
        unblock.join().unwrap();
    }

    /// Finalizes each `(text, span)` in turn, then completes at `end`.
    fn scripted(segments: Vec<(&'static str, Range<u64>)>, end: u64) -> impl Recognizer {
        let segments = Mutex::new(Some(segments));
        Operations(move |_: &CancelToken| {
            let mut segments = segments
                .lock()
                .unwrap()
                .take()
                .expect("one operation")
                .into_iter();
            OperationSource::new("scripted", move |_, _| {
                Ok(match segments.next() {
                    Some((text, span)) => OperationStep::Update {
                        update: TranscriptUpdate::Finalized(
                            TranscriptSegment::new(text, Some(span.clone()))?
                                .with_word_spans(vec![span.clone()])?,
                        ),
                        retained_from: 0,
                        decoded_to: span.end,
                        completed: None,
                    },
                    None => OperationStep::Complete {
                        transcript: Transcript::new("done")?,
                        retained_from: 0,
                        decoded_to: end,
                    },
                })
            })
        })
    }

    #[test]
    fn a_system_transcription_hearing_without_a_tracker_drops_what_has_no_speech_under_it() {
        // Speech, two seconds of silence, then speech up to an end that is
        // not on the detector's frame grid.
        let end = 4 * SECOND + 3;
        let mut audio = vec![0.5; SECOND as usize];
        audio.extend(vec![0.0; 2 * SECOND as usize]);
        audio.extend(vec![0.5; (end - 3 * SECOND) as usize]);
        let script = scripted(
            vec![
                ("hello", 0..SECOND),
                // Kept: the segment before it held speech.
                ("hum", 3 * SECOND / 2..2 * SECOND),
                ("noise", 2 * SECOND..5 * SECOND / 2),
                ("end", 3 * SECOND..end),
            ],
            end,
        );
        let recording = RecordingReader::from_samples(&audio);

        let (written, has_dropped_words) =
            hearing(script, recording, None, Admission::Spoken, |mut hearing| {
                let mut written = Vec::new();
                while let Some(event) = hearing.next().unwrap() {
                    if let Event::Released(released) = event {
                        written.push(released.heard.segment.as_str().to_owned());
                    }
                }
                let ended = hearing.finish().unwrap();
                written.extend(ended.events.into_iter().filter_map(|event| match event {
                    Event::Released(released) => Some(released.heard.segment.as_str().to_owned()),
                    Event::Timeline(_) | Event::Preview(_) | Event::Idle => None,
                }));
                (written, ended.has_dropped_words)
            });

        assert_eq!(written, ["hello", "hum", "end"]);
        assert!(has_dropped_words);
    }

    #[test]
    fn a_decoder_that_reads_from_the_start_loses_its_words_from_before_the_speech() {
        // A delegated operation can't skip the recording's start, so
        // it may still name a word in the opening silence.
        let mut audio = vec![0.0; SECOND as usize];
        audio.extend(vec![0.5; SECOND as usize]);
        let script = scripted(
            vec![("Yeah.", 0..SECOND / 2), ("hello", SECOND..2 * SECOND)],
            2 * SECOND,
        );
        let recording = RecordingReader::from_samples(&audio);

        let (written, transcript) = hearing(
            script,
            recording,
            None,
            Admission::Everyone,
            |mut hearing| {
                let mut written = Vec::new();
                while let Some(event) = hearing.next().unwrap() {
                    if let Event::Released(released) = event {
                        written.push(released.heard.segment.as_str().to_owned());
                    }
                }
                let transcript = hearing.finish().unwrap().transcript.unwrap();
                (written, transcript.as_str().to_owned())
            },
        );

        assert_eq!(written, ["hello"]);
        assert_eq!(transcript, "hello");
    }

    #[test]
    fn a_broken_decoder_ends_the_hearing_while_capture_runs() {
        for panics in [true, false] {
            // Fails at its first step, by panicking or by an error.
            let breaking = Operations(move |_: &CancelToken| {
                OperationSource::new("breaking", move |_, _| {
                    assert!(!panics, "the decoder broke");
                    Err(TranscriptionError::Inference {
                        backend: "breaking",
                        source: aria_kit::backend::BackendError::Unusable(
                            "the decoder broke".into(),
                        ),
                    })
                })
            });
            let (recording, mut writer) = Recording::open();
            writer.push(&[0.5; SECOND as usize]);
            let started = Instant::now();
            let capture = std::thread::spawn(move || {
                std::thread::sleep(Duration::from_secs(3));
                writer.finish();
            });

            let ended = hearing(
                breaking,
                recording,
                None,
                Admission::Spoken,
                |mut hearing| {
                    while hearing.next().unwrap().is_some() {}
                    hearing.finish().map(drop)
                },
            );

            assert!(
                started.elapsed() < Duration::from_secs(2),
                "the hearing waited for capture to end, panics={panics}"
            );
            if panics {
                assert!(matches!(
                    ended,
                    Err(HearingError::Transcription(TranscriptionError::Inference {
                        backend: BACKEND,
                        ..
                    }))
                ));
            } else {
                assert!(matches!(
                    ended,
                    Err(HearingError::Transcription(
                        TranscriptionError::Inference { .. }
                    ))
                ));
            }
            capture.join().unwrap();
        }
    }

    #[test]
    fn hearing_to_the_end_ends_when_cancelled_while_capture_runs() {
        let (mut recording, mut writer) = Recording::open();
        writer.push(&[0.5; SECOND as usize]);
        let speech = SpeechDetector::new(Loud, 0);
        let mut diarizer = diarizer(Voice(OWN));
        let feed = TurnFeed::start(&mut recording, speech, Some(tracker(&mut diarizer, 0)));
        let cancel = CancelToken::new();

        let started = Instant::now();
        let heard = std::thread::scope(|scope| {
            scope.spawn(|| {
                std::thread::sleep(Duration::from_millis(50));
                cancel.cancel();
            });
            hear_to_end(feed, &cancel, |_: &Timeline| {})
        });

        assert!(matches!(
            heard,
            Err(HearingError::Tracking(TrackingError::Cancelled))
        ));
        assert!(started.elapsed() < Duration::from_secs(1));
        drop(writer);
    }

    #[test]
    fn a_broken_timeline_fails_a_press_only_when_someone_spoke() {
        // The speech detector hears NaN as silence; the tracker cannot keep
        // it as evidence, so its timeline breaks before anyone speaks.
        let silent = vec![f32::NAN; SECOND as usize];
        let spoken_later = [silent.clone(), vec![0.5; SECOND as usize]].concat();
        for (audio, spoke) in [(silent, false), (spoken_later, true)] {
            for saved in [true, false] {
                let mut recording = RecordingReader::from_samples(&audio);
                let speech = SpeechDetector::new(Loud, 0);
                let mut diarizer = diarizer(Voice(OWN));
                let feed = TurnFeed::start(&mut recording, speech, Some(tracker(&mut diarizer, 0)));
                let cancel = CancelToken::never();

                let heard = if saved {
                    hear_saved(feed, Admission::OwnerOnly, &cancel).map(drop)
                } else {
                    hear_to_end(feed, &cancel, |_: &Timeline| {}).map(drop)
                };

                if spoke {
                    assert!(
                        matches!(heard, Err(HearingError::Tracking(TrackingError::Failed))),
                        "saved={saved}"
                    );
                } else {
                    assert!(
                        matches!(
                            heard,
                            Err(HearingError::Transcription(TranscriptionError::NoSpeech))
                        ),
                        "saved={saved}"
                    );
                }
            }
        }
    }

    #[test]
    fn a_map_that_could_not_be_judged_counts_as_speech() {
        let mut detector = SpeechDetector::new(Loud, 0);
        detector.hear(&[0.0; 16_000]).unwrap();
        let mut speech = detector.map().clone();
        speech.break_off();

        assert!(held_speech(&speech));
    }

    #[test]
    fn cancelling_recorded_filtering_stops_further_checks() {
        struct CancelAfterEmbedding {
            cancel: CancelToken,
            calls: std::sync::Arc<std::sync::atomic::AtomicUsize>,
        }

        impl aria_kit::speaker::Embedder for CancelAfterEmbedding {
            fn embed(
                &mut self,
                _audio: &[f32],
            ) -> Result<Option<Vec<f32>>, aria_kit::speaker::SpeakerError> {
                self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.cancel.cancel();
                Ok(Some(OWN.to_vec()))
            }

            fn dimension(&self) -> usize {
                OWN.len()
            }
        }

        let cancel = CancelToken::new();
        let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let mut diarizer = diarizer(CancelAfterEmbedding {
            cancel: cancel.clone(),
            calls: Arc::clone(&calls),
        });
        let mut recording = RecordingReader::from_samples(&vec![0.5; 5 * 16_000]);
        let feed = TurnFeed::start(
            &mut recording,
            SpeechDetector::new(Loud, 0),
            Some(tracker(&mut diarizer, 0)),
        );
        let result = hear_saved(feed, Admission::OwnerOnly, &cancel);
        assert!(matches!(
            result,
            Err(HearingError::Tracking(TrackingError::Cancelled))
        ));
        assert_eq!(calls.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[test]
    fn closing_decode_runs_beside_the_final_voice_check() {
        use crate::dictation::testing::Hypotheses;
        use aria_kit::speaker::{Embedder, SpeakerError};
        use aria_kit::transcription::{Cadence, Hypothesis};
        use std::sync::atomic::{AtomicBool, Ordering};

        struct HeldOwner {
            holding: Arc<AtomicBool>,
            entered: std::sync::mpsc::Sender<()>,
            resume: Receiver<()>,
        }

        impl Embedder for HeldOwner {
            fn embed(&mut self, _window: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
                if self.holding.load(Ordering::SeqCst) {
                    let _ = self.entered.send(());
                    let _ = self.resume.recv();
                }
                Ok(Some(OWN.to_vec()))
            }

            fn dimension(&self) -> usize {
                2
            }
        }

        for (admission, samples) in [
            (Admission::OwnerOnly, 6_400),
            (Admission::OwnerOnly, 9_600),
            (Admission::Spoken, 6_400),
        ] {
            let (mut recording, mut writer) = Recording::open();
            let holding = Arc::new(AtomicBool::new(true));
            let (entered, checking) = channel();
            let (resume, held) = channel();
            let (decoded_tx, decoded_rx) = channel();
            let mut diarizer = diarizer(HeldOwner {
                holding: Arc::clone(&holding),
                entered,
                resume: held,
            });
            let feed = TurnFeed::start(
                &mut recording,
                SpeechDetector::new(Loud, 0),
                Some(tracker(&mut diarizer, 0)),
            );
            let recognizer = Hypotheses(move |window: &[f32]| {
                let _ = decoded_tx.send(window.len());
                Ok(Hypothesis::new("yes"))
            });
            let board = Board::new();
            let cancel = board.token(|| false);
            // Stride exceeds both press lengths so a decode can only run once
            // the speech map is marked finished.
            let transcription =
                Transcription::agreement(Cadence::from_millis(1_000, 20_000), recognizer);
            let operation = transcription
                .start_with(&Language::Automatic, &cancel)
                .unwrap();

            let decoded_len = std::thread::scope(|scope| {
                let decoding = Decoding {
                    operation,
                    recording: &mut recording,
                    previews: false,
                    leading: LeadingSilence::Skip,
                };
                let mut hearing =
                    Hearing::start(scope, decoding, Some(feed), admission, &board, &cancel)
                        .unwrap();
                writer.push(&vec![0.5; samples]);
                writer.finish();
                checking
                    .recv_timeout(Duration::from_secs(5))
                    .expect("the tracker starts checking");
                let decoded = decoded_rx.recv_timeout(Duration::from_secs(2)).ok();
                holding.store(false, Ordering::SeqCst);
                drop(resume);
                while hearing.next().unwrap().is_some() {}
                hearing.finish().unwrap();
                decoded
            });

            assert_eq!(
                decoded_len,
                Some(samples),
                "{admission:?} ({samples} samples): closing decode waited for the tracker"
            );
        }
    }
}
