//! The bench and driver must agree on the job and readout schemas.

mod entry;
mod job;
mod model;
pub mod progress;
mod readout;
pub mod stepped;

pub use entry::{LONGEST_ENTRY, check_entry};
pub use job::{
    Delivery, Depth, DepthKind, Device, Engine, Job, JobError, VocabularyFiles, entry_id, read_job,
    write_job,
};
pub use model::{ModelFile, ModelIdentity, fingerprint_files};
pub use readout::{
    Build, Outcome, Partial, Readout, ReadoutError, ReadoutFile, ReadoutHeader, ReadoutLine,
    ReadoutWriter, Writing, part_path, read_partial, read_readout_for,
};

/// Bump this when a field changes meaning. Drivers can reject unknown fields without a
/// schema change.
pub const JOB_SCHEMA: u32 = 1;

/// Bump this whenever the readout format changes.
pub const READOUT_SCHEMA: u32 = 2;

#[derive(serde::Deserialize)]
pub(crate) struct Schema {
    pub(crate) schema: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DriverExit {
    Complete,
    Failed,
    Usage,
    Unsupported,
}

impl From<DriverExit> for u8 {
    fn from(exit: DriverExit) -> Self {
        match exit {
            DriverExit::Complete => 0,
            DriverExit::Failed => 1,
            DriverExit::Usage => 2,
            DriverExit::Unsupported => 3,
        }
    }
}

impl From<DriverExit> for i32 {
    fn from(exit: DriverExit) -> Self {
        Self::from(u8::from(exit))
    }
}

impl From<DriverExit> for std::process::ExitCode {
    fn from(exit: DriverExit) -> Self {
        Self::from(u8::from(exit))
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("exit code {0} is no driver exit")]
pub struct UnknownExit(pub i32);

impl TryFrom<i32> for DriverExit {
    type Error = UnknownExit;

    fn try_from(code: i32) -> Result<Self, UnknownExit> {
        [Self::Complete, Self::Failed, Self::Usage, Self::Unsupported]
            .into_iter()
            .find(|exit| i32::from(*exit) == code)
            .ok_or(UnknownExit(code))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_exit_reads_back_from_its_code() {
        for (exit, code) in [
            (DriverExit::Complete, 0),
            (DriverExit::Failed, 1),
            (DriverExit::Usage, 2),
            (DriverExit::Unsupported, 3),
        ] {
            assert_eq!(i32::from(exit), code);
            assert_eq!(DriverExit::try_from(code), Ok(exit));
        }
        assert_eq!(DriverExit::try_from(101), Err(UnknownExit(101)));
    }
}
