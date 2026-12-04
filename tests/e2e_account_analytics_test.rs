//! Fleet reports exercise real history, account namespaces and the CLI boundary.

use std::path::PathBuf;
use std::process::{Command, Output};

use caut::core::models::{RateWindow, ScopedWindow};
use caut::storage::{Account, HistoryStore, MultiAccountDb, SnapshotTrigger};
use caut::test_utils::make_test_provider_payload;
use chrono::{DateTime, Duration, Utc};
use rusqlite::{Connection, params};
use serde_json::{Value, json};
use tempfile::TempDir;

struct Home {
    root: TempDir,
    now: DateTime<Utc>,
}

impl Home {
    fn new() -> Self {
        Self {
            root: tempfile::tempdir().unwrap(),
            now: Utc::now(),
        }
    }

    fn history(&self) -> PathBuf {
        self.root.path().join("data/usage-history.sqlite")
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .args(["accounts", "analytics"])
            .args(args)
            .env_clear()
            .env("HOME", self.root.path())
            .env("PATH", self.root.path().join("bin"))
            .env("CAUT_CONFIG", self.root.path().join("config.toml"))
            .env("CAUT_CONFIG_DIR", self.root.path().join("config"))
            .env("CAUT_DATA_DIR", self.root.path().join("data"))
            .env("CAUT_CACHE_DIR", self.root.path().join("cache"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let mut args = args.to_vec();
        args.push("--json");
        let output = self.command(&args);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn window(&self, used_percent: f64) -> RateWindow {
        RateWindow {
            used_percent,
            window_minutes: Some(300),
            resets_at: Some(self.now + Duration::hours(5)),
            reset_description: None,
        }
    }

    fn record(
        &self,
        provider: &str,
        token: &str,
        label: &str,
        minutes_ago: i64,
        used: f64,
        edit: impl FnOnce(&mut caut::core::models::ProviderPayload),
    ) -> String {
        let store = HistoryStore::open(&self.history()).unwrap();
        let mut payload = make_test_provider_payload(provider, "oauth");
        payload.account = Some(label.into());
        payload.usage.updated_at = self.now - Duration::minutes(minutes_ago);
        payload.usage.primary = Some(self.window(used));
        payload.usage.secondary = None;
        payload.usage.tertiary = None;
        payload.usage.scoped.clear();
        payload.usage.provider_cost = None;
        payload.usage.ordinary_usage_allowed = None;
        edit(&mut payload);
        store
            .record_fetch(&payload, SnapshotTrigger::Periodic, Some(token), None)
            .unwrap();
        Connection::open(self.history())
            .unwrap()
            .query_row(
                "SELECT id FROM accounts WHERE provider=?1 AND email=?2",
                params![provider, format!("token:{token}")],
                |row| row.get(0),
            )
            .unwrap()
    }

    fn token_event(&self, provider: &str, from: Option<&str>, to: Option<&str>, status: &str) {
        Connection::open(self.history()).unwrap().execute("INSERT INTO token_account_switch_log (timestamp,provider,from_account_id,to_account_id,to_label,origin,operation,trigger_type,status) VALUES (?1,?2,?3,?4,'shared','cli','use','manual',?5)", params![(self.now - Duration::seconds(10)).to_rfc3339(), provider, from, to, status]).unwrap();
    }
}

fn account<'a>(report: &'a Value, id: &str) -> &'a Value {
    report["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|account| account["accountId"] == id)
        .unwrap()
}

#[test]
fn comparable_consumption_and_audit_outcomes_remain_account_scoped() {
    let home = Home::new();
    let first = home.record("claude", "private-first", "shared", 40, 10.0, |_| {});
    home.record("claude", "private-first", "shared", 30, 20.0, |_| {});
    home.record("claude", "private-first", "shared", 20, 30.0, |_| {});
    home.record("claude", "private-first", "shared", 1, 40.0, |_| {});
    let second = home.record("claude", "private-second", "shared", 1, 80.0, |_| {});
    home.token_event(
        "claude",
        Some("private-first"),
        Some("private-second"),
        "succeeded",
    );
    home.token_event(
        "claude",
        Some("private-first"),
        Some("private-second"),
        "failed",
    );
    home.token_event(
        "claude",
        Some("private-first"),
        Some("private-second"),
        "pending",
    );
    // A matching display label never supplies a missing identity mapping.
    home.token_event("claude", None, Some("unobserved-token"), "succeeded");
    let connection = Connection::open(home.history()).unwrap();
    connection.execute("INSERT INTO switch_log(timestamp,provider,from_account_id,to_account_id,trigger_type,success) VALUES (?1,'claude',?2,?3,'observed',1)", params![(home.now - Duration::seconds(15)).to_rfc3339(), first, second]).unwrap();
    let before = std::fs::read(home.history()).unwrap();
    let report = home.json(&["--provider", "claude"]);
    assert_eq!(report["command"], "accounts analytics");
    let first = account(&report, &first);
    assert_eq!(first["cohorts"][0]["observedConsumptionPoints"], 30.0);
    assert_eq!(first["cohorts"][0]["observedIntervalSeconds"], 2340);
    assert_eq!(first["cohorts"][0]["comparableIntervals"], 3);
    assert_eq!(first["observationStatus"], "observed");
    let second = account(&report, &second);
    assert_eq!(
        second["switches"]["cautDefaultIn"],
        json!({"succeeded":1,"failed":1,"pending":1})
    );
    assert_eq!(second["switches"]["nativeLoginIn"]["succeeded"], 1);
    assert_eq!(report["switches"]["unattributedEvents"], 1);
    assert_eq!(report["recommendations"].as_array().unwrap().len(), 1);
    assert_eq!(
        report["recommendations"][0]["accountId"],
        first["accountId"]
    );
    assert_eq!(
        report["recommendations"][0]["tightestRemainingPercent"],
        60.0
    );
    assert_eq!(report["recommendations"][0]["requiresLiveValidation"], true);
    assert!(!report.to_string().contains("private-first"));
    assert!(!report.to_string().contains("unobserved-token"));
    assert_eq!(std::fs::read(home.history()).unwrap(), before);
    for format in ["human", "md"] {
        let output = home.command(&["--format", format]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("Account fleet analytics"));
        assert!(text.contains("Verify live quotas before switching"));
        assert!(text.contains("1 succeeded, 1 failed, 1 pending"));
    }
}

#[test]
fn stale_expired_blocked_incomplete_and_deactivated_accounts_cannot_be_recommended() {
    let home = Home::new();
    let fresh = home.record("claude", "fresh", "fresh", 1, 30.0, |_| {});
    let stale = home.record("claude", "stale", "stale", 8 * 24 * 60, 0.0, |_| {});
    let expired = home.record("claude", "expired", "expired", 1, 0.0, |payload| {
        payload.usage.primary.as_mut().unwrap().resets_at = Some(home.now - Duration::seconds(10));
    });
    let blocked = home.record("claude", "blocked", "blocked", 1, 0.0, |payload| {
        payload.usage.ordinary_usage_allowed = Some(false);
    });
    let other = home.record("claude", "other", "other", 1, 0.0, |payload| {
        payload.usage.secondary = Some(home.window(100.0));
    });
    let legacy = home.record("claude", "legacy", "legacy", 1, 0.0, |_| {});
    let inactive = home.record("claude", "inactive", "inactive", 1, 0.0, |_| {});
    let future = home.record("claude", "future", "future", -5, 0.0, |_| {});
    let connection = Connection::open(home.history()).unwrap();
    connection
        .execute(
            "UPDATE usage_snapshots SET usage_json=NULL WHERE account_id=?1",
            [&legacy],
        )
        .unwrap();
    MultiAccountDb::new(&connection)
        .deactivate_account(&inactive)
        .unwrap();
    let never = Account::new("claude", "never@example.com");
    MultiAccountDb::new(&connection)
        .insert_account(&never)
        .unwrap();
    let report = home.json(&["--provider", "claude"]);
    assert_eq!(report["recommendations"].as_array().unwrap().len(), 1);
    assert_eq!(report["recommendations"][0]["accountId"], fresh);
    assert_eq!(
        account(&report, &stale)["observationStatus"],
        "observationDormant"
    );
    assert_eq!(
        account(&report, &never.id)["observationStatus"],
        "neverObserved"
    );
    for (id, reason) in [
        (expired, "missingOrExpiredQuota"),
        (blocked, "ordinaryUsageBlocked"),
        (other, "insufficientHeadroom"),
        (legacy, "incompleteLegacyObservation"),
        (inactive, "accountDeactivated"),
        (future, "future"),
    ] {
        assert_eq!(
            account(&report, &id)["latest"]["recommendationReason"],
            reason
        );
    }
}

#[test]
fn source_kind_duration_reset_gap_and_missing_quota_boundaries_break_consumption() {
    let home = Home::new();
    let id = home.record("claude", "one", "one", 180, 5.0, |_| {});
    home.record("claude", "one", "one", 170, 15.0, |_| {});
    home.record("claude", "one", "one", 160, 35.0, |payload| {
        payload.usage.primary.as_mut().unwrap().resets_at = Some(home.now + Duration::hours(6));
    });
    home.record("claude", "one", "one", 150, 45.0, |payload| {
        payload.usage.primary.as_mut().unwrap().resets_at = Some(home.now + Duration::hours(6));
    });
    home.record("claude", "one", "one", 140, 0.0, |payload| {
        payload.usage.primary = None;
    });
    home.record("claude", "one", "one", 130, 75.0, |_| {});
    home.record("claude", "one", "one", 120, 20.0, |payload| {
        payload.source = "api".into();
    });
    home.record("claude", "one", "one", 110, 30.0, |payload| {
        payload.source = "api".into();
    });
    home.record("claude", "one", "one", 100, 50.0, |payload| {
        payload.usage.primary.as_mut().unwrap().window_minutes = Some(60);
    });
    home.record("claude", "one", "one", 1, 90.0, |_| {});
    // The latest ID wins for an equivalent timestamp rather than adding a
    // second zero-duration sample or counting an additional interval.
    home.record("claude", "one", "one", 1, 80.0, |_| {});
    let report = home.json(&["--account", &id]);
    let account = account(&report, &id);
    assert_eq!(account["cohorts"].as_array().unwrap().len(), 3);
    assert_eq!(account["duplicateObservations"], 1);
    assert_eq!(account["unavailableObservations"], 1);
    let cohorts = account["cohorts"].as_array().unwrap();
    let oauth = cohorts
        .iter()
        .find(|row| row["source"] == "oauth" && row["windowMinutes"] == 300)
        .unwrap();
    assert_eq!(oauth["observedConsumptionPoints"], 20.0);
    assert_eq!(oauth["comparableIntervals"], 2);
    let api = cohorts.iter().find(|row| row["source"] == "api").unwrap();
    assert_eq!(api["observedConsumptionPoints"], 10.0);
    let duration = cohorts
        .iter()
        .find(|row| row["windowMinutes"] == 60)
        .unwrap();
    assert_eq!(duration["comparableIntervals"], 0);
}

#[test]
fn scopes_filters_and_invalid_arguments_preserve_read_only_semantics() {
    let home = Home::new();
    let empty = home.json(&[]);
    assert_eq!(empty["accounts"], json!([]));
    assert!(!home.history().exists());
    for args in [
        vec!["--provider", "bad"],
        vec!["--days", "0"],
        vec!["--scope", " "],
        vec!["--min-remaining", "NaN"],
        vec!["--min-remaining", "101"],
        vec!["--max-gap-minutes", "0"],
        vec!["--since", "tomorrow"],
        vec!["--since", "2026-02-02", "--until", "2026-01-01"],
        vec!["--days", "5", "--since", "2026-01-01"],
        vec!["--window", "primary", "--scope", "model"],
    ] {
        assert!(!home.command(&args).status.success(), "{args:?}");
    }
    assert!(!home.history().exists());
    let mut id = String::new();
    for (minutes, used) in [(20, 10.0), (10, 20.0), (1, 30.0)] {
        id = home.record("gemini", "gemini", "work", minutes, used, |payload| {
            payload.usage.scoped = vec![ScopedWindow {
                label: "model".into(),
                kind: Some("requests".into()),
                severity: None,
                is_active: true,
                window: home.window(used),
            }];
        });
    }
    home.record("codex", "codex", "work", 1, 70.0, |_| {});
    assert!(!home.command(&["--account", "work"]).status.success());
    let default = home.json(&["--provider", "gemini"]);
    assert!(
        default["accounts"][0]["reason"]
            .as_str()
            .unwrap()
            .contains("--scope")
    );
    assert_eq!(default["recommendations"], json!([]));
    let since = (home.now - Duration::minutes(15)).to_rfc3339();
    let report = home.json(&[
        "--provider",
        "gemini",
        "--account",
        "work",
        "--scope",
        "model",
        "--since",
        &since,
    ]);
    assert_eq!(report["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(account(&report, &id)["cohorts"][0]["kind"], "requests");
    assert_eq!(
        account(&report, &id)["cohorts"][0]["observedConsumptionPoints"],
        10.0
    );
    assert_eq!(account(&report, &id)["observations"], 2);
    assert!(report["window"].is_null());
    assert_eq!(report["scope"], "model");
}

#[test]
fn detailed_history_caps_are_explicit_and_selected_account_audits_filter_before_limits() {
    let home = Home::new();
    let id = home.record("claude", "bounded", "bounded", 1, 10.0, |_| {});
    let connection = Connection::open(home.history()).unwrap();
    let start = (home.now - Duration::seconds(20_000)).to_rfc3339();
    connection.execute("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<10001) INSERT INTO usage_snapshots(provider,fetched_at,source,primary_used_pct,primary_window_minutes,account_id) SELECT 'claude',strftime('%Y-%m-%dT%H:%M:%fZ',?1,'+' || x || ' seconds'),'api',10,300,?2 FROM n", params![start, id]).unwrap();
    // Unrelated newer audit traffic must not obscure the selected account.
    connection.execute("WITH RECURSIVE n(x) AS (VALUES(1) UNION ALL SELECT x+1 FROM n WHERE x<10010) INSERT INTO token_account_switch_log(timestamp,provider,to_account_id,origin,operation,trigger_type,status) SELECT ?1,'claude','other','cli','use','manual','succeeded' FROM n", [(home.now - Duration::seconds(5)).to_rfc3339()]).unwrap();
    home.token_event("claude", None, Some("bounded"), "pending");
    let report = home.json(&["--account", &id]);
    assert_eq!(account(&report, &id)["observationsTruncated"], true);
    assert_eq!(report["maxObservationsPerAccount"], 10_000);
    assert_eq!(
        account(&report, &id)["switches"]["cautDefaultIn"]["pending"],
        1
    );
    assert_eq!(report["switches"]["eventsTruncated"], false);
    let all = home.json(&[]);
    assert_eq!(all["switches"]["eventsTruncated"], true);
}

#[test]
fn canonical_token_namespaces_and_provider_boundaries_control_audit_attribution() {
    let home = Home::new();
    let selected = home.record("claude", "same-token-id", "shared", 1, 20.0, |_| {});
    let other_provider = home.record("codex", "same-token-id", "shared", 1, 20.0, |_| {});
    let connection = Connection::open(home.history()).unwrap();
    let db = MultiAccountDb::new(&connection);
    let mut native = Account::new("claude", "identity:[\"native@example.com\",null]");
    native.label = Some("shared".into());
    native.metadata =
        Some(json!({"tokenAccountId":"same-token-id", "email":"native@example.com"}).to_string());
    db.insert_account(&native).unwrap();
    let mut inconsistent = Account::new("claude", "token:actual-token-id");
    inconsistent.metadata = Some(json!({"tokenAccountId":"different-token-id"}).to_string());
    db.insert_account(&inconsistent).unwrap();
    home.token_event("claude", None, Some("same-token-id"), "succeeded");
    home.token_event("codex", None, Some("same-token-id"), "failed");
    home.token_event("claude", None, Some("different-token-id"), "pending");
    let report = home.json(&[]);
    assert_eq!(
        account(&report, &selected)["switches"]["cautDefaultIn"]["succeeded"],
        1
    );
    assert_eq!(
        account(&report, &other_provider)["switches"]["cautDefaultIn"]["failed"],
        1
    );
    assert_eq!(
        account(&report, &native.id)["switches"]["cautDefaultIn"],
        json!({"succeeded":0,"failed":0,"pending":0})
    );
    assert_eq!(
        account(&report, &inconsistent.id)["switches"]["cautDefaultIn"]["pending"],
        0
    );
    assert_eq!(report["switches"]["unattributedEvents"], 1);
    let filtered = home.json(&["--account", &selected]);
    assert_eq!(
        filtered["switches"]["cautDefault"],
        json!({"succeeded":1,"failed":0,"pending":0})
    );
}
