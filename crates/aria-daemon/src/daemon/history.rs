use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use tokio::sync::watch;

use aria_kit::audio::RecordingReader;
use aria_platform::MAC_APP_BUNDLE_ID;
use aria_platform::delivery::Caret;
use aria_platform::sqlite::AtRestError;
use aria_primitives::error_chain;
use aria_settings::rpc::{RpcErrorCode, RpcFailure};
use aria_settings::{ChatKey, ChatName, Quote};
use aria_voice::dictation::{
    DictationError, DictationHistory, DictationSettings, FinishedPress, HistoryRecord,
    PressOutcome, TargetApplication, Utterance,
};
use aria_voice::history::{
    AskSlot, AudioAvailability, ChatPage, ChatQuery, DictationContent, HistoryContent,
    HistoryEntry, HistoryError, HistoryPage, HistoryQuery, HistoryStatus, MAX_ENTRY_BYTES,
    MaintenanceOutcome, NewAsk, PromptResult, RetryLease, Store, TextMark, Title,
};
use aria_voice::system_transcription::unsaved::{UnsavedError, UnsavedFolder};
use aria_voice::system_transcription::{
    Kept, SaveHistory, StartError, TranscriptFile, TranscriptFolders, TranscriptSaving,
};

use super::storage::StorageKey;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(in crate::daemon) enum HistoryHealth {
    Healthy,
    Unavailable,
}

pub(super) struct HistoryStore {
    directory: PathBuf,
    key: Arc<StorageKey>,
    storage: Mutex<Option<Arc<Store>>>,
    /// Held across an open, so two callers never race for `history.lock`.
    opening: Mutex<()>,
    warning: Mutex<Option<String>>,
    health: watch::Sender<HistoryHealth>,
}

#[derive(Debug, thiserror::Error)]
enum OpenError {
    #[error(transparent)]
    Key(#[from] AtRestError),
    #[error(transparent)]
    History(#[from] HistoryError),
}

impl HistoryStore {
    /// Opens the store now if it can, so maintenance runs at startup.
    /// Until it opens, every use tries again.
    pub(super) fn open(directory: &Path, key: Arc<StorageKey>) -> Self {
        let (health, _receiver) = watch::channel(HistoryHealth::Unavailable);
        let history = Self {
            directory: directory.to_path_buf(),
            key,
            storage: Mutex::new(None),
            opening: Mutex::new(()),
            warning: Mutex::new(None),
            health,
        };
        // A failure is logged and kept as a warning; later uses try again.
        let _ = history.storage();
        history
    }

    pub(super) fn subscribe_health(&self) -> watch::Receiver<HistoryHealth> {
        self.health.subscribe()
    }

    fn set_health(&self, health: HistoryHealth) {
        self.health.send_if_modified(|current| {
            if *current == health {
                false
            } else {
                *current = health;
                true
            }
        });
    }

    /// Notes what a use of [`Self::storage`] failed with.
    pub(super) fn observe_error(&self, error: &HistoryError) {
        if matches!(error, HistoryError::Unavailable | HistoryError::Storage(_)) {
            self.set_health(HistoryHealth::Unavailable);
        }
    }

    pub(super) fn read_store<T>(
        &self,
        op: impl FnOnce(&Store) -> Result<T, HistoryError>,
    ) -> Result<T, HistoryError> {
        let result = self.storage().and_then(|store| op(&store));
        if let Err(error) = &result {
            self.observe_error(error);
        }
        result
    }

    pub(super) fn write_store<T>(
        &self,
        op: impl FnOnce(&Arc<Store>) -> Result<T, HistoryError>,
    ) -> Result<T, HistoryError> {
        let result = self.storage().and_then(|store| op(&store));
        match &result {
            Ok(_) => self.set_health(HistoryHealth::Healthy),
            Err(error) => self.observe_error(error),
        }
        result
    }

    /// History that never opens: a directory with no parent can't be made
    /// private.
    #[cfg(test)]
    pub(super) fn new() -> Self {
        Self::open(Path::new(""), Arc::new(StorageKey::for_tests()))
    }

    pub(super) fn ensure_open(&self) -> Result<(), HistoryError> {
        self.storage().map(|_| ())
    }

    pub(super) fn reserve_ask(&self) -> Option<AskSlot> {
        self.storage().ok().map(|store| store.reserve_ask())
    }

    pub(super) fn begin_retry(&self, id: u64) -> Result<RetryLease, HistoryError> {
        self.write_store(|store| store.begin_retry(id))
    }

    pub(super) fn recover(
        &self,
        id: u64,
        text: &str,
        engine: &str,
        language: &str,
        retain_audio: bool,
    ) -> Result<HistoryEntry, HistoryError> {
        self.write_store(|store| store.recover(id, text, engine, language, retain_audio))
    }

    pub(super) fn attempt_failed(&self, id: u64, error: &HistoryError) -> Result<(), HistoryError> {
        self.write_store(|store| store.attempt_failed(id, error))
    }

    pub(super) fn open_unsaved_folder(&self, home: &Path) -> Result<UnsavedFolder, UnsavedError> {
        let store = self.storage().ok();
        let result = UnsavedFolder::open(home, store.as_deref());
        if let Err(UnsavedError::History(error)) = &result {
            self.observe_error(error);
        }
        result
    }

    pub(super) fn start_transcript(
        &self,
        home: &Path,
        output: Option<PathBuf>,
        save: SaveHistory,
    ) -> Result<(TranscriptFile, Kept), StartError> {
        let store = self.storage().ok();
        let result = TranscriptFolders::at(home).start(output, store, save);
        match &result {
            Ok((_, kept)) if kept.saving() == TranscriptSaving::History => {
                self.set_health(HistoryHealth::Healthy);
            }
            Err(StartError::History(error)) => self.observe_error(error),
            _ => {}
        }
        result
    }

    pub(super) fn storage(&self) -> Result<Arc<Store>, HistoryError> {
        if let Some(store) = self.opened() {
            return Ok(store);
        }
        let _opening = self.opening.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(store) = self.opened() {
            return Ok(store);
        }
        match self.open_store() {
            Ok(store) => {
                // Publish health before exposing `store` via `self.storage` so a
                // concurrent write failure cannot be overwritten back to healthy.
                self.set_health(HistoryHealth::Healthy);
                *self.storage.lock().unwrap_or_else(PoisonError::into_inner) =
                    Some(Arc::clone(&store));
                Ok(store)
            }
            Err(error) => {
                self.set_health(HistoryHealth::Unavailable);
                tracing::warn!(error = %error_chain(&error), "dictation history could not be opened");
                self.warn(error.to_string());
                Err(HistoryError::Unavailable)
            }
        }
    }

    pub(super) fn opened(&self) -> Option<Arc<Store>> {
        self.storage
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone()
    }

    fn open_store(&self) -> Result<Arc<Store>, OpenError> {
        let parent = self.directory.parent().ok_or(HistoryError::Unavailable)?;
        let at_rest = self.key.load()?;
        aria_primitives::private_fs::prepare_directory(parent).map_err(HistoryError::storage)?;
        Ok(Store::open(&self.directory, &at_rest)?)
    }

    pub(super) fn recall(
        &self,
        resume: &str,
        max_bytes: usize,
    ) -> Result<Vec<HistoryEntry>, HistoryError> {
        self.read_store(|store| store.recall(resume, max_bytes))
    }

    pub(super) fn session_quote(&self, resume: &str) -> Result<Option<Quote>, HistoryError> {
        self.read_store(|store| store.session_quote(resume))
    }

    pub(super) fn chat_quote(&self, chat: &ChatKey) -> Result<Option<Quote>, HistoryError> {
        self.read_store(|store| store.chat_quote(chat))
    }

    #[cfg(test)]
    pub(super) fn list(&self, query: HistoryQuery) -> Result<HistoryPage, HistoryError> {
        self.list_said(&query, &HashSet::new())
    }

    /// The transcripts at `said` have the query's text.
    pub(super) fn list_said(
        &self,
        query: &HistoryQuery,
        said: &HashSet<PathBuf>,
    ) -> Result<HistoryPage, HistoryError> {
        let mut page = self.read_store(|store| store.list_said(query, said))?;
        // Reporting a saved warning consumes it, so one failure does not pin a
        // banner over whatever the store later finds on its own.
        if let Some(message) = self
            .warning
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
        {
            page.warning = Some(message);
        }
        Ok(page)
    }

    pub(super) fn warn(&self, message: String) {
        if let Ok(mut warning) = self.warning.lock() {
            *warning = Some(message);
        }
    }

    pub(super) fn get(&self, id: u64) -> Result<HistoryEntry, HistoryError> {
        self.read_store(|store| store.get(id))
    }

    pub(super) fn rename(
        &self,
        id: u64,
        title: Option<&Title>,
    ) -> Result<HistoryEntry, HistoryError> {
        self.write_store(|store| store.rename(id, title))
    }

    pub(super) fn chat(&self, query: &ChatQuery) -> Result<ChatPage, HistoryError> {
        self.read_store(|store| store.chat(query))
    }

    /// `None` also when history can't be read, or has no ask of the chat.
    pub(super) fn chat_transcript(&self, chat: &ChatKey) -> Option<TextMark> {
        let read = self.read_store(|store| store.chat_transcript(chat));
        read.unwrap_or_else(|error| {
            tracing::warn!(error = %error_chain(&error), "what a chat is about can't be read");
            None
        })
    }

    /// The transcript a quote comes from, or `None` when `entry` isn't one and
    /// no reply in a chat about one.
    /// Fails as [`HistoryError::Missing`] when the entry is gone, or when an
    /// erasure may have taken the quoted words out of it.
    pub(super) fn quoted_transcript(
        &self,
        entry: u64,
        quote: &Quote,
    ) -> Result<Option<TextMark>, HistoryError> {
        self.read_store(|store| {
            let mark = store.mark(entry);
            let is_transcript = store.transcript_of(entry)?.is_some();
            if !store.is_current(mark)? {
                return Err(HistoryError::Missing);
            }
            if !is_transcript {
                let entry = store.get(entry)?;
                let Some(chat) = entry.content.chat() else {
                    return Ok(None);
                };
                let transcript = store.chat_transcript(chat)?;
                // An erasure takes the chat along, so a reply that is still there
                // has none of the erased words.
                return match store.is_current(mark)? {
                    true => Ok(transcript),
                    false => Err(HistoryError::Missing),
                };
            }
            // Without an erasure, any quote is safe. A client can still show an
            // older text, from before a speaker was renamed or a final pass, or a
            // result nobody saved.
            let was_erased = mark.erasures() > 0;
            if was_erased
                && !store.transcript_says(entry, quote.as_str())?
                && !store
                    .results(entry)?
                    .iter()
                    .any(|result| result.text.contains(quote.as_str()))
            {
                return Err(HistoryError::Missing);
            }
            Ok(Some(mark))
        })
    }

    pub(super) fn mark(&self, entry: u64) -> Result<TextMark, HistoryError> {
        self.read_store(|store| Ok(store.mark(entry)))
    }

    pub(super) fn is_current(&self, mark: TextMark) -> Result<bool, HistoryError> {
        self.read_store(|store| store.is_current(mark))
    }

    pub(super) fn chat_about(&self, entry: u64) -> Result<Option<ChatKey>, HistoryError> {
        self.read_store(|store| store.chat_about(entry))
    }

    pub(super) fn rename_chat(&self, chat: &ChatKey, name: &ChatName) -> Result<(), HistoryError> {
        self.write_store(|store| store.rename_chat(chat, name))
    }

    pub(super) fn delete_chat(&self, chat: &ChatKey) -> Result<bool, HistoryError> {
        self.write_store(|store| store.delete_chat(chat))
    }

    pub(super) fn results(&self, entry: u64) -> Result<Vec<PromptResult>, HistoryError> {
        self.read_store(|store| store.results(entry))
    }

    /// Saves a prompt's reply under the entry it was made from, and `title` if
    /// the entry has none. Returns whether it took `title`. A failure is also
    /// logged and kept as a warning.
    pub(super) fn save_result(
        &self,
        made_from: TextMark,
        prompt_name: &str,
        text: &str,
        title: Option<&Title>,
        created_at_ms: u64,
    ) -> Result<bool, HistoryError> {
        let saved = self.write_store(|store| match title {
            Some(title) => {
                store.save_titled_result(made_from, prompt_name, text, title, created_at_ms)
            }
            None => store
                .save_result(made_from, prompt_name, text, created_at_ms)
                .map(|()| false),
        });
        saved.inspect_err(|error| {
            tracing::warn!(error = %error_chain(error), "prompt result could not be saved");
            self.warn(format!(
                "A prompt result could not be saved to history: {error}"
            ));
        })
    }

    /// Without it, the entry shows as any call's.
    pub(super) fn name_call(&self, id: u64, name: &str) {
        let named = self.write_store(|store| store.name_call(id, name));
        if let Err(error) = named {
            tracing::warn!(id, error = %error_chain(&error), "a call's name could not be saved");
        }
    }

    pub(super) fn maintenance(
        &self,
        restorable: Option<&HashSet<PathBuf>>,
    ) -> Result<MaintenanceOutcome, HistoryError> {
        let result = self
            .storage()
            .and_then(|store| store.maintenance(restorable));
        match &result {
            Ok(MaintenanceOutcome::Mutated) => self.set_health(HistoryHealth::Healthy),
            Ok(MaintenanceOutcome::Idle) => {}
            Err(error) => self.observe_error(error),
        }
        result
    }

    /// Like `save`, a failure is logged and kept as a warning, never returned
    /// to the session.
    ///
    /// Whether the entry still exists. A failed save counts as kept.
    pub(super) fn finish_transcript(
        &self,
        id: u64,
        duration_ms: u64,
        failure: Option<RpcFailure>,
    ) -> bool {
        let finished = self.write_store(|store| store.finish_transcript(id, duration_ms, failure));
        match finished {
            Ok(entry) => entry.is_some(),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "system transcription history could not be saved");
                self.warn(error.to_string());
                true
            }
        }
    }

    /// Fails as [`HistoryError::Missing`] once the transcript the ask's chat is
    /// about is deleted.
    pub(super) fn save_ask(&self, ask: NewAsk<'_>) -> Result<u64, HistoryError> {
        let saved = self.write_store(|store| store.save_ask(ask));
        match saved {
            Ok(entry) => {
                if let Some(message) = entry.warning {
                    self.warn(message);
                }
                Ok(entry.id)
            }
            Err(HistoryError::Missing) => Err(HistoryError::Missing),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "an ask could not be saved to history");
                self.warn(format!("An ask could not be saved to history: {error}"));
                Err(error)
            }
        }
    }

    pub(super) fn save(&self, entry: HistoryEntry, audio: Option<&[f32]>) -> HistoryRecord {
        let (record, warning) = match self.write_store(|store| store.insert(entry, audio)) {
            Ok(entry) => (HistoryRecord::Saved, entry.warning),
            Err(error) => {
                tracing::warn!(error = %error_chain(&error), "dictation history could not be saved");
                (
                    HistoryRecord::NotSaved,
                    Some(format!(
                        "A dictation could not be saved to history: {error}"
                    )),
                )
            }
        };
        if let Some(message) = warning {
            self.warn(message);
        }
        record
    }
}

pub(super) struct History {
    store: Arc<HistoryStore>,
    engine: &'static str,
    live: Option<HistoryEntry>,
    oversized: bool,
    retain_audio: bool,
}

impl History {
    pub(super) fn new(store: Arc<HistoryStore>, engine: &'static str) -> Self {
        Self {
            store,
            engine,
            live: None,
            oversized: false,
            retain_audio: false,
        }
    }

    fn finish_entry(&mut self, result: Result<(), &DictationError>) -> Option<HistoryEntry> {
        let mut entry = self.live.take()?;
        entry.status = match result {
            Ok(()) => HistoryStatus::Success,
            Err(DictationError::Cancelled | DictationError::NoSpeech) => return None,
            Err(_) if entry.complete => HistoryStatus::DeliveryFailed,
            Err(_) => HistoryStatus::TranscriptionFailed,
        };
        if let Err(DictationError::TranscriptionIncomplete(incomplete)) = result
            && let Some(review) = incomplete.review()
        {
            // Keep disputed text separate because it can repeat words already saved.
            let separator = if entry.text.is_empty() { "" } else { "\n" };
            self.oversized |=
                entry.text.len() + separator.len() + review.as_str().len() > MAX_ENTRY_BYTES;
            if !self.oversized {
                entry.text.push_str(separator);
                entry.text.push_str(review.as_str());
            }
        }
        if self.oversized {
            self.store
                .warn("A dictation exceeded the history text limit and was not saved.".to_owned());
            return None;
        }
        entry.error = result
            .err()
            .map(|error| failure_from_code(RpcErrorCode::from(error)));
        Some(entry)
    }

    fn save_recording(
        &self,
        recording: &mut RecordingReader,
        mut entry: HistoryEntry,
    ) -> HistoryRecord {
        let retain_audio = self.retain_audio || entry.status == HistoryStatus::TranscriptionFailed;
        // A failed decoder may stop before capture does.
        let ended = retain_audio && recording.wait_for_end(Duration::from_secs(2));
        entry.duration_ms = Some(recording.duration().as_millis() as u64);
        let audio = if ended {
            // The pipeline owns the outcome. Even on failure, fill drains the final samples.
            let _ = recording.fill();
            let samples = recording.samples();
            (!samples.is_empty()).then_some(samples)
        } else {
            None
        };
        if let Some(dictation) = entry.dictation_mut() {
            dictation.recording_issue = recording.issue();
        }
        self.store.save(entry, audio)
    }
}

impl DictationHistory for History {
    fn start(&mut self, settings: &DictationSettings) {
        self.oversized = false;
        self.retain_audio = settings.history_keep_audio;
        self.live = (settings.history_enabled && settings.route.saves()).then(|| HistoryEntry {
            id: 0,
            title: None,
            content: HistoryContent::Dictation(DictationContent {
                language: settings.stt_language.as_str().to_owned(),
                engine: self.engine.to_owned(),
                own_voice_only: settings.own_voice_only,
                audio: AudioAvailability::Unavailable,
                recording_issue: None,
                retrying: false,
            }),
            created_at_ms: SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64,
            duration_ms: None,
            source: settings.source,
            // A transcript that types nowhere went to no app.
            application: settings
                .route
                .delivers()
                .then(|| settings.application.clone())
                .flatten(),
            project: None,
            text: String::new(),
            complete: false,
            result_count: 0,
            status: HistoryStatus::TranscriptionFailed,
            error: None,
            warning: None,
            deletion_pending: false,
        });
    }

    fn served_by(&mut self, engine: &'static str) {
        if let Some(dictation) = self.live.as_mut().and_then(HistoryEntry::dictation_mut) {
            dictation.engine = engine.to_owned();
        }
    }

    fn segment(&mut self, utterance: Utterance<'_>) {
        if let Some(entry) = &mut self.live
            && !entry.complete
            && !self.oversized
        {
            let mut caret = Caret::between(&entry.text, "");
            let spaced = caret.insert_with(utterance.text, utterance.spacing);
            if entry.text.len() + spaced.len() > MAX_ENTRY_BYTES {
                self.oversized = true;
            } else {
                entry.text.push_str(&spaced);
            }
        }
    }

    fn completed(&mut self, utterance: Utterance<'_>) {
        if let Some(entry) = &mut self.live {
            self.oversized = utterance.text.len() > MAX_ENTRY_BYTES;
            if !self.oversized {
                entry.text = utterance.text.to_owned();
                entry.complete = true;
            }
        }
    }

    fn finish(
        &mut self,
        recording: &mut RecordingReader,
        press: FinishedPress<'_>,
    ) -> HistoryRecord {
        let (target, result) = match press.outcome {
            // A dictation copy would survive deleting the chat.
            PressOutcome::Succeeded {
                target: Some(TargetApplication::TypedWhole(application)),
            } if application.bundle_id.as_deref() == Some(MAC_APP_BUNDLE_ID) => {
                self.live = None;
                return HistoryRecord::NotSaved;
            }
            PressOutcome::Succeeded { target } => {
                (target.map(TargetApplication::application), Ok(()))
            }
            PressOutcome::Failed { target, error } => (target, Err(error)),
        };
        if let Some(entry) = &mut self.live {
            entry.project = press.project.map(Path::to_path_buf);
            if let Some(target) = target {
                entry.application = Some(target.clone());
            }
        }
        match self.finish_entry(result) {
            Some(entry) => self.save_recording(recording, entry),
            None => HistoryRecord::NotSaved,
        }
    }
}

/// A history failure with no specific text reads as its code's label.
fn failure_from_code(code: RpcErrorCode) -> RpcFailure {
    RpcFailure::new(code, code.words())
}

#[cfg(test)]
mod tests {
    use super::*;
    use aria_kit::audio::{Recording, RecordingIssue, RecordingReader, recording_with_gap};
    use aria_platform::delivery::Application;
    use aria_settings::Settings;
    use aria_voice::dictation::{DictationRequest, ProjectLookup, StopMode, TranscriptRoute};
    use aria_voice::history::{HistorySection, HistorySource};
    use aria_voice::stt::TranscriptionError;

    fn store(directory: &Path) -> Arc<HistoryStore> {
        Arc::new(HistoryStore::open(
            &directory.join(".aria/history"),
            Arc::new(StorageKey::for_tests()),
        ))
    }

    fn history(
        directory: &Path,
        served_by: &'static str,
        samples: usize,
    ) -> (Arc<HistoryStore>, History, RecordingReader) {
        let saved = store(directory);
        let history = History::new(Arc::clone(&saved), served_by);
        let recording = RecordingReader::from_samples(&vec![0.25; samples]);
        (saved, history, recording)
    }

    fn ended(result: Result<(), &DictationError>) -> FinishedPress<'_> {
        FinishedPress {
            project: None,
            outcome: match result {
                Ok(()) => PressOutcome::Succeeded { target: None },
                Err(error) => PressOutcome::Failed {
                    target: None,
                    error,
                },
            },
        }
    }

    fn settings() -> DictationSettings {
        DictationSettings::resolve(
            Settings::default(),
            DictationRequest::new(StopMode::OnSilence),
            None,
        )
    }

    fn failed_audio_only(directory: &Path) -> (Arc<HistoryStore>, History) {
        let saved = store(directory);
        let mut history = History::new(Arc::clone(&saved), "test");
        let mut settings = settings();
        settings.history_keep_audio = false;
        history.start(&settings);
        (saved, history)
    }

    fn entries(store: &HistoryStore) -> Vec<HistoryEntry> {
        store
            .list(HistoryQuery {
                section: None,
                query: String::new(),
                before_id: None,
                limit: 100,
                collapse_chats: false,
            })
            .unwrap()
            .entries
    }

    #[test]
    fn history_that_failed_to_open_opens_on_a_later_use() {
        let directory = tempfile::tempdir().unwrap();
        let blocker = directory.path().join("blocked");
        std::fs::write(&blocker, b"").unwrap();
        let history =
            HistoryStore::open(&blocker.join("history"), Arc::new(StorageKey::for_tests()));
        let health = history.subscribe_health();
        assert_eq!(*health.borrow(), HistoryHealth::Unavailable);
        assert!(matches!(history.storage(), Err(HistoryError::Unavailable)));

        std::fs::remove_file(&blocker).unwrap();

        assert!(history.storage().is_ok());
        assert_eq!(*health.borrow(), HistoryHealth::Healthy);
    }

    #[test]
    fn complete_text_survives_success_or_delivery_failure_and_restart() {
        for (status, retain_audio) in [
            (HistoryStatus::Success, false),
            (HistoryStatus::Success, true),
            (HistoryStatus::DeliveryFailed, false),
            (HistoryStatus::DeliveryFailed, true),
        ] {
            let directory = tempfile::tempdir().unwrap();
            let (saved, mut history, mut recording) = history(directory.path(), "test", 16_000);
            let mut settings = settings();
            settings.history_keep_audio = retain_audio;
            history.start(&settings);
            history.segment(Utterance::anonymous("hello"));
            history.segment(Utterance::anonymous("world"));
            history.completed(Utterance::anonymous("hello world"));
            let error = DictationError::DeliveryTargetChanged;
            let outcome = if status == HistoryStatus::Success {
                Ok(())
            } else {
                Err(&error)
            };
            history.finish(&mut recording, ended(outcome));
            let found = entries(&saved);
            assert_eq!(found.len(), 1);
            assert_eq!(found[0].text, "hello world");
            assert_eq!(found[0].status, status);
            assert_eq!(
                found[0].error.as_ref().map(|error| error.code),
                (status == HistoryStatus::DeliveryFailed)
                    .then_some(RpcErrorCode::DeliveryTargetChanged)
            );
            assert!(found[0].complete);
            assert_eq!(
                matches!(found[0].audio(), AudioAvailability::Available { .. }),
                retain_audio
            );
            assert_eq!(found[0].duration_ms, Some(1_000));
            let id = found[0].id;
            drop(history);
            drop(saved);
            let reopened = store(directory.path());
            assert_eq!(reopened.get(id).unwrap().text, "hello world");
            assert_eq!(entries(&reopened).len(), 1);
            assert_eq!(
                reopened.storage().unwrap().begin_retry(id).is_ok(),
                retain_audio
            );
        }
    }

    #[test]
    fn a_failed_entry_keeps_the_raw_dispute_separate_from_the_partial_transcript() {
        use aria_voice::stt::TranscriptSegment;

        let mut history = History::new(Arc::new(HistoryStore::new()), "test");
        let error = DictationError::from(TranscriptionError::incomplete(Some(
            TranscriptSegment::new("4-9 now", None).unwrap(),
        )));
        for (prefix, expected) in [(None, "4-9 now"), (Some("code four"), "code four\n4-9 now")] {
            history.start(&settings());
            if let Some(prefix) = prefix {
                history.segment(Utterance::anonymous(prefix));
            }
            let entry = history.finish_entry(Err(&error)).unwrap();
            assert_eq!(entry.text, expected);
            let failure = entry.error.unwrap();
            assert_eq!(failure.code, RpcErrorCode::TranscriptionIncomplete);
            assert!(!failure.message.contains("4-9 now"));
        }
        history.start(&settings());
        let prefix = "x".repeat(MAX_ENTRY_BYTES - "4-9 now".len());
        history.segment(Utterance::anonymous(&prefix));
        assert!(history.finish_entry(Err(&error)).is_none());
    }

    #[test]
    fn transcription_failure_keeps_partial_text_and_its_audio() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "test", 16_000);
        let mut settings = settings();
        settings.own_voice_only = true;
        history.start(&settings);
        history.segment(Utterance::anonymous("accepted"));
        history.segment(Utterance::anonymous("partial"));
        history.finish(
            &mut recording,
            ended(Err(&DictationError::Transcription(
                TranscriptionError::NoNativeStream,
            ))),
        );
        let found = entries(&saved);
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].text, "accepted partial");
        assert!(!found[0].complete);
        assert_eq!(found[0].status, HistoryStatus::TranscriptionFailed);
        assert_eq!(found[0].dictation().unwrap().recording_issue, None);
        assert!(found[0].dictation().unwrap().own_voice_only);
        assert!(matches!(
            found[0].audio(),
            AudioAvailability::Available { .. }
        ));
        let mut lease = saved.storage().unwrap().begin_retry(found[0].id).unwrap();
        lease.recording.fill().unwrap();
        assert_eq!(lease.recording.samples(), [0.25; 16_000]);
    }

    #[test]
    fn capture_failure_keeps_every_sample_before_the_cut_for_retry() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history) = failed_audio_only(directory.path());
        let (mut reader, mut writer) = Recording::open();
        writer.push(&[0.25; 800]);
        let mut whole = reader.fork_window();
        writer.push(&[0.5; 800]);
        drop(writer);
        let error = DictationError::from(reader.fill().unwrap_err());
        history.finish(&mut whole, ended(Err(&error)));
        drop(history);
        drop(saved);

        let reopened = store(directory.path());
        let entry = &entries(&reopened)[0];
        assert_eq!(entry.status, HistoryStatus::TranscriptionFailed);
        assert_eq!(
            entry.error.as_ref().unwrap().code,
            RpcErrorCode::CaptureFailed
        );
        assert_eq!(entry.duration_ms, Some(100));
        assert_eq!(
            entry.dictation().unwrap().recording_issue,
            Some(RecordingIssue::Truncated)
        );
        let mut lease = reopened.storage().unwrap().begin_retry(entry.id).unwrap();
        lease.recording.fill().unwrap();
        assert_eq!(lease.recording.samples()[..800], [0.25; 800]);
        assert_eq!(lease.recording.samples()[800..], [0.5; 800]);
    }

    #[test]
    fn capture_failure_before_the_first_sample_has_nothing_to_retry() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history) = failed_audio_only(directory.path());
        let (mut reader, writer) = Recording::open();
        drop(writer);
        let error = DictationError::from(reader.fill().unwrap_err());
        history.finish(&mut reader, ended(Err(&error)));

        let entry = &entries(&saved)[0];
        assert_eq!(entry.audio(), AudioAvailability::Unavailable);
        assert_eq!(entry.dictation().unwrap().recording_issue, None);
        assert!(matches!(
            saved.storage().unwrap().begin_retry(entry.id),
            Err(HistoryError::AudioUnavailable)
        ));
    }

    #[test]
    fn a_gap_is_saved_with_the_entry_without_keeping_successful_audio() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history) = failed_audio_only(directory.path());
        let mut reader = recording_with_gap(&[0.25; 800], &[0.5; 800]);
        let mut whole = reader.fork_window();
        history.completed(Utterance::anonymous("kept words"));
        history.finish(&mut whole, ended(Ok(())));

        let entry = &entries(&saved)[0];
        assert_eq!(entry.status, HistoryStatus::Success);
        assert_eq!(entry.audio(), AudioAvailability::Unavailable);
        assert_eq!(
            entry.dictation().unwrap().recording_issue,
            Some(RecordingIssue::Gap)
        );
        assert_eq!(saved.get(entry.id).unwrap().content, entry.content);
    }

    #[test]
    fn only_the_audio_save_failure_reaches_an_unrelated_history_page() {
        use aria_kit::cancel::CancelToken;
        use aria_platform::sqlite::{AtRest, Database, DriftedMode, Ownership, Policy};
        use aria_voice::history::DB_FILE;

        let directory = tempfile::tempdir().unwrap();
        let setup = store(directory.path());
        let path = setup.directory.join(DB_FILE);
        drop(setup);
        let database = Database::open(
            &path,
            &Policy {
                max_bytes: 1024 * 1024,
                busy_timeout: Duration::ZERO,
                ownership: Ownership::Exclusive {
                    lock: "history.lock",
                },
                drifted_mode: DriftedMode::Refuse,
            },
            &AtRest::for_tests(),
            &CancelToken::never(),
        )
        .unwrap();
        database
            .execute_batch(
                "CREATE TRIGGER refuse_save BEFORE INSERT ON audio
                 BEGIN SELECT RAISE(ABORT,'refused'); END",
            )
            .unwrap();
        drop(database);

        let (saved, mut history) = failed_audio_only(directory.path());
        let mut reader = recording_with_gap(&[0.25; 800], &[0.5; 800]);
        history.finish(
            &mut reader,
            ended(Err(&DictationError::Transcription(
                TranscriptionError::NoNativeStream,
            ))),
        );

        let page = saved
            .list(HistoryQuery {
                section: Some(HistorySection::Chat),
                query: String::new(),
                before_id: None,
                limit: 10,
                collapse_chats: false,
            })
            .unwrap();
        assert!(page.entries.is_empty());
        assert_eq!(
            page.warning.as_deref(),
            Some("The recording could not be saved. Audio recovery is unavailable.")
        );
        let entry = &entries(&saved)[0];
        assert_eq!(
            entry.dictation().unwrap().recording_issue,
            Some(RecordingIssue::Gap)
        );
        assert_eq!(entry.warning, None);
    }

    #[test]
    fn partial_text_is_spaced_as_it_was_typed() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "test", 1_600);
        history.start(&settings());
        for text in ["we should", ". Ship it", "."] {
            history.segment(Utterance::anonymous(text));
        }
        history.segment(Utterance::anonymous("open src"));
        let mut joined = Utterance::anonymous("/main");
        joined.spacing.attachment = aria_kit::transcription::Attachment::Joined;
        history.segment(joined);
        history.segment(Utterance::anonymous("/compact"));
        history.finish(
            &mut recording,
            ended(Err(&DictationError::DeliveryTargetChanged)),
        );

        assert_eq!(
            entries(&saved)[0].text,
            "we should. Ship it. open src/main /compact"
        );
    }

    #[test]
    fn interrupted_stream_keeps_audio_when_delivery_fails_before_completion() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "test", 1_600);
        history.start(&settings());
        history.segment(Utterance::anonymous("partial"));
        history.finish(
            &mut recording,
            ended(Err(&DictationError::DeliveryTargetChanged)),
        );
        let found = entries(&saved);
        assert_eq!(found[0].status, HistoryStatus::TranscriptionFailed);
        assert!(!found[0].complete);
        assert_eq!(found[0].text, "partial");
        assert!(matches!(
            found[0].audio(),
            AudioAvailability::Available { .. }
        ));
    }

    #[test]
    fn transcript_only_disabled_history_cancellation_and_rejected_speech_leave_no_entries() {
        let directory = tempfile::tempdir().unwrap();
        let saved = store(directory.path());
        let mut history = History::new(Arc::clone(&saved), "test");
        for (disabled, transcript_only, failure) in [
            (true, false, None),
            (false, true, None),
            (false, false, Some(DictationError::Cancelled)),
            (false, false, Some(DictationError::NoSpeech)),
        ] {
            let mut settings = settings();
            settings.history_enabled = !disabled;
            settings.route = if transcript_only {
                TranscriptRoute::TranscriptOnly
            } else {
                TranscriptRoute::Deliver
            };
            let mut recording = RecordingReader::from_samples(&[0.25; 1_600]);
            history.start(&settings);
            history.segment(Utterance::anonymous("partial"));
            assert_eq!(
                history.finish(&mut recording, ended(failure.as_ref().map_or(Ok(()), Err))),
                HistoryRecord::NotSaved
            );
        }
        assert!(entries(&saved).is_empty());
        let mut kept: Vec<_> = std::fs::read_dir(directory.path().join(".aria/history"))
            .unwrap()
            .map(|item| item.unwrap().file_name())
            .collect();
        kept.sort();
        assert_eq!(kept, ["history.db", "history.lock"]);
    }

    fn dictation(
        settings: &DictationSettings,
        text: &str,
        target: Option<TargetApplication>,
    ) -> Vec<HistoryEntry> {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "test", 1_600);
        history.start(settings);
        history.completed(Utterance::anonymous(text));
        history.finish(
            &mut recording,
            FinishedPress {
                project: None,
                outcome: PressOutcome::Succeeded {
                    target: target.as_ref(),
                },
            },
        );
        entries(&saved)
    }

    #[test]
    fn text_typed_into_aria_is_not_saved_even_with_audio_on() {
        for (bundle_id, saves) in [
            (Some(MAC_APP_BUNDLE_ID), false),
            (Some("com.apple.Notes"), true),
            (None, true),
        ] {
            let settings = DictationSettings {
                history_keep_audio: true,
                ..settings()
            };
            let app = Application {
                name: "App".into(),
                bundle_id: bundle_id.map(Into::into),
            };
            let saved = dictation(
                &settings,
                "a question",
                Some(TargetApplication::TypedWhole(app)),
            );
            assert_eq!(saved.len(), usize::from(saves), "{bundle_id:?}");
        }
    }

    #[test]
    fn a_dictation_saved_but_not_typed_keeps_its_text_and_names_no_app() {
        let saved = dictation(
            &DictationSettings {
                route: TranscriptRoute::HistoryOnly,
                application: Some(Application {
                    name: "Behind the palette".into(),
                    bundle_id: None,
                }),
                ..settings()
            },
            "kept words",
            None,
        );
        assert_eq!(saved[0].text, "kept words");
        assert_eq!(saved[0].application, None);
    }

    #[test]
    fn an_entry_names_the_app_the_text_went_to_over_the_one_in_front_at_the_start() {
        let app = |name: &str| Application {
            name: name.into(),
            bundle_id: None,
        };
        for (target, expected) in [(Some("Slack"), "Slack"), (None, "Notes")] {
            let settings = DictationSettings {
                application: Some(app("Notes")),
                ..settings()
            };
            let target = target.map(|name| TargetApplication::Intended(app(name)));
            let saved = dictation(&settings, "hello", target);
            assert_eq!(saved[0].application, Some(app(expected)));
        }
    }

    /// A press that found no project records none, even with a fallback
    /// folder set.
    #[test]
    fn each_press_records_the_project_it_found() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, _) = history(directory.path(), "test", 0);
        let settings = DictationSettings {
            project: ProjectLookup::InFront {
                fallback: Some(
                    aria_settings::Directory::new(directory.path().join("fallback")).unwrap(),
                ),
            },
            ..settings()
        };
        let failure = DictationError::Transcription(TranscriptionError::NoNativeStream);
        let presses = [
            (Some(Path::new("/work/a")), Ok(())),
            (Some(Path::new("/work/b")), Ok(())),
            (None, Err(&failure)),
        ];
        for (project, result) in presses {
            let mut recording = RecordingReader::from_samples(&[0.25; 1_600]);
            history.start(&settings);
            history.segment(Utterance::anonymous("words"));
            history.finish(
                &mut recording,
                FinishedPress {
                    project,
                    ..ended(result)
                },
            );
        }

        let mut found = entries(&saved);
        found.sort_by_key(|entry| entry.id);
        let projects: Vec<_> = found.into_iter().map(|entry| entry.project).collect();
        assert_eq!(
            projects,
            [Some("/work/a".into()), Some("/work/b".into()), None]
        );
    }

    #[test]
    fn served_by_replaces_the_engine_history_was_built_with() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "server", 1_600);
        history.start(&DictationSettings {
            source: HistorySource::Relay,
            ..settings()
        });
        history.served_by("parakeet");
        history.completed(Utterance::anonymous("from relay"));
        history.finish(&mut recording, ended(Ok(())));
        let entry = &entries(&saved)[0];
        assert_eq!(entry.source, HistorySource::Relay);
        assert_eq!(entry.dictation().unwrap().engine, "parakeet");
    }

    #[test]
    fn unavailable_storage_warns_without_failing_successful_dictation() {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join(".aria"), "blocked").unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "test", 1_600);
        history.start(&settings());
        history.completed(Utterance::anonymous("delivered words"));
        assert_eq!(
            history.finish(&mut recording, ended(Ok(()))),
            HistoryRecord::NotSaved
        );
        assert_eq!(
            *saved.subscribe_health().borrow(),
            HistoryHealth::Unavailable
        );
        assert!(saved.warning.lock().unwrap().is_some());
        assert!(matches!(
            saved.list(HistoryQuery {
                section: None,
                query: String::new(),
                before_id: None,
                limit: 100,
                collapse_chats: false,
            }),
            Err(HistoryError::Unavailable)
        ));
    }

    #[test]
    fn oversized_transcript_warns_instead_of_saving_truncated_text() {
        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "test", 1_600);
        history.start(&settings());
        history.segment(Utterance::anonymous("partial"));
        history.completed(Utterance::anonymous(&"x".repeat(MAX_ENTRY_BYTES + 1)));
        assert_eq!(
            history.finish(&mut recording, ended(Ok(()))),
            HistoryRecord::NotSaved
        );
        let page = saved
            .list(HistoryQuery {
                section: None,
                query: String::new(),
                before_id: None,
                limit: 100,
                collapse_chats: false,
            })
            .unwrap();
        assert!(page.entries.is_empty());
        assert!(page.warning.is_some());
        assert_eq!(*saved.subscribe_health().borrow(), HistoryHealth::Healthy);
    }

    #[test]
    fn a_write_failure_on_an_open_store_reports_not_saved_and_marks_unhealthy() {
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir().unwrap();
        let (saved, mut history, mut recording) = history(directory.path(), "test", 1_600);
        let history_dir = directory.path().join(".aria/history");
        let health = saved.subscribe_health();
        assert_eq!(*health.borrow(), HistoryHealth::Healthy);

        // Block journal creation in DELETE journal mode so SQLite INSERT fails.
        std::fs::set_permissions(&history_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
        history.start(&settings());
        history.completed(Utterance::anonymous("cannot commit"));
        let record = history.finish(&mut recording, ended(Ok(())));
        let warning_recorded = saved.warning.lock().unwrap().is_some();

        let maintenance = saved.maintenance(None).unwrap();
        let _ = saved.list(HistoryQuery {
            section: None,
            query: String::new(),
            before_id: None,
            limit: 10,
            collapse_chats: false,
        });
        let health_after_reads = *health.borrow();

        std::fs::set_permissions(&history_dir, std::fs::Permissions::from_mode(0o700)).unwrap();

        assert_eq!(record, HistoryRecord::NotSaved);
        assert_eq!(maintenance, MaintenanceOutcome::Idle);
        assert_eq!(health_after_reads, HistoryHealth::Unavailable);
        assert!(warning_recorded);

        history.start(&settings());
        history.completed(Utterance::anonymous("commits now"));
        assert_eq!(
            history.finish(&mut recording, ended(Ok(()))),
            HistoryRecord::Saved
        );
        assert_eq!(*health.borrow(), HistoryHealth::Healthy);
    }
}
