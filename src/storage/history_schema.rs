//! Usage history schema and migrations.
//!
//! This module defines the `SQLite` schema for usage history snapshots and
//! provides migration and retention helpers. The history storage layer will
//! build on top of this schema.

use chrono::{Duration, Utc};
use rusqlite::{Connection, ErrorCode, TransactionBehavior};
use std::collections::BTreeMap;
use std::time::{Duration as StdDuration, Instant};

use crate::error::{CautError, Result};

const HISTORY_MIGRATIONS: &[Migration] = &[
    Migration {
        version: 1,
        sql: include_str!("../../migrations/001_usage_snapshots.sql"),
    },
    Migration {
        version: 2,
        sql: include_str!("../../migrations/002_daily_aggregates.sql"),
    },
    Migration {
        version: 3,
        sql: include_str!("../../migrations/003_multi_account.sql"),
    },
    Migration {
        version: 4,
        sql: include_str!("../../migrations/004_full_usage_snapshots.sql"),
    },
    Migration {
        version: 5,
        sql: include_str!("../../migrations/005_quota_alert_history.sql"),
    },
    Migration {
        version: 6,
        sql: include_str!("../../migrations/006_account_daily_aggregates.sql"),
    },
    Migration {
        version: 7,
        sql: include_str!("../../migrations/007_token_account_switch_log.sql"),
    },
    Migration {
        version: 8,
        sql: include_str!("../../migrations/008_budget_alert_history.sql"),
    },
    Migration {
        version: 9,
        sql: include_str!("../../migrations/009_session_usage_archive.sql"),
    },
    Migration {
        version: 10,
        sql: include_str!("../../migrations/010_session_archive_revision_tokens.sql"),
    },
];

/// Default retention window for usage history.
pub const DEFAULT_RETENTION_DAYS: i64 = 90;

const HISTORY_BUSY_TIMEOUT: StdDuration = StdDuration::from_secs(5);

/// Configure a writable history connection before taking migration locks.
/// Concurrent first openers can both hold a read lock while changing journal
/// mode. SQLite may reject that lock upgrade without invoking its busy handler,
/// so retry the complete pragma after releasing the failed statement.
pub(crate) fn configure_wal(conn: &Connection) -> rusqlite::Result<()> {
    configure_wal_with_timeout(conn, HISTORY_BUSY_TIMEOUT)
}

fn configure_wal_with_timeout(conn: &Connection, timeout: StdDuration) -> rusqlite::Result<()> {
    let deadline = Instant::now() + timeout;
    // Bound the whole initialization wait, including repeated pragma attempts.
    // Ordinary migration and write transactions regain their normal timeout.
    conn.busy_timeout(StdDuration::ZERO)?;
    let result = loop {
        match conn.query_row("PRAGMA journal_mode = WAL", [], |row| {
            row.get::<_, String>(0)
        }) {
            Ok(_) => break Ok(()),
            Err(error)
                if matches!(
                    error.sqlite_error_code(),
                    Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
                ) =>
            {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    break Err(error);
                }
                std::thread::sleep(remaining.min(StdDuration::from_millis(10)));
            }
            Err(error) => break Err(error),
        }
    };
    conn.busy_timeout(HISTORY_BUSY_TIMEOUT)?;
    result
}

/// Upgrade history atomically, serializing concurrent database openers.
///
/// The migration ledger must be an exact prefix of this binary's known schema.
/// A failed upgrade rolls back every new migration and its ledger entries.
///
/// # Errors
/// Returns an error for an incompatible or incomplete migration ledger, a
/// database lock failure, or a failed migration. Existing history is preserved.
pub fn run_migrations(conn: &mut Connection) -> Result<i32> {
    run_migration_plan(conn, HISTORY_MIGRATIONS)
}

/// Structural differences from the migrations this database claims to contain.
pub(crate) struct SchemaInspection {
    pub version: i32,
    pub latest_version: i32,
    pub missing_tables: Vec<String>,
    pub missing_columns: Vec<String>,
    pub missing_indexes: Vec<String>,
}

/// Inspect without applying migrations or taking a write reservation on history.
/// An in-memory reference uses the same migration prefix as the inspected file,
/// distinguishing a valid older database from an incomplete upgrade.
pub(crate) fn inspect_schema(conn: &Connection) -> Result<SchemaInspection> {
    let (version, reference) = schema_reference(conn)?;
    let mut inspection = SchemaInspection {
        version,
        latest_version: HISTORY_MIGRATIONS
            .last()
            .map_or(0, |migration| migration.version),
        missing_tables: Vec::new(),
        missing_columns: Vec::new(),
        missing_indexes: Vec::new(),
    };
    let mut compare = || -> rusqlite::Result<()> {
        let mut statement = reference.prepare(
            "SELECT type, name FROM sqlite_schema
             WHERE type IN ('table', 'index') AND name NOT LIKE 'sqlite_%'
             ORDER BY type, name",
        )?;
        let objects = statement.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        for object in objects {
            let (kind, name) = object?;
            let exists: bool = conn.query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_schema WHERE type = ?1 AND name = ?2)",
                [&kind, &name],
                |row| row.get(0),
            )?;
            if !exists {
                if kind == "table" {
                    inspection.missing_tables.push(name);
                } else {
                    inspection.missing_indexes.push(name);
                }
            } else if kind == "table" {
                let mut columns = reference.prepare("SELECT name FROM pragma_table_info(?1)")?;
                for column in columns.query_map([&name], |row| row.get::<_, String>(0))? {
                    let column = column?;
                    let exists: bool = conn.query_row(
                        "SELECT EXISTS(SELECT 1 FROM pragma_table_info(?1) WHERE name = ?2)",
                        [&name, &column],
                        |row| row.get(0),
                    )?;
                    if !exists {
                        inspection.missing_columns.push(format!("{name}.{column}"));
                    }
                }
            }
        }
        Ok(())
    };
    compare().map_err(|error| {
        CautError::Other(anyhow::anyhow!("inspect history schema structure: {error}"))
    })?;
    Ok(inspection)
}

fn schema_reference(conn: &Connection) -> Result<(i32, Connection)> {
    let version = get_schema_version(conn, HISTORY_MIGRATIONS)?;
    let mut reference = Connection::open_in_memory()
        .map_err(|error| CautError::Other(anyhow::anyhow!("open schema reference: {error}")))?;
    let prefix = HISTORY_MIGRATIONS
        .iter()
        .take_while(|migration| migration.version <= version)
        .count();
    run_migration_plan(&mut reference, &HISTORY_MIGRATIONS[..prefix])?;
    Ok((version, reference))
}

/// The limited recovery performed on a private copy of a known history schema.
pub(crate) struct IndexRepairSummary {
    pub schema_version: i32,
    pub indexes_rebuilt: usize,
}

/// Reconstruct known indexes without changing recorded history or migrations.
/// The caller must only supply an unpublished copy, then validate its complete
/// physical and logical integrity before publishing it as a repaired database.
pub(crate) fn rebuild_history_indexes(conn: &mut Connection) -> Result<IndexRepairSummary> {
    let (version, reference) = schema_reference(conn)?;
    if version == 0 {
        return Err(CautError::Config(
            "History repair requires a recorded, supported schema version".into(),
        ));
    }
    let error =
        |error| CautError::Other(anyhow::anyhow!("inspect history for index repair: {error}"));
    let structure = |connection: &Connection| -> rusqlite::Result<Vec<(String, String, String)>> {
        connection
            .prepare(
                "SELECT type,name,sql FROM sqlite_schema
                 WHERE type != 'index' AND name NOT GLOB 'sqlite_*' ORDER BY type,name",
            )?
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect()
    };
    if structure(conn).map_err(error)? != structure(&reference).map_err(error)? {
        return Err(CautError::Config(
            "History repair requires unchanged table definitions from a known migration; missing, altered, or additional schema objects cannot be repaired as indexes".into(),
        ));
    }
    let indexes =
        |connection: &Connection| -> rusqlite::Result<BTreeMap<String, (String, Option<String>)>> {
            connection
                .prepare(
                    "SELECT name,tbl_name,sql FROM sqlite_schema WHERE type='index' ORDER BY name",
                )?
                .query_map([], |row| Ok((row.get(0)?, (row.get(1)?, row.get(2)?))))?
                .collect()
        };
    let expected = indexes(&reference).map_err(error)?;
    let actual = indexes(conn).map_err(error)?;
    if actual.iter().any(|(name, definition)| {
        expected
            .get(name)
            .is_none_or(|known| known.1.is_none() && definition != known)
    }) || expected
        .iter()
        .any(|(name, (_, sql))| sql.is_none() && !actual.contains_key(name))
    {
        return Err(CautError::Config(
            "History repair cannot replace unknown indexes or missing constraint definitions"
                .into(),
        ));
    }
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(error)?;
    for (name, (_, sql)) in &expected {
        // Identifiers and CREATE statements come only from our migration
        // reference. Never execute a damaged database's index declaration.
        let identifier = format!("main.\"{}\"", name.replace('"', "\"\""));
        if let Some(sql) = sql {
            tx.execute_batch(&format!("DROP INDEX IF EXISTS {identifier};"))
                .and_then(|()| tx.execute_batch(sql))
                .map_err(|error| {
                    CautError::Other(anyhow::anyhow!("rebuild history index {name}: {error}"))
                })?;
        } else {
            tx.execute_batch(&format!("REINDEX {identifier};"))
                .map_err(|error| {
                    CautError::Other(anyhow::anyhow!(
                        "rebuild history constraint index {name}: {error}"
                    ))
                })?;
        }
    }
    tx.commit().map_err(|error| {
        CautError::Other(anyhow::anyhow!("commit history index repair: {error}"))
    })?;
    Ok(IndexRepairSummary {
        schema_version: version,
        indexes_rebuilt: expected.len(),
    })
}

fn run_migration_plan(conn: &mut Connection, migrations: &[Migration]) -> Result<i32> {
    // Acquire the write reservation before inspecting the version. Another
    // opener must observe the committed upgrade rather than the same old head.
    let tx = conn
        .transaction_with_behavior(TransactionBehavior::Immediate)
        .map_err(|error| CautError::Other(anyhow::anyhow!("begin history upgrade: {error}")))?;
    ensure_schema_migrations_table(&tx)?;
    let mut current_version = get_schema_version(&tx, migrations)?;
    for migration in migrations {
        if migration.version > current_version {
            apply_migration(&tx, migration)?;
            current_version = migration.version;
        }
    }
    tx.commit()
        .map_err(|error| CautError::Other(anyhow::anyhow!("commit history upgrade: {error}")))?;
    Ok(current_version)
}

/// Delete snapshots older than the retention window.
///
/// Returns the number of rows deleted.
///
/// # Errors
/// Returns an error if `retention_days` is non-positive, the DELETE query fails,
/// or the post-cleanup VACUUM fails.
pub fn cleanup_old_snapshots(conn: &Connection, retention_days: i64) -> Result<usize> {
    if retention_days <= 0 {
        return Err(CautError::Config(
            "Retention days must be greater than 0".to_string(),
        ));
    }

    let cutoff = Duration::try_days(retention_days)
        .and_then(|age| Utc::now().checked_sub_signed(age))
        .ok_or_else(|| {
            CautError::Config("Retention cutoff is outside the timestamp range".into())
        })?;
    let transaction = conn
        .unchecked_transaction()
        .map_err(|e| CautError::Other(anyhow::anyhow!("begin cleanup: {e}")))?;
    let (_, deleted) = super::history::expire_snapshots(&transaction, cutoff, false)?;
    transaction
        .commit()
        .map_err(|e| CautError::Other(anyhow::anyhow!("commit cleanup: {e}")))?;

    if deleted > 0 {
        conn.execute_batch("VACUUM")
            .map_err(|e| CautError::Other(anyhow::anyhow!("vacuum failed: {e}")))?;
    }

    Ok(deleted)
}

#[derive(Debug, Clone, Copy)]
struct Migration {
    version: i32,
    sql: &'static str,
}

fn ensure_schema_migrations_table(conn: &Connection) -> Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS schema_migrations (\
            version INTEGER PRIMARY KEY,\
            applied_at TEXT DEFAULT (datetime('now'))\
        );",
    )
    .map_err(|e| CautError::Other(anyhow::anyhow!("create schema_migrations: {e}")))?;

    Ok(())
}

fn get_schema_version(conn: &Connection, migrations: &[Migration]) -> Result<i32> {
    let newest = migrations.last().map_or(0, |migration| migration.version);
    let mut statement = conn
        .prepare("SELECT version FROM schema_migrations ORDER BY version")
        .map_err(|error| CautError::Other(anyhow::anyhow!("read schema ledger: {error}")))?;
    let versions = statement
        .query_map([], |row| row.get::<_, i64>(0))
        .map_err(|error| CautError::Other(anyhow::anyhow!("query schema ledger: {error}")))?;
    let mut current = 0;
    for (index, version) in versions.enumerate() {
        let version = version
            .map_err(|error| CautError::Other(anyhow::anyhow!("read schema version: {error}")))?;
        if version > i64::from(newest) {
            return Err(CautError::Config(format!(
                "History schema version {version} is newer than supported version {newest}; upgrade caut before writing this database"
            )));
        }
        let expected = migrations.get(index).map(|migration| migration.version);
        if expected.map(i64::from) != Some(version) {
            return Err(CautError::Config(
                "History migration ledger is incomplete or invalid; preserve a backup and restore a consistent database before writing"
                    .to_string(),
            ));
        }
        // A matching known migration has an i32 version; do not narrow an
        // unchecked version read from a database produced by another binary.
        current = expected.unwrap_or(0);
    }
    Ok(current)
}

/// Apply one step inside the caller's transaction. The ledger and every step
/// commit together, including table rebuilds and their copied observations.
fn apply_migration(conn: &Connection, migration: &Migration) -> Result<()> {
    conn.execute_batch(migration.sql).map_err(|e| {
        CautError::Other(anyhow::anyhow!(
            "apply migration {}: {e}",
            migration.version
        ))
    })?;

    conn.execute(
        "INSERT INTO schema_migrations (version) VALUES (?1)",
        [migration.version],
    )
    .map_err(|e| {
        CautError::Other(anyhow::anyhow!(
            "record migration {}: {e}",
            migration.version
        ))
    })?;

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn open_in_memory() -> Connection {
        Connection::open_in_memory().expect("open in-memory db")
    }

    #[test]
    fn index_recovery_preserves_each_supported_schema_prefix_and_its_rows() {
        for prefix in 1..=HISTORY_MIGRATIONS.len() {
            let mut connection = open_in_memory();
            let version =
                run_migration_plan(&mut connection, &HISTORY_MIGRATIONS[..prefix]).unwrap();
            connection
                .execute_batch(
                    "INSERT INTO usage_snapshots(provider,fetched_at,source,primary_used_pct)
                     VALUES ('claude','2026-12-11T00:00:00Z','oauth',42.5);
                     DROP INDEX idx_snapshots_provider_time;",
                )
                .unwrap();
            let before: Vec<(String, String)> = connection
                .prepare("SELECT name,sql FROM sqlite_schema WHERE type='table' ORDER BY name")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();

            let result = rebuild_history_indexes(&mut connection).unwrap();

            assert_eq!(result.schema_version, version);
            let inspection = inspect_schema(&connection).unwrap();
            assert_eq!(inspection.version, version);
            assert_eq!(inspection.missing_indexes, [] as [String; 0]);
            let after: Vec<(String, String)> = connection
                .prepare("SELECT name,sql FROM sqlite_schema WHERE type='table' ORDER BY name")
                .unwrap()
                .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap();
            assert_eq!(after, before);
            assert_eq!(
                connection
                    .query_row("SELECT primary_used_pct FROM usage_snapshots", [], |row| {
                        row.get::<_, f64>(0)
                    })
                    .unwrap(),
                42.5
            );
            assert_eq!(
                connection
                    .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                        row.get::<_, i64>(0)
                    })
                    .unwrap(),
                i64::try_from(prefix).unwrap()
            );
            assert_eq!(
                connection
                    .query_row("PRAGMA integrity_check", [], |row| {
                        row.get::<_, String>(0)
                    })
                    .unwrap(),
                "ok"
            );
        }
    }

    #[test]
    fn wal_initialization_retries_a_real_lock_until_its_deadline_and_recovers() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let holder = Connection::open(&path).unwrap();
        holder
            .execute_batch(
                "CREATE TABLE preserved(value TEXT);
                 INSERT INTO preserved VALUES ('existing history');
                 BEGIN EXCLUSIVE;",
            )
            .unwrap();
        let opener = Connection::open(&path).unwrap();
        let timeout = StdDuration::from_millis(25);
        let started = Instant::now();
        let error = configure_wal_with_timeout(&opener, timeout).unwrap_err();
        assert!(matches!(
            error.sqlite_error_code(),
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked)
        ));
        assert!(started.elapsed() >= timeout, "lock upgrade was not retried");
        assert!(
            started.elapsed() < StdDuration::from_secs(2),
            "initialization exceeded its bounded wait"
        );
        let busy_timeout: i64 = opener
            .query_row("PRAGMA busy_timeout", [], |row| row.get(0))
            .unwrap();
        assert_eq!(busy_timeout, 5000, "restore normal transaction waiting");

        holder.execute_batch("COMMIT").unwrap();
        configure_wal(&opener).unwrap();
        let mode: String = opener
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let preserved: String = opener
            .query_row("SELECT value FROM preserved", [], |row| row.get(0))
            .unwrap();
        assert_eq!(preserved, "existing history");
    }

    #[test]
    fn simultaneous_cold_history_openers_share_wal_and_one_complete_schema() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(5));
        let workers: Vec<_> = (0..4)
            .map(|_| {
                let path = path.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    barrier.wait();
                    crate::storage::HistoryStore::open(&path).map(|_| ())
                })
            })
            .collect();
        barrier.wait();
        for worker in workers {
            worker.join().unwrap().unwrap();
        }
        let conn = Connection::open(path).unwrap();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |row| row.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        let versions: i32 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(versions, 10);
        assert_eq!(
            inspect_schema(&conn).unwrap().missing_tables,
            Vec::<String>::new()
        );
    }

    #[test]
    fn migrations_create_schema() {
        let mut conn = open_in_memory();
        let version = run_migrations(&mut conn).expect("run migrations");

        assert_eq!(version, 10);

        let table_exists: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table' AND name='usage_snapshots'",
                [],
                |row| row.get(0),
            )
            .expect("query table existence");
        assert_eq!(table_exists, 1);

        let index_exists: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='index' AND name='idx_snapshots_provider_time'",
                [],
                |row| row.get(0),
            )
            .expect("query index existence");
        assert_eq!(index_exists, 1);
    }

    #[test]
    fn migrations_are_idempotent() {
        let mut conn = open_in_memory();
        let version_first = run_migrations(&mut conn).expect("first run");
        let version_second = run_migrations(&mut conn).expect("second run");

        assert_eq!(version_first, 10);
        assert_eq!(version_second, 10);

        let count: i32 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .expect("count migrations");
        assert_eq!(count, 10);
    }

    #[test]
    fn revision_token_migration_preserves_scopes_and_receipts() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("history.sqlite");
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(
            run_migration_plan(&mut conn, &HISTORY_MIGRATIONS[..9]).unwrap(),
            9
        );
        for (scope, sequence) in [("first", 7), ("second", 3)] {
            conn.execute(
                "INSERT INTO session_usage_scopes(scope_key,provider,roots_json,revision,issues_json,issue_sources_json)
                 VALUES (?1,'claude','[]',?2,'[]','[]')",
                rusqlite::params![scope, sequence],
            )
            .unwrap();
            conn.execute(
                "INSERT INTO session_usage_archive(scope_key,session_id,document_version,usage_json)
                 VALUES (?1,'session',1,'{\"preserved\":true}')",
                [scope],
            )
            .unwrap();
        }
        assert!(
            crate::storage::session_history::revision(
                &path,
                crate::core::provider::Provider::Claude,
                &[],
            )
            .is_err(),
            "a version-nine scope has no usable cache identity until migration"
        );
        assert_eq!(run_migrations(&mut conn).unwrap(), 10);
        let read = |connection: &Connection| -> Vec<(String, i64, String, String)> {
            connection
                .prepare(
                    "SELECT s.scope_key,s.revision,s.revision_token,a.usage_json
                     FROM session_usage_scopes s JOIN session_usage_archive a USING(scope_key)
                     ORDER BY s.scope_key",
                )
                .unwrap()
                .query_map([], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })
                .unwrap()
                .collect::<rusqlite::Result<_>>()
                .unwrap()
        };
        let saved = read(&conn);
        assert_eq!(saved.len(), 2);
        assert_eq!(saved[0].1, 7);
        assert_eq!(saved[1].1, 3);
        assert_ne!(saved[0].2, saved[1].2);
        for (_, _, token, document) in &saved {
            assert_eq!(token.len(), 32);
            assert!(token.bytes().all(|byte| byte.is_ascii_hexdigit()));
            assert_eq!(document, "{\"preserved\":true}");
        }
        assert_eq!(run_migrations(&mut conn).unwrap(), 10);
        assert_eq!(read(&conn), saved, "reopening must not reissue tokens");
    }

    #[test]
    fn alert_migration_preserves_version_four_observations() {
        let mut connection = open_in_memory();
        ensure_schema_migrations_table(&connection).unwrap();
        for migration in HISTORY_MIGRATIONS
            .iter()
            .filter(|migration| migration.version <= 4)
        {
            apply_migration(&connection, migration).unwrap();
        }
        connection
            .execute(
                "INSERT INTO usage_snapshots (provider, fetched_at, source, usage_json)
             VALUES ('claude', '2026-11-30T12:00:00Z', 'oauth', ?1)",
                ["existing complete observation"],
            )
            .unwrap();
        let id = connection.last_insert_rowid();
        assert_eq!(run_migrations(&mut connection).unwrap(), 10);
        assert_eq!(run_migrations(&mut connection).unwrap(), 10);
        let preserved: String = connection
            .query_row(
                "SELECT usage_json FROM usage_snapshots WHERE id = ?1",
                [id],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(preserved, "existing complete observation");
        for table in [
            "quota_alert_events",
            "quota_alert_checkpoints",
            "budget_alert_events",
            "budget_alert_checkpoints",
        ] {
            let exists: bool = connection
                .query_row(
                    "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
                    [table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(exists);
        }
    }

    #[test]
    fn account_summary_migration_keeps_legacy_values_and_unknown_sample_counts() {
        let mut conn = open_in_memory();
        ensure_schema_migrations_table(&conn).unwrap();
        for migration in &HISTORY_MIGRATIONS[..5] {
            apply_migration(&conn, migration).unwrap();
        }
        conn.execute_batch(
            "INSERT INTO daily_aggregates (id, provider, date, sample_count, primary_avg_used_pct,
                total_cost_usd, account_email, created_at)
             VALUES (17, 'codex', '2026-01-15', 10, 23.4, 12.0, 'a@example.com', 'old')",
        )
        .unwrap();
        run_migrations(&mut conn).unwrap();
        let preserved: bool = conn
            .query_row(
                "SELECT EXISTS (SELECT 1 FROM daily_aggregates
             WHERE id=17 AND provider='codex' AND date='2026-01-15' AND sample_count=10
             AND primary_avg_used_pct=23.4 AND total_cost_usd=12.0 AND account_email='a@example.com'
             AND created_at='old' AND account_id IS NULL AND primary_samples IS NULL)",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(preserved);
    }

    #[test]
    fn failed_upgrade_rolls_back_every_step_and_preserves_data() {
        let mut conn = open_in_memory();
        let plan = [
            Migration {
                version: 1,
                sql: "CREATE TABLE preserved(value TEXT);
                      INSERT INTO preserved VALUES ('original');",
            },
            Migration {
                version: 2,
                sql: "UPDATE preserved SET value='changed';
                      CREATE TABLE intermediate(value TEXT);",
            },
            Migration {
                version: 3,
                sql: "CREATE TABLE partial(value TEXT);
                      INSERT INTO missing_table VALUES ('fail');",
            },
        ];
        assert_eq!(run_migration_plan(&mut conn, &plan[..1]).unwrap(), 1);
        assert!(run_migration_plan(&mut conn, &plan).is_err());
        let value: String = conn
            .query_row("SELECT value FROM preserved", [], |row| row.get(0))
            .unwrap();
        assert_eq!(value, "original");
        assert_eq!(get_schema_version(&conn, &plan).unwrap(), 1);
        let partial_tables: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master
                 WHERE type='table' AND name IN ('intermediate', 'partial')",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(partial_tables, 0);
        assert_eq!(run_migration_plan(&mut conn, &plan[..2]).unwrap(), 2);
    }

    #[test]
    fn failed_initialization_leaves_no_partial_schema() {
        let mut conn = open_in_memory();
        let plan = [
            Migration {
                version: 1,
                sql: "CREATE TABLE partial(value TEXT);",
            },
            Migration {
                version: 2,
                sql: "INSERT INTO missing_table VALUES ('fail');",
            },
        ];
        assert!(run_migration_plan(&mut conn, &plan).is_err());
        let tables: i32 = conn
            .query_row(
                "SELECT COUNT(*) FROM sqlite_master WHERE type='table'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(tables, 0);
        assert_eq!(run_migrations(&mut conn).unwrap(), 10);
    }

    #[test]
    fn future_and_gapped_migration_ledgers_are_refused_without_writes() {
        for invalid_version in [-1_i64, 0, 11, i64::MAX] {
            let mut conn = open_in_memory();
            run_migrations(&mut conn).unwrap();
            conn.execute(
                "INSERT INTO schema_migrations(version) VALUES (?1)",
                [invalid_version],
            )
            .unwrap();
            let before = conn.total_changes();
            let error = run_migrations(&mut conn).unwrap_err();
            assert!(matches!(error, CautError::Config(_)));
            assert_eq!(conn.total_changes(), before);
            let count: i32 = conn
                .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(count, 11);
        }
        for missing_version in [1, 3, 5] {
            let mut conn = open_in_memory();
            run_migrations(&mut conn).unwrap();
            conn.execute(
                "DELETE FROM schema_migrations WHERE version=?1",
                [missing_version],
            )
            .unwrap();
            let before = conn.total_changes();
            assert!(matches!(
                run_migrations(&mut conn),
                Err(CautError::Config(_))
            ));
            assert_eq!(conn.total_changes(), before);
        }
    }

    #[test]
    fn simultaneous_openers_share_one_complete_upgrade() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        let mut conn = Connection::open(&path).unwrap();
        assert_eq!(
            run_migration_plan(&mut conn, &HISTORY_MIGRATIONS[..4]).unwrap(),
            4
        );
        conn.execute(
            "INSERT INTO usage_snapshots(provider, fetched_at, source, usage_json)
             VALUES ('claude', '2026-11-30T12:00:00Z', 'oauth', 'preserved')",
            [],
        )
        .unwrap();
        drop(conn);
        let barrier = std::sync::Arc::new(std::sync::Barrier::new(3));
        let workers: Vec<_> = (0..2)
            .map(|_| {
                let path = path.clone();
                let barrier = std::sync::Arc::clone(&barrier);
                std::thread::spawn(move || {
                    let mut conn = Connection::open(path).unwrap();
                    conn.busy_timeout(std::time::Duration::from_secs(5))
                        .unwrap();
                    barrier.wait();
                    run_migrations(&mut conn)
                })
            })
            .collect();
        barrier.wait();
        for worker in workers {
            assert_eq!(worker.join().unwrap().unwrap(), 10);
        }
        let conn = Connection::open(path).unwrap();
        let preserved: String = conn
            .query_row("SELECT usage_json FROM usage_snapshots", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(preserved, "preserved");
        let versions: i32 = conn
            .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(versions, 10);
    }

    #[test]
    fn cleanup_removes_old_snapshots() {
        let mut conn = open_in_memory();
        run_migrations(&mut conn).expect("migrations");

        let old_time = (Utc::now() - Duration::days(120)).to_rfc3339();
        let new_time = (Utc::now() - Duration::days(10)).to_rfc3339();

        conn.execute(
            "INSERT INTO usage_snapshots (provider, fetched_at, source) VALUES (?1, ?2, ?3)",
            ("codex", old_time, "cli"),
        )
        .expect("insert old");

        conn.execute(
            "INSERT INTO usage_snapshots (provider, fetched_at, source) VALUES (?1, ?2, ?3)",
            ("codex", new_time, "cli"),
        )
        .expect("insert new");

        let deleted = cleanup_old_snapshots(&conn, 90).expect("cleanup");
        assert_eq!(deleted, 1);

        let remaining: i32 = conn
            .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row.get(0))
            .expect("count rows");
        assert_eq!(remaining, 1);
    }

    #[test]
    fn cleanup_rejects_non_positive_retention() {
        let conn = open_in_memory();
        let err = cleanup_old_snapshots(&conn, 0).expect_err("should error");
        assert!(matches!(err, CautError::Config(_)));
    }
}
