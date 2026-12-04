//! Dictation replayed offline: a WAV pressed through the production
//! streaming dictation pipeline, with the speech detector and Parakeet, and
//! what it typed timed from the start of capture.

use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aria_kit::audio::{
    AudioCapture, CaptureError, Inputs, RecordingMode, RecordingReader, ReplayPace,
    SilenceDuration, Source, StopSignal, WavReplayCapture, canonical_duration,
};
use aria_kit::cancel::CancelToken;
use aria_kit::transcription::{
    ChunkStream, Hypothesis, OperationSource, Recognizer, StreamingEngine as _, TranscriptionError,
};
use aria_kit::voice_activity::SileroVad;
use aria_platform::delivery::{
    Application, DeliveryError, DeliveryOutcome, Finished, OutputMode, TargetPolicy, TextDelivery,
};
use aria_settings::DeliveryMode;
use aria_stt::parakeet::Parakeet;
use aria_voice::dictation::{
    Cleanup, Cursor, DictationError, DictationEventEmitter, DictationPipeline, DictationPolicy,
    DictationSettings, ExecutionControl, PressAudio, StopMode, TranscriptRoute,
};
use aria_voice::history::HistorySource;
use aria_voice::stt::{Language, Transcription};

const LONGEST: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq, clap::ValueEnum)]
pub enum Pace {
    /// In lockstep with the pipeline's readers: the same decodes on any
    /// machine.
    Lockstep,
    /// As it was spoken: typing times as a person sees them.
    Realtime,
}

impl From<Pace> for ReplayPace {
    fn from(pace: Pace) -> Self {
        match pace {
            Pace::Lockstep => Self::Lockstep,
            Pace::Realtime => Self::Realtime,
        }
    }
}

/// What one press typed: each text, timed from the start of capture.
pub type Typed = Vec<(Duration, String)>;

pub struct Pressed {
    pub typed: Typed,
    pub decodes: DecodeTally,
}

/// A stream decoded by agreement waits a stride for each decode that names
/// no word.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DecodeTally {
    pub count: u64,
    /// How many named no word.
    pub empty: u64,
    /// The audio every decode was handed, added up.
    pub audio: Duration,
}

pub fn press(wav: &Path, model: &Arc<Parakeet>, pace: Pace) -> Result<Pressed, DictateError> {
    let started = Arc::new(OnceLock::new());
    let typed = Arc::new(Mutex::new(Typed::new()));
    let cursor = Cursor::new(TimedDelivery {
        started: Arc::clone(&started),
        typed: Arc::clone(&typed),
    });
    let capture = Timed {
        replay: WavReplayCapture::new(LONGEST, wav, pace.into())?,
        started,
    };
    let counted = Arc::new(Counted::new(Arc::clone(model)));
    let transcription = Transcription::stream(Parakeet::STREAM, Arc::clone(&counted));
    let pipeline = DictationPipeline::new(capture, transcription, cursor).hearing_speech(Some(
        SileroVad::load().map_err(DictateError::SpeechDetector)?,
    ));
    let policy =
        DictationPolicy::new(LONGEST * 2).expect("twice the longest replay is a valid limit");
    let control = ExecutionControl::unattended(StopMode::Manual, policy);
    heard(pipeline.execute(
        settings(),
        PressAudio::Captured,
        &control,
        &DictationEventEmitter::forwarded_by(|_| {}),
        None,
    ))?;
    let typed = std::mem::take(
        &mut *typed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()),
    );
    Ok(Pressed {
        typed,
        decodes: counted.decodes(),
    })
}

/// Counts the decodes a recognizer is asked for. It keeps no decoded text.
struct Counted<T> {
    recognizer: T,
    count: AtomicU64,
    empty: AtomicU64,
    samples: AtomicU64,
}

impl<T> Counted<T> {
    fn new(recognizer: T) -> Self {
        Self {
            recognizer,
            count: AtomicU64::new(0),
            empty: AtomicU64::new(0),
            samples: AtomicU64::new(0),
        }
    }

    fn decodes(&self) -> DecodeTally {
        DecodeTally {
            count: self.count.load(Ordering::Relaxed),
            empty: self.empty.load(Ordering::Relaxed),
            audio: canonical_duration(self.samples.load(Ordering::Relaxed)),
        }
    }
}

impl<T: Recognizer> Recognizer for Counted<T> {
    fn validate_language(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<(), TranscriptionError> {
        self.recognizer.validate_language(language, cancel)
    }

    fn recognize_with(
        &self,
        samples: &[f32],
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Hypothesis, TranscriptionError> {
        let hypothesis = self.recognizer.recognize_with(samples, language, cancel)?;
        self.count.fetch_add(1, Ordering::Relaxed);
        self.samples
            .fetch_add(samples.len() as u64, Ordering::Relaxed);
        if hypothesis.as_str().trim().is_empty() {
            self.empty.fetch_add(1, Ordering::Relaxed);
        }
        Ok(hypothesis)
    }

    fn open_stream(
        &self,
        language: &Language,
        cancel: &CancelToken,
    ) -> Result<Option<Box<dyn ChunkStream>>, TranscriptionError> {
        self.recognizer.open_stream(language, cancel)
    }

    fn open_operation(
        &self,
        language: &Language,
        incremental: bool,
        cancel: &CancelToken,
    ) -> Result<Option<OperationSource>, TranscriptionError> {
        self.recognizer
            .open_operation(language, incremental, cancel)
    }
}

/// Whether a press ran to its end. Hearing no speech is one end: its
/// reference scores as deletions, as the STT bench scores it, rather than
/// ending the run.
fn heard<T>(executed: Result<T, DictationError>) -> Result<(), DictateError> {
    match executed {
        Ok(_) | Err(DictationError::NoSpeech) => Ok(()),
        Err(error) => Err(error.into()),
    }
}

/// What a press measures: Parakeet's streamed text, typed as it was heard,
/// with no cleanup and no project's names to correct it.
fn settings() -> DictationSettings {
    DictationSettings {
        history_enabled: false,
        history_keep_audio: false,
        mute_sound: false,
        return_sends: false,
        stt_language: Language::Automatic,
        output_mode: OutputMode::Insert,
        delivery_mode: DeliveryMode::Streaming,
        stop_mode: StopMode::Manual,
        inputs: Inputs::Any,
        silence_duration: SilenceDuration::default(),
        auto_stop: None,
        own_voice_only: false,
        cleanup: Cleanup::default(),
        route: TranscriptRoute::Deliver,
        project: None,
        application: None,
        target: TargetPolicy::default(),
        source: HistorySource::Local,
    }
}

struct Timed {
    replay: WavReplayCapture,
    started: Arc<OnceLock<Instant>>,
}

impl AudioCapture for Timed {
    fn start(
        &self,
        mode: RecordingMode,
        source: Source,
        stop: StopSignal,
    ) -> Result<RecordingReader, CaptureError> {
        let _ = self.started.set(Instant::now());
        self.replay.start(mode, source, stop)
    }
}

/// Types into nothing and keeps each text with when it was typed.
struct TimedDelivery {
    started: Arc<OnceLock<Instant>>,
    typed: Arc<Mutex<Typed>>,
}

impl TextDelivery for TimedDelivery {
    type Prepared = ();
    const DEFAULT_MODE: OutputMode = OutputMode::Insert;
    const OUTLIVES_PROCESS: bool = true;

    fn frontmost(&self) -> Option<Application> {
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
    ) -> Result<Finished, DeliveryError> {
        Ok(Finished::Typed)
    }

    fn press_return(
        &self,
        _prepared: &(),
        _should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        Err(DeliveryError::TargetUnavailable)
    }

    fn deliver_closing_space(
        &self,
        prepared: &(),
        space: &str,
        should_cancel: impl Fn() -> bool,
    ) -> Result<(), DeliveryError> {
        self.deliver(prepared, space, should_cancel).map(drop)
    }

    fn deliver(
        &self,
        _prepared: &(),
        text: &str,
        _should_cancel: impl Fn() -> bool,
    ) -> Result<DeliveryOutcome, DeliveryError> {
        let at = self.started.get().map_or(Duration::ZERO, Instant::elapsed);
        self.typed
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push((at, text.to_owned()));
        Ok(DeliveryOutcome::Inserted)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum DictateError {
    #[error("the speech detector did not load")]
    SpeechDetector(#[source] aria_kit::voice_activity::VoiceActivityError),
    #[error(transparent)]
    Replay(#[from] CaptureError),
    #[error(transparent)]
    Dictation(#[from] DictationError),
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Names one word in a window that holds any sound.
    struct Loud;

    impl Recognizer for Loud {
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
            let loud = samples.iter().any(|&sample| sample != 0.0);
            Ok(Hypothesis::new(if loud { "word" } else { "" }))
        }
    }

    #[test]
    fn a_decode_that_names_no_word_counts_as_empty() {
        let counted = Counted::new(Loud);
        let cancel = CancelToken::never();

        for window in [vec![0.5; 16_000], vec![0.0; 8_000], vec![0.0; 8_000]] {
            counted
                .recognize_with(&window, &Language::Automatic, &cancel)
                .unwrap();
        }

        assert_eq!(
            counted.decodes(),
            DecodeTally {
                count: 3,
                empty: 2,
                audio: Duration::from_secs(2),
            }
        );
    }

    #[test]
    fn a_press_that_heard_no_speech_ran_to_its_end() {
        assert!(heard::<()>(Err(DictationError::NoSpeech)).is_ok());
        assert!(heard::<()>(Err(DictationError::Cancelled)).is_err());
    }
}
