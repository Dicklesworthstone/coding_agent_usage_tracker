//! Automatic saved-token selection through actual admitted monitor refreshes.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::Stdio;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use caut::core::models::ProviderPayload;
use caut::core::provider::Provider;
use caut::storage::{HistoryStore, SnapshotTrigger, TokenAccount, TokenAccountStore};
use serde_json::{Value, json};
use tokio::process::{Child, Command};
use wiremock::matchers::{header, method, path};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

struct Fixture {
    home: tempfile::TempDir,
    server: MockServer,
    usage: [Arc<AtomicUsize>; 2],
    secondary: [Arc<AtomicUsize>; 2],
}

impl Fixture {
    async fn new() -> Self {
        Self::with_forecast_windows(false).await
    }

    async fn with_forecast_windows(forecasts: bool) -> Self {
        let home = tempfile::tempdir().unwrap();
        let server = MockServer::start().await;
        let usage = [
            Arc::new(AtomicUsize::new(95)),
            Arc::new(AtomicUsize::new(10)),
        ];
        let secondary = [
            Arc::new(AtomicUsize::new(10)),
            Arc::new(AtomicUsize::new(10)),
        ];
        let reset = chrono::Utc::now() + chrono::Duration::hours(3);
        for ((token, utilization), weekly) in ["private-first-token", "private-second-token"]
            .into_iter()
            .zip(&usage)
            .zip(&secondary)
        {
            let utilization = Arc::clone(utilization);
            let weekly = Arc::clone(weekly);
            Mock::given(method("GET"))
                .and(path("/api/monitor/usage/quota/limit"))
                .and(header("authorization", token))
                .respond_with(move |_: &Request| {
                    let mut limits = vec![json!({
                        "type": "TOKENS_LIMIT", "percentage": utilization.load(Ordering::SeqCst),
                    })];
                    if forecasts {
                        limits[0]["nextResetTime"] = json!(reset.timestamp_millis());
                        limits.push(json!({
                            "type": "TOKENS_LIMIT", "unit": 6, "number": 1,
                            "percentage": weekly.load(Ordering::SeqCst),
                            "nextResetTime": reset.timestamp_millis(),
                        }));
                    }
                    ResponseTemplate::new(200).set_body_json(json!({
                        "limits": limits,
                    }))
                })
                .mount(&server)
                .await;
        }
        TokenAccountStore::update(&home.path().join("token-accounts.json"), |store| {
            store.add(
                Provider::Zai,
                TokenAccount::new("first", "private-first-token"),
            )?;
            store.add(
                Provider::Zai,
                TokenAccount::new("second", "private-second-token"),
            )
        })
        .unwrap();
        let fixture = Self {
            home,
            server,
            usage,
            secondary,
        };
        fixture.configure(true);
        fixture
    }

    fn configure(&self, enabled: bool) {
        self.configure_forecast(enabled, None);
    }

    fn configure_forecast(&self, enabled: bool, minutes: Option<u32>) {
        let forecast = minutes.map_or_else(String::new, |minutes| {
            format!("forecast_minutes = {minutes}\n")
        });
        std::fs::write(
            self.home.path().join("config.toml"),
            format!(
                "[api.rate_limit]\nenabled = false\n\n[providers.zai]\napi_base = {:?}\n\n\
             [auto_switch.providers.zai]\nenabled = {enabled}\nthreshold_percent = 90\n\
             minimum_remaining_percent = 20\ncooldown_seconds = 600\nmax_switches_per_hour = 1\n{forecast}",
                self.server.uri(),
            ),
        )
        .unwrap();
    }

    /// Seed observed growth alongside stable replacement history through the
    /// public persistence path. The daemon must still collect, verify,
    /// forecast, switch and audit the real provider responses itself.
    async fn seed_forecast_history(&self, secondary: bool, replacement_history: bool) {
        let mut command = self.command();
        command.args(["usage", "--provider", "zai", "--json"]);
        if replacement_history {
            command.arg("--all-accounts");
        } else {
            command.args(["--account", "first"]);
        }
        let output = command.output().await.unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let response: Value = serde_json::from_slice(&output.stdout).unwrap();
        let payloads: Vec<ProviderPayload> =
            serde_json::from_value(response["data"].clone()).unwrap();
        let accounts =
            TokenAccountStore::load(&self.home.path().join("token-accounts.json")).unwrap();
        let history = HistoryStore::open(&self.history_path()).unwrap();
        for payload in payloads {
            let account = accounts
                .get_by_label(Provider::Zai, payload.account.as_deref().unwrap())
                .unwrap();
            for (age, increase) in [(120, 30.0), (60, 15.0)] {
                let mut earlier = payload.clone();
                earlier.usage.updated_at -= chrono::Duration::seconds(age);
                if account.label == "first" {
                    let window = if secondary {
                        earlier.usage.secondary.as_mut()
                    } else {
                        earlier.usage.primary.as_mut()
                    };
                    window.unwrap().used_percent -= increase;
                }
                history
                    .record_fetch(&earlier, SnapshotTrigger::Manual, Some(&account.id), None)
                    .unwrap();
            }
        }
    }

    fn command(&self) -> Command {
        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .env_clear()
            .env("HOME", self.home.path())
            .env("CAUT_CONFIG", self.home.path().join("config.toml"))
            .env("CAUT_CONFIG_DIR", self.home.path())
            .env("CAUT_DATA_DIR", self.home.path().join("data"))
            .env("CAUT_CACHE_DIR", self.home.path().join("cache"));
        command
    }

    fn history_path(&self) -> PathBuf {
        self.home.path().join("data/usage-history.sqlite")
    }

    fn daemon(&self) -> Child {
        self.daemon_with_interval("1")
    }

    fn daemon_with_interval(&self, interval: &str) -> Child {
        self.command()
            .args([
                "serve",
                "--provider",
                "zai",
                "--all-accounts",
                "--interval",
                interval,
                "--port",
                "0",
                "--pid-file",
            ])
            .arg(self.home.path().join("monitor.json"))
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap()
    }

    fn active(&self) -> String {
        TokenAccountStore::load(&self.home.path().join("token-accounts.json"))
            .unwrap()
            .get_active(Provider::Zai)
            .unwrap()
            .label
            .clone()
    }

    async fn wait_health(&self, matches: impl Fn(&Value) -> bool) -> Value {
        let client = reqwest::Client::new();
        tokio::time::timeout(Duration::from_secs(15), async {
            loop {
                if let Ok(bytes) = std::fs::read(self.home.path().join("monitor.json"))
                    && let Ok(info) = serde_json::from_slice::<Value>(&bytes)
                    && let Some(port) = info["port"].as_u64()
                    && let Ok(response) = client
                        .get(format!("http://127.0.0.1:{port}/health"))
                        .send()
                        .await
                    && let Ok(value) = response.json::<Value>().await
                    && matches(&value)
                {
                    return value;
                }
                tokio::time::sleep(Duration::from_millis(40)).await;
            }
        })
        .await
        .expect("monitor did not reach the expected automatic selection state")
    }

    fn audit_count(&self) -> i64 {
        rusqlite::Connection::open(self.history_path())
            .unwrap()
            .query_row("SELECT count(*) FROM token_account_switch_log", [], |row| {
                row.get(0)
            })
            .unwrap()
    }
}

async fn stop(mut child: Child) -> String {
    child.kill().await.unwrap();
    let output = child.wait_with_output().await.unwrap();
    String::from_utf8(output.stderr).unwrap()
}

#[tokio::test]
async fn automatic_selection_requires_opt_in_and_preserves_a_healthy_current_account() {
    let fixture = Fixture::new().await;
    fixture.configure(false);
    let daemon = fixture.daemon();
    let health = fixture
        .wait_health(|value| value["cachedProviders"] == 2)
        .await;
    assert_eq!(health["autoSwitch"], json!([]));
    assert_eq!(fixture.active(), "first");
    assert_eq!(fixture.audit_count(), 0);
    stop(daemon).await;

    fixture.configure(true);
    fixture.usage[0].store(50, Ordering::SeqCst);
    let daemon = fixture.daemon();
    fixture
        .wait_health(|value| value["autoSwitch"][0]["status"] == "healthy")
        .await;
    assert_eq!(fixture.active(), "first");
    assert_eq!(fixture.audit_count(), 0);
    stop(daemon).await;
}

#[tokio::test]
async fn daemon_automatically_selects_verified_headroom_and_keeps_limits_after_restart() {
    let fixture = Fixture::new().await;
    let daemon = fixture.daemon();
    let health = fixture
        .wait_health(|value| {
            !value["autoSwitch"].as_array().is_none_or(Vec::is_empty)
                && fixture.active() == "second"
        })
        .await;
    assert_eq!(fixture.audit_count(), 1);
    assert!(!health.to_string().contains("private-"));
    assert!(!stop(daemon).await.contains("private-"));
    let audit = fixture
        .command()
        .args(["switch", "log", "--json"])
        .output()
        .await
        .unwrap();
    assert!(audit.status.success());
    let audit: Value = serde_json::from_slice(&audit.stdout).unwrap();
    let event = &audit["events"][0];
    assert_eq!(event["operation"], "automatic_rotate");
    assert_eq!(event["origin"], "daemon");
    assert_eq!(event["trigger"], "threshold");
    assert_eq!(event["status"], "succeeded");
    assert_eq!(event["quota"]["fromUsedPercent"], 95.0);
    assert_eq!(event["quota"]["toRemainingPercent"], 90.0);
    assert!(!audit.to_string().contains("private-"));

    fixture.usage[0].store(10, Ordering::SeqCst);
    fixture.usage[1].store(95, Ordering::SeqCst);
    let daemon = fixture.daemon();
    fixture
        .wait_health(|value| {
            value["autoSwitch"][0]["message"]
                .as_str()
                .is_some_and(|text| text.contains("cooldown"))
        })
        .await;
    assert_eq!(fixture.active(), "second");
    assert_eq!(fixture.audit_count(), 1);
    stop(daemon).await;

    let previous = (chrono::Utc::now() - chrono::Duration::minutes(20)).to_rfc3339();
    rusqlite::Connection::open(fixture.history_path())
        .unwrap()
        .execute(
            "UPDATE token_account_switch_log SET timestamp=?1,completed_at=?1",
            [previous],
        )
        .unwrap();
    let daemon = fixture.daemon();
    fixture
        .wait_health(|value| {
            value["autoSwitch"][0]["message"]
                .as_str()
                .is_some_and(|text| text.contains("per hour"))
        })
        .await;
    assert_eq!(fixture.active(), "second");
    assert_eq!(fixture.audit_count(), 1);
    stop(daemon).await;
}

#[tokio::test]
async fn automatic_selection_defers_contended_writer_without_hanging_monitor_health() {
    let fixture = Fixture::new().await;
    let lock = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(false)
        .open(fixture.home.path().join("token-accounts.json.lock"))
        .unwrap();
    fs2::FileExt::lock_exclusive(&lock).unwrap();
    let daemon = fixture.daemon();
    fixture
        .wait_health(|value| {
            value["autoSwitch"][0]["message"]
                .as_str()
                .is_some_and(|text| text.contains("writer is busy"))
        })
        .await;
    assert_eq!(fixture.active(), "first");
    assert_eq!(fixture.audit_count(), 0);
    fs2::FileExt::unlock(&lock).unwrap();
    fixture.wait_health(|_| fixture.active() == "second").await;
    assert_eq!(fixture.audit_count(), 1);
    stop(daemon).await;
}

#[tokio::test]
async fn failed_sibling_and_provider_retry_after_cannot_authorize_extra_requests_or_switches() {
    let fixture = Fixture::new().await;
    Mock::given(method("GET"))
        .and(path("/api/monitor/usage/quota/limit"))
        .and(header("authorization", "private-rate-limited-token"))
        .respond_with(ResponseTemplate::new(429).insert_header("retry-after", "60"))
        .mount(&fixture.server)
        .await;
    TokenAccountStore::update(&fixture.home.path().join("token-accounts.json"), |store| {
        store.add(
            Provider::Zai,
            TokenAccount::new("limited", "private-rate-limited-token"),
        )
    })
    .unwrap();
    let daemon = fixture.daemon();
    let health = fixture
        .wait_health(|value| {
            value["autoSwitch"][0]["message"]
                .as_str()
                .is_some_and(|text| text.contains("failed accounts"))
        })
        .await;
    assert!(!health.to_string().contains("private-"));
    // A received 429 can stop a sibling that is still queued. Only requests
    // already dispatched may complete; another refresh must not bypass the
    // provider-wide cooldown regardless of their initial completion order.
    let requests = fixture.server.received_requests().await.unwrap();
    assert!((1..=3).contains(&requests.len()));
    assert_eq!(
        requests
            .iter()
            .filter(|request| {
                request
                    .headers
                    .get("authorization")
                    .is_some_and(|value| value == "private-rate-limited-token")
            })
            .count(),
        1
    );
    tokio::time::sleep(Duration::from_millis(1200)).await;
    assert_eq!(
        fixture.server.received_requests().await.unwrap().len(),
        requests.len()
    );
    assert_eq!(fixture.active(), "first");
    assert_eq!(fixture.audit_count(), 0);
    stop(daemon).await;
}

#[tokio::test]
async fn pending_audit_stops_automatic_selection_and_opt_in_requires_all_accounts() {
    let fixture = Fixture::new().await;
    let rejected = fixture
        .command()
        .args(["serve", "--provider", "zai", "--port", "0"])
        .output()
        .await
        .unwrap();
    assert!(!rejected.status.success());
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--all-accounts"));
    assert!(fixture.server.received_requests().await.unwrap().is_empty());
    HistoryStore::open(&fixture.history_path()).unwrap();
    rusqlite::Connection::open(fixture.history_path()).unwrap().execute(
        "INSERT INTO token_account_switch_log (timestamp,provider,origin,operation,trigger_type,status)
         VALUES (?1,'zai','daemon','automatic_rotate','threshold','pending')",
        [chrono::Utc::now().to_rfc3339()],
    ).unwrap();
    let daemon = fixture.daemon();
    fixture
        .wait_health(|value| {
            value["autoSwitch"][0]["message"]
                .as_str()
                .is_some_and(|text| text.contains("unfinished"))
        })
        .await;
    assert_eq!(fixture.active(), "first");
    assert_eq!(fixture.audit_count(), 1);
    stop(daemon).await;
}

#[tokio::test]
async fn shared_watch_poller_rotates_and_records_the_watch_origin() {
    let fixture = Fixture::new().await;
    let child = fixture
        .command()
        .args([
            "usage",
            "--watch",
            "--all-accounts",
            "--provider",
            "zai",
            "--interval",
            "1",
            "--json",
        ])
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            if fixture.active() == "second"
                && rusqlite::Connection::open(fixture.history_path())
                    .unwrap()
                    .query_row(
                        "SELECT count(*) FROM token_account_switch_log WHERE status='succeeded'",
                        [],
                        |row| row.get::<_, i64>(0),
                    )
                    .unwrap()
                    == 1
            {
                break;
            }
            tokio::time::sleep(Duration::from_millis(40)).await;
        }
    })
    .await
    .unwrap();
    assert!(!stop(child).await.contains("private-"));
    let origin: String = rusqlite::Connection::open(fixture.history_path())
        .unwrap()
        .query_row(
            "SELECT origin FROM token_account_switch_log WHERE status='succeeded'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(origin, "watch");
    assert_eq!(fixture.audit_count(), 1);
}

#[tokio::test]
async fn forecast_rotation_is_opt_in_and_audits_measured_exhaustion_before_the_threshold() {
    let fixture = Fixture::with_forecast_windows(true).await;
    fixture.usage[0].store(50, Ordering::SeqCst);
    fixture.seed_forecast_history(false, true).await;

    // The same measured trend does not authorize a forecast switch by default.
    let daemon = fixture.daemon_with_interval("60");
    fixture
        .wait_health(|value| value["autoSwitch"][0]["status"] == "healthy")
        .await;
    assert_eq!(fixture.active(), "first");
    assert_eq!(fixture.audit_count(), 0);
    stop(daemon).await;

    fixture.configure_forecast(true, Some(10));
    let daemon = fixture.daemon_with_interval("60");
    fixture
        .wait_health(|value| value["autoSwitch"][0]["status"] == "switched")
        .await;
    assert_eq!(fixture.active(), "second");
    assert_eq!(fixture.audit_count(), 1);
    assert!(!stop(daemon).await.contains("private-"));

    let output = fixture
        .command()
        .args(["switch", "log", "--json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let audit: Value = serde_json::from_slice(&output.stdout).unwrap();
    let event = &audit["events"][0];
    assert_eq!(event["status"], "succeeded");
    assert_eq!(event["trigger"], "forecast");
    assert_eq!(event["quota"]["fromUsedPercent"], 50.0);
    let evidence = &event["quota"]["forecast"];
    assert_eq!(evidence["quota"], "primary");
    assert_eq!(evidence["horizonMinutes"], 10);
    let exhausted =
        chrono::DateTime::parse_from_rfc3339(evidence["predictedExhaustionAt"].as_str().unwrap())
            .unwrap();
    let observed =
        chrono::DateTime::parse_from_rfc3339(evidence["observedAt"].as_str().unwrap()).unwrap();
    let reset =
        chrono::DateTime::parse_from_rfc3339(evidence["resetsAt"].as_str().unwrap()).unwrap();
    assert!(observed < exhausted && exhausted < reset);
    assert!(exhausted - observed < chrono::Duration::minutes(10));
    assert!(!audit.to_string().contains("private-"));
}

#[tokio::test]
async fn forecast_rotation_checks_the_secondary_allowance_and_requires_replacement_history() {
    let fixture = Fixture::with_forecast_windows(true).await;
    fixture.usage[0].store(10, Ordering::SeqCst);
    fixture.secondary[0].store(50, Ordering::SeqCst);
    fixture.configure_forecast(true, Some(10));
    fixture.seed_forecast_history(true, false).await;

    // A fresh spare account with no measured trend cannot justify a
    // forecast-driven rotation, even though its percentage has ample headroom.
    let daemon = fixture.daemon_with_interval("60");
    fixture
        .wait_health(|value| value["autoSwitch"][0]["status"] == "blocked")
        .await;
    assert_eq!(fixture.active(), "first");
    assert_eq!(fixture.audit_count(), 0);
    stop(daemon).await;

    fixture.seed_forecast_history(true, true).await;
    let daemon = fixture.daemon_with_interval("60");
    fixture
        .wait_health(|value| value["autoSwitch"][0]["status"] == "switched")
        .await;
    assert_eq!(fixture.active(), "second");
    assert_eq!(fixture.audit_count(), 1);
    stop(daemon).await;
    let output = fixture
        .command()
        .args(["switch", "log", "--json"])
        .output()
        .await
        .unwrap();
    assert!(output.status.success());
    let audit: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(audit["events"][0]["trigger"], "forecast");
    assert_eq!(
        audit["events"][0]["quota"]["forecast"]["quota"],
        "secondary"
    );
    assert_eq!(audit["events"][0]["quota"]["forecast"]["usedPercent"], 50.0);
}
