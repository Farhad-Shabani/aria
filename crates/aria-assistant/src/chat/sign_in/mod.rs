//! Signing a CLI in through its own login. The CLI talks to its provider and
//! keeps the credentials. Aria only starts it, passes on the page or code it
//! offers, and waits for it to finish.

use std::ffi::OsStr;
use std::fmt;
use std::path::PathBuf;
use std::time::Duration;

use aria_primitives::error_chain;
use aria_settings::config::AssistantId;

use super::cli_child::CliError;

pub(super) mod claude;
pub(super) mod codex;
mod link;

/// How long an attempt may take, from the start of the CLI to its success:
/// long enough for a person to finish in the browser.
pub(super) const SIGN_IN_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SignInMethod {
    Browser,
    DeviceCode,
}

/// What the user needs to finish an attempt. Every value is validated
/// before it is offered. `Debug` leaves the values out: they let whoever
/// holds them finish the sign-in.
#[derive(Clone, PartialEq, Eq)]
pub enum SignInProgress {
    /// The provider's page for this attempt.
    Link(String),
    /// The page to enter `user_code` on.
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

/// Whether every value in `offer` passes the checks this assistant's offer
/// must pass before anyone sees it: the daemon's before sending, and a
/// client's after. An assistant that hands nothing over has no valid offer.
pub fn validate_offer(offer: &SignInProgress, assistant_id: AssistantId) -> bool {
    match assistant_id {
        AssistantId::Codex => codex::validate_offer(offer),
        AssistantId::ClaudeCode | AssistantId::LocalModel => false,
    }
}

/// Fixed messages only: what the CLI or provider said never leaves here.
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

/// A fresh temporary directory for the CLI to run in, so no checkout's
/// settings reach it. Removed when dropped.
fn sign_in_directory() -> Result<tempfile::TempDir, SignInError> {
    tempfile::Builder::new()
        .prefix("aria-sign-in-")
        .tempdir()
        .map_err(|error| {
            tracing::warn!(%error, "failed to create a sign-in directory");
            SignInError::Failed
        })
}
