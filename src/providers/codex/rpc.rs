//! `codex app-server` JSON-RPC client.
//!
//! The Codex CLI exposes account rate limits over a newline-delimited JSON-RPC
//! session on stdio. This is the same source `CodexBar` falls back to when the
//! `auth.json` token is missing or stale: the CLI refreshes its own tokens.
//!
//! Session: `initialize` → `initialized` (notification) →
//! `account/rateLimits/read` → `account/read`.

use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde_json::{Value, json};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines};
use tokio::process::{Child, ChildStdin, ChildStdout, Command};
use tokio::time::{Instant, timeout, timeout_at};

use super::recovery::{REFRESH_TIMEOUT, RecoveryTarget, lock_native_refresh, token_fingerprint};
use super::{
    CLI_NAME, append_scoped_windows, credit_limit_cost, credits_from, non_empty, normalize_windows,
    number,
};
use crate::core::fetch_plan::ProviderFetch;
use crate::core::models::{ProviderIdentity, RateWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::providers::common;

/// Arguments that start the app-server without granting it write access.
const APP_SERVER_ARGS: &[&str] = &["-s", "read-only", "-a", "never", "app-server"];

/// Time allowed for `initialize` (the CLI may refresh tokens here).
const INITIALIZE_TIMEOUT: Duration = Duration::from_secs(10);

/// Time allowed for each subsequent request.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(6);

/// Longest stdout line accepted before the session is abandoned.
const MAX_LINE_BYTES: usize = 4 * 1024 * 1024;

/// Fetch usage by running `codex app-server`.
///
/// # Errors
/// Returns `ProviderNotFound` when the CLI is missing, a timeout or RPC error
/// from the session, or `FetchFailed` when neither windows nor credits come
/// back.
pub(super) async fn fetch_via_app_server() -> Result<ProviderFetch> {
    let program =
        which::which(CLI_NAME).map_err(|_| CautError::ProviderNotFound(CLI_NAME.to_string()))?;
    let mut command = Command::new(program);
    command.args(APP_SERVER_ARGS);
    let mut session = RpcSession::spawn(command)?;
    let result = session.read_usage().await;
    session.shutdown().await;
    let (limits, account) = result?;
    map_rpc_usage(&limits, account.as_ref(), Utc::now())
}

/// Public account metadata returned after a confirmed native token rotation.
/// This type intentionally cannot hold tokens or arbitrary RPC response data.
#[derive(Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct NativeAuthRefresh {
    /// Account email, when supplied by Codex.
    pub account_email: Option<String>,
    /// Stable user identifier, when supplied by Codex.
    pub user_id: Option<String>,
    /// Selected workspace identifier, when supplied by Codex.
    pub workspace_id: Option<String>,
    /// Current subscription plan.
    pub plan: Option<String>,
}

/// Ask the installed Codex CLI to refresh its own managed `ChatGPT` credentials.
///
/// No login flow is started, and caut never writes the native credential store.
/// Codex owns refresh-token rotation, storage locking, and persistence. The
/// access token is requested only to compare private in-memory fingerprints:
/// `account/read` can succeed even when its refresh attempt failed.
///
/// # Errors
/// Rejects missing, API-key, or externally managed authentication, an account
/// change during refresh, an unconfirmed rotation, and CLI/RPC failures.
pub async fn refresh_native_auth() -> Result<NativeAuthRefresh> {
    let deadline = Instant::now() + REFRESH_TIMEOUT;
    let _guard = lock_native_refresh(deadline).await?;
    let program =
        which::which(CLI_NAME).map_err(|_| CautError::ProviderNotFound(CLI_NAME.to_string()))?;
    let mut command = Command::new(program);
    command.args(APP_SERVER_ARGS);
    refresh_with_command_until(command, deadline, None)
        .await
        .map(|refreshed| refreshed.account)
}

/// The caller holds the shared native-renewal lock and verifies persistence
/// after this returns. `CODEX_HOME` is pinned to the file that supplied the token.
pub(super) async fn recover_native_auth(
    target: &RecoveryTarget<'_>,
    home: &Path,
    deadline: Instant,
) -> Result<RefreshedNativeAuth> {
    let program =
        which::which(CLI_NAME).map_err(|_| CautError::ProviderNotFound(CLI_NAME.to_string()))?;
    let mut command = Command::new(program);
    let workspace = toml::Value::String(target.workspace().to_owned());
    command
        .arg("--no-daemon")
        .args(["-c", "cli_auth_credentials_store=\"file\""])
        .args(["-c", "forced_login_method=\"chatgpt\""])
        .args(["-c", "model_provider=\"openai\""])
        .arg("-c")
        .arg(format!("forced_chatgpt_workspace_id={workspace}"))
        .args(APP_SERVER_ARGS)
        .env("CODEX_HOME", home)
        .env_remove("CODEX_ACCESS_TOKEN")
        .env_remove("CODEX_API_KEY")
        .env_remove("OPENAI_API_KEY")
        .env_remove("CODEX_EXEC_SERVER_URL");
    refresh_with_command_until(command, deadline, Some(target)).await
}

pub(super) struct RefreshedNativeAuth {
    pub(super) account: NativeAuthRefresh,
    pub(super) token_fingerprint: [u8; 32],
}

#[cfg(all(test, unix))]
async fn refresh_with_command(command: Command, limit: Duration) -> Result<NativeAuthRefresh> {
    let deadline = Instant::now() + limit;
    refresh_with_command_until(command, deadline, None)
        .await
        .map(|refreshed| refreshed.account)
}

async fn refresh_with_command_until(
    command: Command,
    deadline: Instant,
    target: Option<&RecoveryTarget<'_>>,
) -> Result<RefreshedNativeAuth> {
    let mut session = RpcSession::spawn(command)?;
    let result = timeout_at(deadline, session.refresh_auth(target))
        .await
        .unwrap_or_else(|_| {
            Err(CautError::TimeoutWithProvider {
                provider: Provider::Codex.cli_name().to_string(),
                seconds: REFRESH_TIMEOUT.as_secs(),
            })
        });
    session.shutdown_before(deadline).await;
    result
}

/// A running app-server child and its stdio.
struct RpcSession {
    child: Child,
    stdin: ChildStdin,
    stdout: Lines<BufReader<ChildStdout>>,
    next_id: u64,
}

impl RpcSession {
    /// Spawn the app-server.
    fn spawn(mut command: Command) -> Result<Self> {
        let mut child = command
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .kill_on_drop(true)
            .spawn()
            .map_err(|e| {
                if e.kind() == std::io::ErrorKind::NotFound {
                    CautError::ProviderNotFound(CLI_NAME.to_string())
                } else {
                    common::fetch_failed(Provider::Codex, format!("codex app-server: {e}"))
                }
            })?;
        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| common::fetch_failed(Provider::Codex, "codex app-server: no stdin"))?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| common::fetch_failed(Provider::Codex, "codex app-server: no stdout"))?;
        Ok(Self {
            child,
            stdin,
            stdout: BufReader::new(stdout).lines(),
            next_id: 1,
        })
    }

    /// Run the session: rate limits are required, the account is best effort.
    async fn read_usage(&mut self) -> Result<(Value, Option<Value>)> {
        self.initialize().await?;
        // The app-server answers on one stdout stream, so requests stay serial.
        let limits = self
            .request("account/rateLimits/read", json!({}), REQUEST_TIMEOUT)
            .await?;
        let account = self
            .request("account/read", json!({}), REQUEST_TIMEOUT)
            .await
            .ok();
        Ok((limits, account))
    }

    async fn initialize(&mut self) -> Result<()> {
        self.request(
            "initialize",
            json!({"clientInfo": {"name": "caut", "version": env!("CARGO_PKG_VERSION")}}),
            INITIALIZE_TIMEOUT,
        )
        .await?;
        self.notify("initialized").await
    }

    async fn refresh_auth(
        &mut self,
        target: Option<&RecoveryTarget<'_>>,
    ) -> Result<RefreshedNativeAuth> {
        self.initialize().await.map_err(redact_refresh_rpc_error)?;
        // `account/read` uses type=chatgpt for managed AND external tokens.
        // Check the dedicated auth mode before asking for any token material.
        let status = self.auth_status(false).await?;
        require_managed_auth(&status)?;
        let before = self.refresh_account(false).await?;
        if before.account_email.is_none()
            && before.user_id.is_none()
            && before.workspace_id.is_none()
        {
            return Err(refresh_auth_error(
                "Codex did not supply an account identity; update the Codex CLI before refreshing",
            ));
        }
        let previous_status = self.auth_status(true).await?;
        let previous_access_token = managed_access_token(&previous_status)?;
        let previous_token = token_fingerprint(previous_access_token);
        if let Some(target) = target {
            target.verify(&before, previous_access_token)?;
            // Native initialization can already have renewed an expired token.
            // Confirm that replacement rather than forcing a second rotation.
            if target.is_fresh_replacement(previous_access_token) {
                let confirmed = self.refresh_account(false).await?;
                target.verify(&confirmed, previous_access_token)?;
                if !same_account(&before, &confirmed) {
                    return Err(refresh_auth_error(
                        "the native Codex account changed during refresh; check `codex login status`",
                    ));
                }
                return Ok(RefreshedNativeAuth {
                    account: confirmed,
                    token_fingerprint: previous_token,
                });
            }
        }

        // This is the sole explicit refresh request. Do not retry a rotating
        // credential or invoke account/login/start on any failure.
        let after = self.refresh_account(true).await?;
        if !same_account(&before, &after) {
            return Err(refresh_auth_error(
                "the native Codex account changed during refresh; check `codex login status`",
            ));
        }
        let current_status = self.auth_status(true).await?;
        let current_access_token = managed_access_token(&current_status)?;
        let current_token = token_fingerprint(current_access_token);
        if let Some(target) = target {
            target.verify(&after, current_access_token)?;
        }
        if previous_token == current_token {
            return Err(refresh_auth_error(
                "Codex did not confirm a changed access token; refresh may have failed. Check \
                 `codex login status` and use `codex login` if authentication has expired",
            ));
        }
        // Check again after reading the changed token: another CLI process
        // may have switched accounts between either pair of RPC requests.
        let confirmed = self.refresh_account(false).await?;
        if let Some(target) = target {
            target.verify(&confirmed, current_access_token)?;
        }
        if !same_account(&before, &confirmed) || !same_account(&after, &confirmed) {
            return Err(refresh_auth_error(
                "the native Codex account changed during refresh; check `codex login status`",
            ));
        }
        Ok(RefreshedNativeAuth {
            account: confirmed,
            token_fingerprint: current_token,
        })
    }

    async fn auth_status(&mut self, include_token: bool) -> Result<Value> {
        self.request(
            "getAuthStatus",
            json!({"includeToken": include_token, "refreshToken": false}),
            REFRESH_TIMEOUT,
        )
        .await
        .map_err(redact_refresh_rpc_error)
    }

    async fn refresh_account(&mut self, refresh: bool) -> Result<NativeAuthRefresh> {
        let result = self
            .request(
                "account/read",
                json!({"refreshToken": refresh}),
                REFRESH_TIMEOUT,
            )
            .await
            .map_err(redact_refresh_rpc_error)?;
        let account = result.get("account");
        if account
            .and_then(|account| account.get("type"))
            .and_then(Value::as_str)
            != Some("chatgpt")
        {
            return Err(refresh_auth_error(
                "the native Codex login is no longer a managed ChatGPT account",
            ));
        }
        Ok(NativeAuthRefresh {
            account_email: non_empty(account.and_then(|account| account.get("email"))),
            user_id: non_empty(result.get("userId")),
            workspace_id: non_empty(result.pointer("/workspaceRouting/chatgptAccountId")),
            plan: non_empty(account.and_then(|account| account.get("planType"))),
        })
    }

    /// Send a request and wait for its result.
    async fn request(&mut self, method: &str, params: Value, limit: Duration) -> Result<Value> {
        let id = self.next_id;
        self.next_id += 1;
        self.send(&json!({"id": id, "method": method, "params": params}))
            .await?;
        timeout(limit, self.read_response(id, method))
            .await
            .map_err(|_| CautError::TimeoutWithProvider {
                provider: Provider::Codex.cli_name().to_string(),
                seconds: limit.as_secs(),
            })?
    }

    /// Send a notification (no id, no reply).
    async fn notify(&mut self, method: &str) -> Result<()> {
        self.send(&json!({"method": method, "params": {}})).await
    }

    async fn send(&mut self, message: &Value) -> Result<()> {
        let mut line = message.to_string();
        line.push('\n');
        self.stdin.write_all(line.as_bytes()).await.map_err(|e| {
            common::fetch_failed(Provider::Codex, format!("codex app-server stdin: {e}"))
        })?;
        self.stdin.flush().await.map_err(|e| {
            common::fetch_failed(Provider::Codex, format!("codex app-server stdin: {e}"))
        })
    }

    /// Read lines until the reply to `id`, skipping notifications and noise.
    async fn read_response(&mut self, id: u64, method: &str) -> Result<Value> {
        loop {
            let line = self
                .stdout
                .next_line()
                .await
                .map_err(|e| {
                    common::fetch_failed(Provider::Codex, format!("codex app-server stdout: {e}"))
                })?
                .ok_or_else(|| {
                    common::fetch_failed(
                        Provider::Codex,
                        format!("codex app-server exited before answering `{method}`"),
                    )
                })?;
            if line.len() > MAX_LINE_BYTES {
                return Err(common::fetch_failed(
                    Provider::Codex,
                    "codex app-server line exceeded the size limit",
                ));
            }
            if let Some(result) = match_response(&line, id, method)? {
                return Ok(result);
            }
        }
    }

    /// Close stdin and make sure the child is gone.
    async fn shutdown(self) {
        self.shutdown_before(Instant::now() + Duration::from_secs(2))
            .await;
    }

    async fn shutdown_before(mut self, deadline: Instant) {
        let _ = self.child.start_kill();
        let _ = timeout_at(deadline, self.child.wait()).await;
    }
}

fn refresh_auth_error(reason: &str) -> CautError {
    CautError::AuthInvalid {
        provider: Provider::Codex.cli_name().to_string(),
        reason: reason.to_string(),
    }
}

fn require_managed_auth(status: &Value) -> Result<()> {
    match status.get("authMethod").and_then(Value::as_str) {
        Some("chatgpt") => Ok(()),
        None => Err(CautError::AuthNotConfigured {
            provider: Provider::Codex.cli_name().to_string(),
        }),
        Some(_) => Err(refresh_auth_error(
            "refresh supports only the Codex CLI's managed ChatGPT login; API keys and \
             externally managed tokens must be renewed by their owner",
        )),
    }
}

fn managed_access_token(status: &Value) -> Result<&str> {
    require_managed_auth(status)?;
    status
        .get("authToken")
        .and_then(Value::as_str)
        .filter(|token| !token.trim().is_empty())
        .ok_or_else(|| refresh_auth_error("Codex did not return a usable native access token"))
}

/// A plan can change during renewal, but an observed identity cannot.
fn same_account(before: &NativeAuthRefresh, after: &NativeAuthRefresh) -> bool {
    [
        (&before.account_email, &after.account_email),
        (&before.user_id, &after.user_id),
        (&before.workspace_id, &after.workspace_id),
    ]
    .iter()
    .all(|(before, after)| before.is_none() || before == after)
}

/// RPC diagnostics may contain OAuth responses or bearer tokens. Refresh never
/// forwards them to the caller, including verbose logs and JSON error output.
fn redact_refresh_rpc_error(error: CautError) -> CautError {
    match error {
        CautError::TimeoutWithProvider { .. } | CautError::ProviderNotFound(_) => error,
        CautError::AuthInvalid { .. } => refresh_auth_error(
            "Codex could not refresh its native login; check `codex login status` and \
             use `codex login` if authentication has expired",
        ),
        _ => common::fetch_failed(
            Provider::Codex,
            "Codex app-server did not complete the refresh protocol; check or update the Codex CLI",
        ),
    }
}

#[cfg(all(test, unix))]
mod refresh_tests;

/// Interpret one stdout line: `Some(result)` for the reply to `id`, `None` for
/// anything else (notifications, other ids, non-JSON output).
fn match_response(line: &str, id: u64, method: &str) -> Result<Option<Value>> {
    let Ok(message) = serde_json::from_str::<Value>(line.trim()) else {
        return Ok(None);
    };
    let matches_id = match message.get("id") {
        Some(Value::Number(n)) => n.as_u64() == Some(id),
        Some(Value::String(s)) => s.parse::<u64>().ok() == Some(id),
        _ => false,
    };
    if !matches_id {
        return Ok(None);
    }
    if let Some(error) = message.get("error") {
        let text = error
            .get("message")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(rpc_error(method, text));
    }
    message.get("result").cloned().map(Some).ok_or_else(|| {
        common::fetch_failed(Provider::Codex, format!("`{method}` reply has no result"))
    })
}

/// Classify an RPC error message.
fn rpc_error(method: &str, text: &str) -> CautError {
    let lower = text.to_lowercase();
    let auth_markers = [
        "login",
        "logged in",
        "log in",
        "sign in",
        "unauthorized",
        "auth",
    ];
    if auth_markers.iter().any(|marker| lower.contains(marker)) {
        CautError::AuthInvalid {
            provider: Provider::Codex.cli_name().to_string(),
            reason: format!("`{method}`: {text} (run `codex login`)"),
        }
    } else {
        common::fetch_failed(Provider::Codex, format!("`{method}` failed: {text}"))
    }
}

/// Map `account/rateLimits/read` (+ `account/read`) into a fetch result.
fn map_rpc_usage(
    limits_result: &Value,
    account_result: Option<&Value>,
    now: DateTime<Utc>,
) -> Result<ProviderFetch> {
    let by_limit_id = limits_result
        .get("rateLimitsByLimitId")
        .or_else(|| limits_result.get("rate_limits_by_limit_id"))
        .and_then(Value::as_object);
    let empty = Value::Null;
    let limits = limits_result
        .get("rateLimits")
        .filter(|value| value.is_object())
        .or_else(|| by_limit_id.and_then(|map| map.get("codex")))
        .unwrap_or(&empty);

    let account = account_result.and_then(|a| a.get("account"));
    let is_chatgpt = account
        .and_then(|a| a.get("type"))
        .and_then(Value::as_str)
        .is_some_and(|t| t.eq_ignore_ascii_case("chatgpt"));
    let email = account
        .filter(|_| is_chatgpt)
        .and_then(|a| non_empty(a.get("email")));
    let plan =
        non_empty(limits.get("planType").or_else(|| limits.get("plan_type"))).or_else(|| {
            account
                .filter(|_| is_chatgpt)
                .and_then(|a| non_empty(a.get("planType")))
        });

    let (primary, secondary) = normalize_windows(
        limits.get("primary").and_then(rpc_window),
        limits.get("secondary").and_then(rpc_window),
    );

    let default_id = limits
        .get("limitId")
        .and_then(Value::as_str)
        .unwrap_or("codex");
    let mut scoped = Vec::new();
    let mut candidates = vec![limits];
    if let Some(map) = by_limit_id {
        for (key, bucket) in map {
            let id = bucket
                .get("limitId")
                .and_then(Value::as_str)
                .filter(|id| !id.is_empty())
                .unwrap_or(key);
            if id == default_id || key == default_id {
                continue;
            }
            let name = non_empty(bucket.get("limitName"));
            append_scoped_windows(
                &mut scoped,
                id,
                name.as_deref().unwrap_or(id),
                bucket.get("primary").and_then(rpc_window),
                bucket.get("secondary").and_then(rpc_window),
            );
        }
        let mut others: Vec<&Value> = map.values().collect();
        others.sort_by_key(|v| {
            non_empty(v.get("limitName").or_else(|| v.get("limitId"))).unwrap_or_default()
        });
        candidates.extend(others);
    }
    let provider_cost = candidates.iter().find_map(|candidate| {
        candidate
            .get("individualLimit")
            .or_else(|| candidate.get("individual_limit"))
            .and_then(|l| credit_limit_cost(l, now))
    });

    let credits = limits
        .get("credits")
        .and_then(|value| credits_from(value, now));

    let identity = (email.is_some() || plan.is_some()).then_some(ProviderIdentity {
        account_email: email,
        account_organization: None,
        login_method: plan,
    });

    let usage = UsageSnapshot {
        ordinary_usage_allowed: limits_result
            .get("ordinaryUsageAllowed")
            .and_then(Value::as_bool),
        primary,
        secondary,
        scoped,
        provider_cost,
        updated_at: now,
        identity,
        ..UsageSnapshot::empty()
    };
    if !usage.has_quota()
        && usage.ordinary_usage_allowed.is_none()
        && usage.identity.is_none()
        && credits.is_none()
    {
        return Err(common::fetch_failed(
            Provider::Codex,
            "codex app-server returned no rate limits",
        ));
    }
    Ok(ProviderFetch {
        usage,
        credits,
        captured_scope: None,
    })
}

/// One `{usedPercent, windowDurationMins, resetsAt}` window.
fn rpc_window(value: &Value) -> Option<RateWindow> {
    let used_percent = number(value.get("usedPercent"))?;
    #[allow(clippy::cast_possible_truncation)] // window lengths are small
    let window_minutes = number(value.get("windowDurationMins"))
        .filter(|m| *m > 0.0)
        .map(|m| m as i32);
    #[allow(clippy::cast_possible_truncation)] // epoch seconds fit in i64
    let resets_at = number(value.get("resetsAt"))
        .filter(|v| *v > 0.0)
        .and_then(|v| DateTime::from_timestamp(v as i64, 0));
    Some(RateWindow {
        used_percent,
        window_minutes,
        resets_at,
        reset_description: None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn now() -> DateTime<Utc> {
        DateTime::from_timestamp(1_766_900_000, 0).unwrap()
    }

    #[test]
    fn match_response_skips_noise_and_other_ids() {
        assert!(match_response("not json", 2, "m").unwrap().is_none());
        assert!(
            match_response(
                r#"{"method":"remoteControl/status/changed","params":{}}"#,
                2,
                "m"
            )
            .unwrap()
            .is_none()
        );
        assert!(
            match_response(r#"{"id":1,"result":{}}"#, 2, "m")
                .unwrap()
                .is_none()
        );
        let result = match_response(r#"{"id":2,"result":{"ok":true}}"#, 2, "m")
            .unwrap()
            .unwrap();
        assert_eq!(result, json!({"ok": true}));
        let result = match_response(r#"{"id":"2","result":1}"#, 2, "m")
            .unwrap()
            .unwrap();
        assert_eq!(result, json!(1));
    }

    #[test]
    fn match_response_maps_errors() {
        let err =
            match_response(r#"{"id":2,"error":{"message":"Not logged in"}}"#, 2, "m").unwrap_err();
        assert!(matches!(err, CautError::AuthInvalid { .. }));
        let err = match_response(r#"{"id":2,"error":{"message":"boom"}}"#, 2, "m").unwrap_err();
        assert!(matches!(err, CautError::FetchFailed { .. }));
        let err = match_response(r#"{"id":2}"#, 2, "m").unwrap_err();
        assert!(matches!(err, CautError::FetchFailed { .. }));
    }

    #[test]
    fn maps_rate_limits_and_account() {
        let limits = json!({"rateLimits": {
            "primary": {"usedPercent": 12, "windowDurationMins": 300, "resetsAt": 1_766_948_068},
            "secondary": {"usedPercent": 40.5, "windowDurationMins": 10080, "resetsAt": 1_767_407_914},
            "credits": {"hasCredits": true, "unlimited": false, "balance": "7.5"}
        }});
        let account = json!({"account": {"type": "chatgpt", "email": "stub@example.com", "planType": "pro"}, "requiresOpenaiAuth": false});
        let fetch = map_rpc_usage(&limits, Some(&account), now()).unwrap();
        let primary = fetch.usage.primary.unwrap();
        assert!((primary.used_percent - 12.0).abs() < f64::EPSILON);
        assert_eq!(primary.window_minutes, Some(300));
        assert_eq!(
            primary.resets_at,
            DateTime::from_timestamp(1_766_948_068, 0)
        );
        assert!((fetch.usage.secondary.unwrap().used_percent - 40.5).abs() < f64::EPSILON);
        let identity = fetch.usage.identity.unwrap();
        assert_eq!(identity.account_email.as_deref(), Some("stub@example.com"));
        assert_eq!(identity.login_method.as_deref(), Some("pro"));
        assert!((fetch.credits.unwrap().remaining - 7.5).abs() < f64::EPSILON);
    }

    #[test]
    fn missing_and_unlimited_rpc_credit_balances_are_not_recorded_as_zero() {
        for credits in [
            json!({}),
            json!({"hasCredits": true, "balance": null}),
            json!({"hasCredits": true, "unlimited": true, "balance": "0"}),
        ] {
            let limits =
                json!({"rateLimits": {"primary": {"usedPercent": 20}, "credits": credits}});
            let result = map_rpc_usage(&limits, None, now()).unwrap();
            assert!(result.credits.is_none());
            assert!(result.usage.primary.is_some());
        }
        let limits = json!({"rateLimits": {"credits": {"hasCredits": true, "balance": "0"}}});
        let result = map_rpc_usage(&limits, None, now()).unwrap();
        assert!(result.credits.unwrap().remaining.abs() < f64::EPSILON);
    }

    #[test]
    fn rate_limit_plan_wins_and_api_key_accounts_have_no_email() {
        let limits = json!({"rateLimits": {"planType": "plus", "primary": {"usedPercent": 1}}});
        let account = json!({"account": {"type": "apiKey"}});
        let fetch = map_rpc_usage(&limits, Some(&account), now()).unwrap();
        let identity = fetch.usage.identity.unwrap();
        assert_eq!(identity.account_email, None);
        assert_eq!(identity.login_method.as_deref(), Some("plus"));
        assert!(fetch.credits.is_none());
    }

    #[test]
    fn credit_limit_found_in_limits_by_id() {
        let limits = json!({
            "rateLimits": {"primary": null},
            "rateLimitsByLimitId": {"b": {"limitName": "b"}, "a": {"limitName": "a", "individualLimit": {"limit": 100, "used": 40}}}
        });
        let fetch = map_rpc_usage(&limits, None, now()).unwrap();
        let cost = fetch.usage.provider_cost.unwrap();
        assert!((cost.used - 40.0).abs() < f64::EPSILON);
    }

    #[test]
    fn http_and_rpc_keep_the_same_model_quota_windows() {
        let http = json!({"additional_rate_limits": [{
            "metered_feature": "review", "limit_name": "Code Review", "rate_limit": {
                "primary_window": {"used_percent": 1, "limit_window_seconds": 18000},
                "secondary_window": {"used_percent": 99, "limit_window_seconds": 604_800}
            }
        }]});
        let rpc = json!({
            "rateLimits": {"limitId": "codex", "primary": {"usedPercent": 10}},
            "rateLimitsByLimitId": {
                "codex": {"limitId": "codex", "primary": {"usedPercent": 10}},
                "review": {"limitName": "Code Review",
                    "primary": {"usedPercent": 1, "windowDurationMins": 300},
                    "secondary": {"usedPercent": 99, "windowDurationMins": 10080}}
            }
        });
        let cli = map_rpc_usage(&rpc, None, now()).unwrap().usage;
        let api = super::super::map_usage_response(&http, None, None, now()).usage;
        assert_eq!(cli.scoped.len(), 2);
        assert_eq!(cli.scoped[1].kind.as_deref(), Some("codex-review-weekly"));
        assert_eq!(cli.worst_used_percent(), Some(99.0));
        assert_eq!(
            serde_json::to_value(&cli.scoped).unwrap(),
            serde_json::to_value(&api.scoped).unwrap()
        );
        let model_only = json!({"rateLimitsByLimitId": {
            "gpt_5_codex_spark": {"secondary": {"usedPercent": 61, "windowDurationMins": 10080}}
        }});
        let scoped = map_rpc_usage(&model_only, None, now())
            .unwrap()
            .usage
            .scoped;
        assert_eq!(scoped.len(), 1);
        assert_eq!(scoped[0].kind.as_deref(), Some("codex-spark-weekly"));
    }

    #[test]
    fn preserves_ordinary_permission_independently_of_quota_and_model_limits() {
        for allowed in [true, false] {
            let http = json!({"rate_limit": {
                "allowed": allowed, "primary_window": {"used_percent": 4}
            }});
            let api = super::super::map_usage_response(&http, None, None, now()).usage;
            assert_eq!(api.ordinary_usage_allowed, Some(allowed));
            assert_eq!(api.worst_used_percent(), Some(4.0));

            let rpc = json!({"ordinaryUsageAllowed": allowed, "rateLimits": {}});
            let cli = map_rpc_usage(&rpc, None, now()).unwrap().usage;
            assert_eq!(cli.ordinary_usage_allowed, Some(allowed));
            assert_eq!(cli.worst_used_percent(), None);
        }
        let model_only = json!({"additional_rate_limits": [{
            "metered_feature": "review", "rate_limit": {"allowed": false}
        }]});
        assert_eq!(
            super::super::map_usage_response(&model_only, None, None, now())
                .usage
                .ordinary_usage_allowed,
            None
        );
    }

    #[test]
    fn empty_reply_is_an_error() {
        assert!(map_rpc_usage(&json!({}), None, now()).is_err());
        assert!(map_rpc_usage(&json!({"rateLimits": {}}), None, now()).is_err());
    }

    /// Drive a full session against a stub app-server script.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_against_stub_server() {
        let script = r#"
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialized"'*) ;;
    *'"method":"initialize"'*)
      printf '%s\n' '{"method":"remoteControl/status/changed","params":{}}'
      printf '%s\n' 'stub diagnostic'
      printf '%s\n' '{"id":1,"result":{}}' ;;
    *'account/rateLimits/read'*)
      printf '%s\n' '{"id":2,"result":{"rateLimits":{"primary":{"usedPercent":12,"windowDurationMins":300,"resetsAt":1766948068}}}}' ;;
    *'account/read'*)
      printf '%s\n' '{"id":3,"result":{"account":{"type":"chatgpt","email":"stub@example.com","planType":"pro"}}}' ;;
  esac
done
"#;
        let mut command = Command::new("sh");
        command.arg("-c").arg(script);
        let mut session = RpcSession::spawn(command).unwrap();
        let result = session.read_usage().await;
        session.shutdown().await;
        let (limits, account) = result.unwrap();
        let fetch = map_rpc_usage(&limits, account.as_ref(), now()).unwrap();
        assert!((fetch.usage.primary.unwrap().used_percent - 12.0).abs() < f64::EPSILON);
        assert_eq!(
            fetch.usage.identity.unwrap().account_email.as_deref(),
            Some("stub@example.com")
        );
    }

    /// A server that exits mid-session is an error, not a hang.
    #[cfg(unix)]
    #[tokio::test]
    async fn session_reports_early_exit() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("read -r line; exit 0");
        let mut session = RpcSession::spawn(command).unwrap();
        let result = session.read_usage().await;
        session.shutdown().await;
        assert!(result.is_err());
    }
}
