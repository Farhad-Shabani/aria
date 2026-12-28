use std::path::Path;
use std::time::Duration;

use aria_kit::cancel::CancelToken;
use aria_platform::sqlite::{AtRest, Database, DriftedMode, Ownership, Policy};
use rusqlite::{Row, params};
use time::Date;
use time::format_description::BorrowedFormatItem;
use time::macros::format_description;

use super::summary::DayUsage;
use super::{StatsError, StatsSummary, Usage};

pub const DIRECTORY: &str = ".aria/stats";
pub const DB_FILE: &str = "stats.db";
const DATABASE_POLICY: Policy = Policy {
    max_bytes: 4 * 1024 * 1024,
    busy_timeout: Duration::from_millis(250),
    ownership: Ownership::Exclusive { lock: "stats.lock" },
    drifted_mode: DriftedMode::Refuse,
};
const SCHEMA_VERSION: u32 = 1;
const SCHEMA: &str = "CREATE TABLE days (
        day            TEXT PRIMARY KEY,
        words          INTEGER NOT NULL DEFAULT 0,
        recorded_ms    INTEGER NOT NULL DEFAULT 0,
        transcribed_ms INTEGER NOT NULL DEFAULT 0,
        asks           INTEGER NOT NULL DEFAULT 0
    ) STRICT, WITHOUT ROWID;";
/// Text order must match calendar order for `ORDER BY day`.
const DAY: &[BorrowedFormatItem<'_>] = format_description!("[year]-[month]-[day]");

pub struct Store {
    database: Database,
}

impl Store {
    /// Creates the database if there is none.
    pub fn open(
        directory: &Path,
        at_rest: &AtRest,
        cancel: &CancelToken,
    ) -> Result<Self, StatsError> {
        let mut database =
            Database::open(&directory.join(DB_FILE), &DATABASE_POLICY, at_rest, cancel)?;
        let version: u32 = database.pragma_query_value(None, "user_version", |row| row.get(0))?;
        if version > SCHEMA_VERSION {
            return Err(StatsError::Newer);
        }
        database.execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=FULL;
             PRAGMA journal_size_limit=0;
             PRAGMA secure_delete=ON;",
        )?;
        if version == 0 {
            create_schema(&mut database)?;
        }
        Ok(Self { database })
    }

    pub fn add(&mut self, date: Date, usage: Usage) -> Result<(), StatsError> {
        let Usage {
            words,
            recorded_ms,
            transcribed_ms,
            asks,
        } = usage;
        self.database.execute(
            "INSERT INTO days(day,words,recorded_ms,transcribed_ms,asks)
                VALUES (?1,?2,?3,?4,?5) ON CONFLICT(day) DO UPDATE SET
                words=words+excluded.words,
                recorded_ms=recorded_ms+excluded.recorded_ms,
                transcribed_ms=transcribed_ms+excluded.transcribed_ms,
                asks=asks+excluded.asks",
            params![
                date.format(DAY).map_err(|_| StatsError::Corrupt)?,
                saved(words)?,
                saved(recorded_ms)?,
                saved(transcribed_ms)?,
                saved(asks)?,
            ],
        )?;
        Ok(())
    }

    pub fn has_totals(&self) -> Result<bool, StatsError> {
        Ok(self
            .database
            .query_row("SELECT EXISTS(SELECT 1 FROM days)", [], |row| row.get(0))?)
    }

    pub fn summary(
        &self,
        today: Date,
        cancel: &CancelToken,
    ) -> Result<Option<StatsSummary>, StatsError> {
        let mut statement = self
            .database
            .prepare("SELECT day,words,recorded_ms,transcribed_ms,asks FROM days ORDER BY day")?;
        let mut rows = statement.query([])?;
        let mut days = Vec::new();
        while let Some(row) = rows.next()? {
            check_cancelled(cancel)?;
            days.push(day_usage(row)?);
        }
        StatsSummary::from_days(&days, today)
    }

    /// Cancellation after the last check can't stop the commit.
    pub fn reset(&mut self, cancel: &CancelToken) -> Result<(), StatsError> {
        let transaction = self.database.transaction()?;
        transaction.execute("DELETE FROM days", [])?;
        check_cancelled(cancel)?;
        transaction.commit()?;
        Ok(())
    }

    /// Deletes a database that can't be opened. No `Store` may be open on it.
    pub fn delete(directory: &Path) -> Result<(), StatsError> {
        Ok(Database::delete(
            &directory.join(DB_FILE),
            &DATABASE_POLICY,
        )?)
    }
}

/// An unversioned file with an existing schema may belong to another application.
fn create_schema(database: &mut Database) -> Result<(), StatsError> {
    let transaction = database.transaction()?;
    let is_empty: bool = transaction.query_row(
        "SELECT NOT EXISTS(SELECT 1 FROM sqlite_schema)",
        [],
        |row| row.get(0),
    )?;
    if !is_empty {
        return Err(StatsError::Corrupt);
    }
    transaction.execute_batch(SCHEMA)?;
    transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
    transaction.commit()?;
    Ok(())
}

fn day_usage(row: &Row<'_>) -> Result<DayUsage, StatsError> {
    let count = |column: usize| -> Result<u64, StatsError> {
        u64::try_from(row.get::<_, i64>(column)?).map_err(|_negative| StatsError::Corrupt)
    };
    Ok(DayUsage {
        date: Date::parse(&row.get::<_, String>(0)?, DAY).map_err(|_| StatsError::Corrupt)?,
        usage: Usage {
            words: count(1)?,
            recorded_ms: count(2)?,
            transcribed_ms: count(3)?,
            asks: count(4)?,
        },
    })
}

fn saved(count: u64) -> Result<i64, StatsError> {
    i64::try_from(count).map_err(|_too_large| StatsError::Corrupt)
}

fn check_cancelled(cancel: &CancelToken) -> Result<(), StatsError> {
    if cancel.is_cancelled() {
        return Err(StatsError::Cancelled);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use aria_primitives::error_chain;
    use time::macros::date;

    use super::*;

    const TODAY: Date = date!(2027 - 01 - 20);

    fn open(directory: &Path) -> Result<Store, StatsError> {
        Store::open(directory, &AtRest::for_tests(), &CancelToken::never())
    }

    fn new_store() -> (tempfile::TempDir, Store) {
        let home = tempfile::tempdir().unwrap();
        let store = open(home.path()).unwrap();
        (home, store)
    }

    fn words(store: &Store) -> Option<u64> {
        let summary = store.summary(TODAY, &CancelToken::never()).unwrap()?;
        Some(summary.dictation?.words)
    }

    fn dictated(words: u32) -> Usage {
        Usage::dictation(words, Duration::from_secs(1))
    }

    #[test]
    fn totals_add_up_across_restarts_until_a_reset() {
        let (home, mut store) = new_store();
        assert!(!store.has_totals().unwrap());
        store.add(TODAY, dictated(3)).unwrap();
        store.add(TODAY, Usage::ask()).unwrap();
        drop(store);

        let mut store = open(home.path()).unwrap();
        store.add(TODAY, dictated(4)).unwrap();
        assert_eq!(words(&store), Some(7));

        store.reset(&CancelToken::never()).unwrap();
        assert!(!store.has_totals().unwrap());
        assert_eq!(words(&store), None);
        store.add(TODAY, dictated(1)).unwrap();
        assert_eq!(words(&store), Some(1));
    }

    #[test]
    fn a_reset_cancelled_before_it_commits_deletes_nothing() {
        let (_home, mut store) = new_store();
        store.add(TODAY, dictated(3)).unwrap();
        let cancel = CancelToken::new();
        cancel.cancel();

        assert!(matches!(store.reset(&cancel), Err(StatsError::Cancelled)));

        assert_eq!(words(&store), Some(3));
    }

    #[test]
    fn only_an_empty_unversioned_file_becomes_a_stats_database() {
        for (statement, is_accepted) in [
            ("PRAGMA user_version=0", true),
            ("CREATE TABLE other (id INTEGER)", false),
            ("PRAGMA user_version=2", false),
        ] {
            let home = tempfile::tempdir().unwrap();
            let database = Database::open(
                &home.path().join(DB_FILE),
                &DATABASE_POLICY,
                &AtRest::for_tests(),
                &CancelToken::never(),
            )
            .unwrap();
            database.execute_batch(statement).unwrap();
            drop(database);

            assert_eq!(open(home.path()).is_ok(), is_accepted, "{statement}");
        }
    }

    #[test]
    fn a_day_holds_counts_and_nothing_else() {
        let (_home, store) = new_store();
        let columns: Vec<String> = store
            .database
            .prepare(
                "SELECT t.name || '.' || c.name FROM sqlite_schema t, pragma_table_info(t.name) c",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert_eq!(
            columns,
            [
                "days.day",
                "days.words",
                "days.recorded_ms",
                "days.transcribed_ms",
                "days.asks",
            ]
        );
    }

    #[test]
    fn an_unreadable_row_is_an_error_that_quotes_nothing() {
        for row in ["('2027-13-45',1)", "('2027-01-20',-987654)"] {
            let (_home, store) = new_store();
            store
                .database
                .execute_batch(&format!("INSERT INTO days(day,words) VALUES {row}"))
                .unwrap();

            let error = store
                .summary(TODAY, &CancelToken::never())
                .expect_err("unreadable");

            assert!(matches!(error, StatsError::Corrupt), "{row}");
            assert_eq!(error_chain(&error), "the saved stats can't be read");
        }
        let refused = rusqlite::Error::IntegralValueOutOfRange(1, 987_654);
        let shown = error_chain(&StatsError::from(refused));
        assert!(!shown.contains("987"), "{shown}");
    }
}
