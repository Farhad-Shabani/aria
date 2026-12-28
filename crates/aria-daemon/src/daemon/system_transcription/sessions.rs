//! Every deletion that can touch a recorded session goes through here, with
//! those of history entries and unsaved transcripts, so no audio outlives them.

use std::collections::HashSet;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use aria_platform::sqlite::{self, AtRestError};
use aria_primitives::error_chain;
use aria_settings::SettingsStore;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_voice::history::{
    ClearHistoryResult, HistoryEntry, HistoryError, HistorySection, Store, Title,
};
use aria_voice::system_transcription::search::{Look, TranscriptSearch};
use aria_voice::system_transcription::sessions::{SessionError, SessionId, SessionsFolder};
use aria_voice::system_transcription::unsaved::{CopiedText, Discardable};
use aria_voice::system_transcription::{SaveHistory, TranscriptFolders};

use super::super::chat::{ChatRecords, OutdatedError};
use super::super::history::HistoryStore;
use super::super::storage::StorageKey;
use super::events::{SessionEvent, SessionEventEmitter};

/// Removing one transcript from a large index takes up to half a second. Past
/// this many, a rebuild in the background beats a slow Clear.
const MANY: usize = 20;

pub(in crate::daemon) struct Sessions {
    home: PathBuf,
    key: Arc<StorageKey>,
    history: Arc<HistoryStore>,
    settings: Arc<SettingsStore>,
    chats: Arc<ChatRecords>,
    events: SessionEventEmitter,
    /// Held across an open, so two callers never race for its lock file.
    folder: Mutex<Option<Arc<SessionsFolder>>>,
    search: Arc<SearchIndex>,
}

/// Opened on use, and again after it was removed.
struct SearchIndex {
    home: PathBuf,
    key: Arc<StorageKey>,
    opened: Mutex<Option<Arc<TranscriptSearch>>>,
}

impl SearchIndex {
    /// The sessions folder must be open. `None` while the index can't be opened.
    fn open(&self) -> Option<Arc<TranscriptSearch>> {
        let mut opened = self.lock();
        if let Some(index) = &*opened {
            return Some(Arc::clone(index));
        }
        let key = self.key.load().ok()?;
        TranscriptSearch::open(&self.home, &key)
            .inspect_err(|error| {
                tracing::warn!(error = %error_chain(error), "transcript search could not be opened");
            })
            .ok()
            .map(|index| Arc::clone(opened.insert(Arc::new(index))))
    }

    /// An index that can't let go of the words goes as a whole, and the next
    /// look builds it again.
    fn forget(&self, transcripts: &[PathBuf]) {
        if transcripts.len() > MANY {
            self.remove();
            return;
        }
        let Some(index) = self.open() else {
            self.remove();
            return;
        };
        if let Err(error) = index.forget(transcripts) {
            tracing::warn!(error = %error_chain(&error), "deleted words could not leave the search index");
            self.remove();
        }
    }

    fn remove(&self) {
        let mut opened = self.lock();
        if let Some(index) = opened.take() {
            index.release();
        }
        if let Err(error) = TranscriptSearch::remove(&self.home) {
            tracing::warn!(error = %error_chain(&error), "the search index could not be deleted");
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Arc<TranscriptSearch>>> {
        self.opened.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

#[derive(Debug, thiserror::Error)]
pub(super) enum OpenError {
    #[error(transparent)]
    Key(#[from] AtRestError),
    #[error(transparent)]
    Folder(#[from] SessionError),
}

impl From<&OpenError> for RpcErrorCode {
    fn from(error: &OpenError) -> Self {
        match error {
            OpenError::Key(_) | OpenError::Folder(_) => Self::HistoryUnavailable,
        }
    }
}

impl Sessions {
    pub(in crate::daemon) fn new(
        home: PathBuf,
        key: Arc<StorageKey>,
        history: Arc<HistoryStore>,
        settings: Arc<SettingsStore>,
        chats: Arc<ChatRecords>,
        events: SessionEventEmitter,
    ) -> Self {
        let search = Arc::new(SearchIndex {
            home: home.clone(),
            key: Arc::clone(&key),
            opened: Mutex::new(None),
        });
        Self {
            home,
            key,
            history,
            settings,
            chats,
            events,
            folder: Mutex::new(None),
            search,
        }
    }

    /// Tries a failed open again on the next call, since the Keychain can be
    /// locked.
    pub(super) fn folder(&self) -> Result<Arc<SessionsFolder>, OpenError> {
        let mut folder = self.lock();
        self.follow_erasures();
        if let Some(folder) = &*folder {
            return Ok(Arc::clone(folder));
        }
        let key = self.key.load()?;
        let opened = match SessionsFolder::open(&self.home, Arc::clone(&key)) {
            // The key opens history, so the damage is in the file.
            Err(error) if error.is_damage() => match self.history.storage() {
                Ok(history) => {
                    self.observe(SessionsFolder::replace_damaged(&self.home, key, &history))?
                }
                Err(_) => return Err(error.into()),
            },
            opened => opened?,
        };
        opened.tells_changes({
            let events = self.events.clone();
            let (history, chats) = (Arc::clone(&self.history), Arc::clone(&self.chats));
            let (search, folders) = (Arc::clone(&self.search), TranscriptFolders::at(&self.home));
            move |session| {
                forget_outdated_chats(&history, &chats);
                // An erasure that finishes late can delete the transcript.
                if let Some(files) = session.map(|session_id| folders.files_of(session_id))
                    && files.iter().all(|file| !file.exists())
                {
                    search.forget(&files);
                }
                events.emit(SessionEvent::TranscriptChanged(session.map(Arc::from)));
            }
        });
        Ok(Arc::clone(folder.insert(opened)))
    }

    /// Nothing is erased from a transcript before [`Self::folder`] was called
    /// with its history open, so this misses none.
    fn follow_erasures(&self) {
        let Some(history) = self.history.opened() else {
            return;
        };
        let (events, chats) = (self.events.clone(), Arc::clone(&self.chats));
        let search = Arc::clone(&self.search);
        history.forgets_chats(move |history, transcript| {
            search.forget(&[transcript.to_path_buf()]);
            let forgotten = chats.forget_outdated(history);
            if let Some(session_id) = SessionId::of(transcript) {
                let session_id = Arc::from(session_id.as_str());
                events.emit(SessionEvent::TranscriptChanged(Some(session_id)));
            }
            forgotten.map_err(|error| match error {
                OutdatedError::History(error) => error,
                OutdatedError::Record(error) => {
                    tracing::warn!(error = %error_chain(&error), "a chat about erased words waits to be forgotten");
                    HistoryError::Unavailable
                }
            })
        });
    }

    pub(super) fn with_history(&self) -> Result<(Arc<SessionsFolder>, Arc<Store>), RpcFailure> {
        let history = self
            .history
            .storage()
            .map_err(|error| RpcFailure::from(&error))?;
        let folder = self.folder().map_err(|error| RpcFailure::from(&error))?;
        Ok((folder, history))
    }

    /// Notes when history failed, which a session's error can hold.
    pub(super) fn observe<T>(&self, result: Result<T, SessionError>) -> Result<T, SessionError> {
        if let Err(SessionError::History(error)) = &result {
            self.history.observe_error(error);
        }
        result
    }

    /// A look for the search index. List the transcripts after this. `None`
    /// while the index can't be opened.
    pub(super) fn search(&self) -> Option<Look> {
        self.index().map(|index| index.begin_look())
    }

    /// `None` while it can't be opened. Search then has only what history keeps
    /// of each transcript.
    fn index(&self) -> Option<Arc<TranscriptSearch>> {
        // Opening the folder creates the directory and checks the key.
        self.folder().ok()?;
        self.search.open()
    }

    pub(in crate::daemon) fn transcripts_saying(&self, text: &str) -> HashSet<PathBuf> {
        if text.trim().is_empty() {
            return HashSet::new();
        }
        let Some(index) = self.index() else {
            return HashSet::new();
        };
        index
            .find(text)
            .inspect_err(|error| self.search_failed(error))
            .unwrap_or_default()
    }

    fn forget(&self, transcripts: &[PathBuf]) {
        if self.folder().is_ok() {
            self.search.forget(transcripts);
        }
    }

    /// The next look builds a damaged index again.
    pub(super) fn search_failed(&self, error: &sqlite::Error) {
        tracing::warn!(error = %error_chain(error), "transcript search failed");
        if error.is_damage() {
            self.search.remove();
        }
    }

    pub(super) fn stop_finishing(&self) {
        if let Some(folder) = &*self.lock() {
            folder.stop_finishing();
        }
    }

    /// A final pass it stops starts over later.
    pub(super) fn stop_improving(&self) {
        if let Some(folder) = &*self.lock() {
            folder.stop_improving();
        }
    }

    fn lock(&self) -> MutexGuard<'_, Option<Arc<SessionsFolder>>> {
        self.folder.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// The ID of the session whose transcript at `path` can be changed. Also
    /// `None` while the sessions can't be read.
    pub(in crate::daemon) fn editable_at(&self, path: &Path) -> Option<String> {
        self.folder()
            .map_err(|error| error_chain(&error))
            .and_then(|folder| {
                folder
                    .editable_at(path)
                    .map_err(|error| error_chain(&error))
            })
            .inspect_err(|error| {
                tracing::warn!(%error, "a transcript shows without its session");
            })
            .ok()
            .flatten()
    }

    /// Off while the settings file can't be read.
    pub(super) fn save_history(&self) -> SaveHistory {
        match self.settings.snapshot() {
            Ok(snapshot) if snapshot.settings.history_enabled => SaveHistory::On,
            _ => SaveHistory::Off,
        }
    }

    /// The session whose transcript the entry is, if any.
    pub(super) fn session_of(&self, entry: u64) -> Result<Option<SessionId>, HistoryError> {
        let transcript = self
            .history
            .read_store(|store| store.transcript_of(entry))?;
        Ok(transcript.and_then(|path| SessionId::of(&path)))
    }

    pub(in crate::daemon) fn rename_entry(
        &self,
        id: u64,
        title: Option<&Title>,
    ) -> Result<HistoryEntry, HistoryError> {
        let entry = self.history.rename(id, title)?;
        let transcript = self.history.read_store(|store| store.transcript_of(id))?;
        if let Some(transcript) = transcript {
            self.tell_changed(&transcript);
        }
        Ok(entry)
    }

    pub(in crate::daemon) fn delete_entry(&self, id: u64) -> Result<(), HistoryError> {
        let transcript = self.history.read_store(|store| store.transcript_of(id))?;
        let Some(transcript) = transcript else {
            let entry = self.history.get(id);
            let is_ask = entry.is_ok_and(|entry| entry.content.chat().is_some());
            self.history.write_store(|store| store.delete(id))?;
            if is_ask {
                self.events.emit(SessionEvent::TranscriptChanged(None));
            }
            return Ok(());
        };
        let store = self.history.storage()?;
        let folder = self.required()?;
        let had_session = self
            .observe(folder.delete_at(&transcript, &store, None))
            .map_err(history_error)?;
        if !had_session {
            self.history.write_store(|store| store.delete(id))?;
            forget_outdated_chats(&self.history, &self.chats);
            self.tell_changed(&transcript);
        }
        self.forget(&[transcript]);
        Ok(())
    }

    pub(super) fn delete(&self, session_id: &str) -> Result<(), RpcFailure> {
        let (folder, history) = self.with_history()?;
        self.observe(folder.delete(session_id, &history))
            .map_err(|error| RpcFailure::from(&error))?;
        self.forget(&TranscriptFolders::at(&self.home).files_of(session_id));
        Ok(())
    }

    /// `span` is in samples. Once this returns, your side of it goes whatever
    /// happens next. Search finds the rest again on its next look.
    pub(super) fn erase_yours(&self, session_id: &str, span: Range<u64>) -> Result<(), RpcFailure> {
        let (folder, history) = self.with_history()?;
        let save = self.save_history();
        self.observe(folder.erase_yours(session_id, span, &history, save))
            .map_err(|error| RpcFailure::from(&error))?;
        self.forget(&TranscriptFolders::at(&self.home).files_of(session_id));
        Ok(())
    }

    /// Also deletes the transcript's session, if it has one. With `copied`, only
    /// that text goes.
    pub(super) fn discard(
        &self,
        transcript: Discardable,
        copied: Option<&CopiedText>,
    ) -> Result<(), RpcFailure> {
        let (folder, history) = self.with_history()?;
        let had_session = self
            .observe(folder.delete_at(transcript.path(), &history, copied))
            .map_err(|error| RpcFailure::from(&error))?;
        let path = transcript.path().to_path_buf();
        if !had_session {
            transcript
                .discard(copied)
                .map_err(|error| RpcFailure::from(&error))?;
            self.tell_changed(&path);
        }
        self.forget(&[path]);
        Ok(())
    }

    pub(in crate::daemon) fn clear(
        &self,
        section: Option<HistorySection>,
    ) -> Result<ClearHistoryResult, HistoryError> {
        let store = self.history.storage()?;
        let clears_chats = section.is_none_or(|section| section == HistorySection::Chat);
        let _clearing = if clears_chats {
            Some(self.chats.clearing().ok_or(HistoryError::Busy)?)
        } else {
            None
        };
        if section.is_some_and(|section| section != HistorySection::SystemTranscription) {
            let cleared = self.history.write_store(|store| store.clear(section))?;
            if clears_chats {
                self.forget_expired_chats(&store);
                self.events.emit(SessionEvent::TranscriptChanged(None));
            }
            return Ok(cleared);
        }
        let ended = || {
            self.history
                .read_store(|store| store.ended_transcript_paths())
        };
        let before = ended()?;
        let folder = self.required()?;
        let cleared = self
            .observe(folder.clear(section, &store))
            .map_err(history_error)?;
        let left = ended()?;
        self.forget(&before.difference(&left).cloned().collect::<Vec<_>>());
        if clears_chats {
            self.forget_expired_chats(&store);
        }
        Ok(cleared)
    }

    pub(in crate::daemon) fn maintenance(&self) -> Result<(), HistoryError> {
        let restorable = self.required().and_then(|folder| {
            // Read before history is, so a session that began since is still
            // recording there.
            folder.restorable().map_err(history_error)
        });
        let store = self.history.storage().ok();
        let ended = || store.as_deref().map(Store::ended_transcript_paths);
        let before = ended();
        let swept = self.history.maintenance(restorable.ok().as_ref());
        if let (Some(Ok(before)), Some(Ok(left))) = (before, ended()) {
            for dropped in before.difference(&left) {
                self.tell_changed(dropped);
            }
        }
        let history = store.as_deref().map(|store| (store, self.save_history()));
        self.observe(self.required()?.sweep(history))
            .map_err(history_error)?;
        forget_outdated_chats(&self.history, &self.chats);
        if let Some(store) = &store
            && self.forget_expired_chats(store)
        {
            self.events.emit(SessionEvent::TranscriptChanged(None));
        }
        swept.map(|_| ())
    }

    /// Whether there was one.
    fn forget_expired_chats(&self, store: &Store) -> bool {
        self.chats.forget_expired(store).unwrap_or_else(|error| {
            tracing::warn!(error = %error_chain(&error), "an expired chat left its name behind");
            false
        })
    }

    fn tell_changed(&self, transcript: &Path) {
        self.events.emit(SessionEvent::changed(transcript));
    }

    pub(super) fn tell_changed_session(&self, session: &str) {
        let session = Some(Arc::from(session));
        self.events.emit(SessionEvent::TranscriptChanged(session));
    }

    /// Without the folder, a deletion could leave a session's audio behind.
    fn required(&self) -> Result<Arc<SessionsFolder>, HistoryError> {
        self.folder().map_err(|error| {
            tracing::warn!(error = %error_chain(&error), "saved sessions could not be opened");
            HistoryError::Unavailable
        })
    }
}

fn forget_outdated_chats(history: &HistoryStore, chats: &ChatRecords) {
    let forgotten = history
        .storage()
        .map_err(OutdatedError::from)
        .and_then(|store| chats.forget_outdated(&store));
    if let Err(error) = forgotten {
        tracing::warn!(error = %error_chain(&error), "a deleted chat left its name behind");
    }
}

fn history_error(error: SessionError) -> HistoryError {
    match error {
        SessionError::History(error) => error,
        SessionError::Busy => HistoryError::Busy,
        error => {
            tracing::warn!(error = %error_chain(&error), "a session could not be changed");
            HistoryError::Unavailable
        }
    }
}

#[cfg(test)]
mod tests {
    use aria_voice::system_transcription::unsaved::UnsavedFolder;

    use super::*;
    use crate::daemon::history::HistoryHealth;

    fn opened(home: &Path) -> (Sessions, Arc<HistoryStore>) {
        telling(home, SessionEventEmitter::unsubscribed())
    }

    fn telling(home: &Path, events: SessionEventEmitter) -> (Sessions, Arc<HistoryStore>) {
        let key = Arc::new(StorageKey::for_tests());
        let history = Arc::new(HistoryStore::open(
            &home.join(aria_voice::history::DIRECTORY),
            Arc::clone(&key),
        ));
        let cache =
            aria_settings::SettingsCache::open(home.join("settings.toml"), home.to_path_buf())
                .unwrap();
        let settings = Arc::new(SettingsStore::new(Arc::new(cache)));
        let chats = Arc::new(ChatRecords::open(&home.join("settings.toml")));
        let sessions = Sessions::new(
            home.to_path_buf(),
            key,
            Arc::clone(&history),
            settings,
            chats,
            events,
        );
        (sessions, history)
    }

    #[test]
    fn a_discarded_or_cleared_transcript_leaves_search_at_once() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let store = history.storage().unwrap();
        let write = |save| {
            let (sink, kept) = TranscriptFolders::at(home.path())
                .start(None, Some(Arc::clone(&store)), save)
                .unwrap();
            drop(sink);
            std::fs::write(kept.path(), "[00:00:01] zebrafish\n").unwrap();
            if let aria_voice::system_transcription::Kept::History { id, .. } = &kept {
                store.finish_transcript(*id, 1_000, None).unwrap();
            }
            kept.path().to_path_buf()
        };
        let (saved, unsaved) = (write(SaveHistory::On), write(SaveHistory::Off));
        let paths = HashSet::from([saved, unsaved.clone()]);
        sessions.search().unwrap().look(&paths, || true).unwrap();
        assert_eq!(sessions.transcripts_saying("zebra"), paths);

        let name = unsaved.file_name().unwrap().to_str().unwrap();
        let discarded = UnsavedFolder::open(home.path(), Some(&store))
            .unwrap()
            .discardable(name, &[])
            .unwrap();
        sessions.discard(discarded, None).unwrap();
        assert_eq!(sessions.transcripts_saying("zebra").len(), 1);
        sessions.clear(None).unwrap();

        assert!(sessions.transcripts_saying("zebra").is_empty());
    }

    #[test]
    fn a_session_that_history_cant_forget_marks_history_unavailable() {
        use std::os::unix::fs::PermissionsExt;

        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let (_, _, session_id) = ended(&sessions, home.path(), &history.storage().unwrap());
        let health = history.subscribe_health();
        assert_eq!(*health.borrow(), HistoryHealth::Healthy);

        // SQLite can't make its journal here.
        let directory = home.path().join(aria_voice::history::DIRECTORY);
        let permit = |mode| {
            std::fs::set_permissions(&directory, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        permit(0o500);
        let deleted = sessions.delete(&session_id);
        permit(0o700);

        assert!(deleted.is_err());
        assert_eq!(*health.borrow(), HistoryHealth::Unavailable);
    }

    #[test]
    fn an_index_that_cant_be_opened_goes_with_the_words_it_should_forget() {
        let home = tempfile::tempdir().unwrap();
        let index = |sessions: &Sessions, path: &Path| {
            let paths = HashSet::from([path.to_path_buf()]);
            sessions.search().unwrap().look(&paths, || true).unwrap();
            assert_eq!(sessions.transcripts_saying("Friday"), paths);
        };
        let (sessions, history) = opened(home.path());
        let (_, path, session_id) = ended(&sessions, home.path(), &history.storage().unwrap());
        index(&sessions, &path);
        sessions.search.lock().take();
        let held = TranscriptSearch::open(home.path(), &sessions.key.load().unwrap()).unwrap();
        assert!(sessions.search.open().is_none(), "someone else has it");

        sessions.delete(&session_id).unwrap();
        drop(held);

        assert!(sessions.transcripts_saying("Friday").is_empty());
    }

    #[test]
    fn a_transcript_that_goes_after_the_answer_leaves_search_at_once() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let store = history.storage().unwrap();
        let (_, path, session_id) = ended(&sessions, home.path(), &store);
        let paths = HashSet::from([path]);
        sessions.search().unwrap().look(&paths, || true).unwrap();
        assert_eq!(sessions.transcripts_saying("Friday"), paths);

        // Past `Sessions`, as the sweep does.
        let folder = sessions.folder().unwrap();
        folder.delete(&session_id, &store).unwrap();

        assert!(sessions.transcripts_saying("Friday").is_empty());
    }

    #[test]
    fn followers_hear_which_transcript_changed() {
        let home = tempfile::tempdir().unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let events = SessionEventEmitter::forwarded_by(move |event| {
            let _ = tell.send(event);
        });
        let (sessions, history) = telling(home.path(), events);
        let changed = |session_id: Option<&str>| {
            let told: Vec<_> = told.try_iter().collect();
            told.contains(&SessionEvent::TranscriptChanged(session_id.map(Arc::from)))
        };
        let settings = aria_settings::Settings::default();
        let (sink, kept) = TranscriptFolders::at(home.path())
            .start(None, history.storage().ok(), SaveHistory::On)
            .unwrap();
        drop(sink);
        std::fs::write(kept.path(), "[00:00:01] Friday.\n").unwrap();
        let aria_voice::system_transcription::Kept::History { id, .. } = kept else {
            panic!("history is on");
        };
        let folder = sessions.folder().unwrap();
        let begun = folder.begin(
            kept.path(),
            kept.saving(),
            settings.transcription_audio_retention,
            &settings.transcription_language,
        );
        let recorded = begun.unwrap();
        let session_id = recorded.id().to_owned();
        assert!(
            !changed(Some(&session_id)),
            "it has no saved transcript yet"
        );
        recorded.end(
            aria_voice::system_transcription::sessions::SessionEnd::Whole(
                kept.path().to_path_buf(),
                Vec::new(),
            ),
        );
        assert!(changed(Some(&session_id)));

        history.finish_transcript(id, 1_000, None);
        sessions.delete(&session_id).unwrap();
        assert!(changed(Some(&session_id)), "it went");
        sessions.clear(None).unwrap();
        assert!(changed(None));
    }

    #[test]
    fn followers_hear_of_each_change_to_a_transcript_without_a_session() {
        let home = tempfile::tempdir().unwrap();
        let (tell, told) = std::sync::mpsc::channel();
        let events = SessionEventEmitter::forwarded_by(move |event| {
            let _ = tell.send(event);
        });
        let (sessions, history) = telling(home.path(), events);
        let store = history.storage().unwrap();
        let written = |save| {
            let (sink, kept) = TranscriptFolders::at(home.path())
                .start(None, Some(Arc::clone(&store)), save)
                .unwrap();
            drop(sink);
            std::fs::write(kept.path(), "[00:00:01] Friday.\n").unwrap();
            let id = match &kept {
                aria_voice::system_transcription::Kept::History { id, .. } => {
                    store.finish_transcript(*id, 1_000, None).unwrap();
                    *id
                }
                _ => 0,
            };
            let session_id = SessionId::of(kept.path()).unwrap().as_str().to_owned();
            let path = kept.path().to_path_buf();
            assert_eq!(told.try_iter().count(), 0);
            (id, session_id, path)
        };
        let hears = |session_id: Option<&str>| {
            let expected = SessionEvent::TranscriptChanged(session_id.map(Arc::from));
            assert_eq!(told.try_iter().collect::<Vec<_>>(), [expected]);
        };

        let (id, session_id, _) = written(SaveHistory::On);
        let title = aria_voice::history::Title::new("Standup").unwrap();
        sessions.rename_entry(id, Some(&title)).unwrap();
        hears(Some(&session_id));
        sessions.delete_entry(id).unwrap();
        hears(Some(&session_id));

        let (_, session_id, path) = written(SaveHistory::Off);
        let file = path.file_name().unwrap().to_str().unwrap();
        let unsaved = UnsavedFolder::open(home.path(), Some(&store)).unwrap();
        let discarded = unsaved.discardable(file, &[]).unwrap();
        sessions.discard(discarded, None).unwrap();
        hears(Some(&session_id));

        let (_, session_id, path) = written(SaveHistory::On);
        std::fs::remove_file(path).unwrap();
        sessions.maintenance().unwrap();
        hears(Some(&session_id));
        sessions.maintenance().unwrap();
        assert_eq!(told.try_iter().count(), 0, "nothing changed");

        sessions.clear(Some(HistorySection::Chat)).unwrap();
        hears(None);
    }

    #[test]
    fn the_daemon_forgets_a_chat_that_goes_with_its_transcript() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let store = history.storage().unwrap();
        let chat_on = |name: &str| {
            let (sink, kept) = TranscriptFolders::at(home.path())
                .start(None, Some(Arc::clone(&store)), SaveHistory::On)
                .unwrap();
            drop(sink);
            let aria_voice::system_transcription::Kept::History { path, id } = kept else {
                panic!("history is on");
            };
            std::fs::write(path, "[00:00:01] Friday.\n").unwrap();
            store.finish_transcript(id, 1_000, None).unwrap();
            let about = Some(store.mark(id));
            (id, sessions.chats.start_for_tests(name, home.path(), about))
        };
        // History never saw a question of any of them.
        let (deleted, one) = chat_on("one");
        let (behind, two) = chat_on("two");
        let (_, three) = chat_on("three");
        let other = sessions.chats.start_for_tests("other", home.path(), None);

        sessions.delete_entry(deleted).unwrap();
        assert!(!sessions.chats.knows_for_tests(&one));
        store.delete(behind).unwrap();
        assert!(sessions.chats.knows_for_tests(&two));
        sessions.maintenance().unwrap();
        assert!(!sessions.chats.knows_for_tests(&two));
        assert!(sessions.chats.knows_for_tests(&three));
        sessions.clear(None).unwrap();
        assert!(!sessions.chats.knows_for_tests(&three));
        assert!(sessions.chats.knows_for_tests(&other));
    }

    #[test]
    fn a_large_clear_takes_the_index_and_the_next_look_finds_what_is_left() {
        let home = tempfile::tempdir().unwrap();
        let sessions = opened(home.path()).0;
        let write = |name: String| {
            let path = home.path().join(name);
            std::fs::write(&path, "zebrafish").unwrap();
            path
        };
        let gone: Vec<_> = (0..=MANY).map(|number| write(number.to_string())).collect();
        let kept = HashSet::from([write("kept".to_owned())]);
        let all = gone.iter().chain(&kept).cloned().collect();
        sessions.search().unwrap().look(&all, || true).unwrap();
        for path in &gone {
            std::fs::remove_file(path).unwrap();
        }

        sessions.forget(&gone);
        assert!(!home.path().join(".aria/sessions/search.db").exists());
        sessions.search().unwrap().look(&kept, || true).unwrap();

        assert_eq!(sessions.transcripts_saying("zebra"), kept);
    }

    #[test]
    fn an_index_damaged_inside_is_built_again() {
        let home = tempfile::tempdir().unwrap();
        let path = home.path().join("one.txt");
        let words: String = (0..5_000).map(|word| format!("word{word} ")).collect();
        std::fs::write(&path, words + "zebrafish").unwrap();
        let paths = HashSet::from([path]);
        let sessions = opened(home.path()).0;
        sessions.search().unwrap().look(&paths, || true).unwrap();
        drop(sessions);
        // The first pages still open.
        let index = home.path().join(".aria/sessions/search.db");
        let mut bytes = std::fs::read(&index).unwrap();
        let half = bytes.len() / 2;
        bytes[half..].fill(7);
        std::fs::write(&index, bytes).unwrap();
        let sessions = opened(home.path()).0;

        assert!(sessions.transcripts_saying("zebrafish").is_empty());
        sessions.search().unwrap().look(&paths, || true).unwrap();

        assert_eq!(sessions.transcripts_saying("zebrafish"), paths);
    }

    const SPOKEN: &str = "[00:00:01] You: quartz\n\n[00:00:05] Omar: Friday.\n";

    /// A session that wrote [`SPOKEN`] and ended.
    fn ended(sessions: &Sessions, home: &Path, store: &Arc<Store>) -> (u64, PathBuf, String) {
        let (sink, kept) = TranscriptFolders::at(home)
            .start(None, Some(Arc::clone(store)), SaveHistory::On)
            .unwrap();
        drop(sink);
        let aria_voice::system_transcription::Kept::History { id, path } = &kept else {
            panic!("history is on");
        };
        std::fs::write(path, SPOKEN).unwrap();
        let settings = aria_settings::Settings::default();
        let recorded = sessions.folder().unwrap().begin(
            path,
            kept.saving(),
            settings.transcription_audio_retention,
            &settings.transcription_language,
        );
        let recorded = recorded.unwrap();
        let session_id = recorded.id().to_owned();
        store.finish_transcript(*id, 6_000, None).unwrap();
        recorded.end(
            aria_voice::system_transcription::sessions::SessionEnd::Whole(path.clone(), Vec::new()),
        );
        (*id, path.clone(), session_id)
    }

    #[test]
    fn an_erasure_that_finishes_late_leaves_no_word_in_search() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let store = history.storage().unwrap();
        let (_, path, session_id) = ended(&sessions, home.path(), &store);
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(path.parent().unwrap(), mode).unwrap();
        };
        // The file can't be written yet.
        mode(0o500);
        sessions.erase_yours(&session_id, 0..u64::MAX).unwrap();
        mode(0o700);
        let paths = HashSet::from([path.clone()]);
        sessions.search().unwrap().look(&paths, || true).unwrap();
        assert_eq!(sessions.transcripts_saying("quartz"), paths);

        sessions.maintenance().unwrap();

        assert!(!std::fs::read_to_string(&path).unwrap().contains("quartz"));
        assert!(sessions.transcripts_saying("quartz").is_empty());
    }

    #[test]
    fn a_deleted_transcript_leaves_search_even_when_the_index_cannot_change() {
        use aria_platform::sqlite::{Database, DriftedMode, Ownership, Policy};
        let home = tempfile::tempdir().unwrap();
        let sessions = opened(home.path()).0;
        let path = home.path().join("one");
        std::fs::write(&path, "zebrafish").unwrap();
        let paths = HashSet::from([path.clone()]);
        sessions.search().unwrap().look(&paths, || true).unwrap();
        drop(sessions);
        let policy = Policy {
            max_bytes: u64::MAX,
            busy_timeout: std::time::Duration::ZERO,
            ownership: Ownership::Exclusive {
                lock: "search.lock",
            },
            drifted_mode: DriftedMode::Refuse,
        };
        let index = Database::open_existing(
            &home.path().join(".aria/sessions/search.db"),
            &policy,
            &StorageKey::for_tests().load().unwrap(),
            &aria_primitives::cancel::CancelToken::never(),
        )
        .unwrap();
        let refuse = "CREATE TRIGGER refuse BEFORE DELETE ON files
             BEGIN SELECT RAISE(ABORT,'full'); END";
        index.execute_batch(refuse).unwrap();
        drop(index);
        let sessions = opened(home.path()).0;
        assert_eq!(sessions.transcripts_saying("zebra"), paths);

        sessions.forget(&[path]);

        assert!(sessions.transcripts_saying("zebra").is_empty());
    }

    #[test]
    fn an_erasure_is_done_only_once_the_chats_are_forgotten() {
        use std::os::unix::fs::PermissionsExt;
        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let store = history.storage().unwrap();
        let (id, path, session_id) = ended(&sessions, home.path(), &store);
        let about = Some(store.mark(id));
        let chat = sessions.chats.start_for_tests("quartz", home.path(), about);

        // The records can't be written.
        let mode = |mode| {
            let mode = std::fs::Permissions::from_mode(mode);
            std::fs::set_permissions(home.path(), mode).unwrap();
        };
        mode(0o500);
        sessions.erase_yours(&session_id, 0..u64::MAX).unwrap();
        mode(0o700);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("quartz"));
        assert!(sessions.chats.knows_for_tests(&chat));
        drop((sessions, history, store));

        let (sessions, _history) = opened(home.path());
        sessions.maintenance().unwrap();
        assert!(!sessions.chats.knows_for_tests(&chat));
    }

    #[test]
    fn a_look_that_listed_a_transcript_before_its_deletion_never_learns_it() {
        let home = tempfile::tempdir().unwrap();
        let sessions = opened(home.path()).0;
        // It stays readable, as when it can't be removed.
        let path = home.path().join("one");
        std::fs::write(&path, "zebrafish").unwrap();
        let look = sessions.search().unwrap();
        let paths = HashSet::from([path.clone()]);

        sessions.forget(&[path]);
        look.look(&paths, || true).unwrap();

        assert!(sessions.transcripts_saying("zebra").is_empty());
    }

    #[test]
    fn a_look_stops_once_its_index_is_deleted() {
        let home = tempfile::tempdir().unwrap();
        let sessions = opened(home.path()).0;
        let write = |number: usize| {
            let path = home.path().join(number.to_string());
            std::fs::write(&path, "zebrafish").unwrap();
            path
        };
        let paths: HashSet<_> = (0..=MANY).map(write).collect();
        let gone: Vec<_> = paths.iter().cloned().collect();

        let mut asked = 0;
        let look = sessions.search().unwrap();
        look.look(&paths, || {
            asked += 1;
            sessions.forget(&gone);
            assert!(sessions.search().is_some(), "nothing holds the old index");
            true
        })
        .unwrap();
        drop(look);

        assert_eq!(asked, 1);
        assert!(sessions.transcripts_saying("zebra").is_empty());
        sessions.search().unwrap().look(&paths, || true).unwrap();
        assert_eq!(sessions.transcripts_saying("zebra"), paths);
    }

    #[test]
    fn after_a_restart_only_chats_begun_before_an_erasure_go_and_no_erased_quote_starts_one() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let store = history.storage().unwrap();
        let (id, _, session_id) = ended(&sessions, home.path(), &store);
        let before = store.mark(id);
        sessions.erase_yours(&session_id, 0..u64::MAX).unwrap();
        let start = |name, mark| {
            let chats = &sessions.chats;
            chats.start_for_tests(name, home.path(), Some(mark))
        };
        // As when the daemon ends between an erasure and its look at the chats.
        let old = start("quartz", before);
        let new = start("Friday", store.mark(id));
        drop((sessions, history, store));

        let (sessions, history) = opened(home.path());
        sessions.maintenance().unwrap();

        assert!(!sessions.chats.knows_for_tests(&old));
        assert!(sessions.chats.knows_for_tests(&new));
        let quote = |text: &str| {
            let quote = aria_settings::Quote::new(text.to_owned()).unwrap();
            history.quoted_transcript(id, &quote)
        };
        assert!(matches!(quote(SPOKEN), Err(HistoryError::Missing)));
        assert!(quote("Friday.").unwrap().is_some());
    }

    #[test]
    fn a_moved_transcript_keeps_its_entry_and_chat_past_a_restart() {
        let home = tempfile::tempdir().unwrap();
        let (sessions, history) = opened(home.path());
        let store = history.storage().unwrap();
        let (entry, path, session_id) = ended(&sessions, home.path(), &store);
        let about = Some(store.mark(entry));
        let chat = sessions.chats.start_for_tests("Friday", home.path(), about);
        std::fs::remove_file(&path).unwrap();
        drop((sessions, history, store));

        let (sessions, history) = opened(home.path());
        sessions.maintenance().unwrap();

        let store = history.storage().unwrap();
        assert_eq!(store.get(entry).unwrap().id, entry);
        assert!(sessions.chats.knows_for_tests(&chat));
        assert!(sessions.transcripts_saying("Friday").is_empty());
        let missing = sessions.folder().unwrap().saved(Some(&store)).unwrap();
        assert_eq!(missing[0].entry, Some(entry));

        sessions.delete_entry(entry).unwrap();
        assert!(!sessions.chats.knows_for_tests(&chat));
        assert!(
            sessions
                .folder()
                .unwrap()
                .saved(Some(&store))
                .unwrap()
                .is_empty()
        );
        let restored = sessions
            .folder()
            .unwrap()
            .restore(&session_id, &store, SaveHistory::On);
        assert!(restored.is_err(), "its session went too");
    }
}
