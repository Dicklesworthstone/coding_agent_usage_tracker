//! Best-effort native delivery. A slow or missing notification service never
//! holds the polling loop, the usage database, or an unbounded queue.

use std::mem;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::process::Command;
use tokio::sync::mpsc;

use super::{AlertCondition, QuotaAlert, QuotaAlertConfig};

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
}

impl Batch {
    fn add(&mut self, alert: &QuotaAlert, config: &QuotaAlertConfig) {
        let urgency = Urgency::for_alert(alert, config);
        if self.count == 0 || urgency > self.urgency {
            self.urgency = urgency;
            let message = alert.message();
            let mut chars = message.trim_start_matches("[quota] ").chars();
            self.lead = chars.by_ref().take(240).collect();
            if chars.next().is_some() {
                self.lead.push('…');
            }
        }
        self.count = self.count.saturating_add(1);
    }

    fn body(&self) -> String {
        if self.count > 1 {
            format!(
                "{}\n+{} more. See caut alerts list.",
                self.lead,
                self.count - 1
            )
        } else {
            self.lead.clone()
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
        let title = if batch.urgency == Urgency::Critical {
            "caut · Critical quota alert"
        } else {
            "caut · Quota alert"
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
    pending: Arc<Mutex<Batch>>,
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
                tracing::warn!("Desktop quota notifications are supported on Linux and macOS");
                return None;
            }
        };
        let pending = Arc::new(Mutex::new(Batch::default()));
        let worker = Arc::clone(&pending);
        let (wake, mut rx) = mpsc::channel(1);
        tokio::spawn(async move {
            let mut failed = false;
            while rx.recv().await.is_some() {
                tokio::time::sleep(COALESCE).await;
                let batch = mem::take(
                    &mut *worker
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner),
                );
                if batch.count == 0 {
                    continue;
                }
                match backend.deliver(&batch).await {
                    Ok(()) => failed = false,
                    Err(error) => {
                        if !failed {
                            tracing::warn!("Desktop quota notification failed: {error}");
                        }
                        failed = true;
                    }
                }
                tokio::time::sleep(MIN_INTERVAL).await;
            }
        });
        Some(Self { pending, wake })
    }

    pub(super) fn submit(&self, alerts: &[QuotaAlert], config: &QuotaAlertConfig) {
        if alerts.is_empty() {
            return;
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for alert in alerts {
            pending.add(alert, config);
        }
        drop(pending);
        // A full channel already has a wakeup for this same shared summary.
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
        batch.add(&warning, &config);
        assert_eq!(batch.urgency, Urgency::Low);
        let imminent = alert(
            &"模型".repeat(256),
            AlertCondition::Forecast {
                within_minutes: 10,
                seconds: 450.0,
            },
        );
        batch.add(&imminent, &config);
        batch.add(&warning, &config);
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
}
