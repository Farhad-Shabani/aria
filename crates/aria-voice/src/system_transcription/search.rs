//! Finds transcripts by any part of what they say.
//!
//! An index beside the sessions copies the text of each transcript's file. Aria
//! can always build it again.

use std::collections::{HashMap, HashSet};
use std::ffi::OsString;
use std::io;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, UNIX_EPOCH};

use aria_platform::sqlite::{self, AtRest, Database, DriftedMode, Ownership, Policy};
use aria_primitives::cancel::CancelToken;
use rusqlite::{Transaction, params};

use super::sessions::{DIRECTORY, configure, journal_of};
use crate::transcript_file;

pub(super) const FILE: &str = "search.db";
/// Raise it when the tables or the way text is split change. Aria then builds
/// the index again.
const VERSION: u32 = 1;
/// How many letters one entry of the index has.
const GRAM: usize = 3;
/// A longer file isn't a transcript. A day of talk is a tenth of this.
const MAX_FILE_BYTES: i64 = 16 * 1024 * 1024;

const POLICY: Policy = Policy {
    max_bytes: 4 * 1024 * 1024 * 1024,
    busy_timeout: Duration::from_millis(250),
    ownership: Ownership::Exclusive {
        lock: "search.lock",
    },
    drifted_mode: DriftedMode::Refuse,
};

pub struct TranscriptSearch {
    /// `None` once it was closed.
    database: Mutex<Option<Database>>,
    /// How often transcripts were deleted. A look that began before a deletion
    /// may hold the deleted words.
    deletions: AtomicU64,
}

/// Makes the index match the transcripts. It must begin before they are listed,
/// or it couldn't tell that one of them was deleted since.
pub struct Look {
    index: Arc<TranscriptSearch>,
    deletions: u64,
}

impl Look {
    /// Makes the index match the files at `paths`, and drops every other file
    /// from it. Asks `proceed` before each change, and stops at `false` or once
    /// the index is closed.
    pub fn look(
        &self,
        paths: &HashSet<PathBuf>,
        mut proceed: impl FnMut() -> bool,
    ) -> Result<(), sqlite::Error> {
        let index = &self.index;
        let mut proceed = || proceed() && index.lock().is_some();
        let known = index.known()?;
        // If a recording interrupts the look, forget missing files first.
        let mut changed = Vec::new();
        for (path, before) in &known {
            if paths.contains(path)
                && let Ok(stamp) = Stamp::of(path)
            {
                if stamp != *before {
                    changed.push((path, stamp));
                }
                continue;
            }
            if !proceed() {
                return Ok(());
            }
            index.drop_words(std::slice::from_ref(path))?;
        }
        let added = paths
            .iter()
            .filter(|path| !known.contains_key(*path))
            .filter_map(|path| Stamp::of(path).ok().map(|stamp| (path, stamp)));
        for (path, stamp) in changed.into_iter().chain(added) {
            if !proceed() {
                return Ok(());
            }
            let text = if stamp.bytes > MAX_FILE_BYTES {
                String::new()
            } else {
                match transcript_file::read_whole(path) {
                    Ok(text) => text,
                    // Forgotten, so the next look reads it again. The stamp
                    // stays the same once the file can be read.
                    Err(error) => {
                        tracing::warn!(%error, "a transcript can't be searched");
                        index.drop_words(std::slice::from_ref(path))?;
                        continue;
                    }
                }
            };
            if let Err(error) = index.learn(path, stamp, &text, self.deletions) {
                // The old words are wrong even when the new ones don't fit.
                index.drop_words(std::slice::from_ref(path))?;
                return Err(error);
            }
        }
        Ok(())
    }
}

/// What tells one version of a file from the next.
#[derive(Clone, Copy, PartialEq, Eq)]
struct Stamp {
    modified_ns: i64,
    bytes: i64,
}

impl Stamp {
    fn of(path: &Path) -> io::Result<Self> {
        let metadata = path.symlink_metadata()?;
        let modified = metadata.modified()?.duration_since(UNIX_EPOCH);
        Ok(Self {
            modified_ns: modified
                .ok()
                .and_then(|since| i64::try_from(since.as_nanos()).ok())
                .unwrap_or_default(),
            bytes: i64::try_from(metadata.len()).unwrap_or(i64::MAX),
        })
    }
}

impl TranscriptSearch {
    /// Opens the index under `home`, in the folder the sessions made. Replaces
    /// a damaged one, since every word in it is in a file.
    pub fn open(home: &Path, at_rest: &AtRest) -> Result<Self, sqlite::Error> {
        connect(home, at_rest)
            .or_else(|error| {
                if !error.is_damage() {
                    return Err(error);
                }
                tracing::warn!(%error, "the transcript search index is built again");
                Self::remove(home)?;
                connect(home, at_rest)
            })
            .map(|database| Self {
                database: Mutex::new(Some(database)),
                deletions: AtomicU64::new(0),
            })
    }

    pub fn remove(home: &Path) -> Result<(), sqlite::Error> {
        let path = home.join(DIRECTORY).join(FILE);
        for file in [journal_of(&path), path] {
            transcript_file::unlink(&file).map_err(|source| sqlite::Error::Io {
                action: "remove a damaged search index",
                source,
            })?;
        }
        Ok(())
    }

    pub fn begin_look(self: &Arc<Self>) -> Look {
        Look {
            index: Arc::clone(self),
            deletions: self.deletions.load(Ordering::SeqCst),
        }
    }

    /// Lets go of the file and its lock, so it can be removed and opened anew
    /// while a look still has this. It finds and learns nothing from then on.
    pub fn release(&self) {
        *self.lock() = None;
    }

    /// The transcripts that have `needle` anywhere, in any case. Finds nothing
    /// for a single plain letter.
    pub fn find(&self, needle: &str) -> Result<HashSet<PathBuf>, sqlite::Error> {
        let needle = needle.trim().to_lowercase();
        // Every transcript has any one plain letter, and finding that out takes
        // a second.
        if needle.len() < 2 {
            return Ok(HashSet::new());
        }
        let guard = self.lock();
        let Some(database) = &*guard else {
            return Ok(HashSet::new());
        };
        let (statement, terms) = if needle.chars().count() < GRAM {
            let past = format!("{needle}{}", char::MAX);
            (
                "SELECT path FROM files WHERE id IN
                    (SELECT doc FROM places WHERE term>=?1 AND term<?2)",
                vec![needle, past],
            )
        } else {
            (
                "SELECT path FROM files WHERE id IN
                    (SELECT rowid FROM words WHERE words MATCH ?1)",
                vec![format!("\"{}\"", needle.replace('"', "\"\""))],
            )
        };
        let found = database
            .prepare_cached(statement)?
            .query_map(rusqlite::params_from_iter(terms), |row| {
                Ok(PathBuf::from(OsString::from_vec(row.get(0)?)))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(found)
    }

    /// Drops deleted transcripts from the index, either all of them or none.
    pub fn forget(&self, paths: &[PathBuf]) -> Result<(), sqlite::Error> {
        self.deletions.fetch_add(1, Ordering::SeqCst);
        self.drop_words(paths)
    }

    fn drop_words(&self, paths: &[PathBuf]) -> Result<(), sqlite::Error> {
        if paths.is_empty() {
            return Ok(());
        }
        let mut guard = self.lock();
        let Some(database) = &mut *guard else {
            return Ok(());
        };
        let transaction = database.transaction()?;
        for path in paths {
            forget(&transaction, path)?;
        }
        transaction.commit()?;
        Ok(())
    }

    fn learn(
        &self,
        path: &Path,
        stamp: Stamp,
        text: &str,
        deletions: u64,
    ) -> Result<(), sqlite::Error> {
        let mut guard = self.lock();
        let Some(database) = &mut *guard else {
            return Ok(());
        };
        // Words deleted since the look began must not come back, even while
        // their file can't be removed.
        let is_current = self.deletions.load(Ordering::SeqCst) == deletions;
        if !is_current || !Stamp::of(path).is_ok_and(|now| now == stamp) {
            return Ok(());
        }
        let transaction = database.transaction()?;
        forget(&transaction, path)?;
        transaction
            .prepare_cached("INSERT INTO files(path,modified,bytes) VALUES(?1,?2,?3)")?
            .execute(params![
                path.as_os_str().as_bytes(),
                stamp.modified_ns,
                stamp.bytes
            ])?;
        // A needle of one or two letters finds the trigrams that start with it.
        // The spaces let it match at the very end.
        let text = format!("{}  ", text.to_lowercase());
        transaction
            .prepare_cached("INSERT INTO words(rowid,text) VALUES(last_insert_rowid(),?1)")?
            .execute([text])?;
        transaction.commit()?;
        Ok(())
    }

    fn known(&self) -> Result<HashMap<PathBuf, Stamp>, sqlite::Error> {
        let guard = self.lock();
        let Some(database) = &*guard else {
            return Ok(HashMap::new());
        };
        let known = database
            .prepare("SELECT path,modified,bytes FROM files")?
            .query_map([], |row| {
                Ok((
                    PathBuf::from(OsString::from_vec(row.get(0)?)),
                    Stamp {
                        modified_ns: row.get(1)?,
                        bytes: row.get(2)?,
                    },
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;
        Ok(known)
    }

    fn lock(&self) -> MutexGuard<'_, Option<Database>> {
        self.database.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

fn connect(home: &Path, at_rest: &AtRest) -> Result<Database, sqlite::Error> {
    let path = home.join(DIRECTORY).join(FILE);
    let database = Database::open(&path, &POLICY, at_rest, &CancelToken::never())?;
    configure(&database)?;
    let version: u32 = database.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != VERSION {
        // Every word is in a file, so an index of another version has nothing
        // to keep.
        database.execute_batch(&format!(
            "BEGIN;
             DROP TABLE IF EXISTS places;
             DROP TABLE IF EXISTS words;
             DROP TABLE IF EXISTS files;
             CREATE TABLE files(
                id INTEGER PRIMARY KEY, path BLOB NOT NULL UNIQUE,
                modified INTEGER NOT NULL, bytes INTEGER NOT NULL);
             CREATE VIRTUAL TABLE words USING fts5(
                text, tokenize='trigram case_sensitive 1');
             CREATE VIRTUAL TABLE places USING fts5vocab(words,'instance');
             -- Works only on a table that keeps its text, as this one does.
             INSERT INTO words(words,rank) VALUES('secure-delete',1);
             PRAGMA user_version={VERSION};
             COMMIT"
        ))?;
    }
    Ok(database)
}

fn forget(transaction: &Transaction<'_>, path: &Path) -> rusqlite::Result<()> {
    let path = path.as_os_str().as_bytes();
    transaction
        .prepare_cached("DELETE FROM words WHERE rowid=(SELECT id FROM files WHERE path=?1)")?
        .execute([path])?;
    transaction
        .prepare_cached("DELETE FROM files WHERE path=?1")?
        .execute([path])?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    struct Shelf {
        directory: tempfile::TempDir,
        search: Arc<TranscriptSearch>,
    }

    impl Shelf {
        fn new() -> Self {
            let directory = tempfile::tempdir().unwrap();
            let search = open(directory.path());
            Self { directory, search }
        }

        fn write(&self, name: &str, text: &str) -> PathBuf {
            let path = self.directory.path().join("transcripts").join(name);
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            fs::write(&path, text).unwrap();
            path
        }

        fn look(&self, paths: &[&PathBuf]) {
            let paths = paths.iter().map(|path| (*path).clone()).collect();
            self.search.begin_look().look(&paths, || true).unwrap();
        }

        fn finds(&self, needle: &str) -> Vec<String> {
            let mut names: Vec<_> = self
                .search
                .find(needle)
                .unwrap()
                .iter()
                .map(|path| path.file_name().unwrap().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        }
    }

    fn open(directory: &Path) -> Arc<TranscriptSearch> {
        use std::os::unix::fs::PermissionsExt;
        let folder = directory.join(DIRECTORY);
        fs::create_dir_all(&folder).unwrap();
        fs::set_permissions(&folder, fs::Permissions::from_mode(0o700)).unwrap();
        Arc::new(TranscriptSearch::open(directory, &AtRest::for_tests()).unwrap())
    }

    #[test]
    fn any_part_of_a_word_is_found_in_any_case() {
        let shelf = Shelf::new();
        let one = shelf.write(
            "one",
            "[00:00:01] Maya: Unser ÜBERBLICK über das Budget, 100% \"klar\"",
        );
        let two = shelf.write("two", "[00:00:01] Omar: we said ai");
        shelf.look(&[&one, &two]);

        for (needle, names) in [
            ("budg", vec!["one"]),
            ("überblick ÜBER", vec!["one"]),
            ("100% \"klar\"", vec!["one"]),
            ("AI", vec!["two"]),
            ("saidai", vec![]),
            ("* OR budget", vec![]),
            ("  ", vec![]),
            ("a", vec![]),
        ] {
            let names: Vec<_> = names.into_iter().map(str::to_owned).collect();
            assert_eq!(shelf.finds(needle), names, "{needle}");
        }
    }

    #[test]
    fn a_look_follows_what_the_files_say_now() {
        let shelf = Shelf::new();
        let kept = shelf.write("kept", "first words");
        let gone = shelf.write("gone", "first words");
        let unlisted = shelf.write("unlisted", "first words");
        shelf.look(&[&kept, &gone, &unlisted]);
        assert_eq!(shelf.finds("first"), ["gone", "kept", "unlisted"]);

        shelf.write("kept", "other words now");
        fs::remove_file(&gone).unwrap();
        shelf.look(&[&kept, &gone]);

        assert_eq!(shelf.finds("first"), Vec::<String>::new());
        assert_eq!(shelf.finds("other"), ["kept"]);
    }

    #[test]
    fn a_short_look_forgets_missing_files_before_learning_new_words() {
        let shelf = Shelf::new();
        let paths = HashSet::from([shelf.write("a", "first"), shelf.write("b", "second")]);
        let gone = paths.iter().last().unwrap();
        shelf.look(&[gone]);
        fs::remove_file(gone).unwrap();
        let mut first = true;
        shelf
            .search
            .begin_look()
            .look(&paths, || std::mem::take(&mut first))
            .unwrap();
        assert!(shelf.finds("first").is_empty());
        assert!(shelf.finds("second").is_empty());
    }

    #[test]
    fn a_look_cut_short_goes_on_with_the_next() {
        let shelf = Shelf::new();
        let paths: HashSet<_> = ["a", "b", "c"]
            .map(|name| shelf.write(name, "same words"))
            .into();
        let mut left = 1;

        shelf
            .search
            .begin_look()
            .look(&paths, || {
                left -= 1;
                left >= 0
            })
            .unwrap();
        assert_eq!(shelf.finds("same").len(), 1);
        shelf.search.begin_look().look(&paths, || true).unwrap();

        assert_eq!(shelf.finds("same").len(), 3);
    }

    #[test]
    fn a_forgotten_transcript_leaves_no_word_in_the_file() {
        let shelf = Shelf::new();
        let secret = shelf.write("secret", "xylophone quartz");
        let other = shelf.write("other", "plain words");
        shelf.look(&[&secret, &other]);
        let has = |letters: &str| -> bool {
            let guard = shelf.search.lock();
            let database = guard.as_ref().unwrap();
            let mut found = false;
            for table in ["words_data", "words_content", "words_docsize", "files"] {
                let mut statement = database.prepare(&format!("SELECT * FROM {table}")).unwrap();
                let columns = statement.column_count();
                let mut rows = statement.query([]).unwrap();
                while let Some(row) = rows.next().unwrap() {
                    for column in 0..columns {
                        let value = row.get_ref(column).unwrap();
                        let bytes = value.as_bytes_or_null().ok().flatten().unwrap_or_default();
                        found |= bytes
                            .windows(letters.len())
                            .any(|part| part == letters.as_bytes());
                    }
                }
            }
            found
        };
        // The index stores a term without the letters it shares with the one
        // before it, and no other term starts with these.
        assert!(has("xyl") && has("qua"));

        shelf.search.forget(&[secret]).unwrap();

        assert!(!has("xyl") && !has("qua") && !has("secret"));
        assert_eq!(shelf.finds("plain"), ["other"]);
    }

    #[test]
    fn words_read_before_a_delete_never_come_back() {
        let shelf = Shelf::new();
        let path = shelf.write("one", "some words");
        let paths = HashSet::from([path.clone()]);

        shelf
            .search
            .begin_look()
            .look(&paths, || {
                shelf.search.forget(std::slice::from_ref(&path)).unwrap();
                true
            })
            .unwrap();

        assert!(shelf.finds("words").is_empty());
    }

    #[test]
    fn a_file_that_could_not_be_read_is_found_once_it_can() {
        use std::os::unix::fs::PermissionsExt;
        let shelf = Shelf::new();
        let path = shelf.write("one", "some words");
        let allow = |mode| fs::set_permissions(&path, fs::Permissions::from_mode(mode)).unwrap();
        allow(0o000);
        shelf.look(&[&path]);
        assert!(shelf.finds("words").is_empty());

        allow(0o600);
        shelf.look(&[&path]);

        assert_eq!(shelf.finds("words"), ["one"]);
    }

    #[test]
    fn a_file_too_long_to_be_a_transcript_is_passed_over() {
        let shelf = Shelf::new();
        let path = shelf.write("long", "words");
        let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
        file.set_len(MAX_FILE_BYTES as u64 + 1).unwrap();
        let other = shelf.write("other", "words");

        shelf.look(&[&path, &other]);

        assert_eq!(shelf.finds("words"), ["other"]);
    }

    #[test]
    fn a_damaged_index_is_built_again() {
        let shelf = Shelf::new();
        let path = shelf.write("one", "some words");
        shelf.look(&[&path]);
        let Shelf { directory, search } = shelf;
        drop(search);
        let file = directory.path().join(DIRECTORY).join(FILE);
        let length = fs::metadata(&file).unwrap().len() as usize;
        fs::write(&file, vec![7; length]).unwrap();

        let search = open(directory.path());

        search
            .begin_look()
            .look(&HashSet::from([path.clone()]), || true)
            .unwrap();
        assert_eq!(search.find("words").unwrap(), HashSet::from([path]));
    }
}
