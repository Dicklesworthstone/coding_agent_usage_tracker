//! Read model quotas delivered by Antigravity CLI's status line hook.
//!
//! The hook receives first-party JSON on stdin. Persist only quota observations
//! and the reported identity; a raw frame can also contain private workspace,
//! conversation and transcript details.

use std::io::Read;
use std::path::{Path, PathBuf};

use chrono::{DateTime, TimeDelta, Utc};
use serde_json::Value;

use crate::core::fetch_plan::{FetchContext, FetchKind, FetchPlan, FetchStrategy};
use crate::core::models::{ProviderIdentity, RateWindow, ScopedWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::{AppPaths, cache};

const STRATEGY: &str = "antigravity-statusline";
const MAX_FRAME_BYTES: u64 = 1024 * 1024;

fn capture_path() -> PathBuf {
    AppPaths::new().cache.join("antigravity-statusline-v1.json")
}

fn unavailable(message: &str) -> CautError {
    CautError::ProviderUnavailable {
        provider: Provider::Antigravity.cli_name().to_string(),
        message: message.to_string(),
    }
}

/// Create the local-only fetch plan for Antigravity.
#[must_use]
pub fn fetch_plan() -> FetchPlan {
    FetchPlan::new(
        Provider::Antigravity,
        vec![FetchStrategy {
            id: STRATEGY,
            kind: FetchKind::LocalProbe,
            is_available: |ctx| ctx.account_token().is_none(),
            should_fallback: |_| false,
        }],
    )
}

/// Capture one status line update without emitting display text. The user's
/// existing status line can be retained with `stack_with_default`.
///
/// # Errors
/// Returns an error for invalid input or when the private cache cannot be written.
pub fn capture_stdin() -> Result<()> {
    capture(std::io::stdin().lock(), &capture_path(), Utc::now())
}

fn capture(input: impl Read, path: &Path, observed: DateTime<Utc>) -> Result<()> {
    let mut bytes = Vec::new();
    input.take(MAX_FRAME_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FRAME_BYTES {
        return Err(CautError::ParseResponse(
            "Antigravity status line frame exceeds 1 MiB".into(),
        ));
    }
    let frame: Value = serde_json::from_slice(&bytes)
        .map_err(|_| CautError::ParseResponse("Invalid Antigravity status line JSON".into()))?;
    if frame.get("product").and_then(Value::as_str) != Some("antigravity") {
        return Err(CautError::ParseResponse(
            "Expected an Antigravity CLI status line frame".into(),
        ));
    }

    let mut snapshot = UsageSnapshot::empty();
    snapshot.updated_at = observed;
    let email = frame.get("email").and_then(Value::as_str).and_then(label);
    let plan = frame
        .get("plan_tier")
        .and_then(Value::as_str)
        .and_then(label);
    if email.is_some() || plan.is_some() {
        snapshot.identity = Some(ProviderIdentity {
            account_email: email.map(str::to_owned),
            account_organization: None,
            login_method: Some(plan.unwrap_or("local").to_string()),
        });
    }

    if let Some(buckets) = frame.get("quota").and_then(Value::as_object) {
        for (name, bucket) in buckets {
            if let Some(window) = quota_window(name, bucket, observed) {
                snapshot.scoped.push(window);
            }
        }
        snapshot
            .scoped
            .sort_unstable_by(|a, b| a.label.cmp(&b.label));
    }
    // A valid frame without quotas (including logout or initialization) must
    // supersede the previous session just as a populated frame does.
    cache::write(path, &snapshot)
}

fn label(value: &str) -> Option<&str> {
    let value = value.trim();
    (!value.is_empty() && value.len() <= 512 && !value.chars().any(char::is_control))
        .then_some(value)
}

fn quota_window(name: &str, bucket: &Value, observed: DateTime<Utc>) -> Option<ScopedWindow> {
    let name = label(name)?;
    if let Some(disabled) = bucket.get("disabled")
        && disabled.as_bool() != Some(false)
    {
        return None;
    }
    // remaining_amount has no denominator and cannot establish a percentage.
    let remaining = bucket.get("remaining_fraction")?.as_f64()?;
    if !(0.0..=1.0).contains(&remaining) {
        return None;
    }
    let resets_at = if let Some(reset) = bucket.get("reset_time").filter(|v| !v.is_null()) {
        Some(DateTime::parse_from_rfc3339(reset.as_str()?).ok()?.to_utc())
    } else if let Some(seconds) = bucket.get("reset_in_seconds").filter(|v| !v.is_null()) {
        let duration = TimeDelta::try_seconds(seconds.as_i64()?)?;
        Some(observed.checked_add_signed(duration)?)
    } else {
        None
    };
    if resets_at.is_some_and(|reset| reset <= observed) {
        return None;
    }
    Some(ScopedWindow {
        label: name.to_string(),
        kind: None,
        severity: None,
        is_active: false,
        window: RateWindow {
            used_percent: (1.0 - remaining) * 100.0,
            window_minutes: None,
            resets_at,
            reset_description: None,
        },
    })
}

/// Read the last delivered frame, retaining its observation time.
///
/// # Errors
/// Returns an error when the selected source is unsupported or the hook has
/// not supplied a recent observation.
pub async fn fetch(strategy_id: &str, ctx: &FetchContext) -> Result<UsageSnapshot> {
    if strategy_id != STRATEGY {
        return Err(super::unknown_strategy(Provider::Antigravity, strategy_id));
    }
    if ctx.account_token().is_some() {
        return Err(CautError::Config(
            "Antigravity status line captures are local to the reporting CLI session".into(),
        ));
    }
    let data = tokio::fs::read(capture_path()).await.map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            unavailable("Configure the Antigravity CLI statusLine command to run `caut antigravity-statusline`")
        } else {
            CautError::Io(e)
        }
    })?;
    let snapshot: UsageSnapshot = serde_json::from_slice(&data)
        .map_err(|_| unavailable("Unreadable Antigravity quota capture; reopen the CLI"))?;
    current(snapshot, Utc::now())
}

fn current(mut snapshot: UsageSnapshot, now: DateTime<Utc>) -> Result<UsageSnapshot> {
    let age = now - snapshot.updated_at;
    if age < TimeDelta::zero() || age >= TimeDelta::hours(1) {
        return Err(unavailable(
            "Antigravity status line observation is stale or future-dated; open /usage in the CLI",
        ));
    }
    snapshot
        .scoped
        .retain(|scope| scope.window.resets_at.is_none_or(|reset| reset > now));
    Ok(snapshot)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn preserves_fractional_quota_buckets_and_only_captures_usage_fields() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("quota.json");
        let observed = Utc::now();
        let reset = observed + TimeDelta::minutes(15);
        let frame = json!({
            "product": "antigravity", "email": "a@example.test", "plan_tier": "Pro",
            "transcript_path": "/private/path", "conversation_title": "private-title",
            "quota": {
                "z-weekly": {"remaining_fraction": 0.75, "reset_time": reset},
                "a-window": {"remaining_fraction": 0.0, "reset_in_seconds": 60},
                "unknown": {"remaining_amount": 40},
                "disabled": {"remaining_fraction": 0.0, "disabled": true},
                "invalid": {"remaining_fraction": -1.0},
                "bad-clock": {"remaining_fraction": 0.1, "reset_time": "invalid"}
            }
        });
        capture(frame.to_string().as_bytes(), &path, observed).unwrap();
        let saved = std::fs::read_to_string(&path).unwrap();
        assert!(!saved.contains("private"));
        let snapshot: UsageSnapshot = serde_json::from_str(&saved).unwrap();
        assert_eq!(snapshot.updated_at, observed);
        assert!(snapshot.primary.is_none());
        assert_eq!(snapshot.scoped.len(), 2);
        assert_eq!(snapshot.scoped[0].label, "a-window");
        assert_eq!(snapshot.scoped[0].window.used_percent, 100.0);
        assert_eq!(snapshot.scoped[1].window.used_percent, 25.0);
        assert_eq!(snapshot.scoped[1].window.resets_at, Some(reset));
        assert!(current(snapshot.clone(), observed - TimeDelta::seconds(1)).is_err());
        assert!(current(snapshot.clone(), observed + TimeDelta::hours(1)).is_err());
        let later = current(snapshot, observed + TimeDelta::minutes(1)).unwrap();
        assert_eq!(later.updated_at, observed);
        assert_eq!(later.scoped.len(), 1);
        assert_eq!(later.scoped[0].label, "z-weekly");
    }

    #[test]
    fn empty_frame_replaces_previous_login_and_wrong_product_is_rejected() {
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path().join("quota.json");
        let observed = Utc::now();
        let previous = br#"{"product":"antigravity","email":"old@example.test","quota":{"a":{"remaining_fraction":0.4}}}"#;
        capture(previous.as_slice(), &path, observed).unwrap();
        let invalid = br#"{"product":"other","email":"other@example.test"}"#;
        assert!(capture(invalid.as_slice(), &path, observed).is_err());
        let initializing = br#"{"product":"antigravity","agent_state":"initializing"}"#;
        capture(initializing.as_slice(), &path, observed).unwrap();
        let snapshot: UsageSnapshot =
            serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        assert!(!snapshot.has_quota());
        assert!(snapshot.identity.is_none());
    }
}
