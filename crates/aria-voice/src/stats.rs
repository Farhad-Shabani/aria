//! Store only daily counts and durations. Never include text, audio, or app names.

mod store;
mod summary;

use std::time::Duration;

use aria_platform::sqlite::AtRestError;
use aria_settings::StoreError;
use aria_settings::rpc::RpcErrorCode;

pub use store::{DB_FILE, DIRECTORY, Store};
pub use summary::{BookShare, DayWords, DictationSummary, StatsHeadline, StatsSummary};

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Usage {
    words: u64,
    recorded_ms: u64,
    transcribed_ms: u64,
    asks: u64,
}

impl Usage {
    pub fn dictation(words: u32, recorded: Duration) -> Self {
        Self {
            words: u64::from(words),
            recorded_ms: millis(recorded),
            ..Self::default()
        }
    }

    pub fn transcription(audio: Duration) -> Self {
        Self {
            transcribed_ms: millis(audio),
            ..Self::default()
        }
    }

    /// One answered ask.
    pub fn ask() -> Self {
        Self {
            asks: 1,
            ..Self::default()
        }
    }

    fn checked_add(self, other: Self) -> Result<Self, StatsError> {
        let add = |a: u64, b: u64| a.checked_add(b).ok_or(StatsError::Corrupt);
        Ok(Self {
            words: add(self.words, other.words)?,
            recorded_ms: add(self.recorded_ms, other.recorded_ms)?,
            transcribed_ms: add(self.transcribed_ms, other.transcribed_ms)?,
            asks: add(self.asks, other.asks)?,
        })
    }
}

/// A length past `u64::MAX` stays too large for the database, which refuses it.
fn millis(duration: Duration) -> u64 {
    u64::try_from(duration.as_millis()).unwrap_or(u64::MAX)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StatsReport {
    Off {
        has_totals: bool,
    },
    /// Counting is on, but there are no totals to show.
    Empty,
    Available(StatsSummary),
}

/// The daemon logs the error chain. Keep SQLite messages out of it because
/// they can quote saved values.
#[derive(Debug, thiserror::Error)]
pub enum StatsError {
    #[error("stats are busy")]
    Busy,
    #[error("the request was cancelled")]
    Cancelled,
    #[error("a newer Aria wrote the stats")]
    Newer,
    #[error("the saved stats can't be read")]
    Corrupt,
    #[error("the local date is unknown")]
    NoLocalDate,
    #[error("the storage key is unavailable")]
    Key(#[from] AtRestError),
    #[error("the settings can't be read")]
    Settings(#[from] StoreError),
    #[error("the stats file can't be opened")]
    File(#[source] aria_platform::sqlite::Error),
    #[error("stats storage failed: {0:?}")]
    Sqlite(Option<rusqlite::ErrorCode>),
}

impl StatsError {
    /// A reset may discard a corrupt file, but not one that's busy, temporarily
    /// inaccessible, or from a newer version of Aria.
    pub fn is_beyond_reading(&self) -> bool {
        use rusqlite::ErrorCode::{DatabaseCorrupt, NotADatabase};
        match self {
            Self::Key(error) => error.is_lost_key(),
            Self::File(error) => matches!(error, aria_platform::sqlite::Error::Locked),
            Self::Sqlite(code) => matches!(code, Some(DatabaseCorrupt | NotADatabase)),
            Self::Corrupt => true,
            Self::Busy | Self::Cancelled | Self::Newer | Self::NoLocalDate | Self::Settings(_) => {
                false
            }
        }
    }
}

impl From<aria_platform::sqlite::Error> for StatsError {
    fn from(error: aria_platform::sqlite::Error) -> Self {
        use aria_platform::sqlite::Error;
        match error {
            Error::Cancelled => Self::Cancelled,
            Error::Database(error) => error.into(),
            error => Self::File(error),
        }
    }
}

impl From<rusqlite::Error> for StatsError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Sqlite(error.sqlite_error_code())
    }
}

impl From<&StatsError> for RpcErrorCode {
    fn from(error: &StatsError) -> Self {
        match error {
            StatsError::Busy => Self::Busy,
            StatsError::Cancelled => Self::Cancelled,
            StatsError::Newer => Self::Unsupported,
            StatsError::Settings(error) => error.into(),
            StatsError::Corrupt
            | StatsError::NoLocalDate
            | StatsError::Key(_)
            | StatsError::File(_)
            | StatsError::Sqlite(_) => Self::StatsUnavailable,
        }
    }
}
