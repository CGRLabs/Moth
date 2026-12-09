//! SQLite driver built on `rusqlite`.
//!
//! This is the Rust port of the TypeScript app's `src/main/db/driver.ts`. The
//! durability contract is unchanged: the database runs in WAL mode with
//! `synchronous = FULL` by default, so a committed chunk map survives a hard
//! power cut and not merely an application crash. Tests may open a connection
//! with [`SyncMode::Off`] for speed; the application always uses the default.
//!
//! The TypeScript driver wraps Node's synchronous `node:sqlite`. `rusqlite` is
//! synchronous for the same reason: SQLite writes take microseconds, and a
//! blocking API removes a whole class of "committed but not yet flushed" bugs
//! from the crash-recovery path.

use std::cell::Cell;
use std::fmt;
use std::path::Path;
use std::time::Duration;

use rusqlite::{Connection, OpenFlags, Row};

/// How aggressively SQLite flushes the WAL to stable storage.
///
/// `FULL` survives an OS crash or power loss; `NORMAL` only survives an
/// application crash; `OFF` and `EXTRA` exist for tests and diagnostics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SyncMode {
    Off,
    Normal,
    #[default]
    Full,
    Extra,
}

impl SyncMode {
    /// The token used in `PRAGMA synchronous = <token>`.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Off => "OFF",
            Self::Normal => "NORMAL",
            Self::Full => "FULL",
            Self::Extra => "EXTRA",
        }
    }
}

/// Errors produced by the database layer.
#[derive(Debug)]
pub enum DbError {
    /// The handle was used after [`Database::close`].
    Closed,
    /// Creating the database directory failed.
    Io(std::io::Error),
    /// SQLite itself reported an error.
    Sqlite(rusqlite::Error),
    /// A JSON column could not be serialized.
    Json(String),
}

impl fmt::Display for DbError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => f.write_str("database is closed"),
            Self::Io(err) => write!(f, "database io error: {err}"),
            Self::Sqlite(err) => write!(f, "sqlite error: {err}"),
            Self::Json(err) => write!(f, "json error: {err}"),
        }
    }
}

impl std::error::Error for DbError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(err) => Some(err),
            Self::Sqlite(err) => Some(err),
            Self::Closed | Self::Json(_) => None,
        }
    }
}

impl From<rusqlite::Error> for DbError {
    fn from(value: rusqlite::Error) -> Self {
        Self::Sqlite(value)
    }
}

impl From<std::io::Error> for DbError {
    fn from(value: std::io::Error) -> Self {
        Self::Io(value)
    }
}

pub type DbResult<T> = Result<T, DbError>;

/// Connection tuning, mirroring `DatabaseOptions` in the TypeScript driver.
#[derive(Debug, Clone)]
pub struct DatabaseOptions {
    /// `FULL` (default) survives OS crashes; `OFF` is for tests only.
    pub synchronous: SyncMode,
    /// Open the file read-only and skip all write-oriented pragmas.
    pub readonly: bool,
    /// How long a writer waits for the lock before returning `SQLITE_BUSY`.
    pub busy_timeout: Duration,
}

impl Default for DatabaseOptions {
    fn default() -> Self {
        Self {
            synchronous: SyncMode::Full,
            readonly: false,
            busy_timeout: Duration::from_millis(5_000),
        }
    }
}

/// A single SQLite connection plus the transaction bookkeeping the
/// TypeScript driver keeps in `txDepth`.
///
/// Not `Sync`: a connection is used from one thread at a time, and nesting
/// depth lives in a `Cell`.
pub struct Database {
    conn: Option<Connection>,
    readonly: bool,
    tx_depth: Cell<u32>,
}

impl fmt::Debug for Database {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Database")
            .field("open", &self.conn.is_some())
            .field("readonly", &self.readonly)
            .field("tx_depth", &self.tx_depth.get())
            .finish()
    }
}

impl Database {
    /// Opens (or creates) a database with the application defaults:
    /// WAL, `synchronous = FULL`, foreign keys on.
    pub fn open(path: impl AsRef<Path>) -> DbResult<Self> {
        Self::open_with(path, DatabaseOptions::default())
    }

    /// Opens a database with explicit options.
    pub fn open_with(path: impl AsRef<Path>, options: DatabaseOptions) -> DbResult<Self> {
        let path = path.as_ref();
        if !options.readonly {
            if let Some(parent) = path.parent() {
                if !parent.as_os_str().is_empty() {
                    std::fs::create_dir_all(parent)?;
                }
            }
        }

        let flags = if options.readonly {
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_URI
        } else {
            OpenFlags::SQLITE_OPEN_READ_WRITE
                | OpenFlags::SQLITE_OPEN_CREATE
                | OpenFlags::SQLITE_OPEN_URI
        };
        let conn = Connection::open_with_flags(path, flags)?;
        let db = Self {
            conn: Some(conn),
            readonly: options.readonly,
            tx_depth: Cell::new(0),
        };
        if !options.readonly {
            db.configure(&options)?;
        }
        Ok(db)
    }

    /// Opens an in-memory database (tests, throwaway work).
    pub fn open_in_memory() -> DbResult<Self> {
        Self::open_in_memory_with(DatabaseOptions::default())
    }

    /// Opens an in-memory database with explicit options.
    pub fn open_in_memory_with(options: DatabaseOptions) -> DbResult<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Some(conn),
            readonly: false,
            tx_depth: Cell::new(0),
        };
        db.configure(&options)?;
        Ok(db)
    }

    fn configure(&self, options: &DatabaseOptions) -> DbResult<()> {
        let conn = self.connection()?;
        // journal_mode is special: it reports the effective mode as a row, so
        // it must be queried rather than executed blindly.
        let mode: String = conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") && mode != "memory" {
            tracing::warn!(mode = %mode, "SQLite did not enter WAL mode");
        }
        conn.busy_timeout(options.busy_timeout)?;
        // The mode token comes from the SyncMode enum, never from user input.
        conn.execute_batch(&format!(
            "PRAGMA synchronous = {};
             PRAGMA foreign_keys = ON;
             PRAGMA temp_store = MEMORY;
             PRAGMA wal_autocheckpoint = 512;",
            options.synchronous.as_str()
        ))?;
        Ok(())
    }

    fn connection(&self) -> DbResult<&Connection> {
        self.conn.as_ref().ok_or(DbError::Closed)
    }

    /// Runs one or more statements without parameters.
    pub fn execute_batch(&self, sql: &str) -> DbResult<()> {
        self.connection()?.execute_batch(sql)?;
        Ok(())
    }

    /// Runs a single parameterised statement and returns the changed-row count.
    pub fn execute<P: rusqlite::Params>(&self, sql: &str, params: P) -> DbResult<usize> {
        let conn = self.connection()?;
        let mut statement = conn.prepare_cached(sql)?;
        Ok(statement.execute(params)?)
    }

    /// Runs a query expected to return at most one row.
    pub fn query_one<T, P, F>(&self, sql: &str, params: P, map: F) -> DbResult<Option<T>>
    where
        P: rusqlite::Params,
        F: FnOnce(&Row<'_>) -> T,
    {
        let conn = self.connection()?;
        let mut statement = conn.prepare_cached(sql)?;
        let mut rows = statement.query(params)?;
        match rows.next()? {
            Some(row) => Ok(Some(map(row))),
            None => Ok(None),
        }
    }

    /// Runs a query and maps every row.
    pub fn query_all<T, P, F>(&self, sql: &str, params: P, mut map: F) -> DbResult<Vec<T>>
    where
        P: rusqlite::Params,
        F: FnMut(&Row<'_>) -> T,
    {
        let conn = self.connection()?;
        let mut statement = conn.prepare_cached(sql)?;
        let mut rows = statement.query(params)?;
        let mut out = Vec::new();
        while let Some(row) = rows.next()? {
            out.push(map(row));
        }
        Ok(out)
    }

    /// Convenience for `SELECT count(*)`-shaped queries.
    pub fn query_i64<P: rusqlite::Params>(&self, sql: &str, params: P) -> DbResult<i64> {
        Ok(self
            .query_one(sql, params, |row| row.get::<_, i64>(0).unwrap_or(0))?
            .unwrap_or(0))
    }

    /// Runs `f` inside a transaction.
    ///
    /// `BEGIN IMMEDIATE` takes the write lock up front, turning a potential
    /// mid-transaction `SQLITE_BUSY` into a clean wait governed by
    /// `busy_timeout`. Nested calls use SAVEPOINTs, so repository methods can
    /// be composed freely. A panic inside `f` rolls back and is re-thrown.
    pub fn transaction<T>(&self, f: impl FnOnce(&Self) -> DbResult<T>) -> DbResult<T> {
        self.connection()?;
        let depth = self.tx_depth.get();
        let savepoint = format!("sp_{depth}");

        if depth == 0 {
            self.execute_batch("BEGIN IMMEDIATE")?;
        } else {
            self.execute_batch(&format!("SAVEPOINT {savepoint}"))?;
        }
        self.tx_depth.set(depth + 1);

        let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| f(self)));
        self.tx_depth.set(depth);

        match outcome {
            Ok(Ok(value)) => {
                let finished = if depth == 0 {
                    self.execute_batch("COMMIT")
                } else {
                    self.execute_batch(&format!("RELEASE {savepoint}"))
                };
                match finished {
                    Ok(()) => Ok(value),
                    Err(err) => {
                        let _ = self.rollback(depth, &savepoint);
                        Err(err)
                    }
                }
            }
            Ok(Err(err)) => {
                if let Err(rollback) = self.rollback(depth, &savepoint) {
                    tracing::warn!(error = %rollback, "transaction rollback failed");
                }
                Err(err)
            }
            Err(panic) => {
                let _ = self.rollback(depth, &savepoint);
                std::panic::resume_unwind(panic)
            }
        }
    }

    fn rollback(&self, depth: u32, savepoint: &str) -> DbResult<()> {
        if depth == 0 {
            self.execute_batch("ROLLBACK")
        } else {
            // ROLLBACK TO keeps the savepoint on the stack; RELEASE removes it
            // so an outer transaction cannot accidentally see it again.
            self.execute_batch(&format!("ROLLBACK TO {savepoint}; RELEASE {savepoint}"))
        }
    }

    /// Truncates the WAL into the main database file. Call on clean shutdown.
    pub fn checkpoint(&self) -> DbResult<()> {
        if self.readonly {
            return Ok(());
        }
        self.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
    }

    /// Checkpoints and closes the connection. Idempotent.
    pub fn close(&mut self) -> DbResult<()> {
        let Some(conn) = self.conn.take() else {
            return Ok(());
        };
        if !self.readonly {
            // Best effort: a failed checkpoint must not prevent the close.
            if let Err(err) = conn.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)") {
                tracing::warn!(error = %err, "WAL checkpoint on close failed");
            }
        }
        conn.close().map_err(|(_, err)| DbError::Sqlite(err))
    }

    pub fn is_closed(&self) -> bool {
        self.conn.is_none()
    }

    pub fn is_readonly(&self) -> bool {
        self.readonly
    }
}

/// Wall-clock milliseconds since the Unix epoch, matching `Date.now()`.
/// Saturates to 0 before 1970 and to `i64::MAX` after year 292 million.
pub(crate) fn unix_time_ms() -> i64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    match SystemTime::now().duration_since(UNIX_EPOCH) {
        Ok(duration) => i64::try_from(duration.as_millis()).unwrap_or(i64::MAX),
        Err(_) => 0,
    }
}

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A unique temporary directory removed on drop.
    ///
    /// Declared before the [`Database`](super::Database) in a test so the
    /// connection drops first (Windows refuses to delete an open database).
    pub struct TempDir(PathBuf);

    impl TempDir {
        pub fn new(tag: &str) -> Self {
            let unique = COUNTER.fetch_add(1, Ordering::Relaxed);
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "moth-db-{tag}-{}-{nanos}-{unique}",
                std::process::id()
            ));
            std::fs::create_dir_all(&path).expect("create temp dir");
            Self(path)
        }

        pub fn path(&self) -> &Path {
            &self.0
        }

        pub fn db_path(&self) -> PathBuf {
            self.0.join("moth.db")
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::TempDir;
    use super::*;

    fn pragma(db: &Database, sql: &str) -> String {
        db.query_one(sql, [], |row| {
            match row.get::<_, rusqlite::types::Value>(0) {
                Ok(rusqlite::types::Value::Text(text)) => text,
                Ok(rusqlite::types::Value::Integer(value)) => value.to_string(),
                Ok(other) => format!("{other:?}"),
                Err(_) => String::new(),
            }
        })
        .unwrap()
        .unwrap_or_default()
    }

    #[test]
    fn opens_in_wal_mode_with_full_sync_and_foreign_keys() {
        let dir = TempDir::new("driver-wal");
        let db = Database::open(dir.db_path()).unwrap();

        assert_eq!(pragma(&db, "PRAGMA journal_mode").to_ascii_lowercase(), "wal");
        assert_eq!(pragma(&db, "PRAGMA synchronous"), "2"); // FULL
        assert_eq!(pragma(&db, "PRAGMA foreign_keys"), "1");
        assert!(!db.is_closed());
        assert!(!db.is_readonly());
    }

    #[test]
    fn synchronous_mode_is_configurable() {
        let dir = TempDir::new("driver-sync");
        let db = Database::open_with(
            dir.db_path(),
            DatabaseOptions {
                synchronous: SyncMode::Off,
                ..DatabaseOptions::default()
            },
        )
        .unwrap();

        assert_eq!(pragma(&db, "PRAGMA synchronous"), "0");
        assert_eq!(SyncMode::Full.as_str(), "FULL");
    }

    #[test]
    fn transaction_commits_and_rolls_back() {
        let db = Database::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, value TEXT NOT NULL)")
            .unwrap();

        db.transaction(|tx| {
            tx.execute("INSERT INTO t (id, value) VALUES (?, ?)", (1, "keep"))?;
            Ok(())
        })
        .unwrap();

        let failed: DbResult<()> = db.transaction(|tx| {
            tx.execute("INSERT INTO t (id, value) VALUES (?, ?)", (2, "drop"))?;
            Err(DbError::Closed)
        });
        assert!(failed.is_err());

        let ids = db
            .query_all("SELECT id FROM t ORDER BY id", [], |row| {
                row.get::<_, i64>(0).unwrap_or(-1)
            })
            .unwrap();
        assert_eq!(ids, vec![1]);
    }

    #[test]
    fn nested_transactions_use_savepoints() {
        let db = Database::open_in_memory().unwrap();
        db.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY)").unwrap();

        db.transaction(|outer| {
            outer.execute("INSERT INTO t (id) VALUES (1)", [])?;
            let inner: DbResult<()> = outer.transaction(|inner| {
                inner.execute("INSERT INTO t (id) VALUES (2)", [])?;
                Err(DbError::Closed)
            });
            assert!(inner.is_err());
            outer.execute("INSERT INTO t (id) VALUES (3)", [])?;
            Ok(())
        })
        .unwrap();

        let ids = db
            .query_all("SELECT id FROM t ORDER BY id", [], |row| {
                row.get::<_, i64>(0).unwrap_or(-1)
            })
            .unwrap();
        assert_eq!(ids, vec![1, 3]);
    }

    #[test]
    fn checkpoint_truncates_the_wal() {
        let dir = TempDir::new("driver-checkpoint");
        let db = Database::open(dir.db_path()).unwrap();
        db.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, blob BLOB)")
            .unwrap();
        db.transaction(|tx| {
            for _ in 0..64 {
                tx.execute("INSERT INTO t (blob) VALUES (zeroblob(8192))", [])?;
            }
            Ok(())
        })
        .unwrap();

        let wal = dir.path().join("moth.db-wal");
        assert!(wal.exists());
        assert!(std::fs::metadata(&wal).unwrap().len() > 0);

        db.checkpoint().unwrap();
        assert_eq!(std::fs::metadata(&wal).map(|m| m.len()).unwrap_or(0), 0);
    }

    #[test]
    fn close_is_idempotent_and_marks_the_handle_closed() {
        let mut db = Database::open_in_memory().unwrap();
        db.close().unwrap();
        assert!(db.is_closed());
        db.close().unwrap();

        let err = db.execute_batch("CREATE TABLE t (id INTEGER)").unwrap_err();
        assert!(matches!(err, DbError::Closed));
    }

    #[test]
    fn readonly_connection_rejects_writes() {
        let dir = TempDir::new("driver-readonly");
        {
            let db = Database::open(dir.db_path()).unwrap();
            db.execute_batch("CREATE TABLE t (id INTEGER)").unwrap();
            db.checkpoint().unwrap();
        }

        let db = Database::open_with(
            dir.db_path(),
            DatabaseOptions {
                readonly: true,
                ..DatabaseOptions::default()
            },
        )
        .unwrap();
        assert!(db.is_readonly());
        assert!(db.execute_batch("INSERT INTO t (id) VALUES (1)").is_err());
    }
}
