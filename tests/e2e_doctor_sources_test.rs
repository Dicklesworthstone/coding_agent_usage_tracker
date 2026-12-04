//! Exercise source-aware doctor through the installed command without live accounts.
use std::path::Path;
use std::process::{Command, Output};

use serde_json::{Value, json};

fn command(dir: &Path) -> Command {
    let mut child = Command::new(env!("CARGO_BIN_EXE_caut"));
    child
        .env("CAUT_CONFIG_DIR", dir.join("config"))
        .env("CAUT_CACHE_DIR", dir.join("cache"))
        .env("CAUT_DATA_DIR", dir.join("data"))
        .env("CAUT_CONFIG", dir.join("monitor.toml"))
        .env("HOME", dir)
        .env("PATH", dir);
    child
}

fn provider(output: &Output) -> Value {
    let report: Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|_| {
        panic!(
            "doctor did not return JSON: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(report["providers"].as_array().unwrap().len(), 1);
    report["providers"][0].clone()
}

#[test]
fn local_doctor_is_useful_without_provider_logins_or_existing_storage() {
    let temp = tempfile::tempdir().unwrap();
    let output = command(temp.path())
        .args(["doctor", "--local", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(report["providers"], json!([]));
    let checks = report["systemChecks"].as_array().unwrap();
    assert_eq!(checks.len(), 2);
    assert!(
        checks
            .iter()
            .all(|check| check["status"]["status"] == "skipped")
    );
    assert!(!temp.path().join("data/usage-history.sqlite").exists());
    assert!(!temp.path().join("data/caut-server.json").exists());
}

#[test]
fn local_doctor_checks_history_and_sets_a_failing_exit_for_corruption() {
    let temp = tempfile::tempdir().unwrap();
    let database = temp.path().join("data/usage-history.sqlite");
    drop(caut::storage::HistoryStore::open(&database).unwrap());
    let before = std::fs::read(&database).unwrap();
    let output = command(temp.path())
        .args(["doctor", "--local", "--json"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(report["systemChecks"].as_array().unwrap().iter().any(|check| check["name"] == "History accounts" && check["status"]["status"] == "pass"));
    assert_eq!(std::fs::read(&database).unwrap(), before);

    std::fs::write(&database, "broken history database").unwrap();
    let output = command(temp.path())
        .args(["doctor", "--local", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let report: Value = serde_json::from_slice(&output.stdout).unwrap();
    assert!(
        report["systemChecks"]
            .as_array()
            .unwrap()
            .iter()
            .any(
                |check| check["name"] == "History integrity" && check["status"]["status"] == "fail"
            )
    );
    assert_eq!(
        std::fs::read_to_string(&database).unwrap(),
        "broken history database"
    );
}

#[test]
fn local_doctor_rendering_and_explicit_missing_monitor_are_actionable() {
    let temp = tempfile::tempdir().unwrap();
    let discovery = temp.path().join("not-running.json");
    for format in ["human", "md"] {
        let output = command(temp.path())
            .args(["doctor", "--local", "--format", format, "--pid-file"])
            .arg(&discovery)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(1));
        let output = String::from_utf8(output.stdout).unwrap();
        assert!(output.contains("Local monitoring"));
        assert!(output.contains("Background monitor"));
        assert!(output.contains("No monitor is registered"));
        assert!(!output.contains('\u{1b}'));
    }
    assert!(!discovery.exists());
    let conflict = command(temp.path())
        .args(["doctor", "--local", "--provider", "codex"])
        .output()
        .unwrap();
    assert!(!conflict.status.success());
}

#[test]
fn api_provider_needs_no_cli_and_never_reports_remote_authentication() {
    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    let token = "fixture-private-key-should-not-appear";
    let active = json!({"version":1,"providers":{"kimi":{
        "version":1,"activeIndex":0,"accounts":[{
            "id":"first","label":"test","token":token,"addedAt":"2026-11-01T00:00:00Z"
        }]
    }}});
    std::fs::write(config.join("token-accounts.json"), active.to_string()).unwrap();
    // Explicit selection wins even for a provider disabled for ordinary default runs.
    std::fs::write(
        temp.path().join("monitor.toml"),
        "[providers.kimi]\nenabled = false\n",
    )
    .unwrap();
    let output = command(temp.path())
        .env_remove("KIMI_API_KEY")
        .env_remove("KIMI_CODE_API_KEY")
        .args(["--json", "doctor", "--provider", "kimi"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let entry = provider(&output);
    assert_eq!(entry["cliInstalled"]["status"]["status"], "skipped");
    assert_eq!(entry["authenticated"]["status"]["status"], "pass");
    assert!(
        entry["authenticated"]["status"]["details"]
            .as_str()
            .unwrap()
            .contains("kimi-api")
    );
    assert_eq!(entry["apiReachable"]["status"]["status"], "skipped");
    assert!(!String::from_utf8_lossy(&output.stdout).contains(token));
    assert!(!String::from_utf8_lossy(&output.stderr).contains(token));

    let mut broken = active;
    broken["providers"]["kimi"]["accounts"][0]["token"] = json!("bad selected key");
    std::fs::write(config.join("token-accounts.json"), broken.to_string()).unwrap();
    let invalid = command(temp.path())
        .env("KIMI_CODE_API_KEY", "other-account-key")
        .args(["--json", "doctor", "--provider", "kimi"])
        .output()
        .unwrap();
    assert!(!invalid.status.success());
    assert_eq!(
        provider(&invalid)["authenticated"]["status"]["status"],
        "fail"
    );
    assert!(!String::from_utf8_lossy(&invalid.stdout).contains("bad selected key"));
}

#[test]
fn antigravity_checks_the_capture_instead_of_an_executable() {
    use std::io::Write;
    use std::process::Stdio;

    let temp = tempfile::tempdir().unwrap();
    let doctor = || {
        command(temp.path())
            .args(["--json", "doctor", "--provider", "antigravity"])
            .output()
            .unwrap()
    };
    let first = doctor();
    assert!(!first.status.success());
    assert_eq!(
        provider(&first)["authenticated"]["status"]["status"],
        "fail"
    );
    let mut hook = command(temp.path())
        .arg("antigravity-statusline")
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    hook.stdin
        .take()
        .unwrap()
        .write_all(br#"{"product":"antigravity","quota":{"model":{"remaining_fraction":0.5}}}"#)
        .unwrap();
    assert!(hook.wait().unwrap().success());
    let second = doctor();
    assert!(second.status.success());
    let entry = provider(&second);
    assert_eq!(entry["cliInstalled"]["status"]["status"], "skipped");
    assert_eq!(entry["authenticated"]["status"]["status"], "pass");
    assert_eq!(entry["apiReachable"]["status"]["status"], "skipped");
}

#[cfg(unix)]
#[test]
fn amp_probes_the_required_binary_only_for_its_version() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let run = || {
        command(temp.path())
            .env_remove("AMP_API_KEY")
            .env("CALLS", temp.path().join("calls"))
            .args(["--json", "doctor", "--provider", "amp"])
            .output()
            .unwrap()
    };
    assert!(!run().status.success());
    let path = temp.path().join("amp");
    std::fs::write(
        &path,
        "#!/bin/sh\nprintf '%s\\n' \"$1\" >> \"$CALLS\"\nprintf 'amp 1.2.3\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o700)).unwrap();
    let output = run();
    assert!(output.status.success());
    let entry = provider(&output);
    assert_eq!(entry["cliVersion"], "1.2.3");
    assert_eq!(entry["authenticated"]["status"]["status"], "skipped");
    assert_eq!(entry["apiReachable"]["status"]["status"], "skipped");
    assert_eq!(
        std::fs::read_to_string(temp.path().join("calls")).unwrap(),
        "--version\n"
    );
}

#[cfg(unix)]
#[test]
fn configured_oauth_only_policy_prevents_doctor_from_invoking_the_cli() {
    use std::os::unix::fs::PermissionsExt;

    let temp = tempfile::tempdir().unwrap();
    let config = temp.path().join("config");
    std::fs::create_dir_all(&config).unwrap();
    std::fs::write(
        config.join("token-accounts.json"),
        json!({"version":1,"providers":{"codex":{
            "version":1,"activeIndex":0,"accounts":[{
                "id":"selected","label":"test","token":"fixture-access-token","addedAt":"2026-11-01T00:00:00Z"
            }]
        }}}).to_string(),
    ).unwrap();
    std::fs::write(
        temp.path().join("monitor.toml"),
        "[providers.codex]\nstrategies = ['oauth']\n",
    )
    .unwrap();
    let executable = temp.path().join("codex");
    std::fs::write(
        &executable,
        "#!/bin/sh\nprintf '%s\\n' \"$@\" >> \"$CALLS\"\nprintf 'codex 1.2.3\\n'\n",
    )
    .unwrap();
    std::fs::set_permissions(executable, std::fs::Permissions::from_mode(0o700)).unwrap();
    let calls = temp.path().join("calls");
    let output = command(temp.path())
        .env("CALLS", &calls)
        .args(["--json", "doctor", "--provider", "codex"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let entry = provider(&output);
    assert_eq!(entry["cliInstalled"]["status"]["status"], "skipped");
    assert_eq!(entry["authenticated"]["status"]["status"], "pass");
    assert!(
        !calls.exists(),
        "a disabled strategy must not invoke its CLI"
    );
}

#[test]
fn configured_web_only_policy_ignores_unrelated_oauth_authentication_health() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::write(
        temp.path().join("monitor.toml"),
        "[providers.claude]\nstrategies = ['web']\n",
    )
    .unwrap();
    let output = command(temp.path())
        .env("CLAUDE_CODE_OAUTH_TOKEN", "malformed unrelated oauth token")
        .env("CLAUDE_SESSION_KEY", "sk-ant-session-test")
        .env_remove("CLAUDE_COOKIE")
        .args(["--json", "doctor", "--provider", "claude"])
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stdout)
    );
    let entry = provider(&output);
    assert_eq!(entry["cliInstalled"]["status"]["status"], "skipped");
    assert_eq!(entry["authenticated"]["status"]["status"], "pass");
    let details = entry["authenticated"]["status"]["details"]
        .as_str()
        .unwrap();
    assert!(details.contains("claude-web"));
    assert!(!details.contains("claude-oauth"));
    assert!(entry["credentialHealth"].is_null());
    assert!(!String::from_utf8_lossy(&output.stdout).contains("malformed unrelated oauth token"));
}
