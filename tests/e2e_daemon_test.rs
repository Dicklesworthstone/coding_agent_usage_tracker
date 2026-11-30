//! Exercise the detached process and discovery protocol with isolated XDG paths.

#![cfg(target_os = "linux")]

use std::process::{Command, Output};

#[test]
fn manage_background_monitor_through_cli() {
    let temp = tempfile::tempdir().unwrap();
    let discovery = temp.path().join("monitor.json");
    let run = |action: &str, args: &[&str]| -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .env_clear()
            .env("HOME", temp.path())
            .env("XDG_CONFIG_HOME", temp.path().join("config"))
            .env("XDG_DATA_HOME", temp.path().join("data"))
            .env("XDG_CACHE_HOME", temp.path().join("cache"))
            .args(["--json", "daemon", action, "--pid-file"])
            .arg(&discovery)
            .args(args)
            .output()
            .unwrap()
    };
    let args = ["--port", "0", "--interval", "900", "--provider", "codex"];
    let started = run("start", &args);
    assert!(
        started.status.success(),
        "{}",
        String::from_utf8_lossy(&started.stderr)
    );
    let status = run("status", &[]);
    let health = Command::new(env!("CARGO_BIN_EXE_caut"))
        .env_clear()
        .args(["query", "health", "--pid-file"])
        .arg(&discovery)
        .output()
        .unwrap();
    let duplicate = run("start", &args);
    let logs = run("logs", &["--lines", "5"]);
    let stopped = run("stop", &[]);
    let after_stop = run("status", &[]);
    for output in [&status, &health, &logs, &stopped, &after_stop] {
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    let json =
        |output: &Output| -> serde_json::Value { serde_json::from_slice(&output.stdout).unwrap() };
    assert_eq!(json(&started), json(&status));
    assert!(json(&health)["uptimeSeconds"].as_u64().is_some());
    assert_eq!(json(&status)["status"], "running");
    assert!(json(&status)["server"]["port"].as_u64().unwrap() > 0);
    assert!(!duplicate.status.success());
    let lines = json(&logs);
    assert_ne!(
        lines.as_array().unwrap().as_slice(),
        [] as [serde_json::Value; 0]
    );
    assert!(lines.as_array().unwrap().len() <= 5);
    assert_eq!(json(&after_stop)["status"], "stopped");
    assert!(!discovery.exists());
}
