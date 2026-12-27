use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use aria_kit::transcription::FavoredWords;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_platform::delivery::Destination;

use super::event::VocabularyReadiness;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocabularyLookup {
    Off,
    Preset,
    NotStarted,
    Pending,
    Found(Duration),
    Fallback(Duration),
    NoProject(Duration),
    TimedOut(Duration),
    Cancelled(Duration),
    Superseded,
    Failed(Duration),
}

impl VocabularyLookup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Preset => "preset",
            Self::NotStarted => "not_started",
            Self::Pending => "pending",
            Self::Found(_) => "found",
            Self::Fallback(_) => "fallback",
            Self::NoProject(_) => "none",
            Self::TimedOut(_) => "timeout",
            Self::Cancelled(_) => "cancelled",
            Self::Superseded => "superseded",
            Self::Failed(_) => "failed",
        }
    }

    pub fn elapsed(self) -> Option<Duration> {
        match self {
            Self::Found(elapsed)
            | Self::Fallback(elapsed)
            | Self::NoProject(elapsed)
            | Self::TimedOut(elapsed)
            | Self::Cancelled(elapsed)
            | Self::Failed(elapsed) => Some(elapsed),
            Self::Off | Self::Preset | Self::NotStarted | Self::Pending | Self::Superseded => None,
        }
    }
}

/// Settled vocabulary state at the end of a press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VocabularyOutcome {
    pub project: Option<PathBuf>,
    pub lookup: VocabularyLookup,
    pub readiness: Option<VocabularyReadiness>,
}

/// One press's names, which corrections read as the press goes. Nothing
/// here blocks: a press never waits for its project.
pub trait PressNames {
    /// Starts finding the press's project, once delivery knows where the
    /// text goes. `destination` is `None` when the text goes nowhere a folder
    /// can be read from.
    fn find(&mut self, destination: Option<Destination>);

    /// The best names ready now: the project's newest, else personal
    /// words. Each read records the project's use and may queue its scan.
    /// It gives the same matcher until the names change, since the pipeline
    /// tells a change by pointer.
    fn names(&mut self) -> Arc<VocabularyMatcher>;

    fn favored(&self) -> FavoredWords {
        FavoredWords::default()
    }

    /// Where the project's names stand, once the project is known. Unlike
    /// `names`, a read queues no scan.
    fn readiness(&self) -> Option<VocabularyReadiness>;

    /// Settles lookup for this press and returns its project, lookup outcome,
    /// and final readiness atomically without queueing a scan.
    fn finish(&mut self) -> VocabularyOutcome;
}

/// Names known before the press starts, with no project.
pub struct FixedNames(pub Arc<VocabularyMatcher>);

impl PressNames for FixedNames {
    fn find(&mut self, _destination: Option<Destination>) {}

    fn names(&mut self) -> Arc<VocabularyMatcher> {
        Arc::clone(&self.0)
    }

    fn favored(&self) -> FavoredWords {
        self.0.favored()
    }

    fn readiness(&self) -> Option<VocabularyReadiness> {
        None
    }

    fn finish(&mut self) -> VocabularyOutcome {
        VocabularyOutcome {
            project: None,
            lookup: if self.0.term_count() > 0 {
                VocabularyLookup::Preset
            } else {
                VocabularyLookup::Off
            },
            readiness: None,
        }
    }
}
