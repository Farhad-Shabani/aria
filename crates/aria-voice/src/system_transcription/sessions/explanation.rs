//! Whether the person has seen what recording means, before any audio is
//! kept.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use aria_settings::rpc::RpcErrorCode;

use super::DIRECTORY;

/// Raise it when the explanation says something new, so it shows again.
const VERSION: u32 = 2;
const FILE: &str = "explained";

/// Kept beside the recordings, in plain text, because it must be readable
/// while the storage key is locked.
pub struct Explanation {
    home: PathBuf,
}

#[derive(Debug, thiserror::Error)]
pub enum ExplanationError {
    #[error("this version of the recording explanation isn't one Aria knows")]
    UnknownVersion,
    #[error("Aria couldn't save that you saw the recording explanation")]
    Io(#[source] io::Error),
}

impl From<&ExplanationError> for RpcErrorCode {
    fn from(error: &ExplanationError) -> Self {
        match error {
            ExplanationError::UnknownVersion => Self::InvalidRequest,
            ExplanationError::Io(_) => Self::Internal,
        }
    }
}

impl Explanation {
    pub fn at(home: &Path) -> Self {
        Self {
            home: home.to_path_buf(),
        }
    }

    /// The version to show, or `None` once the person saw it.
    pub fn needed(&self) -> Option<u32> {
        let seen = fs::read_to_string(self.home.join(DIRECTORY).join(FILE))
            .is_ok_and(|seen| seen.trim().parse() == Ok(VERSION));
        (!seen).then_some(VERSION)
    }

    pub fn acknowledge(&self, version: u32) -> Result<(), ExplanationError> {
        if version != VERSION {
            return Err(ExplanationError::UnknownVersion);
        }
        if self.needed().is_none() {
            return Ok(());
        }
        let folder = super::prepare(&self.home).map_err(ExplanationError::Io)?;
        crate::transcript_file::replace(&folder.join(FILE), format!("{VERSION}\n").as_bytes())
            .map_err(ExplanationError::Io)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_explanation_is_needed_until_its_own_version_was_shown() {
        let home = tempfile::tempdir().unwrap();
        let explanation = Explanation::at(home.path());

        assert_eq!(explanation.needed(), Some(VERSION));
        assert!(matches!(
            explanation.acknowledge(VERSION + 1),
            Err(ExplanationError::UnknownVersion)
        ));
        assert_eq!(explanation.needed(), Some(VERSION));

        explanation.acknowledge(VERSION).unwrap();
        assert_eq!(Explanation::at(home.path()).needed(), None);
    }
}
