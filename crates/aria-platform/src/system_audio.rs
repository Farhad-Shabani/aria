#[cfg(any(test, feature = "test-util"))]
use std::collections::VecDeque;
use std::time::Duration;

use aria_primitives::Cause;

#[cfg(target_os = "macos")]
mod macos;
#[cfg(not(target_os = "macos"))]
mod unsupported;

#[cfg(target_os = "macos")]
use macos as platform;
#[cfg(target_os = "macos")]
pub(crate) use macos::{OwnPids, native_error};
#[cfg(target_os = "macos")]
pub use macos::{Process, TapReader};
#[cfg(not(target_os = "macos"))]
use unsupported as platform;

#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("system audio needs macOS 14.2 or newer")]
    UnsupportedOs,
    #[error("recording system audio is not permitted")]
    PermissionDenied,
    /// This tap is over. A new one can work, as after a device change.
    #[error("system audio failed: {operation}")]
    Failed {
        operation: &'static str,
        #[source]
        source: Option<Cause>,
    },
}

/// Samples heard without a break.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Heard {
    /// When the first was heard, on the host clock. The clock has no known
    /// start and stands still while the machine sleeps.
    pub at: Duration,
    pub samples: usize,
}

/// A running tap on what this machine plays, without Aria's own sounds.
pub struct SystemAudio {
    source: Source,
}

enum Source {
    Tap(Box<platform::Tap>),
    #[cfg(any(test, feature = "test-util"))]
    Script(VecDeque<Result<(Duration, Vec<f32>), Error>>),
}

impl SystemAudio {
    pub fn open(should_stop: impl Fn() -> bool) -> Result<Option<Self>, Error> {
        Ok(platform::Tap::open(should_stop)?.map(Self::from_tap))
    }

    /// Hears only the app with this [`App::id`](crate::app_audio::App::id),
    /// its helper processes included as they come and go. While none runs, it
    /// is silent.
    pub fn open_app(app: &str, should_stop: impl Fn() -> bool) -> Result<Option<Self>, Error> {
        Ok(platform::Tap::open_app(app, should_stop)?.map(Self::from_tap))
    }

    fn from_tap(tap: platform::Tap) -> Self {
        Self {
            source: Source::Tap(Box::new(tap)),
        }
    }

    /// Hears `steps` in order at 16 kHz, then nothing. A step longer than the
    /// caller's buffer panics.
    #[cfg(any(test, feature = "test-util"))]
    pub fn scripted(steps: impl IntoIterator<Item = Result<(Duration, Vec<f32>), Error>>) -> Self {
        Self {
            source: Source::Script(steps.into_iter().collect()),
        }
    }

    pub fn sample_rate(&self) -> u32 {
        match &self.source {
            Source::Tap(tap) => tap.sample_rate(),
            #[cfg(any(test, feature = "test-util"))]
            Source::Script(_) => 16_000,
        }
    }

    /// Fills the start of `into` with the next samples. `None` when none
    /// wait. An error ends this tap.
    pub fn read(&mut self, into: &mut [f32]) -> Result<Option<Heard>, Error> {
        match &mut self.source {
            Source::Tap(tap) => tap.read(into),
            #[cfg(any(test, feature = "test-util"))]
            Source::Script(steps) => {
                let Some((at, samples)) = steps.pop_front().transpose()? else {
                    return Ok(None);
                };
                into[..samples.len()].copy_from_slice(&samples);
                Ok(Some(Heard {
                    at,
                    samples: samples.len(),
                }))
            }
        }
    }

    /// Stops listening. What was heard before still waits to be read.
    pub fn stop(&mut self) -> Result<(), Error> {
        match &mut self.source {
            Source::Tap(tap) => tap.stop(),
            #[cfg(any(test, feature = "test-util"))]
            Source::Script(_) => Ok(()),
        }
    }
}
