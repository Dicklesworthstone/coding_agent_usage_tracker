//! E2E tests for caut cost command.
//!
//! Tests the full CLI flow from invocation to output, verifying:
//! - Command execution and exit codes
//! - Output format correctness (human, JSON, markdown)
//! - Cost value validation (non-negative)
//! - Token count validation (integer)
//! - Flag handling (--no-color, --verbose, --pretty, --refresh)
//!
//! These tests run against the compiled binary and verify real CLI behavior.

use assert_cmd::Command;
use predicates::prelude::*;
use std::fs;
use std::path::{Path, PathBuf};

mod common;

use common::logger::TestLogger;

// =============================================================================
// Test Helpers
// =============================================================================

/// Get the caut binary command.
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

/// Get the path to the test artifacts directory.
fn artifacts_dir() -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("test-logs/artifacts");
    fs::create_dir_all(&dir).expect("Failed to create artifacts directory");
    dir
}

/// Save command output to an artifact file.
fn save_artifact(name: &str, content: &[u8]) {
    let path = artifacts_dir().join(name);
    fs::write(&path, content).expect("Failed to write artifact");
}

// =============================================================================
// Basic Invocation Tests
// =============================================================================

#[test]
fn cost_basic_invocation() {
    let log = TestLogger::new("cost_basic_invocation");
    log.phase("execute");

    let output = caut_cmd().arg("cost").output().expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_basic_stdout.txt", &output.stdout);
    save_artifact("e2e_cost_basic_stderr.txt", &output.stderr);

    // Note: exit code may be non-zero if no cost data available
    log.info(&format!("Exit status: {:?}", output.status));
    log.finish_ok();
}

#[test]
fn cost_help_displays_options() {
    let log = TestLogger::new("cost_help_displays_options");
    log.phase("execute");

    caut_cmd()
        .arg("cost")
        .arg("--help")
        .assert()
        .success()
        .stdout(predicate::str::contains("Usage:"))
        .stdout(predicate::str::contains("--provider"))
        .stdout(predicate::str::contains("--format"))
        .stdout(predicate::str::contains("--json"))
        .stdout(predicate::str::contains("--no-color"))
        .stdout(predicate::str::contains("--refresh"));

    log.finish_ok();
}

// =============================================================================
// Output Format Tests
// =============================================================================

#[test]
fn cost_json_output_is_valid() {
    let log = TestLogger::new("cost_json_output_is_valid");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_json_output.json", &output.stdout);

    // Parse as JSON
    let stdout_str = String::from_utf8_lossy(&output.stdout);
    let json: serde_json::Value =
        serde_json::from_str(&stdout_str).expect("Output should be valid JSON");

    // Verify schema structure
    assert!(
        json.get("schemaVersion").is_some(),
        "Missing schemaVersion field"
    );
    assert_eq!(
        json.get("command").and_then(|v| v.as_str()),
        Some("cost"),
        "Command should be 'cost'"
    );
    assert!(
        json.get("generatedAt").is_some(),
        "Missing generatedAt timestamp"
    );
    assert!(json.get("data").is_some(), "Missing data field");
    assert!(json.get("errors").is_some(), "Missing errors field");

    log.finish_ok();
}

#[test]
fn cost_json_format_flag_works() {
    let log = TestLogger::new("cost_json_format_flag_works");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--format")
        .arg("json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Should be valid JSON
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(
        result.is_ok(),
        "Output should be valid JSON with --format json"
    );

    log.finish_ok();
}

#[test]
fn cost_markdown_output() {
    let log = TestLogger::new("cost_markdown_output");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--format")
        .arg("md")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_md_output.md", &output.stdout);

    let stdout_str = String::from_utf8_lossy(&output.stdout);
    log.debug(&format!("Markdown output length: {}", stdout_str.len()));

    log.finish_ok();
}

#[test]
fn cost_pretty_json_is_formatted() {
    let log = TestLogger::new("cost_pretty_json_is_formatted");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .arg("--pretty")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_pretty_json.json", &output.stdout);

    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Pretty JSON should have newlines
    let line_count = stdout_str.lines().count();
    assert!(
        line_count > 1,
        "Pretty JSON should have multiple lines, got {line_count}"
    );

    // Should still be valid JSON
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(result.is_ok(), "Pretty JSON should still be valid JSON");

    log.finish_ok();
}

// =============================================================================
// Flag Tests
// =============================================================================

#[test]
fn cost_no_color_removes_ansi_codes() {
    let log = TestLogger::new("cost_no_color_removes_ansi_codes");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--no-color")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_nocolor_stdout.txt", &output.stdout);

    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Check for ANSI escape sequences
    assert!(
        !stdout_str.contains('\x1b'),
        "Output should not contain ANSI escape codes with --no-color"
    );

    log.finish_ok();
}

#[test]
fn cost_verbose_mode_runs() {
    let log = TestLogger::new("cost_verbose_mode_runs");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--verbose")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_verbose_stdout.txt", &output.stdout);
    save_artifact("e2e_cost_verbose_stderr.txt", &output.stderr);

    log.debug(&format!(
        "stdout: {} bytes, stderr: {} bytes",
        output.stdout.len(),
        output.stderr.len()
    ));

    log.finish_ok();
}

#[test]
fn cost_refresh_flag_runs() {
    let log = TestLogger::new("cost_refresh_flag_runs");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--refresh")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_refresh_stdout.txt", &output.stdout);

    // Should run without crashing
    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

// =============================================================================
// Provider Tests
// =============================================================================

#[test]
fn cost_provider_filter_claude() {
    let log = TestLogger::new("cost_provider_filter_claude");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--provider=claude")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_claude_stdout.txt", &output.stdout);

    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

#[test]
fn cost_provider_filter_codex() {
    let log = TestLogger::new("cost_provider_filter_codex");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--provider=codex")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_codex_stdout.txt", &output.stdout);

    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

#[test]
fn cost_provider_all() {
    let log = TestLogger::new("cost_provider_all");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--provider=all")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_all_providers_stdout.txt", &output.stdout);

    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

#[test]
fn cost_provider_both() {
    let log = TestLogger::new("cost_provider_both");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--provider=both")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    save_artifact("e2e_cost_both_providers_stdout.txt", &output.stdout);

    log.debug(&format!("Exit status: {:?}", output.status));

    log.finish_ok();
}

// =============================================================================
// Value Validation Tests
// =============================================================================

#[test]
fn cost_json_session_cost_is_non_negative() {
    let log = TestLogger::new("cost_json_session_cost_is_non_negative");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str)
        && let Some(data) = json.get("data").and_then(|d| d.as_array())
    {
        for provider in data {
            if let Some(cost) = provider
                .get("sessionCostUsd")
                .and_then(serde_json::Value::as_f64)
            {
                assert!(
                    cost >= 0.0,
                    "Session cost should be non-negative, got {cost}"
                );
            }
        }
    }

    log.finish_ok();
}

#[test]
fn cost_json_monthly_cost_is_non_negative() {
    let log = TestLogger::new("cost_json_monthly_cost_is_non_negative");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str)
        && let Some(data) = json.get("data").and_then(|d| d.as_array())
    {
        for provider in data {
            if let Some(cost) = provider
                .get("last30DaysCostUsd")
                .and_then(serde_json::Value::as_f64)
            {
                assert!(
                    cost >= 0.0,
                    "Monthly cost should be non-negative, got {cost}"
                );
            }
        }
    }

    log.finish_ok();
}

#[test]
fn cost_json_token_counts_are_integers() {
    let log = TestLogger::new("cost_json_token_counts_are_integers");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str)
        && let Some(data) = json.get("data").and_then(|d| d.as_array())
    {
        for provider in data {
            // Check session tokens
            if let Some(tokens) = provider.get("sessionTokens")
                && !tokens.is_null()
            {
                assert!(
                    tokens.is_i64() || tokens.is_u64(),
                    "Session tokens should be an integer, got {tokens:?}"
                );
                let count = tokens.as_i64().unwrap_or(0);
                assert!(
                    count >= 0,
                    "Token count should be non-negative, got {count}"
                );
            }

            // Check last 30 days tokens
            if let Some(tokens) = provider.get("last30DaysTokens")
                && !tokens.is_null()
            {
                assert!(
                    tokens.is_i64() || tokens.is_u64(),
                    "Monthly tokens should be an integer, got {tokens:?}"
                );
            }
        }
    }

    log.finish_ok();
}

// =============================================================================
// Error Handling Tests
// =============================================================================

#[test]
fn cost_json_has_errors_array() {
    let log = TestLogger::new("cost_json_has_errors_array");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        let errors = json.get("errors");
        assert!(errors.is_some(), "JSON output should have 'errors' field");
        assert!(errors.unwrap().is_array(), "'errors' should be an array");
    }

    log.finish_ok();
}

#[test]
fn cost_json_data_is_array() {
    let log = TestLogger::new("cost_json_data_is_array");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        let data = json.get("data");
        assert!(data.is_some(), "JSON output should have 'data' field");
        assert!(data.unwrap().is_array(), "'data' should be an array");
    }

    log.finish_ok();
}

// =============================================================================
// Combined Flag Tests
// =============================================================================

#[test]
fn cost_json_no_color_combined() {
    let log = TestLogger::new("cost_json_no_color_combined");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .arg("--no-color")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // Should be valid JSON
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(result.is_ok(), "Combined flags should produce valid JSON");

    // No ANSI codes
    assert!(!stdout_str.contains('\x1b'), "No ANSI codes in JSON output");

    log.finish_ok();
}

#[test]
fn cost_verbose_json_combined() {
    let log = TestLogger::new("cost_verbose_json_combined");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .arg("--verbose")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    // stdout should still be valid JSON even with verbose
    let result: Result<serde_json::Value, _> = serde_json::from_str(&stdout_str);
    assert!(
        result.is_ok(),
        "JSON output should be valid even with --verbose"
    );

    log.finish_ok();
}

// =============================================================================
// Schema Verification Tests
// =============================================================================

#[test]
fn cost_json_schema_version_correct() {
    let log = TestLogger::new("cost_json_schema_version_correct");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        let schema_version = json
            .get("schemaVersion")
            .and_then(|v| v.as_str())
            .unwrap_or("");

        assert_eq!(
            schema_version, "caut.v1",
            "Schema version should be 'caut.v1'"
        );
    }

    log.finish_ok();
}

#[test]
fn cost_json_meta_present() {
    let log = TestLogger::new("cost_json_meta_present");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str) {
        let meta = json.get("meta");
        assert!(meta.is_some(), "JSON should have 'meta' object");

        if let Some(meta) = meta {
            assert!(meta.get("format").is_some(), "meta should have 'format'");
            assert!(meta.get("runtime").is_some(), "meta should have 'runtime'");
        }
    }

    log.finish_ok();
}

// =============================================================================
// Daily Breakdown Tests
// =============================================================================

#[test]
fn cost_json_daily_entries_valid() {
    let log = TestLogger::new("cost_json_daily_entries_valid");
    log.phase("execute");

    let output = caut_cmd()
        .arg("cost")
        .arg("--json")
        .output()
        .expect("Failed to execute");

    log.phase("verify");
    let stdout_str = String::from_utf8_lossy(&output.stdout);

    if let Ok(json) = serde_json::from_str::<serde_json::Value>(&stdout_str)
        && let Some(data) = json.get("data").and_then(|d| d.as_array())
    {
        for provider in data {
            if let Some(daily) = provider.get("daily").and_then(|d| d.as_array()) {
                for entry in daily {
                    // Check date format (YYYY-MM-DD)
                    if let Some(date) = entry.get("date").and_then(|d| d.as_str()) {
                        let parts: Vec<&str> = date.split('-').collect();
                        assert_eq!(parts.len(), 3, "Date should be YYYY-MM-DD format");
                        // Verify year, month, day are numeric
                        for part in parts {
                            assert!(
                                part.chars().all(|c| c.is_ascii_digit()),
                                "Date parts should be numeric"
                            );
                        }
                    }

                    // Check total cost is non-negative
                    if let Some(cost) = entry.get("totalCost").and_then(serde_json::Value::as_f64) {
                        assert!(cost >= 0.0, "Daily cost should be non-negative");
                    }
                }
            }
        }
    }

    log.finish_ok();
}

// Local fixture regressions exercise the real cost/session command boundary.
fn isolated_local_json(command: &str, provider: &str, root: &Path) -> serde_json::Value {
    isolated_local_json_with(command, provider, root, &[])
}

fn isolated_local_json_with(
    command: &str,
    provider: &str,
    root: &Path,
    args: &[&str],
) -> serde_json::Value {
    let output = isolated_local_command(command, provider, root)
        .arg("--json")
        .args(args)
        .output()
        .expect("execute isolated local command");
    assert!(
        output.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid command JSON")
}

fn isolated_local_command(command: &str, provider: &str, root: &Path) -> Command {
    let mut result = caut_cmd();
    result
        .args([command, "--provider", provider])
        .env("CODEX_HOME", root)
        .env("CLAUDE_CONFIG_DIR", root)
        .env("GEMINI_CLI_HOME", root)
        .env_remove("SANDBOX")
        .env_remove("CAUT_CONFIG")
        .env_remove("CAUT_BUDGETS")
        .env_remove("CAUT_PRICING_PATH")
        .env("CAUT_CONFIG_DIR", root.join("caut-config"))
        .env("CAUT_CACHE_DIR", root.join("caut-cache"))
        .env("CAUT_DATA_DIR", root.join("caut-data"))
        .env("XDG_CONFIG_HOME", root.join("caut-config"))
        .env("XDG_CACHE_HOME", root.join("caut-cache"))
        .env("XDG_DATA_HOME", root.join("caut-data"));
    result
}

fn assert_json_cost(value: &serde_json::Value, expected: f64) {
    let actual = value.as_f64().expect("numeric cost");
    assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
}

#[test]
fn cost_scan_failures_return_nonzero_without_losing_partial_output() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    for format in ["human", "json", "md"] {
        let output = isolated_local_command("cost", "both", root)
            .args(["--format", format])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        if format == "json" {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["command"], "cost");
            assert_eq!(report["data"], serde_json::json!([]));
            assert_eq!(report["errors"].as_array().unwrap().len(), 2);
        }
    }

    let project = root.join("projects/work");
    fs::create_dir_all(&project).unwrap();
    let transcript = serde_json::json!({
        "type": "assistant", "sessionId": "work", "requestId": "request",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "message": {"id": "message", "model": "claude-sonnet-4-20250514", "usage": {
            "input_tokens": 1000, "output_tokens": 100
        }}
    });
    fs::write(project.join("session.jsonl"), transcript.to_string()).unwrap();

    for format in ["human", "json", "md"] {
        let output = isolated_local_command("cost", "both", root)
            .args(["--format", format])
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        if format == "json" {
            let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["data"].as_array().unwrap().len(), 1);
            assert_eq!(report["data"][0]["provider"], "claude");
            assert_eq!(report["data"][0]["last30DaysTokens"], 1100);
            let errors = report["errors"].as_array().unwrap();
            assert_eq!(errors.len(), 1);
            assert!(errors[0].as_str().unwrap().starts_with("codex:"));
        }
    }
    let complete = isolated_local_json("cost", "claude", root);
    assert_eq!(complete["data"][0]["last30DaysTokens"], 1100);
    assert_eq!(complete["errors"], serde_json::json!([]));
}

#[test]
fn configured_prices_reprice_cached_usage_session_and_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let project = root.join("projects/work");
    let config = root.join("caut-config");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();
    let transcript = serde_json::json!({
        "type": "assistant", "sessionId": "project", "requestId": "request",
        "timestamp": chrono::Utc::now().to_rfc3339(),
        "message": {"id": "message", "model": "claude-team-model", "usage": {
            "input_tokens": 1000, "output_tokens": 0
        }}
    });
    fs::write(project.join("session.jsonl"), transcript.to_string()).unwrap();
    fs::write(
        config.join("budgets.toml"),
        "[claude]\ndaily_cost_usd = 1.0\n",
    )
    .unwrap();

    let scan = || isolated_local_json("cost", "claude", root);
    assert!(scan()["data"][0]["last30DaysCostUsd"].is_null());
    let rates = config.join("pricing.toml");
    for rate in [4.0_f64, 6.0] {
        fs::write(&rates, format!(
            "[[model]]\npattern = 'claude-team-model'\ninput_per_mtok = {rate:.1}\noutput_per_mtok = 8.0\n"
        )).unwrap();
        let expected = rate / 1000.0;
        assert_json_cost(&scan()["data"][0]["last30DaysCostUsd"], expected);
        let session = isolated_local_json("session", "claude", root);
        assert_json_cost(&session["totals"]["totalCostUsd"], expected);
        let budget = isolated_local_json("budget", "claude", root);
        assert_json_cost(&budget["providers"][0]["budgets"][0]["spentUsd"], expected);
    }
    fs::remove_file(rates).unwrap();
    assert!(scan()["data"][0]["last30DaysCostUsd"].is_null());
}

#[test]
#[allow(clippy::too_many_lines)] // One fixture follows pricing changes through all three commands.
fn configured_prices_agree_across_cost_session_and_budget_and_invalidate_cache() {
    let temp = tempfile::TempDir::new().unwrap();
    let root = temp.path();
    let project = root.join("projects/priced");
    let config = root.join("caut-config");
    fs::create_dir_all(&project).unwrap();
    fs::create_dir_all(&config).unwrap();
    let pricing = config.join("pricing.toml");
    let budget = config.join("budgets.toml");
    fs::write(
        &budget,
        "[settings]\ntimezone='utc'\n[claude]\ndaily_cost_usd=1\n",
    )
    .unwrap();
    let timestamp = chrono::Utc::now()
        .date_naive()
        .and_hms_opt(0, 0, 0)
        .unwrap()
        .and_utc();
    let response = serde_json::json!({
        "type": "assistant", "sessionId": "custom-pricing", "requestId": "request-one",
        "timestamp": timestamp.to_rfc3339(),
        "message": {"id": "message-one", "model": "claude-private-model-20261130", "usage": {
            "input_tokens": 1000, "output_tokens": 200
        }}
    });
    fs::write(project.join("session.jsonl"), response.to_string()).unwrap();
    let command = |kind: &str| {
        let mut command = caut_cmd();
        command
            .args([kind, "--provider", "claude", "--json"])
            .env("CLAUDE_CONFIG_DIR", root)
            .env("CODEX_HOME", root.join("codex"))
            .env("CAUT_CONFIG_DIR", &config)
            .env("CAUT_CACHE_DIR", root.join("caut-cache"))
            .env("CAUT_DATA_DIR", root.join("caut-data"))
            .env_remove("CAUT_PRICING_PATH");
        if kind == "session" {
            command.arg("--list");
        } else if kind == "budget" {
            command.arg("--config").arg(&budget);
        }
        command
    };
    let run = |kind: &str| {
        let output = command(kind).output().unwrap();
        assert!(
            output.status.success(),
            "{kind}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice::<serde_json::Value>(&output.stdout).unwrap()
    };
    let unpriced = run("cost");
    assert!(unpriced["data"][0]["last30DaysCostUsd"].is_null());
    assert_eq!(run("budget")["health"], "unknown");
    assert!(
        run("session")["totals"]["fallbackCostUsd"]
            .as_f64()
            .unwrap()
            > 0.0
    );

    for (input, output, expected) in [(10, 20, 0.014), (20, 40, 0.028)] {
        fs::write(&pricing, format!(
            "[models.\"claude-private-model\"]\ninput_per_million={input}\noutput_per_million={output}\ncache_read_per_million=1\ncache_creation_per_million=2\n"
        )).unwrap();
        let cost = run("cost");
        assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], expected);
        let session = run("session");
        assert_json_cost(&session["totals"]["totalCostUsd"], expected);
        assert_json_cost(&session["totals"]["fallbackCostUsd"], 0.0);
        let budget = run("budget");
        assert_json_cost(&budget["providers"][0]["budgets"][0]["spentUsd"], expected);
        assert_eq!(budget["health"], "ok");
        let cached = run("cost");
        assert_eq!(
            cached["data"], cost["data"],
            "unchanged prices should still permit cache reuse"
        );
    }

    // Invalid config must not silently reuse yesterday's valid tariff or cache.
    fs::write(
        &pricing,
        "[models.\"claude-private-model\"]\ninput_per_million=-1\n",
    )
    .unwrap();
    for kind in ["cost", "session", "budget"] {
        let output = command(kind).output().unwrap();
        assert!(
            !output.status.success(),
            "{kind} must reject invalid pricing"
        );
        assert!(String::from_utf8_lossy(&output.stderr).contains("pricing"));
    }
    fs::rename(&pricing, config.join("disabled-pricing.toml")).unwrap();
    assert!(run("cost")["data"][0]["last30DaysCostUsd"].is_null());
    assert_eq!(run("budget")["health"], "unknown");
    let missing = command("cost")
        .env("CAUT_PRICING_PATH", root.join("missing.toml"))
        .output()
        .unwrap();
    assert!(
        !missing.status.success(),
        "an explicit missing file is a configuration error"
    );
}

#[test]
fn cost_separates_undated_usage_from_dated_and_compatibility_totals() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let projects = root.join("projects/incomplete");
    fs::create_dir_all(&projects).unwrap();
    let record = |id: &str, model: &str, tokens: i64, time: Option<String>| {
        serde_json::json!({
            "type": "assistant", "timestamp": time, "sessionId": "stream",
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": tokens, "output_tokens": 0
            }}
        })
        .to_string()
    };
    let known = record("one", "claude-sonnet-4-6", 1_000, None);
    let unknown = record("two", "no-such-price", 500, None);
    let log = projects.join("restored.jsonl");
    fs::write(&log, [known.clone(), unknown, known].join("\n")).unwrap();
    fs::File::options()
        .write(true)
        .open(log)
        .unwrap()
        .set_modified(std::time::SystemTime::UNIX_EPOCH)
        .unwrap();
    let missing = isolated_local_json("cost", "claude", root);
    let data = &missing["data"][0];
    let undated = &data["undatedUsage"];
    assert_eq!(undated["responses"], 2);
    assert_eq!(undated["totalTokens"], 1_500);
    assert_eq!(undated["unpricedTokens"], 500);
    assert_json_cost(&undated["knownCostUsd"], 0.003);
    assert_eq!(data["daily"], serde_json::json!([]));
    for key in [
        "totals",
        "sessionTokens",
        "last30DaysTokens",
        "sessionCostUsd",
        "last30DaysCostUsd",
    ] {
        assert!(data[key].is_null(), "{key}");
    }

    let yesterday = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
    fs::write(
        projects.join("dated.jsonl"),
        record("three", "claude-sonnet-4-6", 2_000, Some(yesterday)),
    )
    .unwrap();
    let report = isolated_local_json("cost", "claude", root);
    let data = &report["data"][0];
    assert!(data["sessionTokens"].is_null());
    assert_eq!(data["last30DaysTokens"], 2_000);
    assert_json_cost(&data["last30DaysCostUsd"], 0.006);
    assert_eq!(data["totals"]["unpricedTokens"], 0);
    assert_eq!(&data["undatedUsage"], undated);
    let cached = isolated_local_json("cost", "claude", root);
    assert_eq!(&cached["data"][0], data);

    fs::create_dir_all(root.join("sessions")).unwrap();
    fs::write(root.join("sessions/codex.jsonl"), "{}").unwrap();
    let result = caut_cmd()
        .args(["cost", "--provider", "both", "--json", "--codexbar"])
        .env("CODEX_HOME", root)
        .env("CLAUDE_CONFIG_DIR", root)
        .env("CAUT_CACHE_DIR", root.join("caut-cache"))
        .env("CAUT_CONFIG_DIR", root.join("caut-config"))
        .output()
        .unwrap();
    assert!(!result.status.success());
    assert!(
        String::from_utf8_lossy(&result.stderr).contains("1500 tokens lack a billing timestamp")
    );
    let rows: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
    assert_eq!(rows.as_array().unwrap().len(), 1);
    assert_eq!(rows[0]["provider"], "codex");
}

#[test]
fn cost_reports_readable_subtotals_from_damaged_transcripts_in_every_format() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let now = chrono::Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let yesterday = (now - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let clean = include_str!("fixtures/cost/codex/token_usage.jsonl")
        .replace("2026-11-19", &yesterday)
        .replace("2026-11-20", &today);
    let mut damaged = Vec::new();
    for (index, line) in clean.lines().enumerate() {
        if index == 4 {
            damaged.extend_from_slice(b"\xff\n{broken\n");
        }
        damaged.extend_from_slice(line.as_bytes());
        damaged.push(b'\n');
    }
    for directory in ["sessions", "archived_sessions", "projects/empty"] {
        fs::create_dir_all(root.join(directory)).unwrap();
    }
    fs::write(root.join("sessions/damaged.jsonl"), damaged).unwrap();
    fs::write(root.join("archived_sessions/copy.jsonl"), &clean).unwrap();
    fs::write(root.join("projects/empty/empty.jsonl"), "{}").unwrap();

    let native = isolated_local_json("cost", "codex", root);
    assert_eq!(native["errors"], serde_json::json!([]));
    let data = &native["data"][0];
    assert_eq!(data["last30DaysTokens"], 3_350);
    assert_json_cost(&data["last30DaysCostUsd"], 0.006_925);
    assert_eq!(data["sessionTokens"], 2_150);
    assert_eq!(data["sourceIssues"].as_array().unwrap().len(), 1);
    assert!(
        data["sourceIssues"][0]
            .as_str()
            .unwrap()
            .contains("2 malformed JSON lines")
    );
    assert_eq!(isolated_local_json("cost", "codex", root)["data"][0], *data);

    isolated_local_command("cost", "codex", root)
        .args(["--format", "human", "--no-color"])
        .assert()
        .success()
        .stdout(predicate::str::contains("Today: ≥$"))
        .stdout(predicate::str::contains("Incomplete source:"));
    isolated_local_command("cost", "codex", root)
        .args(["--format", "md"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "period_coverage: observed_subtotals_only",
        ))
        .stdout(predicate::str::contains("2 malformed JSON lines"));
    let compatibility = isolated_local_command("cost", "both", root)
        .args(["--json", "--codexbar"])
        .output()
        .unwrap();
    assert!(!compatibility.status.success());
    let providers: serde_json::Value = serde_json::from_slice(&compatibility.stdout).unwrap();
    assert_eq!(providers.as_array().unwrap().len(), 1);
    assert_eq!(providers[0]["provider"], "claude");
    assert!(String::from_utf8_lossy(&compatibility.stderr).contains("2 malformed JSON lines"));

    fs::write(root.join("sessions/damaged.jsonl"), clean).unwrap();
    let repaired = isolated_local_json("cost", "codex", root);
    assert!(repaired["data"][0]["sourceIssues"].is_null());
    assert_eq!(repaired["data"][0]["last30DaysTokens"], 3_350);
    isolated_local_command("cost", "both", root)
        .args(["--json", "--codexbar"])
        .assert()
        .success();
}

#[test]
fn unreadable_cost_periods_are_unknown_instead_of_zero() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    fs::create_dir_all(root.join("sessions")).unwrap();
    fs::write(root.join("sessions/broken.jsonl"), b"\xff\n{broken\n").unwrap();
    let result = isolated_local_json("cost", "codex", root);
    let data = &result["data"][0];
    assert_eq!(data["sourceIssues"].as_array().unwrap().len(), 1);
    assert_eq!(data["daily"], serde_json::json!([]));
    for key in [
        "sessionTokens",
        "sessionCostUsd",
        "last30DaysTokens",
        "last30DaysCostUsd",
        "totals",
    ] {
        assert!(data[key].is_null(), "{key} must be unknown");
    }
    isolated_local_command("cost", "codex", root)
        .args(["--format", "human", "--no-color"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "Today: unknown (incomplete source)",
        ));
    isolated_local_command("cost", "codex", root)
        .args(["--format", "md"])
        .assert()
        .success()
        .stdout(predicate::str::contains(
            "today: unknown_due_to_incomplete_source",
        ))
        .stdout(predicate::str::contains(
            "last_30d: unknown_due_to_incomplete_source",
        ));
}

#[test]
fn stale_claude_stats_cache_keeps_known_tokens_without_claiming_current_coverage() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let now = chrono::Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let yesterday = (now - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let mut stats = serde_json::json!({
        "version": 1, "lastComputedDate": yesterday, "dailyActivity": [],
        "dailyModelTokens": [{"date": yesterday, "tokensByModel": {"claude-sonnet-4-6": 1_000}}]
    });
    let path = root.join("stats-cache.json");
    fs::write(&path, stats.to_string()).unwrap();
    let stale = isolated_local_json("cost", "claude", root);
    assert_eq!(stale["data"][0]["last30DaysTokens"], 1_000);
    assert!(stale["data"][0]["sessionTokens"].is_null());
    assert!(stale["data"][0]["last30DaysCostUsd"].is_null());
    assert_eq!(
        stale["data"][0]["sourceIssues"].as_array().unwrap().len(),
        1
    );
    let refreshed = isolated_local_json_with("cost", "claude", root, &["--refresh"]);
    assert_eq!(
        refreshed["data"][0]["sourceIssues"],
        stale["data"][0]["sourceIssues"]
    );
    isolated_local_command("cost", "claude", root)
        .args(["--json", "--codexbar"])
        .assert()
        .failure()
        .stdout(predicate::str::contains("[]"))
        .stderr(predicate::str::contains("newer usage is unknown"));

    stats["lastComputedDate"] = serde_json::json!(today);
    fs::write(path, stats.to_string()).unwrap();
    let current = isolated_local_json("cost", "claude", root);
    assert!(current["data"][0]["sourceIssues"].is_null());
    assert_eq!(current["data"][0]["sessionTokens"], 0);
    assert_eq!(current["data"][0]["last30DaysTokens"], 1_000);
    isolated_local_command("cost", "claude", root)
        .args(["--json", "--codexbar"])
        .assert()
        .success();
}

#[test]
fn direct_codex_api_responses_charge_cache_hits_once_across_archive_copies() {
    let temp = tempfile::TempDir::new().unwrap();
    let now = chrono::Utc::now().timestamp();
    let meta = serde_json::json!({"type": "session_meta", "payload": {"id": "direct"}});
    let response = serde_json::json!({"type": "response.completed", "payload": {"response": {
        "object": "response", "id": "resp_one", "model": "gpt-4o", "created_at": now,
        "usage": {"input_tokens": 1000, "output_tokens": 200,
            "input_tokens_details": {"cached_tokens": 800},
            "output_tokens_details": {"reasoning_tokens": 50}}
    }}});
    let chat = serde_json::json!({"object": "chat.completion", "id": "chatcmpl-two",
        "model": "gpt-4o", "created": now, "usage": {"prompt_tokens": 500,
            "prompt_tokens_details": {"cached_tokens": 300}, "completion_tokens": 100}});
    let lines = [meta.to_string(), response.to_string(), chat.to_string()].join("\n");
    for directory in ["sessions", "archived_sessions"] {
        let dir = temp.path().join(directory);
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("rollout.jsonl"), &lines).unwrap();
    }

    let cost = isolated_local_json("cost", "codex", temp.path());
    let data = &cost["data"][0];
    assert_eq!(data["last30DaysTokens"], 1_800);
    // 400 ordinary input at $2.50/M, 1,100 cached at $1.25/M, 300 output at $10/M.
    assert_json_cost(&data["last30DaysCostUsd"], 0.005_375);
    let session = isolated_local_json_with("session", "codex", temp.path(), &["--id", "direct"]);
    let row = &session["sessions"][0];
    assert_eq!(row["input_tokens"], 400);
    assert_eq!(row["cache_read_tokens"], 1_100);
    assert_eq!(row["output_tokens"], 300);
    assert!(row["started_at"].is_string());
    assert_json_cost(&row["total_cost_usd"], 0.005_375);
}

#[test]
fn current_codex_rates_are_shared_by_cost_session_and_budget() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sessions = root.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    write_retained_budget(root, "codex", 10.0);
    let timestamp = chrono::Utc::now().to_rfc3339();
    let mut records = Vec::new();
    for (id, model, input, cached, output) in [
        ("short", "gpt-6.2-sol", 2_000, 1_000, 100),
        ("long", "gpt-6.2-astra", 300_000, 100_000, 1_000),
        ("mini", "gpt-5.4-mini-2026-03-17", 1_000, 400, 100),
    ] {
        records.push(
            serde_json::json!({
                "type": "token_usage_record", "timestamp": timestamp,
                "payload": {"thread_id": "current-prices", "response_id": id,
                    "model": model, "usage": {
                        "input_tokens": input, "cached_input_tokens": cached,
                        "output_tokens": output, "reasoning_output_tokens": 50
                    }}
            })
            .to_string(),
        );
    }
    fs::write(sessions.join("current.jsonl"), records.join("\n")).unwrap();
    // Long Astra input pays $16/M, cached input $0.80/M and output $60/M.
    // The short Sol and mini requests keep their own ordinary tariffs.
    let expected = 3.344_03;
    let cost = isolated_local_json("cost", "codex", root);
    assert_eq!(cost["data"][0]["last30DaysTokens"], 304_200);
    assert_eq!(cost["data"][0]["totals"]["unpricedTokens"], 0);
    assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], expected);
    assert_eq!(
        isolated_local_json("cost", "codex", root)["data"],
        cost["data"],
        "cached reports preserve the verified tariff"
    );
    let session = isolated_local_json_with("session", "codex", root, &["--list"]);
    assert_json_cost(&session["totals"]["totalCostUsd"], expected);
    assert_json_cost(&session["totals"]["fallbackCostUsd"], 0.0);
    let budget = isolated_local_json("budget", "codex", root);
    assert_eq!(budget["health"], "ok");
    assert_json_cost(&budget["providers"][0]["budgets"][0]["spentUsd"], expected);
    isolated_local_command("budget", "codex", root)
        .arg("--check")
        .assert()
        .success();
}

#[test]
fn codex_cache_write_lifetime_uncertainty_requires_custom_prices() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let sessions = root.join("sessions");
    fs::create_dir_all(&sessions).unwrap();
    write_retained_budget(root, "codex", 1.0);
    let timestamp = chrono::Utc::now().to_rfc3339();
    let mut records = Vec::new();
    for (id, input, cached, write) in [
        ("known-read", 2_000, 1_000, 0),
        ("unknown-write", 1_000, 0, 100),
    ] {
        records.push(
            serde_json::json!({
                "type": "token_usage_record", "timestamp": timestamp,
                "payload": {"thread_id": "cache-writes", "response_id": id,
                    "model": "gpt-6.2-sol", "usage": {
                        "input_tokens": input, "cached_input_tokens": cached,
                        "cache_write_input_tokens": write, "output_tokens": 100
                    }}
            })
            .to_string(),
        );
    }
    fs::write(sessions.join("writes.jsonl"), records.join("\n")).unwrap();
    let cost = isolated_local_json("cost", "codex", root);
    assert_eq!(cost["data"][0]["last30DaysTokens"], 3_200);
    assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], 0.003_1);
    assert_eq!(cost["data"][0]["totals"]["unpricedTokens"], 1_100);
    assert_eq!(
        cost["data"][0]["daily"][0]["modelBreakdowns"][0]["unpricedTokens"], 1_100,
        "a priced response must not hide unpriced usage of the same model"
    );
    let schema = serde_json::from_str(include_str!("../schemas/caut-v1.schema.json")).unwrap();
    jsonschema::validator_for(&schema)
        .unwrap()
        .validate(&cost)
        .unwrap();
    isolated_local_command("cost", "codex", root)
        .args(["--json", "--codexbar"])
        .assert()
        .success()
        .stderr(predicate::str::contains("1100 tokens have no price"));
    let session = isolated_local_json_with("session", "codex", root, &["--list"]);
    assert!(session["totals"]["fallbackCostUsd"].as_f64().unwrap() > 0.0);
    let budget = isolated_local_json("budget", "codex", root);
    assert_eq!(budget["health"], "unknown");
    assert_incomplete_budget_cost(&budget, 0.003_1);
    isolated_local_command("budget", "codex", root)
        .arg("--check")
        .assert()
        .failure();

    // The user can provide the applicable write tariff. Each edit must reprice
    // both the cached scan and retained receipts, restoring complete budgets.
    for (write_rate, expected) in [(5, 0.006_4), (7, 0.006_6)] {
        fs::write(root.join("caut-config/pricing.toml"), format!(
            "[models.'gpt-6.2-sol']\ninput_per_million=2\noutput_per_million=10\ncache_read_per_million=0.1\ncache_creation_per_million={write_rate}\n"
        )).unwrap();
        let repriced = isolated_local_json("cost", "codex", root);
        assert_eq!(repriced["data"][0]["totals"]["unpricedTokens"], 0);
        assert_json_cost(&repriced["data"][0]["last30DaysCostUsd"], expected);
        let session = isolated_local_json_with("session", "codex", root, &["--list"]);
        assert_json_cost(&session["totals"]["totalCostUsd"], expected);
        assert_json_cost(&session["totals"]["fallbackCostUsd"], 0.0);
        let budget = isolated_local_json("budget", "codex", root);
        assert_eq!(budget["health"], "ok");
        assert_json_cost(&budget["providers"][0]["budgets"][0]["spentUsd"], expected);
        isolated_local_command("budget", "codex", root)
            .arg("--check")
            .assert()
            .success();
    }
}

#[test]
fn observed_codex_service_tiers_survive_archive_and_tierless_replays() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = root.join("sessions/tiers.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_retained_budget(root, "codex", 1.0);
    let now = chrono::Utc::now();
    let native = serde_json::json!({
        "type": "token_usage_record", "timestamp": now.to_rfc3339(),
        "payload": {"thread_id": "tiers", "response_id": "resp_priority",
            "model": "gpt-6.2-sol", "usage": {"input_tokens": 2_000,
                "cached_input_tokens": 1_000, "output_tokens": 100}}
    });
    let standard = serde_json::json!({
        "type": "response.completed", "payload": {"response": {
            "object": "response", "id": "resp_standard", "created_at": now.timestamp(),
            "model": "gpt-6.2-sol", "service_tier": "default",
            "usage": {"input_tokens": 500, "output_tokens": 100}
        }}
    });
    let original = format!("{native}\n{standard}\n");
    fs::write(&path, &original).unwrap();
    // Older retained receipts without a returned tier keep Standard estimates.
    let initial = isolated_local_json("cost", "codex", root);
    assert_json_cost(&initial["data"][0]["last30DaysCostUsd"], 0.005_1);
    assert_eq!(initial["data"][0]["totals"]["unpricedTokens"], 0);

    let returned = serde_json::json!({
        "type": "response.completed", "payload": {"response": {
            "object": "response", "id": "resp_priority", "created_at": now.timestamp(),
            "model": "gpt-6.2-sol", "service_tier": "priority", "usage": {
                "input_tokens": 1_000, "output_tokens": 50,
                "input_tokens_details": {"cached_tokens": 500}
            }
        }}
    });
    fs::write(&path, format!("{original}{returned}\n")).unwrap();
    let assert_unknown = || {
        let cost = isolated_local_json("cost", "codex", root);
        assert_eq!(cost["data"][0]["last30DaysTokens"], 2_700);
        assert_eq!(cost["data"][0]["totals"]["unpricedTokens"], 2_100);
        assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], 0.002);
        let session = isolated_local_json_with("session", "codex", root, &["--list"]);
        assert!(session["totals"]["fallbackCostUsd"].as_f64().unwrap() > 0.0);
        let budget = isolated_local_json("budget", "codex", root);
        assert_eq!(budget["health"], "unknown");
        assert_incomplete_budget_cost(&budget, 0.002);
        isolated_local_command("budget", "codex", root)
            .arg("--check")
            .assert()
            .failure();
    };
    assert_unknown();

    // One tariff for the model cannot price its mixed standard/priority usage.
    fs::write(root.join("caut-config/pricing.toml"),
        "[models.'gpt-6.2-sol']\ninput_per_million=2\noutput_per_million=10\ncache_read_per_million=0.1\ncache_creation_per_million=2.5\n"
    ).unwrap();
    assert_unknown();
    fs::rename(&path, root.join("saved-native.backup")).unwrap();
    assert_unknown();
    // Replaying a tier-less copy must not erase the archived returned tier.
    fs::write(&path, original).unwrap();
    assert_unknown();
}

fn write_codex_tier_receipts(root: &Path) -> PathBuf {
    let path = root.join("sessions/returned-tiers.jsonl");
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let now = chrono::Utc::now().timestamp();
    let mut records = Vec::new();
    for (tier, model, input, cached, output) in [
        ("default", "gpt-6.2-sol", 500, 0, 100),
        ("priority", "gpt-6.2-sol-2026-12-01", 2_000, 1_000, 100),
        ("flex", "gpt-6.2-sol", 1_000, 400, 100),
    ] {
        records.push(
            serde_json::json!({
                "type": "response.completed", "payload": {"response": {
                    "object": "response", "id": format!("resp_{tier}"), "created_at": now,
                    "model": model, "service_tier": tier, "usage": {
                        "input_tokens": input, "output_tokens": output,
                        "input_tokens_details": {"cached_tokens": cached}
                    }
                }}
            })
            .to_string(),
        );
    }
    fs::write(&path, records.join("\n")).unwrap();
    path
}

fn assert_codex_tier_coverage(root: &Path, expected: f64, unpriced: i64, source_complete: bool) {
    let cost = isolated_local_json("cost", "codex", root);
    let data = &cost["data"][0];
    assert_eq!(data["last30DaysTokens"], 3_800);
    assert_eq!(data["totals"]["unpricedTokens"], unpriced);
    assert_json_cost(&data["last30DaysCostUsd"], expected);
    if source_complete {
        assert!(data["sourceIssues"].is_null());
    } else {
        assert!(
            data["sourceIssues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| { issue.as_str().unwrap().contains("retained in history") })
        );
    }
    let models = data["daily"][0]["modelBreakdowns"].as_array().unwrap();
    assert_eq!(
        models.len(),
        1,
        "all tiers share one normalized model family"
    );
    assert_eq!(models[0]["totalTokens"], 3_800);
    assert_json_cost(&models[0]["cost"], expected);
    assert_eq!(models[0]["unpricedTokens"].as_i64().unwrap_or(0), unpriced);
    let session = isolated_local_json_with("session", "codex", root, &["--list"]);
    assert_eq!(session["coverageComplete"], source_complete);
    let budget = isolated_local_json("budget", "codex", root);
    let mut check = isolated_local_command("budget", "codex", root);
    check.arg("--check");
    if unpriced == 0 {
        assert_json_cost(&session["totals"]["totalCostUsd"], expected);
        assert_json_cost(&session["totals"]["fallbackCostUsd"], 0.0);
    } else {
        assert!(session["totals"]["fallbackCostUsd"].as_f64().unwrap() > 0.0);
    }
    if unpriced == 0 && source_complete {
        assert_eq!(budget["health"], "ok");
        assert_eq!(
            budget["providers"][0]["budgets"][0]["coverageComplete"],
            true
        );
        assert_json_cost(&budget["providers"][0]["budgets"][0]["spentUsd"], expected);
        check.assert().success();
    } else {
        assert_eq!(budget["health"], "unknown");
        assert_incomplete_budget_cost(&budget, expected);
        check.assert().failure();
    }
}

#[test]
fn applicable_tier_tariffs_reprice_retained_costs_sessions_and_budgets() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let log = write_codex_tier_receipts(root);
    write_retained_budget(root, "codex", 1.0);
    assert_codex_tier_coverage(root, 0.002, 3_200, true);

    let pricing = root.join("caut-config/pricing.toml");
    let standard = "[models.'gpt-6.2-sol']\ninput_per_million=2\noutput_per_million=10\ncache_read_per_million=0.1\ncache_creation_per_million=2.5\n";
    let priority = "[service_tiers.priority.models.'GPT-6.2-SOL']\ninput_per_million=4\noutput_per_million=20\ncache_read_per_million=0.2\ncache_creation_per_million=5\n";
    let flex = "[service_tiers.flex.models.'gpt-6.2-sol']\ninput_per_million=1\noutput_per_million=5\ncache_read_per_million=0.05\ncache_creation_per_million=1.25\n";
    fs::write(&pricing, standard).unwrap();
    // A model-only override cannot certify mixed Standard/Priority/Flex spend.
    assert_codex_tier_coverage(root, 0.002, 3_200, true);

    // Both tiers need applicable tariffs before the budget can be complete.
    fs::write(&pricing, format!("{standard}{priority}")).unwrap();
    assert_codex_tier_coverage(root, 0.0082, 1_100, true);
    fs::write(&pricing, format!("{standard}{priority}{flex}")).unwrap();
    assert_codex_tier_coverage(root, 0.009_32, 0, true);
    let complete = isolated_local_json("cost", "codex", root);
    assert_eq!(
        complete["data"],
        isolated_local_json("cost", "codex", root)["data"],
        "unchanged applicable rates may reuse a cached report"
    );

    // Retained receipts reprice without --refresh, but the missing native logs
    // still prevent those known subtotals from certifying safe budget headroom.
    let backup = root.join("native-logs.backup");
    fs::rename(&log, &backup).unwrap();
    assert_codex_tier_coverage(root, 0.009_32, 0, false);
    let changed_priority = priority.replace("input_per_million=4", "input_per_million=6");
    fs::write(&pricing, format!("{standard}{changed_priority}{flex}")).unwrap();
    assert_codex_tier_coverage(root, 0.011_32, 0, false);
    fs::write(&pricing, standard).unwrap();
    assert_codex_tier_coverage(root, 0.002, 3_200, false);
    fs::rename(&pricing, root.join("disabled-pricing.backup")).unwrap();
    assert_codex_tier_coverage(root, 0.002, 3_200, false);
    fs::rename(&backup, &log).unwrap();
    assert_codex_tier_coverage(root, 0.002, 3_200, true);
    fs::write(&pricing, format!("{standard}{priority}{flex}")).unwrap();
    assert_codex_tier_coverage(root, 0.009_32, 0, true);
}

#[test]
fn codex_native_response_records_reconcile_mixed_and_partial_archive_copies() {
    let temp = tempfile::TempDir::new().unwrap();
    let now = chrono::Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let yesterday = (now - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let day_start = format!("{today}T00:00:00Z");
    let day_end = format!(
        "{}T00:00:00Z",
        (now + chrono::Duration::days(1)).format("%Y-%m-%d")
    );
    let fixture = include_str!("fixtures/cost/codex/response_records.jsonl")
        .replace("2026-11-19", "YESTERDAY")
        .replace("2026-11-20", &today)
        .replace("YESTERDAY", &yesterday);
    let lines: Vec<_> = fixture
        .lines()
        .map(|line| {
            (
                line,
                serde_json::from_str::<serde_json::Value>(line).unwrap(),
            )
        })
        .collect();
    let records = lines
        .iter()
        .filter(|(_, value)| value["type"] == "token_usage_record")
        .map(|(line, _)| *line)
        .collect::<Vec<_>>()
        .join("\n");
    let summaries = lines
        .iter()
        .filter(|(_, value)| value["type"] != "token_usage_record")
        .map(|(line, _)| *line)
        .collect::<Vec<_>>()
        .join("\n");
    let archives = temp.path().join("archived_sessions");
    let sessions = temp.path().join("sessions");
    fs::create_dir_all(&archives).unwrap();
    fs::create_dir_all(&sessions).unwrap();
    // The full copy is discovered last, after the two previously disconnected
    // identities have already been observed independently.
    fs::write(archives.join("a-summaries.jsonl"), summaries).unwrap();
    fs::write(archives.join("b-records.jsonl"), records).unwrap();
    fs::write(sessions.join("z-full.jsonl"), fixture).unwrap();

    let cost = isolated_local_json("cost", "codex", temp.path());
    assert_eq!(cost["errors"], serde_json::json!([]));
    let data = &cost["data"][0];
    assert_eq!(data["last30DaysTokens"], 3_280);
    assert_json_cost(&data["last30DaysCostUsd"], 0.006_915);
    assert_eq!(
        data["sessionTokens"], 1_530,
        "cross-midnight summaries keep their response's date"
    );
    assert_json_cost(&data["sessionCostUsd"], 0.001_29);
    assert_eq!(
        isolated_local_json("cost", "codex", temp.path())["data"][0],
        *data,
        "cached accounting must agree with the initial scan"
    );

    let session = isolated_local_json_with("session", "codex", temp.path(), &["--list"]);
    assert_eq!(session["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(session["totals"]["totalInputTokens"], 1_900);
    assert_eq!(session["totals"]["totalOutputTokens"], 480);
    assert_json_cost(&session["totals"]["totalCostUsd"], 0.006_915);
    let row = &session["sessions"][0];
    assert_eq!(row["session_id"], "modern");
    assert_eq!(row["project_path"], "/work/app");
    assert_eq!(row["cache_read_tokens"], 900);
    let day_session = isolated_local_json_with(
        "session",
        "codex",
        temp.path(),
        &["--since", &day_start, "--until", &day_end],
    );
    assert_eq!(day_session["totals"]["totalInputTokens"], 900);
    assert_eq!(day_session["totals"]["totalOutputTokens"], 230);
    assert_json_cost(&day_session["totals"]["totalCostUsd"], 0.001_29);
    let since = format!("{yesterday}T00:00:00Z");
    let models = isolated_local_json_with(
        "session",
        "codex",
        temp.path(),
        &["--by-model", "--since", &since, "--until", &day_end],
    );
    let rows = models["models"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    let model = |name: &str| rows.iter().find(|row| row["model"] == name).unwrap();
    let gpt4o = model("gpt-4o");
    assert_eq!(gpt4o["responseCount"], 3);
    assert_json_cost(&gpt4o["totalCostUsd"], 0.006_675);
    let mini = model("gpt-4o-mini");
    assert_eq!(
        mini["responseCount"], 1,
        "distinct equal-sized responses retain their actual model"
    );
    assert_json_cost(&mini["totalCostUsd"], 0.000_24);
}

#[test]
fn codex_local_cost_and_session_agree_with_archived_replays() {
    let temp = tempfile::TempDir::new().unwrap();
    let sessions = temp.path().join("sessions");
    let archives = temp.path().join("archived_sessions");
    fs::create_dir_all(&sessions).unwrap();
    fs::create_dir_all(&archives).unwrap();
    let now = chrono::Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let yesterday = (now - chrono::Duration::days(1))
        .format("%Y-%m-%d")
        .to_string();
    let fixture = include_str!("fixtures/cost/codex/token_usage.jsonl")
        .replace("2026-11-19", "YESTERDAY")
        .replace("2026-11-20", &today)
        .replace("YESTERDAY", &yesterday);
    fs::write(sessions.join("rollout.jsonl"), &fixture).unwrap();
    fs::write(archives.join("renamed-copy.jsonl"), &fixture).unwrap();
    fs::write(
        temp.path().join("history.jsonl"),
        "{\"text\":\"not billing\"}\n",
    )
    .unwrap();

    let cost = isolated_local_json("cost", "codex", temp.path());
    assert_eq!(cost["errors"], serde_json::json!([]));
    assert_eq!(cost["data"].as_array().unwrap().len(), 1);
    let data = &cost["data"][0];
    assert_eq!(data["last30DaysTokens"], 3_350);
    assert_eq!(data["sessionTokens"], 2_150);
    assert_json_cost(&data["last30DaysCostUsd"], 0.006_925);
    assert_json_cost(&data["sessionCostUsd"], 0.002_675);

    let compatibility = isolated_local_json_with("cost", "codex", temp.path(), &["--codexbar"]);
    assert_eq!(compatibility.as_array().unwrap().len(), 1);
    let row = &compatibility[0];
    assert_eq!(row["last30DaysTokens"], data["last30DaysTokens"]);
    assert_json_cost(&row["last30DaysCostUSD"], 0.006_925);
    assert_json_cost(&row["sessionCostUSD"], 0.002_675);
    assert_json_cost(&row["totals"]["totalCost"], 0.006_925);
    assert!(row.get("sessionCostUsd").is_none());
    assert_eq!(row["daily"][0]["totalCost"], data["daily"][0]["totalCost"]);
    let model = &row["daily"][0]["modelBreakdowns"][0];
    assert!(model["modelName"].is_string());
    assert!(model["cost"].is_number());
    assert!(model.get("totalTokens").is_none());

    // Compare complete sessions with the 30-day cost total. The default session
    // report deliberately includes only usage recorded in the last 24 hours.
    let session = isolated_local_json_with("session", "codex", temp.path(), &["--list"]);
    let rows = session["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "one row per metadata id, not per file");
    assert_eq!(session["totals"]["sessionCount"], 2);
    assert_eq!(session["totals"]["totalInputTokens"], 2_100);
    assert_eq!(session["totals"]["totalOutputTokens"], 550);
    assert_json_cost(&session["totals"]["totalCostUsd"], 0.006_925);
    let first = rows
        .iter()
        .find(|s| s["session_id"] == "session-a")
        .unwrap();
    assert_eq!(first["input_tokens"], 1_400);
    assert_eq!(first["output_tokens"], 500);
    assert_eq!(first["cache_read_tokens"], 600);
    assert_json_cost(&first["total_cost_usd"], 0.00455);
}

#[test]
fn session_cli_filters_resumed_usage_and_groups_projects_after_deduplication() {
    let temp = tempfile::TempDir::new().unwrap();
    let logs = temp.path().join("projects/project");
    fs::create_dir_all(&logs).unwrap();
    let record = |session, id, project, timestamp, input| {
        serde_json::json!({
            "type": "assistant", "sessionId": session, "requestId": id,
            "cwd": project, "timestamp": timestamp,
            "message": {"id": id, "model": "claude-sonnet-4-6", "usage": {
                "input_tokens": input, "output_tokens": 100, "cache_read_input_tokens": 50
            }}
        })
        .to_string()
    };
    let fixture = [
        record("resumed", "old", "/work/a", "2026-11-19T23:59:59Z", 90_000),
        record("resumed", "first", "/work/a", "2026-11-20T00:00:00Z", 1_000),
        record(
            "resumed",
            "second",
            "/work/a",
            "2026-11-20T12:00:00Z",
            2_000,
        ),
        record("other", "third", "/work/b", "2026-11-20T12:00:00Z", 500),
        record("resumed", "end", "/work/a", "2026-11-21T00:00:00Z", 80_000),
    ]
    .join("\n");
    fs::write(logs.join("active.jsonl"), &fixture).unwrap();
    fs::write(logs.join("copied.jsonl"), &fixture).unwrap();

    let output = isolated_local_json_with(
        "session",
        "claude",
        temp.path(),
        &[
            "--by-project",
            "--since",
            "2026-11-20T00:00:00Z",
            "--until",
            "2026-11-21T00:00:00Z",
        ],
    );
    assert_eq!(output["period"]["startInclusive"], "2026-11-20T00:00:00Z");
    assert_eq!(output["period"]["endExclusive"], "2026-11-21T00:00:00Z");
    assert_eq!(output["sessions"].as_array().unwrap().len(), 2);
    assert_eq!(output["totals"]["sessionCount"], 2);
    assert_eq!(output["totals"]["totalInputTokens"], 3_500);
    assert_eq!(output["totals"]["totalOutputTokens"], 300);
    assert_eq!(output["totals"]["totalCacheReadTokens"], 150);
    assert_json_cost(&output["totals"]["totalCostUsd"], 0.015_045);
    let projects = output["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 2);
    assert_eq!(projects[0]["projectPath"], "/work/a");
    assert_eq!(projects[0]["totalInputTokens"], 3_000);
    assert_json_cost(&projects[0]["totalCostUsd"], 0.012_03);
    assert_eq!(projects[1]["projectPath"], "/work/b");
    assert_json_cost(&projects[1]["totalCostUsd"], 0.003_015);
}

fn write_temporal_activity_fixture(root: &Path) {
    let logs = root.join("projects/activity");
    fs::create_dir_all(&logs).unwrap();
    let records = [
        (
            "known",
            Some("2026-11-20T10:00:00Z"),
            "claude-sonnet-4-6",
            1_000,
        ),
        (
            "unknown",
            Some("2026-11-20T11:00:00Z"),
            "unpriced-test-model",
            2_000,
        ),
        ("undated", None, "claude-sonnet-4-6", 90_000),
    ]
    .map(|(id, at, model, input)| {
        serde_json::json!({
            "type": "assistant", "sessionId": "activity", "requestId": id,
            "timestamp": at, "cwd": "/work/activity",
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": input, "output_tokens": 100, "cache_read_input_tokens": 50
            }}
        })
        .to_string()
    })
    .join("\n");
    fs::write(logs.join("active.jsonl"), &records).unwrap();
    fs::write(logs.join("archive.jsonl"), &records).unwrap();
}

#[test]
fn session_cli_time_activity_keeps_dated_receipts_and_pricing_coverage_separate() {
    let temp = tempfile::tempdir().unwrap();
    write_temporal_activity_fixture(temp.path());
    let period = [
        "--since",
        "2026-11-20T00:00:00Z",
        "--until",
        "2026-11-21T00:00:00Z",
    ];
    for grouping in ["hour", "weekday"] {
        let mut args = vec!["--by-time", grouping];
        args.extend(period);
        let output = isolated_local_json_with("session", "claude", temp.path(), &args);
        assert_eq!(output["coverageComplete"], false);
        assert_eq!(output["totals"]["sessionCount"], 1);
        assert_eq!(output["totals"]["totalInputTokens"], 3_000);
        assert_eq!(output["totals"]["totalOutputTokens"], 200);
        assert_eq!(output["totals"]["totalCacheReadTokens"], 100);
        assert_json_cost(&output["totals"]["totalCostUsd"], 0.012_03);
        assert_json_cost(&output["totals"]["fallbackCostUsd"], 0.007_515);
        let activity = &output["activity"];
        assert_eq!(activity["groupBy"], grouping);
        assert_eq!(activity["timezone"], "UTC");
        assert_eq!(activity["undatedResponseCount"], 1);
        let buckets = activity["buckets"].as_array().unwrap();
        assert_eq!(
            buckets
                .iter()
                .map(|row| row["responseCount"].as_u64().unwrap())
                .sum::<u64>(),
            2
        );
        assert_eq!(
            buckets
                .iter()
                .map(|row| row["totalTokens"].as_i64().unwrap())
                .sum::<i64>(),
            3_300
        );
        let known: f64 = buckets
            .iter()
            .map(|row| row["knownCostUsd"].as_f64().unwrap())
            .sum();
        assert!((known - 0.004_515).abs() < 1e-12);
        assert_eq!(buckets.last().unwrap()["pricingComplete"], false);
        if grouping == "hour" {
            assert_eq!(buckets.len(), 2);
            assert_eq!(buckets[0]["label"], "10:00");
            assert_eq!(buckets[1]["label"], "11:00");
            assert_eq!(buckets[0]["sessionCount"], 1);
            assert_eq!(buckets[1]["sessionCount"], 1);
        } else {
            assert_eq!(buckets.len(), 1);
            assert_eq!(buckets[0]["label"], "Friday");
            assert_eq!(buckets[0]["sessionCount"], 1);
        }
        for format in ["human", "md"] {
            isolated_local_command("session", "claude", temp.path())
                .args(&args)
                .args(["--format", format, "--no-color"])
                .assert()
                .success()
                .stdout(predicate::str::contains("(UTC)"))
                .stdout(predicate::str::contains("observed subtotals"))
                .stdout(predicate::str::contains("fallback"))
                .stdout(predicate::str::contains("omitted 1 response"));
        }
    }
}

#[test]
fn session_cli_can_find_old_sessions_without_misattributing_them_to_today() {
    let temp = tempfile::TempDir::new().unwrap();
    let logs = temp.path().join("sessions");
    fs::create_dir_all(&logs).unwrap();
    let fixture = [
        serde_json::json!({"timestamp": "2020-01-01T12:00:00Z", "type": "session_meta", "payload": {"id": "historic-session", "cwd": "/work/history"}}),
        serde_json::json!({"timestamp": "2020-01-01T12:01:00Z", "model": "gpt-4o", "usage": {"input_tokens": 1_000, "output_tokens": 200}}),
    ].iter().map(serde_json::Value::to_string).collect::<Vec<_>>().join("\n");
    fs::write(logs.join("copied-today.jsonl"), fixture).unwrap();
    let recent = isolated_local_json("session", "codex", temp.path());
    assert_eq!(recent["sessions"], serde_json::json!([]));
    let today = isolated_local_json_with("session", "codex", temp.path(), &["--today"]);
    assert_eq!(today["sessions"], serde_json::json!([]));

    let file = fs::File::options()
        .write(true)
        .open(logs.join("copied-today.jsonl"))
        .unwrap();
    file.set_times(fs::FileTimes::new().set_modified(std::time::SystemTime::UNIX_EPOCH))
        .unwrap();
    let historical =
        isolated_local_json_with("session", "codex", temp.path(), &["--id", "historic"]);
    assert_eq!(historical["sessions"][0]["session_id"], "historic-session");
    assert_json_cost(&historical["sessions"][0]["total_cost_usd"], 0.004_5);
    assert!(historical["period"]["startInclusive"].is_null());
    let listed = isolated_local_json_with("session", "codex", temp.path(), &["--list"]);
    assert_eq!(listed["totals"]["sessionCount"], 1);
    assert_eq!(listed["sessions"][0]["input_tokens"], 1_000);
}

#[test]
fn session_cli_rejects_invalid_ranges_and_unsupported_providers() {
    for args in [
        vec!["--since", "not-a-date"],
        vec!["--since", "2026-11-21", "--until", "2026-11-19"],
        vec!["--provider", "cursor"],
        vec!["--list", "--limit", "0"],
    ] {
        caut_cmd()
            .arg("session")
            .args(args)
            .assert()
            .failure()
            .code(3);
    }
    caut_cmd()
        .args(["session", "--today", "--since", "2026-11-20"])
        .assert()
        .failure();
    caut_cmd()
        .args(["session", "--project", "--list"])
        .assert()
        .failure();
}

#[test]
fn session_reports_recover_damaged_transcripts_and_expose_partial_coverage() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("projects/recovery");
    fs::create_dir_all(&project).unwrap();
    let timestamp = chrono::Utc::now().to_rfc3339();
    let line = |id: &str, input: i64| {
        serde_json::json!({
            "type": "assistant", "sessionId": "recoverable", "requestId": id,
            "timestamp": timestamp, "cwd": "/work/recovery",
            "message": {"id": id, "model": "claude-sonnet-4-6", "usage": {
                "input_tokens": input, "output_tokens": 200
            }}
        })
        .to_string()
    };
    let first = line("first", 1_000);
    let second = line("second", 2_000);
    let complete = format!("{first}\n{second}\n");
    let path = project.join("live.jsonl");
    fs::write(project.join("archive.jsonl"), &complete).unwrap();
    let mut damaged = format!("{first}\ninvalid-json\n").into_bytes();
    damaged.extend_from_slice(&[0xff, b'\n']);
    damaged.extend_from_slice(second.as_bytes());
    fs::write(&path, damaged).unwrap();

    let session = isolated_local_json_with("session", "claude", temp.path(), &["--list"]);
    assert_eq!(session["coverageComplete"], false);
    assert_eq!(session["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(session["totals"]["totalInputTokens"], 3_000);
    assert_eq!(session["totals"]["totalOutputTokens"], 400);
    assert_eq!(session["errors"].as_array().unwrap().len(), 1);
    let cost = isolated_local_json("cost", "claude", temp.path());
    assert_json_cost(
        &session["totals"]["totalCostUsd"],
        cost["data"][0]["last30DaysCostUsd"].as_f64().unwrap(),
    );
    for format in ["human", "md"] {
        isolated_local_command("session", "claude", temp.path())
            .args(["--list", "--format", format, "--no-color"])
            .assert()
            .success()
            .stdout(predicate::str::contains("observed subtotals"));
    }

    fs::write(path, complete).unwrap();
    let repaired = isolated_local_json_with("session", "claude", temp.path(), &["--list"]);
    assert_eq!(repaired["coverageComplete"], true);
    assert!(repaired["errors"].is_null());
    assert_eq!(repaired["totals"], session["totals"]);
}

#[test]
fn modern_claude_local_cost_and_session_merge_complete_usage() {
    let temp = tempfile::TempDir::new().unwrap();
    let project = temp.path().join("projects/-work-project");
    let subagents = project.join("session/subagents");
    fs::create_dir_all(&subagents).unwrap();
    let timestamp = chrono::Utc::now().to_rfc3339();
    let line = |id, model, output, cache_write| {
        serde_json::json!({
            "type": "assistant", "sessionId": "shared-session",
            "cwd": "/work/project", "timestamp": timestamp, "requestId": id,
            "message": {
                "id": id, "model": model,
                "usage": {
                    "input_tokens": 1000, "output_tokens": output,
                    "cache_creation_input_tokens": cache_write,
                    "cache_creation": {"ephemeral_1h_input_tokens": cache_write}
                }
            }
        })
        .to_string()
    };
    fs::write(
        project.join("a-partial.jsonl"),
        line("m1", "claude-sonnet-4-6", 0, 0),
    )
    .unwrap();
    fs::write(
        project.join("z-complete.jsonl"),
        line("m1", "claude-sonnet-4-6", 200, 0),
    )
    .unwrap();
    fs::write(
        subagents.join("agent.jsonl"),
        line("m2", "claude-opus-5-5", 100, 500),
    )
    .unwrap();

    let cost = isolated_local_json("cost", "claude", temp.path());
    assert_eq!(cost["errors"], serde_json::json!([]));
    assert_eq!(cost["data"][0]["last30DaysTokens"], 2_800);
    assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], 0.016);
    let session = isolated_local_json("session", "claude", temp.path());
    let rows = session["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["session_id"], "shared-session");
    assert_eq!(rows[0]["input_tokens"], 2_000);
    assert_eq!(rows[0]["output_tokens"], 300);
    assert_eq!(rows[0]["cache_creation_tokens"], 500);
    assert_json_cost(&rows[0]["total_cost_usd"], 0.016);
}

#[test]
fn codex_missing_local_usage_is_reported_without_fake_zero_tokens() {
    let temp = tempfile::TempDir::new().unwrap();
    fs::write(
        temp.path().join("history.jsonl"),
        "{\"text\":\"only prompt history\"}\n",
    )
    .unwrap();
    let output = isolated_local_command("cost", "codex", temp.path())
        .arg("--json")
        .output()
        .expect("execute missing-usage cost command");
    assert!(
        !output.status.success(),
        "missing usage must report a partial failure"
    );
    assert!(String::from_utf8_lossy(&output.stderr).contains("CAUT-P030"));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["data"], serde_json::json!([]));
    assert!(json["errors"].as_array().unwrap().iter().any(|error| {
        error
            .as_str()
            .is_some_and(|message| message.contains("no Codex usage data found"))
    }));
}

#[cfg(target_os = "linux")]
#[test]
fn cost_reuses_cache_and_honors_refresh_across_cli_invocations() {
    let temp = tempfile::TempDir::new().unwrap();
    let project = temp.path().join("projects/p");
    fs::create_dir_all(&project).unwrap();
    let timestamp = chrono::Utc::now().to_rfc3339();
    let transcript = serde_json::json!({
        "type": "assistant", "sessionId": "s1", "requestId": "r1",
        "timestamp": timestamp,
        "message": {"id": "m1", "model": "claude-sonnet-4-6", "usage": {
            "input_tokens": 1_000, "output_tokens": 200
        }}
    });
    fs::write(project.join("session.jsonl"), transcript.to_string()).unwrap();
    let scan = |refresh| {
        let mut command = caut_cmd();
        command
            .args(["cost", "--provider", "claude", "--json"])
            .env("CLAUDE_CONFIG_DIR", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("caut-config"))
            .env("XDG_CACHE_HOME", temp.path().join("caut-cache"))
            .env("XDG_DATA_HOME", temp.path().join("caut-data"));
        if refresh {
            command.arg("--refresh");
        }
        let output = command.output().unwrap();
        assert!(output.status.success());
        let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(json["errors"], serde_json::json!([]));
        json["data"][0].clone()
    };
    let first = scan(false);
    let cached = scan(false);
    assert_eq!(cached, first, "unchanged inputs should reuse the scan");
    let refreshed = scan(true);
    assert_ne!(refreshed["updatedAt"], first["updatedAt"]);
    assert_eq!(refreshed["last30DaysTokens"], 1_200);
    assert_json_cost(&refreshed["last30DaysCostUsd"], 0.006);
}

#[test]
fn session_by_model_reports_mixed_sessions_and_deduplicated_response_costs() {
    let temp = tempfile::tempdir().unwrap();
    let project = temp.path().join("projects").join("mixed");
    fs::create_dir_all(&project).unwrap();
    let response = |session, id, time, model, input, output| {
        serde_json::json!({
            "type": "assistant", "sessionId": session, "requestId": id,
            "timestamp": time, "cwd": "/work/mixed",
            "message": {"id": id, "model": model, "usage": {
                "input_tokens": input, "output_tokens": output
            }}
        })
        .to_string()
    };
    let first = response(
        "mixed",
        "known",
        "2026-11-20T10:00:00Z",
        "claude-sonnet-4-6",
        1_000,
        0,
    );
    let second = response(
        "mixed",
        "unknown",
        "2026-11-20T10:15:00Z",
        "unpriced-test-model",
        0,
        10_000,
    );
    let third = response(
        "another",
        "known-again",
        "2026-11-20T10:30:00Z",
        "claude-sonnet-4-6",
        2_000,
        0,
    );
    let excluded = response(
        "another",
        "outside",
        "2026-11-20T11:00:00Z",
        "claude-sonnet-4-6",
        100_000,
        0,
    );
    fs::write(
        project.join("live.jsonl"),
        format!("{first}\n{second}\n{third}\n{excluded}\n"),
    )
    .unwrap();
    fs::write(
        project.join("archive.jsonl"),
        format!("{first}\n{second}\n"),
    )
    .unwrap();
    let args = [
        "--by-model",
        "--since",
        "2026-11-20T10:00:00Z",
        "--until",
        "2026-11-20T11:00:00Z",
    ];
    let report = isolated_local_json_with("session", "claude", temp.path(), &args);
    assert_eq!(report["coverageComplete"], true);
    assert_eq!(report["totals"]["sessionCount"], 2);
    assert_eq!(report["models"].as_array().unwrap().len(), 2);
    let unknown = &report["models"][0];
    assert_eq!(unknown["model"], "unpriced-test-model");
    assert_eq!(unknown["responseCount"], 1);
    assert_json_cost(&unknown["fallbackCostUsd"], 0.15);
    let sonnet = &report["models"][1];
    assert_eq!(sonnet["provider"], "claude");
    assert_eq!(sonnet["model"], "claude-sonnet-4-6");
    assert_eq!(sonnet["sessionCount"], 2);
    assert_eq!(sonnet["responseCount"], 2);
    assert_eq!(sonnet["inputTokens"], 3_000);
    assert_json_cost(&sonnet["totalCostUsd"], 0.009);
    assert_json_cost(&report["totals"]["totalCostUsd"], 0.159);
    for format in ["human", "md"] {
        isolated_local_command("session", "claude", temp.path())
            .args(args)
            .args(["--format", format, "--no-color"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Usage by Model"))
            .stdout(predicate::str::contains("includes fallback pricing"));
    }
}

fn gemini_chat_directory(root: &Path) -> (PathBuf, PathBuf) {
    let project = root.join(".gemini/tmp/opaque-project-key");
    let chats = project.join("chats");
    let workspace = root.join("workspace");
    fs::create_dir_all(&chats).unwrap();
    fs::create_dir_all(&workspace).unwrap();
    fs::write(project.join(".project_root"), workspace.to_str().unwrap()).unwrap();
    (chats, workspace)
}

fn write_gemini_journal(path: &Path, records: &[serde_json::Value]) {
    let mut journal = records
        .iter()
        .map(serde_json::Value::to_string)
        .collect::<Vec<_>>()
        .join("\n");
    journal.push('\n');
    fs::write(path, journal).unwrap();
}

fn write_gemini_conversation_forks(
    chats: &Path,
    since: &str,
    until: &str,
    historical: &str,
    subagent_timestamp: &str,
) {
    let first = serde_json::json!({
        "id": "shared-response", "type": "gemini", "timestamp": since,
        "model": "gemini-2.5-flash", "content": "Completed response",
        "tokens": {"input": 1_000, "output": 200, "cached": 400,
            "thoughts": 50, "tool": 100, "total": 1_350}
    });
    let old = serde_json::json!({
        "id": "old-response", "type": "gemini", "timestamp": historical,
        "model": "gemini-2.5-flash",
        "tokens": {"input": 90_000, "output": 0, "cached": 0, "total": 90_000}
    });
    let outside = serde_json::json!({
        "id": "next-day-response", "type": "gemini", "timestamp": until,
        "model": "gemini-2.5-flash",
        "tokens": {"input": 80_000, "output": 0, "cached": 0, "total": 80_000}
    });
    let legacy = serde_json::json!({
        "sessionId": "parent", "projectHash": "opaque-project-key",
        "startTime": historical, "lastUpdated": until,
        "messages": [old, first, outside]
    });
    fs::write(chats.join("legacy.json"), legacy.to_string()).unwrap();
    let mut pending = first.clone();
    pending.as_object_mut().unwrap().remove("tokens");
    write_gemini_journal(
        &chats.join("fork.jsonl"),
        &[
            serde_json::json!({"$set": {
                "sessionId": "fork", "projectHash": "opaque-project-key",
                "startTime": historical, "lastUpdated": since,
                "messages": [pending]
            }}),
            first.clone(),
            first,
            serde_json::json!({"$rewindTo": "earlier-user-message"}),
            serde_json::json!({"$patch": {"removeIds": ["shared-response"]}}),
        ],
    );
    let subagents = chats.join("parent");
    fs::create_dir_all(&subagents).unwrap();
    write_gemini_journal(
        &subagents.join("child.jsonl"),
        &[
            serde_json::json!({
                "sessionId": "child", "projectHash": "opaque-project-key",
                "startTime": since, "lastUpdated": subagent_timestamp
            }),
            serde_json::json!({
                "id": "subagent-response", "type": "gemini",
                "timestamp": subagent_timestamp, "model": "gemini-2.5-pro",
                "tokens": {"input": 2_000, "output": 300, "cached": 1_000,
                    "thoughts": 100, "tool": 0, "total": 2_400}
            }),
        ],
    );
    // Prompt history and other JSON outside chats are not billing transcripts.
    fs::write(
        chats.parent().unwrap().join("logs.json"),
        "not a conversation",
    )
    .unwrap();
}

#[test]
fn gemini_native_conversations_reconcile_forks_subagents_and_billing_windows() {
    let temp = tempfile::tempdir().unwrap();
    let (chats, workspace) = gemini_chat_directory(temp.path());
    let now = chrono::Utc::now();
    let today = now.format("%Y-%m-%d").to_string();
    let since = format!("{today}T00:00:00Z");
    let until = format!(
        "{}T00:00:00Z",
        (now + chrono::Duration::days(1)).format("%Y-%m-%d")
    );
    let historical = (now - chrono::Duration::days(40)).to_rfc3339();
    write_gemini_conversation_forks(
        &chats,
        &since,
        &until,
        &historical,
        &format!("{today}T12:00:00Z"),
    );

    let cost = isolated_local_json("cost", "gemini", temp.path());
    assert_eq!(cost["errors"], serde_json::json!([]));
    let data = &cost["data"][0];
    assert_eq!(data["provider"], "gemini");
    assert_eq!(data["last30DaysTokens"], 3_750);
    assert_eq!(data["sessionTokens"], 3_750);
    // Flash: 700 input, 250 output (including thoughts), 400 cached = $0.000847.
    // Pro: 1,000 input, 400 output, 1,000 cached = $0.005375 at API rates.
    assert_json_cost(&data["last30DaysCostUsd"], 0.006_222);
    assert_json_cost(&data["sessionCostUsd"], 0.006_222);
    assert_eq!(data["totals"]["inputTokens"], 1_700);
    assert_eq!(data["totals"]["outputTokens"], 650);
    assert_eq!(data["totals"]["cacheReadTokens"], 1_400);

    let session = isolated_local_json_with(
        "session",
        "gemini",
        temp.path(),
        &["--by-project", "--since", &since, "--until", &until],
    );
    assert_eq!(session["coverageComplete"], true);
    assert_eq!(session["totals"]["sessionCount"], 2);
    assert_eq!(session["totals"]["totalInputTokens"], 1_700);
    assert_eq!(session["totals"]["totalOutputTokens"], 650);
    assert_eq!(session["totals"]["totalCacheReadTokens"], 1_400);
    assert_eq!(session["totals"]["totalCacheCreationTokens"], 0);
    assert_json_cost(&session["totals"]["totalCostUsd"], 0.006_222);
    assert_json_cost(&session["totals"]["fallbackCostUsd"], 0.0);
    let projects = session["projects"].as_array().unwrap();
    assert_eq!(projects.len(), 1);
    assert_eq!(projects[0]["projectPath"], workspace.to_str().unwrap());
    assert_json_cost(&projects[0]["totalCostUsd"], 0.006_222);

    let models = isolated_local_json_with(
        "session",
        "gemini",
        temp.path(),
        &["--by-model", "--since", &since, "--until", &until],
    );
    let rows = models["models"].as_array().unwrap();
    assert_eq!(rows.len(), 2);
    for (name, expected) in [
        ("gemini-2.5-flash", 0.000_847),
        ("gemini-2.5-pro", 0.005_375),
    ] {
        let row = rows.iter().find(|row| row["model"] == name).unwrap();
        assert_eq!(row["provider"], "gemini");
        assert_eq!(row["responseCount"], 1);
        assert_json_cost(&row["totalCostUsd"], expected);
    }
}

#[test]
fn gemini_cost_cache_invalidates_when_a_journal_appends_completed_responses() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let (chats, _) = gemini_chat_directory(temp.path());
    let timestamp = chrono::Utc::now().to_rfc3339();
    let first = serde_json::json!({
        "id": "first-response", "type": "gemini", "timestamp": timestamp,
        "model": "gemini-2.5-flash",
        "tokens": {"input": 1_000, "output": 200, "cached": 400,
            "thoughts": 50, "tool": 100, "total": 1_350}
    });
    let path = chats.join("live.jsonl");
    write_gemini_journal(
        &path,
        &[
            serde_json::json!({"sessionId": "live", "startTime": timestamp}),
            first.clone(),
        ],
    );
    let initial = isolated_local_json("cost", "gemini", temp.path());
    assert_eq!(initial["data"][0]["last30DaysTokens"], 1_350);
    assert_json_cost(&initial["data"][0]["last30DaysCostUsd"], 0.000_847);
    assert_eq!(
        isolated_local_json("cost", "gemini", temp.path())["data"][0],
        initial["data"][0],
        "unchanged Gemini journals should reuse the cached scan"
    );

    let mut second = first.clone();
    second["id"] = serde_json::json!("second-response");
    let mut journal = fs::OpenOptions::new().append(true).open(path).unwrap();
    // The first record repeats a prior response; an equally sized new response
    // must count separately without waiting for the cache TTL to expire.
    writeln!(journal, "{first}\n{second}").unwrap();
    drop(journal);
    let appended = isolated_local_json("cost", "gemini", temp.path());
    assert_eq!(appended["data"][0]["last30DaysTokens"], 2_700);
    assert_json_cost(&appended["data"][0]["last30DaysCostUsd"], 0.001_694);
    let refreshed = isolated_local_json_with("cost", "gemini", temp.path(), &["--refresh"]);
    assert_eq!(
        refreshed["data"][0]["totals"],
        appended["data"][0]["totals"]
    );
    let session = isolated_local_json_with("session", "gemini", temp.path(), &["--list"]);
    assert_eq!(session["totals"]["sessionCount"], 1);
    assert_eq!(session["totals"]["totalInputTokens"], 1_400);
    assert_eq!(session["totals"]["totalOutputTokens"], 500);
    assert_eq!(session["totals"]["totalCacheReadTokens"], 800);
    assert_json_cost(&session["totals"]["totalCostUsd"], 0.001_694);
}

#[test]
fn gemini_damaged_and_undated_records_preserve_known_subtotals_and_diagnostics() {
    use std::io::Write;

    let temp = tempfile::tempdir().unwrap();
    let (chats, _) = gemini_chat_directory(temp.path());
    let now = chrono::Utc::now();
    let since = (now - chrono::Duration::hours(1)).to_rfc3339();
    let until = (now + chrono::Duration::hours(1)).to_rfc3339();
    let timestamp = now.to_rfc3339();
    let path = chats.join("damaged.jsonl");
    write_gemini_journal(
        &path,
        &[
            serde_json::json!({
                "sessionId": "damaged", "startTime": timestamp, "lastUpdated": timestamp
            }),
            serde_json::json!({
                "id": "dated", "type": "gemini", "timestamp": timestamp,
                "model": "gemini-2.5-flash",
                "tokens": {"input": 1_000, "output": 200, "cached": 400,
                    "thoughts": 50, "tool": 100, "total": 1_350}
            }),
            serde_json::json!({
                "id": "undated", "type": "gemini", "model": "gemini-2.5-flash",
                "tokens": {"input": 1_000, "output": 100, "cached": 0, "total": 1_100}
            }),
            serde_json::json!({
                "id": "impossible", "type": "gemini", "timestamp": timestamp,
                "model": "gemini-2.5-flash",
                "tokens": {"input": 100, "output": 0, "cached": 200, "total": 100}
            }),
        ],
    );
    let mut journal = fs::OpenOptions::new().append(true).open(path).unwrap();
    writeln!(journal, "{{broken").unwrap();
    drop(journal);

    let cost = isolated_local_json("cost", "gemini", temp.path());
    let data = &cost["data"][0];
    assert_eq!(data["last30DaysTokens"], 1_350);
    assert_json_cost(&data["last30DaysCostUsd"], 0.000_847);
    assert_eq!(data["undatedUsage"]["responses"], 1);
    assert_eq!(data["undatedUsage"]["totalTokens"], 1_100);
    assert_json_cost(&data["undatedUsage"]["knownCostUsd"], 0.000_55);
    let issues = data["sourceIssues"].as_array().unwrap();
    assert!(
        issues
            .iter()
            .any(|issue| { issue.as_str().unwrap().contains("malformed JSON") })
    );
    assert!(
        issues
            .iter()
            .any(|issue| { issue.as_str().unwrap().contains("cached tokens exceeding") })
    );
    let bounded = isolated_local_json_with(
        "session",
        "gemini",
        temp.path(),
        &["--since", &since, "--until", &until],
    );
    assert_eq!(bounded["coverageComplete"], false);
    assert_eq!(bounded["totals"]["totalInputTokens"], 700);
    assert_eq!(bounded["totals"]["totalOutputTokens"], 250);
    assert_eq!(bounded["totals"]["totalCacheReadTokens"], 400);
    assert_json_cost(&bounded["totals"]["totalCostUsd"], 0.000_847);
    assert!(
        bounded["errors"]
            .as_array()
            .unwrap()
            .iter()
            .any(|error| { error.as_str().unwrap().contains("without timestamps") })
    );
    let all = isolated_local_json_with("session", "gemini", temp.path(), &["--list"]);
    assert_eq!(all["coverageComplete"], false);
    assert_eq!(all["totals"]["totalInputTokens"], 1_700);
    assert_eq!(all["totals"]["totalOutputTokens"], 350);
    assert_json_cost(&all["totals"]["totalCostUsd"], 0.001_397);
}

#[test]
fn gemini_pending_forks_reconcile_without_hiding_corrupt_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let (chats, _) = gemini_chat_directory(temp.path());
    let complete = serde_json::json!({
        "id": "private-response-identifier", "type": "gemini",
        "timestamp": chrono::Utc::now().to_rfc3339(), "model": "gemini-2.5-flash",
        "tokens": {"input": 1_000, "output": 100, "cached": 0, "total": 1_100}
    });
    let mut pending = complete.clone();
    pending["tokens"] = serde_json::Value::Null;
    fs::write(
        chats.join("archive.json"),
        serde_json::json!({"sessionId": "archive", "messages": [pending]}).to_string(),
    )
    .unwrap();
    let current = chats.join("live.jsonl");
    write_gemini_journal(&current, std::slice::from_ref(&complete));

    let initial = isolated_local_json("cost", "gemini", temp.path());
    assert!(initial["data"][0]["sourceIssues"].is_null());
    assert_eq!(initial["data"][0]["last30DaysTokens"], 1_100);
    assert_json_cost(&initial["data"][0]["last30DaysCostUsd"], 0.000_55);
    let sessions = isolated_local_json_with("session", "gemini", temp.path(), &["--list"]);
    assert_eq!(sessions["coverageComplete"], true);
    assert_json_cost(&sessions["totals"]["totalCostUsd"], 0.000_55);

    let mut damaged = complete.clone();
    damaged["tokens"]["output"] = serde_json::json!("private-invalid-token-count");
    write_gemini_journal(&current, &[complete.clone(), damaged, complete.clone()]);
    let cost = isolated_local_json("cost", "gemini", temp.path());
    let subtotal = &cost["data"][0];
    assert_eq!(subtotal["last30DaysTokens"], 1_100);
    assert_json_cost(&subtotal["last30DaysCostUsd"], 0.000_55);
    assert_eq!(subtotal["sourceIssues"].as_array().unwrap().len(), 1);
    assert!(!cost.to_string().contains("private"));
    assert_eq!(
        isolated_local_json("cost", "gemini", temp.path())["data"][0],
        *subtotal,
        "a cached subtotal must retain corrupted-receipt diagnostics"
    );
    let sessions = isolated_local_json_with("session", "gemini", temp.path(), &["--list"]);
    assert_eq!(sessions["coverageComplete"], false);
    assert_eq!(sessions["errors"].as_array().unwrap().len(), 1);
    assert_json_cost(&sessions["totals"]["totalCostUsd"], 0.000_55);
    assert!(!sessions.to_string().contains("private"));

    // Only an actual source repair removes the damaged receipt. A replay does not.
    write_gemini_journal(&current, std::slice::from_ref(&complete));
    let repaired = isolated_local_json("cost", "gemini", temp.path());
    assert!(repaired["data"][0]["sourceIssues"].is_null());
    assert_eq!(repaired["data"][0]["last30DaysTokens"], 1_100);
    assert_json_cost(&repaired["data"][0]["last30DaysCostUsd"], 0.000_55);
    let sessions = isolated_local_json_with("session", "gemini", temp.path(), &["--list"]);
    assert_eq!(sessions["coverageComplete"], true);
}

fn accounting_record(provider: &str, id: &str, usage: &serde_json::Value) -> serde_json::Value {
    let at = chrono::Utc::now().to_rfc3339();
    if provider == "claude" {
        serde_json::json!({
            "type": "assistant", "sessionId": "accounting", "timestamp": at,
            "requestId": id, "message": {
                "id": id, "model": "claude-sonnet-4-6", "usage": usage
            }
        })
    } else {
        serde_json::json!({
            "type": "response.completed", "timestamp": at,
            "payload": {"response": {
                "object": "response", "id": format!("resp_{id}"),
                "model": "gpt-4o", "usage": usage
            }}
        })
    }
}

fn accounting_log(root: &Path, provider: &str) -> PathBuf {
    let directory = root.join(if provider == "claude" {
        "projects/accounting"
    } else {
        "sessions"
    });
    fs::create_dir_all(&directory).unwrap();
    directory.join("session.jsonl")
}

#[test]
fn invalid_token_counters_preserve_subtotals_and_recover_after_source_repair() {
    let empty: &[serde_json::Value] = &[];
    for provider in ["claude", "codex"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = accounting_log(root, provider);
        let good = accounting_record(
            provider,
            "known",
            &serde_json::json!({"input_tokens": 1_000, "output_tokens": 100}),
        );
        let bad = accounting_record(
            provider,
            "damaged",
            &serde_json::json!({"input_tokens": "private-invalid-counter", "output_tokens": 100}),
        );
        fs::write(&path, format!("{good}\n{bad}\n")).unwrap();

        let cost = isolated_local_json("cost", provider, root);
        let subtotal = &cost["data"][0];
        let expected = if provider == "claude" { 0.0045 } else { 0.0035 };
        assert_eq!(subtotal["last30DaysTokens"], 1_100, "{provider}");
        assert_json_cost(&subtotal["last30DaysCostUsd"], expected);
        assert_ne!(
            subtotal["sourceIssues"].as_array().unwrap().as_slice(),
            empty
        );
        assert!(!cost.to_string().contains("private-invalid-counter"));
        assert_eq!(
            isolated_local_json("cost", provider, root)["data"][0],
            *subtotal,
            "cached scans must retain their source diagnostics"
        );
        let session = isolated_local_json_with("session", provider, root, &["--list"]);
        assert_eq!(session["coverageComplete"], false);
        assert_eq!(session["totals"]["totalInputTokens"], 1_000);
        assert_eq!(session["totals"]["totalOutputTokens"], 100);
        assert_json_cost(&session["totals"]["totalCostUsd"], expected);
        assert_ne!(session["errors"].as_array().unwrap().as_slice(), empty);
        assert!(!session.to_string().contains("private-invalid-counter"));
        isolated_local_command("cost", provider, root)
            .args(["--format", "human", "--no-color"])
            .assert()
            .success()
            .stdout(predicate::str::contains("Incomplete source:"));
        isolated_local_command("cost", provider, root)
            .args(["--format", "md"])
            .assert()
            .success()
            .stdout(predicate::str::contains(
                "period_coverage: observed_subtotals_only",
            ));
        let compatibility = isolated_local_command("cost", provider, root)
            .arg("--codexbar")
            .output()
            .unwrap();
        assert!(!compatibility.status.success());
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&compatibility.stdout).unwrap(),
            serde_json::json!([])
        );

        let repaired = accounting_record(
            provider,
            "damaged",
            &serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
        );
        fs::write(path, format!("{good}\n{repaired}\n")).unwrap();
        let cost = isolated_local_json("cost", provider, root);
        assert!(cost["data"][0]["sourceIssues"].is_null());
        assert_eq!(cost["data"][0]["last30DaysTokens"], 1_100);
        assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], expected);
        let session = isolated_local_json_with("session", provider, root, &["--list"]);
        assert_eq!(session["coverageComplete"], true);
        assert!(session["errors"].is_null());
        assert_json_cost(&session["totals"]["totalCostUsd"], expected);
    }
}

#[test]
fn invalid_token_only_sources_cannot_establish_zero_usage() {
    let empty: &[serde_json::Value] = &[];
    for provider in ["claude", "codex"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let path = accounting_log(root, provider);
        let bad = accounting_record(
            provider,
            "damaged",
            &serde_json::json!({"input_tokens": -1, "output_tokens": 100}),
        );
        fs::write(&path, bad.to_string()).unwrap();
        let cost = isolated_local_json("cost", provider, root);
        let data = &cost["data"][0];
        assert_ne!(data["sourceIssues"].as_array().unwrap().as_slice(), empty);
        for field in [
            "sessionTokens",
            "sessionCostUsd",
            "last30DaysTokens",
            "last30DaysCostUsd",
            "totals",
        ] {
            assert!(data[field].is_null(), "{provider}: {field} must be unknown");
        }
        let zero = accounting_record(
            provider,
            "damaged",
            &serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
        );
        fs::write(path, zero.to_string()).unwrap();
        let cost = isolated_local_json("cost", provider, root);
        assert!(cost["data"][0]["sourceIssues"].is_null());
        assert_eq!(cost["data"][0]["last30DaysTokens"], 0);
    }
}

#[test]
fn repaired_token_counters_do_not_resolve_unidentified_codex_usage() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let path = accounting_log(root, "codex");
    write_retained_budget(root, "codex", 1.0);
    let mut anonymous = accounting_record(
        "codex",
        "anonymous",
        &serde_json::json!({"input_tokens": 1_000, "output_tokens": 100}),
    );
    let response = anonymous["payload"]["response"].as_object_mut().unwrap();
    response.remove("object");
    response.insert("id".into(), serde_json::json!("enclosing-event-id"));
    let damaged = accounting_record(
        "codex",
        "damaged",
        &serde_json::json!({"input_tokens": -1, "output_tokens": 100}),
    );
    fs::write(&path, format!("{anonymous}\n{damaged}\n")).unwrap();
    let before = isolated_local_json("cost", "codex", root);
    assert!(before["data"][0]["sourceIssues"].as_array().unwrap().len() > 1);

    let repaired = accounting_record(
        "codex",
        "damaged",
        &serde_json::json!({"input_tokens": 0, "output_tokens": 0}),
    );
    fs::write(&path, format!("{anonymous}\n{repaired}\n")).unwrap();
    let cost = isolated_local_json("cost", "codex", root);
    let issues = cost["data"][0]["sourceIssues"].as_array().unwrap();
    assert_eq!(
        issues.len(),
        1,
        "the malformed-counter diagnostic should clear"
    );
    assert!(
        issues[0]
            .as_str()
            .unwrap()
            .contains("lack stable billing identities")
    );
    assert_eq!(cost["data"][0]["last30DaysTokens"], 1_100);
    assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], 0.0035);
    let budget = isolated_local_json("budget", "codex", root);
    assert_eq!(budget["health"], "unknown");
    assert_incomplete_budget_cost(&budget, 0.0035);
}

fn retained_usage_fixture(
    root: &Path,
    provider: &str,
    id: &str,
) -> (PathBuf, serde_json::Value, &'static str, f64) {
    let (path, mut record, model, cost) = match provider {
        "gemini" => {
            let (chats, _) = gemini_chat_directory(root);
            (
                chats.join("session.jsonl"),
                serde_json::json!({
                    "id": id, "type": "gemini", "timestamp": chrono::Utc::now(),
                    "model": "gemini-2.5-flash",
                    "tokens": {"input": 1_000, "output": 100, "cached": 0, "total": 1_100}
                }),
                "gemini-2.5-flash",
                0.000_55,
            )
        }
        _ => (
            accounting_log(root, provider),
            accounting_record(
                provider,
                id,
                &serde_json::json!({"input_tokens": 1_000, "output_tokens": 100}),
            ),
            if provider == "claude" {
                "claude-sonnet-4-6"
            } else {
                "gpt-4o"
            },
            if provider == "claude" { 0.0045 } else { 0.0035 },
        ),
    };
    record["content"] = serde_json::json!("private-transcript-never-retained");
    (path, record, model, cost)
}

fn write_retained_budget(root: &Path, provider: &str, limit: f64) {
    let config = root.join("caut-config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("budgets.toml"),
        format!("[settings]\ntimezone='utc'\n[{provider}]\ndaily_cost_usd={limit}\n"),
    )
    .unwrap();
}

fn assert_incomplete_budget_cost(report: &serde_json::Value, expected: f64) {
    let budget = &report["providers"][0]["budgets"][0];
    assert_eq!(budget["coverageComplete"], false);
    assert_json_cost(&budget["knownCostUsd"], expected);
    // A known subtotal must not certify complete spending or safe headroom.
    for field in ["spentUsd", "remainingUsd", "percentUsed"] {
        assert!(budget[field].is_null(), "{field}: {budget}");
    }
}

fn write_codex_homes_config(root: &Path, homes: &[&Path]) {
    let config = root.join("caut-config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        format!(
            "[local_sources]\ncodex_homes={}\n",
            serde_json::to_string(homes).unwrap()
        ),
    )
    .unwrap();
}

fn assert_codex_home_totals(root: &Path, responses: u32, complete: bool) {
    assert_profile_totals(root, "codex", responses, 0.0035, complete);
}

fn assert_profile_totals(root: &Path, provider: &str, responses: u32, price: f64, complete: bool) {
    let expected = f64::from(responses) * price;
    let cost = isolated_local_json("cost", provider, root);
    assert_eq!(cost["data"][0]["last30DaysTokens"], responses * 1_100);
    assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], expected);
    assert_eq!(cost["data"][0]["sourceIssues"].is_null(), complete);
    let session = isolated_local_json_with("session", provider, root, &["--list"]);
    assert_eq!(session["totals"]["totalInputTokens"], responses * 1_000);
    assert_eq!(session["totals"]["totalOutputTokens"], responses * 100);
    assert_json_cost(&session["totals"]["totalCostUsd"], expected);
    assert_eq!(session["coverageComplete"], complete);
    let since = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
    let report = isolated_local_json_with("report", provider, root, &["--since", &since]);
    let totals = &report["data"][0]["current"]["totals"];
    assert_eq!(totals["totalTokens"], responses * 1_100);
    assert_eq!(totals["coverageComplete"], complete);
    assert_json_cost(&totals["knownCostUsd"], expected);
    let budget = isolated_local_json("budget", provider, root);
    assert_eq!(budget["health"], if complete { "ok" } else { "unknown" });
    if complete {
        assert_json_cost(&budget["providers"][0]["budgets"][0]["spentUsd"], expected);
    } else {
        assert_incomplete_budget_cost(&budget, expected);
    }
}

fn compressed_codex_receipts(records: &[serde_json::Value]) -> Vec<u8> {
    use std::io::Write as _;

    let mut encoder = zstd::stream::Encoder::new(Vec::new(), 0).unwrap();
    encoder.include_checksum(true).unwrap();
    for record in records {
        writeln!(encoder, "{record}").unwrap();
    }
    encoder.finish().unwrap()
}

#[test]
fn compressed_codex_receipts_are_ingested_by_each_local_report_before_any_prior_scan() {
    for first_reader in ["cost", "session", "budget", "report"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let extra = root.join("extra profile");
        let (_, first, _, _) = retained_usage_fixture(root, "codex", "first");
        let (_, second, _, _) = retained_usage_fixture(&extra, "codex", "second");
        let archive = root.join("archived_sessions/2026/12");
        fs::create_dir_all(&archive).unwrap();
        fs::write(
            archive.join("session.jsonl.zst"),
            compressed_codex_receipts(std::slice::from_ref(&first)),
        )
        .unwrap();
        // The second selected home includes a replay of the first response.
        // Discovery and billing identity must work across compressed roots too.
        fs::write(
            extra.join("sessions/session.jsonl.zst"),
            compressed_codex_receipts(&[first, second]),
        )
        .unwrap();
        write_codex_homes_config(root, &[&extra]);
        write_retained_budget(root, "codex", 1.0);

        let since = (chrono::Utc::now() - chrono::Duration::days(1)).to_rfc3339();
        let args = if first_reader == "report" {
            vec!["--since", since.as_str()]
        } else {
            Vec::new()
        };
        let initial = isolated_local_json_with(first_reader, "codex", root, &args);
        let observed = match first_reader {
            "cost" => &initial["data"][0]["last30DaysTokens"],
            "session" => &initial["totals"]["totalInputTokens"],
            "budget" => &initial["providers"][0]["budgets"][0]["spentUsd"],
            _ => &initial["data"][0]["current"]["totals"]["totalTokens"],
        };
        match first_reader {
            "session" => assert_eq!(observed, 2_000),
            "budget" => assert_json_cost(observed, 0.007),
            _ => assert_eq!(observed, 2_200),
        }
        assert_codex_home_totals(root, 2, true);
        let connection =
            rusqlite::Connection::open(root.join("caut-data/usage-history.sqlite")).unwrap();
        let documents: String = connection
            .query_row(
                "SELECT group_concat(usage_json) FROM session_usage_archive",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!documents.contains("private-transcript-never-retained"));
    }
}

#[test]
fn codex_compression_and_resumption_keep_cached_totals_and_session_identity() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (plain, first, _, _) = retained_usage_fixture(root, "codex", "first");
    let (_, second, _, _) = retained_usage_fixture(root, "codex", "second");
    let compressed = plain.with_extension("jsonl.zst");
    write_retained_budget(root, "codex", 1.0);
    fs::write(&plain, format!("{first}\n")).unwrap();
    assert_codex_home_totals(root, 1, true);

    fs::write(
        &compressed,
        compressed_codex_receipts(std::slice::from_ref(&first)),
    )
    .unwrap();
    fs::rename(&plain, root.join("original-plain.backup")).unwrap();
    assert_codex_home_totals(root, 1, true);
    let sessions = isolated_local_json_with("session", "codex", root, &["--list"]);
    assert_eq!(sessions["sessions"].as_array().unwrap().len(), 1);
    assert_eq!(sessions["sessions"][0]["session_id"], "session");

    // Native resumption may briefly leave the old compressed sibling behind.
    // The current plain file owns the receipt stream, including new usage.
    fs::write(&plain, format!("{first}\n{second}\n")).unwrap();
    assert_codex_home_totals(root, 2, true);
    fs::write(&compressed, b"stale compressed sibling is unreadable").unwrap();
    assert_codex_home_totals(root, 2, true);
    let resumed = isolated_local_json_with("session", "codex", root, &["--id", "session"]);
    assert_eq!(resumed["sessions"].as_array().unwrap().len(), 1);
    let resumed_session = &resumed["sessions"][0];
    assert_eq!(resumed_session["session_id"], "session");
    assert_eq!(resumed_session["input_tokens"], 2_000);
    assert_eq!(resumed_session["output_tokens"], 200);

    fs::write(&compressed, compressed_codex_receipts(&[first, second])).unwrap();
    fs::rename(&plain, root.join("resumed-plain.backup")).unwrap();
    let archive = root.join("archived_sessions");
    fs::create_dir_all(&archive).unwrap();
    fs::rename(&compressed, archive.join("session.jsonl.zst")).unwrap();
    assert_codex_home_totals(root, 2, true);
    let archived = isolated_local_json_with("session", "codex", root, &["--id", "session"]);
    assert_eq!(archived["sessions"].as_array().unwrap().len(), 1);
    let archived_session = &archived["sessions"][0];
    assert_eq!(
        archived_session["session_id"],
        resumed_session["session_id"]
    );
    assert_eq!(
        archived_session["input_tokens"],
        resumed_session["input_tokens"]
    );
    assert_eq!(
        archived_session["output_tokens"],
        resumed_session["output_tokens"]
    );
}

#[test]
fn damaged_compressed_codex_receipts_preserve_subtotals_and_block_budget_certification() {
    for truncated in [false, true] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (plain, first, _, _) = retained_usage_fixture(root, "codex", "first");
        let (_, second, _, _) = retained_usage_fixture(root, "codex", "second");
        fs::write(&plain, format!("{first}\n")).unwrap();
        let archive = root.join("archived_sessions");
        fs::create_dir_all(&archive).unwrap();
        let path = archive.join("damaged.jsonl.zst");
        let complete = compressed_codex_receipts(std::slice::from_ref(&second));
        let damaged = if truncated {
            complete[..complete.len() / 2].to_vec()
        } else {
            b"private-damaged-compressed-transcript".to_vec()
        };
        fs::write(&path, &damaged).unwrap();
        write_retained_budget(root, "codex", 1.0);

        assert_codex_home_totals(root, 1, false);
        let budget = isolated_local_command("budget", "codex", root)
            .args(["--check", "--json"])
            .output()
            .unwrap();
        assert!(!budget.status.success());
        assert!(!String::from_utf8_lossy(&budget.stdout).contains("private-damaged"));

        fs::write(&path, &complete).unwrap();
        assert_codex_home_totals(root, 2, true);
        // Once observed, the second receipt survives archive corruption. The
        // known subtotal remains visible, while coverage must become incomplete.
        fs::write(&path, damaged).unwrap();
        assert_codex_home_totals(root, 2, false);

        // Native decompression is a repair of the same logical receipt source.
        // A stale damaged compressed sibling cannot keep a repaired source partial.
        fs::write(path.with_extension(""), format!("{second}\n")).unwrap();
        assert_codex_home_totals(root, 2, true);
    }
}

#[test]
fn gemini_profiles_combine_live_and_retained_receipts_without_double_charging() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work profile");
    let (active, first, _, price) = retained_usage_fixture(root, "gemini", "personal");
    let (work, second, _, _) = retained_usage_fixture(&extra, "gemini", "work");
    fs::write(active, first.to_string()).unwrap();
    write_gemini_journal(&work, &[first, second]);
    write_retained_budget(root, "gemini", 1.0);
    let select = |dirs: &[&Path]| {
        fs::write(
            root.join("caut-config/config.toml"),
            format!(
                "[local_sources]\ngemini_config_dirs={}\n",
                serde_json::to_string(dirs).unwrap()
            ),
        )
        .unwrap();
    };
    let work_profile = extra.join(".gemini");
    assert_profile_totals(root, "gemini", 1, price, true);
    select(&[&work_profile, &work_profile]);
    assert_profile_totals(root, "gemini", 2, price, true);
    fs::rename(work, root.join("rotated-journal")).unwrap();
    assert_profile_totals(root, "gemini", 2, price, false);
    select(&[]);
    assert_profile_totals(root, "gemini", 1, price, true);
    select(&[&work_profile]);
    assert_profile_totals(root, "gemini", 2, price, false);
}

fn write_claude_profiles_config(root: &Path, profiles: &[&Path]) {
    let config = root.join("caut-config");
    fs::create_dir_all(&config).unwrap();
    fs::write(
        config.join("config.toml"),
        format!(
            "[local_sources]\nclaude_config_dirs={}\n",
            serde_json::to_string(profiles).unwrap()
        ),
    )
    .unwrap();
}

fn write_current_claude_stats(profile: &Path, tokens: u32) {
    fs::create_dir_all(profile).unwrap();
    let today = chrono::Utc::now().format("%Y-%m-%d").to_string();
    fs::write(
        profile.join("stats-cache.json"),
        serde_json::json!({
            "version": 1, "lastComputedDate": today, "dailyActivity": [],
            "dailyModelTokens": [{"date": today, "tokensByModel": {"claude-sonnet-4-6": tokens}}]
        })
        .to_string(),
    )
    .unwrap();
}

#[test]
fn claude_profiles_reconcile_copies_and_retain_separate_selected_archives() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work profile");
    let (active, first, _, price) = retained_usage_fixture(root, "claude", "personal");
    let (work, second, _, _) = retained_usage_fixture(&extra, "claude", "work");
    fs::write(active, first.to_string()).unwrap();
    fs::write(&work, format!("{first}\n{second}\n")).unwrap();
    write_retained_budget(root, "claude", 1.0);
    assert_profile_totals(root, "claude", 1, price, true);
    write_claude_profiles_config(root, &[&extra, &extra, root]);
    for _ in 0..2 {
        assert_profile_totals(root, "claude", 2, price, true);
    }
    fs::rename(work, root.join("rotated-work-receipts.backup")).unwrap();
    assert_profile_totals(root, "claude", 2, price, false);
    write_claude_profiles_config(root, &[]);
    assert_profile_totals(root, "claude", 1, price, true);
    write_claude_profiles_config(root, &[&extra]);
    assert_profile_totals(root, "claude", 2, price, false);
}

#[cfg(unix)]
fn default_claude_json(command: &str, root: &Path, args: &[&str]) -> serde_json::Value {
    claude_home_json(command, root, None, args)
}

#[cfg(unix)]
fn claude_home_json(
    command: &str,
    root: &Path,
    home: Option<&Path>,
    args: &[&str],
) -> serde_json::Value {
    let mut process = isolated_local_command(command, "claude", root);
    process.env_remove("CLAUDE_CONFIG_DIR").env("HOME", root);
    if let Some(home) = home {
        process.env("CLAUDE_CONFIG_DIR", home);
    }
    let output = process.args(["--json"]).args(args).output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

#[cfg(unix)]
#[test]
fn claude_default_pair_keeps_its_prior_archive_when_other_profiles_are_selected() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = root.join(".claude");
    let extra = root.join("work profile");
    let (active, first, _, price) = retained_usage_fixture(&home, "claude", "personal");
    fs::write(&active, first.to_string()).unwrap();
    write_retained_budget(root, "claude", 1.0);
    let initial = default_claude_json("cost", root, &[]);
    assert_eq!(initial["data"][0]["last30DaysTokens"], 1_100);
    assert!(initial["data"][0]["sourceIssues"].is_null());
    let connection =
        rusqlite::Connection::open(root.join("caut-data/usage-history.sqlite")).unwrap();
    let (scope, roots): (String, String) = connection
        .query_row(
            "SELECT scope_key, roots_json FROM session_usage_scopes WHERE provider='claude'",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    let saved_roots: Vec<PathBuf> = serde_json::from_str(&roots).unwrap();
    assert_eq!(
        saved_roots,
        vec![home.join("projects"), root.join(".config/claude/projects")]
    );
    // The old combined scope must stay reachable after the native file vanishes.
    fs::rename(active, root.join("rotated-personal.backup")).unwrap();
    let (work, second, _, _) = retained_usage_fixture(&extra, "claude", "work");
    fs::write(&work, second.to_string()).unwrap();
    write_claude_profiles_config(root, &[&extra]);
    let combined = default_claude_json("cost", root, &[]);
    assert_eq!(combined["data"][0]["last30DaysTokens"], 2_200);
    assert_json_cost(&combined["data"][0]["last30DaysCostUsd"], 2.0 * price);
    assert!(!combined["data"][0]["sourceIssues"].is_null());
    fs::rename(work, root.join("rotated-work.backup")).unwrap();
    for (profiles, tokens) in [(vec![], 1_000), (vec![extra.as_path()], 2_000)] {
        write_claude_profiles_config(root, &profiles);
        let sessions = default_claude_json("session", root, &["--list"]);
        assert_eq!(sessions["totals"]["totalInputTokens"], tokens);
        assert_eq!(sessions["coverageComplete"], false);
    }
    // The active native login can switch while the old default pair remains
    // selected as extras. A combined archive requires both declared roots.
    let alternate = root.join(".config/claude");
    for (profiles, tokens) in [
        (vec![home.as_path(), alternate.as_path()], 2_200),
        (vec![home.as_path()], 1_100),
        (vec![home.as_path(), alternate.as_path()], 2_200),
    ] {
        write_claude_profiles_config(root, &profiles);
        for _ in 0..2 {
            let cost = claude_home_json("cost", root, Some(&extra), &[]);
            assert_eq!(cost["data"][0]["last30DaysTokens"], tokens);
        }
    }
    let original_scopes: i64 = connection
        .query_row(
            "SELECT count(*) FROM session_usage_scopes WHERE scope_key=?1 AND roots_json=?2",
            rusqlite::params![scope, roots],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(original_scopes, 1);
}

#[cfg(unix)]
#[test]
fn claude_singleton_archive_survives_returning_to_default_pair() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let home = root.join(".claude");
    let alternate = root.join(".config/claude");
    let (path, record, _, _) = retained_usage_fixture(&home, "claude", "personal");
    fs::write(&path, record.to_string()).unwrap();
    let initial = claude_home_json("cost", root, Some(&home), &[]);
    assert_eq!(initial["data"][0]["last30DaysTokens"], 1_100);
    fs::rename(path, root.join("old-personal.backup")).unwrap();
    for _ in 0..2 {
        let restored = default_claude_json("cost", root, &[]);
        assert_eq!(restored["data"][0]["last30DaysTokens"], 1_100);
        assert!(
            !restored["data"][0]["sourceIssues"]
                .to_string()
                .contains("No native")
        );
    }
    let (path, record, _, _) = retained_usage_fixture(&alternate, "claude", "alternate");
    fs::write(&path, record.to_string()).unwrap();
    let combined = default_claude_json("cost", root, &[]);
    assert_eq!(combined["data"][0]["last30DaysTokens"], 2_200);
    fs::rename(path, root.join("old-alternate.backup")).unwrap();
    let sessions = default_claude_json("session", root, &["--list"]);
    assert_eq!(sessions["totals"]["totalInputTokens"], 2_000);
    // The old singleton is still selectable, but the pair's unrelated receipt
    // must not follow it when the alternate root is no longer selected.
    let singleton = claude_home_json("cost", root, Some(&home), &[]);
    assert_eq!(singleton["data"][0]["last30DaysTokens"], 1_100);
    let combined = default_claude_json("cost", root, &[]);
    assert_eq!(combined["data"][0]["last30DaysTokens"], 2_200);
}

#[cfg(unix)]
#[test]
fn claude_default_stats_cache_keeps_native_preference_order() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    write_current_claude_stats(&root.join(".config/claude"), 7_000);
    write_current_claude_stats(&root.join(".claude"), 9_000);
    let cost = default_claude_json("cost", root, &[]);
    assert_eq!(cost["data"][0]["last30DaysTokens"], 7_000);
    assert!(cost["data"][0]["sourceIssues"].is_null());
}

#[test]
fn incomplete_claude_profiles_preserve_receipt_subtotals_and_block_budget_checks() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (path, record, _, price) = retained_usage_fixture(root, "claude", "personal");
    fs::write(path, record.to_string()).unwrap();
    write_retained_budget(root, "claude", 1.0);
    let missing = root.join("missing-profile");
    let invalid = root.join("not-a-directory");
    let stats_only = root.join("stats-only-profile");
    let damaged = root.join("damaged-profile");
    let damaged_log = accounting_log(&damaged, "claude");
    fs::write(&invalid, "private-content-must-not-be-read").unwrap();
    fs::write(&damaged_log, "{private-content-invalid-json\n").unwrap();
    write_current_claude_stats(&stats_only, 7_000);
    for profile in [&missing, &invalid, &stats_only, &damaged] {
        write_claude_profiles_config(root, &[profile]);
        assert_profile_totals(root, "claude", 1, price, false);
        let cost = isolated_local_json("cost", "claude", root);
        let issues = cost["data"][0]["sourceIssues"].to_string();
        assert!(issues.contains(profile.file_name().unwrap().to_str().unwrap()));
        assert!(!cost.to_string().contains("private-content"));
        if profile == &stats_only {
            assert!(issues.contains("stats cache"));
            assert!(issues.contains("excluded from combined receipt totals"));
        }
        isolated_local_command("budget", "claude", root)
            .args(["--check", "--json"])
            .assert()
            .failure();
    }
    let (_, repaired, _, _) = retained_usage_fixture(&damaged, "claude", "recovered");
    fs::write(damaged_log, repaired.to_string()).unwrap();
    assert_profile_totals(root, "claude", 2, price, true);
    write_claude_profiles_config(root, &[]);
    assert_profile_totals(root, "claude", 1, price, true);
}

#[test]
fn independent_claude_stats_caches_do_not_invent_combined_totals() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("stats-only-work");
    write_current_claude_stats(root, 7_000);
    write_current_claude_stats(&extra, 9_000);
    write_claude_profiles_config(root, &[&extra]);
    let combined = isolated_local_json("cost", "claude", root);
    for field in [
        "sessionTokens",
        "last30DaysTokens",
        "last30DaysCostUsd",
        "totals",
    ] {
        assert!(combined["data"][0][field].is_null(), "{field}: {combined}");
    }
    let issues = combined["data"][0]["sourceIssues"].to_string();
    assert!(issues.contains("stats-only-work"));
    assert!(issues.contains("cannot establish combined token or cost totals"));
    // The single-profile fallback remains useful without claiming a token price.
    write_claude_profiles_config(root, &[]);
    let single = isolated_local_json("cost", "claude", root);
    assert_eq!(single["data"][0]["last30DaysTokens"], 7_000);
    assert!(single["data"][0]["last30DaysCostUsd"].is_null());
    assert!(single["data"][0]["sourceIssues"].is_null());
}

#[cfg(unix)]
#[test]
fn claude_profile_aliases_count_live_receipts_once_and_keep_separate_archives() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work");
    let alias = root.join("work-alias");
    let (active, first, _, price) = retained_usage_fixture(root, "claude", "personal");
    fs::write(active, first.to_string()).unwrap();
    let (work, second, _, _) = retained_usage_fixture(&extra, "claude", "work");
    let mut anonymous = second.clone();
    anonymous["requestId"] = serde_json::Value::Null;
    anonymous["message"]["id"] = serde_json::Value::Null;
    fs::write(&work, format!("{second}\n{anonymous}\n")).unwrap();
    std::os::unix::fs::symlink(&extra, &alias).unwrap();
    write_retained_budget(root, "claude", 1.0);
    write_claude_profiles_config(root, &[&extra, &alias]);
    assert_profile_totals(root, "claude", 3, price, false);
    fs::rename(&alias, root.join("alias.backup")).unwrap();
    assert_profile_totals(root, "claude", 3, price, false);
    fs::rename(work, root.join("work-receipts.backup")).unwrap();
    write_claude_profiles_config(root, &[&extra]);
    assert_profile_totals(root, "claude", 2, price, false);
    fs::rename(root.join("alias.backup"), &alias).unwrap();
    write_claude_profiles_config(root, &[&alias]);
    assert_profile_totals(root, "claude", 2, price, false);
}

#[test]
fn codex_additional_homes_share_totals_and_deduplicate_copied_receipts() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work profile");
    let (primary_path, first, _, _) = retained_usage_fixture(root, "codex", "personal");
    fs::write(primary_path, first.to_string()).unwrap();
    let (extra_path, second, _, _) = retained_usage_fixture(&extra, "codex", "work");
    fs::write(extra_path, format!("{first}\n{second}\n")).unwrap();
    write_retained_budget(root, "codex", 1.0);
    // An existing native home is not selected merely because it exists nearby.
    assert_codex_home_totals(root, 1, true);
    write_codex_homes_config(root, &[&extra, &extra, root]);
    assert_codex_home_totals(root, 2, true);
    assert_codex_home_totals(root, 2, true);
    write_codex_homes_config(root, &[]);
    assert_codex_home_totals(root, 1, true);
}

#[test]
fn codex_home_selection_preserves_each_archive_across_add_remove_and_rotation() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work");
    let (primary_path, first, _, _) = retained_usage_fixture(root, "codex", "personal");
    fs::write(&primary_path, first.to_string()).unwrap();
    write_retained_budget(root, "codex", 1.0);
    assert_codex_home_totals(root, 1, true);
    fs::rename(&primary_path, root.join("personal-receipt.backup")).unwrap();
    let (extra_path, second, _, _) = retained_usage_fixture(&extra, "codex", "work");
    fs::write(&extra_path, second.to_string()).unwrap();
    write_codex_homes_config(root, &[&extra]);
    // Adding a home must not strand the default home's existing retained scope.
    assert_codex_home_totals(root, 2, false);
    fs::rename(&extra_path, root.join("work-receipt.backup")).unwrap();
    assert_codex_home_totals(root, 2, false);
    write_codex_homes_config(root, &[]);
    assert_codex_home_totals(root, 1, false);
    write_codex_homes_config(root, &[&extra]);
    assert_codex_home_totals(root, 2, false);
}

#[test]
fn unavailable_codex_homes_preserve_subtotals_without_certifying_budget_headroom() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (path, record, _, _) = retained_usage_fixture(root, "codex", "personal");
    fs::write(path, record.to_string()).unwrap();
    write_retained_budget(root, "codex", 1.0);
    let missing = root.join("missing-home");
    let invalid = root.join("not-a-directory");
    fs::write(&invalid, "private-content-must-not-be-read").unwrap();
    for home in [&missing, &invalid] {
        write_codex_homes_config(root, &[home]);
        assert_codex_home_totals(root, 1, false);
        let cost = isolated_local_json("cost", "codex", root);
        let issues = cost["data"][0]["sourceIssues"].to_string();
        assert!(issues.contains(home.file_name().unwrap().to_str().unwrap()));
        assert!(!cost.to_string().contains("private-content"));
        let check = isolated_local_command("budget", "codex", root)
            .args(["--check", "--json"])
            .output()
            .unwrap();
        assert!(!check.status.success());
    }
    write_codex_homes_config(root, &[]);
    assert_codex_home_totals(root, 1, true);
}

#[cfg(unix)]
#[test]
fn codex_home_aliases_keep_one_live_receipt_and_independent_retained_selection() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work");
    let alias = root.join("work-alias");
    let (path, first, _, _) = retained_usage_fixture(root, "codex", "personal");
    fs::write(path, first.to_string()).unwrap();
    let (extra_path, second, _, _) = retained_usage_fixture(&extra, "codex", "work");
    let mut anonymous = second.clone();
    anonymous["payload"]["response"]["id"] = serde_json::Value::Null;
    fs::write(&extra_path, format!("{second}\n{anonymous}\n")).unwrap();
    std::os::unix::fs::symlink(&extra, &alias).unwrap();
    write_retained_budget(root, "codex", 1.0);
    write_codex_homes_config(root, &[&extra, &alias]);
    // Anonymous receipts are useful live but cannot be retained or billed twice
    // merely because the same physical home has two selected path spellings.
    assert_codex_home_totals(root, 3, false);
    fs::rename(&alias, root.join("alias.backup")).unwrap();
    assert_codex_home_totals(root, 3, false);
    fs::rename(&extra_path, root.join("work-receipt.backup")).unwrap();
    write_codex_homes_config(root, &[&extra]);
    assert_codex_home_totals(root, 2, false);
    fs::rename(root.join("alias.backup"), &alias).unwrap();
    write_codex_homes_config(root, &[&alias]);
    assert_codex_home_totals(root, 2, false);
}

#[cfg(unix)]
#[test]
fn codex_homes_sharing_a_session_directory_do_not_duplicate_anonymous_usage() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work");
    let shared = root.join("shared-sessions-home");
    let (path, first, _, _) = retained_usage_fixture(root, "codex", "personal");
    fs::write(path, first.to_string()).unwrap();
    let (extra_path, second, _, _) = retained_usage_fixture(&extra, "codex", "work");
    let mut anonymous = second.clone();
    anonymous["payload"]["response"]["id"] = serde_json::Value::Null;
    fs::write(&extra_path, format!("{second}\n{anonymous}\n")).unwrap();
    fs::create_dir(&shared).unwrap();
    std::os::unix::fs::symlink(extra.join("sessions"), shared.join("sessions")).unwrap();
    write_retained_budget(root, "codex", 1.0);
    write_codex_homes_config(root, &[&extra, &shared]);
    assert_codex_home_totals(root, 3, false);
    assert_codex_home_totals(root, 3, false);
}

#[cfg(unix)]
#[test]
fn codex_alias_selection_does_not_strand_repaired_source_coverage() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work");
    let alias = root.join("a-work-alias");
    let (path, first, _, _) = retained_usage_fixture(root, "codex", "personal");
    fs::write(path, first.to_string()).unwrap();
    let (extra_path, second, _, _) = retained_usage_fixture(&extra, "codex", "work");
    std::os::unix::fs::symlink(&extra, &alias).unwrap();
    write_retained_budget(root, "codex", 1.0);
    fs::write(&extra_path, format!("{second}\n{{damaged\n")).unwrap();
    write_codex_homes_config(root, &[&alias, &extra]);
    assert_codex_home_totals(root, 2, false);
    // The remaining scope must recognize its own repaired sources after an
    // earlier-sorting alias is deselected.
    fs::write(&extra_path, second.to_string()).unwrap();
    write_codex_homes_config(root, &[&extra]);
    assert_codex_home_totals(root, 2, true);
    // Adding the earlier alias must not substitute its spelling when repairing
    // a diagnostic recorded by a previously standalone home either.
    fs::write(&extra_path, format!("{second}\n{{damaged\n")).unwrap();
    assert_codex_home_totals(root, 2, false);
    fs::write(&extra_path, second.to_string()).unwrap();
    write_codex_homes_config(root, &[&alias, &extra]);
    assert_codex_home_totals(root, 2, true);
}

#[test]
#[allow(clippy::too_many_lines)] // Follow one receipt through all readers, pruning and repricing.
fn retained_receipts_survive_native_log_loss_and_agree_across_all_local_reports() {
    for (provider, first_reader) in [
        ("claude", "cost"),
        ("codex", "session"),
        ("gemini", "budget"),
    ] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (path, first, model, expected) = retained_usage_fixture(root, provider, "first");
        fs::write(&path, first.to_string()).unwrap();
        write_retained_budget(root, provider, 0.0001);

        // Each public reader must ingest before any cost scan can populate the archive.
        isolated_local_json(first_reader, provider, root);
        fs::rename(&path, root.join("saved-native-receipt.backup")).unwrap();
        let initial = isolated_local_json("cost", provider, root);
        assert_eq!(initial["data"][0]["last30DaysTokens"], 1_100);
        assert_json_cost(&initial["data"][0]["last30DaysCostUsd"], expected);
        assert_eq!(
            isolated_local_json("cost", provider, root)["data"],
            initial["data"],
            "unchanged archives still permit cost-cache reuse"
        );

        let retained = isolated_local_json("cost", provider, root);
        assert_eq!(retained["data"][0]["last30DaysTokens"], 1_100);
        assert_json_cost(&retained["data"][0]["last30DaysCostUsd"], expected);
        assert!(
            retained["data"][0]["sourceIssues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| issue.as_str().unwrap().contains("retained"))
        );
        let sessions = isolated_local_json_with("session", provider, root, &["--list"]);
        assert_eq!(sessions["coverageComplete"], false);
        assert_eq!(sessions["totals"]["totalInputTokens"], 1_000);
        assert_json_cost(&sessions["totals"]["totalCostUsd"], expected);
        let budget = isolated_local_json("budget", provider, root);
        assert_eq!(budget["health"], "exceeded");
        assert_incomplete_budget_cost(&budget, expected);

        let (_, second, _, _) = retained_usage_fixture(root, provider, "second");
        fs::write(&path, second.to_string()).unwrap();
        fs::copy(&path, path.with_file_name("fork.jsonl")).unwrap();
        let combined = isolated_local_json("cost", provider, root);
        assert_eq!(combined["data"][0]["last30DaysTokens"], 2_200);
        assert_json_cost(&combined["data"][0]["last30DaysCostUsd"], expected * 2.0);

        // Stored tokens are repriced; historical dollar totals are never frozen.
        fs::write(root.join("caut-config/pricing.toml"), format!(
            "[models.\"{model}\"]\ninput_per_million=10\noutput_per_million=20\ncache_read_per_million=1\ncache_creation_per_million=2\n"
        )).unwrap();
        let repriced = isolated_local_json("cost", provider, root);
        assert_json_cost(&repriced["data"][0]["last30DaysCostUsd"], 0.024);
        let sessions = isolated_local_json_with("session", provider, root, &["--list"]);
        assert_eq!(sessions["totals"]["totalInputTokens"], 2_000);
        assert_eq!(sessions["totals"]["totalOutputTokens"], 200);
        assert_json_cost(&sessions["totals"]["totalCostUsd"], 0.024);
        let budget = isolated_local_json("budget", provider, root);
        assert_incomplete_budget_cost(&budget, 0.024);

        let connection =
            rusqlite::Connection::open(root.join("caut-data/usage-history.sqlite")).unwrap();
        let documents: String = connection
            .query_row(
                "SELECT group_concat(usage_json) FROM session_usage_archive",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!documents.contains("private-transcript-never-retained"));
        drop(connection);

        // A different native source with the same caut DB has a separate archive.
        let other_source = tempfile::tempdir().unwrap();
        let variable = match provider {
            "claude" => "CLAUDE_CONFIG_DIR",
            "codex" => "CODEX_HOME",
            _ => "GEMINI_CLI_HOME",
        };
        let output = isolated_local_command("session", provider, root)
            .args(["--json", "--list"])
            .env(variable, other_source.path())
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let isolated: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(isolated["totals"]["sessionCount"], 0);
        assert_eq!(isolated["sessions"], serde_json::json!([]));
    }
}

#[test]
fn cost_cache_rechecks_wal_receipts_after_corruption_and_repair() {
    for provider in ["claude", "codex", "gemini"] {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let (path, record, _, expected) = retained_usage_fixture(root, provider, "first");
        fs::write(path, record.to_string()).unwrap();
        let initial = isolated_local_json("cost", provider, root);
        assert!(initial["data"][0]["sourceIssues"].is_null());
        let database = root.join("caut-data/usage-history.sqlite");
        let connection = rusqlite::Connection::open(&database).unwrap();
        connection
            .pragma_update(None, "wal_autocheckpoint", 0)
            .unwrap();
        let (document, revision, token): (String, i64, String) = connection
            .query_row(
                "SELECT usage_json, revision, revision_token FROM session_usage_archive
                 JOIN session_usage_scopes USING(scope_key)",
                [],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .unwrap();
        // Hold a connection open so the corruption is committed to the WAL
        // without checkpointing it into the main database file.
        let warm = isolated_local_json("cost", provider, root);
        assert_eq!(
            isolated_local_json("cost", provider, root)["data"],
            warm["data"],
            "a quiet open WAL still permits caching for {provider}"
        );
        let database_before = fs::read(&database).unwrap();
        connection
            .execute("UPDATE session_usage_archive SET usage_json='{}'", [])
            .unwrap();
        assert_eq!(fs::read(&database).unwrap(), database_before);
        let unchanged_revision: (i64, String) = connection
            .query_row(
                "SELECT revision, revision_token FROM session_usage_scopes",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(unchanged_revision, (revision, token));
        let damaged = isolated_local_json("cost", provider, root);
        assert_eq!(damaged["data"][0]["last30DaysTokens"], 1_100);
        assert_json_cost(&damaged["data"][0]["last30DaysCostUsd"], expected);
        assert!(
            damaged["data"][0]["sourceIssues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| issue
                    .as_str()
                    .unwrap()
                    .contains("Cannot reconcile retained session history")),
            "cached healthy totals must not conceal archive corruption for {provider}"
        );
        connection
            .execute(
                "UPDATE session_usage_archive SET usage_json=?1",
                [&document],
            )
            .unwrap();
        drop(connection);
        let repaired = isolated_local_json("cost", provider, root);
        assert!(repaired["data"][0]["sourceIssues"].is_null());
        assert_json_cost(&repaired["data"][0]["last30DaysCostUsd"], expected);
        assert_eq!(
            isolated_local_json("cost", provider, root)["data"],
            repaired["data"],
            "repair must restore normal cache reuse"
        );
    }
}

#[test]
fn cost_cache_reprices_corrected_retained_receipts_without_revision_change() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (path, record, _, _) = retained_usage_fixture(root, "claude", "first");
    fs::write(&path, record.to_string()).unwrap();
    isolated_local_json("cost", "claude", root);
    fs::rename(path, root.join("saved-native-receipt.backup")).unwrap();
    let original = isolated_local_json("cost", "claude", root);
    assert_eq!(original["data"][0]["last30DaysTokens"], 1_100);
    let connection =
        rusqlite::Connection::open(root.join("caut-data/usage-history.sqlite")).unwrap();
    connection
        .execute(
            "UPDATE session_usage_archive SET usage_json=json_set(usage_json, '$.responses[0].tokens.input', 2000)",
            [],
        )
        .unwrap();
    drop(connection);
    let corrected = isolated_local_json("cost", "claude", root);
    assert_eq!(corrected["data"][0]["last30DaysTokens"], 2_100);
    assert_json_cost(&corrected["data"][0]["last30DaysCostUsd"], 0.0075);
    assert_eq!(
        isolated_local_json("cost", "claude", root)["data"],
        corrected["data"]
    );
}

#[test]
fn codex_multi_home_cache_verifies_each_selected_archive() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let extra = root.join("work");
    let (path, first, _, _) = retained_usage_fixture(root, "codex", "personal");
    fs::write(path, first.to_string()).unwrap();
    let (extra_path, second, _, _) = retained_usage_fixture(&extra, "codex", "work");
    fs::write(extra_path, second.to_string()).unwrap();
    write_codex_homes_config(root, &[&extra]);
    let initial = isolated_local_json("cost", "codex", root);
    assert_eq!(initial["data"][0]["last30DaysTokens"], 2_200);
    assert_json_cost(&initial["data"][0]["last30DaysCostUsd"], 0.007);
    assert!(initial["data"][0]["sourceIssues"].is_null());
    assert_eq!(
        isolated_local_json("cost", "codex", root)["data"],
        initial["data"]
    );
    let database = root.join("caut-data/usage-history.sqlite");
    let connection = rusqlite::Connection::open(&database).unwrap();
    connection
        .pragma_update(None, "wal_autocheckpoint", 0)
        .unwrap();
    let documents: Vec<(String, String, i64, String)> = connection
        .prepare("SELECT scope_key,usage_json,revision,revision_token FROM session_usage_archive JOIN session_usage_scopes USING(scope_key) ORDER BY scope_key")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(documents.len(), 2);
    for (scope, document, revision, token) in documents {
        let warm = isolated_local_json("cost", "codex", root);
        assert_eq!(
            isolated_local_json("cost", "codex", root)["data"],
            warm["data"]
        );
        let database_before = fs::read(&database).unwrap();
        connection
            .execute(
                "UPDATE session_usage_archive SET usage_json='{}' WHERE scope_key=?1",
                [&scope],
            )
            .unwrap();
        assert_eq!(fs::read(&database).unwrap(), database_before);
        let unchanged: (i64, String) = connection
            .query_row(
                "SELECT revision,revision_token FROM session_usage_scopes WHERE scope_key=?1",
                [&scope],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .unwrap();
        assert_eq!(unchanged, (revision, token));
        let damaged = isolated_local_json("cost", "codex", root);
        assert_eq!(damaged["data"][0]["last30DaysTokens"], 2_200);
        assert_json_cost(&damaged["data"][0]["last30DaysCostUsd"], 0.007);
        assert!(
            damaged["data"][0]["sourceIssues"]
                .as_array()
                .unwrap()
                .iter()
                .any(|issue| {
                    issue
                        .as_str()
                        .unwrap()
                        .contains("Cannot reconcile retained session history")
                }),
            "neither selected archive may hide behind the other's healthy cache state"
        );
        connection
            .execute(
                "UPDATE session_usage_archive SET usage_json=?1 WHERE scope_key=?2",
                [&document, &scope],
            )
            .unwrap();
        let repaired = isolated_local_json("cost", "codex", root);
        assert!(repaired["data"][0]["sourceIssues"].is_null());
        assert_eq!(
            isolated_local_json("cost", "codex", root)["data"],
            repaired["data"]
        );
    }
}

#[test]
fn archive_failure_preserves_live_subtotals_without_certifying_budget_safety() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (path, record, _, expected) = retained_usage_fixture(root, "claude", "first");
    fs::write(path, record.to_string()).unwrap();
    write_retained_budget(root, "claude", 1.0);
    // A directory in place of the database produces a portable, real open error.
    fs::create_dir_all(root.join("caut-data/usage-history.sqlite")).unwrap();

    let cost = isolated_local_json("cost", "claude", root);
    assert_eq!(cost["data"][0]["last30DaysTokens"], 1_100);
    assert_json_cost(&cost["data"][0]["last30DaysCostUsd"], expected);
    assert!(
        cost["data"][0]["sourceIssues"]
            .as_array()
            .unwrap()
            .iter()
            .any(|issue| {
                issue
                    .as_str()
                    .unwrap()
                    .contains("Cannot reconcile retained session history")
            })
    );
    let sessions = isolated_local_json_with("session", "claude", root, &["--list"]);
    assert_eq!(sessions["coverageComplete"], false);
    assert_json_cost(&sessions["totals"]["totalCostUsd"], expected);
    let budget = isolated_local_json("budget", "claude", root);
    assert_eq!(budget["health"], "unknown");
    assert_incomplete_budget_cost(&budget, expected);
}

#[test]
fn history_prune_previews_and_removes_retained_receipts_and_invalidates_cost_cache() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    let (path, mut old, _, expected) = retained_usage_fixture(root, "claude", "old");
    old["timestamp"] = serde_json::json!(chrono::Utc::now() - chrono::Duration::days(3));
    let (_, new, _, _) = retained_usage_fixture(root, "claude", "new");
    fs::write(&path, format!("{old}\n{new}\n")).unwrap();
    isolated_local_json("cost", "claude", root);
    fs::rename(path, root.join("saved-native-receipts.backup")).unwrap();
    assert_eq!(
        isolated_local_json("cost", "claude", root)["data"][0]["last30DaysTokens"],
        2_200
    );

    for dry_run in [true, false] {
        let mut command = caut_cmd();
        command
            .args(["history", "prune", "--keep-days", "1", "--json"])
            .env("CAUT_DATA_DIR", root.join("caut-data"))
            .env_remove("CAUT_CONFIG")
            .env("CAUT_CONFIG_DIR", root.join("caut-config"));
        if dry_run {
            command.arg("--dry-run");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["data"]["dryRun"], dry_run);
        assert_eq!(report["data"]["sessionReceiptsDeleted"], 1);
        let cost = isolated_local_json("cost", "claude", root);
        let multiplier = if dry_run { 2 } else { 1 };
        assert_eq!(cost["data"][0]["last30DaysTokens"], 1_100 * multiplier);
        assert_json_cost(
            &cost["data"][0]["last30DaysCostUsd"],
            expected * f64::from(multiplier),
        );
    }
    let sessions = isolated_local_json_with("session", "claude", root, &["--list"]);
    assert_eq!(sessions["coverageComplete"], false);
    let expected_time =
        chrono::DateTime::parse_from_rfc3339(new["timestamp"].as_str().unwrap()).unwrap();
    for field in ["started_at", "ended_at"] {
        let actual_time =
            chrono::DateTime::parse_from_rfc3339(sessions["sessions"][0][field].as_str().unwrap())
                .unwrap();
        assert_eq!(actual_time, expected_time);
    }
    assert_json_cost(&sessions["totals"]["totalCostUsd"], expected);
}
