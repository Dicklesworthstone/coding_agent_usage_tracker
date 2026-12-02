//! Capture Claude Code's documented status line quota frames.
//!
//! The reporting session supplies percentages and reset times. Context-window
//! usage and session cost are unrelated to subscription quotas and are ignored.
//! No account identity or credential is inferred from the current local login.
//!
//! Contract: <https://code.claude.com/docs/en/statusline#available-data>.

use std::io::Read;
use std::path::PathBuf;

use chrono::{DateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::core::fetch_plan::{FetchContext, ProviderFetch};
use crate::core::models::{RateWindow, ScopedWindow, UsageSnapshot};
use crate::core::provider::Provider;
use crate::error::{CautError, Result};
use crate::storage::{AppPaths, cache};

pub(super) const STRATEGY: &str = "claude-statusline";
const MAX_FRAME_BYTES: u64 = 1024 * 1024;
const CAPTURE_VERSION: u8 = 1;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CapturedWindow {
    used_percentage: f64,
    resets_at: DateTime<Utc>,
}

#[derive(Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct CapturedQuotas {
    five_hour: Option<CapturedWindow>,
    seven_day: Option<CapturedWindow>,
    spend_limit: Option<CapturedWindow>,
}

impl CapturedQuotas {
    fn has_new_reading(&self, previous: &Self) -> bool {
        [
            (&self.five_hour, &previous.five_hour),
            (&self.seven_day, &previous.seven_day),
            (&self.spend_limit, &previous.spend_limit),
        ]
        .into_iter()
        .any(|(current, old)| current.is_some() && current != old)
    }
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields, rename_all = "camelCase")]
struct Capture {
    version: u8,
    profile: String,
    session: String,
    observed_at: DateTime<Utc>,
    quotas: CapturedQuotas,
}

struct CaptureLocation {
    path: PathBuf,
    profile: String,
}

fn unavailable(message: &str) -> CautError {
    CautError::ProviderUnavailable {
        provider: Provider::Claude.cli_name().to_string(),
        message: message.to_string(),
    }
}

fn capture_location() -> Result<CaptureLocation> {
    let directory = super::get_claude_dir()
        .ok_or_else(|| unavailable("Cannot resolve the Claude Code configuration directory"))?;
    // Canonicalize existing profiles so symlink aliases share one capture.
    // Missing profiles still get an absolute, profile-specific namespace.
    let directory =
        std::fs::canonicalize(&directory).or_else(|_| std::path::absolute(&directory))?;
    let profile = hex::encode(Sha256::digest(directory.as_os_str().as_encoded_bytes()));
    Ok(CaptureLocation {
        path: AppPaths::new()
            .cache
            .join("claude-statusline-v1")
            .join(format!("{profile}.json")),
        profile,
    })
}

const fn without_selected_account(ctx: &FetchContext) -> bool {
    ctx.account_token.is_none() && ctx.account_id.is_none() && ctx.account_label.is_none()
}

pub(super) fn is_available(ctx: &FetchContext) -> bool {
    without_selected_account(ctx)
        && capture_location().is_ok_and(|location| location.path.is_file())
}

/// Capture one Claude Code status line frame and print its known quota windows.
/// Only normalized percentages, resets and hashed session/profile IDs are saved.
///
/// # Errors
/// Returns an error for invalid input or an unwritable private cache.
pub fn capture_stdin() -> Result<()> {
    let location = capture_location()?;
    let capture = capture(std::io::stdin().lock(), &location, Utc::now())?;
    let display = display(&capture, Utc::now());
    if !display.is_empty() {
        println!("{display}");
    }
    Ok(())
}

fn capture(
    input: impl Read,
    location: &CaptureLocation,
    observed_at: DateTime<Utc>,
) -> Result<Capture> {
    let mut bytes = Vec::new();
    input.take(MAX_FRAME_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FRAME_BYTES {
        return Err(CautError::ParseResponse(
            "Claude status line frame exceeds 1 MiB".into(),
        ));
    }
    let frame: Value = serde_json::from_slice(&bytes)
        .map_err(|_| CautError::ParseResponse("Invalid Claude status line JSON".into()))?;
    let session = frame
        .get("session_id")
        .and_then(Value::as_str)
        .filter(|value| {
            !value.trim().is_empty() && value.len() <= 256 && !value.chars().any(char::is_control)
        })
        .ok_or_else(|| {
            CautError::ParseResponse("Claude status line frame has no valid session_id".into())
        })?;
    let limits = frame.get("rate_limits");
    let quota = |name, capped| {
        limits
            .and_then(|limits| limits.get(name))
            .and_then(|window| parse_window(window, observed_at, capped))
    };
    let mut capture = Capture {
        version: CAPTURE_VERSION,
        profile: location.profile.clone(),
        session: hex::encode(Sha256::digest(session.as_bytes())),
        observed_at,
        quotas: CapturedQuotas {
            five_hour: quota("five_hour", true),
            seven_day: quota("seven_day", true),
            spend_limit: quota("spend_limit", false),
        },
    };
    // Status lines also run for UI changes and idle refresh timers. Repeated
    // delivery or expiry of cached windows must not refresh an old observation.
    if let Ok(previous) = read_capture(location)
        && previous.session == capture.session
        && !capture.quotas.has_new_reading(&previous.quotas)
        && previous.observed_at <= observed_at
    {
        capture.observed_at = previous.observed_at;
    }
    // A valid initialization/logout frame without rate limits supersedes the
    // previous capture. Unknown, malformed and reset windows stay absent.
    cache::write(&location.path, &capture)?;
    Ok(capture)
}

fn parse_window(value: &Value, observed_at: DateTime<Utc>, capped: bool) -> Option<CapturedWindow> {
    let used_percentage = value.get("used_percentage")?.as_f64()?;
    if !valid_percentage(used_percentage, capped) {
        return None;
    }
    let resets_at = DateTime::from_timestamp(value.get("resets_at")?.as_i64()?, 0)?;
    (resets_at > observed_at).then_some(CapturedWindow {
        used_percentage,
        resets_at,
    })
}

const fn valid_percentage(value: f64, capped: bool) -> bool {
    value.is_finite() && value >= 0.0 && (!capped || value <= 100.0)
}

fn read_capture(location: &CaptureLocation) -> Result<Capture> {
    let file = std::fs::File::open(&location.path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            unavailable(
                "Configure Claude Code statusLine.command to run caut claude-statusline, then send a message in Claude Code",
            )
        } else {
            CautError::Io(error)
        }
    })?;
    let mut bytes = Vec::new();
    file.take(MAX_FRAME_BYTES + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > MAX_FRAME_BYTES {
        return Err(unavailable("Claude status line capture is too large"));
    }
    let capture: Capture = serde_json::from_slice(&bytes)
        .map_err(|_| unavailable("Unreadable Claude quota capture; run the status line again"))?;
    if capture.version != CAPTURE_VERSION
        || capture.profile != location.profile
        || capture.session.len() != 64
        || !capture.session.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(unavailable(
            "Claude quota capture does not match this profile",
        ));
    }
    Ok(capture)
}

fn current(capture: &Capture, now: DateTime<Utc>) -> Result<UsageSnapshot> {
    let age = now - capture.observed_at;
    if age < TimeDelta::zero() || age >= TimeDelta::hours(1) {
        return Err(unavailable(
            "Claude status line quota observation is stale or future-dated; wait for a new quota reading from Claude Code",
        ));
    }
    let window = |captured: &Option<CapturedWindow>, capped, minutes| {
        let captured = captured.as_ref()?;
        (captured.resets_at > now && valid_percentage(captured.used_percentage, capped)).then(
            || RateWindow {
                used_percent: captured.used_percentage,
                window_minutes: minutes,
                resets_at: Some(captured.resets_at),
                reset_description: Some(crate::util::time::format_countdown(captured.resets_at)),
            },
        )
    };
    let mut snapshot = UsageSnapshot {
        primary: window(
            &capture.quotas.five_hour,
            true,
            Some(super::FIVE_HOUR_WINDOW_MINUTES),
        ),
        secondary: window(
            &capture.quotas.seven_day,
            true,
            Some(super::SEVEN_DAY_WINDOW_MINUTES),
        ),
        updated_at: capture.observed_at,
        ..UsageSnapshot::empty()
    };
    if let Some(window) = window(&capture.quotas.spend_limit, false, None) {
        snapshot.scoped.push(ScopedWindow {
            label: "Gateway spend limit".into(),
            kind: Some("spend_limit".into()),
            severity: None,
            is_active: false,
            window,
        });
    }
    if !snapshot.has_quota() {
        return Err(unavailable(
            "Claude status line has no current quota windows; older versions and API-key sessions may not report subscription limits",
        ));
    }
    Ok(snapshot)
}

fn display(capture: &Capture, now: DateTime<Utc>) -> String {
    let Ok(snapshot) = current(capture, now) else {
        return String::new();
    };
    let mut parts = Vec::new();
    for (name, window) in [
        ("5h", snapshot.primary.as_ref()),
        ("7d", snapshot.secondary.as_ref()),
        ("Spend", snapshot.scoped.first().map(|scope| &scope.window)),
    ] {
        if let Some(window) = window {
            parts.push(format!("{name} {:.1}% used", window.used_percent));
        }
    }
    parts.join(" | ")
}

/// Bind saved observations to the reporting session in the selected profile.
/// Empty, stale and fully reset captures invalidate previous offline quota data.
#[must_use]
pub fn fingerprint() -> Option<String> {
    let location = capture_location().ok()?;
    let capture = read_capture(&location).ok()?;
    current(&capture, Utc::now()).ok()?;
    Some(captured_scope(&capture))
}

pub(super) fn fetch(ctx: &FetchContext) -> Result<UsageSnapshot> {
    fetch_with_scope(ctx).map(|fetched| fetched.usage)
}

fn captured_scope(capture: &Capture) -> String {
    format!("statusline:{}:{}", capture.profile, capture.session)
}

pub(super) fn fetch_with_scope(ctx: &FetchContext) -> Result<ProviderFetch> {
    ctx.validate_account_token(Provider::Claude)?;
    if !without_selected_account(ctx) {
        return Err(CautError::Config(
            "Claude status line quotas belong to the reporting session and cannot be selected with a saved token account".into(),
        ));
    }
    let capture = read_capture(&capture_location()?)?;
    Ok(ProviderFetch {
        usage: current(&capture, Utc::now())?,
        credits: None,
        captured_scope: Some(captured_scope(&capture)),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::fetch_plan::{FetchKind, SourceMode};
    use serde_json::json;

    fn observed() -> DateTime<Utc> {
        "2026-12-01T12:00:00Z".parse().unwrap()
    }

    fn location(temp: &tempfile::TempDir, profile: &str) -> CaptureLocation {
        let profile = hex::encode(Sha256::digest(profile.as_bytes()));
        CaptureLocation {
            path: temp.path().join(format!("{profile}.json")),
            profile,
        }
    }

    fn frame(session: &str, used: f64, now: DateTime<Utc>) -> Value {
        json!({
            "session_id": session,
            "rate_limits": {
                "five_hour": {
                    "used_percentage": used,
                    "resets_at": (now + TimeDelta::hours(2)).timestamp()
                }
            }
        })
    }

    #[test]
    fn captures_only_documented_quota_fields_without_inferring_an_account() {
        let temp = tempfile::tempdir().unwrap();
        let location = location(&temp, "profile");
        let now = observed();
        let mut frame = frame("private-session-id", 25.5, now);
        frame["rate_limits"]["seven_day"] = json!({
            "used_percentage": 40.0,
            "resets_at": (now + TimeDelta::days(3)).timestamp()
        });
        frame["rate_limits"]["spend_limit"] = json!({
            "used_percentage": 125.0,
            "resets_at": (now + TimeDelta::days(10)).timestamp(),
            "used_usd": 999.0,
            "limit_usd": 1000.0,
            "period": "monthly"
        });
        frame["transcript_path"] = json!("/private/transcript.jsonl");
        frame["session_name"] = json!("private-title");
        frame["workspace"] = json!({"current_dir": "/private/project"});
        frame["account_email"] = json!("private@example.test");
        frame["context_window"] = json!({"used_percentage": 99.0});
        frame["cost"] = json!({"total_cost_usd": 999.0});

        let captured = capture(frame.to_string().as_bytes(), &location, now).unwrap();
        let snapshot = current(&captured, now).unwrap();
        assert_eq!(snapshot.primary.as_ref().unwrap().used_percent, 25.5);
        assert_eq!(snapshot.primary.as_ref().unwrap().window_minutes, Some(300));
        assert_eq!(snapshot.secondary.as_ref().unwrap().used_percent, 40.0);
        assert_eq!(
            snapshot.secondary.as_ref().unwrap().window_minutes,
            Some(10_080)
        );
        assert_eq!(snapshot.scoped.len(), 1);
        assert_eq!(snapshot.scoped[0].kind.as_deref(), Some("spend_limit"));
        assert_eq!(snapshot.scoped[0].window.used_percent, 125.0);
        assert_eq!(snapshot.updated_at, now);
        assert!(snapshot.identity.is_none());
        assert!(snapshot.provider_cost.is_none());
        assert_eq!(
            snapshot.balances,
            [] as [crate::core::models::CreditBalance; 0]
        );
        assert_eq!(
            display(&captured, now),
            "5h 25.5% used | 7d 40.0% used | Spend 125.0% used"
        );
        let saved = std::fs::read_to_string(&location.path).unwrap();
        for excluded in [
            "private", "usedUsd", "limitUsd", "monthly", "context", "cost",
        ] {
            assert!(
                !saved.contains(excluded),
                "unexpected captured field: {excluded}"
            );
        }
        assert_eq!(read_capture(&location).unwrap().session, captured.session);
        assert_eq!(captured.session.len(), 64);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = std::fs::metadata(&location.path)
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
    }

    #[test]
    fn ignores_unknown_invalid_and_expired_quota_windows() {
        let now = observed();
        let reset = (now + TimeDelta::hours(2)).timestamp();
        for invalid in [
            json!({"used_percentage": -1.0, "resets_at": reset}),
            json!({"used_percentage": 100.1, "resets_at": reset}),
            json!({"used_percentage": "25", "resets_at": reset}),
            json!({"used_percentage": 25.0}),
            json!({"used_percentage": 25.0, "resets_at": "tomorrow"}),
            json!({"used_percentage": 25.0, "resets_at": i64::MAX}),
            json!({"used_percentage": 25.0, "resets_at": now.timestamp()}),
            json!({"used_percentage": 25.0, "resets_at": now.timestamp() - 1}),
            Value::Null,
        ] {
            assert!(parse_window(&invalid, now, true).is_none());
        }
        for used in [0.0, 100.0] {
            assert!(
                parse_window(
                    &json!({"used_percentage": used, "resets_at": reset}),
                    now,
                    true
                )
                .is_some()
            );
        }
        assert!(!valid_percentage(f64::NAN, false));
        assert!(!valid_percentage(f64::INFINITY, false));

        let temp = tempfile::tempdir().unwrap();
        let location = location(&temp, "profile");
        let frame = json!({
            "session_id": "session",
            "context_window": {"used_percentage": 90.0},
            "cost": {"total_cost_usd": 12.0},
            "rate_limits": {"unknown_window": {"used_percentage": 30.0}}
        });
        let captured = capture(frame.to_string().as_bytes(), &location, now).unwrap();
        assert!(current(&captured, now).is_err());
        assert_eq!(display(&captured, now), "");
    }

    #[test]
    fn repeated_frames_and_window_expiry_do_not_refresh_old_observations() {
        let temp = tempfile::tempdir().unwrap();
        let location = location(&temp, "profile");
        let now = observed();
        let mut frame = frame("session", 25.5, now);
        frame["rate_limits"]["five_hour"]["resets_at"] =
            json!((now + TimeDelta::minutes(5)).timestamp());
        frame["rate_limits"]["seven_day"] = json!({
            "used_percentage": 40.0,
            "resets_at": (now + TimeDelta::days(3)).timestamp()
        });
        let first = capture(frame.to_string().as_bytes(), &location, now).unwrap();
        let repeated = capture(
            frame.to_string().as_bytes(),
            &location,
            now + TimeDelta::minutes(2),
        )
        .unwrap();
        assert_eq!(repeated.observed_at, first.observed_at);
        let after_reset = capture(
            frame.to_string().as_bytes(),
            &location,
            now + TimeDelta::minutes(5),
        )
        .unwrap();
        assert_eq!(after_reset.observed_at, now);
        let snapshot = current(&after_reset, now + TimeDelta::minutes(5)).unwrap();
        assert!(snapshot.primary.is_none());
        assert!(snapshot.secondary.is_some());
        assert_eq!(snapshot.updated_at, now);
        assert!(current(&after_reset, now - TimeDelta::seconds(1)).is_err());
        assert!(current(&after_reset, now + TimeDelta::hours(1)).is_err());

        frame["rate_limits"]["seven_day"]["used_percentage"] = json!(41.0);
        let fresh_time = now + TimeDelta::hours(1);
        let fresh = capture(frame.to_string().as_bytes(), &location, fresh_time).unwrap();
        assert_eq!(fresh.observed_at, fresh_time);
        assert!(current(&fresh, fresh_time).is_ok());
    }

    #[test]
    fn session_changes_and_empty_frames_replace_the_previous_capture() {
        let temp = tempfile::tempdir().unwrap();
        let location = location(&temp, "profile");
        let now = observed();
        let first = capture(
            frame("one", 25.5, now).to_string().as_bytes(),
            &location,
            now,
        )
        .unwrap();
        let next_time = now + TimeDelta::minutes(1);
        let second = capture(
            frame("two", 25.5, now).to_string().as_bytes(),
            &location,
            next_time,
        )
        .unwrap();
        assert_ne!(first.session, second.session);
        assert_eq!(second.observed_at, next_time);
        assert_eq!(second.profile, first.profile);
        let initializing = json!({"session_id": "three"});
        let empty = capture(initializing.to_string().as_bytes(), &location, next_time).unwrap();
        assert!(current(&empty, next_time).is_err());
        assert_ne!(empty.session, second.session);
        assert!(read_capture(&location).unwrap().quotas.five_hour.is_none());
    }

    #[test]
    fn profile_mismatches_and_malformed_frames_cannot_relabel_a_capture() {
        let temp = tempfile::tempdir().unwrap();
        let first = location(&temp, "one");
        let second = location(&temp, "two");
        let now = observed();
        capture(
            frame("session", 25.5, now).to_string().as_bytes(),
            &first,
            now,
        )
        .unwrap();
        let saved = std::fs::read(&first.path).unwrap();
        std::fs::write(&second.path, &saved).unwrap();
        assert!(read_capture(&second).is_err());
        for invalid in [
            br#"{"session_id":""}"#.as_slice(),
            br#"{"session_id":"\u001b[31m"}"#.as_slice(),
            br#"{"private":"private-secret"}"#.as_slice(),
            br#"{"session_id":"private-secret","#.as_slice(),
        ] {
            let error = capture(invalid, &first, now).unwrap_err().to_string();
            assert!(!error.contains("private-secret"));
            assert_eq!(std::fs::read(&first.path).unwrap(), saved);
        }
        let too_large = vec![b' '; 1_048_577];
        assert!(capture(too_large.as_slice(), &first, now).is_err());
        assert_eq!(std::fs::read(&first.path).unwrap(), saved);
    }

    #[test]
    fn local_capture_requires_explicit_mode_without_changing_local_probes() {
        let claude = super::super::fetch_plan();
        assert!(
            claude
                .for_mode(SourceMode::Auto)
                .iter()
                .all(|strategy| strategy.kind != FetchKind::LocalCapture)
        );
        let local = claude.for_mode(SourceMode::Local);
        assert_eq!(local.len(), 1);
        assert_eq!(local[0].id, STRATEGY);
        assert_eq!(local[0].kind.source_label(), "local");
        for mode in [SourceMode::Auto, SourceMode::Local] {
            let antigravity = crate::providers::antigravity::fetch_plan();
            assert_eq!(antigravity.for_mode(mode).len(), 1);
            assert_eq!(antigravity.for_mode(mode)[0].kind, FetchKind::LocalProbe);
        }
        for ctx in [
            FetchContext::with_account("work", "sk-ant-oat01-token"),
            FetchContext::with_account("work", "sk-ant-sid01-cookie"),
            FetchContext::with_account("work", "  "),
            FetchContext {
                account_id: Some("saved-account".into()),
                ..FetchContext::default()
            },
        ] {
            assert!(!is_available(&ctx));
            assert!(fetch(&ctx).is_err());
        }
    }
}
