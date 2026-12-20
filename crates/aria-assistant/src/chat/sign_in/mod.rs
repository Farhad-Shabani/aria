use std::ffi::OsStr;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use aria_primitives::error_chain;
use aria_settings::config::AssistantId;

use super::cli_child::CliError;

pub(super) mod browser;
pub(super) mod codex;
mod link;

pub(super) const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInMethod {
    Browser,
    DeviceCode,
}

/// `Debug` redacts links and codes because whoever holds them can finish sign-in.
#[derive(Clone, PartialEq, Eq)]
pub enum SignInProgress {
    Link(String),
    DeviceCode {
        verification_url: String,
        user_code: String,
    },
}

impl fmt::Debug for SignInProgress {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Link(_) => "Link(..)",
            Self::DeviceCode { .. } => "DeviceCode { .. }",
        })
    }
}

/// Fail-closed validation for sign-in offers; assistants that hand nothing over
/// return `false`.
pub fn validate_offer(offer: &SignInProgress, assistant_id: AssistantId) -> bool {
    match assistant_id {
        AssistantId::Codex => codex::validate_offer(offer),
        AssistantId::ClaudeCode | AssistantId::Antigravity | AssistantId::LocalModel => false,
    }
}

/// Never include CLI or provider output in error messages.
#[derive(Debug, thiserror::Error)]
pub enum SignInError {
    #[error(
        "assistant executable {} was not found; install its command-line app",
        binary.display()
    )]
    Missing { binary: PathBuf },

    #[error("this assistant can't sign in that way from Aria; sign in from Terminal")]
    Unsupported,

    #[error("the sign-in didn't finish")]
    Failed,

    #[error("the sign-in didn't finish within {0:?}")]
    Timeout(Duration),

    #[error("the sign-in was cancelled")]
    Cancelled,

    #[error("the sign-in's process could not be stopped")]
    Cleanup,
}

impl SignInError {
    fn cli_error(error: CliError, binary: &OsStr, timeout: Duration) -> Self {
        match error {
            CliError::Missing => Self::Missing {
                binary: binary.into(),
            },
            CliError::TimedOut => Self::Timeout(timeout),
            CliError::Cancelled => Self::Cancelled,
            CliError::TooLarge => Self::Failed,
            CliError::Spawn(_) | CliError::Pipe(_) => {
                tracing::warn!(error = %error_chain(&error), "a sign-in's CLI failed to run");
                Self::Failed
            }
            CliError::Process(_) => {
                tracing::warn!(error = %error_chain(&error), "a sign-in's CLI could not be stopped");
                Self::Cleanup
            }
        }
    }
}

// Empty temp dir so no checkout's settings reach the CLI.
fn sign_in_directory() -> Result<tempfile::TempDir, SignInError> {
    tempfile::Builder::new()
        .prefix("aria-sign-in-")
        .tempdir()
        .map_err(|error| {
            tracing::warn!(%error, "failed to create a sign-in directory");
            SignInError::Failed
        })
}
