//! Account registry commands through the actual CLI and persisted histories.
//!
//! Linux tests use XDG overrides to isolate the binary from real user data.
#![cfg(target_os = "linux")]

use std::path::PathBuf;
use std::process::{Command, Output};

use caut::storage::{HistoryStore, SnapshotTrigger};
use caut::test_utils::make_test_provider_payload;
use serde_json::Value;
use tempfile::TempDir;

struct TestHome {
    root: TempDir,
}

impl TestHome {
    fn new() -> Self {
        Self {
            root: TempDir::new().unwrap(),
        }
    }

    fn history_path(&self) -> PathBuf {
        self.root.path().join("data/caut/usage-history.sqlite")
    }

    fn command(&self, args: &[&str]) -> Output {
        Command::new(env!("CARGO_BIN_EXE_caut"))
            .args(args)
            .env("HOME", self.root.path())
            .env("XDG_DATA_HOME", self.root.path().join("data"))
            .env("XDG_CONFIG_HOME", self.root.path().join("config"))
            .env("XDG_CACHE_HOME", self.root.path().join("cache"))
            .env("NO_COLOR", "1")
            .output()
            .unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        let output = self.command(args);
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        serde_json::from_slice(&output.stdout).unwrap()
    }

    fn record(&self, label: &str, token_id: &str) {
        let store = HistoryStore::open(&self.history_path()).unwrap();
        let mut payload = make_test_provider_payload("claude", "oauth");
        payload.account = Some(label.to_string());
        store
            .record_fetch(&payload, SnapshotTrigger::Periodic, Some(token_id), None)
            .unwrap();
    }
}

#[test]
fn account_registry_lifecycle_preserves_history_and_supports_all_formats() {
    let home = TestHome::new();
    let empty = home.json(&["accounts", "list", "--json"]);
    assert_eq!(empty["schemaVersion"], "caut.v1");
    assert_eq!(empty["accounts"], serde_json::json!([]));
    assert!(!home.history_path().exists());

    home.record("work", "private-token-id");
    let list = home.json(&["accounts", "list", "--provider", "claude", "--json"]);
    let account_id = list["accounts"][0]["accountId"].as_str().unwrap();
    assert_eq!(list["accounts"][0]["label"], "work");
    assert!(
        list["accounts"][0]["latest"]["usageComplete"]
            .as_bool()
            .unwrap()
    );
    assert!(!list.to_string().contains("token:private-token-id"));

    let labeled = home.json(&[
        "accounts", "label", account_id, "Research", "--pretty", "--json",
    ]);
    assert_eq!(labeled["accounts"][0]["label"], "Research");
    home.record("renamed-by-provider", "private-token-id");
    let shown = home.json(&["accounts", "show", "Research", "--limit", "1", "--json"]);
    assert_eq!(shown["accounts"][0]["snapshotCount"], 2);
    assert_eq!(shown["accounts"][0]["history"].as_array().unwrap().len(), 1);
    assert_eq!(shown["accounts"][0]["accountId"], account_id);

    for (format, expected) in [
        ("human", "Observed accounts"),
        ("md", "# Observed accounts"),
    ] {
        let output = home.command(&["accounts", "show", account_id, "--format", format]);
        assert!(output.status.success());
        let text = String::from_utf8(output.stdout).unwrap();
        assert!(text.contains(expected));
        assert!(text.contains("Research"));
        assert!(text.contains("Recent observations (2)"));
        assert!(!text.contains('\u{1b}'));
    }

    let deactivated = home.json(&["accounts", "deactivate", account_id, "--json"]);
    assert_eq!(deactivated["accounts"][0]["tracked"], false);
    assert_eq!(
        home.json(&["accounts", "list", "--json"])["accounts"],
        serde_json::json!([])
    );
    assert_eq!(
        home.json(&["accounts", "list", "--all", "--json"])["accounts"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let preserved = home.json(&["accounts", "show", account_id, "--json"]);
    assert_eq!(preserved["accounts"][0]["snapshotCount"], 2);
    let reactivated = home.json(&["accounts", "reactivate", account_id, "--json"]);
    assert_eq!(reactivated["accounts"][0]["tracked"], true);
    assert_eq!(
        reactivated["accounts"][0]["lastSeenAt"],
        deactivated["accounts"][0]["lastSeenAt"]
    );
    let cleared = home.json(&["accounts", "label", account_id, "--clear", "--json"]);
    assert_eq!(cleared["accounts"][0]["label"], "renamed-by-provider");
}

#[test]
fn ambiguous_and_invalid_account_commands_make_no_changes() {
    let home = TestHome::new();
    home.record("shared", "first");
    home.record("shared", "second");
    for args in [
        vec!["accounts", "show", "shared"],
        vec!["accounts", "deactivate", "test@example.com"],
        vec!["accounts", "label", "shared", "different"],
    ] {
        let output = home.command(&args);
        assert!(!output.status.success());
        assert!(String::from_utf8_lossy(&output.stderr).contains("ambiguous"));
        assert_eq!(output.stdout, [] as [u8; 0]);
    }
    for args in [
        vec!["accounts", "show", "shared", "--limit", "0"],
        vec!["accounts", "show", "shared", "--limit", "1001"],
        vec!["accounts", "label", "shared"],
        vec!["accounts", "label", "shared", "new", "--clear"],
    ] {
        assert!(!home.command(&args).status.success());
    }
    let listed = home.json(&["accounts", "list", "--json"]);
    let accounts = listed["accounts"].as_array().unwrap();
    assert_eq!(accounts.len(), 2);
    assert!(
        accounts
            .iter()
            .all(|account| account["label"] == "shared" && account["tracked"] == true)
    );
    assert!(accounts.iter().all(|account| account["snapshotCount"] == 1));
}
