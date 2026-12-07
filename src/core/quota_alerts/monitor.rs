//! Ordered quota detection without putting SQLite waits on a monitor's control
//! loop. Both directions are bounded; producers reserve admission before
//! publishing an observation and keep handling controls while capacity is full.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use chrono::{DateTime, Utc};
use tokio::sync::mpsc;

use super::{BudgetAlertDelivery, QuotaAlert, QuotaAlerts};
use crate::core::models::ProviderPayload;
use crate::error::{CautError, Result};

const QUEUE_CAPACITY: usize = 16;

struct Observation {
    payloads: Vec<ProviderPayload>,
    observed_at: DateTime<Utc>,
}

/// A reserved place in the detector's FIFO. Owning this permit lets a provider
/// commit and publish synchronously without dropping an intervening crossing.
pub struct QuotaAlertPermit(mpsc::OwnedPermit<Observation>);

impl QuotaAlertPermit {
    pub(crate) fn submit(self, payloads: Vec<ProviderPayload>, observed_at: DateTime<Utc>) {
        self.0.send(Observation {
            payloads,
            observed_at,
        });
    }
}

/// The live coordinator owns this producer; the view only receives detections.
#[derive(Clone)]
pub struct QuotaAlertSink(mpsc::Sender<Observation>);

impl QuotaAlertSink {
    /// Detect worker shutdown even when the coordinator already owns admission
    /// and therefore has no pending reserve operation to report disconnection.
    pub(crate) async fn closed(&self) {
        self.0.closed().await;
    }

    #[cfg(test)]
    pub(crate) fn input_owners(&self) -> usize {
        self.0.strong_count()
    }

    /// Cancellation-safe admission. A full queue must pause result publication,
    /// while the caller continues selecting control and credential events.
    pub(crate) async fn reserve(&self) -> Result<QuotaAlertPermit> {
        self.0
            .clone()
            .reserve_owned()
            .await
            .map(QuotaAlertPermit)
            .map_err(|_| unavailable())
    }
}

/// One native thread owns the existing detector, its history connection and
/// cooldown checkpoint. SQLite initialization and busy waits occur only there.
/// A native worker deliberately does not hold Tokio's blocking-pool shutdown.
pub struct QuotaAlertMonitor {
    sink: QuotaAlertSink,
    updates: mpsc::Receiver<Vec<QuotaAlert>>,
    stopped: Arc<AtomicBool>,
    delivery: BudgetAlertDelivery,
}

impl QuotaAlertMonitor {
    pub(crate) fn start(detector: QuotaAlerts) -> Result<Self> {
        Self::start_bounded(detector, QUEUE_CAPACITY)
    }

    fn start_bounded(mut detector: QuotaAlerts, capacity: usize) -> Result<Self> {
        // Delivery transports are constructed by QuotaAlerts::persistent on the
        // Tokio caller, before moving the detector. Their tasks need that runtime.
        // The persistent constructor does not open notification-history storage.
        let delivery = detector.budget_delivery();
        let (input, mut observations) = mpsc::channel::<Observation>(capacity);
        let (publish, updates) = mpsc::channel(capacity);
        let stopped = Arc::new(AtomicBool::new(false));
        let stop = Arc::clone(&stopped);
        std::thread::Builder::new()
            .name("caut-quota-alerts".into())
            .spawn(move || {
                while let Some(observation) = observations.blocking_recv() {
                    if stop.load(Ordering::Acquire) {
                        break;
                    }
                    let alerts = detector.observe_guarded(
                        &observation.payloads,
                        observation.observed_at,
                        || !stop.load(Ordering::Acquire),
                    );
                    if stop.load(Ordering::Acquire) || publish.blocking_send(alerts).is_err() {
                        break;
                    }
                }
            })
            .map_err(|error| {
                CautError::Config(format!("Cannot start quota alert monitoring: {error}"))
            })?;
        Ok(Self {
            sink: QuotaAlertSink(input),
            updates,
            stopped,
            delivery,
        })
    }

    pub(crate) fn sink(&self) -> QuotaAlertSink {
        self.sink.clone()
    }

    pub(crate) fn budget_delivery(&self) -> BudgetAlertDelivery {
        self.delivery.clone()
    }

    pub(crate) async fn changed(&mut self) -> Result<Vec<QuotaAlert>> {
        self.updates.recv().await.ok_or_else(unavailable)
    }

    pub(crate) fn take_update(&mut self) -> Result<Option<Vec<QuotaAlert>>> {
        match self.updates.try_recv() {
            Ok(alerts) => Ok(Some(alerts)),
            Err(mpsc::error::TryRecvError::Empty) => Ok(None),
            Err(mpsc::error::TryRecvError::Disconnected) => Err(unavailable()),
        }
    }
}

impl Drop for QuotaAlertMonitor {
    fn drop(&mut self) {
        // Never join a thread that may be inside SQLite's busy handler. Closing
        // the receiver also releases an output-blocked worker. The stop guard
        // prevents its active observation from submitting delivery afterwards.
        self.stopped.store(true, Ordering::Release);
        self.updates.close();
        // A producer can outlive its view briefly while its async owner is
        // being cancelled. Wake an idle worker without waiting for that sender.
        let _ = self.sink.0.try_send(Observation {
            payloads: Vec::new(),
            observed_at: Utc::now(),
        });
    }
}

fn unavailable() -> CautError {
    CautError::Config("Quota alert monitoring ended before its next update".into())
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::core::models::RateWindow;
    use crate::core::quota_alerts::{AlertOrigin, QuotaAlertConfig};
    use crate::storage::HistoryStore;
    use crate::storage::alerts::AlertFilter;
    use crate::test_utils::make_test_provider_payload_minimal;

    fn config() -> QuotaAlertConfig {
        QuotaAlertConfig {
            enabled: true,
            cooldown_seconds: 900,
            ..QuotaAlertConfig::default()
        }
    }

    fn payload(percent: f64, at: DateTime<Utc>) -> ProviderPayload {
        let mut payload = make_test_provider_payload_minimal("claude", "oauth");
        payload.account = Some("work".into());
        payload.usage.updated_at = at;
        payload.usage.primary = Some(RateWindow {
            resets_at: Some(at + chrono::Duration::hours(1)),
            ..RateWindow::new(percent)
        });
        payload
    }

    fn persistent(path: &std::path::Path) -> QuotaAlerts {
        // Leave history unopened: this also exercises worker-owned database
        // initialization under contention, rather than only subsequent writes.
        QuotaAlerts::with_storage(config(), AlertOrigin::Watch, Some(path.into()), None).unwrap()
    }

    async fn submit(monitor: &QuotaAlertMonitor, percent: f64, at: DateTime<Utc>) {
        monitor
            .sink()
            .reserve()
            .await
            .unwrap()
            .submit(vec![payload(percent, at)], at);
    }

    #[tokio::test]
    async fn locked_history_preserves_transient_crossings_and_restart_cooldowns() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        drop(HistoryStore::open(&path).unwrap());
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let at = Utc::now() - chrono::Duration::seconds(10);
        let mut monitor = QuotaAlertMonitor::start_bounded(persistent(&path), 3).unwrap();
        submit(&monitor, 90.0, at).await;
        submit(&monitor, 20.0, at + chrono::Duration::seconds(1)).await;
        submit(&monitor, 90.0, at + chrono::Duration::seconds(2)).await;

        // This current-thread runtime must keep advancing while the worker
        // waits on a real SQLite writer, including during its first database open.
        assert!(
            tokio::time::timeout(Duration::from_millis(50), monitor.changed())
                .await
                .is_err()
        );
        lock.execute_batch("ROLLBACK").unwrap();
        for expected in [1, 0, 1] {
            let alerts = tokio::time::timeout(Duration::from_secs(2), monitor.changed())
                .await
                .unwrap()
                .unwrap();
            assert_eq!(alerts.len(), expected);
        }
        let stored = HistoryStore::open(&path)
            .unwrap()
            .alert_history()
            .list(&AlertFilter::default())
            .unwrap();
        assert_eq!(stored.len(), 2);
        assert_eq!(
            stored[0].alert.observed_at,
            at + chrono::Duration::seconds(2)
        );
        assert_eq!(stored[1].alert.observed_at, at);
        drop(monitor);

        let mut restarted = QuotaAlertMonitor::start(persistent(&path)).unwrap();
        submit(&restarted, 90.0, at + chrono::Duration::seconds(3)).await;
        assert!(restarted.changed().await.unwrap().is_empty());
    }

    #[tokio::test]
    async fn bounded_admission_yields_to_controls_and_cancellation_does_not_consume_a_slot() {
        let mut monitor = QuotaAlertMonitor::start_bounded(QuotaAlerts::new(config()), 1).unwrap();
        let sink = monitor.sink();
        let reserved = sink.reserve().await.unwrap();
        assert!(
            tokio::time::timeout(Duration::from_millis(20), sink.reserve())
                .await
                .is_err(),
            "a full detector queue must apply cancellable backpressure"
        );
        drop(reserved);
        let at = Utc::now();
        sink.reserve()
            .await
            .unwrap()
            .submit(vec![payload(95.0, at)], at);
        assert_eq!(monitor.changed().await.unwrap().len(), 1);
    }

    #[tokio::test]
    async fn shutdown_does_not_wait_for_locked_history_or_drain_queued_observations() {
        let receiver = wiremock::MockServer::start().await;
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("history.sqlite");
        drop(HistoryStore::open(&path).unwrap());
        let lock = rusqlite::Connection::open(&path).unwrap();
        lock.execute_batch("BEGIN IMMEDIATE").unwrap();
        let at = Utc::now() - chrono::Duration::seconds(10);
        let mut detector = persistent(&path);
        detector
            .config
            .channels
            .webhooks
            .push(super::super::WebhookConfig {
                url: receiver.uri(),
                ..super::super::WebhookConfig::default()
            });
        detector.webhooks =
            super::super::webhook::WebhookDelivery::start(&detector.config).map(Arc::new);
        let mut monitor = QuotaAlertMonitor::start_bounded(detector, 3).unwrap();
        // Keep transports alive after dropping the monitor so this assertion
        // tests the stop guard, rather than merely aborting webhook delivery.
        let _delivery = monitor.budget_delivery();
        let stopped = Arc::clone(&monitor.stopped);
        let sink = monitor.sink();
        submit(&monitor, 90.0, at).await;
        submit(&monitor, 20.0, at + chrono::Duration::seconds(1)).await;
        submit(&monitor, 95.0, at + chrono::Duration::seconds(2)).await;
        assert!(
            tokio::time::timeout(Duration::from_millis(50), monitor.changed())
                .await
                .is_err()
        );
        let began = Instant::now();
        drop(monitor);
        assert!(began.elapsed() < Duration::from_secs(1));
        assert!(stopped.load(Ordering::Acquire));
        lock.execute_batch("ROLLBACK").unwrap();
        tokio::time::timeout(Duration::from_secs(2), sink.0.closed())
            .await
            .expect("the worker must stop after its active SQLite operation returns");
        let stored = HistoryStore::open(&path)
            .unwrap()
            .alert_history()
            .list(&AlertFilter::default())
            .unwrap();
        assert!(
            stored.len() <= 1,
            "queued observations must not run after shutdown"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(receiver.received_requests().await.unwrap().is_empty());
    }
}
