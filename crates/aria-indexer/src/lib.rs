mod status;
pub use status::{Activity, Failure, List, Parts, Status};
pub(crate) mod branches;
pub mod catalog;
pub mod collection;
pub(crate) mod content;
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

pub use finder::{LookupOutcome, LookupSummary};
pub use press::{PressVocabulary, Readiness};
pub use project::MAX_PARTS;
pub use registry::{Error, PersonalSources, Runtime, Worker, WorkerThread};
pub use scan::{
    Candidate, Completeness, Coverage, Discovery, MAX_FOUND, MAX_LISTED, Source, SourceKind,
};
