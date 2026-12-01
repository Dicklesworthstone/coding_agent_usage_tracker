//! Publish exports and complete SQLite backups without truncating existing files.

use std::ffi::OsString;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use rusqlite::{Connection, MAIN_DB, OpenFlags, backup::NO_PROGRESS};
use tempfile::NamedTempFile;

use crate::error::{CautError, Result};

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
    protect_database(database, output)?;
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let path = sidecar(output, suffix);
        match path.symlink_metadata() {
            Ok(_) => {
                return Err(CautError::Config(format!(
                    "Backup destination already exists: {}",
                    path.display()
                )));
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }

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

    {
        let copy = Connection::open(temp.path())
            .map_err(|e| CautError::Other(anyhow::anyhow!("open copied history: {e}")))?;
        let mode: String = copy
            .query_row("PRAGMA journal_mode=DELETE", [], |row| row.get(0))
            .map_err(|e| CautError::Other(anyhow::anyhow!("finalize standalone backup: {e}")))?;
        if !mode.eq_ignore_ascii_case("delete") {
            return Err(CautError::Config(
                "Could not finalize a standalone history backup".into(),
            ));
        }
        let check: String = copy
            .query_row("PRAGMA quick_check", [], |row| row.get(0))
            .map_err(|e| CautError::Other(anyhow::anyhow!("verify copied history: {e}")))?;
        if check != "ok" {
            return Err(CautError::Config(format!(
                "History backup failed SQLite verification: {check}"
            )));
        }
    }
    temp.as_file().sync_all()?;
    temp.persist_noclobber(output)
        .map_err(|error| error.error)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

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
