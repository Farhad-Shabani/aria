use std::path::PathBuf;
use std::sync::Arc;

use aria_kit::transcription::layer::vocabulary::VocabularyMatcher;
use aria_platform::delivery::Destination;

/// One press's names, which corrections read as the press goes. Nothing
/// here blocks: a press never waits for its project.
pub trait PressNames {
    /// Starts finding the press's project, once delivery knows where the
    /// text goes. `destination` is `None` when the text goes nowhere a folder
    /// can be read from.
    fn find(&mut self, destination: Option<Destination>);

    /// The press's personal words, which it corrects with until its
    /// project's names are ready.
    fn personal(&self) -> Arc<VocabularyMatcher>;

    /// The project's names ready now. `None` while the press has no
    /// project or its names aren't ready. Each read records the project's
    /// use and may queue its scan. It gives the same matcher until the
    /// names change, since the pipeline tells a change by pointer.
    fn names(&mut self) -> Option<Arc<VocabularyMatcher>>;

    /// The press's project root, once known.
    fn project(&self) -> Option<PathBuf>;
}

/// Names known before the press starts, with no project.
pub struct FixedNames(pub Arc<VocabularyMatcher>);

impl PressNames for FixedNames {
    fn find(&mut self, _destination: Option<Destination>) {}

    fn personal(&self) -> Arc<VocabularyMatcher> {
        Arc::clone(&self.0)
    }

    fn names(&mut self) -> Option<Arc<VocabularyMatcher>> {
        None
    }

    fn project(&self) -> Option<PathBuf> {
        None
    }
}
