use std::borrow::Borrow;
use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{
    Arc, Mutex, MutexGuard, PoisonError, RwLock, RwLockReadGuard, RwLockWriteGuard, TryLockError,
    Weak,
};

use aria_assistant::chat::{AboutTranscript, ChatFolders, RecordError, SessionKey, SessionStore};
use aria_kit::cancel::CancelToken;
use aria_primitives::error_chain;
use aria_settings::config::AssistantId;
use aria_settings::{ChatKey, Quote};
use aria_voice::history::{HistoryError, Store, TextMark};

use super::error::ChatError;

/// Resume ids outlive the daemon and a reboot, like the assistants' own history.
pub(super) const SESSION_FILE: &str = "chat-session.json";
/// A file of its own, because a daemon from before chat folders
/// requires a resume id in every record of the session file.
pub(super) const CHAT_FOLDERS_FILE: &str = "chat-folders.json";

/// What the daemon keeps of each chat beside its asks in history.
pub(in crate::daemon) struct ChatRecords {
    pub(super) sessions: SessionStore,
    /// The folder each named chat runs in, kept from its first ask.
    pub(super) folders: ChatFolders,
    held: Mutex<HashMap<SessionKey, About>>,
    reserved: Reservations,
    runs: Mutex<Vec<Arc<Running>>>,
    /// Read by each ask until it is saved, and written by a clear.
    asking: RwLock<()>,
}

impl ChatRecords {
    /// The records lie beside the settings file.
    pub(in crate::daemon) fn open(settings: &Path) -> Self {
        Self {
            sessions: SessionStore::open(settings.with_file_name(SESSION_FILE)),
            folders: ChatFolders::open(settings.with_file_name(CHAT_FOLDERS_FILE)),
            held: Mutex::default(),
            reserved: Reservations::default(),
            runs: Mutex::default(),
            asking: RwLock::default(),
        }
    }

    /// Starts a chat named after `named_after`. The records keep what it is
    /// about, so its transcript can take it along. Fails as
    /// [`HistoryError::Missing`] when the transcript lost words since, which
    /// `is_current` says, because the name can be from those.
    pub(super) fn start(
        &self,
        assistant_id: AssistantId,
        named_after: &str,
        workdir: &Path,
        about: About,
        is_current: impl FnOnce(TextMark) -> Result<bool, HistoryError>,
    ) -> Result<Reservation, ChatError> {
        // Held until both records say the same, or a look at the outdated
        // chats in between would take this one for an older one.
        let mut held = self.held();
        if let Some(transcript) = about.transcript
            && !is_current(transcript).map_err(ChatError::History)?
        {
            return Err(ChatError::History(HistoryError::Missing));
        }
        let (chat, dropped) = self.folders.start_new_with(
            assistant_id,
            named_after,
            workdir,
            about.record(),
            |next| self.reserved.first_free(next),
        )?;
        let_go(&mut held, dropped);
        let key = SessionKey::named(&chat);
        // Reusing a name must not resume the previous chat.
        if let Err(error) = self.sessions.forget(&key) {
            if let Err(error) = self.folders.forget(&key) {
                tracing::warn!(error = %error_chain(&error), "a chat that couldn't start kept its folder");
            }
            return Err(error.into());
        }
        held.insert(key, about);
        Ok(chat)
    }

    // A transcript can take the folder away while an ask still waits in its
    // lane. Don't give the name to a new chat until the last ask lets go.
    pub(super) fn reserve(&self, chat: ChatKey) -> Reservation {
        self.reserved.reserve(chat)
    }

    /// Records the folder of a chat that has none, and answers the one it has.
    pub(super) fn start_in(
        &self,
        key: SessionKey,
        workdir: &Path,
        about: &About,
    ) -> Result<PathBuf, RecordError> {
        let mut held = self.held();
        let (workdir, dropped) = self.folders.start(key, workdir, about.record())?;
        let_go(&mut held, dropped);
        Ok(workdir)
    }

    /// What the records say the chat is about. Only this daemon's own chats
    /// have their quote here.
    pub(super) fn about(&self, chat: &ChatKey) -> Result<Option<About>, RecordError> {
        let key = SessionKey::named(chat);
        if let Some(about) = self.held().get(&key) {
            return Ok(Some(about.clone()));
        }
        Ok(self.folders.about(&key)?.map(About::from))
    }

    /// Keeps the assistant session that goes on with a chat, and what it read.
    /// Keeps neither once `is_over`, so a late reply leaves nothing to resume.
    pub(super) fn go_on(
        &self,
        key: SessionKey,
        resume: &str,
        about: &About,
        is_over: impl FnOnce() -> bool,
    ) -> Result<(), RecordError> {
        let mut held = self.held();
        if is_over() {
            return Ok(());
        }
        self.sessions.record(key.clone(), resume)?;
        if let Some(read) = &about.read {
            self.folders.mark_read(&key, read)?;
            held.insert(key, about.clone());
        }
        Ok(())
    }

    /// Hold it from before an ask reads what its chat is about until the ask is
    /// saved. It waits for a clear.
    pub(super) fn asking(&self) -> RwLockReadGuard<'_, ()> {
        self.asking.read().unwrap_or_else(PoisonError::into_inner)
    }

    /// Hold it while history loses its chats, so no ask saves one again. `None`
    /// while one is asked.
    pub(in crate::daemon) fn clearing(&self) -> Option<RwLockWriteGuard<'_, ()>> {
        match self.asking.try_write() {
            Ok(guard) => Some(guard),
            Err(TryLockError::Poisoned(error)) => Some(error.into_inner()),
            Err(TryLockError::WouldBlock) => None,
        }
    }

    /// Lists a run until it ends. [`Self::forget_outdated`] ends it once the
    /// text of `made_from` went. `chat` is the named chat it answers in.
    pub(super) fn run(&self, chat: Option<&ChatKey>, made_from: Option<TextMark>) -> Run<'_> {
        let running = Arc::new(Running {
            chat: chat.map(SessionKey::named),
            made_from,
            is_outdated: AtomicBool::new(false),
        });
        self.runs().push(Arc::clone(&running));
        Run {
            records: self,
            running,
        }
    }

    /// Returns whether the chat had a folder.
    pub(in crate::daemon) fn forget(&self, chat: &ChatKey) -> Result<bool, RecordError> {
        let mut held = self.held();
        let key = SessionKey::named(chat);
        held.remove(&key);
        self.sessions.forget(&key)?;
        self.folders.forget(&key)
    }

    /// Forgets a chat that got a folder after its transcript took it along. A
    /// new chat can have its name by then.
    pub(super) fn forget_late(
        &self,
        chat: &ChatKey,
        transcript: TextMark,
    ) -> Result<(), RecordError> {
        let key = SessionKey::named(chat);
        let mut held = self.held();
        if held
            .get(&key)
            .is_some_and(|about| about.transcript != Some(transcript))
        {
            return Ok(());
        }
        held.insert(key.clone(), About::on(transcript));
        self.sessions.forget(&key)?;
        self.folders.forget(&key).map(drop)
    }

    /// Ends each run and forgets each chat whose transcript was deleted or lost
    /// words since it began, however that happened. They could bring them back.
    pub(in crate::daemon) fn forget_outdated(&self, history: &Store) -> Result<(), OutdatedError> {
        let runs = self.runs().clone();
        for run in runs {
            if let Some(made_from) = run.made_from
                && !history.is_current(made_from)?
            {
                run.is_outdated.store(true, Ordering::Release);
            }
        }
        let mut held = self.held();
        self.folders
            .forget_matching(&self.sessions, |key, _, about| {
                let Some(about) = about else {
                    return Ok(false);
                };
                let started = TextMark::new(about.entry, about.erasures);
                if history.is_current(started)? {
                    return Ok(false);
                }
                held.insert(key.clone(), About::on(started));
                Ok(true)
            })
            .map(drop)
    }

    /// Forgets each chat whose last ask expired, and answers whether there was
    /// one. A chat's name can quote what it is about.
    pub(in crate::daemon) fn forget_expired(&self, history: &Store) -> Result<bool, OutdatedError> {
        let mut held = self.held();
        let mut there = None;
        self.folders
            .forget_matching(&self.sessions, |key, saved, about| {
                if !saved {
                    return Ok(false);
                }
                let kept = match &there {
                    Some(kept) => kept,
                    None => {
                        // An ask under way is about to save the chat again.
                        let mut kept: HashSet<_> = self
                            .runs()
                            .iter()
                            .filter_map(|it| it.chat.clone())
                            .collect();
                        kept.extend(history.chats()?.iter().map(SessionKey::named));
                        there.insert(kept)
                    }
                };
                if kept.contains(key) {
                    return Ok(false);
                }
                if let Some(current) = held.get_mut(key) {
                    if current.transcript.is_some() {
                        current.quote = None;
                    } else {
                        held.remove(key);
                    }
                } else if let Some(about) = about {
                    held.insert(key.clone(), About::from(about));
                }
                Ok(true)
            })
    }

    /// Each change is one insert or remove, so a panic leaves the map whole.
    pub(super) fn held(&self) -> MutexGuard<'_, HashMap<SessionKey, About>> {
        self.held.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Each change is one push or remove, so a panic leaves the list whole.
    fn runs(&self) -> MutexGuard<'_, Vec<Arc<Running>>> {
        self.runs.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

type Names = HashMap<Arc<ChatKey>, Weak<Reserved>>;

#[derive(Clone, Default)]
struct Reservations(Arc<Mutex<Names>>);

impl Reservations {
    fn reserve(&self, chat: ChatKey) -> Reservation {
        let mut names = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if let Some(current) = names.get(&chat).and_then(Weak::upgrade) {
            return Reservation(current);
        }
        self.insert(&mut names, chat)
    }

    fn first_free(&self, next: &mut dyn FnMut() -> Option<ChatKey>) -> Option<Reservation> {
        let mut names = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        let chat = std::iter::from_fn(next).find(|chat| !names.contains_key(chat))?;
        Some(self.insert(&mut names, chat))
    }

    fn insert(&self, names: &mut Names, chat: ChatKey) -> Reservation {
        let reserved = Arc::new(Reserved {
            chat: Arc::new(chat),
            names: self.clone(),
        });
        names.insert(Arc::clone(&reserved.chat), Arc::downgrade(&reserved));
        Reservation(reserved)
    }
}

struct Reserved {
    chat: Arc<ChatKey>,
    names: Reservations,
}

impl Drop for Reserved {
    fn drop(&mut self) {
        let mut names = self.names.0.lock().unwrap_or_else(PoisonError::into_inner);
        // A follow-up can replace the dead weak pointer before Drop gets the lock.
        if names
            .get(&self.chat)
            .is_some_and(|it| std::ptr::eq(it.as_ptr(), self))
        {
            names.remove(&self.chat);
        }
    }
}

#[derive(Clone)]
pub(super) struct Reservation(Arc<Reserved>);

impl std::ops::Deref for Reservation {
    type Target = ChatKey;

    fn deref(&self) -> &Self::Target {
        &self.0.chat
    }
}

impl Borrow<ChatKey> for Reservation {
    fn borrow(&self) -> &ChatKey {
        self
    }
}

impl std::fmt::Debug for Reservation {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        self.0.chat.fmt(formatter)
    }
}

struct Running {
    chat: Option<SessionKey>,
    made_from: Option<TextMark>,
    is_outdated: AtomicBool,
}

/// What an assistant works on now.
pub(super) struct Run<'a> {
    records: &'a ChatRecords,
    running: Arc<Running>,
}

impl Run<'_> {
    /// `cancel`, or the run's text went.
    pub(super) fn cancellation(&self, cancel: &CancelToken) -> CancelToken {
        let (running, cancel) = (Arc::clone(&self.running), cancel.clone());
        CancelToken::from_fn(move || {
            running.is_outdated.load(Ordering::Acquire) || cancel.is_cancelled()
        })
    }
}

impl Drop for Run<'_> {
    fn drop(&mut self) {
        self.records
            .runs()
            .retain(|run| !Arc::ptr_eq(run, &self.running));
    }
}

/// Lets go of the quotes of chats that lost their folder record. A chat about a
/// transcript stays known as one, since a client can still have it open, and an
/// erasure must still end it.
fn let_go(held: &mut HashMap<SessionKey, About>, dropped: Vec<SessionKey>) {
    for key in dropped {
        if let Entry::Occupied(mut about) = held.entry(key) {
            if about.get().transcript.is_some() {
                about.get_mut().quote = None;
            } else {
                about.remove();
            }
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub(in crate::daemon) enum OutdatedError {
    #[error(transparent)]
    Record(#[from] RecordError),
    #[error(transparent)]
    History(#[from] HistoryError),
}

/// What a chat is about.
#[derive(Clone, Default)]
pub(super) struct About {
    /// The quote this daemon sent last in the chat.
    pub(super) quote: Option<Quote>,
    /// Only a transcript takes its chats with it.
    pub(super) transcript: Option<TextMark>,
    /// [`AboutTranscript::read`].
    pub(super) read: Option<String>,
}

impl About {
    fn on(transcript: TextMark) -> Self {
        Self {
            transcript: Some(transcript),
            ..Self::default()
        }
    }

    fn record(&self) -> Option<AboutTranscript> {
        self.transcript.map(|transcript| AboutTranscript {
            entry: transcript.entry(),
            erasures: transcript.erasures(),
            read: self.read.clone(),
        })
    }
}

impl From<AboutTranscript> for About {
    fn from(about: AboutTranscript) -> Self {
        Self {
            read: about.read,
            ..Self::on(TextMark::new(about.entry, about.erasures))
        }
    }
}

#[cfg(test)]
impl From<ChatKey> for Reservation {
    fn from(chat: ChatKey) -> Self {
        Reservations::default().reserve(chat)
    }
}

#[cfg(test)]
impl ChatRecords {
    pub(in crate::daemon) fn start_for_tests(
        &self,
        named_after: &str,
        workdir: &Path,
        transcript: Option<TextMark>,
    ) -> ChatKey {
        let about = About {
            quote: None,
            transcript,
            read: None,
        };
        let assistant_id = AssistantId::ClaudeCode;
        let chat = self
            .start(assistant_id, named_after, workdir, about, |_| Ok(true))
            .unwrap();
        let key = SessionKey::named(&chat);
        self.sessions.record(key, "resume").unwrap();
        (*chat).clone()
    }

    pub(in crate::daemon) fn knows_for_tests(&self, chat: &ChatKey) -> bool {
        let key = SessionKey::named(chat);
        self.sessions.recall(&key).unwrap().is_some()
            || self.folders.recall(&key).unwrap().is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn waiting_asks_share_a_name_until_the_last_one_leaves() {
        let directory = tempfile::tempdir().unwrap();
        let records = ChatRecords::open(&directory.path().join("settings.toml"));
        let start = || {
            records
                .start(
                    AssistantId::ClaudeCode,
                    "trip",
                    directory.path(),
                    About::default(),
                    |_| Ok(true),
                )
                .unwrap()
        };
        let first = start();
        let waiting = records.reserve((*first).clone());
        assert!(Arc::ptr_eq(&first.0, &waiting.0));
        records.forget(&first).unwrap();
        drop(first);
        let later = records.reserve((*waiting).clone());
        assert!(Arc::ptr_eq(&waiting.0, &later.0));
        drop(waiting);
        assert_eq!(start().name.as_str(), "trip 2");
        drop(later);
        assert!(records.reserved.0.lock().unwrap().is_empty());
        assert_eq!(start().name.as_str(), "trip");
    }

    #[test]
    fn a_last_drop_cannot_release_a_follow_up_that_arrived_during_the_drop() {
        let directory = tempfile::tempdir().unwrap();
        let records = ChatRecords::open(&directory.path().join("settings.toml"));
        let chat = records.start_for_tests("trip", directory.path(), None);
        records.forget(&chat).unwrap();
        let first = records.reserve(chat.clone());
        // Stop between the last strong reference going away and its destructor.
        let retiring = Arc::into_inner(first.0).unwrap();
        let waiting = records.reserve(chat);
        drop(retiring);

        let other = records.start_for_tests("trip", directory.path(), None);
        assert_eq!(other.name.as_str(), "trip 2");
        drop(waiting);
        let reused = records.start_for_tests("trip", directory.path(), None);
        assert_eq!(reused.name.as_str(), "trip");
    }

    #[test]
    fn a_chat_whose_folder_record_was_dropped_keeps_no_quote() {
        let directory = tempfile::tempdir().unwrap();
        let records = ChatRecords::open(&directory.path().join("settings.toml"));
        let file = directory.path().join(CHAT_FOLDERS_FILE);
        let start = |name: &str, transcript| {
            let about = About {
                quote: Some(Quote::new("Ship Friday.".to_owned()).unwrap()),
                transcript,
                read: None,
            };
            let assistant_id = AssistantId::ClaudeCode;
            records
                .start(assistant_id, name, directory.path(), about, |_| Ok(true))
                .unwrap()
        };
        let plain = start("plain", None);
        let mark = TextMark::new(7, 0);
        let on_transcript = start("transcript", Some(mark));
        // The most folder records there can be, with these two the oldest.
        let mut folders: Vec<serde_json::Value> =
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap();
        for number in folders.len()..1_000 {
            let mut folder = folders[0].clone();
            folder["name"] = format!("chat {number}").into();
            folders.push(folder);
        }
        std::fs::write(&file, serde_json::to_vec(&folders).unwrap()).unwrap();

        let kept = start("kept", None);
        start("newest", None);

        let about = |chat| records.about(chat).unwrap();
        assert!(about(&plain).is_none());
        assert!(about(&kept).unwrap().quote.is_some());
        let left = about(&on_transcript).unwrap();
        assert!(left.quote.is_none());
        assert_eq!(left.transcript, Some(mark), "an erasure can still end it");
    }

    #[test]
    fn a_chat_whose_transcript_lost_words_meanwhile_leaves_no_name() {
        let directory = tempfile::tempdir().unwrap();
        let records = ChatRecords::open(&directory.path().join("settings.toml"));
        let about = About::on(TextMark::new(7, 0));

        let started = records.start(
            AssistantId::ClaudeCode,
            "quartz",
            directory.path(),
            about,
            |_| Ok(false),
        );

        assert!(matches!(
            started,
            Err(ChatError::History(HistoryError::Missing))
        ));
        assert!(!directory.path().join(CHAT_FOLDERS_FILE).exists());
    }
}
