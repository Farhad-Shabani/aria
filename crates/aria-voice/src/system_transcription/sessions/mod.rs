//! What Aria keeps of a recorded session besides its transcript file: the audio
//! while it is needed, and the final text. It finishes a session a crash cut
//! short, and restores a transcript something other than Aria removed.

mod audio;
mod carry;
mod catalog;
mod document;
mod erase;
mod explanation;
mod finish;
mod keeper;
mod merge;
mod whole;

use std::collections::{HashMap, HashSet};
use std::fs;
use std::io;
use std::ops::Range;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::sync::mpsc;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError};
use std::thread;
use std::time::{Duration, Instant, UNIX_EPOCH};

use aria_kit::audio::{RecordingReader, canonical_duration};
use aria_platform::sqlite::{self, AtRest};
use aria_primitives::cancel::CancelToken;
use aria_primitives::{error_chain, private_fs};
use aria_settings::AudioRetention;
use aria_settings::rpc::RpcErrorCode;
use time::OffsetDateTime;

pub use document::{Document, Line, NameSource, RenameError, Speaker};
pub use explanation::{Explanation, ExplanationError};
pub use finish::{Decoder, Finishing};
pub use keeper::{AudioSaving, SavingWatch, YourAudio, is_low_on_space};

use super::folders::{FolderError, SaveHistory, TranscriptFolders};
use super::lines::HeardLine;
use super::search;
use super::side::Side;
use super::unsaved::CopiedText;
use super::{
    RecordedLength, SessionLanguage, SystemAudioCapture, SystemTranscriptionError, TranscriptSaving,
};
use crate::history::{ClearHistoryResult, HistoryError, HistorySection, Store, now_ms};
use crate::stt::Language;
use crate::transcript_file;
use audio::AudioFile;
pub(super) use audio::configure;
use catalog::{Catalog, Ended, FinalFile, Keeping, Pass, Removing, Session, State};
use document::Place;
use keeper::{AudioKeeper, LiveTranscript};
use whole::Heard;

/// Under the home folder.
pub const DIRECTORY: &str = ".aria/sessions";
const DAMAGED_CATALOG: &str = "damaged-sessions.db";
const AUDIO_SUFFIX: &str = ".recording.db";
const JOURNAL_SUFFIX: &str = "-journal";

const DAY_MS: u64 = 24 * 60 * 60 * 1_000;
/// How long audio without a final transcript stays.
const UNFINISHED_MS: u64 = 7 * DAY_MS;
/// How long after a call its note can still be written.
const NOTE_MS: u64 = 7 * DAY_MS;
/// How long the person has to act on a deadline once they saw it.
const NOTICE_MS: u64 = DAY_MS;
/// How long whoever stopped a session waits for the disk. After that, the
/// session goes on saving without them.
const SETTLE: Duration = Duration::from_secs(10);
/// How long a full disk gets before Aria notes again what must be erased.
const NOTE_AGAIN: Duration = Duration::from_secs(1);

fn prepare(home: &Path) -> io::Result<PathBuf> {
    let directory = home.join(DIRECTORY);
    for folder in directory.parent().into_iter().chain([&*directory]) {
        private_fs::prepare_directory(folder).map_err(io::Error::other)?;
    }
    Ok(directory)
}

/// A session ID combines its start time with a random tag, as in
/// `2026-12-24T10-00-00Z-1a2b3c4d`.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct SessionId(String);

impl SessionId {
    /// Aria puts the session ID in its own filenames. A caller's output path
    /// can be reused, so it needs a new ID each time.
    pub fn for_transcript(
        transcript: &Path,
        saving: TranscriptSaving,
    ) -> Result<Self, SessionError> {
        match saving {
            TranscriptSaving::Output => Ok(Self::new()?),
            TranscriptSaving::History
            | TranscriptSaving::HistoryOff
            | TranscriptSaving::HistoryFull => Self::of(transcript).ok_or(SessionError::InvalidId),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }

    fn parse(id: &str) -> Option<Self> {
        transcript_file::session_start(&format!("{id}.txt")).map(|_| Self(id.to_owned()))
    }

    pub fn of(transcript: &Path) -> Option<Self> {
        Self::parse(transcript.file_name()?.to_str()?.strip_suffix(".txt")?)
    }

    fn new() -> io::Result<Self> {
        let name = transcript_file::name_at(OffsetDateTime::now_utc())?;
        Self::parse(name.trim_end_matches(".txt")).ok_or_else(transcript_file::taken)
    }

    fn started_at_ms(&self) -> u64 {
        transcript_file::session_start(&self.transcript()).unwrap_or_default()
    }

    fn transcript(&self) -> String {
        format!("{}.txt", self.0)
    }
}

#[derive(Debug, thiserror::Error)]
pub enum SessionError {
    #[error("invalid session ID")]
    InvalidId,
    #[error("the session is gone")]
    Missing,
    #[error("the session is still being written")]
    Busy,
    #[error("other work needed the session first")]
    CalledOff,
    #[error("the session's transcript isn't cut short")]
    NotInterrupted,
    #[error("the session's transcript is still there")]
    NotMissing,
    #[error("Aria's saved sessions couldn't be opened")]
    Storage(#[from] sqlite::Error),
    #[error("a session's file couldn't be read or written")]
    Io(#[from] io::Error),
    #[error(transparent)]
    Folders(#[from] FolderError),
    #[error(transparent)]
    History(#[from] HistoryError),
    #[error(transparent)]
    Rename(#[from] RenameError),
    #[error("the transcript's file was changed outside Aria")]
    FileChanged,
    #[error("the transcript has a newer text than the copy")]
    CopyOutdated,
    #[error("the session's audio is gone")]
    AudioGone,
    #[error("the speaker model couldn't be loaded")]
    SpeakerModel,
    #[error("the saved audio couldn't be transcribed: the engine panicked")]
    Panicked,
    #[error("the saved audio couldn't be transcribed")]
    Decode(#[source] SystemTranscriptionError),
}

impl SessionError {
    /// Whether the catalog is there but can't be read.
    pub fn is_damage(&self) -> bool {
        matches!(self, Self::Storage(error) if error.is_damage())
    }
}

impl From<rusqlite::Error> for SessionError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Storage(error.into())
    }
}

impl From<&SessionError> for RpcErrorCode {
    fn from(error: &SessionError) -> Self {
        match error {
            SessionError::InvalidId
            | SessionError::NotInterrupted
            | SessionError::NotMissing
            | SessionError::Rename(_)
            | SessionError::FileChanged => Self::InvalidRequest,
            SessionError::AudioGone => Self::HistoryAudioUnavailable,
            SessionError::Missing | SessionError::CopyOutdated => Self::UnsavedTranscriptMissing,
            SessionError::Busy => Self::Busy,
            SessionError::CalledOff => Self::Cancelled,
            SessionError::Storage(_) => Self::HistoryUnavailable,
            SessionError::Io(_) | SessionError::SpeakerModel | SessionError::Panicked => {
                Self::Internal
            }
            SessionError::Folders(error) => error.into(),
            SessionError::History(error) => error.into(),
            SessionError::Decode(error) => error.into(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SavedSession {
    pub id: String,
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub state: SavedState,
    /// The history entry that names its transcript.
    pub entry: Option<u64>,
    pub audio_due_at_ms: Option<u64>,
    pub finish_failed: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SavedState {
    Interrupted,
    Finishing,
    Missing,
    /// Its final pass failed, for one side at least, or found no time before
    /// its audio goes. The live transcript stands for what failed.
    PassFailed,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwedNote {
    pub session_id: String,
    pub entry: u64,
    pub call: Option<String>,
    pub ended_at_ms: u64,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SessionTranscript {
    pub session_id: String,
    pub started_at_ms: u64,
    pub duration_ms: u64,
    pub document: Document,
    /// Someone changed the file outside Aria. A new name here would overwrite
    /// theirs, so Aria refuses it.
    pub is_changed_outside: bool,
    pub final_pass: FinalPass,
}

/// `~/.aria/sessions`, which one daemon holds at a time.
pub struct SessionsFolder {
    directory: PathBuf,
    folders: TranscriptFolders,
    at_rest: Arc<AtRest>,
    catalog: Catalog,
    works: Mutex<Works>,
    ended: Condvar,
    changed: OnceLock<TellsChange>,
}

/// Takes the session whose saved transcript changed or went, or `None` when it
/// can be any.
type TellsChange = Box<dyn Fn(Option<&str>) + Send + Sync>;

#[derive(Default)]
struct Works {
    under_way: HashMap<SessionId, Work>,
    failed: HashSet<SessionId>,
    improving: Option<Improving>,
    last_sweep_ms: u64,
    /// What the catalog couldn't note on a full disk. It holds no session, so
    /// that a delete still works, and is lost when the daemon ends.
    unnoted: HashMap<SessionId, Unnoted>,
    /// History is being cleared, so nothing but a recording may begin.
    is_clearing: bool,
}

/// Your words that must go from a session.
struct Unnoted {
    /// In samples.
    spans: Vec<Range<u64>>,
    /// Whether the transcript's file had any of them.
    takes_words: bool,
}

/// The final pass under way. It doesn't hold its session while it transcribes,
/// so the person can go on naming speakers.
struct Improving {
    session_id: SessionId,
    cancel: CancelToken,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FinalPass {
    Done,
    Waiting,
    Running,
    /// It can be tried again while there is audio.
    Failed,
}

#[derive(Clone)]
enum Work {
    /// It lasts until the session's end is saved.
    Recording,
    Finishing(CancelToken),
    Checking,
    Changing,
}

/// Keeps every other work off a session.
struct Claim {
    folder: Arc<SessionsFolder>,
    session_id: SessionId,
}

impl Claim {
    fn start_changing(&self) {
        let mut works = self.folder.works();
        let work = works
            .under_way
            .get_mut(&self.session_id)
            .expect("the claim holds the session");
        *work = Work::Changing;
    }
}

impl Drop for Claim {
    fn drop(&mut self) {
        let work = self.folder.works().under_way.remove(&self.session_id);
        self.folder.ended.notify_all();
        if !matches!(work, Some(Work::Checking)) {
            self.folder.tell_change(Some(&self.session_id));
        }
    }
}

impl SessionsFolder {
    /// Opens the folder, and marks each session a crash cut short.
    pub fn open(home: &Path, at_rest: Arc<AtRest>) -> Result<Arc<Self>, SessionError> {
        Self::open_beside(home, at_rest, None)
    }

    fn open_beside(
        home: &Path,
        at_rest: Arc<AtRest>,
        history: Option<&Store>,
    ) -> Result<Arc<Self>, SessionError> {
        let directory = prepare(home)?;
        let catalog = Catalog::open(&directory, &at_rest)?;
        let folder = Self {
            directory,
            folders: TranscriptFolders::at(home),
            at_rest,
            catalog,
            works: Mutex::new(Works {
                last_sweep_ms: now_ms(),
                ..Works::default()
            }),
            ended: Condvar::new(),
            changed: OnceLock::new(),
        };
        folder.recover(history)?;
        Ok(Arc::new(folder))
    }

    /// Opens the folder with a new catalog in place of a damaged one, and only
    /// of a damaged one. The damaged file stays beside it, and each recording
    /// gets a new row. That `history` is open says the storage key is right.
    pub fn replace_damaged(
        home: &Path,
        at_rest: Arc<AtRest>,
        history: &Store,
    ) -> Result<Arc<Self>, SessionError> {
        match Self::open(home, Arc::clone(&at_rest)) {
            Err(error) if error.is_damage() => {}
            opened => return opened,
        }
        let directory = home.join(DIRECTORY);
        let catalog = directory.join(catalog::FILE);
        fs::rename(&catalog, directory.join(DAMAGED_CATALOG))?;
        transcript_file::unlink(&journal_of(&catalog))?;
        tracing::warn!("the damaged sessions database was replaced");
        Self::open_beside(home, at_rest, Some(history))
    }

    /// `tell` runs after any work on a session's saved transcript, from
    /// whatever thread did it. The first one given stays.
    pub fn tells_changes(&self, tell: impl Fn(Option<&str>) + Send + Sync + 'static) {
        let _ = self.changed.set(Box::new(tell));
    }

    fn tell_change(&self, session_id: Option<&SessionId>) {
        if let Some(tell) = self.changed.get() {
            tell(session_id.map(SessionId::as_str));
        }
    }

    /// The databases the storage key opens under `home`.
    pub fn databases(home: &Path) -> Vec<PathBuf> {
        let directory = home.join(DIRECTORY);
        let mut databases = vec![directory.join(catalog::FILE), directory.join(search::FILE)];
        databases.extend(files_in(&directory).filter(|path| {
            path.file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| name.ends_with(AUDIO_SUFFIX))
        }));
        databases
    }

    /// Removes the unencrypted files a crash left. It needs no key, so a
    /// locked Keychain can't keep them there. Call it before any session.
    pub fn remove_leftovers(home: &Path) {
        let directory = home.join(DIRECTORY);
        transcript_file::remove_staging(&directory);
    }

    fn recover(&self, history: Option<&Store>) -> Result<(), SessionError> {
        let mut known = HashSet::new();
        for session in self.catalog.all()? {
            known.insert(session.id.clone());
            if session.state == State::Recording {
                self.interrupt(
                    &session.id,
                    session.started_at_ms,
                    session.retention,
                    Duration::ZERO,
                )?;
            }
        }
        for path in files_in(&self.directory) {
            let Some(file) = path.file_name().and_then(|file| file.to_str()) else {
                continue;
            };
            if let Some(database) = file.strip_suffix(JOURNAL_SUFFIX) {
                if !self.directory.join(database).exists() {
                    transcript_file::unlink(&path)?;
                }
            } else if let Some(session_id) = file
                .strip_suffix(AUDIO_SUFFIX)
                .and_then(SessionId::parse)
                .filter(|session_id| !known.contains(session_id))
            {
                self.adopt(session_id, history)?;
            }
        }
        Ok(())
    }

    /// Gives a recording without a row one, as after `sessions.db` was lost.
    fn adopt(&self, session_id: SessionId, history: Option<&Store>) -> Result<(), SessionError> {
        let (retention, is_whole, length) =
            AudioFile::open(&self.audio_path(&session_id), &self.at_rest)
                .and_then(|file| Ok((file.retention()?, file.is_whole()?, file.length()?)))
                .unwrap_or_default();
        let saved = self.folders.transcripts().join(session_id.transcript());
        let has_entry = match history {
            Some(history) => history.entry_at(&saved)?.is_some(),
            None => false,
        };
        let (keeping, path) = if has_entry || saved.exists() {
            (Keeping::History, saved)
        } else {
            let unsaved = self.folders.unsaved().join(session_id.transcript());
            (Keeping::Unsaved, unsaved)
        };
        self.catalog.insert(&Session::new(
            session_id.clone(),
            State::Interrupted,
            keeping,
            path.clone(),
            retention,
        ))?;
        // Whole audio can have a text that failed midway. Only history says that
        // it didn't, and a wrong answer would delete the audio it needs.
        let has_ended = is_whole
            && match history {
                Some(history) => history.has_ended_well(&path)?,
                None => false,
            };
        let text = has_ended
            .then(|| transcript_file::read_whole(&path).ok())
            .flatten()
            .filter(|text| !text.trim().is_empty());
        let Some(text) = text else {
            return self.interrupt(
                &session_id,
                session_id.started_at_ms(),
                retention,
                Duration::ZERO,
            );
        };
        // Only this text still has the names people gave, so no pass may
        // replace it.
        self.catalog.end(
            &session_id,
            &Ended {
                duration_ms: canonical_duration(length).as_millis() as u64,
                text: &text,
                due_at_ms: due_after(now_ms(), retention),
                pass: Pass::Done,
                file: FinalFile::HasText,
                ended_at_ms: None,
                is_undecided: false,
            },
            &Document::default(),
        )?;
        Ok(())
    }

    /// Marks a session cut short. One that saved no audio goes instead, since
    /// there is nothing to finish it from. `from_ms` starts its deadline. It
    /// lasted as long as it `recorded`, or as its saved audio if that is longer.
    fn interrupt(
        &self,
        session_id: &SessionId,
        from_ms: u64,
        retention: AudioRetention,
        recorded: Duration,
    ) -> Result<(), SessionError> {
        let path = self.audio_path(session_id);
        // Read first, since opening the audio after a crash can write to it.
        let last_saved_ms = fs::symlink_metadata(&path)
            .and_then(|metadata| metadata.modified())
            .ok()
            .and_then(|at| at.duration_since(UNIX_EPOCH).ok())
            .map(|at| at.as_millis() as u64);
        let saved_to = if path.exists() {
            AudioFile::open(&path, &self.at_rest)
                .and_then(|file| Ok(file.length()?))
                .inspect_err(|error| {
                    tracing::warn!(session = session_id.0, error = %error_chain(error), "a session's audio could not be read");
                })
                .ok()
        } else {
            Some(0)
        };
        // Its transcript can still have what an erasure must take, so then it
        // stays.
        if saved_to == Some(0) && self.catalog.erasing_yours(session_id)?.is_empty() {
            return self.forget(session_id);
        }
        let duration = canonical_duration(saved_to.unwrap_or_default()).max(recorded);
        self.catalog.interrupt(
            session_id,
            duration.as_millis() as u64,
            unfinished_due(from_ms, retention),
            last_saved_ms,
        )?;
        Ok(())
    }

    pub fn begin(
        self: &Arc<Self>,
        path: &Path,
        saving: TranscriptSaving,
        retention: AudioRetention,
        language: &Language,
    ) -> Result<RecordedSession, SessionError> {
        let keeping = match saving {
            TranscriptSaving::History => Keeping::History,
            TranscriptSaving::HistoryOff | TranscriptSaving::HistoryFull => Keeping::Unsaved,
            TranscriptSaving::Output => Keeping::Output,
        };
        let session_id = SessionId::for_transcript(path, saving)?;
        let claim = self.claim(&session_id, Work::Recording)?;
        self.catalog.insert(&Session {
            language: (*language != Language::Automatic).then(|| language.as_str().to_owned()),
            ..Session::new(
                session_id.clone(),
                State::Recording,
                keeping,
                path.to_path_buf(),
                retention,
            )
        })?;
        let file = match AudioFile::create(&self.audio_path(&session_id), &self.at_rest, retention)
        {
            Ok(file) => file,
            Err(error) => {
                self.forget(&session_id)?;
                return Err(error.into());
            }
        };
        Ok(RecordedSession {
            claim,
            keeping,
            retention,
            file: Some(file),
            keeper: None,
            has_ended: false,
            length: RecordedLength::default(),
            history: None,
            live: Arc::new(LiveTranscript::at(path.to_path_buf())),
        })
    }

    pub fn saved(&self, history: Option<&Store>) -> Result<Vec<SavedSession>, SessionError> {
        let sessions = self.catalog.all()?;
        // Read after the sessions, so an entry deleted in between belongs to
        // a session marked as removing. Without history, nothing says what is
        // missing.
        let entries = history.map(Store::entries_by_transcript).transpose()?;
        let now = now_ms();
        let mut saved = Vec::new();
        for session in sessions {
            if session.removing != Removing::No {
                continue;
            }
            let (work, finish_failed) = {
                let works = self.works();
                (
                    works.under_way.get(&session.id).cloned(),
                    works.failed.contains(&session.id),
                )
            };
            let state = match (session.state, work) {
                (_, Some(Work::Recording)) => continue,
                (_, Some(Work::Finishing(_))) => SavedState::Finishing,
                (State::Interrupted, _) if session.has_audio => SavedState::Interrupted,
                // Its text is whole, and its file isn't yet.
                (State::Ended, _) if session.is_unpublished => SavedState::Finishing,
                (State::Ended, None | Some(Work::Checking))
                    if entries.as_ref().is_some_and(|entries| {
                        is_missing(&session, entries.contains_key(&session.path))
                    }) =>
                {
                    SavedState::Missing
                }
                (State::Ended, None | Some(Work::Checking))
                    if session.pass == Pass::Failed
                        || (session.pass == Pass::Waiting
                            && session.has_audio
                            && is_nearly_due(&session, now)) =>
                {
                    SavedState::PassFailed
                }
                _ => continue,
            };
            saved.push(SavedSession {
                id: session.id.0,
                started_at_ms: session.started_at_ms,
                duration_ms: session.duration_ms,
                state,
                entry: entries
                    .as_ref()
                    .and_then(|entries| entries.get(&session.path).copied()),
                audio_due_at_ms: session
                    .due_at_ms
                    .filter(|_| matches!(state, SavedState::Interrupted | SavedState::PassFailed))
                    .map(|due| due.max(session.warned_at_ms.unwrap_or(now) + NOTICE_MS)),
                finish_failed,
            });
        }
        Ok(saved)
    }

    /// The transcripts in history that Aria can write again if their files are
    /// gone.
    pub fn restorable(&self) -> Result<HashSet<PathBuf>, SessionError> {
        let is_restorable = |session: &Session| {
            session.removing == Removing::No
                && session.keeping == Keeping::History
                && match session.state {
                    State::Ended => !session.is_blank,
                    State::Interrupted | State::Recording => session.has_audio,
                }
        };
        let sessions = self.catalog.all()?.into_iter();
        Ok(sessions
            .filter(is_restorable)
            .map(|session| session.path)
            .collect())
    }

    /// The files that lack the final text their sessions already have.
    pub fn unpublished(&self) -> Result<Vec<PathBuf>, SessionError> {
        Ok(self
            .catalog
            .unpublished()?
            .into_iter()
            .flat_map(|id| self.transcripts_of(&id))
            .collect())
    }

    /// The grace period starts when the person first sees the deadline.
    pub fn deadlines_seen(&self, session_ids: &[String]) -> Result<(), SessionError> {
        let now = now_ms();
        for session_id in session_ids
            .iter()
            .filter_map(|session_id| SessionId::parse(session_id))
        {
            self.catalog.warned(&session_id, now)?;
        }
        Ok(())
    }

    /// Deletes audio that is due, and finishes what a crash or a failure
    /// left half done.
    pub fn sweep(
        self: &Arc<Self>,
        history: Option<(&Store, SaveHistory)>,
    ) -> Result<(), SessionError> {
        self.sweep_at(history, now_ms())
    }

    fn sweep_at(
        self: &Arc<Self>,
        history: Option<(&Store, SaveHistory)>,
        now: u64,
    ) -> Result<(), SessionError> {
        if let Some((history, _)) = history {
            self.retry_unnoted(history);
        }
        let previous = self.works().last_sweep_ms;
        let needs_sweep = |session: &Session| {
            session.state == State::Recording
                || session.removing != Removing::No
                || session.is_erasing_yours
                || session.is_unpublished
                || !is_final(session) && session.state == State::Ended
                || is_due_at(session, now)
        };
        for session in self.catalog.all()? {
            if !needs_sweep(&session) {
                continue;
            }
            let session_id = session.id;
            let Ok(claim) = self.claim(&session_id, Work::Checking) else {
                continue;
            };
            // Read again under the claim, since other work may have ended it
            // meanwhile.
            let Some(session) = self.catalog.get(&session_id)?.filter(needs_sweep) else {
                continue;
            };
            // Time alone can make a waiting pass appear in saved().
            if is_waiting(&session)
                && !session.is_unpublished
                && is_nearly_due(&session, now)
                && !is_nearly_due(&session, previous)
            {
                claim.start_changing();
            }
            let due = is_due_at(&session, now);
            if self.is_improving(&session_id) {
                if !due {
                    continue;
                }
                self.end_pass(&session_id);
            }
            if let Err(error) = self.sweep_one(&claim, &session, history, due) {
                tracing::warn!(session = session_id.0, error = %error_chain(&error), "a session could not be swept");
            }
        }
        self.works().last_sweep_ms = now;
        Ok(())
    }

    fn sweep_one(
        &self,
        claim: &Claim,
        session: &Session,
        history: Option<(&Store, SaveHistory)>,
        due: bool,
    ) -> Result<(), SessionError> {
        let session_id = &session.id;
        match (session.removing, history) {
            (Removing::No, _) => {}
            (Removing::Deleted, Some((history, _))) => {
                claim.start_changing();
                return self.remove(session, history);
            }
            // The Clear that marked it was cut short. Whether history still has
            // the entry says how far it got.
            (Removing::Cleared, Some((history, _))) => {
                let kept = history.transcript_paths()?.contains(&session.path);
                claim.start_changing();
                if kept {
                    return Ok(self.catalog.set_removing(session_id, Removing::No)?);
                }
                return self.remove(session, history);
            }
            // The mark must outlive this, or the transcript would stay.
            (Removing::Deleted, None) => {
                claim.start_changing();
                return self.remove_audio(session_id);
            }
            // Only history can say whether it was cleared.
            (Removing::Cleared, None) => return Ok(()),
        }
        if session.is_erasing_yours
            && let Some((history, save)) = history
        {
            claim.start_changing();
            return self.finish_erasing(session_id, history, save);
        }
        if session.state == State::Recording {
            // Its end couldn't be saved.
            claim.start_changing();
            return self.interrupt(
                session_id,
                session.started_at_ms,
                session.retention,
                Duration::ZERO,
            );
        }
        if session.is_erasing_yours {
            // The mark must outlive this, or your words would stay.
            claim.start_changing();
            return self.erase_your_audio(session_id, &self.catalog.erasing_yours(session_id)?);
        }
        if due {
            claim.start_changing();
            if session.state == State::Interrupted || session.is_blank {
                return self.forget(session_id);
            }
            self.remove_audio(session_id)?;
        } else if session.state == State::Ended
            && !is_final(session)
            && !session.is_unpublished
            && let Some((history, _)) = history
            && is_missing(session, history.transcript_paths()?.contains(&session.path))
        {
            // Nobody sees its deadline while it shows as missing.
            claim.start_changing();
            return self.finalize(session);
        }
        if session.is_unpublished
            && let Some((history, save)) = history
        {
            claim.start_changing();
            return self.publish(session, history, save);
        }
        Ok(())
    }

    pub fn editable_at(&self, path: &Path) -> Result<Option<String>, SessionError> {
        let Some(session_id) = SessionId::of(path) else {
            return Ok(None);
        };
        let is_its = self.catalog.get(&session_id)?.is_some_and(|session| {
            session.path == path
                && session.state == State::Ended
                && session.removing == Removing::No
        });
        Ok((is_its && self.catalog.has_document(&session_id)?).then_some(session_id.0))
    }

    pub fn transcript(&self, session_id: &str) -> Result<SessionTranscript, SessionError> {
        let (session, document) = self.ended_document(session_id)?;
        let erased = self.catalog.erasing_yours(&session.id)?;
        Ok(SessionTranscript {
            is_changed_outside: self.is_changed_outside(&session, &document)?,
            final_pass: self.final_pass(&session),
            session_id: session.id.0,
            started_at_ms: session.started_at_ms,
            duration_ms: session.duration_ms,
            document: match erased.is_empty() {
                true => document,
                false => document.without_yours_in(&erased),
            },
        })
    }

    /// Names a speaker, then writes the transcript's file and entry again. When
    /// that write fails, the name stands and the sweep tries the write again.
    pub fn rename_speaker(
        self: &Arc<Self>,
        session_id: &str,
        speaker: u32,
        speaker_name: &str,
        history: &Store,
        save: SaveHistory,
    ) -> Result<SessionTranscript, SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::InvalidId)?;
        let _claim = self.claim_when_free(&session_id)?;
        let (session, mut document) = self.published_document(&session_id, history, save)?;
        document.rename_speaker(speaker, speaker_name)?;
        self.catalog.change(&session_id, &document)?;
        if let Err(error) = self.publish(&session, history, save) {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "a changed transcript waits to be written");
        }
        self.transcript(&session_id.0)
    }

    /// An ended session's transcript, after any waiting text went out. Fails
    /// when someone else changed the file, because the next text would write
    /// over theirs.
    fn published_document(
        &self,
        session_id: &SessionId,
        history: &Store,
        save: SaveHistory,
    ) -> Result<(Session, Document), SessionError> {
        self.without_erased_words(self.ended(session_id)?, history, save)?;
        let (session, document) = self.ended_document(&session_id.0)?;
        if self.is_changed_outside(&session, &document)? {
            return Err(SessionError::FileChanged);
        }
        if !session.is_unpublished {
            return Ok((session, document));
        }
        // Its last text must be out first, or the file would seem to be
        // someone else's.
        self.publish(&session, history, save)?;
        let (session, document) = self.ended_document(&session_id.0)?;
        if self.is_changed_outside(&session, &document)? {
            return Err(SessionError::FileChanged);
        }
        Ok((session, document))
    }

    /// The session whose final pass is next. `None` while a session records or
    /// is being finished, because that needs the machine.
    pub fn waiting(&self) -> Result<Option<String>, SessionError> {
        if self.is_taken() {
            return Ok(None);
        }
        Ok(self.catalog.waiting()?.map(|id| id.0))
    }

    /// Transcribes a waiting session's whole recording again. The better
    /// transcript replaces the live one and keeps every name the person gave.
    /// `proceed` runs after each part and can hold the pass there. When it
    /// returns `false`, the pass stops and waits for another turn. Returns
    /// `false` when other work called it off.
    pub fn improve(
        self: &Arc<Self>,
        session_id: &str,
        decoder: &Decoder,
        history: &Store,
        save: SaveHistory,
        mut proceed: impl FnMut(&CancelToken) -> bool,
    ) -> Result<bool, SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::InvalidId)?;
        let language = self.language_of(&session_id)?;
        self.improve_by(&session_id, history, save, |audio, cancel| {
            // Asked before the models load, since loading them takes a while.
            if !proceed(cancel) {
                return Err(SessionError::CalledOff);
            }
            whole::transcribe(audio, decoder, &language, cancel, || proceed(cancel))
        })
    }

    fn improve_by(
        self: &Arc<Self>,
        session_id: &SessionId,
        history: &Store,
        save: SaveHistory,
        hear: impl FnOnce(&AudioFile, &CancelToken) -> Result<Heard, SessionError>,
    ) -> Result<bool, SessionError> {
        let cancel = CancelToken::new();
        self.works().improving = Some(Improving {
            session_id: session_id.clone(),
            cancel: cancel.clone(),
        });
        let _improving = EndsImproving(self);
        let improved = self.improve_waiting(session_id, history, save, &cancel, hear);
        let is_called_off = cancel.is_cancelled()
            || matches!(improved, Err(SessionError::CalledOff | SessionError::Busy));
        match improved {
            Ok(()) => Ok(true),
            Err(_) if is_called_off => {
                tracing::info!(session = session_id.0, "a final pass was called off");
                Ok(false)
            }
            Err(error) => {
                self.catalog.pass_failed(session_id)?;
                self.tell_change(Some(session_id));
                Err(error)
            }
        }
    }

    fn improve_waiting(
        self: &Arc<Self>,
        session_id: &SessionId,
        history: &Store,
        save: SaveHistory,
        cancel: &CancelToken,
        hear: impl FnOnce(&AudioFile, &CancelToken) -> Result<Heard, SessionError>,
    ) -> Result<(), SessionError> {
        {
            let _claim = self.claim_for_pass(session_id, cancel)?;
            if self.pass_target(session_id, history)?.is_none() {
                return Ok(());
            }
        }
        let audio = AudioFile::open(&self.audio_path(session_id), &self.at_rest)?;
        let unsaved = finish::unsaved_spans(&audio)?;
        // An engine that panics fails this session's pass, and no other.
        let heard = panic::catch_unwind(AssertUnwindSafe(|| hear(&audio, cancel)))
            .map_err(|_| SessionError::Panicked)??;
        drop(audio);

        let _claim = self.claim_for_pass(session_id, cancel)?;
        let Some((mut session, mut document)) = self.pass_target(session_id, history)? else {
            return Ok(());
        };
        let (pass, due) = after_pass(&heard, session.retention);
        // A pass that heard nothing doesn't outdo a transcript with words.
        if heard.is_empty() {
            return match session.is_blank {
                true => self.remove_marked(&session, history),
                false => self.finalize(&session),
            };
        }
        if session.is_unpublished {
            self.publish(&session, history, save)?;
            match self.pass_target(session_id, history)? {
                Some(target) => (session, document) = target,
                None => return Ok(()),
            }
        }
        let improved = carry::carried(&document, &heard, &unsaved);
        if cancel.is_cancelled() {
            return Err(SessionError::CalledOff);
        }
        // Looked at again, because carrying takes a while in a long call.
        if !session.is_blank && transcript_file::is_gone(&session.path) {
            return self.finalize(&session);
        }
        let holds = document.text();
        self.catalog.end(
            session_id,
            &Ended {
                duration_ms: session.duration_ms,
                text: &improved.text(),
                due_at_ms: due,
                pass,
                file: FinalFile::Waits {
                    holds: Some(&holds),
                },
                ended_at_ms: None,
                is_undecided: false,
            },
            &improved,
        )?;
        self.expire_final(session_id, pass, session.retention);
        // After a failure, the sweep publishes it.
        if let Err(error) = self.publish(&session, history, save) {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "an improved transcript waits to be written");
        }
        Ok(())
    }

    /// The session a pass may write to, and its transcript. When the file is
    /// gone or someone else changed it, the transcript stays as it is and
    /// becomes final.
    fn pass_target(
        &self,
        session_id: &SessionId,
        history: &Store,
    ) -> Result<Option<(Session, Document)>, SessionError> {
        let Some(session) = self.catalog.get(session_id)?.filter(is_waiting) else {
            return Ok(None);
        };
        let document = match self.catalog.document(session_id)? {
            Some(document) => document,
            None if session.is_blank => Document::default(),
            None => return Err(SessionError::Missing),
        };
        let is_gone = !session.is_unpublished
            && is_missing(
                &session,
                history.transcript_paths()?.contains(&session.path),
            );
        if is_gone || self.is_changed_outside(&session, &document)? {
            self.finalize(&session)?;
            return Ok(None);
        }
        Ok(Some((session, document)))
    }

    /// Makes the transcript as it stands the final one.
    fn finalize(&self, session: &Session) -> Result<(), SessionError> {
        self.catalog
            .set_final(&session.id, due_after(now_ms(), session.retention))?;
        self.expire_final(&session.id, Pass::Done, session.retention);
        Ok(())
    }

    /// The language the session was recorded under, whatever the setting is now.
    pub fn language(&self, session_id: &str) -> Result<Language, SessionError> {
        self.recorded_language(&SessionId::parse(session_id).ok_or(SessionError::InvalidId)?)
    }

    fn language_of(&self, session_id: &SessionId) -> Result<SessionLanguage, SessionError> {
        self.recorded_language(session_id).map(SessionLanguage::new)
    }

    fn recorded_language(&self, session_id: &SessionId) -> Result<Language, SessionError> {
        let session = self.catalog.get(session_id)?;
        Ok(session.map_or(Language::Automatic, |session| language_in(&session)))
    }

    fn is_improving(&self, session_id: &SessionId) -> bool {
        self.works()
            .improving
            .as_ref()
            .is_some_and(|improving| improving.session_id == *session_id)
    }

    /// Notes that `session` is owed a note on `entry`, until
    /// [`Self::forget_note`]. Returns `false` when the session is gone.
    pub fn owe_note(
        &self,
        session: &str,
        entry: u64,
        call: Option<&str>,
    ) -> Result<bool, SessionError> {
        let session_id = SessionId::parse(session).ok_or(SessionError::InvalidId)?;
        Ok(self.catalog.owe_note(&session_id, entry, call)?)
    }

    /// The owed notes nobody tried to write yet, the oldest session first. One
    /// whose transcript has no entry or no file waits until it has both again.
    pub fn owed_notes(&self, history: &Store) -> Result<Vec<OwedNote>, SessionError> {
        self.forget_old_notes()?;
        let owed = self.catalog.owed_notes()?;
        if owed.is_empty() {
            return Ok(Vec::new());
        }
        let entries = history.entries_by_transcript()?;
        Ok(owed
            .into_iter()
            .filter_map(|(path, note)| {
                transcript_file::open(&path).ok()?;
                let entry = *entries.get(&path)?;
                Some(OwedNote { entry, ..note })
            })
            .collect())
    }

    /// The history entry an owed note goes on. Fails with
    /// [`SessionError::Busy`] until its file has the session's final text, and
    /// with [`SessionError::Missing`] when no note is owed.
    pub fn note_entry(&self, session: &str, history: &Store) -> Result<u64, SessionError> {
        let session_id = SessionId::parse(session).ok_or(SessionError::InvalidId)?;
        self.forget_old_notes()?;
        if !self.catalog.note_pending(&session_id)? {
            return Err(SessionError::Missing);
        }
        let session = self.ended(&session_id)?;
        if !has_final_text(&session) || self.works().unnoted.contains_key(&session_id) {
            return Err(SessionError::Busy);
        }
        // Its text can come back, by hand or through `restore`.
        if transcript_file::open(&session.path).is_err() {
            return Err(SessionError::Busy);
        }
        // By its file, since a new history gives the numbers out again.
        history
            .entry_at(&session.path)?
            .ok_or(SessionError::Missing)
    }

    /// Whether the session's file has the text that stays unless somebody
    /// changes it. One that was cut short has it until somebody finishes it, and
    /// so has one that is forgotten.
    pub fn has_settled_text(&self, session: &str) -> Result<bool, SessionError> {
        let session_id = SessionId::parse(session).ok_or(SessionError::InvalidId)?;
        let is_under_way = {
            let works = self.works();
            if works.unnoted.contains_key(&session_id) {
                return Ok(false);
            }
            works.under_way.contains_key(&session_id)
        };
        let session = self.catalog.get(&session_id)?;
        Ok(session.is_none_or(|session| match session.state {
            State::Ended => has_final_text(&session),
            State::Interrupted => !is_under_way && !session.is_erasing_yours,
            State::Recording => false,
        }))
    }

    /// Notes that writing the note failed. The note stays owed, for the person
    /// to try again.
    pub fn note_tried(&self, session: &str) -> Result<(), SessionError> {
        let session_id = SessionId::parse(session).ok_or(SessionError::InvalidId)?;
        Ok(self.catalog.note_tried(&session_id)?)
    }

    #[cfg(any(test, feature = "test-util"))]
    pub fn make_final_for_tests(&self, session: &str) -> Result<(), SessionError> {
        let session_id = SessionId::parse(session).ok_or(SessionError::InvalidId)?;
        Ok(self.catalog.set_final(&session_id, None)?)
    }

    pub fn forget_note(&self, session: &str) -> Result<(), SessionError> {
        let session_id = SessionId::parse(session).ok_or(SessionError::InvalidId)?;
        Ok(self.catalog.forget_note(&session_id)?)
    }

    /// So no old call is sent by itself, such as after a long time with the Mac
    /// off.
    fn forget_old_notes(&self) -> Result<(), SessionError> {
        let limit = now_ms().saturating_sub(NOTE_MS);
        Ok(self.catalog.forget_notes_ended_before(limit)?)
    }

    /// Forgets the note of every session.
    pub fn forget_notes(&self) -> Result<(), SessionError> {
        Ok(self.catalog.forget_notes()?)
    }

    pub fn retry_pass(self: &Arc<Self>, session_id: &str) -> Result<(), SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::InvalidId)?;
        let _claim = self.claim_when_free(&session_id)?;
        let session = self.ended(&session_id)?;
        if !session.has_audio {
            return Err(SessionError::AudioGone);
        }
        Ok(self
            .catalog
            .retry_pass(&session_id, unfinished_due(now_ms(), session.retention))?)
    }

    /// Calls off the final pass under way. It starts over later.
    pub fn stop_improving(&self) {
        if let Some(improving) = &self.works().improving {
            improving.cancel.cancel();
        }
    }

    /// Whether a session records or is being finished.
    pub fn is_taken(&self) -> bool {
        self.works().is_taken()
    }

    fn final_pass(&self, session: &Session) -> FinalPass {
        let works = self.works();
        let running = works
            .improving
            .as_ref()
            .filter(|improving| improving.session_id == session.id);
        match (session.pass, running) {
            (Pass::Done, _) => FinalPass::Done,
            (Pass::Failed, _) => FinalPass::Failed,
            (Pass::Waiting, Some(_)) => FinalPass::Running,
            (Pass::Waiting, None) => FinalPass::Waiting,
        }
    }

    fn ended(&self, session_id: &SessionId) -> Result<Session, SessionError> {
        self.catalog
            .get(session_id)?
            .filter(|session| session.state == State::Ended && session.removing == Removing::No)
            .ok_or(SessionError::Missing)
    }

    fn ended_document(&self, session_id: &str) -> Result<(Session, Document), SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::InvalidId)?;
        let session = self.ended(&session_id)?;
        let document = self
            .catalog
            .document(&session_id)?
            .ok_or(SessionError::Missing)?;
        Ok((session, document))
    }

    /// Puts back what is missing of a session: its transcript, its entry, or
    /// both. A file that is there keeps what it says.
    pub fn restore(
        self: &Arc<Self>,
        session_id: &str,
        history: &Store,
        save: SaveHistory,
    ) -> Result<(), SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::InvalidId)?;
        let _claim = self.claim(&session_id, Work::Changing)?;
        let session = self
            .catalog
            .get(&session_id)?
            .filter(|session| session.removing == Removing::No)
            .ok_or(SessionError::Missing)?;
        let has_entry = history.transcript_paths()?.contains(&session.path);
        if session.state != State::Ended || !is_missing(&session, has_entry) {
            return Err(SessionError::NotMissing);
        }
        let session = self.without_erased_words(session, history, save)?;
        let text = if transcript_file::is_gone(&session.path) {
            self.catalog
                .text(&session_id)?
                .ok_or(SessionError::Missing)?
        } else {
            transcript_file::read_whole(&session.path)?
        };
        // Noted before any file is written, so a sweep can finish it.
        self.catalog.set_unpublished(&session_id, &text)?;
        self.publish(&session, history, save)
    }

    /// Writes a session's saved text to its file and its entry. When history is
    /// full, or is off and has no entry, the file goes with the unsaved
    /// transcripts. Every step can run again, and the row changes last.
    fn publish(
        &self,
        session: &Session,
        history: &Store,
        save: SaveHistory,
    ) -> Result<(), SessionError> {
        let text = self
            .catalog
            .text(&session.id)?
            .ok_or(SessionError::Missing)?;
        self.folders.check()?;
        let [saved, unsaved] = self.transcripts_of(&session.id);
        let had_words = self
            .catalog
            .replaces(&session.id)?
            .is_some_and(|text| !text.trim().is_empty());
        if had_words && transcript_file::is_gone(&saved) && transcript_file::is_gone(&unsaved) {
            // Whoever removed the file gets it back only through `restore`.
            self.catalog
                .published(&session.id, session.keeping, &session.path)?;
            return Ok(());
        }
        let text = match self.written_by_others(session, &text)? {
            Some(theirs) => {
                self.catalog.set_unpublished(&session.id, &theirs)?;
                theirs
            }
            None => text,
        };
        let has_entry = history.transcript_paths()?.contains(&saved);
        let mut keeping = Keeping::Unsaved;
        if session.keeping == Keeping::History && (has_entry || save == SaveHistory::On) {
            transcript_file::replace(&saved, text.as_bytes())?;
            match history.publish_transcript(&saved, session.started_at_ms, session.duration_ms) {
                Ok(()) => keeping = Keeping::History,
                Err(HistoryError::Full) => {}
                Err(error) => return Err(error.into()),
            }
        }
        let (path, other) = match keeping {
            Keeping::History => (saved, unsaved),
            Keeping::Unsaved | Keeping::Output => {
                transcript_file::replace(&unsaved, text.as_bytes())?;
                (unsaved, saved)
            }
        };
        transcript_file::unlink(&other)?;
        self.catalog.published(&session.id, keeping, &path)?;
        Ok(())
    }

    /// What someone else wrote into the transcript's file, which must stay.
    /// `None` when the file has only what Aria wrote.
    fn written_by_others(
        &self,
        session: &Session,
        text: &str,
    ) -> Result<Option<String>, SessionError> {
        if session.keeping == Keeping::Output {
            return Ok(None);
        }
        let there = match transcript_file::read_whole(&session.path) {
            Ok(there) => there,
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        let is_ours = there == text
            || there.trim().is_empty()
            || self.catalog.replaces(&session.id)?.as_deref() == Some(there.as_str());
        Ok((!is_ours).then_some(there))
    }

    /// Whether the transcript's file, or the saved copy of its text, says
    /// something Aria didn't write.
    fn is_changed_outside(
        &self,
        session: &Session,
        document: &Document,
    ) -> Result<bool, SessionError> {
        let ours = document.text();
        if self.catalog.text(&session.id)?.as_deref() != Some(ours.as_str()) {
            return Ok(true);
        }
        // Its file still waits for the text. `publish` checks the file before
        // it writes.
        if session.is_unpublished {
            return Ok(false);
        }
        match transcript_file::read_whole(&session.path) {
            Ok(text) => Ok(text != ours),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(error) if error.kind() == io::ErrorKind::InvalidData => Ok(true),
            Err(error) => Err(error.into()),
        }
    }

    /// Where Aria may put a session's transcript: with the ones history names,
    /// or with the unsaved ones. The ID's tag never repeats, so a file at
    /// either place is the session's.
    fn transcripts_of(&self, session_id: &SessionId) -> [PathBuf; 2] {
        self.folders.files_of(&session_id.0)
    }

    /// Deletes a session, its audio, its transcript and its entry. One
    /// already gone counts as deleted.
    pub fn delete(self: &Arc<Self>, session_id: &str, history: &Store) -> Result<(), SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::InvalidId)?;
        let damaged = self.remove_damaged_copy();
        if !self.delete_by_id(&session_id, history, None)? {
            // Its audio expired meanwhile, and its transcript stayed.
            let [saved, unsaved] = self.transcripts_of(&session_id);
            history.delete_transcript(&saved)?;
            transcript_file::unlink(&unsaved)?;
        }
        damaged
    }

    /// The catalog that couldn't be read can still have the words of any
    /// transcript.
    fn remove_damaged_copy(&self) -> Result<(), SessionError> {
        transcript_file::unlink(&self.directory.join(DAMAGED_CATALOG))?;
        Ok(())
    }

    /// Returns whether there was a session to delete.
    fn delete_by_id(
        self: &Arc<Self>,
        session_id: &SessionId,
        history: &Store,
        copied: Option<&CopiedText>,
    ) -> Result<bool, SessionError> {
        let _claim = self.claim_from_finish(session_id)?;
        self.end_pass(session_id);
        let Some(session) = self.catalog.get(session_id)? else {
            return Ok(false);
        };
        if let Some(copied) = copied
            && !self.has_text(&session, *copied)?
        {
            return Err(SessionError::CopyOutdated);
        }
        self.remove_marked(&session, history).map(|()| true)
    }

    /// Whether `copied` is the session's newest text, also while that waits to
    /// be written.
    fn has_text(&self, session: &Session, copied: CopiedText) -> Result<bool, SessionError> {
        if !session.is_unpublished
            && let Some(is_there) = copied.is_at(&session.path)?
        {
            return Ok(is_there);
        }
        let text = self.catalog.text(&session.id)?;
        Ok(text.is_none_or(|text| copied.is(text.as_bytes())))
    }

    fn remove_marked(&self, session: &Session, history: &Store) -> Result<(), SessionError> {
        self.catalog.set_removing(&session.id, Removing::Deleted)?;
        match self.remove(session, history) {
            Err(SessionError::History(HistoryError::Busy)) => {
                self.catalog.set_removing(&session.id, Removing::No)?;
                Err(SessionError::Busy)
            }
            removed => removed,
        }
    }

    /// Deletes the session whose transcript is at `path`, even when the file is
    /// gone. Returns whether there was one. With `copied`, it fails with
    /// [`SessionError::CopyOutdated`] once the session has another text.
    pub fn delete_at(
        self: &Arc<Self>,
        path: &Path,
        history: &Store,
        copied: Option<&CopiedText>,
    ) -> Result<bool, SessionError> {
        let Some(session_id) = SessionId::of(path) else {
            return Ok(false);
        };
        let damaged = self.remove_damaged_copy();
        let is_its = self.catalog.get(&session_id)?.is_some_and(|session| {
            // While its text goes out, it can be at either place.
            session.path == path
                || (session.is_unpublished
                    && self
                        .transcripts_of(&session_id)
                        .iter()
                        .any(|own| own == path))
        });
        let had_session = is_its && self.delete_by_id(&session_id, history, copied)?;
        damaged.map(|()| had_session)
    }

    /// Clears history, and each session of it, also one whose entry is already
    /// gone. Fails while a session records. It waits for other work under way,
    /// and nothing but a recording may begin until it is done.
    pub fn clear(
        &self,
        section: Option<HistorySection>,
        history: &Store,
    ) -> Result<ClearHistoryResult, SessionError> {
        let _clearing = self.start_clearing()?;
        // A session claims itself before its entry ends, so one that began
        // since is either not listed or still claimed.
        let entries = history.ended_transcript_paths()?;
        if self.works().is_recording() {
            return Err(SessionError::Busy);
        }
        let clears_sessions =
            section.is_none_or(|section| section == HistorySection::SystemTranscription);
        let mut marked: Vec<Session> = self.catalog.all()?;
        // Read after the sessions, so one that began in between isn't taken
        // for one without an entry.
        let listed = history.transcript_paths()?;
        marked.retain(|session| {
            session.keeping == Keeping::History
                && (entries.contains(&session.path)
                    || (clears_sessions && !listed.contains(&session.path)))
        });
        let session_ids: Vec<_> = marked.iter().map(|session| session.id.clone()).collect();
        self.catalog
            .set_all_removing(&session_ids, Removing::Cleared)?;
        let cleared = match history.clear_listed(section, &entries) {
            Ok(cleared) => cleared,
            Err(error) => {
                self.catalog.set_all_removing(&session_ids, Removing::No)?;
                return Err(error.into());
            }
        };
        // History removes the files, or keeps its own record of those it
        // can't remove yet. An entry it couldn't clear keeps its session.
        let left = history.transcript_paths()?;
        let (kept, gone): (Vec<_>, Vec<_>) = marked
            .into_iter()
            .partition(|session| left.contains(&session.path));
        for session in &gone {
            if !entries.contains(&session.path) {
                self.remove(session, history)?;
            } else if session.has_audio {
                self.remove_audio_file(&session.id)?;
            }
        }
        let names_of = |sessions: Vec<Session>| -> Vec<SessionId> {
            sessions.into_iter().map(|session| session.id).collect()
        };
        self.catalog.delete_all(&names_of(gone))?;
        self.catalog
            .set_all_removing(&names_of(kept), Removing::No)?;
        if clears_sessions {
            self.remove_damaged_copy()?;
        }
        Ok(cleared)
    }

    /// Removes a session marked as removing. Its row goes last, so a crash
    /// anywhere leaves the mark for the next sweep.
    fn remove(&self, session: &Session, history: &Store) -> Result<(), SessionError> {
        let [saved, unsaved] = self.transcripts_of(&session.id);
        history.delete_transcript(&saved)?;
        let removal = transcript_file::unlink(&unsaved)?;
        self.remove_audio_file(&session.id)?;
        if session.keeping == Keeping::Unsaved && removal == transcript_file::Removal::Unavailable {
            self.catalog.audio_gone(&session.id)?;
        } else {
            self.catalog.delete(&session.id)?;
        }
        self.works().failed.remove(&session.id);
        Ok(())
    }

    /// Drops a session that needs nothing more, leaving its transcript.
    fn forget(&self, session_id: &SessionId) -> Result<(), SessionError> {
        self.remove_audio_file(session_id)?;
        self.catalog.delete(session_id)?;
        Ok(())
    }

    /// Deletes the audio when the person keeps it only until the final text.
    /// The sweep tries again after a failure.
    fn expire_final(&self, session_id: &SessionId, pass: Pass, retention: AudioRetention) {
        if pass == Pass::Done
            && retention == AudioRetention::UntilFinal
            && let Err(error) = self.remove_audio(session_id)
        {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "a session's audio waits to be deleted");
        }
    }

    fn remove_audio(&self, session_id: &SessionId) -> Result<(), SessionError> {
        self.remove_audio_file(session_id)?;
        self.catalog.audio_gone(session_id)?;
        Ok(())
    }

    fn remove_audio_file(&self, session_id: &SessionId) -> io::Result<()> {
        let audio = self.audio_path(session_id);
        transcript_file::unlink(&journal_of(&audio))?;
        transcript_file::unlink(&audio)?;
        Ok(())
    }

    fn audio_path(&self, session_id: &SessionId) -> PathBuf {
        self.directory
            .join(format!("{}{AUDIO_SUFFIX}", session_id.0))
    }

    /// Takes an interrupted session to finish. One finishes at a time, and
    /// never while another records.
    pub fn start_finishing(self: &Arc<Self>, session_id: &str) -> Result<Finishing, SessionError> {
        let session_id = SessionId::parse(session_id).ok_or(SessionError::InvalidId)?;
        let cancel = CancelToken::new();
        {
            let mut works = self.works();
            if works.is_clearing || works.under_way.contains_key(&session_id) || works.is_taken() {
                return Err(SessionError::Busy);
            }
            let work = Work::Finishing(cancel.clone());
            works.under_way.insert(session_id.clone(), work);
        }
        // Read under the claim, so a delete can't take it in between.
        let claim = Claim {
            folder: Arc::clone(self),
            session_id,
        };
        let session = self
            .catalog
            .get(&claim.session_id)?
            .filter(|session| session.removing == Removing::No)
            .ok_or(SessionError::Missing)?;
        if session.state != State::Interrupted || !session.has_audio {
            return Err(SessionError::NotInterrupted);
        }
        // Its audio can still have words the person took back. `Busy` asks for
        // another try, so an erasure that can't be done says why instead.
        if session.is_erasing_yours {
            let erased = self.catalog.erasing_yours(&claim.session_id)?;
            self.erase_your_audio(&claim.session_id, &erased)?;
            self.live_text(&session.path)?;
            return Err(SessionError::Busy);
        }
        self.works().failed.remove(&claim.session_id);
        Ok(Finishing { claim, cancel })
    }

    /// Asks the session being finished to give up. It stays interrupted.
    pub fn stop_finishing(&self) {
        self.works().stop_finishing();
    }

    fn claim(self: &Arc<Self>, session_id: &SessionId, work: Work) -> Result<Claim, SessionError> {
        self.claim_under(self.works(), session_id, work)
    }

    /// Whoever waited for the session claims it under the lock the wait ended
    /// with, so nobody takes it in between.
    fn claim_under(
        self: &Arc<Self>,
        mut works: MutexGuard<'_, Works>,
        session_id: &SessionId,
        work: Work,
    ) -> Result<Claim, SessionError> {
        let is_held = works.is_clearing && !matches!(work, Work::Recording);
        if is_held || works.under_way.contains_key(session_id) {
            return Err(SessionError::Busy);
        }
        works.under_way.insert(session_id.clone(), work);
        Ok(Claim {
            folder: Arc::clone(self),
            session_id: session_id.clone(),
        })
    }

    fn claim_when_free(self: &Arc<Self>, session_id: &SessionId) -> Result<Claim, SessionError> {
        let works = self.wait_while(|works| works.is_changing(session_id) && !works.is_clearing);
        self.claim_under(works, session_id, Work::Changing)
    }

    /// Claims a session for the pass that `cancel` calls off. Cancelling must
    /// end the wait here, because whoever cancels can hold the session until
    /// the pass ends.
    fn claim_for_pass(
        self: &Arc<Self>,
        session_id: &SessionId,
        cancel: &CancelToken,
    ) -> Result<Claim, SessionError> {
        let works = self.wait_while(|works| {
            works.is_changing(session_id) && !works.is_clearing && !cancel.is_cancelled()
        });
        if cancel.is_cancelled() {
            return Err(SessionError::CalledOff);
        }
        self.claim_under(works, session_id, Work::Changing)
    }

    /// Calls off a session's final pass and waits until it ended. The caller
    /// must hold the session's claim.
    fn end_pass(&self, session_id: &SessionId) {
        drop(self.wait_while(|works| match &works.improving {
            Some(improving) if improving.session_id == *session_id => {
                // It can wait for this claim.
                improving.cancel.cancel();
                self.ended.notify_all();
                true
            }
            _ => false,
        }));
    }

    /// Calls off a session's finish, waits until it ended, and claims the
    /// session.
    fn claim_from_finish(self: &Arc<Self>, session_id: &SessionId) -> Result<Claim, SessionError> {
        let works = self.wait_while(|works| {
            // Looked at each time, since one can begin during the wait.
            if let Some(Work::Finishing(cancel)) = works.under_way.get(session_id) {
                cancel.cancel();
            }
            if let Some(improving) = &works.improving
                && improving.session_id == *session_id
            {
                improving.cancel.cancel();
            }
            works.is_clearing
                || matches!(
                    works.under_way.get(session_id),
                    Some(Work::Finishing(_) | Work::Checking | Work::Changing)
                )
        });
        self.claim_under(works, session_id, Work::Changing)
    }

    /// Holds off new work, except a recording, and waits for what is under way.
    fn start_clearing(&self) -> Result<Clearing<'_>, SessionError> {
        let mut works = self.works();
        if works.is_clearing || works.is_recording() {
            return Err(SessionError::Busy);
        }
        works.is_clearing = true;
        works.stop_finishing();
        if let Some(improving) = &works.improving {
            improving.cancel.cancel();
        }
        drop(works);
        let clearing = Clearing(self);
        // A pass reads its audio without a claim.
        drop(self.wait_while(|works| {
            let mut under_way = works.under_way.values();
            works.improving.is_some() || under_way.any(|work| !matches!(work, Work::Recording))
        }));
        Ok(clearing)
    }

    fn wait_while(&self, is_waiting: impl Fn(&Works) -> bool) -> MutexGuard<'_, Works> {
        self.ended
            .wait_while(self.works(), |works| is_waiting(works))
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn works(&self) -> MutexGuard<'_, Works> {
        self.works.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

impl Works {
    fn is_changing(&self, session_id: &SessionId) -> bool {
        matches!(
            self.under_way.get(session_id),
            Some(Work::Checking | Work::Changing)
        )
    }

    fn is_recording(&self) -> bool {
        self.under_way
            .values()
            .any(|work| matches!(work, Work::Recording))
    }

    fn is_taken(&self) -> bool {
        self.under_way
            .values()
            .any(|work| matches!(work, Work::Recording | Work::Finishing(_)))
    }

    fn stop_finishing(&self) {
        for work in self.under_way.values() {
            if let Work::Finishing(cancel) = work {
                cancel.cancel();
            }
        }
    }
}

struct EndsImproving<'a>(&'a SessionsFolder);

impl Drop for EndsImproving<'_> {
    fn drop(&mut self) {
        self.0.works().improving = None;
        self.0.ended.notify_all();
    }
}

fn is_waiting(session: &Session) -> bool {
    session.state == State::Ended
        && session.pass == Pass::Waiting
        && session.has_audio
        && session.removing == Removing::No
        && !session.is_erasing_yours
}

struct Clearing<'a>(&'a SessionsFolder);

impl Drop for Clearing<'_> {
    fn drop(&mut self) {
        self.0.works().is_clearing = false;
        self.0.ended.notify_all();
        self.0.tell_change(None);
    }
}

#[derive(Clone, Debug)]
pub enum SessionEnd {
    /// The transcript at this path has everything heard, as these lines.
    Whole(PathBuf, Vec<HeardLine>),
    /// Everything was decoded, and nobody spoke.
    Wordless,
    /// Nothing was written, and words were dropped that may be real. The final
    /// pass decides whether anybody spoke.
    Undecided,
    /// A failure, or a quit, came before the last words, or the transcript
    /// is gone.
    CutShort,
}

/// A running session's saved audio. Dropped without an end, it counts as cut
/// short.
pub struct RecordedSession {
    claim: Claim,
    keeping: Keeping,
    retention: AudioRetention,
    file: Option<AudioFile>,
    keeper: Option<AudioKeeper>,
    live: Arc<LiveTranscript>,
    has_ended: bool,
    length: RecordedLength,
    history: Option<Arc<Store>>,
}

impl RecordedSession {
    pub fn id(&self) -> &str {
        &self.claim.session_id.0
    }

    /// `history` must have the session's entry.
    pub fn set_history(&mut self, history: Arc<Store>) {
        self.history = Some(history);
    }

    /// Saves what `recording` holds and will hear. Returns `None` when the
    /// audio can't be saved, and the session goes on with its text only.
    pub fn record(
        &mut self,
        capture: &SystemAudioCapture,
        recording: &mut RecordingReader,
    ) -> Option<SavingWatch> {
        self.length = capture.length();
        let file = self.file.take()?;
        let Claim { folder, session_id } = &self.claim;
        let note = {
            let (folder, session_id, live) = (
                Arc::clone(folder),
                session_id.clone(),
                Arc::clone(&self.live),
            );
            move |erased: &[Range<u64>]| {
                folder
                    .catalog
                    .start_erasing_yours(&session_id, erased, live.lost_words())
                    .map(drop)
            }
        };
        let window = recording.fork_window();
        let keeper = AudioKeeper::spawn(file, &folder.directory, window, capture.gaps(), note)
            .inspect_err(|error| {
                tracing::warn!(%error, "a session's audio can't be saved");
            })
            .ok()?;
        let watch = keeper.watch();
        self.keeper = Some(keeper);
        Some(watch)
    }

    /// Your side of the recording, to add and to erase while it runs. `None`
    /// when no audio is saved.
    pub fn yours(&self) -> Option<YourAudio> {
        let keeper = self.keeper.as_ref()?;
        Some(keeper.yours(Arc::clone(&self.live)))
    }

    /// Saves the last audio and how the session ended. Capture and the
    /// session's history entry must have ended before. When the disk takes
    /// longer than [`SETTLE`], this returns, and a thread of its own keeps the
    /// session claimed until all is saved.
    pub fn end(mut self, end: SessionEnd) {
        let (settled, settling) = mpsc::channel::<()>();
        let saving = thread::Builder::new()
            .name("aria-session-end".into())
            .spawn(move || {
                self.finish(&end);
                drop(self);
                drop(settled);
            });
        if let Err(error) = saving {
            tracing::warn!(%error, "a session's end is saved as cut short");
            return;
        }
        if settling.recv_timeout(SETTLE) == Err(mpsc::RecvTimeoutError::Timeout) {
            tracing::warn!("the disk is slow to save a session's end");
        }
    }

    fn finish(&mut self, end: &SessionEnd) {
        if std::mem::replace(&mut self.has_ended, true) {
            return;
        }
        self.file = None;
        let last = self.keeper.take().map(AudioKeeper::finish);
        if let Some(last) = &last
            && !last.unerased.is_empty()
        {
            self.note_erased(&last.unerased, SETTLE);
        }
        let Claim { folder, session_id } = &self.claim;
        if last.is_some_and(|last| last.is_whole)
            && let Err(error) = self.note_whole()
        {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "a recording could not be closed");
        }
        // A failure here leaves the row as recording, and the next sweep takes
        // the session as cut short.
        if let Err(error) = self.save(end) {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "a session's end could not be saved");
            let interrupted =
                folder.interrupt(session_id, now_ms(), self.retention, self.length.get());
            if let Err(error) = interrupted {
                tracing::warn!(session = session_id.0, error = %error_chain(&error), "a session waits to be recovered");
            }
        }
        if let Some(history) = &self.history
            && let Err(error) = folder.settle(session_id, history)
        {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "an ended session waits to be settled");
        }
    }

    /// Keeps the session until the catalog knows what must be erased. Nothing
    /// else does, and the final pass would write it. On a disk that stays full
    /// for as long as `most`, the audio goes, which needs no space and can make
    /// enough for the note.
    fn note_erased(&self, spans: &[Range<u64>], most: Duration) {
        let Claim { folder, session_id } = &self.claim;
        let unnoted = Unnoted {
            spans: spans.to_vec(),
            takes_words: self.live.lost_words(),
        };
        let note = || {
            folder
                .catalog
                .start_erasing_yours(session_id, spans, unnoted.takes_words)
                .map_err(sqlite::Error::from)
        };
        let began = Instant::now();
        loop {
            let Err(error) = note() else { return };
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "what must be erased could not be noted");
            if error.is_damage() || began.elapsed() >= most {
                break;
            }
            thread::sleep(NOTE_AGAIN);
        }
        if let Err(error) = folder.remove_audio_file(session_id) {
            tracing::error!(session = session_id.0, error = %error_chain(&error), "a session's audio still has what must be erased");
        }
        if note().is_ok() {
            return;
        }
        if let Err(error) = folder.erase_unnoted(session_id, &unnoted, self.history.as_deref()) {
            tracing::warn!(session = session_id.0, error = %error_chain(&error), "a part of your side waits to be erased");
            folder.works().unnoted.insert(session_id.clone(), unnoted);
        }
    }

    fn note_whole(&self) -> Result<(), SessionError> {
        let Claim { folder, session_id } = &self.claim;
        AudioFile::open(&folder.audio_path(session_id), &folder.at_rest)?.set_whole()?;
        Ok(())
    }

    fn save(&self, end: &SessionEnd) -> Result<(), SessionError> {
        let Claim { folder, session_id } = &self.claim;
        let now = now_ms();
        let is_erasing = !folder.catalog.erasing_yours(session_id)?.is_empty();
        let has_audio = folder.audio_path(session_id).exists();
        let (text, lines) = match end {
            SessionEnd::CutShort => {
                return folder.interrupt(session_id, now, self.retention, self.length.get());
            }
            _ if self.keeping == Keeping::Output => return folder.forget(session_id),
            SessionEnd::Wordless if !is_erasing => return folder.forget(session_id),
            SessionEnd::Undecided if !is_erasing && !has_audio => return folder.forget(session_id),
            SessionEnd::Wordless | SessionEnd::Undecided => (String::new(), Vec::new()),
            SessionEnd::Whole(transcript, lines) => (
                transcript_file::read_whole(transcript)?,
                finish::audio_marked(lines.clone(), &self.unsaved()).collect(),
            ),
        };
        let saved = AudioFile::open(&folder.audio_path(session_id), &folder.at_rest)
            .and_then(|audio| Ok(audio.length()?))
            .map(canonical_duration)
            .unwrap_or_default();
        folder.catalog.end(
            session_id,
            &Ended {
                duration_ms: self.length.get().max(saved).as_millis() as u64,
                text: &text,
                // Its audio stays for the final pass. The time the person keeps
                // it starts when that pass ends.
                due_at_ms: unfinished_due(now, self.retention),
                pass: Pass::Waiting,
                // What must be erased goes later, because only these lines tell
                // which words of the file that is.
                file: FinalFile::HasText,
                ended_at_ms: Some(now),
                is_undecided: matches!(end, SessionEnd::Undecided),
            },
            &Document::new(&lines),
        )?;
        if !has_audio {
            folder.catalog.audio_gone(session_id)?;
        }
        Ok(())
    }

    fn unsaved(&self) -> Vec<Place> {
        let Claim { folder, session_id } = &self.claim;
        AudioFile::open(&folder.audio_path(session_id), &folder.at_rest)
            .map_err(SessionError::from)
            .and_then(|audio| finish::unsaved_spans(&audio))
            .inspect_err(|error| {
                tracing::warn!(session = session_id.0, error = %error_chain(error), "a session's audio could not be checked");
            })
            // Nothing says what it has, so no line claims any.
            .unwrap_or_else(|_| {
                let place = |side| Place {
                    side,
                    span: Duration::ZERO..Duration::MAX,
                };
                Side::BOTH.map(place).into()
            })
    }
}

impl Drop for RecordedSession {
    fn drop(&mut self) {
        self.finish(&SessionEnd::CutShort);
    }
}

/// Whether an ended session's file has the text that stays.
fn has_final_text(session: &Session) -> bool {
    // The live transcript stands when the pass failed.
    session.pass != Pass::Waiting && !session.is_unpublished && !session.is_erasing_yours
}

/// Whether an ended session's transcript, or the entry that names it, is
/// gone though nobody deleted it in Aria.
fn is_missing(session: &Session, has_entry: bool) -> bool {
    !session.is_blank
        && (transcript_file::is_gone(&session.path)
            || (session.keeping == Keeping::History && !has_entry))
}

/// Whether the person must hear of the deadline now to have time to act.
fn is_nearly_due(session: &Session, now: u64) -> bool {
    session.due_at_ms.is_some_and(|due| due <= now + NOTICE_MS)
}

fn language_in(session: &Session) -> Language {
    session
        .language
        .as_ref()
        .and_then(|code| code.parse().ok())
        .unwrap_or(Language::Automatic)
}

fn unfinished_due(from_ms: u64, retention: AudioRetention) -> Option<u64> {
    match retention {
        AudioRetention::WithTranscript => None,
        AudioRetention::UntilFinal | AudioRetention::OneDay => Some(from_ms + UNFINISHED_MS),
    }
}

/// Whether a session has its last transcript, so its audio is only kept for
/// the person.
fn is_final(session: &Session) -> bool {
    session.state == State::Ended && session.pass == Pass::Done
}

/// Whether a session's audio goes now. Audio that could still finish its
/// session goes only once the person had time to act.
fn is_due(session: &Session) -> bool {
    is_due_at(session, now_ms())
}

fn is_due_at(session: &Session, now: u64) -> bool {
    session.has_audio
        && session.due_at_ms.is_some_and(|due| due <= now)
        && (is_final(session)
            || session
                .warned_at_ms
                .is_some_and(|warned| warned.saturating_add(NOTICE_MS) <= now))
}

fn files_in(directory: &Path) -> impl Iterator<Item = PathBuf> {
    fs::read_dir(directory)
        .into_iter()
        .flatten()
        .flatten()
        .map(|entry| entry.path())
}

pub(super) fn journal_of(database: &Path) -> PathBuf {
    let mut journal = database.as_os_str().to_owned();
    journal.push(JOURNAL_SUFFIX);
    PathBuf::from(journal)
}

fn due_after(now: u64, retention: AudioRetention) -> Option<u64> {
    match retention {
        AudioRetention::UntilFinal => Some(now),
        AudioRetention::OneDay => Some(now + DAY_MS),
        AudioRetention::WithTranscript => None,
    }
}

/// A pass with a side that failed can run again, so its audio stays.
fn after_pass(heard: &Heard, retention: AudioRetention) -> (Pass, Option<u64>) {
    match heard.failed() {
        Some(_) => (Pass::Failed, unfinished_due(now_ms(), retention)),
        None => (Pass::Done, due_after(now_ms(), retention)),
    }
}

#[cfg(test)]
mod tests;
