//! One session's saved audio: 16-bit PCM in an encrypted database of its
//! own, in the order it was heard.

use std::ops::Range;
use std::path::Path;
use std::time::Duration;

use aria_kit::audio::{canonical_duration, canonical_samples};
use aria_platform::sqlite::{self, AtRest, Database, DriftedMode, Ownership, Policy};
use aria_primitives::cancel::CancelToken;
use aria_settings::AudioRetention;
use rusqlite::{Connection, Transaction, params};

use super::super::side::Side;
use super::super::tap::{Gap, GapKind};
use super::catalog::{retention_from_number, retention_number, side_number};

/// All of your side, however long it is. The database can't hold a higher
/// number.
pub(super) const ALL: Range<u64> = 0..i64::MAX as u64;

const VERSION: u32 = 1;

/// Room for [`super::keeper::MAX_SAVED`] of audio on each side.
const POLICY: Policy = Policy {
    max_bytes: 8 * 1024 * 1024 * 1024,
    busy_timeout: Duration::from_millis(250),
    ownership: Ownership::Shared {
        lock: "recordings.lock",
    },
    drifted_mode: DriftedMode::Refuse,
};

pub(super) struct AudioFile {
    database: Database,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) enum Piece {
    Audio {
        at: u64,
        samples: Vec<i16>,
    },
    Missing(Missing),
    /// Recording was paused for this long. The next audio follows at `at`.
    Paused {
        at: u64,
        lasted: Duration,
    },
}

/// The cause of a pause. The `ended` of its row is `at` plus how long it lasted,
/// which is no place in the recording.
const PAUSED: i64 = 2;

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Missing {
    pub(super) span: Range<u64>,
    pub(super) cause: Cause,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Cause {
    /// Aria never heard it, so no transcript has its words either.
    NotHeard,
    /// Aria heard it and couldn't save it, so the live transcript can hold
    /// words this audio lacks.
    NotSaved,
}

/// What one save adds to a recording. It erases these places of your side after
/// that.
#[derive(Debug, Default)]
pub(super) struct Batch {
    pub(super) theirs: Vec<Piece>,
    pub(super) yours: Vec<Piece>,
    pub(super) erased: Vec<Range<u64>>,
}

/// The statements that make an empty recording. `kind` is what follows
/// `CREATE`.
fn empty(kind: &str, retention: AudioRetention) -> String {
    format!(
        "CREATE {kind} about(retention INTEGER NOT NULL, whole INTEGER NOT NULL DEFAULT 0);
         CREATE {kind} chunks(
            id INTEGER PRIMARY KEY, side INTEGER NOT NULL, at INTEGER NOT NULL,
            pcm BLOB NOT NULL);
         CREATE {kind} gaps(
            id INTEGER PRIMARY KEY, side INTEGER NOT NULL, at INTEGER NOT NULL,
            ended INTEGER NOT NULL, cause INTEGER NOT NULL);
         INSERT INTO about(retention) VALUES({});",
        retention_number(retention)
    )
}

impl AudioFile {
    /// `retention` is kept here too, for when the catalog lost its row.
    pub(super) fn create(
        path: &Path,
        at_rest: &AtRest,
        retention: AudioRetention,
    ) -> Result<Self, sqlite::Error> {
        let database = Database::open(path, &POLICY, at_rest, &CancelToken::never())?;
        configure(&database)?;
        database.execute_batch(&format!(
            "BEGIN; {} PRAGMA user_version={VERSION}; COMMIT",
            empty("TABLE", retention)
        ))?;
        Ok(Self { database })
    }

    pub(super) fn open(path: &Path, at_rest: &AtRest) -> Result<Self, sqlite::Error> {
        let database = Database::open_existing(path, &POLICY, at_rest, &CancelToken::never())?;
        let version: u32 = database.pragma_query_value(None, "user_version", |row| row.get(0))?;
        let has_tables: bool =
            database.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |row| {
                row.get(0)
            })?;
        // A crash came before the tables were there, so it has no audio.
        let is_unbegun = version == 0 && !has_tables;
        if version != VERSION && !is_unbegun {
            return Err(rusqlite::Error::InvalidQuery.into());
        }
        configure(&database)?;
        if is_unbegun {
            // In memory, since the disk can be too full to write to.
            let tables = empty("TEMP TABLE", AudioRetention::default());
            database.execute_batch(&format!("PRAGMA temp_store=MEMORY; {tables}"))?;
        }
        Ok(Self { database })
    }

    pub(super) fn save(&mut self, batch: &Batch) -> rusqlite::Result<()> {
        let transaction = self.database.transaction()?;
        append(&transaction, Side::Theirs, &batch.theirs)?;
        append(&transaction, Side::Yours, &batch.yours)?;
        for range in &batch.erased {
            erase_yours(&transaction, range)?;
        }
        transaction.commit()
    }

    pub(super) fn erase_yours(&mut self, spans: &[Range<u64>]) -> rusqlite::Result<()> {
        if !spans.contains(&ALL) {
            return self.save(&Batch {
                erased: spans.to_vec(),
                ..Batch::default()
            });
        }
        let transaction = self.database.transaction()?;
        for table in ["chunks", "gaps"] {
            transaction.execute(
                &format!("DELETE FROM {table} WHERE side=?1"),
                [side_number(Side::Yours)],
            )?;
        }
        transaction.commit()
    }

    pub(super) fn retention(&self) -> rusqlite::Result<AudioRetention> {
        self.database
            .query_row("SELECT retention FROM about", [], |row| {
                row.get(0).map(retention_from_number)
            })
    }

    /// Notes that the recording holds everything up to its session's end.
    pub(super) fn set_whole(&self) -> rusqlite::Result<()> {
        self.database.execute("UPDATE about SET whole=1", [])?;
        Ok(())
    }

    /// `false` after a crash, which can take the last seconds with it.
    pub(super) fn is_whole(&self) -> rusqlite::Result<bool> {
        self.database
            .query_row("SELECT whole FROM about", [], |row| row.get(0))
    }

    pub(super) fn saved_to(&self, side: Side) -> rusqlite::Result<u64> {
        saved_to(&self.database, side)
    }

    pub(super) fn length(&self) -> rusqlite::Result<u64> {
        Ok(self
            .saved_to(Side::Theirs)?
            .max(self.saved_to(Side::Yours)?))
    }

    /// Whether everything saved of your side is digital silence.
    pub(super) fn are_yours_silent(&self) -> rusqlite::Result<bool> {
        let mut statement = self
            .database
            .prepare("SELECT pcm FROM chunks WHERE side=?1")?;
        let mut rows = statement.query([side_number(Side::Yours)])?;
        while let Some(row) = rows.next()? {
            if row.get_ref(0)?.as_blob()?.iter().any(|&byte| byte != 0) {
                return Ok(false);
            }
        }
        Ok(true)
    }

    pub(super) fn missing(&self, side: Side) -> rusqlite::Result<Vec<Missing>> {
        self.database
            .prepare("SELECT at,ended,cause FROM gaps WHERE side=?1 AND cause<>?2 ORDER BY at")?
            .query_map([side_number(side), PAUSED], |row| {
                Ok(Missing {
                    span: unsigned(row.get(0)?)..unsigned(row.get(1)?),
                    cause: match row.get::<_, i64>(2)? {
                        0 => Cause::NotHeard,
                        _ => Cause::NotSaved,
                    },
                })
            })?
            .collect()
    }

    /// Every gap of `side`, pauses too, in the order a transcript marks them.
    pub(super) fn gaps(&self, side: Side) -> rusqlite::Result<Vec<Gap>> {
        self.database
            .prepare("SELECT at,ended,cause FROM gaps WHERE side=?1 ORDER BY at,id")?
            .query_map([side_number(side)], |row| {
                let at = unsigned(row.get(0)?);
                Ok(Gap {
                    at,
                    lasted: canonical_duration(unsigned(row.get(1)?).saturating_sub(at)),
                    kind: match row.get(2)? {
                        PAUSED => GapKind::Paused,
                        _ => GapKind::Missing,
                    },
                })
            })?
            .collect()
    }

    /// Plays all of `side` from the recording's first sample, with silence
    /// where audio is missing. It stops once `take` answers `false`.
    pub(super) fn replay(
        &self,
        side: Side,
        mut take: impl FnMut(&[i16]) -> bool,
    ) -> rusqlite::Result<()> {
        const SILENCE: [i16; 8_000] = [0; 8_000];
        let mut statement = self
            .database
            .prepare("SELECT at,pcm FROM chunks WHERE side=?1 ORDER BY id")?;
        let mut rows = statement.query([side_number(side)])?;
        let mut played = 0;
        let mut heard = Vec::new();
        while let Some(row) = rows.next()? {
            let at = unsigned(row.get(0)?);
            while played < at {
                let quiet = (at - played).min(SILENCE.len() as u64);
                if !take(&SILENCE[..quiet as usize]) {
                    return Ok(());
                }
                played += quiet;
            }
            heard.clear();
            heard.extend(samples(row.get_ref(1)?.as_blob()?));
            for block in heard.chunks(SILENCE.len()) {
                if !take(block) {
                    return Ok(());
                }
            }
            played += heard.len() as u64;
        }
        Ok(())
    }
}

fn saved_to(connection: &Connection, side: Side) -> rusqlite::Result<u64> {
    connection.query_row(
        "SELECT COALESCE((SELECT at+length(pcm)/2 FROM chunks WHERE side=?1
            ORDER BY id DESC LIMIT 1),0)",
        [side_number(side)],
        |row| row.get(0).map(unsigned),
    )
}

fn append(transaction: &Transaction<'_>, side: Side, pieces: &[Piece]) -> rusqlite::Result<()> {
    let mut chunk =
        transaction.prepare_cached("INSERT INTO chunks(side,at,pcm) VALUES(?1,?2,?3)")?;
    let mut gap =
        transaction.prepare_cached("INSERT INTO gaps(side,at,ended,cause) VALUES(?1,?2,?3,?4)")?;
    let side = side_number(side);
    for piece in pieces {
        match piece {
            Piece::Audio { at, samples } => {
                let pcm: Vec<u8> = samples
                    .iter()
                    .flat_map(|sample| sample.to_le_bytes())
                    .collect();
                chunk.execute(params![side, signed(*at), pcm])?;
            }
            Piece::Missing(Missing { span, cause }) => {
                let cause = match cause {
                    Cause::NotHeard => 0,
                    Cause::NotSaved => 1,
                };
                gap.execute(params![side, signed(span.start), signed(span.end), cause])?;
            }
            Piece::Paused { at, lasted } => {
                let ended = at.saturating_add(canonical_samples(*lasted));
                gap.execute(params![side, signed(*at), signed(ended), PAUSED])?;
            }
        }
    }
    Ok(())
}

/// Takes your side out of `range`. Its audio there becomes silence, and isn't
/// listed as missing.
fn erase_yours(transaction: &Transaction<'_>, range: &Range<u64>) -> rusqlite::Result<()> {
    let yours = side_number(Side::Yours);
    let bounds = params![signed(range.start), signed(range.end), yours];
    let reached = saved_to(transaction, Side::Yours)?;
    transaction.execute(
        "DELETE FROM chunks WHERE side=?3 AND at>=?1 AND at+length(pcm)/2<=?2",
        bounds,
    )?;
    let cut: Vec<(i64, i64, Vec<u8>)> = transaction
        .prepare("SELECT id,at,pcm FROM chunks WHERE side=?3 AND at<?2 AND at+length(pcm)/2>?1")?
        .query_map(bounds, |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;
    for (id, at, mut pcm) in cut {
        let places = overlap(unsigned(at), pcm.len() / 2, range);
        pcm[2 * places.start..2 * places.end].fill(0);
        transaction.execute("UPDATE chunks SET pcm=?2 WHERE id=?1", params![id, pcm])?;
    }
    // An empty row holds the end, or the erased part would seem never saved.
    if saved_to(transaction, Side::Yours)? < reached {
        transaction.execute(
            "INSERT INTO chunks(side,at,pcm) VALUES(?1,?2,x'')",
            [yours, signed(reached)],
        )?;
    }
    let gaps: Vec<(i64, i64, i64, i64)> = transaction
        .prepare(&format!(
            "SELECT id,at,ended,cause FROM gaps
             WHERE side=?3 AND cause<>{PAUSED} AND at<?2 AND ended>?1"
        ))?
        .query_map(bounds, |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<rusqlite::Result<_>>()?;
    for (id, at, ended, cause) in gaps {
        transaction.execute("DELETE FROM gaps WHERE id=?1", [id])?;
        for left in without(unsigned(at)..unsigned(ended), std::slice::from_ref(range)) {
            transaction.execute(
                "INSERT INTO gaps(side,at,ended,cause) VALUES(?1,?2,?3,?4)",
                params![yours, signed(left.start), signed(left.end), cause],
            )?;
        }
    }
    Ok(())
}

/// Which of `count` samples from `at` on are in `range`.
pub(super) fn overlap(at: u64, count: usize, range: &Range<u64>) -> Range<usize> {
    let place = |edge: u64| edge.saturating_sub(at).min(count as u64) as usize;
    let start = place(range.start);
    start..place(range.end).max(start)
}

pub(super) fn without(span: Range<u64>, holes: &[Range<u64>]) -> Vec<Range<u64>> {
    let mut left = vec![span];
    for hole in holes {
        left = left
            .into_iter()
            .flat_map(|part| {
                [
                    part.start..part.end.min(hole.start),
                    part.start.max(hole.end)..part.end,
                ]
            })
            .filter(|part| !part.is_empty())
            .collect();
    }
    left
}

fn samples(pcm: &[u8]) -> impl Iterator<Item = i16> {
    pcm.chunks_exact(2)
        .map(|bytes| i16::from_le_bytes([bytes[0], bytes[1]]))
}

/// A rollback journal, because a write-ahead log writes each new page twice.
pub(in super::super) fn configure(connection: &Connection) -> rusqlite::Result<()> {
    connection.execute_batch(
        "PRAGMA journal_mode=DELETE;
         PRAGMA synchronous=FULL;
         PRAGMA journal_size_limit=0;
         PRAGMA secure_delete=ON;",
    )
}

pub(super) fn signed(value: u64) -> i64 {
    i64::try_from(value).unwrap_or(i64::MAX)
}

pub(super) fn unsigned(value: i64) -> u64 {
    u64::try_from(value).unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use std::os::unix::fs::PermissionsExt;

    use super::*;

    const SECOND: u64 = canonical_samples(Duration::from_secs(1));

    fn file() -> (tempfile::TempDir, AudioFile) {
        let home = tempfile::tempdir().unwrap();
        std::fs::set_permissions(home.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        let path = home.path().join("sound.db");
        let file = AudioFile::create(&path, &AtRest::for_tests(), AudioRetention::OneDay).unwrap();
        (home, file)
    }

    /// A second of `level` at each of `seconds`.
    fn sound(seconds: Range<u64>, level: i16) -> Vec<Piece> {
        seconds
            .map(|at| Piece::Audio {
                at: at * SECOND,
                samples: vec![level; SECOND as usize],
            })
            .collect()
    }

    fn played(file: &AudioFile, side: Side) -> Vec<i16> {
        let mut played = Vec::new();
        file.replay(side, |samples| {
            played.extend_from_slice(samples);
            true
        })
        .unwrap();
        played
    }

    #[test]
    fn a_recording_without_your_side_has_none() {
        let (_home, mut file) = file();
        let first = 0..SECOND;
        file.save(&Batch {
            theirs: sound(0..1, 5),
            erased: vec![first],
            ..Batch::default()
        })
        .unwrap();

        assert_eq!(file.saved_to(Side::Yours).unwrap(), 0);
        assert!(file.missing(Side::Yours).unwrap().is_empty());
        assert!(file.gaps(Side::Yours).unwrap().is_empty());
        assert!(played(&file, Side::Yours).is_empty());
        assert_eq!(played(&file, Side::Theirs), vec![5; SECOND as usize]);
        file.erase_yours(&[ALL]).unwrap();
        assert_eq!(file.length().unwrap(), SECOND);
    }

    #[test]
    fn a_recording_without_tables_reads_as_empty_and_stays_as_it_is() {
        let (home, file) = file();
        drop(file);
        let path = home.path().join("sound.db");
        std::fs::write(&path, []).unwrap();

        let file = AudioFile::open(&path, &AtRest::for_tests()).unwrap();

        assert_eq!(file.length().unwrap(), 0);
        assert!(file.gaps(Side::Theirs).unwrap().is_empty());
        assert_eq!(std::fs::metadata(&path).unwrap().len(), 0);
    }

    #[test]
    fn a_recording_of_another_version_is_refused() {
        let (home, file) = file();
        file.database
            .pragma_update(None, "user_version", VERSION + 1)
            .unwrap();
        drop(file);

        let opened = AudioFile::open(&home.path().join("sound.db"), &AtRest::for_tests());

        assert!(opened.is_err_and(|error| !error.is_damage()));
    }

    #[test]
    fn an_erased_place_is_silent_across_rows_and_not_missing() {
        let (_home, mut file) = file();
        let lost = |span| {
            Piece::Missing(Missing {
                span,
                cause: Cause::NotSaved,
            })
        };
        let mut yours = sound(1..4, 9);
        yours.push(lost(4 * SECOND..6 * SECOND));
        file.save(&Batch {
            theirs: sound(0..6, 5),
            yours,
            ..Batch::default()
        })
        .unwrap();
        let half = SECOND / 2;

        // The first range cuts two rows, and the second takes the last one.
        for range in [3 * half..5 * half, 6 * half..5 * SECOND] {
            file.save(&Batch {
                erased: vec![range],
                ..Batch::default()
            })
            .unwrap();
        }

        let mut left = vec![0; 4 * SECOND as usize];
        left[2 * half as usize..3 * half as usize].fill(9);
        left[5 * half as usize..6 * half as usize].fill(9);
        assert_eq!(played(&file, Side::Yours), left);
        assert_eq!(file.saved_to(Side::Yours).unwrap(), 4 * SECOND);
        assert_eq!(
            file.missing(Side::Yours).unwrap(),
            [Missing {
                span: 5 * SECOND..6 * SECOND,
                cause: Cause::NotSaved,
            }]
        );
        assert_eq!(played(&file, Side::Theirs), vec![5; 6 * SECOND as usize]);
        file.save(&Batch {
            yours: sound(6..7, 9),
            ..Batch::default()
        })
        .unwrap();
        assert_eq!(played(&file, Side::Yours).len() as u64, 7 * SECOND);
    }

    #[test]
    fn erasing_your_side_leaves_none_of_its_sound_in_the_file() {
        let (_home, mut file) = file();
        file.save(&Batch {
            theirs: sound(0..3, 0x1111),
            yours: sound(0..3, 0x2345),
            ..Batch::default()
        })
        .unwrap();
        let has = |file: &mut AudioFile, level: i16| {
            let sound = level.to_le_bytes().repeat(8);
            let pages = file.database.serialize("main").unwrap();
            pages.windows(sound.len()).any(|bytes| bytes == sound)
        };
        assert!(has(&mut file, 0x2345));

        file.erase_yours(&[ALL]).unwrap();

        assert!(!has(&mut file, 0x2345));
        assert!(has(&mut file, 0x1111));
        assert_eq!(played(&file, Side::Theirs)[0], 0x1111);
    }
}
