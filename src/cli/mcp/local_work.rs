//! Bounded local work that cannot keep the Tokio runtime alive on shutdown.
//!
//! Cancelling a request drops its receiver, not its worker permit. A slow file
//! or SQLite read therefore cannot create an unbounded backlog of replacement
//! workers, and late results have no request state left to update.

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{Semaphore, oneshot};

const MAX_WORKERS: usize = 4;
const RESPONSE_DEADLINE: Duration = Duration::from_secs(30);

#[derive(Clone)]
pub(super) struct LocalWork {
    capacity: Arc<Semaphore>,
    deadline: Duration,
    #[cfg(test)]
    before_work: Option<Arc<dyn Fn() + Send + Sync>>,
}

#[derive(Debug, thiserror::Error)]
pub(super) enum WorkError {
    #[error("MCP local workers are busy; retry after the current work finishes")]
    Busy,
    #[error("MCP local work exceeded its response deadline; work may still be finishing")]
    Deadline,
    #[error("MCP local worker ended without a result")]
    Unavailable,
    #[error("Cannot start MCP local worker: {0}")]
    Spawn(#[source] std::io::Error),
}

impl WorkError {
    pub(super) const fn error_code(&self) -> &'static str {
        match self {
            Self::Busy => "local_work_busy",
            Self::Deadline => "local_work_deadline",
            Self::Unavailable | Self::Spawn(_) => "local_work_unavailable",
        }
    }

    pub(super) fn protocol_error(&self) -> (i64, String) {
        let code = match self {
            Self::Busy => super::code::SERVER_BUSY,
            Self::Deadline => super::code::REQUEST_TIMEOUT,
            Self::Unavailable | Self::Spawn(_) => super::code::INTERNAL_ERROR,
        };
        (code, self.to_string())
    }

    pub(super) fn into_tool_error(self) -> crate::error::CautError {
        crate::error::CautError::Other(self.into())
    }
}

impl Default for LocalWork {
    fn default() -> Self {
        Self::new(MAX_WORKERS, RESPONSE_DEADLINE)
    }
}

impl LocalWork {
    fn new(capacity: usize, deadline: Duration) -> Self {
        Self {
            capacity: Arc::new(Semaphore::new(capacity)),
            deadline,
            #[cfg(test)]
            before_work: None,
        }
    }

    pub(super) async fn run<T, F>(&self, work: F) -> Result<T, WorkError>
    where
        T: Send + 'static,
        F: FnOnce() -> T + Send + 'static,
    {
        // Do not queue: cancellations must not turn a full executor into an
        // unbounded backlog of native reads waiting for a slot.
        let permit = Arc::clone(&self.capacity)
            .try_acquire_owned()
            .map_err(|_| WorkError::Busy)?;
        let (sender, receiver) = oneshot::channel();
        #[cfg(test)]
        let before_work = self.before_work.clone();
        std::thread::Builder::new()
            .name("caut-mcp-local".into())
            .spawn(move || {
                let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    #[cfg(test)]
                    if let Some(before_work) = before_work {
                        before_work();
                    }
                    work()
                }));
                drop(permit);
                if let Ok(value) = result {
                    let _ = sender.send(value);
                }
            })
            .map_err(WorkError::Spawn)?;
        tokio::time::timeout(self.deadline, receiver)
            .await
            .map_err(|_| WorkError::Deadline)?
            .map_err(|_| WorkError::Unavailable)
    }

    #[cfg(test)]
    pub(super) fn gated(
        capacity: usize,
        deadline: Duration,
        before_work: Arc<dyn Fn() + Send + Sync>,
    ) -> Self {
        Self {
            before_work: Some(before_work),
            ..Self::new(capacity, deadline)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;

    #[tokio::test]
    async fn cancellation_keeps_the_actual_worker_bounded_until_it_finishes() {
        let workers = LocalWork::new(1, Duration::from_secs(5));
        let (release, blocked) = mpsc::channel();
        let (started, running) = oneshot::channel();
        let worker = workers.clone();
        let request = tokio::spawn(async move {
            worker
                .run(move || {
                    let _ = started.send(());
                    let _ = blocked.recv();
                    42
                })
                .await
        });
        running.await.unwrap();
        request.abort();
        assert!(request.await.unwrap_err().is_cancelled());
        assert!(matches!(
            workers
                .run(|| panic!("must not queue replacement work"))
                .await,
            Err(WorkError::Busy)
        ));
        release.send(()).unwrap();
        tokio::time::timeout(Duration::from_secs(5), async {
            loop {
                match workers.run(|| 7).await {
                    Ok(value) => break assert_eq!(value, 7),
                    Err(WorkError::Busy) => tokio::task::yield_now().await,
                    Err(error) => panic!("unexpected worker failure: {error}"),
                }
            }
        })
        .await
        .unwrap();
    }

    #[tokio::test]
    async fn deadline_does_not_release_the_worker_or_publish_its_late_result() {
        let workers = LocalWork::new(1, Duration::from_millis(20));
        let (release, blocked) = mpsc::channel();
        let response = workers.run(move || blocked.recv()).await;
        assert!(matches!(response, Err(WorkError::Deadline)));
        assert!(matches!(workers.run(|| ()).await, Err(WorkError::Busy)));
        release.send(()).unwrap();
    }

    #[test]
    fn runtime_shutdown_does_not_wait_for_a_blocked_local_worker() {
        let (release, blocked) = mpsc::channel();
        let (exited, shutdown) = mpsc::channel();
        let thread = std::thread::spawn(move || {
            let runtime = tokio::runtime::Builder::new_current_thread()
                .enable_time()
                .build()
                .unwrap();
            runtime.block_on(async {
                let workers = LocalWork::new(1, Duration::from_millis(20));
                assert!(matches!(
                    workers.run(move || blocked.recv()).await,
                    Err(WorkError::Deadline)
                ));
            });
            drop(runtime);
            exited.send(()).unwrap();
        });
        let result = shutdown.recv_timeout(Duration::from_secs(2));
        // Always unblock the test worker even if shutdown regresses.
        let _ = release.send(());
        thread.join().unwrap();
        result.expect("runtime shutdown waited for a detached native read");
    }

    #[tokio::test]
    async fn a_panicking_worker_reports_failure_and_releases_capacity() {
        let workers = LocalWork::new(1, Duration::from_secs(5));
        assert!(matches!(
            workers.run(|| panic!("simulated scan failure")).await,
            Err(WorkError::Unavailable)
        ));
        assert_eq!(workers.run(|| 7).await.unwrap(), 7);
    }
}
