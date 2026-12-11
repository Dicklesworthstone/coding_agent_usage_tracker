//! E2E tests for caut history command.
//!
//! Tests the full CLI flow for history management:
//! - history stats
//! - history prune

mod index_recovery {
    use std::collections::BTreeMap;
    use std::path::Path;

    use caut::storage::{HistoryStore, SnapshotTrigger};
    use caut::test_utils::make_test_provider_payload;
    use rusqlite::{Connection, types::Value};

    type TableRows = BTreeMap<String, Vec<Vec<Value>>>;

    fn table_rows(connection: &Connection) -> TableRows {
        let names: Vec<String> = connection
            .prepare("SELECT name FROM sqlite_schema WHERE type='table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        names
            .into_iter()
            .map(|name| {
                let mut query = connection
                    .prepare(&format!(
                        "SELECT * FROM \"{}\" NOT INDEXED ORDER BY rowid",
                        name.replace('"', "\"\""),
                    ))
                    .unwrap();
                let columns = query.column_count();
                let rows = query
                    .query_map([], |row| {
                        (0..columns)
                            .map(|column| row.get(column))
                            .collect::<rusqlite::Result<Vec<Value>>>()
                    })
                    .unwrap()
                    .collect::<rusqlite::Result<Vec<_>>>()
                    .unwrap();
                (name, rows)
            })
            .collect()
    }

    fn run(root: &Path, output: &Path, format: &str) -> std::process::Output {
        super::caut_cmd()
            .env("CAUT_DATA_DIR", root.join("history data"))
            .env("CAUT_CONFIG_DIR", root.join("config"))
            .env("CAUT_CACHE_DIR", root.join("cache"))
            .env_remove("CAUT_CONFIG")
            .env("NO_COLOR", "1")
            .args([
                "history", "repair", "--format", format, "--pretty", "--output",
            ])
            .arg(output)
            .output()
            .unwrap()
    }

    fn seed_damaged_history(database: &Path) {
        let store = HistoryStore::open(database).unwrap();
        store
            .record_fetch(
                &make_test_provider_payload("claude", "oauth"),
                SnapshotTrigger::Periodic,
                Some("saved-account-id"),
                None,
            )
            .unwrap();
        drop(store);
        let connection = Connection::open(database).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=DELETE;
                 INSERT INTO daily_aggregates(provider,date,total_cost_usd,sample_count)
                    VALUES ('claude','2026-12-11',1.25,1);
                 INSERT INTO token_account_switch_log(timestamp,provider,to_account_id,origin,operation,trigger_type,status,completed_at)
                    VALUES ('2026-12-11T00:00:00Z','claude','saved-account-id','cli','use','manual','succeeded','2026-12-11T00:00:00Z');
                 DROP INDEX idx_snapshots_fetched_at;
                 PRAGMA writable_schema=ON;
                 UPDATE sqlite_schema
                    SET sql='CREATE INDEX idx_snapshots_provider_time ON usage_snapshots(source,fetched_at DESC)'
                    WHERE name='idx_snapshots_provider_time';
                 PRAGMA writable_schema=OFF;",
            )
            .unwrap();
    }

    fn assert_repaired_copy(path: &Path, expected: &TableRows) {
        let repaired = Connection::open(path).unwrap();
        assert_eq!(&table_rows(&repaired), expected);
        assert_eq!(
            repaired
                .query_row("PRAGMA integrity_check", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "ok"
        );
        assert_eq!(
            repaired
                .query_row("PRAGMA journal_mode", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "delete"
        );
        assert_eq!(
            repaired
                .query_row(
                    "SELECT name FROM pragma_index_info('idx_snapshots_provider_time') WHERE seqno=0",
                    [],
                    |row| row.get::<_, String>(0),
                )
                .unwrap(),
            "provider"
        );
        assert_eq!(
            repaired
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_schema WHERE name='idx_snapshots_fetched_at'",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .unwrap(),
            1
        );
    }

    #[test]
    fn repairs_declared_and_missing_indexes_without_changing_recorded_history() {
        let (_, directory) = super::setup_env();
        let database = directory.path().join("history data/usage-history.sqlite");
        seed_damaged_history(&database);
        let before = std::fs::read(&database).unwrap();
        let original = Connection::open(&database).unwrap();
        let rows = table_rows(&original);
        let version: i64 = original
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(
            original
                .query_row("PRAGMA quick_check", [], |row| row.get::<_, String>(0))
                .unwrap(),
            "ok"
        );
        assert_ne!(
            original
                .query_row("PRAGMA integrity_check(1)", [], |row| {
                    row.get::<_, String>(0)
                })
                .unwrap(),
            "ok"
        );
        drop(original);

        for format in ["json", "md", "human"] {
            let output_path = directory.path().join(format!("repaired-{format}.sqlite"));
            let output = run(directory.path(), &output_path, format);
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            if format == "json" {
                let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(report["schemaVersion"], "caut.v1");
                assert_eq!(report["command"], "history repair");
                assert_eq!(report["data"]["sourceUnchanged"], true);
                assert_eq!(report["data"]["databaseSchemaVersion"], version);
                assert!(report["data"]["indexesRebuilt"].as_u64().unwrap() > 0);
                assert_eq!(report["data"]["output"], output_path.display().to_string());
            } else {
                let text = String::from_utf8(output.stdout).unwrap();
                assert!(text.contains("Saved verified history copy"));
                assert!(text.contains("current history database is unchanged"));
            }
            assert_repaired_copy(&output_path, &rows);
            assert_eq!(std::fs::read(&database).unwrap(), before);
        }
    }

    #[test]
    fn repair_copies_committed_wal_without_waiting_for_an_active_writer() {
        let (_, directory) = super::setup_env();
        let database = directory.path().join("history data/usage-history.sqlite");
        let output_path = directory.path().join("repaired.sqlite");
        drop(HistoryStore::open(&database).unwrap());
        let writer = Connection::open(&database).unwrap();
        writer
            .execute_batch(
                "PRAGMA journal_mode=WAL; PRAGMA wal_autocheckpoint=0;
                 INSERT INTO usage_snapshots(provider,fetched_at,source,primary_used_pct)
                    VALUES ('claude','2026-12-11T00:00:00Z','oauth',25);
                 BEGIN IMMEDIATE;
                 INSERT INTO usage_snapshots(provider,fetched_at,source,primary_used_pct)
                    VALUES ('claude','2026-12-11T00:01:00Z','oauth',50);",
            )
            .unwrap();

        let output = run(directory.path(), &output_path, "json");

        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        writer.execute_batch("COMMIT").unwrap();
        let repaired = Connection::open(&output_path).unwrap();
        assert_eq!(
            repaired
                .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            1
        );
        assert_eq!(
            repaired
                .query_row("SELECT primary_used_pct FROM usage_snapshots", [], |row| {
                    row.get::<_, f64>(0)
                })
                .unwrap(),
            25.0
        );
        assert_eq!(
            writer
                .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| {
                    row.get::<_, i64>(0)
                })
                .unwrap(),
            2
        );
    }

    #[test]
    fn repair_cli_failure_never_publishes_or_overwrites_a_destination() {
        let (_, directory) = super::setup_env();
        let database = directory.path().join("history data/usage-history.sqlite");
        drop(HistoryStore::open(&database).unwrap());
        let output_path = directory.path().join("repaired.sqlite");
        std::fs::write(&output_path, b"existing backup").unwrap();
        let output = run(directory.path(), &output_path, "json");
        assert!(!output.status.success());
        assert_eq!(std::fs::read(&output_path).unwrap(), b"existing backup");

        let connection = Connection::open(&database).unwrap();
        connection
            .execute_batch(
                "PRAGMA journal_mode=DELETE;
                 INSERT INTO schema_migrations(version) VALUES (999);",
            )
            .unwrap();
        drop(connection);
        let before = std::fs::read(&database).unwrap();
        let unpublished = directory.path().join("future-schema.sqlite");
        let output = run(directory.path(), &unpublished, "json");
        assert!(!output.status.success());
        assert!(!unpublished.exists());
        assert_eq!(std::fs::read(&database).unwrap(), before);
    }
}

mod bounded_exports {
    use std::path::Path;

    use caut::core::models::{RateWindow, UsageSnapshot};
    use caut::core::provider::Provider;
    use caut::storage::HistoryStore;
    use chrono::{DateTime, Utc};
    use serde_json::Value;

    fn command(root: &Path, format: &str) -> assert_cmd::Command {
        let mut command = super::caut_cmd();
        command
            .env("CAUT_DATA_DIR", root.join("history data"))
            .env("CAUT_CONFIG_DIR", root.join("config"))
            .env("CAUT_CACHE_DIR", root.join("cache"))
            .env_remove("CAUT_CONFIG")
            .args([
                "history",
                "export",
                "--format",
                format,
                "--provider",
                "claude",
                "--since",
                "2026-11-30T12:00:00Z",
                "--until",
                "2026-11-30T12:00:00Z",
            ]);
        command
    }

    #[test]
    fn account_filters_isolate_exports_before_limits_and_reject_ambiguous_selectors() {
        use caut::storage::SnapshotTrigger;
        use caut::test_utils::make_test_provider_payload;

        let (_, directory) = super::setup_env();
        let root = directory.path();
        let database = root.join("history data/usage-history.sqlite");
        let store = HistoryStore::open(&database).unwrap();
        let at = DateTime::parse_from_rfc3339("2026-11-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let observe = |token, label: &str, email: &str| {
            let mut payload = make_test_provider_payload("claude", "oauth");
            payload.account = Some(label.to_string());
            payload.usage.updated_at = at;
            payload.usage.identity = Some(caut::core::models::ProviderIdentity {
                account_email: Some(email.to_string()),
                ..Default::default()
            });
            store
                .record_fetch(&payload, SnapshotTrigger::Periodic, Some(token), None)
                .unwrap()
        };
        let selected = observe("first", "Work", "first@example.test");
        observe("second", "Other", "shared@example.test");
        observe("third", "Other", "shared@example.test");
        let conn = rusqlite::Connection::open(&database).unwrap();
        let account_id: String = conn
            .query_row(
                "SELECT account_id FROM usage_snapshots WHERE id=?1",
                [selected],
                |row| row.get(0),
            )
            .unwrap();
        conn.execute(
            "INSERT INTO usage_snapshots(provider,source,fetched_at,account_email)
            VALUES ('claude','cli',?1,'legacy@example.test')",
            [at.to_rfc3339()],
        )
        .unwrap();
        let legacy = conn.last_insert_rowid();

        for (selector, expected) in [
            ("Work", selected),
            (&account_id, selected),
            ("first@example.test", selected),
            ("legacy@example.test", legacy),
        ] {
            for format in ["json", "csv"] {
                let output = command(root, format)
                    .args(["--account", selector, "--limit", "1"])
                    .output()
                    .unwrap();
                assert!(
                    output.status.success(),
                    "{}",
                    String::from_utf8_lossy(&output.stderr)
                );
                if format == "json" {
                    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
                    assert_eq!(json["summary"]["total_snapshots"], 1);
                    assert_eq!(json["snapshots"][0]["id"], expected);
                } else {
                    let csv = String::from_utf8(output.stdout).unwrap();
                    assert_eq!(csv.lines().count(), 2);
                    assert!(
                        csv.lines()
                            .nth(1)
                            .unwrap()
                            .starts_with(&format!("{expected},"))
                    );
                }
            }
        }

        let destination = root.join("existing.json");
        std::fs::write(&destination, "existing report").unwrap();
        for selector in ["Other", "shared@example.test", "missing", "  "] {
            let output = command(root, "json")
                .args(["--account", selector, "--limit", "0", "--output"])
                .arg(&destination)
                .output()
                .unwrap();
            assert!(!output.status.success(), "{selector}");
            assert_eq!(output.stdout, [] as [u8; 0]);
            assert_eq!(
                std::fs::read_to_string(&destination).unwrap(),
                "existing report"
            );
        }
    }

    #[test]
    fn corruption_after_a_full_page_never_publishes_partial_stdout_or_replaces_a_file() {
        let (_, directory) = super::setup_env();
        let database = directory.path().join("history data/usage-history.sqlite");
        let store = HistoryStore::open(&database).unwrap();
        let at = DateTime::parse_from_rfc3339("2026-11-30T12:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let usage = UsageSnapshot {
            updated_at: at,
            primary: Some(RateWindow::new(25.0)),
            ..UsageSnapshot::empty()
        };
        let corrupt_id = store.record_snapshot(&usage, &Provider::Claude).unwrap();
        let mut expected = Vec::new();
        for _ in 0..128 {
            expected.push(store.record_snapshot(&usage, &Provider::Claude).unwrap());
        }
        expected.reverse();
        rusqlite::Connection::open(&database)
            .unwrap()
            .execute(
                "UPDATE usage_snapshots SET usage_json='broken document' WHERE id=?1",
                [corrupt_id],
            )
            .unwrap();
        drop(store);

        for format in ["json", "csv"] {
            let output = command(directory.path(), format).output().unwrap();
            assert!(!output.status.success());
            assert!(
                output.stdout.is_empty(),
                "{format}: corrupt export published bytes"
            );
            let destination = directory.path().join(format!("existing.{format}"));
            std::fs::write(&destination, b"previous successful export").unwrap();
            let output = command(directory.path(), format)
                .arg("--output")
                .arg(&destination)
                .output()
                .unwrap();
            assert!(!output.status.success());
            assert_eq!(
                std::fs::read(&destination).unwrap(),
                b"previous successful export"
            );

            let output = command(directory.path(), format)
                .args(["--limit", "128"])
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
            if format == "json" {
                let document: Value = serde_json::from_slice(&output.stdout).unwrap();
                assert_eq!(document["summary"]["total_snapshots"], 128);
                let ids: Vec<_> = document["snapshots"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|row| row["id"].as_i64().unwrap())
                    .collect();
                assert_eq!(ids, expected);
                assert!(
                    document["snapshots"]
                        .as_array()
                        .unwrap()
                        .iter()
                        .all(|row| row["usage_complete"] == true)
                );
            } else {
                let csv = String::from_utf8(output.stdout).unwrap();
                assert_eq!(csv.lines().count(), 129);
                assert!(
                    csv.lines()
                        .next()
                        .unwrap()
                        .ends_with("usage_complete,usage_json")
                );
            }
        }
        let zero = command(directory.path(), "json")
            .args(["--limit", "0"])
            .output()
            .unwrap();
        assert!(zero.status.success());
        let document: Value = serde_json::from_slice(&zero.stdout).unwrap();
        assert_eq!(document["summary"]["total_snapshots"], 0);
        assert_eq!(document["snapshots"], serde_json::json!([]));
    }
}

mod anomaly_command {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};

    use caut::core::models::{RateWindow, ScopedWindow};
    use caut::storage::{HistoryStore, SnapshotTrigger};
    use caut::test_utils::make_test_provider_payload_minimal;
    use chrono::{Duration, Utc};
    use serde_json::Value;

    fn history(root: &Path) -> PathBuf {
        root.join("data/usage-history.sqlite")
    }

    fn run(root: &Path, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .args(["history", "anomalies"])
            .args(args)
            .env("CAUT_DATA_DIR", root.join("data"))
            .env("CAUT_CONFIG_DIR", root.join("config"))
            .env("CAUT_CACHE_DIR", root.join("cache"))
            .env_remove("CAUT_CONFIG")
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn json(root: &Path, args: &[&str]) -> Value {
        let output = run(root, args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn seed(root: &Path, provider: &str, label: &str, key: &str, scope: bool) {
        let store = HistoryStore::open(&history(root)).unwrap();
        let base = Utc::now() - Duration::hours(4);
        for index in 0..10 {
            let mut payload = make_test_provider_payload_minimal(provider, "oauth");
            payload.account = Some(label.into());
            payload.usage.updated_at = base + Duration::minutes(i64::from(index) * 15);
            let window = RateWindow {
                used_percent: if index == 9 {
                    10.0
                } else {
                    f64::from(index) / 4.0
                },
                window_minutes: Some(300),
                resets_at: Some(base + Duration::hours(5)),
                reset_description: None,
            };
            payload.usage.primary = Some(window.clone());
            if scope {
                payload.usage.scoped.push(ScopedWindow {
                    label: "gemini-pro".into(),
                    kind: Some("requests".into()),
                    severity: None,
                    is_active: false,
                    window,
                });
            }
            store
                .record_fetch(&payload, SnapshotTrigger::Periodic, Some(key), None)
                .unwrap();
        }
    }

    #[test]
    fn anomalies_report_evidence_in_every_format_without_modifying_history() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        seed(
            root,
            "claude",
            "work",
            "private-credential-registry-id",
            false,
        );
        let before = std::fs::read(history(root)).unwrap();
        let report = json(
            root,
            &[
                "--provider",
                "claude",
                "--account",
                "work",
                "--json",
                "--pretty",
            ],
        );
        assert_eq!(report["schemaVersion"], "caut.v1");
        assert_eq!(report["command"], "history anomalies");
        assert_eq!(report["totalAnomalies"], 1);
        assert_eq!(report["anomalies"][0]["baselineSamples"], 8);
        assert_eq!(report["anomalies"][0]["velocityPercentPerHour"], 32.0);
        assert_eq!(report["anomalies"][0]["baselineMeanPercentPerHour"], 1.0);
        assert_eq!(report["anomalies"][0]["thresholdPercentPerHour"], 6.0);
        assert_eq!(
            report["accounts"][0]["series"][0]["assessment"],
            "spikesDetected"
        );
        assert!(
            !report
                .to_string()
                .contains("private-credential-registry-id")
        );
        for format in ["human", "md"] {
            let output = run(root, &["--format", format]);
            assert!(output.status.success());
            let text = String::from_utf8(output.stdout).unwrap();
            assert!(text.contains("Usage anomalies"));
            assert!(text.contains("1 spike(s) detected"));
            assert!(text.contains("32.00 points/hour"));
            assert!(!text.contains('\u{1b}'));
        }
        assert_eq!(std::fs::read(history(root)).unwrap(), before);
    }

    #[test]
    fn model_summary_slots_require_a_named_scope_and_preserve_its_kind() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        seed(root, "gemini", "work", "gemini-token", true);
        let summary = json(root, &["--provider", "gemini", "--json"]);
        assert_eq!(summary["totalAnomalies"], 0);
        assert!(
            summary["accounts"][0]["reason"]
                .as_str()
                .unwrap()
                .contains("--scope")
        );
        let named = json(
            root,
            &["--provider", "gemini", "--scope", "gemini-pro", "--json"],
        );
        assert_eq!(named["totalAnomalies"], 1);
        assert_eq!(named["scope"], "gemini-pro");
        assert_eq!(named["window"], Value::Null);
        assert_eq!(named["anomalies"][0]["kind"], "requests");
    }

    #[test]
    fn bounded_output_keeps_each_accounts_assessment_and_reports_omitted_events() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        seed(root, "claude", "first", "first-token", false);
        seed(root, "claude", "second", "second-token", false);
        let report = json(root, &["--limit", "1", "--json"]);
        assert_eq!(report["totalAnomalies"], 2);
        assert_eq!(report["omittedAnomalies"], 1);
        assert_eq!(report["anomalies"].as_array().unwrap().len(), 1);
        assert_eq!(report["anomalies"][0]["accountLabel"], "second");
        assert_eq!(report["accounts"].as_array().unwrap().len(), 2);
        assert!(
            report["accounts"]
                .as_array()
                .unwrap()
                .iter()
                .all(|account| account["series"][0]["spikes"] == 1)
        );
    }

    #[test]
    fn missing_history_and_invalid_arguments_remain_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let empty = json(root, &["--json"]);
        assert_eq!(empty["accounts"], serde_json::json!([]));
        assert!(!history(root).exists());
        for args in [
            vec!["--min-samples", "8", "--baseline-intervals", "3"],
            vec!["--sigma", "NaN"],
            vec!["--min-increase", "inf"],
            vec!["--days", "0"],
            vec!["--limit", "0"],
            vec!["--scope", "model", "--window", "primary"],
            vec!["--provider", "not-a-provider"],
            vec!["--account", "missing"],
        ] {
            let output = run(root, &args);
            assert!(!output.status.success(), "accepted {args:?}");
        }
        assert!(!history(root).exists());
    }
}

use assert_cmd::Command;
use predicates::prelude::*;
use std::path::PathBuf;
use tempfile::TempDir;

// =============================================================================
// Test Helpers
// =============================================================================

/// Get the caut binary command.
/// Handles custom build directory by checking env var or falling back to specific path.
#[allow(deprecated)]
fn caut_cmd() -> Command {
    // Try standard cargo_bin first
    if let Ok(cmd) = Command::cargo_bin("caut") {
        return cmd;
    }

    // Fallback to hardcoded path seen in environment
    let path = PathBuf::from("/tmp/cargo-target/debug/caut");
    if path.exists() {
        return Command::new(path);
    }

    panic!("Could not find caut binary");
}

/// Setup a test environment with a temporary directory and an initialized DB.
/// Returns the `TempDir` which must be kept alive for the duration of the test.
fn setup_env() -> (Command, TempDir) {
    let temp_dir = TempDir::new().expect("failed to create temp dir");

    // Explicit application paths isolate the child on Linux, macOS, and
    // Windows, where the native directory APIs do not all honor XDG variables.
    let app_data_dir = temp_dir.path().join("history data");
    std::fs::create_dir_all(&app_data_dir).expect("failed to create app data dir");

    let db_path = app_data_dir.join("usage-history.sqlite");

    // Create a valid (empty) sqlite database
    {
        let conn = rusqlite::Connection::open(&db_path).expect("failed to open sqlite db");
        // We can optionally create tables here, but HistoryStore::open runs migrations.
        // However, the CLI checks if file exists first.
        // Since HistoryStore::open runs migrations, an empty sqlite file is enough to start.
        drop(conn);
    }

    let mut cmd = caut_cmd();
    cmd.env("CAUT_DATA_DIR", &app_data_dir)
        .env("CAUT_CONFIG_DIR", temp_dir.path().join("config"))
        .env("CAUT_CACHE_DIR", temp_dir.path().join("cache"))
        .env_remove("CAUT_CONFIG");

    (cmd, temp_dir)
}

// =============================================================================
// History Stats Tests
// =============================================================================

#[test]
fn history_stats_human_output() {
    let (mut cmd, _temp) = setup_env();

    cmd.arg("history")
        .arg("stats")
        .assert()
        .success()
        .stdout(predicate::str::contains("History Database Statistics"))
        .stdout(predicate::str::contains("usage-history.sqlite"));
}

#[test]
fn history_stats_json_output() {
    let (mut cmd, temp) = setup_env();

    let output = cmd
        .arg("history")
        .arg("stats")
        .arg("--json")
        .output()
        .expect("failed to execute");

    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");

    assert_eq!(json["command"], "history stats");
    assert_eq!(json["schemaVersion"], "caut.v1");

    // Verify data is present (not null) because DB exists
    assert!(json["data"].is_object());
    assert!(json["data"]["snapshotCount"].is_number());
    assert_eq!(
        json["data"]["databasePath"],
        temp.path()
            .join("history data")
            .join("usage-history.sqlite")
            .to_string_lossy()
            .as_ref()
    );
}

// =============================================================================
// History Prune Tests
// =============================================================================

#[test]
fn history_prune_dry_run() {
    let (mut cmd, _temp) = setup_env();

    cmd.arg("history")
        .arg("prune")
        .arg("--dry-run")
        .assert()
        .success()
        .stdout(predicate::str::contains("History Prune Results"))
        .stdout(predicate::str::contains("Dry run"));
}

#[test]
fn history_prune_json_output() {
    let (mut cmd, _temp) = setup_env();

    let output = cmd
        .arg("history")
        .arg("prune")
        .arg("--dry-run")
        .arg("--json")
        .output()
        .expect("failed to execute");

    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");

    assert_eq!(json["command"], "history prune");
    assert_eq!(json["data"]["dryRun"], true);
}

// =============================================================================
// History Show Tests
// =============================================================================

#[test]
fn history_show_human_output() {
    let (mut cmd, _temp) = setup_env();

    // With empty database, should show "no data" message
    cmd.arg("history")
        .arg("show")
        .assert()
        .success()
        .stdout(predicate::str::contains("No usage data found"));
}

#[test]
fn history_show_json_output() {
    let (mut cmd, _temp) = setup_env();

    let output = cmd
        .arg("history")
        .arg("show")
        .arg("--json")
        .output()
        .expect("failed to execute");

    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");

    assert_eq!(json["command"], "history show");
    assert_eq!(json["schemaVersion"], "caut.v1");
    assert!(json["data"]["period"].is_object());
    assert!(json["data"]["providers"].is_array());
}

#[test]
fn history_show_markdown_output() {
    let (mut cmd, _temp) = setup_env();

    cmd.arg("history")
        .arg("show")
        .arg("--format")
        .arg("md")
        .assert()
        .success()
        .stdout(predicate::str::contains("# Usage History"))
        .stdout(predicate::str::contains("**Period:**"));
}

#[test]
fn history_show_with_days_flag() {
    let (mut cmd, _temp) = setup_env();

    let output = cmd
        .arg("history")
        .arg("show")
        .arg("--days")
        .arg("30")
        .arg("--json")
        .output()
        .expect("failed to execute");

    assert!(output.status.success());

    let stdout = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value = serde_json::from_str(&stdout).expect("valid json");

    assert_eq!(json["data"]["period"]["days"], 30);
}

#[test]
fn history_show_ascii_mode() {
    let (mut cmd, _temp) = setup_env();

    // ASCII mode should work without errors
    cmd.arg("history")
        .arg("show")
        .arg("--ascii")
        .assert()
        .success();
}

#[test]
fn patterns_separates_accounts_and_sources_and_counts_distinct_observations() {
    use chrono::{Datelike, Duration, Utc};
    use rusqlite::params;

    let (mut cmd, dir) = setup_env();
    let path = dir.path().join("history data").join("usage-history.sqlite");
    drop(caut::storage::HistoryStore::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let day = (Utc::now() - Duration::days(3)).date_naive();
    let first = day.and_hms_opt(10, 5, 0).unwrap().and_utc();
    for (id, label) in [("first-id", "work"), ("second-id", "other")] {
        conn.execute(
            "INSERT INTO accounts (id,provider,email,label,added_at) VALUES (?1,'claude',?1,?2,?3)",
            params![id, label, first.to_rfc3339()],
        )
        .unwrap();
    }
    let insert = |id: &str, source: &str, minutes: i64, pct: Option<f64>| {
        let at = first + Duration::minutes(minutes);
        conn.execute(
            "INSERT INTO usage_snapshots (provider,account_id,source,fetched_at,
             primary_used_pct,primary_window_minutes,secondary_used_pct)
             VALUES ('claude',?1,?2,?3,?4,300,99)",
            params![id, source, at.to_rfc3339(), pct],
        )
        .unwrap();
    };
    insert("first-id", "oauth", 0, Some(10.0));
    insert("first-id", "oauth", 0, Some(25.0));
    insert("first-id", "oauth", 10, Some(75.0));
    insert("first-id", "oauth", 20, None);
    insert("first-id", "cli", 0, Some(90.0));
    insert("second-id", "oauth", 0, Some(100.0));
    drop(conn);
    let args = [
        "history",
        "patterns",
        "--provider",
        "claude",
        "--account",
        "work",
        "--json",
    ];
    let output = cmd.args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["by"], "hour");
    assert_eq!(report["timezone"], "UTC");
    let buckets = report["buckets"].as_array().unwrap();
    assert_eq!(buckets.len(), 2);
    assert_eq!(buckets[0]["source"], "cli");
    assert_eq!(buckets[1]["accountId"], "first-id");
    assert_eq!(buckets[1]["bucket"], "10:00");
    assert_eq!(buckets[1]["samples"], 2);
    assert_eq!(buckets[1]["averageUsedPercent"], 50.0);
    assert_eq!(buckets[1]["maxUsedPercent"], 75.0);

    let output = caut_cmd()
        .env("CAUT_DATA_DIR", path.parent().unwrap())
        .args(args)
        .args(["--by", "weekday", "--window", "secondary"])
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["buckets"][1]["bucket"], day.weekday().to_string());
    assert_eq!(report["buckets"][1]["samples"], 3);
    assert_eq!(report["buckets"][1]["averageUsedPercent"], 99.0);
}

#[test]
fn patterns_keeps_scoped_quota_kinds_separate_and_skips_unmeasured_scopes() {
    let (mut cmd, dir) = setup_env();
    let path = dir.path().join("history data").join("usage-history.sqlite");
    drop(caut::storage::HistoryStore::open(&path).unwrap());
    let conn = rusqlite::Connection::open(&path).unwrap();
    let at = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
    conn.execute(
        "INSERT INTO accounts (id,provider,email,added_at) VALUES ('one','claude','test',?1)",
        [&at],
    )
    .unwrap();
    let document = serde_json::json!({
        "version": 1, "usage": { "updatedAt": at, "scoped": [
            {"label":"Fable","kind":"daily","window":{"usedPercent":30.0}},
            {"label":"Fable","kind":"weekly","window":{"usedPercent":85.0}}
        ] }
    });
    conn.execute(
        "INSERT INTO usage_snapshots (provider,account_id,source,fetched_at,usage_json)
         VALUES ('claude','one','oauth',?1,?2)",
        rusqlite::params![at, document.to_string()],
    )
    .unwrap();
    drop(conn);
    let args = [
        "history",
        "patterns",
        "--account",
        "one",
        "--json",
        "--scope",
    ];
    let output = cmd.args(args).arg("Fable").output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["window"].is_null());
    assert_eq!(report["scope"], "Fable");
    let rows = report["buckets"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert_eq!(rows[0]["kind"], "daily");
    assert_eq!(rows[0]["averageUsedPercent"], 30.0);
    assert_eq!(rows[1]["kind"], "weekly");
    assert_eq!(rows[1]["samples"], 1);
    assert_eq!(rows[1]["averageUsedPercent"], 85.0);
    let output = caut_cmd()
        .env("CAUT_DATA_DIR", path.parent().unwrap())
        .args(args)
        .arg("unmeasured")
        .output()
        .unwrap();
    assert!(output.status.success());
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["buckets"], serde_json::json!([]));
}

#[test]
fn daily_history_survives_compaction_and_combines_late_account_observations() {
    use caut::storage::{HistoryStore, RetentionPolicy};
    use chrono::{Duration, Utc};
    use rusqlite::params;

    let (mut cmd, dir) = setup_env();
    let path = dir.path().join("history data").join("usage-history.sqlite");
    let store = HistoryStore::open(&path).unwrap();
    let conn = rusqlite::Connection::open(&path).unwrap();
    let day = (Utc::now() - Duration::days(10)).date_naive();
    let next = day.succ_opt().unwrap();
    let at = day.and_hms_opt(12, 0, 0).unwrap().and_utc().to_rfc3339();
    let insert = |email: &str, usage: Option<f64>, cost: f64| {
        conn.execute(
            "INSERT INTO usage_snapshots(provider, source, fetched_at, account_email,
             primary_used_pct, cost_today_usd) VALUES ('codex','cli',?1,?2,?3,?4)",
            params![at, email, usage, cost],
        )
        .unwrap();
    };
    insert("a", Some(20.0), 2.0);
    insert("a", Some(40.0), 4.0);
    insert("a", None, 4.0);
    insert("b", Some(100.0), 10.0);
    conn.execute(
        "INSERT INTO usage_snapshots(provider,source,fetched_at,cost_today_usd)
         VALUES ('codex','cli',?1,8.0)",
        [next.and_hms_opt(12, 0, 0).unwrap().and_utc().to_rfc3339()],
    )
    .unwrap();
    let policy = RetentionPolicy::default().with_detailed_days(1);
    store.prune(&policy, false).unwrap();
    insert("a", Some(60.0), 5.0);

    cmd.args([
        "history",
        "show",
        "--provider",
        "codex",
        "--days",
        "15",
        "--json",
    ]);
    for _ in 0..2 {
        let output = cmd.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        let days = report["data"]["providers"][0]["days"].as_array().unwrap();
        assert_eq!(days.len(), 2);
        assert_eq!(days[0]["date"], day.format("%a %m/%d").to_string());
        assert_eq!(days[0]["avgUsagePct"], 55.0);
        assert_eq!(days[0]["totalCost"], 15.0);
        assert_eq!(days[0]["hitLimit"], true);
        assert_eq!(days[1]["date"], next.format("%a %m/%d").to_string());
        assert!(days[1]["avgUsagePct"].is_null());
        assert_eq!(days[1]["totalCost"], 8.0);
        let account = caut_cmd()
            .env("CAUT_DATA_DIR", path.parent().unwrap())
            .args([
                "history",
                "show",
                "--provider",
                "codex",
                "--days",
                "15",
                "--account",
                "a",
                "--json",
            ])
            .output()
            .unwrap();
        assert!(
            account.status.success(),
            "{}",
            String::from_utf8_lossy(&account.stderr)
        );
        let account: serde_json::Value = serde_json::from_slice(&account.stdout).unwrap();
        let account = &account["data"]["providers"][0];
        assert_eq!(account["account"], "a");
        let days = account["days"].as_array().unwrap();
        assert_eq!(days.len(), 1);
        assert_eq!(days[0]["avgUsagePct"], 40.0);
        assert_eq!(days[0]["totalCost"], 5.0);
        assert_eq!(days[0]["hitLimit"], false);
        store.prune(&policy, false).unwrap();
    }
}

#[cfg(target_os = "linux")]
mod http_history {
    use std::path::Path;
    use std::process::{Command, Stdio};
    use std::time::Duration;

    use caut::storage::{HistoryStore, SnapshotTrigger};
    use caut::test_utils::make_test_provider_payload;
    use serde_json::Value;

    const TOKEN: &str = "history-test-api-token";

    fn command(home: &Path) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .env("HOME", home)
            .env("CAUT_DATA_DIR", home.join("data"))
            .env("CAUT_CONFIG_DIR", home.join("config"))
            .env("CAUT_CACHE_DIR", home.join("cache"));
        command
    }

    fn seed_history(home: &Path) -> Vec<i64> {
        let store = HistoryStore::open(&home.join("data/usage-history.sqlite")).unwrap();
        let observed_at = chrono::Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        [
            ("claude", "work", "Work/Team+One", 20.0),
            ("claude", "work", "Work/Team+One", 40.0),
            ("claude", "personal", "Personal", 99.0),
            ("codex", "work", "Work/Team+One", 50.0),
        ]
        .into_iter()
        .map(|(provider, token_id, label, used)| {
            let mut payload = make_test_provider_payload(provider, "oauth");
            payload.account = Some(label.into());
            payload.usage.updated_at = observed_at;
            payload.usage.primary = Some(caut::core::models::RateWindow::new(used));
            store
                .record_fetch(&payload, SnapshotTrigger::Periodic, Some(token_id), None)
                .unwrap()
        })
        .collect()
    }

    async fn start_monitor(home: &Path) -> (tokio::process::Child, String) {
        let discovery = home.join("monitor.json");
        std::fs::write(home.join("api-token"), TOKEN).unwrap();
        let mut start = command(home);
        start
            .args([
                "serve",
                "--provider",
                "zai",
                "--source",
                "api",
                "--interval",
                "900",
                "--port",
                "0",
                "--pid-file",
            ])
            .arg(&discovery)
            .arg("--api-token-file")
            .arg(home.join("api-token"))
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        let child = tokio::process::Command::from(start)
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let base = tokio::time::timeout(Duration::from_secs(15), async {
            let client = reqwest::Client::new();
            loop {
                if let Ok(text) = std::fs::read_to_string(&discovery)
                    && let Ok(info) = serde_json::from_str::<Value>(&text)
                    && let Some(port) = info["port"].as_u64()
                {
                    let base = format!("http://127.0.0.1:{port}");
                    if client
                        .get(format!("{base}/health"))
                        .bearer_auth(TOKEN)
                        .send()
                        .await
                        .is_ok_and(|response| response.status().is_success())
                    {
                        break base;
                    }
                }
                tokio::time::sleep(Duration::from_millis(25)).await;
            }
        })
        .await
        .expect("history monitor started");
        (child, base)
    }

    async fn assert_daily_history_and_invalid_queries(client: &reqwest::Client, base: &str) {
        let daily: Value = client
            .get(format!(
                "{base}/history?provider=claude&account=Work%2FTeam%2BOne&resolution=daily"
            ))
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(daily["data"][0]["averagePrimaryUsedPercent"], 30.0);
        for invalid in [
            "/history?days=0",
            "/history?account=Work",
            "/history/claude?provider=codex",
        ] {
            let response = client
                .get(format!("{base}{invalid}"))
                .bearer_auth(TOKEN)
                .send()
                .await
                .unwrap();
            assert_eq!(response.status(), reqwest::StatusCode::BAD_REQUEST);
        }
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn daemon_history_preserves_filters_paginates_and_remains_read_only() {
        let temp = tempfile::tempdir().unwrap();
        let home = temp.path();
        let ids = seed_history(home);
        let (mut daemon, base) = start_monitor(home).await;
        let client = reqwest::Client::new();
        let unauthenticated = client
            .get(format!("{base}/history/claude"))
            .send()
            .await
            .unwrap();
        assert_eq!(unauthenticated.status(), reqwest::StatusCode::UNAUTHORIZED);

        let mut query = command(home);
        query
            .args([
                "query",
                "HISTORY/CLAUDE?account=Work%2FTeam%2BOne&limit=1",
                "--pid-file",
            ])
            .arg(home.join("monitor.json"))
            .arg("--api-token-file")
            .arg(home.join("api-token"));
        let output = tokio::process::Command::from(query).output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let first: Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(first["data"].as_array().unwrap().len(), 1);
        assert_eq!(first["data"][0]["snapshotId"], ids[1]);
        assert_eq!(first["data"][0]["accountLabel"], "Work/Team+One");
        let cursor = first["pagination"]["nextCursor"].as_str().unwrap();
        let mut second_url = reqwest::Url::parse(&format!("{base}/api/v1/history/claude")).unwrap();
        second_url.query_pairs_mut().extend_pairs([
            ("account", "Work/Team+One"),
            ("limit", "1"),
            ("cursor", cursor),
        ]);
        let second: Value = client
            .get(second_url)
            .bearer_auth(TOKEN)
            .send()
            .await
            .unwrap()
            .error_for_status()
            .unwrap()
            .json()
            .await
            .unwrap();
        assert_eq!(second["data"].as_array().unwrap().len(), 1);
        assert_eq!(second["data"][0]["snapshotId"], ids[0]);
        assert_eq!(second["pagination"]["hasMore"], false);
        assert_eq!(second["period"], first["period"]);

        assert_daily_history_and_invalid_queries(&client, &base).await;
        daemon.kill().await.unwrap();
        daemon.wait().await.unwrap();
        let conn = rusqlite::Connection::open(home.join("data/usage-history.sqlite")).unwrap();
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 4);
    }
}
