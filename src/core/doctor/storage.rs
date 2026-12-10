//! Read-only diagnostics for history storage and multi-account links.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use rusqlite::{Connection, OpenFlags};

use super::{CheckStatus, DiagnosticCheck};
use crate::storage::history_schema::inspect_schema;

const RECOVERY: &str = "Preserve a backup of the database and its WAL before restoring history; doctor does not modify or repair stored data";

/// Interrupt long scans rather than leaving a detached worker holding a WAL
/// snapshot after the diagnostic deadline expires.
pub async fn check_history(path: PathBuf, timeout: Duration) -> Vec<DiagnosticCheck> {
    let start = Instant::now();
    let (interrupt_sender, mut interrupt_receiver) = tokio::sync::oneshot::channel();
    let mut task = tokio::task::spawn_blocking(move || {
        inspect_history(&path, timeout, |connection| {
            let _ = interrupt_sender.send(connection.get_interrupt_handle());
        })
    });
    let result = match tokio::time::timeout(timeout, &mut task).await {
        Ok(Ok(checks)) => checks,
        Ok(Err(_)) => vec![failed(
            "History storage",
            "History diagnostic could not complete",
        )],
        Err(_) => {
            if let Ok(interrupt) = (&mut interrupt_receiver).await {
                // Interrupt is edge-triggered. Repeat while joining the worker
                // so expiry between two statements also cancels the next scan.
                loop {
                    interrupt.interrupt();
                    tokio::select! {
                        _ = &mut task => break,
                        () = tokio::time::sleep(Duration::from_millis(10)) => {}
                    }
                }
            } else {
                let _ = task.await;
            }
            vec![DiagnosticCheck::new(
                "History storage",
                CheckStatus::Timeout { after: timeout },
            )]
        }
    };
    result
        .into_iter()
        .map(|check| check.with_duration(start.elapsed()))
        .collect()
}

fn failed(name: &str, reason: impl Into<String>) -> DiagnosticCheck {
    DiagnosticCheck::new(
        name,
        CheckStatus::Fail {
            reason: reason.into(),
            suggestion: Some(RECOVERY.into()),
        },
    )
}

fn inspect_history(
    path: &Path,
    timeout: Duration,
    opened: impl FnOnce(&Connection),
) -> Vec<DiagnosticCheck> {
    match path.try_exists() {
        Ok(false) => {
            return vec![DiagnosticCheck::new(
                "History storage",
                CheckStatus::Skipped {
                    reason: "No usage history has been recorded yet".into(),
                },
            )];
        }
        Err(error) => {
            return vec![failed(
                "History storage",
                format!("Cannot inspect history: {error}"),
            )];
        }
        Ok(true) => {}
    }
    let connection = match Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY) {
        Ok(connection) => connection,
        Err(error) => {
            return vec![failed(
                "History storage",
                format!("Cannot read history: {error}"),
            )];
        }
    };
    opened(&connection);
    if let Err(error) = connection
        .busy_timeout(timeout.min(Duration::from_secs(1)))
        .and_then(|()| connection.execute_batch("PRAGMA query_only = ON; BEGIN DEFERRED"))
    {
        return vec![failed(
            "History storage",
            format!("Cannot inspect history: {error}"),
        )];
    }
    // Full checking verifies index/table consistency and UNIQUE constraints;
    // quick_check skips both: https://www.sqlite.org/pragma.html#pragma_quick_check.
    // The worker deadline still interrupts this scan. (1) limits reported errors,
    // not the number of rows inspected in a healthy database.
    let integrity = match connection.query_row("PRAGMA integrity_check(1)", [], |row| {
        row.get::<_, String>(0)
    }) {
        Ok(result) if result == "ok" => DiagnosticCheck::new(
            "History integrity",
            CheckStatus::Pass {
                details: Some("SQLite integrity_check passed (read-only)".into()),
            },
        ),
        Ok(_) => {
            return vec![failed(
                "History integrity",
                "SQLite found a damaged database structure",
            )];
        }
        Err(error) => {
            return vec![failed(
                "History integrity",
                format!("SQLite integrity check failed: {error}"),
            )];
        }
    };
    let mut checks = vec![integrity];
    checks.extend(check_schema(&connection));
    checks
}

fn check_schema(connection: &Connection) -> Vec<DiagnosticCheck> {
    let mut checks = Vec::new();
    let schema = match inspect_schema(connection) {
        Ok(schema) => schema,
        Err(error) => {
            checks.push(failed("History schema", error.to_string()));
            return checks;
        }
    };
    if !schema.missing_tables.is_empty() || !schema.missing_columns.is_empty() {
        checks.push(failed(
            "History schema",
            format!(
                "Schema version {} is missing {} required tables and {} required columns",
                schema.version,
                schema.missing_tables.len(),
                schema.missing_columns.len()
            ),
        ));
        return checks;
    }
    let status = if schema.version < schema.latest_version {
        CheckStatus::Warning {
            details: format!(
                "History uses schema {}; this binary supports schema {}",
                schema.version, schema.latest_version
            ),
            suggestion: Some("A normal usage collection will apply pending migrations; doctor leaves the database unchanged".into()),
        }
    } else {
        CheckStatus::Pass {
            details: Some(format!("Schema version {} is complete", schema.version)),
        }
    };
    checks.push(DiagnosticCheck::new("History schema", status));
    checks.push(DiagnosticCheck::new(
        "History indexes",
        if schema.missing_indexes.is_empty() {
            CheckStatus::Pass {
                details: Some("All migration-defined indexes are present".into()),
            }
        } else {
            CheckStatus::Warning {
                details: format!(
                    "{} expected indexes are missing; history queries may be slow",
                    schema.missing_indexes.len()
                ),
                suggestion: Some(RECOVERY.into()),
            }
        },
    ));
    if schema.version >= 3 {
        checks.push(check_accounts(connection));
    }
    checks
}

fn check_accounts(connection: &Connection) -> DiagnosticCheck {
    let result = (|| -> rusqlite::Result<(bool, i64, i64)> {
        let foreign_key_violation = connection
            .prepare("PRAGMA foreign_key_check")?
            .query([])?
            .next()?
            .is_some();
        // Foreign keys enforce existence; provider ownership also matters to
        // prevent histories and forecasts from mixing unrelated providers.
        let mismatched: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM usage_snapshots s JOIN accounts a ON a.id = s.account_id WHERE a.provider != s.provider)",
            [], |row| row.get(0),
        )?;
        let accounts =
            connection.query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))?;
        let observations =
            connection.query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row.get(0))?;
        Ok((foreign_key_violation || mismatched, accounts, observations))
    })();
    match result {
        Ok((false, accounts, observations)) => DiagnosticCheck::new(
            "History accounts",
            CheckStatus::Pass {
                details: Some(format!(
                    "{accounts} observed accounts, {observations} detailed snapshots; account links are consistent"
                )),
            },
        ),
        Ok((true, _, _)) => failed(
            "History accounts",
            "History contains orphaned or cross-provider account references",
        ),
        Err(error) => failed(
            "History accounts",
            format!("Cannot validate account references: {error}"),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::HistoryStore;

    fn inspect(path: &Path) -> Vec<DiagnosticCheck> {
        inspect_history(path, Duration::from_secs(5), |_| {})
    }

    #[test]
    fn missing_history_is_skipped_without_creating_any_files() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("absent").join("history.sqlite");
        let checks = inspect(&path);
        assert!(matches!(checks[0].status, CheckStatus::Skipped { .. }));
        assert!(!path.parent().unwrap().exists());
    }

    #[test]
    fn complete_history_passes_without_modifying_the_database() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        drop(HistoryStore::open(&path).unwrap());
        let before = std::fs::read(&path).unwrap();
        let checks = inspect(&path);
        assert_eq!(checks.len(), 4);
        assert!(
            checks
                .iter()
                .all(|check| matches!(check.status, CheckStatus::Pass { .. })),
            "{checks:?}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn inconsistent_index_entries_fail_without_modifying_history() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        drop(HistoryStore::open(&path).unwrap());
        let connection = Connection::open(&path).unwrap();
        // Corrupt only the index declaration, leaving its old entries intact.
        // Reopening reloads that declaration and exposes a missing index entry.
        connection
            .execute_batch(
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
        drop(connection);
        let connection = Connection::open(&path).unwrap();
        let quick: String = connection
            .query_row("PRAGMA quick_check(1)", [], |row| row.get(0))
            .unwrap();
        assert_eq!(quick, "ok");
        drop(connection);
        let before = std::fs::read(&path).unwrap();

        let checks = inspect(&path);
        assert_eq!(checks.len(), 1);
        assert_eq!(checks[0].name, "History integrity");
        assert!(matches!(checks[0].status, CheckStatus::Fail { .. }));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }

    #[test]
    fn corrupt_history_and_missing_schema_are_reported_without_repair() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("corrupt.sqlite");
        std::fs::write(&path, b"not a sqlite database").unwrap();
        assert!(
            inspect(&path)
                .iter()
                .any(|check| matches!(check.status, CheckStatus::Fail { .. }))
        );
        assert_eq!(std::fs::read(&path).unwrap(), b"not a sqlite database");
        let empty = directory.path().join("empty.sqlite");
        drop(Connection::open(&empty).unwrap());
        assert!(
            inspect(&empty)
                .iter()
                .any(|check| check.name == "History schema"
                    && matches!(check.status, CheckStatus::Fail { .. }))
        );
        let count: i64 = Connection::open(&empty)
            .unwrap()
            .query_row("SELECT COUNT(*) FROM sqlite_schema", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 0);
    }

    #[test]
    fn missing_indexes_and_orphaned_accounts_are_detected() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        drop(HistoryStore::open(&path).unwrap());
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("PRAGMA foreign_keys = OFF; DROP INDEX idx_snapshots_account; INSERT INTO usage_snapshots (provider, fetched_at, source, account_id) VALUES ('claude', '2026-01-01T00:00:00Z', 'oauth', 'missing-account')").unwrap();
        drop(connection);
        let checks = inspect(&path);
        // SQLite integrity_check does not enforce foreign keys; the separate
        // account-link diagnostic must still catch the orphan below.
        assert!(checks.iter().any(|check| check.name == "History integrity"
            && matches!(check.status, CheckStatus::Pass { .. })));
        assert!(checks.iter().any(|check| check.name == "History indexes"
            && matches!(check.status, CheckStatus::Warning { .. })));
        assert!(checks.iter().any(|check| check.name == "History accounts"
            && matches!(check.status, CheckStatus::Fail { .. })));
    }

    #[test]
    fn future_and_gapped_ledgers_are_never_migrated() {
        for mutation in [
            "INSERT INTO schema_migrations (version) VALUES (9999)",
            "DELETE FROM schema_migrations WHERE version = 2",
        ] {
            let directory = tempfile::tempdir().unwrap();
            let path = directory.path().join("history.sqlite");
            drop(HistoryStore::open(&path).unwrap());
            Connection::open(&path)
                .unwrap()
                .execute_batch(mutation)
                .unwrap();
            let before = std::fs::read(&path).unwrap();
            assert!(
                inspect(&path)
                    .iter()
                    .any(|check| check.name == "History schema"
                        && matches!(check.status, CheckStatus::Fail { .. }))
            );
            assert_eq!(std::fs::read(&path).unwrap(), before);
        }
    }

    #[test]
    fn older_valid_history_is_distinguished_from_missing_current_columns() {
        let directory = tempfile::tempdir().unwrap();
        let old_path = directory.path().join("old.sqlite");
        let old = Connection::open(&old_path).unwrap();
        old.execute_batch(include_str!("../../../migrations/001_usage_snapshots.sql"))
            .unwrap();
        old.execute_batch("CREATE TABLE schema_migrations (version INTEGER PRIMARY KEY, applied_at TEXT DEFAULT (datetime('now'))); INSERT INTO schema_migrations (version) VALUES (1)").unwrap();
        drop(old);
        let before = std::fs::read(&old_path).unwrap();
        let checks = inspect(&old_path);
        assert!(checks.iter().any(|check| check.name == "History schema"
            && matches!(check.status, CheckStatus::Warning { .. })));
        assert!(
            !checks
                .iter()
                .any(|check| matches!(check.status, CheckStatus::Fail { .. }))
        );
        assert_eq!(std::fs::read(&old_path).unwrap(), before);

        let current = directory.path().join("current.sqlite");
        drop(HistoryStore::open(&current).unwrap());
        Connection::open(&current)
            .unwrap()
            .execute_batch("ALTER TABLE usage_snapshots DROP COLUMN cost_today_usd")
            .unwrap();
        let checks = inspect(&current);
        assert!(checks.iter().any(|check| check.name == "History schema"
            && matches!(check.status, CheckStatus::Fail { .. })));
    }

    #[test]
    fn existing_account_from_another_provider_is_not_a_valid_link() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        drop(HistoryStore::open(&path).unwrap());
        let connection = Connection::open(&path).unwrap();
        connection.execute_batch("INSERT INTO accounts (id, provider, email, added_at) VALUES ('codex-id', 'codex', 'test@example.com', '2026-01-01T00:00:00Z'); INSERT INTO usage_snapshots (provider, fetched_at, source, account_id) VALUES ('claude', '2026-01-01T00:00:00Z', 'oauth', 'codex-id')").unwrap();
        drop(connection);
        assert!(
            inspect(&path)
                .iter()
                .any(|check| check.name == "History accounts"
                    && matches!(check.status, CheckStatus::Fail { .. }))
        );
    }

    #[tokio::test]
    async fn locked_history_does_not_leave_a_background_reader() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        drop(HistoryStore::open(&path).unwrap());
        let writer = Connection::open(&path).unwrap();
        writer
            .execute_batch("PRAGMA journal_mode = DELETE; BEGIN EXCLUSIVE")
            .unwrap();
        let start = Instant::now();
        let checks = check_history(path.clone(), Duration::from_millis(50)).await;
        assert!(checks.iter().any(|check| check.status.needs_attention()));
        assert!(start.elapsed() < Duration::from_secs(2));
        writer.execute_batch("ROLLBACK").unwrap();
        drop(writer);
        assert!(
            inspect(&path)
                .iter()
                .all(|check| matches!(check.status, CheckStatus::Pass { .. }))
        );
    }
}
