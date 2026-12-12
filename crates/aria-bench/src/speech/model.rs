use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use aria_kit::backend::download::{self, DownloadError};
use aria_kit::backend::{ModelDownload, Unpack};
use aria_kit::primitives::cancel::CancelToken;

pub fn fetch(
    files: &[ModelDownload],
    folder: &Path,
    cancel: &CancelToken,
) -> Result<(), ModelError> {
    fs::create_dir_all(folder).map_err(|source| ModelError::Io {
        path: folder.to_owned(),
        source,
    })?;
    for file in files {
        if file.unpack != Unpack::Plain {
            return Err(ModelError::Archive {
                file: file.file_name,
            });
        }
        let path = folder.join(file.file_name);
        download::fetch_pinned(file, &path, cancel).map_err(|source| match source {
            DownloadError::Interrupted { .. } if cancel.is_cancelled() => ModelError::Cancelled,
            source => ModelError::Download {
                file: file.file_name,
                source,
            },
        })?;
    }
    Ok(())
}

#[derive(Debug, thiserror::Error)]
pub enum ModelError {
    #[error("failed to use {}", path.display())]
    Io {
        path: PathBuf,
        #[source]
        source: io::Error,
    },
    #[error("{file} comes in an archive, which this fetch doesn't unpack")]
    Archive { file: &'static str },
    #[error("failed to download {file}")]
    Download {
        file: &'static str,
        #[source]
        source: DownloadError,
    },
    #[error("cancelled")]
    Cancelled,
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    fn weights(url: &'static str) -> ModelDownload {
        ModelDownload {
            file_name: "weights.bin",
            url,
            bytes: 7,
            sha256: "9a129038d9a00aed0cf6a7ea059ca50a813449061ab87848cf1a13eafdf33b2c",
            unpack: Unpack::Plain,
        }
    }

    #[test]
    fn a_pinned_file_stays_and_any_other_is_downloaded_again() {
        let folder = tempfile::tempdir().unwrap();
        let path = folder.path().join("weights.bin");
        let unreachable = weights("https://127.0.0.1:1/weights.bin");
        fs::write(&path, "weights").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();

        fetch(&[unreachable], folder.path(), &CancelToken::never()).unwrap();
        fs::write(&path, "updated").unwrap();
        fs::set_permissions(&path, fs::Permissions::from_mode(0o644)).unwrap();
        let refetched = fetch(&[unreachable], folder.path(), &CancelToken::never());

        assert!(
            matches!(refetched, Err(ModelError::Download { .. })),
            "{refetched:?}"
        );
        assert_eq!(fs::read(&path).unwrap(), b"updated");
    }
}
