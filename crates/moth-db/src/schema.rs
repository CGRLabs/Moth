//! Schema definition and forward-only migrations.
//!
//! The TypeScript app shipped fourteen append-only migrations. The Rust
//! rewrite starts from the *final* shape of that schema, consolidated into a
//! single [`Migration`] v1: there are no users of an intermediate Rust schema
//! to upgrade. From here on the rule is unchanged - never edit a shipped
//! migration, append a new one.
//!
//! Importing an existing TypeScript-app `moth.db` in place is a separate
//! milestone (DECISIONS.md D6). It will have to reconcile the legacy
//! `schema_migrations` rows (1..14) with this file, which is why `migrate`
//! tolerates a database whose recorded version is newer than ours instead of
//! replaying anything.

use crate::driver::{Database, DbResult, unix_time_ms};

/// One append-only schema change.
#[derive(Debug, Clone, Copy)]
pub struct Migration {
    pub version: i64,
    pub name: &'static str,
    pub sql: &'static str,
}

/// Every migration, in application order.
pub const MIGRATIONS: &[Migration] = &[Migration {
    version: 1,
    name: "initial_schema",
    sql: r#"
      CREATE TABLE IF NOT EXISTS downloads (
        id                  TEXT PRIMARY KEY,
        url                 TEXT NOT NULL,
        final_url           TEXT,
        filename            TEXT NOT NULL,
        temp_path           TEXT NOT NULL,
        final_path          TEXT,
        file_size           INTEGER NOT NULL DEFAULT 0,
        accept_ranges       INTEGER NOT NULL DEFAULT 0,
        etag                TEXT,
        last_modified       TEXT,
        content_type        TEXT,
        category            TEXT NOT NULL DEFAULT 'other',
        status              TEXT NOT NULL,
        downloaded_bytes    INTEGER NOT NULL DEFAULT 0,
        expected_algorithm  TEXT,
        expected_checksum   TEXT,
        computed_checksum   TEXT,
        priority            INTEGER NOT NULL DEFAULT 0,
        retry_count         INTEGER NOT NULL DEFAULT 0,
        max_retries         INTEGER NOT NULL DEFAULT 5,
        error_code          TEXT,
        error_message       TEXT,
        speed_limit         INTEGER,
        upload_speed_limit  INTEGER,
        torrent_files       TEXT,
        quota_bytes         INTEGER,
        scheduled_start_at  INTEGER,
        connections         INTEGER,
        headers             TEXT NOT NULL DEFAULT '{}',
        created_at          INTEGER NOT NULL,
        updated_at          INTEGER NOT NULL,
        started_at          INTEGER,
        completed_at        INTEGER
      );

      CREATE INDEX IF NOT EXISTS idx_downloads_status    ON downloads(status);
      CREATE INDEX IF NOT EXISTS idx_downloads_priority  ON downloads(priority, created_at);
      CREATE INDEX IF NOT EXISTS idx_downloads_scheduled ON downloads(scheduled_start_at);

      CREATE TABLE IF NOT EXISTS chunks (
        id            TEXT PRIMARY KEY,
        download_id   TEXT NOT NULL REFERENCES downloads(id) ON DELETE CASCADE,
        idx           INTEGER NOT NULL,
        start_byte    INTEGER NOT NULL,
        end_byte      INTEGER NOT NULL,
        size          INTEGER NOT NULL,
        status        TEXT NOT NULL,
        bytes_written INTEGER NOT NULL DEFAULT 0,
        attempts      INTEGER NOT NULL DEFAULT 0,
        last_error    TEXT,
        checksum      TEXT,
        updated_at    INTEGER NOT NULL,
        UNIQUE (download_id, idx)
      );

      CREATE INDEX IF NOT EXISTS idx_chunks_download ON chunks(download_id, idx);
      CREATE INDEX IF NOT EXISTS idx_chunks_status   ON chunks(download_id, status);

      CREATE TABLE IF NOT EXISTS settings (
        key        TEXT PRIMARY KEY,
        value      TEXT NOT NULL,
        updated_at INTEGER NOT NULL
      );

      CREATE TABLE IF NOT EXISTS activity (
        id          INTEGER PRIMARY KEY AUTOINCREMENT,
        download_id TEXT NOT NULL,
        at          INTEGER NOT NULL,
        level       TEXT NOT NULL,
        message     TEXT NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_activity_download ON activity(download_id, at DESC);

      CREATE TABLE IF NOT EXISTS media_metadata (
        download_id   TEXT PRIMARY KEY REFERENCES downloads(id) ON DELETE CASCADE,
        format        TEXT NOT NULL DEFAULT 'unknown',
        title         TEXT,
        artist        TEXT,
        album_artist  TEXT,
        album         TEXT,
        track         INTEGER,
        disc          INTEGER,
        year          INTEGER,
        genre         TEXT,
        artwork_path  TEXT,
        artwork_mime  TEXT,
        artwork_bytes INTEGER,
        source        TEXT NOT NULL DEFAULT 'file',
        written_at    INTEGER,
        created_at    INTEGER NOT NULL,
        updated_at    INTEGER NOT NULL
      );

      CREATE INDEX IF NOT EXISTS idx_media_source ON media_metadata(source);

      CREATE TABLE IF NOT EXISTS queue_plans (
        id                TEXT PRIMARY KEY,
        name              TEXT NOT NULL,
        download_ids      TEXT NOT NULL,
        starts_at         INTEGER NOT NULL,
        duration_minutes  INTEGER NOT NULL,
        mode              TEXT NOT NULL DEFAULT 'window' CHECK (mode IN ('window', 'focus')),
        strategy          TEXT NOT NULL CHECK (strategy IN ('queue-order', 'smallest-first')),
        end_action        TEXT NOT NULL CHECK (end_action IN ('pause', 'continue')),
        status            TEXT NOT NULL CHECK (status IN ('scheduled', 'running', 'completed', 'canceled')),
        created_at        INTEGER NOT NULL,
        ended_at          INTEGER
      );

      CREATE INDEX IF NOT EXISTS idx_queue_plans_status_start ON queue_plans(status, starts_at);
    "#,
},
Migration {
    version: 2,
    name: "download_media_shape_and_destination",
    // Append-only: v1 already shipped, so the review-request fields it could
    // not represent are added here. Every column is nullable so existing rows
    // keep their values untouched.
    sql: r#"
      ALTER TABLE downloads ADD COLUMN media_format TEXT;
      ALTER TABLE downloads ADD COLUMN video_quality INTEGER;
      ALTER TABLE downloads ADD COLUMN audio_format TEXT;
      ALTER TABLE downloads ADD COLUMN subtitle_languages TEXT;
      ALTER TABLE downloads ADD COLUMN destination TEXT;
    "#,
}];

const MIGRATION_TABLE: &str = r#"
  CREATE TABLE IF NOT EXISTS schema_migrations (
    version    INTEGER PRIMARY KEY,
    name       TEXT NOT NULL,
    applied_at INTEGER NOT NULL
  );
"#;

/// Brings the database up to the latest schema version.
///
/// Returns the versions applied during this call. Already-recorded versions
/// are skipped, so opening the same file twice is a no-op.
pub fn migrate(db: &Database) -> DbResult<Vec<i64>> {
    db.execute_batch(MIGRATION_TABLE)?;

    let applied: std::collections::HashSet<i64> = db
        .query_all("SELECT version FROM schema_migrations", [], |row| {
            row.get::<_, i64>(0).unwrap_or(-1)
        })?
        .into_iter()
        .collect();

    let mut performed = Vec::new();
    for migration in MIGRATIONS {
        if applied.contains(&migration.version) {
            continue;
        }
        db.transaction(|tx| {
            tx.execute_batch(migration.sql)?;
            tx.execute(
                "INSERT INTO schema_migrations (version, name, applied_at) VALUES (?, ?, ?)",
                rusqlite::params![migration.version, migration.name, unix_time_ms()],
            )?;
            Ok(())
        })?;
        performed.push(migration.version);
    }
    Ok(performed)
}

/// Highest recorded migration version, or 0 when the table is absent.
pub fn current_schema_version(db: &Database) -> i64 {
    db.query_i64("SELECT MAX(version) FROM schema_migrations", [])
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::test_support::TempDir;

    fn table_names(db: &Database) -> Vec<String> {
        db.query_all(
            "SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name",
            [],
            |row| row.get::<_, String>(0).unwrap_or_default(),
        )
        .unwrap()
    }

    fn index_names(db: &Database) -> Vec<String> {
        db.query_all(
            "SELECT name FROM sqlite_master WHERE type = 'index' AND name NOT LIKE 'sqlite_%' ORDER BY name",
            [],
            |row| row.get::<_, String>(0).unwrap_or_default(),
        )
        .unwrap()
    }

    #[test]
    fn creates_the_expected_tables_and_indexes() {
        let dir = TempDir::new("schema-tables");
        let db = Database::open(dir.db_path()).unwrap();
        assert_eq!(migrate(&db).unwrap(), vec![1, 2]);

        let tables = table_names(&db);
        for expected in [
            "activity",
            "chunks",
            "downloads",
            "media_metadata",
            "queue_plans",
            "schema_migrations",
            "settings",
        ] {
            assert!(tables.iter().any(|name| name == expected), "missing table {expected}");
        }

        let indexes = index_names(&db);
        for expected in [
            "idx_activity_download",
            "idx_chunks_download",
            "idx_chunks_status",
            "idx_downloads_priority",
            "idx_downloads_scheduled",
            "idx_downloads_status",
            "idx_media_source",
            "idx_queue_plans_status_start",
        ] {
            assert!(indexes.iter().any(|name| name == expected), "missing index {expected}");
        }
    }

    #[test]
    fn migrate_is_idempotent_on_the_same_connection() {
        let dir = TempDir::new("schema-idempotent");
        let db = Database::open(dir.db_path()).unwrap();

        assert_eq!(migrate(&db).unwrap(), vec![1, 2]);
        assert!(migrate(&db).unwrap().is_empty());
        assert_eq!(current_schema_version(&db), 2);
        assert_eq!(
            db.query_i64("SELECT COUNT(*) FROM schema_migrations", []).unwrap(),
            2
        );
    }

    #[test]
    fn migrate_is_idempotent_across_reopen() {
        let dir = TempDir::new("schema-reopen");
        {
            let db = Database::open(dir.db_path()).unwrap();
            assert_eq!(migrate(&db).unwrap(), vec![1, 2]);
            db.checkpoint().unwrap();
        }

        let db = Database::open(dir.db_path()).unwrap();
        assert!(migrate(&db).unwrap().is_empty());
        assert_eq!(current_schema_version(&db), 2);
    }

    #[test]
    fn current_schema_version_is_zero_before_migration() {
        let db = Database::open_in_memory().unwrap();
        assert_eq!(current_schema_version(&db), 0);
    }

    #[test]
    fn upgrading_a_v1_database_keeps_existing_rows() {
        let dir = TempDir::new("schema-v1-upgrade");
        let db = Database::open(dir.db_path()).unwrap();

        // Build the exact v1 state: only migration 1 applied and recorded.
        db.execute_batch(MIGRATION_TABLE).unwrap();
        db.execute_batch(MIGRATIONS[0].sql).unwrap();
        db.execute(
            "INSERT INTO schema_migrations (version, name, applied_at) VALUES (1, 'initial_schema', 0)",
            [],
        )
        .unwrap();
        db.execute(
            "INSERT INTO downloads (id, url, filename, temp_path, status, created_at, updated_at)
             VALUES ('legacy', 'https://example.test/a.bin', 'a.bin', 'a.bin.mothpart', 'completed', 10, 20)",
            [],
        )
        .unwrap();

        assert_eq!(migrate(&db).unwrap(), vec![2]);
        assert_eq!(current_schema_version(&db), 2);

        // The old row survived untouched and the new columns default to NULL.
        let row = db
            .query_one(
                "SELECT url, status, file_size, created_at, updated_at,
                        media_format, video_quality, audio_format, subtitle_languages, destination
                   FROM downloads WHERE id = 'legacy'",
                [],
                |row| {
                    (
                        row.get::<_, String>(0).unwrap_or_default(),
                        row.get::<_, String>(1).unwrap_or_default(),
                        row.get::<_, i64>(2).unwrap_or_default(),
                        row.get::<_, i64>(3).unwrap_or_default(),
                        row.get::<_, i64>(4).unwrap_or_default(),
                        row.get::<_, Option<String>>(5).unwrap_or_default(),
                        row.get::<_, Option<i64>>(6).unwrap_or_default(),
                        row.get::<_, Option<String>>(7).unwrap_or_default(),
                        row.get::<_, Option<String>>(8).unwrap_or_default(),
                        row.get::<_, Option<String>>(9).unwrap_or_default(),
                    )
                },
            )
            .unwrap()
            .expect("legacy row still present");
        assert_eq!(row.0, "https://example.test/a.bin");
        assert_eq!(row.1, "completed");
        assert_eq!((row.2, row.3, row.4), (0, 10, 20));
        assert_eq!(row.5, None);
        assert_eq!(row.6, None);
        assert_eq!(row.7, None);
        assert_eq!(row.8, None);
        assert_eq!(row.9, None);
    }

    #[test]
    fn queue_plan_check_constraints_reject_unknown_values() {
        let dir = TempDir::new("schema-checks");
        let db = Database::open(dir.db_path()).unwrap();
        migrate(&db).unwrap();

        let err = db
            .execute(
                "INSERT INTO queue_plans
                   (id, name, download_ids, starts_at, duration_minutes, mode, strategy, end_action, status, created_at)
                 VALUES ('p', 'plan', '[]', 0, 10, 'nonsense', 'queue-order', 'pause', 'scheduled', 0)",
                [],
            )
            .unwrap_err();
        assert!(matches!(err, crate::driver::DbError::Sqlite(_)));
    }
}
