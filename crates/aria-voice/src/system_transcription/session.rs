//! The system transcription: a thread carrying system audio through streaming
//! transcription into the transcript file. Hearing decodes it and judges its
//! speech and voices; the voice track settles who spoke afterwards.

use std::collections::VecDeque;
use std::ops::Range;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use aria_kit::audio::{canonical_duration, canonical_samples};
use aria_kit::cancel::CancelToken;
use aria_kit::speaker::{Admission, Label, Released, TurnFeed};
use aria_kit::voice_activity::{SpeechDetector, VoiceActivityDetector};
use aria_stt::EngineConfig;

use crate::config::{SpeakerConfig, SystemTranscriptionConfig, SystemTranscriptionEngine};
use crate::hearing::{Board, Decoding, Event, Hearing, HearingError, LeadingSilence};
use crate::stt::{Language, Recognizer, Stream, Streaming, Transcription, TranscriptionError};
use aria_kit::audio::RecordingReader;
use aria_kit::transcription::SentenceBoundary;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;

use super::event::{
    SideLevel, SpeakerModel, StopReason, SystemTranscriptionEventEmitter, SystemTranscriptionStage,
};
use super::{SystemAudioCapture, SystemTranscriptionError, TranscriptFile};
use crate::level::{Meter, Scale};

use crate::dictation::Utterance;
use crate::speaker::{self, Diarizer, Merged, VoiceTrack, VoiceprintTracker};
use aria_speaker::wespeaker::WeSpeaker;

use super::interleave::Interleave;
use super::lines::{HeardLine, Transcribed};
use super::live::{Live, NAMING_HOLD, Naming, Shown};
use super::repeats::{ECHO_REACH, LEAST, REPEAT_REACH, Said, is_live_repeat};
use super::side::Side;
use super::tap::{Gap, GapKind, Gaps, RecordedLength};
use super::track::{Answer, VoiceThread, Walk};
use super::transcript::Revised;
use super::your_ear::{YourEar, YourListening, YourSaid, YourSideFeed};
use super::your_side::MAX_WAITING;

/// How long a session may hear no speech before it ends itself. Silence
/// before the first word counts. The session measures it on the speech map
/// hearing already keeps, so unlike dictation's auto-stop, capture runs no
/// detector of its own.
pub const AUTO_STOP: Duration = Duration::from_secs(15 * 60);
/// How often a session looks whether audio still arrives.
const LOOK_EVERY: Duration = Duration::from_secs(1);
/// The same while both sides are heard, because their words wait for each
/// other.
const LOOK_AT_BOTH_EVERY: Duration = Duration::from_millis(200);

/// Loads the engine and transcribes until capture ends. Returns how the session
/// ended and the lines it wrote. The transcript file is final by then. The
/// caller announces the end with `Stopped` or `Failed`.
/// `cancel` gives up on a model still loading, and fails. A stop doesn't, so
/// the words said meanwhile are still written.
/// `vocabulary` corrects each segment before it is written. `speaker_model` is
/// what Start reported, and speakers are labeled only when it is `Installed`.
/// `yours` is your side, for a session that may hear the microphone.
#[allow(
    clippy::too_many_arguments,
    reason = "the daemon hands over each part a session owns"
)]
pub fn run_session(
    config: &SystemTranscriptionConfig,
    speaker_config: &SpeakerConfig,
    speaker_model: SpeakerModel,
    vocabulary: &VocabularyMatcher,
    events: &SystemTranscriptionEventEmitter,
    capture: SystemAudioCapture,
    recording: RecordingReader,
    yours: Option<YourSideFeed>,
    sink: TranscriptFile,
    cancel: &CancelToken,
    language: &SessionLanguage,
) -> Result<Transcribed, SystemTranscriptionError> {
    events.emit(SystemTranscriptionStage::Started {
        transcript: Arc::from(sink.path()),
        speaker_model,
    });
    let session = Session {
        vocabulary,
        events,
        speaker_model,
        language,
        gaps: capture.gaps(),
        length: capture.length(),
        naming_hold: NAMING_HOLD,
    };
    session.run(
        &config.engine,
        cancel,
        speaker_config,
        capture,
        Audio {
            track: recording.fork(),
            recording,
            yours,
        },
        sink,
    )
}

#[derive(Clone, Debug)]
pub struct SessionLanguage {
    wanted: Language,
    is_unsupported: Arc<AtomicBool>,
}

impl SessionLanguage {
    pub fn new(wanted: Language) -> Self {
        Self {
            wanted,
            is_unsupported: Arc::default(),
        }
    }

    fn check_live(
        &self,
        validate: impl Fn(&Language) -> Result<(), TranscriptionError>,
    ) -> Result<(), TranscriptionError> {
        let refused = match validate(&self.wanted) {
            Err(error @ TranscriptionError::UnsupportedLanguage { .. }) => error,
            result => return result,
        };
        if self.wanted == Language::Automatic || self.wanted.is_english() {
            return Err(refused);
        }
        // A single-language model can accept Automatic and write only Persian.
        match validate(&Language::ENGLISH) {
            Ok(()) => {
                tracing::warn!(
                    "the speech model doesn't support the language; detecting it instead"
                );
                self.is_unsupported.store(true, Ordering::Relaxed);
                Ok(())
            }
            Err(TranscriptionError::UnsupportedLanguage { .. }) => Err(refused),
            Err(error) => Err(error),
        }
    }

    fn live(&self) -> &Language {
        if self.unsupported().is_some() {
            &Language::Automatic
        } else {
            &self.wanted
        }
    }

    pub fn unsupported(&self) -> Option<&Language> {
        self.is_unsupported
            .load(Ordering::Relaxed)
            .then_some(&self.wanted)
    }
}

struct Audio {
    recording: RecordingReader,
    /// A fork for the voice track, made before the model loads, because loading
    /// is seconds of audio the track would otherwise never hear.
    track: RecordingReader,
    yours: Option<YourSideFeed>,
}

struct Session<'a> {
    vocabulary: &'a VocabularyMatcher,
    events: &'a SystemTranscriptionEventEmitter,
    speaker_model: SpeakerModel,
    language: &'a SessionLanguage,
    gaps: Gaps,
    length: RecordedLength,
    /// How long nothing may arrive before the waiting text is filed.
    naming_hold: Duration,
}

/// The models that system transcription tells speech and voices apart with: VAD, the diarizer
/// that labels voices live, and the voice track that settles them. The
/// diarizer and the track each load the speaker model, so neither waits on
/// the other's inference.
struct Listening<V> {
    vad: Option<V>,
    diarizer: Option<Diarizer<WeSpeaker>>,
    track: Option<VoiceTrack>,
}

impl Listening<aria_kit::voice_activity::SileroVad> {
    /// A model Start reported missing stays unloaded, even if it arrived
    /// since, so the transcript matches what the session announced.
    fn load(config: &SpeakerConfig, speaker_model: SpeakerModel) -> Self {
        let vad = speaker::speech_gate();
        if speaker_model == SpeakerModel::Missing {
            return Self {
                vad,
                diarizer: None,
                track: None,
            };
        }
        let enrolled = speaker::enrolled(config);
        // The diarizer labels the speech detector's turns. Without one, it
        // would load and never run.
        let diarizer = vad
            .as_ref()
            .and_then(|_| speaker::embedder(config))
            .map(|embedder| Diarizer::new(embedder, enrolled.clone()));
        let track = speaker::embedder(config).and_then(|embedder| {
            speaker::voice_track(
                &config.segmentation_model,
                embedder,
                enrolled,
                speaker::Grouping::default(),
            )
        });
        Self {
            vad,
            diarizer,
            track,
        }
    }
}

/// `SystemTranscriptionEngine` admits only an engine that streams.
fn load(
    transcription: &SystemTranscriptionEngine,
    language: &SessionLanguage,
    cancel: &CancelToken,
) -> Result<(Stream, Box<dyn Recognizer>), TranscriptionError> {
    let engine = EngineConfig::try_from(transcription.config().clone())?;
    let stream = engine.stream().ok_or(TranscriptionError::NoNativeStream)?;
    let engine = engine.load(cancel)?;
    language.check_live(|asked| engine.validate_language(asked, cancel))?;
    Ok((stream, engine))
}

impl Session<'_> {
    fn run(
        &self,
        transcription: &SystemTranscriptionEngine,
        cancel: &CancelToken,
        speaker: &SpeakerConfig,
        capture: SystemAudioCapture,
        audio: Audio,
        mut sink: TranscriptFile,
    ) -> Result<Transcribed, SystemTranscriptionError> {
        let meter = self.meter(&audio.recording, cancel);
        let result = match load(transcription, self.language, cancel) {
            Ok((stream, engine)) => self.transcribe_all(
                audio,
                &Transcription::stream(stream, engine),
                Listening::load(speaker, self.speaker_model),
                || load_yours(speaker, self.speaker_model),
                &mut sink,
                || capture.stopper().stop(),
            ),
            Err(error) => Err(error.into()),
        };
        capture.stopper().stop();
        let finished = capture.finish();
        // After capture ends, which is what ends the meter's wait.
        drop(meter);
        result.and_then(|transcribed| finished.map(|()| transcribed))
    }

    /// Levels come from a fork of their own, so they flow while the model loads
    /// and never wait on transcription.
    fn meter(&self, recording: &RecordingReader, cancel: &CancelToken) -> Meter {
        let cancel = cancel.clone();
        let events = self.events.clone();
        Meter::watching(
            recording,
            Scale::SystemAudio,
            "aria-system-audio-level",
            move || cancel.is_cancelled(),
            move |reading| {
                events.emit(SideLevel {
                    side: Side::Theirs,
                    level: reading.level,
                });
            },
        )
    }

    fn transcribe_all<T, V>(
        &self,
        audio: Audio,
        transcription: &Transcription<T, Streaming>,
        mut listening: Listening<V>,
        load_yours: impl FnOnce() -> YourListening<V> + Send,
        sink: &mut TranscriptFile,
        // Ends capture, and returns whether this call ended it. Hearing's
        // threads end only with capture, so a session that stops itself must
        // end it before joining them.
        end_capture: impl Fn() -> bool,
    ) -> Result<Transcribed, SystemTranscriptionError>
    where
        T: Recognizer,
        V: VoiceActivityDetector + Send,
    {
        let Audio {
            mut recording,
            track: track_audio,
            yours,
        } = audio;
        // The decoder still owes the words it holds once capture ends, so
        // hearing stops early only when abandoned.
        let board = Board::new();
        let cancel = board.token(|| false);
        let from = recording.held_from();
        let language = self.language.live();
        let operation = match transcription.start_with(language, &cancel) {
            Ok(operation) => operation,
            Err(error) => {
                end_capture();
                return Err(error.into());
            }
        };
        let speech = listening
            .vad
            .as_mut()
            .map(|vad| SpeechDetector::new(vad, from));
        let tracker = listening
            .diarizer
            .as_mut()
            .map(|diarizer| VoiceprintTracker::numbering(diarizer, from));
        let feed = speech.map(|speech| TurnFeed::start(&mut recording, speech, tracker));
        let mut both = Both {
            hides_any_echo: yours.as_ref().is_some_and(|yours| yours.is_read_again),
            ..Both::default()
        };
        let (heard_all, settled, tracked) = thread::scope(|scope| {
            // The scope joins the voice track, which reads until capture
            // ends. Ending it here also frees that join when a panic unwinds.
            let _ends_capture = EndsCapture(&end_capture);
            let mut track = listening.track.and_then(|track| {
                VoiceThread::spawn(scope, track, track_audio)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "the voice track could not start; speakers stay as heard");
                    })
                    .ok()
            });
            let naming = match track {
                Some(_) => Naming::ByTrack,
                None => Naming::AsHeard,
            };
            let mut live = Live::new(sink, naming);
            let mut ear = yours.and_then(|audio| {
                YourEar::spawn(scope, audio, transcription, language, load_yours)
                    .inspect_err(|error| {
                        tracing::warn!(%error, "your side could not be heard; the other side goes on");
                    })
                    .ok()
            });
            both.hears_yours = ear.is_some();
            let decoding = Decoding {
                operation,
                recording: &mut recording,
                previews: false,
                leading: LeadingSilence::Skip,
            };
            let hearing = Hearing::start(scope, decoding, feed, Admission::Spoken, &board, &cancel);
            let heard_all = match hearing {
                Ok(hearing) => self.hear(
                    hearing,
                    &mut live,
                    track.as_mut(),
                    &mut both,
                    ear.as_mut(),
                    &end_capture,
                ),
                Err(error) => {
                    end_capture();
                    Err(system_transcription_error(error))
                }
            };
            // However hearing ends, segments the track has not named wait
            // outside the file. No failure may skip filing them.
            let named = track.as_mut().map_or(Ok(()), |track| {
                // Hearing ends on the last segment; the track may still be
                // short of it. The track's drain limit bounds this wait.
                // After a panic, what waits sets as heard.
                let Some(answers) = track.finish() else {
                    return Ok(());
                };
                self.take_answers(&mut live, answers)?;
                let (from, spans) = live.unanswered();
                self.take_answers(&mut live, [track.answer_rest(from, &spans)])
            });
            let marked = self.mark_last_gaps(&mut live);
            let filed = live.finish().map(|(revised, lines)| {
                self.emit_revised(revised);
                lines
            });
            (heard_all, named.and(marked).and(filed), track.is_some())
        });
        // Without the voice track, the live labels were given in the order
        // voices spoke. Grouping the whole session at once mends them.
        let settled = settled.and_then(|lines| match &listening.diarizer {
            Some(diarizer) if !tracked => {
                sink.relabel(lines, |embeddings| diarizer.relabel(embeddings))
            }
            _ => Ok(lines),
        });
        let reason = heard_all?;
        let lines = settled
            .and_then(|lines| sink.sorted(lines))
            .map_err(SystemTranscriptionError::Transcript)?;
        Ok(Transcribed {
            reason,
            lines: lines.iter().map(HeardLine::from).collect(),
            has_dropped_words: both.has_dropped_words,
        })
    }

    /// Writes what `hearing` releases until it ends. Capture ends on any
    /// failure, before the hearing drops: dropping it joins threads that
    /// wait on capture.
    fn hear(
        &self,
        mut hearing: Hearing<'_>,
        live: &mut Live<'_>,
        mut track: Option<&mut VoiceThread<'_>>,
        both: &mut Both,
        mut ear: Option<&mut YourEar<'_>>,
        end_capture: &impl Fn() -> bool,
    ) -> Result<StopReason, SystemTranscriptionError> {
        let mut heard = self.follow(
            &mut hearing,
            live,
            track.as_deref_mut(),
            both,
            ear.as_deref_mut(),
            end_capture,
        );
        if let Ok(reason) = heard {
            heard = match hearing.finish() {
                Ok(ended) => {
                    both.has_dropped_words |= ended.has_dropped_words;
                    for event in ended.events {
                        if let Event::Released(released) = event {
                            both.push(Side::Theirs, released.into());
                        }
                    }
                    Ok(reason)
                }
                Err(error) => system_transcription_ended(error).map(|()| reason),
            };
        }
        // Your side ends only once capture has.
        if heard.is_err() {
            end_capture();
        }
        // Whatever became of their side, yours still has its last words.
        let rest = self.write_rest(live, track.as_deref(), both, ear);
        heard.and_then(|reason| rest.map(|()| reason))
    }

    /// Writes what the hearing releases until the decoder is done. Ends
    /// capture once the session has heard no speech for [`AUTO_STOP`].
    fn follow(
        &self,
        hearing: &mut Hearing<'_>,
        live: &mut Live<'_>,
        mut track: Option<&mut VoiceThread<'_>>,
        both: &mut Both,
        mut ear: Option<&mut YourEar<'_>>,
        end_capture: &impl Fn() -> bool,
    ) -> Result<StopReason, SystemTranscriptionError> {
        let mut ended_itself = None;
        let mut recorded = self.length.get();
        let mut arrived = Instant::now();
        loop {
            let next = if live.is_filed() && ear.is_none() {
                hearing.next()
            } else {
                let look_every = match both.order.has_yours() {
                    true => LOOK_AT_BOTH_EVERY,
                    false => LOOK_EVERY,
                };
                hearing.next_until(Some(Instant::now() + look_every))
            };
            match next {
                Ok(Some(Event::Released(released))) => {
                    both.push(Side::Theirs, released.into());
                    arrived = Instant::now();
                }
                Ok(Some(Event::Timeline(_) | Event::Preview(_))) => arrived = Instant::now(),
                Ok(Some(Event::Idle)) => {}
                Ok(None) => return Ok(ended_itself.unwrap_or(StopReason::Asked)),
                Err(error) => return Err(system_transcription_error(error)),
            }
            both.order.reach(Side::Theirs, hearing.settled_to());
            if let Some(ear) = ear.as_deref_mut() {
                while let Some(said) = ear.said() {
                    both.take(said);
                }
                self.erase(live, both, ear)
                    .map_err(SystemTranscriptionError::Transcript)?;
            }
            while let Some((side, released)) = both.order.next(Instant::now()) {
                self.write(side, released, live, track.as_deref(), both)?;
            }
            // Silence scored after a stop ended capture can pass `AUTO_STOP`.
            // `end_capture` then returns false, so that stop keeps its reason.
            if ended_itself.is_none()
                && hearing
                    .longest_quiet(both.spoken_to)
                    .is_some_and(|quiet| quiet >= AUTO_STOP)
                && end_capture()
            {
                tracing::info!(
                    after = ?AUTO_STOP,
                    "the system transcription heard no speech; ended it"
                );
                // The decoder still holds audio from before capture ended.
                ended_itself = Some(StopReason::AutoStop);
            }
            if let Some(track) = track.as_deref_mut() {
                let (answers, walk) = track.answers();
                if !answers.is_empty() {
                    arrived = Instant::now();
                }
                self.take_answers(live, answers)
                    .map_err(SystemTranscriptionError::Transcript)?;
                // Only a walk that stops early leaves text waiting. One done
                // with the audio leaves the rest to the finish.
                if walk == Walk::Stopped {
                    let revised = live
                        .stop_waiting()
                        .map_err(SystemTranscriptionError::Transcript)?;
                    self.emit_revised(revised);
                }
            }
            let length = self.length.get();
            if length != recorded {
                recorded = length;
                arrived = Instant::now();
            } else if arrived.elapsed() >= self.naming_hold {
                let revised = live
                    .file_waiting()
                    .map_err(SystemTranscriptionError::Transcript)?;
                self.emit_revised(revised);
            }
        }
    }

    /// Blocks until your side has ended, so capture must have ended first.
    fn write_rest(
        &self,
        live: &mut Live<'_>,
        track: Option<&VoiceThread<'_>>,
        both: &mut Both,
        ear: Option<&mut YourEar<'_>>,
    ) -> Result<(), SystemTranscriptionError> {
        if let Some(ear) = ear {
            while let Some(said) = ear.last_said() {
                both.take(said);
            }
            ear.finish();
            self.erase(live, both, ear)
                .map_err(SystemTranscriptionError::Transcript)?;
        }
        while let Some((side, released)) = both.order.rest() {
            self.write(side, released, live, track, both)?;
        }
        Ok(())
    }

    fn erase(
        &self,
        live: &mut Live<'_>,
        both: &mut Both,
        ear: &mut YourEar<'_>,
    ) -> std::io::Result<()> {
        for range in ear.erased() {
            let revised = live.erase_yours(&range)?;
            self.emit_revised(revised);
            both.erased.push(range);
        }
        Ok(())
    }

    /// Corrects a released segment and shows it to followers.
    fn write(
        &self,
        side: Side,
        segment: LiveSegment,
        live: &mut Live<'_>,
        track: Option<&VoiceThread<'_>>,
        both: &mut Both,
    ) -> Result<(), SystemTranscriptionError> {
        let is_left_out = match side {
            Side::Theirs => false,
            Side::Yours => both.is_erased(&segment.window) || both.is_repeat(&segment),
        };
        if is_left_out {
            return Ok(());
        }
        if side == Side::Theirs {
            both.remember(&segment);
        }
        let words = segment.words;
        let (correction, closing) = self.vocabulary.correct_segment(&words.text);
        let mut text = correction.unwrap_or(words.text);
        let from = words.span.start;
        let span = words.is_timed.then_some(words.span);
        let mut gaps: Vec<_> = std::iter::from_fn(|| self.gaps.next_through(from)).collect();
        if side == Side::Yours {
            gaps.extend(both.gaps_through(from));
        }
        let marks: String = gaps.into_iter().map(|gap| mark(gap) + " ").collect();
        text.insert_str(0, &marks);
        if let Some(track) = track {
            // The track hears only their side. Yours still takes a place,
            // without a span, so the answers stay in step with the segments.
            track.push_span(span.clone().filter(|_| side == Side::Theirs));
        }
        let speaker = segment
            .speaker
            .as_ref()
            .filter(|label| side == Side::Theirs || label.enrolled().is_some());
        let at = segment.window.start;
        let shown = live
            .push(
                side,
                Utterance::new(&text, speaker, at, span),
                segment.window.end,
                segment.sentence_ended_before,
                closing,
                segment.embedding.as_deref(),
            )
            .map_err(SystemTranscriptionError::Transcript)?;
        self.emit_shown(&text, at, shown);
        Ok(())
    }

    /// No later words can carry these gaps. A session with no words keeps an
    /// empty transcript.
    fn mark_last_gaps(&self, live: &mut Live<'_>) -> std::io::Result<()> {
        while let Some(gap) = self.gaps.next_through(u64::MAX) {
            if live.is_empty() {
                continue;
            }
            let span = silence(gap);
            let (text, ended) = (mark(gap), span.end);
            let mark = Utterance::new(&text, None, gap.at, Some(span));
            let closing = SentenceBoundary::after(&text);
            let shown = live.push(Side::Theirs, mark, ended, Some(true), closing, None)?;
            self.emit_shown(&text, gap.at, shown);
        }
        Ok(())
    }

    fn emit_shown(&self, text: &str, at: u64, shown: Shown) {
        self.events
            .emit(SystemTranscriptionStage::SegmentTranscribed {
                text: Arc::from(text),
                speaker: shown.speaker,
                at_seconds: canonical_duration(at).as_secs(),
                paragraph_join: Some(shown.join),
                line: Some(shown.line),
            });
    }

    fn take_answers(
        &self,
        live: &mut Live<'_>,
        answers: impl IntoIterator<Item = Answer>,
    ) -> std::io::Result<()> {
        for answer in answers {
            let mut merges = Vec::new();
            let revised = live.name(answer, |merged| merges.push(merged));
            for Merged { from, into } in &merges {
                self.events.emit(SystemTranscriptionStage::SpeakerMerged {
                    from: Arc::from(from.to_string()),
                    into: Arc::from(into.to_string()),
                });
            }
            self.emit_revised(revised?);
        }
        Ok(())
    }

    fn emit_revised(&self, revised: Option<Revised>) {
        if let Some(Revised { from, lines }) = revised {
            self.events
                .emit(SystemTranscriptionStage::LinesRevised { from, lines });
        }
    }
}

pub(super) struct LiveSegment {
    words: Uttered,
    window: Range<u64>,
    sentence_ended_before: Option<bool>,
    speaker: Option<Label>,
    embedding: Option<Vec<f32>>,
}

impl From<Released> for LiveSegment {
    fn from(released: Released) -> Self {
        let heard = released.heard;
        Self {
            sentence_ended_before: heard.segment.sentence_ended_before(),
            words: Uttered {
                text: heard.segment.into_text(),
                is_timed: heard.span.is_some(),
                span: heard.span.unwrap_or_else(|| heard.window.clone()),
            },
            window: heard.window,
            speaker: released.speaker,
            embedding: released.embedding,
        }
    }
}

#[derive(Default)]
struct Both {
    order: Interleave<LiveSegment>,
    /// Where your last words ended. `None` until your side is heard.
    spoken_to: Option<u64>,
    gaps: Option<Gaps>,
    erased: Vec<Range<u64>>,
    /// What they said that yours, still to come, may repeat from the
    /// loudspeakers. Yours can come much later, once the microphone is allowed.
    last_theirs: VecDeque<Uttered>,
    hears_yours: bool,
    has_echo: bool,
    /// Hides even a single word, which may be an echo or an answer.
    hides_any_echo: bool,
    has_dropped_words: bool,
}

impl Both {
    fn push(&mut self, side: Side, segment: LiveSegment) {
        let window = &segment.window;
        let (from, end) = (window.start, window.end);
        // Whether yours repeats theirs is clear only once theirs is heard too.
        let clear_at = match side {
            Side::Theirs => from,
            Side::Yours => end + ECHO_REACH,
        };
        self.order
            .push(side, from, clear_at, Instant::now(), segment);
    }

    fn take(&mut self, said: YourSaid) {
        match said {
            YourSaid::Began { at, gaps } => {
                self.order.open_yours(at);
                self.gaps = Some(gaps);
                self.forget_theirs();
            }
            YourSaid::Segment(segment) => self.push(Side::Yours, segment),
            YourSaid::Reached { to, spoken_to } => {
                self.order.reach(Side::Yours, to);
                self.spoken_to = Some(spoken_to);
                self.forget_theirs();
            }
            YourSaid::DroppedWords => self.has_dropped_words = true,
            YourSaid::Ended => {
                self.order.end_yours();
                self.hears_yours = self.order.has_yours();
                self.forget_theirs();
            }
        }
    }

    fn remember(&mut self, theirs: &LiveSegment) {
        if self.hears_yours {
            self.last_theirs.push_back(theirs.words.clone());
            self.forget_theirs();
        }
    }

    /// Keeps only what your side can still repeat.
    fn forget_theirs(&mut self) {
        let from = if self.hears_yours {
            self.order.yours_from().unwrap_or_else(|| {
                let newest = self.last_theirs.back().map_or(0, |said| said.span.end);
                newest.saturating_sub(canonical_samples(MAX_WAITING))
            })
        } else {
            u64::MAX
        };
        self.last_theirs
            .retain(|said| said.span.end + REPEAT_REACH >= from);
    }

    fn is_repeat(&mut self, yours: &LiveSegment) -> bool {
        let next = self.order.waiting_theirs().map(|segment| &segment.words);
        let theirs: Vec<_> = self
            .last_theirs
            .iter()
            .chain(next)
            .map(Uttered::said)
            .collect();
        let least = if self.hides_any_echo { 1 } else { LEAST };
        is_live_repeat(&yours.words.said(), &theirs, least, &mut self.has_echo)
    }

    /// The gaps on your side up to `at`, without those in what was erased.
    fn gaps_through(&self, at: u64) -> impl Iterator<Item = Gap> {
        let gaps = self.gaps.iter();
        gaps.flat_map(move |gaps| std::iter::from_fn(move || gaps.next_through(at)))
            .filter(|&gap| {
                let missing = silence(gap);
                !self
                    .erased
                    .iter()
                    .any(|range| range.start <= missing.start && missing.end <= range.end)
            })
    }

    fn is_erased(&self, window: &Range<u64>) -> bool {
        self.erased
            .iter()
            .any(|range| window.start < range.end && range.start < window.end)
    }
}

#[derive(Clone)]
struct Uttered {
    text: String,
    span: Range<u64>,
    /// The engine can time one side's words and not the other's.
    is_timed: bool,
}

impl Uttered {
    fn said(&self) -> Said<'_> {
        Said {
            text: &self.text,
            span: self.span.clone(),
            is_timed: self.is_timed,
        }
    }
}

fn load_yours(
    config: &SpeakerConfig,
    speaker_model: SpeakerModel,
) -> YourListening<aria_kit::voice_activity::SileroVad> {
    let vad = speaker::speech_gate();
    let diarizer = vad
        .as_ref()
        .filter(|_| speaker_model == SpeakerModel::Installed)
        .and_then(|_| speaker::embedder(config))
        .map(|embedder| Diarizer::new(embedder, speaker::enrolled_at_microphone(config)));
    YourListening { vad, diarizer }
}

struct EndsCapture<F: Fn() -> bool>(F);

impl<F: Fn() -> bool> Drop for EndsCapture<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

pub(super) fn mark(gap: Gap) -> String {
    let counted = |count: u64, unit| match count {
        1 => format!("1 {unit}"),
        count => format!("{count} {unit}s"),
    };
    let seconds = gap.lasted.as_secs_f64().round() as u64;
    if gap.kind == GapKind::Missing {
        return format!("[{} of audio missing]", counted(seconds, "second"));
    }
    let minutes = (seconds + 30) / 60;
    let lasted = match (minutes / 60, minutes % 60) {
        _ if seconds < 60 => counted(seconds, "second"),
        (0, minutes) => counted(minutes, "minute"),
        (hours, 0) => counted(hours, "hour"),
        (hours, minutes) => format!(
            "{} and {}",
            counted(hours, "hour"),
            counted(minutes, "minute")
        ),
    };
    format!("[Paused for {lasted}]")
}

/// The span of silence that stands in for `gap`. A pause gets an empty one.
pub(super) fn silence(gap: Gap) -> Range<u64> {
    match gap.kind {
        GapKind::Missing => gap.at..gap.at + canonical_samples(gap.lasted),
        GapKind::Paused => gap.at..gap.at,
    }
}

/// A capture error is the recording ending abnormally; capture's result in
/// `finish()` names the real cause. A session nobody spoke in is an empty
/// transcript, not a failure.
pub(super) fn system_transcription_ended(
    error: HearingError,
) -> Result<(), SystemTranscriptionError> {
    match error {
        HearingError::Transcription(
            TranscriptionError::Capture(_) | TranscriptionError::NoSpeech,
        ) => Ok(()),
        error => Err(system_transcription_error(error)),
    }
}

pub(super) fn system_transcription_error(error: HearingError) -> SystemTranscriptionError {
    match error {
        HearingError::Transcription(error) => error.into(),
        HearingError::Tracking(error) => {
            SystemTranscriptionError::Transcription(TranscriptionError::Inference {
                backend: "voice tracking",
                source: aria_kit::backend::BackendError::engine(error),
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::your_side::{Erased, YourRecording};
    use crate::config::{SttConfig, SttDevice};
    use crate::dictation::testing::{Hypotheses, Loud, timed};
    use crate::stt::{Cadence, Hypothesis};
    use crate::system_transcription::{CatchUp, SessionStage, SystemTranscriptionEvent};
    use aria_kit::audio::CANONICAL_SAMPLE_RATE;
    use aria_kit::audio::{Recording, RecordingWriter};
    use aria_kit::transcription::layer::vocabulary::{PersonalRules, Term};
    use aria_kit::transcription::{Heard, HeardBoundary, TranscriptSegment};

    use super::super::transcript::testing::open_in_tempdir;

    use super::*;

    fn unheard<V>() -> YourListening<V> {
        unreachable!("your side is never heard")
    }

    /// Runs a session whose model cannot load, and returns the result with
    /// whether the capture was stopped.
    fn run_while_loading(
        cancelled: bool,
        capture_outcome: Result<(), SystemTranscriptionError>,
    ) -> (Result<StopReason, SystemTranscriptionError>, bool) {
        let directory = tempfile::tempdir().unwrap();
        let (sink, _) = TranscriptFile::create(directory.path()).unwrap();
        let (capture, recording) = SystemAudioCapture::spawn_fake(capture_outcome).unwrap();
        let stopped = capture.stopper();
        let cancel = CancelToken::new();
        if cancelled {
            cancel.cancel();
        }
        let speaker = SpeakerConfig {
            model: directory.path().join("speaker"),
            segmentation_model: directory.path().join("segmentation"),
            profiles_dir: directory.path().join("profiles"),
        };
        let vocabulary = VocabularyMatcher::default();
        let events = SystemTranscriptionEventEmitter::unsubscribed();
        let session = Session {
            vocabulary: &vocabulary,
            events: &events,
            speaker_model: SpeakerModel::Missing,
            language: &SessionLanguage::new(Language::Automatic),
            gaps: Gaps::default(),
            length: RecordedLength::default(),
            naming_hold: NAMING_HOLD,
        };
        let parakeet = SystemTranscriptionEngine::new(SttConfig::Parakeet {
            model_directory: directory.path().to_path_buf(),
            device: SttDevice::Cpu,
        })
        .unwrap();

        let result = session
            .run(
                &parakeet,
                &cancel,
                &speaker,
                capture,
                Audio {
                    track: recording.fork(),
                    recording,
                    yours: None,
                },
                sink,
            )
            .map(|transcribed| transcribed.reason);

        (result, stopped.is_stopped())
    }

    #[test]
    fn the_speaker_model_reads_missing_until_its_file_is_in_place() {
        let directory = tempfile::tempdir().unwrap();
        let speaker = SpeakerConfig {
            model: directory.path().join("speaker.onnx"),
            segmentation_model: directory.path().join("segmentation"),
            profiles_dir: directory.path().join("profiles"),
        };
        assert_eq!(SpeakerModel::check(&speaker), SpeakerModel::Missing);

        std::fs::write(&speaker.model, b"model").unwrap();

        assert_eq!(SpeakerModel::check(&speaker), SpeakerModel::Installed);
    }

    #[test]
    fn a_quit_during_model_loading_never_passes_for_a_whole_transcript() {
        let (result, stopped) = run_while_loading(true, Ok(()));

        assert!(stopped);
        assert!(matches!(
            result,
            Err(SystemTranscriptionError::Transcription(
                TranscriptionError::Cancelled
            ))
        ));
    }

    #[test]
    fn a_model_that_fails_to_load_fails_the_session_and_ends_capture() {
        let (result, stopped) = run_while_loading(false, Ok(()));

        assert!(stopped);
        assert!(matches!(
            result,
            Err(SystemTranscriptionError::Transcription(_))
        ));
    }

    /// Transcribes `audio`, answered with `text`, into a fresh transcript
    /// file, and returns what the file holds.
    fn transcribed(
        audio: &[f32],
        text: &'static str,
        vad: Option<Loud>,
        vocabulary: &VocabularyMatcher,
    ) -> String {
        transcribed_around(audio, text, vad, vocabulary, Gaps::default())
    }

    fn transcribed_around(
        audio: &[f32],
        text: &'static str,
        vad: Option<Loud>,
        vocabulary: &VocabularyMatcher,
        gaps: Gaps,
    ) -> String {
        let (_directory, mut sink, path) = open_in_tempdir();
        let recording = RecordingReader::from_samples(audio);
        let transcribed = transcribe(recording, text, vad, vocabulary, gaps, &mut sink);
        drop(sink);
        let text = std::fs::read_to_string(path).expect("the transcript file is readable");
        assert_eq!(
            crate::system_transcription::sessions::Document::new(&transcribed.lines).text(),
            text,
            "the lines and the file say the same"
        );
        text
    }

    fn transcribe(
        recording: RecordingReader,
        text: &'static str,
        vad: Option<Loud>,
        vocabulary: &VocabularyMatcher,
        gaps: Gaps,
        sink: &mut TranscriptFile,
    ) -> Transcribed {
        let track_audio = recording.fork();
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Hypotheses(move |_| Ok(Hypothesis::new(text))),
        );
        let session = Session {
            vocabulary,
            events: &SystemTranscriptionEventEmitter::unsubscribed(),
            speaker_model: SpeakerModel::Missing,
            language: &SessionLanguage::new(Language::Automatic),
            gaps,
            length: RecordedLength::default(),
            naming_hold: NAMING_HOLD,
        };
        let listening = Listening {
            vad,
            diarizer: None,
            track: None,
        };
        session
            .transcribe_all(
                Audio {
                    recording,
                    track: track_audio,
                    yours: None,
                },
                &transcription,
                listening,
                unheard,
                sink,
                || true,
            )
            .expect("the session should complete")
    }

    /// What a session writes when both sides speak in turn: theirs in seconds
    /// 0 to 2 and 8 to 10, yours in seconds 4 to 6.
    fn both_sides(erased: Option<Range<u64>>, yours_gaps: Gaps) -> String {
        const SECOND: usize = 16_000;
        let samples = |loud: &[usize], level: f32| -> Vec<f32> {
            (0..12 * SECOND)
                .map(|at| match loud.contains(&(at / SECOND)) {
                    true => level,
                    false => 0.0,
                })
                .collect()
        };
        let (theirs, yours) = (samples(&[0, 1, 8, 9], 0.8), samples(&[4, 5], 0.6));
        both_heard(&theirs, &yours, erased, yours_gaps).1
    }

    /// Decodes anything loud as "theirs." and anything less loud as "yours.".
    /// Returns what the file holds, too.
    fn both_heard(
        theirs: &[f32],
        yours: &[f32],
        erased: Option<Range<u64>>,
        yours_gaps: Gaps,
    ) -> (Transcribed, String) {
        let directory = tempfile::tempdir().unwrap();
        let (mut sink, path) = TranscriptFile::create(directory.path()).unwrap();
        let recording = RecordingReader::from_samples(theirs);
        let (reader, mut writer) = Recording::open();
        writer.push(yours);
        writer.finish();
        let (hand_over, recordings) = std::sync::mpsc::channel();
        hand_over
            .send(YourRecording {
                reader,
                gaps: yours_gaps,
            })
            .unwrap();
        drop(hand_over);
        let feed = YourSideFeed {
            recordings,
            erased: Erased::default(),
            is_read_again: true,
        };
        if let Some(range) = erased {
            feed.erased.push(range);
        }
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Hypotheses(|samples: &[f32]| {
                let loudest = samples.iter().copied().fold(0.0, f32::max);
                Ok(Hypothesis::new(match loudest {
                    0.7.. => "theirs.",
                    0.5.. => "yours.",
                    _ => "",
                }))
            }),
        );
        let session = Session {
            vocabulary: &VocabularyMatcher::default(),
            events: &SystemTranscriptionEventEmitter::unsubscribed(),
            speaker_model: SpeakerModel::Missing,
            language: &SessionLanguage::new(Language::Automatic),
            gaps: Gaps::default(),
            length: RecordedLength::default(),
            naming_hold: NAMING_HOLD,
        };
        let transcribed = session
            .transcribe_all(
                Audio {
                    track: recording.fork(),
                    recording,
                    yours: Some(feed),
                },
                &transcription,
                Listening {
                    vad: Some(Loud),
                    diarizer: None,
                    track: None,
                },
                || YourListening {
                    vad: Some(Loud),
                    diarizer: None,
                },
                &mut sink,
                || true,
            )
            .unwrap();
        (transcribed, std::fs::read_to_string(path).unwrap())
    }

    #[test]
    fn both_sides_come_out_in_the_order_they_spoke() {
        let text = both_sides(None, Gaps::default());
        let lines: Vec<_> = text.lines().filter(|line| !line.is_empty()).collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(lines[0].ends_with("] theirs."), "{text}");
        assert!(lines[1].ends_with("] Your Microphone: yours."), "{text}");
        assert!(lines[2].ends_with("] theirs."), "{text}");
    }

    #[test]
    fn what_was_erased_before_it_was_decoded_is_never_written() {
        let text = both_sides(Some(0..12 * 16_000), Gaps::default());
        assert!(!text.contains("yours"), "{text}");
        assert_eq!(text.matches("theirs").count(), 2, "{text}");
    }

    #[test]
    fn audio_missing_from_what_was_erased_is_not_marked_on_your_next_words() {
        let lost = [(16_000, 1), (32_000, 2)];
        let text = both_sides(None, gaps(&lost));
        assert_eq!(text.matches("missing]").count(), 2, "{text}");

        let text = both_sides(Some(0..3 * 16_000), gaps(&lost));
        assert!(!text.contains("[1 second of"), "{text}");
        assert!(text.contains("[2 seconds of"), "it went on after: {text}");
    }

    #[test]
    fn a_session_says_when_a_side_said_only_words_too_short_to_trust() {
        let silence = vec![0.0; 2 * 16_000];
        let said_briefly = |level| {
            let mut samples = silence.clone();
            samples[8_000..8_000 + 1_600].fill(level);
            samples
        };
        for (theirs, yours, has_dropped_words) in [
            (silence.clone(), silence.clone(), false),
            (silence.clone(), said_briefly(0.6), true),
            (said_briefly(0.8), silence.clone(), true),
        ] {
            let (transcribed, text) = both_heard(&theirs, &yours, None, Gaps::default());
            assert_eq!(text, "");
            assert_eq!(transcribed.has_dropped_words, has_dropped_words);
        }
    }

    #[test]
    fn words_reach_the_file_while_no_audio_arrives() {
        let directory = tempfile::tempdir().unwrap();
        let (mut sink, path) = TranscriptFile::create(directory.path()).unwrap();
        let (recording, mut writer) = Recording::open();
        let track_audio = recording.fork();
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Hypotheses(|_| Ok(Hypothesis::new("hello there."))),
        );
        let session = Session {
            vocabulary: &VocabularyMatcher::default(),
            events: &SystemTranscriptionEventEmitter::unsubscribed(),
            speaker_model: SpeakerModel::Missing,
            language: &SessionLanguage::new(Language::Automatic),
            gaps: Gaps::default(),
            length: RecordedLength::default(),
            naming_hold: Duration::from_millis(100),
        };
        let listening = Listening {
            vad: None::<Loud>,
            diarizer: None,
            track: None,
        };

        let was_filed = thread::scope(|scope| {
            let waiting = scope.spawn(|| {
                for _ in 0..10 {
                    writer.push(&[0.5; 3_200]);
                    thread::sleep(Duration::from_millis(20));
                }
                let deadline = Instant::now() + Duration::from_secs(20);
                let is_filed = || std::fs::read_to_string(&path).unwrap().contains("hello");
                while !is_filed() && Instant::now() < deadline {
                    thread::sleep(Duration::from_millis(20));
                }
                writer.finish();
                is_filed()
            });
            session
                .transcribe_all(
                    Audio {
                        recording,
                        track: track_audio,
                        yours: None,
                    },
                    &transcription,
                    listening,
                    unheard,
                    &mut sink,
                    || true,
                )
                .unwrap();
            waiting.join().unwrap()
        });

        assert!(was_filed);
    }

    #[test]
    fn a_pause_says_how_long_it_lasted_in_the_largest_units_that_matter() {
        for (seconds, said) in [
            (1, "1 second"),
            (40, "40 seconds"),
            (60, "1 minute"),
            (12 * 60 + 5, "12 minutes"),
            (3_600, "1 hour"),
            (2 * 3_600, "2 hours"),
            (3_600 + 5 * 60, "1 hour and 5 minutes"),
        ] {
            let gap = Gap {
                at: 0,
                lasted: Duration::from_secs(seconds),
                kind: GapKind::Paused,
            };
            assert_eq!(mark(gap), format!("[Paused for {said}]"));
        }
    }

    /// An `Open` recording ends only when the session ends capture.
    fn ending(audio: Vec<f32>, recording_end: RecordingEnd) -> StopReason {
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let (_directory, mut sink, _) = open_in_tempdir();
            let (recording, mut writer) = aria_kit::audio::Recording::open();
            let track_audio = recording.fork();
            writer.push(&audio);
            let writer = std::sync::Mutex::new(match recording_end {
                RecordingEnd::Open => Some(writer),
                RecordingEnd::Ended => {
                    writer.finish();
                    None
                }
            });
            let transcription = Transcription::agreement(
                Cadence::from_millis(100, 20_000),
                Hypotheses(|_| Ok(Hypothesis::new("hello"))),
            );
            let session = Session {
                vocabulary: &VocabularyMatcher::default(),
                events: &SystemTranscriptionEventEmitter::unsubscribed(),
                speaker_model: SpeakerModel::Missing,

                language: &SessionLanguage::new(Language::Automatic),
                gaps: Gaps::default(),
                length: RecordedLength::default(),
                naming_hold: NAMING_HOLD,
            };
            let listening = Listening {
                vad: Some(Loud),
                diarizer: None,
                track: None,
            };
            let ended = session.transcribe_all(
                Audio {
                    recording,
                    track: track_audio,
                    yours: None,
                },
                &transcription,
                listening,
                unheard,
                &mut sink,
                || {
                    writer
                        .lock()
                        .unwrap()
                        .take()
                        .map(RecordingWriter::finish)
                        .is_some()
                },
            );
            let _ = sent.send(ended.expect("the session should complete").reason);
        });
        received
            .recv_timeout(Duration::from_secs(120))
            .expect("the session never ended capture")
    }

    enum RecordingEnd {
        Open,
        Ended,
    }

    #[test]
    fn a_session_that_hears_no_speech_for_the_auto_stop_time_ends_itself() {
        let silence = canonical_samples(AUTO_STOP + Duration::from_secs(1));

        let reason = ending(vec![0.0; silence as usize], RecordingEnd::Open);

        assert_eq!(reason, StopReason::AutoStop);
    }

    #[test]
    fn speech_after_the_auto_stop_time_does_not_undo_it() {
        let mut audio = vec![0.0; canonical_samples(AUTO_STOP + Duration::from_secs(1)) as usize];
        audio.resize(
            audio.len() + canonical_samples(Duration::from_secs(2)) as usize,
            0.5,
        );

        assert_eq!(ending(audio, RecordingEnd::Open), StopReason::AutoStop);
    }

    #[test]
    fn a_stop_that_ended_capture_first_keeps_its_reason() {
        let silence = canonical_samples(AUTO_STOP + Duration::from_secs(1));

        let reason = ending(vec![0.0; silence as usize], RecordingEnd::Ended);

        assert_eq!(reason, StopReason::Asked);
    }

    #[test]
    fn the_auto_stop_time_runs_from_the_last_speech() {
        let mut audio = vec![0.5; canonical_samples(Duration::from_secs(2)) as usize];
        audio.resize(
            (canonical_samples(Duration::from_secs(1)) + canonical_samples(AUTO_STOP)) as usize,
            0.0,
        );

        assert_eq!(ending(audio, RecordingEnd::Ended), StopReason::Asked);
    }

    #[test]
    fn words_with_no_speech_under_them_are_not_written() {
        let vocabulary = VocabularyMatcher::default();
        assert!(!transcribed(&[0.0; 32_000], "hello", Some(Loud), &vocabulary).contains("hello"));
        assert!(transcribed(&[0.5; 32_000], "hello", Some(Loud), &vocabulary).contains("hello"));
    }

    #[test]
    fn a_dispute_before_a_long_gap_keeps_later_speech() {
        for side in Side::BOTH {
            let (_directory, mut sink, path) = open_in_tempdir();
            let (disputed, mut push) = Recording::open();
            push.push(&[0.5; 8_000]);
            let writer = std::sync::Mutex::new(Some(push));
            let transcription = Transcription::agreement(
                Cadence::from_millis(500, 20_000),
                Hypotheses(move |audio| {
                    if audio.contains(&0.25) {
                        return Ok(Hypothesis::new("later speech"));
                    }
                    if !audio.contains(&0.5) {
                        return Ok(Hypothesis::new(""));
                    }
                    let mut next = writer.lock().unwrap();
                    if next.is_none() && audio.len() < 32_000 {
                        return Ok(Hypothesis::new(""));
                    }
                    if audio.len() < 32_000 {
                        next.as_mut().unwrap().push(&[0.5; 8_000]);
                    } else if let Some(mut push) = next.take() {
                        push.push(&vec![0.0; 64_000]);
                        push.push(&[0.25; 16_000]);
                        push.finish();
                    }
                    Ok(match audio.len() {
                        8_000 | 16_000 => timed("code for", &[(0., 0.2), (0.2, 0.4)]),
                        24_000 => timed("code for five", &[(0., 0.2), (0.2, 0.4), (0.4, 1.2)]),
                        _ => timed("code 49%", &[(0., 0.2), (0.2, 1.6)]),
                    })
                }),
            );
            let session = Session {
                vocabulary: &VocabularyMatcher::default(),
                events: &SystemTranscriptionEventEmitter::unsubscribed(),
                speaker_model: SpeakerModel::Missing,
                gaps: Gaps::default(),
                language: &SessionLanguage::new(Language::Automatic),
                length: RecordedLength::default(),
                naming_hold: NAMING_HOLD,
            };
            let (hand_over, recordings) = std::sync::mpsc::channel();
            let recording = match side {
                Side::Theirs => disputed,
                Side::Yours => {
                    let gaps = Gaps::default();
                    let reader = disputed;
                    hand_over.send(YourRecording { reader, gaps }).unwrap();
                    RecordingReader::from_samples(&[0.0; 8_000])
                }
            };
            drop(hand_over);
            let result = session.transcribe_all(
                Audio {
                    track: recording.fork(),
                    recording,
                    yours: Some(YourSideFeed {
                        recordings,
                        erased: Erased::default(),
                        is_read_again: true,
                    }),
                },
                &transcription,
                Listening {
                    vad: Some(Loud),
                    diarizer: None,
                    track: None,
                },
                || YourListening {
                    vad: Some(Loud),
                    diarizer: None,
                },
                &mut sink,
                || false,
            );
            drop(sink);
            let written = std::fs::read_to_string(path).unwrap();
            assert!(written.contains("code for"), "{side:?}: {written}");
            assert!(written.contains("later speech"), "{side:?}: {written}");
            assert!(!written.contains("49%"), "{side:?}: {written}");
            assert!(result.is_ok(), "{side:?}");
        }
    }

    #[test]
    fn a_session_spells_terms_as_the_vocabulary_does() {
        let vocabulary = VocabularyMatcher::compile(
            &[Term {
                canonical: "aria-stt".into(),
                priority: 1,
            }],
            PersonalRules::default(),
        )
        .unwrap();

        let written = transcribed(&[0.5; 32_000], "aria dash s t t", None, &vocabulary);

        assert!(written.contains("aria-stt"), "transcript was: {written:?}");
    }

    #[test]
    fn a_session_takes_back_only_decoded_marks_after_learned_spellings() {
        let rules = PersonalRules::new(
            vec!["example.org.".into(), "main.rs".into()],
            vec![
                ("endpoint".into(), "example.org.".into()),
                ("filename".into(), "main.rs".into()),
                ("address.".into(), "example.org.".into()),
            ],
        );
        let vocabulary = VocabularyMatcher::compile(&[], rules).unwrap();
        let (sender, events) = std::sync::mpsc::channel();
        let session = Session {
            vocabulary: &vocabulary,
            events: &SystemTranscriptionEventEmitter::forwarded_by(move |event| {
                sender.send(event).unwrap();
            }),
            speaker_model: SpeakerModel::Missing,
            gaps: Gaps::default(),
            language: &SessionLanguage::new(Language::Automatic),
            length: RecordedLength::default(),
            naming_hold: NAMING_HOLD,
        };
        let (_directory, mut sink, path) = open_in_tempdir();
        let mut live = Live::new(&mut sink, Naming::ByTrack);
        let mut catch_up = CatchUp::default();
        let mut follow = |stage| {
            catch_up.apply(&SessionStage {
                session_id: Arc::from("call"),
                stage,
            });
        };
        follow(SystemTranscriptionStage::Started {
            transcript: Arc::from(path.as_path()),
            speaker_model: SpeakerModel::Missing,
        });
        let mut at = 0;
        for (text, boundary) in [
            ("Use endpoint", HeardBoundary::Unknown),
            ("or endpoint.", HeardBoundary::GoesOn),
            ("or endpoint?", HeardBoundary::GoesOn),
            ("or address.", HeardBoundary::GoesOn),
            ("and open filename.", HeardBoundary::GoesOn),
            ("and keep a.c.", HeardBoundary::GoesOn),
            ("as written at endpoint.", HeardBoundary::GoesOn),
            ("Next sentence.", HeardBoundary::Ended),
        ] {
            if boundary == HeardBoundary::Ended {
                at += canonical_samples(Duration::from_secs(1));
            }
            let window = at..at + 1600;
            at = window.end;
            let released = Released {
                heard: Heard {
                    segment: TranscriptSegment::new(text, Some(window.clone()))
                        .unwrap()
                        .with_boundary_before(boundary),
                    span: Some(window.clone()),
                    window,
                },
                speaker: None,
                embedding: None,
            };
            session
                .write(
                    Side::Theirs,
                    released.into(),
                    &mut live,
                    None,
                    &mut Both::default(),
                )
                .unwrap();
            let SystemTranscriptionEvent::Stage(stage) = events.try_recv().unwrap() else {
                panic!("expected a segment");
            };
            follow(stage);
        }
        let Some(SessionStage {
            stage: SystemTranscriptionStage::LinesRevised { lines, .. },
            ..
        }) = catch_up.revision()
        else {
            panic!("expected a catch-up revision");
        };
        let expected = "Use example.org. or example.org. or example.org. or example.org. and open main.rs and keep a.c. as written at example.org.";
        assert_eq!(lines[0].text.as_ref(), expected);
        assert_eq!(lines[1].text.as_ref(), "Next sentence.");
        live.finish().unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("[00:00:00] {expected}\n\n[00:00:01] Next sentence.\n")
        );
    }

    fn gaps(found: &[(u64, u64)]) -> Gaps {
        let gaps = Gaps::default();
        for &(at, seconds) in found {
            gaps.push(Gap {
                at,
                lasted: Duration::from_secs(seconds),
                kind: GapKind::Missing,
            });
        }
        gaps
    }

    #[test]
    fn missing_audio_is_marked_in_order_before_the_words_after_it() {
        let written = transcribed_around(
            &[0.5; 32_000],
            "hello",
            Some(Loud),
            &VocabularyMatcher::default(),
            gaps(&[(0, 2), (0, 1)]),
        );

        assert!(
            written.starts_with(
                "[00:00:00] [2 seconds of audio missing] [1 second of audio missing] hello"
            ),
            "transcript was: {written:?}"
        );
    }

    #[test]
    fn missing_audio_after_the_last_words_is_marked_at_the_end() {
        let written = transcribed_around(
            &[0.5; 32_000],
            "hello",
            Some(Loud),
            &VocabularyMatcher::default(),
            gaps(&[(32_000, 2)]),
        );

        assert!(
            written.trim_end().ends_with("[2 seconds of audio missing]"),
            "transcript was: {written:?}"
        );
    }

    #[test]
    fn missing_audio_in_a_session_with_no_words_leaves_the_transcript_empty() {
        let written = transcribed_around(
            &[0.0; 32_000],
            "hello",
            Some(Loud),
            &VocabularyMatcher::default(),
            gaps(&[(0, 2)]),
        );

        assert_eq!(written, "");
    }

    #[test]
    fn a_model_of_one_other_language_refuses_the_language_the_call_names() {
        for wanted in ["en", "ja"] {
            let language = SessionLanguage::new(wanted.parse().unwrap());
            let checked = language.check_live(|asked| match asked.as_str() {
                "auto" | "fa" => Ok(()),
                _ => Err(TranscriptionError::UnsupportedLanguage {
                    backend: "test",
                    language: asked.as_str().to_owned(),
                }),
            });

            assert!(matches!(
                checked,
                Err(TranscriptionError::UnsupportedLanguage { language, .. }) if language == wanted
            ));
            assert_eq!(language.unsupported(), None);
        }
    }

    #[test]
    fn a_language_the_model_lacks_is_detected_and_named() {
        let french: Language = "fr".parse().unwrap();
        let language = SessionLanguage::new(french.clone());
        let used = |supported: &[Language]| {
            language
                .check_live(|wanted| {
                    if supported.contains(wanted) {
                        Ok(())
                    } else {
                        Err(TranscriptionError::UnsupportedLanguage {
                            backend: "test",
                            language: wanted.as_str().to_owned(),
                        })
                    }
                })
                .unwrap();
            language.live().clone()
        };

        assert_eq!(used(&[french.clone(), Language::Automatic]), french);
        assert_eq!(language.unsupported(), None);
        assert_eq!(
            used(&[Language::ENGLISH, Language::Automatic]),
            Language::Automatic
        );
        assert_eq!(language.unsupported(), Some(&french));
    }

    fn said(text: &str, window: Range<u64>, is_timed: bool) -> LiveSegment {
        Released {
            heard: Heard {
                segment: TranscriptSegment::new(text, None).unwrap(),
                span: is_timed.then(|| window.clone()),
                window,
            },
            speaker: None,
            embedding: None,
        }
        .into()
    }

    const ABOUT_THE_BUDGET: &str = "budget grows about ten percent next year";

    fn hearing_yours() -> Both {
        Both {
            hears_yours: true,
            ..Both::default()
        }
    }

    #[test]
    fn your_timed_echo_of_words_nobody_timed_is_still_a_repeat() {
        let second = u64::from(CANONICAL_SAMPLE_RATE);
        let mut both = hearing_yours();

        // They said it at the end of their window, which only yours shows.
        both.remember(&said(ABOUT_THE_BUDGET, 0..6 * second, false));

        assert!(both.is_repeat(&said(ABOUT_THE_BUDGET, 4 * second..6 * second, true)));
    }

    #[test]
    fn an_echo_from_before_your_side_was_allowed_is_still_a_repeat() {
        let second = u64::from(CANONICAL_SAMPLE_RATE);
        let mut both = hearing_yours();
        both.remember(&said(ABOUT_THE_BUDGET, 0..2 * second, true));
        for at in 1..=20 {
            both.remember(&said(
                "and so on",
                2 * at * second..(2 * at + 1) * second,
                true,
            ));
        }
        both.take(YourSaid::Began {
            at: 0,
            gaps: Gaps::default(),
        });

        assert!(both.is_repeat(&said(ABOUT_THE_BUDGET, 0..2 * second, true)));
    }

    #[test]
    fn only_what_can_wait_for_the_microphone_is_kept_for_an_echo() {
        let second = u64::from(CANONICAL_SAMPLE_RATE);
        let minute = 60 * second;
        let said_at = |at: u64| said(ABOUT_THE_BUDGET, at..at + 2 * second, true);
        let mut both = hearing_yours();
        for at in 0..180 {
            both.remember(&said_at(at * minute));
        }

        assert_eq!(both.last_theirs.len(), 11, "three hours were heard");
        assert!(both.is_repeat(&said_at(170 * minute)));

        both.take(YourSaid::Began {
            at: 178 * minute,
            gaps: Gaps::default(),
        });
        assert_eq!(both.last_theirs.len(), 2, "yours starts at 178");
    }

    #[test]
    fn what_your_side_was_heard_past_is_not_kept_for_an_echo() {
        let second = u64::from(CANONICAL_SAMPLE_RATE);
        let theirs = |at: u64| said("and so on", at * second..(at + 1) * second, true);
        let mut both = hearing_yours();
        both.take(YourSaid::Began {
            at: 0,
            gaps: Gaps::default(),
        });
        for at in 0..60 {
            both.remember(&theirs(at));
        }
        both.push(Side::Yours, said("wait", 20 * second..21 * second, true));
        both.take(YourSaid::Reached {
            to: 60 * second,
            spoken_to: 0,
        });
        let first = both.last_theirs.front().unwrap().span.start / second;
        assert_eq!(first, 16, "what yours at 20 can repeat stays");

        while both.order.rest().is_some() {}
        both.take(YourSaid::Ended);
        both.remember(&theirs(60));
        assert!(both.last_theirs.is_empty(), "nothing of yours is to come");

        let mut never_heard = hearing_yours();
        never_heard.take(YourSaid::Ended);
        never_heard.remember(&theirs(0));
        assert!(never_heard.last_theirs.is_empty());
    }
}
