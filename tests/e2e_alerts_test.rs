//! Alert history queries remain read-only and validate exports before writing.

use std::path::Path;
use std::process::{Command, Output};

fn alerts_command(root: &Path) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
    command
        .env_clear()
        .env("CAUT_DATA_DIR", root.join("data"))
        .env("CAUT_CONFIG_DIR", root.join("config"))
        .env("CAUT_CACHE_DIR", root.join("cache"))
        .args(["--json", "alerts"]);
    command
}

fn assert_empty_alerts(output: &Output) {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schemaVersion"], "caut.v1");
    assert_eq!(json["count"], 0);
    assert_eq!(json["alerts"], serde_json::json!([]));
}

#[test]
fn reading_empty_alert_history_creates_no_database_or_directories() {
    let temp = tempfile::tempdir().unwrap();
    for action in ["list", "export", "budgets"] {
        let output = alerts_command(temp.path()).arg(action).output().unwrap();
        assert_empty_alerts(&output);
    }
    assert!(!temp.path().join("data").exists());
    assert!(!temp.path().join("config").exists());
    assert!(!temp.path().join("cache").exists());
}

#[test]
fn reading_legacy_alert_history_does_not_migrate_or_modify_usage_database() {
    let temp = tempfile::tempdir().unwrap();
    let data = temp.path().join("data");
    std::fs::create_dir(&data).unwrap();
    let database = data.join("usage-history.sqlite");
    let connection = rusqlite::Connection::open(&database).unwrap();
    for sql in [
        include_str!("../migrations/001_usage_snapshots.sql"),
        include_str!("../migrations/002_daily_aggregates.sql"),
        include_str!("../migrations/003_multi_account.sql"),
        include_str!("../migrations/004_full_usage_snapshots.sql"),
    ] {
        connection.execute_batch(sql).unwrap();
    }
    connection
        .execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
             );
             INSERT INTO schema_migrations (version) VALUES (1), (2), (3), (4);
             INSERT INTO usage_snapshots (provider, fetched_at, source, primary_used_pct)
             VALUES ('claude', '2026-01-01T00:00:00Z', 'oauth', 85.0);",
        )
        .unwrap();
    drop(connection);
    let before = std::fs::read(&database).unwrap();

    for action in ["list", "export", "budgets"] {
        assert_empty_alerts(&alerts_command(temp.path()).arg(action).output().unwrap());
    }
    assert_eq!(std::fs::read(database).unwrap(), before);
}

#[test]
fn invalid_alert_filters_preserve_existing_export_files() {
    let temp = tempfile::tempdir().unwrap();
    let destination = temp.path().join("alerts.json");
    std::fs::write(&destination, "keep existing export").unwrap();

    for arguments in [
        vec!["--provider", "unknown-provider"],
        vec!["--since", "2026-12-02", "--until", "2026-12-01"],
        vec!["--since", "invalid-date"],
        vec!["--kind", "unknown-condition"],
        vec!["--limit", "0"],
    ] {
        let output = alerts_command(temp.path())
            .arg("export")
            .args(arguments)
            .arg("--output")
            .arg(&destination)
            .output()
            .unwrap();
        assert!(!output.status.success());
        assert_eq!(
            std::fs::read_to_string(&destination).unwrap(),
            "keep existing export"
        );
    }
    assert!(!temp.path().join("data").exists());
}
