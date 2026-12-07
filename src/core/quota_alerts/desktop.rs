//! Best-effort native delivery. A slow or missing notification service never
//! holds the polling loop, the usage database, or an unbounded queue.

use std::mem;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use chrono::{DateTime, Utc};
use tokio::process::Command;
use tokio::sync::mpsc;

use super::{AlertCondition, QuietHoursConfig, QuotaAlert, QuotaAlertConfig, schedule};
use crate::core::budget_alerts::BudgetAlert;

const COALESCE: Duration = Duration::from_millis(600);
const MIN_INTERVAL: Duration = Duration::from_secs(15);
const HELPER_TIMEOUT: Duration = Duration::from_secs(4);

#[derive(Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Urgency {
    #[default]
    Low,
    Normal,
    Critical,
}

impl Urgency {
    fn for_alert(alert: &QuotaAlert, config: &QuotaAlertConfig) -> Self {
        match alert.condition {
            AlertCondition::Threshold { percent } => {
                if Some(&percent) == config.thresholds_percent.last() {
                    Self::Critical
                } else if Some(&percent) == config.thresholds_percent.first() {
                    Self::Low
                } else {
                    Self::Normal
                }
            }
            AlertCondition::Forecast { within_minutes, .. } => {
                if within_minutes <= config.forecast.critical_minutes {
                    Self::Critical
                } else if within_minutes <= config.forecast.urgent_minutes {
                    Self::Normal
                } else {
                    Self::Low
                }
            }
        }
    }

    const fn name(self) -> &'static str {
        match self {
            Self::Low => "low",
            Self::Normal => "normal",
            Self::Critical => "critical",
        }
    }
}

#[derive(Default)]
struct Batch {
    count: usize,
    urgency: Urgency,
    lead: String,
    budget: bool,
    has_budget: bool,
    has_quota: bool,
}

impl Batch {
    fn add(
        &mut self,
        alert: &QuotaAlert,
        config: &QuotaAlertConfig,
        deferred_at: Option<DateTime<Utc>>,
    ) {
        self.add_message(
            &schedule::message(&alert.message(), deferred_at),
            Urgency::for_alert(alert, config),
            false,
        );
    }

    fn add_budget(&mut self, alert: &BudgetAlert, deferred_at: Option<DateTime<Utc>>) {
        let urgency = if alert.is_critical() {
            Urgency::Critical
        } else {
            Urgency::Normal
        };
        self.add_message(
            &schedule::message(&alert.message(), deferred_at),
            urgency,
            true,
        );
    }

    fn add_message(&mut self, message: &str, urgency: Urgency, budget: bool) {
        self.has_budget |= budget;
        self.has_quota |= !budget;
        if self.count == 0 || urgency > self.urgency {
            self.urgency = urgency;
            self.budget = budget;
            let mut chars = message
                .trim_start_matches("[quota] ")
                .trim_start_matches("[budget] ")
                .chars();
            self.lead = chars.by_ref().take(240).collect();
            if chars.next().is_some() {
                self.lead.push('…');
            }
        }
        self.count = self.count.saturating_add(1);
    }

    fn body(&self) -> String {
        if self.count > 1 {
            let command = if self.has_budget && self.has_quota {
                "caut alerts list and caut alerts budgets"
            } else if self.has_budget {
                "caut alerts budgets"
            } else {
                "caut alerts list"
            };
            format!("{}\n+{} more. See {command}.", self.lead, self.count - 1)
        } else {
            self.lead.clone()
        }
    }
}

/// Two bounded summaries allow a quiet-hours boundary to discard ordinary
/// messages without hiding an urgent event coalesced into the same batch.
#[derive(Default)]
struct Pending {
    all: Batch,
    urgent: Batch,
}

impl Pending {
    fn add(
        &mut self,
        alert: &QuotaAlert,
        config: &QuotaAlertConfig,
        deferred_at: Option<DateTime<Utc>>,
    ) {
        self.all.add(alert, config, deferred_at);
        if schedule::urgent(alert, config) {
            self.urgent.add(alert, config, deferred_at);
        }
    }

    fn add_budget(&mut self, alert: &BudgetAlert, deferred_at: Option<DateTime<Utc>>) {
        self.all.add_budget(alert, deferred_at);
        if alert.is_critical() {
            self.urgent.add_budget(alert, deferred_at);
        }
    }

    fn into_delivery(self, quiet_hours: &QuietHoursConfig, now: DateTime<Utc>) -> Batch {
        if quiet_hours.contains(now) {
            self.urgent
        } else {
            self.all
        }
    }
}

#[derive(Clone, Copy)]
enum Backend {
    Linux,
    Mac,
}

impl Backend {
    fn command(self, batch: &Batch) -> Command {
        let body = batch.body();
        let title = match (batch.budget, batch.urgency == Urgency::Critical) {
            (true, true) => "caut · Budget exceeded",
            (true, false) => "caut · Budget alert",
            (false, true) => "caut · Critical quota alert",
            (false, false) => "caut · Quota alert",
        };
        match self {
            Self::Linux => {
                // Notification bodies may be interpreted as Pango markup.
                let body = body
                    .replace('&', "&amp;")
                    .replace('<', "&lt;")
                    .replace('>', "&gt;");
                let mut command = Command::new("notify-send");
                command.args([
                    "--app-name",
                    "caut",
                    "--icon",
                    "dialog-warning",
                    "--urgency",
                    batch.urgency.name(),
                    "--",
                    title,
                    &body,
                ]);
                command
            }
            Self::Mac => {
                // Only constant AppleScript is executed. Identity and quota
                // labels are argv data, even if they contain script syntax.
                let mut command = Command::new("/usr/bin/osascript");
                command.args([
                    "-e",
                    "on run argv",
                    "-e",
                    "display notification (item 2 of argv) with title (item 1 of argv)",
                    "-e",
                    "end run",
                    title,
                    &body,
                ]);
                command
            }
        }
    }

    async fn deliver(self, batch: &Batch) -> std::io::Result<()> {
        let mut command = self.command(batch);
        command
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .kill_on_drop(true);
        let status = tokio::time::timeout(HELPER_TIMEOUT, command.status()).await??;
        if status.success() {
            Ok(())
        } else {
            Err(std::io::Error::other(format!(
                "notification helper exited with {status}"
            )))
        }
    }
}

/// One pending summary and one wakeup, regardless of how many providers cross
/// a threshold simultaneously. The complete set of events stays in history.
pub(super) struct DesktopDelivery {
    pending: Arc<Mutex<Pending>>,
    wake: mpsc::Sender<()>,
}

impl DesktopDelivery {
    pub(super) fn start(config: &QuotaAlertConfig) -> Option<Self> {
        if !config.enabled || !config.channels.desktop {
            return None;
        }
        let backend = match std::env::consts::OS {
            "linux" => Backend::Linux,
            "macos" => Backend::Mac,
            _ => {
                tracing::warn!("Desktop notifications are supported on Linux and macOS");
                return None;
            }
        };
        let pending = Arc::new(Mutex::new(Pending::default()));
        let worker = Arc::clone(&pending);
        let quiet_hours = config.quiet_hours.clone();
        let (wake, mut rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let mut failed = false;
            while rx.recv().await.is_some() {
                tokio::time::sleep(COALESCE).await;
                let batch = mem::take(
                    &mut *worker
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                )
                .into_delivery(&quiet_hours, Utc::now());
                if batch.count == 0 {
                    continue;
                }
                match backend.deliver(&batch).await {
                    Ok(()) => failed = false,
                    Err(error) => {
                        if !failed {
                            tracing::warn!("Desktop notification failed: {error}");
                        }
                        failed = true;
                    }
                }
                tokio::time::sleep(MIN_INTERVAL).await;
            }
        });
        Some(Self { pending, wake })
    }

    pub(super) fn submit(
        &self,
        alerts: &[QuotaAlert],
        config: &QuotaAlertConfig,
        deferred_at: Option<DateTime<Utc>>,
    ) {
        if alerts.is_empty() {
            return;
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for alert in alerts {
            pending.add(alert, config, deferred_at);
        }
        drop(pending);
        // A full channel already has a wakeup for this same shared summary.
        let _ = self.wake.try_send(());
    }

    pub(super) fn submit_budgets(
        &self,
        alerts: &[BudgetAlert],
        deferred_at: Option<DateTime<Utc>>,
    ) {
        if alerts.is_empty() {
            return;
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for alert in alerts {
            pending.add_budget(alert, deferred_at);
        }
        drop(pending);
        let _ = self.wake.try_send(());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn alert(quota: &str, condition: AlertCondition) -> QuotaAlert {
        QuotaAlert {
            provider: "claude".into(),
            account: Some("work".into()),
            source: "oauth".into(),
            quota: quota.into(),
            observed_at: chrono::Utc::now(),
            resets_at: None,
            used_percent: 95.0,
            condition,
            scope_key: String::new(),
        }
    }

    #[test]
    fn batch_preserves_highest_urgency_and_bounds_untrusted_labels() {
        let config = QuotaAlertConfig::default();
        let mut batch = Batch::default();
        let warning = alert("first", AlertCondition::Threshold { percent: 70 });
        batch.add(&warning, &config, None);
        assert_eq!(batch.urgency, Urgency::Low);
        let imminent = alert(
            &"模型".repeat(256),
            AlertCondition::Forecast {
                within_minutes: 10,
                seconds: 450.0,
            },
        );
        batch.add(&imminent, &config, None);
        batch.add(&warning, &config, None);
        assert_eq!(batch.urgency, Urgency::Critical);
        assert_eq!(batch.count, 3);
        assert_eq!(batch.lead.chars().count(), 241);
        assert!(batch.body().contains("+2 more."));
        assert!(batch.lead.contains("模型"));
    }

    #[test]
    fn backends_keep_provider_text_separate_from_code_and_options() {
        let batch = Batch {
            count: 1,
            urgency: Urgency::Normal,
            lead: "-- <x>& \" & do shell script".into(),
            ..Batch::default()
        };
        let linux = Backend::Linux.command(&batch);
        let args: Vec<_> = linux
            .as_std()
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(args[6], "--");
        assert_eq!(
            args.last().unwrap(),
            &"-- &lt;x&gt;&amp; \" &amp; do shell script"
        );
        let mac = Backend::Mac.command(&batch);
        let args: Vec<_> = mac
            .as_std()
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        assert_eq!(args.last().unwrap(), &batch.lead.as_str());
        assert!(
            !args[..args.len() - 1]
                .iter()
                .any(|arg| arg.contains("shell script"))
        );
    }

    #[test]
    fn mixed_batches_preserve_both_history_destinations() {
        let mut batch = Batch::default();
        batch.add_message("[quota] low quota warning", Urgency::Low, false);
        batch.add_message("[budget] monthly cost exceeded", Urgency::Critical, true);
        assert_eq!(batch.urgency, Urgency::Critical);
        assert!(batch.budget);
        assert!(batch.body().contains("monthly cost exceeded"));
        assert!(
            batch
                .body()
                .contains("caut alerts list and caut alerts budgets")
        );
    }

    #[test]
    fn deferred_desktop_message_retains_the_original_detection_time() {
        let at = "2026-12-07T13:30:00Z".parse().unwrap();
        let mut batch = Batch::default();
        let warning = alert("primary", AlertCondition::Threshold { percent: 85 });
        batch.add(&warning, &QuotaAlertConfig::default(), Some(at));
        assert!(
            batch
                .body()
                .starts_with("Deferred from 2026-12-07 13:30 UTC:")
        );
        assert!(batch.body().contains("85% threshold reached"));
    }

    #[test]
    fn desktop_worker_filters_ordinary_messages_at_the_quiet_hours_boundary() {
        let config = QuotaAlertConfig::default();
        let quiet = QuietHoursConfig {
            enabled: true,
            start: "13:00".into(),
            end: "14:00".into(),
            timezone: "UTC".into(),
        };
        for (at, expected) in [("2026-12-07T12:59:59Z", 2), ("2026-12-07T13:00:00Z", 1)] {
            let mut pending = Pending::default();
            let mut ordinary = alert("ordinary", AlertCondition::Threshold { percent: 70 });
            ordinary.used_percent = 70.0;
            let mut urgent = alert(
                "urgent",
                AlertCondition::Forecast {
                    within_minutes: config.forecast.urgent_minutes,
                    seconds: 60.0,
                },
            );
            urgent.used_percent = 50.0;
            pending.add(&ordinary, &config, None);
            pending.add(&urgent, &config, None);
            let batch = pending.into_delivery(&quiet, at.parse().unwrap());
            assert_eq!(batch.count, expected);
            assert!(batch.lead.contains("urgent"));
            assert!(!batch.lead.contains("ordinary"));
        }
    }
}
