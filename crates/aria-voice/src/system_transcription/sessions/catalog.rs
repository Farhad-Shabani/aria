use std::ffi::OsString;
use std::ops::Range;
use std::os::unix::ffi::{OsStrExt, OsStringExt};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use aria_platform::sqlite::{self, AtRest, Database, DriftedMode, Ownership, Policy};
use aria_primitives::cancel::CancelToken;
use aria_settings::AudioRetention;
use rusqlite::{OptionalExtension, Row, Transaction, params};

use super::super::side::Side;
use super::audio::{configure, signed, unsigned};
use super::document::{Document, Line, Origin, Speaker};
use super::{OwedNote, SessionId};

pub(super) const FILE: &str = "sessions.db";
const VERSION: u32 = 1;

const POLICY: Policy = Policy {
    max_bytes: 2 * 1024 * 1024 * 1024,
    busy_timeout: Duration::from_millis(250),
    ownership: Ownership::Exclusive {
        lock: "sessions.lock",
    },
    drifted_mode: DriftedMode::Refuse,
};

pub(super) struct Catalog(Mutex<Database>);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum State {
    Recording,
    Interrupted,
    Ended,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Keeping {
    History,
    Unsaved,
    /// The caller's own file.
    Output,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Removing {
    No,
    /// It has to go, and some of it can remain.
    Deleted,
    /// A Clear marked it. Whether history still has the entry says if the Clear
    /// got that far.
    Cleared,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Pass {
    /// Its transcript is final, whether a pass made it or none will.
    Done,
    Waiting,
    Failed,
}

pub(super) struct Ended<'a> {
    pub(super) duration_ms: u64,
    pub(super) text: &'a str,
    pub(super) due_at_ms: Option<u64>,
    pub(super) pass: Pass,
    pub(super) file: FinalFile<'a>,
    /// `None` keeps the time it ended before.
    pub(super) ended_at_ms: Option<u64>,
    pub(super) is_undecided: bool,
}

pub(super) enum FinalFile<'a> {
    HasText,
    /// It gets the text next, in place of what it `holds`.
    Waits {
        holds: Option<&'a str>,
    },
}

impl FinalFile<'_> {
    fn row(&self) -> (bool, Option<&str>) {
        match *self {
            Self::HasText => (false, None),
            Self::Waits { holds } => (true, holds),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Session {
    pub(super) id: SessionId,
    pub(super) state: State,
    pub(super) started_at_ms: u64,
    pub(super) duration_ms: u64,
    pub(super) keeping: Keeping,
    pub(super) path: PathBuf,
    pub(super) retention: AudioRetention,
    pub(super) has_audio: bool,
    pub(super) due_at_ms: Option<u64>,
    /// When a client first told the person when the audio goes.
    pub(super) warned_at_ms: Option<u64>,
    /// The saved text is newer than the transcript's file.
    pub(super) is_unpublished: bool,
    pub(super) removing: Removing,
    pub(super) pass: Pass,
    /// The code of the language to transcribe. `None` detects it.
    pub(super) language: Option<String>,
    /// The person took back some of your side, and it can still be there.
    pub(super) is_erasing_yours: bool,
    /// It has no word, file, or entry. Its final pass can still hear some.
    pub(super) is_blank: bool,
    /// Live hearing dropped words that may be real, and no pass judged them.
    pub(super) is_undecided: bool,
    /// An erasure takes words that were in the transcript's file, so what was
    /// made from the file can quote them.
    pub(super) owes_quotes: bool,
}

const COLUMNS: &str = "name,state,started,duration,keeping,path,retention,audio,due,warned,\
     unpublished,removing,pass,language,\
     EXISTS(SELECT 1 FROM your_erasures WHERE session=name),COALESCE(text='',0),undecided,quotes";

impl Session {
    pub(super) fn new(
        id: SessionId,
        state: State,
        keeping: Keeping,
        path: PathBuf,
        retention: AudioRetention,
    ) -> Self {
        Self {
            started_at_ms: id.started_at_ms(),
            id,
            state,
            duration_ms: 0,
            keeping,
            path,
            retention,
            has_audio: true,
            due_at_ms: None,
            warned_at_ms: None,
            is_unpublished: false,
            removing: Removing::No,
            pass: Pass::Done,
            language: None,
            is_erasing_yours: false,
            is_blank: false,
            is_undecided: false,
            owes_quotes: false,
        }
    }

    fn read(row: &Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            id: SessionId(row.get(0)?),
            state: match row.get::<_, i64>(1)? {
                0 => State::Recording,
                2 => State::Ended,
                _ => State::Interrupted,
            },
            started_at_ms: unsigned(row.get(2)?),
            duration_ms: unsigned(row.get(3)?),
            keeping: match row.get::<_, i64>(4)? {
                0 => Keeping::History,
                2 => Keeping::Output,
                _ => Keeping::Unsaved,
            },
            path: PathBuf::from(OsString::from_vec(row.get(5)?)),
            retention: retention_from_number(row.get(6)?),
            has_audio: row.get(7)?,
            due_at_ms: row.get::<_, Option<i64>>(8)?.map(unsigned),
            warned_at_ms: row.get::<_, Option<i64>>(9)?.map(unsigned),
            is_unpublished: row.get(10)?,
            removing: match row.get::<_, i64>(11)? {
                0 => Removing::No,
                2 => Removing::Cleared,
                _ => Removing::Deleted,
            },
            pass: match row.get::<_, i64>(12)? {
                0 => Pass::Done,
                1 => Pass::Waiting,
                _ => Pass::Failed,
            },
            language: row.get(13)?,
            is_erasing_yours: row.get(14)?,
            is_blank: row.get(15)?,
            is_undecided: row.get(16)?,
            owes_quotes: row.get(17)?,
        })
    }
}

impl Catalog {
    /// Refuses a file of another version, and leaves it as it is.
    pub(super) fn open(directory: &Path, at_rest: &AtRest) -> Result<Self, sqlite::Error> {
        let database = Database::open(
            &directory.join(FILE),
            &POLICY,
            at_rest,
            &CancelToken::never(),
        )?;
        let version: u32 = database.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if !matches!(version, 0 | VERSION) {
            return Err(rusqlite::Error::InvalidQuery.into());
        }
        configure(&database)?;
        database.pragma_update(None, "foreign_keys", true)?;
        if version == 0 {
            database.execute_batch(&format!(
                "BEGIN;
                 CREATE TABLE sessions(
                    name TEXT PRIMARY KEY, state INTEGER NOT NULL,
                    started INTEGER NOT NULL, ended INTEGER,
                    duration INTEGER NOT NULL DEFAULT 0, keeping INTEGER NOT NULL,
                    path BLOB NOT NULL, retention INTEGER NOT NULL,
                    audio INTEGER NOT NULL DEFAULT 1, due INTEGER, warned INTEGER,
                    unpublished INTEGER NOT NULL DEFAULT 0,
                    removing INTEGER NOT NULL DEFAULT 0, text TEXT, replaces TEXT,
                    pass INTEGER NOT NULL DEFAULT 0, language TEXT,
                    last_line INTEGER NOT NULL DEFAULT 0,
                    last_speaker INTEGER NOT NULL DEFAULT 0,
                    undecided INTEGER NOT NULL DEFAULT 0,
                    quotes INTEGER NOT NULL DEFAULT 0);
                 CREATE TABLE speakers(
                    session TEXT NOT NULL REFERENCES sessions(name) ON DELETE CASCADE,
                    id INTEGER NOT NULL, side INTEGER NOT NULL, label TEXT NOT NULL,
                    origin INTEGER NOT NULL, name TEXT, PRIMARY KEY(session,id));
                 CREATE TABLE lines(
                    session TEXT NOT NULL REFERENCES sessions(name) ON DELETE CASCADE,
                    id INTEGER NOT NULL, side INTEGER NOT NULL,
                    started INTEGER NOT NULL, ended INTEGER NOT NULL,
                    text TEXT NOT NULL, speaker INTEGER, timed INTEGER NOT NULL,
                    audio INTEGER NOT NULL, live INTEGER NOT NULL,
                    repeat INTEGER NOT NULL, PRIMARY KEY(session,id));
                 CREATE TABLE your_erasures(
                    session TEXT NOT NULL REFERENCES sessions(name) ON DELETE CASCADE,
                    started INTEGER NOT NULL, ended INTEGER NOT NULL,
                    PRIMARY KEY(session,started,ended));
                 CREATE TABLE owed_notes(
                    session TEXT PRIMARY KEY REFERENCES sessions(name) ON DELETE CASCADE,
                    entry INTEGER NOT NULL, app TEXT, tried INTEGER NOT NULL DEFAULT 0);
                 PRAGMA user_version={VERSION};
                 COMMIT"
            ))?;
        }
        Ok(Self(Mutex::new(database)))
    }

    pub(super) fn lock(&self) -> MutexGuard<'_, Database> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn all(&self) -> rusqlite::Result<Vec<Session>> {
        self.lock()
            .prepare(&format!(
                "SELECT {COLUMNS} FROM sessions ORDER BY started,name"
            ))?
            .query_map([], Session::read)?
            .collect()
    }

    pub(super) fn waiting(&self) -> rusqlite::Result<Option<(String, Option<String>)>> {
        self.lock()
            .query_row(
                "SELECT name,language FROM sessions
                 WHERE state=2 AND pass=1 AND audio<>0 AND removing=0
                   AND NOT EXISTS(SELECT 1 FROM your_erasures WHERE session=name)
                 ORDER BY started,name LIMIT 1",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .optional()
    }

    pub(super) fn unpublished(&self) -> rusqlite::Result<Vec<SessionId>> {
        self.lock()
            .prepare(
                "SELECT name FROM sessions
                 WHERE unpublished<>0 AND removing=0 ORDER BY started,name",
            )?
            .query_map([], |row| row.get(0).map(SessionId))?
            .collect()
    }

    pub(super) fn get(&self, session_id: &SessionId) -> rusqlite::Result<Option<Session>> {
        self.lock()
            .query_row(
                &format!("SELECT {COLUMNS} FROM sessions WHERE name=?1"),
                [&session_id.0],
                Session::read,
            )
            .optional()
    }

    pub(super) fn insert(&self, session: &Session) -> rusqlite::Result<()> {
        self.lock().execute(
            "INSERT INTO sessions(name,state,started,keeping,path,retention,language)
             VALUES(?1,?2,?3,?4,?5,?6,?7)",
            params![
                session.id.0,
                state_number(session.state),
                signed(session.started_at_ms),
                keeping_number(session.keeping),
                session.path.as_os_str().as_bytes(),
                retention_number(session.retention),
                session.language,
            ],
        )?;
        Ok(())
    }

    pub(super) fn interrupt(
        &self,
        session_id: &SessionId,
        duration_ms: u64,
        due_at_ms: Option<u64>,
        ended_at_ms: Option<u64>,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET state=1,duration=?2,due=?3,warned=NULL,ended=COALESCE(?4,ended)
             WHERE name=?1",
            params![
                session_id.0,
                signed(duration_ms),
                due_at_ms.map(signed),
                ended_at_ms.map(signed)
            ],
        )?;
        Ok(())
    }

    /// Returns `false` when the session was deleted meanwhile.
    pub(super) fn end(
        &self,
        session_id: &SessionId,
        ended: &Ended<'_>,
        document: &Document,
    ) -> rusqlite::Result<bool> {
        let (is_unpublished, replaces) = ended.file.row();
        let mut database = self.lock();
        let transaction = database.transaction()?;
        let changed = transaction.execute(
            "UPDATE sessions SET state=2,duration=?2,text=?3,due=?4,unpublished=?5,replaces=?6,
                pass=?7,ended=COALESCE(?8,ended),undecided=?9,warned=NULL
             WHERE name=?1 AND removing=0",
            params![
                session_id.0,
                signed(ended.duration_ms),
                ended.text,
                ended.due_at_ms.map(signed),
                is_unpublished,
                replaces,
                pass_number(ended.pass),
                ended.ended_at_ms.map(signed),
                ended.is_undecided
            ],
        )?;
        if changed == 0 {
            return Ok(false);
        }
        save_document(&transaction, session_id, document)?;
        transaction.commit()?;
        Ok(true)
    }

    pub(super) fn owe_note(
        &self,
        session_id: &SessionId,
        entry: u64,
        call: Option<&str>,
    ) -> rusqlite::Result<bool> {
        let owed = self.lock().execute(
            "INSERT OR REPLACE INTO owed_notes(session,entry,app)
             SELECT name,?2,?3 FROM sessions WHERE name=?1 AND removing=0",
            params![session_id.0, signed(entry), call],
        )?;
        Ok(owed == 1)
    }

    pub(super) fn note_pending(&self, session_id: &SessionId) -> rusqlite::Result<bool> {
        self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM owed_notes WHERE session=?1)",
            [&session_id.0],
            |row| row.get(0),
        )
    }

    /// Each with its transcript's file. The entry's number is what it was as
    /// the note became owed.
    pub(super) fn owed_notes(&self) -> rusqlite::Result<Vec<(PathBuf, OwedNote)>> {
        self.lock()
            .prepare(
                "SELECT name,entry,app,COALESCE(ended,started+duration),path FROM owed_notes
                 JOIN sessions ON name=session
                 WHERE tried=0 AND state=2 AND removing=0 ORDER BY 4,name",
            )?
            .query_map([], |row| {
                let note = OwedNote {
                    session_id: row.get(0)?,
                    entry: unsigned(row.get(1)?),
                    call: row.get(2)?,
                    ended_at_ms: unsigned(row.get(3)?),
                };
                Ok((PathBuf::from(OsString::from_vec(row.get(4)?)), note))
            })?
            .collect()
    }

    pub(super) fn note_tried(&self, session_id: &SessionId) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE owed_notes SET tried=1 WHERE session=?1",
            [&session_id.0],
        )?;
        Ok(())
    }

    pub(super) fn forget_note(&self, session_id: &SessionId) -> rusqlite::Result<()> {
        self.lock()
            .execute("DELETE FROM owed_notes WHERE session=?1", [&session_id.0])?;
        Ok(())
    }

    pub(super) fn forget_notes_ended_before(&self, limit_ms: u64) -> rusqlite::Result<()> {
        self.lock().execute(
            "DELETE FROM owed_notes WHERE session IN
             (SELECT name FROM sessions WHERE COALESCE(ended,started+duration)<?1)",
            [signed(limit_ms)],
        )?;
        Ok(())
    }

    pub(super) fn forget_notes(&self) -> rusqlite::Result<()> {
        self.lock().execute("DELETE FROM owed_notes", [])?;
        Ok(())
    }

    pub(super) fn text(&self, session_id: &SessionId) -> rusqlite::Result<Option<String>> {
        self.lock()
            .query_row(
                "SELECT text FROM sessions WHERE name=?1",
                [&session_id.0],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
    }

    /// What the transcript's file holds until its session's text is out, when
    /// Aria knows.
    pub(super) fn replaces(&self, session_id: &SessionId) -> rusqlite::Result<Option<String>> {
        self.lock()
            .query_row(
                "SELECT replaces FROM sessions WHERE name=?1",
                [&session_id.0],
                |row| row.get(0),
            )
            .optional()
            .map(Option::flatten)
    }

    /// Marks a waiting pass as failed. It does nothing once the session went
    /// on, was deleted, or lost its audio.
    pub(super) fn pass_failed(&self, session_id: &SessionId) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET pass=2
             WHERE name=?1 AND state=2 AND pass=1 AND audio=1 AND removing=0",
            [&session_id.0],
        )?;
        Ok(())
    }

    pub(super) fn retry_pass(
        &self,
        session_id: &SessionId,
        due_at_ms: Option<u64>,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET pass=1,due=?2,warned=NULL WHERE name=?1 AND pass=2 AND audio=1",
            params![session_id.0, due_at_ms.map(signed)],
        )?;
        Ok(())
    }

    pub(super) fn set_final(
        &self,
        session_id: &SessionId,
        due_at_ms: Option<u64>,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET pass=0,due=?2,warned=NULL WHERE name=?1",
            params![session_id.0, due_at_ms.map(signed)],
        )?;
        Ok(())
    }

    pub(super) fn published(
        &self,
        session_id: &SessionId,
        keeping: Keeping,
        path: &Path,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET unpublished=0,replaces=NULL,keeping=?2,path=?3 WHERE name=?1",
            params![
                session_id.0,
                keeping_number(keeping),
                path.as_os_str().as_bytes()
            ],
        )?;
        Ok(())
    }

    /// `None` for a session without lines.
    pub(super) fn document(&self, session_id: &SessionId) -> rusqlite::Result<Option<Document>> {
        let mut database = self.lock();
        // One snapshot, so the lines and their speakers belong together.
        let snapshot = database.transaction()?;
        let speakers: Vec<Speaker> = snapshot
            .prepare(
                "SELECT id,side,label,origin,name FROM speakers
                 WHERE session=?1 ORDER BY rowid",
            )?
            .query_map([&session_id.0], |row| {
                Ok(Speaker {
                    id: row.get(0)?,
                    side: side_from_number(row.get(1)?),
                    label: row.get(2)?,
                    origin: match row.get::<_, i64>(3)? {
                        1 => Origin::Profile,
                        _ => Origin::Voice,
                    },
                    given_name: row.get(4)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        let lines: Vec<Line> = snapshot
            // In the order they were saved, since a kept line has a lower ID
            // than the new ones around it.
            .prepare(
                "SELECT id,side,started,ended,text,speaker,timed,audio,live,repeat FROM lines
                 WHERE session=?1 ORDER BY rowid",
            )?
            .query_map([&session_id.0], |row| {
                Ok(Line {
                    id: row.get(0)?,
                    side: side_from_number(row.get(1)?),
                    from: Duration::from_millis(unsigned(row.get(2)?)),
                    to: Duration::from_millis(unsigned(row.get(3)?)),
                    text: row.get(4)?,
                    speaker: row.get(5)?,
                    is_timed: row.get(6)?,
                    has_audio: row.get(7)?,
                    is_live: row.get(8)?,
                    is_repeat: row.get(9)?,
                })
            })?
            .collect::<rusqlite::Result<_>>()?;
        if lines.is_empty() {
            return Ok(None);
        }
        let (last_line, last_speaker) = snapshot.query_row(
            "SELECT last_line,last_speaker FROM sessions WHERE name=?1",
            [&session_id.0],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )?;
        Ok(Some(Document {
            lines,
            speakers,
            last_line,
            last_speaker,
        }))
    }

    pub(super) fn has_document(&self, session_id: &SessionId) -> rusqlite::Result<bool> {
        self.lock().query_row(
            "SELECT EXISTS(SELECT 1 FROM lines WHERE session=?1)",
            [&session_id.0],
            |row| row.get(0),
        )
    }

    pub(super) fn change(
        &self,
        session_id: &SessionId,
        document: &Document,
    ) -> rusqlite::Result<()> {
        let mut database = self.lock();
        let transaction = database.transaction()?;
        transaction.execute(
            "UPDATE sessions SET replaces=text,text=?2,unpublished=1 WHERE name=?1",
            params![session_id.0, document.text()],
        )?;
        save_document(&transaction, session_id, document)?;
        transaction.commit()
    }

    /// Saves what an erasure left, once the file has it and nothing quotes what
    /// went.
    pub(super) fn erased(
        &self,
        session_id: &SessionId,
        document: &Document,
        text: &str,
    ) -> rusqlite::Result<()> {
        let mut database = self.lock();
        let transaction = database.transaction()?;
        transaction.execute(
            "UPDATE sessions SET text=?2,quotes=0 WHERE name=?1",
            params![session_id.0, text],
        )?;
        save_document(&transaction, session_id, document)?;
        transaction.commit()
    }

    pub(super) fn set_owes_quotes(
        &self,
        session_id: &SessionId,
        owes: bool,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET quotes=?2 WHERE name=?1",
            params![session_id.0, owes],
        )?;
        Ok(())
    }

    /// Notes `spans` of your side that must go, in samples, until
    /// [`Self::yours_erased`]. `takes_words` says whether the transcript's file
    /// had any of them. Returns `false` when there is no such session.
    pub(super) fn start_erasing_yours(
        &self,
        session_id: &SessionId,
        spans: &[Range<u64>],
        takes_words: bool,
    ) -> rusqlite::Result<bool> {
        let mut database = self.lock();
        let transaction = database.transaction()?;
        let is_there = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM sessions WHERE name=?1 AND removing=0)",
            [&session_id.0],
            |row| row.get(0),
        )?;
        if is_there {
            if takes_words {
                transaction.execute(
                    "UPDATE sessions SET quotes=1 WHERE name=?1",
                    [&session_id.0],
                )?;
            }
            for span in spans {
                transaction.execute(
                    "INSERT OR IGNORE INTO your_erasures(session,started,ended) VALUES(?1,?2,?3)",
                    params![session_id.0, signed(span.start), signed(span.end)],
                )?;
            }
        }
        transaction.commit()?;
        Ok(is_there)
    }

    pub(super) fn erasing_yours(
        &self,
        session_id: &SessionId,
    ) -> rusqlite::Result<Vec<Range<u64>>> {
        self.lock()
            .prepare("SELECT started,ended FROM your_erasures WHERE session=?1")?
            .query_map([&session_id.0], |row| {
                Ok(unsigned(row.get(0)?)..unsigned(row.get(1)?))
            })?
            .collect()
    }

    /// Notes that `spans` hold nothing of your side any more. Spans noted after
    /// these were read stay.
    pub(super) fn yours_erased(
        &self,
        session_id: &SessionId,
        spans: &[Range<u64>],
    ) -> rusqlite::Result<()> {
        let mut database = self.lock();
        let transaction = database.transaction()?;
        for span in spans {
            transaction.execute(
                "DELETE FROM your_erasures WHERE session=?1 AND started=?2 AND ended=?3",
                params![session_id.0, signed(span.start), signed(span.end)],
            )?;
        }
        transaction.commit()
    }

    pub(super) fn set_unpublished(
        &self,
        session_id: &SessionId,
        text: &str,
    ) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET replaces=NULL,text=?2,unpublished=1 WHERE name=?1",
            params![session_id.0, text],
        )?;
        Ok(())
    }

    pub(super) fn warned(&self, session_id: &SessionId, at_ms: u64) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET warned=?2 WHERE name=?1 AND warned IS NULL",
            params![session_id.0, signed(at_ms)],
        )?;
        Ok(())
    }

    pub(super) fn audio_gone(&self, session_id: &SessionId) -> rusqlite::Result<()> {
        self.lock().execute(
            "UPDATE sessions SET audio=0,due=NULL,pass=0 WHERE name=?1",
            [&session_id.0],
        )?;
        Ok(())
    }

    pub(super) fn set_removing(
        &self,
        session_id: &SessionId,
        removing: Removing,
    ) -> rusqlite::Result<()> {
        self.set_all_removing(std::slice::from_ref(session_id), removing)
    }

    pub(super) fn set_all_removing(
        &self,
        session_ids: &[SessionId],
        removing: Removing,
    ) -> rusqlite::Result<()> {
        let removing = match removing {
            Removing::No => 0,
            Removing::Deleted => 1,
            Removing::Cleared => 2,
        };
        self.for_each(
            session_ids,
            &format!("UPDATE sessions SET removing={removing} WHERE name=?1"),
        )
    }

    pub(super) fn delete_all(&self, session_ids: &[SessionId]) -> rusqlite::Result<()> {
        self.for_each(session_ids, "DELETE FROM sessions WHERE name=?1")
    }

    fn for_each(&self, session_ids: &[SessionId], statement: &str) -> rusqlite::Result<()> {
        let mut database = self.lock();
        let transaction = database.transaction()?;
        for session_id in session_ids {
            transaction
                .prepare_cached(statement)?
                .execute([&session_id.0])?;
        }
        transaction.commit()
    }

    #[cfg(test)]
    pub(super) fn change_for_tests(&self, session_id: &SessionId, change: &str) {
        self.lock()
            .execute(
                &format!("UPDATE sessions SET {change} WHERE name=?1"),
                [&session_id.0],
            )
            .unwrap();
    }

    pub(super) fn delete(&self, session_id: &SessionId) -> rusqlite::Result<()> {
        self.lock()
            .execute("DELETE FROM sessions WHERE name=?1", [&session_id.0])?;
        Ok(())
    }
}

fn save_document(
    transaction: &Transaction<'_>,
    session_id: &SessionId,
    document: &Document,
) -> rusqlite::Result<()> {
    transaction.execute(
        "UPDATE sessions SET last_line=?2,last_speaker=?3 WHERE name=?1",
        params![session_id.0, document.last_line, document.last_speaker],
    )?;
    for table in ["lines", "speakers"] {
        transaction.execute(
            &format!("DELETE FROM {table} WHERE session=?1"),
            [&session_id.0],
        )?;
    }
    let mut insert = transaction.prepare_cached(
        "INSERT INTO speakers(session,id,side,label,origin,name) VALUES(?1,?2,?3,?4,?5,?6)",
    )?;
    for speaker in &document.speakers {
        insert.execute(params![
            session_id.0,
            speaker.id,
            side_number(speaker.side),
            speaker.label,
            match speaker.origin {
                Origin::Voice => 0,
                Origin::Profile => 1,
            },
            speaker.given_name
        ])?;
    }
    let mut insert = transaction.prepare_cached(
        "INSERT INTO lines(session,id,side,started,ended,text,speaker,timed,audio,live,repeat)
         VALUES(?1,?2,?3,?4,?5,?6,?7,?8,?9,?10,?11)",
    )?;
    for line in &document.lines {
        insert.execute(params![
            session_id.0,
            line.id,
            side_number(line.side),
            signed(line.from.as_millis() as u64),
            signed(line.to.as_millis() as u64),
            line.text,
            line.speaker,
            line.is_timed,
            line.has_audio,
            line.is_live,
            line.is_repeat
        ])?;
    }
    Ok(())
}

fn pass_number(pass: Pass) -> i64 {
    match pass {
        Pass::Done => 0,
        Pass::Waiting => 1,
        Pass::Failed => 2,
    }
}

fn state_number(state: State) -> i64 {
    match state {
        State::Recording => 0,
        State::Interrupted => 1,
        State::Ended => 2,
    }
}

fn keeping_number(keeping: Keeping) -> i64 {
    match keeping {
        Keeping::History => 0,
        Keeping::Unsaved => 1,
        Keeping::Output => 2,
    }
}

pub(super) fn side_number(side: Side) -> i64 {
    match side {
        Side::Theirs => 0,
        Side::Yours => 1,
    }
}

fn side_from_number(number: i64) -> Side {
    match number {
        0 => Side::Theirs,
        _ => Side::Yours,
    }
}

pub(super) fn retention_number(retention: AudioRetention) -> i64 {
    match retention {
        AudioRetention::UntilFinal => 0,
        AudioRetention::OneDay => 1,
        AudioRetention::WithTranscript => 2,
    }
}

pub(super) fn retention_from_number(number: i64) -> AudioRetention {
    match number {
        0 => AudioRetention::UntilFinal,
        2 => AudioRetention::WithTranscript,
        _ => AudioRetention::OneDay,
    }
}
