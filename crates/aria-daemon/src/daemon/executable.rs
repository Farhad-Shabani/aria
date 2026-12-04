//! Whether the file this daemon started from still holds the program it runs.

use std::fs::{self, Metadata};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::path::PathBuf;

use aria_primitives::error_chain;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExecutableState {
    Current,
    /// Replaced or removed since the daemon started, so only a restart runs
    /// what is there now.
    Replaced,
}

/// The running program's file, as it stood at startup.
#[derive(Debug, Clone)]
pub(super) struct Executable {
    path: PathBuf,
    identity: Identity,
}

/// A build, copy, or package update writes a new file or rewrites this one,
/// and either changes one of these.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Identity {
    device: u64,
    inode: u64,
    bytes: u64,
    modified: (i64, i64),
}

impl Identity {
    fn of(metadata: &Metadata) -> Self {
        Self {
            device: metadata.dev(),
            inode: metadata.ino(),
            bytes: metadata.len(),
            modified: (metadata.mtime(), metadata.mtime_nsec()),
        }
    }
}

impl Executable {
    /// `None` when the file can't be read, which leaves the state unknown.
    pub(super) fn detect() -> Option<Self> {
        let detected = std::env::current_exe()
            .and_then(|path| path.canonicalize())
            .and_then(Self::at);
        detected
            .inspect_err(|error| {
                tracing::warn!(error = %error_chain(error), "the daemon's executable is unreadable");
            })
            .ok()
    }

    fn at(path: PathBuf) -> io::Result<Self> {
        let identity = Identity::of(&fs::metadata(&path)?);
        Ok(Self { path, identity })
    }

    /// `None` when the file can't be read for a reason other than its absence.
    pub(super) fn state(&self) -> Option<ExecutableState> {
        match fs::metadata(&self.path) {
            Ok(metadata) if Identity::of(&metadata) == self.identity => {
                Some(ExecutableState::Current)
            }
            Ok(_) => Some(ExecutableState::Replaced),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                Some(ExecutableState::Replaced)
            }
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "the daemon's executable is unreadable");
                None
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn started_from(contents: &str) -> (tempfile::TempDir, PathBuf, Executable) {
        let directory = tempfile::tempdir().expect("a temporary directory");
        let path = directory.path().join("aria");
        fs::write(&path, contents).expect("the program is written");
        let executable = Executable::at(path.clone()).expect("the program is read");
        (directory, path, executable)
    }

    #[test]
    fn an_untouched_executable_is_current() {
        let (_directory, _path, executable) = started_from("old build");

        assert_eq!(executable.state(), Some(ExecutableState::Current));
    }

    #[test]
    fn an_executable_renamed_over_is_replaced() {
        let (directory, path, executable) = started_from("old build");
        let build = directory.path().join("aria.new");
        fs::write(&build, "new build").expect("the build is written");

        fs::rename(&build, &path).expect("the build replaces the program");

        assert_eq!(executable.state(), Some(ExecutableState::Replaced));
    }

    #[test]
    fn an_executable_rewritten_in_place_is_replaced() {
        let (_directory, path, executable) = started_from("old build");

        fs::write(&path, "newer build").expect("the program is rewritten");

        assert_eq!(executable.state(), Some(ExecutableState::Replaced));
    }

    #[test]
    fn a_removed_executable_is_replaced() {
        let (_directory, path, executable) = started_from("old build");

        fs::remove_file(&path).expect("the program is removed");

        assert_eq!(executable.state(), Some(ExecutableState::Replaced));
    }
}
