use std::fs;
use std::os::unix::fs::DirBuilderExt;
use std::path::Path;

use aria_kit::primitives::private_fs::{self, PrivateDirectoryError};

pub mod cache;
pub mod compare;
pub mod corpus;
pub mod driver;
pub mod matrix;
pub mod model;
pub mod results;
pub mod run;
pub(crate) mod score;
pub mod trace;

pub(crate) fn create_run_directory(path: &Path) -> Result<(), PrivateDirectoryError> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).map_err(PrivateDirectoryError::Create)?;
    }
    fs::DirBuilder::new()
        .mode(0o700)
        .create(path)
        .map_err(PrivateDirectoryError::Create)?;
    private_fs::prepare_directory(path)
}

fn valid_label(value: &str) -> bool {
    !value.is_empty()
        && value
            .bytes()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'.' | b'_' | b'-'))
}
