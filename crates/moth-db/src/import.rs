//! Import an existing TypeScript-era `moth.db` into a Moth-Rust database.
//!
//! The legacy app shipped fourteen forward-only migrations (the original
//! `src/main/db/schema.ts`). This module opens that file strictly read-only,
//! records its highest `schema_migrations` version, and copies the rows we
//! still understand into a target database that already has the consolidated
//! Rust schema.
//!
//! The same defensive rules as the repositories apply, because a legacy file
//! can be older than the current shape, half-migrated, or edited by hand:
//!
//! - every column is read **by name**, never by position, so a database that
//!   predates a later `ALTER TABLE` still imports;
//! - a column absent from an older legacy version gets a documented default;
//! - ids, chunk checksums, `bytes_written` and `downloaded_bytes` are copied
//!   verbatim, so a resumed transfer keeps its progress;
//! - one unreadable or corrupt row never aborts the import: it is skipped and
//!   recorded in [`ImportReport::warnings`];
//! - a row whose primary key already exists in the target is skipped, never
//!   overwritten;
//! - the whole copy runs inside one target transaction, so an error leaves
//!   the target exactly as it was.
//!
//! Defaults for columns missing from older legacy schemas:
//!
//! | column | default when absent |
//! |---|---|
//! | `downloads.quota_bytes` (v11+) | `NULL` |
//! | `downloads.upload_speed_limit` (v12+) | `NULL` |
//! | `downloads.torrent_files` (v12+) | `NULL` (all torrent files wanted) |
//! | `queue_plans.mode` (v13+) | `'window'` |
//!
//! Tables that a legacy version does not have yet (`media_metadata` before
//! v2, `queue_plans` before v10) are skipped.

use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::time::Duration;

use moth_core::{QueuePlanEndAction, QueuePlanMode, QueuePlanStatus, QueuePlanStrategy};
use rusqlite::types::{Value, ValueRef};
use rusqlite::{Connection, OpenFlags, Row};

use crate::driver::{Database, DbError, DbResult};
use crate::media_repository::{MediaFormat, MediaMetadataSource};
use crate::repositories::{
    category_as_str, category_from, chunk_status_as_str, chunk_status_from, col_bool, col_i64,
    col_opt_i64, col_opt_text, col_opt_u32, col_opt_u64, col_text, col_u32, col_u64,
    download_status_from, headers_from, placeholders_for, raw_value, torrent_files_from,
    value_bool, value_i64, value_opt_i64, value_opt_text, value_opt_u64, value_owned_opt_text,
    value_text, value_u64,
};

/// Highest TypeScript-era migration this importer understands.
pub const LEGACY_SCHEMA_VERSION: i64 = 14;

/// What one import copied and what it had to leave behind.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ImportReport {
    /// Highest `schema_migrations` version found in the legacy file.
    pub legacy_version: i64,
    pub downloads_imported: u64,
    /// Downloads skipped because of a duplicate id, an empty id, or a target
    /// constraint rejection.
    pub downloads_skipped: u64,
    pub chunks_imported: u64,
    pub settings_imported: u64,
    pub queue_plans_imported: u64,
    pub media_imported: u64,
    /// Every row-level problem, in the order it was seen.
    pub warnings: Vec<String>,
}

impl ImportReport {
    /// One-line human summary, suitable for a log line or the UI.
    pub fn summary(&self) -> String {
        format!(
            "legacy schema v{}: imported {} download(s), {} chunk(s), {} setting(s), \
             {} queue plan(s), {} media row(s); skipped {} download(s); {} warning(s)",
            self.legacy_version,
            self.downloads_imported,
            self.chunks_imported,
            self.settings_imported,
            self.queue_plans_imported,
            self.media_imported,
            self.downloads_skipped,
            self.warnings.len()
        )
    }
}

/// Copies a legacy TypeScript-app database into `target`.
///
/// `legacy_path` is opened read-only and is never written to. `target` must
/// already have the Rust schema (see [`crate::schema::migrate`]). Existing
/// target rows are left alone; the whole copy is one transaction.
pub fn import_legacy_database(legacy_path: &Path, target: &Database) -> DbResult<ImportReport> {
    let legacy = open_legacy(legacy_path)?;
    let legacy_version = read_legacy_version(&legacy)?;
    let schema = LegacySchema::load(&legacy)?;

    target.transaction(|tx| {
        let mut report = ImportReport {
            legacy_version,
            ..ImportReport::default()
        };
        import_downloads(&legacy, &schema, tx, &mut report)?;
        import_chunks(&legacy, &schema, tx, &mut report)?;
        import_settings(&legacy, &schema, tx, &mut report)?;
        import_queue_plans(&legacy, &schema, tx, &mut report)?;
        import_media_metadata(&legacy, &schema, tx, &mut report)?;
        Ok(report)
    })
}

// --- legacy connection ------------------------------------------------------

fn open_legacy(path: &Path) -> DbResult<Connection> {
    // READ_ONLY is the only open mode used for the legacy file: SQLite itself
    // refuses every write, so a bug here cannot damage the user's old data.
    let connection = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)?;
    connection.busy_timeout(Duration::from_millis(5_000))?;
    Ok(connection)
}

fn read_legacy_version(connection: &Connection) -> DbResult<i64> {
    let has_table: i64 = connection.query_row(
        "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'schema_migrations'",
        [],
        |row| row.get(0),
    )?;
    if has_table == 0 {
        return Err(legacy_error(
            "legacy database has no schema_migrations table",
        ));
    }

    let version: Option<i64> =
        connection.query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
            row.get(0)
        })?;
    match version {
        Some(version) if (1..=LEGACY_SCHEMA_VERSION).contains(&version) => Ok(version),
        Some(version) => Err(legacy_error(format!(
            "unsupported legacy schema version {version}; expected 1..={LEGACY_SCHEMA_VERSION}"
        ))),
        None => Err(legacy_error("legacy schema_migrations table is empty")),
    }
}

fn legacy_error(message: impl Into<String>) -> DbError {
    DbError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message.into(),
    ))
}

// --- legacy schema introspection -------------------------------------------

const LEGACY_TABLES: &[&str] = &[
    "downloads",
    "chunks",
    "settings",
    "queue_plans",
    "media_metadata",
];

/// Which tables and columns the legacy file actually has.
struct LegacySchema {
    columns: BTreeMap<&'static str, HashSet<String>>,
}

impl LegacySchema {
    fn load(connection: &Connection) -> DbResult<Self> {
        let mut columns = BTreeMap::new();
        for table in LEGACY_TABLES {
            columns.insert(*table, table_columns(connection, table)?);
        }
        Ok(Self { columns })
    }

    fn table_exists(&self, table: &str) -> bool {
        self.columns
            .get(table)
            .is_some_and(|columns| !columns.is_empty())
    }

    fn has(&self, table: &str, column: &str) -> bool {
        self.columns
            .get(table)
            .is_some_and(|columns| columns.contains(column))
    }
}

fn table_columns(connection: &Connection, table: &str) -> DbResult<HashSet<String>> {
    let mut statement = connection.prepare("SELECT name FROM pragma_table_info(?)")?;
    let rows = statement.query_map([table], |row| row.get::<_, String>(0))?;
    Ok(rows.collect::<rusqlite::Result<HashSet<_>>>()?)
}

/// Iterates `SELECT *` over one legacy table.
///
/// The closure sees every row; a row-stream error (a corrupt page, an I/O
/// error) stops this table and is returned as a warning, never as a failure.
/// Errors from the closure itself - a broken target, not a bad row - still
/// propagate and roll the transaction back.
fn for_each_legacy_row<F>(connection: &Connection, table: &str, mut f: F) -> DbResult<Vec<String>>
where
    F: FnMut(&Row<'_>) -> DbResult<()>,
{
    let mut warnings = Vec::new();
    // `table` comes from LEGACY_TABLES, never from user input.
    let mut statement = connection.prepare(&format!("SELECT * FROM \"{table}\""))?;
    let mut rows = statement.query([])?;
    loop {
        match rows.next() {
            Ok(Some(row)) => f(row)?,
            Ok(None) => break,
            Err(err) => {
                warnings.push(format!(
                    "{table}: stopped reading after a row error ({err}); later rows were not imported"
                ));
                break;
            }
        }
    }
    Ok(warnings)
}

// --- enum-like value validation --------------------------------------------

const DOWNLOAD_STATUSES: &[&str] = &[
    "queued",
    "connecting",
    "downloading",
    "paused",
    "verifying",
    "completed",
    "failed",
    "canceled",
    "scheduled",
    "review",
];

const DOWNLOAD_CATEGORIES: &[&str] = &[
    "video",
    "audio",
    "document",
    "archive",
    "executable",
    "image",
    "installer",
    "other",
];

const CHUNK_STATUSES: &[&str] = &["pending", "active", "complete"];

const CHECKSUM_ALGORITHMS: &[&str] = &["fast", "md5", "sha1", "sha256", "sha512"];

const ERROR_CODES: &[&str] = &[
    "NETWORK",
    "TIMEOUT",
    "HTTP_CLIENT_ERROR",
    "HTTP_SERVER_ERROR",
    "HTTP_TOO_MANY_REQUESTS",
    "RANGE_UNSUPPORTED",
    "FILE_IO",
    "DISK_FULL",
    "CHECKSUM_MISMATCH",
    "CANCELED",
    "PAUSED",
    "PRECONDITION_FAILED",
    "INTERNAL",
];

const MEDIA_FORMATS: &[&str] = &["mp3", "mp4", "matroska", "flac", "ogg", "wav", "unknown"];

const MEDIA_SOURCES: &[&str] = &["file", "page", "filename", "manual"];

// --- target helpers ---------------------------------------------------------

/// True when the target already holds a row with this primary key.
fn target_has(target: &Database, table: &str, column: &str, value: &str) -> DbResult<bool> {
    // Table and column names are internal constants, never user input.
    let sql = format!("SELECT 1 FROM {table} WHERE {column} = ? LIMIT 1");
    Ok(target.query_one(&sql, [value], |_| ())?.is_some())
}

/// A constraint violation means this row does not fit the target schema
/// (orphan foreign key, duplicate unique key); anything else is a real
/// failure and must abort the import.
fn is_row_level(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if code.code == rusqlite::ErrorCode::ConstraintViolation
    )
}

/// Executes one insert, counting it or recording a row-level rejection.
#[allow(clippy::too_many_arguments)]
fn insert_row(
    target: &Database,
    sql: &str,
    params: Vec<Value>,
    warnings: &mut Vec<String>,
    imported: &mut u64,
    table: &str,
    key: &str,
) -> DbResult<()> {
    match target.execute(sql, rusqlite::params_from_iter(params)) {
        Ok(_) => *imported += 1,
        Err(DbError::Sqlite(err)) if is_row_level(&err) => {
            warnings.push(format!(
                "{table}[{key}]: rejected by target constraints; skipped ({err})"
            ));
        }
        Err(err) => return Err(err),
    }
    Ok(())
}

fn download_ids_from(value: ValueRef<'_>) -> Option<Vec<String>> {
    let ValueRef::Text(bytes) = value else {
        return None;
    };
    let text = std::str::from_utf8(bytes).ok()?;
    let parsed: serde_json::Value = serde_json::from_str(text).ok()?;
    parsed
        .as_array()?
        .iter()
        .map(|item| item.as_str().map(str::to_owned))
        .collect()
}

// --- downloads --------------------------------------------------------------

const DOWNLOAD_COLUMNS: &[&str] = &[
    "id",
    "url",
    "final_url",
    "filename",
    "temp_path",
    "final_path",
    "file_size",
    "accept_ranges",
    "etag",
    "last_modified",
    "content_type",
    "category",
    "status",
    "downloaded_bytes",
    "expected_algorithm",
    "expected_checksum",
    "computed_checksum",
    "priority",
    "retry_count",
    "max_retries",
    "error_code",
    "error_message",
    "speed_limit",
    "upload_speed_limit",
    "torrent_files",
    "quota_bytes",
    "scheduled_start_at",
    "connections",
    "headers",
    "created_at",
    "updated_at",
    "started_at",
    "completed_at",
];

fn import_downloads(
    legacy: &Connection,
    schema: &LegacySchema,
    target: &Database,
    report: &mut ImportReport,
) -> DbResult<()> {
    if !schema.table_exists("downloads") {
        report
            .warnings
            .push("downloads: table missing from the legacy database; nothing imported".to_owned());
        return Ok(());
    }

    let insert_sql = format!(
        "INSERT INTO downloads ({}) VALUES ({})",
        DOWNLOAD_COLUMNS.join(", "),
        placeholders_for(DOWNLOAD_COLUMNS.len())
    );

    let mut warnings = for_each_legacy_row(legacy, "downloads", |row| {
        let id = col_text(row, "id", "");
        if id.is_empty() {
            report.downloads_skipped += 1;
            report
                .warnings
                .push("downloads: skipped a row with an empty id".to_owned());
            return Ok(());
        }
        if target_has(target, "downloads", "id", &id)? {
            report.downloads_skipped += 1;
            report.warnings.push(format!(
                "downloads[{id}]: already present in target; skipped"
            ));
            return Ok(());
        }

        let raw_status = col_text(row, "status", "queued");
        if !DOWNLOAD_STATUSES.contains(&raw_status.as_str()) {
            report.warnings.push(format!(
                "downloads[{id}]: unknown status {raw_status:?}; importing as \"queued\""
            ));
        }
        let status = download_status_from(&raw_status).as_str();

        let raw_category = col_text(row, "category", "other");
        if !DOWNLOAD_CATEGORIES.contains(&raw_category.as_str()) {
            report.warnings.push(format!(
                "downloads[{id}]: unknown category {raw_category:?}; importing as \"other\""
            ));
        }
        let category = category_as_str(category_from(&raw_category));

        // The checksum only means something as an algorithm/value pair; a
        // half-populated or unknown pair is dropped exactly like the row
        // mapper does when it reads the column back.
        let mut expected_algorithm = col_opt_text(row, "expected_algorithm");
        let mut expected_checksum = col_opt_text(row, "expected_checksum");
        match expected_algorithm.as_deref() {
            Some(raw) if !CHECKSUM_ALGORITHMS.contains(&raw) => {
                report.warnings.push(format!(
                    "downloads[{id}]: unknown checksum algorithm {raw:?}; checksum dropped"
                ));
                expected_algorithm = None;
                expected_checksum = None;
            }
            Some(_) if expected_checksum.is_none() => expected_algorithm = None,
            None => expected_checksum = None,
            _ => {}
        }

        let mut error_code = col_opt_text(row, "error_code");
        if let Some(raw) = error_code.as_deref() {
            if !ERROR_CODES.contains(&raw) {
                report.warnings.push(format!(
                    "downloads[{id}]: unknown error code {raw:?}; cleared"
                ));
                error_code = None;
            }
        }

        let headers = match raw_value(row, "headers") {
            ValueRef::Text(bytes) if !bytes.is_empty() => {
                let valid = std::str::from_utf8(bytes)
                    .ok()
                    .and_then(|text| serde_json::from_str::<serde_json::Value>(text).ok())
                    .is_some_and(|value| value.is_object());
                if !valid {
                    report
                        .warnings
                        .push(format!("downloads[{id}]: corrupt headers JSON; using {{}}"));
                }
                headers_from(ValueRef::Text(bytes))
            }
            value => headers_from(value),
        };
        let headers_json = serde_json::to_string(&headers).unwrap_or_else(|_| "{}".to_owned());

        let torrent_files = if schema.has("downloads", "torrent_files") {
            let raw = raw_value(row, "torrent_files");
            let files = torrent_files_from(raw);
            if files.is_none() && !matches!(raw, ValueRef::Null) {
                report.warnings.push(format!(
                    "downloads[{id}]: invalid torrent_files selection; using all files"
                ));
            }
            files.map_or(Value::Null, |files| {
                Value::Text(serde_json::to_string(&files).unwrap_or_else(|_| "null".to_owned()))
            })
        } else {
            Value::Null
        };

        let quota_bytes = if schema.has("downloads", "quota_bytes") {
            value_opt_u64(col_opt_u64(row, "quota_bytes"))
        } else {
            Value::Null
        };
        let upload_speed_limit = if schema.has("downloads", "upload_speed_limit") {
            value_opt_u64(col_opt_u64(row, "upload_speed_limit"))
        } else {
            Value::Null
        };

        let params = vec![
            value_text(&id),
            value_text(&col_text(row, "url", "")),
            value_opt_text(col_opt_text(row, "final_url").as_deref()),
            value_text(&col_text(row, "filename", "download")),
            value_text(&col_text(row, "temp_path", "")),
            value_opt_text(col_opt_text(row, "final_path").as_deref()),
            value_u64(col_u64(row, "file_size", 0)),
            value_bool(col_bool(row, "accept_ranges")),
            value_opt_text(col_opt_text(row, "etag").as_deref()),
            value_opt_text(col_opt_text(row, "last_modified").as_deref()),
            value_opt_text(col_opt_text(row, "content_type").as_deref()),
            value_text(category),
            value_text(status),
            value_u64(col_u64(row, "downloaded_bytes", 0)),
            value_owned_opt_text(&expected_algorithm),
            value_owned_opt_text(&expected_checksum),
            value_opt_text(col_opt_text(row, "computed_checksum").as_deref()),
            value_i64(col_i64(row, "priority", 0)),
            value_i64(i64::from(col_u32(row, "retry_count", 0))),
            value_i64(i64::from(col_u32(row, "max_retries", 5))),
            value_owned_opt_text(&error_code),
            value_opt_text(col_opt_text(row, "error_message").as_deref()),
            value_opt_u64(col_opt_u64(row, "speed_limit")),
            upload_speed_limit,
            torrent_files,
            quota_bytes,
            value_opt_i64(col_opt_i64(row, "scheduled_start_at")),
            col_opt_u32(row, "connections")
                .map_or(Value::Null, |value| value_i64(i64::from(value))),
            Value::Text(headers_json),
            value_i64(col_i64(row, "created_at", 0)),
            value_i64(col_i64(row, "updated_at", 0)),
            value_opt_i64(col_opt_i64(row, "started_at")),
            value_opt_i64(col_opt_i64(row, "completed_at")),
        ];

        insert_row(
            target,
            &insert_sql,
            params,
            &mut report.warnings,
            &mut report.downloads_imported,
            "downloads",
            &id,
        )
    })?;
    report.warnings.append(&mut warnings);
    Ok(())
}

// --- chunks -----------------------------------------------------------------

const CHUNK_COLUMNS: &[&str] = &[
    "id",
    "download_id",
    "idx",
    "start_byte",
    "end_byte",
    "size",
    "status",
    "bytes_written",
    "attempts",
    "last_error",
    "checksum",
    "updated_at",
];

fn import_chunks(
    legacy: &Connection,
    schema: &LegacySchema,
    target: &Database,
    report: &mut ImportReport,
) -> DbResult<()> {
    if !schema.table_exists("chunks") {
        return Ok(());
    }

    let insert_sql = format!(
        "INSERT INTO chunks ({}) VALUES ({})",
        CHUNK_COLUMNS.join(", "),
        placeholders_for(CHUNK_COLUMNS.len())
    );

    let mut warnings = for_each_legacy_row(legacy, "chunks", |row| {
        let id = col_text(row, "id", "");
        let download_id = col_text(row, "download_id", "");
        if id.is_empty() || download_id.is_empty() {
            report
                .warnings
                .push("chunks: skipped a row with an empty id or download_id".to_owned());
            return Ok(());
        }
        if target_has(target, "chunks", "id", &id)? {
            report
                .warnings
                .push(format!("chunks[{id}]: already present in target; skipped"));
            return Ok(());
        }
        if !target_has(target, "downloads", "id", &download_id)? {
            report.warnings.push(format!(
                "chunks[{id}]: parent download {download_id} was not imported; skipped"
            ));
            return Ok(());
        }

        let raw_status = col_text(row, "status", "pending");
        if !CHUNK_STATUSES.contains(&raw_status.as_str()) {
            report.warnings.push(format!(
                "chunks[{id}]: unknown status {raw_status:?}; importing as \"pending\""
            ));
        }
        let status = chunk_status_as_str(chunk_status_from(&raw_status));

        // bytes_written and checksum are progress: copied verbatim.
        let params = vec![
            value_text(&id),
            value_text(&download_id),
            value_i64(i64::from(col_u32(row, "idx", 0))),
            value_u64(col_u64(row, "start_byte", 0)),
            value_u64(col_u64(row, "end_byte", 0)),
            value_u64(col_u64(row, "size", 0)),
            value_text(status),
            value_u64(col_u64(row, "bytes_written", 0)),
            value_i64(i64::from(col_u32(row, "attempts", 0))),
            value_opt_text(col_opt_text(row, "last_error").as_deref()),
            value_opt_text(col_opt_text(row, "checksum").as_deref()),
            value_i64(col_i64(row, "updated_at", 0)),
        ];

        insert_row(
            target,
            &insert_sql,
            params,
            &mut report.warnings,
            &mut report.chunks_imported,
            "chunks",
            &id,
        )
    })?;
    report.warnings.append(&mut warnings);
    Ok(())
}

// --- settings ---------------------------------------------------------------

fn import_settings(
    legacy: &Connection,
    schema: &LegacySchema,
    target: &Database,
    report: &mut ImportReport,
) -> DbResult<()> {
    if !schema.table_exists("settings") {
        return Ok(());
    }

    let mut warnings = for_each_legacy_row(legacy, "settings", |row| {
        let key = col_text(row, "key", "");
        if key.is_empty() {
            report
                .warnings
                .push("settings: skipped a row with an empty key".to_owned());
            return Ok(());
        }
        if target_has(target, "settings", "key", &key)? {
            report.warnings.push(format!(
                "settings[{key}]: already present in target; skipped"
            ));
            return Ok(());
        }

        // Settings values are opaque JSON/text; the settings repository
        // validates them when a caller asks for a typed value.
        let params = vec![
            value_text(&key),
            value_text(&col_text(row, "value", "")),
            value_i64(col_i64(row, "updated_at", 0)),
        ];
        insert_row(
            target,
            "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, ?)",
            params,
            &mut report.warnings,
            &mut report.settings_imported,
            "settings",
            &key,
        )
    })?;
    report.warnings.append(&mut warnings);
    Ok(())
}

// --- queue plans ------------------------------------------------------------

const QUEUE_PLAN_COLUMNS: &[&str] = &[
    "id",
    "name",
    "download_ids",
    "starts_at",
    "duration_minutes",
    "mode",
    "strategy",
    "end_action",
    "status",
    "created_at",
    "ended_at",
];

fn import_queue_plans(
    legacy: &Connection,
    schema: &LegacySchema,
    target: &Database,
    report: &mut ImportReport,
) -> DbResult<()> {
    if !schema.table_exists("queue_plans") {
        return Ok(());
    }

    let insert_sql = format!(
        "INSERT INTO queue_plans ({}) VALUES ({})",
        QUEUE_PLAN_COLUMNS.join(", "),
        placeholders_for(QUEUE_PLAN_COLUMNS.len())
    );

    let mut warnings = for_each_legacy_row(legacy, "queue_plans", |row| {
        let id = col_text(row, "id", "");
        let name = col_text(row, "name", "");
        if id.is_empty() || name.is_empty() {
            report
                .warnings
                .push("queue_plans: skipped a row with an empty id or name".to_owned());
            return Ok(());
        }
        if target_has(target, "queue_plans", "id", &id)? {
            report.warnings.push(format!(
                "queue_plans[{id}]: already present in target; skipped"
            ));
            return Ok(());
        }

        // v13 added `mode`; older databases default to `window`.
        let mode_raw = if schema.has("queue_plans", "mode") {
            col_text(row, "mode", "window")
        } else {
            "window".to_owned()
        };
        let parsed = (
            QueuePlanMode::parse(&mode_raw),
            QueuePlanStrategy::parse(&col_text(row, "strategy", "")),
            QueuePlanEndAction::parse(&col_text(row, "end_action", "")),
            QueuePlanStatus::parse(&col_text(row, "status", "")),
        );
        let (Some(mode), Some(strategy), Some(end_action), Some(status)) = parsed else {
            report.warnings.push(format!(
                "queue_plans[{id}]: invalid mode/strategy/end_action/status; skipped"
            ));
            return Ok(());
        };

        let Some(download_ids) = download_ids_from(raw_value(row, "download_ids")) else {
            report.warnings.push(format!(
                "queue_plans[{id}]: download_ids is not a JSON string array; skipped"
            ));
            return Ok(());
        };
        let download_ids = serde_json::to_string(&download_ids).unwrap_or_else(|_| "[]".to_owned());

        let params = vec![
            value_text(&id),
            value_text(&name),
            Value::Text(download_ids),
            value_i64(col_i64(row, "starts_at", 0)),
            value_i64(col_i64(row, "duration_minutes", 0)),
            value_text(mode.as_str()),
            value_text(strategy.as_str()),
            value_text(end_action.as_str()),
            value_text(status.as_str()),
            value_i64(col_i64(row, "created_at", 0)),
            value_opt_i64(col_opt_i64(row, "ended_at")),
        ];

        insert_row(
            target,
            &insert_sql,
            params,
            &mut report.warnings,
            &mut report.queue_plans_imported,
            "queue_plans",
            &id,
        )
    })?;
    report.warnings.append(&mut warnings);
    Ok(())
}

// --- media metadata ---------------------------------------------------------

const MEDIA_COLUMNS: &[&str] = &[
    "download_id",
    "format",
    "title",
    "artist",
    "album_artist",
    "album",
    "track",
    "disc",
    "year",
    "genre",
    "artwork_path",
    "artwork_mime",
    "artwork_bytes",
    "source",
    "written_at",
    "created_at",
    "updated_at",
];

fn import_media_metadata(
    legacy: &Connection,
    schema: &LegacySchema,
    target: &Database,
    report: &mut ImportReport,
) -> DbResult<()> {
    if !schema.table_exists("media_metadata") {
        return Ok(());
    }

    let insert_sql = format!(
        "INSERT INTO media_metadata ({}) VALUES ({})",
        MEDIA_COLUMNS.join(", "),
        placeholders_for(MEDIA_COLUMNS.len())
    );

    let mut warnings = for_each_legacy_row(legacy, "media_metadata", |row| {
        let download_id = col_text(row, "download_id", "");
        if download_id.is_empty() {
            report
                .warnings
                .push("media_metadata: skipped a row with an empty download_id".to_owned());
            return Ok(());
        }
        if target_has(target, "media_metadata", "download_id", &download_id)? {
            report.warnings.push(format!(
                "media_metadata[{download_id}]: already present in target; skipped"
            ));
            return Ok(());
        }
        if !target_has(target, "downloads", "id", &download_id)? {
            report.warnings.push(format!(
                "media_metadata[{download_id}]: parent download was not imported; skipped"
            ));
            return Ok(());
        }

        let raw_format = col_text(row, "format", "unknown");
        if !MEDIA_FORMATS.contains(&raw_format.as_str()) {
            report.warnings.push(format!(
                "media_metadata[{download_id}]: unknown format {raw_format:?}; importing as \"unknown\""
            ));
        }
        let format = MediaFormat::parse(&raw_format);

        let raw_source = col_text(row, "source", "file");
        if !MEDIA_SOURCES.contains(&raw_source.as_str()) {
            report.warnings.push(format!(
                "media_metadata[{download_id}]: unknown source {raw_source:?}; importing as \"file\""
            ));
        }
        let source = MediaMetadataSource::parse(&raw_source);

        let params = vec![
            value_text(&download_id),
            value_text(format.as_str()),
            value_opt_text(col_opt_text(row, "title").as_deref()),
            value_opt_text(col_opt_text(row, "artist").as_deref()),
            value_opt_text(col_opt_text(row, "album_artist").as_deref()),
            value_opt_text(col_opt_text(row, "album").as_deref()),
            value_opt_i64(col_opt_i64(row, "track")),
            value_opt_i64(col_opt_i64(row, "disc")),
            value_opt_i64(col_opt_i64(row, "year")),
            value_opt_text(col_opt_text(row, "genre").as_deref()),
            value_opt_text(col_opt_text(row, "artwork_path").as_deref()),
            value_opt_text(col_opt_text(row, "artwork_mime").as_deref()),
            value_opt_i64(col_opt_i64(row, "artwork_bytes")),
            value_text(source.as_str()),
            value_opt_i64(col_opt_i64(row, "written_at")),
            value_i64(col_i64(row, "created_at", 0)),
            value_i64(col_i64(row, "updated_at", 0)),
        ];

        insert_row(
            target,
            &insert_sql,
            params,
            &mut report.warnings,
            &mut report.media_imported,
            "media_metadata",
            &download_id,
        )
    })?;
    report.warnings.append(&mut warnings);
    Ok(())
}
