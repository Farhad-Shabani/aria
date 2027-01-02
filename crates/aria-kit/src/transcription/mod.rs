//! The speech-to-text contract engine crates implement.

mod agreement;
mod favored;
mod heard;
pub mod layer;
mod native;
mod origin;
mod sentences;
mod session;
mod spacing;

#[cfg(test)]
mod tests {
    use super::*;

    mod horizon;
}

pub use favored::FavoredWords;
pub use heard::{Heard, HeardUpdate, next_heard, next_heard_update, next_heard_update_within};
pub use layer::{
    Backtrack, Corrected, JoinSymbols, Layer, Layered, RemoveHesitations, RemoveRepeats,
    SegmentCorrector, Sourced, SourcedEnd, StreamEnd, VocabularyMatcher, Writing,
};
pub use sentences::{
    ClosingMark, HeardBoundary, MarkedWord, Punctuated, SentenceBoundary, SentenceEnds,
    ends_sentence, without_closing_mark, without_owed_mark,
};
pub use spacing::{Attachment, Caret, Ending, Lead, Spacing, unspaced_script};

use std::borrow::Cow;
use std::path::PathBuf;

use crate::audio::{CANONICAL_SAMPLE_RATE, CaptureError, RecordingReader};
use crate::backend::{BackendError, ModelDownload, ModelError};
use crate::cancel::CancelToken;
pub use agreement::{Cadence, WindowOpening, decode_after_silence};
pub(crate) use origin::Sources;
use origin::{Ordinals, Origin};
pub use session::Session;

/// The embedder-facing surface, re-exported by `aria-stt` so a consumer
/// imports one library. Expert knobs — cancellation, event
/// delivery, custom cadences — stay out and take an explicit `aria-kit`
/// dependency.
pub mod prelude {
    pub use super::{
        Backtrack, Caret, FavoredWords, JoinSymbols, Language, Layer, RemoveHesitations,
        RemoveRepeats, Session, Streaming, Transcript, TranscriptSegment, Transcription,
        TranscriptionError, VocabularyMatcher, Whole,
    };
    pub use crate::audio::RecordingReader;
    #[cfg(all(feature = "microphone", not(target_family = "wasm")))]
    pub use crate::audio::{Microphone, RecordingMode};
    pub use crate::cancel::CancelToken;
    pub use crate::speaker::{Diarizer, Embedder};
}

const MAX_LANGUAGE_CODE_BYTES: usize = 64;

/// Silence cutoff near -43 dBFS, used to reduce hallucinations on quiet audio.
pub const SILENCE_FLOOR: f32 = 5e-5;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum OperationRequest {
    Live,
    PreferFullContext,
    Whole,
}

/// The contract every speech-to-text engine implements.
///
/// An implementation must:
/// - poll `cancel` at its natural pause points and answer
///   [`TranscriptionError::Cancelled`];
/// - wrap its own failures in [`BackendError::engine`] under
///   [`TranscriptionError::Load`] or [`TranscriptionError::Inference`];
/// - refuse languages it cannot honour — [`english_only`] covers
///   English-only models;
/// - validate model paths with [`validate_model_file`] or
///   [`validate_model_directory`] before reading them, on targets that have
///   a filesystem.
pub trait Recognizer: Send + Sync + 'static {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError>;

    /// Recognizes one bounded window of canonical samples: a whole recording
    /// or a streaming buffer, which the engine cannot tell apart.
    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError>;

    /// A decoder with its own state that takes audio a chunk at a time, for
    /// an engine whose encoder streams. `None`, the default, means the
    /// engine decodes bounded inputs only, and streaming runs by agreement.
    /// A wrapper around another recognizer must forward this, or a native
    /// stream fails with [`TranscriptionError::NoNativeStream`].
    fn open_stream(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        let _ = (language, cancel);
        Ok(None)
    }

    /// Opens an operation on the recognizer's side for [`Transcription::delegated`].
    /// The default `None` makes startup fail with [`TranscriptionError::NoDelegatedOperation`].
    fn open_operation(
        &self,
        language: &Language,
        incremental: bool,
        cancel: &CancelToken,
    ) -> Result<Option<OperationSource>, TranscriptionError> {
        let _ = (language, incremental, cancel);
        Ok(None)
    }

    /// All callers share the recognizer's word lists until someone replaces them.
    /// Wrappers must forward this call because the default ignores it.
    fn favor(&self, words: &FavoredWords, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        let _ = (words, cancel);
        Ok(())
    }
}

/// One live decode of an engine that streams natively: audio in by the
/// chunk, final words out. A word that came out is never revised.
pub trait ChunkStream: Send {
    /// How many canonical samples the encoder takes per step.
    fn chunk_samples(&self) -> usize;

    /// Feeds one chunk, exactly [`chunk_samples`](Self::chunk_samples)
    /// long, and answers with what it let go of.
    fn feed(&mut self, chunk: &[f32]) -> Result<Emitted, TranscriptionError>;
}

/// What one chunk let go of. A model writes words in pieces, and a word can
/// finish in the chunk after it started; `joins_previous` says the first
/// piece here continues the previous chunk's last word rather than opening
/// a new one. Word timings are seconds from the start of the chunk.
pub struct Emitted {
    pub words: Hypothesis,
    pub joins_previous: bool,
}

/// With agreement, the engine decodes a growing buffer. A native stream takes one chunk at a time.
#[derive(Clone, Copy)]
pub enum Stream {
    Agreement {
        cadence: Cadence,
        opening: WindowOpening,
        /// Whether one decode reads a recording of any length. `false` for an
        /// engine that reads no further than a buffer.
        decodes_any_length: bool,
    },
    /// The engine's own stream, from [`Recognizer::open_stream`].
    Native,
}

impl Stream {
    pub fn supports_full_context(self) -> bool {
        <Streaming as sealed::Sealed>::full_context(self).is_some()
    }
}

/// A speech model Aria ships. Its languages are known before its files are
/// downloaded.
#[derive(Debug, Clone, Copy)]
pub struct SpeechModel {
    /// The files to download, all into one folder. Empty when Aria downloads
    /// nothing for it.
    pub files: &'static [ModelDownload],
    pub languages: Languages,
}

#[derive(Debug, Clone, Copy)]
pub struct Languages {
    /// Primary codes, such as `en`, without a region.
    pub codes: &'static [&'static str],
    /// Whether the model works out which language it hears. One that doesn't
    /// still accepts [`Language::Automatic`], and hears its own language.
    pub detects: bool,
}

impl Languages {
    pub const ENGLISH: Self = Self {
        codes: &[LanguageCode::ENGLISH],
        detects: false,
    };

    /// Reads a region as its language, and `no`, `tl`, and `jw` as `nb`, `fil`,
    /// and `jv`.
    pub fn contains(&self, code: &LanguageCode) -> bool {
        let primary = match code.primary() {
            "no" => "nb",
            "tl" => "fil",
            "jw" => "jv",
            primary => primary,
        };
        self.codes.contains(&primary)
    }
}

/// Shared construction contract: an engine name, configuration, validation, and loading.
pub trait Engine: Recognizer + Sized {
    const NAME: &'static str;

    /// The model Aria ships for this engine. The loaded one may differ.
    const MODEL: SpeechModel;

    type Config;

    /// Resolves what a load would read, without reading it or starting a
    /// child.
    fn check_from(config: &Self::Config) -> Result<PathBuf, TranscriptionError>;

    fn load_from(config: Self::Config, cancel: &CancelToken) -> Result<Self, TranscriptionError>;
}

/// An engine with a cadence and a window opening measured for its model,
/// or with its own chunk stream.
pub trait StreamingEngine: Engine {
    const STREAM: Stream;
}

impl<T: Recognizer + ?Sized> Recognizer for std::sync::Arc<T> {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        (**self).validate_language(language, cancel)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        (**self).recognize_with(samples, language, cancel)
    }

    fn open_stream(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        (**self).open_stream(language, cancel)
    }

    fn open_operation(
        &self,
        language: &Language,
        incremental: bool,
        cancel: &CancelToken,
    ) -> Result<Option<OperationSource>, TranscriptionError> {
        (**self).open_operation(language, incremental, cancel)
    }

    fn favor(&self, words: &FavoredWords, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        (**self).favor(words, cancel)
    }
}

impl<T: Recognizer + ?Sized> Recognizer for Box<T> {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        (**self).validate_language(language, cancel)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        (**self).recognize_with(samples, language, cancel)
    }

    fn open_stream(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        (**self).open_stream(language, cancel)
    }

    fn open_operation(
        &self,
        language: &Language,
        incremental: bool,
        cancel: &CancelToken,
    ) -> Result<Option<OperationSource>, TranscriptionError> {
        (**self).open_operation(language, incremental, cancel)
    }

    fn favor(&self, words: &FavoredWords, cancel: &CancelToken) -> Result<(), TranscriptionError> {
        (**self).favor(words, cancel)
    }
}

/// One decoded word's time inside the decoded audio window, in seconds.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct TimedWord {
    pub start: f32,
    pub end: f32,
}

impl TimedWord {
    /// Where the word sits in the stream, for a window opening at `origin`.
    pub fn span_from(&self, origin: u64) -> Result<std::ops::Range<u64>, TranscriptionError> {
        if !self.start.is_finite()
            || !self.end.is_finite()
            || self.start < 0.0
            || self.end < self.start
        {
            return Err(TranscriptionError::InvalidSegment);
        }
        let position = |seconds: f32| {
            let samples = (f64::from(seconds) * f64::from(CANONICAL_SAMPLE_RATE)).round();
            if samples >= u64::MAX as f64 {
                return Err(TranscriptionError::InvalidSegment);
            }
            origin
                .checked_add(samples as u64)
                .ok_or(TranscriptionError::InvalidSegment)
        };
        Ok(position(self.start)?..position(self.end)?)
    }

    /// Where the word sits in `window`, the stream range its decode read.
    /// Recognizers estimate times, so a word can run past the audio they
    /// read. Its end stops at the window's end, and a word that starts past
    /// it sits on the window's last sample.
    pub fn span_in(
        &self,
        window: std::ops::Range<u64>,
    ) -> Result<std::ops::Range<u64>, TranscriptionError> {
        let span = self.span_from(window.start)?;
        let last = window.end.saturating_sub(1).max(window.start);
        let start = span.start.min(last);
        Ok(start..span.end.min(window.end).max(start))
    }
}

/// Text decoded from one bounded audio input. Silence is empty.
pub struct Hypothesis {
    text: String,
    words: Vec<TimedWord>,
    provisional_from: Option<usize>,
}

fn clean_hypothesis(raw: String) -> String {
    let trimmed = raw.trim();
    if !trimmed
        .chars()
        .any(|c| c.is_control() || matches!(c, '\u{2028}' | '\u{2029}'))
    {
        return if trimmed.len() == raw.len() {
            raw
        } else {
            trimmed.to_owned()
        };
    }
    let mut cleaned = String::with_capacity(trimmed.len());
    for c in trimmed.chars() {
        if c.is_control() || matches!(c, '\u{2028}' | '\u{2029}') {
            if c.is_whitespace() {
                cleaned.push(' ');
            }
        } else {
            cleaned.push(c);
        }
    }
    cleaned.trim().to_owned()
}

impl Hypothesis {
    pub fn new(text: impl Into<String>) -> Self {
        Self {
            text: clean_hypothesis(text.into()),
            words: Vec::new(),
            provisional_from: None,
        }
    }

    /// Timings aligned one-to-one with the text's whitespace words. Dropped
    /// whole when the counts disagree — misaligned timings never escape.
    pub fn with_words(text: impl Into<String>, words: Vec<TimedWord>) -> Self {
        let mut hypothesis = Self::new(text);
        if hypothesis.text.split_whitespace().count() == words.len() {
            hypothesis.words = words;
        }
        hypothesis
    }

    /// Agreement alone can't finalize words from `word_index` onward.
    /// An out-of-range index leaves the hypothesis unchanged.
    #[must_use]
    pub fn with_provisional_from(mut self, word_index: usize) -> Self {
        if word_index < self.text.split_whitespace().count() {
            self.provisional_from = Some(word_index);
        }
        self
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Empty when the text has no aligned timings.
    pub fn words(&self) -> &[TimedWord] {
        &self.words
    }

    pub fn provisional_from(&self) -> Option<usize> {
        self.provisional_from
    }

    pub fn into_text(self) -> String {
        self.text
    }
}

/// Times whitespace words, treating SentencePiece's U+2581 marker as a space.
pub fn word_timings<'a>(tokens: impl IntoIterator<Item = (&'a str, TimedWord)>) -> Vec<TimedWord> {
    let mut words: Vec<TimedWord> = Vec::new();
    let mut open = false;
    let mut has_content = false;
    for (text, timing) in tokens {
        for character in text.chars() {
            if character.is_whitespace() || character == '\u{2581}' {
                open = false;
                has_content = false;
                continue;
            }
            let punctuation = MARKS.contains(&character);
            match words.last_mut() {
                Some(word) if open => {
                    // Sentence punctuation can arrive after the speech it punctuates.
                    if !punctuation || !has_content {
                        word.end = word.end.max(timing.end);
                    }
                }
                _ => {
                    words.push(timing);
                    open = true;
                }
            }
            has_content |= !punctuation;
        }
    }
    words
}

/// Marks a recognizer writes after a word.
const MARKS: [char; 9] = ['.', ',', '?', '!', ';', ':', '،', '؛', '؟'];

impl std::fmt::Debug for Hypothesis {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Hypothesis")
            .field("bytes", &self.text.len())
            .field("timed_words", &self.words.len())
            .field("provisional_from", &self.provisional_from)
            .finish()
    }
}

pub struct Transcription<T, M: Mode, L = ()> {
    plan: Plan<M::Config>,
    recognizer: T,
    layers: L,
}

#[derive(Clone, Copy)]
enum Plan<C> {
    Local(C),
    Delegated,
}

pub struct Operation<'a, T, L = ()> {
    recognizer: &'a T,
    language: &'a Language,
    cancel: CancelToken,
    strategy: Strategy,
    ordinals: Ordinals,
    /// Whether a step has run. Until one has, the operation can still skip
    /// audio at the recording's start.
    stepped: bool,
    decoded_to: u64,
    transcript: Option<Transcript>,
    layers: &'a L,
    output: Option<layer::Output>,
}

use sealed::Strategy;

struct ChunkStep {
    update: Option<TranscriptUpdate>,
    transcript: Option<Transcript>,
}

/// How far one pull of an operation may read its recording.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Horizon {
    /// To the recording's end.
    Unbounded,
    /// Audio before `at`. A later pull may read further.
    Before(u64),
    /// The speech the operation hears may end at `at`, or go on after a
    /// gap. It decodes through `at`, even short of a stride, so the words
    /// before it need not wait to be heard again. It sends out nothing more
    /// than any decode does. A later pull may read further.
    MayEndAt(u64),
    /// The speech the operation hears ends at `at`: it decodes through
    /// `at` and sends out the words still waiting, except any its last
    /// decode left out. A later pull to the same end reads nothing more;
    /// any other reads on from where decoding stopped.
    EndsAt(u64),
}

/// What one pull within a horizon gives.
#[derive(Debug)]
pub enum Pulled<T> {
    Update(T),
    /// The pull read as far as its horizon allows.
    AtHorizon,
}

#[derive(Clone, Copy)]
struct Pull {
    previews: bool,
    horizon: Horizon,
}

pub enum OperationStep {
    Update {
        update: TranscriptUpdate,
        retained_from: u64,
        decoded_to: u64,
        completed: Option<Transcript>,
    },
    Complete {
        transcript: Transcript,
        retained_from: u64,
        decoded_to: u64,
    },
}

#[derive(Clone, Copy)]
pub struct OperationOptions {
    pub previews: bool,
    pub prefer_full_context: bool,
}

pub struct OperationProgress {
    pub step: OperationStep,
    pub words_settled: bool,
}

type OperationCallback = dyn FnMut(&mut RecordingReader, OperationOptions) -> Result<OperationProgress, TranscriptionError>
    + Send;

pub struct OperationSource {
    served_by: &'static str,
    next: Box<OperationCallback>,
    prefer_full_context: bool,
    words_settled: bool,
    retained_from: u64,
    decoded_to: u64,
    completed: Option<Transcript>,
    finished: bool,
}

impl OperationSource {
    /// `served_by` names the engine that runs the operation.
    /// `next(reader, previews)` must fill `reader` through each `decoded_to`,
    /// and fully before `Complete`.
    pub fn new(
        served_by: &'static str,
        mut next: impl FnMut(&mut RecordingReader, bool) -> Result<OperationStep, TranscriptionError>
        + Send
        + 'static,
    ) -> Self {
        Self::with_progress(served_by, move |reader, options| {
            Ok(OperationProgress {
                step: next(reader, options.previews)?,
                // A decoder without progress reports may still have a queued suffix.
                words_settled: false,
            })
        })
    }

    pub fn with_progress(
        served_by: &'static str,
        next: impl FnMut(
            &mut RecordingReader,
            OperationOptions,
        ) -> Result<OperationProgress, TranscriptionError>
        + Send
        + 'static,
    ) -> Self {
        Self {
            served_by,
            next: Box::new(next),
            prefer_full_context: false,
            words_settled: false,
            retained_from: 0,
            decoded_to: 0,
            completed: None,
            finished: false,
        }
    }

    fn next(
        &mut self,
        recording: &mut RecordingReader,
        ordinals: &mut Ordinals,
        previews: bool,
        cancel: &CancelToken,
    ) -> Result<Option<ChunkStep>, TranscriptionError> {
        while !self.finished {
            check_cancelled(cancel)?;
            let progress = (self.next)(
                recording,
                OperationOptions {
                    previews,
                    prefer_full_context: self.prefer_full_context,
                },
            )?;
            check_cancelled(cancel)?;
            match progress.step {
                OperationStep::Update {
                    mut update,
                    retained_from,
                    decoded_to,
                    completed,
                } => {
                    self.words_settled = progress.words_settled;
                    self.retained_from = retained_from;
                    self.decoded_to = decoded_to;
                    if let Some(transcript) = completed {
                        self.completed = Some(transcript);
                    }
                    if let TranscriptUpdate::Finalized(segment) = &mut update {
                        ordinals.number(segment);
                    }
                    if previews || matches!(update, TranscriptUpdate::Finalized(_)) {
                        return Ok(Some(ChunkStep {
                            update: Some(update),
                            transcript: self.completed.take(),
                        }));
                    }
                }
                OperationStep::Complete {
                    transcript,
                    retained_from,
                    decoded_to,
                } => {
                    self.retained_from = retained_from;
                    self.decoded_to = decoded_to;
                    self.finished = true;
                    self.words_settled = true;
                    return Ok(Some(ChunkStep {
                        update: None,
                        transcript: Some(transcript),
                    }));
                }
            }
        }
        Ok(None)
    }
}

/// Public items here stay unnameable outside this module.
mod sealed {
    use super::{
        CancelToken, Language, OperationSource, Recognizer, TranscriptionError, agreement, native,
    };

    pub enum Strategy {
        WholeRecording { silence: usize },
        Agreement(Box<agreement::AgreementState>),
        Native(Box<native::NativeState>),
        Delegated(OperationSource),
    }

    pub trait Sealed {
        type Config: Copy + Send + Sync + 'static;

        fn strategy<T: Recognizer>(
            config: Self::Config,
            recognizer: &T,
            language: &Language,
            cancel: &CancelToken,
        ) -> Result<Strategy, TranscriptionError>;

        fn whole<T: Recognizer>(
            config: Self::Config,
            recognizer: &T,
            language: &Language,
            cancel: &CancelToken,
        ) -> Result<Strategy, TranscriptionError>;

        fn full_context(config: Self::Config) -> Option<Strategy>;
    }
}

/// The transcription strategy a [`Transcription`] runs, carried in its type.
/// The set is closed: downstream crates can name a mode, never add one.
#[doc(hidden)]
pub trait Mode: sealed::Sealed + 'static {
    const INCREMENTAL: bool;
}

/// One decode of the whole recording.
#[derive(Clone, Copy)]
pub struct Whole;

impl Mode for Whole {
    const INCREMENTAL: bool = false;
}

impl sealed::Sealed for Whole {
    type Config = ();

    fn strategy<T: Recognizer>(
        (): Self::Config,
        _recognizer: &T,
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<Strategy, TranscriptionError> {
        Ok(Strategy::WholeRecording { silence: 0 })
    }

    fn whole<T: Recognizer>(
        config: Self::Config,
        recognizer: &T,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Strategy, TranscriptionError> {
        Self::strategy(config, recognizer, language, cancel)
    }

    fn full_context((): Self::Config) -> Option<Strategy> {
        None
    }
}

#[derive(Clone, Copy)]
pub struct Streaming;

impl Mode for Streaming {
    const INCREMENTAL: bool = true;
}

impl sealed::Sealed for Streaming {
    type Config = Stream;

    fn strategy<T: Recognizer>(
        config: Self::Config,
        recognizer: &T,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Strategy, TranscriptionError> {
        match config {
            Stream::Agreement {
                cadence, opening, ..
            } => Ok(Strategy::Agreement(Box::new(
                agreement::AgreementState::new(cadence, opening),
            ))),
            Stream::Native => match recognizer.open_stream(language, cancel)? {
                Some(stream) => Ok(Strategy::Native(Box::new(native::NativeState::new(stream)))),
                None => Err(TranscriptionError::NoNativeStream),
            },
        }
    }

    fn whole<T: Recognizer>(
        config: Self::Config,
        _recognizer: &T,
        _language: &Language,
        _cancel: &CancelToken,
    ) -> Result<Strategy, TranscriptionError> {
        match config {
            Stream::Agreement {
                opening,
                decodes_any_length: true,
                ..
            } => Ok(Strategy::WholeRecording {
                silence: opening.closing_pad(),
            }),
            Stream::Agreement {
                cadence,
                opening,
                decodes_any_length: false,
            } => Ok(Strategy::Agreement(Box::new(
                agreement::AgreementState::new(cadence, opening),
            ))),
            Stream::Native => Ok(Strategy::WholeRecording { silence: 0 }),
        }
    }

    fn full_context(config: Self::Config) -> Option<Strategy> {
        match config {
            Stream::Agreement {
                opening,
                decodes_any_length: true,
                ..
            } => Some(Strategy::WholeRecording {
                silence: opening.closing_pad(),
            }),
            // A native stream's engine reads a whole recording in the same chunks.
            Stream::Agreement { .. } | Stream::Native => None,
        }
    }
}

impl<T> Transcription<T, Whole> {
    /// One decode of the whole recording.
    pub fn complete(recognizer: T) -> Self {
        Self {
            plan: Plan::Local(()),
            recognizer,
            layers: (),
        }
    }
}

impl<T> Transcription<T, Streaming> {
    /// The escape hatch: agreement over an engine that has not verified a
    /// cadence, for experiments. It assumes the engine decodes a window
    /// wherever it opens, and one of any length. A supported streaming path
    /// goes through [`Transcription::streaming`].
    pub fn agreement(cadence: Cadence, recognizer: T) -> Self {
        Self::stream(
            Stream::Agreement {
                cadence,
                opening: WindowOpening::Anywhere,
                decodes_any_length: true,
            },
            recognizer,
        )
    }

    /// Streams the way `stream` says, over any recognizer. A wrapper around
    /// an engine passes that engine's [`StreamingEngine::STREAM`] here.
    pub fn stream(stream: Stream, recognizer: T) -> Self {
        Self {
            plan: Plan::Local(stream),
            recognizer,
            layers: (),
        }
    }
}

impl<T, M: Mode> Transcription<T, M> {
    /// Runs each operation through the recognizer's own
    /// [`Recognizer::open_operation`].
    pub fn delegated(recognizer: T) -> Self {
        Self {
            plan: Plan::Delegated,
            recognizer,
            layers: (),
        }
    }
}

impl<T: StreamingEngine> Transcription<T, Streaming> {
    pub fn streaming(engine: T) -> Self {
        Self::stream(T::STREAM, engine)
    }
}

impl<T, M: Mode, L: Layer> Transcription<T, M, L> {
    pub fn with<N: Layer>(self, layer: N) -> Transcription<T, M, Layered<N, L>> {
        Transcription {
            plan: self.plan,
            recognizer: self.recognizer,
            layers: Layered::new(self.layers, layer),
        }
    }
}

impl<T: Recognizer, M: Mode, L: Layer> Transcription<T, M, L> {
    /// [`Recognizer::favor`] affects later decodes until the lists change.
    pub fn favor(
        &self,
        words: &FavoredWords,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        self.recognizer.favor(words, cancel)
    }

    /// Starts an operation without a cancellation token.
    pub fn start<'a>(
        &'a self,
        language: &'a Language,
    ) -> Result<Operation<'a, T, L>, TranscriptionError> {
        self.start_with(language, &CancelToken::never())
    }

    pub fn start_with<'a>(
        &'a self,
        language: &'a Language,
        cancel: &CancelToken,
    ) -> Result<Operation<'a, T, L>, TranscriptionError> {
        self.start_requested(language, cancel, OperationRequest::Live)
    }

    pub fn start_for_completion<'a>(
        &'a self,
        language: &'a Language,
        cancel: &CancelToken,
    ) -> Result<Operation<'a, T, L>, TranscriptionError> {
        // Local previews can be replaced at Stop. A delegate gets one upload.
        self.start_requested(language, cancel, OperationRequest::PreferFullContext)
    }

    /// Starts one decode of a whole recording using the best whole-recording
    /// strategy this mode supports: full-context padding when the engine can
    /// read any length, bounded agreement windows when it cannot, or a single
    /// whole pass for native-stream and whole-only engines.
    pub fn start_whole<'a>(
        &'a self,
        language: &'a Language,
        cancel: &CancelToken,
    ) -> Result<Operation<'a, T, L>, TranscriptionError> {
        self.start_requested(language, cancel, OperationRequest::Whole)
    }

    fn start_requested<'a>(
        &'a self,
        language: &'a Language,
        cancel: &CancelToken,
        request: OperationRequest,
    ) -> Result<Operation<'a, T, L>, TranscriptionError> {
        let request = if M::INCREMENTAL {
            request
        } else {
            OperationRequest::Whole
        };
        self.begin(language, cancel, || match self.plan {
            Plan::Local(config) => match request {
                OperationRequest::Whole => M::whole(config, &self.recognizer, language, cancel),
                OperationRequest::PreferFullContext | OperationRequest::Live => {
                    M::strategy(config, &self.recognizer, language, cancel)
                }
            },
            Plan::Delegated => {
                let mut source = self
                    .recognizer
                    .open_operation(language, request != OperationRequest::Whole, cancel)?
                    .ok_or(TranscriptionError::NoDelegatedOperation)?;
                source.prefer_full_context = request == OperationRequest::PreferFullContext;
                Ok(Strategy::Delegated(source))
            }
        })
    }

    /// Starts one decode of a recording this mode has already streamed, with
    /// every word's full context. It opens on the silence a stream's closing
    /// decode does. `None` when the engine would read the recording no
    /// better: the mode already decoded it whole, the engine reads it in the
    /// same chunks its stream took, or it can't read one of any length. Also
    /// `None` for a delegated recognizer, which doesn't say how it streams.
    pub fn start_full_context<'a>(
        &'a self,
        language: &'a Language,
        cancel: &CancelToken,
    ) -> Result<Option<Operation<'a, T, L>>, TranscriptionError> {
        let strategy = match self.plan {
            Plan::Local(config) => M::full_context(config),
            Plan::Delegated => None,
        };
        strategy
            .map(|strategy| self.begin(language, cancel, || Ok(strategy)))
            .transpose()
    }

    fn begin<'a>(
        &'a self,
        language: &'a Language,
        cancel: &CancelToken,
        strategy: impl FnOnce() -> Result<Strategy, TranscriptionError>,
    ) -> Result<Operation<'a, T, L>, TranscriptionError> {
        check_cancelled(cancel)?;
        self.recognizer.validate_language(language, cancel)?;
        check_cancelled(cancel)?;
        let strategy = strategy()?;
        check_cancelled(cancel)?;
        Ok(Operation {
            recognizer: &self.recognizer,
            language,
            cancel: cancel.clone(),
            strategy,
            ordinals: Ordinals::default(),
            stepped: false,
            decoded_to: 0,
            transcript: None,
            layers: &self.layers,
            output: layer::active(&self.layers, language).then(layer::Output::default),
        })
    }

    pub fn transcribe_with(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Transcript, TranscriptionError> {
        self.start_with(language, cancel)?.finish(recording)
    }

    pub fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
    ) -> Result<Transcript, TranscriptionError> {
        self.transcribe_with(recording, language, &CancelToken::never())
    }

    #[cfg(not(target_family = "wasm"))]
    pub fn transcribe_file(
        &self,
        path: impl AsRef<std::path::Path>,
    ) -> Result<Transcript, TranscriptionError> {
        let mut recording =
            RecordingReader::from_wav_file(path).map_err(TranscriptionError::Capture)?;
        self.transcribe(&mut recording, &Language::Automatic)
    }
}

impl<T: Recognizer, L: Layer> Operation<'_, T, L> {
    #[cfg(all(feature = "silero", not(target_family = "wasm")))]
    pub fn set_speech_map(&mut self, speech: std::sync::Arc<crate::voice_activity::SpeechMap>) {
        if let Strategy::Agreement(state) = &mut self.strategy {
            state.speech = Some(speech);
        }
    }

    pub fn next_finalized(
        &mut self,
        recording: &mut RecordingReader,
    ) -> Result<Option<TranscriptSegment>, TranscriptionError> {
        loop {
            match self.next(recording, false)? {
                Some(TranscriptUpdate::Finalized(segment)) => return Ok(Some(segment)),
                Some(TranscriptUpdate::Provisional { .. }) => {}
                None => return Ok(None),
            }
        }
    }

    /// The completed transcript, available from the step that ends the
    /// recording — before the caller has drained the operation. A streaming
    /// caller checks it so a delivery that fails afterwards cannot lose the
    /// utterance.
    pub fn completed(&self) -> Option<&Transcript> {
        self.transcript.as_ref()
    }

    /// Exclusive sample position decoded or skipped so far. Emitted spans and
    /// source windows end at or before it.
    pub fn decoded_to(&self) -> u64 {
        self.decoded_to
    }

    pub fn honors_horizon(&self) -> bool {
        matches!(self.strategy, Strategy::Agreement(_))
    }

    pub fn words_settled(&self) -> bool {
        if let Some(output) = &self.output
            && output.pending.iter().any(|update| match update {
                TranscriptUpdate::Finalized(_) => true,
                TranscriptUpdate::Provisional { text, .. } => !text.trim().is_empty(),
            })
        {
            return false;
        }
        match &self.strategy {
            Strategy::Agreement(state) => !state.has_pending_words(),
            Strategy::Native(state) => !state.has_pending_words(),
            Strategy::WholeRecording { .. } => true,
            Strategy::Delegated(source) => source.words_settled,
        }
    }

    /// The engine a delegated operation runs on. Local plans name none.
    pub fn served_by(&self) -> Option<&'static str> {
        match &self.strategy {
            Strategy::Delegated(source) => Some(source.served_by),
            Strategy::WholeRecording { .. } | Strategy::Agreement(_) | Strategy::Native(_) => None,
        }
    }

    /// The earliest stream position this operation may still read. A caller
    /// done with everything behind it can release that audio.
    ///
    /// Whole-recording transcription holds position zero: it hands the
    /// recognizer the entire recording at once.
    pub fn retained_from(&self) -> u64 {
        let strategy = self.strategy_retained_from();
        self.output
            .as_ref()
            .and_then(|output| output.retained_from)
            .map_or(strategy, |retained| retained.min(strategy))
    }

    fn strategy_retained_from(&self) -> u64 {
        match &self.strategy {
            Strategy::WholeRecording { .. } => 0,
            Strategy::Agreement(state) => state.retained_from(),
            Strategy::Native(state) => state.retained_from(),
            Strategy::Delegated(source) => source.retained_from,
        }
    }

    /// Skips the audio before `at`: it is released and never decoded. A
    /// recognizer names words in audio that holds none, so a caller that
    /// knows where speech begins skips what comes before it.
    ///
    /// An operation skips before its first step. One streamed by agreement
    /// also skips once a pull reached its [`Horizon::EndsAt`]. `false`
    /// leaves the operation where it was, as it always does for a delegated
    /// recognizer, which reads the recording from its start.
    pub fn skip_before(
        &mut self,
        recording: &mut RecordingReader,
        at: u64,
    ) -> Result<bool, TranscriptionError> {
        let skips = match &self.strategy {
            Strategy::Agreement(state) => state.skips(),
            Strategy::WholeRecording { .. } | Strategy::Native(_) => !self.stepped,
            Strategy::Delegated(_) => false,
        };
        if !skips {
            return Ok(false);
        }
        check_cancelled(&self.cancel)?;
        recording
            .fill_through(at)
            .map_err(TranscriptionError::Capture)?;
        check_cancelled(&self.cancel)?;
        // The recording may have ended short of `at`.
        let at = at.clamp(
            recording.held_from().max(self.decoded_to),
            recording.held_to(),
        );
        match &mut self.strategy {
            Strategy::Agreement(state) => state.skip_before(at),
            Strategy::Native(state) => state.skip_before(at),
            Strategy::WholeRecording { .. } | Strategy::Delegated(_) => {}
        }
        recording.release_before(at);
        self.decoded_to = at;
        Ok(true)
    }

    pub fn next_update(
        &mut self,
        recording: &mut RecordingReader,
    ) -> Result<Option<TranscriptUpdate>, TranscriptionError> {
        self.next(recording, true)
    }

    /// The next update, with provisional words only when `previews` asks
    /// for them. Without previews, none are built.
    pub fn next(
        &mut self,
        recording: &mut RecordingReader,
        previews: bool,
    ) -> Result<Option<TranscriptUpdate>, TranscriptionError> {
        Ok(self
            .next_within(recording, previews, Horizon::Unbounded)?
            .map(|pulled| match pulled {
                Pulled::Update(update) => update,
                Pulled::AtHorizon => unreachable!("an unbounded pull has no horizon"),
            }))
    }

    /// [`Self::next`], reading no further than `horizon` allows. Only a
    /// stream decoded by agreement honors a horizon: the other strategies
    /// read as `next` does and never stop at one.
    pub fn next_within(
        &mut self,
        recording: &mut RecordingReader,
        previews: bool,
        horizon: Horizon,
    ) -> Result<Option<Pulled<TranscriptUpdate>>, TranscriptionError> {
        let pull = Pull { previews, horizon };
        let Some(mut output) = self.output.take() else {
            return self.next_raw_step(recording, pull);
        };
        let result = check_cancelled(&self.cancel)
            .and_then(|()| self.next_processed(recording, pull, &mut output));
        if result.is_err() {
            output.finished = true;
            output.pending.clear();
            output.text.clear();
            self.transcript = None;
        }
        self.output = Some(output);
        result
    }

    fn next_processed(
        &mut self,
        recording: &mut RecordingReader,
        pull: Pull,
        output: &mut layer::Output,
    ) -> Result<Option<Pulled<TranscriptUpdate>>, TranscriptionError> {
        loop {
            if let Some(update) = output.pending.pop_front() {
                return Ok(Some(Pulled::Update(update)));
            }
            if output.finished {
                return Ok(None);
            }
            let update = match self.next_raw_step(recording, pull)? {
                Some(Pulled::AtHorizon) => return Ok(Some(Pulled::AtHorizon)),
                Some(Pulled::Update(update)) => Some(update),
                None => None,
            };
            let finished = update.is_none() || self.transcript.is_some();
            if let Some(update) = update {
                output.push(update, self.layers, self.language, &self.cancel)?;
            }
            if finished {
                // Completion includes queued segments; process that tail before exposing it.
                output.retained_from = Some(self.strategy_retained_from());
                while let Some(Pulled::Update(update)) = self.next_raw_step(recording, pull)? {
                    output.push(update, self.layers, self.language, &self.cancel)?;
                }
                self.transcript = if output.text.is_empty() {
                    None
                } else {
                    Some(Transcript(std::mem::take(&mut output.text)))
                };
                output.finished = true;
            }
        }
    }

    fn next_raw_step(
        &mut self,
        recording: &mut RecordingReader,
        pull: Pull,
    ) -> Result<Option<Pulled<TranscriptUpdate>>, TranscriptionError> {
        self.stepped = true;
        let update = self.decode_step(recording, pull)?;
        self.decoded_to = match &self.strategy {
            Strategy::WholeRecording { .. } => recording.held_to(),
            Strategy::Agreement(state) => state.decoded_to(),
            Strategy::Native(state) => state.decoded_to(),
            Strategy::Delegated(source) => source.decoded_to,
        };
        Ok(update)
    }

    fn decode_step(
        &mut self,
        recording: &mut RecordingReader,
        pull: Pull,
    ) -> Result<Option<Pulled<TranscriptUpdate>>, TranscriptionError> {
        let previews = pull.previews;
        let step = match &mut self.strategy {
            Strategy::WholeRecording { silence } => {
                if self.transcript.is_some() {
                    return Ok(None);
                }
                let mut segment = recognize_complete(
                    recording,
                    *silence,
                    self.recognizer,
                    self.language,
                    &self.cancel,
                )?;
                self.ordinals.number(&mut segment);
                self.transcript = Some(Transcript::new(segment.as_str())?);
                ChunkStep {
                    update: Some(TranscriptUpdate::Finalized(segment)),
                    transcript: None,
                }
            }
            Strategy::Agreement(state) => {
                let cancel = self.cancel.clone();
                match state.next_within(
                    recording,
                    &mut self.ordinals,
                    &cancel,
                    pull,
                    |samples| {
                        self.recognizer
                            .recognize_with(samples, self.language, &cancel)
                    },
                )? {
                    Some(Pulled::Update(step)) => step,
                    Some(Pulled::AtHorizon) => return Ok(Some(Pulled::AtHorizon)),
                    None => return Ok(None),
                }
            }
            Strategy::Native(state) => {
                match state.next_finalized_with(
                    recording,
                    &mut self.ordinals,
                    &self.cancel,
                    previews,
                )? {
                    Some(step) => step,
                    None => return Ok(None),
                }
            }
            Strategy::Delegated(source) => {
                match source.next(recording, &mut self.ordinals, previews, &self.cancel)? {
                    Some(step) => step,
                    None => return Ok(None),
                }
            }
        };
        if let Some(transcript) = step.transcript {
            self.transcript = Some(transcript);
        }
        Ok(step.update.map(Pulled::Update))
    }

    pub fn finish(
        &mut self,
        recording: &mut RecordingReader,
    ) -> Result<Transcript, TranscriptionError> {
        while self.next_finalized(recording)?.is_some() {}
        self.transcript.take().ok_or(TranscriptionError::NoSpeech)
    }
}

fn recognize_complete<T: Recognizer>(
    recording: &mut RecordingReader,
    silence: usize,
    recognizer: &T,
    language: &Language,
    cancel: &CancelToken,
) -> Result<TranscriptSegment, TranscriptionError> {
    check_cancelled(cancel)?;
    recording.fill().map_err(TranscriptionError::Capture)?;
    check_cancelled(cancel)?;
    let hypothesis =
        agreement::decode_after_silence(recording.samples(), silence, &mut |samples: &[f32]| {
            recognizer.recognize_with(samples, language, cancel)
        })?;
    let origin = recording.held_from();
    check_cancelled(cancel)?;
    if hypothesis.as_str().is_empty() {
        return Err(TranscriptionError::NoSpeech);
    }
    let source_window = origin..recording.held_to();
    let words = hypothesis
        .words()
        .iter()
        .map(|timing| timing.span_in(source_window.clone()))
        .collect::<Result<Vec<_>, _>>()?;
    let span = envelope(words.iter().cloned());
    let mut segment = TranscriptSegment::new(hypothesis.into_text(), span)?;
    if !words.is_empty() {
        segment = segment.with_word_spans(words)?;
    }
    segment.with_source_window(source_window)
}

/// [`TranscriptionError::Cancelled`] once `cancel` fires.
pub fn check_cancelled(cancel: &CancelToken) -> Result<(), TranscriptionError> {
    if cancel.is_cancelled() {
        return Err(TranscriptionError::Cancelled);
    }
    Ok(())
}

pub enum TranscriptUpdate {
    Finalized(TranscriptSegment),
    Provisional {
        text: String,
        source_window: Option<std::ops::Range<u64>>,
    },
}

/// Where words were dropped around a segment: another voice's, or ones with no
/// speech under them. Nothing repeats across them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum DroppedWords {
    #[default]
    Nowhere,
    /// Between the last words released and these.
    Before,
    /// Somewhere among these words, as after audio was cut out between them.
    Inside,
}

#[cfg(any(test, all(feature = "silero", not(target_family = "wasm"))))]
pub(crate) enum WordTiming<'a> {
    Measured(&'a std::ops::Range<u64>),
    Inferred(&'a std::ops::Range<u64>),
}

#[derive(Clone)]
enum Timing {
    Unaligned,
    // A delegated recognizer can send a group span without its inferred word sources.
    Grouped,
    Words {
        spans: Box<[std::ops::Range<u64>]>,
        inferred: Box<[usize]>,
    },
    // A rewrite invalidates word indices. Every resulting phrase needs every source.
    Shared(std::sync::Arc<[std::ops::Range<u64>]>),
}

#[derive(Clone)]
pub struct TranscriptSegment {
    text: Box<str>,
    span: Option<std::ops::Range<u64>>,
    // Bounds the possible source audio, including speech absent from the text.
    source_window: Option<std::ops::Range<u64>>,
    timing: Timing,
    boundary_before: HeardBoundary,
    dropped_words: DroppedWords,
    origin: Origin,
}

impl TranscriptSegment {
    pub fn new(
        text: impl Into<String>,
        span: Option<std::ops::Range<u64>>,
    ) -> Result<Self, TranscriptionError> {
        let text = text.into();
        let trimmed = text.trim();
        if trimmed.is_empty() || span.as_ref().is_some_and(|span| span.start > span.end) {
            return Err(TranscriptionError::InvalidSegment);
        }
        Ok(Self {
            text: if trimmed.len() == text.len() {
                text.into_boxed_str()
            } else {
                trimmed.into()
            },
            timing: if span.is_some() {
                Timing::Grouped
            } else {
                Timing::Unaligned
            },
            span,
            source_window: None,
            boundary_before: HeardBoundary::Unknown,
            dropped_words: DroppedWords::Nowhere,
            origin: Origin::default(),
        })
    }

    fn spanned(words: &[String], span: Option<std::ops::Range<u64>>) -> Option<Self> {
        let text = words.join(" ");
        (!text.is_empty()).then_some(Self {
            text: text.into_boxed_str(),
            span,
            timing: Timing::Unaligned,
            source_window: None,
            boundary_before: HeardBoundary::Unknown,
            dropped_words: DroppedWords::Nowhere,
            origin: Origin::default(),
        })
    }

    /// One segment for words that were each timed, keeping every timing.
    fn timed(words: &[(String, std::ops::Range<u64>)]) -> Option<Self> {
        let span = envelope(words.iter().map(|(_, span)| span.clone()))?;
        let texts: Vec<&str> = words.iter().map(|(text, _)| text.as_str()).collect();
        Some(Self {
            text: texts.join(" ").into_boxed_str(),
            span: Some(span),
            timing: Timing::Words {
                spans: words.iter().map(|(_, span)| span.clone()).collect(),
                inferred: Box::default(),
            },
            source_window: None,
            boundary_before: HeardBoundary::Unknown,
            dropped_words: DroppedWords::Nowhere,
            origin: Origin::default(),
        })
    }

    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Where the segment's audio sits in its recording, when word timestamps
    /// pin it. Lets a caller measure the silence between two segments.
    pub fn span(&self) -> Option<std::ops::Range<u64>> {
        self.span.clone()
    }

    /// Audio spans in word order. Returns `None` if any timing was inferred.
    pub fn word_spans(&self) -> Option<&[std::ops::Range<u64>]> {
        match &self.timing {
            Timing::Words { spans, inferred } if inferred.is_empty() => Some(spans),
            _ => None,
        }
    }

    pub fn has_word_timings(&self) -> bool {
        matches!(self.timing, Timing::Words { .. })
    }

    pub fn has_inferred_sources(&self) -> bool {
        match &self.timing {
            Timing::Words { inferred, .. } => !inferred.is_empty(),
            Timing::Unaligned => false,
            Timing::Grouped | Timing::Shared(_) => true,
        }
    }

    #[must_use]
    pub(crate) fn with_inferred_sources(
        mut self,
        sources: impl IntoIterator<Item = (usize, std::ops::Range<u64>)>,
    ) -> Self {
        let sources = sources.into_iter().inspect(|(_, source)| {
            if let Some(span) = &mut self.span {
                span.start = span.start.min(source.start);
                span.end = span.end.max(source.end);
            }
        });
        if let Timing::Words { spans, inferred } = &mut self.timing {
            *inferred = sources
                .map(|(index, source)| {
                    spans[index] = source;
                    index
                })
                .collect();
        } else {
            let mut sources = sources.peekable();
            if sources.peek().is_some() {
                self.timing = Timing::Shared(sources.map(|(_, span)| span).collect());
            }
        }
        self
    }

    pub fn inferred_sources(&self) -> impl Iterator<Item = (usize, &std::ops::Range<u64>)> {
        let (spans, inferred) = match &self.timing {
            Timing::Words { spans, inferred } => (spans.as_ref(), inferred.as_ref()),
            _ => (&[][..], &[][..]),
        };
        inferred.iter().map(|&index| (index, &spans[index]))
    }

    pub fn shared_sources(&self) -> &[std::ops::Range<u64>] {
        match &self.timing {
            Timing::Shared(sources) => sources,
            _ => &[],
        }
    }

    #[cfg(any(test, all(feature = "silero", not(target_family = "wasm"))))]
    pub(crate) fn word_timings(&self) -> Option<impl ExactSizeIterator<Item = WordTiming<'_>>> {
        let Timing::Words { spans, inferred } = &self.timing else {
            return None;
        };
        let mut inferred = inferred.iter().copied().peekable();
        Some(
            spans
                .iter()
                .enumerate()
                .map(move |(i, span)| match inferred.next_if_eq(&i) {
                    Some(_) => WordTiming::Inferred(span),
                    None => WordTiming::Measured(span),
                }),
        )
    }

    /// How the decode that delivered this segment heard the boundary before
    /// it. A streamed segment decoded with the audio before its cut carries
    /// the model's own reading.
    pub fn boundary_before(&self) -> &HeardBoundary {
        &self.boundary_before
    }

    /// Whether the word before this segment ended a sentence, as
    /// [`boundary_before`](Self::boundary_before) reads it.
    pub fn sentence_ended_before(&self) -> Option<bool> {
        self.boundary_before.ended()
    }

    pub(crate) fn sources_of(&self, text: &str) -> Sources {
        self.origin.sources_of(&self.text, text)
    }

    #[must_use]
    pub fn with_boundary_before(mut self, boundary: HeardBoundary) -> Self {
        self.boundary_before = boundary;
        self
    }

    pub fn dropped_words(&self) -> DroppedWords {
        self.dropped_words
    }

    #[must_use]
    pub fn with_dropped_words(mut self, dropped_words: DroppedWords) -> Self {
        self.dropped_words = dropped_words;
        self
    }

    pub fn source_window(&self) -> Option<std::ops::Range<u64>> {
        self.source_window.clone()
    }

    fn source_spans(&self) -> impl Iterator<Item = &std::ops::Range<u64>> {
        self.span.iter().chain(self.shared_sources())
    }

    pub fn with_source_window(
        mut self,
        window: std::ops::Range<u64>,
    ) -> Result<Self, TranscriptionError> {
        if window.start > window.end
            || self
                .source_spans()
                .any(|span| span.start < window.start || span.end > window.end)
        {
            return Err(TranscriptionError::InvalidSegment);
        }
        self.source_window = Some(window);
        Ok(self)
    }

    pub fn with_word_spans(
        self,
        words: Vec<std::ops::Range<u64>>,
    ) -> Result<Self, TranscriptionError> {
        self.with_word_sources(words, Vec::new())
    }

    pub fn with_word_sources(
        mut self,
        words: Vec<std::ops::Range<u64>>,
        inferred: Vec<usize>,
    ) -> Result<Self, TranscriptionError> {
        let Some(span) = &self.span else {
            return Err(TranscriptionError::InvalidSegment);
        };
        if matches!(self.timing, Timing::Shared(_))
            || self.inferred_sources().next().is_some()
            || words.len() != self.text.split_whitespace().count()
            || inferred.last().is_some_and(|&index| index >= words.len())
            || inferred.windows(2).any(|pair| pair[0] >= pair[1])
            || words
                .iter()
                .any(|word| word.start > word.end || word.start < span.start || word.end > span.end)
        {
            return Err(TranscriptionError::InvalidSegment);
        }
        self.timing = Timing::Words {
            spans: words.into_boxed_slice(),
            inferred: inferred.into_boxed_slice(),
        };
        Ok(self)
    }

    pub fn with_shared_sources(
        mut self,
        sources: Vec<std::ops::Range<u64>>,
    ) -> Result<Self, TranscriptionError> {
        if !matches!(self.timing, Timing::Unaligned | Timing::Grouped)
            || sources.is_empty()
            || sources.iter().any(|source| {
                source.start > source.end
                    || self
                        .span
                        .iter()
                        .chain(&self.source_window)
                        .any(|outer| source.start < outer.start || source.end > outer.end)
            })
        {
            return Err(TranscriptionError::InvalidSegment);
        }
        self.timing = Timing::Shared(sources.into());
        Ok(self)
    }

    pub fn without_word_timings(mut self) -> Self {
        if let Timing::Shared(sources) = &self.timing
            && let Some(shared) = envelope(self.span.iter().chain(sources.iter()).cloned())
        {
            self.span = Some(shared);
        }
        self.timing = if self.span.is_some() {
            Timing::Grouped
        } else {
            Timing::Unaligned
        };
        self
    }

    pub fn bounded(self, audio_end: u64) -> Result<Self, TranscriptionError> {
        self.map_spans(|span| bounded_span(span.clone(), audio_end))
    }

    pub fn at_offset(self, offset: u64) -> Result<Self, TranscriptionError> {
        if offset == 0 {
            return Ok(self);
        }
        self.map_spans(|span| {
            let shift = |sample: u64| {
                sample
                    .checked_add(offset)
                    .ok_or(TranscriptionError::InvalidSegment)
            };
            Ok(shift(span.start)?..shift(span.end)?)
        })
    }

    fn map_spans(
        mut self,
        map: impl Fn(&std::ops::Range<u64>) -> Result<std::ops::Range<u64>, TranscriptionError>,
    ) -> Result<Self, TranscriptionError> {
        let apply = |span: &mut std::ops::Range<u64>| {
            *span = map(span)?;
            Ok::<_, TranscriptionError>(())
        };
        self.source_window
            .iter_mut()
            .chain(&mut self.span)
            .try_for_each(apply)?;
        match &mut self.timing {
            Timing::Words { spans, .. } => spans.iter_mut().try_for_each(apply)?,
            Timing::Shared(sources) => std::sync::Arc::make_mut(sources)
                .iter_mut()
                .try_for_each(apply)?,
            Timing::Grouped | Timing::Unaligned => {}
        }
        Ok(self)
    }

    /// The same segment with only the words `keep` marks: one mark per
    /// timed word, or one for the whole of an untimed segment. `None` when
    /// it keeps none.
    #[cfg(all(feature = "silero", not(target_family = "wasm")))]
    pub(crate) fn keeping(&self, keep: &[bool]) -> Option<Self> {
        let Some(timings) = self.word_timings() else {
            assert_eq!(keep.len(), 1, "one mark per segment");
            return keep[0].then(|| self.clone());
        };
        assert_eq!(keep.len(), timings.len(), "one mark per word");
        let mut words = Vec::new();
        let mut inferred = Vec::new();
        for ((text, timing), kept) in self.text.split_whitespace().zip(timings).zip(keep) {
            if !kept {
                continue;
            }
            let span = match timing {
                WordTiming::Measured(span) => span,
                WordTiming::Inferred(source) => {
                    inferred.push(words.len());
                    source
                }
            };
            words.push((text.to_owned(), span.clone()));
        }
        let mut segment = Self::timed(&words)?;
        if let Timing::Words { inferred: kept, .. } = &mut segment.timing {
            *kept = inferred.into_boxed_slice();
        }
        segment.source_window.clone_from(&self.source_window);
        segment.dropped_words = self.dropped_words;
        // The reading describes the word before the first one.
        if keep[0] {
            segment.boundary_before.clone_from(&self.boundary_before);
        }
        segment.origin = self.origin.keeping(keep);
        Some(segment)
    }

    pub fn into_text(self) -> String {
        self.text.into_string()
    }

    /// Rewrites the text, which leaves the word timings nothing to match.
    pub(crate) fn rewrite(&mut self, text: &str) {
        if text == self.as_str() {
            return;
        }
        if let Timing::Words { spans, inferred } = &self.timing {
            self.timing = if inferred.is_empty() {
                Timing::Unaligned
            } else {
                Timing::Shared(inferred.iter().map(|&index| spans[index].clone()).collect())
            };
        }
        self.origin.rewrite(&self.text, text);
        self.text = text.into();
    }
}

fn envelope(spans: impl IntoIterator<Item = std::ops::Range<u64>>) -> Option<std::ops::Range<u64>> {
    spans
        .into_iter()
        .reduce(|covered, span| covered.start.min(span.start)..covered.end.max(span.end))
}

fn bounded_span(
    span: std::ops::Range<u64>,
    audio_end: u64,
) -> Result<std::ops::Range<u64>, TranscriptionError> {
    let end = span.end.min(audio_end);
    if span.start > end || (span.start == end && span.end > span.start) {
        return Err(TranscriptionError::InvalidSegment);
    }
    // An instantaneous EOF timing belongs to the audio just before EOF.
    let start = if span.start == audio_end && audio_end > 0 {
        audio_end - 1
    } else {
        span.start
    };
    Ok(start..end)
}

impl std::fmt::Debug for TranscriptSegment {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("TranscriptSegment")
            .field("bytes", &self.text.len())
            .field("span", &self.span)
            .finish()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Language {
    Automatic,
    Specific(LanguageCode),
}

impl Language {
    const AUTOMATIC: &str = "auto";

    pub const ENGLISH: Self = Self::Specific(LanguageCode(Cow::Borrowed(LanguageCode::ENGLISH)));

    pub fn as_str(&self) -> &str {
        match self {
            Self::Automatic => Self::AUTOMATIC,
            Self::Specific(code) => code.as_str(),
        }
    }

    /// Whether this names English, in any region. `Automatic` names no
    /// language, so layers that read English words skip it.
    pub fn is_english(&self) -> bool {
        self.matches(LanguageCode::ENGLISH)
    }

    /// Whether both name one language, in any region. `Automatic` names none.
    pub fn same_language(&self, other: &Self) -> bool {
        match (self, other) {
            (Self::Specific(one), Self::Specific(other)) => one.primary() == other.primary(),
            _ => false,
        }
    }

    fn matches(&self, code: &str) -> bool {
        if code.eq_ignore_ascii_case(Self::AUTOMATIC) {
            return matches!(self, Self::Automatic);
        }
        match self {
            Self::Automatic => false,
            Self::Specific(language) => {
                language.as_str().eq_ignore_ascii_case(code)
                    || language.primary().eq_ignore_ascii_case(code)
            }
        }
    }
}

/// Reads back what [`Language::as_str`] writes.
impl std::str::FromStr for Language {
    type Err = LanguageCodeError;

    fn from_str(value: &str) -> Result<Self, Self::Err> {
        if value.trim().eq_ignore_ascii_case(Self::AUTOMATIC) {
            return Ok(Self::Automatic);
        }
        LanguageCode::new(value).map(Self::Specific)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageCode(Cow<'static, str>);

impl LanguageCode {
    const ENGLISH: &str = "en";

    pub fn english() -> Self {
        Self(Cow::Borrowed(Self::ENGLISH))
    }

    pub fn new(value: impl Into<String>) -> Result<Self, LanguageCodeError> {
        let value = value.into();
        let value = value.trim();
        if value.is_empty() {
            return Err(LanguageCodeError::Empty);
        }
        if value.len() > MAX_LANGUAGE_CODE_BYTES {
            return Err(LanguageCodeError::TooLong {
                actual_bytes: value.len(),
                maximum_bytes: MAX_LANGUAGE_CODE_BYTES,
            });
        }
        let mut segments = value.split('-');
        let valid_primary = segments.next().is_some_and(|segment| {
            !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_alphabetic())
        });
        let valid_subtags = segments.all(|segment| {
            !segment.is_empty() && segment.bytes().all(|byte| byte.is_ascii_alphanumeric())
        });
        if !valid_primary || !valid_subtags {
            return Err(LanguageCodeError::Malformed(value.to_owned()));
        }
        Ok(Self(Cow::Owned(value.to_ascii_lowercase())))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    /// The language without its region or script: `en` of `en-us`.
    pub fn primary(&self) -> &str {
        self.0
            .split_once('-')
            .map_or(self.as_str(), |(primary, _)| primary)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum LanguageCodeError {
    #[error("recognition language code must not be empty")]
    Empty,

    #[error(
        "recognition language code contains {actual_bytes} bytes; maximum is {maximum_bytes} bytes"
    )]
    TooLong {
        actual_bytes: usize,
        maximum_bytes: usize,
    },

    #[error("recognition language code is malformed: {0:?}")]
    Malformed(String),
}

#[derive(Clone, PartialEq, Eq)]
pub struct Transcript(String);

impl Transcript {
    pub fn new(text: impl Into<String>) -> Result<Self, TranscriptionError> {
        let text = text.into();
        let text = text.trim();
        if text.is_empty() {
            return Err(TranscriptionError::NoSpeech);
        }
        Ok(Self(text.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    pub fn into_text(self) -> String {
        self.0
    }
}

impl std::fmt::Debug for Transcript {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Transcript")
            .field("bytes", &self.0.len())
            .finish()
    }
}

#[derive(Debug, thiserror::Error)]
pub enum TranscriptionError {
    #[error("the {backend} model cannot be used")]
    Model {
        backend: &'static str,
        #[source]
        source: ModelError,
    },

    #[error("failed to load the {backend} model {model}")]
    Load {
        backend: &'static str,
        model: String,
        #[source]
        source: BackendError,
    },

    #[error("the recording being transcribed failed")]
    Capture(#[source] CaptureError),

    #[error("{backend} inference failed")]
    Inference {
        backend: &'static str,
        #[source]
        source: BackendError,
    },

    #[error("{backend} cannot transcribe {language:?}")]
    UnsupportedLanguage {
        backend: &'static str,
        language: String,
    },

    #[error("the {backend} backend is not available on {}", std::env::consts::OS)]
    UnsupportedBackend { backend: &'static str },

    #[error("the {backend} backend has no gpu support on {}", std::env::consts::OS)]
    UnsupportedDevice { backend: &'static str },

    #[error("the engine was asked to stream natively but offers no stream")]
    NoNativeStream,

    #[error("the model loader stopped unexpectedly")]
    LoadPanicked,

    /// The model's last load failed, so this call doesn't load it again.
    #[error("the model failed to load and stays unavailable until it loads again")]
    ModelUnavailable,

    #[error("transcription was cancelled")]
    Cancelled,

    #[error("no speech was transcribed")]
    NoSpeech,

    #[error("the recognizer was asked to run an operation but offers none")]
    NoDelegatedOperation,

    #[error("transcript segment has invalid text or audio bounds")]
    InvalidSegment,

    #[error("transcript processing failed")]
    Processing(#[source] layer::Error),

    #[error(transparent)]
    Incomplete(#[from] Incomplete),
}

const UNRESOLVED: &str = "the transcription contains unresolved speech";

#[derive(Debug, thiserror::Error)]
#[error("{UNRESOLVED}")]
pub struct Incomplete {
    review: Option<Box<TranscriptSegment>>,
}

impl Incomplete {
    pub fn review(&self) -> Option<&TranscriptSegment> {
        self.review.as_deref()
    }

    pub fn without_review(mut self) -> Self {
        self.review = None;
        self
    }
}

impl TranscriptionError {
    pub fn incomplete(review: Option<TranscriptSegment>) -> Self {
        Self::Incomplete(Incomplete {
            review: review.map(Box::new),
        })
    }

    pub fn unresolved(&self) -> Option<&Incomplete> {
        match self {
            Self::Incomplete(incomplete) => Some(incomplete),
            _ => None,
        }
    }
}

/// The shared model validators, answering in this capability's vocabulary.
#[cfg(not(target_family = "wasm"))]
pub fn validate_model_file(
    path: PathBuf,
    backend: &'static str,
) -> Result<PathBuf, TranscriptionError> {
    crate::backend::validate_model_file(path)
        .map_err(|source| TranscriptionError::Model { backend, source })
}

#[cfg(not(target_family = "wasm"))]
pub fn validate_model_directory(
    path: PathBuf,
    backend: &'static str,
    required: &[&'static str],
) -> Result<PathBuf, TranscriptionError> {
    crate::backend::validate_model_directory(path, required)
        .map_err(|source| TranscriptionError::Model { backend, source })
}

// Accept automatic detection and English, regional variants included; reject
// other explicit languages.
pub fn english_only(backend: &'static str, language: &Language) -> Result<(), TranscriptionError> {
    match language {
        Language::Specific(code) if !language.is_english() => {
            Err(TranscriptionError::UnsupportedLanguage {
                backend,
                language: code.as_str().to_owned(),
            })
        }
        _ => Ok(()),
    }
}

#[cfg(test)]
mod operation_source_tests {
    use std::collections::VecDeque;
    use std::sync::{Arc, Mutex};

    use super::*;

    #[derive(Clone)]
    struct Delegated {
        openings: Arc<Mutex<Vec<bool>>>,
    }

    impl Recognizer for Delegated {
        fn validate_language(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _: &[f32],
            _: &Language,
            _: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            panic!("the delegated operation owns decoding")
        }

        fn open_operation(
            &self,
            _: &Language,
            incremental: bool,
            _: &CancelToken,
        ) -> Result<Option<OperationSource>, TranscriptionError> {
            self.openings.lock().unwrap().push(incremental);
            let mut steps = VecDeque::from([
                OperationStep::Update {
                    update: TranscriptUpdate::Provisional {
                        text: "hello".into(),
                        source_window: None,
                    },
                    retained_from: 0,
                    decoded_to: 20,
                    completed: None,
                },
                OperationStep::Update {
                    update: TranscriptUpdate::Finalized(TranscriptSegment::new(
                        "hello world",
                        Some(10..30),
                    )?),
                    retained_from: 10,
                    decoded_to: 30,
                    completed: Some(Transcript::new("hello world")?),
                },
                OperationStep::Complete {
                    transcript: Transcript::new("hello world")?,
                    retained_from: 30,
                    decoded_to: 40,
                },
            ]);
            Ok(Some(OperationSource::new("remote", move |recording, _| {
                recording.fill().map_err(TranscriptionError::Capture)?;
                Ok(steps.pop_front().expect("completion stops polling"))
            })))
        }
    }

    #[test]
    fn delegated_updates_preserve_completion_and_audio_spans() {
        let openings = Arc::new(Mutex::new(Vec::new()));
        let recognizer: Arc<dyn Recognizer> = Arc::new(Delegated {
            openings: Arc::clone(&openings),
        });
        let transcription = Transcription::<_, Streaming>::delegated(recognizer);
        let mut recording = RecordingReader::from_samples(&[0.5; 40]);
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(matches!(
            operation.next_update(&mut recording).unwrap(),
            Some(TranscriptUpdate::Provisional { text, .. }) if text == "hello"
        ));
        assert!(operation.completed().is_none());
        assert_eq!(recording.held_to(), 40);
        assert_eq!(operation.decoded_to(), 20);
        let Some(TranscriptUpdate::Finalized(segment)) =
            operation.next_update(&mut recording).unwrap()
        else {
            panic!("the next update is finalized");
        };
        assert_eq!(segment.span(), Some(10..30));
        assert_eq!(operation.retained_from(), 10);
        assert_eq!(operation.decoded_to(), 30);
        assert_eq!(operation.completed().unwrap().as_str(), "hello world");
        assert!(!operation.words_settled());
        assert!(operation.next_update(&mut recording).unwrap().is_none());
        assert!(operation.words_settled());
        assert_eq!(operation.retained_from(), 30);
        assert_eq!(operation.decoded_to(), 40);
        assert_eq!(
            operation.finish(&mut recording).unwrap().as_str(),
            "hello world"
        );
        transcription
            .start_whole(&Language::Automatic, &CancelToken::never())
            .unwrap();
        assert_eq!(*openings.lock().unwrap(), [true, false]);
    }

    #[test]
    fn boxed_whole_operations_skip_previews_and_open_once() {
        let openings = Arc::new(Mutex::new(Vec::new()));
        let recognizer: Box<dyn Recognizer> = Box::new(Delegated {
            openings: Arc::clone(&openings),
        });
        let transcription = Transcription::<_, Whole>::delegated(recognizer);
        let mut recording = RecordingReader::from_samples(&[0.5; 40]);
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(matches!(
            operation.next(&mut recording, false).unwrap(),
            Some(TranscriptUpdate::Finalized(_))
        ));
        assert_eq!(
            operation.finish(&mut recording).unwrap().as_str(),
            "hello world"
        );
        assert_eq!(*openings.lock().unwrap(), [false]);
    }

    #[test]
    fn a_delegated_operation_skips_no_audio() {
        let recognizer: Arc<dyn Recognizer> = Arc::new(Delegated {
            openings: Arc::new(Mutex::new(Vec::new())),
        });
        let transcription = Transcription::<_, Streaming>::delegated(recognizer);
        let mut recording = RecordingReader::from_samples(&[0.5; 40]);
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(!operation.skip_before(&mut recording, 20).unwrap());

        assert_eq!(recording.held_from(), 0);
    }

    struct Local;

    impl Recognizer for Local {
        fn validate_language(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _: &[f32],
            _: &Language,
            _: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            Ok(Hypothesis::new("local words"))
        }
    }

    #[test]
    fn only_a_delegated_plan_runs_the_recognizers_operation() {
        let openings = Arc::new(Mutex::new(Vec::new()));
        let delegating = Delegated {
            openings: Arc::clone(&openings),
        };
        let local = Transcription::agreement(Cadence::from_millis(10, 20), delegating.clone());
        assert_eq!(local.start(&Language::Automatic).unwrap().served_by(), None);
        assert!(openings.lock().unwrap().is_empty());
        let delegated = Transcription::<_, Whole>::delegated(delegating);
        assert_eq!(
            delegated.start(&Language::Automatic).unwrap().served_by(),
            Some("remote")
        );
        assert!(matches!(
            Transcription::<_, Whole>::delegated(Local).start(&Language::Automatic),
            Err(TranscriptionError::NoDelegatedOperation)
        ));
    }

    #[test]
    fn cancellation_during_a_delegated_step_discards_its_result() {
        let cancel = CancelToken::new();
        let trigger = cancel.clone();
        let mut source = OperationSource::new("remote", move |_, _| {
            trigger.cancel();
            Ok(OperationStep::Complete {
                transcript: Transcript::new("must not escape")?,
                retained_from: 0,
                decoded_to: 0,
            })
        });
        let mut recording = RecordingReader::from_samples(&[]);

        assert!(matches!(
            source.next(&mut recording, &mut Ordinals::default(), true, &cancel),
            Err(TranscriptionError::Cancelled)
        ));
    }
}

#[cfg(test)]
mod segment_tests {
    use super::*;

    #[cfg(all(feature = "silero", not(target_family = "wasm")))]
    #[test]
    fn a_segment_keeps_the_words_asked_for_with_their_timings() {
        let words = [
            ("one".to_owned(), 0..10),
            ("two".to_owned(), 20..30),
            ("three".to_owned(), 40..50),
        ];
        let timed = TranscriptSegment::timed(&words)
            .expect("words to join")
            .with_source_window(0..60)
            .unwrap();
        let untimed = TranscriptSegment::new("one two", None).unwrap();
        let overlapping = TranscriptSegment::new("one two three", Some(10..80))
            .unwrap()
            .with_word_spans(vec![30..80, 10..50, 40..60])
            .unwrap()
            .with_source_window(0..100)
            .unwrap();

        for (segment, keep, text, span, word_spans, source_window) in [
            (
                &timed,
                &[false, true, true][..],
                "two three",
                Some(20..50),
                Some(&[20..30, 40..50][..]),
                Some(0..60),
            ),
            (&untimed, &[true][..], "one two", None, None, None),
            (
                &overlapping,
                &[true, true, false][..],
                "one two",
                Some(10..80),
                Some(&[30..80, 10..50][..]),
                Some(0..100),
            ),
        ] {
            let kept = segment.keeping(keep).expect("words kept");

            assert_eq!(kept.as_str(), text);
            assert_eq!(kept.span(), span);
            assert_eq!(kept.word_spans(), word_spans);
            assert_eq!(kept.source_window(), source_window);
            assert!(segment.keeping(&vec![false; keep.len()]).is_none());
            if let Some(words) = word_spans {
                assert!(kept.with_word_spans(words.to_vec()).is_ok());
            }
        }
    }

    #[cfg(all(
        feature = "latency-bench",
        feature = "silero",
        not(target_family = "wasm")
    ))]
    #[test]
    fn a_segment_keeps_the_ordinals_of_the_words_it_keeps() {
        let mut ordinals = Ordinals::default();
        let mut before = TranscriptSegment::new("before", None).unwrap();
        ordinals.number(&mut before);
        let words = [
            ("one".to_owned(), 0..10),
            ("two".to_owned(), 20..30),
            ("three".to_owned(), 40..50),
        ];
        let mut segment = TranscriptSegment::timed(&words).expect("words to join");
        ordinals.number(&mut segment);

        let kept = segment.keeping(&[true, false, true]).expect("words kept");

        assert_eq!(kept.ordinal(), 1);
        assert_eq!(kept.word_ordinals(), [1, 3]);
    }

    #[test]
    fn word_spans_must_match_the_text_and_its_audio() {
        let segment = || TranscriptSegment::new("one two", Some(0..30)).unwrap();
        assert!(segment().with_word_spans(vec![0..10, 20..30]).is_ok());
        let reversed = std::ops::Range { start: 25, end: 20 };
        let missing = std::iter::once(0..10).collect();
        for spans in [missing, vec![0..10, 20..31], vec![0..10, reversed]] {
            assert!(segment().with_word_spans(spans).is_err());
        }
    }

    #[test]
    fn moving_a_saved_phrase_preserves_every_source_and_rejects_overflow() {
        let mut segment = TranscriptSegment::new("one two", Some(1..10))
            .unwrap()
            .with_word_sources(vec![1..3, 2..10], vec![1])
            .unwrap()
            .with_source_window(0..12)
            .unwrap();
        segment.rewrite("one two");
        let shifted = segment.clone().at_offset(20).unwrap();
        assert_eq!(shifted.span(), Some(21..30));
        assert_eq!(shifted.source_window(), Some(20..32));
        assert!(shifted.inferred_sources().eq([(1, &(22..30))]));
        assert!(segment.clone().at_offset(u64::MAX - 10).is_err());
        segment.rewrite("12");
        assert_eq!(
            segment.at_offset(20).unwrap().shared_sources(),
            std::slice::from_ref(&(22..30))
        );
    }

    #[test]
    fn bounding_a_segment_preserves_its_word_alignment() {
        let segment = TranscriptSegment::new("one two", Some(0..40))
            .unwrap()
            .with_word_spans(vec![0..10, 20..40])
            .unwrap()
            .with_source_window(0..45)
            .unwrap()
            .bounded(30)
            .unwrap();
        assert_eq!(segment.span(), Some(0..30));
        assert_eq!(segment.word_spans(), Some(&[0..10, 20..30][..]));
        assert_eq!(segment.source_window(), Some(0..30));
        let eof = TranscriptSegment::new("end", Some(30..30))
            .unwrap()
            .with_word_spans(std::iter::once(30..30).collect())
            .unwrap()
            .bounded(30)
            .unwrap();
        assert_eq!(eof.word_spans(), Some(std::slice::from_ref(&(29..30))));
    }

    #[test]
    fn external_segments_reject_empty_text_and_reversed_spans() {
        assert!(TranscriptSegment::new(" ", None).is_err());
        let reversed = std::ops::Range { start: 30, end: 10 };
        assert!(TranscriptSegment::new("hello", Some(reversed)).is_err());
        let segment = TranscriptSegment::new(" hello ", Some(10..10)).unwrap();
        assert_eq!(segment.as_str(), "hello");
        assert_eq!(segment.span(), Some(10..10));
    }
}

#[cfg(test)]
mod word_timing_tests {
    use super::*;

    fn token(text: &str, start: f32, end: f32) -> (&str, TimedWord) {
        (text, TimedWord { start, end })
    }

    #[test]
    fn punctuation_only_words_and_spoken_symbols_keep_their_timings() {
        let words = word_timings([
            token(" .", 0.0, 0.1),
            token("..", 0.1, 0.2),
            token(" $", 0.2, 0.3),
            token("5", 0.3, 0.4),
            token(" -", 0.4, 0.5),
            token("20", 0.5, 0.6),
            token("%", 0.6, 0.7),
            token(" .", 0.7, 0.8),
            token("5", 0.8, 0.9),
            token(".", 0.9, 1.0),
        ]);
        assert_eq!(
            words,
            [
                TimedWord {
                    start: 0.0,
                    end: 0.2
                },
                TimedWord {
                    start: 0.2,
                    end: 0.4
                },
                TimedWord {
                    start: 0.4,
                    end: 0.7
                },
                TimedWord {
                    start: 0.7,
                    end: 0.9
                },
            ]
        );
    }

    #[test]
    fn tokens_group_into_words_at_the_sentencepiece_marker() {
        let tokens = [
            token("\u{2581}hel", 0.0, 0.2),
            token("lo", 0.2, 0.4),
            token(",", 0.4, 0.5),
            token("\u{2581}world", 0.6, 0.9),
        ];
        let words = word_timings(tokens);
        assert_eq!(words.len(), 2);
        assert_eq!((words[0].start, words[0].end), (0.0, 0.4));
        assert_eq!((words[1].start, words[1].end), (0.6, 0.9));
    }

    #[test]
    fn tokens_group_into_words_at_a_leading_space() {
        let tokens = [
            token(" hel", 0.0, 0.2),
            token("lo", 0.2, 0.4),
            token(",", 0.4, 0.5),
            token(" world", 0.6, 0.9),
        ];
        let words = word_timings(tokens);
        assert_eq!(words.len(), 2);
        assert_eq!((words[0].start, words[0].end), (0.0, 0.4));
        assert_eq!((words[1].start, words[1].end), (0.6, 0.9));
    }

    #[test]
    fn word_timings_count_what_the_text_splits_into() {
        // A bare marker, a digit run, and a token holding two words.
        let tokens = [
            token("\u{2581}", 0.0, 0.1),
            token("\u{2581}1", 0.1, 0.2),
            token("8", 0.2, 0.3),
            token("9", 0.3, 0.4),
            token("\u{2581}years old", 0.4, 0.8),
            token(".", 0.8, 0.9),
        ];
        let text: String = tokens
            .iter()
            .map(|(text, _)| text.replace('\u{2581}', " "))
            .collect();
        let words = word_timings(tokens);
        assert_eq!(words.len(), text.split_whitespace().count());
        assert_eq!((words[0].start, words[0].end), (0.1, 0.4));
        assert_eq!((words[2].start, words[2].end), (0.4, 0.8));
    }

    #[test]
    fn word_timing_conversion_rejects_invalid_values_and_overflow() {
        for (start, end, origin) in [
            (f32::NAN, 0.5, 0),
            (0.0, f32::NAN, 0),
            (f32::NEG_INFINITY, 0.5, 0),
            (0.0, f32::INFINITY, 0),
            (-0.1, 0.5, 0),
            (0.5, 0.1, 0),
            (0.0, f32::MAX, 0),
            (0.0, 0.5, u64::MAX - 7_999),
        ] {
            assert!(matches!(
                TimedWord { start, end }.span_from(origin),
                Err(TranscriptionError::InvalidSegment)
            ));
        }
    }

    #[test]
    fn word_timing_conversion_accepts_zero_duration() {
        let (start, end, origin, expected) = (0.0, 0.0, 0, 0..0);
        assert_eq!(
            TimedWord { start, end }.span_from(origin).unwrap(),
            expected
        );
    }

    #[test]
    fn a_word_timing_rounds_to_the_nearest_sample() {
        // 0.10003 s is 1600.48 samples and 0.20004 s is 3200.64.
        let word = TimedWord {
            start: 0.100_03,
            end: 0.200_04,
        };

        assert_eq!(word.span_from(1_000).unwrap(), 2_600..4_201);
    }
}

#[cfg(test)]
mod language_tests {
    use super::*;

    const BACKEND: &str = "test-backend";

    #[test]
    fn detection_and_english_are_accepted() {
        assert!(english_only(BACKEND, &Language::Automatic).is_ok());
        assert!(english_only(BACKEND, &Language::ENGLISH).is_ok());

        let regional = LanguageCode::new("en-GB").expect("en-GB is a valid code");
        assert!(english_only(BACKEND, &Language::Specific(regional)).is_ok());
    }

    #[test]
    fn a_language_list_holds_regions_and_replaced_codes() {
        let languages = Languages {
            codes: &["en", "pt", "nb", "fil", "jv"],
            detects: true,
        };
        let holds = |code: &str| languages.contains(&LanguageCode::new(code).unwrap());

        for code in ["en-US", "pt-BR", "no", "nb", "tl", "fil", "jw", "jv"] {
            assert!(holds(code), "{code}");
        }
        for code in ["auto-US", "xx"] {
            assert!(!holds(code), "{code}");
        }
    }

    #[test]
    fn language_parses_what_as_str_writes() {
        for language in [
            Language::Automatic,
            Language::Specific(LanguageCode::new("en-GB").expect("en-GB is a valid code")),
        ] {
            assert_eq!(language.as_str().parse::<Language>().ok(), Some(language));
        }
        assert_eq!(" AUTO".parse::<Language>().ok(), Some(Language::Automatic));
        assert!(matches!(
            "en_GB".parse::<Language>(),
            Err(LanguageCodeError::Malformed(_))
        ));
    }

    #[test]
    fn another_language_is_refused_by_name() {
        let code = LanguageCode::new("de").expect("de is a valid code");

        let error = english_only(BACKEND, &Language::Specific(code))
            .expect_err("another language must be refused");

        assert!(matches!(
            error,
            TranscriptionError::UnsupportedLanguage { language, .. } if language == "de"
        ));
    }
}

#[cfg(test)]
mod coordinator_tests {
    use std::sync::{Arc, Mutex};

    use crate::audio::testing::recorded;

    use super::*;

    struct FakeRecognizer {
        response: &'static str,
        words: Vec<TimedWord>,
        reject_language: bool,
        inputs: Mutex<Vec<usize>>,
    }

    impl FakeRecognizer {
        fn answering(response: &'static str) -> Self {
            Self {
                response,
                words: Vec::new(),
                reject_language: false,
                inputs: Mutex::new(Vec::new()),
            }
        }

        fn with_words(mut self, words: Vec<TimedWord>) -> Self {
            self.words = words;
            self
        }

        fn inputs(&self) -> Vec<usize> {
            self.inputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone()
        }
    }

    impl Recognizer for FakeRecognizer {
        fn validate_language(
            &self,
            language: &Language,
            _cancel: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            if self.reject_language {
                return Err(TranscriptionError::UnsupportedLanguage {
                    backend: "fake",
                    language: language.as_str().to_owned(),
                });
            }
            Ok(())
        }

        fn recognize_with(
            &self,
            samples: &[f32],
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            self.inputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(samples.len());
            Ok(Hypothesis::with_words(self.response, self.words.clone()))
        }
    }

    /// An engine that streams natively: every chunk answers "hello".
    struct Chunked;

    struct HelloStream;

    impl ChunkStream for HelloStream {
        fn chunk_samples(&self) -> usize {
            2
        }

        fn feed(&mut self, chunk: &[f32]) -> Result<Emitted, TranscriptionError> {
            Ok(Emitted {
                words: Hypothesis::new(match chunk.iter().any(|sample| *sample != 0.0) {
                    true => "hello",
                    false => "",
                }),
                joins_previous: false,
            })
        }
    }

    impl Recognizer for Chunked {
        fn validate_language(
            &self,
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            _samples: &[f32],
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            unreachable!("a native stream never decodes a bounded input")
        }

        fn open_stream(
            &self,
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
            Ok(Some(Box::new(HelloStream)))
        }
    }

    #[test]
    fn a_boxed_or_shared_recognizer_still_receives_favored_words() {
        #[derive(Default)]
        struct Remembering(Mutex<Vec<FavoredWords>>);

        impl Recognizer for Remembering {
            fn validate_language(
                &self,
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }

            fn recognize_with(
                &self,
                _samples: &[f32],
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                unreachable!("nothing is decoded")
            }

            fn favor(
                &self,
                words: &FavoredWords,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                self.0.lock().unwrap().push(words.clone());
                Ok(())
            }
        }

        let recognizer = Arc::new(Remembering::default());
        let words = FavoredWords::new(["Qwen", "tmux"]);
        let boxed: Box<dyn Recognizer> = Box::new(Arc::clone(&recognizer));

        Transcription::complete(boxed)
            .favor(&words, &CancelToken::never())
            .expect("the words are taken");

        assert_eq!(*recognizer.0.lock().unwrap(), [words]);
    }

    #[test]
    fn a_boxed_or_shared_recognizer_still_opens_its_stream() {
        let mut boxed_recording = recorded(&[1, 2, 3, 4]);
        let mut shared_recording = recorded(&[1, 2, 3, 4]);
        let boxed: Box<dyn Recognizer> = Box::new(Chunked);
        let shared = Arc::new(Chunked);

        let from_boxed = Transcription::stream(Stream::Native, boxed)
            .transcribe(&mut boxed_recording, &Language::Automatic)
            .expect("the boxed stream opens");
        let from_shared = Transcription::stream(Stream::Native, shared)
            .transcribe(&mut shared_recording, &Language::Automatic)
            .expect("the shared stream opens");

        assert_eq!(from_boxed.as_str(), "hello hello");
        assert_eq!(from_shared.as_str(), "hello hello");
    }

    #[test]
    fn completion_is_available_before_pending_final_segments_and_preview_clear() {
        struct Ending(std::sync::atomic::AtomicBool);
        impl Recognizer for Ending {
            fn validate_language(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Ok(())
            }
            fn recognize_with(
                &self,
                _: &[f32],
                _: &Language,
                _: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                Ok(Hypothesis::new(
                    if self.0.swap(true, std::sync::atomic::Ordering::Relaxed) {
                        "alpha beta gamma"
                    } else {
                        "alpha beta"
                    },
                ))
            }
        }
        let (mut recording, mut capture) = crate::audio::Recording::open();
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Ending(std::sync::atomic::AtomicBool::new(false)),
        );
        let mut operation = transcription.start(&Language::Automatic).expect("starts");
        capture.push(&[0.5; 1600]);
        assert!(
            matches!(operation.next_update(&mut recording).expect("preview"), Some(TranscriptUpdate::Provisional { text, .. }) if text == "alpha beta")
        );
        assert!(!operation.words_settled());
        capture.push(&[0.5; 1600]);
        capture.finish();
        recording.fill().expect("capture ended");
        assert!(
            matches!(operation.next_update(&mut recording).expect("final"), Some(TranscriptUpdate::Finalized(segment)) if segment.as_str() == "alpha beta")
        );
        assert_eq!(
            operation.completed().expect("already complete").as_str(),
            "alpha beta gamma"
        );
        assert!(!operation.words_settled());
        assert!(
            matches!(operation.next_update(&mut recording).expect("tail"), Some(TranscriptUpdate::Finalized(segment)) if segment.as_str() == "gamma")
        );
        assert!(operation.words_settled());
        assert!(
            matches!(operation.next_update(&mut recording).expect("clear"), Some(TranscriptUpdate::Provisional { text, .. }) if text.is_empty())
        );
        assert!(
            operation
                .next_update(&mut recording)
                .expect("ended")
                .is_none()
        );
    }

    #[test]
    fn native_and_whole_updates_finalize_every_word() {
        fn check<T: Recognizer, M: Mode>(transcription: Transcription<T, M>, expected: &str) {
            let mut recording = recorded(&[1, 2, 3, 4]);
            let mut operation = transcription.start(&Language::Automatic).expect("starts");
            let mut segments = Vec::new();
            while let Some(update) = operation.next_update(&mut recording).expect("reads") {
                // A native stream previews its held word; nothing else is provisional.
                if let TranscriptUpdate::Finalized(segment) = update {
                    segments.push(segment.into_text());
                }
            }
            assert_eq!(segments.join(" "), expected);
            assert_eq!(operation.completed().expect("completed").as_str(), expected);
            assert_eq!(
                operation.finish(&mut recording).expect("finished").as_str(),
                expected
            );
        }
        check(
            Transcription::stream(Stream::Native, Chunked),
            "hello hello",
        );
        check(
            Transcription::complete(FakeRecognizer::answering("hello there")),
            "hello there",
        );
    }

    /// Answers "hello" at the start of every window, and records each
    /// window's length and whether it held a silent sample.
    #[derive(Default)]
    struct Windows(Mutex<Vec<(usize, bool)>>);

    impl Recognizer for Windows {
        fn validate_language(
            &self,
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            samples: &[f32],
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            let silent = samples.contains(&0.0);
            self.0.lock().unwrap().push((samples.len(), silent));
            Ok(Hypothesis::with_words(
                "hello",
                vec![TimedWord {
                    start: 0.0,
                    end: 0.05,
                }],
            ))
        }
    }

    #[test]
    fn a_whole_recording_reads_past_any_horizon() {
        let transcription = Transcription::complete(FakeRecognizer::answering("hello"));
        let mut recording = recorded(&[1, 2, 3, 4]);
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        let pulled = operation
            .next_within(&mut recording, false, Horizon::Before(0))
            .unwrap();

        assert!(matches!(
            pulled,
            Some(Pulled::Update(TranscriptUpdate::Finalized(_)))
        ));
    }

    /// Half a second of silence, then half a second of sound.
    fn silence_then_sound() -> RecordingReader {
        let mut samples = vec![0.0; 8_000];
        samples.extend([0.5; 8_000]);
        RecordingReader::from_samples(&samples)
    }

    #[test]
    fn an_agreement_stream_that_skips_audio_decodes_and_times_from_there() {
        let recognizer = Arc::new(Windows::default());
        let transcription =
            Transcription::agreement(Cadence::from_millis(100, 2_000), Arc::clone(&recognizer));
        let mut recording = silence_then_sound();
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(operation.skip_before(&mut recording, 8_000).unwrap());
        let segment = operation.next_finalized(&mut recording).unwrap().unwrap();
        let transcript = operation.finish(&mut recording).unwrap();

        assert_eq!(segment.span(), Some(8_000..8_800));
        assert_eq!(transcript.as_str(), "hello");
        // The sound alone, in whatever windows the decodes took.
        let windows = recognizer.0.lock().unwrap();
        assert_eq!(windows.first(), Some(&(8_000, false)));
        assert!(windows.iter().all(|(_, silent)| !silent));
    }

    #[test]
    fn a_native_stream_feeds_no_chunk_from_skipped_audio() {
        let mut recording = recorded(&[1, 2, 3, 4, 5, 6, 7, 8]);
        let transcription = Transcription::stream(Stream::Native, Chunked);
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(operation.skip_before(&mut recording, 4).unwrap());
        assert_eq!(operation.retained_from(), 4);
        let segment = operation.next_finalized(&mut recording).unwrap().unwrap();
        let transcript = operation.finish(&mut recording).unwrap();

        assert_eq!(segment.source_window().map(|window| window.start), Some(4));
        assert_eq!(transcript.as_str(), "hello hello");
    }

    #[test]
    fn a_whole_recording_that_skips_audio_is_decoded_from_there() {
        let mut recording = recorded(&[1, 2, 3, 4]);
        let recognizer = Arc::new(FakeRecognizer::answering("hello there"));
        let transcription = Transcription::complete(Arc::clone(&recognizer));
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(operation.skip_before(&mut recording, 3).unwrap());
        operation.finish(&mut recording).unwrap();

        assert_eq!(recognizer.inputs(), [1]);
    }

    #[test]
    fn a_full_context_decode_opens_on_the_silence_the_engine_needs() {
        let windows_of = |opening, decodes_any_length| {
            let recognizer = Arc::new(Windows::default());
            let stream = Stream::Agreement {
                cadence: Cadence::from_millis(100, 2_000),
                opening,
                decodes_any_length,
            };
            let transcription = Transcription::stream(stream, Arc::clone(&recognizer));
            if let Some(mut operation) = transcription
                .start_full_context(&Language::Automatic, &CancelToken::never())
                .unwrap()
            {
                let _ = operation.finish(&mut RecordingReader::from_samples(&[0.5; 8_000]));
            }
            std::mem::take(&mut *recognizer.0.lock().unwrap())
        };

        let lead_in = WindowOpening::OnLeadIn {
            first_word_tolerance: std::time::Duration::ZERO,
        };
        assert_eq!(windows_of(WindowOpening::Anywhere, true), [(8_000, false)]);
        assert_eq!(windows_of(lead_in, true), [(24_000, true)]);
        assert_eq!(windows_of(lead_in, false), []);
    }

    #[test]
    fn an_operation_that_has_stepped_skips_no_audio() {
        let transcription =
            Transcription::agreement(Cadence::from_millis(100, 2_000), Windows::default());
        let mut recording = silence_then_sound();
        let mut operation = transcription.start(&Language::Automatic).unwrap();
        operation.next_finalized(&mut recording).unwrap();

        assert!(!operation.skip_before(&mut recording, 8_000).unwrap());
    }

    #[test]
    fn skipping_past_the_recordings_end_stops_at_the_end() {
        let transcription =
            Transcription::agreement(Cadence::from_millis(100, 2_000), Windows::default());
        let mut recording = silence_then_sound();
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(operation.skip_before(&mut recording, 80_000).unwrap());

        assert_eq!(recording.held_from(), 16_000);
        assert!(matches!(
            operation.finish(&mut recording),
            Err(TranscriptionError::NoSpeech)
        ));
    }

    #[test]
    fn an_agreement_stream_capped_behind_capture_reports_decoded_to_below_held_to() {
        let transcription =
            Transcription::agreement(Cadence::from_millis(100, 500), Windows::default());
        let mut recording = RecordingReader::from_samples(&[0.5; 24_000]);
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(operation.next_update(&mut recording).unwrap().is_some());

        assert_eq!(recording.held_to(), 24_000);
        assert_eq!(operation.decoded_to(), 8_000);
    }

    #[test]
    fn a_native_stream_reports_decoded_to_as_fed_and_reaches_the_end_on_finish() {
        let mut recording = recorded(&[1, 2, 3, 4, 5]);
        let transcription = Transcription::stream(Stream::Native, Chunked);
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(operation.next_update(&mut recording).unwrap().is_some());
        assert_eq!(recording.held_to(), 5);
        assert_eq!(operation.decoded_to(), 2);

        assert!(operation.next_update(&mut recording).unwrap().is_some());
        assert_eq!(operation.decoded_to(), 4);

        assert!(operation.next_update(&mut recording).unwrap().is_some());
        assert_eq!(operation.decoded_to(), 5);
    }

    #[test]
    fn streaming_natively_without_a_stream_is_an_error() {
        let transcription =
            Transcription::stream(Stream::Native, FakeRecognizer::answering("hello"));

        let outcome = transcription.start(&Language::Automatic).map(|_| ());

        assert!(matches!(outcome, Err(TranscriptionError::NoNativeStream)));
    }

    #[test]
    fn complete_invokes_the_engine_once_with_the_whole_recording() {
        let mut recording = recorded(&[1, 2, 3]);
        let recognizer = Arc::new(FakeRecognizer::answering("hello there"));
        let transcription = Transcription::complete(Arc::clone(&recognizer));

        let transcript = transcription
            .transcribe(&mut recording, &Language::Automatic)
            .expect("the fake returns speech");

        assert_eq!(transcript.as_str(), "hello there");
        assert_eq!(recognizer.inputs(), [3]);
    }

    #[test]
    fn complete_preserves_timings_relative_to_the_decoded_window() {
        let mut recording = RecordingReader::from_samples(&[0.5; 32_000]);
        recording.fill().unwrap();
        recording.release_before(16_000);
        let transcription =
            Transcription::complete(FakeRecognizer::answering("hello  there").with_words(vec![
                TimedWord {
                    start: 0.1,
                    end: 0.2,
                },
                TimedWord {
                    start: 0.3,
                    end: 0.4,
                },
            ]));
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        let segment = operation.next_finalized(&mut recording).unwrap().unwrap();

        assert_eq!(segment.as_str(), "hello  there");
        assert_eq!(segment.span(), Some(17_600..22_400));
        assert_eq!(
            segment.word_spans(),
            Some(&[17_600..19_200, 20_800..22_400][..])
        );
        assert_eq!(segment.source_window(), Some(16_000..32_000));
        assert_eq!(operation.completed().unwrap().as_str(), "hello  there");
        assert!(operation.next_finalized(&mut recording).unwrap().is_none());
    }

    #[test]
    fn complete_without_aligned_timings_stays_untimed() {
        for words in [
            vec![],
            vec![TimedWord {
                start: 0.1,
                end: 0.2,
            }],
        ] {
            let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
            let transcription =
                Transcription::complete(FakeRecognizer::answering("hello there").with_words(words));
            let mut operation = transcription.start(&Language::Automatic).unwrap();

            let segment = operation.next_finalized(&mut recording).unwrap().unwrap();

            assert_eq!(segment.word_spans(), None);
            assert_eq!(segment.span(), None);
            assert_eq!(segment.source_window(), Some(0..16_000));
        }
    }

    #[test]
    fn complete_bounds_word_timings_to_the_actual_audio() {
        let timing = TimedWord {
            start: 0.5,
            end: 1.5,
        };
        let expected = 8_000..16_000;
        let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
        let transcription =
            Transcription::complete(FakeRecognizer::answering("hello").with_words(vec![timing]));
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        let segment = operation.next_finalized(&mut recording).unwrap().unwrap();

        assert_eq!(segment.word_spans(), Some(std::slice::from_ref(&expected)));
        assert_eq!(segment.span(), Some(expected));
        assert_eq!(segment.source_window(), Some(0..16_000));
    }

    #[test]
    fn complete_encloses_all_word_bounds_without_reordering_words() {
        let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
        let transcription =
            Transcription::complete(FakeRecognizer::answering("hello there").with_words(vec![
                TimedWord {
                    start: 0.3,
                    end: 0.8,
                },
                TimedWord {
                    start: 0.1,
                    end: 0.5,
                },
            ]));
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        let segment = operation.next_finalized(&mut recording).unwrap().unwrap();

        assert_eq!(segment.as_str(), "hello there");
        assert_eq!(segment.span(), Some(1_600..12_800));
        assert_eq!(
            segment.word_spans(),
            Some(&[4_800..12_800, 1_600..8_000][..])
        );
    }

    #[test]
    fn complete_rejects_malformed_word_timings() {
        let timing = TimedWord {
            start: f32::NAN,
            end: 0.2,
        };
        let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
        let transcription =
            Transcription::complete(FakeRecognizer::answering("hello").with_words(vec![timing]));
        let mut operation = transcription.start(&Language::Automatic).unwrap();

        assert!(matches!(
            operation.next_finalized(&mut recording),
            Err(TranscriptionError::InvalidSegment)
        ));
        assert!(operation.completed().is_none());
    }

    #[test]
    fn complete_places_a_word_timed_past_the_audio_on_its_last_sample() {
        for (start, end) in [(1.1, 1.2), (1.0, 1.2)] {
            let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
            let transcription = Transcription::complete(
                FakeRecognizer::answering("hello").with_words(vec![TimedWord { start, end }]),
            );
            let mut operation = transcription.start(&Language::Automatic).unwrap();

            let segment = operation.next_finalized(&mut recording).unwrap().unwrap();

            assert_eq!(segment.span(), Some(15_999..16_000));
            assert_eq!(
                segment.word_spans(),
                Some(std::slice::from_ref(&(15_999..16_000)))
            );
        }
    }

    #[test]
    fn complete_text_layers_drop_timings_only_when_text_changes() {
        for text in ["hello there", "um hello"] {
            let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
            let transcription =
                Transcription::complete(FakeRecognizer::answering(text).with_words(vec![
                    TimedWord {
                        start: 0.1,
                        end: 0.2,
                    },
                    TimedWord {
                        start: 0.3,
                        end: 0.4,
                    },
                ]))
                .with(layer::RemoveHesitations);
            let mut operation = transcription.start(&Language::ENGLISH).unwrap();

            let segment = operation.next_finalized(&mut recording).unwrap().unwrap();

            assert_eq!(segment.word_spans().is_some(), text == "hello there");
            assert_eq!(segment.as_str(), operation.completed().unwrap().as_str());
            assert_eq!(segment.source_window(), Some(0..16_000));
        }
    }

    #[test]
    fn an_english_layer_leaves_text_heard_in_another_language() {
        let transcription = Transcription::complete(FakeRecognizer::answering("um hello"))
            .with(layer::RemoveHesitations);
        for (language, typed) in [
            (Language::ENGLISH, "hello"),
            (Language::Automatic, "um hello"),
            ("de".parse().unwrap(), "um hello"),
        ] {
            let mut recording = RecordingReader::from_samples(&[0.5; 16_000]);
            let transcript = transcription.transcribe(&mut recording, &language).unwrap();
            assert_eq!(transcript.as_str(), typed, "{language:?}");
        }
    }

    #[test]
    fn an_empty_hypothesis_becomes_terminal_no_speech() {
        let mut recording = recorded(&[1, 2, 3]);
        let transcription = Transcription::complete(FakeRecognizer::answering("   "));

        let outcome = transcription.transcribe(&mut recording, &Language::Automatic);

        assert!(matches!(outcome, Err(TranscriptionError::NoSpeech)));
    }

    #[test]
    fn a_hypothesis_strips_control_and_line_break_characters_keeping_timings() {
        let words = vec![
            TimedWord {
                start: 0.0,
                end: 0.4,
            },
            TimedWord {
                start: 0.4,
                end: 0.8,
            },
            TimedWord {
                start: 0.8,
                end: 1.2,
            },
        ];
        let cleaned = Hypothesis::with_words("hello\nworld\u{2028}ok\u{1b}", words.clone());
        assert_eq!(cleaned.as_str(), "hello world ok");
        assert_eq!(cleaned.words(), words.as_slice());
        assert_eq!(Hypothesis::new("\u{1b}\r\n\t\u{2029}").as_str(), "");
    }

    #[test]
    fn cancellation_prevents_complete_inference() {
        let mut recording = recorded(&[1, 2, 3]);
        let recognizer = Arc::new(FakeRecognizer::answering("unreachable"));
        let transcription = Transcription::complete(Arc::clone(&recognizer));
        let cancel = CancelToken::new();
        cancel.cancel();

        let outcome = transcription.transcribe_with(&mut recording, &Language::Automatic, &cancel);

        assert!(matches!(outcome, Err(TranscriptionError::Cancelled)));
        assert!(recognizer.inputs().is_empty());
    }

    #[test]
    fn language_rejection_prevents_complete_inference() {
        let mut recording = recorded(&[1, 2, 3]);
        let mut fake = FakeRecognizer::answering("unreachable");
        fake.reject_language = true;
        let recognizer = Arc::new(fake);
        let transcription = Transcription::complete(Arc::clone(&recognizer));

        let outcome = transcription.transcribe(&mut recording, &Language::Automatic);

        assert!(matches!(
            outcome,
            Err(TranscriptionError::UnsupportedLanguage { .. })
        ));
        assert!(recognizer.inputs().is_empty());
    }

    #[test]
    fn sensitive_transcription_types_redact_their_text() {
        let secret = "words that must not reach diagnostics";
        let hypothesis = Hypothesis::new(secret);
        let transcript = Transcript::new(secret).expect("the text is not empty");
        let segment =
            TranscriptSegment::spanned(&[secret.to_owned()], None).expect("the text is not empty");

        assert!(!format!("{hypothesis:?}").contains(secret));
        assert!(!format!("{transcript:?}").contains(secret));
        assert!(!format!("{segment:?}").contains(secret));
    }
}

impl TranscriptSegment {
    pub fn word_sources(&self) -> Option<impl ExactSizeIterator<Item = &std::ops::Range<u64>>> {
        match &self.timing {
            Timing::Words { spans, .. } => Some(spans.iter()),
            _ => None,
        }
    }

    pub fn split_by_source(
        &self,
        mut separates: impl FnMut(&std::ops::Range<u64>, &std::ops::Range<u64>) -> bool,
    ) -> impl Iterator<Item = Self> {
        let mut words = self.text.split_whitespace().enumerate();
        let mut timings = self.word_sources().into_iter().flatten().peekable();
        let mut inferred = self.inferred_sources().peekable();
        let offset = move |word: &str| word.as_ptr() as usize - self.text.as_ptr() as usize;
        #[cfg(feature = "latency-bench")]
        let mut keep = vec![false; self.word_ordinals().len()];
        std::iter::from_fn(move || {
            let (first, word) = words.next()?;
            let mut last = word;
            let mut end = first + 1;
            // Without timestamps, even adjacent words can straddle the cut.
            if let Some(mut left) = timings.next() {
                while let Some(right) = timings.next_if(|right| !separates(left, right)) {
                    last = words.next()?.1;
                    end += 1;
                    left = right;
                }
            }
            let (timing, span) = if let Timing::Words { spans, .. } = &self.timing {
                let spans = Box::<[_]>::from(&spans[first..end]);
                let inferred: Box<[_]> = std::iter::from_fn(|| inferred.next_if(|(i, _)| *i < end))
                    .map(|(i, _)| i - first)
                    .collect();
                let span = envelope(spans.iter().cloned());
                (Timing::Words { spans, inferred }, span)
            } else {
                (self.timing.clone(), self.span.clone())
            };
            #[cfg(feature = "latency-bench")]
            let origin = if let Some(selected) = keep.get_mut(first..end) {
                selected.fill(true);
                let origin = self.origin.keeping(&keep);
                keep[first..end].fill(false);
                origin
            } else {
                self.origin.clone()
            };
            #[cfg(not(feature = "latency-bench"))]
            let origin = self.origin.clone();
            Some(Self {
                text: self.text[offset(word)..offset(last) + last.len()].into(),
                span,
                source_window: self.source_window.clone(),
                timing,
                boundary_before: if first == 0 {
                    self.boundary_before.clone()
                } else {
                    HeardBoundary::Unknown
                },
                dropped_words: match self.dropped_words {
                    DroppedWords::Before if first != 0 => DroppedWords::Nowhere,
                    dropped => dropped,
                },
                origin,
            })
        })
    }
}

#[cfg(test)]
mod source_split_tests {
    use super::*;

    #[cfg(feature = "latency-bench")]
    #[test]
    fn a_rewritten_phrase_keeps_all_contributing_ordinals_on_both_sides_of_a_cut() {
        let mut segment = TranscriptSegment::new("first second third", None).unwrap();
        Ordinals::default().number(&mut segment);
        segment.rewrite("first last");
        let mut parts = segment.split_by_source(|_, _| true);
        for word in ["first", "last"] {
            let part = parts.next().unwrap();
            assert_eq!(part.as_str(), word);
            assert_eq!(part.word_ordinals(), [0, 1, 2]);
            assert!(!part.sources_of(word).pairs_per_word());
        }
    }

    #[test]
    fn a_cut_preserves_measured_and_inferred_sources_and_the_opening_boundary() {
        let mut segment = TranscriptSegment::new("first second third", Some(1..30))
            .unwrap()
            .with_word_spans(vec![1..5, 6..8, 25..30])
            .unwrap()
            .with_inferred_sources([(1, 20..23)])
            .with_source_window(0..40)
            .unwrap()
            .with_boundary_before(HeardBoundary::Ended)
            .with_dropped_words(DroppedWords::Before);
        Ordinals::default().number(&mut segment);
        let mut parts = segment.split_by_source(|left, right| left.end <= 10 && right.start >= 10);
        let first = parts.next().unwrap();
        let next = parts.next().unwrap();
        assert!(parts.next().is_none());
        assert_eq!(first.as_str(), "first");
        assert_eq!(first.word_spans(), Some(std::slice::from_ref(&(1..5))));
        assert_eq!(first.boundary_before(), &HeardBoundary::Ended);
        assert_eq!(first.dropped_words(), DroppedWords::Before);
        assert_eq!(next.as_str(), "second third");
        assert_eq!(next.span(), Some(20..30));
        assert_eq!(next.source_window(), Some(0..40));
        assert_eq!(next.boundary_before(), &HeardBoundary::Unknown);
        assert_eq!(next.dropped_words(), DroppedWords::Nowhere);
        assert!(next.word_spans().is_none());
        let mut timings = next.word_timings().unwrap();
        assert!(matches!(timings.next(), Some(WordTiming::Inferred(span)) if *span == (20..23)));
        assert!(matches!(timings.next(), Some(WordTiming::Measured(span)) if *span == (25..30)));
        #[cfg(feature = "latency-bench")]
        {
            assert_eq!(first.word_ordinals(), [0]);
            assert_eq!(next.word_ordinals(), [1, 2]);
        }
    }
}
