//! Live daemon observations. Each subscriber follows the latest published state.
use std::convert::Infallible;
use std::sync::Arc;

use futures::stream;
use http_body_util::{BodyExt, StreamBody};
use hyper::body::{Bytes, Frame};
use hyper::{Response, StatusCode};
use sha2::{Digest, Sha256};
use tokio::sync::{OwnedSemaphorePermit, RwLock, Semaphore, watch};
use tokio::time::{Duration, Instant, Interval, MissedTickBehavior, interval_at};

use super::{ApiBody, ServerState, json_response};
use crate::core::models::ProviderPayload;
use crate::core::provider::Provider;

const KEEPALIVE: Duration = Duration::from_secs(15);
const MAX_STREAMS: usize = 32;

#[derive(Clone, Debug)]
pub(super) struct UsageEvents {
    updates: watch::Sender<()>,
    slots: Arc<Semaphore>,
}

impl Default for UsageEvents {
    fn default() -> Self {
        Self {
            updates: watch::channel(()).0,
            slots: Arc::new(Semaphore::new(MAX_STREAMS)),
        }
    }
}

impl UsageEvents {
    pub(super) fn changed(&self) {
        self.updates.send_replace(());
    }
}

#[derive(serde::Serialize)]
struct UsageView {
    providers: Vec<ProviderPayload>,
    errors: Vec<String>,
}

impl UsageView {
    fn from_state(state: &ServerState, provider: Option<Provider>) -> Self {
        provider.map_or_else(
            || Self {
                providers: state.payloads.clone(),
                errors: state.errors.clone(),
            },
            |provider| Self {
                providers: state
                    .payloads
                    .iter()
                    .filter(|item| item.provider == provider.cli_name())
                    .cloned()
                    .collect(),
                errors: state
                    .account_errors
                    .get(&provider)
                    .filter(|errors| !errors.is_empty())
                    .cloned()
                    .unwrap_or_else(|| {
                        state
                            .provider_errors
                            .get(&provider)
                            .cloned()
                            .into_iter()
                            .collect()
                    })
                    .into_iter()
                    .chain(state.refresh_error.iter().cloned())
                    .collect(),
            },
        )
    }
}

struct Subscription {
    state: Arc<RwLock<ServerState>>,
    updates: watch::Receiver<()>,
    heartbeat: Interval,
    provider: Option<Provider>,
    digest: Option<[u8; 32]>,
    initial: bool,
    _slot: OwnedSemaphorePermit,
}

impl Subscription {
    async fn next_frame(&mut self) -> Option<Frame<Bytes>> {
        loop {
            if !std::mem::take(&mut self.initial) {
                tokio::select! {
                    biased;
                    _ = self.heartbeat.tick() => return Some(Frame::data(Bytes::from_static(b": keep-alive\n\n"))),
                    result = self.updates.changed() => { result.ok()?; }
                }
            }
            let view = {
                let state = self.state.read().await;
                // Mark the version while we hold the same lock as the writer.
                // A notification arriving after this snapshot stays unread.
                self.updates.borrow_and_update();
                UsageView::from_state(&state, self.provider)
            };
            let Ok(data) = serde_json::to_string(&view) else {
                return Some(Frame::data(Bytes::from_static(
                    b"event: stream_error\ndata: {\"error\":\"Cannot encode usage\"}\n\n",
                )));
            };
            let digest: [u8; 32] = Sha256::digest(data.as_bytes()).into();
            if self.digest.replace(digest) != Some(digest) {
                return Some(Frame::data(Bytes::from(format!(
                    "event: usage_updated\ndata: {data}\n\n"
                ))));
            }
        }
    }
}

pub(super) async fn response(
    state: Arc<RwLock<ServerState>>,
    query: Option<&str>,
) -> Response<ApiBody> {
    // Provider CLI names are ASCII. Reject unknown or ambiguous filters.
    let provider = match query {
        None | Some("") => None,
        Some(filter) => {
            let Some(provider) = filter
                .strip_prefix("provider=")
                .and_then(|value| Provider::from_cli_name(value).ok())
            else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &serde_json::json!({"error":"Expected a single provider filter"}),
                );
            };
            Some(provider)
        }
    };
    let hub = state.read().await.events.clone();
    let Ok(slot) = hub.slots.try_acquire_owned() else {
        return json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({"error":"All event stream slots are in use"}),
        );
    };
    let mut heartbeat = interval_at(Instant::now() + KEEPALIVE, KEEPALIVE);
    heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
    let frames = stream::unfold(
        Subscription {
            state,
            updates: hub.updates.subscribe(),
            heartbeat,
            provider,
            digest: None,
            initial: true,
            _slot: slot,
        },
        |mut subscription| async move {
            let frame = subscription.next_frame().await?;
            Some((Ok::<_, Infallible>(frame), subscription))
        },
    );
    Response::builder()
        .header("Content-Type", "text/event-stream")
        .header("Cache-Control", "no-store")
        .header("X-Accel-Buffering", "no")
        .body(StreamBody::new(frames).boxed_unsync())
        .expect("valid event-stream headers")
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn frame(body: &mut ApiBody) -> String {
        let data = tokio::time::timeout(Duration::from_secs(2), body.frame())
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .into_data()
            .unwrap();
        String::from_utf8(data.to_vec()).unwrap()
    }

    #[tokio::test]
    async fn filtered_stream_replaces_old_observations_and_recovers_on_reconnect() {
        let state = Arc::new(RwLock::new(ServerState::default()));
        {
            let mut state = state.write().await;
            for provider in ["codex", "claude"] {
                state
                    .payloads
                    .push(crate::test_utils::make_test_provider_payload(
                        provider, "oauth",
                    ));
            }
        }
        let mut body = response(Arc::clone(&state), Some("provider=codex"))
            .await
            .into_body();
        let initial = frame(&mut body).await;
        assert!(initial.starts_with("event: usage_updated\n"));
        assert!(initial.contains("\"provider\":\"codex\""));
        assert!(!initial.contains("\"provider\":\"claude\""));
        {
            let mut state = state.write().await;
            state.payloads.clear();
            state.events.changed();
            state
                .provider_errors
                .insert(Provider::Codex, "reauthenticate".into());
            state.events.changed();
        }
        let latest = frame(&mut body).await;
        assert!(latest.contains("\"providers\":[]"));
        assert!(latest.contains("reauthenticate"));
        drop(body);
        let mut reconnected = response(state, Some("provider=codex")).await.into_body();
        assert_eq!(frame(&mut reconnected).await, latest);
    }

    #[tokio::test]
    async fn stream_limit_releases_on_disconnect_and_rejects_invalid_filters() {
        let state = Arc::new(RwLock::new(ServerState::default()));
        assert_eq!(
            response(Arc::clone(&state), Some("provider=unknown"))
                .await
                .status(),
            StatusCode::BAD_REQUEST
        );
        let slots = Arc::clone(&state.read().await.events.slots);
        assert_eq!(slots.available_permits(), MAX_STREAMS);
        let mut streams = Vec::new();
        for _ in 0..MAX_STREAMS {
            streams.push(response(Arc::clone(&state), None).await);
        }
        assert_eq!(streams.len(), MAX_STREAMS);
        assert!(
            streams
                .iter()
                .all(|stream| stream.status() == StatusCode::OK)
        );
        assert_eq!(slots.available_permits(), 0);
        assert_eq!(
            response(Arc::clone(&state), None).await.status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        drop(streams.pop().unwrap());
        assert_eq!(streams.len(), MAX_STREAMS - 1);
        assert_eq!(slots.available_permits(), 1);
        let replacement = response(state, None).await;
        assert_eq!(replacement.status(), StatusCode::OK);
        assert_eq!(slots.available_permits(), 0);
        drop(replacement);
        assert_eq!(slots.available_permits(), 1);
        drop(streams);
        assert_eq!(slots.available_permits(), MAX_STREAMS);
    }
}
