use std::panic::AssertUnwindSafe;
use std::path::Path;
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
use aria_platform::delivery::{Application, Caret, Destination, Placement};
use aria_primitives::error_chain;
use aria_segmentation::pyannote::Pyannote;
use aria_settings::StreamingSupport;
use aria_speaker::wespeaker::WeSpeaker;

use super::preview::{Ghost, Preview, caption_suffix};
use super::primary_speaker::QuieterSpans;
use super::rewrites::{self, CorrectedTranscript, CorrectionSettings, KeptText};
use super::unvoiced::has_unvoiced_speech;
use super::{
    Backlog, CaptionSnapshot, Delivered, DeliveryMode, DictationError, DictationEventEmitter,
    DictationResult, DictationSettings, DictationStage, Executed, ExecutionControl, HeardSpeaker,
    Held, Paced, PressAudio, PressNames, RecordingId, RecordingOrigin, ReturnOffer, StopMode,
    Transcribed, TranscriptSink, Utterance, VocabularyReadiness,
};
use super::{CapturedMicrophone, Cleanup, Rewrites, meter};

/// Records a press, hears it, and publishes each segment to its sinks.
/// Where the text goes — history, the cursor — is the sinks' business.
/// The parameters follow a press through: capture, VAD, diarization,
/// segmentation, transcription, rewrites, sinks.
pub struct DictationPipeline<C, V, E, G, T, M: Mode, L, S> {
    capture: C,
    /// Hears where anyone spoke and whose voice it was.
    listening: Mutex<Listening<V, E, G>>,
    transcription: Transcription<T, M>,
    rewrites: Rewrites<L>,
    sinks: Mutex<S>,
    caret: super::caret::Feedback,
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

impl<C, T, M: Mode, S> DictationPipeline<C, SileroVad, WeSpeaker, Pyannote, T, M, (), S> {
    /// Hears no speech or voices and changes no text until told to.
    pub fn new(capture: C, transcription: Transcription<T, M>, sinks: S) -> Self {
        Self {
            capture,
            listening: Mutex::new(Listening {
                vad: None,
                voices: Voices::given(None, None),
            }),
            transcription,
            rewrites: Rewrites::new(),
            sinks: Mutex::new(sinks),
            caret: Default::default(),
        }
    }
}

impl<C, V, E, G, T, M: Mode, L, S> DictationPipeline<C, V, E, G, T, M, L, S> {
    /// Types no words from a recording until `vad` hears speech in it, and
    /// gives the tracker where anyone spoke. With `None`, every recording
    /// counts as speech and no voice is tracked.
    pub fn hearing_speech<W: VoiceActivityDetector>(
        self,
        vad: Option<W>,
    ) -> DictationPipeline<C, W, E, G, T, M, L, S> {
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
            sinks: self.sinks,
            caret: self.caret,
        }
    }

    /// Tracks voices with `diarizer` and `segmenter`, so an owner-only
    /// press keeps out the words of other voices.
    pub fn tracking_voices<F, H>(
        self,
        diarizer: Option<Diarizer<F>>,
        segmenter: Option<H>,
    ) -> DictationPipeline<C, V, F, H, T, M, L, S> {
        self.with_voices(Voices::given(diarizer, segmenter))
    }

    /// Like `tracking_voices`, but each model loads on the first owner-only
    /// press that needs it. Owner-only is a live setting, so the build can't
    /// know whether any press will need the models.
    pub fn tracking_voices_on_first_use<F, H>(
        self,
        diarizer: impl FnMut() -> Option<Diarizer<F>> + Send + 'static,
        segmenter: impl FnMut() -> Option<H> + Send + 'static,
    ) -> DictationPipeline<C, V, F, H, T, M, L, S> {
        self.with_voices(Voices {
            diarizer: OnUse::lazy(diarizer),
            segmenter: OnUse::lazy(segmenter),
            enrolled: None,
        })
    }

    fn with_voices<F, H>(self, voices: Voices<F, H>) -> DictationPipeline<C, V, F, H, T, M, L, S> {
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
            sinks: self.sinks,
            caret: self.caret,
        }
    }

    /// Runs `rewrites` on what the gate lets out.
    pub fn rewriting<N: Layer>(
        self,
        rewrites: Rewrites<N>,
    ) -> DictationPipeline<C, V, E, G, T, M, N, S> {
        DictationPipeline {
            capture: self.capture,
            listening: self.listening,
            transcription: self.transcription,
            rewrites,
            sinks: self.sinks,
            caret: self.caret,
        }
    }

    fn listening(&self) -> MutexGuard<'_, Listening<V, E, G>> {
        self.listening
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn sinks(&self) -> MutexGuard<'_, S> {
        self.sinks
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl<C, V, E: Embedder, G, T, M: Mode, L, S> DictationPipeline<C, V, E, G, T, M, L, S> {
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

impl<C, V, E, G, T, M: Mode, L: Layer, S> DictationPipeline<C, V, E, G, T, M, L, S>
where
    V: VoiceActivityDetector,
    E: Embedder,
    G: Segmenter,
    T: Recognizer,
{
    /// Transcribes caller-provided audio with the shared engine and speaker
    /// filter, without publishing it to sinks. The result names `engine`, or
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
                    recording, &timeline, utterances, operation, language, cancel,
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
        Ok((self.rewrites.finish(text, correction, cancel)?, served_by))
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
        timeline: &Timeline,
        utterances: Utterances,
        operation: Operation<'_, T>,
        language: &Language,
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
            if delegated {
                return self.decode_kept(operation, kept, None, start);
            }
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

impl<C, V, E, G, T, M, L: Layer, S> DictationPipeline<C, V, E, G, T, M, L, S>
where
    C: AudioCapture,
    V: VoiceActivityDetector + Send,
    E: Embedder + Send,
    G: Segmenter + Send,
    T: Recognizer,
    M: Mode,
    S: TranscriptSink,
    S::Error: Into<DictationError>,
{
    pub fn execute<N: PressNames>(
        &self,
        settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
        names: &mut N,
    ) -> Result<Executed, DictationError> {
        let captions = settings.route.delivers();
        let remote = control.origin() != RecordingOrigin::Local;
        if captions {
            events.emit(CaptionSnapshot::empty(control.recording_id(), false));
        }
        let mut sinks = self.sinks();
        let result = self.execute_stages(settings, audio, control, events, &mut *sinks, names);
        // Before the sinks finish, which lets go of where the text went.
        let delivered = sinks.delivered();
        let flushed = sinks.dictation_finished(result.as_ref().map(|_| ()));
        report_posted(events, flushed);
        // The person at the keyboard has their own Return key.
        let return_offer = sinks.take_return_offer().filter(|_| remote);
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
        result.map(|result| Executed {
            result,
            return_offer,
            delivered,
        })
    }

    /// Recording and transcription overlap: capture runs on its own thread
    /// while streaming transcription takes chunks as they arrive. Both stages
    /// are therefore logged once transcription returns,
    /// which is the first moment the recording's end is known here.
    fn execute_stages<N: PressNames>(
        &self,
        mut settings: DictationSettings,
        audio: PressAudio,
        control: &Arc<ExecutionControl>,
        events: &DictationEventEmitter,
        sinks: &mut S,
        names: &mut N,
    ) -> Result<DictationResult, DictationError> {
        check_execution(control)?;

        // Only here are the engine and the delivery known, so only here can
        // streaming fall back to Complete, even for a request to stream.
        if StreamingSupport::new(M::INCREMENTAL, S::STREAMS)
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
        // Decoding may release audio as it goes. The sinks get every sample.
        let mut whole = recording.fork_window();
        // Only a transcript delivered whole reaches the model.
        if settings.delivery_mode == DeliveryMode::Complete {
            self.rewrites.prepare(&settings.cleanup);
        }

        // A crash ends as a failure, so what follows a failed press follows
        // it too: history keeps the recording, and the sinks hear the end.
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
                sinks
                    .dictation_started(&settings, control)
                    .map_err(|error| map_sink_error(error, control))
                    .map_err(|error| log_delivery_error(stage_started.elapsed(), error))?;
                tracing::info!(
                    stage = "transcription",
                    audio_ms = recording.duration().as_millis(),
                    "dictation stage started"
                );
                self.hear(
                    &settings,
                    Readers {
                        live: &mut recording,
                        whole: &mut whole,
                    },
                    control,
                    events,
                    sinks,
                    &mut *names,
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
                deliver_transcript(&finished, &recording, control, sinks)?;
            }
            Ok(DictationResult {
                text: finished.transcript.into_text(),
                own_voice,
            })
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
        sinks.set_project(names.project().as_deref());
        let target = sinks.target_application().cloned();
        let typed = result
            .is_ok()
            .then(|| sinks.typed_application())
            .flatten()
            .map(|app| match &target {
                Some(target) if target == app => std::borrow::Cow::Borrowed(target),
                _ => std::borrow::Cow::Owned(app.clone()),
            });
        if let Some(target) = &target {
            sinks.set_application(target);
        }
        if let Some(typed) = typed {
            sinks.typed_into(&typed);
        }
        sinks.recording_finished(&mut whole, result.as_ref().map(|_| ()));
        if let Ok(transcript) = &result {
            control.announce_terminal_stage(
                DictationStage::delivered(sinks.delivered(), &transcript.text),
                events,
            );
        }
        result.map_err(without_review)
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
        sinks: &mut S,
        names: &mut N,
    ) -> Result<Dictated, DictationError> {
        let destination = sinks.destination();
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
        let mut applied_favored = names.favored();
        self.transcription
            .favor(&applied_favored, &cancel)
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
            sinks.served_by(engine);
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
        let names = Names::new(names, control.recording_id(), events);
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
                applied_favored,
                published,
                sinks,
                &cancel,
                |timeline| announced.update(timeline, events),
            );
        }
        let previews = (published.delivery.caption.is_some() || published.delivery.streaming)
            && M::INCREMENTAL;
        let mut phrases = crate::hearing::PhraseReader::new(&board);
        let mut deliver = |published: &mut Published<'_, N>, sinks: &mut S, released: Released| {
            let Released { heard, speaker, .. } = released;
            phrases.for_each(heard, |heard, after_pause| {
                if after_pause {
                    check_cancelled(&cancel).map_err(started)?;
                    published.publish_after_pause(Pause::Heard, Instant::now(), sinks)?;
                }
                let typed = self
                    .rewritten(&heard, published, settings, &cancel)
                    .map_err(started)?;
                let speaker = speaker.as_ref().and_then(Label::enrolled).cloned();
                published.publish(heard, typed, speaker, sinks)
            })
        };
        let failed = |error| hearing_failed(error, control, started_at);
        let mut released_segments: Vec<TranscriptSegment> = Vec::new();
        let mut act = |event: Event,
                       published: &mut Published<'_, N>,
                       sinks: &mut S|
         -> Result<(), DictationError> {
            match event {
                Event::Timeline(timeline) => announced.update(&timeline, events),
                Event::Preview(shown) => published.delivery.provisional(&shown, sinks),
                Event::Idle => {}
                Event::Released(released) => {
                    if !streaming {
                        released_segments.push(released.heard.segment.clone());
                    }
                    deliver(published, sinks, released)?;
                }
            }
            published.ends.names.announce();
            published.delivery.advance(Instant::now(), sinks);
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
                .next_until(published.delivery.next_due(Instant::now(), sinks))
                .map_err(failed)?
            {
                if M::INCREMENTAL {
                    let next_favored = published.ends.names.press.favored();
                    if next_favored != applied_favored {
                        self.transcription
                            .favor(&next_favored, &cancel)
                            .map_err(started)?;
                        applied_favored = next_favored;
                    }
                }
                act(event, &mut published, sinks)?;
                published.publish_after_pause(hearing.pause(), Instant::now(), sinks)?;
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
                act(event, &mut published, sinks)?;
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
            let favored = Some(published.ends.names.press.favored())
                .filter(|newest| *newest != applied_favored);
            let kept = match preview {
                Err(TranscriptionError::NoSpeech) => {
                    if !has_unvoiced_speech(whole.samples()) {
                        return Err(started(TranscriptionError::NoSpeech));
                    }
                    self.recover_unvoiced(whole, settings, favored, control)
                        .map_err(|error| log_budgeted_decode_error(error, control, started_at))?
                        .into()
                }
                preview => {
                    let streamed = preview.map(|text| (text, released_segments));
                    let (transcript, segments) =
                        match self.with_full_context(whole, settings, favored, control) {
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
            let finished = self
                .rewrites
                .finish(
                    kept,
                    settings.correction(Some(published.ends.vocabulary())),
                    &cancel,
                )
                .map_err(started)?;
            Ok((finished, false))
        });
        match completion {
            Ok((finished, own_voice)) => published.finish(finished, own_voice, sinks),
            Err(error) => Err(published.interrupted(error, sinks)),
        }
    }

    fn with_full_context(
        &self,
        whole: &mut RecordingReader,
        settings: &DictationSettings,
        favored: Option<FavoredWords>,
        control: &Arc<ExecutionControl>,
    ) -> Result<Option<(Transcript, Vec<TranscriptSegment>)>, BudgetedDecodeError> {
        decode_within(control, half_budget(control), |cancel| {
            let Some(mut operation) = self
                .transcription
                .start_full_context(&settings.stt_language, cancel)?
            else {
                return Ok(None);
            };
            if let Some(favored) = favored {
                self.transcription.favor(&favored, cancel)?;
            }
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
        favored: Option<FavoredWords>,
        control: &Arc<ExecutionControl>,
    ) -> Result<Transcript, BudgetedDecodeError> {
        decode_within(control, half_budget(control), |cancel| {
            let mut operation = self
                .transcription
                .start_whole(&settings.stt_language, cancel)?;
            if let Some(favored) = favored {
                self.transcription.favor(&favored, cancel)?;
            }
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
        applied_favored: FavoredWords,
        mut published: Published<'_, N>,
        sinks: &mut S,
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
        let next_favored = published.ends.names.press.favored();
        if next_favored != applied_favored {
            self.transcription
                .favor(&next_favored, cancel)
                .map_err(started)?;
        }
        let decoded = self
            .filtered_complete(
                recording,
                &timeline,
                utterances,
                operation,
                &settings.stt_language,
                cancel,
            )
            .map_err(|error| match error {
                DictationError::Transcription(error) => started(error),
                error => check_execution(control).err().unwrap_or(error),
            })?;
        let finished = self
            .rewrites
            .finish(
                decoded.text,
                settings.correction(Some(published.ends.vocabulary())),
                cancel,
            )
            .map_err(started)?;
        if let Some(engine) = decoded.served_by {
            sinks.served_by(engine);
        }
        for heard in decoded.segments {
            // Untimed text came from the admitted audio alone, so it
            // is the owner's whole or not at all.
            let speaker = match &heard.span {
                Some(span) => timeline.speaker(span),
                None => timeline.owner_name(),
            }
            .cloned();
            let typed = self
                .rewritten(&heard, &mut published, settings, cancel)
                .map_err(started)?;
            published.publish(heard, typed, speaker, sinks)?;
        }
        published.finish(finished, timeline.admitted_is_owner(), sinks)
    }

    /// What one released segment types now: its fillers dropped, the words
    /// more speech may still change held back, and the rest corrected after
    /// what the press typed before it.
    fn rewritten<N: PressNames>(
        &self,
        heard: &Heard,
        published: &mut Published<'_, N>,
        settings: &DictationSettings,
        cancel: &CancelToken,
    ) -> Result<Option<Sourced>, TranscriptionError> {
        let mut text = heard.segment.as_str().to_owned();
        self.rewrites.drop_hesitations(
            &mut text,
            &settings.cleanup,
            &settings.stt_language,
            cancel,
        )?;
        // Nothing fails after this check: the words `push` takes back would
        // be lost.
        check_cancelled(cancel)?;
        Ok(published.ends.push(&heard.segment, &text))
    }
}

/// What a stream holds back at each segment's end, the closing mark and
/// words the next segment may still change, with when it began to hold
/// them.
struct SegmentEnds<'a, N> {
    corrector: SegmentCorrector<'a>,
    names: Names<'a, N>,
    /// When a segment last left words deferred, so a pause is noticed.
    deferred_since: Option<Instant>,
}

/// A press's names, read before each correction, and the readiness last
/// announced for them. Text already typed keeps the names it typed with.
struct Names<'a, N> {
    press: &'a mut N,
    current: Option<Arc<VocabularyMatcher>>,
    recording: RecordingId,
    events: &'a DictationEventEmitter,
    announced: Option<VocabularyReadiness>,
}

impl<'a, N: PressNames> Names<'a, N> {
    fn new(press: &'a mut N, recording: RecordingId, events: &'a DictationEventEmitter) -> Self {
        Self {
            press,
            current: None,
            recording,
            events,
            announced: None,
        }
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

impl<'a, N: PressNames> SegmentEnds<'a, N> {
    fn new(corrector: SegmentCorrector<'a>, names: Names<'a, N>) -> Self {
        Self {
            corrector,
            names,
            deferred_since: None,
        }
    }

    fn vocabulary(&mut self) -> &VocabularyMatcher {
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
        }
        self.names.current.insert(next)
    }

    fn push(&mut self, segment: &TranscriptSegment, text: &str) -> Option<Sourced> {
        self.vocabulary();
        let typed = self.corrector.push_sourced(segment, text);
        self.deferred_since = self.corrector.is_holding().then(Instant::now);
        typed
    }

    /// Releases deferred words after a pause. "cd forward slash" keeps
    /// waiting for its next word, and its wait starts over.
    fn release_paused(&mut self) -> Option<Sourced> {
        if self.corrector.is_holding() {
            self.vocabulary();
        }
        let released = self.corrector.release_paused_sourced();
        self.deferred_since = self.corrector.is_holding().then(Instant::now);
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
        self.vocabulary();
        self.corrector.finish_sourced()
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
struct Published<'a, N> {
    ends: SegmentEnds<'a, N>,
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

impl<'a, N: PressNames> Published<'a, N> {
    fn new(
        settings: &DictationSettings,
        names: Names<'a, N>,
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
        // The corrector drops repeats, since a stream can split one across
        // two segments.
        let corrector = if settings.cleanup.drops_fillers() {
            corrector.without_repeats()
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

    /// Publishes what `heard` let through: `typed` may open with words deferred
    /// from an earlier segment and leave out its own last ones. `speaker` is
    /// the enrolled voice of the press so far, which clients show; the
    /// segment's own label is what history keeps.
    fn publish<S>(
        &mut self,
        heard: Heard,
        typed: Option<Sourced>,
        speaker: Option<SpeakerName>,
        sinks: &mut S,
    ) -> Result<(), DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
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
                        sinks,
                    )
                    .or_else(|error| self.delivery.undelivered(error))
            }
        };
        self.delivery.show_preview(sinks);
        typed
    }

    /// With no audio to judge, deferred words wait [`DEFERRED_WAIT`] by `now`.
    /// Complete delivery holds them to the end of the press.
    fn publish_after_pause<S>(
        &mut self,
        pause: Pause,
        now: Instant,
        sinks: &mut S,
    ) -> Result<(), DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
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
        let published = self.delivery.publish_deferred(deferred, sinks);
        self.delivery.show_preview(sinks);
        published
    }

    fn interrupted<S>(mut self, error: DictationError, sinks: &mut S) -> DictationError
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        // After a failed delivery the drain can skip entire segments. Its
        // ending no longer belongs next to the prefix the sinks received.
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
                .publish_deferred(self.ends.finish().words, sinks);
            self.delivery.show_preview(sinks);
            held
        } else {
            self.publish_ends(sinks).map(drop)
        };
        if let Err(failure) = published {
            tracing::warn!(%failure, "failed to publish deferred words after a failed press");
        }
        error
    }

    fn publish_ends<S>(self, sinks: &mut S) -> Result<String, DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        let Self { ends, mut delivery } = self;
        delivery.publish_ends(ends, sinks)
    }

    fn finish<S>(
        self,
        finished: CorrectedTranscript,
        own_voice: bool,
        sinks: &mut S,
    ) -> Result<Dictated, DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        let Self { ends, mut delivery } = self;
        let typed = delivery.publish_ends(ends, sinks)?;
        delivery.finish(typed, finished, own_voice, sinks)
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
    fn publish_deferred<S>(
        &mut self,
        held: Option<Sourced>,
        sinks: &mut S,
    ) -> Result<(), DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        let Some(held) = held else {
            return Ok(());
        };
        // Deferred words close the last segment, so they end where it was heard to.
        self.type_text(&held, self.heard_to, None, Some(self.heard_to), None, sinks)
            .or_else(|error| self.undelivered(error))
    }

    /// Publishes what the last segment still owes once nothing follows: its
    /// deferred words, then its closing mark. Returns everything the press
    /// typed. A cancelled press owes nothing.
    fn publish_ends<N: PressNames, S>(
        &mut self,
        ends: SegmentEnds<'_, N>,
        sinks: &mut S,
    ) -> Result<String, DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        if self.control.is_cancelled() {
            return Ok(ends.text().to_owned());
        }
        let end = ends.finish();
        self.preview = Preview::default();
        let held = self.publish_deferred(end.words, sinks);
        self.close_last_sentence(end.mark, sinks);
        self.show_preview(sinks);
        held.map(|()| end.text)
    }

    /// Types `typed` at `at`. The error is a delivery that failed, already
    /// logged.
    fn type_text<S>(
        &mut self,
        typed: &Sourced,
        at: u64,
        span: Option<std::ops::Range<u64>>,
        spoken_to: Option<u64>,
        speaker: Option<SpeakerName>,
        sinks: &mut S,
    ) -> Result<(), DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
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
        if let Err(error) = sinks.segment(utterance) {
            let error = stopped_partway(map_sink_error(error, self.control), sinks);
            return Err(log_delivery_error(self.started_at.elapsed(), error));
        }
        let typed_at = Instant::now();
        let held = sinks.held();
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

    /// Stops listening, then drains without typing, so history keeps
    /// everything said up to here.
    fn give_up(&mut self, error: DictationError) {
        self.control.request_recording_stop();
        self.failure = Some(error);
        if let Some(cleared) = self.ghost.clear() {
            self.events.emit(cleared);
        }
    }

    fn next_due<S: TranscriptSink>(&self, now: Instant, sinks: &S) -> Option<Instant> {
        if let Some(due) = sinks.next_due(now) {
            return Some(due);
        }
        if self.streaming
            && self.failure.is_none()
            && !self.waiting
            && self.ghost.needs_placement()
            && sinks
                .backlog()
                .is_some_and(|backlog| backlog.keep_placement)
        {
            return Some(now + super::cursor::PACER_POLL);
        }
        None
    }

    fn place_ghost_if_ready<S: TranscriptSink>(&mut self, sinks: &S) {
        if self.ghost.needs_placement()
            && !self.waiting
            && !sinks
                .backlog()
                .is_some_and(|backlog| backlog.keep_placement)
        {
            self.show_preview(sinks);
        }
    }

    fn advance<S>(&mut self, now: Instant, sinks: &mut S)
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        if !self.streaming || self.failure.is_some() {
            return;
        }
        self.place_ghost_if_ready(sinks);
        let paced = match sinks.advance(now) {
            Ok(paced) => paced,
            Err(error) => {
                let error = stopped_partway(map_sink_error(error, self.control), sinks);
                self.give_up(log_delivery_error(self.started_at.elapsed(), error));
                return;
            }
        };
        if paced.text.is_empty()
            && self.ghost.is_placed()
            && sinks.placement_revoked()
            && let Some(cleared) = self.ghost.clear()
        {
            self.events.emit(cleared);
        }
        self.progress(paced, sinks.held());
        self.place_ghost_if_ready(sinks);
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
    fn close_last_sentence<S>(&mut self, mark: Option<Sourced>, sinks: &mut S)
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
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
        let words_waited = sinks.held() != Held::Nothing;
        if let Err(error) = sinks.close_sentence(utterance) {
            if words_waited {
                let error = stopped_partway(map_sink_error(error, self.control), sinks);
                self.failure = Some(log_delivery_error(self.started_at.elapsed(), error));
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
            sinks.held(),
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
    fn finish<S>(
        mut self,
        typed: String,
        finished: CorrectedTranscript,
        own_voice: bool,
        sinks: &mut S,
    ) -> Result<Dictated, DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        if !self.streaming {
            return Ok(Dictated {
                finished,
                own_voice,
                _caret: self.caret.take(),
            });
        }
        let transcript = Transcript::new(typed)
            .map_err(|error| log_transcription_error(error, self.control, self.started_at))?;
        if sinks.held() == Held::OnPacer && self.failure.is_none() {
            self.preview = Preview::default();
            self.show_preview(sinks);
        }
        let completed = sinks.completed_with(
            Utterance::anonymous(transcript.as_str()),
            &mut |paced, held| self.progress(paced, held),
        );
        if let Some(error) = self.failure {
            if let Err(error) = completed {
                let error: DictationError = error.into();
                tracing::warn!(
                    error = %error_chain(&error),
                    "completion not published after a failed segment"
                );
            }
            return Err(error);
        }
        completed.map_err(|error| {
            log_delivery_error(
                self.started_at.elapsed(),
                stopped_partway(map_sink_error(error, self.control), sinks),
            )
        })?;
        if self.pending_segments != 0
            && sinks
                .delivered()
                .is_some_and(|delivery| delivery.outcome == super::DeliveryOutcome::Inserted)
        {
            self.report_delivery(sinks.held(), 0);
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

    fn provisional<S: TranscriptSink>(&mut self, text: &str, sinks: &S) {
        text.clone_into(&mut self.preview.gate);
        self.show_preview(sinks);
    }

    fn show_preview<S: TranscriptSink>(&mut self, sinks: &S) {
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
            && sinks.held() != Held::OnPerson
            && let Some(ghost) = self.ghost.show(
                sinks.backlog(),
                sinks.caret().unwrap_or_default(),
                || sinks.placement(),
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

/// Complete delivery: the whole transcript reaches the sinks at once, history
/// first, so a cursor that then refuses it cannot lose the utterance.
fn deliver_transcript<S>(
    finished: &CorrectedTranscript,
    recording: &RecordingReader,
    control: &ExecutionControl,
    sinks: &mut S,
) -> Result<(), DictationError>
where
    S: TranscriptSink,
    S::Error: Into<DictationError>,
{
    tracing::info!(stage = "delivery", "dictation stage started");
    let stage_started = Instant::now();
    let mut utterance = Utterance::anonymous(finished.transcript.as_str());
    utterance.spacing.attachment = finished.attachment;
    sinks
        .completed(utterance)
        .map_err(|error| map_sink_error(error, control))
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

/// Two sinks in order. A failure in the first hides that call from the
/// second, so history is written before the cursor moves.
impl<A, B> TranscriptSink for (A, B)
where
    A: TranscriptSink,
    B: TranscriptSink,
    A::Error: Into<DictationError>,
    B::Error: Into<DictationError>,
{
    type Error = DictationError;
    const STREAMS: bool = A::STREAMS && B::STREAMS;

    fn dictation_started(
        &mut self,
        settings: &DictationSettings,
        control: &Arc<ExecutionControl>,
    ) -> Result<(), DictationError> {
        self.0
            .dictation_started(settings, control)
            .map_err(Into::into)?;
        self.1
            .dictation_started(settings, control)
            .map_err(Into::into)
    }

    fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), DictationError> {
        self.0.segment(utterance.clone()).map_err(Into::into)?;
        self.1.segment(utterance).map_err(Into::into)
    }

    fn close_sentence(&mut self, mark: Utterance<'_>) -> Result<(), DictationError> {
        self.0.close_sentence(mark.clone()).map_err(Into::into)?;
        self.1.close_sentence(mark).map_err(Into::into)
    }

    fn completed(&mut self, utterance: Utterance<'_>) -> Result<(), DictationError> {
        self.completed_with(utterance, &mut |_, _| {})
    }

    fn completed_with(
        &mut self,
        utterance: Utterance<'_>,
        posted: &mut impl FnMut(Paced, Held),
    ) -> Result<(), DictationError> {
        self.0
            .completed_with(utterance.clone(), posted)
            .map_err(Into::into)?;
        self.1.completed_with(utterance, posted).map_err(Into::into)
    }

    fn served_by(&mut self, engine: &'static str) {
        self.0.served_by(engine);
        self.1.served_by(engine);
    }

    fn delivered(&self) -> Option<Delivered> {
        self.0.delivered().or(self.1.delivered())
    }

    fn held(&self) -> Held {
        self.0.held().max(self.1.held())
    }

    fn advance(&mut self, now: Instant) -> Result<Paced, DictationError> {
        let first = self.0.advance(now).map_err(Into::into)?;
        let second = self.1.advance(now).map_err(Into::into)?;
        // Only a cursor types, so at most one of them paced anything.
        Ok(if first == Paced::default() {
            second
        } else {
            first
        })
    }

    fn next_due(&self, now: Instant) -> Option<Instant> {
        match (self.0.next_due(now), self.1.next_due(now)) {
            (Some(first), Some(second)) => Some(first.min(second)),
            (first, second) => first.or(second),
        }
    }

    fn backlog(&self) -> Option<Backlog> {
        self.0.backlog().or_else(|| self.1.backlog())
    }

    fn placement_revoked(&self) -> bool {
        self.0.placement_revoked() || self.1.placement_revoked()
    }

    fn caret(&self) -> Option<Caret> {
        self.0.caret().or_else(|| self.1.caret())
    }

    fn placement(&self) -> Option<Placement> {
        self.0.placement().or_else(|| self.1.placement())
    }

    fn destination(&self) -> Option<Destination> {
        self.0.destination().or_else(|| self.1.destination())
    }

    fn set_project(&mut self, project: Option<&Path>) {
        self.0.set_project(project);
        self.1.set_project(project);
    }

    fn target_application(&self) -> Option<&Application> {
        self.0
            .target_application()
            .or_else(|| self.1.target_application())
    }

    fn set_application(&mut self, application: &Application) {
        self.0.set_application(application);
        self.1.set_application(application);
    }

    fn typed_application(&self) -> Option<&Application> {
        self.0
            .typed_application()
            .or_else(|| self.1.typed_application())
    }

    fn typed_into(&mut self, application: &Application) {
        self.0.typed_into(application);
        self.1.typed_into(application);
    }

    fn dictation_finished(&mut self, result: Result<(), &DictationError>) -> usize {
        let first = self.0.dictation_finished(result);
        first.max(self.1.dictation_finished(result))
    }

    fn take_return_offer(&mut self) -> Option<ReturnOffer> {
        let first = self.0.take_return_offer();
        let second = self.1.take_return_offer();
        first.or(second)
    }

    fn recording_finished(
        &mut self,
        recording: &mut RecordingReader,
        result: Result<(), &DictationError>,
    ) {
        self.0.recording_finished(recording, result);
        self.1.recording_finished(recording, result);
    }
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
    match error {
        CaptureError::DeadlineExceeded(timeout) => DictationError::RecordingTimeout(timeout),
        _error if control.deadline_expired() => {
            DictationError::OverallTimeout(control.overall_timeout())
        }
        error => error.into(),
    }
}

/// A focus change after text already landed stopped typing partway.
fn stopped_partway<S: TranscriptSink>(error: DictationError, sinks: &S) -> DictationError {
    match error {
        DictationError::DeliveryTargetChanged | DictationError::NoTextField
            if sinks.delivered().is_some() =>
        {
            DictationError::DeliveryInterrupted
        }
        error => error,
    }
}

/// A cancelled press reports the cancel, whatever a sink said; a sink that
/// gave up on the deadline reports the timeout.
fn map_sink_error(error: impl Into<DictationError>, control: &ExecutionControl) -> DictationError {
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
mod tests {
    use aria_kit::transcription::{ClosingMark, HeardBoundary, MarkedWord};

    use super::*;
    use crate::dictation::FixedNames;
    use crate::dictation::cursor::QUEUE_RETRY;
    use crate::dictation::testing::FinalLayer;
    use crate::dictation::testing::{
        CallLog, FieldWithText, Hypotheses, Loud, Operations, PLACED, PacedDelivery,
        PlacedDelivery, RecordingDelivery, RecordingSink, settings, timed,
    };
    use crate::dictation::{Cursor, GhostSnapshot, RecordingId};
    use crate::speaker::testing::{OWN, Voice, diarizer, tracker};
    use crate::stt::{
        Cadence, ChunkStream, Emitted, Hypothesis, Language, Stream, Streaming, Transcription,
        WindowOpening,
    };
    use aria_kit::audio::{Inputs, PushedFeed, RecordingIssue, Source};
    use aria_kit::audio::{
        Recording, RecordingWriter, ReplayPace, WavReplayCapture, canonical_fixture, fixture_of,
        recording_with_gap,
    };
    use aria_kit::cancel::CancelToken;
    use aria_kit::speaker::Embedder;
    use aria_kit::speaker::LevelSegmenter;
    use aria_kit::speaker::{Diarizer, SpeakerError};
    use aria_platform::delivery::{DeliveryError, DeliveryOutcome, OutputMode, TextDelivery};
    use aria_settings::rpc::RpcErrorCode;
    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    struct Answering(&'static str);

    struct Parts(&'static [&'static str]);

    impl Recognizer for Parts {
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
            panic!("native stream expected")
        }

        fn open_stream(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
            struct Chunks(std::iter::Copied<std::slice::Iter<'static, &'static str>>);
            impl ChunkStream for Chunks {
                fn chunk_samples(&self) -> usize {
                    16_000
                }
                fn feed(&mut self, _: &[f32]) -> Result<Emitted, TranscriptionError> {
                    Ok(Emitted {
                        words: Hypothesis::new(self.0.next().unwrap_or("")),
                        joins_previous: false,
                    })
                }
            }
            Ok(Some(Box::new(Chunks(self.0.iter().copied()))))
        }
    }

    /// Answers "hello" to any audio at all, and nothing to none.
    struct Echoing;

    impl Recognizer for Echoing {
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
            Ok(Hypothesis::new(if samples.is_empty() {
                ""
            } else {
                "hello"
            }))
        }
    }

    impl Recognizer for Answering {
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
            Ok(Hypothesis::new(self.0))
        }

        fn open_stream(
            &self,
            _language: &Language,
            _cancel: &CancelToken,
        ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
            Ok(Some(Box::new(Self(self.0))))
        }
    }

    impl ChunkStream for Answering {
        fn chunk_samples(&self) -> usize {
            16_000
        }

        fn feed(&mut self, _chunk: &[f32]) -> Result<Emitted, TranscriptionError> {
            Ok(Emitted {
                words: Hypothesis::new(std::mem::take(&mut self.0)),
                joins_previous: false,
            })
        }
    }

    struct UnreachableSink;

    impl TranscriptSink for UnreachableSink {
        type Error = DictationError;

        fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
            panic!("whole transcription cannot publish after rejection");
        }

        fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
            panic!("whole transcription cannot publish after rejection");
        }
    }

    fn capture() -> (tempfile::TempDir, WavReplayCapture) {
        replay(canonical_fixture)
    }

    /// Enough audio for the tracker to judge a voice: 4 s.
    fn judged_capture() -> (tempfile::TempDir, WavReplayCapture) {
        replay(|directory| fixture_of(directory, 64_000))
    }

    fn replay(
        fixture: impl FnOnce(&std::path::Path) -> std::path::PathBuf,
    ) -> (tempfile::TempDir, WavReplayCapture) {
        let directory = tempfile::tempdir().expect("test directory is created");
        let fixture = fixture(directory.path());
        let capture =
            WavReplayCapture::new(Duration::from_secs(10), &fixture, ReplayPace::Immediate)
                .expect("fixture is replayable");
        (directory, capture)
    }

    const OTHER: [f32; 2] = [0.0, 1.0];

    /// A pipeline whose speech gate hears any sound, tracking voices with
    /// `diarizer` and a level segmenter.
    fn filtered_pipeline<C, E, T, M: Mode, S>(
        capture: C,
        diarizer: Diarizer<E>,
        transcription: Transcription<T, M>,
        sinks: S,
    ) -> DictationPipeline<C, Loud, E, LevelSegmenter, T, M, (), S> {
        DictationPipeline::new(capture, transcription, sinks)
            .hearing_speech(Some(Loud))
            .tracking_voices(Some(diarizer), Some(LevelSegmenter))
    }

    fn lazily_filtered_pipeline<C, F: Embedder, H, T, M: Mode, S>(
        capture: C,
        diarizer: impl FnMut() -> Option<Diarizer<F>> + Send + 'static,
        segmenter: impl FnMut() -> Option<H> + Send + 'static,
        transcription: Transcription<T, M>,
        sinks: S,
    ) -> DictationPipeline<C, Loud, F, H, T, M, (), S> {
        DictationPipeline::new(capture, transcription, sinks)
            .hearing_speech(Some(Loud))
            .tracking_voices_on_first_use(diarizer, segmenter)
    }

    /// A case name, and models an owner-only press cannot run with.
    type UnavailableFilter = (
        &'static str,
        Option<Loud>,
        Option<Diarizer<Voice>>,
        Option<LevelSegmenter>,
    );

    fn unavailable_filters() -> [UnavailableFilter; 4] {
        let guest =
            aria_kit::speaker::enrolled_voice("sam", crate::speaker::Role::Guest, OWN.to_vec());
        [
            (
                "no speech detector",
                None,
                Some(diarizer(Voice(OWN))),
                Some(LevelSegmenter),
            ),
            ("no diarizer", Some(Loud), None, Some(LevelSegmenter)),
            (
                "guest profile only",
                Some(Loud),
                Some(Diarizer::new(Voice(OWN), vec![guest])),
                Some(LevelSegmenter),
            ),
            (
                "owner without segmentation",
                Some(Loud),
                Some(diarizer(Voice(OWN))),
                None,
            ),
        ]
    }

    fn with_cleanup(
        mut settings: DictationSettings,
        cleanup: bool,
        backtrack: bool,
    ) -> DictationSettings {
        settings.cleanup = Cleanup {
            enabled: cleanup,
            fillers: true,
            backtrack,
            llm: true,
            target: None,
        };
        settings
    }

    fn own_voice_only(mut settings: DictationSettings) -> DictationSettings {
        settings.own_voice_only = true;
        settings
    }

    fn caption_events() -> (
        DictationEventEmitter,
        std::sync::mpsc::Receiver<CaptionSnapshot>,
    ) {
        let (send, receive) = std::sync::mpsc::channel();
        // Unbounded and on the emitting thread: the daemon's subscription
        // drops events once 16 wait, and a slow run fills that with levels.
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let super::super::DictationEvent::Caption(caption) = event {
                let _ = send.send(caption);
            }
        });
        (events, receive)
    }

    fn stage_events() -> (
        DictationEventEmitter,
        std::sync::mpsc::Receiver<DictationStage>,
    ) {
        let (send, receive) = std::sync::mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let super::super::DictationEvent::Stage(stage) = event {
                let _ = send.send(stage);
            }
        });
        (events, receive)
    }

    impl<C, V, E, G, T, M: Mode, L: Layer, S> DictationPipeline<C, V, E, G, T, M, L, S>
    where
        V: VoiceActivityDetector,
        E: Embedder,
        G: Segmenter,
        T: Recognizer,
    {
        /// Transcribes `recording` in automatic language, with no vocabulary
        /// and no cleanup.
        fn transcribed(
            &self,
            recording: &mut RecordingReader,
            own_voice_only: bool,
            cancel: &CancelToken,
        ) -> Result<Transcribed, DictationError> {
            self.transcribe(
                recording,
                &Language::Automatic,
                own_voice_only,
                None,
                &FavoredWords::default(),
                &Cleanup::default(),
                "test",
                cancel,
            )
        }
    }

    impl<C, V, E, G, T, M, L, S> DictationPipeline<C, V, E, G, T, M, L, S>
    where
        C: AudioCapture,
        V: VoiceActivityDetector + Send,
        E: Embedder + Send,
        G: Segmenter + Send,
        T: Recognizer,
        M: Mode,
        S: TranscriptSink,
        S::Error: Into<DictationError>,
        L: Layer,
    {
        /// One manual-stop press that nothing observes or corrects.
        fn run(&self, settings: DictationSettings) -> Result<DictationResult, DictationError> {
            self.run_observed(settings, &DictationEventEmitter::unsubscribed())
        }

        fn run_observed(
            &self,
            settings: DictationSettings,
            events: &DictationEventEmitter,
        ) -> Result<DictationResult, DictationError> {
            self.execute(
                settings,
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                events,
                &mut FixedNames(Arc::default()),
            )
            .map(|executed| executed.result)
        }
    }

    /// What is heard in a short loud recording when the engine answers
    /// `text`.
    fn heard(text: &'static str) -> Heard {
        let transcription = Transcription::complete(Answering(text));
        let mut operation = transcription.start(&Language::Automatic).unwrap();
        let mut recording = RecordingReader::from_samples(&[0.5; 1600]);
        aria_kit::transcription::next_heard(&mut operation, &mut recording)
            .unwrap()
            .unwrap()
    }

    struct CapturedLogs {
        lines: Arc<Mutex<Vec<u8>>>,
        _subscriber: tracing::subscriber::DefaultGuard,
        // With one dispatch, the first thread to reach a callsite caches its
        // interest for all. A second keeps tracing asking each one.
        _second: tracing::Dispatch,
    }

    #[derive(Clone)]
    struct LogWriter(Arc<Mutex<Vec<u8>>>);

    impl std::io::Write for LogWriter {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0.lock().unwrap().extend_from_slice(bytes);
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    impl CapturedLogs {
        fn start(max: tracing::Level) -> Self {
            let lines = Arc::new(Mutex::new(Vec::new()));
            let writer = LogWriter(Arc::clone(&lines));
            let subscriber = tracing_subscriber::fmt()
                .without_time()
                .with_ansi(false)
                .with_max_level(max)
                .with_writer(move || writer.clone())
                .finish();
            Self {
                lines,
                _subscriber: tracing::subscriber::set_default(subscriber),
                _second: tracing::Dispatch::new(tracing::subscriber::NoSubscriber::default()),
            }
        }

        fn text(&self) -> String {
            String::from_utf8(self.lines.lock().unwrap().clone()).unwrap()
        }
    }

    /// Joins every `deliver:` entry into what the focused field ends up holding.
    fn delivered(log: &[String]) -> String {
        log.iter()
            .filter_map(|entry| entry.strip_prefix("deliver:"))
            .collect()
    }

    const SPEECH: &[f32] = &[0.5; 8000];

    type Writer = Arc<Mutex<Option<RecordingWriter>>>;

    /// A live recording that starts with `opening`. [`Scripted`] pushes the rest.
    struct Live {
        writer: Writer,
        opening: &'static [f32],
    }

    fn live_capture(opening: &'static [f32]) -> (Live, Writer) {
        let writer = Writer::default();
        let capture = Live {
            writer: Arc::clone(&writer),
            opening,
        };
        (capture, writer)
    }

    impl AudioCapture for Live {
        fn start(
            &self,
            _mode: RecordingMode,
            _source: Source,
            _stop: StopSignal,
        ) -> Result<RecordingReader, CaptureError> {
            let (recording, mut push) = Recording::open();
            push.push(self.opening);
            *self.writer.lock().unwrap() = Some(push);
            Ok(recording)
        }
    }

    /// Decode `n` pushes `steps[n].0` into the live recording and answers
    /// `steps[n].1`. Past the script it ends the recording and answers
    /// `last`, so how many decodes a press takes is under the test's control.
    struct Scripted {
        writer: Writer,
        steps: &'static [(&'static [f32], &'static str)],
        last: Hypothesis,
        calls: std::sync::atomic::AtomicUsize,
    }

    impl Recognizer for Scripted {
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
            let call = self.calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            let mut writer = self.writer.lock().unwrap();
            let Some(&(audio, text)) = self.steps.get(call) else {
                if let Some(writer) = writer.take() {
                    writer.finish();
                }
                return Ok(Hypothesis::with_words(
                    self.last.as_str(),
                    self.last.words().to_vec(),
                ));
            };
            writer.as_mut().unwrap().push(audio);
            Ok(Hypothesis::new(text))
        }
    }

    fn scripted(
        opening: &'static [f32],
        steps: &'static [(&'static [f32], &'static str)],
        last: Hypothesis,
    ) -> (Live, Scripted) {
        let (capture, writer) = live_capture(opening);
        let engine = Scripted {
            writer,
            steps,
            last,
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        (capture, engine)
    }

    /// Hears "turn lift", then revises it to "turn left", so the first
    /// decode is only a preview.
    fn revising<S>(
        sinks: S,
    ) -> DictationPipeline<
        Live,
        SileroVad,
        aria_speaker::wespeaker::WeSpeaker,
        Pyannote,
        Scripted,
        Streaming,
        (),
        S,
    > {
        let (capture, engine) = scripted(
            SPEECH,
            &[(SPEECH, "turn lift")],
            Hypothesis::new("turn left"),
        );
        DictationPipeline::new(
            capture,
            Transcription::agreement(Cadence::from_millis(500, 20_000), engine),
            sinks,
        )
    }

    #[test]
    fn incremental_caption_mode_consumes_previews_during_capture() {
        let log = CallLog::default();
        let pipeline = revising((log.history(), log.cursor()));
        let (events, snapshots) = caption_events();
        let result = pipeline
            .run_observed(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                &events,
            )
            .unwrap();
        drop(events);
        let snapshots: Vec<_> = snapshots.iter().collect();
        assert!(
            snapshots
                .iter()
                .any(|snapshot| snapshot.provisional.as_ref() == "turn lift")
        );
        assert!(
            snapshots
                .iter()
                .any(|snapshot| snapshot.finalized.as_ref() == "turn left")
        );
        assert_eq!(result.text, "turn left");
        assert!(log.entries().iter().all(|entry| !entry.contains("lift")));
        assert_eq!(
            log.entries()
                .iter()
                .filter(|entry| entry.starts_with("deliver:"))
                .collect::<Vec<_>>(),
            [&"deliver:turn left".to_owned()]
        );
    }

    fn late_speech() -> Finished {
        Finished(
            (0..80_000)
                .map(|at| if at < 16_000 { 0.0 } else { 0.1 })
                .collect(),
        )
    }

    fn hearing_better_whole(
        whole: &'static str,
        windows: Arc<Mutex<Vec<usize>>>,
    ) -> Transcription<impl Recognizer, Streaming> {
        let engine = Hypotheses(move |samples: &[f32]| {
            windows.lock().unwrap().push(samples.len());
            let heard = samples.len() >= 64_000;
            Ok(Hypothesis::new(if heard { whole } else { "turn lift" }))
        });
        Transcription::agreement(Cadence::from_millis(500, 1_000), engine)
    }

    #[test]
    fn complete_delivery_types_what_the_engine_hears_in_the_whole_press() {
        let windows = Arc::default();
        let log = CallLog::default();
        let capture = late_speech();
        let engine = hearing_better_whole("turn left", Arc::clone(&windows));
        let pipeline = DictationPipeline::new(capture, engine, (log.history(), log.cursor()))
            .hearing_speech(Some(Loud));

        let result = pipeline
            .run(settings(DeliveryMode::Complete, OutputMode::Insert))
            .unwrap();

        assert_eq!(result.text, "turn left");
        assert_eq!(delivered(&log.entries()), "turn left");
        let last = *windows.lock().unwrap().last().unwrap();
        assert_eq!(last, 80_000, "the opening the detector missed counts");
    }

    #[test]
    fn a_saved_recording_uses_one_full_context_when_the_engine_can() {
        let source = vec![0.5; 64_000];
        for own_voice_only in [false, true] {
            let windows = Arc::default();
            let pipeline = filtered_pipeline(
                (),
                diarizer(VoiceByLevel),
                hearing_better_whole("turn left", Arc::clone(&windows)),
                UnreachableSink,
            );
            let heard = pipeline
                .transcribed(
                    &mut RecordingReader::from_samples(&source),
                    own_voice_only,
                    &CancelToken::never(),
                )
                .unwrap();

            assert_eq!(heard.transcript.as_str(), "turn left");
            assert_eq!(*windows.lock().unwrap(), [source.len()]);
        }
    }

    #[test]
    fn a_saved_recording_preserves_full_context_on_both_sides_of_a_long_pause() {
        let source = runs_of(&[
            (0.0, 80_000),
            (0.5, 32_000),
            (0.0, 16_000),
            (0.5, 32_000),
            (0.0, 80_000),
            (0.5, 64_000),
            (0.0, 80_000),
        ]);
        for own_voice_only in [false, true] {
            let windows = Arc::default();
            let pipeline = filtered_pipeline(
                (),
                diarizer(VoiceByLevel),
                hearing_better_whole("turn left", Arc::clone(&windows)),
                UnreachableSink,
            );
            let heard = pipeline
                .transcribed(
                    &mut RecordingReader::from_samples(&source),
                    own_voice_only,
                    &CancelToken::never(),
                )
                .unwrap();
            assert_eq!(heard.transcript.as_str(), "turn left turn left");
            assert_eq!(*windows.lock().unwrap(), [91_216, 75_216]);
        }
    }

    const SEPARATE_PHRASES: &[(f32, usize)] = &[(0.5, 48_000), (0.0, 80_000), (0.5, 48_000)];

    #[test]
    fn saved_native_transcription_opens_one_stream_per_continuous_phrase() {
        let source = runs_of(SEPARATE_PHRASES);
        let pipeline = DictationPipeline::new(
            (),
            Transcription::stream(Stream::Native, Parts(&["first", "second"])),
            UnreachableSink,
        )
        .hearing_speech(Some(Loud));
        let heard = pipeline
            .transcribed(
                &mut RecordingReader::from_samples(&source),
                false,
                &CancelToken::never(),
            )
            .unwrap();
        assert_eq!(heard.transcript.as_str(), "first second first second");
    }

    #[test]
    fn saved_cleanup_preserves_repeats_across_a_skipped_pause() {
        let source = runs_of(SEPARATE_PHRASES);
        let pipeline = filtered_pipeline(
            (),
            diarizer(VoiceByLevel),
            Transcription::complete(Answering("the")),
            UnreachableSink,
        );
        for own_voice_only in [false, true] {
            let heard = pipeline
                .transcribe(
                    &mut RecordingReader::from_samples(&source),
                    &Language::ENGLISH,
                    own_voice_only,
                    None,
                    &FavoredWords::default(),
                    &Cleanup {
                        enabled: true,
                        fillers: true,
                        ..Cleanup::default()
                    },
                    "test",
                    &CancelToken::never(),
                )
                .unwrap();
            assert_eq!(heard.transcript.as_str(), "the the");
        }
    }

    #[test]
    fn a_disputed_preview_needs_a_successful_whole_decode_before_delivery() {
        for (later, whole) in [
            (false, Some("save the entire draft")),
            (false, Some("")),
            (true, Some("save both sentences")),
            (true, Some("")),
            (true, None),
        ] {
            let (capture, writer) = live_capture(SPEECH);
            let engine = Hypotheses(move |audio| {
                if audio.contains(&0.25) && !audio.contains(&0.5) {
                    return Ok(Hypothesis::new("later speech"));
                }
                let mut next = writer.lock().unwrap();
                if next.is_none() && (!later || audio.contains(&0.25)) {
                    assert_eq!(audio.len(), if later { 112_000 } else { 32_000 });
                    return Ok(Hypothesis::new(whole.expect("a full-context engine")));
                }
                if audio.len() < 32_000 {
                    next.as_mut().unwrap().push(SPEECH);
                } else if let Some(mut push) = next.take() {
                    if later {
                        push.push(&vec![0.0; 64_000]);
                        push.push(&[0.25; 16_000]);
                    }
                    push.finish();
                }
                Ok(match audio.len() {
                    8_000 | 16_000 => timed("code four", &[(0., 0.2), (0.2, 0.4)]),
                    24_000 => timed("code four five", &[(0., 0.2), (0.2, 0.4), (0.4, 1.2)]),
                    _ => timed("code 49%", &[(0., 0.2), (0.2, 1.6)]),
                })
            });
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::stream(
                    Stream::Agreement {
                        cadence: Cadence::from_millis(500, 20_000),
                        opening: WindowOpening::Anywhere,
                        decodes_any_length: whole.is_some(),
                    },
                    engine,
                ),
                (log.history(), log.cursor()),
            )
            .hearing_speech(Some(Loud));
            let settings = settings(DeliveryMode::Complete, OutputMode::InsertAndSubmit);
            let result = pipeline.run(settings);
            let entries = log.entries();
            assert!(entries.iter().all(|entry| !entry.contains("later speech")));
            let whole = whole.unwrap_or_default();
            assert_eq!(delivered(&entries), whole);
            if whole.is_empty() {
                assert!(matches!(
                    result,
                    Err(DictationError::TranscriptionIncomplete(_))
                ));
                assert!(entries.iter().all(|entry| {
                    !entry.starts_with("completed") && entry != "submit" && entry != "return"
                }));
            } else {
                assert_eq!(result.unwrap().text, whole);
                assert_eq!(entries.iter().filter(|entry| *entry == "submit").count(), 1);
            }
        }
    }

    #[test]
    fn unresolved_speech_releases_deferred_words_without_a_sentence_end_or_return() {
        let (capture, writer) = live_capture(SPEECH);
        let engine = Hypotheses(move |audio| {
            let mut next = writer.lock().unwrap();
            if audio.len() <= 16_000 {
                next.as_mut().unwrap().push(SPEECH);
                Ok(Hypothesis::new("it is twenty."))
            } else {
                next.take().unwrap().finish();
                Err(TranscriptionError::incomplete(None))
            }
        });
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(Cadence::from_millis(500, 20_000), engine),
            (log.history(), log.cursor()),
        );
        let settings = settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit);
        let result = pipeline.run(settings);
        assert!(matches!(
            result,
            Err(DictationError::TranscriptionIncomplete(_))
        ));
        let entries = log.entries();
        assert_eq!(delivered(&entries), "it is 20");
        assert!(entries.iter().all(|entry| {
            !entry.starts_with("completed") && entry != "submit" && entry != "return"
        }));
    }

    #[test]
    fn streaming_delivery_never_decodes_the_whole_press() {
        let windows: Arc<Mutex<Vec<usize>>> = Arc::default();
        let log = CallLog::default();
        let capture = late_speech();
        let engine = hearing_better_whole("turn left", Arc::clone(&windows));
        let pipeline = DictationPipeline::new(capture, engine, (log.history(), log.cursor()))
            .hearing_speech(Some(Loud));

        pipeline.run(streaming()).unwrap();

        assert!(windows.lock().unwrap().iter().all(|&heard| heard < 64_000));
    }

    struct WholeDecode<F>(F);

    impl<F> Recognizer for WholeDecode<F>
    where
        F: Fn(&CancelToken) -> Result<Hypothesis, TranscriptionError> + Send + Sync + 'static,
    {
        fn validate_language(
            &self,
            _: &Language,
            _: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn recognize_with(
            &self,
            samples: &[f32],
            _: &Language,
            cancel: &CancelToken,
        ) -> Result<Hypothesis, TranscriptionError> {
            if samples.len() >= 64_000 {
                (self.0)(cancel)
            } else {
                Ok(Hypothesis::new("turn lift"))
            }
        }
    }

    fn complete_press(
        whole: impl Fn(&CancelToken) -> Result<Hypothesis, TranscriptionError> + Send + Sync + 'static,
        control: &Arc<ExecutionControl>,
    ) -> Result<Executed, DictationError> {
        let engine = Transcription::agreement(Cadence::from_millis(500, 1_000), WholeDecode(whole));
        DictationPipeline::new(late_speech(), engine, CallLog::default().history())
            .hearing_speech(Some(Loud))
            .execute(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                PressAudio::Captured,
                control,
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::default()),
            )
    }

    #[test]
    fn a_whole_decode_that_fails_or_hears_nothing_keeps_the_streamed_words() {
        let empty = |_: &CancelToken| Ok(Hypothesis::new(""));
        let failed = |_: &CancelToken| {
            Err(TranscriptionError::Inference {
                backend: "test",
                source: aria_kit::backend::BackendError::Engine("out of memory".into()),
            })
        };

        assert!(
            complete_press(empty, &ExecutionControl::for_test())
                .unwrap()
                .result
                .text
                .starts_with("turn lift")
        );
        assert!(
            complete_press(failed, &ExecutionControl::for_test())
                .unwrap()
                .result
                .text
                .starts_with("turn lift")
        );
    }

    #[test]
    fn unresolved_whole_speech_cannot_be_replaced_by_the_preview() {
        let result = complete_press(
            |_| Err(TranscriptionError::incomplete(None)),
            &ExecutionControl::for_test(),
        );
        assert!(matches!(
            result,
            Err(DictationError::TranscriptionIncomplete(_))
        ));
    }

    #[test]
    fn a_whole_decode_that_would_use_up_the_press_leaves_time_to_deliver() {
        let endless = |cancel: &CancelToken| {
            while !cancel.is_cancelled() {
                std::thread::sleep(Duration::from_millis(5));
            }
            Err(TranscriptionError::Cancelled)
        };

        let executed = complete_press(endless, &ExecutionControl::for_test());

        assert!(executed.unwrap().result.text.starts_with("turn lift"));
    }

    #[test]
    fn an_engine_that_decodes_at_the_end_hears_a_press_from_its_start_and_no_silent_one() {
        let windows: Arc<Mutex<Vec<usize>>> = Arc::default();
        let engine = || {
            let windows = Arc::clone(&windows);
            Transcription::complete(Hypotheses(move |samples: &[f32]| {
                windows.lock().unwrap().push(samples.len());
                Ok(Hypothesis::new("hello"))
            }))
        };
        let capture = late_speech();

        let (heard, _) = press(capture, engine(), Some(Loud), DeliveryMode::Complete);
        let (silent, _) = press(
            Finished(vec![0.0; 80_000]),
            engine(),
            Some(Loud),
            DeliveryMode::Complete,
        );

        assert_eq!(heard.unwrap().text, "hello");
        assert!(matches!(silent, Err(DictationError::NoSpeech)));
        assert_eq!(*windows.lock().unwrap(), [80_000]);
    }

    struct SilentVad;

    impl VoiceActivityDetector for SilentVad {
        const FRAME_SAMPLES: usize = 512;

        fn probability(
            &mut self,
            _: &[i16],
        ) -> Result<f32, aria_kit::voice_activity::VoiceActivityError> {
            Ok(0.0)
        }
    }

    fn whispered_audio() -> Vec<f32> {
        let mut whisper = vec![0.0002_f32; 32_000];
        for burst in [4_000..8_000, 14_000..19_000, 24_000..28_000] {
            for (i, sample) in whisper[burst].iter_mut().enumerate() {
                *sample = if i % 2 == 0 { 0.04 } else { -0.04 };
            }
        }
        whisper
    }

    #[test]
    fn a_complete_manual_press_with_unvoiced_modulation_recovers_when_vad_hears_nothing() {
        let steady: Vec<f32> = (0..32_000)
            .map(|i| if i % 2 == 0 { 0.01 } else { -0.01 })
            .collect();
        let engine = || {
            Transcription::complete(Hypotheses(|_: &[f32]| {
                Ok(Hypothesis::new("whispered text"))
            }))
        };
        let (recovered, _) = press(
            Finished(whispered_audio()),
            engine(),
            Some(SilentVad),
            DeliveryMode::Complete,
        );
        let (rejected, _) = press(
            Finished(steady),
            engine(),
            Some(SilentVad),
            DeliveryMode::Complete,
        );

        assert_eq!(recovered.unwrap().text, "whispered text");
        assert!(matches!(rejected, Err(DictationError::NoSpeech)));
    }

    #[test]
    fn unresolved_unvoiced_speech_is_not_reported_as_silence() {
        let (result, _) = press(
            Finished(whispered_audio()),
            Transcription::complete(Hypotheses(|_| Err(TranscriptionError::incomplete(None)))),
            Some(SilentVad),
            DeliveryMode::Complete,
        );
        assert!(matches!(
            result,
            Err(DictationError::TranscriptionIncomplete(_))
        ));
    }

    #[test]
    fn a_decode_budget_expiring_is_not_a_cancelled_press() {
        let control = ExecutionControl::for_test();
        let expired = Deadline::after(Duration::ZERO);
        let result = decode_within(&control, expired, check_cancelled);
        assert!(matches!(result, Err(BudgetedDecodeError::TimedOut(_))));
        assert!(control.cancel());
        assert!(matches!(
            decode_within(&control, expired, check_cancelled),
            Err(BudgetedDecodeError::Transcription(
                TranscriptionError::Cancelled
            ))
        ));
    }

    #[test]
    fn interrupted_recovery_keeps_the_supported_prefix_unless_the_press_was_cancelled() {
        for cancel in [false, true] {
            let control = ExecutionControl::for_test();
            let (capture, writer) = live_capture(SPEECH);
            let engine = Hypotheses({
                let control = Arc::clone(&control);
                move |samples: &[f32]| {
                    let mut next = writer.lock().unwrap();
                    if let Some(push) = next.as_mut() {
                        match samples.len() {
                            8_000 => push.push(SPEECH),
                            16_000 => push.push(&whispered_audio()),
                            _ => {
                                next.take().unwrap().finish();
                                return Err(TranscriptionError::NoSpeech);
                            }
                        }
                        return Ok(Hypothesis::new("it is twenty"));
                    }
                    if cancel {
                        assert!(control.cancel());
                    }
                    Err(TranscriptionError::incomplete(None))
                }
            });
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::agreement(Cadence::from_millis(500, 20_000), engine),
                (log.history(), log.cursor()),
            );
            let result = pipeline.execute(
                settings(DeliveryMode::Complete, OutputMode::InsertAndSubmit),
                PressAudio::Captured,
                &control,
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::default()),
            );
            if cancel {
                assert!(matches!(result, Err(DictationError::Cancelled)));
                assert_eq!(segments(&log), ["segment:it is"]);
            } else {
                assert!(matches!(
                    result,
                    Err(DictationError::TranscriptionIncomplete(_))
                ));
                assert_eq!(segments(&log), ["segment:it is", "segment:20"]);
            }
            assert!(log.entries().iter().all(|entry| {
                entry.starts_with("segment:") || entry == "prepare:InsertAndSubmit"
            }));
        }
    }

    #[test]
    fn provisional_captions_replace_and_clear_without_reaching_sinks() {
        let (events, snapshots) = caption_events();
        let control = ExecutionControl::for_test();
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        sinks.dictation_started(&settings, &control).unwrap();
        published
            .delivery
            .provisional("turn lift at the light", &sinks);
        published.delivery.provisional("turn left", &sinks);
        published.delivery.provisional("", &sinks);
        assert_eq!(log.entries(), ["prepare:Insert"]);

        drop(published);
        drop(events);
        let snapshots: Vec<_> = snapshots.iter().collect();
        assert_eq!(snapshots[0].provisional.as_ref(), "turn lift at the light");
        assert_eq!(snapshots[1].provisional.as_ref(), "turn left");
        assert!(snapshots[2].provisional.is_empty());
    }

    #[test]
    fn a_published_segment_clears_the_provisional_caption() {
        let (events, snapshots) = caption_events();
        let control = ExecutionControl::for_test();
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        sinks.dictation_started(&settings, &control).unwrap();
        let heard = heard("turn left");

        published.delivery.provisional("uncommitted guess", &sinks);
        publish_corrected(&mut published, heard, "turn left", &mut sinks).unwrap();

        assert_eq!(log.entries(), ["prepare:Insert", "segment:turn left"]);
        drop(published);
        drop(events);
        let snapshots: Vec<_> = snapshots.iter().collect();
        assert_eq!(snapshots.last().unwrap().finalized.as_ref(), "turn left");
        assert!(snapshots.last().unwrap().provisional.is_empty());
    }

    #[test]
    fn caption_fields_keep_a_bounded_unicode_suffix() {
        let text = format!("old{}", "é🦀".repeat(2048));
        assert_eq!(caption_suffix(&text).as_ref(), "é🦀".repeat(1024));
        let (events, snapshots) = caption_events();
        let control = ExecutionControl::for_test();
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let sink = CallLog::default().history();
        published.delivery.provisional(&text, &sink);
        drop(published);
        drop(events);
        assert_eq!(
            snapshots.iter().next().unwrap().provisional.chars().count(),
            2048
        );
    }

    #[test]
    fn caption_lifecycle_clears_success_no_speech_and_delivery_failure() {
        for (text, fail) in [("hello", false), ("", false), ("hello", true)] {
            let (_directory, capture) = capture();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::complete(Answering(text)),
                Cursor::new(RecordingDelivery {
                    log: CallLog::default(),
                    fail,
                }),
            );
            let (events, snapshots) = caption_events();
            let result = pipeline.run_observed(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                &events,
            );
            assert_eq!(result.is_ok(), !text.is_empty() && !fail);
            drop(events);
            let snapshots: Vec<_> = snapshots.iter().collect();
            assert!(!snapshots.first().unwrap().ended);
            let terminal = snapshots.last().unwrap();
            assert!(terminal.ended);
            assert!(terminal.finalized.is_empty() && terminal.provisional.is_empty());
            assert!(
                snapshots
                    .iter()
                    .all(|snapshot| snapshot.recording == RecordingId(0)
                        && snapshot.provisional.is_empty())
            );
            if !text.is_empty() {
                assert!(
                    snapshots
                        .iter()
                        .any(|snapshot| snapshot.finalized.as_ref() == text)
                );
            }
        }
    }

    #[test]
    fn caption_failure_before_transcription_still_clears_the_recording() {
        struct Cancelled;
        impl Recognizer for Cancelled {
            fn validate_language(
                &self,
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<(), TranscriptionError> {
                Err(TranscriptionError::Cancelled)
            }
            fn recognize_with(
                &self,
                _samples: &[f32],
                _language: &Language,
                _cancel: &CancelToken,
            ) -> Result<Hypothesis, TranscriptionError> {
                panic!("cancelled validation prevents decoding")
            }
        }
        let (_directory, capture) = capture();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Cancelled),
            CallLog::default().history(),
        );
        let (events, snapshots) = caption_events();
        let result = pipeline.run_observed(
            settings(DeliveryMode::Complete, OutputMode::Insert),
            &events,
        );
        assert!(matches!(result, Err(DictationError::Cancelled)));
        drop(events);
        let snapshots: Vec<_> = snapshots.iter().collect();
        assert_eq!(snapshots.len(), 2);
        assert!(!snapshots[0].ended);
        assert!(snapshots[1].ended);
        assert!(
            snapshots
                .iter()
                .all(|snapshot| snapshot.finalized.is_empty() && snapshot.provisional.is_empty())
        );
    }

    #[test]
    fn own_voice_captions_publish_only_accepted_finalized_text() {
        for voice in [OWN, OTHER] {
            let (_directory, capture) = judged_capture();
            let pipeline = filtered_pipeline(
                capture,
                diarizer(Voice(voice)),
                Transcription::agreement(Cadence::from_millis(500, 20_000), Answering("hello")),
                CallLog::default().history(),
            );
            let (events, snapshots) = caption_events();
            let result = pipeline.run_observed(
                own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
                &events,
            );
            assert_eq!(result.is_ok(), voice == OWN);
            drop(events);
            let snapshots: Vec<_> = snapshots.iter().collect();
            assert!(
                snapshots
                    .iter()
                    .all(|snapshot| snapshot.provisional.is_empty())
            );
            assert_eq!(
                snapshots
                    .iter()
                    .any(|snapshot| snapshot.finalized.as_ref() == "hello"),
                voice == OWN
            );
            assert!(snapshots.last().unwrap().ended);
        }
    }

    #[test]
    fn captions_follow_both_delivery_modes_but_not_a_transcript_only_run() {
        for (mode, transcript_only, captioned) in [
            (DeliveryMode::Streaming, false, true),
            (DeliveryMode::Complete, true, false),
        ] {
            let (_directory, capture) = capture();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::agreement(Cadence::from_millis(500, 20_000), Answering("hello")),
                CallLog::default().history(),
            );
            let (events, snapshots) = caption_events();
            let mut settings = settings(mode, OutputMode::Insert);
            settings.route = if transcript_only {
                crate::dictation::TranscriptRoute::TranscriptOnly
            } else {
                crate::dictation::TranscriptRoute::Deliver
            };
            pipeline.run_observed(settings, &events).unwrap();
            drop(events);
            let snapshots: Vec<_> = snapshots.iter().collect();
            assert_eq!(
                snapshots
                    .iter()
                    .any(|snapshot| snapshot.finalized.as_ref() == "hello"),
                captioned
            );
            assert_eq!(snapshots.last().is_some_and(|last| last.ended), captioned);
        }
    }

    #[test]
    fn whole_transcription_delivers_a_request_to_stream_complete_and_says_so() {
        let (events, stages) = stage_events();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            Arc::new(ModeSpy::default()),
            Transcription::complete(Answering("hello")),
            (log.history(), log.cursor()),
        );

        let result = pipeline
            .run_observed(
                settings(DeliveryMode::Streaming, OutputMode::Insert),
                &events,
            )
            .expect("a model that can't stream delivers complete");
        drop(events);

        assert_eq!(result.text, "hello");
        assert!(matches!(
            stages.iter().next(),
            Some(DictationStage::Recording {
                delivery: DeliveryMode::Complete,
                ..
            })
        ));
    }

    /// Takes text only once recording stops, as a delivery that pastes does.
    struct PastingSink;

    impl TranscriptSink for PastingSink {
        type Error = DictationError;
        const STREAMS: bool = false;

        fn segment(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
            Ok(())
        }

        fn completed(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
            Ok(())
        }
    }

    #[test]
    fn a_delivery_that_cant_stream_delivers_complete_under_a_streaming_engine() {
        let (events, stages) = stage_events();
        let pipeline = DictationPipeline::new(
            Arc::new(ModeSpy::default()),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            PastingSink,
        );

        let result = pipeline
            .run_observed(
                settings(DeliveryMode::Streaming, OutputMode::Insert),
                &events,
            )
            .expect("the press delivers complete");
        drop(events);

        assert_eq!(result.text, "hello");
        assert!(matches!(
            stages.iter().next(),
            Some(DictationStage::Recording {
                delivery: DeliveryMode::Complete,
                ..
            })
        ));
    }

    /// Records the mode each press asks for, then hands back a finished
    /// recording of speech.
    #[derive(Default)]
    struct ModeSpy(Mutex<Vec<RecordingMode>>);

    impl AudioCapture for ModeSpy {
        fn start(
            &self,
            mode: RecordingMode,
            source: Source,
            stop: StopSignal,
        ) -> Result<RecordingReader, CaptureError> {
            self.0.lock().unwrap().push(mode);
            Finished(SPEECH.to_vec()).start(mode, source, stop)
        }
    }

    #[test]
    fn a_manual_press_records_until_quiet_only_with_auto_stop_on() {
        let ten_seconds = aria_kit::audio::AutoStop::new(Duration::from_secs(10)).unwrap();
        for (auto_stop, expected) in [
            (
                Some(ten_seconds),
                RecordingMode::UntilQuiet {
                    auto_stop: ten_seconds,
                },
            ),
            (None, RecordingMode::UntilStopped),
        ] {
            let capture = Arc::new(ModeSpy::default());
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                Arc::clone(&capture),
                Transcription::complete(Answering("hello")),
                (log.history(), log.cursor()),
            );
            let mut settings = settings(DeliveryMode::Complete, OutputMode::Insert);
            settings.auto_stop = auto_stop;

            pipeline.run(settings).expect("the press completes");

            assert_eq!(*capture.0.lock().unwrap(), [expected]);
        }
    }

    /// Refuses to start, as a microphone that won't open does.
    struct Unopened;

    impl AudioCapture for Unopened {
        fn start(
            &self,
            _mode: RecordingMode,
            _source: Source,
            _stop: StopSignal,
        ) -> Result<RecordingReader, CaptureError> {
            Err(CaptureError::SourceGone)
        }
    }

    #[test]
    fn capturing_follows_recording_once_capture_starts() {
        let log = CallLog::default();
        let (_directory, replay) = capture();
        let pipeline = DictationPipeline::new(
            replay,
            Transcription::complete(Answering("hello")),
            (log.history(), log.cursor()),
        );
        let (events, stages) = stage_events();

        pipeline
            .run_observed(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                &events,
            )
            .expect("the press completes");

        let stages: Vec<_> = stages.try_iter().take(2).collect();
        let [
            DictationStage::Recording { id, .. },
            DictationStage::Capturing {
                id: captured,
                microphone,
            },
        ] = stages.as_slice()
        else {
            panic!("expected Recording then Capturing, got {stages:?}");
        };
        assert_eq!(captured, id);
        assert_eq!(*microphone, CapturedMicrophone::Prerecorded);
    }

    #[test]
    fn a_gap_still_delivers_and_submits_the_words() {
        struct Interrupted;
        impl AudioCapture for Interrupted {
            fn start(
                &self,
                _: RecordingMode,
                _: Source,
                _: StopSignal,
            ) -> Result<RecordingReader, CaptureError> {
                Ok(recording_with_gap(&[0.5; 1600], &[0.5; 1600]))
            }
        }

        for mode in [DeliveryMode::Streaming, DeliveryMode::Complete] {
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                Interrupted,
                Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
                (log.history(), log.cursor()),
            );
            let (events, stages) = stage_events();
            pipeline
                .run_observed(settings(mode, OutputMode::InsertAndSubmit), &events)
                .unwrap();
            drop(events);
            assert_eq!(delivered(&log.entries()), "hello");
            assert!(log.entries().iter().any(|entry| entry == "submit"));
            assert!(matches!(
                stages.iter().last(),
                Some(DictationStage::Delivered { .. })
            ));
        }
    }

    #[test]
    fn unresolved_words_reach_only_permitted_history_not_the_cursor_or_caller() {
        use crate::dictation::TranscriptRoute;

        const RAW: &str = "4-9 now";
        #[derive(Default)]
        struct Review {
            text: Option<String>,
        }

        impl TranscriptSink for Review {
            type Error = DictationError;

            fn segment(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
                panic!("the disputed words were released")
            }

            fn completed(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
                panic!("an incomplete press cannot complete")
            }

            fn recording_finished(
                &mut self,
                _: &mut RecordingReader,
                result: Result<(), &DictationError>,
            ) {
                let Err(DictationError::TranscriptionIncomplete(error)) = result else {
                    panic!("expected an incomplete transcription")
                };
                assert!(!error_chain(error).contains(RAW));
                assert_eq!(
                    error.to_string(),
                    "the transcription contains unresolved speech"
                );
                self.text = error.review().map(|segment| segment.as_str().to_owned());
            }
        }

        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            Finished([OWN_SPEECH, PAUSE, OTHER_SPEECH].concat()),
            diarizer(VoiceByLevel),
            Transcription::agreement(
                Cadence::from_millis(500, 20_000),
                Hypotheses(|_: &[f32]| {
                    Err(TranscriptionError::incomplete(Some(
                        TranscriptSegment::new(RAW, None).unwrap(),
                    )))
                }),
            ),
            (Review::default(), log.cursor()),
        );
        let mut disabled = streaming();
        disabled.history_enabled = false;
        let complete = || settings(DeliveryMode::Complete, OutputMode::Insert);
        let mut unsaved = complete();
        unsaved.route = TranscriptRoute::TranscriptOnly;
        let mut saved = complete();
        saved.route = TranscriptRoute::HistoryOnly;
        for (settings, expected) in [
            (
                settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit),
                Some(RAW),
            ),
            (saved, Some(RAW)),
            (disabled, None),
            (unsaved, None),
            (own_voice_only(streaming()), None),
            (own_voice_only(complete()), None),
        ] {
            let (events, stages) = stage_events();
            let Err(DictationError::TranscriptionIncomplete(error)) =
                pipeline.run_observed(settings, &events)
            else {
                panic!("expected an incomplete transcription")
            };
            assert!(error.review().is_none());
            assert_eq!(pipeline.sinks().0.text.take().as_deref(), expected);
            assert_eq!(
                stages.try_iter().last(),
                Some(DictationStage::Failed(
                    RpcErrorCode::TranscriptionIncomplete
                ))
            );
        }
        let entries = log.entries();
        assert_eq!(delivered(&entries), "");
        assert!(!entries.iter().any(|entry| entry == "submit"));
        let Err(DictationError::TranscriptionIncomplete(error)) = pipeline.transcribed(
            &mut RecordingReader::from_samples(OWN_SPEECH),
            true,
            &CancelToken::never(),
        ) else {
            panic!("expected an incomplete retry")
        };
        assert!(error.review().is_none());
    }

    #[test]
    fn a_failed_owner_recording_is_not_silence_and_settles_before_history() {
        struct Disconnected;
        impl AudioCapture for Disconnected {
            fn start(
                &self,
                _: RecordingMode,
                _: Source,
                _: StopSignal,
            ) -> Result<RecordingReader, CaptureError> {
                let (recording, mut writer) = Recording::open();
                writer.push(&[0.0; 1600]);
                drop(writer);
                Ok(recording)
            }
        }

        struct HistoryAtFailure(Arc<ExecutionControl>);
        impl TranscriptSink for HistoryAtFailure {
            type Error = DictationError;
            fn segment(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
                panic!("silence has no segments")
            }
            fn completed(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
                panic!("capture failed")
            }
            fn recording_finished(
                &mut self,
                recording: &mut RecordingReader,
                result: Result<(), &DictationError>,
            ) {
                assert!(
                    !self.0.cancel(),
                    "Escape must not succeed once history can save"
                );
                assert!(matches!(
                    result,
                    Err(DictationError::Capture(CaptureError::SourceGone))
                ));
                assert_eq!(recording.issue(), Some(RecordingIssue::Truncated));
            }
        }

        let control = ExecutionControl::for_test();
        let pipeline = filtered_pipeline(
            Disconnected,
            diarizer(Voice(OWN)),
            Transcription::complete(Echoing),
            HistoryAtFailure(Arc::clone(&control)),
        );
        let (events, stages) = stage_events();
        let result = pipeline.execute(
            own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
            PressAudio::Captured,
            &control,
            &events,
            &mut FixedNames(Arc::default()),
        );
        drop(events);
        assert!(matches!(
            result,
            Err(DictationError::Capture(CaptureError::SourceGone))
        ));
        assert_eq!(
            stages.iter().last(),
            Some(DictationStage::Failed(RpcErrorCode::CaptureFailed))
        );
    }

    #[test]
    fn a_capture_that_fails_to_start_announces_no_capturing() {
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            Unopened,
            Transcription::complete(Answering("hello")),
            (log.history(), log.cursor()),
        );
        let (events, stages) = stage_events();

        let _failed = pipeline.run_observed(
            settings(DeliveryMode::Complete, OutputMode::Insert),
            &events,
        );

        assert!(
            !stages
                .try_iter()
                .any(|stage| matches!(stage, DictationStage::Capturing { .. }))
        );
    }

    #[test]
    fn a_whole_transcript_opening_on_a_symbol_stands_apart() {
        let (_directory, capture) = capture();
        let typed = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("dot dot forward slash src")),
            (typed.history(), CallLog::default().cursor()),
        );
        let result = pipeline
            .run(settings(DeliveryMode::Complete, OutputMode::Insert))
            .expect("the press completes");
        assert_eq!(result.text, "../src");
        assert!(
            typed
                .entries()
                .contains(&"completed apart:../src".to_owned()),
            "{:?}",
            typed.entries()
        );
    }

    #[test]
    fn a_local_press_leaves_return_to_the_keyboard() {
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("hello")),
            (log.history(), log.cursor()),
        );
        let executed = pipeline
            .execute(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::default()),
            )
            .expect("the press completes");
        assert!(
            executed.return_offer.is_none(),
            "a press leaves Return to the keyboard"
        );
        assert!(pipeline.sinks().take_return_offer().is_none());
    }

    /// A capture that takes only pushed audio, and records a replay for it.
    struct PushedOnly(WavReplayCapture);

    impl AudioCapture for PushedOnly {
        fn start(
            &self,
            mode: RecordingMode,
            source: Source,
            stop: StopSignal,
        ) -> Result<RecordingReader, CaptureError> {
            let Source::Pushed(_feed) = source else {
                panic!("a pushed press records on no microphone");
            };
            self.0.start(mode, Source::Microphone(Inputs::Local), stop)
        }
    }

    #[test]
    fn a_pushed_press_into_a_prose_app_writes_prose() {
        use crate::dictation::RecordingDevice;
        let (_directory, replay) = capture();
        let pipeline = DictationPipeline::new(
            PushedOnly(replay),
            Transcription::complete(Answering("read and forward slash or write")),
            (CallLog::default().history(), CallLog::default().cursor()),
        );
        let mut settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        settings.application = Some(aria_platform::delivery::Application {
            name: "Notes".into(),
            bundle_id: Some("com.apple.Notes".into()),
        });
        let feed = PushedFeed::new(
            Vec::new(),
            std::sync::mpsc::channel().1,
            Duration::ZERO,
            |_end| {},
        );

        let text = pipeline
            .execute(
                settings,
                PressAudio::Pushed(feed),
                &ExecutionControl::for_test_remote(RecordingDevice::Watch),
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::default()),
            )
            .expect("the pushed press completes")
            .result
            .text;

        assert_eq!(text, "read and/or write");
    }

    #[test]
    fn a_pushed_press_reads_its_audio_shows_as_remote_and_offers_return() {
        use crate::dictation::RecordingDevice;
        let (_directory, replay) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            PushedOnly(replay),
            Transcription::complete(Answering("hello")),
            (log.history(), log.cursor()),
        );
        let audio = PushedFeed::new(
            Vec::new(),
            std::sync::mpsc::channel().1,
            Duration::ZERO,
            |_end| {},
        );
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let (events, stages) = stage_events();

        let executed = pipeline
            .execute(
                settings,
                PressAudio::Pushed(audio),
                &ExecutionControl::for_test_remote(RecordingDevice::Watch),
                &events,
                &mut FixedNames(Arc::default()),
            )
            .expect("the pushed press completes");

        let stages: Vec<_> = stages.try_iter().collect();
        assert!(stages.iter().any(|stage| matches!(
            stage,
            DictationStage::Recording {
                origin: RecordingOrigin::Remote(Some(RecordingDevice::Watch)),
                ..
            }
        )));
        assert!(
            stages.iter().any(|stage| matches!(
                stage,
                DictationStage::Capturing {
                    microphone: CapturedMicrophone::Remote(RecordingDevice::Watch),
                    ..
                }
            )),
            "the pill names the device that records"
        );
        assert_eq!(
            executed.delivered.map(|delivered| delivered.outcome),
            Some(super::super::DeliveryOutcome::Inserted),
            "the relay tells the device where the text went"
        );
        executed
            .return_offer
            .expect("typed text offers a Return")
            .press(&CancelToken::new())
            .expect("the field still holds the text");
        assert_eq!(log.entries().last().map(String::as_str), Some("return"));
    }

    #[test]
    fn a_transcript_only_press_hands_the_text_back_and_types_nothing() {
        let (_directory, capture) = capture();
        let typed = CallLog::default();
        let history = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("hello")),
            (history.history(), typed.failing_cursor()),
        );
        let mut settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        settings.route = crate::dictation::TranscriptRoute::TranscriptOnly;

        let result = pipeline
            .run(settings)
            .expect("the press completes without typing");

        assert_eq!(result.text, "hello");
        assert!(typed.entries().is_empty(), "nothing prepared or typed");
        assert_eq!(
            history.entries().last().map(String::as_str),
            Some("completed:hello"),
            "history still hears the press"
        );
    }

    #[test]
    fn a_press_announces_its_route_as_its_recording_opens() {
        use crate::dictation::TranscriptRoute;
        for route in [
            TranscriptRoute::Deliver,
            TranscriptRoute::TranscriptOnly,
            TranscriptRoute::HistoryOnly,
        ] {
            let (events, stages) = stage_events();
            let (_directory, capture) = capture();
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::complete(Answering("hello")),
                (log.history(), log.cursor()),
            );
            let mut settings = settings(DeliveryMode::Complete, OutputMode::Insert);
            settings.route = route;

            pipeline
                .run_observed(settings, &events)
                .expect("the press completes");
            drop(events);

            let first = stages.iter().next();
            assert!(
                matches!(first, Some(DictationStage::Recording { route: announced, .. }) if announced == route),
                "{route:?}: {first:?}"
            );
        }
    }

    #[test]
    fn a_transcript_only_press_cannot_stream() {
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (UnreachableSink, log.cursor()),
        );
        let mut settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        settings.route = crate::dictation::TranscriptRoute::TranscriptOnly;
        let result = pipeline.run(settings);

        assert!(matches!(
            result,
            Err(DictationError::StreamingDeliveryUnavailable)
        ));
        assert!(log.entries().is_empty());
    }

    #[test]
    fn a_finalized_segment_reaches_history_before_the_cursor() {
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let result = pipeline.run(settings(DeliveryMode::Streaming, OutputMode::Insert));

        assert_eq!(result.unwrap().text, "hello");
        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "segment:hello",
                "deliver:hello",
                "completed:hello"
            ]
        );
    }

    #[test]
    fn a_lexicon_keeps_streaming_delivery_history_and_result_in_agreement() {
        for (stream, expected_text, expected_log) in [
            (
                Stream::Agreement {
                    cadence: Cadence::from_millis(100, 20_000),
                    opening: WindowOpening::Anywhere,
                    decodes_any_length: true,
                },
                "run db2",
                &[
                    "prepare:Insert",
                    "segment:run db2",
                    "deliver:run db2",
                    "completed:run db2",
                ][..],
            ),
            (
                Stream::Native,
                "run db2",
                &[
                    "prepare:Insert",
                    "segment:run",
                    "deliver:run",
                    "segment:db2",
                    "deliver: db2",
                    "completed:run db2",
                ][..],
            ),
        ] {
            let (_directory, capture) = capture();
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::stream(stream, Answering("run d b two")),
                (log.history(), log.cursor()),
            );
            let matcher = Arc::new(
                aria_kit::transcription::layer::vocabulary::VocabularyMatcher::compile(
                    &[],
                    aria_kit::transcription::layer::vocabulary::PersonalRules::new(
                        vec!["db2".to_owned()],
                        Vec::new(),
                    ),
                )
                .unwrap(),
            );
            let control = ExecutionControl::for_test();
            let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);

            let result = pipeline.execute(
                settings,
                PressAudio::Captured,
                &control,
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::clone(&matcher)),
            );

            assert_eq!(result.unwrap().result.text, expected_text);
            assert_eq!(log.entries(), expected_log);
        }
    }

    #[test]
    #[ignore = "collects repeated production-pipeline timings into an explicit output artifact"]
    fn vocabulary_streaming_delivery_benchmark() {
        use serde_json::json;

        struct TimedSink {
            started: Instant,
            delivered: Arc<Mutex<Vec<(u64, String)>>>,
        }
        impl TranscriptSink for TimedSink {
            type Error = DictationError;
            fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), Self::Error> {
                self.delivered.lock().unwrap().push((
                    self.started.elapsed().as_micros() as u64,
                    utterance.text.to_owned(),
                ));
                Ok(())
            }
            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), Self::Error> {
                Ok(())
            }
        }

        let output = std::env::var_os("ARIA_VOCABULARY_PIPELINE_RESULTS")
            .expect("set ARIA_VOCABULARY_PIPELINE_RESULTS to a fresh artifact path");
        let matcher = listed("aria-stt");
        let mut rows = Vec::new();
        for repetition in 0..32 {
            let conditions = if repetition % 2 == 0 {
                [false, true]
            } else {
                [true, false]
            };
            for native in [false, true] {
                for enabled in conditions {
                    let (_directory, capture) = capture();
                    let delivered = Arc::new(Mutex::new(Vec::new()));
                    let started = Instant::now();
                    let pipeline = DictationPipeline::new(
                        capture,
                        Transcription::stream(
                            if native {
                                Stream::Native
                            } else {
                                Stream::Agreement {
                                    cadence: Cadence::from_millis(100, 20_000),
                                    opening: WindowOpening::Anywhere,
                                    decodes_any_length: true,
                                }
                            },
                            Answering("please open aria dash stt now"),
                        ),
                        TimedSink {
                            started,
                            delivered: Arc::clone(&delivered),
                        },
                    );
                    let vocabulary = enabled.then_some(&matcher);
                    let result = pipeline
                        .execute(
                            settings(DeliveryMode::Streaming, OutputMode::Insert),
                            PressAudio::Captured,
                            &ExecutionControl::for_test(),
                            &DictationEventEmitter::unsubscribed(),
                            &mut FixedNames(vocabulary.cloned().unwrap_or_default()),
                        )
                        .unwrap();
                    let total_us = started.elapsed().as_micros() as u64;
                    let segments = delivered.lock().unwrap();
                    let text = segments
                        .iter()
                        .map(|(_, text)| text.as_str())
                        .collect::<Vec<_>>()
                        .join(" ");
                    assert_eq!(text, result.result.text, "delivery and result diverged");
                    assert_eq!(
                        text,
                        if enabled {
                            "please open aria-stt now"
                        } else {
                            "please open aria dash stt now"
                        }
                    );
                    let gaps: Vec<_> = segments
                        .windows(2)
                        .map(|pair| pair[1].0 - pair[0].0)
                        .collect();
                    rows.push(json!({"repetition": repetition, "warmup": repetition < 2, "native": native, "project": enabled, "first_sink_us": segments.first().unwrap().0, "total_us": total_us, "gaps_us": gaps, "segments": *segments, "text": text}));
                }
            }
        }
        aria_testkit::artifact::write_json(std::path::Path::new(&output), &json!({
            "schema": 1,
            "provenance": aria_testkit::artifact::Provenance::capture().unwrap(),
            "measurement": "production streaming pipeline and owned sink; immediate WAV replay, deterministic recognizer; not real-ASR or platform insertion latency",
            "rows": rows,
        })).unwrap();
    }

    /// Publishes `text` as streaming does: deferred words held, then
    /// corrected.
    fn publish_corrected<N: PressNames, S>(
        published: &mut Published<'_, N>,
        heard: Heard,
        text: &str,
        sinks: &mut S,
    ) -> Result<(), DictationError>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        let typed = published.ends.push(&heard.segment, text);
        published.publish(heard, typed, None, sinks)
    }

    fn finished(transcript: Transcript) -> super::CorrectedTranscript {
        super::CorrectedTranscript {
            transcript,
            attachment: Attachment::default(),
        }
    }

    fn no_terms<'a>() -> Names<'a, FixedNames> {
        Names::new(
            Box::leak(Box::new(FixedNames(Arc::default()))),
            RecordingId(0),
            Box::leak(Box::new(DictationEventEmitter::unsubscribed())),
        )
    }

    fn streamed_parts(
        parts: &'static [&'static str],
        settings: DictationSettings,
    ) -> (String, Vec<String>) {
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(Stream::Native, Parts(parts)),
            (log.history(), log.cursor()),
        );
        let result = pipeline
            .execute(
                settings,
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::default()),
            )
            .unwrap();
        (result.result.text, log.entries())
    }

    fn streaming() -> DictationSettings {
        settings(DeliveryMode::Streaming, OutputMode::Insert)
    }

    struct ScriptedNames {
        log: Arc<Mutex<Vec<String>>>,
        reads: usize,
        switch_at: usize,
        personal: Arc<VocabularyMatcher>,
        project: Arc<VocabularyMatcher>,
        later: Arc<VocabularyMatcher>,
    }

    impl ScriptedNames {
        fn new(switch_at: usize, project: &str, later: &str) -> Self {
            Self {
                log: Arc::default(),
                reads: 0,
                switch_at,
                personal: Arc::default(),
                project: listed(project),
                later: listed(later),
            }
        }
    }

    impl PressNames for ScriptedNames {
        fn find(&mut self, destination: Option<Destination>) {
            let found = if destination.is_some() {
                "a destination"
            } else {
                "none"
            };
            self.log.lock().unwrap().push(format!("find:{found}"));
        }

        fn names(&mut self) -> Arc<VocabularyMatcher> {
            self.reads += 1;
            let names = match self.reads.cmp(&self.switch_at) {
                std::cmp::Ordering::Less => &self.personal,
                std::cmp::Ordering::Equal => &self.project,
                std::cmp::Ordering::Greater => &self.later,
            };
            Arc::clone(names)
        }

        fn project(&self) -> Option<std::path::PathBuf> {
            Some("/projects/aria".into())
        }

        /// Ready from the read that switches to the project's names.
        fn readiness(&self) -> Option<VocabularyReadiness> {
            Some(if self.reads < self.switch_at {
                VocabularyReadiness::Loading
            } else {
                VocabularyReadiness::Ready
            })
        }
    }

    struct Bracketed(Arc<Mutex<Vec<String>>>);

    impl TranscriptSink for Bracketed {
        type Error = DictationError;

        fn dictation_started(
            &mut self,
            _settings: &DictationSettings,
            _control: &Arc<ExecutionControl>,
        ) -> Result<(), DictationError> {
            self.0.lock().unwrap().push("started".into());
            Ok(())
        }

        fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
            Ok(())
        }

        fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
            Ok(())
        }

        fn set_project(&mut self, project: Option<&Path>) {
            self.0
                .lock()
                .unwrap()
                .push(format!("project:{}", project.unwrap().display()));
        }

        fn recording_finished(
            &mut self,
            _recording: &mut RecordingReader,
            _result: Result<(), &DictationError>,
        ) {
            self.0.lock().unwrap().push("finished".into());
        }
    }

    /// Names each read takes from `read`, with no project.
    struct ReadNames<F>(F);

    impl<F: FnMut() -> Arc<VocabularyMatcher>> PressNames for ReadNames<F> {
        fn find(&mut self, _destination: Option<Destination>) {}

        fn names(&mut self) -> Arc<VocabularyMatcher> {
            (self.0)()
        }

        fn project(&self) -> Option<std::path::PathBuf> {
            None
        }

        fn readiness(&self) -> Option<VocabularyReadiness> {
            None
        }
    }

    fn switching<F: FnMut() -> Arc<VocabularyMatcher>>(
        read: &mut ReadNames<F>,
    ) -> SegmentEnds<'_, ReadNames<F>> {
        SegmentEnds::new(
            SegmentCorrector::new(rewrites::spoken(None)),
            Names::new(
                read,
                RecordingId(0),
                Box::leak(Box::new(DictationEventEmitter::unsubscribed())),
            ),
        )
    }

    fn listed(canonical: &str) -> Arc<VocabularyMatcher> {
        Arc::new(
            VocabularyMatcher::compile(
                &[aria_kit::transcription::layer::vocabulary::Term {
                    canonical: canonical.into(),
                    priority: 1,
                }],
                aria_kit::transcription::layer::vocabulary::PersonalRules::default(),
            )
            .unwrap(),
        )
    }

    fn in_turn(reads: &mut usize, names: &[&Arc<VocabularyMatcher>]) -> Arc<VocabularyMatcher> {
        *reads += 1;
        Arc::clone(names[(*reads - 1).min(names.len() - 1)])
    }

    #[test]
    fn held_words_a_pause_releases_take_the_names_ready_then() {
        let first = Arc::default();
        let twenty = listed("Twenty");
        let mut reads = 0;
        let mut read = ReadNames(|| in_turn(&mut reads, &[&first, &twenty]));
        let mut ends = switching(&mut read);
        let segment = TranscriptSegment::new("it is twenty", None).unwrap();
        assert_eq!(
            ends.push(&segment, segment.as_str())
                .unwrap()
                .punctuated
                .text,
            "it is"
        );

        let released = ends.release_paused().unwrap();

        // With personal words alone, "twenty" types "20". The listed word
        // claims it, so it stays.
        assert_eq!(released.punctuated.text, "twenty");
    }

    #[test]
    fn held_words_the_press_ends_on_take_the_names_ready_then() {
        let first = Arc::default();
        let twenty = listed("Twenty");
        let mut reads = 0;
        let mut read = ReadNames(|| in_turn(&mut reads, &[&first, &twenty]));
        let mut ends = switching(&mut read);
        let segment = TranscriptSegment::new("it is twenty", None).unwrap();
        assert_eq!(
            ends.push(&segment, segment.as_str())
                .unwrap()
                .punctuated
                .text,
            "it is"
        );

        let end = ends.finish();

        assert_eq!(end.text, "it is twenty");
    }

    struct Told(Arc<Mutex<Vec<String>>>);

    impl Recognizer for Told {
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
            self.0.lock().unwrap().push("decode".to_owned());
            Ok(Hypothesis::new("hello"))
        }

        fn favor(
            &self,
            words: &aria_kit::transcription::FavoredWords,
            _cancel: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            let words: Vec<&str> = words.iter().collect();
            self.0
                .lock()
                .unwrap()
                .push(format!("favor:{}", words.join(",")));
            Ok(())
        }
    }

    fn personal(words: &[&str]) -> Arc<VocabularyMatcher> {
        let words = words.iter().map(|&word| word.to_owned()).collect();
        let rules = aria_kit::transcription::layer::vocabulary::PersonalRules::new(words, vec![]);
        Arc::new(VocabularyMatcher::compile(&[], rules).unwrap())
    }

    #[test]
    fn a_press_favors_its_personal_words_before_its_first_decode() {
        let (_directory, capture) = judged_capture();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sinks = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Told(Arc::clone(&log))),
            (sinks.history(), sinks.cursor()),
        );

        pipeline
            .execute(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(personal(&["Qwen", "tmux"])),
            )
            .unwrap();

        assert_eq!(*log.lock().unwrap(), ["favor:Qwen,tmux", "decode"]);
    }

    #[test]
    fn transcribing_a_recording_favors_its_vocabulary_or_no_words() {
        let (_directory, capture) = capture();
        let log = Arc::new(Mutex::new(Vec::new()));
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Told(Arc::clone(&log))),
            UnreachableSink,
        );
        let listed = personal(&["Qwen"]);

        for (vocabulary, favored) in [
            (Some(&*listed), listed.favored()),
            (Some(&*listed), FavoredWords::default()),
            (None, listed.favored()),
            (None, FavoredWords::default()),
        ] {
            let mut recording = RecordingReader::from_samples(&[0.5; 1600]);
            pipeline
                .transcribe(
                    &mut recording,
                    &Language::Automatic,
                    false,
                    vocabulary,
                    &favored,
                    &Cleanup::default(),
                    "test",
                    &CancelToken::new(),
                )
                .unwrap();
        }

        assert_eq!(
            *log.lock().unwrap(),
            [
                "favor:Qwen",
                "decode",
                "favor:",
                "decode",
                "favor:Qwen",
                "decode",
                "favor:",
                "decode"
            ]
        );
    }

    struct ProjectFavoredNames {
        calls: std::sync::atomic::AtomicUsize,
        ready_after: usize,
        matcher: Arc<VocabularyMatcher>,
        project: Vec<String>,
    }

    impl PressNames for ProjectFavoredNames {
        fn find(&mut self, _destination: Option<Destination>) {}

        fn names(&mut self) -> Arc<VocabularyMatcher> {
            Arc::clone(&self.matcher)
        }

        fn favored(&self) -> FavoredWords {
            let call = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                + 1;
            if call > self.ready_after {
                self.matcher
                    .favored()
                    .with_project(self.project.iter().cloned())
            } else {
                self.matcher.favored()
            }
        }

        fn project(&self) -> Option<std::path::PathBuf> {
            None
        }

        fn readiness(&self) -> Option<VocabularyReadiness> {
            None
        }
    }

    struct RecordingFavorRecognizer {
        log: Arc<Mutex<Vec<String>>>,
        fail_on_project: bool,
    }

    impl Recognizer for RecordingFavorRecognizer {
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
            self.log.lock().unwrap().push("decode".to_owned());
            Ok(Hypothesis::new("hello world"))
        }

        fn favor(
            &self,
            words: &FavoredWords,
            _cancel: &CancelToken,
        ) -> Result<(), TranscriptionError> {
            let personal: Vec<&str> = words.iter().collect();
            let project: Vec<&str> = words.project_iter().collect();
            self.log.lock().unwrap().push(format!(
                "favor:{}|{}",
                personal.join(","),
                project.join(",")
            ));
            if self.fail_on_project && words.project_iter().next().is_some() {
                return Err(TranscriptionError::Cancelled);
            }
            Ok(())
        }
    }

    #[test]
    fn a_streaming_press_refreshes_favored_project_phrases_mid_press_and_complete_skips_post_decode()
     {
        let (_directory, capture) = judged_capture();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sinks = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(
                Cadence::from_millis(500, 20_000),
                RecordingFavorRecognizer {
                    log: Arc::clone(&log),
                    fail_on_project: false,
                },
            ),
            (sinks.history(), sinks.cursor()),
        );
        let mut names = ProjectFavoredNames {
            calls: std::sync::atomic::AtomicUsize::new(0),
            ready_after: 1,
            matcher: personal(&["Qwen"]),
            project: vec!["cargo dot toml".to_owned()],
        };

        pipeline
            .execute(
                settings(DeliveryMode::Streaming, OutputMode::Insert),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut names,
            )
            .unwrap();

        let events = log.lock().unwrap();
        assert_eq!(events.first().map(String::as_str), Some("favor:Qwen|"));
        assert!(
            events.iter().any(|e| e == "favor:Qwen|cargo dot toml"),
            "{events:?}"
        );

        let (_directory, capture) = judged_capture();
        let complete_log = Arc::new(Mutex::new(Vec::new()));
        let sinks = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(RecordingFavorRecognizer {
                log: Arc::clone(&complete_log),
                fail_on_project: false,
            }),
            (sinks.history(), sinks.cursor()),
        );
        let mut names = ProjectFavoredNames {
            calls: std::sync::atomic::AtomicUsize::new(0),
            ready_after: 1,
            matcher: personal(&["Qwen"]),
            project: vec!["cargo dot toml".to_owned()],
        };
        pipeline
            .execute(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut names,
            )
            .unwrap();
        assert_eq!(*complete_log.lock().unwrap(), ["favor:Qwen|", "decode"]);
    }

    #[test]
    fn a_whole_decode_favors_the_names_that_got_ready_since_the_stream_began() {
        let log = Arc::new(Mutex::new(Vec::new()));
        let engine = RecordingFavorRecognizer {
            log: Arc::clone(&log),
            fail_on_project: false,
        };
        let pipeline = DictationPipeline::new(
            late_speech(),
            Transcription::agreement(Cadence::from_millis(500, 20_000), engine),
            CallLog::default().history(),
        );

        pipeline
            .with_full_context(
                &mut RecordingReader::from_samples(&[0.1; 16_000]),
                &settings(DeliveryMode::Complete, OutputMode::Insert),
                Some(personal(&["Qwen"]).favored()),
                &ExecutionControl::for_test(),
            )
            .unwrap();

        assert_eq!(*log.lock().unwrap(), ["favor:Qwen|", "decode"]);
    }

    #[test]
    fn a_mid_press_favor_cancellation_stops_the_press() {
        let (_directory, capture) = judged_capture();
        let log = Arc::new(Mutex::new(Vec::new()));
        let sinks = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(
                Cadence::from_millis(500, 20_000),
                RecordingFavorRecognizer {
                    log: Arc::clone(&log),
                    fail_on_project: true,
                },
            ),
            (sinks.history(), sinks.cursor()),
        );
        let mut names = ProjectFavoredNames {
            calls: std::sync::atomic::AtomicUsize::new(0),
            ready_after: 1,
            matcher: personal(&["Qwen"]),
            project: vec!["cargo dot toml".to_owned()],
        };

        let result = pipeline.execute(
            settings(DeliveryMode::Streaming, OutputMode::Insert),
            PressAudio::Captured,
            &ExecutionControl::for_test(),
            &DictationEventEmitter::unsubscribed(),
            &mut names,
        );

        assert!(matches!(result, Err(DictationError::Cancelled)));
    }

    #[test]
    fn a_press_finds_its_project_once_started_and_names_it_before_it_finishes() {
        let (_directory, capture) = judged_capture();
        let mut names = ScriptedNames::new(2, "aria-stt", "Aria-STT");
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(Stream::Native, Parts(&["open aria dash s t t now"])),
            Bracketed(Arc::clone(&names.log)),
        );

        pipeline
            .execute(
                streaming(),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut names,
            )
            .unwrap();

        assert_eq!(
            *names.log.lock().unwrap(),
            ["started", "find:none", "project:/projects/aria", "finished"]
        );
    }

    #[test]
    fn a_press_announces_each_vocabulary_change_once() {
        let (_directory, capture) = judged_capture();
        let parts = &[
            "open aria dash s t t now",
            "then aria dash s t t now",
            "and aria dash s t t now",
        ];
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(Stream::Native, Parts(parts)),
            Bracketed(Arc::default()),
        );
        let mut names = ScriptedNames::new(2, "Aria-STT", "aria-stt");
        let (events, stages) = stage_events();

        pipeline
            .execute(
                streaming(),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &events,
                &mut names,
            )
            .unwrap();

        assert_eq!(
            announced(&stages),
            [VocabularyReadiness::Loading, VocabularyReadiness::Ready]
        );
    }

    fn announced(stages: &std::sync::mpsc::Receiver<DictationStage>) -> Vec<VocabularyReadiness> {
        stages
            .try_iter()
            .filter_map(|stage| match stage {
                DictationStage::Vocabulary { readiness, .. } => Some(readiness),
                _ => None,
            })
            .collect()
    }

    /// Whichever read the names get ready on, the final correction's
    /// included, the press says so before it ends.
    #[test]
    fn the_last_vocabulary_sent_is_the_one_the_correction_used() {
        for switch_at in 1..=8 {
            let (_directory, capture) = judged_capture();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::stream(Stream::Native, Parts(&["open aria dash s t t now"])),
                Bracketed(Arc::default()),
            );
            let mut names = ScriptedNames::new(switch_at, "Kubernetes", "aria-stt");
            let (events, stages) = stage_events();

            pipeline
                .execute(
                    settings(DeliveryMode::Complete, OutputMode::Insert),
                    PressAudio::Captured,
                    &ExecutionControl::for_test(),
                    &events,
                    &mut names,
                )
                .unwrap();

            if names.reads >= switch_at {
                assert_eq!(
                    announced(&stages).last(),
                    Some(&VocabularyReadiness::Ready),
                    "names ready on read {switch_at}"
                );
            }
        }
    }

    #[test]
    fn a_press_typing_only_its_owners_voice_announces_its_vocabulary() {
        let (_directory, capture) = judged_capture();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(Voice(OWN)),
            Transcription::agreement(Cadence::from_millis(500, 20_000), Answering("hello")),
            CallLog::default().history(),
        );
        let mut names = ScriptedNames::new(1, "Kubernetes", "aria-stt");
        let (events, stages) = stage_events();

        pipeline
            .execute(
                own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &events,
                &mut names,
            )
            .unwrap();

        assert_eq!(announced(&stages).last(), Some(&VocabularyReadiness::Ready));
    }

    #[test]
    fn a_press_without_a_project_announces_no_vocabulary() {
        let (events, stages) = stage_events();
        let mut press = FixedNames(Arc::default());
        let mut names = Names::new(&mut press, RecordingId(1), &events);

        names.announce();

        assert_eq!(stages.try_iter().count(), 0);
    }

    #[test]
    fn segments_after_typed_text_take_newer_names() {
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let parts = &[
            "open aria dash s t t now",
            "then aria dash s t t now",
            "and aria dash s t t now",
        ];
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(Stream::Native, Parts(parts)),
            (log.history(), log.cursor()),
        );
        let personal = Arc::default();
        let project = listed("Aria-STT");
        let later = listed("aria-stt");
        let mut names = ReadNames(|| {
            let text = delivered(&log.entries());
            if text.contains("Aria-STT") {
                Arc::clone(&later)
            } else if text.contains("open aria dash s t t") {
                Arc::clone(&project)
            } else {
                Arc::clone(&personal)
            }
        });

        let result = pipeline
            .execute(
                streaming(),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut names,
            )
            .unwrap();

        let typed = "open aria dash s t t now then Aria-STT now and aria-stt now";
        assert_eq!(result.result.text, typed);
        assert_eq!(delivered(&log.entries()), typed);
    }

    /// Complete delivery types only its final transcript, so the names
    /// ready at the end correct it.
    #[test]
    fn complete_delivery_corrects_with_the_names_ready_at_the_end() {
        let (_directory, capture) = judged_capture();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(Stream::Native, Parts(&["open aria dash s t t now"])),
            Bracketed(Arc::default()),
        );
        let mut names = ScriptedNames::new(1, "Kubernetes", "aria-stt");

        let result = pipeline
            .execute(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut names,
            )
            .unwrap();

        assert_eq!(result.result.text, "open aria-stt now");
    }

    #[test]
    fn a_symbol_split_across_segments_joins_without_touching_typed_text() {
        let (text, log) = streamed_parts(&["User underscore", "ID."], streaming());
        assert_eq!(text, "User_ID.");
        assert_eq!(delivered(&log), "User_ID.");
    }

    #[test]
    fn a_press_ending_on_a_symbol_word_still_types_it() {
        let (text, log) = streamed_parts(&["call the", "underscore"], streaming());
        assert_eq!(text, "call the underscore");
        assert_eq!(delivered(&log), "call the underscore");
    }

    #[test]
    fn a_filler_after_a_symbol_word_still_lets_it_join() {
        let (text, _) = streamed_parts(
            &["user underscore um", "id."],
            with_cleanup(streaming(), true, false),
        );
        assert_eq!(text, "user_id.");
    }

    #[test]
    fn a_symbol_opening_a_segment_joins_the_word_typed_before() {
        let (text, log) = streamed_parts(&["open src", "forward slash main."], streaming());
        assert_eq!(text, "open src/main.");
        assert_eq!(delivered(&log), "open src/main.");
    }

    #[test]
    fn a_slash_joins_the_words_beside_it_in_a_prose_app() {
        let mut settings = streaming();
        settings.application = Some(aria_platform::delivery::Application {
            name: "Notes".into(),
            bundle_id: Some("com.apple.Notes".into()),
        });
        let (text, log) = streamed_parts(&["read and forward slash", "or write."], settings);
        assert_eq!(text, "read and/or write.");
        assert_eq!(delivered(&log), "read and/or write.");
        let (text, _) = streamed_parts(&["read and forward slash", "or write."], streaming());
        assert_eq!(text, "read and /or write.");
    }

    #[test]
    fn a_symbol_opening_the_dictation_joins_the_word_after() {
        let (text, log) = streamed_parts(&["forward slash", "conf."], streaming());
        assert_eq!(text, "/conf.");
        assert_eq!(delivered(&log), "/conf.");
    }

    #[test]
    fn a_slash_the_recognizer_wrote_keeps_its_space() {
        let (text, log) = streamed_parts(&["run it", "/compact."], streaming());
        assert_eq!(text, "run it /compact.");
        assert_eq!(delivered(&log), "run it /compact.");
    }

    #[test]
    fn a_symbol_never_joins_across_a_held_sentence_end() {
        let (text, log) = streamed_parts(&["I like it.", "dot com is great."], streaming());
        assert_eq!(text, "I like it. dot com is great.");
        assert_eq!(delivered(&log), "I like it. dot com is great.");
    }

    #[test]
    fn a_number_split_across_segments_is_written_whole() {
        let (text, log) = streamed_parts(&["it costs twenty", "five dollars."], streaming());
        assert_eq!(text, "it costs $25.");
        assert_eq!(delivered(&log), "it costs $25.");
    }

    fn published_text(log: &[String]) -> String {
        let mut published = String::new();
        for entry in log {
            let Some((kind, text)) = entry.split_once(':') else {
                continue;
            };
            let attachment = match kind {
                "segment" => Attachment::Auto,
                "joined" => Attachment::Joined,
                "apart" => Attachment::Spaced,
                _ => continue,
            };
            let spacing = Spacing {
                attachment,
                ..Spacing::default()
            };
            let spaced = Caret::between(&published, "").insert_with(text, spacing);
            published.push_str(&spaced);
        }
        published
    }

    #[test]
    fn complete_delivery_publishes_segments_that_add_up_to_its_transcript() {
        let cases: [(&'static [&'static str], &str); 3] = [
            (&["it is twenty", "one apples"], "it is 21 apples"),
            (&["it is twenty", "one"], "it is 21"),
            (&["call user", "underscore id"], "call user_id"),
        ];
        for (parts, typed) in cases {
            let complete = settings(DeliveryMode::Complete, OutputMode::Insert);
            let (text, log) = streamed_parts(parts, complete);
            assert_eq!(text, typed);
            assert_eq!(published_text(&log), typed);
        }
    }

    #[test]
    fn a_number_split_across_three_segments_is_written_whole() {
        let (text, log) = streamed_parts(&["twenty", "one", "apples"], streaming());
        assert_eq!(text, "21 apples");
        assert_eq!(delivered(&log), "21 apples");
    }

    #[test]
    fn correction_belongs_to_each_operation_and_never_leaks_to_the_next() {
        let hyphen = listed("aria-stt");
        let capitals = listed("Aria-STT");
        for mode in [DeliveryMode::Complete, DeliveryMode::Streaming] {
            let (_directory, capture) = capture();
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::agreement(
                    Cadence::from_millis(100, 20_000),
                    Answering("aria dash s t t"),
                ),
                log.history(),
            );
            let cases: [(Option<&Arc<VocabularyMatcher>>, &str); 4] = [
                (Some(&hyphen), "aria-stt"),
                (Some(&capitals), "Aria-STT"),
                (None, "aria dash s t t"),
                (Some(&hyphen), "aria-stt"),
            ];
            for (matcher, expected) in cases {
                let result = pipeline
                    .execute(
                        settings(mode, OutputMode::Insert),
                        PressAudio::Captured,
                        &ExecutionControl::for_test(),
                        &DictationEventEmitter::unsubscribed(),
                        &mut FixedNames(matcher.cloned().unwrap_or_default()),
                    )
                    .unwrap();
                assert_eq!(result.result.text, expected);
                assert_eq!(
                    log.entries().last().unwrap(),
                    &format!("completed:{expected}")
                );
            }
        }
    }

    #[test]
    fn backtracking_joins_segments_only_for_opted_in_complete_delivery() {
        for (parts, original, corrected) in [
            (
                &["meet at 2", "actually 3"][..],
                "meet at 2 actually 3",
                "meet at 3",
            ),
            (
                &["send it to Ali scratch", "that to Sara"][..],
                "send it to Ali scratch that to Sara",
                "send it to Sara",
            ),
        ] {
            for mode in [DeliveryMode::Complete, DeliveryMode::Streaming] {
                for enabled in [false, true] {
                    let (_directory, capture) = judged_capture();
                    let log = CallLog::default();
                    let pipeline = DictationPipeline::new(
                        capture,
                        Transcription::stream(Stream::Native, Parts(parts)),
                        (log.history(), log.cursor()),
                    );
                    let result = pipeline
                        .run(with_cleanup(
                            settings(mode, OutputMode::InsertAndSubmit),
                            enabled,
                            true,
                        ))
                        .unwrap();
                    let expected = if enabled && mode == DeliveryMode::Complete {
                        corrected
                    } else {
                        original
                    };
                    assert_eq!(result.text, expected);
                    let log = log.entries();
                    assert_eq!(published_text(&log), original);
                    assert!(log.contains(&format!("completed:{expected}")));
                    assert!(
                        log.iter()
                            .filter(|entry| entry.starts_with("segment:"))
                            .count()
                            >= 2
                    );
                    assert_eq!(delivered(&log), expected);
                    assert_eq!(log.iter().filter(|entry| *entry == "submit").count(), 1);
                    assert_eq!(log.last().unwrap(), "submit");
                }
            }
        }
    }

    #[test]
    fn backtracking_waits_for_agreement_segments_to_complete() {
        for mode in [DeliveryMode::Complete, DeliveryMode::Streaming] {
            let (capture, engine) = scripted(
                SPEECH,
                &[
                    (SPEECH, "meet at 2"),
                    (SPEECH, "meet at 2"),
                    (SPEECH, "meet at 2 actually 3"),
                ],
                Hypothesis::new("meet at 2 actually 3"),
            );
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::agreement(Cadence::from_millis(100, 20_000), engine),
                (log.history(), log.cursor()),
            );
            let result = pipeline
                .run(with_cleanup(settings(mode, OutputMode::Insert), true, true))
                .unwrap();
            let expected = if mode == DeliveryMode::Complete {
                "meet at 3"
            } else {
                "meet at 2 actually 3"
            };
            assert_eq!(result.text, expected);
            let log = log.entries();
            assert!(log.contains(&"segment:meet at 2".to_owned()));
            assert!(log.contains(&"segment:actually 3".to_owned()));
            assert!(log.contains(&format!("completed:{expected}")));
            assert_eq!(delivered(&log), expected);
        }
    }

    #[test]
    fn streamed_cleanup_and_number_formatting_follow_the_press_language() {
        for (language, expected) in [
            ("auto", "um meet at twenty one for P0"),
            ("de", "um meet at twenty one for P0"),
            ("en", "meet at 21 for P0"),
        ] {
            let (_directory, capture) = judged_capture();
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::stream(
                    Stream::Native,
                    Parts(&["um meet at twenty", "one for P", "0"]),
                ),
                (log.history(), log.cursor()),
            );
            let mut settings = with_cleanup(streaming(), true, false);
            settings.stt_language = language.parse().unwrap();
            let result = pipeline.run(settings).unwrap();
            assert_eq!(result.text, expected, "{language}");
            assert_eq!(delivered(&log.entries()), expected, "{language}");
        }
    }

    #[test]
    fn completion_layers_are_ordered_optional_and_skip_streaming() {
        for mode in [DeliveryMode::Complete, DeliveryMode::Streaming] {
            for enabled in [false, true] {
                let (_directory, capture) = judged_capture();
                let log = CallLog::default();
                let calls = Mutex::new(Vec::new());
                let layer = FinalLayer(|text: &mut String, _: &CancelToken| {
                    calls.lock().unwrap().push(text.clone());
                    *text = "Meet at 3".to_owned();
                    Ok(())
                });
                let punctuation = FinalLayer(|text: &mut String, _: &CancelToken| {
                    text.push('.');
                    Ok(())
                });
                let pipeline = DictationPipeline::new(
                    capture,
                    Transcription::stream(Stream::Native, Parts(&["um meet at 2", "actually 3"])),
                    (log.history(), log.cursor()),
                )
                .rewriting(
                    Rewrites::new()
                        .with(enabled.then_some(layer))
                        .with(enabled.then_some(punctuation)),
                );
                let result = pipeline
                    .run(with_cleanup(
                        settings(mode, OutputMode::Insert),
                        true,
                        false,
                    ))
                    .unwrap();
                let applied = enabled && mode == DeliveryMode::Complete;
                let original = "meet at 2 actually 3";
                let expected = if applied { "Meet at 3." } else { original };
                assert_eq!(result.text, expected);
                let calls = calls.lock().unwrap();
                assert_eq!(calls.len(), usize::from(applied));
                if applied {
                    assert_eq!(calls[0], original);
                }
                let log = log.entries();
                assert_eq!(published_text(&log), original);
                assert!(log.contains(&format!("completed:{expected}")));
                assert_eq!(delivered(&log), expected);
            }
        }
    }

    #[test]
    fn transcribing_a_recording_runs_every_cleanup_pass() {
        let (_directory, capture) = capture();
        let layer = FinalLayer(|text: &mut String, _: &CancelToken| {
            assert_eq!(text, "meet at 3");
            *text = "Meet at 3.".to_owned();
            Ok(())
        });
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("um meet at 2 actually 3")),
            UnreachableSink,
        )
        .rewriting(Rewrites::new().with(layer));
        let every_pass = Cleanup {
            enabled: true,
            fillers: true,
            backtrack: true,
            llm: true,
            target: None,
        };
        let mut recording = RecordingReader::from_samples(&[0.5; 1600]);
        let cancel = CancelToken::new();
        assert_eq!(
            pipeline
                .transcribe(
                    &mut recording,
                    &Language::ENGLISH,
                    false,
                    None,
                    &FavoredWords::default(),
                    &every_pass,
                    "test",
                    &cancel,
                )
                .unwrap()
                .transcript
                .as_str(),
            "Meet at 3."
        );
    }

    #[test]
    fn completion_layer_cancellation_and_unrelated_errors_prevent_delivery() {
        for cancelled in [true, false] {
            let (_directory, capture) = capture();
            let log = CallLog::default();
            let layer = FinalLayer(move |text: &mut String, _: &CancelToken| {
                *text = "never deliver this".to_owned();
                Err(if cancelled {
                    TranscriptionError::Cancelled
                } else {
                    TranscriptionError::NoNativeStream
                })
            });
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::complete(Answering("meet at 2 actually 3")),
                (log.history(), log.cursor()),
            )
            .rewriting(Rewrites::new().with(layer));
            let result = pipeline.run(with_cleanup(
                settings(DeliveryMode::Complete, OutputMode::InsertAndSubmit),
                true,
                true,
            ));
            if cancelled {
                assert!(matches!(result, Err(DictationError::Cancelled)));
            } else {
                assert!(matches!(result, Err(DictationError::Transcription(_))));
            }
            assert!(log.entries().iter().all(|entry| {
                !entry.starts_with("completed:")
                    && !entry.starts_with("deliver:")
                    && entry != "submit"
            }));
        }
    }

    struct CountPreparations(std::sync::atomic::AtomicUsize);

    impl Layer for CountPreparations {
        fn apply(&self, _: &mut String, _: &CancelToken) -> Result<(), TranscriptionError> {
            Ok(())
        }

        fn prepare(&self) {
            self.0.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        }
    }

    #[test]
    fn a_press_warms_the_model_only_when_its_transcript_will_reach_it() {
        for (mode, cleanup, warmed) in [
            (DeliveryMode::Complete, true, 1),
            (DeliveryMode::Complete, false, 0),
            (DeliveryMode::Streaming, true, 0),
        ] {
            let model = CountPreparations(std::sync::atomic::AtomicUsize::new(0));
            let (_directory, capture) = judged_capture();
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::stream(Stream::Native, Parts(&["please meet me", "at the office"])),
                (log.history(), log.cursor()),
            )
            .rewriting(Rewrites::new().with(Some(&model)));
            pipeline
                .run(with_cleanup(
                    settings(mode, OutputMode::Insert),
                    cleanup,
                    false,
                ))
                .unwrap();
            assert_eq!(
                model.0.load(std::sync::atomic::Ordering::Relaxed),
                warmed,
                "{mode:?}, cleanup {cleanup}"
            );
        }
    }

    #[test]
    fn cleanup_failure_retains_deterministic_text_and_reports_only_its_category() {
        let diagnostics = CapturedLogs::start(tracing::Level::WARN);
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let layer = FinalLayer(|text: &mut String, _: &CancelToken| {
            assert_eq!(text, "meet Alice at 3");
            *text = "untrusted partial response".to_owned();
            Err(super::super::LlmCleanupError::Timeout.into())
        });
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("um meet Alice at 2 actually 3")),
            (log.history(), log.cursor()),
        )
        .rewriting(Rewrites::new().with(layer));
        let result = pipeline
            .run(with_cleanup(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                true,
                true,
            ))
            .unwrap();
        assert_eq!(result.text, "meet Alice at 3");
        let log = log.entries();
        assert!(log.contains(&format!("completed:{}", result.text)));
        assert!(log.contains(&format!("deliver:{}", result.text)));
        let diagnostics = diagnostics.text();
        assert_eq!(diagnostics.lines().count(), 1);
        assert!(diagnostics.contains("category=\"timeout\""));
        assert!(!diagnostics.contains("Alice"));
        assert!(!diagnostics.contains("untrusted"));
    }

    #[test]
    fn cleanup_runs_before_snapshot_correction_and_retains_its_changes() {
        for (heard, expected_text) in [
            ("um run aria dash tts", "run aria-tts"),
            ("um run", "run"),
            ("um open aria dash kit", "open aria-kit"),
        ] {
            let (_directory, capture) = capture();
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::stream(
                    Stream::Agreement {
                        cadence: Cadence::from_millis(100, 20_000),
                        opening: WindowOpening::Anywhere,
                        decodes_any_length: true,
                    },
                    Answering(heard),
                ),
                (log.history(), log.cursor()),
            );
            let matcher = Arc::new(
                aria_kit::transcription::layer::vocabulary::VocabularyMatcher::compile(
                    &[aria_kit::transcription::layer::vocabulary::Term {
                        canonical: "aria-kit".into(),
                        priority: 1,
                    }],
                    aria_kit::transcription::layer::vocabulary::PersonalRules::new(
                        vec![],
                        vec![("aria dash tts".into(), "aria-tts".into())],
                    ),
                )
                .unwrap(),
            );
            let control = ExecutionControl::for_test();
            let settings = with_cleanup(
                settings(DeliveryMode::Streaming, OutputMode::Insert),
                true,
                false,
            );

            let result = pipeline.execute(
                settings,
                PressAudio::Captured,
                &control,
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::clone(&matcher)),
            );

            assert_eq!(result.unwrap().result.text, expected_text);
        }
    }

    #[test]
    fn streaming_completion_keeps_segment_corrections_across_the_final_drain() {
        for fail in [false, true] {
            let control = ExecutionControl::for_test();
            let events = DictationEventEmitter::unsubscribed();
            let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
            let mut published =
                Published::new(&settings, no_terms(), &control, &events, Instant::now());
            let log = CallLog::default();
            let mut sinks = (
                log.history(),
                Cursor::new(RecordingDelivery {
                    log: log.clone(),
                    fail,
                }),
            );
            sinks.dictation_started(&settings, &control).unwrap();
            let capture = control
                .start_recording(settings.delivery_mode, settings.route, &events)
                .unwrap();
            let whole = Transcript::new("db2 run db2").unwrap();
            for (text, corrected) in [
                ("d b", None),
                ("two", None),
                ("run d b two", Some("run db2")),
            ] {
                let heard = heard(text);
                publish_corrected(&mut published, heard, corrected.unwrap_or(text), &mut sinks)
                    .unwrap();
            }
            assert_eq!(capture.should_stop(), fail);
            let result = published.finish(finished(whole), false, &mut sinks);
            if fail {
                assert!(matches!(result, Err(DictationError::Delivery(_))));
            } else {
                assert_eq!(
                    result.unwrap().finished.transcript.as_str(),
                    "d b two run db2"
                );
            }
            let log = log.entries();
            assert_eq!(
                log.iter()
                    .filter(|entry| entry.starts_with("completed:"))
                    .collect::<Vec<_>>(),
                [&"completed:d b two run db2".to_owned()]
            );
            if fail {
                assert_eq!(
                    log.iter()
                        .filter(|entry| entry.starts_with("deliver:"))
                        .count(),
                    1
                );
            } else {
                assert_eq!(delivered(&log), "d b two run db2");
            }
        }
    }

    fn ghost_events() -> (
        DictationEventEmitter,
        std::sync::mpsc::Receiver<GhostSnapshot>,
    ) {
        let (send, receive) = std::sync::mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let super::super::DictationEvent::Ghost(ghost) = event {
                let _ = send.send(ghost);
            }
        });
        (events, receive)
    }

    #[test]
    fn streaming_ghosts_preview_at_the_caret_and_clear_once_typed() {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let mut sinks = (CallLog::default().history(), Cursor::new(PlacedDelivery));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        published.delivery.provisional("turn lift", &sinks);

        let heard = heard("turn left");
        publish_corrected(&mut published, heard, "turn left", &mut sinks).unwrap();
        published.delivery.provisional("", &sinks);
        drop(published);
        drop(events);

        let ghosts: Vec<_> = ghosts.iter().collect();
        assert_eq!(ghosts.len(), 2);
        assert_eq!(ghosts[0].text.as_ref(), "turn lift");
        assert_eq!(
            ghosts[0].placement.as_ref().map(|placed| placed.caret),
            Some(PLACED)
        );
        assert_eq!(ghosts[1].text.as_ref(), "");
        assert!(ghosts[1].placement.is_none());
    }

    #[test]
    fn streaming_ghost_spaces_after_typed_or_existing_words() {
        for output in [OutputMode::Insert, OutputMode::InsertAndSubmit] {
            let (events, ghosts) = ghost_events();
            let control = ExecutionControl::for_test();
            let mut sinks =
                paced_sinks(|log| PacedDelivery::new(log).with_caret(Caret::between("hello", "")));
            let mut published = start_stream(output, &mut sinks, &control, &events);

            published.delivery.provisional("world", &sinks);
            publish_corrected(&mut published, heard("world"), "world", &mut sinks).unwrap();
            published.delivery.provisional("", &sinks);
            run_paced(&mut published, &mut sinks);

            published.delivery.provisional("again", &sinks);
            drop(published);
            drop(events);

            let ghosts: Vec<_> = ghosts.iter().collect();
            assert_eq!(
                ghosts.first().unwrap().text.as_ref(),
                " world",
                "{output:?}"
            );
            assert_eq!(ghosts.last().unwrap().text.as_ref(), " again", "{output:?}");
            assert_eq!(ghosts.last().unwrap().typed_scalars, 0, "{output:?}");
        }
    }

    #[test]
    fn deferred_words_stay_in_the_ghost_until_they_are_typed() {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let mut sinks = (CallLog::default().history(), Cursor::new(PlacedDelivery));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);

        let first = heard("open user underscore");
        publish_corrected(&mut published, first, "open user underscore", &mut sinks).unwrap();
        // A gate that hides its part leaves the deferred words showing.
        published.delivery.provisional("", &sinks);
        published.delivery.provisional("id", &sinks);
        let next = heard("id");
        publish_corrected(&mut published, next, "id", &mut sinks).unwrap();
        drop(published);
        drop(events);

        let texts: Vec<_> = ghosts.iter().map(|ghost| ghost.text.to_string()).collect();
        assert_eq!(texts, [" underscore", " underscore id", ""]);
    }

    #[test]
    fn a_filler_only_segment_clears_the_provisional_caption() {
        let (events, snapshots) = caption_events();
        let control = ExecutionControl::for_test();
        let mut sinks = (CallLog::default().history(), Cursor::new(PlacedDelivery));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);

        published.delivery.provisional("um", &sinks);
        publish_corrected(&mut published, heard("um"), "", &mut sinks).unwrap();
        drop(published);
        drop(events);

        let snapshots: Vec<_> = snapshots.iter().collect();
        assert_eq!(snapshots.len(), 2);
        assert_eq!(snapshots[0].provisional.as_ref(), "um");
        assert_eq!(snapshots[1].provisional.as_ref(), "");
    }

    #[test]
    fn deferred_words_do_not_flicker_the_ghost_or_duplicate_in_captions() {
        let (events, received) = std::sync::mpsc::channel();
        let emitter = DictationEventEmitter::forwarded_by(move |event| {
            let _ = events.send(event);
        });
        let control = ExecutionControl::for_test();
        let mut sinks = (CallLog::default().history(), Cursor::new(PlacedDelivery));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &emitter);

        published
            .delivery
            .provisional("open user underscore", &sinks);
        publish_corrected(
            &mut published,
            heard("open user underscore"),
            "open user underscore",
            &mut sinks,
        )
        .unwrap();
        published
            .publish_after_pause(Pause::Heard, Instant::now(), &mut sinks)
            .unwrap();
        drop(published);
        drop(emitter);

        let all: Vec<_> = received.iter().collect();
        let ghosts: Vec<_> = all
            .iter()
            .filter_map(|event| match event {
                super::super::DictationEvent::Ghost(ghost) => Some(ghost.text.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(ghosts, ["open user underscore", " underscore", ""]);

        for event in &all {
            if let super::super::DictationEvent::Caption(caption) = event {
                assert!(
                    !(caption.finalized.ends_with("underscore")
                        && caption.provisional.as_ref() == "underscore"),
                    "duplicate deferred word in caption: finalized={:?} provisional={:?}",
                    caption.finalized,
                    caption.provisional
                );
            }
        }
    }

    #[test]
    fn deferred_words_leave_the_ghost_when_a_pause_types_them() {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let mut sinks = (CallLog::default().history(), Cursor::new(PlacedDelivery));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);

        let heard = heard("twenty");
        publish_corrected(&mut published, heard, "twenty", &mut sinks).unwrap();
        published
            .publish_after_pause(Pause::Heard, Instant::now(), &mut sinks)
            .unwrap();
        drop(published);
        drop(events);

        let texts: Vec<_> = ghosts.iter().map(|ghost| ghost.text.to_string()).collect();
        assert_eq!(texts, ["20", ""]);
    }

    #[test]
    fn the_caption_shows_deferred_words_as_provisional() {
        let (events, snapshots) = caption_events();
        let control = ExecutionControl::for_test();
        let mut sinks = (CallLog::default().history(), Cursor::new(PlacedDelivery));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);

        let heard = heard("open user underscore");
        publish_corrected(&mut published, heard, "open user underscore", &mut sinks).unwrap();
        drop(published);
        drop(events);

        let last = snapshots.iter().last().unwrap();
        assert_eq!(last.finalized.as_ref(), "open user");
        assert_eq!(last.provisional.as_ref(), "underscore");
    }

    fn paced_sinks(
        delivery: impl FnOnce(CallLog) -> PacedDelivery,
    ) -> (RecordingSink, Cursor<PacedDelivery>) {
        let log = CallLog::default();
        (log.history(), Cursor::new(delivery(log)))
    }

    fn run_paced<N: PressNames, S>(published: &mut Published<'_, N>, sinks: &mut S)
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        let mut now = Instant::now();
        for _ in 0..1_000 {
            let Some(due) = sinks.next_due(now) else {
                return;
            };
            now = due.max(now);
            published.delivery.advance(now, sinks);
        }
        panic!("the pacer never settled");
    }

    #[test]
    fn paced_letters_solidify_in_the_ghost_where_it_was_placed() {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let settings = DictationSettings {
            application: Some(aria_platform::delivery::Application {
                name: "Slack".into(),
                bundle_id: Some("com.tinyspeck.slackmacgap".into()),
            }),
            ..settings(DeliveryMode::Streaming, OutputMode::Insert)
        };
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let mut sinks = paced_sinks(PacedDelivery::new);
        sinks.dictation_started(&settings, &control).unwrap();

        let heard = heard("hello world");
        publish_corrected(&mut published, heard, "hello world", &mut sinks).unwrap();
        run_paced(&mut published, &mut sinks);
        drop(published);
        drop(events);

        let ghosts: Vec<_> = ghosts.iter().collect();
        let (last, solidifying) = ghosts.split_last().unwrap();
        assert!(last.text.is_empty());
        assert!(solidifying.len() > 3, "{ghosts:?}");
        assert_eq!(solidifying[0].typed_scalars, 0);
        for (ghost, next) in solidifying.iter().zip(&solidifying[1..]) {
            assert!(next.typed_scalars > ghost.typed_scalars);
        }
        for ghost in solidifying {
            assert_eq!(ghost.text.as_ref(), "hello world");
            assert_eq!(
                ghost.placement.as_ref().map(|placed| placed.caret),
                Some(PLACED)
            );
        }
    }

    fn finish_with_ghosts(elapsed: Duration) -> Vec<String> {
        let log = CallLog::default();
        let shown = log.clone();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let super::super::DictationEvent::Ghost(ghost) = event {
                shown.push(format!("ghost:{}:{}", ghost.typed_scalars, ghost.text));
            }
        });
        let control = ExecutionControl::for_test();
        let mut sinks = (log.history(), Cursor::new(PacedDelivery::new(log.clone())));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        let start = Instant::now();
        sinks.1.set_post_time(start);
        let text = "red green blue yellow";
        publish_corrected(&mut published, heard(text), text, &mut sinks).unwrap();
        sinks.1.set_post_time(start + elapsed);
        published
            .finish(finished(Transcript::new(text).unwrap()), false, &mut sinks)
            .unwrap();
        log.entries()
            .into_iter()
            .filter(|entry| entry.starts_with("ghost:") || entry.starts_with("deliver:"))
            .collect()
    }

    #[test]
    fn finishing_a_press_advances_the_ghost_until_the_last_post() {
        assert_eq!(
            finish_with_ghosts(Duration::ZERO),
            [
                "ghost:0:red green blue yellow",
                "deliver:red",
                "ghost:3:red green blue yellow",
                "deliver: green",
                "ghost:9:red green blue yellow",
                "deliver: blue",
                "ghost:14:red green blue yellow",
                "deliver: yellow",
                "ghost:0:",
            ]
        );
    }

    #[test]
    fn finishing_with_all_words_due_clears_the_ghost_after_one_post() {
        assert_eq!(
            finish_with_ghosts(Duration::from_secs(1)),
            [
                "ghost:0:red green blue yellow",
                "deliver:red green blue yellow",
                "ghost:0:",
            ]
        );
    }

    #[test]
    fn a_lagging_transition_recovers_ghost_placement_before_pacing_the_next_segment() {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let settings = DictationSettings {
            application: Some(aria_platform::delivery::Application {
                name: "Slack".into(),
                bundle_id: Some("com.tinyspeck.slackmacgap".into()),
            }),
            ..settings(DeliveryMode::Streaming, OutputMode::Insert)
        };
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let pending = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let mut sinks = paced_sinks(|log| PacedDelivery::lagging(log, Arc::clone(&pending)));
        sinks.dictation_started(&settings, &control).unwrap();

        publish_corrected(&mut published, heard("red"), "red", &mut sinks).unwrap();
        let mut now = Instant::now() + Duration::from_secs(1);
        published.delivery.advance(now, &mut sinks);
        assert!(sinks.1.backlog().unwrap().keep_placement);

        // Segment 2 arrives while segment 1's final keystroke still lags.
        publish_corrected(
            &mut published,
            heard("blue green"),
            "blue green",
            &mut sinks,
        )
        .unwrap();
        pending.store(false, std::sync::atomic::Ordering::Relaxed);
        now += Duration::from_millis(60);
        published.delivery.advance(now, &mut sinks);
        drop(published);
        drop(events);

        let placed_blue = ghosts
            .iter()
            .any(|ghost| ghost.text.contains("blue") && ghost.placement.is_some());
        assert!(placed_blue, "segment 2 never recovered ghost placement");
    }

    #[test]
    fn the_next_pacing_wake_clears_a_placed_ghost_when_the_app_loses_focus() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let pending = Arc::new(AtomicBool::new(false));
        let focused = Arc::new(AtomicBool::new(true));
        let mut sinks = paced_sinks(|log| {
            PacedDelivery::lagging(log, Arc::clone(&pending)).with_focus(Arc::clone(&focused))
        });
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);

        let start = Instant::now();
        publish_corrected(&mut published, heard("red green"), "red green", &mut sinks).unwrap();
        published.delivery.provisional("blue", &sinks);
        let first = published.delivery.next_due(start, &sinks).unwrap();
        published.delivery.advance(first, &mut sinks);
        let visible = ghosts.try_iter().last().unwrap();
        assert_eq!(visible.text.as_ref(), "red green blue");
        assert!(visible.typed_scalars > 0);
        assert!(visible.placement.is_some());
        assert!(pending.load(Ordering::Relaxed));

        let next = published.delivery.next_due(first, &sinks).unwrap();
        published.delivery.advance(next, &mut sinks);
        assert!(ghosts.try_recv().is_err(), "the same app still has focus");

        let due = published.delivery.next_due(next, &sinks).unwrap();
        focused.store(false, Ordering::Relaxed);
        published.delivery.advance(due, &mut sinks);

        let cleared = ghosts.try_iter().last().expect("ghost stayed visible");
        assert_eq!(cleared.recording, visible.recording);
        assert!(cleared.placement.is_none());
    }

    #[test]
    fn segments_while_waiting_on_the_person_emit_no_ghost() {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let mut sinks = (
            CallLog::default().history(),
            Cursor::new(FailsAfter {
                typed: 0,
                refusal: || DeliveryError::TextSelected,
                delivered: std::sync::atomic::AtomicUsize::new(0),
            }),
        );
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);

        publish_corrected(&mut published, heard("hello"), "hello", &mut sinks).unwrap();
        publish_corrected(&mut published, heard("world"), "world", &mut sinks).unwrap();
        published.delivery.provisional("again", &sinks);
        drop(published);
        drop(events);

        assert!(ghosts.iter().all(|ghost| ghost.text.is_empty()));
    }

    #[test]
    fn a_paced_segment_counts_as_delivered_once_its_last_letter_types() {
        let (events, stages) = stage_events();
        let control = ExecutionControl::for_test();
        let mut sinks = paced_sinks(PacedDelivery::new);
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);

        publish_corrected(&mut published, heard("red"), "red", &mut sinks).unwrap();
        publish_corrected(&mut published, heard("green"), "green", &mut sinks).unwrap();
        assert!(delivery_stages(stages.try_iter()).is_empty());

        run_paced(&mut published, &mut sinks);

        assert_eq!(
            delivery_stages(stages.try_iter()),
            vec![DictationStage::SegmentDelivered; 2]
        );
    }

    #[test]
    fn a_segment_that_fails_to_type_clears_its_ghost_for_good() {
        let (events, ghosts) = ghost_events();
        let control = ExecutionControl::for_test();
        let mut sinks = (
            CallLog::default().history(),
            Cursor::new(FailsAfter {
                typed: 0,
                refusal: || DeliveryError::TargetUnavailable,
                delivered: std::sync::atomic::AtomicUsize::new(0),
            }),
        );
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        published.delivery.provisional("red", &sinks);

        let heard = heard("red");
        publish_corrected(&mut published, heard, "red", &mut sinks).unwrap();
        // The recording drains after the failure, so previews keep arriving.
        published.delivery.provisional("red green", &sinks);
        drop(published);
        drop(events);

        let texts: Vec<_> = ghosts.iter().map(|ghost| ghost.text.to_string()).collect();
        assert_eq!(texts, ["red", ""]);
    }

    #[test]
    fn own_voice_shows_ghost_words_once_the_owner_is_heard() {
        for (voice, shown) in [(OWN, true), (OTHER, false)] {
            let (capture, engine) = scripted(
                SPEECH,
                &[(SPEECH, "turn lift")],
                Hypothesis::new("turn left"),
            );
            let pipeline = filtered_pipeline(
                capture,
                diarizer(Voice(voice)),
                Transcription::agreement(Cadence::from_millis(500, 20_000), engine),
                CallLog::default().history(),
            );
            let (events, ghosts) = ghost_events();
            let settings = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));

            let _ = pipeline.run_observed(settings, &events);
            drop(events);

            let ghosts: Vec<_> = ghosts.iter().collect();
            assert_eq!(
                ghosts.iter().any(|ghost| !ghost.text.is_empty()),
                shown,
                "{voice:?}"
            );
        }
    }

    const OTHER_LEVEL: f32 = 0.2;
    const OTHER_SPEECH: &[f32] = &[OTHER_LEVEL; 32_000];
    const OWN_SPEECH: &[f32] = &[0.5; 48_000];
    const PAUSE: &[f32] = &[0.0; 16_000];

    /// Hears the owner in loud samples and another voice in softer ones, so
    /// a window that mixes both scores in between, as a real one does.
    struct VoiceByLevel;

    impl Embedder for VoiceByLevel {
        fn embed(&mut self, window: &[f32]) -> Result<Option<Vec<f32>>, SpeakerError> {
            let own = window.iter().filter(|sample| **sample >= 0.4).count();
            let other = window
                .iter()
                .filter(|sample| (0.1..0.4).contains(*sample))
                .count();
            if own + other < 8_000 {
                return Ok(None);
            }
            Ok(crate::speaker::normalized(vec![own as f32, other as f32]))
        }

        fn dimension(&self) -> usize {
            2
        }
    }

    /// A press whose decoder hears nothing while `steps` play, then
    /// finalizes `last` all at once: a decoder that fell behind.
    fn late_press(
        opening: &'static [f32],
        steps: &'static [(&'static [f32], &'static str)],
        last: Hypothesis,
    ) -> (
        Result<DictationResult, DictationError>,
        Vec<String>,
        Vec<String>,
    ) {
        let (capture, engine) = scripted(opening, steps, last);
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(VoiceByLevel),
            Transcription::agreement(Cadence::from_millis(100, 20_000), engine),
            (log.history(), log.cursor()),
        );
        let (events, ghosts) = ghost_events();
        let settings = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));
        let result = pipeline.run_observed(settings, &events);
        drop(events);
        let ghosts = ghosts.iter().map(|ghost| ghost.text.to_string()).collect();
        (result, log.entries(), ghosts)
    }

    #[test]
    fn a_late_segment_types_only_the_owners_words_after_a_pause() {
        let (result, log, ghosts) = late_press(
            OTHER_SPEECH,
            &[(PAUSE, ""), (OWN_SPEECH, "")],
            timed(
                "hey there hello world",
                &[(0.2, 0.8), (1.0, 1.8), (3.2, 4.0), (4.5, 5.5)],
            ),
        );

        assert_eq!(result.unwrap().text, "hello world");
        assert_eq!(delivered(&log), "hello world");
        assert!(ghosts.iter().all(|ghost| !ghost.contains("hey")));
    }

    #[test]
    fn a_join_across_voices_types_the_supported_letters_without_submitting() {
        for (pause, output) in [
            (3_200, OutputMode::InsertAndSubmit),
            (6_400, OutputMode::Insert),
            (9_600, OutputMode::InsertAndSubmit),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("voices.wav");
            let audio = runs_of(&[(0.5, 40_000), (0.0, pause), (OTHER_LEVEL, 94_400 - pause)]);
            let clip = aria_kit::audio::Clip::new(16_000, audio).unwrap();
            aria_kit::audio::write_wav(&path, &clip).unwrap();
            let capture =
                WavReplayCapture::new(Duration::from_secs(10), &path, ReplayPace::Lockstep)
                    .unwrap();
            let log = CallLog::default();
            let engine = Hypotheses(|samples| {
                Ok(if samples.len() < 128_000 {
                    timed("P Q", &[(0.0, 2.4), (3.4, 3.95)])
                } else {
                    timed("P-Q-R-S-T", &[(0.0, 7.95)])
                })
            });
            let pipeline = filtered_pipeline(
                capture,
                diarizer(VoiceByLevel),
                Transcription::agreement(Cadence::from_millis(4_000, 20_000), engine),
                (log.history(), log.cursor()),
            );
            let control = ExecutionControl::for_test();
            let events = DictationEventEmitter::forwarded_by({
                let control = Arc::clone(&control);
                move |event| {
                    if output == OutputMode::Insert
                        && matches!(
                            event,
                            super::super::DictationEvent::Stage(DictationStage::SegmentDelivered)
                        )
                    {
                        assert!(control.take_return());
                    }
                }
            });
            let result = pipeline.execute(
                own_voice_only(settings(DeliveryMode::Streaming, output)),
                PressAudio::Captured,
                &control,
                &events,
                &mut FixedNames(Arc::default()),
            );

            assert!(matches!(
                result,
                Err(DictationError::TranscriptionIncomplete(pending))
                    if pending.review().is_none()
            ));
            let entries = log.entries();
            assert_eq!(delivered(&entries), "P");
            if output == OutputMode::Insert {
                assert!(control.return_dropped());
            }
            assert!(entries.iter().all(|entry| {
                !entry.starts_with("completed") && entry != "submit" && entry != "return"
            }));
        }
    }

    #[test]
    fn a_late_untimed_segment_over_two_voices_is_kept_out() {
        let (result, log, _) = late_press(
            OTHER_SPEECH,
            &[(PAUSE, ""), (OWN_SPEECH, "")],
            Hypothesis::new("hey hello"),
        );

        assert!(matches!(result, Err(DictationError::NoSpeech)));
        assert_eq!(delivered(&log), "");
    }

    #[test]
    fn an_owner_prefix_submits_only_when_the_untimed_tail_is_another_voice() {
        for (source, submits) in [(16_000..99_200, false), (64_000..99_200, true)] {
            let model = Operations(move |_: &CancelToken| {
                let later = TranscriptSegment::new("later", None)
                    .unwrap()
                    .with_source_window(source.clone())
                    .unwrap();
                source_for_segments(
                    "remote",
                    vec![timed_segment("send", 0..16_000), later],
                    "send later",
                    Arc::default(),
                )
            });
            let log = CallLog::default();
            let audio = runs_of(&[(0.5, 40_000), (0.0, 19_200), (OTHER_LEVEL, 40_000)]);
            let pipeline = filtered_pipeline(
                Finished(audio),
                diarizer(VoiceByLevel),
                Transcription::<_, Streaming>::delegated(model),
                (log.history(), log.cursor()),
            );
            let result = pipeline.run(own_voice_only(settings(
                DeliveryMode::Streaming,
                OutputMode::InsertAndSubmit,
            )));

            let entries = log.entries();
            assert_eq!(delivered(&entries), "send");
            assert!(entries.iter().all(|entry| !entry.contains("later")));
            if submits {
                assert_eq!(result.unwrap().text, "send");
                assert_eq!(entries.iter().filter(|entry| *entry == "submit").count(), 1);
            } else {
                assert!(matches!(
                    result,
                    Err(DictationError::TranscriptionIncomplete(pending))
                        if pending.review().is_none()
                ));
                assert!(entries.iter().all(|entry| {
                    !entry.starts_with("completed") && entry != "submit" && entry != "return"
                }));
            }
        }
    }

    /// A recording of `samples`, finished before the press reads it.
    struct Finished(Vec<f32>);

    impl AudioCapture for Finished {
        fn start(
            &self,
            _mode: RecordingMode,
            _source: Source,
            _stop: StopSignal,
        ) -> Result<RecordingReader, CaptureError> {
            let (recording, mut writer) = Recording::open();
            writer.push(&self.0);
            writer.finish();
            Ok(recording)
        }
    }

    /// What a decoder hears in `samples`: "own" in the owner's loud
    /// samples and "other" in softer ones. `inputs` records whether each
    /// decode held the other voice.
    fn hear_levels(samples: &[f32], inputs: &Mutex<Vec<bool>>) -> Hypothesis {
        let other = samples.iter().any(|sample| (0.1..0.4).contains(sample));
        inputs.lock().unwrap().push(other);
        let own = samples.iter().any(|sample| *sample >= 0.4);
        let heard: Vec<&str> = [(other, "other"), (own, "own")]
            .into_iter()
            .filter_map(|(heard, word)| heard.then_some(word))
            .collect();
        Hypothesis::new(heard.join(" "))
    }

    /// Hears levels in samples.
    fn levels(inputs: Arc<Mutex<Vec<bool>>>) -> impl Recognizer {
        Hypotheses(move |samples| Ok(hear_levels(samples, &inputs)))
    }

    #[test]
    fn bounded_owner_decodes_do_not_complete_a_spelling_over_unverified_speech() {
        let audio = runs_of(&[(0.5, 20_000), (0.0, PAUSE.len()), (0.5, 4_000)]);
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            Finished(audio.clone()),
            diarizer(VoiceByLevel),
            Transcription::stream(
                Stream::Agreement {
                    cadence: Cadence::from_millis(500, 1250),
                    opening: WindowOpening::Anywhere,
                    decodes_any_length: false,
                },
                Hypotheses(|samples| {
                    Ok(if samples.len() == 20_000 {
                        timed("P Q", &[(0.0, 1.0), (1.0, 1.25)])
                    } else {
                        timed("P-Q-R", &[(0.0, 2.5)])
                    })
                }),
            ),
            (log.history(), log.cursor()),
        );
        let owner = pipeline
            .transcribed(
                &mut RecordingReader::from_samples(&OWN_SPEECH[..audio.len()]),
                true,
                &CancelToken::never(),
            )
            .unwrap();
        assert_eq!(owner.transcript.as_str(), "P Q R");
        for result in [
            pipeline
                .transcribed(
                    &mut RecordingReader::from_samples(&audio),
                    true,
                    &CancelToken::never(),
                )
                .map(|heard| heard.transcript.into_text()),
            pipeline
                .run(own_voice_only(settings(
                    DeliveryMode::Complete,
                    OutputMode::InsertAndSubmit,
                )))
                .map(|heard| heard.text),
        ] {
            assert!(matches!(
                result,
                Err(DictationError::TranscriptionIncomplete(pending))
                    if pending.review().is_none()
            ));
        }
        assert_eq!(log.entries(), ["prepare:InsertAndSubmit"]);
    }

    #[test]
    fn complete_context_preserves_timed_owner_words_before_filtering() {
        let source = [OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();
        let full_inputs = Arc::new(Mutex::new(Vec::new()));
        let log = CallLog::default();
        // Times words differently once it hears the other voice too.
        let context_sensitive = Hypotheses({
            let full_inputs = Arc::clone(&full_inputs);
            move |samples: &[f32]| {
                let full = samples.iter().any(|sample| (0.1..0.4).contains(sample));
                full_inputs.lock().unwrap().push(full);
                Ok(if full {
                    timed("other first second", &[(0.2, 1.2), (3.2, 3.8), (4.2, 5.0)])
                } else {
                    timed("second", &[(0.1, 0.5)])
                })
            }
        });
        let pipeline = filtered_pipeline(
            Finished(source),
            diarizer(VoiceByLevel),
            Transcription::complete(context_sensitive),
            (log.history(), log.cursor()),
        );

        let result = pipeline
            .run(own_voice_only(settings(
                DeliveryMode::Complete,
                OutputMode::Insert,
            )))
            .unwrap();

        assert_eq!(result.text, "first second");
        assert_eq!(delivered(&log.entries()), "first second");
        assert_eq!(*full_inputs.lock().unwrap(), [true]);
        assert!(log.entries().iter().all(|entry| !entry.contains("other")));
    }

    #[test]
    fn complete_context_publishes_the_number_the_press_ends_on() {
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            Finished([OTHER_SPEECH, PAUSE, OWN_SPEECH].concat()),
            diarizer(VoiceByLevel),
            Transcription::complete(Hypotheses(|_| {
                Ok(timed(
                    "other it is twenty",
                    &[(0.2, 1.2), (3.2, 3.6), (3.7, 3.9), (4.2, 5.0)],
                ))
            })),
            (log.history(), log.cursor()),
        );

        let result = pipeline
            .run(own_voice_only(settings(
                DeliveryMode::Complete,
                OutputMode::Insert,
            )))
            .unwrap();

        assert_eq!(result.text, "it is 20");
        assert_eq!(segments(&log), ["segment:it is", "segment:20"]);
    }

    #[test]
    fn complete_context_segments_are_cleaned_before_history_sees_them() {
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            Finished([OTHER_SPEECH, PAUSE, OWN_SPEECH].concat()),
            diarizer(VoiceByLevel),
            // A filler inside the owner's turn.
            Transcription::complete(Hypotheses(|_| {
                Ok(timed(
                    "other first um second",
                    &[(0.2, 1.2), (3.2, 3.6), (3.7, 3.9), (4.2, 5.0)],
                ))
            })),
            (log.history(), log.cursor()),
        );

        let result = pipeline
            .run(with_cleanup(
                own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
                true,
                false,
            ))
            .unwrap();

        assert_eq!(result.text, "first second");
        assert!(log.entries().contains(&"segment:first second".to_owned()));
        assert!(log.entries().iter().all(|entry| !entry.contains("um")));
    }

    #[test]
    fn complete_context_does_not_decode_wholly_admitted_audio_twice() {
        let source = OWN_SPEECH.to_vec();
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let pipeline = filtered_pipeline(
            Finished(source.clone()),
            diarizer(VoiceByLevel),
            Transcription::complete(levels(Arc::clone(&inputs))),
            CallLog::default().history(),
        );
        assert_eq!(
            pipeline
                .run(own_voice_only(settings(
                    DeliveryMode::Complete,
                    OutputMode::Insert
                )))
                .unwrap()
                .text,
            "own"
        );
        assert_eq!(
            pipeline
                .transcribed(
                    &mut RecordingReader::from_samples(&source),
                    true,
                    &CancelToken::never()
                )
                .unwrap()
                .transcript
                .as_str(),
            "own"
        );
        assert_eq!(*inputs.lock().unwrap(), [false, false]);
    }

    fn source_for_segments(
        engine: &'static str,
        segments: Vec<TranscriptSegment>,
        text: &'static str,
        inputs: Arc<Mutex<Vec<Vec<f32>>>>,
    ) -> aria_kit::transcription::OperationSource {
        use aria_kit::transcription::{OperationSource, OperationStep, TranscriptUpdate};

        let mut segments = segments.into_iter();
        let mut first = true;
        OperationSource::new(engine, move |recording, _| {
            recording.fill().map_err(TranscriptionError::Capture)?;
            if first {
                inputs.lock().unwrap().push(recording.samples().to_vec());
                first = false;
            }
            let end = recording.held_to();
            Ok(match segments.next() {
                Some(segment) => OperationStep::Update {
                    update: TranscriptUpdate::Finalized(segment),
                    retained_from: end,
                    decoded_to: end,
                    completed: None,
                },
                None => OperationStep::Complete {
                    transcript: Transcript::new(text).unwrap(),
                    retained_from: end,
                    decoded_to: end,
                },
            })
        })
    }

    fn timed_segment(text: &str, span: std::ops::Range<u64>) -> TranscriptSegment {
        TranscriptSegment::new(text, Some(span.clone()))
            .unwrap()
            .with_word_spans(vec![span])
            .unwrap()
    }

    #[test]
    fn a_delegated_engine_hears_only_the_owners_turns() {
        for live in [false, true] {
            let inputs = Arc::new(Mutex::new(Vec::new()));
            let model = Operations({
                let inputs = Arc::clone(&inputs);
                move |_: &CancelToken| {
                    source_for_segments(
                        "remote",
                        vec![
                            timed_segment("first", 1_600..8_000),
                            TranscriptSegment::new("second", None).unwrap(),
                        ],
                        "first second",
                        Arc::clone(&inputs),
                    )
                }
            });
            let source = [OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                Finished(source.clone()),
                diarizer(VoiceByLevel),
                Transcription::<_, crate::stt::Whole>::delegated(model),
                (log.history(), log.cursor()),
            );

            let text = if live {
                pipeline
                    .run(own_voice_only(settings(
                        DeliveryMode::Complete,
                        OutputMode::Insert,
                    )))
                    .unwrap()
                    .text
            } else {
                pipeline
                    .transcribed(
                        &mut RecordingReader::from_samples(&source),
                        true,
                        &CancelToken::never(),
                    )
                    .unwrap()
                    .transcript
                    .into_text()
            };

            assert_eq!(text, "first second");
            let uploaded = inputs.lock().unwrap();
            assert_eq!(uploaded.len(), 1);
            assert!(uploaded[0].iter().all(|sample| *sample != OTHER_LEVEL));
            assert_eq!(
                uploaded[0].iter().filter(|sample| **sample >= 0.4).count(),
                OWN_SPEECH.len()
            );
        }
    }

    #[test]
    fn complete_context_never_silently_drops_untimed_words_beside_a_group() {
        let source = [OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();
        let mut recording = RecordingReader::from_samples(&source);
        recording.fill().unwrap();
        let mut diarizer = diarizer(VoiceByLevel);
        let feed = TurnFeed::start(
            &mut recording,
            SpeechDetector::new(Loud, 0),
            Some(tracker(&mut diarizer, 0)),
        );
        let (timeline, _) = hear_saved(feed, Admission::OwnerOnly, &CancelToken::never()).unwrap();
        let timeline = timeline.unwrap();
        let filter = |group: std::ops::Range<u64>, untimed: Heard| {
            let segments = vec![
                Heard {
                    segment: TranscriptSegment::new("first", Some(group.clone())).unwrap(),
                    span: Some(group.clone()),
                    window: group,
                },
                untimed,
            ];
            let decoded = CompleteDecode {
                text: KeptText::from_segments(segments.iter().map(|heard| &heard.segment)),
                segments,
                served_by: None,
            };
            gate_complete(decoded, &timeline, 0)
        };
        let untimed = |window: std::ops::Range<u64>| Heard {
            segment: TranscriptSegment::new("second", None)
                .unwrap()
                .with_source_window(window.clone())
                .unwrap(),
            span: None,
            window,
        };
        let owner = 56_000..64_000;
        let mixed = 0..source.len() as u64;
        assert!(matches!(
            filter(owner.clone(), untimed(mixed.clone())),
            Ok(CompleteAdmission::NeedsCut)
        ));
        for (window, expected) in [
            (0..16_000, "first"),
            (39_000..42_000, "first"),
            (64_000..80_000, "first second"),
        ] {
            let CompleteAdmission::Filtered(decoded) =
                filter(owner.clone(), untimed(window)).unwrap()
            else {
                panic!("the window mixes no admitted and rejected speech");
            };
            assert_eq!(decoded.text.into_text(), expected);
        }
        let rewritten = |start: f32| {
            let transcription = Transcription::complete(Hypotheses(move |_| {
                Ok(timed(
                    "um second",
                    &[(start, start + 0.0625), (start + 0.0625, start + 0.125)],
                ))
            }))
            .with(aria_kit::transcription::RemoveHesitations);
            let mut operation = transcription.start(&Language::ENGLISH).unwrap();
            aria_kit::transcription::next_heard(
                &mut operation,
                &mut RecordingReader::from_samples(&source),
            )
            .unwrap()
            .unwrap()
        };
        assert!(matches!(
            filter(owner.clone(), rewritten(2.75)),
            Ok(CompleteAdmission::NeedsCut)
        ));
        let CompleteAdmission::Filtered(decoded) = filter(owner, rewritten(0.5)).unwrap() else {
            panic!("the timestamp names only the other voice");
        };
        assert_eq!(decoded.text.into_text(), "first");
        assert!(matches!(
            filter(mixed.clone(), untimed(mixed)),
            Err(DictationError::TranscriptionIncomplete(_))
        ));
    }

    #[test]
    fn complete_context_drops_only_the_untimed_words_decoded_in_silence() {
        let model = Operations(|_| {
            source_for_segments(
                "remote",
                vec![
                    TranscriptSegment::new("first", Some(8_000..16_000)).unwrap(),
                    TranscriptSegment::new("noise", None)
                        .unwrap()
                        .with_source_window(68_000..72_000)
                        .unwrap(),
                    TranscriptSegment::new("second", None)
                        .unwrap()
                        .with_source_window(88_000..96_000)
                        .unwrap(),
                ],
                "first noise second",
                Arc::default(),
            )
        });
        // The closing silence belongs to the first turn. Leave a gap beyond it.
        let source = [OWN_SPEECH, PAUSE, PAUSE, OWN_SPEECH].concat();
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            Finished(source.clone()),
            diarizer(VoiceByLevel),
            Transcription::<_, crate::stt::Whole>::delegated(model),
            (log.history(), log.cursor()),
        );
        let saved = pipeline
            .transcribed(
                &mut RecordingReader::from_samples(&source),
                true,
                &CancelToken::never(),
            )
            .unwrap();
        assert_eq!(saved.transcript.as_str(), "first second");
        let live = pipeline
            .run(own_voice_only(settings(
                DeliveryMode::Complete,
                OutputMode::Insert,
            )))
            .unwrap();
        assert_eq!(live.text, "first second");
        assert_eq!(segments(&log), ["segment:first", "segment:second"]);
    }

    #[test]
    fn complete_context_reuses_mixed_timing_when_the_whole_source_is_admitted() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let openings = Arc::new(AtomicUsize::new(0));
        let model = Operations({
            let openings = Arc::clone(&openings);
            move |_: &CancelToken| {
                assert_eq!(openings.fetch_add(1, Ordering::Relaxed), 0);
                source_for_segments(
                    "only-engine",
                    vec![
                        timed_segment("first", 1_600..8_000),
                        TranscriptSegment::new("second", None).unwrap(),
                    ],
                    "first second",
                    Arc::default(),
                )
            }
        });
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            Finished([OWN_SPEECH, PAUSE, OWN_SPEECH].concat()),
            diarizer(VoiceByLevel),
            Transcription::<_, crate::stt::Whole>::delegated(model),
            (log.history(), log.cursor()),
        );

        let result = pipeline
            .run(own_voice_only(settings(
                DeliveryMode::Complete,
                OutputMode::Insert,
            )))
            .unwrap();

        assert_eq!(result.text, "first second");
        assert_eq!(openings.load(Ordering::Relaxed), 1);
        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "engine:only-engine",
                "segment:first",
                "segment:second",
                "completed:first second",
                "deliver:first second"
            ]
        );
    }

    #[test]
    fn complete_context_refuses_unresolved_admission_before_decoding() {
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let pipeline =
            DictationPipeline::new((), Transcription::complete(levels(Arc::clone(&inputs))), ())
                .hearing_speech(None::<Loud>);
        let mut recording = RecordingReader::from_samples(&OWN_SPEECH[..4_000]);
        recording.fill().unwrap();
        let mut diarizer = diarizer(VoiceByLevel);
        let mut feed = TurnFeed::start(
            &mut recording,
            SpeechDetector::new(Loud, 0),
            Some(tracker(&mut diarizer, 0)),
        );
        feed.hear_through(4_000);
        let timeline = feed.timeline().expect("a tracker runs").clone();
        let (_, utterances) = hear_saved(feed, Admission::Everyone, &CancelToken::never()).unwrap();
        let language = Language::Automatic;
        let operation = pipeline.transcription.start(&language).unwrap();

        let result = pipeline.filtered_complete(
            &mut recording,
            &timeline,
            utterances,
            operation,
            &language,
            &CancelToken::never(),
        );

        assert!(matches!(
            result,
            Err(DictationError::Speaker(TrackingError::Failed))
        ));
        assert!(inputs.lock().unwrap().is_empty());
    }

    #[test]
    fn complete_context_rejects_explicit_bounds_outside_the_decoded_source() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for source_bounds in [false, true] {
            let openings = Arc::new(AtomicUsize::new(0));
            let model = Operations({
                let openings = Arc::clone(&openings);
                move |_: &CancelToken| {
                    assert_eq!(openings.fetch_add(1, Ordering::Relaxed), 0);
                    let bad = if source_bounds {
                        TranscriptSegment::new("bad", None)
                            .unwrap()
                            .with_source_window(0..96_001)
                            .unwrap()
                    } else {
                        timed_segment("bad", 96_000..96_001)
                    };
                    source_for_segments(
                        "discarded-engine",
                        vec![TranscriptSegment::new("discarded", None).unwrap(), bad],
                        "discarded bad",
                        Arc::default(),
                    )
                }
            });
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                Finished([OTHER_SPEECH, PAUSE, OWN_SPEECH].concat()),
                diarizer(VoiceByLevel),
                Transcription::<_, crate::stt::Whole>::delegated(model),
                (log.history(), log.cursor()),
            );

            let result = pipeline.run(own_voice_only(settings(
                DeliveryMode::Complete,
                OutputMode::Insert,
            )));

            assert!(matches!(
                result,
                Err(DictationError::Transcription(
                    TranscriptionError::InvalidSegment
                ))
            ));
            assert_eq!(openings.load(Ordering::Relaxed), 1);
            assert_eq!(log.entries(), ["prepare:Insert"]);
        }
    }

    /// Decodes a saved `source` held from stream position `origin`,
    /// keeping only the owner's words.
    fn decode_from<T: Recognizer, M: Mode>(
        transcription: Transcription<T, M>,
        source: &[f32],
        origin: u64,
    ) -> CompleteDecode {
        let pipeline = DictationPipeline::new((), transcription, ()).hearing_speech(None::<Loud>);
        let mut recording = RecordingReader::from_samples(source);
        recording.fill().unwrap();
        recording.release_before(origin);
        let mut diarizer = diarizer(VoiceByLevel);
        let feed = TurnFeed::start(
            &mut recording,
            SpeechDetector::new(Loud, origin),
            Some(tracker(&mut diarizer, origin)),
        );
        let (timeline, utterances) =
            hear_saved(feed, Admission::OwnerOnly, &CancelToken::never()).unwrap();
        let timeline = timeline.expect("a tracker runs");
        let language = Language::Automatic;
        let operation = pipeline.transcription.start(&language).unwrap();
        pipeline
            .filtered_complete(
                &mut recording,
                &timeline,
                utterances,
                operation,
                &language,
                &CancelToken::never(),
            )
            .unwrap()
    }

    #[test]
    fn a_saved_untimed_decode_at_the_cap_does_not_name_the_quiet_tail() {
        let mut audio = vec![0.5; 20 * 16_000];
        audio.extend(vec![0.0; 2 * 16_000]);
        for decodes_any_length in [false, true] {
            let model = Hypotheses(|samples: &[f32]| {
                Ok(Hypothesis::new(if samples.contains(&0.5) {
                    "speech"
                } else {
                    "ghost"
                }))
            });
            let stream = Stream::Agreement {
                cadence: Cadence::from_millis(1000, 20_000),
                opening: WindowOpening::Anywhere,
                decodes_any_length,
            };
            let pipeline = DictationPipeline::new((), Transcription::stream(stream, model), ())
                .hearing_speech(Some(Loud));

            let result = pipeline
                .transcribed(
                    &mut RecordingReader::from_samples(&audio),
                    false,
                    &CancelToken::never(),
                )
                .unwrap();
            assert_eq!(result.transcript.as_str(), "speech");
        }
    }

    #[test]
    fn a_saved_recording_is_decoded_without_the_quiet_before_its_speech() {
        const QUIET: usize = 25 * 16_000;
        const WORD: usize = 2 * 16_000;
        fn hear(samples: &[f32]) -> Hypothesis {
            let mut words = Vec::new();
            let mut timings = Vec::new();
            if samples.iter().take(16_000).all(|&sample| sample == 0.0) {
                words.push("ghost");
                timings.push((0.0, 0.5));
            }
            for (level, word) in [(0.5, "one"), (0.6, "two")] {
                if let Some(start) = samples.iter().position(|&sample| sample == level) {
                    let start = start as f32 / 16_000.0;
                    words.push(word);
                    timings.push((start, start + 1.0));
                }
            }
            timed(&words.join(" "), &timings)
        }
        fn check<M: Mode>(name: &str, transcription: Transcription<impl Recognizer, M>) {
            let audio = runs_of(&[(0.0, QUIET), (0.5, WORD), (0.0, QUIET), (0.6, WORD)]);
            let pipeline =
                filtered_pipeline((), diarizer(VoiceByLevel), transcription, UnreachableSink);
            for own_voice_only in [false, true] {
                let mut recording = RecordingReader::from_samples(&audio);

                let result = pipeline
                    .transcribed(&mut recording, own_voice_only, &CancelToken::never())
                    .unwrap();

                assert_eq!(
                    result.transcript.as_str(),
                    "one two",
                    "{name}, own_voice_only={own_voice_only}"
                );
            }
        }

        let engine = || Hypotheses(|samples: &[f32]| Ok(hear(samples)));
        check("whole", Transcription::complete(engine()));
        check(
            "agreement",
            Transcription::agreement(Cadence::from_millis(500, 20_000), engine()),
        );
    }

    #[test]
    fn a_saved_delegate_hears_disjoint_owner_phrases_once_in_recording_order() {
        let inputs = Arc::new(Mutex::new(Vec::new()));
        let model = Operations({
            let inputs = Arc::clone(&inputs);
            move |_| {
                source_for_segments(
                    "remote",
                    vec![timed_segment("own", 1_600..8_000)],
                    "own",
                    Arc::clone(&inputs),
                )
            }
        });
        let source = runs_of(&[
            (0.5, 48_000),
            (0.0, 80_000),
            (OTHER_LEVEL, 32_000),
            (0.0, 80_000),
            (0.6, 48_000),
        ]);
        let pipeline = filtered_pipeline(
            (),
            diarizer(VoiceByLevel),
            Transcription::<_, crate::stt::Whole>::delegated(model),
            UnreachableSink,
        );
        let result = pipeline
            .transcribed(
                &mut RecordingReader::from_samples(&source),
                true,
                &CancelToken::never(),
            )
            .unwrap();
        assert_eq!(result.engine, "remote");
        assert_eq!(result.transcript.as_str(), "own own");
        let uploads = inputs.lock().unwrap();
        assert_eq!(uploads.len(), 2);
        for (samples, level) in uploads.iter().zip([0.5, 0.6]) {
            assert_eq!(samples.iter().filter(|s| **s == level).count(), 48_000);
            assert!(samples.iter().all(|s| *s == level || *s == 0.0));
        }
    }

    #[test]
    fn a_saved_delegate_cannot_switch_engines_between_phrases() {
        use std::sync::atomic::{AtomicBool, Ordering};

        let uploads = Arc::new(Mutex::new(Vec::new()));
        let model = Operations({
            let first = AtomicBool::new(true);
            let uploads = Arc::clone(&uploads);
            move |_| {
                let engine = if first.swap(false, Ordering::Relaxed) {
                    "original"
                } else {
                    "replacement"
                };
                source_for_segments(
                    engine,
                    vec![timed_segment("word", 1_600..8_000)],
                    "word",
                    Arc::clone(&uploads),
                )
            }
        });
        let source = runs_of(&[(0.5, 48_000), (0.0, 80_000), (0.6, 48_000)]);
        let pipeline = DictationPipeline::new(
            (),
            Transcription::<_, Streaming>::delegated(model),
            UnreachableSink,
        )
        .hearing_speech(Some(Loud));
        let result = pipeline.transcribed(
            &mut RecordingReader::from_samples(&source),
            false,
            &CancelToken::never(),
        );
        assert!(matches!(
            result,
            Err(DictationError::TranscriptionIncomplete(_))
        ));
        let uploads = uploads.lock().unwrap();
        assert_eq!(uploads.len(), 1);
        assert!(!uploads[0].contains(&0.6));
    }

    #[test]
    fn saved_phrase_timings_are_relative_to_the_original_recording() {
        let source = runs_of(SEPARATE_PHRASES);
        let decoded = decode_from(
            Transcription::complete(Hypotheses(|_| Ok(timed("word", &[(0.5, 1.0)])))),
            &source,
            8_000,
        );
        assert_eq!(decoded.text.into_text(), "word word");
        assert_eq!(decoded.segments.len(), 2);
        for (heard, at) in decoded.segments.iter().zip([8_000_u64, 128_000 - 16]) {
            let expected = at + 8_000..at + 16_000;
            assert_eq!(
                heard.segment.word_spans(),
                Some(std::slice::from_ref(&expected))
            );
            assert_eq!(heard.span.as_ref(), Some(&expected));
            assert_eq!(heard.window, expected);
        }
    }

    #[test]
    fn complete_context_bounds_an_untimed_delegate_at_a_nonzero_origin() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let openings = Arc::new(AtomicUsize::new(0));
        let model = Operations({
            let openings = Arc::clone(&openings);
            move |_: &CancelToken| {
                assert_eq!(openings.fetch_add(1, Ordering::Relaxed), 0);
                source_for_segments(
                    "only-engine",
                    vec![TranscriptSegment::new("own", None).unwrap()],
                    "own",
                    Arc::default(),
                )
            }
        });

        let decoded = decode_from(
            Transcription::<_, crate::stt::Whole>::delegated(model),
            OWN_SPEECH,
            8_000,
        );

        assert_eq!(openings.load(Ordering::Relaxed), 1);
        assert_eq!(decoded.text.into_text(), "own");
        assert_eq!(decoded.segments[0].window, 8_000..48_000);
        assert_eq!(
            decoded.segments[0].segment.source_window(),
            Some(8_000..48_000)
        );
        assert_eq!(decoded.segments[0].span, None);
    }

    #[test]
    fn complete_context_fallback_drops_clipped_coordinates_and_identity_metadata() {
        let source = [OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();

        let decoded = decode_from(
            Transcription::complete(levels(Arc::default())),
            &source,
            8_000,
        );

        assert_eq!(decoded.text.into_text(), "own");
        assert_eq!(decoded.segments.len(), 1);
        let heard = &decoded.segments[0];
        assert_eq!(heard.window, 8_000..source.len() as u64);
        assert_eq!(heard.span, None);
        assert_eq!(heard.segment.span(), None);
        assert_eq!(heard.segment.word_spans(), None);
        assert_eq!(
            heard.segment.source_window(),
            Some(8_000..source.len() as u64)
        );
    }

    #[test]
    fn a_whole_decode_repeats_nothing_across_another_voice() {
        let timed_words: fn() -> Hypothesis = || {
            timed(
                "fix the report really the report is is late",
                &[
                    (0.2, 0.6),
                    (0.6, 1.0),
                    (1.0, 2.0),
                    (4.2, 5.8),
                    (7.2, 7.6),
                    (7.6, 8.0),
                    (8.0, 8.4),
                    (8.4, 8.8),
                    (8.8, 9.6),
                ],
            )
        };
        let meant: fn() -> Hypothesis = || {
            timed(
                "I know really that that is true",
                &[
                    (0.2, 0.6),
                    (0.6, 2.0),
                    (4.2, 5.8),
                    (7.2, 7.6),
                    (7.6, 8.0),
                    (8.0, 8.4),
                    (8.4, 9.6),
                ],
            )
        };
        let untimed: fn() -> Hypothesis =
            || Hypothesis::new("fix the report the report is is late");
        let between = [OWN_SPEECH, PAUSE, OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();
        let before = [OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();
        for (heard, audio, typed) in [
            (timed_words, &between, "fix the report the report is late"),
            (meant, &between, "I know that that is true"),
            (untimed, &between, "fix the report the report is is late"),
            (untimed, &before, "fix the report is late"),
        ] {
            let log = CallLog::default();
            let (events, stages) = stage_events();
            let pipeline = filtered_pipeline(
                Finished(audio.clone()),
                diarizer(VoiceByLevel),
                Transcription::complete(Hypotheses(move |_| Ok(heard()))),
                (log.history(), log.cursor()),
            );
            let mut settings = own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert));
            settings.cleanup.enabled = true;
            settings.cleanup.fillers = true;

            let result = pipeline.run_observed(settings, &events).unwrap();
            assert_eq!(result.text, typed);
            let shown: Vec<_> = stages
                .try_iter()
                .filter_map(|stage| match stage {
                    DictationStage::SegmentTranscribed { text, .. } => Some(text.to_string()),
                    _ => None,
                })
                .collect();
            assert_eq!(shown.join(" "), typed);
        }
    }

    #[test]
    fn a_quieter_voice_left_out_leaves_no_repeat() {
        const QUIETER_SPEECH: &[f32] = &[0.1; 32_000];
        let audio = [OWN_SPEECH, PAUSE, QUIETER_SPEECH, PAUSE, OWN_SPEECH].concat();
        let engine = Transcription::complete(Hypotheses(|_: &[f32]| {
            Ok(timed(
                "fix the report really the report is is late",
                &[
                    (0.2, 0.6),
                    (0.6, 1.0),
                    (1.0, 2.0),
                    (4.2, 5.8),
                    (7.2, 7.6),
                    (7.6, 8.0),
                    (8.0, 8.4),
                    (8.4, 8.8),
                    (8.8, 9.6),
                ],
            ))
        }));
        let log = CallLog::default();
        let sinks = (log.history(), log.cursor());
        let pipeline = filtered_pipeline(Finished(audio), diarizer(VoiceByLevel), engine, sinks);
        let mut settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        settings.cleanup.enabled = true;
        settings.cleanup.fillers = true;

        let result = pipeline.run(settings).unwrap();

        assert_eq!(result.text, "fix the report the report is late");
    }

    #[test]
    fn complete_context_late_failures_map_to_errors_and_publish_nothing() {
        use aria_kit::transcription::{OperationSource, OperationStep, TranscriptUpdate};

        for failure in ["inference", "cancel", "no-speech", "no-segments"] {
            for live in [false, true] {
                if failure == "cancel" && live {
                    continue;
                }
                let model = Operations({
                    move |cancel: &CancelToken| {
                        let cancel = cancel.clone();
                        let mut first = true;
                        OperationSource::new("discarded-engine", move |recording, _| {
                            recording.fill().map_err(TranscriptionError::Capture)?;
                            let end = recording.held_to();
                            if failure == "no-speech" {
                                return Err(TranscriptionError::NoSpeech);
                            }
                            if failure == "no-segments" {
                                return Ok(OperationStep::Complete {
                                    transcript: Transcript::new("unlocated").unwrap(),
                                    retained_from: end,
                                    decoded_to: end,
                                });
                            }
                            if std::mem::take(&mut first) {
                                return Ok(OperationStep::Update {
                                    update: TranscriptUpdate::Finalized(
                                        TranscriptSegment::new("discarded", None).unwrap(),
                                    ),
                                    retained_from: end,
                                    decoded_to: end,
                                    completed: Some(Transcript::new("discarded").unwrap()),
                                });
                            }
                            match failure {
                                "inference" => Err(TranscriptionError::Inference {
                                    backend: "test",
                                    source: aria_kit::backend::BackendError::Unusable(
                                        "test failure".into(),
                                    ),
                                }),
                                "cancel" => {
                                    cancel.cancel();
                                    Ok(OperationStep::Complete {
                                        transcript: Transcript::new("discarded").unwrap(),
                                        retained_from: end,
                                        decoded_to: end,
                                    })
                                }
                                _ => unreachable!(),
                            }
                        })
                    }
                });
                let source = [OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();
                let log = CallLog::default();
                let pipeline = filtered_pipeline(
                    Finished(source.clone()),
                    diarizer(VoiceByLevel),
                    Transcription::<_, crate::stt::Whole>::delegated(model),
                    (log.history(), log.cursor()),
                );
                let cancel = CancelToken::new();
                let result = if live {
                    pipeline
                        .run(own_voice_only(settings(
                            DeliveryMode::Complete,
                            OutputMode::Insert,
                        )))
                        .map(|result| result.text)
                } else {
                    pipeline
                        .transcribed(&mut RecordingReader::from_samples(&source), true, &cancel)
                        .map(|heard| heard.transcript.into_text())
                };
                match failure {
                    "inference" => assert!(matches!(
                        result,
                        Err(DictationError::Transcription(
                            TranscriptionError::Inference { .. }
                        ))
                    )),
                    "no-segments" => assert!(matches!(
                        result,
                        Err(DictationError::Transcription(
                            TranscriptionError::InvalidSegment
                        ))
                    )),
                    "cancel" => assert!(matches!(result, Err(DictationError::Cancelled))),
                    "no-speech" => assert!(matches!(result, Err(DictationError::NoSpeech))),
                    _ => unreachable!(),
                }
                assert!(log.entries().iter().all(|entry| entry == "prepare:Insert"));
            }
        }
    }

    #[test]
    fn complete_context_timed_rejection_does_not_retry_the_decoder() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for live in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let source = [OTHER_SPEECH, PAUSE, OWN_SPEECH].concat();
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                Finished(source.clone()),
                diarizer(VoiceByLevel),
                // Hears only the guest, timed inside the guest's turn.
                Transcription::complete(Hypotheses({
                    let calls = Arc::clone(&calls);
                    move |_| {
                        calls.fetch_add(1, Ordering::Relaxed);
                        Ok(timed("other", &[(0.2, 1.2)]))
                    }
                })),
                (log.history(), log.cursor()),
            );
            let result = if live {
                pipeline
                    .run(own_voice_only(settings(
                        DeliveryMode::Complete,
                        OutputMode::Insert,
                    )))
                    .map(|result| result.text)
            } else {
                pipeline
                    .transcribed(
                        &mut RecordingReader::from_samples(&source),
                        true,
                        &CancelToken::never(),
                    )
                    .map(|heard| heard.transcript.into_text())
            };
            assert!(matches!(result, Err(DictationError::NoSpeech)));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            assert!(log.entries().iter().all(|entry| entry == "prepare:Insert"));
        }
    }

    #[test]
    fn complete_context_finalization_runs_once_before_selected_text_is_published() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for fail in [false, true] {
            let calls = Arc::new(AtomicUsize::new(0));
            let layer = FinalLayer({
                let calls = Arc::clone(&calls);
                move |text: &mut String, _: &CancelToken| {
                    calls.fetch_add(1, Ordering::Relaxed);
                    assert_eq!(text, "own");
                    if fail {
                        return Err(TranscriptionError::InvalidSegment);
                    }
                    text.push_str(" processed");
                    Ok(())
                }
            });
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                Finished([OTHER_SPEECH, PAUSE, OWN_SPEECH].concat()),
                diarizer(VoiceByLevel),
                Transcription::complete(levels(Arc::default())),
                (log.history(), log.cursor()),
            )
            .rewriting(Rewrites::new().with(layer));
            let (events, captions) = caption_events();
            let result = pipeline.run_observed(
                with_cleanup(
                    own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
                    true,
                    true,
                ),
                &events,
            );
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            if fail {
                assert!(matches!(
                    result,
                    Err(DictationError::Transcription(
                        TranscriptionError::InvalidSegment
                    ))
                ));
                assert_eq!(log.entries(), ["prepare:Insert"]);
                assert!(
                    captions
                        .try_iter()
                        .all(|caption| caption.finalized.is_empty()
                            && caption.provisional.is_empty())
                );
            } else {
                assert_eq!(result.unwrap().text, "own processed");
                assert_eq!(
                    log.entries(),
                    [
                        "prepare:Insert",
                        "segment:own",
                        "completed:own processed",
                        "deliver:own processed"
                    ]
                );
            }
        }
    }

    /// A speech gate that fails on every frame.
    struct Deaf;

    impl VoiceActivityDetector for Deaf {
        const FRAME_SAMPLES: usize = 4;

        fn probability(
            &mut self,
            _frame: &[i16],
        ) -> Result<f32, aria_kit::voice_activity::VoiceActivityError> {
            Err(aria_kit::voice_activity::VoiceActivityError::InvalidProbability(f32::NAN))
        }
    }

    #[test]
    fn a_failing_speech_gate_keeps_every_voice_out() {
        for delivery in [DeliveryMode::Streaming, DeliveryMode::Complete] {
            let (_directory, capture) = judged_capture();
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
                (log.history(), log.cursor()),
            )
            .hearing_speech(Some(Deaf))
            .tracking_voices(Some(diarizer(Voice(OWN))), Some(LevelSegmenter));

            let result = pipeline.run(own_voice_only(settings(delivery, OutputMode::Insert)));

            assert!(
                matches!(result, Err(DictationError::Speaker(_))),
                "{delivery:?}"
            );
            assert_eq!(delivered(&log.entries()), "", "{delivery:?}");
        }
    }

    #[test]
    fn live_owner_filtering_requires_filter_inputs() {
        for delivery in [DeliveryMode::Streaming, DeliveryMode::Complete] {
            for (case, speech, diarizer, segmenter) in unavailable_filters() {
                let log = CallLog::default();
                let pipeline = DictationPipeline::new(
                    Finished(OWN_SPEECH.to_vec()),
                    Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
                    (log.history(), log.cursor()),
                )
                .hearing_speech(speech)
                .tracking_voices(diarizer, segmenter);

                let result = pipeline.run(own_voice_only(settings(delivery, OutputMode::Insert)));

                assert!(
                    matches!(
                        result,
                        Err(DictationError::Speaker(TrackingError::Unavailable))
                    ),
                    "{case}, {delivery:?}"
                );
                assert_eq!(delivered(&log.entries()), "", "{case}, {delivery:?}");
            }
        }
    }

    #[test]
    fn saved_owner_filtering_requires_filter_inputs() {
        for (case, speech, diarizer, segmenter) in unavailable_filters() {
            let pipeline = DictationPipeline::new(
                Finished(OWN_SPEECH.to_vec()),
                Transcription::complete(Answering("hello")),
                UnreachableSink,
            )
            .hearing_speech(speech)
            .tracking_voices(diarizer, segmenter);
            let mut recording = RecordingReader::from_samples(OWN_SPEECH);

            let result = pipeline.transcribed(&mut recording, true, &CancelToken::never());

            assert!(
                matches!(
                    result,
                    Err(DictationError::Speaker(TrackingError::Unavailable))
                ),
                "{case}"
            );
        }
    }

    /// Types the first `typed` segments, then fails with `refusal`.
    struct FailsAfter {
        typed: usize,
        refusal: fn() -> DeliveryError,
        delivered: std::sync::atomic::AtomicUsize,
    }

    impl TextDelivery for FailsAfter {
        type Prepared = ();
        const DEFAULT_MODE: OutputMode = OutputMode::Insert;
        const OUTLIVES_PROCESS: bool = true;

        fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
            None
        }

        fn prepare(
            &self,
            _mode: OutputMode,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            Ok(())
        }

        fn finish(
            &self,
            _prepared: &(),
            _should_cancel: impl Fn() -> bool,
        ) -> Result<aria_platform::delivery::Finished, DeliveryError> {
            Ok(aria_platform::delivery::Finished::Typed)
        }

        fn press_return(
            &self,
            _prepared: &Self::Prepared,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            // Names no target process, so it never takes a Return.
            Err(DeliveryError::TargetUnavailable)
        }

        fn deliver_closing_space(
            &self,
            prepared: &Self::Prepared,
            space: &str,
            should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            self.deliver(prepared, space, should_cancel).map(|_| ())
        }

        fn deliver(
            &self,
            _prepared: &(),
            _text: &str,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<DeliveryOutcome, DeliveryError> {
            let delivered = self
                .delivered
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if delivered < self.typed {
                Ok(DeliveryOutcome::Inserted)
            } else {
                Err((self.refusal)())
            }
        }
    }

    fn start_stream<'a, S: TranscriptSink>(
        output: OutputMode,
        sinks: &mut S,
        control: &'a Arc<ExecutionControl>,
        events: &'a DictationEventEmitter,
    ) -> Published<'a, FixedNames>
    where
        S::Error: std::fmt::Debug,
    {
        let settings = settings(DeliveryMode::Streaming, output);
        sinks.dictation_started(&settings, control).unwrap();
        Published::new(&settings, no_terms(), control, events, Instant::now())
    }

    #[test]
    fn a_segment_decoded_while_focus_is_away_is_queued_and_recording_goes_on() {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let log = CallLog::default();
        let mut sinks = (
            log.history(),
            Cursor::new(FailsAfter {
                typed: 1,
                refusal: || DeliveryError::TargetChanged,
                delivered: std::sync::atomic::AtomicUsize::new(0),
            }),
        );
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        for text in ["red", "green"] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }

        assert!(published.delivery.failure.is_none());
        assert_eq!(log.entries(), ["segment:red", "segment:green"]);
        drop(published);
        drop(events);
        let typed = delivery_stages(stages);
        assert_eq!(
            typed,
            [
                DictationStage::SegmentDelivered,
                DictationStage::SegmentQueued
            ]
        );
    }

    fn delivery_stages(stages: impl IntoIterator<Item = DictationStage>) -> Vec<DictationStage> {
        stages
            .into_iter()
            .filter(|stage| {
                matches!(
                    stage,
                    DictationStage::SegmentDelivered | DictationStage::SegmentQueued
                )
            })
            .collect()
    }

    /// Refuses as if focus moved on the calls in `away`, and types the rest.
    #[derive(Default)]
    struct AwayFor {
        away: &'static [usize],
        calls: Arc<std::sync::atomic::AtomicUsize>,
        pending: Arc<std::sync::atomic::AtomicBool>,
    }

    impl TextDelivery for AwayFor {
        type Prepared = ();
        const DEFAULT_MODE: OutputMode = OutputMode::Insert;
        const OUTLIVES_PROCESS: bool = true;

        fn insertion_pending(&self, _: &()) -> bool {
            self.pending.load(std::sync::atomic::Ordering::Relaxed)
        }

        fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
            None
        }

        fn prepare(
            &self,
            _mode: OutputMode,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            Ok(())
        }

        fn finish(
            &self,
            _prepared: &(),
            _should_cancel: impl Fn() -> bool,
        ) -> Result<aria_platform::delivery::Finished, DeliveryError> {
            Ok(aria_platform::delivery::Finished::Typed)
        }

        fn press_return(
            &self,
            _prepared: &Self::Prepared,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            // Names no target process, so it never takes a Return.
            Err(DeliveryError::TargetUnavailable)
        }

        fn deliver_closing_space(
            &self,
            prepared: &Self::Prepared,
            space: &str,
            should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            self.deliver(prepared, space, should_cancel).map(|_| ())
        }

        fn deliver(
            &self,
            _prepared: &(),
            _text: &str,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<DeliveryOutcome, DeliveryError> {
            let call = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.away.contains(&call) {
                Err(DeliveryError::TargetChanged)
            } else {
                Ok(DeliveryOutcome::Inserted)
            }
        }
    }

    fn retry_stream<'a>(
        control: &'a Arc<ExecutionControl>,
        events: &'a DictationEventEmitter,
        away: &'static [usize],
    ) -> (
        Published<'a, FixedNames>,
        (RecordingSink, Cursor<AwayFor>),
        Arc<std::sync::atomic::AtomicBool>,
    ) {
        let settings = streaming();
        let published = Published::new(&settings, no_terms(), control, events, Instant::now());
        let field = AwayFor {
            away,
            ..AwayFor::default()
        };
        let pending = Arc::clone(&field.pending);
        let mut sinks = (CallLog::default().history(), Cursor::new(field));
        sinks.dictation_started(&settings, control).unwrap();
        (published, sinks, pending)
    }

    #[test]
    fn queued_text_types_on_a_silent_return_at_most_once_per_interval() {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let (mut published, mut sinks, _) = retry_stream(&control, &events, &[1, 2]);
        for text in ["red", "green"] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }

        // The first retry is still refused. A second one within the interval
        // would type, so a queue still waiting proves it never asked.
        let start = Instant::now();
        published.delivery.advance(start, &mut sinks);
        published
            .delivery
            .advance(start + QUEUE_RETRY - Duration::from_millis(1), &mut sinks);
        assert_eq!(sinks.held(), Held::OnPerson);
        published.delivery.advance(start + QUEUE_RETRY, &mut sinks);
        assert_eq!(sinks.held(), Held::Nothing);
        drop(published);
        drop(events);

        let typed = delivery_stages(stages);
        assert_eq!(
            typed,
            [
                DictationStage::SegmentDelivered,
                DictationStage::SegmentQueued,
                DictationStage::SegmentDelivered
            ]
        );
    }

    #[test]
    fn a_segment_held_for_confirmation_is_not_reported_waiting() {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let (mut published, mut sinks, pending) = retry_stream(&control, &events, &[]);
        publish_corrected(&mut published, heard("red"), "red", &mut sinks).unwrap();
        pending.store(true, std::sync::atomic::Ordering::Relaxed);
        publish_corrected(&mut published, heard("green"), "green", &mut sinks).unwrap();
        let now = Instant::now();
        published.delivery.advance(now, &mut sinks);
        assert_eq!(sinks.held(), Held::OnField);
        assert_eq!(
            delivery_stages(stages.try_iter()),
            [DictationStage::SegmentDelivered]
        );
        pending.store(false, std::sync::atomic::Ordering::Relaxed);
        published.delivery.advance(now, &mut sinks);
        assert_eq!(sinks.held(), Held::Nothing);
        published.delivery.advance(now, &mut sinks);
        drop(published);
        drop(events);
        assert_eq!(delivery_stages(stages), [DictationStage::SegmentDelivered]);
    }

    #[test]
    fn a_single_wait_ends_with_one_delivery_per_queued_segment() {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let (mut published, mut sinks, _) = retry_stream(&control, &events, &[0, 1]);
        for text in ["red", "green"] {
            publish_corrected(&mut published, heard(text), text, &mut sinks).unwrap();
        }
        published.delivery.advance(Instant::now(), &mut sinks);
        assert_eq!(sinks.held(), Held::Nothing);
        drop(published);
        drop(events);
        assert_eq!(
            delivery_stages(stages),
            [
                DictationStage::SegmentQueued,
                DictationStage::SegmentDelivered,
                DictationStage::SegmentDelivered
            ]
        );
    }

    fn failing_stream(words: &'static [&'static str]) -> Transcription<impl Recognizer, Streaming> {
        use aria_kit::transcription::{OperationSource, OperationStep, TranscriptUpdate};

        Transcription::delegated(Operations(move |_| {
            let mut words = words.iter().copied();
            OperationSource::new("scripted", move |reader, _| {
                let text = words.next().ok_or(TranscriptionError::NoNativeStream)?;
                reader.fill().map_err(TranscriptionError::Capture)?;
                Ok(OperationStep::Update {
                    update: TranscriptUpdate::Finalized(TranscriptSegment::new(text, None)?),
                    retained_from: 0,
                    decoded_to: reader.held_to(),
                    completed: None,
                })
            })
        }))
    }

    #[test]
    fn a_failed_delivery_never_publishes_a_detached_ending_when_decoding_fails() {
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            Finished(OWN_SPEECH.to_vec()),
            failing_stream(&["green", "blue it is twenty."]),
            (log.history(), log.failing_cursor()),
        );

        let result = pipeline.run(settings(
            DeliveryMode::Streaming,
            OutputMode::InsertAndSubmit,
        ));

        assert!(matches!(
            result,
            Err(DictationError::Delivery(DeliveryError::TargetUnavailable))
        ));
        assert_eq!(
            log.entries(),
            [
                "prepare:InsertAndSubmit",
                "engine:scripted",
                "segment:green",
                "deliver:green"
            ]
        );
    }

    #[test]
    fn a_failed_stream_reports_only_the_segments_flushed_before_failure() {
        use std::sync::atomic::Ordering;

        for (away, delivered) in [(&[0][..], 0), (&[][..], 2)] {
            let field = AwayFor {
                away,
                ..AwayFor::default()
            };
            field.pending.store(true, Ordering::Relaxed);
            let calls = Arc::clone(&field.calls);
            let (_directory, capture) = capture();
            let pipeline = DictationPipeline::new(
                capture,
                failing_stream(&["green", "blue"]),
                (CallLog::default().history(), Cursor::new(field)),
            );
            let (events, stages) = stage_events();
            let result = pipeline.run_observed(streaming(), &events);
            assert!(matches!(
                result,
                Err(DictationError::Transcription(
                    TranscriptionError::NoNativeStream
                ))
            ));
            assert_eq!(calls.load(Ordering::Relaxed), 1);
            let mut stages: Vec<_> = stages.try_iter().collect();
            assert_eq!(
                stages.pop(),
                Some(DictationStage::Failed(RpcErrorCode::TranscriptionFailed))
            );
            assert_eq!(
                delivery_stages(stages),
                vec![DictationStage::SegmentDelivered; delivered]
            );
        }
    }

    #[test]
    fn completion_reports_each_pending_segment_only_if_it_typed() {
        for (away, expected) in [(&[][..], 3), (&[1][..], 1)] {
            let control = ExecutionControl::for_test();
            let (events, stages) = stage_events();
            let (mut published, mut sinks, pending) = retry_stream(&control, &events, away);
            publish_corrected(&mut published, heard("red"), "red", &mut sinks).unwrap();
            pending.store(true, std::sync::atomic::Ordering::Relaxed);
            for text in ["green", "blue"] {
                publish_corrected(&mut published, heard(text), text, &mut sinks).unwrap();
            }
            assert_eq!(sinks.held(), Held::OnField);
            published
                .finish(
                    finished(Transcript::new("red green blue").unwrap()),
                    false,
                    &mut sinks,
                )
                .unwrap();
            drop(events);
            assert_eq!(
                delivery_stages(stages),
                vec![DictationStage::SegmentDelivered; expected]
            );
        }
    }

    #[test]
    fn a_press_ending_away_from_its_field_reports_its_words_kept() {
        for typed in [0, 1] {
            let control = ExecutionControl::for_test();
            let events = DictationEventEmitter::unsubscribed();
            let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
            let mut published =
                Published::new(&settings, no_terms(), &control, &events, Instant::now());
            let log = CallLog::default();
            let mut sinks = (
                log.history(),
                Cursor::new(FailsAfter {
                    typed,
                    refusal: || DeliveryError::TargetChanged,
                    delivered: std::sync::atomic::AtomicUsize::new(0),
                }),
            );
            sinks.dictation_started(&settings, &control).unwrap();
            for text in ["red", "green"] {
                let heard = heard(text);
                publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
            }

            let result = published.finish(
                finished(Transcript::new("red green").unwrap()),
                false,
                &mut sinks,
            );

            assert!(result.is_ok());
            assert_eq!(
                sinks.delivered().map(|delivered| delivered.outcome),
                Some(super::super::DeliveryOutcome::InHistory)
            );
        }
    }

    /// Answers each call in turn from `answers`, `None` typing the text,
    /// and types everything after the last.
    struct AnswersInTurn {
        answers: Vec<Option<fn() -> DeliveryError>>,
        calls: std::sync::atomic::AtomicUsize,
        paced: bool,
    }

    impl AnswersInTurn {
        fn new(answers: Vec<Option<fn() -> DeliveryError>>) -> Self {
            Self {
                answers,
                calls: std::sync::atomic::AtomicUsize::new(0),
                paced: false,
            }
        }
    }

    impl TextDelivery for AnswersInTurn {
        type Prepared = ();
        const DEFAULT_MODE: OutputMode = OutputMode::Insert;
        const OUTLIVES_PROCESS: bool = true;

        fn paces(&self, _: &()) -> Option<aria_platform::delivery::Input> {
            self.paced.then_some(aria_platform::delivery::Input::Field)
        }

        fn frontmost(&self) -> Option<aria_platform::delivery::Application> {
            None
        }

        fn follow_caret(&self, _: &()) -> Result<Option<Caret>, DeliveryError> {
            Ok(Some(Caret::between("(", "")))
        }

        fn prepare(
            &self,
            _mode: OutputMode,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            Ok(())
        }

        fn finish(
            &self,
            _prepared: &(),
            _should_cancel: impl Fn() -> bool,
        ) -> Result<aria_platform::delivery::Finished, DeliveryError> {
            Ok(aria_platform::delivery::Finished::Typed)
        }

        fn press_return(
            &self,
            _prepared: &Self::Prepared,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            // Names no target process, so it never takes a Return.
            Err(DeliveryError::TargetUnavailable)
        }

        fn deliver_closing_space(
            &self,
            prepared: &Self::Prepared,
            space: &str,
            should_cancel: impl Fn() -> bool,
        ) -> Result<(), DeliveryError> {
            self.deliver(prepared, space, should_cancel).map(|_| ())
        }

        fn deliver(
            &self,
            _prepared: &(),
            _text: &str,
            _should_cancel: impl Fn() -> bool,
        ) -> Result<DeliveryOutcome, DeliveryError> {
            let call = self
                .calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            match self.answers.get(call).copied().flatten() {
                Some(refusal) => Err(refusal()),
                None => Ok(DeliveryOutcome::Inserted),
            }
        }
    }

    #[test]
    fn a_refused_closing_mark_behind_a_pending_post_fails_only_with_unsent_words() {
        for unsent in [false, true] {
            let control = ExecutionControl::for_test();
            let events = DictationEventEmitter::unsubscribed();
            let field = AwayFor {
                away: &[1],
                ..AwayFor::default()
            };
            let pending = Arc::clone(&field.pending);
            let mut sinks = Cursor::new(field);
            let mut published =
                start_stream(OutputMode::InsertAndSubmit, &mut sinks, &control, &events);
            let first = if unsent { "hello" } else { "hello." };
            publish_corrected(&mut published, heard(first), first, &mut sinks).unwrap();
            pending.store(true, std::sync::atomic::Ordering::Relaxed);
            if unsent {
                publish_corrected(&mut published, heard("world."), "world.", &mut sinks).unwrap();
            }
            let result = published.finish(
                finished(Transcript::new("unused").unwrap()),
                false,
                &mut sinks,
            );
            if unsent {
                assert!(matches!(result, Err(DictationError::DeliveryInterrupted)));
            } else {
                assert!(result.is_ok());
            }
        }
    }

    #[test]
    fn a_closing_mark_behind_a_pending_post_reaches_history_once_and_types_before_completion() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let log = CallLog::default();
        let field = AwayFor::default();
        let calls = Arc::clone(&field.calls);
        let pending = Arc::clone(&field.pending);
        let mut sinks = (log.history(), Cursor::new(field));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        let heard = heard("we should.");
        publish_corrected(&mut published, heard, "we should.", &mut sinks).unwrap();
        pending.store(true, std::sync::atomic::Ordering::Relaxed);

        published.publish_ends(&mut sinks).unwrap();

        assert_eq!(segments(&log), ["segment:we should", "segment:."]);
        assert_eq!(calls.load(std::sync::atomic::Ordering::Relaxed), 2);
    }

    #[test]
    fn a_refused_paced_mark_neither_retries_alone_nor_counts_as_delivered() {
        let refusals: [fn() -> DeliveryError; 2] =
            [|| DeliveryError::CaretMoved, || DeliveryError::TextSelected];
        for refuse in refusals {
            let control = ExecutionControl::for_test();
            let (events, stages) = stage_events();
            let mut field = AnswersInTurn::new(vec![
                None,
                Some(refuse),
                Some(|| DeliveryError::TargetChanged),
            ]);
            field.paced = true;
            let mut sinks = (CallLog::default().history(), Cursor::new(field));
            let mut published =
                start_stream(OutputMode::InsertAndSubmit, &mut sinks, &control, &events);
            publish_corrected(&mut published, heard("hello."), "hello.", &mut sinks).unwrap();
            run_paced(&mut published, &mut sinks);
            published
                .finish(
                    finished(Transcript::new("hello.").unwrap()),
                    false,
                    &mut sinks,
                )
                .unwrap();
            assert_eq!(
                delivery_stages(stages.try_iter()),
                [DictationStage::SegmentDelivered]
            );
        }
    }

    #[test]
    fn a_mark_left_at_the_old_caret_is_not_announced_as_delivered() {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let log = CallLog::default();
        let field = AnswersInTurn::new(vec![None, Some(|| DeliveryError::CaretMoved)]);
        let mut sinks = (log.history(), Cursor::new(field));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        publish_corrected(&mut published, heard("hello."), "hello.", &mut sinks).unwrap();

        let result = published
            .finish(
                finished(Transcript::new("unused").unwrap()),
                false,
                &mut sinks,
            )
            .unwrap();

        assert_eq!(result.finished.transcript.as_str(), "hello.");
        assert_eq!(segments(&log), ["segment:hello", "segment:."]);
        assert_eq!(
            delivery_stages(stages.try_iter()),
            [DictationStage::SegmentDelivered]
        );
    }

    #[test]
    fn a_refused_period_is_not_retried_as_words_at_completion() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let mut sinks = Cursor::new(AnswersInTurn::new(vec![
            None,
            Some(|| DeliveryError::TextSelected),
            Some(|| DeliveryError::TargetChanged),
        ]));
        let mut published =
            start_stream(OutputMode::InsertAndSubmit, &mut sinks, &control, &events);
        publish_corrected(&mut published, heard("hello."), "hello.", &mut sinks).unwrap();

        let result = published
            .finish(
                finished(Transcript::new("unused").unwrap()),
                false,
                &mut sinks,
            )
            .unwrap();
        assert_eq!(result.finished.transcript.as_str(), "hello.");
    }

    #[test]
    fn queued_words_lost_with_the_closing_mark_fail_the_press() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let field = AnswersInTurn::new(vec![
            None,
            Some(|| DeliveryError::TargetChanged),
            Some(|| DeliveryError::TargetUnverified),
        ]);
        let mut sinks = (CallLog::default().history(), Cursor::new(field));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        for text in ["red", "green."] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }
        assert_eq!(sinks.held(), Held::OnPerson);

        let result = published.finish(
            finished(Transcript::new("red green.").unwrap()),
            false,
            &mut sinks,
        );

        assert!(matches!(result, Err(DictationError::DeliveryInterrupted)));
    }

    #[test]
    fn no_text_field_after_typed_text_reads_as_stopped_partway() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::InsertAndSubmit);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let mut sinks = (
            CallLog::default().history(),
            Cursor::new(FailsAfter {
                typed: 1,
                refusal: || DeliveryError::NoTextField,
                delivered: std::sync::atomic::AtomicUsize::new(0),
            }),
        );
        sinks.dictation_started(&settings, &control).unwrap();
        for text in ["red", "green"] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }

        let result = published.finish(
            finished(Transcript::new("red green").unwrap()),
            false,
            &mut sinks,
        );

        assert!(matches!(result, Err(DictationError::DeliveryInterrupted)));
    }

    #[test]
    fn a_caret_moved_by_hand_keeps_the_press_going() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let field = AnswersInTurn::new(vec![None, Some(|| DeliveryError::CaretMoved)]);
        let mut sinks = (CallLog::default().history(), Cursor::new(field));
        let mut published = start_stream(OutputMode::Insert, &mut sinks, &control, &events);
        for text in ["red.", "green."] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }

        let result = published.finish(
            finished(Transcript::new("red. green.").unwrap()),
            false,
            &mut sinks,
        );
        assert!(result.is_ok());
    }

    #[test]
    fn words_needing_the_person_again_are_reported_waiting_again() {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let (mut published, mut sinks, pending) = retry_stream(&control, &events, &[1, 3]);
        for text in ["red", "green", "blue"] {
            publish_corrected(&mut published, heard(text), text, &mut sinks).unwrap();
        }
        pending.store(true, std::sync::atomic::Ordering::Relaxed);
        publish_corrected(&mut published, heard("gold"), "gold", &mut sinks).unwrap();
        pending.store(false, std::sync::atomic::Ordering::Relaxed);
        let start = Instant::now();
        published.delivery.advance(start, &mut sinks);
        assert_eq!(sinks.held(), Held::OnPerson);
        published.delivery.advance(start + QUEUE_RETRY, &mut sinks);
        assert_eq!(sinks.held(), Held::Nothing);
        drop(published);
        drop(events);
        let typed = delivery_stages(stages);
        assert_eq!(
            typed,
            [
                DictationStage::SegmentDelivered,
                DictationStage::SegmentQueued,
                DictationStage::SegmentDelivered,
                DictationStage::SegmentDelivered,
                DictationStage::SegmentQueued,
                DictationStage::SegmentDelivered
            ]
        );
    }

    #[test]
    fn a_streamed_segment_of_only_fillers_is_neither_typed_nor_kept() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        sinks.dictation_started(&settings, &control).unwrap();
        for (text, corrected) in [("um", Some("")), ("run", None)] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, corrected.unwrap_or(text), &mut sinks)
                .unwrap();
        }
        let whole = Transcript::new("um run").unwrap();

        let result = published
            .finish(finished(whole), false, &mut sinks)
            .unwrap();

        assert_eq!(result.finished.transcript.as_str(), "run");
        assert_eq!(delivered(&log.entries()), "run");
    }

    #[test]
    fn a_mark_read_on_a_filler_cleanup_took_out_is_not_typed() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        sinks.dictation_started(&settings, &control).unwrap();
        let late = |word| HeardBoundary::Marked(MarkedWord::new(word, ClosingMark::Question));
        // Each "?" was decoded on a filler that cleanup took out: a whole
        // segment while "twenty" was held, a segment's last word, and an
        // "hm" spelled like the "H&M" left before it.
        for (text, cleaned, before) in [
            ("we need twenty", "we need twenty", HeardBoundary::Unknown),
            ("um", "", HeardBoundary::GoesOn),
            ("copies", "copies", late("um")),
            ("of the um", "of the", HeardBoundary::GoesOn),
            ("file", "file", late("um")),
            ("for H&M hm", "for H&M", HeardBoundary::GoesOn),
            ("stores", "stores", late("hm")),
        ] {
            let mut heard = heard(text);
            heard.segment = heard.segment.with_boundary_before(before);
            publish_corrected(&mut published, heard, cleaned, &mut sinks).unwrap();
        }
        let whole = Transcript::new("we need twenty copies of the file for H&M stores").unwrap();

        published
            .finish(finished(whole), false, &mut sinks)
            .unwrap();

        assert_eq!(
            delivered(&log.entries()),
            "we need 20 copies of the file for H&M stores"
        );
    }

    #[test]
    fn one_speech_frame_preserves_a_short_word_in_each_delivery_mode() {
        struct OneFrame(bool);
        impl VoiceActivityDetector for OneFrame {
            const FRAME_SAMPLES: usize = 512;
            fn probability(
                &mut self,
                _: &[i16],
            ) -> Result<f32, aria_kit::voice_activity::VoiceActivityError> {
                Ok(if std::mem::replace(&mut self.0, false) {
                    1.0
                } else {
                    0.0
                })
            }
            fn reset(&mut self) {
                self.0 = true;
            }
        }
        for mode in [DeliveryMode::Streaming, DeliveryMode::Complete] {
            let (_directory, capture) = replay(|directory| fixture_of(directory, 4_000));
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("yeah")),
                CallLog::default().history(),
            )
            .hearing_speech(Some(OneFrame(true)));
            assert_eq!(
                pipeline
                    .run(settings(mode, OutputMode::Insert))
                    .unwrap()
                    .text,
                "yeah"
            );
        }
    }

    #[test]
    fn each_streamed_segment_logs_where_its_words_end() {
        let captured = CapturedLogs::start(tracing::Level::INFO);
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = streaming();
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        sinks.dictation_started(&settings, &control).unwrap();

        for (text, end) in [("first part", 1_600), ("second part", 16_000)] {
            let mut heard = heard(text);
            heard.span = Some(0..end);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }

        let log = captured.text();
        let typed: Vec<_> = log
            .lines()
            .filter(|line| line.contains("dictation segment typed"))
            .collect();
        assert_eq!(typed.len(), 2, "{log}");
        assert!(
            typed[0].contains("words=2") && typed[0].contains("spoken_to_ms=100"),
            "{log}"
        );
        assert!(
            typed[1].contains("words=2") && typed[1].contains("spoken_to_ms=1000"),
            "{log}"
        );
    }

    #[test]
    fn a_short_silence_does_not_end_a_streamed_sentence() {
        let control = ExecutionControl::for_test();
        let (events, stages) = stage_events();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        sinks.dictation_started(&settings, &control).unwrap();
        // Each segment after the first was decoded with the audio before
        // its cut, so the model heard the sentence so far.
        for (text, ended_before) in [
            ("with the capital character.", HeardBoundary::Unknown),
            ("while it shouldn't.", HeardBoundary::GoesOn),
            ("Ship it.", HeardBoundary::Ended),
        ] {
            let mut heard = heard(text);
            heard.segment = heard.segment.with_boundary_before(ended_before);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }
        let whole = Transcript::new("unused").unwrap();

        let result = published
            .finish(finished(whole), false, &mut sinks)
            .unwrap();

        let said = "with the capital character while it shouldn't. Ship it.";
        assert_eq!(result.finished.transcript.as_str(), said);
        assert_eq!(delivered(&log.entries()), said);
        let announced: Vec<_> = stages
            .try_iter()
            .filter_map(|stage| match stage {
                DictationStage::SegmentTranscribed { text, .. } => Some(text.to_string()),
                _ => None,
            })
            .collect();
        assert_eq!(
            announced,
            [
                "with the capital character",
                "while it shouldn't",
                ". Ship it",
                "."
            ]
        );
    }

    #[test]
    fn a_cancelled_press_owes_no_closing_period() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = streaming();
        let log = CallLog::default();
        let mut history = log.history();
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let heard = heard("we should.");
        publish_corrected(&mut published, heard, "we should.", &mut history).unwrap();
        assert!(control.cancel());

        published.publish_ends(&mut history).unwrap();

        assert_eq!(segments(&log), ["segment:we should"]);
    }

    #[test]
    fn a_closing_period_that_fails_to_type_does_not_fail_the_press() {
        /// Rejects the closing period alone, as the cursor does once focus
        /// moved after the last segment.
        #[derive(Default)]
        struct FailingPeriod {
            refused: usize,
        }

        impl TranscriptSink for FailingPeriod {
            type Error = DictationError;

            fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), DictationError> {
                if utterance.text == "." {
                    self.refused += 1;
                    return Err(DictationError::DeliveryTargetChanged);
                }
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }
        }

        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let mut sink = FailingPeriod::default();
        let heard = heard("we should.");
        publish_corrected(&mut published, heard, "we should.", &mut sink).unwrap();
        let whole = Transcript::new("unused").unwrap();

        let result = published.finish(finished(whole), false, &mut sink).unwrap();

        assert_eq!(sink.refused, 1);
        assert_eq!(result.finished.transcript.as_str(), "we should.");
    }

    /// A streaming press that heard "it is twenty" and holds "twenty".
    fn holding_twenty<'a, S>(
        settings: &DictationSettings,
        control: &'a ExecutionControl,
        events: &'a DictationEventEmitter,
        sinks: &mut S,
    ) -> Published<'a, FixedNames>
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        let mut published = Published::new(settings, no_terms(), control, events, Instant::now());
        let heard = heard("it is twenty");
        publish_corrected(&mut published, heard, "it is twenty", sinks).unwrap();
        published
    }

    fn segments(log: &CallLog) -> Vec<String> {
        log.entries()
            .into_iter()
            .filter(|entry| entry.starts_with("segment:"))
            .collect()
    }

    #[test]
    fn held_words_are_published_once_the_speaker_pauses() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        let mut published = holding_twenty(&settings, &control, &events, &mut sinks);

        published
            .publish_after_pause(Pause::NotYet, Instant::now() + DEFERRED_WAIT, &mut sinks)
            .unwrap();
        assert_eq!(segments(&log), ["segment:it is"]);

        published
            .publish_after_pause(Pause::Heard, Instant::now(), &mut sinks)
            .unwrap();
        assert_eq!(segments(&log), ["segment:it is", "segment:20"]);
    }

    #[test]
    fn a_path_split_anywhere_types_whole_before_the_text_after_the_caret() {
        let splits: [&[&'static str]; 2] = [
            &["open src forward slash", "main"],
            &["open src", "forward slash main"],
        ];
        for segments in splits {
            let control = ExecutionControl::for_test();
            let events = DictationEventEmitter::unsubscribed();
            let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
            let log = CallLog::default();
            let field = FieldWithText::new(log.clone(), Caret::between("", "notes"));
            let mut sinks = (log.history(), Cursor::new(field));
            sinks.1.dictation_started(&settings, &control).unwrap();
            let mut published =
                Published::new(&settings, no_terms(), &control, &events, Instant::now());
            for text in segments {
                let heard = heard(text);
                publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
            }
            sinks
                .1
                .completed(Utterance::anonymous("open src/main"))
                .unwrap();
            let delivered: Vec<String> = log
                .entries()
                .into_iter()
                .filter(|entry| entry.starts_with("deliver:") || entry.starts_with("space:"))
                .collect();
            assert_eq!(
                delivered,
                ["deliver:open src", "deliver:/main", "space: "],
                "{segments:?}"
            );
        }
    }

    #[test]
    fn the_closing_mark_leaves_the_space_before_the_text_after_the_caret_to_the_end() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let log = CallLog::default();
        let field = FieldWithText::new(log.clone(), Caret::between("", "notes"));
        let mut sinks = (log.history(), Cursor::new(field));
        sinks.1.dictation_started(&settings, &control).unwrap();
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());

        publish_corrected(&mut published, heard("we ship."), "we ship.", &mut sinks).unwrap();
        published.publish_ends(&mut sinks).unwrap();
        sinks.1.completed(Utterance::anonymous("we ship.")).unwrap();

        let delivered: Vec<String> = log
            .entries()
            .into_iter()
            .filter(|entry| entry.starts_with("deliver:") || entry.starts_with("space:"))
            .collect();
        assert_eq!(delivered, ["deliver:we ship", "deliver:.", "space: "]);
    }

    #[test]
    fn a_pause_leaves_a_slash_waiting_for_its_word() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        for text in ["open src forward slash", "main"] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
            published
                .publish_after_pause(Pause::Heard, Instant::now(), &mut sinks)
                .unwrap();
        }
        assert_eq!(log.entries(), ["segment:open src", "joined:/main"]);
    }

    #[test]
    fn without_a_speech_map_held_words_wait_out_the_clock() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        let mut published = holding_twenty(&settings, &control, &events, &mut sinks);

        published
            .publish_after_pause(Pause::Unjudged, Instant::now(), &mut sinks)
            .unwrap();
        assert_eq!(segments(&log), ["segment:it is"]);

        published
            .publish_after_pause(Pause::Unjudged, Instant::now() + DEFERRED_WAIT, &mut sinks)
            .unwrap();
        assert_eq!(segments(&log), ["segment:it is", "segment:20"]);
    }

    #[test]
    fn a_segment_cancelled_while_rewritten_leaves_the_held_words_held() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = streaming();
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        let mut published = holding_twenty(&settings, &control, &events, &mut sinks);
        let (_directory, capture) = capture();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(Stream::Native, Parts(&[])),
            log.history(),
        );
        // Cancelled from its second check on: cleanup starts, then the stop lands.
        let checks = std::sync::atomic::AtomicUsize::new(0);
        let cancel = CancelToken::from_fn(move || {
            checks.fetch_add(1, std::sync::atomic::Ordering::Relaxed) > 0
        });

        let rewritten = pipeline.rewritten(&heard("one"), &mut published, &settings, &cancel);

        assert!(rewritten.is_err());
        assert!(published.ends.is_deferring());
    }

    #[test]
    fn a_cancelled_streaming_press_types_nothing_it_still_held() {
        /// Hears "it is twenty", whose "twenty" waits for what follows, and
        /// is cancelled once "it is" was typed.
        struct CancelledAfterTyping {
            active: Arc<ExecutionControl>,
            typed: CallLog,
        }

        impl Recognizer for CancelledAfterTyping {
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
                panic!("native stream expected")
            }

            fn open_stream(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
                struct Chunks {
                    fed: bool,
                    active: Arc<ExecutionControl>,
                    typed: CallLog,
                }
                impl ChunkStream for Chunks {
                    fn chunk_samples(&self) -> usize {
                        16_000
                    }
                    fn feed(&mut self, _: &[f32]) -> Result<Emitted, TranscriptionError> {
                        if !std::mem::replace(&mut self.fed, true) {
                            return Ok(Emitted {
                                words: Hypothesis::new("it is twenty"),
                                joins_previous: false,
                            });
                        }
                        let waited = Instant::now();
                        while delivered(&self.typed.entries()).is_empty() {
                            assert!(waited.elapsed() < Duration::from_secs(5), "nothing typed");
                            std::thread::sleep(Duration::from_millis(1));
                        }
                        self.active.cancel();
                        Err(TranscriptionError::Cancelled)
                    }
                }
                Ok(Some(Box::new(Chunks {
                    fed: false,
                    active: self.active.clone(),
                    typed: self.typed.clone(),
                })))
            }
        }

        let control = ExecutionControl::for_test();
        let log = CallLog::default();
        let (_directory, capture) = judged_capture();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(
                Stream::Native,
                CancelledAfterTyping {
                    active: Arc::clone(&control),
                    typed: log.clone(),
                },
            ),
            (log.history(), log.cursor()),
        );

        let result = pipeline.execute(
            streaming(),
            PressAudio::Captured,
            &control,
            &DictationEventEmitter::unsubscribed(),
            &mut FixedNames(Arc::default()),
        );

        assert!(matches!(result, Err(DictationError::Cancelled)));
        assert_eq!(delivered(&log.entries()), "it is");
    }

    #[test]
    fn a_cancelled_press_says_nothing_of_its_return() {
        struct CancelledAfterReturn;

        impl TranscriptSink for CancelledAfterReturn {
            type Error = DictationError;

            fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn dictation_started(
                &mut self,
                _settings: &DictationSettings,
                control: &Arc<ExecutionControl>,
            ) -> Result<(), DictationError> {
                let _armed = control.arm_return(1, aria_platform::delivery::TargetFocus::Ready);
                assert!(control.take_return());
                assert!(control.cancel());
                Ok(())
            }
        }

        let (events, stages) = stage_events();
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("hello")),
            (log.history(), CancelledAfterReturn),
        );

        let result = pipeline.run_observed(streaming(), &events);
        drop(events);

        assert!(matches!(result, Err(DictationError::Cancelled)));
        assert_eq!(stages.iter().last(), Some(DictationStage::Cancelled));
    }

    #[test]
    fn an_escape_once_the_text_is_typed_still_cancels_what_is_left() {
        #[derive(Default)]
        struct CancelledOnceTyped {
            control: Option<Arc<ExecutionControl>>,
            finished: Arc<Mutex<Vec<bool>>>,
        }

        impl TranscriptSink for CancelledOnceTyped {
            type Error = DictationError;

            fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                let control = Arc::clone(self.control.as_ref().unwrap());
                assert!(control.cancel());
                Ok(())
            }

            fn dictation_started(
                &mut self,
                _settings: &DictationSettings,
                control: &Arc<ExecutionControl>,
            ) -> Result<(), DictationError> {
                self.control = Some(Arc::clone(control));
                Ok(())
            }

            fn recording_finished(
                &mut self,
                _recording: &mut RecordingReader,
                result: Result<(), &DictationError>,
            ) {
                self.finished.lock().unwrap().push(result.is_ok());
            }
        }

        let sink = CancelledOnceTyped::default();
        let finished = Arc::clone(&sink.finished);
        let (events, stages) = stage_events();
        let (_directory, capture) = capture();
        let pipeline =
            DictationPipeline::new(capture, Transcription::complete(Answering("hello")), sink);

        let result = pipeline.run_observed(
            settings(DeliveryMode::Complete, OutputMode::Insert),
            &events,
        );
        drop(events);

        assert!(matches!(result, Err(DictationError::Cancelled)));
        assert_eq!(*finished.lock().unwrap(), [false], "history saves nothing");
        assert_eq!(stages.iter().last(), Some(DictationStage::Cancelled));
    }

    #[test]
    fn history_learns_the_target_app_and_that_it_took_the_text_only_on_success() {
        struct Listener(Vec<String>);

        impl TranscriptSink for Listener {
            type Error = DictationError;

            fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn set_application(&mut self, application: &Application) {
                self.0.push(format!("for {}", application.name));
            }

            fn typed_into(&mut self, application: &Application) {
                self.0.push(format!("typed into {}", application.name));
            }

            fn recording_finished(
                &mut self,
                _recording: &mut RecordingReader,
                _result: Result<(), &DictationError>,
            ) {
                self.0.push("finished".into());
            }
        }

        struct Typist {
            application: Application,
            fails: bool,
        }

        impl TranscriptSink for Typist {
            type Error = DictationError;

            fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                if self.fails {
                    return Err(DictationError::DeliveryTargetChanged);
                }
                Ok(())
            }

            fn target_application(&self) -> Option<&Application> {
                Some(&self.application)
            }

            fn typed_application(&self) -> Option<&Application> {
                Some(&self.application)
            }
        }

        for (fails, expected) in [
            (false, &["for Notes", "typed into Notes", "finished"][..]),
            (true, &["for Notes", "finished"]),
        ] {
            let typist = Typist {
                application: Application {
                    name: "Notes".into(),
                    bundle_id: None,
                },
                fails,
            };
            let (events, _stages) = stage_events();
            let (_directory, capture) = capture();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::complete(Answering("hello")),
                (Listener(Vec::new()), typist),
            );

            let result = pipeline.run_observed(
                settings(DeliveryMode::Complete, OutputMode::Insert),
                &events,
            );

            assert_eq!(result.is_err(), fails);
            let (listener, _) = &*pipeline.sinks();
            assert_eq!(listener.0, expected);
        }
    }

    #[test]
    fn the_sinks_get_the_whole_recording_that_streaming_released() {
        struct WholeRecording(Arc<Mutex<Option<(u64, usize)>>>);

        impl TranscriptSink for WholeRecording {
            type Error = DictationError;

            fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn dictation_started(
                &mut self,
                _settings: &DictationSettings,
                _control: &Arc<ExecutionControl>,
            ) -> Result<(), DictationError> {
                Ok(())
            }

            fn recording_finished(
                &mut self,
                recording: &mut RecordingReader,
                _result: Result<(), &DictationError>,
            ) {
                recording.fill().unwrap();
                *self.0.lock().unwrap() = Some((recording.held_from(), recording.samples().len()));
            }
        }

        let seen = Arc::new(Mutex::new(None));
        let (_directory, capture) = judged_capture();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::stream(Stream::Native, Parts(&["please meet me", "at the office"])),
            WholeRecording(Arc::clone(&seen)),
        );

        pipeline
            .execute(
                streaming(),
                PressAudio::Captured,
                &ExecutionControl::for_test(),
                &DictationEventEmitter::unsubscribed(),
                &mut FixedNames(Arc::default()),
            )
            .unwrap();

        assert_eq!(*seen.lock().unwrap(), Some((0, 64_000)));

        // The decode of the whole press leaves them every sample too.
        let capture = late_speech();
        let engine = hearing_better_whole("turn left", Arc::default());
        let pipeline = DictationPipeline::new(capture, engine, WholeRecording(Arc::clone(&seen)))
            .hearing_speech(Some(Loud));
        pipeline
            .run(settings(DeliveryMode::Complete, OutputMode::Insert))
            .unwrap();

        assert_eq!(*seen.lock().unwrap(), Some((0, 80_000)));
    }

    #[test]
    fn complete_delivery_keeps_held_words_through_a_pause() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        let mut published = holding_twenty(&settings, &control, &events, &mut sinks);

        published
            .publish_after_pause(Pause::Heard, Instant::now() + DEFERRED_WAIT, &mut sinks)
            .unwrap();

        assert_eq!(segments(&log), ["segment:it is"]);
    }

    #[test]
    fn complete_delivery_keeps_a_held_mark_whatever_the_next_reading() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        for (text, sentence_ended_before) in [
            ("I have twenty.", HeardBoundary::Unknown),
            ("one apple.", HeardBoundary::GoesOn),
        ] {
            let mut heard = heard(text);
            heard.segment = heard.segment.with_boundary_before(sentence_ended_before);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }

        // The whole transcript, "I have twenty. one apple.", types the same.
        assert_eq!(segments(&log), ["segment:I have", "segment:20. one apple."]);
    }

    /// A streamed press whose decoder finalizes "it is twenty", waits past
    /// [`DEFERRED_WAIT`] writing `meanwhile`, then finalizes "one".
    fn paused_after_twenty(meanwhile: &'static str) -> Vec<String> {
        use aria_kit::transcription::{
            OperationProgress, OperationSource, OperationStep, TranscriptUpdate,
        };

        let model = Operations(move |_: &CancelToken| {
            let mut step = 0;
            OperationSource::with_progress("scripted", move |reader, _| {
                step += 1;
                reader.fill().map_err(TranscriptionError::Capture)?;
                let decoded_to = reader.held_to();
                let update = match step {
                    1 => TranscriptUpdate::Finalized(TranscriptSegment::new("it is twenty", None)?),
                    2 => {
                        std::thread::sleep(DEFERRED_WAIT + Duration::from_millis(100));
                        TranscriptUpdate::Provisional {
                            text: meanwhile.to_owned(),
                            source_window: None,
                        }
                    }
                    3 => TranscriptUpdate::Finalized(TranscriptSegment::new("one", None)?),
                    _ => {
                        return Ok(OperationProgress {
                            step: OperationStep::Complete {
                                transcript: Transcript::new("it is twenty one")?,
                                retained_from: 0,
                                decoded_to,
                            },
                            words_settled: true,
                        });
                    }
                };
                Ok(OperationProgress {
                    words_settled: !matches!(&update, TranscriptUpdate::Provisional { text, .. } if !text.is_empty()),
                    step: OperationStep::Update {
                        update,
                        retained_from: 0,
                        decoded_to,
                        completed: None,
                    },
                })
            })
        });
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::<_, Streaming>::delegated(model),
            (log.history(), log.cursor()),
        );
        pipeline.run(streaming()).unwrap();
        segments(&log)
    }

    #[test]
    fn a_pause_in_the_press_types_the_held_number() {
        assert_eq!(
            paused_after_twenty(""),
            ["segment:it is", "segment:20", "segment:one"]
        );
    }

    const LONG_MID_SENTENCE_PAUSE: &[(f32, usize)] =
        &[(0.5, 24_000), (0.0, 96_000), (0.9, 24_000), (0.0, 8_000)];

    #[test]
    fn agreement_keeps_a_pause_the_detector_heard_before_the_first_release() {
        let audio = runs_of(LONG_MID_SENTENCE_PAUSE);
        let model = Hypotheses(|samples: &[f32]| {
            Ok(if samples.contains(&0.5) {
                timed("it is twenty", &[(0.0, 0.25), (0.25, 0.5), (0.5, 1.5)])
            } else {
                timed("one more thing", &[(0.0, 0.5), (0.5, 1.0), (1.0, 1.5)])
            })
        });
        let (result, log) = press(
            Finished(audio),
            Transcription::agreement(Cadence::from_millis(5_000, 20_000), model),
            Some(Loud),
            DeliveryMode::Streaming,
        );
        assert_eq!(result.unwrap().text, "it is 20 one more thing");
        assert_eq!(delivered(&log), "it is 20 one more thing");
    }

    #[test]
    fn a_pause_after_a_number_cannot_split_queued_remote_words() {
        let model = Operations(|_: &CancelToken| {
            let first = TranscriptSegment::new("it is twenty", Some(0..16_000))
                .unwrap()
                .with_word_spans(vec![0..4_000, 4_000..8_000, 8_000..16_000])
                .unwrap();
            source_for_segments(
                "remote",
                vec![first, timed_segment("one", 16_000..24_000)],
                "it is twenty one",
                Arc::default(),
            )
        });
        let (result, log) = press(
            Finished(runs_of(&[(0.5, 24_000), (0.0, 96_000)])),
            Transcription::<_, Streaming>::delegated(model),
            Some(Loud),
            DeliveryMode::Streaming,
        );
        assert_eq!(result.unwrap().text, "it is 21");
        assert_eq!(delivered(&log), "it is 21");
    }

    #[test]
    fn a_delegated_release_uses_the_pause_inside_or_between_segments() {
        let words = "it is twenty one more thing";
        let untimed = |text: &str, window| {
            TranscriptSegment::new(text, None)
                .unwrap()
                .with_source_window(window)
                .unwrap()
        };
        let placed = |twenty, one| {
            TranscriptSegment::new(words, Some(0..144_000))
                .unwrap()
                .with_word_spans(vec![
                    0..4_000,
                    4_000..8_000,
                    twenty,
                    one,
                    132_000..138_000,
                    138_000..144_000,
                ])
                .unwrap()
                .with_source_window(0..152_000)
                .unwrap()
        };
        for (segments, expected) in [
            (vec![untimed(words, 0..152_000)], "it is 20 one more thing"),
            (
                vec![
                    untimed("it is twenty", 0..24_000),
                    untimed("one more thing", 120_000..152_000),
                ],
                "it is 20 one more thing",
            ),
            (
                vec![placed(8_000..24_000, 120_000..132_000)],
                "it is 20 one more thing",
            ),
            (
                vec![
                    TranscriptSegment::new("it is twenty one", Some(0..120_000))
                        .unwrap()
                        .with_word_spans(vec![
                            0..4_000,
                            4_000..8_000,
                            8_000..24_000,
                            120_000..120_000,
                        ])
                        .unwrap(),
                    untimed("more thing", 132_000..144_000),
                ],
                "it is 20 one more thing",
            ),
            (
                vec![placed(8_000..126_000, 126_000..132_000)],
                "it is 20 one more thing",
            ),
            (
                vec![placed(8_000..16_000, 16_000..24_000)],
                "it is 21 more thing",
            ),
            (
                vec![placed(120_000..126_000, 126_000..132_000)],
                "it is 21 more thing",
            ),
            (
                vec![placed(117_952..126_000, 126_000..132_000)],
                "it is 21 more thing",
            ),
        ] {
            let model = Operations(move |_: &CancelToken| {
                source_for_segments("remote", segments.clone(), words, Arc::default())
            });
            let audio = runs_of(LONG_MID_SENTENCE_PAUSE);
            let (result, log) = press(
                Finished(audio),
                Transcription::<_, Streaming>::delegated(model),
                Some(Loud),
                DeliveryMode::Streaming,
            );
            assert_eq!(result.unwrap().text, expected);
            assert_eq!(delivered(&log), expected);
        }
    }

    #[test]
    fn a_native_flush_keeps_the_number_on_its_side_of_the_pause() {
        struct Timed(bool);

        impl Recognizer for Timed {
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
                panic!("native stream expected")
            }

            fn open_stream(
                &self,
                _: &Language,
                _: &CancelToken,
            ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
                struct Chunks(std::array::IntoIter<Hypothesis, 5>);
                impl ChunkStream for Chunks {
                    fn chunk_samples(&self) -> usize {
                        16_000
                    }

                    fn feed(&mut self, _: &[f32]) -> Result<Emitted, TranscriptionError> {
                        Ok(Emitted {
                            words: self.0.next().unwrap(),
                            joins_previous: false,
                        })
                    }
                }
                let (before, after) = if self.0 {
                    (
                        timed("it is", &[(0.0, 0.25), (0.25, 0.5)]),
                        timed("twenty", &[(0.0, 0.25)]),
                    )
                } else {
                    (
                        timed("it is twenty", &[(0.0, 0.25), (0.25, 0.5), (0.5, 1.0)]),
                        Hypothesis::new(""),
                    )
                };
                let answers = [
                    before,
                    Hypothesis::new(""),
                    Hypothesis::new(""),
                    after,
                    timed("one more thing", &[(0.0, 0.1), (0.1, 0.2), (0.2, 0.3)]),
                ];
                Ok(Some(Box::new(Chunks(answers.into_iter()))))
            }
        }

        for (after_pause, expected) in [
            (true, "it is 21 more thing"),
            (false, "it is 20 one more thing"),
        ] {
            let audio = runs_of(&[(0.5, 16_000), (0.0, 34_048), (0.9, 13_952)]);
            let (result, log) = press(
                Finished(audio),
                Transcription::stream(Stream::Native, Timed(after_pause)),
                Some(Loud),
                DeliveryMode::Streaming,
            );
            assert_eq!(result.unwrap().text, expected);
            assert_eq!(delivered(&log), expected);
        }
    }

    #[test]
    fn native_numbers_join_within_a_phrase_but_not_across_a_possible_pause() {
        let cases: [(usize, &[&str], &str); 4] = [
            (
                22_400,
                &["it is twenty", "", "one more thing"],
                "it is 21 more thing",
            ),
            (
                25_600,
                &["it is twenty one", "", "more thing"],
                "it is 21 more thing",
            ),
            (
                25_600,
                &["it is twenty", "", "one more thing"],
                "it is 20 one more thing",
            ),
            (
                25_600,
                &["", "", "it is twenty one more thing"],
                "it is 20 one more thing",
            ),
        ];
        for (gap, parts, expected) in cases {
            let audio = runs_of(&[(0.5, 12_800), (0.0, gap), (0.9, 35_200 - gap)]);
            let (result, log) = press(
                Finished(audio),
                Transcription::stream(Stream::Native, Parts(parts)),
                Some(Loud),
                DeliveryMode::Streaming,
            );
            assert_eq!(result.unwrap().text, expected, "{gap}: {parts:?}");
            assert_eq!(delivered(&log), expected, "{gap}: {parts:?}");
        }
    }

    #[test]
    fn a_native_word_held_through_six_seconds_of_silence_ends_the_number() {
        let audio = runs_of(LONG_MID_SENTENCE_PAUSE);
        let (result, log) = press(
            Finished(audio),
            Transcription::stream(
                Stream::Native,
                Parts(&["", "it is twenty", "", "", "", "", "", "", "one more thing"]),
            ),
            Some(Loud),
            DeliveryMode::Streaming,
        );
        assert_eq!(result.unwrap().text, "it is 20 one more thing");
        assert_eq!(delivered(&log), "it is 20 one more thing");
    }

    #[test]
    fn a_held_number_waits_while_the_decoder_writes_on() {
        assert_eq!(paused_after_twenty("one"), ["segment:it is", "segment:21"]);
    }

    #[cfg(feature = "latency-bench")]
    mod marked {
        use super::*;

        const MARKED: &str = "latency_marks";

        static SEEN: Mutex<Vec<(tracing::span::Id, aria_kit::marks::Mark)>> =
            Mutex::new(Vec::new());

        struct MarkRecorder;

        impl<S> tracing_subscriber::Layer<S> for MarkRecorder
        where
            S: tracing::Subscriber + for<'a> tracing_subscriber::registry::LookupSpan<'a>,
        {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                context: tracing_subscriber::layer::Context<'_, S>,
            ) {
                let Some(span) = context
                    .event_scope(event)
                    .and_then(|scope| scope.from_root().find(|span| span.name() == MARKED))
                else {
                    return;
                };
                let mark = aria_kit::marks::Mark::from_event(event)
                    .expect("an emitter wrote every event on the marks target");
                SEEN.lock().unwrap().push((span.id(), mark));
            }
        }

        /// A thread-local subscriber misses decoder events. The global
        /// subscriber uses a separate span for each test.
        fn marks_of(act: impl FnOnce()) -> Vec<aria_kit::marks::Mark> {
            static INSTALLED: std::sync::Once = std::sync::Once::new();
            INSTALLED.call_once(|| {
                use tracing_subscriber::layer::SubscriberExt;
                let marks = tracing_subscriber::filter::filter_fn(|metadata| {
                    metadata.target() == aria_kit::marks::TARGET || metadata.name() == MARKED
                });
                let subscriber = tracing_subscriber::registry()
                    .with(tracing_subscriber::Layer::with_filter(MarkRecorder, marks));
                tracing::subscriber::set_global_default(subscriber)
                    .expect("no other test installs a global subscriber");
            });
            let span = tracing::info_span!(MARKED);
            let id = span.id().expect("the global subscriber records the span");
            span.in_scope(act);
            let mut seen = SEEN.lock().unwrap();
            let (ours, others): (Vec<_>, Vec<_>) = std::mem::take(&mut *seen)
                .into_iter()
                .partition(|(span, _)| *span == id);
            *seen = others;
            ours.into_iter().map(|(_, mark)| mark).collect()
        }

        #[test]
        fn a_streamed_press_marks_each_word_from_decoder_to_field() {
            use crate::dictation::Placed;
            use crate::dictation::testing::WatchLog;
            use aria_kit::marks::Mark;
            use aria_kit::transcription::{OperationSource, OperationStep, TranscriptUpdate};
            use std::collections::BTreeSet;

            let model = Operations(|_: &CancelToken| {
                let mut step = 0;
                OperationSource::new("scripted", move |reader, _previews| {
                    step += 1;
                    reader.fill().map_err(TranscriptionError::Capture)?;
                    let decoded_to = reader.held_to();
                    let text = match step {
                        1 => "it is twenty",
                        2 => "one apple",
                        _ => {
                            return Ok(OperationStep::Complete {
                                transcript: Transcript::new("it is twenty one apple")?,
                                retained_from: 0,
                                decoded_to,
                            });
                        }
                    };
                    Ok(OperationStep::Update {
                        update: TranscriptUpdate::Finalized(TranscriptSegment::new(text, None)?),
                        retained_from: 0,
                        decoded_to,
                        completed: None,
                    })
                })
            });
            let (_directory, capture) = capture();
            let log = CallLog::default();
            let watch = Arc::new(WatchLog::default());
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::<_, Streaming>::delegated(model),
                (log.history(), log.cursor().with_watch(watch.clone())),
            );

            let seen = marks_of(|| {
                pipeline.run(streaming()).unwrap();
            });

            assert_eq!(segments(&log), ["segment:it is", "segment:21 apple"]);
            let mut finalized: Vec<u32> = seen
                .iter()
                .flat_map(|mark| match mark {
                    Mark::Finalized { words, .. } => words.as_slice(),
                    _ => &[],
                })
                .copied()
                .collect();
            finalized.sort_unstable();
            assert_eq!(finalized, (0..5).collect::<Vec<_>>());
            let released: BTreeSet<u32> = seen
                .iter()
                .flat_map(|mark| match mark {
                    Mark::Released { words } => words.as_slice(),
                    _ => &[],
                })
                .copied()
                .collect();
            assert!(released.iter().all(|word| finalized.contains(word)));
            let pieces: Vec<&[u32]> = seen
                .iter()
                .filter_map(|mark| match mark {
                    Mark::Sink { words, .. } => Some(words.as_slice()),
                    _ => None,
                })
                .collect();
            assert_eq!(pieces.len(), 2);
            for piece in &pieces {
                assert!(piece.iter().all(|word| released.contains(word)));
            }
            let layouts: Vec<Vec<Placed>> =
                watch.seen().into_iter().map(|seen| seen.layout).collect();
            let placed = |piece, bytes| Placed { piece, bytes };
            assert_eq!(layouts, [[placed(0, 0..5)], [placed(1, 1..9)]]);
            let held = seen
                .iter()
                .position(|mark| matches!(mark, Mark::Held { .. }))
                .expect("a word was held");
            assert_eq!(seen[held], Mark::Held { words: vec![2] });
            assert!(seen[held..].iter().any(|mark| matches!(
                mark,
                Mark::CorrectionStarted { words } if words.starts_with(&[2, 3])
            )));
            assert_eq!(pieces[1], [2, 3, 4]);
            assert!(seen.contains(&Mark::Admitting {
                admission: aria_kit::speaker::Admission::Everyone,
            }));
            let phases: Vec<aria_kit::marks::Phase> = seen
                .iter()
                .filter_map(|mark| match mark {
                    Mark::PhaseTimed { phase, .. } => Some(*phase),
                    _ => None,
                })
                .collect();
            assert_eq!(
                phases,
                [
                    aria_kit::marks::Phase::Recording,
                    aria_kit::marks::Phase::Transcription
                ]
            );
        }

        #[test]
        fn a_piece_marks_its_sources_per_word_only_while_cleanup_keeps_each_word() {
            use aria_kit::marks::Mark;

            for (cleaned, per_word) in [("It is fine", true), ("it was fine", false)] {
                let control = ExecutionControl::for_test();
                let events = DictationEventEmitter::unsubscribed();
                let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
                let mut published =
                    Published::new(&settings, no_terms(), &control, &events, Instant::now());
                let log = CallLog::default();
                let mut sinks = (log.history(), log.cursor());
                let heard = heard("it is fine");

                let seen = marks_of(|| {
                    publish_corrected(&mut published, heard, cleaned, &mut sinks).unwrap();
                });

                let pieces: Vec<&Mark> = seen
                    .iter()
                    .filter(|mark| matches!(mark, Mark::Sink { .. }))
                    .collect();
                let piece = Mark::Sink {
                    piece: 0,
                    words: vec![0, 1, 2],
                    per_word,
                };
                assert_eq!(pieces, [&piece], "{cleaned}");
            }
        }
    }

    #[test]
    fn held_words_that_fail_to_type_fail_the_press() {
        /// Rejects the number the press ended on, as the cursor does once
        /// focus moved.
        struct FailingNumber;

        impl TranscriptSink for FailingNumber {
            type Error = DictationError;

            fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), DictationError> {
                if utterance.text == "21" {
                    return Err(DictationError::DeliveryTargetChanged);
                }
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }
        }

        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Streaming, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let heard = heard("it is twenty one");
        publish_corrected(
            &mut published,
            heard,
            "it is twenty one",
            &mut FailingNumber,
        )
        .unwrap();
        let whole = Transcript::new("unused").unwrap();

        let result = published.finish(finished(whole), false, &mut FailingNumber);

        assert!(matches!(result, Err(DictationError::DeliveryTargetChanged)));
    }

    #[test]
    fn complete_delivery_publishes_segments_unjoined() {
        let control = ExecutionControl::for_test();
        let events = DictationEventEmitter::unsubscribed();
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let mut published =
            Published::new(&settings, no_terms(), &control, &events, Instant::now());
        let log = CallLog::default();
        let mut sinks = (log.history(), log.cursor());
        for text in ["we should.", "And ship it."] {
            let heard = heard(text);
            publish_corrected(&mut published, heard, text, &mut sinks).unwrap();
        }

        assert_eq!(
            log.entries(),
            ["segment:we should.", "segment:And ship it."]
        );
    }

    #[test]
    fn unverified_words_are_typed_without_owner_provenance() {
        for mode in [DeliveryMode::Streaming, DeliveryMode::Complete] {
            let (_directory, capture) = replay(|directory| fixture_of(directory, 4_000));
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                capture,
                diarizer(VoiceByLevel),
                Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("yeah")),
                (log.history(), log.cursor()),
            );
            let (send, receive) = std::sync::mpsc::channel();
            let events = DictationEventEmitter::forwarded_by(move |event| {
                if let super::super::DictationEvent::Stage(DictationStage::SpeakerChanged(voice)) =
                    event
                {
                    send.send(voice).unwrap();
                }
            });
            let result = pipeline
                .run_observed(own_voice_only(settings(mode, OutputMode::Insert)), &events)
                .unwrap();
            assert_eq!(result.text, "yeah");
            assert!(
                !result.own_voice,
                "admission is not owner verification: {mode:?}"
            );
            let voices: Vec<_> = receive.try_iter().collect();
            assert!(voices.contains(&HeardSpeaker::Typed(None)));
            assert!(!voices.contains(&HeardSpeaker::KeptOut));
        }
    }

    #[test]
    fn the_voice_the_walk_ends_on_is_announced() {
        // A slow subscriber holds the press on the first voice it hears
        // while the walk closes the turn and ends.
        let (_directory, capture) = replay(|directory| fixture_of(directory, 4_000));
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(VoiceByLevel),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("yeah")),
            (log.history(), log.cursor()),
        );
        let (send, receive) = std::sync::mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let super::super::DictationEvent::Stage(DictationStage::SpeakerChanged(voice)) =
                event
            {
                if voice == HeardSpeaker::Undecided {
                    std::thread::sleep(Duration::from_millis(500));
                }
                send.send(voice).unwrap();
            }
        });
        pipeline
            .run_observed(
                own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
                &events,
            )
            .unwrap();
        let voices: Vec<_> = receive.try_iter().collect();
        assert_eq!(
            voices.last(),
            Some(&HeardSpeaker::Typed(None)),
            "{voices:?}"
        );
    }

    /// Runs one press and returns its result and the sink log.
    fn press<C: AudioCapture, T: Recognizer, M: Mode, V: VoiceActivityDetector + Send>(
        capture: C,
        transcription: Transcription<T, M>,
        detector: Option<V>,
        delivery: DeliveryMode,
    ) -> (Result<DictationResult, DictationError>, Vec<String>) {
        let log = CallLog::default();
        let pipeline =
            DictationPipeline::new(capture, transcription, (log.history(), log.cursor()))
                .hearing_speech(detector);
        let result = pipeline.run(settings(delivery, OutputMode::Insert));
        (result, log.entries())
    }

    #[test]
    fn a_press_without_speech_types_nothing() {
        let gate = crate::speaker::speech_gate;
        let agreement =
            || Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("Mm-hmm."));
        let presses = [
            press(capture().1, agreement(), gate(), DeliveryMode::Streaming),
            press(capture().1, agreement(), gate(), DeliveryMode::Complete),
            press(
                capture().1,
                Transcription::complete(Answering("Mm-hmm.")),
                gate(),
                DeliveryMode::Complete,
            ),
        ];

        for (index, (result, log)) in presses.into_iter().enumerate() {
            assert!(
                matches!(result, Err(DictationError::NoSpeech)),
                "press {index}"
            );
            assert_eq!(log, ["prepare:Insert"], "press {index}");
        }
    }

    #[test]
    fn a_press_with_speech_types_its_words() {
        let agreement =
            || Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello"));
        let presses = [
            press(
                capture().1,
                agreement(),
                Some(Loud),
                DeliveryMode::Streaming,
            ),
            press(capture().1, agreement(), Some(Loud), DeliveryMode::Complete),
            press(
                capture().1,
                Transcription::complete(Answering("hello")),
                Some(Loud),
                DeliveryMode::Complete,
            ),
        ];

        for (index, (result, log)) in presses.into_iter().enumerate() {
            assert_eq!(
                result.expect("the press is heard").text,
                "hello",
                "press {index}"
            );
            assert_eq!(delivered(&log), "hello", "press {index}");
        }
    }

    /// Guesses a word wherever its window opens on more silence than the
    /// decoder's lead-in, as a recognizer does. Counts its decodes.
    fn guessing_in_silence() -> (impl Recognizer, Arc<std::sync::atomic::AtomicUsize>) {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let lead_in = aria_kit::voice_activity::LEAD_IN_FRAMES * Loud::FRAME_SAMPLES;
        let decodes = Arc::new(AtomicUsize::new(0));
        let engine = Hypotheses({
            let decodes = Arc::clone(&decodes);
            move |samples: &[f32]| {
                decodes.fetch_add(1, Ordering::SeqCst);
                let silent = samples.iter().take_while(|sample| **sample == 0.0).count();
                Ok(Hypothesis::new(if silent > lead_in {
                    "Yeah. hello"
                } else {
                    "hello"
                }))
            }
        });
        (engine, decodes)
    }

    #[test]
    fn a_stream_never_decodes_the_silence_before_the_speech() {
        let mut audio = vec![0.0; 8000];
        audio.extend(SPEECH);
        let (engine, _decodes) = guessing_in_silence();
        let (result, log) = press(
            Finished(audio),
            Transcription::agreement(Cadence::from_millis(100, 20_000), engine),
            Some(Loud),
            DeliveryMode::Streaming,
        );

        assert_eq!(result.expect("the press is heard").text, "hello");
        assert_eq!(delivered(&log), "hello");
    }

    /// Hears speech in any sound, as [`Loud`] does, in frames of `FRAME`
    /// samples, spending `.0` on every 100 ms of audio.
    struct SlowLoud<const FRAME: usize>(Duration, usize);

    impl<const FRAME: usize> VoiceActivityDetector for SlowLoud<FRAME> {
        const FRAME_SAMPLES: usize = FRAME;

        fn probability(
            &mut self,
            frame: &[i16],
        ) -> Result<f32, aria_kit::voice_activity::VoiceActivityError> {
            self.1 += FRAME;
            if self.1 >= 1_600 {
                self.1 -= 1_600;
                std::thread::sleep(self.0);
            }
            Ok(if frame.iter().any(|&sample| sample != 0) {
                1.0
            } else {
                0.0
            })
        }
    }

    /// How long each thread of a lockstep press takes over its work.
    #[derive(Clone, Copy)]
    struct Speeds {
        walk: Duration,
        decode: Duration,
        caller: Duration,
    }

    /// What a lockstep press did: the width of every window decoded, every
    /// call it made to its sinks, and the text typed.
    type Pressed = (Vec<usize>, Vec<String>, String);

    #[test]
    fn repeated_written_digits_correct_the_number_at_the_cursor() {
        let (.., log, text) = lockstep_press::<4>(
            vec![0.5; 50_000],
            |samples| {
                let call = (0.0, 0.22);
                let four = (0.22, 0.48);
                let middle = (0.48, 0.95);
                let one = (0.95, 1.4);
                match samples.len() {
                    ..24_000 => timed("call four", &[call, four]),
                    24_000..32_000 => timed("call four five one", &[call, four, middle, one]),
                    32_000..48_000 => timed("call 491", &[call, (0.22, 1.4)]),
                    _ => timed(
                        "call four nine one today",
                        &[call, four, middle, one, (1.4, 2.85)],
                    ),
                }
            },
            EVEN,
        );
        assert_eq!(text, "call 491 today");
        assert_eq!(delivered(&log), text);
    }

    fn runs_of(runs: &[(f32, usize)]) -> Vec<f32> {
        runs.iter()
            .flat_map(|&(level, samples)| std::iter::repeat_n(level, samples))
            .collect()
    }

    fn lockstep_press<const FRAME: usize>(
        audio: Vec<f32>,
        hear: fn(&[f32]) -> Hypothesis,
        speeds: Speeds,
    ) -> Pressed {
        let Speeds {
            walk,
            decode,
            caller,
        } = speeds;
        let directory = tempfile::tempdir().expect("test directory is created");
        let path = directory.path().join("press.wav");
        aria_kit::audio::write_wav(
            &path,
            &aria_kit::audio::Clip::new(16_000, audio).expect("canonical audio"),
        )
        .expect("the press is written");
        let capture = WavReplayCapture::new(Duration::from_secs(10), &path, ReplayPace::Lockstep)
            .expect("the press is replayable");
        let windows = Arc::new(Mutex::new(Vec::new()));
        let engine = Hypotheses({
            let windows = Arc::clone(&windows);
            move |samples: &[f32]| {
                windows.lock().unwrap().push(samples.len());
                std::thread::sleep(decode);
                Ok(hear(samples))
            }
        });
        let (done, finished) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let log = CallLog::default();
            let pipeline = DictationPipeline::new(
                capture,
                Transcription::agreement(Cadence::from_millis(500, 20_000), engine),
                (log.history(), log.cursor()),
            )
            .hearing_speech(Some(SlowLoud::<FRAME>(walk, 0)));
            // The caller's thread runs every observer, so a slow one slows
            // that thread.
            let events = DictationEventEmitter::forwarded_by(move |_event| {
                std::thread::sleep(caller);
            });
            let result = pipeline.run_observed(
                settings(DeliveryMode::Streaming, OutputMode::Insert),
                &events,
            );
            let _ = done.send((result, log.entries()));
        });
        let (result, log) = finished
            .recv_timeout(Duration::from_secs(60))
            .expect("a lockstep press ends");
        let text = result.expect("the press is heard").text;
        let windows = windows.lock().unwrap().clone();
        (windows, log, text)
    }

    /// The same press with each of its threads slowed in turn.
    fn slowed(even: Speeds) -> [(&'static str, Speeds); 3] {
        let slow = Duration::from_millis(3);
        [
            ("speech detector", Speeds { walk: slow, ..even }),
            (
                "decoder",
                Speeds {
                    decode: slow,
                    ..even
                },
            ),
            (
                "caller",
                Speeds {
                    caller: slow,
                    ..even
                },
            ),
        ]
    }

    const EVEN: Speeds = Speeds {
        walk: Duration::ZERO,
        decode: Duration::ZERO,
        caller: Duration::ZERO,
    };

    #[test]
    fn a_lockstep_press_decodes_the_same_windows_however_fast_its_threads_run() {
        fn hear(samples: &[f32]) -> Hypothesis {
            Hypothesis::new(if samples.contains(&0.5) { "hello" } else { "" })
        }
        // Each length moves, by one chunk, the moment the walk sees the
        // long gap. One of them lands that moment right where the decoder
        // checks the speech map.
        for spoken in (8_000..16_000).step_by(1_600) {
            let audio = runs_of(&[
                (0.0, 4_000),
                (0.5, 8_000),
                (0.0, 24_000),
                (0.5, spoken),
                (0.0, 64_000),
                (0.5, 8_000),
                (0.0, 16_000),
            ]);
            let pressed = lockstep_press::<4>(audio.clone(), hear, EVEN);

            assert!(!pressed.0.is_empty());
            for (thread, speeds) in slowed(EVEN) {
                let slowed = lockstep_press::<4>(audio.clone(), hear, speeds);
                assert_eq!(slowed, pressed, "a slow {thread}, {spoken}");
            }
        }
    }

    #[test]
    fn a_press_without_speech_is_never_decoded() {
        let (engine, decodes) = guessing_in_silence();
        let (result, _log) = press(
            Finished(vec![0.0; 16_000]),
            Transcription::agreement(Cadence::from_millis(100, 20_000), engine),
            Some(Loud),
            DeliveryMode::Streaming,
        );

        assert!(matches!(result, Err(DictationError::NoSpeech)));
        assert_eq!(decodes.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[test]
    fn a_relayed_recording_without_speech_is_refused() {
        let (_directory, capture) = capture();
        let pipeline =
            DictationPipeline::new(capture, Transcription::complete(Answering("Mm-hmm.")), ())
                .hearing_speech(Some(Loud));
        let mut silent = RecordingReader::from_samples(&[0.0; 16_000]);
        let mut spoken = RecordingReader::from_samples(&[0.5; 16_000]);

        let refused = pipeline.transcribed(&mut silent, false, &CancelToken::never());
        let heard = pipeline.transcribed(&mut spoken, false, &CancelToken::never());

        assert!(matches!(refused, Err(DictationError::NoSpeech)));
        assert_eq!(
            heard.expect("the recording is heard").transcript.as_str(),
            "Mm-hmm."
        );
    }

    #[test]
    fn the_stop_cue_leaves_no_text_to_undo_with_escape() {
        use crate::dictation::undo::UndoTracker;
        use crate::dictation::{ActiveDictation, DictationEvent, EscapeRule};
        use crate::microphone::{Admitted, Gate};

        let gate = Gate::new();
        let control = ExecutionControl::for_test_lasting(
            EscapeRule::Cancels,
            aria_kit::cancel::CancelToken::new(),
            std::time::Duration::from_secs(5),
        );
        let Admitted::Claimed(claim) = gate.admit_dictation(StopMode::Manual, Arc::clone(&control))
        else {
            panic!("an idle microphone admits a dictation");
        };
        let claim = Arc::new(claim);
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);
        let tracker = UndoTracker::default();
        tracker.start(&control, &settings, &claim, &gate);
        let undo = tracker.current().unwrap();
        let dictation = ActiveDictation::new(Arc::clone(&control));
        let field = Arc::new(Mutex::new(String::from("Draft: dictated")));
        undo.insertion()
            .record_test_insertion(Arc::clone(&field), " dictated");
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let DictationEvent::Stage(DictationStage::Delivered { .. }) = event {
                assert!(!dictation.take_escape());
                assert!(tracker.current().is_none());
                assert!(undo.request_undo().is_none());
            }
        });
        let pipeline = DictationPipeline::new(
            Finished(SPEECH.to_vec()),
            Transcription::complete(Answering("dictated")),
            CallLog::default().cursor(),
        );

        pipeline
            .execute(
                settings,
                PressAudio::Captured,
                &control,
                &events,
                &mut FixedNames(Arc::default()),
            )
            .unwrap();

        assert_eq!(Arc::strong_count(&field), 1);
        assert_eq!(*field.lock().unwrap(), "Draft: dictated");
    }

    /// The pill reads where the text went off this event, so the outcome
    /// has to survive the whole press, not only the delivery call.
    #[test]
    fn the_delivered_stage_names_where_the_text_went() {
        let (events, stages) = stage_events();
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("hello")),
            (log.history(), log.cursor()),
        );
        let settings = settings(DeliveryMode::Complete, OutputMode::Insert);

        pipeline
            .run_observed(settings, &events)
            .expect("the press succeeds");
        drop(events);

        assert!(
            stages.iter().any(|stage| stage
                == DictationStage::Delivered {
                    outcome: Some(super::super::DeliveryOutcome::Inserted),
                    words: 1,
                }),
            "the delivered stage should carry its outcome"
        );
    }

    /// A client reads the terminal stage as the end. The replay here never
    /// polls its stop, so it announces no capture end; what holds is that
    /// nothing follows the failure.
    #[test]
    fn a_failed_press_ends_on_its_failure() {
        let (events, stages) = stage_events();
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(Voice(OTHER)),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let settings = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));

        let result = pipeline.run_observed(settings, &events);
        drop(events);

        assert!(
            matches!(result, Err(DictationError::NoSpeech)),
            "{result:?}"
        );
        assert_eq!(log.entries(), ["prepare:Insert"]);
        // The ring may skip a state the walk passed through, so only its
        // last word before the failure is pinned.
        let stages: Vec<_> = stages.iter().collect();
        assert_eq!(
            stages.first(),
            Some(&DictationStage::Recording {
                id: RecordingId(0),
                origin: crate::dictation::RecordingOrigin::Local,
                delivery: DeliveryMode::Streaming,
                route: crate::dictation::TranscriptRoute::Deliver
            })
        );
        assert_eq!(
            stages[stages.len().saturating_sub(2)..],
            [
                DictationStage::SpeakerChanged(HeardSpeaker::KeptOut),
                DictationStage::Failed(RpcErrorCode::NoSpeech),
            ]
        );
    }

    /// A dropped Return comes after the terminal stage, so the overlay
    /// shows it last.
    #[test]
    fn a_dropped_return_follows_the_terminal_stage() {
        struct DropsReturn;

        impl TranscriptSink for DropsReturn {
            type Error = DictationError;

            fn segment(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
                Ok(())
            }

            fn dictation_started(
                &mut self,
                _settings: &DictationSettings,
                control: &Arc<ExecutionControl>,
            ) -> Result<(), DictationError> {
                let _armed = control.arm_return(1, aria_platform::delivery::TargetFocus::Ready);
                assert!(control.take_return());
                Ok(())
            }
        }

        let (events, stages) = stage_events();
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(Voice(OTHER)),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), DropsReturn),
        );
        let settings = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));

        let result = pipeline.run_observed(settings, &events);
        drop(events);

        assert!(matches!(result, Err(DictationError::NoSpeech)));
        let stages: Vec<_> = stages.iter().collect();
        assert_eq!(
            stages[stages.len().saturating_sub(2)..],
            [
                DictationStage::Failed(RpcErrorCode::NoSpeech),
                DictationStage::ReturnDropped,
            ]
        );
    }

    #[test]
    fn a_relayed_recording_is_heard_only_in_the_enrolled_voice() {
        for voice in [OWN, OTHER] {
            let (_directory, capture) = judged_capture();
            let pipeline = filtered_pipeline(
                capture,
                diarizer(Voice(voice)),
                Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
                (),
            );
            let mut recording = RecordingReader::from_samples(&[0.5; 64_000]);

            let heard = pipeline.transcribed(&mut recording, true, &CancelToken::never());

            if voice == OWN {
                let heard = heard.expect("the enrolled voice is typed");
                assert_eq!(heard.transcript.as_str(), "hello");
            } else {
                assert!(matches!(heard, Err(DictationError::NoSpeech)));
            }
        }
    }

    #[test]
    fn a_transcribed_recording_honors_cancellation() {
        let (_directory, capture) = capture();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("must not escape")),
            (),
        );
        let mut recording = RecordingReader::from_samples(&[0.5; 1600]);
        let cancel = CancelToken::new();
        cancel.cancel();
        assert!(matches!(
            pipeline.transcribed(&mut recording, false, &cancel),
            Err(DictationError::Cancelled)
        ));
    }

    /// Where each published segment sat in its recording.
    struct PositionSink(Arc<Mutex<Vec<u64>>>);

    impl TranscriptSink for PositionSink {
        type Error = DictationError;

        fn segment(&mut self, utterance: Utterance<'_>) -> Result<(), DictationError> {
            self.0.lock().unwrap().push(utterance.at);
            Ok(())
        }

        fn completed(&mut self, _utterance: Utterance<'_>) -> Result<(), DictationError> {
            Ok(())
        }
    }

    /// The reader is one across dictations; its place in the recording is not.
    #[test]
    fn a_new_dictation_is_heard_from_the_start_of_its_recording() {
        let (_directory, capture) = judged_capture();
        let positions = Arc::new(Mutex::new(Vec::new()));
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(Cadence::from_millis(100, 20_000), Echoing),
            (
                PositionSink(Arc::clone(&positions)),
                CallLog::default().cursor(),
            ),
        );

        for _ in 0..2 {
            pipeline
                .run(settings(DeliveryMode::Streaming, OutputMode::Insert))
                .expect("the enrolled voice is delivered");
        }
        assert_eq!(*positions.lock().unwrap(), [0, 0]);
    }

    #[test]
    fn without_the_filter_no_segment_is_named() {
        for mode in [DeliveryMode::Streaming, DeliveryMode::Complete] {
            let (_directory, capture) = judged_capture();
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                capture,
                diarizer(Voice(OWN)),
                Transcription::agreement(Cadence::from_millis(1_000, 20_000), Answering("hello")),
                (log.history(), log.cursor()),
            );
            let (events, stages) = stage_events();

            pipeline
                .run_observed(settings(mode, OutputMode::Insert), &events)
                .unwrap();

            let stages: Vec<_> = stages.try_iter().collect();
            let speakers: Vec<_> = stages
                .iter()
                .filter_map(|stage| match stage {
                    DictationStage::SegmentTranscribed { speaker, .. } => Some(speaker),
                    _ => None,
                })
                .collect();
            assert_eq!(speakers, [&None], "{mode:?}");
            assert!(
                !stages
                    .iter()
                    .any(|stage| matches!(stage, DictationStage::SpeakerChanged(_))),
                "the ring stays silent, {mode:?}"
            );
        }
    }

    /// Each press builds its own tracker, so nothing one press heard
    /// carries into the next.
    #[test]
    fn a_second_owner_only_press_hears_as_the_first_did() {
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(Voice(OWN)),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let press = || {
            let (events, stages) = stage_events();
            let settings = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));
            let text = pipeline.run_observed(settings, &events).unwrap().text;
            let ring: Vec<_> = stages
                .try_iter()
                .filter_map(|stage| match stage {
                    DictationStage::SpeakerChanged(voice) => Some(voice),
                    _ => None,
                })
                .collect();
            (text, ring)
        };

        let first = press();
        let second = press();

        assert_eq!(first.0, "hello");
        assert_eq!(second.0, first.0);
        // How many steps the ring took to name the owner depends on when
        // the walk published; where it settled does not.
        assert_eq!(second.1.last(), first.1.last());
        assert!(first.1.last().is_some(), "the ring named the owner");
    }

    #[test]
    fn whole_decoding_names_the_voice_while_capture_is_open() {
        let (capture, writer) = live_capture(OWN_SPEECH);
        let pipeline = filtered_pipeline(
            capture,
            diarizer(Voice(OWN)),
            Transcription::complete(Answering("hello")),
            CallLog::default().history(),
        );
        let (send, receive) = std::sync::mpsc::channel();
        let events = DictationEventEmitter::forwarded_by(move |event| {
            if let super::super::DictationEvent::Stage(DictationStage::SpeakerChanged(voice)) =
                event
            {
                send.send(voice).unwrap();
            }
        });
        let heard = std::thread::scope(|scope| {
            let press = scope.spawn(|| {
                pipeline.run_observed(
                    own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
                    &events,
                )
            });
            let heard = loop {
                match receive.recv_timeout(Duration::from_secs(2)) {
                    Ok(HeardSpeaker::Undecided | HeardSpeaker::Typed(None)) => continue,
                    heard => break heard,
                }
            };
            writer.lock().unwrap().take().unwrap().finish();
            press.join().unwrap().unwrap();
            heard
        });
        assert!(matches!(heard, Ok(HeardSpeaker::Typed(Some(_)))));
    }

    #[test]
    fn the_voice_models_load_only_for_the_first_owner_only_press() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let loads = Arc::new(AtomicUsize::new(0));
        let (diarizers, segmenters) = (Arc::clone(&loads), Arc::clone(&loads));
        let pipeline = lazily_filtered_pipeline(
            capture,
            move || {
                diarizers.fetch_add(1, Ordering::SeqCst);
                Some(diarizer(Voice(OWN)))
            },
            move || {
                segmenters.fetch_add(1, Ordering::SeqCst);
                Some(LevelSegmenter)
            },
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let every_voice = settings(DeliveryMode::Streaming, OutputMode::Insert);

        pipeline.run(every_voice.clone()).unwrap();
        assert_eq!(loads.load(Ordering::SeqCst), 0, "no voice is filtered");

        assert!(
            pipeline
                .run(own_voice_only(every_voice.clone()))
                .unwrap()
                .own_voice
        );
        assert!(pipeline.run(own_voice_only(every_voice)).unwrap().own_voice);
        assert_eq!(
            loads.load(Ordering::SeqCst),
            2,
            "each loaded once, then kept"
        );
    }

    #[test]
    fn preloaded_voice_models_serve_the_first_owner_only_press() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let loads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&loads);
        let pipeline = lazily_filtered_pipeline(
            capture,
            move || {
                counted.fetch_add(1, Ordering::SeqCst);
                Some(diarizer(Voice(OWN)))
            },
            || Some(LevelSegmenter),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );

        pipeline.preload_voices();
        assert_eq!(loads.load(Ordering::SeqCst), 1);

        let press = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));
        assert!(pipeline.run(press).unwrap().own_voice);
        assert_eq!(
            loads.load(Ordering::SeqCst),
            1,
            "the press found them loaded"
        );
    }

    #[test]
    fn unloading_voices_drops_lazy_models_and_reloads_them_with_enrolled_profiles() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let diarizer_loads = Arc::new(AtomicUsize::new(0));
        let segmenter_loads = Arc::new(AtomicUsize::new(0));
        let count_diarizer = Arc::clone(&diarizer_loads);
        let count_segmenter = Arc::clone(&segmenter_loads);
        let pipeline = lazily_filtered_pipeline(
            capture,
            move || {
                count_diarizer.fetch_add(1, Ordering::SeqCst);
                Some(Diarizer::new(Voice(OWN), Vec::new()))
            },
            move || {
                count_segmenter.fetch_add(1, Ordering::SeqCst);
                Some(LevelSegmenter)
            },
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let owner =
            aria_kit::speaker::enrolled_voice("alex", crate::speaker::Role::Owner, OWN.to_vec());
        let press = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));

        pipeline.preload_voices();
        assert_eq!(diarizer_loads.load(Ordering::SeqCst), 1);
        assert_eq!(segmenter_loads.load(Ordering::SeqCst), 1);

        // Refresh while already loaded so this pins retention across unload/reload.
        pipeline.refresh_enrolled(vec![owner]);
        assert!(pipeline.run(press.clone()).unwrap().own_voice);
        assert_eq!(diarizer_loads.load(Ordering::SeqCst), 1);
        assert_eq!(segmenter_loads.load(Ordering::SeqCst), 1);

        pipeline.unload_voices();

        assert!(pipeline.run(press).unwrap().own_voice);
        assert_eq!(diarizer_loads.load(Ordering::SeqCst), 2);
        assert_eq!(segmenter_loads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn unloading_voices_keeps_models_supplied_up_front() {
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(Voice(OWN)),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let press = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));

        pipeline.unload_voices();

        assert!(pipeline.run(press).unwrap().own_voice);
    }

    #[test]
    fn a_speaker_model_missing_at_the_first_owner_only_press_loads_on_a_later_one() {
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let mut installed = [false, true].into_iter();
        let pipeline = lazily_filtered_pipeline(
            capture,
            move || {
                installed
                    .next()
                    .unwrap_or(true)
                    .then(|| diarizer(Voice(OWN)))
            },
            || Some(LevelSegmenter),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let press = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));

        assert!(matches!(
            pipeline.run(press.clone()),
            Err(DictationError::Speaker(TrackingError::Unavailable))
        ));
        assert!(pipeline.run(press).unwrap().own_voice);
    }

    #[test]
    fn a_panicking_voice_load_refuses_the_press_and_is_tried_again() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let loads = Arc::new(AtomicUsize::new(0));
        let counted = Arc::clone(&loads);
        let pipeline = lazily_filtered_pipeline(
            capture,
            move || -> Option<Diarizer<Voice>> {
                counted.fetch_add(1, Ordering::SeqCst);
                panic!("the speaker model is corrupt")
            },
            || Some(LevelSegmenter),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let press = own_voice_only(settings(DeliveryMode::Streaming, OutputMode::Insert));

        for attempt in ["first", "second"] {
            assert!(
                matches!(
                    pipeline.run(press.clone()),
                    Err(DictationError::Speaker(TrackingError::Unavailable))
                ),
                "{attempt}"
            );
        }
        assert_eq!(loads.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn profiles_refreshed_before_the_first_load_reach_the_diarizer() {
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let pipeline = lazily_filtered_pipeline(
            capture,
            || Some(Diarizer::new(Voice(OWN), Vec::new())),
            || Some(LevelSegmenter),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let owner =
            aria_kit::speaker::enrolled_voice("alex", crate::speaker::Role::Owner, OWN.to_vec());

        pipeline.refresh_enrolled(vec![owner]);
        let result = pipeline.run(own_voice_only(settings(
            DeliveryMode::Streaming,
            OutputMode::Insert,
        )));

        assert!(
            result.unwrap().own_voice,
            "the owner enrolled before the load"
        );
    }

    #[test]
    fn own_voice_only_types_what_the_enrolled_voice_said() {
        let (_directory, capture) = judged_capture();
        let log = CallLog::default();
        let pipeline = filtered_pipeline(
            capture,
            diarizer(Voice(OWN)),
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.cursor()),
        );
        let result = pipeline.run(own_voice_only(settings(
            DeliveryMode::Streaming,
            OutputMode::Insert,
        )));

        let result = result.unwrap();
        assert!(result.own_voice);
        let text = result.text;
        assert_eq!(text, "hello");
        let log = log.entries();
        assert_eq!(
            *log,
            [
                "prepare:Insert",
                "segment:hello",
                "deliver:hello",
                "completed:hello"
            ]
        );
    }

    #[test]
    fn a_lockstep_press_heard_whole_for_its_owner_ends() {
        let directory = tempfile::tempdir().expect("test directory is created");
        let fixture = fixture_of(directory.path(), 64_000);
        let capture =
            WavReplayCapture::new(Duration::from_secs(10), &fixture, ReplayPace::Lockstep)
                .expect("fixture is replayable");
        let (done, finished) = std::sync::mpsc::channel();

        std::thread::spawn(move || {
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                capture,
                diarizer(Voice(OWN)),
                Transcription::complete(Echoing),
                (log.history(), log.cursor()),
            );
            let result = pipeline.run(own_voice_only(settings(
                DeliveryMode::Complete,
                OutputMode::Insert,
            )));
            let _ = done.send(result.map(|result| result.text));
        });

        let text = finished
            .recv_timeout(Duration::from_secs(30))
            .expect("a lockstep press ends");
        assert_eq!(text.expect("the owner is heard"), "hello");
    }

    #[test]
    fn own_voice_only_hands_a_whole_decode_only_the_enrolled_voice() {
        for (voice, expected) in [(OWN, Some("hello")), (OTHER, None)] {
            let (_directory, capture) = judged_capture();
            let log = CallLog::default();
            let pipeline = filtered_pipeline(
                capture,
                diarizer(Voice(voice)),
                Transcription::complete(Echoing),
                (log.history(), log.cursor()),
            );
            let (send, stages) = std::sync::mpsc::channel();
            let events = DictationEventEmitter::forwarded_by(move |event| {
                if let super::super::DictationEvent::Stage(DictationStage::SegmentTranscribed {
                    speaker,
                    ..
                }) = event
                {
                    let _ = send.send(speaker);
                }
            });
            let result = pipeline.run_observed(
                own_voice_only(settings(DeliveryMode::Complete, OutputMode::Insert)),
                &events,
            );

            match expected {
                Some(text) => {
                    assert_eq!(result.unwrap().text, text);
                    assert!(log.entries().contains(&"deliver:hello".to_owned()));
                    let alex = SpeakerName::new("alex").unwrap();
                    assert_eq!(stages.try_iter().collect::<Vec<_>>(), [Some(alex)]);
                }
                None => {
                    assert!(
                        matches!(result, Err(DictationError::NoSpeech)),
                        "{result:?}"
                    );
                    assert!(
                        !log.entries()
                            .iter()
                            .any(|entry| entry.starts_with("deliver:"))
                    );
                }
            }
        }
    }

    #[test]
    fn completed_stream_is_published_even_when_final_segment_delivery_fails() {
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            (log.history(), log.failing_cursor()),
        );
        let result = pipeline.run(settings(DeliveryMode::Streaming, OutputMode::Insert));

        assert!(matches!(result, Err(DictationError::Delivery(_))));
        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "segment:hello",
                "deliver:hello",
                "completed:hello"
            ]
        );
    }

    /// Refuses a press as it starts, or crashes: on its first words, or as
    /// it starts once the person has cancelled it.
    enum EndsEarly {
        Refusing,
        Crashing,
        CrashingAfterEscape,
    }

    impl TranscriptSink for EndsEarly {
        type Error = DictationError;

        fn dictation_started(
            &mut self,
            _settings: &DictationSettings,
            control: &Arc<ExecutionControl>,
        ) -> Result<(), DictationError> {
            match self {
                Self::Refusing => Err(DictationError::Busy),
                Self::Crashing => Ok(()),
                Self::CrashingAfterEscape => {
                    assert!(control.cancel());
                    panic!("the sink crashed")
                }
            }
        }

        fn segment(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
            panic!("the sink crashed")
        }

        fn completed(&mut self, _: Utterance<'_>) -> Result<(), DictationError> {
            panic!("the sink crashed")
        }
    }

    /// How a streaming press into `sinks` ends, and whether that came soon.
    /// Its recording is realtime and longer than the press's 5 s budget, so
    /// only a stop ends capture before the bound.
    fn early_end<S>(sinks: S) -> (Result<Executed, DictationError>, bool)
    where
        S: TranscriptSink,
        S::Error: Into<DictationError>,
    {
        let directory = tempfile::tempdir().expect("test directory is created");
        let capture = WavReplayCapture::new(
            Duration::from_secs(20),
            &fixture_of(directory.path(), 160_000),
            ReplayPace::Realtime,
        )
        .expect("fixture is replayable");
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::agreement(Cadence::from_millis(100, 20_000), Answering("hello")),
            sinks,
        );
        let control = ExecutionControl::for_test();
        let started = std::time::Instant::now();

        let ended = pipeline.execute(
            settings(DeliveryMode::Streaming, OutputMode::Insert),
            PressAudio::Captured,
            &control,
            &DictationEventEmitter::unsubscribed(),
            &mut FixedNames(Arc::default()),
        );

        (ended, started.elapsed() < Duration::from_secs(2))
    }

    #[test]
    fn every_early_end_stops_the_recording() {
        let (refused, soon) = early_end(EndsEarly::Refusing);
        assert!(matches!(refused, Err(DictationError::Busy)));
        assert!(soon, "a refused start");

        let (failed, soon) = early_end(CallLog::default().failing_cursor());
        assert!(matches!(failed, Err(DictationError::Delivery(_))));
        assert!(soon, "a failed delivery");

        let (crashed, soon) = early_end(EndsEarly::Crashing);
        assert!(matches!(crashed, Err(DictationError::Crashed)));
        assert!(soon, "a crash");

        let (cancelled, soon) = early_end(EndsEarly::CrashingAfterEscape);
        assert!(matches!(cancelled, Err(DictationError::Cancelled)));
        assert!(soon, "a crash after Escape");
    }

    #[test]
    fn a_crash_ends_like_any_failed_press() {
        let (_directory, capture) = capture();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("hello")),
            EndsEarly::Crashing,
        );
        let heard = Arc::new(Mutex::new(Vec::new()));
        let events = DictationEventEmitter::forwarded_by({
            let heard = Arc::clone(&heard);
            move |event| match event {
                super::super::DictationEvent::Stage(stage) => {
                    heard.lock().unwrap().push(stage.label());
                }
                super::super::DictationEvent::Caption(caption) if caption.ended => {
                    heard.lock().unwrap().push("captions ended");
                }
                _ => {}
            }
        });

        let result = pipeline.run_observed(
            settings(DeliveryMode::Complete, OutputMode::Insert),
            &events,
        );

        assert!(matches!(result, Err(DictationError::Crashed)));
        assert!(
            heard
                .lock()
                .unwrap()
                .ends_with(&["captions ended", "failed"])
        );
    }

    #[test]
    fn complete_transcript_is_published_before_delivery_can_fail() {
        let (_directory, capture) = capture();
        let log = CallLog::default();
        let pipeline = DictationPipeline::new(
            capture,
            Transcription::complete(Answering("hello")),
            (log.history(), log.failing_cursor()),
        );
        let result = pipeline.run(settings(DeliveryMode::Complete, OutputMode::Insert));

        assert!(matches!(result, Err(DictationError::Delivery(_))));
        assert_eq!(
            log.entries(),
            [
                "prepare:Insert",
                "segment:hello",
                "completed:hello",
                "deliver:hello"
            ]
        );
    }

    #[test]
    fn delegated_completion_never_replays_audio_for_silence_or_a_dispute() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        for dispute in [false, true] {
            let opens = Arc::new(AtomicUsize::new(0));
            let model = Operations({
                let opens = Arc::clone(&opens);
                move |_: &CancelToken| {
                    opens.fetch_add(1, Ordering::SeqCst);
                    aria_kit::transcription::OperationSource::new("remote", move |_, _| {
                        Err(if dispute {
                            TranscriptionError::incomplete(None)
                        } else {
                            TranscriptionError::NoSpeech
                        })
                    })
                }
            });
            let (result, log) = press(
                Finished(whispered_audio()),
                Transcription::<_, aria_kit::transcription::Streaming>::delegated(model),
                (!dispute).then_some(SilentVad),
                DeliveryMode::Complete,
            );
            if dispute {
                assert!(matches!(
                    result,
                    Err(DictationError::TranscriptionIncomplete(_))
                ));
            } else {
                assert!(matches!(result, Err(DictationError::NoSpeech)));
            }
            assert_eq!(opens.load(Ordering::SeqCst), 1);
            assert_eq!(delivered(&log), "");
        }
    }
}
