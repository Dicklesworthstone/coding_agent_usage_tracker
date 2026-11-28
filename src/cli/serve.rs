//! Background HTTP server for programmatic queries.
//!
//! The server monitors installed provider logins, captures account-aware
//! history on both a timer and credential changes, and exposes cached data.

use std::net::SocketAddr;
use std::sync::Arc;

use http_body_util::Full;
use hyper::body::Bytes;
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Serialize;
use tokio::net::TcpListener;
use tokio::sync::RwLock;
use tokio::time::{Duration, interval};

use crate::cli::args::ServeArgs;
use crate::cli::usage::{fetch_local_usage_with_trigger, resolve_usage_providers};
use crate::core::credential_watcher::{CredentialWatcher, WatchEvent};
use crate::core::models::ProviderPayload;
use crate::error::{CautError, Result};
use crate::storage::history::AccountUsageSummary;
use crate::storage::multi_account::SnapshotTrigger;
use crate::storage::{AppPaths, HistoryStore};

/// Cached observations shared between refreshes and HTTP handlers.
#[derive(Debug, Clone, Default)]
struct ServerState {
    payloads: Vec<ProviderPayload>,
    errors: Vec<String>,
    last_refresh: Option<chrono::DateTime<chrono::Utc>>,
    refresh_count: u64,
    accounts: Vec<AccountUsageSummary>,
    credential_watches: usize,
    last_credential_change: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct HealthResponse {
    status: &'static str,
    version: &'static str,
    uptime_seconds: u64,
    last_refresh: Option<chrono::DateTime<chrono::Utc>>,
    refresh_count: u64,
    cached_providers: usize,
    cached_errors: usize,
    credential_watches: usize,
    last_credential_change: Option<chrono::DateTime<chrono::Utc>>,
}

#[derive(Debug, Serialize)]
#[serde(rename_all = "camelCase")]
struct ServerInfo {
    pid: u32,
    bind: String,
    port: u16,
    started_at: chrono::DateTime<chrono::Utc>,
}

/// Record the actual listener address, including an OS-assigned port.
fn write_server_info(args: &ServeArgs, paths: &AppPaths, addr: SocketAddr) -> Result<()> {
    let info = ServerInfo {
        pid: std::process::id(),
        bind: addr.ip().to_string(),
        port: addr.port(),
        started_at: chrono::Utc::now(),
    };
    let info_path = args
        .pid_file
        .clone()
        .unwrap_or_else(|| paths.data.join("caut-server.json"));
    if let Some(parent) = info_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    crate::storage::cache::write(&info_path, &info)?;
    tracing::info!(path = %info_path.display(), "Server info written");
    Ok(())
}

async fn handle_request<B: Send>(
    req: Request<B>,
    state: Arc<RwLock<ServerState>>,
    started_at: std::time::Instant,
) -> std::result::Result<Response<Full<Bytes>>, std::convert::Infallible> {
    let path = req.uri().path().to_string();
    let method = req.method().clone();
    tracing::debug!(%method, %path, "Handling request");

    let response = match (method, path.as_str()) {
        (Method::GET, "/usage") => {
            let state = state.read().await;
            let output = crate::core::models::RobotOutput::usage(
                state.payloads.clone(),
                state.errors.clone(),
            );
            drop(state);
            json_response(StatusCode::OK, &output)
        }
        (Method::GET, "/accounts") => {
            let state = state.read().await;
            json_response(
                StatusCode::OK,
                &serde_json::json!({
                    "schemaVersion": "caut.v1",
                    "generatedAt": chrono::Utc::now(),
                    "accounts": state.accounts,
                    "lastRefresh": state.last_refresh,
                    "errors": state.errors,
                }),
            )
        }
        (Method::GET, "/cost") => match fetch_cost_data().await {
            Ok(json) => ok_raw_json(json),
            Err(error) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": error.to_string() }),
            ),
        },
        (Method::GET, "/session") => match fetch_session_data().await {
            Ok(json) => ok_raw_json(json),
            Err(error) => json_response(
                StatusCode::INTERNAL_SERVER_ERROR,
                &serde_json::json!({ "error": error.to_string() }),
            ),
        },
        (Method::GET, "/health") => {
            let state = state.read().await;
            json_response(StatusCode::OK, &health_response(&state, started_at))
        }
        (Method::GET, "/") => json_response(
            StatusCode::OK,
            &serde_json::json!({
                "endpoints": [
                    { "path": "/usage", "method": "GET", "description": "Cached provider usage" },
                    { "path": "/accounts", "method": "GET", "description": "Last observation of each monitored account" },
                    { "path": "/cost", "method": "GET", "description": "Local cost scan" },
                    { "path": "/session", "method": "GET", "description": "Recent session costs" },
                    { "path": "/health", "method": "GET", "description": "Server and monitoring health" }
                ],
                "version": env!("CARGO_PKG_VERSION"),
            }),
        ),
        _ => json_response(
            StatusCode::NOT_FOUND,
            &serde_json::json!({ "error": "not found", "path": path }),
        ),
    };
    Ok(response)
}

fn health_response(state: &ServerState, started_at: std::time::Instant) -> HealthResponse {
    HealthResponse {
        status: if !state.errors.is_empty() {
            "degraded"
        } else if state.last_refresh.is_none() {
            "starting"
        } else {
            "ok"
        },
        version: env!("CARGO_PKG_VERSION"),
        uptime_seconds: started_at.elapsed().as_secs(),
        last_refresh: state.last_refresh,
        refresh_count: state.refresh_count,
        cached_providers: state.payloads.len(),
        cached_errors: state.errors.len(),
        credential_watches: state.credential_watches,
        last_credential_change: state.last_credential_change,
    }
}

fn json_response<T: Serialize>(status: StatusCode, body: &T) -> Response<Full<Bytes>> {
    let json = serde_json::to_string(body)
        .unwrap_or_else(|_| r#"{"error":"serialization failed"}"#.to_string());
    Response::builder()
        .status(status)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(json)))
        .expect("response builder should not fail")
}

fn ok_raw_json(json: String) -> Response<Full<Bytes>> {
    Response::builder()
        .status(StatusCode::OK)
        .header("Content-Type", "application/json")
        .body(Full::new(Bytes::from(json)))
        .expect("response builder should not fail")
}

async fn fetch_cost_data() -> Result<String> {
    use crate::core::cost_scanner::CostScanner;
    use crate::core::models::RobotOutput;
    use crate::core::provider::ProviderSelection;

    let providers: Vec<_> = ProviderSelection::default()
        .providers()
        .into_iter()
        .filter(|provider| provider.supports_cost_scan())
        .collect();
    let scanner = CostScanner::new();
    let mut results = Vec::new();
    let mut errors = Vec::new();
    for provider in &providers {
        match scanner.scan(*provider, false).await {
            Ok(payload) => results.push(payload),
            Err(error) => errors.push(format!("{}: {error}", provider.cli_name())),
        }
    }
    serde_json::to_string(&RobotOutput::cost(results, errors))
        .map_err(|error| CautError::Config(format!("Failed to serialize cost data: {error}")))
}

async fn fetch_session_data() -> Result<String> {
    use crate::cli::args::SessionArgs;
    let output = crate::cli::session::build_session_output(&SessionArgs::default())?;
    serde_json::to_string(&output)
        .map_err(|error| CautError::Config(format!("Failed to serialize session data: {error}")))
}

/// CLI, daemon and MCP observations share the same persistence implementation.
async fn refresh_state(
    usage_args: &crate::cli::args::UsageArgs,
    state: &Arc<RwLock<ServerState>>,
    trigger: SnapshotTrigger,
) {
    match fetch_local_usage_with_trigger(usage_args, trigger).await {
        Ok(results) => {
            let accounts = HistoryStore::open(&AppPaths::new().history_db_file())
                .and_then(|store| store.get_account_summaries());
            let mut state = state.write().await;
            state.payloads = results.payloads;
            state.errors = results.errors;
            state.last_refresh = Some(chrono::Utc::now());
            state.refresh_count += 1;
            match accounts {
                Ok(accounts) => state.accounts = accounts,
                Err(error) => tracing::warn!("Account history unavailable: {error}"),
            }
        }
        Err(error) => {
            tracing::warn!("Usage refresh failed: {error}");
            state.write().await.errors = vec![error.to_string()];
        }
    }
}

/// Token rotations also need a fetch because opaque credentials omit identity.
fn credential_refresh(watcher: &CredentialWatcher) -> Option<SnapshotTrigger> {
    let mut trigger = None;
    while let Ok(event) = watcher.try_recv() {
        match event {
            WatchEvent::AccountSwitch { provider, .. } => {
                tracing::info!(
                    provider = provider.cli_name(),
                    "Refreshing switched account"
                );
                trigger = Some(SnapshotTrigger::Switch);
            }
            WatchEvent::TokenRefresh { .. } | WatchEvent::CredentialsRemoved { .. } => {
                trigger.get_or_insert(SnapshotTrigger::Periodic);
            }
            WatchEvent::Error { message, .. } => tracing::warn!("Credential watcher: {message}"),
        }
    }
    trigger
}

/// Serialize timer and credential refreshes to avoid out-of-order cache writes.
/// The first timer tick fetches immediately while HTTP health remains available.
fn spawn_refresh_task(
    state: Arc<RwLock<ServerState>>,
    refresh_interval: Duration,
    usage_args: crate::cli::args::UsageArgs,
    watcher: Option<CredentialWatcher>,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = interval(refresh_interval);
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        let mut changes = interval(Duration::from_millis(200));
        changes.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            let trigger = tokio::select! {
                _ = ticker.tick() => SnapshotTrigger::Periodic,
                _ = changes.tick() => {
                    let Some(trigger) = watcher.as_ref().and_then(credential_refresh) else {
                        continue;
                    };
                    state.write().await.last_credential_change = Some(chrono::Utc::now());
                    trigger
                }
            };
            refresh_state(&usage_args, &state, trigger).await;
        }
    })
}

async fn wait_for_shutdown() {
    #[cfg(unix)]
    if let Ok(mut terminate) =
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
    {
        tokio::select! {
            _ = tokio::signal::ctrl_c() => {},
            _ = terminate.recv() => {},
        }
        return;
    }
    let _ = tokio::signal::ctrl_c().await;
}

fn spawn_shutdown_handler(
    pid_file: Option<std::path::PathBuf>,
    paths: AppPaths,
) -> tokio::sync::oneshot::Receiver<()> {
    let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
    tokio::spawn(async move {
        wait_for_shutdown().await;
        let info_path = pid_file.unwrap_or_else(|| paths.data.join("caut-server.json"));
        // An older instance must not remove a newer server's discovery file.
        let owned = std::fs::read_to_string(&info_path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .and_then(|info| info.get("pid").and_then(serde_json::Value::as_u64))
            == Some(u64::from(std::process::id()));
        if owned {
            let _ = std::fs::remove_file(&info_path);
        }
        let _ = shutdown_tx.send(());
    });
    shutdown_rx
}

async fn accept_loop(
    listener: TcpListener,
    state: Arc<RwLock<ServerState>>,
    started_at: std::time::Instant,
    mut shutdown_rx: tokio::sync::oneshot::Receiver<()>,
) {
    loop {
        tokio::select! {
            result = listener.accept() => {
                match result {
                    Ok((stream, peer_addr)) => {
                        let state = Arc::clone(&state);
                        tokio::spawn(async move {
                            let io = TokioIo::new(stream);
                            let service = service_fn(move |req| {
                                handle_request(req, Arc::clone(&state), started_at)
                            });
                            if let Err(error) = http1::Builder::new()
                                .serve_connection(io, service)
                                .await
                            {
                                tracing::warn!(%peer_addr, %error, "Connection error");
                            }
                        });
                    }
                    Err(error) => tracing::warn!(%error, "Accept error"),
                }
            }
            _ = &mut shutdown_rx => break,
        }
    }
}

/// Start the HTTP server with local-login monitoring.
///
/// # Errors
/// Returns an error for invalid configuration or if the listener or discovery
/// file cannot be created. Provider failures remain visible through the API.
pub async fn execute(args: &ServeArgs) -> Result<()> {
    if args.interval == 0 {
        return Err(CautError::Config(
            "Refresh interval must be greater than 0 seconds".into(),
        ));
    }
    let usage_args = args.to_usage_args();
    usage_args.validate()?;
    let providers = resolve_usage_providers(&usage_args)?;
    let paths = AppPaths::new();
    paths.ensure_dirs()?;
    let ip = args
        .bind
        .parse()
        .map_err(|error| CautError::Config(format!("Invalid bind address: {error}")))?;
    let addr = SocketAddr::new(ip, args.port);
    let listener = TcpListener::bind(addr)
        .await
        .map_err(|error| CautError::Config(format!("Failed to bind to {addr}: {error}")))?;
    let addr = listener.local_addr()?;
    write_server_info(args, &paths, addr)?;

    let watcher = match CredentialWatcher::new() {
        Ok(mut watcher) => {
            for provider in providers {
                if let Err(error) = watcher.watch_provider(provider) {
                    tracing::warn!(
                        provider = provider.cli_name(),
                        "Cannot watch credentials: {error}"
                    );
                }
            }
            Some(watcher)
        }
        Err(error) => {
            tracing::warn!("Credential watching unavailable; using periodic refreshes: {error}");
            None
        }
    };
    let state = Arc::new(RwLock::new(ServerState {
        credential_watches: watcher.as_ref().map_or(0, CredentialWatcher::watch_count),
        accounts: HistoryStore::open(&paths.history_db_file())
            .and_then(|store| store.get_account_summaries())
            .unwrap_or_default(),
        ..Default::default()
    }));
    let started_at = std::time::Instant::now();
    eprintln!("caut server listening on http://{addr}");
    eprintln!("Endpoints: /usage /accounts /cost /session /health");
    let refresh_task = spawn_refresh_task(
        Arc::clone(&state),
        Duration::from_secs(args.interval),
        usage_args,
        watcher,
    );
    let shutdown_rx = spawn_shutdown_handler(args.pid_file.clone(), paths);
    accept_loop(listener, state, started_at, shutdown_rx).await;
    refresh_task.abort();
    let _ = refresh_task.await;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;
    use http_body_util::BodyExt;

    #[test]
    fn health_distinguishes_startup_success_and_failure() {
        let start = std::time::Instant::now();
        let mut state = ServerState::default();
        assert_eq!(health_response(&state, start).status, "starting");
        state.last_refresh = Some(chrono::Utc::now());
        assert_eq!(health_response(&state, start).status, "ok");
        state.errors.push("provider unavailable".into());
        assert_eq!(health_response(&state, start).status, "degraded");
    }

    #[tokio::test]
    async fn zero_interval_is_a_configuration_error() {
        let args = ServeArgs::parse_from(["serve", "--interval", "0"]);
        assert!(matches!(execute(&args).await, Err(CautError::Config(_))));
    }

    #[tokio::test]
    async fn server_discovery_records_the_assigned_port() {
        let temp = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut args = ServeArgs::parse_from(["serve", "--port", "0"]);
        args.pid_file = Some(temp.path().join("server.json"));
        write_server_info(&args, &AppPaths::new(), addr).unwrap();
        let info: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(args.pid_file.unwrap()).unwrap())
                .unwrap();
        assert_ne!(addr.port(), 0);
        assert_eq!(info["port"].as_u64(), Some(u64::from(addr.port())));
    }

    #[tokio::test]
    async fn health_responds_before_provider_fetch_completes() {
        let response = handle_request(
            Request::builder().uri("/health").body(()).unwrap(),
            Arc::new(RwLock::new(ServerState::default())),
            std::time::Instant::now(),
        )
        .await
        .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert!(
            response
                .headers()
                .get("access-control-allow-origin")
                .is_none()
        );
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let body: serde_json::Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(body["status"], "starting");
        assert_eq!(body["credentialWatches"], 0);
    }
}
