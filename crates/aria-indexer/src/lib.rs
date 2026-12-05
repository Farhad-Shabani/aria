mod status;
pub use status::{Activity, Failure, List, Parts, Status};
pub(crate) mod branches;
pub mod catalog;
pub mod collection;
pub mod dictionary;
pub mod discover;
#[cfg(test)]
mod evaluation;
pub mod extract;
mod finder;
mod names;
mod press;
pub mod project;
mod registry;
mod scan;
pub(crate) mod select;

pub use aria_kit::transcription::layer::vocabulary::{
    MatchError, PersonalRules, Term, VocabularyMatcher,
};
pub use finder::{FinderThread, LOOKUP_BUDGET};
pub use press::PressVocabulary;
pub use project::MAX_PARTS;
pub use registry::{Error, PersonalSources, Runtime, Worker, WorkerThread};
pub use scan::{Candidate, Completeness, Coverage, Discovery, MAX_FOUND, Source, SourceKind};
