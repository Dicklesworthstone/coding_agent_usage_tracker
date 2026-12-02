//! End-to-end Claude Code status line quota capture and local-source isolation.

use assert_cmd::Command;
use caut::core::provider::Provider;
use caut::storage::{TokenAccount, TokenAccountStore};
use chrono::{TimeDelta, Utc};
use serde_json::{Value, json};
use std::fs;
use std::path::{Path, PathBuf};
use tempfile::TempDir;

#[allow(deprecated)]
fn command(temp: &TempDir, profile: &Path) -> Command {
    let mut command = Command::cargo_bin("caut").unwrap();
    command
        .env_clear()
        .current_dir(temp.path())
        .env("HOME", temp.path())
        .env("USERPROFILE", temp.path())
        .env("APPDATA", temp.path().join("config"))
        .env("LOCALAPPDATA", temp.path().join("data"))
        .env("TMP", temp.path())
        .env("TEMP", temp.path())
        .env("PATH", temp.path().join("bin"))
        .env("CAUT_CONFIG_DIR", temp.path().join("config"))
        .env("CAUT_DATA_DIR", temp.path().join("data"))
        .env("CAUT_CACHE_DIR", temp.path().join("cache"))
        .env("CLAUDE_CONFIG_DIR", profile)
        .env("CLAUDE_CODE_OAUTH_TOKEN", "unrelated-environment-token");
    // Windows needs its system directory to initialize the child process.
    if let Some(system_root) = std::env::var_os("SystemRoot") {
        command.env("SystemRoot", system_root);
    }
    command
}

fn setup() -> (TempDir, PathBuf) {
    let temp = tempfile::tempdir().unwrap();
    let profile = temp.path().join("claude-one");
    fs::create_dir_all(&profile).unwrap();
    fs::create_dir_all(temp.path().join("bin")).unwrap();
    fs::write(
        profile.join(".credentials.json"),
        r#"{"claudeAiOauth":{"accessToken":"native-token"}}"#,
    )
    .unwrap();
    fs::write(
        profile.join(".claude.json"),
        r#"{"oauthAccount":{"emailAddress":"unrelated@example.test"}}"#,
    )
    .unwrap();
    (temp, profile)
}

fn frame(session: &str, used: f64) -> Value {
    json!({
        "session_id": session,
        "transcript_path": "/private/transcript.jsonl",
        "context_window": {"used_percentage": 99},
        "cost": {"total_cost_usd": 999},
        "rate_limits": {
            "five_hour": {
                "used_percentage": used,
                "resets_at": (Utc::now() + TimeDelta::hours(2)).timestamp()
            },
            "seven_day": {
                "used_percentage": 40,
                "resets_at": (Utc::now() + TimeDelta::days(3)).timestamp()
            }
        }
    })
}

fn capture(temp: &TempDir, profile: &Path, frame: &Value) {
    command(temp, profile)
        .arg("claude-statusline")
        .write_stdin(frame.to_string())
        .assert()
        .success();
}

fn usage(temp: &TempDir, profile: &Path, offline: bool) -> Command {
    let mut command = command(temp, profile);
    command.args([
        "usage",
        "--provider",
        "claude",
        "--source",
        "local",
        "--json",
    ]);
    if offline {
        command.arg("--offline");
    }
    command
}

fn report(mut command: Command) -> Value {
    let output = command.output().unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    serde_json::from_slice(&output.stdout).unwrap()
}

fn capture_path(temp: &TempDir) -> PathBuf {
    fs::read_dir(temp.path().join("cache/claude-statusline-v1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}

#[test]
fn statusline_reads_only_captured_quota_despite_unrelated_credentials() {
    let (temp, profile) = setup();
    let frame = frame("private-session-one", 25.5);
    command(&temp, &profile)
        .arg("claude-statusline")
        .write_stdin(frame.to_string())
        .assert()
        .success()
        .stdout("5h 25.5% used | 7d 40.0% used\n");

    let saved = fs::read_to_string(capture_path(&temp)).unwrap();
    assert!(!saved.contains("private"));
    assert!(!saved.contains("unrelated"));
    let captured: Value = serde_json::from_str(&saved).unwrap();
    let live = report(usage(&temp, &profile, false));
    let data = &live["data"][0];
    assert_eq!(data["source"], "local");
    assert_eq!(data["usage"]["primary"]["usedPercent"], 25.5);
    assert_eq!(data["usage"]["secondary"]["usedPercent"], 40.0);
    assert_eq!(data["usage"]["updatedAt"], captured["observedAt"]);
    assert!(data["account"].is_null());
    assert!(data["usage"]["identity"].is_null());
    assert!(data["usage"]["providerCost"].is_null());

    let offline = report(usage(&temp, &profile, true));
    assert_eq!(offline["data"][0]["usage"], live["data"][0]["usage"]);
    assert_eq!(offline["data"][0]["cache"]["reason"], "offline");
}

#[test]
fn local_capture_does_not_impersonate_saved_token_accounts() {
    let (temp, profile) = setup();
    let accounts = temp.path().join("config/token-accounts.json");
    TokenAccountStore::update(&accounts, |store| {
        store.add(
            Provider::Claude,
            TokenAccount::new("work", "sk-ant-oat01-selected-token"),
        )
    })
    .unwrap();
    capture(&temp, &profile, &frame("session", 25.5));
    // Local explicitly selects the reporting session, even with an active token.
    let local = report(usage(&temp, &profile, false));
    assert_eq!(local["data"][0]["usage"]["primary"]["usedPercent"], 25.5);
    assert!(local["data"][0]["account"].is_null());

    for selector in [
        vec!["--account", "work"],
        vec!["--account-index", "1"],
        vec!["--all-accounts"],
    ] {
        for offline in [false, true] {
            let output = usage(&temp, &profile, offline)
                .args(&selector)
                .output()
                .unwrap();
            assert!(!output.status.success());
            let report: Value = serde_json::from_slice(&output.stdout).unwrap();
            assert_eq!(report["data"], json!([]));
            let output_text = String::from_utf8_lossy(&output.stdout);
            assert!(!output_text.contains("25.5"));
            assert!(!output_text.contains("selected-token"));
        }
    }
}

#[test]
fn profile_and_session_switches_cannot_reuse_another_capture_offline() {
    let (temp, first_profile) = setup();
    let second_profile = temp.path().join("claude-two");
    fs::create_dir_all(&second_profile).unwrap();

    capture(&temp, &first_profile, &frame("one", 20.0));
    assert_eq!(
        report(usage(&temp, &first_profile, false))["data"][0]["usage"]["primary"]["usedPercent"],
        20.0
    );
    capture(&temp, &second_profile, &frame("one", 80.0));
    usage(&temp, &second_profile, true).assert().failure();
    assert_eq!(
        report(usage(&temp, &second_profile, false))["data"][0]["usage"]["primary"]["usedPercent"],
        80.0
    );
    assert_eq!(
        report(usage(&temp, &first_profile, true))["data"][0]["usage"]["primary"]["usedPercent"],
        20.0
    );

    capture(&temp, &first_profile, &frame("two", 30.0));
    usage(&temp, &first_profile, true).assert().failure();
    assert_eq!(
        report(usage(&temp, &first_profile, false))["data"][0]["usage"]["primary"]["usedPercent"],
        30.0
    );
    capture(&temp, &first_profile, &json!({"session_id": "two"}));
    usage(&temp, &first_profile, false).assert().failure();
    usage(&temp, &first_profile, true).assert().failure();
    assert_eq!(
        report(usage(&temp, &second_profile, true))["data"][0]["usage"]["primary"]["usedPercent"],
        80.0
    );
}

#[test]
fn stale_future_and_reset_captures_cannot_resurrect_cached_quota() {
    let (temp, profile) = setup();
    capture(&temp, &profile, &frame("session", 25.5));
    report(usage(&temp, &profile, false));
    let path = capture_path(&temp);
    let original: Value = serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    for observed in [
        Utc::now() - TimeDelta::hours(2),
        Utc::now() + TimeDelta::hours(1),
    ] {
        let mut expired = original.clone();
        expired["observedAt"] = json!(observed);
        fs::write(&path, serde_json::to_vec(&expired).unwrap()).unwrap();
        usage(&temp, &profile, false).assert().failure();
        usage(&temp, &profile, true).assert().failure();
    }
    let mut reset = original;
    let before = Utc::now() - TimeDelta::seconds(1);
    reset["quotas"]["fiveHour"]["resetsAt"] = json!(before);
    reset["quotas"]["sevenDay"]["resetsAt"] = json!(before);
    fs::write(&path, serde_json::to_vec(&reset).unwrap()).unwrap();
    usage(&temp, &profile, false).assert().failure();
    usage(&temp, &profile, true).assert().failure();
}

#[test]
fn captured_sessions_cannot_publish_or_replace_the_active_login_prompt() {
    let (temp, first_profile) = setup();
    let second_profile = temp.path().join("claude-two");
    fs::create_dir_all(&second_profile).unwrap();
    let fetch = |profile: &Path| {
        let mut command = usage(&temp, profile, false);
        command.env_remove("CLAUDE_CODE_OAUTH_TOKEN");
        report(command)
    };
    let prompt = |profile: &Path| {
        let output = command(&temp, profile)
            .env_remove("CLAUDE_CODE_OAUTH_TOKEN")
            .args([
                "prompt",
                "--provider",
                "claude",
                "--prompt-format",
                "minimal",
                "--no-color",
            ])
            .output()
            .unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout).unwrap()
    };

    capture(&temp, &first_profile, &frame("session-one", 20.0));
    assert_eq!(fetch(&first_profile)["data"][0]["source"], "local");
    assert_eq!(prompt(&first_profile), "");
    assert_eq!(prompt(&second_profile), "");
    capture(&temp, &first_profile, &frame("session-two", 30.0));
    assert_eq!(prompt(&first_profile), "");

    // A prior observation from the provider's native login must remain intact.
    let prompt_path = temp.path().join("cache/prompt-cache.json");
    let native_prompt = serde_json::to_vec(&json!({
        "cached_at": Utc::now(),
        "providers": [{
            "provider": "claude",
            "account_key": "local",
            "primary_pct": 12.0
        }]
    }))
    .unwrap();
    fs::write(&prompt_path, &native_prompt).unwrap();
    assert_eq!(prompt(&first_profile), "12%");
    assert_eq!(
        fetch(&first_profile)["data"][0]["usage"]["primary"]["usedPercent"],
        30.0
    );
    assert_eq!(fs::read(&prompt_path).unwrap(), native_prompt);
    assert_eq!(prompt(&first_profile), "12%");

    capture(&temp, &second_profile, &frame("another-profile", 90.0));
    fetch(&second_profile);
    assert_eq!(fs::read(&prompt_path).unwrap(), native_prompt);
    assert_eq!(prompt(&second_profile), "12%");
}
