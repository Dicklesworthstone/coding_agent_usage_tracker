//! Best-effort webhook delivery for headless monitoring. Detection and its
//! durable history remain independent of remote delivery acknowledgements.

use std::fmt;
use std::net::IpAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use chrono::{DateTime, Utc};
use reqwest::{Client, Url};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;

use super::{AlertCondition, QuietHoursConfig, QuotaAlert, QuotaAlertConfig, schedule};
use crate::core::budget_alerts::BudgetAlert;
use crate::error::{CautError, Result};

const QUEUE_CAPACITY: usize = 64;
const MAX_PAYLOAD_BYTES: usize = 64 * 1024;
const MAX_QUEUE_AGE: Duration = Duration::from_secs(5 * 60);
const DELIVERY_BUDGET: Duration = Duration::from_secs(30);
const MAX_ATTEMPTS: u8 = 3;

/// One explicitly configured destination. URLs often contain credentials and
/// are redacted from Debug, diagnostics, and HTTP error messages.
#[derive(Clone, Serialize, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct WebhookConfig {
    pub url: String,
    pub format: WebhookFormat,
    pub events: Vec<WebhookEvent>,
}

impl Default for WebhookConfig {
    fn default() -> Self {
        Self {
            url: String::new(),
            format: WebhookFormat::Generic,
            events: vec![
                WebhookEvent::Threshold,
                WebhookEvent::Forecast,
                WebhookEvent::BudgetThreshold,
                WebhookEvent::BudgetUnknown,
            ],
        }
    }
}

impl fmt::Debug for WebhookConfig {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("WebhookConfig")
            .field("url", &"[redacted]")
            .field("format", &self.format)
            .field("events", &self.events)
            .finish()
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum WebhookFormat {
    #[default]
    Generic,
    Slack,
    Discord,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum WebhookEvent {
    #[serde(rename = "usage.threshold")]
    Threshold,
    #[serde(rename = "usage.forecast")]
    Forecast,
    #[serde(rename = "budget.threshold")]
    BudgetThreshold,
    #[serde(rename = "budget.unknown")]
    BudgetUnknown,
}

impl WebhookEvent {
    const fn for_alert(alert: &QuotaAlert) -> Self {
        match alert.condition {
            AlertCondition::Threshold { .. } => Self::Threshold,
            AlertCondition::Forecast { .. } => Self::Forecast,
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Threshold => "usage.threshold",
            Self::Forecast => "usage.forecast",
            Self::BudgetThreshold => "budget.threshold",
            Self::BudgetUnknown => "budget.unknown",
        }
    }
}

impl WebhookConfig {
    fn destination(&self) -> std::result::Result<Url, &'static str> {
        let mut url = Url::parse(&self.url).map_err(|_| "requires an absolute webhook URL")?;
        let host = url.host_str().ok_or("requires a webhook host")?;
        let loopback = host.eq_ignore_ascii_case("localhost")
            || host
                .trim_matches(['[', ']'])
                .parse::<IpAddr>()
                .is_ok_and(|address| address.is_loopback());
        if url.scheme() != "https" && !(url.scheme() == "http" && loopback) {
            return Err("requires HTTPS (HTTP is allowed only for loopback receivers)");
        }
        if !url.username().is_empty() || url.password().is_some() || url.fragment().is_some() {
            return Err("must not contain user information or a fragment");
        }
        if self.events.is_empty() {
            return Err("requires at least one event");
        }
        if self.format == WebhookFormat::Discord {
            // Discord's default wait=false may acknowledge a message that was
            // not saved. Preserve thread routing while requesting confirmation.
            let pairs: Vec<_> = url
                .query_pairs()
                .filter(|(key, _)| key != "wait")
                .map(|(key, value)| (key.into_owned(), value.into_owned()))
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(pairs)
                .append_pair("wait", "true");
        }
        Ok(url)
    }
}

pub(super) fn validate(endpoints: &[WebhookConfig]) -> Result<()> {
    if endpoints.len() > 16 {
        return Err(CautError::Config(
            "notifications.channels.webhooks supports at most 16 destinations".into(),
        ));
    }
    for (index, endpoint) in endpoints.iter().enumerate() {
        endpoint.destination().map_err(|reason| {
            CautError::Config(format!(
                "notifications.channels.webhooks[{}] {reason}",
                index + 1
            ))
        })?;
    }
    Ok(())
}

struct Delivery {
    body: Vec<u8>,
    event_id: String,
    queued_at: Instant,
    bypass_quiet_hours: bool,
}

fn severity(alert: &QuotaAlert, config: &QuotaAlertConfig) -> &'static str {
    let critical = match alert.condition {
        AlertCondition::Threshold { percent } => Some(&percent) == config.thresholds_percent.last(),
        AlertCondition::Forecast { within_minutes, .. } => {
            within_minutes <= config.forecast.critical_minutes
        }
    };
    if critical { "critical" } else { "warning" }
}

fn message(alert: &QuotaAlert, deferred_at: Option<DateTime<Utc>>) -> String {
    bounded_message(&schedule::message(&alert.message(), deferred_at))
}

fn bounded_message(message: &str) -> String {
    let mut output = String::new();
    for character in message.chars() {
        if output.len() + character.len_utf8() > 1800 {
            output.push('…');
            break;
        }
        output.push(character);
    }
    output
}

fn prepare(
    alert: &QuotaAlert,
    config: &QuotaAlertConfig,
    format: WebhookFormat,
    now: DateTime<Utc>,
    deferred: bool,
) -> Option<Delivery> {
    // The private scope contributes only to an opaque identifier. It is never
    // included in the public alert document (QuotaAlert skips scope_key).
    let identity = serde_json::to_vec(&(now, &alert.scope_key, alert)).ok()?;
    let event_id = hex::encode(Sha256::digest(identity));
    let message = message(alert, deferred.then_some(now));
    let value = match format {
        WebhookFormat::Generic => serde_json::json!({
            "schemaVersion": "caut.v1",
            "eventId": &event_id,
            "event": WebhookEvent::for_alert(alert).name(),
            "timestamp": now,
            "severity": severity(alert, config),
            "provider": alert.provider,
            "account": alert.account,
            "message": message,
            "data": alert,
        }),
        // Plain-text blocks prevent account labels from becoming Slack markup
        // or mentions. Slack derives accessible fallback text from these blocks.
        WebhookFormat::Slack => serde_json::json!({
            "blocks": [{"type": "section", "text": {
                "type": "plain_text", "text": message, "emoji": false
            }}],
            "unfurl_links": false,
            "unfurl_media": false,
        }),
        WebhookFormat::Discord => serde_json::json!({
            "content": message,
            "allowed_mentions": {"parse": []},
        }),
    };
    let body = serde_json::to_vec(&value).ok()?;
    (body.len() <= MAX_PAYLOAD_BYTES).then_some(Delivery {
        body,
        event_id,
        queued_at: Instant::now(),
        bypass_quiet_hours: schedule::urgent(alert, config),
    })
}

fn prepare_budget(
    alert: &BudgetAlert,
    format: WebhookFormat,
    now: DateTime<Utc>,
    deferred: bool,
) -> Option<Delivery> {
    let message = bounded_message(&schedule::message(
        &alert.message(),
        deferred.then_some(now),
    ));
    let value = match format {
        WebhookFormat::Generic => serde_json::json!({
            "schemaVersion": "caut.v1",
            "eventId": &alert.event_id,
            "event": alert.event_name(),
            "timestamp": now,
            "severity": if alert.is_critical() { "critical" } else { "warning" },
            "provider": alert.provider,
            "account": alert.account,
            "message": message,
            "data": alert,
        }),
        WebhookFormat::Slack => serde_json::json!({
            "blocks": [{"type": "section", "text": {
                "type": "plain_text", "text": message, "emoji": false
            }}],
            "unfurl_links": false,
            "unfurl_media": false,
        }),
        WebhookFormat::Discord => serde_json::json!({
            "content": message,
            "allowed_mentions": {"parse": []},
        }),
    };
    let body = serde_json::to_vec(&value).ok()?;
    (body.len() <= MAX_PAYLOAD_BYTES).then_some(Delivery {
        body,
        event_id: alert.event_id.clone(),
        queued_at: Instant::now(),
        bypass_quiet_hours: alert.is_critical(),
    })
}

#[derive(Default)]
enum ReadyAt {
    #[default]
    Now,
    After(Instant),
    Suspended,
}

impl ReadyAt {
    fn defer(&mut self, delay: Duration) {
        *self = Instant::now()
            .checked_add(delay)
            .map_or(Self::Suspended, Self::After);
    }

    fn within(&self, deadline: Instant) -> bool {
        match self {
            Self::Now => true,
            Self::After(at) => *at <= deadline,
            Self::Suspended => false,
        }
    }

    async fn wait(&self) {
        match self {
            Self::Now => {}
            Self::After(at) => tokio::time::sleep_until(*at).await,
            Self::Suspended => std::future::pending().await,
        }
    }
}

fn retry_after(headers: &reqwest::header::HeaderMap, now: DateTime<Utc>) -> Option<Duration> {
    let value = headers.get(reqwest::header::RETRY_AFTER)?.to_str().ok()?;
    if let Ok(seconds) = value.trim().parse::<u64>() {
        return Some(Duration::from_secs(seconds));
    }
    if let Ok(seconds) = value.trim().parse::<f64>() {
        return Duration::try_from_secs_f64(seconds).ok();
    }
    let at = DateTime::parse_from_rfc2822(value)
        .ok()?
        .with_timezone(&Utc);
    Some((at - now).to_std().unwrap_or(Duration::ZERO))
}

#[derive(Debug, PartialEq, Eq)]
enum Outcome {
    Delivered,
    Rejected(u16),
    Exhausted(Option<u16>),
    Deferred,
    Suppressed,
}

async fn deliver(
    client: &Client,
    url: &Url,
    item: &Delivery,
    ready: &mut ReadyAt,
    quiet_hours: &QuietHoursConfig,
) -> Outcome {
    deliver_using_clock(client, url, item, ready, quiet_hours, Utc::now).await
}

async fn deliver_using_clock(
    client: &Client,
    url: &Url,
    item: &Delivery,
    ready: &mut ReadyAt,
    quiet_hours: &QuietHoursConfig,
    clock: impl Fn() -> DateTime<Utc>,
) -> Outcome {
    let deadline = Instant::now() + DELIVERY_BUDGET;
    let mut backoff = Duration::from_millis(500);
    let mut last_status = None;
    for _ in 0..MAX_ATTEMPTS {
        if !item.bypass_quiet_hours && quiet_hours.contains(clock()) {
            return Outcome::Suppressed;
        }
        if !ready.within(deadline) {
            return Outcome::Deferred;
        }
        ready.wait().await;
        // Retries can cross the schedule boundary. The monitor owns fresh
        // revalidation, so discard these best-effort attempts instead of
        // retaining a potentially obsolete warning until the next morning.
        if !item.bypass_quiet_hours && quiet_hours.contains(clock()) {
            return Outcome::Suppressed;
        }
        let response = tokio::time::timeout_at(
            deadline,
            client
                .post(url.clone())
                .header(reqwest::header::CONTENT_TYPE, "application/json")
                .header("Idempotency-Key", &item.event_id)
                .body(item.body.clone())
                .send(),
        )
        .await;
        let delay = match response {
            Ok(Ok(response)) => {
                let status = response.status();
                last_status = Some(status.as_u16());
                if status.is_success() {
                    return Outcome::Delivered;
                }
                if status.as_u16() != 429 && status.as_u16() != 408 && !status.is_server_error() {
                    return Outcome::Rejected(status.as_u16());
                }
                retry_after(response.headers(), Utc::now()).unwrap_or(backoff)
            }
            Ok(Err(_)) => {
                // reqwest errors may include a secret URL. Only outcome classes
                // and numeric status codes are logged by the worker.
                last_status = None;
                backoff
            }
            Err(_) => return Outcome::Exhausted(last_status),
        };
        // The endpoint retains the cooldown even after the final failed
        // attempt, so the next queued alert cannot bypass Retry-After.
        ready.defer(delay);
        backoff = backoff.saturating_mul(2);
    }
    Outcome::Exhausted(last_status)
}

struct Endpoint {
    number: usize,
    format: WebhookFormat,
    events: Vec<WebhookEvent>,
    sender: mpsc::Sender<Delivery>,
    saturated: AtomicBool,
}

/// Each endpoint has a bounded queue and an independent worker. No network work
/// or retry delay runs in the monitor's synchronous observation path.
pub(super) struct WebhookDelivery {
    endpoints: Vec<Endpoint>,
    tasks: Vec<JoinHandle<()>>,
}

impl WebhookDelivery {
    pub(super) fn start(config: &QuotaAlertConfig) -> Option<Self> {
        if !config.enabled || config.channels.webhooks.is_empty() {
            return None;
        }
        let Ok(client) = Client::builder()
            .user_agent(concat!("caut/", env!("CARGO_PKG_VERSION")))
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(3))
            .timeout(Duration::from_secs(8))
            .build()
        else {
            tracing::warn!("Cannot initialize quota webhook delivery");
            return None;
        };
        Some(Self::with_client(config, &client))
    }

    fn with_client(config: &QuotaAlertConfig, client: &Client) -> Self {
        let mut endpoints = Vec::new();
        let mut tasks = Vec::new();
        for (index, endpoint) in config.channels.webhooks.iter().enumerate() {
            let number = index + 1;
            let url = match endpoint.destination() {
                Ok(url) => url,
                Err(reason) => {
                    tracing::warn!(endpoint = number, reason, "Quota webhook disabled");
                    continue;
                }
            };
            let (sender, mut receiver) = mpsc::channel::<Delivery>(QUEUE_CAPACITY);
            let client = client.clone();
            let quiet_hours = config.quiet_hours.clone();
            tasks.push(tokio::spawn(async move {
                let mut ready = ReadyAt::default();
                let mut failed = false;
                while let Some(item) = receiver.recv().await {
                    if !item.bypass_quiet_hours && quiet_hours.contains(Utc::now()) {
                        continue;
                    }
                    ready.wait().await;
                    if item.queued_at.elapsed() > MAX_QUEUE_AGE {
                        if !failed {
                            tracing::warn!(
                                endpoint = number,
                                "Quota webhook alert expired in the delivery queue"
                            );
                        }
                        failed = true;
                        continue;
                    }
                    let outcome = deliver(&client, &url, &item, &mut ready, &quiet_hours).await;
                    if outcome == Outcome::Delivered {
                        tracing::debug!(endpoint = number, "Quota webhook delivered");
                        failed = false;
                    } else if outcome != Outcome::Suppressed {
                        if !failed {
                            tracing::warn!(
                                endpoint = number,
                                ?outcome,
                                "Quota webhook delivery failed"
                            );
                        }
                        failed = true;
                    }
                }
            }));
            endpoints.push(Endpoint {
                number,
                format: endpoint.format,
                events: endpoint.events.clone(),
                sender,
                saturated: AtomicBool::new(false),
            });
        }
        Self { endpoints, tasks }
    }

    pub(super) fn submit(
        &self,
        alerts: &[QuotaAlert],
        config: &QuotaAlertConfig,
        now: DateTime<Utc>,
        deferred: bool,
    ) {
        for endpoint in &self.endpoints {
            for alert in alerts {
                if !endpoint.events.contains(&WebhookEvent::for_alert(alert)) {
                    continue;
                }
                let Some(item) = prepare(alert, config, endpoint.format, now, deferred) else {
                    tracing::warn!(
                        endpoint = endpoint.number,
                        "Quota webhook alert exceeds the payload limit or cannot be encoded"
                    );
                    continue;
                };
                if endpoint.sender.try_send(item).is_ok() {
                    endpoint.saturated.store(false, Ordering::Relaxed);
                } else if !endpoint.saturated.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        endpoint = endpoint.number,
                        "Quota webhook queue unavailable; remote alert dropped"
                    );
                }
            }
        }
    }

    pub(super) fn submit_budgets(
        &self,
        alerts: &[BudgetAlert],
        now: DateTime<Utc>,
        deferred: bool,
    ) {
        for endpoint in &self.endpoints {
            for alert in alerts {
                if !endpoint
                    .events
                    .iter()
                    .any(|event| event.name() == alert.event_name())
                {
                    continue;
                }
                let Some(item) = prepare_budget(alert, endpoint.format, now, deferred) else {
                    tracing::warn!(
                        endpoint = endpoint.number,
                        "Budget webhook alert exceeds the payload limit or cannot be encoded"
                    );
                    continue;
                };
                if endpoint.sender.try_send(item).is_ok() {
                    endpoint.saturated.store(false, Ordering::Relaxed);
                } else if !endpoint.saturated.swap(true, Ordering::Relaxed) {
                    tracing::warn!(
                        endpoint = endpoint.number,
                        "Budget webhook queue unavailable; remote alert dropped"
                    );
                }
            }
        }
    }
}

impl Drop for WebhookDelivery {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::AtomicUsize;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, Request, Respond, ResponseTemplate};

    use super::*;
    use crate::core::budget_alerts::{
        BudgetAlertDetails, BudgetAlertHealth, BudgetAlertPeriod, BudgetQuotaEvidence,
        QuotaBudgetAlert,
    };
    use crate::core::models::{ProviderPayload, RateWindow, UsageSnapshot};
    use crate::core::quota_alerts::{NotificationChannels, QuotaAlerts};

    fn alert() -> QuotaAlert {
        QuotaAlert {
            provider: "claude".into(),
            source: "oauth".into(),
            account: Some("work".into()),
            quota: "primary".into(),
            observed_at: Utc::now(),
            used_percent: 90.0,
            resets_at: None,
            condition: AlertCondition::Threshold { percent: 85 },
            scope_key: "private-scope".into(),
        }
    }

    fn client() -> Client {
        Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(2))
            .build()
            .unwrap()
    }

    fn delivery_report(now: DateTime<Utc>) -> crate::core::budget_status::BudgetReport {
        crate::core::budget_status::BudgetReport {
            schema_version: "caut.v1",
            command: "budget",
            generated_at: now,
            config_path: String::new(),
            configuration_present: true,
            settings: crate::core::budget_status::BudgetSettings::default(),
            health: crate::core::budget_status::BudgetHealth::Exceeded,
            providers: Vec::new(),
            aggregate: None,
            note: "",
        }
    }

    fn budget_alert() -> BudgetAlert {
        let now = Utc::now();
        BudgetAlert {
            event_id: "a".repeat(64),
            provider: Some("claude".into()),
            providers: Vec::new(),
            account: Some("work".into()),
            health: BudgetAlertHealth::Exceeded,
            details: BudgetAlertDetails::Quota(QuotaBudgetAlert {
                period: BudgetAlertPeriod::Daily,
                limit_percent: 80.0,
                observed_used_percent: Some(90.0),
                observed_at: Some(now),
                resets_at: Some(now + chrono::Duration::days(1)),
                window_minutes: 1440,
                window: Some("primary".into()),
                scope: None,
                evidence: BudgetQuotaEvidence::Current,
                reached_threshold_percent: Some(100),
            }),
        }
    }

    fn config(url: String) -> QuotaAlertConfig {
        QuotaAlertConfig {
            enabled: true,
            channels: NotificationChannels {
                desktop: false,
                webhooks: vec![WebhookConfig {
                    url,
                    ..WebhookConfig::default()
                }],
            },
            ..QuotaAlertConfig::default()
        }
    }

    #[test]
    fn configuration_is_opt_in_validated_and_redacted() {
        assert!(WebhookDelivery::start(&QuotaAlertConfig::default()).is_none());
        let valid: QuotaAlertConfig = toml::from_str(
            "enabled = true\n[[channels.webhooks]]\nurl = 'https://example.com/secret?token=private'\nformat = 'slack'\nevents = ['usage.threshold']",
        )
        .unwrap();
        assert!(valid.validate().is_ok());
        let debug = format!("{valid:?}");
        assert!(!debug.contains("example.com"));
        assert!(!debug.contains("secret"));
        assert!(!debug.contains("private"));
        for url in [
            "not-a-url",
            "file:///private",
            "http://example.com/secret",
            "https://user:secret@example.com/",
            "https://example.com/#secret",
        ] {
            let invalid = config(url.into());
            let message = invalid.validate().unwrap_err().to_string();
            assert!(!message.contains(url));
            assert!(!message.contains("secret"));
        }
        for url in [
            "http://127.0.0.1:8000/",
            "http://[::1]:8000/",
            "https://example.com/",
        ] {
            assert!(config(url.into()).validate().is_ok());
        }
        let mut empty = config("https://example.com/".into());
        empty.channels.webhooks[0].events.clear();
        assert!(empty.validate().is_err());
    }

    #[test]
    fn formats_bound_text_and_never_export_private_scope_or_trigger_mentions() {
        let mut alert = alert();
        alert.account = Some(format!("<!everyone> @everyone {}", "模型".repeat(1000)));
        let config = QuotaAlertConfig::default();
        let now = Utc::now();
        let generic = prepare(&alert, &config, WebhookFormat::Generic, now, false).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&generic.body).unwrap();
        assert_eq!(json["event"], "usage.threshold");
        assert_eq!(json["data"]["condition"]["percent"], 85);
        assert_eq!(json["eventId"], generic.event_id);
        assert_eq!(generic.event_id.len(), 64);
        assert!(
            !String::from_utf8(generic.body)
                .unwrap()
                .contains("private-scope")
        );

        let slack = prepare(&alert, &config, WebhookFormat::Slack, now, false).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&slack.body).unwrap();
        assert_eq!(json["blocks"][0]["text"]["type"], "plain_text");
        assert!(json.get("text").is_none());
        let discord = prepare(&alert, &config, WebhookFormat::Discord, now, false).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&discord.body).unwrap();
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
        assert!(json["content"].as_str().unwrap().len() < 2000);

        alert.account = Some("x".repeat(MAX_PAYLOAD_BYTES));
        assert!(prepare(&alert, &config, WebhookFormat::Generic, now, false).is_none());
        let endpoint = WebhookConfig {
            url: "https://discord.com/api/webhooks/id/secret?thread_id=123&wait=false".into(),
            format: WebhookFormat::Discord,
            ..WebhookConfig::default()
        };
        let url = endpoint.destination().unwrap();
        let pairs: Vec<_> = url.query_pairs().collect();
        assert_eq!(pairs.len(), 2);
        assert!(
            pairs
                .iter()
                .any(|(key, value)| key == "thread_id" && value == "123")
        );
        assert!(
            pairs
                .iter()
                .any(|(key, value)| key == "wait" && value == "true")
        );
    }

    #[test]
    fn budget_formats_preserve_durable_identity_and_keep_untrusted_labels_plain() {
        let mut alert = budget_alert();
        alert.account = Some(format!("<!everyone> @everyone {}", "模型".repeat(1000)));
        let now = Utc::now();
        let generic = prepare_budget(&alert, WebhookFormat::Generic, now, false).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&generic.body).unwrap();
        assert_eq!(generic.event_id, alert.event_id);
        assert_eq!(json["eventId"], alert.event_id);
        assert_eq!(json["data"]["eventId"], alert.event_id);
        assert_eq!(json["event"], "budget.threshold");
        assert_eq!(json["severity"], "critical");
        assert_eq!(json["data"]["details"]["kind"], "quota");
        assert!(json["message"].as_str().unwrap().len() <= 1803);
        let slack = prepare_budget(&alert, WebhookFormat::Slack, now, false).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&slack.body).unwrap();
        assert_eq!(json["blocks"][0]["text"]["type"], "plain_text");
        assert!(json.get("text").is_none());
        let discord = prepare_budget(&alert, WebhookFormat::Discord, now, false).unwrap();
        let json: serde_json::Value = serde_json::from_slice(&discord.body).unwrap();
        assert_eq!(json["allowed_mentions"]["parse"], serde_json::json!([]));
        assert!(json["content"].as_str().unwrap().len() < 2000);
        alert.account = Some("x".repeat(MAX_PAYLOAD_BYTES));
        assert!(prepare_budget(&alert, WebhookFormat::Generic, now, false).is_none());
    }

    #[test]
    fn deferred_webhook_formats_show_original_time_without_rewriting_events() {
        let detected = "2026-12-07T13:30:00Z".parse().unwrap();
        let quota = alert();
        let budget = budget_alert();
        let config = QuotaAlertConfig::default();
        for format in [
            WebhookFormat::Generic,
            WebhookFormat::Slack,
            WebhookFormat::Discord,
        ] {
            let immediate = prepare(&quota, &config, format, detected, false).unwrap();
            let deferred = prepare(&quota, &config, format, detected, true).unwrap();
            assert_eq!(immediate.event_id, deferred.event_id);
            assert!(
                String::from_utf8_lossy(&deferred.body)
                    .contains("Deferred from 2026-12-07 13:30 UTC:")
            );
            assert!(!String::from_utf8_lossy(&immediate.body).contains("Deferred from"));
            let immediate_budget = prepare_budget(&budget, format, detected, false).unwrap();
            let deferred_budget = prepare_budget(&budget, format, detected, true).unwrap();
            assert_eq!(immediate_budget.event_id, deferred_budget.event_id);
            assert!(
                String::from_utf8_lossy(&deferred_budget.body)
                    .contains("Deferred from 2026-12-07 13:30 UTC:")
            );
            if format == WebhookFormat::Generic {
                let quota_json: serde_json::Value = serde_json::from_slice(&deferred.body).unwrap();
                let budget_json: serde_json::Value =
                    serde_json::from_slice(&deferred_budget.body).unwrap();
                assert_eq!(quota_json["data"], serde_json::to_value(&quota).unwrap());
                assert_eq!(budget_json["data"], serde_json::to_value(&budget).unwrap());
                assert_eq!(budget_json["timestamp"], serde_json::json!(detected));
            }
        }
    }

    #[tokio::test]
    async fn budget_event_filters_exclude_usage_and_unselected_budget_conditions() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/budget"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = config(format!("{}/budget", server.uri()));
        config.channels.webhooks[0].events = vec![WebhookEvent::BudgetUnknown];
        let delivery = WebhookDelivery::with_client(&config, &client());
        delivery.submit(&[alert()], &config, Utc::now(), false);
        let exceeded = budget_alert();
        let mut unknown = exceeded.clone();
        unknown.event_id = "b".repeat(64);
        unknown.health = BudgetAlertHealth::Unknown;
        if let BudgetAlertDetails::Quota(quota) = &mut unknown.details {
            quota.evidence = BudgetQuotaEvidence::Stale;
        }
        delivery.submit_budgets(&[exceeded, unknown.clone()], Utc::now(), false);
        tokio::time::timeout(Duration::from_secs(3), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(delivery);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let json: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(json["event"], "budget.unknown");
        assert_eq!(json["severity"], "warning");
        assert_eq!(json["data"]["health"], "unknown");
        assert_eq!(
            requests[0].headers["Idempotency-Key"].to_str().unwrap(),
            unknown.event_id
        );
    }

    #[test]
    fn retry_after_accepts_seconds_fractional_seconds_and_http_dates() {
        let now = Utc::now();
        let mut headers = reqwest::header::HeaderMap::new();
        headers.insert("retry-after", "2".parse().unwrap());
        assert_eq!(retry_after(&headers, now), Some(Duration::from_secs(2)));
        headers.insert("retry-after", "1.5".parse().unwrap());
        assert_eq!(
            retry_after(&headers, now),
            Some(Duration::from_millis(1500))
        );
        let future = now + chrono::Duration::minutes(2);
        headers.insert("retry-after", future.to_rfc2822().parse().unwrap());
        let parsed = retry_after(&headers, now).unwrap();
        assert!(parsed >= Duration::from_secs(119) && parsed <= Duration::from_secs(120));
        headers.insert("retry-after", "-1".parse().unwrap());
        assert_eq!(retry_after(&headers, now), None);
        headers.insert("retry-after", "nonsense".parse().unwrap());
        assert_eq!(retry_after(&headers, now), None);
    }

    struct FailOnce(Arc<AtomicUsize>);

    impl Respond for FailOnce {
        fn respond(&self, _: &Request) -> ResponseTemplate {
            if self.0.fetch_add(1, Ordering::SeqCst) == 0 {
                ResponseTemplate::new(503)
            } else {
                ResponseTemplate::new(204)
            }
        }
    }

    #[tokio::test]
    async fn transient_retry_reuses_the_same_body_and_idempotency_key() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/alerts"))
            .respond_with(FailOnce(Arc::new(AtomicUsize::new(0))))
            .expect(2)
            .mount(&server)
            .await;
        let item = prepare(
            &alert(),
            &QuotaAlertConfig::default(),
            WebhookFormat::Generic,
            Utc::now(),
            false,
        )
        .unwrap();
        let url = Url::parse(&format!("{}/alerts", server.uri())).unwrap();
        assert_eq!(
            deliver(
                &client(),
                &url,
                &item,
                &mut ReadyAt::default(),
                &QuietHoursConfig::default(),
            )
            .await,
            Outcome::Delivered
        );
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].body, requests[1].body);
        assert_eq!(
            requests[0].headers.get("idempotency-key"),
            requests[1].headers.get("idempotency-key")
        );
        assert_eq!(
            requests[0].headers.get("idempotency-key").unwrap(),
            item.event_id.as_str()
        );
    }

    #[tokio::test]
    async fn webhook_worker_stops_nonurgent_attempts_when_quiet_hours_begin() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(503))
            .expect(1)
            .mount(&server)
            .await;
        let before = "2026-12-07T12:59:59Z".parse().unwrap();
        let during = "2026-12-07T13:00:00Z".parse().unwrap();
        let quiet = QuietHoursConfig {
            enabled: true,
            start: "13:00".into(),
            end: "14:00".into(),
            timezone: "UTC".into(),
        };
        let config = QuotaAlertConfig::default();
        let item = prepare(&alert(), &config, WebhookFormat::Generic, before, false).unwrap();
        assert!(!item.bypass_quiet_hours);
        let reads = std::cell::Cell::new(0);
        let clock = || {
            let count = reads.get();
            reads.set(count + 1);
            if count < 2 { before } else { during }
        };
        let url = Url::parse(&server.uri()).unwrap();
        assert_eq!(
            deliver_using_clock(
                &client(),
                &url,
                &item,
                &mut ReadyAt::default(),
                &quiet,
                clock,
            )
            .await,
            Outcome::Suppressed,
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
        // A delivery admitted before quiet hours must also be checked before
        // its very first attempt after waiting behind another endpoint job.
        assert_eq!(
            deliver_using_clock(
                &client(),
                &url,
                &item,
                &mut ReadyAt::default(),
                &quiet,
                || during,
            )
            .await,
            Outcome::Suppressed,
        );
        assert_eq!(server.received_requests().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn webhook_worker_retains_critical_and_urgent_quiet_hours_bypass() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(3)
            .mount(&server)
            .await;
        let now = "2026-12-07T13:30:00Z".parse().unwrap();
        let quiet = QuietHoursConfig {
            enabled: true,
            start: "13:00".into(),
            end: "14:00".into(),
            timezone: "UTC".into(),
        };
        let config = QuotaAlertConfig::default();
        let mut critical = alert();
        critical.used_percent = 99.0;
        critical.condition = AlertCondition::Threshold { percent: 95 };
        let mut urgent = alert();
        urgent.condition = AlertCondition::Forecast {
            within_minutes: config.forecast.urgent_minutes,
            seconds: 60.0,
        };
        let items = [
            prepare(&critical, &config, WebhookFormat::Generic, now, false).unwrap(),
            prepare(&urgent, &config, WebhookFormat::Generic, now, false).unwrap(),
            prepare_budget(&budget_alert(), WebhookFormat::Generic, now, false).unwrap(),
        ];
        let url = Url::parse(&server.uri()).unwrap();
        for item in items {
            assert!(item.bypass_quiet_hours);
            assert_eq!(
                deliver_using_clock(
                    &client(),
                    &url,
                    &item,
                    &mut ReadyAt::default(),
                    &quiet,
                    || now,
                )
                .await,
                Outcome::Delivered,
            );
        }
        assert_eq!(server.received_requests().await.unwrap().len(), 3);
    }

    #[tokio::test]
    async fn permanent_errors_and_redirects_are_not_retried_or_followed() {
        let target = MockServer::start().await;
        for status in [400, 302] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(status).insert_header("Location", target.uri()))
                .expect(1)
                .mount(&server)
                .await;
            let item = prepare(
                &alert(),
                &QuotaAlertConfig::default(),
                WebhookFormat::Generic,
                Utc::now(),
                false,
            )
            .unwrap();
            assert_eq!(
                deliver(
                    &client(),
                    &Url::parse(&server.uri()).unwrap(),
                    &item,
                    &mut ReadyAt::default(),
                    &QuietHoursConfig::default(),
                )
                .await,
                Outcome::Rejected(status)
            );
        }
        assert!(target.received_requests().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn endpoint_cooldown_survives_abandoning_one_alert() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
            .expect(1)
            .mount(&server)
            .await;
        let item = prepare(
            &alert(),
            &QuotaAlertConfig::default(),
            WebhookFormat::Generic,
            Utc::now(),
            false,
        )
        .unwrap();
        let client = client();
        let url = Url::parse(&server.uri()).unwrap();
        let mut ready = ReadyAt::default();
        assert_eq!(
            deliver(
                &client,
                &url,
                &item,
                &mut ready,
                &QuietHoursConfig::default(),
            )
            .await,
            Outcome::Deferred
        );
        assert!(!ready.within(Instant::now() + Duration::from_secs(3599)));
        // A second alert cannot obtain a new retry budget to bypass the endpoint cooldown.
        assert_eq!(
            deliver(
                &client,
                &url,
                &item,
                &mut ready,
                &QuietHoursConfig::default(),
            )
            .await,
            Outcome::Deferred
        );
    }

    #[tokio::test]
    async fn observation_delivery_shares_deduplication_and_filters_events() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/alerts"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = config(format!("{}/alerts", server.uri()));
        config.channels.webhooks[0].events = vec![WebhookEvent::Threshold];
        let mut monitor = QuotaAlerts::new(config.clone());
        monitor.webhooks = Some(Arc::new(WebhookDelivery::with_client(&config, &client())));
        let now = Utc::now();
        let payload = ProviderPayload {
            provider: "claude".into(),
            account: Some("work".into()),
            source: "oauth".into(),
            observation_scope: Some("private-credential-scope".into()),
            selected_account_id: None,
            version: None,
            cache: None,
            forecasts: None,
            status: None,
            usage: UsageSnapshot {
                primary: Some(RateWindow {
                    resets_at: Some(now + chrono::Duration::hours(5)),
                    ..RateWindow::new(90.0)
                }),
                updated_at: now,
                ..UsageSnapshot::empty()
            },
            credits: None,
            antigravity_plan_info: None,
            openai_dashboard: None,
            auth_warning: None,
        };
        assert_eq!(
            monitor.observe(std::slice::from_ref(&payload), now).len(),
            1
        );
        assert!(monitor.observe(&[payload], now).is_empty());
        let mut forecast = alert();
        forecast.condition = AlertCondition::Forecast {
            within_minutes: 10,
            seconds: 300.0,
        };
        monitor
            .webhooks
            .as_ref()
            .unwrap()
            .submit(&[forecast], &config, now, false);
        tokio::time::timeout(Duration::from_secs(3), async {
            loop {
                if !server.received_requests().await.unwrap().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        drop(monitor);
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let json: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(json["event"], "usage.threshold");
        assert_eq!(json["account"], "work");
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("private-credential-scope"));
    }

    #[tokio::test]
    async fn quiet_hours_archive_warnings_then_deliver_only_revalidated_events() {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .respond_with(ResponseTemplate::new(204))
            .expect(1)
            .mount(&server)
            .await;
        let mut config = config(server.uri());
        config.cooldown_seconds = 3600;
        // End the synthetic monitoring interval at the current minute so the
        // real worker's wall-clock boundary check also permits the flush.
        let detected = Utc::now() - chrono::Duration::minutes(30);
        config.quiet_hours = super::super::QuietHoursConfig {
            enabled: true,
            start: (detected - chrono::Duration::minutes(30))
                .format("%H:%M")
                .to_string(),
            end: (detected + chrono::Duration::minutes(30))
                .format("%H:%M")
                .to_string(),
            timezone: "UTC".into(),
        };
        let directory = tempfile::tempdir().unwrap();
        let history = directory.path().join("history.sqlite");
        let mut monitor = QuotaAlerts::with_history(
            config.clone(),
            super::super::AlertOrigin::Daemon,
            crate::storage::HistoryStore::open(&history).unwrap(),
        )
        .unwrap();
        monitor.webhooks = Some(Arc::new(WebhookDelivery::with_client(&config, &client())));
        let mut payload = ProviderPayload {
            provider: "claude".into(),
            account: Some("work".into()),
            source: "oauth".into(),
            observation_scope: Some("private-credential-scope".into()),
            selected_account_id: Some("private-account-id".into()),
            version: None,
            cache: None,
            forecasts: None,
            status: None,
            usage: UsageSnapshot {
                primary: Some(RateWindow {
                    resets_at: Some(detected + chrono::Duration::hours(5)),
                    ..RateWindow::new(90.0)
                }),
                updated_at: detected,
                ..UsageSnapshot::empty()
            },
            credits: None,
            antigravity_plan_info: None,
            openai_dashboard: None,
            auth_warning: None,
        };
        let alerts = monitor.observe(std::slice::from_ref(&payload), detected);
        assert_eq!(
            alerts.len(),
            1,
            "terminal reporting must retain the warning"
        );
        let saved = crate::storage::HistoryStore::open(&history)
            .unwrap()
            .alert_history()
            .list(&crate::storage::alerts::AlertFilter::default())
            .unwrap();
        assert_eq!(
            saved.len(),
            1,
            "quiet hours must preserve durable detections"
        );
        assert!(server.received_requests().await.unwrap().is_empty());

        let released = detected + chrono::Duration::minutes(30);
        payload.usage.updated_at = released;
        payload.usage.primary.as_mut().unwrap().used_percent = 91.0;
        assert!(
            monitor.observe(&[payload], released).is_empty(),
            "the detector is still in cooldown"
        );
        tokio::time::timeout(Duration::from_secs(3), async {
            while server.received_requests().await.unwrap().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .unwrap();
        let requests = server.received_requests().await.unwrap();
        assert_eq!(requests.len(), 1);
        let delivered: serde_json::Value = serde_json::from_slice(&requests[0].body).unwrap();
        assert_eq!(delivered["timestamp"], serde_json::json!(detected));
        assert_eq!(delivered["data"], serde_json::to_value(&alerts[0]).unwrap());
        assert!(!String::from_utf8_lossy(&requests[0].body).contains("private-"));
        let saved = crate::storage::HistoryStore::open(&history)
            .unwrap()
            .alert_history()
            .list(&crate::storage::alerts::AlertFilter::default())
            .unwrap();
        assert_eq!(
            saved.len(),
            1,
            "delivery must not manufacture another detection"
        );
    }

    #[tokio::test]
    async fn quota_and_budget_alerts_share_endpoint_cooldowns_and_worker_lifetime() {
        for budget_first in [false, true] {
            let server = MockServer::start().await;
            Mock::given(method("POST"))
                .respond_with(ResponseTemplate::new(429).insert_header("Retry-After", "3600"))
                .expect(1)
                .mount(&server)
                .await;
            let config = config(server.uri());
            let mut monitor = QuotaAlerts::new(config.clone());
            monitor.webhooks = Some(Arc::new(WebhookDelivery::with_client(&config, &client())));
            let budgets = monitor.budget_delivery();
            let worker = monitor.webhooks.as_ref().unwrap().tasks[0].abort_handle();
            let quota = alert();
            let budget = budget_alert();
            let now = Utc::now();
            if budget_first {
                budgets.submit(std::slice::from_ref(&budget), &delivery_report(now));
            } else {
                monitor.webhooks.as_ref().unwrap().submit(
                    std::slice::from_ref(&quota),
                    &config,
                    now,
                    false,
                );
            }
            tokio::time::timeout(Duration::from_secs(3), async {
                while server.received_requests().await.unwrap().is_empty() {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            })
            .await
            .unwrap();
            if budget_first {
                monitor
                    .webhooks
                    .as_ref()
                    .unwrap()
                    .submit(&[quota], &config, now, false);
            } else {
                budgets.submit(&[budget], &delivery_report(now));
            }
            // Both paths queue behind the receiver's existing Retry-After,
            // including when only the budget monitor still owns the transport.
            drop(monitor);
            tokio::time::sleep(Duration::from_millis(250)).await;
            assert_eq!(server.received_requests().await.unwrap().len(), 1);
            assert!(!worker.is_finished());

            drop(budgets);
            tokio::time::timeout(Duration::from_secs(1), async {
                while !worker.is_finished() {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .unwrap();
        }
    }

    #[tokio::test]
    async fn queue_is_bounded_and_dropping_the_monitor_cancels_workers() {
        let config = config("http://127.0.0.1:1/alerts".into());
        let delivery = WebhookDelivery::with_client(&config, &client());
        let alerts = vec![alert(); QUEUE_CAPACITY + 10];
        delivery.submit(&alerts, &config, Utc::now(), false);
        assert_eq!(delivery.endpoints[0].sender.capacity(), 0);
        let task = delivery.tasks[0].abort_handle();
        drop(delivery);
        tokio::time::timeout(Duration::from_secs(1), async {
            while !task.is_finished() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .unwrap();
    }
}
