//! HTTP refresh requests are admitted by the existing provider polling loop.

use std::sync::Arc;

use hyper::{HeaderMap, Method, Response, StatusCode};
use tokio::sync::{RwLock, mpsc, oneshot};
use tokio::time::{Duration, Instant, timeout_at};

use super::{ApiBody, ServerState, json_response};
use crate::core::models::RobotOutput;
use crate::core::provider::Provider;

const QUEUE_CAPACITY: usize = 32;
const ADMISSION_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug)]
pub(super) struct RefreshRequest {
    pub provider: Provider,
    pub deadline: Instant,
    pub reply: oneshot::Sender<Admission>,
}

impl RefreshRequest {
    pub(super) fn is_pending(&self) -> bool {
        !self.reply.is_closed() && Instant::now() < self.deadline
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Admission {
    Scheduled,
    InFlight,
    Cooldown { seconds: u64, rate_limited: bool },
    NotMonitored,
    Unavailable,
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct RefreshReceipt {
    provider: &'static str,
    status: &'static str,
    usage_url: String,
    events_url: String,
    message: &'static str,
}

pub(super) fn channel() -> (mpsc::Sender<RefreshRequest>, mpsc::Receiver<RefreshRequest>) {
    mpsc::channel(QUEUE_CAPACITY)
}

/// A browser can send a simple POST to localhost without reading its response.
/// Keep provider mutations restricted to same-origin browser pages or CLI tools.
pub(super) fn allows_browser_mutation(headers: &HeaderMap) -> bool {
    let mut sites = headers.get_all("sec-fetch-site").iter();
    if let Some(site) = sites.next()
        && (sites.next().is_some() || !matches!(site.to_str(), Ok("same-origin" | "none")))
    {
        return false;
    }
    let mut origins = headers.get_all(hyper::header::ORIGIN).iter();
    let Some(origin) = origins.next() else {
        return true;
    };
    if origins.next().is_some() {
        return false;
    }
    let Some(origin) = origin
        .to_str()
        .ok()
        .and_then(|origin| origin.parse::<hyper::Uri>().ok())
    else {
        return false;
    };
    let mut hosts = headers.get_all(hyper::header::HOST).iter();
    let Some(host) = hosts.next().and_then(|host| host.to_str().ok()) else {
        return false;
    };
    if hosts.next().is_some() || host.contains('@') {
        return false;
    }
    let Ok(target) = format!("http://{host}").parse::<hyper::Uri>() else {
        return false;
    };
    origin.scheme_str() == Some("http")
        && origin.path() == "/"
        && origin.query().is_none()
        && origin
            .authority()
            .is_some_and(|authority| !authority.as_str().contains('@'))
        && target
            .authority()
            .is_some_and(|authority| authority.as_str() == host)
        && origin
            .host()
            .zip(target.host())
            .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b))
        && origin.port_u16().unwrap_or(80) == target.port_u16().unwrap_or(80)
}

pub(super) async fn response(
    method: &Method,
    path: &str,
    query: Option<&str>,
    state: &Arc<RwLock<ServerState>>,
) -> Option<Response<ApiBody>> {
    let name = path.strip_prefix("/usage/")?.strip_suffix("/refresh")?;
    let Ok(provider) = Provider::from_cli_name(name) else {
        return Some(json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({ "error": "Unknown provider" }),
        ));
    };
    if method != Method::POST {
        let mut response = json_response(
            StatusCode::METHOD_NOT_ALLOWED,
            &serde_json::json!({ "error": "Refresh requires POST" }),
        );
        response.headers_mut().insert(
            hyper::header::ALLOW,
            hyper::header::HeaderValue::from_static("POST"),
        );
        return Some(response);
    }
    if query.is_some_and(|query| !query.is_empty()) {
        return Some(json_response(
            StatusCode::BAD_REQUEST,
            &serde_json::json!({ "error": "Refresh does not accept query parameters" }),
        ));
    }
    let admission = admit(provider, state, Instant::now() + ADMISSION_TIMEOUT).await;
    Some(admission_response(provider, admission))
}

async fn admit(
    provider: Provider,
    state: &Arc<RwLock<ServerState>>,
    deadline: Instant,
) -> Admission {
    if Instant::now() >= deadline {
        return Admission::Unavailable;
    }
    let sender = {
        let Ok(state) = timeout_at(deadline, state.read()).await else {
            return Admission::Unavailable;
        };
        // A ready lock is polled before the timeout's timer. Recheck the clock
        // so a lock released after expiration cannot admit an expired request.
        if Instant::now() >= deadline {
            return Admission::Unavailable;
        }
        if !state.providers.contains(&provider) {
            return Admission::NotMonitored;
        }
        state.refresh_requests.clone()
    };
    let Some(sender) = sender else {
        return Admission::Unavailable;
    };
    let (reply, receiver) = oneshot::channel();
    if Instant::now() >= deadline
        || sender
            .try_send(RefreshRequest {
                provider,
                deadline,
                reply,
            })
            .is_err()
    {
        return Admission::Unavailable;
    }
    let result = timeout_at(deadline, receiver).await;
    // A reply that is already ready can also win over an expired timer.
    if Instant::now() >= deadline {
        return Admission::Unavailable;
    }
    match result {
        Ok(Ok(admission)) => admission,
        Ok(Err(_)) | Err(_) => Admission::Unavailable,
    }
}

fn admission_response(provider: Provider, admission: Admission) -> Response<ApiBody> {
    let provider = provider.cli_name();
    match admission {
        Admission::Scheduled | Admission::InFlight => {
            let status = if admission == Admission::Scheduled {
                "scheduled"
            } else {
                "inFlight"
            };
            let location = format!("/api/v1/usage/{provider}");
            let mut output = RobotOutput::new(
                "refresh",
                vec![RefreshReceipt {
                    provider,
                    status,
                    usage_url: location.clone(),
                    events_url: format!("/api/v1/events?provider={provider}"),
                    message: "Refresh is pending; read usage or subscribe to events for its result",
                }],
            );
            output.meta.runtime = "daemon".into();
            let mut response = json_response(StatusCode::ACCEPTED, &output);
            response.headers_mut().insert(
                hyper::header::LOCATION,
                hyper::header::HeaderValue::from_str(&location)
                    .expect("provider path is a valid header"),
            );
            response
        }
        Admission::Cooldown {
            seconds,
            rate_limited,
        } => {
            let mut response = json_response(
                if rate_limited {
                    StatusCode::TOO_MANY_REQUESTS
                } else {
                    StatusCode::SERVICE_UNAVAILABLE
                },
                &serde_json::json!({ "error": "Provider refresh is in cooldown", "provider": provider, "retryAfterSeconds": seconds }),
            );
            response.headers_mut().insert(
                hyper::header::RETRY_AFTER,
                hyper::header::HeaderValue::from(seconds),
            );
            response
        }
        Admission::NotMonitored => json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({ "error": "Provider is not monitored by this server", "provider": provider }),
        ),
        Admission::Unavailable => json_response(
            StatusCode::SERVICE_UNAVAILABLE,
            &serde_json::json!({ "error": "Refresh scheduler is unavailable or busy", "provider": provider }),
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http_body_util::BodyExt;

    #[test]
    fn browser_mutations_require_one_exact_http_origin() {
        let mut headers = HeaderMap::new();
        headers.insert(hyper::header::HOST, "LOCALHOST:80".parse().unwrap());
        headers.insert(hyper::header::ORIGIN, "http://localhost".parse().unwrap());
        assert!(allows_browser_mutation(&headers));
        for origin in [
            "null",
            "https://localhost",
            "http://localhost:81",
            "http://127.0.0.1",
            "http://user@localhost",
            "http://localhost/path",
            "http://localhost?query=value",
        ] {
            headers.insert(hyper::header::ORIGIN, origin.parse().unwrap());
            assert!(!allows_browser_mutation(&headers), "{origin}");
        }
        headers.insert(hyper::header::ORIGIN, "http://localhost".parse().unwrap());
        headers.append(hyper::header::ORIGIN, "http://localhost".parse().unwrap());
        assert!(!allows_browser_mutation(&headers));
        headers.remove(hyper::header::ORIGIN);
        headers.insert("sec-fetch-site", "same-origin".parse().unwrap());
        headers.append("sec-fetch-site", "same-origin".parse().unwrap());
        assert!(!allows_browser_mutation(&headers));
    }

    #[tokio::test]
    async fn requests_wait_for_admission_and_report_pending_not_completed() {
        let schema: serde_json::Value =
            serde_json::from_str(include_str!("../../../schemas/caut-v1.schema.json")).unwrap();
        let validator = jsonschema::validator_for(&schema).unwrap();
        let (sender, mut receiver) = channel();
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            refresh_requests: Some(sender),
            ..ServerState::default()
        }));
        for admission in [Admission::Scheduled, Admission::InFlight] {
            let task = response(&Method::POST, "/usage/codex/refresh", None, &state);
            let worker = async {
                let request = receiver.recv().await.unwrap();
                assert_eq!(request.provider, Provider::Codex);
                request.reply.send(admission).unwrap();
            };
            let (response, ()) = tokio::join!(task, worker);
            let response = response.unwrap();
            assert_eq!(response.status(), StatusCode::ACCEPTED);
            assert_eq!(
                response.headers()[hyper::header::LOCATION],
                "/api/v1/usage/codex"
            );
            let bytes = response.into_body().collect().await.unwrap().to_bytes();
            let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
            assert!(validator.is_valid(&body), "{body}");
            assert_eq!(body["command"], "refresh");
            assert_eq!(body["meta"]["runtime"], "daemon");
            assert!(matches!(
                body["data"][0]["status"].as_str(),
                Some("scheduled" | "inFlight")
            ));
            assert_eq!(state.read().await.refresh_count, 0);
        }
    }

    #[tokio::test(start_paused = true)]
    async fn admission_deadline_includes_initial_state_lock() {
        let (sender, mut receiver) = channel();
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            refresh_requests: Some(sender),
            ..ServerState::default()
        }));
        let deadline = Instant::now() + ADMISSION_TIMEOUT;
        let held = state.write().await;
        let mut admission = tokio_test::task::spawn(admit(Provider::Codex, &state, deadline));
        assert!(admission.poll().is_pending());
        tokio::time::advance(ADMISSION_TIMEOUT).await;
        drop(held);
        // Poll only after both the lock and timeout are ready. This exercises
        // the race regardless of OS timer granularity or task poll ordering.
        assert_eq!(
            admission.poll(),
            std::task::Poll::Ready(Admission::Unavailable)
        );
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn expired_admission_cannot_publish_even_when_state_is_ready() {
        let (sender, mut receiver) = channel();
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            refresh_requests: Some(sender),
            ..ServerState::default()
        }));
        assert_eq!(
            admit(Provider::Codex, &state, Instant::now()).await,
            Admission::Unavailable
        );
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test(start_paused = true)]
    async fn admission_does_not_accept_a_reply_after_deadline() {
        let (sender, mut receiver) = channel();
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            refresh_requests: Some(sender),
            ..ServerState::default()
        }));
        let deadline = Instant::now() + ADMISSION_TIMEOUT;
        let mut admission = tokio_test::task::spawn(admit(Provider::Codex, &state, deadline));
        assert!(admission.poll().is_pending());
        let request = receiver.try_recv().unwrap();
        assert!(request.is_pending());
        tokio::time::advance(ADMISSION_TIMEOUT).await;
        assert!(!request.is_pending());
        request.reply.send(Admission::Scheduled).unwrap();
        assert_eq!(
            admission.poll(),
            std::task::Poll::Ready(Admission::Unavailable)
        );
        assert!(receiver.try_recv().is_err());
    }

    #[tokio::test]
    async fn refresh_validation_and_full_queue_do_not_schedule_work() {
        let (sender, mut receiver) = channel();
        let state = Arc::new(RwLock::new(ServerState {
            providers: vec![Provider::Codex],
            refresh_requests: Some(sender.clone()),
            ..ServerState::default()
        }));
        assert_eq!(
            response(&Method::GET, "/usage/codex/refresh", None, &state)
                .await
                .unwrap()
                .status(),
            StatusCode::METHOD_NOT_ALLOWED
        );
        assert_eq!(
            response(&Method::POST, "/usage/missing/refresh", None, &state)
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            response(&Method::POST, "/usage/claude/refresh", None, &state)
                .await
                .unwrap()
                .status(),
            StatusCode::NOT_FOUND
        );
        assert_eq!(
            response(
                &Method::POST,
                "/usage/codex/refresh",
                Some("force=true"),
                &state
            )
            .await
            .unwrap()
            .status(),
            StatusCode::BAD_REQUEST
        );
        assert!(receiver.try_recv().is_err());
        for _ in 0..QUEUE_CAPACITY {
            let (reply, _) = oneshot::channel();
            sender
                .try_send(RefreshRequest {
                    provider: Provider::Codex,
                    deadline: Instant::now() + ADMISSION_TIMEOUT,
                    reply,
                })
                .unwrap();
        }
        assert_eq!(
            response(&Method::POST, "/usage/codex/refresh", None, &state)
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
        receiver.close();
        assert_eq!(
            response(&Method::POST, "/usage/codex/refresh", None, &state)
                .await
                .unwrap()
                .status(),
            StatusCode::SERVICE_UNAVAILABLE
        );
    }

    #[test]
    fn provider_cooldowns_have_retry_headers_and_distinct_failure_status() {
        for (rate_limited, status) in [
            (true, StatusCode::TOO_MANY_REQUESTS),
            (false, StatusCode::SERVICE_UNAVAILABLE),
        ] {
            let response = admission_response(
                Provider::Codex,
                Admission::Cooldown {
                    seconds: 47,
                    rate_limited,
                },
            );
            assert_eq!(response.status(), status);
            assert_eq!(response.headers()[hyper::header::RETRY_AFTER], "47");
        }
    }
}
