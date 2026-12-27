//! The chat folder record: the folder each named chat runs in. It lives
//! apart from the resume record, so a new assistant session, a failed resume,
//! or the resume record's cap never loses the folder.

use std::borrow::{Borrow, Cow};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use aria_settings::config::AssistantId;
use aria_settings::{ChatKey, ChatName};
use serde::{Deserialize, Serialize};

use super::sessions::{RecordError, lock, read_records, write_records};
use super::{SessionKey, SessionStore};

/// Twice history's cap on asks. Every ask marks its chat used, so every
/// chat that history shows keeps its folder, with room left for chats
/// asked while history was off.
const MAX_RECORDS: usize = 1_000;

const RECORD: &str = "chat folder record";

const DEFAULT_NAME_CHARS: usize = 40;

/// Leaves room under a chat name's byte limit for a numeric suffix.
const DEFAULT_NAME_BYTES: usize = 120;

pub struct ChatFolders {
    path: PathBuf,
    lock: Mutex<()>,
}

#[derive(Serialize, Deserialize)]
struct FolderRecord {
    #[serde(flatten)]
    key: SessionKey,
    workdir: PathBuf,
    /// The history entry of the transcript the chat is about, which takes the
    /// chat with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    transcript: Option<u64>,
    /// How often words had been taken out of the transcript as the chat began.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    erasures: Option<u64>,
    /// [`AboutTranscript::read`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    read: Option<String>,
    /// History has had asks of the chat. Without this, a chat that never
    /// reached history would count as one whose asks all expired.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    saved: bool,
}

impl FolderRecord {
    fn new(key: SessionKey, workdir: &Path, about: Option<AboutTranscript>) -> Self {
        let (transcript, erasures, read) = match about {
            Some(about) => (Some(about.entry), Some(about.erasures), about.read),
            None => (None, None, None),
        };
        Self {
            key,
            workdir: workdir.to_path_buf(),
            transcript,
            erasures,
            read,
            saved: false,
        }
    }

    fn about(&self) -> Option<AboutTranscript> {
        Some(AboutTranscript {
            entry: self.transcript?,
            erasures: self.erasures.unwrap_or(0),
            read: self.read.clone(),
        })
    }
}

/// A transcript as a chat about it began.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AboutTranscript {
    /// Its history entry.
    pub entry: u64,
    /// How often words had been taken out of it.
    pub erasures: u64,
    /// Names the text that the assistant read last, in a chat about the whole
    /// transcript.
    pub read: Option<String>,
}

impl ChatFolders {
    pub fn open(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            lock: Mutex::new(()),
        }
    }

    /// The folder the chat runs in, or `None` when it has no record. It
    /// also marks the record used, so the cap drops it last.
    pub fn recall(&self, key: &SessionKey) -> Result<Option<PathBuf>, RecordError> {
        let _lock = lock(&self.lock);
        let mut records = read_records::<FolderRecord>(&self.path, RECORD)?;
        let Some(index) = records.iter().position(|record| record.key == *key) else {
            return Ok(None);
        };
        let workdir = records[index].workdir.clone();
        if index + 1 < records.len() {
            let used = records.remove(index);
            records.push(used);
            write_records(&self.path, RECORD, &records)?;
        }
        Ok(Some(workdir))
    }

    /// Records `workdir` and `about` for a chat with no folder and answers the
    /// chat's folder, with the chats whose records the cap dropped. A chat that
    /// already has a folder keeps it, so two first asks racing under one name
    /// share a folder.
    pub fn start(
        &self,
        key: SessionKey,
        workdir: &Path,
        about: Option<AboutTranscript>,
    ) -> Result<(PathBuf, Vec<SessionKey>), RecordError> {
        let _lock = lock(&self.lock);
        let mut records = read_records::<FolderRecord>(&self.path, RECORD)?;
        let started = match records.iter().position(|record| record.key == key) {
            Some(index) => records.remove(index),
            None => FolderRecord::new(key, workdir, about),
        };
        let workdir = started.workdir.clone();
        records.push(started);
        let dropped = drop_excess(&mut records);
        write_records(&self.path, RECORD, &records)?;
        Ok((workdir, dropped))
    }

    /// Starts a chat named after `question` and answers the name, with the
    /// chats whose records the cap dropped. A number follows the name when
    /// another chat has it.
    pub fn start_new(
        &self,
        assistant_id: AssistantId,
        question: &str,
        workdir: &Path,
        about: Option<AboutTranscript>,
    ) -> Result<(ChatName, Vec<SessionKey>), StartError> {
        let (chat, dropped) =
            self.start_new_with(assistant_id, question, workdir, about, |next| next())?;
        Ok((chat.name, dropped))
    }

    pub fn start_new_with<R: Borrow<ChatKey>>(
        &self,
        assistant_id: AssistantId,
        question: &str,
        workdir: &Path,
        about: Option<AboutTranscript>,
        reserve: impl FnOnce(&mut dyn FnMut() -> Option<ChatKey>) -> Option<R>,
    ) -> Result<(R, Vec<SessionKey>), StartError> {
        let base = default_name(question);
        let _lock = lock(&self.lock);
        let mut records = read_records::<FolderRecord>(&self.path, RECORD)?;
        let names = records
            .iter()
            .filter(|record| record.key.assistant_id == assistant_id.name())
            .map(|record| record.key.name.as_str())
            .collect::<HashSet<_>>();
        let mut candidates = std::iter::once(Cow::Borrowed(base.as_str()))
            .chain((2..=usize::MAX).map(|n| Cow::Owned(format!("{base} {n}"))));
        let free = reserve(&mut || {
            let candidate = candidates.find(|name| !names.contains(name.as_ref()))?;
            Some(ChatKey {
                assistant_id,
                name: ChatName::new(&candidate).ok()?,
            })
        })
        .ok_or(StartError::NoFreeName)?;
        let key = SessionKey::named(free.borrow());
        records.push(FolderRecord::new(key, workdir, about));
        let dropped = drop_excess(&mut records);
        write_records(&self.path, RECORD, &records)?;
        Ok((free, dropped))
    }

    pub fn rename(&self, old: &SessionKey, new: SessionKey) -> Result<(), RenameError> {
        let _lock = lock(&self.lock);
        let mut records = read_records::<FolderRecord>(&self.path, RECORD)?;
        if records.iter().any(|record| record.key == new) {
            return Err(RenameError::Taken);
        }
        let record = records
            .iter_mut()
            .find(|record| record.key == *old)
            .ok_or(RenameError::Unknown)?;
        record.key = new;
        write_records(&self.path, RECORD, &records)?;
        Ok(())
    }

    /// What the chat is about, or `None` when that is no transcript.
    pub fn about(&self, key: &SessionKey) -> Result<Option<AboutTranscript>, RecordError> {
        let _lock = lock(&self.lock);
        let records = read_records::<FolderRecord>(&self.path, RECORD)?;
        let record = records.iter().find(|record| record.key == *key);
        Ok(record.and_then(FolderRecord::about))
    }

    /// Records [`AboutTranscript::read`].
    pub fn mark_read(&self, key: &SessionKey, text: &str) -> Result<(), RecordError> {
        self.change(key, |record| {
            let is_new = record.read.as_deref() != Some(text);
            record.read = Some(text.to_owned());
            is_new
        })
    }

    pub fn mark_saved(&self, key: &SessionKey) -> Result<(), RecordError> {
        self.change(key, |record| !std::mem::replace(&mut record.saved, true))
    }

    pub fn forget_matching<E: From<RecordError>>(
        &self,
        sessions: &SessionStore,
        mut forget: impl FnMut(&SessionKey, bool, Option<AboutTranscript>) -> Result<bool, E>,
    ) -> Result<bool, E> {
        let _lock = lock(&self.lock);
        let mut records = read_records::<FolderRecord>(&self.path, RECORD)?;
        let mut forgotten = HashSet::new();
        let sweep = records.iter().try_for_each(|record| {
            if forget(&record.key, record.saved, record.about())? {
                forgotten.insert(record.key.clone());
            }
            Ok(())
        });
        if !forgotten.is_empty() {
            // Until the resume ids are gone the folders must still identify them
            // for the next sweep, even if a write fails.
            sessions.forget_matching(|key| forgotten.contains(key))?;
            records.retain(|record| !forgotten.contains(&record.key));
            write_records(&self.path, RECORD, &records)?;
        }
        sweep.map(|()| !forgotten.is_empty())
    }

    /// `change` answers whether it changed the chat's record.
    fn change(
        &self,
        key: &SessionKey,
        change: impl FnOnce(&mut FolderRecord) -> bool,
    ) -> Result<(), RecordError> {
        let _lock = lock(&self.lock);
        let mut records = read_records::<FolderRecord>(&self.path, RECORD)?;
        let record = records.iter_mut().find(|record| record.key == *key);
        if record.is_some_and(change) {
            write_records(&self.path, RECORD, &records)?;
        }
        Ok(())
    }

    /// Answers whether the chat had a record.
    pub fn forget(&self, key: &SessionKey) -> Result<bool, RecordError> {
        let _lock = lock(&self.lock);
        let mut records = read_records::<FolderRecord>(&self.path, RECORD)?;
        let before = records.len();
        records.retain(|record| record.key != *key);
        write_records(&self.path, RECORD, &records)?;
        Ok(records.len() < before)
    }
}

fn drop_excess(records: &mut Vec<FolderRecord>) -> Vec<SessionKey> {
    let excess = records.len().saturating_sub(MAX_RECORDS);
    records.drain(..excess).map(|record| record.key).collect()
}

#[derive(Debug, thiserror::Error)]
pub enum StartError {
    #[error("every name for the new chat is taken")]
    NoFreeName,
    #[error(transparent)]
    Record(#[from] RecordError),
}

#[derive(Debug, thiserror::Error)]
pub enum RenameError {
    #[error("another chat of that assistant already has the name")]
    Taken,
    #[error("no chat has that name yet")]
    Unknown,
    #[error(transparent)]
    Record(#[from] RecordError),
}

/// The first line of `question` with its spaces collapsed, cut at a word, and
/// never starting with `/`, which names a folder's own chat.
fn default_name(question: &str) -> String {
    let line = question
        .lines()
        .find(|line| !line.trim().is_empty())
        .unwrap_or("");
    let words = line
        .split_whitespace()
        .map(|word| word.chars().filter(|c| !c.is_control()).collect::<String>())
        .filter(|word| !word.is_empty());
    let mut name = String::new();
    for word in words {
        let joined = name.chars().count() + usize::from(!name.is_empty()) + word.chars().count();
        if joined > DEFAULT_NAME_CHARS {
            if name.is_empty() {
                name = word.chars().take(DEFAULT_NAME_CHARS).collect();
            }
            break;
        }
        if !name.is_empty() {
            name.push(' ');
        }
        name.push_str(&word);
    }
    while name.len() > DEFAULT_NAME_BYTES {
        name.pop();
    }
    let name = name.trim_start_matches('/').trim();
    if name.is_empty() { "Chat" } else { name }.to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn key(name: usize) -> SessionKey {
        SessionKey {
            assistant_id: "claude-code".to_owned(),
            name: name.to_string(),
        }
    }

    #[test]
    fn the_record_drops_the_chat_used_longest_ago() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("chat-folders.json");
        let full = (0..MAX_RECORDS)
            .map(|name| FolderRecord::new(key(name), Path::new(&format!("/work/{name}")), None))
            .collect::<Vec<_>>();
        write_records(&path, RECORD, &full).unwrap();
        let store = ChatFolders::open(&path);

        store.recall(&key(0)).unwrap();
        store
            .start(key(MAX_RECORDS), Path::new("/work/newest"), None)
            .unwrap();

        assert_eq!(
            store.recall(&key(0)).unwrap(),
            Some(PathBuf::from("/work/0"))
        );
        assert_eq!(store.recall(&key(1)).unwrap(), None);
        assert_eq!(
            read_records::<FolderRecord>(&path, RECORD).unwrap().len(),
            MAX_RECORDS
        );
    }

    fn opened() -> (tempfile::TempDir, ChatFolders) {
        let directory = tempfile::tempdir().unwrap();
        let store = ChatFolders::open(directory.path().join("chat-folders.json"));
        (directory, store)
    }

    fn named(name: &str) -> SessionKey {
        SessionKey::named(&ChatKey {
            assistant_id: AssistantId::ClaudeCode,
            name: ChatName::new(name).unwrap(),
        })
    }

    #[test]
    fn a_full_record_still_has_a_free_name_before_eviction() {
        let (_directory, store) = opened();
        let full = (1..=MAX_RECORDS)
            .map(|n| {
                let key = if n == 1 {
                    named("Chat")
                } else {
                    named(&format!("Chat {n}"))
                };
                FolderRecord::new(key, Path::new("/work"), None)
            })
            .collect::<Vec<_>>();
        write_records(&store.path, RECORD, &full).unwrap();

        let start = || {
            store
                .start_new(AssistantId::ClaudeCode, "Chat", Path::new("/work"), None)
                .unwrap()
                .0
        };
        assert_eq!(start().as_str(), format!("Chat {}", MAX_RECORDS + 1));
        assert_eq!(start().as_str(), "Chat");
    }

    #[test]
    fn a_failed_resume_cleanup_keeps_the_chats_identifiable_for_the_next_sweep() {
        let (directory, folders) = opened();
        let path = directory.path().join("sessions");
        let sessions = SessionStore::open(&path);
        let chat = named("trip");
        let workdir = Path::new("/work");
        folders.start(chat.clone(), workdir, None).unwrap();
        std::fs::create_dir(&path).unwrap();

        let sweep = || folders.forget_matching(&sessions, |_, _, _| Ok::<_, RecordError>(true));
        assert!(sweep().is_err());
        assert_eq!(folders.recall(&chat).unwrap().as_deref(), Some(workdir));
        std::fs::remove_dir(path).unwrap();
        assert!(sweep().unwrap());
        assert_eq!(folders.recall(&chat).unwrap(), None);
    }

    #[test]
    fn a_renamed_chat_keeps_its_folder_under_the_new_name_only() {
        let (_directory, store) = opened();
        store
            .start(named("trip"), Path::new("/work/trip"), None)
            .unwrap();
        store
            .start(named("other"), Path::new("/work/other"), None)
            .unwrap();

        store.rename(&named("trip"), named("Weekend")).unwrap();

        assert_eq!(
            store.recall(&named("Weekend")).unwrap().as_deref(),
            Some(Path::new("/work/trip"))
        );
        assert_eq!(store.recall(&named("trip")).unwrap(), None);
        assert!(matches!(
            store.rename(&named("Weekend"), named("other")),
            Err(RenameError::Taken)
        ));
        assert!(matches!(
            store.rename(&named("trip"), named("again")),
            Err(RenameError::Unknown)
        ));
    }

    #[test]
    fn a_new_chat_takes_its_questions_words_and_a_number_when_they_are_taken() {
        let (_directory, store) = opened();
        let start = |question| {
            store
                .start_new(AssistantId::ClaudeCode, question, Path::new("/work"), None)
                .unwrap()
                .0
        };

        assert_eq!(start("Plan the trip").as_str(), "Plan the trip");
        assert_eq!(start("Plan the trip").as_str(), "Plan the trip 2");
        assert_eq!(start("  plan   the trip ").as_str(), "plan the trip");
        assert_eq!(
            store.recall(&named("Plan the trip 2")).unwrap().as_deref(),
            Some(Path::new("/work"))
        );
    }

    #[test]
    fn a_default_name_is_the_first_line_cut_at_a_word() {
        assert_eq!(
            default_name("\n  When is\tlunch?\nAnd dinner?"),
            "When is lunch?"
        );
        assert_eq!(
            default_name("Could you explain how the history store migrates its schema"),
            "Could you explain how the history store"
        );
        assert_eq!(default_name(&"x".repeat(50)), "x".repeat(40));
        assert_eq!(default_name("é".repeat(70).as_str()).len(), 80);
        assert_eq!(default_name("/tmp please"), "tmp please");
        for empty in ["", "   ", "\n\n", "/"] {
            assert_eq!(default_name(empty), "Chat", "{empty:?}");
        }
    }

    #[test]
    fn a_started_chat_keeps_the_folder_it_started_in() {
        let (_directory, store) = opened();

        let (first, _) = store.start(key(1), Path::new("/work/first"), None).unwrap();
        let (second, _) = store
            .start(key(1), Path::new("/work/second"), None)
            .unwrap();

        assert_eq!(first, Path::new("/work/first"));
        assert_eq!(second, Path::new("/work/first"));
        assert_eq!(
            store.recall(&key(1)).unwrap().as_deref(),
            Some(Path::new("/work/first"))
        );
    }
}
