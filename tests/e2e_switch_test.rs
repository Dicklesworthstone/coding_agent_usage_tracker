//! The saved-credential switch audit through real CLI commands.

use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use serde_json::Value;

const FIRST_TOKEN: &str = "first-private-test-credential-123456";
const SECOND_TOKEN: &str = "second-private-test-credential-654321";

fn history(root: &Path) -> PathBuf {
    root.join("data/usage-history.sqlite")
}

fn run(root: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_caut"))
        .args(args)
        .env("CAUT_DATA_DIR", root.join("data"))
        .env("CAUT_CONFIG_DIR", root.join("config"))
        .env("CAUT_CACHE_DIR", root.join("cache"))
        .env_remove("CAUT_CONFIG")
        .env("NO_COLOR", "1")
        .output()
        .unwrap()
}

fn success(root: &Path, args: &[&str]) -> Output {
    let output = run(root, args);
    assert!(
        output.status.success(),
        "{args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    output
}

fn log(root: &Path, extra: &[&str]) -> Value {
    let mut args = vec!["switch", "log", "--json"];
    args.extend_from_slice(extra);
    let output = success(root, &args);
    let json: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["schemaVersion"], "caut.v1");
    assert_eq!(json["command"], "switch log");
    json
}

fn add(root: &Path, provider: &str, label: &str, token: &str) {
    success(
        root,
        &[
            "token-accounts",
            "add",
            "--provider",
            provider,
            "--label",
            label,
            "--token",
            token,
        ],
    );
}

#[test]
fn actual_switches_are_audited_while_inactive_additions_and_noops_are_not() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    add(root, "codex", "personal", FIRST_TOKEN);
    let first = log(root, &[]);
    assert_eq!(first["events"].as_array().unwrap().len(), 1);
    assert_eq!(first["events"][0]["scope"], "caut_default");
    assert_eq!(first["events"][0]["origin"], "cli");
    assert_eq!(first["events"][0]["operation"], "add");
    assert_eq!(first["events"][0]["status"], "succeeded");
    assert_eq!(first["events"][0]["fromAccount"], Value::Null);
    assert_eq!(first["events"][0]["toAccount"]["label"], "personal");
    let personal_id = first["events"][0]["toAccount"]["id"].as_str().unwrap();

    add(root, "codex", "work", SECOND_TOKEN);
    success(
        root,
        &[
            "token-accounts",
            "use",
            "--provider",
            "codex",
            "--label",
            "personal",
        ],
    );
    assert_eq!(log(root, &[])["events"].as_array().unwrap().len(), 1);

    success(
        root,
        &[
            "token-accounts",
            "use",
            "--provider",
            "codex",
            "--label",
            "work",
        ],
    );
    let used = log(root, &["--limit", "1"]);
    let selected = &used["events"][0];
    assert_eq!(selected["operation"], "use");
    assert_eq!(selected["trigger"], "manual");
    assert_eq!(selected["fromAccount"]["id"], personal_id);
    assert_eq!(selected["toAccount"]["label"], "work");
    assert_ne!(selected["toAccount"]["id"], personal_id);
    assert_eq!(selected["status"], "succeeded");

    success(
        root,
        &[
            "token-accounts",
            "remove",
            "--provider",
            "codex",
            "--label",
            "work",
        ],
    );
    let removed = log(root, &[]);
    assert_eq!(removed["events"].as_array().unwrap().len(), 3);
    assert_eq!(removed["events"][0]["operation"], "remove");
    assert_eq!(removed["events"][0]["fromAccount"]["label"], "work");
    assert_eq!(removed["events"][0]["toAccount"]["id"], personal_id);
    assert!(!removed.to_string().contains(FIRST_TOKEN));
    assert!(!removed.to_string().contains(SECOND_TOKEN));
}

#[test]
fn failed_selection_is_distinguished_from_the_successful_account_change() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    add(root, "claude", "personal", FIRST_TOKEN);
    let result = run(
        root,
        &[
            "token-accounts",
            "use",
            "--provider",
            "claude",
            "--label",
            "missing-account",
        ],
    );
    assert!(!result.status.success());
    let report = log(root, &["--provider", "claude"]);
    assert_eq!(report["events"].as_array().unwrap().len(), 2);
    let failure = &report["events"][0];
    assert_eq!(failure["status"], "failed");
    assert_eq!(failure["operation"], "use");
    assert_eq!(failure["requestedAccount"], "missing-account");
    assert_eq!(failure["fromAccount"]["label"], "personal");
    assert_eq!(failure["toAccount"], Value::Null);
    assert!(
        failure["failureCode"]
            .as_str()
            .is_some_and(|code| !code.is_empty())
    );
    assert!(!report.to_string().contains(FIRST_TOKEN));
    // A failure leaves the configured account unchanged and does not turn a
    // subsequent idempotent activation into a successful switch record.
    success(
        root,
        &[
            "token-accounts",
            "use",
            "--provider",
            "claude",
            "--label",
            "personal",
        ],
    );
    assert_eq!(log(root, &[])["events"].as_array().unwrap().len(), 2);
}

#[test]
fn viewer_filters_providers_and_limits_and_supports_markdown_without_writes() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    add(root, "codex", "codex-work", FIRST_TOKEN);
    add(root, "claude", "claude-work", SECOND_TOKEN);
    let before = std::fs::read(history(root)).unwrap();
    let all = log(root, &["--since", "7d"]);
    assert_eq!(all["events"].as_array().unwrap().len(), 2);
    let codex = log(
        root,
        &["--provider", "codex", "--since", "2020-01-01T00:00:00Z"],
    );
    assert_eq!(codex["events"].as_array().unwrap().len(), 1);
    assert_eq!(codex["events"][0]["provider"], "codex");
    assert_eq!(
        log(root, &["--limit", "1"])["events"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let output = success(root, &["switch", "log", "--format", "md"]);
    let markdown = String::from_utf8(output.stdout).unwrap();
    assert!(markdown.contains("codex-work"));
    assert!(markdown.contains("claude-work"));
    assert!(!markdown.contains('\u{1b}'));
    assert!(!markdown.contains(FIRST_TOKEN));
    assert!(!markdown.contains(SECOND_TOKEN));
    assert_eq!(std::fs::read(history(root)).unwrap(), before);
}

#[test]
fn empty_log_and_invalid_dates_do_not_create_a_history_database_or_panic() {
    let temp = tempfile::tempdir().unwrap();
    let root = temp.path();
    assert!(log(root, &[])["events"].as_array().unwrap().is_empty());
    assert!(!history(root).exists());
    for args in [
        vec!["switch", "log", "--since", "é"],
        vec!["switch", "log", "--since", "🦀"],
        vec!["switch", "log", "--since", "invalid-date"],
        vec!["switch", "log", "--since", "999999999999999999999999d"],
        vec!["switch", "log", "--limit", "0"],
        vec!["switch", "log", "--provider", "not-a-provider"],
    ] {
        let output = run(root, &args);
        assert!(!output.status.success(), "accepted {args:?}");
        assert_ne!(output.status.code(), Some(101), "panicked for {args:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("panicked"));
    }
    assert!(!history(root).exists());
}
