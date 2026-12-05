use std::io;

use aria_kit::cancel::{CancelToken, Deadline};

use super::Discovery;
use aria_settings::Directory;

pub trait Collector: Send + 'static {
    type Error: std::error::Error + Send + Sync + 'static;

    // A scan cut short by a limit or by `deadline` returns `Ok` with a
    // partial `coverage.completeness`.
    fn collect(
        &mut self,
        selected: &Directory,
        deadline: Deadline,
        cancel: &CancelToken,
    ) -> Result<Discovery, Error<Self::Error>>;
}

#[derive(Debug, thiserror::Error)]
pub enum Error<E> {
    #[error("vocabulary discovery requires an absolute directory")]
    InvalidDirectory,
    #[error("vocabulary discovery was cancelled")]
    Cancelled,
    #[error("the selected folder was replaced during vocabulary discovery")]
    Unstable,
    #[error("vocabulary discovery never reads the home folder or a volume root")]
    Forbidden,
    #[error("vocabulary discovery never reads a network volume")]
    Network,
    #[error(transparent)]
    MountTable(#[from] aria_platform::volume::LoadError),
    #[error("vocabulary extractor returned invalid output")]
    InvalidOutput,
    #[error("vocabulary extraction failed")]
    Extractor(#[source] E),
    #[error("vocabulary filesystem operation failed")]
    Io(#[from] io::Error),
}
