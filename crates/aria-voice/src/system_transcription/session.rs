//! The system transcription: a thread carrying system audio through streaming
//! transcription into the transcript file. Hearing decodes it and judges its
//! speech and voices; the voice track settles who spoke afterwards.

use std::sync::Arc;
use std::thread;
use std::time::Duration;

use aria_kit::audio::canonical_duration;
use aria_kit::cancel::CancelToken;
use aria_kit::speaker::{Admission, Released, TurnFeed};
use aria_kit::voice_activity::{SpeechDetector, VoiceActivityDetector};
use aria_stt::EngineConfig;

use crate::config::{SpeakerConfig, SystemTranscriptionConfig, SystemTranscriptionEngine};
use crate::hearing::{Board, Decoding, Event, Hearing, HearingError, LeadingSilence};
use crate::stt::{Language, Recognizer, Stream, Streaming, Transcription, TranscriptionError};
use aria_kit::audio::RecordingReader;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;

use super::event::{
    SpeakerModel, StopReason, SystemAudioLevel, SystemTranscriptionEventEmitter,
    SystemTranscriptionStage,
};
use super::{SystemAudioCapture, SystemTranscriptionError, TranscriptFile};
use crate::level::{Meter, Scale};

use crate::dictation::Utterance;
use crate::speaker::{self, Diarizer, VoiceTrack, VoiceprintTracker};
use aria_speaker::wespeaker::WeSpeaker;

use super::live::{Live, Naming};
use super::track::{Answer, VoiceThread, Walk};
use super::transcript::Revised;

/// How long a session may hear no speech before it ends itself. Silence
/// before the first word counts. The session measures it on the speech map
/// hearing already keeps, so unlike dictation's auto-stop, capture runs no
/// detector of its own.
pub const AUTO_STOP: Duration = Duration::from_secs(15 * 60);

/// Loads the engine and transcribes until capture ends, then returns how the session ended. The
/// transcript file is final by then. The caller announces the end with `Stopped` or `Failed`.
/// `vocabulary` corrects each segment before it is written. `speaker_model` is
/// what Start reported, and speakers are labeled only when it is `Installed`.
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
    sink: TranscriptFile,
    cancel: &CancelToken,
) -> Result<StopReason, SystemTranscriptionError> {
    events.emit(SystemTranscriptionStage::Started {
        transcript: Arc::from(sink.path()),
        speaker_model,
    });
    let session = Session {
        vocabulary,
        events,
        speaker_model,
    };
    session.run(
        &config.engine,
        cancel,
        speaker_config,
        capture,
        recording,
        sink,
    )
}

struct Session<'a> {
    vocabulary: &'a VocabularyMatcher,
    events: &'a SystemTranscriptionEventEmitter,
    speaker_model: SpeakerModel,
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
    cancel: &CancelToken,
) -> Result<(Stream, Box<dyn Recognizer>), TranscriptionError> {
    let engine = EngineConfig::try_from(transcription.config().clone())?;
    let stream = engine.stream().ok_or(TranscriptionError::NoNativeStream)?;
    Ok((stream, engine.load(cancel)?))
}

impl Session<'_> {
    fn run(
        &self,
        transcription: &SystemTranscriptionEngine,
        cancel: &CancelToken,
        speaker: &SpeakerConfig,
        capture: SystemAudioCapture,
        recording: RecordingReader,
        mut sink: TranscriptFile,
    ) -> Result<StopReason, SystemTranscriptionError> {
        // Forked before the model loads, because loading is seconds of audio the
        // track would otherwise never hear.
        let track_audio = recording.fork();
        let meter = self.meter(&recording, cancel);
        let result = match load(transcription, cancel) {
            Ok((stream, engine)) => self.transcribe_all(
                recording,
                &Transcription::stream(stream, engine),
                Listening::load(speaker, self.speaker_model),
                track_audio,
                &mut sink,
                || capture.stopper().stop(),
            ),
            Err(TranscriptionError::Cancelled) if cancel.is_cancelled() => Ok(StopReason::Asked),
            Err(error) => Err(SystemTranscriptionError::Transcription(error)),
        };
        capture.stopper().stop();
        let finished = capture.finish();
        // After capture ends, which is what ends the meter's wait.
        drop(meter);
        result.and_then(|reason| finished.map(|()| reason))
    }

    /// Levels for the palette from a fork of their own, so they flow while the
    /// model loads and never wait on transcription.
    fn meter(&self, recording: &RecordingReader, cancel: &CancelToken) -> Meter {
        let cancel = cancel.clone();
        let events = self.events.clone();
        Meter::watching(
            recording,
            Scale::SystemAudio,
            "aria-system-audio-level",
            move || cancel.is_cancelled(),
            move |reading| {
                events.emit(SystemAudioLevel {
                    level: reading.level,
                });
            },
        )
    }

    fn transcribe_all<T, V>(
        &self,
        mut recording: RecordingReader,
        transcription: &Transcription<T, Streaming>,
        mut listening: Listening<V>,
        track_audio: RecordingReader,
        sink: &mut TranscriptFile,
        // Ends capture, and returns whether this call ended it. Hearing's
        // threads end only with capture, so a session that stops itself must
        // end it before joining them.
        end_capture: impl Fn() -> bool,
    ) -> Result<StopReason, SystemTranscriptionError>
    where
        T: Recognizer,
        V: VoiceActivityDetector + Send,
    {
        // A stop cancels the session before it ends capture, and the decoder
        // still owes the words it holds. So hearing ends with capture, and
        // stops early only when abandoned.
        let board = Board::new();
        let cancel = board.token(|| false);
        let mut operation = match transcription.start_with(&Language::Automatic, &cancel) {
            Ok(operation) => operation,
            Err(error) => {
                end_capture();
                return Err(SystemTranscriptionError::Transcription(error));
            }
        };
        operation.continue_after_conflicts();
        let from = recording.held_from();
        let speech = listening
            .vad
            .as_mut()
            .map(|vad| SpeechDetector::new(vad, from));
        let tracker = listening
            .diarizer
            .as_mut()
            .map(|diarizer| VoiceprintTracker::numbering(diarizer, from));
        let feed = speech.map(|speech| TurnFeed::start(&mut recording, speech, tracker));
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
            let decoding = Decoding {
                operation,
                recording: &mut recording,
                previews: false,
                leading: LeadingSilence::Skip,
            };
            let hearing = Hearing::start(scope, decoding, feed, Admission::Spoken, &board, &cancel);
            let heard_all = match hearing {
                Ok(hearing) => self.hear(hearing, &mut live, track.as_mut(), &end_capture),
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
            let filed = live.finish().map(|(revised, lines)| {
                self.emit_revised(revised);
                lines
            });
            (heard_all, named.and(filed), track.is_some())
        });
        // Without the voice track, the live labels were given in the order
        // voices spoke. Grouping the whole session at once mends them.
        let settled = settled.and_then(|lines| match &listening.diarizer {
            Some(diarizer) if !tracked => {
                sink.relabel(&lines, |embeddings| diarizer.relabel(embeddings))
            }
            _ => Ok(()),
        });
        let reason = heard_all?;
        settled
            .map(|()| reason)
            .map_err(SystemTranscriptionError::Transcript)
    }

    /// Writes what `hearing` releases until it ends. Capture ends on any
    /// failure, before the hearing drops: dropping it joins threads that
    /// wait on capture.
    fn hear(
        &self,
        mut hearing: Hearing<'_>,
        live: &mut Live<'_>,
        mut track: Option<&mut VoiceThread<'_>>,
        end_capture: &impl Fn() -> bool,
    ) -> Result<StopReason, SystemTranscriptionError> {
        let mut heard = self.follow(&mut hearing, live, track.as_deref_mut(), end_capture);
        if let Ok(reason) = heard {
            heard = match hearing.finish() {
                Ok(ended) => ended
                    .events
                    .into_iter()
                    .try_for_each(|event| match event {
                        Event::Released(released) => self.write(released, live, track.as_deref()),
                        Event::Timeline(_) | Event::Preview(_) | Event::Idle => Ok(()),
                    })
                    .and_then(|()| {
                        ended
                            .transcript
                            .map(|_| reason)
                            .map_err(SystemTranscriptionError::Transcription)
                    }),
                Err(error) => system_transcription_ended(error).map(|()| reason),
            };
        }
        if heard.is_err() {
            end_capture();
        }
        heard
    }

    /// Writes what the hearing releases until the decoder is done. Ends
    /// capture once the session has heard no speech for [`AUTO_STOP`].
    fn follow(
        &self,
        hearing: &mut Hearing<'_>,
        live: &mut Live<'_>,
        mut track: Option<&mut VoiceThread<'_>>,
        end_capture: &impl Fn() -> bool,
    ) -> Result<StopReason, SystemTranscriptionError> {
        let mut ended_itself = None;
        loop {
            match hearing.next() {
                Ok(Some(Event::Released(released))) => {
                    self.write(released, live, track.as_deref())?;
                }
                Ok(Some(Event::Timeline(_) | Event::Preview(_) | Event::Idle)) => {}
                Ok(None) => return Ok(ended_itself.unwrap_or(StopReason::Asked)),
                Err(error) => return Err(system_transcription_error(error)),
            }
            // Silence scored after a stop ended capture can pass `AUTO_STOP`.
            // `end_capture` then returns false, so that stop keeps its reason.
            if ended_itself.is_none()
                && hearing
                    .longest_quiet()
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
        }
    }

    /// Corrects a released segment and shows it to followers.
    fn write(
        &self,
        released: Released,
        live: &mut Live<'_>,
        track: Option<&VoiceThread<'_>>,
    ) -> Result<(), SystemTranscriptionError> {
        let heard = released.heard;
        let decoded = heard.segment.as_str();
        let (correction, closing) = self.vocabulary.correct_segment(decoded);
        let text = correction.as_deref().unwrap_or(decoded);
        if let Some(track) = track {
            track.push_span(heard.span.clone());
        }
        let shown = live
            .push(
                Utterance::new(
                    text,
                    released.speaker.as_ref(),
                    heard.window.start,
                    heard.span,
                ),
                heard.segment.sentence_ended_before(),
                closing,
                released.embedding.as_deref(),
            )
            .map_err(SystemTranscriptionError::Transcript)?;
        self.events
            .emit(SystemTranscriptionStage::SegmentTranscribed {
                text: Arc::from(text),
                speaker: shown.speaker,
                at_seconds: canonical_duration(heard.window.start).as_secs(),
                paragraph_join: Some(shown.join),
                line: Some(shown.line),
            });
        Ok(())
    }

    fn take_answers(
        &self,
        live: &mut Live<'_>,
        answers: impl IntoIterator<Item = Answer>,
    ) -> std::io::Result<()> {
        for answer in answers {
            let revised = live.name(answer, |merged| emit_merge(self.events, merged))?;
            self.emit_revised(revised);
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

struct EndsCapture<F: Fn() -> bool>(F);

impl<F: Fn() -> bool> Drop for EndsCapture<F> {
    fn drop(&mut self) {
        (self.0)();
    }
}

/// A capture error is the recording ending abnormally; capture's result in
/// `finish()` names the real cause. A session nobody spoke in is an empty
/// transcript, not a failure.
fn system_transcription_ended(error: HearingError) -> Result<(), SystemTranscriptionError> {
    match error {
        HearingError::Transcription(
            TranscriptionError::Capture(_) | TranscriptionError::NoSpeech,
        ) => Ok(()),
        error => Err(system_transcription_error(error)),
    }
}

fn system_transcription_error(error: HearingError) -> SystemTranscriptionError {
    match error {
        HearingError::Transcription(error) => SystemTranscriptionError::Transcription(error),
        HearingError::Tracking(error) => {
            SystemTranscriptionError::Transcription(TranscriptionError::Inference {
                backend: "voice tracking",
                source: aria_kit::backend::BackendError::engine(error),
            })
        }
    }
}

/// Tells whoever is watching which voices turned out to be one.
fn emit_merge(events: &SystemTranscriptionEventEmitter, merged: crate::speaker::Merged) {
    events.emit(SystemTranscriptionStage::SpeakerMerged {
        from: Arc::from(merged.from.to_string()),
        into: Arc::from(merged.into.to_string()),
    });
}

#[cfg(test)]
mod tests {
    use crate::config::{SttConfig, SttDevice};
    use crate::dictation::testing::{Hypotheses, Loud, timed};
    use crate::stt::{Cadence, Hypothesis};
    use crate::system_transcription::{CatchUp, SystemTranscriptionEvent};
    use aria_kit::audio::{RecordingWriter, canonical_samples};
    use aria_kit::transcription::layer::vocabulary::{PersonalRules, Term};
    use aria_kit::transcription::{Heard, HeardBoundary, TranscriptSegment};

    use super::*;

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
        };
        let parakeet = SystemTranscriptionEngine::new(SttConfig::Parakeet {
            model_directory: directory.path().to_path_buf(),
            device: SttDevice::Cpu,
        })
        .unwrap();

        let result = session.run(&parakeet, &cancel, &speaker, capture, recording, sink);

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
    fn a_stop_during_model_loading_ends_cleanly() {
        let (result, stopped) = run_while_loading(true, Ok(()));

        assert!(stopped);
        assert!(result.is_ok(), "stop returned {result:?}");
    }

    #[test]
    fn a_stop_during_model_loading_keeps_the_captures_failure() {
        let (result, stopped) =
            run_while_loading(true, Err(SystemTranscriptionError::PermissionDenied));

        assert!(stopped);
        assert!(matches!(
            result,
            Err(SystemTranscriptionError::PermissionDenied)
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
        let directory = tempfile::tempdir().expect("test directory is created");
        let (mut sink, path) =
            TranscriptFile::create(directory.path()).expect("the transcript file is created");
        let recording = RecordingReader::from_samples(audio);
        let track_audio = recording.fork();
        let transcription = Transcription::agreement(
            Cadence::from_millis(100, 20_000),
            Hypotheses(move |_| Ok(Hypothesis::new(text))),
        );
        let session = Session {
            vocabulary,
            events: &SystemTranscriptionEventEmitter::unsubscribed(),
            speaker_model: SpeakerModel::Missing,
        };
        let listening = Listening {
            vad,
            diarizer: None,
            track: None,
        };

        session
            .transcribe_all(
                recording,
                &transcription,
                listening,
                track_audio,
                &mut sink,
                || true,
            )
            .expect("the session should complete");
        drop(sink);
        std::fs::read_to_string(path).expect("the transcript file is readable")
    }

    /// An `Open` recording ends only when the session ends capture.
    fn ending(audio: Vec<f32>, recording_end: RecordingEnd) -> StopReason {
        let (sent, received) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let directory = tempfile::tempdir().expect("test directory is created");
            let (mut sink, _) =
                TranscriptFile::create(directory.path()).expect("the transcript file is created");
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
            };
            let listening = Listening {
                vad: Some(Loud),
                diarizer: None,
                track: None,
            };
            let ended = session.transcribe_all(
                recording,
                &transcription,
                listening,
                track_audio,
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
            let _ = sent.send(ended.expect("the session should complete"));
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
    fn a_dispute_before_a_long_gap_keeps_later_speech_and_reports_the_gap_at_stop() {
        let directory = tempfile::tempdir().unwrap();
        let (mut sink, path) = TranscriptFile::create(directory.path()).unwrap();
        let (recording, mut push) = aria_kit::audio::Recording::open();
        let track_audio = recording.fork();
        push.push(&[0.5; 8_000]);
        let writer = std::sync::Mutex::new(Some(push));
        let transcription = Transcription::agreement(
            Cadence::from_millis(500, 20_000),
            Hypotheses(move |audio| {
                if audio.contains(&0.25) {
                    return Ok(Hypothesis::new("later speech"));
                }
                let mut next = writer.lock().unwrap();
                if audio.len() < 32_000 {
                    next.as_mut().unwrap().push(&[0.5; 8_000]);
                } else if let Some(mut push) = next.take() {
                    push.push(&vec![0.0; 64_000]);
                    push.push(&[0.25; 16_000]);
                    push.finish();
                }
                Ok(match audio.len() {
                    8_000 | 16_000 => timed("code four", &[(0., 0.2), (0.2, 0.4)]),
                    24_000 => timed("code four five", &[(0., 0.2), (0.2, 0.4), (0.4, 1.2)]),
                    _ => timed("code 49%", &[(0., 0.2), (0.2, 1.6)]),
                })
            }),
        );
        let session = Session {
            vocabulary: &VocabularyMatcher::default(),
            events: &SystemTranscriptionEventEmitter::unsubscribed(),
            speaker_model: SpeakerModel::Missing,
        };
        let result = session.transcribe_all(
            recording,
            &transcription,
            Listening {
                vad: Some(Loud),
                diarizer: None,
                track: None,
            },
            track_audio,
            &mut sink,
            || false,
        );
        drop(sink);
        let written = std::fs::read_to_string(path).unwrap();
        assert!(written.contains("code four"));
        assert!(written.contains("later speech"));
        assert!(!written.contains("49%"));
        assert!(matches!(
            result,
            Err(SystemTranscriptionError::Transcription(error)) if error.unresolved().is_some()
        ));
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
        };
        let directory = tempfile::tempdir().unwrap();
        let (mut sink, path) = TranscriptFile::create(directory.path()).unwrap();
        let mut live = Live::new(&mut sink, Naming::ByTrack);
        let mut catch_up = CatchUp::default();
        let mut at = 0;
        for (text, boundary) in [
            ("Use endpoint", HeardBoundary::Unknown),
            ("or endpoint.", HeardBoundary::GoesOn),
            ("or endpoint?", HeardBoundary::GoesOn),
            ("or address.", HeardBoundary::GoesOn),
            ("and open filename.", HeardBoundary::GoesOn),
            ("and keep a.c.", HeardBoundary::GoesOn),
            ("and main.c.", HeardBoundary::GoesOn),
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
            session.write(released, &mut live, None).unwrap();
            let SystemTranscriptionEvent::Stage(stage) = events.try_recv().unwrap() else {
                panic!("expected a segment");
            };
            catch_up.apply(&stage);
        }
        let Some(SystemTranscriptionStage::LinesRevised { lines, .. }) = catch_up.revision() else {
            panic!("expected a catch-up revision");
        };
        let expected = "Use example.org. or example.org. or example.org. or example.org. and open main.rs and keep a.c. and main.c. as written at example.org.";
        assert_eq!(lines[0].text.as_ref(), expected);
        assert_eq!(lines[1].text.as_ref(), "Next sentence.");
        live.finish().unwrap();
        assert_eq!(
            std::fs::read_to_string(path).unwrap(),
            format!("[00:00:00] {expected}\n\n[00:00:01] Next sentence.\n")
        );
    }
}
