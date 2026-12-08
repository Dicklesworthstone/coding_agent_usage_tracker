//! Durable detections read by bounded native workers, never by async dispatch.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::Utc;
use hyper::header::RETRY_AFTER;
use hyper::{Response, StatusCode};
use serde_json::{Value, json};
use tokio::sync::{Semaphore, oneshot};

use super::{ApiBody, json_response, reads};
use crate::core::alert_query::{self, AlertQuery};
use crate::storage::AppPaths;

static WORKERS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| Arc::new(Semaphore::new(4)));
const DEADLINE: Duration = Duration::from_secs(10);

pub(super) async fn response(query: Option<&str>) -> Response<ApiBody> {
    let parameters = match reads::query_parameters(
        query,
        &[
            "family", "provider", "account", "kind", "since", "until", "limit", "cursor",
        ],
    ) {
        Ok(parameters) => parameters,
        Err(error) => return error.response(),
    };
    let mut values = serde_json::Map::new();
    for (key, value) in parameters {
        let value = if key == "limit" {
            let Ok(limit) = value.parse::<u16>() else {
                return json_response(
                    StatusCode::BAD_REQUEST,
                    &json!({"error": "Alert limit must be an integer from 1 through 1000"}),
                );
            };
            json!(limit)
        } else {
            Value::String(value)
        };
        values.insert(key, value);
    }
    let request = serde_json::from_value::<AlertQuery>(Value::Object(values))
        .map_err(|error| error.to_string())
        .and_then(|query| query.resolve(Utc::now()).map_err(|error| error.to_string()));
    let request = match request {
        Ok(request) => request,
        Err(error) => return json_response(StatusCode::BAD_REQUEST, &json!({"error": error})),
    };
    let Ok(permit) = Arc::clone(&WORKERS).try_acquire_owned() else {
        return unavailable("Alert history workers are busy", "alert_history_busy");
    };
    let path = AppPaths::new().history_db_file();
    let (sender, receiver) = oneshot::channel();
    let spawned = std::thread::Builder::new()
        .name("caut-http-alerts".into())
        .spawn(move || {
            // The detached thread retains its permit after HTTP cancellation or a
            // response timeout. Tokio shutdown never joins a blocked SQLite read.
            let _permit = permit;
            let result = alert_query::read(&path, &request, "daemon")
                .and_then(|page| serde_json::to_value(page).map_err(crate::error::CautError::from));
            let _ = sender.send(result);
        });
    if spawned.is_err() {
        return unavailable(
            "Cannot start alert history worker",
            "alert_history_unavailable",
        );
    }
    match tokio::time::timeout(DEADLINE, receiver).await {
        Ok(Ok(Ok(page))) => json_response(StatusCode::OK, &page),
        Ok(Ok(Err(_))) => unavailable(
            "Alert history is unavailable or contains invalid saved data",
            "alert_history_unavailable",
        ),
        Ok(Err(_)) => unavailable(
            "Alert history worker ended without a result",
            "alert_history_unavailable",
        ),
        Err(_) => unavailable(
            "Alert history read exceeded its response deadline",
            "alert_history_deadline",
        ),
    }
}

fn unavailable(message: &str, code: &str) -> Response<ApiBody> {
    let mut response = json_response(
        StatusCode::SERVICE_UNAVAILABLE,
        &json!({
            "error": message, "errorCode": code, "retryable": true,
        }),
    );
    response
        .headers_mut()
        .insert(RETRY_AFTER, hyper::header::HeaderValue::from_static("1"));
    response
}
