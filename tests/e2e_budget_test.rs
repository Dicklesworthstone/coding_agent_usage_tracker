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

    fn run(&self, arguments: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .arg("budget")
            .arg("--config")
            .arg(self.config())
            .env("CLAUDE_CONFIG_DIR", self.root.path().join("claude"))
            .env("CODEX_HOME", self.root.path().join("codex"))
            .env("NO_COLOR", "1")
            .args(arguments)
            .output()
            .unwrap()
    }

    fn write_config(&self, limit: f64) {
        fs::write(self.config(), format!(
            "[settings]\ntimezone = \"utc\"\n[claude]\ndaily_cost_usd = {limit}\nweekly_cost_usd = {limit}\nmonthly_cost_usd = {limit}\nalert_at_percent = [50,75,90]\n"
        )).unwrap();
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
