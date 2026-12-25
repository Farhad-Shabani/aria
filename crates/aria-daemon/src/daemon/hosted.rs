#[cfg(feature = "latency-bench")]
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aria_kit::audio::{CaptureError, RecordingMode, RecordingReader, Source, StopSignal};
#[cfg(feature = "latency-bench")]
use aria_kit::audio::{MicrophoneError, PushedCapture, PushedFeed};
#[cfg(feature = "latency-bench")]
use aria_kit::voice_activity::{LeveledVad, SileroVad};
use aria_platform::delivery::TextDelivery;
#[cfg(feature = "latency-bench")]
use aria_settings::config::ConfigError;
use aria_voice::dictation::Cursor;
#[cfg(feature = "latency-bench")]
use aria_voice::dictation::DeliveryWatch;

use super::DictationInitializationError;
use crate::daemon::config::WakeConfig;

#[derive(Clone, Default)]
pub(in crate::daemon) struct Hosting {
    #[cfg(feature = "latency-bench")]
    pub(in crate::daemon) capture: Option<HostedCapture>,
    #[cfg(feature = "latency-bench")]
    pub(in crate::daemon) watch: Option<Arc<dyn DeliveryWatch>>,
}

impl Hosting {
    #[cfg(feature = "latency-bench")]
    pub(in crate::daemon) fn capturing(mut self, capture: HostedCapture) -> Self {
        self.capture = Some(capture);
        self
    }

    #[cfg(feature = "latency-bench")]
    pub(in crate::daemon) fn watching(mut self, watch: Arc<dyn DeliveryWatch>) -> Self {
        self.watch = Some(watch);
        self
    }

    pub(in crate::daemon) fn is_hosted(&self) -> bool {
        #[cfg(feature = "latency-bench")]
        {
            self.lends_capture() || self.watch.is_some()
        }
        #[cfg(not(feature = "latency-bench"))]
        {
            false
        }
    }

    pub(in crate::daemon) fn lends_capture(&self) -> bool {
        #[cfg(feature = "latency-bench")]
        {
            self.capture.is_some()
        }
        #[cfg(not(feature = "latency-bench"))]
        {
            false
        }
    }

    pub(in crate::daemon) fn watched<D: TextDelivery>(&self, cursor: Cursor<D>) -> Cursor<D> {
        #[cfg(feature = "latency-bench")]
        if let Some(watch) = &self.watch {
            return cursor.with_watch(Arc::clone(watch));
        }
        cursor
    }
}

#[cfg(feature = "latency-bench")]
pub(in crate::daemon) struct Hosted {
    capture: PushedCapture<LeveledVad<SileroVad>>,
    presses: HostedCapture,
}

#[cfg(not(feature = "latency-bench"))]
pub(in crate::daemon) struct Hosted(Never);

#[cfg(not(feature = "latency-bench"))]
enum Never {}

impl Hosted {
    #[cfg(feature = "latency-bench")]
    pub(in crate::daemon) fn load(
        hosting: &Hosting,
        wake: &WakeConfig,
        recording_timeout: Duration,
    ) -> Result<Option<Self>, DictationInitializationError> {
        let Some(presses) = hosting.capture.clone() else {
            return Ok(None);
        };
        if matches!(wake, WakeConfig::Enabled { .. }) {
            return Err(DictationInitializationError::Config(
                ConfigError::WakeRequiresMicrophone,
            ));
        }
        let vad = SileroVad::load().map_err(|error| {
            DictationInitializationError::Capture(MicrophoneError::VoiceActivity(error).into())
        })?;
        Ok(Some(Self {
            capture: PushedCapture::new(recording_timeout, LeveledVad::new(vad)),
            presses,
        }))
    }

    #[cfg(not(feature = "latency-bench"))]
    #[inline]
    pub(in crate::daemon) fn load(
        _: &Hosting,
        _: &WakeConfig,
        _: Duration,
    ) -> Result<Option<Self>, DictationInitializationError> {
        Ok(None)
    }

    #[cfg(feature = "latency-bench")]
    pub(in crate::daemon) fn start(
        &self,
        mode: RecordingMode,
        source: Source,
        stop: StopSignal,
    ) -> Result<RecordingReader, CaptureError> {
        match source {
            Source::Microphone(_) => self.presses.start(&self.capture, mode, stop),
            Source::Pushed(_) => Err(CaptureError::PushedUnsupported),
        }
    }

    #[cfg(not(feature = "latency-bench"))]
    pub(in crate::daemon) fn start(
        &self,
        _: RecordingMode,
        _: Source,
        _: StopSignal,
    ) -> Result<RecordingReader, CaptureError> {
        match self.0 {}
    }
}

/// Clones share one pending press. Without a pending press, Start fails instead
/// of recording the microphone.
#[cfg(feature = "latency-bench")]
#[derive(Clone, Default)]
pub struct HostedCapture {
    waiting: Arc<Mutex<Option<HostedPress>>>,
}

#[cfg(feature = "latency-bench")]
impl HostedCapture {
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the new press if another is already waiting.
    pub fn push(&self, press: HostedPress) -> Result<(), HostedPress> {
        let mut waiting = self.waiting();
        if waiting.is_some() {
            return Err(press);
        }
        *waiting = Some(press);
        Ok(())
    }

    /// Withdraw a pending press if Start fails before capture. The readiness
    /// callback will not run.
    pub fn withdraw(&self) -> Option<HostedPress> {
        self.waiting().take()
    }

    fn waiting(&self) -> MutexGuard<'_, Option<HostedPress>> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn start(
        &self,
        capture: &PushedCapture<LeveledVad<SileroVad>>,
        mode: RecordingMode,
        stop: StopSignal,
    ) -> Result<RecordingReader, CaptureError> {
        let HostedPress { feed, ready } = self.withdraw().ok_or(MicrophoneError::NoInputDevice)?;
        let recording = capture.start(mode, feed, stop)?;
        ready();
        Ok(recording)
    }
}

#[cfg(feature = "latency-bench")]
pub struct HostedPress {
    feed: PushedFeed,
    ready: Box<dyn FnOnce() + Send>,
}

#[cfg(feature = "latency-bench")]
impl HostedPress {
    pub fn new(feed: PushedFeed, ready: impl FnOnce() + Send + 'static) -> Self {
        Self {
            feed,
            ready: Box::new(ready),
        }
    }
}

#[cfg(all(test, feature = "latency-bench"))]
mod tests {
    use super::*;

    #[test]
    fn a_press_no_start_took_is_withdrawn_without_its_ready_signal() {
        let capture = HostedCapture::new();
        let readied = Arc::new(Mutex::new(false));
        let press = || {
            let (_, rest) = std::sync::mpsc::channel();
            let readied = Arc::clone(&readied);
            HostedPress::new(
                PushedFeed::new(Vec::new(), rest, Duration::from_secs(1), |_end| {}),
                move || *readied.lock().unwrap() = true,
            )
        };
        assert!(capture.push(press()).is_ok());

        let withdrawn = capture.withdraw();

        assert!(withdrawn.is_some());
        assert!(capture.withdraw().is_none());
        assert!(capture.push(press()).is_ok(), "the slot is free again");
        drop(withdrawn);
        assert!(!*readied.lock().unwrap());
    }
}
