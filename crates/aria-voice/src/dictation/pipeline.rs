use std::panic::AssertUnwindSafe;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use aria_kit::cancel::{CancelToken, Deadline};
#[cfg(feature = "latency-bench")]
use aria_kit::marks;
use aria_kit::segmentation::Segmenter;
use aria_kit::speaker::{
    Admission, Embedder, Gate, GateOutcome, KeptAudio, Released, Speaker, Timeline, TurnFeed,
};
use aria_kit::transcription::Heard;
use aria_kit::transcription::layer::Layer;
use aria_kit::transcription::{
    Attachment, DroppedWords, FavoredWords, SegmentCorrector, Sourced, SourcedEnd, Spacing,
    Writing, check_cancelled,
};
use aria_kit::voice_activity::{SileroVad, SpeechDetector, VoiceActivityDetector};

use crate::hearing::{
    Board, Decoding, Event, Hearing, HearingError, LeadingSilence, Pause, TrackingError,
    Utterances, decode_saved, hear_saved, hear_to_end,
};
use crate::speaker::{Diarizer, Label, Profile, SpeakerName, VoiceprintTracker};
use crate::stt::{
    Language, Mode, Operation, Recognizer, Transcript, TranscriptSegment, Transcription,
    TranscriptionError,
};
use aria_kit::audio::{
    AudioCapture, CaptureError, RecordingMode, RecordingReader, RecordingSource, StopSignal,
    canonical_duration,
};
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_platform::delivery::{Caret, Destination};
use aria_primitives::error_chain;
use aria_segmentation::pyannote::Pyannote;
use aria_settings::StreamingSupport;
use aria_speaker::wespeaker::WeSpeaker;

#[cfg(test)]
use super::VocabularyLookup;
use super::VocabularyOutcome;
use super::preview::{Ghost, Preview, caption_suffix};
use super::primary_speaker::QuieterSpans;
use super::rewrites::{self, CorrectedTranscript, CorrectionSettings, Corrections, KeptText};
use super::unvoiced::has_unvoiced_speech;
use super::{
    CaptionSnapshot, DeliveryMode, DictationDelivery, DictationError, DictationEventEmitter,
    DictationHistory, DictationResult, DictationSettings, DictationStage, DictationTally, Executed,
    ExecutionControl, FinishedPress, HeardSpeaker, Held, Paced, PressAudio, PressNames,
    PressOutcome, RecordingId, RecordingOrigin, StopMode, TargetApplication, Transcribed,
    TypingOutcome, Utterance, VocabularyReadiness, word_count,
};
use super::{CapturedMicrophone, Cleanup, Rewrites, meter};

/// Records a press, hears it, and publishes its text.
///
/// The parameters are, in order, the capture, VAD, embedder, segmenter,
/// recognizer, mode, rewrites, delivery, and history.
pub struct DictationPipeline<C, V, E, G, T, M: Mode, L, D, H = ()> {
    capture: C,
    /// Hears where anyone spoke and whose voice it was.
    listening: Mutex<Listening<V, E, G>>,
    transcription: Transcription<T, M>,
    rewrites: Rewrites<L>,
    outputs: Mutex<Outputs<D, H>>,
    caret: super::caret::Feedback,
}

/// Where a press's text goes. History hears each piece first, so text an app
/// refuses is still on record.
struct Outputs<D, H> {
    delivery: D,
    history: H,
}

impl<D: DictationDelivery, H: DictationHistory> Outputs<D, H> {
    fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), D::Error> {
        self.history.segment(utterance.clone());
        self.delivery.segment(utterance)
    }

    fn close_sentence(&mut self, mark: Utterance<'_>) -> Result<(), D::Error> {
        self.history.segment(mark.clone());
        self.delivery.close_sentence(mark)
    }

    fn completed(
        &mut self,
        utterance: Utterance<'_>,
        posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), D::Error> {
        self.history.completed(utterance.clone());
        self.delivery.completed(utterance, posted)
    }
}

struct Listening<V, E, G> {
    /// Finds where anyone spoke. `None` counts every recording as speech.
    vad: Option<V>,
    voices: Voices<E, G>,
}

/// The models an owner-only press tracks voices with. Either one missing
/// refuses such a press.
struct Voices<E, G> {
    diarizer: OnUse<Diarizer<E>>,
    segmenter: OnUse<G>,
    /// The latest refreshed profiles, reapplied when a lazy diarizer loads or
    /// reloads.
    enrolled: Option<Vec<Profile>>,
}

/// A model that loads when an owner-only press first needs it, so a daemon
/// that never filters by voice never holds it. A load that finds nothing is
/// tried again on the next such press.
enum OnUse<T> {
    Given(Option<T>),
    Lazy {
        load: Box<dyn FnMut() -> Option<T> + Send>,
        loaded: Option<T>,
    },
}

impl<T> OnUse<T> {
    fn lazy(load: impl FnMut() -> Option<T> + Send + 'static) -> Self {
        Self::Lazy {
            load: Box::new(load),
            loaded: None,
        }
    }

    fn loaded_mut(&mut self) -> Option<&mut T> {
        match self {
            Self::Given(model) | Self::Lazy { loaded: model, .. } => model.as_mut(),
        }
    }

    fn get(&mut self) -> Option<&mut T> {
        self.get_with(|_| {})
    }

    fn get_with(&mut self, on_load: impl FnOnce(&mut T)) -> Option<&mut T> {
        match self {
            Self::Given(model) => model.as_mut(),
            Self::Lazy { load, loaded } => {
                if loaded.is_none() {
                    // A panicking load counts as a missing model, which refuses
                    // the press instead of taking the pipeline down.
                    let model =
                        std::panic::catch_unwind(AssertUnwindSafe(load)).unwrap_or_else(|_| {
                            tracing::error!("a voice model panicked while loading");
                            None
                        });
                    if let Some(mut model) = model {
                        on_load(&mut model);
                        *loaded = Some(model);
                    }
                }
                loaded.as_mut()
            }
        }
    }

    fn take_loaded(&mut self) -> Option<T> {
        match self {
            Self::Given(_) => None,
            Self::Lazy { loaded, .. } => loaded.take(),
        }
    }
}

impl<E, G> Voices<E, G> {
    fn given(diarizer: Option<Diarizer<E>>, segmenter: Option<G>) -> Self {
        Self {
            diarizer: OnUse::Given(diarizer),
            segmenter: OnUse::Given(segmenter),
            enrolled: None,
        }
    }

    fn take_loaded(&mut self) -> (Option<Diarizer<E>>, Option<G>) {
        (self.diarizer.take_loaded(), self.segmenter.take_loaded())
    }
}

impl<E: Embedder, G> Voices<E, G> {
    fn diarizer(&mut self) -> Option<&mut Diarizer<E>> {
        load_diarizer(&mut self.diarizer, &self.enrolled)
    }

    /// The segmenter only serves a diarizer, so it loads only beside one.
    fn loaded(&mut self) -> (Option<&mut Diarizer<E>>, Option<&mut G>) {
        let diarizer = load_diarizer(&mut self.diarizer, &self.enrolled);
        let segmenter = match diarizer {
            Some(_) => self.segmenter.get(),
            None => None,
        };
        (diarizer, segmenter)
    }

    fn set_enrolled(&mut self, profiles: Vec<Profile>) {
        if let Some(diarizer) = self.diarizer.loaded_mut() {
            diarizer.set_enrolled(profiles.clone());
        }
        self.enrolled = Some(profiles);
    }
}

fn load_diarizer<'a, E: Embedder>(
    diarizer: &'a mut OnUse<Diarizer<E>>,
    enrolled: &Option<Vec<Profile>>,
) -> Option<&'a mut Diarizer<E>> {
    diarizer.get_with(|diarizer| {
        if let Some(profiles) = enrolled {
            diarizer.set_enrolled(profiles.clone());
        }
    })
}

impl<V: VoiceActivityDetector, E: Embedder, G: Segmenter> Listening<V, E, G> {
    /// The press's speech detector, and its owner tracker when only the
    /// owner's voice passes, both starting at `from`. The tracker is refused
    /// unless speech, an enrolled owner, and a segmenter are all there.
    #[allow(
        clippy::type_complexity,
        reason = "a detector, and a tracker that may be refused"
    )]
    fn start(
        &mut self,
        own_voice_only: bool,
        from: u64,
    ) -> (
        Option<SpeechDetector<&mut V>>,
        Result<Option<VoiceprintTracker<'_, E, &mut G>>, DictationError>,
    ) {
        let speech = self.vad.as_mut().map(|vad| SpeechDetector::new(vad, from));
        if !own_voice_only {
            return (speech, Ok(None));
        }
        let unavailable = || DictationError::Speaker(TrackingError::Unavailable);
        let hears_speech = speech.is_some();
        if !hears_speech {
            tracing::warn!("own-voice filtering lacks a speech detector");
            return (speech, Err(unavailable()));
        }
        let (diarizer, segmenter) = self.voices.loaded();
        let (has_diarizer, has_segmenter) = (diarizer.is_some(), segmenter.is_some());
        let (Some(diarizer), Some(segmenter)) = (diarizer, segmenter) else {
            tracing::warn!(
                diarizer = has_diarizer,
                segmenter = has_segmenter,
                "own-voice filtering lacks a model"
            );
            return (speech, Err(unavailable()));
        };
        let tracker = VoiceprintTracker::owner_only(diarizer, segmenter, from).map_err(|error| {
            tracing::warn!(error = %error_chain(&error), "own-voice filtering is unavailable");
            unavailable()
        });
        (speech, tracker.map(Some))
    }
}

struct CompleteDecode {
    segments: Vec<Heard>,
    text: KeptText,
    served_by: Option<&'static str>,
}

impl CompleteDecode {
    fn needs_source_admission(&self) -> bool {
        self.segments
            .iter()
            .any(|heard| heard.segment.has_inferred_sources())
    }
}

struct Readers<'r> {
    live: &'r mut RecordingReader,
    whole: &'r mut RecordingReader,
}

enum LiveDecode {
    Streamed {
        transcript: Transcript,
        own_voice: bool,
    },
    Complete(Result<Transcript, TranscriptionError>),
}

impl<C, T, M: Mode, D> DictationPipeline<C, SileroVad, WeSpeaker, Pyannote, T, M, (), D> {
    /// Starts with no speech gate, voice tracking, rewrites, or history.
    pub fn new(capture: C, transcription: Transcription<T, M>, delivery: D) -> Self {
        Self {
            capture,
            listening: Mutex::new(Listening {
                vad: None,
                voices: Voices::given(None, None),
            }),
            transcription,
            rewrites: Rewrites::new(),
            outputs: Mutex::new(Outputs {
                delivery,
                history: (),
            }),
            caret: Default::default(),
        }
    }
}

impl<C, V, E, G, T, M: Mode, L, D, H> DictationPipeline<C, V, E, G, T, M, L, D, H> {
    /// Types no words from a recording until `vad` hears speech in it, and
    /// gives the tracker where anyone spoke. With `None`, every recording
    /// counts as speech and no voice is tracked.
    pub fn hearing_speech<W: VoiceActivityDetector>(
        self,
        vad: Option<W>,
    ) -> DictationPipeline<C, W, E, G, T, M, L, D, H> {
        let listening = self
            .listening
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        DictationPipeline {
            capture: self.capture,
            listening: Mutex::new(Listening {
                vad,
                voices: listening.voices,
            }),
            transcription: self.transcription,
            rewrites: self.rewrites,
            outputs: self.outputs,
            caret: self.caret,
        }
    }

    /// Tracks voices with `diarizer` and `segmenter`, so an owner-only
    /// press keeps out the words of other voices.
    pub fn tracking_voices<F, S>(
        self,
        diarizer: Option<Diarizer<F>>,
        segmenter: Option<S>,
    ) -> DictationPipeline<C, V, F, S, T, M, L, D, H> {
        self.with_voices(Voices::given(diarizer, segmenter))
    }

    /// Like `tracking_voices`, but each model loads on the first owner-only
    /// press that needs it. Owner-only is a live setting, so the build can't
    /// know whether any press will need the models.
    pub fn tracking_voices_on_first_use<F, S>(
        self,
        diarizer: impl FnMut() -> Option<Diarizer<F>> + Send + 'static,
        segmenter: impl FnMut() -> Option<S> + Send + 'static,
    ) -> DictationPipeline<C, V, F, S, T, M, L, D, H> {
        self.with_voices(Voices {
            diarizer: OnUse::lazy(diarizer),
            segmenter: OnUse::lazy(segmenter),
            enrolled: None,
        })
    }

    fn with_voices<F, S>(
        self,
        voices: Voices<F, S>,
    ) -> DictationPipeline<C, V, F, S, T, M, L, D, H> {
        let listening = self
            .listening
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        DictationPipeline {
            capture: self.capture,
            listening: Mutex::new(Listening {
                vad: listening.vad,
                voices,
            }),
            transcription: self.transcription,
            rewrites: self.rewrites,
            outputs: self.outputs,
            caret: self.caret,
        }
    }

    /// Runs `rewrites` on what the gate lets out.
    pub fn rewriting<N: Layer>(
        self,
        rewrites: Rewrites<N>,
    ) -> DictationPipeline<C, V, E, G, T, M, N, D, H> {
        DictationPipeline {
            capture: self.capture,
            listening: self.listening,
            transcription: self.transcription,
            rewrites,
            outputs: self.outputs,
            caret: self.caret,
        }
    }

    pub fn saving_history<R: DictationHistory>(
        self,
        history: R,
    ) -> DictationPipeline<C, V, E, G, T, M, L, D, R> {
        let outputs = self
            .outputs
            .into_inner()
            .unwrap_or_else(PoisonError::into_inner);
        DictationPipeline {
            capture: self.capture,
            listening: self.listening,
            transcription: self.transcription,
            rewrites: self.rewrites,
            outputs: Mutex::new(Outputs {
                delivery: outputs.delivery,
                history,
            }),
            caret: self.caret,
        }
    }

    fn listening(&self) -> MutexGuard<'_, Listening<V, E, G>> {
        self.listening
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn outputs(&self) -> MutexGuard<'_, Outputs<D, H>> {
        self.outputs
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<C, V, E: Embedder, G, T, M: Mode, L, D, H> DictationPipeline<C, V, E, G, T, M, L, D, H> {
    /// Replaces the enrolled profiles the next press is judged against. A
    /// voice enrolled while the daemon ran is invisible until this is called.
    pub fn refresh_enrolled(&self, enrolled: Vec<Profile>) {
        self.listening().voices.set_enrolled(enrolled);
    }

    /// Loads the voice models an owner-only press needs, so its first one
    /// doesn't wait on them. Waits for a press in progress, which holds them.
    pub fn preload_voices(&self) {
        self.listening().voices.loaded();
    }

    /// Drops lazily loaded voice models so they reload on the next owner-only
    /// press. Caller-supplied models passed to `tracking_voices` stay put.
    pub fn unload_voices(&self) {
        let dropped = self.listening().voices.take_loaded();
        drop(dropped);
    }
}

impl<C, V, E, G, T, M: Mode, L: Layer, D, H> DictationPipeline<C, V, E, G, T, M, L, D, H>
where
    V: VoiceActivityDetector,
    E: Embedder,
    G: Segmenter,
    T: Recognizer,
{
    /// Transcribes caller-provided audio with the shared engine and speaker
    /// filter, without publishing it. The result names `engine`, or
    /// the remote engine when the operation was delegated.
    #[expect(
        clippy::too_many_arguments,
        reason = "what one caller's recording asks for, which no other caller shares"
    )]
    pub fn transcribe(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        vocabulary: Option<&VocabularyMatcher>,
        favored: &FavoredWords,
        cleanup: &Cleanup,
        engine: &'static str,
        cancel: &CancelToken,
    ) -> Result<Transcribed, DictationError> {
        // No app receives this text, so it is written as commands.
        let (finished, served_by) = self
            .transcribe_served(
                recording,
                language,
                own_voice_only,
                favored,
                CorrectionSettings {
                    cleanup,
                    vocabulary,
                    writing: Writing::Commands,
                    language,
                },
                cancel,
            )
            .map_err(without_review)?;
        Ok(Transcribed {
            transcript: finished.transcript,
            engine: served_by.unwrap_or(engine),
        })
    }

    /// The transcript, and the engine that served it when that was not this
    /// pipeline's own.
    fn transcribe_served(
        &self,
        recording: &mut RecordingReader,
        language: &Language,
        own_voice_only: bool,
        favored: &FavoredWords,
        correction: CorrectionSettings<'_>,
        cancel: &CancelToken,
    ) -> Result<(CorrectedTranscript, Option<&'static str>), DictationError> {
        if cancel.is_cancelled() {
            return Err(DictationError::Cancelled);
        }
        let from = recording.held_from();
        let mut listening = self.listening();
        let (speech, tracker) = listening.start(own_voice_only, from);
        let (tracker, refused) = match tracker {
            Ok(tracker) => (tracker, None),
            Err(error) => (None, Some(error)),
        };
        let admission = match tracker {
            Some(_) => Admission::OwnerOnly,
            None => Admission::Everyone,
        };
        let heard = if let Some(speech) = speech {
            check_cancelled(cancel)?;
            recording.fill().map_err(DictationError::Capture)?;
            let feed = TurnFeed::start(recording, speech, tracker);
            Some(hear_saved(feed, admission, cancel)?)
        } else {
            None
        };
        // Silence is "no speech" even when the voices could not be judged.
        if let Some(error) = refused {
            return Err(error);
        }
        drop(listening);
        if cancel.is_cancelled() {
            return Err(DictationError::Cancelled);
        }
        self.transcription.favor(favored, cancel)?;
        let (text, served_by) = match heard {
            Some((Some(timeline), utterances)) => {
                let operation = self.transcription.start_whole(language, cancel)?;
                let decoded = self.filtered_complete(
                    recording,
                    (&timeline, utterances),
                    operation,
                    language,
                    None,
                    cancel,
                )?;
                (decoded.text, decoded.served_by)
            }
            unfiltered => {
                let start = || match self.transcription.start_full_context(language, cancel)? {
                    Some(operation) => Ok(operation),
                    None => self.transcription.start_for_completion(language, cancel),
                };
                let operation = start()?;
                let served_by = operation.served_by();
                let utterances = unfiltered.map(|(_, utterances)| utterances);
                let text = decode_saved(operation, recording, utterances.as_ref(), start, None)?;
                (text, served_by)
            }
        };
        let corrected = Corrections::default().finish(text, correction, &self.rewrites, cancel)?;
        Ok((corrected, served_by))
    }

    fn collect_completed<'a>(
        &self,
        operation: Operation<'a, T>,
        recording: &mut RecordingReader,
        utterances: Option<&Utterances>,
        start: impl FnMut() -> Result<Operation<'a, T>, TranscriptionError>,
    ) -> Result<CompleteDecode, DictationError> {
        let served_by = operation.served_by();
        let mut segments = Vec::new();
        let text = decode_saved(operation, recording, utterances, start, Some(&mut segments))?;
        Ok(CompleteDecode {
            segments,
            text,
            served_by,
        })
    }

    fn filtered_complete(
        &self,
        recording: &mut RecordingReader,
        (timeline, utterances): (&Timeline, Utterances),
        operation: Operation<'_, T>,
        language: &Language,
        boost: Option<Boost<'_>>,
        cancel: &CancelToken,
    ) -> Result<CompleteDecode, DictationError> {
        check_cancelled(cancel)?;
        recording.fill().map_err(DictationError::Capture)?;
        let source = recording.held_from()..recording.held_to();
        let wholly_owner = timeline
            .wholly_owner(&source)
            .ok_or(DictationError::Speaker(TrackingError::Failed))?;
        let start = || self.transcription.start_whole(language, cancel);
        // A delegated engine runs off this computer. The privacy guide promises
        // that Complete checks the speaker before upload, so it hears only
        // turns judged the owner's: a reply too short to judge stays here.
        let delegated = operation.served_by().is_some();
        let mut kept = Vec::new();
        if !wholly_owner {
            for span in utterances.spans(source.clone()) {
                let samples = recording.span(span.clone());
                let audio = if delegated {
                    timeline.owner_audio(samples, span.start)
                } else {
                    timeline.admitted_audio(samples, span.start)
                };
                if !audio.samples.is_empty() {
                    kept.push((span, audio));
                }
            }
            if kept.is_empty() {
                return Err(DictationError::NoSpeech);
            }
        }
        if let Some(boost) = boost {
            boost
                .apply(&self.transcription, cancel)
                .map_err(DictationError::Transcription)?;
        }
        if delegated && !wholly_owner {
            return self.decode_kept(operation, kept, None, start);
        }
        let decoded = self.collect_completed(operation, recording, Some(&utterances), start)?;
        if let CompleteAdmission::Filtered(decoded) =
            gate_complete(decoded, timeline, source.start)?
        {
            return Ok(decoded);
        }
        check_cancelled(cancel)?;
        self.decode_kept(start()?, kept, Some(timeline), start)
    }

    /// Decodes audio already cut to the turns kept. Its timing is relative
    /// to the cut, so only the original source bounds survive.
    fn decode_kept<'a>(
        &self,
        operation: Operation<'a, T>,
        kept: Vec<(std::ops::Range<u64>, KeptAudio)>,
        admitted: Option<&Timeline>,
        start: impl FnMut() -> Result<Operation<'a, T>, TranscriptionError>,
    ) -> Result<CompleteDecode, DictationError> {
        let served_by = operation.served_by();
        let mut next = Utterances::operations(operation, start);
        let mut segments = Vec::with_capacity(kept.len());
        for (source, kept) in kept {
            let mut recording = kept_recording(&kept.samples)?;
            let mut decoded = self.collect_completed(next()?, &mut recording, None, &mut next)?;
            if let Some(timeline) = admitted
                && decoded.needs_source_admission()
            {
                let cut = timeline
                    .admitted_timeline(&source)
                    .ok_or(DictationError::Speaker(TrackingError::Failed))?;
                let CompleteAdmission::Filtered(filtered) = gate_complete(decoded, &cut, 0)? else {
                    return Err(TranscriptionError::incomplete(None).into());
                };
                decoded = filtered;
            }
            let dropped_words = if kept.is_spliced {
                DroppedWords::Inside
            } else if segments.is_empty() {
                DroppedWords::Nowhere
            } else {
                DroppedWords::Before
            };
            let segment = TranscriptSegment::new(decoded.text.into_text(), None)?
                .with_source_window(source.clone())?
                .with_dropped_words(dropped_words);
            segments.push(Heard {
                segment,
                span: None,
                window: source,
            });
        }
        Ok(CompleteDecode {
            text: KeptText::from_segments(segments.iter().map(|heard| &heard.segment)),
            segments,
            served_by,
        })
    }
}

impl<C, V, E, G, T, M, L: Layer, D, H> DictationPipeline<C, V, E, G, T, M, L, D, H>
where
    C: AudioCapture,
    V: VoiceActivityDetector + Send,
    E: Embedder + Send,
    G: Segmenter + Send,
    T: Recognizer,
    M: Mode,
    D: DictationDelivery,
    H: DictationHistory,
{
    pub fn execute<N: PressNames>(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
        names: &mut N,
    ) -> Result<Executed, DictationError> {
        self.execute_with(settings, audio, control, events, names, |_| {})
    }

    /// `on_completed` runs once for a press that succeeds, before its
    /// delivered stage. That stage waits for it, so it must not block.
    pub fn execute_with<N: PressNames>(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
        names: &mut N,
        on_completed: impl FnOnce(DictationTally),
    ) -> Result<Executed, DictationError> {
        let captions = settings.route.delivers();
        let remote = control.origin() != RecordingOrigin::Local;
        if captions {
            events.emit(CaptionSnapshot::empty(control.recording_id(), false));
        }
        let mut outputs = self.outputs();
        let result = self.execute_stages(
            settings,
            audio,
            control,
            events,
            &mut outputs,
            names,
            on_completed,
        );
        if captions {
            events.emit(CaptionSnapshot::empty(control.recording_id(), true));
        }
        if let Err(error) = &result {
            control.announce_terminal_stage(DictationStage::ended_by(error.into()), events);
        }
        // After the terminal stage, so the overlay shows it last. A
        // cancelled press says only that: nobody waits on its Return.
        if control.return_dropped() && !control.is_cancelled() {
            events.emit(DictationStage::ReturnDropped);
        }
        result.map(|executed| Executed {
            // The person at the keyboard has their own Return key.
            return_offer: executed.return_offer.filter(|_| remote),
            ..executed
        })
    }

    /// Recording and transcription overlap: capture runs on its own thread
    /// while streaming transcription takes chunks as they arrive. Both stages
    /// are therefore logged once transcription returns,
    /// which is the first moment the recording's end is known here.
    #[allow(clippy::too_many_arguments)]
    fn execute_stages<N: PressNames>(
        &self,
        mut settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
        outputs: &mut Outputs<D, H>,
        names: &mut N,
        on_completed: impl FnOnce(DictationTally),
    ) -> Result<Executed, DictationError> {
        check_execution(control)?;

        // Only here are the engine and the delivery known, so only here can
        // streaming fall back to Complete, even for a request to stream.
        if StreamingSupport::new(M::INCREMENTAL, D::STREAMS)
            .unavailable(settings.output_mode)
            .is_some()
        {
            settings.delivery_mode = DeliveryMode::Complete;
        }
        // A transcript handed back has nowhere to stream to.
        if settings.delivery_mode == DeliveryMode::Streaming && !settings.route.delivers() {
            return Err(DictationError::StreamingDeliveryUnavailable);
        }

        let stage_started = Instant::now();
        let mut recording =
            self.start_recording(&settings, audio, control, events, stage_started)?;
        // Decoding may release audio as it goes. History gets every sample.
        let mut whole = recording.fork_window();
        // Only a transcript delivered whole reaches the model.
        if settings.delivery_mode == DeliveryMode::Complete {
            self.rewrites.prepare(&settings.cleanup);
        }

        let mut names = Names::new(names, control.recording_id(), events);
        // A crash ends as a failure, so what follows a failed press follows
        // it too: history keeps the recording, and delivery hears the end.
        let result = control.catching_crash(|| {
            let heard = {
                // Held while the press is heard: the meter ends with capture,
                // and the pill has its next stage to draw by then.
                let _meter = meter(&recording, control, events);
                // Hearing can end before it has read the press to its end: a
                // refused start, an unsupported language, a crash. Capture
                // would keep running until its own timeout, and the meter
                // above would wait on it. Dropped first, this stops it.
                let _stop = StopsRecording(control);
                outputs.history.start(&settings);
                self.hear(
                    &settings,
                    Readers {
                        live: &mut recording,
                        whole: &mut whole,
                    },
                    control,
                    events,
                    outputs,
                    &mut names,
                )
            };
            log_capture_stage(&recording, stage_started);
            let Dictated {
                finished,
                own_voice,
                _caret,
            } = heard?;
            tracing::info!(
                stage = "transcription",
                status = "completed",
                elapsed_ms = stage_started.elapsed().as_millis(),
                after_recording_ms = recording
                    .ended_at()
                    .map(|ended| ended.elapsed().as_millis()),
                "dictation stage completed"
            );
            #[cfg(feature = "latency-bench")]
            marks::phase_timed(
                marks::Phase::Transcription,
                stage_started.elapsed(),
                recording.ended_at().map(|ended| ended.elapsed()),
            );
            // Streaming has typed every segment already; nothing is left to
            // deliver, so the stage would only be a word on the pill.
            if settings.delivery_mode == DeliveryMode::Complete {
                check_execution(control)?;
                events.emit(DictationStage::Delivering);
                deliver_transcript(&finished, &recording, control, outputs)?;
            }
            let text = finished.transcript.into_text();
            let tally = DictationTally {
                words: word_count(&text),
                recorded: recording.duration(),
            };
            Ok((DictationResult { text, own_voice }, tally))
        });
        // Settle cancellation before history can save audio from a failed recording.
        let result = if control.is_cancelled() || !control.finish() {
            Err(DictationError::Cancelled)
        } else if settings.own_voice_only || !settings.history_enabled || !settings.route.saves() {
            // The disputed words haven't passed speaker verification.
            result.map_err(without_review)
        } else {
            result
        };
        let target = outputs.delivery.target_application();
        let outcome = names.press.finish();
        let project = outcome.project.as_deref();
        let ended = match result {
            Ok((result, tally)) => {
                let typed = outputs.delivery.typed();
                // The press already succeeded, so a crash here costs only the
                // offer.
                let return_offer = control
                    .catching_crash(|| Ok(outputs.delivery.finish()))
                    .unwrap_or_default();
                let record = outputs.history.finish(
                    &mut whole,
                    FinishedPress {
                        project,
                        outcome: PressOutcome::Succeeded {
                            target: target.as_ref(),
                        },
                    },
                );
                let delivered = typed.map(|typed| typed.into_delivered(record));
                on_completed(tally);
                control.announce_terminal_stage(
                    DictationStage::delivered(delivered, tally.words),
                    events,
                );
                Ok(Executed {
                    result,
                    return_offer,
                    delivered,
                })
            }
            Err(error) => {
                // Typing what is left can crash too, and history must still
                // keep the press.
                let flushed = control
                    .catching_crash(|| Ok(outputs.delivery.interrupt(&error)))
                    .unwrap_or_default();
                report_posted(events, flushed);
                outputs.history.finish(
                    &mut whole,
                    FinishedPress {
                        project,
                        outcome: PressOutcome::Failed {
                            target: target.as_ref().map(TargetApplication::application),
                            error: &error,
                        },
                    },
                );
                Err(without_review(error))
            }
        };
        names.log_summary(&outcome, settings.delivery_mode);
        ended
    }

    fn start_recording(
        &self,
        settings: &DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
        stage_started: Instant,
    ) -> Result<RecordingReader, DictationError> {
        let guard = control.start_recording(settings.delivery_mode, settings.route, events)?;
        let mode = match settings.stop_mode {
            StopMode::OnSilence => RecordingMode::StopOnSilence {
                trailing_silence: settings.silence_duration,
            },
            StopMode::Manual => match settings.auto_stop {
                Some(auto_stop) => RecordingMode::UntilQuiet { auto_stop },
                None => RecordingMode::UntilStopped,
            },
        };
        let stop = StopSignal::from_fn(move || guard.should_stop());
        let recording = self
            .capture
            .start(mode, audio.source(settings.inputs), stop)
            .map_err(|error| map_capture_error(error, control))
            .map_err(|error| log_stage_error("recording", stage_started.elapsed(), error))?;
        match recording.source() {
            Some(source) => events.emit(DictationStage::Capturing {
                id: control.recording_id(),
                microphone: match control.origin() {
                    RecordingOrigin::Local => captured_microphone(source),
                    RecordingOrigin::Remote(device) => CapturedMicrophone::remote(device),
                },
            }),
            None => tracing::warn!(stage = "recording", "capture started with no source"),
        }
        tracing::info!(stage = "recording", "dictation stage started");
        Ok(recording)
    }

    /// Hears the dictation to its end, publishing each segment as it
    /// finalizes. The completion comes back still pending in complete
    /// delivery, where the caller publishes it as the delivery stage.
    fn hear<N: PressNames>(
        &self,
        settings: &DictationSettings,
        Readers {
            live: recording,
            whole,
        }: Readers<'_>,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
        outputs: &mut Outputs<D, H>,
        names: &mut Names<'_, N>,
    ) -> Result<Dictated, DictationError> {
        let starting = Instant::now();
        let destination = outputs
            .delivery
            .start(settings, control)
            .map_err(|error| map_delivery_error(error, control))
            .map_err(|error| log_delivery_error(starting.elapsed(), error))?;
        tracing::info!(
            stage = "transcription",
            audio_ms = recording.duration().as_millis(),
            "dictation stage started"
        );
        let sample = destination.as_ref().and_then(Destination::recording_caret);
        names.find(destination);
        let caret = self.caret.start(sample, control, events);
        let started_at = Instant::now();
        let started = |error| log_transcription_error(error, control, started_at);
        let streaming = settings.delivery_mode == DeliveryMode::Streaming;
        let board = Board::with_pause(streaming.then_some(DEFERRED_WAIT));
        let cancel = {
            let control = Arc::clone(control);
            board.token(move || control.should_stop())
        };
        names
            .boost()
            .apply(&self.transcription, &cancel)
            .map_err(started)?;
        let operation = match settings.delivery_mode {
            DeliveryMode::Streaming => self
                .transcription
                .start_with(&settings.stt_language, &cancel),
            DeliveryMode::Complete if settings.own_voice_only => self
                .transcription
                .start_whole(&settings.stt_language, &cancel),
            DeliveryMode::Complete => self
                .transcription
                .start_for_completion(&settings.stt_language, &cancel),
        }
        .map_err(started)?;
        let delegated = operation.served_by().is_some();
        if (!settings.own_voice_only || streaming)
            && let Some(engine) = operation.served_by()
        {
            outputs.history.served_by(engine);
        }
        let from = recording.held_from();
        let mut listening = self.listening();
        let (speech, tracker) = listening.start(settings.own_voice_only, from);
        let tracker = tracker?;
        let admission = if settings.own_voice_only {
            Admission::OwnerOnly
        } else {
            Admission::Everyone
        };
        #[cfg(feature = "latency-bench")]
        marks::admitting(admission);
        let feed = speech.map(|speech| TurnFeed::start(recording, speech, tracker));
        let mut announced = Announced::default();
        // Each correction reads the newest names, so names that get ready
        // during the press still serve its untyped text.
        let mut published = Published::new(settings, names, control, events, started_at);
        published.delivery.caret = caret;
        if admission == Admission::OwnerOnly && !streaming {
            let Some(feed) = feed else {
                return Err(DictationError::Speaker(TrackingError::Unavailable));
            };
            return self.hear_owner_complete(
                settings,
                recording,
                feed,
                operation,
                published,
                outputs,
                &cancel,
                |timeline| announced.update(timeline, events),
            );
        }
        let previews = (published.delivery.caption.is_some() || published.delivery.streaming)
            && M::INCREMENTAL;
        let mut phrases = crate::hearing::PhraseReader::new(&board);
        let mut deliver = |published: &mut Published<'_, '_, N>,
                           outputs: &mut Outputs<D, H>,
                           released: Released| {
            let Released { heard, speaker, .. } = released;
            phrases.for_each(heard, |heard, after_pause| {
                if after_pause {
                    check_cancelled(&cancel).map_err(started)?;
                    published.publish_after_pause(Pause::Heard, Instant::now(), outputs)?;
                }
                let typed = published.rewritten(&heard, &cancel).map_err(started)?;
                let speaker = speaker.as_ref().and_then(Label::enrolled).cloned();
                published.publish(heard, typed, speaker, outputs)
            })
        };
        let failed = |error| hearing_failed(error, control, started_at);
        let mut released_segments: Vec<TranscriptSegment> = Vec::new();
        let mut act = |event: Event,
                       published: &mut Published<'_, '_, N>,
                       outputs: &mut Outputs<D, H>|
         -> Result<(), DictationError> {
            match event {
                Event::Timeline(timeline) => announced.update(&timeline, events),
                Event::Preview(shown) => published.delivery.provisional(&shown, &outputs.delivery),
                Event::Idle => {}
                Event::Released(released) => {
                    if !streaming {
                        released_segments.push(released.heard.segment.clone());
                    }
                    deliver(published, outputs, released)?;
                }
            }
            published.ends.names.announce();
            published
                .delivery
                .advance(Instant::now(), &mut outputs.delivery);
            Ok(())
        };
        let ended = std::thread::scope(|scope| {
            let leading = if M::INCREMENTAL || delegated {
                LeadingSilence::Skip
            } else {
                LeadingSilence::KeepShort
            };
            let decoding = Decoding {
                operation,
                recording: &mut *recording,
                previews,
                leading,
            };
            let mut hearing = Hearing::start(scope, decoding, feed, admission, &board, &cancel)
                .map_err(failed)?;
            while let Some(event) = hearing
                .next_until(
                    published
                        .delivery
                        .next_due(Instant::now(), &outputs.delivery),
                )
                .map_err(failed)?
            {
                if M::INCREMENTAL {
                    published
                        .ends
                        .names
                        .boost()
                        .apply(&self.transcription, &cancel)
                        .map_err(started)?;
                }
                act(event, &mut published, outputs)?;
                published.publish_after_pause(hearing.pause(), Instant::now(), outputs)?;
            }
            let ended = match hearing.finish() {
                Ok(ended) => ended,
                Err(HearingError::Transcription(error))
                    if !streaming
                        && !delegated
                        && (error.unresolved().is_some()
                            || (matches!(error, TranscriptionError::NoSpeech)
                                && settings.stop_mode == StopMode::Manual)) =>
                {
                    return Ok(LiveDecode::Complete(Err(error)));
                }
                Err(error) => return Err(failed(error)),
            };
            for event in ended.events {
                act(event, &mut published, outputs)?;
            }
            let transcript = ended.transcript.map_err(started)?;
            if streaming {
                Ok(LiveDecode::Streamed {
                    transcript,
                    own_voice: ended.own_voice,
                })
            } else {
                Ok(LiveDecode::Complete(Ok(transcript)))
            }
        });
        let completion = ended.and_then(|decoded| {
            let preview = match decoded {
                LiveDecode::Streamed {
                    transcript,
                    own_voice,
                } => {
                    return Ok((
                        CorrectedTranscript {
                            transcript,
                            attachment: Attachment::default(),
                        },
                        own_voice,
                    ));
                }
                LiveDecode::Complete(preview) => preview,
            };
            // A preview can end before capture. The live reader owns capture
            // failures, and the board's token ends with the decoder.
            check_execution(control)?;
            recording
                .fill()
                .map_err(|error| map_capture_error(error, control))?;
            whole
                .fill()
                .map_err(|error| map_capture_error(error, control))?;
            check_execution(control)?;
            let cancel = {
                let control = Arc::clone(control);
                CancelToken::from_fn(move || control.should_stop())
            };
            let boost = published.ends.names.boost();
            let kept = match preview {
                Err(TranscriptionError::NoSpeech) => {
                    if !has_unvoiced_speech(whole.samples()) {
                        return Err(started(TranscriptionError::NoSpeech));
                    }
                    self.recover_unvoiced(whole, settings, boost, control)
                        .map_err(|error| log_budgeted_decode_error(error, control, started_at))?
                        .into()
                }
                preview => {
                    let streamed = preview.map(|text| (text, released_segments));
                    let (transcript, segments) =
                        match self.with_full_context(whole, settings, boost, control) {
                            Ok(Some(decoded)) => Ok(decoded),
                            Ok(None) => streamed,
                            Err(BudgetedDecodeError::Transcription(error))
                                if error.unresolved().is_some() =>
                            {
                                Err(error)
                            }
                            Err(error) => {
                                check_execution(control)?;
                                tracing::warn!(%error, "the whole decode failed");
                                streamed
                            }
                        }
                        .map_err(started)?;
                    check_execution(control)?;
                    let filter_cancel = bounded_cancel(&cancel, PRIMARY_SPEAKER_BUDGET);
                    filter_primary_speaker(&mut listening, whole, &segments, &filter_cancel)
                        .unwrap_or_else(|| transcript.into())
                }
            };
            check_execution(control)?;
            let finished = published
                .ends
                .whole(kept, settings, &self.rewrites, &cancel)
                .map_err(started)?;
            Ok((finished, false))
        });
        match completion {
            Ok((finished, own_voice)) => published.finish(finished, own_voice, outputs),
            Err(error) => Err(published.interrupted(error, outputs)),
        }
    }

    fn with_full_context(
        &self,
        whole: &mut RecordingReader,
        settings: &DictationSettings,
        boost: Boost<'_>,
        control: &Arc<ExecutionControl>,
    ) -> Result<Option<(Transcript, Vec<TranscriptSegment>)>, BudgetedDecodeError> {
        decode_within(control, half_budget(control), |cancel| {
            let Some(mut operation) = self
                .transcription
                .start_full_context(&settings.stt_language, cancel)?
            else {
                return Ok(None);
            };
            boost.apply(&self.transcription, cancel)?;
            let mut segments = Vec::new();
            while let Some(segment) = operation.next_finalized(whole)? {
                segments.push(segment);
            }
            let transcript = operation.finish(whole)?;
            Ok(Some((transcript, segments)))
        })
    }

    fn recover_unvoiced(
        &self,
        whole: &mut RecordingReader,
        settings: &DictationSettings,
        boost: Boost<'_>,
        control: &Arc<ExecutionControl>,
    ) -> Result<Transcript, BudgetedDecodeError> {
        decode_within(control, half_budget(control), |cancel| {
            let mut operation = self
                .transcription
                .start_whole(&settings.stt_language, cancel)?;
            boost.apply(&self.transcription, cancel)?;
            operation.finish(whole)
        })
    }

    /// Complete delivery with only the owner's words: the turn thread hears
    /// the press while it records; the decoder waits for the end, then the
    /// whole recording is decided at once.
    #[allow(clippy::too_many_arguments)]
    fn hear_owner_complete<N: PressNames>(
        &self,
        settings: &DictationSettings,
        recording: &mut RecordingReader,
        feed: TurnFeed<&mut V, VoiceprintTracker<'_, E, &mut G>>,
        operation: Operation<'_, T>,
        mut published: Published<'_, '_, N>,
        outputs: &mut Outputs<D, H>,
        cancel: &CancelToken,
        mut heard: impl FnMut(&Timeline),
    ) -> Result<Dictated, DictationError> {
        let (control, started_at) = (published.delivery.control, published.delivery.started_at);
        let started = |error| log_transcription_error(error, control, started_at);
        let names = &mut published.ends.names;
        // Each timeline update is a wake, as the hearing loop's events are.
        let heard = |timeline: &Timeline| {
            heard(timeline);
            names.announce();
        };
        // This reader waits on the walk until capture ends, and nothing is
        // written after that, so it never holds a lockstep replay back.
        let walk = recording.wait_elsewhere(|| false, || hear_to_end(feed, cancel, heard));
        // Tracking can fail before capture ends. Otherwise check for
        // capture failure before treating an empty timeline as silence.
        if !matches!(walk, Err(HearingError::Tracking(_))) {
            recording
                .fill()
                .map_err(|error| map_capture_error(error, control))?;
        }
        let (timeline, utterances) =
            walk.map_err(|error| hearing_failed(error, control, started_at))?;
        let decoded = self
            .filtered_complete(
                recording,
                (&timeline, utterances),
                operation,
                &settings.stt_language,
                Some(names.boost()),
                cancel,
            )
            .map_err(|error| match error {
                DictationError::Transcription(error) => started(error),
                error => check_execution(control).err().unwrap_or(error),
            })?;
        let finished = published
            .ends
            .whole(decoded.text, settings, &self.rewrites, cancel)
            .map_err(started)?;
        if let Some(engine) = decoded.served_by {
            outputs.history.served_by(engine);
        }
        for heard in decoded.segments {
            // Untimed text came from the admitted audio alone, so it
            // is the owner's whole or not at all.
            let speaker = match &heard.span {
                Some(span) => timeline.speaker(span),
                None => timeline.owner_name(),
            }
            .cloned();
            let typed = published.rewritten(&heard, cancel).map_err(started)?;
            published.publish(heard, typed, speaker, outputs)?;
        }
        published.finish(finished, timeline.admitted_is_owner(), outputs)
    }
}

/// What a stream holds back at each segment's end, the closing mark and
/// words the next segment may still change, with when it began to hold
/// them.
struct SegmentEnds<'a, 'b, N> {
    corrector: SegmentCorrector<'a>,
    names: &'a mut Names<'b, N>,
    /// When a segment last left words deferred, so a pause is noticed.
    deferred_since: Option<Instant>,
}

struct Boost<'a> {
    words: FavoredWords,
    applied: &'a mut Option<FavoredWords>,
    refreshes: &'a mut u32,
}

impl Boost<'_> {
    fn apply<T: Recognizer, M: Mode>(
        self,
        transcription: &Transcription<T, M>,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        if self.applied.as_ref() == Some(&self.words) {
            return Ok(());
        }
        transcription.favor(&self.words, cancel)?;
        if self.applied.replace(self.words).is_some() {
            *self.refreshes = self.refreshes.saturating_add(1);
        }
        Ok(())
    }
}

/// A press's names, read before each correction, and the readiness last
/// announced for them. Text already typed keeps the names it typed with.
struct Names<'a, N> {
    press: &'a mut N,
    current: Option<Arc<VocabularyMatcher>>,
    applied: Option<FavoredWords>,
    boost_refreshes: u32,
    corrections: Corrections,
    ready_at_start: Option<bool>,
    recording: RecordingId,
    events: &'a DictationEventEmitter,
    announced: Option<VocabularyReadiness>,
}

impl<'a, N: PressNames> Names<'a, N> {
    fn new(press: &'a mut N, recording: RecordingId, events: &'a DictationEventEmitter) -> Self {
        Self {
            press,
            current: None,
            applied: None,
            boost_refreshes: 0,
            corrections: Corrections::default(),
            ready_at_start: None,
            recording,
            events,
            announced: None,
        }
    }

    fn find(&mut self, destination: Option<Destination>) {
        self.press.find(destination);
        self.ready_at_start = Some(matches!(
            self.press.readiness(),
            Some(VocabularyReadiness::Ready | VocabularyReadiness::Empty)
        ));
    }

    fn boost(&mut self) -> Boost<'_> {
        Boost {
            words: self.press.favored(),
            applied: &mut self.applied,
            refreshes: &mut self.boost_refreshes,
        }
    }

    fn log_summary(&self, outcome: &VocabularyOutcome, mode: DeliveryMode) {
        let delivery = match mode {
            DeliveryMode::Streaming => "streaming",
            DeliveryMode::Complete => "complete",
        };
        tracing::info!(
            stage = "vocabulary",
            delivery,
            lookup = outcome.lookup.as_str(),
            lookup_ms = outcome.lookup.elapsed().map(|elapsed| elapsed.as_millis()),
            readiness = outcome
                .readiness
                .map_or("none", VocabularyReadiness::as_str),
            ready_at_start = outcome.readiness.and(self.ready_at_start),
            project_terms = self
                .current
                .as_deref()
                .map_or(0, VocabularyMatcher::term_count),
            boost_phrases = self
                .applied
                .as_ref()
                .map_or(0, |words| words.project_iter().count()),
            boost_refreshes = self.boost_refreshes,
            correction_passes = self.corrections.passes,
            correction_us = self.corrections.elapsed.as_micros(),
            "dictation vocabulary summary"
        );
    }

    /// Emits the press's vocabulary readiness when it differs from the one
    /// last emitted.
    fn announce(&mut self) {
        let readiness = self.press.readiness();
        if readiness == self.announced {
            return;
        }
        self.announced = readiness;
        if let Some(readiness) = readiness {
            self.events.emit(DictationStage::Vocabulary {
                id: self.recording,
                readiness,
            });
        }
    }
}

impl<'a, 'b, N: PressNames> SegmentEnds<'a, 'b, N> {
    fn new(corrector: SegmentCorrector<'a>, names: &'a mut Names<'b, N>) -> Self {
        Self {
            corrector,
            names,
            deferred_since: None,
        }
    }

    fn vocabulary(&mut self) {
        let next = self.names.press.names();
        // After every read, so the last readiness sent is the one the
        // correction used, the press's final correction included.
        self.names.announce();
        let changed = !self
            .names
            .current
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &next));
        if changed {
            self.corrector.set_vocabulary(Arc::clone(&next));
            self.names.current = Some(next);
        }
    }

    fn whole<L: Layer>(
        &mut self,
        kept: KeptText,
        settings: &DictationSettings,
        rewrites: &Rewrites<L>,
        cancel: &CancelToken,
    ) -> Result<CorrectedTranscript, TranscriptionError> {
        self.vocabulary();
        self.names.corrections.finish(
            kept,
            settings.correction(self.names.current.as_deref()),
            rewrites,
            cancel,
        )
    }

    fn push(&mut self, segment: &TranscriptSegment) -> Option<Sourced> {
        self.vocabulary();
        let started = Instant::now();
        let typed = self.corrector.push_sourced(segment, segment.as_str());
        self.names.corrections.record(started.elapsed());
        self.deferred_since = self.corrector.is_holding().then(Instant::now);
        typed
    }

    /// Releases deferred words after a pause. "cd forward slash" keeps
    /// waiting for its next word, and its wait starts over.
    fn release_paused(&mut self) -> Option<Sourced> {
        let holding = self.corrector.is_holding();
        if holding {
            self.vocabulary();
        }
        let started = holding.then(Instant::now);
        let released = self.corrector.release_paused_sourced();
        let still_holding = self.corrector.is_holding();
        if let Some(started) = started
            && !still_holding
        {
            self.names.corrections.record(started.elapsed());
        }
        self.deferred_since = still_holding.then(Instant::now);
        released
    }

    fn is_deferring(&self) -> bool {
        self.corrector.is_holding()
    }

    fn deferred_words(&self) -> Option<String> {
        self.corrector.deferred_words()
    }

    /// Everything typed so far, without what is still deferred.
    fn text(&self) -> &str {
        self.corrector.text()
    }

    /// What the last segment still owes, corrected with the best names
    /// ready now.
    fn finish(mut self) -> SourcedEnd {
        let holding = self.corrector.is_holding();
        if holding {
            self.vocabulary();
        }
        let started = holding.then(Instant::now);
        let ended = self.corrector.finish_sourced();
        if let Some(started) = started {
            self.names.corrections.record(started.elapsed());
        }
        ended
    }

    /// Whether the deferred words have waited [`DEFERRED_WAIT`] by `now`.
    fn is_overdue(&self, now: Instant) -> bool {
        self.deferred_since
            .is_some_and(|since| now.duration_since(since) >= DEFERRED_WAIT)
    }
}

/// How long the audio stays silent before deferred words go out, or, with no
/// detector, how long they wait. By then the speaker has moved on.
const DEFERRED_WAIT: Duration = Duration::from_millis(1500);

/// What one dictation has put out so far: what its segments still hold
/// back, and their delivery.
struct Published<'a, 'b, N> {
    ends: SegmentEnds<'a, 'b, N>,
    delivery: Delivery<'a>,
}

/// Where a dictation's text goes, with the events and logs each step owes.
struct Delivery<'a> {
    streaming: bool,
    caret: Option<super::caret::Tracking>,
    ghost: Ghost,
    preview: Preview,
    /// Where the last segment was decoded through: where its deferred mark
    /// lands.
    heard_to: u64,
    failure: Option<DictationError>,
    // One post can deliver several previously announced segments.
    pending_segments: usize,
    waiting: bool,
    #[cfg(feature = "latency-bench")]
    pieces: u64,
    caption: Option<CaptionSnapshot>,
    control: &'a ExecutionControl,
    events: &'a DictationEventEmitter,
    started_at: Instant,
}

impl<'a, 'b, N: PressNames> Published<'a, 'b, N> {
    fn new(
        settings: &DictationSettings,
        names: &'a mut Names<'b, N>,
        control: &'a ExecutionControl,
        events: &'a DictationEventEmitter,
        started_at: Instant,
    ) -> Self {
        let streaming = settings.delivery_mode == DeliveryMode::Streaming;
        // Complete delivery types the decoder's whole transcript, which
        // keeps every mark.
        // Every correction reads its names first, so a corrector never
        // corrects with the names it starts with.
        let none = rewrites::spoken(None);
        let corrector = if streaming {
            SegmentCorrector::new(none)
        } else {
            SegmentCorrector::keeping_marks(none)
        }
        .with_writing(settings.writing())
        .with_language(settings.stt_language.clone());
        // The corrector drops fillers and repeats, since a stream can split
        // a unit from its number or a repeat across two segments.
        let corrector = if settings.cleanup.drops_fillers() {
            corrector.without_hesitations().without_repeats()
        } else {
            corrector
        };
        Self {
            ends: SegmentEnds::new(corrector, names),
            delivery: Delivery {
                streaming,
                caret: None,
                ghost: Ghost::new(control.recording_id()),
                preview: Preview::default(),
                heard_to: 0,
                failure: None,
                pending_segments: 0,
                waiting: false,
                #[cfg(feature = "latency-bench")]
                pieces: 0,
                caption: settings
                    .route
                    .delivers()
                    .then(|| CaptionSnapshot::empty(control.recording_id(), false)),
                control,
                events,
                started_at,
            },
        }
    }

    fn rewritten(
        &mut self,
        heard: &Heard,
        cancel: &CancelToken,
    ) -> Result<Option<Sourced>, TranscriptionError> {
        // Nothing fails after this check: the words `push` takes back would
        // be lost.
        check_cancelled(cancel)?;
        Ok(self.ends.push(&heard.segment))
    }

    /// Publishes what `heard` let through: `typed` may open with words deferred
    /// from an earlier segment and leave out its own last ones. `speaker` is
    /// the enrolled voice of the press so far, which clients show; the
    /// segment's own label is what history keeps.
    fn publish<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        heard: Heard,
        typed: Option<Sourced>,
        speaker: Option<SpeakerName>,
        outputs: &mut Outputs<D, H>,
    ) -> Result<(), DictationError> {
        // The gate dropped its provisional text when it held this segment.
        self.delivery.preview.gate.clear();
        self.delivery.preview.deferred = self.ends.deferred_words();
        self.delivery.heard_to = heard.window.end;
        // A streamed segment of only fillers or deferred words has nothing to type.
        let typed = match typed {
            None => Ok(()),
            Some(typed) => {
                // Words held back end the span, so the typed ones end earlier, at a
                // point no one tracks.
                let spoken_to = heard
                    .span
                    .as_ref()
                    .filter(|_| !self.ends.is_deferring())
                    .map(|span| span.end);
                self.delivery
                    .type_text(
                        &typed,
                        heard.window.start,
                        heard.span,
                        spoken_to,
                        speaker,
                        outputs,
                    )
                    .or_else(|error| self.delivery.undelivered(error))
            }
        };
        self.delivery.show_preview(&outputs.delivery);
        typed
    }

    /// With no audio to judge, deferred words wait [`DEFERRED_WAIT`] by `now`.
    /// Complete delivery holds them to the end of the press.
    fn publish_after_pause<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        pause: Pause,
        now: Instant,
        outputs: &mut Outputs<D, H>,
    ) -> Result<(), DictationError> {
        let paused = match pause {
            Pause::Heard => true,
            Pause::NotYet => false,
            Pause::Unjudged => self.ends.is_overdue(now),
        };
        if !self.delivery.streaming || !paused {
            return Ok(());
        }
        let deferred = self.ends.release_paused();
        if deferred.is_none() {
            return Ok(());
        }
        self.delivery.preview.deferred = self.ends.deferred_words();
        let published = self.delivery.publish_deferred(deferred, outputs);
        self.delivery.show_preview(&outputs.delivery);
        published
    }

    fn interrupted<D: DictationDelivery, H: DictationHistory>(
        mut self,
        error: DictationError,
        outputs: &mut Outputs<D, H>,
    ) -> DictationError {
        // After a failed delivery the drain can skip entire segments. Its
        // ending no longer belongs next to the prefix history received.
        if let Some(failure) = self.delivery.failure {
            return match error {
                DictationError::Speaker(_) => error,
                _ => failure,
            };
        }
        if matches!(error, DictationError::Cancelled) || self.delivery.control.is_cancelled() {
            return error;
        }
        // Withheld speech can continue the sentence after the supported words.
        let unresolved = matches!(&error, DictationError::TranscriptionIncomplete(_));
        let published = if unresolved {
            self.delivery.preview = Preview::default();
            let held = self
                .delivery
                .publish_deferred(self.ends.finish().words, outputs);
            self.delivery.show_preview(&outputs.delivery);
            held
        } else {
            self.publish_ends(outputs).map(drop)
        };
        if let Err(failure) = published {
            tracing::warn!(%failure, "failed to publish deferred words after a failed press");
        }
        error
    }

    fn publish_ends<D: DictationDelivery, H: DictationHistory>(
        self,
        outputs: &mut Outputs<D, H>,
    ) -> Result<String, DictationError> {
        let Self { ends, mut delivery } = self;
        delivery.publish_ends(ends, outputs)
    }

    fn finish<D: DictationDelivery, H: DictationHistory>(
        self,
        finished: CorrectedTranscript,
        own_voice: bool,
        outputs: &mut Outputs<D, H>,
    ) -> Result<Dictated, DictationError> {
        let Self { ends, mut delivery } = self;
        let typed = delivery.publish_ends(ends, outputs)?;
        delivery.finish(typed, finished, own_voice, outputs)
    }
}

fn report_posted(events: &DictationEventEmitter, segments: usize) {
    for _ in 0..segments {
        events.emit(DictationStage::SegmentDelivered);
    }
}

impl Delivery<'_> {
    /// A streamed delivery that failed stops the press, which still drains
    /// so history keeps every word. Any other delivery fails at once.
    fn undelivered(&mut self, error: DictationError) -> Result<(), DictationError> {
        if !self.streaming {
            return Err(error);
        }
        self.give_up(error);
        Ok(())
    }

    /// Publishes the deferred words `held`, corrected as a last segment. A
    /// failure fails the press, as it does for any segment.
    fn publish_deferred<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        held: Option<Sourced>,
        outputs: &mut Outputs<D, H>,
    ) -> Result<(), DictationError> {
        let Some(held) = held else {
            return Ok(());
        };
        // Deferred words close the last segment, so they end where it was heard to.
        self.type_text(
            &held,
            self.heard_to,
            None,
            Some(self.heard_to),
            None,
            outputs,
        )
        .or_else(|error| self.undelivered(error))
    }

    /// Publishes what the last segment still owes once nothing follows: its
    /// deferred words, then its closing mark. Returns everything the press
    /// typed. A cancelled press owes nothing.
    fn publish_ends<N: PressNames, D: DictationDelivery, H: DictationHistory>(
        &mut self,
        ends: SegmentEnds<'_, '_, N>,
        outputs: &mut Outputs<D, H>,
    ) -> Result<String, DictationError> {
        if self.control.is_cancelled() {
            return Ok(ends.text().to_owned());
        }
        let end = ends.finish();
        self.preview = Preview::default();
        let held = self.publish_deferred(end.words, outputs);
        self.close_last_sentence(end.mark, outputs);
        self.show_preview(&outputs.delivery);
        held.map(|()| end.text)
    }

    /// Types `typed` at `at`. The error is a delivery that failed, already
    /// logged.
    fn type_text<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        typed: &Sourced,
        at: u64,
        span: Option<std::ops::Range<u64>>,
        spoken_to: Option<u64>,
        speaker: Option<SpeakerName>,
        outputs: &mut Outputs<D, H>,
    ) -> Result<(), DictationError> {
        if self.failure.is_some() {
            return Ok(());
        }
        let text = &typed.punctuated.text;
        let spacing = typed.punctuated.spacing;
        // History keeps no names for dictation: the ring shows them.
        let utterance = Utterance {
            spacing,
            ..Utterance::new(text, None, at, span)
        };
        #[cfg(feature = "latency-bench")]
        let utterance = utterance.with_piece(self.next_piece(typed));
        let typing = Instant::now();
        if let Err(error) = outputs.segment(utterance) {
            return Err(self.delivery_failed(error, &outputs.delivery));
        }
        let typed_at = Instant::now();
        let held = outputs.delivery.held();
        self.announce(text, spacing, speaker, held);
        // Queued text lands later, on a retry, so it was not typed here.
        if self.streaming && held == Held::Nothing {
            // After the text and its announcement, so neither waits on the log.
            tracing::info!(
                stage = "delivery",
                words = text.split_whitespace().count(),
                elapsed_ms = typed_at.duration_since(self.started_at).as_millis(),
                typing_ms = typed_at.duration_since(typing).as_millis(),
                spoken_to_ms = spoken_to.map(|end| canonical_duration(end).as_millis()),
                "dictation segment typed"
            );
        } else if self.streaming && held == Held::OnPacer {
            tracing::info!(
                stage = "delivery",
                words = text.split_whitespace().count(),
                elapsed_ms = typed_at.duration_since(self.started_at).as_millis(),
                spoken_to_ms = spoken_to.map(|end| canonical_duration(end).as_millis()),
                "dictation segment paced"
            );
        }
        Ok(())
    }

    fn delivery_failed<D: DictationDelivery>(
        &self,
        error: D::Error,
        delivery: &D,
    ) -> DictationError {
        let error = stopped_partway(map_delivery_error(error, self.control), delivery);
        log_delivery_error(self.started_at.elapsed(), error)
    }

    /// Stops listening, then drains without typing, so history keeps
    /// everything said up to here.
    fn give_up(&mut self, error: DictationError) {
        self.control.request_recording_stop();
        self.failure = Some(error);
        if let Some(cleared) = self.ghost.clear() {
            self.events.emit(cleared);
        }
    }

    fn next_due<D: DictationDelivery>(&self, now: Instant, delivery: &D) -> Option<Instant> {
        if let Some(due) = delivery.next_due(now) {
            return Some(due);
        }
        if self.streaming
            && self.failure.is_none()
            && !self.waiting
            && self.ghost.needs_placement()
            && delivery
                .backlog()
                .is_some_and(|backlog| backlog.keep_placement)
        {
            return Some(now + super::cursor::PACER_POLL);
        }
        None
    }

    fn place_ghost_if_ready<D: DictationDelivery>(&mut self, delivery: &D) {
        if self.ghost.needs_placement()
            && !self.waiting
            && !delivery
                .backlog()
                .is_some_and(|backlog| backlog.keep_placement)
        {
            self.show_preview(delivery);
        }
    }

    fn advance<D: DictationDelivery>(&mut self, now: Instant, delivery: &mut D) {
        if !self.streaming || self.failure.is_some() {
            return;
        }
        self.place_ghost_if_ready(delivery);
        let paced = match delivery.advance(now) {
            Ok(paced) => paced,
            Err(error) => {
                let error = self.delivery_failed(error, delivery);
                self.give_up(error);
                return;
            }
        };
        if paced.text.is_empty()
            && self.ghost.is_placed()
            && delivery.placement_revoked()
            && let Some(cleared) = self.ghost.clear()
        {
            self.events.emit(cleared);
        }
        self.progress(paced, delivery.held());
        self.place_ghost_if_ready(delivery);
    }

    fn progress(&mut self, paced: Paced, held: Held) {
        if paced.dropped_mark {
            self.pending_segments = self.pending_segments.saturating_sub(1);
            if let Some(cleared) = self.ghost.clear() {
                self.events.emit(cleared);
            }
        } else if !paced.text.is_empty() || paced.moved {
            if let Some(caret) = &self.caret {
                caret.posted();
            }
            if let Some(ghost) = self.ghost.follow(&paced, &self.preview.text()) {
                self.events.emit(ghost);
            }
        }
        if self.pending_segments != 0 {
            self.report_delivery(held, paced.segments);
        }
    }

    /// Types the mark the last segment owes. A failure is only logged,
    /// unless queued words were still waiting: they can't land then, so the
    /// press fails.
    fn close_last_sentence<D: DictationDelivery, H: DictationHistory>(
        &mut self,
        mark: Option<Sourced>,
        outputs: &mut Outputs<D, H>,
    ) {
        let Some(mark) = mark else {
            return;
        };
        if self.failure.is_some() {
            return;
        }
        let utterance = Utterance {
            spacing: mark.punctuated.spacing,
            ..Utterance::new(&mark.punctuated.text, None, self.heard_to, None)
        };
        #[cfg(feature = "latency-bench")]
        let utterance = utterance.with_piece(self.next_piece(&mark));
        let words_waited = outputs.delivery.held() != Held::Nothing;
        if let Err(error) = outputs.close_sentence(utterance) {
            if words_waited {
                self.failure = Some(self.delivery_failed(error, &outputs.delivery));
                return;
            }
            let error: DictationError = error.into();
            tracing::warn!(
                error = %error_chain(&error),
                "closing period not typed"
            );
            return;
        }
        self.announce(
            &mark.punctuated.text,
            mark.punctuated.spacing,
            None,
            outputs.delivery.held(),
        );
    }

    #[cfg(feature = "latency-bench")]
    fn next_piece(&mut self, typed: &Sourced) -> u64 {
        let piece = self.pieces;
        self.pieces += 1;
        marks::sink(piece, typed.sources(), typed.pairs_per_word());
        piece
    }

    fn announce(&mut self, text: &str, spacing: Spacing, speaker: Option<SpeakerName>, held: Held) {
        if let Some(caption) = &mut self.caption {
            let spaced = Caret::between(&caption.finalized, "").insert_with(text, spacing);
            caption.finalized = caption_suffix(&format!("{}{spaced}", caption.finalized));
            caption.provisional = caption_suffix(&self.preview.text());
            self.events.emit(caption.clone());
        }
        self.events.emit(DictationStage::SegmentTranscribed {
            text: Arc::from(text),
            speaker,
        });
        if self.streaming {
            self.pending_segments += 1;
            self.report_delivery(held, 0);
        }
    }

    fn report_delivery(&mut self, held: Held, paced: usize) {
        match held {
            Held::OnField => {}
            Held::OnPacer => {
                let posted = paced.min(self.pending_segments);
                self.pending_segments -= posted;
                report_posted(self.events, posted);
            }
            Held::OnPerson => {
                if !self.waiting {
                    self.waiting = true;
                    self.events.emit(DictationStage::SegmentQueued);
                    self.ghost.hidden();
                }
            }
            Held::Nothing => {
                self.waiting = false;
                report_posted(self.events, std::mem::take(&mut self.pending_segments));
            }
        }
    }

    /// `typed` is every segment's text, spaced as the cursor typed it. Text
    /// that failed to type counts too, so no word is lost.
    fn finish<D: DictationDelivery, H: DictationHistory>(
        mut self,
        typed: String,
        finished: CorrectedTranscript,
        own_voice: bool,
        outputs: &mut Outputs<D, H>,
    ) -> Result<Dictated, DictationError> {
        if !self.streaming {
            return Ok(Dictated {
                finished,
                own_voice,
                _caret: self.caret.take(),
            });
        }
        let transcript = Transcript::new(typed)
            .map_err(|error| log_transcription_error(error, self.control, self.started_at))?;
        if outputs.delivery.held() == Held::OnPacer && self.failure.is_none() {
            self.preview = Preview::default();
            self.show_preview(&outputs.delivery);
        }
        let utterance = Utterance::anonymous(transcript.as_str());
        if let Some(error) = self.failure {
            outputs.history.completed(utterance);
            return Err(error);
        }
        outputs
            .completed(utterance, &mut |paced, held| self.progress(paced, held))
            .map_err(|error| self.delivery_failed(error, &outputs.delivery))?;
        if self.pending_segments != 0
            && outputs
                .delivery
                .typed()
                .is_some_and(|typed| typed.outcome == TypingOutcome::Inserted)
        {
            self.report_delivery(outputs.delivery.held(), 0);
        }
        tracing::info!(
            stage = "delivery",
            status = "completed",
            elapsed_ms = self.started_at.elapsed().as_millis(),
            "dictation streaming delivery completed"
        );
        Ok(Dictated {
            finished: CorrectedTranscript {
                transcript,
                attachment: Attachment::default(),
            },
            own_voice,
            _caret: None,
        })
    }

    fn provisional<D: DictationDelivery>(&mut self, text: &str, delivery: &D) {
        text.clone_into(&mut self.preview.gate);
        self.show_preview(delivery);
    }

    fn show_preview<D: DictationDelivery>(&mut self, delivery: &D) {
        let preview = self.preview.text();
        let shown = caption_suffix(&preview);
        if let Some(caption) = &mut self.caption
            && caption.provisional != shown
        {
            caption.provisional = Arc::clone(&shown);
            self.events.emit(caption.clone());
        }
        if self.streaming
            && self.failure.is_none()
            && !self.waiting
            && delivery.held() != Held::OnPerson
            && let Some(ghost) = self.ghost.show(
                delivery.backlog(),
                delivery.caret().unwrap_or_default(),
                || delivery.placement(),
                &preview,
            )
        {
            self.events.emit(ghost);
        }
    }
}

const FULL_CONTEXT_MAX_BUDGET: Duration = Duration::from_secs(15);
const PRIMARY_SPEAKER_BUDGET: Duration = Duration::from_secs(3);

#[derive(Debug, thiserror::Error)]
enum BudgetedDecodeError {
    #[error("the whole-recording decode exceeded its {0:?} budget")]
    TimedOut(Duration),
    #[error(transparent)]
    Transcription(#[from] TranscriptionError),
}

fn half_budget(control: &ExecutionControl) -> Deadline {
    control.remaining().map_or_else(Deadline::never, |left| {
        Deadline::after((left / 2).min(FULL_CONTEXT_MAX_BUDGET))
    })
}

fn decode_within<T>(
    control: &Arc<ExecutionControl>,
    deadline: Deadline,
    decode: impl FnOnce(&CancelToken) -> Result<T, TranscriptionError>,
) -> Result<T, BudgetedDecodeError> {
    let press = Arc::clone(control);
    let cancel = CancelToken::from_fn(move || press.should_stop() || deadline.expired());
    match decode(&cancel) {
        Err(TranscriptionError::Cancelled) if deadline.expired() && !control.should_stop() => {
            Err(BudgetedDecodeError::TimedOut(deadline.timeout()))
        }
        result => result.map_err(BudgetedDecodeError::Transcription),
    }
}

fn bounded_cancel(parent: &CancelToken, limit: Duration) -> CancelToken {
    let deadline = Instant::now() + limit;
    let parent = parent.clone();
    CancelToken::from_fn(move || parent.is_cancelled() || Instant::now() >= deadline)
}

fn filter_primary_speaker<V, E: Embedder, G>(
    listening: &mut Listening<V, E, G>,
    whole: &RecordingReader,
    segments: &[TranscriptSegment],
    cancel: &CancelToken,
) -> Option<KeptText> {
    let mut words: Vec<(&str, std::ops::Range<u64>)> = Vec::new();
    for segment in segments {
        let spans = segment.word_spans()?;
        let tokens: Vec<&str> = segment.as_str().split_whitespace().collect();
        if tokens.len() != spans.len() {
            return None;
        }
        for (token, span) in tokens.into_iter().zip(spans.iter().cloned()) {
            words.push((token, span));
        }
    }
    let samples = whole.samples();
    let origin = whole.held_from();
    let quieter = QuieterSpans::find(samples, origin, &words)?;
    if cancel.is_cancelled() {
        return None;
    }
    let diarizer = listening.voices.diarizer()?;
    let kept = quieter.filter(|window| diarizer.embed(window), cancel)?;
    Some(KeptText::from_words(&words, &kept))
}

fn log_transcription_error(
    error: TranscriptionError,
    control: &ExecutionControl,
    stage_started: Instant,
) -> DictationError {
    let stage = match &error {
        TranscriptionError::Capture(_) => "recording",
        TranscriptionError::Model { .. }
        | TranscriptionError::Load { .. }
        | TranscriptionError::Inference { .. }
        | TranscriptionError::UnsupportedLanguage { .. }
        | TranscriptionError::UnsupportedBackend { .. }
        | TranscriptionError::UnsupportedDevice { .. }
        | TranscriptionError::NoNativeStream
        | TranscriptionError::NoDelegatedOperation
        | TranscriptionError::LoadPanicked
        | TranscriptionError::ModelUnavailable
        | TranscriptionError::Cancelled
        | TranscriptionError::NoSpeech
        | TranscriptionError::InvalidSegment
        | TranscriptionError::Processing(_)
        | TranscriptionError::Incomplete(_) => "transcription",
    };
    log_stage_error(
        stage,
        stage_started.elapsed(),
        map_transcription_error(error, control),
    )
}

fn log_budgeted_decode_error(
    error: BudgetedDecodeError,
    control: &ExecutionControl,
    stage_started: Instant,
) -> DictationError {
    match error {
        BudgetedDecodeError::TimedOut(limit) => log_stage_error(
            "transcription",
            stage_started.elapsed(),
            if control.is_cancelled() {
                DictationError::Cancelled
            } else {
                DictationError::TranscriptionTimeout(limit)
            },
        ),
        BudgetedDecodeError::Transcription(error) => {
            log_transcription_error(error, control, stage_started)
        }
    }
}

fn deliver_transcript<D: DictationDelivery, H: DictationHistory>(
    finished: &CorrectedTranscript,
    recording: &RecordingReader,
    control: &ExecutionControl,
    outputs: &mut Outputs<D, H>,
) -> Result<(), DictationError> {
    tracing::info!(stage = "delivery", "dictation stage started");
    let stage_started = Instant::now();
    let mut utterance = Utterance::anonymous(finished.transcript.as_str());
    utterance.spacing.attachment = finished.attachment;
    outputs
        .completed(utterance, &mut |_, _| {})
        .map_err(|error| map_delivery_error(error, control))
        .map_err(|error| log_delivery_error(stage_started.elapsed(), error))?;
    tracing::info!(
        stage = "delivery",
        status = "completed",
        elapsed_ms = stage_started.elapsed().as_millis(),
        after_recording_ms = recording
            .ended_at()
            .map(|ended| ended.elapsed().as_millis()),
        "dictation stage completed"
    );
    #[cfg(feature = "latency-bench")]
    marks::phase_timed(
        marks::Phase::Delivery,
        stage_started.elapsed(),
        recording.ended_at().map(|ended| ended.elapsed()),
    );
    Ok(())
}

/// The voice last announced as speaking, so each change is
/// announced once.
#[derive(Default)]
struct Announced(Option<HeardSpeaker>);

impl Announced {
    /// Announces whose voice the walk last heard, if that changed.
    fn update(&mut self, timeline: &Timeline, events: &DictationEventEmitter) {
        let speaking = timeline.speaking();
        if self.0.is_none() && speaking.is_none() {
            return;
        }
        let voice = match speaking {
            None | Some(Speaker::Pending(_)) => HeardSpeaker::Undecided,
            Some(Speaker::Other(_)) => HeardSpeaker::KeptOut,
            Some(Speaker::Unverified) => HeardSpeaker::Typed(None),
            Some(Speaker::Owner(name)) => HeardSpeaker::Typed(name),
        };
        if self.0.as_ref() != Some(&voice) {
            events.emit(DictationStage::SpeakerChanged(voice.clone()));
            self.0 = Some(voice);
        }
    }
}

/// A tracking failure on a press already cancelled or out of time ends it
/// as cancelled or timed out.
fn hearing_failed(
    error: HearingError,
    control: &ExecutionControl,
    started_at: Instant,
) -> DictationError {
    match error {
        HearingError::Transcription(error) => log_transcription_error(error, control, started_at),
        HearingError::Tracking(error) => check_execution(control)
            .err()
            .unwrap_or_else(|| error.into()),
    }
}

enum CompleteAdmission {
    Filtered(CompleteDecode),
    NeedsCut,
}

fn gate_complete(
    decoded: CompleteDecode,
    timeline: &Timeline,
    from: u64,
) -> Result<CompleteAdmission, DictationError> {
    let mut gate = Gate::new(Admission::OwnerOnly, from);
    for heard in decoded.segments {
        gate.hold(heard);
    }
    let decision = gate.decide(timeline, None);
    match gate.finish() {
        GateOutcome::Complete => {}
        GateOutcome::MixedOnly | GateOutcome::MixedWithReleased => {
            return Ok(CompleteAdmission::NeedsCut);
        }
        GateOutcome::Unresolved => return Err(TranscriptionError::incomplete(None).into()),
    }
    let segments: Vec<Heard> = decision
        .released
        .into_iter()
        .map(|released| released.heard)
        .collect();
    if segments.is_empty() {
        return Err(TranscriptionError::NoSpeech.into());
    }
    Ok(CompleteAdmission::Filtered(CompleteDecode {
        text: KeptText::from_segments(segments.iter().map(|heard| &heard.segment)),
        segments,
        served_by: decoded.served_by,
    }))
}

/// `kept` as a recording of its own. `NoSpeech` when it holds nothing.
fn kept_recording(kept: &[f32]) -> Result<RecordingReader, DictationError> {
    if kept.is_empty() {
        return Err(DictationError::NoSpeech);
    }
    Ok(RecordingReader::from_samples(kept))
}

/// A press's text once hearing has ended.
struct Dictated {
    finished: CorrectedTranscript,
    /// Every word typed was the owner's, judged on the whole recording.
    own_voice: bool,
    /// Keeps Return focus monitoring alive until Complete delivery disarms Return.
    _caret: Option<super::caret::Tracking>,
}

struct StopsRecording<'a>(&'a ExecutionControl);

impl Drop for StopsRecording<'_> {
    fn drop(&mut self) {
        self.0.request_recording_stop();
    }
}

fn check_execution(control: &ExecutionControl) -> Result<(), DictationError> {
    if control.is_cancelled() {
        return Err(DictationError::Cancelled);
    }
    if control.deadline_expired() {
        return Err(DictationError::OverallTimeout(control.overall_timeout()));
    }
    Ok(())
}

fn captured_microphone(source: RecordingSource) -> CapturedMicrophone {
    match source {
        RecordingSource::Device(id) => CapturedMicrophone::Device { id },
        RecordingSource::Pushed => CapturedMicrophone::Pushed,
        RecordingSource::Prerecorded => CapturedMicrophone::Prerecorded,
    }
}

/// The press ends while transcribing, so the recording stage is logged from
/// what the reader saw rather than from when this runs.
fn log_capture_stage(recording: &RecordingReader, stage_started: Instant) {
    let Some(ended_at) = recording.ended_at() else {
        tracing::info!(
            stage = "recording",
            status = "unfinished",
            elapsed_ms = stage_started.elapsed().as_millis(),
            "dictation stage finished"
        );
        return;
    };
    tracing::info!(
        stage = "recording",
        status = "completed",
        elapsed_ms = ended_at.duration_since(stage_started).as_millis(),
        audio_ms = recording.duration().as_millis(),
        "dictation stage completed"
    );
    #[cfg(feature = "latency-bench")]
    marks::phase_timed(
        marks::Phase::Recording,
        ended_at.duration_since(stage_started),
        None,
    );
}

fn log_delivery_error(elapsed: Duration, error: DictationError) -> DictationError {
    log_stage_error("delivery", elapsed, error)
}

fn log_stage_error(
    stage: &'static str,
    elapsed: Duration,
    error: DictationError,
) -> DictationError {
    tracing::info!(
        stage,
        status = error.status(),
        elapsed_ms = elapsed.as_millis(),
        "dictation stage finished"
    );
    error
}

fn without_review(error: DictationError) -> DictationError {
    match error {
        DictationError::TranscriptionIncomplete(incomplete) if incomplete.review().is_some() => {
            DictationError::TranscriptionIncomplete(incomplete.without_review())
        }
        error => error,
    }
}

fn map_transcription_error(
    error: TranscriptionError,
    control: &ExecutionControl,
) -> DictationError {
    if control.is_cancelled() {
        return DictationError::Cancelled;
    }
    match error {
        TranscriptionError::Cancelled if control.deadline_expired() => {
            DictationError::OverallTimeout(control.overall_timeout())
        }
        TranscriptionError::Capture(error) => map_capture_error(error, control),
        error => error.into(),
    }
}

fn map_capture_error(error: CaptureError, control: &ExecutionControl) -> DictationError {
    if control.is_cancelled() {
        return DictationError::Cancelled;
    }
    match DictationError::from(error) {
        error @ DictationError::RecordingTimeout(_) => error,
        _ if control.deadline_expired() => {
            DictationError::OverallTimeout(control.overall_timeout())
        }
        error => error,
    }
}

/// A focus change after text already landed stopped typing partway.
fn stopped_partway<D: DictationDelivery>(error: DictationError, delivery: &D) -> DictationError {
    match error {
        DictationError::DeliveryTargetChanged | DictationError::NoTextField
            if delivery.typed().is_some() =>
        {
            DictationError::DeliveryInterrupted
        }
        error => error,
    }
}

fn map_delivery_error(
    error: impl Into<DictationError>,
    control: &ExecutionControl,
) -> DictationError {
    if control.is_cancelled() {
        return DictationError::Cancelled;
    }
    match error.into() {
        DictationError::Cancelled if control.deadline_expired() => {
            DictationError::OverallTimeout(control.overall_timeout())
        }
        error => error,
    }
}

#[cfg(test)]
mod testing;
#[cfg(test)]
mod tests;
