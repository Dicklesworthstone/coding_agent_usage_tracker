//! Budget checks through the CLI with isolated configuration and real JSONL logs.

use std::fs;
use std::path::PathBuf;
use std::process::{Command, Output};

use chrono::Utc;
use serde_json::Value;
use tempfile::TempDir;

struct BudgetHome {
    root: TempDir,
}

impl BudgetHome {
    fn new() -> Self {
        Self {
            root: TempDir::new().unwrap(),
        }
    }

    fn config(&self) -> PathBuf {
        self.root.path().join("budgets.toml")
    }

    fn log(&self) -> PathBuf {
        self.root.path().join("claude/projects/work/session.jsonl")
    }

    fn gemini_log(&self) -> PathBuf {
        self.root
            .path()
            .join(".gemini/tmp/work/chats/session-budget.jsonl")
    }

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .arg("budget")
            .arg("--config")
            .arg(self.config())
            .env("CAUT_CONFIG_DIR", self.root.path())
            .env_remove("CAUT_PRICING_PATH")
            .env("CAUT_DATA_DIR", self.root.path().join("data"))
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("CODEX_HOME", self.root.path().join("codex"))
            .env("GEMINI_CLI_HOME", self.root.path())
            .env_remove("SANDBOX")
            .env("NO_COLOR", "1")
            .args(arguments)
            .output()
            .unwrap()
    }

    fn local_json(&self, arguments: &[&str]) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_caut"))
            .args(arguments)
            .arg("--json")
            .env("CAUT_CONFIG_DIR", self.root.path())
            .env("CAUT_DATA_DIR", self.root.path().join("data"))
            .env("CAUT_CACHE_DIR", self.root.path().join("cache"))
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("CODEX_HOME", self.root.path().join("codex"))
            .env("GEMINI_CLI_HOME", self.root.path())
            .env_remove("CAUT_PRICING_PATH")
            .env_remove("SANDBOX")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{arguments:?}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        json(&output)
    }

    fn mcp_budget(&self, provider: Option<&str>, configured_path: bool) -> Value {
        use std::io::Write as _;
        use std::process::Stdio;

        let mut command = Command::new(env!("CARGO_BIN_EXE_caut"));
        command
            .arg("mcp")
            .env("CAUT_CONFIG_DIR", self.root.path())
            .env("CAUT_DATA_DIR", self.root.path().join("data"))
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("CODEX_HOME", self.root.path().join("codex"))
            .env("GEMINI_CLI_HOME", self.root.path())
            .env_remove("SANDBOX")
            .env_remove("CAUT_BUDGETS")
            .env_remove("CAUT_PRICING_PATH")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        if configured_path {
            command
                .env("CAUT_CONFIG_DIR", self.root.path().join("other-config"))
                .env("CAUT_BUDGETS", self.config());
        }
        let mut child = command.spawn().unwrap();
        let arguments = provider.map_or_else(
            || serde_json::json!({}),
            |name| serde_json::json!({ "provider": name }),
        );
        let request = serde_json::json!({
            "jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": { "name": "caut_budget", "arguments": arguments }
        });
        let batch = serde_json::json!([
            {"jsonrpc": "2.0", "id": 0, "method": "tools/list"}, request
        ]);
        writeln!(child.stdin.take().unwrap(), "{batch}").unwrap();
        let output = child.wait_with_output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let batch = json(&output);
        let messages = batch.as_array().unwrap();
        let definitions = &messages.iter().find(|r| r["id"] == 0).unwrap()["result"]["tools"];
        let tool = definitions
            .as_array()
            .unwrap()
            .iter()
            .find(|t| t["name"] == "caut_budget")
            .unwrap();
        let response = &messages.iter().find(|r| r["id"] == 1).unwrap()["result"];
        assert_eq!(response["isError"], false, "{response}");
        let report = &response["structuredContent"];
        let schema = jsonschema::validator_for(&tool["outputSchema"]).unwrap();
        assert!(schema.is_valid(report));
        if !report["providers"][0]["budgets"]
            .as_array()
            .unwrap()
            .is_empty()
        {
            let mut invalid = report.clone();
            invalid["providers"][0]["budgets"][0]["spentUsd"] = serde_json::json!("unknown");
            assert!(!schema.is_valid(&invalid));
            if report["providers"][0]["budgets"][0]["forecast"].is_object() {
                let mut invalid = report.clone();
                invalid["providers"][0]["budgets"][0]["forecast"]["averageUsdPerHour"] =
                    serde_json::json!("unknown");
                assert!(!schema.is_valid(&invalid));
                let mut invalid = report.clone();
                invalid["providers"][0]["budgets"][0]["forecast"]["method"] =
                    serde_json::json!("statisticalTrend");
                assert!(!schema.is_valid(&invalid));
            }
        }
        if report["providers"][0].get("quotaBudgets").is_some() {
            let mut invalid = report.clone();
            invalid["providers"][0]["quotaBudgets"][0] = serde_json::json!(42);
            assert!(!schema.is_valid(&invalid));
        }
        if report.get("aggregate").is_some() {
            let mut invalid = report.clone();
            invalid["aggregate"]["budgets"][0]["spentUsd"] = serde_json::json!("unknown");
            assert!(!schema.is_valid(&invalid));
        }
        report.clone()
    }

    fn write_codex_response(&self) {
        let path = self.root.path().join("codex/sessions/session.jsonl");
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let at = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .to_rfc3339();
        let records = [
            serde_json::json!({
                "timestamp": at, "type": "session_meta",
                "payload": { "id": "budget-session", "cwd": "/project" }
            }),
            serde_json::json!({
                "timestamp": at, "type": "turn_context",
                "payload": { "model": "gpt-4o" }
            }),
            serde_json::json!({
                "timestamp": at, "type": "event_msg",
                "payload": { "type": "token_count", "info": {
                    "total_token_usage": { "input_tokens": 1000, "output_tokens": 0 },
                    "last_token_usage": { "input_tokens": 1000, "output_tokens": 0 }
                }}
            }),
        ];
        let contents = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(path, contents).unwrap();
    }

    fn write_gemini_responses(&self, extra_model: Option<&str>) {
        let path = self.gemini_log();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let at = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc()
            .to_rfc3339();
        let response = |id: &str, model: &str| {
            serde_json::json!({
                "id": id, "type": "gemini", "model": model, "timestamp": at,
                "tokens": {
                    "input": 1000, "cached": 200, "output": 100,
                    "thoughts": 50, "tool": 0, "total": 1150
                }
            })
        };
        let known = response("budget-response", "gemini-2.5-flash");
        let mut records = vec![
            serde_json::json!({"sessionId": "budget-session", "startTime": at}),
            known.clone(),
            known,
        ];
        if let Some(model) = extra_model {
            records.push(response("unpriced-response", model));
        }
        let contents = records
            .iter()
            .map(Value::to_string)
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(path, contents).unwrap();
    }

    fn gemini_cost(&self) -> Value {
        let output = Command::new(env!("CARGO_BIN_EXE_caut"))
            .args(["cost", "--provider", "gemini", "--json", "--refresh"])
            .env("CAUT_CONFIG_DIR", self.root.path())
            .env_remove("CAUT_PRICING_PATH")
            .env("CAUT_DATA_DIR", self.root.path().join("data"))
            .env("GEMINI_CLI_HOME", self.root.path())
            .env_remove("SANDBOX")
            .env("NO_COLOR", "1")
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        json(&output)
    }

    fn observe(&self, label: &str, at: chrono::DateTime<Utc>, windows: Value) {
        use caut::core::models::ProviderPayload;
        use caut::storage::{HistoryStore, SnapshotTrigger};
        let mut usage = windows;
        usage["updatedAt"] = serde_json::json!(at);
        let payload: ProviderPayload = serde_json::from_value(serde_json::json!({
            "provider": "claude", "account": label, "source": "oauth", "usage": usage
        }))
        .unwrap();
        let history =
            HistoryStore::open(&self.root.path().join("data/usage-history.sqlite")).unwrap();
        history
            .record_fetch(&payload, SnapshotTrigger::Manual, Some(label), None)
            .unwrap();
    }

    fn write_config(&self, limit: f64) {
        fs::write(self.config(), format!(
            "[settings]\ntimezone = \"utc\"\n[claude]\ndaily_cost_usd = {limit}\nweekly_cost_usd = {limit}\nmonthly_cost_usd = {limit}\nalert_at_percent = [50,75,90]\n"
        )).unwrap();
    }

    fn write_forecast_inputs(&self) {
        use chrono::{Duration, TimeZone, Timelike};

        let now = Utc::now();
        // Keep at least four hours on either side of the test's local day,
        // including when CI runs near a UTC day or month boundary.
        let zone = if (4..20).contains(&now.hour()) {
            chrono_tz::UTC
        } else {
            chrono_tz::Pacific::Honolulu
        };
        let midnight = now
            .with_timezone(&zone)
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap();
        let start = zone
            .from_local_datetime(&midnight)
            .single()
            .unwrap()
            .with_timezone(&Utc);
        fs::write(
            self.config(),
            format!("[settings]\ntimezone='{zone}'\n[claude]\ndaily_cost_usd=0.007\nalert_at_percent=[100]\n[aggregate]\nproviders=['claude']\ndaily_cost_usd=0.007\nalert_at_percent=[100]\n"),
        ).unwrap();
        fs::create_dir_all(self.log().parent().unwrap()).unwrap();
        let records: Vec<_> = [1, 2]
            .into_iter()
            .map(|hour| {
                let id = format!("forecast-{hour}");
                serde_json::json!({
                    "type": "assistant", "sessionId": "forecast-session",
                    "timestamp": (start + Duration::hours(hour)).to_rfc3339(),
                    "requestId": id,
                    "message": {"id": id, "model": "claude-sonnet-4-5",
                        "usage": {"input_tokens": 1000, "output_tokens": 0}}
                })
                .to_string()
            })
            .collect();
        // Replayed content must not double measured cost or forecast pace.
        fs::write(
            self.log(),
            format!("{}\n{}\n{}\n", records[0], records[1], records[0]),
        )
        .unwrap();
    }

    fn write_responses(&self, unknown: bool) {
        fs::create_dir_all(self.log().parent().unwrap()).unwrap();
        let today = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let response = |id: &str, model: &str| {
            serde_json::json!({
                "type": "assistant",
                "sessionId": "budget-session",
                "timestamp": today.to_rfc3339(),
                "requestId": id,
                "message": {
                    "id": id,
                    "model": model,
                    "usage": { "input_tokens": 1000, "output_tokens": 0 }
                }
            })
            .to_string()
        };
        let known = response("known", "claude-sonnet-4-5");
        let contents = if unknown {
            format!(
                "{known}\n{}\n",
                response("unpriced", "claude-unpriced-future-model")
            )
        } else {
            format!("{known}\n{known}\n")
        };
        fs::write(self.log(), contents).unwrap();
    }
}

fn json(output: &Output) -> Value {
    serde_json::from_slice(&output.stdout).unwrap_or_else(|error| {
        panic!(
            "invalid JSON: {error}; stdout={}, stderr={}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    })
}

fn assert_period_average_forecast(window: &Value, generated_at: &Value) {
    let timestamp = |value: &Value| {
        chrono::DateTime::parse_from_rfc3339(value.as_str().unwrap())
            .unwrap()
            .with_timezone(&Utc)
    };
    assert_eq!(window["health"], "ok");
    assert_eq!(window["coverageComplete"], true);
    assert_eq!(window["pricedResponses"], 2);
    let spent = window["spentUsd"].as_f64().unwrap();
    assert!((spent - 0.006).abs() < 1e-12);
    let at = timestamp(generated_at);
    let start = timestamp(&window["startInclusive"]);
    let reset = timestamp(&window["resetsAt"]);
    let elapsed = (at - start).to_std().unwrap().as_secs_f64();
    let total = (reset - start).to_std().unwrap().as_secs_f64();
    let expected = spent * total / elapsed;
    let forecast = &window["forecast"];
    assert_eq!(forecast["method"], "periodAverage");
    assert!(
        (forecast["averageUsdPerHour"].as_f64().unwrap() - spent * 3600.0 / elapsed).abs() < 1e-12
    );
    assert!((forecast["projectedPeriodCostUsd"].as_f64().unwrap() - expected).abs() < 1e-12);
    assert!(
        (forecast["projectedOverLimitUsd"].as_f64().unwrap() - (expected - 0.007)).abs() < 1e-12
    );
    let crossing = timestamp(&forecast["estimatedLimitAt"]);
    assert!(crossing > at && crossing < reset);
    let seconds = forecast["secondsUntilLimit"].as_f64().unwrap();
    assert!(((crossing - at).to_std().unwrap().as_secs_f64() - seconds).abs() < 1e-6);
    assert!((seconds - elapsed * (0.007 - spent) / spent).abs() < 1e-6);
    assert_eq!(
        timestamp(&forecast["lastResponseAt"]) - timestamp(&forecast["firstResponseAt"]),
        chrono::Duration::hours(1)
    );
}

#[test]
fn period_average_budget_forecasts_reach_cli_mcp_and_aggregate_without_failing_checks() {
    let home = BudgetHome::new();
    home.write_forecast_inputs();
    let output = home.run(&["--provider", "claude", "--check", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let cli = json(&output);
    assert_period_average_forecast(&cli["providers"][0]["budgets"][0], &cli["generatedAt"]);
    assert_period_average_forecast(&cli["aggregate"]["budgets"][0], &cli["generatedAt"]);
    for format in ["human", "md"] {
        let output = home.run(&["--provider", "claude", "--format", format]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("Period-average forecast:"), "{text}");
        assert!(text.contains("Projected over limit by reset:"), "{text}");
        assert!(text.contains("Estimated limit:"), "{text}");
        assert!(
            text.contains("future spending continues at that average"),
            "{text}"
        );
    }
    let mcp = home.mcp_budget(Some("claude"), true);
    assert_eq!(mcp["checkPasses"], true);
    assert_period_average_forecast(&mcp["providers"][0]["budgets"][0], &mcp["generatedAt"]);
    assert_period_average_forecast(&mcp["aggregate"]["budgets"][0], &mcp["generatedAt"]);

    // Filtering out the member does not remove its aggregate forecast.
    let filtered = home.run(&["--provider", "cursor", "--check", "--json"]);
    assert!(filtered.status.success());
    let filtered = json(&filtered);
    assert_period_average_forecast(
        &filtered["aggregate"]["budgets"][0],
        &filtered["generatedAt"],
    );

    // A damaged source must retire an earlier healthy projection even though
    // the archive preserves the known receipts and lower-bound dollar total.
    let source = fs::read_to_string(home.log()).unwrap();
    fs::write(home.log(), format!("{source}{{broken\n")).unwrap();
    let output = home.run(&["--provider", "claude", "--check", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let partial = json(&output);
    assert!(partial["providers"][0]["budgets"][0]["forecast"].is_null());
    assert!(partial["aggregate"]["budgets"][0]["forecast"].is_null());
    let mcp = home.mcp_budget(Some("claude"), true);
    assert_eq!(mcp["checkPasses"], false);
    assert!(mcp["providers"][0]["budgets"][0]["forecast"].is_null());
    assert!(mcp["aggregate"]["budgets"][0]["forecast"].is_null());
}

#[test]
#[allow(clippy::too_many_lines)] // One retained evidence set is checked across every pricing consumer.
fn dated_tariffs_agree_across_reports_and_keep_uncovered_history_unpriced() {
    #[track_caller]
    fn assert_cost(value: &Value, expected: f64) {
        let Some(actual) = value.as_f64() else {
            panic!("expected numeric cost {expected}, got {value}");
        };
        assert!(
            (actual - expected).abs() < 1e-10,
            "expected {expected}, got {value}"
        );
    }

    let home = BudgetHome::new();
    home.write_config(100.0);
    fs::create_dir_all(home.log().parent().unwrap()).unwrap();
    let now = Utc::now();
    let start = now.date_naive().and_hms_opt(0, 0, 0).unwrap().and_utc();
    let change = start + (now - start) / 2;
    let receipt = |id: &str, at: chrono::DateTime<Utc>| {
        serde_json::json!({
            "type": "assistant", "sessionId": "dated-session",
            "timestamp": at.to_rfc3339(), "cwd": "/work/dated-prices",
            "requestId": id, "message": {
                "id": id, "model": "claude-dated-test",
                "usage": {"input_tokens": 1000, "output_tokens": 0}
            }
        })
    };
    let early = receipt("early", start);
    let late = receipt("late", change);
    fs::write(home.log(), format!("{early}\n{late}\n{early}\n")).unwrap();
    let tariff = |at: chrono::DateTime<Utc>, rate: f64| {
        format!(
            "\n[[historical]]\nmodel = 'claude-dated-test'\neffective_from = '{}'\n\
             [historical.rates]\ninput_per_million = {rate}\noutput_per_million = {rate}\n\
             cache_read_per_million = {rate}\ncache_creation_per_million = {rate}\n",
            at.to_rfc3339()
        )
    };
    let pricing = home.root.path().join("pricing.toml");
    let first_tariff = tariff(start, 2.0);
    let since = start.to_rfc3339();
    let until = now.to_rfc3339();
    let report_args = [
        "report",
        "--provider",
        "claude",
        "--since",
        &since,
        "--until",
        &until,
    ];

    // Updating the later tariff must not reprice the earlier response. Cost
    // deliberately omits --refresh to exercise pricing-fingerprint invalidation.
    for (later_rate, expected) in [(4.0, 0.006), (5.0, 0.007)] {
        fs::write(
            &pricing,
            format!("{first_tariff}{}", tariff(change, later_rate)),
        )
        .unwrap();
        let cost = home.local_json(&["cost", "--provider", "claude"]);
        assert_eq!(cost["data"][0]["last30DaysTokens"], 2000);
        assert_cost(&cost["data"][0]["last30DaysCostUsd"], expected);
        let session =
            home.local_json(&["session", "--provider", "claude", "--id", "dated-session"]);
        assert_eq!(session["sessions"][0]["session_id"], "dated-session");
        assert_cost(&session["sessions"][0]["total_cost_usd"], expected);
        assert_cost(&session["sessions"][0]["fallback_cost_usd"], 0.0);
        let period = home.local_json(&report_args);
        assert_cost(
            &period["data"][0]["current"]["totals"]["knownCostUsd"],
            expected,
        );
        assert_eq!(
            period["data"][0]["current"]["totals"]["pricingComplete"],
            true
        );
        let output = home.run(&["--provider", "claude", "--check", "--json"]);
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let budget = json(&output);
        for window in budget["providers"][0]["budgets"].as_array().unwrap() {
            assert_cost(&window["spentUsd"], expected);
            assert_eq!(window["pricedResponses"], 2);
            assert_eq!(window["unpricedResponses"], 0);
        }
        let mcp = home.mcp_budget(Some("claude"), false);
        assert_eq!(mcp["checkPasses"], true);
        assert_cost(&mcp["providers"][0]["budgets"][0]["spentUsd"], expected);
    }

    // Before the first dated entry, even a model with other known prices has
    // unresolved historical cost. It must not authorize a passing budget.
    fs::write(&pricing, tariff(change, 5.0)).unwrap();
    let output = home.run(&["--provider", "claude", "--check", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let budget = json(&output);
    assert_eq!(budget["health"], "unknown");
    for window in budget["providers"][0]["budgets"].as_array().unwrap() {
        assert!(window["spentUsd"].is_null());
        assert_cost(&window["knownCostUsd"], 0.005);
        assert_eq!(window["pricedResponses"], 1);
        assert_eq!(window["unpricedResponses"], 1);
    }
    let period = home.local_json(&report_args);
    assert_eq!(
        period["data"][0]["current"]["totals"]["pricingComplete"],
        false
    );
    assert_cost(
        &period["data"][0]["current"]["totals"]["knownCostUsd"],
        0.005,
    );
    let session = home.local_json(&["session", "--provider", "claude", "--id", "dated-session"]);
    assert!(
        session["sessions"][0]["fallback_cost_usd"]
            .as_f64()
            .unwrap()
            > 0.0
    );
    assert_eq!(home.mcp_budget(Some("claude"), false)["checkPasses"], false);

    // Native log disappearance does not erase response timestamps or tariffs.
    // Retained known costs survive, while source incompleteness remains visible.
    fs::write(&pricing, format!("{first_tariff}{}", tariff(change, 5.0))).unwrap();
    fs::rename(home.log(), home.root.path().join("retired-source.jsonl")).unwrap();
    let cost = home.local_json(&["cost", "--provider", "claude"]);
    assert_cost(&cost["data"][0]["last30DaysCostUsd"], 0.007);
    let session = home.local_json(&["session", "--provider", "claude", "--id", "dated-session"]);
    assert_cost(&session["sessions"][0]["total_cost_usd"], 0.007);
    assert_eq!(session["coverageComplete"], false);
    let period = home.local_json(&report_args);
    assert_cost(
        &period["data"][0]["current"]["totals"]["knownCostUsd"],
        0.007,
    );
    assert_eq!(
        period["data"][0]["current"]["totals"]["coverageComplete"],
        false
    );
    let output = home.run(&["--provider", "claude", "--check", "--json"]);
    assert_eq!(output.status.code(), Some(3));
    let budget = json(&output);
    assert_cost(&budget["providers"][0]["budgets"][0]["knownCostUsd"], 0.007);
    assert!(budget["providers"][0]["budgets"][0]["spentUsd"].is_null());
}

async fn wait_monitored_budget(
    discovery: &std::path::Path,
    daemon: &mut tokio::process::Child,
    accept: impl Fn(&Value) -> bool,
) -> Value {
    use tokio::io::AsyncReadExt as _;

    let client = reqwest::Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(15), async {
        loop {
            if let Some(status) = daemon.try_wait().unwrap() {
                let mut stderr = String::new();
                if let Some(mut pipe) = daemon.stderr.take() {
                    pipe.read_to_string(&mut stderr).await.unwrap();
                }
                panic!("the budget monitor exited before the expected state: {status}\n{stderr}");
            }
            if let Ok(contents) = fs::read(discovery)
                && let Ok(info) = serde_json::from_slice::<Value>(&contents)
                && let Some(port) = info["port"].as_u64()
                && let Ok(response) = client
                    .get(format!("http://127.0.0.1:{port}/budget"))
                    .send()
                    .await
                && response.status().is_success()
                && let Ok(value) = response.json::<Value>().await
                && accept(&value)
            {
                return value;
            }
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        }
    })
    .await
    .expect("the running monitor must apply the current budget file without restarting")
}

fn monitored_claude_limit(value: &Value) -> Option<f64> {
    value["report"]["providers"]
        .as_array()?
        .iter()
        .find(|provider| provider["provider"] == "claude")?["budgets"][0]["limitUsd"]
        .as_f64()
}

fn spawn_budget_monitor(home: &BudgetHome, discovery: &std::path::Path) -> tokio::process::Child {
    use std::process::Stdio;

    tokio::process::Command::new(env!("CARGO_BIN_EXE_caut"))
        .env_clear()
        // Windows expands socket DLL paths using SYSTEMROOT; preserve it after env_clear.
        // See https://github.com/rust-lang/rust/issues/114737.
        .envs(std::env::var_os("SYSTEMROOT").map(|value| ("SYSTEMROOT", value)))
        .env("HOME", home.root.path())
        .env("CAUT_CONFIG_DIR", home.root.path())
        .env("CAUT_DATA_DIR", home.root.path().join("data"))
        .env("CAUT_CACHE_DIR", home.root.path().join("cache"))
        .env("CLAUDE_CONFIG_DIR", home.root.path().join("claude"))
        .env("CODEX_HOME", home.root.path().join("codex"))
        .env("GEMINI_CLI_HOME", home.root.path())
        .env("PATH", home.root.path().join("bin"))
        .args([
            "serve",
            "--provider",
            "claude",
            "--source",
            "local",
            "--interval",
            "3600",
            "--port",
            "0",
            "--pid-file",
        ])
        .arg(discovery)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_budget_monitor_exposes_conditional_cost_forecasts() {
    let home = BudgetHome::new();
    home.write_forecast_inputs();
    let discovery = home.root.path().join("forecast-monitor.json");
    let mut daemon = spawn_budget_monitor(&home, &discovery);
    let status =
        wait_monitored_budget(&discovery, &mut daemon, |value| value["status"] == "ready").await;
    assert_eq!(status["checkPasses"], true);
    let report = &status["report"];
    let claude = report["providers"]
        .as_array()
        .unwrap()
        .iter()
        .find(|provider| provider["provider"] == "claude")
        .unwrap();
    assert_period_average_forecast(&claude["budgets"][0], &report["generatedAt"]);
    assert_period_average_forecast(&report["aggregate"]["budgets"][0], &report["generatedAt"]);
    daemon.start_kill().unwrap();
    daemon.wait_with_output().await.unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn running_monitor_discovers_reconfigures_and_retires_budgets_without_restart() {
    let home = BudgetHome::new();
    home.write_responses(false);
    fs::write(
        home.root.path().join("config.toml"),
        "[api.rate_limit]\nenabled = false\n",
    )
    .unwrap();
    let discovery = home.root.path().join("monitor.json");
    let mut daemon = spawn_budget_monitor(&home, &discovery);
    let dormant = wait_monitored_budget(&discovery, &mut daemon, |value| {
        value["status"] == "disabled"
    })
    .await;
    assert!(dormant["error"].is_null());
    assert!(!home.config().exists());

    home.write_config(10.0);
    let active = wait_monitored_budget(&discovery, &mut daemon, |value| {
        value["status"] == "ready" && value["checkPasses"] == true
    })
    .await;
    assert_eq!(monitored_claude_limit(&active), Some(10.0));
    assert_eq!(active["report"]["configurationPresent"], true);

    // A new limit takes effect before the normal sixty-second scan interval.
    home.write_config(0.001);
    let exceeded = wait_monitored_budget(&discovery, &mut daemon, |value| {
        value["status"] == "ready" && monitored_claude_limit(value) == Some(0.001)
    })
    .await;
    assert_eq!(exceeded["checkPasses"], false);
    assert_eq!(exceeded["report"]["health"], "exceeded");

    fs::write(home.config(), "[claude]\ndaily_cost_usd = -1\n").unwrap();
    let invalid =
        wait_monitored_budget(&discovery, &mut daemon, |value| value["status"] == "failed").await;
    assert!(
        invalid["report"].is_null(),
        "invalid limits must retire the previous report"
    );
    assert!(invalid["checkPasses"].is_null());
    assert!(
        invalid["error"]
            .as_str()
            .is_some_and(|message| !message.is_empty())
    );

    fs::rename(home.config(), home.root.path().join("retired-budgets.toml")).unwrap();
    let removed = wait_monitored_budget(&discovery, &mut daemon, |value| {
        value["status"] == "disabled"
    })
    .await;
    assert!(removed["report"].is_null());
    assert!(
        removed["error"].is_null(),
        "missing optional budgets are dormant"
    );

    home.write_config(1.0);
    let recovered = wait_monitored_budget(&discovery, &mut daemon, |value| {
        value["status"] == "ready" && value["checkPasses"] == true
    })
    .await;
    assert_eq!(monitored_claude_limit(&recovered), Some(1.0));
    assert_ne!(active["checkedAt"], recovered["checkedAt"]);
    daemon.start_kill().unwrap();
    let output = daemon.wait_with_output().await.unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("does not exist; create it with caut budget init"));
}

#[test]
fn aggregate_spending_cannot_be_bypassed_by_provider_filters_and_matches_mcp() {
    let home = BudgetHome::new();
    home.write_responses(false);
    home.write_codex_response();
    fs::write(
        home.config(),
        "[settings]\ntimezone='utc'\n[claude]\ndaily_cost_usd=0.01\n[codex]\ndaily_cost_usd=0.01\n[aggregate]\nproviders=['claude','codex']\ndaily_cost_usd=0.005\n",
    )
    .unwrap();
    for provider in ["claude", "codex", "cursor"] {
        let output = home.run(&["--provider", provider, "--check", "--json"]);
        assert!(!output.status.success());
        let report = json(&output);
        assert_eq!(report["health"], "exceeded");
        assert_eq!(report["providers"].as_array().unwrap().len(), 1);
        assert_eq!(report["providers"][0]["provider"], provider);
        let aggregate = &report["aggregate"];
        assert_eq!(
            aggregate["providers"],
            serde_json::json!(["claude", "codex"])
        );
        assert_eq!(aggregate["health"], "exceeded");
        let budget = &aggregate["budgets"][0];
        assert_eq!(budget["coverageComplete"], true);
        assert_eq!(budget["pricedResponses"], 2);
        assert!((budget["spentUsd"].as_f64().unwrap() - 0.0055).abs() < 1e-9);
        let mcp = home.mcp_budget(Some(provider), true);
        assert_eq!(mcp["checkPasses"], false);
        assert_eq!(mcp["aggregate"]["budgets"], aggregate["budgets"]);
        assert_eq!(mcp["aggregate"]["providers"], aggregate["providers"]);
    }
    for format in ["human", "md"] {
        let output = home.run(&["--provider", "claude", "--format", format]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains("Combined spending"));
        assert!(text.contains("Providers: claude, codex"));
        assert!(text.contains("USD 0.0055"));
    }

    // An aggregate-only configuration is itself an enforceable budget.
    fs::write(
        home.config(),
        "[settings]\ntimezone='utc'\n[aggregate]\nproviders=['claude','codex']\ndaily_cost_usd=0.01\n",
    )
    .unwrap();
    let healthy = home.run(&["--provider", "claude", "--check", "--json"]);
    assert!(
        healthy.status.success(),
        "{}",
        String::from_utf8_lossy(&healthy.stderr)
    );
    let healthy = json(&healthy);
    assert_eq!(healthy["health"], "ok");
    assert!(
        (healthy["aggregate"]["budgets"][0]["spentUsd"]
            .as_f64()
            .unwrap()
            - 0.0055)
            .abs()
            < 1e-9
    );
}

#[test]
fn aggregate_missing_and_unpriced_members_never_establish_complete_spend() {
    let home = BudgetHome::new();
    home.write_responses(false);
    fs::write(
        home.config(),
        "[settings]\ntimezone='utc'\n[aggregate]\nproviders=['claude','codex']\ndaily_cost_usd=0.01\n",
    )
    .unwrap();
    let args = ["--provider", "claude", "--check", "--json"];
    let missing = home.run(&args);
    assert!(!missing.status.success());
    let report = json(&missing);
    assert_eq!(report["aggregate"]["health"], "unknown");
    let budget = &report["aggregate"]["budgets"][0];
    assert!(budget["spentUsd"].is_null());
    assert!((budget["knownCostUsd"].as_f64().unwrap() - 0.003).abs() < 1e-9);
    assert!(
        report["aggregate"]["issues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| issue.as_str().unwrap().contains("codex"))
    );

    home.write_codex_response();
    home.write_responses(true);
    let partial = home.run(&args);
    assert!(!partial.status.success());
    let report = json(&partial);
    let budget = &report["aggregate"]["budgets"][0];
    assert_eq!(budget["health"], "unknown");
    assert_eq!(budget["coverageComplete"], false);
    assert!(budget["spentUsd"].is_null());
    assert!((budget["knownCostUsd"].as_f64().unwrap() - 0.0055).abs() < 1e-9);
    assert_eq!(
        budget["unpricedModels"],
        serde_json::json!(["claude:claude-unpriced-future-model"])
    );

    fs::write(
        home.config(),
        "[settings]\ntimezone='utc'\n[aggregate]\nproviders=['claude','codex']\ndaily_cost_usd=0.005\n",
    )
    .unwrap();
    let exceeded = home.run(&args);
    assert!(!exceeded.status.success());
    let report = json(&exceeded);
    let budget = &report["aggregate"]["budgets"][0];
    assert_eq!(budget["health"], "exceeded");
    assert_eq!(budget["coverageComplete"], false);
    assert!(budget["spentUsd"].is_null());
}

#[test]
fn budget_status_prices_deduplicated_usage_and_supports_every_output_format() {
    let home = BudgetHome::new();
    home.write_config(0.01);
    home.write_responses(false);
    let output = home.run(&["status", "--provider", "claude", "--check", "--json"]);
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let report = json(&output);
    assert_eq!(report["schemaVersion"], "caut.v1");
    assert_eq!(report["command"], "budget");
    assert_eq!(report["health"], "ok");
    let budgets = report["providers"][0]["budgets"].as_array().unwrap();
    assert_eq!(budgets.len(), 3);
    for budget in budgets {
        assert!((budget["spentUsd"].as_f64().unwrap() - 0.003).abs() < 1e-9);
        assert_eq!(budget["pricedResponses"], 1);
        assert_eq!(budget["coverageComplete"], true);
        assert_eq!(budget["nextAlertPercent"], 50);
    }
    for (format, heading) in [("human", "Cost budgets"), ("md", "# Cost budgets")] {
        let output = home.run(&["--provider", "claude", "--format", format]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(heading));
        assert!(text.contains("USD 0.0030"));
        assert!(text.contains("monthly"));
        assert!(text.contains("reset"));
    }
}

#[test]
fn gemini_budget_matches_native_costs_and_mcp_at_warning_and_exceeded_thresholds() {
    let home = BudgetHome::new();
    home.write_gemini_responses(None);
    let costs = home.gemini_cost();
    assert_eq!(costs["data"][0]["provider"], "gemini");
    assert_eq!(costs["data"][0]["last30DaysTokens"], 1150);
    let cost = costs["data"][0]["last30DaysCostUsd"].as_f64().unwrap();
    // Cache hits are removed from input, and thought tokens are billed as output.
    assert!((cost - 0.000_621).abs() < 1e-12);

    for (limit, health, passes) in [
        (0.002, "ok", true),
        (0.001, "warning", false),
        (0.0005, "exceeded", false),
    ] {
        fs::write(
            home.config(),
            format!(
                "[settings]\ntimezone='utc'\n[gemini]\ndaily_cost_usd={limit}\nweekly_cost_usd={limit}\nmonthly_cost_usd={limit}\nalert_at_percent=[50,75,90]\n"
            ),
        )
        .unwrap();
        let output = home.run(&["--provider", "gemini", "--check", "--json"]);
        assert_eq!(output.status.success(), passes);
        let report = json(&output);
        assert_eq!(report["health"], health);
        assert_eq!(report["providers"][0]["provider"], "gemini");
        let budgets = report["providers"][0]["budgets"].as_array().unwrap();
        assert_eq!(budgets.len(), 3);
        for budget in budgets {
            assert_eq!(budget["health"], health);
            assert!((budget["spentUsd"].as_f64().unwrap() - cost).abs() < 1e-12);
            assert!((budget["knownCostUsd"].as_f64().unwrap() - cost).abs() < 1e-12);
            assert_eq!(budget["pricedResponses"], 1);
            assert_eq!(budget["coverageComplete"], true);
            if health == "warning" {
                assert_eq!(budget["reachedThresholdPercent"], 50);
                assert_eq!(budget["nextAlertPercent"], 75);
            }
        }
        let mcp = home.mcp_budget(Some("gemini"), true);
        assert_eq!(mcp["checkPasses"], passes);
        assert_eq!(mcp["health"], report["health"]);
        assert_eq!(
            mcp["providers"][0]["budgets"],
            report["providers"][0]["budgets"]
        );
    }
}

#[test]
fn gemini_budget_rejects_missing_malformed_and_unpriced_usage_without_fake_totals() {
    let empty: &[Value] = &[];
    for problem in ["missing", "malformed", "unpriced"] {
        let home = BudgetHome::new();
        fs::write(
            home.config(),
            "[settings]\ntimezone='utc'\n[gemini]\ndaily_cost_usd=1\n",
        )
        .unwrap();
        match problem {
            "malformed" => {
                home.write_gemini_responses(None);
                let contents = fs::read_to_string(home.gemini_log()).unwrap();
                fs::write(home.gemini_log(), format!("{contents}\n{{broken-json\n")).unwrap();
            }
            "unpriced" => home.write_gemini_responses(Some("gemini-unpriced-future-model")),
            _ => {}
        }
        let output = home.run(&["--provider", "gemini", "--check", "--json"]);
        assert!(!output.status.success(), "{problem}");
        let report = json(&output);
        assert_eq!(report["health"], "unknown", "{problem}");
        let provider = &report["providers"][0];
        let budget = &provider["budgets"][0];
        assert!(budget["spentUsd"].is_null(), "{problem}");
        assert_eq!(budget["coverageComplete"], false, "{problem}");
        let known_cost = if problem == "missing" { 0.0 } else { 0.000_621 };
        assert!((budget["knownCostUsd"].as_f64().unwrap() - known_cost).abs() < 1e-12);
        if problem == "unpriced" {
            assert_eq!(
                budget["unpricedModels"],
                serde_json::json!(["gemini-unpriced-future-model"])
            );
        } else {
            assert_ne!(provider["issues"].as_array().unwrap().as_slice(), empty);
        }
        let mcp = home.mcp_budget(Some("gemini"), true);
        assert_eq!(mcp["checkPasses"], false);
        assert_eq!(mcp["health"], report["health"]);
        assert_eq!(mcp["providers"][0]["budgets"], provider["budgets"]);
    }
}

#[test]
fn gemini_replays_repair_pending_usage_but_cannot_authorize_budgets_after_corruption() {
    let home = BudgetHome::new();
    fs::write(
        home.config(),
        "[settings]\ntimezone='utc'\n[gemini]\ndaily_cost_usd=1\nweekly_cost_usd=1\nmonthly_cost_usd=1\n",
    )
    .unwrap();
    let path = home.gemini_log();
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let complete = serde_json::json!({
        "id": "private-response-identifier", "type": "gemini",
        "timestamp": Utc::now().to_rfc3339(), "model": "gemini-2.5-flash",
        "tokens": {"input": 1_000, "output": 100, "cached": 0, "total": 1_100}
    });
    let mut pending = complete.clone();
    pending["tokens"] = Value::Null;
    fs::write(
        path.with_file_name("pending.json"),
        serde_json::json!({"sessionId": "pending-fork", "messages": [pending]}).to_string(),
    )
    .unwrap();
    fs::write(&path, format!("{complete}\n")).unwrap();
    let args = ["--provider", "gemini", "--check", "--json"];
    let healthy = home.run(&args);
    assert!(healthy.status.success());
    assert_eq!(json(&healthy)["health"], "ok");
    assert_eq!(home.mcp_budget(Some("gemini"), true)["checkPasses"], true);

    let mut retained_issues = std::collections::BTreeSet::new();
    for (tokens, reason) in [
        (
            serde_json::json!({"input": 1_000, "output": -1, "cached": 0}),
            "contain an invalid token count",
        ),
        (
            serde_json::json!({"input": 1_000, "output": "private-invalid-counter", "cached": 0}),
            "contain an invalid token count",
        ),
        (
            serde_json::json!({"input": 1_000, "cached": 0}),
            "are missing required token counts",
        ),
        (
            serde_json::json!({"input": 1_000, "output": null, "cached": 0}),
            "are missing required token counts",
        ),
        (
            serde_json::json!({"input": 1_000, "output": 100, "cached": 1_001}),
            "have cached tokens exceeding their prompt tokens",
        ),
        (
            serde_json::json!({"input": 1_000, "output": 100, "cached": 0, "total": 10_000}),
            "have a total inconsistent with their token components",
        ),
        (
            serde_json::json!({"input": i64::MAX, "output": 1, "cached": 0}),
            "have token counts outside the supported range",
        ),
    ] {
        let mut damaged = complete.clone();
        damaged["tokens"] = tokens;
        fs::write(&path, format!("{complete}\n{damaged}\n{complete}\n")).unwrap();
        let output = home.run(&args);
        assert!(!output.status.success(), "{damaged}");
        let report = json(&output);
        assert_eq!(report["health"], "unknown");
        for budget in report["providers"][0]["budgets"].as_array().unwrap() {
            assert_eq!(budget["coverageComplete"], false);
            assert_eq!(budget["pricedResponses"], 1);
            assert!(budget["spentUsd"].is_null());
            assert!(budget["remainingUsd"].is_null());
            assert!((budget["knownCostUsd"].as_f64().unwrap() - 0.000_55).abs() < 1e-9);
        }
        // Replacing one damaged record with another does not establish that
        // earlier missing usage was repaired. Retained coverage keeps each
        // fixed diagnostic until every implicated native source parses cleanly.
        retained_issues.insert(format!("1 usage record(s) {reason}; totals are incomplete"));
        assert_eq!(
            report["providers"][0]["issues"],
            serde_json::json!(retained_issues),
            "{report}"
        );
        assert!(!report.to_string().contains("private"));
        let mcp = home.mcp_budget(Some("gemini"), true);
        assert_eq!(mcp["checkPasses"], false);
        assert_eq!(mcp["health"], "unknown");
        // CLI and MCP scans have separate exclusive request cutoffs. Validate
        // each against its report clock, then keep every accounting and
        // authorization field in the exact provider comparison.
        let mut cli_providers = report["providers"].clone();
        let mut mcp_providers = mcp["providers"].clone();
        for (providers, source) in [(&mut cli_providers, &report), (&mut mcp_providers, &mcp)] {
            let generated_at = source["generatedAt"].as_str().unwrap();
            for provider in providers.as_array_mut().unwrap() {
                let cutoff = provider
                    .as_object_mut()
                    .unwrap()
                    .remove("observedThroughExclusive")
                    .unwrap();
                assert_eq!(cutoff, generated_at);
            }
        }
        assert_eq!(mcp_providers, cli_providers);
        assert!(!mcp.to_string().contains("private"));
    }

    fs::write(path, format!("{complete}\n")).unwrap();
    assert!(home.run(&args).status.success());
    assert_eq!(home.mcp_budget(Some("gemini"), true)["checkPasses"], true);
}

#[test]
fn invalid_token_counters_cannot_pass_cli_or_mcp_budget_checks() {
    let empty: &[Value] = &[];
    for provider in ["claude", "codex"] {
        for invalid in [
            serde_json::json!({"input_tokens": "invalid-private-value", "output_tokens": 100}),
            serde_json::json!({"input_tokens": -1, "output_tokens": 100}),
            serde_json::json!({"input_tokens": 9_223_372_036_854_775_808_u64, "output_tokens": 100}),
            serde_json::json!({"input_tokens": 1.5, "output_tokens": 100}),
            serde_json::json!({"input_tokens": 1_000}),
            serde_json::json!({"input_tokens": 1_000, "output_tokens": null}),
        ] {
            let home = BudgetHome::new();
            fs::write(
                home.config(),
                format!("[settings]\ntimezone='utc'\n[{provider}]\ndaily_cost_usd=1\n"),
            )
            .unwrap();
            let path = if provider == "claude" {
                home.log()
            } else {
                home.root.path().join("codex/sessions/session.jsonl")
            };
            fs::create_dir_all(path.parent().unwrap()).unwrap();
            let at = Utc::now()
                .date_naive()
                .and_hms_opt(0, 0, 0)
                .unwrap()
                .and_utc()
                .to_rfc3339();
            let record = |id: &str, usage: &Value| {
                if provider == "claude" {
                    serde_json::json!({
                        "type": "assistant", "sessionId": "budget-session", "timestamp": at,
                        "requestId": id, "message": {
                            "id": id, "model": "claude-sonnet-4-6", "usage": usage
                        }
                    })
                } else {
                    serde_json::json!({
                        "type": "response.completed", "timestamp": at,
                        "payload": {"response": {
                            "id": id, "model": "gpt-4o", "usage": usage
                        }}
                    })
                }
            };
            let good = record(
                "known",
                &serde_json::json!({"input_tokens": 1_000, "output_tokens": 100}),
            );
            let damaged = record("damaged", &invalid);
            fs::write(path, format!("{good}\n{damaged}\n")).unwrap();
            let output = home.run(&["--provider", provider, "--check", "--json"]);
            assert!(!output.status.success(), "{provider}: {invalid}");
            let report = json(&output);
            assert_eq!(report["health"], "unknown", "{provider}: {invalid}");
            let budget = &report["providers"][0]["budgets"][0];
            assert_eq!(budget["coverageComplete"], false);
            assert!(budget["spentUsd"].is_null());
            assert!(budget["remainingUsd"].is_null());
            let expected = if provider == "claude" { 0.0045 } else { 0.0035 };
            assert!((budget["knownCostUsd"].as_f64().unwrap() - expected).abs() < 1e-12);
            assert_ne!(
                report["providers"][0]["issues"]
                    .as_array()
                    .unwrap()
                    .as_slice(),
                empty
            );
            assert!(!report.to_string().contains("invalid-private-value"));
            let mcp = home.mcp_budget(Some(provider), true);
            assert_eq!(mcp["checkPasses"], false);
            assert_eq!(mcp["health"], "unknown");
            assert_eq!(mcp["providers"][0]["budgets"][0], *budget);
        }
    }
}

#[test]
fn budget_check_fails_for_exceeded_unknown_and_missing_data_without_inventing_totals() {
    let home = BudgetHome::new();
    home.write_config(0.002);
    home.write_responses(false);
    let exceeded = home.run(&["--provider", "claude", "--check", "--json"]);
    assert!(!exceeded.status.success());
    assert_eq!(json(&exceeded)["health"], "exceeded");

    home.write_config(0.01);
    home.write_responses(true);
    let partial = home.run(&["--provider", "claude", "--check", "--json"]);
    assert!(!partial.status.success());
    let report = json(&partial);
    assert_eq!(report["health"], "unknown");
    for budget in report["providers"][0]["budgets"].as_array().unwrap() {
        assert!(budget["spentUsd"].is_null());
        assert_eq!(budget["coverageComplete"], false);
        assert!((budget["knownCostUsd"].as_f64().unwrap() - 0.003).abs() < 1e-9);
    }

    let unavailable = home.run(&["--provider", "codex", "--check", "--json"]);
    assert!(!unavailable.status.success());
    assert_eq!(json(&unavailable)["health"], "unconfigured");
    fs::write(home.config(), "[codex]\ndaily_cost_usd=1\n").unwrap();
    let unavailable = home.run(&["--provider", "codex", "--check", "--json"]);
    assert!(!unavailable.status.success());
    let report = json(&unavailable);
    assert_eq!(report["health"], "unknown");
    assert!(report["providers"][0]["budgets"][0]["spentUsd"].is_null());
}

#[test]
fn mcp_budget_uses_cli_costs_quota_evidence_and_check_decision() {
    let home = BudgetHome::new();
    let config = "[settings]\ntimezone=\"utc\"\n[claude]\ndaily_cost_usd=0.01\ndaily_usage_percent=80\nweekly_usage_percent=80\nalert_at_percent=[75]\n";
    fs::write(home.config(), config).unwrap();
    home.write_responses(false);
    let at = Utc::now() - chrono::Duration::seconds(5);
    let meters = |daily, weekly| {
        serde_json::json!({
            "primary": {"windowMinutes":1440, "usedPercent":daily},
            "secondary": {"windowMinutes":10080, "usedPercent":weekly}
        })
    };
    home.observe("work", at, meters(15, 20));
    home.observe("personal", at, meters(10, 50));

    let assert_report = |passes| {
        let cli = home.run(&["--provider", "claude", "--check", "--json"]);
        assert_eq!(cli.status.success(), passes);
        let cli = json(&cli);
        let mcp = home.mcp_budget(Some("claude"), true);
        assert_eq!(mcp["checkPasses"], passes);
        assert_eq!(mcp["health"], cli["health"]);
        let providers = mcp["providers"].as_array().unwrap();
        assert_eq!(providers.len(), 1);
        assert_eq!(providers[0]["provider"], "claude");
        let costs = &providers[0]["budgets"][0];
        assert_eq!(costs["pricedResponses"], 1);
        assert_eq!(
            costs["spentUsd"],
            cli["providers"][0]["budgets"][0]["spentUsd"]
        );
        let quotas = &providers[0]["quotaBudgets"];
        assert_eq!(quotas, &cli["providers"][0]["quotaBudgets"]);
        assert_eq!(quotas.as_array().unwrap().len(), 4);
    };
    assert_report(true);
    home.observe("work", at + chrono::Duration::seconds(1), meters(15, 90));
    assert_report(false);
    assert_eq!(fs::read_to_string(home.config()).unwrap(), config);

    let default_report = home.mcp_budget(None, false);
    assert_eq!(default_report["configurationPresent"], true);
    assert_eq!(default_report["checkPasses"], false);
    let missing = BudgetHome::new();
    let empty_report = missing.mcp_budget(None, false);
    assert_eq!(empty_report["configurationPresent"], false);
    assert_eq!(empty_report["checkPasses"], false);
    assert!(!missing.config().exists());
    assert!(
        !missing
            .root
            .path()
            .join("data/usage-history.sqlite")
            .exists()
    );
}

#[test]
fn mcp_local_reports_preserve_provider_selection_errors_and_budget_results() {
    let home = BudgetHome::new();
    home.write_config(1.0);
    home.write_responses(false);
    home.write_codex_response();
    home.write_gemini_responses(None);
    let requests = serde_json::json!([
        {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"caut_cost","arguments":{"provider":"all"}}},
        {"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"caut_cost","arguments":{"provider":"copilot"}}},
        {"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"caut_budget","arguments":{"provider":"claude"}}},
        {"jsonrpc":"2.0","id":4,"method":"ping"},
    ]);
    let output = assert_cmd::Command::new(env!("CARGO_BIN_EXE_caut"))
        .arg("mcp")
        .env("CAUT_CONFIG_DIR", home.root.path())
        .env("CAUT_CACHE_DIR", home.root.path().join("cache"))
        .env("CAUT_DATA_DIR", home.root.path().join("data"))
        .env("CLAUDE_CONFIG_DIR", home.root.path().join("claude"))
        .env("CODEX_HOME", home.root.path().join("codex"))
        .env("GEMINI_CLI_HOME", home.root.path())
        .env_remove("SANDBOX")
        .env_remove("CAUT_BUDGETS")
        .env_remove("CAUT_PRICING_PATH")
        .timeout(std::time::Duration::from_secs(10))
        .write_stdin(format!("{requests}\n"))
        .assert()
        .success()
        .get_output()
        .clone();
    let replies = json(&output);
    let replies = replies.as_array().unwrap();
    assert_eq!(replies.len(), 4);
    let response = |id| {
        &replies
            .iter()
            .find(|response| response["id"] == id)
            .unwrap()["result"]
    };
    assert_eq!(response(4), &serde_json::json!({}));
    let costs = response(1);
    assert_eq!(costs["isError"], false, "{costs}");
    let costs = &costs["structuredContent"];
    assert_eq!(costs["errors"], serde_json::json!([]), "{costs}");
    let mut providers: Vec<_> = costs["costs"]
        .as_array()
        .unwrap()
        .iter()
        .map(|cost| cost["provider"].as_str().unwrap())
        .collect();
    providers.sort_unstable();
    assert_eq!(providers, ["claude", "codex", "gemini"]);
    assert_eq!(response(2)["isError"], true);
    assert!(
        response(2)["structuredContent"]["error"]
            .as_str()
            .unwrap()
            .contains("supports claude, codex and gemini")
    );
    let budget = response(3);
    assert_eq!(budget["isError"], false, "{budget}");
    assert_eq!(budget["structuredContent"]["checkPasses"], true, "{budget}");
    assert_eq!(
        budget["structuredContent"]["providers"][0]["provider"],
        "claude"
    );
    assert_eq!(
        budget["structuredContent"]["providers"][0]["budgets"][0]["pricedResponses"],
        1
    );
}

#[test]
fn quota_budgets_check_each_tracked_account_and_real_window_without_cost_logs() {
    let home = BudgetHome::new();
    fs::write(
        home.config(),
        "[claude]\ndaily_usage_percent=80\nweekly_usage_percent=80\nalert_at_percent=[75]\n",
    )
    .unwrap();
    let args = ["--provider", "claude", "--check", "--json"];
    let missing = home.run(&args);
    assert!(!missing.status.success());
    let report = json(&missing);
    assert_eq!(
        report["providers"][0]["quotaBudgets"][0]["evidence"],
        "missingObservation"
    );
    assert!(!home.root.path().join("data/usage-history.sqlite").exists());

    let now = Utc::now() - chrono::Duration::seconds(10);
    let meters = |daily, weekly| {
        serde_json::json!({
            "primary": {"windowMinutes":1440, "usedPercent":daily},
            "secondary":{"windowMinutes":10080, "usedPercent":weekly}
        })
    };
    home.observe("work", now, meters(20, 30));
    home.observe("personal", now, meters(0, 55));
    let healthy = home.run(&args);
    assert!(
        healthy.status.success(),
        "{}",
        String::from_utf8_lossy(&healthy.stderr)
    );
    let report = json(&healthy);
    assert_eq!(report["health"], "ok");
    assert_eq!(
        report["providers"][0]["quotaBudgets"]
            .as_array()
            .unwrap()
            .len(),
        4
    );

    let newer = now + chrono::Duration::seconds(1);
    let mut scoped = meters(60, 30);
    scoped["scoped"] = serde_json::json!([{
        "label":"Fable","kind":"weekly_scoped","window":{"windowMinutes":10080,"usedPercent":90}
    }]);
    home.observe("work", newer, scoped);
    home.observe(
        "personal",
        newer,
        serde_json::json!({
            "primary":{"windowMinutes":300,"usedPercent":99},
            "secondary":{"windowMinutes":10080,"usedPercent":5}
        }),
    );
    let changed = home.run(&args);
    assert!(!changed.status.success());
    let report = json(&changed);
    assert_eq!(report["health"], "exceeded");
    let rows = report["providers"][0]["quotaBudgets"].as_array().unwrap();
    let work = rows.iter().find(|r| r["scope"] == "Fable").unwrap();
    assert_eq!(work["accountLabel"], "work");
    assert_eq!(work["observedUsedPercent"], 90.0);
    assert_eq!(work["health"], "exceeded");
    let daily = |account: &str| {
        rows.iter()
            .find(|r| r["period"] == "daily" && r["accountLabel"] == account)
            .unwrap()
    };
    assert_eq!(daily("work")["health"], "warning");
    assert_eq!(daily("work")["reachedThresholdPercent"], 75);
    assert_eq!(daily("personal")["evidence"], "missingWindow");
    assert!(daily("personal")["observedUsedPercent"].is_null());
    assert_ne!(work["accountId"], daily("personal")["accountId"]);
    for format in ["human", "md"] {
        let text = String::from_utf8(
            home.run(&["--provider", "claude", "--format", format])
                .stdout,
        )
        .unwrap();
        assert!(text.contains("work ("));
        assert!(text.contains("weekly Fable"));
        assert!(text.contains("no matching quota window"));
    }
}

#[test]
fn quota_budgets_reject_old_expired_and_future_measurements() {
    let home = BudgetHome::new();
    fs::write(home.config(), "[claude]\nweekly_usage_percent=80\n").unwrap();
    let now = Utc::now();
    let week = |reset| {
        serde_json::json!({
            "secondary":{"windowMinutes":10080,"usedPercent":5.0,"resetsAt":reset}
        })
    };
    let future_reset = now + chrono::Duration::days(1);
    home.observe(
        "stale",
        now - chrono::Duration::hours(2),
        week(future_reset),
    );
    home.observe(
        "expired",
        now - chrono::Duration::minutes(2),
        week(now - chrono::Duration::seconds(30)),
    );
    home.observe(
        "future",
        now + chrono::Duration::minutes(2),
        week(future_reset),
    );
    let output = home.run(&["--provider", "claude", "--check", "--json"]);
    assert!(!output.status.success());
    let report = json(&output);
    let rows = report["providers"][0]["quotaBudgets"].as_array().unwrap();
    for (label, expected) in [
        ("stale", "stale"),
        ("expired", "resetPassed"),
        ("future", "futureObservation"),
    ] {
        let row = rows.iter().find(|r| r["accountLabel"] == label).unwrap();
        assert_eq!(row["health"], "unknown");
        assert_eq!(row["evidence"], expected);
        assert_eq!(row["observedUsedPercent"], 5.0);
    }
}

#[test]
fn quota_gate_skips_inactive_accounts_and_marks_legacy_scope_coverage() {
    let home = BudgetHome::new();
    fs::write(home.config(), "[claude]\nweekly_usage_percent=80\n").unwrap();
    let now = Utc::now() - chrono::Duration::seconds(10);
    let week = |used| serde_json::json!({"secondary":{"windowMinutes":10080,"usedPercent":used}});
    home.observe("work", now, week(5));
    home.observe("retired", now, week(95));
    let db =
        rusqlite::Connection::open(home.root.path().join("data/usage-history.sqlite")).unwrap();
    db.execute("UPDATE accounts SET is_active=0 WHERE label='retired'", [])
        .unwrap();
    let args = ["--provider", "claude", "--check", "--json"];
    assert!(home.run(&args).status.success());
    db.execute(
        "UPDATE usage_snapshots SET usage_json=NULL WHERE account_id=(SELECT id FROM accounts WHERE label='work')",
        [],
    ).unwrap();
    let partial = home.run(&args);
    assert!(!partial.status.success());
    let report = json(&partial);
    let rows = report["providers"][0]["quotaBudgets"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    assert!(rows.iter().all(|row| row["accountLabel"] == "work"));
    assert_eq!(rows[0]["observedUsedPercent"], 5.0);
    assert_eq!(rows[1]["evidence"], "incompleteObservation");
}

#[test]
fn budget_init_preserves_existing_files_and_rejects_invalid_limits() {
    let home = BudgetHome::new();
    let initialized = home.run(&["init", "--json"]);
    assert!(initialized.status.success());
    assert_eq!(json(&initialized)["created"], true);
    let original = fs::read_to_string(home.config()).unwrap();
    assert!(!home.run(&["init", "--json"]).status.success());
    assert_eq!(fs::read_to_string(home.config()).unwrap(), original);
    fs::write(home.config(), "[claude]\ndaily_cost_usd=-1\n").unwrap();
    let invalid = home.run(&["--provider", "claude", "--json"]);
    assert!(!invalid.status.success());
    assert_eq!(invalid.stdout, Vec::<u8>::new());
    assert!(String::from_utf8_lossy(&invalid.stderr).contains("daily_cost_usd"));
}

#[test]
fn malformed_numeric_settings_are_rejected_and_all_thresholds_are_retained() {
    let home = BudgetHome::new();
    home.write_responses(false);
    for value in ["'ten'", "true", "[]", "{ amount = 10 }"] {
        fs::write(
            home.config(),
            format!("[claude]\ndaily_cost_usd = {value}\n"),
        )
        .unwrap();
        let invalid = home.run(&["--provider", "claude", "--check", "--json"]);
        assert!(!invalid.status.success(), "{value}");
        assert!(invalid.stdout.is_empty(), "{value}");
    }
    fs::write(
        home.config(),
        r"
[settings]
timezone = 'utc'
[global]
alert_at_percent = [10, 20, 30, 40, 50]
[claude]
daily_cost_usd = 0.0035
alert_at_percent = [75, 90]
",
    )
    .unwrap();
    let warning = home.run(&["--provider", "claude", "--json"]);
    assert!(warning.status.success());
    let status = json(&warning);
    assert_eq!(status["settings"]["timezone"], "utc");
    let budget = &status["providers"][0]["budgets"][0];
    assert!((budget["knownCostUsd"].as_f64().unwrap() - 0.003).abs() < 1e-9);
    assert_eq!(budget["health"], "warning");
    assert_eq!(budget["reachedThresholdPercent"], 75);
    assert_eq!(budget["nextAlertPercent"], 90);
}
