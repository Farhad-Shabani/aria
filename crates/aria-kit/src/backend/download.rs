use std::fs::{self, File, OpenOptions};
use std::io;
use std::ops::ControlFlow;
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};

use aria_primitives::cancel::CancelToken;
use aria_primitives::process::{ChildProcess, ChildProcessError, WaitOutcome};
use sha2::{Digest, Sha256};

use super::{ModelDownload, ModelError, validate_model_file};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(4 * 60 * 60);
const PART_SUFFIX: &str = ".part";
const PROGRESS_EVERY: Duration = Duration::from_millis(250);
/// Another writer could change the file after verification.
const PART_MODE: u32 = 0o600;
const MODEL_FILE_MODE: u32 = 0o644;
const ARCHIVE_SUFFIX: &str = ".tar.bz2";

pub trait Stop {
    /// Dropping the check disarms cancellation for this child.
    fn arm(&self) -> io::Result<impl Fn() -> bool + '_>;
}

impl Stop for CancelToken {
    fn arm(&self) -> io::Result<impl Fn() -> bool + '_> {
        Ok(|| self.is_cancelled())
    }
}

/// Existing files undergo a trust check only. Returning Break from the progress
/// callback stops the download.
pub fn fetch(
    file: &ModelDownload,
    dest: &Path,
    meter: bool,
    received: &mut dyn FnMut(u64) -> ControlFlow<()>,
    stop: &impl Stop,
) -> Result<(), DownloadError> {
    if dest.exists() {
        return trusted(dest);
    }
    transfer(file, dest, meter, received, stop)
}

pub fn fetch_pinned(
    file: &ModelDownload,
    dest: &Path,
    stop: &impl Stop,
) -> Result<(), DownloadError> {
    fetch_pinned_with(file, dest, false, &mut |_| ControlFlow::Continue(()), stop)
}

fn fetch_pinned_with(
    file: &ModelDownload,
    dest: &Path,
    meter: bool,
    received: &mut dyn FnMut(u64) -> ControlFlow<()>,
    stop: &impl Stop,
) -> Result<(), DownloadError> {
    if dest.exists() && matches_file(dest, file.bytes, file.sha256)? {
        return Ok(());
    }
    transfer(file, dest, meter, received, stop)
}

pub fn matches_file(path: &Path, bytes: u64, digest: &str) -> Result<bool, DownloadError> {
    trusted(path)?;
    let metadata = fs::metadata(path).map_err(|source| DownloadError::Io {
        action: "inspect",
        path: path.to_owned(),
        source,
    })?;
    Ok(metadata.len() == bytes && sha256(path)? == digest)
}

fn transfer(
    file: &ModelDownload,
    dest: &Path,
    meter: bool,
    received: &mut dyn FnMut(u64) -> ControlFlow<()>,
    stop: &impl Stop,
) -> Result<(), DownloadError> {
    let part = partial(dest);
    discard_untrusted_part(&part)?;
    OpenOptions::new()
        .create(true)
        .append(true)
        .mode(PART_MODE)
        .open(&part)
        .map_err(|source| DownloadError::Io {
            action: "create",
            path: part.clone(),
            source,
        })?;
    complete(curl(file.url, &part, meter), &part, received, stop)?;
    finish(&part, file, dest)
}

fn curl(url: &str, part: &Path, meter: bool) -> Command {
    let mut command = Command::new("curl");
    command
        .args([
            "--fail",
            "--location",
            "--proto",
            "=https",
            "--proto-redir",
            "=https",
            "--retry",
            "3",
        ])
        .arg(if meter { "--progress-bar" } else { "--silent" })
        .args(["--show-error", "--continue-at", "-"])
        .arg("--output")
        .arg(part)
        .arg(url)
        .stdin(Stdio::null());
    command
}

pub fn fetch_member(
    file: &ModelDownload,
    member: &str,
    dest: &Path,
    meter: bool,
    received: &mut dyn FnMut(u64) -> ControlFlow<()>,
    stop: &impl Stop,
) -> Result<(), DownloadError> {
    if dest.exists() {
        return trusted(dest);
    }
    let archive = with_suffix(dest, ARCHIVE_SUFFIX);
    let extracted = extract(file, member, dest, &archive, meter, received, stop);
    // Keeping the archive would make curl resume a completed download.
    if let Err(source) = fs::remove_file(&archive)
        && source.kind() != io::ErrorKind::NotFound
    {
        return Err(DownloadError::Io {
            action: "remove",
            path: archive,
            source,
        });
    }
    extracted
}

fn extract(
    file: &ModelDownload,
    member: &str,
    dest: &Path,
    archive: &Path,
    meter: bool,
    received: &mut dyn FnMut(u64) -> ControlFlow<()>,
    stop: &impl Stop,
) -> Result<(), DownloadError> {
    fetch_pinned_with(file, archive, meter, received, stop)?;
    let part = partial(dest);
    discard_untrusted_part(&part)?;
    let output = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .mode(PART_MODE)
        .open(&part)
        .map_err(|source| DownloadError::Io {
            action: "create",
            path: part.clone(),
            source,
        })?;
    let mut command = Command::new("tar");
    command
        .arg("-xjf")
        .arg(archive)
        .args(["-O", member])
        .stdin(Stdio::null())
        .stdout(output);
    complete(command, &part, &mut |_| ControlFlow::Continue(()), stop)?;
    promote(&part, dest)
}

fn complete(
    mut command: Command,
    part: &Path,
    received: &mut dyn FnMut(u64) -> ControlFlow<()>,
    stop: &impl Stop,
) -> Result<(), DownloadError> {
    let name = command.get_program().to_string_lossy().into_owned();
    let stopped_by = stop.arm().map_err(DownloadError::Stop)?;
    if stopped_by() {
        return Err(DownloadError::Interrupted {
            part: part.to_path_buf(),
        });
    }
    let mut process = ChildProcess::spawn(&mut command).map_err(|source| DownloadError::Spawn {
        command: name.clone(),
        source,
    })?;
    let mut reported = Instant::now();
    let outcome = process
        .wait_until(Instant::now() + DOWNLOAD_TIMEOUT, || {
            if reported.elapsed() >= PROGRESS_EVERY {
                reported = Instant::now();
                if let Ok(file) = fs::metadata(part)
                    && received(file.len()).is_break()
                {
                    return true;
                }
            }
            stopped_by()
        })
        .map_err(|source| DownloadError::Wait {
            command: name.clone(),
            source,
        })?;
    match outcome {
        WaitOutcome::Exited(status) if status.success() => Ok(()),
        WaitOutcome::Exited(status) => Err(DownloadError::Command {
            command: name,
            status,
        }),
        WaitOutcome::Cancelled | WaitOutcome::TimedOut => Err(DownloadError::Interrupted {
            part: part.to_path_buf(),
        }),
    }
}

fn promote(part: &Path, dest: &Path) -> Result<(), DownloadError> {
    fs::set_permissions(part, fs::Permissions::from_mode(MODEL_FILE_MODE)).map_err(|source| {
        DownloadError::Io {
            action: "set the mode of",
            path: part.to_path_buf(),
            source,
        }
    })?;
    if let Err(error) = trusted(part) {
        let _ = fs::remove_file(part);
        return Err(error);
    }
    fs::rename(part, dest).map_err(|source| DownloadError::Io {
        action: "rename",
        path: part.to_path_buf(),
        source,
    })
}

/// Resuming a file with the wrong hash cannot repair it.
fn finish(part: &Path, file: &ModelDownload, dest: &Path) -> Result<(), DownloadError> {
    let actual = sha256(part)?;
    if actual != file.sha256 {
        let _ = fs::remove_file(part);
        return Err(DownloadError::WrongHash {
            url: file.url,
            expected: file.sha256,
            actual,
        });
    }
    promote(part, dest)
}

fn sha256(path: &Path) -> Result<String, DownloadError> {
    let read_error = |source| DownloadError::Io {
        action: "read",
        path: path.to_path_buf(),
        source,
    };
    let mut hasher = Sha256Writer(Sha256::new());
    io::copy(&mut File::open(path).map_err(read_error)?, &mut hasher).map_err(read_error)?;
    Ok(hasher
        .0
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

struct Sha256Writer(Sha256);

impl io::Write for Sha256Writer {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        self.0.update(bytes);
        Ok(bytes.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

/// A resumed download inherits every byte already on disk.
fn discard_untrusted_part(part: &Path) -> Result<(), DownloadError> {
    match fs::symlink_metadata(part) {
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(()),
        Err(source) => {
            return Err(DownloadError::Io {
                action: "inspect",
                path: part.to_owned(),
                source,
            });
        }
        Ok(info) if info.is_file() && trusted(part).is_ok() => return Ok(()),
        Ok(_) => {}
    }
    fs::remove_file(part).map_err(|source| DownloadError::Io {
        action: "remove",
        path: part.to_path_buf(),
        source,
    })
}

fn trusted(path: &Path) -> Result<(), DownloadError> {
    validate_model_file(path.to_path_buf())
        .map(drop)
        .map_err(|source| DownloadError::Untrusted {
            path: path.to_path_buf(),
            source,
        })
}

pub fn partial(dest: &Path) -> PathBuf {
    with_suffix(dest, PART_SUFFIX)
}

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_owned();
    name.push(suffix);
    PathBuf::from(name)
}

#[derive(Debug, thiserror::Error)]
pub enum DownloadError {
    #[error("failed to {action} {}", path.display())]
    Io {
        action: &'static str,
        path: PathBuf,
        #[source]
        source: io::Error,
    },

    #[error("failed to run {command}; is it installed?")]
    Spawn {
        command: String,
        #[source]
        source: io::Error,
    },

    #[error("failed to arm the stop")]
    Stop(#[source] io::Error),

    #[error("failed to wait for {command}")]
    Wait {
        command: String,
        #[source]
        source: ChildProcessError,
    },

    #[error("{command} exited with {status}")]
    Command { command: String, status: ExitStatus },

    #[error("stopped before {} was complete", part.display())]
    Interrupted { part: PathBuf },

    #[error("the download from {url} has SHA-256 {actual}, not {expected}")]
    WrongHash {
        url: &'static str,
        expected: &'static str,
        actual: String,
    },

    #[error("downloaded {} failed the model trust check", path.display())]
    Untrusted {
        path: PathBuf,
        #[source]
        source: ModelError,
    },
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const WEIGHTS: ModelDownload = ModelDownload {
        file_name: "model.onnx",
        url: "https://example.invalid/model.onnx",
        bytes: 7,
        sha256: "9a129038d9a00aed0cf6a7ea059ca50a813449061ab87848cf1a13eafdf33b2c",
        unpack: super::super::Unpack::Plain,
    };

    fn part_holding(bytes: &[u8]) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("model.onnx");
        let part = partial(&dest);
        fs::write(&part, bytes).unwrap();
        (dir, dest, part)
    }

    #[test]
    fn curl_retries_a_transient_failure() {
        let command = curl(WEIGHTS.url, Path::new("model.onnx.part"), false);

        let args: Vec<_> = command.get_args().collect();
        assert!(
            args.windows(2).any(|pair| pair == ["--retry", "3"]),
            "{args:?}"
        );
    }

    #[test]
    fn a_custom_file_of_the_same_size_does_not_match() {
        let (_dir, _, part) = part_holding(b"weighty");
        fs::set_permissions(&part, fs::Permissions::from_mode(PART_MODE)).unwrap();
        assert!(!matches_file(&part, WEIGHTS.bytes, WEIGHTS.sha256).unwrap());
        fs::write(&part, b"weights").unwrap();
        assert!(matches_file(&part, WEIGHTS.bytes, WEIGHTS.sha256).unwrap());
    }

    #[test]
    fn a_download_matching_its_source_moves_into_place() {
        let (_dir, dest, part) = part_holding(b"weights");

        fs::write(&dest, b"earlier").unwrap();
        finish(&part, &WEIGHTS, &dest).unwrap();

        assert!(!part.exists());
        assert_eq!(fs::read(&dest).unwrap(), b"weights");
    }

    #[test]
    fn a_download_with_other_bytes_is_deleted() {
        let (_dir, dest, part) = part_holding(b"weighty");

        fs::write(&dest, b"earlier").unwrap();
        let error = finish(&part, &WEIGHTS, &dest).unwrap_err();

        assert!(matches!(error, DownloadError::WrongHash { .. }), "{error}");
        assert!(!part.exists());
        assert_eq!(fs::read(&dest).unwrap(), b"earlier");
    }

    #[test]
    fn promote_tightens_a_part_others_could_write() {
        let (_dir, dest, part) = part_holding(b"weights");
        fs::set_permissions(&part, fs::Permissions::from_mode(0o666)).unwrap();

        promote(&part, &dest).unwrap();

        let mode = fs::metadata(&dest).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o644);
    }

    #[test]
    fn a_part_others_could_write_is_not_resumed() {
        let (_dir, _, part) = part_holding(b"half");
        fs::set_permissions(&part, fs::Permissions::from_mode(0o666)).unwrap();

        discard_untrusted_part(&part).unwrap();

        assert!(!part.exists());
    }

    #[test]
    fn a_link_is_never_a_resumable_part() {
        let dir = tempfile::tempdir().unwrap();
        let target = dir.path().join("elsewhere");
        let part = dir.path().join("model.part");
        for exists in [false, true] {
            if exists {
                fs::write(&target, b"other file").unwrap();
            }
            std::os::unix::fs::symlink(&target, &part).unwrap();
            discard_untrusted_part(&part).unwrap();
            assert!(!part.is_symlink());
            assert_eq!(target.exists(), exists);
        }
    }

    #[test]
    fn our_own_part_is_resumed() {
        let (_dir, _, part) = part_holding(b"half");
        fs::set_permissions(&part, fs::Permissions::from_mode(PART_MODE)).unwrap();

        discard_untrusted_part(&part).unwrap();

        assert_eq!(fs::read(&part).unwrap(), b"half");
    }

    #[test]
    fn extract_does_not_unpack_a_leftover_archive_with_the_wrong_hash() {
        let dir = tempfile::tempdir().unwrap();
        let dest = dir.path().join("model.onnx");
        let archive = with_suffix(&dest, ARCHIVE_SUFFIX);
        fs::write(&archive, b"weighty").unwrap();
        fs::set_permissions(&archive, fs::Permissions::from_mode(MODEL_FILE_MODE)).unwrap();
        let cancelled = CancelToken::new();
        cancelled.cancel();

        let error = extract(
            &WEIGHTS,
            "model.onnx",
            &dest,
            &archive,
            false,
            &mut |_| ControlFlow::Continue(()),
            &cancelled,
        )
        .unwrap_err();

        assert!(
            matches!(error, DownloadError::Interrupted { ref part } if *part == partial(&archive)),
            "{error}"
        );
        assert!(!dest.exists());
    }

    #[test]
    fn suffix_keeps_the_full_file_name() {
        let path = Path::new("/models/pyannote/segmentation-3.0.onnx");
        assert_eq!(
            with_suffix(path, ARCHIVE_SUFFIX),
            Path::new("/models/pyannote/segmentation-3.0.onnx.tar.bz2")
        );
    }
}
