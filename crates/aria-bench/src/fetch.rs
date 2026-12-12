use std::io;
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use aria_kit::primitives::cancel::CancelToken;
use aria_kit::primitives::process::{Bounds, Capture, RunError, run};

const DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(30 * 60);
const PROBE_TIMEOUT: Duration = Duration::from_secs(10);
const DIAGNOSTIC_BYTES: usize = 64 * 1024;

pub(crate) fn require(
    tool: &'static str,
    version_flag: &str,
    cancel: &CancelToken,
) -> Result<(), FetchError> {
    run_tool(
        tool,
        Command::new(tool).arg(version_flag),
        PROBE_TIMEOUT,
        cancel,
    )
}

pub(crate) fn download(url: &str, archive: &Path, cancel: &CancelToken) -> Result<(), FetchError> {
    tracing::info!(url, "downloading");
    let mut curl = Command::new("curl");
    curl.args(["--silent", "--show-error", "--fail", "--location"])
        .args(["--proto", "=https", "--proto-redir", "=https"])
        .args(["--retry", "3", "--output"])
        .arg(archive)
        .arg(url);
    run_tool("curl", &mut curl, DOWNLOAD_TIMEOUT, cancel)
}

pub(crate) fn run_tool(
    tool: &'static str,
    command: &mut Command,
    timeout: Duration,
    cancel: &CancelToken,
) -> Result<(), FetchError> {
    let bounds = Bounds {
        timeout,
        stdout: Capture::KeepTail(DIAGNOSTIC_BYTES),
        stderr: Capture::KeepTail(DIAGNOSTIC_BYTES),
    };
    let Output { status, stderr, .. } = match run(command, &[], bounds, cancel) {
        Ok(output) => output,
        Err(RunError::Cancelled) => return Err(FetchError::Cancelled),
        Err(RunError::Spawn(source)) if source.kind() == io::ErrorKind::NotFound => {
            return Err(FetchError::Missing(tool));
        }
        Err(source) => return Err(FetchError::Run { tool, source }),
    };
    if status.success() {
        return Ok(());
    }
    Err(FetchError::Failed {
        tool,
        stderr: String::from_utf8_lossy(&stderr).trim().to_owned(),
    })
}

#[derive(Debug, thiserror::Error)]
pub enum FetchError {
    #[error("needs {0}; install it with `brew install {0}`")]
    Missing(&'static str),

    #[error("{tool} did not finish")]
    Run {
        tool: &'static str,
        #[source]
        source: RunError,
    },

    #[error("{tool} failed: {stderr}")]
    Failed { tool: &'static str, stderr: String },

    #[error("cancelled")]
    Cancelled,
}
