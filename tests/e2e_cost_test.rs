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
    let output = caut_cmd()
        .args([command, "--provider", provider, "--json"])
        .env("CODEX_HOME", root)
        .env("CLAUDE_CONFIG_DIR", root)
        .env("XDG_CONFIG_HOME", root.join("caut-config"))
        .env("XDG_CACHE_HOME", root.join("caut-cache"))
        .env("XDG_DATA_HOME", root.join("caut-data"))
        .output()
        .expect("execute isolated local command");
    assert!(
        output.status.success(),
        "{command} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).expect("valid command JSON")
}

fn assert_json_cost(value: &serde_json::Value, expected: f64) {
    let actual = value.as_f64().expect("numeric cost");
    assert!((actual - expected).abs() < 1e-12, "{actual} != {expected}");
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
    assert!(cost["errors"].as_array().unwrap().is_empty());
    assert_eq!(cost["data"].as_array().unwrap().len(), 1);
    let data = &cost["data"][0];
    assert_eq!(data["last30DaysTokens"], 3_350);
    assert_eq!(data["sessionTokens"], 2_150);
    assert_json_cost(&data["last30DaysCostUsd"], 0.006925);
    assert_json_cost(&data["sessionCostUsd"], 0.002675);

    let session = isolated_local_json("session", "codex", temp.path());
    let rows = session["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 2, "one row per metadata id, not per file");
    assert_eq!(session["totals"]["sessionCount"], 2);
    assert_eq!(session["totals"]["totalInputTokens"], 2_100);
    assert_eq!(session["totals"]["totalOutputTokens"], 550);
    assert_json_cost(&session["totals"]["totalCostUsd"], 0.006925);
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
    assert!(cost["errors"].as_array().unwrap().is_empty());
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
    let json = isolated_local_json("cost", "codex", temp.path());
    assert!(json["data"].as_array().unwrap().is_empty());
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
        assert!(json["errors"].as_array().unwrap().is_empty());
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
