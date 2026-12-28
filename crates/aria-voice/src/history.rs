mod store;

pub(crate) use store::now_ms;
pub use store::transcripts::TRANSCRIPTION_INTERRUPTED;
pub(crate) use store::transcripts::{CreateError, OwnedFiles};
pub use store::{
    AskSlot, DB_FILE, DIRECTORY, HistoryFiles, MAX_ENTRY_BYTES, MaintenanceOutcome, NewAsk,
    RetryLease, Store, TextMark,
};

use aria_primitives::Cause;
use std::borrow::Cow;
use std::path::PathBuf;

use aria_kit::audio::RecordingIssue;
use aria_platform::delivery::Application;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{ChatKey, Quote};

use crate::transcript_file::{OpenError, ReadError};

#[derive(Clone)]
pub struct HistoryEntry {
    pub id: u64,
    pub title: Option<Title>,
    pub content: HistoryContent,
    pub created_at_ms: u64,
    pub duration_ms: Option<u64>,
    pub source: HistorySource,
    pub application: Option<Application>,
    pub project: Option<PathBuf>,
    pub text: String,
    pub complete: bool,
    /// How many prompt results are saved under the entry.
    pub result_count: u32,
    pub status: HistoryStatus,
    pub error: Option<RpcFailure>,
    pub warning: Option<String>,
    pub deletion_pending: bool,
}

impl HistoryEntry {
    pub fn dictation(&self) -> Option<&DictationContent> {
        match &self.content {
            HistoryContent::Dictation(dictation) => Some(dictation),
            HistoryContent::SystemTranscription { .. } | HistoryContent::Ask { .. } => None,
        }
    }

    pub fn dictation_mut(&mut self) -> Option<&mut DictationContent> {
        match &mut self.content {
            HistoryContent::Dictation(dictation) => Some(dictation),
            HistoryContent::SystemTranscription { .. } | HistoryContent::Ask { .. } => None,
        }
    }

    /// Only a dictation keeps its recording.
    pub fn audio(&self) -> AudioAvailability {
        self.dictation()
            .map_or(AudioAvailability::Unavailable, |dictation| dictation.audio)
    }

    pub fn display_warning(&self) -> Option<Cow<'_, str>> {
        let message = match self.dictation().and_then(|d| d.recording_issue) {
            Some(RecordingIssue::Gap) => "Some speech may be missing.",
            Some(RecordingIssue::Truncated) => {
                "Recording stopped early. Some speech may be missing."
            }
            None => return self.warning.as_deref().map(Cow::Borrowed),
        };
        Some(match &self.warning {
            Some(warning) => Cow::Owned(format!("{message} {warning}")),
            None => Cow::Borrowed(message),
        })
    }

    /// Refuse partial transcripts because the result covers the whole entry.
    pub fn prompt_text(self) -> Result<String, HistoryError> {
        let text = match self.content {
            HistoryContent::Ask { reply, .. } => reply.unwrap_or(self.text),
            HistoryContent::SystemTranscription {
                read: Some(TranscriptRead::Whole),
                ..
            }
            | HistoryContent::Dictation(_) => self.text,
            HistoryContent::SystemTranscription {
                read: None | Some(TranscriptRead::Truncated | TranscriptRead::Unavailable),
                ..
            } => return Err(HistoryError::TranscriptUnreadable),
        };
        if text.trim().is_empty() {
            return Err(HistoryError::EntryEmpty);
        }
        Ok(text)
    }
}

/// A prompt's reply, saved under the history entry it ran on. Results show
/// only with their entry: List leaves them out, and search skips them.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PromptResult {
    pub id: u64,
    pub created_at_ms: u64,
    /// The prompt's name when it ran. Renaming the prompt later doesn't change it.
    pub prompt_name: String,
    pub text: String,
}

/// What a section's entries carry beyond the shared fields.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HistoryContent {
    Dictation(DictationContent),
    /// A system transcription. Its text stays in the transcript file, and the
    /// entry's text is an excerpt of it.
    SystemTranscription {
        transcript: PathBuf,
        /// How much of the file Get read into the entry's text. `None` from
        /// List and insert, where the text is the excerpt.
        read: Option<TranscriptRead>,
    },
    /// A question to the assistant, in the entry's text, and its reply.
    Ask {
        reply: Option<String>,
        /// `None` for an ask in its folder's own chat.
        chat: Option<ChatKey>,
    },
}

impl HistoryContent {
    /// Older clients require a reply string even for unanswered questions.
    pub fn ask(reply: String, chat: Option<ChatKey>, has_error: bool) -> Self {
        let is_missing = reply.is_empty() && has_error;
        Self::Ask {
            reply: (!is_missing).then_some(reply),
            chat,
        }
    }

    pub fn section(&self) -> HistorySection {
        match self {
            Self::Dictation(_) => HistorySection::Dictation,
            Self::SystemTranscription { .. } => HistorySection::SystemTranscription,
            Self::Ask { .. } => HistorySection::Chat,
        }
    }

    pub fn chat(&self) -> Option<&ChatKey> {
        match self {
            Self::Ask { chat, .. } => chat.as_ref(),
            Self::Dictation(_) | Self::SystemTranscription { .. } => None,
        }
    }
}

/// How a dictation was transcribed, and whether its recording is kept to
/// transcribe it again.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DictationContent {
    pub language: String,
    pub engine: String,
    pub own_voice_only: bool,
    pub audio: AudioAvailability,
    pub recording_issue: Option<RecordingIssue>,
    pub retrying: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TranscriptRead {
    Whole,
    /// The file is longer than Get reads. The text is its start.
    Truncated,
    /// The file is gone or unreadable. The text is the excerpt.
    Unavailable,
}

impl TranscriptRead {
    pub(crate) fn of(text: crate::transcript_file::Text) -> (String, Self) {
        match text {
            crate::transcript_file::Text::Whole(text) => (text, Self::Whole),
            crate::transcript_file::Text::Truncated(text) => (text, Self::Truncated),
        }
    }
}

/// One kind of saved item. Each section keeps its own budget, so one never
/// pushes another's entries out.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum HistorySection {
    Dictation,
    SystemTranscription,
    Chat,
}

impl HistorySection {
    pub const ALL: [Self; 3] = [Self::Dictation, Self::SystemTranscription, Self::Chat];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Dictation => "dictation",
            Self::SystemTranscription => "transcription",
            Self::Chat => "chat",
        }
    }
}

/// A name someone gave an entry: trimmed, not empty, at most `MAX_BYTES`,
/// with no control characters.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Title(String);

impl Title {
    pub const MAX_BYTES: usize = 256;

    pub fn new(title: &str) -> Result<Self, HistoryError> {
        let title = title.trim();
        if title.is_empty() || title.len() > Self::MAX_BYTES || title.chars().any(char::is_control)
        {
            return Err(HistoryError::InvalidTitle);
        }
        Ok(Self(title.to_owned()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistorySource {
    Local,
    Relay,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryStatus {
    Success,
    TranscriptionFailed,
    DeliveryFailed,
    Recovered,
}

impl HistoryStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Success => "success",
            Self::TranscriptionFailed => "transcription_failed",
            Self::DeliveryFailed => "delivery_failed",
            Self::Recovered => "recovered",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AudioAvailability {
    Unavailable,
    Available { expires_at_ms: u64 },
    Expired,
}

impl AudioAvailability {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Available { .. } => "available",
            Self::Expired => "expired",
            Self::Unavailable => "unavailable",
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct RetryOptions {
    pub engine: Option<String>,
    pub language: Option<crate::stt::Language>,
}

pub struct HistoryQuery {
    /// `None` lists every section.
    pub section: Option<HistorySection>,
    pub query: String,
    pub before_id: Option<u64>,
    pub limit: usize,
    /// Shows each chat once, at its newest ask that matches.
    pub collapse_chats: bool,
}

impl HistoryQuery {
    pub const MAX_QUERY_BYTES: usize = 256;
}

/// One page of a chat's asks: the newest before the cursor.
pub struct ChatQuery {
    pub chat: ChatKey,
    pub before_id: Option<u64>,
    pub limit: usize,
}

impl ChatQuery {
    /// The most asks, at their largest, that fit in one client message.
    pub const MAX_LIMIT: usize = 10;
}

pub struct ChatPage {
    /// Oldest first, with their full text.
    pub entries: Vec<HistoryEntry>,
    /// Where the next, older page starts. `None` when no older ask is left.
    pub next_before_id: Option<u64>,
    /// The text the chat is about, when it started from one.
    pub quote: Option<Quote>,
    /// The entry of the transcript the chat is about.
    pub transcript: Option<u64>,
}

pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    pub next_before_id: Option<u64>,
    pub warning: Option<String>,
}

#[derive(Debug, PartialEq, Eq)]
pub struct ClearHistoryResult {
    pub deleted_entries: u64,
    pub cleanup_pending: bool,
}

#[derive(Debug, thiserror::Error)]
pub enum HistoryError {
    #[error("history entry was not found")]
    Missing,
    #[error("history retry was cancelled")]
    Cancelled,
    #[error("history retry timed out")]
    Timeout,
    /// Carries the failed retry's own code when it has one, so a retry that
    /// heard no speech reports `NoSpeech`, not a generic failure.
    #[error("history transcription failed")]
    Transcription {
        code: RpcErrorCode,
        #[source]
        cause: Cause,
    },
    #[error("the recording is unavailable for retry")]
    AudioUnavailable,
    #[error("history is busy")]
    Busy,
    #[error("The original project directory is unavailable; restore it before retrying.")]
    ProjectUnavailable,
    #[error("invalid history request")]
    InvalidRequest,
    #[error("a title must be one line of 1 to {} bytes", Title::MAX_BYTES)]
    InvalidTitle,
    #[error("that history entry has no text to run a prompt on")]
    EntryEmpty,
    #[error("that transcript can't be read in full")]
    TranscriptUnreadable,
    #[error("history is unavailable")]
    Unavailable,
    #[error("history exceeds its storage limit")]
    TooLarge,
    #[error("history storage failed")]
    Storage(#[source] Cause),
    #[error("another chat of that assistant already has the name")]
    ChatNameTaken,
    #[error("Transcription history is full. Delete transcripts to save more.")]
    Full,
}

impl HistoryError {
    pub fn transcription(
        code: RpcErrorCode,
        cause: impl std::error::Error + Send + Sync + 'static,
    ) -> Self {
        Self::Transcription {
            code,
            cause: Box::new(cause),
        }
    }

    pub fn storage(error: impl std::error::Error + Send + Sync + 'static) -> Self {
        Self::Storage(Box::new(error))
    }
}

impl From<&HistoryError> for RpcErrorCode {
    fn from(error: &HistoryError) -> Self {
        match error {
            HistoryError::Missing => Self::HistoryMissing,
            HistoryError::AudioUnavailable => Self::HistoryAudioUnavailable,
            HistoryError::Busy => Self::Busy,
            HistoryError::InvalidRequest | HistoryError::InvalidTitle => Self::InvalidRequest,
            HistoryError::EntryEmpty => Self::HistoryEntryEmpty,
            HistoryError::TranscriptUnreadable => Self::HistoryTranscriptUnreadable,
            HistoryError::ProjectUnavailable => Self::HistoryProjectUnavailable,
            HistoryError::Unavailable | HistoryError::Storage(_) => Self::HistoryUnavailable,
            HistoryError::TooLarge => Self::PayloadTooLarge,
            HistoryError::Cancelled => Self::Cancelled,
            HistoryError::Timeout => Self::OverallTimeout,
            HistoryError::Transcription { code, .. } => *code,
            HistoryError::ChatNameTaken => Self::ChatNameTaken,
            HistoryError::Full => Self::HistoryFull,
        }
    }
}

impl From<aria_platform::sqlite::Error> for HistoryError {
    fn from(error: aria_platform::sqlite::Error) -> Self {
        use aria_platform::sqlite::Error;
        match error {
            Error::Busy => Self::Busy,
            Error::TooLarge => Self::TooLarge,
            Error::Database(error) => error.into(),
            error @ (Error::Path
            | Error::Directory(_)
            | Error::DirectoryNotPrivate
            | Error::File(_)
            | Error::Linked
            | Error::Replaced
            | Error::Locked
            | Error::Cancelled
            | Error::Io { .. }) => Self::storage(error),
        }
    }
}

impl From<rusqlite::Error> for HistoryError {
    fn from(error: rusqlite::Error) -> Self {
        match error {
            rusqlite::Error::SqliteFailure(cause, _)
                if matches!(
                    cause.code,
                    rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
                ) =>
            {
                Self::Busy
            }
            rusqlite::Error::SqliteFailure(cause, _)
                if cause.code == rusqlite::ErrorCode::DiskFull =>
            {
                Self::TooLarge
            }
            error => Self::storage(error),
        }
    }
}

impl From<ReadError> for HistoryError {
    fn from(error: ReadError) -> Self {
        match error {
            ReadError::Open(OpenError::Missing) => Self::Missing,
            ReadError::Open(OpenError::Foreign) | ReadError::NotText => Self::TranscriptUnreadable,
            ReadError::Open(OpenError::Io(error)) | ReadError::Io(error) => Self::storage(error),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(text: &str) -> HistoryEntry {
        HistoryEntry {
            id: 0,
            title: None,
            content: HistoryContent::Dictation(DictationContent {
                language: "en".into(),
                engine: "test".into(),
                own_voice_only: true,
                audio: AudioAvailability::Unavailable,
                recording_issue: None,
                retrying: false,
            }),
            created_at_ms: 0,
            duration_ms: Some(1_000),
            source: HistorySource::Local,
            application: None,
            project: None,
            text: text.into(),
            complete: true,
            result_count: 0,
            status: HistoryStatus::Success,
            error: None,
            warning: None,
            deletion_pending: false,
        }
    }

    #[test]
    fn a_blank_overlong_or_multiline_title_is_invalid() {
        for title in ["", "   ", "two\nlines", "tab\tinside", &"é".repeat(129)] {
            assert!(
                matches!(Title::new(title), Err(HistoryError::InvalidTitle)),
                "{title:?}"
            );
        }
        assert!(Title::new(&"a".repeat(Title::MAX_BYTES)).is_ok());
        let error = Title::new("").expect_err("blank");
        assert_eq!(
            error.to_string(),
            "a title must be one line of 1 to 256 bytes"
        );
        assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::InvalidRequest);
    }

    #[test]
    fn a_prompt_reads_an_asks_reply_and_any_other_entrys_text() {
        let ask = HistoryEntry {
            content: HistoryContent::Ask {
                reply: Some("Friday.".into()),
                chat: None,
            },
            ..entry("When?")
        };
        let unanswered = HistoryEntry {
            content: HistoryContent::Ask {
                reply: None,
                chat: None,
            },
            ..entry("When?")
        };
        let whole = HistoryEntry {
            content: HistoryContent::SystemTranscription {
                transcript: PathBuf::from("/transcripts/session.txt"),
                read: Some(TranscriptRead::Whole),
            },
            ..entry("[00:00:01] Ship it.")
        };

        assert_eq!(ask.prompt_text().unwrap(), "Friday.");
        assert_eq!(unanswered.prompt_text().unwrap(), "When?");
        assert_eq!(whole.prompt_text().unwrap(), "[00:00:01] Ship it.");
        assert_eq!(entry("Hello").prompt_text().unwrap(), "Hello");
    }

    #[test]
    fn a_prompt_cannot_read_a_blank_entry() {
        let blank_chat = HistoryEntry {
            content: HistoryContent::Ask {
                reply: Some(" \n".into()),
                chat: None,
            },
            ..entry("When?")
        };

        for blank in [entry(" \n"), blank_chat] {
            let error = blank.prompt_text().expect_err("no text");
            assert!(matches!(error, HistoryError::EntryEmpty));
            assert_eq!(RpcErrorCode::from(&error), RpcErrorCode::HistoryEntryEmpty);
        }
    }

    #[test]
    fn a_prompt_reads_a_mac_audio_transcript_only_whole() {
        for read in [
            None,
            Some(TranscriptRead::Truncated),
            Some(TranscriptRead::Unavailable),
        ] {
            let partial = HistoryEntry {
                content: HistoryContent::SystemTranscription {
                    transcript: PathBuf::from("/transcripts/session.txt"),
                    read,
                },
                ..entry("[00:00:01] Ship it.")
            };

            let error = partial.prompt_text().expect_err("only part is read");
            assert!(
                matches!(error, HistoryError::TranscriptUnreadable),
                "{read:?}"
            );
            assert_eq!(
                RpcErrorCode::from(&error),
                RpcErrorCode::HistoryTranscriptUnreadable
            );
        }
    }
}
