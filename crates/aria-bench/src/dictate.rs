//! Dictation replayed offline: a WAV pressed through the production
//! streaming dictation pipeline, with the speech detector and Parakeet, and
//! what it typed timed from the start of capture.

use std::path::Path;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use aria_kit::audio::{
    AudioCapture, CaptureError, Inputs, RecordingMode, RecordingReader, ReplayPace,
    SilenceDuration, Source, StopSignal, WavReplayCapture,
};
use aria_kit::transcription::StreamingEngine as _;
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

pub fn press(wav: &Path, model: &Arc<Parakeet>, pace: Pace) -> Result<Typed, DictateError> {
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
    let transcription = Transcription::stream(Parakeet::STREAM, Arc::clone(model));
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
    Ok(typed)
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

    #[test]
    fn a_press_that_heard_no_speech_ran_to_its_end() {
        assert!(heard::<()>(Err(DictationError::NoSpeech)).is_ok());
        assert!(heard::<()>(Err(DictationError::Cancelled)).is_err());
    }
}
