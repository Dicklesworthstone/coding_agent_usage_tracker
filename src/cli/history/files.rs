//! Publish exports, complete backups, and repaired history copies atomically.

use std::ffi::OsString;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, MAIN_DB, OpenFlags, backup::NO_PROGRESS};
use tempfile::NamedTempFile;

use crate::error::{CautError, Result};
use crate::storage::history_schema::{IndexRepairSummary, rebuild_history_indexes};

fn parent(path: &Path) -> &Path {
    path.parent()
        .filter(|parent| !parent.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn sidecar(database: &Path, suffix: &str) -> PathBuf {
    let mut name = OsString::from(database.as_os_str());
    name.push(suffix);
    name.into()
}

/// Reserve the database and its journal names even when a sidecar is absent.
fn protect_database(database: &Path, output: &Path) -> Result<()> {
    let named_path = |path: &Path| -> Result<PathBuf> {
        let name = path
            .file_name()
            .ok_or_else(|| CautError::Config(format!("Expected a filename: {}", path.display())))?;
        Ok(parent(path).canonicalize()?.join(name))
    };
    let target = named_path(output)?;
    let target_exists = target.try_exists()?;
    for base in [database.canonicalize()?, named_path(database)?] {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let reserved = sidecar(&base, suffix);
            if target == reserved
                || (target_exists
                    && reserved.try_exists()?
                    && same_file::is_same_file(&target, &reserved)?)
            {
                return Err(CautError::Config(format!(
                    "Choose an output outside the live history database and its SQLite journals: {}",
                    output.display()
                )));
            }
        }
    }
    Ok(())
}

/// Resolve an existing destination once, before validating and publishing to
/// that same path. An intervening symlink cannot redirect an atomic rename.
pub(super) fn export_destination(database: &Path, output: &Path) -> Result<PathBuf> {
    let path = match output.symlink_metadata() {
        Ok(_) => {
            let actual = output.canonicalize()?;
            let metadata = actual.metadata()?;
            if !metadata.is_file() || metadata.permissions().readonly() {
                return Err(CautError::Config(format!(
                    "Export output must be a writable regular file: {}",
                    output.display()
                )));
            }
            actual
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            let name = output
                .file_name()
                .ok_or_else(|| CautError::Config("Expected an output filename".into()))?;
            parent(output).canonicalize()?.join(name)
        }
        Err(e) => return Err(e.into()),
    };
    protect_database(database, &path)?;
    Ok(path)
}

pub(super) fn write_export(
    output: &Path,
    write: impl FnOnce(&mut dyn Write) -> Result<()>,
) -> Result<()> {
    let mut temp = NamedTempFile::new_in(parent(output))?;
    {
        let mut buffer = BufWriter::new(temp.as_file_mut());
        write(&mut buffer)?;
        buffer.flush()?;
    }
    temp.as_file().sync_all()?;
    temp.persist(output).map_err(|error| error.error)?;
    Ok(())
}

/// Copy a consistent online snapshot, including committed WAL pages, without
/// applying migrations to the source database.
pub(super) fn backup(database: &Path, output: &Path) -> Result<()> {
    let output = copy_destination(database, output)?;
    let (temp, copy) = copied_history(database, &output)?;
    verify_integrity(&copy, "backup")?;
    drop(copy);
    publish_copy(temp, &output)
}

/// Rebuild indexes only on a private copy. The original database, its migration
/// ledger, and recorded history remain untouched, even when recovery fails.
pub(super) fn repair(database: &Path, output: &Path) -> Result<IndexRepairSummary> {
    let output = copy_destination(database, output)?;
    let (temp, mut copy) = copied_history(database, &output)?;
    copy.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA foreign_keys = ON")
        .map_err(|error| CautError::Other(anyhow::anyhow!("prepare history repair: {error}")))?;
    let result = rebuild_history_indexes(&mut copy)?;
    verify_integrity(&copy, "repair")?;
    verify_account_links(&copy, result.schema_version)?;
    drop(copy);
    publish_copy(temp, &output)?;
    Ok(result)
}

fn copy_destination(database: &Path, output: &Path) -> Result<PathBuf> {
    let name = output
        .file_name()
        .ok_or_else(|| CautError::Config("Expected a history output filename".into()))?;
    let output = parent(output).canonicalize()?.join(name);
    protect_database(database, &output)?;
    ensure_copy_destination_clear(&output)?;
    Ok(output)
}

fn ensure_copy_destination_clear(output: &Path) -> Result<()> {
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = sidecar(output, suffix);
        match path.symlink_metadata() {
            Ok(_) => {
                return Err(CautError::Config(format!(
                    "History copy destination already exists: {}",
                    path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    Ok(())
}

fn copied_history(database: &Path, output: &Path) -> Result<(NamedTempFile, Connection)> {
    let temp = NamedTempFile::new_in(parent(output))?;
    let mut source = Connection::open_with_flags(database, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| CautError::Other(anyhow::anyhow!("open history for backup: {e}")))?;
    // The first read pins the same view across all incremental copy steps.
    let tx = source
        .transaction()
        .map_err(|e| CautError::Other(anyhow::anyhow!("start history backup: {e}")))?;
    let _: i64 = tx
        .query_row("SELECT COUNT(*) FROM schema_migrations", [], |row| {
            row.get(0)
        })
        .map_err(|e| CautError::Other(anyhow::anyhow!("read history schema: {e}")))?;
    tx.backup(MAIN_DB, temp.path(), NO_PROGRESS)
        .map_err(|e| CautError::Other(anyhow::anyhow!("copy history database: {e}")))?;
    drop(tx);

    let copy = Connection::open(temp.path())
        .map_err(|e| CautError::Other(anyhow::anyhow!("open copied history: {e}")))?;
    let mode: String = copy
        .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
        .map_err(|e| CautError::Other(anyhow::anyhow!("finalize standalone history copy: {e}")))?;
    if !mode.eq_ignore_ascii_case("delete") {
        return Err(CautError::Config(
            "Could not finalize a standalone history copy".into(),
        ));
    }
    Ok((temp, copy))
}

fn verify_integrity(copy: &Connection, operation: &str) -> Result<()> {
    // Full validation includes index/table consistency and UNIQUE constraints.
    // (1) stops after the first error, not after inspecting the first row.
    let check: String = copy
        .query_row("PRAGMA integrity_check(1)", [], |row| row.get(0))
        .map_err(|e| CautError::Other(anyhow::anyhow!("verify copied history: {e}")))?;
    if check != "ok" {
        return Err(CautError::Config(format!(
            "History {operation} failed SQLite verification: {check}"
        )));
    }
    Ok(())
}

fn verify_account_links(copy: &Connection, version: i32) -> Result<()> {
    let error = |error| CautError::Other(anyhow::anyhow!("verify repaired history links: {error}"));
    let foreign_key_violation = copy
        .prepare("PRAGMA foreign_key_check")
        .map_err(error)?
        .query([])
        .map_err(error)?
        .next()
        .map_err(error)?
        .is_some();
    let mismatched: bool = if version >= 3 {
        copy.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM usage_snapshots s JOIN accounts a ON a.id=s.account_id
                WHERE a.provider != s.provider
                UNION ALL
                SELECT 1 FROM switch_log s JOIN accounts a ON a.id=s.to_account_id OR a.id=s.from_account_id
                WHERE a.provider != s.provider
            )",
            [],
            |row| row.get(0),
        )
        .map_err(error)?
    } else {
        false
    };
    let aggregate_mismatch: bool = if version >= 6 {
        copy.query_row(
            "SELECT EXISTS(
                SELECT 1 FROM daily_aggregates d LEFT JOIN accounts a ON a.id=d.account_id
                WHERE d.account_id IS NOT NULL AND (a.id IS NULL OR a.provider != d.provider)
            )",
            [],
            |row| row.get(0),
        )
        .map_err(error)?
    } else {
        false
    };
    if foreign_key_violation || mismatched || aggregate_mismatch {
        return Err(CautError::Config(
            "History repair found orphaned or cross-provider account references; index rebuilding cannot recover these records".into(),
        ));
    }
    Ok(())
}

fn publish_copy(temp: NamedTempFile, output: &Path) -> Result<()> {
    temp.as_file().sync_all()?;
    ensure_copy_destination_clear(output)?;
    temp.persist_noclobber(output)
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::HistoryStore;

    #[test]
    fn backup_includes_committed_wal_and_preserves_legacy_schema() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("history.sqlite");
        let copy_path = dir.path().join("copy.sqlite");
        let live = Connection::open(&db).unwrap();
        live.execute_batch(
            "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
             CREATE TABLE schema_migrations(version INTEGER PRIMARY KEY);
             INSERT INTO schema_migrations VALUES (2);
             CREATE TABLE daily_aggregates(id INTEGER PRIMARY KEY, total REAL);
             INSERT INTO daily_aggregates VALUES (1, 3.5);
             CREATE TABLE usage_snapshots(id INTEGER PRIMARY KEY, pct REAL);
             INSERT INTO usage_snapshots VALUES (2, 20);
             BEGIN IMMEDIATE; INSERT INTO usage_snapshots VALUES (3, 75);",
        )
        .unwrap();
        backup(&db, &copy_path).unwrap();
        live.execute_batch("COMMIT").unwrap();
        let copy = Connection::open(&copy_path).unwrap();
        assert_eq!(
            copy.query_row("SELECT COUNT(*) FROM usage_snapshots", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            1
        );
        assert_eq!(
            copy.query_row("SELECT total FROM daily_aggregates", [], |r| r
                .get::<_, f64>(0))
                .unwrap(),
            3.5
        );
        assert_eq!(
            copy.query_row("SELECT MAX(version) FROM schema_migrations", [], |r| r
                .get::<_, i64>(0))
                .unwrap(),
            2
        );
        assert_eq!(
            copy.query_row("PRAGMA journal_mode", [], |r| r.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
        assert!(backup(&db, &copy_path).is_err());
    }

    #[test]
    fn backup_rejects_inconsistent_index_entries_without_publishing() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("history.sqlite");
        let copy_path = dir.path().join("copy.sqlite");
        drop(HistoryStore::open(&db).unwrap());
        let live = Connection::open(&db).unwrap();
        // Keep the old index data while declaring that it indexes another column.
        live.execute_batch(
            "PRAGMA journal_mode = DELETE;
             INSERT INTO usage_snapshots (provider, fetched_at, source)
                VALUES ('claude', '2026-01-01T00:00:00Z', 'oauth');
             PRAGMA writable_schema = ON;
             UPDATE sqlite_schema
                SET sql = 'CREATE INDEX idx_snapshots_provider_time ON usage_snapshots(source, fetched_at DESC)'
                WHERE name = 'idx_snapshots_provider_time';
             PRAGMA writable_schema = OFF;",
        )
        .unwrap();
        drop(live);
        let live = Connection::open(&db).unwrap();
        let quick: String = live
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .unwrap();
        assert_eq!(quick, "ok");
        drop(live);
        let before = std::fs::read(&db).unwrap();

        let error = backup(&db, &copy_path).unwrap_err().to_string();
        assert!(error.contains("History backup failed SQLite verification"));
        assert!(error.contains("idx_snapshots_provider_time"));
        assert!(!copy_path.exists());
        assert_eq!(std::fs::read(&db).unwrap(), before);
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn index_repair_rejects_unsupported_schema_and_logically_damaged_history() {
        let mutations = [
            "DELETE FROM schema_migrations WHERE version=2",
            "INSERT INTO schema_migrations(version) VALUES (99)",
            "ALTER TABLE usage_snapshots ADD COLUMN unexpected INTEGER",
            "DROP TABLE provider_health",
            "CREATE INDEX unexpected_index ON usage_snapshots(source)",
            "CREATE TRIGGER unexpected_trigger AFTER INSERT ON usage_snapshots BEGIN SELECT 1; END",
            "CREATE TABLE sqliteXextra(value TEXT)",
            "CREATE TRIGGER sqliteXtrigger AFTER INSERT ON usage_snapshots BEGIN SELECT 1; END",
            "INSERT INTO usage_snapshots(provider,fetched_at,source,account_id)
             VALUES ('claude','2026-12-11T00:00:00Z','oauth','missing-account')",
            "INSERT INTO accounts(id,provider,email,added_at)
             VALUES ('other','codex','other@example.test','2026-12-11T00:00:00Z');
             INSERT INTO usage_snapshots(provider,fetched_at,source,account_id)
             VALUES ('claude','2026-12-11T00:00:00Z','oauth','other')",
            "INSERT INTO accounts(id,provider,email,added_at)
             VALUES ('other','codex','other@example.test','2026-12-11T00:00:00Z');
             INSERT INTO switch_log(timestamp,provider,to_account_id,trigger_type,success)
             VALUES ('2026-12-11T00:00:00Z','claude','other','manual',1)",
            "INSERT INTO daily_aggregates(provider,date,account_id)
             VALUES ('claude','2026-12-11','missing-account')",
        ];
        for mutation in mutations {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("history.sqlite");
            let output = directory.path().join("repaired.sqlite");
            drop(HistoryStore::open(&database).unwrap());
            let connection = Connection::open(&database).unwrap();
            connection
                .execute_batch("PRAGMA journal_mode=DELETE; PRAGMA foreign_keys=OFF;")
                .unwrap();
            connection.execute_batch(mutation).unwrap();
            drop(connection);
            let before = std::fs::read(&database).unwrap();

            assert!(repair(&database, &output).is_err(), "{mutation}");

            assert!(!output.exists(), "{mutation}");
            assert_eq!(std::fs::read(&database).unwrap(), before, "{mutation}");
            assert_eq!(
                directory.path().read_dir().unwrap().count(),
                1,
                "{mutation}"
            );
        }
    }

    #[test]
    fn index_repair_rejects_physical_table_damage_without_publishing() {
        use std::io::{Seek, SeekFrom};

        let directory = tempfile::tempdir().unwrap();
        let database = directory.path().join("history.sqlite");
        let output = directory.path().join("repaired.sqlite");
        drop(HistoryStore::open(&database).unwrap());
        let connection = Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=DELETE;
                 INSERT INTO usage_snapshots(provider,fetched_at,source)
                 VALUES ('claude','2026-12-11T00:00:00Z','oauth');",
            )
            .unwrap();
        let page_size: i64 = connection
            .query_row("PRAGMA page_size", [], |row| row.get(0))
            .unwrap();
        let root_page: i64 = connection
            .query_row(
                "SELECT rootpage FROM sqlite_schema WHERE name='usage_snapshots'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        drop(connection);
        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .open(&database)
            .unwrap();
        let offset = u64::try_from((root_page - 1) * page_size).unwrap();
        file.seek(SeekFrom::Start(offset)).unwrap();
        file.write_all(&[0xff]).unwrap();
        drop(file);
        let before = std::fs::read(&database).unwrap();

        let error = repair(&database, &output)
            .err()
            .expect("table damage must fail");

        assert!(error.to_string().contains("malformed"), "{error}");
        assert!(!output.exists());
        assert_eq!(std::fs::read(&database).unwrap(), before);
        assert_eq!(directory.path().read_dir().unwrap().count(), 1);
    }

    #[test]
    fn index_repair_preserves_existing_destinations_and_the_live_journal_names() {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let directory = tempfile::tempdir().unwrap();
            let database = directory.path().join("history.sqlite");
            let output = directory.path().join("repaired.sqlite");
            drop(HistoryStore::open(&database).unwrap());
            let before = std::fs::read(&database).unwrap();
            let occupied = sidecar(&output, suffix);
            std::fs::write(&occupied, b"existing destination").unwrap();

            assert!(repair(&database, &output).is_err());
            assert!(repair(&database, &sidecar(&database, suffix)).is_err());

            assert_eq!(std::fs::read(&occupied).unwrap(), b"existing destination");
            assert_eq!(std::fs::read(&database).unwrap(), before);
            assert_eq!(directory.path().read_dir().unwrap().count(), 2);
        }
    }

    #[test]
    fn failed_export_preserves_previous_file_and_cleans_up() {
        let dir = tempfile::tempdir().unwrap();
        let output = dir.path().join("out.json");
        std::fs::write(&output, b"original").unwrap();
        let result = write_export(&output, |file| {
            file.write_all(b"incomplete replacement")?;
            Err(CautError::Config("injected failure".into()))
        });
        assert!(result.is_err());
        assert_eq!(std::fs::read(&output).unwrap(), b"original");
        assert_eq!(dir.path().read_dir().unwrap().count(), 1);
        write_export(&output, |file| Ok(file.write_all(b"complete")?)).unwrap();
        assert_eq!(std::fs::read(&output).unwrap(), b"complete");
    }

    #[test]
    fn database_aliases_and_unused_journal_names_are_protected() {
        let dir = tempfile::tempdir().unwrap();
        let db = dir.path().join("history.sqlite");
        let alias = dir.path().join("alias.sqlite");
        std::fs::write(&db, b"database").unwrap();
        std::fs::hard_link(&db, &alias).unwrap();
        assert!(export_destination(&db, &db).is_err());
        assert!(export_destination(&db, &alias).is_err());
        for suffix in ["-journal", "-shm", "-wal"] {
            assert!(export_destination(&db, &sidecar(&db, suffix)).is_err());
        }
        assert!(export_destination(&db, &dir.path().join("export.json")).is_ok());
    }
}
