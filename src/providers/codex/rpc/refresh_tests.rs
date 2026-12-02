//! Refresh exercises use a local stub process and never open native logins.

use super::*;

const BEFORE_TOKEN: &str = "private-before-access-token";
const AFTER_TOKEN: &str = "private-after-access-token";
const SECRET_DIAGNOSTIC: &str = "private-refresh-token-do-not-print";

const STUB: &str = r#"
printf '%s' "$$" > "$PID_FILE"
printf '%s\n' "$SECRET_DIAGNOSTIC" >&2
while IFS= read -r line; do
  printf '%s\n' "$line" >> "$REQUEST_LOG"
  case "$line" in
    *'"method":"initialized"'*) ;;
    *'"id":1,'*)
      printf '%s\n' "$SECRET_DIAGNOSTIC"
      printf '%s\n' '{"id":1,"result":{}}' ;;
    *'"id":2,'*)
      printf '{"id":2,"result":{"authMethod":%s,"authToken":null}}\n' "$AUTH_MODE" ;;
    *'"id":3,'*)
      printf '{"id":3,"result":%s}\n' "$ACCOUNT_BEFORE" ;;
    *'"id":4,'*)
      printf '{"id":4,"result":{"authMethod":"chatgpt","authToken":"%s"}}\n' "$TOKEN_BEFORE" ;;
    *'"id":5,'*)
      if [ "$STALL_REFRESH" = "1" ]; then continue; fi
      if [ -n "$RPC_ERROR" ]; then
        printf '{"id":5,"error":{"message":"%s"}}\n' "$RPC_ERROR"
      else
        printf '{"id":5,"result":%s}\n' "$ACCOUNT_AFTER"
      fi ;;
    *'"id":6,'*)
      printf '{"id":6,"result":{"authMethod":%s,"authToken":"%s"}}\n' "$FINAL_AUTH_MODE" "$TOKEN_AFTER" ;;
    *'"id":7,'*)
      printf '{"id":7,"result":%s}\n' "$ACCOUNT_FINAL" ;;
    *) exit 8 ;;
  esac
done
"#;

struct Stub {
    directory: tempfile::TempDir,
    command: Command,
}

impl Stub {
    fn new() -> Self {
        let directory = tempfile::TempDir::new().unwrap();
        let account = json!({
            "account": {"type": "chatgpt", "email": "native@example.com", "planType": "pro"},
            "userId": "native-user",
            "workspaceRouting": {"chatgptAccountId": "native-workspace"}
        });
        let mut command = Command::new("/bin/sh");
        command
            .arg("-c")
            .arg(STUB)
            .env_clear()
            .env("REQUEST_LOG", directory.path().join("requests.jsonl"))
            .env("PID_FILE", directory.path().join("pid"))
            .env("SECRET_DIAGNOSTIC", SECRET_DIAGNOSTIC)
            .env("AUTH_MODE", "\"chatgpt\"")
            .env("FINAL_AUTH_MODE", "\"chatgpt\"")
            .env("TOKEN_BEFORE", BEFORE_TOKEN)
            .env("TOKEN_AFTER", AFTER_TOKEN)
            .env("ACCOUNT_BEFORE", account.to_string())
            .env("ACCOUNT_AFTER", account.to_string())
            .env("ACCOUNT_FINAL", account.to_string());
        Self { directory, command }
    }

    fn requests(&self) -> Vec<Value> {
        std::fs::read_to_string(self.directory.path().join("requests.jsonl"))
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    async fn refresh(&mut self, limit: Duration) -> Result<NativeAuthRefresh> {
        let command = std::mem::replace(&mut self.command, Command::new("unused-stub"));
        refresh_with_command(command, limit).await
    }
}

fn assert_no_login_or_secret(requests: &[Value]) {
    let serialized = serde_json::to_string(requests).unwrap();
    for forbidden in [
        "account/login",
        "account/logout",
        "turn/start",
        BEFORE_TOKEN,
        AFTER_TOKEN,
        SECRET_DIAGNOSTIC,
    ] {
        assert!(!serialized.contains(forbidden), "unexpected {forbidden}");
    }
}

#[tokio::test]
async fn confirms_rotation_and_reloads_same_native_account() {
    let mut stub = Stub::new();
    let refreshed = stub.refresh(Duration::from_secs(3)).await.unwrap();
    assert_eq!(
        refreshed.account_email.as_deref(),
        Some("native@example.com")
    );
    assert_eq!(refreshed.user_id.as_deref(), Some("native-user"));
    assert_eq!(refreshed.workspace_id.as_deref(), Some("native-workspace"));
    let requests = stub.requests();
    let methods: Vec<_> = requests
        .iter()
        .map(|request| request["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "initialize",
            "initialized",
            "getAuthStatus",
            "account/read",
            "getAuthStatus",
            "account/read",
            "getAuthStatus",
            "account/read"
        ]
    );
    assert_eq!(
        requests[2]["params"],
        json!({"includeToken": false, "refreshToken": false})
    );
    assert_eq!(requests[3]["params"]["refreshToken"], false);
    assert_eq!(
        requests[4]["params"],
        json!({"includeToken": true, "refreshToken": false})
    );
    assert_eq!(requests[5]["params"]["refreshToken"], true);
    assert_eq!(requests[7]["params"]["refreshToken"], false);
    assert_no_login_or_secret(&requests);
    let rendered = serde_json::to_string(&refreshed).unwrap();
    assert!(!rendered.contains(BEFORE_TOKEN));
    assert!(!rendered.contains(AFTER_TOKEN));
    assert!(!rendered.contains(SECRET_DIAGNOSTIC));
}

#[tokio::test]
async fn rejects_other_auth_modes_without_requesting_tokens_or_refresh() {
    for mode in [
        "null",
        "\"apikey\"",
        "\"chatgptAuthTokens\"",
        "\"agentIdentity\"",
    ] {
        let mut stub = Stub::new();
        stub.command.env("AUTH_MODE", mode);
        let error = stub.refresh(Duration::from_secs(3)).await.unwrap_err();
        if mode == "null" {
            assert!(matches!(error, CautError::AuthNotConfigured { .. }));
        } else {
            assert!(matches!(error, CautError::AuthInvalid { .. }));
        }
        let requests = stub.requests();
        assert_eq!(requests.len(), 3);
        assert_no_login_or_secret(&requests);
        assert!(
            !requests
                .iter()
                .any(|request| request["params"]["includeToken"] == true)
        );
        assert!(
            !requests
                .iter()
                .any(|request| request["params"]["refreshToken"] == true)
        );
    }
}

#[tokio::test]
async fn refuses_missing_account_or_unverifiable_identity_before_refresh() {
    for account in [
        json!({"account": null}),
        json!({"account": {"type": "chatgpt", "email": null}}),
    ] {
        let mut stub = Stub::new();
        stub.command.env("ACCOUNT_BEFORE", account.to_string());
        assert!(stub.refresh(Duration::from_secs(3)).await.is_err());
        assert!(
            !stub
                .requests()
                .iter()
                .any(|request| request["params"]["refreshToken"] == true)
        );
    }
}

#[tokio::test]
async fn accepts_null_email_with_stable_user_identity_and_updated_plan() {
    let mut stub = Stub::new();
    let mut account = json!({"account": {"type": "chatgpt", "email": null, "planType": "plus"}, "userId": "native-user"});
    stub.command.env("ACCOUNT_BEFORE", account.to_string());
    account["account"]["planType"] = json!("pro");
    stub.command
        .env("ACCOUNT_AFTER", account.to_string())
        .env("ACCOUNT_FINAL", account.to_string());
    let refreshed = stub.refresh(Duration::from_secs(3)).await.unwrap();
    assert!(refreshed.account_email.is_none());
    assert_eq!(refreshed.plan.as_deref(), Some("pro"));
}

#[tokio::test]
async fn detects_account_switch_during_refresh_and_after_token_read() {
    for stage in ["ACCOUNT_AFTER", "ACCOUNT_FINAL"] {
        let mut stub = Stub::new();
        stub.command.env(stage, json!({"account": {"type": "chatgpt", "email": "different@example.com"}, "userId": "another-user"}).to_string());
        let error = stub.refresh(Duration::from_secs(3)).await.unwrap_err();
        assert!(error.to_string().contains("account changed"));
        assert!(!error.to_string().contains("different@example.com"));
        assert_no_login_or_secret(&stub.requests());
    }
}

#[tokio::test]
async fn rejects_silent_refresh_failure_and_auth_mode_changes() {
    for (name, value) in [
        ("TOKEN_AFTER", BEFORE_TOKEN),
        ("TOKEN_AFTER", ""),
        ("FINAL_AUTH_MODE", "\"chatgptAuthTokens\""),
    ] {
        let mut stub = Stub::new();
        stub.command.env(name, value);
        let error = stub.refresh(Duration::from_secs(3)).await.unwrap_err();
        assert!(matches!(error, CautError::AuthInvalid { .. }));
        assert!(!error.to_string().contains(BEFORE_TOKEN));
        assert_no_login_or_secret(&stub.requests());
    }
}

#[tokio::test]
async fn redacts_auth_and_other_rpc_failures_without_retrying() {
    for prefix in ["authentication rejected", "internal server failure"] {
        let mut stub = Stub::new();
        stub.command
            .env("RPC_ERROR", format!("{prefix}: {SECRET_DIAGNOSTIC}"));
        let error = stub.refresh(Duration::from_secs(3)).await.unwrap_err();
        assert!(!error.to_string().contains(SECRET_DIAGNOSTIC));
        assert!(!format!("{error:?}").contains(SECRET_DIAGNOSTIC));
        let requests = stub.requests();
        assert_eq!(
            requests
                .iter()
                .filter(|request| request["params"]["refreshToken"] == true)
                .count(),
            1
        );
        assert_no_login_or_secret(&requests);
    }
}

#[tokio::test]
async fn total_deadline_stops_a_stalled_refresh() {
    let mut stub = Stub::new();
    stub.command.env("STALL_REFRESH", "1");
    let started = Instant::now();
    let error = stub.refresh(Duration::from_millis(250)).await.unwrap_err();
    assert!(matches!(error, CautError::TimeoutWithProvider { .. }));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert_no_login_or_secret(&stub.requests());

    #[cfg(target_os = "linux")]
    {
        let pid = std::fs::read_to_string(stub.directory.path().join("pid")).unwrap();
        let process = std::path::PathBuf::from(format!("/proc/{pid}"));
        timeout(Duration::from_secs(2), async {
            while process.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("timed-out native CLI must be killed and reaped");
    }
}
