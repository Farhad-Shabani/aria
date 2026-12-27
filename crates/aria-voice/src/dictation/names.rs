use std::path::PathBuf;
use std::sync::Arc;

use aria_kit::transcription::FavoredWords;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_platform::delivery::Destination;

use super::event::VocabularyReadiness;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum VocabularyLookup {
    Off,
    Preset,
    Pending,
    Found,
    Fallback,
    None,
    Timeout,
    Cancelled,
}

impl VocabularyLookup {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::Preset => "preset",
            Self::Pending => "pending",
            Self::Found => "found",
            Self::Fallback => "fallback",
            Self::None => "none",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct VocabularyLookupSummary {
    pub outcome: VocabularyLookup,
    pub elapsed_ms: Option<u64>,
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

    /// The press's project root, once known.
    fn project(&self) -> Option<PathBuf>;

    /// Where the project's names stand, once the project is known. Unlike
    /// `names`, a read queues no scan.
    fn readiness(&self) -> Option<VocabularyReadiness>;

    /// How the press's project lookup ended, without queueing a scan.
    fn lookup(&self) -> VocabularyLookupSummary;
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

    fn project(&self) -> Option<PathBuf> {
        None
    }

    fn readiness(&self) -> Option<VocabularyReadiness> {
        None
    }

    fn lookup(&self) -> VocabularyLookupSummary {
        VocabularyLookupSummary {
            outcome: if self.0.term_count() > 0 {
                VocabularyLookup::Preset
            } else {
                VocabularyLookup::Off
            },
            elapsed_ms: None,
        }
    }
}
