//! End-to-end preservation of complete usage observations in SQLite history.

use std::path::Path;

use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, OpenFlags, params};
use tempfile::TempDir;

use caut::core::models::{
    CreditsSnapshot, ProviderCostSnapshot, ProviderIdentity, ProviderPayload, RateWindow,
    ScopedWindow, UsageSnapshot,
};
use caut::core::provider::Provider;
use caut::storage::{Account, HistoryStore, MultiAccountDb, NewUsageSnapshot, SnapshotTrigger};

fn observed_at() -> DateTime<Utc> {
    DateTime::parse_from_rfc3339("2026-11-30T12:34:56.123456789Z")
        .expect("fixture timestamp")
        .with_timezone(&Utc)
}

fn rate_window(used_percent: f64, description: &str) -> RateWindow {
    RateWindow {
        used_percent,
        window_minutes: Some(10_080),
        resets_at: Some(observed_at() + Duration::days(7)),
        reset_description: Some(description.to_string()),
    }
}

fn scoped_usage() -> UsageSnapshot {
    UsageSnapshot {
        ordinary_usage_allowed: None,
        primary: None,
        secondary: None,
        tertiary: None,
        scoped: vec![
            ScopedWindow {
                label: "Opus".to_string(),
                kind: Some("weekly_scoped".to_string()),
                severity: Some("critical".to_string()),
                is_active: true,
                window: rate_window(100.0, "Opus renews next Monday"),
            },
            ScopedWindow {
                label: "Fable".to_string(),
                kind: Some("weekly_scoped".to_string()),
                severity: Some("normal".to_string()),
                is_active: false,
                window: rate_window(12.5, "Fable renews next Monday"),
            },
        ],
        balances: Vec::new(),
        provider_cost: None,
        updated_at: observed_at(),
        identity: Some(ProviderIdentity {
            account_email: Some("same@example.com".to_string()),
            account_organization: Some("Research".to_string()),
            login_method: Some("oauth".to_string()),
        }),
    }
}

fn complete_usage() -> UsageSnapshot {
    UsageSnapshot {
        primary: Some(rate_window(17.25, "Session resets in an hour")),
        secondary: Some(rate_window(42.5, "Weekly allowance")),
        tertiary: Some(rate_window(63.75, "Legacy model allowance")),
        provider_cost: Some(ProviderCostSnapshot {
            used: 27.5,
            limit: 125.0,
            currency_code: "EUR".to_string(),
            period: Some("Monthly allowance".to_string()),
            resets_at: Some(observed_at() + Duration::days(30)),
            updated_at: observed_at() - Duration::seconds(2),
        }),
        ..scoped_usage()
    }
}

fn payload(usage: UsageSnapshot) -> ProviderPayload {
    ProviderPayload {
        provider: "claude".to_string(),
        account: Some("work".to_string()),
        version: None,
        source: "oauth".to_string(),
        observation_scope: None,
        selected_account_id: None,
        cache: None,
        forecasts: None,
        status: None,
        usage,
        credits: Some(CreditsSnapshot {
            remaining: 18.5,
            events: Vec::new(),
            updated_at: observed_at(),
        }),
        antigravity_plan_info: None,
        openai_dashboard: None,
        auth_warning: None,
    }
}

fn assert_same_usage(actual: &UsageSnapshot, expected: &UsageSnapshot) {
    assert_eq!(
        serde_json::to_value(actual).expect("serialize actual usage"),
        serde_json::to_value(expected).expect("serialize expected usage")
    );
}

fn current_history_version() -> i64 {
    let mut connection = Connection::open_in_memory().expect("open schema reference");
    i64::from(caut::storage::run_migrations(&mut connection).expect("apply current migration plan"))
}

#[test]
fn bare_snapshot_round_trip_preserves_all_usage_fields_after_reopen() {
    let directory = TempDir::new().expect("temporary directory");
    let path = directory.path().join("history.sqlite");
    let usage = complete_usage();
    let id = {
        let store = HistoryStore::open(&path).expect("open history");
        store
            .record_snapshot(&usage, &Provider::Claude)
            .expect("record complete snapshot")
    };

    let store = HistoryStore::open(&path).expect("reopen history");
    let stored = store
        .get_usage_snapshot(id)
        .expect("read complete snapshot")
        .expect("stored snapshot");
    assert!(stored.complete);
    assert_same_usage(&stored.usage, &usage);
    assert_eq!(
        store.count_rows("schema_migrations").unwrap(),
        current_history_version()
    );
    assert!(store.get_usage_snapshot(-1).unwrap().is_none());
}

#[test]
fn scoped_only_fetch_is_visible_in_account_summary_with_all_model_metadata() {
    let store = HistoryStore::open_in_memory().expect("open history");
    let fetched = payload(scoped_usage());
    let id = store
        .record_fetch(
            &fetched,
            SnapshotTrigger::Periodic,
            Some("work-token-id"),
            Some(125),
        )
        .expect("record scoped-only fetch");
    let stored = store.get_usage_snapshot(id).unwrap().unwrap();
    assert!(stored.complete);
    assert_same_usage(&stored.usage, &fetched.usage);
    assert!(stored.usage.primary.is_none());
    assert_eq!(stored.usage.scoped.len(), 2);

    let summaries = store.get_account_summaries().expect("account summaries");
    assert_eq!(summaries.len(), 1);
    assert!(summaries[0].usage_complete);
    assert_eq!(summaries[0].latest.id, id);
    assert_eq!(summaries[0].latest.primary_used_pct, None);
    assert_eq!(summaries[0].latest.credits_remaining, Some(18.5));
    assert_eq!(summaries[0].latest.fetch_duration_ms, Some(125));
    assert_same_usage(&summaries[0].usage, &fetched.usage);
    let json = serde_json::to_value(&summaries[0]).unwrap();
    assert_eq!(json["usage_complete"], true);
    assert_eq!(json["usage"]["scoped"][0]["isActive"], true);
    assert_eq!(json["usage"]["scoped"][1]["isActive"], false);
    assert_eq!(json["usage"]["scoped"][0]["severity"], "critical");
    assert_eq!(
        json["usage"]["scoped"][0]["window"]["resetDescription"],
        "Opus renews next Monday"
    );
}

#[test]
fn cost_only_fetch_preserves_currency_period_and_independent_observation_time() {
    let store = HistoryStore::open_in_memory().expect("open history");
    let usage = UsageSnapshot {
        primary: None,
        secondary: None,
        tertiary: None,
        scoped: Vec::new(),
        identity: None,
        ..complete_usage()
    };
    let fetched = payload(usage);
    let id = store
        .record_payload(&fetched, SnapshotTrigger::Manual)
        .expect("record cost-only fetch");
    let stored = store.get_usage_snapshot(id).unwrap().unwrap();
    assert!(stored.complete);
    assert_same_usage(&stored.usage, &fetched.usage);
    assert_eq!(
        stored.usage.provider_cost.as_ref().unwrap().currency_code,
        "EUR"
    );
    let summaries = store.get_account_summaries().unwrap();
    assert!(summaries[0].usage_complete);
    assert_same_usage(&summaries[0].usage, &fetched.usage);
}

#[test]
fn model_quotas_remain_isolated_when_accounts_share_identity_and_labels_change() {
    let store = HistoryStore::open_in_memory().expect("open history");
    let first = payload(scoped_usage());
    store
        .record_fetch(&first, SnapshotTrigger::Manual, Some("first"), None)
        .expect("record first account");

    let mut second = first.clone();
    second.account = Some("personal".to_string());
    second.usage.scoped[0].window.used_percent = 25.0;
    second.usage.provider_cost = complete_usage().provider_cost;
    let second_id = store
        .record_fetch(&second, SnapshotTrigger::Manual, Some("second"), None)
        .expect("record second account");

    let mut renamed = first;
    renamed.account = Some("renamed-work".to_string());
    renamed.usage.updated_at += Duration::minutes(1);
    renamed.usage.scoped[0].window.used_percent = 85.0;
    let renamed_id = store
        .record_fetch(&renamed, SnapshotTrigger::Periodic, Some("first"), None)
        .expect("record renamed first account");

    let summaries = store.get_account_summaries().unwrap();
    assert_eq!(summaries.len(), 2);
    let work = summaries
        .iter()
        .find(|summary| summary.label.as_deref() == Some("renamed-work"))
        .expect("renamed work summary");
    let personal = summaries
        .iter()
        .find(|summary| summary.label.as_deref() == Some("personal"))
        .expect("personal summary");
    assert_eq!(work.latest.id, renamed_id);
    assert_eq!(personal.latest.id, second_id);
    assert_ne!(work.latest.account_id, personal.latest.account_id);
    assert_same_usage(&work.usage, &renamed.usage);
    assert_same_usage(&personal.usage, &second.usage);
    assert!(work.usage_complete && personal.usage_complete);

    let selected = store
        .get_snapshots_for_account(
            &Provider::Claude,
            Some("renamed-work"),
            observed_at() - Duration::hours(1),
            observed_at() + Duration::hours(1),
        )
        .unwrap();
    assert_eq!(selected.len(), 2);
    assert!(selected.iter().all(|row| row.id != second_id));
}

#[test]
fn normalized_only_insert_is_honestly_marked_partial() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("history.sqlite");
    let store = HistoryStore::open(&path).unwrap();
    let connection = Connection::open(&path).unwrap();
    let db = MultiAccountDb::new(&connection);
    let account = Account::new("claude", "legacy@example.com");
    db.insert_account(&account).unwrap();
    let indexed = NewUsageSnapshot::new("claude")
        .with_account(&account.id)
        .with_primary(60.0, Some(180), Some(observed_at()))
        .with_identity(Some("legacy@example.com"), Some("Legacy team"));
    let id = db.insert_snapshot(&indexed).unwrap();

    let stored = store.get_usage_snapshot(id).unwrap().unwrap();
    assert!(!stored.complete);
    assert_eq!(stored.usage.updated_at, indexed.fetched_at);
    let primary = stored.usage.primary.unwrap();
    assert_eq!(primary.window_minutes, Some(180));
    assert_eq!(primary.resets_at, Some(observed_at()));
    assert!(primary.reset_description.is_none());
    assert_eq!(stored.usage.scoped, Vec::<ScopedWindow>::new());
    assert!(stored.usage.provider_cost.is_none());
    assert!(stored.usage.identity.unwrap().login_method.is_none());
    let summaries = store.get_account_summaries().unwrap();
    assert!(!summaries[0].usage_complete);
}

fn create_version_three_database(path: &Path) -> i64 {
    let connection = Connection::open(path).expect("open schema-3 fixture");
    for sql in [
        include_str!("../migrations/001_usage_snapshots.sql"),
        include_str!("../migrations/002_daily_aggregates.sql"),
        include_str!("../migrations/003_multi_account.sql"),
    ] {
        connection.execute_batch(sql).expect("apply old migration");
    }
    connection
        .execute_batch(
            "CREATE TABLE schema_migrations (
                version INTEGER PRIMARY KEY,
                applied_at TEXT DEFAULT (datetime('now'))
             );
             INSERT INTO schema_migrations (version) VALUES (1), (2), (3);",
        )
        .expect("record old schema versions");
    connection
        .execute(
            "INSERT INTO usage_snapshots (
                provider, fetched_at, source, primary_used_pct,
                primary_window_minutes, primary_resets_at, account_email, account_org
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                "claude",
                observed_at().to_rfc3339(),
                "oauth",
                75.0,
                180,
                (observed_at() + Duration::hours(1)).to_rfc3339(),
                "legacy@example.com",
                "Legacy organization",
            ],
        )
        .expect("insert legacy snapshot");
    connection.last_insert_rowid()
}

#[test]
fn schema_three_read_only_fallback_and_migration_preserve_existing_history() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("legacy.sqlite");
    let legacy_id = create_version_three_database(&path);
    let before = std::fs::read(&path).unwrap();
    {
        let connection =
            Connection::open_with_flags(&path, OpenFlags::SQLITE_OPEN_READ_ONLY).unwrap();
        let db = MultiAccountDb::new(&connection);
        let stored = db.get_usage_snapshot(legacy_id).unwrap().unwrap();
        assert!(!stored.complete);
        assert_eq!(stored.usage.updated_at, observed_at());
        assert_eq!(
            stored.usage.primary.unwrap().resets_at,
            Some(observed_at() + Duration::hours(1))
        );
        assert_eq!(
            stored
                .usage
                .identity
                .unwrap()
                .account_organization
                .as_deref(),
            Some("Legacy organization")
        );
        assert!(db.get_usage_snapshot(-1).unwrap().is_none());
        let version: i32 = connection
            .query_row("SELECT MAX(version) FROM schema_migrations", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(version, 3);
    }
    assert_eq!(std::fs::read(&path).unwrap(), before);

    let new_id = {
        let store = HistoryStore::open(&path).expect("migrate existing database");
        assert_eq!(
            store.count_rows("schema_migrations").unwrap(),
            current_history_version()
        );
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 1);
        let legacy = store.get_usage_snapshot(legacy_id).unwrap().unwrap();
        assert!(!legacy.complete);
        assert_eq!(legacy.usage.scoped, Vec::<ScopedWindow>::new());
        store
            .record_snapshot(&complete_usage(), &Provider::Claude)
            .expect("record after migration")
    };
    let store = HistoryStore::open(&path).expect("reopen migrated database");
    assert_eq!(
        store.count_rows("schema_migrations").unwrap(),
        current_history_version()
    );
    assert_eq!(store.count_rows("usage_snapshots").unwrap(), 2);
    assert!(
        !store
            .get_usage_snapshot(legacy_id)
            .unwrap()
            .unwrap()
            .complete
    );
    let complete = store.get_usage_snapshot(new_id).unwrap().unwrap();
    assert!(complete.complete);
    assert_same_usage(&complete.usage, &complete_usage());
}

#[test]
fn corrupt_or_unsupported_documents_error_instead_of_falling_back() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("history.sqlite");
    let store = HistoryStore::open(&path).unwrap();
    let fetched = payload(scoped_usage());
    let id = store
        .record_fetch(&fetched, SnapshotTrigger::Manual, Some("account"), None)
        .unwrap();
    let connection = Connection::open(&path).unwrap();
    let valid = serde_json::json!({"version": 1, "usage": fetched.usage});
    let mut future = valid.clone();
    future["version"] = serde_json::json!(99);
    let mut invalid_type = valid.clone();
    invalid_type["usage"]["scoped"][0]["window"]["usedPercent"] = serde_json::json!("invalid");
    let mut invalid_time = valid.clone();
    invalid_time["usage"]["updatedAt"] = serde_json::json!("not a timestamp");
    let mut inconsistent_time = valid.clone();
    inconsistent_time["usage"]["updatedAt"] = serde_json::json!("2020-01-01T00:00:00Z");

    for document in [
        "{broken".to_string(),
        "null".to_string(),
        future.to_string(),
        invalid_type.to_string(),
        invalid_time.to_string(),
        inconsistent_time.to_string(),
    ] {
        connection
            .execute(
                "UPDATE usage_snapshots SET usage_json = ?1 WHERE id = ?2",
                params![document, id],
            )
            .unwrap();
        assert!(store.get_usage_snapshot(id).is_err());
        assert!(
            MultiAccountDb::new(&connection)
                .get_usage_snapshot(id)
                .is_err()
        );
        assert!(store.get_account_summaries().is_err());
    }

    connection
        .execute(
            "UPDATE usage_snapshots SET usage_json = ?1 WHERE id = ?2",
            params![valid.to_string(), id],
        )
        .unwrap();
    assert!(store.get_usage_snapshot(id).unwrap().unwrap().complete);
}

#[test]
fn malformed_legacy_timestamps_are_errors() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("legacy.sqlite");
    let id = create_version_three_database(&path);
    let connection = Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE usage_snapshots SET fetched_at = 'not-a-time' WHERE id = ?1",
            [id],
        )
        .unwrap();
    assert!(
        MultiAccountDb::new(&connection)
            .get_usage_snapshot(id)
            .is_err()
    );
    connection
        .execute(
            "UPDATE usage_snapshots
             SET fetched_at = ?1, primary_resets_at = 'invalid-reset' WHERE id = ?2",
            params![observed_at().to_rfc3339(), id],
        )
        .unwrap();
    assert!(
        MultiAccountDb::new(&connection)
            .get_usage_snapshot(id)
            .is_err()
    );
}

#[test]
fn non_finite_observations_are_rejected_without_leaving_accounts_or_snapshots() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("history.sqlite");
    let store = HistoryStore::open(&path).unwrap();
    let connection = Connection::open(&path).unwrap();
    for field in 0..6 {
        let mut usage = complete_usage();
        match field {
            0 => usage.primary.as_mut().unwrap().used_percent = f64::NAN,
            1 => usage.secondary.as_mut().unwrap().used_percent = f64::INFINITY,
            2 => usage.tertiary.as_mut().unwrap().used_percent = f64::NEG_INFINITY,
            3 => usage.scoped[0].window.used_percent = f64::NAN,
            4 => usage.provider_cost.as_mut().unwrap().used = f64::INFINITY,
            5 => usage.provider_cost.as_mut().unwrap().limit = f64::NAN,
            _ => unreachable!(),
        }
        assert!(store.record_snapshot(&usage, &Provider::Claude).is_err());
        assert!(
            store
                .record_fetch(
                    &payload(usage),
                    SnapshotTrigger::Manual,
                    Some("invalid-account"),
                    None,
                )
                .is_err()
        );
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 0);
        let accounts: i64 = connection
            .query_row("SELECT COUNT(*) FROM accounts", [], |row| row.get(0))
            .unwrap();
        assert_eq!(accounts, 0);
    }

    let valid = payload(complete_usage());
    store
        .record_fetch(&valid, SnapshotTrigger::Manual, Some("work"), None)
        .unwrap();
    let mut invalid = valid.clone();
    invalid.account = Some("invalid-renamed-label".to_string());
    invalid.usage.scoped[0].window.used_percent = f64::INFINITY;
    assert!(
        store
            .record_fetch(&invalid, SnapshotTrigger::Manual, Some("work"), None)
            .is_err()
    );
    let summaries = store.get_account_summaries().unwrap();
    assert_eq!(summaries.len(), 1);
    assert_eq!(summaries[0].label.as_deref(), Some("work"));
    assert_same_usage(&summaries[0].usage, &valid.usage);
    assert_eq!(store.count_rows("usage_snapshots").unwrap(), 1);
}

#[test]
fn complete_insert_derives_indexed_fields_from_the_supplied_observation() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("history.sqlite");
    let _store = HistoryStore::open(&path).unwrap();
    let connection = Connection::open(&path).unwrap();
    let db = MultiAccountDb::new(&connection);
    let account = Account::new("claude", "stable-account-key");
    db.insert_account(&account).unwrap();
    let indexed = NewUsageSnapshot::new("claude")
        .with_account(&account.id)
        .with_primary(99.0, Some(5), None)
        .with_identity(Some("outdated@example.com"), Some("Outdated organization"));
    let usage = scoped_usage();
    let id = db.insert_snapshot_with_usage(&indexed, &usage).unwrap();
    let row = db.get_latest_snapshot(&account.id).unwrap().unwrap();
    assert_eq!(row.id, id);
    assert_eq!(row.fetched_at, usage.updated_at);
    assert!(row.primary_used_pct.is_none());
    assert_eq!(row.account_email.as_deref(), Some("same@example.com"));
    assert_eq!(row.account_org.as_deref(), Some("Research"));
    let stored = db.get_usage_snapshot(id).unwrap().unwrap();
    assert!(stored.complete);
    assert_same_usage(&stored.usage, &usage);
}

#[test]
fn usage_document_excludes_credentials_and_unrelated_payload_metadata() {
    let directory = TempDir::new().unwrap();
    let path = directory.path().join("history.sqlite");
    let store = HistoryStore::open(&path).unwrap();
    let mut fetched = payload(complete_usage());
    fetched.auth_warning = Some("private-auth-warning-fixture".to_string());
    fetched.antigravity_plan_info = Some(serde_json::json!({
        "access_token": "private-token-fixture"
    }));
    let id = store
        .record_fetch(
            &fetched,
            SnapshotTrigger::Manual,
            Some("registry-token-identifier"),
            None,
        )
        .unwrap();
    let connection = Connection::open(&path).unwrap();
    connection
        .execute(
            "UPDATE accounts SET credential_hash = ?1, metadata = ?2",
            params!["private-credential-hash", "private-registry-metadata"],
        )
        .unwrap();
    let json: String = connection
        .query_row(
            "SELECT usage_json FROM usage_snapshots WHERE id = ?1",
            [id],
            |row| row.get(0),
        )
        .unwrap();
    for secret in [
        "private-auth-warning-fixture",
        "private-token-fixture",
        "private-credential-hash",
        "private-registry-metadata",
        "registry-token-identifier",
    ] {
        assert!(!json.contains(secret));
    }
    let document: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(document.as_object().unwrap().len(), 2);
    assert_eq!(document["version"], 1);
    assert_eq!(
        document["usage"],
        serde_json::to_value(&fetched.usage).unwrap()
    );
}
