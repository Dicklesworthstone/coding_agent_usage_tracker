//! `caut mcp`: a Model Context Protocol server on stdio.
//!
//! Lets MCP-aware agents (Claude Code, Codex, Cursor, ...) query usage
//! mid-task instead of shelling out and parsing CLI output:
//!
//! ```text
//! claude mcp add caut -- caut mcp
//! ```
//!
//! Transport: newline-delimited JSON-RPC 2.0 on stdin/stdout. Logs go to
//! stderr, so stdout carries protocol messages only.
//!
//! Tools: `caut_usage_status`, `caut_recommend_account`,
//! `caut_switch_account`, `caut_forecast`, `caut_cost`, `caut_budget`, `caut_history`,
//! `caut_report`, `caut_alerts`, `caut_account_analytics`.
//! Resources expose provider metadata and stored account observations.
//! Subscriptions observe local persistence only; they never fetch provider APIs.

mod local_work;

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use chrono::{DateTime, Utc};
use futures::{StreamExt, stream};
use rusqlite::{Connection, OpenFlags};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::task::{AbortHandle, Id, JoinError, JoinSet};
use tokio::time::Duration;

use self::local_work::{LocalWork, WorkError};
use crate::cli::args::UsageArgs;
use crate::cli::rotation::{self, DEFAULT_MIN_REMAINING, ranked_accounts};
use crate::cli::usage::{UsageReadSelection, UsageResults, fetch_usage, usage_read_selections};
use crate::core::alert_query::{self, AlertQuery};
use crate::core::cost_scanner::CostScanner;
use crate::core::models::{ProviderPayload, RateWindow, RobotOutput, UsageCacheInfo};
use crate::core::prediction::{
    UsageForecasts, UsagePace, forecast_account_primary, forecast_account_secondary,
    forecast_account_tertiary, forecast_additional_quotas,
    forecast_from_store as shared_forecast_from_store, load_usage_history,
};
#[cfg(test)]
use crate::core::prediction::{UsageHistorySample, forecast_payload as shared_forecast_payload};
use crate::core::provider::{Provider, ProviderSelection};
use crate::core::report::{self, ReportQuery};
use crate::error::{CautError, Result};
use crate::storage::cache::{DEFAULT_OFFLINE_TTL_SECS, OfflineCache};
use crate::storage::history::AccountUsageSummary;
use crate::storage::multi_account::{MultiAccountDb, UsageSnapshotRecord};
use crate::storage::paths::AppPaths;
use crate::storage::token_accounts::TokenAccountStore;
use crate::storage::{HistoryStore, StoredSnapshot};

/// Protocol revisions this server speaks, newest first.
const SUPPORTED_PROTOCOL_VERSIONS: &[&str] = &["2025-06-18", "2025-03-26", "2024-11-05"];

/// Usage at or above which an account is reported as `warning`.
const WARNING_PERCENT: f64 = 75.0;

/// Usage at or above which an account is reported as `critical`.
const CRITICAL_PERCENT: f64 = 90.0;

/// Bound per-client resource subscriptions and unfinished input messages.
const MAX_SUBSCRIPTIONS: usize = 128;
const MAX_TOOL_CALLS: usize = 8;
const MAX_MESSAGE_BYTES: usize = 1024 * 1024;
const RESOURCE_POLL_INTERVAL: Duration = Duration::from_secs(1);
const EOF_DRAIN_TIMEOUT: Duration = Duration::from_secs(2);

type ProtocolResult<T> = std::result::Result<T, (i64, String)>;

/// JSON-RPC error codes.
mod code {
    pub const PARSE_ERROR: i64 = -32700;
    pub const INVALID_REQUEST: i64 = -32600;
    pub const METHOD_NOT_FOUND: i64 = -32601;
    pub const INVALID_PARAMS: i64 = -32602;
    pub const INTERNAL_ERROR: i64 = -32603;
    pub const SERVER_BUSY: i64 = -32000;
    pub const REQUEST_TIMEOUT: i64 = -32001;
    pub const RESOURCE_NOT_FOUND: i64 = -32002;
}

/// Run the MCP server until stdin closes.
///
/// # Errors
/// Returns an error if the transport cannot be read or written.
pub async fn execute() -> Result<()> {
    let server = McpServer::new(AppPaths::new().token_accounts_file());
    tracing::info!("caut MCP server listening on stdio");
    serve_transport(server, tokio::io::stdin(), tokio::io::stdout()).await
}

/// One writer owns stdout, so notifications cannot interleave with responses.
/// Fixed-size reads are cancellation-safe even when a client pauses mid-line.
async fn serve_transport<R: AsyncRead + Unpin, W: AsyncWrite + Unpin>(
    server: McpServer,
    mut input: R,
    mut output: W,
) -> Result<()> {
    let mut ticker = tokio::time::interval(RESOURCE_POLL_INTERVAL);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut buffer = MessageBuffer::default();
    let mut chunk = [0_u8; 8192];
    let server = Arc::new(server);
    let mut calls = PendingCalls::default();
    let mut resource_polls = JoinSet::new();
    let mut eof = false;
    let mut eof_deadline = None;
    while !eof || !calls.tasks.is_empty() {
        tokio::select! {
            received = input.read(&mut chunk), if !eof => {
                let received = received?;
                if received == 0 {
                    eof = true;
                    eof_deadline = Some(tokio::time::Instant::now() + EOF_DRAIN_TIMEOUT);
                    resource_polls.abort_all();
                    if let Some(line) = buffer.finish()
                        && let Some(response) = calls.receive(&server, line).await
                    {
                        write_message(&mut output, &response).await?;
                    }
                }
                for byte in &chunk[..received] {
                    if let Some(line) = buffer.push(*byte)
                        && let Some(response) = calls.receive(&server, line).await
                    {
                        write_message(&mut output, &response).await?;
                    }
                }
            }
            Some(result) = calls.tasks.join_next_with_id(), if !calls.tasks.is_empty() => {
                if let Some(response) = calls.complete(result) {
                    write_message(&mut output, &response).await?;
                }
            }
            _ = ticker.tick(), if !eof => {
                if resource_polls.is_empty() && server.has_subscriptions() {
                    let server = Arc::clone(&server);
                    resource_polls.spawn(async move { server.poll_resources(Utc::now()).await });
                }
            }
            Some(Ok(updates)) = resource_polls.join_next(), if !eof && !resource_polls.is_empty() => {
                for notification in server.publish_resource_updates(updates) {
                    write_message(&mut output, &notification).await?;
                }
            }
            () = async {
                if let Some(deadline) = eof_deadline {
                    tokio::time::sleep_until(deadline).await;
                } else {
                    std::future::pending::<()>().await;
                }
            }, if eof => {
                for response in calls.expire() {
                    write_message(&mut output, &response).await?;
                }
                break;
            }
        }
    }
    Ok(())
}

#[derive(Default)]
struct MessageBuffer {
    bytes: Vec<u8>,
    discarding: bool,
}

impl MessageBuffer {
    fn push(&mut self, byte: u8) -> Option<std::result::Result<String, &'static str>> {
        if byte == b'\n' {
            let line = self.finish();
            self.discarding = false;
            return line;
        }
        if self.discarding {
            return None;
        }
        if self.bytes.len() == MAX_MESSAGE_BYTES {
            self.bytes.clear();
            self.discarding = true;
            return Some(Err("MCP message exceeds the 1 MiB limit"));
        }
        self.bytes.push(byte);
        None
    }

    fn finish(&mut self) -> Option<std::result::Result<String, &'static str>> {
        if self.discarding || self.bytes.is_empty() {
            return None;
        }
        Some(
            String::from_utf8(std::mem::take(&mut self.bytes))
                .map_err(|_| "MCP messages must contain valid UTF-8"),
        )
    }
}

/// Only the transport owns pending request IDs and writes replies. Short control
/// operations, including changes to the active account, stay in receive order.
#[derive(Default)]
struct PendingCalls {
    tasks: JoinSet<CallResponse>,
    requests: HashMap<Id, PendingRequest>,
    batches: HashMap<u64, PendingBatch>,
    next_batch: u64,
}

struct PendingRequest {
    id: Value,
    tool: bool,
    handle: AbortHandle,
    cancelled: bool,
    batch: Option<u64>,
    subscription: Option<SubscriptionRead>,
}

enum CallResponse {
    Message(Option<Value>),
    Subscription(ProtocolResult<String>),
}

#[derive(Default)]
struct PendingBatch {
    responses: Vec<Value>,
    remaining: usize,
}

/// Classify the envelope before reserving subscriptions, cancelling work, or
/// dispatching a tool. MCP request IDs are strings or integers.
enum Incoming {
    Request {
        id: Value,
        method: String,
        params: Value,
    },
    Cancel(Value),
    Ignore,
}

fn invalid_request() -> Value {
    error_response(
        &Value::Null,
        code::INVALID_REQUEST,
        "Invalid JSON-RPC request",
    )
}

impl Incoming {
    fn parse(message: Value) -> std::result::Result<Self, Value> {
        let Value::Object(mut fields) = message else {
            return Err(invalid_request());
        };
        if fields.get("jsonrpc").and_then(Value::as_str) != Some("2.0") {
            return Err(invalid_request());
        }
        let id = fields.remove("id");
        if id
            .as_ref()
            .is_some_and(|id| !(id.is_string() || id.is_i64() || id.is_u64()))
        {
            return Err(invalid_request());
        }
        if fields.contains_key("result") || fields.contains_key("error") {
            // We never issue server requests. Do not reply to client responses.
            return if !fields.contains_key("method") && id.is_some() {
                Ok(Self::Ignore)
            } else {
                Err(invalid_request())
            };
        }
        let Some(Value::String(method)) = fields.remove("method") else {
            return Err(invalid_request());
        };
        let params = fields.remove("params");
        let Some(id) = id else {
            if method == "notifications/cancelled"
                && let Some(request_id) =
                    params.and_then(|mut p| p.as_object_mut()?.remove("requestId"))
            {
                return Ok(Self::Cancel(request_id));
            }
            return Ok(Self::Ignore);
        };
        if params.as_ref().is_some_and(|params| !params.is_object()) {
            return Err(error_response(
                &id,
                code::INVALID_PARAMS,
                "MCP params must be an object",
            ));
        }
        Ok(Self::Request {
            id,
            method,
            params: params.unwrap_or(Value::Null),
        })
    }
}

impl PendingCalls {
    async fn receive(
        &mut self,
        server: &Arc<McpServer>,
        line: std::result::Result<String, &'static str>,
    ) -> Option<Value> {
        let message = match line {
            Ok(line) if line.trim().is_empty() => return None,
            Ok(line) => serde_json::from_str(&line).map_err(|e| format!("Parse error: {e}")),
            Err(message) => Err(message.to_owned()),
        };
        let message = match message {
            Ok(message) => message,
            Err(error) => return Some(error_response(&Value::Null, code::PARSE_ERROR, &error)),
        };
        if let Value::Array(messages) = message {
            if messages.is_empty() {
                return Some(invalid_request());
            }
            let batch_id = self.next_batch;
            self.next_batch = self.next_batch.wrapping_add(1);
            let mut batch = PendingBatch::default();
            for message in messages {
                if let Some(response) = self.submit(server, message, Some(batch_id)).await {
                    batch.responses.push(response);
                }
            }
            batch.remaining = self
                .requests
                .values()
                .filter(|request| request.batch == Some(batch_id))
                .count();
            if batch.remaining > 0 {
                self.batches.insert(batch_id, batch);
                None
            } else {
                (!batch.responses.is_empty()).then_some(Value::Array(batch.responses))
            }
        } else {
            self.submit(server, message, None).await
        }
    }

    async fn submit(
        &mut self,
        server: &Arc<McpServer>,
        message: Value,
        batch: Option<u64>,
    ) -> Option<Value> {
        let (id, method, params) = match Incoming::parse(message) {
            Ok(Incoming::Request { id, method, params }) => (id, method, params),
            Ok(Incoming::Ignore) => return None,
            Ok(Incoming::Cancel(id)) => {
                if let Some(request) = self.requests.values_mut().find(|request| request.id == id) {
                    request.cancelled = true;
                    request.handle.abort();
                }
                return None;
            }
            Err(error) => return Some(error),
        };
        if self.requests.values().any(|request| request.id == id) {
            return Some(error_response(
                &Value::Null,
                code::INVALID_REQUEST,
                "Request ID is already in use",
            ));
        }
        let tool = method == "tools/call";
        let concurrent_tool = tool
            && matches!(
                params.get("name").and_then(Value::as_str),
                Some(
                    "caut_usage_status"
                        | "caut_recommend_account"
                        | "caut_forecast"
                        | "caut_cost"
                        | "caut_budget"
                        | "caut_history"
                        | "caut_report"
                        | "caut_alerts"
                        | "caut_account_analytics"
                )
            );
        let resource_request = matches!(method.as_str(), "resources/read" | "resources/subscribe");
        if !concurrent_tool && !resource_request {
            return Some(server.dispatch(&id, &method, &params).await);
        }
        if self.tasks.len() >= MAX_TOOL_CALLS {
            return Some(error_response(
                &id,
                code::SERVER_BUSY,
                "Too many concurrent requests",
            ));
        }
        // Reserve subscriptions while receiving messages, before spawning a
        // read. A subsequent unsubscribe must invalidate this exact request,
        // even if the worker has not had a chance to run yet.
        let subscription = if method == "resources/subscribe" {
            match server.prepare_subscription(&params) {
                Ok(Some(subscription)) => Some(subscription),
                Ok(None) => return Some(protocol_response(&id, Ok(json!({})))),
                Err(error) => return Some(protocol_response(&id, Err(error))),
            }
        } else {
            None
        };
        let response_id = id.clone();
        let server = Arc::clone(server);
        let resource = subscription.as_ref().map(|read| read.resource.clone());
        let handle = self.tasks.spawn(async move {
            if let Some(resource) = resource {
                CallResponse::Subscription(server.read_subscription(resource).await)
            } else {
                CallResponse::Message(Some(server.dispatch(&response_id, &method, &params).await))
            }
        });
        self.requests.insert(
            handle.id(),
            PendingRequest {
                id,
                tool,
                handle,
                cancelled: false,
                batch,
                subscription,
            },
        );
        None
    }

    fn complete(
        &mut self,
        result: std::result::Result<(Id, CallResponse), JoinError>,
    ) -> Option<Value> {
        let task_id = match &result {
            Ok((id, _)) => *id,
            Err(error) => error.id(),
        };
        let mut request = self.requests.remove(&task_id)?;
        let response = if request.cancelled {
            None
        } else {
            match result {
                Ok((_, CallResponse::Message(response))) => response,
                Ok((_, CallResponse::Subscription(revision))) => {
                    let subscription = request.subscription.take()?;
                    Some(protocol_response(
                        &request.id,
                        revision.and_then(|revision| subscription.complete(revision)),
                    ))
                }
                Err(_) => Some(error_response(
                    &request.id,
                    code::INTERNAL_ERROR,
                    "Tool call failed",
                )),
            }
        };
        self.finish(&request, response)
    }

    fn finish(&mut self, request: &PendingRequest, response: Option<Value>) -> Option<Value> {
        let Some(batch_id) = request.batch else {
            return response;
        };
        let batch = self.batches.get_mut(&batch_id)?;
        batch.responses.extend(response);
        batch.remaining -= 1;
        if batch.remaining > 0 {
            return None;
        }
        let responses = self.batches.remove(&batch_id)?.responses;
        (!responses.is_empty()).then_some(Value::Array(responses))
    }

    /// Closed input cannot cancel requests later. Give normal piped requests a
    /// short drain, then explicitly finish the rest without joining native I/O.
    fn expire(&mut self) -> Vec<Value> {
        self.tasks.abort_all();
        let pending: Vec<_> = self.requests.drain().map(|(_, request)| request).collect();
        let mut responses = Vec::new();
        for request in pending {
            let response = (!request.cancelled).then(|| {
                if request.tool {
                    protocol_response(
                        &request.id,
                        Ok(tool_result(
                            &json!({
                                "error": "MCP input closed before this request finished; retry with the connection open",
                                "errorCode": "input_closed_deadline",
                                "retryable": true,
                            }),
                            true,
                        )),
                    )
                } else {
                    error_response(
                        &request.id,
                        code::REQUEST_TIMEOUT,
                        "MCP input closed before this request finished",
                    )
                }
            });
            responses.extend(self.finish(&request, response));
        }
        responses
    }
}

async fn write_message<W: AsyncWrite + Unpin>(output: &mut W, message: &Value) -> Result<()> {
    let mut text = message.to_string();
    text.push('\n');
    output.write_all(text.as_bytes()).await?;
    output.flush().await?;
    Ok(())
}

fn protocol_response(id: &Value, result: ProtocolResult<Value>) -> Value {
    match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => error_response(id, code, &message),
    }
}

/// The protocol handler, independent of the transport.
#[derive(Clone)]
pub struct McpServer {
    token_accounts_path: PathBuf,
    history_path: PathBuf,
    subscriptions: Arc<Mutex<BTreeMap<String, ResourceSubscription>>>,
    local_work: LocalWork,
}

impl McpServer {
    /// A server that manages token accounts at `token_accounts_path`.
    #[must_use]
    pub fn new(token_accounts_path: PathBuf) -> Self {
        Self {
            token_accounts_path,
            history_path: AppPaths::new().history_db_file(),
            subscriptions: Arc::new(Mutex::new(BTreeMap::new())),
            local_work: LocalWork::default(),
        }
    }

    /// Handle one line of input; `None` for notifications.
    pub async fn handle_line(&self, line: &str) -> Option<Value> {
        match serde_json::from_str::<Value>(line) {
            Ok(Value::Array(batch)) => {
                if batch.is_empty() {
                    return Some(invalid_request());
                }
                let mut responses = Vec::new();
                for message in batch {
                    if let Some(response) = self.handle_message(message).await {
                        responses.push(response);
                    }
                }
                (!responses.is_empty()).then_some(Value::Array(responses))
            }
            Ok(message) => self.handle_message(message).await,
            Err(e) => Some(error_response(
                &Value::Null,
                code::PARSE_ERROR,
                &format!("Parse error: {e}"),
            )),
        }
    }

    /// Handle one JSON-RPC message.
    pub async fn handle_message(&self, message: Value) -> Option<Value> {
        match Incoming::parse(message) {
            Ok(Incoming::Request { id, method, params }) => {
                Some(self.dispatch(&id, &method, &params).await)
            }
            Ok(Incoming::Ignore | Incoming::Cancel(_)) => None,
            Err(error) => Some(error),
        }
    }

    async fn dispatch(&self, id: &Value, method: &str, params: &Value) -> Value {
        let result = match method {
            "initialize" => Ok(initialize_result(params)),
            "ping" => Ok(json!({})),
            "tools/list" => Ok(json!({ "tools": tool_definitions() })),
            "tools/call" => self.call_tool(params).await,
            "resources/list" => Ok(json!({ "resources": resource_definitions() })),
            "resources/templates/list" => Ok(json!({ "resourceTemplates": resource_templates() })),
            "resources/read" => self.read_resource_async(params).await,
            "resources/subscribe" => match self.prepare_subscription(params) {
                Ok(Some(subscription)) => self
                    .read_subscription(subscription.resource.clone())
                    .await
                    .and_then(|revision| subscription.complete(revision)),
                Ok(None) => Ok(json!({})),
                Err(error) => Err(error),
            },
            "resources/unsubscribe" => self.unsubscribe_resource(params),
            "prompts/list" => Ok(json!({ "prompts": [] })),
            _ => Err((
                code::METHOD_NOT_FOUND,
                format!("Method not found: {method}"),
            )),
        };
        protocol_response(id, result)
    }

    /// `tools/call`: tool failures are results with `isError`, so the
    /// agent sees them; only a malformed call is a protocol error.
    async fn call_tool(&self, params: &Value) -> std::result::Result<Value, (i64, String)> {
        let name = params.get("name").and_then(Value::as_str).ok_or_else(|| {
            (
                code::INVALID_PARAMS,
                "tools/call needs a tool name".to_string(),
            )
        })?;
        let args = params
            .get("arguments")
            .cloned()
            .unwrap_or_else(|| json!({}));
        if !args.is_object() {
            return Err((
                code::INVALID_PARAMS,
                "Tool arguments must be an object".to_string(),
            ));
        }
        let outcome = match name {
            "caut_usage_status" => self.usage_status(&args).await,
            "caut_recommend_account" => self.recommend_account(&args).await,
            "caut_switch_account" => self.switch_account(&args),
            "caut_forecast" => self.forecast(&args).await,
            "caut_cost" => cost(&args, &self.local_work).await,
            "caut_budget" => budget(&args, &self.local_work).await,
            "caut_history" => self.history(&args).await,
            "caut_report" => periodic_report(&args, &self.local_work).await,
            "caut_alerts" => self.alerts(&args).await,
            "caut_account_analytics" => self.account_analytics(&args).await,
            _ => return Err((code::INVALID_PARAMS, format!("Unknown tool: {name}"))),
        };
        Ok(match outcome {
            Ok(value) => tool_result(&value, false),
            Err(error) => {
                let mut value = json!({ "error": error.to_string() });
                if let CautError::Other(cause) = &error
                    && let Some(work_error) = cause.downcast_ref::<WorkError>()
                {
                    value["errorCode"] = json!(work_error.error_code());
                    value["retryable"] = json!(true);
                }
                tool_result(&value, true)
            }
        })
    }

    // -------------------------------------------------------------------------
    // Tools
    // -------------------------------------------------------------------------

    async fn usage_status(&self, args: &Value) -> Result<Value> {
        let usage_args = usage_args_from_tool(args)?;
        if bool_arg(args, "prefer_daemon")?.unwrap_or(false) {
            return preferred_usage_status(&usage_args).await;
        }
        let results = fetch_usage(&usage_args).await?;
        Ok(usage_summary(&results, Utc::now()))
    }

    async fn alerts(&self, args: &Value) -> Result<Value> {
        let query: AlertQuery = serde_json::from_value(args.clone())
            .map_err(|error| CautError::Config(format!("Invalid alert arguments: {error}")))?;
        let request = query.resolve(Utc::now())?;
        let path = self.history_path.clone();
        self.local_work
            .run(move || {
                let page = alert_query::read(&path, &request, "mcp")?;
                serde_json::to_value(page).map_err(CautError::from)
            })
            .await
            .map_err(WorkError::into_tool_error)?
    }

    async fn account_analytics(&self, args: &Value) -> Result<Value> {
        use crate::cli::accounts::analytics::{AnalyticsArgs, query_json};
        use clap::{Args, FromArgMatches};

        let fields = args.as_object().ok_or_else(|| {
            CautError::Config("Account analytics arguments must be an object".into())
        })?;
        let mut options = vec!["caut_account_analytics".to_owned()];
        for (key, value) in fields {
            let option = match key.as_str() {
                "provider" | "account" | "since" | "until" | "window" | "scope" => {
                    value.as_str().map(str::to_owned)
                }
                "days" | "max_gap_minutes" | "dormant_days" => {
                    value.as_u64().map(|number| number.to_string())
                }
                "min_remaining" if value.is_number() => Some(value.to_string()),
                _ => None,
            }
            .ok_or_else(|| {
                CautError::Config(format!(
                    "Unknown or invalid account analytics argument: {key}"
                ))
            })?;
            // A selector can contain spaces, equal signs or start with a hyphen.
            // Pass each option as one value to the existing CLI parser.
            options.push(format!("--{}={option}", key.replace('_', "-")));
        }
        let matches = AnalyticsArgs::augment_args(clap::Command::new("caut_account_analytics"))
            .try_get_matches_from(options)
            .map_err(|error| CautError::Config(error.to_string()))?;
        let query = AnalyticsArgs::from_arg_matches(&matches)
            .map_err(|error| CautError::Config(error.to_string()))?;
        let path = self.history_path.clone();
        let now = Utc::now();
        self.local_work
            .run(move || query_json(&path, &query, now))
            .await
            .map_err(WorkError::into_tool_error)?
    }

    async fn history(&self, args: &Value) -> Result<Value> {
        let mut parameters = BTreeMap::new();
        let args = args
            .as_object()
            .ok_or_else(|| CautError::Config("History arguments must be an object".into()))?;
        for (key, value) in args {
            let value =
                match key.as_str() {
                    "provider" | "account" | "resolution" | "cursor" => {
                        value.as_str().map(str::to_owned).ok_or_else(|| {
                            CautError::Config(format!("History argument `{key}` must be a string"))
                        })?
                    }
                    "days" | "limit" => value
                        .as_u64()
                        .map(|number| number.to_string())
                        .ok_or_else(|| {
                            CautError::Config(format!(
                                "History argument `{key}` must be a positive integer"
                            ))
                        })?,
                    _ => {
                        return Err(CautError::Config(format!(
                            "Unknown history argument `{key}`"
                        )));
                    }
                };
            parameters.insert(key.clone(), value);
        }
        let path = self.history_path.clone();
        let mut output = self
            .local_work
            .run(move || crate::cli::serve::history::query_saved_history(&path, parameters))
            .await
            .map_err(WorkError::into_tool_error)??;
        output["meta"]["runtime"] = json!("mcp");
        Ok(output)
    }

    async fn recommend_account(&self, args: &Value) -> Result<Value> {
        let provider = required_provider(args)?;
        let min_remaining = minimum_remaining(args)?;
        let (accounts, results) = rotation::observe(provider, &self.token_accounts_path).await?;
        let active = &accounts.accounts[accounts.clamped_active_index()].label;
        Ok(recommendation(
            provider,
            &results,
            min_remaining,
            Some(active),
        ))
    }

    fn switch_account(&self, args: &Value) -> Result<Value> {
        let provider = required_provider(args)?;
        if !provider.supports_token_accounts() {
            return Err(CautError::Config(format!(
                "{} does not support token accounts",
                provider.cli_name()
            )));
        }
        let label = str_arg(args, "account")?.ok_or_else(|| {
            CautError::Config("`account` (a token account label) is required".into())
        })?;
        let (previous, active) = super::switch::AuditedSelection {
            token_path: &self.token_accounts_path,
            history_path: &self.history_path,
            provider,
            requested_label: Some(&label),
            context: crate::storage::switches::SwitchContext::manual("mcp", "use"),
        }
        .apply(
            |store| {
                let previous = store.get_active(provider).map(|a| a.label.clone());
                store.set_active(provider, &label)?;
                Ok((
                    previous,
                    store.get_active(provider).map(|a| a.label.clone()),
                ))
            },
            || {},
        )?;
        Ok(json!({
            "provider": provider.cli_name(),
            "previousAccount": previous,
            "activeAccount": active,
            "note": "caut now uses this token account by default for this provider. \
                     It does not change which account the provider's own CLI is logged into."
        }))
    }

    async fn forecast(&self, args: &Value) -> Result<Value> {
        let usage_args = usage_args_from_tool(args)?;
        let results = fetch_usage(&usage_args).await?;
        let path = self.history_path.clone();
        self.local_work
            .run(move || {
                let now = Utc::now();
                let history = HistoryStore::open(&path).ok();
                let forecasts: Vec<Value> = results
                    .payloads
                    .iter()
                    .map(|payload| forecast_from_store(payload, history.as_ref(), now))
                    .collect();
                json!({ "forecasts": forecasts, "errors": results.errors })
            })
            .await
            .map_err(WorkError::into_tool_error)
    }

    async fn read_resource_async(&self, params: &Value) -> ProtocolResult<Value> {
        // Validate before admission so malformed requests remain actionable
        // even when all storage workers are occupied.
        if matches!(
            StoredResource::parse(resource_uri(params)?)?,
            StoredResource::Providers
        ) {
            return self.read_resource(params);
        }
        let server = self.clone();
        let params = params.clone();
        self.local_work
            .run(move || server.read_resource(&params))
            .await
            .map_err(|error| error.protocol_error())?
    }

    fn read_resource(&self, params: &Value) -> ProtocolResult<Value> {
        let uri = resource_uri(params)?;
        let resource = StoredResource::parse(uri)?;
        let snapshot = ResourceReader::new(self, Utc::now()).read(&resource)?;
        Ok(json!({
            "contents": [{
                "uri": uri,
                "mimeType": "application/json",
                "text": snapshot.contents.to_string(),
            }]
        }))
    }

    fn prepare_subscription(&self, params: &Value) -> ProtocolResult<Option<SubscriptionRead>> {
        let uri = resource_uri(params)?;
        let resource = StoredResource::parse(uri)?;
        let mut subscriptions = self.subscriptions.lock().map_err(resource_error)?;
        // Repeated subscriptions are idempotent and preserve pending updates.
        if let Some(subscription) = subscriptions.get(uri) {
            return if subscription.revision.is_some() {
                Ok(None)
            } else {
                Err((
                    code::SERVER_BUSY,
                    "Resource subscription is still being initialized; retry shortly".into(),
                ))
            };
        }
        if subscriptions.len() >= MAX_SUBSCRIPTIONS {
            return Err((
                code::INVALID_PARAMS,
                format!("At most {MAX_SUBSCRIPTIONS} resource subscriptions are allowed"),
            ));
        }
        let generation = Arc::new(());
        subscriptions.insert(
            uri.to_string(),
            ResourceSubscription {
                resource: resource.clone(),
                generation: Arc::clone(&generation),
                revision: None,
            },
        );
        drop(subscriptions);
        Ok(Some(SubscriptionRead {
            uri: uri.to_string(),
            resource,
            generation,
            subscriptions: Arc::clone(&self.subscriptions),
        }))
    }

    async fn read_subscription(&self, resource: StoredResource) -> ProtocolResult<String> {
        let server = self.clone();
        self.local_work
            .run(move || {
                ResourceReader::new(&server, Utc::now())
                    .read(&resource)
                    .map(|snapshot| snapshot.revision)
            })
            .await
            .map_err(|error| error.protocol_error())?
    }

    #[cfg(test)]
    fn subscribe_resource(&self, params: &Value) -> ProtocolResult<Value> {
        let Some(subscription) = self.prepare_subscription(params)? else {
            return Ok(json!({}));
        };
        let snapshot = ResourceReader::new(self, Utc::now()).read(&subscription.resource)?;
        subscription.complete(snapshot.revision)
    }

    fn unsubscribe_resource(&self, params: &Value) -> ProtocolResult<Value> {
        let uri = resource_uri(params)?;
        StoredResource::parse(uri)?;
        self.subscriptions
            .lock()
            .map_err(resource_error)?
            .remove(uri);
        Ok(json!({}))
    }

    fn has_subscriptions(&self) -> bool {
        self.subscriptions
            .lock()
            .is_ok_and(|subscriptions| subscriptions.values().any(|entry| entry.revision.is_some()))
    }

    fn subscribed_resources(&self) -> Vec<ResourceRead> {
        let Ok(subscriptions) = self.subscriptions.lock() else {
            tracing::error!("MCP resource subscriptions are unavailable");
            return Vec::new();
        };
        subscriptions
            .iter()
            .filter(|(_, subscription)| subscription.revision.is_some())
            .map(|(uri, subscription)| ResourceRead {
                uri: uri.clone(),
                resource: subscription.resource.clone(),
                generation: Arc::clone(&subscription.generation),
            })
            .collect()
    }

    /// One read-only database snapshot per polling pass; no subscription lock
    /// is held while a native read is running.
    fn read_subscriptions(
        &self,
        resources: Vec<ResourceRead>,
        now: DateTime<Utc>,
    ) -> Vec<ResourceUpdate> {
        let mut reader = ResourceReader::new(self, now);
        resources
            .into_iter()
            .map(|resource| {
                let revision = reader
                    .read(&resource.resource)
                    .map(|snapshot| snapshot.revision);
                ResourceUpdate { resource, revision }
            })
            .collect()
    }

    async fn poll_resources(&self, now: DateTime<Utc>) -> Vec<ResourceUpdate> {
        let resources = self.subscribed_resources();
        if resources.is_empty() {
            return Vec::new();
        }
        let server = self.clone();
        // Busy/deadline are executor state, not a change in saved observations.
        // Skip this pass and retry on a later tick instead of reporting a fake
        // resource failure or queuing another native read.
        self.local_work
            .run(move || server.read_subscriptions(resources, now))
            .await
            .unwrap_or_default()
    }

    /// Apply only to the subscription that requested this snapshot. This also
    /// runs on the transport immediately before publishing notifications.
    fn publish_resource_updates(&self, updates: Vec<ResourceUpdate>) -> Vec<Value> {
        let Ok(mut subscriptions) = self.subscriptions.lock() else {
            return Vec::new();
        };
        let mut notifications = Vec::new();
        for ResourceUpdate { resource, revision } in updates {
            let Some(subscription) = subscriptions.get_mut(&resource.uri) else {
                continue;
            };
            if Arc::ptr_eq(&resource.generation, &subscription.generation)
                && subscription
                    .revision
                    .as_ref()
                    .is_some_and(|previous| *previous != revision)
            {
                subscription.revision = Some(revision);
                notifications.push(json!({
                    "jsonrpc": "2.0",
                    "method": "notifications/resources/updated",
                    "params": { "uri": resource.uri },
                }));
            }
        }
        drop(subscriptions);
        notifications
    }

    #[cfg(test)]
    fn resource_updates(&self, now: DateTime<Utc>) -> Vec<Value> {
        self.publish_resource_updates(self.read_subscriptions(self.subscribed_resources(), now))
    }
}

/// Evaluate the same local report as `caut budget --check`. An over-budget or
/// incomplete report is a successful tool response with `checkPasses: false`.
async fn budget(args: &Value, workers: &LocalWork) -> Result<Value> {
    use crate::cli::budget::{default_config_path, status};

    if args
        .as_object()
        .is_some_and(|args| args.keys().any(|key| key != "provider"))
    {
        return Err(CautError::Config(
            "caut_budget accepts only the optional provider argument".into(),
        ));
    }
    let provider = str_arg(args, "provider")?;
    workers
        .run(move || {
            let report = status(&default_config_path(), provider.as_deref())?;
            let check_passes = report.check_passes();
            let mut value = serde_json::to_value(report)?;
            value["checkPasses"] = Value::Bool(check_passes);
            Ok(value)
        })
        .await
        .map_err(WorkError::into_tool_error)?
}

/// `caut_report`: the shared adjacent-period report, with partial evidence intact.
async fn periodic_report(args: &Value, workers: &LocalWork) -> Result<Value> {
    let query: ReportQuery = serde_json::from_value(args.clone())
        .map_err(|error| CautError::Config(format!("Invalid report arguments: {error}")))?;
    let as_of = Utc::now();
    let request = query.resolve(Provider::PRIMARY, as_of)?;
    workers
        .run(move || {
            let mut output = report::build_output_at(&request, as_of)?;
            output.meta.runtime = "mcp".into();
            serde_json::to_value(output).map_err(CautError::from)
        })
        .await
        .map_err(WorkError::into_tool_error)?
}

/// `caut_cost`: local cost scan (Claude, Codex and Gemini logs).
async fn cost(args: &Value, workers: &LocalWork) -> Result<Value> {
    let selection = str_arg(args, "provider")?
        .as_deref()
        .map(ProviderSelection::from_arg)
        .transpose()?
        .unwrap_or_default();
    let providers: Vec<Provider> = selection
        .providers()
        .into_iter()
        .filter(|p| p.supports_cost_scan())
        .collect();
    if providers.is_empty() {
        return Err(CautError::Config(
            "Local cost scanning supports claude, codex and gemini".to_string(),
        ));
    }
    let runtime = tokio::runtime::Handle::current();
    workers
        .run(move || {
            runtime.block_on(async move {
                let scanner = CostScanner::configured()?;
                let mut costs = Vec::new();
                let mut errors = Vec::new();
                for provider in providers {
                    match scanner.scan(provider, false).await {
                        Ok(payload) => costs.push(serde_json::to_value(payload)?),
                        Err(error) => errors.push(format!("{}: {error}", provider.cli_name())),
                    }
                }
                Ok(json!({ "costs": costs, "errors": errors }))
            })
        })
        .await
        .map_err(WorkError::into_tool_error)?
}

// =============================================================================
// Summaries
// =============================================================================

/// `UsageArgs` with every flag off.
fn usage_args_from_tool(args: &Value) -> Result<UsageArgs> {
    let usage_args = UsageArgs {
        provider: str_arg(args, "provider")?,
        account: str_arg(args, "account")?,
        all_accounts: bool_arg(args, "all_accounts")?.unwrap_or(false),
        source: str_arg(args, "source")?,
        status: bool_arg(args, "status")?.unwrap_or(false),
        offline: bool_arg(args, "offline")?.unwrap_or(false),
        ..UsageArgs::default()
    };
    usage_args.validate()?;
    Ok(usage_args)
}

struct PreferredRead {
    results: UsageResults,
    origin: &'static str,
    retry_after_seconds: Option<u64>,
}

impl PreferredRead {
    async fn direct(args: &UsageArgs) -> Result<Self> {
        Ok(Self {
            results: fetch_usage(args).await?,
            origin: if args.offline { "offline" } else { "direct" },
            retry_after_seconds: None,
        })
    }

    fn throttled(provider: Provider, seconds: Option<u64>) -> Self {
        let delay = seconds.map_or_else(String::new, |seconds| {
            format!("; retry after {seconds} seconds")
        });
        Self {
            results: UsageResults {
                payloads: Vec::new(),
                errors: vec![format!(
                    "{}: local monitor is throttling requests{delay}",
                    provider.cli_name()
                )],
            },
            origin: "daemon",
            retry_after_seconds: seconds,
        }
    }
}

/// This opt-in read never turns monitor data into a new observation. In
/// particular, an offline request does not even attempt daemon discovery.
async fn preferred_usage_status(args: &UsageArgs) -> Result<Value> {
    if args.offline {
        let read = PreferredRead::direct(args).await?;
        let mut output = usage_summary(&read.results, Utc::now());
        output["retrieval"] = json!({ "origin": "offline", "providers": [] });
        return Ok(output);
    }
    let selections = usage_read_selections(args)?;
    let mut providers = Vec::new();
    for selection in &selections {
        if !providers.contains(&selection.provider) {
            providers.push(selection.provider);
        }
    }
    let monitor = super::query::LocalMonitor::discover().unwrap_or_else(|_| {
        tracing::debug!("Local monitor is unavailable; using normal usage collection");
        None
    });
    let Some(monitor) = monitor else {
        let read = PreferredRead::direct(args).await?;
        let mut output = usage_summary(&read.results, Utc::now());
        output["retrieval"] = json!({
            "origin": "direct",
            "providers": providers.iter().map(|provider| json!({
                "provider": provider.cli_name(), "origin": "direct"
            })).collect::<Vec<_>>(),
        });
        return Ok(output);
    };
    // Bound concurrent provider reads while preserving selection order in
    // the tool response.
    let mut reads = stream::iter(providers.iter().copied().map(|provider| {
        let monitor = &monitor;
        let selections = &selections;
        async move {
            let mut selected_args = args.clone();
            selected_args.provider = Some(provider.cli_name().to_string());
            let expected: Vec<_> = selections
                .iter()
                .filter(|selection| selection.provider == provider)
                .cloned()
                .collect();
            let read = preferred_provider_read(monitor, &selected_args, provider, &expected).await;
            (provider, read)
        }
    }))
    .buffered(4);
    let mut results = UsageResults {
        payloads: Vec::new(),
        errors: Vec::new(),
    };
    let mut provenance = Vec::new();
    let mut origins = std::collections::BTreeSet::new();
    while let Some((provider, read)) = reads.next().await {
        let read = match read {
            Ok(read) => read,
            Err(error) => PreferredRead {
                results: UsageResults {
                    payloads: Vec::new(),
                    errors: vec![format!("{}: {error}", provider.cli_name())],
                },
                origin: "direct",
                retry_after_seconds: None,
            },
        };
        origins.insert(read.origin);
        provenance.push(json!({
            "provider": provider.cli_name(),
            "origin": read.origin,
            "retryAfterSeconds": read.retry_after_seconds,
        }));
        results.payloads.extend(read.results.payloads);
        results.errors.extend(read.results.errors);
    }
    let mut output = usage_summary(&results, Utc::now());
    output["retrieval"] = json!({
        "origin": if origins.len() > 1 { "mixed" } else { origins.first().copied().unwrap_or("direct") },
        "providers": provenance,
    });
    Ok(output)
}

async fn preferred_provider_read(
    monitor: &super::query::LocalMonitor,
    args: &UsageArgs,
    provider: Provider,
    expected: &[UsageReadSelection],
) -> Result<PreferredRead> {
    let Ok(reply) = monitor.usage(provider).await else {
        return PreferredRead::direct(args).await;
    };
    if reply.status == reqwest::StatusCode::TOO_MANY_REQUESTS
        || (reply.status == reqwest::StatusCode::SERVICE_UNAVAILABLE
            && reply.retry_after_seconds.is_some())
    {
        return Ok(PreferredRead::throttled(
            provider,
            reply.retry_after_seconds,
        ));
    }
    if !reply.status.is_success() {
        return PreferredRead::direct(args).await;
    }
    let Ok(envelope) = serde_json::from_slice::<RobotOutput<Vec<ProviderPayload>>>(&reply.body)
    else {
        return PreferredRead::direct(args).await;
    };
    if envelope.schema_version != "caut.v1"
        || envelope.command != "usage"
        || envelope.meta.runtime != "daemon"
        || envelope
            .data
            .iter()
            .any(|payload| payload.provider != provider.cli_name())
    {
        return PreferredRead::direct(args).await;
    }
    // A concurrent account switch or source-policy edit invalidates the whole
    // provider read, including apparently identical display labels.
    if usage_read_selections(args)? != expected {
        return PreferredRead::direct(args).await;
    }
    let (mut results, complete) = match_daemon_observations(
        &envelope,
        expected,
        &OfflineCache::new(),
        args.status,
        Utc::now(),
    );
    if complete {
        return Ok(PreferredRead {
            results,
            origin: "daemon",
            retry_after_seconds: None,
        });
    }
    // A cold or incomplete account may have no cache witness yet. If the
    // monitor already knows the provider is cooling down, do not bypass that
    // admission policy with another API request from the MCP process.
    if !envelope.errors.is_empty()
        && let Some(seconds) = monitor_cooldown(monitor, provider).await
    {
        results.errors.push(format!(
            "{}: monitor has not verified every requested observation; retry after {seconds} seconds",
            provider.cli_name()
        ));
        return Ok(PreferredRead {
            results,
            origin: "daemon",
            retry_after_seconds: Some(seconds),
        });
    }
    PreferredRead::direct(args).await
}

async fn monitor_cooldown(monitor: &super::query::LocalMonitor, provider: Provider) -> Option<u64> {
    let reply = monitor.health().await.ok()?;
    if reply.status == reqwest::StatusCode::TOO_MANY_REQUESTS {
        return Some(reply.retry_after_seconds.unwrap_or(1));
    }
    if !reply.status.is_success() {
        return None;
    }
    let health: Value = serde_json::from_slice(&reply.body).ok()?;
    let circuit = health["circuits"].as_array()?.iter().find(|circuit| {
        circuit["provider"] == provider.cli_name()
            && matches!(circuit["state"].as_str(), Some("open" | "half_open"))
    })?;
    let seconds = circuit["retryAfterSeconds"].as_u64().unwrap_or(1);
    (seconds > 0).then_some(seconds)
}

fn selection_error_prefix(selection: &UsageReadSelection) -> String {
    selection.account_label.as_ref().map_or_else(
        || format!("{}: ", selection.provider.cli_name()),
        |label| format!("{} [{label}]: ", selection.provider.cli_name()),
    )
}

/// Credentials are proved by the scoped cache, not a display label from HTTP.
/// Known failures can account for a missing observation, but never supply one.
fn match_daemon_observations(
    envelope: &RobotOutput<Vec<ProviderPayload>>,
    expected: &[UsageReadSelection],
    cache: &OfflineCache,
    with_status: bool,
    now: DateTime<Utc>,
) -> (UsageResults, bool) {
    let prefixes: Vec<_> = expected.iter().map(selection_error_prefix).collect();
    let results_errors: Vec<_> = envelope
        .errors
        .iter()
        .filter(|error| {
            prefixes.iter().any(|prefix| error.starts_with(prefix))
                || expected.first().is_some_and(|selection| {
                    !error.starts_with(&format!("{} [", selection.provider.cli_name()))
                })
        })
        .cloned()
        .collect();
    let mut results = UsageResults {
        payloads: Vec::new(),
        errors: results_errors,
    };
    let mut complete = !expected.is_empty();
    for (selection, prefix) in expected.iter().zip(&prefixes) {
        let witness = selection.cache_scope.as_deref().and_then(|scope| {
            cache.get_scoped(selection.provider.cli_name(), scope, "daemon", None)
        });
        let mut matched = envelope.data.iter().filter(|payload| {
            witness
                .as_ref()
                .is_some_and(|witness| same_daemon_observation(witness, payload))
        });
        let candidate = matched.next();
        if matched.next().is_some() {
            complete = false;
            continue;
        }
        if let Some(candidate) = candidate {
            let age = (now - candidate.usage.updated_at).num_seconds();
            if candidate.usage.updated_at > now
                || u64::try_from(age).unwrap_or(u64::MAX) > DEFAULT_OFFLINE_TTL_SECS
                || candidate.cache.as_ref().is_some_and(|cache| cache.stale)
                || (with_status
                    && selection.provider.status_page_url().is_some()
                    && candidate.status.is_none())
            {
                complete = false;
                continue;
            }
            let mut payload = candidate.clone();
            payload.forecasts = None;
            payload.cache = Some(UsageCacheInfo {
                cached_at: candidate.usage.updated_at,
                age_seconds: u64::try_from(age).unwrap_or_default(),
                stale: false,
                reason: "daemon".into(),
                fetch_error: candidate
                    .cache
                    .as_ref()
                    .and_then(|cache| cache.fetch_error.clone()),
            });
            results.payloads.push(payload);
        } else {
            // An error is matched against the complete prepared request name;
            // no label is inferred or parsed out of a provider error message.
            let known_failure = envelope.errors.iter().any(|error| {
                error.starts_with(prefix)
                    && prefixes
                        .iter()
                        .filter(|prefix| error.starts_with(*prefix))
                        .count()
                        == 1
            });
            let conflicting_observation = selection.account_label.as_ref().is_some_and(|label| {
                envelope
                    .data
                    .iter()
                    .any(|payload| payload.account.as_ref() == Some(label))
            });
            complete &= known_failure && !conflicting_observation;
        }
    }
    (results, complete)
}

fn same_daemon_observation(left: &ProviderPayload, right: &ProviderPayload) -> bool {
    if left.provider != right.provider
        || left.account != right.account
        || left.source != right.source
    {
        return false;
    }
    let observation = |payload: &ProviderPayload| {
        serde_json::to_value((
            &payload.usage,
            &payload.credits,
            &payload.status,
            &payload.auth_warning,
            &payload.openai_dashboard,
            &payload.antigravity_plan_info,
        ))
        .ok()
    };
    observation(left)
        .zip(observation(right))
        .is_some_and(|(left, right)| left == right)
}

fn minimum_remaining(args: &Value) -> Result<f64> {
    let Some(value) = args.get("min_remaining_percent") else {
        return Ok(DEFAULT_MIN_REMAINING);
    };
    value
        .as_f64()
        .filter(|value| value.is_finite() && (0.0..=100.0).contains(value))
        .ok_or_else(|| {
            CautError::Config("min_remaining_percent must be a number from 0 to 100".into())
        })
}

/// One named window in a summary.
fn window_json(name: &str, window: &RateWindow, now: DateTime<Utc>) -> Value {
    json!({
        "name": name,
        "usedPercent": round1(window.used_percent),
        "remainingPercent": round1(window.remaining_percent()),
        "windowMinutes": window.window_minutes,
        "resetsAt": window.resets_at,
        "resetsInSeconds": window.resets_at.map(|at| (at - now).num_seconds().max(0)),
    })
}

/// Every window of a payload with provider labels: primary, secondary,
/// tertiary, then scoped.
fn named_windows(payload: &ProviderPayload) -> Vec<(String, &RateWindow)> {
    let provider = Provider::from_cli_name(&payload.provider).ok();
    let usage = &payload.usage;
    let mut windows = Vec::new();
    if let Some(w) = &usage.primary {
        windows.push((
            provider
                .map_or("Session", Provider::session_label)
                .to_string(),
            w,
        ));
    }
    if let Some(w) = &usage.secondary {
        windows.push((
            provider
                .map_or("Weekly", Provider::weekly_label)
                .to_string(),
            w,
        ));
    }
    if let Some(w) = &usage.tertiary {
        let label = provider
            .and_then(Provider::tertiary_label)
            .unwrap_or("Tier 3");
        windows.push((label.to_string(), w));
    }
    for scoped in &usage.scoped {
        windows.push((scoped.label.clone(), &scoped.window));
    }
    windows
}

/// The highest usage percent across every window and the spend budget.
fn worst_used_percent(payload: &ProviderPayload) -> Option<f64> {
    payload.usage.worst_used_percent()
}

/// `ok` / `warning` / `critical` / `exhausted` / `unknown` from the worst window.
fn health(worst: Option<f64>) -> &'static str {
    match worst {
        None => "unknown",
        Some(w) if w >= 100.0 => "exhausted",
        Some(w) if w >= CRITICAL_PERCENT => "critical",
        Some(w) if w >= WARNING_PERCENT => "warning",
        Some(_) => "ok",
    }
}

fn observation_health(ordinary_usage_allowed: Option<bool>, worst: Option<f64>) -> &'static str {
    if ordinary_usage_allowed == Some(false) {
        "blocked"
    } else {
        health(worst)
    }
}

/// Compact per-provider summary for agents.
fn payload_summary(payload: &ProviderPayload, now: DateTime<Utc>) -> Value {
    let worst = worst_used_percent(payload);
    let windows: Vec<Value> = named_windows(payload)
        .iter()
        .map(|(name, w)| window_json(name, w, now))
        .collect();
    let identity = payload.usage.identity.as_ref();
    json!({
        "provider": payload.provider,
        "account": payload.account,
        "email": identity.and_then(|i| i.account_email.clone()),
        "plan": identity.and_then(crate::core::models::ProviderIdentity::plan),
        "source": payload.source,
        "cache": payload.cache,
        "updatedAt": payload.usage.updated_at,
        "health": observation_health(payload.usage.ordinary_usage_allowed, worst),
        "ordinaryUsageAllowed": payload.usage.ordinary_usage_allowed,
        "worstUsedPercent": worst.map(round1),
        "windows": windows,
        "providerCost": payload.usage.provider_cost,
        "balances": payload.usage.balances,
        "creditsRemaining": payload.credits.as_ref().map(|c| c.remaining),
        "status": payload.status.as_ref().map(|s| s.indicator),
        "authWarning": payload.auth_warning,
    })
}

/// `caut_usage_status` result.
fn usage_summary(results: &UsageResults, now: DateTime<Utc>) -> Value {
    json!({
        "providers": results
            .payloads
            .iter()
            .map(|p| payload_summary(p, now))
            .collect::<Vec<_>>(),
        "errors": results.errors,
        "generatedAt": now,
    })
}

/// `caut_recommend_account` result: the account with the most headroom
/// (`100 - worst window`) that clears `min_remaining`.
fn recommendation(
    provider: Provider,
    results: &UsageResults,
    min_remaining: f64,
    active: Option<&str>,
) -> Value {
    let candidates = ranked_accounts(results, active);
    let best = candidates
        .first()
        .filter(|candidate| candidate.qualifies(min_remaining));
    let reason = match (best, candidates.first()) {
        (Some(candidate), _) => format!(
            "{} has the most headroom: {:.0}% left in its tightest window",
            candidate.account, candidate.remaining_percent
        ),
        (None, Some(candidate)) if candidate.remaining_percent <= 0.0 => {
            "Every eligible account with measured live quota is exhausted".to_string()
        }
        (None, Some(candidate)) => format!(
            "No account has at least {min_remaining:.0}% left; the best has {:.0}%",
            candidate.remaining_percent
        ),
        (None, None) if results.payloads.iter().any(|payload| {
            payload.cache.is_none() && payload.usage.ordinary_usage_allowed == Some(false)
        }) => "The provider reported blocked ordinary usage; no eligible account has verified live headroom".to_string(),
        (None, None) => "No live percentage quota could be verified for any account".to_string(),
    };
    json!({
        "provider": provider.cli_name(),
        "recommended": best.map(|candidate| json!({
            "account": candidate.account,
            "remainingPercent": round1(candidate.remaining_percent),
            "isActive": Some(candidate.account) == active,
        })),
        "activeAccount": active,
        "minRemainingPercent": min_remaining,
        "reason": reason,
        "candidates": candidates.iter().map(|candidate| json!({
            "account": candidate.account,
            "remainingPercent": round1(candidate.remaining_percent),
            "health": health(Some(candidate.used_percent)),
        })).collect::<Vec<_>>(),
        "errors": results.errors,
        "howToSwitch": best.map(|_| {
            "Call caut_switch_account (or `caut token-accounts use`) to make it the default."
        }),
    })
}

fn forecast_from_store(
    payload: &ProviderPayload,
    store: Option<&HistoryStore>,
    now: DateTime<Utc>,
) -> Value {
    // The usage pipeline already forecast with the exact selected token ID.
    // Keep that result rather than resolving its potentially ambiguous label.
    let forecast = payload
        .cache
        .is_none()
        .then(|| {
            payload
                .forecasts
                .clone()
                .or_else(|| shared_forecast_from_store(payload, store, None, now))
        })
        .flatten();
    forecast_output(payload, forecast.as_ref(), now)
}

/// Forecast primary, model-specific, and budget quotas using their own evidence.
#[cfg(test)]
fn forecast_payload(
    payload: &ProviderPayload,
    history: Option<&[StoredSnapshot]>,
    usage_history: &[UsageHistorySample],
    now: DateTime<Utc>,
) -> Value {
    let forecast = shared_forecast_payload(payload, history, usage_history, now);
    forecast_output(payload, forecast.as_ref(), now)
}

/// Preserve the MCP response contract while using the shared typed forecast.
fn forecast_output(
    payload: &ProviderPayload,
    forecast: Option<&UsageForecasts>,
    now: DateTime<Utc>,
) -> Value {
    let windows: Vec<Value> = named_windows(payload)
        .iter()
        .map(|(name, window)| {
            let pace = (payload.cache.is_none()
                && payload.provider != "vertexai"
                && payload.usage.updated_at <= now)
                .then(|| UsagePace::of(window, payload.usage.updated_at))
                .flatten();
            json!({
                "name": name,
                "usedPercent": round1(window.used_percent),
                "resetsAt": window.resets_at,
                "pace": pace,
                "summary": pace.map(|p| p.summary()),
            })
        })
        .collect();
    let primary_forecast = forecast.and_then(|value| value.primary_forecast);
    let velocity = primary_forecast.and_then(|forecast| forecast.velocity_percent_per_hour);
    let hours_to_limit = primary_forecast
        .and_then(|forecast| forecast.time_to_limit_seconds)
        .map(|seconds| round1(seconds / 3600.0));
    let scoped_forecasts = forecast
        .map(|value| value.scoped_forecasts.as_slice())
        .or_else(|| payload.cache.is_none().then_some(&[]));
    let mut result = json!({
        "provider": payload.provider,
        "account": payload.account,
        "windows": windows,
        "cache": payload.cache,
        "updatedAt": payload.usage.updated_at,
        "forecastAsOf": forecast.map(|value| value.forecast_as_of),
        "ordinaryUsageAllowed": payload.usage.ordinary_usage_allowed,
        "primaryVelocityPercentPerHour": velocity.map(round1),
        "primaryHoursToLimit": hours_to_limit,
        "primaryForecast": primary_forecast,
        "secondaryForecast": forecast.and_then(|value| value.secondary_forecast),
        "tertiaryForecast": forecast.and_then(|value| value.tertiary_forecast),
        "scopedForecasts": scoped_forecasts,
        "providerCostForecast": forecast.and_then(|value| value.provider_cost_forecast.as_ref()),
    });
    if let Some(error) = forecast.and_then(|value| value.history_error.as_ref()) {
        result["historyError"] = json!(error);
    }
    result
}

fn round1(value: f64) -> f64 {
    (value * 10.0).round() / 10.0
}

// =============================================================================
// Protocol helpers
// =============================================================================

fn initialize_result(params: &Value) -> Value {
    let requested = params.get("protocolVersion").and_then(Value::as_str);
    let version = requested
        .filter(|v| SUPPORTED_PROTOCOL_VERSIONS.contains(v))
        .unwrap_or(SUPPORTED_PROTOCOL_VERSIONS[0]);
    json!({
        "protocolVersion": version,
        "capabilities": {
            "tools": { "listChanged": false },
            "resources": { "listChanged": false, "subscribe": true },
        },
        "serverInfo": { "name": "caut", "version": env!("CARGO_PKG_VERSION") },
        "instructions": "caut reports rate-limit and quota usage for LLM coding providers \
            (Claude, Codex, Gemini, Cursor, Copilot, ...). Call caut_usage_status before long \
            tasks; when a provider is near its limit, call caut_recommend_account and \
            caut_switch_account to move to the account with the most headroom.",
    })
}

fn error_response(id: &Value, code: i64, message: &str) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
}

fn tool_result(value: &Value, is_error: bool) -> Value {
    let text = serde_json::to_string_pretty(value).unwrap_or_else(|_| value.to_string());
    json!({
        "content": [{ "type": "text", "text": text }],
        "structuredContent": value,
        "isError": is_error,
    })
}

fn str_arg(args: &Value, key: &str) -> Result<Option<String>> {
    let Some(value) = args.get(key) else {
        return Ok(None);
    };
    let value = value
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| CautError::Config(format!("{key} must be a nonempty string")))?;
    Ok(Some(value.to_string()))
}

fn bool_arg(args: &Value, key: &str) -> Result<Option<bool>> {
    args.get(key)
        .map(|value| {
            value
                .as_bool()
                .ok_or_else(|| CautError::Config(format!("{key} must be a boolean")))
        })
        .transpose()
}

fn required_provider(args: &Value) -> Result<Provider> {
    let name = str_arg(args, "provider")?
        .ok_or_else(|| CautError::Config("`provider` is required".to_string()))?;
    Provider::from_cli_name(&name)
}

fn provider_names() -> Vec<&'static str> {
    Provider::ALL.iter().map(|p| p.cli_name()).collect()
}

fn tool_definitions() -> Value {
    let providers = provider_names();
    let mut selection = providers.clone();
    selection.extend(["both", "all"]);
    json!([
        {
            "name": "caut_usage_status",
            "title": "Usage status",
            "description": "Current rate-limit / quota usage per provider: every window with percent used, \
                reset time and a health grade (ok, warning >=75%, critical >=90%, exhausted, blocked, or unknown). Blocked means the provider explicitly denied ordinary usage.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": selection,
                        "description": "One provider, 'both' (codex+claude) or 'all'. Defaults to the configured providers." },
                    "account": { "type": "string", "description": "Token account label (needs a single provider)." },
                    "all_accounts": { "type": "boolean", "description": "Report every saved token account of each selected provider; providers without saved accounts use local credentials." },
                    "source": { "type": "string", "enum": ["auto", "web", "cli", "oauth", "api", "local"] },
                    "offline": { "type": "boolean", "description": "Use saved observations without contacting providers" },
                    "status": { "type": "boolean", "description": "Also fetch the provider status page." },
                    "prefer_daemon": {
                        "type": "boolean", "default": false,
                        "description": "Prefer fresh observations from the running local monitor when its account, credentials and source match. Fall back to direct collection when unavailable or uncovered; preserve monitor failures and cooldowns. Offline mode never contacts the monitor."
                    }
                }
            }
        },
        {
            "name": "caut_recommend_account",
            "title": "Recommend account",
            "description": "Fetch every token account of a provider and recommend the one with the most \
                headroom in its tightest window.",
            "inputSchema": {
                "type": "object",
                "required": ["provider"],
                "properties": {
                    "provider": { "type": "string", "enum": providers },
                    "min_remaining_percent": { "type": "number", "minimum": 0, "maximum": 100, "default": DEFAULT_MIN_REMAINING }
                }
            }
        },
        {
            "name": "caut_switch_account",
            "title": "Switch account",
            "description": "Make a token account caut's default for a provider (same as `caut token-accounts use`).",
            "inputSchema": {
                "type": "object",
                "required": ["provider", "account"],
                "properties": {
                    "provider": { "type": "string", "enum": providers },
                    "account": { "type": "string", "description": "Token account label." }
                }
            }
        },
        {
            "name": "caut_forecast",
            "title": "Forecast",
            "description": "Pace per window (on pace / in deficit / in reserve, when it runs out before reset) \
                and the recent burn rate from usage history.",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": selection },
                    "account": { "type": "string", "description": "Token account label (needs a single provider)." },
                    "all_accounts": { "type": "boolean", "description": "Forecast every saved token account of each selected provider separately; providers without saved accounts use local credentials." }
                }
            }
        },
        {
            "name": "caut_cost",
            "title": "Local cost",
            "description": "Token usage and API-rate cost estimates from local Claude Code, Codex and Gemini CLI session logs (today, last 30 days, daily).",
            "inputSchema": {
                "type": "object",
                "properties": {
                    "provider": { "type": "string", "enum": ["claude", "codex", "gemini", "both", "all"] }
                }
            }
        },
        history_tool_definition(&providers),
        report_tool_definition(),
        alerts_tool_definition(&providers),
        account_analytics_definition(&providers),
        {
            "name": "caut_budget",
            "title": "Budget status",
            "description": "Check configured calendar spending limits and per-account daily or weekly quota thresholds against local evidence. Returns the same report as caut budget, plus checkPasses.",
            "annotations": { "readOnlyHint": true },
            "inputSchema": {
                "type": "object",
                "additionalProperties": false,
                "properties": {
                    "provider": { "type": "string", "enum": selection,
                        "description": "One provider, 'both' (Codex and Claude), or 'all'. Omit to use the budget command's configured provider selection." }
                }
            },
            "outputSchema": serde_json::from_str::<Value>(include_str!("../../schemas/mcp-budget-output.schema.json"))
                .expect("the embedded budget tool schema is valid JSON")
        }
    ])
}

fn account_analytics_definition(providers: &[&str]) -> Value {
    json!({
        "name": "caut_account_analytics",
        "title": "Account fleet analytics",
        "description": "Analyze retained account utilization and rotation history without contacting providers. Reports per-account observations, consumption across comparable intervals, switch outcomes, and fresh candidates to verify before switching. Includes native provider logins and named token accounts.",
        "annotations": { "readOnlyHint": true, "destructiveHint": false, "openWorldHint": false },
        "inputSchema": {
            "type": "object", "additionalProperties": false,
            "properties": {
                "provider": { "type": "string", "enum": providers },
                "account": { "type": "string", "minLength": 1, "description": "Exact registry ID, email or label. Ambiguous labels need an exact ID." },
                "days": { "type": "integer", "minimum": 1, "maximum": 3650, "default": 30 },
                "since": { "type": "string", "minLength": 1, "description": "Inclusive UTC date or RFC 3339 timestamp; excludes days." },
                "until": { "type": "string", "minLength": 1, "description": "Inclusive UTC date or exclusive RFC 3339 timestamp. Defaults to now." },
                "window": { "type": "string", "enum": ["primary", "secondary", "tertiary"], "default": "primary" },
                "scope": { "type": "string", "minLength": 1, "description": "Exact model quota label, in place of window. Use for changing model summaries such as Gemini." },
                "max_gap_minutes": { "type": "integer", "minimum": 1, "maximum": 1440, "default": 60 },
                "dormant_days": { "type": "integer", "minimum": 1, "maximum": 3650, "default": 7 },
                "min_remaining": { "type": "number", "minimum": 0, "maximum": 100, "default": 20, "description": "Minimum headroom percentage in every observed quota to suggest a candidate." }
            },
            "allOf": [
                { "not": { "required": ["days", "since"] } },
                { "not": { "required": ["window", "scope"] } }
            ]
        },
        "outputSchema": {
            "type": "object",
            "required": ["schemaVersion", "command", "accounts", "switches", "recommendations", "accountsTruncated", "since", "until"],
            "properties": {
                "schemaVersion": { "const": "caut.v1" },
                "command": { "const": "accounts analytics" },
                "accounts": { "type": "array", "items": { "type": "object" } },
                "switches": { "type": "object" },
                "recommendations": { "type": "array", "items": { "type": "object" } },
                "accountsTruncated": { "type": "boolean" },
                "since": { "type": "string" }, "until": { "type": "string" }
            }
        }
    })
}

fn alerts_tool_definition(providers: &[&str]) -> Value {
    let kinds: Vec<_> = ["threshold", "forecast", "spike"]
        .into_iter()
        .filter(|kind| kind.parse::<crate::storage::alerts::AlertKind>().is_ok())
        .collect();
    json!({
        "name": "caut_alerts",
        "title": "Saved alert detections",
        "description": "Read durable quota or budget detections without provider calls or database writes. Defaults to quota alerts from the last seven days. Detections describe historical evidence, not current health or notification delivery. A provider filter on budget alerts also includes aggregate budgets containing that provider.",
        "annotations": { "readOnlyHint": true, "destructiveHint": false, "openWorldHint": false },
        "inputSchema": {
            "type": "object", "additionalProperties": false,
            "properties": {
                "family": { "type": "string", "enum": ["quota", "budget"], "default": "quota" },
                "provider": { "type": "string", "enum": providers },
                "account": { "type": "string", "minLength": 1, "maxLength": 1024,
                    "description": "Exact recorded account label, case-sensitive; not a lookup of the account's present identity." },
                "kind": { "type": "string", "enum": kinds, "description": "Quota alerts only." },
                "since": { "type": "string", "minLength": 1,
                    "description": "Inclusive detection-time start: UTC YYYY-MM-DD or RFC 3339 timestamp. Defaults to seven days before until." },
                "until": { "type": "string", "minLength": 1,
                    "description": "Inclusive detection-time end: UTC date or RFC 3339 timestamp. Defaults to now; today's end date is capped at now. Future bounds are rejected." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 100 },
                "cursor": { "type": "string", "minLength": 1, "maxLength": 4096,
                    "description": "Use pagination.nextCursor with unchanged family, provider, account, kind, since and until. Page size may change." }
            }
        },
        "outputSchema": serde_json::from_str::<Value>(include_str!("../../schemas/alert-history-output.schema.json"))
            .expect("the embedded alert history schema is valid JSON")
    })
}

fn report_tool_definition() -> Value {
    let native: Value = serde_json::from_str(include_str!("../../schemas/caut-v1.schema.json"))
        .expect("the embedded native output schema is valid JSON");
    // Reuse the native report definitions without advertising unrelated commands.
    let definitions: serde_json::Map<String, Value> = native["$defs"]
        .as_object()
        .expect("the native schema defines its report types")
        .iter()
        .filter(|(name, _)| {
            name.starts_with("Report")
                || matches!(
                    name.as_str(),
                    "PeriodReport" | "PeriodicReport" | "RobotMeta"
                )
        })
        .map(|(name, value)| (name.clone(), value.clone()))
        .collect();
    let mut output_schema = json!({
        "$schema": native["$schema"],
        "type": "object",
        "required": native["required"],
        "properties": native["properties"],
        "$defs": definitions,
    });
    output_schema["properties"]["command"] = json!({ "const": "report" });
    output_schema["properties"]["data"] = json!({
        "type": "array", "minItems": 1, "maxItems": 1,
        "items": { "$ref": "#/$defs/PeriodicReport" }
    });
    json!({
        "name": "caut_report",
        "title": "Periodic usage comparison",
        "description": "Compare adjacent UTC periods using reconciled local Claude Code, Codex and Gemini CLI receipts. Includes token counts, API-rate cost estimates, provider/model/session breakdowns, and explicit missing or unpriced coverage. Defaults to the last completed UTC week and Codex plus Claude. Costs are estimates, not subscription charges or invoices.",
        "annotations": { "readOnlyHint": true, "destructiveHint": false, "openWorldHint": false },
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "provider": { "type": "string", "enum": ["claude", "codex", "gemini", "both", "all"],
                    "description": "One local provider, both (Codex plus Claude; default), or all (also Gemini)." },
                "period": { "type": "string", "enum": ["week", "month"], "default": "week",
                    "description": "Last completed UTC week (Monday to Monday) or calendar month; compares the preceding calendar period. Cannot be combined with since or until." },
                "since": { "type": "string", "minLength": 1,
                    "description": "Inclusive custom start: UTC YYYY-MM-DD or RFC 3339 timestamp. The previous period has the same duration and ends exactly at this start." },
                "until": { "type": "string", "minLength": 1,
                    "description": "Custom end: an exclusive RFC 3339 timestamp, or an inclusive UTC date capped at now. Requires since. Omit for the captured request time. Future bounds are rejected." },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 20,
                    "description": "Maximum session and model rows per period. Totals always include every reconciled receipt." }
            },
            "dependentRequired": { "until": ["since"] },
            "allOf": [
                { "not": { "required": ["period", "since"] } },
                { "not": { "required": ["period", "until"] } }
            ]
        },
        "outputSchema": output_schema
    })
}

fn history_tool_definition(providers: &[&str]) -> Value {
    json!({
        "name": "caut_history",
        "title": "Saved usage history",
        "description": "Read historical quota observations or UTC daily summaries without contacting providers or requiring a running daemon. Filter by one provider and exact observed account ID, email, or label. Continue with pagination.nextCursor and unchanged filters. Saved data is not live usage.",
        "annotations": { "readOnlyHint": true, "destructiveHint": false, "openWorldHint": false },
        "inputSchema": {
            "type": "object",
            "additionalProperties": false,
            "properties": {
                "provider": { "type": "string", "enum": providers,
                    "description": "One provider. Omit to inspect all providers with stored history." },
                "account": { "type": "string", "minLength": 1, "maxLength": 1024,
                    "description": "Exact observed registry account ID, stable key, email, or label. Requires provider; pass the literal value without URL encoding." },
                "days": { "type": "integer", "minimum": 1, "maximum": 3650, "default": 7 },
                "resolution": { "type": "string", "enum": ["snapshots", "daily"], "default": "snapshots" },
                "limit": { "type": "integer", "minimum": 1, "maximum": 1000, "default": 100 },
                "cursor": { "type": "string", "maxLength": 8192,
                    "description": "Opaque pagination.nextCursor from the previous page; preserve provider, account, days, and resolution." }
            },
            "dependentRequired": { "account": ["provider"] }
        }
    })
}

fn resource_definitions() -> Value {
    let mut resources = vec![json!({
        "uri": "caut://providers",
        "name": "providers",
        "title": "Supported providers",
        "description": "Provider metadata, token-account support and dashboards.",
        "mimeType": "application/json",
    })];
    for provider in Provider::ALL {
        for (kind, description) in [
            ("status", "Stored quota observations; no provider requests."),
            (
                "accounts",
                "Configured and observed account metadata; no credentials.",
            ),
        ] {
            resources.push(json!({
                "uri": format!("caut://{kind}/{}", provider.cli_name()),
                "name": format!("{}-{kind}", provider.cli_name()),
                "description": description,
                "mimeType": "application/json",
            }));
        }
    }
    Value::Array(resources)
}

fn resource_templates() -> Value {
    json!([
        {
            "uriTemplate": "caut://status/{provider}",
            "name": "stored-status",
            "description": "Latest persisted observations, with observation times and staleness.",
            "mimeType": "application/json",
        },
        {
            "uriTemplate": "caut://accounts/{provider}",
            "name": "account-metadata",
            "description": "Non-secret token-account metadata and observed account IDs.",
            "mimeType": "application/json",
        },
        {
            "uriTemplate": "caut://forecast/{provider}/{account}",
            "name": "stored-forecast",
            "description": "Forecast as of the last observation, using only that account's history. Prefer accountId; unique labels/emails also work. Percent-encode the account URI segment.",
            "mimeType": "application/json",
        }
    ])
}

fn resource_uri(params: &Value) -> ProtocolResult<&str> {
    params.get("uri").and_then(Value::as_str).ok_or_else(|| {
        (
            code::INVALID_PARAMS,
            "Resource requests need a string uri".to_string(),
        )
    })
}

fn provider_resource() -> Value {
    Value::Array(
        Provider::ALL
            .iter()
            .map(|p| {
                json!({
                    "name": p.cli_name(),
                    "displayName": p.display_name(),
                    "windows": [p.session_label(), p.weekly_label()],
                    "tertiaryWindow": p.tertiary_label(),
                    "tokenAccounts": p.supports_token_accounts(),
                    "localCostScan": p.supports_cost_scan(),
                    "dashboard": p.dashboard_url(),
                    "statusPage": p.status_page_url(),
                })
            })
            .collect(),
    )
}

#[derive(Debug, Clone)]
enum StoredResource {
    Providers,
    Status(Provider),
    Accounts(Provider),
    Forecast(Provider, String),
}

impl StoredResource {
    fn parse(uri: &str) -> ProtocolResult<Self> {
        if uri == "caut://providers" {
            return Ok(Self::Providers);
        }
        let unknown = || (code::RESOURCE_NOT_FOUND, format!("Unknown resource: {uri}"));
        let path = uri.strip_prefix("caut://").ok_or_else(unknown)?;
        if path.contains(['?', '#']) {
            return Err(unknown());
        }
        let parts: Vec<_> = path.split('/').collect();
        match parts.as_slice() {
            ["status", provider] => Provider::from_cli_name(provider)
                .map(Self::Status)
                .map_err(|_| unknown()),
            ["accounts", provider] => Provider::from_cli_name(provider)
                .map(Self::Accounts)
                .map_err(|_| unknown()),
            ["forecast", provider, account] => {
                let provider = Provider::from_cli_name(provider).map_err(|_| unknown())?;
                Ok(Self::Forecast(provider, decode_account_segment(account)?))
            }
            _ => Err(unknown()),
        }
    }
}

fn decode_account_segment(segment: &str) -> ProtocolResult<String> {
    let invalid = || {
        (
            code::INVALID_PARAMS,
            "Invalid account URI segment".to_string(),
        )
    };
    let mut bytes = Vec::with_capacity(segment.len());
    let mut input = segment.bytes();
    while let Some(byte) = input.next() {
        if byte == b'%' {
            let high = input.next().and_then(|v| char::from(v).to_digit(16));
            let low = input.next().and_then(|v| char::from(v).to_digit(16));
            let (Some(high), Some(low)) = (high, low) else {
                return Err(invalid());
            };
            bytes.push(u8::try_from(high * 16 + low).map_err(|_| invalid())?);
        } else {
            bytes.push(byte);
        }
    }
    let account = String::from_utf8(bytes).map_err(|_| invalid())?;
    if account.trim().is_empty() || account.chars().any(char::is_control) {
        return Err(invalid());
    }
    Ok(account)
}

fn account_uri(provider: &str, account_id: &str) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut uri = format!("caut://forecast/{provider}/");
    for byte in account_id.bytes() {
        if byte.is_ascii_alphanumeric() || b"-._~".contains(&byte) {
            uri.push(char::from(byte));
        } else {
            uri.push('%');
            uri.push(char::from(HEX[usize::from(byte >> 4)]));
            uri.push(char::from(HEX[usize::from(byte & 15)]));
        }
    }
    uri
}

struct ResourceSubscription {
    resource: StoredResource,
    generation: Arc<()>,
    // None reserves a URI while its initial read is in flight.
    revision: Option<ProtocolResult<String>>,
}

struct SubscriptionRead {
    uri: String,
    resource: StoredResource,
    generation: Arc<()>,
    subscriptions: Arc<Mutex<BTreeMap<String, ResourceSubscription>>>,
}

impl SubscriptionRead {
    fn complete(self, revision: String) -> ProtocolResult<Value> {
        let mut subscriptions = self.subscriptions.lock().map_err(resource_error)?;
        if let Some(subscription) = subscriptions.get_mut(&self.uri)
            && Arc::ptr_eq(&subscription.generation, &self.generation)
        {
            subscription.revision = Some(Ok(revision));
        }
        drop(subscriptions);
        Ok(json!({}))
    }
}

impl Drop for SubscriptionRead {
    fn drop(&mut self) {
        if let Ok(mut subscriptions) = self.subscriptions.lock()
            && subscriptions.get(&self.uri).is_some_and(|subscription| {
                Arc::ptr_eq(&subscription.generation, &self.generation)
                    && subscription.revision.is_none()
            })
        {
            // Cancelled, failed and timed-out reads cannot leave reservations
            // consuming the subscription limit or install a late subscription.
            subscriptions.remove(&self.uri);
        }
    }
}

struct ResourceRead {
    uri: String,
    resource: StoredResource,
    generation: Arc<()>,
}

struct ResourceUpdate {
    resource: ResourceRead,
    revision: ProtocolResult<String>,
}

struct ResourceSnapshot {
    contents: Value,
    revision: String,
}

impl ResourceSnapshot {
    /// Fingerprint persisted data and derived results, before adding volatile
    /// read timestamps and age counters.
    fn new(contents: Value) -> Self {
        let revision = hex::encode(Sha256::digest(contents.to_string().as_bytes()));
        Self { contents, revision }
    }
}

fn resource_error(error: impl std::fmt::Display) -> (i64, String) {
    (
        code::INTERNAL_ERROR,
        format!("Stored resource unavailable: {error}"),
    )
}

/// Lazily read local sources once per request/poll. A missing database is empty
/// history; an unreadable/corrupt database is an error, never a false empty list.
struct ResourceReader<'a> {
    server: &'a McpServer,
    now: DateTime<Utc>,
    history: Option<ProtocolResult<Option<Connection>>>,
    summaries: Option<ProtocolResult<Vec<AccountUsageSummary>>>,
    tokens: Option<ProtocolResult<TokenAccountStore>>,
}

impl<'a> ResourceReader<'a> {
    const fn new(server: &'a McpServer, now: DateTime<Utc>) -> Self {
        Self {
            server,
            now,
            history: None,
            summaries: None,
            tokens: None,
        }
    }

    fn history(&mut self) -> ProtocolResult<Option<&Connection>> {
        self.history
            .get_or_insert_with(|| {
                let path = &self.server.history_path;
                if !path.try_exists().map_err(resource_error)? {
                    return Ok(None);
                }
                // Reading a resource must not create files, migrate schemas,
                // record observations, or renew a provider cache's freshness.
                let connection =
                    Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
                        .map_err(resource_error)?;
                // Account rows and their full usage documents must come from
                // one SQLite read snapshot, even during concurrent pruning.
                connection
                    .execute_batch("BEGIN DEFERRED")
                    .map_err(resource_error)?;
                Ok(Some(connection))
            })
            .as_ref()
            .map(Option::as_ref)
            .map_err(Clone::clone)
    }

    fn summaries(&mut self) -> ProtocolResult<&[AccountUsageSummary]> {
        if self.summaries.is_none() {
            self.summaries = Some(self.history().and_then(|connection| {
                let Some(connection) = connection else {
                    return Ok(Vec::new());
                };
                let db = MultiAccountDb::new(connection);
                let mut summaries = Vec::new();
                for account in db.list_all_accounts(None).map_err(resource_error)? {
                    if let Some(latest) = db
                        .get_latest_snapshot(&account.id)
                        .map_err(resource_error)?
                    {
                        let stored = db
                            .get_usage_snapshot(latest.id)
                            .map_err(resource_error)?
                            .ok_or_else(|| resource_error("Stored usage observation is missing"))?;
                        summaries.push(AccountUsageSummary {
                            label: account.label,
                            latest,
                            usage: stored.usage,
                            usage_complete: stored.complete,
                        });
                    }
                }
                Ok(summaries)
            }));
        }
        self.summaries
            .as_ref()
            .expect("summaries were loaded")
            .as_deref()
            .map_err(Clone::clone)
    }

    fn tokens(&mut self) -> ProtocolResult<&TokenAccountStore> {
        self.tokens
            .get_or_insert_with(|| {
                self.server
                    .token_accounts_path
                    .try_exists()
                    .map_err(resource_error)?;
                TokenAccountStore::load(&self.server.token_accounts_path).map_err(resource_error)
            })
            .as_ref()
            .map_err(Clone::clone)
    }

    fn read(&mut self, resource: &StoredResource) -> ProtocolResult<ResourceSnapshot> {
        match resource {
            StoredResource::Providers => Ok(ResourceSnapshot::new(provider_resource())),
            StoredResource::Status(provider) => self.status(*provider),
            StoredResource::Accounts(provider) => self.accounts(*provider),
            StoredResource::Forecast(provider, account) => self.forecast(*provider, account),
        }
    }

    fn status(&mut self, provider: Provider) -> ProtocolResult<ResourceSnapshot> {
        let now = self.now;
        let accounts: Vec<_> = self
            .summaries()?
            .iter()
            .filter(|summary| summary.latest.provider == provider.cli_name())
            .map(stored_observation)
            .collect();
        let complete = accounts
            .iter()
            .all(|account| account["usageComplete"] == true);
        let mut snapshot = ResourceSnapshot::new(json!({
            "provider": provider.cli_name(),
            "dataSource": "history",
            "live": false,
            "quotaCoverage": quota_coverage(complete),
            "allObservationsComplete": complete,
            "accounts": accounts,
        }));
        snapshot.contents["readAt"] = json!(now);
        for account in snapshot.contents["accounts"]
            .as_array_mut()
            .into_iter()
            .flatten()
        {
            add_observation_age(account, now);
        }
        Ok(snapshot)
    }

    fn accounts(&mut self, provider: Provider) -> ProtocolResult<ResourceSnapshot> {
        let tokens = self.tokens()?;
        let active = tokens
            .get_active(provider)
            .map(|account| account.id.as_str());
        let configured: Vec<_> = tokens
            .get_all(provider)
            .iter()
            .map(|account| {
                json!({
                    "tokenAccountId": account.id,
                    "label": account.label,
                    "addedAt": account.added_at,
                    "lastUsedAt": account.last_used,
                    "isDefault": Some(account.id.as_str()) == active,
                })
            })
            .collect();
        let observed: Vec<_> = self
            .summaries()?
            .iter()
            .filter(|summary| summary.latest.provider == provider.cli_name())
            .map(|summary| {
                let latest = &summary.latest;
                json!({
                    "accountId": latest.account_id,
                    "label": summary.label,
                    "email": latest.account_email,
                    "organization": latest.account_org,
                    "lastObservedAt": latest.fetched_at,
                    "usageComplete": summary.usage_complete,
                    "forecastUri": latest.account_id.as_deref()
                        .map(|id| account_uri(provider.cli_name(), id)),
                })
            })
            .collect();
        Ok(ResourceSnapshot::new(json!({
            "provider": provider.cli_name(),
            "configuredAccounts": configured,
            "observedAccounts": observed,
            "note": "Configured accounts select caut's default token; observed accounts are historical identities, not active provider logins.",
        })))
    }

    fn forecast(&mut self, provider: Provider, account: &str) -> ProtocolResult<ResourceSnapshot> {
        let summary = select_observed_account(self.summaries()?, provider, account)?.clone();
        let latest = &summary.latest;
        let as_of = latest.fetched_at;
        let id = latest.account_id.as_deref().ok_or_else(|| {
            (
                code::RESOURCE_NOT_FOUND,
                "Observation has no account ID".to_string(),
            )
        })?;
        let connection = self.history()?.ok_or_else(|| {
            (
                code::RESOURCE_NOT_FOUND,
                "No stored account history".to_string(),
            )
        })?;
        // Query only this registry ID. Evaluate at its observation time, never
        // synthesize a current sample for an inactive or stale account.
        let db = MultiAccountDb::new(connection);
        let history: Vec<_> = db
            .get_snapshots_in_range(id, as_of - chrono::Duration::hours(6), as_of)
            .map_err(resource_error)?
            .into_iter()
            .filter(|record| record.provider == provider.cli_name())
            .map(|record| forecast_sample(record, provider))
            .collect();
        let usage_history =
            load_usage_history(&history, |id| db.get_usage_snapshot(id)).map_err(resource_error)?;
        let additional = forecast_additional_quotas(
            &summary.usage,
            &usage_history,
            chrono::Duration::hours(6),
            as_of,
        );
        let forecast = forecast_account_primary(
            provider.cli_name(),
            &summary.usage,
            &history,
            &usage_history,
            chrono::Duration::hours(6),
            as_of,
        );
        let mut snapshot = ResourceSnapshot::new(json!({
            "provider": provider.cli_name(),
            "accountId": latest.account_id,
            "label": summary.label,
            "email": latest.account_email,
            "organization": latest.account_org,
            "dataSource": "history",
            "live": false,
            "observedAt": as_of,
            "forecastAsOf": as_of,
            "primaryUsedPercent": latest.primary_used_pct,
            "primaryResetsAt": latest.primary_resets_at,
            "primaryForecast": forecast,
            "secondaryForecast": forecast_account_secondary(
                provider.cli_name(), &summary.usage, &usage_history, chrono::Duration::hours(6), as_of,
            ),
            "tertiaryForecast": forecast_account_tertiary(
                provider.cli_name(), &summary.usage, &usage_history, chrono::Duration::hours(6), as_of,
            ),
            "scopedForecasts": additional.scoped_forecasts,
            "providerCostForecast": additional.provider_cost_forecast,
            "usage": summary.usage,
            "usageComplete": summary.usage_complete,
            "quotaCoverage": quota_coverage(summary.usage_complete),
            "healthAtObservation": stored_health(&summary),
            "historySamples": history.len(),
        }));
        add_observation_age(&mut snapshot.contents, self.now);
        snapshot.contents["readAt"] = json!(self.now);
        Ok(snapshot)
    }
}

/// Adapt persisted account rows to the existing account-aware forecast engine.
fn forecast_sample(record: UsageSnapshotRecord, provider: Provider) -> StoredSnapshot {
    StoredSnapshot {
        id: record.id,
        provider,
        fetched_at: record.fetched_at,
        source: record.source,
        primary_used_pct: record.primary_used_pct,
        primary_window_minutes: record.primary_window_minutes,
        primary_resets_at: record.primary_resets_at,
        secondary_used_pct: record.secondary_used_pct,
        secondary_window_minutes: record.secondary_window_minutes,
        secondary_resets_at: record.secondary_resets_at,
        tertiary_used_pct: record.tertiary_used_pct,
        tertiary_window_minutes: record.tertiary_window_minutes,
        tertiary_resets_at: record.tertiary_resets_at,
        cost_today_usd: record.cost_today_usd,
        cost_mtd_usd: record.cost_mtd_usd,
        credits_remaining: record.credits_remaining,
        account_email: record.account_email,
        account_org: record.account_org,
        fetch_duration_ms: record.fetch_duration_ms,
        created_at: record.created_at,
    }
}

fn select_observed_account<'a>(
    summaries: &'a [AccountUsageSummary],
    provider: Provider,
    selector: &str,
) -> ProtocolResult<&'a AccountUsageSummary> {
    let matches_provider =
        |summary: &&AccountUsageSummary| summary.latest.provider == provider.cli_name();
    // Prefer IDs so every ambiguous display name has an unambiguous escape.
    if let Some(summary) = summaries
        .iter()
        .filter(matches_provider)
        .find(|summary| summary.latest.account_id.as_deref() == Some(selector))
    {
        return Ok(summary);
    }
    let mut matches = summaries.iter().filter(matches_provider).filter(|summary| {
        summary.label.as_deref() == Some(selector)
            || summary.latest.account_email.as_deref() == Some(selector)
    });
    let summary = matches.next().ok_or_else(|| {
        (
            code::RESOURCE_NOT_FOUND,
            format!(
                "No stored observation for {} account '{selector}'",
                provider.cli_name()
            ),
        )
    })?;
    if matches.next().is_some() {
        return Err((
            code::INVALID_PARAMS,
            format!(
                "Account '{selector}' is ambiguous; use accountId from caut://accounts/{}",
                provider.cli_name(),
            ),
        ));
    }
    Ok(summary)
}

fn stored_observation(summary: &AccountUsageSummary) -> Value {
    let latest = &summary.latest;
    let usage = &summary.usage;
    let mut windows: Vec<_> = [
        ("primary", usage.primary.as_ref()),
        ("secondary", usage.secondary.as_ref()),
        ("tertiary", usage.tertiary.as_ref()),
    ]
    .into_iter()
    .filter_map(|(kind, window)| window.map(|window| stored_window(kind, window)))
    .collect();
    for scoped in &usage.scoped {
        let mut window = stored_window("scoped", &scoped.window);
        window["label"] = json!(scoped.label);
        window["scopeKind"] = json!(scoped.kind);
        window["severity"] = json!(scoped.severity);
        window["isActive"] = json!(scoped.is_active);
        windows.push(window);
    }
    json!({
        "accountId": latest.account_id,
        "label": summary.label,
        "email": latest.account_email,
        "organization": latest.account_org,
        "snapshotId": latest.id,
        "source": latest.source,
        "observedAt": latest.fetched_at,
        "windows": windows,
        "providerCost": usage.provider_cost,
        "usage": usage,
        "usageComplete": summary.usage_complete,
        "quotaCoverage": quota_coverage(summary.usage_complete),
        "healthAtObservation": stored_health(summary),
        "creditsRemaining": latest.credits_remaining,
        "forecastUri": latest.account_id.as_deref()
            .map(|id| account_uri(&latest.provider, id)),
    })
}

/// Preserve provider metadata without adding volatile countdowns to revisions.
fn stored_window(kind: &str, window: &RateWindow) -> Value {
    json!({
        "kind": kind,
        "usedPercent": window.used_percent,
        "remainingPercent": window.remaining_percent(),
        "windowMinutes": window.window_minutes,
        "resetsAt": window.resets_at,
        "resetDescription": window.reset_description,
    })
}

const fn quota_coverage(complete: bool) -> &'static [&'static str] {
    if complete {
        &["primary", "secondary", "tertiary", "scoped", "providerCost"]
    } else {
        &["primary", "secondary", "tertiary"]
    }
}

fn stored_health(summary: &AccountUsageSummary) -> &'static str {
    let worst = summary.usage.worst_used_percent();
    // Legacy rows never captured scoped allowances or spend budgets. They
    // can prove exhaustion, but cannot establish that an account is healthy.
    observation_health(
        summary.usage.ordinary_usage_allowed,
        worst.filter(|&used| summary.usage_complete || used >= 100.0),
    )
}

fn add_observation_age(value: &mut Value, now: DateTime<Utc>) {
    let observed = value["observedAt"]
        .as_str()
        .and_then(|at| DateTime::parse_from_rfc3339(at).ok())
        .map(|at| at.with_timezone(&Utc));
    if let Some(observed) = observed {
        let age = (now - observed).num_seconds().max(0);
        value["ageSeconds"] = json!(age);
        value["stale"] = json!(
            observed > now || u64::try_from(age).unwrap_or(u64::MAX) > DEFAULT_OFFLINE_TTL_SECS
        );
        value["staleAfterSeconds"] = json!(DEFAULT_OFFLINE_TTL_SECS);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::models::{ProviderCostSnapshot, ScopedWindow, UsageSnapshot};
    use crate::core::prediction::MAX_ADDITIONAL_HISTORY_SAMPLES;
    use crate::storage::token_accounts::TokenAccount;
    use crate::storage::{SnapshotTrigger, StoredUsageSnapshot};
    use tokio::io::{AsyncBufReadExt, BufReader};

    fn server() -> (McpServer, tempfile::TempDir) {
        let dir = tempfile::tempdir().unwrap();
        let mut server = McpServer::new(dir.path().join("token-accounts.json"));
        server.history_path = dir.path().join("history.db");
        (server, dir)
    }

    fn hold_local_worker(
        server: &mut McpServer,
    ) -> (
        std::sync::mpsc::Sender<()>,
        tokio::sync::oneshot::Receiver<()>,
    ) {
        let (release, blocked) = std::sync::mpsc::channel();
        let (started, running) = tokio::sync::oneshot::channel();
        let blocked = Mutex::new(blocked);
        let started = Mutex::new(Some(started));
        server.local_work = LocalWork::gated(
            1,
            Duration::from_secs(30),
            Arc::new(move || {
                let started = started.lock().unwrap().take();
                if let Some(started) = started {
                    let _ = started.send(());
                }
                let _ = blocked.lock().unwrap().recv();
            }),
        );
        (release, running)
    }

    async fn next_response<R: AsyncRead + Unpin>(
        responses: &mut tokio::io::Lines<BufReader<R>>,
    ) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(5), responses.next_line())
            .await
            .expect("stdio stalled while native work was blocked")
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn blocked_local_work_keeps_ping_cancel_and_busy_responses_responsive() {
        for tool in [
            "caut_history",
            "caut_report",
            "caut_alerts",
            "caut_account_analytics",
        ] {
            assert_blocked_tool_is_cancellable(tool).await;
        }
    }

    async fn assert_blocked_tool_is_cancellable(tool: &str) {
        let (mut server, _dir) = server();
        let (release, running) = hold_local_worker(&mut server);
        let (mut client_write, server_read) = tokio::io::duplex(8192);
        let (server_write, client_read) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve_transport(server, server_read, server_write));
        let mut responses = BufReader::new(client_read).lines();
        write_message(
            &mut client_write,
            &json!({"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":tool}}),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap();
        for message in [
            json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
            json!({"jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1}}),
            json!({"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"caut_history"}}),
            json!({"jsonrpc":"2.0","id":4,"method":"resources/read","params":{"uri":"caut://status/codex"}}),
            json!({"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"caut_cost","arguments":{"provider":"copilot"}}}),
            json!({"jsonrpc":"2.0","id":6,"method":"tools/call","params":{"name":"caut_budget"}}),
            json!({"jsonrpc":"2.0","id":7,"method":"tools/call","params":{"name":"caut_cost","arguments":{"provider":"claude"}}}),
            json!({"jsonrpc":"2.0","id":8,"method":"resources/read","params":{"uri":"caut://providers"}}),
        ] {
            write_message(&mut client_write, &message).await.unwrap();
        }
        let mut replies = BTreeMap::new();
        for _ in 0..7 {
            let response = next_response(&mut responses).await;
            replies.insert(response["id"].as_u64().unwrap(), response);
        }
        assert!(!replies.contains_key(&1), "cancelled RPC must not reply");
        assert_eq!(replies[&2]["result"], json!({}));
        for id in [3, 6, 7] {
            assert_eq!(replies[&id]["result"]["isError"], true);
            assert_eq!(
                replies[&id]["result"]["structuredContent"]["errorCode"],
                "local_work_busy"
            );
        }
        assert_eq!(replies[&4]["error"]["code"], code::SERVER_BUSY);
        assert!(
            replies[&5]["result"]["structuredContent"]["error"]
                .as_str()
                .unwrap()
                .contains("supports claude, codex and gemini")
        );
        assert!(replies[&8]["result"]["contents"].is_array());
        drop(client_write);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        // The native read is still blocked after cancellation and EOF. Neither
        // event may keep the transport alive or admit replacement workers.
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn eof_finishes_blocked_requests_with_an_explicit_bounded_drain_error() {
        let (mut server, _dir) = server();
        let (release, running) = hold_local_worker(&mut server);
        let (mut client_write, server_read) = tokio::io::duplex(8192);
        let (server_write, client_read) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve_transport(server, server_read, server_write));
        let mut responses = BufReader::new(client_read).lines();
        write_message(
            &mut client_write,
            &json!([
                {"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"caut_history"}},
                {"jsonrpc":"2.0","id":2,"method":"ping"},
            ]),
        )
        .await
        .unwrap();
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap();
        drop(client_write);
        let response = next_response(&mut responses).await;
        let batch = response.as_array().unwrap();
        let history = batch.iter().find(|response| response["id"] == 1).unwrap();
        assert_eq!(history["result"]["isError"], true);
        assert_eq!(
            history["result"]["structuredContent"]["errorCode"],
            "input_closed_deadline"
        );
        assert_eq!(
            batch.iter().find(|response| response["id"] == 2).unwrap()["result"],
            json!({})
        );
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
    }

    #[tokio::test]
    async fn blocked_resource_poll_does_not_hold_subscription_or_transport_locks() {
        let (mut server, _dir) = server();
        let uri = "caut://status/codex";
        server.subscribe_resource(&json!({"uri":uri})).unwrap();
        let (release, running) = hold_local_worker(&mut server);
        let (mut client_write, server_read) = tokio::io::duplex(8192);
        let (server_write, client_read) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve_transport(server, server_read, server_write));
        let mut responses = BufReader::new(client_read).lines();
        tokio::time::timeout(Duration::from_secs(5), running)
            .await
            .unwrap()
            .unwrap();
        write_message(
            &mut client_write,
            &json!({
                "jsonrpc":"2.0","id":1,"method":"resources/unsubscribe","params":{"uri":uri},
            }),
        )
        .await
        .unwrap();
        assert_eq!(next_response(&mut responses).await["result"], json!({}));
        write_message(
            &mut client_write,
            &json!({"jsonrpc":"2.0","id":2,"method":"ping"}),
        )
        .await
        .unwrap();
        assert_eq!(next_response(&mut responses).await["id"], 2);
        drop(client_write);
        tokio::time::timeout(Duration::from_secs(1), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        release.send(()).unwrap();
    }

    #[test]
    fn cancelled_subscription_reads_cannot_replace_a_later_subscription() {
        let (server, _dir) = server();
        let params = json!({"uri":"caut://status/codex"});
        let first = server.prepare_subscription(&params).unwrap().unwrap();
        server.unsubscribe_resource(&params).unwrap();
        let second = server.prepare_subscription(&params).unwrap().unwrap();
        first.complete("old result".into()).unwrap();
        assert!(!server.has_subscriptions());
        second.complete("new result".into()).unwrap();
        assert!(server.has_subscriptions());
        server.unsubscribe_resource(&params).unwrap();
        let cancelled = server.prepare_subscription(&params).unwrap().unwrap();
        drop(cancelled);
        assert!(server.subscriptions.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn cancellation_discards_subscription_results_before_transport_publication() {
        let (server, _dir) = server();
        let server = Arc::new(server);
        let mut calls = PendingCalls::default();
        assert!(
            calls
                .submit(
                    &server,
                    json!({
                        "jsonrpc":"2.0","id":1,"method":"resources/subscribe",
                        "params":{"uri":"caut://status/codex"},
                    }),
                    None
                )
                .await
                .is_none()
        );
        let ready = calls.tasks.join_next_with_id().await.unwrap();
        assert!(!server.has_subscriptions());
        calls
            .submit(
                &server,
                json!({
                    "jsonrpc":"2.0","method":"notifications/cancelled","params":{"requestId":1},
                }),
                None,
            )
            .await;
        assert!(calls.complete(ready).is_none());
        assert!(server.subscriptions.lock().unwrap().is_empty());
    }

    #[test]
    fn stale_poll_does_not_publish_into_a_replacement_subscription() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        let params = json!({"uri":"caut://status/codex"});
        persist_observation(&store, "codex", "team", "a", 30.0, now);
        server.subscribe_resource(&params).unwrap();
        let resources = server.subscribed_resources();
        persist_observation(
            &store,
            "codex",
            "team",
            "a",
            40.0,
            now + chrono::Duration::seconds(1),
        );
        let updates = server.read_subscriptions(resources, now);
        persist_observation(
            &store,
            "codex",
            "team",
            "a",
            50.0,
            now + chrono::Duration::seconds(2),
        );
        server.unsubscribe_resource(&params).unwrap();
        server.subscribe_resource(&params).unwrap();
        assert_eq!(server.publish_resource_updates(updates), [] as [Value; 0]);
        assert_eq!(server.resource_updates(now), [] as [Value; 0]);
    }

    fn window(used: f64) -> RateWindow {
        RateWindow {
            used_percent: used,
            window_minutes: Some(300),
            resets_at: None,
            reset_description: None,
        }
    }

    fn payload(
        provider: &str,
        account: Option<&str>,
        primary: f64,
        secondary: f64,
    ) -> ProviderPayload {
        ProviderPayload {
            provider: provider.to_string(),
            account: account.map(str::to_string),
            version: None,
            source: "api".to_string(),
            observation_scope: None,
            selected_account_id: None,
            cache: None,
            forecasts: None,
            status: None,
            usage: UsageSnapshot {
                primary: Some(window(primary)),
                secondary: Some(window(secondary)),
                ..UsageSnapshot::empty()
            },
            credits: None,
            antigravity_plan_info: None,
            openai_dashboard: None,
            auth_warning: None,
        }
    }

    #[tokio::test]
    async fn bounded_tool_calls_release_capacity_after_cancellation() {
        let (server, _dir) = server();
        let server = Arc::new(server);
        let mut calls = PendingCalls::default();
        let request = |id| {
            json!({
                "jsonrpc": "2.0", "id": id, "method": "tools/call",
                "params": { "name": "caut_usage_status", "arguments": { "provider": 42 } }
            })
        };
        for id in 0..MAX_TOOL_CALLS {
            assert!(calls.submit(&server, request(id), None).await.is_none());
        }
        let duplicate = calls.submit(&server, request(0), None).await.unwrap();
        assert_eq!(duplicate["error"]["code"], code::INVALID_REQUEST);
        assert!(duplicate["id"].is_null());
        let busy = calls
            .submit(&server, request(MAX_TOOL_CALLS), None)
            .await
            .unwrap();
        assert_eq!(busy["error"]["code"], code::SERVER_BUSY);
        assert_eq!(busy["id"], MAX_TOOL_CALLS);
        let cancel = json!({
            "jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 0}
        });
        assert!(calls.submit(&server, cancel, None).await.is_none());
        let mut ids = Vec::new();
        while let Some(result) = calls.tasks.join_next_with_id().await {
            if let Some(reply) = calls.complete(result) {
                ids.push(reply["id"].as_u64().unwrap());
            }
        }
        ids.sort_unstable();
        assert_eq!(ids, (1..MAX_TOOL_CALLS as u64).collect::<Vec<_>>());
        assert!(calls.requests.is_empty());
        assert!(
            calls
                .submit(&server, request(MAX_TOOL_CALLS + 1), None)
                .await
                .is_none()
        );
    }

    #[tokio::test]
    async fn initialize_negotiates_protocol_version() {
        let (server, _dir) = server();
        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2024-11-05","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#)
            .await
            .unwrap();
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"]["protocolVersion"], "2024-11-05");
        assert_eq!(response["result"]["serverInfo"]["name"], "caut");
        assert!(response["result"]["capabilities"]["tools"].is_object());

        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"initialize","params":{"protocolVersion":"1999-01-01"}}"#)
            .await
            .unwrap();
        assert_eq!(
            response["result"]["protocolVersion"],
            SUPPORTED_PROTOCOL_VERSIONS[0]
        );
    }

    #[tokio::test]
    async fn notifications_get_no_reply_and_ping_does() {
        let (server, _dir) = server();
        assert!(
            server
                .handle_line(r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#)
                .await
                .is_none()
        );
        let pong = server
            .handle_line(r#"{"jsonrpc":"2.0","id":"a","method":"ping"}"#)
            .await
            .unwrap();
        assert_eq!(pong["id"], "a");
        assert_eq!(pong["result"], json!({}));
    }

    #[tokio::test]
    async fn protocol_errors() {
        let (server, _dir) = server();
        let parse = server.handle_line("{not json").await.unwrap();
        assert_eq!(parse["error"]["code"], code::PARSE_ERROR);
        let missing = server
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"nope"}"#)
            .await
            .unwrap();
        assert_eq!(missing["error"]["code"], code::METHOD_NOT_FOUND);
        let unknown_tool = server
            .handle_line(r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"x"}}"#)
            .await
            .unwrap();
        assert_eq!(unknown_tool["error"]["code"], code::INVALID_PARAMS);
        let batch = server
            .handle_line(r#"[{"jsonrpc":"2.0","id":5,"method":"ping"},{"jsonrpc":"2.0","method":"notifications/x"}]"#)
            .await
            .unwrap();
        assert_eq!(batch.as_array().unwrap().len(), 1);
    }

    #[tokio::test]
    async fn malformed_envelopes_cannot_reserve_subscriptions_or_dispatch_tools() {
        let (server, _dir) = server();
        let server = Arc::new(server);
        let mut calls = PendingCalls::default();
        for message in [
            json!([]),
            json!(true),
            json!({}),
            json!({"id": 1, "method": "resources/subscribe", "params":{"uri":"caut://providers"}}),
            json!({"jsonrpc":"1.0", "id":1, "method":"tools/call", "params":{"name":"caut_history"}}),
            json!({"jsonrpc":"2.0", "id": null, "method":"ping"}),
            json!({"jsonrpc":"2.0", "id": 1.5, "method":"ping"}),
            json!({"jsonrpc":"2.0", "id": {}, "method":"ping"}),
            json!({"jsonrpc":"2.0", "id": 1, "method":"ping", "result":{}}),
        ] {
            let line = message.to_string();
            let direct = server.handle_line(&line).await.unwrap();
            let transport = calls.receive(&server, Ok(line)).await.unwrap();
            assert_eq!(direct, transport);
            assert_eq!(transport["error"]["code"], code::INVALID_REQUEST);
            assert_eq!(transport["id"], Value::Null);
        }
        assert!(calls.tasks.is_empty());
        assert!(server.subscriptions.lock().unwrap().is_empty());

        let batch = json!([
            {"jsonrpc":"2.0", "id":9, "result":{}},
            {"jsonrpc":"2.0", "id":10, "error":{"code":-32600,"message":"Invalid request"}},
            {"jsonrpc":"2.0", "method":"notifications/initialized"},
            {"jsonrpc":"2.0", "id":"bad-params", "method":"ping", "params":[]},
            {"jsonrpc":"2.0", "id":-1, "method":"ping"}
        ])
        .to_string();
        let replies = calls.receive(&server, Ok(batch)).await.unwrap();
        let replies = replies.as_array().unwrap();
        assert_eq!(replies.len(), 2);
        assert_eq!(replies[0]["id"], "bad-params");
        assert_eq!(replies[0]["error"]["code"], code::INVALID_PARAMS);
        assert_eq!(replies[1]["id"], -1);
        assert_eq!(replies[1]["result"], json!({}));
    }

    #[tokio::test]
    async fn tools_list_has_schemas() {
        let (server, _dir) = server();
        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/list"}"#)
            .await
            .unwrap();
        let tools = response["result"]["tools"].as_array().unwrap();
        let names: Vec<_> = tools.iter().map(|t| t["name"].as_str().unwrap()).collect();
        assert_eq!(
            names,
            [
                "caut_usage_status",
                "caut_recommend_account",
                "caut_switch_account",
                "caut_forecast",
                "caut_cost",
                "caut_history",
                "caut_report",
                "caut_alerts",
                "caut_account_analytics",
                "caut_budget"
            ]
        );
        for tool in tools {
            assert_eq!(tool["inputSchema"]["type"], "object");
        }
    }

    #[tokio::test]
    async fn alert_tool_validates_before_admitting_bounded_local_work() {
        let (mut server, _dir) = server();
        server.local_work = LocalWork::gated(
            0,
            Duration::from_secs(30),
            Arc::new(|| panic!("invalid or busy alert queries must not read storage")),
        );
        for arguments in [
            json!({"family": null}),
            json!({"provider": null}),
            json!({"account": null}),
            json!({"kind": null}),
            json!({"since": null}),
            json!({"until": null}),
            json!({"cursor": null}),
            json!({"limit": null}),
            json!({"limit": "1"}),
            json!({"limit": 0}),
            json!({"limit": 1001}),
            json!({"family": "both"}),
            json!({"provider": "both"}),
            json!({"account": " "}),
            json!({"kind": "other"}),
            json!({"family": "budget", "kind": "threshold"}),
            json!({"until": "2999-01-01"}),
            json!({"since": "2025-01-02", "until": "2025-01-01"}),
            json!({"cursor": "invalid"}),
            json!({"path": "/other/history"}),
        ] {
            let result = server
                .call_tool(&json!({"name": "caut_alerts", "arguments": arguments}))
                .await
                .unwrap();
            assert_eq!(result["isError"], true, "{arguments}: {result}");
            assert_eq!(result["structuredContent"]["errorCode"], Value::Null);
        }
        let busy = server
            .call_tool(&json!({"name": "caut_alerts", "arguments": {}}))
            .await
            .unwrap();
        assert_eq!(busy["structuredContent"]["errorCode"], "local_work_busy");
        assert_eq!(busy["structuredContent"]["retryable"], true);
        assert!(!server.history_path.exists());
    }

    #[tokio::test]
    async fn report_tool_validates_before_admitting_bounded_local_work() {
        let (mut server, _dir) = server();
        server.local_work = LocalWork::gated(
            0,
            Duration::from_secs(30),
            Arc::new(|| panic!("a saturated worker pool must not start report scans")),
        );
        for arguments in [
            json!({"period": null}),
            json!({"since": null}),
            json!({"until": null}),
            json!({"provider": null}),
            json!({"limit": null}),
            json!({"limit": "20"}),
            json!({"limit": 0}),
            json!({"limit": 1001}),
            json!({"provider": "cursor"}),
            json!({"period": "day"}),
            json!({"period": "week", "since": "2025-01-01"}),
            json!({"until": "2025-01-01"}),
            json!({"since": "2999-01-01"}),
            json!({"since": "2025-01-02", "until": "2025-01-01"}),
            json!({"path": "/another/native/log"}),
        ] {
            let result = server
                .call_tool(&json!({"name": "caut_report", "arguments": arguments}))
                .await
                .unwrap();
            assert_eq!(result["isError"], true, "{arguments}: {result}");
            assert!(result["structuredContent"]["error"].is_string());
            assert_eq!(result["structuredContent"]["errorCode"], Value::Null);
        }
        let busy = server
            .call_tool(&json!({"name": "caut_report", "arguments": {}}))
            .await
            .unwrap();
        assert_eq!(busy["isError"], true);
        assert_eq!(busy["structuredContent"]["errorCode"], "local_work_busy");
        assert_eq!(busy["structuredContent"]["retryable"], true);
        let ping = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"ping"}"#)
            .await
            .unwrap();
        assert_eq!(ping["result"], json!({}));
        assert!(!server.history_path.exists());
    }

    #[tokio::test]
    async fn providers_resource_lists_every_provider() {
        let (server, _dir) = server();
        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"resources/read","params":{"uri":"caut://providers"}}"#)
            .await
            .unwrap();
        let text = response["result"]["contents"][0]["text"].as_str().unwrap();
        let providers: Vec<Value> = serde_json::from_str(text).unwrap();
        assert_eq!(providers.len(), Provider::ALL.len());
        let bad = server
            .handle_line(
                r#"{"jsonrpc":"2.0","id":2,"method":"resources/read","params":{"uri":"caut://x"}}"#,
            )
            .await
            .unwrap();
        assert_eq!(bad["error"]["code"], code::RESOURCE_NOT_FOUND);
    }

    #[tokio::test]
    async fn switch_account_sets_active_and_reports_errors_as_tool_errors() {
        let (server, _dir) = server();
        let mut store = TokenAccountStore::load(&server.token_accounts_path).unwrap();
        store
            .add(Provider::Zai, TokenAccount::new("personal", "a"))
            .unwrap();
        store
            .add(Provider::Zai, TokenAccount::new("team", "b"))
            .unwrap();
        store.save().unwrap();

        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"caut_switch_account","arguments":{"provider":"zai","account":"team"}}}"#)
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], false);
        assert_eq!(
            response["result"]["structuredContent"]["previousAccount"],
            "personal"
        );
        assert_eq!(
            response["result"]["structuredContent"]["activeAccount"],
            "team"
        );
        let store = TokenAccountStore::load(&server.token_accounts_path).unwrap();
        assert_eq!(store.get_active(Provider::Zai).unwrap().label, "team");

        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"caut_switch_account","arguments":{"provider":"zai","account":"nobody"}}}"#)
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true);
        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"caut_switch_account","arguments":{"provider":"bogus","account":"x"}}}"#)
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true);

        let now = chrono::Utc::now();
        let history = HistoryStore::open_read_only(&server.history_path)
            .unwrap()
            .unwrap();
        let events = history
            .switch_history()
            .list(&crate::storage::switches::SwitchFilter {
                provider: Some(Provider::Zai),
                since: now - chrono::Duration::hours(1),
                until: now,
                limit: 100,
            })
            .unwrap();
        assert_eq!(events.len(), 2);
        assert!(
            events
                .iter()
                .all(|event| event.origin == "mcp" && event.scope == "caut_default")
        );
        assert!(events.iter().any(|event| event.status == "succeeded"));
        assert!(events.iter().any(|event| event.status == "failed"
            && event.requested_account.as_deref() == Some("nobody")));
    }

    #[tokio::test]
    async fn cost_rejects_providers_without_local_logs() {
        let (server, _dir) = server();
        let response = server
            .handle_line(r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":{"name":"caut_cost","arguments":{"provider":"zai"}}}"#)
            .await
            .unwrap();
        assert_eq!(response["result"]["isError"], true);
    }

    #[test]
    fn health_grades() {
        assert_eq!(health(None), "unknown");
        assert_eq!(health(Some(10.0)), "ok");
        assert_eq!(health(Some(80.0)), "warning");
        assert_eq!(health(Some(95.0)), "critical");
        assert_eq!(health(Some(100.0)), "exhausted");
    }

    #[test]
    fn worst_window_includes_scoped_and_cost() {
        let mut p = payload("claude", None, 10.0, 20.0);
        assert_eq!(worst_used_percent(&p), Some(20.0));
        p.usage.scoped.push(ScopedWindow {
            label: "Opus".into(),
            kind: None,
            severity: None,
            is_active: false,
            window: window(100.0),
        });
        assert_eq!(worst_used_percent(&p), Some(100.0));
        let mut q = payload("cursor", None, 5.0, 5.0);
        q.usage.provider_cost = Some(ProviderCostSnapshot {
            used: 9.0,
            limit: 10.0,
            currency_code: "USD".into(),
            period: None,
            resets_at: None,
            updated_at: Utc::now(),
        });
        assert_eq!(worst_used_percent(&q), Some(90.0));
        let summary = payload_summary(&q, Utc::now());
        assert_eq!(summary["health"], "critical");
        assert_eq!(summary["windows"][0]["name"], "Total");
    }

    #[test]
    fn permission_denial_is_visible_in_tools_and_saved_resources_without_inventing_usage() {
        let (server, _dir) = server();
        let mut observation = payload("codex", Some("work"), 2.0, 12.0);
        observation.usage.ordinary_usage_allowed = Some(false);
        let summary = payload_summary(&observation, Utc::now());
        assert_eq!(summary["health"], "blocked");
        assert_eq!(summary["ordinaryUsageAllowed"], false);
        assert_eq!(summary["worstUsedPercent"], 12.0);
        let forecast = forecast_payload(&observation, None, &[], Utc::now());
        assert_eq!(forecast["ordinaryUsageAllowed"], false);

        let store = HistoryStore::open(&server.history_path).unwrap();
        store
            .record_fetch(&observation, SnapshotTrigger::Manual, Some("work-id"), None)
            .unwrap();
        let saved = read_stored_resource(&server, "caut://status/codex");
        let account = &saved["accounts"][0];
        assert_eq!(account["healthAtObservation"], "blocked");
        assert_eq!(account["usage"]["ordinaryUsageAllowed"], false);
        assert_eq!(account["windows"][0]["usedPercent"], 2.0);
        let stored_forecast =
            read_stored_resource(&server, account["forecastUri"].as_str().unwrap());
        assert_eq!(stored_forecast["healthAtObservation"], "blocked");

        let results = UsageResults {
            payloads: vec![observation],
            errors: vec![],
        };
        let report = recommendation(Provider::Codex, &results, 0.0, Some("work"));
        assert!(report["recommended"].is_null());
        assert!(
            report["reason"]
                .as_str()
                .unwrap()
                .contains("blocked ordinary usage")
        );
    }

    #[test]
    fn cached_headroom_never_drives_switch_recommendations_or_forecasts() {
        let mut cached = payload("codex", Some("cached"), 1.0, 1.0);
        cached.cache = Some(crate::core::models::UsageCacheInfo {
            cached_at: Utc::now() - chrono::Duration::hours(2),
            age_seconds: 7200,
            stale: true,
            reason: "fallback".to_string(),
            fetch_error: Some("offline".to_string()),
        });
        let summary = payload_summary(&cached, Utc::now());
        assert_eq!(summary["cache"]["reason"], "fallback");
        let forecast = forecast_payload(&cached, None, &[], Utc::now());
        assert!(forecast["primaryForecast"].is_null());
        assert!(forecast["windows"][0]["pace"].is_null());
        let results = UsageResults {
            payloads: vec![cached, payload("codex", Some("live"), 40.0, 50.0)],
            errors: vec!["cached account unavailable".to_string()],
        };
        let recommendation = recommendation(Provider::Codex, &results, 20.0, None);
        assert_eq!(recommendation["recommended"]["account"], "live");
        assert_eq!(recommendation["candidates"].as_array().unwrap().len(), 1);
    }

    #[test]
    fn recommendation_picks_most_headroom_above_threshold() {
        let results = UsageResults {
            payloads: vec![
                payload("zai", Some("personal"), 80.0, 30.0),
                payload("zai", Some("team"), 10.0, 40.0),
            ],
            errors: vec!["zai [old]: auth".into()],
        };
        let rec = recommendation(Provider::Zai, &results, 20.0, Some("personal"));
        assert_eq!(rec["recommended"]["account"], "team");
        assert_eq!(rec["recommended"]["remainingPercent"], 60.0);
        assert_eq!(rec["recommended"]["isActive"], false);
        assert_eq!(rec["candidates"].as_array().unwrap().len(), 2);
        assert_eq!(rec["errors"][0], "zai [old]: auth");

        let rec = recommendation(Provider::Zai, &results, 70.0, None);
        assert!(rec["recommended"].is_null());
        assert!(
            rec["reason"]
                .as_str()
                .unwrap()
                .contains("No account has at least 70%")
        );

        let empty = UsageResults {
            payloads: vec![],
            errors: vec![],
        };
        let rec = recommendation(Provider::Zai, &empty, 20.0, None);
        assert!(rec["recommended"].is_null());
    }

    #[test]
    fn forecast_reports_pace_and_history_velocity() {
        let now = Utc::now();
        let mut p = payload("codex", None, 50.0, 70.0);
        p.usage.updated_at = now;
        p.usage.secondary = Some(RateWindow {
            used_percent: 70.0,
            window_minutes: Some(10_080),
            resets_at: Some(now + chrono::Duration::hours(84)),
            reset_description: None,
        });
        let value = forecast_payload(&p, None, &[], now);
        assert_eq!(
            value["windows"][1]["summary"],
            "20% in deficit · Runs out in 1d 12h"
        );
        assert!(value["primaryVelocityPercentPerHour"].is_null());
        assert_eq!(value["forecastAsOf"], json!(now));
        let delayed = forecast_payload(&p, None, &[], now + chrono::Duration::days(5));
        assert_eq!(value, delayed);

        p.usage.updated_at = now + chrono::Duration::minutes(1);
        let future = forecast_payload(&p, None, &[], now);
        assert!(future["windows"][1]["pace"].is_null());
        assert!(future["windows"][1]["summary"].is_null());

        p.usage = UsageSnapshot::empty();
        let empty = forecast_payload(&p, None, &[], now);
        assert_eq!(empty["scopedForecasts"], json!([]));
        assert!(empty["primaryForecast"].is_null());
        assert!(empty["providerCostForecast"].is_null());
    }

    #[test]
    fn vertex_rate_gauges_never_claim_pace_or_exhaustion_forecasts() {
        let now = DateTime::parse_from_rfc3339("2026-11-30T12:30:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let window = RateWindow {
            used_percent: 80.0,
            window_minutes: Some(60),
            resets_at: Some(now + chrono::Duration::minutes(30)),
            reset_description: None,
        };
        // The numbers alone resemble a cumulative quota. Vertex reports a
        // sampled rate gauge, so extrapolating them would invent exhaustion.
        assert!(UsagePace::of(&window, now).is_some());
        let mut observation = payload("vertexai", Some("project-a"), 0.0, 0.0);
        observation.usage = UsageSnapshot {
            scoped: vec![ScopedWindow {
                label: "Requests per hour".to_string(),
                kind: Some("vertexai_rate_v2".to_string()),
                severity: None,
                is_active: true,
                window,
            }],
            updated_at: now,
            ..UsageSnapshot::empty()
        };

        for forecast in [
            forecast_payload(&observation, None, &[], now),
            forecast_from_store(&observation, None, now),
        ] {
            assert_eq!(forecast["windows"].as_array().unwrap().len(), 1);
            assert_eq!(forecast["windows"][0]["usedPercent"], 80.0);
            assert_eq!(
                forecast["windows"][0]["resetsAt"],
                json!(now + chrono::Duration::minutes(30))
            );
            assert!(forecast["windows"][0]["pace"].is_null());
            assert!(forecast["windows"][0]["summary"].is_null());
            assert!(forecast["primaryForecast"].is_null());
            assert!(forecast["primaryVelocityPercentPerHour"].is_null());
            assert!(forecast["primaryHoursToLimit"].is_null());
            assert_eq!(forecast["scopedForecasts"], json!([]));
            assert!(forecast["providerCostForecast"].is_null());
        }
    }

    #[tokio::test]
    async fn malformed_arguments_fail_before_fetching_usage() {
        let (server, _dir) = server();
        for (name, arguments) in [
            ("caut_usage_status", json!({"provider": 42})),
            (
                "caut_forecast",
                json!({"provider": "codex", "account": false}),
            ),
            ("caut_forecast", json!({"all_accounts": "yes"})),
            ("caut_usage_status", json!({"source": ""})),
            ("caut_cost", json!({"provider": false})),
            ("caut_budget", json!({"provider": false})),
            ("caut_budget", json!({"provider": "unknown-service"})),
            ("caut_budget", json!({"config": "/other/budgets.toml"})),
            ("caut_budget", json!({"action": "init"})),
        ] {
            let response = server
                .handle_message(json!({
                    "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                    "params": {"name": name, "arguments": arguments},
                }))
                .await
                .unwrap();
            assert_eq!(response["result"]["isError"], true);
        }
        let response = server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 2, "method": "tools/call",
                "params": {"name": "caut_forecast", "arguments": []},
            }))
            .await
            .unwrap();
        assert_eq!(response["error"]["code"], code::INVALID_PARAMS);
    }

    #[tokio::test]
    async fn recommendations_require_valid_thresholds_and_switchable_accounts() {
        let (server, _dir) = server();
        for value in [json!(-1), json!(101), json!("20"), Value::Null] {
            let response = server
                .recommend_account(&json!({"provider": "zai", "min_remaining_percent": value}))
                .await;
            assert!(response.is_err());
        }
        crate::assert_float_eq!(minimum_remaining(&json!({})).unwrap(), 20.0, f64::EPSILON);
        crate::assert_float_eq!(
            minimum_remaining(&json!({"min_remaining_percent": 0})).unwrap(),
            0.0,
            f64::EPSILON
        );
        assert!(
            server
                .recommend_account(&json!({"provider": "zai"}))
                .await
                .is_err()
        );

        let unsupported = Provider::ALL
            .iter()
            .find(|provider| !provider.supports_token_accounts())
            .unwrap();
        let args = json!({"provider": unsupported.cli_name(), "account": "team"});
        assert!(server.switch_account(&args).is_err());
        assert!(server.recommend_account(&args).await.is_err());
    }

    #[test]
    fn forecast_forwards_account_and_validates_selectors() {
        let args = usage_args_from_tool(&json!({
            "provider": "zai", "account": "team", "source": "api",
        }))
        .unwrap();
        assert_eq!(args.provider.as_deref(), Some("zai"));
        assert_eq!(args.account.as_deref(), Some("team"));
        assert_eq!(args.source.as_deref(), Some("api"));
        assert!(!args.all_accounts);
        assert!(
            usage_args_from_tool(&json!({
                "provider": "zai", "account": "team", "all_accounts": true,
            }))
            .is_err()
        );
        for provider in ["zai", "both", "all"] {
            let args = usage_args_from_tool(&json!({
                "provider": provider, "all_accounts": true,
            }))
            .unwrap();
            assert_eq!(args.provider.as_deref(), Some(provider));
            assert!(args.all_accounts);
        }
    }

    #[test]
    fn recommendations_never_choose_exhausted_or_unknown_quota() {
        let mut unknown = payload("zai", Some("unknown"), f64::NAN, -1.0);
        unknown.usage.secondary = None;
        let results = UsageResults {
            payloads: vec![payload("zai", Some("spent"), 100.0, 10.0), unknown],
            errors: vec![],
        };
        let recommendation = recommendation(Provider::Zai, &results, 0.0, Some("spent"));
        assert!(recommendation["recommended"].is_null());
        assert!(recommendation["howToSwitch"].is_null());
        assert_eq!(recommendation["candidates"].as_array().unwrap().len(), 1);
        assert!(
            recommendation["reason"]
                .as_str()
                .unwrap()
                .contains("exhausted")
        );
    }

    #[test]
    fn recommendations_prefer_active_account_when_headroom_ties() {
        let results = UsageResults {
            payloads: vec![
                payload("zai", Some("personal"), 30.0, 40.0),
                payload("zai", Some("team"), 30.0, 40.0),
            ],
            errors: vec![],
        };
        let value = recommendation(Provider::Zai, &results, 20.0, Some("team"));
        assert_eq!(value["recommended"]["account"], "team");
        assert_eq!(value["recommended"]["isActive"], true);
    }

    #[test]
    fn forecasts_only_use_the_selected_accounts_history() {
        use crate::storage::multi_account::SnapshotTrigger;

        let dir = tempfile::tempdir().unwrap();
        let store = HistoryStore::open(&dir.path().join("history.db")).unwrap();
        let now = Utc::now();
        for (account, token_id, samples) in [
            ("personal", "personal-token-id", [20.0, 30.0, 40.0]),
            ("team", "team-token-id", [10.0, 40.0, 70.0]),
        ] {
            for (index, used) in samples.into_iter().enumerate() {
                let mut sample = payload("codex", Some(account), used, 0.0);
                let hours_ago = 3 - i64::try_from(index).unwrap();
                sample.usage.updated_at = now - chrono::Duration::hours(hours_ago);
                store
                    .record_fetch(&sample, SnapshotTrigger::Manual, Some(token_id), None)
                    .unwrap();
            }
        }

        // The fixtures must be observed at the forecast's reference time;
        // payload() otherwise timestamps them after the captured `now`.
        let mut personal = payload("codex", Some("personal"), 50.0, 0.0);
        personal.usage.updated_at = now;
        let mut team = payload("codex", Some("team"), 80.0, 0.0);
        team.usage.updated_at = now;
        let value = forecast_from_store(&personal, Some(&store), now);
        assert_eq!(value["primaryVelocityPercentPerHour"], 10.0);
        assert_eq!(value["primaryHoursToLimit"], 5.0);
        assert_eq!(value["primaryForecast"]["method"], "recentHistory");
        let value = forecast_from_store(&team, Some(&store), now);
        assert_eq!(value["primaryVelocityPercentPerHour"], 24.0);
        assert_eq!(value["primaryHoursToLimit"], 0.8);
        assert_eq!(value["primaryForecast"]["method"], "recentHistory");

        for account in [Some("unknown"), None] {
            let mut current = payload("codex", account, 50.0, 0.0);
            current.usage.updated_at = now;
            let value = forecast_from_store(&current, Some(&store), now);
            assert!(value["primaryVelocityPercentPerHour"].is_null());
            assert!(value["primaryHoursToLimit"].is_null());
            assert_eq!(value["primaryForecast"]["status"], "insufficientData");
        }
    }

    fn read_stored_resource(server: &McpServer, uri: &str) -> Value {
        let response = server.read_resource(&json!({ "uri": uri })).unwrap();
        serde_json::from_str(response["contents"][0]["text"].as_str().unwrap()).unwrap()
    }

    fn persist_observation(
        store: &HistoryStore,
        provider: &str,
        label: &str,
        token_id: &str,
        used: f64,
        at: DateTime<Utc>,
    ) {
        let mut observation = payload(provider, Some(label), used, 0.0);
        observation.usage.updated_at = at;
        store
            .record_fetch(&observation, SnapshotTrigger::Manual, Some(token_id), None)
            .unwrap();
    }

    async fn call_history(server: &McpServer, arguments: Value) -> Value {
        server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 1, "method": "tools/call",
                "params": { "name": "caut_history", "arguments": arguments },
            }))
            .await
            .unwrap()["result"]
            .clone()
    }

    #[tokio::test]
    async fn history_tool_validates_arguments_without_creating_storage() {
        let (server, _dir) = server();
        let definition = history_tool_definition(&provider_names());
        assert_eq!(definition["annotations"]["readOnlyHint"], true);
        assert_eq!(definition["inputSchema"]["additionalProperties"], false);
        let empty = call_history(&server, json!({})).await;
        assert_eq!(empty["isError"], false);
        assert_eq!(empty["structuredContent"]["data"], json!([]));
        assert_eq!(empty["structuredContent"]["storageAvailable"], false);
        assert_eq!(empty["structuredContent"]["live"], false);
        assert_eq!(empty["structuredContent"]["meta"]["runtime"], "mcp");
        let schema: Value =
            serde_json::from_str(include_str!("../../schemas/caut-v1.schema.json")).unwrap();
        assert!(
            jsonschema::validator_for(&schema)
                .unwrap()
                .is_valid(&empty["structuredContent"])
        );
        let text: Value =
            serde_json::from_str(empty["content"][0]["text"].as_str().unwrap()).unwrap();
        assert_eq!(text, empty["structuredContent"]);
        for args in [
            json!({"provider": "both"}),
            json!({"provider": false}),
            json!({"account": "Work"}),
            json!({"provider": "claude", "account": null}),
            json!({"days": "7"}),
            json!({"days": -1}),
            json!({"days": 0}),
            json!({"days": 3651}),
            json!({"limit": 0}),
            json!({"limit": 1001}),
            json!({"resolution": "hourly"}),
            json!({"cursor": "not-a-cursor"}),
            json!({"cursor": "A".repeat(8200)}),
            json!({"path": "/another/history.sqlite"}),
        ] {
            let result = call_history(&server, args.clone()).await;
            assert_eq!(result["isError"], true, "{args}: {result}");
            assert!(result["structuredContent"]["error"].is_string());
        }
        assert!(!server.history_path.exists());
        assert!(!server.token_accounts_path.exists());
    }

    fn history_tool_fixture(server: &McpServer, label: &str) -> String {
        let store = HistoryStore::open(&server.history_path).unwrap();
        let midnight = Utc::now()
            .date_naive()
            .and_hms_opt(0, 0, 0)
            .unwrap()
            .and_utc();
        let recent = midnight - chrono::Duration::days(1);
        persist_observation(
            &store,
            "claude",
            label,
            "work",
            10.0,
            recent - chrono::Duration::days(1),
        );
        persist_observation(&store, "claude", label, "work", 30.0, recent);
        persist_observation(&store, "claude", "Personal", "personal", 95.0, recent);
        persist_observation(&store, "codex", label, "elsewhere", 99.0, recent);
        let connection = Connection::open(&server.history_path).unwrap();
        let account_id: String = connection
            .query_row(
                "SELECT id FROM accounts WHERE provider='claude' AND email='token:work'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        connection
            .execute(
                "INSERT INTO daily_aggregates
                 (provider,date,account_id,primary_avg_used_pct,primary_max_used_pct,
                  total_cost_usd,sample_count,primary_samples)
                 VALUES ('claude',?1,?2,20,25,6,3,3)",
                rusqlite::params![
                    (recent - chrono::Duration::days(2))
                        .date_naive()
                        .to_string(),
                    account_id,
                ],
            )
            .unwrap();
        account_id
    }

    #[tokio::test]
    async fn history_tool_pages_exact_accounts_and_reads_compacted_daily_data() {
        let (server, _dir) = server();
        let label = "Work/Team+One%2F";
        let account_id = history_tool_fixture(&server, label);
        let first = call_history(
            &server,
            json!({"provider": "claude", "account": label, "limit": 1}),
        )
        .await;
        assert_eq!(first["isError"], false, "{first}");
        let first = &first["structuredContent"];
        assert_eq!(first["data"].as_array().unwrap().len(), 1);
        assert_eq!(first["data"][0]["accountId"], account_id);
        assert_eq!(first["data"][0]["usageComplete"], true);
        assert_eq!(first["data"][0]["usage"]["primary"]["usedPercent"], 30.0);
        let second = call_history(
            &server,
            json!({
                "provider": "claude", "account": label, "limit": 1,
                "cursor": first["pagination"]["nextCursor"],
            }),
        )
        .await;
        assert_eq!(second["isError"], false, "{second}");
        let second = &second["structuredContent"];
        assert_eq!(second["data"].as_array().unwrap().len(), 1);
        assert_eq!(second["data"][0]["usage"]["primary"]["usedPercent"], 10.0);
        assert_eq!(second["pagination"]["hasMore"], false);
        assert_eq!(second["period"], first["period"]);
        let daily = call_history(
            &server,
            json!({"provider": "claude", "account": account_id, "resolution": "daily"}),
        )
        .await;
        assert_eq!(daily["isError"], false, "{daily}");
        let days = daily["structuredContent"]["data"].as_array().unwrap();
        assert_eq!(days.len(), 3);
        assert_eq!(days[0]["averagePrimaryUsedPercent"], 20.0);
        assert_eq!(days[0]["costUsd"], 6.0);
        assert_eq!(days[1]["averagePrimaryUsedPercent"], 10.0);
        assert_eq!(days[2]["averagePrimaryUsedPercent"], 30.0);
        let connection = Connection::open(&server.history_path).unwrap();
        let count: i64 = connection
            .query_row("SELECT COUNT(*) FROM usage_snapshots", [], |row| row.get(0))
            .unwrap();
        assert_eq!(count, 4);
        assert!(!server.token_accounts_path.exists());
    }

    #[tokio::test]
    async fn history_tool_rejects_account_reassignment_and_cursor_filter_changes() {
        let (server, _dir) = server();
        let account_id = history_tool_fixture(&server, "Work");
        let first = call_history(
            &server,
            json!({"provider": "claude", "account": "Work", "limit": 1}),
        )
        .await;
        let cursor = &first["structuredContent"]["pagination"]["nextCursor"];
        assert!(cursor.is_string(), "{first}");
        for args in [
            json!({"provider": "codex", "account": "Work", "limit": 1, "cursor": cursor}),
            json!({"provider": "claude", "account": "Personal", "limit": 1, "cursor": cursor}),
            json!({"provider": "claude", "account": "Work", "days": 30, "cursor": cursor}),
            json!({"provider": "claude", "account": "Work", "resolution": "daily", "cursor": cursor}),
        ] {
            let result = call_history(&server, args).await;
            assert_eq!(result["isError"], true, "{result}");
        }
        let by_id = call_history(
            &server,
            json!({"provider": "claude", "account": account_id, "limit": 1}),
        )
        .await;
        Connection::open(&server.history_path)
            .unwrap()
            .execute_batch(
                "UPDATE accounts SET label='Renamed' WHERE provider='claude' AND email='token:work';
                 UPDATE accounts SET label='Work' WHERE provider='claude' AND email='token:personal';",
            )
            .unwrap();
        let changed = call_history(
            &server,
            json!({"provider": "claude", "account": "Work", "limit": 1, "cursor": cursor}),
        )
        .await;
        assert_eq!(changed["isError"], true);
        assert!(
            changed["structuredContent"]["error"]
                .as_str()
                .unwrap()
                .contains("restart pagination")
        );
        let stable = call_history(
            &server,
            json!({
                "provider": "claude", "account": account_id, "limit": 1,
                "cursor": by_id["structuredContent"]["pagination"]["nextCursor"],
            }),
        )
        .await;
        assert_eq!(stable["isError"], false, "{stable}");
        assert_eq!(
            stable["structuredContent"]["data"][0]["usage"]["primary"]["usedPercent"],
            10.0
        );
    }

    #[tokio::test]
    async fn stored_resources_are_discoverable_without_creating_storage() {
        let (server, _dir) = server();
        let initialized = server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 1, "method": "initialize",
                "params": { "protocolVersion": "2025-06-18" },
            }))
            .await
            .unwrap();
        assert_eq!(
            initialized["result"]["capabilities"]["resources"]["subscribe"],
            true
        );
        let listed = server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 2, "method": "resources/list",
            }))
            .await
            .unwrap();
        let resources = listed["result"]["resources"].as_array().unwrap();
        assert_eq!(resources.len(), Provider::ALL.len() * 2 + 1);
        assert!(resources.iter().any(|r| r["uri"] == "caut://status/codex"));
        let templates = server
            .handle_message(json!({
                "jsonrpc": "2.0", "id": 3, "method": "resources/templates/list",
            }))
            .await
            .unwrap();
        assert_eq!(
            templates["result"]["resourceTemplates"]
                .as_array()
                .unwrap()
                .len(),
            3
        );
        let status = read_stored_resource(&server, "caut://status/codex");
        assert_eq!(status["accounts"], json!([]));
        assert_eq!(status["live"], false);
        let accounts = read_stored_resource(&server, "caut://accounts/codex");
        assert_eq!(accounts["configuredAccounts"], json!([]));
        assert_eq!(accounts["observedAccounts"], json!([]));
        assert!(!server.history_path.exists());
        assert!(!server.token_accounts_path.exists());
    }

    #[test]
    fn resource_observations_are_account_scoped_and_show_age() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        persist_observation(&store, "codex", "personal", "a", 95.0, now);
        persist_observation(
            &store,
            "codex",
            "team",
            "b",
            20.0,
            now - chrono::Duration::hours(2),
        );
        persist_observation(&store, "claude", "elsewhere", "c", 5.0, now);
        let status = ResourceReader::new(&server, now)
            .read(&StoredResource::Status(Provider::Codex))
            .unwrap()
            .contents;
        let accounts = status["accounts"].as_array().unwrap();
        assert_eq!(accounts.len(), 2);
        let personal = accounts.iter().find(|a| a["label"] == "personal").unwrap();
        let team = accounts.iter().find(|a| a["label"] == "team").unwrap();
        assert_ne!(personal["accountId"], team["accountId"]);
        assert_eq!(personal["healthAtObservation"], "critical");
        assert_eq!(personal["stale"], false);
        assert_eq!(team["stale"], true);
        assert_eq!(team["ageSeconds"], 7200);
        assert_eq!(
            status["quotaCoverage"],
            json!(["primary", "secondary", "tertiary", "scoped", "providerCost"])
        );
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 3);
    }

    #[test]
    fn account_resources_never_expose_token_or_extra_fields() {
        let (server, _dir) = server();
        let mut tokens = TokenAccountStore::load(&server.token_accounts_path).unwrap();
        let mut personal = TokenAccount::new("personal", "secret-personal-credential");
        personal
            .extra
            .insert("refreshToken".into(), json!("secret-refresh-credential"));
        tokens.add(Provider::Codex, personal).unwrap();
        tokens
            .add(
                Provider::Codex,
                TokenAccount::new("team", "secret-team-credential"),
            )
            .unwrap();
        tokens.set_active(Provider::Codex, "team").unwrap();
        tokens.save().unwrap();
        let accounts = read_stored_resource(&server, "caut://accounts/codex");
        let configured = accounts["configuredAccounts"].as_array().unwrap();
        assert_eq!(configured.len(), 2);
        assert_eq!(configured[0]["label"], "personal");
        assert_eq!(configured[0]["isDefault"], false);
        assert_eq!(configured[1]["isDefault"], true);
        assert!(!accounts.to_string().contains("secret-"));
        assert!(!accounts.to_string().contains("refreshToken"));
        assert!(
            configured
                .iter()
                .all(|account| account.get("token").is_none())
        );
        assert!(!server.history_path.exists());
    }

    #[test]
    fn stored_forecasts_use_stable_identity_and_the_actual_observation_time() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        let observed = now - chrono::Duration::hours(2);
        for (label, token, samples) in [
            ("personal", "a", [20.0, 30.0, 40.0]),
            ("team", "b", [10.0, 40.0, 70.0]),
        ] {
            for (index, used) in samples.into_iter().enumerate() {
                persist_observation(
                    &store,
                    "codex",
                    label,
                    token,
                    used,
                    observed - chrono::Duration::hours(2 - i64::try_from(index).unwrap()),
                );
            }
        }
        let accounts = read_stored_resource(&server, "caut://accounts/codex");
        let observed_accounts = accounts["observedAccounts"].as_array().unwrap();
        for (label, velocity, eta) in [("personal", 10.0, 21_600.0), ("team", 30.0, 3_600.0)] {
            let account = observed_accounts
                .iter()
                .find(|a| a["label"] == label)
                .unwrap();
            let uri = account["forecastUri"].as_str().unwrap();
            let resource = StoredResource::parse(uri).unwrap();
            let first = ResourceReader::new(&server, now).read(&resource).unwrap();
            let later = ResourceReader::new(&server, now + chrono::Duration::hours(30))
                .read(&resource)
                .unwrap();
            assert_eq!(first.contents["accountId"], account["accountId"]);
            assert_eq!(first.contents["forecastAsOf"], json!(observed));
            assert_eq!(first.contents["stale"], true);
            assert_eq!(first.contents["live"], false);
            assert_eq!(first.contents["historySamples"], 3);
            assert_eq!(
                first.contents["primaryForecast"]["velocityPercentPerHour"],
                velocity
            );
            assert_eq!(first.contents["primaryForecast"]["timeToLimitSeconds"], eta);
            assert_eq!(first.revision, later.revision);
            assert_eq!(
                first.contents["primaryForecast"],
                later.contents["primaryForecast"]
            );
        }
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 6);
    }

    #[test]
    fn stored_gemini_forecasts_follow_model_identity_when_the_family_winner_changes() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        let mut observation =
            quota_observation("work", now - chrono::Duration::hours(1), 70.0, 0.0);
        observation.provider = "gemini".into();
        observation.usage.provider_cost = None;
        observation.usage.scoped[0].label = "gemini-2.5-pro".into();
        observation.usage.scoped[0].kind = Some("requests".into());
        observation.usage.scoped[0].window.resets_at = Some(now + chrono::Duration::hours(8));
        observation.usage.primary = Some(observation.usage.scoped[0].window.clone());
        let mut other = observation.usage.scoped[0].clone();
        other.label = "gemini-3-pro".into();
        other.window.used_percent = 10.0;
        observation.usage.scoped.push(other);
        store
            .record_fetch(
                &observation,
                SnapshotTrigger::Manual,
                Some("gemini-work"),
                None,
            )
            .unwrap();

        observation.usage.updated_at = now;
        observation.usage.scoped[0].window.used_percent = 75.0;
        observation.usage.scoped[1].window.used_percent = 80.0;
        observation.usage.primary = Some(observation.usage.scoped[1].window.clone());
        store
            .record_fetch(
                &observation,
                SnapshotTrigger::Manual,
                Some("gemini-work"),
                None,
            )
            .unwrap();
        let accounts = read_stored_resource(&server, "caut://accounts/gemini");
        let stored = read_stored_resource(
            &server,
            accounts["observedAccounts"][0]["forecastUri"]
                .as_str()
                .unwrap(),
        );
        let live = forecast_from_store(&observation, Some(&store), now);
        assert_eq!(stored["primaryForecast"], live["primaryForecast"]);
        assert_eq!(stored["primaryForecast"]["method"], "recentHistory");
        assert_eq!(stored["primaryForecast"]["velocityPercentPerHour"], 70.0);
        assert_eq!(stored["scopedForecasts"][1]["label"], "gemini-3-pro");
        assert_eq!(
            stored["scopedForecasts"][1]["forecast"],
            stored["primaryForecast"]
        );
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 2);
    }

    #[test]
    fn forecast_resource_rejects_ambiguous_and_unknown_accounts() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        persist_observation(&store, "codex", "shared", "a", 10.0, now);
        persist_observation(&store, "codex", "shared", "b", 95.0, now);
        let ambiguous = server
            .read_resource(&json!({ "uri": "caut://forecast/codex/shared" }))
            .unwrap_err();
        assert_eq!(ambiguous.0, code::INVALID_PARAMS);
        assert!(ambiguous.1.contains("accountId"));
        let missing = server
            .read_resource(&json!({ "uri": "caut://forecast/codex/missing" }))
            .unwrap_err();
        assert_eq!(missing.0, code::RESOURCE_NOT_FOUND);
        for account in store.get_account_summaries().unwrap() {
            let id = account.latest.account_id.as_deref().unwrap();
            let forecast = read_stored_resource(&server, &account_uri("codex", id));
            assert_eq!(forecast["accountId"], id);
            assert_eq!(
                forecast["primaryUsedPercent"],
                json!(account.latest.primary_used_pct)
            );
            assert_eq!(
                server
                    .read_resource(&json!({ "uri": account_uri("claude", id) }))
                    .unwrap_err()
                    .0,
                code::RESOURCE_NOT_FOUND
            );
        }
    }

    #[test]
    fn forecast_resource_uri_handles_encoded_labels_and_rejects_invalid_paths() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let label = "team / café + %";
        persist_observation(&store, "codex", label, "a", 30.0, Utc::now());
        let uri = account_uri("codex", label);
        assert!(uri.contains("%2F"));
        assert!(uri.contains("%25"));
        assert_eq!(read_stored_resource(&server, &uri)["label"], label);
        for uri in [
            "file:///etc/passwd",
            "caut://status/unknown",
            "caut://status/codex/extra",
            "caut://status/codex?all=true",
            "caut://forecast/codex/%",
            "caut://forecast/codex/%GG",
            "caut://forecast/codex/%FF",
            "caut://forecast/codex/%00",
            "caut://forecast/codex/",
        ] {
            assert!(
                server.read_resource(&json!({ "uri": uri })).is_err(),
                "{uri}"
            );
        }
        assert_eq!(
            server.read_resource(&json!({ "uri": 42 })).unwrap_err().0,
            code::INVALID_PARAMS
        );
    }

    #[tokio::test]
    async fn resource_subscription_lifecycle_only_notifies_relevant_changes() {
        let (server, _dir) = server();
        let uri = "caut://status/codex";
        let subscribe = json!({
            "jsonrpc": "2.0", "id": 1, "method": "resources/subscribe",
            "params": { "uri": uri },
        });
        assert_eq!(
            server.handle_message(subscribe.clone()).await.unwrap()["result"],
            json!({})
        );
        assert_eq!(server.resource_updates(Utc::now()), Vec::<Value>::new());
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        persist_observation(&store, "codex", "team", "a", 30.0, now);
        // A duplicate subscribe must not swallow the pending change.
        server.handle_message(subscribe).await.unwrap();
        let changed = server.resource_updates(now);
        assert_eq!(
            changed,
            vec![json!({
                "jsonrpc": "2.0",
                "method": "notifications/resources/updated",
                "params": { "uri": uri },
            })]
        );
        assert_eq!(server.resource_updates(now), Vec::<Value>::new());
        assert_eq!(
            server.resource_updates(now + chrono::Duration::hours(30)),
            Vec::<Value>::new()
        );
        persist_observation(&store, "claude", "other", "b", 80.0, now);
        assert_eq!(server.resource_updates(now), Vec::<Value>::new());
        let unsubscribe = json!({
            "jsonrpc": "2.0", "id": 2, "method": "resources/unsubscribe",
            "params": { "uri": uri },
        });
        assert_eq!(
            server.handle_message(unsubscribe.clone()).await.unwrap()["result"],
            json!({})
        );
        assert_eq!(
            server.handle_message(unsubscribe).await.unwrap()["result"],
            json!({})
        );
        persist_observation(&store, "codex", "team", "a", 90.0, now);
        assert_eq!(server.resource_updates(now), Vec::<Value>::new());
        assert_eq!(
            read_stored_resource(&server, uri)["accounts"][0]["healthAtObservation"],
            "critical"
        );
    }

    #[test]
    fn account_subscriptions_report_default_changes_without_exposing_credentials() {
        let (server, _dir) = server();
        let mut tokens = TokenAccountStore::load(&server.token_accounts_path).unwrap();
        tokens
            .add(Provider::Codex, TokenAccount::new("one", "secret-one"))
            .unwrap();
        tokens
            .add(Provider::Codex, TokenAccount::new("two", "secret-two"))
            .unwrap();
        tokens.save().unwrap();
        let uri = "caut://accounts/codex";
        server.subscribe_resource(&json!({ "uri": uri })).unwrap();
        tokens.set_active(Provider::Codex, "two").unwrap();
        tokens.save().unwrap();
        let changes = server.resource_updates(Utc::now());
        assert_eq!(changes.len(), 1);
        assert_eq!(changes[0]["params"]["uri"], uri);
        assert!(!changes[0].to_string().contains("secret"));
        assert_eq!(server.resource_updates(Utc::now()), Vec::<Value>::new());
    }

    #[test]
    fn unreadable_resource_transitions_notify_once_and_do_not_hide_errors() {
        let (mut server, dir) = server();
        let uri = "caut://status/codex";
        server.subscribe_resource(&json!({ "uri": uri })).unwrap();
        let original = server.history_path.clone();
        let corrupt = dir.path().join("corrupt.db");
        std::fs::write(&corrupt, b"not a sqlite database").unwrap();
        server.history_path = corrupt;
        assert_eq!(server.resource_updates(Utc::now()).len(), 1);
        assert_eq!(server.resource_updates(Utc::now()), Vec::<Value>::new());
        assert_eq!(
            server.read_resource(&json!({ "uri": uri })).unwrap_err().0,
            code::INTERNAL_ERROR
        );
        // Unrelated static metadata remains available.
        assert!(
            server
                .read_resource(&json!({ "uri": "caut://providers" }))
                .is_ok()
        );
        server.history_path = original;
        assert_eq!(server.resource_updates(Utc::now()).len(), 1);
        assert_eq!(server.resource_updates(Utc::now()), Vec::<Value>::new());
        assert_eq!(read_stored_resource(&server, uri)["accounts"], json!([]));
        assert!(!server.history_path.exists());
    }

    #[test]
    fn resource_subscriptions_are_bounded_and_unsubscribe_frees_capacity() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        persist_observation(&store, "codex", "accountname", "a", 30.0, Utc::now());
        let uri_for = |mask: usize| {
            let mut uri = String::from("caut://forecast/codex/");
            for (index, byte) in b"accountname".iter().enumerate() {
                if mask & (1 << index) == 0 {
                    uri.push(char::from(*byte));
                } else {
                    use std::fmt::Write;
                    write!(uri, "%{byte:02X}").unwrap();
                }
            }
            uri
        };
        for index in 0..MAX_SUBSCRIPTIONS {
            server
                .subscribe_resource(&json!({ "uri": uri_for(index) }))
                .unwrap();
        }
        let next = json!({ "uri": uri_for(MAX_SUBSCRIPTIONS) });
        assert_eq!(
            server.subscribe_resource(&next).unwrap_err().0,
            code::INVALID_PARAMS
        );
        let first = json!({ "uri": uri_for(0) });
        server.subscribe_resource(&first).unwrap();
        server.unsubscribe_resource(&first).unwrap();
        server.subscribe_resource(&next).unwrap();
        assert_eq!(
            server.subscriptions.lock().unwrap().len(),
            MAX_SUBSCRIPTIONS
        );
    }

    #[test]
    fn message_framing_bounds_oversized_lines_and_recovers_at_newline() {
        let mut buffer = MessageBuffer::default();
        for _ in 0..MAX_MESSAGE_BYTES {
            assert!(buffer.push(b'x').is_none());
        }
        assert!(buffer.push(b'x').unwrap().is_err());
        for _ in 0..100 {
            assert!(buffer.push(b'x').is_none());
        }
        assert_eq!(buffer.bytes, Vec::<u8>::new());
        assert!(buffer.push(b'\n').is_none());
        for byte in b"{\"method\":\"ping\"}" {
            assert!(buffer.push(*byte).is_none());
        }
        assert_eq!(buffer.push(b'\n').unwrap().unwrap(), r#"{"method":"ping"}"#);
        assert!(buffer.push(0xff).is_none());
        assert!(buffer.push(b'\n').unwrap().is_err());
    }

    #[test]
    fn stored_status_preserves_scoped_quotas_budgets_and_reset_metadata() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let observed = Utc::now() - chrono::Duration::hours(2);
        let reset = observed + chrono::Duration::hours(5);
        let mut observation = payload("claude", Some("work"), 10.0, 20.0);
        observation.usage.updated_at = observed;
        observation
            .usage
            .primary
            .as_mut()
            .unwrap()
            .reset_description = Some("at the session boundary".to_string());
        observation.usage.scoped.push(ScopedWindow {
            label: "Opus".to_string(),
            kind: Some("weekly_scoped".to_string()),
            severity: Some("critical".to_string()),
            is_active: false,
            window: RateWindow {
                used_percent: 100.0,
                window_minutes: Some(10_080),
                resets_at: Some(reset),
                reset_description: Some("at the weekly boundary".to_string()),
            },
        });
        observation.usage.provider_cost = Some(ProviderCostSnapshot {
            used: 14.5,
            limit: 15.0,
            currency_code: "USD".to_string(),
            period: Some("Monthly".to_string()),
            resets_at: Some(reset),
            updated_at: observed,
        });
        store
            .record_fetch(&observation, SnapshotTrigger::Manual, Some("work-id"), None)
            .unwrap();

        let status = read_stored_resource(&server, "caut://status/claude");
        let account = &status["accounts"][0];
        assert_eq!(account["usageComplete"], true);
        assert_eq!(status["allObservationsComplete"], true);
        assert_eq!(account["healthAtObservation"], "exhausted");
        assert_eq!(account["stale"], true);
        assert_eq!(
            account["usage"],
            serde_json::to_value(&observation.usage).unwrap()
        );
        assert_eq!(account["windows"].as_array().unwrap().len(), 3);
        let scoped = &account["windows"][2];
        assert_eq!(scoped["kind"], "scoped");
        assert_eq!(scoped["label"], "Opus");
        assert_eq!(scoped["scopeKind"], "weekly_scoped");
        assert_eq!(scoped["isActive"], false);
        assert_eq!(scoped["resetsAt"], json!(reset));
        assert_eq!(scoped["resetDescription"], "at the weekly boundary");
        assert_eq!(account["providerCost"]["currencyCode"], "USD");
        assert_eq!(account["providerCost"]["used"], 14.5);
        assert_eq!(
            account["windows"][0]["resetDescription"],
            "at the session boundary"
        );
        let forecast = read_stored_resource(&server, account["forecastUri"].as_str().unwrap());
        assert_eq!(forecast["usageComplete"], true);
        assert_eq!(forecast["usage"], account["usage"]);
        assert_eq!(forecast["forecastAsOf"], json!(observed));
        assert_eq!(forecast["healthAtObservation"], "exhausted");
    }

    #[test]
    fn stored_budget_only_accounts_report_exhaustion_without_fake_rate_windows() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let mut observation = payload("copilot", Some("budget"), 0.0, 0.0);
        observation.usage.primary = None;
        observation.usage.secondary = None;
        observation.usage.provider_cost = Some(ProviderCostSnapshot {
            used: 25.0,
            limit: 25.0,
            currency_code: "credits".to_string(),
            period: Some("Monthly".to_string()),
            resets_at: None,
            updated_at: observation.usage.updated_at,
        });
        store
            .record_fetch(
                &observation,
                SnapshotTrigger::Manual,
                Some("budget-id"),
                None,
            )
            .unwrap();
        let status = read_stored_resource(&server, "caut://status/copilot");
        let account = &status["accounts"][0];
        assert_eq!(account["usageComplete"], true);
        assert_eq!(account["windows"], json!([]));
        assert_eq!(account["healthAtObservation"], "exhausted");
        assert_eq!(account["providerCost"]["limit"], 25.0);
        let forecast = read_stored_resource(&server, account["forecastUri"].as_str().unwrap());
        assert!(forecast["primaryForecast"].is_null());
        assert_eq!(forecast["healthAtObservation"], "exhausted");
        assert_eq!(forecast["usage"]["providerCost"]["used"], 25.0);
    }

    #[test]
    fn legacy_history_does_not_claim_complete_or_healthy_quota_coverage() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        persist_observation(&store, "claude", "legacy", "legacy-id", 10.0, Utc::now());
        let connection = Connection::open(&server.history_path).unwrap();
        connection
            .execute("UPDATE usage_snapshots SET usage_json = NULL", [])
            .unwrap();

        let status = read_stored_resource(&server, "caut://status/claude");
        let account = &status["accounts"][0];
        assert_eq!(account["usageComplete"], false);
        assert_eq!(status["allObservationsComplete"], false);
        assert_eq!(account["healthAtObservation"], "unknown");
        assert_eq!(account["windows"][0]["usedPercent"], 10.0);
        assert_eq!(
            account["quotaCoverage"],
            json!(["primary", "secondary", "tertiary"])
        );
        let forecast = read_stored_resource(&server, account["forecastUri"].as_str().unwrap());
        assert_eq!(forecast["usageComplete"], false);
        assert_eq!(forecast["healthAtObservation"], "unknown");

        persist_observation(&store, "claude", "legacy", "legacy-id", 100.0, Utc::now());
        connection
            .execute("UPDATE usage_snapshots SET usage_json = NULL", [])
            .unwrap();
        let exhausted = read_stored_resource(&server, "caut://status/claude");
        assert_eq!(exhausted["accounts"][0]["usageComplete"], false);
        assert_eq!(exhausted["accounts"][0]["healthAtObservation"], "exhausted");
    }

    #[tokio::test]
    async fn stdio_pushes_updates_between_partial_client_messages() {
        let (server, _dir) = server();
        let history_path = server.history_path.clone();
        let (mut client_write, server_read) = tokio::io::duplex(8192);
        let (server_write, client_read) = tokio::io::duplex(8192);
        let task = tokio::spawn(serve_transport(server, server_read, server_write));
        let mut responses = BufReader::new(client_read).lines();
        client_write
            .write_all(
                concat!(
                    "{\"jsonrpc\":\"2.0\",\"id\":1,\"method\":\"resources/subscribe\",",
                    "\"params\":{\"uri\":\"caut://status/codex\"}}\n",
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        let subscribed = tokio::time::timeout(Duration::from_secs(5), responses.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&subscribed).unwrap()["result"],
            json!({})
        );
        // Leave a request unfinished across a timer tick. Notifications must
        // still arrive, and canceling the next read must not lose this prefix.
        client_write
            .write_all(b"{\"jsonrpc\":\"2.0\",\"id\":2,")
            .await
            .unwrap();
        let store = HistoryStore::open(&history_path).unwrap();
        persist_observation(&store, "codex", "team", "a", 50.0, Utc::now());
        let update = tokio::time::timeout(Duration::from_secs(5), responses.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        let update: Value = serde_json::from_str(&update).unwrap();
        assert_eq!(update["method"], "notifications/resources/updated");
        assert_eq!(update["params"]["uri"], "caut://status/codex");
        client_write
            .write_all(b"\"method\":\"ping\"}\n")
            .await
            .unwrap();
        let pong = tokio::time::timeout(Duration::from_secs(5), responses.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(serde_json::from_str::<Value>(&pong).unwrap()["id"], 2);
        drop(client_write);
        tokio::time::timeout(Duration::from_secs(5), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
    }

    fn quota_observation(
        label: &str,
        observed: DateTime<Utc>,
        scoped_used: f64,
        spent: f64,
    ) -> ProviderPayload {
        let mut observation = payload("claude", Some(label), 0.0, 0.0);
        observation.usage = UsageSnapshot {
            scoped: vec![ScopedWindow {
                label: "Opus".to_string(),
                kind: Some("weekly_scoped".to_string()),
                severity: Some("normal".to_string()),
                is_active: false,
                window: RateWindow::new(scoped_used),
            }],
            provider_cost: Some(ProviderCostSnapshot {
                used: spent,
                limit: 200.0,
                currency_code: "USD".to_string(),
                period: Some("Monthly".to_string()),
                resets_at: None,
                updated_at: observed,
            }),
            updated_at: observed,
            identity: Some(crate::core::models::ProviderIdentity {
                account_email: Some("shared@example.com".to_string()),
                ..Default::default()
            }),
            ..UsageSnapshot::empty()
        };
        observation
    }

    #[test]
    fn additional_forecasts_use_exact_account_ids_even_when_emails_match() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        for (label, token, previous, current) in [
            ("personal", "personal-id", 10.0, 20.0),
            ("team", "team-id", 10.0, 60.0),
        ] {
            for (observed, used) in [(now - chrono::Duration::hours(1), previous), (now, current)] {
                store
                    .record_fetch(
                        &quota_observation(label, observed, used, used),
                        SnapshotTrigger::Manual,
                        Some(token),
                        None,
                    )
                    .unwrap();
            }
        }
        let accounts = read_stored_resource(&server, "caut://accounts/claude");
        for (label, velocity) in [("personal", 10.0), ("team", 50.0)] {
            let account = accounts["observedAccounts"]
                .as_array()
                .unwrap()
                .iter()
                .find(|account| account["label"] == label)
                .unwrap();
            let forecast = read_stored_resource(&server, account["forecastUri"].as_str().unwrap());
            assert_eq!(forecast["accountId"], account["accountId"]);
            assert!(forecast["primaryForecast"].is_null());
            assert!(forecast["primaryUsedPercent"].is_null());
            assert_eq!(forecast["historySamples"], 2);
            assert_eq!(forecast["scopedForecasts"][0]["sampleCount"], 2);
            assert_eq!(forecast["scopedForecasts"][0]["isActive"], false);
            assert_eq!(
                forecast["scopedForecasts"][0]["forecast"]["velocityPercentPerHour"],
                velocity
            );
            assert_eq!(
                forecast["providerCostForecast"]["velocityUnitsPerHour"],
                velocity
            );
            let current = if label == "personal" { 20.0 } else { 60.0 };
            let live = forecast_from_store(
                &quota_observation(label, now, current, current),
                Some(&store),
                now,
            );
            assert_eq!(live["scopedForecasts"], forecast["scopedForecasts"]);
            assert_eq!(
                live["providerCostForecast"],
                forecast["providerCostForecast"]
            );
        }
        let ambiguous = server
            .read_resource(&json!({ "uri": "caut://forecast/claude/shared%40example.com" }))
            .unwrap_err();
        assert_eq!(ambiguous.0, code::INVALID_PARAMS);
        let live = forecast_from_store(
            &quota_observation("shared@example.com", now, 70.0, 70.0),
            Some(&store),
            now,
        );
        // Token-account registry keys do not resolve the provider's email.
        // An unresolved selector must not borrow either account's history.
        assert_eq!(
            live["scopedForecasts"][0]["forecast"]["status"],
            "insufficientData"
        );
        assert_eq!(live["providerCostForecast"]["sampleCount"], 1);
        let unknown = forecast_from_store(
            &quota_observation("unknown", now, 70.0, 70.0),
            Some(&store),
            now,
        );
        assert_eq!(unknown["scopedForecasts"][0]["sampleCount"], 1);
        assert_eq!(unknown["providerCostForecast"]["sampleCount"], 1);
    }

    #[test]
    fn anonymous_credential_scopes_expose_only_observed_ids_and_separate_forecasts() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        for (scope, used) in [("factory-scope-a", 30.0), ("factory-scope-b", 80.0)] {
            let mut current = payload("factory", None, 10.0, 20.0);
            current.observation_scope = Some(scope.into());
            for (at, percent) in [(now - chrono::Duration::hours(1), 10.0), (now, used)] {
                current.usage.updated_at = at;
                current.usage.primary.as_mut().unwrap().used_percent = percent;
                store
                    .record_fetch(&current, SnapshotTrigger::Manual, None, None)
                    .unwrap();
            }
        }
        let accounts = read_stored_resource(&server, "caut://accounts/factory");
        assert_eq!(
            accounts["configuredAccounts"]
                .as_array()
                .unwrap()
                .as_slice(),
            &[] as &[serde_json::Value]
        );
        let observed = accounts["observedAccounts"].as_array().unwrap();
        assert_eq!(observed.len(), 2);
        assert_ne!(observed[0]["accountId"], observed[1]["accountId"]);
        let mut velocities = Vec::new();
        for account in observed {
            assert!(account["label"].is_null());
            assert!(account["email"].is_null());
            assert!(account["organization"].is_null());
            assert!(account.get("tokenAccountId").is_none());
            let forecast = read_stored_resource(&server, account["forecastUri"].as_str().unwrap());
            assert_eq!(forecast["accountId"], account["accountId"]);
            assert_eq!(forecast["historySamples"], 2);
            velocities.push(
                forecast["primaryForecast"]["velocityPercentPerHour"]
                    .as_f64()
                    .unwrap(),
            );
            assert!(!forecast.to_string().contains("factory-scope-"));
        }
        velocities.sort_by(f64::total_cmp);
        assert!((velocities[0] - 20.0).abs() < 1e-9);
        assert!((velocities[1] - 70.0).abs() < 1e-9);
        let status = read_stored_resource(&server, "caut://status/factory");
        for output in [
            accounts,
            status,
            serde_json::to_value(store.get_account_summaries().unwrap()).unwrap(),
        ] {
            assert!(!output.to_string().contains("factory-scope-"));
            assert!(!output.to_string().contains("observationScope"));
            assert!(!output.to_string().contains("scope:"));
        }
    }

    #[test]
    fn secondary_and_tertiary_forecasts_agree_for_live_and_stored_accounts() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        let observed = now - chrono::Duration::hours(2);
        for (label, secondary, tertiary) in [("personal", 20.0, 40.0), ("team", 60.0, 20.0)] {
            let mut current = quota_observation(label, observed, 20.0, 40.0);
            current.provider = "factory".into();
            current.source = "api".into();
            for (at, secondary_used, tertiary_used) in [
                (observed - chrono::Duration::hours(1), 10.0, 10.0),
                (observed, secondary, tertiary),
            ] {
                current.usage.updated_at = at;
                current.usage.provider_cost = None;
                current.usage.secondary = Some(RateWindow {
                    used_percent: secondary_used,
                    window_minutes: Some(10_080),
                    resets_at: Some(observed + chrono::Duration::days(3)),
                    reset_description: None,
                });
                current.usage.tertiary = Some(RateWindow {
                    used_percent: tertiary_used,
                    window_minutes: Some(43_200),
                    resets_at: Some(observed + chrono::Duration::hours(12)),
                    reset_description: None,
                });
                store
                    .record_fetch(&current, SnapshotTrigger::Manual, Some(label), None)
                    .unwrap();
            }
            let uri = format!("caut://forecast/factory/{label}");
            let resource = StoredResource::parse(&uri).unwrap();
            let first = ResourceReader::new(&server, now).read(&resource).unwrap();
            let later = ResourceReader::new(&server, now + chrono::Duration::days(7))
                .read(&resource)
                .unwrap();
            let live = forecast_from_store(&current, Some(&store), now);
            for (field, velocity) in [
                ("secondaryForecast", secondary - 10.0),
                ("tertiaryForecast", tertiary - 10.0),
            ] {
                assert_eq!(first.contents[field]["method"], "recentHistory");
                assert_eq!(first.contents[field]["velocityPercentPerHour"], velocity);
                assert_eq!(first.contents[field], live[field]);
                assert_eq!(first.contents[field], later.contents[field]);
            }
            assert_eq!(first.contents["forecastAsOf"], json!(observed));
            assert_eq!(first.contents["live"], false);
            assert_eq!(first.contents["stale"], true);
            assert_eq!(first.revision, later.revision);

            current.cache = Some(crate::core::models::UsageCacheInfo {
                cached_at: observed,
                age_seconds: 7200,
                stale: true,
                reason: "fallback".into(),
                fetch_error: Some("offline".into()),
            });
            let cached = forecast_from_store(&current, Some(&store), now);
            assert!(cached["secondaryForecast"].is_null());
            assert!(cached["tertiaryForecast"].is_null());
        }
    }

    #[test]
    fn live_forecasts_report_ambiguous_labels_without_borrowing_usage() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        for token in ["first-id", "second-id"] {
            store
                .record_fetch(
                    &quota_observation("ambiguous", now, 10.0, 20.0),
                    SnapshotTrigger::Manual,
                    Some(token),
                    None,
                )
                .unwrap();
        }
        let live = forecast_from_store(
            &quota_observation("ambiguous", now, 30.0, 40.0),
            Some(&store),
            now,
        );
        assert!(live["historyError"].as_str().unwrap().contains("ambiguous"));
        assert_eq!(live["scopedForecasts"][0]["sampleCount"], 1);
        assert_eq!(live["providerCostForecast"]["sampleCount"], 1);
    }

    #[test]
    fn cached_live_payloads_suppress_scoped_and_budget_forecasts() {
        let now = Utc::now();
        let mut cached =
            quota_observation("cached", now - chrono::Duration::hours(2), 100.0, 200.0);
        cached.cache = Some(crate::core::models::UsageCacheInfo {
            cached_at: cached.usage.updated_at,
            age_seconds: 7200,
            stale: true,
            reason: "fallback".to_string(),
            fetch_error: Some("offline".to_string()),
        });
        let result = forecast_payload(&cached, None, &[], now);
        assert!(result["scopedForecasts"].is_null());
        assert!(result["providerCostForecast"].is_null());
        assert!(result["primaryForecast"].is_null());
        assert_eq!(result["windows"][0]["usedPercent"], 100.0);
        assert!(result["windows"][0]["pace"].is_null());
    }

    #[test]
    fn stored_budget_forecasts_keep_the_budget_timestamp_across_polls_and_reads() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        let cost_time = now - chrono::Duration::hours(2);
        for (index, observed) in [now - chrono::Duration::hours(1), now]
            .into_iter()
            .enumerate()
        {
            let mut observation = quota_observation("budget", observed, 30.0, 40.0);
            observation.usage.provider_cost.as_mut().unwrap().updated_at = cost_time;
            store
                .record_fetch(
                    &observation,
                    SnapshotTrigger::Manual,
                    Some("budget-id"),
                    Some(i64::try_from(index).unwrap()),
                )
                .unwrap();
        }
        let resource = StoredResource::parse("caut://forecast/claude/budget").unwrap();
        let first = ResourceReader::new(&server, now).read(&resource).unwrap();
        let later = ResourceReader::new(&server, now + chrono::Duration::hours(24))
            .read(&resource)
            .unwrap();
        let forecast = &first.contents["providerCostForecast"];
        assert_eq!(first.contents["forecastAsOf"], json!(now));
        assert_eq!(forecast["forecastAsOf"], json!(cost_time));
        assert_eq!(forecast["sampleCount"], 1);
        assert_eq!(forecast["reason"], "insufficientHistory");
        assert!(forecast["forecast"]["timeToLimitSeconds"].is_null());
        assert_eq!(forecast, &later.contents["providerCostForecast"]);
        assert_eq!(first.revision, later.revision);
        assert_eq!(store.count_rows("usage_snapshots").unwrap(), 2);
    }

    #[test]
    fn additional_forecasts_treat_legacy_documents_as_gaps() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        let mut middle_id = 0;
        for (hours_ago, used) in [(2, 10.0), (1, 20.0), (0, 30.0)] {
            let id = store
                .record_fetch(
                    &quota_observation(
                        "legacy-gap",
                        now - chrono::Duration::hours(hours_ago),
                        used,
                        used,
                    ),
                    SnapshotTrigger::Manual,
                    Some("legacy-gap-id"),
                    None,
                )
                .unwrap();
            if hours_ago == 1 {
                middle_id = id;
            }
        }
        Connection::open(&server.history_path)
            .unwrap()
            .execute(
                "UPDATE usage_snapshots SET usage_json = NULL WHERE id = ?1",
                [middle_id],
            )
            .unwrap();
        let forecast = read_stored_resource(&server, "caut://forecast/claude/legacy-gap");
        assert_eq!(forecast["usageComplete"], true);
        assert_eq!(forecast["historySamples"], 3);
        assert_eq!(forecast["scopedForecasts"][0]["sampleCount"], 1);
        assert_eq!(
            forecast["scopedForecasts"][0]["reason"],
            "insufficientHistory"
        );
        assert_eq!(forecast["providerCostForecast"]["sampleCount"], 1);
        assert_eq!(
            forecast["providerCostForecast"]["reason"],
            "insufficientHistory"
        );
    }

    #[test]
    fn corrupt_full_history_is_reported_instead_of_silently_dropping_samples() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        let first_id = store
            .record_fetch(
                &quota_observation("corrupt", now - chrono::Duration::hours(1), 10.0, 20.0),
                SnapshotTrigger::Manual,
                Some("corrupt-id"),
                None,
            )
            .unwrap();
        let current = quota_observation("corrupt", now, 30.0, 40.0);
        store
            .record_fetch(&current, SnapshotTrigger::Manual, Some("corrupt-id"), None)
            .unwrap();
        Connection::open(&server.history_path)
            .unwrap()
            .execute(
                "UPDATE usage_snapshots SET usage_json = 'invalid-json' WHERE id = ?1",
                [first_id],
            )
            .unwrap();
        let error = server
            .read_resource(&json!({ "uri": "caut://forecast/claude/corrupt" }))
            .unwrap_err();
        assert_eq!(error.0, code::INTERNAL_ERROR);
        let live = forecast_from_store(&current, Some(&store), now);
        assert!(live["historyError"].is_string());
        assert_eq!(live["scopedForecasts"][0]["sampleCount"], 1);
        assert_eq!(
            live["providerCostForecast"]["forecast"]["status"],
            "insufficientData"
        );
    }

    #[test]
    fn full_forecast_document_loading_is_bounded_and_missing_rows_are_errors() {
        let (server, _dir) = server();
        let store = HistoryStore::open(&server.history_path).unwrap();
        let now = Utc::now();
        persist_observation(&store, "claude", "bounded", "bounded-id", 30.0, now);
        let template = store
            .get_snapshots_for_account(
                &Provider::Claude,
                Some("bounded"),
                now - chrono::Duration::hours(1),
                now,
            )
            .unwrap()
            .pop()
            .unwrap();
        let total = MAX_ADDITIONAL_HISTORY_SAMPLES + 16;
        let snapshots: Vec<_> = (0..total)
            .map(|index| {
                let mut row = template.clone();
                row.id = i64::try_from(index).unwrap();
                row.fetched_at =
                    now - chrono::Duration::seconds(i64::try_from(total - index).unwrap());
                row
            })
            .collect();
        let mut decoded_ids = Vec::new();
        let loaded = load_usage_history(&snapshots, |id| {
            decoded_ids.push(id);
            Ok(Some(StoredUsageSnapshot {
                usage: UsageSnapshot::empty(),
                complete: true,
            }))
        })
        .unwrap();
        assert_eq!(loaded.len(), MAX_ADDITIONAL_HISTORY_SAMPLES);
        assert_eq!(decoded_ids.len(), MAX_ADDITIONAL_HISTORY_SAMPLES);
        assert_eq!(
            decoded_ids.first().copied(),
            Some(i64::try_from(total - 1).unwrap())
        );
        assert_eq!(decoded_ids.last().copied(), Some(16));
        assert!(load_usage_history(&snapshots, |_| Ok(None)).is_err());
    }
}
