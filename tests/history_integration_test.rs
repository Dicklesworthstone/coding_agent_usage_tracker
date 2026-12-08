//! Comprehensive integration tests for the History subsystem.
//!
//! Tests the full history workflow including:
//! - Schema and migrations
//! - Storage layer operations
//! - Time range queries
//! - Data retention and pruning
//! - Performance benchmarks
//! - Concurrent access patterns
#![allow(clippy::cast_precision_loss)]

use std::sync::Arc;
use std::thread;
use std::time::Instant;

use chrono::{Duration, Utc};
use tempfile::TempDir;

use caut::core::models::{
    CreditsSnapshot, ProviderIdentity, ProviderPayload, RateWindow, UsageSnapshot,
};
use caut::core::provider::Provider;
use caut::storage::history::{HistoryStore, RetentionPolicy, StatsPeriod};
use caut::storage::{MultiAccountDb, SnapshotTrigger};

mod common;

// =============================================================================
// Test Helpers
// =============================================================================

/// Create a test snapshot with given parameters.
fn make_snapshot(at: chrono::DateTime<Utc>, primary_pct: f64) -> UsageSnapshot {
    UsageSnapshot {
        ordinary_usage_allowed: None,
        primary: Some(RateWindow {
            used_percent: primary_pct,
            window_minutes: Some(180),
            resets_at: Some(at + Duration::minutes(30)),
            reset_description: Some("resets in 30m".to_string()),
        }),
        secondary: None,
        tertiary: None,
        scoped: Vec::new(),
        balances: Vec::new(),
        provider_cost: None,
        updated_at: at,
        identity: Some(ProviderIdentity {
            account_email: Some("test@example.com".to_string()),
            account_organization: Some("Test Org".to_string()),
            login_method: Some("oauth".to_string()),
        }),
    }
}

/// Create a snapshot with secondary and tertiary windows.
fn make_full_snapshot(
    at: chrono::DateTime<Utc>,
    primary_pct: f64,
    secondary_pct: f64,
    tertiary_pct: f64,
) -> UsageSnapshot {
    UsageSnapshot {
        ordinary_usage_allowed: None,
        primary: Some(RateWindow {
            used_percent: primary_pct,
            window_minutes: Some(180),
            resets_at: Some(at + Duration::minutes(30)),
            reset_description: Some("resets in 30m".to_string()),
        }),
        secondary: Some(RateWindow {
            used_percent: secondary_pct,
            window_minutes: Some(10080),
            resets_at: Some(at + Duration::days(7)),
            reset_description: Some("resets in 7d".to_string()),
        }),
        tertiary: Some(RateWindow {
            used_percent: tertiary_pct,
            window_minutes: Some(10080),
            resets_at: Some(at + Duration::days(7)),
            reset_description: Some("Opus tier".to_string()),
        }),
        scoped: Vec::new(),
        balances: Vec::new(),
        provider_cost: None,
        updated_at: at,
        identity: Some(ProviderIdentity {
            account_email: Some("claude@example.com".to_string()),
            account_organization: Some("Anthropic".to_string()),
            login_method: Some("oauth".to_string()),
        }),
    }
}

/// Open a temporary history store for testing.
fn open_temp_store() -> (HistoryStore, TempDir) {
    let temp = TempDir::new().expect("create temp dir");
    let db_path = temp.path().join("test-history.sqlite");
    let store = HistoryStore::open(&db_path).expect("open store");
    (store, temp)
}

fn make_payload(account: Option<&str>, at: chrono::DateTime<Utc>, used: f64) -> ProviderPayload {
    ProviderPayload {
        provider: "codex".to_string(),
        account: account.map(String::from),
        version: None,
        source: "oauth".to_string(),
        observation_scope: None,
        selected_account_id: None,
        cache: None,
        forecasts: None,
        status: None,
        usage: make_full_snapshot(at, used, 25.0, 30.0),
        credits: Some(CreditsSnapshot {
            remaining: 12.5,
            events: Vec::new(),
            updated_at: at,
        }),
        antigravity_plan_info: None,
        openai_dashboard: None,
        auth_warning: None,
    }
}

#[test]
fn payload_history_preserves_account_and_fetch_metadata() {
    let (store, temp) = open_temp_store();
    let now = Utc::now();
    let payload = make_payload(Some("work"), now, 42.0);
    let id = store
        .record_fetch(
            &payload,
            SnapshotTrigger::Switch,
            Some("token-id-work"),
            Some(125),
        )
        .expect("record payload");

    let conn = rusqlite::Connection::open(temp.path().join("test-history.sqlite")).unwrap();
    let db = MultiAccountDb::new(&conn);
    let accounts = db.list_accounts(Some("codex")).unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].label.as_deref(), Some("work"));
    assert_eq!(accounts[0].last_seen_at, Some(now));
    let snapshot = db.get_latest_snapshot(&accounts[0].id).unwrap().unwrap();
    assert_eq!(snapshot.id, id);
    assert_eq!(snapshot.trigger_type, SnapshotTrigger::Switch);
    assert_eq!(snapshot.source, "oauth");
    assert_eq!(snapshot.fetched_at, now);
    assert_eq!(snapshot.primary_used_pct, Some(42.0));
    assert_eq!(snapshot.secondary_used_pct, Some(25.0));
    assert_eq!(snapshot.tertiary_used_pct, Some(30.0));
    assert_eq!(snapshot.credits_remaining, Some(12.5));
    assert_eq!(snapshot.fetch_duration_ms, Some(125));
    assert_eq!(
        snapshot.account_email.as_deref(),
        Some("claude@example.com")
    );
    assert_eq!(snapshot.account_org.as_deref(), Some("Anthropic"));
    assert_eq!(
        snapshot.primary_resets_at,
        payload.usage.primary.unwrap().resets_at
    );
}

#[test]
fn token_account_history_survives_renames_and_does_not_merge_same_email() {
    let (store, _temp) = open_temp_store();
    let now = Utc::now();
    let first = make_payload(Some("work"), now - Duration::minutes(10), 20.0);
    let second = make_payload(Some("personal"), now - Duration::minutes(5), 80.0);
    store
        .record_fetch(&first, SnapshotTrigger::Manual, Some("work-id"), None)
        .unwrap();
    store
        .record_fetch(&second, SnapshotTrigger::Manual, Some("personal-id"), None)
        .unwrap();
    let renamed = make_payload(Some("renamed-work"), now, 30.0);
    store
        .record_fetch(&renamed, SnapshotTrigger::Periodic, Some("work-id"), None)
        .unwrap();

    let work = store
        .get_snapshots_for_account(
            &Provider::Codex,
            Some("renamed-work"),
            now - Duration::hours(1),
            now,
        )
        .unwrap();
    assert_eq!(
        work.iter().map(|s| s.primary_used_pct).collect::<Vec<_>>(),
        [Some(30.0), Some(20.0)]
    );
    let personal = store
        .get_snapshots_for_account(
            &Provider::Codex,
            Some("personal"),
            now - Duration::hours(1),
            now,
        )
        .unwrap();
    assert_eq!(personal.len(), 1);
    assert_eq!(personal[0].primary_used_pct, Some(80.0));
    assert!(
        store
            .get_snapshots_for_account(
                &Provider::Codex,
                Some("missing"),
                now - Duration::hours(1),
                now,
            )
            .unwrap()
            .is_empty()
    );
}

#[test]
fn token_accounts_without_provider_identity_remain_separate() {
    let (store, _temp) = open_temp_store();
    let now = Utc::now();
    for (label, id, used) in [("first", "id-1", 10.0), ("second", "id-2", 90.0)] {
        let mut payload = make_payload(Some(label), now, used);
        payload.usage.identity = None;
        store
            .record_fetch(&payload, SnapshotTrigger::Manual, Some(id), None)
            .unwrap();
    }
    let first = store
        .get_snapshots_for_account(
            &Provider::Codex,
            Some("first"),
            now - Duration::hours(1),
            now,
        )
        .unwrap();
    assert_eq!(first.len(), 1);
    assert_eq!(first[0].primary_used_pct, Some(10.0));
    assert!(first[0].account_email.is_none());
    let summaries = store.get_account_summaries().unwrap();
    assert_eq!(summaries.len(), 2);
    assert!(
        summaries
            .iter()
            .any(|summary| summary.label.as_deref() == Some("first"))
    );
    assert!(
        summaries
            .iter()
            .any(|summary| summary.label.as_deref() == Some("second"))
    );
    let json = serde_json::to_value(&summaries).unwrap();
    assert!(json[0].get("account_id").is_some());
    assert!(json[0].get("provider").is_some());
    assert!(json[0].get("credential_hash").is_none());
    assert!(json[0].get("email").is_none());
    assert!(
        json[0].get("latest").is_none(),
        "snapshot fields are flattened"
    );
}

#[test]
fn anonymous_and_legacy_history_queries_never_expand_to_other_accounts() {
    let (store, _temp) = open_temp_store();
    let now = Utc::now();
    let mut anonymous = make_payload(None, now, 1.0);
    anonymous.usage.identity = None;
    store
        .record_payload(&anonymous, SnapshotTrigger::Manual)
        .unwrap();
    let known = make_payload(Some("known"), now, 90.0);
    store
        .record_payload(&known, SnapshotTrigger::Manual)
        .unwrap();
    store
        .record_snapshot(&make_snapshot(now, 35.0), &Provider::Codex)
        .unwrap();

    let results = store
        .get_snapshots_for_account(&Provider::Codex, None, now - Duration::hours(1), now)
        .unwrap();
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].primary_used_pct, Some(1.0));
    let legacy = store
        .get_snapshots_for_account(
            &Provider::Codex,
            Some("test@example.com"),
            now - Duration::hours(1),
            now,
        )
        .unwrap();
    assert_eq!(legacy.len(), 1);
    assert_eq!(legacy[0].primary_used_pct, Some(35.0));
    assert!(
        store
            .get_snapshots_for_account(
                &Provider::Codex,
                Some("other@example.com"),
                now - Duration::hours(1),
                now,
            )
            .unwrap()
            .is_empty()
    );
}

#[test]
fn duplicate_account_labels_fail_closed_and_organizations_stay_separate() {
    let (store, temp) = open_temp_store();
    let now = Utc::now();
    let first = make_payload(Some("shared@example.com"), now, 15.0);
    let mut second = first.clone();
    second.usage.identity.as_mut().unwrap().account_organization = Some("Other Org".into());
    store
        .record_payload(&first, SnapshotTrigger::Manual)
        .unwrap();
    store
        .record_payload(&second, SnapshotTrigger::Manual)
        .unwrap();
    let conn = rusqlite::Connection::open(temp.path().join("test-history.sqlite")).unwrap();
    let db = MultiAccountDb::new(&conn);
    let accounts = db.list_accounts(Some("codex")).unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(
        store
            .get_snapshots_for_account(
                &Provider::Codex,
                Some("shared@example.com"),
                now - Duration::hours(1),
                now,
            )
            .is_err()
    );
    for account in accounts {
        assert_eq!(
            store
                .get_snapshots_for_account(
                    &Provider::Codex,
                    Some(&account.id),
                    now - Duration::hours(1),
                    now,
                )
                .unwrap()
                .len(),
            1
        );
    }
}

#[test]
fn legacy_history_does_not_combine_organizations_with_the_same_email() {
    let (store, _temp) = open_temp_store();
    let now = Utc::now();
    let first = make_snapshot(now, 10.0);
    let mut second = first.clone();
    second.identity.as_mut().unwrap().account_organization = Some("Other Org".into());
    store.record_snapshot(&first, &Provider::Codex).unwrap();
    store.record_snapshot(&second, &Provider::Codex).unwrap();
    assert!(
        store
            .get_snapshots_for_account(
                &Provider::Codex,
                Some("test@example.com"),
                now - Duration::hours(1),
                now,
            )
            .is_err()
    );
}

#[test]
fn payload_provider_names_are_canonicalized_for_history() {
    let (store, _temp) = open_temp_store();
    let now = Utc::now();
    let mut payload = make_payload(Some("work"), now, 45.0);
    payload.provider = "CODEX".into();
    store
        .record_payload(&payload, SnapshotTrigger::Manual)
        .unwrap();
    let history = store
        .get_snapshots_for_account(
            &Provider::Codex,
            Some("work"),
            now - Duration::hours(1),
            now,
        )
        .unwrap();
    assert_eq!(history.len(), 1);
    assert_eq!(history[0].provider, Provider::Codex);
}

#[test]
fn failed_snapshot_rolls_back_account_creation_and_label_updates() {
    let (store, temp) = open_temp_store();
    let now = Utc::now();
    let first = make_payload(Some("original"), now, 10.0);
    store
        .record_fetch(&first, SnapshotTrigger::Manual, Some("existing"), None)
        .unwrap();
    let conn = rusqlite::Connection::open(temp.path().join("test-history.sqlite")).unwrap();
    conn.execute_batch(
        "CREATE TRIGGER reject_snapshot BEFORE INSERT ON usage_snapshots
         BEGIN SELECT RAISE(ABORT, 'injected storage failure'); END;",
    )
    .unwrap();
    let changed = make_payload(Some("renamed"), now, 20.0);
    assert!(
        store
            .record_fetch(&changed, SnapshotTrigger::Switch, Some("existing"), None)
            .is_err()
    );
    assert!(
        store
            .record_fetch(&changed, SnapshotTrigger::Switch, Some("new"), None)
            .is_err()
    );
    let accounts = MultiAccountDb::new(&conn)
        .list_accounts(Some("codex"))
        .unwrap();
    assert_eq!(accounts.len(), 1);
    assert_eq!(accounts[0].label.as_deref(), Some("original"));
    assert_eq!(store.count_rows("usage_snapshots").unwrap(), 1);
}

#[test]
fn account_summaries_keep_inactive_logins_and_exclude_anonymous_rows() {
    let (store, _temp) = open_temp_store();
    let now = Utc::now();
    let old = make_payload(Some("old-login"), now - Duration::hours(1), 60.0);
    store
        .record_fetch(&old, SnapshotTrigger::Switch, Some("old"), None)
        .unwrap();
    let current = make_payload(Some("current-login"), now, 20.0);
    store
        .record_fetch(&current, SnapshotTrigger::Switch, Some("current"), None)
        .unwrap();
    let mut anonymous = make_payload(None, now, 99.0);
    anonymous.usage.identity = None;
    store
        .record_payload(&anonymous, SnapshotTrigger::Periodic)
        .unwrap();
    let mut updated = old;
    updated.usage.updated_at = now;
    updated.usage.primary.as_mut().unwrap().used_percent = 65.0;
    store
        .record_fetch(&updated, SnapshotTrigger::Periodic, Some("old"), None)
        .unwrap();
    // Providers can reuse their timestamp across multiple observations;
    // the latest insertion must win even when fetched_at is identical.
    updated.usage.primary.as_mut().unwrap().used_percent = 70.0;
    store
        .record_fetch(&updated, SnapshotTrigger::Periodic, Some("old"), None)
        .unwrap();
    let summaries = store.get_account_summaries().unwrap();
    assert_eq!(summaries.len(), 2);
    assert!(summaries.iter().all(|s| s.latest.account_id.is_some()));
    assert!(
        summaries
            .iter()
            .any(|s| s.latest.primary_used_pct == Some(70.0))
    );
    assert!(
        summaries
            .iter()
            .any(|s| s.latest.primary_used_pct == Some(20.0))
    );
}

// =============================================================================
// Schema and Migration Tests
// =============================================================================

#[test]
fn test_fresh_database_creation() {
    let (store, _temp) = open_temp_store();

    // Verify tables exist by counting rows
    let snapshot_count = store
        .count_rows("usage_snapshots")
        .expect("count snapshots");
    let agg_count = store
        .count_rows("daily_aggregates")
        .expect("count aggregates");

    assert_eq!(snapshot_count, 0);
    assert_eq!(agg_count, 0);
}

#[test]
fn test_in_memory_database() {
    let store = HistoryStore::open_in_memory().expect("open in-memory");

    let now = Utc::now();
    let snapshot = make_snapshot(now, 50.0);

    let id = store
        .record_snapshot(&snapshot, &Provider::Claude)
        .expect("record");
    assert!(id > 0);

    let results = store
        .get_snapshots(
            &Provider::Claude,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("query");

    assert_eq!(results.len(), 1);
}

#[test]
fn test_migration_idempotence() {
    let temp = TempDir::new().expect("create temp dir");
    let db_path = temp.path().join("test.db");

    // Versions 9 and 10 add retained session receipts and their revision tokens.
    // Every reopen must preserve the full ordered ledger without rerunning it.
    for i in 0..3 {
        let _store = HistoryStore::open(&db_path).unwrap_or_else(|_| panic!("open {i}"));
        let connection = rusqlite::Connection::open_with_flags(
            &db_path,
            rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
        )
        .expect("open migration ledger");
        let mut statement = connection
            .prepare("SELECT version FROM schema_migrations ORDER BY version")
            .expect("read migration ledger");
        let versions = statement
            .query_map([], |row| row.get::<_, i64>(0))
            .expect("query migration versions")
            .collect::<rusqlite::Result<Vec<_>>>()
            .expect("decode migration versions");
        assert_eq!(
            versions,
            [1, 2, 3, 4, 5, 6, 7, 8, 9, 10],
            "The complete schema version 10 ledger must remain unchanged after run {i}"
        );
    }
}

#[test]
fn test_database_persists_across_reopens() {
    let temp = TempDir::new().expect("create temp dir");
    let db_path = temp.path().join("persist.db");
    let now = Utc::now();

    // First session: write data
    {
        let store = HistoryStore::open(&db_path).expect("open first");
        store
            .record_snapshot(&make_snapshot(now, 42.0), &Provider::Codex)
            .expect("record");
    }

    // Second session: read data
    {
        let store = HistoryStore::open(&db_path).expect("open second");
        let latest = store.get_latest_all().expect("get latest");

        assert_eq!(latest.len(), 1);
        assert_eq!(latest[&Provider::Codex].primary_used_pct, Some(42.0));
    }
}

// =============================================================================
// Storage Layer Tests
// =============================================================================

#[test]
fn test_record_and_retrieve_snapshot() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();
    let snapshot = make_snapshot(now, 45.0);

    let id = store
        .record_snapshot(&snapshot, &Provider::Claude)
        .expect("record");
    assert!(id > 0);

    let results = store
        .get_snapshots(
            &Provider::Claude,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("query");

    assert_eq!(results.len(), 1);
    let stored = &results[0];
    assert_eq!(stored.provider, Provider::Claude);
    assert!((stored.primary_used_pct.unwrap() - 45.0).abs() < f64::EPSILON);
    assert_eq!(stored.account_email.as_deref(), Some("test@example.com"));
}

#[test]
fn test_full_snapshot_all_tiers() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();
    let snapshot = make_full_snapshot(now, 30.0, 45.0, 60.0);

    store
        .record_snapshot(&snapshot, &Provider::Claude)
        .expect("record");

    let results = store
        .get_snapshots(
            &Provider::Claude,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("query");

    assert_eq!(results.len(), 1);
    let stored = &results[0];

    assert!((stored.primary_used_pct.unwrap() - 30.0).abs() < f64::EPSILON);
    assert!((stored.secondary_used_pct.unwrap() - 45.0).abs() < f64::EPSILON);
    assert!((stored.tertiary_used_pct.unwrap() - 60.0).abs() < f64::EPSILON);
}

#[test]
fn test_time_range_queries() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert snapshots at different times
    for i in 0..10 {
        let time = now - Duration::hours(i);
        let pct = (i * 10) as f64;
        store
            .record_snapshot(&make_snapshot(time, pct), &Provider::Claude)
            .expect("record");
    }

    // Query last 5 hours
    let results = store
        .get_snapshots(&Provider::Claude, now - Duration::hours(5), now)
        .expect("query 5h");

    // Should get snapshots at hours 0,1,2,3,4,5 = 6 snapshots
    assert_eq!(results.len(), 6);

    // Query last 2 hours
    let results = store
        .get_snapshots(&Provider::Claude, now - Duration::hours(2), now)
        .expect("query 2h");

    assert_eq!(results.len(), 3);
}

#[test]
fn test_time_range_invalid_order() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Start > end should error
    let result = store.get_snapshots(&Provider::Claude, now, now - Duration::hours(1));

    assert!(result.is_err());
}

#[test]
fn test_multiple_providers_isolation() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    store
        .record_snapshot(&make_snapshot(now, 30.0), &Provider::Claude)
        .expect("record claude");
    store
        .record_snapshot(&make_snapshot(now, 50.0), &Provider::Codex)
        .expect("record codex");
    store
        .record_snapshot(&make_snapshot(now, 70.0), &Provider::Gemini)
        .expect("record gemini");

    let all = store.get_latest_all().expect("latest all");
    assert_eq!(all.len(), 3);
    assert!((all[&Provider::Claude].primary_used_pct.unwrap() - 30.0).abs() < f64::EPSILON);
    assert!((all[&Provider::Codex].primary_used_pct.unwrap() - 50.0).abs() < f64::EPSILON);
    assert!((all[&Provider::Gemini].primary_used_pct.unwrap() - 70.0).abs() < f64::EPSILON);

    // Query single provider
    let claude_only = store
        .get_snapshots(
            &Provider::Claude,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("claude only");
    assert_eq!(claude_only.len(), 1);
    assert_eq!(claude_only[0].provider, Provider::Claude);
}

#[test]
fn test_latest_snapshot_per_provider() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert older then newer for same provider
    store
        .record_snapshot(
            &make_snapshot(now - Duration::minutes(10), 10.0),
            &Provider::Codex,
        )
        .expect("record old");
    store
        .record_snapshot(&make_snapshot(now, 20.0), &Provider::Codex)
        .expect("record new");

    let latest = store.get_latest_all().expect("latest");
    assert_eq!(latest.len(), 1);
    // Should get the newest one
    assert!((latest[&Provider::Codex].primary_used_pct.unwrap() - 20.0).abs() < f64::EPSILON);
}

// =============================================================================
// Velocity Computation Tests
// =============================================================================

#[test]
fn test_velocity_computation() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Both observations belong to the same quota cycle: 20 pct over 2 hours.
    let resets_at = now + Duration::minutes(30);
    for (at, used_percent) in [(now - Duration::hours(2), 10.0), (now, 30.0)] {
        let mut snapshot = make_snapshot(at, used_percent);
        snapshot.primary.as_mut().expect("primary window").resets_at = Some(resets_at);
        store
            .record_snapshot(&snapshot, &Provider::Codex)
            .expect("record same-cycle snapshot");
    }

    let velocity = store
        .get_velocity(&Provider::Codex, Duration::hours(3))
        .expect("velocity")
        .expect("some velocity");

    // 20 pct over 2 hours = 10 pct/hour
    assert!((velocity - 10.0).abs() < 0.1);
}

#[test]
fn test_velocity_insufficient_data() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Only one snapshot
    store
        .record_snapshot(&make_snapshot(now, 50.0), &Provider::Claude)
        .expect("record");

    let velocity = store
        .get_velocity(&Provider::Claude, Duration::hours(1))
        .expect("velocity");

    assert!(velocity.is_none());
}

#[test]
fn test_velocity_no_data() {
    let store = HistoryStore::open_in_memory().expect("open store");

    let velocity = store
        .get_velocity(&Provider::Claude, Duration::hours(1))
        .expect("velocity");

    assert!(velocity.is_none());
}

#[test]
fn test_velocity_negative_window() {
    let store = HistoryStore::open_in_memory().expect("open store");

    let result = store.get_velocity(&Provider::Claude, Duration::zero());
    assert!(result.is_err());

    let result = store.get_velocity(&Provider::Claude, Duration::hours(-1));
    assert!(result.is_err());
}

// =============================================================================
// Statistics Tests
// =============================================================================

#[test]
fn test_stats_computation() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let observed_at = "2026-11-01T12:00:00Z".parse().expect("fixture timestamp");
    let period = StatsPeriod::Custom {
        from: observed_at - Duration::hours(1),
        to: observed_at + Duration::hours(1),
    };

    // Keep the arithmetic fixture inside its explicit range at every wall-clock
    // time, including the first UTC hour when "one hour ago" is yesterday.
    for pct in [10.0, 30.0, 50.0, 70.0, 90.0] {
        store
            .record_snapshot(&make_snapshot(observed_at, pct), &Provider::Claude)
            .expect("record");
    }

    let stats = store.get_stats(&Provider::Claude, &period).expect("stats");

    assert_eq!(stats.sample_count, 5);
    assert!((stats.average_primary_pct - 50.0).abs() < f64::EPSILON);
    assert!((stats.max_primary_pct - 90.0).abs() < f64::EPSILON);
    assert!((stats.min_primary_pct - 10.0).abs() < f64::EPSILON);
}

#[test]
fn test_stats_empty_period() {
    let store = HistoryStore::open_in_memory().expect("open store");

    let stats = store
        .get_stats(&Provider::Claude, &StatsPeriod::Yesterday)
        .expect("stats");

    assert_eq!(stats.sample_count, 0);
    assert!((stats.average_primary_pct - 0.0).abs() < f64::EPSILON);
}

#[test]
fn test_stats_last_7_days() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert data across multiple days
    for day in 0..7 {
        let time = now - Duration::days(day);
        let pct = ((day + 1) * 10) as f64;
        store
            .record_snapshot(&make_snapshot(time, pct), &Provider::Codex)
            .expect("record");
    }

    let stats = store
        .get_stats(&Provider::Codex, &StatsPeriod::Last7Days)
        .expect("stats");

    assert_eq!(stats.sample_count, 7);
}

// =============================================================================
// Retention Policy Tests
// =============================================================================

#[test]
fn test_retention_policy_validation() {
    // Valid policy
    let policy = RetentionPolicy::default();
    assert!(policy.validate().is_ok());

    // Invalid: detailed >= aggregate
    let bad_policy = RetentionPolicy::default()
        .with_detailed_days(365)
        .with_aggregate_days(30);
    assert!(bad_policy.validate().is_err());

    // Invalid: zero retention
    let bad_policy = RetentionPolicy::default().with_detailed_days(0);
    assert!(bad_policy.validate().is_err());

    // Invalid: zero max size
    let bad_policy = RetentionPolicy::default().with_max_size(0);
    assert!(bad_policy.validate().is_err());
}

#[test]
fn test_prune_aggregates_old_data() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert old snapshot (10 days old)
    let old_time = now - Duration::days(10);
    store
        .record_snapshot(&make_snapshot(old_time, 50.0), &Provider::Codex)
        .expect("record old");

    // Insert recent snapshot
    store
        .record_snapshot(
            &make_snapshot(now - Duration::days(1), 60.0),
            &Provider::Codex,
        )
        .expect("record recent");

    // Policy: keep detailed for 5 days
    let policy = RetentionPolicy::default().with_detailed_days(5);

    let result = store.prune(&policy, false).expect("prune");

    assert_eq!(result.detailed_deleted, 1);
    assert_eq!(result.aggregates_created, 1);
    assert!(!result.dry_run);

    // Verify detailed count
    let count = store.count_rows("usage_snapshots").expect("count");
    assert_eq!(count, 1); // Only recent one remains
}

#[test]
fn test_prune_dry_run() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert old snapshot
    store
        .record_snapshot(
            &make_snapshot(now - Duration::days(10), 50.0),
            &Provider::Claude,
        )
        .expect("record old");

    let policy = RetentionPolicy::default().with_detailed_days(5);

    // Dry run
    let result = store.prune(&policy, true).expect("dry run");

    assert!(result.dry_run);
    assert_eq!(result.detailed_deleted, 1); // Would delete 1

    // Verify nothing actually deleted
    let count = store.count_rows("usage_snapshots").expect("count");
    assert_eq!(count, 1);
}

#[test]
fn test_maybe_prune_interval() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let policy = RetentionPolicy::default()
        .with_detailed_days(5)
        .with_aggregate_days(10);

    // First prune should run
    let result1 = store.maybe_prune(&policy).expect("first");
    assert!(result1.is_some());

    // Immediate second should be skipped
    let result2 = store.maybe_prune(&policy).expect("second");
    assert!(result2.is_none());
}

#[test]
fn test_cleanup_old_data() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert old and new snapshots
    store
        .record_snapshot(
            &make_snapshot(now - Duration::days(100), 30.0),
            &Provider::Claude,
        )
        .expect("old");
    store
        .record_snapshot(
            &make_snapshot(now - Duration::days(50), 40.0),
            &Provider::Claude,
        )
        .expect("medium");
    store
        .record_snapshot(&make_snapshot(now, 50.0), &Provider::Claude)
        .expect("new");

    // Cleanup with 60 day retention
    let deleted = store.cleanup(60).expect("cleanup");

    // Should delete the 100-day-old one
    assert_eq!(deleted, 1);

    let count = store.count_rows("usage_snapshots").expect("count");
    assert_eq!(count, 2);
}

// =============================================================================
// Concurrent Access Tests
// =============================================================================

#[test]
fn test_concurrent_writes() {
    let temp = TempDir::new().expect("create temp dir");
    let db_path = temp.path().join("concurrent.db");
    let now = Utc::now();

    // Initialize database
    {
        let _ = HistoryStore::open(&db_path).expect("init");
    }

    let path = Arc::new(db_path);
    let mut handles = Vec::new();

    // Spawn multiple threads writing concurrently
    for i in 0..10 {
        let path = Arc::clone(&path);
        let handle = thread::spawn(move || {
            let store = HistoryStore::open(&path).expect("open");
            let snapshot = make_snapshot(now - Duration::minutes(i), (i * 10) as f64);
            store
                .record_snapshot(&snapshot, &Provider::Claude)
                .expect("record");
        });
        handles.push(handle);
    }

    // Wait for all threads
    for h in handles {
        h.join().expect("thread join");
    }

    // Verify all writes succeeded
    let store = HistoryStore::open(&path).expect("open final");
    let results = store
        .get_snapshots(
            &Provider::Claude,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("query");

    assert_eq!(results.len(), 10);
}

#[test]
fn test_concurrent_read_write() {
    let temp = TempDir::new().expect("create temp dir");
    let db_path = temp.path().join("rw.db");
    let now = Utc::now();

    // Initialize with some data
    {
        let store = HistoryStore::open(&db_path).expect("init");
        for i in 0..5 {
            store
                .record_snapshot(
                    &make_snapshot(now - Duration::hours(i), (i * 10) as f64),
                    &Provider::Claude,
                )
                .expect("seed");
        }
    }

    let path = Arc::new(db_path);
    let mut handles = Vec::new();

    // Writers
    for i in 0..5 {
        let path = Arc::clone(&path);
        let handle = thread::spawn(move || {
            let store = HistoryStore::open(&path).expect("open");
            let snapshot = make_snapshot(now, f64::from(50 + i * 5));
            store
                .record_snapshot(&snapshot, &Provider::Codex)
                .expect("write");
        });
        handles.push(handle);
    }

    // Readers
    for _ in 0..5 {
        let path = Arc::clone(&path);
        let handle = thread::spawn(move || {
            let store = HistoryStore::open(&path).expect("open");
            let _ = store.get_latest_all().expect("read");
        });
        handles.push(handle);
    }

    for h in handles {
        h.join().expect("join");
    }
}

// =============================================================================
// Performance Benchmark Tests
// =============================================================================

#[test]
fn bench_snapshot_insert_1000() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    let start = Instant::now();
    for i in 0..1000 {
        let snapshot = make_snapshot(now - Duration::minutes(i), (i % 100) as f64);
        store
            .record_snapshot(&snapshot, &Provider::Claude)
            .expect("record");
    }
    let elapsed = start.elapsed();

    // Should complete 1000 inserts in < 2 seconds
    assert!(
        elapsed.as_secs() < 2,
        "Too slow: {:?} for 1000 inserts ({:?}/insert)",
        elapsed,
        elapsed / 1000
    );

    println!(
        "Performance: 1000 inserts in {:?} ({:?}/insert)",
        elapsed,
        elapsed / 1000
    );
}

#[test]
fn bench_time_range_query_10k_rows() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert 10000 snapshots
    for i in 0..10000 {
        let snapshot = make_snapshot(now - Duration::minutes(i), (i % 100) as f64);
        store
            .record_snapshot(&snapshot, &Provider::Claude)
            .expect("record");
    }

    let start = Instant::now();
    let results = store
        .get_snapshots(&Provider::Claude, now - Duration::days(30), now)
        .expect("query");
    let elapsed = start.elapsed();

    assert!(!results.is_empty());

    // Query should be < 500ms even with 10k rows
    assert!(
        elapsed.as_millis() < 500,
        "Query too slow: {:?} for {} rows",
        elapsed,
        results.len()
    );

    println!("Performance: query {} rows in {:?}", results.len(), elapsed);
}

#[test]
fn bench_get_latest_all_100_providers() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert data for multiple providers
    let providers = [
        Provider::Claude,
        Provider::Codex,
        Provider::Gemini,
        Provider::Cursor,
        Provider::Copilot,
    ];

    for provider in &providers {
        for i in 0..100 {
            let snapshot = make_snapshot(now - Duration::minutes(i), (i % 100) as f64);
            store.record_snapshot(&snapshot, provider).expect("record");
        }
    }

    let start = Instant::now();
    let latest = store.get_latest_all().expect("latest");
    let elapsed = start.elapsed();

    assert_eq!(latest.len(), providers.len());

    // Should be fast
    assert!(
        elapsed.as_millis() < 100,
        "get_latest_all too slow: {elapsed:?}"
    );

    println!(
        "Performance: get_latest_all for {} providers in {:?}",
        providers.len(),
        elapsed
    );
}

#[test]
fn bench_velocity_computation() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert data points over 24 hours
    for i in 0..100 {
        let time = now - Duration::minutes(i * 15); // Every 15 minutes
        let pct = (i as f64).mul_add(0.5, 10.0); // Slowly increasing
        store
            .record_snapshot(&make_snapshot(time, pct), &Provider::Claude)
            .expect("record");
    }

    let start = Instant::now();
    for _ in 0..100 {
        let _ = store
            .get_velocity(&Provider::Claude, Duration::hours(6))
            .expect("velocity");
    }
    let elapsed = start.elapsed();

    // 100 velocity computations should be fast
    assert!(
        elapsed.as_millis() < 500,
        "Velocity computation too slow: {elapsed:?} for 100 calls"
    );

    println!("Performance: 100 velocity computations in {elapsed:?}");
}

#[test]
fn bench_prune_large_dataset() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert old data (to be pruned)
    for i in 0..1000 {
        let time = now - Duration::days(40) - Duration::minutes(i);
        store
            .record_snapshot(&make_snapshot(time, (i % 100) as f64), &Provider::Claude)
            .expect("record old");
    }

    // Insert recent data (to keep)
    for i in 0..100 {
        let time = now - Duration::hours(i);
        store
            .record_snapshot(&make_snapshot(time, (i % 100) as f64), &Provider::Claude)
            .expect("record recent");
    }

    let policy = RetentionPolicy::default().with_detailed_days(30);

    let start = Instant::now();
    let result = store.prune(&policy, false).expect("prune");
    let elapsed = start.elapsed();

    assert_eq!(result.detailed_deleted, 1000);
    assert!(result.aggregates_created > 0);

    // Prune should be fast
    assert!(elapsed.as_secs() < 5, "Prune too slow: {elapsed:?}");

    println!(
        "Performance: prune {} rows in {:?}",
        result.detailed_deleted, elapsed
    );
}

// =============================================================================
// Edge Case Tests
// =============================================================================

#[test]
fn test_snapshot_with_no_identity() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    let snapshot = UsageSnapshot {
        ordinary_usage_allowed: None,
        primary: Some(RateWindow {
            used_percent: 50.0,
            window_minutes: Some(180),
            resets_at: None,
            reset_description: None,
        }),
        secondary: None,
        tertiary: None,
        scoped: Vec::new(),
        balances: Vec::new(),
        provider_cost: None,
        updated_at: now,
        identity: None,
    };

    let id = store
        .record_snapshot(&snapshot, &Provider::Claude)
        .expect("record");
    assert!(id > 0);

    let results = store
        .get_snapshots(
            &Provider::Claude,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("query");

    assert_eq!(results.len(), 1);
    assert!(results[0].account_email.is_none());
}

#[test]
fn test_snapshot_with_no_rate_windows() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    let snapshot = UsageSnapshot {
        ordinary_usage_allowed: None,
        primary: None,
        secondary: None,
        tertiary: None,
        scoped: Vec::new(),
        balances: Vec::new(),
        provider_cost: None,
        updated_at: now,
        identity: Some(ProviderIdentity {
            account_email: Some("test@test.com".to_string()),
            account_organization: None,
            login_method: None,
        }),
    };

    let id = store
        .record_snapshot(&snapshot, &Provider::Claude)
        .expect("record");
    assert!(id > 0);

    let results = store
        .get_snapshots(
            &Provider::Claude,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("query");

    assert_eq!(results.len(), 1);
    assert!(results[0].primary_used_pct.is_none());
}

#[test]
fn test_empty_query_result() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    let results = store
        .get_snapshots(&Provider::Claude, now - Duration::hours(1), now)
        .expect("query");

    assert_eq!(results.len(), 0);
}

#[test]
fn test_query_wrong_provider() {
    let store = HistoryStore::open_in_memory().expect("open store");
    let now = Utc::now();

    // Insert for Claude
    store
        .record_snapshot(&make_snapshot(now, 50.0), &Provider::Claude)
        .expect("record");

    // Query for Codex
    let results = store
        .get_snapshots(
            &Provider::Codex,
            now - Duration::hours(1),
            now + Duration::hours(1),
        )
        .expect("query");

    assert_eq!(results.len(), 0);
}

#[test]
fn test_database_size_tracking() {
    let (store, _temp) = open_temp_store();
    let now = Utc::now();

    let initial_size = store.get_db_size().expect("initial size");
    assert!(initial_size > 0); // SQLite has overhead

    // Insert data
    for i in 0..100 {
        store
            .record_snapshot(
                &make_snapshot(now - Duration::minutes(i), (i % 100) as f64),
                &Provider::Claude,
            )
            .expect("record");
    }

    let new_size = store.get_db_size().expect("new size");
    assert!(new_size > initial_size);
}
