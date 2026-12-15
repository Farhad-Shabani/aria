use std::path::PathBuf;
use std::sync::Arc;

use aria_kit::transcription::FavoredWords;
use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_platform::delivery::Destination;

use super::event::VocabularyReadiness;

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
}
